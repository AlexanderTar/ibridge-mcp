// SPDX-License-Identifier: Apache-2.0

//! One set of providers per account, shared by every grant of that account.
//!
//! The cache holds what is safe to keep between calls: pooled IMAP sessions, the
//! per-account limit of four calls at once, and the tool servers built on them. It never
//! holds a password. A call's password lives in the call's credentials scope and
//! reaches a provider only through `ibridge_auth::call_credentials`.
//!
//! Things to know about:
//!
//! - A pooled session serves every grant of its account, so a grant whose password was
//!   revoked at Apple keeps working while another grant keeps the pool warm, and is not
//!   counted toward revocation. Users must also revoke the grant on the account page.
//! - Dropping an account (a revoked grant, a deletion) removes the entry at once, but calls
//!   already running keep the old entry until they finish. A call that arrives meanwhile
//!   builds a new entry, so for that short while the account can briefly exceed its two
//!   IMAP connections and four calls. The old connections close when the last such call ends.
//! - The tool servers each carry their own four-call gate inside `IbridgeServer`. The
//!   account gate here is the one that counts; the inner ones never block.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use ibridge_auth::{LoginLog, with_call_credentials};
use ibridge_core::{AppleId, CalendarProvider, ContactsProvider, RemindersProvider};
use ibridge_server::{AccountSnapshot, IbridgeServer, MailApi, ServiceStatus, log_failure};
use rmcp::RoleServer;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CompleteRequestParams, CompleteResult,
    ContentBlock, ErrorData, GetPromptRequestParams, GetPromptResponse, ListPromptsResult,
    ListToolsResult, PaginatedRequestParams, ServerConfig,
};
use rmcp::service::RequestContext;
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::download::{LinkOffers, with_grant};
use crate::middleware::CallAuth;
use crate::server::{ScopedServers, ServerSource, call_auth};
use crate::store::{GrantId, Services, Store};

/// Tool calls one account may have in flight at once.
const CALLS_PER_ACCOUNT: usize = 4;
/// How long an account's providers stay cached with no calls.
const IDLE: Duration = Duration::from_mins(5);

/// The providers for one account.
#[derive(Debug)]
pub struct Providers<M, C, K> {
    /// Mail.
    pub mail: Arc<M>,
    /// Calendar and reminders.
    pub calendar: Arc<C>,
    /// Contacts.
    pub contacts: Arc<K>,
}

/// Builds an account's providers.
pub trait Backend: Send + Sync + 'static {
    /// Mail backend.
    type Mail: MailApi + Send + Sync + 'static;
    /// Calendar and reminders backend.
    type Calendar: CalendarProvider + RemindersProvider + Send + Sync + 'static;
    /// Contacts backend.
    type Contacts: ContactsProvider + Send + Sync + 'static;

    /// Builds the providers for `apple_id`. They hold no password: a provider that
    /// needs one reads the current call's through `ibridge_auth::call_credentials`.
    fn open(&self, apple_id: &AppleId) -> Providers<Self::Mail, Self::Calendar, Self::Contacts>;
}

/// The tool server an account's cache entry hands out.
pub type AccountServer<B> = Account<
    IbridgeServer<<B as Backend>::Mail, <B as Backend>::Calendar, <B as Backend>::Contacts>,
>;

struct Gate {
    permits: Semaphore,
    last_used: Mutex<Instant>,
    /// Forgets the account's cache entry, which closes its pooled sessions.
    evict: Box<dyn Fn() + Send + Sync>,
}

impl Gate {
    fn new(evict: Box<dyn Fn() + Send + Sync>) -> Self {
        Self {
            permits: Semaphore::new(CALLS_PER_ACCOUNT),
            last_used: Mutex::new(Instant::now()),
            evict,
        }
    }

    fn touch(&self) {
        *self
            .last_used
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    /// No call is running and none has run for `idle`.
    fn expired(&self, idle: Duration) -> bool {
        self.permits.available_permits() == CALLS_PER_ACCOUNT
            && self
                .last_used
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .elapsed()
                > idle
    }
}

/// What a call needs to know to count an auth failure: where failures are counted,
/// where a user reconnects, and what time it is.
struct Watch {
    store: Store,
    account_url: String,
    clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
}

/// The cache's entries: one per account and per set of services its grants found on.
type Entries<S> = HashMap<(AppleId, Services), Entry<S>>;

struct Entry<S> {
    servers: Arc<ScopedServers<S>>,
    gate: Arc<Gate>,
}

/// A tool server that runs at most four calls at once for its account.
#[derive(Debug)]
pub struct Account<S> {
    inner: S,
    gate: Arc<Gate>,
    watch: Arc<Watch>,
}

impl Watch {
    /// Counts a refused or accepted login of a request against or for the grant.
    async fn count(&self, gate: &Gate, grant: GrantId, log: &LoginLog) {
        // A store fault must neither hide the auth error the caller needs to see, nor fail
        // a call that worked.
        if log.rejected() && !log.accepted() {
            if self
                .store
                .note_auth_failure(grant, (self.clock)())
                .await
                .unwrap_or(false)
            {
                (gate.evict)();
            }
        } else if log.accepted() {
            let _ = self.store.note_auth_success(grant).await;
        }
    }

