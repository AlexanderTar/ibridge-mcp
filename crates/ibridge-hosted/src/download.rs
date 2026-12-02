// SPDX-License-Identifier: Apache-2.0

//! `GET /download/{secret}`: a one-time link that sends one attachment from iCloud.
//!
//! The link carries its own secret (see `store::download`), because a plain request has no
//! bearer token to open the password with. Opening the link deletes it, so a second request,
//! an expired link, a wrong secret and a revoked grant all get the same empty 404.
//!
//! The route sits under the same body limit and response-header timeout as every other route
//! (`limits::around`). It fetches the whole part from iCloud, then answers with it, so the
//! timeout bounds the fetch: a part iCloud cannot deliver in 60 seconds gets a 504 and the
//! link is spent. At most [`MAX_IN_FLIGHT`] downloads run at once, because each holds the
//! message and the decoded part in memory, and a client address gets [`PER_MINUTE`] tries a
//! minute. A refused request (429 or 503) is checked before the link is opened, so it spends
//! nothing.

use std::fmt::Write as _;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use ibridge_auth::{Credentials, LoginLog, call_credentials, with_call_credentials};
use ibridge_core::{CoreError, MessageId, decode, encode};
use ibridge_server::{DownloadLink, DownloadOffers, MailApi as _, OfferFuture};
use secrecy::ExposeSecret as _;
use tokio::sync::Semaphore;

use crate::limits::Limiter;
use crate::oauth::{OAuthConfig, peer_budget, tracing_layer};
use crate::provider::{AccountCache, Backend};
use crate::store::{GrantId, Store};

/// Downloads that may run at once.
const MAX_IN_FLIGHT: usize = 4;
/// Requests a client address may make in a minute, found or not.
const PER_MINUTE: usize = 30;
/// Characters of a file name that are kept.
const NAME_CHARS: usize = 150;

tokio::task_local! {
    /// The grant whose tool call is running, so a link minted in it belongs to that grant.
    static GRANT: GrantId;
}

/// Runs `work` as a call of `grant`.
pub(crate) async fn with_grant<F: Future>(grant: GrantId, work: F) -> F::Output {
    GRANT.scope(grant, work).await
}

/// Makes the links `mail_get_attachment` offers, for the grant and password of the running call.
pub(crate) struct LinkOffers {
    store: Store,
    clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
    base: String,
}

impl LinkOffers {
    pub(crate) fn new(
        store: Store,
        clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
        base: String,
    ) -> Self {
        Self { store, clock, base }
    }
}

impl DownloadOffers for LinkOffers {
    fn offer<'a>(&'a self, id: &'a MessageId, part: &'a str) -> OfferFuture<'a> {
        Box::pin(async move {
            let grant = GRANT.try_with(|grant| *grant).ok()?;
            let credentials = call_credentials(Credentials::duplicate)?;
            let minted = self
                .store
                .mint_download_link(grant, &credentials, &encode(id), part, (self.clock)())
                .await
                .ok()?;
            Some(DownloadLink {
                url: format!("{}{}", self.base, minted.secret.expose_secret()),
                expires_in: minted.expires_in,
            })
        })
    }
}

/// What the route needs.
struct Downloads<B: Backend> {
    cache: Arc<AccountCache<B>>,
    store: Store,
    peers: Limiter,
    in_flight: Semaphore,
    behind_proxy: bool,
}

/// The download route, over `cache`'s accounts.
pub(crate) fn routes<B: Backend>(
    cache: Arc<AccountCache<B>>,
    store: Store,
    config: &OAuthConfig,
) -> Router {
    let state = Arc::new(Downloads {
        cache,
        store,
        peers: Limiter::new(PER_MINUTE, Duration::from_mins(1)),
        in_flight: Semaphore::new(MAX_IN_FLIGHT),
        behind_proxy: config.is_behind_proxy(),
    });
    // Only GET opens a link. `get` would also answer HEAD, which a link scanner sends, so
    // HEAD is named and refused before the link is looked at.
    Router::new()
        .route("/download/{secret}", get(download::<B>).head(not_allowed))
        .with_state(state)
        .layer(tracing_layer())
}

