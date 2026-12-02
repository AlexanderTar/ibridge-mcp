// SPDX-License-Identifier: Apache-2.0

//! SQLite credential store. Tokens are the keys; the database holds ciphertext.

mod download;
mod manage;
mod redact;
mod seal;
mod services;
mod users;

#[cfg(test)]
pub(crate) use download::DOWNLOAD_LINK_TTL;
pub(crate) use manage::{GrantKind, GrantSummary};
pub use redact::{RedactingFields, redact};
pub use services::Services;
pub use users::{User, UserId};

use std::error::Error;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use ibridge_auth::{Credentials, Validator};
use ibridge_core::AppleId;
use secrecy::{ExposeSecret, SecretString};
use sqlx::Row;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteRow};
use zeroize::Zeroize;

/// Failures a caller can act on. Display text never includes a token or a password.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// No seal matches this token.
    #[error("the token is not valid")]
    InvalidToken,
    /// The token's lifetime has ended.
    #[error("the token has expired")]
    Expired,
    /// The grant was revoked, including after a refresh token was reused.
    #[error("the grant was revoked")]
    InvalidGrant,
    /// No iCloud service accepted the app-specific password.
    #[error("the password was not accepted")]
    Rejected,
    /// An operator suspended the account.
    #[error("the account is suspended")]
    Suspended,
    /// The account is new and the service is already at its account limit.
    #[error("the service is not taking new accounts")]
    SignupsFull,
    /// The user is already linked to a different iCloud address.
    #[error("the user is linked to a different address")]
    LinkedToOther {
        /// The address the user is linked to.
        linked: AppleId,
    },
    /// Another user is already linked to this iCloud address.
    #[error("the address belongs to another user")]
    AddressTaken,
    /// The database could not be opened or updated.
    #[error("the store failed")]
    Internal {
        /// Driver error. Queries bind secrets, so this text does not contain one.
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
}

/// Why the store cannot serve requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NotReady {
    /// The database does not answer.
    #[error("the database is not reachable")]
    Database,
    /// The database answers, but its schema is not the one this build needs.
    #[error("the schema migrations are not applied")]
    Migrations,
}

/// What a hosted credential may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Scope {
    /// `icloud.read`.
    Read,
    /// `icloud.read` and `icloud.write`.
    ReadWrite,
}

impl Scope {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Read => "icloud.read",
            Self::ReadWrite => "icloud.read icloud.write",
        }
    }

    fn parse(text: &str) -> Result<Self, StoreError> {
        match text {
            "icloud.read" => Ok(Self::Read),
            "icloud.read icloud.write" => Ok(Self::ReadWrite),
            _ => Err(internal(StoreFault("stored scope is not known"))),
        }
    }
}

/// Opaque id of one OAuth grant or API key.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct GrantId([u8; 16]);

impl fmt::Debug for GrantId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// Authorization code that can unseal the password for 60 seconds.
#[derive(Debug)]
pub struct IssuedCode {
    /// Grant this code belongs to.
    pub grant_id: GrantId,
    /// Single-use code. The only copy of the key material.
    pub code: SecretString,
}

/// Access and refresh tokens issued together.
#[derive(Debug)]
pub struct IssuedTokens {
    /// Grant these tokens belong to.
    pub grant_id: GrantId,
    /// Opens the password for one hour.
    pub access: SecretString,
    /// Rotates the grant. Unused copies die after 90 days.
    pub refresh: SecretString,
    /// Scope chosen at sign-in.
    pub scope: Scope,
    /// Access-token lifetime.
    pub expires_in: Duration,
}

/// Password opened for the duration of one tool call.
#[derive(Debug)]
pub struct CallSecret {
    /// Grant that presented the token.
    pub grant_id: GrantId,
    /// Account the password belongs to.
    pub apple_id: AppleId,
    /// The account's row id in this database. Safe to log: it says nothing about the address.
    pub account_id: i64,
    /// App-specific password. Zeroized on drop.
    pub secret: SecretString,
    /// Scope stored for this grant.
    pub scope: Scope,
    /// What the sign-in that made this grant found out about each service.
    pub services: Services,
}

/// Personal API key. The key is shown once and is the only copy of its seal key.
#[derive(Debug)]
pub struct ApiKey {
    /// Grant this key belongs to.
    pub grant_id: GrantId,
    /// Bearer token. Prefix `ibr_`.
    pub key: SecretString,
    /// Scope chosen when the key was minted.
    pub scope: Scope,
}

/// Password that has passed a live sign-in check.
///
/// The constructor builds the validator from these credentials and, when the
/// check accepts them, seals the secret they carry.
#[derive(Debug)]
pub struct ValidatedCredentials {
    apple_id: AppleId,
    secret: SecretString,
    services: Services,
}

impl ValidatedCredentials {
    /// Checks `credentials` with the validator `validator_for` builds from them.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Rejected`] when no service accepts the password
    /// or the check cannot run.
    pub async fn from_check<V: Validator>(
        credentials: Credentials,
        validator_for: impl FnOnce(&Credentials) -> V,
    ) -> Result<Self, StoreError> {
        let validator = validator_for(&credentials);
        let report = match validator.validate().await {
            Ok(report) if report.any_service_ok() => report,
            Ok(_) | Err(_) => return Err(StoreError::Rejected),
        };
        let apple_id = credentials.apple_id.clone();
        let secret = credentials.with_secret(|value| SecretString::from(value));
        Ok(Self {
            apple_id,
            secret,
            services: Services::from_report(&report),
        })
    }
}

/// Open credential store.
#[derive(Clone, Debug)]
pub struct Store {
    pool: SqlitePool,
    signup_cap: Option<usize>,
}

impl Store {
    /// The connection pool, for tables other modules own.
    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Refuses new accounts once `cap` exist. An account that exists keeps signing in.
    #[must_use]
    pub fn with_signup_cap(mut self, cap: usize) -> Self {
        self.signup_cap = Some(cap);
        self
    }

    /// Whether the service would take one more iCloud account: there is no cap, or the
    /// accounts that exist are fewer than it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Internal`] when the database cannot be read.
    pub async fn has_signup_room(&self) -> Result<bool, StoreError> {
        let Some(cap) = self.signup_cap else {
            return Ok(true);
        };
        let accounts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM accounts")
            .fetch_one(&self.pool)
            .await
            .map_err(internal)?;
        Ok(usize::try_from(accounts).is_ok_and(|accounts| accounts < cap))
    }

    /// Opens an in-memory store and applies the schema.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Internal`] when SQLite cannot be opened or the schema fails.
    pub async fn memory() -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(internal)?
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(internal)?;
        apply_schema(&pool).await?;
        Ok(Self {
            pool,
            signup_cap: None,
        })
    }

    /// Opens a file-backed store so several connections share one database.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Internal`] when the file cannot be opened or the schema fails.
    pub async fn open(path: &Path) -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .map_err(internal)?;
        apply_schema(&pool).await?;
        Ok(Self {
            pool,
            signup_cap: None,
        })
    }

    /// Whether the database answers and holds this build's schema.
    ///
    /// # Errors
    ///
    /// Returns [`NotReady`] saying which of the two checks failed.
    pub async fn ready(&self) -> Result<(), NotReady> {
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&self.pool)
            .await
            .map_err(|_| NotReady::Database)?;
        if version == SCHEMA_VERSION {
            Ok(())
        } else {
            Err(NotReady::Migrations)
        }
    }

    /// Seals `asp` under a new authorization code.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SignupsFull`] for a new account over the cap, and
    /// [`StoreError::Internal`] when the row cannot be written.
    pub async fn seal_under_code(
        &self,
        apple_id: &AppleId,
        asp: &SecretString,
        scope: Scope,
        now: SystemTime,
        link: Option<UserId>,
    ) -> Result<IssuedCode, StoreError> {
        self.seal_with(apple_id, asp, scope, &Services::default(), now, link)
            .await
    }

    async fn seal_with(
        &self,
        apple_id: &AppleId,
        asp: &SecretString,
        scope: Scope,
        services: &Services,
        now: SystemTime,
        link: Option<UserId>,
    ) -> Result<IssuedCode, StoreError> {
        let now = unix(now)?;
        let mut tx = begin(&self.pool).await?;
        let admission = Admission {
            cap: self.signup_cap,
            link,
        };
        let result = seal_in(&mut tx, apple_id, asp, scope, services, now, admission).await;
        settle(tx, result).await
    }

    /// Seals the password a live check accepted under a new authorization code.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SignupsFull`] for a new account over the cap, and
    /// [`StoreError::Internal`] when the row cannot be written.
    pub async fn seal_validated_under_code(
        &self,
        validated: &ValidatedCredentials,
        scope: Scope,
        now: SystemTime,
        link: Option<UserId>,
    ) -> Result<IssuedCode, StoreError> {
        self.seal_with(
            &validated.apple_id,
            &validated.secret,
            scope,
            &validated.services,
            now,
            link,
        )
        .await
    }

    /// Exchanges a code for an access token and a refresh token, then deletes the code ciphertext.
    ///
    /// A second presentation of the same code revokes the grant.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Expired`] after 60 seconds, [`StoreError::InvalidGrant`]
    /// when the code is presented again, and [`StoreError::InvalidToken`] when it is unknown.
    pub async fn exchange_code(
        &self,
        code: &str,
        now: SystemTime,
    ) -> Result<IssuedTokens, StoreError> {
        let now = unix(now)?;
        if !known_token(&self.pool, code).await? {
            return Err(StoreError::InvalidToken);
        }
        let mut tx = begin(&self.pool).await?;
        let result = exchange_in(&mut tx, code, now).await;
        settle(tx, result).await
    }

    /// Revokes the grant when `code` was already exchanged, and does nothing for any other code.
    ///
    /// For a caller that refused a code on its own grounds (it is no longer pending, or
    /// its binding did not match). A live code is never exchanged here, so the caller's
    /// checks cannot be skipped by presenting it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Internal`] when the database cannot be updated.
    pub async fn revoke_if_code_spent(&self, code: &str) -> Result<(), StoreError> {
        if !known_token(&self.pool, code).await? {
            return Ok(());
        }
        let mut tx = begin(&self.pool).await?;
        let hit = match load(&mut *tx, code).await {
            Ok(hit) => hit,
            Err(StoreError::InvalidToken) => return Ok(()),
            Err(err) => return Err(err),
        };
        if hit.purpose != PURPOSE_CODE_SPENT {
            return Ok(());
        }
        revoke(&mut tx, &hit.grant_id).await?;
        tx.commit().await.map_err(internal)
    }

    /// Opens the password for this call. The access or API-key seal stays in the database.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Expired`] after one hour for an access token,
    /// [`StoreError::InvalidGrant`] when the grant was revoked, and
    /// [`StoreError::InvalidToken`] when the token is unknown.
    pub async fn open_for_call(
        &self,
        access: &str,
        now: SystemTime,
    ) -> Result<CallSecret, StoreError> {
        let now = unix(now)?;
        if !known_token(&self.pool, access).await? {
            return Err(StoreError::InvalidToken);
        }
        // A token that opens writes nothing, so a call never queues behind a writer.
        let hit = load(&self.pool, access).await?;
        if opens(&hit, now) {
            return opened(&hit, access);
        }
        // A refusal is recorded (an expired or revoked token stays so), which takes the write lock.
        let mut tx = begin(&self.pool).await?;
        let result = open_in(&mut tx, access, now).await;
        settle(tx, result).await
    }

    /// Rotates a refresh token. The presented token keeps opening the password for two minutes.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Expired`] when a refresh token goes unused for 90 days,
    /// and [`StoreError::InvalidGrant`] when a token is presented again after its grace window.
    pub async fn refresh(
        &self,
        refresh_token: &str,
        now: SystemTime,
    ) -> Result<IssuedTokens, StoreError> {
        let now = unix(now)?;
        if !known_token(&self.pool, refresh_token).await? {
            return Err(StoreError::InvalidToken);
        }
        let mut tx = begin(&self.pool).await?;
        let result = refresh_in(&mut tx, refresh_token, now).await;
        settle(tx, result).await
    }

    /// Records one failed login for `grant`.
    ///
    /// Three failures whose first and last are at least 15 minutes apart revoke the grant.
    /// Returns whether the grant is revoked now, so the caller can drop what it holds for it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidGrant`] when the grant does not exist, and
    /// [`StoreError::Internal`] when the row cannot be updated.
    pub async fn note_auth_failure(
        &self,
        grant: GrantId,
        now: SystemTime,
    ) -> Result<bool, StoreError> {
        let now = unix(now)?;
        let mut tx = begin(&self.pool).await?;
        let result = record_failure(&mut tx, &grant.0, now).await;
        settle(tx, result).await
    }

    /// Clears the failure streak after a login succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidGrant`] when the grant does not exist, and
    /// [`StoreError::Internal`] when the row cannot be updated.
    pub async fn note_auth_success(&self, grant: GrantId) -> Result<(), StoreError> {
        let mut tx = begin(&self.pool).await?;
        let result = record_success(&mut tx, &grant.0).await;
        settle(tx, result).await
    }

    /// Mints a personal API key for a password that already passed a live sign-in check.
    ///
    /// The key does not expire. Its seal opens only with this key.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::SignupsFull`] for a new account over the cap, and
    /// [`StoreError::Internal`] when the row cannot be written.
    pub async fn mint_api_key(
        &self,
        validated: &ValidatedCredentials,
        name: &str,
        scope: Scope,
        now: SystemTime,
        link: Option<UserId>,
    ) -> Result<ApiKey, StoreError> {
        let now = unix(now)?;
        let mut tx = begin(&self.pool).await?;
        let admission = Admission {
            cap: self.signup_cap,
            link,
        };
        let result = mint_key_in(&mut tx, validated, name, scope, now, admission).await;
        settle(tx, result).await
    }
}

