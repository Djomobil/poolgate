//! `poolgate update`: release archives taken apart, the whole upgrade against a release stub
//! served on 127.0.0.1, and the built binary's refusals. No test contacts the Internet: the
//! stub plays GitHub, with the same redirects, and the archive it serves holds a copy of the
//! binary these tests are built with.

mod common;

use std::collections::HashMap;
use std::future::IntoFuture as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

use axum::extract::State;
use axum::http::header::LOCATION;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use common::*;
use flate2::Compression;
use flate2::write::{DeflateEncoder, GzEncoder};
use poolgate::update::archive::{self, NOTICES, Unpacked};
use poolgate::update::{Outcome, Request, Version};
use sha2::{Digest, Sha256};

const EXE: &str = env!("CARGO_BIN_EXE_poolgate");
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// What the archive tests use as a program: a few bytes, so that every test stays quick.
const FAKE_PROGRAM: &[u8] = b"#!/bin/sh\necho poolgate 9.9.9\n";

// ---------------------------------------------------------------------------------------
// Archive builders
// ---------------------------------------------------------------------------------------

/// A tar.gz holding each entry as a regular file under its name, written as given.
fn tar_gz_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let entries: Vec<(&str, tar::EntryType, &[u8])> =
        entries.iter().map(|(name, data)| (*name, tar::EntryType::Regular, *data)).collect();
    tar_gz_with(&entries)
}

/// A tar.gz holding each entry with its type. The name is written into the header as it is,
/// `..` included; a link points at `elsewhere` and holds no data.
fn tar_gz_with(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, kind, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(*kind);
        header.set_mode(0o755);
        let data: &[u8] = if kind.is_file() { data } else { &[] };
        if kind.is_symlink() {
            header.set_link_name("elsewhere").unwrap();
        }
        header.set_size(data.len() as u64);
        header.set_cksum();
        builder.append(&header, data).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// A zip holding each entry under its name, stored (`method` 0) or deflated (8): local
/// headers, the central directory and the end record, as `7z a -tzip` writes them.
fn zip_of(entries: &[(&str, &[u8])], method: u16) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let packed = if method == 8 {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(data).unwrap();
            encoder.finish().unwrap()
        } else {
            data.to_vec()
        };
        let offset = u32::try_from(out.len()).unwrap();
        // From "version needed" to "extra field length": the same in both headers.
        let mut shared = Vec::new();
        shared.extend(20u16.to_le_bytes());
        shared.extend(0u16.to_le_bytes());
        shared.extend(method.to_le_bytes());
        shared.extend(0u16.to_le_bytes());
        shared.extend(0x21u16.to_le_bytes());
        shared.extend(crc.sum().to_le_bytes());
        shared.extend(u32::try_from(packed.len()).unwrap().to_le_bytes());
        shared.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
        shared.extend(u16::try_from(name.len()).unwrap().to_le_bytes());
        shared.extend(0u16.to_le_bytes());

        out.extend([0x50, 0x4b, 0x03, 0x04]);
        out.extend(&shared);
        out.extend(name.as_bytes());
        out.extend(&packed);

        central.extend([0x50, 0x4b, 0x01, 0x02]);
        central.extend(20u16.to_le_bytes());
        central.extend(&shared);
        central.extend(0u16.to_le_bytes());
        central.extend(0u16.to_le_bytes());
        central.extend(0u16.to_le_bytes());
        central.extend(0u32.to_le_bytes());
        central.extend(offset.to_le_bytes());
        central.extend(name.as_bytes());
    }
    let count = u16::try_from(entries.len()).unwrap();
    let directory_offset = u32::try_from(out.len()).unwrap();
    let directory_size = u32::try_from(central.len()).unwrap();
    out.extend(central);
    out.extend([0x50, 0x4b, 0x05, 0x06]);
    out.extend(0u16.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend(directory_size.to_le_bytes());
    out.extend(directory_offset.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

/// Where the first central directory header of a zip from `zip_of` starts.
fn first_central_header(zip: &[u8]) -> usize {
    let end = zip.len() - 22;
    u32::from_le_bytes(zip[end + 16..end + 20].try_into().unwrap()) as usize
}

/// Each notice with a content naming it.
fn notice_contents() -> Vec<(&'static str, Vec<u8>)> {
    NOTICES.iter().map(|name| (*name, format!("{name} of the release").into_bytes())).collect()
}

/// `program` under `program_name`, then every notice.
fn entries_with<'a>(
    program_name: &'a str,
    program: &'a [u8],
    notices: &'a [(&'static str, Vec<u8>)],
) -> Vec<(&'a str, &'a [u8])> {
    let mut entries = vec![(program_name, program)];
    entries.extend(notices.iter().map(|(name, data)| (*name, data.as_slice())));
    entries
}

