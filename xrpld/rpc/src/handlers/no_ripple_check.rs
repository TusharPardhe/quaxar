//! Read-only `no_ripple_check` RPC slice.
//!
//! This ports the the reference implementation account/default-ripple and trustline scan onto
//! the existing Rust ledger helpers without inventing an Application or live
//! fee-track runtime seam. The scan, role parsing, error handling, and
//! transaction shaping are kept explicit; the fee drops used for recommended
//! transactions come from a narrow source trait seam because the current RPC
//! layer does not expose the reference `FeeTrack` owner graph.

use std::collections::BTreeMap;

use basics::base_uint::Uint256;
use protocol::{
    AccountID, JsonOptions, JsonValue, LedgerEntryType, STAmount, STLedgerEntry, StBase, TxType,
    XRPAmount, currency_to_string, get_field_by_symbol, lsfDefaultRipple, lsfHighNoRipple,
    lsfLowNoRipple, parse_base58_account_id, tfClearNoRipple, tfSetNoRipple, to_base58,
};

use crate::commands::rpc_helpers::{
    expected_field_error, invalid_field_error, read_limit_field, rpc_error,
};
use crate::handlers::ledger_lookup::{
    LedgerLookupContext, LedgerLookupLedger, LedgerLookupSource, RpcRole, RpcStatus,
    lookup_ledger_with_result,
};
use crate::handlers::owner_dir_marker::{
    for_each_owner_dir_item_after, format_account_marker, get_owner_dir_page, is_on_owner_dir_page,
    owner_dir_walk_charge, parse_account_marker,
};
use crate::state::tuning::Tuning;
use crate::status::RpcErrorCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoRippleCheckRequest<'a> {
    pub params: &'a JsonValue,
    pub api_version: u32,
    pub role: RpcRole,
}

pub trait NoRippleCheckSource: LedgerLookupSource {
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry>;

    fn read_owner_dir_page(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
        page_index: u64,
    ) -> Option<STLedgerEntry>;

    fn read_child_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry>;

    fn transaction_fee_drops(&self, ledger: &LedgerLookupLedger) -> u64;
}

fn ensure_object(value: &mut JsonValue) -> &mut BTreeMap<String, JsonValue> {
    if !matches!(value, JsonValue::Object(_)) {
        *value = JsonValue::Object(BTreeMap::new());
    }

    let JsonValue::Object(object) = value else {
        unreachable!("json value should be an object");
    };
    object
}

fn account_string(params: &JsonValue) -> Result<String, JsonValue> {
    let JsonValue::Object(object) = params else {
        return Err(crate::commands::rpc_helpers::missing_field_error("account"));
    };

    let Some(account) = object.get("account") else {
        return Err(crate::commands::rpc_helpers::missing_field_error("account"));
    };
    let JsonValue::String(account) = account else {
        return Err(invalid_field_error("account"));
    };

    Ok(account.clone())
}

fn role_string(params: &JsonValue) -> Result<String, JsonValue> {
    let JsonValue::Object(object) = params else {
        return Err(crate::commands::rpc_helpers::missing_field_error("role"));
    };

    let Some(role) = object.get("role") else {
        return Err(crate::commands::rpc_helpers::missing_field_error("role"));
    };
    let JsonValue::String(role) = role else {
        // rippled #6303: `expectedFieldError(jss::role, "string")`.
        return Err(expected_field_error("role", "string"));
    };

    Ok(role.clone())
}

fn transactions_requested(params: &JsonValue, api_version: u32) -> Result<bool, JsonValue> {
    let JsonValue::Object(object) = params else {
        return Ok(false);
    };

    let Some(value) = object.get("transactions") else {
        return Ok(false);
    };

    // rippled: API v1 silently accepts any value; v2+ requires a bool and
    // returns `invalidFieldError(jss::transactions)`.
    if api_version > 1 && !matches!(value, JsonValue::Bool(_)) {
        return Err(invalid_field_error("transactions"));
    }

    Ok(match value {
        JsonValue::Bool(flag) => *flag,
        JsonValue::String(text) => !text.is_empty(),
        JsonValue::Signed(value) => *value != 0,
        JsonValue::Unsigned(value) => *value != 0,
        JsonValue::Null => false,
        JsonValue::Array(values) => !values.is_empty(),
        JsonValue::Object(values) => !values.is_empty(),
        JsonValue::Raw(raw) => !matches!(raw.as_str(), "{}" | "[]"),
    })
}

