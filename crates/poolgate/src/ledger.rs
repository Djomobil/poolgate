//! The ledger on the admin API: `GET /api/requests`, paged towards the past, and
//! `GET /api/requests/export`, every row of a time range as CSV or JSON.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{RawQuery, State};
use axum::response::{IntoResponse, Response};
use http::{HeaderValue, header};
use pg_core::RequestRecord;
use pg_core::api::RequestView;
use pg_store::LedgerPosition;

use crate::admin::{ApiErr, Params};
use crate::state::{Shared, lock, now_ms};

/// Header of an export: the end of its range (unix ms, excluded), where the next export of
/// the rows that follow starts.
pub(crate) const EXPORT_TO_HEADER: &str = "x-poolgate-export-to";

/// The start times (`ts_ms`) of the device requests whose ledger rows are not written yet: a
/// row is written when its request ends, under the time the request started.
#[derive(Debug, Default)]
pub(crate) struct Unwritten {
    starts: Mutex<BTreeMap<i64, usize>>,
}

impl Unwritten {
    /// Counts a request started at `ts_ms` until the returned guard is dropped, once its row
    /// is written or given up.
    pub(crate) fn hold(self: &Arc<Self>, ts_ms: i64) -> UnwrittenRow {
        *lock(&self.starts).entry(ts_ms).or_default() += 1;
        UnwrittenRow { set: self.clone(), ts_ms }
    }

    /// The start of the oldest request whose row is not written yet.
    pub(crate) fn oldest(&self) -> Option<i64> {
        lock(&self.starts).keys().next().copied()
    }
}

/// A request counted in `Unwritten`.
#[derive(Debug)]
pub(crate) struct UnwrittenRow {
    set: Arc<Unwritten>,
    ts_ms: i64,
}

impl Drop for UnwrittenRow {
    fn drop(&mut self) {
        let mut starts = lock(&self.set.starts);
        if let Some(n) = starts.get_mut(&self.ts_ms) {
            *n -= 1;
            if *n == 0 {
                starts.remove(&self.ts_ms);
            }
        }
    }
}

/// Where an export without `to` ends: just after `now_ms`, or at the start of the oldest
/// request whose row is not written yet, whichever comes first. Rows are written when their
/// request ends, so a row past that start may still come in under an earlier time: the range
/// stops before it, and an export from this end takes it later.
pub(crate) fn default_export_end(now_ms: i64, oldest_unwritten: Option<i64>) -> i64 {
    let end = now_ms.saturating_add(1);
    oldest_unwritten.map_or(end, |t| t.min(end))
}
use crate::validate::{self, ExportFormat};

/// `GET /api/requests?limit=<n>&before=<cursor>`: the rows before the cursor (the most recent
/// ones without it), most recent first, as a JSON array. When older rows remain, a
/// `Link: </api/requests?limit=<n>&before=<cursor>>; rel="next"` header names the next page.
pub(crate) async fn recent(State(st): State<Shared>, raw: RawQuery) -> Result<Response, ApiErr> {
    let q = Params::from_raw(raw);
    let limit = validate::parse_limit(q.get("limit"))?;
    let before = validate::parse_before(q.get("before"))?;
    let mut rows = st.db(move |s| s.requests_before(before, limit.saturating_add(1))).await?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let next = rows.last().filter(|_| more).map(LedgerPosition::of);
    let views: Vec<RequestView> = rows.into_iter().map(RequestView::from).collect();
    let mut response = axum::Json(views).into_response();
    if let Some(position) = next {
        let link = format!("</api/requests?limit={limit}&before={}>; rel=\"next\"", validate::format_cursor(position));
        if let Ok(value) = HeaderValue::from_str(&link) {
            response.headers_mut().insert(header::LINK, value);
        }
    }
    Ok(response)
}

/// The CSV columns: the fields of a `GET /api/requests` row, `usage` spread into its four
/// token counts.
pub(crate) const CSV_COLUMNS: [&str; 26] = [
    "id",
    "ts_ms",
    "key_id",
    "key_name",
    "owner",
    "account_id",
    "account_name",
    "pool",
    "model",
    "session_id",
    "path",
    "status",
    "duration_ms",
    "attempts",
    "input_tokens",
    "output_tokens",
    "cache_creation_input_tokens",
    "cache_read_input_tokens",
    "error",
    "switched",
    "provider",
    "paid",
    "cost_micros",
    "cost_source",
    "cache_state",
    "cost_usd",
];

