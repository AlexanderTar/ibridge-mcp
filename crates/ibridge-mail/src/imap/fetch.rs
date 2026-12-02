// SPDX-License-Identifier: Apache-2.0

//! Message and attachment fetch.

use async_imap::imap_proto::{AttributeValue, Response};
use ibridge_core::{Attachment, AttachmentRead, CoreError, Message, MessageId, Unsubscribe};

use super::pool::{Connect, ImapPool, Lease, map_command};
use super::range;
use crate::mime;

/// A message body window. `next_offset` is the scalar offset of the unread tail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedMessage {
    /// Headers, the body window, and the attachment list.
    pub message: Message,
    /// Set when another window starts at this scalar offset.
    pub next_offset: Option<usize>,
}

/// One attachment. Text parts use the same window as a message body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedAttachment {
    /// The part that was fetched.
    pub attachment: Attachment,
    /// Set when the part has more to read at this offset: a scalar offset for a text
    /// part, a byte offset for a binary one.
    pub next_offset: Option<usize>,
}

impl<C: Connect> ImapPool<C> {
    /// Fetches one message. `offset` is a Unicode scalar index into the text body.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError`] when the message cannot be read.
    pub async fn get_message(
        &self,
        id: &MessageId,
        offset: usize,
    ) -> Result<FetchedMessage, CoreError> {
        // ponytail: every page refetches the whole message and decodes the whole part, so a
        // 20 MB attachment costs about 1,300 full downloads. Fetch only the part
        // (`BODY.PEEK[<part>]<offset.len>`) or cache the decoded part if large files matter.
        let body = load_body(self, id).await?;
        let parsed = mime::read_message(&body, offset).ok_or(CoreError::NotFound)?;
        Ok(FetchedMessage {
            message: Message {
                id: id.clone(),
                from: parsed.from,
                to: parsed.to,
                subject: parsed.subject,
                date: parsed.date,
                body: parsed.body,
                attachments: parsed.attachments,
                unsubscribe: parsed.unsubscribe,
            },
            next_offset: parsed.next_offset,
        })
    }

    /// Fetches one attachment. `offset` is a Unicode scalar index into a text part, or a
    /// byte offset into a binary one, which comes back 16 KiB at a time, or whole for a
    /// native image when `read` is [`AttachmentRead::WholeImage`].
    ///
    /// # Errors
    ///
    /// Returns [`CoreError`] when the part cannot be read.
    pub async fn get_attachment(
        &self,
        id: &MessageId,
        part: &str,
        offset: usize,
        read: AttachmentRead,
    ) -> Result<FetchedAttachment, CoreError> {
        let mut lease = self.checkout().await?;
        let ranged = range::read_page(&mut lease, id, part, offset, read).await;
        if let Some(page) = lease.settle(ranged)? {
            return Ok(page);
        }
        let body = load_body(self, id).await?;
        let (attachment, next_offset) = mime::read_attachment(&body, part, offset, read)?;
        Ok(FetchedAttachment {
            attachment,
            next_offset,
        })
    }

    /// Fetches the decoded bytes of one attachment, whatever its size or type.
    ///
    /// The tool layer limits what a client sees inline. This is for saving the
    /// file to disk, so there is no 64 KiB cap and no text window.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] when the part is not an attachment of the message.
    pub async fn get_attachment_bytes(
        &self,
        id: &MessageId,
        part: &str,
    ) -> Result<Attachment, CoreError> {
        let body = load_body(self, id).await?;
        mime::read_attachment_bytes(&body, part)
    }

    /// `In-Reply-To` and `References` for a reply to `id`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] when the message is missing or unreadable,
    /// and [`CoreError::InvalidInput`] when it has no `Message-ID`.
    pub(crate) async fn reply_headers(
        &self,
        id: &MessageId,
    ) -> Result<crate::mime::ThreadHeaders, CoreError> {
        let body = load_body(self, id).await?;
        crate::mime::thread_headers(&body)
    }
}

impl<C: Connect> ImapPool<C> {
    /// The unsubscribe options in the headers of `id`, or `None` when it offers none.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] when the message is missing or unreadable.
    pub(crate) async fn unsubscribe_options(
        &self,
        id: &MessageId,
    ) -> Result<Option<Unsubscribe>, CoreError> {
        let body = load_body(self, id).await?;
        if !mime::parses(&body) {
            return Err(CoreError::NotFound);
        }
        Ok(mime::unsubscribe(&body))
    }
}

