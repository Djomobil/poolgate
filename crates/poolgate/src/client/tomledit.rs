//! Text edits of the Codex CLI's `config.toml`. A scanner reads the file line by line
//! with enough of TOML (strings of the four kinds, arrays and inline tables over several
//! lines, comments, dotted and quoted keys) to know which table every key belongs to.
//! Edits splice the text; every other byte, line endings and a byte-order mark included,
//! stays as it was. A file the scanner does not fully understand is refused.

use serde::{Deserialize, Serialize};

/// First line of the managed block.
pub const BEGIN: &str = "# >>> poolgate >>>";
/// Last line of the managed block.
pub const END: &str = "# <<< poolgate <<<";
/// The top-level line that selects the poolgate provider.
pub const PROVIDER_LINE: &str = "model_provider = \"poolgate\"";

const BOM: &[u8] = b"\xEF\xBB\xBF";
const MAX_DEPTH: usize = 64;

/// The provider block, between the markers, with `nl` line endings. It names no `env_key`:
/// the Codex CLI sends its requests to a custom provider that has none.
pub fn block(nl: &str, base_url: &str) -> String {
    [
        BEGIN,
        "[model_providers.poolgate]",
        "name = \"poolgate\"",
        &format!("base_url = {}", basic_string(base_url)),
        "wire_api = \"responses\"",
        "supports_websockets = false",
        END,
    ]
    .iter()
    .map(|l| format!("{l}{nl}"))
    .collect()
}

/// The `-c key=value` overrides that select the same provider without a file change.
pub fn overrides(base_url: &str) -> Vec<String> {
    vec![
        "model_provider=\"poolgate\"".to_owned(),
        "model_providers.poolgate.name=\"poolgate\"".to_owned(),
        format!("model_providers.poolgate.base_url={}", basic_string(base_url)),
        "model_providers.poolgate.wire_api=\"responses\"".to_owned(),
        "model_providers.poolgate.supports_websockets=false".to_owned(),
    ]
}

/// What undoing the top-level line needs: the line before (`None` when setup added it), the
/// line written, and the text setup put before and after an added line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineUndo {
    pub previous: Option<String>,
    pub written: String,
    pub lead: String,
    pub trail: String,
}

/// The Codex CLI's own provider, which it uses when no `model_provider` is set.
pub const BUILT_IN_PROVIDER: &str = "openai";
/// Top-level keys that belong to the provider they were set for: another provider's model
/// names, model catalog and reasoning settings, which the ChatGPT account behind poolgate
/// refuses.
pub const PROVIDER_KEYS: [&str; 3] = ["model", "model_catalog_json", "model_reasoning_effort"];
/// What setup puts in front of each line of a top-level key it comments out.
pub const SET_ASIDE: &str = "# set aside by poolgate setup: ";

/// One top-level pair setup commented out: its text before, and the comment it wrote, both
/// without the final line ending (a value over several lines keeps its inner ones).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetAside {
    pub key: String,
    pub original: String,
    pub written: String,
}

/// What undoing a config.toml edit needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TomlUndo {
    /// Set when setup wrote the top-level line.
    pub provider: Option<LineUndo>,
    /// Set when setup appended the block: the text it put before the first marker.
    pub block_prefix: Option<String>,
    /// The top-level keys of the replaced provider that setup commented out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub set_aside: Vec<SetAside>,
    /// Set by every setup that looks for the keys of a replaced provider when it replaces
    /// it. A record without it comes from a setup that did not: the next setup looks once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keys_checked: bool,
}

impl TomlUndo {
    /// The record of two successive edits. A top-level line the newer edit found as the
    /// older one wrote it keeps the older record; a line someone changed in between keeps
    /// the text it had just before the newer edit. The keys either commented out are all
    /// kept.
    pub fn merge(older: &TomlUndo, newer: &TomlUndo) -> TomlUndo {
        let provider = match (&older.provider, &newer.provider) {
            (Some(o), Some(n)) if n.previous.as_deref() == Some(o.written.as_str()) => {
                Some(LineUndo { written: n.written.clone(), ..o.clone() })
            }
            (_, Some(n)) => Some(n.clone()),
            (o, None) => o.clone(),
        };
        let mut set_aside = older.set_aside.clone();
        set_aside.extend(newer.set_aside.iter().filter(|s| !older.set_aside.contains(s)).cloned());
        TomlUndo {
            provider,
            block_prefix: older.block_prefix.clone().or_else(|| newer.block_prefix.clone()),
            set_aside,
            keys_checked: older.keys_checked || newer.keys_checked,
        }
    }

    /// The provider setup replaced, when it was neither the built-in one nor poolgate.
    pub fn replaced_provider(&self) -> Option<String> {
        self.provider.as_ref()?.previous.as_deref().and_then(provider_named).filter(|p| is_foreign(p))
    }

    /// The provider an earlier setup replaced without looking for its keys: the keys of it
    /// still set are looked for once. A key set after a setup that looked is the user's own.
    pub fn unchecked_provider(&self) -> Option<String> {
        if self.keys_checked { None } else { self.replaced_provider() }
    }
}

/// True for a provider that is neither the Codex CLI's built-in one nor poolgate.
fn is_foreign(provider: &str) -> bool {
    provider != BUILT_IN_PROVIDER && provider != "poolgate"
}

/// The provider a `model_provider = ...` line names.
pub fn provider_named(line: &str) -> Option<String> {
    let a = analyze(line.as_bytes()).ok()?;
    let Kind::Pair { value, .. } = &a.lines[a.root_provider?].kind else { return None };
    simple_string(&line.as_bytes()[value.0..value.1])
}

/// How the block changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockChange {
    Added,
    Updated,
    Unchanged,
}

/// The outcome of `apply`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TomlPlan {
    pub bytes: Vec<u8>,
    pub undo: TomlUndo,
    /// The top-level `model_provider` line that is replaced.
    pub previous_provider: Option<String>,
    pub sets_provider: bool,
    pub block: BlockChange,
    /// The provider the top-level keys set aside belonged to.
    pub foreign_provider: Option<String>,
    /// The top-level keys of that provider commented out: the key and its line before.
    pub set_aside: Vec<(String, String)>,
}

impl TomlPlan {
    pub fn changed(&self) -> bool {
        self.sets_provider || self.block != BlockChange::Unchanged || !self.set_aside.is_empty()
    }
}

/// What `doctor` and `poolgate codex` read from config.toml.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexView {
    /// The top-level line selects the poolgate provider.
    pub provider_selected: bool,
    /// The base URL of the managed block, when the block is there.
    pub block_base_url: Option<String>,
    /// The profile the top-level `profile` key selects and the other provider its table
    /// names: Codex takes a profile's `model_provider` over the top-level one.
    pub profile_override: Option<(String, String)>,
    /// The keys of `PROVIDER_KEYS` set at the top level, in that order.
    pub provider_keys: Vec<&'static str>,
}

