//! The web UI's string tables (ui/i18n.js), read as text: every language has the same keys,
//! and a string names the same `{placeholders}` in every language.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// One table: its name (`en`, `fr`) and its entries in file order, as (key, string, line).
type Table = (String, Vec<(String, String, usize)>);

/// One table by key: the string and its line.
type Strings = BTreeMap<String, (String, usize)>;

/// Reads a single-quoted JavaScript string at the start of `s`. Returns its value and the
/// rest of `s` after the closing quote.
fn js_string(s: &str) -> Option<(String, &str)> {
    let mut chars = s.strip_prefix('\'')?.char_indices();
    let body = &s[1..];
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '\'' => return Some((out, &body[i + 1..])),
            '\\' => match chars.next()?.1 {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            '\n' | '\r' => return None,
            c => out.push(c),
        }
    }
    None
}

/// Parses one `  'key': 'string',` line.
fn entry(line: &str) -> Option<(String, String)> {
    let (key, rest) = js_string(line.strip_prefix("  ")?)?;
    let (value, rest) = js_string(rest.strip_prefix(": ")?)?;
    (rest == ",").then_some((key, value))
}

/// The tables of the file: each `const <name> = {` line up to the next `};` line. Inside, a line
/// is blank, a `//` comment or one entry; anything else is an error, so that a change of layout
/// cannot leave strings unread.
fn tables(source: &str) -> Result<Vec<Table>, Vec<String>> {
    let mut found = Vec::new();
    let mut errors = Vec::new();
    let mut current: Option<Table> = None;
    for (n, raw) in source.lines().enumerate() {
        let line_no = n + 1;
        let line = raw.trim_end();
        match current.as_mut() {
            None => {
                if let Some(name) = line.strip_prefix("const ").and_then(|l| l.strip_suffix(" = {"))
                    && !name.is_empty()
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    current = Some((name.to_owned(), Vec::new()));
                }
            }
            Some((_, entries)) => {
                if line == "};" {
                    found.push(current.take().expect("a table is open"));
                } else if !line.is_empty() && !line.trim_start().starts_with("//") {
                    match entry(line) {
                        Some((key, value)) => entries.push((key, value, line_no)),
                        None => errors.push(format!("line {line_no}: not a `'key': 'string',` entry")),
                    }
                }
            }
        }
    }
    if let Some((name, _)) = current {
        errors.push(format!("table {name} is never closed by a `}};` line"));
    }
    if errors.is_empty() { Ok(found) } else { Err(errors) }
}

/// The `{name}` placeholders of a string, as `t()` fills them: a name of word characters.
fn placeholders(s: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut rest = s;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) => {
                let name = &after[..close];
                if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    names.insert(name.to_owned());
                    rest = &after[close + 1..];
                } else {
                    rest = after;
                }
            }
            None => break,
        }
    }
    names
}

/// Every problem of the string tables: a key given twice in one table, a key missing from a
/// language, placeholders that differ between languages. Every table is compared with `en`.
fn problems(source: &str) -> Vec<String> {
    let tables = match tables(source) {
        Ok(t) => t,
        Err(errors) => return errors,
    };
    let mut out = Vec::new();
    let mut maps: Vec<(String, Strings)> = Vec::new();
    for (name, entries) in tables {
        let mut map = BTreeMap::new();
        for (key, value, line) in entries {
            if let Some((_, first)) = map.get(&key) {
                out.push(format!("{name}: '{key}' is given twice, lines {first} and {line}"));
            } else {
                map.insert(key, (value, line));
            }
        }
        maps.push((name, map));
    }
    let Some(reference) = maps.iter().position(|(name, _)| name == "en") else {
        out.push("no `en` table".to_owned());
        return out;
    };
    if maps.len() < 2 {
        out.push("only one language table".to_owned());
    }
    let (ref_name, ref_map) = &maps[reference];
    for (name, map) in maps.iter().filter(|(name, _)| name != ref_name) {
        for (key, (value, line)) in ref_map {
            match map.get(key) {
                None => out.push(format!("'{key}' is in {ref_name} (line {line}) but not in {name}")),
                Some((other, other_line)) => {
                    let (a, b) = (placeholders(value), placeholders(other));
                    if a != b {
                        out.push(format!(
                            "'{key}': {ref_name} (line {line}) has placeholders {a:?}, {name} (line {other_line}) has {b:?}"
                        ));
                    }
                }
            }
        }
        for (key, (_, line)) in map {
            if !ref_map.contains_key(key) {
                out.push(format!("'{key}' is in {name} (line {line}) but not in {ref_name}"));
            }
        }
    }
    out
}

#[test]
fn every_language_has_the_same_strings_and_placeholders() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui").join("i18n.js");
    let source = std::fs::read_to_string(&path).expect("ui/i18n.js is readable");
    let tables = tables(&source).expect("ui/i18n.js parses");
    let names: Vec<&str> = tables.iter().map(|(name, _)| name.as_str()).collect();
    assert!(names.contains(&"en") && names.contains(&"fr"), "the string tables of ui/i18n.js: {names:?}");
    assert!(tables.iter().all(|(_, entries)| entries.len() > 100), "every table holds the UI's strings");
    let found = problems(&source);
    assert!(found.is_empty(), "ui/i18n.js:\n{}", found.join("\n"));
}

