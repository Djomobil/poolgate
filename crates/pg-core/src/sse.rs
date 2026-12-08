//! Reading token usage out of a Messages API or Responses API answer as it streams past.

use serde_json::Value;

use crate::model::Usage;

/// Largest pending event of a Messages stream.
const MAX_PENDING: usize = 1 << 20;

/// Largest pending event of a Responses stream. Its terminal event carries the whole
/// response, output included, so it is kept up to this size.
const MAX_RESPONSES_PENDING: usize = 16 << 20;

/// Largest pending event of a Responses stream. Its terminal event carries the whole
/// response, output included, so it is kept up to this size; a non-streamed Responses body
/// is read up to the same size.
pub const MAX_RESPONSES_EVENT_BYTES: usize = MAX_RESPONSES_PENDING;

/// How many event types an SSE tap remembers for diagnostics.
pub const RECENT_KINDS: usize = 5;
/// Longest event type an SSE tap remembers.
const MAX_KIND_CHARS: usize = 48;

/// What an SSE tap does with each complete event.
pub trait SseSink: Default {
    /// Largest pending event (partial line plus data gathered so far) kept in memory.
    const MAX_PENDING: usize;
    /// One event whose data parsed as JSON; `kind` is its `type`, else its `event` field.
    fn event(&mut self, kind: Option<&str>, data: &Value);
}

/// Fed every chunk of a streamed (SSE) response, in order. Chunks can split an event
/// anywhere. It only reads: the caller relays the bytes untouched. A pending event larger
/// than the sink's `MAX_PENDING` is dropped up to the next blank line.
#[derive(Debug, Default)]
pub struct SseTap<S> {
    /// The current, unterminated line.
    buf: Vec<u8>,
    /// `data` lines of the current event, joined with `\n`.
    data: Vec<u8>,
    has_data: bool,
    /// `event` field of the current event.
    event: Option<String>,
    /// Length of the current line, counted also while `skipping`.
    line_len: usize,
    /// Dropping an oversized event until its blank line.
    skipping: bool,
    /// Events with data, whether it parsed or not.
    events: u64,
    /// Events whose data was not JSON.
    unparsed: u64,
    /// The types of the last `RECENT_KINDS` events, oldest first, reduced to
    /// `[A-Za-z0-9._-]`; `?` for an event that named none.
    recent_kinds: std::collections::VecDeque<String>,
    sink: S,
}

/// Reads the usage of a Messages API stream.
pub type UsageTap = SseTap<MessagesUsage>;
/// Reads the usage of a Responses API (Codex) stream.
pub type ResponsesTap = SseTap<ResponsesUsage>;

