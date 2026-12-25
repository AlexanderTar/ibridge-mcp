// SPDX-License-Identifier: Apache-2.0

//! Credential-safe HTTP calls: preemptive Basic auth, retries, no HTTP/3.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use ibridge_auth::Credentials;
use tracing::Instrument;
use zeroize::Zeroizing;

use crate::discovery::{self, CalendarAddresses, CollectionHome};
use crate::error::DavError;
use crate::redirect::{host_is_allowed, is_redirect, location_target, resolve_location};

/// Attempts before a 429, 503 or transport failure becomes the caller's error.
const MAX_ATTEMPTS: u32 = 3;

/// Longest `Retry-After` this call will sleep for. A longer delay is the caller's.
const MAX_IN_CALL_WAIT: Duration = Duration::from_secs(30);

/// Redirects followed before the call fails. Discovery is only a few hops.
const MAX_REDIRECTS: u32 = 5;

/// A completed HTTP response with its body buffered.
#[derive(Debug, Clone)]
pub struct Exchange {
    /// HTTP status.
    pub status: StatusCode,
    /// Response headers.
    pub headers: HeaderMap,
    /// Response body.
    pub body: Bytes,
    /// URL the response came from, after redirects.
    pub url: Uri,
}

/// The raw network. The guard in [`execute`] attaches credentials and follows redirects.
pub(crate) trait Transport: Send + Sync {
    /// Send one request and return the response, without adding credentials.
    fn dispatch(
        &self,
        request: Request<String>,
    ) -> impl Future<Output = Result<Response<Full<Bytes>>, DavError>> + Send;
}

/// HTTP client that sends the app-specific password only to allowlisted hosts.
///
/// `Debug` prints the Apple ID and nothing else. The password stays inside
/// [`Credentials`].
pub struct DavClient {
    credentials: Login,
    wire: Wire,
    cache: discovery::ShardCache,
    caldav_base: Uri,
    caldav_path: String,
    carddav_base: Uri,
    carddav_path: String,
}

/// The HTTP stack per-call clients share: TLS roots and a connection pool.
///
/// It holds no credentials. Build it once, then give it to [`DavClient::per_call`]
/// for each account.
#[derive(Clone)]
pub struct DavHttp(Client<Connector, Full<Bytes>>);

impl std::fmt::Debug for DavHttp {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("DavHttp").finish_non_exhaustive()
    }
}

impl DavHttp {
    /// Loads the system root certificates.
    ///
    /// # Errors
    ///
    /// Returns [`DavError::Network`] when the TLS roots cannot be loaded.
    pub fn new() -> Result<Self, DavError> {
        http_client().map(Self)
    }
}

/// Where a request gets its password.
pub(crate) trait CredentialSource: Send + Sync {
    /// Passes the credentials this request signs in with to `read`.
    ///
    /// # Errors
    ///
    /// Returns [`DavError::Protocol`] when the request has no credentials to use.
    fn with_credentials<T>(&self, read: impl FnOnce(&Credentials) -> T) -> Result<T, DavError>;
}

impl CredentialSource for Credentials {
    fn with_credentials<T>(&self, read: impl FnOnce(&Credentials) -> T) -> Result<T, DavError> {
        Ok(read(self))
    }
}

impl<S: CredentialSource + ?Sized> CredentialSource for Arc<S> {
    fn with_credentials<T>(&self, read: impl FnOnce(&Credentials) -> T) -> Result<T, DavError> {
        (**self).with_credentials(read)
    }
}

/// The client's credential source: its own, or the one the calling task carries.
pub(crate) enum Login {
    /// The client owns the credentials.
    Owned(Arc<Credentials>),
    /// The client owns none. Each request reads the call's, for this account only.
    PerCall(ibridge_core::AppleId),
}

impl Login {
    fn apple_id(&self) -> &ibridge_core::AppleId {
        match self {
            Self::Owned(credentials) => &credentials.apple_id,
            Self::PerCall(apple_id) => apple_id,
        }
    }
}

