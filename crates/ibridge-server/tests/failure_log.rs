// SPDX-License-Identifier: Apache-2.0

//! Every failed tool call leaves one log event with the tool and the kind of failure, and
//! nothing the caller or the server said. A real client talks to the server through an
//! in-memory transport; the tests run on one thread, so a thread-local subscriber sees the
//! server task's events.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use ibridge_core::{
    AppleId, CoreError, Draft, FlagChange, MailSearch, Mailbox, MessageId, Uid, encode,
};
use ibridge_server::{
    AccountSnapshot, IbridgeServer, MailApi, MailBody, MailDest, MailHitPage, MailPart, SentMail,
    ServiceStatus,
};
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt as _};

/// A backend whose every call fails with one error.
struct Failing(CoreError);

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the stand-in answers without waiting"
)]
impl MailApi for Failing {
    async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
        Err(self.0.clone())
    }
    async fn search(&self, _query: &MailSearch) -> Result<MailHitPage, CoreError> {
        Err(self.0.clone())
    }
    async fn get_message(&self, _id: &MessageId, _offset: usize) -> Result<MailBody, CoreError> {
        Err(self.0.clone())
    }
    async fn get_attachment(
        &self,
        _id: &MessageId,
        _part: &str,
        _offset: usize,
        _read: ibridge_core::AttachmentRead,
    ) -> Result<MailPart, CoreError> {
        Err(self.0.clone())
    }
    async fn create_draft(&self, _draft: &Draft) -> Result<MessageId, CoreError> {
        Err(self.0.clone())
    }
    async fn send(&self, _draft: &Draft) -> Result<SentMail, CoreError> {
        Err(self.0.clone())
    }
    async fn move_message(
        &self,
        _id: &MessageId,
        _destination: &MailDest,
    ) -> Result<(), CoreError> {
        Err(self.0.clone())
    }
    async fn set_flags(&self, _id: &MessageId, _flags: &FlagChange) -> Result<(), CoreError> {
        Err(self.0.clone())
    }
}

/// One logged event: its level and every field, as text.
#[derive(Debug, Clone)]
struct Logged {
    level: Level,
    target: String,
    fields: BTreeMap<String, String>,
}

#[derive(Default)]
struct Fields(BTreeMap<String, String>);

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<Logged>>>);

impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Logged {
                level: *event.metadata().level(),
                target: event.metadata().target().to_owned(),
                fields: fields.0,
            });
    }
}

impl Capture {
    /// The events our own crates logged. `rmcp` logs requests at debug and trace; the hosted
    /// subscriber holds every crate but ours to `warn` (see `ibridge-hosted`'s `logging`).
    fn events(&self) -> Vec<Logged> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|event| event.target.starts_with("ibridge"))
            .cloned()
            .collect()
    }
}

fn account() -> AccountSnapshot {
    account_of("ada@icloud.com")
}

fn account_of(apple_id: &str) -> AccountSnapshot {
    AccountSnapshot {
        apple_id: AppleId::try_from(apple_id).expect("apple id"),
        mail: ServiceStatus::On,
        calendar: ServiceStatus::On,
        contacts: ServiceStatus::On,
    }
}

type Client = RunningService<RoleClient, ()>;

async fn connect(error: CoreError) -> Client {
    connect_as(account(), error).await
}

async fn connect_as(account: AccountSnapshot, error: CoreError) -> Client {
    let server = IbridgeServer::read_write(account, Arc::new(Failing(error)));
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("server starts");
        let _quit = running.waiting().await;
    });
    ().serve(client_io).await.expect("client starts")
}

async fn call(
    client: &Client,
    name: &'static str,
    args: serde_json::Value,
) -> Result<CallToolResult, rmcp::service::ServiceError> {
    let mut params = CallToolRequestParams::new(name);
    params.arguments = Some(args.as_object().expect("an object").clone());
    client.call_tool(params).await
}

/// The failure events a tool call leaves: those that name a tool.
fn failures(capture: &Capture) -> Vec<Logged> {
    capture
        .events()
        .into_iter()
        .filter(|event| event.fields.contains_key("tool"))
        .collect()
}

#[tokio::test]
async fn a_failed_send_logs_the_tool_and_the_error_kind_once() {
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let client = connect(CoreError::SendUnconfirmed).await;
    let result = call(
        &client,
        "mail_send",
        serde_json::json!({
            "to": ["private-person@example.com"],
            "subject": "salary-subject-line",
            "body": "hunter2-in-the-body",
        }),
    )
    .await
    .expect("a tool error, not a protocol error");
    assert_eq!(result.is_error, Some(true));

    let logged = failures(&capture);
    assert_eq!(logged.len(), 1, "one event per failed call, got {logged:?}");
    let event = &logged[0];
    assert_eq!(event.level, Level::WARN);
    assert_eq!(event.fields["tool"], "mail_send");
    assert_eq!(event.fields["kind"], "send_unconfirmed");
    let everything = format!("{:?}", capture.events());
    for secret in [
        "private-person",
        "salary-subject-line",
        "hunter2",
        "ada@icloud.com",
    ] {
        assert!(
            !everything.contains(secret),
            "{secret} reached the log: {everything}"
        );
    }
}