/// Every reason the pool gives for a selection, as the admin API names it.
fn every_reason() -> Vec<pg_core::pool::SelectReason> {
    use pg_core::pool::SelectReason as R;
    let all = [
        R::SessionAffinity,
        R::Current,
        R::Rotated,
        R::Spread,
        R::LastResort,
        R::RoundRobin,
        R::Adaptive,
        R::Discover,
        R::SiblingBucket,
        R::PaidFallback,
        R::ModelRoute,
        R::Rebalanced,
    ];
    // A reason added to the enum fails to compile here until it is listed above.
    for r in all {
        match r {
            R::SessionAffinity
            | R::Current
            | R::Rotated
            | R::Spread
            | R::LastResort
            | R::RoundRobin
            | R::Adaptive
            | R::Discover
            | R::SiblingBucket
            | R::PaidFallback
            | R::ModelRoute
            | R::Rebalanced => {}
        }
    }
    all.to_vec()
}

#[test]
fn every_selection_reason_has_a_label_and_a_help_in_every_language() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui").join("i18n.js");
    let source = std::fs::read_to_string(&path).expect("ui/i18n.js is readable");
    let tables = tables(&source).expect("ui/i18n.js parses");
    for reason in every_reason() {
        let name = serde_json::to_value(reason).unwrap().as_str().unwrap().to_owned();
        for (lang, entries) in tables.iter().filter(|(lang, _)| ["en", "fr"].contains(&lang.as_str())) {
            let keys: BTreeSet<&str> = entries.iter().map(|(k, _, _)| k.as_str()).collect();
            for key in [format!("reason.{name}"), format!("reason.{name}.help")] {
                assert!(keys.contains(key.as_str()), "'{key}' is missing from the {lang} table");
            }
        }
    }
}

#[test]
fn the_language_lookups_take_only_the_tables_own_keys() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui").join("i18n.js");
    let source = std::fs::read_to_string(&path).expect("ui/i18n.js is readable");
    // `in` also finds what every object inherits (`constructor`, `toString`): a language or
    // a key is looked up with Object.hasOwn.
    for (n, line) in source.lines().enumerate() {
        let code = line.trim_start();
        if code.starts_with("//") || code.starts_with('\'') {
            continue;
        }
        for table in ["TABLES", "TYPESET", "INTL_DEFAULT"] {
            assert!(!code.contains(&format!(" in {table}")), "ui/i18n.js line {}: {line}", n + 1);
        }
    }
    assert!(source.contains("Object.hasOwn(TABLES"), "the language check");
}

#[test]
fn the_check_finds_missing_keys_differing_placeholders_and_odd_lines() {
    let good = "const en = {\n  // A comment.\n  'a': 'One {n}',\n\n  'b': 'It\\'s {x} and {y}',\n};\n\
                const fr = {\n  'a': 'Un {n}',\n  'b': '{y} et {x}',\n};\n";
    assert_eq!(problems(good), Vec::<String>::new());

    let missing = "const en = {\n  'a': 'A',\n  'b': 'B',\n};\nconst fr = {\n  'a': 'A',\n  'c': 'C',\n};\n";
    let found = problems(missing);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].contains("'b' is in en") && found[0].contains("not in fr"), "{found:?}");
    assert!(found[1].contains("'c' is in fr") && found[1].contains("not in en"), "{found:?}");

    let placeholder = "const en = {\n  'a': 'In {left}',\n};\nconst fr = {\n  'a': 'Dans {reste}',\n};\n";
    let found = problems(placeholder);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("'a'") && found[0].contains("left") && found[0].contains("reste"), "{found:?}");

    let dropped = "const en = {\n  'a': '{n} items',\n};\nconst fr = {\n  'a': 'des éléments',\n};\n";
    assert_eq!(problems(dropped).len(), 1);

    let twice = "const en = {\n  'a': 'A',\n  'a': 'B',\n};\nconst fr = {\n  'a': 'A',\n};\n";
    let found = problems(twice);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("given twice"), "{found:?}");

    let odd = "const en = {\n  'a': 'A',\n  'b': \"B\",\n};\nconst fr = {\n  'a': 'A',\n};\n";
    let found = problems(odd);
    assert_eq!(found, ["line 3: not a `'key': 'string',` entry"]);

    let unclosed = "const en = {\n  'a': 'A',\n";
    assert_eq!(problems(unclosed), ["table en is never closed by a `};` line"]);
}

#[test]
fn placeholders_are_names_in_braces() {
    let names = |s: &str| placeholders(s).into_iter().collect::<Vec<_>>();
    assert_eq!(names("{a} and {b_2} and {a}"), ["a", "b_2"]);
    assert_eq!(names("no {braces here} or { } or {}"), Vec::<String>::new());
    assert_eq!(names("{{x}}"), ["x"]);
}
