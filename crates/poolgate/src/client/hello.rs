//! `GET <device URL>/api/hello`: whether the server answers and knows the key; and
//! `GET <device URL>/pool/<pool>/api/hello`: whether the key may use that pool.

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

/// What the server answered to `GET <device URL>/pool/<pool>/api/hello`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolHello {
    /// poolgate's 200 naming the pool: the server knows the key and the key's route holds
    /// the pool.
    InRoute,
    /// poolgate's 200 that does not name the pool asked about: what answered did not read
    /// the pool in the address, so nothing says it would serve the launch with that pool
    /// alone.
    Unnamed,
    /// poolgate's 403 saying that the key's route does not hold the pool. The server's
    /// message, made safe to print.
    NotInRoute(String),
    /// poolgate's 404 "no such route": the server does not serve a pool chosen at launch.
    NoRoute,
    /// Any other answer, read as the plain hello reads it.
    Other(Hello),
}

/// The start of the message poolgate sends when the key's route does not hold the pool.
const NOT_IN_ROUTE: &str = "poolgate: this device key's route does not include the pool";
/// poolgate's message for a path it does not serve.
const NO_ROUTE: &str = "poolgate: no such route";

/// Asks the server whether the key may use `pool`, with User-Agent poolgate/<version>,
/// waiting at most `wait`.
pub fn pool_hello(device: &DeviceUrl, pool: &str, wait: Duration) -> PoolHello {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => return PoolHello::Other(Hello::Unreachable(format!("cannot start the HTTP runtime ({e})"))),
    };
    let answer = runtime.block_on(async {
        let client = http_client(wait).map_err(Hello::Unreachable)?;
        fetch(&client, device, format!("{}/pool/{pool}/api/hello", device.full()), wait).await
    });
    runtime.shutdown_background();
    match answer {
        Err(no_answer) => PoolHello::Other(no_answer),
        Ok((status, body)) => match pool_known(status, &body, pool) {
            PoolHello::NotInRoute(message) => PoolHello::NotInRoute(device.scrub(&message)),
            PoolHello::Other(other) => PoolHello::Other(scrubbed(device, other)),
            known => known,
        },
    }
}

/// What a complete answer to the check of `pool` says.
fn pool_known(status: u16, body: &[u8], pool: &str) -> PoolHello {
    match (status, poolgate_error(body)) {
        (403, Some(message)) if message.starts_with(NOT_IN_ROUTE) => {
            PoolHello::NotInRoute(super::keyrequest::server_text(&message))
        }
        (404, Some(message)) if message == NO_ROUTE => PoolHello::NoRoute,
        (200, _) => match serde_json::from_slice::<HelloResponse>(body) {
            Ok(h) if h.ok && h.pool.as_deref() == Some(pool) => PoolHello::InRoute,
            Ok(h) if h.ok => PoolHello::Unnamed,
            _ => PoolHello::Other(Hello::NotPoolgate),
        },
        _ => PoolHello::Other(known(status, body)),
    }
}

/// One check of `device`, bounded by `wait` from the connection to the end of the answer.
async fn ask(client: reqwest::Client, device: DeviceUrl, wait: Duration) -> Hello {
    match fetch(&client, &device, format!("{}/api/hello", device.full()), wait).await {
        Err(no_answer) => no_answer,
        Ok((status, body)) => scrubbed(&device, known(status, &body)),
    }
}

/// `answer` with the server's message, when it holds one, made free of the key of `device`.
fn scrubbed(device: &DeviceUrl, answer: Hello) -> Hello {
    match answer {
        Hello::Refused { status, message } => Hello::Refused { status, message: device.scrub(&message) },
        other => other,
    }
}

