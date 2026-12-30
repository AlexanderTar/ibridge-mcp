// SPDX-License-Identifier: Apache-2.0

//! Server handler. One server is one account, with at most four tool calls in flight.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ibridge_core::{
    AttachmentRead, CalendarProvider, ContactsProvider, CoreError, Draft, FlagChange, MailSearch,
    Mailbox, MailboxPath, MailboxRole, Message, MessageId, MessageSummary, NATIVE_MAX_BYTES,
    NativeKind, OneClickFailure, RemindersProvider, SentCopy, Unsubscribe, UnsubscribeMethod,
    decode, encode, native_kind,
};
use rmcp::handler::server::prompt::PromptContext;
use rmcp::handler::server::router::prompt::PromptRouter;
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CacheScope, CallToolResult, CompleteRequestParams, CompleteResult, ContentBlock, ErrorData,
    GetPromptRequestParams, GetPromptResponse, Icon, Implementation, ListPromptsResult,
    PaginatedRequestParams, ProtocolVersion, ResourceContents, ServerCapabilities, ServerConfig,
    Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::account::{AccountSnapshot, ServiceStatus};
use crate::calendar_tools::{CALENDAR_TOOLS, CALENDAR_WRITE_TOOLS, NoCalendar};
use crate::completions::RecentNames;
use crate::contacts_tools::{CONTACTS_TOOLS, CONTACTS_WRITE_TOOLS, NoContacts};
use crate::download::DownloadOffers;
use crate::dto::{
    AccountStatusOut, AttachmentForm, AttachmentInfoOut, AttachmentOut, Delivery, FlagParams,
    FlagsOut, GetAttachmentParams, GetMessageParams, IdOut, MailboxListOut, MailboxOut, MessageOut,
    MoveMessagesParams, MoveOut, MoveParams, SaveAttachmentParams, SavedAttachmentOut,
    SearchHitOut, SearchOut, SearchParams, SendOut, SendParams, SentCopyOut, ServiceOut,
    ServiceState, UnsubscribeMethodOut, UnsubscribeMethodParam, UnsubscribeOut, UnsubscribeParams,
    UnsubscribeStatus, UnsubscribedOut,
};
use crate::error_map::{MappedError, map_core_error};
use crate::failure_log::{CallContext, logged_for, tool_label};
use crate::mail_api::{MailApi, MailDest, SentMail, Unsubscribed};
use crate::prompts::PROMPT_TOOLS;
use crate::sanitize::strip_hidden;
use crate::save::{safe_name, save_unique};

const MAX_IN_FLIGHT: usize = 4;
/// Most messages one `mail_move_messages` call takes.
const MAX_MOVE: usize = 200;
const DEFAULT_LIMIT: u32 = 25;
const MAX_LIMIT: u32 = 100;
const LINK_ONLY_NOTE: &str = "The sender offers only a web link and does not support one-click unsubscribe, so nothing was sent. The link is as the sender wrote it; open it in a browser to unsubscribe.";
const MAILTO_NOT_SENT: &str = "The sender also offers an unsubscribe email; it was not sent automatically. To send it, call mail_unsubscribe again with `\"method\": \"mailto\"`.";
const NO_OTHER_ROUTE: &str =
    "The message offers no other unsubscribe route that can be used automatically.";
const ONE_CLICK_NOTE: &str = "The sender's server accepted the one-click unsubscribe request. The sender decides when it takes effect.";
/// The most characters of a file name or a type a page carries.
const MAX_NAME: usize = 200;
const MAX_TYPE: usize = 100;
const SAVE_ATTACHMENT: &str = "mail_save_attachment";
const MAIL_TOOLS: &[&str] = &[
    "mail_create_draft",
    "mail_get_attachment",
    "mail_get_message",
    "mail_list_mailboxes",
    "mail_move",
    "mail_move_messages",
    "mail_save_attachment",
    "mail_search",
    "mail_send",
    "mail_set_flags",
    "mail_unsubscribe",
];
const WRITE_TOOLS: &[&str] = &[
    "mail_create_draft",
    "mail_move",
    "mail_move_messages",
    "mail_save_attachment",
    "mail_send",
    "mail_set_flags",
    "mail_unsubscribe",
];

macro_rules! try_mail {
    ($call:expr) => {
        match $call {
            Ok(value) => value,
            Err(error) => return mapped(&error),
        }
    };
}

/// Whether a service's tools are in the tool list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tools {
    /// The tools are listed.
    Shown,
    /// The tools are hidden.
    Hidden,
}

/// Which services' tools are listed, and where saved attachments go.
#[derive(Clone)]
struct Tools3 {
    mail: Tools,
    calendar: Tools,
    contacts: Tools,
    downloads: Option<Arc<Path>>,
    offers: Option<Arc<dyn DownloadOffers>>,
}

/// Who may call write tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    /// Write tools are hidden and rejected.
    ReadOnly,
    /// Read and write tools are available.
    ReadWrite,
}

/// MCP server for one account.
///
/// At most four tool calls run at once. A read-only server omits write tools
/// from the tool list and rejects a direct write call. Calendar and reminders
/// tools appear once [`IbridgeServer::with_calendar`] gives the server a backend,
/// and contacts tools once [`IbridgeServer::with_contacts`] does. A prompt is listed
/// only when every tool it names is.
pub struct IbridgeServer<M, C = NoCalendar, K = NoContacts> {
    access: Access,
    account: AccountSnapshot,
    /// What failure logs call the account, when the address is not to be derived from it.
    log_ref: Option<Arc<str>>,
    pub(crate) mail: Arc<M>,
    pub(crate) calendar: Arc<C>,
    pub(crate) contacts: Arc<K>,
    mail_tools: Tools,
    calendar_tools: Tools,
    contacts_tools: Tools,
    downloads: Option<Arc<Path>>,
    offers: Option<Arc<dyn DownloadOffers>>,
    gate: Arc<Semaphore>,
    /// What prompt argument completions last read.
    pub(crate) recent: Arc<RecentNames>,
    router: ToolRouter<Self>,
}

