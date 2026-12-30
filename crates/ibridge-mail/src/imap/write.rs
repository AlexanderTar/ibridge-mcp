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

use super::mailbox::{lease_with_role_path, resolve_listed};
use super::pool::{Connect, ImapPool, Lease, done_status, map_command};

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
        let lease = match within(deadline, CopyStep::Connection, self.checkout()).await {
            Ok(lease) => lease,
            Err(failure) => return SentCopy::NotSaved(failure),
        };
        let lookup = lease_with_role_path(lease, MailboxRole::Sent);
        let (mut lease, path) = match within(deadline, CopyStep::MailboxLookup, lookup).await {
            Ok(found) => found,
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

    /// Moves every message of `ids` into `destination` with one `UID MOVE`.
    ///
    /// All ids must name the same mailbox generation. An id whose message is gone is skipped,
    /// as the server does. There is no copy-and-delete fallback, so a refusal never deletes
    /// or duplicates a message. RFC 6851 lets a server fail partway through a set, so some
    /// messages may have moved before a refusal; each one is whole, in one mailbox or the other.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidInput`] when `ids` is empty or mixes mailboxes,
    /// [`CoreError::NotFound`] when the mailbox generation does not match,
    /// [`CoreError::MailboxNotFound`] when no mailbox fits the destination,
    /// [`CoreError::Refused`] when the server refuses the move, and [`CoreError::Network`]
    /// when its answer was lost or unreadable, so what moved is unknown.
    pub(crate) async fn move_uids(
        &self,
        ids: &[MessageId],
        destination: &MailboxPath,
    ) -> Result<(), CoreError> {
        let (first, set) = uid_set(ids)?;
        let mut lease = self.checkout().await?;
        let moved = move_set_on(&mut lease, first, &set, destination).await;
        lease.settle(moved)
    }

    /// Moves every message of `ids` to the mailbox with `role`. See [`Self::move_uids`].
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] when no mailbox has `role`.
    pub(crate) async fn move_uids_to_role(
        &self,
        ids: &[MessageId],
        role: MailboxRole,
    ) -> Result<(), CoreError> {
        let destination = path_for_role(self, role).await?;
        self.move_uids(ids, &destination).await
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
    let lease = pool.checkout().await?;
    let (lease, path) = lease_with_role_path(lease, role).await?;
    lease.settle(Ok(path))
}

async fn append_on<C: Connect>(
    lease: &mut Lease<'_, C>,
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

/// The first id and all of them as an IMAP uid list. Every id must be from the same mailbox
/// generation.
fn uid_set(ids: &[MessageId]) -> Result<(&MessageId, String), CoreError> {
    let first = ids
        .first()
        .ok_or_else(|| CoreError::InvalidInput("no messages to move".to_owned()))?;
    if ids
        .iter()
        .any(|id| id.mailbox != first.mailbox || id.validity != first.validity)
    {
        return Err(CoreError::InvalidInput(
            "messages to move together must be in one mailbox; search each mailbox again and make one call per mailbox".to_owned(),
        ));
    }
    let uids: Vec<String> = ids.iter().map(|id| id.uid.get().to_string()).collect();
    Ok((first, uids.join(",")))
}

async fn move_set_on<C: Connect>(
    lease: &mut Lease<'_, C>,
    first: &MessageId,
    set: &str,
    destination: &MailboxPath,
) -> Result<(), CoreError> {
    let Some(session) = lease.session_mut() else {
        return Err(CoreError::Network);
    };
    select_mailbox(session, first).await?;
    match transfer_set(lease, set, destination).await {
        Err(CoreError::Refused) => {
            let resolved = resolve_refused(lease, destination).await?;
            transfer_set(lease, set, &resolved).await
        }
        other => other,
    }
}

/// One `UID MOVE` of a uid list, with no fallback.
async fn transfer_set<C: Connect>(
    lease: &mut Lease<'_, C>,
    set: &str,
    destination: &MailboxPath,
) -> Result<(), CoreError> {
    let dest = quote_mailbox(destination.as_str())?;
    let reply = lease.run(&format!("UID MOVE {set} {dest}"), |_| {}).await?;
    // The tagged completion was never read, so nobody knows which messages moved.
    if reply.unparsed {
        return Err(CoreError::Network);
    }
    Ok(())
}

async fn move_on<C: Connect>(
    lease: &mut Lease<'_, C>,
    id: &MessageId,
    destination: &MailboxPath,
) -> Result<(), CoreError> {
    let Some(session) = lease.session_mut() else {
        return Err(CoreError::Network);
    };
    select_mailbox(session, id).await?;
    let uid = id.uid.get();
    match transfer(lease, uid, destination).await {
        Err(CoreError::Refused) => {
            let resolved = resolve_refused(lease, destination).await?;
            transfer(lease, uid, &resolved).await
        }
        other => other,
    }
}

/// The mailbox the caller meant by a `destination` the server refused. When the account has a
/// mailbox of exactly that name, the refusal was about something else and stands.
async fn resolve_refused<C: Connect>(
    lease: &mut Lease<'_, C>,
    destination: &MailboxPath,
) -> Result<MailboxPath, CoreError> {
    let resolved = resolve_listed(lease, destination.as_str()).await?;
    if resolved == *destination {
        return Err(CoreError::Refused);
    }
    Ok(resolved)
}

/// `UID MOVE`, or when that is refused `UID COPY`, `UID STORE` of `\Deleted` and `UID EXPUNGE`.
/// A refusal of both the move and the copy leaves the message where it was.
async fn transfer<C: Connect>(
    lease: &mut Lease<'_, C>,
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
    lease: &mut Lease<'_, C>,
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
