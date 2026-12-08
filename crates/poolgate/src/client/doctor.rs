//! `poolgate doctor`: reads and reports, changes nothing.

use std::process::ExitCode;

use super::device::{DeviceUrl, no_proxy_covers, shown_value};
use super::hello::Hello;
use super::record::{self, ClientFile, Edit};
use super::route::{self, LAUNCH_WAIT, Verdict};
use super::{Addresses, ClientKind, Ctx, IfDown, jsonedit, launch, tomledit};
use crate::plain_http;

/// One report line.
enum Mark {
    Ok,
    Fail,
    Warn,
    Info,
}

struct Report {
    device: Option<DeviceUrl>,
    required_failed: bool,
}

impl Report {
    fn line(&mut self, mark: Mark, text: &str) {
        let tag = match mark {
            Mark::Ok => "ok  ",
            Mark::Fail => {
                self.required_failed = true;
                "FAIL"
            }
            Mark::Warn => "warn",
            Mark::Info => "info",
        };
        let text = match &self.device {
            Some(d) => d.scrub(text),
            None => text.to_owned(),
        };
        println!("[{tag}] {text}");
    }
}

/// How a client can be used, for the summary.
enum Ready {
    Direct,
    Wrapper,
    /// Its own configuration sends it elsewhere, with or without the wrapper: why.
    Blocked(String),
    NotInstalled,
}

pub(super) fn run(ctx: &Ctx) -> ExitCode {
    let mut r = Report { device: None, required_failed: false };
    let addresses = match ctx.device().and_then(|(device, source)| Ok((ctx.addresses()?, device, source))) {
        Ok((addresses, device, source)) => {
            r.device = Some(device.clone());
            r.line(Mark::Ok, &format!("device URL {} (from {source})", device.shown()));
            Some(addresses)
        }
        Err(e) => {
            r.line(Mark::Fail, &e);
            None
        }
    };
    let file = ctx.client_dir.as_ref().and_then(|d| record::load(d).ok().flatten());

    let mut first_down_other_up = false;
    if let Some(addresses) = &addresses {
        first_down_other_up = address_checks(ctx, &mut r, addresses);
        let picked = addresses.all[0].clone();
        if ctx.proxy_set {
            if ctx.no_proxy.as_deref().is_some_and(|l| no_proxy_covers(l, picked.host())) {
                r.line(Mark::Ok, &format!("a proxy variable is set and NO_PROXY covers {}", picked.host()));
            } else {
                r.line(
                    Mark::Warn,
                    &format!(
                        "a proxy variable is set and NO_PROXY does not cover {}: the poolgate wrappers add it for the client they start",
                        picked.host()
                    ),
                );
            }
        } else {
            r.line(Mark::Info, "no proxy variable is set");
        }
    }

    let claude = claude_checks(ctx, &mut r);
    let codex = codex_checks(ctx, &mut r, file.as_ref());
    let several = addresses.as_ref().is_some_and(|a| a.all.len() > 1);
    let direct: Vec<ClientKind> = [(ClientKind::Claude, &claude), (ClientKind::Codex, &codex)]
        .into_iter()
        .filter(|(_, ready)| matches!(ready, Ready::Direct))
        .map(|(kind, _)| kind)
        .collect();
    if several && !direct.is_empty() {
        r.line(Mark::Info, super::setup::first_address_only(&direct).trim_end_matches('.'));
    }

    println!();
    for (kind, ready) in [(ClientKind::Claude, claude), (ClientKind::Codex, codex)] {
        let state = match &ready {
            Ready::NotInstalled => "not installed".to_owned(),
            _ if addresses.is_none() => "not set up on this computer: run `poolgate setup`".to_owned(),
            Ready::Direct if first_down_other_up => format!(
                "ready with `poolgate {}` now; plain `{}` goes to the first address, which does not answer",
                kind.program(),
                kind.program()
            ),
            Ready::Direct if several => format!(
                "ready with `{}` (through the first address only) and with `poolgate {}` (every address)",
                kind.program(),
                kind.program()
            ),
            Ready::Direct => format!("ready with `{}`", kind.program()),
            Ready::Wrapper => format!("ready with `poolgate {}` (only the launchers are set up)", kind.program()),
            Ready::Blocked(why) => format!("not ready: {why}"),
        };
        let state = if r.required_failed && addresses.is_some() && !matches!(ready, Ready::NotInstalled) {
            format!("{state} once the failed checks above pass")
        } else {
            state
        };
        println!("{}: {state}", kind.label());
    }
    if r.required_failed {
        println!("Some required checks failed.");
        ExitCode::FAILURE
    } else {
        println!("Every required check passed.");
        ExitCode::SUCCESS
    }
}