impl<M, C, K> fmt::Debug for IbridgeServer<M, C, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IbridgeServer")
            .field("access", &self.access)
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

impl<M, C, K> Clone for IbridgeServer<M, C, K> {
    fn clone(&self) -> Self {
        Self {
            access: self.access,
            account: self.account.clone(),
            log_ref: self.log_ref.clone(),
            mail: Arc::clone(&self.mail),
            calendar: Arc::clone(&self.calendar),
            contacts: Arc::clone(&self.contacts),
            mail_tools: self.mail_tools,
            calendar_tools: self.calendar_tools,
            contacts_tools: self.contacts_tools,
            downloads: self.downloads.clone(),
            offers: self.offers.clone(),
            gate: Arc::clone(&self.gate),
            recent: Arc::clone(&self.recent),
            router: self.router.clone(),
        }
    }
}

impl<M> IbridgeServer<M, NoCalendar, NoContacts>
where
    M: MailApi + Send + Sync + 'static,
{
    /// Hides write tools from the tool list and rejects write calls.
    #[must_use]
    pub fn read_only(account: AccountSnapshot, mail: Arc<M>) -> Self {
        Self::build(
            Access::ReadOnly,
            account,
            mail,
            Arc::new(NoCalendar),
            Arc::new(NoContacts),
        )
    }

    /// Shows read and write tools.
    #[must_use]
    pub fn read_write(account: AccountSnapshot, mail: Arc<M>) -> Self {
        Self::build(
            Access::ReadWrite,
            account,
            mail,
            Arc::new(NoCalendar),
            Arc::new(NoContacts),
        )
    }
}

impl<M, C, K> IbridgeServer<M, C, K>
where
    M: MailApi + Send + Sync + 'static,
    C: CalendarProvider + RemindersProvider + Send + Sync + 'static,
    K: ContactsProvider + Send + Sync + 'static,
{
    /// Shows the calendar and reminders tools, backed by `calendar`.
    #[must_use]
    pub fn with_calendar<C2>(self, calendar: Arc<C2>) -> IbridgeServer<M, C2, K>
    where
        C2: CalendarProvider + RemindersProvider + Send + Sync + 'static,
    {
        IbridgeServer::<M, C2, K>::build_with(
            self.access,
            self.account,
            self.mail,
            calendar,
            self.contacts,
            Tools3 {
                mail: self.mail_tools,
                calendar: Tools::Shown,
                contacts: self.contacts_tools,
                downloads: self.downloads,
                offers: self.offers,
            },
        )
    }

    /// Shows the contacts tools, backed by `contacts`.
    #[must_use]
    pub fn with_contacts<K2>(self, contacts: Arc<K2>) -> IbridgeServer<M, C, K2>
    where
        K2: ContactsProvider + Send + Sync + 'static,
    {
        IbridgeServer::<M, C, K2>::build_with(
            self.access,
            self.account,
            self.mail,
            self.calendar,
            contacts,
            Tools3 {
                mail: self.mail_tools,
                calendar: self.calendar_tools,
                contacts: Tools::Shown,
                downloads: self.downloads,
                offers: self.offers,
            },
        )
    }

    /// Shows `mail_save_attachment`, which saves files into `dir`.
    ///
    /// Only the local run modes call this. A hosted server never writes to disk.
    #[must_use]
    pub fn with_downloads(mut self, dir: PathBuf) -> Self {
        self.downloads = Some(Arc::from(dir));
        if self.access == Access::ReadWrite && self.mail_tools == Tools::Shown {
            self.router.enable_route(SAVE_ATTACHMENT);
        }
        self
    }

    /// Offers a one-time download link with the first page of a large attachment, made by
    /// `offers`. Only the hosted server calls this.
    #[must_use]
    pub fn with_download_links(mut self, offers: Arc<dyn DownloadOffers>) -> Self {
        self.offers = Some(offers);
        self
    }

    /// Names the account in failure logs as `reference`, instead of a hash of the Apple ID.
    ///
    /// The hosted server passes the account's database id. A hash of an address can be
    /// checked against a guessed address; an id cannot. Call it after
    /// [`Self::with_calendar`] and [`Self::with_contacts`], which start a new server.
    #[must_use]
    pub fn with_log_ref(mut self, reference: impl Into<Arc<str>>) -> Self {
        self.log_ref = Some(reference.into());
        self
    }

    /// Hides every contacts tool.
    #[must_use]
    pub fn without_contacts(mut self) -> Self {
        for name in CONTACTS_TOOLS {
            self.router.disable_route(*name);
        }
        self.contacts_tools = Tools::Hidden;
        self
    }

    /// Hides every calendar and reminders tool.
    #[must_use]
    pub fn without_calendar(mut self) -> Self {
        for name in CALENDAR_TOOLS {
            self.router.disable_route(*name);
        }
        self.calendar_tools = Tools::Hidden;
        self
    }

    /// Hides every mail tool. `account_status` stays.
    #[must_use]
    pub fn without_mail(mut self) -> Self {
        for name in MAIL_TOOLS {
            self.router.disable_route(*name);
        }
        self.mail_tools = Tools::Hidden;
        self
    }

    /// Whether write tools are hidden.
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        matches!(self.access, Access::ReadOnly)
    }

    /// Tools visible to the client, sorted by name.
    #[must_use]
    pub fn tools(&self) -> Vec<Tool> {
        self.router.list_all()
    }

    /// Whether the tool is listed.
    pub(crate) fn offers_tool(&self, name: &str) -> bool {
        self.router.has_route(name)
    }

    /// Whether the prompt is listed: every tool it names is.
    pub(crate) fn offers_prompt(&self, name: &str) -> bool {
        PROMPT_TOOLS.iter().any(|(prompt, tools)| {
            *prompt == name && tools.iter().all(|tool| self.offers_tool(tool))
        })
    }

    /// Logs a Sent copy that was not confirmed, under the account's log reference.
    fn log_sent_copy(&self, tool: &'static str, sent: &SentMail) {
        CallContext::new(&self.account.apple_id, self.log_ref.as_deref(), None, None)
            .sent_copy_unconfirmed(tool, &sent.copy);
    }

    /// Logs a completion whose names iCloud did not give. `prompt` and `argument` are this
    /// server's own names, never the caller's text.
    pub(crate) fn log_completion_failure(
        &self,
        prompt: &'static str,
        argument: &'static str,
        error: &CoreError,
    ) {
        CallContext::new(&self.account.apple_id, self.log_ref.as_deref(), None, None)
            .completion_failed(prompt, argument, error.kind());
    }

    /// The prompts whose tools are all offered.
    fn offered_prompts(&self) -> PromptRouter<Self>
    where
        M: MailApi + Send + Sync + 'static,
        C: CalendarProvider + RemindersProvider + Send + Sync + 'static,
        K: ContactsProvider + Send + Sync + 'static,
    {
        let mut prompts = Self::prompt_router();
        for (prompt, _) in PROMPT_TOOLS {
            if !self.offers_prompt(prompt) {
                prompts.remove_route(prompt);
            }
        }
        prompts
    }

    fn build(
        access: Access,
        account: AccountSnapshot,
        mail: Arc<M>,
        calendar: Arc<C>,
        contacts: Arc<K>,
    ) -> Self {
        let tools = Tools3 {
            mail: Tools::Shown,
            calendar: Tools::Hidden,
            contacts: Tools::Hidden,
            downloads: None,
            offers: None,
        };
        Self::build_with(access, account, mail, calendar, contacts, tools)
    }

    fn build_with(
        access: Access,
        account: AccountSnapshot,
        mail: Arc<M>,
        calendar: Arc<C>,
        contacts: Arc<K>,
        tools: Tools3,
    ) -> Self {
        let Tools3 {
            mail: mail_tools,
            calendar: calendar_tools,
            contacts: contacts_tools,
            downloads,
            offers,
        } = tools;
        let mut router = Self::tool_router() + Self::calendar_router() + Self::contacts_router();
        let mut hidden: Vec<&str> = Vec::new();
        if access == Access::ReadOnly {
            hidden.extend(WRITE_TOOLS);
            hidden.extend(CALENDAR_WRITE_TOOLS);
            hidden.extend(CONTACTS_WRITE_TOOLS);
        }
        if mail_tools == Tools::Hidden {
            hidden.extend(MAIL_TOOLS);
        }
        if downloads.is_none() {
            hidden.push(SAVE_ATTACHMENT);
        }
        if calendar_tools == Tools::Hidden {
            hidden.extend(CALENDAR_TOOLS);
        }
        if contacts_tools == Tools::Hidden {
            hidden.extend(CONTACTS_TOOLS);
        }
        for name in hidden {
            router.disable_route(name);
        }
        IbridgeServer {
            access,
            account,
            log_ref: None,
            mail,
            calendar,
            contacts,
            mail_tools,
            calendar_tools,
            contacts_tools,
            downloads,
            offers,
            gate: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            recent: Arc::default(),
            router,
        }
    }
}

