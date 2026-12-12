//! `GET <device URL>/api/hello`: whether the server answers and knows the key.

use std::error::Error as _;
use std::time::Duration;

use pg_core::api::HelloResponse;

use super::device::DeviceUrl;

/// How long the server may take to answer.
pub const HELLO_WAIT: Duration = Duration::from_secs(5);
/// Largest answer read from the server; a poolgate's are a few hundred bytes.
pub(super) const MAX_ANSWER_BYTES: usize = 64 << 10;

/// What the server answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hello {
    /// 200 naming the server version and the key.
    Known { version: String, key: String },
    /// 200 whose body is not poolgate's hello: another web server, or a network's sign-in
    /// page, answers at that address.
    NotPoolgate,
    /// 400 with a poolgate error: the key is unknown or disabled.
    UnknownKey,
    /// 403 or 429 with a poolgate error: the server knows the key but refuses it from this
    /// computer's address now (outside the key's allowed sources, or locked out after
    /// failed authentications). `message` is the server's, made safe to print.
    Refused { status: u16, message: String },
    /// The admin listener's answer to a device path: the URL names the web UI's address.
    AdminListener,
    /// Any other status.
    Status(u16),
    /// An answer larger than `MAX_ANSWER_BYTES`: not a poolgate's.
    TooLarge,
    /// No answer; the text never holds the URL.
    Unreachable(String),
}

impl Hello {
    pub fn passed(&self) -> bool {
        matches!(self, Hello::Known { .. })
    }

    /// One line describing the answer.
    pub fn describe(&self) -> String {
        match self {
            Hello::Known { version, key } => format!("the server answers: poolgate {version}, key \"{key}\""),
            Hello::NotPoolgate => {
                "something answers HTTP 200 there, but not as poolgate does: another web server, or a network's \
                 sign-in page"
                    .to_owned()
            }
            Hello::UnknownKey => "the server does not know this key or it is disabled".to_owned(),
            Hello::Refused { status, message } => format!("the server refuses this key from here (HTTP {status}): {message}"),
            Hello::AdminListener => {
                "this is the address of the poolgate web UI (the admin listener); devices use the server's device listener, \
                 port 8080 by default"
                    .to_owned()
            }
            Hello::Status(n) => format!("the server answered HTTP {n}"),
            Hello::TooLarge => {
                format!("the server's answer is larger than {} KiB, which no poolgate sends", MAX_ANSWER_BYTES >> 10)
            }
            Hello::Unreachable(why) => format!("the server cannot be reached: {why}"),
        }
    }
}

/// Asks the server, with User-Agent poolgate/<version>, waiting at most `HELLO_WAIT`.
pub fn hello(device: &DeviceUrl) -> Hello {
    let mut answers = hello_all(std::slice::from_ref(device), HELLO_WAIT, |_| false);
    answers.pop().unwrap_or_else(|| Hello::Unreachable("no answer".to_owned()))
}

/// Asks the servers of `devices`, each exchange bounded by `wait`, and returns their answers
/// in the order of `devices`. Every https address is asked at once; an http address, which
/// carries the device key in clear, is asked only once every answer before it is in and
/// none of them was enough, so the key goes to it only when no address before it settled
/// the matter. After each answer taken in that order, `enough` sees the answers so far;
/// once it says they are enough, the others are not asked and the list ends there. The
/// runtime is shut down without waiting for the exchanges still running, a name lookup
/// included.
pub fn hello_all(devices: &[DeviceUrl], wait: Duration, mut enough: impl FnMut(&[Hello]) -> bool) -> Vec<Hello> {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            return devices
                .iter()
                .map(|_| Hello::Unreachable(format!("cannot start the HTTP runtime ({e})")))
                .collect();
        }
    };
    let client = match runtime.block_on(async { http_client(wait) }) {
        Ok(c) => c,
        Err(why) => return devices.iter().map(|_| Hello::Unreachable(why.clone())).collect(),
    };
    let answers = runtime.block_on(async {
        let spawn = |d: &DeviceUrl| tokio::spawn(ask(client.clone(), d.clone(), wait));
        let mut tasks: Vec<_> = devices.iter().map(|d| d.is_https().then(|| spawn(d))).collect();
        let mut answers = Vec::with_capacity(tasks.len());
        for (device, task) in devices.iter().zip(tasks.iter_mut()) {
            let task = task.take().unwrap_or_else(|| spawn(device));
            answers.push(task.await.unwrap_or_else(|e| Hello::Unreachable(format!("the check failed ({e})"))));
            if enough(&answers) {
                break;
            }
        }
        answers
    });
    runtime.shutdown_background();
    answers
}

