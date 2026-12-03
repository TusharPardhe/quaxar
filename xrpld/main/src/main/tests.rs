use super::{
    CompletedLedgerAcceptance, LedgerPublishAdvance, PEERFINDER_MAX_CONNECT_ATTEMPTS,
    PEERFINDER_MAX_HOPS, PEERFINDER_NUMBER_OF_ENDPOINTS, PEERFINDER_RECENT_ATTEMPT_DURATION,
    STARTUP_VALUE_FLAGS, bind_server_runtime_into_root, build_endpoint_broadcast,
    candidate_ledger_for_seq, candidate_reference_hash_from_reference_ledger,
    classify_completed_ledger_acceptance, classify_publish_advance,
    cold_bootstrap_persisted_validated_target, command_suggestions, current_ledger_is_fresh,
    first_command_like_arg, hash_for_seq_from_reference_ledger, node_store_usage_path,
    path_size_bytes, peerfinder_canonical_ip, peerfinder_outbound_target,
    preferred_closed_ledger_hash, preferred_closed_ledger_hash_from_hashes, promote_current_ledger,
    prune_known_endpoints, prune_recent_connect_attempts, remember_known_endpoint,
    select_autoconnect_endpoints, select_bootcache_endpoints, select_consensus_acquisition_target,
    select_post_acquisition_operating_mode, select_target_seq,
    should_attempt_completed_ledger_promotion, should_retry_publish_after_completed_history,
};
use app::{AppBootstrapOptions, build_bootstrap_root, load_basic_config_file};
use basics::base_uint::Uint256;
use ledger::Ledger;
use overlay::{Peer, PeerImp};
use protocol::{JsonValue, KeyType, SecretKey, derive_public_key};
use server::{
    RpcDispatcher, RpcReply, RpcRequest, RpcServerPortDeferredProtocol, ServerRuntime,
    ServerRuntimeBuildReport,
};
use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use xrpl_core::StartUpType;

#[derive(Clone)]
struct TestDispatcher;

impl RpcDispatcher for TestDispatcher {
    fn dispatch(&self, _request: RpcRequest<'_>) -> RpcReply {
        RpcReply::result(JsonValue::Object(Default::default()))
    }
}