impl CredentialSource for Login {
    fn with_credentials<T>(&self, read: impl FnOnce(&Credentials) -> T) -> Result<T, DavError> {
        match self {
            Self::Owned(credentials) => Ok(read(credentials)),
            Self::PerCall(apple_id) => {
                // A call without credentials, or with another account's, is a bug in the caller.
                ibridge_auth::call_credentials(|credentials| {
                    (credentials.apple_id == *apple_id).then(|| read(credentials))
                })
                .flatten()
                .ok_or(DavError::Protocol)
            }
        }
    }
}

enum Wire {
    Http(Box<Client<Connector, Full<Bytes>>>),
    #[cfg(test)]
    Script(crate::test_support::Script),
}

impl std::fmt::Debug for DavClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DavClient")
            .field("apple_id", self.credentials.apple_id())
            .finish_non_exhaustive()
    }
}

impl DavClient {
    /// Builds a client on HTTP/1.1 and HTTP/2. It does not speak HTTP/3.
    ///
    /// # Errors
    ///
    /// Returns [`DavError::Network`] when the TLS roots cannot be loaded.
    pub fn new(credentials: Credentials) -> Result<Self, DavError> {
        Self::from_shared(Arc::new(credentials))
    }

    /// Builds a client for a server that must not keep the password between calls.
    ///
    /// Every request signs in with the credentials of the call that makes it
    /// (see `ibridge_auth::with_call_credentials`). A call without credentials,
    /// or with another account's, fails before any request leaves. `http` is
    /// shared, so many accounts reuse one TLS setup and connection pool.
    #[must_use]
    pub fn per_call(apple_id: ibridge_core::AppleId, http: &DavHttp) -> Self {
        let (caldav_base, caldav_path) = discovery::caldav_root();
        let (carddav_base, carddav_path) = discovery::carddav_root();
        Self {
            credentials: Login::PerCall(apple_id),
            wire: Wire::Http(Box::new(http.0.clone())),
            cache: discovery::ShardCache::new(),
            caldav_base,
            caldav_path: caldav_path.to_owned(),
            carddav_base,
            carddav_path: carddav_path.to_owned(),
        }
    }

    pub(crate) fn from_shared(credentials: Arc<Credentials>) -> Result<Self, DavError> {
        let (caldav_base, caldav_path) = discovery::caldav_root();
        let (carddav_base, carddav_path) = discovery::carddav_root();
        Ok(Self {
            credentials: Login::Owned(credentials),
            wire: Wire::Http(Box::new(http_client()?)),
            cache: discovery::ShardCache::new(),
            caldav_base,
            caldav_path: caldav_path.to_owned(),
            carddav_base,
            carddav_path: carddav_path.to_owned(),
        })
    }

    /// A loopback server, for Radicale. Discovery starts at `/.well-known` on `base_url`.
    ///
    /// # Errors
    ///
    /// Returns [`DavError::HostNotAllowed`] when `base_url` is not loopback, and
    /// [`DavError::Network`] when the TLS roots cannot be loaded.
    #[cfg(any(test, feature = "test-hosts"))]
    pub fn for_test_server(credentials: Credentials, base_url: &str) -> Result<Self, DavError> {
        let origin = loopback_origin(base_url)?;
        Ok(Self {
            credentials: Login::Owned(Arc::new(credentials)),
            wire: Wire::Http(Box::new(http_client()?)),
            cache: discovery::ShardCache::new(),
            caldav_base: origin.clone(),
            caldav_path: "/.well-known/caldav".to_owned(),
            carddav_base: origin,
            carddav_path: "/.well-known/carddav".to_owned(),
        })
    }

    /// A per-call client for a loopback server. See [`Self::per_call`].
    ///
    /// # Errors
    ///
    /// Returns [`DavError::HostNotAllowed`] when `base_url` is not loopback.
    #[cfg(any(test, feature = "test-hosts"))]
    pub fn per_call_for_test_server(
        apple_id: ibridge_core::AppleId,
        base_url: &str,
        http: &DavHttp,
    ) -> Result<Self, DavError> {
        let origin = loopback_origin(base_url)?;
        Ok(Self {
            credentials: Login::PerCall(apple_id),
            wire: Wire::Http(Box::new(http.0.clone())),
            cache: discovery::ShardCache::new(),
            caldav_base: origin.clone(),
            caldav_path: "/.well-known/caldav".to_owned(),
            carddav_base: origin,
            carddav_path: "/.well-known/carddav".to_owned(),
        })
    }

