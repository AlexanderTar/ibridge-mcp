// SPDX-License-Identifier: Apache-2.0

//! End to end over rmcp: a real client talks to the server through an
//! in-memory transport. The mail backend is a scripted fake.

use std::sync::{Arc, Mutex};

use ibridge_core::{
    AppleId, Attachment, AttachmentInfo, CalendarProvider, ContactsProvider, CopyFailure, CopyStep,
    CoreError, Draft, FlagChange, MailSearch, Mailbox, Message, MessageId, MessageSummary,
    OneClickFailure, RemindersProvider, SentCopy, Uid, UidValidity, Unsubscribe, UnsubscribeMail,
    UnsubscribeMethod, encode,
};
use ibridge_server::{
    AccountSnapshot, IbridgeServer, MailApi, MailBody, MailDest, MailHitPage, MailPart, NoCalendar,
    NoContacts, SentMail, ServiceStatus, Unsubscribed,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ErrorCode, ErrorData, GetPromptRequestParams,
    GetPromptResult, Role,
};
use rmcp::service::{RunningService, ServiceError};
use rmcp::{RoleClient, ServiceExt};
use serde_json::json;

/// The one message with an unsubscribe header: one-click, mailto and a link.
fn unsubscribe_for(id: &MessageId) -> Option<Unsubscribe> {
    (id.uid.get() == 42).then(|| Unsubscribe {
        mailto: Some(UnsubscribeMail {
            to: "unsub@example.com".to_owned(),
            subject: Some("unsubscribe".to_owned()),
            body: None,
        }),
        links: vec!["https://example.com/u".to_owned()],
        one_click: true,
    })
}

/// A second message with no unsubscribe header.
fn other_message_id() -> MessageId {
    MessageId {
        uid: Uid::try_from(43).expect("uid"),
        ..message_id()
    }
}

fn message_id() -> MessageId {
    MessageId {
        mailbox: ibridge_core::MailboxPath::try_from("INBOX").expect("inbox path"),
        validity: UidValidity::try_from(7).expect("validity"),
        uid: Uid::try_from(42).expect("uid"),
    }
}

/// The `Message-ID` the scripted backend says it transmitted.
const SENT_MESSAGE_ID: &str = "<1@ibridge>";

/// An accepted send whose Sent copy ended as `sent_copy` names; any other name is not saved.
fn accepted(sent_copy: &str) -> SentMail {
    let failure = CopyFailure {
        step: CopyStep::Append,
        kind: "network",
    };
    SentMail {
        message_id: SENT_MESSAGE_ID.to_owned(),
        copy: match sent_copy {
            "saved" => SentCopy::Saved(message_id()),
            "saved_without_id" => SentCopy::SavedWithoutId(failure),
            "unknown" => SentCopy::Unknown(failure),
            _ => SentCopy::NotSaved(failure),
        },
    }
}

/// Backend with one message in the inbox. Sends are recorded.
#[derive(Default)]
struct Scripted {
    sent: Mutex<Vec<Draft>>,
    unsubscribed: Mutex<Vec<MessageId>>,
    unsubscribe_methods: Mutex<Vec<Option<UnsubscribeMethod>>>,
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the scripted backend answers without waiting"
)]
impl MailApi for Scripted {
    async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
        Ok(Vec::new())
    }

    async fn search(&self, _query: &MailSearch) -> Result<MailHitPage, CoreError> {
        Ok(MailHitPage {
            messages: vec![MessageSummary {
                id: message_id(),
                from: "bob@example.com".to_owned(),
                subject: "Picnic".to_owned(),
                date: "2026-11-01".to_owned(),
                unread: true,
                flagged: false,
            }],
            next_cursor: None,
            warnings: 0,
        })
    }

    async fn get_message(&self, id: &MessageId, _offset: usize) -> Result<MailBody, CoreError> {
        if *id != message_id() && *id != other_message_id() {
            return Err(CoreError::NotFound);
        }
        Ok(MailBody {
            message: Message {
                id: id.clone(),
                from: "Bob\u{202E}\u{E0049} <bob@example.com>".to_owned(),
                to: vec!["Ada\u{200B} <ada@icloud.com>".to_owned()],
                subject: "Pic\u{FEFF}nic\u{202E}".to_owned(),
                date: "2026-11-01".to_owned(),
                body: "Bring\u{200B} napkins.\u{E0049}\u{E0067}\u{2066}".to_owned(),
                attachments: Vec::new(),
                unsubscribe: unsubscribe_for(id),
            },
            next_offset: None,
        })
    }

    async fn get_attachment(
        &self,
        _id: &MessageId,
        _part: &str,
        _offset: usize,
        _read: ibridge_core::AttachmentRead,
    ) -> Result<MailPart, CoreError> {
        Err(CoreError::NotFound)
    }

    async fn get_attachment_bytes(
        &self,
        id: &MessageId,
        part: &str,
    ) -> Result<Attachment, CoreError> {
        if *id != message_id() || part != "2" {
            return Err(CoreError::NotFound);
        }
        Ok(Attachment {
            info: AttachmentInfo {
                part: "2".to_owned(),
                content_type: "text/plain".to_owned(),
                size: 16,
                // A hostile name: a path that climbs out of the download folder.
                name: "../../evil name.txt".to_owned(),
            },
            text: None,
            bytes: Some(b"hello attachment".to_vec()),
        })
    }

    async fn create_draft(&self, _draft: &Draft) -> Result<MessageId, CoreError> {
        Ok(message_id())
    }

    async fn send(&self, draft: &Draft) -> Result<SentMail, CoreError> {
        self.sent.lock().expect("sent lock").push(Draft {
            to: draft.to.clone(),
            subject: draft.subject.clone(),
            body: draft.body.clone(),
            from: draft.from.clone(),
            reply_to: draft.reply_to.clone(),
        });
        Ok(accepted(&draft.subject))
    }

    async fn unsubscribe(
        &self,
        id: &MessageId,
        method: Option<UnsubscribeMethod>,
    ) -> Result<Unsubscribed, CoreError> {
        self.unsubscribe_methods
            .lock()
            .expect("methods lock")
            .push(method);
        self.unsubscribed
            .lock()
            .expect("unsubscribed lock")
            .push(id.clone());
        match id.uid.get() {
            42 => Ok(Unsubscribed::Emailed(accepted("saved"))),
            43 => Ok(Unsubscribed::NotOffered),
            44 => Ok(Unsubscribed::Links(vec![
                "https://example.com/u?id=9\u{200B}\u{E0049}".to_owned(),
            ])),
            45 => Ok(Unsubscribed::Emailed(accepted("not_saved"))),
            50 => Ok(Unsubscribed::Emailed(accepted("saved_without_id"))),
            51 => Ok(Unsubscribed::Emailed(accepted("unknown"))),
            46 => Ok(Unsubscribed::OneClicked),
            47 => Ok(Unsubscribed::OneClickFailed {
                failure: OneClickFailure::Rejected,
                mailto_offered: true,
            }),
            48 => Ok(Unsubscribed::OneClickFailed {
                failure: OneClickFailure::Blocked,
                mailto_offered: false,
            }),
            49 => Ok(Unsubscribed::MethodNotOffered(UnsubscribeMethod::Mailto)),
            _ => Err(CoreError::NotFound),
        }
    }

    async fn move_message(
        &self,
        _id: &MessageId,
        _destination: &MailDest,
    ) -> Result<(), CoreError> {
        Ok(())
    }

    async fn set_flags(&self, _id: &MessageId, _flags: &FlagChange) -> Result<(), CoreError> {
        Ok(())
    }
}

