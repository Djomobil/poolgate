//! Finding a client on PATH and starting it with its arguments unchanged.
//!
//! On Windows a client is an `.exe`, a `.cmd`/`.bat` shim (npm installs these) or a `.ps1`
//! shim. An `.exe` and a `.cmd` are started by the standard library, whose batch-file
//! quoting carries every argument through cmd.exe unchanged and refuses the ones it cannot
//! carry. A `.ps1` is started through PowerShell with each argument as a single-quoted
//! literal of an encoded command.

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long `<client> --version` may take.
pub const VERSION_WAIT: Duration = Duration::from_secs(5);

/// How a program file is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shim {
    /// Started directly: an executable, or a script with a `#!` line on Unix.
    Exe,
    /// A `.cmd` or `.bat` file, started through cmd.exe.
    Batch,
    /// A `.ps1` file, started through PowerShell.
    PowerShell,
}

/// A program found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub path: PathBuf,
    pub shim: Shim,
}

impl Program {
    /// The program at `path`, classified by its extension.
    pub fn at(path: PathBuf) -> Program {
        let ext = path.extension().and_then(OsStr::to_str).unwrap_or_default().to_ascii_lowercase();
        let shim = match ext.as_str() {
            "cmd" | "bat" if cfg!(windows) => Shim::Batch,
            "ps1" if cfg!(windows) => Shim::PowerShell,
            _ => Shim::Exe,
        };
        Program { path, shim }
    }

    /// The file name, for messages.
    pub fn file_name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

/// Looks `name` up in the directories of `path_var`. On Windows every extension of
/// `pathext` (default `.COM;.EXE;.BAT;.CMD`) is tried in each directory in turn, then `.ps1`
/// in each directory; a file without extension is never taken, since it cannot be started
/// there. Elsewhere the file must carry an execute bit.
pub fn find(name: &str, path_var: Option<&OsStr>, pathext: Option<&OsStr>) -> Option<Program> {
    let dirs: Vec<PathBuf> =
        path_var.map(|p| std::env::split_paths(p).filter(|d| d.is_absolute()).collect()).unwrap_or_default();
    if cfg!(windows) {
        let exts: Vec<String> = pathext
            .and_then(OsStr::to_str)
            .filter(|p| !p.trim().is_empty())
            .unwrap_or(".COM;.EXE;.BAT;.CMD")
            .split(';')
            .map(str::trim)
            .filter(|e| e.starts_with('.') && e.len() > 1)
            .map(str::to_owned)
            .collect();
        let has_ext = Path::new(name).extension().is_some_and(|e| {
            exts.iter().chain([".ps1".to_owned()].iter()).any(|x| x[1..].eq_ignore_ascii_case(&e.to_string_lossy()))
        });
        for dir in &dirs {
            if has_ext && dir.join(name).is_file() {
                return Some(Program::at(dir.join(name)));
            }
            for ext in &exts {
                let candidate = dir.join(format!("{name}{ext}"));
                if candidate.is_file() {
                    return Some(Program::at(candidate));
                }
            }
        }
        dirs.iter().map(|d| d.join(format!("{name}.ps1"))).find(|c| c.is_file()).map(Program::at)
    } else {
        dirs.iter().map(|d| d.join(name)).find(|c| is_executable(c)).map(Program::at)
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Resolves the program of `poolgate run`: a name with a directory part is taken as a path
/// (on Windows with the PATHEXT extensions tried when it has none), any other is looked up.
pub fn resolve(program: &OsStr, path_var: Option<&OsStr>, pathext: Option<&OsStr>) -> Option<Program> {
    let as_path = Path::new(program);
    if as_path.components().count() > 1 || as_path.is_absolute() {
        if as_path.is_file() {
            return Some(Program::at(as_path.to_path_buf()));
        }
        let dir = as_path.parent()?;
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        let dir = std::path::absolute(dir).ok()?;
        let name = as_path.file_name()?.to_str()?;
        return if cfg!(windows) { find(name, Some(dir.as_os_str()), pathext) } else { None };
    }
    find(program.to_str()?, path_var, pathext)
}

/// Why an argument list cannot be handed to a program unchanged. Names the argument by
/// position only: an argument may hold the device URL.
fn refuse(program: &Program, args: &[OsString], host: Option<&Path>) -> Result<(), String> {
    let windows_powershell =
        host.and_then(Path::file_stem).is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case("powershell"));
    for (n, arg) in args.iter().enumerate() {
        let text = arg.to_string_lossy();
        let line_break = text.contains(['\r', '\n', '\0']);
        let why = match program.shim {
            Shim::Exe => None,
            Shim::Batch if line_break => Some("contains a line break"),
            Shim::PowerShell if line_break => Some("contains a line break"),
            Shim::PowerShell if windows_powershell && text.contains('"') => {
                Some("contains a double quote, which Windows PowerShell does not pass on unchanged")
            }
            Shim::PowerShell if windows_powershell && text.is_empty() => {
                Some("is empty, which Windows PowerShell drops")
            }
            _ => None,
        };
        if let Some(why) = why {
            return Err(format!(
                "argument {} {why}; it cannot be passed unchanged through {}. Start the program it runs directly.",
                n + 1,
                program.file_name()
            ));
        }
    }
    Ok(())
}

/// The command that starts `program` with `args`, which reach it unchanged. `powershell` is
/// the PowerShell to start a `.ps1` with.
pub fn command(program: &Program, args: &[OsString], powershell: Option<&Path>) -> Result<Command, String> {
    refuse(program, args, powershell)?;
    match program.shim {
        Shim::Exe | Shim::Batch => {
            let mut cmd = Command::new(&program.path);
            cmd.args(args);
            Ok(cmd)
        }
        Shim::PowerShell => {
            let host =
                powershell.ok_or_else(|| format!("{} needs PowerShell, which was not found", program.file_name()))?;
            let mut script = format!("& {}", ps_literal(&program.path.to_string_lossy()));
            for arg in args {
                script.push(' ');
                script.push_str(&ps_literal(&arg.to_string_lossy()));
            }
            script.push_str("; exit $LASTEXITCODE");
            let mut cmd = Command::new(host);
            cmd.args(["-NoLogo", "-NoProfile", "-EncodedCommand"]).arg(utf16_base64(&script));
            Ok(cmd)
        }
    }
}

/// The PowerShell that starts `.ps1` shims: `pwsh` on PATH, else Windows PowerShell.
pub fn powershell(path_var: Option<&OsStr>, pathext: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(p) = find("pwsh", path_var, pathext).filter(|p| p.shim == Shim::Exe) {
        return Some(p.path);
    }
    if let Some(p) = find("powershell", path_var, pathext).filter(|p| p.shim == Shim::Exe) {
        return Some(p.path);
    }
    let root = std::env::var_os("SystemRoot")?;
    let p = PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    p.is_file().then_some(p)
}

/// A PowerShell single-quoted literal. PowerShell also takes the typographic single quotes
/// as delimiters, so they are doubled like `'`.
fn ps_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// Base64 of the UTF-16LE form of `s`, as `-EncodedCommand` takes it.
fn utf16_base64(s: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(chunk.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        for k in 0..4 {
            if k <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * k)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The first line `<program> --version` prints, within `VERSION_WAIT`; `None` when it
/// fails, prints nothing or takes longer.
pub fn version(program: &Program, powershell: Option<&Path>) -> Option<String> {
    let mut cmd = command(program, &[OsString::from("--version")], powershell).ok()?;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        let _ = tx.send(out);
    });
    let deadline = Instant::now() + VERSION_WAIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out =
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(200))).ok()?;
    if !status.success() {
        return None;
    }
    String::from_utf8_lossy(&out).lines().map(str::trim).find(|l| !l.is_empty()).map(|l| l.chars().take(100).collect())
}

