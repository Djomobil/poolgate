//! Text edits of Claude Code's `settings.json`. The file is checked with serde_json,
//! then scanned for the byte spans of the root object and of `env`. Edits splice the text
//! at those spans, so every byte outside the edited members, line endings and a UTF-8
//! byte-order mark included, stays as it was.

use serde::{Deserialize, Serialize};

/// The member that points Claude Code at poolgate.
pub const BASE_URL: &str = "ANTHROPIC_BASE_URL";
/// The member that exempts the poolgate host from a proxy.
pub const NO_PROXY: &str = "NO_PROXY";
/// Members of `env` reported as warnings and never modified.
pub const WARN_VARS: [&str; 4] =
    ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX"];

const BOM: &[u8] = b"\xEF\xBB\xBF";
const MAX_DEPTH: usize = 128;

/// One member of `env` that setup wrote: its JSON text before (`None` when setup added
/// the member) and after.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberUndo {
    pub key: String,
    pub previous: Option<String>,
    pub written: String,
}

/// What undoing a settings.json edit needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonUndo {
    /// Setup added the `env` member itself.
    pub created_env: bool,
    pub members: Vec<MemberUndo>,
}

impl JsonUndo {
    /// The record of two successive edits. A member the newer edit found as the older one
    /// wrote it keeps the older previous value; a member someone changed in between keeps
    /// the value it had just before the newer edit.
    pub fn merge(older: &JsonUndo, newer: &JsonUndo) -> JsonUndo {
        let mut members = older.members.clone();
        for m in &newer.members {
            match members.iter_mut().find(|o| o.key == m.key) {
                Some(o) if m.previous.as_deref() == Some(o.written.as_str()) => o.written = m.written.clone(),
                Some(o) => *o = m.clone(),
                None => members.push(m.clone()),
            }
        }
        JsonUndo { created_env: older.created_env || newer.created_env, members }
    }
}

/// The outcome of `apply`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonPlan {
    pub bytes: Vec<u8>,
    pub undo: JsonUndo,
    /// The previous value of `env.ANTHROPIC_BASE_URL` (decoded when it is a string).
    pub previous_base_url: Option<String>,
    /// The base URL member changes.
    pub sets_base_url: bool,
    /// The poolgate host is added to `env.NO_PROXY`.
    pub adds_no_proxy: bool,
    /// Members of `WARN_VARS` present in `env`.
    pub warnings: Vec<&'static str>,
}

impl JsonPlan {
    pub fn changed(&self) -> bool {
        self.sets_base_url || self.adds_no_proxy
    }
}

/// What `doctor` reads from settings.json.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingsView {
    pub base_url: Option<String>,
    pub no_proxy: Option<String>,
    pub proxy_in_env: bool,
    pub warnings: Vec<&'static str>,
}

