//! Narrow `amm_info` RPC handler slice.
//!
//! This ports the the reference implementation parameter validation and the AMM-entry shaping
//! that the landed Rust protocol and ledger helpers can support honestly. It
//! keeps the AMM selector, account/root validation, pool-balance lookup,
//! vote-slot shaping, auction-slot shaping, and freeze-flag reporting explicit.

use std::collections::BTreeMap;

use basics::base_uint::Uint256;
use basics::chrono::{NetClockTimePoint, to_string_iso};
use protocol::{
    AUCTION_SLOT_TIME_INTERVALS, AccountID, Asset, Issue, JsonOptions, JsonValue, STArray,
    STLedgerEntry, STObject, StBase, amm, amm_auction_time_slot, get_field_by_symbol,
    is_xrp_currency, issue_from_json, line, parse_base58_account_id, to_base58,
};

use crate::commands::rpc_helpers::rpc_error;
use crate::ledger_lookup::{
    LedgerLookupContext, LedgerLookupLedger, LedgerLookupSource, RpcRole, lookup_ledger_with_result,
};
use crate::status::RpcErrorCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmmInfoRequest<'a> {
    pub params: &'a JsonValue,
    pub api_version: u32,
    pub role: RpcRole,
}

pub trait AmmInfoSource: LedgerLookupSource {
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry>;

    fn read_ledger_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry>;

    fn parent_close_time(&self, ledger: &LedgerLookupLedger) -> u32;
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

fn json_value_as_string(value: &JsonValue) -> String {
    match value {
        JsonValue::String(text) => text.clone(),
        JsonValue::Signed(value) => value.to_string(),
        JsonValue::Unsigned(value) => value.to_string(),
        JsonValue::Bool(value) => value.to_string(),
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) | JsonValue::Raw(_) => {
            String::new()
        }
    }
}

fn invalid_parameters(params: &JsonValue) -> bool {
    let JsonValue::Object(object) = params else {
        return true;
    };

    let has_asset = object.contains_key("asset");
    let has_asset2 = object.contains_key("asset2");
    let has_amm_account = object.contains_key("amm_account");
    (has_asset != has_asset2) || (has_asset == has_amm_account)
}

fn parse_amm_account(value: &JsonValue) -> Option<AccountID> {
    parse_base58_account_id(&json_value_as_string(value))
}

fn parse_issue(value: &JsonValue) -> Result<Issue, JsonValue> {
    issue_from_json(value).map_err(|_| rpc_error(RpcErrorCode::IssueMalformed))
}

fn read_amm_entry<S: AmmInfoSource>(
    source: &S,
    ledger: &LedgerLookupLedger,
    entry_index: Uint256,
) -> Result<STLedgerEntry, JsonValue> {
    source
        .read_ledger_entry(ledger, entry_index)
        .ok_or_else(|| rpc_error(RpcErrorCode::ActNotFound))
}

fn parse_assets(params: &JsonValue) -> Result<(Option<Issue>, Option<Issue>), JsonValue> {
    let JsonValue::Object(object) = params else {
        return Ok((None, None));
    };

    let issue1 = if object.contains_key("asset") {
        Some(parse_issue(
            object.get("asset").expect("asset key should be present"),
        )?)
    } else {
        None
    };
    let issue2 = if object.contains_key("asset2") {
        Some(parse_issue(
            object.get("asset2").expect("asset2 key should be present"),
        )?)
    } else {
        None
    };
    Ok((issue1, issue2))
}

fn shape_vote_slots(vote_slots: &STArray) -> JsonValue {
    let mut output = Vec::with_capacity(vote_slots.len());
    for vote in vote_slots.iter() {
        let mut object = BTreeMap::new();
        object.insert(
            "account".to_owned(),
            JsonValue::String(to_base58(
                vote.get_account_id(get_field_by_symbol("sfAccount")),
            )),
        );
        object.insert(
            "trading_fee".to_owned(),
            JsonValue::Unsigned(u64::from(
                vote.get_field_u16(get_field_by_symbol("sfTradingFee")),
            )),
        );
        object.insert(
            "vote_weight".to_owned(),
            JsonValue::Unsigned(u64::from(
                vote.get_field_u32(get_field_by_symbol("sfVoteWeight")),
            )),
        );
        output.push(JsonValue::Object(object));
    }
    JsonValue::Array(output)
}