#[test]
fn cli_unknown_command_helpers_detect_command_and_suggest_close_matches() {
    let args = vec![
        "quaxar".to_owned(),
        "--conf".to_owned(),
        "quaxar.cfg".to_owned(),
        "logs".to_owned(),
    ];
    assert_eq!(
        first_command_like_arg(&args, STARTUP_VALUE_FLAGS),
        Some("logs")
    );

    let startup_args = vec![
        "quaxar".to_owned(),
        "--conf".to_owned(),
        "quaxar.cfg".to_owned(),
        "--quorum".to_owned(),
        "2".to_owned(),
    ];
    assert_eq!(
        first_command_like_arg(&startup_args, STARTUP_VALUE_FLAGS),
        None,
        "the quorum value belongs to the server startup parser, not the RPC CLI"
    );

    let suggestions = command_suggestions(
        "logs",
        &["status", "log-level", "log-rotate", "ledger", "server-info"],
    );
    assert_eq!(suggestions, vec!["log-level", "log-rotate"]);
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn cli_suggestions_come_from_the_clap_definition() {
    let names: Vec<String> = quaxar_cli::command_names()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    // Snapshot and new commands are known (they used to be missing from a
    // hard-coded list).
    assert_eq!(
        command_suggestions("export-snapshots", &names),
        vec!["export-snapshot"]
    );
    assert!(command_suggestions("book-offer", &names).contains(&"book-offers"));
    assert!(command_suggestions("amendment", &names).contains(&"amendments"));
    // Underscore spelling of a dashed command.
    assert!(command_suggestions("sync_status", &names).contains(&"sync-status"));
    assert_eq!(command_suggestions("stauts", &names), vec!["status"]);
    // Unrelated words get no suggestion.
    assert!(command_suggestions("bogus", &names).is_empty());
}

#[test]
fn cli_entry_routes_subcommands_positional_rpc_and_startup_flags() {
    use super::cli_entry::{Startup, entry, is_rpc_method};
    assert!(is_rpc_method("server_info"));
    assert!(is_rpc_method("account_info"));
    assert!(
        is_rpc_method("ledger_data"),
        "quaxar-registered methods pass through"
    );
    assert!(!is_rpc_method("status"));
    assert!(!is_rpc_method("stauts"));

    // Startup flags only: start the node.
    let startup = strings(&["quaxar", "--conf", "q.cfg", "--standalone", "--start"]);
    assert_eq!(entry(startup.clone()), Startup::Node(startup));
    let conf_only = strings(&["quaxar", "--conf", "q.cfg"]);
    assert_eq!(entry(conf_only.clone()), Startup::Node(conf_only));
    // `run` strips itself and starts the node with the rest.
    assert_eq!(
        entry(strings(&["quaxar", "run", "--conf", "q.cfg", "--start"])),
        Startup::Node(strings(&["quaxar", "--conf", "q.cfg", "--start"]))
    );
    // Unknown command and bad flags on a known command are usage errors (2).
    assert_eq!(entry(strings(&["quaxar", "stauts"])), Startup::Exit(2));
    assert_eq!(
        entry(strings(&["quaxar", "export-snapshot", "--bogus"])),
        Startup::Exit(2)
    );
    assert_eq!(
        entry(strings(&["quaxar", "status", "--bogus"])),
        Startup::Exit(2)
    );
    // Positional rippled-style call: bad parameters exit 2 without sending,
    // an unreachable node exits 1.
    assert_eq!(
        entry(strings(&[
            "quaxar",
            "--rpc-url",
            "http://127.0.0.1:9",
            "account_tx"
        ])),
        Startup::Exit(2)
    );
    assert_eq!(
        entry(strings(&[
            "quaxar",
            "--rpc-url",
            "http://127.0.0.1:9",
            "server_info"
        ])),
        Startup::Exit(1)
    );
    // The account_tx panic: fewer than five arguments used to panic.
    assert_eq!(
        entry(strings(&[
            "quaxar",
            "--rpc-url",
            "http://127.0.0.1:9",
            "account_tx",
            "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
        ])),
        Startup::Exit(1)
    );
}

#[test]
fn positional_rpc_keeps_negative_numbers_as_parameters() {
    let (flags, params, rpc_url, _) = super::cli_entry::split_positional_args(&strings(&[
        "quaxar",
        "--conf",
        "q.cfg",
        "account_tx",
        "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
        "-1",
        "-1",
        "--rpc_port",
        "5006",
        "--json",
        "--rpc-url",
        "http://h:1",
    ]));
    assert_eq!(
        flags,
        strings(&["quaxar", "--conf", "q.cfg", "--rpc_port", "5006"])
    );
    assert_eq!(
        params,
        strings(&[
            "account_tx",
            "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "-1",
            "-1"
        ])
    );
    assert_eq!(rpc_url.as_deref(), Some("http://h:1"));
}

#[test]
fn positional_rpc_reads_endpoint_and_admin_credentials_from_config() {
    let dir = TempDir::new().expect("tempdir");
    let conf = dir.path().join("quaxar.cfg");
    fs::write(
        &conf,
        "[server]\nport_rpc\n\n[port_rpc]\nport = 5999\nip = 127.0.0.1\nadmin = 127.0.0.1\nprotocol = http\nadmin_user = alice\nadmin_password = pw\n",
    )
    .expect("write config");
    let rpc = super::cli_entry::rpc_from_config(&conf).expect("rpc target");
    assert_eq!(rpc.url, "http://127.0.0.1:5999/");
    assert_eq!(rpc.admin_user.as_deref(), Some("alice"));
    assert_eq!(rpc.admin_password.as_deref(), Some("pw"));
    // --rpc-url wins over the config.
    assert_eq!(
        super::cli_entry::build_rpc(Some("http://h:1"), Some(&conf)).url,
        "http://h:1"
    );
}

#[test]
fn replay_values_are_not_treated_as_cli_subcommands() {
    let args = vec![
        "quaxar".to_owned(),
        "--conf".to_owned(),
        "/etc/quaxar/quaxar.cfg".to_owned(),
        "--replay".to_owned(),
        "--ledger".to_owned(),
        "20214054".to_owned(),
        "--trap_tx_hash".to_owned(),
        "9424F00E0E100B25852995AF07E04DFFCD8D44C08A22DD86810A3E883C5B3948".to_owned(),
    ];

    assert_eq!(first_command_like_arg(&args, STARTUP_VALUE_FLAGS), None);
}

#[test]
fn quaxar_main_binds_server_runtime_into_the_composed_app_graph() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let _guard = runtime.enter();
    let dir = TempDir::new().expect("tempdir");
    let config_path = dir.path().join("quaxar.cfg");
    let database_path = dir.path().join("sql");
    let node_db_path = dir.path().join("node-db");
    fs::write(
        &config_path,
        format!(
            r#"
[ledger_history]
128

[workers]
4

[io_workers]
2

[database_path]
{}

[server]
port_rpc
port_peer

[port_rpc]
ip = 127.0.0.1
port = 5005
protocol = http

[port_peer]
ip = 0.0.0.0
port = 51235
protocol = peer
limit = 64

[node_db]
type = Memory
path = {}
"#,
            database_path.display(),
            node_db_path.display(),
        ),
    )
    .expect("config file");

    let config = load_basic_config_file(&config_path).expect("config should parse");
    let bootstrap = build_bootstrap_root(
        &config,
        &AppBootstrapOptions {
            config_path: config_path.clone(),
            standalone: false,
            start_valid: true,
            elb_support: true,
            io_threads: 1,
            job_queue_threads: 1,
            start_type: StartUpType::Fresh,
            ..AppBootstrapOptions::default()
        },
    )
    .expect("bootstrap root should build");
    let mut report = bootstrap.report;
    let mut root = bootstrap.root;
    let runtime = ServerRuntime::new(
        root.basic_app().handle().clone(),
        TestDispatcher,
        Vec::new(),
    );
    bind_server_runtime_into_root(
        &mut root,
        &mut report,
        ServerRuntimeBuildReport {
            runtime,
            deferred_protocols: vec![RpcServerPortDeferredProtocol {
                port_name: "port_peer".to_owned(),
                protocol: "peer".to_owned(),
                reason: "test handoff".to_owned(),
            }],
        },
    );

    assert!(report.has_server_runtime);
    assert_eq!(
        report.server_configured_ports,
        vec!["port_rpc".to_owned(), "port_peer".to_owned()]
    );
    assert_eq!(
        report.deferred_protocols,
        vec!["peer on port_peer".to_owned()]
    );
    assert!(root.runtime_bindings().server.is_some());
    assert_eq!(
        root.server_handler().snapshot().configured_ports,
        vec!["port_rpc".to_owned(), "port_peer".to_owned()]
    );
    assert_eq!(
        root.server_handler().snapshot().deferred_protocols,
        vec!["peer on port_peer".to_owned()]
    );
    assert!(!root.server_handler().snapshot().started);
}

