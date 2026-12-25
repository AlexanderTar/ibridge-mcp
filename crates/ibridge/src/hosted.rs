// SPDX-License-Identifier: Apache-2.0

//! `ibridge serve --hosted`: the OAuth server and the MCP endpoint for many accounts.

use std::io::Write as _;
use std::sync::Arc;

use anyhow::Context as _;
use ibridge_auth::{AuthError, Credentials, ValidationReport, Validator};
use ibridge_core::AppleId;
use ibridge_hosted::{HostedConfig, HostedOptions, IcloudBackend, validated_by};
use ibridge_server::{AccountSnapshot, IbridgeServer, ServiceStatus};
use tokio::net::TcpListener;

use crate::mail::NoMail;

/// A sign-in check built from this build's validators, or a refusal when they cannot be built.
struct Check<V>(Option<V>);

impl<V: Validator + Sync> Validator for Check<V> {
    async fn validate(&self) -> Result<ValidationReport, AuthError> {
        match &self.0 {
            Some(validator) => validator.validate().await,
            None => Err(AuthError::Validation),
        }
    }
}

/// What `initialize` reports. The account named here is never shown: each call builds its own.
fn info() -> rmcp::model::ServerConfig {
    let placeholder = AccountSnapshot {
        apple_id: AppleId::try_from("placeholder@icloud.com").expect("a valid address"),
        mail: ServiceStatus::On,
        calendar: ServiceStatus::On,
        contacts: ServiceStatus::On,
    };
    rmcp::ServerHandler::get_info(&IbridgeServer::read_only(placeholder, Arc::new(NoMail)))
}

/// Serves the hosted server until the process is asked to stop.
///
/// # Errors
///
/// Returns an error when the configuration is refused, the socket or database
/// cannot be opened, or serving fails.
pub(crate) async fn run(options: HostedOptions) -> anyhow::Result<()> {
    ibridge_hosted::logging::init();
    let config = HostedConfig::resolve(options, |name| std::env::var(name).ok())?;
    let backend = IcloudBackend::icloud()
        .map_err(|_| anyhow::anyhow!("the system has no root certificates to check iCloud with"))?;
    let listener = TcpListener::bind(config.addr)
        .await
        .with_context(|| format!("could not listen on {}", config.addr))?;
    tracing::info!(addr = %listener.local_addr()?, "serving MCP over HTTP, hosted");
    ibridge_hosted::serve(
        config,
        listener,
        backend,
        validated_by(|credentials: &Credentials| {
            Check(crate::validate::hosted_validator(credentials).ok())
        }),
        info(),
        crate::platform::shutdown_signal(),
    )
    .await?;
    Ok(())
}

/// Runs an operator command against the database under `data_dir`.
///
/// # Errors
///
/// Returns an error when an address is not an iCloud address, nothing matches, or the
/// database cannot be opened or updated.
pub(crate) async fn admin(
    data_dir: &std::path::Path,
    command: crate::cli::AdminCommand,
) -> anyhow::Result<()> {
    admin_with(data_dir, command, &ibridge_hosted::SmtpCheck::icloud()).await
}

/// [`admin`], with the server `smtp-check` connects to. Only that command reads `smtp`,
/// and it opens no database, so it works on a host with no data.
async fn admin_with(
    data_dir: &std::path::Path,
    command: crate::cli::AdminCommand,
    smtp: &ibridge_hosted::SmtpCheck,
) -> anyhow::Result<()> {
    use crate::cli::AdminCommand;
    use ibridge_hosted::AdminAction;

    let text = match &command {
        AdminCommand::Suspend { apple_id } | AdminCommand::Delete { apple_id } => {
            let address = AppleId::try_from(apple_id.trim()).context("not an iCloud address")?;
            let suspend = matches!(command, AdminCommand::Suspend { .. });
            let action = if suspend {
                AdminAction::Suspend(&address)
            } else {
                AdminAction::Delete(&address)
            };
            let matched = ibridge_hosted::admin(data_dir, action).await?;
            anyhow::ensure!(matched > 0, "no account has the address {address}");
            if suspend {
                format!(
                    "Suspended {matched} account(s) for {address}. The running server refuses their tokens from the next call and closes their idle sessions within minutes."
                )
            } else {
                format!(
                    "Deleted {matched} account(s) for {address}, with every sealed copy of their password."
                )
            }
        }
        AdminCommand::Comp { user } | AdminCommand::Uncomp { user } => {
            let user = user.trim();
            let comp = matches!(command, AdminCommand::Comp { .. });
            let action = if comp {
                AdminAction::Comp(user)
            } else {
                AdminAction::Uncomp(user)
            };
            let matched = ibridge_hosted::admin(data_dir, action).await?;
            anyhow::ensure!(matched > 0, "no user has the email or uid {user}");
            if comp {
                format!("{user} now has the plan for free.")
            } else {
                format!("{user} no longer has free access.")
            }
        }
        AdminCommand::SmtpCheck => smtp_check_report(smtp.run().await)?,
    };
    writeln!(std::io::stdout().lock(), "{text}")?;
    Ok(())
}

