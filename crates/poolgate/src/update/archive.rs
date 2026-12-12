//! Takes the program and the licence notices out of a release archive, in memory.
//!
//! A release archive is a tar.gz, or a zip for Windows, holding the program and the notices
//! at its root. Only those names are read; nothing is written to disk and no name in the
//! archive is ever used as a path. Every read is bounded, so a damaged or hostile archive
//! ends in an error, never a panic or an unbounded allocation.

use std::io::Read;
use std::path::{Component, Path};

use flate2::read::{DeflateDecoder, GzDecoder};

/// The licence notices a release archive holds next to the program.
pub const NOTICES: [&str; 3] = ["LICENSE-MIT", "LICENSE-APACHE", "THIRD-PARTY-LICENSES.html"];
/// Largest program read out of an archive.
pub const MAX_PROGRAM_BYTES: u64 = 128 << 20;
/// Largest notice read out of an archive.
pub const MAX_NOTICE_BYTES: u64 = 8 << 20;
/// Most bytes a tar.gz is inflated to, every entry counted.
const MAX_UNPACKED_BYTES: u64 = 256 << 20;
/// Most entries in a zip's central directory.
const MAX_ZIP_ENTRIES: usize = 64;

/// What a release archive holds that `update` uses.
pub struct Unpacked {
    /// The program's bytes.
    pub program: Vec<u8>,
    /// Each notice found, by name; a notice the archive lacks is not here.
    pub notices: Vec<(&'static str, Vec<u8>)>,
}

/// Reads `program` and the notices out of `bytes`, the archive named `archive`: a zip when the
/// name ends in `.zip`, else a tar.gz. `Err` holds the sentence of the failure.
pub fn unpack(archive: &str, bytes: &[u8], program: &str) -> Result<Unpacked, String> {
    let found = if archive.ends_with(".zip") {
        from_zip(archive, bytes, program)?
    } else {
        from_tar_gz(archive, bytes, program)?
    };
    found.finish(archive, program)
}

/// An entry name `unpack` reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wanted {
    /// The program.
    Program,
    /// One of `NOTICES`.
    Notice(&'static str),
}

impl Wanted {
    /// What `name` is, when it is exactly the program's name or a notice's.
    fn of(name: &[u8], program: &str) -> Option<Wanted> {
        if name == program.as_bytes() {
            return Some(Wanted::Program);
        }
        NOTICES.iter().copied().find(|notice| name == notice.as_bytes()).map(Wanted::Notice)
    }

    /// The entry's name.
    fn name<'a>(&self, program: &'a str) -> &'a str {
        match self {
            Wanted::Program => program,
            Wanted::Notice(name) => name,
        }
    }

    /// The largest size read for this entry.
    fn cap(&self) -> u64 {
        match self {
            Wanted::Program => MAX_PROGRAM_BYTES,
            Wanted::Notice(_) => MAX_NOTICE_BYTES,
        }
    }
}

/// The wanted entries found so far.
#[derive(Default)]
struct Found {
    /// The program, once found.
    program: Option<Vec<u8>>,
    /// The notices found.
    notices: Vec<(&'static str, Vec<u8>)>,
}

impl Found {
    /// True when `wanted` was already found.
    fn has(&self, wanted: Wanted) -> bool {
        match wanted {
            Wanted::Program => self.program.is_some(),
            Wanted::Notice(name) => self.notices.iter().any(|(n, _)| *n == name),
        }
    }

    /// Keeps the content of `wanted`.
    fn keep(&mut self, wanted: Wanted, content: Vec<u8>) {
        match wanted {
            Wanted::Program => self.program = Some(content),
            Wanted::Notice(name) => self.notices.push((name, content)),
        }
    }