/// One CSV field (RFC 4180). A text a spreadsheet would read as a formula (starting with
/// `=`, `+`, `-` or `@`, or with a tab or a carriage return, which some spreadsheets skip
/// before reading a formula) gets a leading apostrophe, which spreadsheets show as text.
pub(crate) fn csv_field(text: &str, out: &mut String) {
    let guarded = text.starts_with(['=', '+', '-', '@', '\t', '\r']);
    let quoted = text.contains(['"', ',', '\r', '\n']);
    if quoted {
        out.push('"');
    }
    if guarded {
        out.push('\'');
    }
    if quoted {
        out.push_str(&text.replace('"', "\"\""));
        out.push('"');
    } else {
        out.push_str(text);
    }
}

/// The header line of the CSV export, CRLF-terminated.
pub(crate) fn csv_header() -> String {
    let mut line = CSV_COLUMNS.join(",");
    line.push_str("\r\n");
    line
}

/// One row of the CSV export, CRLF-terminated: the row as `GET /api/requests` gives it,
/// read column by column, an absent value left empty.
pub(crate) fn csv_row(record: RequestRecord) -> String {
    let value = serde_json::to_value(RequestView::from(record)).unwrap_or_default();
    let mut line = String::new();
    for (i, column) in CSV_COLUMNS.iter().enumerate() {
        if i > 0 {
            line.push(',');
        }
        let cell = value.get(column).or_else(|| value.get("usage").and_then(|u| u.get(column)));
        match cell {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::String(s)) => csv_field(s, &mut line),
            Some(other) => csv_field(&other.to_string(), &mut line),
        }
    }
    line.push_str("\r\n");
    line
}

/// Where the export stream stands.
enum Step {
    Start,
    Rows { after: Option<LedgerPosition>, first: bool },
    Done,
}

