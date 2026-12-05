//! rippled 3.5.0 efb3a1eb82 and #6303 (1a4a40ebb8): `noripple_check` pages
//! with `marker`, caps the walk at 10,000 entries, and rejects a malformed
//! account before the ledger lookup.

use super::*;

/// An account (no DefaultRipple, role user) whose owner directory holds
/// `per_page[n]` trust lines on page `n` without NoRipple, so each is a
/// problem. Node fields name each line's page.
fn paged_source(account: AccountID, per_page: &[usize]) -> FakeSource {
    let mut source = FakeSource {
        ledger: Some(closed_ledger()),
        fee_drops: 10,
        ..Default::default()
    };
    source
        .account_roots
        .insert(account, make_account_root(account, false));
    let mut n = 0u32;
    for (page, count) in per_page.iter().enumerate() {
        let mut keys = Vec::new();
        for _ in 0..*count {
            let mut peer_bytes = [0xF0u8; 20];
            peer_bytes[16..].copy_from_slice(&n.to_be_bytes());
            let peer = AccountID::from_array(peer_bytes);
            n += 1;
            let sle = make_trust_line(account, peer, "USD", 0, false, 0, page as u64, page as u64);
            keys.push(*sle.key());
            source.children.insert(*sle.key(), sle);
        }
        let mut dir = make_owner_page(account, &keys);
        if page + 1 < per_page.len() {
            dir.set_field_u64(get_field_by_symbol("sfIndexNext"), page as u64 + 1);
        }
        source.owner_pages.insert((account, page as u64), dir);
    }
    source
}

fn run(source: &FakeSource, params: JsonValue) -> BTreeMap<String, JsonValue> {
    let request = NoRippleCheckRequest {
        params: &params,
        api_version: 2,
        role: RpcRole::User,
    };
    let JsonValue::Object(object) = do_no_ripple_check(&request, source) else {
        panic!("expected object");
    };
    object
}

