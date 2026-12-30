// SPDX-License-Identifier: Apache-2.0

//! Mail backends: the real iCloud session, and the stand-in when mail is off.

use std::sync::Arc;

#[cfg(feature = "mail")]
use ibridge_auth::ServiceCheck;
use ibridge_auth::{AuthError, Credentials, ValidationReport, Validator};
#[cfg(feature = "mail")]
use ibridge_core::Attachment;
use ibridge_core::{
    CoreError, Draft, FlagChange, MailSearch, Mailbox, MessageId, UnsubscribeMethod,
};
use ibridge_server::{MailApi, MailBody, MailDest, MailHitPage, MailPart, SentMail};

/// Mail backend for a build with mail off. Every call says so.
#[cfg(any(not(feature = "mail"), feature = "hosted", test))]
#[derive(Debug)]
pub(crate) struct NoMail;

#[cfg(any(not(feature = "mail"), feature = "hosted", test))]
const OFF: CoreError = CoreError::Unsupported("mail is not enabled in this build");

#[cfg(any(not(feature = "mail"), feature = "hosted", test))]
#[expect(
    clippy::unused_async_trait_impl,
    reason = "the stand-in answers without waiting"
)]
impl MailApi for NoMail {
    async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
        Err(OFF)
    }

    async fn search(&self, _query: &MailSearch) -> Result<MailHitPage, CoreError> {
        Err(OFF)
    }

    async fn get_message(&self, _id: &MessageId, _offset: usize) -> Result<MailBody, CoreError> {
        Err(OFF)
    }

    async fn get_attachment(
        &self,
        _id: &MessageId,
        _part: &str,
        _offset: usize,
        _read: ibridge_core::AttachmentRead,
    ) -> Result<MailPart, CoreError> {
        Err(OFF)
    }

    async fn create_draft(&self, _draft: &Draft) -> Result<MessageId, CoreError> {
        Err(OFF)
    }

    async fn send(&self, _draft: &Draft) -> Result<SentMail, CoreError> {
        Err(OFF)
    }

    async fn move_message(
        &self,
        _id: &MessageId,
        _destination: &MailDest,
    ) -> Result<(), CoreError> {
        Err(OFF)
    }

    async fn set_flags(&self, _id: &MessageId, _flags: &FlagChange) -> Result<(), CoreError> {
        Err(OFF)
    }
}

/// The mail backend `serve` runs with.
#[cfg(feature = "mail")]
pub(crate) type Backend = SessionMail<ibridge_mail::IcloudConnect>;
/// The mail backend `serve` runs with.
#[cfg(not(feature = "mail"))]
pub(crate) type Backend = NoMail;

/// Builds the mail backend for `credentials`. No connection is opened yet.
///
/// # Errors
///
/// Returns an error when the system has no root certificates to check iCloud with.
#[cfg(feature = "mail")]
pub(crate) fn backend(credentials: &Credentials) -> anyhow::Result<Arc<Backend>> {
    use ibridge_mail::{IcloudConnect, ImapPool, MailSession, SmtpClient};

    let pool = ImapPool::new(credentials.duplicate(), IcloudConnect::new()?);
    let smtp = SmtpClient::icloud(credentials.duplicate());
    Ok(Arc::new(SessionMail(MailSession::new(pool, smtp))))
}

/// Builds the stand-in mail backend.
///
/// # Errors
///
/// Never fails.
#[cfg(not(feature = "mail"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the mail build can fail, and both builds share one signature"
)]
pub(crate) fn backend(_credentials: &Credentials) -> anyhow::Result<Arc<Backend>> {
    Ok(Arc::new(NoMail))
}

/// Adapts an iCloud mail session to the tool layer.
#[cfg(feature = "mail")]
#[derive(Debug)]
pub(crate) struct SessionMail<C: ibridge_mail::Connect>(ibridge_mail::MailSession<C>);

