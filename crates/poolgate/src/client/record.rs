//! poolgate's own client file (`client.json`): the device URL, the other addresses of the
//! same server, and the record of what setup changed in other programs' files, which
//! `setup --undo` reads. Next to it, files the launchers write: the state file, which
//! remembers the address that answered last, and the settings files `poolgate claude` hands
//! to Claude Code with `--settings`, one per server address and per pool chosen at launch
//! (and one for the vendor's own service), so launches at the same time towards different
//! places never share one.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::jsonedit::JsonUndo;
use super::tomledit::TomlUndo;
use super::{ClientKind, IfDown};

/// Name of the client file in the client directory.
pub const FILE_NAME: &str = "client.json";
/// Name of the launchers' state file in the client directory.
pub const STATE_FILE_NAME: &str = "launch-state.json";
/// Start of the names of the settings files `poolgate claude` writes in the client directory.
const CLAUDE_SETTINGS_PREFIX: &str = "claude-settings-";

/// The name of the settings file `poolgate claude` writes for the base URL `target`:
/// `claude-settings-<fingerprint>.json`, of its origin, or of its origin followed by
/// `/pool/<pool>` for a launch served by that pool alone, so a launch with a pool and one
/// without never share a file. The name holds no part of the key.
pub fn claude_settings_name(target: &str, pool: Option<&str>) -> String {
    let mut place = url::Url::parse(target).map(|u| u.origin().ascii_serialization()).unwrap_or_default();
    if let Some(pool) = pool {
        place.push_str("/pool/");
        place.push_str(pool);
    }
    format!("{CLAUDE_SETTINGS_PREFIX}{}.json", fingerprint(place.as_bytes()))
}

/// The files the launchers write in `client_dir` that exist now, the state file first.
pub fn launch_files(client_dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(client_dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(CLAUDE_SETTINGS_PREFIX) && n.ends_with(".json") && p.is_file())
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let state = client_dir.join(STATE_FILE_NAME);
    if state.is_file() {
        files.insert(0, state);
    }
    files
}

/// The client file. A field added after the first version is left out of the file while it
/// holds its default, so a file written by an earlier version reads and writes back the same.
/// Members this version does not know, written by a later one, are kept as they are.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientFile {
    /// The first address: the server's device address followed by `/d/<key>`. Claude Code's
    /// and the Codex CLI's own files, when setup writes them, hold this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_url: Option<String>,
    /// Other device addresses of the same server for the same key, as origins
    /// (`<scheme>://<host>[:<port>]`, no key), in the order the launchers try them after the
    /// first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addresses: Vec<String>,
    /// What the launchers do when no address answers; absent means `stop`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_down: Option<IfDown>,
    /// Directories setup created to hold this file, outermost first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created_dirs: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<FileChange>,
    /// Members of the file this version does not know, written back unchanged.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// One file of another program that setup changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub client: ClientKind,
    pub path: PathBuf,
    /// The copy of the file as it was before the first change; `None` when setup created it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<PathBuf>,
    /// Directories setup created to hold the file, outermost first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created_dirs: Vec<PathBuf>,
    /// Length and FNV-1a 64 fingerprint of what setup last wrote.
    pub written_len: u64,
    pub written_hash: String,
    /// Someone else changed the file between two setups: the backup no longer holds what
    /// the file was without setup, so undo only removes what setup added.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub edited_between: bool,
    pub edit: Edit,
}

impl FileChange {
    /// The file is still byte for byte what setup last wrote.
    pub fn unchanged_since(&self, current: &[u8]) -> bool {
        current.len() as u64 == self.written_len && fingerprint(current) == self.written_hash
    }
}

/// The undo record of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "format", rename_all = "snake_case")]
pub enum Edit {
    Json(JsonUndo),
    Toml(TomlUndo),
}

/// FNV-1a 64 of `bytes`, in hex. It tells whether a file changed since setup wrote it.
pub fn fingerprint(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// `<file>.poolgate-bak`, next to the file.
pub fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".poolgate-bak");
    path.with_file_name(name)
}

/// Reads the client file of `dir`; `None` when there is none.
pub fn load(dir: &Path) -> Result<Option<ClientFile>, String> {
    let path = dir.join(FILE_NAME);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("the client file {} cannot be read ({})", path.display(), parse_error(&e))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("the client file {} cannot be read ({e})", path.display())),
    }
}

