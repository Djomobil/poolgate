//! `poolgate backup`: a consistent copy of the database and of `master.key`, taken while the
//! server runs or not.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

/// Files of a data directory that a backup holds.
pub const DATABASE_FILE: &str = "poolgate.db";
pub const MASTER_KEY_FILE: &str = super::master_key::FILE_NAME;

/// What `poolgate backup` prints after the folder it wrote.
pub const NOTES: [&str; 3] = [
    "  To restore: stop the server, put poolgate.db and master.key from this folder into an empty data folder, \
     then start the server on that folder.",
    "  The backup holds the sign-ins as they were when it was taken: restored from an old backup, some accounts may \
     need to be signed in again.",
    "  Never run two servers on copies of the same data: both would use and refresh the same sign-ins, and each \
     would sign the other out.",
];

/// What `poolgate backup` prints after `NOTES` when the master key is read from a file given
/// with `--master-key-file`.
pub fn note_for_key_file(key_file: &Path) -> String {
    format!(
        "  This server reads its master key from {} (--master-key-file): to restore, put the backup's master.key \
         there rather than into the data folder.",
        key_file.display()
    )
}

/// Writes a new folder `poolgate-backup-<UTC date and time>` in `to` (created when missing)
/// holding a copy of the database, taken with SQLite's `VACUUM INTO`, and of the master key,
/// read from `master_key_file` when given, else from `<data_dir>/master.key`, and written as
/// `master.key`; the folder and its files are readable by their owner only. Refuses
/// when that folder exists. The database is only read, never created nor migrated (SQLite may
/// still add its `-wal` and `-shm` files next to it, as any reader does). Returns the folder.
pub fn run(data_dir: &Path, master_key_file: Option<&Path>, to: &Path, now_secs: i64) -> anyhow::Result<PathBuf> {
    let db = data_dir.join(DATABASE_FILE);
    if !db.is_file() {
        bail!("no poolgate database in {}: give the server's data folder with --data-dir", data_dir.display());
    }
    let (key_path, key) = super::master_key::locate(data_dir, master_key_file)?;
    let Some(key) = key else {
        match master_key_file {
            None => bail!(
                "{} holds a database but no master.key: a backup without the key that sealed the sign-ins could not \
                 be used",
                data_dir.display()
            ),
            Some(_) => bail!(
                "{} ({}) does not exist: a backup without the key that sealed the sign-ins could not be used",
                key_path.display(),
                super::master_key::OPTION
            ),
        }
    };
    std::fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    let folder = to.join(format!("poolgate-backup-{}", super::utc_stamp(now_secs)));
    pg_store::new_private_dir(&folder).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => {
            anyhow::anyhow!("{} already exists: a backup never writes into an existing folder", folder.display())
        }
        _ => anyhow::Error::new(e).context(format!("creating {}", folder.display())),
    })?;
    let copy = folder.join(DATABASE_FILE);
    let written = pg_store::backup_database(&db, &copy)
        .context("copying the database")
        .and_then(|()| {
            pg_store::check_master_key_of(&copy, &key)
                .map_err(|e| crate::state::wrong_master_key(e, &key_path, data_dir))
        })
        .and_then(|()| key.write_new(&folder.join(MASTER_KEY_FILE)).context("copying the master key"));
    if let Err(e) = written {
        // The folder is this run's own: a partial backup is not left behind.
        let _ = std::fs::remove_dir_all(&folder);
        return Err(e);
    }
    Ok(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dir(tag: &str) -> Dir {
        let path = std::env::temp_dir().join(format!("pg-backup-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Dir(path)
    }

    #[test]
    fn a_folder_without_a_database_or_a_key_is_refused_and_left_alone() {
        let data = dir("nodb");
        let to = data.0.join("out");
        let e = run(&data.0, None, &to, 0).unwrap_err().to_string();
        assert!(e.contains("no poolgate database"), "{e}");
        std::fs::write(data.0.join(DATABASE_FILE), b"").unwrap();
        let e = run(&data.0, None, &to, 0).unwrap_err().to_string();
        assert!(e.contains("no master.key"), "{e}");
        assert!(!data.0.join(MASTER_KEY_FILE).exists(), "no key is created");
        let given = data.0.join("elsewhere.key");
        let e = run(&data.0, Some(&given), &to, 0).unwrap_err().to_string();
        assert!(e.contains("(--master-key-file) does not exist"), "{e}");
        assert!(!given.exists(), "no key is created");
        assert!(!to.exists());
    }

    #[test]
    fn a_master_key_that_did_not_seal_the_data_is_not_backed_up() {
        let data = dir("wrong-key");
        let key_path = data.0.join(MASTER_KEY_FILE);
        let store =
            pg_store::Store::open(&data.0.join(DATABASE_FILE), pg_store::MasterKey::load_or_create(&key_path).unwrap())
                .unwrap();
        store.check_master_key().unwrap();
        drop(store);
        std::fs::remove_file(&key_path).unwrap();
        pg_store::MasterKey::load_or_create(&key_path).unwrap();
        let to = data.0.join("out");
        let e = format!("{:#}", run(&data.0, None, &to, 1_733_580_000).unwrap_err());
        assert!(e.contains("does not match the database"), "{e}");
        assert_eq!(std::fs::read_dir(&to).unwrap().count(), 0, "nothing is left");
    }

    #[test]
    fn a_failed_copy_leaves_no_folder() {
        let data = dir("bad");
        std::fs::write(data.0.join(DATABASE_FILE), b"").unwrap();
        pg_store::MasterKey::load_or_create(&data.0.join(MASTER_KEY_FILE)).unwrap();
        let to = data.0.join("out");
        let e = run(&data.0, None, &to, 1_733_580_000).unwrap_err();
        assert!(format!("{e:#}").contains("not a poolgate database"), "{e:#}");
        assert_eq!(std::fs::read_dir(&to).unwrap().count(), 0, "the partial folder is removed");
    }
}
