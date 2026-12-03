//! Command-line entry: decide between a `quaxar-cli` subcommand, a
//! rippled-style positional RPC call (`quaxar server_info`) and starting the
//! node.

use std::path::{Path, PathBuf};

use clap::error::ErrorKind;
use quaxar_cli::{Command, Context, EXIT_FAILURE, EXIT_OK, EXIT_USAGE, Rpc, ui};

use super::{
    STARTUP_VALUE_FLAGS, command_suggestions, first_command_like_arg, parse_rpc_url_from_config,
    run_export_snapshot, run_load_snapshot, snapshot_trust,
};

/// What `main` should do.
#[derive(Debug, PartialEq, Eq)]
pub enum Startup {
    /// Exit with this code.
    Exit(u8),
    /// Start the node with these arguments (program name first).
    Node(Vec<String>),
}

fn exit(code: u8) -> Startup {
    Startup::Exit(code)
}

/// True when `name` is an RPC method the positional client should send:
/// a rippled command-line method or a method this node registers.
pub fn is_rpc_method(name: &str) -> bool {
    rpc::is_rpc_cli_command(name) || rpc::handler_specs().iter().any(|spec| spec.name == name)
}

pub fn entry(args: Vec<String>) -> Startup {
    if args.len() < 2 {
        let _ = quaxar_cli::cli_command().print_help();
        println!();
        return exit(EXIT_OK);
    }

    match quaxar_cli::parse_from(&args) {
        Ok(parsed) => run_parsed(parsed, args),
        Err(error) => match error.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                let _ = error.print();
                exit(EXIT_OK)
            }
            ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand => {
                match first_command_like_arg(&args, STARTUP_VALUE_FLAGS) {
                    Some(command) if is_rpc_method(command) => exit(run_positional(&args)),
                    Some(command)
                        if quaxar_cli::cli_command().find_subcommand(command).is_some() =>
                    {
                        let _ = error.print();
                        exit(EXIT_USAGE)
                    }
                    Some(command) => {
                        print_unknown_command(command);
                        exit(EXIT_USAGE)
                    }
                    // Only startup flags (--start, --standalone, ...).
                    None => Startup::Node(args),
                }
            }
            _ => {
                let _ = error.print();
                exit(EXIT_USAGE)
            }
        },
    }
}

pub fn print_unknown_command(command: &str) {
    let names: Vec<String> = quaxar_cli::command_names()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    ui::init(false, false);
    ui::error(&format!("unknown command `{command}`"), None);
    let suggestions = command_suggestions(command, &names);
    if !suggestions.is_empty() {
        eprintln!(
            "{}",
            ui::paint_err(
                ui::Tone::Muted,
                &format!(
                    "hint: did you mean {}?",
                    suggestions
                        .iter()
                        .map(|s| format!("`{s}`"))
                        .collect::<Vec<_>>()
                        .join(" or ")
                )
            )
        );
    }
    eprintln!(
        "{}",
        ui::paint_err(ui::Tone::Muted, "run `quaxar --help` to see the commands")
    );
}

/// The config file: `--conf`, else ./quaxar.cfg, else /etc/quaxar/quaxar.cfg.
pub fn resolve_conf(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(PathBuf::from(path));
    }
    quaxar_cli::config_check::DEFAULT_CONFIG_PATHS
        .iter()
        .map(PathBuf::from)
        .find(|path| path.exists())
}

fn host_for_url(ip: &str) -> String {
    let ip = match ip {
        "" | "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        other => other,
    };
    if ip.contains(':') {
        format!("[{ip}]")
    } else {
        ip.to_owned()
    }
}

/// The RPC target for a config file: rippled's client port (the first
/// admin-capable http port) with its admin credentials.
pub fn rpc_from_config(conf: &Path) -> Option<Rpc> {
    let config = app::load_basic_config_file(conf).ok()?;
    match app::ServerPortsSetup::from_config(&config, false)
        .ok()
        .and_then(|setup| setup.client)
    {
        Some(client) => {
            let scheme = if client.secure { "https" } else { "http" };
            let non_empty = |value: &str| (!value.is_empty()).then(|| value.to_owned());
            Some(Rpc {
                url: format!("{scheme}://{}:{}/", host_for_url(&client.ip), client.port),
                admin_user: non_empty(&client.admin_user),
                admin_password: non_empty(&client.admin_password),
                basic_auth: (!client.user.is_empty())
                    .then(|| (client.user.clone(), client.password.clone())),
            })
        }
        None => {
            let content = std::fs::read_to_string(conf).ok()?;
            parse_rpc_url_from_config(&content).map(Rpc::new)
        }
    }
}