/// The error of an archive that must be refused.
fn refused(result: Result<Unpacked, String>) -> String {
    match result {
        Ok(_) => panic!("the archive was accepted"),
        Err(e) => e,
    }
}

/// The notices of an unpacked archive, sorted by name.
fn sorted(mut notices: Vec<(&'static str, Vec<u8>)>) -> Vec<(&'static str, Vec<u8>)> {
    notices.sort();
    notices
}

// ---------------------------------------------------------------------------------------
// Archives
// ---------------------------------------------------------------------------------------

#[test]
fn the_program_and_the_notices_come_out_of_a_tar_gz() {
    let notices = notice_contents();
    for prefix in ["", "./"] {
        let names: Vec<String> =
            ["poolgate", NOTICES[0], NOTICES[1], NOTICES[2]].iter().map(|name| format!("{prefix}{name}")).collect();
        let mut entries: Vec<(&str, &[u8])> =
            vec![("README.md", &b"read me"[..]), ("sub/LICENSE-MIT", &b"not this one"[..])];
        entries.push((names[0].as_str(), FAKE_PROGRAM));
        for (name, (_, data)) in names[1..].iter().zip(&notices) {
            entries.push((name.as_str(), data.as_slice()));
        }
        let archive = tar_gz_of(&entries);
        let unpacked = archive::unpack("poolgate-x86_64-unknown-linux-musl.tar.gz", &archive, "poolgate").unwrap();
        assert_eq!(unpacked.program, FAKE_PROGRAM, "prefix {prefix:?}");
        assert_eq!(sorted(unpacked.notices), sorted(notices.clone()), "prefix {prefix:?}");
    }

    let only_program = tar_gz_of(&[("poolgate", FAKE_PROGRAM)]);
    let unpacked = archive::unpack("a.tar.gz", &only_program, "poolgate").unwrap();
    assert!(unpacked.notices.is_empty(), "a missing notice is not an error");
}

#[test]
fn the_program_and_the_notices_come_out_of_a_zip() {
    let notices = notice_contents();
    for method in [0, 8] {
        let mut entries = vec![("sub/poolgate.exe", &b"not this one"[..])];
        entries.extend(entries_with("poolgate.exe", FAKE_PROGRAM, &notices));
        let archive = zip_of(&entries, method);
        let unpacked = archive::unpack("poolgate-x86_64-pc-windows-msvc.zip", &archive, "poolgate.exe").unwrap();
        assert_eq!(unpacked.program, FAKE_PROGRAM, "method {method}");
        assert_eq!(sorted(unpacked.notices), sorted(notices.clone()), "method {method}");
    }
    let empty_program = zip_of(&[("poolgate.exe", b"")], 8);
    assert_eq!(archive::unpack("a.zip", &empty_program, "poolgate.exe").unwrap().program, b"");
}

#[test]
fn an_archive_without_the_program_is_refused() {
    for name in ["sub/poolgate", "../poolgate", "/poolgate", "poolgate.exe", "Poolgate"] {
        let archive = tar_gz_of(&[(name, FAKE_PROGRAM), ("LICENSE-MIT", b"mit")]);
        assert_eq!(
            refused(archive::unpack("a.tar.gz", &archive, "poolgate")),
            "a.tar.gz does not contain poolgate at its root",
            "{name}"
        );
    }
    for name in ["sub/poolgate.exe", "sub\\poolgate.exe", "../poolgate.exe", "poolgate"] {
        let archive = zip_of(&[(name, FAKE_PROGRAM)], 8);
        assert_eq!(
            refused(archive::unpack("a.zip", &archive, "poolgate.exe")),
            "a.zip does not contain poolgate.exe at its root",
            "{name}"
        );
    }
}

#[test]
fn a_link_named_like_the_program_is_refused() {
    for (name, kind) in [
        ("poolgate", tar::EntryType::Symlink),
        ("poolgate", tar::EntryType::Link),
        ("poolgate/", tar::EntryType::Directory),
        ("LICENSE-MIT", tar::EntryType::Symlink),
    ] {
        let archive = tar_gz_with(&[(name, kind, &b""[..]), ("poolgate.real", tar::EntryType::Regular, FAKE_PROGRAM)]);
        let shown = name.trim_end_matches('/');
        assert_eq!(
            refused(archive::unpack("a.tar.gz", &archive, "poolgate")),
            format!("a.tar.gz holds {shown}, but not as a regular file"),
            "{name} as {kind:?}"
        );
    }
}

#[test]
fn a_name_held_twice_is_refused() {
    let twice = tar_gz_of(&[("poolgate", FAKE_PROGRAM), ("./poolgate", b"another")]);
    assert_eq!(refused(archive::unpack("a.tar.gz", &twice, "poolgate")), "a.tar.gz holds poolgate more than once");
    let twice = tar_gz_of(&[("poolgate", FAKE_PROGRAM), ("LICENSE-MIT", b"a"), ("LICENSE-MIT", b"b")]);
    assert_eq!(refused(archive::unpack("a.tar.gz", &twice, "poolgate")), "a.tar.gz holds LICENSE-MIT more than once");
    for method in [0, 8] {
        let twice = zip_of(&[("poolgate.exe", FAKE_PROGRAM), ("poolgate.exe", b"another")], method);
        assert_eq!(
            refused(archive::unpack("a.zip", &twice, "poolgate.exe")),
            "a.zip holds poolgate.exe more than once"
        );
    }
}

#[test]
fn a_notice_over_its_cap_is_refused() {
    let cap = usize::try_from(archive::MAX_NOTICE_BYTES).unwrap();
    let at_cap = vec![0u8; cap];
    let over = vec![0u8; cap + 1];
    let archive = tar_gz_of(&[("poolgate", FAKE_PROGRAM), ("LICENSE-APACHE", &at_cap)]);
    assert_eq!(archive::unpack("a.tar.gz", &archive, "poolgate").unwrap().notices[0].1.len(), cap);
    let archive = tar_gz_of(&[("poolgate", FAKE_PROGRAM), ("LICENSE-APACHE", &over)]);
    assert_eq!(
        refused(archive::unpack("a.tar.gz", &archive, "poolgate")),
        "LICENSE-APACHE in a.tar.gz is larger than 8 MiB"
    );
    let archive = zip_of(&[("poolgate.exe", FAKE_PROGRAM), ("LICENSE-APACHE", &over)], 8);
    assert_eq!(
        refused(archive::unpack("a.zip", &archive, "poolgate.exe")),
        "LICENSE-APACHE in a.zip is larger than 8 MiB"
    );
}

#[test]
fn a_damaged_zip_is_refused_without_a_panic() {
    let notices = notice_contents();
    let good = zip_of(&entries_with("poolgate.exe", FAKE_PROGRAM, &notices), 8);
    assert!(archive::unpack("a.zip", &good, "poolgate.exe").is_ok());
    for len in 0..good.len() {
        assert!(archive::unpack("a.zip", &good[..len], "poolgate.exe").is_err(), "cut at {len}");
    }

    let central = first_central_header(&good);
    let patched = |at: usize, bytes: &[u8]| {
        let mut zip = good.clone();
        zip[central + at..central + at + bytes.len()].copy_from_slice(bytes);
        refused(archive::unpack("a.zip", &zip, "poolgate.exe"))
    };
    assert_eq!(patched(16, &[0, 0, 0, 0]), "could not read a.zip: poolgate.exe is damaged", "a wrong CRC");
    assert_eq!(
        patched(8, &[1, 0]),
        "could not read a.zip: it is a kind of zip archive this program does not read",
        "an encrypted entry"
    );
    assert_eq!(
        patched(10, &[9, 0]),
        "could not read a.zip: poolgate.exe uses compression method 9, which this program does not read"
    );
    assert_eq!(
        patched(42, &[0xff, 0xff, 0xff, 0xfe]),
        "could not read a.zip: poolgate.exe is damaged",
        "no local header"
    );

    let mut flipped = good.clone();
    flipped[30 + "poolgate.exe".len()] ^= 0xff;
    let e = refused(archive::unpack("a.zip", &flipped, "poolgate.exe"));
    assert_eq!(e, "could not read a.zip: poolgate.exe is damaged", "damaged data");

    let gzip = tar_gz_of(&[("poolgate.exe", FAKE_PROGRAM)]);
    for not_zip in [&b""[..], &b"not a zip at all"[..], &[0u8; 64][..], &gzip[..]] {
        assert_eq!(
            refused(archive::unpack("a.zip", not_zip, "poolgate.exe")),
            "could not read a.zip: it is not a zip archive"
        );
    }
    let e = refused(archive::unpack("a.tar.gz", b"not a gzip stream", "poolgate"));
    assert!(e.starts_with("could not read a.tar.gz: "), "{e}");
}

// ---------------------------------------------------------------------------------------
// The release stub
// ---------------------------------------------------------------------------------------

/// What the stub serves, and what it was asked.
struct Served {
    /// The tag `releases/latest` names, without its `v`.
    tag: String,
    /// The files of `/cdn/<file>`; any other is a 404.
    files: HashMap<String, Vec<u8>>,
    /// A file whose `/cdn/` address redirects to itself, without end.
    endless: Option<String>,
    /// Requests for `releases/latest`.
    latest: AtomicUsize,
    /// Requests for a release file or a `/cdn/` file.
    downloads: AtomicUsize,
}

/// GitHub's release routes on 127.0.0.1, served on a thread and runtime of their own so that
/// `update::run`, which builds its own runtime, is called from a plain test:
/// `GET /o/releases/latest` redirects to `/o/releases/tag/v<tag>`,
/// `GET /o/releases/download/v<tag>/<file>` to `/cdn/<file>`, which answers the file's bytes.
struct ReleaseStub {
    /// The repository address handed to `run`.
    origin: String,
    /// What is served and counted.
    served: Arc<Served>,
    /// Stops the server when dropped or sent.
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    /// The server's thread.
    thread: Option<JoinHandle<()>>,
}

impl ReleaseStub {
    /// Starts the stub on a free port.
    fn start(tag: &str, files: HashMap<String, Vec<u8>>) -> ReleaseStub {
        ReleaseStub::start_with(tag, files, None)
    }

    /// `start`, where the `/cdn/` address of the file `endless` redirects to itself.
    fn start_with(tag: &str, files: HashMap<String, Vec<u8>>, endless: Option<String>) -> ReleaseStub {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let served = Arc::new(Served {
            tag: tag.to_owned(),
            files,
            endless,
            latest: AtomicUsize::new(0),
            downloads: AtomicUsize::new(0),
        });
        let app = axum::Router::new().fallback(answer).with_state(Arc::clone(&served));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                tokio::select! {
                    served = axum::serve(listener, app).into_future() => served.unwrap(),
                    _ = stopped => {}
                }
            });
        });
        ReleaseStub { origin: format!("http://{addr}/o"), served, stop: Some(stop), thread: Some(thread) }
    }

    /// Requests for `releases/latest` so far.
    fn latest_asks(&self) -> usize {
        self.served.latest.load(Ordering::SeqCst)
    }

    /// Requests for a release file so far, redirects and `/cdn/` files both counted.
    fn downloads(&self) -> usize {
        self.served.downloads.load(Ordering::SeqCst)
    }
}