async fn load_body<C: Connect>(pool: &ImapPool<C>, id: &MessageId) -> Result<Vec<u8>, CoreError> {
    let mut lease = pool.checkout().await?;
    let loaded = fetch_body(&mut lease, id).await;
    lease.settle(loaded)
}

/// Selects the mailbox of `id`, and refuses a message of an older `UIDVALIDITY`.
pub(super) async fn select<C: Connect>(
    lease: &mut Lease<'_, C>,
    id: &MessageId,
) -> Result<(), CoreError> {
    let Some(session) = lease.session_mut() else {
        return Err(CoreError::Network);
    };
    let selected = session
        .select(id.mailbox.as_str())
        .await
        .map_err(|error| map_command(&error))?;
    let server_validity = selected
        .uid_validity
        .ok_or_else(|| CoreError::Protocol("imap command failed".to_owned()))?;
    if server_validity != id.validity.get() {
        return Err(CoreError::NotFound);
    }
    Ok(())
}

async fn fetch_body<C: Connect>(
    lease: &mut Lease<'_, C>,
    id: &MessageId,
) -> Result<Vec<u8>, CoreError> {
    select(lease, id).await?;
    let mut body = None;
    let reply = lease
        .run(
            &format!("UID FETCH {} (BODY.PEEK[])", id.uid.get()),
            |response| {
                let Response::Fetch(_, attributes) = response else {
                    return;
                };
                let uid = attributes.iter().find_map(|attribute| match attribute {
                    AttributeValue::Uid(uid) => Some(*uid),
                    _ => None,
                });
                let bytes = attributes.iter().find_map(|attribute| match attribute {
                    AttributeValue::BodySection {
                        section: None,
                        data: Some(data),
                        ..
                    }
                    | AttributeValue::Rfc822(Some(data)) => Some(data.as_ref()),
                    _ => None,
                });
                if uid == Some(id.uid.get())
                    && let Some(bytes) = bytes
                {
                    body = Some(bytes.to_vec());
                }
            },
        )
        .await?;
    if reply.unparsed && body.is_none() {
        return Err(CoreError::Protocol("imap command failed".to_owned()));
    }
    body.ok_or(CoreError::NotFound)
}

#[cfg(test)]
mod tests {
    use ibridge_core::{
        AttachmentRead, CoreError, MailSearch, MailboxPath, MessageId, Uid, UidValidity,
        UnsubscribeMethod,
    };
    use ibridge_testkit::imap_fake::{FakeImap, FakeScript};
    use ibridge_testkit::pattern_bytes;

    use super::super::pool::ImapPool;
    use super::super::support::pool;

    fn message_id(uid: u32) -> MessageId {
        MessageId {
            mailbox: MailboxPath::try_from("INBOX").expect("inbox"),
            validity: UidValidity::try_from(1).expect("validity"),
            uid: Uid::try_from(uid).expect("uid"),
        }
    }

    fn query() -> MailSearch {
        MailSearch {
            mailbox: Some(MailboxPath::try_from("INBOX").expect("inbox")),
            role: None,
            from: None,
            to: None,
            subject: None,
            text: None,
            since: None,
            before: None,
            unread_only: false,
            flagged_only: false,
            limit: 25,
            cursor: None,
        }
    }

    #[tokio::test]
    async fn get_message_html_to_text() {
        let (_fake, pooled) = pool(FakeScript::default());
        let fetched = pooled
            .get_message(&message_id(4), 0)
            .await
            .expect("html message");
        let body = &fetched.message.body;
        assert!(
            body.contains("Hello") && body.contains("there"),
            "html becomes text, got {body:?}"
        );
        assert!(
            !body.contains("<p>") && !body.contains("<b>"),
            "tags are not left in the text, got {body:?}"
        );
    }

