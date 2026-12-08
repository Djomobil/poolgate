//! SQLite persistence: accounts with sealed credentials, device keys, settings and the
//! usage ledger.
//!
//! `Store` is cheap to clone and safe to share. Its methods are synchronous and short;
//! async callers run them through `tokio::task::spawn_blocking` when on a hot path.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use std::collections::BTreeMap;

use pg_core::api::{GroupBy, Metric, Totals, UsageRow, UsageSeries};
use pg_core::{
    Account, AccountKind, AccountRefusal, AccountStatus, CostSource, Credentials, DeviceKey, ProbeRecord, Provider,
    QuotaState, RequestRecord, SpendReading,
};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use zeroize::{Zeroize, Zeroizing};

mod private;
mod schema;
mod seal;
mod usage;

pub use private::{new_private_dir, new_private_file};

#[cfg(test)]
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not found")]
    NotFound,
    #[error("conflict: {0}")]
    Conflict(String),
    /// A sealed value did not open: wrong master key, or the row was altered.
    #[error("sealed data could not be opened")]
    Unseal,
    /// The master key is not the one this database's sealed data was made with.
    #[error("the master key does not match this database")]
    WrongMasterKey,
    #[error("stored data is malformed: {0}")]
    Corrupt(String),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Setting holding a constant sealed with the master key when the database was created, or
/// first opened with a key known to be its own: it tells a wrong key before anything is used.
pub const SETTING_MASTER_KEY_CHECK: &str = "master_key_check";
/// What the check value seals, and what it is bound to.
const KEY_CHECK_TEXT: &[u8] = b"poolgate master key";
const KEY_CHECK_AAD: &[u8] = b"master_key_check";

/// What a database's sealed data says of a master key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyFit {
    /// The check value opens with it.
    Checked,
    /// No check value yet; the stored credentials open with it, or there are none.
    Unchecked,
    /// The check value, or every stored credential, does not open with it.
    Wrong,
}

/// How `key` fits the database on `conn`.
fn key_fit(conn: &Connection, key: &MasterKey) -> Result<KeyFit> {
    let check: Option<String> = conn
        .query_row("SELECT value FROM settings WHERE name = ?1", [SETTING_MASTER_KEY_CHECK], |row| row.get(0))
        .optional()?;
    if let Some(check) = check {
        let opens = hex::decode(check.trim())
            .ok()
            .and_then(|blob| seal::unseal_bytes(key, KEY_CHECK_AAD, &blob).ok())
            .is_some_and(|text| text.as_slice() == KEY_CHECK_TEXT);
        return Ok(if opens { KeyFit::Checked } else { KeyFit::Wrong });
    }
    let mut stmt = conn.prepare("SELECT account_id, sealed FROM credentials")?;
    let sealed = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let any_opens = sealed.iter().any(|(id, blob)| seal::unseal_bytes(key, id.as_bytes(), blob).is_ok());
    Ok(if sealed.is_empty() || any_opens { KeyFit::Unchecked } else { KeyFit::Wrong })
}

/// Checks, without writing anything, that `key` is the master key of the database at `db`:
/// `WrongMasterKey` when its check value, or every one of its stored credentials, does not
/// open with it.
pub fn check_master_key_of(db: &Path, key: &MasterKey) -> Result<()> {
    let conn = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    match key_fit(&conn, key)? {
        KeyFit::Wrong => Err(Error::WrongMasterKey),
        KeyFit::Checked | KeyFit::Unchecked => Ok(()),
    }
}

/// The 32-byte key that seals credentials at rest (XChaCha20-Poly1305). It lives in a
/// file apart from the database, so a copy of the database alone opens nothing.
#[derive(Clone)]
pub struct MasterKey([u8; 32]);