#[tool_router]
impl<M, C, K> IbridgeServer<M, C, K>
where
    M: MailApi + Send + Sync + 'static,
    C: CalendarProvider + RemindersProvider + Send + Sync + 'static,
    K: ContactsProvider + Send + Sync + 'static,
{
    /// Lists mailboxes with their roles and counts.
    ///
    /// # Errors
    ///
    /// Returns an MCP error when the mailbox list cannot be read.
    #[tool(
        title = "List mailboxes",
        description = "Lists mailboxes with their roles and counts.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<MailboxListOut>(),
    )]
    pub async fn mail_list_mailboxes(&self) -> Result<CallToolResult, ErrorData> {
        let _permit = self.permit().await?;
        let mailboxes = try_mail!(self.mail.list_mailboxes().await);
        let listed: Vec<MailboxOut> = mailboxes.iter().map(mailbox_out).collect();
        let summary = format!("{} mailboxes", listed.len());
        respond(&MailboxListOut { mailboxes: listed }, summary)
    }

    /// Searches messages, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorData::invalid_params`] when the page size is above 100
    /// or a filter is not usable, and an MCP error when the search cannot be run.
    #[tool(
        title = "Search mail",
        description = "Searches messages, newest first. Subjects are as the sender wrote them.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<SearchOut>(),
    )]
    pub async fn mail_search(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let query = search_query(&params)?;
        let _permit = self.permit().await?;
        let page = try_mail!(self.mail.search(&query).await);
        let summary = if page.warnings == 0 {
            format!("{} messages", page.messages.len())
        } else {
            format!(
                "{} messages, {} skipped",
                page.messages.len(),
                page.warnings
            )
        };
        let messages = page.messages.iter().map(hit_out).collect();
        respond(
            &SearchOut {
                messages,
                next_cursor: page.next_cursor,
                warnings: page.warnings,
            },
            summary,
        )
    }

    /// Fetches one message, including its text and attachment list.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorData::invalid_params`] when the id or offset is not usable,
    /// and an MCP error when the message cannot be read.
    #[tool(
        title = "Get message",
        description = "Fetches one message, including its text and attachment list. The subject and body are as the sender wrote them.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<MessageOut>(),
    )]
    pub async fn mail_get_message(
        &self,
        Parameters(params): Parameters<GetMessageParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = require_id(&params.id)?;
        let offset = body_offset(params.offset)?;
        let _permit = self.permit().await?;
        let fetched = try_mail!(self.mail.get_message(&id, offset).await);
        let summary = format!("message from {}", fetched.message.from);
        respond(&message_out(&fetched.message, fetched.next_offset), summary)
    }

    /// Fetches one attachment as text or as a page of a binary file.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorData::invalid_params`] when the id or offset is not usable,
    /// and an MCP error when the part cannot be read.
    #[tool(
        title = "Get attachment",
        description = "Fetches one attachment. A PNG, JPEG, GIF or WebP image of at most 1 MiB (1,048,576 bytes) comes back as an image you can see, and a PDF of at most 1 MiB as an embedded document, in one call with offset 0; the structured content then holds only name, content_type and size. Any other binary file, a larger one, a call with an offset, or form \"bytes\" returns a page of up to 16 KiB as base64: in the text by default, or only in structured content bytes_base64 with form \"bytes\", which scripts use. While next_offset is set, call again with offset set to it; decode each page and join them in order to rebuild the file. A 20 MB file is 1,280 pages, about 21 minutes at 60 calls a minute. On the hosted server the first page of a file over 1 MiB also comes with download_url (named in the summary, and in structured content with download_expires_in_seconds): a one-time https link that sends the whole file in one request. Fetch it with curl or a script within 5 minutes, it works once, and anyone who holds it can download that file, so do not share it. mail_save_attachment (local stdio) saves a file in one call. Text is returned as text. The file name and text are as the sender wrote them.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<AttachmentOut>(),
    )]
    pub async fn mail_get_attachment(
        &self,
        Parameters(params): Parameters<GetAttachmentParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = require_id(&params.id)?;
        let offset = body_offset(params.offset)?;
        let _permit = self.permit().await?;
        let read = if params.form == AttachmentForm::Auto {
            AttachmentRead::Whole
        } else {
            AttachmentRead::Page
        };
        let fetched = try_mail!(
            self.mail
                .get_attachment(&id, &params.part, offset, read)
                .await
        );
        let part = fetched.attachment;
        let is_binary = part.bytes.is_some();
        let native = native_kind(&part.info.content_type);
        let whole_native = is_binary
            && offset == 0
            && fetched.next_offset.is_none()
            && params.form == AttachmentForm::Auto
            && native.is_some()
            && part
                .bytes
                .as_ref()
                .is_some_and(|bytes| u64::try_from(bytes.len()) == Ok(part.info.size));
        let mut out = AttachmentOut {
            content_type: clip(&strip_hidden(&part.info.content_type), MAX_TYPE),
            name: clip(&strip_hidden(&part.info.name), MAX_NAME),
            size: part.info.size,
            text: part.text.as_deref().map(strip_hidden),
            bytes_base64: part.bytes.as_ref().map(|bytes| {
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
            }),
            next_offset: widen(fetched.next_offset),
            download_url: None,
            download_expires_in_seconds: None,
        };
        // A file above the most a client shows whole, read from its start, also gets a link that
        // sends it in one request.
        if is_binary
            && offset == 0
            && usize::try_from(part.info.size).map_or(true, |size| size > NATIVE_MAX_BYTES)
            && let Some(offers) = &self.offers
            && let Some(link) = offers.offer(&id, &params.part).await
        {
            out.download_url = Some(link.url);
            out.download_expires_in_seconds = Some(link.expires_in.as_secs());
        }
        if whole_native
            && let Some(kind) = native
            && let Some(data) = out.bytes_base64.take()
        {
            return Ok(native_result(
                &out,
                data,
                &part.info.content_type,
                kind,
                &params,
            ));
        }
        if is_binary {
            return binary_page(out, params.form);
        }
        respond(&out, "attachment".to_owned())
    }

    /// Saves one attachment into the download folder and returns its path.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorData::invalid_params`] when the id is not usable, and an MCP
    /// error when the part cannot be read or the file cannot be written.
    #[tool(
        title = "Save attachment to disk",
        description = "Saves one attachment into the download folder and returns the file path. Local installs only.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<SavedAttachmentOut>(),
    )]
    pub async fn mail_save_attachment(
        &self,
        Parameters(params): Parameters<SaveAttachmentParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.reject_write()?;
        let Some(dir) = self.downloads.clone() else {
            return Err(ErrorData::invalid_params("tool not found", None));
        };
        let id = require_id(&params.id)?;
        let _permit = self.permit().await?;
        let file = try_mail!(self.mail.get_attachment_bytes(&id, &params.part).await);
        let Some(bytes) = file.bytes else {
            return mapped(&CoreError::Unsupported("saving attachments"));
        };
        let name = safe_name(&file.info.name, &file.info.part);
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let written = tokio::task::spawn_blocking(move || save_unique(&dir, &name, &bytes))
            .await
            .map_err(|_| ErrorData::internal_error("internal error", None))?;
        let path = match written {
            Ok(path) => path,
            Err(error) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "the attachment could not be saved: {}",
                    error.kind()
                ))]));
            }
        };
        respond(
            &SavedAttachmentOut {
                path: path.display().to_string(),
                size,
                content_type: file.info.content_type,
            },
            "attachment saved".to_owned(),
        )
    }

    /// Saves a draft in Drafts.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorData::invalid_params`] when the draft is not usable,
    /// and an MCP error when the draft cannot be saved.
    #[tool(
        title = "Create draft",
        description = "Saves a draft in Drafts.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<IdOut>(),
    )]
    pub async fn mail_create_draft(
        &self,
        Parameters(params): Parameters<SendParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.reject_write()?;
        let draft = draft_from(&params)?;
        let _permit = self.permit().await?;
        let id = try_mail!(self.mail.create_draft(&draft).await);
        let token = encode(&id);
        respond(&IdOut { id: token }, "draft saved".to_owned())
    }

    /// Sends a message and saves a copy in Sent Messages.
    ///
    /// A Sent copy that was not confirmed is a warning on a successful send, not a failed
    /// send.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorData::invalid_params`] when the message is not usable,
    /// and an MCP error when SMTP refuses the message.
    #[tool(
        title = "Send message",
        description = "Sends a message and saves a copy in Sent Messages. A result with `delivery: \"accepted\"` means iCloud's mail server took the message, so do not send it again, whatever `sent_copy` says about the saved copy; it is not proof the message reached the recipient's inbox. A tool error saying the message was not sent means nothing was delivered. A tool error saying delivery is unconfirmed means it may have been delivered: do not send it again until you know it did not arrive.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<SendOut>(),
    )]
    pub async fn mail_send(
        &self,
        Parameters(params): Parameters<SendParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.reject_write()?;
        let draft = draft_from(&params)?;
        let _permit = self.permit().await?;
        let sent = try_mail!(self.mail.send(&draft).await);
        self.log_sent_copy("mail_send", &sent);
        let out = send_out(sent);
        let summary = out.warning.clone().unwrap_or_else(|| "sent".to_owned());
        respond(&out, summary)
    }

    /// Unsubscribes from the sender of a message, like an unsubscribe button in a mail app.
    ///
    /// The tool takes the message id and, optionally, which route to use. The address comes
    /// from the message's own `List-Unsubscribe` header, which the sender wrote.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorData::invalid_params`] when the id is not usable, and an MCP error
    /// when the message cannot be read or SMTP refuses the email. A failed one-click POST is a tool error.
    #[tool(
        title = "Unsubscribe",
        description = "Unsubscribes from the sender of a message, like an unsubscribe button. Takes the message id and an optional method (`one_click` or `mailto`); the address or link is never given by the caller, it is the sender's own from the message. By default, if the sender supports one-click unsubscribe (RFC 8058), the server POSTs the request to the sender's https link with no account credentials; a failure is reported and nothing else is sent, and `method: \"mailto\"` then sends the sender's unsubscribe email instead. Otherwise an unsubscribe email is sent from the account and a copy is saved in Sent Messages. If the sender offers only a web link, nothing is sent and the link is returned as the sender wrote it.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<UnsubscribedOut>(),
    )]
    pub async fn mail_unsubscribe(
        &self,
        Parameters(params): Parameters<UnsubscribeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.reject_write()?;
        let id = require_id(&params.id)?;
        let _permit = self.permit().await?;
        let method = params.method.map(|method| match method {
            UnsubscribeMethodParam::OneClick => UnsubscribeMethod::OneClick,
            UnsubscribeMethodParam::Mailto => UnsubscribeMethod::Mailto,
        });
        match try_mail!(self.mail.unsubscribe(&id, method).await) {
            Unsubscribed::Emailed(sent) => {
                self.log_sent_copy("mail_unsubscribe", &sent);
                let out = send_out(sent);
                let summary = out
                    .warning
                    .clone()
                    .unwrap_or_else(|| "unsubscribe email sent".to_owned());
                respond(
                    &UnsubscribedOut {
                        status: UnsubscribeStatus::Emailed,
                        id: out.id,
                        warning: out.warning,
                        delivery: Some(out.delivery),
                        sent_copy: Some(out.sent_copy),
                        message_id: Some(out.message_id),
                        links: Vec::new(),
                        note: "An unsubscribe email was sent to the sender. The sender decides when it takes effect.".to_owned(),
                    },
                    summary,
                )
            }
            Unsubscribed::OneClicked => respond(
                &UnsubscribedOut {
                    status: UnsubscribeStatus::OneClick,
                    id: None,
                    warning: None,
                    delivery: None,
                    sent_copy: None,
                    message_id: None,
                    links: Vec::new(),
                    note: ONE_CLICK_NOTE.to_owned(),
                },
                "one-click unsubscribe accepted".to_owned(),
            ),
            Unsubscribed::OneClickFailed {
                failure,
                mailto_offered,
            } => {
                let next = if mailto_offered {
                    MAILTO_NOT_SENT
                } else {
                    NO_OTHER_ROUTE
                };
                Ok(CallToolResult::error(vec![ContentBlock::text(
                    one_click_failed(failure, next),
                )]))
            }
            Unsubscribed::Links(links) => respond(
                &UnsubscribedOut {
                    status: UnsubscribeStatus::LinkOnly,
                    id: None,
                    warning: None,
                    delivery: None,
                    sent_copy: None,
                    message_id: None,
                    links: links.iter().map(|link| strip_hidden(link)).collect(),
                    note: LINK_ONLY_NOTE.to_owned(),
                },
                "only a web link is on offer".to_owned(),
            ),
            Unsubscribed::MethodNotOffered(method) => {
                Ok(CallToolResult::error(vec![ContentBlock::text(
                    method_not_offered(method),
                )]))
            }
            _ => Ok(CallToolResult::error(vec![ContentBlock::text(
                "this message does not offer unsubscribe: it has no usable List-Unsubscribe header",
            )])),
        }
    }

    /// Moves a message to a mailbox or a role.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorData::invalid_params`] when the destination is not usable,
    /// and an MCP error when the move cannot be done.
    #[tool(
        title = "Move message",
        description = "Moves a message to a mailbox or a role.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<MoveOut>(),
    )]
    pub async fn mail_move(
        &self,
        Parameters(params): Parameters<MoveParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.reject_write()?;
        let id = require_id(&params.id)?;
        let destination = destination(params.mailbox.as_deref(), params.role.as_deref())?;
        let _permit = self.permit().await?;
        try_mail!(self.mail.move_message(&id, &destination).await);
        respond(&MoveOut { moved: true }, "moved".to_owned())
    }

    /// Moves up to 200 messages of one mailbox in one command.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorData::invalid_params`] when an id or the destination is not usable,
    /// and an MCP error when the move cannot be done.
    #[tool(
        title = "Move several messages",
        description = "Moves up to 200 messages of one mailbox to a mailbox or a role in one step. Messages that are already gone are skipped. If it fails, some may have moved; repeating the same call is safe.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<MoveOut>(),
    )]
    pub async fn mail_move_messages(
        &self,
        Parameters(params): Parameters<MoveMessagesParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.reject_write()?;
        if params.ids.is_empty() || params.ids.len() > MAX_MOVE {
            return Err(ErrorData::invalid_params(
                format!("move needs 1 to {MAX_MOVE} message ids"),
                None,
            ));
        }
        let ids = params
            .ids
            .iter()
            .map(|id| require_id(id))
            .collect::<Result<Vec<_>, _>>()?;
        let destination = destination(params.mailbox.as_deref(), params.role.as_deref())?;
        let _permit = self.permit().await?;
        try_mail!(self.mail.move_messages(&ids, &destination).await);
        respond(&MoveOut { moved: true }, "moved".to_owned())
    }

    /// Sets or clears seen and flagged. The same call again changes nothing.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorData::invalid_params`] when the id is not usable,
    /// and an MCP error when the flags cannot be stored.
    #[tool(
        title = "Set message flags",
        description = "Sets or clears seen and flagged. Repeating the same change does nothing more.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<FlagsOut>(),
    )]
    pub async fn mail_set_flags(
        &self,
        Parameters(params): Parameters<FlagParams>,
    ) -> Result<CallToolResult, ErrorData> {
        self.reject_write()?;
        let id = require_id(&params.id)?;
        let flags = FlagChange {
            seen: params.seen,
            flagged: params.flagged,
        };
        let _permit = self.permit().await?;
        try_mail!(self.mail.set_flags(&id, &flags).await);
        respond(&FlagsOut { updated: true }, "flags updated".to_owned())
    }

    /// Reports the signed-in address, each service, and the server version.
    ///
    /// # Errors
    ///
    /// Returns an MCP error when the status cannot be built.
    #[tool(
        title = "Get account status",
        description = "Reports the signed-in address, each service, and the server version.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = rmcp::handler::server::tool::schema_for_output::<AccountStatusOut>(),
    )]
    pub async fn account_status(&self) -> Result<CallToolResult, ErrorData> {
        let _permit = self.permit().await?;
        let status = AccountStatusOut {
            apple_id: self.account.apple_id.as_str().to_owned(),
            services: vec![
                service_out("mail", &self.account.mail),
                service_out("calendar", &self.account.calendar),
                service_out("contacts", &self.account.contacts),
            ],
            version: env!("CARGO_PKG_VERSION"),
        };
        let summary = status_summary(&status);
        respond(&status, summary)
    }

    pub(crate) fn reject_write(&self) -> Result<(), ErrorData> {
        if self.access == Access::ReadOnly {
            return Err(ErrorData::invalid_params("tool not found", None));
        }
        Ok(())
    }

    pub(crate) async fn permit(&self) -> Result<OwnedSemaphorePermit, ErrorData> {
        Arc::clone(&self.gate)
            .acquire_owned()
            .await
            .map_err(|_| ErrorData::internal_error("internal error", None))
    }
}

