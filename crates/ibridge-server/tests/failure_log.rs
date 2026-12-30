// SPDX-License-Identifier: Apache-2.0

//! Every failed tool call leaves one log event with the tool and the kind of failure, and so
//! does every accepted send whose Sent copy was not confirmed. Neither holds anything the
//! caller or the server said. A real client talks to the server through an
//! in-memory transport; the tests run on one thread, so a thread-local subscriber sees the
//! server task's events.

mod capture;

use std::sync::Arc;

use ibridge_core::{
    AppleId, CopyFailure, CopyStep, CoreError, Draft, FlagChange, MailSearch, Mailbox, MessageId,
    SentCopy, Uid, UnsubscribeMethod, encode,
};
use ibridge_server::{
    AccountSnapshot, IbridgeServer, MailApi, MailBody, MailDest, MailHitPage, MailPart, SentMail,
    ServiceStatus, Unsubscribed,
};
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use tracing::Level;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::capture::{Capture, Logged};

/// A backend whose every call fails with one error. When `sent_copy` is set, a send and an
/// unsubscribe email are accepted instead, and the Sent copy ends that way.
struct Failing {
    error: CoreError,
    sent_copy: Option<SentCopy>,
}

impl Failing {
    fn accept(&self) -> Result<SentMail, CoreError> {
        let copy = self.sent_copy.clone().ok_or_else(|| self.error.clone())?;
        Ok(SentMail {
            message_id: "<transmitted-id@ibridge>".to_owned(),
            copy,
        })
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the stand-in answers without waiting"
)]
impl MailApi for Failing {
    async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
        Err(self.error.clone())
    }
    async fn search(&self, _query: &MailSearch) -> Result<MailHitPage, CoreError> {
        Err(self.error.clone())
    }
    async fn get_message(&self, _id: &MessageId, _offset: usize) -> Result<MailBody, CoreError> {
        Err(self.error.clone())
    }
    async fn get_attachment(
        &self,
        _id: &MessageId,
        _part: &str,
        _offset: usize,
        _read: ibridge_core::AttachmentRead,
    ) -> Result<MailPart, CoreError> {
        Err(self.error.clone())
    }
    async fn create_draft(&self, _draft: &Draft) -> Result<MessageId, CoreError> {
        Err(self.error.clone())
    }
    async fn send(&self, _draft: &Draft) -> Result<SentMail, CoreError> {
        self.accept()
    }
    async fn unsubscribe(
        &self,
        _id: &MessageId,
        _method: Option<UnsubscribeMethod>,
    ) -> Result<Unsubscribed, CoreError> {
        self.accept().map(Unsubscribed::Emailed)
    }
    async fn move_message(
        &self,
        _id: &MessageId,
        _destination: &MailDest,
    ) -> Result<(), CoreError> {
        Err(self.error.clone())
    }
    async fn move_messages(
        &self,
        _ids: &[MessageId],
        _destination: &MailDest,
    ) -> Result<(), CoreError> {
        Err(self.error.clone())
    }
    async fn set_flags(&self, _id: &MessageId, _flags: &FlagChange) -> Result<(), CoreError> {
        Err(self.error.clone())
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
    let backend = Failing {
        error,
        sent_copy: None,
    };
    serve(IbridgeServer::read_write(account, Arc::new(backend))).await
}