impl MasterKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Reads the key file (64 hex characters), creating it with a fresh random key when
    /// absent. A file of the wrong shape is an error, never silently replaced.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(content) => Self::parse(path, Zeroizing::new(content)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match Self::create(path) {
                Ok(key) => Ok(key),
                // Another process created it between our read and our create.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let content = std::fs::read(path).map_err(|e| key_file_error(path, e))?;
                    Self::parse(path, Zeroizing::new(content))
                }
                Err(e) => Err(key_file_error(path, e)),
            },
            Err(e) => Err(key_file_error(path, e)),
        }
    }

    /// Reads an existing key file; unlike `load_or_create`, never creates one.
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read(path).map_err(|e| key_file_error(path, e))?;
        Self::parse(path, Zeroizing::new(content))
    }

    /// Writes the key to a new file at `path` (64 hex characters and a line end), readable
    /// by its owner only. An existing file is never replaced.
    pub fn write_new(&self, path: &Path) -> Result<()> {
        write_key_file(path, self).map_err(|e| key_file_error(path, e))
    }

    pub(crate) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Whether both keys are the same, compared in constant time.
    pub fn same_as(&self, other: &MasterKey) -> bool {
        pg_core::keys::secrets_equal(&self.0, &other.0)
    }

    fn parse(path: &Path, content: Zeroizing<Vec<u8>>) -> Result<Self> {
        let text = content.trim_ascii();
        let mut bytes = [0u8; 32];
        if text.len() != 64 || hex::decode_to_slice(text, &mut bytes).is_err() {
            bytes.zeroize();
            return Err(Error::Corrupt(format!(
                "master key file {} must hold exactly 64 hex characters",
                path.display()
            )));
        }
        let key = Self(bytes);
        bytes.zeroize();
        Ok(key)
    }

    /// Writes a fresh key with `create_new`, so it never replaces an existing file.
    fn create(path: &Path) -> std::io::Result<Self> {
        let mut bytes = [0u8; 32];
        rand::fill(&mut bytes[..]);
        let key = Self(bytes);
        bytes.zeroize();
        write_key_file(path, &key)?;
        Ok(key)
    }
}

