// SPDX-License-Identifier: Apache-2.0

//! Append a message, then move and flags.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_imap::imap_proto::rfc4315::UidSetMember;
use async_imap::imap_proto::{RequestId, Response, ResponseCode};
use ibridge_core::{
    CopyFailure, CopyStep, CoreError, FlagChange, MailboxPath, MailboxRole, MessageId, SentCopy,
    Uid, UidValidity,
};
use tokio::io::AsyncWriteExt;
use tokio::time::{Instant, timeout_at};

use super::mailbox::{list_with, resolve_listed, with_role};
use super::pool::{Connect, ImapPool, done_status, map_command};

impl<C: Connect> ImapPool<C> {
    /// Appends `bytes` to the mailbox with `role`.
    ///
    /// `flags` is an IMAP flag list such as `(\\Draft)`, or none.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] when no mailbox has `role`, and
    /// [`CoreError::Protocol`] when the server does not return `APPENDUID`.
    pub(crate) async fn append(
        &self,
        role: MailboxRole,
        flags: Option<&str>,
        bytes: &[u8],
    ) -> Result<MessageId, CoreError> {
        let path = path_for_role(self, role).await?;
        let mut lease = self.checkout().await?;
        let literal_sent = AtomicBool::new(false);
        let appended = append_on(&mut lease, path.as_str(), flags, bytes, &literal_sent).await;
        lease
            .settle(appended)?
            .ok_or_else(|| CoreError::Protocol("imap command failed".to_owned()))
    }

    /// Saves `bytes` in the Sent mailbox, giving up after `limit`, and says what became of
    /// the copy.
    ///
    /// There is one `APPEND` at most: a second one could save a second copy.
    pub(crate) async fn save_sent(&self, bytes: &[u8], limit: Duration) -> SentCopy {
        let deadline = Instant::now() + limit;
        let path = match self.sent_path(deadline).await {
            Ok(path) => path,
            Err(failure) => return SentCopy::NotSaved(failure),
        };
        let mut lease = match within(deadline, CopyStep::Connection, self.checkout()).await {
            Ok(lease) => lease,
            Err(failure) => return SentCopy::NotSaved(failure),
        };
        // Set before the first byte of the literal. From then on only the server's answer says
        // whether it kept the message, and a future dropped at the deadline cannot say.
        let literal_sent = AtomicBool::new(false);
        let append = append_on(&mut lease, path.as_str(), None, bytes, &literal_sent);
        // Returning on the deadline drops the lease, and a dropped lease is never reused: a
        // timed-out command leaves the stream in the middle of a reply.
        let appended = timeout_at(deadline, append).await;
        let (kind, answered) = match appended.map(|appended| lease.settle(appended)) {
            Ok(Ok(Some(id))) => return SentCopy::Saved(id),
            Ok(Ok(None)) => {
                return SentCopy::SavedWithoutId(CopyFailure {
                    step: CopyStep::Append,
                    kind: "protocol",
                });
            }
            // A tagged `NO` or `BAD` is the server saying it kept nothing.
            Ok(Err(error)) => (
                error.kind(),
                matches!(error, CoreError::Refused | CoreError::RateLimited { .. }),
            ),
            Err(_) => (TIMED_OUT, false),
        };
        let failure = CopyFailure {
            step: CopyStep::Append,
            kind,
        };
        if answered || !literal_sent.load(Ordering::Acquire) {
            SentCopy::NotSaved(failure)
        } else {
            SentCopy::Unknown(failure)
        }
    }

    /// The path of the Sent mailbox, with the connection and the listing timed apart so a
    /// failure names the one that fell short.
    async fn sent_path(&self, deadline: Instant) -> Result<MailboxPath, CopyFailure> {
        let step = CopyStep::MailboxLookup;
        let mut lease = within(deadline, CopyStep::Connection, self.checkout()).await?;
        let listed = timeout_at(deadline, list_with(&mut lease))
            .await
            .map_err(|_| CopyFailure {
                step,
                kind: TIMED_OUT,
            })?;
        let mailboxes = lease.settle(listed).map_err(|error| CopyFailure {
            step,
            kind: error.kind(),
        })?;
        with_role(&mailboxes, MailboxRole::Sent)
            .map(|mailbox| mailbox.path.clone())
            .ok_or_else(|| CopyFailure {
                step,
                kind: CoreError::NotFound.kind(),
            })
    }

