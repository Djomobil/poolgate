//! The warning written when a Codex inference answer relayed with status 200 ended and no
//! token usage could be read from it. It describes the form of the answer (content type,
//! content encoding, how it was read, the types of its last events) and never its content,
//! at most once per `WARN_EVERY_SECS`.

use std::sync::atomic::{AtomicI64, Ordering};

/// Shortest time between two warnings.
pub(crate) const WARN_EVERY_SECS: i64 = 60;
/// Longest header value a warning shows.
const MAX_HEADER_LABEL_CHARS: usize = 64;

/// Lets one warning through per `WARN_EVERY_SECS`, whatever the number of answers.
#[derive(Debug)]
pub(crate) struct WarnGate {
    /// Unix second of the last warning let through; `i64::MIN` before the first.
    last: AtomicI64,
}

impl Default for WarnGate {
    fn default() -> Self {
        Self { last: AtomicI64::new(i64::MIN) }
    }
}

impl WarnGate {
    /// Whether a warning may be written at `now` (unix seconds); when it may, `now` is
    /// taken as the time of the last one. A `now` earlier than the last warning (the clock
    /// was set back) lets the warning through.
    pub(crate) fn allow(&self, now: i64) -> bool {
        let mut last = self.last.load(Ordering::Acquire);
        loop {
            if last != i64::MIN && now >= last && now.saturating_sub(last) < WARN_EVERY_SECS {
                return false;
            }
            match self.last.compare_exchange_weak(last, now, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(seen) => last = seen,
            }
        }
    }
}

/// A header value as a warning may show it: letters, digits, spaces and `/;=.,_+-` kept,
/// at most `MAX_HEADER_LABEL_CHARS` characters, `-` when absent or empty.
pub(crate) fn header_label(value: Option<&str>) -> String {
    let label: String = value
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '/' | ';' | '=' | '.' | ',' | '_' | '+' | '-'))
        .take(MAX_HEADER_LABEL_CHARS)
        .collect();
    let label = label.trim();
    if label.is_empty() { "-".to_owned() } else { label.to_owned() }
}

/// What is known of an answer whose usage was not found, content left out.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UsageMiss {
    pub path: String,
    /// `header_label` of the answer's `content-type`.
    pub content_type: String,
    /// `header_label` of the answer's `content-encoding`.
    pub content_encoding: String,
    /// How the body was read: `sse`, `json`, `json_too_large`, `undecided` or `none`.
    pub reader: &'static str,
    pub bytes: u64,
    /// Server-sent events with data, and those whose data was not JSON.
    pub events: u64,
    pub unparsed_events: u64,
    /// The types of the last few events, oldest first, already reduced by
    /// `pg_core::sse::event_kind_label`.
    pub last_event_types: Vec<String>,
    /// A terminal Responses event went past.
    pub terminal_event: bool,
    /// The stream ended inside an event not closed by a blank line.
    pub pending_event: bool,
    /// How the answer ended: `end`, `upstream stream broke` or `client disconnected`.
    pub ended: &'static str,
}

impl UsageMiss {
    /// Writes the warning when `gate` lets it through at `now`.
    pub(crate) fn warn(&self, gate: &WarnGate, now: i64) {
        if !gate.allow(now) {
            return;
        }
        let types = if self.last_event_types.is_empty() { "-".to_owned() } else { self.last_event_types.join(",") };
        tracing::warn!(
            path = %self.path,
            content_type = %self.content_type,
            content_encoding = %self.content_encoding,
            reader = self.reader,
            bytes = self.bytes,
            events = self.events,
            unparsed_events = self.unparsed_events,
            last_event_types = %types,
            terminal_event = self.terminal_event,
            pending_event = self.pending_event,
            ended = self.ended,
            "a codex answer served with status 200 carried no token usage poolgate could read; its ledger row \
             counts 0 tokens (at most one such line per minute)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_warning_per_minute_at_most() {
        let gate = WarnGate::default();
        assert!(gate.allow(1_000));
        assert!(!gate.allow(1_000));
        assert!(!gate.allow(1_059));
        assert!(gate.allow(1_060));
        assert!(gate.allow(1_000), "a clock set back lets the warning through");
        assert!(!gate.allow(1_059), "and counts from its new time");
        assert!(gate.allow(1_200));
        let fresh = WarnGate::default();
        assert!(fresh.allow(i64::MIN + 1));
        assert!(!fresh.allow(i64::MIN + 2));
        assert!(fresh.allow(i64::MAX));
    }

    #[test]
    fn header_labels_keep_only_plain_characters() {
        assert_eq!(header_label(Some("text/event-stream; charset=utf-8")), "text/event-stream; charset=utf-8");
        assert_eq!(header_label(Some("zstd")), "zstd");
        assert_eq!(header_label(Some("gzip, br")), "gzip, br");
        assert_eq!(header_label(Some("a\r\nb<c>\"d\u{e9}")), "abcd");
        assert_eq!(header_label(Some("  ")), "-");
        assert_eq!(header_label(None), "-");
        assert_eq!(header_label(Some(&"x".repeat(500))).len(), MAX_HEADER_LABEL_CHARS);
    }
}