/// Starts `program` with `args`, the variables of `remove` taken out of its environment and
/// `env` added to it, and ends this process with its exit code. On Unix this process becomes
/// the program. On Windows it waits, ignoring Ctrl+C itself so that the program alone
/// handles it, and exits with the program's code.
pub fn run(
    program: &Program,
    args: &[OsString],
    env: &[(String, OsString)],
    remove: &[&str],
    powershell: Option<&Path>,
) -> ExitCode {
    let mut cmd = match command(program, args, powershell) {
        Ok(cmd) => cmd,
        Err(e) => {
            eprintln!("poolgate: {e}");
            return ExitCode::FAILURE;
        }
    };
    for name in remove {
        cmd.env_remove(name);
    }
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    start(program, cmd)
}

#[cfg(unix)]
fn start(program: &Program, mut cmd: Command) -> ExitCode {
    use std::os::unix::process::CommandExt as _;
    let e = cmd.exec();
    eprintln!("poolgate: cannot start {}: {e}", program.path.display());
    ExitCode::FAILURE
}

#[cfg(windows)]
fn start(program: &Program, mut cmd: Command) -> ExitCode {
    end_children_with_this_process();
    let guard = ctrl_c_guard();
    let status = match cmd.spawn().and_then(|mut child| child.wait()) {
        Ok(status) => status,
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            eprintln!(
                "poolgate: an argument cannot be passed unchanged through {}; start the program it runs directly.",
                program.file_name()
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("poolgate: cannot start {}: {e}", program.path.display());
            return ExitCode::FAILURE;
        }
    };
    drop(guard);
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(status.code().unwrap_or(1))
}

/// Puts this process, and so every process it starts from now on, in a job object that
/// Windows ends with all its processes once its last handle closes, which happens when this
/// process ends however it ends: a client the wrapper started does not outlive it. When the
/// job cannot be set up, the wrapper runs without it. A process started with an explicit
/// request to leave the job (CREATE_BREAKAWAY_FROM_JOB) may leave it.
#[cfg(windows)]
fn end_children_with_this_process() {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: plain Win32 calls on handles this function owns. `info` is a zeroed plain-data
    // struct, valid for every field, passed with its exact size. The job handle is
    // deliberately kept open for the life of the process; it is closed only on failure.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        let set = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if set == 0 || AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            CloseHandle(job);
        }
    }
}

