//! Upstream answers that refuse the account itself rather than the request.

use serde_json::Value;

/// `error.details.error_code` values naming a refusal of the account: another request on
/// the same account gets the same answer until its owner acts.
pub const ACCOUNT_REFUSAL_CODES: [&str; 6] = [
    "verification_required",
    "account_on_hold",
    "organization_on_hold",
    "organization_disabled",
    "restricted_regime_endpoint",
    "ip_not_in_allowed_range",
];

/// Answers that carry no code, only one of these messages.
const LEGACY_MESSAGES: [(&str, &str); 2] = [
    ("this organization has been disabled", "organization_disabled"),
    ("identity verification is required", "verification_required"),
];

/// The refusal code of an upstream 400 or 403 error body, or `None` when the answer is
/// about the request (or is not JSON).
pub fn account_refusal_code(status: u16, body: &[u8]) -> Option<&'static str> {
    if status != 400 && status != 403 {
        return None;
    }
    let v: Value = serde_json::from_slice(body).ok()?;
    let error = v.get("error")?;
    match error.pointer("/details/error_code") {
        Some(Value::String(code)) => ACCOUNT_REFUSAL_CODES.iter().copied().find(|c| c == code),
        Some(_) => None,
        None if status == 400 => {
            let message = error.get("message").and_then(Value::as_str)?.trim().to_ascii_lowercase();
            LEGACY_MESSAGES.iter().find(|(m, _)| message.starts_with(m)).map(|(_, c)| *c)
        }
        None => None,
    }
}

/// Whether a 403 of an API-key upstream refuses the account for spent money: its
/// `error.type` is `billing_error` or `permission_error` and its message mentions a budget
/// or a limit. Any other 403 (a guardrail on the request) is about the request.
pub fn paid_budget_refusal(body: &[u8]) -> bool {
    let Ok(v) = serde_json::from_slice::<Value>(body) else { return false };
    let Some(error) = v.get("error") else { return false };
    let kind_matches = matches!(error.get("type").and_then(Value::as_str), Some("billing_error" | "permission_error"));
    let message = error.get("message").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    kind_matches && (message.contains("budget") || message.contains("limit"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(v: Value) -> Vec<u8> {
        serde_json::to_vec(&v).unwrap()
    }

    #[test]
    fn paid_budget_refusals() {
        let e = |t: &str, m: &str| body(serde_json::json!({"error": {"type": t, "message": m}}));
        assert!(paid_budget_refusal(&e("billing_error", "Key budget exceeded")));
        assert!(paid_budget_refusal(&e("permission_error", "Daily LIMIT reached")));
        assert!(!paid_budget_refusal(&e("permission_error", "Blocked by guardrail")));
        assert!(!paid_budget_refusal(&e("invalid_request_error", "budget")));
        assert!(!paid_budget_refusal(b"<html>"));
    }

    #[test]
    fn codes_and_legacy_messages() {
        let coded = |c: &str| {
            body(
                serde_json::json!({"type":"error","error":{"type":"permission_error","message":"x","details":{"error_code":c}}}),
            )
        };
        assert_eq!(account_refusal_code(400, &coded("account_on_hold")), Some("account_on_hold"));
        assert_eq!(account_refusal_code(403, &coded("verification_required")), Some("verification_required"));
        assert_eq!(account_refusal_code(400, &coded("something_else")), None);
        assert_eq!(account_refusal_code(500, &coded("account_on_hold")), None);
        let legacy = body(serde_json::json!({"error":{"message":"This organization has been disabled."}}));
        assert_eq!(account_refusal_code(400, &legacy), Some("organization_disabled"));
        assert_eq!(account_refusal_code(403, &legacy), None);
        let plain = body(
            serde_json::json!({"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: too large"}}),
        );
        assert_eq!(account_refusal_code(400, &plain), None);
        assert_eq!(account_refusal_code(400, b"<html>"), None);
    }
}
