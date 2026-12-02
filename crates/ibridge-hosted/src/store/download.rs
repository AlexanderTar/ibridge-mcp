// SPDX-License-Identifier: Apache-2.0

//! One-time download links: each holds its own sealed copy of the password.
//!
//! A download link has no bearer token to open the grant's password with, so it carries its
//! own secret. Minting seals one extra copy of the password under that secret (the same HKDF
//! and AES-256-GCM scheme as every seal) and stores only the lookup hash, the ciphertext and
//! what the link is for. The secret exists only in the URL. See "Download links" in
//! `docs/security-model.md`.

use std::time::{Duration, SystemTime};

use ibridge_auth::Credentials;
use ibridge_core::AppleId;
use secrecy::{ExposeSecret as _, SecretString};
use sqlx::Row as _;
use zeroize::Zeroize as _;

use super::{
    GrantId, STATUS_ACTIVE, Store, StoreError, WriteTx, begin, grant_bytes, internal, later, mint,
    nonce_bytes, seal, seal_to_store, settle, unix,
};

/// The prefix of a link secret. The log scrubber replaces anything that starts with it.
pub(crate) const PREFIX_DOWNLOAD: &str = "ibd_";

/// How long a download link works.
pub(crate) const DOWNLOAD_LINK_TTL: Duration = Duration::from_mins(5);

/// A freshly minted link. The secret is shown once and is the only copy of its key.
#[derive(Debug)]
pub(crate) struct MintedLink {
    /// The link secret, `ibd_` and 43 URL-safe characters. It goes in the URL path.
    pub(crate) secret: SecretString,
    /// How long the link works from now.
    pub(crate) expires_in: Duration,
}

/// What an opened link is for. The link is gone once this is returned.
#[derive(Debug)]
pub(crate) struct DownloadTarget {
    /// The account the password belongs to.
    pub(crate) apple_id: AppleId,
    /// The app-specific password, wiped on drop.
    pub(crate) password: SecretString,
    /// The message the attachment is in.
    pub(crate) message_id: String,
    /// The attachment's part.
    pub(crate) part: String,
}

impl Store {
    /// Seals a copy of `credentials`' password under a new link secret for one attachment.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidGrant`] when the grant is revoked or does not exist,
    /// and [`StoreError::Internal`] when the row cannot be written.
    pub(crate) async fn mint_download_link(
        &self,
        grant: GrantId,
        credentials: &Credentials,
        message_id: &str,
        part: &str,
        now: SystemTime,
    ) -> Result<MintedLink, StoreError> {
        let now = unix(now)?;
        let mut tx = begin(self.pool()).await?;
        let result = mint_in(&mut tx, grant, credentials, message_id, part, now).await;
        settle(tx, result).await
    }

    /// Deletes every link that has expired, and returns how many. A quiet server calls this on
    /// a timer, so expired ciphertext does not wait for the next mint.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Internal`] when the database cannot be written.
    pub(crate) async fn sweep_expired_download_links(
        &self,
        now: SystemTime,
    ) -> Result<u64, StoreError> {
        let now = unix(now)?;
        let swept = sqlx::query("DELETE FROM download_links WHERE expires_at <= ?")
            .bind(now)
            .execute(self.pool())
            .await
            .map_err(internal)?;
        Ok(swept.rows_affected())
    }

    /// Opens a link once: the row is deleted whether it opens or not.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidToken`] for every refusal (unknown, spent, expired,
    /// tampered, revoked), so the caller cannot tell them apart.
    pub(crate) async fn open_download_link(
        &self,
        secret: &str,
        now: SystemTime,
    ) -> Result<DownloadTarget, StoreError> {
        let now = unix(now)?;
        if !is_link_secret(secret) {
            return Err(StoreError::InvalidToken);
        }
        let mut lookup = seal::lookup(secret.as_bytes());
        // A guess that matches no row takes no write lock.
        let known = sqlx::query_scalar::<_, i32>("SELECT 1 FROM download_links WHERE lookup = ?")
            .bind(lookup.as_slice())
            .fetch_optional(self.pool())
            .await;
        if known.map_err(internal)?.is_none() {
            lookup.zeroize();
            return Err(StoreError::InvalidToken);
        }
        let mut tx = begin(self.pool()).await?;
        let outcome = open_in(&mut tx, secret, &lookup, now).await;
        lookup.zeroize();
        // The row is spent whatever the outcome, so the delete commits with the refusal.
        tx.commit().await.map_err(internal)?;
        outcome
    }
}