#[test]
fn node_store_usage_path_uses_the_configured_node_db_directory() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let _guard = runtime.enter();
    let dir = TempDir::new().expect("tempdir");
    let config_path = dir.path().join("quaxar.cfg");
    let database_path = dir.path().join("sql");
    let node_db_path = dir.path().join("node-db");
    fs::write(
        &config_path,
        format!(
            r#"
[database_path]
{}

[node_db]
type = Memory
path = {}
"#,
            database_path.display(),
            node_db_path.display(),
        ),
    )
    .expect("config file");

    let config = load_basic_config_file(&config_path).expect("config should parse");
    let _bootstrap = build_bootstrap_root(
        &config,
        &AppBootstrapOptions {
            config_path,
            start_valid: true,
            ..AppBootstrapOptions::default()
        },
    )
    .expect("bootstrap root should build");

    assert_eq!(node_store_usage_path(&config), Some(node_db_path));
}

#[test]
fn promote_current_ledger_keeps_runtime_and_app_published_ledgers_aligned() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let _guard = runtime.enter();
    let dir = TempDir::new().expect("tempdir");
    let config_path = dir.path().join("quaxar.cfg");
    let database_path = dir.path().join("sql");
    let node_db_path = dir.path().join("node-db");
    fs::write(
        &config_path,
        format!(
            r#"
[database_path]
{}

[node_db]
type = Memory
path = {}
"#,
            database_path.display(),
            node_db_path.display(),
        ),
    )
    .expect("config file");

    let config = load_basic_config_file(&config_path).expect("config should parse");
    let bootstrap = build_bootstrap_root(
        &config,
        &AppBootstrapOptions {
            config_path,
            standalone: false,
            start_valid: true,
            io_threads: 1,
            job_queue_threads: 1,
            start_type: StartUpType::Fresh,
            ..AppBootstrapOptions::default()
        },
    )
    .expect("bootstrap root should build");
    let root = bootstrap.root;
    let mut ledger = ledger::Ledger::from_ledger_seq_and_close_time(1_234, 5_678, false);
    ledger.set_immutable(true);
    let ledger = std::sync::Arc::new(ledger);

    promote_current_ledger(&root, &[], std::sync::Arc::clone(&ledger));

    assert_eq!(root.published_ledger_seq(), Some(1_234));
    assert_eq!(root.validated_ledger_seq(), Some(1_234));
    assert!(!root.need_network_ledger());
    assert_eq!(
        root.ledger_master_runtime()
            .expect("ledger master runtime")
            .ledger_master()
            .published_ledger()
            .as_ref()
            .map(|ledger| ledger.header().seq),
        Some(1_234)
    );
}