const SCHEMA_VERSION: i64 = 5;

/// Version 2 added `accounts.suspended`.
const UPGRADE_1_TO_2: &str =
    "ALTER TABLE accounts ADD COLUMN suspended INTEGER NOT NULL DEFAULT 0;";

/// Version 3 added `grants.services`: what the sign-in found out about each service, as JSON
/// with no secret. A grant made before it has none, which reads as every service on.
const UPGRADE_2_TO_3: &str = "ALTER TABLE grants ADD COLUMN services TEXT;";

/// Version 4 added `users` (one row per Sign in with Apple identity, linked one to one to an
/// account) and `stripe_events` (event ids already handled). It must match `schema.sql`.
const UPGRADE_3_TO_4: &str = "
CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    firebase_uid TEXT NOT NULL UNIQUE,
    apple_sub TEXT NOT NULL,
    email TEXT,
    account_id INTEGER UNIQUE REFERENCES accounts (id),
    stripe_customer TEXT UNIQUE,
    stripe_subscription TEXT,
    status TEXT,
    period_end INTEGER,
    complimentary INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS stripe_events (
    id TEXT PRIMARY KEY,
    seen_at INTEGER NOT NULL
);
";

/// Version 5 added `download_links`: one-time download links, each holding its own sealed copy
/// of the password. It must match `schema.sql`.
const UPGRADE_4_TO_5: &str = "
CREATE TABLE IF NOT EXISTS download_links (
    lookup BLOB NOT NULL PRIMARY KEY,
    grant_id BLOB NOT NULL REFERENCES grants (id),
    message_id TEXT NOT NULL,
    part TEXT NOT NULL,
    nonce BLOB NOT NULL,
    ciphertext BLOB NOT NULL,
    expires_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS download_links_by_grant ON download_links (grant_id);

CREATE INDEX IF NOT EXISTS download_links_by_expiry ON download_links (expires_at);
";

async fn apply_schema(pool: &SqlitePool) -> Result<(), StoreError> {
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(pool)
        .await
        .map_err(internal)?;
    match version {
        0 => apply_schema_script(pool, include_str!("schema.sql"), SCHEMA_VERSION).await?,
        1 => {
            apply_schema_script(pool, UPGRADE_1_TO_2, 2).await?;
            apply_schema_script(pool, UPGRADE_2_TO_3, 3).await?;
            apply_schema_script(pool, UPGRADE_3_TO_4, 4).await?;
            apply_schema_script(pool, UPGRADE_4_TO_5, SCHEMA_VERSION).await?;
        }
        2 => {
            apply_schema_script(pool, UPGRADE_2_TO_3, 3).await?;
            apply_schema_script(pool, UPGRADE_3_TO_4, 4).await?;
            apply_schema_script(pool, UPGRADE_4_TO_5, SCHEMA_VERSION).await?;
        }
        3 => {
            apply_schema_script(pool, UPGRADE_3_TO_4, 4).await?;
            apply_schema_script(pool, UPGRADE_4_TO_5, SCHEMA_VERSION).await?;
        }
        4 => apply_schema_script(pool, UPGRADE_4_TO_5, SCHEMA_VERSION).await?,
        SCHEMA_VERSION => {}
        _ => {
            return Err(internal(StoreFault(
                "store schema version is not supported",
            )));
        }
    }
    Ok(())
}

async fn apply_schema_script(
    pool: &SqlitePool,
    script: &str,
    version: i64,
) -> Result<(), StoreError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(internal)?;
    let applied = sqlx::raw_sql(sqlx::AssertSqlSafe(script.to_owned()))
        .execute(&mut *tx)
        .await;
    if let Err(err) = applied {
        return Err(rollback(tx, err).await);
    }
    // `version` is an i64 this function formats itself, never a caller string.
    let bumped = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "PRAGMA user_version = {version}"
    )))
    .execute(&mut *tx)
    .await;
    if let Err(err) = bumped {
        return Err(rollback(tx, err).await);
    }
    tx.commit().await.map_err(internal)?;
    Ok(())
}

async fn rollback(tx: WriteTx, err: sqlx::Error) -> StoreError {
    match tx.rollback().await {
        Ok(()) => internal(err),
        Err(rollback) => internal(rollback),
    }
}

pub(crate) fn internal(err: impl Error + Send + Sync + 'static) -> StoreError {
    StoreError::Internal {
        source: Box::new(err),
    }
}

const CODE_TTL: i64 = 60;
const ACCESS_TTL: i64 = 3_600;
const REFRESH_TTL: i64 = 90 * 24 * 60 * 60;
const GRACE_TTL: i64 = 120;

const PREFIX_CODE: &str = "ibc_";
const PREFIX_ACCESS: &str = "iba_";
const PREFIX_REFRESH: &str = "ibf_";
const PREFIX_API: &str = "ibr_";

const PURPOSE_CODE: &str = "code";
const PURPOSE_CODE_SPENT: &str = "code_spent";
const PURPOSE_ACCESS: &str = "access";
const PURPOSE_API_KEY: &str = "api_key";
const PURPOSE_REFRESH: &str = "refresh";
const PURPOSE_GRACE: &str = "refresh_grace";
const PURPOSE_SPENT: &str = "refresh_spent";

const STATUS_ACTIVE: &str = "active";
const STATUS_REVOKED: &str = "revoked";
const KIND_OAUTH: &str = "oauth";
const KIND_API_KEY: &str = "api_key";
const FAILURES_TO_REVOKE: i64 = 3;
const FAILURE_WINDOW: i64 = 15 * 60;

type WriteTx = sqlx::Transaction<'static, sqlx::Sqlite>;

#[derive(Debug)]
struct StoreFault(&'static str);

impl fmt::Display for StoreFault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

impl Error for StoreFault {}

struct Hit {
    seal_id: i64,
    grant_id: Vec<u8>,
    purpose: String,
    nonce: Option<Vec<u8>>,
    ciphertext: Option<Vec<u8>>,
    expires_at: Option<i64>,
    status: String,
    scope: String,
    services: Option<String>,
    apple_id: String,
    account_id: i64,
    suspended: bool,
}

struct Outgoing<'a> {
    grant: &'a [u8; 16],
    apple_id: &'a str,
    purpose: &'a str,
    token: &'a str,
    plaintext: &'a str,
    expires_at: Option<i64>,
    now: i64,
}

async fn begin(pool: &SqlitePool) -> Result<WriteTx, StoreError> {
    pool.begin_with("BEGIN IMMEDIATE").await.map_err(internal)
}

async fn settle<T>(tx: WriteTx, result: Result<T, StoreError>) -> Result<T, StoreError> {
    match result {
        Ok(value) => {
            tx.commit().await.map_err(internal)?;
            Ok(value)
        }
        Err(err) if persists(&err) => Err(commit_err(tx, err).await),
        Err(err) => Err(err),
    }
}

fn persists(err: &StoreError) -> bool {
    matches!(err, StoreError::Expired | StoreError::InvalidGrant)
}

async fn commit_err(tx: WriteTx, err: StoreError) -> StoreError {
    match tx.commit().await {
        Ok(()) => err,
        Err(commit) => internal(commit),
    }
}

