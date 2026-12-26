// SPDX-License-Identifier: Apache-2.0

//! IMAP session pool. At most two connections per account.

use std::fmt;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_imap::error::Error as ImapError;
use async_imap::types::Capability;
use ibridge_auth::Credentials;
use ibridge_core::CoreError;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use zeroize::Zeroizing;

const SESSION_LIMIT: usize = 2;
const IDLE_LIMIT: Duration = Duration::from_mins(5);
/// How long an idle session has to answer the `NOOP` probe. iCloud answers in about 0.15 s;
/// a connection that died without a word never does.
const PROBE_LIMIT: Duration = Duration::from_secs(2);

/// Opens one IMAP byte stream. The pool speaks the protocol.
pub trait Connect: Send + Sync {
    /// Connected stream. The connector owns TLS when the host is real.
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug;

    /// Opens a stream.
    ///
    /// # Errors
    ///
    /// Returns an error when the stream cannot be opened.
    fn connect(&self) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

struct IdleSession<S>
where
    S: AsyncRead + AsyncWrite + Unpin + fmt::Debug,
{
    session: async_imap::Session<S>,
    capabilities: Vec<String>,
    idle_at: tokio::time::Instant,
}

/// Checked-out session. Dropping it frees a pool slot without reuse.
#[must_use = "release the lease to put the session back"]
pub struct Lease<'a, C: Connect> {
    pool: &'a ImapPool<C>,
    session: Option<IdleSession<C::Stream>>,
    permit: Option<OwnedSemaphorePermit>,
    /// A reply ended the stream early, so the session must not go back to the pool.
    broken: bool,
}

impl<C: Connect> fmt::Debug for Lease<'_, C> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Lease")
            .field("session", &self.session.is_some())
            .field("permit", &self.permit.is_some())
            .field("broken", &self.broken)
            .finish_non_exhaustive()
    }
}

impl<C: Connect> Lease<'_, C> {
    /// Returns the session to the idle set.
    pub fn release(mut self) {
        let Some(mut session) = self.session.take() else {
            return;
        };
        session.idle_at = tokio::time::Instant::now();
        self.pool.push_idle(session);
    }

    /// Ends a call and hands `outcome` through. The session goes back to the pool only
    /// when its stream is still good. A reply the parser rejected or a network failure
    /// leaves the stream ended (async-imap stops reading for good), so the lease is
    /// dropped and the next call logs in again. A tagged `NO` or `BAD` (`Refused`,
    /// `RateLimited`) leaves the stream fine.
    pub(super) fn settle<T>(self, outcome: Result<T, CoreError>) -> Result<T, CoreError> {
        if !self.broken && !matches!(outcome, Err(CoreError::Network)) {
            self.release();
        }
        outcome
    }

    /// Runs `command` like [`run_checked`] and remembers a reply the parser rejected.
    pub(super) async fn run(
        &mut self,
        command: &str,
        on_item: impl FnMut(&async_imap::imap_proto::Response<'_>),
    ) -> Result<Checked, CoreError> {
        let Some(session) = self.session.as_mut().map(|idle| &mut idle.session) else {
            return Err(CoreError::Network);
        };
        let checked = run_checked(session, command, on_item).await?;
        self.broken |= checked.unparsed;
        Ok(checked)
    }

    pub(super) fn session_mut(&mut self) -> Option<&mut async_imap::Session<C::Stream>> {
        self.session.as_mut().map(|idle| &mut idle.session)
    }
}

/// Where a new connection gets its password.
enum Login {
    /// The pool owns the credentials.
    Owned(Credentials),
    /// The pool owns none. The call that needs a connection supplies them.
    PerCall(ibridge_core::AppleId),
}

impl Login {
    fn apple_id(&self) -> &ibridge_core::AppleId {
        match self {
            Self::Owned(credentials) => &credentials.apple_id,
            Self::PerCall(apple_id) => apple_id,
        }
    }