#[cfg(feature = "mail")]
impl<C: ibridge_mail::Connect + 'static> MailApi for SessionMail<C> {
    async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
        self.0.imap().list_mailboxes().await
    }

    async fn search(&self, query: &MailSearch) -> Result<MailHitPage, CoreError> {
        let page = self.0.imap().search(query).await?;
        Ok(MailHitPage {
            messages: page.messages,
            next_cursor: page.next_cursor,
            warnings: page.warnings,
        })
    }

    async fn get_message(&self, id: &MessageId, offset: usize) -> Result<MailBody, CoreError> {
        let fetched = self.0.imap().get_message(id, offset).await?;
        Ok(MailBody {
            message: fetched.message,
            next_offset: fetched.next_offset,
        })
    }

    async fn get_attachment(
        &self,
        id: &MessageId,
        part: &str,
        offset: usize,
        read: ibridge_core::AttachmentRead,
    ) -> Result<MailPart, CoreError> {
        let fetched = self.0.imap().get_attachment(id, part, offset, read).await?;
        Ok(MailPart {
            attachment: fetched.attachment,
            next_offset: fetched.next_offset,
        })
    }

    async fn get_attachment_bytes(
        &self,
        id: &MessageId,
        part: &str,
    ) -> Result<Attachment, CoreError> {
        self.0.imap().get_attachment_bytes(id, part).await
    }

    async fn create_draft(&self, draft: &Draft) -> Result<MessageId, CoreError> {
        self.0.create_draft(draft).await
    }

    async fn send(&self, draft: &Draft) -> Result<SentMail, CoreError> {
        let sent = self.0.send(draft).await?;
        Ok(SentMail {
            message_id: sent.message_id,
            copy: sent.copy,
        })
    }

    async fn unsubscribe(
        &self,
        id: &MessageId,
        method: Option<UnsubscribeMethod>,
    ) -> Result<ibridge_server::Unsubscribed, CoreError> {
        use ibridge_mail::UnsubscribeOutcome;
        Ok(match self.0.unsubscribe(id, method).await? {
            UnsubscribeOutcome::Emailed(sent) => ibridge_server::Unsubscribed::Emailed(SentMail {
                message_id: sent.message_id,
                copy: sent.copy,
            }),
            UnsubscribeOutcome::OneClicked => ibridge_server::Unsubscribed::OneClicked,
            UnsubscribeOutcome::OneClickFailed {
                failure,
                mailto_offered,
            } => ibridge_server::Unsubscribed::OneClickFailed {
                failure,
                mailto_offered,
            },
            UnsubscribeOutcome::Links(links) => ibridge_server::Unsubscribed::Links(links),
            UnsubscribeOutcome::MethodNotOffered(method) => {
                ibridge_server::Unsubscribed::MethodNotOffered(method)
            }
            _ => ibridge_server::Unsubscribed::NotOffered,
        })
    }

    async fn move_message(&self, id: &MessageId, destination: &MailDest) -> Result<(), CoreError> {
        match destination {
            MailDest::Path(path) => self.0.move_to(id, path).await,
            MailDest::Role(role) => self.0.move_to_role(id, *role).await,
            _ => Err(CoreError::Unsupported("that move destination")),
        }
    }

    async fn move_messages(
        &self,
        ids: &[MessageId],
        destination: &MailDest,
    ) -> Result<(), CoreError> {
        match destination {
            MailDest::Path(path) => self.0.move_many_to(ids, path).await,
            MailDest::Role(role) => self.0.move_many_to_role(ids, *role).await,
            _ => Err(CoreError::Unsupported("that move destination")),
        }
    }

    async fn set_flags(&self, id: &MessageId, flags: &FlagChange) -> Result<(), CoreError> {
        self.0.set_flags(id, flags).await
    }
}

/// Checks the sign-in against what this build can reach.
#[cfg(feature = "mail")]
pub(crate) struct ImapValidator {
    pool: ibridge_mail::ImapPool<ibridge_mail::IcloudConnect>,
}

