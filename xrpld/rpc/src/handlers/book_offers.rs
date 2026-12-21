//! Narrow `book_offers` RPC handler slice.
//!
//! This ports the the reference implementation request parsing and result shaping flow without
//! inventing an `Application` or `NetworkOPs` clone. The handler owns the
//! ledger lookup and validation steps, then delegates page shaping to an
//! explicit runtime trait.

#![allow(clippy::too_many_arguments)]

use std::collections::BTreeMap;

use basics::base_uint::Uint256;
use protocol::{
    AccountID, Asset, Book, Currency, Issue, JsonValue, MPTID, MPTIssue, is_xrp_currency,
    no_account, parse_base58_account_id, to_currency, to_issuer, xrp_account,
};

use crate::commands::rpc_helpers::{
    expected_field_error, invalid_field_error, make_error_message, missing_field_error,
    read_limit_field,
};
use crate::handlers::ledger_lookup::{
    LedgerLookupContext, LedgerLookupLedger, LedgerLookupSource, RpcRole,
    lookup_ledger_with_result, validate_ledger_selector,
};
use crate::state::tuning::Tuning;
use crate::status::RpcErrorCode;

const TOO_BUSY_THRESHOLD: u32 = 200;

const TOO_BUSY_CODE: i32 = 9;
const TOO_BUSY_TOKEN: &str = "tooBusy";
const TOO_BUSY_MESSAGE: &str = "The server is too busy to help you now.";

const BAD_MARKET_CODE: i32 = 42;
const BAD_MARKET_TOKEN: &str = "badMarket";
const BAD_MARKET_MESSAGE: &str = "No such market.";

const DOMAIN_MALFORMED_CODE: i32 = 97;
const DOMAIN_MALFORMED_TOKEN: &str = "domainMalformed";

const SRC_CUR_MALFORMED_CODE: i32 = 69;
const SRC_CUR_MALFORMED_TOKEN: &str = "srcCurMalformed";

const DST_AMT_MALFORMED_CODE: i32 = 51;
const DST_AMT_MALFORMED_TOKEN: &str = "dstAmtMalformed";

const SRC_ISR_MALFORMED_CODE: i32 = 70;
const SRC_ISR_MALFORMED_TOKEN: &str = "srcIsrMalformed";

const DST_ISR_MALFORMED_CODE: i32 = 53;
const DST_ISR_MALFORMED_TOKEN: &str = "dstIsrMalformed";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BookOffersRequest<'a> {
    pub params: &'a JsonValue,
    pub api_version: u32,
    pub role: RpcRole,
}

pub trait BookOffersSource: LedgerLookupSource {
    fn client_job_count_gt(&self, threshold: u32) -> bool;
}

