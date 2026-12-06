//! Read-only `account_currencies` RPC slice.
//!
//! Since rippled 3.5.0 (efb3a1eb82) the owner directory walk is paged with
//! `limit` (default and maximum 10,000 entries) and `marker`, as
//! `account_lines` is, and charged by `owner_dir_walk_charge`.

use std::collections::{BTreeMap, BTreeSet};

use basics::base_uint::Uint256;
use protocol::{
    AccountID, Currency, JsonValue, LedgerEntryType, STAmount, STLedgerEntry, bad_currency,
    currency_to_string, get_field_by_symbol, parse_base58_account_id,
};

use crate::commands::rpc_helpers::{
    invalid_field_error, missing_field_error, read_limit_field, rpc_error,
};
use crate::handlers::ledger_lookup::{
    LedgerLookupContext, LedgerLookupLedger, LedgerLookupSource, RpcRole, lookup_ledger_with_result,
};
use crate::handlers::owner_dir_marker::{
    for_each_owner_dir_item_after, format_account_marker, get_owner_dir_page, is_on_owner_dir_page,
    owner_dir_walk_charge, parse_account_marker_param,
};
use crate::state::tuning::Tuning;
use crate::status::{RpcErrorCode, Status};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountCurrenciesRequest<'a> {
    pub params: &'a JsonValue,
    pub api_version: u32,
    pub role: RpcRole,
}

pub trait AccountCurrenciesSource: LedgerLookupSource {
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
}

#[derive(Debug, Clone)]
struct RpcTrustLine {
    low_limit: STAmount,
    high_limit: STAmount,
    balance: STAmount,
    view_lowest: bool,
}

impl RpcTrustLine {
    fn make_item(account_id: AccountID, sle: &STLedgerEntry) -> Option<Self> {
        if sle.get_type() != LedgerEntryType::RippleState {
            return None;
        }

        let low_limit = sle.get_field_amount(get_field_by_symbol("sfLowLimit"));
        let high_limit = sle.get_field_amount(get_field_by_symbol("sfHighLimit"));
        let view_lowest = low_limit.issue().account == account_id;
        let mut balance = sle.get_field_amount(get_field_by_symbol("sfBalance"));
        if !view_lowest {
            balance.negate();
        }

        Some(Self {
            low_limit,
            high_limit,
            balance,
            view_lowest,
        })
    }

    fn get_limit(&self) -> &STAmount {
        if self.view_lowest {
            &self.low_limit
        } else {
            &self.high_limit
        }
    }

    fn get_limit_peer(&self) -> &STAmount {
        if self.view_lowest {
            &self.high_limit
        } else {
            &self.low_limit
        }
    }

    fn get_balance(&self) -> &STAmount {
        &self.balance
    }
}

fn parse_account_text(params: &JsonValue) -> Result<String, JsonValue> {
    let JsonValue::Object(object) = params else {
        return Err(missing_field_error("account"));
    };

    if let Some(account) = object.get("account") {
        let JsonValue::String(text) = account else {
            return Err(invalid_field_error("account"));
        };
        return Ok(text.clone());
    }

    if let Some(ident) = object.get("ident") {
        let JsonValue::String(text) = ident else {
            return Err(invalid_field_error("ident"));
        };
        return Ok(text.clone());
    }

    Err(missing_field_error("account"))
}

/// What one page of the `account_currencies` walk found.
struct CurrencyPage {
    send: BTreeSet<Currency>,
    receive: BTreeSet<Currency>,
    /// Entries whose currencies were added (at most `limit`).
    entries: usize,
    /// The `limit`-th entry and its owner directory page, if more remain.
    next: Option<(Uint256, u64)>,
}