    /// Moves `id` into `destination`. `UID MOVE` is tried first. A rejection falls
    /// back to `UID COPY`, `UID STORE` of `\Deleted`, and `UID EXPUNGE` of that uid.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] when the mailbox generation does not match,
    /// [`CoreError::MailboxNotFound`] when no mailbox fits the destination, and
    /// [`CoreError::Refused`] when the copy or the expunge is refused.
    pub(crate) async fn move_uid(
        &self,
        id: &MessageId,
        destination: &MailboxPath,
    ) -> Result<(), CoreError> {
        let mut lease = self.checkout().await?;
        let moved = move_on(&mut lease, id, destination).await;
        lease.settle(moved)
    }

    /// Moves `id` to the mailbox with `role`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] when no mailbox has `role`.
    pub(crate) async fn move_to_role(
        &self,
        id: &MessageId,
        role: MailboxRole,
    ) -> Result<(), CoreError> {
        let destination = path_for_role(self, role).await?;
        self.move_uid(id, &destination).await
    }

    /// Stores `\Seen` and `\Flagged`. `None` leaves a flag unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] when the mailbox generation does not match.
    pub(crate) async fn store_flags(
        &self,
        id: &MessageId,
        flags: &FlagChange,
    ) -> Result<(), CoreError> {
        let mut lease = self.checkout().await?;
        let stored = store_on(&mut lease, id, flags).await;
        lease.settle(stored)
    }
}

/// The failure kind of a step still running at the deadline.
const TIMED_OUT: &str = "timed_out";

/// Runs `work` until `deadline`, naming `step` when it fails or is still running.
async fn within<T>(
    deadline: Instant,
    step: CopyStep,
    work: impl Future<Output = Result<T, CoreError>>,
) -> Result<T, CopyFailure> {
    match timeout_at(deadline, work).await {
        Ok(done) => done.map_err(|error| CopyFailure {
            step,
            kind: error.kind(),
        }),
        Err(_) => Err(CopyFailure {
            step,
            kind: TIMED_OUT,
        }),
    }
}

async fn path_for_role<C: Connect>(
    pool: &ImapPool<C>,
    role: MailboxRole,
) -> Result<MailboxPath, CoreError> {
    let mailboxes = pool.listed().await?;
    with_role(&mailboxes, role)
        .map(|mailbox| mailbox.path.clone())
        .ok_or(CoreError::NotFound)
}

async fn append_on<C: Connect>(
    lease: &mut super::pool::Lease<'_, C>,
    mailbox: &str,
    flags: Option<&str>,
    bytes: &[u8],
    literal_sent: &AtomicBool,
) -> Result<Option<MessageId>, CoreError> {
    let Some(session) = lease.session_mut() else {
        return Err(CoreError::Network);
    };
    let quoted = quote_mailbox(mailbox)?;
    let flag_suffix = flags.map_or(String::new(), |flags| format!(" {flags}"));
    let command = format!("APPEND {quoted}{flag_suffix} {{{}}}", bytes.len());
    let request = session
        .run_command(&command)
        .await
        .map_err(|error| map_command(&error))?;
    read_until_continue(session, &request).await?;
    literal_sent.store(true, Ordering::Release);
    session
        .get_mut()
        .write_all(bytes)
        .await
        .map_err(|_| CoreError::Network)?;
    session
        .get_mut()
        .write_all(b"\r\n")
        .await
        .map_err(|_| CoreError::Network)?;
    session
        .get_mut()
        .flush()
        .await
        .map_err(|_| CoreError::Network)?;
    let ids = read_append_uid(session, &request).await?;
    Ok(ids.and_then(|(validity, uid)| message_id(mailbox, validity, uid).ok()))
}

async fn read_until_continue<S>(
    session: &mut async_imap::Session<S>,
    request: &RequestId,
) -> Result<(), CoreError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    loop {
        match session.read_response().await {
            Ok(Some(response)) => match response.parsed() {
                Response::Continue(_) => return Ok(()),
                Response::Done {
                    tag,
                    status,
                    outcome,
                } if tag == request => return done_status(status, outcome),
                _ => {}
            },
            Ok(None) | Err(_) => return Err(CoreError::Network),
        }
    }
}

async fn read_append_uid<S>(
    session: &mut async_imap::Session<S>,
    request: &RequestId,
) -> Result<Option<(u32, u32)>, CoreError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    loop {
        match session.read_response().await {
            Ok(Some(response)) => {
                if let Response::Done {
                    tag,
                    status,
                    outcome,
                } = response.parsed()
                    && tag == request
                {
                    let ids = append_uid(outcome.code.as_ref());
                    done_status(status, outcome)?;
                    return Ok(ids);
                }
            }
            Ok(None) | Err(_) => return Err(CoreError::Network),
        }
    }
}

