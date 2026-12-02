// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ibridge_core::{
    AppleId, CoreError, Draft, FlagChange, MailSearch, Mailbox, MailboxPath, MessageId, Uid,
    UidValidity, UnsubscribeMethod, encode,
};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::Tool;

use crate::account::{AccountSnapshot, ServiceStatus};
use crate::calendar_tools::NoCalendar;
use crate::dto::{SearchParams, SendParams, UnsubscribeParams};
use crate::handler::IbridgeServer;
use crate::mail_api::{MailApi, MailBody, MailDest, MailHitPage, MailPart, SentMail, Unsubscribed};

const READS: &[&str] = &[
    "account_status",
    "mail_get_attachment",
    "mail_get_message",
    "mail_list_mailboxes",
    "mail_search",
];

const WRITES: &[&str] = &[
    "mail_create_draft",
    "mail_move",
    "mail_send",
    "mail_set_flags",
    "mail_unsubscribe",
];

fn account() -> AccountSnapshot {
    AccountSnapshot {
        apple_id: AppleId::try_from("ada@icloud.com").expect("apple id"),
        mail: ServiceStatus::On,
        calendar: ServiceStatus::Off {
            reason: "calendar login failed".to_owned(),
        },
        contacts: ServiceStatus::On,
    }
}

fn names_of(tools: Vec<Tool>) -> Vec<String> {
    tools
        .into_iter()
        .map(|tool| tool.name.into_owned())
        .collect()
}

fn require<'a>(tools: &'a [Tool], name: &str) -> &'a Tool {
    tools
        .iter()
        .find(|tool| tool.name == name)
        .unwrap_or_else(|| panic!("missing {name}"))
}

fn unsupported<T>() -> Result<T, CoreError> {
    Err(CoreError::Unsupported("idle"))
}

macro_rules! idle_mail {
    () => {
        idle_mail!(@rest);
        async fn send(&self, _draft: &Draft) -> Result<SentMail, CoreError> {
            unsupported()
        }
    };
    (@rest) => {
        async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
            unsupported()
        }
        async fn get_message(
            &self,
            _id: &MessageId,
            _offset: usize,
        ) -> Result<MailBody, CoreError> {
            unsupported()
        }
        async fn get_attachment(
            &self,
            _id: &MessageId,
            _part: &str,
            _offset: usize,
            _read: ibridge_core::AttachmentRead,
        ) -> Result<MailPart, CoreError> {
            unsupported()
        }
        async fn create_draft(&self, _draft: &Draft) -> Result<MessageId, CoreError> {
            unsupported()
        }
        async fn move_message(
            &self,
            _id: &MessageId,
            _destination: &MailDest,
        ) -> Result<(), CoreError> {
            unsupported()
        }
        async fn set_flags(&self, _id: &MessageId, _flags: &FlagChange) -> Result<(), CoreError> {
            unsupported()
        }
    };
}

struct Idle;

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the idle backend returns without waiting"
)]
impl MailApi for Idle {
    idle_mail!();

    async fn search(&self, _query: &MailSearch) -> Result<MailHitPage, CoreError> {
        Ok(MailHitPage {
            messages: Vec::new(),
            next_cursor: None,
            warnings: 0,
        })
    }
}

struct GateProbe {
    current: AtomicUsize,
    peak: AtomicUsize,
    release: tokio::sync::watch::Receiver<bool>,
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "unused mail methods return without waiting; search waits on the gate"
)]
impl MailApi for GateProbe {
    idle_mail!();

    async fn search(&self, _query: &MailSearch) -> Result<MailHitPage, CoreError> {
        let now = self.current.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        let mut release = self.release.clone();
        while !*release.borrow() {
            if release.changed().await.is_err() {
                break;
            }
        }
        self.current.fetch_sub(1, Ordering::SeqCst);
        Ok(MailHitPage {
            messages: Vec::new(),
            next_cursor: None,
            warnings: 0,
        })
    }
}

#[test]
fn tools_list_snapshot() {
    let server = IbridgeServer::read_write(account(), Arc::new(Idle));
    let tools = server.tools();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    for name in READS.iter().chain(WRITES) {
        assert!(names.contains(name), "missing {name} in {names:?}");
    }
    for tool in &tools {
        assert!(
            tool.description
                .as_ref()
                .is_some_and(|text| !text.is_empty()),
            "{} has no description",
            tool.name
        );
        assert!(
            tool.output_schema.is_some(),
            "{} has no output schema",
            tool.name
        );
        assert!(
            tool.annotations.is_some(),
            "{} has no annotations",
            tool.name
        );
    }
    insta::assert_json_snapshot!(tools);
}