/// `ibd_` and the 43 characters of 32 random bytes.
fn is_link_secret(secret: &str) -> bool {
    secret.len() == PREFIX_DOWNLOAD.len() + 43 && secret.starts_with(PREFIX_DOWNLOAD)
}

async fn mint_in(
    tx: &mut WriteTx,
    grant: GrantId,
    credentials: &Credentials,
    message_id: &str,
    part: &str,
    now: i64,
) -> Result<MintedLink, StoreError> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM grants WHERE id = ?")
        .bind(grant.0.as_slice())
        .fetch_optional(&mut **tx)
        .await
        .map_err(internal)?;
    if status.as_deref() != Some(STATUS_ACTIVE) {
        return Err(StoreError::InvalidGrant);
    }
    sweep_in(tx, now).await?;
    let secret = mint(PREFIX_DOWNLOAD)?;
    let expires_at = later(
        now,
        i64::try_from(DOWNLOAD_LINK_TTL.as_secs()).map_err(internal)?,
    )?;
    let aad = link_aad(
        credentials.apple_id.as_str(),
        &grant.0,
        message_id,
        part,
        expires_at,
    );
    let sealed = credentials
        .with_secret(|password| {
            seal::seal(&aad, secret.expose_secret().as_bytes(), password.as_bytes())
        })
        .map_err(seal_to_store)?;
    sqlx::query(
        "INSERT INTO download_links (lookup, grant_id, message_id, part, nonce, ciphertext, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(sealed.lookup.as_slice())
    .bind(grant.0.as_slice())
    .bind(message_id)
    .bind(part)
    .bind(sealed.nonce.as_slice())
    .bind(sealed.ciphertext.as_slice())
    .bind(expires_at)
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    Ok(MintedLink {
        secret,
        expires_in: DOWNLOAD_LINK_TTL,
    })
}

/// Deletes the row `lookup` names and opens it, if it is still good.
async fn open_in(
    tx: &mut WriteTx,
    secret: &str,
    lookup: &[u8; 32],
    now: i64,
) -> Result<DownloadTarget, StoreError> {
    let row = sqlx::query(
        "DELETE FROM download_links WHERE lookup = ?
         RETURNING grant_id, message_id, part, nonce, ciphertext, expires_at",
    )
    .bind(lookup.as_slice())
    .fetch_optional(&mut **tx)
    .await
    .map_err(internal)?;
    sweep_in(tx, now).await?;
    let Some(row) = row else {
        return Err(StoreError::InvalidToken);
    };
    let grant: Vec<u8> = row.try_get("grant_id").map_err(internal)?;
    let message_id: String = row.try_get("message_id").map_err(internal)?;
    let part: String = row.try_get("part").map_err(internal)?;
    let nonce: Vec<u8> = row.try_get("nonce").map_err(internal)?;
    let ciphertext: Vec<u8> = row.try_get("ciphertext").map_err(internal)?;
    let expires_at: i64 = row.try_get("expires_at").map_err(internal)?;
    if expires_at <= now {
        return Err(StoreError::InvalidToken);
    }
    let owner = sqlx::query(
        "SELECT accounts.apple_id AS apple_id FROM grants
         JOIN accounts ON accounts.id = grants.account_id
         WHERE grants.id = ? AND grants.status = ? AND accounts.suspended = 0",
    )
    .bind(grant.as_slice())
    .bind(STATUS_ACTIVE)
    .fetch_optional(&mut **tx)
    .await
    .map_err(internal)?;
    let Some(owner) = owner else {
        return Err(StoreError::InvalidToken);
    };
    let apple_id: String = owner.try_get("apple_id").map_err(internal)?;
    let aad = link_aad(
        &apple_id,
        &grant_bytes(&grant)?,
        &message_id,
        &part,
        expires_at,
    );
    let sealed = seal::Sealed {
        lookup: *lookup,
        nonce: nonce_bytes(Some(&nonce))?,
        ciphertext,
    };
    let password = seal::open(&aad, secret.as_bytes(), &sealed).map_err(seal_to_store)?;
    Ok(DownloadTarget {
        apple_id: AppleId::try_from(apple_id.as_str()).map_err(internal)?,
        password,
        message_id,
        part,
    })
}