    #[tokio::test]
    async fn get_message_reports_the_unsubscribe_options() {
        let (_fake, pooled) = pool(FakeScript {
            unsubscribe_messages: true,
            ..FakeScript::default()
        });
        let list = pooled
            .get_message(&message_id(70), 0)
            .await
            .expect("newsletter");
        let options = list.message.unsubscribe.expect("the header is read");
        assert_eq!(
            options.methods(),
            vec![
                UnsubscribeMethod::OneClick,
                UnsubscribeMethod::Mailto,
                UnsubscribeMethod::Link
            ]
        );
        let mailto = options.mailto.expect("mailto route");
        assert_eq!(mailto.to, "unsub@example.com");
        assert_eq!(mailto.subject.as_deref(), Some("unsubscribe"));
        assert_eq!(mailto.body.as_deref(), Some("remove me"));
        let link_only = pooled
            .get_message(&message_id(71), 0)
            .await
            .expect("link newsletter")
            .message
            .unsubscribe
            .expect("the header is read");
        assert_eq!(link_only.methods(), vec![UnsubscribeMethod::Link]);
        let plain = pooled
            .get_message(&message_id(4), 0)
            .await
            .expect("plain message");
        assert_eq!(plain.message.unsubscribe, None, "no header, no options");
    }

    #[tokio::test]
    async fn get_message_truncates_at_40000_with_offset() {
        let (_fake, pooled) = pool(FakeScript::default());
        let first = pooled
            .get_message(&message_id(2), 0)
            .await
            .expect("long message");
        assert_eq!(
            first.message.body.chars().count(),
            40_000,
            "the first window is 40000 scalars"
        );
        assert_eq!(first.next_offset, Some(40_000));
        let rest = pooled
            .get_message(&message_id(2), 40_000)
            .await
            .expect("tail");
        assert_eq!(
            rest.message.body.chars().count(),
            10,
            "the tail is the rest"
        );
        assert_eq!(rest.next_offset, None);
        assert_eq!(&rest.message.body, &"0123456789");
    }

    #[tokio::test]
    async fn attachments_listed_with_size() {
        let (_fake, pooled) = pool(FakeScript::default());
        let fetched = pooled
            .get_message(&message_id(50), 0)
            .await
            .expect("message with attachments");
        let text = fetched
            .message
            .attachments
            .iter()
            .find(|part| part.content_type.starts_with("text/plain"))
            .expect("text attachment");
        assert_eq!(text.name, "note.txt");
        assert_eq!(text.size, 4, "size is the decoded byte length");
        let binary = fetched
            .message
            .attachments
            .iter()
            .find(|part| part.content_type == "application/octet-stream")
            .expect("binary attachment");
        assert_eq!(binary.name, "blob.bin");
        assert!(binary.size > 65_536, "the binary is over 64 KiB");
    }

    #[tokio::test]
    async fn get_attachment_text_extracted() {
        let (_fake, pooled) = pool(FakeScript::default());
        let attachment = pooled
            .get_attachment(&message_id(50), "1", 0, AttachmentRead::Page)
            .await
            .expect("text part");
        assert_eq!(attachment.attachment.text.as_deref(), Some("note"));
        assert!(
            attachment.attachment.bytes.is_none(),
            "text parts are returned as text"
        );
    }

    #[tokio::test]
    async fn get_attachment_bytes_has_no_size_cap() {
        let (_fake, pooled) = pool(FakeScript::default());
        let big = pooled
            .get_attachment_bytes(&message_id(50), "2")
            .await
            .expect("a binary over 64 KiB can be saved");
        assert_eq!(
            big.bytes.as_ref().map(Vec::len),
            Some(65_537),
            "every decoded byte comes back"
        );
        let text = pooled
            .get_attachment_bytes(&message_id(50), "1")
            .await
            .expect("a text part can be saved too");
        assert_eq!(
            text.bytes.as_deref(),
            Some(b"note".as_slice()),
            "a text part comes back as its bytes, not a window"
        );
        let missing = pooled
            .get_attachment_bytes(&message_id(50), "99")
            .await
            .expect_err("a part that is not there");
        assert!(matches!(missing, CoreError::NotFound), "got {missing:?}");
    }