#[tokio::test]
async fn a_failure_that_never_reaches_the_error_map_is_logged_too() {
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let client = connect(CoreError::Network).await;
    call(&client, "mail_search", serde_json::json!({ "limit": 5000 }))
        .await
        .expect_err("a limit above 100 is invalid_params");

    let logged = failures(&capture);
    assert_eq!(logged.len(), 1, "one event per failed call, got {logged:?}");
    assert_eq!(logged[0].fields["tool"], "mail_search");
    assert_eq!(logged[0].fields["kind"], "invalid_params");
}

#[tokio::test]
async fn an_internal_error_logs_the_provider_failure_kind() {
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let client = connect(CoreError::Protocol("unexpected reply".to_owned())).await;
    call(&client, "mail_list_mailboxes", serde_json::json!({}))
        .await
        .expect_err("an unexpected protocol failure on a read is an internal error");

    let logged = failures(&capture);
    assert_eq!(logged.len(), 1, "got {logged:?}");
    assert_eq!(logged[0].fields["tool"], "mail_list_mailboxes");
    assert_eq!(logged[0].fields["kind"], "protocol");
}

#[tokio::test]
async fn a_successful_call_logs_no_failure() {
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let client = connect(CoreError::Network).await;
    call(&client, "account_status", serde_json::json!({}))
        .await
        .expect("account_status answers from the snapshot");
    assert!(
        failures(&capture).is_empty(),
        "a call that worked is not a failure: {:?}",
        capture.events()
    );
}

#[tokio::test]
async fn a_message_id_is_not_logged_with_the_failure() {
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let client = connect(CoreError::NotFound).await;
    let id = MessageId {
        mailbox: ibridge_core::MailboxPath::try_from("INBOX").expect("mailbox"),
        validity: ibridge_core::UidValidity::try_from(7).expect("validity"),
        uid: Uid::try_from(9).expect("uid"),
    };
    let token = encode(&id);
    let result = call(
        &client,
        "mail_get_message",
        serde_json::json!({ "id": token }),
    )
    .await
    .expect("not found is a tool error");
    assert_eq!(result.is_error, Some(true));
    let everything = format!("{:?}", capture.events());
    assert!(
        !everything.contains(&token),
        "the id reached the log: {everything}"
    );
    assert_eq!(failures(&capture)[0].fields["kind"], "not_found");
}

/// One failed `mail_search` call from `apple_id`, with the arguments set, and the one event
/// it logged.
async fn failed_search(apple_id: &str, arguments: serde_json::Value) -> (Logged, String) {
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let client = connect_as(account_of(apple_id), CoreError::Network).await;
    let result = call(&client, "mail_search", arguments).await;
    assert!(
        result.is_err() || result.is_ok_and(|done| done.is_error == Some(true)),
        "the call fails"
    );
    let mut logged = failures(&capture);
    assert_eq!(logged.len(), 1, "one event per failed call, got {logged:?}");
    (logged.remove(0), format!("{:?}", capture.events()))
}

#[tokio::test]
async fn a_failure_names_the_account_and_the_arguments_that_were_set() {
    let call_with = serde_json::json!({
        "from": "private-person@example.com",
        "subject": "salary-subject-line",
        "limit": 5000,
        "hunter2": "an argument the tool does not have",
    });
    let (event, everything) = failed_search("ada@icloud.com", call_with.clone()).await;
    let (again, _) = failed_search("ada@icloud.com", call_with).await;
    let (other, _) = failed_search("grace@icloud.com", serde_json::json!({ "limit": 5000 })).await;

    let account = event.fields.get("account").map(String::as_str);
    assert!(
        account.is_some_and(|reference| !reference.is_empty()),
        "the event names the account, got {:?}",
        event.fields
    );
    assert_eq!(
        account,
        again.fields.get("account").map(String::as_str),
        "the same account is the same reference in every call"
    );
    assert_ne!(
        account,
        other.fields.get("account").map(String::as_str),
        "another account is another reference"
    );
    assert_eq!(
        event.fields.get("arguments").map(String::as_str),
        Some("from,limit,subject"),
        "the event lists the names of the arguments the tool has and the caller set"
    );
    assert_eq!(
        other.fields.get("arguments").map(String::as_str),
        Some("limit")
    );
    for secret in [
        "private-person",
        "salary-subject-line",
        "5000",
        "hunter2",
        "ada@",
        "grace@",
        "icloud.com",
    ] {
        assert!(
            !everything.contains(secret),
            "{secret} reached the log: {everything}"
        );
    }
}