    /// Scripted transport for unit tests. Discovery still starts at the iCloud roots.
    #[cfg(test)]
    pub(crate) fn from_script(
        script: crate::test_support::Script,
        credentials: Credentials,
    ) -> Self {
        let (caldav_base, caldav_path) = discovery::caldav_root();
        let (carddav_base, carddav_path) = discovery::carddav_root();
        Self {
            credentials: Login::Owned(Arc::new(credentials)),
            wire: Wire::Script(script),
            cache: discovery::ShardCache::new(),
            caldav_base,
            caldav_path: caldav_path.to_owned(),
            carddav_base,
            carddav_path: carddav_path.to_owned(),
        }
    }

    /// Scripted transport for a per-call client.
    #[cfg(test)]
    pub(crate) fn from_script_per_call(
        script: crate::test_support::Script,
        apple_id: ibridge_core::AppleId,
    ) -> Self {
        let mut client = Self::from_script(script, crate::test_support::credentials());
        client.credentials = Login::PerCall(apple_id);
        client
    }

    /// The URL where address-book discovery starts, such as
    /// `https://contacts.icloud.com/.well-known/carddav`.
    #[must_use]
    pub fn carddav_root_url(&self) -> String {
        format!(
            "{}{}",
            self.carddav_base.to_string().trim_end_matches('/'),
            self.carddav_path
        )
    }

    /// The account's calendar home.
    ///
    /// # Errors
    ///
    /// Returns [`DavError`] when the principal or the calendar home cannot be read.
    pub async fn calendar_home(&self) -> Result<CollectionHome, DavError> {
        self.credentials.with_credentials(|_| ())?;
        discovery::discover_caldav_from(
            self,
            &self.credentials,
            &self.cache,
            &self.caldav_base,
            &self.caldav_path,
        )
        .await
    }

    /// The account's calendar-user addresses, from its principal.
    ///
    /// # Errors
    ///
    /// Returns [`DavError`] when the principal cannot be read.
    pub async fn calendar_addresses(&self) -> Result<CalendarAddresses, DavError> {
        self.credentials.with_credentials(|_| ())?;
        discovery::discover_calendar_addresses_from(
            self,
            &self.credentials,
            &self.cache,
            &self.caldav_base,
            &self.caldav_path,
        )
        .await
    }

    /// The account's address-book home.
    ///
    /// # Errors
    ///
    /// Returns [`DavError`] when the principal or the address-book home cannot be read.
    pub async fn contacts_home(&self) -> Result<CollectionHome, DavError> {
        self.credentials.with_credentials(|_| ())?;
        discovery::discover_carddav_from(
            self,
            &self.credentials,
            &self.cache,
            &self.carddav_base,
            &self.carddav_path,
        )
        .await
    }

    /// Sends one DAV request with preemptive Basic auth, retries and redirects.
    ///
    /// # Errors
    ///
    /// Returns [`DavError::HostNotAllowed`] when the URL or a redirect leaves the
    /// allowlist, [`DavError::RateLimited`] when the server keeps answering 429
    /// or 503, and [`DavError::Network`] when the connection fails.
    pub async fn request(&self, request: Request<String>) -> Result<Exchange, DavError> {
        execute(self, &self.credentials, request).await
    }

    /// Sync a collection. A caller-supplied limit is not sent.
    ///
    /// # Errors
    ///
    /// Returns [`DavError::Protocol`] when the report cannot be read and
    /// [`DavError::Network`] when the connection fails.
    pub async fn sync_collection(
        &self,
        collection_url: &str,
        token: Option<&str>,
        limit: Option<u32>,
    ) -> Result<crate::SyncReport, DavError> {
        crate::sync::sync_collection(self, &self.credentials, collection_url, token, limit).await
    }

    /// Create a resource with `If-None-Match: *`.
    ///
    /// Returns `None` instead of the new `ETag` when the resource was written but the server
    /// gave no `ETag` and reading it back failed.
    ///
    /// # Errors
    ///
    /// Returns [`DavError::Conflict`] when the server answers 412.
    pub async fn put_new(
        &self,
        resource_url: &str,
        body: &str,
        content_type: &str,
    ) -> Result<Option<ibridge_core::ETag>, DavError> {
        crate::sync::put_new(self, &self.credentials, resource_url, body, content_type).await
    }