fn append_uid(code: Option<&ResponseCode<'_>>) -> Option<(u32, u32)> {
    let ResponseCode::AppendUid(validity, members) = code? else {
        return None;
    };
    let uid = match members.first()? {
        UidSetMember::Uid(uid) => *uid,
        UidSetMember::UidRange(range) => *range.start(),
    };
    Some((*validity, uid))
}

fn message_id(mailbox: &str, validity: u32, uid: u32) -> Result<MessageId, CoreError> {
    let mailbox = MailboxPath::try_from(mailbox)
        .map_err(|_| CoreError::Protocol("imap command failed".to_owned()))?;
    let validity = UidValidity::try_from(validity)
        .map_err(|_| CoreError::Protocol("imap command failed".to_owned()))?;
    let uid =
        Uid::try_from(uid).map_err(|_| CoreError::Protocol("imap command failed".to_owned()))?;
    Ok(MessageId {
        mailbox,
        validity,
        uid,
    })
}

async fn move_on<C: Connect>(
    lease: &mut super::pool::Lease<'_, C>,
    id: &MessageId,
    destination: &MailboxPath,
) -> Result<(), CoreError> {
    let Some(session) = lease.session_mut() else {
        return Err(CoreError::Network);
    };
    select_mailbox(session, id).await?;
    let uid = id.uid.get();
    match transfer(lease, uid, destination).await {
        Err(refused @ CoreError::Refused) => {
            // Neither `UID MOVE` nor `UID COPY` took the destination. When the account has
            // no mailbox of exactly that name, the caller meant another one.
            let resolved = resolve_listed(lease, destination.as_str()).await?;
            if resolved == *destination {
                return Err(refused);
            }
            transfer(lease, uid, &resolved).await
        }
        other => other,
    }
}

/// `UID MOVE`, or when that is refused `UID COPY`, `UID STORE` of `\Deleted` and `UID EXPUNGE`.
/// A refusal of both the move and the copy leaves the message where it was.
async fn transfer<C: Connect>(
    lease: &mut super::pool::Lease<'_, C>,
    uid: u32,
    destination: &MailboxPath,
) -> Result<(), CoreError> {
    let dest = quote_mailbox(destination.as_str())?;
    let moved = lease.run(&format!("UID MOVE {uid} {dest}"), |_| {}).await;
    if moved.is_ok() {
        return Ok(());
    }
    if !matches!(moved, Err(CoreError::Refused)) {
        return moved.map(|_| ());
    }
    lease.run(&format!("UID COPY {uid} {dest}"), |_| {}).await?;
    lease
        .run(
            &format!("UID STORE {uid} +FLAGS.SILENT (\\Deleted)"),
            |_| {},
        )
        .await?;
    lease.run(&format!("UID EXPUNGE {uid}"), |_| {}).await?;
    Ok(())
}

async fn store_on<C: Connect>(
    lease: &mut super::pool::Lease<'_, C>,
    id: &MessageId,
    flags: &FlagChange,
) -> Result<(), CoreError> {
    let ops = flag_ops(*flags);
    if ops.is_empty() {
        return Ok(());
    }
    let Some(session) = lease.session_mut() else {
        return Err(CoreError::Network);
    };
    select_mailbox(session, id).await?;
    let uid = id.uid.get();
    for op in ops {
        lease.run(&format!("UID STORE {uid} {op}"), |_| {}).await?;
    }
    Ok(())
}

async fn select_mailbox<S>(
    session: &mut async_imap::Session<S>,
    id: &MessageId,
) -> Result<(), CoreError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    let selected = session
        .select(id.mailbox.as_str())
        .await
        .map_err(|error| map_command(&error))?;
    if selected.uid_validity != Some(id.validity.get()) {
        return Err(CoreError::NotFound);
    }
    Ok(())
}

fn flag_ops(flags: FlagChange) -> Vec<String> {
    let mut ops = Vec::new();
    push_flag(&mut ops, flags.seen, "\\Seen");
    push_flag(&mut ops, flags.flagged, "\\Flagged");
    ops
}

fn push_flag(ops: &mut Vec<String>, value: Option<bool>, flag: &str) {
    let Some(on) = value else {
        return;
    };
    let verb = if on { "+FLAGS.SILENT" } else { "-FLAGS.SILENT" };
    ops.push(format!("{verb} ({flag})"));
}

fn quote_mailbox(name: &str) -> Result<String, CoreError> {
    if name.bytes().any(|byte| matches!(byte, 0 | b'\r' | b'\n')) {
        return Err(CoreError::InvalidInput(
            "a mailbox name contains a line break".to_owned(),
        ));
    }
    let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{escaped}\""))
}