async fn seal_in(
    tx: &mut WriteTx,
    apple_id: &AppleId,
    asp: &SecretString,
    scope: Scope,
    services: &Services,
    now: i64,
    admission: Admission,
) -> Result<IssuedCode, StoreError> {
    let account = admit(tx, apple_id, now, admission).await?;
    let grant = random_bytes::<16>()?;
    sqlx::query(
        "INSERT INTO grants (id, account_id, kind, name, scope, status, services, created_at)
         VALUES (?, ?, ?, NULL, ?, ?, ?, ?)",
    )
    .bind(grant.as_slice())
    .bind(account)
    .bind(KIND_OAUTH)
    .bind(scope.as_str())
    .bind(STATUS_ACTIVE)
    .bind(services_json(services)?)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    let code = mint(PREFIX_CODE)?;
    insert_seal(
        tx,
        &Outgoing {
            grant: &grant,
            apple_id: apple_id.as_str(),
            purpose: PURPOSE_CODE,
            token: code.expose_secret(),
            plaintext: asp.expose_secret(),
            expires_at: Some(later(now, CODE_TTL)?),
            now,
        },
    )
    .await?;
    sweep_expired(tx, now).await?;
    Ok(IssuedCode {
        grant_id: GrantId(grant),
        code,
    })
}

fn services_json(services: &Services) -> Result<String, StoreError> {
    serde_json::to_string(services).map_err(internal)
}

async fn mint_key_in(
    tx: &mut WriteTx,
    validated: &ValidatedCredentials,
    name: &str,
    scope: Scope,
    now: i64,
    admission: Admission,
) -> Result<ApiKey, StoreError> {
    let ValidatedCredentials {
        apple_id,
        secret: asp,
        services,
    } = validated;
    let account = admit(tx, apple_id, now, admission).await?;
    let grant = random_bytes::<16>()?;
    sqlx::query(
        "INSERT INTO grants (id, account_id, kind, name, scope, status, services, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(grant.as_slice())
    .bind(account)
    .bind(KIND_API_KEY)
    .bind(name)
    .bind(scope.as_str())
    .bind(STATUS_ACTIVE)
    .bind(services_json(services)?)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    let key = mint(PREFIX_API)?;
    insert_seal(
        tx,
        &Outgoing {
            grant: &grant,
            apple_id: apple_id.as_str(),
            purpose: PURPOSE_API_KEY,
            token: key.expose_secret(),
            plaintext: asp.expose_secret(),
            expires_at: None,
            now,
        },
    )
    .await?;
    sweep_expired(tx, now).await?;
    Ok(ApiKey {
        grant_id: GrantId(grant),
        key,
        scope,
    })
}

async fn exchange_in(tx: &mut WriteTx, code: &str, now: i64) -> Result<IssuedTokens, StoreError> {
    let hit = load(&mut **tx, code).await?;
    if let Some(err) = refusal(&hit, now) {
        return Err(refuse(tx, &hit, err).await);
    }
    if hit.purpose != PURPOSE_CODE {
        return Err(StoreError::InvalidToken);
    }
    let grant = grant_bytes(&hit.grant_id)?;
    let plain = unseal(&hit, code)?;
    mark_code_spent(tx, hit.seal_id).await?;
    let issued = issue_pair(tx, &hit, &grant, plain.expose_secret(), now).await?;
    sweep_expired(tx, now).await?;
    Ok(issued)
}

/// Whether `hit` is an access token or API key that may open a password now.
fn opens(hit: &Hit, now: i64) -> bool {
    (hit.purpose == PURPOSE_ACCESS || hit.purpose == PURPOSE_API_KEY) && refusal(hit, now).is_none()
}

/// The write path of a call: the token does not open, and the reason is recorded.
async fn open_in(tx: &mut WriteTx, access: &str, now: i64) -> Result<CallSecret, StoreError> {
    let hit = load(&mut **tx, access).await?;
    if hit.purpose != PURPOSE_ACCESS && hit.purpose != PURPOSE_API_KEY {
        return Err(StoreError::InvalidToken);
    }
    if let Some(err) = refusal(&hit, now) {
        return Err(refuse(tx, &hit, err).await);
    }
    opened(&hit, access)
}

/// Opens the password `hit` seals with `access`.
fn opened(hit: &Hit, access: &str) -> Result<CallSecret, StoreError> {
    let grant = grant_bytes(&hit.grant_id)?;
    let secret = unseal(hit, access)?;
    Ok(CallSecret {
        grant_id: GrantId(grant),
        apple_id: AppleId::try_from(hit.apple_id.as_str()).map_err(internal)?,
        account_id: hit.account_id,
        secret,
        scope: Scope::parse(&hit.scope)?,
        services: services_of(hit)?,
    })
}

/// The services a grant's sign-in recorded. A grant from before they were recorded has all on.
fn services_of(hit: &Hit) -> Result<Services, StoreError> {
    hit.services
        .as_deref()
        .map_or_else(|| Ok(Services::default()), serde_json::from_str)
        .map_err(internal)
}

async fn refresh_in(
    tx: &mut WriteTx,
    refresh_token: &str,
    now: i64,
) -> Result<IssuedTokens, StoreError> {
    let hit = load(&mut **tx, refresh_token).await?;
    if let Some(err) = refusal(&hit, now) {
        return Err(refuse(tx, &hit, err).await);
    }
    if hit.purpose != PURPOSE_REFRESH && hit.purpose != PURPOSE_GRACE {
        return Err(StoreError::InvalidToken);
    }
    let grant = grant_bytes(&hit.grant_id)?;
    let plain = unseal(&hit, refresh_token)?;
    if hit.purpose == PURPOSE_REFRESH {
        mark_grace(tx, hit.seal_id, later(now, GRACE_TTL)?).await?;
        // The new pair replaces the old access seal, so the old access token stops opening.
        // A grace refresh keeps the access token the first rotation issued: a concurrent
        // refresh must not strand the client that got it.
        sqlx::query("DELETE FROM seals WHERE grant_id = ? AND purpose = ?")
            .bind(hit.grant_id.as_slice())
            .bind(PURPOSE_ACCESS)
            .execute(&mut **tx)
            .await
            .map_err(internal)?;
    }
    let issued = issue_pair(tx, &hit, &grant, plain.expose_secret(), now).await?;
    sweep_expired(tx, now).await?;
    Ok(issued)
}

async fn refuse(tx: &mut WriteTx, hit: &Hit, err: StoreError) -> StoreError {
    if matches!(err, StoreError::Expired)
        && let Err(drop_err) = drop_expired(tx, hit).await
    {
        return drop_err;
    }
    if matches!(err, StoreError::InvalidGrant)
        && let Err(revoke_err) = revoke(tx, &hit.grant_id).await
    {
        return revoke_err;
    }
    err
}

fn refusal(hit: &Hit, now: i64) -> Option<StoreError> {
    if hit.suspended {
        return Some(StoreError::Suspended);
    }
    if hit.status == STATUS_REVOKED || is_tombstone(&hit.purpose) {
        return Some(StoreError::InvalidGrant);
    }
    let expired = hit.expires_at.is_some_and(|expires| now >= expires);
    if hit.purpose == PURPOSE_GRACE && expired {
        return Some(StoreError::InvalidGrant);
    }
    if expired {
        return Some(StoreError::Expired);
    }
    None
}

fn is_tombstone(purpose: &str) -> bool {
    purpose == PURPOSE_SPENT || purpose == PURPOSE_CODE_SPENT
}

async fn load<'e>(db: impl sqlx::SqliteExecutor<'e>, token: &str) -> Result<Hit, StoreError> {
    let mut lookup = seal::lookup(token.as_bytes());
    let row = sqlx::query(
        "SELECT seals.id AS seal_id, seals.grant_id AS grant_id, seals.purpose AS purpose,
                seals.nonce AS nonce, seals.ciphertext AS ciphertext,
                seals.expires_at AS expires_at, grants.status AS status, grants.scope AS scope,
                grants.services AS services,
                accounts.id AS account_id, accounts.apple_id AS apple_id,
                accounts.suspended AS suspended
         FROM seals
         JOIN grants ON grants.id = seals.grant_id
         JOIN accounts ON accounts.id = grants.account_id
         WHERE seals.lookup = ?",
    )
    .bind(lookup.as_slice())
    .fetch_optional(db)
    .await;
    lookup.zeroize();
    let row = row.map_err(internal)?;
    let Some(row) = row else {
        return Err(StoreError::InvalidToken);
    };
    hit_from(&row).map_err(internal)
}

fn hit_from(row: &SqliteRow) -> Result<Hit, sqlx::Error> {
    Ok(Hit {
        seal_id: row.try_get("seal_id")?,
        grant_id: row.try_get("grant_id")?,
        purpose: row.try_get("purpose")?,
        nonce: row.try_get("nonce")?,
        ciphertext: row.try_get("ciphertext")?,
        expires_at: row.try_get("expires_at")?,
        status: row.try_get("status")?,
        scope: row.try_get("scope")?,
        services: row.try_get("services")?,
        apple_id: row.try_get("apple_id")?,
        account_id: row.try_get("account_id")?,
        suspended: row.try_get::<i64, _>("suspended")? != 0,
    })
}

async fn known_token(pool: &SqlitePool, token: &str) -> Result<bool, StoreError> {
    let mut lookup = seal::lookup(token.as_bytes());
    let found = sqlx::query_scalar::<_, i32>("SELECT 1 FROM seals WHERE lookup = ?")
        .bind(lookup.as_slice())
        .fetch_optional(pool)
        .await;
    lookup.zeroize();
    Ok(found.map_err(internal)?.is_some())
}

async fn sweep_expired(tx: &mut WriteTx, now: i64) -> Result<(), StoreError> {
    // Every write that issues a seal sweeps every grant. Expired ciphertext must not wait
    // for its own client. There is no background task. A call that only opens a token
    // writes nothing, so reads never take the write lock.
    sqlx::query(
        "DELETE FROM seals
         WHERE purpose IN (?, ?, ?)
           AND expires_at IS NOT NULL AND expires_at <= ?",
    )
    .bind(PURPOSE_CODE)
    .bind(PURPOSE_ACCESS)
    .bind(PURPOSE_REFRESH)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    sqlx::query(
        "UPDATE seals SET purpose = ?, ciphertext = NULL, nonce = NULL
         WHERE purpose = ? AND expires_at IS NOT NULL AND expires_at <= ?",
    )
    .bind(PURPOSE_SPENT)
    .bind(PURPOSE_GRACE)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    // A spent refresh or code older than the refresh lifetime cannot revoke anymore.
    // Dropping it bounds the lookup index; presenting it returns InvalidToken.
    if let Some(cutoff) = now.checked_sub(REFRESH_TTL) {
        sqlx::query("DELETE FROM seals WHERE purpose IN (?, ?) AND created_at <= ?")
            .bind(PURPOSE_SPENT)
            .bind(PURPOSE_CODE_SPENT)
            .bind(cutoff)
            .execute(&mut **tx)
            .await
            .map_err(internal)?;
    }
    Ok(())
}