    /// Replace a resource with `If-Match`.
    ///
    /// # Errors
    ///
    /// Returns [`DavError::Conflict`] when the server answers 412.
    pub async fn put_if_match(
        &self,
        resource_url: &str,
        body: &str,
        content_type: &str,
        etag: &ibridge_core::ETag,
    ) -> Result<ibridge_core::ETag, DavError> {
        crate::sync::put_if_match(
            self,
            &self.credentials,
            resource_url,
            body,
            content_type,
            etag,
        )
        .await
    }

    /// Delete a resource with `If-Match`.
    ///
    /// # Errors
    ///
    /// Returns [`DavError::Conflict`] when the server answers 412 and
    /// [`DavError::NotFound`] when it answers 404.
    pub async fn delete_if_match(
        &self,
        resource_url: &str,
        etag: &ibridge_core::ETag,
    ) -> Result<(), DavError> {
        crate::sync::delete_if_match(self, &self.credentials, resource_url, etag).await
    }
}

impl Transport for DavClient {
    async fn dispatch(&self, request: Request<String>) -> Result<Response<Full<Bytes>>, DavError> {
        match &self.wire {
            Wire::Http(http) => {
                let (parts, body) = request.into_parts();
                let request = Request::from_parts(parts, Full::new(Bytes::from(body)));
                let response = http.request(request).await.map_err(|_| DavError::Network)?;
                let (parts, incoming) = response.into_parts();
                let bytes = incoming
                    .collect()
                    .await
                    .map_err(|_| DavError::Network)?
                    .to_bytes();
                Ok(Response::from_parts(parts, Full::new(bytes)))
            }
            #[cfg(test)]
            Wire::Script(script) => script.dispatch(request).await,
        }
    }
}

/// Send `request` with credentials, retries and the redirect policy.
///
/// # Errors
///
/// Returns [`DavError::HostNotAllowed`] when a redirect leaves the allowlist,
/// [`DavError::RateLimited`] when the server keeps answering 429 or 503, and
/// [`DavError::Network`] when the transport fails.
pub(crate) async fn execute(
    transport: &impl Transport,
    credentials: &impl CredentialSource,
    request: Request<String>,
) -> Result<Exchange, DavError> {
    let (parts, body) = request.into_parts();
    let mut outgoing = Outgoing {
        method: parts.method,
        uri: parts.uri,
        headers: parts.headers,
        body,
    };
    outgoing.headers.remove(http::header::AUTHORIZATION);

    let mut redirects = 0_u32;
    loop {
        if !host_is_allowed(&outgoing.uri) {
            return Err(DavError::HostNotAllowed);
        }
        let span = tracing::debug_span!(
            "dav_request",
            method = %outgoing.method,
            host = outgoing.uri.host().unwrap_or(""),
        );
        credentials
            .with_credentials(|credentials| attach_basic(&mut outgoing.headers, credentials))??;
        let response = send_with_retry(transport, &outgoing)
            .instrument(span)
            .await?;
        let status = response.status();
        let location = location_target(response.headers()).map(str::to_owned);
        if is_redirect(status)
            && let Some(location) = location
        {
            redirects += 1;
            if redirects > MAX_REDIRECTS {
                return Err(DavError::Protocol);
            }
            let next = resolve_location(&outgoing.uri, &location)?;
            drop(response);
            if !host_is_allowed(&next) {
                return Err(DavError::HostNotAllowed);
            }
            outgoing.uri = next;
            outgoing.headers.remove(http::header::AUTHORIZATION);
            continue;
        }
        let gated = auth_gate(
            &outgoing.method,
            exchange_from(response, outgoing.uri.clone()).await?,
        );
        report_verdict(&gated);
        return gated;
    }
}

/// Tells the hosted call what the server said to its password.
///
/// A 401, or a 403 on a read that is not a precondition, refuses the password. A response
/// that got past the auth gate with a success status accepts it. Throttling and
/// server errors say nothing, so they report nothing.
fn report_verdict(gated: &Result<Exchange, DavError>) {
    match gated {
        Err(DavError::Auth) => ibridge_auth::report_login(ibridge_auth::LoginVerdict::Rejected),
        Ok(exchange) if exchange.status.is_success() => {
            ibridge_auth::report_login(ibridge_auth::LoginVerdict::Accepted);
        }
        _ => {}
    }
}