    #[tokio::test]
    async fn a_binary_over_64k_is_read_in_pages_that_add_up_to_the_file() {
        let (_fake, pooled) = pool(FakeScript::default());
        let whole = pooled
            .get_attachment_bytes(&message_id(50), "2")
            .await
            .expect("the whole file")
            .bytes
            .expect("bytes");
        let mut joined = Vec::new();
        let mut offset = 0;
        let mut pages = 0;
        loop {
            let page = pooled
                .get_attachment(&message_id(50), "2", offset, AttachmentRead::Page)
                .await
                .expect("a binary over 64 KiB is read in pages");
            let bytes = page.attachment.bytes.expect("a page of bytes");
            assert!(
                bytes.len() <= 16_384,
                "a page is at most 16 KiB so its base64 fits an MCP client's tool-result cap, got {}",
                bytes.len()
            );
            joined.extend_from_slice(&bytes);
            pages += 1;
            match page.next_offset {
                Some(next) => {
                    assert_eq!(next, joined.len(), "next_offset counts bytes read so far");
                    offset = next;
                }
                None => break,
            }
            assert!(pages < 10, "paging ends");
        }
        assert_eq!(pages, 5, "65,537 bytes take four full pages and a byte");
        assert_eq!(joined, whole, "the pages add up to the file");
    }

    #[tokio::test]
    async fn a_binary_page_is_read_with_a_ranged_fetch_not_the_whole_message() {
        let (fake, pooled) = pool(FakeScript::default());
        let page = pooled
            .get_attachment(&message_id(50), "2", 16_384, AttachmentRead::Page)
            .await
            .expect("the second page of the binary");
        assert_eq!(page.attachment.bytes.map(|bytes| bytes.len()), Some(16_384));
        assert_eq!(page.next_offset, Some(32_768));
        let fetches: Vec<String> = fake
            .lines()
            .into_iter()
            .filter(|line| line.contains("FETCH"))
            .collect();
        assert!(
            fetches.iter().any(|line| line.contains("BODY.PEEK[2]<")),
            "the page is a partial fetch of the part, got {fetches:?}"
        );
        assert!(
            fetches.iter().all(|line| !line.contains("BODY.PEEK[]")),
            "no page downloads the whole message, got {fetches:?}"
        );
    }

    fn attachments() -> FakeScript {
        FakeScript {
            attachment_messages: true,
            ..FakeScript::default()
        }
    }

    /// Reads every page of `part` and returns the joined bytes and the page count.
    async fn read_all(pooled: &ImapPool<FakeImap>, uid: u32, part: &str) -> (Vec<u8>, usize, u64) {
        let mut joined = Vec::new();
        let mut offset = 0;
        let mut pages = 0;
        loop {
            let page = pooled
                .get_attachment(&message_id(uid), part, offset, AttachmentRead::Page)
                .await
                .expect("a page");
            let size = page.attachment.info.size;
            let bytes = page.attachment.bytes.expect("a page of bytes");
            assert!(bytes.len() <= 16_384, "a page is at most 16 KiB");
            joined.extend_from_slice(&bytes);
            pages += 1;
            match page.next_offset {
                Some(next) => {
                    assert_eq!(next, joined.len(), "next_offset counts bytes read so far");
                    offset = next;
                }
                None => return (joined, pages, size),
            }
            assert!(pages < 20, "paging ends");
        }
    }