#[test]
fn path_size_bytes_counts_nested_store_directories() {
    // fjall spreads data over keyspace subdirectories and segment files; the
    // size helper must sum the whole tree.
    let dir = TempDir::new().expect("tempdir");
    let nodes = dir.path().join("keyspaces").join("nodes");
    let meta = dir.path().join("keyspaces").join("meta");
    fs::create_dir_all(&nodes).expect("nodes dir");
    fs::create_dir_all(&meta).expect("meta dir");
    fs::write(nodes.join("segment-0"), vec![0_u8; 128]).expect("nodes data");
    fs::write(meta.join("segment-0"), vec![0_u8; 256]).expect("meta data");

    assert_eq!(path_size_bytes(dir.path()), 384);
}

#[test]
fn select_target_seq_prefers_latest_shared_seq_during_bootstrap() {
    assert_eq!(select_target_seq(1, true, 160, None), 160);
}

#[test]
fn select_target_seq_keeps_post_bootstrap_progress_bounded_by_floor_and_ceiling() {
    assert_eq!(select_target_seq(150, true, 170, None), 151);
    assert_eq!(select_target_seq(150, false, 170, None), 151);
    assert_eq!(select_target_seq(170, true, 170, None), 0);
}

#[test]
fn select_target_seq_stays_on_next_sequential_ledger_even_when_peer_floor_is_higher() {
    assert_eq!(select_target_seq(17089668, true, 17090268, None), 17089669);
}

#[test]
fn cold_bootstrap_does_not_pin_persisted_validated_anchor() {
    let hash = Uint256::from_array([0x42; 32]);

    assert_eq!(
        cold_bootstrap_persisted_validated_target(0, Some((hash, 17264245))),
        None
    );
    assert_eq!(
        cold_bootstrap_persisted_validated_target(17264245, Some((hash, 17264245))),
        None
    );
    assert_eq!(
        cold_bootstrap_persisted_validated_target(0, Some((Uint256::default(), 17264245))),
        None
    );
}

#[test]
fn select_consensus_acquisition_target_prefers_latest_trusted_ledger_during_bootstrap() {
    let earliest = Uint256::from_array([1; 32]);
    let latest = Uint256::from_array([2; 32]);
    let targets = vec![(latest, 220), (earliest, 180)];

    assert_eq!(
        select_consensus_acquisition_target(1, &targets),
        Some((latest, 220))
    );
}

#[test]
fn select_consensus_acquisition_target_prefers_lowest_seq_when_already_near_tip() {
    let lower = Uint256::from_array([3; 32]);
    let higher = Uint256::from_array([4; 32]);
    let targets = vec![(higher, 204), (lower, 201)];

    assert_eq!(
        select_consensus_acquisition_target(200, &targets),
        Some((lower, 201))
    );
}

#[test]
fn select_consensus_acquisition_target_prefers_latest_seq_for_large_catchup_gaps() {
    let older = Uint256::from_array([5; 32]);
    let newer = Uint256::from_array([6; 32]);
    let targets = vec![(older, 260), (newer, 320)];

    assert_eq!(
        select_consensus_acquisition_target(200, &targets),
        Some((newer, 320))
    );
}

#[test]
fn hash_for_seq_from_reference_ledger_walks_back_from_completed_higher_ledger() {
    let config = ledger::LedgerConfig::default();
    let genesis = Ledger::create_genesis(false, &config, []).expect("genesis ledger");
    let mut history = vec![genesis];

    for close_time in 1..=20u32 {
        let mut next = Ledger::from_previous(
            history
                .last()
                .expect("history must contain previous ledger"),
            close_time,
        );
        next.update_skip_list().expect("skip list should update");
        history.push(next);
    }

    let latest = history.last().expect("latest ledger");
    let target = history[10].header().seq;
    let expected_hash = history[10].header().hash;

    assert_eq!(
        hash_for_seq_from_reference_ledger(latest, target),
        Some(expected_hash)
    );
}

#[test]
fn hash_for_seq_from_reference_ledger_returns_none_for_future_targets() {
    let ledger = Ledger::from_ledger_seq_and_close_time(88, 777, false);

    assert_eq!(hash_for_seq_from_reference_ledger(&ledger, 89), None);
}

#[test]
fn candidate_ledger_for_seq_boundary_rule() {
    assert_eq!(candidate_ledger_for_seq(104053598), 104053760);
    assert_eq!(candidate_ledger_for_seq(256), 256);
    assert_eq!(candidate_ledger_for_seq(257), 512);
}