/// Writes `key` as hex to a new file that only its owner can open; a partial file is removed.
fn write_key_file(path: &Path, key: &MasterKey) -> std::io::Result<()> {
    let mut text = Zeroizing::new(hex::encode(key.0));
    text.push('\n');
    let mut file = new_private_file(path)?;
    let written = file.write_all(text.as_bytes()).and_then(|()| file.sync_all());
    if let Err(e) = written {
        drop(file);
        // A partial key file would make every later start fail; remove it.
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

impl Drop for MasterKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

fn key_file_error(path: &Path, e: std::io::Error) -> Error {
    Error::Io(std::io::Error::new(e.kind(), format!("master key file {}: {e}", path.display())))
}

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<rusqlite::Connection>>,
    key: MasterKey,
    /// The copy of the database written before this open migrated its schema.
    migration_backup: Option<PathBuf>,
}

const ACCOUNT_COLUMNS: &str = "id, name, email, account_uuid, org_uuid, org_name, tier, pools, \
     priority, enabled, status, quota, token_expires_at, created_at, last_used_at, \
     refresh_expires_at, refresh_expiry_assumed, refusal, last_probe, provider, kind, api, spend";

/// `secret_hash` stays at index 7: `get_key_with_hash` reads it there.
const KEY_COLUMNS: &str = "id, name, owner, route, enabled, created_at, last_used_at, secret_hash, allow_paid, \
     paid_daily_cap_micros, allowed_sources, max_in_flight, requests_per_minute, tokens_per_day";

impl Store {
    /// Opens (creating and migrating as needed) the database at `path`, in WAL mode.
    ///
    /// A database of an earlier schema is first copied whole next to it
    /// (`<file>.v<version>.bak`, numbered when that name is taken), so that the build it
    /// came from can still be run on the copy; the migration does not run when the copy
    /// fails. `migration_backup` says where the copy went.
    ///
    /// A database that does not exist yet is created for its owner alone, and so are the
    /// files SQLite keeps next to it on Unix, which take its mode. One that exists keeps the
    /// access rights it has.
    pub fn open(path: &Path, key: MasterKey) -> Result<Self> {
        match new_private_file(path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let conn = Connection::open(path)?;
        schema::configure(&conn, true)?;
        let backup = match schema::outdated_version(&conn)? {
            Some(version) => Some(schema::backup(&conn, path, version)?),
            None => None,
        };
        Self::init(conn, key, backup)
    }

    pub fn open_in_memory(key: MasterKey) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        schema::configure(&conn, false)?;
        Self::init(conn, key, None)
    }

    fn init(mut conn: Connection, key: MasterKey, migration_backup: Option<PathBuf>) -> Result<Self> {
        schema::migrate(&mut conn)?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)), key, migration_backup })
    }

    /// Checks that the master key is the one this database's sealed data was made with:
    /// `WrongMasterKey` when its check value, or (for a database that has none yet) every one
    /// of its stored credentials, does not open with it. A database without a check value
    /// gets one when the key fits.
    pub fn check_master_key(&self) -> Result<()> {
        let conn = self.lock();
        match key_fit(&conn, &self.key)? {
            KeyFit::Checked => Ok(()),
            KeyFit::Wrong => Err(Error::WrongMasterKey),
            KeyFit::Unchecked => {
                let blob = seal::seal_bytes(&self.key, KEY_CHECK_AAD, KEY_CHECK_TEXT)?;
                conn.execute(
                    "INSERT INTO settings (name, value) VALUES (?1, ?2) \
                     ON CONFLICT(name) DO UPDATE SET value = excluded.value",
                    params![SETTING_MASTER_KEY_CHECK, hex::encode(blob)],
                )?;
                Ok(())
            }
        }
    }

    /// Where `open` copied the database before migrating its schema, when it did.
    pub fn migration_backup(&self) -> Option<&Path> {
        self.migration_backup.as_deref()
    }

    /// The connection. A panic in another holder leaves the connection usable (every write
    /// is a single statement or a transaction), so a poisoned lock is recovered.
    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // Accounts. `Account::quota` is stored with the account; credentials are sealed apart.

    pub fn list_accounts(&self) -> Result<Vec<Account>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare(&format!("SELECT {ACCOUNT_COLUMNS} FROM accounts ORDER BY priority, created_at, id"))?;
        let rows = stmt.query_map([], account_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_account(&self, id: &str) -> Result<Account> {
        let conn = self.lock();
        conn.query_row(&format!("SELECT {ACCOUNT_COLUMNS} FROM accounts WHERE id = ?1"), [id], account_from_row)
            .optional()?
            .ok_or(Error::NotFound)
    }

    pub fn find_account_by_uuid(&self, account_uuid: &str) -> Result<Option<Account>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                &format!("SELECT {ACCOUNT_COLUMNS} FROM accounts WHERE account_uuid = ?1"),
                [account_uuid],
                account_from_row,
            )
            .optional()?)
    }

    /// `Conflict` when an account with the same `account_uuid` exists. The stored
    /// `token_expires_at` is `credentials.expires_at`; `account.token_expires_at` is ignored.
    /// Every other field is written as given, `provider`, `kind`, `api` and `spend` included.
    pub fn insert_account(&self, account: &Account, credentials: &Credentials) -> Result<()> {
        let sealed = seal::seal(&self.key, &account.id, credentials)?;
        let pools = to_json(&account.pools, "pools")?;
        let quota = to_json(&account.quota, "quota")?;
        let refusal = opt_json(account.refusal.as_ref(), "refusal")?;
        let last_probe = opt_json(account.last_probe.as_ref(), "last_probe")?;
        let api = opt_json(account.api.as_ref(), "api")?;
        let spend = opt_json(account.spend.as_ref(), "spend")?;
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let uuid_taken: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE account_uuid = ?1)",
            [&account.account_uuid],
            |row| row.get(0),
        )?;
        if uuid_taken {
            return Err(Error::Conflict(format!(
                "an account with account_uuid {} already exists",
                account.account_uuid
            )));
        }
        tx.execute(
            &format!(
                "INSERT INTO accounts ({ACCOUNT_COLUMNS}) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, \
                 ?20, ?21, ?22, ?23)"
            ),
            params![
                account.id,
                account.name,
                account.email,
                account.account_uuid,
                account.org_uuid,
                account.org_name,
                account.tier,
                pools,
                account.priority,
                account.enabled,
                status_str(account.status),
                quota,
                credentials.expires_at,
                account.created_at,
                account.last_used_at,
                account.refresh_expires_at,
                account.refresh_expiry_assumed,
                refusal,
                last_probe,
                account.provider.as_str(),
                account.kind.as_str(),
                api,
                spend,
            ],
        )
        .map_err(|e| conflict_or(e, || format!("account {} already exists", account.id)))?;
        tx.execute("INSERT INTO credentials (account_id, sealed) VALUES (?1, ?2)", params![account.id, sealed])?;
        tx.commit()?;
        Ok(())
    }

    /// Writes every field of the account except its quota, its credentials, its `provider`
    /// and `kind` (fixed at creation) and the fields that have a writer of their own, so a
    /// stale snapshot cannot move them back: `token_expires_at` (`save_credentials`),
    /// `refresh_expires_at` and `refresh_expiry_assumed` (`set_refresh_expiry`), `refusal`
    /// (`set_refusal`), `last_probe` (`set_last_probe`) and `spend` (`set_spend_reading`).
    /// `save_sign_in` writes most of them at once.
    pub fn update_account(&self, account: &Account) -> Result<()> {
        let pools = to_json(&account.pools, "pools")?;
        let api = opt_json(account.api.as_ref(), "api")?;
        let conn = self.lock();
        let changed = conn
            .execute(
                "UPDATE accounts SET name = ?2, email = ?3, account_uuid = ?4, org_uuid = ?5, \
                 org_name = ?6, tier = ?7, pools = ?8, priority = ?9, enabled = ?10, status = ?11, \
                 created_at = ?12, last_used_at = ?13, api = ?14 WHERE id = ?1",
                params![
                    account.id,
                    account.name,
                    account.email,
                    account.account_uuid,
                    account.org_uuid,
                    account.org_name,
                    account.tier,
                    pools,
                    account.priority,
                    account.enabled,
                    status_str(account.status),
                    account.created_at,
                    account.last_used_at,
                    api,
                ],
            )
            .map_err(|e| {
                conflict_or(e, || format!("an account with account_uuid {} already exists", account.account_uuid))
            })?;
        not_found_if_zero(changed)
    }

    pub fn save_quota(&self, account_id: &str, quota: &QuotaState) -> Result<()> {
        let quota = to_json(quota, "quota")?;
        let conn = self.lock();
        let changed = conn.execute("UPDATE accounts SET quota = ?2 WHERE id = ?1", params![account_id, quota])?;
        not_found_if_zero(changed)
    }

    /// A completed sign-in of an existing account, in one transaction: the credentials are
    /// sealed and stored, and every field of `account` except its quota, `last_probe` and
    /// `spend` is written, `refresh_expires_at`, `refresh_expiry_assumed`, `refusal`,
    /// `provider`, `kind` and `api` included. `token_expires_at` is `credentials.expires_at`.
    pub fn save_sign_in(&self, account: &Account, credentials: &Credentials) -> Result<()> {
        let sealed = seal::seal(&self.key, &account.id, credentials)?;
        let pools = to_json(&account.pools, "pools")?;
        let refusal = opt_json(account.refusal.as_ref(), "refusal")?;
        let api = opt_json(account.api.as_ref(), "api")?;
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let changed = tx
            .execute(
                "UPDATE accounts SET name = ?2, email = ?3, account_uuid = ?4, org_uuid = ?5, \
                 org_name = ?6, tier = ?7, pools = ?8, priority = ?9, enabled = ?10, status = ?11, \
                 created_at = ?12, last_used_at = ?13, token_expires_at = ?14, refresh_expires_at = ?15, \
                 refresh_expiry_assumed = ?16, refusal = ?17, provider = ?18, kind = ?19, api = ?20 WHERE id = ?1",
                params![
                    account.id,
                    account.name,
                    account.email,
                    account.account_uuid,
                    account.org_uuid,
                    account.org_name,
                    account.tier,
                    pools,
                    account.priority,
                    account.enabled,
                    status_str(account.status),
                    account.created_at,
                    account.last_used_at,
                    credentials.expires_at,
                    account.refresh_expires_at,
                    account.refresh_expiry_assumed,
                    refusal,
                    account.provider.as_str(),
                    account.kind.as_str(),
                    api,
                ],
            )
            .map_err(|e| {
                conflict_or(e, || format!("an account with account_uuid {} already exists", account.account_uuid))
            })?;
        not_found_if_zero(changed)?;
        tx.execute(
            "INSERT INTO credentials (account_id, sealed) VALUES (?1, ?2) \
             ON CONFLICT(account_id) DO UPDATE SET sealed = excluded.sealed",
            params![account.id, sealed],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Sets the refresh-token expiry (unix seconds) and whether it is an estimate.
    pub fn set_refresh_expiry(&self, account_id: &str, expires_at: Option<i64>, assumed: bool) -> Result<()> {
        let conn = self.lock();
        let changed = conn.execute(
            "UPDATE accounts SET refresh_expires_at = ?2, refresh_expiry_assumed = ?3 WHERE id = ?1",
            params![account_id, expires_at, assumed],
        )?;
        not_found_if_zero(changed)
    }

    /// Sets or clears what the upstream said when it last refused the account.
    pub fn set_refusal(&self, account_id: &str, refusal: Option<&AccountRefusal>) -> Result<()> {
        let refusal = opt_json(refusal, "refusal")?;
        let conn = self.lock();
        let changed = conn.execute("UPDATE accounts SET refusal = ?2 WHERE id = ?1", params![account_id, refusal])?;
        not_found_if_zero(changed)
    }

    /// Records the outcome of the account's last quota probe.
    pub fn set_last_probe(&self, account_id: &str, record: &ProbeRecord) -> Result<()> {
        let record = to_json(record, "last_probe")?;
        let conn = self.lock();
        let changed = conn.execute("UPDATE accounts SET last_probe = ?2 WHERE id = ?1", params![account_id, record])?;
        not_found_if_zero(changed)
    }

    /// Stores the account's latest provider-side spend reading.
    pub fn set_spend_reading(&self, account_id: &str, reading: &SpendReading) -> Result<()> {
        let reading = to_json(reading, "spend")?;
        let conn = self.lock();
        let changed = conn.execute("UPDATE accounts SET spend = ?2 WHERE id = ?1", params![account_id, reading])?;
        not_found_if_zero(changed)
    }

    pub fn delete_account(&self, id: &str) -> Result<()> {
        let conn = self.lock();
        let changed = conn.execute("DELETE FROM accounts WHERE id = ?1", [id])?;
        not_found_if_zero(changed)
    }

    pub fn load_credentials(&self, account_id: &str) -> Result<Credentials> {
        let blob: Vec<u8> = {
            let conn = self.lock();
            conn.query_row("SELECT sealed FROM credentials WHERE account_id = ?1", [account_id], |row| row.get(0))
                .optional()?
                .ok_or(Error::NotFound)?
        };
        seal::unseal(&self.key, account_id, &blob)
    }

    /// Seals and stores the credentials, and sets `token_expires_at` on the account. A
    /// refreshed token is stored through this before its first use.
    pub fn save_credentials(&self, account_id: &str, credentials: &Credentials) -> Result<()> {
        let sealed = seal::seal(&self.key, account_id, credentials)?;
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE accounts SET token_expires_at = ?2 WHERE id = ?1",
            params![account_id, credentials.expires_at],
        )?;
        not_found_if_zero(changed)?;
        tx.execute(
            "INSERT INTO credentials (account_id, sealed) VALUES (?1, ?2) \
             ON CONFLICT(account_id) DO UPDATE SET sealed = excluded.sealed",
            params![account_id, sealed],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// `save_credentials` for refreshed credentials, in one transaction with the refresh-token
    /// expiry, which becomes `pg_core::refreshed_expiry` of the held one and
    /// `stated_refresh_expires_at` at `now`. Returns the expiry and whether it is an estimate,
    /// as stored.
    pub fn save_refreshed_credentials(
        &self,
        account_id: &str,
        credentials: &Credentials,
        stated_refresh_expires_at: Option<i64>,
        now: i64,
    ) -> Result<(Option<i64>, bool)> {
        let sealed = seal::seal(&self.key, account_id, credentials)?;
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let held: Option<(Option<i64>, bool)> = tx
            .query_row(
                "SELECT refresh_expires_at, refresh_expiry_assumed FROM accounts WHERE id = ?1",
                [account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (held_at, held_assumed) = held.ok_or(Error::NotFound)?;
        let (at, assumed) = pg_core::refreshed_expiry(held_at, held_assumed, stated_refresh_expires_at, now);
        tx.execute(
            "UPDATE accounts SET token_expires_at = ?2, refresh_expires_at = ?3, refresh_expiry_assumed = ?4 WHERE id = ?1",
            params![account_id, credentials.expires_at, at, assumed],
        )?;
        tx.execute(
            "INSERT INTO credentials (account_id, sealed) VALUES (?1, ?2) \
             ON CONFLICT(account_id) DO UPDATE SET sealed = excluded.sealed",
            params![account_id, sealed],
        )?;
        tx.commit()?;
        Ok((at, assumed))
    }

    // Device keys.

    pub fn list_keys(&self) -> Result<Vec<DeviceKey>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!("SELECT {KEY_COLUMNS} FROM keys ORDER BY created_at, id"))?;
        let rows = stmt.query_map([], key_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_key(&self, id: &str) -> Result<DeviceKey> {
        self.get_key_with_hash(id)?.map(|(key, _)| key).ok_or(Error::NotFound)
    }

    /// The key with its stored secret hash, for authenticating a presented key.
    pub fn get_key_with_hash(&self, id: &str) -> Result<Option<(DeviceKey, String)>> {
        let conn = self.lock();
        Ok(conn
            .query_row(&format!("SELECT {KEY_COLUMNS} FROM keys WHERE id = ?1"), [id], |row| {
                Ok((key_from_row(row)?, row.get::<_, String>(7)?))
            })
            .optional()?)
    }

    pub fn insert_key(&self, key: &DeviceKey, secret_hash: &str) -> Result<()> {
        let route = to_json(&key.route, "route")?;
        let sources = sources_json(&key.allowed_sources)?;
        let conn = self.lock();
        conn.execute(
            &format!(
                "INSERT INTO keys ({KEY_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"
            ),
            params![
                key.id,
                key.name,
                key.owner,
                route,
                key.enabled,
                key.created_at,
                key.last_used_at,
                secret_hash,
                key.allow_paid,
                key.paid_daily_cap_micros,
                sources,
                key.max_in_flight,
                key.requests_per_minute,
                key.tokens_per_day.map(to_db_count),
            ],
        )
        .map_err(|e| conflict_or(e, || format!("key {} already exists", key.id)))?;
        Ok(())
    }

    /// Writes every field of the key except its secret and `last_used_at`, which only
    /// `touch_key` moves, so a stale snapshot cannot move it back.
    pub fn update_key(&self, key: &DeviceKey) -> Result<()> {
        let route = to_json(&key.route, "route")?;
        let sources = sources_json(&key.allowed_sources)?;
        let conn = self.lock();
        let changed = conn.execute(
            "UPDATE keys SET name = ?2, owner = ?3, route = ?4, enabled = ?5, created_at = ?6, allow_paid = ?7, \
             paid_daily_cap_micros = ?8, allowed_sources = ?9, max_in_flight = ?10, requests_per_minute = ?11, \
             tokens_per_day = ?12 WHERE id = ?1",
            params![
                key.id,
                key.name,
                key.owner,
                route,
                key.enabled,
                key.created_at,
                key.allow_paid,
                key.paid_daily_cap_micros,
                sources,
                key.max_in_flight,
                key.requests_per_minute,
                key.tokens_per_day.map(to_db_count),
            ],
        )?;
        not_found_if_zero(changed)
    }

    pub fn set_key_secret(&self, id: &str, secret_hash: &str) -> Result<()> {
        let conn = self.lock();
        let changed = conn.execute("UPDATE keys SET secret_hash = ?2 WHERE id = ?1", params![id, secret_hash])?;
        not_found_if_zero(changed)
    }

    pub fn touch_key(&self, id: &str, now: i64) -> Result<()> {
        let conn = self.lock();
        let changed = conn.execute("UPDATE keys SET last_used_at = ?2 WHERE id = ?1", params![id, now])?;
        not_found_if_zero(changed)
    }

    pub fn delete_key(&self, id: &str) -> Result<()> {
        let conn = self.lock();
        let changed = conn.execute("DELETE FROM keys WHERE id = ?1", [id])?;
        not_found_if_zero(changed)
    }

    // Settings: a small string key-value table.

    pub fn get_setting(&self, name: &str) -> Result<Option<String>> {
        let conn = self.lock();
        Ok(conn.query_row("SELECT value FROM settings WHERE name = ?1", [name], |row| row.get(0)).optional()?)
    }

    pub fn set_setting(&self, name: &str, value: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO settings (name, value) VALUES (?1, ?2) \
             ON CONFLICT(name) DO UPDATE SET value = excluded.value",
            params![name, value],
        )?;
        Ok(())
    }

    // Usage ledger: see `usage.rs`.

    /// Appends the record and returns its row id.
    pub fn record_request(&self, record: &RequestRecord) -> Result<i64> {
        usage::record_request(&self.lock(), record)
    }

    /// Most recent first.
    pub fn recent_requests(&self, limit: u32) -> Result<Vec<RequestRecord>> {
        usage::requests_before(&self.lock(), None, limit)
    }

    /// The rows strictly older than `before` in the ledger order (`ts_ms`, then `id`), most
    /// recent first, at most `limit`; the most recent ones when `before` is `None`.
    pub fn requests_before(&self, before: Option<LedgerPosition>, limit: u32) -> Result<Vec<RequestRecord>> {
        usage::requests_before(&self.lock(), before, limit)
    }

    /// The rows with `from_ms <= ts_ms < to_ms` that come after `after` in the ledger order,
    /// oldest first, at most `limit`. Reading a range in chunks, each starting after the last
    /// row of the previous one, holds the connection only for one chunk at a time.
    pub fn requests_in_range(
        &self,
        from_ms: i64,
        to_ms: i64,
        after: Option<LedgerPosition>,
        limit: u32,
    ) -> Result<Vec<RequestRecord>> {
        usage::requests_in_range(&self.lock(), from_ms, to_ms, after, limit)
    }

    /// Fills in the cost of the ledger row `row_id` once it is known.
    pub fn set_request_cost(&self, row_id: i64, micros: i64, source: CostSource) -> Result<()> {
        let conn = self.lock();
        let changed = conn.execute(
            "UPDATE requests SET cost_micros = ?2, cost_source = ?3 WHERE id = ?1",
            params![row_id, micros, source.as_str()],
        )?;
        not_found_if_zero(changed)
    }

    /// The known cost of the paid rows of the UTC day `day` (unix seconds / 86400), summed
    /// per account id and per key id.
    pub fn spent_today(&self, day: i64) -> Result<(BTreeMap<String, i64>, BTreeMap<String, i64>)> {
        usage::spent_on_day(&self.lock(), day)
    }

    /// The tokens of the rows of `key_id` with `from_ms <= ts_ms < to_ms`: input, output,
    /// cache creation and cache read tokens of every row, as the usage summary counts them.
    pub fn key_tokens_between(&self, key_id: &str, from_ms: i64, to_ms: i64) -> Result<u64> {
        usage::key_tokens_between(&self.lock(), key_id, from_ms, to_ms)
    }

    /// The latest served request of each (session, model) since `since_ms`, newest first,
    /// at most `limit`: what the pool's session table is seeded with at start.
    pub fn session_seeds(&self, since_ms: i64, limit: u32) -> Result<Vec<pg_core::pool::SessionSeed>> {
        usage::session_seeds(&self.lock(), since_ms, limit)
    }

    pub fn totals(&self, since_ms: i64) -> Result<Totals> {
        usage::totals(&self.lock(), since_ms)
    }

    /// One row per group with a request since `since_ms`, largest token total first.
    pub fn usage_summary(&self, since_ms: i64, group_by: GroupBy) -> Result<Vec<UsageRow>> {
        usage::summary(&self.lock(), since_ms, group_by)
    }

    /// `buckets` consecutive buckets of `bucket_secs` starting at `start_ms`. Every group
    /// gets one point per bucket, zero where it sent nothing. `totals` covers the same span.
    pub fn usage_series(
        &self,
        start_ms: i64,
        bucket_secs: i64,
        buckets: usize,
        group_by: GroupBy,
        metric: Metric,
    ) -> Result<UsageSeries> {
        usage::series(&self.lock(), start_ms, bucket_secs, buckets, group_by, metric)
    }

    /// Deletes ledger rows older than `before_ms`; returns how many.
    pub fn prune_requests(&self, before_ms: i64) -> Result<u64> {
        let conn = self.lock();
        let deleted = conn.execute("DELETE FROM requests WHERE ts_ms < ?1", [before_ms])?;
        Ok(deleted as u64)
    }

    /// Deletes ledger rows more than `retention_days` days older than `now_ms`; 0 keeps
    /// everything. Returns how many rows went.
    pub fn prune_ledger(&self, now_ms: i64, retention_days: u32) -> Result<u64> {
        if retention_days == 0 {
            return Ok(0);
        }
        let span_ms = i64::from(retention_days) * 86_400_000;
        self.prune_requests(now_ms.saturating_sub(span_ms))
    }
}

/// A place in the ledger order: by `ts_ms`, then by row id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerPosition {
    pub ts_ms: i64,
    pub id: i64,
}

impl LedgerPosition {
    /// The position of a stored row.
    pub fn of(record: &RequestRecord) -> Self {
        Self { ts_ms: record.ts_ms, id: record.id }
    }

    /// The position before every row of the millisecond `ts_ms`.
    pub fn start_of(ts_ms: i64) -> Self {
        Self { ts_ms, id: i64::MIN }
    }
}

/// Writes a consistent copy of the poolgate database at `db` to `target`, a file that must
/// not exist yet, with SQLite's `VACUUM INTO`: it reads one snapshot, so a server may keep
/// writing meanwhile. The copy is readable by its owner only on Unix. `db` is opened as it
/// is, never created nor migrated; a database whose schema version this build does not know
/// is refused.
pub fn backup_database(db: &Path, target: &Path) -> Result<()> {
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db, flags)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let latest = i64::try_from(schema::MIGRATIONS.len()).unwrap_or(i64::MAX);
    if !(1..=latest).contains(&version) {
        return Err(Error::Corrupt(format!(
            "{} is not a poolgate database this build knows (schema version {version}, latest {latest})",
            db.display()
        )));
    }
    let text = target
        .to_str()
        .ok_or_else(|| Error::Corrupt(format!("the backup path {} is not valid UTF-8", target.display())))?;
    // VACUUM INTO accepts an existing empty file: creating it first sets its permissions.
    drop(new_private_file(target)?);
    conn.execute("VACUUM INTO ?1", [text])?;
    drop(conn);
    let copy = Connection::open_with_flags(target, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let check: String = copy.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if check != "ok" {
        return Err(Error::Corrupt(format!("the copy {} does not pass its check: {check}", target.display())));
    }
    Ok(())
}

fn not_found_if_zero(changed: usize) -> Result<()> {
    if changed == 0 { Err(Error::NotFound) } else { Ok(()) }
}

/// A uniqueness violation becomes `Conflict` with the given message; anything else stays
/// a database error.
fn conflict_or(e: rusqlite::Error, message: impl FnOnce() -> String) -> Error {
    match &e {
        rusqlite::Error::SqliteFailure(err, _)
            if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                || err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY =>
        {
            Error::Conflict(message())
        }
        _ => Error::Sqlite(e),
    }
}

fn to_json<T: Serialize>(value: &T, what: &str) -> Result<String> {
    serde_json::to_string(value).map_err(|e| Error::Corrupt(format!("{what} could not be encoded: {e}")))
}

fn opt_json<T: Serialize>(value: Option<&T>, what: &str) -> Result<Option<String>> {
    value.map(|v| to_json(v, what)).transpose()
}

fn json_column<T: DeserializeOwned>(row: &Row<'_>, idx: usize) -> rusqlite::Result<T> {
    let text: String = row.get(idx)?;
    serde_json::from_str(&text).map_err(|e| rusqlite::Error::FromSqlConversionFailure(idx, Type::Text, Box::new(e)))
}

fn opt_json_column<T: DeserializeOwned>(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<T>> {
    let text: Option<String> = row.get(idx)?;
    text.map(|t| {
        serde_json::from_str(&t).map_err(|e| rusqlite::Error::FromSqlConversionFailure(idx, Type::Text, Box::new(e)))
    })
    .transpose()
}

fn status_str(status: AccountStatus) -> &'static str {
    match status {
        AccountStatus::Ready => "ready",
        AccountStatus::NeedsLogin => "needs_login",
    }
}

fn status_column(row: &Row<'_>, idx: usize) -> rusqlite::Result<AccountStatus> {
    let text: String = row.get(idx)?;
    match text.as_str() {
        "ready" => Ok(AccountStatus::Ready),
        "needs_login" => Ok(AccountStatus::NeedsLogin),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            idx,
            Type::Text,
            format!("unknown account status {other:?}").into(),
        )),
    }
}

