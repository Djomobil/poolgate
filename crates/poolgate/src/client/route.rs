//! Which address `poolgate claude`, `poolgate codex` and `poolgate run` start a client with.
//!
//! The addresses of the client file are checked with `/api/hello`, which carries the device
//! key: the https addresses first, all at the same time, then the http ones, one after the
//! other and only while no address before them settled the launch, since an http address
//! receives the key in clear on whatever network the computer is on. Within each kind, the
//! one that answered at the last launch comes first, then the others in their order. The
//! order alone decides which answer is used, and only an answer that is poolgate's and names
//! the key counts. A server that answers that it does not know the key ends the launch: a key
//! deleted or switched off never falls back to anything. A launch served by one pool is then
//! checked with `/pool/<pool>/api/hello` at the address picked, and never starts on the
//! computer's own sign-in.

use std::process::ExitCode;
use std::time::Duration;

use super::device::DeviceUrl;
use super::hello::{Hello, PoolHello, hello_all, pool_hello};
use super::{Addresses, Ctx, IfDown, record};

/// How long one address may take to answer at launch. A refused connection fails at once on
/// most systems; Windows retries it for about 2 s before it reports it.
pub const LAUNCH_WAIT: Duration = Duration::from_secs(2);

/// Where the client goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// This address answered and knows the key.
    Server(DeviceUrl),
    /// No server answered: the client talks to its vendor's service on this computer's own
    /// sign-in.
    Direct,
}

/// What the answers, taken in the order tried, decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The address at this place of the order answers and knows the key.
    Use(usize),
    /// The server at this place answered that it does not know the key or it is disabled.
    UnknownKey(usize),
    /// No address passed, and the server at this place, the first to do so, answered that
    /// it refuses the key from this computer's address: a server is up, so the launchers do
    /// not start the client on its own sign-in.
    Refused(usize),
    /// No server answered.
    Down,
}

/// The verdict once `answers`, the first answers in the order tried, settle it; `None` while
/// one of the `total - answers.len()` still to come could change it.
pub fn settle(answers: &[Hello], total: usize) -> Option<Verdict> {
    for (i, answer) in answers.iter().enumerate() {
        if answer.passed() {
            return Some(Verdict::Use(i));
        }
        if *answer == Hello::UnknownKey {
            return Some(Verdict::UnknownKey(i));
        }
    }
    if answers.len() < total {
        return None;
    }
    Some(match answers.iter().position(|a| matches!(a, Hello::Refused { .. })) {
        Some(i) => Verdict::Refused(i),
        None => Verdict::Down,
    })
}

/// The order the addresses `all` are tried in: the https addresses before the http ones;
/// within each kind, the one whose origin is `last` first, then the others in their order.
/// Indexes into `all`.
pub fn order(all: &[DeviceUrl], last: Option<&str>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..all.len()).collect();
    order.sort_by_key(|&i| (!all[i].is_https(), Some(all[i].origin()) != last));
    order
}

/// Checks the addresses of `all` in the order `order` gives and returns the answers, as far
/// as they were needed, with the verdict.
pub fn check(all: &[DeviceUrl], order: &[usize], wait: Duration) -> (Vec<Hello>, Verdict) {
    let tried: Vec<DeviceUrl> = order.iter().map(|i| all[*i].clone()).collect();
    let answers = hello_all(&tried, wait, |so_far| settle(so_far, tried.len()).is_some());
    let verdict = settle(&answers, tried.len()).unwrap_or(Verdict::Down);
    (answers, verdict)
}

/// The addresses a launcher tries, or the exit code after saying why there are none.
pub(super) fn addresses(ctx: &Ctx) -> Result<Addresses, ExitCode> {
    ctx.addresses().map_err(|e| {
        eprintln!("poolgate: {e}");
        ExitCode::FAILURE
    })
}

/// Picks the address of `addresses` for a launcher and says on standard error what it did
/// when that is not the plain case. `direct_tail` ends the line printed when no server
/// answers and the client starts on its own sign-in. A launch served by `pool` alone never
/// starts on that sign-in, and the address picked must answer that the key's route holds
/// the pool; `POOLGATE_URL` is used without either check. Returns the exit code after
/// saying why nothing starts.
pub(super) fn pick(ctx: &Ctx, addresses: Addresses, direct_tail: &str, pool: Option<&str>) -> Result<Route, ExitCode> {
    if addresses.from_var {
        return Ok(Route::Server(addresses.all[0].clone()));
    }
    let route = pick_checked(ctx, addresses, direct_tail, pool.is_some())?;
    match (&route, pool) {
        (Route::Server(device), Some(pool)) => check_pool(device, pool).map(|()| route),
        _ => Ok(route),
    }
}

