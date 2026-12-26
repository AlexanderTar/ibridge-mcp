// SPDX-License-Identifier: Apache-2.0

//! Mailbox listing.

use async_imap::error::Error as ImapError;
use async_imap::imap_proto::{MailboxDatum, Response};
use async_imap::types::NameAttribute;
use ibridge_core::{CoreError, Mailbox, MailboxPath, MailboxRole};

use super::pool::{Connect, ImapPool, Lease, map_command};

/// One mailbox, including whether its role came from a SPECIAL-USE attribute.
pub(crate) struct ListedMailbox {
    pub(crate) path: MailboxPath,
    pub(crate) role: MailboxRole,
    /// `true` when [`role`](Self::role) came from a SPECIAL-USE attribute.
    pub(crate) special_use: bool,
    pub(crate) total: u32,
    pub(crate) unread: u32,
}

impl<C: Connect> ImapPool<C> {
    /// Lists mailboxes and maps SPECIAL-USE attributes to roles.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError`] when the list cannot be read.
    pub async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
        let listed = self.listed().await?;
        Ok(listed
            .into_iter()
            .map(|item| Mailbox {
                path: item.path,
                role: item.role,
                total: item.total,
                unread: item.unread,
            })
            .collect())
    }

    pub(crate) async fn listed(&self) -> Result<Vec<ListedMailbox>, CoreError> {
        let mut lease = self.checkout().await?;
        let listed = list_with(&mut lease).await;
        lease.settle(listed)
    }
}

/// The mailbox with `role`. A SPECIAL-USE mailbox wins over a user folder that only shares
/// the name.
fn with_role(mailboxes: &[ListedMailbox], role: MailboxRole) -> Option<&ListedMailbox> {
    mailboxes
        .iter()
        .find(|mailbox| mailbox.role == role && mailbox.special_use)
        .or_else(|| mailboxes.iter().find(|mailbox| mailbox.role == role))
}

/// The path of the mailbox with `role`, from one `LIST` on `lease`: the counts that a
/// `STATUS` per mailbox reads say nothing about roles. Hands the lease back for the next
/// command, or settles it with the failure.
///
/// # Errors
///
/// Returns [`CoreError::NotFound`] when no mailbox has `role`, and the listing's own error
/// when it fails.
pub(super) async fn lease_with_role_path<C: Connect>(
    mut lease: Lease<'_, C>,
    role: MailboxRole,
) -> Result<(Lease<'_, C>, MailboxPath), CoreError> {
    let found = list_paths(&mut lease).await.and_then(|mailboxes| {
        with_role(&mailboxes, role)
            .map(|mailbox| mailbox.path.clone())
            .ok_or(CoreError::NotFound)
    });
    match found {
        Ok(path) => Ok((lease, path)),
        Err(error) => lease.settle(Err(error)),
    }
}

/// The role a well-known nickname stands for, in any case: what callers write for
/// iCloud's `Sent Messages`, `Deleted Messages` and the rest.
fn nickname_role(name: &str) -> Option<MailboxRole> {
    let role = match name.trim().to_ascii_lowercase().as_str() {
        "inbox" => MailboxRole::Inbox,
        "sent" | "sent items" | "sent mail" | "sent messages" => MailboxRole::Sent,
        "trash" | "bin" | "deleted" | "deleted items" | "deleted messages" => MailboxRole::Trash,
        "junk" | "junk mail" | "junk e-mail" | "spam" => MailboxRole::Junk,
        "drafts" | "draft" => MailboxRole::Drafts,
        "archive" | "archives" => MailboxRole::Archive,
        "notes" => MailboxRole::Notes,
        _ => return None,
    };
    Some(role)
}