pub trait BookOffersRuntime {
    fn get_book_page(
        &self,
        ledger: &LedgerLookupLedger,
        book: Book,
        taker: AccountID,
        proof: bool,
        limit: u32,
        marker: JsonValue,
        result: &mut JsonValue,
    );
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

fn rpc_error(code: i32, token: &str, message: impl Into<String>) -> JsonValue {
    let mut error = JsonValue::Object(BTreeMap::new());
    let object = ensure_object(&mut error);
    object.insert("error".to_owned(), JsonValue::String(token.to_owned()));
    object.insert("error_code".to_owned(), JsonValue::Signed(i64::from(code)));
    object.insert(
        "error_message".to_owned(),
        JsonValue::String(message.into()),
    );
    error
}

fn too_busy_error() -> JsonValue {
    rpc_error(TOO_BUSY_CODE, TOO_BUSY_TOKEN, TOO_BUSY_MESSAGE)
}

fn bad_market_error() -> JsonValue {
    rpc_error(BAD_MARKET_CODE, BAD_MARKET_TOKEN, BAD_MARKET_MESSAGE)
}

fn domain_malformed_error() -> JsonValue {
    rpc_error(
        DOMAIN_MALFORMED_CODE,
        DOMAIN_MALFORMED_TOKEN,
        "Unable to parse domain.",
    )
}

fn currency_malformed_error(field: &str, code: i32, token: &str) -> JsonValue {
    rpc_error(
        code,
        token,
        format!("Invalid field '{field}', bad currency."),
    )
}

fn mpt_malformed_error(field: &str, code: i32, token: &str) -> JsonValue {
    rpc_error(code, token, format!("Invalid field '{field}'."))
}

fn issuer_unneeded_error(field: &str, code: i32, token: &str) -> JsonValue {
    rpc_error(
        code,
        token,
        format!("Unneeded field '{field}' for XRP currency specification."),
    )
}

fn issuer_malformed_error(field: &str, code: i32, token: &str, reason: &str) -> JsonValue {
    rpc_error(code, token, format!("Invalid field '{field}', {reason}"))
}

fn object_field_error(field: &str) -> JsonValue {
    make_error_message(
        RpcErrorCode::InvalidParams,
        format!("Invalid field '{field}', not object."),
    )
}

fn parse_taker(params: &JsonValue) -> Result<AccountID, JsonValue> {
    let JsonValue::Object(object) = params else {
        return Ok(no_account());
    };

    let Some(taker) = object.get("taker") else {
        return Ok(no_account());
    };

    let JsonValue::String(taker) = taker else {
        return Err(expected_field_error("taker", "string"));
    };

    parse_base58_account_id(taker).ok_or_else(|| invalid_field_error("taker"))
}

fn parse_domain(params: &JsonValue) -> Result<Option<Uint256>, JsonValue> {
    let JsonValue::Object(object) = params else {
        return Ok(None);
    };

    let Some(domain) = object.get("domain") else {
        return Ok(None);
    };

    let JsonValue::String(domain) = domain else {
        return Err(domain_malformed_error());
    };

    Uint256::from_hex(domain)
        .map(Some)
        .map_err(|_| domain_malformed_error())
}

fn parse_asset_leg(
    params: &JsonValue,
    leg_name: &'static str,
    currency_error_code: i32,
    currency_error_token: &'static str,
    issuer_error_code: i32,
    issuer_error_token: &'static str,
) -> Result<Asset, JsonValue> {
    let JsonValue::Object(object) = params else {
        return Err(missing_field_error(leg_name));
    };

    let Some(leg_value) = object.get(leg_name) else {
        return Err(missing_field_error(leg_name));
    };

    let leg_object = match leg_value {
        JsonValue::Object(object) => Some(object),
        JsonValue::Null => None,
        _ => return Err(object_field_error(leg_name)),
    };

    let mpt_field = format!("{leg_name}.mpt_issuance_id");
    if let Some(mpt_value) = leg_object.and_then(|object| object.get("mpt_issuance_id")) {
        if leg_object
            .is_some_and(|object| object.contains_key("currency") || object.contains_key("issuer"))
        {
            return Err(invalid_field_error(leg_name));
        }
        let JsonValue::String(mpt_id) = mpt_value else {
            return Err(expected_field_error(
                format!("{leg_name}.currency"),
                "string",
            ));
        };
        return MPTID::from_hex(mpt_id)
            .map(|id| Asset::from(MPTIssue::new(id)))
            .map_err(|_| {
                mpt_malformed_error(&mpt_field, currency_error_code, currency_error_token)
            });
    }

    let currency_field = format!("{leg_name}.currency");
    let currency_text = match leg_object.and_then(|object| object.get("currency")) {
        Some(JsonValue::String(currency)) => currency.clone(),
        Some(_) => return Err(expected_field_error(&currency_field, "string")),
        None => return Err(missing_field_error(&currency_field)),
    };

    let mut currency = Currency::zero();
    if !to_currency(&mut currency, &currency_text) {
        return Err(currency_malformed_error(
            &currency_field,
            currency_error_code,
            currency_error_token,
        ));
    }

    let issuer_field = format!("{leg_name}.issuer");
    let issuer = match leg_object.and_then(|object| object.get("issuer")) {
        None => xrp_account(),
        Some(JsonValue::String(issuer)) => {
            let mut parsed = no_account();
            if !to_issuer(&mut parsed, issuer) {
                return Err(issuer_malformed_error(
                    &issuer_field,
                    issuer_error_code,
                    issuer_error_token,
                    "bad issuer.",
                ));
            }

            if parsed == no_account() {
                return Err(issuer_malformed_error(
                    &issuer_field,
                    issuer_error_code,
                    issuer_error_token,
                    "bad issuer account one.",
                ));
            }

            parsed
        }
        Some(_) => return Err(expected_field_error(&issuer_field, "string")),
    };

    if is_xrp_currency(currency) && issuer != xrp_account() {
        return Err(issuer_unneeded_error(
            &issuer_field,
            issuer_error_code,
            issuer_error_token,
        ));
    }

    if !is_xrp_currency(currency) && issuer == xrp_account() {
        return Err(issuer_malformed_error(
            &issuer_field,
            issuer_error_code,
            issuer_error_token,
            "expected non-XRP issuer.",
        ));
    }

    Ok(Asset::from(Issue::new(currency, issuer)))
}

fn parse_taker_pays(params: &JsonValue) -> Result<Asset, JsonValue> {
    parse_asset_leg(
        params,
        "taker_pays",
        SRC_CUR_MALFORMED_CODE,
        SRC_CUR_MALFORMED_TOKEN,
        SRC_ISR_MALFORMED_CODE,
        SRC_ISR_MALFORMED_TOKEN,
    )
}

fn parse_taker_gets(params: &JsonValue) -> Result<Asset, JsonValue> {
    parse_asset_leg(
        params,
        "taker_gets",
        DST_AMT_MALFORMED_CODE,
        DST_AMT_MALFORMED_TOKEN,
        DST_ISR_MALFORMED_CODE,
        DST_ISR_MALFORMED_TOKEN,
    )
}

fn parse_book_request(
    params: &JsonValue,
    role: RpcRole,
) -> Result<(Book, AccountID, bool, u32, JsonValue), JsonValue> {
    let pay = parse_taker_pays(params)?;
    let get = parse_taker_gets(params)?;
    let taker = parse_taker(params)?;
    let domain = parse_domain(params)?;

    let limit = match read_limit_field(params, role, Tuning::BOOK_OFFERS) {
        Ok(limit) => limit,
        Err(status) => {
            let mut error = JsonValue::Object(BTreeMap::new());
            status.inject(&mut error);
            return Err(error);
        }
    };

    let proof = matches!(params, JsonValue::Object(object) if object.contains_key("proof"));
    let marker = match params {
        JsonValue::Object(object) => object.get("marker").cloned().unwrap_or(JsonValue::Null),
        _ => JsonValue::Null,
    };

    Ok((Book::new(pay, get, domain), taker, proof, limit, marker))
}

pub fn do_book_offers<S, R>(request: &BookOffersRequest<'_>, source: &S, runtime: &R) -> JsonValue
where
    S: BookOffersSource,
    R: BookOffersRuntime,
{
    tracing::trace!(target: "rpc", method = "book_offers", "book_offers query");
    // rippled `BookOffersHandler` (rippled #8626): the spec parses and
    // validates the whole request (ledger selector first, then `taker_pays`
    // in full, `taker_gets`, `taker`, `domain` and `limit`) before the
    // handler checks `tooBusy`, resolves the ledger (`lgrNotFound`) and
    // compares the two sides (`badMarket`).
    if let Err(status) = validate_ledger_selector(request.params) {
        let mut error = JsonValue::Object(BTreeMap::new());
        status.inject(&mut error);
        return error;
    }

    let (book, taker, proof, limit, marker) = match parse_book_request(request.params, request.role)
    {
        Ok(parsed) => parsed,
        Err(error) => return error,
    };

    if source.client_job_count_gt(TOO_BUSY_THRESHOLD) {
        return too_busy_error();
    }

    let context = LedgerLookupContext {
        params: request.params,
        source,
        api_version: request.api_version,
        role: request.role,
    };

    let (ledger, mut result) = match lookup_ledger_with_result(&context) {
        Ok(ledger) => ledger,
        Err(status) => {
            let mut error = JsonValue::Object(BTreeMap::new());
            status.inject(&mut error);
            return error;
        }
    };

    if book.r#in == book.out {
        return bad_market_error();
    }

    runtime.get_book_page(&ledger, book, taker, proof, limit, marker, &mut result);
    // rippled `doBookOffers`: `context.loadType = kFeeMediumBurdenRpc` after
    // `getBookPage`.
    crate::state::request_load::set_load_type(crate::state::context::RpcLoadType::MediumBurden);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// One open ledger (seq 10); `busy` makes the job queue report overload.
    struct Mock {
        busy: bool,
    }

    fn current() -> LedgerLookupLedger {
        LedgerLookupLedger {
            hash: Uint256::zero(),
            seq: 10,
            open: true,
        }
    }

    impl LedgerLookupSource for Mock {
        fn get_ledger_by_hash(&self, _hash: Uint256) -> Option<LedgerLookupLedger> {
            None
        }
        fn get_ledger_by_seq(&self, _seq: u32) -> Option<LedgerLookupLedger> {
            None
        }
        fn get_current_ledger(&self) -> Option<LedgerLookupLedger> {
            Some(current())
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

    impl BookOffersSource for Mock {
        fn client_job_count_gt(&self, _threshold: u32) -> bool {
            self.busy
        }
    }

    impl BookOffersRuntime for Mock {
        fn get_book_page(
            &self,
            _ledger: &LedgerLookupLedger,
            _book: Book,
            _taker: AccountID,
            _proof: bool,
            _limit: u32,
            _marker: JsonValue,
            result: &mut JsonValue,
        ) {
            ensure_object(result).insert("offers".to_owned(), JsonValue::Array(vec![]));
        }
    }

    fn obj(fields: &[(&str, JsonValue)]) -> JsonValue {
        JsonValue::Object(
            fields
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect(),
        )
    }

    fn s(text: &str) -> JsonValue {
        JsonValue::String(text.to_owned())
    }

    fn xrp() -> JsonValue {
        obj(&[("currency", s("XRP"))])
    }

    fn usd() -> JsonValue {
        obj(&[
            ("currency", s("USD")),
            ("issuer", s("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh")),
        ])
    }

    fn call(params: &JsonValue, busy: bool) -> (String, String) {
        let mock = Mock { busy };
        let result = do_book_offers(
            &BookOffersRequest {
                params,
                api_version: 1,
                role: RpcRole::User,
            },
            &mock,
            &mock,
        );
        let JsonValue::Object(result) = result else {
            panic!("object")
        };
        let text = |key: &str| match result.get(key) {
            Some(JsonValue::String(text)) => text.clone(),
            _ => String::new(),
        };
        (text("error"), text("error_message"))
    }

    /// rippled #8626: every invalid parameter is reported before `tooBusy`.
    #[test]
    fn invalid_parameter_is_reported_before_too_busy() {
        let (error, message) = call(&obj(&[("taker_gets", usd())]), true);
        assert_eq!(error, "invalidParams");
        assert_eq!(message, "Missing field 'taker_pays'.");

        let (error, _) = call(&obj(&[("taker_pays", xrp()), ("taker_gets", usd())]), true);
        assert_eq!(error, "tooBusy");
    }

    /// rippled #8626 (Book_test): a missing ledger is reported only after
    /// the request parameters are valid.
    #[test]
    fn invalid_parameter_is_reported_before_lgr_not_found() {
        let (error, message) = call(&obj(&[("ledger_index", JsonValue::Unsigned(1000))]), false);
        assert_eq!(error, "invalidParams");
        assert_eq!(message, "Missing field 'taker_pays'.");

        let (error, _) = call(
            &obj(&[
                ("ledger_index", JsonValue::Unsigned(1000)),
                ("taker_pays", xrp()),
                ("taker_gets", usd()),
            ]),
            false,
        );
        assert_eq!(error, "lgrNotFound");
    }

    /// An invalid ledger selector is still reported before anything else.
    #[test]
    fn invalid_ledger_selector_is_reported_first() {
        let (error, message) = call(&obj(&[("ledger_index", JsonValue::Bool(true))]), true);
        assert_eq!(error, "invalidParams");
        assert_eq!(
            message,
            "Invalid field 'ledger_index', not string or number."
        );
    }

    /// rippled #8626: `limit` is validated with the other parameters, so a
    /// bad limit is reported before `badMarket`.
    #[test]
    fn invalid_limit_is_reported_before_bad_market() {
        let (error, message) = call(
            &obj(&[
                ("taker_pays", xrp()),
                ("taker_gets", xrp()),
                ("limit", s("ten")),
            ]),
            false,
        );
        assert_eq!(error, "invalidParams", "{message}");

        let (error, _) = call(&obj(&[("taker_pays", xrp()), ("taker_gets", xrp())]), false);
        assert_eq!(error, "badMarket");
    }

    /// rippled #8626: `taker_pays` is checked in full before `taker_gets`.
    #[test]
    fn taker_pays_is_checked_in_full_before_taker_gets() {
        let (error, message) = call(
            &obj(&[
                ("taker_pays", JsonValue::Object(BTreeMap::new())),
                ("taker_gets", s("not an object")),
            ]),
            false,
        );
        assert_eq!(error, "invalidParams");
        assert_eq!(message, "Missing field 'taker_pays.currency'.");

        let (error, message) = call(
            &obj(&[("ledger_index", s("validated")), ("taker_pays", xrp())]),
            false,
        );
        assert_eq!(error, "invalidParams");
        assert_eq!(message, "Missing field 'taker_gets'.");
    }
}
