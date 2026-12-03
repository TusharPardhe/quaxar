use crate::*;
use clap::CommandFactory;

fn parse(args: &[&str]) -> Cli {
    let mut full = vec!["quaxar"];
    full.extend_from_slice(args);
    parse_from(full).unwrap_or_else(|error| panic!("{args:?}: {error}"))
}

fn parse_err(args: &[&str]) -> clap::Error {
    let mut full = vec!["quaxar"];
    full.extend_from_slice(args);
    parse_from(full).expect_err("should fail")
}

#[test]
fn clap_definition_is_valid() {
    Cli::command().debug_assert();
}

#[test]
fn no_args_gives_no_command() {
    assert!(parse(&[]).command.is_none());
}

#[test]
fn every_visible_command_is_in_a_help_group_once() {
    let command = Cli::command();
    let grouped: Vec<&str> = COMMAND_GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
        .collect();
    for sub in command.get_subcommands().filter(|sub| !sub.is_hide_set()) {
        let count = grouped
            .iter()
            .filter(|name| **name == sub.get_name())
            .count();
        assert_eq!(
            count,
            1,
            "{} must be in exactly one help group",
            sub.get_name()
        );
    }
    for name in &grouped {
        assert!(
            command.find_subcommand(name).is_some(),
            "{name} is not a command"
        );
    }
    assert_eq!(command_names().len(), grouped.len());
}

#[test]
fn help_is_grouped_and_points_at_startup_flags() {
    let help = cli_command().render_help().to_string();
    for heading in [
        "Node:",
        "Ledger and transactions:",
        "Accounts and DEX:",
        "Administration:",
        "Public URL:",
        "Snapshots:",
        "Tools:",
    ] {
        assert!(help.contains(heading), "missing {heading}");
    }
    assert!(help.contains("quaxar --conf <file>"));
    assert!(help.contains("quaxar run --help"));
    assert!(help.contains("docs/CLI.md"));
    let lower = help.to_lowercase();
    assert!(!lower.contains("xrpld"), "help must not say xrpld");
}

#[test]
fn global_flags_work_before_and_after_the_command() {
    let cli = parse(&["--json", "status"]);
    assert!(cli.json);
    let cli = parse(&["status", "--json", "--no-color", "--rpc-url", "http://x:1"]);
    assert!(cli.json && cli.no_color);
    assert_eq!(cli.rpc_url.as_deref(), Some("http://x:1"));
    let cli = parse(&["-c", "q.cfg", "peers"]);
    assert_eq!(cli.conf.as_deref(), Some("q.cfg"));
    assert!(parse(&["status"]).rpc_url.is_none());
}

#[test]
fn existing_simple_commands_still_parse() {
    for command in [
        "status",
        "health",
        "sync-status",
        "server-info",
        "server-state",
        "peers",
        "fee",
        "validators",
        "validator-info",
        "validator-list-sites",
        "unl-list",
        "consensus-info",
        "fetch-info",
        "get-counts",
        "db-stats",
        "tx-reduce-relay",
        "ledger",
        "ledger-closed",
        "ledger-current",
        "ledger-header",
        "ledger-accept",
        "amendments",
        "log-level",
        "log-rotate",
        "can-delete",
        "stop",
        "config",
        "doctor",
        "version",
        "benchmark",
        "ping",
        "random",
        "server-definitions",
        "cli",
        "logs",
    ] {
        parse(&[command]);
    }
}

#[test]
fn status_watch() {
    match parse(&["status", "--watch", "--interval", "5"]).command {
        Some(Command::Status { watch, interval }) => assert!(watch && interval == 5),
        other => panic!("{other:?}"),
    }
    match parse(&["status"]).command {
        Some(Command::Status { watch, interval }) => assert!(!watch && interval == 2),
        other => panic!("{other:?}"),
    }
}

#[test]
fn logs_flags() {
    match parse(&["logs", "-f", "-n", "20"]).command {
        Some(Command::Logs { follow, lines }) => assert!(follow && lines == 20),
        other => panic!("{other:?}"),
    }
}