/// Checks the addresses as the launchers do, in their order and as far as they would, and
/// says which one they would use now and what they do when none answers. The first address,
/// which Claude Code's and the Codex CLI's own files hold, is asked in any case. An address
/// that does not answer fails the report only when no other one does; a server that does
/// not know the key always fails it. Returns true when the first address does not answer
/// as poolgate while another one does.
fn address_checks(ctx: &Ctx, r: &mut Report, addresses: &Addresses) -> bool {
    let all = &addresses.all;
    let state = ctx.client_dir.as_deref().map(record::load_state).unwrap_or_default();
    let order = if addresses.from_var { vec![0] } else { route::order(all, state.last_answered.as_deref()) };
    let (answers, verdict) = route::check(all, &order, LAUNCH_WAIT);
    let tried: Vec<&DeviceUrl> = order.iter().map(|i| &all[*i]).collect();
    let first_place = order.iter().position(|o| *o == 0).unwrap_or_default();
    let first_answer = match answers.get(first_place) {
        Some(answer) => answer.clone(),
        None => super::hello::hello_all(std::slice::from_ref(&all[0]), LAUNCH_WAIT, |_| false)
            .pop()
            .unwrap_or_else(|| Hello::Unreachable("no answer".to_owned())),
    };
    let some_passed = answers.iter().any(Hello::passed) || first_answer.passed();
    // In the order of the client file, the first address first.
    for (i, device) in all.iter().enumerate() {
        let place = order.iter().position(|o| *o == i).unwrap_or_default();
        let role = if i == 0 { "first address" } else { "other address" };
        let answer = if i == 0 { Some(&first_answer) } else { answers.get(place) };
        let Some(answer) = answer else {
            r.line(
                Mark::Info,
                &format!("{role} {}: not asked, since an address tried before it settled it", device.origin()),
            );
            continue;
        };
        let mark = match answer {
            a if a.passed() => Mark::Ok,
            Hello::UnknownKey => Mark::Fail,
            _ if some_passed => Mark::Warn,
            _ => Mark::Fail,
        };
        if all.len() == 1 {
            r.line(mark, &answer.describe());
        } else {
            r.line(mark, &format!("{role} {}: {}", device.origin(), answer.describe()));
        }
        if let Some(warning) = public_http_warning(device.origin()) {
            r.line(Mark::Warn, &warning);
        }
    }
    let first_down_other_up = !first_answer.passed() && some_passed;
    if addresses.from_var {
        r.line(Mark::Info, "POOLGATE_URL is set: the launchers use its address alone, without a check or a fallback");
        return first_down_other_up;
    }
    match verdict {
        Verdict::Use(place) => {
            let last = if state.last_answered.as_deref() == Some(tried[place].origin()) && all.len() > 1 {
                ", the one that answered last"
            } else {
                ""
            };
            r.line(Mark::Ok, &format!("the launchers would use {} now{last}", tried[place].origin()));
        }
        Verdict::UnknownKey(_) => r.line(
            Mark::Info,
            "the launchers would stop: a server does not know this key, and they never fall back then",
        ),
        Verdict::Refused(place) => r.line(
            Mark::Fail,
            &format!("the launchers would stop: {} refuses this key from here", tried[place].origin()),
        ),
        Verdict::Down if addresses.if_down == IfDown::Direct => r.line(
            Mark::Warn,
            "no address answers: the launchers would start the clients on this computer's own sign-in",
        ),
        Verdict::Down => r.line(Mark::Info, "no address answers: the launchers would stop"),
    }
    let default = if addresses.if_down == IfDown::Stop { " (change it with `poolgate setup --if-down`)" } else { "" };
    r.line(
        Mark::Info,
        &format!("if no server answers: {}: {}{default}", addresses.if_down.name(), addresses.if_down.explained()),
    );
    first_down_other_up
}

