// SPDX-License-Identifier: Apache-2.0

//! One log event for every failed tool call.
//!
//! The event names the tool and the kind of failure, which account the call was for and
//! which arguments the caller set: no address, no password, no body, no server text. The
//! account is the hosted server's database id for it, or, on a local server, a short hash of
//! the Apple ID (local logs are the user's own), the same in every call, so a failure can be
//! tied to an account without the log holding the address. The arguments are their names only,
//! and only names the tool declares, since a caller chooses the rest. Argument values and
//! results never reach it.
//!
//! A prompt argument completion that could not read its names logs one event too, with the
//! prompt, the argument, the kind and the account.
//!
//! So does an accepted send whose copy in Sent Messages was not confirmed: the tool, the
//! account, what became of the copy, the step that fell short and the kind of failure. The
//! call itself succeeded, and nothing of the message is on the event.

use std::cell::Cell;
use std::future::Future;

use ibridge_core::{AppleId, SentCopy};
use rmcp::model::{CallToolResponse, ErrorCode, ErrorData, JsonObject, Tool};
use sha2::{Digest as _, Sha256};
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

/// What a failure event says about a call besides its tool and kind. The default says
/// nothing, for a failure that happens before the call reaches an account.
#[derive(Debug, Clone, Default)]
pub struct CallContext {
    /// A reference to the account. Empty when unknown.
    account: String,
    /// Comma-separated names of the declared arguments the caller set, in order.
    arguments: String,
}

impl CallContext {
    /// Logs a completion of `argument` of `prompt` that failed. Neither what was typed nor
    /// anything read is on the event.
    pub(crate) fn completion_failed(
        &self,
        prompt: &'static str,
        argument: &'static str,
        kind: &'static str,
    ) {
        tracing::warn!(
            prompt,
            argument,
            kind,
            account = self.account.as_str(),
            "completion failed"
        );
    }

    /// Logs a send by `tool` that was accepted and whose Sent copy was not confirmed. A
    /// saved copy logs nothing.
    pub(crate) fn sent_copy_unconfirmed(&self, tool: &'static str, copy: &SentCopy) {
        let Some(failure) = copy.failure() else {
            return;
        };
        tracing::warn!(
            tool,
            account = self.account.as_str(),
            sent_copy = copy.name(),
            step = failure.step.name(),
            kind = failure.kind,
            "sent copy not confirmed"
        );
    }

    /// The context of a call to `tool` for `apple_id` with `given` arguments. `tool` is
    /// `None` for a tool that does not exist, which has no arguments to name.
    ///
    /// The account is named by `reference` when there is one (the hosted server passes the
    /// account's database id), else by a hash of the Apple ID.
    #[must_use]
    pub fn new(
        apple_id: &AppleId,
        reference: Option<&str>,
        tool: Option<&Tool>,
        given: Option<&JsonObject>,
    ) -> Self {
        let declared = tool.and_then(|tool| tool.input_schema.get("properties")?.as_object());
        let mut names: Vec<&str> = given
            .into_iter()
            .flatten()
            .filter(|(name, value)| {
                !value.is_null() && declared.is_some_and(|d| d.contains_key(*name))
            })
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort_unstable();
        Self {
            account: reference.map_or_else(|| account_ref(apple_id), str::to_owned),
            arguments: names.join(","),
        }
    }
}

/// A stable reference to an account for a local server: the first 6 bytes of the SHA-256 of
/// the Apple ID, in hex. It is the same in every call and process, so failures of one account
/// group together; it does not hold the address, though anyone who can guess an address can
/// check it against this. That is fine for a local log, which is the user's own; the hosted
/// server logs the database id instead.
fn account_ref(apple_id: &AppleId) -> String {
    use std::fmt::Write as _;

    let digest = Sha256::digest(format!("ibridge account {}", apple_id.as_str()));
    digest.iter().take(6).fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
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
    logged_for(tool, &CallContext::default(), call).await
}

/// [`logged`], with the account and the argument names of `context` on the event.
///
/// # Errors
///
/// Returns what `call` returns, unchanged.
pub async fn logged_for<F>(
    tool: &str,
    context: &CallContext,
    call: F,
) -> Result<CallToolResponse, ErrorData>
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
            log_failure_in(tool, context, noted.unwrap_or(class));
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
    log_failure_in(tool, &CallContext::default(), kind);
}

fn log_failure_in(tool: &str, context: &CallContext, kind: &'static str) {
    let tool = tool_label(tool);
    if context.account.is_empty() {
        tracing::warn!(tool, kind, "tool call failed");
    } else {
        tracing::warn!(
            tool,
            kind,
            account = context.account.as_str(),
            arguments = context.arguments.as_str(),
            "tool call failed"
        );
    }
}

fn rpc_class(error: &ErrorData) -> &'static str {
    match error.code {
        ErrorCode::INVALID_PARAMS => "invalid_params",
        ErrorCode::INTERNAL_ERROR => "internal",
        _ => "rpc",
    }
}