/// Maps a response onto the failure the caller should see.
///
/// A 401 is a refused password: iCloud answers a wrong or revoked app-specific password
/// that way. A 403 with no `DAV:error` body on a read (discovery, `PROPFIND`, `REPORT`) is
/// treated the same, so a server that refuses a bad password with 403 is still caught. On a
/// write the same 403 means the account may not make this change, such as a write to a
/// read-only shared calendar, or iCloud refused the item. That is [`DavError::Forbidden`],
/// and it says nothing about the password.
///
/// A 403 whose body is a `DAV:error` (for example `valid-sync-token`) stays a response the
/// caller can parse.
fn auth_gate(method: &Method, exchange: Exchange) -> Result<Exchange, DavError> {
    match exchange.status {
        StatusCode::UNAUTHORIZED => Err(DavError::Auth),
        StatusCode::FORBIDDEN if !dav_precondition(&exchange.body) => Err(if is_read(method) {
            DavError::Auth
        } else {
            DavError::Forbidden
        }),
        _ => Ok(exchange),
    }
}

fn is_read(method: &Method) -> bool {
    matches!(
        method.as_str(),
        "GET" | "HEAD" | "OPTIONS" | "PROPFIND" | "REPORT"
    )
}

fn dav_precondition(body: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(body) else {
        return false;
    };
    let Ok(doc) = roxmltree::Document::parse(text) else {
        return false;
    };
    doc.descendants().any(|node| {
        let name = node.tag_name();
        name.name() == "error" && name.namespace() == Some("DAV:")
    })
}

/// Fetch `url` twice with the production HTTP stack.
///
/// The stack is HTTP/1.1 and HTTP/2 only. It does not follow `Alt-Svc` to HTTP/3.
///
/// # Errors
///
/// Returns [`DavError::Network`] when a connection fails and [`DavError::Protocol`]
/// when `url` is not a usable URI.
#[cfg(test)]
pub(crate) async fn fetch_twice(url: &str) -> Result<(), DavError> {
    let client = http_client()?;
    for _ in 0..2 {
        let request = Request::builder()
            .method(Method::GET)
            .uri(url)
            .body(Full::new(Bytes::new()))
            .map_err(|_| DavError::Protocol)?;
        let response = client
            .request(request)
            .await
            .map_err(|_| DavError::Network)?;
        let _body = response
            .into_body()
            .collect()
            .await
            .map_err(|_| DavError::Network)?;
    }
    Ok(())
}

struct Outgoing {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: String,
}

impl Outgoing {
    fn to_request(&self) -> Result<Request<String>, DavError> {
        let mut request = Request::builder()
            .method(self.method.clone())
            .uri(self.uri.clone())
            .body(self.body.clone())
            .map_err(|_| DavError::Protocol)?;
        *request.headers_mut() = self.headers.clone();
        Ok(request)
    }
}

fn attach_basic(headers: &mut HeaderMap, credentials: &Credentials) -> Result<(), DavError> {
    // Every copy of the password but the header's own is wiped when it drops.
    let mut raw = Zeroizing::new(format!("{}:", credentials.apple_id));
    credentials.with_secret(|secret| raw.push_str(secret));
    let token = Zeroizing::new(base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        raw.as_bytes(),
    ));
    let line = Zeroizing::new(format!("Basic {}", token.as_str()));
    let mut value = HeaderValue::try_from(line.as_str())
        .map_err(|_| DavError::InvalidInput("credentials are not valid header text".to_owned()))?;
    value.set_sensitive(true);
    headers.insert(http::header::AUTHORIZATION, value);
    Ok(())
}

