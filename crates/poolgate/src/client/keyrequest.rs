//! A key request: setup asks the server's device listener for a key for this computer
//! (`POST /enroll`), shows the code the owner checks in the web UI, then reads the answer
//! (`GET /enroll/<id>`) until the owner approves or refuses it, or the request expires.
//!
//! The verifier proves to the server that the reader is the computer that asked; it is sent
//! only as `Authorization: Bearer`, its SHA-256 in the request, and never printed. The key
//! the server delivers exists nowhere else: it goes into a `DeviceUrl` and is printed only
//! through `DeviceUrl::shown`.

use std::io::Write;
use std::time::Duration;

use pg_core::api::{EnrollPollResponse, EnrollRequest, EnrollResponse, EnrollStatus};
use pg_core::keys::{KEY_REQUEST_CODE_ALPHABET, key_request_verifier_hash, new_key_request_verifier, parse_presented};

use super::device::DeviceUrl;
use super::hello::{HELLO_WAIT, Hello, describe_error, is_admin_answer, read_capped};

/// The longest wait for an approval, whatever the server says.
const MAX_WAIT_SECS: u64 = 900;
/// The longest pause between two readings of the answer, whatever the server says.
const MAX_INTERVAL_SECS: u64 = 10;
/// Readings in a row that get no answer before setup stops waiting.
const MAX_FAILURES: u32 = 5;
/// How long readings go on past the wait when the last one got no answer: an approval
/// given at the end stays collectable for a minute.
const GRACE_SECS: u64 = 30;
/// The name proposed when this computer's name is unknown.
const FALLBACK_NAME: &str = "computer";

/// Where the owner approves a request.
pub(super) const APPROVE_LINE: &str =
    "Approve this computer in the poolgate web UI: page \"Keys\", under \"Key requests\".";
const NOTHING: &str = "Nothing was written.";
const DENIED: &str = "the key request was refused in the poolgate web UI. Nothing was written.";
const EXPIRED: &str = "the key request expired before it was approved (a server restart also forgets it); \
                       run `poolgate setup` again to send a new one. Nothing was written.";
const TURNED_OFF: &str = "this server has key requests turned off: create a key in the poolgate web UI \
                          (\"Keys\" > \"Create key\") and run the command it shows, poolgate setup --url \"...\". \
                          Nothing was written.";
const CLOSED: &str = "key requests are closed on this server right now: ask its owner to click \"Add a computer\" on the \
                      Keys page of the poolgate web UI, which opens them for a few minutes, then run this command \
                      again. Nothing was written.";
/// The start of the device listener's message when the server takes key requests only while
/// its owner holds them open, and they are closed.
const CLOSED_MESSAGE: &str = "poolgate: key requests are closed";
const TOO_OLD: &str = "this server does not know key requests (its poolgate is older than this one): create a key in \
                       the poolgate web UI and pass the device URL it shows with --url. Nothing was written.";
const TOO_MANY: &str = "too many key requests are waiting on this server: approve or refuse them in the poolgate web UI, \
                        or wait a few minutes for them to expire, then try again. Nothing was written.";
const UNREADABLE: &str = "the server's answer cannot be read; is this the address of a poolgate server's device \
                          listener? Nothing was written.";

/// An HTTP answer, status and body, or why there is none (a text that never holds the URL).
pub(super) type Answer = Result<(u16, Vec<u8>), String>;

/// Sends the two requests of a key request and waits between readings.
pub(super) trait Requester {
    /// `POST <server>/enroll` with `request` as JSON.
    fn file(&mut self, server: &str, request: &EnrollRequest) -> Answer;
    /// `GET <server>/enroll/<id>` with `Authorization: Bearer <verifier>`.
    fn poll(&mut self, server: &str, id: &str, verifier: &str) -> Answer;
    /// Waits before the next reading.
    fn pause(&mut self, wait: Duration);
}

/// The `Requester` that speaks HTTP, each exchange waiting at most `HELLO_WAIT`. Its runtime
/// and client are built on first use.
#[derive(Default)]
pub(super) struct HttpRequester {
    http: Option<(tokio::runtime::Runtime, reqwest::Client)>,
}

