//! An OpenRouter-like paid backend under `/openrouter/api`: the Anthropic Messages endpoint
//! with `usage.cost`, the generation lookup and the key reading.

use std::collections::HashMap;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::response::Response;
use bytes::Bytes;
use http::{HeaderMap, Method, Uri};
use serde_json::{Value, json};

use crate::routes::{PromptTokens, Reply, ReplyBody, bearer, error_body, into_response, json_response, usage};
use crate::{MockControl, MockOpenRouterFault, MockOpenRouterKey, RawRequest};

#[derive(Debug)]
pub(crate) struct KeyRec {
    pub key: MockOpenRouterKey,
    pub fault: Option<(MockOpenRouterFault, u32)>,
}

#[derive(Debug)]
pub(crate) struct Generation {
    /// The key that made it; only that key may read it.
    pub key: String,
    pub model: String,
    pub cost: f64,
    pub lookups: u32,
}

/// Everything the OpenRouter-like side of the mock holds.
#[derive(Debug, Default)]
pub(crate) struct OpenRouterWorld {
    pub keys: Vec<KeyRec>,
    pub generations: HashMap<String, Generation>,
    /// Lookups of a generation answered 404 before its cost is known.
    pub generation_lag: u32,
    pub generation_calls: u32,
    pub key_calls: u32,
    /// Every request this backend received.
    pub seen: Vec<RawRequest>,
}

impl OpenRouterWorld {
    pub fn rec_mut(&mut self, key: &str) -> Option<&mut KeyRec> {
        self.keys.iter_mut().find(|r| r.key.key == key)
    }

    pub fn add_key(&mut self, key: &str) -> MockOpenRouterKey {
        if let Some(r) = self.rec_mut(key) {
            return r.key.clone();
        }
        let k = MockOpenRouterKey {
            key: key.to_owned(),
            cost_per_request: 0.0125,
            cost_in_stream: false,
            limit: None,
            usage: 0.0,
            usage_daily: 0.0,
        };
        self.keys.push(KeyRec { key: k.clone(), fault: None });
        k
    }
}

fn auth_error() -> Value {
    error_body("authentication_error", "No cookie auth credentials found")
}

fn limit_remaining(k: &MockOpenRouterKey) -> Option<f64> {
    k.limit.map(|l| l - k.usage)
}

/// Faults, the key's own limit, then the answer of one served request.
fn serve(w: &mut OpenRouterWorld, key: &str, parsed: &Value, body_len: usize, pause: Duration) -> Reply {
    let Some(rec) = w.rec_mut(key) else {
        return Reply { status: 401, headers: Vec::new(), body: ReplyBody::Json(auth_error()) };
    };
    if let Some((fault, n)) = rec.fault {
        rec.fault = (n > 1).then_some((fault, n - 1));
        return match fault {
            MockOpenRouterFault::InsufficientCredits => Reply::error(
                402,
                "billing_error",
                "Insufficient credits. Add more using https://openrouter.ai/settings/credits",
            ),
            MockOpenRouterFault::BudgetExceeded => {
                Reply::error(403, "permission_error", "Key limit exceeded (daily budget)")
            }
            MockOpenRouterFault::Guardrail => {
                Reply::error(403, "permission_error", "This model is not permitted by the guardrails of this key")
            }
            MockOpenRouterFault::RateLimited => Reply {
                status: 429,
                headers: vec![("retry-after".into(), "3".into())],
                body: ReplyBody::Json(error_body("rate_limit_error", "Rate limit exceeded, retry shortly")),
            },
        };
    }
    if limit_remaining(&rec.key).is_some_and(|r| r <= 0.0) {
        return Reply::error(403, "permission_error", "Key limit exceeded (total limit)");
    }
    let cost = rec.key.cost_per_request;
    rec.key.usage += cost;
    rec.key.usage_daily += cost;
    let cost_in_stream = rec.key.cost_in_stream;
    let model = parsed.get("model").and_then(Value::as_str).unwrap_or("mock/model").to_owned();
    let id = format!("gen-{}", uuid::Uuid::new_v4().simple());
    w.generations.insert(id.clone(), Generation { key: key.to_owned(), model: model.clone(), cost, lookups: 0 });
    let tokens = usage(PromptTokens { input: (body_len / 4) as u64, creation: 0, read: 0 });
    let body = if parsed.get("stream").and_then(Value::as_bool) == Some(true) {
        let mut delta_usage = json!({"output_tokens": 40});
        if cost_in_stream {
            delta_usage["cost"] = json!(cost);
        }
        ReplyBody::Stream { id, model, usage: tokens, delta_usage, pause }
    } else {
        let mut with_cost = tokens;
        with_cost["cost"] = json!(cost);
        ReplyBody::Json(json!({
            "id": id,
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [{"type": "text", "text": "Hello from the paid mock."}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": with_cost,
        }))
    };
    Reply { status: 200, headers: Vec::new(), body }
}

pub(crate) async fn messages(
    State(ctl): State<MockControl>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut st = ctl.lock();
    let pause = st.stream_pause.unwrap_or(Duration::from_millis(15));
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let w = &mut st.openrouter;
    let key = bearer(&headers).map(str::to_owned);
    let reply = match &key {
        Some(k) => serve(w, k, &parsed, body.len(), pause),
        None => Reply { status: 401, headers: Vec::new(), body: ReplyBody::Json(auth_error()) },
    };
    let known = key.filter(|k| w.keys.iter().any(|r| &r.key.key == k));
    w.seen.push(RawRequest::new(known, &method, &uri, &headers, &body, reply.status));
    into_response(reply)
}

pub(crate) async fn generation(
    State(ctl): State<MockControl>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let mut st = ctl.lock();
    let w = &mut st.openrouter;
    w.generation_calls += 1;
    let lag = w.generation_lag;
    let key = bearer(&headers).filter(|k| w.keys.iter().any(|r| r.key.key == *k)).map(str::to_owned);
    let (status, body) = match (&key, q.get("id").and_then(|id| w.generations.get_mut(id))) {
        (None, _) => (401, json!({"error": {"code": 401, "message": "User not found."}})),
        (Some(k), Some(g)) if &g.key == k => {
            g.lookups += 1;
            if g.lookups <= lag {
                (404, json!({"error": {"code": 404, "message": "Generation not found"}}))
            } else {
                (200, json!({"data": {"id": q["id"], "model": g.model, "total_cost": g.cost, "usage": g.cost}}))
            }
        }
        _ => (404, json!({"error": {"code": 404, "message": "Generation not found"}})),
    };
    w.seen.push(RawRequest::new(key, &method, &uri, &headers, &[], status));
    json_response(status, &[], &body)
}

pub(crate) async fn key(State(ctl): State<MockControl>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let mut st = ctl.lock();
    let w = &mut st.openrouter;
    w.key_calls += 1;
    let token = bearer(&headers).map(str::to_owned);
    let found = token.as_deref().and_then(|t| w.keys.iter().find(|r| r.key.key == t)).map(|r| r.key.clone());
    let (status, body) = match &found {
        Some(k) => (
            200,
            json!({"data": {
                "label": "mock key",
                "limit": k.limit,
                "limit_remaining": limit_remaining(k),
                "usage": k.usage,
                "usage_daily": k.usage_daily,
                "usage_weekly": k.usage_daily,
                "usage_monthly": k.usage,
                "is_free_tier": false,
            }}),
        ),
        None => (401, json!({"error": {"code": 401, "message": "User not found."}})),
    };
    w.seen.push(RawRequest::new(found.map(|k| k.key), &method, &uri, &headers, &[], status));
    json_response(status, &[], &body)
}
