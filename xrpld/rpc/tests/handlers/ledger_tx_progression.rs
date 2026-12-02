//! Tests for the ledger tx progression RPC handler.

use app::{ApplicationRoot, ApplicationRootOptions};
use ledger::{Ledger, LedgerConfig};
use protocol::JsonValue;
use rpc::state::context::JsonContextHeaders;
use rpc::{
    ApplicationServerInfo, RpcLoadType, RpcRequestContext, SubmitSource, do_ledger_current,
    do_submit,
};
use std::collections::BTreeMap;
use std::sync::Arc;

#[test]
fn tx_submission_minimal_shell_refuses_false_positive_success() {
    let mut options = ApplicationRootOptions::default();
    options.standalone = true;
    let app = ApplicationRoot::with_options(options).expect("root shell should build");
    let server_info_source = ApplicationServerInfo::new(&app);
    let parent = Arc::new(
        Ledger::create_genesis(false, &LedgerConfig::default(), std::iter::empty())
            .expect("genesis ledger should build"),
    );
    app.on_closed_ledger(Arc::clone(&parent));
    let _ = app.open_ledger().modify(|view| {
        *view = app::AppOpenLedgerView::with_parent_hash(2, 10, *parent.header().hash.as_uint256());
        true
    });

    // Initial state
    let _initial_current_json = do_ledger_current(&server_info_source);

    // Provide a valid (but essentially dummy) hex blob
    let hex_tx = "12000022800000002400000000201B0000000061400000000000000A68400000000000000A732102DEBDDA756DDE6BAA563DE2BE7B114388BE701550E82DCD4B1E91BAEB2F3F03078114620DA8FA847A574B263914BC18DDB697BB3A899C";

    let params = protocol::json!({
        "tx_blob": hex_tx
    });

    let submit_context = RpcRequestContext {
        params: &params,
        env: &SubmitSource,
        runtime: &app,
        role: rpc::Role::User,
        api_version: 1,
        headers: JsonContextHeaders::default(),
        request_headers: BTreeMap::new(),
        unlimited: false,
        remote_ip: None,
        load_type: RpcLoadType::Reference,
    };

    let result = do_submit(&submit_context);
    let result = result.expect("submit should return an rpc payload");
    let JsonValue::Object(result) = result else {
        panic!("submit result should be an object");
    };
    // rippled doSubmit: STTx construction throws for a Payment without its
    // required Destination, giving invalidTransaction with e.what().
    assert_eq!(
        result.get("error"),
        Some(&JsonValue::String("invalidTransaction".to_owned()))
    );
    assert_eq!(
        result.get("error_exception"),
        Some(&JsonValue::String(
            "Field 'Destination' is required but missing.".to_owned()
        ))
    );
    assert!(!result.contains_key("engine_result"));

    // Accept standalone ledger
    app.accept_standalone_ledger().unwrap();

    // Verify it made it into the closed ledger state, i.e by checking transaction lookups
    // We already have `tx_reads_committed_live_transactions_from_application_server_info` which verifies tx query parity
    // This completes the pipeline.
}

/// rippled's standalone `submit` leaves the transaction in the open ledger;
/// only `ledger_accept` closes it. Closing after every submit kept the open
/// ledger near empty, so fee escalation could never start in standalone.
#[test]
fn standalone_submit_does_not_close_the_ledger() {
    let mut options = ApplicationRootOptions::default();
    options.standalone = true;
    let mut app = ApplicationRoot::with_options(options).expect("root shell should build");
    let _ = app.attach_default_network_ops_validation_runtime();
    let _ = app.attach_default_network_ops_runtime();
    let server_info_source = ApplicationServerInfo::new(&app);
    let parent = Arc::new(
        Ledger::create_genesis(false, &LedgerConfig::default(), std::iter::empty())
            .expect("genesis ledger should build"),
    );
    app.on_closed_ledger(Arc::clone(&parent));
    let _ = app.open_ledger().modify(|view| {
        *view = app::AppOpenLedgerView::with_parent_hash(2, 10, *parent.header().hash.as_uint256());
        true
    });
    let current_before = do_ledger_current(&server_info_source);

    let params = protocol::json!({
        "secret": "snoPBrXtMeMyMHUVTgbuqAfg1SUTb",
        "tx_json": {
            "TransactionType": "Payment",
            "Account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "Destination": "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY",
            "Amount": "100000000",
            "Fee": "10"
        }
    });
    let submit_context = RpcRequestContext {
        params: &params,
        env: &SubmitSource,
        runtime: &app,
        role: rpc::Role::Admin,
        api_version: 1,
        headers: JsonContextHeaders::default(),
        request_headers: BTreeMap::new(),
        unlimited: true,
        remote_ip: None,
        load_type: RpcLoadType::Reference,
    };
    let result = do_submit(&submit_context).expect("submit should return an rpc payload");
    let JsonValue::Object(result) = result else {
        panic!("submit result should be an object");
    };
    assert_eq!(
        result.get("engine_result"),
        Some(&JsonValue::String("tesSUCCESS".to_owned())),
        "{result:?}"
    );
    assert_eq!(
        do_ledger_current(&server_info_source),
        current_before,
        "submit must not close the standalone ledger"
    );
}