/// The mailbox a caller's `name` means: the exact path, else the one path that differs only
/// by case, else the mailbox with the role a nickname stands for.
fn resolve(name: &str, mailboxes: &[ListedMailbox]) -> Option<MailboxPath> {
    if let Some(exact) = mailboxes
        .iter()
        .find(|mailbox| mailbox.path.as_str() == name)
    {
        return Some(exact.path.clone());
    }
    let mut same_letters = mailboxes
        .iter()
        .filter(|mailbox| mailbox.path.as_str().eq_ignore_ascii_case(name));
    if let (Some(only), None) = (same_letters.next(), same_letters.next()) {
        return Some(only.path.clone());
    }
    let role = nickname_role(name)?;
    with_role(mailboxes, role).map(|mailbox| mailbox.path.clone())
}

/// Lists the account's mailbox paths on `lease` (no STATUS, so no per-mailbox round trips)
/// and resolves `name` among them.
///
/// # Errors
///
/// Returns [`CoreError::MailboxNotFound`] with the real paths when nothing fits, and the
/// listing's own error when it fails.
pub(super) async fn resolve_listed<C: Connect>(
    lease: &mut Lease<'_, C>,
    name: &str,
) -> Result<MailboxPath, CoreError> {
    let mailboxes = list_paths(lease).await?;
    resolve(name, &mailboxes).ok_or_else(|| CoreError::MailboxNotFound {
        available: mailboxes.into_iter().map(|mailbox| mailbox.path).collect(),
    })
}

/// Selects the mailbox called `name`. A clean refusal means the account has no mailbox of
/// exactly that name, so the account's list decides which one the caller meant, and that one
/// is selected. Returns the selection and the path that was selected.
///
/// # Errors
///
/// Returns [`CoreError::MailboxNotFound`] when no mailbox fits `name`.
pub(super) async fn select_resolving<C: Connect>(
    lease: &mut Lease<'_, C>,
    name: &MailboxPath,
) -> Result<(async_imap::types::Mailbox, MailboxPath), CoreError> {
    let Some(session) = lease.session_mut() else {
        return Err(CoreError::Network);
    };
    let refused = match session.select(name.as_str()).await {
        Ok(selected) => return Ok((selected, name.clone())),
        Err(error) => error,
    };
    let mapped = map_command(&refused);
    if !matches!(refused, ImapError::No(_) | ImapError::Bad(_))
        || matches!(mapped, CoreError::RateLimited { .. })
    {
        return Err(mapped);
    }
    let resolved = resolve_listed(lease, name.as_str()).await?;
    if resolved == *name {
        // The mailbox exists, so the refusal was about something else.
        return Err(mapped);
    }
    let Some(session) = lease.session_mut() else {
        return Err(CoreError::Network);
    };
    let selected = session
        .select(resolved.as_str())
        .await
        .map_err(|error| map_command(&error))?;
    Ok((selected, resolved))
}

/// One LIST: every selectable mailbox with its role, counts left at zero.
async fn list_paths<C: Connect>(lease: &mut Lease<'_, C>) -> Result<Vec<ListedMailbox>, CoreError> {
    let mut found = Vec::new();
    let reply = lease
        .run("LIST \"\" *", |response| {
            let Response::MailboxData(MailboxDatum::List(data)) = response else {
                return;
            };
            if unselectable(&data.name_attributes) {
                return;
            }
            let Ok(path) = MailboxPath::try_from(data.name.as_ref()) else {
                return;
            };
            let (role, special_use) = role_of(data.name.as_ref(), &data.name_attributes);
            found.push(ListedMailbox {
                path,
                role,
                special_use,
                total: 0,
                unread: 0,
            });
        })
        .await?;
    if reply.unparsed {
        return Err(CoreError::Protocol("imap command failed".to_owned()));
    }
    Ok(found)
}

/// LIST plus a STATUS per mailbox for its counts.
async fn list_with<C: Connect>(lease: &mut Lease<'_, C>) -> Result<Vec<ListedMailbox>, CoreError> {
    let mut mailboxes = list_paths(lease).await?;
    for mailbox in &mut mailboxes {
        let Some(session) = lease.session_mut() else {
            return Err(CoreError::Network);
        };
        match session
            .status(mailbox.path.as_str(), "(MESSAGES UNSEEN)")
            .await
        {
            Ok(status) => {
                mailbox.total = status.exists;
                mailbox.unread = status.unseen.unwrap_or(0);
            }
            Err(error) => {
                let mapped = map_command(&error);
                // A refusal for one folder leaves it empty. A dead stream or a rate
                // limit fails the listing, so the pool drops the session.
                if matches!(mapped, CoreError::RateLimited { .. } | CoreError::Network) {
                    return Err(mapped);
                }
            }
        }
    }
    Ok(mailboxes)
}