impl<S: SseSink> SseTap<S> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        let mut rest = chunk;
        while let Some(pos) = rest.iter().position(|&b| b == b'\n') {
            self.push_line_bytes(&rest[..pos]);
            self.end_line();
            rest = &rest[pos + 1..];
        }
        self.push_line_bytes(rest);
        if !self.skipping && self.buf.len() + self.data.len() > S::MAX_PENDING {
            self.start_skipping();
        }
    }

    fn push_line_bytes(&mut self, bytes: &[u8]) {
        if self.skipping {
            // Only the first byte matters: it tells a lone `\r` (blank line) apart.
            if self.line_len == 0
                && let Some(&b) = bytes.first()
            {
                self.buf.push(b);
            }
        } else {
            self.buf.extend_from_slice(bytes);
        }
        self.line_len += bytes.len();
    }

    fn start_skipping(&mut self) {
        self.skipping = true;
        self.buf.clear();
        self.data.clear();
        self.has_data = false;
        self.event = None;
    }

    fn end_line(&mut self) {
        let blank = self.line_len == 0 || (self.line_len == 1 && self.buf.first() == Some(&b'\r'));
        self.line_len = 0;
        if self.skipping {
            self.buf.clear();
            if blank {
                self.skipping = false;
            }
            return;
        }
        let mut line = std::mem::take(&mut self.buf);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.is_empty() {
            self.dispatch();
        } else {
            self.field(&line);
            if self.data.len() > S::MAX_PENDING {
                self.start_skipping();
            }
        }
        line.clear();
        self.buf = line;
    }

    fn field(&mut self, line: &[u8]) {
        if line[0] == b':' {
            return;
        }
        let (name, value) = match line.iter().position(|&b| b == b':') {
            Some(i) => {
                let v = &line[i + 1..];
                (&line[..i], v.strip_prefix(b" ").unwrap_or(v))
            }
            None => (line, &b""[..]),
        };
        match name {
            b"data" => {
                if self.has_data {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(value);
                self.has_data = true;
            }
            b"event" => self.event = std::str::from_utf8(value).ok().map(|s| s.chars().take(64).collect()),
            _ => {}
        }
    }

    fn dispatch(&mut self) {
        let event = self.event.take();
        let has_data = std::mem::take(&mut self.has_data);
        let data = std::mem::take(&mut self.data);
        if !has_data {
            return;
        }
        self.events += 1;
        let Ok(v) = serde_json::from_slice::<Value>(&data) else {
            self.unparsed += 1;
            self.remember_kind(event.as_deref());
            return;
        };
        let kind = v.get("type").and_then(Value::as_str).map(str::to_string).or(event);
        self.remember_kind(kind.as_deref());
        self.sink.event(kind.as_deref(), &v);
    }

    fn remember_kind(&mut self, kind: Option<&str>) {
        if self.recent_kinds.len() == RECENT_KINDS {
            self.recent_kinds.pop_front();
        }
        self.recent_kinds.push_back(kind.map_or_else(|| "?".to_owned(), event_kind_label));
    }

    /// Events with data seen so far, whether their data parsed or not.
    pub fn events(&self) -> u64 {
        self.events
    }

    /// Events whose data was not JSON.
    pub fn unparsed_events(&self) -> u64 {
        self.unparsed
    }

    /// The types of the last few events, oldest first, reduced to `[A-Za-z0-9._-]`.
    pub fn recent_kinds(&self) -> Vec<String> {
        self.recent_kinds.iter().cloned().collect()
    }

    /// Whether bytes of an event not yet ended by a blank line are pending.
    pub fn has_pending(&self) -> bool {
        !self.buf.is_empty() || self.has_data || self.skipping
    }
}

/// An event type as a diagnostic may show it: only `[A-Za-z0-9._-]` kept, at most
/// `MAX_KIND_CHARS` characters, `?` when nothing is left.
pub fn event_kind_label(kind: &str) -> String {
    let label: String = kind
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(MAX_KIND_CHARS)
        .collect();
    if label.is_empty() { "?".to_owned() } else { label }
}

/// What a Messages API stream said so far.
#[derive(Debug, Default)]
pub struct MessagesUsage {
    usage: Usage,
    model: Option<String>,
    /// `message.id` of `message_start`.
    message_id: Option<String>,
    /// The last `usage.cost` seen, in credits taken as USD.
    cost: Option<f64>,
    stopped: bool,
}

impl SseSink for MessagesUsage {
    const MAX_PENDING: usize = MAX_PENDING;

    fn event(&mut self, kind: Option<&str>, v: &Value) {
        match kind {
            Some("message_start") => {
                if let Some(msg) = v.get("message") {
                    if let Some(m) = msg.get("model").and_then(Value::as_str) {
                        self.model = Some(m.to_string());
                    }
                    if let Some(id) = msg.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        self.message_id = Some(id.chars().take(256).collect());
                    }
                    if let Some(u) = msg.get("usage") {
                        merge_usage(&mut self.usage, u);
                        self.cost = cost_of(u).or(self.cost);
                    }
                }
            }
            Some("message_delta") => {
                if let Some(u) = v.get("usage") {
                    merge_usage(&mut self.usage, u);
                    self.cost = cost_of(u).or(self.cost);
                }
            }
            Some("message_stop") => self.stopped = true,
            _ => {}
        }
    }
}

impl UsageTap {
    /// Usage seen so far: `message_start` gives the input side, the last `message_delta`
    /// the output side.
    pub fn usage(&self) -> Usage {
        self.sink.usage
    }

    /// The model named by `message_start`.
    pub fn model(&self) -> Option<&str> {
        self.sink.model.as_deref()
    }

    /// Whether `message_stop` went past, i.e. the response was complete.
    pub fn completed(&self) -> bool {
        self.sink.stopped
    }

    /// The id `message_start` gave the message.
    pub fn message_id(&self) -> Option<&str> {
        self.sink.message_id.as_deref()
    }

