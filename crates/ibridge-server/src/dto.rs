// SPDX-License-Identifier: Apache-2.0

//! Tool arguments and structured results.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

fn default_page_limit() -> u32 {
    25
}

/// Arguments for `mail_search`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SearchParams {
    /// Mailbox path from `mail_list_mailboxes`. A name that differs only in case, or a common
    /// nickname such as Sent, Trash or Spam, is matched to the right mailbox; a name that
    /// matches none is an error that lists the real paths. Prefer `role`. Omit both to use
    /// the inbox.
    #[serde(default)]
    pub mailbox: Option<String>,
    /// Well-known role, in any case: inbox, sent, drafts, trash, junk, archive, notes.
    #[serde(default)]
    pub role: Option<String>,
    /// From header contains this text.
    #[serde(default)]
    pub from: Option<String>,
    /// To header contains this text.
    #[serde(default)]
    pub to: Option<String>,
    /// Subject contains this text.
    #[serde(default)]
    pub subject: Option<String>,
    /// Body or subject contains this text.
    #[serde(default)]
    pub text: Option<String>,
    /// Messages on or after this date: `YYYY-MM-DD`, or an RFC 3339 timestamp such as
    /// `2026-11-01T00:00:00Z`, whose date is used as written.
    #[serde(default)]
    pub since: Option<String>,
    /// Messages before this date: `YYYY-MM-DD`, or an RFC 3339 timestamp such as
    /// `2026-11-01T00:00:00Z`, whose date is used as written.
    #[serde(default)]
    pub before: Option<String>,
    /// When set, only unseen messages.
    #[serde(default)]
    pub unread: Option<bool>,
    /// When set, only flagged messages.
    #[serde(default)]
    pub flagged: Option<bool>,
    /// Page size. Omitted means 25. More than 100 is rejected.
    #[serde(default = "default_page_limit")]
    pub limit: u32,
    /// Cursor from the previous page.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// Arguments for `mail_send` and `mail_create_draft`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SendParams {
    /// Recipients.
    pub to: Vec<String>,
    /// Subject.
    pub subject: String,
    /// Body as text.
    pub body: String,
    /// From address when it is not the signed-in Apple ID.
    #[serde(default)]
    pub from: Option<String>,
    /// Opaque id of the message this one replies to.
    #[serde(default)]
    pub reply_to_id: Option<String>,
}

/// Arguments for `mail_unsubscribe`.
///
/// The message, and optionally which of its routes to use. The address or link comes from
/// the message's own `List-Unsubscribe` header, never from the caller.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct UnsubscribeParams {
    /// Opaque message id from `mail_search` or `mail_get_message`.
    pub id: String,
    /// Which of the message's own routes to use: `one_click` or `mailto`. Omit to let the
    /// server choose, which prefers one-click. A route the message does not offer is an error.
    #[serde(default)]
    pub method: Option<UnsubscribeMethodParam>,
}

/// A route a caller may pick. A web link is never followed, so it is not a choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnsubscribeMethodParam {
    /// POST to the sender's https link (RFC 8058).
    OneClick,
    /// Email the address in the sender's own mailto.
    Mailto,
}

/// Arguments for `mail_get_message`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct GetMessageParams {
    /// Opaque message id.
    pub id: String,
    /// Unicode scalar offset into the body. Omitted means the start.
    #[serde(default)]
    pub offset: u64,
}

/// Arguments for `mail_get_attachment`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct GetAttachmentParams {
    /// Opaque message id.
    pub id: String,
    /// Part identifier from `mail_get_message`.
    pub part: String,
    /// Where to start. For a text part, a Unicode scalar offset; for a binary
    /// part, a byte offset. Omitted means the start. Pass the previous
    /// `next_offset` to read the next page.
    #[serde(default)]
    pub offset: u64,
    /// How a binary page comes back. `auto` (the default) puts the base64 in the text
    /// content, which is what a model reads, and leaves it out of `structuredContent`.
    /// `bytes` puts it in `structuredContent.bytes_base64` only, for a program that
    /// reads that field.
    #[serde(default)]
    pub form: AttachmentForm,
}

/// Where the bytes of a binary attachment page go in the tool result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AttachmentForm {
    /// In the text content, once.
    #[default]
    Auto,
    /// In `structuredContent.bytes_base64`, once.
    Bytes,
}

/// Arguments for `mail_save_attachment`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SaveAttachmentParams {
    /// Opaque message id.
    pub id: String,
    /// Part identifier from `mail_get_message`.
    pub part: String,
}

/// Arguments for `mail_move`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct MoveParams {
    /// Opaque message id.
    pub id: String,
    /// Mailbox path from `mail_list_mailboxes`. A name that differs only in case, or a common
    /// nickname such as Sent, Trash or Spam, is matched to the right mailbox; a name that
    /// matches none is an error that lists the real paths. Set this or `role`, not both.
    #[serde(default)]
    pub mailbox: Option<String>,
    /// Role, in any case: inbox, archive, trash, junk, sent, drafts, or notes. Prefer it to a
    /// mailbox path.
    #[serde(default)]
    pub role: Option<String>,
}

/// Arguments for `mail_move_messages`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct MoveMessagesParams {
    /// Opaque message ids, 1 to 200, all from the same mailbox.
    pub ids: Vec<String>,
    /// Mailbox path from `mail_list_mailboxes`. Set this or `role`, not both.
    #[serde(default)]
    pub mailbox: Option<String>,
    /// Role, in any case: inbox, archive, trash, junk, sent, drafts, or notes. Prefer it to a
    /// mailbox path.
    #[serde(default)]
    pub role: Option<String>,
}