async fn drop_expired(tx: &mut WriteTx, hit: &Hit) -> Result<(), StoreError> {
    match hit.purpose.as_str() {
        PURPOSE_CODE | PURPOSE_ACCESS | PURPOSE_REFRESH => delete_seal(tx, hit.seal_id).await,
        PURPOSE_GRACE => mark_spent(tx, hit.seal_id).await,
        _ => Ok(()),
    }
}

/// What a sign-up under the cap may also do: link the account to a user.
#[derive(Clone, Copy)]
struct Admission {
    cap: Option<usize>,
    link: Option<UserId>,
}

/// Finds or creates the account under the sign-up cap, then links it to the user.
///
/// A refusal here leaves nothing behind: the caller drops its transaction.
async fn admit(
    tx: &mut WriteTx,
    apple_id: &AppleId,
    now: i64,
    admission: Admission,
) -> Result<i64, StoreError> {
    let account = upsert_account(tx, apple_id, now, admission.cap).await?;
    if let Some(user) = admission.link {
        users::link_in(tx, user, account).await?;
    }
    Ok(account)
}

/// The account's row id. A new account is refused once `cap` accounts exist; one that
/// exists is always found. The count and the insert share one `BEGIN IMMEDIATE`
/// transaction, so two sign-ups cannot both take the last place.
async fn upsert_account(
    tx: &mut WriteTx,
    apple_id: &AppleId,
    now: i64,
    cap: Option<usize>,
) -> Result<i64, StoreError> {
    // `i64::MAX` stands for no cap; a cap that does not fit is no cap either.
    let cap = cap.map_or(i64::MAX, |cap| i64::try_from(cap).unwrap_or(i64::MAX));
    let row = sqlx::query(
        "INSERT INTO accounts (apple_id, created_at)
         SELECT ?1, ?2
         WHERE EXISTS (SELECT 1 FROM accounts WHERE apple_id = ?1)
            OR (SELECT COUNT(*) FROM accounts) < ?3
         ON CONFLICT (apple_id) DO UPDATE SET apple_id = excluded.apple_id
         RETURNING id, suspended",
    )
    .bind(apple_id.as_str())
    .bind(now)
    .bind(cap)
    .fetch_optional(&mut **tx)
    .await
    .map_err(internal)?
    .ok_or(StoreError::SignupsFull)?;
    if row.try_get::<i64, _>("suspended").map_err(internal)? != 0 {
        return Err(StoreError::Suspended);
    }
    row.try_get("id").map_err(internal)
}

async fn insert_seal(tx: &mut WriteTx, outgoing: &Outgoing<'_>) -> Result<(), StoreError> {
    let aad = associated_data(outgoing.apple_id, outgoing.grant);
    let sealed = seal::seal(
        &aad,
        outgoing.token.as_bytes(),
        outgoing.plaintext.as_bytes(),
    )
    .map_err(seal_to_store)?;
    sqlx::query(
        "INSERT INTO seals (grant_id, purpose, lookup, nonce, ciphertext, expires_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(outgoing.grant.as_slice())
    .bind(outgoing.purpose)
    .bind(sealed.lookup.as_slice())
    .bind(sealed.nonce.as_slice())
    .bind(sealed.ciphertext.as_slice())
    .bind(outgoing.expires_at)
    .bind(outgoing.now)
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    Ok(())
}

async fn issue_pair(
    tx: &mut WriteTx,
    hit: &Hit,
    grant: &[u8; 16],
    plaintext: &str,
    now: i64,
) -> Result<IssuedTokens, StoreError> {
    let access = mint(PREFIX_ACCESS)?;
    let refresh = mint(PREFIX_REFRESH)?;
    insert_seal(
        tx,
        &Outgoing {
            grant,
            apple_id: &hit.apple_id,
            purpose: PURPOSE_ACCESS,
            token: access.expose_secret(),
            plaintext,
            expires_at: Some(later(now, ACCESS_TTL)?),
            now,
        },
    )
    .await?;
    insert_seal(
        tx,
        &Outgoing {
            grant,
            apple_id: &hit.apple_id,
            purpose: PURPOSE_REFRESH,
            token: refresh.expose_secret(),
            plaintext,
            expires_at: Some(later(now, REFRESH_TTL)?),
            now,
        },
    )
    .await?;
    Ok(IssuedTokens {
        grant_id: GrantId(*grant),
        access,
        refresh,
        scope: Scope::parse(&hit.scope)?,
        expires_in: Duration::from_secs(u64::try_from(ACCESS_TTL).map_err(internal)?),
    })
}

async fn mark_code_spent(tx: &mut WriteTx, seal_id: i64) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE seals
         SET purpose = ?, ciphertext = NULL, nonce = NULL, expires_at = NULL
         WHERE id = ?",
    )
    .bind(PURPOSE_CODE_SPENT)
    .bind(seal_id)
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    Ok(())
}

async fn mark_spent(tx: &mut WriteTx, seal_id: i64) -> Result<(), StoreError> {
    sqlx::query("UPDATE seals SET purpose = ?, ciphertext = NULL, nonce = NULL WHERE id = ?")
        .bind(PURPOSE_SPENT)
        .bind(seal_id)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    Ok(())
}

async fn mark_grace(tx: &mut WriteTx, seal_id: i64, expires_at: i64) -> Result<(), StoreError> {
    sqlx::query("UPDATE seals SET purpose = ?, expires_at = ? WHERE id = ?")
        .bind(PURPOSE_GRACE)
        .bind(expires_at)
        .bind(seal_id)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    Ok(())
}

async fn delete_seal(tx: &mut WriteTx, seal_id: i64) -> Result<(), StoreError> {
    sqlx::query("DELETE FROM seals WHERE id = ?")
        .bind(seal_id)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    Ok(())
}

async fn revoke(tx: &mut WriteTx, grant_id: &[u8]) -> Result<(), StoreError> {
    sqlx::query("UPDATE grants SET status = ? WHERE id = ?")
        .bind(STATUS_REVOKED)
        .bind(grant_id)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    sqlx::query("UPDATE seals SET ciphertext = NULL, nonce = NULL WHERE grant_id = ?")
        .bind(grant_id)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    sqlx::query("DELETE FROM download_links WHERE grant_id = ?")
        .bind(grant_id)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    Ok(())
}

