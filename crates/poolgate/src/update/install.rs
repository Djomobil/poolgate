//! Puts a new program in place of the one that runs: written next to it under a name of its
//! own, run once with `--version`, then swapped in with a rename. Until the swap the program
//! file is untouched, and a staged file that is not installed is removed.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

/// How many times a program that the system reports busy is started again.
const BUSY_TRIES: u32 = 20;
/// The wait between two of those tries.
const BUSY_WAIT: Duration = Duration::from_millis(50);

/// The folder of `program`, where the new program is staged.
pub(super) fn folder_of(program: &Path) -> &Path {
    program.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// The file name of `program`, which the staged and moved-aside names start from.
pub(super) fn file_name_of(program: &Path) -> String {
    program.file_name().map_or_else(|| "poolgate".to_owned(), |name| name.to_string_lossy().into_owned())
}

/// A fresh name part: 32 lower-case hex digits.
fn random_part() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The staged file's name: `.<name>.<hex>.new` on Unix, hidden like a dot file;
/// `<name>.<hex>.new.exe` on Windows, which runs only files that end in `.exe`.
fn staged_name(name: &str, hex: &str) -> String {
    if cfg!(windows) { format!("{name}.{hex}.new.exe") } else { format!(".{name}.{hex}.new") }
}

/// True when `file` is `prefix`, 32 lower-case hex digits, then `suffix`.
fn has_form(file: &str, prefix: &str, suffix: &str) -> bool {
    file.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(suffix))
        .is_some_and(|hex| hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// True when `file` is a staged name of the program named `name`.
fn is_staged(file: &str, name: &str) -> bool {
    if cfg!(windows) {
        has_form(file, &format!("{name}."), ".new.exe")
    } else {
        has_form(file, &format!(".{name}."), ".new")
    }
}

/// True when `file` is a moved-aside name of the program named `name`, as `update` and
/// install.ps1 both make it: `<name>.<hex>.old`.
fn is_aside(file: &str, name: &str) -> bool {
    has_form(file, &format!("{name}."), ".old")
}

/// The new program's file next to the one it replaces, removed when dropped unless
/// `replace` installed it.
pub(super) struct Staged {
    /// Where the file is.
    path: PathBuf,
    /// The file, open for writing until `write` closes it.
    file: Option<File>,
    /// The permission bits of the program replaced, given to the new one.
    #[cfg(unix)]
    mode: u32,
    /// True once `replace` put the file in place of the program.
    installed: bool,
}

/// Creates the empty staged file next to `program`: the check that its folder can be
/// written, done before anything is downloaded. `Err` holds the sentence of the failure.
pub(super) fn stage(program: &Path) -> Result<Staged, String> {
    let dir = folder_of(program);
    let path = dir.join(staged_name(&file_name_of(program), &random_part()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o700);
    let file = options.open(&path).map_err(|e| cannot_write(dir, program, &e))?;
    Ok(Staged {
        path,
        file: Some(file),
        #[cfg(unix)]
        mode: fs::metadata(program).map_or(0o755, |meta| meta.permissions().mode() & 0o777),
        installed: false,
    })
}

/// The sentence for a folder the staged file cannot be created in, with what to do.
fn cannot_write(dir: &Path, program: &Path, e: &io::Error) -> String {
    if cfg!(windows) {
        format!("cannot write to {} ({e}); run it from a terminal opened as administrator", dir.display())
    } else {
        format!(
            "cannot write to {} ({e}); run it with the rights to change that folder, for example `sudo {} update`",
            dir.display(),
            program.display()
        )
    }
}

impl Staged {
    /// Writes the new program, flushes it to disk, gives it the replaced program's
    /// permissions on Unix, and closes it so that it can be run.
    pub(super) fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        let dir = folder_of(&self.path).to_path_buf();
        let failed = |e: io::Error| format!("could not write the new program to {} ({e})", dir.display());
        let mut file = self.file.take().ok_or_else(|| failed(io::Error::other("the file is already closed")))?;
        file.write_all(bytes).map_err(failed)?;
        file.sync_all().map_err(failed)?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(self.mode)).map_err(failed)?;
        drop(file);
        Ok(())
    }

    /// Where the staged file is.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.installed {
            return;
        }
        drop(self.file.take());
        let _ = fs::remove_file(&self.path);
    }
}

