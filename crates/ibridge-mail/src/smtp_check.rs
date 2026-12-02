// SPDX-License-Identifier: Apache-2.0

//! A credential-free check that a host can reach iCloud SMTP.
//!
//! It connects, upgrades to TLS with the certificate checked, says `EHLO` and quits. It
//! never sends `AUTH`, so it needs no account and cannot lock one.

use std::error::Error as _;
use std::io::ErrorKind;
use std::time::Duration;

use lettre::transport::smtp::client::{AsyncSmtpConnection, Certificate, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use tokio::net::TcpStream;

/// Why the check failed. The names are stable: operators grep for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SmtpCheckFailure {
    /// The server's port refused the connection, which is what a closed port looks like.
    #[error("connect_refused")]
    ConnectRefused,
    /// No answer to the connection, or to a later step, within the time allowed. A host
    /// that silently drops outbound SMTP looks like this.
    #[error("timed_out")]
    TimedOut,
    /// The connection could not be made for another reason, such as no route or no DNS.
    #[error("connect_failed")]
    ConnectFailed,
    /// The server accepted the connection but gave no usable greeting or `EHLO` answer.
    #[error("greeting")]
    Greeting,
    /// The server does not offer STARTTLS.
    #[error("starttls_unsupported")]
    StartTlsUnsupported,
    /// The server refused the `STARTTLS` command.
    #[error("starttls")]
    StartTls,
    /// The TLS handshake failed, for example because the certificate is not trusted or is for
    /// another host.
    #[error("tls")]
    Tls,
}

/// What to check. [`SmtpCheck::icloud`] is the one production uses.
#[derive(Debug, Clone)]
pub struct SmtpCheck {
    host: String,
    port: u16,
    tls_name: String,
    root: Option<Vec<u8>>,
    deadline: Duration,
}

impl SmtpCheck {
    /// `smtp.mail.me.com:587`, with the certificate checked against the system roots.
    #[must_use]
    pub fn icloud() -> Self {
        Self {
            host: "smtp.mail.me.com".to_owned(),
            port: 587,
            tls_name: "smtp.mail.me.com".to_owned(),
            root: None,
            deadline: Duration::from_secs(20),
        }
    }

    /// A loopback server whose certificate is for `tls_name` and signed by `root_der`.
    #[cfg(any(test, feature = "test-hosts"))]
    #[must_use]
    pub fn loopback(port: u16, tls_name: &str, root_der: Vec<u8>) -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port,
            tls_name: tls_name.to_owned(),
            root: Some(root_der),
            deadline: Duration::from_secs(5),
        }
    }

    /// Gives up after `deadline`.
    #[cfg(any(test, feature = "test-hosts"))]
    #[must_use]
    pub const fn deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Runs the check.
    ///
    /// # Errors
    ///
    /// Returns the [`SmtpCheckFailure`] naming the first step that failed.
    pub async fn run(&self) -> Result<(), SmtpCheckFailure> {
        tokio::time::timeout(self.deadline, self.steps())
            .await
            .unwrap_or(Err(SmtpCheckFailure::TimedOut))
    }

    async fn steps(&self) -> Result<(), SmtpCheckFailure> {
        let stream = TcpStream::connect((self.host.as_str(), self.port))
            .await
            .map_err(|error| match error.kind() {
                ErrorKind::ConnectionRefused => SmtpCheckFailure::ConnectRefused,
                ErrorKind::TimedOut => SmtpCheckFailure::TimedOut,
                _ => SmtpCheckFailure::ConnectFailed,
            })?;
        let hello = ClientId::default();
        let mut connection = AsyncSmtpConnection::connect_with_transport(Box::new(stream), &hello)
            .await
            .map_err(|_| SmtpCheckFailure::Greeting)?;
        if !connection.can_starttls() {
            return Err(SmtpCheckFailure::StartTlsUnsupported);
        }
        let tls = self.tls_parameters()?;
        connection
            .starttls(tls, &hello)
            .await
            .map_err(|error| classify_starttls(&error))?;
        // The server has been heard from over a verified TLS channel. A failed goodbye
        // does not change that.
        let _ = connection.quit().await;
        Ok(())
    }

    fn tls_parameters(&self) -> Result<TlsParameters, SmtpCheckFailure> {
        let mut builder = TlsParameters::builder(self.tls_name.clone());
        if let Some(root) = &self.root {
            let root = Certificate::from_der(root.clone()).map_err(|_| SmtpCheckFailure::Tls)?;
            builder = builder.add_root_certificate(root);
        }
        builder.build_rustls().map_err(|_| SmtpCheckFailure::Tls)
    }
}