/// `--rpc-url` wins; then the config's client port; then the default.
pub fn build_rpc(rpc_url: Option<&str>, conf: Option<&Path>) -> Rpc {
    if let Some(url) = rpc_url {
        return Rpc::new(url);
    }
    conf.and_then(rpc_from_config)
        .unwrap_or_else(|| Rpc::new(quaxar_cli::DEFAULT_RPC_URL))
}

/// Arguments after the `run` token, with the program name first.
pub fn args_after_run(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut removed = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if index > 0 && !removed && arg == "run" {
            removed = true;
            index += 1;
            continue;
        }
        out.push(arg.clone());
        if !removed && index > 0 && STARTUP_VALUE_FLAGS.contains(&arg.as_str()) {
            if let Some(value) = args.get(index + 1) {
                out.push(value.clone());
            }
            index += 2;
            continue;
        }
        index += 1;
    }
    out
}

fn run_parsed(parsed: quaxar_cli::Cli, args: Vec<String>) -> Startup {
    ui::init(parsed.no_color, parsed.json);
    let Some(command) = parsed.command else {
        // Only --conf/-c given: start the node.
        return Startup::Node(args);
    };
    if let Command::Run { args: run_args } = &command {
        if run_args.iter().any(|arg| arg == "--help" || arg == "-h") {
            println!("{}", app::startup_usage());
            return exit(EXIT_OK);
        }
        return Startup::Node(args_after_run(&args));
    }
    let conf = resolve_conf(parsed.conf.as_deref());
    let rpc = build_rpc(parsed.rpc_url.as_deref(), conf.as_deref());
    exit(dispatch(command, &rpc, conf))
}

/// Run one parsed command (also used by the interactive shell).
pub fn dispatch(command: Command, rpc: &Rpc, conf: Option<PathBuf>) -> u8 {
    let conf_text = conf.as_ref().map(|path| path.display().to_string());
    match command {
        Command::ExportSnapshot { output } => bool_code(run_export_snapshot(&rpc.url, &output)),
        Command::LoadSnapshot {
            input,
            trusted_keys,
            require_signature,
            check_ledger,
        } => match snapshot_trust::verify_before_load(
            Path::new(&input),
            &trusted_keys,
            require_signature,
            check_ledger.as_deref(),
        ) {
            Ok(passed) => {
                for line in passed {
                    ui::success(&format!("verified: {line}"));
                }
                bool_code(run_load_snapshot(&input, conf_text.as_deref()))
            }
            Err(error) => {
                ui::error(&format!("snapshot not loaded: {error}"), None);
                EXIT_FAILURE
            }
        },
        Command::SignSnapshot { input, key_file } => {
            match snapshot_trust::read_key_file(Path::new(&key_file)).and_then(|key| {
                nodestore::snapshot::signature::sign_file(Path::new(&input), &key)
                    .map_err(|e| e.to_string())
            }) {
                Ok(path) => {
                    ui::success(&format!("wrote {}", path.display()));
                    EXIT_OK
                }
                Err(error) => {
                    ui::error(&error, None);
                    EXIT_FAILURE
                }
            }
        }
        Command::SnapshotKeygen { output } => match snapshot_trust::keygen(Path::new(&output)) {
            Ok(public) => {
                ui::success(&format!("wrote {output} (keep it private)"));
                ui::kv("Public key", &public);
                EXIT_OK
            }
            Err(error) => {
                ui::error(&error, None);
                EXIT_FAILURE
            }
        },
        Command::Run { .. } => {
            ui::error(
                "`run` starts the node; use it from the shell prompt, not inside `quaxar cli`",
                None,
            );
            EXIT_USAGE
        }
        command => {
            let shell_rpc = rpc.clone();
            let shell_conf = conf.clone();
            let run_line =
                move |line: &[String]| run_shell_line(line, &shell_rpc, shell_conf.clone());
            let ctx = Context {
                rpc: rpc.clone(),
                conf,
                run_line: Some(&run_line),
            };
            quaxar_cli::execute(command, &ctx)
        }
    }
}