async fn not_allowed() -> Response {
    refusal(StatusCode::METHOD_NOT_ALLOWED)
}

/// An answer that says nothing but the status.
fn refusal(status: StatusCode) -> Response {
    let mut response = status.into_response();
    private(response.headers_mut());
    response
}

/// The headers every answer carries: nothing is cached, and no referrer leaks the link.
fn private(headers: &mut axum::http::HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
}

async fn download<B: Backend>(
    State(state): State<Arc<Downloads<B>>>,
    Path(secret): Path<String>,
    request: Request,
) -> Response {
    let direct = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    let peer = peer_budget(state.behind_proxy.then(|| request.headers()), direct);
    if !state.peers.allow(&peer, Instant::now()) {
        return refusal(StatusCode::TOO_MANY_REQUESTS);
    }
    let Ok(_permit) = state.in_flight.try_acquire() else {
        return refusal(StatusCode::SERVICE_UNAVAILABLE);
    };
    // Every refusal from here on is the same empty 404.
    let Ok(target) = state
        .store
        .open_download_link(&secret, state.cache.now())
        .await
    else {
        return refusal(StatusCode::NOT_FOUND);
    };
    let Ok(id) = decode(&target.message_id) else {
        return refusal(StatusCode::NOT_FOUND);
    };
    let mail = state.cache.mail(&target.apple_id);
    let credentials = Arc::new(Credentials::new(target.apple_id, target.password));
    let fetched = with_call_credentials(
        credentials,
        Arc::new(LoginLog::new()),
        mail.get_attachment_bytes(&id, &target.part),
    )
    .await;
    match fetched {
        Ok(attachment) => match attachment.bytes {
            Some(bytes) => file(&attachment.info.content_type, &attachment.info.name, bytes),
            None => refusal(StatusCode::NOT_FOUND),
        },
        Err(CoreError::NotFound) => refusal(StatusCode::NOT_FOUND),
        Err(_) => refusal(StatusCode::BAD_GATEWAY),
    }
}

/// The attachment as a download.
fn file(content_type: &str, name: &str, bytes: Vec<u8>) -> Response {
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    private(headers);
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&media_type(content_type))
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    if let Ok(value) = HeaderValue::from_str(&disposition(name)) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // If a browser opens the file in spite of `attachment`, it can run nothing.
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    response
}

/// `type/subtype` of what the sender declared, or `application/octet-stream`. Parameters
/// (a charset) are dropped: the file is saved, not shown.
fn media_type(declared: &str) -> String {
    let essence = declared.split(';').next().unwrap_or_default().trim();
    let token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&byte))
    };
    match essence.split_once('/') {
        Some((kind, subtype)) if token(kind) && token(subtype) => essence.to_ascii_lowercase(),
        _ => "application/octet-stream".to_owned(),
    }
}