async fn serve(server: IbridgeServer<Failing>) -> Client {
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

#[tokio::test]
async fn a_failed_bulk_move_logs_no_message_id() {
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let client = connect(CoreError::Refused).await;
    let token = encode(&MessageId {
        mailbox: ibridge_core::MailboxPath::try_from("INBOX").expect("mailbox"),
        validity: ibridge_core::UidValidity::try_from(7).expect("validity"),
        uid: Uid::try_from(9).expect("uid"),
    });
    let result = call(
        &client,
        "mail_move_messages",
        serde_json::json!({ "ids": [token], "role": "archive" }),
    )
    .await
    .expect("a refusal is a tool error");
    assert_eq!(result.is_error, Some(true));
    let logged = failures(&capture);
    assert_eq!(logged.len(), 1, "one event per failed call, got {logged:?}");
    assert_eq!(logged[0].fields["tool"], "mail_move_messages");
    assert_eq!(logged[0].fields["arguments"], "ids,role");
    let everything = format!("{:?}", capture.events());
    assert!(
        !everything.contains(&token),
        "the id reached the log: {everything}"
    );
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

#[tokio::test]
async fn an_unconfirmed_sent_copy_logs_one_event_that_says_where_it_fell_short() {
    let failed = |step, kind| CopyFailure { step, kind };
    let message = serde_json::json!({
        "to": ["private-person@example.com"],
        "subject": "salary-subject-line",
        "body": "hunter2-in-the-body",
    });
    let newsletter = serde_json::json!({ "id": encode(&MessageId {
        mailbox: ibridge_core::MailboxPath::try_from("INBOX").expect("mailbox"),
        validity: ibridge_core::UidValidity::try_from(7).expect("validity"),
        uid: Uid::try_from(9).expect("uid"),
    }) });
    let cases = [
        (
            "mail_send",
            &message,
            SentCopy::NotSaved(failed(CopyStep::MailboxLookup, "timed_out")),
            ["not_saved", "mailbox_lookup", "timed_out"],
        ),
        (
            "mail_send",
            &message,
            SentCopy::Unknown(failed(CopyStep::Append, "network")),
            ["unknown", "append", "network"],
        ),
        (
            "mail_unsubscribe",
            &newsletter,
            SentCopy::SavedWithoutId(failed(CopyStep::Append, "protocol")),
            ["saved_without_id", "append", "protocol"],
        ),
    ];
    for (tool, arguments, sent_copy, [outcome, step, kind]) in cases {
        let capture = Capture::default();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
        let backend = Failing {
            error: CoreError::Network,
            sent_copy: Some(sent_copy),
        };
        let server = IbridgeServer::read_write(account(), Arc::new(backend))
            .with_log_ref("account-reference-7");
        let client = serve(server).await;
        let result = call(&client, tool, arguments.clone())
            .await
            .expect("an accepted send is a result");
        assert_eq!(result.is_error, Some(false), "{outcome}: {result:?}");

        let logged = failures(&capture);
        assert_eq!(logged.len(), 1, "{outcome}: one event, got {logged:?}");
        assert_eq!(logged[0].level, Level::WARN);
        let fields: Vec<(&str, &str)> = logged[0]
            .fields
            .iter()
            .filter(|(name, _)| *name != "message")
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(
            fields,
            [
                ("account", "account-reference-7"),
                ("kind", kind),
                ("sent_copy", outcome),
                ("step", step),
                ("tool", tool),
            ],
            "{outcome}: these fields and no others"
        );
        let everything = format!("{:?}", capture.events());
        for secret in [
            "private-person",
            "salary-subject-line",
            "hunter2",
            "transmitted-id",
            "icloud.com",
        ] {
            assert!(
                !everything.contains(secret),
                "{secret} reached the log: {everything}"
            );
        }
    }
}

#[tokio::test]
async fn a_saved_sent_copy_logs_nothing() {
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let backend = Failing {
        error: CoreError::Network,
        sent_copy: Some(SentCopy::Saved(MessageId {
            mailbox: ibridge_core::MailboxPath::try_from("Sent Messages").expect("mailbox"),
            validity: ibridge_core::UidValidity::try_from(7).expect("validity"),
            uid: Uid::try_from(9).expect("uid"),
        })),
    };
    let client = serve(IbridgeServer::read_write(account(), Arc::new(backend))).await;
    call(
        &client,
        "mail_send",
        serde_json::json!({ "to": ["bob@example.com"], "subject": "Hi", "body": "Hello" }),
    )
    .await
    .expect("sent");
    assert!(
        failures(&capture).is_empty(),
        "nothing to report: {:?}",
        capture.events()
    );
}