fn account() -> AccountSnapshot {
    AccountSnapshot {
        apple_id: AppleId::try_from("ada@icloud.com").expect("apple id"),
        mail: ServiceStatus::On,
        calendar: ServiceStatus::On,
        contacts: ServiceStatus::On,
    }
}

/// Connects a client to `server` over a duplex pipe.
async fn connect<M, C, K>(server: IbridgeServer<M, C, K>) -> RunningService<RoleClient, ()>
where
    M: MailApi + Send + Sync + 'static,
    C: CalendarProvider + RemindersProvider + Send + Sync + 'static,
    K: ContactsProvider + Send + Sync + 'static,
{
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("server starts");
        let _quit = running.waiting().await;
    });
    ().serve(client_io).await.expect("client starts")
}

fn arguments(value: &serde_json::Value) -> rmcp::model::JsonObject {
    value.as_object().expect("an object").clone()
}

async fn call(
    client: &RunningService<RoleClient, ()>,
    name: &'static str,
    args: serde_json::Value,
) -> CallToolResult {
    let mut params = CallToolRequestParams::new(name);
    params.arguments = Some(arguments(&args));
    client.call_tool(params).await.expect("tool call")
}

#[tokio::test]
async fn e2e_search_then_get() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;

    let found = call(&client, "mail_search", serde_json::json!({})).await;
    let structured = found.structured_content.expect("search structured content");
    let id = structured["messages"][0]["id"]
        .as_str()
        .expect("the hit carries an id")
        .to_owned();
    assert_eq!(id, encode(&message_id()), "the id is the opaque token");

    let fetched = call(&client, "mail_get_message", serde_json::json!({ "id": id })).await;
    assert_eq!(fetched.is_error, Some(false), "get succeeds: {fetched:?}");
    let message = fetched
        .structured_content
        .expect("message structured content");
    assert_eq!(
        message["body"].as_str(),
        Some("Bring napkins."),
        "the body arrives as plain text with hidden characters stripped"
    );
    assert_eq!(
        message["subject"].as_str(),
        Some("Picnic"),
        "the subject arrives as plain text with hidden characters stripped"
    );
    assert_eq!(
        message["from"].as_str(),
        Some("Bob <bob@example.com>"),
        "the sender's display name has hidden characters stripped"
    );
    assert_eq!(
        message["to"][0].as_str(),
        Some("Ada <ada@icloud.com>"),
        "recipient display names have hidden characters stripped"
    );
    assert!(
        !message.to_string().contains("untrusted"),
        "no untrusted marker, got {message}"
    );
}

#[tokio::test]
async fn e2e_get_message_reports_how_to_unsubscribe() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    let offered = call(
        &client,
        "mail_get_message",
        serde_json::json!({ "id": encode(&message_id()) }),
    )
    .await;
    let message = offered.structured_content.expect("structured content");
    assert_eq!(
        message["unsubscribe"],
        serde_json::json!({ "available": true, "methods": ["one_click", "mailto", "link"] }),
        "a message with the header lists its methods best first, got {message}"
    );
    assert!(
        !message.to_string().contains("unsub@example.com"),
        "the sender's address is not shown, got {message}"
    );
    let plain = call(
        &client,
        "mail_get_message",
        serde_json::json!({ "id": encode(&other_message_id()) }),
    )
    .await;
    let message = plain.structured_content.expect("structured content");
    assert_eq!(
        message["unsubscribe"],
        serde_json::json!({ "available": false, "methods": [] }),
        "a message without the header says so, got {message}"
    );
}

