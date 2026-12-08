//! What a pasted sign-in value is: `code#state` from the code page, a bare code, or the
//! whole address the browser was sent to.

use pg_upstream::RedirectKind;
use url::Url;

use super::page;

/// Why a pasted value cannot be exchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PasteError {
    /// Empty, or `code#state` with an empty side.
    BadFormat,
    /// The sign-in link itself, not where it leads.
    AuthorizeLink,
    /// An address with neither a code nor an error.
    NoCode,
    /// An address with no state.
    NoState,
    /// A state of another sign-in.
    StateMismatch,
    /// An address carrying the provider's refusal, reduced to one plain line.
    Refused(String),
}

/// A code to exchange and the redirect it was issued under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Pasted {
    pub code: String,
    pub redirect: RedirectKind,
    /// Whether the value carried a state, checked against the sign-in's: false for a bare code.
    pub state_checked: bool,
}

/// Reads `input` for the sign-in whose state is `expected_state`, whose loopback port is
/// `loopback_port` and whose authorize endpoint is `authorize_url`.
///
/// An address on `localhost` or `127.0.0.1` at the loopback port is a loopback code; any
/// other address, `code#state` and a bare code are code-page codes. A bare code carries no
/// state to check (`state_checked` is false): PKCE binds it to this sign-in's verifier, and
/// the caller decides whether that is enough.
pub(super) fn read(
    input: &str,
    expected_state: &str,
    loopback_port: Option<u16>,
    authorize_url: &str,
) -> Result<Pasted, PasteError> {
    let t = input.trim();
    if t.is_empty() {
        return Err(PasteError::BadFormat);
    }
    if let Some(url) = as_url(t) {
        return read_url(&url, expected_state, loopback_port, authorize_url);
    }
    if let Some((code, state)) = t.split_once('#') {
        let (code, state) = (code.trim(), state.trim());
        if code.is_empty() || state.is_empty() {
            return Err(PasteError::BadFormat);
        }
        if state != expected_state {
            return Err(PasteError::StateMismatch);
        }
        return Ok(Pasted { code: code.to_owned(), redirect: RedirectKind::CodePage, state_checked: true });
    }
    Ok(Pasted { code: t.to_owned(), redirect: RedirectKind::CodePage, state_checked: false })
}

/// The value as an address: anything with a scheme, or a loopback address whose scheme the
/// browser's address bar hid.
fn as_url(t: &str) -> Option<Url> {
    let with_scheme = match t.find("://") {
        Some(i) => {
            let scheme = &t[..i];
            let valid = scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
            valid.then(|| t.to_owned())
        }
        None => {
            let lower = t.to_ascii_lowercase();
            let rest = lower.strip_prefix("localhost:").or_else(|| lower.strip_prefix("127.0.0.1:"))?;
            let digits = rest.chars().take_while(char::is_ascii_digit).count();
            (digits > 0 && rest[digits..].starts_with('/')).then(|| format!("http://{t}"))
        }
    }?;
    Url::parse(&with_scheme).ok()
}

fn read_url(
    url: &Url,
    expected_state: &str,
    loopback_port: Option<u16>,
    authorize_url: &str,
) -> Result<Pasted, PasteError> {
    if is_authorize_link(url, authorize_url) {
        return Err(PasteError::AuthorizeLink);
    }
    let param = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    let code = param("code").filter(|c| !c.is_empty());
    let error = param("error").filter(|e| !e.is_empty());
    if code.is_none() && error.is_none() {
        return Err(PasteError::NoCode);
    }
    let Some(state) = param("state").filter(|s| !s.is_empty()) else {
        return Err(PasteError::NoState);
    };
    if state != expected_state {
        return Err(PasteError::StateMismatch);
    }
    if let Some(error) = error {
        return Err(PasteError::Refused(page::provider_line(&error, param("error_description").as_deref())));
    }
    let loopback = url.scheme() == "http"
        && matches!(url.host_str(), Some("localhost" | "127.0.0.1"))
        && loopback_port.is_some_and(|p| url.port_or_known_default() == Some(p));
    let redirect = if loopback { RedirectKind::Loopback } else { RedirectKind::CodePage };
    Ok(Pasted { code: code.unwrap_or_default(), redirect, state_checked: true })
}