fn bool_code(ok: bool) -> u8 {
    if ok { EXIT_OK } else { EXIT_FAILURE }
}

/// One line typed in `quaxar cli`.
pub fn run_shell_line(line: &[String], rpc: &Rpc, conf: Option<PathBuf>) -> u8 {
    let mut args = vec!["quaxar".to_owned()];
    args.extend_from_slice(line);
    match quaxar_cli::parse_from(&args) {
        Ok(parsed) => {
            let Some(command) = parsed.command else {
                return EXIT_OK;
            };
            let json = ui::json_mode();
            ui::set_json_mode(parsed.json);
            let rpc = parsed
                .rpc_url
                .as_deref()
                .map_or_else(|| rpc.clone(), Rpc::new);
            let conf = parsed.conf.map(PathBuf::from).or(conf);
            let code = dispatch(command, &rpc, conf);
            ui::set_json_mode(json);
            code
        }
        Err(error) => match error.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                let _ = error.print();
                EXIT_OK
            }
            ErrorKind::InvalidSubcommand if is_rpc_method(&line[0]) => send_positional(rpc, line),
            ErrorKind::InvalidSubcommand => {
                print_unknown_command(&line[0]);
                EXIT_USAGE
            }
            _ => {
                let _ = error.print();
                EXIT_USAGE
            }
        },
    }
}

// ─── rippled-style positional RPC ────────────────────────────────────────────

/// The rippled-style error object printed when a command line cannot be
/// turned into a request (rippled RPCCall `rpcClient`).
fn positional_error_json(status: &rpc::Status, params: &[String]) -> serde_json::Value {
    let code = status.error_code().unwrap_or(rpc::RpcErrorCode::Internal);
    let message = if status.messages().is_empty() {
        code.message().to_owned()
    } else {
        status.message()
    };
    serde_json::json!({
        "error": code.token(),
        "error_code": code.code(),
        "error_message": message,
        "status": "error",
        "rpc": {
            "method": params[0],
            "params": params[1..],
        },
    })
}

/// Build the request with [`rpc::rpc_cmd_to_json`], send it to `rpc`, and
/// print the reply like rippled (`{"result": {...}}`, pretty JSON).
///
/// Exit: 0 success; 1 error from the node or node unreachable; 2 the
/// parameters could not be parsed (wrong count, malformed account, ...).
pub fn send_positional(target: &Rpc, params: &[String]) -> u8 {
    let request = match rpc::rpc_cmd_to_json(params, 1) {
        Ok(request) => request,
        Err(status) => {
            ui::print_json(&positional_error_json(&status, params));
            return EXIT_USAGE;
        }
    };
    let mut request: serde_json::Value = serde_json::to_value(&request).unwrap_or_default();
    let method = request
        .get("method")
        .and_then(|method| method.as_str())
        .map_or_else(|| params[0].clone(), ToOwned::to_owned);
    if let Some(object) = request.as_object_mut() {
        if let Some(user) = &target.admin_user {
            object.insert("admin_user".to_owned(), serde_json::json!(user));
        }
        if let Some(password) = &target.admin_password {
            object.insert("admin_password".to_owned(), serde_json::json!(password));
        }
    }
    let body = serde_json::json!({"method": method, "params": [request], "id": 1});
    let text = match target.post(&body) {
        Ok(text) => text,
        Err(error) => {
            ui::print_json(&serde_json::json!({
                "error": "internal",
                "error_code": 73,
                "error_message": "Internal error.",
                "error_what": error.message,
                "status": "error",
            }));
            if let Some(hint) = &error.hint {
                eprintln!(
                    "{}",
                    ui::paint_err(ui::Tone::Muted, &format!("hint: {hint}"))
                );
            }
            return EXIT_FAILURE;
        }
    };
    let reply: serde_json::Value = match serde_json::from_str(&text) {
        Ok(reply) => reply,
        Err(_) => {
            println!("{text}");
            return EXIT_FAILURE;
        }
    };
    ui::print_json(&reply);
    let result = reply.get("result").unwrap_or(&reply);
    let failed = result.get("status").and_then(|s| s.as_str()) == Some("error")
        || result.get("error").is_some();
    if failed { EXIT_FAILURE } else { EXIT_OK }
}