impl CodexView {
    /// The file alone points the CLI at `base_url`.
    pub fn in_place(&self, base_url: &str) -> bool {
        self.provider_selected && self.block_base_url.as_deref() == Some(base_url) && self.profile_override.is_none()
    }
}

/// The new content of config.toml with the block (for `base_url`) and the top-level line in
/// place. `current` is `None` when the file does not exist.
///
/// When the top-level line replaces a provider that is neither the built-in one nor
/// poolgate, or `earlier` names such a provider an earlier setup replaced without looking for
/// its keys (`TomlUndo::unchecked_provider`), the top-level keys of `PROVIDER_KEYS` still set
/// are that provider's: they are commented out.
pub fn apply(current: Option<&[u8]>, base_url: &str, earlier: Option<&str>) -> Result<TomlPlan, String> {
    let mut bytes = current.unwrap_or_default().to_vec();
    let nl = newline(&bytes);
    let mut undo = TomlUndo { keys_checked: true, ..TomlUndo::default() };
    let mut previous_provider = None;
    let mut sets_provider = false;

    let a = analyze(&bytes)?;
    match a.root_provider.map(|i| &a.lines[i]) {
        Some(line) => {
            let text = String::from_utf8_lossy(&bytes[line.start..line.end]).into_owned();
            if text != PROVIDER_LINE {
                previous_provider = Some(text.clone());
                undo.provider = Some(LineUndo {
                    previous: Some(text),
                    written: PROVIDER_LINE.into(),
                    lead: String::new(),
                    trail: String::new(),
                });
                bytes.splice(line.start..line.end, PROVIDER_LINE.bytes());
                sets_provider = true;
            }
        }
        None => {
            let pos = a.last_root_pair.map_or(a.body, |i| a.lines[i].next);
            let lead = if pos > a.body && bytes[pos - 1] != b'\n' { nl.to_owned() } else { String::new() };
            let trail = if lead.is_empty() { nl.to_owned() } else { String::new() };
            bytes.splice(pos..pos, format!("{lead}{PROVIDER_LINE}{trail}").into_bytes());
            undo.provider = Some(LineUndo { previous: None, written: PROVIDER_LINE.into(), lead, trail });
            sets_provider = true;
        }
    }

    let foreign_provider = previous_provider
        .as_deref()
        .and_then(provider_named)
        .or_else(|| earlier.map(str::to_owned))
        .filter(|p| is_foreign(p));
    let mut set_aside = Vec::new();
    if foreign_provider.is_some() {
        let a = analyze(&bytes)?;
        let found: Vec<(usize, &'static str)> = a
            .paths
            .iter()
            .enumerate()
            .filter_map(|(i, path)| match path.as_deref() {
                Some([key]) => PROVIDER_KEYS.iter().find(|k| **k == key).map(|k| (i, *k)),
                _ => None,
            })
            .collect();
        for (i, key) in found.into_iter().rev() {
            let line = &a.lines[i];
            let original = String::from_utf8_lossy(&bytes[line.start..line.end]).into_owned();
            let written = original.split('\n').map(|part| format!("{SET_ASIDE}{part}")).collect::<Vec<_>>().join("\n");
            bytes.splice(line.start..line.end, written.bytes());
            undo.set_aside.insert(0, SetAside { key: key.to_owned(), original: original.clone(), written });
            set_aside.insert(0, (key.to_owned(), original));
        }
    }

    let a = analyze(&bytes)?;
    let wanted = block(nl, base_url);
    let block_change = match (a.block, &a.inside) {
        (Some((b, e)), Some(inside)) => {
            if let Some(i) = inside.stray {
                return Err(format!(
                    "line {} between the poolgate markers belongs to the poolgate provider but was not written by poolgate",
                    line_number(&bytes, a.lines[i].start)
                ));
            }
            // Lines others put between the markers (comments, other tables) stay, after the
            // provider table, in their order.
            let foreign: Vec<u8> =
                inside.foreign.iter().flat_map(|&i| bytes[a.lines[i].start..a.lines[i].next].to_vec()).collect();
            let end_line = format!("{END}{nl}");
            let head = &wanted.as_bytes()[..wanted.len() - end_line.len()];
            let wanted = [head, &foreign, end_line.as_bytes()].concat();
            let span = a.lines[b].start..a.lines[e].next;
            if bytes[span.clone()] == *wanted {
                BlockChange::Unchanged
            } else {
                bytes.splice(span, wanted);
                BlockChange::Updated
            }
        }
        _ => {
            let prefix = if bytes.len() == a.body {
                String::new()
            } else if bytes.ends_with(b"\n") {
                nl.to_owned()
            } else {
                format!("{nl}{nl}")
            };
            bytes.extend_from_slice(format!("{prefix}{wanted}").as_bytes());
            undo.block_prefix = Some(prefix);
            BlockChange::Added
        }
    };

    let check = analyze(&bytes)?;
    debug_assert!(check.block.is_some() && check.root_provider.is_some());
    Ok(TomlPlan { bytes, undo, previous_provider, sets_provider, block: block_change, foreign_provider, set_aside })
}

/// Removes from `current` what setup added and puts back what it replaced. A part that is
/// no longer what setup wrote is left alone and named in the second element.
pub fn undo(current: &[u8], record: &TomlUndo) -> Result<(Vec<u8>, Vec<String>), String> {
    let mut bytes = current.to_vec();
    let mut kept = Vec::new();
    if let Some(prefix) = &record.block_prefix {
        let a = analyze(&bytes)?;
        match (a.block, &a.inside) {
            (Some(_), Some(inside)) if inside.stray.is_some() => kept.push("the poolgate provider block".to_owned()),
            (Some((b, e)), Some(inside)) => {
                // The markers and the lines setup writes go; lines others put between the
                // markers stay where they are.
                let start = a.lines[b].start;
                let start =
                    if bytes[a.body..start].ends_with(prefix.as_bytes()) { start - prefix.len() } else { start };
                let mut spans = vec![(start, a.lines[b].next), (a.lines[e].start, a.lines[e].next)];
                spans.extend(inside.known.iter().map(|&i| (a.lines[i].start, a.lines[i].next)));
                spans.sort_unstable();
                for (from, to) in spans.into_iter().rev() {
                    bytes.drain(from..to);
                }
                if !inside.foreign.is_empty() {
                    kept.push("the lines added between the poolgate markers".to_owned());
                }
            }
            _ => kept.push("the poolgate provider block".to_owned()),
        }
    }
    if let Some(line) = &record.provider {
        let a = analyze(&bytes)?;
        match a.root_provider.map(|i| &a.lines[i]) {
            Some(l) if bytes[l.start..l.end] == *line.written.as_bytes() => match &line.previous {
                Some(previous) => {
                    bytes.splice(l.start..l.end, previous.bytes());
                }
                None => {
                    let start = if !line.lead.is_empty() && bytes[a.body..l.start].ends_with(line.lead.as_bytes()) {
                        l.start - line.lead.len()
                    } else {
                        l.start
                    };
                    bytes.drain(start..l.next);
                }
            },
            _ => kept.push("model_provider".to_owned()),
        }
    }
    for aside in &record.set_aside {
        let a = analyze(&bytes)?;
        let at = a.lines.iter().find_map(|l| {
            let end = l.start + aside.written.len();
            (matches!(l.kind, Kind::Comment)
                && bytes[l.start..].starts_with(aside.written.as_bytes())
                && a.lines.iter().any(|m| m.end == end))
            .then_some(l.start..end)
        });
        // A key set again since would be defined twice.
        let set_again = a.paths.iter().any(|p| p.as_deref().is_some_and(|p| p.len() == 1 && p[0] == aside.key));
        match at {
            Some(span) if !set_again => {
                bytes.splice(span, aside.original.bytes());
            }
            _ => kept.push(format!("the commented-out line `{}`", first_line(&aside.original))),
        }
    }
    analyze(&bytes)?;
    Ok((bytes, kept))
}

/// The first line of `text`, trimmed.
fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default().trim()
}

