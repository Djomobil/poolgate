//! The usage ledger: one row per forwarded request, and the aggregates the UI reads.

use std::collections::{BTreeMap, HashMap};

use pg_core::api::{GroupBy, Metric, SeriesGroup, Totals, UsageRow, UsageSeries};
use pg_core::pool::SessionSeed;
use pg_core::spend::{DAY_SECS, micros_to_usd};
use pg_core::{RequestRecord, Usage, cache_hit_rate};
use rusqlite::{Connection, Row, params};

use crate::{LedgerPosition, Result, cost_source_column, provider_column};

const TOKENS_SUM: &str = "r.input_tokens + r.output_tokens + r.cache_creation_input_tokens + r.cache_read_input_tokens";

/// Known cost, paid requests and paid requests of unknown cost, over `requests r`. The cost
/// is summed with TOTAL, a floating sum that cannot overflow; `micros_column` reads it back.
const MONEY_SUMS: &str =
    "TOTAL(r.cost_micros), COALESCE(SUM(r.paid), 0), COALESCE(SUM(r.paid AND r.cost_micros IS NULL), 0)";

/// SQL for the group value and its label, over `requests r`, inside a `GROUP BY` on the
/// group value.
fn group_sql(group_by: GroupBy) -> (&'static str, String) {
    match group_by {
        GroupBy::Key => (
            "r.key_id",
            "(SELECT x.key_name FROM requests x WHERE x.key_id = r.key_id \
             ORDER BY x.ts_ms DESC, x.id DESC LIMIT 1)"
                .to_owned(),
        ),
        GroupBy::Owner => ("COALESCE(r.owner, '')", "COALESCE(r.owner, '')".to_owned()),
        GroupBy::Account => (
            "COALESCE(r.account_id, '')",
            "CASE WHEN COALESCE(r.account_id, '') = '' THEN '' ELSE \
             COALESCE((SELECT x.account_name FROM requests x WHERE x.account_id = r.account_id \
             AND x.account_name IS NOT NULL ORDER BY x.ts_ms DESC, x.id DESC LIMIT 1), r.account_id) END"
                .to_owned(),
        ),
        GroupBy::Model => ("COALESCE(r.model, '')", "COALESCE(r.model, '')".to_owned()),
        GroupBy::Pool => ("COALESCE(r.pool, '')", "COALESCE(r.pool, '')".to_owned()),
        GroupBy::Provider => ("r.provider", "r.provider".to_owned()),
    }
}