/// The line that says a calendar, reminders or contacts write created `what`. A create whose
/// `etag` could not be read back says so, because the item exists and creating it again
/// would duplicate it.
pub(crate) fn created_summary(what: &str, created: &ibridge_core::Created) -> String {
    if created.etag.is_some() {
        format!("{what} created")
    } else {
        format!(
            "{what} created, but its etag could not be read back. It exists, so do not create it again; list it to get an etag before changing or deleting it"
        )
    }
}

/// What a result says about a message SMTP accepted, the same for `mail_send` and for the
/// mailto route of `mail_unsubscribe`.
fn send_out(sent: SentMail) -> SendOut {
    let (sent_copy, warning) = match &sent.copy {
        SentCopy::Saved(_) => (SentCopyOut::Saved, None),
        SentCopy::SavedWithoutId(_) => (
            SentCopyOut::SavedWithoutId,
            Some(
                "The message was accepted and a copy was saved to Sent Messages, but the server gave no id for it. Do not send it again.",
            ),
        ),
        SentCopy::NotSaved(_) => (
            SentCopyOut::NotSaved,
            Some(
                "The message was accepted, but no copy of it was saved to Sent Messages. Do not send it again.",
            ),
        ),
        SentCopy::Unknown(_) => (
            SentCopyOut::Unknown,
            Some(
                "The message was accepted, but it is not known whether a copy was saved to Sent Messages. Do not send it again.",
            ),
        ),
    };
    SendOut {
        id: sent.copy.id().map(encode),
        warning: warning.map(str::to_owned),
        delivery: Delivery::Accepted,
        sent_copy,
        message_id: sent.message_id,
    }
}