/// Arguments for `mail_set_flags`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct FlagParams {
    /// Opaque message id.
    pub id: String,
    /// Seen flag. Omit to leave it unchanged.
    #[serde(default)]
    pub seen: Option<bool>,
    /// Flagged flag. Omit to leave it unchanged.
    #[serde(default)]
    pub flagged: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct MailboxOut {
    pub(crate) path: String,
    pub(crate) role: String,
    pub(crate) total: u32,
    pub(crate) unread: u32,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct MailboxListOut {
    pub(crate) mailboxes: Vec<MailboxOut>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SearchHitOut {
    pub(crate) id: String,
    pub(crate) from: String,
    pub(crate) subject: String,
    pub(crate) date: String,
    pub(crate) unread: bool,
    pub(crate) flagged: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SearchOut {
    pub(crate) messages: Vec<SearchHitOut>,
    pub(crate) next_cursor: Option<String>,
    pub(crate) warnings: u32,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct AttachmentInfoOut {
    pub(crate) part: String,
    pub(crate) content_type: String,
    pub(crate) size: u64,
    pub(crate) name: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct MessageOut {
    pub(crate) id: String,
    pub(crate) from: String,
    pub(crate) to: Vec<String>,
    pub(crate) subject: String,
    pub(crate) date: String,
    pub(crate) body: String,
    pub(crate) attachments: Vec<AttachmentInfoOut>,
    pub(crate) unsubscribe: UnsubscribeOut,
    pub(crate) next_offset: Option<u64>,
}

/// Whether the sender offers a way to unsubscribe, and which.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct UnsubscribeOut {
    /// True when the sender's headers offer at least one way to unsubscribe.
    pub(crate) available: bool,
    /// What the sender offers, best first: `one_click` (a link that accepts a POST),
    /// `mailto` (an email address) or `link` (a page for a browser).
    pub(crate) methods: Vec<UnsubscribeMethodOut>,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnsubscribeMethodOut {
    OneClick,
    Mailto,
    Link,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct AttachmentOut {
    pub(crate) content_type: String,
    pub(crate) name: String,
    /// The whole attachment's size in decoded bytes, not this page's.
    pub(crate) size: u64,
    pub(crate) text: Option<String>,
    /// One page of a binary part: up to 16,384 decoded bytes, base64 encoded.
    /// Join the decoded pages in order to rebuild the file.
    pub(crate) bytes_base64: Option<String>,
    /// The `offset` of the next page, or null on the last page.
    pub(crate) next_offset: Option<u64>,
    /// Hosted server only: a one-time `https` link that sends the whole file in one request,
    /// given with the first page of a file over 1 MiB. Anyone who holds the link can download
    /// the file once until it expires, so keep it out of anything you share.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) download_url: Option<String>,
    /// How long `download_url` works, in seconds from now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) download_expires_in_seconds: Option<u64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SavedAttachmentOut {
    pub(crate) path: String,
    pub(crate) size: u64,
    pub(crate) content_type: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct IdOut {
    pub(crate) id: String,
}

/// How far a sent message got.
#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Delivery {
    /// iCloud's mail server took the message.
    Accepted,
}

/// What became of the copy of a sent message in Sent Messages.
#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SentCopyOut {
    /// Saved; `id` names it.
    Saved,
    /// Saved, but the server gave no id for it.
    SavedWithoutId,
    /// There is no copy.
    NotSaved,
    /// There may or may not be a copy.
    Unknown,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SendOut {
    /// Id of the copy in Sent Messages, for the other mail tools. Set only when `sent_copy`
    /// is `saved`.
    pub(crate) id: Option<String>,
    /// Set when `sent_copy` is not `saved`. The message was still accepted.
    pub(crate) warning: Option<String>,
    /// `accepted`: iCloud's mail server took the message, so do not send it again. That is
    /// not proof it reached the recipient's inbox.
    pub(crate) delivery: Delivery,
    /// What became of the copy in Sent Messages.
    pub(crate) sent_copy: SentCopyOut,
    /// The `Message-ID` header of the message that was sent. It is not an `id`: no tool
    /// takes it.
    pub(crate) message_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnsubscribeStatus {
    /// An unsubscribe email was sent.
    Emailed,
    /// The sender's server accepted a one-click unsubscribe request.
    OneClick,
    /// Only a web link is on offer, and nothing was sent.
    LinkOnly,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct UnsubscribedOut {
    pub(crate) status: UnsubscribeStatus,
    /// Id of the copy in Sent Messages. Set only when `sent_copy` is `saved`.
    pub(crate) id: Option<String>,
    /// Set when an email was sent and `sent_copy` is not `saved`.
    pub(crate) warning: Option<String>,
    /// `accepted` when an email was sent: iCloud's mail server took it. That is not proof it
    /// reached the sender's inbox. Null when no email was sent.
    pub(crate) delivery: Option<Delivery>,
    /// What became of the copy in Sent Messages. Null when no email was sent.
    pub(crate) sent_copy: Option<SentCopyOut>,
    /// The `Message-ID` header of the email that was sent. Null when no email was sent.
    pub(crate) message_id: Option<String>,
    /// The sender's web links, as the sender wrote them. Empty when an email was sent.
    pub(crate) links: Vec<String>,
    /// What happened and what is left to do.
    pub(crate) note: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct MoveOut {
    pub(crate) moved: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct FlagsOut {
    pub(crate) updated: bool,
}

#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ServiceState {
    On,
    Off,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct ServiceOut {
    pub(crate) name: String,
    pub(crate) status: ServiceState,
    pub(crate) reason: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct AccountStatusOut {
    pub(crate) apple_id: String,
    pub(crate) services: Vec<ServiceOut>,
    pub(crate) version: &'static str,
}
