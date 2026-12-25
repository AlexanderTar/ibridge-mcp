// SPDX-License-Identifier: Apache-2.0

//! Mail tools through a real MCP client, over the real IMAP pool and the scripted IMAP fake:
//! which mailbox a caller's name reaches, what a name that matches nothing says, and what a
//! refusal or a lost connection from iCloud looks like to the model. The fake answers a clean
//! tagged `NO` to a name it does not have, like iCloud.

use std::sync::Arc;

use ibridge_auth::Credentials;
use ibridge_core::{
    AppleId, Attachment, AttachmentRead, CoreError, Draft, FlagChange, MailSearch, Mailbox,
    MailboxPath, MessageId, Uid, UidValidity, UnsubscribeMethod, encode,
};
use ibridge_mail::{Connect, ImapPool, MailSession, SmtpClient};
use ibridge_server::{
    AccountSnapshot, IbridgeServer, MailApi, MailBody, MailDest, MailHitPage, MailPart, SentMail,
    ServiceStatus, Unsubscribed,
};
use ibridge_testkit::imap_fake::{FakeImap, FakeScript, REFUSAL_TEXT};
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use tokio::io::DuplexStream;

/// The IMAP fake as a connector.
struct Fake(FakeImap);

impl Connect for Fake {
    type Stream = DuplexStream;

    fn connect(&self) -> impl Future<Output = std::io::Result<Self::Stream>> + Send {
        std::future::ready(Ok(self.0.connect()))
    }
}

/// The mail backend: search and move go to the real session, nothing else is used.
struct Backend(MailSession<Fake>);

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the unused calls answer without waiting"
)]
impl MailApi for Backend {
    async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
        self.0.imap().list_mailboxes().await
    }

    async fn search(&self, query: &MailSearch) -> Result<MailHitPage, CoreError> {
        let page = self.0.imap().search(query).await?;
        Ok(MailHitPage {
            messages: page.messages,
            next_cursor: page.next_cursor,
            warnings: page.warnings,
        })
    }

    async fn get_message(&self, id: &MessageId, offset: usize) -> Result<MailBody, CoreError> {
        let fetched = self.0.imap().get_message(id, offset).await?;
        Ok(MailBody {
            message: fetched.message,
            next_offset: fetched.next_offset,
        })
    }

    async fn get_attachment(
        &self,
        _id: &MessageId,
        _part: &str,
        _offset: usize,
        _read: AttachmentRead,
    ) -> Result<MailPart, CoreError> {
        Err(CoreError::Unsupported("not used"))
    }

    async fn get_attachment_bytes(
        &self,
        _id: &MessageId,
        _part: &str,
    ) -> Result<Attachment, CoreError> {
        Err(CoreError::Unsupported("not used"))
    }

    async fn create_draft(&self, _draft: &Draft) -> Result<MessageId, CoreError> {
        Err(CoreError::Unsupported("not used"))
    }

    async fn send(&self, _draft: &Draft) -> Result<SentMail, CoreError> {
        Err(CoreError::Unsupported("not used"))
    }

    async fn unsubscribe(
        &self,
        _id: &MessageId,
        _method: Option<UnsubscribeMethod>,
    ) -> Result<Unsubscribed, CoreError> {
        Err(CoreError::Unsupported("not used"))
    }

    async fn move_message(&self, id: &MessageId, destination: &MailDest) -> Result<(), CoreError> {
        match destination {
            MailDest::Path(path) => self.0.move_to(id, path).await,
            MailDest::Role(role) => self.0.move_to_role(id, *role).await,
            _ => Err(CoreError::Unsupported("not used")),
        }
    }

    async fn set_flags(&self, id: &MessageId, flags: &FlagChange) -> Result<(), CoreError> {
        self.0.set_flags(id, flags).await
    }
}

type Client = RunningService<RoleClient, ()>;

async fn client() -> (FakeImap, Client) {
    client_of(FakeScript::default()).await
}

async fn client_of(script: FakeScript) -> (FakeImap, Client) {
    let fake = FakeImap::spawn(script);
    let credentials = || {
        Credentials::new(
            AppleId::try_from("ada@icloud.com").expect("apple id"),
            "test-secret",
        )
    };
    let session = MailSession::new(
        ImapPool::new(credentials(), Fake(fake.clone())),
        SmtpClient::icloud(credentials()),
    );
    let account = AccountSnapshot {
        apple_id: AppleId::try_from("ada@icloud.com").expect("apple id"),
        mail: ServiceStatus::On,
        calendar: ServiceStatus::On,
        contacts: ServiceStatus::On,
    };
    let server = IbridgeServer::read_write(account, Arc::new(Backend(session)));
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("server starts");
        let _quit = running.waiting().await;
    });
    (fake, ().serve(client_io).await.expect("client starts"))
}