pub(crate) fn respond<T: serde::Serialize>(
    value: &T,
    summary: String,
) -> Result<CallToolResult, ErrorData> {
    let json = serde_json::to_value(value)
        .map_err(|_| ErrorData::internal_error("internal error", None))?;
    let mut result = CallToolResult::structured(json);
    // Claude reads the text content, not `structuredContent`. `structured` already put the
    // serialized JSON in `content`, which the MCP spec asks for; the summary goes in front.
    result.content.insert(0, ContentBlock::text(summary));
    Ok(result)
}

/// A page of a binary attachment, with its bytes in one place only: the text content for
/// `auto` (a client shows the model that), `structuredContent.bytes_base64` for `bytes`.
///
/// The text is at most 21,848 base64 characters plus the metadata, whose name and type are
/// clipped, so it stays under 25,000 characters, and so under Claude Code's 25,000 token
/// cap whatever the tokenizer does.
fn binary_page(mut out: AttachmentOut, form: AttachmentForm) -> Result<CallToolResult, ErrorData> {
    let internal = |_| ErrorData::internal_error("internal error", None);
    let mut summary = match out.next_offset {
        Some(next) => format!("attachment page of {} bytes, next_offset {next}", out.size),
        None => format!("last attachment page of {} bytes", out.size),
    };
    // The link is in the summary and in structured content, not in the page's JSON as well.
    let link = out
        .download_url
        .take()
        .zip(out.download_expires_in_seconds.take());
    if let Some((url, seconds)) = &link {
        summary = format!(
            "{summary}. The whole file is one request at {url} (one use, valid {} minutes; fetch it with curl, and do not share it)",
            seconds.div_ceil(60)
        );
    }
    let mut content = vec![ContentBlock::text(summary)];
    if form == AttachmentForm::Auto {
        content.push(ContentBlock::text(
            serde_json::to_string(&out).map_err(internal)?,
        ));
        out.bytes_base64 = None;
    }
    (out.download_url, out.download_expires_in_seconds) = link.unzip();
    let mut result = CallToolResult::success(content);
    result.structured_content = Some(serde_json::to_value(&out).map_err(internal)?);
    Ok(result)
}

