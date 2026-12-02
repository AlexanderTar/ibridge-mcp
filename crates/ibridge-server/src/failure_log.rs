// SPDX-License-Identifier: Apache-2.0

//! One log event for every failed tool call.
//!
//! The event names the tool and the kind of failure and nothing else: no address, no
//! password, no body, no server text. Tool arguments and results never reach it.

use std::cell::Cell;
use std::future::Future;

use rmcp::model::{CallToolResponse, ErrorCode, ErrorData};
use tracing::Instrument;

tokio::task_local! {
    /// The provider failure kind a call's error map saw, read back when the call ends.
    static KIND: Cell<Option<&'static str>>;
}

/// Notes the provider failure behind the current call's error. A call outside
/// [`logged`] has nowhere to note it.
pub(crate) fn note_kind(kind: &'static str) {
    let _ = KIND.try_with(|cell| cell.set(Some(kind)));
}

/// A tool name that is safe to log: lowercase letters, digits and underscores, at most 64
/// of them. The caller picks the name, so anything else is logged as `unknown`.
#[must_use]
pub fn tool_label(name: &str) -> &str {
    let plain = name.len() <= 64
        && !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if plain { name } else { "unknown" }
}

/// Runs `call` inside a `call_tool` span for `tool` and logs one `warn` event when it fails.
///
/// A failure is a protocol error or a result flagged `is_error`. The kind is the provider
/// failure the error map saw, else the protocol error's class, else `tool_error`.
///
/// # Errors
///
/// Returns what `call` returns, unchanged.
pub async fn logged<F>(tool: &str, call: F) -> Result<CallToolResponse, ErrorData>
where
    F: Future<Output = Result<CallToolResponse, ErrorData>>,
{
    let span = tracing::info_span!("call_tool", tool = tool_label(tool));
    KIND.scope(Cell::new(None), async {
        let result = call.await;
        let noted = KIND.with(Cell::take);
        let class = match &result {
            Err(error) => Some(rpc_class(error)),
            Ok(CallToolResponse::Complete(done)) if done.is_error == Some(true) => {
                Some("tool_error")
            }
            Ok(_) => None,
        };
        if let Some(class) = class {
            log_failure_kind(tool, noted.unwrap_or(class));
        }
        result
    })
    .instrument(span)
    .await
}

/// Logs a failure that happened before the call reached its tool, such as a missing grant.
pub fn log_failure(tool: &str, error: &ErrorData) {
    log_failure_kind(tool, rpc_class(error));
}

/// Logs a failure of a kind the caller names, such as a call refused for want of a plan.
/// `kind` is a fixed word, never text from a caller or a server.
pub fn log_failure_kind(tool: &str, kind: &'static str) {
    tracing::warn!(tool = tool_label(tool), kind, "tool call failed");
}

fn rpc_class(error: &ErrorData) -> &'static str {
    match error.code {
        ErrorCode::INVALID_PARAMS => "invalid_params",
        ErrorCode::INTERNAL_ERROR => "internal",
        _ => "rpc",
    }
}