/// What the program at `path` prints for `--version`, trimmed. `Err` when it cannot be
/// started or exits with a failure.
pub(super) fn reports_version(path: &Path) -> Result<String, String> {
    let mut tries = 1;
    let output = loop {
        match Command::new(path).arg("--version").stdin(Stdio::null()).stderr(Stdio::null()).output() {
            // A child forked elsewhere in this process may still hold the file as written
            // until it execs; the system then refuses to run it for a moment.
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy && tries < BUSY_TRIES => {
                tries += 1;
                std::thread::sleep(BUSY_WAIT);
            }
            other => break other,
        }
    };
    let output = output.map_err(|e| format!("the downloaded program does not run on this computer ({e})"))?;
    if !output.status.success() {
        return Err(format!("the downloaded program does not run on this computer ({})", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Renames the staged file over `program`, which a running process keeps using until it
/// exits. `Err` holds the whole error text.
#[cfg(unix)]
pub(super) fn replace(program: &Path, mut staged: Staged) -> Result<Option<PathBuf>, String> {
    fs::rename(&staged.path, program)
        .map_err(|e| super::unchanged(format!("could not replace {} ({e})", program.display())))?;
    staged.installed = true;
    Ok(None)
}

/// Moves `program` aside, which Windows allows while it runs, renames the staged file to its
/// name, then deletes the moved-aside file. Returns that file when it could not be deleted,
/// because it still runs. When the second rename fails the program is moved back. `Err`
/// holds the whole error text.
#[cfg(windows)]
pub(super) fn replace(program: &Path, mut staged: Staged) -> Result<Option<PathBuf>, String> {
    let name = file_name_of(program);
    let aside = folder_of(program).join(format!("{name}.{}.old", random_part()));
    fs::rename(program, &aside)
        .map_err(|e| super::unchanged(format!("could not replace {} ({e})", program.display())))?;
    if let Err(e) = fs::rename(&staged.path, program) {
        return Err(match fs::rename(&aside, program) {
            Ok(()) => super::unchanged(format!("could not replace {} ({e})", program.display())),
            Err(e2) => format!(
                "could not put the new program in place ({e}), nor move the previous one back ({e2}): {} is missing. The previous program is {}; rename it to {name} to use it again.",
                program.display(),
                aside.display()
            ),
        });
    }
    staged.installed = true;
    match fs::remove_file(&aside) {
        Ok(()) => Ok(None),
        Err(_) => Ok(Some(aside)),
    }
}

/// Deletes what earlier runs left in `dir` for the program named `name`: staged files older
/// than `min_age`, and on Windows every moved-aside program (one still running cannot be
/// deleted and stays). Nothing else is touched; failures are ignored.
pub(super) fn remove_leftovers(dir: &Path, name: &str, min_age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let staged = is_staged(file_name, name);
        if !staged && !(cfg!(windows) && is_aside(file_name, name)) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if staged {
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if now.duration_since(modified).unwrap_or(Duration::ZERO) < min_age {
                continue;
            }
        }
        let _ = fs::remove_file(entry.path());
    }
}

/// Rewrites each notice that is already in `dir`; never creates one. True when at least one
/// was written.
pub(super) fn refresh_notices(dir: &Path, notices: &[(&'static str, Vec<u8>)]) -> io::Result<bool> {
    let mut wrote = false;
    for (name, bytes) in notices {
        let path = dir.join(name);
        if path.is_file() {
            fs::write(&path, bytes)?;
            wrote = true;
        }
    }
    Ok(wrote)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir::TestDir;

    /// The names in `dir`, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// The program's file name on this system.
    fn program_name() -> &'static str {
        if cfg!(windows) { "poolgate.exe" } else { "poolgate" }
    }

    #[test]
    fn only_leftovers_of_poolgate_update_are_removed() {
        let dir = TestDir::new("update-leftovers");
        let name = program_name();
        let hex = "0123456789abcdef0123456789abcdef";
        let staged = staged_name(name, hex);
        let aside = format!("{name}.{hex}.old");
        let kept = [
            name.to_owned(),
            ".poolgate.new".to_owned(),
            "poolgate.exe.backup.old".to_owned(),
            staged_name(name, &hex[..31]),
            staged_name(name, &"fedcba9876543210fedcba9876543210".to_uppercase()),
            format!("{name}.{}.old", &hex[..31]),
            format!("other.{hex}.old"),
            staged_name("other", hex),
            format!("{staged}.txt"),
        ];
        for file in kept.iter().chain([&staged, &aside]) {
            fs::write(dir.path().join(file), b"x").unwrap();
        }

        remove_leftovers(dir.path(), name, Duration::from_secs(3600));
        assert!(dir.path().join(&staged).exists(), "a fresh staged file may belong to a run in progress");

        remove_leftovers(dir.path(), name, Duration::ZERO);
        let mut expected: Vec<String> = kept.to_vec();
        if cfg!(not(windows)) {
            expected.push(aside);
        }
        expected.sort();
        assert_eq!(names(dir.path()), expected);
    }

    #[test]
    fn a_staged_file_is_removed_when_it_is_not_installed() {
        let dir = TestDir::new("update-staged");
        let program = dir.path().join(program_name());
        fs::write(&program, b"old").unwrap();

        let staged = stage(&program).unwrap();
        let path = staged.path().to_path_buf();
        assert!(path.is_file());
        assert!(is_staged(&path.file_name().unwrap().to_string_lossy(), program_name()));
        drop(staged);
        assert!(!path.exists(), "removed while still open");

        let mut staged = stage(&program).unwrap();
        staged.write(b"new").unwrap();
        let path = staged.path().to_path_buf();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        drop(staged);
        assert!(!path.exists(), "removed once written");
        assert_eq!(names(dir.path()), [program_name()]);
        assert_eq!(fs::read(&program).unwrap(), b"old");
    }

    #[test]
    fn a_failed_swap_leaves_the_program_as_it_was() {
        let dir = TestDir::new("update-swap-fails");
        let program = dir.path().join(program_name());
        fs::write(&program, b"old").unwrap();
        let mut staged = stage(&program).unwrap();
        staged.write(b"new").unwrap();
        fs::remove_file(staged.path()).unwrap();

        let e = replace(&program, staged).unwrap_err();
        assert!(e.starts_with("could not replace ") && e.ends_with(". Nothing was changed."), "{e}");
        assert_eq!(fs::read(&program).unwrap(), b"old");
        assert_eq!(names(dir.path()), [program_name()], "no .old left");
    }

    #[test]
    fn the_new_program_replaces_the_old_one() {
        let dir = TestDir::new("update-swap");
        let program = dir.path().join(program_name());
        fs::write(&program, b"old").unwrap();
        let mut staged = stage(&program).unwrap();
        staged.write(b"new").unwrap();
        assert_eq!(replace(&program, staged).unwrap(), None);
        assert_eq!(fs::read(&program).unwrap(), b"new");
        assert_eq!(names(dir.path()), [program_name()]);
    }

    #[cfg(unix)]
    #[test]
    fn the_new_file_keeps_the_mode_of_the_one_it_replaces() {
        let dir = TestDir::new("update-mode");
        let program = dir.path().join(program_name());
        fs::write(&program, b"old").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o750)).unwrap();
        let mut staged = stage(&program).unwrap();
        staged.write(b"new").unwrap();
        replace(&program, staged).unwrap();
        assert_eq!(fs::metadata(&program).unwrap().permissions().mode() & 0o777, 0o750);
    }

    #[cfg(windows)]
    #[test]
    fn the_moved_aside_program_is_removed_when_nothing_runs_it() {
        let dir = TestDir::new("update-aside");
        let program = dir.path().join(program_name());
        fs::write(&program, b"old").unwrap();
        let mut staged = stage(&program).unwrap();
        staged.write(b"new").unwrap();
        assert_eq!(replace(&program, staged).unwrap(), None);
        assert_eq!(names(dir.path()), [program_name()], "no .old left");
        assert_eq!(fs::read(&program).unwrap(), b"new");
    }

    #[test]
    fn only_notices_already_there_are_rewritten() {
        let dir = TestDir::new("update-notices");
        fs::write(dir.path().join("LICENSE-MIT"), b"old").unwrap();
        let notices = vec![("LICENSE-MIT", b"new mit".to_vec()), ("LICENSE-APACHE", b"new apache".to_vec())];
        assert!(refresh_notices(dir.path(), &notices).unwrap());
        assert_eq!(fs::read(dir.path().join("LICENSE-MIT")).unwrap(), b"new mit");
        assert!(!dir.path().join("LICENSE-APACHE").exists());
        let empty = TestDir::new("update-no-notices");
        assert!(!refresh_notices(empty.path(), &notices).unwrap());
        assert_eq!(names(empty.path()), Vec::<String>::new());
    }

    #[test]
    fn a_folder_that_cannot_be_written_is_named_with_what_to_do() {
        let dir = TestDir::unmade("update-no-folder");
        let program = dir.path().join(program_name());
        let e = stage(&program).err().unwrap();
        assert!(e.starts_with(&format!("cannot write to {} (", dir.path().display())), "{e}");
        if cfg!(windows) {
            assert!(e.ends_with("run it from a terminal opened as administrator"), "{e}");
        } else {
            assert!(e.ends_with(&format!("for example `sudo {} update`", program.display())), "{e}");
        }
    }
}