#[test]
fn candidate_reference_hash_from_reference_ledger_uses_256_boundary_when_direct_lookup_fails() {
    let config = ledger::LedgerConfig::default();
    let genesis = Ledger::create_genesis(false, &config, []).expect("genesis ledger");
    let mut history = vec![genesis];

    for close_time in 1..=420u32 {
        let mut next = Ledger::from_previous(
            history
                .last()
                .expect("history must contain previous ledger"),
            close_time,
        );
        next.update_skip_list().expect("skip list should update");
        history.push(next);
    }

    let latest = history.last().expect("latest ledger");
    let target_seq = 10u32;
    let candidate_seq = candidate_ledger_for_seq(target_seq);
    let expected_hash = latest
        .hash_of_seq(candidate_seq, &ledger::NullLedgerJournal)
        .expect("candidate sequence hash should be available");

    assert_eq!(
        hash_for_seq_from_reference_ledger(latest, target_seq),
        None,
        "direct lookup should fail once the target is more than 256 ledgers behind and not on a 256 boundary"
    );
    assert_eq!(
        candidate_reference_hash_from_reference_ledger(latest, target_seq),
        Some((candidate_seq, expected_hash))
    );
}

#[test]
fn preferred_closed_ledger_hash_prefers_majority_peer_hash() {
    let ours = Uint256::from_array([1; 32]);
    let peer = Uint256::from_array([2; 32]);

    assert_eq!(
        preferred_closed_ledger_hash_from_hashes([peer, peer, ours], ours, true),
        Some(peer)
    );
}

#[test]
fn completed_ledger_promotion_check_accept_sequence_guard() {
    assert!(!should_attempt_completed_ledger_promotion(
        104055711, 104055713
    ));
    assert!(!should_attempt_completed_ledger_promotion(
        104055713, 104055713
    ));
    assert!(should_attempt_completed_ledger_promotion(
        104055714, 104055713
    ));
}

#[test]
fn completed_acquisition_acceptance_classifies_live_backfill_and_far_ahead_cases() {
    assert_eq!(
        classify_completed_ledger_acceptance(104056343, 104056344, false, false),
        CompletedLedgerAcceptance::HistoricalCached,
        "completed historical/backfill ledgers are cache-only like reference checkAccept"
    );
    assert_eq!(
        classify_completed_ledger_acceptance(104056727, 104056344, false, false),
        CompletedLedgerAcceptance::HeldForQuorum,
        "far-ahead post-bootstrap ledgers must not become validated without quorum"
    );
    assert_eq!(
        classify_completed_ledger_acceptance(104056727, 104056344, false, true),
        CompletedLedgerAcceptance::ValidatedAccepted,
        "a future candidate can promote only after the reference checkAccept gate passes"
    );
    assert_eq!(
        classify_completed_ledger_acceptance(104056727, 0, false, false),
        CompletedLedgerAcceptance::HeldForQuorum,
        "bootstrap is no longer a validationless peer-accept exception"
    );
    assert_eq!(
        classify_completed_ledger_acceptance(104056727, 0, true, false),
        CompletedLedgerAcceptance::HeldForQuorum,
        "skip-state ledgers also require the reference checkAccept gate"
    );
}

#[test]
fn publish_advance_classification_gap_rules() {
    assert_eq!(
        classify_publish_advance(104056727, None),
        LedgerPublishAdvance::FirstPublished,
        "reference publishes the first validated ledger directly"
    );
    assert_eq!(
        classify_publish_advance(104056727, Some(104056626)),
        LedgerPublishAdvance::GapTooLarge,
        "reference jumps directly when the validated-to-published gap exceeds 100"
    );
    assert_eq!(
        classify_publish_advance(104056727, Some(104056627)),
        LedgerPublishAdvance::Sequential,
        "a 100-ledger gap is still filled sequentially"
    );
    assert_eq!(
        classify_publish_advance(104056727, Some(104056727)),
        LedgerPublishAdvance::NothingToPublish
    );
}

#[test]
fn historical_fill_retries_publish_when_it_closes_validated_gap() {
    assert!(
        should_retry_publish_after_completed_history(104059398, Some(104059397), 104059455),
        "reference doAdvance retries when the next unpublished ledger becomes available"
    );
    assert!(
        !should_retry_publish_after_completed_history(104059397, Some(104059397), 104059455),
        "already-published history must not trigger another publish pass"
    );
    assert!(
        !should_retry_publish_after_completed_history(104059456, Some(104059397), 104059455),
        "history beyond the validated ledger cannot be published yet"
    );
}