async fn call(client: &Client, tool: &'static str, arguments: serde_json::Value) -> Reply {
    let mut params = CallToolRequestParams::new(tool);
    params.arguments = arguments.as_object().cloned();
    match client.call_tool(params).await {
        Ok(result) => Reply::Result(result),
        Err(error) => Reply::Failed(error.to_string()),
    }
}

/// What a call came back as.
#[derive(Debug)]
enum Reply {
    /// A tool result, flagged as an error or not.
    Result(CallToolResult),
    /// A JSON-RPC failure, such as `-32603` internal error.
    Failed(String),
}

impl Reply {
    fn succeeded(&self) -> bool {
        matches!(self, Self::Result(result) if result.is_error != Some(true))
    }

    /// The text of a tool error, `None` for a success or a JSON-RPC failure.
    fn tool_error(&self) -> Option<String> {
        let Self::Result(result) = self else {
            return None;
        };
        (result.is_error == Some(true)).then(|| {
            result
                .content
                .iter()
                .filter_map(|block| block.as_text().map(|text| text.text.clone()))
                .collect()
        })
    }
}

fn inbox_message() -> String {
    encode(&MessageId {
        mailbox: MailboxPath::try_from("INBOX").expect("inbox"),
        validity: UidValidity::try_from(1).expect("validity"),
        uid: Uid::try_from(4).expect("uid"),
    })
}

fn search_by_name(name: &str) -> serde_json::Value {
    serde_json::json!({ "mailbox": name })
}

fn search_by_role(role: &str) -> serde_json::Value {
    serde_json::json!({ "role": role })
}

fn move_by_name(name: &str) -> serde_json::Value {
    serde_json::json!({ "id": inbox_message(), "mailbox": name })
}

fn move_by_role(role: &str) -> serde_json::Value {
    serde_json::json!({ "id": inbox_message(), "role": role })
}

/// What the fake saw `SELECT`ed or moved to, in order, with the command word first.
fn lines_with(fake: &FakeImap, word: &str) -> Vec<String> {
    fake.lines()
        .into_iter()
        .filter(|line| line.split_whitespace().any(|part| part == word))
        .collect()
}