    /// Tells the user of a call whose login was refused where to reconnect.
    fn reconnect_hint(
        &self,
        result: Result<CallToolResponse, ErrorData>,
    ) -> Result<CallToolResponse, ErrorData> {
        match result {
            Ok(CallToolResponse::Complete(done)) if done.is_error == Some(true) => {
                Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                    ContentBlock::text(format!(
                        "authentication failed; iCloud refused the app-specific password. Reconnect at {}",
                        self.account_url
                    )),
                ])))
            }
            other => other,
        }
    }
}

impl std::fmt::Debug for Watch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Watch").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Gate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Gate").finish_non_exhaustive()
    }
}

impl<S: ServerHandler> Account<S> {
    /// Runs `request`, which may read the account: one of the account's four at once, with
    /// the call's own password visible to the providers and its login counted. Also says
    /// whether the login was refused.
    async fn with_login<T>(
        &self,
        call: &CallAuth,
        request: impl Future<Output = T>,
    ) -> Result<(T, bool), ErrorData> {
        let (credentials, grant) = (Arc::clone(call.credentials()), call.grant());
        let _permit = self
            .gate
            .permits
            .acquire()
            .await
            .map_err(|_| ErrorData::internal_error("internal error", None))?;
        // The password is visible to the providers for this call, and to nothing after it.
        let log = Arc::new(LoginLog::new());
        let result =
            with_call_credentials(credentials, Arc::clone(&log), with_grant(grant, request)).await;
        self.gate.touch();
        self.watch.count(&self.gate, grant, &log).await;
        Ok((result, log.rejected() && !log.accepted()))
    }
}

impl<S: ServerHandler> ServerHandler for Account<S> {
    fn get_info(&self) -> ServerConfig {
        self.inner.get_info()
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.inner.list_tools(request, context).await
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        self.inner.list_prompts(request, context).await
    }

    // A prompt is static text: it needs no password and no call permit.
    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        self.inner.get_prompt(request, context).await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // The inner server logs what fails inside it. This logs what stops a call first.
        let tool = request.name.to_string();
        let refused = |error: ErrorData| {
            log_failure(&tool, &error);
            error
        };
        let call = call_auth(&context).map_err(refused)?.clone();
        let (result, login_refused) = self
            .with_login(&call, self.inner.call_tool(request, context))
            .await
            .map_err(refused)?;
        if login_refused {
            self.watch.reconnect_hint(result)
        } else {
            result
        }
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        let call = call_auth(&context)?.clone();
        let (result, _login_refused) = self
            .with_login(&call, self.inner.complete(request, context))
            .await?;
        result
    }
}

impl<B: Backend> std::fmt::Debug for AccountCache<B> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccountCache")
            .field("accounts", &self.len())
            .finish_non_exhaustive()
    }
}

/// Providers for every account with recent calls, keyed by the Apple ID and by what the
/// grant's sign-in found out about each service.
///
/// An `AppleId` is lowercase, so every spelling of an address is one account. Two grants of
/// one account that found different services on get separate entries, because their tool lists differ.
pub struct AccountCache<B: Backend> {
    backend: B,
    idle: Duration,
    watch: Arc<Watch>,
    /// Where download links point, such as `https://mcp.ibridge.fyi/download/`, when they are on.
    download_base: Option<String>,
    entries: Arc<Mutex<Entries<AccountServer<B>>>>,
}