/// A whole image or document: one image block or one embedded resource that holds the file,
/// and metadata-only structured content. The resource uri names the message and the part.
fn native_result(
    out: &AttachmentOut,
    data: String,
    content_type: &str,
    kind: NativeKind,
    params: &GetAttachmentParams,
) -> CallToolResult {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let (word, block) = match kind {
        NativeKind::Document => (
            "document",
            ContentBlock::resource(
                ResourceContents::blob(
                    data,
                    format!("ibridge://attachment/{}/{}", params.id, params.part),
                )
                .with_mime_type(mime),
            ),
        ),
        _ => ("image", ContentBlock::image(data, mime)),
    };
    let summary = format!(
        "{word} attachment of {} bytes, returned as {word}",
        out.size
    );
    let mut result = CallToolResult::success(vec![ContentBlock::text(summary), block]);
    result.structured_content = serde_json::to_value(out).ok();
    result
}

/// At most `max` characters of `text`.
fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

pub(crate) fn mapped(error: &CoreError) -> Result<CallToolResult, ErrorData> {
    crate::failure_log::note_kind(error.kind());
    match map_core_error(error) {
        MappedError::Rpc(data) => Err(data),
        MappedError::Tool(message) => Ok(CallToolResult::error(vec![ContentBlock::text(
            message.into_owned(),
        )])),
    }
}