/// `pick` once `POOLGATE_URL` is ruled out, without the pool check; `no_direct` keeps the
/// client off this computer's own sign-in.
fn pick_checked(ctx: &Ctx, addresses: Addresses, direct_tail: &str, no_direct: bool) -> Result<Route, ExitCode> {
    let fail = |text: String| {
        eprintln!("{text}");
        ExitCode::FAILURE
    };
    let dir = ctx.client_dir.as_deref();
    let state = dir.map(record::load_state).unwrap_or_default();
    let order = order(&addresses.all, state.last_answered.as_deref());
    let (answers, verdict) = check(&addresses.all, &order, LAUNCH_WAIT);
    let origin = |place: usize| addresses.all[order[place]].origin().to_owned();
    match verdict {
        Verdict::Use(place) => {
            let device = addresses.all[order[place]].clone();
            if order[place] != 0 {
                eprintln!("poolgate: using the poolgate server at {}", device.origin());
            }
            if let Some(dir) = dir.filter(|d| d.is_dir()) {
                // The state only orders the next tries: a failure to write it changes nothing else.
                let _ =
                    record::save_state(dir, &record::LaunchState { last_answered: Some(device.origin().to_owned()) });
            }
            Ok(Route::Server(device))
        }
        Verdict::UnknownKey(place) | Verdict::Refused(place) => {
            Err(fail(format!("poolgate: {}: {}", origin(place), answers[place].describe())))
        }
        Verdict::Down if addresses.if_down == IfDown::Direct && !no_direct => {
            let tried: Vec<String> = (0..answers.len()).map(origin).collect();
            eprintln!("poolgate: no poolgate server answered ({}); {direct_tail}", tried.join(", "));
            Ok(Route::Direct)
        }
        Verdict::Down => {
            let mut text = String::from("poolgate: no poolgate server answered:");
            for (place, answer) in answers.iter().enumerate() {
                text.push_str(&format!("\n  {}: {}", origin(place), answer.describe()));
            }
            text.push_str(if no_direct {
                "\n`poolgate doctor` checks this computer's set-up; a launch with a pool never falls back to this \
                 computer's own sign-in."
            } else {
                "\n`poolgate doctor` checks this computer's set-up; with `poolgate setup --if-down direct`, the \
                 launchers start the client on this computer's own sign-in when no server answers."
            });
            Err(fail(text))
        }
    }
}