/// What is wrong with a file that does not read, by kind and place only: the parser's own
/// text repeats the values it read, and the client file holds the device key.
fn parse_error(e: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let what = match e.classify() {
        Category::Io => "it cannot be read",
        Category::Syntax => "it is not valid JSON",
        Category::Eof => "it ends too early",
        Category::Data => "a member has the wrong type or value",
    };
    if e.line() == 0 { what.to_owned() } else { format!("{what} at line {}, column {}", e.line(), e.column()) }
}

/// The bytes of the client file.
pub fn encode(file: &ClientFile) -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(file).expect("the client file always serialises");
    bytes.push(b'\n');
    bytes
}

/// Writes the client file of `dir`, readable by its owner only on Unix. Does nothing
/// when the file already holds these bytes. Returns whether it wrote.
pub fn save(dir: &Path, file: &ClientFile) -> Result<bool, String> {
    let path = dir.join(FILE_NAME);
    let bytes = encode(file);
    if std::fs::read(&path).is_ok_and(|current| current == bytes) {
        return Ok(false);
    }
    write_private(&path, &bytes).map_err(|e| format!("cannot write {} ({e})", path.display()))?;
    Ok(true)
}

/// The launchers' state file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchState {
    /// The origin of the address that answered at the last launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_answered: Option<String>,
}

/// The state file of `dir`; the default when there is none or it cannot be read, since it
/// only orders the tries.
pub fn load_state(dir: &Path) -> LaunchState {
    std::fs::read(dir.join(STATE_FILE_NAME))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Writes the state file of `dir`, which must exist, when it does not already hold `state`.
pub fn save_state(dir: &Path, state: &LaunchState) -> std::io::Result<()> {
    if load_state(dir) == *state {
        return Ok(());
    }
    let mut bytes = serde_json::to_vec_pretty(state).expect("the state file always serialises");
    bytes.push(b'\n');
    write_private(&dir.join(STATE_FILE_NAME), &bytes)
}

/// Writes `bytes` to `path` through a temporary file renamed over it, readable by its owner
/// only on Unix.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace_with(path, bytes, Mode::Private)
}

/// Writes `bytes` to `path` through a temporary file in the same directory that is renamed
/// over it, so a crash or a full disk never leaves the file half written. A symbolic link is
/// followed: the file it points at is replaced and the link stays. An existing file keeps
/// its permissions; a new one is readable by its owner only on Unix, since the files setup
/// writes hold the device URL.
pub fn write_replacing(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace_with(path, bytes, Mode::Keep)
}

/// The permissions a replaced file gets.
enum Mode {
    /// Those of the file it replaces; owner only for a new file.
    Keep,
    /// Read and write by the owner only (Unix).
    Private,
}

