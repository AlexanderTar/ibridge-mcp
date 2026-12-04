// SPDX-License-Identifier: Apache-2.0

//! The Muse connector verification file.
//!
//! Before a connector is listed, Muse fetches
//! `/.well-known/muse-challenge/<token>` with no credentials and expects a
//! 200 whose plain-text body is `muse-challenge=<token>`. The operator sets the
//! token in `IBRIDGE_MUSE_CHALLENGE`. The token is public: it proves control
//! of the host, not of any account, so the route needs no sign-in. Any other
//! token, or none configured, answers 404.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use super::Shared;

/// Where Muse looks for the file.
const PATH: &str = "/.well-known/muse-challenge/{token}";

pub(super) fn routes(shared: &Arc<Shared>) -> Router {
    Router::new()
        .route(PATH, get(challenge))
        .with_state(Arc::clone(shared))
}

async fn challenge(State(shared): State<Arc<Shared>>, Path(token): Path<String>) -> Response {
    match shared.config.muse_challenge_token() {
        Some(expected) if expected == token => (
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            format!("muse-challenge={expected}\n"),
        )
            .into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt;

    use crate::oauth::test_support::harness_configured;
    use crate::oauth::{Access, Evict, OAuthConfig};
    use crate::store::Store;

    const TOKEN: &str = "6d05564ec11a6322146485e187f3ffe161c66d6560980345fa8c04bc92714be2";

    async fn app(challenge: Option<&str>) -> Router {
        let mut config =
            OAuthConfig::new("https://ibridge.example", Access::MultiTenant).expect("config");
        if let Some(token) = challenge {
            config = config.muse_challenge(token);
        }
        let evict: Evict = Arc::new(|_| {});
        let mcp = Router::new().route("/mcp", axum::routing::any(|| async { StatusCode::OK }));
        let store = Store::memory().await.expect("store");
        harness_configured(config, store, evict, mcp).await.app
    }

    async fn get(app: Router, path: &str) -> (StatusCode, Option<String>, String) {
        let request = Request::get(path).body(Body::empty()).expect("request");
        let response = app.oneshot(request).await.expect("response");
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|value| value.to_str().expect("ascii").to_owned());
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        (
            status,
            content_type,
            String::from_utf8(body.to_vec()).expect("utf-8"),
        )
    }

    #[tokio::test]
    async fn the_configured_token_answers_200_with_the_plain_text_file() {
        let path = format!("/.well-known/muse-challenge/{TOKEN}");
        let (status, content_type, body) = get(app(Some(TOKEN)).await, &path).await;
        assert_eq!(status, StatusCode::OK, "Muse needs a 200 with no sign-in");
        assert_eq!(content_type.as_deref(), Some("text/plain; charset=utf-8"));
        assert_eq!(
            body.trim(),
            format!("muse-challenge={TOKEN}"),
            "only the contents, as plain text"
        );
    }

    #[tokio::test]
    async fn another_token_answers_404() {
        let (status, _, _) =
            get(app(Some(TOKEN)).await, "/.well-known/muse-challenge/abc123").await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "the route confirms only the configured token"
        );
    }

    #[tokio::test]
    async fn no_token_configured_answers_404() {
        let path = format!("/.well-known/muse-challenge/{TOKEN}");
        let (status, _, _) = get(app(None).await, &path).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "nothing is served until the operator sets a token"
        );
    }
}