impl<B: Backend> AccountCache<B> {
    /// A cache that drops an account's providers after five idle minutes.
    ///
    /// Auth failures are counted in `store`. `account_url` is the account page a failed
    /// call tells the user to visit.
    #[must_use]
    pub fn new(backend: B, store: Store, account_url: String) -> Self {
        Self {
            backend,
            idle: IDLE,
            watch: Arc::new(Watch {
                store,
                account_url,
                clock: Arc::new(SystemTime::now),
            }),
            download_base: None,
            entries: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Turns on one-time download links for large attachments. A link is `base` and the
    /// link's secret, so `base` ends with a slash and names the download route.
    #[must_use]
    pub(crate) fn download_links_at(mut self, base: String) -> Self {
        self.download_base = Some(base);
        self
    }

    /// Drops an account's providers after `idle` with no calls.
    #[must_use]
    pub fn idle(mut self, idle: Duration) -> Self {
        self.idle = idle;
        self
    }

    /// Reads the time from `clock`, so a test can let 15 minutes pass.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn clock(mut self, clock: impl Fn() -> SystemTime + Send + Sync + 'static) -> Self {
        self.watch = Arc::new(Watch {
            store: self.watch.store.clone(),
            account_url: self.watch.account_url.clone(),
            clock: Arc::new(clock),
        });
        self
    }

    /// The cache's clock, which a test can run ahead of the real one.
    pub(crate) fn now(&self) -> SystemTime {
        (self.watch.clock)()
    }

    /// A mail backend for `apple_id` that holds no password, for a caller that brings one.
    pub(crate) fn mail(&self, apple_id: &AppleId) -> Arc<B::Mail> {
        self.backend.open(apple_id).mail
    }

    /// How many accounts are cached.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Whether no account is cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Forgets an account and closes its pooled sessions.
    ///
    /// Call this when a grant is revoked and when an account is deleted or suspended.
    pub fn drop_account(&self, apple_id: &AppleId) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(owner, _), _| owner != apple_id);
    }

    /// Closes idle accounts and drops expired download links on a timer, so a quiet server does
    /// not keep sockets or sealed passwords around.
    ///
    /// The task ends when the cache is dropped.
    pub fn spawn_sweeper(&self) -> tokio::task::JoinHandle<()> {
        let entries = Arc::downgrade(&self.entries);
        let watch = Arc::downgrade(&self.watch);
        let idle = self.idle;
        let every = (idle / 4).max(Duration::from_millis(10));
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            loop {
                tick.tick().await;
                let (Some(entries), Some(watch)) = (entries.upgrade(), watch.upgrade()) else {
                    return;
                };
                entries
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .retain(|_, entry| !entry.gate.expired(idle));
                // Expired download links hold sealed passwords; a quiet server drops them too.
                // A store fault is tried again on the next tick.
                let _ = watch
                    .store
                    .sweep_expired_download_links((watch.clock)())
                    .await;
            }
        })
    }

    fn build(
        &self,
        apple_id: &AppleId,
        account_id: i64,
        services: &Services,
    ) -> Entry<AccountServer<B>> {
        let providers = self.backend.open(apple_id);
        let status = |reason: &Option<String>| {
            reason
                .clone()
                .map_or(ServiceStatus::On, |reason| ServiceStatus::Off { reason })
        };
        let account = AccountSnapshot {
            apple_id: apple_id.clone(),
            mail: status(&services.mail),
            calendar: status(&services.calendar),
            contacts: status(&services.contacts),
        };
        let entries = Arc::downgrade(&self.entries);
        let key = (apple_id.clone(), services.clone());
        let gate = Arc::new(Gate::new(Box::new(move || {
            if let Some(entries) = entries.upgrade() {
                entries
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&key);
            }
        })));
        let server = |read_write: bool| {
            let base = if read_write {
                IbridgeServer::read_write(account.clone(), Arc::clone(&providers.mail))
            } else {
                IbridgeServer::read_only(account.clone(), Arc::clone(&providers.mail))
            };
            // Failures are logged under the database id: a log reader holding a list of
            // addresses cannot match it to one.
            let mut inner = base
                .with_calendar(Arc::clone(&providers.calendar))
                .with_contacts(Arc::clone(&providers.contacts))
                .with_log_ref(account_id.to_string());
            // A service the sign-in found off lists no tools; `account_status` says why.
            if services.mail.is_some() {
                inner = inner.without_mail();
            }
            if services.calendar.is_some() {
                inner = inner.without_calendar();
            }
            if services.contacts.is_some() {
                inner = inner.without_contacts();
            }
            if let Some(base) = &self.download_base {
                inner = inner.with_download_links(Arc::new(LinkOffers::new(
                    self.watch.store.clone(),
                    Arc::clone(&self.watch.clock),
                    base.clone(),
                )));
            }
            Account {
                inner,
                gate: Arc::clone(&gate),
                watch: Arc::clone(&self.watch),
            }
        };
        Entry {
            servers: Arc::new(ScopedServers {
                read_only: server(false),
                read_write: server(true),
            }),
            gate,
        }
    }
}

impl<B: Backend> ServerSource for AccountCache<B> {
    type Server = AccountServer<B>;

    fn servers(&self, call: &CallAuth) -> Arc<ScopedServers<Self::Server>> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        // Also dropped here, so a cache with no sweeper still forgets idle accounts.
        entries.retain(|_, entry| !entry.gate.expired(self.idle));
        let entry = entries
            .entry((call.apple_id().clone(), call.services().clone()))
            .or_insert_with(|| self.build(call.apple_id(), call.account_id(), call.services()));
        entry.gate.touch();
        Arc::clone(&entry.servers)
    }
}

#[cfg(test)]
mod tests {
    use std::future::{Future, ready};
    use std::io;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use std::time::{Duration, SystemTime};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::header;
    use ibridge_core::{AppleId, CoreError, MailSearch, Mailbox, MessageId};
    use ibridge_mail::{Connect, ImapPool};
    use ibridge_server::{
        MailApi, MailBody, MailDest, MailHitPage, MailPart, NoCalendar, NoContacts, SentMail,
    };
    use ibridge_testkit::imap_fake::{FakeImap, FakeScript};
    use secrecy::{ExposeSecret as _, SecretString};
    use serde_json::{Value, json};
    use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
    use tokio::sync::Semaphore;
    use tower::ServiceExt as _;

    use super::{AccountCache, Backend, Providers};
    use crate::middleware::{Gating, protect};
    use crate::oauth::{Access, OAuthConfig};
    use crate::server::mcp_router;
    use crate::store::{Scope, Store};
    use crate::test_app::{completion_request, send};

    const ACCOUNT_URL: &str = "https://ibridge.example/account";
    const METADATA: &str = "https://ibridge.example/.well-known/oauth-protected-resource/mcp";