#[test]
fn calendar_tools_list_snapshot() {
    let tools: Vec<Tool> = IbridgeServer::read_write(account(), Arc::new(Idle))
        .with_calendar(Arc::new(NoCalendar))
        .tools()
        .into_iter()
        .filter(|tool| tool.name.starts_with("calendar_") || tool.name.starts_with("reminders_"))
        .collect();
    for name in ["calendar_list_events", "reminders_list"] {
        let output = require(&tools, name)
            .output_schema
            .as_ref()
            .unwrap_or_else(|| panic!("{name} has no output schema"));
        assert!(
            output
                .get("properties")
                .and_then(|properties| properties.get("skipped"))
                .is_some(),
            "{name} reports the items it skipped"
        );
    }
    insta::assert_json_snapshot!(tools);
}

#[test]
fn every_mail_tool_has_a_title() {
    let tools = IbridgeServer::read_write(account(), Arc::new(Idle))
        .with_downloads(std::path::PathBuf::from("downloads"))
        .tools();
    assert!(
        tools.iter().any(|tool| tool.name == "mail_save_attachment"),
        "the download tool is part of this check"
    );
    for tool in &tools {
        assert!(
            tool.title.as_ref().is_some_and(|text| !text.is_empty()),
            "{} has no title",
            tool.name
        );
    }
}

#[test]
fn every_write_tool_is_destructive() {
    let tools = IbridgeServer::read_write(account(), Arc::new(Idle)).tools();
    for name in WRITES {
        let annotations = require(&tools, name)
            .annotations
            .as_ref()
            .unwrap_or_else(|| panic!("{name} has no annotations"));
        assert_eq!(annotations.read_only_hint, Some(false), "{name}");
        assert_eq!(annotations.destructive_hint, Some(true), "{name}");
    }
    let unsubscribe = require(&tools, "mail_unsubscribe")
        .annotations
        .as_ref()
        .expect("mail_unsubscribe annotations");
    assert_eq!(
        unsubscribe.idempotent_hint,
        Some(false),
        "a second unsubscribe sends a second email"
    );
    assert_eq!(unsubscribe.open_world_hint, Some(true));
    let flags = require(&tools, "mail_set_flags")
        .annotations
        .as_ref()
        .expect("mail_set_flags annotations");
    assert_eq!(flags.idempotent_hint, Some(true));
    for name in READS {
        let annotations = require(&tools, name)
            .annotations
            .as_ref()
            .unwrap_or_else(|| panic!("{name} has no annotations"));
        assert_eq!(annotations.read_only_hint, Some(true), "{name}");
        assert_eq!(
            annotations.destructive_hint,
            Some(false),
            "{name} must set destructive_hint false, not leave the default"
        );
    }
    let status = require(&tools, "account_status")
        .annotations
        .as_ref()
        .expect("account_status annotations");
    assert_eq!(status.open_world_hint, Some(false));
}

#[tokio::test]
async fn read_only_mode_hides_writes() {
    let writable = IbridgeServer::read_write(account(), Arc::new(Idle));
    let read_only = IbridgeServer::read_only(account(), Arc::new(Idle));
    let shown = names_of(writable.tools());
    for name in READS.iter().chain(WRITES) {
        assert!(
            shown.iter().any(|got| got == name),
            "read-write list missing {name}"
        );
    }
    let hidden = names_of(read_only.tools());
    for name in READS {
        assert!(
            hidden.iter().any(|got| got == name),
            "read-only list missing {name}"
        );
    }
    for name in WRITES {
        assert!(
            !hidden.iter().any(|got| got == name),
            "read-only list still shows {name}"
        );
    }
    let error = read_only
        .mail_send(Parameters(SendParams::default()))
        .await
        .expect_err("read-only send is rejected");
    let rendered = error.to_string();
    assert!(
        rendered.contains("tool not found"),
        "read-only send should report tool not found, got {rendered}"
    );
    let error = read_only
        .mail_unsubscribe(Parameters(UnsubscribeParams::default()))
        .await
        .expect_err("read-only unsubscribe is rejected");
    assert!(
        error.to_string().contains("tool not found"),
        "read-only unsubscribe should report tool not found, got {error}"
    );
}

#[tokio::test]
async fn account_status_reports_disabled_service_reason() {
    let server = IbridgeServer::read_write(account(), Arc::new(Idle));
    let result = server.account_status().await.expect("account status");
    assert_eq!(result.is_error, Some(false));
    let text: String = result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.clone()))
        .collect();
    assert!(text.contains("ada@icloud.com"), "{text}");
    assert!(text.contains("calendar login failed"), "{text}");
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
}

