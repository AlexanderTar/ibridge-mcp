// SPDX-License-Identifier: Apache-2.0

//! Errors from parsing domain values and from provider calls.

use std::time::Duration;

use crate::mail::MailboxPath;

/// A domain value failed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ParseError {
    /// The address is not a primary `@icloud.com`, `@me.com` or `@mac.com` address.
    #[error(
        "use the primary iCloud address (@icloud.com, @me.com or @mac.com), not a custom domain"
    )]
    AppleId,
    /// The mailbox path is empty, a URL, or contains a control character.
    #[error("mailbox path is empty, a URL, or contains a control character")]
    MailboxPath,
    /// An IMAP UID or UIDVALIDITY was zero.
    #[error("uid must be a non-zero IMAP identifier")]
    Uid,
    /// The path is a URL, absolute, or walks out of the collection with `..`.
    #[error("resource path must be relative to the collection, with no URL and no .. segment")]
    ResourcePath,
    /// The `ETag` is empty or contains a control character.
    #[error("etag is empty or contains a control character")]
    ETag,
}

/// An opaque id could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum IdError {
    /// The token is not a versioned, length-prefixed id, or its payload is not allowed.
    #[error("id could not be decoded")]
    Decode,
}

/// Failure from a mail, calendar, reminders or contacts provider.
///
/// [`Display`] never includes protocol detail. Callers must not put a secret in
/// any variant. [`CoreError::protocol_detail`] is the only way to read a protocol
/// string, and it is for diagnostics after the caller has checked it is safe.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CoreError {
    /// The service rejected the credentials.
    #[error("authentication failed")]
    Auth,
    /// The network failed before a protocol result arrived.
    #[error("network error")]
    Network,
    /// The server answered a command with a clean tagged `NO` or `BAD`: it understood the
    /// request and refused it. The server's own text is dropped, because it can carry mail
    /// data.
    #[error("refused by the server")]
    Refused,
    /// A protocol failure. The string is not part of [`Display`].
    #[error("protocol error")]
    Protocol(String),
    /// The mailbox, message or resource does not exist.
    #[error("not found")]
    NotFound,
    /// No mailbox has the name the caller gave, and none of the known nicknames fits it.
    ///
    /// `available` is every mailbox path the account has, so the caller can pick one.
    #[error("mailbox not found")]
    MailboxNotFound {
        /// The account's mailbox paths.
        available: Vec<MailboxPath>,
    },
    /// A conditional write lost a race with another client.
    #[error("conflict")]
    Conflict,
    /// The service refused a change the signed-in account may not make.
    ///
    /// For example a write to a read-only shared calendar. The password was accepted, so
    /// this is not [`CoreError::Auth`].
    #[error("forbidden")]
    Forbidden,
    /// The service asked us to slow down.
    #[error("rate limited")]
    RateLimited {
        /// When the caller may retry. `None` when the server did not say.
        retry_after: Option<Duration>,
    },
    /// A send failed before the message was handed to the server (connect, greeting,
    /// STARTTLS, EHLO, `AUTH`, `MAIL FROM`, `RCPT TO` or the `DATA` command), or the server
    /// refused it. Nothing was sent, so a retry cannot send it twice.
    #[error("message not sent")]
    SendNotSent,
    /// The mail server cannot take this message as written: it lacks an extension the
    /// message needs (`SMTPUTF8` for a non-ASCII address, `8BITMIME` for 8-bit text). Nothing
    /// was sent, and sending the same message again fails the same way.
    #[error("message not accepted by the server")]
    SendUnsupported,
    /// The connection dropped after the message body went out and before the server
    /// answered. The message may have been delivered, so a retry could send it twice.
    #[error("send unconfirmed")]
    SendUnconfirmed,
    /// The service cannot do this operation.
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
    /// The host is not on the iCloud allowlist.
    #[error("host not allowed")]
    HostNotAllowed,
    /// An event operation named a reminders list, which holds no events.
    #[error("this is a reminders list, not a calendar")]
    NotACalendar,
    /// A tool or caller passed a value the provider cannot use.
    ///
    /// The string is a safe message for the user, never a secret or raw server text.
    #[error("{0}")]
    InvalidInput(String),
}

impl CoreError {
    /// A short, fixed name for the kind of failure, for logs and metrics.
    ///
    /// It never carries the message, the protocol detail or a retry time, so it is safe
    /// to log.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Network => "network",
            Self::Refused => "refused",
            Self::Protocol(_) => "protocol",
            Self::NotFound => "not_found",
            Self::MailboxNotFound { .. } => "mailbox_not_found",
            Self::Conflict => "conflict",
            Self::Forbidden => "forbidden",
            Self::RateLimited { .. } => "rate_limited",
            Self::SendNotSent => "send_not_sent",
            Self::SendUnsupported => "send_unsupported",
            Self::SendUnconfirmed => "send_unconfirmed",
            Self::Unsupported(_) => "unsupported",
            Self::HostNotAllowed => "host_not_allowed",
            Self::NotACalendar => "not_a_calendar",
            Self::InvalidInput(_) => "invalid_input",
        }
    }

    /// Protocol detail, when this is [`CoreError::Protocol`].
    ///
    /// This is not included in [`Display`].
    #[must_use]
    pub fn protocol_detail(&self) -> Option<&str> {
        match self {
            Self::Protocol(detail) => Some(detail),
            _ => None,
        }
    }
}