#[test]
fn current_ledger_is_fresh_two_resolution_window() {
    assert!(current_ledger_is_fresh(159, 100, 30));
    assert!(!current_ledger_is_fresh(160, 100, 30));
}

#[test]
fn select_post_acquisition_operating_mode_promotes_to_tracking_before_full() {
    assert_eq!(
        select_post_acquisition_operating_mode(
            app::NetworkOpsOperatingMode::Syncing,
            false,
            false,
            false,
        ),
        app::NetworkOpsOperatingMode::Tracking
    );
    assert_eq!(
        select_post_acquisition_operating_mode(
            app::NetworkOpsOperatingMode::Connected,
            false,
            false,
            true,
        ),
        app::NetworkOpsOperatingMode::Full
    );
}

#[test]
fn select_post_acquisition_operating_mode_blocks_full_on_ledger_change_or_staleness() {
    assert_eq!(
        select_post_acquisition_operating_mode(
            app::NetworkOpsOperatingMode::Connected,
            false,
            true,
            true,
        ),
        app::NetworkOpsOperatingMode::Connected
    );
    assert_eq!(
        select_post_acquisition_operating_mode(
            app::NetworkOpsOperatingMode::Connected,
            false,
            false,
            false,
        ),
        app::NetworkOpsOperatingMode::Tracking
    );
    assert_eq!(
        select_post_acquisition_operating_mode(
            app::NetworkOpsOperatingMode::Connected,
            true,
            false,
            true,
        ),
        app::NetworkOpsOperatingMode::Connected
    );
}

#[test]
fn select_post_acquisition_operating_mode_blocks_tracking_when_peers_disagree() {
    assert_eq!(
        select_post_acquisition_operating_mode(
            app::NetworkOpsOperatingMode::Syncing,
            false,
            true,
            true,
        ),
        app::NetworkOpsOperatingMode::Syncing
    );
}

#[test]
fn preferred_closed_ledger_hash_prefers_trusted_validations_over_peer_majority() {
    let our_closed = Uint256::from_u64(11);
    let prev_closed = Uint256::from_u64(10);
    let peer_majority = Uint256::from_u64(99);
    let trusted = Uint256::from_u64(42);

    assert_eq!(
        preferred_closed_ledger_hash(
            Some((150, trusted)),
            120,
            [peer_majority, peer_majority, our_closed],
            our_closed,
            prev_closed,
            true,
        ),
        trusted
    );
}

#[test]
fn preferred_closed_ledger_hash_keeps_our_lcl_when_trusted_preference_is_too_old() {
    let our_closed = Uint256::from_u64(11);
    let prev_closed = Uint256::from_u64(10);
    let stale_trusted = Uint256::from_u64(42);

    assert_eq!(
        preferred_closed_ledger_hash(
            Some((80, stale_trusted)),
            120,
            [our_closed],
            our_closed,
            prev_closed,
            true,
        ),
        our_closed
    );
}

#[test]
fn preferred_closed_ledger_hash_wont_switch_to_our_previous_lcl() {
    let our_closed = Uint256::from_u64(11);
    let prev_closed = Uint256::from_u64(10);

    assert_eq!(
        preferred_closed_ledger_hash(
            None,
            0,
            [prev_closed, prev_closed, prev_closed],
            our_closed,
            prev_closed,
            true,
        ),
        our_closed
    );
}

#[test]
fn remember_known_endpoint_keeps_lowest_hops_and_refreshes_timestamp() {
    let mut known = std::collections::HashMap::new();
    let endpoint = "127.0.0.1:51235".parse().expect("endpoint");
    let first_seen = Instant::now();
    let refreshed = first_seen + Duration::from_secs(5);

    remember_known_endpoint(&mut known, endpoint, 3, first_seen);
    remember_known_endpoint(&mut known, endpoint, 5, refreshed);

    let entry = known.get(&endpoint).expect("known endpoint");
    assert_eq!(entry.hops, 3);
    assert_eq!(entry.last_seen, refreshed);
}

#[test]
fn prune_known_endpoints_expires_stale_entries_livecache() {
    let fresh_endpoint = "127.0.0.1:51235".parse().expect("fresh endpoint");
    let stale_endpoint = "127.0.0.2:51235".parse().expect("stale endpoint");
    let now = Instant::now();
    let mut known = std::collections::HashMap::new();

    remember_known_endpoint(&mut known, fresh_endpoint, 1, now - Duration::from_secs(10));
    remember_known_endpoint(&mut known, stale_endpoint, 2, now - Duration::from_secs(31));

    prune_known_endpoints(&mut known, now);

    assert!(known.contains_key(&fresh_endpoint));
    assert!(!known.contains_key(&stale_endpoint));
}