fn params(account: AccountID, extra: Vec<(&'static str, JsonValue)>) -> JsonValue {
    let mut fields = vec![
        ("account", JsonValue::String(to_base58(account))),
        ("role", JsonValue::String("user".to_owned())),
    ];
    fields.extend(extra);
    object(fields)
}

fn problem_count(object: &BTreeMap<String, JsonValue>) -> usize {
    let Some(JsonValue::Array(problems)) = object.get("problems") else {
        panic!("problems must be an array: {object:?}");
    };
    problems.len()
}

#[test]
fn no_ripple_check_pages_problems_with_marker() {
    let account = sample_account(0x31);
    let source = paged_source(account, &[15, 10]);

    let first = run(
        &source,
        params(
            account,
            vec![
                ("limit", JsonValue::Unsigned(10)),
                ("transactions", JsonValue::Bool(true)),
            ],
        ),
    );
    assert_eq!(problem_count(&first), 10);
    assert_eq!(first.get("limit"), Some(&JsonValue::Unsigned(10)));
    let Some(JsonValue::String(marker)) = first.get("marker").cloned() else {
        panic!("first page must carry a marker: {first:?}");
    };
    assert!(marker.ends_with(",0"), "{marker}");
    let Some(JsonValue::Array(txs)) = first.get("transactions") else {
        panic!("transactions requested");
    };
    assert_eq!(txs.len(), 10);

    let second = run(
        &source,
        params(
            account,
            vec![
                ("limit", JsonValue::Unsigned(10)),
                ("marker", JsonValue::String(marker)),
                ("transactions", JsonValue::Bool(true)),
            ],
        ),
    );
    assert_eq!(problem_count(&second), 10);
    let Some(JsonValue::String(marker)) = second.get("marker").cloned() else {
        panic!("second page must carry a marker: {second:?}");
    };
    assert!(marker.ends_with(",1"), "{marker}");
    // Each page numbers its suggestions from the account's Sequence (7).
    let Some(JsonValue::Array(txs)) = second.get("transactions") else {
        panic!("transactions requested");
    };
    let JsonValue::Object(tx) = &txs[0] else {
        panic!("tx must be an object");
    };
    assert_eq!(tx.get("Sequence"), Some(&JsonValue::Unsigned(7)));

    let third = run(
        &source,
        params(
            account,
            vec![
                ("limit", JsonValue::Unsigned(10)),
                ("marker", JsonValue::String(marker)),
            ],
        ),
    );
    assert_eq!(problem_count(&third), 5);
    assert_eq!(third.get("marker"), None);
    assert_eq!(third.get("limit"), None);
}

#[test]
fn no_ripple_check_reports_the_default_ripple_problem_on_the_first_page_only() {
    let account = sample_account(0x32);
    let mut source = paged_source(account, &[12]);
    source
        .account_roots
        .insert(account, make_account_root(account, true));

    let first = run(
        &source,
        params(account, vec![("limit", JsonValue::Unsigned(10))]),
    );
    // The account-level problem plus 10 trust lines.
    assert_eq!(problem_count(&first), 11);
    let Some(JsonValue::String(marker)) = first.get("marker").cloned() else {
        panic!("expected marker");
    };
    let second = run(
        &source,
        params(account, vec![("marker", JsonValue::String(marker))]),
    );
    assert_eq!(problem_count(&second), 2);
}

#[test]
fn no_ripple_check_stops_at_max_entries_with_a_marker() {
    let account = sample_account(0x33);
    // A gateway with lines that all lack NoRipple has no problems, so only
    // the 10,000-entry cap stops the walk.
    let source = paged_source(account, &[10_001]);
    let mut gateway = params(account, vec![]);
    let JsonValue::Object(fields) = &mut gateway else {
        unreachable!();
    };
    fields.insert("role".to_owned(), JsonValue::String("gateway".to_owned()));
    let request = NoRippleCheckRequest {
        params: &gateway,
        api_version: 2,
        role: RpcRole::User,
    };
    let (result, load) = rpc::with_load_type_scope(|| do_no_ripple_check(&request, &source));
    let JsonValue::Object(result) = result else {
        panic!("expected object");
    };
    // "You should immediately set your default ripple flag" only.
    assert_eq!(problem_count(&result), 1);
    assert!(result.contains_key("marker"), "{:?}", result.get("marker"));
    assert_eq!(load, rpc::RpcLoadType::HeavyBurden);

    // Direct walk: the marker names the 10,000th entry.
    let read_page = |page| source.owner_pages.get(&(account, page)).cloned();
    let walked = rpc::check_trust_line_rippling(
        account,
        true,
        Uint256::zero(),
        0,
        400,
        10_000,
        read_page,
        |key| source.children.get(&key).cloned(),
        |_, _, _| panic!("no problems expected"),
    );
    assert_eq!(walked.entries, 10_000);
    let indexes = source.owner_pages[&(account, 0)]
        .get_field_v256(get_field_by_symbol("sfIndexes"))
        .value()
        .to_vec();
    assert_eq!(walked.next, Some((indexes[9_999], 0)));
}

#[test]
fn no_ripple_check_charges_heavy_past_400_entries() {
    let account = sample_account(0x34);
    let charge = |source: &FakeSource, extra| {
        let params = params(account, extra);
        let request = NoRippleCheckRequest {
            params: &params,
            api_version: 2,
            role: RpcRole::Admin,
        };
        rpc::with_load_type_scope(|| do_no_ripple_check(&request, source)).1
    };
    let source = paged_source(account, &[401]);
    assert_eq!(
        charge(&source, vec![("limit", JsonValue::Unsigned(400))]),
        rpc::RpcLoadType::MediumBurden
    );
    assert_eq!(
        charge(&source, vec![("limit", JsonValue::Unsigned(1000))]),
        rpc::RpcLoadType::HeavyBurden
    );
}

#[test]
fn no_ripple_check_rejects_invalid_markers() {
    let account = sample_account(0x35);
    let source = paged_source(account, &[3]);
    let error = |marker: JsonValue| {
        let result = run(&source, params(account, vec![("marker", marker)]));
        (
            result.get("error").cloned(),
            result.get("error_message").cloned(),
        )
    };
    assert_eq!(
        error(JsonValue::Unsigned(5)),
        (
            Some(JsonValue::String("invalidParams".to_owned())),
            Some(JsonValue::String(
                "Invalid field 'marker', not string.".to_owned()
            ))
        )
    );
    assert_eq!(
        error(JsonValue::String("garbage".to_owned())),
        (
            Some(JsonValue::String("invalidParams".to_owned())),
            Some(JsonValue::String("Invalid field 'marker'.".to_owned()))
        )
    );
    let entry = source.owner_pages[&(account, 0)]
        .get_field_v256(get_field_by_symbol("sfIndexes"))
        .value()[0];
    assert_eq!(
        error(JsonValue::String(format!("{entry},7"))),
        (
            Some(JsonValue::String("invalidParams".to_owned())),
            Some(JsonValue::String("Invalid parameters.".to_owned()))
        )
    );
    assert_eq!(error(JsonValue::String(format!("{entry},+0"))).0, None);
}

/// rippled #6303: a malformed account is rejected before the ledger lookup,
/// so the error has no `transactions` and no ledger fields.
#[test]
fn no_ripple_check_malformed_account_has_no_ledger_or_transactions() {
    let source = FakeSource {
        ledger: Some(closed_ledger()),
        ..Default::default()
    };
    let result = run(
        &source,
        object([
            ("account", JsonValue::String("not-an-account".to_owned())),
            ("role", JsonValue::String("user".to_owned())),
            ("transactions", JsonValue::Bool(true)),
        ]),
    );
    assert_eq!(
        result.get("error"),
        Some(&JsonValue::String("actMalformed".to_owned()))
    );
    for field in ["transactions", "ledger_hash", "ledger_index", "validated"] {
        assert!(!result.contains_key(field), "{field} in {result:?}");
    }

    // The account is checked before the role.
    let result = run(
        &source,
        object([("account", JsonValue::String("not-an-account".to_owned()))]),
    );
    assert_eq!(
        result.get("error"),
        Some(&JsonValue::String("actMalformed".to_owned()))
    );
}

/// rippled #6303: a role that is not a string is "not string".
#[test]
fn no_ripple_check_role_must_be_a_string() {
    let account = sample_account(0x36);
    let source = paged_source(account, &[1]);
    let result = run(
        &source,
        object([
            ("account", JsonValue::String(to_base58(account))),
            ("role", JsonValue::Unsigned(1)),
        ]),
    );
    assert_eq!(
        result.get("error_message"),
        Some(&JsonValue::String(
            "Invalid field 'role', not string.".to_owned()
        ))
    );
}
