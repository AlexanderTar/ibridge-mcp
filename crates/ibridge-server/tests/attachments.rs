// SPDX-License-Identifier: Apache-2.0

//! `mail_get_attachment` through a real MCP client, over the real IMAP pool and the scripted
//! IMAP fake: what block types come back, that every byte is there once, and what the server
//! asked IMAP for.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use ibridge_auth::Credentials;
use ibridge_core::{
    AppleId, Attachment, AttachmentInfo, AttachmentRead, CoreError, Draft, FlagChange, MailSearch,
    Mailbox, MailboxPath, MessageId, NATIVE_MAX_BYTES, Uid, UidValidity, encode,
};
use ibridge_mail::{Connect, ImapPool};
use ibridge_server::{
    AccountSnapshot, DownloadLink, DownloadOffers, IbridgeServer, MailApi, MailBody, MailDest,
    MailHitPage, MailPart, OfferFuture, SentMail, ServiceStatus, Unsubscribed,
};
use ibridge_testkit::imap_fake::{FakeImap, FakeScript};
use ibridge_testkit::pattern_bytes;
use rmcp::model::{CallToolRequestParams, CallToolResult, ResourceContents};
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
        read: AttachmentRead,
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
        let fetched = pool.get_attachment(id, part, offset, read).await?;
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
    connect_with(backend, None).await
}

/// [`connect`], on a server that offers download links through `offers`.
async fn connect_with<M: MailApi + Send + Sync + 'static>(
    backend: M,
    offers: Option<Arc<Offers>>,
) -> Client {
    let mut server = IbridgeServer::read_write(account(), Arc::new(backend));
    if let Some(offers) = offers {
        server = server.with_download_links(offers);
    }
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("server starts");
        let _quit = running.waiting().await;
    });
    ().serve(client_io).await.expect("client starts")
}

const LINK: &str = "https://ibridge.example/download/ibd_TESTLINKTESTLINKTESTLINKTESTLINKTESTLINK1";

/// Offers [`LINK`] for every file it is asked about, and remembers what it was asked.
#[derive(Default)]
struct Offers {
    asked: Mutex<Vec<(String, String)>>,
}

impl Offers {
    fn asked(&self) -> Vec<(String, String)> {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl DownloadOffers for Offers {
    fn offer<'a>(&'a self, id: &'a MessageId, part: &'a str) -> OfferFuture<'a> {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((encode(id), part.to_owned()));
        Box::pin(std::future::ready(Some(DownloadLink {
            url: LINK.to_owned(),
            expires_in: Duration::from_mins(5),
        })))
    }
}

/// A client over the real pool and a fake IMAP server with the attachment messages.
async fn imap_client() -> (FakeImap, Client) {
    imap_client_with(None).await
}

