use super::*;

const ACCOUNT: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
const PEER: &str = "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe";
const HASH: &str = "4BC50C9B0D8515D3EAAE1E74B29A95804346C491EE1A95BF25E4AAB854A6A652";

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn request(values: &[&str]) -> BTreeMap<String, JsonValue> {
    match rpc_cmd_to_json(&args(values), 1).expect("request") {
        JsonValue::Object(object) => object,
        other => panic!("expected object, got {other:?}"),
    }
}

fn error(values: &[&str]) -> RpcErrorCode {
    rpc_cmd_to_json(&args(values), 1)
        .expect_err("error")
        .error_code()
        .expect("error code")
}

fn s(value: &str) -> JsonValue {
    JsonValue::String(value.to_owned())
}

#[test]
fn command_table_is_sorted_for_binary_search() {
    assert!(
        RPC_CLI_COMMANDS
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0)
    );
    assert!(is_rpc_cli_command("account_info"));
    assert!(is_rpc_cli_command("server_info"));
    assert!(!is_rpc_cli_command("status"));
}

#[test]
fn account_tx_with_few_arguments_does_not_panic() {
    // Regression: `&args[5..]` panicked for fewer than five arguments.
    let one = request(&["account_tx", ACCOUNT]);
    assert_eq!(one["account"], s(ACCOUNT));
    assert!(!one.contains_key("ledger_index_min"));

    let two = request(&["account_tx", ACCOUNT, "validated"]);
    assert_eq!(two["ledger_index"], s("validated"));

    let range = request(&["account_tx", ACCOUNT, "-1", "-1", "10"]);
    assert_eq!(range["ledger_index_min"], JsonValue::Signed(-1));
    assert_eq!(range["ledger_index_max"], JsonValue::Signed(-1));
    assert_eq!(range["limit"], JsonValue::Signed(10));
}

#[test]
fn account_tx_trailing_flags_and_range_checks_match_rippled() {
    let flags = request(&["account_tx", ACCOUNT, "1", "100", "binary", "descending"]);
    assert_eq!(flags["binary"], JsonValue::Bool(true));
    assert_eq!(flags["descending"], JsonValue::Bool(true));
    assert_eq!(flags["ledger_index_min"], JsonValue::Signed(1));
    assert_eq!(flags["ledger_index_max"], JsonValue::Signed(100));
    assert_eq!(
        error(&["account_tx", ACCOUNT, "100", "1"]),
        RpcErrorCode::LedgerIndexesInvalid
    );
    assert_eq!(
        error(&["account_tx", "notanaccount"]),
        RpcErrorCode::ActMalformed
    );
    assert_eq!(
        error(&["account_tx", ACCOUNT, "a", "b"]),
        RpcErrorCode::Internal
    );
}

#[test]
fn parameter_count_limits_are_bad_syntax() {
    assert_eq!(error(&["account_info"]), RpcErrorCode::BadSyntax);
    assert_eq!(error(&["ping", "extra"]), RpcErrorCode::BadSyntax);
    assert_eq!(error(&["book_offers", "XRP"]), RpcErrorCode::BadSyntax);
    assert_eq!(error(&[]), RpcErrorCode::BadSyntax);
}

#[test]
fn account_items_use_ledger_only_with_two_params() {
    let info = request(&["account_info", ACCOUNT, "validated"]);
    assert_eq!(info["account"], s(ACCOUNT));
    assert_eq!(info["ledger_index"], s("validated"));
    assert_eq!(info["api_version"], JsonValue::Unsigned(1));
    let numbered = request(&["account_objects", ACCOUNT, "123"]);
    assert_eq!(numbered["ledger_index"], JsonValue::Unsigned(123));
    let hashed = request(&["account_offers", ACCOUNT, HASH]);
    assert_eq!(hashed["ledger_hash"], s(HASH));
    let ignored = request(&["account_nfts", ACCOUNT, "validated", "5"]);
    assert!(!ignored.contains_key("ledger_index"));
}

#[test]
fn account_lines_and_channels_take_a_peer_then_a_ledger() {
    let lines = request(&["account_lines", ACCOUNT, PEER, "current"]);
    assert_eq!(lines["peer"], s(PEER));
    assert_eq!(lines["ledger_index"], s("current"));
    let channels = request(&["account_channels", ACCOUNT, "", "5"]);
    assert!(!channels.contains_key("destination_account"));
    assert_eq!(channels["ledger_index"], JsonValue::Unsigned(5));
    assert_eq!(
        error(&["account_lines", ACCOUNT, "bad"]),
        RpcErrorCode::ActMalformed
    );
}

#[test]
fn book_offers_parses_currency_issuer_pairs() {
    let book = request(&[
        "book_offers",
        "XRP",
        &format!("USD/{PEER}"),
        ACCOUNT,
        "validated",
        "5",
    ]);
    let JsonValue::Object(pays) = &book["taker_pays"] else {
        panic!("pays")
    };
    assert_eq!(pays["currency"], s("XRP"));
    assert!(!pays.contains_key("issuer"));
    let JsonValue::Object(gets) = &book["taker_gets"] else {
        panic!("gets")
    };
    assert_eq!(gets["currency"], s("USD"));
    assert_eq!(gets["issuer"], s(PEER));
    assert_eq!(book["issuer"], s(ACCOUNT));
    assert_eq!(book["limit"], JsonValue::Signed(5));
    assert_eq!(
        error(&["book_offers", "TOOLONG", "XRP"]),
        RpcErrorCode::InvalidParams
    );
}

