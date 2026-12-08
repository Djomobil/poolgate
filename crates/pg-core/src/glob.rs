//! Model patterns: `*` matches any run of characters, `/` and the empty run included;
//! every other character matches itself, case-sensitively.

/// Longest pattern accepted.
pub const MAX_GLOB_LEN: usize = 128;

/// Whether `pattern` is 1 to 128 printable ASCII characters.
pub fn valid_glob(pattern: &str) -> bool {
    (1..=MAX_GLOB_LEN).contains(&pattern.len()) && pattern.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Whether `text` as a whole matches `pattern`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    // The last `*` seen and the text position its run currently ends at.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, ti));
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&b| b == b'*')
}

/// Whether any of `patterns` matches `text`.
pub fn any_match(patterns: &[String], text: &str) -> bool {
    patterns.iter().any(|p| glob_match(p, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stars_slashes_and_anchoring() {
        assert!(glob_match("*", ""));
        assert!(glob_match("*", "anthropic/claude-sonnet-5"));
        assert!(glob_match("claude-*", "claude-"));
        assert!(glob_match("claude-*", "claude-opus-5-5"));
        assert!(!glob_match("claude-*", "xclaude-opus"));
        assert!(glob_match("*/*", "anthropic/claude-sonnet-5"));
        assert!(!glob_match("*/*", "claude-sonnet-5"));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(!glob_match("a*b*c", "aXXbYYcd"));
        assert!(glob_match("**", "x"));
        assert!(glob_match("exact", "exact"));
        assert!(!glob_match("exact", "exactly"));
        assert!(!glob_match("Claude-*", "claude-opus"));
        assert!(!glob_match("", "x"));
        assert!(glob_match("", ""));
    }

    #[test]
    fn pattern_shape() {
        assert!(valid_glob("claude-*"));
        assert!(valid_glob(&"x".repeat(MAX_GLOB_LEN)));
        assert!(!valid_glob(&"x".repeat(MAX_GLOB_LEN + 1)));
        assert!(!valid_glob(""));
        assert!(!valid_glob("tab\there"));
        assert!(!valid_glob("é*"));
    }
}