fn to_db(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn from_db(row: &Row<'_>, idx: usize) -> rusqlite::Result<u64> {
    Ok(u64::try_from(row.get::<_, i64>(idx)?).unwrap_or(0))
}

/// A micro-USD sum taken with TOTAL, back as an integer, held within the range of `i64`.
fn micros_column(row: &Row<'_>, idx: usize) -> rusqlite::Result<i64> {
    // `as` saturates a float outside the range of the integer type.
    Ok(row.get::<_, f64>(idx)?.round() as i64)
}

pub(crate) fn record_request(conn: &Connection, r: &RequestRecord) -> Result<i64> {
    conn.execute(
        "INSERT INTO requests (ts_ms, key_id, key_name, owner, account_id, account_name, pool, model, \
         session_id, path, status, duration_ms, attempts, input_tokens, output_tokens, \
         cache_creation_input_tokens, cache_read_input_tokens, error, switched, provider, paid, cost_micros, \
         cost_source) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
        params![
            r.ts_ms,
            r.key_id,
            r.key_name,
            r.owner,
            r.account_id,
            r.account_name,
            r.pool,
            r.model,
            r.session_id,
            r.path,
            r.status,
            r.duration_ms,
            r.attempts,
            to_db(r.usage.input_tokens),
            to_db(r.usage.output_tokens),
            to_db(r.usage.cache_creation_input_tokens),
            to_db(r.usage.cache_read_input_tokens),
            r.error,
            r.switched,
            r.provider.as_str(),
            r.paid,
            r.cost_micros,
            r.cost_source.map(|c| c.as_str()),
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

fn request_from_row(row: &Row<'_>) -> rusqlite::Result<RequestRecord> {
    Ok(RequestRecord {
        id: row.get(0)?,
        ts_ms: row.get(1)?,
        key_id: row.get(2)?,
        key_name: row.get(3)?,
        owner: row.get(4)?,
        account_id: row.get(5)?,
        account_name: row.get(6)?,
        pool: row.get(7)?,
        model: row.get(8)?,
        session_id: row.get(9)?,
        path: row.get(10)?,
        status: row.get(11)?,
        duration_ms: row.get(12)?,
        attempts: row.get(13)?,
        usage: Usage {
            input_tokens: from_db(row, 14)?,
            output_tokens: from_db(row, 15)?,
            cache_creation_input_tokens: from_db(row, 16)?,
            cache_read_input_tokens: from_db(row, 17)?,
        },
        error: row.get(18)?,
        switched: row.get(19)?,
        provider: provider_column(row, 20)?,
        paid: row.get(21)?,
        cost_micros: row.get(22)?,
        cost_source: cost_source_column(row, 23)?,
    })
}

/// The page query of `requests_before`. The range on `ts_ms` stays at the top level, so
/// SQLite walks the `ts_ms` index from the cursor down and stops at the limit.
pub(crate) const REQUESTS_BEFORE_SQL: &str = "SELECT id, ts_ms, key_id, key_name, owner, account_id, account_name,      pool, model, session_id, path, status, duration_ms, attempts, input_tokens, output_tokens,      cache_creation_input_tokens, cache_read_input_tokens, error, switched, provider, paid, cost_micros, cost_source      FROM requests WHERE ts_ms <= ?1 AND (ts_ms < ?1 OR id < ?2) ORDER BY ts_ms DESC, id DESC LIMIT ?3";

/// The chunk query of `requests_in_range`: `?1` is the later of the range start and the
/// cursor's millisecond, so each chunk starts its index walk at the cursor.
pub(crate) const REQUESTS_IN_RANGE_SQL: &str = "SELECT id, ts_ms, key_id, key_name, owner, account_id, account_name,      pool, model, session_id, path, status, duration_ms, attempts, input_tokens, output_tokens,      cache_creation_input_tokens, cache_read_input_tokens, error, switched, provider, paid, cost_micros, cost_source      FROM requests WHERE ts_ms >= ?1 AND ts_ms < ?2 AND (ts_ms > ?3 OR id > ?4) ORDER BY ts_ms ASC, id ASC LIMIT ?5";

/// Rows strictly before `before` in the ledger order (`ts_ms`, then `id`), most recent first,
/// at most `limit`; the most recent rows when `before` is `None`.
pub(crate) fn requests_before(
    conn: &Connection,
    before: Option<LedgerPosition>,
    limit: u32,
) -> Result<Vec<RequestRecord>> {
    let (ts, id) = before.map_or((i64::MAX, i64::MAX), |p| (p.ts_ms, p.id));
    let mut stmt = conn.prepare(REQUESTS_BEFORE_SQL)?;
    let rows = stmt.query_map(params![ts, id, limit], request_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Rows with `from_ms <= ts_ms < to_ms` strictly after `after` in the ledger order, oldest
/// first, at most `limit`.
pub(crate) fn requests_in_range(
    conn: &Connection,
    from_ms: i64,
    to_ms: i64,
    after: Option<LedgerPosition>,
    limit: u32,
) -> Result<Vec<RequestRecord>> {
    let (ts, id) = after.map_or((i64::MIN, i64::MIN), |p| (p.ts_ms, p.id));
    let lower = from_ms.max(ts);
    let mut stmt = conn.prepare(REQUESTS_IN_RANGE_SQL)?;
    let rows = stmt.query_map(params![lower, to_ms, ts, id, limit], request_from_row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The latest served request (status below 400, an account named) of each (session, model)
/// since `since_ms`, newest first, at most `limit`. Paid requests seed nothing: a paid
/// account never holds a session's place at a start.
pub(crate) fn session_seeds(conn: &Connection, since_ms: i64, limit: u32) -> Result<Vec<SessionSeed>> {
    // SQLite takes the bare columns from the row that holds the MAX.
    let mut stmt = conn.prepare(
        "SELECT session_id, model, account_id, pool, MAX(ts_ms) AS last FROM requests          WHERE ts_ms >= ?1 AND session_id IS NOT NULL AND session_id <> '' AND account_id IS NOT NULL          AND status < 400 AND paid = 0 GROUP BY session_id, model ORDER BY last DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![since_ms, limit], |row| {
        Ok(SessionSeed {
            session_id: row.get(0)?,
            model: row.get(1)?,
            account_id: row.get(2)?,
            pool: row.get(3)?,
            at: row.get::<_, i64>(4)?.div_euclid(1000),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn totals(conn: &Connection, since_ms: i64) -> Result<Totals> {
    totals_between(conn, since_ms, i64::MAX)
}

/// Totals of the rows with `since_ms <= ts_ms < until_ms`.
fn totals_between(conn: &Connection, since_ms: i64, until_ms: i64) -> Result<Totals> {
    Ok(conn.query_row(
        &format!(
            "SELECT COUNT(*), COALESCE(SUM(r.status >= 400), 0), COALESCE(SUM(r.input_tokens), 0), \
             COALESCE(SUM(r.output_tokens), 0), COALESCE(SUM(r.cache_creation_input_tokens), 0), \
             COALESCE(SUM(r.cache_read_input_tokens), 0), COUNT(DISTINCT r.key_id), COALESCE(SUM(r.switched), 0), \
             {MONEY_SUMS} FROM requests r WHERE r.ts_ms >= ?1 AND r.ts_ms < ?2"
        ),
        [since_ms, until_ms],
        |row| {
            let mut t = Totals {
                requests: from_db(row, 0)?,
                errors: from_db(row, 1)?,
                input_tokens: from_db(row, 2)?,
                output_tokens: from_db(row, 3)?,
                cache_creation_input_tokens: from_db(row, 4)?,
                cache_read_input_tokens: from_db(row, 5)?,
                active_keys: from_db(row, 6)?,
                cache_hit_rate: None,
                switched: from_db(row, 7)?,
                cost_micros: micros_column(row, 8)?,
                cost_usd: 0.0,
                paid_requests: from_db(row, 9)?,
                unknown_cost_requests: from_db(row, 10)?,
            };
            t.cost_usd = micros_to_usd(t.cost_micros);
            t.cache_hit_rate = cache_hit_rate(t.cache_read_input_tokens, t.cache_creation_input_tokens, t.input_tokens);
            Ok(t)
        },
    )?)
}

pub(crate) fn summary(conn: &Connection, since_ms: i64, group_by: GroupBy) -> Result<Vec<UsageRow>> {
    let (group, label) = group_sql(group_by);
    let sql = format!(
        "SELECT {group} AS grp, {label}, COUNT(*), SUM(r.status >= 400), SUM(r.input_tokens), \
         SUM(r.output_tokens), SUM(r.cache_creation_input_tokens), SUM(r.cache_read_input_tokens), \
         MAX(r.ts_ms), SUM({TOKENS_SUM}) AS total, SUM(r.switched), {MONEY_SUMS} \
         FROM requests r WHERE r.ts_ms >= ?1 GROUP BY grp \
         ORDER BY total DESC, COUNT(*) DESC, grp ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([since_ms], |row| {
        let mut r = UsageRow {
            group: row.get(0)?,
            label: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            requests: from_db(row, 2)?,
            errors: from_db(row, 3)?,
            input_tokens: from_db(row, 4)?,
            output_tokens: from_db(row, 5)?,
            cache_creation_input_tokens: from_db(row, 6)?,
            cache_read_input_tokens: from_db(row, 7)?,
            last_ts_ms: row.get(8)?,
            cache_hit_rate: None,
            switched: from_db(row, 10)?,
            cost_micros: micros_column(row, 11)?,
            cost_usd: 0.0,
            paid_requests: from_db(row, 12)?,
            unknown_cost_requests: from_db(row, 13)?,
        };
        r.cost_usd = micros_to_usd(r.cost_micros);
        r.cache_hit_rate = cache_hit_rate(r.cache_read_input_tokens, r.cache_creation_input_tokens, r.input_tokens);
        Ok(r)
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn series(
    conn: &Connection,
    start_ms: i64,
    bucket_secs: i64,
    buckets: usize,
    group_by: GroupBy,
    metric: Metric,
) -> Result<UsageSeries> {
    let mut out = UsageSeries { metric, start_ms, bucket_secs, groups: Vec::new(), totals: Totals::default() };
    let bucket_ms = match bucket_secs.checked_mul(1000) {
        Some(ms) if ms > 0 && buckets > 0 => ms,
        _ => return Ok(out),
    };
    let end_ms = i64::try_from(buckets)
        .ok()
        .and_then(|n| n.checked_mul(bucket_ms))
        .and_then(|span| start_ms.checked_add(span))
        .unwrap_or(i64::MAX);
    out.totals = totals_between(conn, start_ms, end_ms)?;

    let (group, label) = group_sql(group_by);
    let value = match metric {
        Metric::Requests => "COUNT(*)".to_owned(),
        Metric::Tokens => format!("SUM({TOKENS_SUM})"),
    };
    let sql = format!(
        "SELECT {group} AS grp, {label}, (r.ts_ms - ?1) / ?2 AS idx, {value} \
         FROM requests r WHERE r.ts_ms >= ?1 AND r.ts_ms < ?3 GROUP BY grp, idx"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![start_ms, bucket_ms, end_ms], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            row.get::<_, i64>(2)?,
            from_db(row, 3)?,
        ))
    })?;

    let mut index: HashMap<String, usize> = HashMap::new();
    for row in rows {
        let (group, label, idx, value) = row?;
        let Some(idx) = usize::try_from(idx).ok().filter(|i| *i < buckets) else { continue };
        let slot = *index.entry(group.clone()).or_insert_with(|| {
            out.groups.push(SeriesGroup { group, label, points: vec![0; buckets] });
            out.groups.len() - 1
        });
        out.groups[slot].points[idx] = value;
    }
    out.groups.sort_by(|a, b| {
        let total = |g: &SeriesGroup| g.points.iter().fold(0u64, |acc, v| acc.saturating_add(*v));
        total(b).cmp(&total(a)).then_with(|| a.group.cmp(&b.group))
    });
    Ok(out)
}

pub(crate) fn key_tokens_between(conn: &Connection, key_id: &str, from_ms: i64, to_ms: i64) -> Result<u64> {
    let total: i64 = conn.query_row(
        &format!(
            "SELECT COALESCE(SUM({TOKENS_SUM}), 0) FROM requests r \
             WHERE r.key_id = ?1 AND r.ts_ms >= ?2 AND r.ts_ms < ?3"
        ),
        params![key_id, from_ms, to_ms],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(total).unwrap_or(0))
}

/// Known cost of the paid rows with `ts_ms` in the UTC day `day`, per account id and per key
/// id. A row with no account counts for its key only.
pub(crate) fn spent_on_day(conn: &Connection, day: i64) -> Result<(BTreeMap<String, i64>, BTreeMap<String, i64>)> {
    let day_ms = DAY_SECS * 1000;
    let start = day.saturating_mul(day_ms);
    let end = start.saturating_add(day_ms);
    let mut accounts = BTreeMap::new();
    let mut keys = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT account_id, key_id, TOTAL(cost_micros) FROM requests \
         WHERE paid = 1 AND ts_ms >= ?1 AND ts_ms < ?2 GROUP BY account_id, key_id",
    )?;
    let rows = stmt.query_map([start, end], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?, micros_column(row, 2)?))
    })?;
    for row in rows {
        let (account, key, micros) = row?;
        if let Some(account) = account {
            let slot: &mut i64 = accounts.entry(account).or_insert(0);
            *slot = slot.saturating_add(micros);
        }
        let slot: &mut i64 = keys.entry(key).or_insert(0);
        *slot = slot.saturating_add(micros);
    }
    Ok((accounts, keys))
}