    /// The Apple ID and password for one `LOGIN`. The password is wiped when the pair drops.
    fn for_login(&self) -> Result<(ibridge_core::AppleId, Zeroizing<String>), CoreError> {
        let read = |credentials: &Credentials| {
            (
                credentials.apple_id.clone(),
                credentials.with_secret(|secret| Zeroizing::new(secret.to_owned())),
            )
        };
        match self {
            Self::Owned(credentials) => Ok(read(credentials)),
            Self::PerCall(apple_id) => match ibridge_auth::call_credentials(read) {
                Some((id, password)) if id == *apple_id => Ok((id, password)),
                // A call without credentials, or with another account's, is a bug in the caller.
                _ => Err(CoreError::Protocol(
                    "no credentials for this call".to_owned(),
                )),
            },
        }
    }
}

/// Two IMAP sessions for one account, reused after `NOOP` while they are fresh.
pub struct ImapPool<C: Connect> {
    login: Login,
    connector: C,
    slots: Arc<Semaphore>,
    idle: Mutex<Vec<IdleSession<C::Stream>>>,
}

impl<C: Connect> fmt::Debug for ImapPool<C> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImapPool")
            .field("apple_id", self.login.apple_id())
            .finish_non_exhaustive()
    }
}

impl<C: Connect> ImapPool<C> {
    /// Builds a pool. The password stays inside `credentials` until `LOGIN`.
    #[must_use]
    pub fn new(credentials: Credentials, connector: C) -> Self {
        Self {
            login: Login::Owned(credentials),
            connector,
            slots: Arc::new(Semaphore::new(SESSION_LIMIT)),
            idle: Mutex::new(Vec::new()),
        }
    }

    /// Builds a pool for a server that must not keep the password between calls.
    ///
    /// A new connection logs in with the credentials of the call that needs it
    /// (see `ibridge_auth::with_call_credentials`). Sessions that are already open
    /// serve any later call, whatever credentials it carries.
    #[must_use]
    pub fn per_call(apple_id: ibridge_core::AppleId, connector: C) -> Self {
        Self {
            login: Login::PerCall(apple_id),
            connector,
            slots: Arc::new(Semaphore::new(SESSION_LIMIT)),
            idle: Mutex::new(Vec::new()),
        }
    }

    /// Logs in, then reads capabilities with a separate `CAPABILITY` command.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Auth`] when `LOGIN` is rejected. That rejection is not retried.
    pub async fn capabilities(&self) -> Result<Vec<String>, CoreError> {
        let lease = self.checkout().await?;
        let Some(capabilities) = lease
            .session
            .as_ref()
            .map(|session| session.capabilities.clone())
        else {
            lease.release();
            return Err(CoreError::Network);
        };
        lease.release();
        Ok(capabilities)
    }

    /// Takes a session, opening one when fewer than two are live.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Auth`] when `LOGIN` is rejected. That rejection is not retried.
    pub async fn checkout(&self) -> Result<Lease<'_, C>, CoreError> {
        let permit = Arc::clone(&self.slots)
            .acquire_owned()
            .await
            .map_err(|_| CoreError::Network)?;
        let session = match self.reuse().await {
            Some(session) => session,
            None => self.login().await?,
        };
        Ok(Lease {
            pool: self,
            session: Some(session),
            permit: Some(permit),
            broken: false,
        })
    }

    async fn reuse(&self) -> Option<IdleSession<C::Stream>> {
        loop {
            let mut session = self.pop_idle()?;
            if session.idle_at.elapsed() > IDLE_LIMIT {
                continue;
            }
            // async-imap's `noop()` returns Ok on an ended stream, so read the tagged OK ourselves.
            let probe = run_checked(&mut session.session, "NOOP", |_| {});
            match tokio::time::timeout(PROBE_LIMIT, probe).await {
                Ok(Ok(Checked { unparsed: false })) => return Some(session),
                Ok(_) => {}
                // Silence costs the whole limit, so log in afresh rather than risk paying it
                // again on the next idle session.
                Err(_) => return None,
            }
        }
    }

    async fn login(&self) -> Result<IdleSession<C::Stream>, CoreError> {
        let stream = self
            .connector
            .connect()
            .await
            .map_err(|_| CoreError::Network)?;
        let client = async_imap::Client::new(stream);
        let logged_in = {
            let (apple_id, password) = self.login.for_login()?;
            client.login(apple_id.as_str(), (*password).as_str()).await
        };
        let mut session = match logged_in {
            Ok(session) => {
                ibridge_auth::report_login(ibridge_auth::LoginVerdict::Accepted);
                session
            }
            Err((error, _)) => {
                let mapped = map_login(&error);
                // Throttling and dropped connections say nothing about the password.
                if matches!(mapped, CoreError::Auth) {
                    ibridge_auth::report_login(ibridge_auth::LoginVerdict::Rejected);
                }
                return Err(mapped);
            }
        };
        let capabilities = session
            .capabilities()
            .await
            .map_err(|error| map_command(&error))?;
        Ok(IdleSession {
            capabilities: capabilities.iter().map(capability_name).collect(),
            session,
            idle_at: tokio::time::Instant::now(),
        })
    }

    fn pop_idle(&self) -> Option<IdleSession<C::Stream>> {
        self.idle.lock().expect("idle sessions").pop()
    }

    fn push_idle(&self, session: IdleSession<C::Stream>) {
        self.idle.lock().expect("idle sessions").push(session);
    }
}