#[test]
fn build_endpoint_broadcast_limits_entries_and_includes_self_once() {
    let now = Instant::now();
    let mut known = std::collections::HashMap::new();
    for index in 0..20u16 {
        let endpoint = format!("127.0.0.{}:{}", index + 1, 52000 + index)
            .parse()
            .expect("endpoint");
        remember_known_endpoint(
            &mut known,
            endpoint,
            1 + (index as u32 % PEERFINDER_MAX_HOPS),
            now + Duration::from_secs(index as u64),
        );
    }

    let secret = SecretKey::from_bytes([21u8; 32]);
    let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
    let peer = PeerImp::new(
        21,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51235),
        public,
        "peer-21",
    );
    let peer_dyn: Arc<dyn Peer> = peer.clone();

    let broadcast = build_endpoint_broadcast(Some(51235), &known, &peer_dyn, now);
    assert_eq!(broadcast.len(), PEERFINDER_NUMBER_OF_ENDPOINTS);
    assert_eq!(broadcast[0].hops, 0);
    assert_eq!(broadcast[0].endpoint, "[::]:51235");
    assert!(broadcast.iter().skip(1).all(|endpoint| endpoint.hops > 0));
}

#[test]
fn build_endpoint_broadcast_filters_recent_entries_and_remote_ip_per_peer() {
    let now = Instant::now();
    let mut known = std::collections::HashMap::new();
    let secret = SecretKey::from_bytes([22u8; 32]);
    let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
    let peer = PeerImp::new(
        22,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 51235),
        public,
        "peer-22",
    );
    let peer_dyn: Arc<dyn Peer> = peer.clone();

    let remote_ip_endpoint = "10.0.0.2:51236".parse().expect("peer endpoint");
    let repeated_endpoint = "10.0.0.3:51235".parse().expect("recent endpoint");
    let duplicate_ip_endpoint = "10.0.0.3:51236".parse().expect("same ip endpoint");

    remember_known_endpoint(&mut known, remote_ip_endpoint, 1, now);
    remember_known_endpoint(
        &mut known,
        repeated_endpoint,
        1,
        now + Duration::from_secs(1),
    );
    remember_known_endpoint(
        &mut known,
        duplicate_ip_endpoint,
        1,
        now + Duration::from_secs(2),
    );
    peer.remember_recent_endpoint(repeated_endpoint, 1, now, Duration::from_secs(30));

    let broadcast = build_endpoint_broadcast(Some(51235), &known, &peer_dyn, now);
    assert!(
        !broadcast
            .iter()
            .any(|endpoint| endpoint.endpoint == remote_ip_endpoint.to_string())
    );
    assert!(
        !broadcast
            .iter()
            .any(|endpoint| endpoint.endpoint == repeated_endpoint.to_string())
    );
    assert_eq!(
        broadcast
            .iter()
            .filter(|endpoint| endpoint.endpoint.starts_with("10.0.0.3:"))
            .count(),
        1
    );
}

#[test]
fn select_autoconnect_endpoints_prefers_low_hops_unique_ips_and_caps_attempts() {
    let now = Instant::now();
    let mut known = std::collections::HashMap::new();
    let already_connected: std::collections::HashSet<std::net::IpAddr> =
        ["127.0.0.1".parse().expect("connected ip")]
            .into_iter()
            .collect();

    remember_known_endpoint(
        &mut known,
        "127.0.0.1:51235".parse().expect("existing peer"),
        1,
        now,
    );
    remember_known_endpoint(
        &mut known,
        "127.0.0.2:51235".parse().expect("candidate 1"),
        2,
        now + Duration::from_secs(1),
    );
    remember_known_endpoint(
        &mut known,
        "127.0.0.2:51236".parse().expect("same ip duplicate"),
        1,
        now + Duration::from_secs(2),
    );
    remember_known_endpoint(
        &mut known,
        "127.0.0.3:51235".parse().expect("higher-hop candidate"),
        3,
        now + Duration::from_secs(3),
    );
    remember_known_endpoint(
        &mut known,
        "127.0.0.4:51235".parse().expect("too many hops"),
        PEERFINDER_MAX_HOPS + 1,
        now + Duration::from_secs(4),
    );

    for index in 5..13u16 {
        let endpoint = format!("127.0.1.{}:{}", index, 52000 + index)
            .parse()
            .expect("bulk candidate");
        remember_known_endpoint(
            &mut known,
            endpoint,
            1,
            now + Duration::from_secs(index as u64),
        );
    }

    let selected = select_autoconnect_endpoints(&already_connected, &known, &HashMap::new(), now);
    assert!(
        !selected
            .iter()
            .any(|endpoint| endpoint.ip().to_string() == "127.0.0.1")
    );
    assert!(
        selected
            .iter()
            .any(|endpoint| endpoint.ip().to_string() == "127.0.0.3")
    );
    assert!(
        !selected
            .iter()
            .any(|endpoint| endpoint.ip().to_string() == "127.0.0.4")
    );
    assert_eq!(
        selected
            .iter()
            .filter(|endpoint| endpoint.ip().to_string() == "127.0.0.2")
            .count(),
        1
    );
    assert!(selected.len() <= PEERFINDER_MAX_CONNECT_ATTEMPTS);
}