impl HttpRequester {
    fn send(&mut self, build: impl FnOnce(&reqwest::Client) -> reqwest::RequestBuilder) -> Answer {
        if self.http.is_none() {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("cannot start the HTTP runtime ({e})"))?;
            let client = runtime
                .block_on(async { pg_upstream::http_client(concat!("poolgate/", env!("CARGO_PKG_VERSION"))) })
                .map_err(|e| format!("cannot build the HTTP client ({e})"))?;
            self.http = Some((runtime, client));
        }
        let Some((runtime, client)) = &self.http else { unreachable!("built above") };
        let request = build(client);
        runtime.block_on(async {
            let exchange = async {
                let resp = request.send().await?;
                let status = resp.status().as_u16();
                // An answer too large is no poolgate's: empty, it reads as unreadable.
                let body = read_capped(resp).await?.unwrap_or_default();
                Ok::<_, reqwest::Error>((status, body))
            };
            match tokio::time::timeout(HELLO_WAIT, exchange).await {
                Err(_) => Err(format!("no answer within {} s", HELLO_WAIT.as_secs())),
                Ok(Err(e)) => Err(describe_error(e)),
                Ok(Ok(answer)) => Ok(answer),
            }
        })
    }
}

impl Requester for HttpRequester {
    fn file(&mut self, server: &str, request: &EnrollRequest) -> Answer {
        let body = serde_json::to_vec(request).map_err(|e| format!("cannot write the request ({e})"))?;
        self.send(|c| c.post(format!("{server}/enroll")).header("content-type", "application/json").body(body))
    }

    fn poll(&mut self, server: &str, id: &str, verifier: &str) -> Answer {
        self.send(|c| c.get(format!("{server}/enroll/{id}")).bearer_auth(verifier))
    }

    fn pause(&mut self, wait: Duration) {
        std::thread::sleep(wait);
    }
}

/// The key the server delivered.
#[derive(Debug)]
pub(super) struct Delivered {
    /// `<server>/d/<delivered key>`.
    pub device: DeviceUrl,
    /// The key's name, as the owner set it when approving.
    pub key: String,
}

/// The name proposed for this computer's key: the computer's name made to fit the rule of a
/// key name (no control characters, 1 to 64 characters once trimmed), else "computer".
pub(super) fn default_name(host: Option<&str>) -> String {
    let clean: String = host.unwrap_or_default().chars().filter(|c| !c.is_control()).collect();
    let cut: String = clean.trim().chars().take(crate::validate::MAX_NAME_CHARS).collect();
    match cut.trim() {
        "" => FALLBACK_NAME.to_owned(),
        name => name.to_owned(),
    }
}

/// `--name`, trimmed, under the rule of a key name; the error never repeats it.
pub(super) fn checked_name(name: &str) -> Result<String, String> {
    crate::validate::name("name", name).map_err(|e| format!("--name {}. Nothing was written.", e.reason))
}

/// Asks `server` (an origin) for a key named `name`, tells on `out` what the owner must do,
/// then waits for the answer. Every error ends in "Nothing was written.", which is true:
/// nothing is written here.
pub(super) fn request_key(
    requester: &mut impl Requester,
    server: &str,
    name: &str,
    out: &mut impl Write,
) -> Result<Delivered, String> {
    let verifier = new_key_request_verifier();
    let request = EnrollRequest { name: name.to_owned(), verifier_hash: key_request_verifier_hash(&verifier) };
    say(out, format_args!("Asking {server} for a key named \"{name}\" ..."));
    let filed = filed(server, requester.file(server, &request))?;
    say(out, format_args!("{APPROVE_LINE}"));
    say(out, format_args!("The code shown there must be:  {}", filed.code));
    let limit = filed.expires_in.clamp(1, MAX_WAIT_SECS);
    let interval = filed.interval.clamp(1, MAX_INTERVAL_SECS);
    say(out, format_args!("Waiting for the approval ({}, Ctrl+C to give up) ...", at_most(limit)));

    let mut waited = 0;
    // Readings in a row without an answer. After one, the request being gone may mean that
    // its approval was delivered and lost on the way.
    let mut failures = 0;
    let mut last_failure = String::new();
    loop {
        requester.pause(Duration::from_secs(interval));
        waited += interval;
        match polled(server, requester.poll(server, &filed.id, &verifier)) {
            Polled::Pending => failures = 0,
            Polled::Failed(why) => {
                failures += 1;
                last_failure = why;
                if failures >= MAX_FAILURES {
                    break;
                }
            }
            Polled::Gone if failures > 0 => return Err(lost(name)),
            Polled::Gone => return Err(EXPIRED.to_owned()),
            Polled::End(why) => return Err(why),
            Polled::Approved(delivered) => {
                say(out, format_args!("Approved: key \"{}\".", delivered.key));
                return Ok(delivered);
            }
        }
        // Past the wait, readings go on a little while the last one got no answer.
        if waited >= limit && failures == 0 {
            return Err(EXPIRED.to_owned());
        }
        if waited >= limit + GRACE_SECS {
            break;
        }
    }
    Err(format!("{last_failure} while waiting for the approval. {NOTHING}"))
}