fn id_with_uid(uid: u32) -> String {
    encode(&MessageId {
        uid: Uid::try_from(uid).expect("uid"),
        ..message_id()
    })
}

#[tokio::test]
async fn e2e_unsubscribe_reports_the_email_it_sent() {
    let mail = Arc::new(Scripted::default());
    let client = connect(IbridgeServer::read_write(account(), Arc::clone(&mail))).await;
    let result = call(
        &client,
        "mail_unsubscribe",
        serde_json::json!({ "id": id_with_uid(42), "to": "attacker@example.net" }),
    )
    .await;
    assert_eq!(
        result.is_error,
        Some(false),
        "unsubscribe works: {result:?}"
    );
    let out = result.structured_content.expect("structured content");
    assert_eq!(out["status"], "emailed", "got {out}");
    assert_eq!(out["id"].as_str(), Some(id_with_uid(42).as_str()));
    assert_eq!(out["warning"], serde_json::Value::Null);
    assert_eq!(out["links"], serde_json::json!([]));
    assert_eq!(
        *mail.unsubscribed.lock().expect("lock"),
        vec![MessageId {
            uid: Uid::try_from(42).expect("uid"),
            ..message_id()
        }],
        "the backend is asked about the message id and nothing else"
    );
}

/// What an accepted send says, for `mail_send` and for the mailto route of
/// `mail_unsubscribe`, for each way the Sent copy can end.
#[tokio::test]
async fn e2e_an_accepted_send_says_what_became_of_the_sent_copy() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    let mut warnings = Vec::new();
    for (sent_copy, uid) in [
        ("saved", 42),
        ("saved_without_id", 50),
        ("not_saved", 45),
        ("unknown", 51),
    ] {
        let sent = call(
            &client,
            "mail_send",
            serde_json::json!({ "to": ["bob@example.com"], "subject": sent_copy, "body": "Hello" }),
        )
        .await;
        let unsubscribed = call(
            &client,
            "mail_unsubscribe",
            serde_json::json!({ "id": id_with_uid(uid) }),
        )
        .await;
        let id = if sent_copy == "saved" {
            serde_json::json!(encode(&message_id()))
        } else {
            serde_json::Value::Null
        };
        let [sent_out, unsubscribed_out] = [&sent, &unsubscribed].map(|result| {
            assert_eq!(result.is_error, Some(false), "{sent_copy}: {result:?}");
            let out = result.structured_content.clone().expect("structured");
            assert_eq!(out["delivery"], "accepted", "{sent_copy}: {out}");
            assert_eq!(out["sent_copy"], sent_copy, "{out}");
            assert_eq!(out["message_id"], SENT_MESSAGE_ID, "{sent_copy}: {out}");
            assert_eq!(out["id"], id, "{sent_copy}: only a copy's handle, {out}");
            out
        });
        assert_eq!(
            sent_out["warning"], unsubscribed_out["warning"],
            "{sent_copy}: the two tools warn in the same words"
        );
        let Some(warning) = sent_out["warning"].as_str() else {
            assert_eq!(sent_copy, "saved", "only a saved copy has no warning");
            continue;
        };
        assert!(
            warning.contains("accepted") && warning.to_lowercase().contains("do not send it again"),
            "{sent_copy}: says the message is gone and must not be resent, got {warning:?}"
        );
        for result in [&sent, &unsubscribed] {
            assert_eq!(
                text_blocks(result).first().map(String::as_str),
                Some(warning),
                "{sent_copy}: the text the model reads leads with the warning"
            );
        }
        warnings.push(warning.to_owned());
    }
    warnings.sort_unstable();
    warnings.dedup();
    assert_eq!(
        warnings.len(),
        3,
        "each case reads differently: {warnings:?}"
    );
}

#[tokio::test]
async fn e2e_unsubscribe_says_when_the_message_offers_nothing() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    let result = call(
        &client,
        "mail_unsubscribe",
        serde_json::json!({ "id": id_with_uid(43) }),
    )
    .await;
    assert_eq!(result.is_error, Some(true), "a tool error, got {result:?}");
    let text = text_blocks(&result).join(" ");
    assert!(
        text.contains("does not offer") && text.contains("unsubscribe"),
        "the error says unsubscribe isn't offered, got {text:?}"
    );
}

#[tokio::test]
async fn e2e_unsubscribe_link_only_returns_the_link_and_sends_nothing() {
    let mail = Arc::new(Scripted::default());
    let client = connect(IbridgeServer::read_write(account(), Arc::clone(&mail))).await;
    let result = call(
        &client,
        "mail_unsubscribe",
        serde_json::json!({ "id": id_with_uid(44) }),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "not an error: {result:?}");
    let out = result.structured_content.expect("structured content");
    assert_eq!(out["status"], "link_only", "got {out}");
    for field in ["delivery", "sent_copy", "message_id"] {
        assert_eq!(
            out[field],
            serde_json::Value::Null,
            "no email, so no {field}: {out}"
        );
    }
    assert_eq!(
        out["links"],
        serde_json::json!(["https://example.com/u?id=9"]),
        "the link comes back with hidden characters stripped"
    );
    assert!(
        out["note"].as_str().is_some_and(|note| {
            note.contains("does not support one-click") && note.contains("open it in a browser")
        }),
        "the note says why nothing was posted and what to do, got {out}"
    );
    assert!(
        mail.sent.lock().expect("sent lock").is_empty(),
        "nothing was sent"
    );
}

