CREATE TABLE IF NOT EXISTS accounts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    apple_id TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    suspended INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS grants (
    id BLOB NOT NULL PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id),
    kind TEXT NOT NULL,
    name TEXT,
    scope TEXT NOT NULL,
    status TEXT NOT NULL,
    services TEXT,
    failure_count INTEGER NOT NULL DEFAULT 0,
    first_failure_at INTEGER,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS seals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    grant_id BLOB NOT NULL REFERENCES grants (id),
    purpose TEXT NOT NULL,
    lookup BLOB NOT NULL UNIQUE,
    nonce BLOB,
    ciphertext BLOB,
    expires_at INTEGER,
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS seals_by_grant ON seals (grant_id);

CREATE INDEX IF NOT EXISTS seals_by_expiry ON seals (expires_at);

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
