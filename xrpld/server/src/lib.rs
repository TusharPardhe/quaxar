//! First `xrpld/server` transport seam for HTTP JSON-RPC and WebSocket
//! subscriptions.
//!
//! This crate ports the outer `ServerHandler`-style request handling shell,
//! plus `Handoff`, `Session`, `WSSession`, a minimal subscription router, and
//! a small executable bootstrap seam for listener-only runtime bring-up.

pub mod runtime;
pub mod transport;
pub mod tunnel;

pub use runtime::bootstrap;
pub use runtime::status;
pub use transport::auth;
pub use transport::handoff;
pub use transport::json;
pub use transport::router;
pub use transport::session;
pub use transport::subscriptions;

pub use auth::{
    ServerAuth, ServerAuthConfig, authorized_http, forwarded_for, ip_allowed,
    password_unrequired_or_sent_correct, request_role,
};
pub use handoff::Handoff;
pub use json::{from_protocol_json, to_protocol_json};
pub use router::{
    RpcServer, RpcServerConfig, RpcServerPortBuild, RpcServerPortDeferredProtocol,
    RpcServerPortPolicy,
};
pub use runtime::{ServerRuntime, ServerRuntimeBuildReport, ServerTransportReport};
pub use session::{RequestMetadata, Session, WSSession};
pub use status::{
    OwnedServerStatusSource, ServerStatusSource, invalid_protocol_response, status_page_response,
};
pub use subscriptions::{StreamKind, SubscriptionEvent, SubscriptionManager};
pub use transport::{RpcDispatcher, RpcError, RpcReply, RpcRequest};

use std::collections::BTreeMap;
use std::sync::Arc;

use protocol::{JsonValue, StBase};

use rpc::{
    AccountInfoRequest, AccountInfoSource, AccountLinesRequest, AccountLinesSource,
    AccountTxSource, FeeSource, JsonContext, JsonContextHeaders, LedgerClosedSource,
    LedgerCurrentSource, LedgerEntryRequest, LedgerEntrySource, LedgerSource, ManifestSource,
    RpcRole, RpcRuntime, ServerInfoSource, TransactionEntryRequest, TransactionEntrySource,
    TxHistoryRequest, TxHistorySource, TxRequest, TxSource,
};

#[derive(Clone)]
pub struct BuiltinDispatcher<S> {
    pub source: S,
    pub subscriptions: SubscriptionManager,
    pub path_requests: Option<Arc<rpc::PathRequestManager>>,
    pub path_source: Option<Arc<dyn rpc::PathFinderSource + Send + Sync>>,
    /// The `public_url` admin RPC; `None` answers notReady.
    pub public_url: Option<tunnel::PublicUrlHandle>,
}

impl<S> BuiltinDispatcher<S> {
    pub fn new(source: S, subscriptions: SubscriptionManager) -> Self {
        Self {
            source,
            subscriptions,
            path_requests: None,
            path_source: None,
            public_url: None,
        }
    }

    pub fn with_path_find(
        mut self,
        path_requests: Arc<rpc::PathRequestManager>,
        path_source: Arc<dyn rpc::PathFinderSource + Send + Sync>,
    ) -> Self {
        self.path_requests = Some(path_requests);
        self.path_source = Some(path_source);
        self
    }
}

fn status_json(status: rpc::RpcStatus) -> JsonValue {
    let mut value = JsonValue::Object(BTreeMap::new());
    status.inject(&mut value);
    value
}

fn accepted_transaction_events<S: RpcRuntime>(source: &S) -> Vec<JsonValue> {
    let Some(ledger) = source.current_ledger_for_simulation() else {
        return Vec::new();
    };
    let Ok(transactions) = ledger.tx_snapshot() else {
        return Vec::new();
    };

    transactions
        .into_iter()
        .map(|(transaction, meta)| {
            let mut meta_json = meta.get_json(protocol::JsonOptions::NONE);
            app::ledger_to_json::ledger_to_json_tx::insert_all_synthetic_in_json(
                &mut meta_json,
                ledger.header().seq,
                Some(ledger.header().close_time),
                transaction.as_ref(),
                &meta,
            );
            JsonValue::Object(BTreeMap::from([
                (
                    "type".to_owned(),
                    JsonValue::String("transaction".to_owned()),
                ),
                (
                    "transaction".to_owned(),
                    transaction.json(protocol::JsonOptions::NONE),
                ),
                ("meta".to_owned(), meta_json),
                (
                    "ledger_index".to_owned(),
                    JsonValue::Unsigned(u64::from(ledger.header().seq)),
                ),
                (
                    "ledger_hash".to_owned(),
                    JsonValue::String(ledger.header().hash.to_string()),
                ),
                ("validated".to_owned(), JsonValue::Bool(true)),
            ]))
        })
        .collect()
}

fn command_params(method: &str, params: &JsonValue) -> Result<JsonValue, rpc::RpcStatus> {
    let mut object = match params {
        JsonValue::Null => BTreeMap::new(),
        JsonValue::Object(object) => object.clone(),
        JsonValue::Array(array) if array.len() == 1 => {
            if let Some(JsonValue::Object(object)) = array.first() {
                object.clone()
            } else {
                return Err(rpc::RpcStatus::new(rpc::RpcErrorCode::InvalidParams));
            }
        }
        JsonValue::Array(array) if array.is_empty() => BTreeMap::new(),
        _ => return Err(rpc::RpcStatus::new(rpc::RpcErrorCode::InvalidParams)),
    };

    object
        .entry("command".to_owned())
        .or_insert_with(|| JsonValue::String(method.to_owned()));
    object
        .entry("method".to_owned())
        .or_insert_with(|| JsonValue::String(method.to_owned()));

    Ok(JsonValue::Object(object))
}

