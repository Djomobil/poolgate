//! `poolgate setup` and `poolgate setup --undo`.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super::device::{BAD_KEY, DeviceUrl, shown_value};
use super::hello::{HELLO_WAIT, Hello, hello, hello_all};
use super::keyrequest::{self, Delivered, HttpRequester, Requester};
use super::record::{self, ClientFile, Edit, FileChange};
use super::{ClientKind, Ctx, IfDown, SetupArgs, URL_VAR, jsonedit, launch, tomledit};
use crate::plain_http;

/// One file setup would write.
struct FilePlan {
    client: ClientKind,
    path: PathBuf,
    current: Option<Vec<u8>>,
    new: Vec<u8>,
    edit: Edit,
}

/// What setup decided for one client.
enum Outcome {
    NotInstalled,
    /// Run through the wrapper: no file change asked for, or the file was left alone.
    Wrapper,
    /// The file points the client at poolgate (or will once applied).
    Configured,
}

pub(super) fn run(ctx: &Ctx, args: SetupArgs) -> ExitCode {
    let result = if args.undo {
        undo(ctx, &args)
    } else if args.list_addresses {
        list(ctx)
    } else {
        apply(ctx, &args, &mut std::io::stdin().lock(), &mut std::io::stdout(), &mut HttpRequester::default())
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("poolgate setup: {e}");
            ExitCode::FAILURE
        }
    }
}

/// What travels in the URL of an http:// address, for `plain_http::refusal`.
const DEVICE_KEY: &str = "the device key, which travels in the URL,";
/// `plain_http::refusal("it", DEVICE_KEY)`, for the answers to the questions.
const PLAIN_HTTP_ANSWER: &str = "it is an http:// address of a host that is not on this machine or a private network: \
                                 the device key, which travels in the URL, would cross the network in clear. Use the \
                                 https:// address of a TLS reverse proxy in front of poolgate, or add --insecure-http \
                                 if the network on the way is yours";

/// Refuses the origin `origin` when it is an http:// address of a public host and `insecure`
/// is not set.
fn plain_http_ok(origin: &str, insecure: bool) -> Result<(), &'static str> {
    match url::Url::parse(origin) {
        Ok(url) if !insecure && plain_http::is_public_http(&url) => Err(PLAIN_HTTP_ANSWER),
        _ => Ok(()),
    }
}

/// `plain_http_ok` for the address an option gave, named `what` in the refusal. An address
/// the client file already holds is not checked again: `poolgate doctor` warns about it.
fn option_http_ok(origin: &str, what: &str, args: &SetupArgs, existing: Option<&ClientFile>) -> Result<(), String> {
    if saved_origins(existing).iter().any(|o| o == origin) {
        return Ok(());
    }
    plain_http_ok(origin, args.insecure_http)
        .map_err(|_| format!("{}. Nothing was written.", plain_http::refusal(what, DEVICE_KEY)))
}

/// The origins of the addresses the client file holds, the first one first.
fn saved_origins(existing: Option<&ClientFile>) -> Vec<String> {
    let Some(file) = existing else { return Vec::new() };
    let first = file.device_url.as_deref().and_then(|u| DeviceUrl::parse(u).ok()).map(|d| d.origin().to_owned());
    first.into_iter().chain(file.addresses.iter().cloned()).collect()
}

/// `--list-addresses`: the addresses of the client file and what the launchers do when none
/// answers. Writes nothing.
fn list(ctx: &Ctx) -> Result<ExitCode, String> {
    let dir = ctx.client_dir.as_ref().ok_or("no configuration directory is known: set POOLGATE_CLIENT_DIR")?;
    let file = record::load(dir)?.unwrap_or_default();
    let first =
        file.device_url.as_deref().ok_or("no address is set up on this computer: run `poolgate setup` first")?;
    let first =
        DeviceUrl::parse(first).map_err(|why| format!("the device URL in the client file is not valid: {why}"))?;
    println!(
        "Addresses of this computer's poolgate server, in the order `poolgate claude` and `poolgate codex` try them:"
    );
    println!(
        "  1. {}  (Claude Code's and the Codex CLI's own files, when setup writes them, hold this one)",
        first.origin()
    );
    for (n, origin) in file.addresses.iter().enumerate() {
        let shown = match first.at(origin) {
            Ok(d) => d.origin().to_owned(),
            Err(_) => format!("{} (not a valid address)", first.scrub(origin)),
        };
        println!("  {}. {shown}", n + 2);
    }
    let if_down = file.if_down.unwrap_or_default();
    let default = if file.if_down.is_none() { ", the default" } else { "" };
    println!("If no server answers: {}{default}: {}.", if_down.name(), if_down.explained());
    println!(
        "The https addresses are tried first, at the same time; then the http ones, one after the other, since \
         they carry the device key in clear. Within each kind, the one that answered last is tried first."
    );
    if ctx.url_var.is_some() {
        println!("{URL_VAR} is set: the launchers use its address alone, and none of these.");
    }
    Ok(ExitCode::SUCCESS)
}

