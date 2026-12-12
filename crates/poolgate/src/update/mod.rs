//! `poolgate update`: replaces this program with the latest release, after checking it; nothing changes on any failure.

use std::cmp::Ordering;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

pub mod archive;
mod fetch;
mod install;

/// The project's GitHub address, whose releases `update` installs.
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

/// Set, to anything but white space, inside the container images: `update` refuses there.
pub const CONTAINER_VARIABLE: &str = "POOLGATE_IN_CONTAINER";

/// The refusal inside a container.
pub const IN_CONTAINER: &str = r#"this poolgate runs inside a container, and a container is upgraded by running a newer image, not by changing the program inside it. With Docker Compose: `docker compose pull`, then `docker compose up -d` (see "Upgrading" in docs/operations.md). If you installed poolgate in this container yourself, run the install script again. Nothing was changed."#;

/// The refusal for a program built without `POOLGATE_RELEASE_TARGET`.
pub const FROM_SOURCE: &str = "this poolgate was built from source, so no release archive is known to match it. Build the newer version the same way, or install a release with the install script (see https://github.com/Djomobil/poolgate#install-the-binary). Nothing was changed.";

/// What `update` sends as its `User-Agent`, and the only thing it tells GitHub.
const USER_AGENT: &str = concat!("poolgate/", env!("CARGO_PKG_VERSION"));

/// A staged file this much older than the run is left over from an interrupted one.
const LEFTOVER_AGE: Duration = Duration::from_secs(3600);

/// The targets a release publishes an archive for, as in release.yml.
const RELEASE_TARGETS: [&str; 5] = [
    "x86_64-pc-windows-msvc",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
];

/// One run of `update`.
pub struct Request<'a> {
    /// The repository's address, `https://github.com/<owner>/<name>`, with no trailing slash.
    pub origin: &'a str,
    /// The release target this program was built for.
    pub target: &'a str,
    /// This program's version, `X.Y.Z`.
    pub current: &'a str,
    /// The program file replaced.
    pub program: &'a Path,
    /// Where the install script put the licence notices, refreshed when they are there.
    pub notices: Option<&'a Path>,
    /// Only tells whether a newer release exists.
    pub check: bool,
}

/// A release version, `X.Y.Z`, ordered by number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64, pub u64, pub u64);

impl Version {
    /// Three parts separated by `.`, each made of ASCII digits only and fitting a `u64`;
    /// `None` for anything else, a pre-release suffix included.
    pub fn parse(text: &str) -> Option<Version> {
        let mut numbers = [0u64; 3];
        let mut parts = text.split('.');
        for number in &mut numbers {
            let part = parts.next()?;
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            *number = part.parse().ok()?;
        }
        if parts.next().is_some() {
            return None;
        }
        let [major, minor, patch] = numbers;
        Some(Version(major, minor, patch))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// How a run that did not fail ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// This program is the latest release.
    Latest(Version),
    /// This program is newer than the latest release, which is never installed over it.
    Newer { this: Version, latest: Version },
    /// `--check` found a newer release and installed nothing.
    Available(Version),
    /// The program file now holds the latest release.
    Upgraded { from: Version, to: Version },
}

/// Asks which release is the latest and, unless `check` or there is nothing newer, installs
/// it in place of `req.program`. Prints its progress on standard output. `Err` holds the
/// whole error text, without the `poolgate update: ` prefix; the program file is then as it
/// was.
pub fn run(req: &Request<'_>) -> Result<Outcome, String> {
    let current = Version::parse(req.current)
        .ok_or_else(|| unchanged(format!("this program's version ({}) is not a release version", req.current)))?;
    let (asset, program_name) =
        asset(req.target).ok_or_else(|| unchanged(format!("no release archive is published for {}", req.target)))?;
    println!("This program: {} (poolgate {current}, {})", req.program.display(), req.target);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| unchanged(format!("cannot start the download ({e})")))?;
    let client = {
        let _context = runtime.enter();
        pg_upstream::http_client(USER_AGENT).map_err(|e| unchanged(format!("cannot start the download ({e})")))?
    };

    let latest = runtime.block_on(fetch::latest(&client, req.origin)).map_err(unchanged)?;
    match latest.cmp(&current) {
        Ordering::Equal => {
            println!("poolgate {latest} is the latest release; nothing to do.");
            return Ok(Outcome::Latest(latest));
        }
        Ordering::Less => {
            println!("This poolgate ({current}) is newer than the latest release ({latest}); nothing to do.");
            return Ok(Outcome::Newer { this: current, latest });
        }
        Ordering::Greater => {}
    }
    println!("Latest release: poolgate {latest}");
    if req.check {
        println!("Run `poolgate update` to install it.");
        return Ok(Outcome::Available(latest));
    }