fn installed(ctx: &Ctx, r: &mut Report, kind: ClientKind) -> bool {
    match ctx.find(kind.program()) {
        Some(program) => {
            let version =
                launch::version(&program, ctx.powershell().as_deref()).unwrap_or_else(|| "version unknown".into());
            r.line(Mark::Ok, &format!("{} {version} ({})", kind.label(), program.path.display()));
            true
        }
        None => {
            r.line(Mark::Info, &format!("{}: not installed (`{}` is not on PATH)", kind.label(), kind.program()));
            false
        }
    }
}

fn claude_checks(ctx: &Ctx, r: &mut Report) -> Ready {
    if !installed(ctx, r, ClientKind::Claude) {
        return Ready::NotInstalled;
    }
    let Some(dir) = ctx.claude_dir.as_ref() else {
        r.line(Mark::Warn, "Claude Code's configuration directory is unknown");
        return Ready::Wrapper;
    };
    let mut direct = false;
    let path = dir.join("settings.json");
    match std::fs::read(&path) {
        Err(_) => r.line(Mark::Info, &format!("{} does not exist", path.display())),
        Ok(bytes) => match jsonedit::inspect(&bytes) {
            Err(why) => {
                r.line(
                    Mark::Warn,
                    &format!(
                        "{} cannot be read with certainty: {why}; `poolgate claude` passes Claude Code a --settings \
                         file of its own that names the poolgate address",
                        path.display()
                    ),
                );
            }
            Ok(view) => {
                match (&view.base_url, &r.device) {
                    (Some(url), Some(d)) if *url == d.full() => {
                        r.line(Mark::Ok, &format!("{} sets env.ANTHROPIC_BASE_URL to this device URL", path.display()));
                        direct = true;
                    }
                    (Some(url), _) => r.line(
                        Mark::Warn,
                        &format!(
                            "{} sets env.ANTHROPIC_BASE_URL to {}, not this device URL: plain `claude` goes there; \
                             `poolgate claude` overrides it with a --settings file of its own",
                            path.display(),
                            shown_value(url)
                        ),
                    ),
                    (None, _) => r.line(Mark::Info, &format!("{} does not set env.ANTHROPIC_BASE_URL", path.display())),
                }
                for w in &view.warnings {
                    r.line(
                        Mark::Warn,
                        &format!("env.{w} is set in {}; Claude Code may use it instead of poolgate", path.display()),
                    );
                }
                if let (true, Some(d)) = (view.proxy_in_env, &r.device)
                    && !view.no_proxy.as_deref().is_some_and(|l| no_proxy_covers(l, d.host()))
                {
                    r.line(
                        Mark::Warn,
                        &format!("{} sets a proxy but its env.NO_PROXY does not cover {}", path.display(), d.host()),
                    );
                }
            }
        },
    }
    let sign_in = dir.join(".credentials.json");
    if sign_in.exists() {
        r.line(Mark::Info, "a Claude Code sign-in file exists (poolgate does not need it)");
    } else {
        r.line(Mark::Info, "no Claude Code sign-in file (none is needed through poolgate)");
    }
    if direct { Ready::Direct } else { Ready::Wrapper }
}