fn account_from_row(row: &Row<'_>) -> rusqlite::Result<Account> {
    Ok(Account {
        id: row.get(0)?,
        name: row.get(1)?,
        email: row.get(2)?,
        account_uuid: row.get(3)?,
        org_uuid: row.get(4)?,
        org_name: row.get(5)?,
        tier: row.get(6)?,
        pools: json_column(row, 7)?,
        priority: row.get(8)?,
        enabled: row.get(9)?,
        status: status_column(row, 10)?,
        quota: json_column(row, 11)?,
        token_expires_at: row.get(12)?,
        created_at: row.get(13)?,
        last_used_at: row.get(14)?,
        refresh_expires_at: row.get(15)?,
        refresh_expiry_assumed: row.get(16)?,
        refusal: opt_json_column(row, 17)?,
        last_probe: opt_json_column(row, 18)?,
        provider: provider_column(row, 19)?,
        kind: kind_column(row, 20)?,
        api: opt_json_column(row, 21)?,
        spend: opt_json_column(row, 22)?,
    })
}

/// A text column holding one of the names `parse` knows.
fn named_column<T>(row: &Row<'_>, idx: usize, what: &str, parse: fn(&str) -> Option<T>) -> rusqlite::Result<T> {
    let text: String = row.get(idx)?;
    parse(&text).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(idx, Type::Text, format!("unknown {what} {text:?}").into())
    })
}