/// Asks the server at `device` whether the key's route holds `pool`, waiting as long as for
/// an address at launch. Returns the exit code after saying why the launch stops.
fn check_pool(device: &DeviceUrl, pool: &str) -> Result<(), ExitCode> {
    let origin = device.origin();
    let text = match pool_hello(device, pool, LAUNCH_WAIT) {
        PoolHello::InRoute => return Ok(()),
        PoolHello::NotInRoute(message) => format!(
            "poolgate: {origin}: {message}; add the pool to this key's route on the Keys screen of the poolgate web \
             UI, with the edit button of the Route column"
        ),
        PoolHello::Unnamed => format!(
            "poolgate: {origin}: asked about the pool \"{pool}\", the server answered without naming it: nothing \
             says this launch would be served by that pool alone"
        ),
        PoolHello::NoRoute => {
            format!(
                "poolgate: {origin}: this poolgate server does not serve a pool chosen at launch: it must be upgraded"
            )
        }
        PoolHello::Other(answer) => {
            format!("poolgate: {origin}: asked about the pool \"{pool}\", {}", answer.describe())
        }
    };
    eprintln!("{text}");
    Err(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "0123456789.abcDEF_-xyz";

    fn known() -> Hello {
        Hello::Known { version: "1".into(), key: "laptop".into() }
    }

    fn down() -> Hello {
        Hello::Unreachable("connection refused".into())
    }

    fn refused() -> Hello {
        Hello::Refused { status: 403, message: "this device key is not accepted from this address".into() }
    }

    #[test]
    fn the_order_of_the_answers_decides() {
        // The first address answers: the others are not waited for.
        assert_eq!(settle(&[known()], 3), Some(Verdict::Use(0)));
        // The first is down: the second decides once it is in.
        assert_eq!(settle(&[down()], 2), None);
        assert_eq!(settle(&[down(), known()], 2), Some(Verdict::Use(1)));
        // An answer that is not poolgate's never counts, wherever it is.
        assert_eq!(settle(&[Hello::NotPoolgate, known()], 2), Some(Verdict::Use(1)));
        assert_eq!(settle(&[Hello::NotPoolgate, Hello::Status(400)], 2), Some(Verdict::Down));
        // A server that does not know the key ends it, wherever it is in the order.
        assert_eq!(settle(&[Hello::UnknownKey], 2), Some(Verdict::UnknownKey(0)));
        assert_eq!(settle(&[down(), Hello::UnknownKey, known()], 3), Some(Verdict::UnknownKey(1)));
        // A refusal from here does not end it: another address may come from another source.
        assert_eq!(settle(&[refused()], 2), None);
        assert_eq!(settle(&[refused(), known()], 2), Some(Verdict::Use(1)));
        assert_eq!(settle(&[down(), refused()], 2), Some(Verdict::Refused(1)));
        // Nothing usable answered.
        for other in [down(), Hello::AdminListener, Hello::Status(502), Hello::TooLarge, Hello::NotPoolgate] {
            assert_eq!(settle(&[down(), other], 2), Some(Verdict::Down));
        }
        assert_eq!(settle(&[], 0), Some(Verdict::Down));
    }

    #[test]
    fn https_addresses_come_first_then_the_one_that_answered_last() {
        let all: Vec<DeviceUrl> = [
            "http://192.168.1.10:8080",
            "https://gateway.example.org",
            "http://100.64.0.5:8080",
            "https://203.0.113.7",
        ]
        .iter()
        .map(|o| DeviceUrl::parse(&format!("{o}/d/{KEY}")).unwrap())
        .collect();
        assert_eq!(order(&all, None), [1, 3, 0, 2]);
        assert_eq!(order(&all, Some("https://203.0.113.7")), [3, 1, 0, 2]);
        // An http address that answered last still comes after every https one.
        assert_eq!(order(&all, Some("http://192.168.1.10:8080")), [1, 3, 0, 2]);
        assert_eq!(order(&all, Some("http://100.64.0.5:8080")), [1, 3, 2, 0]);
        assert_eq!(order(&all, Some("https://removed.example.org")), [1, 3, 0, 2]);
        let plain: Vec<DeviceUrl> = ["http://192.168.1.10:8080", "http://100.64.0.5:8080"]
            .iter()
            .map(|o| DeviceUrl::parse(&format!("{o}/d/{KEY}")).unwrap())
            .collect();
        assert_eq!(order(&plain, None), [0, 1]);
        assert_eq!(order(&plain, Some("http://100.64.0.5:8080")), [1, 0]);
    }

    /// A listener on an ephemeral port that answers every connection as poolgate answers
    /// `/api/hello` for a known key, until the test ends.
    fn answering() -> String {
        use std::io::{BufRead as _, BufReader, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                    line.clear();
                }
                let body = r#"{"ok":true,"poolgate":"9.9.9","key":"laptop"}"#;
                let _ = reader.into_inner().write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        origin
    }

    /// Listeners on ephemeral ports that accept connections and never answer.
    fn silent(n: usize) -> (Vec<std::net::TcpListener>, Vec<String>) {
        let listeners: Vec<std::net::TcpListener> =
            (0..n).map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap()).collect();
        let ports = listeners.iter().map(|l| l.local_addr().unwrap().port().to_string()).collect();
        (listeners, ports)
    }

    fn devices(origins: &[String]) -> Vec<DeviceUrl> {
        origins.iter().map(|o| DeviceUrl::parse(&format!("{o}/d/{KEY}")).unwrap()).collect()
    }

    #[test]
    fn https_tries_run_at_the_same_time_and_http_ones_one_after_the_other() {
        let wait = Duration::from_secs(1);
        // Two https addresses that never answer are waited for together.
        let (held, ports) = silent(2);
        let mut origins: Vec<String> = ports.iter().map(|p| format!("https://127.0.0.1:{p}")).collect();
        origins.push(answering());
        let all = devices(&origins);
        let started = std::time::Instant::now();
        let (answers, verdict) = check(&all, &order(&all, None), wait);
        let took = started.elapsed();
        assert_eq!(verdict, Verdict::Use(2));
        assert_eq!(answers.len(), 3);
        assert!(matches!(&answers[0], Hello::Unreachable(why) if why.contains("within 1 s")), "{answers:?}");
        // The http address was asked only once both https ones were given up, which their
        // connection attempts do a moment before `wait`.
        let given_up = wait - Duration::from_millis(150);
        assert!(took >= given_up, "the http address was asked before the https ones ended: {took:?}");
        assert!(took < wait * 2, "the https tries ran one after the other: {took:?}");
        drop(held);

        // Two http addresses that never answer are asked one after the other.
        let (held, ports) = silent(2);
        let mut origins: Vec<String> = ports.iter().map(|p| format!("http://127.0.0.1:{p}")).collect();
        origins.push(answering());
        let all = devices(&origins);
        let started = std::time::Instant::now();
        let (answers, verdict) = check(&all, &[0, 1, 2], wait);
        let took = started.elapsed();
        assert_eq!((answers.len(), verdict), (3, Verdict::Use(2)));
        assert!(took >= given_up * 2, "the http tries ran at the same time: {took:?}");

        // The preferred address answers: the others are never asked.
        let started = std::time::Instant::now();
        let (answers, verdict) = check(&all, &[2, 0, 1], wait);
        assert_eq!((answers.len(), verdict), (1, Verdict::Use(0)));
        assert!(started.elapsed() < wait, "{:?}", started.elapsed());
        drop(held);
    }

    #[test]
    fn a_refused_connection_is_told_from_a_silent_server() {
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        let gone = devices(&[closed]);
        let wait = Duration::from_secs(3);
        let started = std::time::Instant::now();
        let (answers, verdict) = check(&gone, &[0], wait);
        let took = started.elapsed();
        assert_eq!(verdict, Verdict::Down);
        let Hello::Unreachable(why) = &answers[0] else { panic!("{answers:?}") };
        assert!(!why.starts_with("no answer"), "a refused connection read as a silent server: {why}");
        // Windows retries a refused connection for about 2 s before it reports it; other
        // systems report it at once.
        let bound = if cfg!(windows) { wait } else { Duration::from_millis(500) };
        assert!(took < bound, "{took:?}");
    }
}