#[cfg(feature = "mail")]
impl Validator for ImapValidator {
    async fn validate(&self) -> Result<ValidationReport, AuthError> {
        let mail = match self.pool.capabilities().await {
            Ok(_) => ServiceCheck::Ok,
            Err(CoreError::Auth) => ServiceCheck::Failed {
                reason: "iCloud Mail rejected the address or app-specific password; use your primary iCloud address and an app-specific password".to_owned(),
            },
            Err(CoreError::RateLimited { .. }) => ServiceCheck::Unreachable {
                reason: "iCloud Mail is limiting sign-ins; wait a few minutes and try again"
                    .to_owned(),
            },
            Err(_) => ServiceCheck::Unreachable {
                reason: "iCloud Mail could not be reached".to_owned(),
            },
        };
        // The DAV validator answers for calendar and contacts.
        Ok(ValidationReport {
            mail,
            calendar: ServiceCheck::Failed {
                reason: "calendar is not checked over IMAP".to_owned(),
            },
            contacts: ServiceCheck::Failed {
                reason: "contacts are not checked over IMAP".to_owned(),
            },
        })
    }
}

/// The mail half of the sign-in check.
///
/// # Errors
///
/// Returns an error when the system has no root certificates to check iCloud with.
#[cfg(feature = "mail")]
pub(crate) fn imap_validator(credentials: &Credentials) -> anyhow::Result<ImapValidator> {
    Ok(ImapValidator {
        pool: ibridge_mail::ImapPool::new(
            credentials.duplicate(),
            ibridge_mail::IcloudConnect::new()?,
        ),
    })
}

#[cfg(all(test, feature = "mail"))]
mod tests {
    use std::io;

    use ibridge_auth::Credentials;
    use ibridge_core::{AppleId, MailboxPath, MailboxRole, MessageId, Uid, UidValidity};
    use ibridge_mail::{Connect, ImapPool, MailSession, SmtpClient};
    use ibridge_server::{MailApi, MailDest};
    use ibridge_testkit::imap_fake::{FakeImap, FakeScript};
    use tokio::io::DuplexStream;

    use super::SessionMail;

    struct FakeConnect(FakeImap);

    impl Connect for FakeConnect {
        type Stream = DuplexStream;

        fn connect(&self) -> impl Future<Output = io::Result<Self::Stream>> + Send {
            std::future::ready(Ok(self.0.connect()))
        }
    }

    #[tokio::test]
    async fn local_backend_moves_several_messages_in_one_command() {
        let fake = FakeImap::spawn(FakeScript::default());
        let credentials = Credentials::new(
            AppleId::try_from("ada@icloud.com").expect("apple id"),
            "test-secret",
        );
        let mail = SessionMail(MailSession::new(
            ImapPool::new(credentials.duplicate(), FakeConnect(fake.clone())),
            SmtpClient::icloud(credentials),
        ));
        let ids = [4, 2].map(|uid| MessageId {
            mailbox: MailboxPath::try_from("INBOX").expect("inbox"),
            validity: UidValidity::try_from(1).expect("validity"),
            uid: Uid::try_from(uid).expect("uid"),
        });
        let archive = MailboxPath::try_from("Archive").expect("archive");
        for (destination, reached) in [
            (MailDest::Role(MailboxRole::Trash), "Deleted Messages"),
            (MailDest::Path(archive), "Archive"),
        ] {
            mail.move_messages(&ids, &destination)
                .await
                .expect("the local server moves them");
            let moves: Vec<_> = fake
                .lines()
                .into_iter()
                .filter(|line| line.contains("UID MOVE") && line.contains(reached))
                .collect();
            assert!(
                matches!(&moves[..], [one] if one.contains("4,2")),
                "one command moves both to {reached}, got {moves:?}"
            );
        }
    }
}
