// SPDX-License-Identifier: Apache-2.0

//! The whole hosted router: OAuth, `/mcp` and the health routes.

use std::sync::Arc;

use axum::Router;
use rmcp::model::ServerConfig;

use crate::download;
use crate::health;
use crate::limits::{Guards, around, limit_calls};
use crate::oauth::{Evict, OAuthConfig, SignInCheck, router};
use crate::provider::{AccountCache, Backend};
use crate::server::mcp_router;
use crate::store::{Store, StoreError};

/// Builds the hosted router for `backend`'s accounts.
///
/// `info` is what `initialize` reports. `guards` are the call, size and time limits. Serve the result with
/// `into_make_service_with_connect_info::<SocketAddr>()`, as [`router`] explains.
/// Call it inside a Tokio runtime: it starts the task that closes idle accounts.
///
/// # Errors
///
/// Returns [`StoreError`] when the client table cannot be created or the
/// system has no TLS roots to fetch client metadata with.
pub async fn app<B: Backend>(
    config: OAuthConfig,
    store: Store,
    backend: B,
    checker: impl SignInCheck,
    info: ServerConfig,
    guards: &Guards,
) -> Result<Router, StoreError> {
    let cache = Arc::new(account_cache(&config, &store, backend));
    app_over_cache(config, store, cache, checker, info, guards).await
}

/// The cache `app` serves: the account page for failed logins, and download links on.
pub(crate) fn account_cache<B: Backend>(
    config: &OAuthConfig,
    store: &Store,
    backend: B,
) -> AccountCache<B> {
    AccountCache::new(backend, store.clone(), config.url("/account"))
        .download_links_at(config.url("/download/"))
}

/// [`app`] over a cache the caller built, so a test can set the cache's clock.
pub(crate) async fn app_over_cache<B: Backend>(
    config: OAuthConfig,
    store: Store,
    cache: Arc<AccountCache<B>>,
    checker: impl SignInCheck,
    info: ServerConfig,
    guards: &Guards,
) -> Result<Router, StoreError> {
    // The task ends when the cache, held by the handler, is dropped.
    drop(cache.spawn_sweeper());
    let evicting = Arc::clone(&cache);
    let evict: Evict = Arc::new(move |apple_id| evicting.drop_account(apple_id));
    let downloads = download::routes(Arc::clone(&cache), store.clone(), &config);
    let mcp = limit_calls(mcp_router(cache, info, &config), guards);
    let oauth = router(config, &store, checker, evict, mcp).await?;
    Ok(around(
        oauth.merge(health::routes(store)).merge(downloads),
        guards,
    ))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use tracing::Level;

    use crate::logging::json_subscriber;
    use crate::store::{Scope, Store};
    use crate::test_app::{
        Captured, SECRET_SUBJECT, app_over, call, rpc_request, send, token, token_after_check,
    };

    #[tokio::test]
    async fn json_logs_no_message_content() {
        let logs = Captured::default();
        // The most talkative level, so anything a layer would print shows up.
        let _guard = tracing::subscriber::set_default(json_subscriber(logs.clone(), Level::TRACE));
        let store = Store::memory().await.expect("store");
        let app = app_over(&store).await;
        let bearer = token(
            &store,
            "ada@icloud.com",
            "app-pass-word-1234",
            Scope::ReadWrite,
        )
        .await;

        let (status, body) = call(&app, &bearer, "mail_search", &json!({})).await;

        assert_eq!(status, StatusCode::OK, "the call works: {body}");
        assert!(
            body.contains(SECRET_SUBJECT),
            "the message reached the caller, so a log could have carried it: {body}"
        );
        let text = logs.text();
        assert!(!text.is_empty(), "the call was logged at all");
        for line in text.lines() {
            serde_json::from_str::<Value>(line)
                .unwrap_or_else(|error| panic!("log lines are JSON ({error}): {line}"));
        }
        for secret in [
            SECRET_SUBJECT,
            "boss@example.com",
            &bearer,
            "app-pass-word-1234",
        ] {
            assert!(
                !text.contains(secret),
                "a log line carries {secret:?}:\n{text}"
            );
        }
        assert!(
            !text.to_ascii_lowercase().contains("authorization"),
            "no header is logged:\n{text}"
        );
    }

    /// A CalDAV-only sign-in: IMAP refused, the DAV services accepted.
    fn caldav_only() -> ibridge_auth::ValidationReport {
        use ibridge_auth::{ServiceCheck, ValidationReport};
        ValidationReport {
            mail: ServiceCheck::Failed {
                reason: "mail login was refused".to_owned(),
            },
            calendar: ServiceCheck::Ok,
            contacts: ServiceCheck::Ok,
        }
    }

    #[tokio::test]
    async fn hosted_status_reflects_sign_in_report() {
        let store = Store::memory().await.expect("store");
        let app = app_over(&store).await;
        let bearer = token_after_check(
            &store,
            "ada@icloud.com",
            "app-pass-word-1234",
            Scope::ReadWrite,
            caldav_only(),
        )
        .await;

        let (status, body) = call(&app, &bearer, "account_status", &json!({})).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let services = &body_json(&body)["structuredContent"]["services"];
        let find = |name: &str| {
            services
                .as_array()
                .and_then(|all| all.iter().find(|service| service["name"] == name))
                .unwrap_or_else(|| panic!("{name} is in the status: {body}"))
        };
        assert_eq!(find("mail")["status"], "off", "mail is off: {body}");
        assert_eq!(
            find("mail")["reason"],
            "mail login was refused",
            "the sign-in's reason is shown: {body}"
        );
        assert_eq!(find("calendar")["status"], "on", "{body}");
        assert_eq!(find("contacts")["status"], "on", "{body}");
    }

    #[tokio::test]
    async fn caldav_only_grant_lists_no_mail_tools() {
        let store = Store::memory().await.expect("store");
        let app = app_over(&store).await;
        let caldav = token_after_check(
            &store,
            "ada@icloud.com",
            "app-pass-word-1234",
            Scope::ReadWrite,
            caldav_only(),
        )
        .await;
        let everything = token(
            &store,
            "bob@icloud.com",
            "app-pass-word-5678",
            Scope::ReadWrite,
        )
        .await;

        let names = |bearer: String| {
            let app = app.clone();
            async move {
                let reply = send(&app, rpc_request(&bearer, "tools/list", None, json!({}))).await;
                assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
                body_json(&reply.text)["tools"]
                    .as_array()
                    .expect("a tool list")
                    .iter()
                    .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            }
        };
        let listed = names(caldav).await;
        assert!(
            !listed.iter().any(|name| name.starts_with("mail_")),
            "no mail tool for a CalDAV-only grant: {listed:?}"
        );
        assert!(
            listed.contains(&"account_status".to_owned()),
            "account_status stays: {listed:?}"
        );
        assert!(
            listed.contains(&"calendar_list_events".to_owned()),
            "calendar tools stay: {listed:?}"
        );
        let full = names(everything).await;
        assert!(
            full.iter().any(|name| name.starts_with("mail_")),
            "a grant that signed in to everything keeps its mail tools: {full:?}"
        );
    }

    /// The JSON in a response body, which may arrive as a bare object or one event-stream `data:` line.
    fn body_json(body: &str) -> Value {
        let payload = body
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .unwrap_or(body);
        let value: Value = serde_json::from_str(payload.trim())
            .unwrap_or_else(|error| panic!("a JSON body ({error}): {body}"));
        value.get("result").cloned().unwrap_or(value)
    }
}