    let dir = install::folder_of(req.program);
    install::remove_leftovers(dir, &install::file_name_of(req.program), LEFTOVER_AGE);
    let mut staged = install::stage(req.program).map_err(unchanged)?;

    let archive_url = format!("{}/releases/download/v{latest}/{asset}", req.origin);
    println!("Downloading {archive_url}");
    let sum_url = format!("{archive_url}.sha256");
    let (sum, archive) = runtime
        .block_on(async {
            let sum =
                fetch::fetch(&client, &fetch::start_url(&sum_url)?, fetch::MAX_SUM_BYTES, fetch::SMALL_TIMEOUT).await?;
            let archive = fetch::fetch(
                &client,
                &fetch::start_url(&archive_url)?,
                fetch::MAX_ARCHIVE_BYTES,
                fetch::ARCHIVE_TIMEOUT,
            )
            .await?;
            Ok::<_, String>((sum, archive))
        })
        .map_err(unchanged)?;
    drop(client);
    drop(runtime);

    let expected = fetch::published_sha256(&sum)
        .ok_or_else(|| unchanged(format!("{asset}.sha256 does not hold a SHA-256 checksum")))?;
    let actual = hex::encode(Sha256::digest(&archive));
    if expected != actual {
        return Err(unchanged(format!(
            "{asset} does not match its published SHA-256 (expected {expected}, got {actual}). Run it again; if the two still differ, do not install that archive by hand, and report it (see SECURITY.md)"
        )));
    }
    println!("Checksum verified: {actual}");

    let unpacked = archive::unpack(&asset, &archive, program_name).map_err(unchanged)?;
    drop(archive);
    staged.write(&unpacked.program).map_err(unchanged)?;
    let reported = install::reports_version(staged.path()).map_err(unchanged)?;
    let wanted = format!("poolgate {latest}");
    if reported != wanted {
        let shown: String = reported.chars().take(100).collect();
        return Err(unchanged(format!("the downloaded program reports \"{shown}\", not \"{wanted}\"")));
    }
    println!("The new program reports: {reported}");

    let aside = install::replace(req.program, staged)?;
    println!("Upgraded {} from {current} to {latest}.", req.program.display());
    if let Some(notices) = req.notices {
        match install::refresh_notices(notices, &unpacked.notices) {
            Ok(true) => println!("Licence notices refreshed in {}.", notices.display()),
            Ok(false) => {}
            Err(e) => eprintln!("WARNING: could not refresh the licence notices in {}: {e}", notices.display()),
        }
    }
    if let Some(aside) = aside {
        println!(
            "The previous program is kept as {} while it is in use; the next upgrade, by `poolgate update` or the install script, removes it.",
            aside.display()
        );
    }
    println!("Release notes: {}/releases/tag/v{latest}", req.origin);
    println!(
        "NOTE: a `poolgate serve` that is running keeps {current} until it is restarted. Take a backup before you restart it (`poolgate backup --to <DIR>`): the new version may upgrade the database, and {current} cannot open it afterwards."
    );
    Ok(Outcome::Upgraded { from: current, to: latest })
}

/// The release target this program was built for, from `POOLGATE_RELEASE_TARGET` at build
/// time; `None` for a program built from source.
pub fn release_target() -> Option<&'static str> {
    option_env!("POOLGATE_RELEASE_TARGET").filter(|target| !target.is_empty())
}

/// True inside a container: `marker` (the image's `POOLGATE_IN_CONTAINER`) is set, or on
/// Linux the file Docker or Podman puts at the root `exists`.
pub fn in_container(marker: bool, exists: impl Fn(&Path) -> bool) -> bool {
    marker
        || (cfg!(target_os = "linux") && (exists(Path::new("/.dockerenv")) || exists(Path::new("/run/.containerenv"))))
}

/// The file of the program that runs. On Unix the real file behind a symbolic link, which is
/// the one replaced. `Err` holds the whole error text.
pub fn this_program() -> Result<PathBuf, String> {
    let failed = |e: std::io::Error| unchanged(format!("cannot find this program's file ({e})"));
    let path = std::env::current_exe().map_err(failed)?;
    if cfg!(unix) { std::fs::canonicalize(&path).map_err(failed) } else { Ok(path) }
}