/// `GET url` on the server of `device`, bounded by `wait` from the connection to the end of
/// the answer: its status and body, or the `Hello` that says why there is none to read.
async fn fetch(
    client: &reqwest::Client,
    device: &DeviceUrl,
    url: String,
    wait: Duration,
) -> Result<(u16, Vec<u8>), Hello> {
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
        Err(why) => Err(Hello::Unreachable(device.scrub(&why))),
        Ok((_, None)) => Err(Hello::TooLarge),
        Ok((status, Some(body))) => Ok((status, body)),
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
        answered_once(status, body, hello).0
    }

    /// `ask` against a listener on an ephemeral port that answers one request with `status`
    /// carrying `body`, with the request line the listener received.
    fn answered_once<T>(status: &str, body: &str, ask: impl FnOnce(&DeviceUrl) -> T) -> (T, String) {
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
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            // The reader may stop before the whole of a large answer is taken.
            let _ = reader.into_inner().write_all(response.as_bytes());
            request.trim_end().to_owned()
        });
        let device = DeviceUrl::parse(&format!("http://127.0.0.1:{port}/d/0123456789.abcDEF_-xyz")).unwrap();
        let answer = ask(&device);
        (answer, server.join().unwrap())
    }

    #[test]
    fn the_pool_check_asks_the_pool_path_and_tells_its_answers_apart() {
        let pool = |status: &str, body: &str| answered_once(status, body, |d| pool_hello(d, "redteam", HELLO_WAIT));
        let (answer, request) = pool("200 OK", r#"{"ok":true,"poolgate":"9.9.9","key":"laptop","pool":"redteam"}"#);
        assert_eq!(answer, PoolHello::InRoute);
        assert_eq!(request, "GET /d/0123456789.abcDEF_-xyz/pool/redteam/api/hello HTTP/1.1");
        // A hello that names no pool, or another one, did not come from the pool path.
        assert_eq!(pool("200 OK", r#"{"ok":true,"poolgate":"9.9.9","key":"laptop"}"#).0, PoolHello::Unnamed);
        assert_eq!(
            pool("200 OK", r#"{"ok":true,"poolgate":"9.9.9","key":"laptop","pool":"default"}"#).0,
            PoolHello::Unnamed
        );
        let (answer, _) = pool(
            "403 Forbidden",
            r#"{"type":"error","error":{"type":"permission_error","message":"poolgate: this device key's route does not include the pool \"redteam\""}}"#,
        );
        assert_eq!(
            answer,
            PoolHello::NotInRoute("this device key's route does not include the pool \"redteam\"".into())
        );
        let (answer, _) = pool(
            "404 Not Found",
            r#"{"type":"error","error":{"type":"not_found_error","message":"poolgate: no such route"}}"#,
        );
        assert_eq!(answer, PoolHello::NoRoute);
        // The refusal from this address has the same status and type: only its message tells.
        let (answer, _) = pool(
            "403 Forbidden",
            r#"{"type":"error","error":{"type":"permission_error","message":"poolgate: this device key is not accepted from this address"}}"#,
        );
        assert_eq!(
            answer,
            PoolHello::Other(Hello::Refused {
                status: 403,
                message: "this device key is not accepted from this address".into()
            })
        );
        // A 404 that is not poolgate's says nothing about the server's version.
        assert_eq!(pool("404 Not Found", "not found").0, PoolHello::Other(Hello::Status(404)));
        assert_eq!(
            pool(
                "404 Not Found",
                r#"{"error":{"code":"not_found","message":"device requests go to the device listener"}}"#
            )
            .0,
            PoolHello::Other(Hello::AdminListener)
        );
        assert_eq!(pool("200 OK", "<html>router login</html>").0, PoolHello::Other(Hello::NotPoolgate));
        assert_eq!(
            pool(
                "400 Bad Request",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"poolgate: unknown or disabled device key"}}"#
            )
            .0,
            PoolHello::Other(Hello::UnknownKey)
        );
        assert_eq!(pool("500 Internal Server Error", "{}").0, PoolHello::Other(Hello::Status(500)));
    }

    #[test]
    fn a_server_message_naming_the_key_is_scrubbed_from_the_pool_check() {
        let (answer, _) = answered_once(
            "403 Forbidden",
            r#"{"type":"error","error":{"type":"permission_error","message":"poolgate: this device key's route does not include the pool \"redteam\" for 0123456789.abcDEF_-xyz"}}"#,
            |d| pool_hello(d, "redteam", HELLO_WAIT),
        );
        let PoolHello::NotInRoute(message) = answer else { panic!("{answer:?}") };
        assert!(!message.contains("abcDEF"), "{message}");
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