/// The new content of settings.json with `env.ANTHROPIC_BASE_URL` set to `url`, and the
/// poolgate `host` added to `env.NO_PROXY` when a proxy variable is set in the process
/// (`process_proxy`) or in `env`. An `env.NO_PROXY` that setup creates replaces the
/// process's own list (`process_no_proxy`) inside Claude Code, so it starts from that list,
/// and is not created when that list already covers the host. `current` is `None` when the
/// file does not exist.
pub fn apply(
    current: Option<&[u8]>,
    url: &str,
    host: &str,
    process_proxy: bool,
    process_no_proxy: Option<&str>,
) -> Result<JsonPlan, String> {
    let url_json = json_string(url);
    let created_no_proxy = crate::client::device::no_proxy_with(process_no_proxy, host);
    let Some(bytes) = current else {
        let mut members = vec![MemberUndo { key: BASE_URL.into(), previous: None, written: url_json.clone() }];
        let mut text = format!("{{\n  \"env\": {{\n    \"{BASE_URL}\": {url_json}");
        let no_proxy = created_no_proxy.filter(|_| process_proxy);
        if let Some(list) = &no_proxy {
            let written = json_string(list);
            text.push_str(&format!(",\n    \"{NO_PROXY}\": {written}"));
            members.push(MemberUndo { key: NO_PROXY.into(), previous: None, written });
        }
        text.push_str("\n  }\n}\n");
        return Ok(JsonPlan {
            bytes: text.into_bytes(),
            undo: JsonUndo { created_env: true, members },
            previous_base_url: None,
            sets_base_url: true,
            adds_no_proxy: no_proxy.is_some(),
            warnings: Vec::new(),
        });
    };

    let mut bytes = bytes.to_vec();
    let mut undo = JsonUndo { created_env: false, members: Vec::new() };
    let mut plan_previous = None;
    let mut sets_base_url = false;

    let doc = Doc::parse(&bytes)?;
    let warnings = doc.warnings();
    match doc.env() {
        None => {
            let insert = doc.root.insertion(&bytes, "env", &|sep, colon, nl, unit| match sep.rfind('\n') {
                Some(i) => {
                    let indent = &sep[i + 1..];
                    format!("{{{nl}{indent}{unit}\"{BASE_URL}\"{colon}{url_json}{nl}{indent}}}")
                }
                None => format!("{{\"{BASE_URL}\"{colon}{url_json}}}"),
            });
            splice(&mut bytes, insert);
            undo.created_env = true;
            undo.members.push(MemberUndo { key: BASE_URL.into(), previous: None, written: url_json.clone() });
            sets_base_url = true;
        }
        Some(env) => match env.find(BASE_URL) {
            Some(m) if &bytes[m.value.0..m.value.1] == url_json.as_bytes() => {}
            Some(m) => {
                let previous = text_of(&bytes, m.value);
                plan_previous = Some(m.string.clone().unwrap_or_else(|| previous.clone()));
                undo.members.push(MemberUndo {
                    key: BASE_URL.into(),
                    previous: Some(previous),
                    written: url_json.clone(),
                });
                splice(&mut bytes, (m.value.0, m.value.1, url_json.clone()));
                sets_base_url = true;
            }
            None => {
                let insert = env.insertion(&bytes, BASE_URL, &|_, _, _, _| url_json.clone());
                splice(&mut bytes, insert);
                undo.members.push(MemberUndo { key: BASE_URL.into(), previous: None, written: url_json.clone() });
                sets_base_url = true;
            }
        },
    }

    let doc = Doc::parse(&bytes)?;
    let env = doc.env().ok_or("env vanished while editing")?;
    let mut adds_no_proxy = false;
    if process_proxy || env.proxy_member() {
        let current = env.members.iter().find(|m| m.key.eq_ignore_ascii_case(NO_PROXY));
        match current {
            Some(m) => {
                let Some(list) = &m.string else {
                    return Err(format!("env.{} is not a string", m.key));
                };
                if let Some(new) = crate::client::device::no_proxy_with(Some(list), host) {
                    let written = json_string(&new);
                    undo.members.push(MemberUndo {
                        key: m.key.clone(),
                        previous: Some(text_of(&bytes, m.value)),
                        written: written.clone(),
                    });
                    splice(&mut bytes, (m.value.0, m.value.1, written));
                    adds_no_proxy = true;
                }
            }
            None => {
                if let Some(list) = &created_no_proxy {
                    let written = json_string(list);
                    let insert = env.insertion(&bytes, NO_PROXY, &|_, _, _, _| written.clone());
                    splice(&mut bytes, insert);
                    undo.members.push(MemberUndo { key: NO_PROXY.into(), previous: None, written });
                    adds_no_proxy = true;
                }
            }
        }
    }
    Doc::parse(&bytes)?;
    Ok(JsonPlan { bytes, undo, previous_base_url: plan_previous, sets_base_url, adds_no_proxy, warnings })
}

/// Removes from `current` what setup added and puts back what it replaced, member by member.
/// A member whose value is no longer what setup wrote is left alone; its key is returned in
/// the second element. `env` goes when setup added it and nothing else is left in it.
pub fn undo(current: &[u8], record: &JsonUndo) -> Result<(Vec<u8>, Vec<String>), String> {
    let mut bytes = current.to_vec();
    let mut kept = Vec::new();
    for m in record.members.iter().rev() {
        let doc = Doc::parse(&bytes)?;
        let Some(env) = doc.env() else {
            kept.push(m.key.clone());
            continue;
        };
        let Some(i) = env.members.iter().position(|x| x.key == m.key) else {
            kept.push(m.key.clone());
            continue;
        };
        let member = &env.members[i];
        if text_of(&bytes, member.value) != m.written {
            kept.push(m.key.clone());
            continue;
        }
        let edit = match &m.previous {
            Some(previous) => (member.value.0, member.value.1, previous.clone()),
            None => env.removal(i),
        };
        splice(&mut bytes, edit);
    }
    if record.created_env {
        let doc = Doc::parse(&bytes)?;
        if let Some(i) = doc.root.members.iter().position(|m| m.key == "env")
            && doc.root.members[i].object.as_ref().is_some_and(|o| o.members.is_empty())
        {
            let edit = doc.root.removal(i);
            splice(&mut bytes, edit);
        }
    }
    Doc::parse(&bytes)?;
    Ok((bytes, kept))
}