async fn send_with_retry(
    transport: &impl Transport,
    outgoing: &Outgoing,
) -> Result<Response<Full<Bytes>>, DavError> {
    let mut attempt = 0_u32;
    loop {
        attempt += 1;
        let request = outgoing.to_request()?;
        match transport.dispatch(request).await {
            // A conditional PUT is not retried. If the response was lost, a second
            // put_new is a 412 and the caller would see Conflict for its own create.
            Err(_) if retries_transport(&outgoing.method) && attempt < MAX_ATTEMPTS => {
                tokio::time::sleep(jitter(attempt)).await;
            }
            Err(_) => return Err(DavError::Network),
            Ok(response) if is_throttled(response.status()) => {
                let retry_after = retry_after(response.headers());
                if retry_after.is_some_and(|delay| delay > MAX_IN_CALL_WAIT) {
                    return Err(DavError::RateLimited { retry_after });
                }
                if attempt < MAX_ATTEMPTS {
                    tokio::time::sleep(retry_after.unwrap_or_else(|| jitter(attempt))).await;
                    continue;
                }
                return Err(DavError::RateLimited { retry_after });
            }
            Ok(response) => return Ok(response),
        }
    }
}

fn is_throttled(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE
}

/// Transport failures are retried only when sending the request twice is safe.
///
/// `PUT` is not in the list: `If-None-Match: *` turns a lost response into 412.
fn retries_transport(method: &Method) -> bool {
    !matches!(
        method.as_str(),
        "PUT" | "POST" | "PATCH" | "PROPPATCH" | "MKCOL" | "MKCALENDAR"
    )
}

/// Delta-seconds only. A delay above [`MAX_IN_CALL_WAIT`] is returned to the caller.
///
/// ponytail: an HTTP-date `Retry-After` is treated as absent. iCloud sends a
/// delay in seconds. Parse dates with the `httpdate` crate if a server sends one.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(http::header::RETRY_AFTER)?.to_str().ok()?;
    let seconds: u64 = value.trim().parse().ok()?;
    Some(Duration::from_secs(seconds))
}

fn jitter(attempt: u32) -> Duration {
    let shift = attempt.min(5);
    let base_ms = 200_u64.saturating_mul(1_u64 << shift);
    let extra = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::from(elapsed.subsec_nanos() % 200));
    Duration::from_millis(base_ms.saturating_add(extra).min(30_000))
}

async fn exchange_from(response: Response<Full<Bytes>>, url: Uri) -> Result<Exchange, DavError> {
    let (parts, body) = response.into_parts();
    let body = body
        .collect()
        .await
        .map_err(|_| DavError::Network)?
        .to_bytes();
    Ok(Exchange {
        status: parts.status,
        headers: parts.headers,
        body,
        url,
    })
}

#[cfg(any(test, feature = "test-hosts"))]
fn loopback_origin(url: &str) -> Result<Uri, DavError> {
    let uri: Uri = url
        .parse()
        .map_err(|_| DavError::InvalidInput("base url is not a URI".to_owned()))?;
    let loopback = matches!(uri.host(), Some("127.0.0.1" | "localhost"));
    if !loopback || !matches!(uri.scheme_str(), Some("http" | "https")) {
        return Err(DavError::HostNotAllowed);
    }
    let scheme = uri.scheme_str().ok_or(DavError::Protocol)?;
    let authority = uri.authority().ok_or(DavError::Protocol)?;
    format!("{scheme}://{authority}/")
        .parse()
        .map_err(|_| DavError::Protocol)
}

type Connector = hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>;