pub(crate) fn page_limit(limit: u32) -> Result<u32, ErrorData> {
    if limit == 0 {
        return Ok(DEFAULT_LIMIT);
    }
    if limit > MAX_LIMIT {
        return Err(ErrorData::invalid_params("limit must be at most 100", None));
    }
    Ok(limit)
}

fn body_offset(offset: u64) -> Result<usize, ErrorData> {
    usize::try_from(offset).map_err(|_| ErrorData::invalid_params("offset is too large", None))
}

fn require_id(token: &str) -> Result<MessageId, ErrorData> {
    decode(token).map_err(|_| ErrorData::invalid_params("invalid message id", None))
}

fn require_path(path: &str) -> Result<MailboxPath, ErrorData> {
    MailboxPath::try_from(path).map_err(|_| ErrorData::invalid_params("invalid mailbox path", None))
}

fn parse_role(name: &str) -> Result<MailboxRole, ErrorData> {
    match name.trim().to_ascii_lowercase().as_str() {
        "inbox" => Ok(MailboxRole::Inbox),
        "sent" => Ok(MailboxRole::Sent),
        "drafts" => Ok(MailboxRole::Drafts),
        "trash" => Ok(MailboxRole::Trash),
        "junk" => Ok(MailboxRole::Junk),
        "archive" => Ok(MailboxRole::Archive),
        "notes" => Ok(MailboxRole::Notes),
        _ => Err(ErrorData::invalid_params("unknown mailbox role", None)),
    }
}

fn role_name(role: MailboxRole) -> &'static str {
    match role {
        MailboxRole::Inbox => "inbox",
        MailboxRole::Sent => "sent",
        MailboxRole::Drafts => "drafts",
        MailboxRole::Trash => "trash",
        MailboxRole::Junk => "junk",
        MailboxRole::Archive => "archive",
        MailboxRole::Notes => "notes",
        MailboxRole::Other | _ => "other",
    }
}

fn search_query(params: &SearchParams) -> Result<MailSearch, ErrorData> {
    let mailbox = params.mailbox.as_deref().map(require_path).transpose()?;
    let role = params.role.as_deref().map(parse_role).transpose()?;
    Ok(MailSearch {
        mailbox,
        role,
        from: params.from.clone(),
        to: params.to.clone(),
        subject: params.subject.clone(),
        text: params.text.clone(),
        since: params.since.clone(),
        before: params.before.clone(),
        unread_only: params.unread.unwrap_or(false),
        flagged_only: params.flagged.unwrap_or(false),
        limit: page_limit(params.limit)?,
        cursor: params.cursor.clone(),
    })
}

fn draft_from(params: &SendParams) -> Result<Draft, ErrorData> {
    let reply_to = params.reply_to_id.as_deref().map(require_id).transpose()?;
    Ok(Draft {
        to: params.to.clone(),
        subject: params.subject.clone(),
        body: params.body.clone(),
        from: params.from.clone(),
        reply_to,
    })
}

fn destination(mailbox: Option<&str>, role: Option<&str>) -> Result<MailDest, ErrorData> {
    match (mailbox, role) {
        (Some(path), None) => Ok(MailDest::Path(require_path(path)?)),
        (None, Some(role)) => Ok(MailDest::Role(parse_role(role)?)),
        _ => Err(ErrorData::invalid_params(
            "move needs a mailbox or a role",
            None,
        )),
    }
}

fn mailbox_out(mailbox: &Mailbox) -> MailboxOut {
    MailboxOut {
        path: mailbox.path.as_str().to_owned(),
        role: role_name(mailbox.role).to_owned(),
        total: mailbox.total,
        unread: mailbox.unread,
    }
}

fn hit_out(hit: &MessageSummary) -> SearchHitOut {
    SearchHitOut {
        id: encode(&hit.id),
        from: strip_hidden(&hit.from),
        subject: strip_hidden(&hit.subject),
        date: hit.date.clone(),
        unread: hit.unread,
        flagged: hit.flagged,
    }
}