#[test]
fn lists_take_a_limit() {
    assert!(matches!(
        parse(&["peers", "--limit", "3"]).command,
        Some(Command::Peers { limit: Some(3) })
    ));
    assert!(matches!(
        parse(&["validators", "--limit", "3"]).command,
        Some(Command::Validators { limit: Some(3) })
    ));
    assert!(matches!(
        parse(&["amendments", "--limit", "3"]).command,
        Some(Command::Amendments {
            action: None,
            limit: Some(3)
        })
    ));
}

#[test]
fn rpc_command() {
    match parse(&["rpc", "ledger", r#"{"ledger_index":"validated"}"#, "--raw"]).command {
        Some(Command::Rpc {
            method,
            params,
            raw,
        }) => {
            assert_eq!(method, "ledger");
            assert_eq!(params.as_deref(), Some(r#"{"ledger_index":"validated"}"#));
            assert!(raw);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn account_address_alone_is_info() {
    match parse(&["account", "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh"]).command {
        Some(Command::Account {
            action: None,
            address: Some(address),
            ..
        }) => {
            assert_eq!(address, "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh");
        }
        other => panic!("{other:?}"),
    }
    match parse(&["account", "rA", "--ledger", "validated"]).command {
        Some(Command::Account { ledger, .. }) => {
            assert_eq!(ledger.ledger.as_deref(), Some("validated"))
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn account_subcommands() {
    for action in [
        "info",
        "lines",
        "offers",
        "objects",
        "nfts",
        "channels",
        "currencies",
        "tx",
    ] {
        match parse(&["account", action, "rA"]).command {
            Some(Command::Account {
                action: Some(_), ..
            }) => {}
            other => panic!("{action}: {other:?}"),
        }
    }
    match parse(&[
        "account", "lines", "rA", "--peer", "rB", "--limit", "5", "--marker", "m",
    ])
    .command
    {
        Some(Command::Account {
            action:
                Some(AccountAction::Lines {
                    address,
                    peer,
                    page,
                }),
            ..
        }) => {
            assert_eq!(address, "rA");
            assert_eq!(peer.as_deref(), Some("rB"));
            assert_eq!(page.limit, Some(5));
            assert_eq!(page.marker.as_deref(), Some("m"));
        }
        other => panic!("{other:?}"),
    }
    match parse(&[
        "account",
        "tx",
        "rA",
        "--ledger-min",
        "-1",
        "--ledger-max",
        "100",
        "--forward",
    ])
    .command
    {
        Some(Command::Account {
            action:
                Some(AccountAction::Tx {
                    ledger_min,
                    ledger_max,
                    forward,
                    ..
                }),
            ..
        }) => {
            assert_eq!(ledger_min, Some(-1));
            assert_eq!(ledger_max, Some(100));
            assert!(forward);
        }
        other => panic!("{other:?}"),
    }
    match parse(&["account", "objects", "rA", "--type", "offer"]).command {
        Some(Command::Account {
            action: Some(AccountAction::Objects { object_type, .. }),
            ..
        }) => {
            assert_eq!(object_type.as_deref(), Some("offer"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn ledger_commands() {
    match parse(&["ledger", "12345", "--transactions"]).command {
        Some(Command::Ledger {
            ledger,
            transactions,
        }) => {
            assert_eq!(ledger.as_deref(), Some("12345"));
            assert!(transactions);
        }
        other => panic!("{other:?}"),
    }
    match parse(&["ledger", "closed"]).command {
        Some(Command::Ledger { ledger, .. }) => assert_eq!(ledger.as_deref(), Some("closed")),
        other => panic!("{other:?}"),
    }
    match parse(&["ledger-entry", "--index", "AB"]).command {
        Some(Command::LedgerEntry(args)) => assert_eq!(args.index.as_deref(), Some("AB")),
        other => panic!("{other:?}"),
    }
    match parse(&[
        "ledger-entry",
        "--offer",
        "rA",
        "5",
        "--ledger",
        "validated",
    ])
    .command
    {
        Some(Command::LedgerEntry(args)) => {
            assert_eq!(args.offer, Some(vec!["rA".to_owned(), "5".to_owned()]));
        }
        other => panic!("{other:?}"),
    }
    match parse(&["ledger-entry", "--ripple-state", "rA", "rB", "USD"]).command {
        Some(Command::LedgerEntry(args)) => assert_eq!(args.ripple_state.map(|v| v.len()), Some(3)),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        parse(&["ledger-request", "5"]).command,
        Some(Command::LedgerRequest { .. })
    ));
    assert!(matches!(
        parse(&["ledger-header", "5"]).command,
        Some(Command::LedgerHeader { .. })
    ));
}

#[test]
fn transaction_commands() {
    assert!(matches!(
        parse(&["tx", "ABC", "--binary"]).command,
        Some(Command::Tx { binary: true, .. })
    ));
    match parse(&["submit", "1200AB"]).command {
        Some(Command::Submit(args)) => assert_eq!(args.tx_blob.as_deref(), Some("1200AB")),
        other => panic!("{other:?}"),
    }
    match parse(&["submit", "--tx-json", "{}", "--secret", "s"]).command {
        Some(Command::Submit(args)) => assert!(args.tx_json.is_some() && args.tx_blob.is_none()),
        other => panic!("{other:?}"),
    }
    // --tx-json needs a secret; a blob or --tx-json is required.
    assert_eq!(
        parse_err(&["submit", "--tx-json", "{}"]).kind(),
        clap::error::ErrorKind::MissingRequiredArgument
    );
    assert_eq!(
        parse_err(&["submit"]).kind(),
        clap::error::ErrorKind::MissingRequiredArgument
    );
    assert!(matches!(
        parse(&["sign", "--tx-json", "{}", "--secret", "s", "--offline"]).command,
        Some(Command::Sign(_))
    ));
    assert!(matches!(
        parse(&["simulate", "{}", "--binary"]).command,
        Some(Command::Simulate { binary: true, .. })
    ));
    match parse(&["wallet-propose", "--key-type", "ed25519"]).command {
        Some(Command::WalletPropose { key_type, .. }) => {
            assert_eq!(key_type, Some(KeyType::Ed25519))
        }
        other => panic!("{other:?}"),
    }
    assert!(parse_from(["quaxar", "wallet-propose", "--key-type", "rsa"]).is_err());
}

#[test]
fn dex_commands() {
    match parse(&[
        "book-offers",
        "XRP",
        "USD/rI",
        "--limit",
        "5",
        "--taker",
        "rT",
    ])
    .command
    {
        Some(Command::BookOffers {
            taker_gets,
            taker_pays,
            limit,
            taker,
            ..
        }) => {
            assert_eq!(
                (taker_gets.as_str(), taker_pays.as_str()),
                ("XRP", "USD/rI")
            );
            assert_eq!(limit, Some(5));
            assert_eq!(taker.as_deref(), Some("rT"));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        parse(&["amm-info", "XRP", "USD/rI"]).command,
        Some(Command::AmmInfo { .. })
    ));
    assert!(matches!(
        parse(&["amm-info", "--amm-account", "rA"]).command,
        Some(Command::AmmInfo { .. })
    ));
    assert!(parse_from(["quaxar", "amm-info", "XRP", "--amm-account", "rA"]).is_err());
    match parse(&[
        "gateway-balances",
        "rA",
        "--hotwallet",
        "rB",
        "--hotwallet",
        "rC",
    ])
    .command
    {
        Some(Command::GatewayBalances { hotwallet, .. }) => assert_eq!(hotwallet.len(), 2),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        parse(&["deposit-authorized", "rA", "rB"]).command,
        Some(Command::DepositAuthorized { .. })
    ));
    match parse(&["noripple-check", "rA", "--role", "gateway"]).command {
        Some(Command::NorippleCheck { role, .. }) => assert_eq!(role, RippleRole::Gateway),
        other => panic!("{other:?}"),
    }
}

#[test]
fn amendment_commands() {
    match parse(&["amendments", "vote", "AMM", "reject"]).command {
        Some(Command::Amendments {
            action:
                Some(AmendmentsAction::Vote {
                    amendment,
                    decision,
                }),
            ..
        }) => {
            assert_eq!(amendment, "AMM");
            assert_eq!(decision, VoteDecision::Reject);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        parse(&["amendments", "vote", "AMM", "accept"]).command,
        Some(Command::Amendments {
            action: Some(AmendmentsAction::Vote {
                decision: VoteDecision::Accept,
                ..
            }),
            ..
        })
    ));
    assert!(parse_from(["quaxar", "amendments", "vote", "AMM", "maybe"]).is_err());
    assert!(matches!(
        parse(&["amendments", "show", "AMM"]).command,
        Some(Command::Amendments {
            action: Some(AmendmentsAction::Show { .. }),
            ..
        })
    ));
    assert!(matches!(
        parse(&["amendments", "list"]).command,
        Some(Command::Amendments { .. })
    ));
}

#[test]
fn admin_commands() {
    match parse(&["peer-reservations", "add", "n9K", "my peer"]).command {
        Some(Command::PeerReservations {
            action:
                PeerReservationsAction::Add {
                    public_key,
                    description,
                },
        }) => {
            assert_eq!(public_key, "n9K");
            assert_eq!(description.as_deref(), Some("my peer"));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        parse(&["peer-reservations", "del", "n9K"]).command,
        Some(Command::PeerReservations { .. })
    ));
    assert!(matches!(
        parse(&["peer-reservations", "list"]).command,
        Some(Command::PeerReservations { .. })
    ));
    assert!(matches!(
        parse(&["manifest", "n9K"]).command,
        Some(Command::Manifest { .. })
    ));
    match parse(&["log-level", "debug", "--partition", "Peer"]).command {
        Some(Command::LogLevel { level, partition }) => {
            assert_eq!(level.as_deref(), Some("debug"));
            assert_eq!(partition.as_deref(), Some("Peer"));
        }
        other => panic!("{other:?}"),
    }
    match parse(&["can-delete", "now"]).command {
        Some(Command::CanDelete { value }) => assert_eq!(value.as_deref(), Some("now")),
        other => panic!("{other:?}"),
    }
    match parse(&["connect", "1.2.3.4", "51235"]).command {
        Some(Command::Connect { address, port }) => {
            assert_eq!(address, "1.2.3.4");
            assert_eq!(port, Some(51235));
        }
        other => panic!("{other:?}"),
    }
    assert!(parse_from(["quaxar", "connect"]).is_err());
    match parse(&["server-info", "--raw", "--counters"]).command {
        Some(Command::ServerInfo { raw, counters }) => assert!(raw && counters),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        parse(&["fetch-info", "--clear"]).command,
        Some(Command::FetchInfo { clear: true })
    ));
    assert!(matches!(
        parse(&["get-counts", "--min-count", "5"]).command,
        Some(Command::GetCounts { min_count: Some(5) })
    ));
}

#[test]
fn tools_and_snapshots() {
    match parse(&["completions", "zsh"]).command {
        Some(Command::Completions { shell }) => assert_eq!(shell, clap_complete::Shell::Zsh),
        other => panic!("{other:?}"),
    }
    assert!(parse_from(["quaxar", "completions", "tcsh"]).is_err());
    match parse(&["run", "--conf", "x.cfg", "--start", "--help"]).command {
        // `--conf` is a global flag; quaxar-main passes the raw arguments
        // after `run` to the node, so nothing is lost.
        Some(Command::Run { args }) => assert_eq!(args, ["--start", "--help"]),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        parse(&["export-snapshot", "-o", "f"]).command,
        Some(Command::ExportSnapshot { .. })
    ));
    assert!(matches!(
        parse(&[
            "load-snapshot",
            "-i",
            "f",
            "--trusted-key",
            "nK",
            "--require-signature"
        ])
        .command,
        Some(Command::LoadSnapshot {
            require_signature: true,
            ..
        })
    ));
    assert!(matches!(
        parse(&["sign-snapshot", "-i", "f", "--key-file", "k"]).command,
        Some(Command::SignSnapshot { .. })
    ));
    assert!(matches!(
        parse(&["snapshot-keygen", "--output", "k"]).command,
        Some(Command::SnapshotKeygen { .. })
    ));
    for action in ["generate", "revoke", "show", "attest-domain"] {
        assert!(matches!(
            parse(&["validator-keys", action]).command,
            Some(Command::ValidatorKeys { .. })
        ));
    }
    assert!(matches!(
        parse(&["validator-keys", "sign", "data"]).command,
        Some(Command::ValidatorKeys { .. })
    ));
    assert!(parse_from(["quaxar", "validator-keys", "sign"]).is_err());
    assert!(parse_from(["quaxar", "interactive"]).is_err());
}

#[test]
fn completion_script_mentions_new_commands() {
    let mut command = cli_command();
    let mut out = Vec::new();
    clap_complete::generate(clap_complete::Shell::Bash, &mut command, "quaxar", &mut out);
    let script = String::from_utf8(out).unwrap();
    assert!(script.contains("book-offers"));
    assert!(script.contains("amendments"));
}

#[test]
fn local_commands_report_failure_exit_codes() {
    let _guard = ui::tests::JSON_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    ui::set_json_mode(true);
    // config: a missing file is an error (used to exit 0).
    assert_eq!(
        config_check::run(Some(std::path::Path::new("/nonexistent/q.cfg"))),
        EXIT_FAILURE
    );
    assert_eq!(config_check::run(None), EXIT_FAILURE);
    // validator-keys: no key file in the crate directory (used to exit 0).
    assert_eq!(validator_keys::run(ValidatorKeysAction::Show), EXIT_FAILURE);
    // doctor: node unreachable.
    assert_eq!(
        doctor::run(&Rpc::new("http://127.0.0.1:9"), None),
        EXIT_FAILURE
    );
    // RPC commands: unreachable node exits 1.
    let ctx = Context {
        rpc: Rpc::new("http://127.0.0.1:9"),
        conf: None,
        run_line: None,
    };
    assert_eq!(execute(Command::Health, &ctx), EXIT_FAILURE);
    assert_eq!(
        execute(
            Command::Ledger {
                ledger: Some("bogus".into()),
                transactions: false
            },
            &ctx
        ),
        EXIT_USAGE
    );
    ui::set_json_mode(false);
}

#[test]
fn public_url_commands_parse() {
    let action = |args: &[&str]| match parse(args).command {
        Some(Command::PublicUrl { action }) => action,
        other => panic!("{args:?}: {other:?}"),
    };
    assert_eq!(action(&["public-url"]), None);
    assert_eq!(
        action(&["public-url", "status"]),
        Some(PublicUrlAction::Status)
    );
    assert_eq!(
        action(&["public-url", "start"]),
        Some(PublicUrlAction::Start { name: None })
    );
    assert_eq!(
        action(&["public-url", "start", "--name", "my-node"]),
        Some(PublicUrlAction::Start {
            name: Some("my-node".to_owned())
        })
    );
    assert_eq!(action(&["public-url", "stop"]), Some(PublicUrlAction::Stop));
    assert_eq!(
        action(&["public-url", "release"]),
        Some(PublicUrlAction::Release { yes: false })
    );
    assert_eq!(
        action(&["public-url", "release", "--yes"]),
        Some(PublicUrlAction::Release { yes: true })
    );
    assert_eq!(
        action(&["public-url", "release", "-y"]),
        Some(PublicUrlAction::Release { yes: true })
    );
    assert_eq!(
        action(&["public-url", "login"]),
        Some(PublicUrlAction::Login(LoginArgs { no_browser: false }))
    );
    assert_eq!(
        action(&["public-url", "login", "--no-browser"]),
        Some(PublicUrlAction::Login(LoginArgs { no_browser: true }))
    );
    assert_eq!(
        action(&["public-url", "logout"]),
        Some(PublicUrlAction::Logout)
    );
    let cli = parse(&["public-url", "status", "--json"]);
    assert!(cli.json);

    // `quaxar login` is the same as `quaxar public-url login`.
    assert!(matches!(
        parse(&["login"]).command,
        Some(Command::Login(LoginArgs { no_browser: false }))
    ));
    assert!(matches!(
        parse(&["login", "--no-browser"]).command,
        Some(Command::Login(LoginArgs { no_browser: true }))
    ));

    parse_err(&["public-url", "teleport"]);
    parse_err(&["public-url", "start", "--name"]);
    parse_err(&["public-url", "stop", "--name", "x"]);
}

#[test]
fn public_url_commands_are_listed_for_the_shell_and_suggestions() {
    let names: Vec<String> = command_names().into_iter().map(|(name, _)| name).collect();
    assert!(names.contains(&"public-url".to_owned()));
    assert!(names.contains(&"login".to_owned()));
}
