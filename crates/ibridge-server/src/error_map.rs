// SPDX-License-Identifier: Apache-2.0

//! Maps [`ibridge_core::CoreError`] onto MCP errors.

use std::borrow::Cow;

use ibridge_core::CoreError;
use rmcp::model::ErrorData;

/// A provider failure the tool layer can return.
#[derive(Debug)]
#[non_exhaustive]
pub enum MappedError {
    /// A JSON-RPC error. The message has no secrets and no raw server text.
    Rpc(ErrorData),
    /// A tool error the model can act on. Not a protocol failure.
    Tool(Cow<'static, str>),
}

/// Turns a provider error into an MCP error.
///
/// Bad input is `invalid_params`. Not found, conflict and a reminders list passed as a
/// calendar are tool errors that say what to do next. Authentication tells the user to
/// run `ibridge login`. A send that never left and a send that may have gone out are
/// different tool errors, and a rate limit says how long to wait.
/// A refusal from iCloud and a lost connection are tool errors that say so and carry no
/// server text.
/// Every other failure is an internal error whose message drops protocol text.
#[must_use]
pub fn map_core_error(error: &CoreError) -> MappedError {
    match error {
        CoreError::InvalidInput(message) => {
            MappedError::Rpc(ErrorData::invalid_params(message.clone(), None))
        }
        CoreError::NotFound => {
            MappedError::Tool(Cow::Borrowed("not found; check the id and fetch it again"))
        }
        CoreError::MailboxNotFound { available } => MappedError::Tool(Cow::Owned(format!(
            "there is no mailbox with that name. This account's mailboxes are: {}. Use one of these paths exactly, or pass `role` (inbox, sent, drafts, trash, junk, archive or notes) instead of a mailbox name; mail_list_mailboxes lists them with their roles",
            listed_paths(available)
        ))),
        CoreError::NotACalendar => MappedError::Tool(Cow::Borrowed(
            "this is a reminders list, not a calendar; use reminders_list to read its reminders",
        )),
        CoreError::Conflict => {
            MappedError::Tool(Cow::Borrowed("changed since you read it; fetch it again"))
        }
        CoreError::Forbidden => MappedError::Tool(Cow::Borrowed(
            "iCloud refused this change; the calendar or address book may be read-only, or the item may not be valid",
        )),
        CoreError::Refused => MappedError::Tool(Cow::Borrowed(
            "iCloud refused the request. Check the arguments, such as the mailbox and the message id, and fetch the message again if it may have moved; if it keeps failing, tell the user",
        )),
        CoreError::Network => MappedError::Tool(Cow::Borrowed(
            "iBridge lost the connection to iCloud before the call finished. Try again shortly; if the call changed something, check its state before repeating it",
        )),
        CoreError::Auth => {
            MappedError::Tool(Cow::Borrowed("authentication failed; run ibridge login"))
        }
        CoreError::SendNotSent => MappedError::Tool(Cow::Borrowed(
            "the message was not sent: iBridge could not hand it to iCloud's mail server. Nothing was delivered, so trying again cannot send it twice; if it keeps failing, tell the user",
        )),
        CoreError::SendUnsupported => MappedError::Tool(Cow::Borrowed(
            "the message was not sent: iCloud's mail server cannot take it as written (it needs support for non-ASCII addresses or text that this server lacks). Nothing was delivered. Sending it again fails the same way; tell the user instead of retrying",
        )),
        CoreError::SendUnconfirmed => MappedError::Tool(Cow::Borrowed(
            "the connection dropped after the message was handed to iCloud, so delivery is unconfirmed. Do not send it again until you know it did not arrive: a copy is saved to Sent Messages only after a confirmed send, so a missing copy there proves nothing; ask the user or the recipient",
        )),
        CoreError::RateLimited { retry_after } => {
            MappedError::Tool(Cow::Owned(match retry_after {
                Some(wait) => format!(
                    "rate limited; try again in about {} minute(s)",
                    wait.as_secs().div_ceil(60).max(1)
                ),
                None => "rate limited; try again later".to_owned(),
            }))
        }
        // Protocol text, and every other provider failure, stay off the wire.
        _ => MappedError::Rpc(ErrorData::internal_error("internal error", None)),
    }
}

/// The mailbox paths a model can choose from, as one line. A very long list is cut.
fn listed_paths(paths: &[ibridge_core::MailboxPath]) -> String {
    const MOST: usize = 50;
    let mut line = paths
        .iter()
        .take(MOST)
        .map(ibridge_core::MailboxPath::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > MOST {
        line.push_str(", and more");
    }
    line
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ibridge_core::CoreError;
    use rmcp::model::ErrorCode;

    use super::{MappedError, map_core_error};

    fn tool_message(error: &CoreError) -> String {
        match map_core_error(error) {
            MappedError::Tool(message) => message.into_owned(),
            MappedError::Rpc(data) => panic!("{error:?} must be a tool error, got {data:?}"),
        }
    }

    #[test]
    fn send_failures_are_tool_errors_that_differ() {
        let not_sent = tool_message(&CoreError::SendNotSent);
        let unconfirmed = tool_message(&CoreError::SendUnconfirmed);
        assert_ne!(
            not_sent, unconfirmed,
            "a message that was not sent and one that may have been sent need different advice"
        );
        let unsupported = tool_message(&CoreError::SendUnsupported);
        assert_ne!(
            unsupported, not_sent,
            "a message the server cannot take must not read like one worth retrying"
        );
        assert_ne!(unsupported, unconfirmed);
    }

    #[test]
    fn rate_limited_is_a_tool_error_with_the_wait_in_minutes() {
        let message = tool_message(&CoreError::RateLimited {
            retry_after: Some(Duration::from_mins(37)),
        });
        assert!(
            message.contains("37"),
            "the wait appears in minutes, got {message}"
        );
        let rounded_up = tool_message(&CoreError::RateLimited {
            retry_after: Some(Duration::from_secs(61)),
        });
        assert!(
            rounded_up.contains('2'),
            "a wait of 61 seconds rounds up to 2 minutes, got {rounded_up}"
        );
        let unknown = tool_message(&CoreError::RateLimited { retry_after: None });
        assert!(
            !unknown.chars().any(|ch| ch.is_ascii_digit()),
            "an unknown wait names no number, got {unknown}"
        );
    }

    #[test]
    fn a_refusal_and_a_lost_connection_are_different_tool_errors() {
        let refused = tool_message(&CoreError::Refused);
        let lost = tool_message(&CoreError::Network);
        assert_ne!(
            refused, lost,
            "a refused request needs different advice from a dropped connection"
        );
    }

    #[test]
    fn forbidden_is_a_tool_error_that_does_not_ask_to_reconnect() {
        let MappedError::Tool(message) = map_core_error(&CoreError::Forbidden) else {
            panic!("a refused change is a tool error the model can read");
        };
        assert!(
            message.contains("read-only") && !message.contains("login"),
            "the message names the cause and not the password, got {message}"
        );
    }

    #[test]
    fn error_map_hides_server_text() {
        let raw = "NO [ALERT] password=hunter2 imap banner from the server";
        let mapped = map_core_error(&CoreError::Protocol(raw.to_owned()));
        let MappedError::Rpc(data) = mapped else {
            panic!("a protocol failure is an internal error");
        };
        let rendered = format!("{data} {:?}", data.data);
        assert!(
            !rendered.contains("hunter2") && !rendered.contains("imap banner"),
            "raw server text leaked into the MCP error: {rendered}"
        );
        assert_eq!(
            data.code,
            ErrorCode::INTERNAL_ERROR,
            "a protocol failure is an internal error, got {}",
            data.code.0
        );
    }
}