fn http_client() -> Result<Client<Connector, Full<Bytes>>, DavError> {
    // HTTP/1.1 and HTTP/2 only. hyper-rustls has no HTTP/3 switch, and this
    // builder does not advertise or follow an `Alt-Svc: h3` upgrade.
    let builder = hyper_rustls::HttpsConnectorBuilder::new()
        .with_native_roots()
        .map_err(|_| DavError::Network)?;
    // Cleartext is only for a loopback test server. iCloud is https.
    let builder = if cfg!(any(test, feature = "test-hosts")) {
        builder.https_or_http()
    } else {
        builder.https_only()
    };
    let connector = builder.enable_http1().enable_http2().build();
    Ok(Client::builder(TokioExecutor::new()).build(connector))
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use bytes::Bytes;
    use http::{Request, Response};
    use http_body_util::Full;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use http::StatusCode;

    use super::{execute, fetch_twice};
    use crate::error::DavError;
    use crate::test_support::{Script, credentials, expected_basic};

    fn propfind(uri: &'static str) -> Request<String> {
        Request::builder()
            .method("PROPFIND")
            .uri(uri)
            .body(String::new())
            .expect("request")
    }

    fn empty(status: u16) -> Response<Full<Bytes>> {
        Response::builder()
            .status(status)
            .body(Full::new(Bytes::new()))
            .expect("response")
    }

    async fn logged_call(
        status: u16,
    ) -> (Result<StatusCode, DavError>, Arc<ibridge_auth::LoginLog>) {
        logged_request(status, propfind("https://caldav.icloud.com/")).await
    }

    async fn logged_request(
        status: u16,
        request: Request<String>,
    ) -> (Result<StatusCode, DavError>, Arc<ibridge_auth::LoginLog>) {
        let script = Script::new(move |_request| empty(status));
        let log = Arc::new(ibridge_auth::LoginLog::new());
        let outcome =
            ibridge_auth::with_call_credentials(Arc::new(credentials()), Arc::clone(&log), async {
                execute(&script, &credentials(), request)
                    .await
                    .map(|exchange| exchange.status)
            })
            .await;
        (outcome, log)
    }

    fn write(method: &str) -> Request<String> {
        Request::builder()
            .method(method)
            .uri("https://caldav.icloud.com/123/calendars/shared/event.ics")
            .body(String::new())
            .expect("request")
    }

    #[tokio::test]
    async fn bare_403_on_a_write_is_forbidden_and_not_a_login_verdict() {
        for method in ["PUT", "DELETE"] {
            let (outcome, log) = logged_request(403, write(method)).await;
            assert_eq!(
                outcome,
                Err(DavError::Forbidden),
                "a {method} the account may not make is a permission error"
            );
            assert!(
                !log.rejected(),
                "a {method} 403 must not count toward revoking the grant"
            );
            assert!(!log.accepted());
        }
        let (outcome, log) = logged_request(401, write("PUT")).await;
        assert_eq!(
            outcome,
            Err(DavError::Auth),
            "a 401 on a write is a wrong password"
        );
        assert!(log.rejected());
    }

    #[tokio::test]
    async fn dav_per_call_reports_login_verdicts() {
        let (outcome, log) = logged_call(401).await;
        assert_eq!(outcome, Err(DavError::Auth));
        assert!(log.rejected(), "a 401 is the server refusing the password");
        assert!(!log.accepted());

        let (outcome, log) = logged_call(403).await;
        assert_eq!(outcome, Err(DavError::Auth));
        assert!(log.rejected(), "a bare 403 is an auth failure too");

        let (outcome, log) = logged_call(207).await;
        assert_eq!(outcome, Ok(StatusCode::MULTI_STATUS));
        assert!(log.accepted(), "a 207 means the password was accepted");
        assert!(!log.rejected());

        let (_, log) = logged_call(500).await;
        assert!(
            !log.accepted() && !log.rejected(),
            "a server error says nothing about the password"
        );
    }

    #[test]
    fn basic_auth_header_is_sensitive() {
        let mut headers = http::HeaderMap::new();
        super::attach_basic(&mut headers, &credentials()).expect("header");
        let value = headers
            .get(http::header::AUTHORIZATION)
            .expect("authorization");
        assert!(value.is_sensitive(), "the password must not show in Debug");
        assert!(!format!("{headers:?}").contains("Basic"));
    }

    #[tokio::test]
    async fn basic_auth_sent_preemptively() {
        let script = Script::new(|_request| empty(200));
        let exchange = execute(
            &script,
            &credentials(),
            propfind("https://contacts.icloud.com/"),
        )
        .await
        .expect("preemptive basic should succeed without a 401 challenge");
        assert_eq!(exchange.status, StatusCode::OK);
        let seen = script.requests();
        assert_eq!(seen.len(), 1, "must not wait for a challenge, saw {seen:?}");
        assert_eq!(
            seen[0].authorization.as_deref(),
            Some(expected_basic().as_str()),
            "first request must already carry Basic auth"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retry_honours_retry_after() {
        let calls = Arc::new(AtomicUsize::new(0));
        let script = Script::new({
            let calls = Arc::clone(&calls);
            move |_request| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Response::builder()
                        .status(503)
                        .header("retry-after", "9")
                        .body(Full::new(Bytes::new()))
                        .expect("response")
                } else {
                    empty(200)
                }
            }
        });
        let exchange = execute(
            &script,
            &credentials(),
            propfind("https://caldav.icloud.com/"),
        )
        .await
        .expect("503 with Retry-After should be retried and then succeed");
        assert_eq!(exchange.status.as_u16(), 200);
        let seen = script.requests();
        assert_eq!(seen.len(), 2, "one retry after the 503, saw {seen:?}");
        let waited = seen[1].at.saturating_duration_since(seen[0].at);
        assert!(
            waited >= Duration::from_secs(9),
            "second request was sent after {waited:?}, before Retry-After of 9s"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn status_429_503_map_to_rate_limited() {
        for (status, delay) in [(429_u16, 12_u64), (503, 3)] {
            let script = Script::new(move |_request| {
                Response::builder()
                    .status(status)
                    .header("retry-after", delay.to_string())
                    .body(Full::new(Bytes::new()))
                    .expect("response")
            });
            let error = execute(
                &script,
                &credentials(),
                propfind("https://caldav.icloud.com/"),
            )
            .await
            .expect_err("a persistent throttle must not succeed");
            assert_eq!(
                error,
                DavError::RateLimited {
                    retry_after: Some(Duration::from_secs(delay)),
                },
                "status {status}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_after_over_cap_is_not_waited() {
        let script = Script::new(|_request| {
            Response::builder()
                .status(429)
                .header("retry-after", "86400")
                .body(Full::new(Bytes::new()))
                .expect("response")
        });
        let error = execute(
            &script,
            &credentials(),
            propfind("https://caldav.icloud.com/"),
        )
        .await
        .expect_err("a day-long Retry-After must not be slept off inside the call");
        assert_eq!(
            error,
            DavError::RateLimited {
                retry_after: Some(Duration::from_hours(24)),
            }
        );
        assert_eq!(
            script.requests().len(),
            1,
            "the call returns as soon as Retry-After is above 30s"
        );
    }

    #[tokio::test]
    async fn put_is_not_retried_after_transport_error() {
        let calls = Arc::new(AtomicUsize::new(0));
        let transport = FailTransport {
            calls: Arc::clone(&calls),
        };
        let request = Request::builder()
            .method("PUT")
            .uri("https://caldav.icloud.com/184573921/calendars/a.ics")
            .body("BEGIN:VCALENDAR".to_owned())
            .expect("request");
        let error = execute(&transport, &credentials(), request)
            .await
            .expect_err("a lost PUT response must not be retried");
        assert_eq!(error, DavError::Network);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "PUT is not idempotent once it may have been sent"
        );
    }

    struct FailTransport {
        calls: Arc<AtomicUsize>,
    }

    impl crate::client::Transport for FailTransport {
        fn dispatch(
            &self,
            _request: Request<String>,
        ) -> impl Future<Output = Result<Response<Full<Bytes>>, DavError>> + Send {
            let seen = self.calls.fetch_add(1, Ordering::SeqCst);
            let result = if seen == 0 {
                Err(DavError::Network)
            } else {
                Ok(empty(201))
            };
            std::future::ready(result)
        }
    }

    #[tokio::test]
    async fn no_h3() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let record = Arc::clone(&lines);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let record = Arc::clone(&record);
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 2048];
                    let n = match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    let text = String::from_utf8_lossy(&buf[..n]);
                    let line = text.lines().next().unwrap_or("").to_owned();
                    record
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(line);
                    let response = b"\
                        HTTP/1.1 200 OK\r\n\
                        Alt-Svc: h3=\":443\"; ma=2592000\r\n\
                        Content-Length: 0\r\n\
                        Connection: close\r\n\
                        \r\n";
                    let _ = stream.write_all(response).await;
                });
            }
        });

        let url = format!("http://{addr}/dav");
        let _ = fetch_twice(&url).await;
        let lines = lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            lines.len(),
            2,
            "both requests must stay on this TCP server after Alt-Svc h3, got {lines:?}"
        );
        for line in lines.iter() {
            assert!(
                line.contains("HTTP/1.1"),
                "request left HTTP/1.1, which means an h3 upgrade: {line}"
            );
        }
    }
}