fn capability_name(capability: &Capability) -> String {
    match capability {
        Capability::Imap4rev1 => "IMAP4REV1".to_owned(),
        Capability::Auth(mechanism) => format!("AUTH={mechanism}"),
        Capability::Atom(atom) => atom.clone(),
    }
}

fn map_login(error: &ImapError) -> CoreError {
    if throttled(error) {
        CoreError::RateLimited { retry_after: None }
    } else if matches!(error, ImapError::No(_) | ImapError::Bad(_)) {
        CoreError::Auth
    } else {
        map_command(error)
    }
}

pub(super) fn map_command(error: &ImapError) -> CoreError {
    if throttled(error) {
        return CoreError::RateLimited { retry_after: None };
    }
    match error {
        ImapError::Io(_) | ImapError::ConnectionLost => CoreError::Network,
        ImapError::No(_) | ImapError::Bad(_) => CoreError::Refused,
        _ => CoreError::Protocol("imap command failed".to_owned()),
    }
}

/// How a command finished. Untagged replies are handed to the caller as they arrive.
pub(super) struct Checked {
    /// The stream stopped on a line the parser could not read.
    pub(super) unparsed: bool,
}

/// Runs a command and reads through the tagged completion.
///
/// `Session::list` and `Session::uid_fetch` stop before that completion, so a
/// `NO [THROTTLED]` there never becomes an error. `on_item` sees each untagged
/// reply and must copy anything it keeps.
///
/// # Errors
///
/// Returns [`CoreError::RateLimited`] when the tagged status mentions `THROTTLED`,
/// [`CoreError::Network`] when the stream ends, [`CoreError::Refused`] for a tagged `NO`
/// or `BAD`, and [`CoreError::Protocol`] for anything else that failed. Server text is not
/// copied into the error.
pub(super) async fn run_checked<S>(
    session: &mut async_imap::Session<S>,
    command: &str,
    mut on_item: impl FnMut(&async_imap::imap_proto::Response<'_>),
) -> Result<Checked, CoreError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + fmt::Debug + Send,
{
    let id = session
        .run_command(command)
        .await
        .map_err(|error| map_command(&error))?;
    loop {
        match session.read_response().await {
            Ok(Some(response)) => {
                let finished = match response.parsed() {
                    async_imap::imap_proto::Response::Done {
                        tag,
                        status,
                        outcome,
                    } if tag == &id => Some(done_status(status, outcome)),
                    _ => None,
                };
                if let Some(finished) = finished {
                    finished?;
                    return Ok(Checked { unparsed: false });
                }
                on_item(response.parsed());
            }
            Ok(None) => return Err(CoreError::Network),
            Err(error) => {
                if is_parse_failure(&error) {
                    return Ok(Checked { unparsed: true });
                }
                return Err(CoreError::Network);
            }
        }
    }
}

pub(super) fn done_status(
    status: &async_imap::imap_proto::Status,
    outcome: &async_imap::imap_proto::Outcome<'_>,
) -> Result<(), CoreError> {
    if matches!(status, async_imap::imap_proto::Status::Ok) {
        return Ok(());
    }
    let rendered = format!(
        "{:?} {}",
        outcome.code,
        outcome.information.as_deref().unwrap_or("")
    );
    if rendered.to_ascii_uppercase().contains("THROTTLED") {
        return Err(CoreError::RateLimited { retry_after: None });
    }
    Err(CoreError::Refused)
}

/// Whether `read_response` gave up on a line the parser rejects.
///
/// async-imap reports it as `io::Error::other` with the nom error and the unread
/// buffer in its text, so the text is never read: it holds mail. Socket and TLS
/// failures carry an OS code or a specific kind instead.
///
/// The same shape covers async-imap's "incoming data too large", raised when a reply
/// outgrows its buffer. That stream is unusable as well, so dropping the session is right.
fn is_parse_failure(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::Other && error.get_ref().is_some()
}

/// Whether the server itself refused with `THROTTLED`. Only the text of a `NO` or
/// `BAD` counts: any other error can carry mail text from an unparsed reply.
fn throttled(error: &ImapError) -> bool {
    let (ImapError::No(text) | ImapError::Bad(text)) = error else {
        return false;
    };
    text.to_ascii_uppercase().contains("THROTTLED")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ibridge_core::{
        CoreError, FlagChange, MailSearch, MailboxPath, MessageId, Uid, UidValidity,
    };
    use ibridge_testkit::imap_fake::FakeScript;
    use tokio::time::{Instant, timeout};

    use super::super::support::{PASSWORD, pool, replay_pool};

    #[tokio::test]
    async fn pool_requeries_capability_after_login() {
        let (fake, pool) = pool(FakeScript::default());
        let caps = pool.capabilities().await.expect("capabilities");
        assert!(
            caps.iter()
                .any(|cap| cap.eq_ignore_ascii_case("SPECIAL-USE")),
            "post-login capabilities include SPECIAL-USE, got {caps:?}"
        );
        let commands = fake.commands();
        let login_at = commands.iter().position(|command| *command == "LOGIN");
        let capability_at = commands.iter().position(|command| *command == "CAPABILITY");
        assert!(
            matches!((login_at, capability_at), (Some(login), Some(capability)) if login < capability),
            "CAPABILITY is a separate command after LOGIN, commands {commands:?}"
        );
    }

    #[tokio::test]
    async fn fixture_icloud_capability_requery() {
        let greeting = ibridge_testkit::fixtures::read("imap", "capability-greeting.txt");
        let after_login = ibridge_testkit::fixtures::read("imap", "capability-after-login.txt");
        assert!(
            !greeting.contains("UIDPLUS") && after_login.contains("UIDPLUS"),
            "the recording shows iCloud advertising more after LOGIN than in its greeting"
        );
        let caps = replay_pool().capabilities().await.expect("capabilities");
        let has = |name: &str| caps.iter().any(|cap| cap.eq_ignore_ascii_case(name));
        assert!(
            has("UIDPLUS") && has("IDLE") && has("NAMESPACE"),
            "the pool keeps the post-login set, got {caps:?}"
        );
        assert!(
            !has("AUTH=PLAIN"),
            "greeting-only capabilities are replaced, got {caps:?}"
        );
        assert!(
            !has("MOVE") && !has("SPECIAL-USE"),
            "iCloud advertises neither MOVE nor SPECIAL-USE, got {caps:?}"
        );
    }

    #[tokio::test]
    async fn pool_caps_two_connections_per_account() {
        let (fake, pool) = pool(FakeScript::default());
        let first = pool.checkout().await.expect("first session");
        let second = pool.checkout().await.expect("second session");
        assert_eq!(
            fake.connection_count(),
            2,
            "two checkouts open two connections"
        );
        let third = tokio::time::timeout(Duration::from_millis(200), pool.checkout()).await;
        assert!(
            third.is_err(),
            "a third checkout waits instead of opening another connection"
        );
        assert_eq!(fake.connection_count(), 2, "still two connections");
        first.release();
        let _reused = pool.checkout().await.expect("session after a release");
        assert_eq!(
            fake.connection_count(),
            2,
            "releasing a session lets the next checkout reuse it"
        );
        second.release();
    }

    #[tokio::test]
    async fn pool_reuses_after_noop() {
        tokio::time::pause();
        let (fake, pool) = pool(FakeScript::default());
        let lease = pool.checkout().await.expect("session");
        lease.release();
        tokio::time::advance(Duration::from_mins(4)).await;
        let again = pool.checkout().await.expect("reused session");
        assert_eq!(fake.connection_count(), 1, "an idle session is reused");
        assert!(
            fake.commands().contains(&"NOOP"),
            "reuse is checked with NOOP, commands {:?}",
            fake.commands()
        );
        again.release();
        tokio::time::advance(Duration::from_mins(6)).await;
        let _fresh = pool.checkout().await.expect("session after idle expiry");
        assert_eq!(
            fake.connection_count(),
            2,
            "a session idle for more than 5 minutes is replaced"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_on_a_session_that_went_silent_logs_in_again() {
        let (fake, pool) = pool(FakeScript {
            stall_first_connection_on: Some("NOOP"),
            ..FakeScript::default()
        });
        pool.listed().await.expect("first list");
        let started = Instant::now();
        let listed = timeout(Duration::from_secs(30), pool.listed())
            .await
            .expect("the read does not wait on the silent session")
            .expect("list on a fresh session");
        assert!(!listed.is_empty(), "the mailboxes come back");
        assert_eq!(fake.login_count(), 2, "a fresh login replaced it");
        assert!(
            started.elapsed() <= Duration::from_millis(2100),
            "the probe was cut off at 2 s, took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn one_checkout_waits_for_at_most_one_silent_session() {
        let (fake, pool) = pool(FakeScript {
            stall_on: Some("NOOP"),
            ..FakeScript::default()
        });
        let first = pool.checkout().await.expect("first session");
        let second = pool.checkout().await.expect("second session");
        first.release();
        second.release();
        let started = Instant::now();
        let _fresh = timeout(Duration::from_secs(30), pool.checkout())
            .await
            .expect("the checkout does not wait on the silent sessions")
            .expect("a fresh session");
        let probes = fake.commands().iter().filter(|c| **c == "NOOP").count();
        assert_eq!(probes, 1, "the second idle session is not probed");
        assert_eq!(fake.login_count(), 3, "it logged in instead");
        assert!(
            started.elapsed() <= Duration::from_millis(2100),
            "one checkout loses at most 2 s, took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn pool_never_retries_auth_failure() {
        let (fake, pool) = pool(FakeScript {
            reject_login: true,
            ..FakeScript::default()
        });
        let error = pool.capabilities().await.expect_err("login is rejected");
        assert!(
            matches!(error, CoreError::Auth),
            "a rejected LOGIN is auth, got {error:?}"
        );
        let rendered = format!("{error} {error:?} {pool:?}");
        assert!(
            !rendered.contains("server-said-no") && !rendered.contains(PASSWORD),
            "auth errors and the pool debug must not carry the server text or the password, got {rendered}"
        );
        assert_eq!(fake.login_count(), 1, "an auth failure sends LOGIN once");
    }

    fn message_id(uid: u32) -> MessageId {
        MessageId {
            mailbox: MailboxPath::try_from("INBOX").expect("inbox"),
            validity: UidValidity::try_from(1).expect("validity"),
            uid: Uid::try_from(uid).expect("uid"),
        }
    }

    fn inbox_query() -> MailSearch {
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

    /// Whether the second `LOGIN` came before any `NOOP`: the broken session was never probed.
    fn fresh_login_without_probe(commands: &[&str]) -> bool {
        let second_login = commands
            .iter()
            .enumerate()
            .filter(|(_, command)| **command == "LOGIN")
            .nth(1)
            .map(|(at, _)| at);
        second_login.is_some_and(|at| !commands[..at].contains(&"NOOP"))
    }

    fn corrupt_once() -> FakeScript {
        FakeScript {
            corrupt_fetch_once: true,
            ..FakeScript::default()
        }
    }

    #[tokio::test]
    async fn search_after_an_unparsed_reply_logs_in_again() {
        let (fake, pool) = pool(corrupt_once());
        let first = pool.search(&inbox_query()).await.expect("first search");
        assert!(first.warnings >= 1, "the corrupt FETCH is a warning");
        let second = pool
            .search(&inbox_query())
            .await
            .expect("a search after an unparsed reply works");
        assert!(!second.messages.is_empty(), "the second search finds mail");
        assert_eq!(fake.login_count(), 2, "the broken session is replaced");
        assert!(
            fresh_login_without_probe(&fake.commands()),
            "the broken session is dropped, not probed, commands {:?}",
            fake.commands()
        );
    }

    #[tokio::test]
    async fn get_message_after_an_unparsed_reply_logs_in_again() {
        let (fake, pool) = pool(corrupt_once());
        let first = pool.get_message(&message_id(4), 0).await;
        assert!(
            matches!(first, Err(CoreError::Protocol(_))),
            "the corrupt FETCH fails the read, got {first:?}"
        );
        pool.get_message(&message_id(4), 0)
            .await
            .expect("a read after an unparsed reply works");
        assert_eq!(fake.login_count(), 2, "the broken session is replaced");
        assert!(
            fresh_login_without_probe(&fake.commands()),
            "the broken session is dropped, not probed, commands {:?}",
            fake.commands()
        );
    }

    #[tokio::test]
    async fn list_mailboxes_after_an_unparsed_reply_logs_in_again() {
        let (fake, pool) = pool(corrupt_once());
        pool.search(&inbox_query()).await.expect("first search");
        let listed = pool
            .list_mailboxes()
            .await
            .expect("listing after an unparsed reply works");
        assert!(!listed.is_empty(), "the list has mailboxes");
        assert_eq!(fake.login_count(), 2, "the broken session is replaced");
        assert!(
            fresh_login_without_probe(&fake.commands()),
            "the broken session is dropped, not probed, commands {:?}",
            fake.commands()
        );
    }

    #[tokio::test]
    async fn list_mailboxes_with_an_unparsed_list_reply_logs_in_again() {
        let (fake, pool) = pool(FakeScript {
            corrupt_list_once: true,
            ..FakeScript::default()
        });
        let first = pool.list_mailboxes().await;
        assert!(
            matches!(first, Err(CoreError::Protocol(_))),
            "the corrupt LIST fails the listing, got {first:?}"
        );
        let listed = pool
            .list_mailboxes()
            .await
            .expect("listing after an unparsed LIST works");
        assert!(!listed.is_empty(), "the list has mailboxes");
        assert_eq!(fake.login_count(), 2, "the broken session is replaced");
        assert!(
            fresh_login_without_probe(&fake.commands()),
            "the broken session is dropped, not probed, commands {:?}",
            fake.commands()
        );
    }

    #[tokio::test]
    async fn a_write_after_an_unparsed_reply_logs_in_again() {
        let (fake, pool) = pool(corrupt_once());
        pool.search(&inbox_query()).await.expect("first search");
        pool.store_flags(
            &message_id(4),
            &FlagChange {
                seen: Some(true),
                flagged: None,
            },
        )
        .await
        .expect("a write after an unparsed reply works");
        assert_eq!(fake.login_count(), 2, "the broken session is replaced");
        assert!(
            fresh_login_without_probe(&fake.commands()),
            "the broken session is dropped, not probed, commands {:?}",
            fake.commands()
        );
    }

    fn corrupt_status(text: &str) -> FakeScript {
        FakeScript {
            corrupt_status_once: Some(text.to_owned()),
            ..FakeScript::default()
        }
    }

    #[tokio::test]
    async fn a_network_failure_in_the_status_loop_drops_the_session() {
        let (fake, pool) = pool(corrupt_status("broken"));
        let listed = pool.list_mailboxes().await;
        assert!(
            matches!(listed, Err(CoreError::Network)),
            "a dead stream is not a mailbox with no mail, got {listed:?}"
        );
        pool.list_mailboxes().await.expect("the next listing works");
        assert_eq!(fake.login_count(), 2, "the dead session is replaced");
        assert!(
            fresh_login_without_probe(&fake.commands()),
            "the dead session is dropped, not probed, commands {:?}",
            fake.commands()
        );
    }

    #[tokio::test]
    async fn a_parse_error_that_holds_the_word_throttled_is_not_rate_limited() {
        let (_fake, pool) = pool(corrupt_status("THROTTLED"));
        let listed = pool.list_mailboxes().await;
        assert!(
            matches!(listed, Err(CoreError::Network)),
            "mail text must not pass for a server refusal, got {listed:?}"
        );
    }

    #[tokio::test]
    async fn a_write_whose_own_reply_is_unparsed_ends_the_session() {
        let (fake, pool) = pool(FakeScript {
            corrupt_write_once: true,
            ..FakeScript::default()
        });
        let change = FlagChange {
            seen: Some(true),
            flagged: None,
        };
        pool.store_flags(&message_id(4), &change)
            .await
            .expect("an unparsed reply is not an error by itself");
        pool.store_flags(&message_id(4), &change)
            .await
            .expect("the next write works");
        assert_eq!(fake.login_count(), 2, "the broken session is replaced");
        assert!(
            fresh_login_without_probe(&fake.commands()),
            "the broken session is dropped, not probed, commands {:?}",
            fake.commands()
        );
    }

    #[tokio::test]
    async fn a_session_whose_stream_ended_is_not_reused() {
        let (fake, pool) = pool(corrupt_once());
        let mut lease = pool.checkout().await.expect("session");
        let session = lease.session_mut().expect("session");
        session.select("INBOX").await.expect("select");
        let reply = lease
            .run("UID FETCH 1:* (UID)", |_| {})
            .await
            .expect("an unparsed reply is not an error");
        assert!(reply.unparsed, "the corrupt FETCH ends the stream");
        // The caller forgot to discard. The pool's own check has to catch it.
        lease.release();
        let mut again = pool.checkout().await.expect("next session");
        assert_eq!(
            fake.login_count(),
            2,
            "the ended stream fails the reuse check and a fresh session logs in"
        );
        let session = again.session_mut().expect("session");
        session
            .select("INBOX")
            .await
            .expect("the fresh session works");
    }

    #[tokio::test]
    async fn a_clean_refusal_keeps_the_session() {
        let (fake, pool) = pool(FakeScript {
            throttle_fetch: true,
            ..FakeScript::default()
        });
        let throttled = pool.search(&inbox_query()).await;
        assert!(
            matches!(throttled, Err(CoreError::RateLimited { .. })),
            "the throttled FETCH is rate limited, got {throttled:?}"
        );
        pool.list_mailboxes().await.expect("listing still works");
        assert_eq!(
            fake.login_count(),
            1,
            "a tagged NO leaves the session usable"
        );
    }

    #[tokio::test]
    async fn settle_discards_the_session_only_after_a_network_failure() {
        let outcomes: [(Result<(), CoreError>, usize); 4] = [
            (Ok(()), 1),
            (Err(CoreError::Protocol("x".to_owned())), 1),
            (Err(CoreError::RateLimited { retry_after: None }), 1),
            (Err(CoreError::Network), 2),
        ];
        for (outcome, logins) in outcomes {
            let (fake, pool) = pool(FakeScript::default());
            let lease = pool.checkout().await.expect("session");
            let label = format!("{outcome:?}");
            let _ = lease.settle(outcome);
            pool.checkout().await.expect("next session").release();
            assert_eq!(fake.login_count(), logins, "after {label}");
        }
    }

    #[tokio::test]
    async fn throttled_maps_to_rate_limited() {
        let (_fake, listed) = pool(FakeScript {
            throttle_list: true,
            ..FakeScript::default()
        });
        let list_error = listed
            .list_mailboxes()
            .await
            .expect_err("LIST is throttled");
        assert!(
            matches!(list_error, CoreError::RateLimited { retry_after: None }),
            "a throttled LIST is rate limited, got {list_error:?}"
        );

        let (_fake, searched) = pool(FakeScript {
            throttle_search: true,
            ..FakeScript::default()
        });
        let search_error = searched
            .search(&inbox_query())
            .await
            .expect_err("SEARCH is throttled");
        assert!(
            matches!(search_error, CoreError::RateLimited { retry_after: None }),
            "a throttled UID SEARCH is rate limited, got {search_error:?}"
        );

        let (_fake, fetched) = pool(FakeScript {
            throttle_fetch: true,
            ..FakeScript::default()
        });
        let fetch_error = fetched
            .search(&inbox_query())
            .await
            .expect_err("FETCH during search is throttled");
        assert!(
            matches!(fetch_error, CoreError::RateLimited { retry_after: None }),
            "a throttled UID FETCH is rate limited, got {fetch_error:?}"
        );
        let message_error = fetched
            .get_message(&message_id(4), 0)
            .await
            .expect_err("FETCH of one message is throttled");
        assert!(
            matches!(message_error, CoreError::RateLimited { retry_after: None }),
            "get_message maps a throttled FETCH to rate limited, got {message_error:?}"
        );
    }
}