    /// The last `usage.cost` a `message_start` or `message_delta` carried (OpenRouter), in
    /// credits taken as USD.
    pub fn reported_cost(&self) -> Option<f64> {
        self.sink.cost
    }
}

/// Overwrites every counter the object carries; absent or non-numeric ones keep their value.
fn merge_usage(usage: &mut Usage, v: &Value) {
    let read = |k: &str| v.get(k).and_then(Value::as_u64);
    if let Some(n) = read("input_tokens") {
        usage.input_tokens = n;
    }
    if let Some(n) = read("output_tokens") {
        usage.output_tokens = n;
    }
    if let Some(n) = read("cache_creation_input_tokens") {
        usage.cache_creation_input_tokens = n;
    }
    if let Some(n) = read("cache_read_input_tokens") {
        usage.cache_read_input_tokens = n;
    }
}

/// `usage.cost` as a finite number.
fn cost_of(usage: &Value) -> Option<f64> {
    usage.get("cost").and_then(Value::as_f64).filter(|c| c.is_finite())
}

/// Usage and model of a non-streamed Messages API response body.
pub fn usage_from_json(body: &[u8]) -> Option<(Usage, Option<String>)> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let u = v.get("usage").filter(|u| u.is_object())?;
    let mut usage = Usage::default();
    merge_usage(&mut usage, u);
    let model = v.get("model").and_then(Value::as_str).map(str::to_string);
    Some((usage, model))
}

/// `usage.cost` of a non-streamed Messages API response body (OpenRouter), in credits
/// taken as USD.
pub fn reported_cost_from_json(body: &[u8]) -> Option<f64> {
    let v: Value = serde_json::from_slice(body).ok()?;
    cost_of(v.get("usage")?)
}

/// The Responses stream events that carry the settled usage.
const TERMINAL_EVENTS: [&str; 4] = ["response.completed", "response.incomplete", "response.failed", "response.done"];

/// What a Responses API stream said. The first terminal event whose usage is not all zero
/// settles the usage and the model; until one does, the last other event whose response
/// carries a usage stands in for it.
#[derive(Debug, Default)]
pub struct ResponsesUsage {
    usage: Option<Usage>,
    model: Option<String>,
    terminal: bool,
    /// Usage and model of the last non-terminal event that carried a usage.
    interim: Option<(Usage, Option<String>)>,
}

impl SseSink for ResponsesUsage {
    const MAX_PENDING: usize = MAX_RESPONSES_PENDING;

    fn event(&mut self, kind: Option<&str>, v: &Value) {
        if self.usage.is_some() {
            return;
        }
        // The usage sits in the event's `response` object, or on the event itself.
        let response = v.get("response").filter(|r| r.is_object());
        let usage = response.and_then(|r| r.get("usage")).or_else(|| v.get("usage")).and_then(responses_usage);
        let model = response
            .and_then(|r| r.get("model"))
            .or_else(|| v.get("model"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if kind.is_some_and(|k| TERMINAL_EVENTS.contains(&k)) {
            self.terminal = true;
            if model.is_some() {
                self.model = model;
            }
            self.usage = usage;
        } else if let Some(u) = usage {
            self.interim = Some((u, model));
        }
    }
}

impl ResponsesTap {
    /// Usage in the Anthropic shape: `input` is `input_tokens` less the cached part,
    /// `cache_read` the cached part, `cache_creation` 0. Zero until an event carried one.
    pub fn usage(&self) -> Usage {
        match (&self.sink.usage, &self.sink.interim) {
            (Some(u), _) => *u,
            (None, Some((u, _))) => *u,
            (None, None) => Usage::default(),
        }
    }

    /// `response.model` of the terminal event, else of the event the usage came from.
    pub fn model(&self) -> Option<&str> {
        self.sink.model.as_deref().or_else(|| self.sink.interim.as_ref().and_then(|(_, m)| m.as_deref()))
    }

    /// Whether a terminal event (`response.completed`, `response.incomplete`,
    /// `response.failed` or `response.done`) went past.
    pub fn completed(&self) -> bool {
        self.sink.terminal
    }
}

/// A Responses counter as a whole number: anything but a positive finite number reads 0.
fn token_count(v: Option<&Value>) -> u64 {
    v.and_then(Value::as_f64).filter(|f| f.is_finite() && *f > 0.0).map_or(0, |f| f.trunc() as u64)
}

/// The first of `paths` (JSON pointers) the object carries with a non-null value.
fn first_of<'v>(v: &'v Value, paths: &[&str]) -> Option<&'v Value> {
    paths.iter().find_map(|p| v.pointer(p).filter(|x| !x.is_null()))
}