/// Whether `url` is the sign-in link rather than where it leads: the authorize endpoint
/// itself, or an address carrying the authorize request's own parameters.
fn is_authorize_link(url: &Url, authorize_url: &str) -> bool {
    let same_endpoint = Url::parse(authorize_url).is_ok_and(|a| {
        a.origin() == url.origin() && a.path().trim_end_matches('/') == url.path().trim_end_matches('/')
    });
    same_endpoint || url.query_pairs().any(|(k, _)| matches!(&*k, "code_challenge" | "response_type" | "client_id"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATE: &str = "st4te";
    const AUTHORIZE: &str = "https://claude.ai/oauth/authorize";

    fn r(input: &str) -> Result<Pasted, PasteError> {
        read(input, STATE, Some(54321), AUTHORIZE)
    }

    fn code_page(code: &str) -> Result<Pasted, PasteError> {
        Ok(Pasted { code: code.into(), redirect: RedirectKind::CodePage, state_checked: true })
    }

    fn loopback(code: &str) -> Result<Pasted, PasteError> {
        Ok(Pasted { code: code.into(), redirect: RedirectKind::Loopback, state_checked: true })
    }

    #[test]
    fn code_and_state_and_bare_codes() {
        assert_eq!(r(" abc#st4te "), code_page("abc"));
        assert_eq!(r("abc#other"), Err(PasteError::StateMismatch));
        for bad in ["", "   ", "abc#", "#st4te", " # "] {
            assert_eq!(r(bad), Err(PasteError::BadFormat), "{bad:?}");
        }
        assert_eq!(
            r("bare-code"),
            Ok(Pasted { code: "bare-code".into(), redirect: RedirectKind::CodePage, state_checked: false })
        );
    }

    #[test]
    fn a_codex_callback_address_carries_its_state() {
        let codex_authorize = "https://auth.openai.com/oauth/authorize";
        let read_codex = |input: &str| read(input, STATE, Some(1455), codex_authorize);
        assert_eq!(read_codex("http://localhost:1455/auth/callback?code=c1&scope=openid&state=st4te"), loopback("c1"));
        assert_eq!(read_codex("localhost:1455/auth/callback?code=c1&state=st4te"), loopback("c1"));
        assert_eq!(
            read_codex("http://localhost:1455/auth/callback?code=c1&state=nope"),
            Err(PasteError::StateMismatch)
        );
        assert!(!read_codex("c1").unwrap().state_checked);
        let link = format!("{codex_authorize}?response_type=code&client_id=app_x&state={STATE}");
        assert_eq!(read_codex(&link), Err(PasteError::AuthorizeLink));
    }

    #[test]
    fn callback_addresses() {
        assert_eq!(r("http://localhost:54321/callback?code=c1&state=st4te"), loopback("c1"));
        assert_eq!(r("http://127.0.0.1:54321/callback?code=c1&state=st4te"), loopback("c1"));
        assert_eq!(r("localhost:54321/callback?code=c1&state=st4te"), loopback("c1"));
        assert_eq!(r("127.0.0.1:54321/callback?code=c1&state=st4te"), loopback("c1"));
        // Another port, another host or another scheme is not this sign-in's listener.
        assert_eq!(r("http://localhost:54322/callback?code=c1&state=st4te"), code_page("c1"));
        assert_eq!(r("http://[::1]:54321/callback?code=c1&state=st4te"), code_page("c1"));
        assert_eq!(r("https://localhost:54321/callback?code=c1&state=st4te"), code_page("c1"));
        assert_eq!(r("https://console.anthropic.com/oauth/code/callback?code=c1&state=st4te"), code_page("c1"));
        // A sign-in without a loopback port has no loopback code.
        assert_eq!(
            read("http://localhost:54321/callback?code=c1&state=st4te", STATE, None, AUTHORIZE),
            code_page("c1")
        );

        assert_eq!(r("http://localhost:54321/callback?state=st4te"), Err(PasteError::NoCode));
        assert_eq!(r("http://localhost:54321/callback?code=c1"), Err(PasteError::NoState));
        assert_eq!(r("http://localhost:54321/callback?code=c1&state=nope"), Err(PasteError::StateMismatch));
        assert_eq!(
            r("http://localhost:54321/callback?error=access_denied&error_description=No%0Away&state=st4te"),
            Err(PasteError::Refused("access_denied (No way)".into()))
        );
        // The state is checked before the error is believed.
        assert_eq!(r("http://localhost:54321/callback?error=access_denied&state=x"), Err(PasteError::StateMismatch));
    }

    #[test]
    fn the_authorize_link_is_refused() {
        let link = format!(
            "{AUTHORIZE}?code=true&client_id=x&response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A54321%2Fcallback\
             &scope=a&code_challenge=c&code_challenge_method=S256&state={STATE}"
        );
        assert_eq!(r(&link), Err(PasteError::AuthorizeLink));
        assert_eq!(r(&format!("{AUTHORIZE}?code=true&state={STATE}")), Err(PasteError::AuthorizeLink));
        assert_eq!(
            read(
                &format!("http://127.0.0.1:9/oauth/authorize?code=true&code_challenge=c&state={STATE}"),
                STATE,
                Some(9),
                AUTHORIZE
            ),
            Err(PasteError::AuthorizeLink)
        );
    }
}
