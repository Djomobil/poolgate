//! Header filtering for both directions of a forwarded request.

use std::collections::HashSet;

use http::header::{ACCEPT_ENCODING, AUTHORIZATION, CONNECTION};
use http::{HeaderMap, HeaderName, HeaderValue};

use crate::UpstreamAuth;

/// The header a ChatGPT attempt names its account with; poolgate sets it, the client's is dropped.
const CHATGPT_ACCOUNT_ID: &str = "chatgpt-account-id";

/// Headers that describe one connection, not the message: never relayed either way.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "http2-settings",
];

/// Request headers that carry the client's own credentials.
const CLIENT_CREDENTIALS: &[&str] = &["authorization", "x-api-key", "proxy-authorization", "cookie"];

/// Request headers that a proxy or a CDN in front of poolgate adds: they describe the way
/// to poolgate, not the request, and do not go further.
const FORWARDING: &[&str] = &[
    "forwarded",
    "via",
    "x-real-ip",
    "true-client-ip",
    "cdn-loop",
    "x-forwarded",
    "x-original-forwarded-for",
    "x-client-ip",
    "x-cluster-client-ip",
    "x-arr-clientip",
];

/// Name prefixes of the headers such a proxy or CDN adds; `tailscale-user-` carries the
/// identity of the person behind `tailscale serve`.
const FORWARDING_PREFIXES: &[&str] =
    &["x-forwarded-", "cf-", "fly-", "x-vercel-", "fastly-", "x-azure-", "x-envoy-", "tailscale-user-"];

/// Request headers the upstream connection sets for itself. The client's `accept-encoding`
/// is replaced by `ACCEPT_IDENTITY`.
const REQUEST_TRANSPORT: &[&str] = &["accept-encoding", "host", "content-length"];

/// Every forwarded request asks for an uncompressed answer: the usage is read from the
/// bytes as they pass, and a request with no `accept-encoding` at all lets the upstream
/// pick any content coding.
const ACCEPT_IDENTITY: &str = "identity";

/// Header names listed by the `Connection` header(s), lowercased.
fn connection_named(headers: &HeaderMap) -> HashSet<String> {
    headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

fn is_hop_by_hop(name: &HeaderName, named: &HashSet<String>) -> bool {
    let n = name.as_str();
    HOP_BY_HOP.contains(&n) || named.contains(n)
}

fn dropped_from_request(name: &HeaderName, named: &HashSet<String>) -> bool {
    let n = name.as_str();
    is_hop_by_hop(name, named)
        || CLIENT_CREDENTIALS.contains(&n)
        || FORWARDING.contains(&n)
        || FORWARDING_PREFIXES.iter().any(|p| n.starts_with(p))
        || REQUEST_TRANSPORT.contains(&n)
}

/// Copies every value of every header `keep` accepts, repeated headers included.
fn filtered(src: &HeaderMap, keep: impl Fn(&HeaderName) -> bool) -> HeaderMap {
    let mut out = HeaderMap::with_capacity(src.len());
    for (name, value) in src.iter() {
        if keep(name) {
            out.append(name.clone(), value.clone());
        }
    }
    out
}

/// The `authorization` value for a bearer, marked sensitive so it is never shown in debug output.
pub(crate) fn bearer_value(bearer: &str) -> Option<HeaderValue> {
    let mut v = HeaderValue::from_str(&format!("Bearer {bearer}")).ok()?;
    v.set_sensitive(true);
    Some(v)
}

pub(crate) fn upstream_request_headers(client: &HeaderMap, bearer: &str) -> HeaderMap {
    let named = connection_named(client);
    let mut out = filtered(client, |n| !dropped_from_request(n, &named));
    out.insert(ACCEPT_ENCODING, HeaderValue::from_static(ACCEPT_IDENTITY));
    match bearer_value(bearer) {
        Some(v) => {
            out.insert(AUTHORIZATION, v);
        }
        None => tracing::warn!("the account bearer is not a valid header value; request sent without authorization"),
    }
    out
}

/// A credential header value, marked sensitive so it is never shown in debug output.
fn secret_value(text: &str) -> Option<HeaderValue> {
    let mut v = HeaderValue::from_str(text).ok()?;
    v.set_sensitive(true);
    Some(v)
}

/// The client's headers filtered as for `upstream_request_headers`, plus
/// `accept-encoding: identity` and the credential of `auth`, and nothing else. `None` when
/// the credential is not a valid header value.
pub(crate) fn target_request_headers(client: &HeaderMap, auth: &UpstreamAuth) -> Option<HeaderMap> {
    let named = connection_named(client);
    let chatgpt = matches!(auth, UpstreamAuth::ChatGpt { .. });
    let mut out =
        filtered(client, |n| !dropped_from_request(n, &named) && !(chatgpt && n.as_str() == CHATGPT_ACCOUNT_ID));
    out.insert(ACCEPT_ENCODING, HeaderValue::from_static(ACCEPT_IDENTITY));
    match auth {
        UpstreamAuth::Bearer(token) => {
            out.insert(AUTHORIZATION, bearer_value(token)?);
        }
        UpstreamAuth::ChatGpt { access_token, account_id } => {
            out.insert(AUTHORIZATION, bearer_value(access_token)?);
            out.insert(HeaderName::from_static(CHATGPT_ACCOUNT_ID), HeaderValue::from_str(account_id).ok()?);
        }
        UpstreamAuth::XApiKey(key) => {
            out.insert(HeaderName::from_static("x-api-key"), secret_value(key)?);
        }
    }
    Some(out)
}

pub(crate) fn client_response_headers(upstream: &HeaderMap) -> HeaderMap {
    let named = connection_named(upstream);
    filtered(upstream, |n| !is_hop_by_hop(n, &named) && n != http::header::CONTENT_LENGTH)
}