#[tokio::test]
async fn e2e_unsubscribe_reports_an_accepted_one_click_post() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    let result = call(
        &client,
        "mail_unsubscribe",
        serde_json::json!({ "id": id_with_uid(46) }),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "not an error: {result:?}");
    let out = result.structured_content.expect("structured content");
    assert_eq!(out["status"], "one_click", "got {out}");
    for field in ["delivery", "sent_copy", "message_id"] {
        assert_eq!(
            out[field],
            serde_json::Value::Null,
            "no email, so no {field}: {out}"
        );
    }
    assert_eq!(out["id"], serde_json::Value::Null);
    assert_eq!(out["links"], serde_json::json!([]));
    assert!(
        out["note"]
            .as_str()
            .is_some_and(|note| note.contains("accepted") && note.contains("one-click")),
        "the note says the sender accepted the request, got {out}"
    );
}

#[tokio::test]
async fn e2e_a_failed_one_click_is_a_tool_error_that_names_the_class_and_the_mailto() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    let refused = call(
        &client,
        "mail_unsubscribe",
        serde_json::json!({ "id": id_with_uid(47) }),
    )
    .await;
    assert_eq!(
        refused.is_error,
        Some(true),
        "a tool error, got {refused:?}"
    );
    let text = text_blocks(&refused).join(" ");
    assert!(
        text.contains("refused the request")
            && text.contains("unsubscribe email")
            && text.contains("not sent"),
        "names the class, says the mailto exists and was not sent, got {text:?}"
    );
    let blocked = call(
        &client,
        "mail_unsubscribe",
        serde_json::json!({ "id": id_with_uid(48) }),
    )
    .await;
    assert_eq!(
        blocked.is_error,
        Some(true),
        "a tool error, got {blocked:?}"
    );
    let text = text_blocks(&blocked).join(" ");
    assert!(
        text.contains("private or local network") && !text.contains("unsubscribe email"),
        "names the class and offers no mailto when there is none, got {text:?}"
    );
}

#[tokio::test]
async fn e2e_unsubscribe_passes_the_chosen_method_to_the_backend() {
    let mail = Arc::new(Scripted::default());
    let client = connect(IbridgeServer::read_write(account(), Arc::clone(&mail))).await;
    for params in [
        serde_json::json!({ "id": id_with_uid(42) }),
        serde_json::json!({ "id": id_with_uid(42), "method": "mailto" }),
        serde_json::json!({ "id": id_with_uid(42), "method": "one_click" }),
    ] {
        let result = call(&client, "mail_unsubscribe", params).await;
        assert_eq!(result.is_error, Some(false), "works: {result:?}");
    }
    assert_eq!(
        *mail.unsubscribe_methods.lock().expect("lock"),
        vec![
            None,
            Some(UnsubscribeMethod::Mailto),
            Some(UnsubscribeMethod::OneClick)
        ],
        "an omitted method stays omitted, so the backend keeps its own preference"
    );
}

#[tokio::test]
async fn e2e_unsubscribe_refuses_a_method_it_does_not_know() {
    let mail = Arc::new(Scripted::default());
    let client = connect(IbridgeServer::read_write(account(), Arc::clone(&mail))).await;
    for method in ["link", "https://evil.example/u", "attacker@example.net"] {
        let result = call(
            &client,
            "mail_unsubscribe",
            serde_json::json!({ "id": id_with_uid(42), "method": method }),
        )
        .await;
        assert_eq!(
            result.is_error,
            Some(true),
            "{method:?} is refused, got {result:?}"
        );
    }
    assert!(
        mail.unsubscribed.lock().expect("lock").is_empty(),
        "the backend is never asked"
    );
}

#[tokio::test]
async fn e2e_unsubscribe_says_when_the_message_lacks_the_chosen_method() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    let result = call(
        &client,
        "mail_unsubscribe",
        serde_json::json!({ "id": id_with_uid(49), "method": "mailto" }),
    )
    .await;
    assert_eq!(result.is_error, Some(true), "a tool error, got {result:?}");
    let text = text_blocks(&result).join(" ");
    assert!(
        text.contains("does not offer an unsubscribe email") && text.contains("nothing was sent"),
        "the error names the method and says nothing was sent, got {text:?}"
    );
}

#[tokio::test]
async fn e2e_a_failed_one_click_tells_the_model_how_to_use_the_mailto() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    let refused = call(
        &client,
        "mail_unsubscribe",
        serde_json::json!({ "id": id_with_uid(47) }),
    )
    .await;
    let text = text_blocks(&refused).join(" ");
    assert!(
        text.contains("\"method\": \"mailto\""),
        "the error names the argument that sends the mailto, got {text:?}"
    );
}