impl Drop for ReleaseStub {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The stub's every route.
async fn answer(State(served): State<Arc<Served>>, uri: Uri) -> Response {
    let path = uri.path();
    let found = |to: String| (StatusCode::FOUND, [(LOCATION, to)]).into_response();
    if path == "/o/releases/latest" {
        served.latest.fetch_add(1, Ordering::SeqCst);
        return found(format!("/o/releases/tag/v{}", served.tag));
    }
    if let Some(file) = path.strip_prefix(&format!("/o/releases/download/v{}/", served.tag)) {
        served.downloads.fetch_add(1, Ordering::SeqCst);
        return found(format!("/cdn/{file}"));
    }
    if let Some(file) = path.strip_prefix("/cdn/") {
        served.downloads.fetch_add(1, Ordering::SeqCst);
        if served.endless.as_deref() == Some(file) {
            return found(format!("/cdn/{file}"));
        }
        return match served.files.get(file) {
            Some(bytes) => (StatusCode::OK, bytes.clone()).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }
    StatusCode::NOT_FOUND.into_response()
}

// ---------------------------------------------------------------------------------------
// The whole flow
// ---------------------------------------------------------------------------------------

/// The release target the flow tests pass: Windows's, whose archive is a zip, on Windows; a
/// tar.gz target elsewhere.
fn target() -> &'static str {
    if cfg!(windows) { "x86_64-pc-windows-msvc" } else { "x86_64-unknown-linux-musl" }
}

/// The archive name of `target()`.
fn asset() -> String {
    if cfg!(windows) { format!("poolgate-{}.zip", target()) } else { format!("poolgate-{}.tar.gz", target()) }
}

/// The program's name in that archive, and of the file replaced.
fn program_name() -> &'static str {
    if cfg!(windows) { "poolgate.exe" } else { "poolgate" }
}

