//! `quaxar public-url status|start|stop|release|login|logout` and the
//! `quaxar login` alias: the admin-only `public_url` RPC on the local node.
//!
//! Random names need no account. Custom names need the node's public URL
//! key linked to a quaxar account: `login` prints a dashboard URL and a
//! code, the user signs in with Google there and approves, and the node
//! polls the relay until the link is done.

use std::io::{self, BufRead, IsTerminal, Write};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::ui::{self, Tone};
use crate::{CliError, EXIT_FAILURE, EXIT_OK, EXIT_USAGE, Rpc, call, report, show};

const METHOD: &str = "public_url";
/// `start` waits this long for the node to come online.
const START_WAIT: Duration = Duration::from_secs(20);
const START_POLL: Duration = Duration::from_millis(500);
/// `login` polls `login_status` this often.
const LOGIN_POLL: Duration = Duration::from_secs(2);
/// The dashboard of the default relay.
pub const DEFAULT_DASHBOARD: &str = "https://dashboard.quaxar.xyz/";

fn action(rpc: &Rpc, action: &str, waiting: &str) -> Result<Value, CliError> {
    call(rpc, METHOD, json!({ "action": action }), waiting)
}

/// First 8 characters of the public key (what the dashboard shows when
/// approving a link).
pub fn fingerprint(public_key: &str) -> String {
    public_key.chars().take(8).collect()
}

pub fn state_tone(state: &str) -> Tone {
    match state {
        "online" | "linked" => Tone::Success,
        "connecting" | "pending" => Tone::Warning,
        "error" | "denied" | "expired" => Tone::Danger,
        _ => Tone::Muted,
    }
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

/// Labelled rows of `public-url status` (after the state line).
pub fn status_rows(status: &Value) -> Vec<(&'static str, String)> {
    let mut rows = vec![
        ("Name", ui::field(status, "name")),
        (
            "Key",
            text(status, "public_key").map_or_else(|| "—".to_owned(), |key| fingerprint(&key)),
        ),
        ("Login", ui::field(status, "login")),
        (
            "Streams",
            format!(
                "{} active",
                ui::format_number(status["streams_active"].as_u64().unwrap_or(0))
            ),
        ),
        (
            "Requests",
            format!(
                "{} served",
                ui::format_number(status["requests_served"].as_u64().unwrap_or(0))
            ),
        ),
    ];
    if let Some(since) = status["connected_since"].as_u64() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(since, |elapsed| elapsed.as_secs());
        rows.push(("Online for", ui::format_duration(now.saturating_sub(since))));
    }
    if let Some(error) = text(status, "last_error") {
        rows.push(("Last error", error));
    }
    rows
}

fn render_status(status: &Value) {
    let state = text(status, "state").unwrap_or_else(|| "off".to_owned());
    ui::header("Public URL");
    let detail = text(status, "url").unwrap_or_default();
    ui::status_line(state_tone(&state), &capitalize(&state), &detail);
    ui::gap();
    for (label, value) in status_rows(status) {
        if label == "Last error" {
            ui::kv_tone(label, &value, Tone::Danger);
        } else {
            ui::kv(label, &value);
        }
    }
    if let Some(hint) = error_hint(status) {
        ui::gap();
        ui::note(&hint);
    }
}

/// A hint for a relay error in `last_error`.
pub fn error_hint(status: &Value) -> Option<String> {
    let error = text(status, "last_error")?;
    if error.contains("login_required") {
        Some(
            "custom names need a quaxar account: run `quaxar public-url login`, then start again"
                .to_owned(),
        )
    } else if error.contains("name_limit") {
        Some(
            "this account holds its maximum of custom names: release one. Custom names are free; 3 per account, write to team@quaxar.xyz for more"
                .to_owned(),
        )
    } else if error.contains("name_taken") {
        Some("that name belongs to another node: choose another with --name".to_owned())
    } else {
        None
    }
}