fn message_out(message: &Message, next_offset: Option<usize>) -> MessageOut {
    MessageOut {
        id: encode(&message.id),
        from: strip_hidden(&message.from),
        to: message.to.iter().map(|to| strip_hidden(to)).collect(),
        subject: strip_hidden(&message.subject),
        date: message.date.clone(),
        body: strip_hidden(&message.body),
        attachments: message
            .attachments
            .iter()
            .map(|info| AttachmentInfoOut {
                part: info.part.clone(),
                content_type: info.content_type.clone(),
                size: info.size,
                name: strip_hidden(&info.name),
            })
            .collect(),
        unsubscribe: unsubscribe_out(message.unsubscribe.as_ref()),
        next_offset: widen(next_offset),
    }
}

/// The error for a `method` the message does not offer. Nothing was sent.
fn method_not_offered(method: UnsubscribeMethod) -> String {
    let name = match method {
        UnsubscribeMethod::OneClick => "one-click unsubscribe",
        UnsubscribeMethod::Mailto => "an unsubscribe email",
        _ => "that unsubscribe method",
    };
    format!(
        "this message does not offer {name}, so nothing was sent. Omit `method` to use what the message does offer."
    )
}

/// What a failed one-click POST says: the failure class, that nothing else was sent, and
/// what `next` says about other routes. Nothing in it comes from the server.
fn one_click_failed(failure: OneClickFailure, next: &str) -> String {
    format!("one-click unsubscribe failed: {failure}. Nothing was sent. {next}")
}

fn unsubscribe_out(options: Option<&Unsubscribe>) -> UnsubscribeOut {
    let methods: Vec<UnsubscribeMethodOut> = options
        .map_or_default(Unsubscribe::methods)
        .into_iter()
        .filter_map(|method| match method {
            UnsubscribeMethod::OneClick => Some(UnsubscribeMethodOut::OneClick),
            UnsubscribeMethod::Mailto => Some(UnsubscribeMethodOut::Mailto),
            UnsubscribeMethod::Link => Some(UnsubscribeMethodOut::Link),
            _ => None,
        })
        .collect();
    UnsubscribeOut {
        available: !methods.is_empty(),
        methods,
    }
}

fn widen(offset: Option<usize>) -> Option<u64> {
    offset.map(|offset| u64::try_from(offset).unwrap_or(u64::MAX))
}

fn service_out(name: &str, status: &ServiceStatus) -> ServiceOut {
    match status {
        ServiceStatus::On => ServiceOut {
            name: name.to_owned(),
            status: ServiceState::On,
            reason: None,
        },
        ServiceStatus::Off { reason } => ServiceOut {
            name: name.to_owned(),
            status: ServiceState::Off,
            reason: Some(reason.clone()),
        },
    }
}

fn status_summary(status: &AccountStatusOut) -> String {
    let mut parts = Vec::with_capacity(status.services.len() + 2);
    parts.push(format!("signed in as {}", status.apple_id));
    for service in &status.services {
        if let Some(reason) = &service.reason {
            parts.push(format!("{} off: {reason}", service.name));
        } else {
            parts.push(format!("{} on", service.name));
        }
    }
    parts.push(format!("version {}", status.version));
    parts.join("; ")
}

/// The product site's icons. A client may fetch them; the server never does. The hosted
/// server replaces them with the icons at its own public URL.
fn site_icons() -> Vec<Icon> {
    vec![
        Icon::new("https://ibridge.fyi/favicon.svg")
            .with_mime_type("image/svg+xml")
            .with_sizes(vec!["any".to_owned()]),
        Icon::new("https://ibridge.fyi/icon-512.png")
            .with_mime_type("image/png")
            .with_sizes(vec!["512x512".to_owned()]),
    ]
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the generated tool listing returns without waiting"
)]
#[tool_handler(router = self.router)]
impl<M, C, K> ServerHandler for IbridgeServer<M, C, K>
where
    M: MailApi + Send + Sync + 'static,
    C: CalendarProvider + RemindersProvider + Send + Sync + 'static,
    K: ContactsProvider + Send + Sync + 'static,
{
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_prompts()
            .enable_completions()
            .build();
        // The set of prompts never changes while a session is open.
        if let Some(prompts) = capabilities.prompts.as_mut() {
            prompts.list_changed = Some(false);
        }
        ServerConfig::new(capabilities).with_server_info(
            Implementation::new("ibridge", env!("CARGO_PKG_VERSION")).with_icons(site_icons()),
        )
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        Ok(CompleteResult::new(self.suggestions(&request).await?))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let mut listed = ListPromptsResult::with_all_items(self.offered_prompts().list_all());
        // The same cache hints the generated tool list carries.
        if context
            .protocol_version()
            .is_some_and(|version| version >= ProtocolVersion::V_2026_07_28)
        {
            listed = listed.with_ttl_ms(0).with_cache_scope(CacheScope::Public);
        }
        Ok(listed)
    }

    // Written out rather than generated: the generated errors quote what the caller sent,
    // and argument values never reach error text.
    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let prompts = self.offered_prompts();
        if !prompts.has_route(&request.name) {
            return Err(ErrorData::invalid_params(
                "unknown prompt; prompts/list names the ones offered",
                None,
            ));
        }
        let prompt = PromptContext::new(self, request.name, request.arguments, context);
        // A prompt cannot fail, so the only error is an argument that could not be read.
        prompts.get_prompt(prompt).await.map_err(|_| {
            ErrorData::invalid_params("a required prompt argument is missing or is not text", None)
        })
    }

    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, ErrorData> {
        let tool = tool_label(&request.name).to_owned();
        let call_log = CallContext::new(
            &self.account.apple_id,
            self.log_ref.as_deref(),
            self.router.get(&request.name),
            request.arguments.as_ref(),
        );
        logged_for(&tool, &call_log, async {
            let call = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
            self.router.call(call).await
        })
        .await
    }
}