fn codex_checks(ctx: &Ctx, r: &mut Report, file: Option<&ClientFile>) -> Ready {
    if !installed(ctx, r, ClientKind::Codex) {
        return Ready::NotInstalled;
    }
    let Some(dir) = ctx.codex_dir.as_ref() else {
        r.line(Mark::Warn, "the Codex CLI's configuration directory is unknown");
        return Ready::Wrapper;
    };
    let mut direct = false;
    let mut blocked = None;
    let path = dir.join("config.toml");
    match std::fs::read(&path) {
        Err(_) => r.line(Mark::Info, &format!("{} does not exist", path.display())),
        Ok(bytes) => match tomledit::inspect(&bytes) {
            Err(why) => r.line(Mark::Warn, &format!("{} cannot be read with certainty: {why}", path.display())),
            Ok(view) => {
                let base = r.device.as_ref().map(DeviceUrl::codex_base);
                match (&view.block_base_url, &base) {
                    (Some(url), Some(b)) if url == b => r.line(
                        Mark::Ok,
                        &format!("{} holds the poolgate provider block for this device URL", path.display()),
                    ),
                    (Some(url), _) => r.line(
                        Mark::Warn,
                        &format!(
                            "{} holds a poolgate provider block for {}, not this device URL",
                            path.display(),
                            shown_value(url)
                        ),
                    ),
                    (None, _) => r.line(Mark::Info, &format!("{} has no poolgate provider block", path.display())),
                }
                if view.provider_selected {
                    r.line(Mark::Ok, &format!("{} selects it with `{}`", path.display(), tomledit::PROVIDER_LINE));
                } else {
                    r.line(
                        Mark::Info,
                        &format!("{} does not select the poolgate provider at the top level", path.display()),
                    );
                }
                if let Some((profile, provider)) = &view.profile_override {
                    r.line(
                        Mark::Warn,
                        &format!(
                            "{} selects the profile `{profile}`, whose model_provider `{provider}` Codex uses over the top-level one",
                            path.display()
                        ),
                    );
                    blocked = Some(format!(
                        "the profile `{profile}` selected in {} sends it to `{provider}`; remove its model_provider or set it to \"poolgate\"",
                        path.display()
                    ));
                }
                leftover_checks(r, &path, &view, file);
                direct = base.is_some_and(|b| view.in_place(&b));
            }
        },
    }
    if dir.join("auth.json").exists() {
        r.line(Mark::Info, "a Codex sign-in file exists (poolgate does not need it)");
    } else {
        r.line(Mark::Info, "no Codex sign-in file (none is needed through poolgate)");
    }
    match (direct, blocked) {
        (_, Some(why)) => Ready::Blocked(why),
        (true, None) => Ready::Direct,
        (false, None) => Ready::Wrapper,
    }
}

/// The warning for `origin` when it is an http:// address of a public host.
fn public_http_warning(origin: &str) -> Option<String> {
    url::Url::parse(origin).is_ok_and(|u| plain_http::is_public_http(&u)).then(|| {
        format!(
            "{origin} is an http:// address of a host that is not on this machine or a private network: the device \
             key, which travels in the URL, crosses the network in clear. Use the https:// address of a TLS reverse \
             proxy in front of poolgate"
        )
    })
}

/// Top-level keys another provider left in config.toml: a model catalog while poolgate's
/// provider is selected makes every request of the Codex CLI fail; the keys of a provider an
/// earlier setup replaced belong to that provider.
fn leftover_checks(r: &mut Report, path: &std::path::Path, view: &tomledit::CodexView, file: Option<&ClientFile>) {
    let replaced = file.and_then(|f| f.changes.iter().find(|c| c.path == path)).and_then(|c| match &c.edit {
        Edit::Toml(undo) => undo.unchecked_provider(),
        Edit::Json(_) => None,
    });
    let fix = match &replaced {
        Some(_) => {
            "run `poolgate setup` again, which comments it out (`poolgate setup --undo` puts it back), or put \
                    a # in front of it"
        }
        None => "put a # in front of it",
    };
    for key in &view.provider_keys {
        if *key == "model_catalog_json" && view.provider_selected {
            r.line(
                Mark::Fail,
                &format!(
                    "{} sets model_catalog_json at the top level while it selects the poolgate provider: the Codex CLI \
                     then reads its models from another tool's catalog, and the ChatGPT account behind poolgate \
                     refuses them. To fix it, {fix}",
                    path.display()
                ),
            );
        } else if let Some(provider) = &replaced {
            r.line(
                Mark::Warn,
                &format!(
                    "{} still sets {key} at the top level, as the provider `{provider}` that setup replaced had it: \
                     the ChatGPT account behind poolgate may refuse it. To fix it, {fix}",
                    path.display()
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_http_address_of_a_public_host_is_warned_about() {
        let warning = public_http_warning("http://203.0.113.5:8080").unwrap();
        assert!(warning.starts_with("http://203.0.113.5:8080 is an http:// address of a host"), "{warning}");
        assert!(warning.contains("crosses the network in clear"), "{warning}");
        for quiet in [
            "http://192.168.1.10:8080",
            "http://100.64.0.5:8080",
            "http://localhost:8080",
            "http://homeserver:8080",
            "https://gateway.example.org",
            "https://203.0.113.5",
        ] {
            assert_eq!(public_http_warning(quiet), None, "{quiet}");
        }
        assert!(public_http_warning("http://100.128.0.1:8080").is_some());
        assert!(public_http_warning("http://gateway.example.org").is_some());
    }
}