fn expiration_to_iso8601(expiration: u32) -> String {
    let iso = to_string_iso(NetClockTimePoint::new(expiration));
    match iso.strip_suffix('Z') {
        Some(utc) => format!("{utc}+0000"),
        None => iso,
    }
}

fn shape_auction_slot(slot: &STObject, parent_close_time: u32) -> JsonValue {
    let mut object = BTreeMap::new();
    object.insert(
        "account".to_owned(),
        JsonValue::String(to_base58(
            slot.get_account_id(get_field_by_symbol("sfAccount")),
        )),
    );
    object.insert(
        "discounted_fee".to_owned(),
        JsonValue::Unsigned(u64::from(
            slot.get_field_u16(get_field_by_symbol("sfDiscountedFee")),
        )),
    );
    object.insert(
        "expiration".to_owned(),
        JsonValue::String(expiration_to_iso8601(
            slot.get_field_u32(get_field_by_symbol("sfExpiration")),
        )),
    );
    object.insert(
        "time_interval".to_owned(),
        JsonValue::Unsigned(u64::from(
            amm_auction_time_slot(u64::from(parent_close_time), slot)
                .map_or(AUCTION_SLOT_TIME_INTERVALS, u16::from),
        )),
    );
    object.insert(
        "price".to_owned(),
        slot.get_field_amount(get_field_by_symbol("sfPrice"))
            .json(protocol::JsonOptions::NONE),
    );

    if slot.is_field_present(get_field_by_symbol("sfAuthAccounts")) {
        let mut auth_accounts = Vec::new();
        for auth in slot
            .get_field_array(get_field_by_symbol("sfAuthAccounts"))
            .iter()
        {
            let mut auth_object = BTreeMap::new();
            auth_object.insert(
                "account".to_owned(),
                JsonValue::String(to_base58(
                    auth.get_account_id(get_field_by_symbol("sfAccount")),
                )),
            );
            auth_accounts.push(JsonValue::Object(auth_object));
        }
        // rippled AMMInfo.cpp appends to a default (null) json::Value, so an
        // empty AuthAccounts array renders as null.
        let auth_accounts = if auth_accounts.is_empty() {
            JsonValue::Null
        } else {
            JsonValue::Array(auth_accounts)
        };
        object.insert("auth_accounts".to_owned(), auth_accounts);
    }

    JsonValue::Object(object)
}

fn amm_account_holds<S: AmmInfoSource>(
    source: &S,
    ledger: &LedgerLookupLedger,
    amm_account: AccountID,
    issue: Issue,
) -> protocol::STAmount {
    if is_xrp_currency(issue.currency) {
        return source
            .read_account_root(ledger, amm_account)
            .map(|root| root.get_field_amount(get_field_by_symbol("sfBalance")))
            .unwrap_or_else(|| protocol::STAmount::new_native(0, false));
    }

    let mut amount = source
        .read_ledger_entry(ledger, line(amm_account, issue.account, issue.currency).key)
        .map(|entry| entry.get_field_amount(get_field_by_symbol("sfBalance")))
        .unwrap_or_else(|| {
            protocol::STAmount::new_with_asset(get_field_by_symbol("sfBalance"), issue, 0, 0, false)
        });
    if amm_account > issue.account {
        amount.negate();
    }
    amount.set_issuer(issue.account);
    amount
}