/// Sets this computer up. The guided questions, the key request and the confirmation read
/// their answers from `input`; the questions and the key request write to `out`.
fn apply(
    ctx: &Ctx,
    args: &SetupArgs,
    input: &mut impl BufRead,
    out: &mut impl Write,
    requester: &mut impl Requester,
) -> Result<ExitCode, String> {
    let client_dir = ctx.client_dir.clone().ok_or("no configuration directory is known: set POOLGATE_CLIENT_DIR")?;
    let client_path = client_dir.join(record::FILE_NAME);
    let mut existing = record::load(&client_dir)?;
    // What earlier setups recorded: the Claude Code and Codex CLI files they changed, which
    // still use the device URL they wrote, and which `--undo` puts back.
    let earlier_changes = existing.as_ref().is_some_and(|f| !f.changes.is_empty());
    let previous = existing.as_ref().and_then(|f| f.device_url.as_deref()).and_then(|u| DeviceUrl::parse(u).ok());
    // Set when the client file holds a key the server just delivered, its only copy.
    let mut key_saved = false;
    let (device, checked) = match obtain(ctx, args, existing.as_ref(), input, out, requester)? {
        Obtained::Given(device, checked) => (device, checked),
        Obtained::DryRun | Obtained::Declined => return Ok(ExitCode::SUCCESS),
        Obtained::Delivered(delivered) => {
            let replaced = existing.as_ref().is_some_and(|f| f.device_url.is_some());
            existing = Some(save_key(&client_dir, existing, &delivered.device)?);
            key_saved = true;
            if replaced {
                println!(
                    "Saved the key in poolgate's client file {}, in place of the device URL it held.",
                    client_path.display()
                );
            } else {
                println!("Saved the key in poolgate's client file {}.", client_path.display());
            }
            (delivered.device, None)
        }
    };
    let saved = key_saved.then_some(client_path.as_path());
    println!("Device URL: {}", device.shown());

    // The first address and the key stay as they are: a server that does not answer now
    // does not keep setup from changing the other addresses or what happens when none answers.
    let kept = !key_saved && previous.as_ref() == Some(&device);
    if args.offline {
        println!("Server: not checked (--offline)");
    } else {
        let answer = checked.unwrap_or_else(|| hello(&device));
        if !answer.passed() && kept && answer != Hello::UnknownKey {
            println!("Server: {} (the first address stays as it is)", device.scrub(&answer.describe()));
        } else if !answer.passed() {
            return Err(format!("{}. {}", device.scrub(&answer.describe()), nothing_written(saved, earlier_changes)));
        }
        if let Hello::Known { version, key } = &answer {
            println!("Server: poolgate {version}, key \"{}\"", device.scrub(key));
        }
    }

    let others = other_addresses(args, existing.as_ref(), previous.as_ref(), &device, saved, earlier_changes)?;
    // An answer to the question that only confirms the default is saved without asking
    // whether to apply it: it changes nothing the launchers do.
    let mut default_confirmed = false;
    let if_down = match args.if_down.or_else(|| existing.as_ref().and_then(|f| f.if_down)) {
        Some(choice) => Some(choice),
        None if ctx.interactive && !args.yes => {
            let choice = ask_if_down(input, out)?;
            default_confirmed = choice == IfDown::default();
            Some(choice)
        }
        None => None,
    };

    let powershell = ctx.powershell();
    let mut plans = Vec::new();
    let mut outcomes = Vec::new();
    println!();
    for kind in ClientKind::ALL {
        if !args.clients.is_empty() && !args.clients.contains(&kind) {
            continue;
        }
        let Some(program) = ctx.find(kind.program()) else {
            println!("{}: not installed, skipped", kind.label());
            outcomes.push((kind, Outcome::NotInstalled));
            continue;
        };
        let version = launch::version(&program, powershell.as_deref()).unwrap_or_else(|| "version unknown".into());
        println!("{} {} ({})", kind.label(), version, program.path.display());
        if args.wrapper_only {
            println!("  no file change (--wrapper-only)");
            outcomes.push((kind, Outcome::Wrapper));
            continue;
        }
        match plan_client(ctx, kind, &device, existing.as_ref()) {
            Ok(Some(plan)) => {
                plans.push(plan);
                outcomes.push((kind, Outcome::Configured));
            }
            Ok(None) => outcomes.push((kind, Outcome::Configured)),
            Err(why) => {
                println!("  {why}");
                outcomes.push((kind, Outcome::Wrapper));
            }
        }
    }
    let configured: Vec<ClientKind> =
        outcomes.iter().filter(|(_, o)| matches!(o, Outcome::Configured)).map(|(k, _)| *k).collect();
    if !configured.is_empty() {
        println!("{}", first_address_only(&configured));
    }

    let mut file = existing.clone().unwrap_or_default();
    file.device_url = Some(device.full());
    file.addresses = others;
    file.if_down = if_down;
    let unchanged = existing.as_ref().is_some_and(|e| {
        let compared = if default_confirmed { ClientFile { if_down: e.if_down, ..file.clone() } } else { file.clone() };
        record::encode(e) == record::encode(&compared)
    });
    let client_state = match &existing {
        _ if key_saved && unchanged => "the new key is saved in it",
        _ if key_saved => "the new key is saved in it; update it",
        None => "create it",
        Some(_) if unchanged => "unchanged",
        Some(_) => "update it",
    };
    println!("\npoolgate client file {}: {client_state} (device URL {})", client_path.display(), device.shown());
    let shown_others: Vec<&str> = file.addresses.iter().map(String::as_str).collect();
    println!(
        "  other addresses: {}",
        if shown_others.is_empty() { "none".to_owned() } else { shown_others.join(", ") }
    );
    let choice = file.if_down.unwrap_or_default();
    let default = if file.if_down.is_none() { ", the default" } else { "" };
    println!("  if no server answers: {}{default}: {}", choice.name(), choice.explained());

    if plans.is_empty() && unchanged {
        if !key_saved {
            println!("\nNothing to change.");
        }
        if default_confirmed && !args.dry_run {
            record::save(&client_dir, &file)?;
        }
        print_outcomes(ctx, &outcomes, &device);
        return Ok(ExitCode::SUCCESS);
    }
    if args.dry_run {
        println!("\nDry run: nothing was written.");
        return Ok(ExitCode::SUCCESS);
    }
    if !args.yes {
        match confirm(ctx, input, "Apply these changes?") {
            Ok(true) => {}
            Ok(false) if key_saved => {
                println!("{}", kept_key_ending(ctx, &client_path, &device, &file));
                return Ok(ExitCode::SUCCESS);
            }
            Ok(false) => {
                println!("Nothing was written.");
                return Ok(ExitCode::SUCCESS);
            }
            Err(_) if key_saved => {
                eprintln!("poolgate setup: {NO_TERMINAL_KEPT}");
                println!("{}", kept_key_ending(ctx, &client_path, &device, &file));
                return Ok(ExitCode::FAILURE);
            }
            Err(e) => return Err(e),
        }
    }

    if !client_dir.exists() {
        let created =
            record::create_dirs(&client_dir).map_err(|e| format!("cannot create {} ({e})", client_dir.display()))?;
        if file.created_dirs.is_empty() {
            file.created_dirs = created;
        }
    }
    record::save(&client_dir, &file)?;
    if previous.as_ref().is_some_and(|p| p.at(device.origin()).ok().as_ref() != Some(&device)) {
        forget_claude_settings(&client_dir);
    }

    let mut failed = false;
    for plan in plans {
        if let Err(why) = write_plan(&client_dir, &mut file, plan, &mut outcomes) {
            eprintln!("poolgate setup: {why}");
            failed = true;
        }
    }

    print_outcomes(ctx, &outcomes, &device);
    Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

/// What the plan says when the own files of the clients `kinds` point at poolgate.
pub(super) fn first_address_only(kinds: &[ClientKind]) -> String {
    let files: Vec<&str> = kinds
        .iter()
        .map(|k| match k {
            ClientKind::Claude => "Claude Code's",
            ClientKind::Codex => "the Codex CLI's",
        })
        .collect();
    let plain: Vec<String> = kinds.iter().map(|k| format!("`{}`", k.program())).collect();
    let wrapped: Vec<String> = kinds.iter().map(|k| format!("`poolgate {}`", k.program())).collect();
    let (file, verb, does) = if kinds.len() == 1 { ("file holds", "does", "does") } else { ("files hold", "do", "do") };
    let mut text = format!(
        "{} own {file} the first address only: plain {} {verb} not fall back when it does not answer; {} {does}.",
        files.join(" and "),
        plain.join(" and "),
        wrapped.join(" and ")
    );
    text[..1].make_ascii_uppercase();
    text
}

/// The last lines: how to run each client, and how to undo.
fn print_outcomes(ctx: &Ctx, outcomes: &[(ClientKind, Outcome)], device: &DeviceUrl) {
    println!();
    for (kind, outcome) in outcomes {
        match outcome {
            Outcome::NotInstalled => {}
            Outcome::Configured => {
                println!(
                    "{}: ready, run `{}` as usual (or `poolgate {}`).",
                    kind.label(),
                    kind.program(),
                    kind.program()
                )
            }
            Outcome::Wrapper => match claude_settings_note(ctx, *kind, device) {
                Some(note) => println!("{}: run it with `poolgate {}`; {note}", kind.label(), kind.program()),
                None => println!("{}: run it with `poolgate {}`.", kind.label(), kind.program()),
            },
        }
    }
    println!("To undo: poolgate setup --undo");
}

/// The other addresses the client file will hold: those it holds, without the first
/// address of `device`, then `--remove-address` and `--add-address` applied. When the key
/// is not the one `previous` held, the addresses held are dropped, except, for a renewed
/// secret of the same key, those whose server answers that it knows it. An added address is
/// checked with the key unless `--offline`.
fn other_addresses(
    args: &SetupArgs,
    existing: Option<&ClientFile>,
    previous: Option<&DeviceUrl>,
    device: &DeviceUrl,
    saved: Option<&Path>,
    earlier_changes: bool,
) -> Result<Vec<String>, String> {
    let mut others: Vec<String> = existing.map(|f| f.addresses.clone()).unwrap_or_default();
    others.retain(|o| o != device.origin());
    let same_key = previous.is_some_and(|p| p.at(device.origin()).is_ok_and(|d| d == *device));
    if !same_key && !others.is_empty() {
        let again = |o: &str| format!("`poolgate setup --add-address {o}` adds it again for this key");
        // A renewed secret of the same key: the addresses were the same server's, and are
        // kept when they know the renewed key. Another key may be another server's: the new
        // key is never sent to the previous key's addresses.
        let renewed = previous.is_some_and(|p| p.key_id() == device.key_id());
        if !renewed {
            for o in &others {
                println!("Other address {o}: removed, it was set up for the previous key; {}", again(o));
            }
            others.clear();
        } else if args.offline {
            for o in &others {
                println!(
                    "Other address {o}: removed, the renewed key cannot be checked there with --offline; {}",
                    again(o)
                );
            }
            others.clear();
        } else {
            let devices: Vec<DeviceUrl> = others.iter().filter_map(|o| device.at(o).ok()).collect();
            let order = super::route::order(&devices, None);
            let tried: Vec<DeviceUrl> = order.iter().map(|i| devices[*i].clone()).collect();
            let answers = hello_all(&tried, HELLO_WAIT, |_| false);
            for (d, answer) in tried.iter().zip(&answers) {
                if answer.passed() {
                    println!("Other address {}: {}", d.origin(), d.scrub(&answer.describe()));
                } else {
                    println!(
                        "Other address {}: removed, {}; {}",
                        d.origin(),
                        d.scrub(&answer.describe()),
                        again(d.origin())
                    );
                    others.retain(|o| o != d.origin());
                }
            }
        }
    }
    let first_before = previous.map(|p| p.origin().to_owned());
    for given in &args.remove_addresses {
        let origin = server_address(given)
            .map_err(|why| format!("--remove-address is not a server address: {why}. Nothing was written."))?;
        if let Some(i) = others.iter().position(|o| *o == origin) {
            others.remove(i);
            println!("Other address {origin}: removed");
        } else if origin == device.origin() {
            return Err(format!(
                "--remove-address names {origin}, the address this setup uses first. Nothing was written."
            ));
        } else if first_before.as_deref() != Some(origin.as_str()) {
            return Err(format!(
                "{origin} is not one of this computer's addresses: `poolgate setup --list-addresses` lists them. \
                 Nothing was written."
            ));
        }
    }
    for given in &args.add_addresses {
        let origin = server_address(given)
            .map_err(|why| format!("--add-address is not a server address: {why}. Nothing was written."))?;
        if origin == device.origin() || others.contains(&origin) {
            println!("Other address {origin}: already one of this computer's addresses");
            continue;
        }
        plain_http_ok(&origin, args.insecure_http)
            .map_err(|_| format!("{}. Nothing was written.", plain_http::refusal("--add-address", DEVICE_KEY)))?;
        let at = device.at(&origin).map_err(|why| format!("--add-address is not a server address: {why}"))?;
        if args.offline {
            println!("Other address {origin}: not checked (--offline)");
        } else {
            let answer = hello(&at);
            if !answer.passed() {
                return Err(format!(
                    "--add-address {origin}: {}. {}",
                    at.scrub(&answer.describe()),
                    nothing_written(saved, earlier_changes)
                ));
            }
            println!("Other address {origin}: {}", at.scrub(&answer.describe()));
        }
        others.push(origin);
    }
    Ok(others)
}

const IF_DOWN_INTRO: &str = "\
When no poolgate server answers, `poolgate claude`, `poolgate codex` and `poolgate run` can:
  stop    stop and say which servers they tried;
  direct  start the client on this computer's own sign-in, which talks to its vendor directly.
";
const IF_DOWN_QUESTION: &str = "If no server answers [stop]: ";

/// Asks what the launchers do when no server answers; stop is the default. The end of the
/// input, or `TRIES` wrong answers, keep the default.
fn ask_if_down(input: &mut impl BufRead, out: &mut impl Write) -> Result<IfDown, String> {
    write!(out, "\n{IF_DOWN_INTRO}").map_err(write_failed)?;
    for _ in 0..TRIES {
        write!(out, "{IF_DOWN_QUESTION}").and_then(|()| out.flush()).map_err(write_failed)?;
        let mut line = String::new();
        let read = input.read_line(&mut line).map_err(|e| format!("cannot read the answer ({e})"))?;
        if read == 0 {
            let _ = writeln!(out);
            break;
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "" | "stop" => return Ok(IfDown::Stop),
            "direct" => return Ok(IfDown::Direct),
            _ => writeln!(out, "This answer cannot be used: answer stop or direct.").map_err(write_failed)?,
        }
    }
    writeln!(out, "Kept the default: stop.").map_err(write_failed)?;
    Ok(IfDown::Stop)
}

/// Why the Claude Code and Codex CLI files stay as they are, without a terminal to confirm,
/// once a delivered key is saved.
const NO_TERMINAL_KEPT: &str =
    "the Claude Code and Codex CLI files were left alone: add --yes to change them without a terminal";

/// What "Nothing was written." becomes once a delivered key is saved in `saved`, which may
/// hold the record of `earlier_changes` that `--undo` would put back too.
fn nothing_written(saved: Option<&Path>, earlier_changes: bool) -> String {
    match saved {
        None => "Nothing was written.".to_owned(),
        Some(path) if earlier_changes => format!(
            "Only poolgate's client file {} was written: it keeps the new key; `poolgate setup --undo` would remove \
             it and also undo what earlier setups changed.",
            path.display()
        ),
        Some(path) => format!(
            "Only poolgate's client file {} was written: it keeps the new key, and `poolgate setup --undo` removes it.",
            path.display()
        ),
    }
}

/// Saves the delivered key's device URL in the client file at once: the key exists nowhere
/// else. Returns the client file as saved.
fn save_key(client_dir: &Path, existing: Option<ClientFile>, device: &DeviceUrl) -> Result<ClientFile, String> {
    const LOST: &str = "The key the server delivered is lost with it: delete it in the poolgate web UI (\"Keys\") \
                        and run `poolgate setup` again.";
    let mut file = existing.unwrap_or_default();
    file.device_url = Some(device.full());
    if !client_dir.exists() {
        let created = record::create_dirs(client_dir)
            .map_err(|e| format!("cannot create {} ({e}). {LOST}", client_dir.display()))?;
        if file.created_dirs.is_empty() {
            file.created_dirs = created;
        }
    }
    record::save(client_dir, &file).map_err(|e| format!("{}. {LOST}", device.scrub(&e)))?;
    forget_claude_settings(client_dir);
    Ok(file)
}

/// The last lines when the client file `file`, at `client_path`, holds a new key and the
/// other files are left alone.
fn kept_key_ending(ctx: &Ctx, client_path: &Path, device: &DeviceUrl, file: &ClientFile) -> String {
    let path = client_path.display();
    let earlier = !file.changes.is_empty();
    // `Ctx::device` reads the variable before the client file.
    let var_first = ctx.url_var.as_ref().is_some_and(|u| *u != device.full());
    let mut lines = vec![match (earlier, var_first) {
        (true, false) => format!(
            "\nThe Claude Code and Codex CLI files were left alone: what an earlier setup wrote in them still uses \
             the previous device URL. The new key stays in {path}: run `poolgate setup` again and answer yes to \
             point them at it."
        ),
        // `source` reads the variable before the client file too.
        (true, true) => format!(
            "\nThe Claude Code and Codex CLI files were left alone: what an earlier setup wrote in them still uses \
             the previous device URL. The new key stays in {path}, but {URL_VAR} is set and comes first, for \
             `poolgate setup` as for `poolgate claude` and `poolgate codex`: remove it, then run `poolgate setup` \
             again and answer yes to point them at the new key."
        ),
        (false, true) => format!(
            "\nThe Claude Code and Codex CLI files were left alone. The new key stays in {path}, but {URL_VAR} is \
             set and comes first: `poolgate claude` and `poolgate codex` use the device URL it holds until it is removed."
        ),
        (false, false) => format!(
            "\nThe Claude Code and Codex CLI files were left alone. The new key stays in {path}: \
             `poolgate claude` and `poolgate codex` use it."
        ),
    }];
    // A base URL an earlier setup wrote is set again by the run the lines above ask for.
    let claude_settings = ctx.claude_dir.as_ref().map(|d| d.join("settings.json"));
    let written_by_setup = claude_settings.is_some_and(|p| file.changes.iter().any(|c| c.path == p));
    if !written_by_setup && let Some(note) = claude_settings_note(ctx, ClientKind::Claude, device) {
        lines.push(format!("{}: {note}", ClientKind::Claude.label()));
    }
    lines.push(if earlier {
        "To undo: poolgate setup --undo, which also undoes what earlier setups changed".to_owned()
    } else {
        "To undo: poolgate setup --undo".to_owned()
    });
    lines.join("\n")
}

/// What to know about Claude Code's settings.json when it is not pointed at `device`: it
/// sets another env.ANTHROPIC_BASE_URL, which Claude Code applies over the environment, or
/// cannot be read with certainty. Plain `claude` then goes elsewhere; `poolgate claude`
/// overrides it with a `--settings` file of its own.
fn claude_settings_note(ctx: &Ctx, kind: ClientKind, device: &DeviceUrl) -> Option<String> {
    if kind != ClientKind::Claude {
        return None;
    }
    let path = ctx.claude_dir.as_ref()?.join("settings.json");
    let bytes = std::fs::read(&path).ok()?;
    match jsonedit::inspect(&bytes) {
        Err(_) => Some(format!(
            "{} cannot be read with certainty, so `poolgate claude` passes Claude Code a --settings file of its own \
             that names the poolgate address",
            path.display()
        )),
        Ok(view) => view.base_url.filter(|u| *u != device.full()).map(|_| {
            format!(
                "{} sends plain `claude` to another URL, and `poolgate claude` overrides it with a --settings file of \
                 its own",
                path.display()
            )
        }),
    }
}

/// Where the device URL comes from.
#[derive(Debug)]
enum Source {
    /// A device URL: from --url, POOLGATE_URL, the client file or the guided questions.
    Given(DeviceUrl),
    /// A key request to this server, an origin.
    Request(String),
    /// The key set up in `current`, at the server address `origin`: from --address, a
    /// --remove-address of the first address, or the question of a setup run again.
    Switch { current: DeviceUrl, origin: String },
}

/// What `obtain` ends with.
#[derive(Debug)]
enum Obtained {
    /// The device URL, and the server's answer when it was already asked.
    Given(DeviceUrl, Option<Hello>),
    /// The key the server delivered, not yet saved.
    Delivered(Delivered),
    /// --dry-run with a key request: nothing was requested.
    DryRun,
    /// The device URL already set up is kept: nothing was requested.
    Declined,
}

const NO_DEVICE_URL: &str = "no device URL: pass --url \"http://<server>:8080/d/<key>\"; the poolgate web UI gives the \
                             whole command, ready to copy, when a key is created. Or pass --server http://<server>:8080 \
                             to ask the server for a key, then approve this computer in the web UI";
const NAME_UNUSED: &str = "--name names the key a key request asks for, and this setup sends none: the device URL it \
                           uses already holds a key. Add --server <address> to ask the server for a new key. Nothing \
                           was written.";

/// The device URL from `source`, or from a key request when the source is one or when the
/// server of a switch does not know the key. A key request is never sent with --dry-run.
/// Nothing is written here.
fn obtain(
    ctx: &Ctx,
    args: &SetupArgs,
    existing: Option<&ClientFile>,
    input: &mut impl BufRead,
    out: &mut impl Write,
    requester: &mut impl Requester,
) -> Result<Obtained, String> {
    // Set when the owner already agreed that a delivered key replaces the one set up.
    let mut agreed = false;
    let server = match source(ctx, args, existing, input, out)? {
        Source::Given(_) if args.name.is_some() => return Err(NAME_UNUSED.into()),
        Source::Given(device) => return Ok(Obtained::Given(device, None)),
        Source::Request(server) => server,
        Source::Switch { current, origin } => {
            let device = current.at(&origin).map_err(|why| format!("{origin} is not a server address: {why}"))?;
            if args.offline {
                return Ok(Obtained::Given(device, None));
            }
            let answer = hello(&device);
            if answer.passed() {
                return Ok(Obtained::Given(device, Some(answer)));
            }
            if answer != Hello::UnknownKey {
                return Err(format!("{origin}: {}. Nothing was written.", device.scrub(&answer.describe())));
            }
            if args.dry_run {
                writeln!(
                    out,
                    "Dry run: the server at {origin} does not know this computer's key; a key request there would \
                     ask it for one. Nothing was requested or written."
                )
                .map_err(|e| format!("cannot write ({e})"))?;
                return Ok(Obtained::DryRun);
            }
            if !ctx.interactive || args.yes {
                return Err(format!(
                    "the server at {origin} does not know this computer's key, or it is disabled there: ask it for a \
                     key with `poolgate setup --server {origin}`. Nothing was written."
                ));
            }
            writeln!(
                out,
                "The server at {origin} does not know this computer's key, or it is disabled there. A key request \
                 asks it for a new one, which replaces the key in the client file."
            )
            .map_err(|e| format!("cannot write ({e})"))?;
            if !confirm(ctx, input, "Ask the server for a new key?")? {
                println!("Nothing was written.");
                return Ok(Obtained::Declined);
            }
            agreed = true;
            origin
        }
    };
    let name = match &args.name {
        Some(name) => keyrequest::checked_name(name)?,
        None => keyrequest::default_name(ctx.host_name.as_deref()),
    };
    if args.dry_run {
        writeln!(
            out,
            "Dry run: a key named \"{name}\" would be requested from {server}; nothing was requested or written."
        )
        .map_err(|e| format!("cannot write ({e})"))?;
        return Ok(Obtained::DryRun);
    }
    // The client file's device URL holds a secret the web UI showed once; the delivered key
    // takes its place before any other question, so the owner agrees to that first.
    if let Some(previous) = existing.and_then(|f| f.device_url.as_deref()).filter(|_| !agreed) {
        let shown = DeviceUrl::parse(previous).map(|d| format!(" ({})", d.shown())).unwrap_or_default();
        if !args.yes && !ctx.interactive {
            return Err(format!(
                "this computer's client file already holds a device URL{shown}, which the key this request brings \
                 would replace: add --yes to replace it without a terminal. Nothing was written."
            ));
        }
        writeln!(
            out,
            "This computer's client file already holds a device URL{shown}. The key this request brings replaces it \
             there, and the web UI cannot show the previous one again."
        )
        .map_err(|e| format!("cannot write ({e})"))?;
        if !args.yes && !confirm(ctx, input, "Ask the server for a new key?")? {
            println!("Nothing was written.");
            return Ok(Obtained::Declined);
        }
    }
    keyrequest::request_key(requester, &server, &name, out).map(Obtained::Delivered)
}

/// Where the device URL comes from: --url, else --server (a key request), else --address
/// (the key set up, at another server address), else POOLGATE_URL, else the client file,
/// else the guided questions, asked on `out` with the answers read from `input` when
/// standard input is a terminal. With the client file, a terminal and no option that says
/// what to do with the addresses, the question of a setup run again comes first.
fn source(
    ctx: &Ctx,
    args: &SetupArgs,
    existing: Option<&ClientFile>,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<Source, String> {
    if let Some(url) = &args.url {
        let device = DeviceUrl::parse(url).map_err(|why| format!("--url is not a valid device URL: {why}"))?;
        option_http_ok(device.origin(), "--url", args, existing)?;
        return Ok(Source::Given(device));
    }
    if let Some(server) = &args.server {
        let origin = server_address(server)
            .map_err(|why| format!("--server is not a server address: {why}. Nothing was written."))?;
        option_http_ok(&origin, "--server", args, existing)?;
        return Ok(Source::Request(origin));
    }
    if let Some(address) = &args.address {
        let origin = server_address(address)
            .map_err(|why| format!("--address is not a server address: {why}. Nothing was written."))?;
        // `Ctx::device` reads the variable before the client file.
        let current = match &ctx.url_var {
            Some(url) => DeviceUrl::parse(url).ok(),
            None => existing.and_then(|f| f.device_url.as_deref()).and_then(|u| DeviceUrl::parse(u).ok()),
        };
        let current = current.ok_or_else(|| {
            "--address keeps the key already set up on this computer, and none is: pass --url with the whole \
             device URL, or --server to ask the server for a key. Nothing was written."
                .to_owned()
        })?;
        if origin == current.origin() {
            return Ok(Source::Given(current));
        }
        option_http_ok(&origin, "--address", args, existing)?;
        return Ok(Source::Switch { current, origin });
    }
    if let Some(url) = &ctx.url_var {
        let device = DeviceUrl::parse(url).map_err(|why| format!("{URL_VAR} is not a valid device URL: {why}"))?;
        option_http_ok(device.origin(), URL_VAR, args, existing)?;
        return Ok(Source::Given(device));
    }
    if let Some(file) = existing.filter(|f| f.device_url.is_some()) {
        let current = DeviceUrl::parse(file.device_url.as_deref().unwrap_or_default())
            .map_err(|why| format!("the device URL in the client file is not valid: {why}"))?;
        if let Some(next) = promoted(args, file, &current)? {
            return Ok(Source::Switch { current, origin: next });
        }
        let acts = !args.add_addresses.is_empty() || !args.remove_addresses.is_empty() || args.if_down.is_some();
        if ctx.interactive && !args.yes && !acts {
            return ask_again(file, current, input, out, args.insecure_http);
        }
        return Ok(Source::Given(current));
    }
    if !ctx.interactive {
        return Err(NO_DEVICE_URL.into());
    }
    ask_device_url(input, out, args.offline, args.insecure_http)
}

/// The address that becomes the first when `--remove-address` names the first one: the
/// next of the client file's addresses that is not removed too.
fn promoted(args: &SetupArgs, file: &ClientFile, current: &DeviceUrl) -> Result<Option<String>, String> {
    let removed: Vec<String> = args.remove_addresses.iter().filter_map(|a| server_address(a).ok()).collect();
    if !removed.iter().any(|r| r == current.origin()) {
        return Ok(None);
    }
    match file.addresses.iter().find(|a| !removed.contains(a)) {
        Some(next) => {
            println!("First address {}: removed; {next} becomes the first", current.origin());
            Ok(Some(next.clone()))
        }
        None => Err(format!(
            "--remove-address names {}, the only address left: `poolgate setup --undo` removes poolgate's set-up \
             instead. Nothing was written.",
            current.origin()
        )),
    }
}

/// The question of a setup run again with a client file: the server set up is shown, and
/// Enter keeps it. Another server address keeps the key; a whole device URL brings another.
fn ask_again(
    file: &ClientFile,
    current: DeviceUrl,
    input: &mut impl BufRead,
    out: &mut impl Write,
    insecure: bool,
) -> Result<Source, String> {
    let others = if file.addresses.is_empty() { "none".to_owned() } else { file.addresses.join(", ") };
    write!(
        out,
        "This computer is set up for poolgate.\n  Server: {}\n  Other addresses: {others}\nPress Enter to keep this \
         server, or enter another server address (the key stays the same) or a whole device URL.\n",
        current.origin()
    )
    .map_err(write_failed)?;
    let question = format!("Server address [{}]: ", current.origin());
    let saved = saved_origins(Some(file));
    ask(input, out, &question, |answer| {
        if unquoted(answer).is_empty() {
            return Ok(Source::Given(current.clone()));
        }
        match first_answer(answer)? {
            First::Server(origin) if origin == current.origin() => Ok(Source::Given(current.clone())),
            First::Server(origin) => {
                if !saved.contains(&origin) {
                    plain_http_ok(&origin, insecure)?;
                }
                Ok(Source::Switch { current: current.clone(), origin })
            }
            First::Device(device) => {
                if !saved.iter().any(|o| o == device.origin()) {
                    plain_http_ok(device.origin(), insecure)?;
                }
                Ok(Source::Given(device))
            }
        }
    })
}

/// `--server`, `--address`, `--add-address` and `--remove-address`: the server's address
/// alone, read as http:// without a scheme, as its origin.
fn server_address(answer: &str) -> Result<String, &'static str> {
    const KEY_GIVEN: &str = "this is a device key; give the server's address alone, as in http://192.168.1.10:8080";
    let answer = unquoted(answer);
    if answer.is_empty() {
        return Err("nothing was entered");
    }
    if key_alone(answer) {
        return Err(KEY_GIVEN);
    }
    let text = with_scheme(answer)?;
    match DeviceUrl::server(&text) {
        Some(origin) if key_in_host(&origin) => Err(KEY_GIVEN),
        Some(origin) => Ok(origin),
        None if DeviceUrl::parse(&text).is_ok() => {
            Err("this is a whole device URL, which already holds a key; pass it with --url")
        }
        None => Err("it must be the server's address alone, as in http://192.168.1.10:8080"),
    }
}

/// The server address an empty answer to the guided question stands for: the device
/// listener's default address.
const DEFAULT_SERVER: &str = "http://127.0.0.1:8080";
/// Wrong answers to one guided question before setup gives up.
const TRIES: usize = 3;

const INTRO: &str = "\
This computer has no poolgate address yet. It needs a device URL, the server's device
address followed by this computer's key:
    http://127.0.0.1:8080/d/<key>
There are two ways to give it one:
  - Paste the device URL the poolgate web UI shows once, as a ready-made command, when a
    key is created or its secret renewed (\"Keys\" > \"Create key\", or \"Rotate secret\").
  - Or enter only the server address and leave the key empty: this computer then asks the
    server for a key, and you approve it in the web UI (\"Keys\", under \"Key requests\").
Devices use the server's device address, port 8080 by default, not the address of the web UI.
The address in brackets, http://127.0.0.1:8080, is this computer: keep it only on the server.

";
const KEY_QUESTION: &str = "Device key, the part after /d/ (leave empty to ask the server for one): ";
const KEY_ALONE: &str = "this is the key alone; enter the server address first, the key comes next";
const NOT_AN_ADDRESS: &str = "it is not a network address; a device URL looks like http://127.0.0.1:8080/d/<key>";
const OFFLINE_NO_KEY: &str = "nothing was entered, and with --offline the key must be given: asking the server for one \
                              needs the server";

/// The answer to the first guided question.
enum First {
    Device(DeviceUrl),
    /// A server address alone, as its origin.
    Server(String),
}

/// The answer to the key question.
enum Key {
    Device(DeviceUrl),
    /// Empty: ask the server for a key.
    Request,
}

/// Asks for the device URL on `out` and reads the answers from `input`: the whole device
/// URL, or a server address then the key, or a server address then nothing for a key
/// request (refused with `offline`). An http:// address of a public host is refused unless
/// `insecure`. A wrong answer is explained in one line that never repeats it, and the same
/// question is asked again, `TRIES` times at most.
fn ask_device_url(
    input: &mut impl BufRead,
    out: &mut impl Write,
    offline: bool,
    insecure: bool,
) -> Result<Source, String> {
    write!(out, "{INTRO}").map_err(write_failed)?;
    let question = format!("Server address or device URL [{DEFAULT_SERVER}]: ");
    let first = |answer: &str| {
        let first = first_answer(answer)?;
        match &first {
            First::Device(device) => plain_http_ok(device.origin(), insecure)?,
            First::Server(origin) => plain_http_ok(origin, insecure)?,
        }
        Ok(first)
    };
    let server = match ask(input, out, &question, first)? {
        First::Device(device) => return Ok(Source::Given(device)),
        First::Server(origin) => origin,
    };
    let key = |answer: &str| {
        let key = key_answer(&server, answer, offline)?;
        if let Key::Device(device) = &key {
            plain_http_ok(device.origin(), insecure)?;
        }
        Ok(key)
    };
    match ask(input, out, KEY_QUESTION, key)? {
        Key::Device(device) => Ok(Source::Given(device)),
        Key::Request => Ok(Source::Request(server)),
    }
}

/// Asks `question` until `check` accepts the answer, `TRIES` times at most.
fn ask<T>(
    input: &mut impl BufRead,
    out: &mut impl Write,
    question: &str,
    check: impl Fn(&str) -> Result<T, &'static str>,
) -> Result<T, String> {
    for _ in 0..TRIES {
        write!(out, "{question}").and_then(|()| out.flush()).map_err(write_failed)?;
        let mut line = String::new();
        let read =
            input.read_line(&mut line).map_err(|e| format!("cannot read the answer ({e}). Nothing was written."))?;
        if read == 0 {
            let _ = writeln!(out);
            return Err("no device URL was given: the input ended. Nothing was written.".into());
        }
        match check(&line) {
            Ok(value) => return Ok(value),
            Err(why) => writeln!(out, "This answer cannot be used: {why}.").map_err(write_failed)?,
        }
    }
    Err(format!("no valid device URL was given ({TRIES} wrong answers). Nothing was written."))
}

fn write_failed(e: std::io::Error) -> String {
    format!("cannot write the question ({e})")
}

/// The first answer: empty for the default server address, a server address alone, or a
/// whole device URL. An address without a scheme is read as http://.
fn first_answer(answer: &str) -> Result<First, &'static str> {
    let answer = unquoted(answer);
    if answer.is_empty() {
        return Ok(First::Server(DEFAULT_SERVER.to_owned()));
    }
    not_a_command(answer)?;
    // A key alone would otherwise be read as a host name, and printed as one.
    if key_alone(answer) {
        return Err(KEY_ALONE);
    }
    let text = with_scheme(answer)?;
    match DeviceUrl::server(&text) {
        Some(origin) if key_in_host(&origin) => Err(KEY_ALONE),
        Some(origin) => Ok(First::Server(origin)),
        None => DeviceUrl::parse(&text).map(First::Device),
    }
}

/// The key answer: empty for a key request, a key alone, `/d/<key>`, `d/<key>`, or a whole
/// device URL, whose server address then replaces `server`.
fn key_answer(server: &str, answer: &str, offline: bool) -> Result<Key, &'static str> {
    let answer = unquoted(answer);
    if answer.is_empty() {
        return if offline { Err(OFFLINE_NO_KEY) } else { Ok(Key::Request) };
    }
    not_a_command(answer)?;
    let answer = answer.strip_suffix('/').unwrap_or(answer);
    let key = answer.strip_prefix("/d/").or_else(|| answer.strip_prefix("d/"));
    let key = match key {
        Some(key) => key,
        None if answer.contains('/') => return DeviceUrl::parse(&with_scheme(answer)?).map(Key::Device),
        None => answer,
    };
    if pg_core::keys::parse_presented(key).is_none() {
        return Err(BAD_KEY);
    }
    DeviceUrl::parse(&format!("{server}/d/{key}")).map(Key::Device)
}

/// The answer without the spaces and quotes around it, which a copy from the ready-made
/// command brings along.
fn unquoted(answer: &str) -> &str {
    answer.trim().trim_matches(|c| c == '"' || c == '\'').trim()
}

/// Refuses the whole `poolgate setup --url "..."` command pasted as an answer.
fn not_a_command(answer: &str) -> Result<(), &'static str> {
    if answer.starts_with("poolgate ") || answer.contains("--url") {
        return Err("this is the whole command; run it as it is, or paste only the address between its quotes");
    }
    Ok(())
}