/// True when the file holds nothing but whitespace and a byte-order mark.
pub fn is_blank(bytes: &[u8]) -> bool {
    bytes.strip_prefix(BOM).unwrap_or(bytes).iter().all(|b| b.is_ascii_whitespace())
}

/// Reads what `doctor` and `poolgate codex` need. Fails when the file cannot be read with
/// certainty.
pub fn inspect(bytes: &[u8]) -> Result<CodexView, String> {
    let a = analyze(bytes)?;
    let provider_selected = a.root_provider.is_some_and(|i| {
        let Kind::Pair { value, .. } = &a.lines[i].kind else { return false };
        matches!(&bytes[value.0..value.1], b"\"poolgate\"" | b"'poolgate'")
    });
    let block_base_url = a.inside.as_ref().and_then(|inside| {
        inside.known.iter().find_map(|&i| match &a.lines[i].kind {
            Kind::Pair { key, value, .. } if key == &["base_url"] => simple_string(&bytes[value.0..value.1]),
            _ => None,
        })
    });
    let string_at = |path: &[&str]| {
        a.lines.iter().zip(&a.paths).find_map(|(l, p)| match (&l.kind, p) {
            (Kind::Pair { value, .. }, Some(p)) if p.iter().map(String::as_str).eq(path.iter().copied()) => {
                simple_string(&bytes[value.0..value.1])
            }
            _ => None,
        })
    };
    let profile_override = string_at(&["profile"]).and_then(|profile| {
        let provider = string_at(&["profiles", &profile, "model_provider"])?;
        (provider != "poolgate").then_some((profile, provider))
    });
    let provider_keys = PROVIDER_KEYS
        .into_iter()
        .filter(|k| a.paths.iter().any(|p| p.as_deref().is_some_and(|p| p.len() == 1 && p[0] == *k)))
        .collect();
    Ok(CodexView { provider_selected, block_base_url, profile_override, provider_keys })
}

/// A TOML basic string literal.
pub fn basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The value of a one-line basic string with no escape other than `\"` and `\\`, or of a
/// literal string.
fn simple_string(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    if let Some(inner) = text.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) {
        return Some(inner.to_owned());
    }
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                _ => return None,
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