/// A Responses `usage` object in the Anthropic disjoint shape. Responses `input_tokens`
/// includes the cached part, which moves to `cache_read_input_tokens` (clamped to the
/// input). The Chat Completions names (`prompt_tokens`, `completion_tokens`,
/// `prompt_tokens_details.cached_tokens`) are read when the Responses ones are absent.
/// Reasoning tokens are part of `output_tokens` and cache writes part of the input, so
/// neither is added. `None` for a non-object or an all-zero usage.
fn responses_usage(usage: &Value) -> Option<Usage> {
    if !usage.is_object() {
        return None;
    }
    let prompt = token_count(first_of(usage, &["/input_tokens", "/prompt_tokens"]));
    let output = token_count(first_of(usage, &["/output_tokens", "/completion_tokens"]));
    let cached =
        token_count(first_of(usage, &["/input_tokens_details/cached_tokens", "/prompt_tokens_details/cached_tokens"]))
            .min(prompt);
    if prompt == 0 && output == 0 {
        return None;
    }
    Some(Usage {
        input_tokens: prompt - cached,
        output_tokens: output,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: cached,
    })
}

/// Usage and model of a non-streamed Responses API body, in the Anthropic shape: the
/// `usage` object at the top level, else in a `response` object. `None` when the body is
/// not JSON or carries no `usage` object and is not a Responses envelope (`object` =
/// `response`); an all-zero usage reads as zero.
pub fn responses_usage_from_json(body: &[u8]) -> Option<(Usage, Option<String>)> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let has_usage = |h: &&Value| h.get("usage").is_some_and(Value::is_object);
    let holder = [Some(&v), v.get("response")].into_iter().flatten().find(has_usage);
    let model_of = |h: &Value| h.get("model").and_then(Value::as_str).map(str::to_string);
    match holder {
        Some(h) => Some((responses_usage(&h["usage"]).unwrap_or_default(), model_of(h).or_else(|| model_of(&v)))),
        None if v.get("object").and_then(Value::as_str) == Some("response") => Some((Usage::default(), model_of(&v))),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[],\"usage\":{\"input_tokens\":12,\"cache_creation_input_tokens\":100,\"cache_read_input_tokens\":2000,\"output_tokens\":1}}}\n",
        "\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n",
        "\n",
        "event: ping\n",
        "data: {\"type\": \"ping\"}\n",
        "\n",
        ": a comment\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"h\u{e9}llo \u{1F600}\"}}\n",
        "\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\n",
        "data: \"delta\":{\"type\":\"text_delta\",\"text\":\"!\"}}\n",
        "\n",
        "event: something_new\n",
        "data: not json at all\n",
        "\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n",
        "\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":7}}\n",
        "\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\n",
        "data: \"delta\":{},\"usage\":{\"input_tokens\":12,\"cache_creation_input_tokens\":100,\"cache_read_input_tokens\":2000,\"output_tokens\":42}}\n",
        "\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n",
        "\n",
    );

    fn expected() -> Usage {
        Usage { input_tokens: 12, output_tokens: 42, cache_creation_input_tokens: 100, cache_read_input_tokens: 2000 }
    }

    fn check(tap: &UsageTap) {
        assert_eq!(tap.usage(), expected());
        assert_eq!(tap.model(), Some("claude-opus-5-5"));
        assert_eq!(tap.message_id(), Some("msg_1"));
        assert_eq!(tap.reported_cost(), None);
        assert!(tap.completed());
    }

    #[test]
    fn reported_costs() {
        let mut tap = UsageTap::new();
        tap.feed(b"data: {\"type\":\"message_start\",\"message\":{\"id\":\"gen-1\",\"usage\":{\"input_tokens\":3,\"cost\":0.001}}}\n\n");
        assert_eq!(tap.reported_cost(), Some(0.001));
        tap.feed(b"data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9}}\n\n");
        assert_eq!(tap.reported_cost(), Some(0.001));
        tap.feed(b"data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9,\"cost\":0.0042}}\n\n");
        assert_eq!((tap.reported_cost(), tap.message_id()), (Some(0.0042), Some("gen-1")));
        assert_eq!(reported_cost_from_json(br#"{"usage":{"input_tokens":1,"cost":0.5}}"#), Some(0.5));
        assert_eq!(reported_cost_from_json(br#"{"usage":{"input_tokens":1}}"#), None);
    }

    #[test]
    fn whole_stream() {
        let mut tap = UsageTap::new();
        tap.feed(STREAM.as_bytes());
        check(&tap);
    }

    #[test]
    fn one_byte_at_a_time_lf_and_crlf() {
        let crlf = STREAM.replace('\n', "\r\n");
        for text in [STREAM.to_string(), crlf] {
            let mut tap = UsageTap::new();
            for b in text.as_bytes() {
                tap.feed(std::slice::from_ref(b));
            }
            check(&tap);
        }
    }

    #[test]
    fn every_split_point() {
        let crlf = STREAM.replace('\n', "\r\n");
        for text in [STREAM.to_string(), crlf] {
            let bytes = text.as_bytes();
            for cut in 0..=bytes.len() {
                let mut tap = UsageTap::new();
                tap.feed(&bytes[..cut]);
                tap.feed(&bytes[cut..]);
                check(&tap);
            }
        }
    }

    #[test]
    fn incomplete_stream() {
        let cut = STREAM.find("event: message_delta").unwrap();
        let mut tap = UsageTap::new();
        tap.feed(&STREAM.as_bytes()[..cut]);
        assert_eq!(tap.usage().input_tokens, 12);
        assert_eq!(tap.usage().output_tokens, 1);
        assert!(!tap.completed());
    }

    #[test]
    fn pending_event_is_capped() {
        let mut tap = UsageTap::new();
        let junk = vec![b'x'; 64 * 1024];
        tap.feed(b"data: ");
        for _ in 0..40 {
            tap.feed(&junk);
            assert!(tap.buf.len() + tap.data.len() <= MAX_PENDING + junk.len());
        }
        assert!(tap.skipping);
        assert!(tap.buf.len() <= 1);
        // The tail of the dropped line is not taken for fields, and the next event parses.
        tap.feed(b"\ndata: {\"type\":\"message_stop\"}\n\n");
        assert!(!tap.completed());
        tap.feed(b"\r\n");
        tap.feed(STREAM.as_bytes());
        check(&tap);
    }

    #[test]
    fn many_data_lines_are_capped() {
        let mut tap = UsageTap::new();
        let line = format!("data: {}\n", "y".repeat(1000));
        for _ in 0..2000 {
            tap.feed(line.as_bytes());
            assert!(tap.data.len() <= MAX_PENDING + 1001);
        }
        assert!(tap.skipping);
        tap.feed(b"\n");
        tap.feed(STREAM.as_bytes());
        check(&tap);
    }

    fn responses_event(kind: &str, usage: &str) -> String {
        format!(
            "event: {kind}\ndata: {{\"type\":\"{kind}\",\"sequence_number\":9,\"response\":{{\"id\":\"resp_1\",\"object\":\"response\",\"model\":\"gpt-5.5\",\"output\":[],\"usage\":{usage}}}}}\n\n"
        )
    }

    fn responses_stream(terminal: &str, usage: &str) -> String {
        let mut s = responses_event("response.created", "null");
        s.push_str(&responses_event("response.in_progress", "null"));
        s.push_str("event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"h\u{e9}\"}\n\n");
        s.push_str(&responses_event(terminal, usage));
        s
    }

    const CODEX_USAGE: &str = r#"{"input_tokens":1000,"input_tokens_details":{"cached_tokens":800},"output_tokens":50,"output_tokens_details":{"reasoning_tokens":20},"total_tokens":1050}"#;

    fn codex_expected() -> Usage {
        Usage { input_tokens: 200, output_tokens: 50, cache_creation_input_tokens: 0, cache_read_input_tokens: 800 }
    }

    #[test]
    fn responses_cached_tokens_move_to_cache_read() {
        let text = responses_stream("response.completed", CODEX_USAGE);
        let crlf = text.replace('\n', "\r\n");
        for text in [text, crlf] {
            let bytes = text.as_bytes();
            for cut in 0..=bytes.len() {
                let mut tap = ResponsesTap::new();
                tap.feed(&bytes[..cut]);
                tap.feed(&bytes[cut..]);
                assert_eq!(tap.usage(), codex_expected());
                assert_eq!(tap.model(), Some("gpt-5.5"));
                assert!(tap.completed());
            }
        }
    }

    #[test]
    fn responses_cached_tokens_are_clamped() {
        let mut tap = ResponsesTap::new();
        tap.feed(
            responses_stream(
                "response.completed",
                r#"{"input_tokens":10,"input_tokens_details":{"cached_tokens":50},"output_tokens":3}"#,
            )
            .as_bytes(),
        );
        assert_eq!(
            tap.usage(),
            Usage { input_tokens: 0, output_tokens: 3, cache_creation_input_tokens: 0, cache_read_input_tokens: 10 }
        );
        let mut junk = ResponsesTap::new();
        junk.feed(
            responses_stream(
                "response.completed",
                r#"{"input_tokens":-5,"input_tokens_details":{"cached_tokens":"7"},"output_tokens":2.9}"#,
            )
            .as_bytes(),
        );
        assert_eq!(junk.usage(), Usage { output_tokens: 2, ..Usage::default() });
    }

    #[test]
    fn responses_first_terminal_event_only() {
        let mut tap = ResponsesTap::new();
        tap.feed(responses_stream("response.completed", CODEX_USAGE).as_bytes());
        tap.feed(responses_event("response.completed", r#"{"input_tokens":9999,"output_tokens":9999}"#).as_bytes());
        tap.feed(responses_event("response.failed", r#"{"input_tokens":1,"output_tokens":1}"#).as_bytes());
        assert_eq!(tap.usage(), codex_expected());
    }

    #[test]
    fn responses_zero_usage_books_nothing_and_failures_count() {
        for usage in [r#"{"input_tokens":0,"output_tokens":0,"input_tokens_details":{"cached_tokens":0}}"#, "null", "7"]
        {
            let mut tap = ResponsesTap::new();
            tap.feed(responses_stream("response.completed", usage).as_bytes());
            assert_eq!(tap.usage(), Usage::default(), "{usage}");
            assert!(tap.completed(), "{usage}");
        }
        let mut failed = ResponsesTap::new();
        failed.feed(responses_stream("response.failed", r#"{"input_tokens":30,"output_tokens":4}"#).as_bytes());
        assert!(failed.completed());
        assert_eq!(failed.usage(), Usage { input_tokens: 30, output_tokens: 4, ..Usage::default() });
        let mut incomplete = ResponsesTap::new();
        incomplete.feed(responses_stream("response.incomplete", CODEX_USAGE).as_bytes());
        assert!(incomplete.completed());
        assert_eq!(incomplete.usage(), codex_expected());
    }

    #[test]
    fn responses_truncated_stream() {
        let text = responses_stream("response.completed", CODEX_USAGE);
        let cut = text.find("event: response.completed").unwrap();
        let mut tap = ResponsesTap::new();
        tap.feed(&text.as_bytes()[..cut]);
        assert!(!tap.completed());
        assert_eq!(tap.usage(), Usage::default());
        // An unterminated last event is not dispatched either.
        let mut tap = ResponsesTap::new();
        tap.feed(&text.as_bytes()[..text.len() - 1]);
        assert!(!tap.completed());
    }

    #[test]
    fn responses_terminal_event_over_a_mebibyte() {
        let big = "x".repeat(3 << 20);
        let event = format!(
            "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"object\":\"response\",\"model\":\"gpt-5.5\",\"output\":[{{\"text\":\"{big}\"}}],\"usage\":{CODEX_USAGE}}}}}\n\n"
        );
        let mut tap = ResponsesTap::new();
        for chunk in event.as_bytes().chunks(16 * 1024) {
            tap.feed(chunk);
        }
        assert!(tap.completed());
        assert_eq!(tap.usage(), codex_expected());
    }

    #[test]
    fn responses_non_streamed() {
        let body =
            format!(r#"{{"id":"resp_1","object":"response","model":"gpt-5.5","output":[],"usage":{CODEX_USAGE}}}"#);
        assert_eq!(responses_usage_from_json(body.as_bytes()), Some((codex_expected(), Some("gpt-5.5".into()))));
        let no_object = format!(r#"{{"model":"gpt-5.5","usage":{CODEX_USAGE}}}"#);
        assert_eq!(responses_usage_from_json(no_object.as_bytes()), Some((codex_expected(), Some("gpt-5.5".into()))));
        assert_eq!(
            responses_usage_from_json(br#"{"object":"response","model":"m","usage":null}"#),
            Some((Usage::default(), Some("m".into())))
        );
        assert_eq!(responses_usage_from_json(br#"{"error":{"message":"nope"}}"#), None);
        assert_eq!(responses_usage_from_json(b"not json"), None);
        let wrapped = format!(r#"{{"response":{{"model":"gpt-5.5","usage":{CODEX_USAGE}}}}}"#);
        assert_eq!(responses_usage_from_json(wrapped.as_bytes()), Some((codex_expected(), Some("gpt-5.5".into()))));
    }

    #[test]
    fn responses_usage_in_other_places_and_names() {
        // `response.done` is a terminal event too.
        let mut done = ResponsesTap::new();
        done.feed(responses_stream("response.done", CODEX_USAGE).as_bytes());
        assert!(done.completed());
        assert_eq!(done.usage(), codex_expected());

        // The usage on the event itself, and only an `event:` line naming it.
        let mut top = ResponsesTap::new();
        top.feed(
            format!("event: response.completed\ndata: {{\"model\":\"gpt-5.5\",\"usage\":{CODEX_USAGE}}}\n\n")
                .as_bytes(),
        );
        assert!(top.completed());
        assert_eq!((top.usage(), top.model()), (codex_expected(), Some("gpt-5.5")));

        // The Chat Completions names.
        let mut chat = ResponsesTap::new();
        chat.feed(
            responses_stream(
                "response.completed",
                r#"{"prompt_tokens":1000,"prompt_tokens_details":{"cached_tokens":800},"completion_tokens":50}"#,
            )
            .as_bytes(),
        );
        assert_eq!(chat.usage(), codex_expected());

        // A terminal event without usage: the last other event that carried one stands in.
        let mut interim = ResponsesTap::new();
        interim.feed(responses_event("response.in_progress", CODEX_USAGE).as_bytes());
        interim.feed(responses_event("response.completed", "null").as_bytes());
        assert!(interim.completed());
        assert_eq!((interim.usage(), interim.model()), (codex_expected(), Some("gpt-5.5")));
        // A later terminal event with a usage settles it.
        interim.feed(responses_event("response.completed", r#"{"input_tokens":7,"output_tokens":1}"#).as_bytes());
        assert_eq!(interim.usage(), Usage { input_tokens: 7, output_tokens: 1, ..Usage::default() });
    }

    #[test]
    fn a_tap_remembers_the_last_event_types_and_nothing_else() {
        let mut tap = ResponsesTap::new();
        assert!(!tap.has_pending());
        tap.feed(responses_stream("response.completed", CODEX_USAGE).as_bytes());
        tap.feed(b"event: weird type!<script>\ndata: not json\n\n");
        tap.feed(b"data: {\"type\":\"\"}\n\n");
        tap.feed(format!("data: {{\"type\":\"{}\"}}\n\n", "x".repeat(200)).as_bytes());
        assert_eq!(tap.events(), 7);
        assert_eq!(tap.unparsed_events(), 1);
        let kinds = tap.recent_kinds();
        assert_eq!(kinds.len(), RECENT_KINDS);
        assert_eq!(&kinds[..4], ["response.output_text.delta", "response.completed", "weirdtypescript", "?"]);
        assert_eq!(kinds[4], "x".repeat(48));
        assert!(!tap.has_pending());
        tap.feed(b"data: {\"type\":\"response.cre");
        assert!(tap.has_pending());
        assert_eq!(event_kind_label("a b/c.d_e-f"), "abc.d_e-f");
        assert_eq!(event_kind_label("\u{e9}\u{1F600}"), "?");
    }

    #[test]
    fn non_streamed() {
        let body = br#"{"id":"msg_1","type":"message","model":"claude-sonnet-4-5","content":[],"usage":{"input_tokens":5,"output_tokens":9,"cache_creation_input_tokens":0,"cache_read_input_tokens":3}}"#;
        let (u, m) = usage_from_json(body).unwrap();
        assert_eq!(
            u,
            Usage { input_tokens: 5, output_tokens: 9, cache_creation_input_tokens: 0, cache_read_input_tokens: 3 }
        );
        assert_eq!(m.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(usage_from_json(b"{\"type\":\"error\",\"error\":{}}"), None);
        assert_eq!(usage_from_json(b"nope"), None);
    }
}