/// rippled 3.5.0 `AccountCurrenciesHandler::process` walk (efb3a1eb82): add
/// the currencies of the first `limit` owner directory entries after
/// `start_after`; one more entry is read only to show that more remain.
fn collect_trustline_currencies<S: AccountCurrenciesSource>(
    source: &S,
    ledger: &LedgerLookupLedger,
    account_id: AccountID,
    start_after: Uint256,
    start_hint: u64,
    limit: u32,
) -> Option<CurrencyPage> {
    let mut send = BTreeSet::new();
    let mut receive = BTreeSet::new();
    let read_page = |page| source.read_owner_dir_page(ledger, account_id, page);
    // An unlimited role may pass u32::MAX; saturate so `limit + 1` cannot wrap.
    let probe_limit = limit.saturating_add(1);
    let mut count = 0u32;
    let mut last: Option<STLedgerEntry> = None;

    let walked = for_each_owner_dir_item_after(
        start_after,
        start_hint,
        probe_limit,
        read_page,
        |key| source.read_child_entry(ledger, key),
        |sle| {
            // The entry past `limit` must return true: only entries for
            // which this returns true count against `probe_limit`.
            let Some(sle) = sle else {
                return false;
            };
            count += 1;
            if count > limit {
                return true;
            }
            if count == limit {
                last = Some(sle.clone());
            }
            if let Some(line) = RpcTrustLine::make_item(account_id, sle) {
                let balance = line.get_balance();
                if *balance < *line.get_limit() {
                    receive.insert(balance.issue().currency);
                }
                let mut neg_balance = balance.clone();
                neg_balance.negate();
                if neg_balance < *line.get_limit_peer() {
                    send.insert(balance.issue().currency);
                }
            }
            true
        },
    );
    if !walked {
        return None;
    }

    // A marker only if an entry exists past the limit-th; a saturated
    // `probe_limit` means no paging.
    let next = (probe_limit > limit && count == probe_limit)
        .then(|| last.as_ref())
        .flatten()
        .map(|last| {
            (
                *last.key(),
                get_owner_dir_page(last, account_id, |page| {
                    source.read_owner_dir_page(ledger, account_id, page)
                }),
            )
        });

    send.remove(&bad_currency());
    receive.remove(&bad_currency());
    Some(CurrencyPage {
        send,
        receive,
        entries: count.min(limit) as usize,
        next,
    })
}

fn currency_array(values: &BTreeSet<Currency>) -> JsonValue {
    JsonValue::Array(
        values
            .iter()
            .map(|currency| JsonValue::String(currency_to_string(*currency)))
            .collect(),
    )
}

pub fn do_account_currencies<S: AccountCurrenciesSource>(
    request: &AccountCurrenciesRequest<'_>,
    source: &S,
) -> JsonValue {
    if let Err(status) = crate::handlers::ledger_lookup::validate_ledger_selector(request.params) {
        let mut error = JsonValue::Object(BTreeMap::new());
        status.inject(&mut error);
        return error;
    }
    tracing::trace!(target: "rpc", method = "account_currencies", "account_currencies query");
    let account_text = match parse_account_text(request.params) {
        Ok(text) => text,
        Err(error) => return error,
    };

    // rippled rpc-spec validates `limit` and `marker` with the request, before
    // the ledger lookup (efb3a1eb82). Both were ignored before 3.5.0.
    let limit = match read_limit_field(request.params, request.role, Tuning::ACCOUNT_CURRENCIES) {
        Ok(limit) => limit,
        Err(status) => {
            let mut error = JsonValue::Object(BTreeMap::new());
            status.inject(&mut error);
            return error;
        }
    };
    let parsed_marker = match parse_account_marker_param(request.params) {
        Ok(marker) => marker,
        Err(error) => return error,
    };

    let context = LedgerLookupContext {
        params: request.params,
        source,
        api_version: request.api_version,
        role: request.role,
    };
    let (ledger, mut result) = match lookup_ledger_with_result(&context) {
        Ok(value) => value,
        Err(status) => {
            let mut json = JsonValue::Object(BTreeMap::new());
            status.inject(&mut json);
            return json;
        }
    };

    let Some(account_id) = parse_base58_account_id(&account_text) else {
        Status::new(RpcErrorCode::ActMalformed).inject(&mut result);
        return result;
    };

    if source.read_account_root(&ledger, account_id).is_none() {
        return rpc_error(RpcErrorCode::ActNotFound);
    }

    let (start_after, start_hint) = parsed_marker.unwrap_or((Uint256::zero(), 0));
    if parsed_marker.is_some()
        && !is_on_owner_dir_page(&start_after, start_hint, |page| {
            source.read_owner_dir_page(&ledger, account_id, page)
        })
    {
        return rpc_error(RpcErrorCode::InvalidParams);
    }

    let Some(page) = collect_trustline_currencies(
        source,
        &ledger,
        account_id,
        start_after,
        start_hint,
        limit.max(1),
    ) else {
        // The marker was checked above, so the walk always finds its start.
        return rpc_error(RpcErrorCode::InvalidParams);
    };
    crate::state::request_load::set_load_type(owner_dir_walk_charge(page.entries));

    let JsonValue::Object(object) = &mut result else {
        return result;
    };
    if let Some((key, hint)) = page.next {
        object.insert("limit".to_owned(), JsonValue::Unsigned(u64::from(limit)));
        object.insert(
            "marker".to_owned(),
            JsonValue::String(format_account_marker(key, hint)),
        );
    }
    object.insert("send_currencies".to_owned(), currency_array(&page.send));
    object.insert(
        "receive_currencies".to_owned(),
        currency_array(&page.receive),
    );
    result
}
