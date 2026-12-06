//! Tests for the account currencies RPC handler.

use std::{collections::BTreeMap, time::Duration};

use basics::base_uint::{Uint160, Uint256};
use protocol::{
    AccountID, JsonValue, LedgerEntryType, STAmount, STLedgerEntry, STVector256, account_keylet,
    currency_from_string, get_field_by_symbol, line, owner_dir_keylet, parse_base58_account_id,
    to_base58,
};
use rpc::{
    AccountCurrenciesRequest, AccountCurrenciesSource, LedgerLookupLedger, LedgerLookupSource,
    RpcRole, do_account_currencies,
};

#[derive(Debug, Default)]
struct FakeSource {
    ledger: Option<LedgerLookupLedger>,
    account_roots: BTreeMap<AccountID, STLedgerEntry>,
    owner_pages: BTreeMap<(AccountID, u64), STLedgerEntry>,
    children: BTreeMap<Uint256, STLedgerEntry>,
}

impl LedgerLookupSource for FakeSource {
    fn get_ledger_by_hash(&self, hash: Uint256) -> Option<LedgerLookupLedger> {
        self.ledger.filter(|ledger| ledger.hash == hash)
    }

    fn get_ledger_by_seq(&self, seq: u32) -> Option<LedgerLookupLedger> {
        self.ledger.filter(|ledger| ledger.seq == seq)
    }

    fn get_current_ledger(&self) -> Option<LedgerLookupLedger> {
        self.ledger
    }

    fn get_closed_ledger(&self) -> Option<LedgerLookupLedger> {
        self.ledger.filter(|ledger| !ledger.open)
    }

    fn get_validated_ledger(&self) -> Option<LedgerLookupLedger> {
        self.ledger.filter(|ledger| !ledger.open)
    }

    fn get_valid_ledger_index(&self) -> u32 {
        self.ledger.map(|ledger| ledger.seq).unwrap_or_default()
    }

    fn get_validated_ledger_age(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn is_validated(&self, ledger: &LedgerLookupLedger) -> bool {
        !ledger.open && self.ledger == Some(*ledger)
    }
}

impl AccountCurrenciesSource for FakeSource {
    fn read_account_root(
        &self,
        _ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        self.account_roots.get(&account_id).cloned()
    }

    fn read_owner_dir_page(
        &self,
        _ledger: &LedgerLookupLedger,
        account_id: AccountID,
        page_index: u64,
    ) -> Option<STLedgerEntry> {
        self.owner_pages.get(&(account_id, page_index)).cloned()
    }

