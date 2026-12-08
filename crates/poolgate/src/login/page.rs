//! The small self-contained pages a sign-in callback listener answers the browser
//! with, and the plain-line reduction of provider text they show.

use axum::response::{IntoResponse, Response};
use http::{HeaderValue, StatusCode, header};
use pg_core::api::ApiErrorBody;

/// Headers of every callback page: nothing cached, no referrer leaking the code, no
/// script, no outside resource.
const PAGE_HEADERS: [(header::HeaderName, &str); 5] = [
    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
    (header::CACHE_CONTROL, "no-store"),
    (header::REFERRER_POLICY, "no-referrer"),
    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'"),
];

const STYLE: &str = "body{font-family:system-ui,sans-serif;max-width:32rem;margin:4rem auto;padding:0 1rem;\
color:#1f2933;background:#fff}h1{font-size:1.3rem}p{line-height:1.5}.ok{color:#166534}.ko{color:#991b1b}\
@media (prefers-color-scheme:dark){body{color:#e4e7eb;background:#111827}.ok{color:#86efac}.ko{color:#fca5a5}}";

pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// `text` on one plain line of at most `max` characters: control characters become
/// spaces, runs of whitespace one space, and a cut line ends with `…`.
pub(crate) fn safe_line(text: &str, max: usize) -> String {
    let line = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut cut: String = line.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// What the provider said when it refused a sign-in: `error (description)`, the error cut
/// to 80 characters and the description to 200.
pub(crate) fn provider_line(error: &str, description: Option<&str>) -> String {
    let error = safe_line(error, 80);
    match description.map(|d| safe_line(d, 200)).filter(|d| !d.is_empty()) {
        Some(d) => format!("{error} ({d})"),
        None => error,
    }
}

/// A complete page: a heading and one paragraph, both escaped here.
pub(crate) fn page(status: StatusCode, success: bool, title: &str, text: &str) -> Response {
    let class = if success { "ok" } else { "ko" };
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{title} – poolgate</title>\
<style>{STYLE}</style></head><body><h1 class=\"{class}\">{title}</h1><p>{text}</p></body></html>",
        title = escape(title),
        text = escape(text),
    );
    let mut res = (status, html).into_response();
    for (name, value) in PAGE_HEADERS {
        res.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    res
}

/// The page for a state that is missing or not this sign-in's.
pub(crate) fn wrong_state() -> Response {
    page(
        StatusCode::BAD_REQUEST,
        false,
        "Invalid request",
        "This address does not belong to the sign-in in progress. Start the sign-in again from poolgate.",
    )
}

/// The page for a callback that carries neither a code nor an error.
pub(crate) fn no_code() -> Response {
    page(StatusCode::BAD_REQUEST, false, "Invalid request", "This address carries no authorization code.")
}

pub(crate) fn not_found() -> Response {
    page(StatusCode::NOT_FOUND, false, "Not found", "This address only takes the return of a sign-in.")
}

pub(crate) fn method_not_allowed() -> Response {
    page(StatusCode::METHOD_NOT_ALLOWED, false, "Method not allowed", "This address only answers GET requests.")
}

/// The page of a sign-in that stored `account_name`.
pub(crate) fn success(account_name: &str) -> Response {
    page(
        StatusCode::OK,
        true,
        "Account signed in",
        &format!("The account \"{account_name}\" is signed in to poolgate. You can close this tab."),
    )
}

/// The page of a sign-in that failed with `error`.
pub(crate) fn failure(status: StatusCode, error: &ApiErrorBody) -> Response {
    page(status, false, "Sign-in failed", &failure_reason(error))
}

/// Why a sign-in failed, from the API error it ended with.
pub(crate) fn failure_reason(error: &ApiErrorBody) -> String {
    match error.code.as_str() {
        "account_mismatch" => match &error.signed_in_as {
            Some(other) => format!(
                "The browser was signed in to the account \"{}\", not to the one to sign in again. The credentials of \
                 \"{}\" were renewed; switch accounts in the browser, then start again.",
                other.name, other.name
            ),
            None => "The browser was signed in to an account poolgate does not know, not to the one to sign in again. \
                     Nothing was stored; switch accounts in the browser, then start again."
                .to_owned(),
        },
        "sign_in_refused" => match error.detail.as_deref().filter(|d| !d.is_empty()) {
            Some(said) => format!("The sign-in was refused: {said}"),
            None => "The sign-in was refused.".to_owned(),
        },
        "cancelled" => "This sign-in was cancelled. Start it again from poolgate.".to_owned(),
        "invalid_grant" => {
            "The service refused this authorization code. Start the sign-in again from poolgate.".to_owned()
        }
        "not_found" => "This sign-in no longer exists or has expired. Start it again from poolgate.".to_owned(),
        "upstream_error" => "The service could not complete the sign-in. Try again in a moment.".to_owned(),
        _ => format!("The sign-in failed ({}).", error.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_text_is_one_bounded_plain_line() {
        assert_eq!(safe_line("  access\n\tdenied\u{7}  now ", 80), "access denied now");
        let long = safe_line(&"x".repeat(300), 200);
        assert_eq!(long.chars().count(), 200);
        assert!(long.ends_with('…'));
        assert_eq!(provider_line("access_denied", Some("The user said\nno")), "access_denied (The user said no)");
        assert_eq!(provider_line(&"e".repeat(100), Some("  ")).chars().count(), 80);
    }

    #[test]
    fn pages_are_escaped_and_locked_down() {
        let res = success("<b>alpha</b>");
        assert_eq!(res.status(), StatusCode::OK);
        let h = res.headers();
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert_eq!(h[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(h[header::CONTENT_SECURITY_POLICY], "default-src 'none'; style-src 'unsafe-inline'");
        assert_eq!(wrong_state().status(), StatusCode::BAD_REQUEST);
        assert_eq!(escape("<b>\"x\"&'"), "&lt;b&gt;&quot;x&quot;&amp;&#39;");
    }

    #[tokio::test]
    async fn pages_are_in_english() {
        let body = axum::body::to_bytes(success("<b>alpha</b>").into_body(), 1 << 16).await.unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("lang=\"en\"") && html.contains("Account signed in"), "{html}");
        assert!(html.contains("&lt;b&gt;alpha&lt;/b&gt;"), "{html}");
    }
}