fn shape_amm_json<S: AmmInfoSource>(
    source: &S,
    ledger: &LedgerLookupLedger,
    amm_entry: &STLedgerEntry,
    issue1: Issue,
    issue2: Issue,
) -> JsonValue {
    let amm_account_id = amm_entry.get_account_id(get_field_by_symbol("sfAccount"));
    let amount = amm_account_holds(source, ledger, amm_account_id, issue1);
    let amount2 = amm_account_holds(source, ledger, amm_account_id, issue2);
    let mut object = BTreeMap::new();

    object.insert(
        "account".to_owned(),
        JsonValue::String(to_base58(amm_account_id)),
    );
    object.insert("amount".to_owned(), amount.json(JsonOptions::NONE));
    object.insert("amount2".to_owned(), amount2.json(JsonOptions::NONE));
    object.insert(
        "trading_fee".to_owned(),
        JsonValue::Unsigned(u64::from(
            amm_entry.get_field_u16(get_field_by_symbol("sfTradingFee")),
        )),
    );
    object.insert(
        "lp_token".to_owned(),
        amm_entry
            .get_field_amount(get_field_by_symbol("sfLPTokenBalance"))
            .json(JsonOptions::NONE),
    );

    if amm_entry.is_field_present(get_field_by_symbol("sfVoteSlots")) {
        let vote_slots = amm_entry.get_field_array(get_field_by_symbol("sfVoteSlots"));
        if !vote_slots.is_empty() {
            object.insert("vote_slots".to_owned(), shape_vote_slots(&vote_slots));
        }
    }

    if amm_entry.is_field_present(get_field_by_symbol("sfAuctionSlot")) {
        let slot = amm_entry.get_field_object(get_field_by_symbol("sfAuctionSlot"));
        if slot.is_field_present(get_field_by_symbol("sfAccount")) {
            object.insert(
                "auction_slot".to_owned(),
                shape_auction_slot(&slot, source.parent_close_time(ledger)),
            );
        }
    }

    if !is_xrp_currency(issue1.currency) {
        let frozen = is_frozen_like(source, ledger, amm_account_id, issue1);
        object.insert("asset_frozen".to_owned(), JsonValue::Bool(frozen));
    }
    if !is_xrp_currency(issue2.currency) {
        let frozen = is_frozen_like(source, ledger, amm_account_id, issue2);
        object.insert("asset2_frozen".to_owned(), JsonValue::Bool(frozen));
    }

    JsonValue::Object(object)
}

fn is_frozen_like<S: AmmInfoSource>(
    source: &S,
    ledger: &LedgerLookupLedger,
    amm_account: AccountID,
    issue: Issue,
) -> bool {
    if is_xrp_currency(issue.currency) {
        return false;
    }

    if source
        .read_account_root(ledger, issue.account)
        .is_some_and(|root| root.is_flag(protocol::lsfGlobalFreeze))
    {
        return true;
    }

    if issue.account == amm_account {
        return false;
    }

    let Some(line_entry) =
        source.read_ledger_entry(ledger, line(amm_account, issue.account, issue.currency).key)
    else {
        return false;
    };

    line_entry.is_flag(if issue.account > amm_account {
        protocol::lsfHighFreeze
    } else {
        protocol::lsfLowFreeze
    })
}

pub fn do_amm_info<S: AmmInfoSource>(request: &AmmInfoRequest<'_>, source: &S) -> JsonValue {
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

    // rippled AMMInfo.cpp injects errors found after the ledger lookup into
    // the lookup result, so they keep ledger_hash, ledger_index and
    // validated.
    match amm_json_for_ledger(request, source, &ledger) {
        Ok(amm_json) => {
            ensure_object(&mut result).insert("amm".to_owned(), amm_json);
        }
        Err(JsonValue::Object(error)) => ensure_object(&mut result).extend(error),
        Err(error) => return error,
    }
    result
}