/// The ending when the request is gone after a reading that got no answer: the owner may
/// have approved it, and the key reached the server's answer but not this computer.
fn lost(name: &str) -> String {
    format!(
        "the key request is no longer on the server, and the reading before got no answer: if it was approved, \
         its key was lost on the way. Look in the poolgate web UI (\"Keys\") for a key created just now for \
         \"{name}\", delete it, then run `poolgate setup` again. {NOTHING}"
    )
}

/// Writes one progress line. A line that cannot be written is not a reason to drop a key
/// the server may already be delivering.
fn say(out: &mut impl Write, line: std::fmt::Arguments<'_>) {
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

/// "10 minutes at most", or seconds when the wait is not whole minutes.
fn at_most(secs: u64) -> String {
    match secs {
        1 => "1 second at most".to_owned(),
        60 => "1 minute at most".to_owned(),
        s if s % 60 == 0 => format!("{} minutes at most", s / 60),
        s => format!("{s} seconds at most"),
    }
}

/// The answer to `POST /enroll` sent to `server`, or the message that ends setup.
fn filed(server: &str, answer: Answer) -> Result<EnrollResponse, String> {
    let (status, body) = answer.map_err(|why| {
        if is_this_computer(server) {
            format!(
                "{server} is this computer, and no poolgate answers there ({why}). Give the address of the computer \
                 that runs poolgate, as in `poolgate setup --server http://192.168.1.10:8080`. {NOTHING}"
            )
        } else {
            format!("{}. {NOTHING}", Hello::Unreachable(why).describe())
        }
    })?;
    let device = device_error(&body);
    match (status, device) {
        (201, _) => serde_json::from_slice::<EnrollResponse>(&body)
            .ok()
            .filter(|r| is_id(&r.id) && is_code(&r.code))
            .ok_or_else(|| UNREADABLE.to_owned()),
        (403, Some((kind, message))) if kind == "permission_error" && message.starts_with(CLOSED_MESSAGE) => {
            Err(CLOSED.to_owned())
        }
        (403, Some((kind, _))) if kind == "permission_error" => Err(TURNED_OFF.to_owned()),
        (404, _) if is_admin_answer(status, &body) => Err(format!("{}. {NOTHING}", Hello::AdminListener.describe())),
        (404, Some(_)) => Err(TOO_OLD.to_owned()),
        (429, _) => Err(TOO_MANY.to_owned()),
        (400, Some((_, message))) => {
            Err(format!("the server refused the key request: {}. {NOTHING}", server_text(&message)))
        }
        (n, _) => Err(format!("the server answered HTTP {n}. {NOTHING}")),
    }
}

/// True when the host of `server` (an origin) is this computer: `localhost` or a loopback
/// address.
fn is_this_computer(server: &str) -> bool {
    match url::Url::parse(server).ok().and_then(|u| u.host().map(|h| h.to_owned())) {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// One reading of the answer.
enum Polled {
    Pending,
    Approved(Delivered),
    /// No answer, or a server error: the next reading may get one.
    Failed(String),
    /// The server does not know the request: it expired, the server restarted, or its
    /// answer was already given.
    Gone,
    /// The message that ends setup.
    End(String),
}

fn polled(server: &str, answer: Answer) -> Polled {
    match answer {
        Err(why) => Polled::Failed(format!("the server cannot be reached ({why})")),
        Ok((200, body)) => match serde_json::from_slice::<EnrollPollResponse>(&body) {
            Err(_) => Polled::End(UNREADABLE.to_owned()),
            Ok(p) => match p.status {
                EnrollStatus::Pending => Polled::Pending,
                EnrollStatus::Denied => Polled::End(DENIED.to_owned()),
                EnrollStatus::Approved => {
                    delivered(server, p).map_or_else(|| Polled::End(UNREADABLE.to_owned()), Polled::Approved)
                }
            },
        },
        Ok((404, _)) => Polled::Gone,
        Ok((n, _)) if n >= 500 => Polled::Failed(format!("the server answered HTTP {n}")),
        Ok((n, _)) => Polled::End(format!("the server answered HTTP {n} while waiting for the approval. {NOTHING}")),
    }
}

/// The device URL of an approved answer, when it carries a key of the right shape and a name.
fn delivered(server: &str, answer: EnrollPollResponse) -> Option<Delivered> {
    let presented = answer.presented.filter(|p| parse_presented(p).is_some())?;
    let device = DeviceUrl::parse(&format!("{server}/d/{presented}")).ok()?;
    let key = device.scrub(&server_text(&answer.key?));
    Some(Delivered { device, key })
}

/// `(error.type, error.message)` of a device listener's error, which has a top-level
/// `"type": "error"`.
pub(super) fn device_error(body: &[u8]) -> Option<(String, String)> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    if v["type"] != "error" {
        return None;
    }
    let kind = v["error"]["type"].as_str()?.to_owned();
    Some((kind, v["error"]["message"].as_str().unwrap_or_default().to_owned()))
}

/// A text from the server made safe to print: no control characters, 200 characters at
/// most, without the "poolgate: " the device listener puts in front of its messages.
pub(super) fn server_text(text: &str) -> String {
    let text = text.strip_prefix("poolgate: ").unwrap_or(text);
    text.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// A request id: 16 lowercase hex characters, safe in a path.
fn is_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A request code: `XXXX-XXXX` from the alphabet without look-alikes.
fn is_code(code: &str) -> bool {
    let b = code.as_bytes();
    b.len() == 9
        && b.iter().enumerate().all(|(i, c)| if i == 4 { *c == b'-' } else { KEY_REQUEST_CODE_ALPHABET.contains(c) })
}

/// A `Requester` that answers from a script and records what it was sent.
#[cfg(test)]
pub(super) mod script {
    use std::collections::VecDeque;
    use std::time::Duration;

    use pg_core::api::EnrollRequest;

    use super::{Answer, Requester};

    pub const ID: &str = "0123456789abcdef";
    pub const CODE: &str = "K7QD-3MXA";
    pub const PENDING: &str = r#"{"status":"pending"}"#;

    #[derive(Default)]
    pub struct Script {
        /// The answer to `file`; a test that expects no request leaves it empty.
        pub filed: Option<Answer>,
        /// The answers to `poll`, in order; pending once they run out.
        pub polls: VecDeque<Answer>,
        pub servers: Vec<String>,
        pub sent: Vec<EnrollRequest>,
        pub ids: Vec<String>,
        pub verifiers: Vec<String>,
        pub pauses: Vec<Duration>,
    }

    pub fn answer(status: u16, body: &str) -> Answer {
        Ok((status, body.as_bytes().to_vec()))
    }

    /// The 201 to a request.
    pub fn filed(expires_in: u64, interval: u64) -> Answer {
        answer(201, &format!(r#"{{"id":"{ID}","code":"{CODE}","expires_in":{expires_in},"interval":{interval}}}"#))
    }

    pub fn approved(presented: &str, key: &str) -> Answer {
        answer(200, &serde_json::json!({"status": "approved", "presented": presented, "key": key}).to_string())
    }

    impl Script {
        /// A server that files the request and approves it at the first reading.
        pub fn approving(presented: &str, key: &str) -> Script {
            Script {
                filed: Some(filed(600, 2)),
                polls: VecDeque::from([approved(presented, key)]),
                ..Script::default()
            }
        }
    }

    impl Requester for Script {
        fn file(&mut self, server: &str, request: &EnrollRequest) -> Answer {
            self.servers.push(server.to_owned());
            self.sent.push(request.clone());
            self.filed.take().expect("a key request is sent once, and only when the test expects one")
        }

        fn poll(&mut self, server: &str, id: &str, verifier: &str) -> Answer {
            self.servers.push(server.to_owned());
            self.ids.push(id.to_owned());
            self.verifiers.push(verifier.to_owned());
            self.polls.pop_front().unwrap_or_else(|| answer(200, PENDING))
        }

        fn pause(&mut self, wait: Duration) {
            self.pauses.push(wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::script::{CODE, ID, PENDING, Script, answer, approved, filed};
    use super::*;

    const SERVER: &str = "http://homeserver.lan:8080";
    const KEY: &str = "a1b2c3d4e5.S3cretS3cretS3cretS3cretS3cretS3cretS3c";

    /// Runs a key request against `script`; checks that what it printed and its error hold
    /// neither the verifier nor the key.
    fn run(script: &mut Script) -> (Result<Delivered, String>, String) {
        let mut out = Vec::new();
        let result = request_key(script, SERVER, "laptop-7", &mut out);
        let printed = String::from_utf8(out).unwrap();
        let error = result.as_ref().err().cloned().unwrap_or_default();
        for secret in script.verifiers.iter().map(String::as_str).chain([KEY, "S3cretS3cret"]) {
            assert!(!printed.contains(secret) && !error.contains(secret), "{printed}\n{error}");
        }
        (result, printed)
    }

    #[test]
    fn an_approved_request_delivers_the_key_once_the_owner_checked_the_code() {
        let mut script = Script::approving(KEY, "laptop-7");
        script.polls.push_front(answer(200, PENDING));
        let (result, printed) = run(&mut script);
        let delivered = result.unwrap();
        assert_eq!(delivered.device.full(), format!("{SERVER}/d/{KEY}"));
        assert_eq!(delivered.key, "laptop-7");
        assert_eq!(
            printed,
            format!(
                "Asking {SERVER} for a key named \"laptop-7\" ...\n{APPROVE_LINE}\nThe code shown there must be:  {CODE}\n\
                 Waiting for the approval (10 minutes at most, Ctrl+C to give up) ...\nApproved: key \"laptop-7\".\n"
            )
        );
        assert_eq!(script.servers, [SERVER; 3]);
        assert_eq!(script.ids, [ID; 2]);
        assert_eq!(script.pauses, [Duration::from_secs(2); 2]);
        // The request carries the name and the SHA-256 of the verifier the readings present.
        let sent = &script.sent[0];
        assert_eq!(sent.name, "laptop-7");
        assert_eq!(script.verifiers[0], script.verifiers[1]);
        assert_eq!(sent.verifier_hash, key_request_verifier_hash(&script.verifiers[0]));
        assert_eq!(script.verifiers[0].len(), 43);
    }

    #[test]
    fn the_pace_and_the_wait_stay_within_bounds() {
        for (expires_in, interval, pause, readings, shown) in [
            (600, 0, 1, 600, "10 minutes at most"),
            (600, 60, 10, 60, "10 minutes at most"),
            (5000, 2, 2, 450, "15 minutes at most"),
            (60, 2, 2, 30, "1 minute at most"),
            (5, 2, 2, 3, "5 seconds at most"),
            (0, 2, 2, 1, "1 second at most"),
        ] {
            let mut script = Script { filed: Some(filed(expires_in, interval)), ..Script::default() };
            let (result, printed) = run(&mut script);
            assert_eq!(result.unwrap_err(), EXPIRED, "{expires_in} {interval}");
            assert!(printed.contains(&format!("({shown}, Ctrl+C to give up)")), "{printed}");
            assert_eq!(script.pauses.len(), readings, "{expires_in} {interval}");
            assert!(script.pauses.iter().all(|p| *p == Duration::from_secs(pause)));
        }
    }

    #[test]
    fn each_ending_has_its_own_message_and_writes_nothing() {
        let device_error = |kind: &str, message: &str| {
            serde_json::json!({"type": "error", "error": {"type": kind, "message": message}}).to_string()
        };
        let admin = r#"{"error":{"code":"not_found","message":"device requests go to the device listener"}}"#;
        let cases: Vec<(Answer, Vec<Answer>, &str)> = vec![
            (filed(600, 2), vec![answer(200, r#"{"status":"denied"}"#)], "refused in the poolgate web UI"),
            (
                filed(600, 2),
                vec![answer(404, &device_error("not_found_error", "poolgate: unknown or expired key request"))],
                "expired before it was approved",
            ),
            (
                answer(403, &device_error("permission_error", "poolgate: key requests are turned off on this server")),
                vec![],
                "key requests turned off",
            ),
            (
                answer(
                    403,
                    &device_error(
                        "permission_error",
                        "poolgate: key requests are closed on this server: its owner opens them for a few minutes in \
                         the web UI (Keys, then Add a computer)",
                    ),
                ),
                vec![],
                "key requests are closed on this server right now: ask its owner to click \"Add a computer\" on the \
                 Keys page of the poolgate web UI, which opens them for a few minutes, then run this command again.",
            ),
            (answer(404, admin), vec![], "this is the address of the poolgate web UI (the admin listener)"),
            (
                answer(404, &device_error("not_found_error", "poolgate: no such route")),
                vec![],
                "does not know key requests",
            ),
            (answer(404, "<html>not found</html>"), vec![], "the server answered HTTP 404."),
            (
                answer(429, &device_error("rate_limit_error", "poolgate: too many key requests are waiting")),
                vec![],
                "too many key requests are waiting",
            ),
            (
                answer(400, &device_error("invalid_request_error", "poolgate: name: must be at most 64 characters")),
                vec![],
                "the server refused the key request: name: must be at most 64 characters.",
            ),
            (Err("connection refused".into()), vec![], "the server cannot be reached: connection refused."),
            (answer(201, "{}"), vec![], "answer cannot be read"),
            (
                answer(201, &format!(r#"{{"id":"../x","code":"{CODE}","expires_in":600,"interval":2}}"#)),
                vec![],
                "answer cannot be read",
            ),
            (
                answer(201, &format!(r#"{{"id":"{ID}","code":"\u001b[2J","expires_in":600,"interval":2}}"#)),
                vec![],
                "answer cannot be read",
            ),
            (filed(600, 2), vec![answer(200, "not json")], "answer cannot be read"),
            (filed(600, 2), vec![answer(200, r#"{"status":"approved","key":"k"}"#)], "answer cannot be read"),
            (filed(600, 2), vec![approved("not-a-key", "k")], "answer cannot be read"),
            (filed(600, 2), vec![answer(401, "")], "answered HTTP 401 while waiting"),
            (
                filed(600, 2),
                vec![Err("timed out".into()); 5],
                "the server cannot be reached (timed out) while waiting for the approval.",
            ),
        ];
        for (first, polls, expected) in cases {
            let mut script = Script { filed: Some(first), polls: VecDeque::from(polls), ..Script::default() };
            let (result, printed) = run(&mut script);
            let e = result.unwrap_err();
            assert!(e.contains(expected) && e.ends_with("Nothing was written."), "{expected}: {e}\n{printed}");
        }
    }

    #[test]
    fn a_reading_without_an_answer_is_tried_again() {
        let mut script = Script::approving(KEY, "laptop-7");
        // Four readings in a row without an answer, one short of giving up.
        for _ in 0..3 {
            script.polls.push_front(Err("timed out".into()));
        }
        script.polls.push_front(answer(503, ""));
        script.polls.push_front(answer(200, PENDING));
        script.polls.push_front(Err("timed out".into()));
        let (result, _) = run(&mut script);
        assert_eq!(result.unwrap().device.full(), format!("{SERVER}/d/{KEY}"));
        assert_eq!(script.pauses.len(), 7);
    }

    #[test]
    fn a_request_gone_after_a_reading_without_an_answer_may_have_lost_its_key() {
        let polls = [answer(200, PENDING), Err("timed out".into()), answer(404, "")];
        let mut script = Script { filed: Some(filed(600, 2)), polls: VecDeque::from(polls), ..Script::default() };
        let e = run(&mut script).0.unwrap_err();
        assert_eq!(
            e,
            "the key request is no longer on the server, and the reading before got no answer: if it was approved, \
             its key was lost on the way. Look in the poolgate web UI (\"Keys\") for a key created just now for \
             \"laptop-7\", delete it, then run `poolgate setup` again. Nothing was written."
        );
        // With an answer in between, the request simply expired.
        let polls = [Err("timed out".into()), answer(200, PENDING), answer(404, "")];
        let mut script = Script { filed: Some(filed(600, 2)), polls: VecDeque::from(polls), ..Script::default() };
        assert_eq!(run(&mut script).0.unwrap_err(), EXPIRED);
    }

    #[test]
    fn a_reading_without_an_answer_at_the_end_of_the_wait_is_tried_again_a_little() {
        // 10 s to wait, a reading every 2 s: the fifth, at the end, gets no answer, the sixth the key.
        let polls = [
            answer(200, PENDING),
            answer(200, PENDING),
            answer(200, PENDING),
            answer(200, PENDING),
            Err("timed out".into()),
        ];
        let mut script = Script::approving(KEY, "laptop-7");
        script.filed = Some(filed(10, 2));
        for p in polls.into_iter().rev() {
            script.polls.push_front(p);
        }
        assert_eq!(run(&mut script).0.unwrap().device.full(), format!("{SERVER}/d/{KEY}"));
        assert_eq!(script.pauses.len(), 6);
        // Readings without an answer go on 30 s past the wait at most.
        let mut script = Script {
            filed: Some(filed(10, 10)),
            polls: VecDeque::from(vec![Err("timed out".into()); 4]),
            ..Script::default()
        };
        let e = run(&mut script).0.unwrap_err();
        assert_eq!(e, "the server cannot be reached (timed out) while waiting for the approval. Nothing was written.");
        assert_eq!(script.pauses.len(), 4);
    }

    #[test]
    fn no_answer_from_this_computer_says_which_computer_it_is() {
        for server in ["http://127.0.0.1:8080", "http://localhost:8080", "http://[::1]:8080", "http://127.0.0.2:9000"] {
            let mut script = Script { filed: Some(Err("connection refused".into())), ..Script::default() };
            let e = request_key(&mut script, server, "laptop-7", &mut Vec::new()).unwrap_err();
            assert_eq!(
                e,
                format!(
                    "{server} is this computer, and no poolgate answers there (connection refused). Give the address of \
                     the computer that runs poolgate, as in `poolgate setup --server http://192.168.1.10:8080`. Nothing \
                     was written."
                )
            );
        }
        for other in [
            "http://homeserver.lan:8080",
            "http://192.168.1.10:8080",
            "http://[fd00::1]:8080",
            "http://localhost.example:8080",
        ] {
            assert!(!is_this_computer(other), "{other}");
        }
    }

    #[test]
    fn the_name_of_this_computer_is_made_to_fit() {
        assert_eq!(default_name(Some("LAPTOP-7")), "LAPTOP-7");
        assert_eq!(default_name(Some("  homeserver\n")), "homeserver");
        assert_eq!(default_name(Some("a\tb\u{7}c")), "abc");
        assert_eq!(default_name(Some(&"é".repeat(70))), "é".repeat(64));
        assert_eq!(default_name(Some(&format!("{} x", "a".repeat(63)))), "a".repeat(63));
        for empty in [None, Some(""), Some(" \t\r\n")] {
            assert_eq!(default_name(empty), "computer");
        }
        assert_eq!(checked_name("  laptop  ").as_deref(), Ok("laptop"));
        for (bad, why) in [
            ("   ", "must not be empty"),
            (&*"typed".repeat(13), "must be at most 64 characters"),
            ("typed\u{1}", "must not contain control characters"),
        ] {
            let e = checked_name(bad).unwrap_err();
            assert_eq!(e, format!("--name {why}. Nothing was written."));
        }
    }

    #[test]
    fn server_texts_are_safe_to_print() {
        assert_eq!(server_text("poolgate: name: bad"), "name: bad");
        assert_eq!(server_text("a\u{1b}[2Jb\n"), "a[2Jb");
        assert_eq!(server_text(&"x".repeat(300)).len(), 200);
        assert!(is_code(CODE) && !is_code("K7QD3MXA") && !is_code("K7QD-3MX0") && !is_code("k7qd-3mxa"));
        assert!(is_id(ID) && !is_id("0123456789ABCDEF") && !is_id("0123"));
    }
}
