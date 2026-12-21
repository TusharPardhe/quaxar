//! `get_aggregate_price` RPC handler — full reference the reference source parity.
//!
//! Aggregates oracle price data across multiple oracle objects for a given
//! base/quote asset pair. Computes mean, median, standard deviation, and
//! optionally trims outliers.
//!
//! Error order follows rippled `GetAggregatePriceHandler` (rippled #8626):
//! the ledger selector, the `oracles` array shape, `base_asset`,
//! `quote_asset`, `trim` and `time_threshold` are checked before the ledger
//! is resolved. The errors of a bad `oracles` element are reported after the
//! ledger is resolved, so they carry the ledger fields, as do
//! `objectNotFound` and the success response.

use std::collections::{BTreeMap, BTreeSet};

use protocol::{
    AccountID, JsonValue, bad_currency, currency_from_string, no_currency, parse_base58_account_id,
};

use crate::commands::rpc_helpers::rpc_error;
use crate::handlers::ledger_lookup::{
    LedgerLookupContext, LedgerLookupLedger, LedgerLookupSource, RpcRole,
    lookup_ledger_with_result, validate_ledger_selector,
};
use crate::status::RpcErrorCode;

/// Constants matching reference the reference source
const MAX_ORACLES: usize = 200;
const MAX_TRIM: u32 = 25;
const MAX_HISTORY: usize = 20;

/// A collected price entry: (lastUpdateTime, price as f64)
#[derive(Debug, Clone)]
struct PriceEntry {
    last_update_time: u32,
    price: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GetAggregatePriceRequest<'a> {
    pub params: &'a JsonValue,
    pub api_version: u32,
    pub role: RpcRole,
}

/// Trait for ledger access — allows testing without a real ledger.
pub trait AggregatePriceSource: LedgerLookupSource {
    /// Read an Oracle SLE by account + document_id in the selected ledger.
    /// Returns the PriceDataSeries array and LastUpdateTime if found.
    fn read_oracle(
        &self,
        ledger: &LedgerLookupLedger,
        account: AccountID,
        document_id: u32,
    ) -> Option<OracleData>;

    /// Read historical oracle prices by walking the transaction chain.
    /// Returns a vector of (last_update_time, price_data_series) for each
    /// historical state of the oracle, up to `max_history` entries.
    ///
    /// `AffectedNodes` → finds Oracle `FinalFields`/`NewFields`.
    fn read_oracle_history(
        &self,
        ledger: &LedgerLookupLedger,
        account: AccountID,
        document_id: u32,
        max_history: usize,
    ) -> Vec<OracleData> {
        // Default: no history available (single-ledger source)
        let _ = (ledger, account, document_id, max_history);
        Vec::new()
    }
}

/// Data extracted from an Oracle SLE.
#[derive(Debug, Clone)]
pub struct OracleData {
    pub last_update_time: u32,
    pub price_data_series: Vec<PriceDataEntry>,
}

/// A single entry in the PriceDataSeries array.
#[derive(Debug, Clone)]
pub struct PriceDataEntry {
    pub base_asset: String,
    pub quote_asset: String,
    pub asset_price: Option<u64>,
    pub scale: u8,
}

/// Compute mean, standard deviation, and size for a slice of prices.
fn compute_stats(prices: &[f64]) -> (f64, f64, u16) {
    let size = prices.len() as u16;
    if size == 0 {
        return (0.0, 0.0, 0);
    }
    let mean: f64 = prices.iter().sum::<f64>() / size as f64;
    let sd = if size > 1 {
        let variance: f64 =
            prices.iter().map(|p| (p - mean) * (p - mean)).sum::<f64>() / (size as f64 - 1.0);
        variance.sqrt()
    } else {
        0.0
    };
    (mean, sd, size)
}

/// Compute median of a sorted slice.
fn compute_median(sorted_prices: &[f64]) -> f64 {
    let n = sorted_prices.len();
    if n == 0 {
        return 0.0;
    }
    if n.is_multiple_of(2) {
        (sorted_prices[n / 2 - 1] + sorted_prices[n / 2]) / 2.0
    } else {
        sorted_prices[n / 2]
    }
}

/// Format a price as a string matching reference STAmount::getText() for oracle prices.
/// Uses scientific-ish notation: integer part with appropriate scaling.
fn format_price(price: f64) -> String {
    if price == 0.0 {
        return "0".to_string();
    }
    // Match reference behavior: output as decimal string
    let s = format!("{}", price);
    // Remove trailing zeros after decimal point
    if s.contains('.') {
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        trimmed.to_string()
    } else {
        s
    }
}

/// rippled `validUInt`: an unsigned or non-negative integer, or a string
/// holding an unsigned 32-bit integer (a leading `+` is accepted, `-0` is
/// not). Values that do not fit in 32 bits are rejected rather than
/// truncated.
fn parse_uint(value: &JsonValue) -> Option<u32> {
    match value {
        JsonValue::Unsigned(v) => u32::try_from(*v).ok(),
        JsonValue::Signed(v) => u32::try_from(*v).ok(),
        JsonValue::String(s) => s.parse::<u32>().ok(),
        _ => None,
    }
}

/// rippled `currencyFromJson`: the asset must be a non-empty string that
/// parses as a currency other than `noCurrency` or `badCurrency`.
fn valid_currency(value: &JsonValue) -> Option<&str> {
    let JsonValue::String(text) = value else {
        return None;
    };
    if text.is_empty() {
        return None;
    }
    let currency = currency_from_string(text);
    if currency == no_currency() || currency == bad_currency() {
        return None;
    }
    Some(text)
}