/// An archive of `asset()`'s kind holding `entries`.
fn archive_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    if cfg!(windows) { zip_of(entries, 0) } else { tar_gz_of(entries) }
}

/// The release archive: a copy of the binary these tests are built with, which reports
/// `poolgate <CARGO_PKG_VERSION>`, and the notices. Built once per test binary.
fn release_archive() -> &'static [u8] {
    static ARCHIVE: OnceLock<Vec<u8>> = OnceLock::new();
    ARCHIVE.get_or_init(|| {
        let program = std::fs::read(EXE).unwrap();
        let notices = notice_contents();
        archive_of(&entries_with(program_name(), &program, &notices))
    })
}

/// A small archive holding a program that is not run.
fn small_archive() -> Vec<u8> {
    let notices = notice_contents();
    archive_of(&entries_with(program_name(), FAKE_PROGRAM, &notices))
}

/// The `.sha256` file of `archive`, as release.yml writes it.
fn sum_of(archive: &[u8]) -> Vec<u8> {
    format!("{}  {}\n", hex::encode(Sha256::digest(archive)), asset()).into_bytes()
}

/// The files of a release: `archive` and its checksum file.
fn release_files(archive: &[u8]) -> HashMap<String, Vec<u8>> {
    HashMap::from([(asset(), archive.to_vec()), (format!("{}.sha256", asset()), sum_of(archive))])
}