#[test]
fn ledger_and_ledger_id_selectors() {
    let full = request(&["ledger", "validated", "tx"]);
    assert_eq!(full["ledger_index"], s("validated"));
    assert_eq!(full["transactions"], JsonValue::Bool(true));
    assert_eq!(full["expand"], JsonValue::Bool(true));
    let header = request(&["ledger_header", "42"]);
    assert_eq!(header["ledger_index"], JsonValue::Unsigned(42));
    let entry = request(&["ledger_entry", HASH, "closed"]);
    assert_eq!(entry["index"], s(HASH));
    assert_eq!(entry["ledger_index"], s("closed"));
}

#[test]
fn feature_vote_words_map_to_vetoed() {
    let reject = request(&["feature", "AMM", "reject"]);
    assert_eq!(reject["feature"], s("AMM"));
    assert_eq!(reject["vetoed"], JsonValue::Bool(true));
    let accept = request(&["feature", "AMM", "Accept"]);
    assert_eq!(accept["vetoed"], JsonValue::Bool(false));
    assert_eq!(
        error(&["feature", "AMM", "maybe"]),
        RpcErrorCode::InvalidParams
    );
}

#[test]
fn sign_submit_and_tx_shapes() {
    let blob = request(&["submit", "1200"]);
    assert_eq!(blob["tx_blob"], s("1200"));
    let sign = request(&[
        "sign",
        "sSecret",
        r#"{"TransactionType":"Payment"}"#,
        "offline",
    ]);
    assert_eq!(sign["secret"], s("sSecret"));
    assert_eq!(sign["offline"], JsonValue::Bool(true));
    assert!(matches!(sign["tx_json"], JsonValue::Object(_)));
    assert_eq!(
        error(&["sign", "sSecret", "not json"]),
        RpcErrorCode::InvalidParams
    );

    let tx = request(&["tx", HASH, "binary"]);
    assert_eq!(tx["transaction"], s(HASH));
    assert_eq!(tx["binary"], JsonValue::Bool(true));
    let ranged = request(&["tx", HASH, "1", "10"]);
    assert_eq!(ranged["min_ledger"], s("1"));
    assert_eq!(ranged["max_ledger"], s("10"));
    let ctid = request(&["tx", "C000000100020003"]);
    assert_eq!(ctid["ctid"], s("C000000100020003"));
}

#[test]
fn small_admin_commands() {
    assert_eq!(
        request(&["can_delete", "123"])["can_delete"],
        JsonValue::Unsigned(123)
    );
    assert_eq!(request(&["can_delete", "never"])["can_delete"], s("never"));
    let connect = request(&["connect", "1.2.3.4:51235"]);
    assert_eq!(connect["ip"], s("1.2.3.4"));
    assert_eq!(connect["port"], JsonValue::Unsigned(51235));
    let level = request(&["log_level", "Peer", "debug"]);
    assert_eq!(level["partition"], s("Peer"));
    assert_eq!(level["severity"], s("debug"));
    assert_eq!(
        request(&["fetch_info", "clear"])["clear"],
        JsonValue::Bool(true)
    );
    assert_eq!(
        request(&["get_counts", "10"])["min_count"],
        JsonValue::Unsigned(10)
    );
    assert_eq!(
        request(&["server_info", "counters"])["counters"],
        JsonValue::Bool(true)
    );
    assert_eq!(
        request(&["wallet_propose", "masterpassphrase"])["passphrase"],
        s("masterpassphrase")
    );
    let reservation = request(&[
        "peer_reservations_add",
        "n9KorY8QtTdRx7TVDpwnG9NvyxsDwHUKUEeDLY3AkiGncVaSXZi5",
        "mine",
    ]);
    assert_eq!(reservation["description"], s("mine"));
    assert_eq!(
        error(&["manifest", "nonsense"]),
        RpcErrorCode::PublicMalformed
    );
    assert_eq!(error(&["subscribe"]), RpcErrorCode::NoEvents);
}

#[test]
fn gateway_balances_and_deposit_authorized() {
    let gateway = request(&["gateway_balances", "validated", ACCOUNT, PEER]);
    assert_eq!(gateway["ledger_index"], s("validated"));
    assert_eq!(gateway["account"], s(ACCOUNT));
    assert_eq!(gateway["hotwallet"], JsonValue::Array(vec![s(PEER)]));
    assert_eq!(
        error(&["gateway_balances", "validated"]),
        RpcErrorCode::InvalidParams
    );
    let deposit = request(&["deposit_authorized", ACCOUNT, PEER, "validated", HASH]);
    assert_eq!(deposit["source_account"], s(ACCOUNT));
    assert_eq!(deposit["destination_account"], s(PEER));
    assert_eq!(deposit["credentials"], JsonValue::Array(vec![s(HASH)]));
}

#[test]
fn unknown_and_as_is_commands_pass_params_through() {
    let amm = request(&["amm_info", "a", "b"]);
    assert_eq!(amm["params"], JsonValue::Array(vec![s("a"), s("b")]));
    let unknown = request(&["ledger_data"]);
    assert!(!unknown.contains_key("params"));
    let json = request(&["json", "ledger_closed", "{}"]);
    assert_eq!(json["method"], s("ledger_closed"));
}