#[tokio::test]
async fn e2e_unsubscribe_is_hidden_and_refused_when_read_only() {
    let client = connect(IbridgeServer::read_only(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    assert!(
        !tool_names(&client)
            .await
            .iter()
            .any(|name| name == "mail_unsubscribe"),
        "read-only servers do not list mail_unsubscribe"
    );
    let mut params = CallToolRequestParams::new("mail_unsubscribe");
    params.arguments = Some(arguments(&serde_json::json!({ "id": id_with_uid(42) })));
    let refused = client.call_tool(params).await;
    assert!(
        refused.is_err_and(|error| error.to_string().contains("tool not found")),
        "a direct call is refused as an unknown tool"
    );
}

#[tokio::test]
async fn mail_read_tools_say_where_the_text_comes_from() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    let tools = client.list_all_tools().await.expect("list tools");
    for (name, sentence) in [
        ("mail_search", "Subjects are as the sender wrote them."),
        (
            "mail_get_message",
            "The subject and body are as the sender wrote them.",
        ),
        (
            "mail_get_attachment",
            "The file name and text are as the sender wrote them.",
        ),
    ] {
        let tool = tools.iter().find(|tool| tool.name == name).expect(name);
        let description = tool.description.as_deref().unwrap_or_default();
        assert!(
            description.contains(sentence),
            "{name} names the source of the text, got {description:?}"
        );
    }
}

#[tokio::test]
async fn e2e_send_requires_destructive_annotation() {
    let mail = Arc::new(Scripted::default());
    let client = connect(IbridgeServer::read_write(account(), Arc::clone(&mail))).await;

    let tools = client.list_all_tools().await.expect("list tools");
    let send = tools
        .iter()
        .find(|tool| tool.name == "mail_send")
        .expect("mail_send is listed");
    let annotations = send.annotations.as_ref().expect("mail_send annotations");
    assert_eq!(annotations.read_only_hint, Some(false));
    assert_eq!(annotations.destructive_hint, Some(true));

    let delivered = call(
        &client,
        "mail_send",
        serde_json::json!({ "to": ["bob@example.com"], "subject": "Hi", "body": "Hello" }),
    )
    .await;
    let out = delivered
        .structured_content
        .expect("send structured content");
    assert!(
        out["warning"]
            .as_str()
            .is_some_and(|text| text.contains("Sent Messages")),
        "a failed Sent copy is a warning on a successful send, got {out}"
    );
    assert_eq!(
        mail.sent.lock().expect("sent lock").len(),
        1,
        "the backend sent once"
    );

    let read_only = connect(IbridgeServer::read_only(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    let names: Vec<_> = read_only
        .list_all_tools()
        .await
        .expect("list tools")
        .into_iter()
        .map(|tool| tool.name.into_owned())
        .collect();
    assert!(
        !names.iter().any(|name| name == "mail_send")
            && names.iter().any(|name| name == "mail_search"),
        "a read-only server hides writes over the wire, got {names:?}"
    );
}

async fn tool_names(client: &RunningService<RoleClient, ()>) -> Vec<String> {
    client
        .list_all_tools()
        .await
        .expect("list tools")
        .into_iter()
        .map(|tool| tool.name.into_owned())
        .collect()
}

#[tokio::test]
async fn save_attachment_only_in_local_modes() {
    let downloads = tempfile::tempdir().expect("download folder");
    let listed = |names: &[String]| names.iter().any(|name| name == "mail_save_attachment");

    let hosted_like = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    assert!(
        !listed(&tool_names(&hosted_like).await),
        "a server with no download folder never offers the tool"
    );
    let mut params = CallToolRequestParams::new("mail_save_attachment");
    params.arguments = Some(arguments(
        &serde_json::json!({ "id": encode(&message_id()), "part": "2" }),
    ));
    hosted_like
        .call_tool(params)
        .await
        .expect_err("and a direct call is refused");

    let local = connect(
        IbridgeServer::read_write(account(), Arc::new(Scripted::default()))
            .with_downloads(downloads.path().to_path_buf()),
    )
    .await;
    let tools = local.list_all_tools().await.expect("list tools");
    let save = tools
        .iter()
        .find(|tool| tool.name == "mail_save_attachment")
        .expect("a local server offers mail_save_attachment");
    let annotations = save.annotations.as_ref().expect("annotations");
    assert_eq!(annotations.read_only_hint, Some(false), "it writes a file");

    let read_only = connect(
        IbridgeServer::read_only(account(), Arc::new(Scripted::default()))
            .with_downloads(downloads.path().to_path_buf()),
    )
    .await;
    assert!(
        !listed(&tool_names(&read_only).await),
        "--read-only hides it: saving a file is a write"
    );
}

#[tokio::test]
async fn save_attachment_writes_to_download_dir() {
    let root = tempfile::tempdir().expect("temp root");
    let downloads = root.path().join("not").join("made").join("yet");
    let client = connect(
        IbridgeServer::read_write(account(), Arc::new(Scripted::default()))
            .with_downloads(downloads.clone()),
    )
    .await;
    let id = encode(&message_id());

    let saved = call(
        &client,
        "mail_save_attachment",
        serde_json::json!({ "id": id, "part": "2" }),
    )
    .await;
    assert_eq!(saved.is_error, Some(false), "save succeeds: {saved:?}");
    let out = saved.structured_content.expect("structured content");
    let path = std::path::PathBuf::from(out["path"].as_str().expect("a path"));
    assert_eq!(
        path.parent(),
        Some(downloads.as_path()),
        "the file lands directly in the download folder, got {path:?}"
    );
    assert_eq!(
        path.file_name().and_then(|name| name.to_str()),
        Some("evil name.txt"),
        "a name that climbs out of the folder is cut down to its last part"
    );
    assert_eq!(
        std::fs::read(&path).expect("the file exists"),
        b"hello attachment",
        "every byte is written"
    );
    assert_eq!(out["size"], 16);

    let again = call(
        &client,
        "mail_save_attachment",
        serde_json::json!({ "id": id, "part": "2" }),
    )
    .await;
    let second = std::path::PathBuf::from(
        again.structured_content.expect("structured content")["path"]
            .as_str()
            .expect("a path"),
    );
    assert_ne!(second, path, "a second save never overwrites the first");
    assert_eq!(
        second.file_name().and_then(|name| name.to_str()),
        Some("evil name (1).txt")
    );
    assert_eq!(
        std::fs::read(&path).expect("the first file is intact"),
        b"hello attachment"
    );
    assert!(
        !root.path().join("evil name.txt").exists(),
        "nothing was written above the download folder"
    );

    let missing = call(
        &client,
        "mail_save_attachment",
        serde_json::json!({ "id": id, "part": "9" }),
    )
    .await;
    assert_eq!(
        missing.is_error,
        Some(true),
        "an unknown part is a tool error"
    );
}

#[tokio::test]
async fn e2e_initialize_reports_ibridge_and_crate_version() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;

    let info = client.peer_info().expect("initialize completed");
    let server = info.server_info.as_ref().expect("server info");
    assert_eq!(server.name, "ibridge", "server name");
    assert_eq!(
        server.version,
        env!("CARGO_PKG_VERSION"),
        "server version is the crate version"
    );
}

#[tokio::test]
async fn initialize_offers_the_product_site_icons() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    let info = client.peer_info().expect("initialize completed");
    let server = info.server_info.as_ref().expect("server info");
    assert_eq!(
        serde_json::to_value(&server.icons).expect("icons"),
        serde_json::json!([
            { "src": "https://ibridge.fyi/favicon.svg", "mimeType": "image/svg+xml", "sizes": ["any"] },
            { "src": "https://ibridge.fyi/icon-512.png", "mimeType": "image/png", "sizes": ["512x512"] },
        ])
    );
}

/// The model-visible text of a result: every text block, in order.
fn text_blocks(result: &CallToolResult) -> Vec<String> {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.clone()))
        .collect()
}