/// The version one major above this one's.
fn next_major() -> String {
    let Version(major, _, _) = Version::parse(VERSION).unwrap();
    format!("{}.0.0", major + 1)
}

/// An installed program: a file holding `old` in a folder of its own, executable as an
/// installed program is (the new one gets its mode), and a notice folder holding an old
/// LICENSE-MIT only.
struct Installed {
    /// Removed with everything in it when dropped.
    dir: TestDir,
    /// The program file replaced.
    program: PathBuf,
    /// The notice folder.
    notices: PathBuf,
}

impl Installed {
    /// Creates the program and its notice folder.
    fn new(tag: &str) -> Installed {
        let dir = TestDir::new(&format!("update-{tag}"));
        let program = dir.path().join(program_name());
        std::fs::write(&program, b"old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let notices = dir.path().join("doc");
        std::fs::create_dir(&notices).unwrap();
        std::fs::write(notices.join("LICENSE-MIT"), b"old notice").unwrap();
        Installed { dir, program, notices }
    }

    /// Runs `update` on the program, as version `current`, against `stub`.
    fn run(&self, stub: &ReleaseStub, current: &str, check: bool) -> Result<Outcome, String> {
        poolgate::update::run(&Request {
            origin: &stub.origin,
            target: target(),
            current,
            program: &self.program,
            notices: Some(&self.notices),
            check,
        })
    }

    /// Every name in the folder and in the notice folder, sorted.
    fn listing(&self) -> Vec<String> {
        let mut names = names_in(self.dir.path(), "");
        names.extend(names_in(&self.notices, "doc/"));
        names.sort();
        names
    }

    /// Asserts that the program still holds `old` and that the folders hold what they held.
    fn assert_unchanged(&self, before: &[String]) {
        assert_eq!(std::fs::read(&self.program).unwrap(), b"old");
        assert_eq!(std::fs::read(self.notices.join("LICENSE-MIT")).unwrap(), b"old notice");
        assert_eq!(self.listing(), before);
    }
}

/// The names in `dir`, each after `prefix`.
fn names_in(dir: &Path, prefix: &str) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| format!("{prefix}{}", entry.unwrap().file_name().to_string_lossy()))
        .collect()
}