    /// The archive's content, once every entry is read; the program must be there.
    fn finish(self, archive: &str, program: &str) -> Result<Unpacked, String> {
        let bytes = self.program.ok_or_else(|| format!("{archive} does not contain {program} at its root"))?;
        Ok(Unpacked { program: bytes, notices: self.notices })
    }
}

/// The sentence for an entry over its size cap.
fn too_large(wanted: Wanted, archive: &str, program: &str) -> String {
    format!("{} in {archive} is larger than {} MiB", wanted.name(program), wanted.cap() >> 20)
}

/// The sentence for a name found twice.
fn twice(wanted: Wanted, archive: &str, program: &str) -> String {
    format!("{archive} holds {} more than once", wanted.name(program))
}

/// What a tar entry's path names, when it is one wanted name at the root, `./` allowed.
fn wanted_path(path: &Path, program: &str) -> Option<Wanted> {
    let mut parts = path.components().filter(|c| *c != Component::CurDir);
    let (Some(Component::Normal(name)), None) = (parts.next(), parts.next()) else {
        return None;
    };
    Wanted::of(name.to_str()?.as_bytes(), program)
}

/// The wanted entries of a gzip-compressed tar archive.
fn from_tar_gz(archive: &str, bytes: &[u8], program: &str) -> Result<Found, String> {
    let unreadable = |e: std::io::Error| format!("could not read {archive}: {e}");
    let mut tar = tar::Archive::new(GzDecoder::new(bytes).take(MAX_UNPACKED_BYTES));
    let mut found = Found::default();
    for entry in tar.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        let Some(wanted) = wanted_path(&entry.path().map_err(unreadable)?, program) else {
            continue;
        };
        if found.has(wanted) {
            return Err(twice(wanted, archive, program));
        }
        if !entry.header().entry_type().is_file() {
            return Err(format!("{archive} holds {}, but not as a regular file", wanted.name(program)));
        }
        let mut content = Vec::new();
        (&mut entry).take(wanted.cap() + 1).read_to_end(&mut content).map_err(unreadable)?;
        if content.len() as u64 > wanted.cap() {
            return Err(too_large(wanted, archive, program));
        }
        found.keep(wanted, content);
    }
    Ok(found)
}

/// Signature of a zip's end of central directory record.
const END_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
/// Signature of a central directory header.
const CENTRAL_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
/// Signature of a local file header.
const LOCAL_SIGNATURE: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];
/// Length of the end record without its comment.
const END_LEN: usize = 22;
/// Length of a central directory header before its name.
const CENTRAL_LEN: usize = 46;
/// Length of a local file header before its name.
const LOCAL_LEN: usize = 30;
/// A zip field holding this value is in a zip64 record, which this reader does not read.
const ZIP64: u32 = u32::MAX;

/// `len` bytes of `bytes` from `at`, when they are all there.
fn slice(bytes: &[u8], at: usize, len: usize) -> Option<&[u8]> {
    bytes.get(at..at.checked_add(len)?)
}

/// The little-endian `u16` at `at`.
fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(slice(bytes, at, 2)?.try_into().ok()?))
}

/// The little-endian `u32` at `at`.
fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(slice(bytes, at, 4)?.try_into().ok()?))
}

/// The little-endian `u16` at `at`, as a length.
fn len16_at(bytes: &[u8], at: usize) -> Option<usize> {
    u16_at(bytes, at).map(usize::from)
}

/// Why a zip cannot be read, before the archive's name is put in front.
enum ZipError {
    /// No zip structure was found where one must be.
    NotZip,
    /// A zip feature this reader leaves out: several disks, zip64, encryption.
    Unsupported,
    /// A wanted entry compressed by a method other than stored or deflated.
    Method(String, u16),
    /// A wanted entry whose data does not match its header.
    Damaged(String),
    /// A sentence of its own, without the "could not read" lead.
    Other(String),
}

/// The wanted entries of a zip archive, read through its central directory.
fn from_zip(archive: &str, bytes: &[u8], program: &str) -> Result<Found, String> {
    read_zip(bytes, archive, program).map_err(|e| match e {
        ZipError::NotZip => format!("could not read {archive}: it is not a zip archive"),
        ZipError::Unsupported => {
            format!("could not read {archive}: it is a kind of zip archive this program does not read")
        }
        ZipError::Method(name, method) => {
            format!(
                "could not read {archive}: {name} uses compression method {method}, which this program does not read"
            )
        }
        ZipError::Damaged(name) => format!("could not read {archive}: {name} is damaged"),
        ZipError::Other(sentence) => sentence,
    })
}

/// The offset of the end of central directory record: the last signature whose comment
/// length matches the bytes after it.
fn end_record(bytes: &[u8]) -> Option<usize> {
    let last = bytes.len().checked_sub(END_LEN)?;
    let first = last.saturating_sub(usize::from(u16::MAX));
    (first..=last).rev().find(|&at| {
        slice(bytes, at, 4) == Some(&END_SIGNATURE[..]) && len16_at(bytes, at + 20) == Some(bytes.len() - at - END_LEN)
    })
}