fn has_explicit_ledger(params: &JsonValue) -> bool {
    let JsonValue::Object(object) = params else {
        return false;
    };

    object.contains_key("ledger")
        || object.contains_key("ledger_hash")
        || object.contains_key("ledger_index")
}

fn path_find_not_wired() -> JsonValue {
    status_json(rpc::RpcStatus::with_message(
        rpc::RpcErrorCode::NotSupported,
        "path finding runtime is not yet wired through the Rust server runtime.",
    ))
}

fn path_find_subcommand(params: &JsonValue) -> Option<&str> {
    let JsonValue::Object(object) = params else {
        return None;
    };
    let JsonValue::String(subcommand) = object.get("subcommand")? else {
        return None;
    };
    Some(subcommand.as_str())
}

fn handle_path_find<S>(dispatcher: &BuiltinDispatcher<S>, request: RpcRequest<'_>) -> RpcReply
where
    S: LedgerClosedSource + RpcRuntime,
{
    if dispatcher.source.path_search_max() == 0 {
        return RpcReply::result(status_json(rpc::RpcStatus::new(
            rpc::RpcErrorCode::NotSupported,
        )));
    }

    let Some(subcommand) = path_find_subcommand(request.params) else {
        return RpcReply::result(status_json(rpc::RpcStatus::new(
            rpc::RpcErrorCode::InvalidParams,
        )));
    };

    if !dispatcher.source.network_synced() {
        return RpcReply::result(status_json(rpc::RpcStatus::new(
            rpc::RpcErrorCode::NoNetwork,
        )));
    }

    if request.session.is_none() {
        return RpcReply::result(status_json(rpc::RpcStatus::new(
            rpc::RpcErrorCode::NoEvents,
        )));
    }

    // rippled `doPathFind`: `create` sets `context.loadType =
    // kFeeHeavyBurdenRpc`.
    if subcommand == "create" {
        rpc::set_load_type(rpc::RpcLoadType::HeavyBurden);
    }

    let (Some(path_requests), Some(path_source)) = (
        dispatcher.path_requests.as_ref(),
        dispatcher.path_source.as_ref(),
    ) else {
        match subcommand {
            "status" | "close" => {
                return RpcReply::result(status_json(rpc::RpcStatus::new(
                    rpc::RpcErrorCode::NoPathRequest,
                )));
            }
            "create" => return RpcReply::result(path_find_not_wired()),
            _ => {
                return RpcReply::result(status_json(rpc::RpcStatus::new(
                    rpc::RpcErrorCode::InvalidParams,
                )));
            }
        }
    };

    let closed_ledger_index = dispatcher
        .source
        .closed_ledger()
        .map(|ledger| ledger.seq)
        .unwrap_or_default();

    RpcReply::result(rpc::do_path_find(
        request.params,
        request.metadata.api_version,
        &dispatcher.source,
        request.session,
        path_requests.as_ref(),
        path_source.as_ref(),
        closed_ledger_index,
    ))
}

fn handle_ripple_path_find<S>(
    dispatcher: &BuiltinDispatcher<S>,
    request: RpcRequest<'_>,
) -> RpcReply
where
    S: LedgerClosedSource + RpcRuntime,
{
    if dispatcher.source.path_search_max() == 0 {
        return RpcReply::result(status_json(rpc::RpcStatus::new(
            rpc::RpcErrorCode::NotSupported,
        )));
    }

    // rippled `doRipplePathFind`: `context.loadType = kFeeHeavyBurdenRpc`
    // after the `pathSearchMax` check.
    rpc::set_load_type(rpc::RpcLoadType::HeavyBurden);

    let (Some(path_requests), Some(path_source)) = (
        dispatcher.path_requests.as_ref(),
        dispatcher.path_source.as_ref(),
    ) else {
        return RpcReply::result(path_find_not_wired());
    };

    let ledger_index = dispatcher
        .source
        .closed_ledger()
        .map(|ledger| ledger.seq)
        .unwrap_or_default();

    RpcReply::result(rpc::do_ripple_path_find(
        request.params,
        request.metadata.api_version,
        &dispatcher.source,
        request.session,
        path_requests.as_ref(),
        path_source.as_ref(),
        ledger_index,
        has_explicit_ledger(request.params),
        request.metadata.role == RpcRole::Admin,
    ))
}

impl<S> RpcDispatcher for BuiltinDispatcher<S>
where
    S: FeeSource
        + AccountInfoSource
        + AccountLinesSource
        + AccountTxSource
        + LedgerClosedSource
        + LedgerCurrentSource
        + LedgerEntrySource
        + ManifestSource
        + RpcRuntime
        + ServerInfoSource
        + TxSource
        + TxHistorySource
        + LedgerSource
        + TransactionEntrySource
        + rpc::handlers::validators::ValidatorsSource
        + rpc::handlers::validator_list_sites::ValidatorListSitesSource
        + rpc::handlers::unl_list::UnlListSource
        + rpc::handlers::consensus_info::ConsensusInfoSource
        + rpc::handlers::ledger_header::LedgerHeaderSource
        + rpc::handlers::account_channels::AccountChannelsSource
        + rpc::handlers::account_currencies::AccountCurrenciesSource
        + rpc::handlers::account_offers::AccountOffersSource
        + rpc::handlers::deposit_authorized::DepositAuthorizedSource
        + rpc::handlers::gateway_balances::GatewayBalancesSource
        + rpc::handlers::no_ripple_check::NoRippleCheckSource
        + rpc::handlers::owner_info::OwnerInfoSource
        + rpc::handlers::account_nfts::AccountNFTsSource
        + rpc::handlers::account_objects_support::AccountObjectsView
        + rpc::handlers::book_changes::BookChangesSource
        + rpc::handlers::book_offers::BookOffersSource
        + rpc::handlers::get_counts::GetCountsSource
        + rpc::handlers::print::PrintSource
        + rpc::handlers::validator_info::ValidatorInfoSource
        + rpc::nft::nft_offers::NFTOffersSource
        + rpc::handlers::book_offers::BookOffersRuntime
        + rpc::handlers::ledger_data::LedgerDataSource
        + rpc::state::feature::FeatureSource
        + rpc::commands::fetch_info::FetchInfoSource
        + rpc::amm::amm_info::AmmInfoSource
        + rpc::handlers::vault_info::VaultInfoSource
        + rpc::handlers::get_aggregate_price::AggregatePriceSource
        + rpc::state::tx_reduce_relay::TxReduceRelaySource
        + rpc::BlackListSource
        + Send
        + Sync,
{
    fn dispatch(&self, request: RpcRequest<'_>) -> RpcReply {
        // rippled RPCHandler callMethod: an exception thrown by a handler is
        // logged and answered with rpcINTERNAL. Contain handler panics the
        // same way so one bad request cannot unwind the blocking RPC task.
        let method_for_log = request.method.to_owned();
        // Results produced here are only serialized (sonic-rs), so ledger
        // objects can be rendered straight to JSON text without trees.
        let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            protocol::json_writer::with_raw_rendering(|| -> RpcReply {
            tracing::debug!(target: "rpc", method = request.method, "RPC request received");
            let start = std::time::Instant::now();
            let method = request.method.to_owned();
            let params = match command_params(request.method, request.params) {
                Ok(params) => params,
                Err(status) => return RpcReply::result(status_json(status)),
            };

            let handler = match rpc::fill_handler(
                &params,
                request.metadata.role,
                request.metadata.api_version,
                &self.source,
            ) {
                Ok(handler) => handler,
                Err(status) => return RpcReply::result(status_json(status)),
            };

            let reply = match handler.name {
                "account_info" => RpcReply::result(rpc::do_account_info(
                    &AccountInfoRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "account_lines" => RpcReply::result(rpc::do_account_lines(
                    &AccountLinesRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "account_tx" => RpcReply::result(rpc::do_account_tx(
                    &params,
                    request.metadata.role,
                    request.metadata.api_version,
                    &self.source,
                )),
                "fee" => match rpc::do_fee_prerendered(&self.source) {
                    rpc::FeeResponse::Json(j) => RpcReply::result(j),
                    rpc::FeeResponse::PreRendered(p) => RpcReply::PreRendered(p),
                },
                "ledger" => RpcReply::result(rpc::do_ledger(
                    &params,
                    request.metadata.role,
                    request.metadata.api_version,
                    &self.source,
                )),
                "ledger_accept" => {
                    let context = rpc::RpcRequestContext {
                        params: &params,
                        env: &rpc::LedgerAcceptSource,
                        runtime: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        request_headers: std::collections::BTreeMap::new(),
                        unlimited: request.metadata.unlimited,
                        remote_ip: None,
                        load_type: rpc::RpcLoadType::Reference,
                    };
                    match rpc::do_ledger_accept(&context) {
                        Ok(value) => {
                            // Notify ledger stream subscribers about the closed ledger.
                            if let protocol::JsonValue::Object(ref obj) = value {
                                let seq = obj
                                    .get("ledger_current_index")
                                    .and_then(|v| {
                                        if let protocol::JsonValue::Unsigned(n) = v {
                                            Some(*n)
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or(0);
                                if seq > 0 {
                                    let closed_seq = seq.saturating_sub(1);
                                    let transaction_events = accepted_transaction_events(&self.source);
                                    let mut notification = std::collections::BTreeMap::new();
                                    notification.insert(
                                        "type".to_owned(),
                                        protocol::JsonValue::String("ledgerClosed".to_owned()),
                                    );
                                    notification.insert(
                                        "ledger_index".to_owned(),
                                        protocol::JsonValue::Unsigned(closed_seq),
                                    );
                                    notification.insert(
                                        "txn_count".to_owned(),
                                        protocol::JsonValue::Unsigned(transaction_events.len() as u64),
                                    );
                                    notification.insert(
                                        "validated_ledgers".to_owned(),
                                        protocol::JsonValue::String(format!("2-{}", closed_seq)),
                                    );
                                    self.subscriptions.publish_json(
                                        crate::StreamKind::Ledger,
                                        protocol::JsonValue::Object(notification),
                                    );

                                    // Transaction notifications are emitted centrally by
                                    // ApplicationRoot::on_published_ledger through the runtime's
                                    // shared subscription publisher. Do not re-publish here.
                                }
                            }
                            RpcReply::result(value)
                        }
                        Err(status) => RpcReply::result(status_json(status)),
                    }
                }
                "ledger_request" => {
                    let context = rpc::RpcRequestContext {
                        params: &params,
                        env: &rpc::LedgerRequestSource,
                        runtime: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        request_headers: std::collections::BTreeMap::new(),
                        unlimited: request.metadata.unlimited,
                        remote_ip: None,
                        load_type: rpc::RpcLoadType::Reference,
                    };
                    match rpc::do_ledger_request(&context) {
                        Ok(value) => RpcReply::result(value),
                        Err(status) => RpcReply::result(status_json(status)),
                    }
                }
                "ledger_closed" => RpcReply::result(rpc::do_ledger_closed(&self.source)),
                "ledger_current" => RpcReply::result(rpc::do_ledger_current(&self.source)),
                "ledger_entry" => RpcReply::result(rpc::do_ledger_entry(
                    &LedgerEntryRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "path_find" => handle_path_find(
                    self,
                    RpcRequest {
                        params: &params,
                        ..request
                    },
                ),
                "manifest" => RpcReply::result(rpc::do_manifest(&params, &self.source)),
                "ripple_path_find" => handle_ripple_path_find(
                    self,
                    RpcRequest {
                        params: &params,
                        ..request
                    },
                ),
                "ping" => {
                    let context = JsonContext {
                        params: &params,
                        env: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        // rippled doPing reports `unlimited` only through a
                        // WebSocket session's InfoSub consumer.
                        unlimited: request.metadata.is_websocket && request.metadata.unlimited,
                    };
                    RpcReply::result(rpc::do_ping(&context))
                }
                "server_definitions" => RpcReply::result(rpc::do_server_definitions(&params)),
                "server_info" => {
                    let context = JsonContext {
                        params: &params,
                        env: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        unlimited: request.metadata.unlimited,
                    };
                    match rpc::do_server_info_prerendered(&context) {
                        rpc::ServerInfoResponse::Json(j) => RpcReply::result(j),
                        rpc::ServerInfoResponse::PreRendered(p) => RpcReply::PreRendered(p),
                    }
                }
                "server_state" => {
                    let context = JsonContext {
                        params: &params,
                        env: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        unlimited: request.metadata.unlimited,
                    };
                    RpcReply::result(rpc::do_server_state(&context))
                }
                "submit" => {
                    let context = rpc::RpcRequestContext {
                        params: &params,
                        env: &rpc::SubmitSource,
                        runtime: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        request_headers: std::collections::BTreeMap::new(),
                        unlimited: request.metadata.unlimited,
                        remote_ip: None,
                        load_type: rpc::RpcLoadType::Reference,
                    };
                    match rpc::do_submit(&context) {
                        Ok(value) => RpcReply::result(value),
                        Err(status) => RpcReply::result(status_json(status)),
                    }
                }
                "submit_multisigned" => {
                    let context = rpc::RpcRequestContext {
                        params: &params,
                        env: &rpc::SubmitMultiSignedSource,
                        runtime: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        request_headers: std::collections::BTreeMap::new(),
                        unlimited: request.metadata.unlimited,
                        remote_ip: None,
                        load_type: rpc::RpcLoadType::Reference,
                    };
                    match rpc::do_submit_multisigned(&context) {
                        Ok(value) => RpcReply::result(value),
                        Err(status) => RpcReply::result(status_json(status)),
                    }
                }
                "tx" => RpcReply::result(rpc::do_tx(
                    &TxRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                    },
                    &self.source,
                )),
                "transaction_entry" => RpcReply::result(rpc::do_transaction_entry(
                    &TransactionEntryRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "subscribe" => handle_subscribe(RpcRequest {
                    params: &params,
                    ..request
                }),
                "unsubscribe" => handle_unsubscribe(RpcRequest {
                    params: &params,
                    ..request
                }),
                // Fully implemented handlers that just need wiring
                "random" => RpcReply::result(rpc::do_random()),
                "validators" => {
                    let context = JsonContext {
                        params: &params,
                        env: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        unlimited: request.metadata.unlimited,
                    };
                    RpcReply::result(rpc::do_validators(&context))
                }
                "validator_list_sites" => {
                    let context = JsonContext {
                        params: &params,
                        env: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        unlimited: request.metadata.unlimited,
                    };
                    RpcReply::result(rpc::do_validator_list_sites(&context))
                }
                "unl_list" => RpcReply::result(rpc::do_unl_list(&self.source)),
                "consensus_info" => {
                    let context = JsonContext {
                        params: &params,
                        env: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        unlimited: request.metadata.unlimited,
                    };
                    RpcReply::result(rpc::do_consensus_info(&context))
                }
                "ledger_header" => RpcReply::result(rpc::do_ledger_header(
                    &rpc::LedgerHeaderRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "account_channels" => RpcReply::result(rpc::do_account_channels(
                    &rpc::AccountChannelsRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "account_currencies" => RpcReply::result(rpc::do_account_currencies(
                    &rpc::AccountCurrenciesRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "account_offers" => RpcReply::result(rpc::do_account_offers(
                    &rpc::AccountOffersRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "deposit_authorized" => RpcReply::result(rpc::do_deposit_authorized(
                    &rpc::DepositAuthorizedRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "gateway_balances" => RpcReply::result(rpc::do_gateway_balances(
                    &rpc::GatewayBalancesRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "no_ripple_check" => RpcReply::result(rpc::do_no_ripple_check(
                    &rpc::NoRippleCheckRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "owner_info" => RpcReply::result(rpc::do_owner_info(&params, &self.source)),
                "account_nfts" => RpcReply::result(rpc::do_account_nfts(
                    &rpc::AccountNFTsRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "account_objects" => RpcReply::result(rpc::do_account_objects(
                    &rpc::AccountObjectsRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "book_changes" => RpcReply::result(rpc::do_book_changes(
                    &rpc::BookChangesRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "get_counts" => RpcReply::result(rpc::do_get_counts(&params, &self.source)),
                "print" => RpcReply::result(rpc::do_print(&params, &self.source)),
                "validator_info" => RpcReply::result(rpc::do_validator_info(&self.source)),
                "book_offers" => RpcReply::result(rpc::do_book_offers(
                    &rpc::BookOffersRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                    &self.source,
                )),
                "nft_buy_offers" => RpcReply::result(rpc::do_nft_buy_offers(
                    &rpc::NFTOffersRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "nft_sell_offers" => RpcReply::result(rpc::do_nft_sell_offers(
                    &rpc::NFTOffersRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "ledger_data" => match rpc::do_ledger_data(
                    &rpc::LedgerDataRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                ) {
                    rpc::LedgerDataResponse::Json(j) => RpcReply::Result(j),
                    rpc::LedgerDataResponse::PreRendered(p) => RpcReply::PreRendered(p),
                },
                "feature" => RpcReply::result(rpc::state::feature::do_feature(
                    &rpc::state::feature::FeatureRequest {
                        params: &params,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "fetch_info" => {
                    let context = JsonContext {
                        params: &params,
                        env: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        unlimited: request.metadata.unlimited,
                    };
                    RpcReply::result(rpc::do_fetch_info(&context))
                }
                "sign" => {
                    let context = rpc::RpcRequestContext {
                        params: &params,
                        env: &rpc::SignSource,
                        runtime: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        request_headers: std::collections::BTreeMap::new(),
                        unlimited: request.metadata.unlimited,
                        remote_ip: None,
                        load_type: rpc::RpcLoadType::Reference,
                    };
                    match rpc::do_sign(&context) {
                        Ok(value) => RpcReply::result(value),
                        Err(status) => RpcReply::result(status_json(status)),
                    }
                }
                "tx_history" => RpcReply::result(rpc::do_tx_history(
                    &TxHistoryRequest {
                        params: &params,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                    },
                    &self.source,
                )),
                "amm_info" => RpcReply::result(rpc::do_amm_info(
                    &rpc::AmmInfoRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "channel_verify" => RpcReply::result(rpc::do_channel_verify(&params)),
                "vault_info" => RpcReply::result(rpc::do_vault_info(
                    &rpc::VaultInfoRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "tx_reduce_relay" => RpcReply::result(rpc::state::tx_reduce_relay::do_tx_reduce_relay(
                    &self.source,
                )),
                "logrotate" => {
                    let context = rpc::RpcRequestContext {
                        params: &params,
                        env: &rpc::LogRotateSource,
                        runtime: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        request_headers: std::collections::BTreeMap::new(),
                        unlimited: request.metadata.unlimited,
                        remote_ip: None,
                        load_type: rpc::RpcLoadType::Reference,
                    };
                    match rpc::do_log_rotate(&context) {
                        Ok(value) => RpcReply::result(value),
                        Err(status) => RpcReply::result(status_json(status)),
                    }
                }
                "noripple_check" => RpcReply::result(rpc::do_no_ripple_check(
                    &rpc::NoRippleCheckRequest {
                        params: &params,
                        api_version: request.metadata.api_version,
                        role: request.metadata.role,
                    },
                    &self.source,
                )),
                "blacklist" => RpcReply::result(rpc::do_black_list(&params, &self.source)),
                "get_aggregate_price" => RpcReply::result(
                    rpc::handlers::get_aggregate_price::do_get_aggregate_price(&params, &self.source),
                ),
                "stop" => {
                    let context = rpc::RpcRequestContext {
                        params: &params,
                        env: &rpc::StopSource,
                        runtime: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        request_headers: std::collections::BTreeMap::new(),
                        unlimited: request.metadata.unlimited,
                        remote_ip: None,
                        load_type: rpc::RpcLoadType::Reference,
                    };
                    match rpc::do_stop(&context) {
                        Ok(v) => RpcReply::result(v),
                        Err(s) => RpcReply::result(status_json(s)),
                    }
                }
                // quaxar-only, admin-only (`Role::Admin` in the handler
                // table, so fill_handler and the transport refuse other
                // roles before this runs).
                "public_url" => match self.public_url.as_ref() {
                    Some(public_url) => match public_url.rpc(&params) {
                        Ok(value) => RpcReply::result(value),
                        Err(status) => RpcReply::result(status_json(status)),
                    },
                    None => RpcReply::result(status_json(rpc::RpcStatus::with_message(
                        rpc::RpcErrorCode::NotReady,
                        "the public URL service is not available",
                    ))),
                },
                "version" => {
                    // rippled VersionHandler -> setVersion: strings "1.0.0"
                    // for an unspecified (v1) request, numbers otherwise.
                    let mut result = JsonValue::Object(std::collections::BTreeMap::new());
                    protocol::set_version(
                        &mut result,
                        request.metadata.api_version,
                        protocol::beta_rpc_api(),
                    );
                    RpcReply::result(result)
                }
                "connect"
                | "peers"
                | "log_level"
                | "can_delete"
                | "export_snapshot"
                | "snapshot_status"
                | "ledger_cleaner"
                | "peer_reservations_list"
                | "peer_reservations_add"
                | "peer_reservations_del"
                | "sign_for"
                | "simulate"
                | "channel_authorize" => {
                    macro_rules! dispatch_ctx {
                        ($source:expr, $handler:expr) => {{
                            let context = rpc::RpcRequestContext {
                                params: &params,
                                env: &$source,
                                runtime: &self.source,
                                role: request.metadata.role,
                                api_version: request.metadata.api_version,
                                headers: JsonContextHeaders {
                                    user: &request.metadata.user,
                                    forwarded_for: &request.metadata.forwarded_for,
                                },
                                request_headers: std::collections::BTreeMap::new(),
                                unlimited: request.metadata.unlimited,
                                remote_ip: None,
                                load_type: rpc::RpcLoadType::Reference,
                            };
                            match $handler(&context) {
                                Ok(v) => RpcReply::result(v),
                                Err(s) => RpcReply::result(status_json(s)),
                            }
                        }};
                    }
                    match handler.name {
                        "connect" => dispatch_ctx!(rpc::ConnectSource, rpc::do_connect),
                        "peers" => dispatch_ctx!(rpc::PeersSource, rpc::do_peers),
                        "log_level" => dispatch_ctx!(rpc::LogLevelSource, rpc::do_log_level),
                        "can_delete" => dispatch_ctx!(rpc::CanDeleteSource, rpc::do_can_delete),
                        "export_snapshot" => {
                            dispatch_ctx!(rpc::ExportSnapshotSource, rpc::do_export_snapshot)
                        }
                        "snapshot_status" => {
                            dispatch_ctx!(rpc::SnapshotStatusSource, rpc::do_snapshot_status)
                        }
                        "ledger_cleaner" => {
                            dispatch_ctx!(rpc::LedgerCleanerSource, rpc::do_ledger_cleaner)
                        }
                        "peer_reservations_list" => dispatch_ctx!(
                            rpc::PeerReservationsListSource,
                            rpc::do_peer_reservations_list
                        ),
                        "peer_reservations_add" => dispatch_ctx!(
                            rpc::PeerReservationsAddSource,
                            rpc::do_peer_reservations_add
                        ),
                        "peer_reservations_del" => dispatch_ctx!(
                            rpc::PeerReservationsDelSource,
                            rpc::do_peer_reservations_del
                        ),
                        "sign_for" => dispatch_ctx!(rpc::SignForSource, rpc::do_sign_for),
                        "simulate" => dispatch_ctx!(rpc::SimulateSource, rpc::do_simulate),
                        "channel_authorize" => {
                            dispatch_ctx!(rpc::ChannelAuthorizeSource, rpc::do_channel_authorize)
                        }
                        _ => unreachable!(),
                    }
                }
                "wallet_propose" => {
                    let context = rpc::RpcRequestContext {
                        params: &params,
                        env: &rpc::WalletProposeSource,
                        runtime: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        request_headers: std::collections::BTreeMap::new(),
                        unlimited: request.metadata.unlimited,
                        remote_ip: None,
                        load_type: rpc::RpcLoadType::Reference,
                    };
                    match rpc::do_wallet_propose(&context) {
                        Ok(v) => RpcReply::result(v),
                        Err(s) => RpcReply::result(status_json(s)),
                    }
                }
                "validation_create" => {
                    let context = rpc::RpcRequestContext {
                        params: &params,
                        env: &rpc::ValidationCreateSource,
                        runtime: &self.source,
                        role: request.metadata.role,
                        api_version: request.metadata.api_version,
                        headers: JsonContextHeaders {
                            user: &request.metadata.user,
                            forwarded_for: &request.metadata.forwarded_for,
                        },
                        request_headers: std::collections::BTreeMap::new(),
                        unlimited: request.metadata.unlimited,
                        remote_ip: None,
                        load_type: rpc::RpcLoadType::Reference,
                    };
                    match rpc::do_validation_create(&context) {
                        Ok(v) => RpcReply::result(v),
                        Err(s) => RpcReply::result(status_json(s)),
                    }
                }
                _ => RpcReply::result(status_json(rpc::RpcStatus::new(
                    rpc::RpcErrorCode::UnknownCommand,
                ))),
            };
            let duration_ms = start.elapsed().as_millis() as u64;
            if duration_ms > 1000 {
                tracing::warn!(target: "rpc", method = %method, duration_ms, "Slow RPC request (>1s)");
            }
            tracing::debug!(target: "rpc", method = %method, duration_ms, "RPC request complete");
            reply
            })
        }));
        match reply {
            Ok(reply) => reply,
            Err(_) => {
                tracing::info!(target: "rpc", method = %method_for_log, "Caught throw: RPC handler panicked");
                rpc::state::request_load::mark_handler_exception();
                RpcReply::result(status_json(rpc::RpcStatus::new(rpc::RpcErrorCode::Internal)))
            }
        }
    }
}

fn handle_subscribe(request: RpcRequest<'_>) -> RpcReply {
    tracing::debug!(target: "server", method = "subscribe", "Subscribe request");
    let Some(session) = request.session else {
        return RpcReply::result(status_json(rpc::RpcStatus::with_message(
            rpc::RpcErrorCode::InvalidParams,
            "subscribe requires a websocket session.",
        )));
    };

    let JsonValue::Object(object) = request.params else {
        return RpcReply::result(status_json(rpc::RpcStatus::with_message(
            rpc::RpcErrorCode::InvalidParams,
            "subscribe parameters must be an object.",
        )));
    };

    let mut subscribed = Vec::new();
    if let Some(JsonValue::Array(streams)) = object.get("streams") {
        for stream in streams {
            let JsonValue::String(name) = stream else {
                return RpcReply::result(status_json(rpc::RpcStatus::with_message(
                    rpc::RpcErrorCode::InvalidParams,
                    "stream names must be strings.",
                )));
            };

            if let Some(kind) = StreamKind::from_name(name) {
                if matches!(kind, StreamKind::Server | StreamKind::PeerStatus)
                    && request.metadata.role != RpcRole::Admin
                {
                    return RpcReply::result(status_json(rpc::RpcStatus::new(
                        rpc::RpcErrorCode::NoPermission,
                    )));
                }
                session.subscribe_stream(kind);
                subscribed.push(JsonValue::String(name.clone()));
            } else {
                return RpcReply::result(status_json(rpc::RpcStatus::with_message(
                    rpc::RpcErrorCode::InvalidParams,
                    format!("Unknown stream '{}'.", name),
                )));
            }
        }
    }

    if let Some(value) = object.get("mpt_issuances") {
        let Some(ids) = parse_mpt_issuance_ids(value) else {
            return RpcReply::result(status_json(rpc::RpcStatus::new(
                rpc::RpcErrorCode::InvalidParams,
            )));
        };
        // Counted per connection and capped like rippled's account branches:
        // an atomic check-and-reserve of the net-new issuances.
        if !session.try_subscribe_mpts(&ids, crate::subscriptions::MAX_SUBSCRIPTIONS_PER_CONNECTION)
        {
            return RpcReply::result(status_json(rpc::RpcStatus::with_message(
                rpc::RpcErrorCode::InvalidParams,
                "Too many subscriptions for this connection.",
            )));
        }
        tracing::debug!(target: "server", mpts = ids.len(), "doSubscribe: mpts");
    }

    RpcReply::result(JsonValue::Object(BTreeMap::from([(
        "status".to_owned(),
        JsonValue::String("subscribed".to_owned()),
    )])))
    .with_meta("streams", JsonValue::Array(subscribed))
}

/// rippled `doSubscribe`/`doUnsubscribe` validation of `mpt_issuances` plus
/// `RPC::parseMPTIssuanceIDs`: the value must be an array of hex MPT issuance
/// ids; any non-string or unparsable entry, or an empty result, is rejected.
fn parse_mpt_issuance_ids(value: &JsonValue) -> Option<std::collections::HashSet<protocol::MPTID>> {
    let JsonValue::Array(entries) = value else {
        return None;
    };
    let mut ids = std::collections::HashSet::new();
    for entry in entries {
        let JsonValue::String(text) = entry else {
            return None;
        };
        ids.insert(protocol::MPTID::from_hex(text).ok()?);
    }
    (!ids.is_empty()).then_some(ids)
}

fn handle_unsubscribe(request: RpcRequest<'_>) -> RpcReply {
    tracing::debug!(target: "server", method = "unsubscribe", "Unsubscribe request");
    let Some(session) = request.session else {
        return RpcReply::result(status_json(rpc::RpcStatus::with_message(
            rpc::RpcErrorCode::InvalidParams,
            "unsubscribe requires a websocket session.",
        )));
    };

    let JsonValue::Object(object) = request.params else {
        return RpcReply::result(status_json(rpc::RpcStatus::with_message(
            rpc::RpcErrorCode::InvalidParams,
            "unsubscribe parameters must be an object.",
        )));
    };

    if let Some(JsonValue::Array(streams)) = object.get("streams") {
        for stream in streams {
            let JsonValue::String(name) = stream else {
                return RpcReply::result(status_json(rpc::RpcStatus::with_message(
                    rpc::RpcErrorCode::InvalidParams,
                    "stream names must be strings.",
                )));
            };

            let Some(kind) = StreamKind::from_name(name) else {
                return RpcReply::result(status_json(rpc::RpcStatus::with_message(
                    rpc::RpcErrorCode::InvalidParams,
                    format!("Unknown stream '{}'.", name),
                )));
            };
            session.unsubscribe_stream(kind);
        }
    }

    if let Some(value) = object.get("mpt_issuances") {
        let Some(ids) = parse_mpt_issuance_ids(value) else {
            return RpcReply::result(status_json(rpc::RpcStatus::new(
                rpc::RpcErrorCode::InvalidParams,
            )));
        };
        session.unsubscribe_mpts(&ids);
        tracing::debug!(target: "server", mpts = ids.len(), "doUnsubscribe: mpts");
    }

    RpcReply::result(JsonValue::Object(BTreeMap::from([(
        "status".to_owned(),
        JsonValue::String("unsubscribed".to_owned()),
    )])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ledger::{Ledger, TxsRawView};
    use protocol::{STAmount, STTx, Serializer, Ter, TxMeta, TxType, get_field_by_symbol};

    struct SnapshotRuntime(Arc<Ledger>);

    impl RpcRuntime for SnapshotRuntime {
        fn current_ledger_for_simulation(&self) -> Option<Arc<Ledger>> {
            Some(Arc::clone(&self.0))
        }
    }

    #[test]
    fn accepted_transaction_events_publish_canonical_metadata_and_delivered_amount() {
        let source = protocol::AccountID::from_array([0x11; 20]);
        let destination = protocol::AccountID::from_array([0x22; 20]);
        let tx = Arc::new(STTx::new(TxType::PAYMENT, |object| {
            object.set_account_id(get_field_by_symbol("sfAccount"), source);
            object.set_account_id(get_field_by_symbol("sfDestination"), destination);
            object.set_field_amount(
                get_field_by_symbol("sfAmount"),
                STAmount::new_native(1_000, false),
            );
            object.set_field_amount(
                get_field_by_symbol("sfFee"),
                STAmount::new_native(10, false),
            );
            object.set_field_u32(get_field_by_symbol("sfSequence"), 1);
        }));

        let mut meta = TxMeta::new(tx.get_transaction_id(), 500);
        meta.set_delivered_amount(Some(STAmount::new_native(800, false)));
        let mut raw_meta = Serializer::default();
        meta.add_raw(&mut raw_meta, Ter::TES_SUCCESS, 0);

        let mut ledger = Ledger::from_ledger_seq_and_close_time(500, 500_000_000, false);
        ledger
            .raw_tx_insert(
                tx.get_transaction_id(),
                Arc::new(Serializer::from_bytes(tx.get_serializer().data())),
                Some(Arc::new(raw_meta)),
            )
            .expect("accepted transaction should insert");

        let events = accepted_transaction_events(&SnapshotRuntime(Arc::new(ledger)));
        assert_eq!(events.len(), 1);
        let JsonValue::Object(event) = &events[0] else {
            panic!("transaction subscription event should be an object");
        };
        assert_eq!(
            event.get("type"),
            Some(&JsonValue::String("transaction".to_owned()))
        );
        assert_eq!(event.get("validated"), Some(&JsonValue::Bool(true)));
        let JsonValue::Object(meta) = event.get("meta").expect("event metadata") else {
            panic!("event metadata should be an object");
        };
        assert_eq!(meta.get("DeliveredAmount"), meta.get("delivered_amount"));
        assert_eq!(
            meta.get("DeliveredAmount"),
            Some(&JsonValue::String("800".to_owned()))
        );
    }

    #[test]
    fn accepted_transaction_events_publish_all_synthetic_metadata_fields() {
        let issuer = protocol::AccountID::from_array([0x33; 20]);
        let sequence = 7;
        let tx = Arc::new(STTx::new(TxType::MPTOKEN_ISSUANCE_CREATE, |object| {
            object.set_account_id(get_field_by_symbol("sfAccount"), issuer);
            object.set_field_amount(
                get_field_by_symbol("sfFee"),
                STAmount::new_native(10, false),
            );
            object.set_field_u32(get_field_by_symbol("sfSequence"), sequence);
        }));
        let issuance_id = protocol::make_mpt_id(sequence, issuer);

        let mut new_fields = protocol::STObject::new(get_field_by_symbol("sfNewFields"));
        new_fields.set_field_u32(get_field_by_symbol("sfSequence"), sequence);
        new_fields.set_account_id(get_field_by_symbol("sfIssuer"), issuer);

        let mut created = protocol::STObject::new(get_field_by_symbol("sfCreatedNode"));
        created.set_field_h256(
            get_field_by_symbol("sfLedgerIndex"),
            basics::base_uint::Uint256::from_array([0x55; 32]),
        );
        created.set_field_u16(
            get_field_by_symbol("sfLedgerEntryType"),
            protocol::LedgerEntryType::MPTokenIssuance.code(),
        );
        created.set_field_object(get_field_by_symbol("sfNewFields"), new_fields);

        let mut affected = protocol::STArray::new(get_field_by_symbol("sfAffectedNodes"));
        affected.push_back(created);
        let mut meta_object = protocol::STObject::new(get_field_by_symbol("sfTransactionMetaData"));
        meta_object.set_field_u8(get_field_by_symbol("sfTransactionResult"), 0);
        meta_object.set_field_u32(get_field_by_symbol("sfTransactionIndex"), 3);
        meta_object.set_field_array(get_field_by_symbol("sfAffectedNodes"), affected);
        let mut meta = TxMeta::from_stobject(tx.get_transaction_id(), 500, meta_object);
        let mut raw_meta = Serializer::default();
        meta.add_raw(&mut raw_meta, Ter::TES_SUCCESS, 0);

        let mut ledger = Ledger::from_ledger_seq_and_close_time(500, 500_000_000, false);
        ledger
            .raw_tx_insert(
                tx.get_transaction_id(),
                Arc::new(Serializer::from_bytes(tx.get_serializer().data())),
                Some(Arc::new(raw_meta)),
            )
            .expect("accepted transaction should insert");

        let events = accepted_transaction_events(&SnapshotRuntime(Arc::new(ledger)));
        let JsonValue::Object(event) = &events[0] else {
            panic!("transaction subscription event should be an object");
        };
        let JsonValue::Object(meta) = event.get("meta").expect("event metadata") else {
            panic!("event metadata should be an object");
        };
        assert_eq!(
            meta.get("mpt_issuance_id"),
            Some(&JsonValue::String(issuance_id.to_string()))
        );
    }
}