#[test]
fn an_older_program_is_replaced_by_the_latest_release() {
    let installed = Installed::new("upgrade");
    let stub = ReleaseStub::start(VERSION, release_files(release_archive()));

    let outcome = installed.run(&stub, "0.0.1", false).unwrap();
    assert_eq!(outcome, Outcome::Upgraded { from: Version(0, 0, 1), to: Version::parse(VERSION).unwrap() });
    assert!(std::fs::read(&installed.program).unwrap() == std::fs::read(EXE).unwrap(), "the program is the release's");
    assert_eq!(std::fs::read(installed.notices.join("LICENSE-MIT")).unwrap(), b"LICENSE-MIT of the release");
    assert!(!installed.notices.join("LICENSE-APACHE").exists(), "a missing notice is not created");
    let mut expected = vec![program_name().to_owned(), "doc".to_owned(), "doc/LICENSE-MIT".to_owned()];
    expected.sort();
    assert_eq!(installed.listing(), expected, "no staged or .old file remains");
    assert_eq!((stub.latest_asks(), stub.downloads()), (1, 4), "the checksum and the archive, each redirected once");
}

#[test]
fn the_latest_release_is_not_downloaded_again() {
    let installed = Installed::new("latest");
    let before = installed.listing();
    let stub = ReleaseStub::start(VERSION, release_files(&small_archive()));
    assert_eq!(installed.run(&stub, VERSION, false).unwrap(), Outcome::Latest(Version::parse(VERSION).unwrap()));
    assert_eq!((stub.latest_asks(), stub.downloads()), (1, 0));
    installed.assert_unchanged(&before);
}

