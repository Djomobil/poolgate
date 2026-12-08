//! Reading and patching a Messages API request body without re-serializing it.

use serde::Deserialize;
use serde_json::Value;

/// What routing needs from a request body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestInfo {
    pub model: Option<String>,
    pub stream: bool,
    /// Session id carried by `metadata.user_id`, when it has one.
    pub session_id: Option<String>,
    /// Account uuid carried by `metadata.user_id`, when it has one.
    pub account_uuid: Option<String>,
}

#[derive(Deserialize)]
struct Peek {
    #[serde(default)]
    model: Option<Value>,
    #[serde(default)]
    stream: Option<Value>,
    #[serde(default)]
    metadata: Option<Value>,
}

/// Never fails: a body that is not JSON, or lacks a field, gives empty fields.
pub fn peek_request(body: &[u8]) -> RequestInfo {
    let Ok(peek) = serde_json::from_slice::<Peek>(body) else { return RequestInfo::default() };
    let model = peek.model.as_ref().and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_string);
    let stream = peek.stream.as_ref().and_then(Value::as_bool).unwrap_or(false);
    let user_id = peek.metadata.as_ref().and_then(|m| m.get("user_id")).and_then(Value::as_str);
    let (session_id, account_uuid) = user_id.map(parse_user_id).unwrap_or_default();
    RequestInfo { model, stream, session_id, account_uuid }
}

/// `user_id` is either a JSON object in a string (`{"device_id":..,"account_uuid":..,
/// "session_id":..}`) or the older `user_<hash>_account_<uuid>_session_<uuid>` form.
fn parse_user_id(user_id: &str) -> (Option<String>, Option<String>) {
    let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_string());
    if let Ok(Value::Object(inner)) = serde_json::from_str::<Value>(user_id) {
        let field = |k: &str| inner.get(k).and_then(Value::as_str).and_then(non_empty);
        return (field("session_id"), field("account_uuid"));
    }
    let session = user_id.split_once("_session_").and_then(|(_, s)| non_empty(s));
    let account = user_id
        .split_once("_account_")
        .map(|(_, rest)| rest.split_once("_session_").map_or(rest, |(a, _)| a))
        .and_then(non_empty);
    (session, account)
}

const UUID_LEN: usize = 36;

/// Returns the body with the account uuid inside `metadata.user_id` replaced by
/// `account_uuid`, every other byte untouched. `None` when the body carries no account
/// uuid there (or an empty one): the caller forwards the original bytes.
pub fn rewrite_account_uuid(body: &[u8], account_uuid: &str) -> Option<Vec<u8>> {
    AccountUuidSlot::find(body)?.rewrite(body, account_uuid)
}

/// Where the account uuid of `metadata.user_id` sits in one body. Found once per request,
/// then applied for each account tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountUuidSlot {
    at: usize,
}

impl AccountUuidSlot {
    /// `None` when the body carries no 36-byte account uuid in top-level `metadata.user_id`.
    pub fn find(body: &[u8]) -> Option<Self> {
        const PREFIX: &[u8] = br#"account_uuid\":\""#;
        const CLOSE: &[u8] = br#"\""#;
        let (start, end) = user_id_span(body)?;
        let value = &body[start..end];
        let at = find(value, PREFIX)? + PREFIX.len();
        let old = value.get(at..at + UUID_LEN)?;
        if old.iter().any(|b| *b == b'\\' || *b == b'"')
            || value.get(at + UUID_LEN..at + UUID_LEN + CLOSE.len())? != CLOSE
        {
            return None;
        }
        Some(Self { at: start + at })
    }