/// True when `answer` starts with the shape of a key, alone or after `/d/`: 10 hexadecimal
/// characters, a dot, then letters, digits, `-` or `_` up to the first `/` or `:`.
fn key_alone(answer: &str) -> bool {
    let rest = answer.strip_prefix("/d/").or_else(|| answer.strip_prefix("d/")).unwrap_or(answer);
    let head = rest.split(['/', ':']).next().unwrap_or_default();
    head.split_once('.').is_some_and(|(id, secret)| {
        id.len() == 10
            && id.bytes().all(|b| b.is_ascii_hexdigit())
            && !secret.is_empty()
            && secret.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// True when the host of `url` has the shape of a key, or of a key's secret alone: one label
/// of 40 or more letters, digits, `-` or `_` (a secret has 43). Given as a server address,
/// such a host would be printed in full on the "Device URL:" line.
fn key_in_host(url: &str) -> bool {
    let Some(host) = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)) else {
        return false;
    };
    key_alone(&host) || (host.len() >= 40 && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

/// `answer` with http:// in front when it names no scheme. A scheme-less answer that reads
/// as a file path (a backslash, a leading `/`, a drive letter such as `C:`) or starts with
/// the `d/` of a device URL is refused: the http parser would take its first letter or the
/// `d` for a host.
fn with_scheme(answer: &str) -> Result<String, &'static str> {
    if answer.contains("://") {
        return Ok(answer.to_owned());
    }
    let b = answer.as_bytes();
    let drive =
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b.get(2), None | Some(b'/' | b'\\'));
    if drive || answer.contains('\\') || answer.starts_with('/') || answer.starts_with("d/") {
        return Err(NOT_AN_ADDRESS);
    }
    Ok(format!("http://{answer}"))
}

/// Asks a yes/no question on the terminal, the answer read from `input`; no is the default.
fn confirm(ctx: &Ctx, input: &mut impl BufRead, question: &str) -> Result<bool, String> {
    if !ctx.interactive {
        return Err("nothing was written: add --yes to apply without a terminal".into());
    }
    print!("\n{question} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    input.read_line(&mut line).map_err(|e| format!("cannot read the answer ({e})"))?;
    Ok(matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: left alone, it cannot be read ({e})", path.display())),
    }
}

/// The change for one client, printed; `None` when its file already points at poolgate.
/// An error says why the file is left alone. `existing` holds the record of earlier setups,
/// which may name the provider an earlier one replaced in config.toml.
fn plan_client(
    ctx: &Ctx,
    kind: ClientKind,
    device: &DeviceUrl,
    existing: Option<&ClientFile>,
) -> Result<Option<FilePlan>, String> {
    let wrapper = format!("run it with `poolgate {}` instead", kind.program());
    let (dir, name) = match kind {
        ClientKind::Claude => (ctx.claude_dir.as_ref(), "settings.json"),
        ClientKind::Codex => (ctx.codex_dir.as_ref(), "config.toml"),
    };
    let dir = dir.ok_or_else(|| format!("its configuration directory is unknown; {wrapper}"))?;
    let path = dir.join(name);
    let current = read_optional(&path)?;
    let show = path.display();
    match kind {
        ClientKind::Claude => {
            let plan = jsonedit::apply(
                current.as_deref(),
                &device.full(),
                device.host(),
                ctx.proxy_set,
                ctx.no_proxy.as_deref(),
            )
            .map_err(|why| format!("{show}: left alone, {why}; {wrapper}"))?;
            for w in &plan.warnings {
                println!(
                    "  warning: env.{w} is set in {show}; Claude Code may use it instead of poolgate (left unchanged)"
                );
            }
            if !plan.changed() {
                println!("  {show}: already points at this device URL");
                return Ok(None);
            }
            if current.is_none() {
                println!("  {show}: create it with env.ANTHROPIC_BASE_URL = {}", device.shown());
            } else {
                let was =
                    plan.previous_base_url.as_deref().map(|p| format!(" (was {})", shown_value(p))).unwrap_or_default();
                if plan.sets_base_url {
                    println!("  {show}: set env.ANTHROPIC_BASE_URL to {}{was}", device.shown());
                }
            }
            if plan.adds_no_proxy {
                println!(
                    "  {show}: add {} to env.NO_PROXY, because a proxy variable is set and Claude Code must reach poolgate directly",
                    device.host()
                );
            }
            Ok(Some(FilePlan { client: kind, path, current, new: plan.bytes, edit: Edit::Json(plan.undo) }))
        }
        ClientKind::Codex => {
            let earlier =
                existing.and_then(|f| f.changes.iter().find(|c| c.path == path)).and_then(|c| match &c.edit {
                    Edit::Toml(undo) => undo.unchecked_provider(),
                    Edit::Json(_) => None,
                });
            let plan = tomledit::apply(current.as_deref(), &device.codex_base(), earlier.as_deref())
                .map_err(|why| format!("{show}: left alone, {why}; {wrapper}"))?;
            if !plan.changed() {
                println!("  {show}: already selects the poolgate provider for this device URL");
                return Ok(None);
            }
            if current.is_none() {
                println!("  {show}: create it");
            }
            match plan.block {
                tomledit::BlockChange::Added => println!(
                    "  {show}: add the poolgate provider block at the end, between `{}` and `{}`",
                    tomledit::BEGIN,
                    tomledit::END
                ),
                tomledit::BlockChange::Updated => println!("  {show}: update the poolgate provider block"),
                tomledit::BlockChange::Unchanged => {}
            }
            if plan.sets_provider {
                let was = plan
                    .previous_provider
                    .as_deref()
                    .map(|p| format!(" (replaces `{}`)", p.trim()))
                    .unwrap_or_default();
                println!("  {show}: set `{}` in the top-level part{was}", tomledit::PROVIDER_LINE);
            }
            if let Some(provider) = &plan.foreign_provider {
                for (_, line) in &plan.set_aside {
                    println!(
                        "  {show}: comment out `{}`, left from the provider `{provider}` that poolgate's replaces: the \
                         ChatGPT account behind poolgate may refuse it (`poolgate setup --undo` puts it back)",
                        line.lines().next().unwrap_or_default().trim()
                    );
                }
            }
            if let Ok(tomledit::CodexView { profile_override: Some((profile, provider)), .. }) =
                tomledit::inspect(&plan.bytes)
            {
                println!(
                    "  warning: the profile `{profile}` selected in {show} sets model_provider `{provider}`, which the Codex CLI uses instead of poolgate (left unchanged)"
                );
            }
            Ok(Some(FilePlan { client: kind, path, current, new: plan.bytes, edit: Edit::Toml(plan.undo) }))
        }
    }
}

/// Backs the file up (once), records the change, then writes the file.
fn write_plan(
    client_dir: &Path,
    file: &mut ClientFile,
    plan: FilePlan,
    outcomes: &mut [(ClientKind, Outcome)],
) -> Result<(), String> {
    let show = plan.path.display().to_string();
    let index = file.changes.iter().position(|c| c.path == plan.path);
    let leave_alone = |outcomes: &mut [(ClientKind, Outcome)]| {
        if let Some(o) = outcomes.iter_mut().find(|(k, _)| *k == plan.client) {
            o.1 = Outcome::Wrapper;
        }
    };
    // The file setup recorded is gone: what it was before is in the old backup, if any,
    // which stays where it is; the file written now is a new one.
    let index = match (index, &plan.current) {
        (Some(i), None) => {
            if let Some(b) = file.changes[i].backup.as_ref().filter(|b| b.exists()) {
                println!("{show}: no longer exists; the copy taken by an earlier setup stays in {}", b.display());
            }
            file.changes.remove(i);
            None
        }
        (i, _) => i,
    };
    let mut created_dirs = Vec::new();
    let backup = match (&plan.current, index) {
        (_, Some(i)) => file.changes[i].backup.clone(),
        (Some(bytes), None) => {
            let backup = record::backup_path(&plan.path);
            if backup.exists() {
                leave_alone(outcomes);
                return Err(format!(
                    "{show}: left alone, {} already exists and is not from this setup; move it away or restore it first",
                    backup.display()
                ));
            }
            // A copy keeps the file's permissions: settings that hold a secret stay private.
            let copied = std::fs::copy(&plan.path, &backup).and_then(|_| std::fs::read(&backup));
            if !copied.as_ref().is_ok_and(|c| c == bytes) {
                let _ = std::fs::remove_file(&backup);
                leave_alone(outcomes);
                let why =
                    copied.err().map_or_else(|| "the file changed while it was copied".to_owned(), |e| e.to_string());
                return Err(format!("{show}: left alone, cannot write the backup {} ({why})", backup.display()));
            }
            Some(backup)
        }
        (None, None) => {
            if let Some(parent) = plan.path.parent() {
                created_dirs =
                    record::create_dirs(parent).map_err(|e| format!("cannot create {} ({e})", parent.display()))?;
            }
            None
        }
    };
    let change = FileChange {
        client: plan.client,
        path: plan.path.clone(),
        backup,
        created_dirs,
        written_len: plan.new.len() as u64,
        written_hash: record::fingerprint(&plan.new),
        edited_between: false,
        edit: plan.edit,
    };
    match index {
        Some(i) => {
            let older = &file.changes[i];
            let edit = match (&older.edit, &change.edit) {
                (Edit::Json(o), Edit::Json(n)) => Edit::Json(jsonedit::JsonUndo::merge(o, n)),
                (Edit::Toml(o), Edit::Toml(n)) => Edit::Toml(tomledit::TomlUndo::merge(o, n)),
                (_, n) => n.clone(),
            };
            // Edits made since the last setup are part of the file now; the backup, taken
            // before them, must not be put back over them.
            let edited_between =
                older.edited_between || plan.current.as_deref().is_some_and(|c| !older.unchanged_since(c));
            file.changes[i] = FileChange {
                edit,
                backup: older.backup.clone(),
                created_dirs: older.created_dirs.clone(),
                edited_between,
                ..change
            };
        }
        None => file.changes.push(change),
    }
    record::save(client_dir, file)?;
    record::write_replacing(&plan.path, &plan.new).map_err(|e| format!("cannot write {show} ({e})"))?;
    println!("wrote {show}");
    Ok(())
}

/// What undo does to one recorded file.
enum Action {
    /// Put the backup bytes back, or delete a file setup created.
    Restore,
    /// Write these bytes: what setup added is removed, the user's later edits stay.
    Rewrite(Vec<u8>),
    /// Delete the file: setup created it and nothing else is left in it.
    Delete,
    /// Nothing to do to the file itself.
    Nothing,
    /// The file is left alone and its record kept.
    Keep,
}

fn undo(ctx: &Ctx, args: &SetupArgs) -> Result<ExitCode, String> {
    let client_dir = ctx.client_dir.clone().ok_or("no configuration directory is known: set POOLGATE_CLIENT_DIR")?;
    let client_path = client_dir.join(record::FILE_NAME);
    let Some(file) = record::load(&client_dir)? else {
        if !args.dry_run {
            remove_launch_files(&client_dir)?;
        }
        println!("Nothing to undo: there is no client file at {}.", client_path.display());
        return Ok(ExitCode::SUCCESS);
    };
    let scrub = |text: &str| match file.device_url.as_deref().and_then(|u| DeviceUrl::parse(u).ok()) {
        Some(d) => d.scrub(text),
        None => text.to_owned(),
    };

    let mut actions = Vec::new();
    for change in &file.changes {
        let show = change.path.display();
        let action = match std::fs::read(&change.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if change.backup.is_some() {
                    println!("{show}: no longer exists; left as it is (the original stays in the backup next to it)");
                    Action::Keep
                } else {
                    println!("{show}: already removed");
                    Action::Nothing
                }
            }
            Err(e) => {
                println!("{show}: cannot be read ({e}); left alone");
                Action::Keep
            }
            Ok(current)
                if !change.edited_between
                    && change.unchanged_since(&current)
                    && (change.backup.as_ref().is_some_and(|b| b.is_file()) || change.backup.is_none()) =>
            {
                if change.backup.is_some() {
                    println!("{show}: put back as it was before setup, from its backup");
                } else {
                    println!("{show}: delete it (setup created it)");
                }
                Action::Restore
            }
            Ok(current) => {
                let result = match &change.edit {
                    Edit::Json(u) => jsonedit::undo(&current, u).map(|(b, k)| (jsonedit::is_empty_object(&b), b, k)),
                    Edit::Toml(u) => tomledit::undo(&current, u).map(|(b, k)| (tomledit::is_blank(&b), b, k)),
                };
                match result {
                    Ok((empty, bytes, kept)) => {
                        if change.edited_between && change.unchanged_since(&current) {
                            println!("{show}: changed between two setups; remove only what setup added");
                        } else {
                            println!("{show}: changed since setup; remove only what setup added");
                        }
                        for k in kept {
                            println!("  {k} is no longer what setup wrote; left as it is");
                        }
                        if change.backup.is_none() && empty {
                            println!("  nothing else is left in it: delete it (setup created it)");
                            Action::Delete
                        } else if bytes == current {
                            Action::Nothing
                        } else {
                            Action::Rewrite(bytes)
                        }
                    }
                    Err(why) => {
                        let backup = change
                            .backup
                            .as_ref()
                            .map(|b| format!("; the original is in {}", b.display()))
                            .unwrap_or_default();
                        println!("{show}: left alone, it can no longer be read with certainty ({why}){backup}");
                        Action::Keep
                    }
                }
            }
        };
        actions.push(action);
    }
    for path in record::launch_files(&client_dir) {
        if path.ends_with(record::STATE_FILE_NAME) {
            println!(
                "{}: delete it (written by `poolgate claude`, `poolgate codex` and `poolgate run` to remember the \
                 address that answered last)",
                path.display()
            );
        } else {
            println!("{}: delete it (written by `poolgate claude`; it holds the device URL)", path.display());
        }
    }
    println!("{}: delete it once everything above is undone", client_path.display());

    if args.dry_run {
        println!("\nDry run: nothing was written.");
        return Ok(ExitCode::SUCCESS);
    }
    if !args.yes && !confirm(ctx, &mut std::io::stdin().lock(), "Undo these changes?")? {
        println!("Nothing was written.");
        return Ok(ExitCode::SUCCESS);
    }

    let mut remaining = Vec::new();
    let mut failed = false;
    for (change, action) in file.changes.iter().zip(actions) {
        let done = match action {
            Action::Restore => match &change.backup {
                Some(b) => std::fs::read(b).and_then(|bytes| record::write_replacing(&change.path, &bytes)),
                None => std::fs::remove_file(&change.path),
            },
            Action::Rewrite(bytes) => record::write_replacing(&change.path, &bytes),
            Action::Delete => std::fs::remove_file(&change.path),
            Action::Nothing => Ok(()),
            Action::Keep => {
                remaining.push(change.clone());
                continue;
            }
        };
        match done {
            Ok(()) => {
                if let Some(b) = &change.backup {
                    let _ = std::fs::remove_file(b);
                }
                record::remove_empty_dirs(&change.created_dirs);
            }
            Err(e) => {
                eprintln!("poolgate setup: {}: {}", change.path.display(), scrub(&e.to_string()));
                remaining.push(change.clone());
                failed = true;
            }
        }
    }

    if remaining.is_empty() {
        remove_launch_files(&client_dir)?;
        std::fs::remove_file(&client_path).map_err(|e| format!("cannot delete {} ({e})", client_path.display()))?;
        record::remove_empty_dirs(&file.created_dirs);
        println!("Undone. `poolgate claude` and `poolgate codex` need `poolgate setup` again before use.");
    } else {
        let kept = ClientFile { changes: remaining, ..file };
        record::save(&client_dir, &kept)?;
        println!("Partly undone: {} keeps the record of the files left alone.", client_path.display());
        failed = true;
    }
    Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

/// Deletes the settings files `poolgate claude` wrote for a key the client file no longer
/// holds; the next launch writes the one it needs.
fn forget_claude_settings(client_dir: &Path) {
    for path in record::launch_files(client_dir) {
        if !path.ends_with(record::STATE_FILE_NAME) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Deletes the files the launchers write next to the client file; the settings files of
/// `poolgate claude` hold the device URL.
fn remove_launch_files(client_dir: &Path) -> Result<(), String> {
    for path in record::launch_files(client_dir) {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot delete {} ({e})", path.display())),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::keyrequest::script::Script;

    const KEY: &str = "a1b2c3d4e5.S3cretS3cretS3cret_-xyz";
    const KEY_ID: &str = "a1b2c3d4e5";
    const SECRET: &str = "S3cretS3cretS3cret";
    /// A secret of the generated length, 43 characters.
    const LONG_SECRET: &str = "S3cretS3cretS3cretS3cretS3cretS3cretS3cret_";

    /// Checks that `text` holds neither the key id nor the secret, in any letter case, nor
    /// the text `typed` stands for, nor any answer line of 6 characters or more that is not
    /// part of the fixed text of the questions.
    fn assert_no_echo(text: &str, answers: &str) {
        let lower = text.to_lowercase();
        for part in [KEY_ID, SECRET, LONG_SECRET, "typed"] {
            assert!(!lower.contains(&part.to_lowercase()), "{part} in:\n{text}");
        }
        let fixed = format!("{INTRO}Server address or device URL [{DEFAULT_SERVER}]: {KEY_QUESTION}").to_lowercase();
        for line in answers.lines().map(|l| unquoted(l).to_lowercase()) {
            if line.len() >= 6 && !fixed.contains(&line) {
                assert!(!lower.contains(&line), "{line} in:\n{text}");
            }
        }
    }

    /// Runs the guided question on `answers` and checks that neither what it printed nor its
    /// error repeats them or holds a part of a key.
    fn guided(answers: &str) -> (Result<DeviceUrl, String>, String) {
        let (result, printed) = guided_source(answers, false);
        let result = result.map(|source| match source {
            Source::Given(device) => device,
            Source::Request(server) => panic!("a key request to {server}\n{printed}"),
            Source::Switch { origin, .. } => panic!("a switch to {origin}\n{printed}"),
        });
        (result, printed)
    }

    /// `guided` that also returns a key request, with or without --offline.
    fn guided_source(answers: &str, offline: bool) -> (Result<Source, String>, String) {
        let mut input = answers.as_bytes();
        let mut out = Vec::new();
        let result = ask_device_url(&mut input, &mut out, offline, true);
        let printed = String::from_utf8(out).unwrap();
        assert_no_echo(&printed, answers);
        if let Err(e) = &result {
            assert_no_echo(e, answers);
        }
        (result, printed)
    }

    fn full(answers: &str) -> String {
        let (result, printed) = guided(answers);
        result.unwrap_or_else(|e| panic!("{e}\n{printed}")).full()
    }

    #[test]
    fn a_whole_device_url_ends_the_questions() {
        let (result, printed) = guided(&format!("http://gateway.example.org:8080/d/{KEY}\n"));
        assert_eq!(result.unwrap().full(), format!("http://gateway.example.org:8080/d/{KEY}"));
        assert!(printed.starts_with("This computer has no poolgate address yet."), "{printed}");
        assert!(printed.contains("leave the key empty") && printed.contains("\"Key requests\""), "{printed}");
        assert!(printed.contains("    http://127.0.0.1:8080/d/<key>\n"), "{printed}");
        assert!(printed.contains("\"Keys\" > \"Create key\""), "{printed}");
        assert!(printed.ends_with("Server address or device URL [http://127.0.0.1:8080]: "), "{printed}");
        assert!(!printed.contains("Device key"), "{printed}");
        assert_eq!(
            full(&format!("  \"https://gateway.example.org/d/{KEY}/\"  \n")),
            format!("https://gateway.example.org/d/{KEY}")
        );
    }

    #[test]
    fn an_empty_answer_takes_the_default_server() {
        let (result, printed) = guided(&format!("\n{KEY}\n"));
        assert_eq!(result.unwrap().full(), format!("http://127.0.0.1:8080/d/{KEY}"));
        assert!(printed.ends_with(KEY_QUESTION), "{printed}");
        assert!(!printed.contains("cannot be used"), "{printed}");
    }

    #[test]
    fn a_server_address_then_the_key() {
        assert_eq!(
            full(&format!("http://homeserver.lan:9000\n{KEY}\n")),
            format!("http://homeserver.lan:9000/d/{KEY}")
        );
        assert_eq!(
            full(&format!("https://gateway.example.org/\n{KEY}\n")),
            format!("https://gateway.example.org/d/{KEY}")
        );
    }

    #[test]
    fn an_address_without_a_scheme_is_read_as_http() {
        assert_eq!(full(&format!("127.0.0.1:8080\n{KEY}\n")), format!("http://127.0.0.1:8080/d/{KEY}"));
        assert_eq!(full(&format!("homeserver:8080\n{KEY}\n")), format!("http://homeserver:8080/d/{KEY}"));
        assert_eq!(full(&format!("localhost:8080/d/{KEY}\n")), format!("http://localhost:8080/d/{KEY}"));
        assert_eq!(full(&format!("\nhomeserver:8080/d/{KEY}\n")), format!("http://homeserver:8080/d/{KEY}"));
    }

    #[test]
    fn the_key_in_every_accepted_form() {
        let server = "http://homeserver:8080";
        for answer in [KEY.to_owned(), format!("/d/{KEY}"), format!("d/{KEY}"), format!("{KEY}/"), format!("'{KEY}'")] {
            assert_eq!(full(&format!("{server}\n{answer}\n")), format!("{server}/d/{KEY}"), "{answer}");
        }
        // A whole device URL at the key question replaces the server address given before.
        assert_eq!(
            full(&format!("{server}\nhttps://other.example/d/{KEY}\n")),
            format!("https://other.example/d/{KEY}")
        );
    }

    #[test]
    fn a_wrong_answer_is_explained_and_asked_again() {
        let (result, printed) = guided(&format!("typed:8080/x\nhttp://h:8080/d/{KEY}\n"));
        assert_eq!(result.unwrap().full(), format!("http://h:8080/d/{KEY}"));
        assert!(printed.contains("This answer cannot be used: its path must be exactly /d/<key>.\n"), "{printed}");
        assert_eq!(printed.matches("Server address or device URL").count(), 2, "{printed}");

        let (result, printed) = guided(&format!("\ntyped.S3cretS3cretS3cret\n{KEY}\n"));
        assert_eq!(result.unwrap().full(), format!("http://127.0.0.1:8080/d/{KEY}"));
        assert!(printed.contains(&format!("This answer cannot be used: {BAD_KEY}.")), "{printed}");
        assert_eq!(printed.matches(KEY_QUESTION).count(), 2, "{printed}");

        for (answers, reason) in [
            (format!("{KEY}\nhttp://h/d/{KEY}\n"), "this is the key alone"),
            (format!("poolgate setup --url \"http://h/d/{KEY}\"\nhttp://h/d/{KEY}\n"), "this is the whole command"),
            (format!("ftp://typed\nhttp://h/d/{KEY}\n"), "it must be a full address starting with http:// or https://"),
            (format!("http://typed:8080/d/\nhttp://h/d/{KEY}\n"), "the key after /d/ is missing"),
        ] {
            let (result, printed) = guided(&answers);
            assert!(result.is_ok(), "{printed}");
            assert!(printed.contains(&format!("This answer cannot be used: {reason}")), "{printed}");
        }
    }

    #[test]
    fn a_key_alone_is_never_taken_for_a_host() {
        for answer in
            [KEY.to_owned(), format!("{KEY}/"), format!("{KEY}:8080"), format!("/d/{KEY}/"), format!("d/{KEY}")]
        {
            assert_eq!(
                first_answer(&answer).err(),
                Some("this is the key alone; enter the server address first, the key comes next")
            );
        }
        for host in ["deadbeef12.example.org:8080", "homeserver.lan", "127.0.0.1:8080"] {
            assert!(matches!(first_answer(host), Ok(First::Server(_))), "{host}");
        }
    }

    #[test]
    fn three_wrong_answers_end_the_command() {
        let (result, printed) = guided("ftp://typed\ntyped words\nhttp://typed/x\nhttp://h:8080\n");
        let e = result.unwrap_err();
        assert!(e.contains("no valid device URL was given") && e.contains("Nothing was written."), "{e}");
        assert_eq!(printed.matches("This answer cannot be used").count(), 3, "{printed}");
        assert!(!printed.contains("Device key"), "{printed}");

        let (result, printed) = guided(&format!("\ntyped\n/d/typed\nhttp://typed/x\n{KEY}\n"));
        let e = result.unwrap_err();
        assert!(e.contains("no valid device URL was given") && e.contains("Nothing was written."), "{e}");
        assert_eq!(printed.matches(KEY_QUESTION).count(), 3, "{printed}");
    }

    #[test]
    fn the_end_of_input_ends_at_once() {
        for answers in ["", "\n", "http://homeserver:8080\n", "ftp://typed\n"] {
            let (result, printed) = guided(answers);
            let e = result.unwrap_err();
            assert!(e.contains("the input ended") && e.contains("Nothing was written."), "{answers:?}: {e}");
            assert!(printed.ends_with(": \n"), "{answers:?}: {printed}");
        }
    }

    #[test]
    fn a_wrong_whole_url_at_the_key_question_is_asked_again() {
        let (result, printed) = guided(&format!("http://homeserver:8080\nhttp://h/x/d/{KEY}\n{KEY}\n"));
        assert_eq!(result.unwrap().full(), format!("http://homeserver:8080/d/{KEY}"));
        assert!(printed.contains("This answer cannot be used: its path must be exactly /d/<key>.\n"), "{printed}");
        assert_eq!(printed.matches(KEY_QUESTION).count(), 2, "{printed}");

        let (result, printed) =
            guided(&format!("http://homeserver:8080\nftp://other.example/d/{KEY}\nhttps://other.example/d/{KEY}\n"));
        assert_eq!(result.unwrap().full(), format!("https://other.example/d/{KEY}"));
        assert!(
            printed.contains("This answer cannot be used: it must be a full address starting with http://"),
            "{printed}"
        );
        assert_eq!(printed.matches(KEY_QUESTION).count(), 2, "{printed}");
    }

    #[test]
    fn a_key_in_the_host_is_never_taken_for_a_server() {
        for answer in [
            format!("http://{KEY}"),
            format!("https://{KEY}:8080"),
            format!("HTTP://{KEY}/"),
            format!("http://{LONG_SECRET}"),
            LONG_SECRET.to_owned(),
            format!("{LONG_SECRET}:8080"),
        ] {
            assert_eq!(first_answer(&answer).err(), Some(KEY_ALONE), "{answer}");
        }
        for host in ["http://deadbeef12.example.org", "https://deadbeef12.example.org:8443/", "gateway.example.org"] {
            assert!(matches!(first_answer(host), Ok(First::Server(_))), "{host}");
        }
        // A whole device URL is left to DeviceUrl::parse, whatever its host looks like.
        let whole = format!("http://deadbeef12.lan:8080/d/{KEY}");
        assert!(matches!(first_answer(&whole), Ok(First::Device(d)) if d.full() == whole));
        assert!(matches!(key_answer("http://homeserver:8080", &whole, false), Ok(Key::Device(d)) if d.full() == whole));

        let (result, printed) = guided(&format!("https://{KEY}:8080\nhttp://homeserver:8080\n{KEY}\n"));
        assert_eq!(result.unwrap().full(), format!("http://homeserver:8080/d/{KEY}"));
        assert!(printed.contains(&format!("This answer cannot be used: {KEY_ALONE}.")), "{printed}");
    }

    #[test]
    fn a_file_path_is_not_a_network_address() {
        for answer in ["C:\\", "D:", "c:/Users/me", "d/", "/d/", "/x", "C:\\Users\\me\\key.txt", "homeserver\\share"] {
            assert_eq!(first_answer(answer).err(), Some(NOT_AN_ADDRESS), "{answer}");
        }
        assert!(matches!(first_answer("a:8080"), Ok(First::Server(s)) if s == "http://a:8080"));
        assert_eq!(key_answer("http://homeserver:8080", "C:/Users/me/key.txt", false).err(), Some(NOT_AN_ADDRESS));

        let (result, printed) = guided(&format!("C:\\Users\\me\\key.txt\nhttp://homeserver:8080/d/{KEY}\n"));
        assert_eq!(result.unwrap().full(), format!("http://homeserver:8080/d/{KEY}"));
        assert!(printed.contains(&format!("This answer cannot be used: {NOT_AN_ADDRESS}.")), "{printed}");
    }

    /// `source` with `answers` on the reader: the device URL, or `request <server>` for a key
    /// request; what it printed; and how many bytes of `answers` it left unread.
    fn from_sources(
        ctx: &Ctx,
        args: &SetupArgs,
        file: Option<&ClientFile>,
        answers: &str,
    ) -> (Result<String, String>, String, usize) {
        let mut input = answers.as_bytes();
        let mut out = Vec::new();
        let result = source(ctx, args, file, &mut input, &mut out).map(|s| match s {
            Source::Given(device) => device.full(),
            Source::Request(server) => format!("request {server}"),
            Source::Switch { origin, .. } => format!("switch {origin}"),
        });
        (result, String::from_utf8(out).unwrap(), input.len())
    }

    #[test]
    fn the_question_comes_last_and_only_on_a_terminal() {
        let [a, b, c, asked] = ["a", "b", "c", "homeserver:8080"].map(|h| format!("http://{h}/d/{KEY}"));
        let answers = format!("{asked}\n");
        let terminal = Ctx { interactive: true, url_var: Some(b.clone()), ..Ctx::default() };
        let with_url = SetupArgs { url: Some(a.clone()), ..SetupArgs::default() };
        let with_server = SetupArgs { server: Some("homeserver.lan:9000".into()), ..SetupArgs::default() };
        let both = SetupArgs { url: Some(a.clone()), ..with_server.clone() };
        let requested = "request http://homeserver.lan:9000".to_owned();
        let file = ClientFile { device_url: Some(c.clone()), ..ClientFile::default() };
        let no_var = Ctx { url_var: None, ..terminal.clone() };
        let none = SetupArgs::default();

        // Each source is taken before the next, and none of them reads or prints anything:
        // --url, --server (a key request even with POOLGATE_URL and the client file), the
        // variable, the client file.
        for (ctx, args, file, expected) in [
            (&terminal, &with_url, Some(&file), &a),
            (&terminal, &both, Some(&file), &a),
            (&terminal, &with_server, Some(&file), &requested),
            (&no_var, &with_server, Some(&file), &requested),
            (&Ctx::default(), &with_server, None, &requested),
            (&terminal, &none, Some(&file), &b),
            (&Ctx::default(), &none, Some(&file), &c),
            (&no_var, &SetupArgs { yes: true, ..none.clone() }, Some(&file), &c),
        ] {
            let (result, printed, unread) = from_sources(ctx, args, file, &answers);
            assert_eq!(result.as_ref(), Ok(expected));
            assert!(printed.is_empty(), "{printed}");
            assert_eq!(unread, answers.len());
        }

        // A source that is not valid ends the command; the next one is not tried.
        let bad_url = SetupArgs { url: Some("http://a/x".into()), ..SetupArgs::default() };
        let (result, printed, _) = from_sources(&terminal, &bad_url, Some(&file), &answers);
        assert!(result.unwrap_err().starts_with("--url is not a valid device URL"));
        assert!(printed.is_empty());
        let bad_server = SetupArgs { server: Some("http://a/x".into()), ..SetupArgs::default() };
        let (result, _, _) = from_sources(&terminal, &bad_server, Some(&file), &answers);
        assert_eq!(
            result.unwrap_err(),
            "--server is not a server address: it must be the server's address alone, as in http://192.168.1.10:8080. Nothing was written."
        );
        let bad_var = Ctx { url_var: Some("http://b/x".into()), ..terminal.clone() };
        let (result, _, _) = from_sources(&bad_var, &none, Some(&file), &answers);
        assert!(result.unwrap_err().starts_with("POOLGATE_URL is not a valid device URL"));

        // With no source, the guided question on a terminal, else the message naming --url
        // and --server.
        let (result, printed, unread) = from_sources(&no_var, &none, None, &answers);
        assert_eq!(result, Ok(asked));
        assert!(printed.starts_with(INTRO), "{printed}");
        assert_eq!(unread, 0);
        let (result, printed, unread) = from_sources(&Ctx::default(), &none, None, &answers);
        let e = result.unwrap_err();
        assert!(e.starts_with("no device URL: pass --url \"http://<server>:8080/d/<key>\""), "{e}");
        assert!(e.contains("Or pass --server http://<server>:8080 to ask the server for a key"), "{e}");
        assert!(printed.is_empty());
        assert_eq!(unread, answers.len());
    }

    #[test]
    fn server_takes_a_server_address_alone() {
        for (given, origin) in [
            ("homeserver.lan:9000", "http://homeserver.lan:9000"),
            ("https://gateway.example.org/", "https://gateway.example.org"),
            (" \"http://127.0.0.1:8080\" ", "http://127.0.0.1:8080"),
        ] {
            assert_eq!(server_address(given).as_deref(), Ok(origin), "{given}");
        }
        for (given, why) in [
            (KEY.to_owned(), "this is a device key"),
            (format!("{KEY}:8080"), "this is a device key"),
            (format!("http://{LONG_SECRET}"), "this is a device key"),
            (
                format!("http://homeserver:8080/d/{KEY}"),
                "this is a whole device URL, which already holds a key; pass it with --url",
            ),
            ("http://homeserver:8080/typed".to_owned(), "it must be the server's address alone"),
            ("ftp://typed".to_owned(), "it must be the server's address alone"),
            ("C:\\typed".to_owned(), NOT_AN_ADDRESS),
            ("  ".to_owned(), "nothing was entered"),
        ] {
            let e = server_address(&given).unwrap_err();
            assert!(e.starts_with(why), "{given}: {e}");
            assert_no_echo(e, &given);
        }
    }

    /// `obtain` with `answers` on the reader and `script` standing for the server: nothing
    /// leaves this process. Checks that neither what it printed nor its error holds the key.
    fn obtained(
        ctx: &Ctx,
        args: &SetupArgs,
        file: Option<&ClientFile>,
        answers: &str,
        script: &mut Script,
    ) -> (Result<Obtained, String>, String) {
        let mut input = answers.as_bytes();
        let mut out = Vec::new();
        let result = obtain(ctx, args, file, &mut input, &mut out, script);
        let printed = String::from_utf8(out).unwrap();
        let error = result.as_ref().err().cloned().unwrap_or_default();
        for text in [&printed, &error] {
            assert!(!text.contains(SECRET) && !text.contains(KEY_ID), "{text}");
        }
        (result, printed)
    }

    fn delivered(result: Result<Obtained, String>, printed: &str) -> Delivered {
        match result {
            Ok(Obtained::Delivered(d)) => d,
            Ok(other) => panic!("{other:?}\n{printed}"),
            Err(e) => panic!("{e}\n{printed}"),
        }
    }

    #[test]
    fn enter_then_enter_asks_the_default_server_for_a_key() {
        let ctx = Ctx { interactive: true, host_name: Some("LAPTOP-7\n".into()), ..Ctx::default() };
        let mut script = Script::approving(KEY, "LAPTOP-7");
        let (result, printed) = obtained(&ctx, &SetupArgs::default(), None, "\n\n", &mut script);
        let d = delivered(result, &printed);
        assert_eq!(d.device.full(), format!("{DEFAULT_SERVER}/d/{KEY}"));
        assert_eq!(d.key, "LAPTOP-7");
        assert_eq!(script.servers[0], DEFAULT_SERVER);
        assert_eq!(script.sent[0].name, "LAPTOP-7");
        assert!(
            printed.contains(&format!("{KEY_QUESTION}Asking {DEFAULT_SERVER} for a key named \"LAPTOP-7\" ...\n")),
            "{printed}"
        );
        assert!(printed.contains("The code shown there must be:  K7QD-3MXA\n"), "{printed}");
        assert!(printed.ends_with("Approved: key \"LAPTOP-7\".\n"), "{printed}");
        assert!(!printed.contains("cannot be used"), "{printed}");
    }

    #[test]
    fn a_key_request_names_the_key_after_name_or_the_computer() {
        let ctx = Ctx { host_name: Some("LAPTOP-7".into()), ..Ctx::default() };
        let server = SetupArgs { server: Some("homeserver:8080".into()), ..SetupArgs::default() };
        let mut script = Script::approving(KEY, "LAPTOP-7");
        let (result, printed) = obtained(&ctx, &server, None, "", &mut script);
        assert_eq!(delivered(result, &printed).device.full(), format!("http://homeserver:8080/d/{KEY}"));
        assert_eq!((script.servers[0].as_str(), script.sent[0].name.as_str()), ("http://homeserver:8080", "LAPTOP-7"));

        let named = SetupArgs { name: Some("  work laptop ".into()), ..server.clone() };
        let mut script = Script::approving(KEY, "work laptop");
        let (result, printed) = obtained(&Ctx::default(), &named, None, "", &mut script);
        delivered(result, &printed);
        assert_eq!(script.sent[0].name, "work laptop");

        let mut script = Script::approving(KEY, "computer");
        let (result, printed) = obtained(&Ctx::default(), &server, None, "", &mut script);
        delivered(result, &printed);
        assert_eq!(script.sent[0].name, "computer");

        // A --name that breaks the rule of a key name sends nothing.
        for bad in ["   ", "typed\u{1}", &"typed".repeat(13)] {
            let args = SetupArgs { name: Some(bad.to_owned()), ..server.clone() };
            let mut silent = Script::default();
            let (result, _) = obtained(&ctx, &args, None, "", &mut silent);
            let e = result.unwrap_err();
            assert!(e.starts_with("--name must") && e.ends_with("Nothing was written.") && !e.contains("typed"), "{e}");
            assert!(silent.servers.is_empty());
        }
    }

    #[test]
    fn name_is_refused_without_a_key_request() {
        let name = SetupArgs { name: Some("laptop".into()), ..SetupArgs::default() };
        let var = Ctx { url_var: Some(format!("http://b/d/{KEY}")), ..Ctx::default() };
        let file = ClientFile { device_url: Some(format!("http://c/d/{KEY}")), ..ClientFile::default() };
        let terminal = Ctx { interactive: true, ..Ctx::default() };
        let whole = format!("http://homeserver:8080/d/{KEY}\n");
        for (ctx, file, answers) in
            [(&var, None, ""), (&Ctx::default(), Some(&file), ""), (&terminal, None, whole.as_str())]
        {
            let mut silent = Script::default();
            let (result, _) = obtained(ctx, &name, file, answers, &mut silent);
            assert_eq!(result.unwrap_err(), NAME_UNUSED);
            assert!(silent.servers.is_empty());
        }
        // The guided questions that end in a key request use it.
        let mut script = Script::approving(KEY, "laptop");
        let (result, printed) = obtained(&terminal, &name, None, "homeserver:8080\n\n", &mut script);
        assert_eq!(delivered(result, &printed).device.full(), format!("http://homeserver:8080/d/{KEY}"));
        assert_eq!(script.sent[0].name, "laptop");
    }

    #[test]
    fn a_dry_run_sends_no_key_request() {
        let args = SetupArgs { server: Some("homeserver:8080".into()), dry_run: true, ..SetupArgs::default() };
        let mut silent = Script::default();
        let (result, printed) = obtained(&Ctx::default(), &args, None, "", &mut silent);
        assert!(matches!(result, Ok(Obtained::DryRun)), "{printed}");
        assert_eq!(
            printed,
            "Dry run: a key named \"computer\" would be requested from http://homeserver:8080; nothing was requested or written.\n"
        );

        let terminal = Ctx { interactive: true, ..Ctx::default() };
        let dry = SetupArgs { dry_run: true, ..SetupArgs::default() };
        let (result, printed) = obtained(&terminal, &dry, None, "\n\n", &mut silent);
        assert!(matches!(result, Ok(Obtained::DryRun)), "{printed}");
        assert!(
            printed
                .ends_with(&format!("would be requested from {DEFAULT_SERVER}; nothing was requested or written.\n")),
            "{printed}"
        );
        assert!(silent.servers.is_empty() && silent.sent.is_empty());
    }

    #[test]
    fn a_key_request_asks_before_it_replaces_the_device_url_set_up() {
        let file = ClientFile { device_url: Some(format!("http://homeserver:8080/d/{KEY}")), ..ClientFile::default() };
        let server = SetupArgs { server: Some("homeserver:8080".into()), ..SetupArgs::default() };
        let terminal = Ctx { interactive: true, ..Ctx::default() };
        let notice = "This computer's client file already holds a device URL (http://homeserver:8080/d/";

        // Without a terminal and without --yes, nothing is sent.
        let mut silent = Script::default();
        let (result, printed) = obtained(&Ctx::default(), &server, Some(&file), "", &mut silent);
        let e = result.unwrap_err();
        assert!(
            e.starts_with("this computer's client file already holds a device URL (http://homeserver:8080/d/"),
            "{e}"
        );
        assert!(e.ends_with("would replace: add --yes to replace it without a terminal. Nothing was written."), "{e}");
        assert!(printed.is_empty() && silent.servers.is_empty());

        // Answering no keeps it and sends nothing.
        let (result, printed) = obtained(&terminal, &server, Some(&file), "n\n", &mut silent);
        assert!(matches!(result, Ok(Obtained::Declined)), "{printed}");
        assert!(printed.starts_with(notice), "{printed}");
        assert!(printed.ends_with(
            "The key this request brings replaces it there, and the web UI cannot show the previous one again.\n"
        ));
        assert!(silent.servers.is_empty());

        // Yes, or --yes, asks the server.
        let mut script = Script::approving(KEY, "laptop");
        let (result, printed) = obtained(&terminal, &server, Some(&file), "y\n", &mut script);
        delivered(result, &printed);
        assert!(printed.starts_with(notice), "{printed}");
        let yes = SetupArgs { yes: true, ..server.clone() };
        let mut script = Script::approving(KEY, "laptop");
        let (result, printed) = obtained(&Ctx::default(), &yes, Some(&file), "", &mut script);
        delivered(result, &printed);
        assert!(printed.starts_with(notice), "{printed}");

        // A client file without a device URL asks nothing.
        let mut script = Script::approving(KEY, "laptop");
        let (result, printed) = obtained(&Ctx::default(), &server, Some(&ClientFile::default()), "", &mut script);
        delivered(result, &printed);
        assert!(!printed.contains("already holds"), "{printed}");
    }

    #[test]
    fn the_endings_after_a_kept_key_tell_what_still_holds() {
        const OLD: &str = "f0e1d2c3b4.0ldS3cret0ldS3cret";
        let folder = crate::test_dir::TestDir::new("setup-endings");
        let root = folder.path();
        std::fs::create_dir_all(root.join("claude")).unwrap();
        let settings = root.join("claude").join("settings.json");
        std::fs::write(&settings, format!(r#"{{"env":{{"ANTHROPIC_BASE_URL":"http://homeserver:8080/d/{OLD}"}}}}"#))
            .unwrap();
        let client = root.join("client").join("client.json");
        let device = DeviceUrl::parse(&format!("http://homeserver:8080/d/{KEY}")).unwrap();
        let ctx = Ctx { claude_dir: Some(root.join("claude")), ..Ctx::default() };
        let fresh = ClientFile { device_url: Some(device.full()), ..ClientFile::default() };
        let change = FileChange {
            client: ClientKind::Claude,
            path: settings.clone(),
            backup: None,
            created_dirs: Vec::new(),
            written_len: 0,
            written_hash: String::new(),
            edited_between: false,
            edit: Edit::Json(jsonedit::JsonUndo { created_env: false, members: Vec::new() }),
        };
        let earlier = ClientFile { changes: vec![change], ..fresh.clone() };
        let show = client.display();

        // A first setup: Claude Code's settings.json, which setup did not write, applies over
        // `poolgate claude`.
        let text = kept_key_ending(&ctx, &client, &device, &fresh);
        assert_eq!(
            text,
            format!(
                "\nThe Claude Code and Codex CLI files were left alone. The new key stays in {show}: `poolgate claude` and \
                 `poolgate codex` use it.\nClaude Code: {} sends plain `claude` to another URL, and `poolgate claude` \
                 overrides it with a --settings file of its own\nTo undo: poolgate setup --undo",
                settings.display()
            )
        );
        // After an earlier setup that wrote it: run setup again, and undo goes further back.
        let text = kept_key_ending(&ctx, &client, &device, &earlier);
        assert_eq!(
            text,
            format!(
                "\nThe Claude Code and Codex CLI files were left alone: what an earlier setup wrote in them still uses \
                 the previous device URL. The new key stays in {show}: run `poolgate setup` again and answer yes to \
                 point them at it.\nTo undo: poolgate setup --undo, which also undoes what earlier setups changed"
            )
        );
        // POOLGATE_URL comes before the client file for the wrappers.
        let var = Ctx { url_var: Some(format!("http://homeserver:8080/d/{OLD}")), claude_dir: None, ..ctx.clone() };
        let text = kept_key_ending(&var, &client, &device, &fresh);
        assert!(text.contains(&format!("The new key stays in {show}, but POOLGATE_URL is set and comes first: `poolgate claude` and `poolgate codex` use the device URL it holds until it is removed.")), "{text}");
        // After an earlier setup too, the variable must go before setup can use the new key.
        let text = kept_key_ending(&var, &client, &device, &earlier);
        assert_eq!(
            text,
            format!(
                "\nThe Claude Code and Codex CLI files were left alone: what an earlier setup wrote in them still uses \
                 the previous device URL. The new key stays in {show}, but POOLGATE_URL is set and comes first, for \
                 `poolgate setup` as for `poolgate claude` and `poolgate codex`: remove it, then run `poolgate setup` \
                 again and answer yes to point them at the new key.\nTo undo: poolgate setup --undo, which also undoes \
                 what earlier setups changed"
            )
        );
        for text in [kept_key_ending(&ctx, &client, &device, &fresh), kept_key_ending(&var, &client, &device, &earlier)]
        {
            assert!(!text.contains(SECRET) && !text.contains(KEY_ID) && !text.contains("0ldS3cret"), "{text}");
        }

        assert_eq!(nothing_written(None, true), "Nothing was written.");
        assert_eq!(
            nothing_written(Some(&client), false),
            format!(
                "Only poolgate's client file {show} was written: it keeps the new key, and `poolgate setup --undo` removes it."
            )
        );
        assert_eq!(
            nothing_written(Some(&client), true),
            format!(
                "Only poolgate's client file {show} was written: it keeps the new key; `poolgate setup --undo` would \
                 remove it and also undo what earlier setups changed."
            )
        );
    }

    #[test]
    fn with_offline_the_key_question_needs_a_key() {
        let (result, printed) = guided_source(&format!("homeserver:8080\n\n{KEY}\n"), true);
        assert!(
            matches!(result, Ok(Source::Given(d)) if d.full() == format!("http://homeserver:8080/d/{KEY}")),
            "{printed}"
        );
        assert!(printed.contains(&format!("This answer cannot be used: {OFFLINE_NO_KEY}.\n")), "{printed}");
        let (result, _) = guided_source("homeserver:8080\n\n", false);
        assert!(matches!(result, Ok(Source::Request(s)) if s == "http://homeserver:8080"));
    }

    /// A listener on an ephemeral port that answers one request as poolgate answers
    /// `/api/hello` for a known key named `key`. Returns its origin, and the request line it
    /// was sent once it has answered.
    fn hello_stub(key: &str) -> (String, std::thread::JoinHandle<String>) {
        stub("200 OK", serde_json::json!({"ok": true, "poolgate": "9.9.9", "key": key}).to_string())
    }

    /// A listener on an ephemeral port that answers one request with `status` and `body`.
    fn stub(status: &'static str, body: String) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{BufRead as _, BufReader, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.into_inner().write_all(response.as_bytes()).unwrap();
            first
        });
        (origin, handle)
    }

    #[test]
    fn answering_no_keeps_the_delivered_key_in_the_client_file_only() {
        let folder = crate::test_dir::TestDir::new("setup-decline");
        let root = folder.path();
        for d in ["claude", "codex"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let ctx = Ctx {
            client_dir: Some(root.join("client")),
            claude_dir: Some(root.join("claude")),
            codex_dir: Some(root.join("codex")),
            interactive: true,
            ..Ctx::default()
        };
        let (origin, stub) = hello_stub("laptop-7");
        let args = SetupArgs { server: Some(origin.clone()), ..SetupArgs::default() };
        let mut script = Script::approving(KEY, "laptop-7");
        let mut out = Vec::new();
        // Enter takes the default answer to what happens when no server answers.
        let code = apply(&ctx, &args, &mut "\nn\n".as_bytes(), &mut out, &mut script).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(stub.join().unwrap().starts_with(&format!("GET /d/{KEY}/api/hello ")));
        let file = record::load(&root.join("client")).unwrap().expect("the client file is kept");
        assert_eq!(file.device_url, Some(format!("{origin}/d/{KEY}")));
        assert!(file.changes.is_empty());
        assert_eq!(file.created_dirs, [root.join("client")]);
        for d in ["claude", "codex"] {
            assert_eq!(std::fs::read_dir(root.join(d)).unwrap().count(), 0, "{d}");
        }

        // --undo removes the client file and the directory setup created for it.
        assert_eq!(undo(&ctx, &SetupArgs { undo: true, yes: true, ..SetupArgs::default() }), Ok(ExitCode::SUCCESS));
        assert!(!root.join("client").exists());
    }

    #[test]
    fn the_answer_about_plain_http_is_the_login_rule() {
        assert_eq!(PLAIN_HTTP_ANSWER, plain_http::refusal("it", DEVICE_KEY));
        let mut input = format!("http://203.0.113.5:8080/d/{KEY}\nhttp://100.64.0.5:8080/d/{KEY}\n").into_bytes();
        let mut reader = input.as_slice();
        let mut out = Vec::new();
        let result = ask_device_url(&mut reader, &mut out, false, false);
        let printed = String::from_utf8(out).unwrap();
        assert!(matches!(result, Ok(Source::Given(d)) if d.origin() == "http://100.64.0.5:8080"), "{printed}");
        assert!(printed.contains(&format!("This answer cannot be used: {PLAIN_HTTP_ANSWER}.")), "{printed}");
        assert!(!printed.contains("203.0.113.5"), "{printed}");
        input.clear();
        let mut reader = "http://203.0.113.5:8080\n\n".as_bytes();
        let result = ask_device_url(&mut reader, &mut Vec::new(), false, true);
        assert!(matches!(result, Ok(Source::Request(s)) if s == "http://203.0.113.5:8080"));
    }

    #[test]
    fn options_that_bring_a_new_http_address_of_a_public_host_are_refused() {
        let file = ClientFile {
            device_url: Some(format!("http://192.168.1.10:8080/d/{KEY}")),
            addresses: vec!["http://203.0.113.9:8080".into()],
            ..ClientFile::default()
        };
        for (args, what) in [
            (SetupArgs { url: Some(format!("http://203.0.113.5:8080/d/{KEY}")), ..SetupArgs::default() }, "--url"),
            (SetupArgs { server: Some("203.0.113.5:8080".into()), ..SetupArgs::default() }, "--server"),
            (SetupArgs { address: Some("http://gateway.example.org".into()), ..SetupArgs::default() }, "--address"),
        ] {
            let (result, printed, _) = from_sources(&Ctx::default(), &args, Some(&file), "");
            let e = result.unwrap_err();
            assert_eq!(e, format!("{}. Nothing was written.", plain_http::refusal(what, DEVICE_KEY)), "{what}");
            assert!(!e.contains("203.0.113.5") && !e.contains("gateway.example.org") && printed.is_empty(), "{e}");
            let insecure = SetupArgs { insecure_http: true, ..args };
            assert!(from_sources(&Ctx::default(), &insecure, Some(&file), "").0.is_ok(), "{what}");
        }
        // An address the client file holds is not checked again; mesh VPN addresses are private.
        for (args, expected) in [
            (
                SetupArgs { address: Some("http://203.0.113.9:8080".into()), ..SetupArgs::default() },
                "switch http://203.0.113.9:8080",
            ),
            (
                SetupArgs { address: Some("100.64.0.5:8080".into()), ..SetupArgs::default() },
                "switch http://100.64.0.5:8080",
            ),
        ] {
            assert_eq!(from_sources(&Ctx::default(), &args, Some(&file), "").0.as_deref(), Ok(expected));
        }
        let none = SetupArgs { address: Some("homeserver:8080".into()), ..SetupArgs::default() };
        let e = from_sources(&Ctx::default(), &none, None, "").0.unwrap_err();
        assert!(e.starts_with("--address keeps the key already set up on this computer, and none is"), "{e}");

        let add =
            SetupArgs { add_addresses: vec!["http://100.128.0.1:8080".into()], offline: true, ..SetupArgs::default() };
        let device = DeviceUrl::parse(file.device_url.as_deref().unwrap()).unwrap();
        let e = other_addresses(&add, Some(&file), Some(&device), &device, None, false).unwrap_err();
        assert_eq!(e, format!("{}. Nothing was written.", plain_http::refusal("--add-address", DEVICE_KEY)));
        let add = SetupArgs { add_addresses: vec!["http://100.127.0.1:8080".into()], ..add };
        let others = other_addresses(&add, Some(&file), Some(&device), &device, None, false).unwrap();
        assert_eq!(others, ["http://203.0.113.9:8080", "http://100.127.0.1:8080"]);
    }

    #[test]
    fn a_setup_run_again_on_a_terminal_shows_the_server_and_enter_keeps_it() {
        let current = format!("http://192.168.1.10:8080/d/{KEY}");
        let file = ClientFile {
            device_url: Some(current.clone()),
            addresses: vec!["https://gateway.example.org".into()],
            ..ClientFile::default()
        };
        let terminal = Ctx { interactive: true, ..Ctx::default() };
        let none = SetupArgs::default();
        let (result, printed, unread) = from_sources(&terminal, &none, Some(&file), "\n");
        assert_eq!(result.as_deref(), Ok(current.as_str()));
        assert_eq!(unread, 0);
        assert_eq!(
            printed,
            "This computer is set up for poolgate.\n  Server: http://192.168.1.10:8080\n  Other addresses: \
             https://gateway.example.org\nPress Enter to keep this server, or enter another server address (the key \
             stays the same) or a whole device URL.\nServer address [http://192.168.1.10:8080]: "
        );
        assert!(!printed.contains(KEY_ID), "{printed}");
        for (answer, expected) in [
            ("http://192.168.1.10:8080/\n".to_owned(), current.clone()),
            ("homeserver.lan:9000\n".to_owned(), "switch http://homeserver.lan:9000".to_owned()),
            ("https://gateway.example.org\n".to_owned(), "switch https://gateway.example.org".to_owned()),
            (format!("http://homeserver:8080/d/{KEY}\n"), format!("http://homeserver:8080/d/{KEY}")),
            ("http://203.0.113.5:8080\nhomeserver:8080\n".to_owned(), "switch http://homeserver:8080".to_owned()),
        ] {
            let (result, printed, _) = from_sources(&terminal, &none, Some(&file), &answer);
            assert_eq!(result.as_deref(), Ok(expected.as_str()), "{answer}: {printed}");
            assert!(!printed.contains(KEY_ID) && !printed.contains(SECRET), "{printed}");
        }
        let (_, printed, _) = from_sources(&terminal, &none, Some(&file), "http://203.0.113.5:8080\nhomeserver:8080\n");
        assert!(printed.contains(&format!("This answer cannot be used: {PLAIN_HTTP_ANSWER}.")), "{printed}");
        // Options that say what to do with the addresses, or --yes, ask nothing.
        for args in [
            SetupArgs { yes: true, ..SetupArgs::default() },
            SetupArgs { if_down: Some(IfDown::Direct), ..SetupArgs::default() },
            SetupArgs { add_addresses: vec!["homeserver:8080".into()], ..SetupArgs::default() },
        ] {
            let (result, printed, unread) = from_sources(&terminal, &args, Some(&file), "\n");
            assert_eq!(result.as_deref(), Ok(current.as_str()));
            assert!(printed.is_empty() && unread == 1, "{printed}");
        }
    }

    #[test]
    fn removing_the_first_address_makes_the_next_one_first() {
        let file = ClientFile {
            device_url: Some(format!("http://192.168.1.10:8080/d/{KEY}")),
            addresses: vec!["https://gateway.example.org".into(), "http://100.64.0.5:8080".into()],
            ..ClientFile::default()
        };
        let remove = |list: &[&str]| SetupArgs {
            remove_addresses: list.iter().map(|a| (*a).to_owned()).collect(),
            ..SetupArgs::default()
        };
        let (result, _, _) = from_sources(&Ctx::default(), &remove(&["192.168.1.10:8080"]), Some(&file), "");
        assert_eq!(result.as_deref(), Ok("switch https://gateway.example.org"));
        let both = remove(&["http://192.168.1.10:8080", "https://gateway.example.org"]);
        assert_eq!(
            from_sources(&Ctx::default(), &both, Some(&file), "").0.as_deref(),
            Ok("switch http://100.64.0.5:8080")
        );
        let alone = ClientFile { addresses: Vec::new(), ..file.clone() };
        let e = from_sources(&Ctx::default(), &remove(&["192.168.1.10:8080"]), Some(&alone), "").0.unwrap_err();
        assert!(e.contains("the only address left") && e.contains("--undo"), "{e}");

        // The other list once the first one moved, and what an unknown address says.
        let previous = DeviceUrl::parse(file.device_url.as_deref().unwrap()).unwrap();
        let moved = previous.at("https://gateway.example.org").unwrap();
        let args = SetupArgs { offline: true, ..remove(&["192.168.1.10:8080"]) };
        assert_eq!(
            other_addresses(&args, Some(&file), Some(&previous), &moved, None, false).unwrap(),
            ["http://100.64.0.5:8080"]
        );
        let args = SetupArgs { offline: true, ..remove(&["http://100.64.0.5:8080"]) };
        assert_eq!(
            other_addresses(&args, Some(&file), Some(&previous), &previous, None, false).unwrap(),
            ["https://gateway.example.org"]
        );
        let args = SetupArgs { offline: true, ..remove(&["http://10.9.9.9"]) };
        let e = other_addresses(&args, Some(&file), Some(&previous), &previous, None, false).unwrap_err();
        assert!(e.starts_with("http://10.9.9.9 is not one of this computer's addresses"), "{e}");
        let args = SetupArgs {
            offline: true,
            add_addresses: vec!["https://gateway.example.org/".into()],
            ..SetupArgs::default()
        };
        assert_eq!(
            other_addresses(&args, Some(&file), Some(&previous), &previous, None, false).unwrap(),
            file.addresses
        );
    }

    #[test]
    fn the_if_down_question_takes_stop_by_default() {
        let ask = |answers: &str| {
            let mut out = Vec::new();
            let choice = ask_if_down(&mut answers.as_bytes(), &mut out).unwrap();
            (choice, String::from_utf8(out).unwrap())
        };
        let (choice, printed) = ask("\n");
        assert_eq!(choice, IfDown::Stop);
        assert!(printed.contains(IF_DOWN_INTRO) && printed.ends_with(IF_DOWN_QUESTION), "{printed}");
        assert_eq!(ask("Direct\n").0, IfDown::Direct);
        let (choice, printed) = ask("typed\ndirect\n");
        assert_eq!(choice, IfDown::Direct);
        assert!(printed.contains("This answer cannot be used: answer stop or direct.") && !printed.contains("typed"));
        let (choice, printed) = ask("");
        assert_eq!(choice, IfDown::Stop);
        assert!(printed.ends_with("Kept the default: stop.\n"), "{printed}");
    }

    /// A port on this computer where nothing listens.
    fn closed_origin() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    }

    /// A context with the client directory in `root` and no client program on PATH.
    fn sandbox(root: &Path, interactive: bool) -> Ctx {
        Ctx {
            client_dir: Some(root.join("client")),
            claude_dir: Some(root.join("claude")),
            codex_dir: Some(root.join("codex")),
            interactive,
            ..Ctx::default()
        }
    }

    #[test]
    fn a_first_address_that_does_not_answer_does_not_keep_the_others_from_changing() {
        let folder = crate::test_dir::TestDir::new("setup-first-down");
        let root = folder.path();
        let ctx = sandbox(root, false);
        let first = format!("{}/d/{KEY}", closed_origin());
        std::fs::create_dir_all(root.join("client")).unwrap();
        record::save(&root.join("client"), &ClientFile { device_url: Some(first.clone()), ..ClientFile::default() })
            .unwrap();
        let (origin, stub) = hello_stub("laptop");
        let args = SetupArgs {
            add_addresses: vec![origin.clone()],
            if_down: Some(IfDown::Direct),
            yes: true,
            ..SetupArgs::default()
        };
        let code = apply(&ctx, &args, &mut "".as_bytes(), &mut Vec::new(), &mut Script::default()).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        stub.join().unwrap();
        let file = record::load(&root.join("client")).unwrap().unwrap();
        assert_eq!((file.device_url.as_deref(), file.addresses.as_slice()), (Some(first.as_str()), &[origin][..]));
        assert_eq!(file.if_down, Some(IfDown::Direct));
    }

    #[test]
    fn enter_on_a_file_of_the_previous_version_changes_nothing_and_asks_nothing_more() {
        let folder = crate::test_dir::TestDir::new("setup-rerun");
        let root = folder.path();
        let ctx = sandbox(root, true);
        let (origin, stub) = hello_stub("laptop");
        let first = format!("{origin}/d/{KEY}");
        std::fs::create_dir_all(root.join("client")).unwrap();
        std::fs::write(root.join("client").join(record::FILE_NAME), format!("{{\"device_url\":\"{first}\"}}")).unwrap();
        // Enter keeps the server, Enter takes the default when no server answers; a third
        // line would be the answer to "Apply these changes?".
        let mut input = "\n\ny\n".as_bytes();
        let mut out = Vec::new();
        let code = apply(&ctx, &SetupArgs::default(), &mut input, &mut out, &mut Script::default()).unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        stub.join().unwrap();
        assert_eq!(input, b"y\n", "a confirmation was asked:\n{}", String::from_utf8_lossy(&out));
        let file = record::load(&root.join("client")).unwrap().unwrap();
        assert_eq!((file.device_url, file.if_down), (Some(first), Some(IfDown::Stop)));
    }

    #[test]
    fn a_new_key_is_never_sent_to_the_previous_keys_addresses() {
        let previous = DeviceUrl::parse(&format!("http://192.168.1.10:8080/d/{KEY}")).unwrap();
        let other_key = DeviceUrl::parse("https://gateway.example.org/d/f0e1d2c3b4.0therS3cret0therS3cret").unwrap();
        let file = ClientFile {
            device_url: Some(previous.full()),
            addresses: vec![closed_origin(), "http://100.64.0.5:8080".into()],
            ..ClientFile::default()
        };
        // Another key: every address of the previous one goes, without a check.
        let started = std::time::Instant::now();
        let others =
            other_addresses(&SetupArgs::default(), Some(&file), Some(&previous), &other_key, None, false).unwrap();
        assert!(others.is_empty(), "{others:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "an address was asked");
        // A renewed secret of the same key: kept only where the server knows it.
        let renewed = DeviceUrl::parse(&format!("http://192.168.1.10:8080/d/{KEY_ID}.R3newedR3newedR3newed")).unwrap();
        let (known, stub) = hello_stub("laptop");
        let file = ClientFile { addresses: vec![known.clone(), closed_origin()], ..file };
        let others =
            other_addresses(&SetupArgs::default(), Some(&file), Some(&previous), &renewed, None, false).unwrap();
        stub.join().unwrap();
        assert_eq!(others, [known]);
        let offline = SetupArgs { offline: true, ..SetupArgs::default() };
        assert!(other_addresses(&offline, Some(&file), Some(&previous), &renewed, None, false).unwrap().is_empty());
    }

    #[test]
    fn keys_set_after_a_setup_that_looked_are_left_alone() {
        let folder = crate::test_dir::TestDir::new("setup-leftovers");
        let root = folder.path();
        std::fs::create_dir_all(root.join("codex")).unwrap();
        let ctx = sandbox(root, false);
        let device = DeviceUrl::parse(&format!("http://192.168.1.10:8080/d/{KEY}")).unwrap();
        let routed = "model = \"other-model-1\"\nmodel_provider = \"router\"\n";
        let first = tomledit::apply(Some(routed.as_bytes()), &device.codex_base(), None).unwrap();
        let path = root.join("codex").join("config.toml");
        let mut now = first.bytes.clone();
        now.splice(0..0, b"model = \"gpt-5-codex\"\n".iter().copied());
        std::fs::write(&path, &now).unwrap();
        let change = FileChange {
            client: ClientKind::Codex,
            path: path.clone(),
            backup: None,
            created_dirs: Vec::new(),
            written_len: first.bytes.len() as u64,
            written_hash: record::fingerprint(&first.bytes),
            edited_between: false,
            edit: Edit::Toml(first.undo.clone()),
        };
        let file = ClientFile { device_url: Some(device.full()), changes: vec![change], ..ClientFile::default() };
        assert!(plan_client(&ctx, ClientKind::Codex, &device, Some(&file)).unwrap().is_none());
    }

    #[test]
    fn a_new_address_that_does_not_know_the_key_offers_a_key_request() {
        let current = DeviceUrl::parse(&format!("http://192.168.1.10:8080/d/{KEY}")).unwrap();
        let file = ClientFile { device_url: Some(current.full()), ..ClientFile::default() };
        let unknown = || {
            stub(
                "400 Bad Request",
                r#"{"type":"error","error":{"type":"authentication_error","message":"poolgate: unknown key"}}"#
                    .to_owned(),
            )
        };

        // Without a terminal: the message names the key request to make.
        let (origin, server) = unknown();
        let args = SetupArgs { address: Some(origin.clone()), ..SetupArgs::default() };
        let mut silent = Script::default();
        let var = Ctx { url_var: Some(current.full()), ..Ctx::default() };
        let (result, _) = obtained(&var, &args, Some(&file), "", &mut silent);
        assert_eq!(
            result.unwrap_err(),
            format!(
                "the server at {origin} does not know this computer's key, or it is disabled there: ask it for a key \
                 with `poolgate setup --server {origin}`. Nothing was written."
            )
        );
        assert!(server.join().unwrap().starts_with(&format!("GET /d/{KEY}/api/hello ")));
        assert!(silent.servers.is_empty());

        // On a terminal: one question, then the key request there.
        let (origin, server) = unknown();
        let terminal = Ctx { interactive: true, url_var: Some(current.full()), ..Ctx::default() };
        let args = SetupArgs { address: Some(origin.clone()), ..SetupArgs::default() };
        let mut script = Script::approving(KEY, "laptop");
        let (result, printed) = obtained(&terminal, &args, Some(&file), "y\n", &mut script);
        server.join().unwrap();
        assert_eq!(delivered(result, &printed).device.origin(), origin);
        assert!(printed.starts_with(&format!("The server at {origin} does not know this computer's key")), "{printed}");
        assert!(!printed.contains("already holds a device URL"), "{printed}");
        assert_eq!(script.servers[0], origin);

        // The server there knows the key: the key stays, nothing is requested.
        let (origin, server) = hello_stub("laptop");
        let args = SetupArgs { address: Some(origin.clone()), ..SetupArgs::default() };
        let (result, _) = obtained(&var, &args, Some(&file), "", &mut silent);
        server.join().unwrap();
        match result {
            Ok(Obtained::Given(device, Some(Hello::Known { key, .. }))) => {
                assert_eq!((device.origin(), key.as_str()), (origin.as_str(), "laptop"));
                assert_eq!(device.full(), current.at(&origin).unwrap().full());
            }
            other => panic!("{other:?}"),
        }
        assert!(silent.servers.is_empty());
    }
}