#[test]
fn a_program_newer_than_the_latest_release_is_kept() {
    let installed = Installed::new("newer");
    let before = installed.listing();
    let stub = ReleaseStub::start(VERSION, release_files(&small_archive()));
    assert_eq!(
        installed.run(&stub, "999.0.0", false).unwrap(),
        Outcome::Newer { this: Version(999, 0, 0), latest: Version::parse(VERSION).unwrap() }
    );
    assert_eq!(stub.downloads(), 0);
    installed.assert_unchanged(&before);
}

#[test]
fn check_reports_and_writes_nothing() {
    let installed = Installed::new("check");
    let before = installed.listing();
    let stub = ReleaseStub::start(VERSION, release_files(&small_archive()));
    assert_eq!(installed.run(&stub, "0.0.1", true).unwrap(), Outcome::Available(Version::parse(VERSION).unwrap()));
    assert_eq!((stub.latest_asks(), stub.downloads()), (1, 0));
    installed.assert_unchanged(&before);
}

#[test]
fn a_checksum_mismatch_changes_nothing() {
    let installed = Installed::new("mismatch");
    let before = installed.listing();
    let archive = small_archive();
    let mut files = release_files(&archive);
    files.insert(format!("{}.sha256", asset()), format!("{}  {}\n", "0".repeat(64), asset()).into_bytes());
    let stub = ReleaseStub::start(VERSION, files);
    let e = installed.run(&stub, "0.0.1", false).unwrap_err();
    let actual = hex::encode(Sha256::digest(&archive));
    assert!(
        e.starts_with(&format!(
            "{} does not match its published SHA-256 (expected {}, got {actual}).",
            asset(),
            "0".repeat(64)
        )),
        "{e}"
    );
    assert!(e.ends_with("(see SECURITY.md). Nothing was changed."), "{e}");
    installed.assert_unchanged(&before);
}

#[test]
fn an_archive_without_the_program_changes_nothing() {
    let installed = Installed::new("no-program");
    let before = installed.listing();
    let notices = notice_contents();
    let entries: Vec<(&str, &[u8])> = notices.iter().map(|(name, data)| (*name, data.as_slice())).collect();
    let stub = ReleaseStub::start(VERSION, release_files(&archive_of(&entries)));
    let e = installed.run(&stub, "0.0.1", false).unwrap_err();
    assert_eq!(e, format!("{} does not contain {} at its root. Nothing was changed.", asset(), program_name()));
    installed.assert_unchanged(&before);
}

#[test]
fn a_missing_file_is_named_and_changes_nothing() {
    let installed = Installed::new("missing");
    let before = installed.listing();
    let mut files = release_files(&small_archive());
    files.remove(&asset());
    let stub = ReleaseStub::start(VERSION, files);
    let e = installed.run(&stub, "0.0.1", false).unwrap_err();
    assert_eq!(
        e,
        format!(
            "{}/releases/download/v{VERSION}/{} answered 404 Not Found. Nothing was changed.",
            stub.origin,
            asset()
        )
    );
    assert!(!e.contains("/cdn/"), "a redirect target is never named");
    installed.assert_unchanged(&before);
}

#[test]
fn a_checksum_file_over_its_size_limit_changes_nothing() {
    let installed = Installed::new("large-sum");
    let before = installed.listing();
    let sum = format!("{}.sha256", asset());
    let mut files = release_files(&small_archive());
    files.insert(sum.clone(), vec![b'0'; 2048]);
    let stub = ReleaseStub::start(VERSION, files);
    let e = installed.run(&stub, "0.0.1", false).unwrap_err();
    assert_eq!(
        e,
        format!(
            "{}/releases/download/v{VERSION}/{sum} sent more data than a release file holds. Nothing was changed.",
            stub.origin
        )
    );
    installed.assert_unchanged(&before);
}