fn newline(bytes: &[u8]) -> &'static str {
    match bytes.iter().position(|b| *b == b'\n') {
        Some(p) if p > 0 && bytes[p - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

/// One logical line: a pair whose value spans several lines is one logical line.
#[derive(Debug)]
struct Line {
    /// Start of the line, leading whitespace included.
    start: usize,
    /// End of the content, before the line ending.
    end: usize,
    /// Start of the next line.
    next: usize,
    kind: Kind,
}

#[derive(Debug)]
enum Kind {
    Blank,
    Comment,
    Header,
    Pair { key: Vec<String>, value: (usize, usize) },
}

struct Analysis {
    /// Where the text starts, after a byte-order mark.
    body: usize,
    lines: Vec<Line>,
    /// Line indexes of the two markers.
    block: Option<(usize, usize)>,
    /// What the lines between the markers are, when there are markers.
    inside: Option<Inside>,
    /// The full key path of each pair line (table and key), `None` for other lines.
    paths: Vec<Option<Vec<String>>>,
    /// The top-level `model_provider` pair.
    root_provider: Option<usize>,
    /// The last pair of the top-level part, before the first table header.
    last_root_pair: Option<usize>,
}

/// Keys of the provider table that setup writes.
const BLOCK_KEYS: [&str; 4] = ["name", "base_url", "wire_api", "supports_websockets"];

/// The lines between the markers, by who wrote them.
#[derive(Debug, Default)]
struct Inside {
    /// The `[model_providers.poolgate]` header and its keys of `BLOCK_KEYS`, each once.
    known: Vec<usize>,
    /// Comments, blank lines and other tables, with their keys.
    foreign: Vec<usize>,
    /// The first line that would change meaning if the provider table were rewritten or
    /// removed: another key of the provider table, a key before its header, or a table
    /// under `model_providers.poolgate`.
    stray: Option<usize>,
}

/// What `analyze` notes of one line: for a header or a pair, whether it is a header, its
/// full key path and whether a key part is quoted; and whether the line is in the
/// top-level part.
type LinePath = (Option<(bool, Vec<String>, bool)>, bool);

/// Sorts the lines strictly between the markers `b` and `e`.
fn inside_block(tables: &[LinePath], b: usize, e: usize) -> Inside {
    let mut inside = Inside::default();
    let mut header_seen = false;
    let mut other_table = false;
    let mut keys_seen: Vec<&str> = Vec::new();
    for (i, (full, _)) in tables.iter().enumerate().take(e).skip(b + 1) {
        let Some((is_header, path, _)) = full else {
            inside.foreign.push(i);
            continue;
        };
        let ours = path.len() >= 2 && path[0] == "model_providers" && path[1] == "poolgate";
        let providers = path.len() == 1 && path[0] == "model_providers";
        let class = if *is_header {
            if ours && path.len() == 2 && !header_seen {
                header_seen = true;
                other_table = false;
                Some(true)
            } else if ours || providers {
                None
            } else {
                other_table = true;
                Some(false)
            }
        } else if other_table {
            Some(false)
        } else {
            match path.as_slice() {
                [_, _, k]
                    if header_seen && ours && BLOCK_KEYS.contains(&k.as_str()) && !keys_seen.contains(&k.as_str()) =>
                {
                    keys_seen.push(k);
                    Some(true)
                }
                _ => None,
            }
        };
        match class {
            Some(true) => inside.known.push(i),
            Some(false) => inside.foreign.push(i),
            None => {
                inside.stray.get_or_insert(i);
            }
        }
    }
    inside
}

fn analyze(bytes: &[u8]) -> Result<Analysis, String> {
    let body = if bytes.starts_with(BOM) { BOM.len() } else { 0 };
    std::str::from_utf8(&bytes[body..]).map_err(|_| "the file is not UTF-8 text".to_owned())?;
    let mut scan = Scan { s: bytes, i: body };
    let mut lines = Vec::new();
    let mut tables = Vec::new();
    let mut table: Vec<String> = Vec::new();
    let mut in_root = true;
    while scan.i < bytes.len() {
        let line = scan.line().map_err(|e| format!("{e} on line {}", line_number(bytes, scan.i)))?;
        let full = match &line.0.kind {
            Kind::Header => {
                in_root = false;
                table = line.1.clone();
                Some((true, table.clone(), line.2))
            }
            Kind::Pair { key, .. } => {
                let mut path = table.clone();
                path.extend(key.iter().cloned());
                Some((false, path, line.2))
            }
            _ => None,
        };
        tables.push((full, in_root));
        lines.push(line.0);
    }

    let marker = |text: &str| -> Vec<usize> {
        lines
            .iter()
            .enumerate()
            .filter(|(_, l)| matches!(l.kind, Kind::Comment) && bytes[l.start..l.end].trim_ascii() == text.as_bytes())
            .map(|(i, _)| i)
            .collect()
    };
    let (begins, ends) = (marker(BEGIN), marker(END));
    let block = match (begins.as_slice(), ends.as_slice()) {
        ([], []) => None,
        ([b], [e]) if b < e => Some((*b, *e)),
        _ => return Err("the poolgate markers are damaged (each must appear once, in order)".into()),
    };
    let inside = |i: usize| block.is_some_and(|(b, e)| i > b && i < e);

    let mut root_provider = None;
    let mut last_root_pair = None;
    for (i, (full, in_root)) in tables.iter().enumerate() {
        let Some((is_header, path, quoted)) = full else { continue };
        if inside(i) {
            continue;
        }
        let ours = path.len() >= 2 && path[0] == "model_providers" && path[1] == "poolgate";
        if ours || (path.len() == 1 && path[0] == "model_providers" && (!is_header || lines_is_array(&lines[i], bytes)))
        {
            return Err(format!(
                "line {} defines the poolgate provider outside the poolgate markers",
                line_number(bytes, lines[i].start)
            ));
        }
        if !is_header && *in_root {
            last_root_pair = Some(i);
            if path.len() == 1 && path[0] == "model_provider" {
                if *quoted || root_provider.is_some() {
                    return Err("the top-level model_provider is written in a way poolgate does not edit".into());
                }
                root_provider = Some(i);
            }
        }
    }
    let inside = block.map(|(b, e)| inside_block(&tables, b, e));
    let paths = tables
        .iter()
        .map(|(full, _)| match full {
            Some((false, path, _)) => Some(path.clone()),
            _ => None,
        })
        .collect();
    Ok(Analysis { body, lines, block, inside, paths, root_provider, last_root_pair })
}

fn lines_is_array(line: &Line, bytes: &[u8]) -> bool {
    bytes[line.start..line.end].trim_ascii_start().starts_with(b"[[")
}

fn line_number(bytes: &[u8], pos: usize) -> usize {
    bytes[..pos.min(bytes.len())].iter().filter(|b| **b == b'\n').count() + 1
}

struct Scan<'a> {
    s: &'a [u8],
    i: usize,
}

impl Scan<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn at(&self, text: &[u8]) -> bool {
        self.s[self.i..].starts_with(text)
    }

    fn spaces(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.i += 1;
        }
    }

    /// Spaces, line endings and comments, as allowed inside arrays and inline tables.
    fn gaps(&mut self) -> Result<(), String> {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\n') => self.i += 1,
                Some(b'\r') if self.at(b"\r\n") => self.i += 2,
                Some(b'#') => self.comment(),
                _ => return Ok(()),
            }
        }
    }

    fn comment(&mut self) {
        while let Some(c) = self.peek() {
            if c == b'\n' || self.at(b"\r\n") {
                break;
            }
            self.i += 1;
        }
    }

    /// The end of a line: spaces, a comment, then a line ending or the end of the file.
    /// Returns (end of content, start of the next line).
    fn eol(&mut self) -> Result<(usize, usize), String> {
        self.spaces();
        if self.peek() == Some(b'#') {
            self.comment();
        }
        let end = self.i;
        if self.peek() == Some(b'\n') {
            self.i += 1;
        } else if self.at(b"\r\n") {
            self.i += 2;
        } else if self.peek().is_some() {
            return Err("unexpected text".into());
        }
        Ok((end, self.i))
    }

    /// One logical line, the table path of a header or the key of a pair, and whether a
    /// key part is quoted.
    fn line(&mut self) -> Result<(Line, Vec<String>, bool), String> {
        let start = self.i;
        self.spaces();
        let (kind, path, quoted) = match self.peek() {
            Some(b'#') => (Kind::Comment, Vec::new(), false),
            None | Some(b'\n' | b'\r') => (Kind::Blank, Vec::new(), false),
            Some(b'[') => {
                let array = self.at(b"[[");
                self.i += if array { 2 } else { 1 };
                let (path, quoted) = self.key()?;
                for _ in 0..if array { 2 } else { 1 } {
                    if self.peek() != Some(b']') {
                        return Err("a table header is not closed".into());
                    }
                    self.i += 1;
                }
                (Kind::Header, path, quoted)
            }
            Some(_) => {
                let (key, quoted) = self.key()?;
                if self.peek() != Some(b'=') {
                    return Err("a key is not followed by =".into());
                }
                self.i += 1;
                self.spaces();
                let v0 = self.i;
                self.value(0)?;
                (Kind::Pair { key: key.clone(), value: (v0, self.i) }, key, quoted)
            }
        };
        let (end, next) = self.eol()?;
        Ok((Line { start, end, next, kind }, path, quoted))
    }

    /// A dotted key; stops after the spaces that follow it.
    fn key(&mut self) -> Result<(Vec<String>, bool), String> {
        let mut parts = Vec::new();
        let mut quoted = false;
        loop {
            self.spaces();
            match self.peek() {
                Some(b'"') => {
                    quoted = true;
                    let (s, e) = self.basic()?;
                    parts.push(
                        unescape_basic(&self.s[s + 1..e - 1])
                            .ok_or("a quoted key has an escape poolgate does not read")?,
                    );
                }
                Some(b'\'') => {
                    quoted = true;
                    let (s, e) = self.literal()?;
                    parts.push(String::from_utf8_lossy(&self.s[s + 1..e - 1]).into_owned());
                }
                _ => {
                    let s = self.i;
                    while matches!(self.peek(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-')) {
                        self.i += 1;
                    }
                    if self.i == s {
                        return Err("a key is missing or has a character TOML does not allow".into());
                    }
                    parts.push(String::from_utf8_lossy(&self.s[s..self.i]).into_owned());
                }
            }
            self.spaces();
            if self.peek() == Some(b'.') {
                self.i += 1;
            } else {
                return Ok((parts, quoted));
            }
        }
    }

    fn value(&mut self, depth: usize) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err("values are nested too deeply".into());
        }
        match self.peek() {
            Some(b'"') if self.at(b"\"\"\"") => self.multiline(b'"'),
            Some(b'\'') if self.at(b"'''") => self.multiline(b'\''),
            Some(b'"') => self.basic().map(drop),
            Some(b'\'') => self.literal().map(drop),
            Some(b'[') => {
                self.i += 1;
                loop {
                    self.gaps()?;
                    if self.peek() == Some(b']') {
                        self.i += 1;
                        return Ok(());
                    }
                    self.value(depth + 1)?;
                    self.gaps()?;
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(());
                        }
                        _ => return Err("an array is not closed".into()),
                    }
                }
            }
            Some(b'{') => {
                self.i += 1;
                loop {
                    self.gaps()?;
                    if self.peek() == Some(b'}') {
                        self.i += 1;
                        return Ok(());
                    }
                    self.key()?;
                    if self.peek() != Some(b'=') {
                        return Err("an inline table key is not followed by =".into());
                    }
                    self.i += 1;
                    self.spaces();
                    self.value(depth + 1)?;
                    self.gaps()?;
                    match self.peek() {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(());
                        }
                        _ => return Err("an inline table is not closed".into()),
                    }
                }
            }
            _ => self.scalar(),
        }
    }

    /// A number, boolean or date: a run of the characters they use, with the one space a
    /// date-time may hold between date and time.
    fn scalar(&mut self) -> Result<(), String> {
        let start = self.i;
        let scalar_char = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'+' | b'-' | b'.' | b':');
        loop {
            while self.peek().is_some_and(scalar_char) {
                self.i += 1;
            }
            let token = &self.s[start..self.i];
            let is_date = token.len() == 10
                && token
                    .iter()
                    .enumerate()
                    .all(|(k, c)| if k == 4 || k == 7 { *c == b'-' } else { c.is_ascii_digit() });
            if is_date && self.peek() == Some(b' ') && self.s.get(self.i + 1).is_some_and(u8::is_ascii_digit) {
                self.i += 1;
                continue;
            }
            break;
        }
        if self.i == start { Err("a value TOML does not allow".into()) } else { Ok(()) }
    }

    /// A one-line basic string; returns its span, quotes included.
    fn basic(&mut self) -> Result<(usize, usize), String> {
        let start = self.i;
        self.i += 1;
        loop {
            match self.peek() {
                None | Some(b'\n') | Some(b'\r') => return Err("a string is not closed".into()),
                Some(b'\\') => self.i += 2,
                Some(b'"') => {
                    self.i += 1;
                    return Ok((start, self.i));
                }
                Some(_) => self.i += 1,
            }
        }
    }

    /// A one-line literal string; returns its span, quotes included.
    fn literal(&mut self) -> Result<(usize, usize), String> {
        let start = self.i;
        self.i += 1;
        loop {
            match self.peek() {
                None | Some(b'\n') | Some(b'\r') => return Err("a string is not closed".into()),
                Some(b'\'') => {
                    self.i += 1;
                    return Ok((start, self.i));
                }
                Some(_) => self.i += 1,
            }
        }
    }

    /// A multi-line string opened by three `quote`s. It ends at the last quote of a run of
    /// three to five.
    fn multiline(&mut self, quote: u8) -> Result<(), String> {
        self.i += 3;
        loop {
            match self.peek() {
                None => return Err("a multi-line string is not closed".into()),
                Some(b'\\') if quote == b'"' => self.i += 2,
                Some(c) if c == quote => {
                    let run = self.s[self.i..].iter().take_while(|b| **b == quote).count();
                    if run >= 3 {
                        if run > 5 {
                            return Err("a multi-line string ends with too many quotes".into());
                        }
                        self.i += run;
                        return Ok(());
                    }
                    self.i += run;
                }
                Some(_) => self.i += 1,
            }
        }
    }
}