fn amm_json_for_ledger<S: AmmInfoSource>(
    request: &AmmInfoRequest<'_>,
    source: &S,
    ledger: &LedgerLookupLedger,
) -> Result<JsonValue, JsonValue> {
    let ledger = *ledger;
    if request.api_version < 3 && invalid_parameters(request.params) {
        return Err(rpc_error(RpcErrorCode::InvalidParams));
    }

    let (asset1, asset2) = match parse_assets(request.params) {
        Ok(assets) => assets,
        Err(error) => return Err(error),
    };

    let JsonValue::Object(object) = request.params else {
        return Err(rpc_error(RpcErrorCode::InvalidParams));
    };

    let mut amm_account = None;
    if let Some(value) = object.get("amm_account") {
        let Some(parsed) = parse_amm_account(value) else {
            return Err(rpc_error(RpcErrorCode::ActMalformed));
        };
        if source.read_account_root(&ledger, parsed).is_none() {
            return Err(rpc_error(RpcErrorCode::ActMalformed));
        }
        amm_account = Some(parsed);
    }

    if let Some(value) = object.get("account") {
        let Some(parsed) = parse_amm_account(value) else {
            return Err(rpc_error(RpcErrorCode::ActMalformed));
        };
        if source.read_account_root(&ledger, parsed).is_none() {
            return Err(rpc_error(RpcErrorCode::ActMalformed));
        }
    }

    if request.api_version >= 3 && invalid_parameters(request.params) {
        return Err(rpc_error(RpcErrorCode::InvalidParams));
    }

    let amm_key = if let (Some(issue1), Some(issue2)) = (asset1, asset2) {
        amm(Asset::from(issue1), Asset::from(issue2)).key
    } else if let Some(amm_account) = amm_account {
        let account_root = match source.read_account_root(&ledger, amm_account) {
            Some(root) => root,
            None => return Err(rpc_error(RpcErrorCode::ActMalformed)),
        };
        let amm_id = account_root.get_field_h256(get_field_by_symbol("sfAMMID"));
        if amm_id.is_zero() {
            return Err(rpc_error(RpcErrorCode::ActNotFound));
        }
        amm_id
    } else {
        return Err(rpc_error(RpcErrorCode::InvalidParams));
    };

    let amm_entry = match read_amm_entry(source, &ledger, amm_key) {
        Ok(entry) => entry,
        Err(error) => return Err(error),
    };

    let (issue1, issue2) = if let (Some(issue1), Some(issue2)) = (asset1, asset2) {
        (issue1, issue2)
    } else {
        let issue1 = match amm_entry
            .get_field_issue(get_field_by_symbol("sfAsset"))
            .asset()
        {
            Asset::Issue(issue) => issue,
            Asset::MPTIssue(_) => return Err(rpc_error(RpcErrorCode::InvalidParams)),
        };
        let issue2 = match amm_entry
            .get_field_issue(get_field_by_symbol("sfAsset2"))
            .asset()
        {
            Asset::Issue(issue) => issue,
            Asset::MPTIssue(_) => return Err(rpc_error(RpcErrorCode::InvalidParams)),
        };
        (issue1, issue2)
    };

    Ok(shape_amm_json(source, &ledger, &amm_entry, issue1, issue2))
}

#[cfg(test)]
mod tests {
    use super::{expiration_to_iso8601, shape_auction_slot};
    use protocol::{JsonValue, STAmount, STObject, get_field_by_symbol, xrp_account, xrp_issue};

    fn auction_slot(expiration: u32) -> STObject {
        let mut slot = STObject::new(get_field_by_symbol("sfAuctionSlot"));
        slot.set_account_id(get_field_by_symbol("sfAccount"), xrp_account());
        slot.set_field_u16(get_field_by_symbol("sfDiscountedFee"), 10);
        slot.set_field_u32(get_field_by_symbol("sfExpiration"), expiration);
        slot.set_field_amount(
            get_field_by_symbol("sfPrice"),
            STAmount::new_with_asset(get_field_by_symbol("sfPrice"), xrp_issue(), 1, 0, false),
        );
        slot
    }

    fn time_interval(expiration: u32, parent_close_time: u32) -> u64 {
        let JsonValue::Object(shaped) =
            shape_auction_slot(&auction_slot(expiration), parent_close_time)
        else {
            panic!("auction slot should be an object");
        };
        let Some(JsonValue::Unsigned(interval)) = shaped.get("time_interval") else {
            panic!("time_interval should be unsigned");
        };
        *interval
    }