/// rippled `NetworkOPsImp::getServerInfo` reads
/// `TxQ::getMetrics(*openLedger().current())` on every call, so
/// `load_factor` and `load_factor_fee_escalation` rise as soon as the open
/// ledger holds more transactions than expected. quaxar read a report taken
/// at the last close, which still showed no escalation.
#[test]
fn server_info_reports_live_fee_escalation() {
    let mut options = ApplicationRootOptions::default();
    options.standalone = true;
    let mut app = ApplicationRoot::with_options(options).expect("root shell should build");
    let _ = app.attach_default_network_ops_validation_runtime();
    let _ = app.attach_default_network_ops_runtime();
    app.tx_q().set_standalone(true);
    app.tx_q().reconfigure_setup(tx::TxQSetup {
        minimum_txn_in_ledger_standalone: 1,
        ..tx::TxQSetup::default()
    });
    let parent = Arc::new(
        Ledger::create_genesis(false, &LedgerConfig::default(), std::iter::empty())
            .expect("genesis ledger should build"),
    );
    app.on_closed_ledger(Arc::clone(&parent));
    let _ = app.open_ledger().modify(|view| {
        *view = app::AppOpenLedgerView::with_parent_hash(2, 10, *parent.header().hash.as_uint256());
        true
    });
    app.set_status_rpc_queue_report(Some(app.tx_q_rpc_report()));

    for _ in 0..3 {
        let params = protocol::json!({
            "secret": "snoPBrXtMeMyMHUVTgbuqAfg1SUTb",
            "fee_mult_max": 100000,
            "tx_json": {
                "TransactionType": "Payment",
                "Account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
                "Destination": "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY",
                "Amount": "100000000",
                "Fee": "10000000"
            }
        });
        let submit_context = RpcRequestContext {
            params: &params,
            env: &SubmitSource,
            runtime: &app,
            role: rpc::Role::Admin,
            api_version: 1,
            headers: JsonContextHeaders::default(),
            request_headers: BTreeMap::new(),
            unlimited: true,
            remote_ip: None,
            load_type: RpcLoadType::Reference,
        };
        let result = do_submit(&submit_context).expect("submit should return an rpc payload");
        let JsonValue::Object(result) = result else {
            panic!("submit result should be an object");
        };
        assert_eq!(
            result.get("engine_result"),
            Some(&JsonValue::String("tesSUCCESS".to_owned())),
            "{result:?}"
        );
    }

    let source = ApplicationServerInfo::new(&app);
    let params = protocol::json!({});
    let context = rpc::JsonContext {
        params: &params,
        env: &source,
        role: rpc::RpcRole::Admin,
        api_version: 1,
        headers: JsonContextHeaders::default(),
        unlimited: true,
    };
    let result = rpc::do_server_info(&context);
    let JsonValue::Object(result) = result else {
        panic!("server_info result should be an object");
    };
    let Some(JsonValue::Object(info)) = result.get("info") else {
        panic!("server_info must have info");
    };
    // Three transactions against an expected size of one: the open ledger
    // level is 128000 * 3^2 / 1^2 = 1152000, i.e. 4500 times the reference.
    assert_eq!(
        info.get("load_factor_fee_escalation"),
        Some(&JsonValue::Raw(protocol::RawJson::from_trusted("4500"))),
        "{info:?}"
    );
    assert_eq!(
        info.get("load_factor"),
        Some(&JsonValue::Raw(protocol::RawJson::from_trusted("4500"))),
        "{info:?}"
    );
}