async fn imap_client_with(offers: Option<Arc<Offers>>) -> (FakeImap, Client) {
    let fake = FakeImap::spawn(FakeScript {
        attachment_messages: true,
        ..FakeScript::default()
    });
    let credentials = Credentials::new(
        AppleId::try_from("ada@icloud.com").expect("apple id"),
        "test-secret",
    );
    let pool = ImapPool::new(credentials, Fake(fake.clone()));
    (fake, connect_with(Backend(Some(pool)), offers).await)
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

/// The image blocks of a result as `(mime type, bytes)`.
fn images(result: &CallToolResult) -> Vec<(String, Vec<u8>)> {
    result
        .content
        .iter()
        .filter_map(|block| block.as_image())
        .map(|image| (image.mime_type.clone(), decode(&image.data)))
        .collect()
}

#[tokio::test]
async fn a_small_image_comes_back_as_one_image_block_and_metadata_only() {
    let (fake, client) = imap_client().await;
    let result = get_attachment(&client, 80, "2", 0, serde_json::json!({})).await;
    assert_eq!(result.is_error, Some(false), "{result:?}");
    let blocks = images(&result);
    assert_eq!(blocks.len(), 1, "one image block");
    assert_eq!(blocks[0].0, "image/png");
    assert!(
        blocks[0].1 == pattern_bytes(3_000),
        "the image block holds the whole file, byte for byte"
    );
    let structured = result
        .structured_content
        .clone()
        .expect("structured content");
    assert!(
        structured["bytes_base64"].is_null(),
        "no bytes in structured content"
    );
    assert!(
        structured["next_offset"].is_null(),
        "nothing is left to page"
    );
    assert_eq!(structured["size"], 3_000);
    assert_eq!(structured["name"], "pic.png");
    assert!(
        texts(&result).iter().all(|text| text.len() < 1_000),
        "the text blocks carry no bytes"
    );
    assert!(
        fake.lines()
            .iter()
            .all(|line| !line.contains("BODY.PEEK[]")),
        "the image is read by range, not from the whole message"
    );
}

/// A client over a fake with a PNG of `len` bytes in UID 82.
async fn client_with_image(len: usize) -> Client {
    let fake = FakeImap::spawn(FakeScript {
        attachment_messages: true,
        oversize_image: Some(len),
        ..FakeScript::default()
    });
    let credentials = Credentials::new(
        AppleId::try_from("ada@icloud.com").expect("apple id"),
        "test-secret",
    );
    connect(Backend(Some(ImapPool::new(credentials, Fake(fake))))).await
}

#[tokio::test]
async fn an_image_of_the_largest_native_size_is_one_image_block() {
    let client = client_with_image(NATIVE_MAX_BYTES).await;
    let result = get_attachment(&client, 82, "2", 0, serde_json::json!({})).await;
    assert_eq!(result.is_error, Some(false), "{result:?}");
    let blocks = images(&result);
    assert_eq!(blocks.len(), 1, "one image block");
    assert!(
        blocks[0].1 == pattern_bytes(NATIVE_MAX_BYTES),
        "the whole image, byte for byte"
    );
}

#[tokio::test]
async fn an_image_one_byte_over_the_ceiling_is_paged_like_any_binary() {
    let client = client_with_image(NATIVE_MAX_BYTES + 1).await;
    let first = get_attachment(&client, 82, "2", 0, serde_json::json!({})).await;
    assert_eq!(first.is_error, Some(false), "{first:?}");
    assert!(
        images(&first).is_empty(),
        "no image block above the ceiling"
    );
    assert_eq!(
        first.structured_content.as_ref().expect("structured")["next_offset"],
        16_384
    );
    assert_eq!(
        bytes_in_text(&first),
        pattern_bytes(NATIVE_MAX_BYTES + 1)[..16_384]
    );
}

#[tokio::test]
async fn an_image_read_from_an_offset_or_in_bytes_form_is_a_page() {
    let (_fake, client) = imap_client().await;
    let later = get_attachment(&client, 80, "2", 1_000, serde_json::json!({})).await;
    assert!(images(&later).is_empty(), "an offset asks for a page");
    assert_eq!(bytes_in_text(&later), pattern_bytes(3_000)[1_000..]);
    let bytes = get_attachment(&client, 80, "2", 0, serde_json::json!({ "form": "bytes" })).await;
    assert!(
        images(&bytes).is_empty(),
        "the bytes form never returns an image block"
    );
    let page = bytes.structured_content.as_ref().expect("structured")["bytes_base64"]
        .as_str()
        .expect("bytes")
        .to_owned();
    assert_eq!(decode(&page), pattern_bytes(3_000));
}

#[tokio::test]
async fn a_binary_that_is_neither_an_image_nor_a_pdf_is_paged() {
    let (_fake, client) = imap_client().await;
    let result = get_attachment(&client, 81, "2", 0, serde_json::json!({})).await;
    assert!(
        result
            .content
            .iter()
            .all(|block| block.as_image().is_none() && block.as_resource().is_none()),
        "a zip has no native block"
    );
    assert_eq!(bytes_in_text(&result), pattern_bytes(100_000)[..16_384]);
}

/// The embedded resources of a result as `(uri, mime type, bytes)`.
fn resources(result: &CallToolResult) -> Vec<(String, Option<String>, Vec<u8>)> {
    result
        .content
        .iter()
        .filter_map(|block| block.as_resource())
        .filter_map(|embedded| match &embedded.resource {
            ResourceContents::BlobResourceContents {
                uri,
                mime_type,
                blob,
                ..
            } => Some((uri.clone(), mime_type.clone(), decode(blob))),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_pdf_comes_back_as_one_embedded_resource_and_metadata_only() {
    let (fake, client) = imap_client().await;
    let result = get_attachment(&client, 86, "2", 0, serde_json::json!({})).await;
    assert_eq!(result.is_error, Some(false), "{result:?}");
    let blocks = resources(&result);
    assert_eq!(blocks.len(), 1, "one embedded resource");
    assert_eq!(blocks[0].1.as_deref(), Some("application/pdf"));
    assert!(
        blocks[0].2 == pattern_bytes(100_000),
        "the whole file, byte for byte"
    );
    assert_eq!(
        blocks[0].0,
        format!("ibridge://attachment/{}/2", message_id(86)),
        "the uri names the message and the part"
    );
    let structured = result
        .structured_content
        .clone()
        .expect("structured content");
    assert!(
        structured["bytes_base64"].is_null(),
        "no bytes in structured content"
    );
    assert!(
        structured["next_offset"].is_null(),
        "nothing is left to page"
    );
    assert_eq!(structured["size"], 100_000);
    assert!(
        texts(&result).iter().all(|text| text.len() < 1_000),
        "the text blocks carry no bytes"
    );
    assert!(
        fake.lines()
            .iter()
            .all(|line| !line.contains("BODY.PEEK[]")),
        "the document is read by range, not from the whole message"
    );
}

#[tokio::test]
async fn a_pdf_read_from_an_offset_or_in_bytes_form_is_a_page() {
    let (_fake, client) = imap_client().await;
    let later = get_attachment(&client, 86, "2", 16_384, serde_json::json!({})).await;
    assert!(resources(&later).is_empty(), "an offset asks for a page");
    assert_eq!(
        bytes_in_text(&later),
        pattern_bytes(100_000)[16_384..32_768]
    );
    let bytes = get_attachment(&client, 86, "2", 0, serde_json::json!({ "form": "bytes" })).await;
    assert!(
        resources(&bytes).is_empty(),
        "the bytes form never returns a resource"
    );
    assert!(bytes.structured_content.as_ref().expect("structured")["bytes_base64"].is_string());
}

#[tokio::test]
async fn an_image_whose_lines_cannot_be_mapped_is_still_returned_whole() {
    let (fake, client) = imap_client().await;
    let result = get_attachment(&client, 85, "2", 0, serde_json::json!({})).await;
    assert_eq!(result.is_error, Some(false), "{result:?}");
    let blocks = images(&result);
    assert_eq!(blocks.len(), 1, "one image block");
    assert!(
        blocks[0].1 == pattern_bytes(9_000),
        "the whole image, byte for byte"
    );
    assert!(
        fake.lines().iter().any(|line| line.contains("BODY.PEEK[]")),
        "lines of different lengths are read from the whole message"
    );
}

#[tokio::test]
async fn the_first_page_of_a_large_file_comes_with_a_one_time_link() {
    let offers = Arc::new(Offers::default());
    let client = connect_with(Backend(None), Some(Arc::clone(&offers))).await;

    let result = get_attachment(&client, 7, "2", 0, serde_json::json!({})).await;

    assert_eq!(result.is_error, Some(false), "{result:?}");
    let structured = result.structured_content.clone().expect("structured");
    assert_eq!(structured["download_url"], LINK);
    assert_eq!(structured["download_expires_in_seconds"], 300);
    assert_eq!(structured["next_offset"], 16_384, "the page is still there");
    assert_eq!(
        bytes_in_text(&result),
        pattern_bytes(16_384),
        "the first page is in the text, as before"
    );
    let everything = texts(&result).join("\n");
    assert_eq!(
        everything.matches(LINK).count(),
        1,
        "the link is in the summary once, not repeated in the page's JSON: {everything}"
    );
    assert_eq!(
        offers.asked(),
        vec![(message_id(7), "2".to_owned())],
        "the link is for this message and part"
    );
}

#[tokio::test]
async fn the_bytes_form_gets_the_link_too_and_a_later_page_does_not() {
    let offers = Arc::new(Offers::default());
    let client = connect_with(Backend(None), Some(Arc::clone(&offers))).await;

    let bytes = get_attachment(&client, 7, "2", 0, serde_json::json!({ "form": "bytes" })).await;
    let later = get_attachment(&client, 7, "2", 16_384, serde_json::json!({})).await;

    let first = bytes.structured_content.clone().expect("structured");
    assert_eq!(
        first["download_url"], LINK,
        "scripts get the link in structured content"
    );
    assert!(first["bytes_base64"].is_string());
    assert!(
        texts(&bytes).join("").contains(LINK),
        "and the summary names it, for a model reading the text"
    );
    let second = later.structured_content.expect("structured");
    assert!(
        second.get("download_url").is_none(),
        "a later page mints no second link: {second}"
    );
    assert_eq!(offers.asked().len(), 1, "one link for the whole read");
}

#[tokio::test]
async fn a_file_that_fits_in_a_few_pages_gets_no_link() {
    let offers = Arc::new(Offers::default());
    let (_fake, client) = imap_client_with(Some(Arc::clone(&offers))).await;

    let pdf = get_attachment(&client, 81, "2", 0, serde_json::json!({ "form": "bytes" })).await;
    let image = get_attachment(&client, 80, "2", 0, serde_json::json!({})).await;

    for result in [&pdf, &image] {
        assert_eq!(result.is_error, Some(false), "{result:?}");
        let structured = result.structured_content.clone().expect("structured");
        assert!(structured.get("download_url").is_none(), "{structured}");
    }
    assert!(offers.asked().is_empty(), "no link was even asked for");
}

#[tokio::test]
async fn a_server_with_no_link_maker_offers_no_link() {
    let client = connect(Backend(None)).await;

    let result = get_attachment(&client, 7, "2", 0, serde_json::json!({})).await;

    let structured = result.structured_content.clone().expect("structured");
    assert!(structured.get("download_url").is_none(), "{structured}");
    assert!(
        !texts(&result).join("").contains("download"),
        "the text says nothing of a link"
    );
}
