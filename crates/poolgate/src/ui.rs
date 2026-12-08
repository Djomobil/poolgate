//! The embedded web UI (crates/poolgate/ui). Debug builds read the folder from disk at
//! run time; release builds carry it in the binary.

use axum::body::Body;
use axum::response::Response;
use http::{HeaderValue, Method, StatusCode, header};

#[derive(rust_embed::RustEmbed)]
#[folder = "ui/"]
struct Assets;

const CSP: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; \
                   frame-ancestors 'none'";

/// The asset a request path names: `index.html` for `/`, `None` for a path that may not
/// name an asset.
fn asset_name(path: &str) -> Option<&str> {
    let p = path.trim_start_matches('/');
    if p.is_empty() {
        return Some("index.html");
    }
    let bad =
        p.contains('\\') || p.contains('\0') || p.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..");
    (!bad).then_some(p)
}

pub(crate) fn serve(method: &Method, path: &str) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return respond(StatusCode::METHOD_NOT_ALLOWED, "text/plain; charset=utf-8", b"method not allowed".to_vec());
    }
    let found = asset_name(path).and_then(|name| Assets::get(name).map(|f| (name.to_owned(), f)));
    let (name, file) = match found {
        Some(hit) => hit,
        None => match Assets::get("index.html") {
            Some(f) => ("index.html".to_owned(), f),
            None => {
                return respond(StatusCode::NOT_FOUND, "text/plain; charset=utf-8", b"web UI not found".to_vec());
            }
        },
    };
    let mime = mime_guess::from_path(&name).first_or_octet_stream();
    let content_type = match mime.type_() {
        mime_guess::mime::TEXT => format!("{mime}; charset=utf-8"),
        _ if mime.essence_str() == "application/javascript" => format!("{mime}; charset=utf-8"),
        _ => mime.to_string(),
    };
    respond(StatusCode::OK, &content_type, file.data.into_owned())
}

fn respond(status: StatusCode, content_type: &str, body: Vec<u8>) -> Response {
    let mut r = Response::new(Body::from(body));
    *r.status_mut() = status;
    let h = r.headers_mut();
    if let Ok(v) = HeaderValue::from_str(content_type) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_names() {
        assert_eq!(asset_name("/"), Some("index.html"));
        assert_eq!(asset_name(""), Some("index.html"));
        assert_eq!(asset_name("/app.js"), Some("app.js"));
        assert_eq!(asset_name("/css/site.css"), Some("css/site.css"));
        assert_eq!(asset_name("/../Cargo.toml"), None);
        assert_eq!(asset_name("/a/./b"), None);
        assert_eq!(asset_name("/a//b"), None);
        assert_eq!(asset_name("/a\\b"), None);
    }

    #[test]
    fn index_is_served_with_security_headers() {
        let r = serve(&Method::GET, "/");
        assert_eq!(r.status(), StatusCode::OK);
        let h = r.headers();
        assert_eq!(h[header::CACHE_CONTROL], "no-store");
        assert_eq!(h[header::X_FRAME_OPTIONS], "DENY");
        assert_eq!(h[header::CONTENT_SECURITY_POLICY], CSP);
        assert!(h[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/html"));

        let fallback = serve(&Method::GET, "/accounts/unknown-page");
        assert_eq!(fallback.status(), StatusCode::OK);
        assert!(fallback.headers()[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/html"));

        assert_eq!(serve(&Method::POST, "/").status(), StatusCode::METHOD_NOT_ALLOWED);
    }
}