/// A name that is not exact, or a role in another case, still reaches the mailbox the caller
/// meant. `fake_saw` is the command the server must have received, quotes removed.
#[tokio::test]
async fn a_mailbox_name_that_is_not_exact_reaches_the_mailbox_the_caller_meant() {
    let cases: Vec<(&str, &str, serde_json::Value, &str)> = vec![
        (
            "mail_search",
            "Sent",
            search_by_name("Sent"),
            "SELECT Sent Messages",
        ),
        (
            "mail_search",
            "sent messages in lower case",
            search_by_name("sent messages"),
            "SELECT Sent Messages",
        ),
        (
            "mail_search",
            "Sent Items",
            search_by_name("Sent Items"),
            "SELECT Sent Messages",
        ),
        (
            "mail_search",
            "Trash",
            search_by_name("Trash"),
            "SELECT Deleted Messages",
        ),
        (
            "mail_search",
            "a unique case difference",
            search_by_name("junk"),
            "SELECT Junk",
        ),
        (
            "mail_search",
            "Drafts in lower case",
            search_by_name("drafts"),
            "SELECT Drafts",
        ),
        (
            "mail_search",
            "role SENT",
            search_by_role("SENT"),
            "SELECT Sent Messages",
        ),
        (
            "mail_search",
            "role Trash",
            search_by_role("Trash"),
            "SELECT Deleted Messages",
        ),
        (
            "mail_move",
            "Sent",
            move_by_name("Sent"),
            "UID MOVE 4 Sent Messages",
        ),
        (
            "mail_move",
            "sent messages in lower case",
            move_by_name("sent messages"),
            "UID MOVE 4 Sent Messages",
        ),
        (
            "mail_move",
            "Trash",
            move_by_name("Trash"),
            "UID MOVE 4 Deleted Messages",
        ),
        (
            "mail_move",
            "a unique case difference",
            move_by_name("archive"),
            "UID MOVE 4 Archive",
        ),
        (
            "mail_move",
            "role SENT",
            move_by_role("SENT"),
            "UID MOVE 4 Sent Messages",
        ),
    ];
    let mut failures = Vec::new();
    for (tool, what, arguments, fake_saw) in cases {
        let (fake, client) = client().await;
        let reply = call(&client, tool, arguments).await;
        let saw = fake
            .lines()
            .iter()
            .any(|line| line.replace('"', "").contains(fake_saw));
        if !reply.succeeded() || !saw {
            failures.push(format!(
                "{tool} {what}: reply {reply:?}; server saw {fake_saw:?}: {saw}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A name that matches no mailbox gets a tool error the model can act on: it lists the real
/// paths and says a role can be named instead. It is never a JSON-RPC internal error.
#[tokio::test]
async fn a_mailbox_that_does_not_exist_is_a_tool_error_listing_the_real_ones() {
    let cases = [
        ("mail_search", search_by_name("Receipts")),
        ("mail_move", move_by_name("Receipts")),
    ];
    let mut failures = Vec::new();
    for (tool, arguments) in cases {
        let (fake, client) = client().await;
        let reply = call(&client, tool, arguments).await;
        let Some(text) = reply.tool_error() else {
            failures.push(format!("{tool}: expected a tool error, got {reply:?}"));
            continue;
        };
        let lists_real = ["INBOX", "Sent Messages", "Deleted Messages", "Notes"]
            .iter()
            .all(|path| text.contains(path));
        if !lists_real || !text.contains("role") {
            failures.push(format!(
                "{tool}: the error must list the real paths and name the role option, got {text:?}"
            ));
        }
        if !lines_with(&fake, "STATUS").is_empty() {
            failures.push(format!(
                "{tool}: finding the real paths needs LIST only, not a STATUS per mailbox"
            ));
        }
        if tool == "mail_move" && !lines_with(&fake, "STORE").is_empty() {
            failures.push(format!("{tool}: a refused move must not delete anything"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A role name outside the seven stays a bad argument, whatever its case.
#[tokio::test]
async fn a_role_that_is_not_one_of_the_seven_is_still_invalid_params() {
    let (_fake, client) = client().await;
    let reply = call(&client, "mail_search", search_by_role("Spam folder")).await;
    assert!(
        matches!(&reply, Reply::Failed(text) if text.contains("-32602")),
        "an unknown role is invalid params, got {reply:?}"
    );
}

/// The usual call, an exact path, asks the server for nothing more than the search or move.
#[tokio::test]
async fn an_exact_mailbox_path_costs_no_mailbox_listing() {
    let (fake, client) = client().await;
    let searched = call(&client, "mail_search", search_by_name("Sent Messages")).await;
    let moved = call(&client, "mail_move", move_by_name("Sent Messages")).await;
    assert!(
        searched.succeeded() && moved.succeeded(),
        "{searched:?} {moved:?}"
    );
    assert!(
        !fake.commands().contains(&"LIST"),
        "no LIST for an exact path, got {:?}",
        fake.commands()
    );
}

fn get_message() -> serde_json::Value {
    serde_json::json!({ "id": inbox_message() })
}

fn set_seen() -> serde_json::Value {
    serde_json::json!({ "id": inbox_message(), "seen": true })
}

/// Every reply that must be a readable tool error, and none of them may carry the server's
/// own words.
fn readable_tool_errors(replies: Vec<(String, Reply)>) {
    let mut failures = Vec::new();
    for (what, reply) in replies {
        match reply.tool_error() {
            None => failures.push(format!("{what}: expected a tool error, got {reply:?}")),
            Some(text) if text.contains(REFUSAL_TEXT) => {
                failures.push(format!("{what}: server text reached the model: {text:?}"));
            }
            Some(_) => {}
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A clean `NO` from iCloud on any step of a mail tool says that iCloud refused, and never
/// repeats what the server wrote.
#[tokio::test]
async fn a_refusal_from_icloud_is_a_readable_tool_error_without_server_text() {
    let cases: Vec<(&str, serde_json::Value, Vec<&'static str>, &str)> = vec![
        (
            "mail_search",
            serde_json::json!({}),
            vec!["SELECT"],
            "SELECT",
        ),
        (
            "mail_search",
            serde_json::json!({}),
            vec!["SEARCH"],
            "SEARCH",
        ),
        ("mail_get_message", get_message(), vec!["FETCH"], "FETCH"),
        ("mail_set_flags", set_seen(), vec!["STORE"], "STORE"),
        (
            "mail_move",
            move_by_name("Archive"),
            vec!["MOVE", "COPY"],
            "MOVE and COPY",
        ),
    ];
    let mut replies = Vec::new();
    for (tool, arguments, refuse, what) in cases {
        let (_fake, client) = client_of(FakeScript {
            refuse,
            ..FakeScript::default()
        })
        .await;
        replies.push((
            format!("{tool} refused at {what}"),
            call(&client, tool, arguments).await,
        ));
    }
    readable_tool_errors(replies);
}

/// A connection that drops in the middle of a read is a tool error that says to try again,
/// not an internal error.
#[tokio::test]
async fn a_lost_connection_in_a_read_tool_is_a_readable_tool_error() {
    let cases = [
        ("mail_search", serde_json::json!({}), "SEARCH"),
        ("mail_get_message", get_message(), "FETCH"),
    ];
    let mut replies = Vec::new();
    for (tool, arguments, dropped_at) in cases {
        let (_fake, client) = client_of(FakeScript {
            drop_on: Some(dropped_at),
            ..FakeScript::default()
        })
        .await;
        replies.push((
            format!("{tool} dropped at {dropped_at}"),
            call(&client, tool, arguments).await,
        ));
    }
    readable_tool_errors(replies);
}