/// Top-level positional mode: rippled's command-line client. The endpoint is
/// the config's admin client port, overridden by `--rpc_ip` / `--rpc_port`
/// (rippled) or `--rpc-url`.
pub fn run_positional(args: &[String]) -> u8 {
    let (startup_args, params, rpc_url, no_color) = split_positional_args(args);
    ui::init(no_color, true);
    let options = match app::parse_bootstrap_args(startup_args) {
        Ok(options) => options,
        Err(error) => {
            ui::error(&error, Some("run `quaxar --help`"));
            return EXIT_USAGE;
        }
    };
    let explicit_conf = args
        .windows(2)
        .find(|pair| pair[0] == "--conf" || pair[0] == "-c")
        .map(|pair| pair[1].clone())
        .or_else(|| {
            args.iter()
                .find_map(|arg| arg.strip_prefix("--conf=").map(ToOwned::to_owned))
        });
    let conf = resolve_conf(explicit_conf.as_deref());
    let mut target = build_rpc(rpc_url.as_deref(), conf.as_deref());
    if rpc_url.is_none() && (options.rpc_ip.is_some() || options.rpc_port.is_some()) {
        // rippled: --rpc_ip [IP[:PORT]] and --rpc_port override the config.
        let (mut ip, mut port) = target
            .url
            .split_once("://")
            .and_then(|(_, rest)| rest.trim_end_matches('/').rsplit_once(':'))
            .map(|(ip, port)| (ip.to_owned(), port.parse::<u16>().unwrap_or(5005)))
            .unwrap_or_else(|| ("127.0.0.1".to_owned(), 5005));
        if let Some(rpc_ip) = &options.rpc_ip {
            ip = host_for_url(rpc_ip.trim_start_matches('[').trim_end_matches(']'));
        }
        if let Some(rpc_port) = options.rpc_port {
            port = rpc_port;
        }
        let scheme = if target.url.starts_with("https") {
            "https"
        } else {
            "http"
        };
        target.url = format!("{scheme}://{ip}:{port}/");
    }
    if params.is_empty() {
        ui::error("no RPC command given", None);
        return EXIT_USAGE;
    }
    send_positional(&target, &params)
}

fn is_negative_number(arg: &str) -> bool {
    arg.strip_prefix('-')
        .is_some_and(|digits| !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()))
}

/// Split a positional command line into startup flags (for `--conf`,
/// `--rpc_ip`, `--rpc_port`), the RPC words, `--rpc-url` and `--no-color`.
/// Negative numbers such as `account_tx <account> -1 -1` are RPC words.
pub fn split_positional_args(args: &[String]) -> (Vec<String>, Vec<String>, Option<String>, bool) {
    let mut flags = Vec::with_capacity(args.len());
    let mut params = Vec::new();
    let mut rpc_url = None;
    let mut no_color = false;
    let mut iter = args.iter().cloned();
    if let Some(program) = iter.next() {
        flags.push(program);
    }
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--json" => {}
            "--no-color" => no_color = true,
            "--rpc-url" => rpc_url = iter.next(),
            _ if arg.starts_with("--rpc-url=") => {
                rpc_url = Some(arg["--rpc-url=".len()..].to_owned());
            }
            _ if arg.starts_with("--conf=") => {
                flags.push("--conf".to_owned());
                flags.push(arg["--conf=".len()..].to_owned());
            }
            _ if STARTUP_VALUE_FLAGS.contains(&arg.as_str()) => {
                // The startup parser knows only the long form.
                flags.push(if arg == "-c" {
                    "--conf".to_owned()
                } else {
                    arg
                });
                if let Some(value) = iter.next() {
                    flags.push(value);
                }
            }
            _ if arg.starts_with('-') && !is_negative_number(&arg) => flags.push(arg),
            _ => params.push(arg),
        }
    }
    (flags, params, rpc_url, no_color)
}
