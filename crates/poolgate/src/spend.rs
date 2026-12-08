//! Spend readings of API-key accounts (OpenRouter's own counter of the key's spend today).

use pg_core::{AccountKind, AccountStatus, ApiVendor, SpendReading};

use crate::state::{Shared, lock, now_secs};

/// Whether the account is an OpenRouter API-key account, the only kind with a spend reading.
fn openrouter_account(st: &Shared, account_id: &str) -> bool {
    lock(&st.pool).account(account_id).is_some_and(|a| {
        a.kind == AccountKind::ApiKey && a.api.as_ref().is_some_and(|api| api.vendor == ApiVendor::Openrouter)
    })
}

/// Reads the spend of every enabled, signed-in OpenRouter account, in parallel. A failure
/// is logged and leaves the account's last reading as it was.
pub(crate) async fn read_all(st: Shared) {
    let ids: Vec<String> = lock(&st.pool)
        .accounts()
        .iter()
        .filter(|a| a.enabled && a.status == AccountStatus::Ready)
        .map(|a| a.id.clone())
        .collect();
    let readings = ids.iter().filter(|id| openrouter_account(&st, id)).map(|id| read_with_stored_key(&st, id));
    futures_util::future::join_all(readings).await;
}

/// Reads the account's spend in the background after one of its paid requests ended, at
/// most once per `limits.spend_reading_interval`.
pub(crate) fn read_after_paid_request(st: &Shared, account_id: &str) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    if !openrouter_account(st, account_id) || !st.spend_reading_due(account_id) {
        return;
    }
    let st = st.clone();
    let id = account_id.to_owned();
    runtime.spawn(async move { read_with_stored_key(&st, &id).await });
}

/// Reads the account's spend with its stored key; failures are logged.
async fn read_with_stored_key(st: &Shared, account_id: &str) {
    let key = match st.access_token(account_id, None).await {
        Ok(k) => k,
        Err(_) => {
            tracing::warn!(account_id, "spend reading skipped: the account's key could not be loaded");
            return;
        }
    };
    match read_openrouter_spend(st, account_id, &key).await {
        Ok(_) => tracing::debug!(account_id, "spend read"),
        Err(e) => tracing::warn!(account_id, error = %e, "spend reading failed"),
    }
}

/// Why no spend reading could be taken.
#[derive(Debug)]
pub(crate) enum SpendError {
    /// The account is gone, is not an API-key account, or its vendor has no spend reading.
    Unsupported,
    Upstream(pg_upstream::Error),
}

impl std::fmt::Display for SpendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("the account has no spend reading"),
            Self::Upstream(e) => e.fmt(f),
        }
    }
}

/// Reads the spend of the OpenRouter key `api_key` of account `account_id` and keeps it on
/// the account, in the pool and in the store.
pub(crate) async fn read_openrouter_spend(
    st: &Shared,
    account_id: &str,
    api_key: &str,
) -> Result<SpendReading, SpendError> {
    let base = {
        let pool = lock(&st.pool);
        let api = pool.account(account_id).and_then(|a| a.api.as_ref());
        match api {
            Some(api) if api.vendor == ApiVendor::Openrouter => api.upstream_base.clone(),
            _ => return Err(SpendError::Unsupported),
        }
    };
    let reading = pg_upstream::read_openrouter_key(&st.upstream_client, &base, api_key, now_secs())
        .await
        .map_err(SpendError::Upstream)?;
    lock(&st.pool).set_spend_reading(account_id, reading);
    let id = account_id.to_owned();
    st.db_detached("save spend reading", move |s| match s.set_spend_reading(&id, &reading) {
        Err(pg_store::Error::NotFound) => Ok(()),
        other => other,
    });
    Ok(reading)
}