    /// A fake IMAP connection that counts how many are open.
    #[derive(Debug)]
    struct Tracked {
        inner: DuplexStream,
        live: Arc<AtomicUsize>,
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl AsyncRead for Tracked {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for Tracked {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// Connects to the next fake server in `fakes`, and keeps using the last one.
    struct TrackedConnect {
        fakes: Arc<[FakeImap]>,
        next: Arc<AtomicUsize>,
        live: Arc<AtomicUsize>,
    }

    impl Connect for TrackedConnect {
        type Stream = Tracked;

        fn connect(&self) -> impl Future<Output = io::Result<Self::Stream>> + Send {
            self.live.fetch_add(1, Ordering::SeqCst);
            let index = self
                .next
                .fetch_add(1, Ordering::SeqCst)
                .min(self.fakes.len() - 1);
            ready(Ok(Tracked {
                inner: self.fakes[index].connect(),
                live: Arc::clone(&self.live),
            }))
        }
    }

    /// Counts calls inside the mail backend, and can hold them there.
    struct Hold {
        gate: Semaphore,
        in_flight: AtomicUsize,
        peak: AtomicUsize,
    }

    /// Mail over a per-call-credential IMAP pool. Only `list_mailboxes` is real.
    struct ImapMail {
        pool: ImapPool<TrackedConnect>,
        hold: Option<Arc<Hold>>,
    }

    const OFF: CoreError = CoreError::Unsupported("idle");

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the unused operations answer without waiting"
    )]
    impl MailApi for ImapMail {
        async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
            if let Some(hold) = &self.hold {
                let now = hold.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                hold.peak.fetch_max(now, Ordering::SeqCst);
                hold.gate.acquire().await.expect("gate open").forget();
                hold.in_flight.fetch_sub(1, Ordering::SeqCst);
            }
            self.pool.list_mailboxes().await
        }

        async fn search(&self, _query: &MailSearch) -> Result<MailHitPage, CoreError> {
            Err(OFF)
        }

        async fn get_message(
            &self,
            _id: &MessageId,
            _offset: usize,
        ) -> Result<MailBody, CoreError> {
            Err(OFF)
        }

        async fn get_attachment(
            &self,
            _id: &MessageId,
            _part: &str,
            _offset: usize,
            _read: ibridge_core::AttachmentRead,
        ) -> Result<MailPart, CoreError> {
            Err(OFF)
        }

        async fn create_draft(&self, _draft: &ibridge_core::Draft) -> Result<MessageId, CoreError> {
            Err(OFF)
        }

        async fn send(&self, _draft: &ibridge_core::Draft) -> Result<SentMail, CoreError> {
            Err(OFF)
        }

        async fn move_message(
            &self,
            _id: &MessageId,
            _destination: &MailDest,
        ) -> Result<(), CoreError> {
            Err(OFF)
        }

        async fn set_flags(
            &self,
            _id: &MessageId,
            _flags: &ibridge_core::FlagChange,
        ) -> Result<(), CoreError> {
            Err(OFF)
        }
    }

    struct TestBackend {
        fakes: Arc<[FakeImap]>,
        next: Arc<AtomicUsize>,
        live: Arc<AtomicUsize>,
        hold: Option<Arc<Hold>>,
    }

    impl Backend for TestBackend {
        type Mail = ImapMail;
        type Calendar = NoCalendar;
        type Contacts = NoContacts;

        fn open(&self, apple_id: &AppleId) -> Providers<ImapMail, NoCalendar, NoContacts> {
            let connector = TrackedConnect {
                fakes: Arc::clone(&self.fakes),
                next: Arc::clone(&self.next),
                live: Arc::clone(&self.live),
            };
            Providers {
                mail: Arc::new(ImapMail {
                    pool: ImapPool::per_call(apple_id.clone(), connector),
                    hold: self.hold.clone(),
                }),
                calendar: Arc::new(NoCalendar),
                contacts: Arc::new(NoContacts),
            }
        }
    }

    struct Rig {
        store: Store,
        fake: FakeImap,
        live: Arc<AtomicUsize>,
        cache: Arc<AccountCache<TestBackend>>,
        app: Router,
        /// Seconds the cache's clock runs ahead of the real one.
        skew: Arc<AtomicU64>,
    }

    impl Rig {
        fn advance(&self, minutes: u64) {
            self.skew.fetch_add(minutes * 60, Ordering::SeqCst);
        }
    }

    async fn rig(script: FakeScript, hold: Option<Arc<Hold>>, idle: Duration) -> Rig {
        rig_with(vec![script], hold, idle).await
    }