/// The text of a quoted key, for the escapes a key may reasonably hold.
fn unescape_basic(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'u' => {
                let hex: String = chars.by_ref().take(4).collect();
                out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
            }
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://gate:8080/d/0123456789.secret/backend-api/codex";

    fn roundtrip(original: &str) -> TomlPlan {
        roundtrip_bytes(original.as_bytes())
    }

    fn roundtrip_bytes(original: &[u8]) -> TomlPlan {
        let plan = apply(Some(original), URL, None).unwrap();
        assert!(plan.changed());
        let again = apply(Some(&plan.bytes), URL, None).unwrap();
        assert!(!again.changed(), "second apply changes nothing:\n{}", String::from_utf8_lossy(&plan.bytes));
        assert_eq!(again.bytes, plan.bytes);
        let view = inspect(&plan.bytes).unwrap();
        assert!(view.in_place(URL), "{view:?}");
        let (back, kept) = undo(&plan.bytes, &plan.undo).unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(String::from_utf8_lossy(&back), String::from_utf8_lossy(original));
        assert_eq!(back, original);
        plan
    }

    fn text(plan: &TomlPlan) -> String {
        String::from_utf8(plan.bytes.clone()).unwrap()
    }

    #[test]
    fn new_file() {
        let plan = apply(None, URL, None).unwrap();
        assert_eq!(
            text(&plan),
            format!(
                "model_provider = \"poolgate\"\n\n# >>> poolgate >>>\n[model_providers.poolgate]\nname = \"poolgate\"\n\
                 base_url = \"{URL}\"\nwire_api = \"responses\"\nsupports_websockets = false\n# <<< poolgate <<<\n"
            )
        );
        let (back, kept) = undo(&plan.bytes, &plan.undo).unwrap();
        assert!(kept.is_empty() && is_blank(&back) && back.is_empty());
        roundtrip("");
    }

    #[test]
    fn provider_line_goes_into_the_top_level_part() {
        let original =
            "# my config\nmodel = \"gpt-5.5\"\napproval_policy = \"never\"\n\n[profiles.fast]\nmodel = \"o3\"\n";
        let plan = roundtrip(original);
        let t = text(&plan);
        assert!(t.starts_with("# my config\nmodel = \"gpt-5.5\"\napproval_policy = \"never\"\nmodel_provider = \"poolgate\"\n\n[profiles.fast]"), "{t}");
        assert!(t.ends_with("model = \"o3\"\n\n# >>> poolgate >>>\n[model_providers.poolgate]\nname = \"poolgate\"\nbase_url = \"http://gate:8080/d/0123456789.secret/backend-api/codex\"\nwire_api = \"responses\"\nsupports_websockets = false\n# <<< poolgate <<<\n"), "{t}");

        let headers_only = roundtrip("[profiles.x]\nmodel = \"a\"");
        assert!(text(&headers_only).starts_with("model_provider = \"poolgate\"\n[profiles.x]\nmodel = \"a\"\n\n# >>>"));
        let no_final_newline = roundtrip("model = \"a\"");
        assert!(
            text(&no_final_newline).starts_with("model = \"a\"\nmodel_provider = \"poolgate\"\n\n# >>>"),
            "{}",
            text(&no_final_newline)
        );
    }

    #[test]
    fn existing_provider_replaced_and_restored() {
        let original = "model_provider = \"openai\"   # mine\nmodel = \"x\"\n";
        let plan = roundtrip(original);
        assert_eq!(plan.previous_provider.as_deref(), Some("model_provider = \"openai\"   # mine"));
        assert!(text(&plan).starts_with("model_provider = \"poolgate\"\nmodel = \"x\"\n"));
        roundtrip("  model_provider='ollama'\n[x]\n");
    }

    #[test]
    fn lf_crlf_and_bom_survive() {
        let crlf = "model = \"a\"\r\n\r\n[tui]\r\nnotifications = true\r\n";
        let plan = roundtrip(crlf);
        let t = text(&plan);
        assert!(!t.replace("\r\n", "").contains('\n'), "{t:?}");
        let mut bom = BOM.to_vec();
        bom.extend_from_slice(crlf.as_bytes());
        let plan = roundtrip_bytes(&bom);
        assert!(plan.bytes.starts_with(BOM));
        assert!(plan.bytes[3..].starts_with(b"model = \"a\"\r\nmodel_provider"));
        let mut bom_only = BOM.to_vec();
        bom_only.extend_from_slice(b"[x]\n");
        let plan = roundtrip_bytes(&bom_only);
        assert!(plan.bytes[3..].starts_with(b"model_provider = \"poolgate\"\n[x]"));
    }

    #[test]
    fn strings_arrays_and_comments_are_not_structure() {
        let original = r#"model_instructions = """
[model_providers.poolgate]
model_provider = "fake" # still inside the string
"""
other = '''
[x]
'''
list = [
  "a", # comment with [brackets] and = signs
  [1, 2],
  { k = "}" },
]
tbl = { a = 1, "b.c" = "x # not a comment" }
when = 1979-05-27 07:32:00Z
path = 'C:\Users\x'
esc = "quote \" and [ and \\"
"dotted.key".x = 1
# model_provider = "commented"

[[profiles_list]]
name = "x"

[model_providers.ollama]
name = "Ollama"
base_url = "http://localhost:11434/v1"
"#;
        let plan = roundtrip(original);
        assert!(plan.previous_provider.is_none());
        let t = text(&plan);
        assert!(t.contains("\"dotted.key\".x = 1\nmodel_provider = \"poolgate\"\n# model_provider"), "{t}");
    }

    #[test]
    fn block_is_updated_in_place() {
        let first = apply(Some(b"model = \"a\"\n\n[tui]\nx = 1\n"), URL, None).unwrap();
        let other = "http://other/d/0123456789.other/backend-api/codex";
        let second = apply(Some(&first.bytes), other, None).unwrap();
        assert_eq!(second.block, BlockChange::Updated);
        assert!(!second.sets_provider);
        assert!(inspect(&second.bytes).unwrap().in_place(other));
        let merged = TomlUndo::merge(&first.undo, &second.undo);
        let (back, kept) = undo(&second.bytes, &merged).unwrap();
        assert!(kept.is_empty());
        assert_eq!(back, b"model = \"a\"\n\n[tui]\nx = 1\n");
    }

    #[test]
    fn user_edits_after_setup_survive_undo() {
        let original = "model_provider = \"openai\"\n[tui]\nx = 1\n";
        let plan = apply(Some(original.as_bytes()), URL, None).unwrap();
        let edited = text(&plan)
            .replace("model_provider = \"poolgate\"\n", "model_provider = \"poolgate\"\nmodel = \"new\"\n")
            + "\n[profiles.mine]\nmodel = \"z\"\n";
        let (back, kept) = undo(edited.as_bytes(), &plan.undo).unwrap();
        assert!(kept.is_empty());
        assert_eq!(
            String::from_utf8(back).unwrap(),
            "model_provider = \"openai\"\nmodel = \"new\"\n[tui]\nx = 1\n\n[profiles.mine]\nmodel = \"z\"\n"
        );

        let user_switched = text(&plan).replace(PROVIDER_LINE, "model_provider = \"ollama\"");
        let (back, kept) = undo(user_switched.as_bytes(), &plan.undo).unwrap();
        assert_eq!(kept, vec!["model_provider".to_owned()]);
        assert_eq!(String::from_utf8(back).unwrap(), "model_provider = \"ollama\"\n[tui]\nx = 1\n");
    }

    #[test]
    fn refused_files() {
        for bad in [
            "[model_providers.poolgate]\nname = \"mine\"\n",
            "[model_providers.poolgate.http_headers]\nx = \"y\"\n",
            "model_providers.poolgate.base_url = \"x\"\n",
            "[model_providers]\npoolgate = { name = \"x\" }\n",
            "[model_providers]\npoolgate.name = \"x\"\n",
            "[model_providers.\"poolgate\"]\n",
            "model_providers = { }\n",
            "[[model_providers]]\n",
            "\"model_provider\" = \"x\"\n",
            "model_provider = \"a\"\nmodel_provider = \"b\"\n",
            "# >>> poolgate >>>\n",
            "# <<< poolgate <<<\n# >>> poolgate >>>\n",
            "# >>> poolgate >>>\n# <<< poolgate <<<\n# >>> poolgate >>>\n# <<< poolgate <<<\n",
            "x = \"open\n",
            "x = \"\"\"never closed\n",
            "x = [1, 2\n",
            "[table\n",
            "x = 1 y\n",
            "= 1\n",
            "x = \n",
            "x = 1\r\ry = 2\n",
        ] {
            assert!(apply(Some(bad.as_bytes()), URL, None).is_err(), "{bad:?}");
        }
        assert!(apply(Some(b"x = \"\xff\"\n"), URL, None).is_err());
    }

    #[test]
    fn tables_put_between_the_markers_are_kept() {
        let original = "model = \"a\"\n";
        let plan = apply(Some(original.as_bytes()), URL, None).unwrap();
        let mcp = "[mcp_servers.docs]\ncommand = \"npx\"\nargs = [\"-y\", \"docs\"]\n";
        let edited = text(&plan).replace(&format!("{END}\n"), &format!("{mcp}{END}\n"));

        // The same URL again changes nothing.
        let again = apply(Some(edited.as_bytes()), URL, None).unwrap();
        assert!(!again.changed(), "{}", String::from_utf8_lossy(&again.bytes));
        assert_eq!(again.bytes, edited.as_bytes());
        assert!(inspect(edited.as_bytes()).unwrap().in_place(URL));

        // Another URL rewrites only the provider lines.
        let other = "http://other/d/0123456789.other/backend-api/codex";
        let moved = apply(Some(edited.as_bytes()), other, None).unwrap();
        assert_eq!(moved.block, BlockChange::Updated);
        let moved_text = String::from_utf8(moved.bytes.clone()).unwrap();
        assert!(moved_text.contains(&format!("supports_websockets = false\n{mcp}{END}\n")), "{moved_text}");
        assert_eq!(inspect(&moved.bytes).unwrap().block_base_url.as_deref(), Some(other));

        // Undo removes the markers and the provider lines and keeps the table.
        let (back, kept) = undo(edited.as_bytes(), &plan.undo).unwrap();
        assert_eq!(kept, vec!["the lines added between the poolgate markers".to_owned()]);
        assert_eq!(String::from_utf8(back).unwrap(), format!("{original}{mcp}"));

        // A comment put inside the provider table moves after it, then stays.
        let commented = text(&plan).replace("wire_api", "# mine\nwire_api");
        let first = apply(Some(commented.as_bytes()), URL, None).unwrap();
        assert!(first.changed());
        assert!(text(&first).contains("supports_websockets = false\n# mine\n# <<<"), "{}", text(&first));
        assert!(!apply(Some(&first.bytes), URL, None).unwrap().changed());
    }

    #[test]
    fn keys_of_the_provider_table_poolgate_did_not_write_are_refused() {
        let plan = apply(Some(b"model = \"a\"\n"), URL, None).unwrap();
        for extra in ["env_key = \"X\"\n", "[model_providers.poolgate.http_headers]\nx = \"y\"\n", "name = \"twice\"\n"]
        {
            let edited = text(&plan).replace(&format!("{END}\n"), &format!("{extra}{END}\n"));
            assert!(apply(Some(edited.as_bytes()), URL, None).is_err(), "{extra:?}");
            let (back, kept) = undo(edited.as_bytes(), &plan.undo).unwrap();
            assert_eq!(kept, vec!["the poolgate provider block".to_owned()], "{extra:?}");
            assert!(String::from_utf8(back).unwrap().contains(BEGIN), "the block is left alone");
        }
        let before_header = text(&plan).replace(&format!("{BEGIN}\n"), &format!("{BEGIN}\nmodel = \"b\"\n"));
        assert!(apply(Some(before_header.as_bytes()), URL, None).is_err());
    }

    #[test]
    fn keys_after_the_block_are_refused() {
        let plan = apply(Some(b"model = \"a\"\n"), URL, None).unwrap();
        let mut appended = plan.bytes.clone();
        appended.extend_from_slice(b"model = \"b\"\n");
        assert!(apply(Some(&appended), URL, None).is_err());
    }

    #[test]
    fn overrides_and_strings() {
        assert_eq!(basic_string("a\"b\\c\u{1}"), "\"a\\\"b\\\\c\\u0001\"");
        assert_eq!(simple_string(b"\"a\\\"b\""), Some("a\"b".into()));
        assert_eq!(simple_string(b"'x'"), Some("x".into()));
        let o = overrides(URL);
        assert_eq!(o[0], "model_provider=\"poolgate\"");
        assert_eq!(o[2], format!("model_providers.poolgate.base_url=\"{URL}\""));
        assert!(!o.iter().any(|x| x.contains("env_key")));
        assert!(!block("\n", URL).contains("env_key"));
    }

    #[test]
    fn a_profile_with_its_own_provider_is_reported() {
        let plan =
            apply(Some(b"profile = \"work\"\n\n[profiles.work]\nmodel_provider = \"openai\"\n"), URL, None).unwrap();
        let view = inspect(&plan.bytes).unwrap();
        assert_eq!(view.profile_override, Some(("work".to_owned(), "openai".to_owned())));
        assert!(!view.in_place(URL));
        let dotted = apply(Some(b"profile = 'fast'\nprofiles.fast.model_provider = \"ollama\"\n"), URL, None).unwrap();
        assert_eq!(inspect(&dotted.bytes).unwrap().profile_override, Some(("fast".to_owned(), "ollama".to_owned())));
        // A profile that names no provider, or poolgate, or a profile not selected, is fine.
        for ok in [
            &b"profile = \"work\"\n[profiles.work]\nmodel = \"o3\"\n"[..],
            b"[profiles.work]\nmodel_provider = \"openai\"\n",
        ] {
            let plan = apply(Some(ok), URL, None).unwrap();
            assert!(inspect(&plan.bytes).unwrap().in_place(URL), "{}", String::from_utf8_lossy(ok));
        }
    }

    /// What another routing tool leaves in config.toml.
    const ROUTED: &str = "# routed\nmodel = \"other-model-1\"   # theirs\nmodel_provider = \"router\"\n\
                          model_catalog_json = \"/home/me/.router/catalog.json\"\nmodel_reasoning_effort = \"high\"\n\
                          approval_policy = \"never\"\n\n[profiles.fast]\nmodel = \"o3\"\n\n[model_providers.router]\n\
                          name = \"router\"\nbase_url = \"http://127.0.0.1:4000\"\n";

    #[test]
    fn the_keys_of_a_replaced_provider_are_set_aside_and_put_back() {
        let plan = apply(Some(ROUTED.as_bytes()), URL, None).unwrap();
        assert_eq!(plan.foreign_provider.as_deref(), Some("router"));
        let keys: Vec<&str> = plan.set_aside.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, PROVIDER_KEYS);
        assert_eq!(plan.set_aside[0].1, "model = \"other-model-1\"   # theirs");
        let t = text(&plan);
        assert!(
            t.starts_with(&format!(
                "# routed\n{SET_ASIDE}model = \"other-model-1\"   # theirs\nmodel_provider = \"poolgate\"\n\
                 {SET_ASIDE}model_catalog_json = \"/home/me/.router/catalog.json\"\n\
                 {SET_ASIDE}model_reasoning_effort = \"high\"\napproval_policy = \"never\"\n\n[profiles.fast]\n\
                 model = \"o3\"\n"
            )),
            "{t}"
        );
        let view = inspect(&plan.bytes).unwrap();
        assert!(view.provider_keys.is_empty() && view.in_place(URL), "{view:?}");
        assert_eq!(inspect(ROUTED.as_bytes()).unwrap().provider_keys, PROVIDER_KEYS);

        // Twice changes nothing more, even with the earlier provider named.
        let again = apply(Some(&plan.bytes), URL, Some("router")).unwrap();
        assert!(!again.changed(), "{}", text(&again));
        assert!(plan.undo.keys_checked && plan.undo.unchecked_provider().is_none());
        let (back, kept) = undo(&plan.bytes, &plan.undo).unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(String::from_utf8(back).unwrap(), ROUTED);
    }

    #[test]
    fn the_keys_of_the_built_in_provider_or_of_none_stay() {
        for original in [
            "model = \"gpt-5.5\"\nmodel_provider = \"openai\"\nmodel_reasoning_effort = \"high\"\n",
            "model = \"gpt-5.5\"\nmodel_catalog_json = \"c.json\"\n",
        ] {
            let plan = apply(Some(original.as_bytes()), URL, None).unwrap();
            assert!(plan.set_aside.is_empty() && plan.foreign_provider.is_none(), "{original}");
            assert!(text(&plan).contains("model = \"gpt-5.5\"\n"), "{}", text(&plan));
        }
    }

    #[test]
    fn an_earlier_replaced_provider_sets_its_keys_aside_on_the_next_setup() {
        // What a setup that replaced `router` without setting its keys aside left.
        let first = TomlUndo {
            provider: Some(LineUndo {
                previous: Some("model_provider = \"router\"".into()),
                written: PROVIDER_LINE.into(),
                lead: String::new(),
                trail: String::new(),
            }),
            block_prefix: Some("\n".into()),
            set_aside: Vec::new(),
            keys_checked: false,
        };
        let left = format!(
            "model = \"other-model-1\"\n{PROVIDER_LINE}\nmodel_catalog_json = \"c.json\"\n\
             model_reasoning_effort = \"high\"\n\n{}",
            block("\n", URL)
        );
        let earlier = first.unchecked_provider();
        assert_eq!(earlier.as_deref(), Some("router"));
        assert_eq!(inspect(left.as_bytes()).unwrap().provider_keys, PROVIDER_KEYS);
        let plan = apply(Some(left.as_bytes()), URL, earlier.as_deref()).unwrap();
        assert!(!plan.sets_provider && plan.block == BlockChange::Unchanged, "{}", text(&plan));
        assert_eq!(plan.set_aside.len(), 3);
        assert!(inspect(&plan.bytes).unwrap().provider_keys.is_empty());
        assert!(!apply(Some(&plan.bytes), URL, earlier.as_deref()).unwrap().changed());
        let merged = TomlUndo::merge(&first, &plan.undo);
        assert_eq!(merged.set_aside.len(), 3);
        assert_eq!(merged.provider, first.provider);
        // Once a setup looked, the keys set afterwards are the user's own.
        assert!(merged.keys_checked);
        assert_eq!(merged.unchecked_provider(), None);
        assert_eq!(merged.replaced_provider().as_deref(), Some("router"));
        let (back, kept) = undo(&plan.bytes, &merged).unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(
            String::from_utf8(back).unwrap(),
            "model = \"other-model-1\"\nmodel_provider = \"router\"\nmodel_catalog_json = \"c.json\"\n\
             model_reasoning_effort = \"high\"\n"
        );
        let built_in = TomlUndo {
            provider: Some(LineUndo {
                previous: Some("model_provider = 'openai'".into()),
                written: PROVIDER_LINE.into(),
                lead: String::new(),
                trail: String::new(),
            }),
            ..TomlUndo::default()
        };
        assert_eq!(built_in.replaced_provider(), None);
    }

    #[test]
    fn a_key_set_aside_and_then_set_again_is_left_on_undo() {
        let plan = apply(Some(ROUTED.as_bytes()), URL, None).unwrap();
        let edited = text(&plan).replace("approval_policy", "model = \"mine\"\napproval_policy");
        let (back, kept) = undo(edited.as_bytes(), &plan.undo).unwrap();
        assert_eq!(kept, vec!["the commented-out line `model = \"other-model-1\"   # theirs`".to_owned()]);
        let back = String::from_utf8(back).unwrap();
        assert!(back.contains(&format!("{SET_ASIDE}model = \"other-model-1\"")), "{back}");
        assert!(back.contains("model_catalog_json = \"/home/me/.router/catalog.json\"\n"), "{back}");
        assert!(!back.contains(&format!("{SET_ASIDE}model_catalog_json")), "{back}");
    }

    #[test]
    fn a_key_over_several_lines_is_set_aside_whole() {
        let original = "model_provider = \"router\"\r\nmodel = \"\"\"\r\nlong\r\n\"\"\"\r\n[x]\r\ny = 1\r\n";
        let plan = apply(Some(original.as_bytes()), URL, None).unwrap();
        let t = text(&plan);
        assert!(
            t.contains(&format!("{SET_ASIDE}model = \"\"\"\r\n{SET_ASIDE}long\r\n{SET_ASIDE}\"\"\"\r\n[x]")),
            "{t:?}"
        );
        assert!(inspect(&plan.bytes).unwrap().provider_keys.is_empty());
        let (back, kept) = undo(&plan.bytes, &plan.undo).unwrap();
        assert!(kept.is_empty());
        assert_eq!(String::from_utf8(back).unwrap(), original);
    }

    #[test]
    fn inspect_reads_without_changing() {
        assert_eq!(inspect(b"").unwrap(), CodexView::default());
        let v = inspect(b"model_provider = 'poolgate'\n").unwrap();
        assert!(v.provider_selected && v.block_base_url.is_none() && !v.in_place(URL));
    }
}