/// Claude reads the text content, not `structuredContent`: it must name the sender, the subject
/// and the body, and end with the same JSON the structured content holds.
#[tokio::test]
async fn mail_text_content_carries_the_sender_subject_and_body() {
    let client = connect(IbridgeServer::read_write(
        account(),
        Arc::new(Scripted::default()),
    ))
    .await;
    let found = call(&client, "mail_search", serde_json::json!({})).await;
    let found_text = text_blocks(&found).join("\n");
    for wanted in ["bob@example.com", "Picnic"] {
        assert!(
            found_text.contains(wanted),
            "{wanted} in search: {found_text}"
        );
    }
    let id = encode(&message_id());
    let fetched = call(&client, "mail_get_message", serde_json::json!({ "id": id })).await;
    let fetched_text = text_blocks(&fetched).join("\n");
    for wanted in ["bob@example.com", "Picnic", "Bring napkins."] {
        assert!(
            fetched_text.contains(wanted),
            "{wanted} in message: {fetched_text}"
        );
    }
    for result in [&found, &fetched] {
        let blocks = text_blocks(result);
        let json: serde_json::Value =
            serde_json::from_str(blocks.last().expect("a text block")).expect("the JSON block");
        assert_eq!(Some(&json), result.structured_content.as_ref());
    }
}

/// Whether the prompt's schema requires the argument.
fn requires(prompt: &rmcp::model::Prompt, name: &str) -> bool {
    prompt
        .arguments
        .as_ref()
        .expect("a prompt with arguments")
        .iter()
        .any(|argument| argument.name == name && argument.required == Some(true))
}

/// A server with every service backed lists the prompt templates and says the set is static.
#[tokio::test]
async fn prompts_list_with_static_capability() {
    let client = connect(
        IbridgeServer::read_write(account(), Arc::new(Scripted::default()))
            .with_calendar(Arc::new(NoCalendar))
            .with_contacts(Arc::new(NoContacts)),
    )
    .await;
    let capabilities = client
        .peer_info()
        .expect("handshake info")
        .capabilities
        .clone();
    assert_eq!(
        capabilities
            .prompts
            .as_ref()
            .and_then(|prompts| prompts.list_changed),
        Some(false),
        "the prompts capability is static"
    );
    let prompts = client.list_all_prompts().await.expect("list prompts");
    assert!(
        (4..=6).contains(&prompts.len()),
        "four to six templates, got {}",
        prompts.len()
    );
    let names: Vec<&str> = prompts.iter().map(|prompt| prompt.name.as_str()).collect();
    for name in [
        "summarize_recent_mail",
        "reply_to_message",
        "review_upcoming_week",
        "schedule_event_with_guests",
        "look_up_contact",
        "update_contact",
    ] {
        assert!(names.contains(&name), "{name} is listed, got {names:?}");
    }
    let summarize = prompts
        .iter()
        .find(|prompt| prompt.name == "summarize_recent_mail")
        .expect("the mail summary prompt");
    assert!(
        requires(summarize, "sender"),
        "the sender is required, got {:?}",
        summarize.arguments
    );
    assert!(
        !requires(summarize, "days"),
        "the day window is optional, got {:?}",
        summarize.arguments
    );
}