/// Parse one `oracles` element. A non-object element or one without both
/// fields is `oracleMalformed`; a bad `oracle_document_id`, or an `account`
/// that is not a string, not a valid address or the zero account, is
/// `invalidParams`.
fn parse_oracle_element(value: &JsonValue) -> Result<(AccountID, u32), JsonValue> {
    let JsonValue::Object(oracle) = value else {
        return Err(oracle_malformed_error());
    };
    let (Some(document_id), Some(account)) =
        (oracle.get("oracle_document_id"), oracle.get("account"))
    else {
        return Err(oracle_malformed_error());
    };
    let document_id = parse_uint(document_id);
    let account = match account {
        JsonValue::String(text) => {
            parse_base58_account_id(text).filter(|id| *id != protocol::xrp_account())
        }
        _ => None,
    };
    match (account, document_id) {
        (Some(account), Some(document_id)) => Ok((account, document_id)),
        _ => Err(rpc_error(RpcErrorCode::InvalidParams)),
    }
}

/// Merge an error into the ledger lookup result, as rippled writes the
/// ledger fields before the error.
fn with_ledger_fields(mut result: JsonValue, error: JsonValue) -> JsonValue {
    match (&mut result, error) {
        (JsonValue::Object(fields), JsonValue::Object(error)) => {
            fields.extend(error);
            result
        }
        (_, error) => error,
    }
}

fn status_error(status: crate::status::RpcStatus) -> JsonValue {
    let mut error = JsonValue::Object(BTreeMap::new());
    status.inject(&mut error);
    error
}

fn collect_prices(
    series: &[PriceDataEntry],
    last_update_time: u32,
    base_asset: &str,
    quote_asset: &str,
    entries: &mut Vec<PriceEntry>,
) {
    // Only take the first matching pair per oracle object.
    if let Some(entry) = series.iter().find(|entry| {
        entry.base_asset == base_asset
            && entry.quote_asset == quote_asset
            && entry.asset_price.is_some()
    }) {
        let price = entry.asset_price.unwrap_or_default();
        // Convert to f64: price * 10^(-scale)
        let price_f64 = price as f64 * 10f64.powi(-i32::from(entry.scale));
        entries.push(PriceEntry {
            last_update_time,
            price: price_f64,
        });
    }
}

/// Execute the get_aggregate_price RPC command.
///
/// Parameters:
/// - `oracles`: array of {account, oracle_document_id}
/// - `base_asset`: currency code to price
/// - `quote_asset`: denomination currency
/// - `trim`: optional percentage of outliers to trim (1-25)
/// - `time_threshold`: optional max age in seconds
/// - `ledger_hash` / `ledger_index`: the ledger to read (default current)
pub fn do_get_aggregate_price<S: AggregatePriceSource>(
    request: &GetAggregatePriceRequest<'_>,
    source: &S,
) -> JsonValue {
    tracing::trace!(target: "rpc", method = "get_aggregate_price", "get_aggregate_price query");
    let params = request.params;
    let JsonValue::Object(obj) = params else {
        return rpc_error(RpcErrorCode::InvalidParams);
    };

    // An invalid ledger selector is reported before any other parameter.
    if let Err(status) = validate_ledger_selector(params) {
        return status_error(status);
    }

    let Some(oracles_value) = obj.get("oracles") else {
        return missing_field_error("oracles");
    };
    let JsonValue::Array(oracles) = oracles_value else {
        return oracle_malformed_error();
    };
    if oracles.is_empty() || oracles.len() > MAX_ORACLES {
        return oracle_malformed_error();
    }

    // base_asset is checked in full before quote_asset (rippled #8626).
    let Some(base_asset_value) = obj.get("base_asset") else {
        return missing_field_error("base_asset");
    };
    let Some(base_asset) = valid_currency(base_asset_value) else {
        return rpc_error(RpcErrorCode::InvalidParams);
    };

    let Some(quote_asset_value) = obj.get("quote_asset") else {
        return missing_field_error("quote_asset");
    };
    let Some(quote_asset) = valid_currency(quote_asset_value) else {
        return rpc_error(RpcErrorCode::InvalidParams);
    };

    let trim = match obj.get("trim") {
        None => None,
        Some(value) => match parse_uint(value) {
            Some(trim) if (1..=MAX_TRIM).contains(&trim) => Some(trim),
            _ => return rpc_error(RpcErrorCode::InvalidParams),
        },
    };

    let time_threshold = match obj.get("time_threshold") {
        None => 0,
        Some(value) => match parse_uint(value) {
            Some(threshold) => threshold,
            None => return rpc_error(RpcErrorCode::InvalidParams),
        },
    };

    let context = LedgerLookupContext {
        params,
        source,
        api_version: request.api_version,
        role: request.role,
    };
    let (ledger, result) = match lookup_ledger_with_result(&context) {
        Ok(value) => value,
        Err(status) => return status_error(status),
    };

    // Every element is checked, in order, before any is read.
    let mut parsed = Vec::with_capacity(oracles.len());
    for oracle in oracles {
        match parse_oracle_element(oracle) {
            Ok(pair) => parsed.push(pair),
            Err(error) => return with_ledger_fields(result, error),
        }
    }

    // Retain the raw request limit above, but only read each valid
    // {account, oracle_document_id} pair once.
    let mut seen_oracles = BTreeSet::new();
    let mut entries: Vec<PriceEntry> = Vec::new();

    for (account, document_id) in parsed {
        if !seen_oracles.insert((account, document_id)) {
            continue;
        }

        // Read oracle data from the selected ledger (current state)
        if let Some(oracle_data) = source.read_oracle(&ledger, account, document_id) {
            collect_prices(
                &oracle_data.price_data_series,
                oracle_data.last_update_time,
                base_asset,
                quote_asset,
                &mut entries,
            );
        }

        // Read historical oracle data via transaction chain (compatibility:
        // walks PreviousTxnID → AffectedNodes → FinalFields/NewFields)
        for hist_data in source.read_oracle_history(&ledger, account, document_id, MAX_HISTORY) {
            collect_prices(
                &hist_data.price_data_series,
                hist_data.last_update_time,
                base_asset,
                quote_asset,
                &mut entries,
            );
        }
    }

    if entries.is_empty() {
        return with_ledger_fields(result, object_not_found_error());
    }

    // Apply time_threshold filter
    let latest_time = entries
        .iter()
        .map(|e| e.last_update_time)
        .max()
        .unwrap_or(0);
    if time_threshold > 0 {
        let cutoff = latest_time.saturating_sub(time_threshold);
        entries.retain(|e| e.last_update_time >= cutoff);
    }

    if entries.is_empty() {
        return with_ledger_fields(result, rpc_error(RpcErrorCode::Internal));
    }

    // Sort prices ascending for statistics
    let mut sorted_prices: Vec<f64> = entries.iter().map(|e| e.price).collect();
    sorted_prices.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    // Compute entire_set statistics
    let (mean, sd, size) = compute_stats(&sorted_prices);
    let median = compute_median(&sorted_prices);

    let JsonValue::Object(mut result) = result else {
        return rpc_error(RpcErrorCode::Internal);
    };

    // entire_set
    let mut entire_set = BTreeMap::new();
    entire_set.insert("mean".to_string(), JsonValue::String(format_price(mean)));
    entire_set.insert("size".to_string(), JsonValue::Unsigned(size as u64));
    entire_set.insert(
        "standard_deviation".to_string(),
        JsonValue::String(format_price(sd)),
    );
    result.insert("entire_set".to_string(), JsonValue::Object(entire_set));

    // median
    result.insert(
        "median".to_string(),
        JsonValue::String(format_price(median)),
    );

    // time
    result.insert("time".to_string(), JsonValue::Unsigned(latest_time as u64));

    // trimmed_set (if trim specified)
    if let Some(trim) = trim {
        let trim_count = sorted_prices.len() * trim as usize / 100;
        let trimmed = &sorted_prices[trim_count..sorted_prices.len() - trim_count];
        let (t_mean, t_sd, t_size) = compute_stats(trimmed);

        let mut trimmed_set = BTreeMap::new();
        trimmed_set.insert("mean".to_string(), JsonValue::String(format_price(t_mean)));
        trimmed_set.insert("size".to_string(), JsonValue::Unsigned(t_size as u64));
        trimmed_set.insert(
            "standard_deviation".to_string(),
            JsonValue::String(format_price(t_sd)),
        );
        result.insert("trimmed_set".to_string(), JsonValue::Object(trimmed_set));
    }

    result.insert(
        "status".to_string(),
        JsonValue::String("success".to_string()),
    );
    JsonValue::Object(result)
}

