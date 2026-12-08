//! Connection settings and the versioned schema.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, TransactionBehavior};

use crate::{Error, Result};

/// Each entry brings the schema from version `index` to `index + 1`. A later version
/// appends a step; existing steps never change.
pub(crate) const MIGRATIONS: &[&str] = &[V1, V2, V3, V4];

pub(crate) const V1: &str = "
CREATE TABLE accounts (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    email TEXT,
    account_uuid TEXT NOT NULL UNIQUE,
    org_uuid TEXT,
    org_name TEXT,
    tier TEXT,
    pools TEXT NOT NULL,
    priority INTEGER NOT NULL,
    enabled INTEGER NOT NULL,
    status TEXT NOT NULL,
    quota TEXT NOT NULL,
    token_expires_at INTEGER,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER
) STRICT;

CREATE TABLE credentials (
    account_id TEXT PRIMARY KEY NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    sealed BLOB NOT NULL
) STRICT;

CREATE TABLE keys (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    owner TEXT,
    route TEXT NOT NULL,
    secret_hash TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER
) STRICT;

CREATE TABLE settings (
    name TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
) STRICT;

CREATE TABLE requests (
    id INTEGER PRIMARY KEY,
    ts_ms INTEGER NOT NULL,
    key_id TEXT NOT NULL,
    key_name TEXT NOT NULL,
    owner TEXT,
    account_id TEXT,
    account_name TEXT,
    pool TEXT,
    model TEXT,
    session_id TEXT,
    path TEXT NOT NULL,
    status INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    attempts INTEGER NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_creation_input_tokens INTEGER NOT NULL,
    cache_read_input_tokens INTEGER NOT NULL,
    error TEXT
) STRICT;

CREATE INDEX requests_ts ON requests(ts_ms);
CREATE INDEX requests_key_ts ON requests(key_id, ts_ms);
CREATE INDEX requests_account_ts ON requests(account_id, ts_ms);
";

/// Refresh-token expiry, the last refusal and the last probe on accounts; the switched flag
/// on ledger rows. Accounts signed in before this step get an assumed refresh-token expiry of
/// `pg_core::ASSUMED_REFRESH_LIFETIME_SECS` (30 days) after their creation.
const V2: &str = "
ALTER TABLE accounts ADD COLUMN refresh_expires_at INTEGER;
ALTER TABLE accounts ADD COLUMN refresh_expiry_assumed INTEGER NOT NULL DEFAULT 0;
ALTER TABLE accounts ADD COLUMN refusal TEXT;
ALTER TABLE accounts ADD COLUMN last_probe TEXT;
UPDATE accounts SET refresh_expires_at = created_at + 2592000, refresh_expiry_assumed = 1;
ALTER TABLE requests ADD COLUMN switched INTEGER NOT NULL DEFAULT 0;
";

/// Providers, API-key accounts and paid requests, purely additive: every existing row
/// reads as what it is (an anthropic oauth account, a key that allows no paid account, a
/// request that was not paid).
const V3: &str = "
ALTER TABLE accounts ADD COLUMN provider TEXT NOT NULL DEFAULT 'anthropic';
ALTER TABLE accounts ADD COLUMN kind TEXT NOT NULL DEFAULT 'oauth';
ALTER TABLE accounts ADD COLUMN api TEXT;
ALTER TABLE accounts ADD COLUMN spend TEXT;
ALTER TABLE keys ADD COLUMN allow_paid INTEGER NOT NULL DEFAULT 0;
ALTER TABLE keys ADD COLUMN paid_daily_cap_micros INTEGER;
ALTER TABLE requests ADD COLUMN provider TEXT NOT NULL DEFAULT 'anthropic';
ALTER TABLE requests ADD COLUMN paid INTEGER NOT NULL DEFAULT 0;
ALTER TABLE requests ADD COLUMN cost_micros INTEGER;
ALTER TABLE requests ADD COLUMN cost_source TEXT;
CREATE INDEX requests_paid_ts ON requests(paid, ts_ms);
";

/// The limits of a device key, purely additive: every existing key reads as one with no
/// limit of its own. `allowed_sources` is a JSON list of ranges, NULL for none.
const V4: &str = "
ALTER TABLE keys ADD COLUMN allowed_sources TEXT;
ALTER TABLE keys ADD COLUMN max_in_flight INTEGER;
ALTER TABLE keys ADD COLUMN requests_per_minute INTEGER;
ALTER TABLE keys ADD COLUMN tokens_per_day INTEGER;
";

/// Per-connection settings. Must run before any transaction: `foreign_keys` is ignored
/// inside one.
pub(crate) fn configure(conn: &Connection, file_backed: bool) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    if file_backed {
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
    }
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

/// The schema version of a database that holds a schema older than the latest one; `None`
/// for a new (version 0) or current database, and for one from a later build, which
/// `migrate` refuses.
pub(crate) fn outdated_version(conn: &Connection) -> Result<Option<i64>> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let latest = i64::try_from(MIGRATIONS.len()).unwrap_or(i64::MAX);
    Ok((version > 0 && version < latest).then_some(version))
}

/// Most numbered names tried for a backup before giving up.
const MAX_BACKUP_NAMES: u32 = 1000;

/// Writes a consistent copy of the database at `path`, whose schema is `version`, to a new
/// file next to it, and returns that file.
pub(crate) fn backup(conn: &Connection, path: &Path, version: i64) -> Result<PathBuf> {
    let file = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "poolgate.db".into());
    let target = (0..MAX_BACKUP_NAMES)
        .map(|n| match n {
            0 => path.with_file_name(format!("{file}.v{version}.bak")),
            n => path.with_file_name(format!("{file}.v{version}.{n}.bak")),
        })
        .find(|p| !p.exists())
        .ok_or_else(|| Error::Corrupt(format!("no free name for a backup of {}", path.display())))?;
    let text = target
        .to_str()
        .ok_or_else(|| Error::Corrupt(format!("the backup path {} is not valid UTF-8", target.display())))?;
    // VACUUM INTO accepts an existing empty file: creating it first keeps the copy, which holds
    // all the database holds, for its owner alone.
    drop(crate::private::new_private_file(&target)?);
    if let Err(e) = conn.execute("VACUUM INTO ?1", [text]) {
        // An empty file left under this name would pass for the copy.
        let _ = std::fs::remove_file(&target);
        return Err(e.into());
    }
    Ok(target)
}

/// Brings the schema to the latest version in one transaction.
pub(crate) fn migrate(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let latest = MIGRATIONS.len();
    let current = usize::try_from(version).ok().filter(|v| *v <= latest).ok_or_else(|| {
        Error::Corrupt(format!("database schema version {version} is not one this build knows (latest {latest})"))
    })?;
    if current == latest {
        return Ok(());
    }
    for step in &MIGRATIONS[current..] {
        tx.execute_batch(step)?;
    }
    tx.pragma_update(None, "user_version", latest as i64)?;
    tx.commit()?;
    Ok(())
}