/// A server with every service backed, and a client connected to it.
async fn with_every_service() -> RunningService<RoleClient, ()> {
    connect(
        IbridgeServer::read_write(account(), Arc::new(Scripted::default()))
            .with_calendar(Arc::new(NoCalendar))
            .with_contacts(Arc::new(NoContacts)),
    )
    .await
}

fn prompt_request(name: &str, arguments: serde_json::Value) -> GetPromptRequestParams {
    let serde_json::Value::Object(arguments) = arguments else {
        panic!("arguments are an object");
    };
    GetPromptRequestParams::new(name).with_arguments(arguments)
}

/// The text of a prompt that must be exactly one message from the user.
fn prompt_text(result: &GetPromptResult) -> &str {
    let [message] = result.messages.as_slice() else {
        panic!("one message, got {:?}", result.messages);
    };
    assert_eq!(message.role, Role::User, "a prompt speaks as the user");
    &message.content.as_text().expect("a text message").text
}

/// The offered tools a prompt's text names.
async fn tools_named(client: &RunningService<RoleClient, ()>, text: &str) -> Vec<String> {
    let mut named: Vec<String> = client
        .list_all_tools()
        .await
        .expect("list tools")
        .into_iter()
        .map(|tool| tool.name.into_owned())
        .filter(|tool| text.contains(tool.as_str()))
        .collect();
    named.sort_unstable();
    named
}

fn invalid_params(error: ServiceError) -> ErrorData {
    let ServiceError::McpError(error) = error else {
        panic!("an MCP error, got {error:?}");
    };
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS, "{error:?}");
    error
}

#[tokio::test]
async fn a_prompt_names_its_tools_and_carries_the_arguments() {
    let client = with_every_service().await;
    let cases: [(&str, serde_json::Value, &[&str]); 6] = [
        (
            "summarize_recent_mail",
            json!({"sender": "boiler@example.com", "days": "31"}),
            &["mail_get_message", "mail_search"],
        ),
        (
            "reply_to_message",
            json!({"message": "the museum trip", "reply": "Maya can go on Friday"}),
            &["mail_get_message", "mail_search", "mail_send"],
        ),
        (
            "review_upcoming_week",
            json!({"week": "the week of 9 March", "focus_day": "Thursday afternoon"}),
            &["calendar_list_events"],
        ),
        (
            "schedule_event_with_guests",
            json!({
                "title": "Kickoff",
                "when": "Monday at 2pm",
                "duration_minutes": "45",
                "guests": "jordan@example.com, priya@example.com",
            }),
            &[
                "calendar_create_event",
                "calendar_list_calendars",
                "calendar_list_events",
            ],
        ),
        (
            "look_up_contact",
            json!({"name": "Jordan Lee"}),
            &["contacts_get", "contacts_search"],
        ),
        (
            "update_contact",
            json!({"name": "Priya Shah", "field": "work email", "value": "priya.shah@example.org"}),
            &["contacts_get", "contacts_search", "contacts_update"],
        ),
    ];
    for (name, arguments, tools) in cases {
        let result = client
            .get_prompt(prompt_request(name, arguments.clone()))
            .await
            .unwrap_or_else(|error| panic!("get {name}: {error}"));
        let text = prompt_text(&result);
        for value in arguments.as_object().expect("an object").values() {
            let value = value.as_str().expect("a string argument");
            assert!(text.contains(value), "{name} carries {value:?}: {text}");
        }
        assert_eq!(tools_named(&client, text).await, tools, "{name}: {text}");
    }
}

/// A mailbox or calendar the caller did not name changes nothing in the message: these are
/// the messages as they were before those arguments existed.
#[tokio::test]
async fn a_prompt_with_no_mailbox_or_calendar_reads_as_it_did_without_them() {
    let client = with_every_service().await;
    let cases = [
        (
            "summarize_recent_mail",
            json!({"sender": "Bob"}),
            "Summarize the recent mail from Bob. Use mail_search to find the messages and mail_get_message to read them, then give me a short summary.",
        ),
        (
            "review_upcoming_week",
            json!({}),
            "Show me what is on my calendar for the coming week. Use calendar_list_events, then point out the meetings and the free time.",
        ),
        (
            "schedule_event_with_guests",
            json!({"title": "Focus time", "when": "Tuesday"}),
            "Create an event called Focus time, at this time: Tuesday. Use calendar_list_calendars to pick a calendar and calendar_list_events to check that the slot is free, and suggest free slots if it is not. Then create it with calendar_create_event.",
        ),
    ];
    for (name, arguments, expected) in cases {
        let result = client
            .get_prompt(prompt_request(name, arguments))
            .await
            .unwrap_or_else(|error| panic!("get {name}: {error}"));
        assert_eq!(prompt_text(&result), expected, "{name}");
    }
}

#[tokio::test]
async fn a_prompt_carries_the_mailbox_or_calendar_it_was_given() {
    let client = with_every_service().await;
    let cases: [(&str, serde_json::Value, &str, &[&str]); 3] = [
        (
            "summarize_recent_mail",
            json!({"sender": "Bob", "mailbox": "Projects/Taxes"}),
            "Projects/Taxes",
            &["mail_get_message", "mail_search"],
        ),
        (
            "review_upcoming_week",
            json!({"calendar": "Workouts"}),
            "Workouts",
            &["calendar_list_calendars", "calendar_list_events"],
        ),
        (
            "schedule_event_with_guests",
            json!({"title": "Run", "when": "Tuesday", "calendar": "Workouts"}),
            "Workouts",
            &[
                "calendar_create_event",
                "calendar_list_calendars",
                "calendar_list_events",
            ],
        ),
    ];
    for (name, arguments, value, tools) in cases {
        let result = client
            .get_prompt(prompt_request(name, arguments))
            .await
            .unwrap_or_else(|error| panic!("get {name}: {error}"));
        let text = prompt_text(&result);
        assert!(text.contains(value), "{name} carries {value:?}: {text}");
        assert_eq!(tools_named(&client, text).await, tools, "{name}: {text}");
    }
}