fn json_to_error(status: RpcStatus) -> JsonValue {
    let mut error = JsonValue::Object(BTreeMap::new());
    status.inject(&mut error);
    error
}

fn is_account_gateway(role: &str) -> Option<bool> {
    match role {
        "gateway" => Some(true),
        "user" => Some(false),
        _ => None,
    }
}

fn append_transaction(
    txs: &mut Vec<JsonValue>,
    tx_type: TxType,
    account_id: AccountID,
    sequence: &mut u32,
    fee_drops: u64,
    mut fields: BTreeMap<String, JsonValue>,
) {
    let fee_drops = i64::try_from(fee_drops).unwrap_or(i64::MAX);
    let mut tx = BTreeMap::new();
    tx.insert(
        "TransactionType".to_owned(),
        JsonValue::String(tx_type.format_name().expect("known tx format").to_owned()),
    );
    tx.insert(
        "Sequence".to_owned(),
        JsonValue::Unsigned(u64::from(*sequence)),
    );
    *sequence = sequence.saturating_add(1);
    tx.insert(
        "Account".to_owned(),
        JsonValue::String(to_base58(account_id)),
    );
    tx.insert(
        "Fee".to_owned(),
        XRPAmount::from_drops(fee_drops).json_clipped(),
    );
    tx.append(&mut fields);
    txs.push(JsonValue::Object(tx));
}

fn append_account_set_transaction(
    txs: &mut Vec<JsonValue>,
    account_id: AccountID,
    sequence: &mut u32,
    fee_drops: u64,
) {
    let mut fields = BTreeMap::new();
    fields.insert("SetFlag".to_owned(), JsonValue::Unsigned(8));
    append_transaction(
        txs,
        TxType::ACCOUNT_SET,
        account_id,
        sequence,
        fee_drops,
        fields,
    );
}

fn append_trust_set_transaction(
    txs: &mut Vec<JsonValue>,
    account_id: AccountID,
    sequence: &mut u32,
    fee_drops: u64,
    limit_amount: STAmount,
    flags: u32,
) {
    let mut fields = BTreeMap::new();
    fields.insert(
        "LimitAmount".to_owned(),
        limit_amount.json(JsonOptions::NONE),
    );
    fields.insert("Flags".to_owned(), JsonValue::Unsigned(u64::from(flags)));
    append_transaction(
        txs,
        TxType::TRUST_SET,
        account_id,
        sequence,
        fee_drops,
        fields,
    );
}

fn maybe_report_default_ripple(
    role_gateway: bool,
    transactions: bool,
    txs: &mut Vec<JsonValue>,
    account_id: AccountID,
    sequence: &mut u32,
    fee_drops: u64,
    result: &mut JsonValue,
    b_default_ripple: bool,
) {
    let problems = ensure_object(result)
        .entry("problems".to_owned())
        .or_insert_with(|| JsonValue::Array(Vec::new()));
    let JsonValue::Array(problems) = problems else {
        unreachable!("problems should be an array");
    };

    if b_default_ripple && !role_gateway {
        problems.push(JsonValue::String(
            "You appear to have set your default ripple flag even though you are not a gateway. This is not recommended unless you are experimenting"
                .to_owned(),
        ));
    } else if role_gateway && !b_default_ripple {
        problems.push(JsonValue::String(
            "You should immediately set your default ripple flag".to_owned(),
        ));
        if transactions {
            append_account_set_transaction(txs, account_id, sequence, fee_drops);
        }
    }
}

/// What `check_trust_line_rippling`'s walk found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrustLineRippling {
    /// The last entry inspected and the page holding it, to resume after, if
    /// entries remain.
    pub next: Option<(Uint256, u64)>,
    /// How many owner directory entries were inspected.
    pub entries: usize,
}