/// Deletes every link that has expired.
async fn sweep_in(tx: &mut WriteTx, now: i64) -> Result<(), StoreError> {
    sqlx::query("DELETE FROM download_links WHERE expires_at <= ?")
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    Ok(())
}

/// What a link's seal is bound to: the address, the grant, the message, the part and the expiry.
/// `0xff` never occurs in UTF-8, so the fields cannot run into each other.
fn link_aad(
    apple_id: &str,
    grant: &[u8; 16],
    message_id: &str,
    part: &str,
    expires_at: i64,
) -> Vec<u8> {
    let mut aad = Vec::new();
    for field in [
        apple_id.as_bytes(),
        grant,
        message_id.as_bytes(),
        part.as_bytes(),
    ] {
        aad.extend_from_slice(field);
        aad.push(0xff);
    }
    aad.extend_from_slice(&expires_at.to_be_bytes());
    aad
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use ibridge_auth::Credentials;
    use ibridge_core::AppleId;
    use secrecy::{ExposeSecret as _, SecretString};
    use sqlx::Row as _;

    use super::{DOWNLOAD_LINK_TTL, MintedLink};
    use crate::store::{GrantId, Scope, Store, StoreError};

    const PASSWORD: &str = "abcd-efgh-ijkl-mnop";

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000 + secs)
    }

    /// A store with one signed-in account, and the credentials its calls carry.
    async fn signed_in() -> (Store, GrantId, Credentials) {
        let store = Store::memory().await.expect("store");
        let apple = AppleId::try_from("ada@icloud.com").expect("apple id");
        let code = store
            .seal_under_code(
                &apple,
                &SecretString::from(PASSWORD),
                Scope::ReadWrite,
                at(0),
                None,
            )
            .await
            .expect("sealed");
        let tokens = store
            .exchange_code(code.code.expose_secret(), at(0))
            .await
            .expect("tokens");
        (store, tokens.grant_id, Credentials::new(apple, PASSWORD))
    }

    async fn mint(store: &Store, grant: GrantId, credentials: &Credentials) -> MintedLink {
        store
            .mint_download_link(grant, credentials, "INBOX:42", "2", at(0))
            .await
            .expect("a link")
    }

    async fn links(store: &Store) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM download_links")
            .fetch_one(store.pool())
            .await
            .expect("count")
    }

    #[tokio::test]
    async fn a_link_opens_once_and_is_then_gone() {
        let (store, grant, credentials) = signed_in().await;
        let link = mint(&store, grant, &credentials).await;

        let target = store
            .open_download_link(link.secret.expose_secret(), at(10))
            .await
            .expect("the first use opens");

        assert_eq!(target.apple_id.as_str(), "ada@icloud.com");
        assert_eq!(target.password.expose_secret(), PASSWORD);
        assert_eq!(target.message_id, "INBOX:42");
        assert_eq!(target.part, "2");
        assert_eq!(links(&store).await, 0, "the row is deleted on first use");
        let again = store
            .open_download_link(link.secret.expose_secret(), at(11))
            .await;
        assert!(
            matches!(again, Err(StoreError::InvalidToken)),
            "a second use is refused: {again:?}"
        );
    }

    #[tokio::test]
    async fn a_link_stores_only_a_hash_and_ciphertext() {
        let (store, grant, credentials) = signed_in().await;
        let link = mint(&store, grant, &credentials).await;

        let rows = sqlx::query("SELECT * FROM download_links")
            .fetch_all(store.pool())
            .await
            .expect("rows");
        assert_eq!(rows.len(), 1, "minting stored one row");
        let secret = link.secret.expose_secret();
        let body = secret.strip_prefix("ibd_").expect("the prefix");
        assert_eq!(body.len(), 43, "256 random bits, base64 without padding");
        let lookup: Vec<u8> = rows[0].get("lookup");
        let ciphertext: Vec<u8> = rows[0].get("ciphertext");
        assert_eq!(lookup.len(), 32, "a lookup hash");
        assert!(
            ciphertext.len() > PASSWORD.len(),
            "ciphertext with a tag, not the plain text"
        );
        // Every column of the row, and the raw bytes of the file's tables, as text.
        let mut stored = Vec::new();
        for column in ["lookup", "nonce", "ciphertext", "message_id", "part"] {
            let bytes: Vec<u8> = rows[0]
                .try_get(column)
                .unwrap_or_else(|_| rows[0].get::<String, _>(column).into_bytes());
            stored.extend(bytes);
        }
        for needle in [PASSWORD, secret, body] {
            assert!(
                !stored.windows(needle.len()).any(|w| w == needle.as_bytes()),
                "the row holds {needle:?}"
            );
        }
        assert_ne!(
            lookup.as_slice(),
            secret.as_bytes(),
            "the hash is not the secret"
        );
        assert_eq!(
            rows[0].get::<Vec<u8>, _>("grant_id"),
            grant.0.to_vec(),
            "the row names the grant it belongs to"
        );
        assert_eq!(
            rows[0].get::<i64, _>("expires_at"),
            i64::try_from(1_700_000_000 + DOWNLOAD_LINK_TTL.as_secs()).unwrap(),
            "the row has its expiry"
        );
    }

    #[tokio::test]
    async fn an_expired_link_is_refused_and_removed() {
        let (store, grant, credentials) = signed_in().await;
        let link = mint(&store, grant, &credentials).await;

        let late = at(DOWNLOAD_LINK_TTL.as_secs());
        let opened = store
            .open_download_link(link.secret.expose_secret(), late)
            .await;

        assert!(
            matches!(opened, Err(StoreError::InvalidToken)),
            "a link at its expiry is refused: {opened:?}"
        );
        assert_eq!(links(&store).await, 0, "the expired row is deleted");
    }

    #[tokio::test]
    async fn a_link_opens_just_before_it_expires() {
        let (store, grant, credentials) = signed_in().await;
        let link = mint(&store, grant, &credentials).await;

        let opened = store
            .open_download_link(
                link.secret.expose_secret(),
                at(DOWNLOAD_LINK_TTL.as_secs() - 1),
            )
            .await;

        assert!(opened.is_ok(), "one second left is enough: {opened:?}");
    }

    #[tokio::test]
    async fn a_tampered_secret_opens_nothing_and_spares_the_real_link() {
        let (store, grant, credentials) = signed_in().await;
        let link = mint(&store, grant, &credentials).await;
        let secret = link.secret.expose_secret();
        let flipped = {
            let mut chars: Vec<char> = secret.chars().collect();
            let last = chars.len() - 1;
            chars[last] = if chars[last] == 'A' { 'B' } else { 'A' };
            chars.into_iter().collect::<String>()
        };

        let opened = store.open_download_link(&flipped, at(1)).await;

        assert!(
            matches!(opened, Err(StoreError::InvalidToken)),
            "a wrong secret is refused: {opened:?}"
        );
        assert!(
            store.open_download_link(secret, at(2)).await.is_ok(),
            "a wrong guess does not spend the real link"
        );
    }

    #[tokio::test]
    async fn a_revoked_grant_loses_its_links() {
        let (store, grant, credentials) = signed_in().await;
        let link = mint(&store, grant, &credentials).await;

        store
            .revoke_grant_of(&AppleId::try_from("ada@icloud.com").unwrap(), grant)
            .await
            .expect("revoked");

        assert_eq!(links(&store).await, 0, "revoking deletes the grant's links");
        let opened = store
            .open_download_link(link.secret.expose_secret(), at(1))
            .await;
        assert!(
            matches!(opened, Err(StoreError::InvalidToken)),
            "a link after revocation is refused: {opened:?}"
        );
        let minted = store
            .mint_download_link(grant, &credentials, "INBOX:42", "2", at(2))
            .await;
        assert!(
            matches!(minted, Err(StoreError::InvalidGrant)),
            "a revoked grant mints no link: {minted:?}"
        );
    }

    #[tokio::test]
    async fn a_link_is_bound_to_its_message_part_and_expiry() {
        for (column, value) in [
            ("message_id", "'INBOX:43'"),
            ("part", "'3'"),
            ("expires_at", "expires_at + 600"),
        ] {
            let (store, grant, credentials) = signed_in().await;
            let link = mint(&store, grant, &credentials).await;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE download_links SET {column} = {value}"
            )))
            .execute(store.pool())
            .await
            .expect("tampered");

            let opened = store
                .open_download_link(link.secret.expose_secret(), at(1))
                .await;

            assert!(
                matches!(opened, Err(StoreError::InvalidToken)),
                "a row whose {column} was changed does not open: {opened:?}"
            );
        }
    }

    #[tokio::test]
    async fn another_accounts_row_does_not_open_with_this_secret() {
        let (store, grant, credentials) = signed_in().await;
        let link = mint(&store, grant, &credentials).await;
        sqlx::query("UPDATE accounts SET apple_id = 'eve@icloud.com'")
            .execute(store.pool())
            .await
            .expect("renamed");

        let opened = store
            .open_download_link(link.secret.expose_secret(), at(1))
            .await;

        assert!(
            matches!(opened, Err(StoreError::InvalidToken)),
            "the address is bound into the seal: {opened:?}"
        );
    }

    #[tokio::test]
    async fn expired_rows_are_swept_when_the_next_link_is_minted() {
        let (store, grant, credentials) = signed_in().await;
        mint(&store, grant, &credentials).await;

        store
            .mint_download_link(
                grant,
                &credentials,
                "INBOX:43",
                "2",
                at(DOWNLOAD_LINK_TTL.as_secs() + 1),
            )
            .await
            .expect("a second link");

        assert_eq!(links(&store).await, 1, "only the new link is left");
    }

    #[tokio::test]
    async fn the_sweep_removes_expired_links_and_keeps_live_ones() {
        let (store, grant, credentials) = signed_in().await;
        let old = mint(&store, grant, &credentials).await;
        let live = store
            .mint_download_link(grant, &credentials, "INBOX:43", "2", at(200))
            .await
            .expect("a later link");

        let swept = store
            .sweep_expired_download_links(at(DOWNLOAD_LINK_TTL.as_secs() + 1))
            .await
            .expect("sweep");

        assert_eq!(swept, 1, "the old link went");
        assert_eq!(links(&store).await, 1);
        assert!(
            store
                .open_download_link(
                    live.secret.expose_secret(),
                    at(DOWNLOAD_LINK_TTL.as_secs() + 2)
                )
                .await
                .is_ok(),
            "the live link still opens"
        );
        drop(old);
    }

    #[tokio::test]
    async fn two_links_for_one_file_have_different_secrets() {
        let (store, grant, credentials) = signed_in().await;
        let first = mint(&store, grant, &credentials).await;
        let second = mint(&store, grant, &credentials).await;

        assert_ne!(first.secret.expose_secret(), second.secret.expose_secret());
        assert_eq!(links(&store).await, 2);
    }
}