    /// A rig whose IMAP connections go to `scripts` in turn, the last one for good.
    async fn rig_with(scripts: Vec<FakeScript>, hold: Option<Arc<Hold>>, idle: Duration) -> Rig {
        let store = Store::memory().await.expect("store");
        let fakes: Arc<[FakeImap]> = scripts.into_iter().map(FakeImap::spawn).collect();
        let fake = fakes[0].clone();
        let live = Arc::new(AtomicUsize::new(0));
        let backend = TestBackend {
            fakes,
            next: Arc::new(AtomicUsize::new(0)),
            live: Arc::clone(&live),
            hold,
        };
        let skew = Arc::new(AtomicU64::new(0));
        let ahead = Arc::clone(&skew);
        let cache = Arc::new(
            AccountCache::new(backend, store.clone(), ACCOUNT_URL.to_owned())
                .idle(idle)
                .clock(move || {
                    SystemTime::now() + Duration::from_secs(ahead.load(Ordering::SeqCst))
                }),
        );
        let config =
            OAuthConfig::new("https://ibridge.example", Access::MultiTenant).expect("public url");
        let info = ibridge_server::IbridgeServer::read_only(
            ibridge_server::AccountSnapshot {
                apple_id: AppleId::try_from("ada@icloud.com").expect("apple id"),
                mail: ibridge_server::ServiceStatus::On,
                calendar: ibridge_server::ServiceStatus::On,
                contacts: ibridge_server::ServiceStatus::On,
            },
            Arc::new(crate::test_mail::IdleMail),
        );
        let info = rmcp::ServerHandler::get_info(&info);
        let app = protect(
            mcp_router(Arc::clone(&cache), info, &config),
            store.clone(),
            METADATA.to_owned(),
            Gating::Off,
        );
        Rig {
            store,
            fake,
            live,
            cache,
            app,
            skew,
        }
    }

    /// An access token for `apple_id` whose sealed password is `asp`.
    async fn token(store: &Store, apple_id: &str, asp: &str, scope: Scope) -> String {
        let now = SystemTime::now();
        let apple = AppleId::try_from(apple_id).expect("apple id");
        let code = store
            .seal_under_code(&apple, &SecretString::from(asp), scope, now, None)
            .await
            .expect("seal");
        let issued = store
            .exchange_code(code.code.expose_secret(), now)
            .await
            .expect("exchange");
        issued.access.expose_secret().to_owned()
    }