    /// The body with `account_uuid` in the slot; `None` when `account_uuid` is not a
    /// 36-character uuid or `body` is not the one the slot was found in.
    pub fn rewrite(&self, body: &[u8], account_uuid: &str) -> Option<Vec<u8>> {
        let new = account_uuid.as_bytes();
        if new.len() != UUID_LEN || !new.iter().all(|b| b.is_ascii_hexdigit() || *b == b'-') {
            return None;
        }
        body.get(self.at..self.at + UUID_LEN)?;
        let mut out = body.to_vec();
        out[self.at..self.at + UUID_LEN].copy_from_slice(new);
        Some(out)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// One of the two outer levels of the body, the only ones the scan keeps track of.
#[derive(Clone, Copy, Default)]
struct Level {
    object: bool,
    awaiting_key: bool,
    /// Byte range of the last key read in this object.
    key: Option<(usize, usize)>,
}

/// Byte range (inside the quotes) of the string value of top-level `metadata.user_id`.
/// Keys are compared on their raw bytes, without decoding escapes. One pass, constant
/// memory: deeper levels only move the depth count.
fn user_id_span(body: &[u8]) -> Option<(usize, usize)> {
    let key_is = |key: Option<(usize, usize)>, name: &[u8]| key.is_some_and(|(s, e)| &body[s..e] == name);
    let mut depth = 0usize;
    let mut levels = [Level::default(); 2];
    // Whether the level-2 container is the value of the top-level `metadata` key.
    let mut in_metadata = false;
    let mut i = 0;
    while i < body.len() {
        let b = body[i];
        match b {
            b'{' | b'[' => {
                depth += 1;
                let object = b == b'{';
                if depth == 2 {
                    in_metadata = levels[0].object && key_is(levels[0].key, b"metadata");
                }
                if let Some(level) = depth.checked_sub(1).and_then(|d| levels.get_mut(d)) {
                    *level = Level { object, awaiting_key: object, key: None };
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            b':' => {
                if let Some(level) = depth.checked_sub(1).and_then(|d| levels.get_mut(d)) {
                    level.awaiting_key = false;
                }
            }
            b',' => {
                if let Some(level) = depth.checked_sub(1).and_then(|d| levels.get_mut(d))
                    && level.object
                {
                    level.awaiting_key = true;
                }
            }
            b'"' => {
                let start = i + 1;
                let end = string_end(body, start)?;
                i = end;
                if let Some(level) = depth.checked_sub(1).and_then(|d| levels.get_mut(d))
                    && level.object
                {
                    if level.awaiting_key {
                        level.key = Some((start, end));
                    } else if depth == 2 && in_metadata && key_is(level.key, b"user_id") {
                        return Some((start, end));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Index of the closing quote of a string whose content starts at `start`.
fn string_end(body: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i < body.len() {
        match body[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "11111111-2222-3333-4444-555555555555";
    const NEW: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    const SESSION: &str = "9b2f6a2e-3c1d-4f5e-8a7b-0c1d2e3f4a5b";

    fn user_id(account: &str) -> String {
        serde_json::json!({"device_id": "dev123", "account_uuid": account, "session_id": SESSION}).to_string()
    }

    fn body_with(user_id: &str, user_text: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "model": "claude-opus-5-5",
            "max_tokens": 32000,
            "stream": true,
            "system": [{"type": "text", "text": "You are Claude Code."}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": user_text}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {"metadata": {"user_id": user_id}}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": format!("account_uuid\":\"{OLD}\"")}]}
            ],
            "metadata": {"user_id": user_id},
            "tools": []
        }))
        .unwrap()
    }

    fn diff_positions(a: &[u8], b: &[u8]) -> Vec<usize> {
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).enumerate().filter(|(_, (x, y))| x != y).map(|(i, _)| i).collect()
    }

    #[test]
    fn peek_reads_fields() {
        let body = body_with(&user_id(OLD), "hello");
        let info = peek_request(&body);
        assert_eq!(info.model.as_deref(), Some("claude-opus-5-5"));
        assert!(info.stream);
        assert_eq!(info.session_id.as_deref(), Some(SESSION));
        assert_eq!(info.account_uuid.as_deref(), Some(OLD));
    }

    #[test]
    fn peek_never_fails() {
        for body in [
            &b""[..],
            b"not json",
            b"[1,2]",
            b"{\"model\":5,\"stream\":\"yes\",\"metadata\":\"x\"}",
            b"{\"metadata\":{\"user_id\":42}}",
            b"{\"metadata\":{\"user_id\":\"{\\\"account_uuid\\\":\\\"\\\"}\"}}",
        ] {
            let info = peek_request(body);
            assert_eq!(info, RequestInfo::default(), "{:?}", String::from_utf8_lossy(body));
        }
        let info = peek_request(b"{\"model\":\"m\",\"stream\":false,\"metadata\":{\"user_id\":\"plain\"}}");
        assert_eq!(info.model.as_deref(), Some("m"));
        assert_eq!(info.session_id, None);
        assert_eq!(info.account_uuid, None);
    }

    #[test]
    fn peek_reads_legacy_user_id() {
        let uid = format!("user_abcdef_account_{OLD}_session_{SESSION}");
        let body = serde_json::to_vec(&serde_json::json!({"model": "x", "metadata": {"user_id": uid}})).unwrap();
        let info = peek_request(&body);
        assert_eq!(info.account_uuid.as_deref(), Some(OLD));
        assert_eq!(info.session_id.as_deref(), Some(SESSION));
    }

    #[test]
    fn rewrite_realistic_body() {
        let body = body_with(&user_id(OLD), "hello");
        let out = rewrite_account_uuid(&body, NEW).expect("rewritten");
        let diffs = diff_positions(&body, &out);
        assert!(!diffs.is_empty() && diffs.len() <= 36);
        let info = peek_request(&out);
        assert_eq!(info.account_uuid.as_deref(), Some(NEW));
        assert_eq!(info.session_id.as_deref(), Some(SESSION));
        let text = String::from_utf8(out).unwrap();
        // The tool_use input and the tool_result keep the old uuid.
        assert_eq!(text.matches(OLD).count(), 2);
    }

    #[test]
    fn rewrite_ignores_decoy_in_user_message() {
        let decoy = format!("{{\"account_uuid\":\"{OLD}\"}} and account_uuid\\\":\\\"{OLD}\\\"");
        let body = body_with(&user_id(OLD), &decoy);
        let out = rewrite_account_uuid(&body, NEW).expect("rewritten");
        let text = String::from_utf8(out.clone()).unwrap();
        let start = text.rfind("\"metadata\":{\"user_id\"").unwrap();
        let diffs = diff_positions(&body, &out);
        assert!(diffs.iter().all(|&p| p > start), "only the top-level metadata changes");
        assert_eq!(peek_request(&out).account_uuid.as_deref(), Some(NEW));

        // Metadata placed before the messages: the decoy after it is untouched too.
        let mut v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let meta = v.as_object_mut().unwrap().remove("metadata").unwrap();
        let reordered = format!("{{\"metadata\":{meta},\"rest\":{v}}}");
        let out = rewrite_account_uuid(reordered.as_bytes(), NEW).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert_eq!(s.matches(NEW).count(), 1);
        assert_eq!(s.matches(OLD).count(), reordered.matches(OLD).count() - 1);
    }

    #[test]
    fn rewrite_pretty_printed() {
        let v: serde_json::Value = serde_json::from_slice(&body_with(&user_id(OLD), "hi")).unwrap();
        let body = serde_json::to_vec_pretty(&v).unwrap();
        let out = rewrite_account_uuid(&body, NEW).unwrap();
        assert_eq!(peek_request(&out).account_uuid.as_deref(), Some(NEW));
    }

    #[test]
    fn rewrite_none_cases() {
        let good = body_with(&user_id(OLD), "hi");
        let empty = body_with(&user_id(""), "hi");
        let short = body_with(&user_id("1234"), "hi");
        let no_uuid = body_with(&serde_json::json!({"session_id": SESSION}).to_string(), "hi");
        let nested_only = serde_json::to_vec(&serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "x"}],
            "other": {"metadata": {"user_id": user_id(OLD)}}
        }))
        .unwrap();
        let cases: &[(&str, &[u8], &str)] = &[
            ("no metadata", b"{\"model\":\"m\",\"messages\":[]}", NEW),
            ("not json", b"garbage", NEW),
            ("empty body", b"", NEW),
            ("empty stored uuid", &empty, NEW),
            ("short stored uuid", &short, NEW),
            ("no account_uuid in user_id", &no_uuid, NEW),
            ("metadata not top-level", &nested_only, NEW),
            ("new uuid too short", &good, "abc"),
            ("new uuid empty", &good, ""),
            ("new uuid too long", &good, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeeee"),
            ("new uuid with quote", &good, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeee\""),
        ];
        for (label, body, uuid) in cases {
            assert_eq!(rewrite_account_uuid(body, uuid), None, "{label}");
        }
    }

    #[test]
    fn hostile_bodies_scan_in_linear_time() {
        // A long key followed by many empty arrays: any work per bracket that grows with
        // the key length makes this quadratic.
        let mut body = Vec::with_capacity(3 << 20);
        body.extend_from_slice(b"{\"");
        body.extend(std::iter::repeat_n(b'k', 2 << 20));
        body.extend_from_slice(b"\":");
        for _ in 0..16_384 {
            body.extend_from_slice(b"[]");
        }
        // Deep nesting with no end.
        let deep = vec![b'['; 8 << 20];
        let started = std::time::Instant::now();
        assert_eq!(rewrite_account_uuid(&body, NEW), None);
        assert_eq!(rewrite_account_uuid(&deep, NEW), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(3), "{:?}", started.elapsed());
    }

    #[test]
    fn rewrite_after_deep_nesting_and_brackets_in_strings() {
        let mut v: serde_json::Value =
            serde_json::from_slice(&body_with(&user_id(OLD), "[[{{ \"quoted\" ]]}}")).unwrap();
        let mut deep = serde_json::json!("leaf");
        for _ in 0..100 {
            deep = serde_json::json!({"metadata": [deep]});
        }
        v["messages"][0]["content"][0]["deep"] = deep;
        let text = serde_json::to_string(&v).unwrap();
        // Messages before metadata, so the scan crosses the deep part first.
        let meta = v.as_object_mut().unwrap().remove("metadata").unwrap();
        let reordered = format!("{{\"rest\":{v},\"metadata\":{meta}}}");
        for body in [text.as_bytes(), reordered.as_bytes()] {
            let out = rewrite_account_uuid(body, NEW).expect("rewritten");
            assert_eq!(peek_request(&out).account_uuid.as_deref(), Some(NEW));
            assert_eq!(
                diff_positions(body, &out).len(),
                36 - OLD.chars().zip(NEW.chars()).filter(|(a, b)| a == b).count()
            );
        }
    }

    #[test]
    fn slot_found_once_serves_every_account() {
        let body = body_with(&user_id(OLD), "hi");
        let slot = AccountUuidSlot::find(&body).expect("slot");
        let other = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
        assert_eq!(peek_request(&slot.rewrite(&body, NEW).unwrap()).account_uuid.as_deref(), Some(NEW));
        assert_eq!(peek_request(&slot.rewrite(&body, other).unwrap()).account_uuid.as_deref(), Some(other));
        assert_eq!(slot.rewrite(&body, "short"), None);
        assert_eq!(slot.rewrite(b"tiny", NEW), None);
    }
}
