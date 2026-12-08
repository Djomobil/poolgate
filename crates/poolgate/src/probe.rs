//! The quota probe: reading every account's quota (anthropic usage, codex wham usage) or
//! spend (OpenRouter key), on demand and every `quota_probe_secs` when that setting is on.
//!
//! A probe only reads. Whatever the upstream answers, it never benches the account, never
//! records a refusal on it and never signs it out: only a refused grant at the token
//! endpoint does that, as for any other token use.

use std::time::Duration;

use http::StatusCode;
use pg_core::quota::UsageReport;
use pg_core::{Account, AccountKind, AccountStatus, ApiVendor, ProbeOutcome, ProbeRecord, Provider};
use tokio::sync::watch;

use crate::admin::ApiErr;
use crate::spend::{SpendError, read_openrouter_spend};
use crate::state::{Shared, TokenError, lock, now_secs};

/// Longest reason kept on a probe record.
const MAX_PROBE_MESSAGE_CHARS: usize = 200;

/// What one probe of an account gave: the record kept on the account, and the seconds the
/// upstream asked to wait (`retry-after`) when it refused or failed the reading with them.
pub(crate) struct Probed {
    pub record: ProbeRecord,
    pub retry_after_secs: Option<i64>,
}

/// Probes one account and records the outcome on it. `Err` only when the account is not
/// known; a refusal or failure of the upstream is recorded on the account.
pub(crate) async fn probe_account(st: &Shared, account_id: &str) -> Result<Probed, ApiErr> {
    let (signed_in, kind) = match lock(&st.pool).account(account_id) {
        Some(a) if !probe_supported(a) => {
            return Err(ApiErr::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "this account has no reading to probe",
            )
            .about("id", "probe_unsupported"));
        }
        Some(a) => (a.status == AccountStatus::Ready, a.kind),
        None => return Err(ApiErr::not_found("account")),
    };
    let probed = match (signed_in, kind) {
        (true, _) => run_probe(st, account_id).await,
        (false, AccountKind::Oauth) => failed(None, "the account needs a new sign-in").into(),
        (false, AccountKind::ApiKey) => failed(None, "the provider refused the key: enter a new one").into(),
    };
    keep(st, account_id, probed.record.clone());
    Ok(probed)
}

impl From<ProbeRecord> for Probed {
    fn from(record: ProbeRecord) -> Self {
        Probed { record, retry_after_secs: None }
    }
}

/// Probes every enabled signed-in account in parallel and records each outcome.
pub(crate) async fn probe_all(st: &Shared) -> Result<(), ApiErr> {
    let ids: Vec<String> = lock(&st.pool)
        .accounts()
        .iter()
        .filter(|a| a.enabled && a.status == AccountStatus::Ready && probe_supported(a))
        .map(|a| a.id.clone())
        .collect();
    let probes = ids.iter().map(|id| async move {
        let probed = run_probe(st, id).await;
        keep(st, id, probed.record);
    });
    futures_util::future::join_all(probes).await;
    Ok(())
}

/// Runs a probe cycle at start and every `quota_probe_secs` while that setting is not 0,
/// until `stop` is set. Turning the probe on runs a cycle at once; changing its interval
/// starts the new interval without an extra cycle. A cycle runs to its end before the
/// next tick is awaited, so cycles never overlap: ticks missed meanwhile are skipped. A
/// stop does not wait for a cycle in progress.
pub(crate) async fn run_scheduler(st: Shared, mut stop: watch::Receiver<bool>) {
    let mut settings = st.server_settings.subscribe();
    let mut previous = 0u32;
    loop {
        let secs = settings.borrow_and_update().quota_probe_secs;
        if secs == 0 {
            previous = 0;
            tokio::select! {
                () = crate::stopped(&mut stop) => return,
                changed = settings.changed() => if changed.is_err() { return },
            }
            continue;
        }
        let period = Duration::from_secs(u64::from(secs));
        let first = if previous == 0 { tokio::time::Instant::now() } else { tokio::time::Instant::now() + period };
        previous = secs;
        let mut ticks = tokio::time::interval_at(first, period);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = crate::stopped(&mut stop) => return,
                changed = settings.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    if settings.borrow().quota_probe_secs != secs {
                        break;
                    }
                }
                _ = ticks.tick() => {
                    tokio::select! {
                        () = crate::stopped(&mut stop) => return,
                        cycle = probe_all(&st) => if let Err(e) = cycle {
                            tracing::warn!(error = %e, "quota probe cycle not run");
                        },
                    }
                }
            }
        }
    }
}

/// Whether the account has a reading a probe can take: every oauth account, and the
/// API-key accounts of a vendor with a spend reading (OpenRouter).
fn probe_supported(a: &Account) -> bool {
    match a.kind {
        AccountKind::Oauth => true,
        AccountKind::ApiKey => a.api.as_ref().is_some_and(|api| api.vendor == ApiVendor::Openrouter),
    }
}

/// What one reading gave.
enum Reading {
    /// A quota, and the plan the answer names (codex).
    Quota(UsageReport, Option<String>),
    /// A spend reading, already kept on the account.
    Spend,
}