fn missing_field_error(field: &str) -> JsonValue {
    let mut result = BTreeMap::new();
    result.insert(
        "error".to_string(),
        JsonValue::String("invalidParams".to_string()),
    );
    result.insert(
        "error_message".to_string(),
        JsonValue::String(format!("Missing field '{}'.", field)),
    );
    JsonValue::Object(result)
}

fn oracle_malformed_error() -> JsonValue {
    let mut result = BTreeMap::new();
    result.insert(
        "error".to_string(),
        JsonValue::String("oracleMalformed".to_string()),
    );
    result.insert(
        "error_message".to_string(),
        JsonValue::String("Oracle request is malformed.".to_string()),
    );
    JsonValue::Object(result)
}

fn object_not_found_error() -> JsonValue {
    let mut result = BTreeMap::new();
    result.insert(
        "error".to_string(),
        JsonValue::String("objectNotFound".to_string()),
    );
    result.insert(
        "error_message".to_string(),
        JsonValue::String("The requested object was not found.".to_string()),
    );
    JsonValue::Object(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::handlers::ledger_lookup::{LedgerLookupLedger, LedgerLookupSource, RpcRole};
    use basics::base_uint::Uint256;

    struct MockSource {
        oracles: BTreeMap<(String, u32), OracleData>,
        history: BTreeMap<(String, u32), Vec<OracleData>>,
    }

    /// A real address derived from a short test label, so that the handler's
    /// account validation accepts it.
    fn acct(label: &str) -> String {
        protocol::to_base58(protocol::calc_account_id(label.as_bytes()))
    }

    fn current_ledger() -> LedgerLookupLedger {
        LedgerLookupLedger {
            hash: Uint256::zero(),
            seq: 10,
            open: true,
        }
    }

    impl LedgerLookupSource for MockSource {
        fn get_ledger_by_hash(&self, _hash: Uint256) -> Option<LedgerLookupLedger> {
            None
        }
        fn get_ledger_by_seq(&self, _seq: u32) -> Option<LedgerLookupLedger> {
            None
        }
        fn get_current_ledger(&self) -> Option<LedgerLookupLedger> {
            Some(current_ledger())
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
        fn get_validated_ledger_age(&self) -> std::time::Duration {
            std::time::Duration::ZERO
        }
        fn is_validated(&self, _ledger: &LedgerLookupLedger) -> bool {
            false
        }
        fn standalone(&self) -> bool {
            true
        }
    }

    impl AggregatePriceSource for MockSource {
        fn read_oracle(
            &self,
            _ledger: &LedgerLookupLedger,
            account: AccountID,
            document_id: u32,
        ) -> Option<OracleData> {
            self.oracles
                .get(&(protocol::to_base58(account), document_id))
                .cloned()
        }

        fn read_oracle_history(
            &self,
            _ledger: &LedgerLookupLedger,
            account: AccountID,
            document_id: u32,
            max_history: usize,
        ) -> Vec<OracleData> {
            self.history
                .get(&(protocol::to_base58(account), document_id))
                .map(|history| history.iter().take(max_history).cloned().collect())
                .unwrap_or_default()
        }
    }

    /// The handler under test with the request defaults of these tests.
    fn do_get_aggregate_price(params: &JsonValue, source: &MockSource) -> JsonValue {
        super::do_get_aggregate_price(
            &GetAggregatePriceRequest {
                params,
                api_version: 1,
                role: RpcRole::User,
            },
            source,
        )
    }

    fn make_source(data: Vec<(&str, u32, u32, &str, &str, u64, u8)>) -> MockSource {
        let mut oracles = BTreeMap::new();
        for (account, doc_id, time, base, quote, price, scale) in data {
            oracles.insert(
                (acct(account), doc_id),
                OracleData {
                    last_update_time: time,
                    price_data_series: vec![PriceDataEntry {
                        base_asset: base.to_string(),
                        quote_asset: quote.to_string(),
                        asset_price: Some(price),
                        scale,
                    }],
                },
            );
        }
        MockSource {
            oracles,
            history: BTreeMap::new(),
        }
    }

    fn aggregate_oracle_data(time: u32, price: u64) -> OracleData {
        OracleData {
            last_update_time: time,
            price_data_series: vec![PriceDataEntry {
                base_asset: "XRP".to_string(),
                quote_asset: "USD".to_string(),
                asset_price: Some(price),
                scale: 0,
            }],
        }
    }

    fn with_trim(mut params: JsonValue, trim: u64) -> JsonValue {
        let JsonValue::Object(obj) = &mut params else {
            panic!("parameters must be an object")
        };
        obj.insert("trim".to_string(), JsonValue::Unsigned(trim));
        params
    }

    fn assert_duplicate_aggregate_matches_unique(unique: &JsonValue, duplicate: &JsonValue) {
        let JsonValue::Object(unique) = unique else {
            panic!("unique response must be an object")
        };
        let JsonValue::Object(duplicate) = duplicate else {
            panic!("duplicate response must be an object")
        };
        let unique_entire_set = unique.get("entire_set").expect("unique entire_set");
        let duplicate_entire_set = duplicate.get("entire_set").expect("duplicate entire_set");
        let JsonValue::Object(unique_stats) = unique_entire_set else {
            panic!("unique entire_set must be an object")
        };
        let JsonValue::Object(duplicate_stats) = duplicate_entire_set else {
            panic!("duplicate entire_set must be an object")
        };

        for field in ["size", "mean", "standard_deviation"] {
            assert_eq!(
                unique_stats.get(field),
                duplicate_stats.get(field),
                "entire_set.{field} must match the unique request"
            );
        }
        assert_eq!(
            unique.get("median"),
            duplicate.get("median"),
            "median must match the unique request"
        );
        assert_eq!(
            unique.get("trimmed_set"),
            duplicate.get("trimmed_set"),
            "trimmed_set must match the unique request"
        );
        assert_eq!(
            unique_entire_set, duplicate_entire_set,
            "entire_set must match the unique request"
        );
    }

    fn make_params(oracles: Vec<(&str, u32)>, base: &str, quote: &str) -> JsonValue {
        let mut obj = BTreeMap::new();
        let oracle_arr: Vec<JsonValue> = oracles
            .into_iter()
            .map(|(acct, doc_id)| {
                let mut o = BTreeMap::new();
                o.insert("account".to_string(), JsonValue::String(self::acct(acct)));
                o.insert(
                    "oracle_document_id".to_string(),
                    JsonValue::Unsigned(doc_id as u64),
                );
                JsonValue::Object(o)
            })
            .collect();
        obj.insert("oracles".to_string(), JsonValue::Array(oracle_arr));
        obj.insert(
            "base_asset".to_string(),
            JsonValue::String(base.to_string()),
        );
        obj.insert(
            "quote_asset".to_string(),
            JsonValue::String(quote.to_string()),
        );
        JsonValue::Object(obj)
    }

    fn error_code(result: &JsonValue) -> Option<&JsonValue> {
        let JsonValue::Object(fields) = result else {
            return None;
        };
        fields.get("error")
    }

    #[test]
    fn test_single_oracle() {
        let source = make_source(vec![("rABC", 1, 1000, "XRP", "USD", 50000, 4)]);
        let params = make_params(vec![("rABC", 1)], "XRP", "USD");
        let result = do_get_aggregate_price(&params, &source);
        let JsonValue::Object(r) = &result else {
            panic!()
        };
        assert_eq!(
            r.get("status"),
            Some(&JsonValue::String("success".to_string()))
        );
        assert_eq!(r.get("time"), Some(&JsonValue::Unsigned(1000)));
        // price = 50000 * 10^-4 = 5.0
        let JsonValue::Object(es) = r.get("entire_set").unwrap() else {
            panic!()
        };
        assert_eq!(es.get("mean"), Some(&JsonValue::String("5".to_string())));
        assert_eq!(es.get("size"), Some(&JsonValue::Unsigned(1)));
    }

    #[test]
    fn test_multiple_oracles() {
        let source = make_source(vec![
            ("rA", 1, 1000, "XRP", "USD", 50000, 4),
            ("rB", 1, 1000, "XRP", "USD", 60000, 4),
            ("rC", 1, 1000, "XRP", "USD", 70000, 4),
        ]);
        let params = make_params(vec![("rA", 1), ("rB", 1), ("rC", 1)], "XRP", "USD");
        let result = do_get_aggregate_price(&params, &source);
        let JsonValue::Object(r) = &result else {
            panic!()
        };
        // prices: 5, 6, 7 → mean=6, median=6
        let JsonValue::Object(es) = r.get("entire_set").unwrap() else {
            panic!()
        };
        assert_eq!(es.get("mean"), Some(&JsonValue::String("6".to_string())));
        assert_eq!(es.get("size"), Some(&JsonValue::Unsigned(3)));
        assert_eq!(r.get("median"), Some(&JsonValue::String("6".to_string())));
    }

    #[test]
    fn test_missing_oracles_field() {
        let params = JsonValue::Object(BTreeMap::new());
        let source = make_source(vec![]);
        let result = do_get_aggregate_price(&params, &source);
        let JsonValue::Object(r) = &result else {
            panic!()
        };
        assert!(r.contains_key("error"));
    }

    #[test]
    fn test_empty_oracles() {
        let mut obj = BTreeMap::new();
        obj.insert("oracles".to_string(), JsonValue::Array(vec![]));
        obj.insert(
            "base_asset".to_string(),
            JsonValue::String("XRP".to_string()),
        );
        obj.insert(
            "quote_asset".to_string(),
            JsonValue::String("USD".to_string()),
        );
        let params = JsonValue::Object(obj);
        let source = make_source(vec![]);
        let result = do_get_aggregate_price(&params, &source);
        let JsonValue::Object(r) = &result else {
            panic!()
        };
        assert_eq!(
            r.get("error"),
            Some(&JsonValue::String("oracleMalformed".to_string()))
        );
    }

    #[test]
    fn null_required_fields_are_malformed_or_invalid_not_missing() {
        let source = make_source(vec![]);

        let mut null_oracles = BTreeMap::new();
        null_oracles.insert("oracles".to_string(), JsonValue::Null);
        null_oracles.insert(
            "base_asset".to_string(),
            JsonValue::String("XRP".to_string()),
        );
        null_oracles.insert(
            "quote_asset".to_string(),
            JsonValue::String("USD".to_string()),
        );
        assert_eq!(
            error_code(&do_get_aggregate_price(
                &JsonValue::Object(null_oracles),
                &source
            )),
            Some(&JsonValue::String("oracleMalformed".to_string()))
        );

        let mut null_base = BTreeMap::new();
        null_base.insert(
            "oracles".to_string(),
            JsonValue::Array(vec![{
                let mut oracle = BTreeMap::new();
                oracle.insert("account".to_string(), JsonValue::String("rA".to_string()));
                oracle.insert("oracle_document_id".to_string(), JsonValue::Unsigned(1));
                JsonValue::Object(oracle)
            }]),
        );
        null_base.insert("base_asset".to_string(), JsonValue::Null);
        null_base.insert(
            "quote_asset".to_string(),
            JsonValue::String("USD".to_string()),
        );
        assert_eq!(
            error_code(&do_get_aggregate_price(
                &JsonValue::Object(null_base),
                &source
            )),
            Some(&JsonValue::String("invalidParams".to_string()))
        );

        let mut null_quote = BTreeMap::new();
        null_quote.insert(
            "oracles".to_string(),
            JsonValue::Array(vec![{
                let mut oracle = BTreeMap::new();
                oracle.insert("account".to_string(), JsonValue::String("rA".to_string()));
                oracle.insert("oracle_document_id".to_string(), JsonValue::Unsigned(1));
                JsonValue::Object(oracle)
            }]),
        );
        null_quote.insert(
            "base_asset".to_string(),
            JsonValue::String("XRP".to_string()),
        );
        null_quote.insert("quote_asset".to_string(), JsonValue::Null);
        assert_eq!(
            error_code(&do_get_aggregate_price(
                &JsonValue::Object(null_quote),
                &source
            )),
            Some(&JsonValue::String("invalidParams".to_string()))
        );
    }

    #[test]
    fn test_no_matching_prices() {
        let source = make_source(vec![("rA", 1, 1000, "BTC", "USD", 50000, 2)]);
        let params = make_params(vec![("rA", 1)], "XRP", "USD");
        let result = do_get_aggregate_price(&params, &source);
        let JsonValue::Object(r) = &result else {
            panic!()
        };
        assert_eq!(
            r.get("error"),
            Some(&JsonValue::String("objectNotFound".to_string()))
        );
    }

    #[test]
    fn test_time_threshold() {
        let source = make_source(vec![
            ("rA", 1, 1000, "XRP", "USD", 50000, 4),
            ("rB", 1, 500, "XRP", "USD", 60000, 4),
            ("rC", 1, 100, "XRP", "USD", 70000, 4),
        ]);
        let mut obj = BTreeMap::new();
        let oracle_arr: Vec<JsonValue> = vec![("rA", 1), ("rB", 1), ("rC", 1)]
            .into_iter()
            .map(|(acct, doc_id)| {
                let mut o = BTreeMap::new();
                o.insert("account".to_string(), JsonValue::String(self::acct(acct)));
                o.insert(
                    "oracle_document_id".to_string(),
                    JsonValue::Unsigned(doc_id),
                );
                JsonValue::Object(o)
            })
            .collect();
        obj.insert("oracles".to_string(), JsonValue::Array(oracle_arr));
        obj.insert(
            "base_asset".to_string(),
            JsonValue::String("XRP".to_string()),
        );
        obj.insert(
            "quote_asset".to_string(),
            JsonValue::String("USD".to_string()),
        );
        obj.insert("time_threshold".to_string(), JsonValue::Unsigned(600));
        let params = JsonValue::Object(obj);
        let result = do_get_aggregate_price(&params, &source);
        let JsonValue::Object(r) = &result else {
            panic!()
        };
        // Only rA (time=1000) and rB (time=500) should remain (cutoff = 1000-600 = 400)
        let JsonValue::Object(es) = r.get("entire_set").unwrap() else {
            panic!()
        };
        assert_eq!(es.get("size"), Some(&JsonValue::Unsigned(2)));
    }

    #[test]
    fn test_trim() {
        let source = make_source(vec![
            ("r1", 1, 1000, "XRP", "USD", 10000, 4),
            ("r2", 1, 1000, "XRP", "USD", 20000, 4),
            ("r3", 1, 1000, "XRP", "USD", 30000, 4),
            ("r4", 1, 1000, "XRP", "USD", 40000, 4),
            ("r5", 1, 1000, "XRP", "USD", 50000, 4),
            ("r6", 1, 1000, "XRP", "USD", 60000, 4),
            ("r7", 1, 1000, "XRP", "USD", 70000, 4),
            ("r8", 1, 1000, "XRP", "USD", 80000, 4),
            ("r9", 1, 1000, "XRP", "USD", 90000, 4),
            ("rA", 1, 1000, "XRP", "USD", 100000, 4),
        ]);
        let mut obj = BTreeMap::new();
        let oracle_arr: Vec<JsonValue> = (1..=9)
            .map(|i| format!("r{}", i))
            .chain(std::iter::once("rA".to_string()))
            .map(|acct| {
                let mut o = BTreeMap::new();
                o.insert("account".to_string(), JsonValue::String(self::acct(&acct)));
                o.insert("oracle_document_id".to_string(), JsonValue::Unsigned(1));
                JsonValue::Object(o)
            })
            .collect();
        obj.insert("oracles".to_string(), JsonValue::Array(oracle_arr));
        obj.insert(
            "base_asset".to_string(),
            JsonValue::String("XRP".to_string()),
        );
        obj.insert(
            "quote_asset".to_string(),
            JsonValue::String("USD".to_string()),
        );
        obj.insert("trim".to_string(), JsonValue::Unsigned(20));
        let params = JsonValue::Object(obj);
        let result = do_get_aggregate_price(&params, &source);
        let JsonValue::Object(r) = &result else {
            panic!()
        };
        // 10 prices, trim 20% = 2 from each end → 6 remaining
        assert!(r.contains_key("trimmed_set"));
        let JsonValue::Object(ts) = r.get("trimmed_set").unwrap() else {
            panic!()
        };
        assert_eq!(ts.get("size"), Some(&JsonValue::Unsigned(6)));
    }

    #[test]
    fn test_trim_invalid_zero() {
        let mut obj = BTreeMap::new();
        obj.insert(
            "oracles".to_string(),
            JsonValue::Array(vec![{
                let mut o = BTreeMap::new();
                o.insert("account".to_string(), JsonValue::String("rA".to_string()));
                o.insert("oracle_document_id".to_string(), JsonValue::Unsigned(1));
                JsonValue::Object(o)
            }]),
        );
        obj.insert(
            "base_asset".to_string(),
            JsonValue::String("XRP".to_string()),
        );
        obj.insert(
            "quote_asset".to_string(),
            JsonValue::String("USD".to_string()),
        );
        obj.insert("trim".to_string(), JsonValue::Unsigned(0));
        let params = JsonValue::Object(obj);
        let source = make_source(vec![]);
        let result = do_get_aggregate_price(&params, &source);
        let JsonValue::Object(r) = &result else {
            panic!()
        };
        assert!(r.contains_key("error"));
    }

    #[test]
    fn test_trim_over_max() {
        let mut obj = BTreeMap::new();
        obj.insert(
            "oracles".to_string(),
            JsonValue::Array(vec![{
                let mut o = BTreeMap::new();
                o.insert("account".to_string(), JsonValue::String("rA".to_string()));
                o.insert("oracle_document_id".to_string(), JsonValue::Unsigned(1));
                JsonValue::Object(o)
            }]),
        );
        obj.insert(
            "base_asset".to_string(),
            JsonValue::String("XRP".to_string()),
        );
        obj.insert(
            "quote_asset".to_string(),
            JsonValue::String("USD".to_string()),
        );
        obj.insert("trim".to_string(), JsonValue::Unsigned(26));
        let params = JsonValue::Object(obj);
        let source = make_source(vec![]);
        let result = do_get_aggregate_price(&params, &source);
        let JsonValue::Object(r) = &result else {
            panic!()
        };
        assert!(r.contains_key("error"));
    }

    #[test]
    fn test_median_even() {
        let source = make_source(vec![
            ("rA", 1, 1000, "XRP", "USD", 40000, 4),
            ("rB", 1, 1000, "XRP", "USD", 60000, 4),
        ]);
        let params = make_params(vec![("rA", 1), ("rB", 1)], "XRP", "USD");
        let result = do_get_aggregate_price(&params, &source);
        let JsonValue::Object(r) = &result else {
            panic!()
        };
        // prices: 4, 6 → median = 5
        assert_eq!(r.get("median"), Some(&JsonValue::String("5".to_string())));
    }

    #[test]
    fn test_median_odd() {
        let source = make_source(vec![
            ("rA", 1, 1000, "XRP", "USD", 30000, 4),
            ("rB", 1, 1000, "XRP", "USD", 50000, 4),
            ("rC", 1, 1000, "XRP", "USD", 70000, 4),
        ]);
        let params = make_params(vec![("rA", 1), ("rB", 1), ("rC", 1)], "XRP", "USD");
        let result = do_get_aggregate_price(&params, &source);
        let JsonValue::Object(r) = &result else {
            panic!()
        };
        // prices: 3, 5, 7 → median = 5
        assert_eq!(r.get("median"), Some(&JsonValue::String("5".to_string())));
    }

    #[test]
    fn current_duplicate_matches_unique_aggregate_statistics() {
        let source = make_source(vec![
            ("rA", 1, 1_000, "XRP", "USD", 10, 0),
            ("rB", 1, 1_000, "XRP", "USD", 20, 0),
            ("rC", 1, 1_000, "XRP", "USD", 30, 0),
            ("rD", 1, 1_000, "XRP", "USD", 40, 0),
            ("rE", 1, 1_000, "XRP", "USD", 50, 0),
        ]);
        let unique = do_get_aggregate_price(
            &with_trim(
                make_params(
                    vec![("rA", 1), ("rB", 1), ("rC", 1), ("rD", 1), ("rE", 1)],
                    "XRP",
                    "USD",
                ),
                20,
            ),
            &source,
        );
        let duplicate = do_get_aggregate_price(
            &with_trim(
                make_params(
                    vec![
                        ("rA", 1),
                        ("rA", 1),
                        ("rB", 1),
                        ("rC", 1),
                        ("rD", 1),
                        ("rE", 1),
                    ],
                    "XRP",
                    "USD",
                ),
                20,
            ),
            &source,
        );

        assert_duplicate_aggregate_matches_unique(&unique, &duplicate);
    }

    #[test]
    fn history_duplicate_matches_unique_aggregate_statistics() {
        let mut source = make_source(vec![("rA", 1, 1_000, "XRP", "USD", 10, 0)]);
        source.history.insert(
            (acct("rA"), 1),
            vec![
                aggregate_oracle_data(900, 20),
                aggregate_oracle_data(800, 30),
                aggregate_oracle_data(700, 40),
                aggregate_oracle_data(600, 50),
            ],
        );
        let unique = do_get_aggregate_price(
            &with_trim(make_params(vec![("rA", 1)], "XRP", "USD"), 20),
            &source,
        );
        let duplicate = do_get_aggregate_price(
            &with_trim(make_params(vec![("rA", 1), ("rA", 1)], "XRP", "USD"), 20),
            &source,
        );

        assert_duplicate_aggregate_matches_unique(&unique, &duplicate);
    }

    #[test]
    fn duplicate_plus_distinct_oracles_match_unique_aggregate_statistics() {
        let source = make_source(vec![
            ("rA", 1, 1_000, "XRP", "USD", 10, 0),
            ("rB", 1, 1_000, "XRP", "USD", 20, 0),
            ("rC", 1, 1_000, "XRP", "USD", 30, 0),
            ("rD", 1, 1_000, "XRP", "USD", 40, 0),
            ("rE", 1, 1_000, "XRP", "USD", 50, 0),
        ]);
        let unique = do_get_aggregate_price(
            &with_trim(
                make_params(
                    vec![("rA", 1), ("rB", 1), ("rC", 1), ("rD", 1), ("rE", 1)],
                    "XRP",
                    "USD",
                ),
                20,
            ),
            &source,
        );
        let duplicate = do_get_aggregate_price(
            &with_trim(
                make_params(
                    vec![
                        ("rA", 1),
                        ("rB", 1),
                        ("rA", 1),
                        ("rC", 1),
                        ("rB", 1),
                        ("rD", 1),
                        ("rE", 1),
                    ],
                    "XRP",
                    "USD",
                ),
                20,
            ),
            &source,
        );

        assert_duplicate_aggregate_matches_unique(&unique, &duplicate);
    }

    #[test]
    fn duplicate_requests_keep_the_raw_200_oracle_limit() {
        let source = make_source(vec![("rA", 1, 1_000, "XRP", "USD", 10, 0)]);
        let unique = do_get_aggregate_price(
            &with_trim(make_params(vec![("rA", 1)], "XRP", "USD"), 20),
            &source,
        );
        let at_limit = do_get_aggregate_price(
            &with_trim(make_params(vec![("rA", 1); MAX_ORACLES], "XRP", "USD"), 20),
            &source,
        );
        let over_limit = do_get_aggregate_price(
            &with_trim(
                make_params(vec![("rA", 1); MAX_ORACLES + 1], "XRP", "USD"),
                20,
            ),
            &source,
        );

        assert_duplicate_aggregate_matches_unique(&unique, &at_limit);
        assert_eq!(
            error_code(&over_limit),
            Some(&JsonValue::String("oracleMalformed".to_string()))
        );
    }
    fn element(document_id: Option<JsonValue>, account: Option<JsonValue>) -> JsonValue {
        let mut entry = BTreeMap::new();
        if let Some(document_id) = document_id {
            entry.insert("oracle_document_id".to_string(), document_id);
        }
        if let Some(account) = account {
            entry.insert("account".to_string(), account);
        }
        JsonValue::Object(entry)
    }

    fn request_with(oracles: Vec<JsonValue>, base: &str, quote: &str) -> JsonValue {
        let mut obj = BTreeMap::new();
        obj.insert("oracles".to_string(), JsonValue::Array(oracles));
        obj.insert(
            "base_asset".to_string(),
            JsonValue::String(base.to_string()),
        );
        obj.insert(
            "quote_asset".to_string(),
            JsonValue::String(quote.to_string()),
        );
        JsonValue::Object(obj)
    }

    fn field<'a>(result: &'a JsonValue, name: &str) -> Option<&'a JsonValue> {
        let JsonValue::Object(fields) = result else {
            return None;
        };
        fields.get(name)
    }

    fn expect_error_with_ledger(result: &JsonValue, error: &str, message: &str) {
        assert_eq!(
            field(result, "error"),
            Some(&JsonValue::String(error.to_string())),
            "{result:?}"
        );
        assert_eq!(
            field(result, "error_message"),
            Some(&JsonValue::String(message.to_string())),
            "{result:?}"
        );
        assert!(
            field(result, "ledger_current_index").is_some(),
            "{result:?}"
        );
        assert!(field(result, "validated").is_some(), "{result:?}");
    }

    /// rippled GetAggregatePrice_test testDeferredErrors (rippled #8626): the
    /// errors of a bad `oracles` element are reported after the ledger is
    /// resolved, so they carry the ledger fields. An `account` that is an
    /// array, a number, or the zero account is `invalidParams` (an array
    /// used to be an internal error in rippled; quaxar answered
    /// `oracleMalformed` or `objectNotFound`).
    #[test]
    fn element_errors_carry_the_ledger_fields() {
        let source = make_source(vec![("owner", 1, 1_000, "XRP", "USD", 740, 1)]);
        let owner = || Some(JsonValue::String(acct("owner")));
        let doc = || Some(JsonValue::Unsigned(1));
        let malformed = "Oracle request is malformed.";
        let invalid = "Invalid parameters.";
        let cases = [
            (element(None, owner()), "oracleMalformed", malformed),
            (element(doc(), None), "oracleMalformed", malformed),
            (
                element(Some(JsonValue::String("a".into())), owner()),
                "invalidParams",
                invalid,
            ),
            (
                element(Some(JsonValue::String("-0".into())), owner()),
                "invalidParams",
                invalid,
            ),
            (
                element(Some(JsonValue::Unsigned(u64::from(u32::MAX) + 1)), owner()),
                "invalidParams",
                invalid,
            ),
            (
                element(doc(), Some(JsonValue::Array(vec![]))),
                "invalidParams",
                invalid,
            ),
            (
                element(doc(), Some(JsonValue::Object(BTreeMap::new()))),
                "invalidParams",
                invalid,
            ),
            (
                element(
                    doc(),
                    Some(JsonValue::String(protocol::to_base58(
                        protocol::xrp_account(),
                    ))),
                ),
                "invalidParams",
                invalid,
            ),
            (
                element(doc(), Some(JsonValue::Unsigned(5))),
                "invalidParams",
                invalid,
            ),
            (JsonValue::String("x".into()), "oracleMalformed", malformed),
            (
                element(Some(JsonValue::Unsigned(2)), owner()),
                "objectNotFound",
                "The requested object was not found.",
            ),
        ];
        for (entry, error, message) in cases {
            let result = do_get_aggregate_price(&request_with(vec![entry], "XRP", "USD"), &source);
            expect_error_with_ledger(&result, error, message);
        }

        // The first bad element decides the error.
        let good = element(doc(), owner());
        let bad_id = element(Some(JsonValue::String("a".into())), owner());
        let no_account = element(doc(), None);
        let result = do_get_aggregate_price(
            &request_with(
                vec![good.clone(), bad_id.clone(), no_account.clone()],
                "XRP",
                "USD",
            ),
            &source,
        );
        expect_error_with_ledger(&result, "invalidParams", invalid);
        let result = do_get_aggregate_price(
            &request_with(vec![good, no_account, bad_id], "XRP", "USD"),
            &source,
        );
        expect_error_with_ledger(&result, "oracleMalformed", malformed);

        // A non-canonical currency form never matches.
        for (base, quote) in [
            ("0000000000000000000000000000000000000000", "USD"),
            ("XRP", "0000000000000000000000005553440000000000"),
        ] {
            let result = do_get_aggregate_price(
                &request_with(vec![element(doc(), owner())], base, quote),
                &source,
            );
            expect_error_with_ledger(
                &result,
                "objectNotFound",
                "The requested object was not found.",
            );
        }
    }

    /// Errors found before the ledger is resolved carry no ledger fields, and
    /// `noCurrency` or `badCurrency` assets are `invalidParams`.
    #[test]
    fn request_errors_do_not_carry_the_ledger_fields() {
        let source = make_source(vec![("owner", 1, 1_000, "XRP", "USD", 740, 1)]);
        let good = || {
            element(
                Some(JsonValue::Unsigned(1)),
                Some(JsonValue::String(acct("owner"))),
            )
        };

        let empty = do_get_aggregate_price(&request_with(vec![], "XRP", "USD"), &source);
        assert_eq!(
            field(&empty, "error"),
            Some(&JsonValue::String("oracleMalformed".into()))
        );
        assert!(field(&empty, "ledger_current_index").is_none());

        for special in [
            "0000000000000000000000000000000000000001",
            "0000000000000000000000005852500000000000",
        ] {
            let result =
                do_get_aggregate_price(&request_with(vec![good()], special, "USD"), &source);
            assert_eq!(
                field(&result, "error"),
                Some(&JsonValue::String("invalidParams".into()))
            );
            assert!(
                field(&result, "ledger_current_index").is_none(),
                "{result:?}"
            );
        }

        // An invalid base_asset is reported before a missing quote_asset.
        let mut obj = BTreeMap::new();
        obj.insert("oracles".to_string(), JsonValue::Array(vec![good()]));
        obj.insert(
            "base_asset".to_string(),
            JsonValue::String("NOTACURRENCY".into()),
        );
        let result = do_get_aggregate_price(&JsonValue::Object(obj), &source);
        assert_eq!(
            field(&result, "error_message"),
            Some(&JsonValue::String("Invalid parameters.".into()))
        );

        // An invalid ledger selector is reported before a missing field.
        let mut obj = BTreeMap::new();
        obj.insert("ledger_index".to_string(), JsonValue::Bool(true));
        let result = do_get_aggregate_price(&JsonValue::Object(obj), &source);
        assert_eq!(
            field(&result, "error_message"),
            Some(&JsonValue::String(
                "Invalid field 'ledger_index', not string or number.".into()
            )),
            "{result:?}"
        );

        // A bad time_threshold string is invalidParams, not 0.
        let JsonValue::Object(mut obj) = request_with(vec![good()], "XRP", "USD") else {
            unreachable!()
        };
        obj.insert(
            "time_threshold".to_string(),
            JsonValue::String("abc".into()),
        );
        let result = do_get_aggregate_price(&JsonValue::Object(obj), &source);
        assert_eq!(
            field(&result, "error"),
            Some(&JsonValue::String("invalidParams".into()))
        );
    }

    /// A `+` prefix is accepted on numeric strings, and the success response
    /// carries the ledger fields.
    #[test]
    fn numeric_strings_and_success_ledger_fields() {
        let source = make_source(vec![("owner", 1, 1_000, "XRP", "USD", 740, 1)]);
        let JsonValue::Object(mut obj) = request_with(
            vec![element(
                Some(JsonValue::String("+1".into())),
                Some(JsonValue::String(acct("owner"))),
            )],
            "XRP",
            "USD",
        ) else {
            unreachable!()
        };
        obj.insert("trim".to_string(), JsonValue::String("+5".into()));
        obj.insert(
            "time_threshold".to_string(),
            JsonValue::String("100".into()),
        );
        let result = do_get_aggregate_price(&JsonValue::Object(obj), &source);
        assert!(field(&result, "error").is_none(), "{result:?}");
        assert_eq!(
            field(&result, "median"),
            Some(&JsonValue::String("74".into()))
        );
        assert!(field(&result, "ledger_current_index").is_some());
        assert!(field(&result, "validated").is_some());
    }
}