pub fn status(rpc: &Rpc) -> u8 {
    show(action(rpc, "status", "Fetching..."), render_status)
}

/// What `start` should do with the latest status.
#[derive(Debug, PartialEq, Eq)]
pub enum StartProgress {
    Online(String),
    Failed(String),
    Waiting,
}

pub fn start_progress(status: &Value) -> StartProgress {
    match status["state"].as_str() {
        Some("online") => StartProgress::Online(text(status, "url").unwrap_or_default()),
        Some("error") => StartProgress::Failed(
            text(status, "last_error").unwrap_or_else(|| "the relay refused".to_owned()),
        ),
        Some("off") => StartProgress::Failed("the public URL stopped".to_owned()),
        _ => StartProgress::Waiting,
    }
}

/// Printed before waiting when a custom name is asked for and the node
/// has no linked account in this run.
pub fn custom_name_hint(name: Option<&str>, login: &str) -> Option<String> {
    name.filter(|_| login != "linked").map(|name| {
        format!(
            "custom names like `{name}` need a quaxar account: if this node is not linked yet, run `quaxar public-url login` (random names need no account)"
        )
    })
}

pub fn start(rpc: &Rpc, name: Option<&str>) -> u8 {
    let mut params = json!({ "action": "start" });
    if let Some(name) = name {
        params["name"] = json!(name);
    }
    let started = match call(rpc, METHOD, params, "Starting...") {
        Ok(started) => started,
        Err(error) => return report(&error),
    };
    if !ui::json_mode()
        && let Some(hint) = custom_name_hint(name, started["login"].as_str().unwrap_or("none"))
    {
        ui::note(&hint);
    }
    let deadline = Instant::now() + START_WAIT;
    let spinner = ui::Spinner::new("Connecting to the relay...");
    let mut latest = started;
    let outcome = loop {
        match start_progress(&latest) {
            StartProgress::Waiting if Instant::now() < deadline => {}
            other => break other,
        }
        std::thread::sleep(START_POLL);
        latest = match rpc.call(METHOD, json!({ "action": "status" })) {
            Ok(status) => status,
            Err(error) => {
                drop(spinner);
                return report(&error);
            }
        };
    };
    drop(spinner);
    if ui::json_mode() {
        ui::print_json(&latest);
        return if matches!(outcome, StartProgress::Online(_)) {
            EXIT_OK
        } else {
            EXIT_FAILURE
        };
    }
    match outcome {
        StartProgress::Online(url) => {
            ui::success(&format!("online at {}", ui::bold(&url)));
            EXIT_OK
        }
        StartProgress::Failed(error) => {
            ui::error(&error, error_hint(&latest).as_deref());
            EXIT_FAILURE
        }
        StartProgress::Waiting => {
            ui::error(
                "not online after 20 s; the node keeps trying",
                Some("check `quaxar public-url status`"),
            );
            EXIT_FAILURE
        }
    }
}

pub fn stop(rpc: &Rpc) -> u8 {
    show(action(rpc, "stop", "Stopping..."), |_| {
        ui::success("public URL stopped; the name stays reserved for this node");
    })
}

