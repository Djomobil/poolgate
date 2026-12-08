//! The mock's in-memory world: accounts, issued codes and tokens, recorded requests.

use std::collections::HashMap;

use sha2::{Digest, Sha256};

use crate::{MockAccount, MockAuthorize, MockFault, SeenRequest};

pub(crate) const FIVE_HOURS: i64 = 5 * 3600;
pub(crate) const SEVEN_DAYS: i64 = 7 * 86_400;

#[derive(Debug)]
pub(crate) struct AccountRec {
    pub acct: MockAccount,
    pub access: Option<String>,
    pub refresh: Option<String>,
    pub fault: Option<(MockFault, u32)>,
    /// Number of token pairs issued so far.
    pub seq: u64,
}

impl AccountRec {
    /// Counts one hit of the pending fault; the last one clears it.
    pub fn spend_fault(&mut self) {
        if let Some((_, n)) = self.fault.as_mut() {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.fault = None;
            }
        }
    }

    /// Buckets whose reset time has passed start over.
    pub fn roll(&mut self, now: i64) {
        if now >= self.acct.resets_5h_at {
            self.acct.utilization_5h = 0.0;
            self.acct.resets_5h_at = now + FIVE_HOURS;
        }
        if now >= self.acct.resets_7d_at {
            self.acct.utilization_7d = 0.0;
            self.acct.utilization_7d_fable = 0.0;
            self.acct.resets_7d_at = now + SEVEN_DAYS;
        }
    }
}

#[derive(Debug)]
pub(crate) struct CodeRec {
    pub name: String,
    pub state: String,
    pub challenge: String,
    /// The `redirect_uri` the code was issued under; `None` accepts any at the exchange.
    pub redirect_uri: Option<String>,
}

/// A uuid derived from the account name, so a restarted mock presents the same identities.
pub(crate) fn stable_uuid(kind: &str, name: &str) -> String {
    let digest = Sha256::digest(format!("pg-mock/{kind}/{name}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid().to_string()
}

#[derive(Debug, Default)]
pub(crate) struct MockState {
    pub accounts: Vec<AccountRec>,
    /// Codes issued and not yet exchanged; an exchanged code is removed.
    pub codes: HashMap<String, CodeRec>,
    pub by_access: HashMap<String, String>,
    pub by_refresh: HashMap<String, String>,
    pub seen: Vec<SeenRequest>,
    /// Token calls still to answer with a 503.
    pub token_failures: u32,
    pub token_delay: std::time::Duration,
    pub token_calls: u32,
    pub stream_pause: Option<std::time::Duration>,
    /// `refresh_token_expires_in` stated by the token endpoint; `None` omits it.
    pub refresh_token_lifetime: Option<i64>,
    /// Usage calls still to answer with `usage_fail_status`.
    pub usage_failures: u32,
    pub usage_fail_status: u16,
    pub usage_calls: u32,
    /// How the authorize page answers without a click; `None` shows the page.
    pub authorize: Option<MockAuthorize>,
    /// Session id to the account that served its last message and how many messages in a
    /// row it served: what the prompt cache of that session holds.
    pub cache_turns: HashMap<String, (String, u32)>,
    /// The ChatGPT sign-in and backend.
    pub codex: crate::codex::CodexWorld,
    /// The OpenRouter-like backend.
    pub openrouter: crate::openrouter::OpenRouterWorld,
}

impl MockState {
    pub fn rec_mut(&mut self, name: &str) -> Option<&mut AccountRec> {
        self.accounts.iter_mut().find(|r| r.acct.name == name)
    }

    pub fn has(&self, name: &str) -> bool {
        self.accounts.iter().any(|r| r.acct.name == name)
    }

    pub fn add_account(&mut self, name: &str, now: i64) -> MockAccount {
        if let Some(r) = self.rec_mut(name) {
            return r.acct.clone();
        }
        let acct = MockAccount {
            name: name.to_string(),
            email: format!("{name}@mock.test"),
            account_uuid: stable_uuid("account", name),
            org_uuid: stable_uuid("org", name),
            tier: "default_claude_max_20x".to_string(),
            utilization_5h: 0.0,
            utilization_7d: 0.0,
            resets_5h_at: now + FIVE_HOURS,
            resets_7d_at: now + SEVEN_DAYS,
            cost_per_request: 0.002,
            session_window: true,
            utilization_7d_fable: 0.0,
            overage_rejected: false,
        };
        self.accounts.push(AccountRec { acct: acct.clone(), access: None, refresh: None, fault: None, seq: 0 });
        acct
    }

    /// Issues a new token pair; the previous access and refresh tokens die.
    pub fn issue_pair(&mut self, name: &str) -> Option<(String, String)> {
        let rec = self.accounts.iter_mut().find(|r| r.acct.name == name)?;
        rec.seq += 1;
        let at = format!("mock-at-{name}-{}", rec.seq);
        let rt = format!("mock-rt-{name}-{}", rec.seq);
        let old_at = rec.access.replace(at.clone());
        let old_rt = rec.refresh.replace(rt.clone());
        if matches!(rec.fault, Some((MockFault::Unauthorized, _))) {
            rec.fault = None;
        }
        if let Some(old) = old_at {
            self.by_access.remove(&old);
        }
        if let Some(old) = old_rt {
            self.by_refresh.remove(&old);
        }
        self.by_access.insert(at.clone(), name.to_string());
        self.by_refresh.insert(rt.clone(), name.to_string());
        Some((at, rt))
    }

    pub fn revoke_refresh(&mut self, name: &str) {
        if let Some(rt) = self.rec_mut(name).and_then(|r| r.refresh.take()) {
            self.by_refresh.remove(&rt);
        }
    }

    /// Returns the code, or `None` for an unknown account.
    pub fn issue_code(
        &mut self,
        name: &str,
        state: &str,
        challenge: &str,
        redirect_uri: Option<&str>,
    ) -> Option<String> {
        if !self.has(name) {
            return None;
        }
        let code = format!("mock-code-{}", uuid::Uuid::new_v4().simple());
        self.codes.insert(
            code.clone(),
            CodeRec {
                name: name.to_string(),
                state: state.to_string(),
                challenge: challenge.to_string(),
                redirect_uri: redirect_uri.map(str::to_string),
            },
        );
        Some(code)
    }
}