    /// Calls `mail_list_mailboxes` and returns the JSON-RPC message.
    async fn list_mailboxes(app: &Router, bearer: &str) -> Value {
        let response = raw_list_mailboxes(app, bearer).await;
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|error| panic!("a JSON reply, got {bytes:?}: {error}"))
    }

    /// Calls `mail_list_mailboxes` and returns the HTTP response unread.
    async fn raw_list_mailboxes(app: &Router, bearer: &str) -> axum::response::Response {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "mail_list_mailboxes",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1.0"},
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            },
        });
        let request = Request::post("/mcp")
            .header(header::HOST, "ibridge.example")
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", "mail_list_mailboxes")
            .body(Body::from(body.to_string()))
            .expect("request");
        app.clone().oneshot(request).await.expect("response")
    }

    /// Asks for mailbox suggestions and returns the suggested values.
    async fn mailbox_suggestions(app: &Router, bearer: &str) -> Value {
        let reply = send(app, completion_request(bearer)).await;
        let message: Value = serde_json::from_str(&reply.text)
            .unwrap_or_else(|error| panic!("a JSON reply, got {}: {error}", reply.text));
        message["result"]["completion"]["values"].clone()
    }

    fn succeeded(message: &Value) -> bool {
        message.get("error").is_none() && message["result"]["isError"] != json!(true)
    }

    #[tokio::test]
    async fn hosted_reuses_pooled_imap_session() {
        let rig = rig(FakeScript::default(), None, Duration::from_mins(5)).await;
        let first = token(&rig.store, "ada@icloud.com", "pw-1", Scope::ReadWrite).await;
        let second = token(&rig.store, "ada@icloud.com", "pw-1", Scope::Read).await;

        let one = list_mailboxes(&rig.app, &first).await;
        let two = list_mailboxes(&rig.app, &second).await;

        assert!(succeeded(&one), "first call: {one}");
        assert!(succeeded(&two), "second call, another grant: {two}");
        assert_eq!(
            rig.fake.connection_count(),
            1,
            "both grants of one account share a pooled IMAP connection"
        );
        assert_eq!(rig.fake.login_count(), 1, "the second call does not log in");
    }

    #[tokio::test]
    async fn a_completion_reads_the_mailboxes_with_the_calls_own_credential() {
        let script = FakeScript {
            accepts_password: Some("pw-current".to_owned()),
            ..FakeScript::default()
        };
        let rig = rig(script, None, Duration::from_mins(5)).await;
        let current = token(&rig.store, "ada@icloud.com", "pw-current", Scope::Read).await;

        let values = mailbox_suggestions(&rig.app, &current).await;
        assert!(
            values
                .as_array()
                .is_some_and(|names| names.contains(&json!("INBOX"))),
            "{values}"
        );
        assert_eq!(rig.fake.login_count(), 1);
    }

    #[tokio::test]
    async fn a_completion_waits_for_the_accounts_four_calls() {
        let hold = Arc::new(Hold {
            gate: Semaphore::new(0),
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        });
        let rig = rig(
            FakeScript::default(),
            Some(Arc::clone(&hold)),
            Duration::from_mins(5),
        )
        .await;
        let read_only = token(&rig.store, "ada@icloud.com", "pw-1", Scope::Read).await;
        let read_write = token(&rig.store, "ada@icloud.com", "pw-1", Scope::ReadWrite).await;
        let mut calls = Vec::new();
        for _ in 0..4 {
            let (app, bearer) = (rig.app.clone(), read_write.clone());
            calls.push(tokio::spawn(
                async move { list_mailboxes(&app, &bearer).await },
            ));
        }
        for _ in 0..200 {
            if hold.in_flight.load(Ordering::SeqCst) >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The read-only server has its own limit, so only the account's can hold this back.
        let app = rig.app.clone();
        let completion = tokio::spawn(async move { mailbox_suggestions(&app, &read_only).await });
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            hold.in_flight.load(Ordering::SeqCst),
            4,
            "the completion waits"
        );
        hold.gate.add_permits(5);
        for call in calls {
            call.await.expect("call task");
        }
        completion.await.expect("completion task");
        assert_eq!(hold.peak.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn a_refused_completion_login_counts_toward_revocation() {
        let (rig, stale, _current) = stale_rig().await;

        assert_eq!(mailbox_suggestions(&rig.app, &stale).await, json!([]));
        rig.advance(10);
        let _second = list_mailboxes(&rig.app, &stale).await;
        rig.advance(10);
        let _third = list_mailboxes(&rig.app, &stale).await;
        assert!(
            !still_open(&rig, &stale).await,
            "the completion was the first of the three failures"
        );
    }

    #[tokio::test]
    async fn new_connection_uses_call_credential() {
        let script = FakeScript {
            accepts_password: Some("pw-current".to_owned()),
            ..FakeScript::default()
        };
        let rig = rig(script, None, Duration::from_mins(5)).await;
        let stale = token(&rig.store, "ada@icloud.com", "pw-stale", Scope::ReadWrite).await;
        let current = token(&rig.store, "ada@icloud.com", "pw-current", Scope::ReadWrite).await;

        let refused = list_mailboxes(&rig.app, &stale).await;
        assert!(
            !succeeded(&refused),
            "a new connection logs in with the call's own password, which this server refuses: {refused}"
        );
        assert_eq!(rig.fake.login_count(), 1, "one LOGIN so far");

        let accepted = list_mailboxes(&rig.app, &current).await;
        assert!(
            succeeded(&accepted),
            "a new connection logs in with the password this call carries: {accepted}"
        );
        assert_eq!(
            rig.fake.login_count(),
            2,
            "the second call opened a connection"
        );

        let pooled = list_mailboxes(&rig.app, &stale).await;
        assert!(
            succeeded(&pooled),
            "a pooled session needs no password, so even the stale grant is served: {pooled}"
        );
        assert_eq!(
            rig.fake.login_count(),
            2,
            "no LOGIN when a pooled session serves the call"
        );
    }

    #[tokio::test]
    async fn per_account_semaphore_caps_4_hosted() {
        let hold = Arc::new(Hold {
            gate: Semaphore::new(0),
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        });
        let rig = rig(
            FakeScript::default(),
            Some(Arc::clone(&hold)),
            Duration::from_mins(5),
        )
        .await;
        // Two servers (read-only and read-write) serve one account: they share one limit.
        let read_only = token(&rig.store, "ada@icloud.com", "pw-1", Scope::Read).await;
        let read_write = token(&rig.store, "ada@icloud.com", "pw-1", Scope::ReadWrite).await;

        let mut calls = Vec::new();
        for index in 0..8 {
            let app = rig.app.clone();
            let bearer = if index % 2 == 0 {
                &read_only
            } else {
                &read_write
            }
            .clone();
            calls.push(tokio::spawn(
                async move { list_mailboxes(&app, &bearer).await },
            ));
        }
        for _ in 0..200 {
            if hold.in_flight.load(Ordering::SeqCst) >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            hold.in_flight.load(Ordering::SeqCst),
            4,
            "four calls run, the rest wait"
        );
        hold.gate.add_permits(8);
        for call in calls {
            let message = call.await.expect("call task");
            assert!(
                succeeded(&message),
                "every waiting call is served: {message}"
            );
        }
        assert_eq!(
            hold.peak.load(Ordering::SeqCst),
            4,
            "never more than four at once for one account"
        );
    }

    #[tokio::test]
    async fn cache_evicts_idle_accounts() {
        let rig = rig(FakeScript::default(), None, Duration::from_millis(200)).await;
        let ada = token(&rig.store, "ada@icloud.com", "pw-1", Scope::Read).await;
        let bea = token(&rig.store, "bea@icloud.com", "pw-2", Scope::Read).await;

        assert!(succeeded(&list_mailboxes(&rig.app, &ada).await));
        assert_eq!(
            rig.live.load(Ordering::SeqCst),
            1,
            "ada has a pooled session"
        );
        assert_eq!(rig.cache.len(), 1);

        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(succeeded(&list_mailboxes(&rig.app, &bea).await));

        assert_eq!(
            rig.cache.len(),
            1,
            "ada sat idle past the limit and was dropped; only bea is cached"
        );
        assert_eq!(
            rig.live.load(Ordering::SeqCst),
            1,
            "ada's session was closed; only bea's is open"
        );
    }

    #[tokio::test]
    async fn revoked_grant_drops_pooled_sessions() {
        let rig = rig(FakeScript::default(), None, Duration::from_mins(5)).await;
        let ada = token(&rig.store, "ada@icloud.com", "pw-1", Scope::Read).await;
        assert!(succeeded(&list_mailboxes(&rig.app, &ada).await));
        assert_eq!(rig.live.load(Ordering::SeqCst), 1, "a session is pooled");

        rig.cache
            .drop_account(&AppleId::try_from("ada@icloud.com").expect("apple id"));

        assert_eq!(
            rig.live.load(Ordering::SeqCst),
            0,
            "the pooled session closed"
        );
        assert!(rig.cache.is_empty(), "the account is forgotten");
        assert!(succeeded(&list_mailboxes(&rig.app, &ada).await));
        assert_eq!(
            rig.fake.connection_count(),
            2,
            "the next call opens a fresh connection"
        );
    }

    #[tokio::test]
    async fn spellings_of_one_address_are_one_account() {
        // `AppleId` is lowercase, so both spellings are one account: one cache entry and one
        // pool, as the store and Apple see it.
        let rig = rig(FakeScript::default(), None, Duration::from_mins(5)).await;
        let upper = token(&rig.store, "Ada@icloud.com", "pw-1", Scope::Read).await;
        let lower = token(&rig.store, "ada@icloud.com", "pw-2", Scope::Read).await;

        let one = list_mailboxes(&rig.app, &upper).await;
        let two = list_mailboxes(&rig.app, &lower).await;

        assert!(succeeded(&one), "Ada@icloud.com: {one}");
        assert!(succeeded(&two), "ada@icloud.com: {two}");
        assert_eq!(rig.cache.len(), 1, "one cache entry for the one account");
        assert_eq!(
            rig.fake.connection_count(),
            1,
            "both spellings share one pool and its connection"
        );
    }

    #[tokio::test]
    async fn sweeper_removes_expired_download_links_with_no_further_calls() {
        let rig = rig(FakeScript::default(), None, Duration::from_millis(40)).await;
        let bearer = token(
            &rig.store,
            "ada@icloud.com",
            "abcd-efgh-ijkl-mnop",
            Scope::ReadWrite,
        )
        .await;
        let call = rig
            .store
            .open_for_call(&bearer, SystemTime::now())
            .await
            .expect("opens");
        let credentials = ibridge_auth::Credentials::new(call.apple_id, call.secret);
        let long_ago = SystemTime::now() - Duration::from_hours(1);
        rig.store
            .mint_download_link(call.grant_id, &credentials, "INBOX:1", "2", long_ago)
            .await
            .expect("an expired link");
        let links = || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM download_links")
                .fetch_one(rig.store.pool())
                .await
                .expect("count")
        };
        assert_eq!(
            links().await,
            1,
            "the expired link is there before the sweep"
        );

        let sweeper = rig.cache.spawn_sweeper();
        tokio::time::timeout(Duration::from_secs(10), async {
            while links().await != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the sweeper removes the expired link");
        sweeper.abort();
    }

    #[tokio::test]
    async fn sweeper_closes_idle_sessions_with_no_further_calls() {
        let rig = rig(FakeScript::default(), None, Duration::from_millis(100)).await;
        let _sweeper = rig.cache.spawn_sweeper();
        let ada = token(&rig.store, "ada@icloud.com", "pw-1", Scope::Read).await;
        assert!(succeeded(&list_mailboxes(&rig.app, &ada).await));
        assert_eq!(rig.live.load(Ordering::SeqCst), 1, "a session is pooled");

        // Nobody calls again: only the timer can close it.
        for _ in 0..100 {
            if rig.live.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert_eq!(
            rig.live.load(Ordering::SeqCst),
            0,
            "the idle session closed without another call"
        );
        assert!(rig.cache.is_empty(), "the idle account was dropped");
    }

    /// A server that accepts only `pw-current`, and an account with a stale and a current grant.
    async fn stale_rig() -> (Rig, String, String) {
        let script = FakeScript {
            accepts_password: Some("pw-current".to_owned()),
            ..FakeScript::default()
        };
        let rig = rig(script, None, Duration::from_mins(5)).await;
        let stale = token(&rig.store, "ada@icloud.com", "pw-stale", Scope::ReadWrite).await;
        let current = token(&rig.store, "ada@icloud.com", "pw-current", Scope::ReadWrite).await;
        (rig, stale, current)
    }

    async fn still_open(rig: &Rig, bearer: &str) -> bool {
        rig.store
            .open_for_call(bearer, SystemTime::now())
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn auth_failure_counts_toward_revocation() {
        let (rig, stale, _current) = stale_rig().await;

        let first = list_mailboxes(&rig.app, &stale).await;
        assert!(
            !succeeded(&first),
            "a rejected password is a tool error: {first}"
        );
        rig.advance(10);
        let second = list_mailboxes(&rig.app, &stale).await;
        assert!(
            !succeeded(&second),
            "still a tool error, not a 401: {second}"
        );
        assert!(
            still_open(&rig, &stale).await,
            "two failures do not revoke the grant"
        );

        rig.advance(10);
        let third = list_mailboxes(&rig.app, &stale).await;
        assert!(
            !succeeded(&third),
            "the third failure is still reported: {third}"
        );
        assert!(
            !still_open(&rig, &stale).await,
            "three failures over 20 minutes revoke the grant"
        );
        assert!(
            rig.cache.is_empty(),
            "revoking a grant drops the account's providers and pooled sessions"
        );
    }

    #[tokio::test]
    async fn revoked_grant_next_call_401_invalid_token() {
        let (rig, stale, current) = stale_rig().await;
        for _ in 0..3 {
            let _ = list_mailboxes(&rig.app, &stale).await;
            rig.advance(10);
        }

        let response = raw_list_mailboxes(&rig.app, &stale).await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "a revoked grant's token is refused"
        );
        let challenge = response.headers()[header::WWW_AUTHENTICATE]
            .to_str()
            .expect("ascii");
        assert!(
            challenge.contains(r#"error="invalid_token""#),
            "the client is told to sign in again, got {challenge}"
        );

        let other = list_mailboxes(&rig.app, &current).await;
        assert!(
            succeeded(&other),
            "revocation is per grant: another grant of the account still works: {other}"
        );
    }

    /// Collects what a JSON log subscriber writes.
    #[derive(Clone, Default)]
    struct LogSink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl io::Write for LogSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl tracing_subscriber::fmt::MakeWriter<'_> for LogSink {
        type Writer = Self;

        fn make_writer(&self) -> Self::Writer {
            self.clone()
        }
    }

    /// The account each failed tool call from `bearer` logs, as the log line has it.
    async fn failure_log_of(rig: &Rig, bearer: &str) -> String {
        let sink = LogSink::default();
        let subscriber = crate::logging::json_subscriber(sink.clone(), tracing::Level::INFO);
        let _guard = tracing::subscriber::set_default(subscriber);
        let message = list_mailboxes(&rig.app, bearer).await;
        assert!(!succeeded(&message), "the call fails: {message}");
        let bytes = sink
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let text = String::from_utf8(bytes).expect("utf8 logs");
        let failed: Vec<Value> = text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["fields"]["message"] == json!("tool call failed"))
            .collect();
        assert_eq!(failed.len(), 1, "one failure event, got:\n{text}");
        assert!(
            !text.contains("ada@icloud.com") && !text.contains("grace@icloud.com"),
            "an address reached the log:\n{text}"
        );
        failed[0]["fields"]["account"]
            .as_str()
            .unwrap_or_else(|| panic!("the event names the account, got:\n{text}"))
            .to_owned()
    }

    #[tokio::test]
    async fn a_failed_call_logs_the_account_by_its_database_id() {
        let script = FakeScript {
            accepts_password: Some("pw-current".to_owned()),
            ..FakeScript::default()
        };
        let rig = rig(script, None, Duration::from_mins(5)).await;
        let ada = token(&rig.store, "ada@icloud.com", "pw-stale", Scope::ReadWrite).await;
        let grace = token(&rig.store, "grace@icloud.com", "pw-stale", Scope::ReadWrite).await;

        // The first two rows of an empty database: nothing an address list can be matched to.
        assert_eq!(failure_log_of(&rig, &ada).await, "1");
        assert_eq!(failure_log_of(&rig, &grace).await, "2");
    }

    #[tokio::test]
    async fn tool_error_links_account_page() {
        let (rig, stale, _current) = stale_rig().await;

        let message = list_mailboxes(&rig.app, &stale).await;

        assert_eq!(
            message["result"]["isError"],
            json!(true),
            "a tool error: {message}"
        );
        let text = message["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("a text error, got {message}"));
        assert!(
            text.contains(ACCOUNT_URL),
            "the error links the account page, got {text:?}"
        );
        assert!(
            !text.contains("ibridge login"),
            "a hosted user has no `ibridge login`, got {text:?}"
        );
    }

    #[tokio::test]
    async fn accepted_login_resets_the_failure_streak() {
        let reject = FakeScript {
            reject_login: true,
            ..FakeScript::default()
        };
        let rig = rig_with(
            vec![
                reject.clone(),
                reject,
                FakeScript::default(),
                FakeScript {
                    reject_login: true,
                    ..FakeScript::default()
                },
            ],
            None,
            Duration::from_mins(5),
        )
        .await;
        let ada = token(&rig.store, "ada@icloud.com", "pw-1", Scope::ReadWrite).await;
        let ada_id = AppleId::try_from("ada@icloud.com").expect("apple id");

        assert!(
            !succeeded(&list_mailboxes(&rig.app, &ada).await),
            "failure 1"
        );
        rig.advance(10);
        assert!(
            !succeeded(&list_mailboxes(&rig.app, &ada).await),
            "failure 2"
        );
        rig.advance(1);
        assert!(
            succeeded(&list_mailboxes(&rig.app, &ada).await),
            "the third connection is accepted"
        );
        rig.cache.drop_account(&ada_id);
        rig.advance(9);
        assert!(
            !succeeded(&list_mailboxes(&rig.app, &ada).await),
            "a failure 20 minutes after the first"
        );

        assert!(
            still_open(&rig, &ada).await,
            "an accepted login started the count over, so this is only the first failure"
        );
    }
}