/// Where the install script put the licence notices: on Windows the program's folder; on
/// Unix `<XDG_DATA_HOME, else HOME/.local/share>/doc/poolgate`, `None` when neither is set.
pub fn notice_dir(program: &Path, xdg_data_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    if cfg!(windows) {
        return program.parent().map(Path::to_path_buf);
    }
    let share = match (xdg_data_home, home) {
        (Some(data), _) => PathBuf::from(data),
        (None, Some(home)) => PathBuf::from(home).join(".local").join("share"),
        (None, None) => return None,
    };
    Some(share.join("doc").join("poolgate"))
}

/// The archive a release publishes for `target` and the program's name inside it; `None`
/// for a target that has no release archive.
fn asset(target: &str) -> Option<(String, &'static str)> {
    if !RELEASE_TARGETS.contains(&target) {
        return None;
    }
    Some(if target == "x86_64-pc-windows-msvc" {
        (format!("poolgate-{target}.zip"), "poolgate.exe")
    } else {
        (format!("poolgate-{target}.tar.gz"), "poolgate")
    })
}

/// A failure's whole text: its sentence, then that the program was left as it was.
fn unchanged(body: impl fmt::Display) -> String {
    format!("{body}. Nothing was changed.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_three_numbers_and_compare_by_number() {
        assert_eq!(Version::parse("0.2.0"), Some(Version(0, 2, 0)));
        assert_eq!(Version::parse("10.20.30"), Some(Version(10, 20, 30)));
        for refused in ["", "1.2", "1.2.3.4", " 1.2.3", "1.2.3 ", "+1.2.3", "1.+2.3", "0.2.0-rc1", "1..3", "a.b.c"] {
            assert_eq!(Version::parse(refused), None, "{refused:?}");
        }
        assert_eq!(Version::parse("18446744073709551615.0.0"), Some(Version(u64::MAX, 0, 0)));
        assert_eq!(Version::parse("18446744073709551616.0.0"), None, "a part over u64");
        assert!(Version::parse("0.10.0").unwrap() > Version::parse("0.9.9").unwrap());
        assert!(Version(1, 0, 0) > Version(0, 99, 99));
        assert_eq!(Version(0, 2, 0).to_string(), "0.2.0");
    }

    #[test]
    fn each_release_target_has_its_archive() {
        assert_eq!(
            asset("x86_64-pc-windows-msvc"),
            Some(("poolgate-x86_64-pc-windows-msvc.zip".to_owned(), "poolgate.exe"))
        );
        for target in
            ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "aarch64-apple-darwin", "x86_64-apple-darwin"]
        {
            assert_eq!(asset(target), Some((format!("poolgate-{target}.tar.gz"), "poolgate")), "{target}");
        }
        assert_eq!(asset("x86_64-unknown-linux-gnu"), None);
        assert_eq!(asset(""), None);
    }

    #[test]
    fn a_container_is_recognised_by_its_marker_or_its_files() {
        assert!(in_container(true, |_| false));
        assert!(!in_container(false, |_| false));
        #[cfg(target_os = "linux")]
        {
            assert!(in_container(false, |p| p == Path::new("/.dockerenv")));
            assert!(in_container(false, |p| p == Path::new("/run/.containerenv")));
            assert!(!in_container(false, |p| p == Path::new("/run/other")));
        }
        #[cfg(not(target_os = "linux"))]
        assert!(!in_container(false, |_| true), "the files count on Linux only");
    }

    #[test]
    fn the_notice_folder_follows_the_install_scripts() {
        let program = Path::new("/opt/bin/poolgate");
        #[cfg(unix)]
        {
            let some = |s: &str| Some(OsString::from(s));
            assert_eq!(
                notice_dir(program, some("/data"), some("/home/ana")),
                Some(PathBuf::from("/data/doc/poolgate"))
            );
            assert_eq!(
                notice_dir(program, None, some("/home/ana")),
                Some(PathBuf::from("/home/ana/.local/share/doc/poolgate"))
            );
            assert_eq!(notice_dir(program, None, None), None);
        }
        #[cfg(windows)]
        {
            let some = |s: &str| Some(OsString::from(s));
            assert_eq!(notice_dir(program, some("/data"), some("/home/ana")), Some(PathBuf::from("/opt/bin")));
            assert_eq!(notice_dir(program, None, None), Some(PathBuf::from("/opt/bin")));
        }
    }

    #[test]
    fn every_error_text_says_nothing_was_changed() {
        assert_eq!(
            unchanged("no release archive is published for x"),
            "no release archive is published for x. Nothing was changed."
        );
        assert!(IN_CONTAINER.ends_with(" Nothing was changed."));
        assert!(FROM_SOURCE.ends_with(" Nothing was changed."));
    }
}