#[test]
fn select_autoconnect_endpoints_skips_recent_attempted_ips_squelch() {
    let now = Instant::now();
    let mut known = std::collections::HashMap::new();
    let first = "10.0.0.10:51235".parse().expect("first");
    let second = "10.0.0.11:51235".parse().expect("second");
    remember_known_endpoint(&mut known, first, 1, now);
    remember_known_endpoint(&mut known, second, 1, now);
    let recent_attempts = HashMap::from([(first.ip(), now + PEERFINDER_RECENT_ATTEMPT_DURATION)]);

    let selected = select_autoconnect_endpoints(
        &std::collections::HashSet::new(),
        &known,
        &recent_attempts,
        now,
    );

    assert_eq!(selected, vec![second]);
}

#[test]
fn select_autoconnect_endpoints_normalizes_ipv4_mapped_addresses() {
    let now = Instant::now();
    let mut known = std::collections::HashMap::new();
    let mapped: std::net::SocketAddr = "[::ffff:10.0.0.10]:51235".parse().expect("mapped");
    let v4: std::net::SocketAddr = "10.0.0.10:51236".parse().expect("v4");
    remember_known_endpoint(&mut known, mapped, 1, now);
    remember_known_endpoint(&mut known, v4, 1, now + Duration::from_secs(1));

    let selected = select_autoconnect_endpoints(
        &std::collections::HashSet::from([peerfinder_canonical_ip(mapped.ip())]),
        &known,
        &HashMap::new(),
        now,
    );

    assert!(selected.is_empty());
}

#[test]
fn select_bootcache_endpoints_uses_redirects_without_rebroadcasting_live_hops() {
    let now = Instant::now();
    let connected = std::collections::HashSet::from(["10.0.0.1".parse().expect("connected")]);
    let first: std::net::SocketAddr = "10.0.0.1:51235".parse().expect("already connected");
    let second: std::net::SocketAddr = "10.0.0.2:51235".parse().expect("candidate");
    let duplicate_ip: std::net::SocketAddr = "10.0.0.2:51236".parse().expect("duplicate ip");
    let squelched: std::net::SocketAddr = "10.0.0.3:51235".parse().expect("squelched");
    let bootcache = std::collections::BTreeMap::from([
        (first, 0),
        (second, 2),
        (duplicate_ip, 5),
        (squelched, 3),
    ]);
    let recent_attempts =
        HashMap::from([(squelched.ip(), now + PEERFINDER_RECENT_ATTEMPT_DURATION)]);

    let selected = select_bootcache_endpoints(&connected, &bootcache, &recent_attempts, now);

    assert_eq!(selected, vec![duplicate_ip]);
}

#[test]
fn prune_recent_connect_attempts_expires_cpp_squelch_window() {
    let now = Instant::now();
    let stale_ip = "10.0.0.10".parse().expect("stale");
    let fresh_ip = "10.0.0.11".parse().expect("fresh");
    let mut attempts = HashMap::from([
        (stale_ip, now - Duration::from_secs(1)),
        (fresh_ip, now + Duration::from_secs(1)),
    ]);

    prune_recent_connect_attempts(&mut attempts, now);

    assert!(!attempts.contains_key(&stale_ip));
    assert!(attempts.contains_key(&fresh_ip));
}

#[test]
fn peerfinder_outbound_target_percent_and_minimum_shape() {
    assert_eq!(peerfinder_outbound_target(21, true), 10);
    assert_eq!(peerfinder_outbound_target(64, true), 10);
    assert_eq!(peerfinder_outbound_target(100, true), 15);
    assert_eq!(peerfinder_outbound_target(8, true), 8);
    assert_eq!(peerfinder_outbound_target(21, false), 21);
}