    #[test]
    fn auction_slot_time_interval_matches_reference_boundaries() {
        let expiration = 100_000;
        let start = expiration - protocol::TOTAL_TIME_SLOT_SECS;

        assert_eq!(time_interval(expiration, start - 1), 20);
        assert_eq!(time_interval(expiration, start), 0);
        assert_eq!(
            time_interval(
                expiration,
                start + protocol::AUCTION_SLOT_INTERVAL_DURATION - 1,
            ),
            0
        );
        assert_eq!(
            time_interval(expiration, start + protocol::AUCTION_SLOT_INTERVAL_DURATION,),
            1
        );
        assert_eq!(time_interval(expiration, expiration - 1), 19);
        assert_eq!(time_interval(expiration, expiration), 20);
    }

    #[test]
    fn auction_slot_time_interval_uses_fallback_for_invalid_expiration() {
        assert_eq!(
            time_interval(protocol::TOTAL_TIME_SLOT_SECS - 1, 0),
            u64::from(protocol::AUCTION_SLOT_TIME_INTERVALS)
        );
    }

    /// rippled AMMInfo.cpp fills `auth_accounts` by appending to a default
    /// json::Value, so a present but empty AuthAccounts renders as null.
    /// Quaxar used to render `[]` (mainnet, 2026-11-24).
    #[test]
    fn auction_slot_empty_auth_accounts_render_as_null() {
        let mut slot = auction_slot(100_000);
        slot.set_field_array(
            get_field_by_symbol("sfAuthAccounts"),
            protocol::STArray::new(get_field_by_symbol("sfAuthAccounts")),
        );
        let JsonValue::Object(shaped) = shape_auction_slot(&slot, 0) else {
            panic!("auction slot should be an object");
        };
        assert_eq!(shaped.get("auth_accounts"), Some(&JsonValue::Null));

        let JsonValue::Object(shaped) = shape_auction_slot(&auction_slot(100_000), 0) else {
            panic!("auction slot should be an object");
        };
        assert_eq!(shaped.get("auth_accounts"), None, "absent stays absent");
    }

    #[test]
    fn auction_slot_expiration_uses_ripple_epoch_and_numeric_utc_offset() {
        assert_eq!(expiration_to_iso8601(0), "2000-01-01T00:00:00+0000");
        assert_eq!(expiration_to_iso8601(123_456), "2000-01-02T10:17:36+0000");
    }
    mod errors_carry_ledger_fields {
        use super::super::{AmmInfoRequest, AmmInfoSource, do_amm_info};
        use crate::ledger_lookup::{LedgerLookupLedger, LedgerLookupSource, RpcRole};
        use basics::base_uint::Uint256;
        use protocol::{AccountID, JsonValue, STLedgerEntry};
        use std::collections::BTreeMap;
        use std::time::Duration;

        /// An open ledger (seq 10) with no account roots and no AMMs.
        struct Empty;

        impl LedgerLookupSource for Empty {
            fn get_ledger_by_hash(&self, _hash: Uint256) -> Option<LedgerLookupLedger> {
                None
            }
            fn get_ledger_by_seq(&self, _seq: u32) -> Option<LedgerLookupLedger> {
                None
            }
            fn get_current_ledger(&self) -> Option<LedgerLookupLedger> {
                Some(LedgerLookupLedger {
                    hash: Uint256::zero(),
                    seq: 10,
                    open: true,
                })
            }
            fn get_closed_ledger(&self) -> Option<LedgerLookupLedger> {
                None
            }
            fn get_validated_ledger(&self) -> Option<LedgerLookupLedger> {
                None
            }
            fn get_valid_ledger_index(&self) -> u32 {
                0
            }
            fn get_validated_ledger_age(&self) -> Duration {
                Duration::ZERO
            }
            fn is_validated(&self, _ledger: &LedgerLookupLedger) -> bool {
                false
            }
            fn standalone(&self) -> bool {
                true
            }
        }