pub(crate) fn provider_column(row: &Row<'_>, idx: usize) -> rusqlite::Result<Provider> {
    named_column(row, idx, "provider", Provider::parse)
}

fn kind_column(row: &Row<'_>, idx: usize) -> rusqlite::Result<AccountKind> {
    named_column(row, idx, "account kind", AccountKind::parse)
}

pub(crate) fn cost_source_column(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<CostSource>> {
    let text: Option<String> = row.get(idx)?;
    text.map(|t| {
        CostSource::parse(&t).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(idx, Type::Text, format!("unknown cost source {t:?}").into())
        })
    })
    .transpose()
}

fn key_from_row(row: &Row<'_>) -> rusqlite::Result<DeviceKey> {
    Ok(DeviceKey {
        id: row.get(0)?,
        name: row.get(1)?,
        owner: row.get(2)?,
        route: json_column(row, 3)?,
        enabled: row.get(4)?,
        created_at: row.get(5)?,
        last_used_at: row.get(6)?,
        allow_paid: row.get(8)?,
        paid_daily_cap_micros: row.get(9)?,
        allowed_sources: opt_json_column(row, 10)?.unwrap_or_default(),
        max_in_flight: row.get(11)?,
        requests_per_minute: row.get(12)?,
        tokens_per_day: row.get::<_, Option<i64>>(13)?.map(|n| u64::try_from(n).unwrap_or(0)),
    })
}

/// `allowed_sources` as stored: a JSON list, NULL when empty.
fn sources_json(sources: &[String]) -> Result<Option<String>> {
    if sources.is_empty() { Ok(None) } else { to_json(&sources, "allowed_sources").map(Some) }
}

/// A count held in an INTEGER column, within the range of `i64`.
fn to_db_count(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}
