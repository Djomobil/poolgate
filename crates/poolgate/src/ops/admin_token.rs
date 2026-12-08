//! Where the admin token created at the very first start goes. On a terminal it is shown;
//! otherwise (a container, a service manager) standard output usually ends in a log kept
//! for good, so it goes to a file in the data directory that the owner deletes once copied,
//! and is never printed.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Name of the file, in the data directory, that receives the first admin token.
pub const FILE_NAME: &str = "admin-token.txt";

/// How the first admin token reached its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// Printed on standard output.
    Shown,
    /// Written to this file.
    Written(PathBuf),
    /// Standard output is not a terminal and the file could not be written: the token is
    /// not shown, and `poolgate admin-token` issues another.
    NotWritten(PathBuf),
}

/// Delivers the first admin token: shown when standard output is a terminal, else written to
/// `admin-token.txt` of `data_dir` (readable by its owner only). An `admin-token.txt` already
/// there holds the token of a database that no longer exists, since this is a first start:
/// it is replaced. When the file cannot be written, the token is not printed either.
pub fn deliver(data_dir: &Path, token: &str, stdout_is_terminal: bool) -> Delivery {
    if stdout_is_terminal {
        return Delivery::Shown;
    }
    let path = data_dir.join(FILE_NAME);
    match write_file(&path, token) {
        Ok(()) => Delivery::Written(path),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "the admin token file could not be written; the token is not shown");
            Delivery::NotWritten(path)
        }
    }
}

/// Writes the token to a new private file next to `path`, then puts it in `path`'s place.
fn write_file(path: &Path, token: &str) -> std::io::Result<()> {
    let staged = path.with_file_name(format!(".{FILE_NAME}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut file = pg_store::new_private_file(&staged)?;
    let written = file.write_all(format!("{token}\n").as_bytes()).and_then(|()| file.sync_all()).and_then(|()| {
        drop(file);
        std::fs::rename(&staged, path)
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    written
}

/// The lines `serve` prints about the first admin token.
pub fn lines(delivery: &Delivery, token: &str) -> Vec<String> {
    match delivery {
        Delivery::Shown => vec![
            format!("  admin token         {token}"),
            "    (shown once; `poolgate admin-token` issues a new one)".to_owned(),
        ],
        Delivery::Written(path) => vec![format!(
            "  admin token         written to {} (first start only: copy it, then delete the file)",
            path.display()
        )],
        Delivery::NotWritten(path) => vec![format!(
            "  admin token         could not be written to {}: run `poolgate admin-token` to issue one",
            path.display()
        )],
    }
}

/// Removes the `admin-token.txt` left in `data_dir`, whose token a new one has replaced;
/// returns its path when there was one.
pub fn remove_leftover(data_dir: &Path) -> std::io::Result<Option<PathBuf>> {
    let path = data_dir.join(FILE_NAME);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(Some(path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!("pg-admin-token-{tag}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const TOKEN: &str = "pgadm_test_value";

    #[test]
    fn a_terminal_is_shown_the_token_and_no_file_is_written() {
        let dir = Dir::new("tty");
        let d = deliver(&dir.0, TOKEN, true);
        assert_eq!(d, Delivery::Shown);
        assert!(!dir.0.join(FILE_NAME).exists());
        let text = lines(&d, TOKEN).join("\n");
        assert!(text.contains(TOKEN) && text.contains("shown once"), "{text}");
    }

    #[test]
    fn without_a_terminal_the_token_goes_to_a_private_file() {
        let dir = Dir::new("file");
        let d = deliver(&dir.0, TOKEN, false);
        let path = dir.0.join(FILE_NAME);
        assert_eq!(d, Delivery::Written(path.clone()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{TOKEN}\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let text = lines(&d, TOKEN).join("\n");
        assert!(!text.contains(TOKEN), "{text}");
        assert!(text.contains(&format!("written to {}", path.display())), "{text}");
        assert!(text.contains("first start only: copy it, then delete the file"), "{text}");

        assert_eq!(remove_leftover(&dir.0).unwrap(), Some(path.clone()));
        assert!(!path.exists());
        assert_eq!(remove_leftover(&dir.0).unwrap(), None);
    }

    #[test]
    fn a_file_left_from_an_earlier_database_is_replaced_and_the_token_never_shown() {
        let dir = Dir::new("taken");
        let path = dir.0.join(FILE_NAME);
        std::fs::write(&path, "older\n").unwrap();
        let d = deliver(&dir.0, TOKEN, false);
        assert_eq!(d, Delivery::Written(path.clone()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{TOKEN}\n"));
        assert!(!lines(&d, TOKEN).join("\n").contains(TOKEN));
        let left: Vec<_> = std::fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, [std::ffi::OsString::from(FILE_NAME)], "no staging file is left");
    }

    #[test]
    fn a_file_that_cannot_be_written_keeps_the_token_out_of_the_output() {
        let dir = Dir::new("missing");
        let missing = dir.0.join("missing");
        let d = deliver(&missing, TOKEN, false);
        assert_eq!(d, Delivery::NotWritten(missing.join(FILE_NAME)));
        let text = lines(&d, TOKEN).join("\n");
        assert!(!text.contains(TOKEN), "{text}");
        assert!(text.contains("poolgate admin-token"), "{text}");
    }
}
