// SPDX-License-Identifier: Apache-2.0

//! `mail_get_attachment` through a real MCP client, over the real IMAP pool and the scripted
//! IMAP fake: what block types come back, that every byte is there once, and what the server
//! asked IMAP for.

use std::sync::Arc;

use base64::Engine as _;
use ibridge_auth::Credentials;
use ibridge_core::{
    AppleId, Attachment, AttachmentInfo, CoreError, Draft, FlagChange, MailSearch, Mailbox,
    MailboxPath, MessageId, Uid, UidValidity, encode,
};
use ibridge_mail::{Connect, ImapPool};
use ibridge_server::{
    AccountSnapshot, IbridgeServer, MailApi, MailBody, MailDest, MailHitPage, MailPart, SentMail,
    ServiceStatus, Unsubscribed,
};
use ibridge_testkit::imap_fake::{FakeImap, FakeScript};
use ibridge_testkit::pattern_bytes;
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

/// The mail backend. It reads attachments through the real pool, or, with no pool, answers
/// every page with one full page and a hostile file name. Nothing else is used.
struct Backend(Option<ImapPool<Fake>>);

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the unused calls answer without waiting"
)]
impl MailApi for Backend {
    async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
        Err(CoreError::Unsupported("not used"))
    }

    async fn search(&self, _query: &MailSearch) -> Result<MailHitPage, CoreError> {
        Err(CoreError::Unsupported("not used"))
    }

    async fn get_message(&self, _id: &MessageId, _offset: usize) -> Result<MailBody, CoreError> {
        Err(CoreError::Unsupported("not used"))
    }

    async fn get_attachment(
        &self,
        id: &MessageId,
        part: &str,
        offset: usize,
    ) -> Result<MailPart, CoreError> {
        let Some(pool) = &self.0 else {
            return Ok(MailPart {
                attachment: Attachment {
                    info: AttachmentInfo {
                        part: part.to_owned(),
                        content_type: format!("application/{}", "x".repeat(5_000)),
                        size: 1 << 30,
                        name: "é\u{1}".repeat(10_000),
                    },
                    text: None,
                    bytes: Some(pattern_bytes(16_384)),
                },
                next_offset: Some(16_384),
            });
        };
        let fetched = pool.get_attachment(id, part, offset).await?;
        Ok(MailPart {
            attachment: fetched.attachment,
            next_offset: fetched.next_offset,
        })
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
        _method: Option<ibridge_core::UnsubscribeMethod>,
    ) -> Result<Unsubscribed, CoreError> {
        Err(CoreError::Unsupported("not used"))
    }

    async fn move_message(
        &self,
        _id: &MessageId,
        _destination: &MailDest,
    ) -> Result<(), CoreError> {
        Err(CoreError::Unsupported("not used"))
    }

    async fn set_flags(&self, _id: &MessageId, _flags: &FlagChange) -> Result<(), CoreError> {
        Err(CoreError::Unsupported("not used"))
    }
}

fn message_id(uid: u32) -> String {
    encode(&MessageId {
        mailbox: MailboxPath::try_from("INBOX").expect("inbox"),
        validity: UidValidity::try_from(1).expect("validity"),
        uid: Uid::try_from(uid).expect("uid"),
    })
}

fn account() -> AccountSnapshot {
    AccountSnapshot {
        apple_id: AppleId::try_from("ada@icloud.com").expect("apple id"),
        mail: ServiceStatus::On,
        calendar: ServiceStatus::On,
        contacts: ServiceStatus::On,
    }
}

type Client = RunningService<RoleClient, ()>;

/// A client of a server that reads mail through `backend`.
async fn connect<M: MailApi + Send + Sync + 'static>(backend: M) -> Client {
    let server = IbridgeServer::read_write(account(), Arc::new(backend));
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("server starts");
        let _quit = running.waiting().await;
    });
    ().serve(client_io).await.expect("client starts")
}

/// A client over the real pool and a fake IMAP server with the attachment messages.
async fn imap_client() -> (FakeImap, Client) {
    let fake = FakeImap::spawn(FakeScript {
        attachment_messages: true,
        ..FakeScript::default()
    });
    let credentials = Credentials::new(
        AppleId::try_from("ada@icloud.com").expect("apple id"),
        "test-secret",
    );
    let pool = ImapPool::new(credentials, Fake(fake.clone()));
    (fake, connect(Backend(Some(pool))).await)
}