    #[tokio::test]
    async fn base64_pages_are_read_by_range_and_add_up_to_the_file() {
        for (uid, len) in [(80, 3_000), (81, 100_000), (83, 9_000)] {
            let (fake, pooled) = pool(attachments());
            let (joined, pages, size) = read_all(&pooled, uid, "2").await;
            assert_eq!(
                joined,
                pattern_bytes(len),
                "uid {uid}: the pages are the file"
            );
            assert_eq!(
                usize::try_from(size).ok(),
                Some(len),
                "uid {uid}: size is the decoded length"
            );
            assert_eq!(pages, len.div_ceil(16_384), "uid {uid}: pages of 16 KiB");
            let fetches: Vec<String> = fake
                .lines()
                .into_iter()
                .filter(|line| line.contains("FETCH"))
                .collect();
            assert!(
                fetches.iter().all(|line| !line.contains("BODY.PEEK[]")),
                "uid {uid}: no page downloads the whole message, got {fetches:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_page_can_start_inside_a_line_of_base64() {
        let (_fake, pooled) = pool(attachments());
        let expected = pattern_bytes(100_000);
        for offset in [1, 56, 57, 58, 12_345, 99_999] {
            let page = pooled
                .get_attachment(&message_id(81), "2", offset, AttachmentRead::Page)
                .await
                .expect("a page from the middle of the file");
            let bytes = page.attachment.bytes.expect("bytes");
            let end = (offset + 16_384).min(expected.len());
            assert_eq!(bytes, expected[offset..end], "offset {offset}");
            assert_eq!(page.next_offset, (end < expected.len()).then_some(end));
        }
    }

    #[tokio::test]
    async fn lines_of_different_lengths_fall_back_to_the_whole_message_and_stay_exact() {
        let (fake, pooled) = pool(attachments());
        let (joined, _pages, size) = read_all(&pooled, 84, "2").await;
        assert_eq!(joined, pattern_bytes(9_000), "the pages are still the file");
        assert_eq!(size, 9_000);
        assert!(
            fake.lines().iter().any(|line| line.contains("BODY.PEEK[]")),
            "ragged lines cannot be mapped, so the message is read whole"
        );
    }

    #[tokio::test]
    async fn the_listing_and_the_page_name_the_part_by_its_imap_section() {
        let (_fake, pooled) = pool(attachments());
        let listed = pooled
            .get_message(&message_id(81), 0)
            .await
            .expect("the message")
            .message
            .attachments;
        let file = listed
            .iter()
            .find(|part| part.name == "doc.pdf")
            .expect("the pdf is listed");
        assert_eq!(file.part, "2", "the second child of the multipart");
        assert_eq!(file.size, 100_000);
        let page = pooled
            .get_attachment(&message_id(81), &file.part, 0, AttachmentRead::Page)
            .await
            .expect("the part from the listing");
        let info = page.attachment.info;
        assert_eq!(
            (info.name.as_str(), info.content_type.as_str(), info.size),
            ("doc.pdf", "application/pdf", 100_000)
        );
    }

    #[tokio::test]
    async fn a_binary_offset_past_the_end_reads_nothing_and_stops() {
        let (_fake, pooled) = pool(FakeScript::default());
        let page = pooled
            .get_attachment(&message_id(50), "2", 1_000_000, AttachmentRead::Page)
            .await
            .expect("an offset past the end is not an error");
        assert_eq!(page.attachment.bytes.as_deref(), Some(b"".as_slice()));
        assert_eq!(page.next_offset, None);
    }

    #[tokio::test]
    async fn malformed_message_skipped_with_warning() {
        let (_fake, pooled) = pool(FakeScript::default());
        let page = pooled
            .search(&query())
            .await
            .expect("search still succeeds");
        let uids: Vec<u32> = page
            .messages
            .iter()
            .map(|message| message.id.uid.get())
            .collect();
        assert!(
            uids.contains(&4) && !uids.contains(&7),
            "a bad message is skipped and the others remain, got {uids:?}"
        );
        assert_eq!(page.warnings, 1, "the skip is counted");
    }

    #[tokio::test]
    async fn get_message_rejects_stale_uidvalidity() {
        let (_fake, pooled) = pool(FakeScript {
            uid_validity: Some(9),
            ..FakeScript::default()
        });
        let error = pooled
            .get_message(&message_id(4), 0)
            .await
            .expect_err("a stale UIDVALIDITY is not that message");
        assert!(
            matches!(error, CoreError::NotFound),
            "UIDVALIDITY mismatch is not found, got {error:?}"
        );
    }

    #[tokio::test]
    async fn get_attachment_text_is_windowed() {
        let (_fake, pooled) = pool(FakeScript {
            long_attachment: true,
            ..FakeScript::default()
        });
        let first = pooled
            .get_attachment(&message_id(8), "1", 0, AttachmentRead::Page)
            .await
            .expect("long text attachment");
        assert_eq!(
            first
                .attachment
                .text
                .as_deref()
                .map(str::chars)
                .map_or(0, std::iter::Iterator::count),
            40_000,
            "a text attachment is capped like a body"
        );
        assert_eq!(first.next_offset, Some(40_000));
        let rest = pooled
            .get_attachment(&message_id(8), "1", 40_000, AttachmentRead::Page)
            .await
            .expect("attachment tail");
        assert_eq!(
            rest.attachment.text.as_deref(),
            Some("aaaaaaaaaa"),
            "the tail is the unread scalars"
        );
        assert_eq!(rest.next_offset, None);
    }

    #[tokio::test]
    async fn get_attachment_rejects_a_non_attachment() {
        let (_fake, pooled) = pool(FakeScript::default());
        let error = pooled
            .get_attachment(&message_id(50), "0", 0, AttachmentRead::Page)
            .await
            .expect_err("the whole message is not an attachment");
        assert!(
            matches!(error, CoreError::NotFound),
            "only listed attachments can be fetched, got {error:?}"
        );
    }
}
