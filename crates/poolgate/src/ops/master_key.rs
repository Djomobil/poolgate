//! Where the master key of a data folder is: `<data dir>/master.key`, or the file given with
//! `--master-key-file` (`POOLGATE_MASTER_KEY_FILE`), which can sit on another volume or be a
//! container secret, away from the database it protects.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use pg_store::MasterKey;

/// The master key's file name inside a data folder.
pub const FILE_NAME: &str = "master.key";
/// The option, and its variable, that name a master key file outside the data folder.
pub const OPTION: &str = "--master-key-file";
pub const VARIABLE: &str = "POOLGATE_MASTER_KEY_FILE";

/// The master key file of `data_dir`, and the key it holds when it exists. `given` is the
/// file named by `--master-key-file`; without it, `<data_dir>/master.key`. Never creates a
/// file.
///
/// With `given`, refuses when `<data_dir>/master.key` exists and `given` does not (a key
/// created at `given` would not be the one that sealed the data), and when both exist and
/// hold different keys (only one of them sealed the data). The keys are compared in constant
/// time and never shown.
pub fn locate(data_dir: &Path, given: Option<&Path>) -> anyhow::Result<(PathBuf, Option<MasterKey>)> {
    let in_dir = data_dir.join(FILE_NAME);
    let Some(given) = given else {
        let key = in_dir.exists().then(|| load(&in_dir)).transpose()?;
        return Ok((in_dir, key));
    };
    match (given.exists(), in_dir.exists()) {
        (true, true) => {
            let key = load(given)?;
            if !key.same_as(&load(&in_dir)?) {
                bail!(
                    "{} and {} ({OPTION}) both exist and hold different master keys: poolgate cannot tell which one \
                     sealed this data. Keep the one that did at {}, move the other one away, then run the command again",
                    in_dir.display(),
                    given.display(),
                    given.display()
                );
            }
            Ok((given.to_owned(), Some(key)))
        }
        (true, false) => Ok((given.to_owned(), Some(load(given)?))),
        (false, true) => bail!(
            "{} ({OPTION}) does not exist, but {} does: move that file to {}, or run without {OPTION}",
            given.display(),
            in_dir.display(),
            given.display()
        ),
        (false, false) => Ok((given.to_owned(), None)),
    }
}

fn load(path: &Path) -> anyhow::Result<MasterKey> {
    MasterKey::load(path).with_context(|| format!("reading the master key {}", path.display()))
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

    fn dir() -> Dir {
        let path = std::env::temp_dir().join(format!("pg-master-key-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(path.join("data")).unwrap();
        std::fs::create_dir_all(path.join("secrets")).unwrap();
        Dir(path)
    }

    fn key_of(path: &Path) -> MasterKey {
        MasterKey::load(path).unwrap()
    }

    #[test]
    fn without_a_given_file_the_key_is_in_the_data_folder() {
        let d = dir();
        let data = d.0.join("data");
        let (path, key) = locate(&data, None).unwrap();
        assert_eq!((path.clone(), key.is_none()), (data.join(FILE_NAME), true));
        MasterKey::load_or_create(&path).unwrap();
        let (_, key) = locate(&data, None).unwrap();
        assert!(key.unwrap().same_as(&key_of(&path)));
    }

    #[test]
    fn a_given_file_is_used_and_never_created_here() {
        let d = dir();
        let data = d.0.join("data");
        let given = d.0.join("secrets").join("master.key");
        let (path, key) = locate(&data, Some(&given)).unwrap();
        assert_eq!((path, key.is_none()), (given.clone(), true));
        assert!(!given.exists() && !data.join(FILE_NAME).exists());
        MasterKey::load_or_create(&given).unwrap();
        let (path, key) = locate(&data, Some(&given)).unwrap();
        assert_eq!(path, given);
        assert!(key.unwrap().same_as(&key_of(&given)));
    }

    #[test]
    fn a_key_left_in_the_data_folder_must_be_moved_or_match() {
        let d = dir();
        let data = d.0.join("data");
        let given = d.0.join("secrets").join("master.key");
        MasterKey::load_or_create(&data.join(FILE_NAME)).unwrap();
        let e = locate(&data, Some(&given)).err().expect("refused").to_string();
        assert!(e.contains("does not exist, but") && e.contains("move that file to"), "{e}");
        assert!(!given.exists(), "no second key is created");

        // The same key in both places is fine.
        std::fs::copy(data.join(FILE_NAME), &given).unwrap();
        assert!(locate(&data, Some(&given)).unwrap().1.is_some());

        // Two different keys are refused, and neither is shown.
        std::fs::remove_file(&given).unwrap();
        MasterKey::load_or_create(&given).unwrap();
        let e = locate(&data, Some(&given)).err().expect("refused").to_string();
        assert!(e.contains("hold different master keys"), "{e}");
        for file in [given.clone(), data.join(FILE_NAME)] {
            let hex = std::fs::read_to_string(file).unwrap();
            assert!(!e.contains(hex.trim()), "{e}");
        }
    }
}
