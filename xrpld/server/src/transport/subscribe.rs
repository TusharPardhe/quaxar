//! The `subscribe` and `unsubscribe` commands, ported from rippled 3.5.0
//! `doSubscribe` (src/xrpld/rpc/handlers/subscribe/Subscribe.cpp) and
//! `doUnsubscribe` (Unsubscribe.cpp).
//!
//! The checks run in rippled's order and return its error codes and
//! messages. A connection's account, book, account history and MPT
//! subscriptions live on its [`WSSession`] and share one cap,
//! `[max_subscriptions_per_connection]`.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use ledger::Ledger;
use protocol::{AccountID, Asset, Book, Currency, Issue, JsonValue, MPTID};
use rpc::{RpcErrorCode, RpcLoadType, RpcRole, RpcStatus};

use crate::session::{AccountHistoryIndex, WSSession};
use crate::subscriptions::{StreamKind, exceeds_subscription_cap};
use crate::transport::{RpcReply, RpcRequest};

/// rippled `rpc::tuning::kSubscriptionsPerReferenceFee`: accounts and MPT
/// issuances covered by one reference fee.
pub const SUBSCRIPTIONS_PER_REFERENCE_FEE: usize = 20;

/// rippled `rpc::tuning::kMaxSubscribeBookSnapshots`: order book snapshots one
/// subscribe request may render.
pub const MAX_SUBSCRIBE_BOOK_SNAPSHOTS: usize = 100;

/// rippled `rpc::tuning::kBookOffers.rDefault`: offers per snapshot page.
pub const BOOK_SNAPSHOT_PAGE_LIMIT: u32 = 60;

/// rippled `kFeeReferenceRpc`.
const FEE_REFERENCE_RPC: i32 = 20;
/// rippled `kFeeMediumBurdenRpc`, charged once per snapshot page.
const FEE_MEDIUM_BURDEN_RPC: i32 = 400;

const TOO_MANY_SUBSCRIPTIONS: &str = "Too many subscriptions for this connection.";
const ACCOUNT_HISTORY_WARNING: &str =
    "account_history_tx_stream is an experimental feature and likely to be removed in the future";

/// rippled `rpc::subscriptionListCharge`: one reference fee per
/// [`SUBSCRIPTIONS_PER_REFERENCE_FEE`] entries, plus one.
pub fn subscription_list_charge(entry_count: usize) -> i32 {
    let units = 1 + entry_count / SUBSCRIPTIONS_PER_REFERENCE_FEE;
    i32::try_from(units)
        .ok()
        .and_then(|units| units.checked_mul(FEE_REFERENCE_RPC))
        .unwrap_or(i32::MAX)
}

/// What the request costs the client.
///
/// `load` is rippled's `context.loadType`, raised with `std::max`. `immediate`
/// is the sum of the `context.consumer.charge(kFeeMediumBurdenRpc)` calls for
/// snapshot pages. rippled charges those at once and `loadType` after the
/// reply; quaxar charges their sum after the reply, before the load warning
/// is checked, so the client is charged the same total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscribeCharges {
    pub load: RpcLoadType,
    pub immediate: i32,
}

impl Default for SubscribeCharges {
    fn default() -> Self {
        Self {
            load: RpcLoadType::Reference,
            immediate: 0,
        }
    }
}

impl SubscribeCharges {
    fn raise(&mut self, load: RpcLoadType) {
        if load.cost() > self.load.cost() {
            self.load = load;
        }
    }

    /// The single load type the server charges.
    pub fn total(self) -> RpcLoadType {
        if self.immediate == 0 {
            return self.load;
        }
        RpcLoadType::Cost(self.load.cost().saturating_add(self.immediate))
    }
}

/// What the subscribe handlers need from the node.
pub trait SubscribeSource {
    /// rippled `Config::useTxTables`.
    fn subscribe_use_tx_tables(&self) -> bool;
    /// rippled `LedgerMaster::getPublishedLedger`, for book snapshots.
    fn subscribe_published_ledger(&self) -> Option<Arc<Ledger>>;
    /// rippled `LedgerMaster::getValidatedLedger`, for account history.
    fn subscribe_validated_ledger(&self) -> Option<Arc<Ledger>>;
    /// rippled `NetworkOPs::getBookPage` with no marker and no proof: the
    /// `offers` array of one page.
    fn subscribe_book_page(
        &self,
        ledger: &Ledger,
        book: Book,
        taker: AccountID,
        limit: u32,
    ) -> Vec<JsonValue>;
}