async fn record_failure(tx: &mut WriteTx, grant_id: &[u8], now: i64) -> Result<bool, StoreError> {
    let row =
        sqlx::query("SELECT status, failure_count, first_failure_at FROM grants WHERE id = ?")
            .bind(grant_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(internal)?;
    let Some(row) = row else {
        return Err(StoreError::InvalidGrant);
    };
    let status: String = row.try_get("status").map_err(internal)?;
    if status == STATUS_REVOKED {
        return Ok(true);
    }
    let count: i64 = row.try_get("failure_count").map_err(internal)?;
    let first: Option<i64> = row.try_get("first_failure_at").map_err(internal)?;
    let (count, first) = match first {
        Some(first) if count > 0 => (count.saturating_add(1), first),
        _ => (1, now),
    };
    if count >= FAILURES_TO_REVOKE && now.saturating_sub(first) >= FAILURE_WINDOW {
        revoke(tx, grant_id).await?;
        return Ok(true);
    }
    sqlx::query("UPDATE grants SET failure_count = ?, first_failure_at = ? WHERE id = ?")
        .bind(count)
        .bind(first)
        .bind(grant_id)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    Ok(false)
}

async fn record_success(tx: &mut WriteTx, grant_id: &[u8]) -> Result<(), StoreError> {
    let updated = sqlx::query(
        "UPDATE grants SET failure_count = 0, first_failure_at = NULL WHERE id = ? AND status = ?",
    )
    .bind(grant_id)
    .bind(STATUS_ACTIVE)
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    if updated.rows_affected() > 0 {
        return Ok(());
    }
    let exists = sqlx::query("SELECT id FROM grants WHERE id = ?")
        .bind(grant_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(internal)?;
    if exists.is_none() {
        return Err(StoreError::InvalidGrant);
    }
    Ok(())
}

fn unseal(hit: &Hit, token: &str) -> Result<SecretString, StoreError> {
    let grant = grant_bytes(&hit.grant_id)?;
    let nonce = nonce_bytes(hit.nonce.as_deref())?;
    let Some(ciphertext) = hit.ciphertext.as_deref() else {
        return Err(internal(StoreFault("seal has no ciphertext")));
    };
    let sealed = seal::Sealed {
        lookup: [0; 32],
        nonce,
        ciphertext: ciphertext.to_vec(),
    };
    let aad = associated_data(&hit.apple_id, &grant);
    seal::open(&aad, token.as_bytes(), &sealed).map_err(seal_to_store)
}

fn associated_data(apple_id: &str, grant: &[u8; 16]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(apple_id.len() + 1 + grant.len());
    aad.extend_from_slice(apple_id.as_bytes());
    aad.push(0xff);
    aad.extend_from_slice(grant);
    aad
}

fn grant_bytes(bytes: &[u8]) -> Result<[u8; 16], StoreError> {
    bytes
        .try_into()
        .map_err(|_| internal(StoreFault("grant id is not 16 bytes")))
}

fn nonce_bytes(bytes: Option<&[u8]>) -> Result<[u8; 12], StoreError> {
    let Some(bytes) = bytes else {
        return Err(internal(StoreFault("seal has no nonce")));
    };
    bytes
        .try_into()
        .map_err(|_| internal(StoreFault("nonce is not 12 bytes")))
}

fn seal_to_store(err: seal::SealError) -> StoreError {
    match err {
        seal::SealError::Random => internal(err),
        seal::SealError::Authentication | seal::SealError::Plaintext => StoreError::InvalidToken,
    }
}

fn mint(prefix: &str) -> Result<SecretString, StoreError> {
    let mut bytes = random_bytes::<32>()?;
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    bytes.zeroize();
    Ok(SecretString::from(format!("{prefix}{body}")))
}

fn random_bytes<const N: usize>() -> Result<[u8; N], StoreError> {
    let mut bytes = [0u8; N];
    if let Err(err) = getrandom::fill(&mut bytes) {
        bytes.zeroize();
        return Err(internal(err));
    }
    Ok(bytes)
}

fn unix(now: SystemTime) -> Result<i64, StoreError> {
    let secs = now.duration_since(UNIX_EPOCH).map_err(internal)?.as_secs();
    i64::try_from(secs).map_err(internal)
}

fn later(now: i64, ttl: i64) -> Result<i64, StoreError> {
    now.checked_add(ttl)
        .ok_or_else(|| internal(StoreFault("expiry does not fit")))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use ibridge_auth::{AuthError, Credentials, ServiceCheck, ValidationReport, Validator};
    use ibridge_core::AppleId;
    use secrecy::{ExposeSecret, SecretString};
    use sqlx::Row;
    use sqlx::SqlitePool;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::{IssuedTokens, Scope, Store, StoreError};

    const ASP: &str = "abcd-efgh-ijkl-mnop";

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000 + secs)
    }

    async fn seal_code(store: &Store, now: SystemTime) -> super::IssuedCode {
        let apple = AppleId::try_from("ada@icloud.com").unwrap();
        store
            .seal_under_code(
                &apple,
                &SecretString::from(ASP),
                Scope::ReadWrite,
                now,
                None,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn address_spellings_that_differ_only_in_case_share_one_account_and_signup_slot() {
        let store = Store::memory().await.unwrap().with_signup_cap(1);
        for spelling in ["Ada@icloud.com", "ada@icloud.com", "ADA@iCloud.com"] {
            let apple = AppleId::try_from(spelling).unwrap();
            store
                .seal_under_code(
                    &apple,
                    &SecretString::from(ASP),
                    Scope::ReadWrite,
                    at(0),
                    None,
                )
                .await
                .unwrap_or_else(|error| panic!("{spelling} is the one account, got {error:?}"));
        }
        let accounts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM accounts")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(accounts, 1, "one account, one sign-up slot");
    }

    async fn exchange(store: &Store, now: SystemTime) -> IssuedTokens {
        let code = seal_code(store, now).await;
        store
            .exchange_code(code.code.expose_secret(), now)
            .await
            .unwrap()
    }

    async fn purposes(store: &Store) -> Vec<String> {
        sqlx::query_scalar("SELECT purpose FROM seals ORDER BY purpose")
            .fetch_all(&store.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn schema_migration_creates_store_tables() {
        let store = Store::memory().await.unwrap();
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert_eq!(
            names,
            vec![
                "accounts".to_owned(),
                "download_links".to_owned(),
                "grants".to_owned(),
                "seals".to_owned(),
                "stripe_events".to_owned(),
                "users".to_owned(),
            ],
            "migration must create the credential and user tables"
        );
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(
            version, 5,
            "the schema records user_version so a later package can migrate"
        );
        let temp = TempDb::new();
        let opened = Store::open(&temp.path()).await.unwrap();
        drop(opened);
        let opened = Store::open(&temp.path())
            .await
            .expect("a recorded schema version opens again");
        let again: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&opened.pool)
            .await
            .unwrap();
        assert_eq!(again, 5, "opening an existing database keeps user_version");
    }

    #[tokio::test]
    async fn a_version_1_database_gains_the_suspended_column() {
        let temp = TempDb::new();
        let options = SqliteConnectOptions::new()
            .filename(temp.path())
            .create_if_missing(true);
        let old = SqlitePoolOptions::new()
            .connect_with(options)
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(
            "CREATE TABLE accounts (id INTEGER PRIMARY KEY AUTOINCREMENT, apple_id TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL);
             CREATE TABLE grants (id BLOB NOT NULL PRIMARY KEY, account_id INTEGER NOT NULL, kind TEXT NOT NULL, name TEXT, scope TEXT NOT NULL, status TEXT NOT NULL, failure_count INTEGER NOT NULL DEFAULT 0, first_failure_at INTEGER, created_at INTEGER NOT NULL);
             INSERT INTO accounts (apple_id, created_at) VALUES ('ada@icloud.com', 1);
             PRAGMA user_version = 1;"
                .to_owned(),
        ))
        .execute(&old)
        .await
        .unwrap();
        old.close().await;

        let store = Store::open(&temp.path()).await.unwrap();

        let suspended: i64 = sqlx::query_scalar("SELECT suspended FROM accounts")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(suspended, 0, "an account that existed is not suspended");
        store.ready().await.expect("the upgraded database is ready");
        assert_user_tables(&store).await;
    }

    #[tokio::test]
    async fn a_version_2_database_gains_grant_services_and_reads_them_as_all_on() {
        let temp = TempDb::new();
        let options = SqliteConnectOptions::new()
            .filename(temp.path())
            .create_if_missing(true);
        let old = SqlitePoolOptions::new()
            .connect_with(options)
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(
            "CREATE TABLE accounts (id INTEGER PRIMARY KEY AUTOINCREMENT, apple_id TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL, suspended INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE grants (id BLOB NOT NULL PRIMARY KEY, account_id INTEGER NOT NULL, kind TEXT NOT NULL, name TEXT, scope TEXT NOT NULL, status TEXT NOT NULL, failure_count INTEGER NOT NULL DEFAULT 0, first_failure_at INTEGER, created_at INTEGER NOT NULL);
             INSERT INTO accounts (apple_id, created_at) VALUES ('ada@icloud.com', 1);
             INSERT INTO grants (id, account_id, kind, scope, status, created_at) VALUES (x'00', 1, 'oauth', 'read', 'active', 1);
             PRAGMA user_version = 2;"
                .to_owned(),
        ))
        .execute(&old)
        .await
        .unwrap();
        old.close().await;

        let store = Store::open(&temp.path()).await.unwrap();

        let services: Option<String> = sqlx::query_scalar("SELECT services FROM grants")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(
            services, None,
            "a grant that existed has no recorded services"
        );
        store.ready().await.expect("the upgraded database is ready");
        assert_user_tables(&store).await;
    }

    /// The upgraded database has both version 4 tables, and a user can link to an old account.
    async fn assert_user_tables(store: &Store) {
        for table in ["users", "stripe_events"] {
            let found: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
            )
            .bind(table)
            .fetch_one(&store.pool)
            .await
            .unwrap();
            assert_eq!(found, 1, "the upgrade must create {table}");
        }
        let user = store
            .upsert_user("uid-1", "sub-1", None)
            .await
            .expect("a user can be stored in the upgraded database");
        assert_eq!(user.account, None);
    }

    #[tokio::test]
    async fn a_version_3_database_gains_the_user_tables() {
        let temp = TempDb::new();
        let options = SqliteConnectOptions::new()
            .filename(temp.path())
            .create_if_missing(true);
        let old = SqlitePoolOptions::new()
            .connect_with(options)
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(
            "CREATE TABLE accounts (id INTEGER PRIMARY KEY AUTOINCREMENT, apple_id TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL, suspended INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts (apple_id, created_at) VALUES ('ada@icloud.com', 1);
             PRAGMA user_version = 3;"
                .to_owned(),
        ))
        .execute(&old)
        .await
        .unwrap();
        old.close().await;

        let store = Store::open(&temp.path()).await.unwrap();

        store.ready().await.expect("the upgraded database is ready");
        assert_user_tables(&store).await;
        let accounts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM accounts")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(accounts, 1, "the upgrade keeps the accounts it found");
    }

    #[tokio::test]
    async fn the_upgrade_script_and_the_fresh_schema_make_the_same_user_tables() {
        let fresh = Store::memory().await.unwrap();
        let upgraded = empty_pool().await;
        super::apply_schema_script(&upgraded, super::UPGRADE_3_TO_4, 4)
            .await
            .unwrap();
        let definitions = |pool: SqlitePool| async move {
            let rows: Vec<String> = sqlx::query_scalar(
                "SELECT sql FROM sqlite_master WHERE name IN ('users', 'stripe_events') ORDER BY name",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            rows.iter()
                .map(|sql| sql.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>()
        };
        let from_fresh = definitions(fresh.pool.clone()).await;
        assert_eq!(from_fresh.len(), 2, "fresh schema has both tables");
        assert_eq!(
            from_fresh,
            definitions(upgraded).await,
            "schema.sql and UPGRADE_3_TO_4 must agree"
        );
    }

    #[tokio::test]
    async fn the_upgrade_script_and_the_fresh_schema_make_the_same_download_link_table() {
        let fresh = Store::memory().await.unwrap();
        let upgraded = empty_pool().await;
        super::apply_schema_script(&upgraded, super::UPGRADE_4_TO_5, 5)
            .await
            .unwrap();
        let definitions = |pool: SqlitePool| async move {
            let rows: Vec<String> = sqlx::query_scalar(
                "SELECT sql FROM sqlite_master WHERE tbl_name = 'download_links' AND sql IS NOT NULL ORDER BY name",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            rows.iter()
                .map(|sql| sql.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>()
        };
        let from_fresh = definitions(fresh.pool.clone()).await;
        assert_eq!(from_fresh.len(), 3, "the table and its two indexes");
        assert_eq!(
            from_fresh,
            definitions(upgraded).await,
            "schema.sql and UPGRADE_4_TO_5 must agree"
        );
    }

    async fn empty_pool() -> SqlitePool {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .unwrap()
            .foreign_keys(true);
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn schema_indexes_expiry_for_the_global_sweep() {
        let store = Store::memory().await.unwrap();
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'seals_by_expiry'",
        )
        .fetch_all(&store.pool)
        .await
        .unwrap();
        assert_eq!(
            names,
            vec!["seals_by_expiry".to_owned()],
            "sweeps filter on expires_at and need an index"
        );
    }

    #[tokio::test]
    async fn failed_schema_script_leaves_no_tables_and_version_zero() {
        let pool = empty_pool().await;
        let script = "CREATE TABLE kept (id INTEGER PRIMARY KEY);\nNOT SQL;\n";
        let failed = super::apply_schema_script(&pool, script, 7).await;
        assert!(
            failed.is_err(),
            "a script with a bad statement must fail, got {failed:?}"
        );
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(
            names.is_empty(),
            "a failed migration must not leave tables, got {names:?}"
        );
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(version, 0, "a failed migration must not bump user_version");
    }

    #[tokio::test]
    async fn code_seal_then_exchange_reseals_under_access_and_refresh_and_deletes_code() {
        let store = Store::memory().await.unwrap();
        let now = at(0);
        let code = seal_code(&store, now).await;
        let code_secret = code.code.expose_secret().to_owned();
        let tokens = store.exchange_code(&code_secret, now).await.unwrap();
        assert_eq!(
            purposes(&store).await,
            vec![
                "access".to_owned(),
                "code_spent".to_owned(),
                "refresh".to_owned()
            ],
            "the code seal becomes a tombstone and the tokens remain"
        );
        let spent: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT ciphertext FROM seals WHERE purpose = 'code_spent'")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert!(spent.is_none(), "exchange must delete the code ciphertext");
        let opened = store
            .open_for_call(tokens.access.expose_secret(), now)
            .await
            .unwrap();
        assert_eq!(opened.secret.expose_secret(), ASP);
        let rotated = store
            .refresh(tokens.refresh.expose_secret(), now)
            .await
            .unwrap();
        let from_refresh = store
            .open_for_call(rotated.access.expose_secret(), now)
            .await
            .unwrap();
        assert_eq!(from_refresh.secret.expose_secret(), ASP);
    }

    #[tokio::test]
    async fn revoke_if_code_spent_leaves_a_live_code_alone() {
        let store = Store::memory().await.unwrap();
        let now = at(0);
        let code = seal_code(&store, now).await;
        let code_secret = code.code.expose_secret().to_owned();
        store.revoke_if_code_spent(&code_secret).await.unwrap();
        store.revoke_if_code_spent("ibc_unknown").await.unwrap();
        let tokens = store.exchange_code(&code_secret, now).await;
        assert!(tokens.is_ok(), "a live code still exchanges: {tokens:?}");
    }

    #[tokio::test]
    async fn replayed_code_revokes_issued_tokens() {
        let store = Store::memory().await.unwrap();
        let now = at(0);
        let code = seal_code(&store, now).await;
        let code_secret = code.code.expose_secret().to_owned();
        let tokens = store.exchange_code(&code_secret, now).await.unwrap();
        let again = store.exchange_code(&code_secret, now).await;
        assert!(
            matches!(again, Err(StoreError::InvalidGrant)),
            "replaying a code revokes the grant, got {again:?}"
        );
        let opened = store
            .open_for_call(tokens.access.expose_secret(), now)
            .await;
        assert!(
            matches!(opened, Err(StoreError::InvalidGrant)),
            "tokens issued from a replayed code must die, got {opened:?}"
        );
        let refreshed = store.refresh(tokens.refresh.expose_secret(), now).await;
        assert!(
            matches!(refreshed, Err(StoreError::InvalidGrant)),
            "the refresh token issued from a replayed code must die, got {refreshed:?}"
        );
    }

    #[tokio::test]
    async fn unknown_token_does_not_wipe_expired_ciphertext() {
        let store = Store::memory().await.unwrap();
        let code = seal_code(&store, at(0)).await;
        let bogus = store.open_for_call("iba_not-a-real-token", at(60)).await;
        assert!(
            matches!(bogus, Err(StoreError::InvalidToken)),
            "an unknown token is rejected, got {bogus:?}"
        );
        let left: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM seals WHERE ciphertext IS NOT NULL")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(
            left, 1,
            "a bogus token must not commit a sweep of other rows"
        );
        let expired = store.exchange_code(code.code.expose_secret(), at(60)).await;
        assert!(
            matches!(expired, Err(StoreError::Expired)),
            "the expired code is still expired, got {expired:?}"
        );
        let left: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM seals WHERE ciphertext IS NOT NULL")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(
            left, 0,
            "presenting the expired code deletes its ciphertext"
        );
    }

    #[tokio::test]
    async fn expired_access_row_is_deleted() {
        let store = Store::memory().await.unwrap();
        let tokens = exchange(&store, at(0)).await;
        let expired = store
            .open_for_call(tokens.access.expose_secret(), at(3600))
            .await;
        assert!(
            matches!(expired, Err(StoreError::Expired)),
            "the access token is expired, got {expired:?}"
        );
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM seals WHERE purpose = 'access'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(
            rows, 0,
            "an expired access row is deleted, not kept with null ciphertext"
        );
    }

    #[tokio::test]
    async fn code_expires_after_60s() {
        let store = Store::memory().await.unwrap();
        let now = at(0);
        let code = seal_code(&store, now).await;
        let expired = store.exchange_code(code.code.expose_secret(), at(60)).await;
        assert!(
            matches!(expired, Err(StoreError::Expired)),
            "a code dies at 60 seconds, got {expired:?}"
        );
        let fresh = seal_code(&store, now).await;
        store
            .exchange_code(fresh.code.expose_secret(), at(59))
            .await
            .expect("a code still exchanges one second before 60");
    }

    #[tokio::test]
    async fn access_token_expires_after_1h() {
        let store = Store::memory().await.unwrap();
        let tokens = exchange(&store, at(0)).await;
        store
            .open_for_call(tokens.access.expose_secret(), at(3599))
            .await
            .expect("access token works through 3599 seconds");
        let expired = store
            .open_for_call(tokens.access.expose_secret(), at(3600))
            .await;
        assert!(
            matches!(expired, Err(StoreError::Expired)),
            "access token dies at one hour, got {expired:?}"
        );
    }

    #[tokio::test]
    async fn refresh_expires_after_90_days_unused() {
        let store = Store::memory().await.unwrap();
        let live = exchange(&store, at(0)).await;
        let ninety_days = 90 * 24 * 60 * 60;
        store
            .refresh(live.refresh.expose_secret(), at(ninety_days - 1))
            .await
            .expect("refresh works one second before 90 days");
        let stale = exchange(&store, at(0)).await;
        let expired = store
            .refresh(stale.refresh.expose_secret(), at(ninety_days))
            .await;
        assert!(
            matches!(expired, Err(StoreError::Expired)),
            "an unused refresh token dies at 90 days, got {expired:?}"
        );
    }

    #[tokio::test]
    async fn access_opens_for_call_only() {
        let store = Store::memory().await.unwrap();
        let tokens = exchange(&store, at(0)).await;
        let access = tokens.access.expose_secret();
        let first = store.open_for_call(access, at(1)).await.unwrap();
        let second = store.open_for_call(access, at(2)).await.unwrap();
        assert_eq!(first.secret.expose_secret(), ASP);
        assert_eq!(second.secret.expose_secret(), ASP);
        let blobs: Vec<Vec<u8>> =
            sqlx::query_scalar("SELECT ciphertext FROM seals WHERE ciphertext IS NOT NULL")
                .fetch_all(&store.pool)
                .await
                .unwrap();
        assert!(
            blobs.iter().all(|blob| !blob
                .windows(ASP.len())
                .any(|window| window == ASP.as_bytes())),
            "opening for a call must not write the password into the database"
        );
        assert_eq!(
            purposes(&store)
                .await
                .into_iter()
                .filter(|purpose| purpose == "access")
                .count(),
            1,
            "opening does not consume or duplicate the access seal"
        );
    }

    #[tokio::test]
    async fn refresh_rotates_and_keeps_grace_copy_2min() {
        let store = Store::memory().await.unwrap();
        let first = exchange(&store, at(0)).await;
        let second = store
            .refresh(first.refresh.expose_secret(), at(10))
            .await
            .unwrap();
        let third = store
            .refresh(first.refresh.expose_secret(), at(10 + 119))
            .await
            .expect("the previous refresh still works inside two minutes");
        store
            .open_for_call(second.access.expose_secret(), at(10 + 119))
            .await
            .expect("the first rotation's access token still opens");
        store
            .open_for_call(third.access.expose_secret(), at(10 + 119))
            .await
            .expect("the grace rotation's access token opens");
        store
            .refresh(second.refresh.expose_secret(), at(10 + 119))
            .await
            .expect("the rotated refresh token stays valid");
    }

    #[tokio::test]
    async fn refresh_reuse_after_grace_revokes_grant() {
        let store = Store::memory().await.unwrap();
        let first = exchange(&store, at(0)).await;
        let second = store
            .refresh(first.refresh.expose_secret(), at(10))
            .await
            .unwrap();
        let reused = store
            .refresh(first.refresh.expose_secret(), at(10 + 121))
            .await;
        assert!(
            matches!(reused, Err(StoreError::InvalidGrant)),
            "reuse after the grace window revokes the grant, got {reused:?}"
        );
        let rotated = store
            .refresh(second.refresh.expose_secret(), at(10 + 121))
            .await;
        assert!(
            matches!(rotated, Err(StoreError::InvalidGrant)),
            "revocation kills the rotated refresh token too, got {rotated:?}"
        );
        let opened = store
            .open_for_call(second.access.expose_secret(), at(10 + 121))
            .await;
        assert!(
            matches!(opened, Err(StoreError::InvalidGrant)),
            "revocation kills the access token too, got {opened:?}"
        );
    }

    #[tokio::test]
    async fn read_call_takes_no_write_lock() {
        let temp = TempDb::new();
        let store = Store::open(&temp.path()).await.unwrap();
        let code = seal_code(&store, at(0)).await;
        let issued = store
            .exchange_code(code.code.expose_secret(), at(1))
            .await
            .unwrap();

        // Another writer holds SQLite's write lock, as a sign-in or a refresh would.
        let writer = super::begin(&store.pool).await.unwrap();
        let opened = tokio::time::timeout(
            Duration::from_secs(1),
            store.open_for_call(issued.access.expose_secret(), at(2)),
        )
        .await;
        drop(writer);

        let call = opened
            .expect("a call did not wait on the write lock")
            .expect("the token opens");
        assert_eq!(call.apple_id.as_str(), "ada@icloud.com");
    }

    struct TempDb {
        dir: std::path::PathBuf,
    }

    impl TempDb {
        fn new() -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("ibridge-store-{nanos}"));
            std::fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }

        fn path(&self) -> std::path::PathBuf {
            self.dir.join("store.db")
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn temp_db_dir_is_removed_on_drop() {
        let temp = TempDb::new();
        let dir = temp.dir.clone();
        assert!(dir.is_dir(), "the store directory exists at {dir:?}");
        drop(temp);
        assert!(
            !dir.exists(),
            "dropping the guard must remove {dir:?} even when a test fails"
        );
    }

    #[tokio::test]
    async fn concurrent_refresh_both_succeed_within_grace() {
        let temp = TempDb::new();
        let store = Store::open(&temp.path()).await.unwrap();
        let tokens = exchange(&store, at(0)).await;
        let refresh = tokens.refresh.expose_secret().to_owned();
        let left = store.clone();
        let right = store.clone();
        let (first, second) = tokio::join!(
            left.refresh(&refresh, at(5)),
            right.refresh(&refresh, at(5)),
        );
        let first = first.expect("one concurrent refresh succeeds");
        let second = second.expect("the other concurrent refresh succeeds");
        assert_ne!(
            first.access.expose_secret(),
            second.access.expose_secret(),
            "each refresh issues its own access token"
        );
        store
            .open_for_call(first.access.expose_secret(), at(5))
            .await
            .expect("first access token opens");
        store
            .open_for_call(second.access.expose_secret(), at(5))
            .await
            .expect("second access token opens");
        store
            .refresh(first.refresh.expose_secret(), at(6))
            .await
            .expect("first refresh token rotates");
        store
            .refresh(second.refresh.expose_secret(), at(6))
            .await
            .expect("second refresh token rotates");
    }

    const FIFTEEN_MIN: u64 = 15 * 60;

    #[tokio::test]
    async fn three_auth_failures_over_15min_revoke_grant() {
        let store = Store::memory().await.unwrap();
        let tokens = exchange(&store, at(0)).await;
        let other = exchange(&store, at(0)).await;
        store
            .note_auth_failure(tokens.grant_id, at(0))
            .await
            .unwrap();
        store
            .note_auth_failure(tokens.grant_id, at(60))
            .await
            .unwrap();
        let still = store
            .refresh(tokens.refresh.expose_secret(), at(FIFTEEN_MIN - 1))
            .await;
        assert!(
            still.is_ok(),
            "two failures do not revoke the grant, got {still:?}"
        );
        let still = still.unwrap();
        store
            .note_auth_failure(tokens.grant_id, at(FIFTEEN_MIN))
            .await
            .unwrap();
        let revoked = store
            .refresh(still.refresh.expose_secret(), at(FIFTEEN_MIN))
            .await;
        assert!(
            matches!(revoked, Err(StoreError::InvalidGrant)),
            "the third failure at 15 minutes revokes the grant, got {revoked:?}"
        );
        let opened = store
            .open_for_call(still.access.expose_secret(), at(FIFTEEN_MIN))
            .await;
        assert!(
            matches!(opened, Err(StoreError::InvalidGrant)),
            "revocation kills the access token too, got {opened:?}"
        );
        store
            .refresh(other.refresh.expose_secret(), at(FIFTEEN_MIN))
            .await
            .expect("another grant is unaffected");
    }

    #[tokio::test]
    async fn failures_within_15min_do_not_revoke() {
        let store = Store::memory().await.unwrap();
        let tokens = exchange(&store, at(0)).await;
        store
            .note_auth_failure(tokens.grant_id, at(0))
            .await
            .unwrap();
        store
            .note_auth_failure(tokens.grant_id, at(1))
            .await
            .unwrap();
        store
            .note_auth_failure(tokens.grant_id, at(FIFTEEN_MIN - 1))
            .await
            .unwrap();
        store
            .refresh(tokens.refresh.expose_secret(), at(FIFTEEN_MIN - 1))
            .await
            .expect("three failures inside 15 minutes do not revoke");
    }

    #[tokio::test]
    async fn success_resets_failure_count() {
        let store = Store::memory().await.unwrap();
        let tokens = exchange(&store, at(0)).await;
        store
            .note_auth_failure(tokens.grant_id, at(0))
            .await
            .unwrap();
        store
            .note_auth_failure(tokens.grant_id, at(60))
            .await
            .unwrap();
        store.note_auth_success(tokens.grant_id).await.unwrap();
        store
            .note_auth_failure(tokens.grant_id, at(120))
            .await
            .unwrap();
        store
            .note_auth_failure(tokens.grant_id, at(180))
            .await
            .unwrap();
        store
            .note_auth_failure(tokens.grant_id, at(120 + FIFTEEN_MIN - 1))
            .await
            .unwrap();
        store
            .refresh(tokens.refresh.expose_secret(), at(120 + FIFTEEN_MIN - 1))
            .await
            .expect("a success starts the 15 minute span over");
    }

    #[tokio::test]
    async fn revoked_grant_refresh_invalid_grant() {
        let store = Store::memory().await.unwrap();
        let tokens = exchange(&store, at(0)).await;
        for at_secs in [0, 60, FIFTEEN_MIN] {
            store
                .note_auth_failure(tokens.grant_id, at(at_secs))
                .await
                .unwrap();
        }
        let refreshed = store
            .refresh(tokens.refresh.expose_secret(), at(FIFTEEN_MIN))
            .await;
        assert!(
            matches!(refreshed, Err(StoreError::InvalidGrant)),
            "a revoked grant's refresh token is invalid_grant, got {refreshed:?}"
        );
        let again = store
            .refresh(tokens.refresh.expose_secret(), at(FIFTEEN_MIN + 1))
            .await;
        assert!(
            matches!(again, Err(StoreError::InvalidGrant)),
            "the revoked grant stays revoked, got {again:?}"
        );
    }

    struct FixedValidator {
        result: Result<ValidationReport, AuthError>,
    }

    impl Validator for FixedValidator {
        #[expect(
            clippy::unused_async_trait_impl,
            reason = "the scripted validator returns a prepared report"
        )]
        async fn validate(&self) -> Result<ValidationReport, AuthError> {
            self.result.clone()
        }
    }

    fn accepted_report() -> ValidationReport {
        ValidationReport {
            mail: ServiceCheck::Ok,
            calendar: ServiceCheck::Failed {
                reason: "calendar is off".to_owned(),
            },
            contacts: ServiceCheck::Failed {
                reason: "contacts are off".to_owned(),
            },
        }
    }

    fn rejected_report() -> ValidationReport {
        ValidationReport {
            mail: ServiceCheck::Failed {
                reason: "mail is off".to_owned(),
            },
            calendar: ServiceCheck::Failed {
                reason: "calendar is off".to_owned(),
            },
            contacts: ServiceCheck::Failed {
                reason: "contacts are off".to_owned(),
            },
        }
    }

    fn validator_for(password: &str) -> FixedValidator {
        FixedValidator {
            result: if password == ASP {
                Ok(accepted_report())
            } else {
                Ok(rejected_report())
            },
        }
    }

    async fn check(apple: &str, asp: &str) -> Result<super::ValidatedCredentials, StoreError> {
        let id = AppleId::try_from(apple).unwrap();
        super::ValidatedCredentials::from_check(
            Credentials::new(id, SecretString::from(asp)),
            |credentials| credentials.with_secret(validator_for),
        )
        .await
    }

    async fn mint_key(store: &Store, apple: &str, asp: &str, scope: Scope) -> super::ApiKey {
        let id = AppleId::try_from(apple).unwrap();
        let expected = asp.to_owned();
        let validated = super::ValidatedCredentials::from_check(
            Credentials::new(id, SecretString::from(asp)),
            move |credentials| {
                let seen = credentials.with_secret(ToOwned::to_owned);
                FixedValidator {
                    result: if seen == expected {
                        Ok(accepted_report())
                    } else {
                        Ok(rejected_report())
                    },
                }
            },
        )
        .await
        .unwrap();
        store
            .mint_api_key(&validated, "laptop", scope, at(0), None)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn mint_requires_validated_asp() {
        let store = Store::memory().await.unwrap();
        let denied = check("ada@icloud.com", "zzzz-zzzz-zzzz-zzzz").await;
        assert!(
            matches!(denied, Err(StoreError::Rejected)),
            "a password no service accepts is rejected, got {denied:?}"
        );
        let broken = super::ValidatedCredentials::from_check(
            Credentials::new(
                AppleId::try_from("ada@icloud.com").unwrap(),
                SecretString::from(ASP),
            ),
            |_credentials| FixedValidator {
                result: Err(AuthError::Validation),
            },
        )
        .await;
        assert!(
            matches!(broken, Err(StoreError::Rejected)),
            "a validator that cannot run is rejected, got {broken:?}"
        );
        let stored = purposes(&store).await;
        assert!(
            stored.iter().all(|purpose| purpose != "api_key"),
            "a rejected mint must not store an api key, got {stored:?}"
        );
        let validated = check("ada@icloud.com", ASP)
            .await
            .expect("one accepting service is enough to mint");
        let minted = store
            .mint_api_key(&validated, "laptop", Scope::ReadWrite, at(0), None)
            .await
            .unwrap();
        assert!(
            minted.key.expose_secret().starts_with("ibr_"),
            "api keys use the ibr_ prefix"
        );
        let opened = store
            .open_for_call(minted.key.expose_secret(), at(1))
            .await
            .unwrap();
        assert_eq!(
            opened.secret.expose_secret(),
            ASP,
            "the sealed password is the one the check saw"
        );
    }

    #[tokio::test]
    async fn apikey_opens_only_its_copy() {
        let store = Store::memory().await.unwrap();
        let ada = mint_key(&store, "ada@icloud.com", ASP, Scope::ReadWrite).await;
        let bea = mint_key(
            &store,
            "bea@icloud.com",
            "zzzz-zzzz-zzzz-zzzz",
            Scope::ReadWrite,
        )
        .await;
        let first = store
            .open_for_call(ada.key.expose_secret(), at(1))
            .await
            .unwrap();
        let second = store
            .open_for_call(ada.key.expose_secret(), at(2))
            .await
            .unwrap();
        assert_eq!(first.secret.expose_secret(), ASP);
        assert_eq!(second.secret.expose_secret(), ASP);
        let other = store
            .open_for_call(bea.key.expose_secret(), at(2))
            .await
            .unwrap();
        assert_eq!(other.secret.expose_secret(), "zzzz-zzzz-zzzz-zzzz");
        let later = 90 * 24 * 60 * 60 * 2;
        store
            .open_for_call(ada.key.expose_secret(), at(later))
            .await
            .expect("an api key does not expire on its own");
    }

    #[tokio::test]
    async fn revoked_apikey_rejected() {
        let store = Store::memory().await.unwrap();
        let key = mint_key(&store, "ada@icloud.com", ASP, Scope::ReadWrite).await;
        for at_secs in [0, 60, FIFTEEN_MIN] {
            store
                .note_auth_failure(key.grant_id, at(at_secs))
                .await
                .unwrap();
        }
        let opened = store
            .open_for_call(key.key.expose_secret(), at(FIFTEEN_MIN))
            .await;
        assert!(
            matches!(opened, Err(StoreError::InvalidGrant)),
            "a revoked api key is rejected, got {opened:?}"
        );
    }

    #[tokio::test]
    async fn apikey_scope_read_only() {
        let store = Store::memory().await.unwrap();
        let key = mint_key(&store, "ada@icloud.com", ASP, Scope::Read).await;
        let opened = store
            .open_for_call(key.key.expose_secret(), at(1))
            .await
            .unwrap();
        assert_eq!(opened.scope, Scope::Read);
        assert_eq!(opened.secret.expose_secret(), ASP);
        let write = mint_key(&store, "ada@icloud.com", ASP, Scope::ReadWrite).await;
        let opened = store
            .open_for_call(write.key.expose_secret(), at(1))
            .await
            .unwrap();
        assert_eq!(opened.scope, Scope::ReadWrite);
    }

    #[tokio::test]
    async fn db_dump_plus_config_decrypts_nothing() {
        let store = Store::memory().await.unwrap();
        let tokens = exchange(&store, at(0)).await;
        let grace = tokens.refresh.expose_secret().to_owned();
        let rotated = store.refresh(&grace, at(10)).await.unwrap();
        let pending = seal_code(&store, at(10)).await;
        let key = mint_key(&store, "ada@icloud.com", ASP, Scope::ReadWrite).await;
        let opened = store
            .open_for_call(rotated.access.expose_secret(), at(11))
            .await
            .unwrap();
        assert_eq!(opened.secret.expose_secret(), ASP);
        // The access token the refresh replaced has no seal left, so it is not a sample.
        let samples = [
            grace,
            rotated.access.expose_secret().to_owned(),
            rotated.refresh.expose_secret().to_owned(),
            pending.code.expose_secret().to_owned(),
            key.key.expose_secret().to_owned(),
        ];
        let rows = sqlx::query("SELECT lookup, nonce, ciphertext FROM seals")
            .fetch_all(&store.pool)
            .await
            .unwrap();
        assert!(
            rows.len() >= samples.len(),
            "the dump must include the code, access, refresh, grace and api-key seals"
        );
        for token in &samples {
            let wrong = super::seal::lookup_with_info(token.as_bytes(), super::seal::SEAL_INFO);
            let right = super::seal::lookup_with_info(token.as_bytes(), super::seal::LOOKUP_INFO);
            let mut found = false;
            for row in &rows {
                let lookup: Vec<u8> = row.try_get("lookup").unwrap();
                assert_ne!(
                    lookup.as_slice(),
                    wrong.as_slice(),
                    "storing the lookup under ibridge-seal-v1 would make it the encryption key"
                );
                if lookup.as_slice() == right.as_slice() {
                    found = true;
                }
            }
            assert!(
                found,
                "each token must have a lookup row under ibridge-lookup-v1"
            );
        }
        for row in &rows {
            let lookup: Vec<u8> = row.try_get("lookup").unwrap();
            let nonce: Option<Vec<u8>> = row.try_get("nonce").unwrap();
            let ciphertext: Option<Vec<u8>> = row.try_get("ciphertext").unwrap();
            for blob in [
                &lookup,
                nonce.as_deref().unwrap_or(&[]),
                ciphertext.as_deref().unwrap_or(&[]),
            ] {
                assert!(
                    !blob
                        .windows(ASP.len())
                        .any(|window| window == ASP.as_bytes()),
                    "the database must not contain the password"
                );
            }
            let (Some(nonce), Some(ciphertext)) = (nonce, ciphertext) else {
                continue;
            };
            let sealed = super::seal::Sealed {
                lookup: lookup.as_slice().try_into().unwrap(),
                nonce: nonce.as_slice().try_into().unwrap(),
                ciphertext,
            };
            let aad = super::associated_data("ada@icloud.com", &tokens.grant_id.0);
            for token in [
                b"".as_slice(),
                b"ibridge",
                b"ibridge-seal-v1",
                sealed.lookup.as_slice(),
            ] {
                let opened = super::seal::open(&aad, token, &sealed);
                assert!(
                    opened.is_err(),
                    "database bytes and server config must not open the password"
                );
            }
        }
        let unknown = store.open_for_call("ibridge", at(1)).await;
        assert!(
            matches!(unknown, Err(StoreError::InvalidToken)),
            "a config string is not a token, got {unknown:?}"
        );
    }

    #[tokio::test]
    async fn expired_grants_leave_nothing_decryptable() {
        let store = Store::memory().await.unwrap();
        let tokens = exchange(&store, at(0)).await;
        let code = seal_code(&store, at(0)).await;
        let ninety_days = 90 * 24 * 60 * 60;
        let refresh = store
            .refresh(tokens.refresh.expose_secret(), at(ninety_days))
            .await;
        assert!(
            matches!(refresh, Err(StoreError::Expired)),
            "an unused refresh token expires, got {refresh:?}"
        );
        let access = store
            .open_for_call(tokens.access.expose_secret(), at(ninety_days))
            .await;
        assert!(
            matches!(access, Err(StoreError::Expired)),
            "the access token is expired too, got {access:?}"
        );
        let exchanged = store
            .exchange_code(code.code.expose_secret(), at(ninety_days))
            .await;
        assert!(
            matches!(exchanged, Err(StoreError::Expired)),
            "an unused code is expired, got {exchanged:?}"
        );
        let left: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM seals WHERE ciphertext IS NOT NULL")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(
            left, 0,
            "expired grants must delete ciphertext so the old token cannot open them"
        );
    }

    #[tokio::test]
    async fn other_grant_write_drops_untouched_expired_ciphertext() {
        let store = Store::memory().await.unwrap();
        let grant_a = exchange(&store, at(0)).await;
        let rotated = store
            .refresh(grant_a.refresh.expose_secret(), at(10))
            .await
            .unwrap();
        let ninety_days = 90 * 24 * 60 * 60;
        let when = 10 + ninety_days;
        let before: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM seals WHERE grant_id = ? AND ciphertext IS NOT NULL",
        )
        .bind(rotated.grant_id.0.as_slice())
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(
            before, 3,
            "the untouched grant still holds its new access, new refresh and grace ciphertext"
        );
        let grant_b = seal_code(&store, at(when)).await;
        let after: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM seals WHERE grant_id = ? AND ciphertext IS NOT NULL",
        )
        .bind(rotated.grant_id.0.as_slice())
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(
            after, 0,
            "another grant's write must drop this grant's expired ciphertext"
        );
        store
            .exchange_code(grant_b.code.expose_secret(), at(when))
            .await
            .expect("the write that sweeps expired rows still leaves its own code");
    }

    #[tokio::test]
    async fn sweep_removes_old_code_spent_tombstones() {
        let store = Store::memory().await.unwrap();
        let code = seal_code(&store, at(0)).await;
        store
            .exchange_code(code.code.expose_secret(), at(0))
            .await
            .unwrap();
        let tombstones = || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM seals WHERE purpose = 'code_spent'")
                .fetch_one(&store.pool)
                .await
                .unwrap()
        };
        assert_eq!(
            tombstones().await,
            1,
            "an exchanged code leaves a tombstone"
        );
        let refresh_ttl = 90 * 24 * 60 * 60;
        seal_code(&store, at(refresh_ttl - 1)).await;
        assert_eq!(
            tombstones().await,
            1,
            "a tombstone younger than the refresh lifetime stays, so a replay still revokes"
        );
        let other = seal_code(&store, at(refresh_ttl)).await;
        assert_eq!(
            tombstones().await,
            0,
            "a write that issues a seal deletes a code tombstone older than the refresh lifetime"
        );
        let replay = store
            .exchange_code(code.code.expose_secret(), at(refresh_ttl))
            .await;
        assert!(
            matches!(replay, Err(StoreError::InvalidToken)),
            "a swept code is unknown, got {replay:?}"
        );
        store
            .exchange_code(other.code.expose_secret(), at(refresh_ttl))
            .await
            .expect("sweeping must not consume the new code");
    }

    #[tokio::test]
    async fn refresh_removes_previous_access_seal() {
        let store = Store::memory().await.unwrap();
        let first = exchange(&store, at(0)).await;
        store
            .open_for_call(first.access.expose_secret(), at(1))
            .await
            .expect("the access token opens before a refresh");
        let rotated = store
            .refresh(first.refresh.expose_secret(), at(10))
            .await
            .unwrap();
        let old = store
            .open_for_call(first.access.expose_secret(), at(11))
            .await;
        assert!(
            matches!(old, Err(StoreError::InvalidToken)),
            "the previous access token no longer opens the password, got {old:?}"
        );
        let sealed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM seals WHERE grant_id = ? AND purpose = 'access'",
        )
        .bind(rotated.grant_id.0.as_slice())
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(sealed, 1, "only the new access seal is left");
        store
            .open_for_call(rotated.access.expose_secret(), at(11))
            .await
            .expect("the new access token opens");
    }

    #[tokio::test]
    async fn refresh_spent_tombstones_drop_after_refresh_ttl() {
        let store = Store::memory().await.unwrap();
        let tokens = exchange(&store, at(0)).await;
        let old_refresh = tokens.refresh.expose_secret().to_owned();
        let rotated = store.refresh(&old_refresh, at(10)).await.unwrap();
        store
            .open_for_call(rotated.access.expose_secret(), at(10 + 120))
            .await
            .expect("access still opens when the grace copy expires");
        let tombstones = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM seals WHERE purpose = 'refresh_spent'",
            )
            .fetch_one(&store.pool)
            .await
            .unwrap()
        };
        assert_eq!(tombstones().await, 0, "a read sweeps nothing");
        seal_code(&store, at(10 + 120)).await;
        assert_eq!(
            tombstones().await,
            1,
            "a write that issues a seal turns an expired grace copy into a tombstone"
        );
        let later = 10 + 120 + 90 * 24 * 60 * 60;
        let other = seal_code(&store, at(later)).await;
        assert_eq!(
            tombstones().await,
            0,
            "a refresh tombstone older than the refresh lifetime is deleted"
        );
        let replay = store.refresh(&old_refresh, at(later)).await;
        assert!(
            matches!(replay, Err(StoreError::InvalidToken)),
            "a tombstone past the refresh lifetime is gone, so the token is unknown, got {replay:?}"
        );
        store
            .exchange_code(other.code.expose_secret(), at(later))
            .await
            .expect("deleting old tombstones must not consume the new code");
    }
}