/// True when `bytes` is a JSON object with no member.
pub fn is_empty_object(bytes: &[u8]) -> bool {
    Doc::parse(bytes).is_ok_and(|d| d.root.members.is_empty())
}

/// Reads what `doctor` reports. Fails when the file cannot be read with certainty.
pub fn inspect(bytes: &[u8]) -> Result<SettingsView, String> {
    let doc = Doc::parse(bytes)?;
    let warnings = doc.warnings();
    let Some(env) = doc.env() else { return Ok(SettingsView { warnings, ..Default::default() }) };
    Ok(SettingsView {
        base_url: env.find(BASE_URL).and_then(|m| m.string.clone()),
        no_proxy: env.members.iter().find(|m| m.key.eq_ignore_ascii_case(NO_PROXY)).and_then(|m| m.string.clone()),
        proxy_in_env: env.proxy_member(),
        warnings,
    })
}

/// A JSON string literal.
fn json_string(s: &str) -> String {
    serde_json::to_string(s).expect("a string always serialises")
}

fn text_of(bytes: &[u8], span: (usize, usize)) -> String {
    String::from_utf8_lossy(&bytes[span.0..span.1]).into_owned()
}

fn splice(bytes: &mut Vec<u8>, (start, end, text): (usize, usize, String)) {
    bytes.splice(start..end, text.into_bytes());
}

/// The parsed shape of the file: the root object, with `env` parsed one level down.
struct Doc {
    root: Obj,
}

#[derive(Debug)]
struct Obj {
    open: usize,
    close: usize,
    members: Vec<Member>,
}

#[derive(Debug)]
struct Member {
    key: String,
    key_span: (usize, usize),
    value: (usize, usize),
    /// The decoded value when it is a string.
    string: Option<String>,
    /// The value when it is an object.
    object: Option<Obj>,
}

/// A text edit: replace `start..end` with the text.
type Edit = (usize, usize, String);

impl Doc {
    fn parse(bytes: &[u8]) -> Result<Doc, String> {
        let body = bytes.strip_prefix(BOM).unwrap_or(bytes);
        let offset = bytes.len() - body.len();
        let text = std::str::from_utf8(body).map_err(|_| "the file is not UTF-8 text".to_owned())?;
        match serde_json::from_str::<serde_json::Value>(text) {
            Ok(serde_json::Value::Object(_)) => {}
            Ok(_) => return Err("the file is not one JSON object".into()),
            Err(e) => return Err(format!("the file is not valid JSON ({e})")),
        }
        let mut scan = Scan { s: bytes, i: offset };
        scan.ws();
        let root = match scan.value(0)? {
            Parsed::Object(o) => o,
            _ => return Err("the file is not one JSON object".into()),
        };
        scan.ws();
        if scan.i != bytes.len() {
            return Err("text follows the JSON object".into());
        }
        let doc = Doc { root };
        if doc.root.members.iter().filter(|m| m.key == "env").count() > 1 {
            return Err("the file has env twice".into());
        }
        if let Some(env) = doc.root.members.iter().find(|m| m.key == "env") {
            let Some(obj) = &env.object else { return Err("its env is not an object".into()) };
            for key in [BASE_URL, NO_PROXY] {
                if obj.members.iter().filter(|m| m.key.eq_ignore_ascii_case(key)).count() > 1 {
                    return Err(format!("its env has {key} more than once"));
                }
            }
        }
        Ok(doc)
    }

    fn env(&self) -> Option<&Obj> {
        self.root.members.iter().find(|m| m.key == "env").and_then(|m| m.object.as_ref())
    }