/// rippled 3.5.0 `detail::checkTrustLineRippling` (efb3a1eb82): walk the
/// owner directory after `start_after`, reporting each trust line whose no
/// ripple flag does not suit the role. Stops after `limit` problems or
/// `max_entries` inspected entries, whichever comes first; the entry after
/// that only shows that more remain. Zero for either is treated as one.
/// `on_problem` gets the message, the account's side of the limit issued by
/// the peer, and whether the line has no ripple set.
#[allow(clippy::too_many_arguments)]
pub fn check_trust_line_rippling(
    account_id: AccountID,
    role_gateway: bool,
    start_after: Uint256,
    start_hint: u64,
    limit: u32,
    max_entries: usize,
    read_owner_dir_page: impl Fn(u64) -> Option<STLedgerEntry>,
    read_child_entry: impl Fn(Uint256) -> Option<STLedgerEntry>,
    mut on_problem: impl FnMut(String, STAmount, bool),
) -> TrustLineRippling {
    let limit = limit.max(1);
    let max_entries = max_entries.max(1);
    let mut entries = 0usize;
    let mut found = 0u32;
    let mut last: Option<STLedgerEntry> = None;
    let mut more = false;

    // The callback returns `true` only for the entry after the walk is done,
    // which, with a limit of one, stops the walk there.
    for_each_owner_dir_item_after(
        start_after,
        start_hint,
        1,
        &read_owner_dir_page,
        read_child_entry,
        |owned| {
            if found == limit || entries == max_entries {
                more = true;
                return true;
            }
            let Some(owned) = owned else {
                return false;
            };
            entries += 1;
            last = Some(owned.clone());

            if owned.get_type() != LedgerEntryType::RippleState {
                return false;
            }
            let low = account_id
                == owned
                    .get_field_amount(get_field_by_symbol("sfLowLimit"))
                    .issue()
                    .account;
            let no_ripple = owned.get_field_u32(get_field_by_symbol("sfFlags"))
                & if low { lsfLowNoRipple } else { lsfHighNoRipple }
                != 0;
            let action = if no_ripple && role_gateway {
                "clear"
            } else if !role_gateway && !no_ripple {
                "probably set"
            } else {
                return false;
            };

            let peer_limit = owned.get_field_amount(get_field_by_symbol(if low {
                "sfHighLimit"
            } else {
                "sfLowLimit"
            }));
            let peer = peer_limit.issue().account;
            let mut limit_amount = owned.get_field_amount(get_field_by_symbol(if low {
                "sfLowLimit"
            } else {
                "sfHighLimit"
            }));
            limit_amount.set_issuer(peer);
            found += 1;
            on_problem(
                format!(
                    "You should {action} the no ripple flag on your {} line to {}",
                    currency_to_string(peer_limit.issue().currency),
                    to_base58(peer)
                ),
                limit_amount,
                no_ripple,
            );
            false
        },
    );

    let next = if more {
        last.map(|last| {
            (
                *last.key(),
                get_owner_dir_page(&last, account_id, &read_owner_dir_page),
            )
        })
    } else {
        None
    };
    TrustLineRippling { next, entries }
}

