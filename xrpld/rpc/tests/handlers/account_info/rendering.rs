//! Account info rendering tests.

use protocol::getAccountRootFlags;

use super::*;

#[test]
fn account_info_renders_account_data_flags_and_v1_signer_lists() {
    let ledger = closed_ledger();
    let account = sample_account(0x22);
    let signer = sample_account(0x33);

    let mut source = FakeSource {
        ledger: Some(ledger),
        token_escrow_enabled: true,
        ..Default::default()
    };
    source.account_roots.insert(
        account,
        make_account_root(
            account,
            lsfDefaultRipple
                | lsfDisallowIncomingCheck
                | lsfDisallowIncomingTrustline
                | lsfAllowTrustLineClawback
                | lsfAllowTrustLineLocking,
            Some([
                0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99,
                0xAA, 0xBB,
            ]),
        ),
    );
    source
        .signer_lists
        .insert(account, make_signer_list(account, signer));

    let result = do_account_info(
        &AccountInfoRequest {
            params: &object([
                ("account", JsonValue::String(to_base58(account))),
                ("signer_lists", JsonValue::Bool(true)),
            ]),
            api_version: 1,
            role: Role::Admin,
        },
        &source,
    );
    let JsonValue::Object(result) = result else {
        panic!("result must be an object");
    };

    let JsonValue::Object(account_data) = result
        .get("account_data")
        .expect("account_data should exist")
    else {
        panic!("account_data must be an object");
    };
    assert_eq!(
        account_data.get("urlgravatar"),
        Some(&JsonValue::String(
            "https://www.gravatar.com/avatar/deadbeefcafebabe445566778899aabb".to_owned()
        ))
    );
    assert!(matches!(
        account_data.get("signer_lists"),
        Some(JsonValue::Array(values)) if values.len() == 1
    ));

    let JsonValue::Object(account_flags) = result
        .get("account_flags")
        .expect("account_flags should exist")
    else {
        panic!("account_flags must be an object");
    };
    assert_eq!(
        account_flags.get("defaultRipple"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        account_flags.get("disallowIncomingCheck"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        account_flags.get("allowTrustLineClawback"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        account_flags.get("allowTrustLineLocking"),
        Some(&JsonValue::Bool(true))
    );
}

#[test]
fn account_info_moves_signer_lists_to_top_level_for_v2() {
    let ledger = closed_ledger();
    let account = sample_account(0x44);
    let signer = sample_account(0x45);

    let mut source = FakeSource {
        ledger: Some(ledger),
        ..Default::default()
    };
    source
        .account_roots
        .insert(account, make_account_root(account, 0, None));
    source
        .signer_lists
        .insert(account, make_signer_list(account, signer));

    let result = do_account_info(
        &AccountInfoRequest {
            params: &object([
                ("account", JsonValue::String(to_base58(account))),
                ("signer_lists", JsonValue::Bool(true)),
            ]),
            api_version: 2,
            role: Role::Admin,
        },
        &source,
    );
    let JsonValue::Object(result) = result else {
        panic!("result must be an object");
    };

    assert!(matches!(
        result.get("signer_lists"),
        Some(JsonValue::Array(values)) if values.len() == 1
    ));
    let JsonValue::Object(account_data) = result
        .get("account_data")
        .expect("account_data should exist")
    else {
        panic!("account_data must be an object");
    };
    assert!(!account_data.contains_key("signer_lists"));
}

#[test]
fn account_info_rejects_non_bool_signer_lists_in_v2() {
    let ledger = closed_ledger();
    let account = sample_account(0x55);

    let mut source = FakeSource {
        ledger: Some(ledger),
        ..Default::default()
    };
    source
        .account_roots
        .insert(account, make_account_root(account, 0, None));

    let result = do_account_info(
        &AccountInfoRequest {
            params: &object([
                ("account", JsonValue::String(to_base58(account))),
                ("signer_lists", JsonValue::String("yes".to_owned())),
            ]),
            api_version: 2,
            role: Role::Admin,
        },
        &source,
    );
    let JsonValue::Object(result) = result else {
        panic!("result must be an object");
    };
    assert_eq!(
        result.get("error"),
        Some(&JsonValue::String("invalidParams".to_owned()))
    );
    // rippled sets the account root before this check (#8573).
    assert!(result.contains_key("account_data"));
    assert!(result.contains_key("account_flags"));
    assert!(!result.contains_key("signer_lists"));
}

/// rippled #8573: `queue` is read as a bool (a non-empty string is true), and
/// the queue can't be requested from a closed ledger.
#[test]
fn account_info_queue_string_on_closed_ledger_is_invalid_params() {
    let account = sample_account(0x56);
    let mut source = FakeSource {
        ledger: Some(closed_ledger()),
        ..Default::default()
    };
    source
        .account_roots
        .insert(account, make_account_root(account, 0, None));
    let JsonValue::Object(result) = do_account_info(
        &AccountInfoRequest {
            params: &object([
                ("account", JsonValue::String(to_base58(account))),
                ("queue", JsonValue::String("false".to_owned())),
            ]),
            api_version: 2,
            role: Role::Admin,
        },
        &source,
    ) else {
        panic!("result must be an object");
    };
    assert_eq!(
        result.get("error"),
        Some(&JsonValue::String("invalidParams".to_owned()))
    );
    assert_eq!(
        result.get("error_message"),
        Some(&JsonValue::String("Invalid parameters.".to_owned()))
    );
    assert!(result.contains_key("ledger_index"));
    assert!(!result.contains_key("account_data"));
}

/// rippled #8561/#8573: an invalid ledger selector is reported before a
/// missing or malformed account.
#[test]
fn account_info_reports_invalid_ledger_before_account() {
    let source = FakeSource {
        ledger: Some(closed_ledger()),
        ..Default::default()
    };
    for params in [
        object([("ledger_hash", JsonValue::Unsigned(1))]),
        object([
            ("account", JsonValue::Unsigned(1)),
            ("ledger_hash", JsonValue::Unsigned(1)),
        ]),
        object([
            ("account", JsonValue::String("llIIOO".to_owned())),
            ("ledger_hash", JsonValue::Unsigned(1)),
        ]),
    ] {
        let JsonValue::Object(result) = do_account_info(
            &AccountInfoRequest {
                params: &params,
                api_version: 2,
                role: Role::Admin,
            },
            &source,
        ) else {
            panic!("result must be an object");
        };
        assert_eq!(
            result.get("error_message"),
            Some(&JsonValue::String(
                "Invalid field 'ledger_hash', not hex string.".to_owned()
            )),
            "{params:?}"
        );
    }
}

#[test]
fn account_info_returns_open_ledger_queue_data_shell() {
    let ledger = open_ledger();
    let account = sample_account(0x65);

    let mut source = FakeSource {
        ledger: Some(ledger),
        ..Default::default()
    };
    source
        .account_roots
        .insert(account, make_account_root(account, 0, None));

    let result = do_account_info(
        &AccountInfoRequest {
            params: &object([
                ("account", JsonValue::String(to_base58(account))),
                ("queue", JsonValue::Bool(true)),
            ]),
            api_version: 2,
            role: Role::Admin,
        },
        &source,
    );
    let JsonValue::Object(result) = result else {
        panic!("result must be an object");
    };
    assert_eq!(result.get("error"), None);
    assert_eq!(
        result.get("queue_data"),
        Some(&JsonValue::Object(std::collections::BTreeMap::from([(
            "txn_count".to_owned(),
            JsonValue::Unsigned(0),
        )])))
    );
}

#[test]
fn account_info_summarizes_open_ledger_queue_stats() {
    let ledger = open_ledger();
    let account = sample_account(0x66);

    let mut source = FakeSource {
        ledger: Some(ledger),
        ..Default::default()
    };
    source
        .account_roots
        .insert(account, make_account_root(account, 0, None));
    source.queue_txs.insert(
        account,
        vec![
            AccountQueueTransaction {
                seq_proxy: SeqProxy::sequence(7),
                fee_level: 256,
                last_valid: Some(105),
                fee_drops: 12,
                max_spend_drops: 112,
                auth_change: false,
            },
            AccountQueueTransaction {
                seq_proxy: SeqProxy::sequence(8),
                fee_level: 512,
                last_valid: None,
                fee_drops: 10,
                max_spend_drops: 40,
                auth_change: true,
            },
            AccountQueueTransaction {
                seq_proxy: SeqProxy::ticket(44),
                fee_level: 1024,
                last_valid: Some(120),
                fee_drops: 15,
                max_spend_drops: 15,
                auth_change: false,
            },
        ],
    );

    let result = do_account_info(
        &AccountInfoRequest {
            params: &object([
                ("account", JsonValue::String(to_base58(account))),
                ("queue", JsonValue::Bool(true)),
            ]),
            api_version: 2,
            role: Role::Admin,
        },
        &source,
    );
    let JsonValue::Object(result) = result else {
        panic!("result must be an object");
    };
    assert_eq!(result.get("error"), None);
    assert_eq!(
        result.get("queue_data"),
        Some(&JsonValue::Object(std::collections::BTreeMap::from([
            ("txn_count".to_owned(), JsonValue::Unsigned(3)),
            (
                "transactions".to_owned(),
                JsonValue::Array(vec![
                    JsonValue::Object(std::collections::BTreeMap::from([
                        ("seq".to_owned(), JsonValue::Unsigned(7)),
                        ("fee_level".to_owned(), JsonValue::String("256".to_owned())),
                        ("LastLedgerSequence".to_owned(), JsonValue::Unsigned(105)),
                        ("fee".to_owned(), JsonValue::String("12".to_owned())),
                        (
                            "max_spend_drops".to_owned(),
                            JsonValue::String("112".to_owned()),
                        ),
                        ("auth_change".to_owned(), JsonValue::Bool(false)),
                    ])),
                    JsonValue::Object(std::collections::BTreeMap::from([
                        ("seq".to_owned(), JsonValue::Unsigned(8)),
                        ("fee_level".to_owned(), JsonValue::String("512".to_owned())),
                        ("fee".to_owned(), JsonValue::String("10".to_owned())),
                        (
                            "max_spend_drops".to_owned(),
                            JsonValue::String("40".to_owned()),
                        ),
                        ("auth_change".to_owned(), JsonValue::Bool(true)),
                    ])),
                    JsonValue::Object(std::collections::BTreeMap::from([
                        ("ticket".to_owned(), JsonValue::Unsigned(44)),
                        ("fee_level".to_owned(), JsonValue::String("1024".to_owned())),
                        ("LastLedgerSequence".to_owned(), JsonValue::Unsigned(120)),
                        ("fee".to_owned(), JsonValue::String("15".to_owned())),
                        (
                            "max_spend_drops".to_owned(),
                            JsonValue::String("15".to_owned()),
                        ),
                        ("auth_change".to_owned(), JsonValue::Bool(false)),
                    ])),
                ]),
            ),
            ("sequence_count".to_owned(), JsonValue::Unsigned(2)),
            ("ticket_count".to_owned(), JsonValue::Unsigned(1)),
            ("lowest_sequence".to_owned(), JsonValue::Unsigned(7)),
            ("highest_sequence".to_owned(), JsonValue::Unsigned(8)),
            ("lowest_ticket".to_owned(), JsonValue::Unsigned(44)),
            ("highest_ticket".to_owned(), JsonValue::Unsigned(44)),
            ("auth_change_queued".to_owned(), JsonValue::Bool(true)),
            (
                "max_spend_drops_total".to_owned(),
                JsonValue::String("167".to_owned()),
            ),
        ])))
    );
}

#[test]
fn account_info_always_reports_allow_trust_line_clawback() {
    let account = sample_account(0x77);
    let mut source = FakeSource {
        ledger: Some(closed_ledger()),
        ..Default::default()
    };
    source
        .account_roots
        .insert(account, make_account_root(account, 0, None));
    let result = do_account_info(
        &AccountInfoRequest {
            params: &object([("account", JsonValue::String(to_base58(account)))]),
            api_version: 2,
            role: Role::Admin,
        },
        &source,
    );
    let JsonValue::Object(result) = result else {
        panic!("response must be an object")
    };
    let JsonValue::Object(flags) = result.get("account_flags").expect("account flags") else {
        panic!("flags must be an object")
    };
    assert_eq!(
        flags.get("allowTrustLineClawback"),
        Some(&JsonValue::Bool(false))
    );
}

#[test]
fn account_info_intentionally_maps_every_account_root_registry_flag() {
    const INTENTIONAL_MAPPINGS: &[(&str, &str)] = &[
        ("lsfPasswordSpent", "passwordSpent"),
        ("lsfRequireDestTag", "requireDestinationTag"),
        ("lsfRequireAuth", "requireAuthorization"),
        ("lsfDisallowXRP", "disallowIncomingXRP"),
        ("lsfDisableMaster", "disableMasterKey"),
        ("lsfNoFreeze", "noFreeze"),
        ("lsfGlobalFreeze", "globalFreeze"),
        ("lsfDefaultRipple", "defaultRipple"),
        ("lsfDepositAuth", "depositAuth"),
        (
            "lsfDisallowIncomingNFTokenOffer",
            "disallowIncomingNFTokenOffer",
        ),
        ("lsfDisallowIncomingCheck", "disallowIncomingCheck"),
        ("lsfDisallowIncomingPayChan", "disallowIncomingPayChan"),
        ("lsfDisallowIncomingTrustline", "disallowIncomingTrustline"),
        ("lsfAllowTrustLineLocking", "allowTrustLineLocking"),
        ("lsfAllowTrustLineClawback", "allowTrustLineClawback"),
    ];

    let registry = getAccountRootFlags();
    assert_eq!(
        registry.len(),
        INTENTIONAL_MAPPINGS.len(),
        "every AccountRoot registry flag needs an intentional account_info name"
    );

    for &(registry_name, account_info_name) in INTENTIONAL_MAPPINGS {
        let flag = *registry
            .get(registry_name)
            .unwrap_or_else(|| panic!("missing AccountRoot registry flag: {registry_name}"));
        let account = sample_account(flag as u8);
        let mut source = FakeSource {
            ledger: Some(closed_ledger()),
            token_escrow_enabled: true,
            ..Default::default()
        };
        source
            .account_roots
            .insert(account, make_account_root(account, flag, None));

        let result = do_account_info(
            &AccountInfoRequest {
                params: &object([("account", JsonValue::String(to_base58(account)))]),
                api_version: 2,
                role: Role::Admin,
            },
            &source,
        );
        let JsonValue::Object(result) = result else {
            panic!("account_info response must be an object");
        };
        let JsonValue::Object(flags) = result.get("account_flags").expect("account flags") else {
            panic!("account flags must be an object");
        };

        assert_eq!(flags.len(), INTENTIONAL_MAPPINGS.len());
        for &(_, expected_name) in INTENTIONAL_MAPPINGS {
            assert_eq!(
                flags.get(expected_name),
                Some(&JsonValue::Bool(expected_name == account_info_name)),
                "{registry_name} must map only to {account_info_name}"
            );
        }
    }
}

/// rippled 3.5.0 344b392d2a: a transaction's `max_spend_drops` and the
/// queue's `max_spend_drops_total` are clamped at the total XRP supply.
#[test]
fn account_info_clamps_max_spend_at_the_xrp_supply() {
    let supply = protocol::INITIAL_XRP.drops() as u64;
    let details = tx::TxDetails {
        fee_level: 256,
        last_valid: None,
        consequences: tx::TxConsequences::with_potential_spend(12, SeqProxy::sequence(7), supply),
        account: (),
        seq_proxy: SeqProxy::sequence(7),
        tx: (),
        retries_remaining: 10,
        flags: protocol::ApplyFlags::NONE,
        preflight_result: protocol::Ter::TES_SUCCESS,
        last_result: None,
    };
    let clamped = AccountQueueTransaction::from(details);
    assert_eq!(clamped.max_spend_drops, supply);

    let ledger = open_ledger();
    let account = sample_account(0x67);
    let mut source = FakeSource {
        ledger: Some(ledger),
        ..Default::default()
    };
    source
        .account_roots
        .insert(account, make_account_root(account, 0, None));
    let mut second = clamped;
    second.seq_proxy = SeqProxy::sequence(8);
    source.queue_txs.insert(account, vec![clamped, second]);
    let result = do_account_info(
        &AccountInfoRequest {
            params: &object([
                ("account", JsonValue::String(to_base58(account))),
                ("queue", JsonValue::Bool(true)),
            ]),
            api_version: 2,
            role: Role::Admin,
        },
        &source,
    );
    let JsonValue::Object(result) = result else {
        panic!("result must be an object");
    };
    let Some(JsonValue::Object(queue)) = result.get("queue_data") else {
        panic!("queue_data expected: {result:?}");
    };
    assert_eq!(
        queue.get("max_spend_drops_total"),
        Some(&JsonValue::String(supply.to_string()))
    );
}
