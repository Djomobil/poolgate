//! The opt-in body rewrites of an API-key account: `model_map` on the top-level `model`,
//! then `strip_request_fields`. Both edit the bytes in place, so every byte outside the
//! edited members (key order, spacing, escapes, number forms) reaches the upstream as the
//! client sent it.

use std::collections::BTreeMap;
use std::ops::Range;

use bytes::Bytes;

/// One member of the top-level object.
struct Member {
    key: String,
    /// From the key's opening quote.
    start: usize,
    value: Range<usize>,
}

/// `original` with the top-level `model` mapped through `model_map` when it is a key of the
/// map, and the top-level members named in `strip` removed. The original bytes come back
/// untouched when there is nothing to change or the body is not a JSON object.
pub(crate) fn api_key_body(original: &Bytes, model_map: &BTreeMap<String, String>, strip: &[String]) -> Bytes {
    if model_map.is_empty() && strip.is_empty() {
        return original.clone();
    }
    if serde_json::from_slice::<serde::de::IgnoredAny>(original).is_err() {
        return original.clone();
    }
    let Some(members) = top_level_members(original) else {
        return original.clone();
    };
    let removed: Vec<bool> = members.iter().map(|m| strip.contains(&m.key)).collect();
    let mut edits: Vec<(Range<usize>, Vec<u8>)> = Vec::new();
    let last_kept = removed.iter().rposition(|r| !r);
    for (i, m) in members.iter().enumerate() {
        if removed[i] {
            // A member followed by a kept one goes with everything up to the next key; the
            // trailing run of removed members goes with the comma after the last kept value.
            match last_kept {
                Some(k) if i < k => edits.push((m.start..members[i + 1].start, Vec::new())),
                _ => {}
            }
            continue;
        }
        if m.key != "model" {
            continue;
        }
        let Ok(model) = serde_json::from_slice::<String>(&original[m.value.clone()]) else {
            continue;
        };
        if let Some(mapped) = model_map.get(&model)
            && let Ok(text) = serde_json::to_vec(mapped)
        {
            edits.push((m.value.clone(), text));
        }
    }
    if let Some(last) = members.last()
        && removed.last() == Some(&true)
    {
        let from = match last_kept {
            Some(k) => members[k].value.end,
            None => members[0].start,
        };
        edits.push((from..last.value.end, Vec::new()));
    }
    if edits.is_empty() {
        return original.clone();
    }
    edits.sort_by_key(|(r, _)| r.start);
    let mut out = Vec::with_capacity(original.len());
    let mut at = 0;
    for (range, replacement) in edits {
        out.extend_from_slice(&original[at..range.start]);
        out.extend_from_slice(&replacement);
        at = range.end;
    }
    out.extend_from_slice(&original[at..]);
    Bytes::from(out)
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while b.get(i).is_some_and(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r')) {
        i += 1;
    }
    i
}