#[test]
fn a_file_redirected_without_end_changes_nothing() {
    let installed = Installed::new("endless");
    let before = installed.listing();
    let sum = format!("{}.sha256", asset());
    let stub = ReleaseStub::start_with(VERSION, release_files(&small_archive()), Some(sum.clone()));
    let e = installed.run(&stub, "0.0.1", false).unwrap_err();
    assert_eq!(
        e,
        format!(
            "{}/releases/download/v{VERSION}/{sum} was redirected more than 5 times. Nothing was changed.",
            stub.origin
        )
    );
    assert_eq!(stub.downloads(), 6, "the first request, then five redirects followed");
    installed.assert_unchanged(&before);
}

#[test]
fn a_program_reporting_another_version_is_not_installed() {
    let installed = Installed::new("other-version");
    let before = installed.listing();
    let tag = next_major();
    let stub = ReleaseStub::start(&tag, release_files(release_archive()));
    let e = installed.run(&stub, "0.0.1", false).unwrap_err();
    assert_eq!(
        e,
        format!("the downloaded program reports \"poolgate {VERSION}\", not \"poolgate {tag}\". Nothing was changed.")
    );
    installed.assert_unchanged(&before);
}

#[cfg(unix)]
#[test]
fn an_unwritable_folder_is_refused_before_the_download() {
    use std::os::unix::fs::PermissionsExt as _;
    let installed = Installed::new("unwritable");
    let stub = ReleaseStub::start(VERSION, release_files(&small_archive()));
    let set_mode =
        |mode: u32| std::fs::set_permissions(installed.dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o555);
    let probe = installed.dir.path().join("probe");
    if std::fs::write(&probe, b"").is_ok() {
        // Root writes anywhere: there is nothing to test.
        let _ = std::fs::remove_file(&probe);
        set_mode(0o755);
        return;
    }
    let before = installed.listing();
    let result = installed.run(&stub, "0.0.1", false);
    set_mode(0o755);
    let e = result.unwrap_err();
    assert!(e.starts_with(&format!("cannot write to {} (", installed.dir.path().display())), "{e}");
    assert!(e.ends_with(&format!("`sudo {} update`. Nothing was changed.", installed.program.display())), "{e}");
    assert_eq!(stub.downloads(), 0, "refused before the download");
    installed.assert_unchanged(&before);
}

// ---------------------------------------------------------------------------------------
// The built binary
// ---------------------------------------------------------------------------------------

/// The binary with a cleared environment: only what Windows needs to start a process.
fn binary(args: &[&str]) -> Command {
    let mut cmd = Command::new(EXE);
    cmd.args(args).env_clear().stdin(Stdio::null());
    for keep in ["SystemRoot", "windir", "ComSpec", "PATHEXT", "TEMP", "TMP", "SystemDrive"] {
        if let Some(value) = std::env::var_os(keep) {
            cmd.env(keep, value);
        }
    }
    cmd
}

/// Standard error of `output`, as text.
fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn update_refuses_inside_a_container() {
    for args in [&["update"][..], &["update", "--check"]] {
        let output = binary(args).env(poolgate::update::CONTAINER_VARIABLE, "1").output().unwrap();
        let stderr = stderr_of(&output);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.starts_with("poolgate update: this poolgate runs inside a container"), "{stderr}");
        assert!(stderr.contains("docker compose pull"), "{stderr}");
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn update_refuses_a_build_from_source() {
    if option_env!("POOLGATE_RELEASE_TARGET").is_some() {
        return;
    }
    let output = binary(&["update"]).output().unwrap();
    let stderr = stderr_of(&output);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("built from source") || stderr.contains("inside a container"), "{stderr}");
    assert!(stderr.starts_with("poolgate update: "), "{stderr}");
    assert!(output.stdout.is_empty());
}

#[test]
fn the_help_lists_update() {
    let output = binary(&["--help"]).output().unwrap();
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(
        help.lines().any(|line| line.trim_start().starts_with("update") && line.contains("Upgrades this program")),
        "{help}"
    );
    let output = binary(&["update", "--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("--check"), "{help}");
}