    fn warnings(&self) -> Vec<&'static str> {
        let Some(env) = self.env() else { return Vec::new() };
        WARN_VARS.into_iter().filter(|w| env.find(w).is_some()).collect()
    }
}

impl Obj {
    fn find(&self, key: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.key == key)
    }

    /// A proxy variable with a non-empty string value is among the members.
    fn proxy_member(&self) -> bool {
        self.members.iter().any(|m| {
            crate::client::device::is_proxy_var(&m.key) && m.string.as_deref().is_some_and(|v| !v.trim().is_empty())
        })
    }

    /// The edit adding member `key` at the end of this object, its value text built by
    /// `value(separator before the member, colon text, newline, indent unit)`.
    fn insertion(&self, bytes: &[u8], key: &str, value: &dyn Fn(&str, &str, &str, &str) -> String) -> Edit {
        let nl = if bytes.windows(2).any(|w| w == b"\r\n") { "\r\n" } else { "\n" };
        let key_json = json_string(key);
        let colon = self
            .members
            .first()
            .map(|m| String::from_utf8_lossy(&bytes[m.key_span.1..m.value.0]).into_owned())
            .unwrap_or_else(|| ": ".to_owned());
        let unit = indent_unit(bytes);
        match self.members.last() {
            Some(last) => {
                let sep = self.separator(bytes);
                let v = value(&sep, &colon, nl, &unit);
                (last.value.1, last.value.1, format!(",{sep}{key_json}{colon}{v}"))
            }
            None => {
                let outer = line_indent(bytes, self.open);
                let inner = format!("{outer}{unit}");
                let sep = format!("{nl}{inner}");
                let v = value(&sep, &colon, nl, &unit);
                (self.open + 1, self.close, format!("{sep}{key_json}{colon}{v}{nl}{outer}"))
            }
        }
    }

    /// The whitespace that separates members: what follows the first comma, or what
    /// precedes the only member.
    fn separator(&self, bytes: &[u8]) -> String {
        if self.members.len() >= 2 {
            let between = &bytes[self.members[0].value.1..self.members[1].key_span.0];
            let comma = between.iter().position(|b| *b == b',').map_or(0, |p| p + 1);
            String::from_utf8_lossy(&between[comma..]).into_owned()
        } else {
            String::from_utf8_lossy(&bytes[self.open + 1..self.members[0].key_span.0]).into_owned()
        }
    }

    /// The edit removing member `i`: with the comma and whitespace before it when it has a
    /// predecessor, else with those after it, else the whole inside of the object.
    fn removal(&self, i: usize) -> Edit {
        let m = &self.members[i];
        if i > 0 {
            (self.members[i - 1].value.1, m.value.1, String::new())
        } else if let Some(next) = self.members.get(1) {
            (m.key_span.0, next.key_span.0, String::new())
        } else {
            (self.open + 1, self.close, String::new())
        }
    }
}

/// The whitespace at the start of the line holding position `pos`.
fn line_indent(bytes: &[u8], pos: usize) -> String {
    let start = bytes[..pos].iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
    let start = if bytes[start..].starts_with(BOM) { start + BOM.len() } else { start };
    let len = bytes[start..].iter().take_while(|b| matches!(b, b' ' | b'\t')).count();
    String::from_utf8_lossy(&bytes[start..start + len]).into_owned()
}

/// The indentation of the first indented line of the file, else two spaces.
fn indent_unit(bytes: &[u8]) -> String {
    for line in bytes.split(|b| *b == b'\n').skip(1) {
        let n = line.iter().take_while(|b| matches!(b, b' ' | b'\t')).count();
        if n > 0 && n < line.len() && line[n] != b'\r' {
            return String::from_utf8_lossy(&line[..n]).into_owned();
        }
    }
    "  ".to_owned()
}

enum Parsed {
    Object(Obj),
    String(String),
    Other,
}

struct Scan<'a> {
    s: &'a [u8],
    i: usize,
}