    fn read_child_entry(
        &self,
        _ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        self.children.get(&entry_index).cloned()
    }
}

fn object(entries: impl IntoIterator<Item = (&'static str, JsonValue)>) -> JsonValue {
    JsonValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn sample_account(fill: u8) -> AccountID {
    AccountID::from_array([fill; 20])
}

fn sample_hash(fill: u8) -> Uint256 {
    Uint256::from_array([fill; 32])
}

fn closed_ledger() -> LedgerLookupLedger {
    LedgerLookupLedger {
        hash: sample_hash(0xAB),
        seq: 303,
        open: false,
    }
}

fn make_account_root(account: AccountID) -> STLedgerEntry {
    let mut sle = STLedgerEntry::from_type_and_key(
        LedgerEntryType::AccountRoot,
        account_keylet(Uint160::from_slice(account.data()).expect("account width")).key,
    );
    sle.set_account_id(get_field_by_symbol("sfAccount"), account);
    sle
}

fn make_owner_page(account: AccountID, entries: &[Uint256]) -> STLedgerEntry {
    let mut page = STLedgerEntry::new(owner_dir_keylet(
        Uint160::from_slice(account.data()).expect("account width"),
    ));
    let mut indexes = STVector256::with_field(get_field_by_symbol("sfIndexes"));
    for entry in entries {
        indexes.push_back(*entry);
    }
    page.set_field_v256(get_field_by_symbol("sfIndexes"), indexes);
    page
}

fn make_trust_line(
    account: AccountID,
    peer: AccountID,
    currency: &str,
    balance_value: u64,
    balance_negative: bool,
    low_limit: u64,
    high_limit: u64,
) -> STLedgerEntry {
    let (low, high) = if account < peer {
        (account, peer)
    } else {
        (peer, account)
    };
    let currency = currency_from_string(currency);
    let mut sle = STLedgerEntry::new(line(low, high, currency));
    sle.set_field_amount(
        get_field_by_symbol("sfBalance"),
        STAmount::new_with_asset(
            get_field_by_symbol("sfBalance"),
            protocol::Issue::new(currency, low),
            balance_value,
            0,
            balance_negative,
        ),
    );
    sle.set_field_amount(
        get_field_by_symbol("sfLowLimit"),
        STAmount::new_with_asset(
            get_field_by_symbol("sfLowLimit"),
            protocol::Issue::new(currency, low),
            low_limit,
            0,
            false,
        ),
    );
    sle.set_field_amount(
        get_field_by_symbol("sfHighLimit"),
        STAmount::new_with_asset(
            get_field_by_symbol("sfHighLimit"),
            protocol::Issue::new(currency, high),
            high_limit,
            0,
            false,
        ),
    );
    sle
}

fn request(params: JsonValue, api_version: u32) -> AccountCurrenciesRequest<'static> {
    let params = Box::leak(Box::new(params));
    AccountCurrenciesRequest {
        params,
        api_version,
        role: RpcRole::User,
    }
}

fn json_object(value: &JsonValue) -> &BTreeMap<String, JsonValue> {
    let JsonValue::Object(object) = value else {
        panic!("expected object");
    };
    object
}

#[test]
fn account_currencies_reports_send_and_receive() {
    let alice = sample_account(0x11);
    let gateway = sample_account(0x22);
    let peer = sample_account(0x33);

    let usd = sample_hash(0x01);
    let eur = sample_hash(0x02);
    let jpy = sample_hash(0x03);

    let mut source = FakeSource {
        ledger: Some(closed_ledger()),
        ..Default::default()
    };
    source.account_roots.insert(alice, make_account_root(alice));
    source
        .owner_pages
        .insert((alice, 0), make_owner_page(alice, &[usd, eur, jpy]));
    source.children.insert(
        usd,
        make_trust_line(alice, gateway, "USD", 50, true, 100, 0),
    );
    source.children.insert(
        eur,
        make_trust_line(alice, gateway, "EUR", 100, true, 100, 0),
    );
    source
        .children
        .insert(jpy, make_trust_line(alice, peer, "JPY", 25, false, 0, 100));

    let result = do_account_currencies(
        &request(
            object([("account", JsonValue::String(to_base58(alice)))]),
            2,
        ),
        &source,
    );
    let object = json_object(&result);
    assert_eq!(
        object.get("receive_currencies"),
        Some(&JsonValue::Array(vec![
            JsonValue::String("EUR".to_owned()),
            JsonValue::String("USD".to_owned()),
        ]))
    );
    assert_eq!(
        object.get("send_currencies"),
        Some(&JsonValue::Array(vec![JsonValue::String("JPY".to_owned())]))
    );
}

#[test]
fn account_currencies_reports_cpp_style_input_errors() {
    let alice = parse_base58_account_id("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh")
        .expect("known account should parse");
    let source = FakeSource {
        ledger: Some(closed_ledger()),
        ..Default::default()
    };

    let missing = do_account_currencies(&request(object([]), 2), &source);
    assert_eq!(
        json_object(&missing).get("error"),
        Some(&JsonValue::String("invalidParams".to_owned()))
    );

    let invalid_ident = do_account_currencies(
        &request(object([("ident", JsonValue::Unsigned(1))]), 2),
        &source,
    );
    assert_eq!(
        json_object(&invalid_ident).get("error"),
        Some(&JsonValue::String("invalidParams".to_owned()))
    );

    let invalid_ledger_before_account = do_account_currencies(
        &request(
            object([
                ("account", JsonValue::String("llIIOO".to_owned())),
                ("ledger_hash", JsonValue::Unsigned(1)),
            ]),
            2,
        ),
        &source,
    );
    assert_eq!(
        json_object(&invalid_ledger_before_account).get("error_message"),
        Some(&JsonValue::String(
            "Invalid field 'ledger_hash', not hex string.".to_owned()
        ))
    );

    let malformed = do_account_currencies(
        &request(
            object([("account", JsonValue::String("llIIOO".to_owned()))]),
            2,
        ),
        &source,
    );
    assert_eq!(
        json_object(&malformed).get("error"),
        Some(&JsonValue::String("actMalformed".to_owned()))
    );

    assert_eq!(
        json_object(&malformed).get("ledger_hash"),
        Some(&JsonValue::String(closed_ledger().hash.to_string()))
    );

    let not_found = do_account_currencies(
        &request(
            object([("account", JsonValue::String(to_base58(alice)))]),
            2,
        ),
        &source,
    );
    assert_eq!(
        json_object(&not_found).get("error"),
        Some(&JsonValue::String("actNotFound".to_owned()))
    );
}

#[test]
fn account_currencies_invalid_account_types() {
    let source = FakeSource {
        ledger: Some(closed_ledger()),
        ..Default::default()
    };

    for param in [
        JsonValue::Bool(true),
        JsonValue::Null,
        JsonValue::Array(vec![]),
        JsonValue::Object(Default::default()),
        JsonValue::Signed(42),
    ] {
        let result = do_account_currencies(&request(object([("account", param)]), 2), &source);
        let obj = json_object(&result);
        assert_eq!(
            obj.get("error"),
            Some(&JsonValue::String("invalidParams".to_owned())),
        );
    }
}

#[test]
fn account_currencies_empty_for_account_with_no_lines() {
    let account = sample_account(0x44);
    let mut source = FakeSource {
        ledger: Some(closed_ledger()),
        ..Default::default()
    };
    source
        .account_roots
        .insert(account, make_account_root(account));
    source
        .owner_pages
        .insert((account, 0), make_owner_page(account, &[]));

    let result = do_account_currencies(
        &request(
            object([("account", JsonValue::String(to_base58(account)))]),
            2,
        ),
        &source,
    );
    let obj = json_object(&result);
    assert_eq!(obj.get("error"), None);
    assert_eq!(
        obj.get("receive_currencies"),
        Some(&JsonValue::Array(vec![]))
    );
    assert_eq!(obj.get("send_currencies"), Some(&JsonValue::Array(vec![])));
    assert_eq!(
        obj.get("ledger_hash"),
        Some(&JsonValue::String(closed_ledger().hash.to_string()))
    );
    assert_eq!(
        obj.get("ledger_index"),
        Some(&JsonValue::Unsigned(u64::from(closed_ledger().seq)))
    );
    assert_eq!(obj.get("validated"), Some(&JsonValue::Bool(true)));
}

#[test]
fn account_currencies_multiple_currencies_sorted() {
    let account = sample_account(0x55);
    let peer = sample_account(0x66);

    // Create lines with different currencies - they should be sorted in output
    let line_usd = make_trust_line(account, peer, "USD", 10, false, 100, 100);
    let line_eur = make_trust_line(account, peer, "EUR", 20, false, 100, 100);
    let line_gbp = make_trust_line(account, peer, "GBP", 30, false, 100, 100);

    let mut source = FakeSource {
        ledger: Some(closed_ledger()),
        ..Default::default()
    };
    source
        .account_roots
        .insert(account, make_account_root(account));
    source.owner_pages.insert(
        (account, 0),
        make_owner_page(
            account,
            &[*line_usd.key(), *line_eur.key(), *line_gbp.key()],
        ),
    );
    source.children.insert(*line_usd.key(), line_usd);
    source.children.insert(*line_eur.key(), line_eur);
    source.children.insert(*line_gbp.key(), line_gbp);

    let result = do_account_currencies(
        &request(
            object([("account", JsonValue::String(to_base58(account)))]),
            2,
        ),
        &source,
    );
    let obj = json_object(&result);
    // All lines have positive balance and positive limits on both sides,
    // so all currencies should appear in both send and receive
    let JsonValue::Array(send) = obj.get("send_currencies").expect("send_currencies") else {
        panic!("send_currencies must be an array");
    };
    let JsonValue::Array(recv) = obj.get("receive_currencies").expect("receive_currencies") else {
        panic!("receive_currencies must be an array");
    };
    assert_eq!(send.len(), 3);
    assert_eq!(recv.len(), 3);
    // Should be sorted alphabetically
    assert_eq!(send[0], JsonValue::String("EUR".to_owned()));
    assert_eq!(send[1], JsonValue::String("GBP".to_owned()));
    assert_eq!(send[2], JsonValue::String("USD".to_owned()));
}

// rippled 3.5.0 efb3a1eb82: `account_currencies` pages the owner directory
// with `limit` and `marker`, as `account_lines` does.

fn paged_code(i: usize) -> String {
    let a = (b'A' + (i / 26) as u8) as char;
    let b = (b'A' + (i % 26) as u8) as char;
    format!("Z{a}{b}")
}

/// An account whose owner directory holds `per_page[n]` receivable trust
/// lines on page `n`, each with its own currency, linked through
/// `sfIndexNext`. Each line's node fields name its page.
fn paged_source(account: AccountID, per_page: &[usize]) -> (FakeSource, Vec<String>) {
    let peer = sample_account(0xEE);
    let mut source = FakeSource {
        ledger: Some(closed_ledger()),
        ..Default::default()
    };
    source
        .account_roots
        .insert(account, make_account_root(account));
    let mut codes = Vec::new();
    for (page, count) in per_page.iter().enumerate() {
        let mut keys = Vec::new();
        for _ in 0..*count {
            let code = paged_code(codes.len());
            let mut sle = make_trust_line(account, peer, &code, 0, false, 100, 100);
            sle.set_field_u64(get_field_by_symbol("sfLowNode"), page as u64);
            sle.set_field_u64(get_field_by_symbol("sfHighNode"), page as u64);
            keys.push(*sle.key());
            source.children.insert(*sle.key(), sle);
            codes.push(code);
        }
        let mut dir = make_owner_page(account, &keys);
        if page + 1 < per_page.len() {
            dir.set_field_u64(get_field_by_symbol("sfIndexNext"), page as u64 + 1);
        }
        source.owner_pages.insert((account, page as u64), dir);
    }
    (source, codes)
}

fn currencies(object: &BTreeMap<String, JsonValue>, field: &str) -> Vec<String> {
    let Some(JsonValue::Array(values)) = object.get(field) else {
        panic!("{field} must be an array");
    };
    values
        .iter()
        .map(|value| match value {
            JsonValue::String(text) => text.clone(),
            other => panic!("expected currency string, got {other:?}"),
        })
        .collect()
}

fn paged_request(account: AccountID, extra: Vec<(&'static str, JsonValue)>) -> JsonValue {
    let mut fields = vec![("account", JsonValue::String(to_base58(account)))];
    fields.extend(extra);
    object(fields)
}

#[test]
fn account_currencies_pages_with_limit_and_marker() {
    let account = sample_account(0x71);
    let (source, codes) = paged_source(account, &[15, 10]);

    let first = do_account_currencies(
        &request(
            paged_request(account, vec![("limit", JsonValue::Unsigned(10))]),
            2,
        ),
        &source,
    );
    let first = json_object(&first);
    assert_eq!(first.get("limit"), Some(&JsonValue::Unsigned(10)));
    let Some(JsonValue::String(marker)) = first.get("marker") else {
        panic!("first page must carry a marker: {first:?}");
    };
    assert!(marker.ends_with(",0"), "{marker}");
    assert_eq!(
        currencies(first, "receive_currencies"),
        codes[..10].to_vec()
    );

    let second = do_account_currencies(
        &request(
            paged_request(
                account,
                vec![
                    ("limit", JsonValue::Unsigned(10)),
                    ("marker", JsonValue::String(marker.clone())),
                ],
            ),
            2,
        ),
        &source,
    );
    let second = json_object(&second);
    let Some(JsonValue::String(marker)) = second.get("marker") else {
        panic!("second page must carry a marker: {second:?}");
    };
    // The 20th entry is on page 1, so the marker names page 1.
    assert!(marker.ends_with(",1"), "{marker}");
    assert_eq!(
        currencies(second, "receive_currencies"),
        codes[10..20].to_vec()
    );

    let third = do_account_currencies(
        &request(
            paged_request(
                account,
                vec![
                    ("limit", JsonValue::Unsigned(10)),
                    ("marker", JsonValue::String(marker.clone())),
                ],
            ),
            2,
        ),
        &source,
    );
    let third = json_object(&third);
    assert_eq!(third.get("marker"), None);
    assert_eq!(third.get("limit"), None);
    assert_eq!(
        currencies(third, "receive_currencies"),
        codes[20..].to_vec()
    );
}

#[test]
fn account_currencies_exactly_limit_entries_has_no_marker() {
    let account = sample_account(0x72);
    let (source, codes) = paged_source(account, &[10]);
    let result = do_account_currencies(
        &request(
            paged_request(account, vec![("limit", JsonValue::Unsigned(10))]),
            2,
        ),
        &source,
    );
    let result = json_object(&result);
    assert_eq!(result.get("marker"), None);
    assert_eq!(currencies(result, "receive_currencies"), codes);
}

#[test]
fn account_currencies_limit_is_clamped_for_users_and_not_for_admins() {
    let account = sample_account(0x73);
    let (source, _) = paged_source(account, &[12]);

    // A user's limit of 1 is raised to the minimum of 10.
    let user = do_account_currencies(
        &request(
            paged_request(account, vec![("limit", JsonValue::Unsigned(1))]),
            2,
        ),
        &source,
    );
    let user = json_object(&user);
    assert_eq!(user.get("limit"), Some(&JsonValue::Unsigned(10)));
    assert_eq!(currencies(user, "receive_currencies").len(), 10);

    let params = paged_request(account, vec![("limit", JsonValue::Unsigned(1))]);
    let admin = do_account_currencies(
        &AccountCurrenciesRequest {
            params: &params,
            api_version: 2,
            role: RpcRole::Admin,
        },
        &source,
    );
    let admin = json_object(&admin);
    assert_eq!(admin.get("limit"), Some(&JsonValue::Unsigned(1)));
    assert_eq!(currencies(admin, "receive_currencies").len(), 1);
}

#[test]
fn account_currencies_rejects_invalid_limit_and_marker() {
    let account = sample_account(0x74);
    let (source, _) = paged_source(account, &[3]);
    let error = |extra: Vec<(&'static str, JsonValue)>| {
        let result = do_account_currencies(&request(paged_request(account, extra), 2), &source);
        let object = json_object(&result).clone();
        (
            object.get("error").cloned(),
            object.get("error_message").cloned(),
        )
    };

    assert_eq!(
        error(vec![("limit", JsonValue::String("ten".to_owned()))]),
        (
            Some(JsonValue::String("invalidParams".to_owned())),
            Some(JsonValue::String(
                "Invalid field 'limit', not unsigned integer.".to_owned()
            ))
        )
    );
    assert_eq!(
        error(vec![("marker", JsonValue::Unsigned(1))]),
        (
            Some(JsonValue::String("invalidParams".to_owned())),
            Some(JsonValue::String(
                "Invalid field 'marker', not string.".to_owned()
            ))
        )
    );
    assert_eq!(
        error(vec![("marker", JsonValue::String("nonsense".to_owned()))]).0,
        Some(JsonValue::String("invalidParams".to_owned()))
    );
    // A well-formed marker whose page hint does not name the page holding
    // the entry.
    let entry = source.owner_pages[&(account, 0)]
        .get_field_v256(get_field_by_symbol("sfIndexes"))
        .value()[0];
    assert_eq!(
        error(vec![("marker", JsonValue::String(format!("{entry},1")))]).0,
        Some(JsonValue::String("invalidParams".to_owned()))
    );
    // An entry that is not in the directory at all.
    assert_eq!(
        error(vec![(
            "marker",
            JsonValue::String(format!("{},0", sample_hash(0x99)))
        )])
        .0,
        Some(JsonValue::String("invalidParams".to_owned()))
    );
    // The real page is accepted.
    assert_eq!(
        error(vec![("marker", JsonValue::String(format!("{entry},0")))]).0,
        None
    );
}

#[test]
fn account_currencies_charges_by_owner_dir_walk() {
    let account = sample_account(0x75);
    let charge = |source: &FakeSource, extra: Vec<(&'static str, JsonValue)>| {
        let params = paged_request(account, extra);
        let request = AccountCurrenciesRequest {
            params: &params,
            api_version: 2,
            role: RpcRole::User,
        };
        rpc::with_load_type_scope(|| do_account_currencies(&request, source)).1
    };

    let (small, _) = paged_source(account, &[400]);
    assert_eq!(charge(&small, vec![]), rpc::RpcLoadType::MediumBurden);

    let (large, _) = paged_source(account, &[401]);
    assert_eq!(charge(&large, vec![]), rpc::RpcLoadType::HeavyBurden);
    // A page of 400 entries is medium even though more remain.
    assert_eq!(
        charge(&large, vec![("limit", JsonValue::Unsigned(400))]),
        rpc::RpcLoadType::MediumBurden
    );
}
