//! Where one attempt goes and with which credential, and the body it carries.

use std::fmt;

use bytes::Bytes;
use pg_core::body::AccountUuidSlot;
use pg_core::{Account, AccountKind, AuthScheme, Provider};

use crate::{Endpoints, Error, Result};

/// The credential an attempt carries upstream. `Debug` shows no secret.
#[derive(Clone, PartialEq, Eq)]
pub enum UpstreamAuth {
    /// `authorization: Bearer <token>`: an Anthropic access token or a bearer API key.
    Bearer(String),
    /// `authorization: Bearer <access_token>` and `chatgpt-account-id: <account_id>`.
    ChatGpt { access_token: String, account_id: String },
    /// `x-api-key: <key>`.
    XApiKey(String),
}

impl fmt::Debug for UpstreamAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            Self::ChatGpt { account_id, .. } => write!(f, "ChatGpt(<redacted>, {account_id})"),
            Self::XApiKey(_) => f.write_str("XApiKey(<redacted>)"),
        }
    }
}

/// The base URL and the credential of one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamTarget {
    /// No trailing slash needed; the forwarded path is appended to it.
    pub base: String,
    pub auth: UpstreamAuth,
}

impl UpstreamTarget {
    /// The target of `account`, with `credential` its access token or API key:
    /// anthropic/oauth goes to `endpoints.api_base`, codex/oauth to
    /// `endpoints.codex.api_base`, an API-key account to its `upstream_base`. `Malformed`
    /// for an API-key account without its configuration, or of a provider other than
    /// anthropic.
    pub fn for_account(endpoints: &Endpoints, account: &Account, credential: &str) -> Result<Self> {
        let credential = credential.to_owned();
        match (account.kind, account.provider) {
            (AccountKind::Oauth, Provider::Anthropic) => {
                Ok(Self { base: endpoints.api_base.clone(), auth: UpstreamAuth::Bearer(credential) })
            }
            (AccountKind::Oauth, Provider::Codex) => Ok(Self {
                base: endpoints.codex.api_base.clone(),
                auth: UpstreamAuth::ChatGpt { access_token: credential, account_id: account.account_uuid.clone() },
            }),
            (AccountKind::ApiKey, Provider::Anthropic) => {
                let api = account
                    .api
                    .as_ref()
                    .ok_or_else(|| Error::Malformed(format!("API-key account {} has no configuration", account.id)))?;
                let auth = match api.auth_scheme {
                    AuthScheme::Bearer => UpstreamAuth::Bearer(credential),
                    AuthScheme::XApiKey => UpstreamAuth::XApiKey(credential),
                };
                Ok(Self { base: api.upstream_base.clone(), auth })
            }
            (AccountKind::ApiKey, Provider::Codex) => Err(Error::Malformed(format!(
                "account {} is a codex API-key account, which poolgate does not serve",
                account.id
            ))),
        }
    }
}

/// The body of one attempt on `account`, from the original bytes: the account-uuid rewrite
/// for anthropic/oauth, the bytes as they are for codex. An API-key account gets its
/// `model_map` applied to the top-level `model`, then its `strip_request_fields` removed,
/// every other byte kept; the uuid rewrite never applies to it. `Malformed` for an API-key
/// account without its configuration.
pub fn outgoing_body(original: &Bytes, account: &Account, uuid_slot: Option<AccountUuidSlot>) -> Result<Bytes> {
    match (account.kind, account.provider) {
        (AccountKind::Oauth, Provider::Anthropic) => Ok(uuid_slot
            .and_then(|slot| slot.rewrite(original, &account.account_uuid))
            .map_or_else(|| original.clone(), Bytes::from)),
        (AccountKind::Oauth, Provider::Codex) => Ok(original.clone()),
        (AccountKind::ApiKey, _) => match &account.api {
            Some(api) => Ok(crate::rewrite::api_key_body(original, &api.model_map, &api.strip_request_fields)),
            None => Err(Error::Malformed(format!("API-key account {} has no configuration", account.id))),
        },
    }
}