pub fn do_no_ripple_check<S: NoRippleCheckSource>(
    request: &NoRippleCheckRequest<'_>,
    source: &S,
) -> JsonValue {
    tracing::trace!(target: "rpc", method = "noripple_check", "noripple_check query");
    let account_text = match account_string(request.params) {
        Ok(account) => account,
        Err(error) => return error,
    };

    // rippled #6303: a malformed account is rejected before the ledger is
    // looked up, so the error carries no ledger fields.
    let Some(account_id) = parse_base58_account_id(&account_text) else {
        return rpc_error(RpcErrorCode::ActMalformed);
    };

    let role_text = match role_string(request.params) {
        Ok(role) => role,
        Err(error) => return error,
    };

    let role_gateway = match is_account_gateway(&role_text) {
        Some(value) => value,
        None => return invalid_field_error("role"),
    };

    let limit = match read_limit_field(request.params, request.role, Tuning::NO_RIPPLE_CHECK) {
        Ok(limit) => limit,
        Err(status) => return json_to_error(status),
    };

    // rippled 3.5.0 (efb3a1eb82): a marker that is not a string is
    // "not string"; one that does not parse is "Invalid field 'marker'.".
    let marker = match marker_param(request.params) {
        Ok(marker) => marker,
        Err(error) => return error,
    };

    let transactions = match transactions_requested(request.params, request.api_version) {
        Ok(value) => value,
        Err(error) => return error,
    };

    let context = LedgerLookupContext {
        params: request.params,
        source,
        api_version: request.api_version,
        role: request.role,
    };

    let (ledger, mut result) = match lookup_ledger_with_result(&context) {
        Ok(result) => result,
        Err(status) => return json_to_error(status),
    };

    let Some(account_root) = source.read_account_root(&ledger, account_id) else {
        return rpc_error(RpcErrorCode::ActNotFound);
    };

    let read_page = |page| source.read_owner_dir_page(&ledger, account_id, page);
    if let Some((key, page)) = marker
        && !is_on_owner_dir_page(&key, page, read_page)
    {
        return rpc_error(RpcErrorCode::InvalidParams);
    }

    let mut sequence = account_root.get_field_u32(get_field_by_symbol("sfSequence"));
    let fee_drops = if transactions {
        source.transaction_fee_drops(&ledger)
    } else {
        0
    };

    let mut txs = Vec::new();
    let b_default_ripple = account_root.is_flag(lsfDefaultRipple);
    ensure_object(&mut result).insert("problems".to_owned(), JsonValue::Array(Vec::new()));

    // The account-level problem is reported on the first page only.
    if marker.is_none() {
        maybe_report_default_ripple(
            role_gateway,
            transactions,
            &mut txs,
            account_id,
            &mut sequence,
            fee_drops,
            &mut result,
            b_default_ripple,
        );
    }

    let mut problems = Vec::new();
    let (start_after, start_hint) = marker.unwrap_or((Uint256::zero(), 0));
    let walked = check_trust_line_rippling(
        account_id,
        role_gateway,
        start_after,
        start_hint,
        limit,
        Tuning::NO_RIPPLE_CHECK_MAX_ENTRIES,
        read_page,
        |key| source.read_child_entry(&ledger, key),
        |message, limit_amount, no_ripple| {
            problems.push(JsonValue::String(message));
            if transactions {
                append_trust_set_transaction(
                    &mut txs,
                    account_id,
                    &mut sequence,
                    fee_drops,
                    limit_amount,
                    if no_ripple {
                        tfClearNoRipple
                    } else {
                        tfSetNoRipple
                    },
                );
            }
        },
    );

    let object = ensure_object(&mut result);
    if let Some(JsonValue::Array(existing)) = object.get_mut("problems") {
        existing.append(&mut problems);
    }
    if let Some((key, page)) = walked.next {
        object.insert("limit".to_owned(), JsonValue::Unsigned(u64::from(limit)));
        object.insert(
            "marker".to_owned(),
            JsonValue::String(format_account_marker(key, page)),
        );
    }
    // rippled NoRippleCheck.cpp adds `problems` and, when requested,
    // `transactions` to the lookupLedger result; there is no top-level
    // `account`. Error responses never carry `transactions` (#6303).
    if transactions {
        object.insert("transactions".to_owned(), JsonValue::Array(txs));
    }
    // rippled 3.5.0: medium for at most 400 inspected entries, else heavy.
    crate::state::request_load::set_load_type(owner_dir_walk_charge(walked.entries));
    result
}

fn marker_param(params: &JsonValue) -> Result<Option<(Uint256, u64)>, JsonValue> {
    let JsonValue::Object(object) = params else {
        return Ok(None);
    };
    let Some(marker) = object.get("marker") else {
        return Ok(None);
    };
    let JsonValue::String(marker) = marker else {
        return Err(expected_field_error("marker", "string"));
    };
    parse_account_marker(marker)
        .map(Some)
        .ok_or_else(|| invalid_field_error("marker"))
}