/// While it lives, Ctrl+C and Ctrl+Break no longer end this process: tokio's console
/// handler reports them handled as long as a listener exists. The child, attached to the
/// same console, still receives them.
#[cfg(windows)]
fn ctrl_c_guard() -> Option<CtrlCGuard> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
    let listeners = {
        let _entered = runtime.enter();
        (tokio::signal::windows::ctrl_c().ok()?, tokio::signal::windows::ctrl_break().ok()?)
    };
    Some(CtrlCGuard { _listeners: listeners, _runtime: runtime })
}

#[cfg(windows)]
struct CtrlCGuard {
    _listeners: (tokio::signal::windows::CtrlC, tokio::signal::windows::CtrlBreak),
    _runtime: tokio::runtime::Runtime,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_reference_alphabet() {
        assert_eq!(utf16_base64(""), "");
        // "a" is 61 00 in UTF-16LE; "ab" is 61 00 62 00.
        assert_eq!(utf16_base64("a"), "YQA=");
        assert_eq!(utf16_base64("ab"), "YQBiAA==");
        assert_eq!(utf16_base64("abc"), "YQBiAGMA");
    }

    #[test]
    fn powershell_literals() {
        assert_eq!(ps_literal("a b"), "'a b'");
        assert_eq!(ps_literal("it's"), "'it''s'");
        assert_eq!(ps_literal("\u{2019}$x"), "'\u{2019}\u{2019}$x'");
        assert_eq!(ps_literal(""), "''");
    }

    #[test]
    fn refusals_name_the_position_only() {
        let batch = Program { path: PathBuf::from(r"C:\x\codex.cmd"), shim: Shim::Batch };
        let secret = OsString::from("base_url=\"http://h/d/0123456789.secret\"\n");
        let err = refuse(&batch, &[OsString::from("ok"), secret], None).unwrap_err();
        assert!(err.contains("argument 2") && err.contains("codex.cmd") && !err.contains("secret"), "{err}");
        assert!(refuse(&batch, &[OsString::from("a \"b\" %PATH% ^&|!")], None).is_ok());
        let ps = Program { path: PathBuf::from(r"C:\x\codex.ps1"), shim: Shim::PowerShell };
        // Joined, so that every system this runs on reads the last part as the file name.
        let five = Path::new("WindowsPowerShell").join("v1.0").join("powershell.exe");
        let seven = Path::new("PowerShell").join("7").join("pwsh.exe");
        assert!(refuse(&ps, &[OsString::from("a\"b")], Some(&five)).is_err());
        assert!(refuse(&ps, &[OsString::new()], Some(&five)).is_err());
        assert!(refuse(&ps, &[OsString::from("a\"b"), OsString::new()], Some(&seven)).is_ok());
        let exe = Program { path: PathBuf::from("claude"), shim: Shim::Exe };
        assert!(refuse(&exe, &[OsString::from("a\nb")], None).is_ok());
    }

    #[test]
    fn classification() {
        assert_eq!(Program::at(PathBuf::from("x.EXE")).shim, Shim::Exe);
        let batch = if cfg!(windows) { Shim::Batch } else { Shim::Exe };
        assert_eq!(Program::at(PathBuf::from("x.Cmd")).shim, batch);
        assert_eq!(Program::at(PathBuf::from("x.bat")).shim, batch);
    }

    #[test]
    fn finds_in_path_order() {
        let root = crate::test_dir::TestDir::new("launch");
        let (a, b) = (root.path().join("a"), root.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        assert!(find("tool", Some(&path), None).is_none());
        if cfg!(windows) {
            // Windows file names ignore letter case; the path keeps the PATHEXT spelling.
            let same = |found: &Program, want: PathBuf| {
                assert!(
                    found.path.to_string_lossy().eq_ignore_ascii_case(&want.to_string_lossy()),
                    "{found:?} {want:?}"
                )
            };
            std::fs::write(a.join("tool"), "#!/bin/sh\n").unwrap();
            std::fs::write(a.join("tool.ps1"), "").unwrap();
            std::fs::write(b.join("tool.cmd"), "").unwrap();
            let found = find("tool", Some(&path), None).unwrap();
            same(&found, b.join("tool.cmd"));
            assert_eq!(found.shim, Shim::Batch);
            std::fs::write(b.join("tool.exe"), "").unwrap();
            same(&find("tool", Some(&path), Some(OsStr::new(".EXE;.CMD"))).unwrap(), b.join("tool.exe"));
            same(&find("tool", Some(&path), Some(OsStr::new(".CMD;.EXE"))).unwrap(), b.join("tool.cmd"));
            std::fs::remove_file(b.join("tool.cmd")).unwrap();
            std::fs::remove_file(b.join("tool.exe")).unwrap();
            let found = find("tool", Some(&path), None).unwrap();
            same(&found, a.join("tool.ps1"));
            assert_eq!(found.shim, Shim::PowerShell);
        }
    }
}