/// The line `ibridge admin smtp-check` prints, or the failure that makes it exit non-zero.
fn smtp_check_report(
    result: Result<(), ibridge_hosted::SmtpCheckFailure>,
) -> anyhow::Result<String> {
    use ibridge_hosted::SmtpCheckFailure as Failure;

    let Err(failure) = result else {
        return Ok("ok: smtp.mail.me.com:587 answered, offered STARTTLS and presented a valid certificate. No credentials were sent.".to_owned());
    };
    let meaning = match failure {
        Failure::ConnectRefused => "the port is closed or blocked with a refusal",
        Failure::TimedOut => {
            "no answer in time; a host that silently drops outbound SMTP looks like this"
        }
        Failure::ConnectFailed => "no route to the server, or its name did not resolve",
        Failure::Greeting => "the server accepted the connection but gave no usable greeting",
        Failure::StartTlsUnsupported => "the server does not offer STARTTLS",
        Failure::StartTls => "the server refused STARTTLS",
        Failure::Tls => "the TLS handshake failed; the certificate was not accepted",
        _ => "the check failed",
    };
    anyhow::bail!("smtp-check failed: {failure} ({meaning}). Sending mail will fail from this host")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ibridge_hosted::{SmtpCheck, SmtpCheckFailure};
    use ibridge_testkit::smtp_fake::{SmtpScript, SmtpStartTlsFake};

    use super::{admin_with, smtp_check_report};
    use crate::cli::AdminCommand;

    const NAME: &str = "smtp.test";

    #[test]
    fn a_passing_check_prints_ok_and_every_failure_class_names_itself_and_fails() {
        let line = smtp_check_report(Ok(())).expect("a pass is a line");
        assert!(line.starts_with("ok"), "{line}");
        for failure in [
            SmtpCheckFailure::ConnectRefused,
            SmtpCheckFailure::TimedOut,
            SmtpCheckFailure::ConnectFailed,
            SmtpCheckFailure::Greeting,
            SmtpCheckFailure::StartTlsUnsupported,
            SmtpCheckFailure::StartTls,
            SmtpCheckFailure::Tls,
        ] {
            let error = smtp_check_report(Err(failure)).expect_err("a failure exits non-zero");
            assert!(
                error.to_string().contains(&failure.to_string()),
                "the class {failure} is named: {error}"
            );
        }
    }

    /// Runs `admin smtp-check` against `check`, on a data dir that does not exist, and
    /// returns the exit result. Fails the test if the run created anything.
    async fn run_smtp_check(check: &SmtpCheck) -> anyhow::Result<()> {
        let home = tempfile::tempdir().expect("temp dir");
        let data_dir = home.path().join("no-such-data-dir");
        let result = admin_with(&data_dir, AdminCommand::SmtpCheck, check).await;
        assert!(!data_dir.exists(), "the check must not create the data dir");
        assert_eq!(
            std::fs::read_dir(home.path()).expect("read").count(),
            0,
            "the check must not create a database or any other file"
        );
        result
    }

    fn check_for(fake: &SmtpStartTlsFake) -> SmtpCheck {
        SmtpCheck::loopback(fake.port(), NAME, fake.root_der())
    }

    #[tokio::test]
    async fn smtp_check_succeeds_with_no_data_dir_when_the_server_is_fine() {
        let fake = SmtpStartTlsFake::start(NAME, SmtpScript::StartTls).await;
        run_smtp_check(&check_for(&fake)).await.expect("exit zero");
    }

    #[tokio::test]
    async fn smtp_check_exits_non_zero_for_each_failure_class_it_can_meet_on_loopback() {
        let silent = SmtpStartTlsFake::start(NAME, SmtpScript::Silent).await;
        let no_starttls = SmtpStartTlsFake::start(NAME, SmtpScript::NoStartTls).await;
        let reset = SmtpStartTlsFake::start(NAME, SmtpScript::ResetAfterStartTls).await;
        let wrong_host = SmtpStartTlsFake::start("other.test", SmtpScript::StartTls).await;
        let closed = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let port = listener.local_addr().expect("addr").port();
            drop(listener);
            SmtpCheck::loopback(port, NAME, Vec::new())
        };
        let cases = [
            (closed, SmtpCheckFailure::ConnectRefused),
            (
                check_for(&silent).deadline(Duration::from_millis(500)),
                SmtpCheckFailure::TimedOut,
            ),
            (
                check_for(&no_starttls),
                SmtpCheckFailure::StartTlsUnsupported,
            ),
            (check_for(&reset), SmtpCheckFailure::Tls),
            (check_for(&wrong_host), SmtpCheckFailure::Tls),
        ];
        for (check, class) in cases {
            assert_eq!(
                check.run().await,
                Err(class),
                "the probe classes the failure"
            );
            run_smtp_check(&check)
                .await
                .expect_err("a failed check exits non-zero");
        }
    }
}
