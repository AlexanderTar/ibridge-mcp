// SPDX-License-Identifier: Apache-2.0

//! The operator's check that this host can reach iCloud SMTP.

use ibridge_mail::{SmtpCheck, SmtpCheckFailure};

/// Checks that this host can reach iCloud SMTP: connect, STARTTLS with the certificate
/// checked, `EHLO`, quit. It sends no `AUTH`, needs no account and opens no database.
///
/// A host that blocks outbound SMTP (some platforms do, on some plans) fails here, which
/// is why a deploy check must run it: signing in and reading mail never touch SMTP.
///
/// # Errors
///
/// Returns the [`SmtpCheckFailure`] naming the first step that failed.
pub async fn smtp_check(check: &SmtpCheck) -> Result<(), SmtpCheckFailure> {
    check.run().await
}