/// The HTTP client of the checks, with User-Agent poolgate/<version>. Its connection attempt
/// gives up a moment before `wait` ends, so an address that takes no connection is told
/// from one that connects and then does not answer. Windows, for one, retries a refused
/// connection for about 2 s before it reports it.
fn http_client(wait: Duration) -> Result<reqwest::Client, String> {
    let connect = wait.saturating_sub(CONNECT_MARGIN).max(CONNECT_MARGIN);
    pg_upstream::http_client_connecting_within(concat!("poolgate/", env!("CARGO_PKG_VERSION")), connect)
        .map_err(|e| format!("cannot build the HTTP client ({e})"))
}

/// How much sooner than the whole exchange the connection attempt gives up.
const CONNECT_MARGIN: Duration = Duration::from_millis(100);

/// One check of `device`, bounded by `wait` from the connection to the end of the answer.
async fn ask(client: reqwest::Client, device: DeviceUrl, wait: Duration) -> Hello {
    let url = format!("{}/api/hello", device.full());
    let exchange = async {
        let resp = client.get(url).send().await?;
        let status = resp.status().as_u16();
        let body = read_capped(resp).await?;
        Ok::<_, reqwest::Error>((status, body))
    };
    let answer = match tokio::time::timeout(wait, exchange).await {
        Err(_) => Err(format!("no answer within {} s", wait.as_secs())),
        Ok(Err(e)) if e.is_connect() && e.is_timeout() => {
            Err(format!("no connection within {} s (refused, or nothing answers at that address)", wait.as_secs()))
        }
        Ok(Err(e)) => Err(describe_error(e)),
        Ok(Ok(answer)) => Ok(answer),
    };
    match answer {
        Err(why) => Hello::Unreachable(device.scrub(&why)),
        Ok((_, None)) => Hello::TooLarge,
        Ok((status, Some(body))) => match known(status, &body) {
            Hello::Refused { status, message } => Hello::Refused { status, message: device.scrub(&message) },
            other => other,
        },
    }
}

/// What a complete answer says.
fn known(status: u16, body: &[u8]) -> Hello {
    match status {
        200 => match serde_json::from_slice::<HelloResponse>(body) {
            Ok(h) if h.ok => Hello::Known { version: h.poolgate, key: h.key },
            _ => Hello::NotPoolgate,
        },
        400 => match poolgate_error(body) {
            Some(_) => Hello::UnknownKey,
            None => Hello::Status(status),
        },
        403 | 429 => match poolgate_error(body) {
            Some(message) => Hello::Refused { status, message: super::keyrequest::server_text(&message) },
            None => Hello::Status(status),
        },
        _ if is_admin_answer(status, body) => Hello::AdminListener,
        _ => Hello::Status(status),
    }
}

/// The message of an error the device listener itself sent: the Anthropic error shape with
/// a message that starts with "poolgate: ". Another server's 400, 403 or 429 is not one.
fn poolgate_error(body: &[u8]) -> Option<String> {
    super::keyrequest::device_error(body).map(|(_, message)| message).filter(|m| m.starts_with("poolgate: "))
}