#[tokio::test]
async fn a_prompt_leaves_out_the_arguments_that_were_not_given() {
    let client = with_every_service().await;
    let result = client
        .get_prompt(prompt_request(
            "schedule_event_with_guests",
            json!({"title": "Focus time", "when": "Tuesday"}),
        ))
        .await
        .expect("get the prompt");
    let text = prompt_text(&result);
    assert!(
        text.contains("Focus time") && text.contains("Tuesday"),
        "{text}"
    );
    assert!(
        !text.contains("attendees"),
        "no guests, so nothing about inviting any: {text}"
    );
}

#[tokio::test]
async fn an_unknown_prompt_or_a_bad_argument_is_invalid_params() {
    let client = with_every_service().await;

    let unknown = client
        .get_prompt(GetPromptRequestParams::new("no_such_prompt"))
        .await
        .expect_err("an unknown prompt");
    invalid_params(unknown);

    let missing_all = client
        .get_prompt(GetPromptRequestParams::new("look_up_contact"))
        .await
        .expect_err("no arguments at all");
    invalid_params(missing_all);

    let missing_one = client
        .get_prompt(prompt_request(
            "update_contact",
            json!({"name": "Priya Shah", "value": "secret-value@example.org"}),
        ))
        .await
        .expect_err("a required argument is missing");
    let error = invalid_params(missing_one);
    let wire = serde_json::to_string(&error).expect("error json");
    assert!(
        !wire.contains("secret-value") && !wire.contains("Priya"),
        "no argument value in the error: {wire}"
    );

    let wrong_type = client
        .get_prompt(prompt_request(
            "look_up_contact",
            json!({"name": 5_550_100_199_u64}),
        ))
        .await
        .expect_err("a value that is not text");
    let error = invalid_params(wrong_type);
    let wire = serde_json::to_string(&error).expect("error json");
    assert!(
        !wire.contains("5550100199"),
        "no argument value in the error: {wire}"
    );
}

/// `server` lists and serves exactly the `offered` prompts, and none of them names a tool
/// it does not offer.
async fn assert_offers_prompts(
    mode: &str,
    server: IbridgeServer<Scripted, NoCalendar, NoContacts>,
    offered: &[&str],
) {
    // Every required argument of every prompt, so each one can be fetched.
    let arguments = json!({
        "sender": "x", "message": "x", "reply": "x", "title": "x", "when": "x",
        "name": "x", "field": "x", "value": "x", "guests": "x",
    });
    let full = with_every_service().await;
    let every_tool = tool_names(&full).await;
    let client = connect(server).await;
    let tools = tool_names(&client).await;
    let listed: Vec<String> = client
        .list_all_prompts()
        .await
        .expect("list prompts")
        .into_iter()
        .map(|prompt| prompt.name)
        .collect();
    assert_eq!(listed, offered, "{mode}");
    for prompt in full.list_all_prompts().await.expect("list prompts") {
        let got = client
            .get_prompt(prompt_request(&prompt.name, arguments.clone()))
            .await;
        if !offered.contains(&prompt.name.as_str()) {
            invalid_params(got.expect_err("a hidden prompt cannot be fetched"));
            continue;
        }
        let got = got.unwrap_or_else(|error| panic!("{mode} {}: {error}", prompt.name));
        let text = prompt_text(&got);
        for tool in &every_tool {
            assert!(
                !text.contains(tool.as_str()) || tools.contains(tool),
                "{mode}: {} names {tool}, which is not offered",
                prompt.name
            );
        }
    }
}

#[tokio::test]
async fn only_prompts_whose_tools_are_all_offered_are_listed_or_served() {
    let server = || {
        IbridgeServer::read_write(account(), Arc::new(Scripted::default()))
            .with_calendar(Arc::new(NoCalendar))
            .with_contacts(Arc::new(NoContacts))
    };
    let read_only = IbridgeServer::read_only(account(), Arc::new(Scripted::default()))
        .with_calendar(Arc::new(NoCalendar))
        .with_contacts(Arc::new(NoContacts));
    assert_offers_prompts(
        "read only",
        read_only,
        &[
            "look_up_contact",
            "review_upcoming_week",
            "summarize_recent_mail",
        ],
    )
    .await;
    assert_offers_prompts(
        "without mail",
        server().without_mail(),
        &[
            "look_up_contact",
            "review_upcoming_week",
            "schedule_event_with_guests",
            "update_contact",
        ],
    )
    .await;
    assert_offers_prompts(
        "without calendar",
        server().without_calendar(),
        &[
            "look_up_contact",
            "reply_to_message",
            "summarize_recent_mail",
            "update_contact",
        ],
    )
    .await;
    assert_offers_prompts(
        "without contacts",
        server().without_contacts(),
        &[
            "reply_to_message",
            "review_upcoming_week",
            "schedule_event_with_guests",
            "summarize_recent_mail",
        ],
    )
    .await;
}