/// `from_zip` with its failures still apart.
fn read_zip(bytes: &[u8], archive: &str, program: &str) -> Result<Found, ZipError> {
    let end = end_record(bytes).ok_or(ZipError::NotZip)?;
    let field16 = |at: usize| u16_at(bytes, end + at).ok_or(ZipError::NotZip);
    let field32 = |at: usize| u32_at(bytes, end + at).ok_or(ZipError::NotZip);
    if field16(4)? != 0 || field16(6)? != 0 {
        return Err(ZipError::Unsupported);
    }
    let entries = usize::from(field16(10)?);
    if usize::from(field16(8)?) != entries || entries > MAX_ZIP_ENTRIES {
        return Err(ZipError::Unsupported);
    }
    let (size, offset) = (field32(12)?, field32(16)?);
    if size == ZIP64 || offset == ZIP64 {
        return Err(ZipError::Unsupported);
    }
    let size = usize::try_from(size).map_err(|_| ZipError::NotZip)?;
    let offset = usize::try_from(offset).map_err(|_| ZipError::NotZip)?;
    if offset.checked_add(size).is_none_or(|directory_end| directory_end > end) {
        return Err(ZipError::NotZip);
    }

    let mut found = Found::default();
    let mut at = offset;
    for _ in 0..entries {
        if slice(bytes, at, 4) != Some(&CENTRAL_SIGNATURE[..]) {
            return Err(ZipError::NotZip);
        }
        let header = |field: usize| at.checked_add(field).ok_or(ZipError::NotZip);
        let name_len = len16_at(bytes, header(28)?).ok_or(ZipError::NotZip)?;
        let extra_len = len16_at(bytes, header(30)?).ok_or(ZipError::NotZip)?;
        let comment_len = len16_at(bytes, header(32)?).ok_or(ZipError::NotZip)?;
        let name = slice(bytes, header(CENTRAL_LEN)?, name_len).ok_or(ZipError::NotZip)?;
        let next = CENTRAL_LEN
            .checked_add(name_len + extra_len + comment_len)
            .and_then(|len| at.checked_add(len))
            .ok_or(ZipError::NotZip)?;
        if let Some(wanted) = Wanted::of(name, program) {
            if found.has(wanted) {
                return Err(ZipError::Other(twice(wanted, archive, program)));
            }
            let content = zip_entry(bytes, at, wanted, archive, program)?;
            found.keep(wanted, content);
        }
        at = next;
    }
    Ok(found)
}

/// The content of the wanted entry whose central directory header starts at `at`, checked
/// against the header's size and CRC-32.
fn zip_entry(bytes: &[u8], at: usize, wanted: Wanted, archive: &str, program: &str) -> Result<Vec<u8>, ZipError> {
    let name = wanted.name(program);
    let damaged = || ZipError::Damaged(name.to_owned());
    let header = |field: usize| at.checked_add(field).ok_or(ZipError::NotZip);
    let flags = u16_at(bytes, header(8)?).ok_or(ZipError::NotZip)?;
    let method = u16_at(bytes, header(10)?).ok_or(ZipError::NotZip)?;
    let crc = u32_at(bytes, header(16)?).ok_or(ZipError::NotZip)?;
    let compressed = u32_at(bytes, header(20)?).ok_or(ZipError::NotZip)?;
    let size = u32_at(bytes, header(24)?).ok_or(ZipError::NotZip)?;
    let local = u32_at(bytes, header(42)?).ok_or(ZipError::NotZip)?;
    if flags & 1 != 0 {
        return Err(ZipError::Unsupported);
    }
    if method != 0 && method != 8 {
        return Err(ZipError::Method(name.to_owned(), method));
    }
    if compressed == ZIP64 || size == ZIP64 || local == ZIP64 {
        return Err(ZipError::Unsupported);
    }
    if u64::from(size) > wanted.cap() {
        return Err(ZipError::Other(too_large(wanted, archive, program)));
    }
    let local = usize::try_from(local).map_err(|_| damaged())?;
    let compressed = usize::try_from(compressed).map_err(|_| damaged())?;
    let size_len = usize::try_from(size).map_err(|_| damaged())?;

    if slice(bytes, local, 4) != Some(&LOCAL_SIGNATURE[..]) {
        return Err(damaged());
    }
    let local_name = len16_at(bytes, local.checked_add(26).ok_or_else(damaged)?).ok_or_else(damaged)?;
    let local_extra = len16_at(bytes, local.checked_add(28).ok_or_else(damaged)?).ok_or_else(damaged)?;
    let start = local.checked_add(LOCAL_LEN + local_name + local_extra).ok_or_else(damaged)?;
    let data = slice(bytes, start, compressed).ok_or_else(damaged)?;

    let content = if method == 0 {
        if compressed != size_len {
            return Err(damaged());
        }
        data.to_vec()
    } else {
        let mut content = Vec::new();
        DeflateDecoder::new(data).take(u64::from(size) + 1).read_to_end(&mut content).map_err(|_| damaged())?;
        if content.len() != size_len {
            return Err(damaged());
        }
        content
    };
    let mut sum = flate2::Crc::new();
    sum.update(&content);
    if sum.sum() != crc {
        return Err(damaged());
    }
    Ok(content)
}