/// A `Content-Disposition: attachment` value whose file name cannot name a path, break the
/// header, or reorder the name on screen. The plain `filename` is ASCII for old clients and
/// `filename*` (RFC 8187) carries the real name.
fn disposition(name: &str) -> String {
    let visible = |ch: &char| {
        !matches!(
            ch,
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
        )
    };
    let named: String = name
        .chars()
        .filter(visible)
        .take(NAME_CHARS)
        .map(|ch| {
            if ch.is_control() || ch == '/' || ch == '\\' {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let ascii: String = named
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || " ._-()".contains(ch) {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if ascii.trim_matches(['.', ' ']).is_empty() {
        return "attachment; filename=\"attachment\"".to_owned();
    }
    let mut encoded = String::new();
    for byte in named.bytes() {
        if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, SystemTime};

    use axum::Router;
    use axum::body::Body;
    use axum::http::{HeaderMap, Method, Request, StatusCode, header};
    use ibridge_auth::{Credentials, call_credentials};
    use ibridge_core::{
        AppleId, Attachment, AttachmentInfo, CoreError, Draft, FlagChange, MailSearch, Mailbox,
        MailboxPath, MessageId, Uid, UidValidity, encode,
    };
    use ibridge_server::{
        MailApi, MailBody, MailDest, MailHitPage, MailPart, NoCalendar, NoContacts, SentMail,
    };
    use secrecy::ExposeSecret as _;
    use tower::ServiceExt as _;
    use tracing::Level;

    use crate::limits::Guards;
    use crate::logging::json_subscriber;
    use crate::oauth::{Access, validated_by};
    use crate::provider::{Backend, Providers};
    use crate::store::{DOWNLOAD_LINK_TTL, GrantId, Scope, Store};
    use crate::test_app::{AcceptAll, Captured, call, config, info, token};

    const PASSWORD: &str = "abcd-efgh-ijkl-mnop";
    const FILE_NAME: &str = "Q3 report \"final\"\r\n../é\u{202e}.zip";

    /// 1.5 MiB that is not valid UTF-8 and not repetitive, so a lossy copy would show.
    fn file_bytes() -> Vec<u8> {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        (0..(3 << 19))
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_be_bytes()[0]
            })
            .collect()
    }

    /// A mailbox with one attachment, part `2`. Part `hang` never answers.
    struct FileMail {
        bytes: Vec<u8>,
        content_type: String,
        /// The passwords the calls ran with.
        passwords: Mutex<Vec<String>>,
        hanging: AtomicUsize,
    }

    const OFF: CoreError = CoreError::Unsupported("file mail");

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the fake answers without waiting"
    )]
    impl MailApi for FileMail {
        async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
            Err(OFF)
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
            part: &str,
            offset: usize,
            _read: ibridge_core::AttachmentRead,
        ) -> Result<MailPart, CoreError> {
            if part != "2" {
                return Err(CoreError::NotFound);
            }
            let end = (offset + 16_384).min(self.bytes.len());
            Ok(MailPart {
                attachment: Attachment {
                    info: AttachmentInfo {
                        part: "2".to_owned(),
                        content_type: self.content_type.clone(),
                        size: u64::try_from(self.bytes.len()).unwrap_or(u64::MAX),
                        name: FILE_NAME.to_owned(),
                    },
                    text: None,
                    bytes: Some(self.bytes[offset..end].to_vec()),
                },
                next_offset: (end < self.bytes.len()).then_some(end),
            })
        }

        async fn get_attachment_bytes(
            &self,
            _id: &MessageId,
            part: &str,
        ) -> Result<Attachment, CoreError> {
            let password =
                call_credentials(|credentials| credentials.with_secret(ToOwned::to_owned))
                    .unwrap_or_default();
            self.passwords
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(password);
            match part {
                "2" => Ok(Attachment {
                    info: AttachmentInfo {
                        part: "2".to_owned(),
                        content_type: self.content_type.clone(),
                        size: u64::try_from(self.bytes.len()).unwrap_or(u64::MAX),
                        name: FILE_NAME.to_owned(),
                    },
                    text: None,
                    bytes: Some(self.bytes.clone()),
                }),
                "hang" => {
                    self.hanging.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                    Err(OFF)
                }
                _ => Err(CoreError::NotFound),
            }
        }

        async fn create_draft(&self, _draft: &Draft) -> Result<MessageId, CoreError> {
            Err(OFF)
        }

        async fn send(&self, _draft: &Draft) -> Result<SentMail, CoreError> {
            Err(OFF)
        }

        async fn move_message(
            &self,
            _id: &MessageId,
            _destination: &MailDest,
        ) -> Result<(), CoreError> {
            Err(OFF)
        }

        async fn set_flags(&self, _id: &MessageId, _flags: &FlagChange) -> Result<(), CoreError> {
            Err(OFF)
        }
    }

    struct FileBackend(Arc<FileMail>);

    impl Backend for FileBackend {
        type Mail = FileMail;
        type Calendar = NoCalendar;
        type Contacts = NoContacts;

        fn open(&self, _apple_id: &AppleId) -> Providers<FileMail, NoCalendar, NoContacts> {
            Providers {
                mail: Arc::clone(&self.0),
                calendar: Arc::new(NoCalendar),
                contacts: Arc::new(NoContacts),
            }
        }
    }

    struct Rig {
        app: Router,
        store: Store,
        mail: Arc<FileMail>,
        grant: GrantId,
        credentials: Credentials,
        /// The access token of the grant, for tool calls.
        bearer: String,
        /// Seconds the server's clock runs ahead of the real one.
        skew: Arc<AtomicU64>,
    }

    impl Rig {
        /// Mints a link for `part` of the one message, as `mail_get_attachment` will.
        async fn link(&self, part: &str) -> String {
            let id = MessageId {
                mailbox: MailboxPath::try_from("INBOX").expect("path"),
                validity: UidValidity::try_from(1).expect("validity"),
                uid: Uid::try_from(7).expect("uid"),
            };
            let minted = self
                .store
                .mint_download_link(
                    self.grant,
                    &self.credentials,
                    &encode(&id),
                    part,
                    self.now(),
                )
                .await
                .expect("a link");
            minted.secret.expose_secret().to_owned()
        }

        fn now(&self) -> SystemTime {
            SystemTime::now() + Duration::from_secs(self.skew.load(Ordering::SeqCst))
        }

        fn advance(&self, by: Duration) {
            self.skew.fetch_add(by.as_secs(), Ordering::SeqCst);
        }

        async fn links(&self) -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM download_links")
                .fetch_one(self.store.pool())
                .await
                .expect("count")
        }
    }

    async fn rig_with(content_type: &str, guards: &Guards) -> Rig {
        rig_full(file_bytes(), content_type, guards).await
    }

    async fn rig_full(bytes: Vec<u8>, content_type: &str, guards: &Guards) -> Rig {
        let store = Store::memory().await.expect("store");
        let mail = Arc::new(FileMail {
            bytes,
            content_type: content_type.to_owned(),
            passwords: Mutex::default(),
            hanging: AtomicUsize::new(0),
        });
        let skew = Arc::new(AtomicU64::new(0));
        let ahead = Arc::clone(&skew);
        let config = config(Access::MultiTenant);
        let cache = Arc::new(
            crate::app::account_cache(&config, &store, FileBackend(Arc::clone(&mail))).clock(
                move || SystemTime::now() + Duration::from_secs(ahead.load(Ordering::SeqCst)),
            ),
        );
        let app = crate::app::app_over_cache(
            config,
            store.clone(),
            cache,
            validated_by(|_: &Credentials| AcceptAll),
            info(),
            guards,
        )
        .await
        .expect("app");
        let bearer = token(&store, "ada@icloud.com", PASSWORD, Scope::ReadWrite).await;
        let call = store
            .open_for_call(&bearer, SystemTime::now())
            .await
            .expect("the token opens");
        Rig {
            app,
            store,
            mail,
            grant: call.grant_id,
            credentials: Credentials::new(call.apple_id, call.secret),
            bearer,
            skew,
        }
    }

    async fn rig() -> Rig {
        rig_with("application/zip", &Guards::default()).await
    }

    /// One response with its body as bytes.
    struct Download {
        status: StatusCode,
        headers: HeaderMap,
        body: Vec<u8>,
    }

    async fn send(app: &Router, method: Method, path: &str) -> Download {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "ibridge.example")
            .body(Body::empty())
            .expect("request");
        let response = app.clone().oneshot(request).await.expect("response");
        let (parts, body) = response.into_parts();
        let body = axum::body::to_bytes(body, 8 << 20).await.expect("body");
        Download {
            status: parts.status,
            headers: parts.headers,
            body: body.to_vec(),
        }
    }

    async fn get(app: &Router, secret: &str) -> Download {
        send(app, Method::GET, &format!("/download/{secret}")).await
    }

    fn header_text<'h>(download: &'h Download, name: &str) -> &'h str {
        download
            .headers
            .get(name)
            .unwrap_or_else(|| panic!("a {name} header: {:?}", download.headers))
            .to_str()
            .expect("text")
    }

    #[tokio::test]
    async fn a_link_sends_the_exact_bytes_once_with_safe_headers() {
        let rig = rig().await;
        let secret = rig.link("2").await;

        let first = get(&rig.app, &secret).await;

        assert_eq!(first.status, StatusCode::OK, "the first use works");
        assert!(
            first.body == file_bytes(),
            "the bytes are the file's, exactly"
        );
        assert_eq!(header_text(&first, "content-type"), "application/zip");
        assert_eq!(
            header_text(&first, "content-length"),
            file_bytes().len().to_string()
        );
        assert_eq!(
            header_text(&first, "content-disposition"),
            "attachment; filename=\"Q3 report _final___..__.zip\"; \
             filename*=UTF-8''Q3%20report%20%22final%22__.._%C3%A9.zip",
            "a name that tries a path, quotes and a line break is made safe"
        );
        assert_eq!(header_text(&first, "cache-control"), "no-store");
        assert_eq!(header_text(&first, "referrer-policy"), "no-referrer");
        assert_eq!(header_text(&first, "x-content-type-options"), "nosniff");
        assert!(
            first.headers.get(header::SET_COOKIE).is_none(),
            "no cookie: {:?}",
            first.headers
        );
        assert_eq!(
            *rig.mail
                .passwords
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            vec![PASSWORD.to_owned()],
            "iCloud was reached with the grant's own password, once"
        );
        let second = get(&rig.app, &secret).await;
        assert_eq!(
            second.status,
            StatusCode::NOT_FOUND,
            "a second use is refused"
        );
    }

    /// What a client sees when a link has been `spoiled` in the way the case names.
    async fn refused(case: &str) -> Download {
        let rig = rig().await;
        let secret = rig.link("2").await;
        let secret = match case {
            "unknown" => "ibd_0000000000000000000000000000000000000000000".to_owned(),
            "used" => {
                assert_eq!(get(&rig.app, &secret).await.status, StatusCode::OK);
                secret
            }
            "expired" => {
                rig.advance(DOWNLOAD_LINK_TTL);
                secret
            }
            "tampered" => {
                let mut chars: Vec<char> = secret.chars().collect();
                let last = chars.len() - 1;
                chars[last] = if chars[last] == 'A' { 'B' } else { 'A' };
                chars.into_iter().collect()
            }
            "revoked" => {
                rig.store
                    .revoke_grant_of(&AppleId::try_from("ada@icloud.com").unwrap(), rig.grant)
                    .await
                    .expect("revoked");
                secret
            }
            other => panic!("no case {other}"),
        };
        get(&rig.app, &secret).await
    }

    #[tokio::test]
    async fn every_refusal_is_the_same_empty_404() {
        let unknown = refused("unknown").await;
        assert_eq!(unknown.status, StatusCode::NOT_FOUND);
        for case in ["used", "expired", "tampered", "revoked"] {
            let refusal = refused(case).await;
            assert_eq!(refusal.status, StatusCode::NOT_FOUND, "{case}");
            assert!(refusal.body.is_empty(), "{case} has no body");
            for name in ["content-type", "cache-control", "referrer-policy"] {
                assert_eq!(
                    refusal.headers.get(name),
                    unknown.headers.get(name),
                    "{case}: {name} must look like an unknown link's"
                );
            }
        }
        assert!(unknown.body.is_empty(), "no detail in the body");
        assert_eq!(header_text(&unknown, "cache-control"), "no-store");
        assert_eq!(header_text(&unknown, "referrer-policy"), "no-referrer");
    }

    #[tokio::test]
    async fn a_wrong_guess_leaves_the_real_link_alone() {
        let rig = rig().await;
        let secret = rig.link("2").await;
        let wrong = format!("{}A", &secret[..secret.len() - 1]);
        let wrong = if wrong == secret {
            format!("{}B", &secret[..secret.len() - 1])
        } else {
            wrong
        };

        assert_eq!(get(&rig.app, &wrong).await.status, StatusCode::NOT_FOUND);

        assert_eq!(rig.links().await, 1, "the real link is still there");
        assert_eq!(get(&rig.app, &secret).await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn only_get_opens_a_link() {
        let rig = rig().await;
        let secret = rig.link("2").await;
        for method in [Method::HEAD, Method::POST, Method::PUT, Method::DELETE] {
            let reply = send(&rig.app, method.clone(), &format!("/download/{secret}")).await;
            assert_eq!(
                reply.status,
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} must not open the link"
            );
        }

        assert_eq!(rig.links().await, 1, "no other method spent the link");
        assert_eq!(get(&rig.app, &secret).await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_part_that_is_gone_is_a_plain_404_and_the_link_is_spent() {
        let rig = rig().await;
        let secret = rig.link("9").await;

        let reply = get(&rig.app, &secret).await;

        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert!(reply.body.is_empty(), "no detail");
        assert_eq!(rig.links().await, 0, "the link is spent");
    }

    #[tokio::test]
    async fn a_slow_fetch_hits_the_hosted_timeout() {
        let guards = Guards {
            timeout: Duration::from_millis(300),
            ..Guards::default()
        };
        let rig = rig_with("application/zip", &guards).await;
        let secret = rig.link("hang").await;

        let reply = get(&rig.app, &secret).await;

        assert_eq!(
            reply.status,
            StatusCode::GATEWAY_TIMEOUT,
            "the route is under the same timeout as the others"
        );
        assert_eq!(rig.links().await, 0, "the link was spent when it opened");
    }

    #[tokio::test]
    async fn the_content_type_is_only_ever_a_plain_type_and_subtype() {
        for (declared, sent) in [
            ("TEXT/Html; charset=utf-8", "text/html"),
            ("application/vnd.ms-excel", "application/vnd.ms-excel"),
            ("text/html\r\nX-Evil: 1", "application/octet-stream"),
            ("not a type", "application/octet-stream"),
            ("", "application/octet-stream"),
        ] {
            let rig = rig_with(declared, &Guards::default()).await;
            let secret = rig.link("2").await;

            let reply = get(&rig.app, &secret).await;

            assert_eq!(reply.status, StatusCode::OK);
            assert_eq!(
                header_text(&reply, "content-type"),
                sent,
                "for {declared:?}"
            );
            assert!(reply.headers.get("x-evil").is_none(), "{:?}", reply.headers);
        }
    }

    #[tokio::test]
    async fn the_route_is_rate_limited_per_client() {
        let rig = rig().await;
        let secret = rig.link("2").await;
        for _ in 0..30 {
            let guess = get(&rig.app, "ibd_0000000000000000000000000000000000000000000").await;
            assert_eq!(guess.status, StatusCode::NOT_FOUND);
        }

        let limited = get(&rig.app, &secret).await;

        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(limited.body.is_empty(), "no detail");
        assert_eq!(rig.links().await, 1, "a refused request spends no link");
    }

    #[tokio::test]
    async fn only_a_few_downloads_run_at_once() {
        let rig = rig().await;
        let mut running = Vec::new();
        for _ in 0..4 {
            let secret = rig.link("hang").await;
            let app = rig.app.clone();
            running.push(tokio::spawn(async move { get(&app, &secret).await }));
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while rig.mail.hanging.load(Ordering::SeqCst) < 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("four downloads are running");
        let waiting = rig.link("2").await;

        let busy = get(&rig.app, &waiting).await;

        assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(rig.links().await, 1, "a refused request spends no link");
        for task in &running {
            task.abort();
        }
    }

    #[tokio::test]
    async fn no_log_line_carries_the_link_the_password_or_the_file() {
        let logs = Captured::default();
        let _guard = tracing::subscriber::set_default(json_subscriber(logs.clone(), Level::TRACE));
        let rig = rig().await;
        let secret = rig.link("2").await;
        let body = secret.strip_prefix("ibd_").expect("prefix").to_owned();

        let reply = get(&rig.app, &secret).await;
        let refused = get(&rig.app, &secret).await;

        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(refused.status, StatusCode::NOT_FOUND);
        let text = logs.text();
        assert!(
            text.contains("/download/"),
            "the request was logged at all:\n{text}"
        );
        let file = file_bytes();
        let sample = String::from_utf8_lossy(&file[..64]).into_owned();
        for forbidden in [secret.as_str(), body.as_str(), PASSWORD, sample.as_str()] {
            assert!(
                !text.contains(forbidden),
                "a log line carries {forbidden:?}:\n{text}"
            );
        }
    }

    /// The `structuredContent` of a tool reply, which may arrive bare or as one event-stream line.
    fn structured(body: &str) -> serde_json::Value {
        let payload = body
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .unwrap_or(body);
        let reply: serde_json::Value = serde_json::from_str(payload.trim())
            .unwrap_or_else(|error| panic!("a JSON reply ({error}): {body}"));
        let result = reply.get("result").unwrap_or(&reply);
        result["structuredContent"].clone()
    }

    fn message_token() -> String {
        encode(&MessageId {
            mailbox: MailboxPath::try_from("INBOX").expect("path"),
            validity: UidValidity::try_from(1).expect("validity"),
            uid: Uid::try_from(7).expect("uid"),
        })
    }

    #[tokio::test]
    async fn reading_a_large_attachment_returns_a_link_that_downloads_it_once() {
        let rig = rig().await;

        let (status, body) = call(
            &rig.app,
            &rig.bearer,
            "mail_get_attachment",
            &serde_json::json!({"id": message_token(), "part": "2"}),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let out = structured(&body);
        assert_eq!(
            out["next_offset"], 16_384,
            "the first page is still there: {body}"
        );
        let url = out["download_url"].as_str().expect("a link");
        assert!(
            url.starts_with("https://ibridge.example/download/ibd_"),
            "the link is on the public address: {url}"
        );
        assert_eq!(out["download_expires_in_seconds"], 300);
        assert_eq!(rig.links().await, 1, "one sealed row backs it");
        let granted: String = sqlx::query_scalar("SELECT lower(hex(grant_id)) FROM download_links")
            .fetch_one(rig.store.pool())
            .await
            .expect("row");
        assert_eq!(
            granted,
            format!("{:?}", rig.grant),
            "it belongs to the grant that asked"
        );

        let path = url.strip_prefix("https://ibridge.example").expect("origin");
        let first = send(&rig.app, Method::GET, path).await;
        assert_eq!(first.status, StatusCode::OK);
        assert!(first.body == file_bytes(), "the link sends the whole file");
        let again = send(&rig.app, Method::GET, path).await;
        assert_eq!(again.status, StatusCode::NOT_FOUND, "and only once");
    }

    #[tokio::test]
    async fn a_file_under_the_page_fallback_threshold_gets_no_link() {
        let small = file_bytes()[..200_000].to_vec();
        let rig = rig_full(small, "application/zip", &Guards::default()).await;

        let (status, body) = call(
            &rig.app,
            &rig.bearer,
            "mail_get_attachment",
            &serde_json::json!({"id": message_token(), "part": "2"}),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let out = structured(&body);
        assert_eq!(out["next_offset"], 16_384, "it is paged: {body}");
        assert!(out.get("download_url").is_none(), "no link: {body}");
        assert_eq!(rig.links().await, 0, "and nothing was stored");
    }
}