/// One reading of the account with `credential`, by provider and kind.
async fn read_once(st: &Shared, account: &Account, credential: &str) -> Result<Reading, pg_upstream::Error> {
    match (account.kind, account.provider) {
        (AccountKind::Oauth, Provider::Anthropic) => {
            st.oauth.fetch_usage(credential).await.map(|r| Reading::Quota(r, None))
        }
        (AccountKind::Oauth, Provider::Codex) => {
            st.codex.fetch_usage(credential, &account.account_uuid).await.map(|u| Reading::Quota(u.report, u.plan_type))
        }
        (AccountKind::ApiKey, _) => match read_openrouter_spend(st, &account.id, credential).await {
            Ok(_) => Ok(Reading::Spend),
            Err(SpendError::Upstream(e)) => Err(e),
            Err(SpendError::Unsupported) => {
                Err(pg_upstream::Error::Malformed("the account has no spend reading".into()))
            }
        },
    }
}

/// Reads the account's quota or spend and applies it. On an oauth account a 401 forces one
/// token refresh and one retry; an API key is never refreshed.
async fn run_probe(st: &Shared, account_id: &str) -> Probed {
    let Some(account) = lock(&st.pool).account(account_id).cloned() else {
        return failed(None, "the account is gone").into();
    };
    let token = match st.access_token(account_id, None).await {
        Ok(t) => t,
        Err(e) => return token_failure(st, account_id, e).await.into(),
    };
    let answer = match read_once(st, &account, &token).await {
        Err(pg_upstream::Error::Status { status: 401, .. }) if account.kind == AccountKind::Oauth => {
            let fresh = match st.access_token(account_id, Some(&token)).await {
                Ok(t) => t,
                Err(e) => return token_failure(st, account_id, e).await.into(),
            };
            read_once(st, &account, &fresh).await
        }
        other => other,
    };
    match answer {
        Ok(reading) => {
            let now = now_secs();
            if let Reading::Quota(report, plan_type) = reading {
                let mut pool = lock(&st.pool);
                pool.apply_usage_report(account_id, &report, now);
                if let Some(plan) = plan_type
                    && let Some(mut a) = pool.account(account_id).cloned()
                {
                    a.tier = Some(plan);
                    pool.upsert_account(a);
                }
                drop(pool);
                st.persist_quota(account_id);
            }
            tracing::info!(account_id, "quota probed");
            ok_record(now).into()
        }
        Err(e) => {
            let retry_after_secs = match &e {
                pg_upstream::Error::Status { retry_after_secs, .. } => *retry_after_secs,
                _ => None,
            };
            Probed { record: error_record(account_id, e), retry_after_secs }
        }
    }
}

/// The record of a reading that went through at `now`.
pub(crate) fn ok_record(now: i64) -> ProbeRecord {
    ProbeRecord { at: now, outcome: ProbeOutcome::Ok, http_status: None, message: None }
}

/// The record of a reading that failed with `e`: a 4xx other than 429 is a refusal with
/// the upstream's message, anything else a failure.
pub(crate) fn error_record(account_id: &str, e: pg_upstream::Error) -> ProbeRecord {
    match e {
        pg_upstream::Error::Status { status, body, .. } if (400..500).contains(&status) && status != 429 => {
            tracing::warn!(account_id, status, "quota probe refused by the upstream");
            let message = match upstream_message(&body) {
                Some(m) => format!("refused by the upstream (HTTP {status}): {m}"),
                None => format!("refused by the upstream (HTTP {status})"),
            };
            ProbeRecord {
                at: now_secs(),
                outcome: ProbeOutcome::Refused,
                http_status: Some(status),
                message: Some(one_line(&message)),
            }
        }
        pg_upstream::Error::Status { status, .. } => {
            tracing::warn!(account_id, status, "quota probe failed");
            failed(Some(status), &format!("the upstream answered HTTP {status}"))
        }
        e => {
            tracing::warn!(account_id, error = %e, "quota probe failed");
            failed(None, &e.to_string())
        }
    }
}

/// The record of a probe that got no token. A refused grant signs the account out, as it
/// does for a request.
async fn token_failure(st: &Shared, account_id: &str, e: TokenError) -> ProbeRecord {
    match e {
        TokenError::InvalidGrant => {
            st.mark_needs_login(account_id).await;
            failed(None, "the refresh token was refused: the account needs a new sign-in")
        }
        TokenError::Other(m) => failed(None, &format!("no usable token ({m})")),
    }
}

fn failed(http_status: Option<u16>, message: &str) -> ProbeRecord {
    ProbeRecord { at: now_secs(), outcome: ProbeOutcome::Failed, http_status, message: Some(one_line(message)) }
}

/// Puts the record on the account, in the pool and in the store.
fn keep(st: &Shared, account_id: &str, record: ProbeRecord) {
    lock(&st.pool).record_probe(account_id, record.clone());
    let id = account_id.to_owned();
    st.db_detached("save probe outcome", move |s| match s.set_last_probe(&id, &record) {
        Err(pg_store::Error::NotFound) => Ok(()),
        other => other,
    });
}

/// `error.message` of an upstream JSON error body.
fn upstream_message(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let m = v.pointer("/error/message").and_then(serde_json::Value::as_str)?;
    let m = one_line(m);
    (!m.is_empty()).then_some(m)
}

/// The text on one plain line of at most `MAX_PROBE_MESSAGE_CHARS` characters.
fn one_line(text: &str) -> String {
    crate::data::plain_line(text, MAX_PROBE_MESSAGE_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_one_short_line() {
        assert_eq!(one_line("  a\r\nb\t\u{7}c  "), "a b c");
        assert_eq!(one_line(&"x".repeat(500)).chars().count(), MAX_PROBE_MESSAGE_CHARS);
        assert_eq!(upstream_message(r#"{"error":{"message":"Not\nallowed"}}"#).as_deref(), Some("Not allowed"));
        assert_eq!(upstream_message("<html>"), None);
    }
}