/// `GET /api/requests/export?format=csv|json&from=<unix ms>&to=<unix ms>`: every row with
/// `from <= ts_ms < to`, oldest first, streamed in chunks of `Limits::export_chunk_rows`
/// rows. `from` defaults to the start of the ledger, `to` to `default_export_end`: the time
/// of the request, or the start of the oldest request still running when that is earlier.
/// The `x-poolgate-export-to` header gives the `to` used. Once the answer has started, a
/// store error cuts it short (the chunked body never ends properly) and is logged.
pub(crate) async fn export(State(st): State<Shared>, raw: RawQuery) -> Result<Response, ApiErr> {
    let q = Params::from_raw(raw);
    let format = validate::parse_export_format(q.get("format"))?;
    let default_to = default_export_end(now_ms(), st.unwritten.oldest());
    let (from, to) = validate::parse_export_range(q.get("from"), q.get("to"), default_to)?;
    let chunk = st.limits.export_chunk_rows.max(1);
    let stream = futures_util::stream::unfold(Step::Start, move |step| {
        let st = st.clone();
        async move {
            match step {
                Step::Done => None,
                Step::Start => {
                    let head = match format {
                        ExportFormat::Csv => csv_header(),
                        ExportFormat::Json => "[".to_owned(),
                    };
                    Some((Ok(Bytes::from(head)), Step::Rows { after: None, first: true }))
                }
                Step::Rows { after, first } => {
                    let rows = match st.db(move |s| s.requests_in_range(from, to, after, chunk)).await {
                        Ok(rows) => rows,
                        Err(e) => {
                            tracing::error!(error = %e, "ledger export stopped: reading the store failed");
                            return Some((Err(std::io::Error::other("ledger export stopped")), Step::Done));
                        }
                    };
                    let Some(last) = rows.last().map(LedgerPosition::of) else {
                        return match format {
                            ExportFormat::Csv => None,
                            ExportFormat::Json => Some((Ok(Bytes::from_static(b"\n]\n")), Step::Done)),
                        };
                    };
                    let mut out = String::new();
                    for (i, record) in rows.into_iter().enumerate() {
                        match format {
                            ExportFormat::Csv => out.push_str(&csv_row(record)),
                            ExportFormat::Json => {
                                out.push_str(if first && i == 0 { "\n" } else { ",\n" });
                                let row = serde_json::to_string(&RequestView::from(record)).unwrap_or_default();
                                out.push_str(&row);
                            }
                        }
                    }
                    Some((Ok(Bytes::from(out)), Step::Rows { after: Some(last), first: false }))
                }
            }
        }
    });

    let (content_type, extension) = match format {
        ExportFormat::Csv => ("text/csv; charset=utf-8", "csv"),
        ExportFormat::Json => ("application/json", "json"),
    };
    let name = format!("poolgate-requests-{}.{extension}", crate::ops::utc_stamp(now_ms().div_euclid(1000)));
    let disposition = format!("attachment; filename=\"{name}\"");
    let mut response = Body::from_stream(stream).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(EXPORT_TO_HEADER, HeaderValue::from(to));
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pg_core::{CostSource, Provider, Usage};

    #[test]
    fn an_export_without_an_end_stops_before_the_oldest_row_not_written() {
        let set = Arc::new(Unwritten::default());
        assert_eq!(default_export_end(5_000, set.oldest()), 5_001);
        let a = set.hold(4_000);
        let b = set.hold(3_000);
        let c = set.hold(3_000);
        assert_eq!(default_export_end(5_000, set.oldest()), 3_000);
        drop(b);
        assert_eq!(set.oldest(), Some(3_000), "another request started at the same time");
        drop(c);
        assert_eq!(default_export_end(5_000, set.oldest()), 4_000);
        drop(a);
        assert_eq!(set.oldest(), None);
        assert_eq!(default_export_end(5_000, Some(9_000)), 5_001);
    }

    fn record() -> RequestRecord {
        RequestRecord {
            id: 7,
            ts_ms: 1_733_580_000_000,
            key_id: "k1".into(),
            key_name: "laptop, \"main\"".into(),
            owner: Some("=HYPERLINK(\"x\")".into()),
            account_id: None,
            account_name: Some("@team".into()),
            pool: Some("+pool".into()),
            model: Some("-model\nline".into()),
            session_id: Some("sess".into()),
            path: "/v1/messages".into(),
            status: 200,
            duration_ms: 12,
            attempts: 1,
            usage: Usage {
                input_tokens: 1,
                output_tokens: 2,
                cache_creation_input_tokens: 3,
                cache_read_input_tokens: 4,
            },
            error: Some("été".into()),
            switched: true,
            provider: Provider::Codex,
            paid: true,
            cost_micros: Some(1_500_000),
            cost_source: Some(CostSource::Priced),
        }
    }

    fn field(text: &str) -> String {
        let mut out = String::new();
        csv_field(text, &mut out);
        out
    }

    #[test]
    fn csv_fields_are_quoted_and_formulas_disarmed() {
        assert_eq!(field("plain"), "plain");
        assert_eq!(field(""), "");
        assert_eq!(field("a,b"), "\"a,b\"");
        assert_eq!(field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(field("two\r\nlines"), "\"two\r\nlines\"");
        assert_eq!(field("=1+1"), "'=1+1");
        assert_eq!(field("+33"), "'+33");
        assert_eq!(field("-2"), "'-2");
        assert_eq!(field("@SUM(A1)"), "'@SUM(A1)");
        assert_eq!(field("=HYPERLINK(\"x\",\"y\")"), "\"'=HYPERLINK(\"\"x\"\",\"\"y\"\")\"");
        assert_eq!(field("a=b"), "a=b", "only the first character counts");
        assert_eq!(field("\t=HYPERLINK(1)"), "'\t=HYPERLINK(1)");
        assert_eq!(field("\r=1+1"), "\"'\r=1+1\"");
        assert_eq!(field("a\tb"), "a\tb");
    }

    #[test]
    fn a_csv_row_has_every_column_in_order() {
        let line = csv_row(record());
        assert!(line.ends_with("\r\n"));
        assert_eq!(
            line,
            "7,1733580000000,k1,\"laptop, \"\"main\"\"\",\"'=HYPERLINK(\"\"x\"\")\",,'@team,'+pool,\"'-model\nline\",\
             sess,/v1/messages,200,12,1,1,2,3,4,été,true,codex,true,1500000,priced,partial,1.5\r\n"
        );
        assert_eq!(csv_header().trim_end().split(',').collect::<Vec<_>>(), CSV_COLUMNS);
    }

    /// A field added to the rows of `GET /api/requests` must get a CSV column.
    #[test]
    fn the_csv_columns_cover_every_field_of_the_api_rows() {
        let value = serde_json::to_value(RequestView::from(record())).unwrap();
        let mut leaves = Vec::new();
        for (name, v) in value.as_object().unwrap() {
            match v.as_object() {
                Some(inner) => leaves.extend(inner.keys().cloned()),
                None => leaves.push(name.clone()),
            }
        }
        leaves.sort();
        let mut columns: Vec<String> = CSV_COLUMNS.iter().map(|c| (*c).to_owned()).collect();
        columns.sort();
        assert_eq!(leaves, columns);
    }
}