#[tokio::test]
async fn per_account_semaphore_caps_4() {
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let mail = Arc::new(GateProbe {
        current: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
        release: release_rx,
    });
    let server = IbridgeServer::read_write(account(), Arc::clone(&mail));
    let mut tasks = Vec::new();
    for _ in 0..5 {
        let server = server.clone();
        tasks.push(tokio::spawn(async move {
            server
                .mail_search(Parameters(SearchParams {
                    limit: 25,
                    ..SearchParams::default()
                }))
                .await
        }));
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while mail.current.load(Ordering::SeqCst) < 4 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "fewer than 4 calls entered the backend"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let peak = mail.peak.load(Ordering::SeqCst);
    let _sent = release_tx.send(true);
    for task in tasks {
        task.await.expect("search task").expect("search result");
    }
    assert_eq!(peak, 4, "a fifth call ran beside the first four");
}

/// A backend whose send, unsubscribe and search fail with one error.
struct Failing(CoreError);

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the failing backend returns without waiting"
)]
impl MailApi for Failing {
    idle_mail!(@rest);

    async fn search(&self, _query: &MailSearch) -> Result<MailHitPage, CoreError> {
        Err(self.0.clone())
    }

    async fn send(&self, _draft: &Draft) -> Result<SentMail, CoreError> {
        Err(self.0.clone())
    }

    async fn unsubscribe(
        &self,
        _id: &MessageId,
        _method: Option<UnsubscribeMethod>,
    ) -> Result<Unsubscribed, CoreError> {
        Err(self.0.clone())
    }
}

fn failing_server(error: CoreError) -> IbridgeServer<Failing> {
    IbridgeServer::read_write(account(), Arc::new(Failing(error)))
}

fn send_params() -> SendParams {
    SendParams {
        to: vec!["bob@example.com".to_owned()],
        subject: "Picnic".to_owned(),
        body: "Bring napkins.".to_owned(),
        ..SendParams::default()
    }
}

fn unsubscribe_params() -> UnsubscribeParams {
    let id = MessageId {
        mailbox: MailboxPath::try_from("INBOX").expect("mailbox"),
        validity: UidValidity::try_from(7).expect("validity"),
        uid: Uid::try_from(9).expect("uid"),
    };
    UnsubscribeParams {
        id: encode(&id),
        ..UnsubscribeParams::default()
    }
}

fn tool_error_text(result: Result<rmcp::model::CallToolResult, rmcp::model::ErrorData>) -> String {
    let result = result.expect("a tool error, not a protocol error");
    assert_eq!(result.is_error, Some(true), "the result is a tool error");
    result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.clone()))
        .collect()
}

#[tokio::test]
async fn a_failed_send_reaches_the_model_as_a_readable_tool_error() {
    let not_sent = failing_server(CoreError::SendNotSent)
        .mail_send(Parameters(send_params()))
        .await;
    let not_sent = tool_error_text(not_sent);
    let unconfirmed = failing_server(CoreError::SendUnconfirmed)
        .mail_send(Parameters(send_params()))
        .await;
    let unconfirmed = tool_error_text(unconfirmed);
    assert_ne!(not_sent, unconfirmed, "the two failures read differently");
    assert!(
        unconfirmed.contains("Sent Messages"),
        "an unconfirmed send says to check Sent Messages, got {unconfirmed}"
    );
}

#[tokio::test]
async fn a_failed_unsubscribe_email_reaches_the_model_as_a_readable_tool_error() {
    let not_sent = failing_server(CoreError::SendNotSent)
        .mail_unsubscribe(Parameters(unsubscribe_params()))
        .await;
    let not_sent = tool_error_text(not_sent);
    let unconfirmed = failing_server(CoreError::SendUnconfirmed)
        .mail_unsubscribe(Parameters(unsubscribe_params()))
        .await;
    let unconfirmed = tool_error_text(unconfirmed);
    assert_ne!(not_sent, unconfirmed);
    assert!(
        unconfirmed.contains("Sent Messages"),
        "an unconfirmed unsubscribe email says to check Sent Messages, got {unconfirmed}"
    );
}

#[tokio::test]
async fn a_rate_limit_from_any_tool_is_a_tool_error_with_the_wait() {
    let limited = CoreError::RateLimited {
        retry_after: Some(std::time::Duration::from_mins(42)),
    };
    let from_send = failing_server(limited.clone())
        .mail_send(Parameters(send_params()))
        .await;
    assert!(tool_error_text(from_send).contains("42"), "send");
    let from_unsubscribe = failing_server(limited.clone())
        .mail_unsubscribe(Parameters(unsubscribe_params()))
        .await;
    assert!(
        tool_error_text(from_unsubscribe).contains("42"),
        "unsubscribe"
    );
    let from_search = failing_server(limited)
        .mail_search(Parameters(SearchParams::default()))
        .await;
    assert!(tool_error_text(from_search).contains("42"), "search");
}

#[tokio::test]
async fn a_network_failure_in_a_read_tool_stays_an_internal_error() {
    let error = failing_server(CoreError::Network)
        .mail_search(Parameters(SearchParams::default()))
        .await
        .expect_err("a read that cannot reach the server is an internal error");
    assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
}