        impl AmmInfoSource for Empty {
            fn read_account_root(
                &self,
                _ledger: &LedgerLookupLedger,
                _account_id: AccountID,
            ) -> Option<STLedgerEntry> {
                None
            }
            fn read_ledger_entry(
                &self,
                _ledger: &LedgerLookupLedger,
                _entry_index: Uint256,
            ) -> Option<STLedgerEntry> {
                None
            }
            fn parent_close_time(&self, _ledger: &LedgerLookupLedger) -> u32 {
                0
            }
        }

        fn obj(fields: Vec<(&str, JsonValue)>) -> JsonValue {
            JsonValue::Object(
                fields
                    .into_iter()
                    .map(|(key, value)| (key.to_owned(), value))
                    .collect(),
            )
        }

        fn s(text: &str) -> JsonValue {
            JsonValue::String(text.to_owned())
        }

        const GW: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        const BOGIE: &str = "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe";

        fn xrp() -> JsonValue {
            obj(vec![("currency", s("XRP"))])
        }

        fn usd() -> JsonValue {
            obj(vec![("currency", s("USD")), ("issuer", s(GW))])
        }

        fn with_assets(asset: JsonValue, asset2: JsonValue) -> Vec<(&'static str, JsonValue)> {
            vec![("asset", asset), ("asset2", asset2)]
        }

        fn call(params: Vec<(&str, JsonValue)>, api_version: u32) -> BTreeMap<String, JsonValue> {
            let params = obj(params);
            let JsonValue::Object(result) = do_amm_info(
                &AmmInfoRequest {
                    params: &params,
                    api_version,
                    role: RpcRole::User,
                },
                &Empty,
            ) else {
                panic!("object");
            };
            result
        }

        fn expect_error(
            params: Vec<(&str, JsonValue)>,
            error: &str,
            message: &str,
            api_version: u32,
        ) {
            let result = call(params, api_version);
            assert_eq!(result.get("error"), Some(&s(error)), "{result:?}");
            assert_eq!(result.get("error_message"), Some(&s(message)), "{result:?}");
            assert!(result.contains_key("ledger_current_index"), "{result:?}");
            assert!(result.contains_key("validated"), "{result:?}");
        }

        /// rippled AMMInfo_test testErrorsCarryLedgerFields (rippled #8626).
        #[test]
        fn amm_info_errors_carry_the_ledger_fields() {
            let issue = "Issue is malformed.";
            expect_error(with_assets(s("XRP"), usd()), "issueMalformed", issue, 1);
            expect_error(
                with_assets(xrp(), obj(vec![("currency", s("USD"))])),
                "issueMalformed",
                issue,
                1,
            );
            expect_error(
                with_assets(xrp(), obj(vec![("mpt_issuance_id", s("NOTHEX"))])),
                "issueMalformed",
                issue,
                1,
            );
            expect_error(
                with_assets(JsonValue::Null, usd()),
                "issueMalformed",
                issue,
                1,
            );

            for account in [JsonValue::Unsigned(42), JsonValue::Null, s(BOGIE)] {
                let mut params = with_assets(xrp(), usd());
                params.push(("account", account));
                expect_error(params, "actMalformed", "Account malformed.", 1);
            }

            expect_error(
                vec![("amm_account", s(BOGIE))],
                "actMalformed",
                "Account malformed.",
                1,
            );
            expect_error(
                vec![("asset", xrp())],
                "invalidParams",
                "Invalid parameters.",
                1,
            );
            let asset_and_account = || vec![("asset", xrp()), ("account", s(BOGIE))];
            expect_error(
                asset_and_account(),
                "invalidParams",
                "Invalid parameters.",
                1,
            );
            expect_error(asset_and_account(), "actMalformed", "Account malformed.", 3);
            expect_error(
                with_assets(usd(), usd()),
                "actNotFound",
                "Account not found.",
                1,
            );

            let mut params = with_assets(xrp(), usd());
            params.push(("ledger_index", JsonValue::Unsigned(1000)));
            let result = call(params, 1);
            assert_eq!(result.get("error"), Some(&s("lgrNotFound")));
            assert!(!result.contains_key("ledger_current_index"));
            assert!(!result.contains_key("validated"));
        }
    }
}