fn ask(question: &str) -> bool {
    print!("{}{} {} ", ui::INDENT, question, ui::muted("[y/N]"));
    let _ = io::stdout().flush();
    let mut answer = String::new();
    if io::stdin().lock().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

pub fn release(rpc: &Rpc, yes: bool) -> u8 {
    if !yes {
        if ui::json_mode() || !io::stdin().is_terminal() {
            report(&CliError::usage(
                "release frees the name for anyone to claim: pass --yes to confirm",
            ));
            return EXIT_USAGE;
        }
        let current = match action(rpc, "status", "Fetching...") {
            Ok(status) => status,
            Err(error) => return report(&error),
        };
        let name = text(&current, "name").unwrap_or_else(|| "this node's name".to_owned());
        if !ask(&format!("Release {name}? Anyone can claim it afterwards.")) {
            ui::note("cancelled");
            return EXIT_OK;
        }
    }
    let result = match action(rpc, "release", "Releasing...") {
        Ok(result) => result,
        Err(error) => return report(&error),
    };
    let released = result["released"].as_bool() == Some(true);
    if ui::json_mode() {
        ui::print_json(&result);
    } else if released {
        ui::success("name released");
    } else {
        ui::error(
            &text(&result, "last_error")
                .unwrap_or_else(|| "the relay did not confirm the release".to_owned()),
            None,
        );
    }
    if released { EXIT_OK } else { EXIT_FAILURE }
}

/// The dashboard URL prefix of a relay: `wss://tunnel.<domain>/…` →
/// `https://dashboard.<domain>/`.
pub fn dashboard_prefix(relay: &str) -> Option<String> {
    let rest = relay.strip_prefix("wss://")?;
    let host = rest.split(['/', '?', ':']).next()?;
    let (_, parent) = host.split_once('.')?;
    parent
        .contains('.')
        .then(|| format!("https://dashboard.{parent}/"))
}

fn url_chars_ok(url: &str) -> bool {
    url.len() <= 512
        && url
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&()*+,;=%".contains(&byte))
}

/// Whether `login` may open `url` in a browser: an https URL on the
/// quaxar dashboard or the configured relay's dashboard host, with plain
/// URL characters only.
pub fn browser_allowed(url: &str, relay: Option<&str>) -> bool {
    if !url_chars_ok(url) {
        return false;
    }
    url.starts_with(DEFAULT_DASHBOARD)
        || relay
            .and_then(dashboard_prefix)
            .is_some_and(|prefix| url.starts_with(&prefix))
}

/// The command that opens `url` in the default browser. The URL is one
/// argument; no shell is involved.
pub fn browser_command(url: &str) -> std::process::Command {
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        // `start` is a cmd.exe builtin; this opens the URL without a shell.
        let mut command = std::process::Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        std::process::Command::new("xdg-open")
    };
    command.arg(url);
    command
}