/// `STARTTLS` is the command, the handshake, then a second `EHLO`. A reply from the server
/// is the command or the second `EHLO` failing; anything else is the handshake.
fn classify_starttls(error: &lettre::transport::smtp::Error) -> SmtpCheckFailure {
    let from_server = error.is_permanent()
        || error.is_transient()
        || error.is_response()
        || error.is_client()
        || error
            .source()
            .is_some_and(<dyn std::error::Error>::is::<std::io::Error>);
    if from_server {
        SmtpCheckFailure::StartTls
    } else {
        SmtpCheckFailure::Tls
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ibridge_testkit::smtp_fake::{SmtpScript, SmtpStartTlsFake};

    use super::{SmtpCheck, SmtpCheckFailure};

    const NAME: &str = "smtp.test";

    async fn check_against(script: SmtpScript) -> (Result<(), SmtpCheckFailure>, SmtpStartTlsFake) {
        let fake = SmtpStartTlsFake::start(NAME, script).await;
        // The default deadline: a TLS handshake in a debug build can take longer than a
        // short one when the whole workspace's tests run at once.
        let check = SmtpCheck::loopback(fake.port(), NAME, fake.root_der());
        (check.run().await, fake)
    }

    #[tokio::test]
    async fn a_server_with_starttls_and_a_trusted_certificate_passes_without_auth() {
        let (result, fake) = check_against(SmtpScript::StartTls).await;
        result.expect("the check passes");
        let commands = fake.commands();
        let verbs: Vec<&str> = commands
            .iter()
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        assert_eq!(
            verbs,
            ["EHLO", "STARTTLS", "EHLO", "QUIT"],
            "the check says hello, upgrades, says hello again and quits: {commands:?}"
        );
        assert!(
            !commands
                .iter()
                .any(|line| line.to_ascii_uppercase().starts_with("AUTH")),
            "no credentials are ever offered: {commands:?}"
        );
    }

    #[tokio::test]
    async fn a_certificate_from_an_unknown_authority_fails_as_tls() {
        let fake = SmtpStartTlsFake::start(NAME, SmtpScript::StartTls).await;
        let other = SmtpStartTlsFake::start(NAME, SmtpScript::StartTls).await;
        let check = SmtpCheck::loopback(fake.port(), NAME, other.root_der());
        assert_eq!(check.run().await, Err(SmtpCheckFailure::Tls));
    }

    #[tokio::test]
    async fn a_certificate_for_another_host_fails_as_tls() {
        let fake = SmtpStartTlsFake::start("other.test", SmtpScript::StartTls).await;
        let check = SmtpCheck::loopback(fake.port(), NAME, fake.root_der());
        assert_eq!(check.run().await, Err(SmtpCheckFailure::Tls));
    }

    #[tokio::test]
    async fn a_connection_closed_during_the_tls_handshake_fails_as_tls() {
        let (result, _fake) = check_against(SmtpScript::ResetAfterStartTls).await;
        assert_eq!(
            result,
            Err(SmtpCheckFailure::Tls),
            "the server agreed to STARTTLS, so the failure is the handshake"
        );
    }

    #[tokio::test]
    async fn a_server_without_starttls_fails_as_unsupported() {
        let (result, fake) = check_against(SmtpScript::NoStartTls).await;
        assert_eq!(result, Err(SmtpCheckFailure::StartTlsUnsupported));
        assert!(
            !fake.commands().iter().any(|line| line.starts_with("AUTH")),
            "nothing is sent in the clear that a login could be: {:?}",
            fake.commands()
        );
    }

    #[tokio::test]
    async fn a_closed_port_fails_as_refused() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let check = SmtpCheck::loopback(port, NAME, Vec::new());
        assert_eq!(check.run().await, Err(SmtpCheckFailure::ConnectRefused));
    }

    #[tokio::test]
    async fn a_server_that_never_greets_fails_as_timed_out() {
        let fake = SmtpStartTlsFake::start(NAME, SmtpScript::Silent).await;
        let check = SmtpCheck::loopback(fake.port(), NAME, fake.root_der())
            .deadline(Duration::from_millis(500));
        assert_eq!(check.run().await, Err(SmtpCheckFailure::TimedOut));
    }
}
