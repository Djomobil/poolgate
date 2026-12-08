//! Periodic upkeep: ledger retention, and the expiry of key requests nobody asks about.

use std::time::Duration;

use tokio::sync::watch;

use crate::state::{Shared, now_ms};

/// How often old ledger rows are pruned.
const PRUNE_INTERVAL: Duration = Duration::from_secs(3600);
/// Longest time between two sweeps of the key requests.
const KEY_REQUEST_SWEEP_MAX: Duration = Duration::from_secs(30);
/// Shortest time between two sweeps of the key requests.
const KEY_REQUEST_SWEEP_MIN: Duration = Duration::from_millis(50);

/// Deletes the ledger rows older than `ledger_retention_days`; returns how many went.
pub(crate) async fn prune_ledger(st: &Shared) -> Result<u64, crate::state::StoreCallError> {
    let days = st.server_settings().ledger_retention_days;
    let now = now_ms();
    st.db(move |s| s.prune_ledger(now, days)).await
}

/// Prunes the ledger at start and every hour until `stop` is set.
pub(crate) async fn run_retention(st: Shared, mut stop: watch::Receiver<bool>) {
    let mut ticks = tokio::time::interval(PRUNE_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = crate::stopped(&mut stop) => return,
            _ = ticks.tick() => match prune_ledger(&st).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(rows = n, "old ledger rows pruned"),
                Err(e) => tracing::error!(error = %e, "ledger pruning failed"),
            },
        }
    }
}

/// Expires the key requests past their time until `stop` is set, at least twice within
/// the collection time of an approval (every 30 s by default), so the key of an approval
/// nobody collected does not outlive its request by long when no request comes in.
pub(crate) async fn run_key_request_expiry(st: Shared, mut stop: watch::Receiver<bool>) {
    let period = (st.limits.key_request_collect / 2).clamp(KEY_REQUEST_SWEEP_MIN, KEY_REQUEST_SWEEP_MAX);
    let mut ticks = tokio::time::interval(period);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = crate::stopped(&mut stop) => return,
            _ = ticks.tick() => crate::enroll::sweep(&st),
        }
    }
}