async fn get_attachment(
    client: &Client,
    uid: u32,
    part: &str,
    offset: u64,
    extra: serde_json::Value,
) -> CallToolResult {
    let mut arguments =
        serde_json::json!({ "id": message_id(uid), "part": part, "offset": offset });
    if let (Some(base), Some(more)) = (arguments.as_object_mut(), extra.as_object()) {
        base.extend(more.clone());
    }
    let mut params = CallToolRequestParams::new("mail_get_attachment");
    params.arguments = arguments.as_object().cloned();
    client.call_tool(params).await.expect("tool call")
}

fn texts(result: &CallToolResult) -> Vec<String> {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.clone()))
        .collect()
}

/// Every character the client is handed in content blocks.
fn text_chars(result: &CallToolResult) -> usize {
    texts(result).iter().map(|text| text.chars().count()).sum()
}

fn decode(text: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .expect("base64")
}

/// The page's bytes from the text block that carries them, as JSON.
fn bytes_in_text(result: &CallToolResult) -> Vec<u8> {
    let carried: Vec<String> = texts(result)
        .iter()
        .filter_map(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .filter_map(|json| json["bytes_base64"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(carried.len(), 1, "exactly one text block carries the bytes");
    decode(&carried[0])
}

#[tokio::test]
async fn a_page_carries_its_bytes_once_in_the_text_and_stays_under_25000_characters() {
    let (fake, client) = imap_client().await;
    let mut joined = Vec::new();
    let mut offset = 0;
    loop {
        let result = get_attachment(&client, 81, "2", offset, serde_json::json!({})).await;
        assert_eq!(result.is_error, Some(false), "{result:?}");
        assert!(
            text_chars(&result) < 25_000,
            "a page stays under the client's cap, got {} characters",
            text_chars(&result)
        );
        let structured = result
            .structured_content
            .clone()
            .expect("structured content");
        assert!(
            structured["bytes_base64"].is_null(),
            "the bytes are not repeated in structured content"
        );
        assert_eq!(structured["size"], 100_000);
        joined.extend(bytes_in_text(&result));
        match structured["next_offset"].as_u64() {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(joined, pattern_bytes(100_000), "the pages are the file");
    let fetches: Vec<String> = fake
        .lines()
        .into_iter()
        .filter(|line| line.contains("FETCH"))
        .collect();
    assert!(
        fetches.iter().any(|line| line.contains("BODY.PEEK[2]<")),
        "a ranged fetch of the part, got {fetches:?}"
    );
    assert!(
        fetches.iter().all(|line| !line.contains("BODY.PEEK[]")),
        "no whole-message fetch, got {fetches:?}"
    );
}

#[tokio::test]
async fn the_bytes_form_puts_the_page_in_structured_content_only() {
    let (_fake, client) = imap_client().await;
    let result = get_attachment(
        &client,
        81,
        "2",
        16_384,
        serde_json::json!({ "form": "bytes" }),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{result:?}");
    let structured = result
        .structured_content
        .clone()
        .expect("structured content");
    let page = structured["bytes_base64"]
        .as_str()
        .expect("the bytes are structured");
    assert_eq!(decode(page), pattern_bytes(100_000)[16_384..32_768]);
    assert_eq!(structured["next_offset"], 32_768);
    assert!(
        texts(&result).iter().all(|text| !text.contains(page)),
        "the text block does not repeat the bytes"
    );
}

#[tokio::test]
async fn a_long_file_name_cannot_push_a_page_past_25000_characters() {
    let client = connect(Backend(None)).await;
    let result = get_attachment(&client, 1, "2", 0, serde_json::json!({})).await;
    assert_eq!(result.is_error, Some(false), "{result:?}");
    assert!(
        text_chars(&result) < 25_000,
        "a full page with a 10,000 character name is {} characters",
        text_chars(&result)
    );
    assert_eq!(bytes_in_text(&result), pattern_bytes(16_384));
}