/// Windows refuses to open or rename a file for a moment while another process replaces
/// it; the whole write is tried again a few times then.
fn replace_with(path: &Path, bytes: &[u8], mode: Mode) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match replace_once(path, bytes, &mode) {
            Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied && tries < 100 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

fn replace_once(path: &Path, bytes: &[u8], mode: &Mode) -> std::io::Result<()> {
    use std::io::Write as _;
    let target = match std::fs::canonicalize(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(e),
    };
    // A name of this process and this write alone: writes running at the same time, in
    // this process or another, never touch each other's temporary file.
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}-{n}.poolgate-tmp", std::process::id()));
    let tmp = target.with_file_name(name);
    let permissions = match mode {
        Mode::Keep => std::fs::metadata(&target).ok().map(|m| m.permissions()).or_else(private_permissions),
        Mode::Private => private_permissions(),
    };
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // The temporary file is created with its final mode, so the bytes are never
        // readable by more users than the file they replace.
        #[cfg(unix)]
        if let Some(p) = &permissions {
            use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
            options.mode(p.mode());
        }
        let mut f = options.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        // The mode given at creation is reduced by the umask; this makes it exact.
        if let Some(p) = permissions {
            std::fs::set_permissions(&tmp, p)?;
        }
        std::fs::rename(&tmp, &target)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Read and write by the owner only.
#[cfg(unix)]
fn private_permissions() -> Option<std::fs::Permissions> {
    use std::os::unix::fs::PermissionsExt as _;
    Some(std::fs::Permissions::from_mode(0o600))
}

/// Windows files carry no Unix mode: the client file keeps the defaults of its directory.
#[cfg(not(unix))]
fn private_permissions() -> Option<std::fs::Permissions> {
    None
}

/// Creates `dir` and its missing parents, open to their owner only on Unix since they hold
/// files with the device URL; returns the ones it created, outermost first.
pub fn create_dirs(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let missing: Vec<PathBuf> =
        dir.ancestors().take_while(|d| !d.as_os_str().is_empty() && !d.exists()).map(Path::to_path_buf).collect();
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    Ok(missing.into_iter().rev().collect())
}

/// Removes the directories of `dirs` (outermost first) that are empty, innermost first.
pub fn remove_empty_dirs(dirs: &[PathBuf]) {
    for d in dirs.iter().rev() {
        let _ = std::fs::remove_dir(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_and_paths() {
        assert_eq!(fingerprint(b""), "cbf29ce484222325");
        assert_eq!(fingerprint(b"a"), "af63dc4c8601ec8c");
        assert_eq!(backup_path(Path::new("/x/settings.json")), PathBuf::from("/x/settings.json.poolgate-bak"));
    }

    #[test]
    fn a_replaced_file_holds_the_new_bytes_and_no_temporary_file_is_left() {
        let folder = crate::test_dir::TestDir::new("record");
        let dir = folder.path();
        let path = dir.join("settings.json");
        write_replacing(&path, b"first").unwrap();
        write_replacing(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        save(dir, &ClientFile::default()).unwrap();
        let names: Vec<String> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(!names.iter().any(|n| n.ends_with(".poolgate-tmp")), "{names:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
            write_replacing(&path, b"third").unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
            assert_eq!(std::fs::metadata(dir.join(FILE_NAME)).unwrap().permissions().mode() & 0o777, 0o600);
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            write_replacing(&link, b"fourth").unwrap();
            assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read(&path).unwrap(), b"fourth");
        }
    }

    #[test]
    fn a_file_of_the_first_version_reads_and_writes_back_the_same() {
        let first = "{\n  \"device_url\": \"http://h/d/0123456789.s\",\n  \"created_dirs\": [\n    \"/c\"\n  ]\n}\n";
        let file: ClientFile = serde_json::from_str(first).unwrap();
        assert!(file.addresses.is_empty() && file.if_down.is_none());
        assert_eq!(String::from_utf8(encode(&file)).unwrap(), first);
    }

    #[test]
    fn the_state_file_is_written_only_when_it_changes() {
        let folder = crate::test_dir::TestDir::new("record-state");
        let dir = folder.path();
        assert_eq!(load_state(dir), LaunchState::default());
        let state = LaunchState { last_answered: Some("https://gateway.example.org".into()) };
        save_state(dir, &state).unwrap();
        assert_eq!(load_state(dir), state);
        let written = std::fs::metadata(dir.join(STATE_FILE_NAME)).unwrap().modified().unwrap();
        save_state(dir, &state).unwrap();
        assert_eq!(std::fs::metadata(dir.join(STATE_FILE_NAME)).unwrap().modified().unwrap(), written);
        std::fs::write(dir.join(STATE_FILE_NAME), "not json").unwrap();
        assert_eq!(load_state(dir), LaunchState::default());
    }

    #[test]
    fn a_client_file_that_does_not_read_is_told_without_its_values() {
        let folder = crate::test_dir::TestDir::new("record-bad");
        let dir = folder.path();
        let secret = "S3cretS3cretS3cretS3cret";
        let url = format!("http://192.168.1.10:8080/d/a1b2c3d4e5.{secret}");
        for (body, kind) in [
            (format!(r#"{{"device_url":"{url}","addresses":"{url}"}}"#), "a member has the wrong type or value"),
            (format!(r#"{{"device_url":"{url}","if_down":"{url}"}}"#), "a member has the wrong type or value"),
            (format!(r#"{{"device_url":"{url}", {url}}}"#), "it is not valid JSON at line 1, column"),
            (format!(r#"{{"device_url":"{url}""#), "it ends too early at line 1, column"),
        ] {
            std::fs::write(dir.join(FILE_NAME), &body).unwrap();
            let e = load(dir).unwrap_err();
            assert!(e.contains(kind), "{e}");
            assert!(!e.contains(secret) && !e.contains("a1b2c3d4e5") && !e.contains("192.168.1.10"), "{e}");
        }
    }

    #[test]
    fn members_of_a_later_version_are_written_back() {
        let later = "{\n  \"device_url\": \"http://h/d/0123456789.s\",\n  \"future_field\": {\n    \"x\": 1\n  }\n}\n";
        let mut file: ClientFile = serde_json::from_str(later).unwrap();
        assert_eq!(String::from_utf8(encode(&file)).unwrap(), later);
        file.if_down = Some(IfDown::Direct);
        let text = String::from_utf8(encode(&file)).unwrap();
        assert!(text.contains("\"future_field\": {") && text.contains("\"if_down\": \"direct\""), "{text}");
    }

    #[test]
    fn writes_at_the_same_time_never_fail_each_other() {
        let folder = crate::test_dir::TestDir::new("record-race");
        let path = folder.path().join("claude-settings-x.json");
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..40 {
                        write_private(&path, format!("{{\"writer\":{t},\"time\":{i}}}").as_bytes())
                            .unwrap_or_else(|e| panic!("writer {t}, write {i}: {e}"));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let names: Vec<String> = std::fs::read_dir(folder.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["claude-settings-x.json"]);
    }

    #[test]
    fn the_settings_files_are_named_after_their_origin_alone() {
        let a = claude_settings_name("http://192.168.1.10:8080/d/0123456789.s3cret", None);
        assert_eq!(a, claude_settings_name("http://192.168.1.10:8080/d/9876543210.other", None));
        assert_ne!(a, claude_settings_name("https://gateway.example.org/d/0123456789.s3cret", None));
        assert!(a.starts_with("claude-settings-") && a.ends_with(".json") && !a.contains("s3cret"), "{a}");
        // A launch served by one pool has a file of its own at the same origin.
        let pooled = "http://192.168.1.10:8080/d/0123456789.s3cret/pool/redteam";
        let p = claude_settings_name(pooled, Some("redteam"));
        assert_ne!(p, a);
        assert_ne!(p, claude_settings_name(pooled, Some("other")));
        assert_eq!(
            p,
            claude_settings_name("http://192.168.1.10:8080/d/9876543210.other/pool/redteam", Some("redteam"))
        );
        assert!(p.starts_with("claude-settings-") && p.ends_with(".json") && !p.contains("s3cret"), "{p}");
        let folder = crate::test_dir::TestDir::new("record-launch-files");
        let dir = folder.path();
        for name in [a.as_str(), p.as_str(), STATE_FILE_NAME, FILE_NAME, "claude-settings.txt"] {
            std::fs::write(dir.join(name), "{}").unwrap();
        }
        let mut settings = vec![dir.join(&a), dir.join(&p)];
        settings.sort();
        assert_eq!(launch_files(dir), [vec![dir.join(STATE_FILE_NAME)], settings].concat());
    }

    #[cfg(unix)]
    #[test]
    fn new_files_and_folders_are_their_owners_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = crate::test_dir::TestDir::new("record-modes");
        let dir = folder.path().join("codex").join("inner");
        let created = create_dirs(&dir).unwrap();
        assert_eq!(created.len(), 2);
        for d in &created {
            assert_eq!(std::fs::metadata(d).unwrap().permissions().mode() & 0o777, 0o700, "{}", d.display());
        }
        let path = dir.join("config.toml");
        write_replacing(&path, b"x = 1\n").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn roundtrips_through_json() {
        let file = ClientFile {
            device_url: Some("http://h/d/0123456789.s".into()),
            addresses: vec!["https://gateway.example.org".into()],
            if_down: Some(IfDown::Direct),
            created_dirs: vec![PathBuf::from("/c")],
            changes: vec![FileChange {
                client: ClientKind::Codex,
                path: PathBuf::from("/c/config.toml"),
                backup: None,
                created_dirs: Vec::new(),
                written_len: 3,
                written_hash: fingerprint(b"abc"),
                edited_between: false,
                edit: Edit::Toml(TomlUndo { block_prefix: Some("\n".into()), ..TomlUndo::default() }),
            }],
            extra: serde_json::Map::new(),
        };
        let back: ClientFile = serde_json::from_slice(&encode(&file)).unwrap();
        assert_eq!(back, file);
        assert!(file.changes[0].unchanged_since(b"abc") && !file.changes[0].unchanged_since(b"abd"));
        let text = String::from_utf8(encode(&file)).unwrap();
        assert!(text.contains("\"format\": \"toml\"") && text.contains("\"client\": \"codex\""), "{text}");
        assert!(text.contains("\"if_down\": \"direct\""), "{text}");
    }
}