impl<S> SubscribeSource for S
where
    S: rpc::RpcRuntime
        + rpc::handlers::get_counts::GetCountsSource
        + rpc::handlers::book_offers::BookOffersRuntime,
{
    fn subscribe_use_tx_tables(&self) -> bool {
        self.use_tx_tables()
    }

    fn subscribe_published_ledger(&self) -> Option<Arc<Ledger>> {
        self.app().and_then(|app| app.published_ledger())
    }

    fn subscribe_validated_ledger(&self) -> Option<Arc<Ledger>> {
        let app = self.app()?;
        app.validated_ledger()
            .map(|ledger| app.rpc_ledger_with_node_fetcher(ledger))
    }

    fn subscribe_book_page(
        &self,
        ledger: &Ledger,
        book: Book,
        taker: AccountID,
        limit: u32,
    ) -> Vec<JsonValue> {
        let lookup = rpc::LedgerLookupLedger {
            hash: *ledger.header().hash.as_uint256(),
            seq: ledger.header().seq,
            open: false,
        };
        let mut page = JsonValue::Object(BTreeMap::new());
        self.get_book_page(
            &lookup,
            book,
            taker,
            false,
            limit,
            JsonValue::Null,
            &mut page,
        );
        match page {
            JsonValue::Object(mut object) => match object.remove("offers") {
                Some(JsonValue::Array(offers)) => offers,
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }
}

fn error(code: RpcErrorCode) -> RpcStatus {
    RpcStatus::new(code)
}

/// rippled `rpc::makeParamError`.
fn param_error(message: &str) -> RpcStatus {
    RpcStatus::with_message(RpcErrorCode::InvalidParams, message)
}

fn reply(result: Result<BTreeMap<String, JsonValue>, RpcStatus>) -> RpcReply {
    match result {
        Ok(object) => RpcReply::result(JsonValue::Object(object)),
        Err(status) => {
            let mut value = JsonValue::Object(BTreeMap::new());
            status.inject(&mut value);
            RpcReply::result(value)
        }
    }
}

/// rippled `json::Value::asString` for the `url` field.
fn json_as_string(value: &JsonValue) -> Result<String, RpcStatus> {
    match value {
        JsonValue::String(text) => Ok(text.clone()),
        JsonValue::Null => Ok(String::new()),
        JsonValue::Bool(flag) => Ok(flag.to_string()),
        JsonValue::Signed(number) => Ok(number.to_string()),
        JsonValue::Unsigned(number) => Ok(number.to_string()),
        // jsoncpp asserts; rippled's handler wrapper answers rpcINTERNAL.
        _ => Err(error(RpcErrorCode::Internal)),
    }
}

fn as_bool(value: Option<&JsonValue>) -> bool {
    value.is_some_and(rpc::commands::rpc_helpers::json_as_bool)
}

/// rippled `rpc::parseAccountIds`: every entry a base58 account, or nothing.
fn parse_account_ids(entries: &[JsonValue]) -> HashSet<AccountID> {
    let mut ids = HashSet::new();
    for entry in entries {
        let JsonValue::String(text) = entry else {
            return HashSet::new();
        };
        let Some(id) = protocol::parse_base58_account_id(text) else {
            return HashSet::new();
        };
        ids.insert(id);
    }
    ids
}

/// rippled `rpc::parseMPTIssuanceIDs`.
fn parse_mpt_issuance_ids(entries: &[JsonValue]) -> HashSet<MPTID> {
    let mut ids = HashSet::new();
    for entry in entries {
        let JsonValue::String(text) = entry else {
            return HashSet::new();
        };
        let Ok(id) = MPTID::from_hex(text) else {
            return HashSet::new();
        };
        ids.insert(id);
    }
    ids
}

/// rippled `rpc::parseSubUnsubJson`: the `taker_pays` (source errors) or
/// `taker_gets` (destination errors) side of a `books` entry.
fn parse_book_side(entry: &BTreeMap<String, JsonValue>, name: &str) -> Result<Asset, RpcStatus> {
    let (issuer_error, asset_error) = if name == "taker_pays" {
        (RpcErrorCode::SrcIsrMalformed, RpcErrorCode::SrcCurMalformed)
    } else {
        (RpcErrorCode::DstIsrMalformed, RpcErrorCode::DstAmtMalformed)
    };
    let empty = BTreeMap::new();
    let side = match entry.get(name) {
        Some(JsonValue::Object(side)) => side,
        _ => &empty,
    };

    if side.contains_key("mpt_issuance_id")
        && (side.contains_key("currency") || side.contains_key("issuer"))
    {
        return Err(error(RpcErrorCode::InvalidParams));
    }

    if let Some(currency_value) = side.get("currency") {
        let mut currency = Currency::zero();
        let JsonValue::String(currency_text) = currency_value else {
            return Err(error(asset_error));
        };
        if !protocol::to_currency(&mut currency, currency_text) {
            return Err(error(asset_error));
        }
        let mut account = protocol::xrp_account();
        let bad_issuer = match side.get("issuer") {
            Some(JsonValue::String(issuer)) => !protocol::to_issuer(&mut account, issuer),
            Some(_) => true,
            None => false,
        };
        // Don't allow illegal issuers.
        if bad_issuer
            || currency.is_zero() != account.is_zero()
            || account == protocol::no_account()
        {
            return Err(error(issuer_error));
        }
        return Ok(Asset::from(Issue::new(currency, account)));
    }

    if let Some(mpt_value) = side.get("mpt_issuance_id") {
        let JsonValue::String(text) = mpt_value else {
            return Err(error(asset_error));
        };
        let Ok(id) = MPTID::from_hex(text) else {
            return Err(error(asset_error));
        };
        return Ok(Asset::from(id));
    }

    Err(error(asset_error))
}

fn is_object_or_null(value: Option<&JsonValue>) -> bool {
    matches!(value, Some(JsonValue::Object(_) | JsonValue::Null))
}

/// The checks `doSubscribe` and `doUnsubscribe` share for one `books` entry:
/// shape, both sides, `in != out` and `domain`.
fn parse_book_entry(
    entry: &JsonValue,
    with_taker: bool,
) -> Result<(BTreeMap<String, JsonValue>, Book, Option<AccountID>), RpcStatus> {
    let JsonValue::Object(object) = entry else {
        return Err(error(RpcErrorCode::InvalidParams));
    };
    if !is_object_or_null(object.get("taker_pays")) || !is_object_or_null(object.get("taker_gets"))
    {
        return Err(error(RpcErrorCode::InvalidParams));
    }
    let r#in = parse_book_side(object, "taker_pays")?;
    let out = parse_book_side(object, "taker_gets")?;
    if r#in == out {
        tracing::info!(target: "server", "taker_gets same as taker_pays.");
        return Err(error(RpcErrorCode::BadMarket));
    }

    let mut taker = None;
    if with_taker && let Some(value) = object.get("taker") {
        let JsonValue::String(text) = value else {
            return Err(error(RpcErrorCode::ActMalformed));
        };
        taker = Some(
            protocol::parse_base58_account_id(text)
                .ok_or_else(|| error(RpcErrorCode::ActMalformed))?,
        );
    }

    let mut domain = None;
    if let Some(value) = object.get("domain") {
        let parsed = match value {
            JsonValue::String(text) => protocol::Domain::from_hex(text).ok(),
            _ => None,
        };
        domain = Some(parsed.ok_or_else(|| error(RpcErrorCode::DomainMalformed))?);
    }

    Ok((object.clone(), Book::new(r#in, out, domain), taker))
}

/// One validated `books` entry of a subscribe request (rippled `BookRequest`).
struct BookRequest {
    book: Book,
    taker: Option<AccountID>,
    both: bool,
    snapshot: bool,
}

impl BookRequest {
    /// rippled `countSnapshots`.
    fn snapshots(&self) -> usize {
        match (self.snapshot, self.both) {
            (false, _) => 0,
            (true, false) => 1,
            (true, true) => 2,
        }
    }
}

/// The `url`/`url_username`/`url_password` form (rippled `makeRPCSub`).
///
/// rippled then creates an `RPCSub` that POSTs every message to the URL.
/// quaxar has no such sender, so after rippled's role and URL checks a
/// well-formed URL gets `notSupported`. The deprecated `username`/`password`
/// fields are not read.
fn subscribe_by_url(object: &BTreeMap<String, JsonValue>, role: RpcRole) -> RpcStatus {
    if role != RpcRole::Admin {
        return error(RpcErrorCode::NoPermission);
    }
    let url = match object.get("url").map(json_as_string).transpose() {
        Ok(url) => url.unwrap_or_default(),
        Err(status) => return status,
    };
    let Some(parsed) = basics::string::string_utilities::parse_url(&url) else {
        return param_error("Failed to parse url.");
    };
    if parsed.scheme != "http" && parsed.scheme != "https" {
        return param_error("Only http and https is supported.");
    }
    tracing::debug!(target: "server", %url, "doSubscribe: subscribe by url is not supported");
    error(RpcErrorCode::NotSupported)
}

fn params_object(params: &JsonValue) -> BTreeMap<String, JsonValue> {
    match params {
        JsonValue::Object(object) => object.clone(),
        _ => BTreeMap::new(),
    }
}

/// rippled `doSubscribe`. Sets the request's load type before returning.
pub fn do_subscribe<S: SubscribeSource>(
    source: &S,
    request: RpcRequest<'_>,
    cap: usize,
) -> RpcReply {
    let mut charges = SubscribeCharges::default();
    let result = subscribe(source, &request, cap, &mut charges);
    rpc::set_load_type(charges.total());
    reply(result)
}

/// rippled `doUnsubscribe`. Sets the request's load type before returning.
pub fn do_unsubscribe(request: RpcRequest<'_>) -> RpcReply {
    let mut charges = SubscribeCharges::default();
    let result = unsubscribe(&request, &mut charges);
    rpc::set_load_type(charges.total());
    reply(result)
}

fn subscribe<S: SubscribeSource>(
    source: &S,
    request: &RpcRequest<'_>,
    cap: usize,
    charges: &mut SubscribeCharges,
) -> Result<BTreeMap<String, JsonValue>, RpcStatus> {
    let object = params_object(request.params);
    let role = request.metadata.role;
    let mut result = BTreeMap::new();

    if object.contains_key("url") {
        return Err(subscribe_by_url(&object, role));
    }
    let Some(session) = request.session else {
        // Must be a WebSocket call.
        tracing::info!(target: "server", "doSubscribe: RPC subscribe requires a url");
        return Err(error(RpcErrorCode::InvalidParams));
    };
    session.set_api_version(request.metadata.api_version);

    if let Some(streams) = object.get("streams") {
        let JsonValue::Array(streams) = streams else {
            tracing::info!(target: "server", "doSubscribe: streams requires an array.");
            return Err(error(RpcErrorCode::InvalidParams));
        };
        for stream in streams {
            let JsonValue::String(name) = stream else {
                return Err(error(RpcErrorCode::StreamMalformed));
            };
            let kind =
                StreamKind::from_name(name).ok_or_else(|| error(RpcErrorCode::StreamMalformed))?;
            // rippled requires admin for peer_status only. quaxar also keeps
            // `server` admin-only: it publishes one payload, the admin form.
            if matches!(kind, StreamKind::Server | StreamKind::PeerStatus) && role != RpcRole::Admin
            {
                return Err(error(RpcErrorCode::NoPermission));
            }
            session.subscribe_stream(kind);
        }
    }

    // Both account sets are parsed, then reserved together against the cap,
    // so the pair is all-or-nothing.
    let proposed_key = if object.contains_key("accounts_proposed") {
        "accounts_proposed"
    } else {
        "rt_accounts" // DEPRECATED
    };
    let mut entry_count = 0_usize;
    let mut proposed = None;
    if let Some(value) = object.get(proposed_key) {
        proposed = Some(account_list(value, &mut entry_count, charges)?);
    }
    let mut normal = None;
    if let Some(value) = object.get("accounts") {
        normal = Some(account_list(value, &mut entry_count, charges)?);
    }
    if proposed.is_some() || normal.is_some() {
        let proposed = proposed.unwrap_or_default();
        let normal = normal.unwrap_or_default();
        if !session.try_subscribe_accounts(&proposed, &normal, cap) {
            return Err(param_error(TOO_MANY_SUBSCRIPTIONS));
        }
        tracing::debug!(target: "server", accounts = normal.len(), "doSubscribe: accounts");
    }

    if let Some(history) = object.get("account_history_tx_stream") {
        subscribe_account_history(source, session, role, history, cap, charges)?;
        result.insert(
            "warning".to_owned(),
            JsonValue::String(ACCOUNT_HISTORY_WARNING.to_owned()),
        );
    }

    if let Some(books) = object.get("books") {
        subscribe_books(source, session, books, cap, charges, &mut result)?;
    }

    if let Some(value) = object.get("mpt_issuances") {
        let ids = mpt_list(value, &mut entry_count, charges)?;
        // Counted per connection and capped like the account branches: an
        // atomic check-and-reserve of the net-new issuances.
        if !session.try_subscribe_mpts(&ids, cap) {
            return Err(param_error(TOO_MANY_SUBSCRIPTIONS));
        }
        tracing::debug!(target: "server", mpts = ids.len(), "doSubscribe: mpts");
    }

    Ok(result)
}

/// An `accounts` or `accounts_proposed` list: the request is charged for
/// every entry named so far before the list is parsed (rippled da202c948d).
fn account_list(
    value: &JsonValue,
    entry_count: &mut usize,
    charges: &mut SubscribeCharges,
) -> Result<HashSet<AccountID>, RpcStatus> {
    let JsonValue::Array(entries) = value else {
        return Err(error(RpcErrorCode::InvalidParams));
    };
    *entry_count += entries.len();
    charges.raise(RpcLoadType::Cost(subscription_list_charge(*entry_count)));
    let ids = parse_account_ids(entries);
    if ids.is_empty() {
        return Err(error(RpcErrorCode::ActMalformed));
    }
    Ok(ids)
}

/// An `mpt_issuances` list, charged like [`account_list`].
fn mpt_list(
    value: &JsonValue,
    entry_count: &mut usize,
    charges: &mut SubscribeCharges,
) -> Result<HashSet<MPTID>, RpcStatus> {
    let JsonValue::Array(entries) = value else {
        return Err(error(RpcErrorCode::InvalidParams));
    };
    *entry_count += entries.len();
    charges.raise(RpcLoadType::Cost(subscription_list_charge(*entry_count)));
    let ids = parse_mpt_issuance_ids(entries);
    if ids.is_empty() {
        return Err(error(RpcErrorCode::InvalidParams));
    }
    Ok(ids)
}

/// The account in an `account_history_tx_stream` object.
fn history_account(history: &JsonValue) -> Result<AccountID, RpcStatus> {
    let account = match history {
        JsonValue::Object(object) => match object.get("account") {
            Some(JsonValue::String(account)) => account,
            _ => return Err(error(RpcErrorCode::InvalidParams)),
        },
        _ => return Err(error(RpcErrorCode::InvalidParams)),
    };
    protocol::parse_base58_account_id(account).ok_or_else(|| error(RpcErrorCode::InvalidParams))
}

/// rippled `subscribeAccountHistory` (80d5b568b7) and
/// `NetworkOPs::subAccountHistory`.
///
/// The stream is experimental and admin-only. quaxar streams the
/// transactions validated after the subscription, with rippled's
/// `account_history_tx_index`, `account_history_tx_first` and
/// `account_history_boundary` fields. It does not page backwards through the
/// account's earlier transactions (rippled's `HistTxStream` job).
fn subscribe_account_history<S: SubscribeSource>(
    source: &S,
    session: &WSSession,
    role: RpcRole,
    history: &JsonValue,
    cap: usize,
    charges: &mut SubscribeCharges,
) -> Result<(), RpcStatus> {
    if role != RpcRole::Admin {
        return Err(error(RpcErrorCode::NoPermission));
    }
    if !source.subscribe_use_tx_tables() {
        return Err(error(RpcErrorCode::NotEnabled));
    }
    charges.raise(RpcLoadType::MediumBurden);
    let account = history_account(history)?;

    // Charged against the cap only when net-new. Not atomic, as in rippled:
    // a race adds at most one entry.
    let additional = usize::from(!session.has_account_history_subscription(&account));
    if exceeds_subscription_cap(session.total_subscription_count(), additional, cap) {
        return Err(param_error(TOO_MANY_SUBSCRIPTIONS));
    }

    let index = match source.subscribe_validated_ledger() {
        Some(ledger) => AccountHistoryIndex {
            separation_ledger_seq: ledger.header().seq,
            forward_tx_index: 0,
            have_historical: account_has_history(&ledger, &account),
        },
        // No validated ledger yet: the first published ledger becomes the
        // separation ledger. Whether the account existed there is not known,
        // so no streamed transaction is marked first.
        None => AccountHistoryIndex {
            separation_ledger_seq: 0,
            forward_tx_index: 0,
            have_historical: true,
        },
    };
    if !session.subscribe_account_history(account, index) {
        tracing::debug!(target: "server", "subAccountHistory, already subscribed to account");
        return Err(error(RpcErrorCode::InvalidParams));
    }
    tracing::debug!(target: "server", "doSubscribe: account_history_tx_stream");
    Ok(())
}

/// rippled `subAccountHistoryStart`: the account has earlier transactions
/// when it exists at the separation ledger, unless it is the genesis account
/// still at sequence 1.
fn account_has_history(ledger: &Ledger, account: &AccountID) -> bool {
    let id = basics::base_uint::Uint160::from_void(account.data());
    let Ok(Some(root)) = ledger.read(protocol::account_keylet(id)) else {
        return false;
    };
    if id == protocol::genesis_account_id()
        && root.get_field_u32(protocol::get_field_by_symbol("sfSequence")) == 1
    {
        return false;
    }
    true
}

/// The `books` branch of rippled 3.5.0 `doSubscribe` (06ab08fc9d).
fn subscribe_books<S: SubscribeSource>(
    source: &S,
    session: &WSSession,
    books: &JsonValue,
    cap: usize,
    charges: &mut SubscribeCharges,
    result: &mut BTreeMap<String, JsonValue>,
) -> Result<(), RpcStatus> {
    let JsonValue::Array(entries) = books else {
        return Err(error(RpcErrorCode::InvalidParams));
    };

    // Reject an oversized array before buffering any entries: past the books
    // one connection may hold plus the snapshots one request may render,
    // every entry is a duplicate or a snapshot the budget check rejects.
    if entries.len() > cap && entries.len() - cap > MAX_SUBSCRIBE_BOOK_SNAPSHOTS {
        return Err(param_error("Too many book entries in one request."));
    }

    // Validate every entry before subscribing to any, so a malformed entry
    // rejects the whole request and records nothing.
    let mut requests = Vec::with_capacity(entries.len());
    for entry in entries {
        let (object, book, taker) = parse_book_entry(entry, true)?;
        if !protocol::is_consistent_book(book) {
            tracing::warn!(target: "server", book = %book.text(), "Bad market");
            return Err(error(RpcErrorCode::BadMarket));
        }
        // both_sides and state_now are deprecated.
        let both = as_bool(object.get("both")) || as_bool(object.get("both_sides"));
        let snapshot = as_bool(object.get("snapshot")) || as_bool(object.get("state_now"));
        requests.push(BookRequest {
            book,
            taker,
            both,
            snapshot,
        });
    }

    // Bound the snapshot work by pages, not entries. Entries repeating a book
    // render their own snapshots.
    let snapshot_count: usize = requests.iter().map(BookRequest::snapshots).sum();
    if snapshot_count > MAX_SUBSCRIBE_BOOK_SNAPSHOTS {
        return Err(param_error("Too many book snapshots in one request."));
    }

    // A repeated book is subscribed, and counted against the cap, once. A
    // `both` entry adds the book and its reverse.
    let mut unique = HashSet::new();
    for request in &requests {
        unique.insert(request.book);
        if request.both {
            unique.insert(protocol::reverse_book(request.book));
        }
    }
    if !session.try_subscribe_books(&unique, cap) {
        return Err(param_error(TOO_MANY_SUBSCRIPTIONS));
    }

    if snapshot_count == 0 {
        return Ok(());
    }
    let Some(ledger) = source.subscribe_published_ledger() else {
        return Ok(());
    };
    // Each page costs what one book_offers call costs.
    let mut render_page = |request: &BookRequest, field: &str| {
        charges.immediate = charges.immediate.saturating_add(FEE_MEDIUM_BURDEN_RPC);
        let book = if field == "asks" {
            protocol::reverse_book(request.book)
        } else {
            request.book
        };
        let offers = source.subscribe_book_page(
            &ledger,
            book,
            request.taker.unwrap_or_else(protocol::no_account),
            BOOK_SNAPSHOT_PAGE_LIMIT,
        );
        match result
            .entry(field.to_owned())
            .or_insert_with(|| JsonValue::Array(Vec::new()))
        {
            JsonValue::Array(existing) => existing.extend(offers),
            other => *other = JsonValue::Array(offers),
        }
    };
    for request in requests.iter().filter(|request| request.snapshot) {
        if request.both {
            render_page(request, "bids");
            render_page(request, "asks");
        } else {
            render_page(request, "offers");
        }
    }
    Ok(())
}

fn unsubscribe(
    request: &RpcRequest<'_>,
    charges: &mut SubscribeCharges,
) -> Result<BTreeMap<String, JsonValue>, RpcStatus> {
    let object = params_object(request.params);
    let result = BTreeMap::new();

    if object.contains_key("url") {
        if request.metadata.role != RpcRole::Admin {
            return Err(error(RpcErrorCode::NoPermission));
        }
        // rippled: `findRpcSub` finds nothing, so the reply is empty. quaxar
        // never holds a subscription by url.
        return Ok(result);
    }
    let Some(session) = request.session else {
        return Err(error(RpcErrorCode::InvalidParams));
    };

    if let Some(streams) = object.get("streams") {
        let JsonValue::Array(streams) = streams else {
            return Err(error(RpcErrorCode::InvalidParams));
        };
        for stream in streams {
            let JsonValue::String(name) = stream else {
                return Err(error(RpcErrorCode::StreamMalformed));
            };
            let kind =
                StreamKind::from_name(name).ok_or_else(|| error(RpcErrorCode::StreamMalformed))?;
            session.unsubscribe_stream(kind);
        }
    }

    let proposed_key = if object.contains_key("accounts_proposed") {
        "accounts_proposed"
    } else {
        "rt_accounts" // DEPRECATED
    };
    let mut entry_count = 0_usize;
    if let Some(value) = object.get(proposed_key) {
        let ids = account_list(value, &mut entry_count, charges)?;
        session.unsubscribe_accounts(&ids, true);
    }
    if let Some(value) = object.get("accounts") {
        let ids = account_list(value, &mut entry_count, charges)?;
        session.unsubscribe_accounts(&ids, false);
    }

    if let Some(history) = object.get("account_history_tx_stream") {
        let account = history_account(history)?;
        let mut history_only = false;
        if let JsonValue::Object(fields) = history
            && let Some(value) = fields.get("stop_history_tx_only")
        {
            let JsonValue::Bool(flag) = value else {
                return Err(error(RpcErrorCode::InvalidParams));
            };
            history_only = *flag;
        }
        session.unsubscribe_account_history(&account, history_only);
        tracing::debug!(
            target: "server",
            history_only,
            "doUnsubscribe: account_history_tx_stream"
        );
    }

    if let Some(books) = object.get("books") {
        let JsonValue::Array(entries) = books else {
            return Err(error(RpcErrorCode::InvalidParams));
        };
        // Unchanged in 3.5.0: entries are removed as they are read, so a
        // malformed entry leaves the earlier ones unsubscribed.
        for entry in entries {
            let (object, book, _) = parse_book_entry(entry, false)?;
            if !session.unsubscribe_book(&book) {
                tracing::debug!(target: "server", "doUnsubscribe: book not subscribed");
            }
            if (as_bool(object.get("both")) || as_bool(object.get("both_sides")))
                && !session.unsubscribe_book(&protocol::reverse_book(book))
            {
                tracing::debug!(target: "server", "doUnsubscribe: reversed book not subscribed");
            }
        }
    }

    if let Some(value) = object.get("mpt_issuances") {
        let ids = mpt_list(value, &mut entry_count, charges)?;
        session.unsubscribe_mpts(&ids);
        tracing::debug!(target: "server", mpts = ids.len(), "doUnsubscribe: mpts");
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Mutex;

    use axum::extract::ws::Message;
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    use crate::session::RequestMetadata;
    use crate::subscriptions::{RoutedEvent, SubscriptionManager};

    /// A node with tx tables on, a published ledger that holds two offers
    /// per page, and a log of the pages asked for.
    struct FakeSource {
        use_tx_tables: bool,
        published: Option<Arc<Ledger>>,
        validated: Option<Arc<Ledger>>,
        pages: Mutex<Vec<(Book, AccountID, u32)>>,
    }

    impl Default for FakeSource {
        fn default() -> Self {
            Self {
                use_tx_tables: true,
                published: Some(Arc::new(Ledger::from_ledger_seq_and_close_time(
                    9, 0, false,
                ))),
                validated: None,
                pages: Mutex::new(Vec::new()),
            }
        }
    }

    impl SubscribeSource for FakeSource {
        fn subscribe_use_tx_tables(&self) -> bool {
            self.use_tx_tables
        }
        fn subscribe_published_ledger(&self) -> Option<Arc<Ledger>> {
            self.published.clone()
        }
        fn subscribe_validated_ledger(&self) -> Option<Arc<Ledger>> {
            self.validated.clone()
        }
        fn subscribe_book_page(
            &self,
            _ledger: &Ledger,
            book: Book,
            taker: AccountID,
            limit: u32,
        ) -> Vec<JsonValue> {
            let mut pages = self.pages.lock().unwrap();
            pages.push((book, taker, limit));
            let page = pages.len() as u64;
            vec![
                JsonValue::Unsigned(page * 10),
                JsonValue::Unsigned(page * 10 + 1),
            ]
        }
    }

    struct Client {
        manager: Arc<SubscriptionManager>,
        session: WSSession,
        metadata: RequestMetadata,
        receiver: mpsc::Receiver<Message>,
    }

    fn client(role: RpcRole, cap: Option<usize>) -> Client {
        let manager = Arc::new(SubscriptionManager::new(64));
        manager.set_max_subscriptions_per_connection(cap);
        let mut metadata = RequestMetadata::from_headers(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51_300),
            &http::HeaderMap::new(),
        );
        metadata.role = role;
        metadata.is_websocket = true;
        let (sender, receiver) = mpsc::channel(crate::router::WS_SEND_QUEUE_LIMIT);
        let session = WSSession::new(7, metadata.clone(), sender, Arc::clone(&manager));
        Client {
            manager,
            session,
            metadata,
            receiver,
        }
    }

    impl Client {
        fn call_with(
            &self,
            source: &FakeSource,
            method: &str,
            params: Value,
        ) -> (Value, RpcLoadType) {
            let params = crate::json::to_protocol_json(params);
            let request = RpcRequest {
                method,
                params: &params,
                metadata: &self.metadata,
                session: Some(&self.session),
            };
            let (reply, load) = rpc::state::request_load::with_load_type_scope(|| {
                if method == "subscribe" {
                    do_subscribe(
                        source,
                        request,
                        self.manager.max_subscriptions_per_connection(),
                    )
                } else {
                    do_unsubscribe(request)
                }
            });
            let RpcReply::Result(result) = reply else {
                panic!("{method} reply must be a result");
            };
            (crate::json::from_protocol_json(&result), load)
        }

        fn call(&self, method: &str, params: Value) -> Value {
            self.call_with(&FakeSource::default(), method, params).0
        }

        async fn next(&mut self) -> Option<Value> {
            match tokio::time::timeout(std::time::Duration::from_millis(300), self.receiver.recv())
                .await
            {
                Ok(Some(Message::Text(text))) => Some(serde_json::from_str(&text).unwrap()),
                _ => None,
            }
        }
    }

    fn account(n: u8) -> AccountID {
        AccountID::from_array([n; 20])
    }

    fn accounts(count: usize, first: u8) -> Vec<String> {
        (0..count)
            .map(|i| protocol::to_base58(account(first + i as u8)))
            .collect()
    }

    fn mpts(count: usize, first: u8) -> Vec<String> {
        (0..count)
            .map(|i| MPTID::from_array([first + i as u8; 24]).to_string())
            .collect()
    }

    fn gateway() -> String {
        protocol::to_base58(account(0xEE))
    }

    fn usd_book(currency: &str) -> Value {
        json!({
            "taker_pays": {"currency": currency, "issuer": gateway()},
            "taker_gets": {"currency": "XRP"},
        })
    }

    fn usd_book_struct(currency: &str) -> Book {
        let mut code = Currency::zero();
        assert!(protocol::to_currency(&mut code, currency));
        Book::new(
            Issue::new(code, account(0xEE)),
            Issue::new(Currency::zero(), protocol::xrp_account()),
            None,
        )
    }

    fn assert_error(reply: &Value, token: &str, message: &str) {
        assert_eq!(reply["error"], token, "{reply}");
        assert_eq!(reply["error_message"], message, "{reply}");
    }

    const TOO_MANY: &str = "Too many subscriptions for this connection.";

    /// rippled Subscribe_test `testSubErrors`, for both commands (WebSocket).
    #[tokio::test]
    async fn sub_errors_match_rippled() {
        let c = client(RpcRole::Admin, None);
        let non_arrays = [
            json!(null),
            json!(1),
            json!(1u64),
            json!(""),
            json!(true),
            json!({}),
        ];
        for method in ["subscribe", "unsubscribe"] {
            for field in ["accounts_proposed", "accounts"] {
                for bad in &non_arrays {
                    let r = c.call(method, json!({ field: bad }));
                    assert_error(&r, "invalidParams", "Invalid parameters.");
                    assert_eq!(r["error_code"], 31);
                }
                let r = c.call(method, json!({ field: [] }));
                assert_error(&r, "actMalformed", "Account malformed.");
                assert_eq!(r["error_code"], 35);
            }
            for bad in &non_arrays {
                let r = c.call(method, json!({ "mpt_issuances": bad }));
                assert_error(&r, "invalidParams", "Invalid parameters.");
            }
            for bad in [
                json!([1]),
                json!(["not-an-mpt-issuance-id"]),
                json!(["0123456789ABCDEF"]),
            ] {
                let r = c.call(method, json!({ "mpt_issuances": bad }));
                assert_error(&r, "invalidParams", "Invalid parameters.");
            }
            for bad in &non_arrays {
                let r = c.call(method, json!({ "books": bad }));
                assert_error(&r, "invalidParams", "Invalid parameters.");
            }
            let r = c.call(method, json!({"books": [1]}));
            assert_error(&r, "invalidParams", "Invalid parameters.");

            let gw = gateway();
            let usd = json!({"currency": "USD", "issuer": gw});
            let cases = [
                (
                    json!({}),
                    json!({}),
                    "srcCurMalformed",
                    "Source currency is malformed.",
                ),
                (
                    json!({"currency": "ZZZZ"}),
                    json!({}),
                    "srcCurMalformed",
                    "Source currency is malformed.",
                ),
                (
                    json!({"currency": "USD", "issuer": 1}),
                    json!({}),
                    "srcIsrMalformed",
                    "Source issuer is malformed.",
                ),
                (
                    json!({"currency": "USD", "issuer": format!("{gw}DEAD")}),
                    json!({}),
                    "srcIsrMalformed",
                    "Source issuer is malformed.",
                ),
                (
                    usd.clone(),
                    json!({}),
                    "dstAmtMalformed",
                    "Destination amount/currency/issuer is malformed.",
                ),
                (
                    usd.clone(),
                    json!({"currency": "ZZZZ"}),
                    "dstAmtMalformed",
                    "Destination amount/currency/issuer is malformed.",
                ),
                (
                    usd.clone(),
                    json!({"currency": "USD", "issuer": 1}),
                    "dstIsrMalformed",
                    "Destination issuer is malformed.",
                ),
                (
                    usd.clone(),
                    json!({"currency": "USD", "issuer": format!("{gw}DEAD")}),
                    "dstIsrMalformed",
                    "Destination issuer is malformed.",
                ),
                (usd.clone(), usd.clone(), "badMarket", "No such market."),
            ];
            for (pays, gets, token, message) in cases {
                let r = c.call(
                    method,
                    json!({"books": [{"taker_pays": pays, "taker_gets": gets}]}),
                );
                assert_error(&r, token, message);
            }

            for bad in &non_arrays {
                let r = c.call(method, json!({ "streams": bad }));
                assert_error(&r, "invalidParams", "Invalid parameters.");
            }
            for bad in [json!([1]), json!(["not_a_stream"])] {
                let r = c.call(method, json!({ "streams": bad }));
                assert_error(&r, "malformedStream", "Stream malformed.");
                assert_eq!(r["error_code"], 71);
            }
        }

        // Subscribe only: a malformed taker.
        for taker in [
            json!(1),
            json!("not_an_account"),
            json!(format!("{}DEAD", accounts(1, 1)[0])),
        ] {
            let mut book = usd_book("USD");
            book["taker"] = taker;
            let r = c.call("subscribe", json!({ "books": [book] }));
            assert_error(&r, "actMalformed", "Account malformed.");
        }
        assert_eq!(c.session.total_subscription_count(), 0);
    }

    /// rippled testSubErrors: the JSON-RPC (no session) and `url` forms.
    #[tokio::test]
    async fn rpc_and_url_forms_match_rippled() {
        let admin = client(RpcRole::Admin, None);
        let guest = client(RpcRole::Guest, None);
        let source = FakeSource::default();
        for method in ["subscribe", "unsubscribe"] {
            let params = crate::json::to_protocol_json(json!({}));
            let request = RpcRequest {
                method,
                params: &params,
                metadata: &admin.metadata,
                session: None,
            };
            let reply = if method == "subscribe" {
                do_subscribe(&source, request, 10)
            } else {
                do_unsubscribe(request)
            };
            let RpcReply::Result(reply) = reply else {
                panic!("result");
            };
            let reply = crate::json::from_protocol_json(&reply);
            assert_error(&reply, "invalidParams", "Invalid parameters.");

            let r = guest.call(method, json!({"url": "no-url"}));
            assert_error(
                &r,
                "noPermission",
                "You don't have permission for this command.",
            );
        }
        let r = admin.call(
            "subscribe",
            json!({"url": "not-a-url", "username": "admin", "password": "password"}),
        );
        assert_error(&r, "invalidParams", "Failed to parse url.");
        let r = admin.call(
            "subscribe",
            json!({"url": "ftp://scheme.not.supported.tld"}),
        );
        assert_error(&r, "invalidParams", "Only http and https is supported.");
        // quaxar sends nothing to URLs.
        let r = admin.call("subscribe", json!({"url": "http://127.0.0.1:9/"}));
        assert_eq!(r["error"], "notSupported", "{r}");
        // rippled: an unknown url unsubscribes nothing and succeeds.
        let r = admin.call("unsubscribe", json!({"url": "not-a-url"}));
        assert!(r.get("error").is_none(), "{r}");
    }

    /// rippled testSubscriptionCapRejects, testReSubscribeNotOvercounted and
    /// testMultiFieldNoPartialSubscribe.
    #[tokio::test]
    async fn account_cap_counts_net_new_and_is_all_or_nothing() {
        let c = client(RpcRole::Guest, Some(5));
        let r = c.call("subscribe", json!({"accounts": accounts(6, 1)}));
        assert_error(&r, "invalidParams", TOO_MANY);

        let five = accounts(5, 1);
        assert!(
            c.call("subscribe", json!({"accounts": five}))
                .get("error")
                .is_none()
        );
        assert!(
            c.call("subscribe", json!({"accounts": five}))
                .get("error")
                .is_none()
        );
        assert_eq!(c.session.total_subscription_count(), 5);

        let c = client(RpcRole::Guest, Some(5));
        let r = c.call(
            "subscribe",
            json!({"accounts_proposed": accounts(3, 1), "accounts": accounts(3, 100)}),
        );
        assert_error(&r, "invalidParams", TOO_MANY);
        let r = c.call("subscribe", json!({"accounts": accounts(3, 200)}));
        assert!(r.get("error").is_none(), "{r}");
    }

    /// rippled testMPTCapRejects, testMPTSharesCapWithAccounts and
    /// testMPTUnsubscribeFreesCap.
    #[tokio::test]
    async fn mpt_issuances_share_the_cap_with_accounts() {
        let c = client(RpcRole::Guest, Some(5));
        assert!(
            c.call("subscribe", json!({"accounts": accounts(3, 1)}))
                .get("error")
                .is_none()
        );
        let r = c.call("subscribe", json!({"mpt_issuances": mpts(3, 1)}));
        assert_error(&r, "invalidParams", TOO_MANY);
        assert!(
            c.call("subscribe", json!({"mpt_issuances": mpts(2, 1)}))
                .get("error")
                .is_none()
        );

        let c = client(RpcRole::Guest, Some(5));
        let five = mpts(5, 1);
        assert!(
            c.call("subscribe", json!({"mpt_issuances": five}))
                .get("error")
                .is_none()
        );
        let r = c.call("subscribe", json!({"accounts": accounts(1, 1)}));
        assert_error(&r, "invalidParams", TOO_MANY);
        assert!(
            c.call("unsubscribe", json!({"mpt_issuances": five}))
                .get("error")
                .is_none()
        );
        assert!(
            c.call("subscribe", json!({"mpt_issuances": mpts(5, 100)}))
                .get("error")
                .is_none()
        );
    }

    /// rippled 06ab08fc9d: books count against the cap (testBooksCapIndependentOfAccounts
    /// now uses a cap of 6 for 5 accounts plus one book), `both` counts two,
    /// and a repeated book counts once.
    #[tokio::test]
    async fn books_count_against_the_cap() {
        let c = client(RpcRole::Guest, Some(6));
        assert!(
            c.call("subscribe", json!({"accounts": accounts(5, 1)}))
                .get("error")
                .is_none()
        );
        let r = c.call("subscribe", json!({"books": [usd_book("USD")]}));
        assert!(r.get("error").is_none(), "{r}");
        assert_eq!(c.session.total_subscription_count(), 6);
        let r = c.call("subscribe", json!({"books": [usd_book("EUR")]}));
        assert_error(&r, "invalidParams", TOO_MANY);

        let c = client(RpcRole::Guest, Some(1));
        let mut both = usd_book("USD");
        both["both"] = json!(true);
        let r = c.call("subscribe", json!({ "books": [both] }));
        assert_error(&r, "invalidParams", TOO_MANY);
        assert_eq!(c.session.total_subscription_count(), 0);
        let r = c.call(
            "subscribe",
            json!({"books": [usd_book("USD"), usd_book("USD")]}),
        );
        assert!(r.get("error").is_none(), "{r}");
        assert_eq!(c.session.total_subscription_count(), 1);

        // Unsubscribing frees the allowance; `both` removes the reverse too.
        let c = client(RpcRole::Guest, Some(2));
        let mut both = usd_book("USD");
        both["both"] = json!(true);
        assert!(
            c.call("subscribe", json!({ "books": [both.clone()] }))
                .get("error")
                .is_none()
        );
        assert_eq!(c.session.total_subscription_count(), 2);
        assert!(
            c.call("unsubscribe", json!({ "books": [both] }))
                .get("error")
                .is_none()
        );
        assert_eq!(c.session.total_subscription_count(), 0);
    }

    /// rippled 06ab08fc9d: every entry is validated before any is subscribed.
    #[tokio::test]
    async fn a_malformed_books_entry_subscribes_nothing() {
        let c = client(RpcRole::Guest, None);
        let r = c.call(
            "subscribe",
            json!({"books": [usd_book("USD"), {"taker_pays": {}, "taker_gets": {}}]}),
        );
        assert_error(&r, "srcCurMalformed", "Source currency is malformed.");
        assert_eq!(c.session.total_subscription_count(), 0);
    }

    /// rippled 06ab08fc9d: the entry and snapshot limits.
    #[tokio::test]
    async fn oversized_books_requests_are_rejected() {
        let c = client(RpcRole::Guest, Some(1));
        let entries = vec![usd_book("USD"); 102];
        let r = c.call("subscribe", json!({ "books": entries }));
        assert_error(&r, "invalidParams", "Too many book entries in one request.");
        // cap + 100 entries pass the size check; they are one book.
        let entries = vec![usd_book("USD"); 101];
        assert!(
            c.call("subscribe", json!({ "books": entries }))
                .get("error")
                .is_none()
        );

        let c = client(RpcRole::Guest, None);
        let mut snapshot = usd_book("USD");
        snapshot["snapshot"] = json!(true);
        let mut both = snapshot.clone();
        both["both"] = json!(true);
        // 99 single pages plus one `both` entry: 101 pages.
        let mut entries = vec![snapshot.clone(); 99];
        entries.push(both);
        let r = c.call("subscribe", json!({ "books": entries }));
        assert_error(
            &r,
            "invalidParams",
            "Too many book snapshots in one request.",
        );
        assert_eq!(c.session.total_subscription_count(), 0);

        let source = FakeSource::default();
        let (r, load) = c.call_with(
            &source,
            "subscribe",
            json!({ "books": vec![snapshot; 100] }),
        );
        assert!(r.get("error").is_none());
        assert_eq!(r["offers"].as_array().unwrap().len(), 200);
        // Each page is charged kFeeMediumBurdenRpc on top of the load type.
        assert_eq!(load, RpcLoadType::Cost(20 + 100 * 400));
    }

    /// rippled 06ab08fc9d: each entry renders its own pages with its own
    /// taker: `offers` for one side, `bids` (the book) and `asks` (its
    /// reverse) for `both`, 60 offers per page from the published ledger.
    #[tokio::test]
    async fn snapshots_render_each_entry_with_its_taker() {
        let c = client(RpcRole::Guest, None);
        let taker = accounts(1, 0x42).remove(0);
        let mut one = usd_book("USD");
        one["snapshot"] = json!(true);
        one["taker"] = json!(taker);
        let mut both = usd_book("EUR");
        both["state_now"] = json!(true);
        both["both_sides"] = json!(true);
        let source = FakeSource::default();
        let (r, load) = c.call_with(&source, "subscribe", json!({ "books": [one, both] }));
        assert_eq!(r["offers"], json!([10, 11]), "{r}");
        assert_eq!(r["bids"], json!([20, 21]), "{r}");
        assert_eq!(r["asks"], json!([30, 31]), "{r}");
        assert_eq!(load, RpcLoadType::Cost(20 + 3 * 400));
        let pages = source.pages.lock().unwrap().clone();
        assert_eq!(
            pages,
            vec![
                (usd_book_struct("USD"), account(0x42), 60),
                (usd_book_struct("EUR"), protocol::no_account(), 60),
                (
                    protocol::reverse_book(usd_book_struct("EUR")),
                    protocol::no_account(),
                    60
                ),
            ]
        );

        // Without a published ledger nothing is rendered or charged.
        let c = client(RpcRole::Guest, None);
        let source = FakeSource {
            published: None,
            ..FakeSource::default()
        };
        let mut snapshot = usd_book("USD");
        snapshot["snapshot"] = json!(true);
        let (r, load) = c.call_with(&source, "subscribe", json!({ "books": [snapshot] }));
        assert_eq!(r, json!({}));
        assert_eq!(load, RpcLoadType::Reference);
    }

    /// rippled 9a94a263a9 and da202c948d: accounts and MPT issuances are
    /// charged by the number of entries named, counted before parsing.
    #[tokio::test]
    async fn lists_are_charged_by_entry_count() {
        let c = client(RpcRole::Guest, None);
        let source = FakeSource::default();
        let (_, load) = c.call_with(&source, "subscribe", json!({"accounts": accounts(10, 1)}));
        assert_eq!(load.cost(), 20);
        let (_, load) = c.call_with(
            &source,
            "subscribe",
            json!({"accounts_proposed": accounts(30, 1), "accounts": accounts(10, 100)}),
        );
        assert_eq!(load.cost(), 20 * (1 + 40 / 20));
        // Accounts and issuances share one count.
        let (_, load) = c.call_with(
            &source,
            "subscribe",
            json!({"accounts": accounts(30, 1), "mpt_issuances": mpts(30, 1)}),
        );
        assert_eq!(load.cost(), 20 * (1 + 60 / 20));
        // A list that fails to parse is charged too.
        let bad = vec!["not-an-account"; 45];
        let (r, load) = c.call_with(&source, "unsubscribe", json!({ "accounts": bad }));
        assert_error(&r, "actMalformed", "Account malformed.");
        assert_eq!(load.cost(), 60);
        let (_, load) = c.call_with(
            &source,
            "unsubscribe",
            json!({"mpt_issuances": mpts(25, 1)}),
        );
        assert_eq!(load.cost(), 40);
    }

    fn history(account: &str) -> Value {
        json!({"account_history_tx_stream": {"account": account}})
    }

    /// rippled 80d5b568b7: the experimental stream is admin-only, checked
    /// before the tx tables and the parameters.
    #[tokio::test]
    async fn account_history_is_admin_only() {
        let alice = accounts(1, 1).remove(0);
        for role in [
            RpcRole::Guest,
            RpcRole::User,
            RpcRole::Identified,
            RpcRole::Proxy,
        ] {
            let c = client(role, None);
            let off = FakeSource {
                use_tx_tables: false,
                ..FakeSource::default()
            };
            let (r, _) = c.call_with(&off, "subscribe", json!({"account_history_tx_stream": 1}));
            assert_error(
                &r,
                "noPermission",
                "You don't have permission for this command.",
            );
            let r = c.call("subscribe", history(&alice));
            assert_eq!(r["error_code"], 6, "{r}");
            assert_eq!(c.session.total_subscription_count(), 0);
        }

        let c = client(RpcRole::Admin, None);
        let off = FakeSource {
            use_tx_tables: false,
            ..FakeSource::default()
        };
        let (r, _) = c.call_with(&off, "subscribe", history(&alice));
        assert_eq!(r["error"], "notEnabled", "{r}");
        for bad in [json!({}), json!({"account": 1}), json!({"account": "bad"})] {
            let r = c.call("subscribe", json!({ "account_history_tx_stream": bad }));
            assert_error(&r, "invalidParams", "Invalid parameters.");
        }
        let (r, load) = c.call_with(&FakeSource::default(), "subscribe", history(&alice));
        assert_eq!(r["warning"], ACCOUNT_HISTORY_WARNING, "{r}");
        assert_eq!(load, RpcLoadType::MediumBurden);
    }

    /// rippled testHistoryReSubscribeNotOvercounted and
    /// testHistoryCapRejectsNetNew.
    #[tokio::test]
    async fn account_history_cap_counts_net_new() {
        let c = client(RpcRole::Admin, Some(1));
        let alice = accounts(1, 1).remove(0);
        let bob = accounts(1, 2).remove(0);
        assert!(c.call("subscribe", history(&alice)).get("error").is_none());
        let r = c.call("subscribe", history(&alice));
        assert_error(&r, "invalidParams", "Invalid parameters.");
        let r = c.call("subscribe", history(&bob));
        assert_error(&r, "invalidParams", TOO_MANY);

        let r = c.call(
            "unsubscribe",
            json!({"account_history_tx_stream": {"account": alice, "stop_history_tx_only": 1}}),
        );
        assert_error(&r, "invalidParams", "Invalid parameters.");
        let r = c.call(
            "unsubscribe",
            json!({"account_history_tx_stream": {"account": alice, "stop_history_tx_only": true}}),
        );
        assert!(r.get("error").is_none());
        assert_eq!(c.session.total_subscription_count(), 1);
        assert!(
            c.call("unsubscribe", history(&alice))
                .get("error")
                .is_none()
        );
        assert!(c.call("subscribe", history(&bob)).get("error").is_none());
    }

    fn routed(
        validated: bool,
        ledger_seq: u32,
        accounts: &[AccountID],
        books: &[Book],
        last: bool,
    ) -> RoutedEvent {
        RoutedEvent::from(app::state::subscription_routing::RoutedTransaction {
            validated,
            ledger_seq,
            accounts: accounts.iter().copied().collect(),
            books: books.iter().copied().collect(),
            mpt_ids: Default::default(),
            last_in_ledger: last,
            event: crate::json::to_protocol_json(json!({
                "type": "transaction",
                "ledger_index": ledger_seq,
                "validated": validated,
            })),
        })
    }

    /// rippled pubAccountTransaction / pubProposedAccountTransaction: one
    /// message per connection, proposed messages to `accounts_proposed` only.
    #[tokio::test]
    async fn account_messages_follow_rippled() {
        let mut c = client(RpcRole::Guest, None);
        let alice = accounts(1, 1).remove(0);
        let bob = accounts(1, 2).remove(0);
        assert!(
            c.call("subscribe", json!({"accounts": [alice]}))
                .get("error")
                .is_none()
        );
        assert!(
            c.call("subscribe", json!({"accounts_proposed": [bob]}))
                .get("error")
                .is_none()
        );
        tokio::task::yield_now().await;

        c.manager
            .publish_routed(routed(false, 5, &[account(1)], &[], false));
        assert!(
            c.next().await.is_none(),
            "proposed messages skip `accounts`"
        );
        c.manager
            .publish_routed(routed(false, 5, &[account(2)], &[], false));
        assert_eq!(c.next().await.unwrap()["validated"], false);
        c.manager
            .publish_routed(routed(true, 6, &[account(1), account(2)], &[], false));
        assert_eq!(c.next().await.unwrap()["ledger_index"], 6);
        assert!(c.next().await.is_none(), "once per connection");
        c.manager
            .publish_routed(routed(true, 7, &[account(3)], &[], false));
        assert!(c.next().await.is_none());

        let r = c.call(
            "unsubscribe",
            json!({"accounts": [alice], "accounts_proposed": [bob]}),
        );
        assert!(r.get("error").is_none());
        assert_eq!(c.session.total_subscription_count(), 0);
        tokio::task::yield_now().await;
        c.manager
            .publish_routed(routed(true, 8, &[account(1)], &[], false));
        assert!(c.next().await.is_none());
    }

    /// rippled pubBookTransaction and pubAccountTransaction send separately:
    /// a connection holding the affected book and account gets two messages.
    #[tokio::test]
    async fn book_and_account_publishers_each_send() {
        let mut c = client(RpcRole::Guest, None);
        let alice = accounts(1, 1).remove(0);
        let r = c.call(
            "subscribe",
            json!({"accounts": [alice], "books": [usd_book("USD")]}),
        );
        assert!(r.get("error").is_none(), "{r}");
        tokio::task::yield_now().await;
        let book = usd_book_struct("USD");
        c.manager
            .publish_routed(routed(true, 6, &[account(1)], &[book], false));
        assert!(c.next().await.is_some());
        assert!(c.next().await.is_some());
        assert!(c.next().await.is_none());
        c.manager
            .publish_routed(routed(true, 7, &[], &[protocol::reverse_book(book)], false));
        assert!(
            c.next().await.is_none(),
            "the reverse book is a different book"
        );
    }

    /// rippled pubAccountTransaction for account history: transactions after
    /// the separation ledger, numbered from 0, `account_history_tx_first` on
    /// the first when the account had no history, `account_history_boundary`
    /// on the last of a ledger.
    #[tokio::test]
    async fn account_history_streams_forward_transactions() {
        let mut c = client(RpcRole::Admin, None);
        let source = FakeSource {
            validated: Some(Arc::new(Ledger::from_ledger_seq_and_close_time(
                10, 0, false,
            ))),
            ..FakeSource::default()
        };
        let alice = accounts(1, 1).remove(0);
        let (r, _) = c.call_with(&source, "subscribe", history(&alice));
        assert!(r.get("error").is_none(), "{r}");
        tokio::task::yield_now().await;

        c.manager
            .publish_routed(routed(true, 10, &[account(1)], &[], true));
        assert!(c.next().await.is_none(), "the separation ledger is history");
        c.manager
            .publish_routed(routed(true, 11, &[account(1)], &[], false));
        let first = c.next().await.unwrap();
        assert_eq!(first["account_history_tx_index"], 0);
        // alice does not exist in the separation ledger.
        assert_eq!(first["account_history_tx_first"], true);
        assert!(first.get("account_history_boundary").is_none());
        c.manager
            .publish_routed(routed(true, 11, &[account(1)], &[], true));
        let second = c.next().await.unwrap();
        assert_eq!(second["account_history_tx_index"], 1);
        assert!(second.get("account_history_tx_first").is_none());
        assert_eq!(second["account_history_boundary"], true);
        c.manager
            .publish_routed(routed(false, 12, &[account(1)], &[], false));
        assert!(
            c.next().await.is_none(),
            "proposed transactions are not history"
        );
    }

    /// rippled Book_test testOneSideEmptyBook: a subscription with
    /// taker_pays USD / taker_gets XRP is told about the ask (an offer with
    /// TakerPays XRP, TakerGets USD) and not about the bid, because
    /// affectedBooks keys an offer by {TakerGets, TakerPays}.
    #[tokio::test]
    async fn book_stream_orientation_matches_rippled_book_test() {
        use protocol::{LedgerEntryType, STAmount, STArray, STObject, TxMeta, get_field_by_symbol};
        let mut c = client(RpcRole::Guest, None);
        let r = c.call("subscribe", json!({"books": [usd_book("USD")]}));
        assert!(r.get("error").is_none(), "{r}");
        tokio::task::yield_now().await;

        let usd = usd_book_struct("USD").r#in;
        let offer_meta = |pays: STAmount, gets: STAmount| {
            let mut fields = STObject::new(get_field_by_symbol("sfNewFields"));
            fields.set_field_amount(get_field_by_symbol("sfTakerPays"), pays);
            fields.set_field_amount(get_field_by_symbol("sfTakerGets"), gets);
            let mut node = STObject::new(get_field_by_symbol("sfCreatedNode"));
            node.set_field_u16(
                get_field_by_symbol("sfLedgerEntryType"),
                LedgerEntryType::Offer.code(),
            );
            node.set_field_object(get_field_by_symbol("sfNewFields"), fields);
            let mut nodes = STArray::new(get_field_by_symbol("sfAffectedNodes"));
            nodes.push_back(node);
            let mut object = STObject::new(get_field_by_symbol("sfTransactionMetaData"));
            object.set_field_u8(get_field_by_symbol("sfTransactionResult"), 0);
            object.set_field_u32(get_field_by_symbol("sfTransactionIndex"), 0);
            object.set_field_array(get_field_by_symbol("sfAffectedNodes"), nodes);
            TxMeta::from_stobject(Default::default(), 3, object)
        };
        let usd_100 =
            STAmount::new_with_asset(get_field_by_symbol("sfTakerGets"), usd, 100, 0, false);
        let ask = offer_meta(STAmount::new_native(700, false), usd_100.clone());
        let bid = offer_meta(usd_100, STAmount::new_native(75, false));
        let ask_books: Vec<Book> = app::state::subscription_routing::affected_books(&ask)
            .into_iter()
            .collect();
        let bid_books: Vec<Book> = app::state::subscription_routing::affected_books(&bid)
            .into_iter()
            .collect();

        c.manager
            .publish_routed(routed(true, 4, &[], &bid_books, false));
        assert!(c.next().await.is_none(), "the bid is not in this stream");
        c.manager
            .publish_routed(routed(true, 5, &[], &ask_books, false));
        assert_eq!(c.next().await.expect("the ask is")["ledger_index"], 5);
    }

    /// rippled Tuning.h: 25'000 entries cost 25'020; a short list costs one
    /// reference fee.
    #[test]
    fn subscription_list_charge_matches_rippled_tuning() {
        assert_eq!(subscription_list_charge(0), 20);
        assert_eq!(subscription_list_charge(19), 20);
        assert_eq!(subscription_list_charge(20), 40);
        assert_eq!(subscription_list_charge(25_000), 25_020);
    }

    #[test]
    fn charges_take_the_larger_load_and_add_page_charges() {
        let mut charges = SubscribeCharges::default();
        charges.raise(RpcLoadType::Cost(subscription_list_charge(100)));
        assert_eq!(charges.total(), RpcLoadType::Cost(120));
        charges.raise(RpcLoadType::MediumBurden);
        assert_eq!(charges.total(), RpcLoadType::MediumBurden);
        charges.raise(RpcLoadType::Cost(subscription_list_charge(10)));
        assert_eq!(charges.total(), RpcLoadType::MediumBurden);
        charges.immediate = 2 * FEE_MEDIUM_BURDEN_RPC;
        assert_eq!(charges.total(), RpcLoadType::Cost(1_200));
    }
}