fn open_browser(url: &str) -> bool {
    let child = browser_command(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match child {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

/// The lines `login` prints before waiting.
pub fn login_lines(login: &Value) -> Vec<String> {
    vec![
        format!(
            "Open this URL to sign in with Google: {}",
            ui::field(login, "url")
        ),
        format!("Code: {}", ui::field(login, "user_code")),
    ]
}

/// The end of a login wait, from a `login_status` result.
#[derive(Debug, PartialEq, Eq)]
pub enum LoginOutcome {
    Linked(Option<String>),
    Expired,
    Denied,
    Failed(String),
    Waiting,
}

pub fn login_outcome(status: &Value) -> LoginOutcome {
    match status["login"].as_str() {
        Some("linked") => LoginOutcome::Linked(text(status, "email")),
        Some("expired") => LoginOutcome::Expired,
        Some("denied") => LoginOutcome::Denied,
        Some("error") => LoginOutcome::Failed(
            text(status, "last_error").unwrap_or_else(|| "login failed".to_owned()),
        ),
        Some("none") => LoginOutcome::Failed("the login was cancelled on the node".to_owned()),
        _ => LoginOutcome::Waiting,
    }
}

pub fn login(rpc: &Rpc, no_browser: bool) -> u8 {
    let started = match action(rpc, "login", "Contacting the relay...") {
        Ok(started) => started,
        Err(error) => return report(&error),
    };
    if ui::json_mode() {
        // One document: the URL and code. Poll `public-url status --json`
        // (field `login`) for the result.
        ui::print_json(&started);
        return EXIT_OK;
    }
    ui::header("Sign in to quaxar");
    for line in login_lines(&started) {
        println!("{}{line}", ui::INDENT);
    }
    ui::gap();
    let url = text(&started, "url").unwrap_or_default();
    if !no_browser && io::stdout().is_terminal() {
        let relay = rpc
            .call(METHOD, json!({ "action": "status" }))
            .ok()
            .and_then(|status| text(&status, "relay"));
        if browser_allowed(&url, relay.as_deref()) && open_browser(&url) {
            ui::note("opened your browser");
        }
    }
    ui::note(
        "approve the code on the dashboard; Ctrl+C stops waiting (the code stays valid until it expires)",
    );
    let spinner = ui::Spinner::new("Waiting for sign-in...");
    let outcome = loop {
        std::thread::sleep(LOGIN_POLL);
        let status = match rpc.call(METHOD, json!({ "action": "login_status" })) {
            Ok(status) => status,
            Err(error) => {
                drop(spinner);
                return report(&error);
            }
        };
        match login_outcome(&status) {
            LoginOutcome::Waiting => continue,
            other => break other,
        }
    };
    drop(spinner);
    match outcome {
        LoginOutcome::Linked(email) => {
            ui::success(&match email {
                Some(email) => format!("linked to {email}"),
                None => "linked to your quaxar account".to_owned(),
            });
            ui::note("claim a custom name with `quaxar public-url start --name <name>`");
            EXIT_OK
        }
        LoginOutcome::Expired => {
            ui::error(
                "the code expired",
                Some("run `quaxar public-url login` again"),
            );
            EXIT_FAILURE
        }
        LoginOutcome::Denied => {
            ui::error("the link was denied on the dashboard", None);
            EXIT_FAILURE
        }
        LoginOutcome::Failed(error) => {
            ui::error(&error, None);
            EXIT_FAILURE
        }
        LoginOutcome::Waiting => EXIT_FAILURE,
    }
}

pub fn logout(rpc: &Rpc) -> u8 {
    show(action(rpc, "logout", "Unlinking..."), |_| {
        ui::success("this node's key is no longer linked to a quaxar account");
        ui::note("random names keep working; custom names need `quaxar public-url login` again");
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn online() -> Value {
        json!({
            "enabled": true,
            "state": "online",
            "name": "brave-otter-42",
            "url": "https://brave-otter-42.quaxar.xyz",
            "public_key": "q3Zx8mT0aBcDeFgHiJkLmNoPqRsTuVwXyZ012345678",
            "last_error": null,
            "connected_since": null,
            "streams_active": 3,
            "requests_served": 1204,
            "login": "linked",
            "relay": "wss://tunnel.quaxar.xyz/v1/connect",
        })
    }

    #[test]
    fn status_rows_show_name_fingerprint_login_and_traffic() {
        let rows = status_rows(&online());
        assert_eq!(
            rows,
            vec![
                ("Name", "brave-otter-42".to_owned()),
                ("Key", "q3Zx8mT0".to_owned()),
                ("Login", "linked".to_owned()),
                ("Streams", "3 active".to_owned()),
                ("Requests", "1,204 served".to_owned()),
            ]
        );
        let mut failed = online();
        failed["state"] = json!("error");
        failed["last_error"] =
            json!("relay error login_required: custom names need a quaxar account");
        let rows = status_rows(&failed);
        assert_eq!(rows.last().map(|row| row.0), Some("Last error"));
        assert!(
            error_hint(&failed)
                .unwrap_or_default()
                .contains("quaxar public-url login")
        );
        failed["last_error"] =
            json!("relay error name_limit: custom names are free; an account can hold 3");
        let hint = error_hint(&failed).unwrap_or_default();
        assert!(hint.contains("Custom names are free; 3 per account"));
        assert!(hint.contains("team@quaxar.xyz"));
        assert!(!hint.contains("upgrade"));
        assert!(
            status_rows(&json!({}))
                .iter()
                .any(|row| row == &("Key", "—".to_owned()))
        );
    }

    #[test]
    fn start_progress_and_hints() {
        assert_eq!(
            start_progress(&online()),
            StartProgress::Online("https://brave-otter-42.quaxar.xyz".to_owned())
        );
        assert_eq!(
            start_progress(&json!({"state": "connecting"})),
            StartProgress::Waiting
        );
        assert!(matches!(
            start_progress(&json!({"state": "error", "last_error": "relay error name_limit: x"})),
            StartProgress::Failed(error) if error.contains("name_limit")
        ));
        assert!(
            custom_name_hint(Some("my-node"), "none")
                .unwrap_or_default()
                .contains("quaxar public-url login")
        );
        assert!(custom_name_hint(Some("my-node"), "linked").is_none());
        assert!(custom_name_hint(None, "none").is_none());
    }

    #[test]
    fn login_lines_and_outcomes() {
        let login = json!({"user_code": "BCDF-GHJK", "url": "https://dashboard.quaxar.xyz/link?code=BCDF-GHJK", "expires_in": 600});
        assert_eq!(
            login_lines(&login),
            vec![
                "Open this URL to sign in with Google: https://dashboard.quaxar.xyz/link?code=BCDF-GHJK".to_owned(),
                "Code: BCDF-GHJK".to_owned(),
            ]
        );
        assert_eq!(
            login_outcome(&json!({"login": "linked", "email": "a***@gmail.com"})),
            LoginOutcome::Linked(Some("a***@gmail.com".to_owned()))
        );
        assert_eq!(
            login_outcome(&json!({"login": "pending"})),
            LoginOutcome::Waiting
        );
        assert_eq!(
            login_outcome(&json!({"login": "expired"})),
            LoginOutcome::Expired
        );
        assert_eq!(
            login_outcome(&json!({"login": "denied"})),
            LoginOutcome::Denied
        );
        assert!(matches!(
            login_outcome(&json!({"login": "error", "last_error": "boom"})),
            LoginOutcome::Failed(error) if error == "boom"
        ));
    }

    #[test]
    fn browser_only_opens_dashboard_urls() {
        let relay = Some("wss://tunnel.quaxar.xyz/v1/connect");
        assert!(browser_allowed(
            "https://dashboard.quaxar.xyz/link?code=BCDF-GHJK",
            relay
        ));
        assert!(browser_allowed(
            "https://dashboard.example.org/link?code=BCDF-GHJK",
            Some("wss://tunnel.example.org:8443/v1/connect")
        ));
        for bad in [
            "http://dashboard.quaxar.xyz/link",
            "https://dashboard.quaxar.xyz.evil.com/link",
            "https://evil.com/?https://dashboard.quaxar.xyz/",
            "https://dashboard.quaxar.xyz/link?code=a b",
            "https://dashboard.quaxar.xyz/link?x=\"$(rm)\"",
            "file:///etc/passwd",
            "https://dashboard.quaxar.xyz/link\n--arg",
        ] {
            assert!(!browser_allowed(bad, relay), "{bad}");
        }
        assert_eq!(
            dashboard_prefix("wss://tunnel.quaxar.xyz/v1/connect").as_deref(),
            Some("https://dashboard.quaxar.xyz/")
        );
        assert_eq!(dashboard_prefix("wss://localhost/v1/connect"), None);
        assert_eq!(dashboard_prefix("ws://tunnel.quaxar.xyz/"), None);
    }

    #[test]
    fn browser_command_passes_the_url_as_one_argument() {
        let url = "https://dashboard.quaxar.xyz/link?code=BCDF-GHJK";
        let command = browser_command(url);
        let program = command.get_program().to_string_lossy().into_owned();
        assert!(
            ["open", "xdg-open", "rundll32.exe"].contains(&program.as_str()),
            "{program}"
        );
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.last().map(String::as_str), Some(url));
        assert!(!["sh", "bash", "cmd", "cmd.exe"].contains(&program.as_str()));
    }

    #[test]
    fn fingerprint_is_the_first_eight_characters() {
        assert_eq!(fingerprint("abcdefghijk"), "abcdefgh");
        assert_eq!(fingerprint("abc"), "abc");
    }
}