/// The index after the string starting at `i`.
fn skip_string(b: &[u8], mut i: usize) -> Option<usize> {
    if b.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    loop {
        match b.get(i)? {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
}

/// The index after the value starting at `i`.
fn skip_value(b: &[u8], mut i: usize) -> Option<usize> {
    match b.get(i)? {
        b'"' => skip_string(b, i),
        b'{' | b'[' => {
            let mut depth = 0usize;
            loop {
                match b.get(i)? {
                    b'"' => {
                        i = skip_string(b, i)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i + 1);
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        _ => {
            while b.get(i).is_some_and(|c| !matches!(c, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')) {
                i += 1;
            }
            Some(i)
        }
    }
}

/// The members of a body that is one valid JSON object, or `None` for any other value.
fn top_level_members(b: &[u8]) -> Option<Vec<Member>> {
    let mut i = skip_ws(b, 0);
    if b.get(i) != Some(&b'{') {
        return None;
    }
    i = skip_ws(b, i + 1);
    let mut members = Vec::new();
    if b.get(i) == Some(&b'}') {
        return Some(members);
    }
    loop {
        let start = i;
        let key_end = skip_string(b, i)?;
        let key: String = serde_json::from_slice(&b[start..key_end]).ok()?;
        i = skip_ws(b, key_end);
        if b.get(i) != Some(&b':') {
            return None;
        }
        let value_start = skip_ws(b, i + 1);
        let value_end = skip_value(b, value_start)?;
        members.push(Member { key, start, value: value_start..value_end });
        i = skip_ws(b, value_end);
        match b.get(i)? {
            b',' => i = skip_ws(b, i + 1),
            b'}' => return Some(members),
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned())).collect()
    }

    fn strip(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    fn run(body: &str, m: &[(&str, &str)], s: &[&str]) -> String {
        let out = api_key_body(&Bytes::from(body.to_owned()), &map(m), &strip(s));
        String::from_utf8(out.to_vec()).unwrap()
    }

    #[test]
    fn nothing_to_do_keeps_the_exact_bytes() {
        let body = "{ \"model\" : \"claude-x\",\"z\":1.50e0, \"a\":\"\\u00e9\" }";
        assert_eq!(run(body, &[], &[]), body);
        assert_eq!(run(body, &[("other", "x")], &["absent"]), body);
        for not_object in ["not json", "[1,2]", "\"model\"", "{\"model\":\"a\"", ""] {
            assert_eq!(run(not_object, &[("a", "b")], &["metadata"]), not_object);
        }
        assert_eq!(run("{\"model\":7}", &[("7", "b")], &[]), "{\"model\":7}");
    }

    #[test]
    fn the_model_is_mapped_in_place() {
        let body = "{\"z\":1.50e0,  \"model\" :\"claude-sonnet-5\", \"a\":\"\\u00e9\"}";
        assert_eq!(
            run(body, &[("claude-sonnet-5", "anthropic/claude-sonnet-5")], &[]),
            "{\"z\":1.50e0,  \"model\" :\"anthropic/claude-sonnet-5\", \"a\":\"\\u00e9\"}"
        );
        assert_eq!(run("{\"mo\\u0064el\":\"m\"}", &[("m", "n\"q")], &[]), "{\"mo\\u0064el\":\"n\\\"q\"}");
        assert_eq!(run("{\"messages\":[{\"model\":\"m\"}]}", &[("m", "n")], &[]), "{\"messages\":[{\"model\":\"m\"}]}");
    }

    #[test]
    fn stripped_members_leave_valid_json_and_every_other_byte() {
        let cases = [
            ("{\"metadata\":{\"user_id\":\"u\"},\"model\":\"m\"}", "{\"model\":\"m\"}"),
            ("{\"model\":\"m\", \"metadata\" : {\"a\":[1,\"}\"]}}", "{\"model\":\"m\"}"),
            ("{\"a\":1,\"metadata\":{},\"b\":2}", "{\"a\":1,\"b\":2}"),
            ("{\"metadata\":{}}", "{}"),
            ("{ \"metadata\":{} , \"metadata\":null }", "{  }"),
            ("{\"a\":1,\"metadata\":{},\"x\":true}", "{\"a\":1}"),
            ("{\"metadata\":1,\"a\":1,\"x\":2}", "{\"a\":1}"),
            ("{}", "{}"),
        ];
        for (body, want) in cases {
            let got = run(body, &[], &["metadata", "x"]);
            assert_eq!(got, want, "{body}");
            serde_json::from_str::<Value>(&got).unwrap();
        }
    }

    #[test]
    fn a_pretty_printed_body_keeps_its_layout() {
        let body = "{\r\n  \"model\": \"claude-sonnet-5\",\r\n  \"metadata\": {\r\n    \"user_id\": \"x\"\r\n  },\r\n  \"stream\": true\r\n}\r\n";
        let got = run(body, &[("claude-sonnet-5", "anthropic/claude-sonnet-5")], &["metadata"]);
        assert_eq!(got, "{\r\n  \"model\": \"anthropic/claude-sonnet-5\",\r\n  \"stream\": true\r\n}\r\n");
        let v: Value = serde_json::from_str(&got).unwrap();
        assert_eq!(v, json!({"model": "anthropic/claude-sonnet-5", "stream": true}));
    }
}