fn unselectable(attributes: &[NameAttribute<'_>]) -> bool {
    attributes.iter().any(|attribute| match attribute {
        NameAttribute::NoSelect => true,
        NameAttribute::Extension(name) => name.eq_ignore_ascii_case("\\NonExistent"),
        _ => false,
    })
}

/// `\Sent` and the other RFC 6154 attributes win. Without those attributes,
/// iCloud's folder names and the short names `GreenMail` uses (`Sent`, `Trash`,
/// `Drafts`, `Junk`, `Archive`) still map. `Notes` has no special-use attribute.
/// `INBOX` is always inbox.
/// The bool is `true` when the role came from a SPECIAL-USE attribute.
fn role_of(name: &str, attributes: &[NameAttribute<'_>]) -> (MailboxRole, bool) {
    for attribute in attributes {
        let role = match attribute {
            NameAttribute::Archive => Some(MailboxRole::Archive),
            NameAttribute::Drafts => Some(MailboxRole::Drafts),
            NameAttribute::Junk => Some(MailboxRole::Junk),
            NameAttribute::Sent => Some(MailboxRole::Sent),
            NameAttribute::Trash => Some(MailboxRole::Trash),
            _ => None,
        };
        if let Some(role) = role {
            return (role, true);
        }
    }
    let role = if name.eq_ignore_ascii_case("INBOX") {
        MailboxRole::Inbox
    } else if name.eq_ignore_ascii_case("Notes") {
        MailboxRole::Notes
    } else if name.eq_ignore_ascii_case("Sent") || name.eq_ignore_ascii_case("Sent Messages") {
        MailboxRole::Sent
    } else if name.eq_ignore_ascii_case("Trash") || name.eq_ignore_ascii_case("Deleted Messages") {
        MailboxRole::Trash
    } else if name.eq_ignore_ascii_case("Drafts") {
        MailboxRole::Drafts
    } else if name.eq_ignore_ascii_case("Junk") {
        MailboxRole::Junk
    } else if name.eq_ignore_ascii_case("Archive") {
        MailboxRole::Archive
    } else {
        MailboxRole::Other
    };
    (role, false)
}

#[cfg(test)]
mod tests {
    use ibridge_core::{MailboxPath, MailboxRole};
    use ibridge_testkit::imap_fake::FakeScript;

    use super::super::support::{pool, replay_pool};
    use super::{ListedMailbox, resolve};

    #[tokio::test]
    async fn list_mailboxes_maps_special_use() {
        let (_fake, pooled) = pool(FakeScript::default());
        let boxes = pooled.list_mailboxes().await.expect("mailboxes");
        let role = |name: &str| {
            boxes
                .iter()
                .find(|mailbox| mailbox.path.as_str() == name)
                .map(|mailbox| mailbox.role)
        };
        assert_eq!(role("INBOX"), Some(MailboxRole::Inbox), "got {boxes:?}");
        assert_eq!(role("Sent Messages"), Some(MailboxRole::Sent));
        assert_eq!(role("Deleted Messages"), Some(MailboxRole::Trash));
        assert_eq!(role("Junk"), Some(MailboxRole::Junk));
        assert_eq!(role("Drafts"), Some(MailboxRole::Drafts));
        assert_eq!(role("Archive"), Some(MailboxRole::Archive));
        assert_eq!(role("Notes"), Some(MailboxRole::Notes));
        let sent = boxes
            .iter()
            .find(|mailbox| mailbox.path.as_str() == "Sent Messages")
            .expect("sent");
        assert_eq!(sent.total, 4, "STATUS MESSAGES");
        assert_eq!(sent.unread, 2, "STATUS UNSEEN");
    }

    #[tokio::test]
    async fn list_skips_unselectable_and_a_bad_path() {
        let (_fake, pooled) = pool(FakeScript {
            list_noselect: true,
            ..FakeScript::default()
        });
        let boxes = pooled
            .list_mailboxes()
            .await
            .expect("the list still succeeds");
        let names: Vec<&str> = boxes.iter().map(|mailbox| mailbox.path.as_str()).collect();
        assert!(
            names.contains(&"INBOX"),
            "selectable mailboxes remain, got {names:?}"
        );
        assert!(
            !names.contains(&"All Mail")
                && !names.contains(&"Ghost")
                && !names.contains(&"http://evil"),
            "unselectable rows and a path that is not a mailbox id are skipped, got {names:?}"
        );
    }

    #[tokio::test]
    async fn list_keeps_a_mailbox_when_its_status_fails() {
        let (_fake, pooled) = pool(FakeScript {
            fail_status: true,
            ..FakeScript::default()
        });
        let boxes = pooled
            .list_mailboxes()
            .await
            .expect("one STATUS failure does not fail the list");
        let notes = boxes
            .iter()
            .find(|mailbox| mailbox.path.as_str() == "Notes")
            .expect("Notes is still listed");
        assert_eq!(notes.total, 0, "a failed STATUS leaves the counts unknown");
        assert_eq!(notes.unread, 0);
        assert!(
            boxes.iter().any(|mailbox| mailbox.path.as_str() == "INBOX"),
            "the other mailboxes are still returned"
        );
    }

    fn listed(path: &str, role: MailboxRole) -> ListedMailbox {
        ListedMailbox {
            path: MailboxPath::try_from(path).expect("path"),
            role,
            special_use: false,
            total: 0,
            unread: 0,
        }
    }

    #[test]
    fn resolve_matches_a_path_by_case_only_when_one_path_fits() {
        let account = [
            listed("INBOX", MailboxRole::Inbox),
            listed("Receipts", MailboxRole::Other),
            listed("Travel", MailboxRole::Other),
            listed("travel", MailboxRole::Other),
        ];
        let resolved = |name: &str| resolve(name, &account).map(|path| path.as_str().to_owned());
        assert_eq!(resolved("Receipts").as_deref(), Some("Receipts"), "exact");
        assert_eq!(
            resolved("receipts").as_deref(),
            Some("Receipts"),
            "the one path that differs only by case"
        );
        assert_eq!(resolved("RECEIPTS").as_deref(), Some("Receipts"));
        assert_eq!(resolved("Travel").as_deref(), Some("Travel"), "exact wins");
        assert_eq!(resolved("travel").as_deref(), Some("travel"), "exact wins");
        assert_eq!(
            resolved("TRAVEL"),
            None,
            "two paths differ only by case, so no guess"
        );
        assert_eq!(resolved("Invoices"), None, "no such mailbox");
    }

    #[tokio::test]
    async fn fixture_icloud_list_special_use() {
        let listed = replay_pool().listed().await.expect("recorded LIST");
        let found = |name: &str| {
            listed
                .iter()
                .find(|item| item.path.as_str() == name)
                .map(|item| (item.role, item.special_use))
        };
        assert_eq!(found("INBOX"), Some((MailboxRole::Inbox, false)));
        assert_eq!(
            found("Sent Messages"),
            Some((MailboxRole::Sent, true)),
            "real iCloud marks Sent with the SPECIAL-USE attribute"
        );
        assert_eq!(
            found("Deleted Messages"),
            Some((MailboxRole::Trash, true)),
            "real iCloud marks Trash with the SPECIAL-USE attribute"
        );
        let others = listed
            .iter()
            .filter(|item| item.path.as_str().starts_with("Folder-"))
            .collect::<Vec<_>>();
        assert!(!others.is_empty(), "the recording holds user folders");
        assert!(
            others
                .iter()
                .all(|item| item.role == MailboxRole::Other && !item.special_use),
            "user folders carry no role"
        );
    }
}