/// The body of `resp`, read as it arrives; `None` once it passes `MAX_ANSWER_BYTES`, so a
/// server that sends without end cannot fill this computer's memory.
pub(super) async fn read_capped(mut resp: reqwest::Response) -> Result<Option<Vec<u8>>, reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > MAX_ANSWER_BYTES {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

/// The message the admin listener sends for any path under `/d/`.
const ADMIN_DEVICE_MESSAGE: &str = "device requests go to the device listener";

/// True for the admin listener's 404 to a device path, told from its body rather than the
/// port, which the server's owner may change.
pub(super) fn is_admin_answer(status: u16, body: &[u8]) -> bool {
    status == 404
        && serde_json::from_slice::<serde_json::Value>(body)
            .is_ok_and(|v| v["error"]["code"] == "not_found" && v["error"]["message"] == ADMIN_DEVICE_MESSAGE)
}

/// The error and its causes, without the URL it was for.
pub(crate) fn describe_error(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let line = s.to_string();
        if !text.contains(&line) {
            text.push_str(": ");
            text.push_str(&line);
        }
        source = s.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_admin_listener_is_told_from_its_answer() {
        let admin = br#"{"error":{"code":"not_found","message":"device requests go to the device listener"}}"#;
        assert!(is_admin_answer(404, admin));
        assert!(!is_admin_answer(400, admin));
        assert!(!is_admin_answer(404, br#"{"error":{"code":"not_found","message":"no such route"}}"#));
        assert!(!is_admin_answer(404, b"not found"));
        let why = Hello::AdminListener.describe();
        assert!(why.contains("web UI") && why.contains("device listener") && why.contains("8080"), "{why}");
        assert!(!Hello::AdminListener.passed());
    }

    /// `hello` against a listener on an ephemeral port that answers one request with a 404
    /// carrying `body`.
    fn hello_on_404(body: &str) -> Hello {
        hello_on("404 Not Found", body)
    }

    /// `hello` against a listener on an ephemeral port that answers one request with
    /// `status` carrying `body`.
    fn hello_on(status: &str, body: &str) -> Hello {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            // The reader may stop before the whole of a large answer is taken.
            let _ = reader.into_inner().write_all(response.as_bytes());
        });
        let device = DeviceUrl::parse(&format!("http://127.0.0.1:{port}/d/0123456789.abcDEF_-xyz")).unwrap();
        let answer = hello(&device);
        server.join().unwrap();
        answer
    }

    #[test]
    fn hello_tells_the_admin_listener_from_another_404() {
        let admin =
            hello_on_404(r#"{"error":{"code":"not_found","message":"device requests go to the device listener"}}"#);
        assert_eq!(admin, Hello::AdminListener);
        let other = hello_on_404(r#"{"error":{"code":"not_found","message":"no such route"}}"#);
        assert_eq!(other, Hello::Status(404));
        assert_eq!(other.describe(), "the server answered HTTP 404");
    }

    #[test]
    fn a_key_refused_from_here_is_told_from_another_status() {
        let outside = hello_on(
            "403 Forbidden",
            r#"{"type":"error","error":{"type":"permission_error","message":"poolgate: this device key is not accepted from this address"}}"#,
        );
        assert_eq!(
            outside,
            Hello::Refused { status: 403, message: "this device key is not accepted from this address".into() }
        );
        assert!(!outside.passed());
        assert_eq!(
            outside.describe(),
            "the server refuses this key from here (HTTP 403): this device key is not accepted from this address"
        );
        let locked = hello_on(
            "429 Too Many Requests",
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"poolgate: too many tries, wait a minute"}}"#,
        );
        assert!(matches!(locked, Hello::Refused { status: 429, .. }), "{locked:?}");
        // An answer that is not poolgate's own error shape stays a bare status.
        assert_eq!(hello_on("403 Forbidden", "forbidden"), Hello::Status(403));
        assert_eq!(
            hello_on("429 Too Many Requests", r#"{"type":"error","error":{"type":"x","message":"slow down"}}"#),
            Hello::Status(429)
        );
        assert_eq!(
            hello_on(
                "400 Bad Request",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"poolgate: unknown or disabled device key"}}"#
            ),
            Hello::UnknownKey
        );
    }

    #[test]
    fn only_poolgate_answers_count_as_poolgate() {
        // A web server that answers every path, or a network's sign-in page.
        let page = hello_on("200 OK", "<html>router login</html>");
        assert_eq!(page, Hello::NotPoolgate);
        assert!(!page.passed());
        assert!(page.describe().contains("not as poolgate does"), "{}", page.describe());
        assert_eq!(hello_on("200 OK", r#"{"ok":false}"#), Hello::NotPoolgate);
        // A 400 that is not poolgate's says nothing about the key.
        assert_eq!(hello_on("400 Bad Request", "<html>Bad Request</html>"), Hello::Status(400));
        assert_eq!(hello_on("400 Bad Request", "{}"), Hello::Status(400));
        assert_eq!(
            hello_on("400 Bad Request", r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#),
            Hello::Status(400)
        );
    }

    #[test]
    fn an_answer_too_large_for_a_poolgate_does_not_pass() {
        let near = format!(
            r#"{{"ok":true,"poolgate":"0.1.0","key":"laptop","pad":"{}"}}"#,
            "x".repeat(MAX_ANSWER_BYTES - 100)
        );
        assert!(matches!(hello_on("200 OK", &near), Hello::Known { .. }));
        let large = hello_on("200 OK", &"x".repeat(MAX_ANSWER_BYTES + 1));
        assert_eq!(large, Hello::TooLarge);
        assert!(!large.passed());
        assert_eq!(large.describe(), "the server's answer is larger than 64 KiB, which no poolgate sends");
    }
}