impl Scan<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn fail<T>(&self) -> Result<T, String> {
        Err(format!("unexpected text at byte {}", self.i))
    }

    fn expect(&mut self, b: u8) -> Result<(), String> {
        if self.peek() == Some(b) {
            self.i += 1;
            Ok(())
        } else {
            self.fail()
        }
    }

    fn value(&mut self, depth: usize) -> Result<Parsed, String> {
        if depth > MAX_DEPTH {
            return Err("the JSON is nested too deeply".into());
        }
        match self.peek() {
            Some(b'{') => self.object(depth).map(Parsed::Object),
            Some(b'[') => {
                self.i += 1;
                self.ws();
                if self.peek() == Some(b']') {
                    self.i += 1;
                    return Ok(Parsed::Other);
                }
                loop {
                    self.value(depth + 1)?;
                    self.ws();
                    match self.peek() {
                        Some(b',') => {
                            self.i += 1;
                            self.ws();
                        }
                        Some(b']') => {
                            self.i += 1;
                            return Ok(Parsed::Other);
                        }
                        _ => return self.fail(),
                    }
                }
            }
            Some(b'"') => self.string().map(Parsed::String),
            Some(b't') => self.word(b"true"),
            Some(b'f') => self.word(b"false"),
            Some(b'n') => self.word(b"null"),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => self.fail(),
        }
    }

    fn word(&mut self, w: &[u8]) -> Result<Parsed, String> {
        if self.s[self.i..].starts_with(w) {
            self.i += w.len();
            Ok(Parsed::Other)
        } else {
            self.fail()
        }
    }

    fn number(&mut self) -> Result<Parsed, String> {
        let digits = |sc: &mut Self| {
            let start = sc.i;
            while matches!(sc.peek(), Some(b'0'..=b'9')) {
                sc.i += 1;
            }
            sc.i > start
        };
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        if !digits(self) {
            return self.fail();
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if !digits(self) {
                return self.fail();
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if !digits(self) {
                return self.fail();
            }
        }
        Ok(Parsed::Other)
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let h = self.s.get(self.i..self.i + 4).ok_or("a \\u escape is cut short")?;
        let h = std::str::from_utf8(h).map_err(|_| "a \\u escape is not hexadecimal")?;
        let v = u32::from_str_radix(h, 16).map_err(|_| "a \\u escape is not hexadecimal")?;
        self.i += 4;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = Vec::new();
        loop {
            let Some(b) = self.peek() else { return Err("a string is not closed".into()) };
            self.i += 1;
            match b {
                b'"' => break,
                b'\\' => {
                    let Some(e) = self.peek() else { return Err("a string is not closed".into()) };
                    self.i += 1;
                    let c = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let code = if (0xD800..0xDC00).contains(&hi) {
                                if !self.s[self.i..].starts_with(b"\\u") {
                                    return Err("a string holds a lone surrogate".into());
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err("a string holds a lone surrogate".into());
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else {
                                hi
                            };
                            char::from_u32(code).ok_or("a string holds a lone surrogate")?
                        }
                        _ => return Err("a string holds an unknown escape".into()),
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                0..=0x1f => return Err("a string holds a control character".into()),
                _ => out.push(b),
            }
        }
        String::from_utf8(out).map_err(|_| "a string is not UTF-8".to_owned())
    }

    fn object(&mut self, depth: usize) -> Result<Obj, String> {
        let open = self.i;
        self.expect(b'{')?;
        let mut members = Vec::new();
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Obj { open, close: self.i - 1, members });
        }
        loop {
            let key_start = self.i;
            let key = self.string()?;
            let key_span = (key_start, self.i);
            self.ws();
            self.expect(b':')?;
            self.ws();
            let value_start = self.i;
            let parsed = self.value(depth + 1)?;
            let value = (value_start, self.i);
            // Only the root and env are looked into; deeper objects are kept as text.
            let (string, object) = match parsed {
                Parsed::String(s) => (Some(s), None),
                Parsed::Object(o) if depth == 0 => (None, Some(o)),
                Parsed::Object(_) => (None, Some(Obj { open: value_start, close: self.i - 1, members: Vec::new() })),
                Parsed::Other => (None, None),
            };
            members.push(Member { key, key_span, value, string, object });
            self.ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                    self.ws();
                }
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Obj { open, close: self.i - 1, members });
                }
                _ => return self.fail(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://gate:8080/d/0123456789.secret";

    fn roundtrip(original: &[u8], proxy: bool) -> JsonPlan {
        let plan = apply(Some(original), URL, "gate", proxy, None).unwrap();
        assert!(plan.changed());
        let again = apply(Some(&plan.bytes), URL, "gate", proxy, None).unwrap();
        assert!(!again.changed(), "second apply changes nothing");
        assert_eq!(again.bytes, plan.bytes);
        let (back, kept) = undo(&plan.bytes, &plan.undo).unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(String::from_utf8_lossy(&back), String::from_utf8_lossy(original));
        assert_eq!(back, original);
        plan
    }

    fn view(bytes: &[u8]) -> serde_json::Value {
        let b = bytes.strip_prefix(BOM).unwrap_or(bytes);
        serde_json::from_slice(b).unwrap()
    }

    #[test]
    fn absent_file_is_created() {
        let plan = apply(None, URL, "gate", false, None).unwrap();
        assert_eq!(
            String::from_utf8(plan.bytes.clone()).unwrap(),
            format!("{{\n  \"env\": {{\n    \"ANTHROPIC_BASE_URL\": \"{URL}\"\n  }}\n}}\n")
        );
        let (back, kept) = undo(&plan.bytes, &plan.undo).unwrap();
        assert!(kept.is_empty() && is_empty_object(&back));
        let with_proxy = apply(None, URL, "gate", true, None).unwrap();
        assert_eq!(view(&with_proxy.bytes)["env"]["NO_PROXY"], "gate");
        let (back, _) = undo(&with_proxy.bytes, &with_proxy.undo).unwrap();
        assert!(is_empty_object(&back));
    }

    #[test]
    fn lf_crlf_and_bom_survive() {
        let lf = b"{\n  \"model\": \"opus\",\n  \"permissions\": {\"allow\": [\"Bash(ls)\"]}\n}\n".to_vec();
        let plan = roundtrip(&lf, false);
        let text = String::from_utf8(plan.bytes.clone()).unwrap();
        assert!(text.contains("\n  \"env\": {\n    \"ANTHROPIC_BASE_URL\": \""), "{text}");
        assert!(!text.contains('\r'));

        let crlf = String::from_utf8(lf.clone()).unwrap().replace('\n', "\r\n").into_bytes();
        let plan = roundtrip(&crlf, false);
        let text = String::from_utf8(plan.bytes.clone()).unwrap();
        assert!(!text.replace("\r\n", "").contains('\n'), "only CRLF line endings: {text:?}");

        let mut bom = BOM.to_vec();
        bom.extend_from_slice(&crlf);
        let plan = roundtrip(&bom, true);
        assert!(plan.bytes.starts_with(BOM));
        assert_eq!(view(&plan.bytes)["env"]["NO_PROXY"], "gate");
    }

    #[test]
    fn formatting_styles() {
        roundtrip(b"{}", false);
        roundtrip(b"{\"a\":1}", false);
        roundtrip(b"\t{\n\t\"a\": 1\n\t}", false);
        roundtrip(b"{\"env\":{}}", false);
        roundtrip(b"{\n  \"env\": {\"X\": \"1\"},\n  \"b\": 2\n}\n", true);
        // Whitespace inside an empty object is not kept by the member-wise undo; the
        // byte-identical case restores the backup instead.
        for spaced in [&b"{ }\n"[..], b"{\n    \"env\": {\n    }\n}\n"] {
            let plan = apply(Some(spaced), URL, "gate", true, None).unwrap();
            let (back, kept) = undo(&plan.bytes, &plan.undo).unwrap();
            assert!(kept.is_empty());
            assert_eq!(view(&back), view(spaced));
            assert!(back.ends_with(b"}\n"));
        }
        let compact = apply(Some(b"{\"a\":1}"), URL, "gate", false, None).unwrap();
        assert_eq!(
            String::from_utf8(compact.bytes).unwrap(),
            format!("{{\"a\":1,\"env\":{{\"ANTHROPIC_BASE_URL\":\"{URL}\"}}}}")
        );
        let tabs = apply(Some(b"{\n\t\"a\": 1\n}"), URL, "gate", false, None).unwrap();
        assert_eq!(
            String::from_utf8(tabs.bytes).unwrap(),
            format!("{{\n\t\"a\": 1,\n\t\"env\": {{\n\t\t\"ANTHROPIC_BASE_URL\": \"{URL}\"\n\t}}\n}}")
        );
    }

    #[test]
    fn tricky_strings_are_not_structure() {
        let original = r#"{
  "note": "a } brace, a { brace, \"quotes\", // not a comment, /* nor this */",
  "env": {
    "PATHISH": "C:\\Users\\x\\{y}",
    "U": "\u00e9\ud83d\ude00 caf\u00e9 é"
  },
  "nested": {"env": {"ANTHROPIC_BASE_URL": "inner"}, "list": [{"a": "}"}, [], {}]}
}
"#
        .as_bytes();
        let plan = roundtrip(original, false);
        let v = view(&plan.bytes);
        assert_eq!(v["env"]["ANTHROPIC_BASE_URL"], URL);
        assert_eq!(v["nested"]["env"]["ANTHROPIC_BASE_URL"], "inner");
        assert_eq!(v["note"], view(original)["note"]);
    }

    #[test]
    fn existing_value_replaced_and_restored() {
        let original =
            b"{\n  \"env\": {\n    \"ANTHROPIC_BASE_URL\": \"https://old.example\",\n    \"B\": \"x\"\n  }\n}\n";
        let plan = roundtrip(original, false);
        assert_eq!(plan.previous_base_url.as_deref(), Some("https://old.example"));
        assert_eq!(plan.undo.members[0].previous.as_deref(), Some("\"https://old.example\""));
        let non_string = b"{\"env\": {\"ANTHROPIC_BASE_URL\": 42}}";
        let plan = roundtrip(non_string, false);
        assert_eq!(plan.previous_base_url.as_deref(), Some("42"));
    }

    #[test]
    fn no_proxy_appended_or_created() {
        let original = b"{\"env\": {\"HTTPS_PROXY\": \"http://proxy:3128\", \"no_proxy\": \"localhost\"}}";
        let plan = roundtrip(original, false);
        assert!(plan.adds_no_proxy);
        assert_eq!(view(&plan.bytes)["env"]["no_proxy"], "localhost,gate");
        let covered = b"{\"env\": {\"https_proxy\": \"http://p\", \"NO_PROXY\": \".gate,gate\"}}";
        let plan = apply(Some(covered), URL, "gate", false, None).unwrap();
        assert!(!plan.adds_no_proxy);
        let created = roundtrip(b"{\"env\": {\"ALL_PROXY\": \"socks5://p\"}}", false);
        assert_eq!(view(&created.bytes)["env"]["NO_PROXY"], "gate");
        let empty_proxy = apply(Some(b"{\"env\": {\"HTTP_PROXY\": \"\"}}"), URL, "gate", false, None).unwrap();
        assert!(!empty_proxy.adds_no_proxy);
        assert!(apply(Some(b"{\"env\": {\"HTTP_PROXY\": \"p\", \"NO_PROXY\": 1}}"), URL, "gate", false, None).is_err());
    }

    #[test]
    fn a_created_no_proxy_starts_from_the_process_list() {
        let plan = apply(Some(b"{\"a\": 1}"), URL, "gate", true, Some("localhost,.home.arpa")).unwrap();
        assert_eq!(view(&plan.bytes)["env"]["NO_PROXY"], "localhost,.home.arpa,gate");
        let created = apply(None, URL, "gate", true, Some("localhost")).unwrap();
        assert_eq!(view(&created.bytes)["env"]["NO_PROXY"], "localhost,gate");
        // The process list already covers the host: Claude Code inherits it as it is.
        let covered = apply(Some(b"{\"a\": 1}"), URL, "gate", true, Some("localhost,gate")).unwrap();
        assert!(!covered.adds_no_proxy && view(&covered.bytes)["env"].get("NO_PROXY").is_none());
        let created = apply(None, URL, "gate", true, Some("gate")).unwrap();
        assert!(!created.adds_no_proxy && view(&created.bytes)["env"].get("NO_PROXY").is_none());
    }

    #[test]
    fn warnings_are_reported_not_touched() {
        let original = b"{\"env\": {\"ANTHROPIC_API_KEY\": \"sk-secret\", \"CLAUDE_CODE_USE_VERTEX\": \"1\"}}";
        let plan = roundtrip(original, false);
        assert_eq!(plan.warnings, vec!["ANTHROPIC_API_KEY", "CLAUDE_CODE_USE_VERTEX"]);
        assert_eq!(view(&plan.bytes)["env"]["ANTHROPIC_API_KEY"], "sk-secret");
    }

    #[test]
    fn user_edits_after_setup_survive_undo() {
        let original = b"{\n  \"model\": \"opus\"\n}\n";
        let plan = apply(Some(original), URL, "gate", true, None).unwrap();
        let edited = String::from_utf8(plan.bytes.clone())
            .unwrap()
            .replace("\"model\": \"opus\"", "\"model\": \"sonnet\",\n  \"theme\": \"dark\"")
            .replace("\"ANTHROPIC_BASE_URL\"", "\"MY_VAR\": \"mine\",\n    \"ANTHROPIC_BASE_URL\"");
        let (back, kept) = undo(edited.as_bytes(), &plan.undo).unwrap();
        assert!(kept.is_empty());
        let v = view(&back);
        assert_eq!(v["model"], "sonnet");
        assert_eq!(v["theme"], "dark");
        assert_eq!(v["env"], serde_json::json!({"MY_VAR": "mine"}));

        let changed_by_user = String::from_utf8(plan.bytes.clone()).unwrap().replace(URL, "https://mine.example");
        let (back, kept) = undo(changed_by_user.as_bytes(), &plan.undo).unwrap();
        assert_eq!(kept, vec!["ANTHROPIC_BASE_URL".to_owned()]);
        assert_eq!(view(&back)["env"]["ANTHROPIC_BASE_URL"], "https://mine.example");
        assert!(view(&back)["env"].get("NO_PROXY").is_none());
    }

    #[test]
    fn merged_record_keeps_the_first_previous_value() {
        let original = b"{\"env\": {\"ANTHROPIC_BASE_URL\": \"https://first\"}}";
        let first = apply(Some(original), URL, "gate", false, None).unwrap();
        let other = "http://other:8080/d/0123456789.other";
        let second = apply(Some(&first.bytes), other, "other", false, None).unwrap();
        let merged = JsonUndo::merge(&first.undo, &second.undo);
        let (back, kept) = undo(&second.bytes, &merged).unwrap();
        assert!(kept.is_empty());
        assert_eq!(back, original);
    }

    #[test]
    fn merged_record_keeps_a_value_set_between_two_setups() {
        let original = b"{\"env\": {\"ANTHROPIC_BASE_URL\": \"https://first\"}}";
        let first = apply(Some(original), URL, "gate", false, None).unwrap();
        let users = String::from_utf8(first.bytes.clone()).unwrap().replace(URL, "https://mine.example");
        let other = "http://other:8080/d/0123456789.other";
        let second = apply(Some(users.as_bytes()), other, "other", false, None).unwrap();
        let merged = JsonUndo::merge(&first.undo, &second.undo);
        let (back, kept) = undo(&second.bytes, &merged).unwrap();
        assert!(kept.is_empty());
        assert_eq!(String::from_utf8(back).unwrap(), users);
    }

    #[test]
    fn refused_files() {
        for bad in [
            &b"[1, 2]"[..],
            b"\"text\"",
            b"",
            b"{\"env\": \"x\"}",
            b"{\"env\": []}",
            b"{\"env\": {}, \"env\": {}}",
            b"{\"env\": {\"ANTHROPIC_BASE_URL\": \"a\", \"ANTHROPIC_BASE_URL\": \"b\"}}",
            b"{// comment\n\"a\": 1}",
            b"{\"a\": 1,}",
            b"{\"a\": 1} trailing",
            b"{\"a\": \"\xff\"}",
            b"{\"a\": NaN}",
        ] {
            assert!(apply(Some(bad), URL, "gate", false, None).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn inspect_reads_without_changing() {
        let v = inspect(
            b"{\"env\": {\"ANTHROPIC_BASE_URL\": \"u\", \"https_proxy\": \"p\", \"ANTHROPIC_AUTH_TOKEN\": \"t\"}}",
        )
        .unwrap();
        assert_eq!(v.base_url.as_deref(), Some("u"));
        assert!(v.proxy_in_env);
        assert_eq!(v.warnings, vec!["ANTHROPIC_AUTH_TOKEN"]);
        assert_eq!(inspect(b"{}").unwrap(), SettingsView::default());
    }
}
