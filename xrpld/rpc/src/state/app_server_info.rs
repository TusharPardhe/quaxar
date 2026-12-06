//! Narrow app-backed `server_info` / `server_state` source above the landed
//! `ApplicationRoot` owner shell.

use std::collections::BTreeMap;
use std::sync::Arc;

use overlay::Overlay;

use basics::{
    base_uint::{Uint160, Uint256},
    chrono::NetClockTimePoint,
    hardened_hash::HardenedHashBuilder,
    number::NumberParts as RuntimeNumber,
    sha_map_hash::SHAMapHash,
    tagged_cache::MonotonicClock,
};
use nodestore::{FetchType, NodeObjectType as NodeStoreObjectType};
use protocol::{
    AccountID, JsonOptions, JsonValue, Keylet, LedgerEntryType, NodePublicKey, STLedgerEntry,
    Serializer, StBase, TxSearched, account_keylet, feature_clawback, feature_token_escrow,
    owner_dir_keylet, page_keylet, signers_keylet, unchecked_keylet,
};
use shamap::family::{
    NullFullBelowCache, NullMissingNodeReporter, SHAMapFamily, SHAMapNodeFetcher,
};
use shamap::node_object::NodeObject as SHAMapNodeObject;
use shamap::storage::NodeObjectType as SHAMapNodeObjectType;
use shamap::traversal::TraversalError;
use shamap::tree_node_cache::TreeNodeCache;
use time::Duration;

use crate::handlers::FeeSource;
use crate::handlers::LedgerClosed;
use crate::handlers::LedgerClosedSource;
use crate::handlers::LedgerCurrentSource;
use crate::handlers::TransactionEntrySource;
use crate::handlers::TxHistorySource;
use crate::handlers::TxSource;
use crate::handlers::account_info::{AccountInfoSource, AccountQueueTransaction};
use crate::handlers::account_lines::AccountLinesSource;
use crate::handlers::account_tx::{
    AccountTxBinaryRow, AccountTxLedgerRange, AccountTxMarker, AccountTxPage, AccountTxQuery,
    AccountTxSource,
};
use crate::handlers::ledger_entry::LedgerEntrySource;
use crate::handlers::manifest::ManifestSource;
use crate::handlers::{LedgerLookupLedger, LedgerLookupSource};
use crate::state::RpcRuntime;
use crate::state::ServerInfoSource;
use crate::state::app_server_info_counters::append_counters_fields;
use crate::state::app_server_info_fee::append_load_factor_fields;
use crate::state::app_server_info_ledger::append_ledger_fields;
use crate::state::app_server_info_load::append_load_fields;
use crate::state::app_server_info_meta::append_runtime_metadata;
use crate::state::app_server_info_ports::append_ports_field;
use crate::state::app_server_info_source::AppServerInfoView;
use crate::state::app_server_info_state_accounting::append_state_accounting_fields;
use crate::state::app_server_info_status::append_status_snapshot_fields;
use crate::state::app_server_info_time::append_time_field;
use crate::state::app_server_info_validator::append_validator_fields;
use crate::state::app_server_info_warnings::build_server_info_warnings;
use crate::state::{TxHistoryRow, TxLookupError, TxLookupOutcome, TxRecord};
use crate::status::Status;
use app::paths::PathFindTuning;
use app::paths::PathFinderRequest;
use app::paths::PathFinderSource;
use app::{ApplicationRoot, JobType, NetworkOpsOperatingMode};
use ledger::LedgerMasterCaughtUp;

#[derive(Clone)]
pub struct ApplicationServerInfo<V> {
    view: V,
}

type RpcStateFamily = SHAMapFamily<
    MonotonicClock,
    HardenedHashBuilder,
    NullFullBelowCache,
    RpcStateNodeStoreFetcher,
    NullMissingNodeReporter,
>;

impl<V> ApplicationServerInfo<V> {
    pub const fn new(view: V) -> Self {
        Self { view }
    }
}

fn fee_json_from_report(report: tx::QueueTxQRpcReport) -> JsonValue {
    let mut result = BTreeMap::from([
        (
            "current_ledger_size".to_owned(),
            JsonValue::String(report.current_ledger_size),
        ),
        (
            "current_queue_size".to_owned(),
            JsonValue::String(report.current_queue_size),
        ),
        (
            "drops".to_owned(),
            JsonValue::Object(BTreeMap::from([
                (
                    "base_fee".to_owned(),
                    JsonValue::String(report.drops.base_fee),
                ),
                (
                    "median_fee".to_owned(),
                    JsonValue::String(report.drops.median_fee),
                ),
                (
                    "minimum_fee".to_owned(),
                    JsonValue::String(report.drops.minimum_fee),
                ),
                (
                    "open_ledger_fee".to_owned(),
                    JsonValue::String(report.drops.open_ledger_fee),
                ),
            ])),
        ),
        (
            "expected_ledger_size".to_owned(),
            JsonValue::String(report.expected_ledger_size),
        ),
        (
            "ledger_current_index".to_owned(),
            JsonValue::Unsigned(u64::from(report.ledger_current_index)),
        ),
        (
            "levels".to_owned(),
            JsonValue::Object(BTreeMap::from([
                (
                    "median_level".to_owned(),
                    JsonValue::String(report.levels.median_level),
                ),
                (
                    "minimum_level".to_owned(),
                    JsonValue::String(report.levels.minimum_level),
                ),
                (
                    "open_ledger_level".to_owned(),
                    JsonValue::String(report.levels.open_ledger_level),
                ),
                (
                    "reference_level".to_owned(),
                    JsonValue::String(report.levels.reference_level),
                ),
            ])),
        ),
    ]);

    if let Some(size) = report.max_queue_size {
        result.insert("max_queue_size".to_owned(), JsonValue::String(size));
    }

    JsonValue::Object(result)
}

impl<V: AppServerInfoView> ServerInfoSource for ApplicationServerInfo<V> {
    fn get_server_info(&self, human: bool, admin: bool, counters: bool) -> JsonValue {
        let mut info = BTreeMap::new();
        let mut status_snapshot = self.view.status_snapshot();

        // Derive complete_ledgers from the validated/closed ledger when the
        // status-rpc-state hasn't been populated yet (e.g. standalone or early
        // startup).
        if status_snapshot.complete_ledgers.is_none() {
            if let Some(ledger) = self
                .view
                .validated_ledger()
                .or_else(|| self.view.closed_ledger())
            {
                let seq = ledger.header().seq;
                if seq > 0 {
                    status_snapshot.complete_ledgers = Some(format!("{}-{}", seq, seq));
                } else {
                    status_snapshot.complete_ledgers = Some("empty".to_owned());
                }
            }
        }

        append_runtime_metadata(&mut info, &status_snapshot, human, admin);
        append_time_field(&mut info, &self.view);
        append_validator_fields(&mut info, &self.view, human, admin);

        let warnings = build_server_info_warnings(&self.view, admin);
        if !warnings.is_empty() {
            info.insert("warnings".to_owned(), JsonValue::Array(warnings));
        }

        info.insert(
            "server_state".to_owned(),
            JsonValue::String(
                self.view
                    .network_ops_operating_mode_string(admin)
                    .to_owned(),
            ),
        );

        if self.view.need_network_ledger() {
            info.insert(
                "network_ledger".to_owned(),
                JsonValue::String("waiting".to_owned()),
            );
        }

        if self.view.amendment_blocked() {
            info.insert("amendment_blocked".to_owned(), JsonValue::Bool(true));
        }

        append_status_snapshot_fields(&mut info, &self.view, &status_snapshot, human);
        append_ledger_fields(&mut info, &self.view, human);
        append_load_fields(&mut info, &self.view, admin);
        append_counters_fields(&mut info, &self.view, counters);
        append_state_accounting_fields(&mut info, &self.view);
        append_load_factor_fields(&mut info, &status_snapshot, &self.view, human, admin);
        append_ports_field(&mut info, &self.view, admin);

        if let Some((public_key, _)) = self.view.node_identity() {
            info.insert(
                "pubkey_node".to_owned(),
                JsonValue::String(public_key.to_node_public_base58()),
            );
        }

        // Pruned (fjall) store health, when that path is active, so operators
        // see the retained floor and a verify failure (design Case 11) directly
        // in server_info rather than only via get_counts. Quaxar-only (rippled
        // has no such key), so it is reported to admin callers only.
        if let Some(metrics) = admin
            .then(|| self.view.app())
            .flatten()
            .and_then(|app| app.shamap_store_service())
            .and_then(|service| service.component().pruned_metrics())
        {
            let mut pruned = BTreeMap::new();
            if let Some(claimed) = metrics.claimed_seq {
                pruned.insert(
                    "claimed_seq".to_owned(),
                    JsonValue::Unsigned(u64::from(claimed)),
                );
            }
            pruned.insert(
                "pruned_to".to_owned(),
                JsonValue::Unsigned(u64::from(metrics.pruned_to)),
            );
            pruned.insert(
                "retained_floor".to_owned(),
                JsonValue::Unsigned(u64::from(metrics.retained_floor)),
            );
            pruned.insert(
                "verify_last_ok".to_owned(),
                JsonValue::Bool(metrics.verify_last_ok),
            );
            info.insert("pruned_store".to_owned(), JsonValue::Object(pruned));
        }

        JsonValue::Object(info)
    }
}

impl<V: AppServerInfoView> FeeSource for ApplicationServerInfo<V> {
    /// rippled `doFee` -> `TxQ::doRPC`: the queue and open ledger now. The
    /// published snapshot is only refreshed at each close, so its
    /// `current_ledger_size` and fee levels lagged the open ledger.
    fn fee_json(&self) -> JsonValue {
        self.view
            .live_queue_report()
            .or_else(|| self.view.status_snapshot().queue_report)
            .map(fee_json_from_report)
            .unwrap_or(JsonValue::Null)
    }

    fn network_synced(&self) -> bool {
        RpcRuntime::network_synced(self)
    }
}

impl<V: AppServerInfoView> LedgerCurrentSource for ApplicationServerInfo<V> {
    fn current_ledger_index(&self) -> u32 {
        self.view
            .status_snapshot()
            .current_ledger_index
            .unwrap_or_default()
    }
}

impl<V: AppServerInfoView> LedgerClosedSource for ApplicationServerInfo<V> {
    fn closed_ledger(&self) -> Option<LedgerClosed> {
        self.view.closed_ledger().map(|ledger| LedgerClosed {
            seq: ledger.header().seq,
            hash: *ledger.header().hash.as_uint256(),
        })
    }
}

impl<V: AppServerInfoView> RpcRuntime for ApplicationServerInfo<V> {
    fn app(&self) -> Option<&ApplicationRoot> {
        self.view.app()
    }

    fn current_ledger_for_simulation(&self) -> Option<std::sync::Arc<ledger::Ledger>> {
        self.view
            .closed_ledger()
            .or_else(|| self.view.validated_ledger())
    }

    fn peers_get(&self) -> JsonValue {
        match self.view.app() {
            Some(app) => crate::handlers::peers::application_peers_json(app),
            None => crate::handlers::peers::peers_response(
                Vec::new(),
                JsonValue::Object(std::collections::BTreeMap::new()),
            ),
        }
    }

    fn network_ops_runtime(&self) -> Option<std::sync::Arc<app::AppNetworkOpsRuntime>> {
        self.view.network_ops_runtime()
    }

    fn job_queue(&self) -> Option<app::JobQueue> {
        Some(self.view.job_queue())
    }

    /// rippled `getJobCountGE(JtClient)`, plus RPC requests waiting for a
    /// handler lane (they are `JtClient` coroutine jobs in rippled).
    fn client_job_count(&self) -> u32 {
        crate::state::request_load::client_job_count_with_waiting_rpc(
            self.view.job_queue().job_count_ge(JobType::JtClient),
        )
    }

    fn has_current_ledger(&self) -> bool {
        self.view.status_snapshot().current_ledger_index.is_some()
            || self.view.validated_ledger().is_some()
            || self.view.closed_ledger().is_some()
    }

    fn has_closed_ledger(&self) -> bool {
        self.view.closed_ledger().is_some()
    }

    fn network_synced(&self) -> bool {
        if self.view.need_network_ledger() {
            return false;
        }

        if self.view.standalone() {
            return true;
        }

        // Syncing, Tracking, and Full all satisfy the condition. Use the
        // underlying operating mode, not the admin-only presentation overlay.
        self.view.network_ops_operating_mode() >= NetworkOpsOperatingMode::Syncing
    }

    fn validated_ledger_age(&self) -> std::time::Duration {
        self.view.validated_ledger_age()
    }

    fn path_search_max(&self) -> u32 {
        self.view.path_search_max()
    }

    fn path_search_old(&self) -> u32 {
        self.view.path_search_old()
    }

    fn path_search(&self) -> u32 {
        self.view.path_search()
    }

    fn path_search_fast(&self) -> u32 {
        self.view.path_search_fast()
    }

    fn current_ledger_index(&self) -> Option<u32> {
        self.view.status_snapshot().current_ledger_index
    }

    fn standalone(&self) -> bool {
        self.view.standalone()
    }

    fn ledger_accept(&self) -> Status {
        if !self.view.standalone() {
            return Status::new(crate::status::RpcErrorCode::NotStandalone);
        }

        self.view
            .accept_standalone_ledger()
            .map(|_| Status::OK)
            .unwrap_or_else(|_| Status::new(crate::status::RpcErrorCode::Internal))
    }

    fn ledger_request(&self, seq: u32) -> Status {
        self.app().map_or_else(
            || Status::new(crate::status::RpcErrorCode::NotImplemented),
            |app| <ApplicationRoot as RpcRuntime>::ledger_request(app, seq),
        )
    }

    fn ledger_request_by_hash(&self, hash: Uint256) -> Status {
        self.app().map_or_else(
            || Status::new(crate::status::RpcErrorCode::NotImplemented),
            |app| <ApplicationRoot as RpcRuntime>::ledger_request_by_hash(app, hash),
        )
    }

    fn export_snapshot(&self, output_path: &str) -> Result<protocol::JsonValue, String> {
        self.app().map_or_else(
            || Err("Application not available".to_owned()),
            |app| <ApplicationRoot as RpcRuntime>::export_snapshot(app, output_path),
        )
    }

    fn snapshot_status(&self) -> protocol::JsonValue {
        self.app().map_or_else(
            || protocol::json!({ "status": "success", "state": "unavailable" }),
            <ApplicationRoot as RpcRuntime>::snapshot_status,
        )
    }

    fn log_level_set(&self, partition: String, level: String) -> crate::status::Status {
        self.app().map_or_else(
            || crate::status::Status::new(crate::status::RpcErrorCode::NotImplemented),
            |app| <ApplicationRoot as RpcRuntime>::log_level_set(app, partition, level),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ApplicationServerInfo, RpcRuntime, book_page_owner_funds_limit, book_page_owner_pays,
        funded_taker_pays,
    };
    use app::{ApplicationRoot, ApplicationRootOptions};
    use ledger::Ledger;
    use protocol::{
        AccountID, Issue, ST_AMOUNT_MAX_NATIVE_NETWORK, STAmount, currency_from_string, sf_generic,
    };
    use rpc::state::app_server_info_source::OwnedApplicationServerInfo;
    use rpc::status::RpcErrorCode;
    use std::sync::Arc;

    /// rippled #8213 (OfferMPT_test): with the smallest transfer fee (rate
    /// 1.00001), a maker holding 3 MPT with two 1-MPT offers pays 2 for the
    /// first, leaving 1, which funds none of the second. Rounding to nearest
    /// charged 1 and reported the second offer as fully funded.
    #[test]
    fn book_page_rounds_the_mpt_owner_cost_up() {
        let issue =
            protocol::MPTIssue::new(protocol::make_mpt_id(1, AccountID::from_array([0x33; 20])));
        let mpt = |value: i64| {
            protocol::to_st_amount_with_asset(
                protocol::MPTAmount::from_value(value),
                protocol::Asset::MPTIssue(issue),
            )
        };
        let rate = protocol::Rate {
            value: 1_000_010_000,
        };

        let owner_pays = book_page_owner_pays(&mpt(3), &mpt(1), rate);
        assert_eq!(owner_pays, mpt(2));
        let remaining = mpt(3) - owner_pays;
        assert_eq!(book_page_owner_funds_limit(&remaining, rate), mpt(0));
        // A balance past ~1.8e17 stays representable (rippled #7334).
        assert_eq!(
            book_page_owner_funds_limit(&mpt(i64::MAX), rate),
            mpt(9_223_279_804_056_735_239)
        );

        // Never more than the owner holds, and parity is the funded amount.
        assert_eq!(book_page_owner_pays(&mpt(1), &mpt(1), rate), mpt(1));
        assert_eq!(
            book_page_owner_pays(&mpt(3), &mpt(1), protocol::PARITY_RATE),
            mpt(1)
        );
    }

    /// IOU owners keep `multiply`'s round-to-nearest.
    #[test]
    fn book_page_iou_owner_cost_is_multiplied() {
        let issue = Issue::new(
            currency_from_string("USD"),
            AccountID::from_array([0x22; 20]),
        );
        let iou = |value: u64| STAmount::new_with_asset(sf_generic(), issue, value, 0, false);
        let rate = protocol::Rate {
            value: 1_000_010_000,
        };
        assert_eq!(
            book_page_owner_pays(&iou(3), &iou(1), rate),
            protocol::multiply_rate(&iou(1), rate)
        );
    }

    #[test]
    fn funded_book_taker_pays_clamps_before_native_overflow() {
        let issue = Issue::new(
            currency_from_string("USD"),
            AccountID::from_array([0x22; 20]),
        );
        let taker_pays = STAmount::new_native(ST_AMOUNT_MAX_NATIVE_NETWORK, false);
        let owner_funds =
            STAmount::new_with_asset(sf_generic(), issue, 9_999_999_999_999_994, -15, false);
        let rate = STAmount::new_with_asset(
            sf_generic(),
            protocol::no_issue(),
            1_000_000_000_000_001,
            2,
            false,
        );

        assert_eq!(
            funded_taker_pays(&taker_pays, &owner_funds, &rate),
            taker_pays
        );
    }

    #[test]
    fn owned_application_server_info_ledger_request_uses_live_runtime_path() {
        let app = ApplicationRoot::with_options(ApplicationRootOptions::default())
            .expect("app should build");
        let source =
            ApplicationServerInfo::new(OwnedApplicationServerInfo::from_application_root(&app));

        // rippled getOrAcquireLedger: a sequence needs a fresh validated
        // ledger to resolve its hash.
        let status = source.ledger_request(1);
        assert_eq!(status.error_code(), Some(RpcErrorCode::NotSynced));

        // By hash it goes straight to InboundLedgers::acquire, which never
        // blocks; with no registry/coordinator it reports "acquiring".
        let hash_status = source.ledger_request_by_hash(basics::base_uint::Uint256::zero());
        assert_eq!(hash_status.error_code(), Some(RpcErrorCode::NotReady));
    }

    #[test]
    fn owned_application_server_info_network_synced_mode_gate_without_caught_up_ledgers() {
        let app = ApplicationRoot::with_options(ApplicationRootOptions::default())
            .expect("app should build");

        let close_time = app.current_close_time_seconds();
        let ledger = std::sync::Arc::new(ledger::Ledger::from_ledger_seq_and_close_time(
            512,
            close_time.saturating_sub(1),
            false,
        ));
        app.on_validated_ledger(ledger);

        app.set_network_ops_operating_mode(app::NetworkOpsOperatingMode::Full);
        app.set_need_network_ledger(false);
        let source =
            ApplicationServerInfo::new(OwnedApplicationServerInfo::from_application_root(&app));

        assert!(source.network_synced());
    }

    #[test]
    fn owned_application_server_info_network_synced_rejects_need_network_ledger_even_in_full() {
        let app = ApplicationRoot::with_options(ApplicationRootOptions::default())
            .expect("app should build");
        let close_time = app.current_close_time_seconds();
        let ledger = Arc::new(Ledger::from_ledger_seq_and_close_time(
            512,
            close_time.saturating_sub(1),
            false,
        ));

        app.on_published_ledger(Arc::clone(&ledger));
        let _ = app.on_validated_ledger(Arc::clone(&ledger));
        app.set_network_ops_operating_mode(app::NetworkOpsOperatingMode::Full);
        app.set_need_network_ledger(true);

        let source =
            ApplicationServerInfo::new(OwnedApplicationServerInfo::from_application_root(&app));
        assert!(!source.network_synced());
    }

    #[test]
    fn owned_application_server_info_network_synced_accepts_tracking_when_caught_up() {
        let app = ApplicationRoot::with_options(ApplicationRootOptions::default())
            .expect("app should build");
        let close_time = app.current_close_time_seconds();
        let ledger = Arc::new(Ledger::from_ledger_seq_and_close_time(
            1024,
            close_time.saturating_sub(1),
            false,
        ));

        app.on_published_ledger(Arc::clone(&ledger));
        let _ = app.on_validated_ledger(Arc::clone(&ledger));
        app.set_need_network_ledger(false);
        app.set_network_ops_operating_mode(app::NetworkOpsOperatingMode::Tracking);

        let source =
            ApplicationServerInfo::new(OwnedApplicationServerInfo::from_application_root(&app));
        assert!(source.network_synced());
    }

    #[test]
    fn amm_info_current_ledger_uses_parent_ledger_close_time() {
        use rpc::amm::amm_info::AmmInfoSource;
        use rpc::ledger_lookup::LedgerLookupSource;

        let app = ApplicationRoot::with_options(ApplicationRootOptions::default())
            .expect("app should build");
        let parent_close_time = 840_000_123;
        let ledger = Arc::new(Ledger::from_ledger_seq_and_close_time(
            2048,
            parent_close_time + 100,
            false,
        ));
        let _ = app.on_validated_ledger(ledger);
        let _ = app.open_ledger().modify(|open| {
            open.ledger_current_index = 2049;
            open.parent_close_time = parent_close_time;
            open.close_time_resolution = 10;
            true
        });
        let source =
            ApplicationServerInfo::new(OwnedApplicationServerInfo::from_application_root(&app));
        let current = source
            .get_current_ledger()
            .expect("current ledger lookup should use the validated parent");

        assert!(current.open);
        assert_eq!(source.parent_close_time(&current), parent_close_time);
    }
}

impl<V: AppServerInfoView> PathFinderSource for ApplicationServerInfo<V> {
    fn path_find_tuning(&self) -> PathFindTuning {
        PathFindTuning {
            old: self.view.path_search_old(),
            search: self.view.path_search(),
            fast: self.view.path_search_fast(),
            max: self.view.path_search_max(),
        }
    }

    fn find_paths(
        &self,
        request: &PathFinderRequest,
        params: &JsonValue,
        _search_level: u32,
        _is_legacy: bool,
        api_version: u32,
        previous_paths: &BTreeMap<protocol::Asset, protocol::STPathSet>,
    ) -> Result<app::paths::PathFinderResult, crate::RpcStatus> {
        let explicit_ledger = matches!(params, JsonValue::Object(object)
            if object.contains_key("ledger")
                || object.contains_key("ledger_hash")
                || object.contains_key("ledger_index"));
        let (ledger, validated) = if explicit_ledger {
            let context = crate::handlers::LedgerLookupContext {
                params,
                source: self,
                api_version,
                role: crate::handlers::RpcRole::User,
            };
            let (selected, _) = crate::handlers::lookup_ledger_with_result(&context)?;
            (
                resolve_lookup_ledger(&self.view, &selected),
                Some(self.is_validated(&selected)),
            )
        } else {
            (self.view.closed_ledger(), None)
        };
        let ledger =
            ledger.ok_or_else(|| crate::RpcStatus::new(crate::RpcErrorCode::LedgerNotFound))?;
        let app = self
            .view
            .app()
            .ok_or_else(|| crate::RpcStatus::new(crate::RpcErrorCode::Internal))?;
        let mut result = super::ripple_path_find_engine::find_paths(
            app,
            ledger,
            request,
            _search_level,
            _is_legacy,
            previous_paths,
        )?;
        result.validated = validated;
        Ok(result)
    }
}

fn ledger_lookup_ledger(ledger: &ledger::Ledger, open: bool) -> LedgerLookupLedger {
    LedgerLookupLedger {
        hash: *ledger.header().hash.as_uint256(),
        seq: ledger.header().seq,
        open,
    }
}

fn find_ledger_by_seq<V: AppServerInfoView>(view: &V, seq: u32) -> Option<LedgerLookupLedger> {
    view.validated_ledger()
        .filter(|ledger| ledger.header().seq == seq)
        .map(|ledger| ledger_lookup_ledger(ledger.as_ref(), false))
        .or_else(|| {
            view.closed_ledger()
                .filter(|ledger| ledger.header().seq == seq)
                .map(|ledger| ledger_lookup_ledger(ledger.as_ref(), false))
        })
        .or_else(|| {
            view.published_ledger()
                .filter(|ledger| ledger.header().seq == seq)
                .map(|ledger| ledger_lookup_ledger(ledger.as_ref(), false))
        })
}

fn best_non_open_ledger<V: AppServerInfoView>(view: &V) -> Option<std::sync::Arc<ledger::Ledger>> {
    let validated = view.validated_ledger();
    let closed = view.closed_ledger();
    let published = view.published_ledger();

    [validated, closed, published]
        .into_iter()
        .flatten()
        .max_by_key(|ledger| ledger.header().seq)
}

fn find_ledger_hash_by_seq<V: AppServerInfoView>(view: &V, seq: u32) -> Option<Uint256> {
    find_ledger_header_by_seq(view, seq).map(|(hash, _)| hash)
}

fn find_close_time_by_seq<V: AppServerInfoView>(view: &V, seq: u32) -> Option<NetClockTimePoint> {
    find_ledger_header_by_seq(view, seq).map(|(_, close_time)| close_time)
}

/// rippled `LedgerMaster::getHashBySeq` / `getCloseTimeBySeq`: the ledgers in
/// memory, then LedgerHistory's validated index, then the Ledgers table. The
/// in-memory ledgers alone cover only the newest few, so history requests
/// (account_tx, tx) lost `ledger_hash`, `date` and `close_time_iso`.
fn find_ledger_header_by_seq<V: AppServerInfoView>(
    view: &V,
    seq: u32,
) -> Option<(Uint256, NetClockTimePoint)> {
    let header = |ledger: &ledger::Ledger| {
        (
            *ledger.header().hash.as_uint256(),
            NetClockTimePoint::new(ledger.header().close_time),
        )
    };
    if let Some(ledger) = [
        view.validated_ledger(),
        view.closed_ledger(),
        view.published_ledger(),
    ]
    .into_iter()
    .flatten()
    .find(|ledger| ledger.header().seq == seq)
    {
        return Some(header(&ledger));
    }
    let app = view.app()?;
    if let Some(runtime) = app.ledger_master_runtime()
        && let Some(ledger) = runtime
            .ledger_master()
            .ledger_history()
            .get_cached_ledger_by_seq(seq)
    {
        return Some(header(&ledger));
    }
    let stored = app
        .ledger_db()?
        .get_ledger_info_by_seq(seq)
        .ok()??
        .to_header()?;
    Some((
        *stored.hash.as_uint256(),
        NetClockTimePoint::new(stored.close_time),
    ))
}

fn resolve_lookup_ledger<V: AppServerInfoView>(
    view: &V,
    ledger: &LedgerLookupLedger,
) -> Option<std::sync::Arc<ledger::Ledger>> {
    let resolved = resolve_lookup_ledger_in_memory(view, ledger)?;
    // An older ledger loaded from disk has most of its state on disk. Without
    // a node fetcher, in-memory walks stop at the first unloaded node: on
    // mainnet book_offers for a ledger 300 back came back empty while rippled
    // returned 50 offers (2026-11-25). rippled's SHAMap reads through the
    // node store, so attach one. Ledgers that already have it are returned
    // as they are.
    Some(match view.app() {
        Some(app) => app.rpc_ledger_with_node_fetcher(resolved),
        None => resolved,
    })
}

fn resolve_lookup_ledger_in_memory<V: AppServerInfoView>(
    view: &V,
    ledger: &LedgerLookupLedger,
) -> Option<std::sync::Arc<ledger::Ledger>> {
    if ledger.open {
        return view
            .closed_ledger()
            .or_else(|| view.published_ledger())
            .or_else(|| view.validated_ledger());
    }

    view.validated_ledger()
        .filter(|candidate| {
            candidate.header().seq == ledger.seq
                && *candidate.header().hash.as_uint256() == ledger.hash
        })
        .or_else(|| {
            view.closed_ledger().filter(|candidate| {
                candidate.header().seq == ledger.seq
                    && *candidate.header().hash.as_uint256() == ledger.hash
            })
        })
        .or_else(|| {
            view.published_ledger().filter(|candidate| {
                candidate.header().seq == ledger.seq
                    && *candidate.header().hash.as_uint256() == ledger.hash
            })
        })
        .or_else(|| get_ledger_obj(view, ledger.seq, ledger.hash))
}

#[derive(Clone)]
struct RpcStateNodeStoreFetcher {
    node_store: app::SHAMapStoreNodeStore,
}

impl RpcStateNodeStoreFetcher {
    fn new(node_store: app::SHAMapStoreNodeStore) -> Self {
        Self { node_store }
    }
}

impl SHAMapNodeFetcher for RpcStateNodeStoreFetcher {
    fn fetch_node_object(&self, hash: SHAMapHash, ledger_seq: u32) -> Option<SHAMapNodeObject> {
        let fetched = match &self.node_store {
            app::SHAMapStoreNodeStore::Single(database) => database.fetch_node_object(
                hash.as_uint256(),
                ledger_seq,
                FetchType::Synchronous,
                false,
            ),
        }?;

        Some(SHAMapNodeObject::new(
            match fetched.object_type() {
                NodeStoreObjectType::Ledger => SHAMapNodeObjectType::Ledger,
                NodeStoreObjectType::AccountNode => SHAMapNodeObjectType::AccountNode,
                NodeStoreObjectType::TransactionNode => SHAMapNodeObjectType::TransactionNode,
                NodeStoreObjectType::Unknown | NodeStoreObjectType::Dummy => {
                    SHAMapNodeObjectType::Unknown
                }
            },
            fetched.data().to_vec(),
            *fetched.hash(),
        ))
    }
}

fn build_rpc_state_family(app: &ApplicationRoot) -> Option<RpcStateFamily> {
    let node_store = app.node_store().as_ref()?.clone();
    Some(SHAMapFamily::new(
        Arc::new(TreeNodeCache::new(
            "rpc-server-info-read",
            2048,
            Duration::seconds(30),
            MonotonicClock::default(),
        )),
        NullFullBelowCache::new(1),
        RpcStateNodeStoreFetcher::new(node_store),
        NullMissingNodeReporter,
    ))
}

fn with_lookup_ledger_family<T, F>(
    app: &ApplicationRoot,
    resolved: &ledger::Ledger,
    work: F,
) -> Option<T>
where
    F: FnOnce(&ledger::Ledger, &RpcStateFamily) -> Option<T>,
{
    let family = build_rpc_state_family(app)?;
    let (hydrated, _loaded) = ledger::Ledger::load_immutable_with_family(
        resolved.header().clone(),
        false,
        &ledger::NullLedgerJournal,
        &family,
    );

    work(&hydrated, &family)
}

fn read_lookup_ledger_entry_with_family(
    app: &ApplicationRoot,
    resolved: &ledger::Ledger,
    keylet: Keylet,
) -> Option<STLedgerEntry> {
    with_lookup_ledger_family(app, resolved, |hydrated, family| {
        hydrated.read_with_family(keylet, family).ok().flatten()
    })
}

fn succ_lookup_ledger_key_with_family(
    app: &ApplicationRoot,
    resolved: &ledger::Ledger,
    key: Uint256,
    last: Option<Uint256>,
) -> Option<Uint256> {
    with_lookup_ledger_family(app, resolved, |hydrated, family| {
        hydrated.succ_with_family(key, last, family).ok().flatten()
    })
}

fn read_lookup_ledger_entry<V: AppServerInfoView>(
    view: &V,
    ledger: &LedgerLookupLedger,
    keylet: Keylet,
) -> Option<STLedgerEntry> {
    // `ledger_index: current` is the mutable OpenLedger state, not its last
    // closed parent.  The persistent submit sandbox is Quaxar's OpenView;
    // using the parent here made every current-ledger RPC lag one close and
    // hid newly created or deleted objects from account_objects, account_info,
    // and the other sources routed through this helper.
    if ledger.open
        && let Some(current) = view
            .app()
            .and_then(|app| app.current_open_ledger_entry(keylet))
    {
        return current.ok().flatten();
    }

    let resolved = resolve_lookup_ledger(view, ledger)?;
    match resolved.read(keylet) {
        Ok(Some(entry)) => Some(entry),
        // A miss in a state map that is this ledger's state is final: the
        // descent reached an empty branch or another leaf, and a node it could
        // not load would have been an error. Re-reading it through a freshly
        // hydrated ledger doubled the cost of every not-found lookup
        // (account_info / amm_info for missing objects, 2026-11-24 benchmark).
        Ok(None) if state_map_is_loaded(&resolved) => None,
        Ok(None) | Err(_) => view
            .app()
            .and_then(|app| read_lookup_ledger_entry_with_family(app, resolved.as_ref(), keylet)),
    }
}

/// Whether the ledger's in-memory state map is its state (root hash equals
/// the header's account hash), so a lookup miss in it is authoritative.
fn state_map_is_loaded(ledger: &ledger::Ledger) -> bool {
    ledger.state_map().root().get_hash() == ledger.header().account_hash
}

fn succ_lookup_ledger_key<V: AppServerInfoView>(
    view: &V,
    ledger: &LedgerLookupLedger,
    key: Uint256,
    last: Option<Uint256>,
) -> Option<Uint256> {
    if ledger.open
        && let Some(current) = view
            .app()
            .and_then(|app| app.current_open_ledger_successor(key, last))
    {
        return current.ok().flatten();
    }

    let resolved = resolve_lookup_ledger(view, ledger)?;
    match resolved.succ(key, last) {
        Ok(Some(entry)) => Some(entry),
        // Unlike a point read, the in-memory successor walk can answer
        // "none" when the branch holding the next key is not loaded (an older
        // ledger read from disk), so a miss here still goes to the store.
        Ok(None) | Err(_) => view
            .app()
            .and_then(|app| succ_lookup_ledger_key_with_family(app, resolved.as_ref(), key, last)),
    }
}

fn lookup_sql_transaction_by_hash<V: AppServerInfoView>(
    view: &V,
    hash: Uint256,
) -> Option<(u32, String, Vec<u8>, Vec<u8>, Option<u32>)> {
    let transaction_db = view
        .app()
        .and_then(|app| app.relational_database().as_ref().cloned())
        .and_then(|relational| relational.transaction_db())?;
    let connection = transaction_db.get_read_session();

    let hash_text = hash.to_string();
    let row = connection
        .query_row(
            "SELECT LedgerSeq, Status, RawTxn, TxnMeta FROM Transactions WHERE TransID = ?1 LIMIT 1",
            (hash_text.as_str(),),
            |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                ))
            },
        )
        .ok()?;

    let txn_seq = connection
        .query_row(
            "SELECT TxnSeq FROM AccountTransactions WHERE TransID = ?1 AND LedgerSeq = ?2 ORDER BY TxnSeq ASC LIMIT 1",
            (hash_text.as_str(), i64::from(row.0)),
            |row| row.get::<_, u32>(0),
        )
        .ok();

    Some((row.0, row.1, row.2, row.3, txn_seq))
}

fn lookup_sql_tx_record<V: AppServerInfoView>(
    view: &V,
    hash: Uint256,
) -> Result<Option<TxRecord>, TxLookupError> {
    let Some((ledger_seq, status, raw_txn, raw_meta, txn_seq)) =
        lookup_sql_transaction_by_hash(view, hash)
    else {
        return Ok(None);
    };

    let mut converted = Vec::new();
    app::convert_blobs_to_tx_result(
        &mut converted,
        ledger_seq,
        &status,
        &raw_txn,
        &raw_meta,
        view.network_id(),
    )
    .map_err(|_| TxLookupError::DatabaseDeserialization)?;

    Ok(converted.into_iter().next().map(|entry| TxRecord {
        txn: std::sync::Arc::clone(entry.transaction.get_s_transaction()),
        meta: Some(entry.meta),
        ledger_index: ledger_seq,
        close_time: find_close_time_by_seq(view, ledger_seq),
        ledger_hash: find_ledger_hash_by_seq(view, ledger_seq),
        validated: true,
        txn_index: txn_seq,
        network_id: Some(view.network_id()),
    }))
}

/// Return the current validated transaction directly from its `TransactionMd`
/// SHAMap leaf. SQL is the durable transaction-history index, but ledger
/// validation becomes RPC-visible before its relational save can be observed
/// by a concurrent `tx` request. Falling through to TransactionMaster in that
/// window loses the metadata and therefore `meta.TransactionResult`.
fn lookup_validated_ledger_tx_record<V: AppServerInfoView>(
    view: &V,
    hash: Uint256,
) -> Option<TxRecord> {
    let ledger = view.validated_ledger()?;
    let (txn, meta) = ledger.tx_read(hash).ok().flatten()?;
    let ledger_index = ledger.header().seq;

    Some(TxRecord {
        txn,
        txn_index: Some(meta.get_index()),
        meta: Some(meta),
        ledger_index,
        close_time: Some(NetClockTimePoint::new(ledger.header().close_time)),
        ledger_hash: Some(*ledger.header().hash.as_uint256()),
        validated: true,
        network_id: Some(view.network_id()),
    })
}

impl<V: AppServerInfoView> LedgerLookupSource for ApplicationServerInfo<V> {
    fn get_ledger_by_hash(&self, hash: Uint256) -> Option<LedgerLookupLedger> {
        self.view
            .validated_ledger()
            .filter(|ledger| *ledger.header().hash.as_uint256() == hash)
            .map(|ledger| ledger_lookup_ledger(ledger.as_ref(), false))
            .or_else(|| {
                self.view
                    .closed_ledger()
                    .filter(|ledger| *ledger.header().hash.as_uint256() == hash)
                    .map(|ledger| ledger_lookup_ledger(ledger.as_ref(), false))
            })
            .or_else(|| {
                self.view
                    .published_ledger()
                    .filter(|ledger| *ledger.header().hash.as_uint256() == hash)
                    .map(|ledger| ledger_lookup_ledger(ledger.as_ref(), false))
            })
            .or_else(|| {
                get_ledger_obj(&self.view, 0, hash)
                    .map(|ledger| ledger_lookup_ledger(ledger.as_ref(), false))
            })
    }

    fn get_ledger_by_seq(&self, seq: u32) -> Option<LedgerLookupLedger> {
        find_ledger_by_seq(&self.view, seq).or_else(|| {
            get_ledger_obj(&self.view, seq, Uint256::zero())
                .map(|ledger| ledger_lookup_ledger(ledger.as_ref(), false))
        })
    }

    fn get_current_ledger(&self) -> Option<LedgerLookupLedger> {
        let snapshot_seq = self.view.status_snapshot().current_ledger_index;
        let fallback_seq = self
            .view
            .closed_ledger()
            .map(|ledger| ledger.header().seq.saturating_add(1))
            .or_else(|| {
                self.view
                    .validated_ledger()
                    .map(|ledger| ledger.header().seq.saturating_add(1))
            });
        let seq = match (snapshot_seq, fallback_seq) {
            (Some(snapshot), Some(fallback)) if snapshot < fallback => fallback,
            (Some(snapshot), _) => snapshot,
            (None, Some(fallback)) => fallback,
            (None, None) => return None,
        };

        Some(LedgerLookupLedger {
            hash: Uint256::zero(),
            seq,
            open: true,
        })
    }

    fn get_closed_ledger(&self) -> Option<LedgerLookupLedger> {
        self.view
            .closed_ledger()
            .map(|ledger| ledger_lookup_ledger(ledger.as_ref(), false))
    }

    fn get_validated_ledger(&self) -> Option<LedgerLookupLedger> {
        // rippled getValidatedLedger is the validated ledger itself, never a
        // newer closed one. Views without one (standalone, tests) keep the
        // newest non-open ledger.
        self.view
            .validated_ledger()
            .or_else(|| best_non_open_ledger(&self.view))
            .map(|ledger| ledger_lookup_ledger(ledger.as_ref(), false))
    }

    fn get_valid_ledger_index(&self) -> u32 {
        self.view
            .validated_ledger()
            .or_else(|| best_non_open_ledger(&self.view))
            .map(|ledger| ledger.header().seq)
            .unwrap_or_default()
    }

    fn get_validated_ledger_age(&self) -> std::time::Duration {
        self.view.validated_ledger_age()
    }

    fn is_validated(&self, ledger: &LedgerLookupLedger) -> bool {
        if ledger.open {
            return false;
        }
        if self.view.app().is_some() {
            return view_is_validated_hash(&self.view, ledger.seq, SHAMapHash::new(ledger.hash));
        }
        best_non_open_ledger(&self.view).is_some_and(|candidate| {
            candidate.header().seq == ledger.seq
                && *candidate.header().hash.as_uint256() == ledger.hash
        })
    }

    fn standalone(&self) -> bool {
        self.view.standalone()
    }
}

impl<V: AppServerInfoView> AccountInfoSource for ApplicationServerInfo<V> {
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            account_keylet(Uint160::from_slice(account_id.data()).expect("account width")),
        )
    }

    fn read_signer_list(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            signers_keylet(Uint160::from_slice(account_id.data()).expect("account width")),
        )
    }

    fn feature_clawback_enabled(&self, ledger: &LedgerLookupLedger) -> bool {
        resolve_lookup_ledger(&self.view, ledger)
            .is_some_and(|resolved| resolved.rules().enabled(&feature_clawback()))
    }

    fn feature_token_escrow_enabled(&self, ledger: &LedgerLookupLedger) -> bool {
        resolve_lookup_ledger(&self.view, ledger)
            .is_some_and(|resolved| resolved.rules().enabled(&feature_token_escrow()))
    }

    fn account_queue_txs(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Vec<AccountQueueTransaction> {
        if !ledger.open {
            return Vec::new();
        }

        let Some(app) = self.view.app() else {
            return Vec::new();
        };

        if app.live_current_ledger_index() != Some(ledger.seq) {
            return Vec::new();
        }

        app.tx_q_account_txs(account_id)
            .into_iter()
            .map(Into::into)
            .collect()
    }
}

impl<V: AppServerInfoView> AccountLinesSource for ApplicationServerInfo<V> {
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            account_keylet(Uint160::from_slice(account_id.data()).expect("account width")),
        )
    }

    fn read_owner_dir_page(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
        page_index: u64,
    ) -> Option<STLedgerEntry> {
        let root = owner_dir_keylet(Uint160::from_slice(account_id.data()).expect("account width"));
        let keylet = if page_index == 0 {
            root
        } else {
            page_keylet(root, page_index)
        };
        read_lookup_ledger_entry(&self.view, ledger, keylet)
    }

    fn read_child_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(entry_index))
    }
}

impl<V: AppServerInfoView> ApplicationServerInfo<V> {
    /// The validator manifest cache (rippled `getValidatorManifests()`).
    fn validator_manifests(&self) -> Option<&std::sync::Arc<app::state::manifest::ManifestCache>> {
        self.view.app().map(|app| app.manifest_cache())
    }
}

/// rippled `doManifest`: every lookup goes to `getValidatorManifests()`.
impl<V: AppServerInfoView> ManifestSource for ApplicationServerInfo<V> {
    fn get_master_key(&self, requested: NodePublicKey) -> Option<NodePublicKey> {
        let pk = protocol::PublicKey::from_bytes(requested);
        Some(self.validator_manifests()?.get_master_key(&pk).to_bytes())
    }

    fn get_signing_key(&self, master_key: NodePublicKey) -> Option<NodePublicKey> {
        let pk = protocol::PublicKey::from_bytes(master_key);
        Some(self.validator_manifests()?.get_signing_key(&pk).to_bytes())
    }

    fn get_manifest_blob(&self, master_key: NodePublicKey) -> Option<Vec<u8>> {
        self.validator_manifests()?
            .get_manifest(&protocol::PublicKey::from_bytes(master_key))
    }

    fn get_manifest_sequence(&self, master_key: NodePublicKey) -> Option<u32> {
        self.validator_manifests()?
            .get_sequence(&protocol::PublicKey::from_bytes(master_key))
    }

    fn get_manifest_domain(&self, master_key: NodePublicKey) -> Option<String> {
        self.validator_manifests()?
            .get_domain(&protocol::PublicKey::from_bytes(master_key))
    }
}

impl<V: AppServerInfoView> LedgerEntrySource for ApplicationServerInfo<V> {
    fn read_ledger_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(entry_index))
    }
}

impl<V: AppServerInfoView> AccountTxSource for ApplicationServerInfo<V> {
    fn validated_range(&self) -> Option<AccountTxLedgerRange> {
        // rippled AccountTx uses LedgerMaster::getValidatedRange, whose base
        // is getFullValidatedRange: the contiguous complete range ending at
        // the published ledger. Quaxar previously reported min = 1, so
        // ledger_index_min claimed history this node does not have.
        if let Some((min, max)) = self
            .view
            .app()
            .and_then(|app| app.ledger_master_runtime())
            .and_then(|runtime| runtime.ledger_master().full_validated_range())
        {
            return Some(AccountTxLedgerRange { min, max });
        }
        // Standalone/test views without a ledger-master runtime.
        let max = self
            .view
            .validated_ledger()
            .map(|ledger| ledger.header().seq)
            .or_else(|| self.view.closed_ledger().map(|ledger| ledger.header().seq))?;

        Some(AccountTxLedgerRange { min: 1, max })
    }

    fn page(&self, query: &AccountTxQuery) -> Result<AccountTxPage, Status> {
        let mut page_rows: Vec<(crate::state::TxRecord, AccountTxMarker)> = Vec::new();
        let mut binary_rows: Vec<(AccountTxBinaryRow, AccountTxMarker)> = Vec::new();

        let maybe_transaction_db = self
            .view
            .app()
            .and_then(|app| app.relational_database().as_ref().cloned())
            .and_then(|relational| relational.transaction_db());

        if let Some(transaction_db) = maybe_transaction_db {
            let connection = transaction_db.get_read_session();
            let sql = match (query.forward, query.marker) {
                (true, Some(_)) => {
                    "SELECT a.LedgerSeq, a.TxnSeq, t.Status, t.RawTxn, t.TxnMeta \
                     FROM AccountTransactions a \
                     JOIN Transactions t ON t.TransID = a.TransID \
                     WHERE a.Account = ?1 AND a.LedgerSeq BETWEEN ?2 AND ?3 \
                     AND (a.LedgerSeq > ?5 OR (a.LedgerSeq = ?5 AND a.TxnSeq >= ?6)) \
                     ORDER BY a.LedgerSeq ASC, a.TxnSeq ASC \
                     LIMIT ?4"
                }
                (false, Some(_)) => {
                    "SELECT a.LedgerSeq, a.TxnSeq, t.Status, t.RawTxn, t.TxnMeta \
                     FROM AccountTransactions a \
                     JOIN Transactions t ON t.TransID = a.TransID \
                     WHERE a.Account = ?1 AND a.LedgerSeq BETWEEN ?2 AND ?3 \
                     AND (a.LedgerSeq < ?5 OR (a.LedgerSeq = ?5 AND a.TxnSeq <= ?6)) \
                     ORDER BY a.LedgerSeq DESC, a.TxnSeq DESC \
                     LIMIT ?4"
                }
                (true, None) => {
                    "SELECT a.LedgerSeq, a.TxnSeq, t.Status, t.RawTxn, t.TxnMeta \
                     FROM AccountTransactions a \
                     JOIN Transactions t ON t.TransID = a.TransID \
                     WHERE a.Account = ?1 AND a.LedgerSeq BETWEEN ?2 AND ?3 \
                     ORDER BY a.LedgerSeq ASC, a.TxnSeq ASC \
                     LIMIT ?4"
                }
                (false, None) => {
                    "SELECT a.LedgerSeq, a.TxnSeq, t.Status, t.RawTxn, t.TxnMeta \
                     FROM AccountTransactions a \
                     JOIN Transactions t ON t.TransID = a.TransID \
                     WHERE a.Account = ?1 AND a.LedgerSeq BETWEEN ?2 AND ?3 \
                     ORDER BY a.LedgerSeq DESC, a.TxnSeq DESC \
                     LIMIT ?4"
                }
            };

            let fetch_limit = i64::from(query.limit.saturating_add(1));
            let account = protocol::to_base58(query.account);
            type RawRow = (u32, u32, String, Vec<u8>, Vec<u8>);
            let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<RawRow> {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            };
            // Hold the shared transaction-DB connection only while reading
            // rows; decoding the transactions and metadata happens after it
            // is released, so concurrent account_tx calls do not serialize
            // on deserialization.
            let raw_rows: Vec<RawRow> = {
                let mut statement = connection
                    .prepare(sql)
                    .map_err(|_| Status::new(crate::status::RpcErrorCode::Internal))?;
                let rows = match query.marker {
                    Some(marker) => statement.query_map(
                        (
                            account.as_str(),
                            i64::from(query.ledger_range.min),
                            i64::from(query.ledger_range.max),
                            fetch_limit,
                            i64::from(marker.ledger),
                            i64::from(marker.seq),
                        ),
                        map_row,
                    ),
                    None => statement.query_map(
                        (
                            account.as_str(),
                            i64::from(query.ledger_range.min),
                            i64::from(query.ledger_range.max),
                            fetch_limit,
                        ),
                        map_row,
                    ),
                }
                .map_err(|_| Status::new(crate::status::RpcErrorCode::Internal))?;
                rows.collect::<rusqlite::Result<_>>()
                    .map_err(|_| Status::new(crate::status::RpcErrorCode::Internal))?
            };
            drop(connection);

            // rippled accountTxPage, binary: the stored blobs go out as hex
            // without being parsed, and the response needs no ledger header.
            if query.binary {
                for (ledger_seq, txn_seq, _status, raw_txn, raw_meta) in raw_rows {
                    binary_rows.push((
                        AccountTxBinaryRow {
                            tx_blob: raw_txn,
                            meta_blob: raw_meta,
                            ledger_index: ledger_seq,
                        },
                        AccountTxMarker {
                            ledger: ledger_seq,
                            seq: txn_seq,
                        },
                    ));
                }
                return Ok(binary_page(query, binary_rows));
            }

            // One header lookup per ledger, not per transaction.
            let mut headers: std::collections::HashMap<u32, Option<(Uint256, NetClockTimePoint)>> =
                std::collections::HashMap::new();
            for (ledger_seq, txn_seq, status, raw_txn, raw_meta) in raw_rows {
                let header = *headers
                    .entry(ledger_seq)
                    .or_insert_with(|| find_ledger_header_by_seq(&self.view, ledger_seq));
                let mut converted = Vec::new();
                app::convert_blobs_to_tx_result(
                    &mut converted,
                    ledger_seq,
                    &status,
                    &raw_txn,
                    &raw_meta,
                    self.view.network_id(),
                )
                .map_err(|_| Status::new(crate::status::RpcErrorCode::DbDeserialization))?;

                for entry in converted {
                    page_rows.push((
                        crate::state::TxRecord {
                            txn: std::sync::Arc::clone(entry.transaction.get_s_transaction()),
                            meta: Some(entry.meta),
                            ledger_index: ledger_seq,
                            close_time: header.map(|(_, close_time)| close_time),
                            ledger_hash: header.map(|(hash, _)| hash),
                            validated: true,
                            txn_index: Some(txn_seq),
                            network_id: Some(self.view.network_id()),
                        },
                        AccountTxMarker {
                            ledger: ledger_seq,
                            seq: txn_seq,
                        },
                    ));
                }
            }
        }

        // rippled accountTxPage: the marker is the first row of the next
        // page (the limit+1-th row), and a request resumes at it inclusively.
        let mut marker = None;
        if page_rows.len() > query.limit as usize {
            marker = page_rows
                .get(query.limit as usize)
                .map(|(_, marker)| *marker);
            page_rows.truncate(query.limit as usize);
        }

        Ok(AccountTxPage {
            ledger_range: query.ledger_range,
            limit: query.limit,
            marker,
            transactions: page_rows.into_iter().map(|(record, _)| record).collect(),
            binary_transactions: Vec::new(),
        })
    }

    fn get_close_time_by_seq(&self, ledger_seq: u32) -> Option<NetClockTimePoint> {
        find_close_time_by_seq(&self.view, ledger_seq)
    }

    fn get_hash_by_seq(&self, ledger_seq: u32) -> Option<Uint256> {
        find_ledger_hash_by_seq(&self.view, ledger_seq)
    }
}

impl<V: AppServerInfoView> TxSource for ApplicationServerInfo<V> {
    fn tx_tables_enabled(&self) -> bool {
        true
    }

    fn network_id(&self) -> u32 {
        self.view.network_id()
    }

    fn network_synced(&self) -> bool {
        RpcRuntime::network_synced(self)
    }

    fn lookup_transaction_by_hash(
        &self,
        hash: Uint256,
        ledger_range: Option<(u32, u32)>,
    ) -> Result<TxLookupOutcome, TxLookupError> {
        let cached = if let Some(transaction) = self.view.fetch_cached_transaction(&hash) {
            let transaction = transaction
                .lock()
                .expect("transaction mutex must not be poisoned");

            Some(TxRecord {
                txn: std::sync::Arc::clone(transaction.get_s_transaction()),
                meta: None,
                ledger_index: transaction.get_ledger(),
                close_time: find_close_time_by_seq(&self.view, transaction.get_ledger()),
                ledger_hash: find_ledger_hash_by_seq(&self.view, transaction.get_ledger()),
                validated: transaction.is_validated(),
                txn_index: None,
                network_id: Some(self.view.network_id()),
            })
        } else {
            None
        };

        if let Some(record) = cached.as_ref()
            && !record.validated
        {
            return Ok(TxLookupOutcome::Found(record.clone()));
        }

        if let Some(record) = lookup_sql_tx_record(&self.view, hash)? {
            if let Some((min, max)) = ledger_range
                && (record.ledger_index < min || record.ledger_index > max)
            {
                return Ok(TxLookupOutcome::NotFound(TxSearched::Some));
            }

            return Ok(TxLookupOutcome::Found(record));
        }

        // The validated ledger is authoritative during the short interval
        // between validation visibility and SQL history persistence. Read its
        // TransactionMd leaf so `tx` retains the result metadata instead of
        // returning a cache-only record with no `meta.TransactionResult`.
        if let Some(record) = lookup_validated_ledger_tx_record(&self.view, hash) {
            if let Some((min, max)) = ledger_range
                && (record.ledger_index < min || record.ledger_index > max)
            {
                return Ok(TxLookupOutcome::NotFound(TxSearched::Some));
            }

            return Ok(TxLookupOutcome::Found(record));
        }

        // A TransactionMaster entry can be marked COMMITTED while its ledger
        // is still only a local consensus candidate. It has neither the
        // authoritative ledger validation proof nor TxMeta. Rippled therefore
        // reports it as unvalidated until the ledger lookup or transaction
        // history supplies both. Do not expose a metadata-less cache entry as
        // `validated: true`: callers use that flag to consume
        // `meta.TransactionResult` and would otherwise observe a false final
        // result during the persistence/validation handoff.
        if let Some(mut record) = cached {
            if let Some((min, max)) = ledger_range
                && (record.ledger_index < min || record.ledger_index > max)
            {
                return Ok(TxLookupOutcome::NotFound(TxSearched::Some));
            }

            record.validated = false;
            return Ok(TxLookupOutcome::Found(record));
        }

        Ok(TxLookupOutcome::NotFound(TxSearched::Unknown))
    }

    fn lookup_transaction_by_ctid(
        &self,
        ledger_seq: u32,
        txn_index: u16,
        ledger_range: Option<(u32, u32)>,
    ) -> Result<TxLookupOutcome, TxLookupError> {
        if let Some((min, max)) = ledger_range
            && (ledger_seq < min || ledger_seq > max)
        {
            return Ok(TxLookupOutcome::NotFound(TxSearched::Some));
        }
        if let Some(tx_hash) = self.view.txn_id_from_index(ledger_seq, txn_index as u32) {
            return self.lookup_transaction_by_hash(tx_hash, ledger_range);
        }
        Ok(TxLookupOutcome::NotFound(TxSearched::Unknown))
    }
}

impl<V: AppServerInfoView> TxHistorySource for ApplicationServerInfo<V> {
    type Row = TxHistoryRow;

    fn tx_tables_enabled(&self) -> bool {
        true
    }

    fn get_tx_history(&self, start_index: u32) -> Vec<Self::Row> {
        self.view
            .app()
            .and_then(|app| app.relational_database().as_ref().cloned())
            .map(|relational| {
                relational
                    .get_tx_history(start_index)
                    .into_iter()
                    .map(|transaction| TxHistoryRow { transaction })
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl<V: AppServerInfoView> TransactionEntrySource for ApplicationServerInfo<V> {
    fn read_transaction_entry(
        &self,
        ledger: &LedgerLookupLedger,
        tx_hash: Uint256,
    ) -> Option<(protocol::STTx, Option<protocol::TxMeta>)> {
        if let Some(resolved) = resolve_lookup_ledger(&self.view, ledger)
            && let Ok(Some(entry)) = ledger::ReadView::tx_read(resolved.as_ref(), tx_hash)
        {
            let (tx, meta) = entry.into_parts();
            return Some((
                (*tx.as_ref()).clone(),
                meta.map(|meta| {
                    protocol::TxMeta::from_stobject(tx_hash, ledger.seq, (*meta).clone())
                }),
            ));
        }

        if let Some((ledger_seq, status, raw_txn, raw_meta, _txn_seq)) =
            lookup_sql_transaction_by_hash(&self.view, tx_hash)
            && ledger_seq == ledger.seq
        {
            let mut converted = Vec::new();
            app::convert_blobs_to_tx_result(
                &mut converted,
                ledger_seq,
                &status,
                &raw_txn,
                &raw_meta,
                self.view.network_id(),
            )
            .ok()?;

            if let Some(entry) = converted.into_iter().next() {
                return Some((
                    (*entry.transaction.get_s_transaction().as_ref()).clone(),
                    Some(entry.meta),
                ));
            }
        }

        let transaction = self.view.fetch_cached_transaction(&tx_hash)?;
        let transaction = transaction
            .lock()
            .expect("transaction mutex must not be poisoned");
        if transaction.is_validated() && transaction.get_ledger() == ledger.seq {
            return Some(((*transaction.get_s_transaction().as_ref()).clone(), None));
        }
        None
    }

    fn get_close_time_by_seq(&self, ledger_seq: u32) -> Option<NetClockTimePoint> {
        find_close_time_by_seq(&self.view, ledger_seq)
    }

    fn get_hash_by_seq(&self, ledger_seq: u32) -> Option<Uint256> {
        find_ledger_hash_by_seq(&self.view, ledger_seq)
    }
}

use crate::handlers::ledger::LedgerSource;
use crate::handlers::ledger_lookup::{RpcErrorCode, RpcStatus};
use app::{AppLedgerFill, get_json as app_get_json};
use ledger::LedgerFillOptions;

fn get_ledger_obj<V: AppServerInfoView>(
    view: &V,
    seq: u32,
    hash: Uint256,
) -> Option<std::sync::Arc<ledger::Ledger>> {
    if let Some(app) = view.app()
        && let Some(runtime) = app.ledger_master_runtime()
    {
        let ledger_master = runtime.ledger_master();
        if !hash.is_zero()
            && let Some(ledger) = ledger_master.get_ledger_by_hash(SHAMapHash::new(hash))
        {
            return Some(ledger);
        }
        if seq != 0
            && let Some(ledger) = ledger_master.get_ledger_by_seq(seq, &ledger::NullLedgerJournal)
        {
            return Some(ledger);
        }
    }

    if !hash.is_zero() {
        if let Some(l) = view
            .validated_ledger()
            .filter(|l| *l.header().hash.as_uint256() == hash)
        {
            return Some(l);
        }
        if let Some(l) = view
            .closed_ledger()
            .filter(|l| *l.header().hash.as_uint256() == hash)
        {
            return Some(l);
        }
        if let Some(l) = view
            .published_ledger()
            .filter(|l| *l.header().hash.as_uint256() == hash)
        {
            return Some(l);
        }
    }
    if seq != 0 {
        if let Some(l) = view.validated_ledger().filter(|l| l.header().seq == seq) {
            return Some(l);
        }
        if let Some(l) = view.closed_ledger().filter(|l| l.header().seq == seq) {
            return Some(l);
        }
        if let Some(l) = view.published_ledger().filter(|l| l.header().seq == seq) {
            return Some(l);
        }
    }
    None
}

/// The binary `account_tx` page: rows beyond `limit` become the marker, as in
/// the JSON page.
fn binary_page(
    query: &AccountTxQuery,
    mut rows: Vec<(AccountTxBinaryRow, AccountTxMarker)>,
) -> AccountTxPage {
    let mut marker = None;
    if rows.len() > query.limit as usize {
        marker = rows.get(query.limit as usize).map(|(_, marker)| *marker);
        rows.truncate(query.limit as usize);
    }
    AccountTxPage {
        ledger_range: query.ledger_range,
        limit: query.limit,
        marker,
        transactions: Vec::new(),
        binary_transactions: rows.into_iter().map(|(row, _)| row).collect(),
    }
}

/// rippled `LedgerFill::context` for the RPC layer: API version, whether the
/// ledger is validated (expanded transactions carry `validated`,
/// `ledger_index`, `close_time_iso`), and close times by sequence.
struct RpcLedgerJsonContext<'a, V: AppServerInfoView> {
    view: &'a V,
    api_version: u32,
}

/// rippled `LedgerMaster::isValidated` / `walkHashBySeq`: `(seq, hash)` is
/// validated when it is in the chain of the validated ledger, not only when it
/// is the newest validated ledger. The reference is the application's
/// validated ledger (what `get_validated_ledger` reports); the ledger master's
/// own validated ledger is the fallback. The ledger master resolves sequences
/// outside the reference's skip lists through the covering flag ledger.
fn view_is_validated_hash<V: AppServerInfoView>(view: &V, seq: u32, hash: SHAMapHash) -> bool {
    let runtime = view.app().and_then(|app| app.ledger_master_runtime());
    let reference = view.validated_ledger().or_else(|| {
        runtime
            .as_ref()
            .and_then(|runtime| runtime.ledger_master().validated_ledger())
    });
    let Some(reference) = reference else {
        return false;
    };
    if seq > reference.header().seq {
        return false;
    }
    let found = match runtime.as_ref() {
        Some(runtime) => runtime
            .ledger_master()
            .walk_hash_by_seq_from(&reference, seq),
        None => reference.hash_of_seq(seq, &ledger::NullLedgerJournal),
    };
    match found {
        Some(found) => found == hash,
        // More than 256 ledgers back the walk reads the covering flag
        // ledger's skip list, which for a ledger loaded from disk is usually
        // not in memory (rippled acquires it). Quaxar's record of validated
        // ledgers answers instead: the ledger history's validated index,
        // then the ledger database, which holds only validated ledgers.
        None => validated_hash_by_seq(view, seq).is_some_and(|found| found == hash),
    }
}

/// The hash of the validated ledger `seq` from quaxar's validated-ledger
/// records: the ledger history's by-sequence index (populated only for
/// validated ledgers) and then the ledger database (saved validated ledgers).
fn validated_hash_by_seq<V: AppServerInfoView>(view: &V, seq: u32) -> Option<SHAMapHash> {
    let app = view.app()?;
    if let Some(runtime) = app.ledger_master_runtime()
        && let Some(ledger) = runtime
            .ledger_master()
            .ledger_history()
            .get_cached_ledger_by_seq(seq)
    {
        return Some(ledger.header().hash);
    }
    let stored = app
        .ledger_db()?
        .get_ledger_info_by_seq(seq)
        .ok()??
        .to_header()?;
    Some(stored.hash)
}

impl<V: AppServerInfoView> app::LedgerToJsonContext for RpcLedgerJsonContext<'_, V> {
    fn api_version(&self) -> u32 {
        self.api_version
    }

    fn is_validated(&self, ledger: &ledger::Ledger) -> bool {
        if !ledger.is_immutable() {
            return false;
        }
        if ledger.header().validated {
            return true;
        }
        view_is_validated_hash(self.view, ledger.header().seq, ledger.header().hash)
    }

    fn get_close_time_by_seq(&self, ledger_seq: u32) -> Option<NetClockTimePoint> {
        find_close_time_by_seq(self.view, ledger_seq)
    }

    fn network_id(&self) -> Option<u32> {
        Some(self.view.network_id())
    }

    /// rippled LedgerToJson `fillJsonTx`: `owner_funds` for an OfferCreate is
    /// `accountFunds(ledger, account, TakerGets, IgnoreFreeze, IgnoreAuth)`.
    /// Quaxar never filled it in (mainnet, 2026-11-25).
    fn account_funds(
        &self,
        ledger: &ledger::Ledger,
        account: protocol::AccountID,
        amount: &protocol::STAmount,
    ) -> Option<String> {
        let funds = |ledger: &ledger::Ledger| {
            ledger::account_funds_text(
                ledger,
                account,
                amount,
                ledger::FreezeHandling::IgnoreFreeze,
            )
            .ok()
        };
        // The owner's trust line or account root is often not in memory;
        // read it through the node store then (rippled reads through its
        // node-store-backed SHAMap).
        funds(ledger).or_else(|| {
            let app = self.view.app()?;
            funds(&app.ledger_with_node_fetcher(std::sync::Arc::new(ledger.clone())))
        })
    }
}

impl<V: AppServerInfoView> LedgerSource for ApplicationServerInfo<V> {
    fn render_selected_ledger(
        &self,
        ledger_lookup: crate::handlers::ledger_lookup::LedgerLookupLedger,
        options: LedgerFillOptions,
        api_version: u32,
    ) -> Result<JsonValue, RpcStatus> {
        if ledger_lookup.open {
            return self.render_open_ledger();
        }
        let ledger = get_ledger_obj(&self.view, ledger_lookup.seq, ledger_lookup.hash)
            .ok_or_else(|| RpcStatus::new(RpcErrorCode::LedgerNotFound))?;
        let context = RpcLedgerJsonContext {
            view: &self.view,
            api_version,
        };

        let dump_state = options.contains(LedgerFillOptions::FULL)
            || options.contains(LedgerFillOptions::DUMP_STATE);
        let dump_txs = dump_state || options.contains(LedgerFillOptions::DUMP_TXRP);
        // A recent ledger's transaction map is usually in memory: read it
        // there first. Walking it through a per-request node-store family
        // re-read every node from disk (2026-11-24 benchmark: ledger with
        // transactions 1.16x slower than rippled).
        let snapshot = if dump_txs && !dump_state {
            ledger.tx_snapshot().ok()
        } else {
            None
        };

        // State dumps, and transaction maps that are not all in memory, use
        // the family-aware path so traversal can fetch released nodes from
        // the NodeStore rather than rendering an empty map.
        if dump_txs
            && snapshot.is_none()
            && let Some(app) = self.view.app()
            && let Some(family) = build_rpc_state_family(app)
        {
            let app_fill = app::AppLedgerFill::new(&ledger, options).with_context(&context);
            return app::get_json_with_family(&app_fill, &family)
                .map_err(|_| RpcStatus::new(RpcErrorCode::Internal));
        }

        // Without a node store (standalone/test roots) the transactions are
        // read from the in-memory map; the fill renders only the entries it
        // is given.
        let snapshot = match snapshot {
            Some(snapshot) => snapshot,
            None if dump_txs => ledger.tx_snapshot().unwrap_or_default(),
            None => Vec::new(),
        };
        let entries: Vec<app::LedgerTxEntry<'_>> = snapshot
            .iter()
            .map(|(txn, meta)| app::LedgerTxEntry {
                txn: txn.as_ref(),
                meta: Some(meta),
            })
            .collect();
        let fill = AppLedgerFill::new(&ledger, options)
            .with_context(&context)
            .with_transactions(&entries);
        app_get_json(&fill).map_err(|_| RpcStatus::new(RpcErrorCode::Internal))
    }

    fn render_closed_ledger(&self) -> Result<JsonValue, RpcStatus> {
        let ledger = self
            .view
            .closed_ledger()
            .ok_or_else(|| RpcStatus::new(RpcErrorCode::LedgerNotFound))?;
        let options = LedgerFillOptions::FULL;
        let fill = AppLedgerFill::new(&ledger, options);
        app_get_json(&fill).map_err(|_| RpcStatus::new(RpcErrorCode::Internal))
    }

    fn render_open_ledger(&self) -> Result<JsonValue, RpcStatus> {
        let current = self
            .get_current_ledger()
            .ok_or_else(|| RpcStatus::new(RpcErrorCode::LedgerNotFound))?;
        let parent_hash = best_non_open_ledger(&self.view)
            .map(|ledger| ledger.header().hash.to_string())
            .unwrap_or_default();

        Ok(JsonValue::Object(BTreeMap::from([
            ("closed".to_owned(), JsonValue::Bool(false)),
            (
                "ledger_index".to_owned(),
                JsonValue::String(current.seq.to_string()),
            ),
            ("parent_hash".to_owned(), JsonValue::String(parent_hash)),
        ])))
    }
}

// --- Source trait implementations for newly wired handlers ---

impl<V: AppServerInfoView> crate::handlers::account_channels::AccountChannelsSource
    for ApplicationServerInfo<V>
{
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            account_keylet(Uint160::from_slice(account_id.data()).expect("account width")),
        )
    }
    fn read_owner_dir_page(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
        page_index: u64,
    ) -> Option<STLedgerEntry> {
        let root = owner_dir_keylet(Uint160::from_slice(account_id.data()).expect("account width"));
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            if page_index == 0 {
                root
            } else {
                page_keylet(root, page_index)
            },
        )
    }
    fn read_ledger_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(entry_index))
    }
}

impl<V: AppServerInfoView> crate::handlers::account_currencies::AccountCurrenciesSource
    for ApplicationServerInfo<V>
{
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            account_keylet(Uint160::from_slice(account_id.data()).expect("account width")),
        )
    }
    fn read_owner_dir_page(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
        page_index: u64,
    ) -> Option<STLedgerEntry> {
        let root = owner_dir_keylet(Uint160::from_slice(account_id.data()).expect("account width"));
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            if page_index == 0 {
                root
            } else {
                page_keylet(root, page_index)
            },
        )
    }
    fn read_child_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(entry_index))
    }
}

impl<V: AppServerInfoView> crate::handlers::account_offers::AccountOffersSource
    for ApplicationServerInfo<V>
{
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            account_keylet(Uint160::from_slice(account_id.data()).expect("account width")),
        )
    }
    fn read_owner_dir_page(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
        page_index: u64,
    ) -> Option<STLedgerEntry> {
        let root = owner_dir_keylet(Uint160::from_slice(account_id.data()).expect("account width"));
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            if page_index == 0 {
                root
            } else {
                page_keylet(root, page_index)
            },
        )
    }
    fn read_child_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(entry_index))
    }
}

impl<V: AppServerInfoView> crate::handlers::deposit_authorized::DepositAuthorizedSource
    for ApplicationServerInfo<V>
{
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            account_keylet(Uint160::from_slice(account_id.data()).expect("account width")),
        )
    }
    fn read_ledger_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(entry_index))
    }
    fn parent_close_time(&self, _ledger: &LedgerLookupLedger) -> u32 {
        self.view
            .closed_ledger()
            .map(|l| l.header().parent_close_time)
            .unwrap_or(0)
    }
}

impl<V: AppServerInfoView> crate::handlers::gateway_balances::GatewayBalancesSource
    for ApplicationServerInfo<V>
{
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            account_keylet(Uint160::from_slice(account_id.data()).expect("account width")),
        )
    }
    fn read_owner_dir_page(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
        page_index: u64,
    ) -> Option<STLedgerEntry> {
        let root = owner_dir_keylet(Uint160::from_slice(account_id.data()).expect("account width"));
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            if page_index == 0 {
                root
            } else {
                page_keylet(root, page_index)
            },
        )
    }
    fn read_child_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(entry_index))
    }
}

impl<V: AppServerInfoView> crate::handlers::no_ripple_check::NoRippleCheckSource
    for ApplicationServerInfo<V>
{
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            account_keylet(Uint160::from_slice(account_id.data()).expect("account width")),
        )
    }
    fn read_owner_dir_page(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
        page_index: u64,
    ) -> Option<STLedgerEntry> {
        let root = owner_dir_keylet(Uint160::from_slice(account_id.data()).expect("account width"));
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            if page_index == 0 {
                root
            } else {
                page_keylet(root, page_index)
            },
        )
    }
    fn read_child_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(entry_index))
    }
    fn transaction_fee_drops(&self, _ledger: &LedgerLookupLedger) -> u64 {
        self.view
            .closed_ledger()
            .map(|l| l.fees().base)
            .unwrap_or(10)
    }
}

impl<V: AppServerInfoView> crate::handlers::owner_info::OwnerInfoSource
    for ApplicationServerInfo<V>
{
    fn read_owner_dir_page(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
        page_index: u64,
    ) -> Option<STLedgerEntry> {
        let root = owner_dir_keylet(Uint160::from_slice(account_id.data()).expect("account width"));
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            if page_index == 0 {
                root
            } else {
                page_keylet(root, page_index)
            },
        )
    }
    fn read_child_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(entry_index))
    }
}

impl<V: AppServerInfoView> crate::handlers::validators::ValidatorsSource
    for ApplicationServerInfo<V>
{
    fn get_validators(&self) -> JsonValue {
        self.view.validators().get_json()
    }
}

impl<V: AppServerInfoView> crate::handlers::validator_list_sites::ValidatorListSitesSource
    for ApplicationServerInfo<V>
{
    /// rippled `doValidatorListSites`: `getValidatorSites().getJson()`.
    fn get_validator_list_sites(&self) -> JsonValue {
        match self.view.app() {
            Some(app) => app.validator_sites().get_json(),
            None => JsonValue::Object(BTreeMap::from([(
                "validator_sites".to_owned(),
                JsonValue::Array(Vec::new()),
            )])),
        }
    }
}

impl<V: AppServerInfoView> crate::handlers::unl_list::UnlListSource for ApplicationServerInfo<V> {
    fn for_each_listed(&self, visitor: &mut dyn FnMut(protocol::NodePublicKey, bool)) {
        self.view.validators().for_each_listed(|pk, trusted| {
            visitor(pk.to_bytes(), trusted);
        });
    }
}

impl<V: AppServerInfoView> crate::handlers::consensus_info::ConsensusInfoSource
    for ApplicationServerInfo<V>
{
    /// rippled `NetworkOPs::getConsensusInfo`: `RCLConsensus::getJson(true)`,
    /// answered by the consensus strand. Empty when consensus is not running.
    fn get_consensus_info(&self) -> JsonValue {
        self.view
            .app()
            .and_then(|app| app.consensus_info(std::time::Duration::from_secs(2)))
            .unwrap_or_else(|| JsonValue::Object(BTreeMap::new()))
    }
}

impl<V: AppServerInfoView> crate::handlers::ledger_header::LedgerHeaderSource
    for ApplicationServerInfo<V>
{
    fn ledger_header(&self, ledger: &LedgerLookupLedger) -> Option<protocol::LedgerHeader> {
        resolve_lookup_ledger(&self.view, ledger).map(|resolved| resolved.header())
    }
}

impl<V: AppServerInfoView> crate::handlers::account_nfts::AccountNFTsSource
    for ApplicationServerInfo<V>
{
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            account_keylet(Uint160::from_slice(account_id.data()).expect("account width")),
        )
    }
    fn read_nft_page(
        &self,
        ledger: &LedgerLookupLedger,
        page_key: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(page_key))
    }
    fn succ_nft_page(
        &self,
        ledger: &LedgerLookupLedger,
        key: Uint256,
        last: Uint256,
    ) -> Option<Uint256> {
        succ_lookup_ledger_key(&self.view, ledger, key, Some(last))
    }
}

impl<V: AppServerInfoView> crate::handlers::account_objects_support::AccountObjectsView
    for ApplicationServerInfo<V>
{
    fn read_entry(
        &self,
        keylet: Keylet,
    ) -> Result<Option<STLedgerEntry>, shamap::traversal::TraversalError> {
        let ledger = self
            .view
            .validated_ledger()
            .or_else(|| self.view.closed_ledger())
            .ok_or(shamap::traversal::TraversalError::MissingNode(
                basics::sha_map_hash::SHAMapHash::default(),
            ))?;
        let lookup = LedgerLookupLedger {
            hash: *ledger.header().hash.as_uint256(),
            seq: ledger.header().seq,
            open: false,
        };
        Ok(read_lookup_ledger_entry(&self.view, &lookup, keylet))
    }
    fn succ_key(
        &self,
        key: Uint256,
        last: Option<Uint256>,
    ) -> Result<Option<Uint256>, shamap::traversal::TraversalError> {
        let ledger = self
            .view
            .validated_ledger()
            .or_else(|| self.view.closed_ledger())
            .ok_or(shamap::traversal::TraversalError::MissingNode(
                basics::sha_map_hash::SHAMapHash::default(),
            ))?;
        let lookup = LedgerLookupLedger {
            hash: *ledger.header().hash.as_uint256(),
            seq: ledger.header().seq,
            open: false,
        };
        Ok(succ_lookup_ledger_key(&self.view, &lookup, key, last))
    }

    fn read_entry_at(
        &self,
        ledger: &LedgerLookupLedger,
        keylet: Keylet,
    ) -> Result<Option<STLedgerEntry>, shamap::traversal::TraversalError> {
        Ok(read_lookup_ledger_entry(&self.view, ledger, keylet))
    }

    fn succ_key_at(
        &self,
        ledger: &LedgerLookupLedger,
        key: Uint256,
        last: Option<Uint256>,
    ) -> Result<Option<Uint256>, shamap::traversal::TraversalError> {
        Ok(succ_lookup_ledger_key(&self.view, ledger, key, last))
    }
}

impl<V: AppServerInfoView> crate::handlers::book_changes::BookChangesSource
    for ApplicationServerInfo<V>
{
    fn book_changes_ledger(
        &self,
        ledger_lookup: LedgerLookupLedger,
    ) -> Option<crate::handlers::book_changes::BookChangesLedger> {
        let resolved = resolve_lookup_ledger(&self.view, &ledger_lookup)?;
        let ledger_time = resolved.header().close_time;

        // rippled computeBookChanges walks every transaction of the ledger.
        // An older ledger's transaction map is usually not in memory, and
        // the memory-only walk then saw no transactions and reported no
        // changes (mainnet ledger 108548865, 2026-11-24). Read through the
        // node store; without one, use the in-memory walk.
        // The in-memory walk errors (it does not return a partial list) when
        // a node is not loaded; only then read through the node store.
        let snapshot = match resolved.tx_snapshot() {
            Ok(snapshot) => snapshot,
            Err(_) => self
                .view
                .app()
                .and_then(build_rpc_state_family)
                .and_then(|family| resolved.tx_snapshot_with_family(&family).ok())?,
        };
        let transactions = snapshot
            .into_iter()
            .map(
                |(tx, meta)| crate::handlers::book_changes::BookChangesTransaction {
                    txn: (*tx).clone(),
                    meta,
                },
            )
            .collect();

        Some(crate::handlers::book_changes::BookChangesLedger {
            ledger_time,
            transactions,
        })
    }
}

impl<V: AppServerInfoView> crate::handlers::book_offers::BookOffersSource
    for ApplicationServerInfo<V>
{
    /// rippled `doBookOffers`: `getJobCountGE(JtClient) > 200`; the count
    /// includes RPC requests waiting for a handler lane.
    fn client_job_count_gt(&self, threshold: u32) -> bool {
        crate::state::request_load::client_job_count_with_waiting_rpc(
            self.view.job_queue().job_count_ge(JobType::JtClient),
        ) > threshold
    }
}

impl<V: AppServerInfoView> crate::handlers::get_counts::GetCountsSource
    for ApplicationServerInfo<V>
{
    fn use_tx_tables(&self) -> bool {
        false
    }
    fn db_kb_total(&self) -> u64 {
        0
    }
    fn db_kb_ledger(&self) -> u64 {
        0
    }
    fn db_kb_transaction(&self) -> u64 {
        0
    }
    fn local_tx_count(&self) -> usize {
        0
    }
    fn write_load(&self) -> JsonValue {
        JsonValue::Null
    }
    fn historical_perminute(&self) -> i64 {
        0
    }
    fn sle_hit_rate(&self) -> JsonValue {
        JsonValue::Null
    }
    fn ledger_hit_rate(&self) -> JsonValue {
        JsonValue::Null
    }
    fn accepted_ledger_cache_size(&self) -> u64 {
        self.view
            .app()
            .map(|app| app.accepted_ledger_cache().get_cache_size() as u64)
            .unwrap_or(0)
    }
    fn accepted_ledger_cache_hit_rate(&self) -> JsonValue {
        JsonValue::Null
    }
    fn fullbelow_size(&self) -> i64 {
        self.view
            .app()
            .map(|app| app.full_below_cache_size() as i64)
            .unwrap_or(0)
    }
    fn treenode_cache_size(&self) -> u64 {
        self.view
            .app()
            .and_then(|app| app.shared_tree_cache())
            .map(|cache| cache.get_cache_size() as u64)
            .unwrap_or(0)
    }
    fn treenode_cache_capacity_entries(&self) -> u64 {
        self.view
            .app()
            .and_then(|app| app.shared_tree_cache())
            .map(|cache| cache.total_capacity() as u64)
            .unwrap_or(0)
    }
    fn treenode_track_size(&self) -> u64 {
        self.view
            .app()
            .and_then(|app| app.shared_tree_cache())
            .map(|cache| cache.get_track_size() as u64)
            .unwrap_or(0)
    }
    fn held_tree_reachable(&self) -> Option<(u64, u64)> {
        let roots = self.view.app()?.held_ledger_tree_roots();
        Some(shamap::tree_node::count_resident_reachable(roots.iter()))
    }
    fn add_node_store_counts(&self, json: &mut BTreeMap<String, JsonValue>) {
        let Some(app) = self.view.app() else {
            return;
        };
        let memory = shamap::tree_node::shamap_memory_stats();
        for (name, value) in [
            ("shamap_allocated_inner_nodes", memory.allocated_inner_nodes),
            ("shamap_allocated_leaf_nodes", memory.allocated_leaf_nodes),
            ("shamap_active_inner_nodes", memory.active_inner_nodes),
            ("shamap_active_leaf_nodes", memory.active_leaf_nodes),
            ("shamap_allocated_child_slots", memory.allocated_child_slots),
            ("shamap_loaded_child_links", memory.loaded_child_links),
            ("shamap_allocated_items", memory.allocated_items),
            ("shamap_allocated_item_bytes", memory.allocated_item_bytes),
            ("shamap_structural_bytes", memory.structural_bytes),
        ] {
            json.insert(name.to_owned(), JsonValue::Unsigned(value));
        }

        let profile =
            app::NodeSizeResourceProfile::for_node_size(app.status_rpc_node_size().as_deref());
        json.insert(
            "treenode_cache_target_size".to_owned(),
            JsonValue::Unsigned(
                app.shared_tree_cache()
                    .map_or(profile.tree_cache_size, |cache| cache.target_size())
                    as u64,
            ),
        );
        json.insert(
            "treenode_cache_configured_size".to_owned(),
            JsonValue::Unsigned(profile.tree_cache_size as u64),
        );
        json.insert(
            "treenode_cache_target_age_seconds".to_owned(),
            JsonValue::Signed(profile.tree_cache_age_seconds),
        );
        json.insert(
            "ledger_cache_target_size".to_owned(),
            JsonValue::Unsigned(profile.ledger_history_cache_size as u64),
        );
        json.insert(
            "ledger_cache_target_age_seconds".to_owned(),
            JsonValue::Signed(profile.ledger_history_cache_age_seconds),
        );
        json.insert(
            "acquisition_max_sessions".to_owned(),
            JsonValue::Unsigned(profile.acquisition_max_sessions as u64),
        );

        let Some(node_store) = app.node_store().as_ref() else {
            return;
        };

        json.insert(
            "node_store".to_owned(),
            JsonValue::String(node_store.kind().to_owned()),
        );
        match node_store {
            app::SHAMapStoreNodeStore::Single(database) => {
                json.insert(
                    "node_db_earliest_seq".to_owned(),
                    JsonValue::Unsigned(u64::from(database.earliest_ledger_seq())),
                );
                database.add_counts_json(json);
            }
        }

        // Pruned (fjall) store progress, when that path is active.
        if let Some(metrics) = app
            .shamap_store_service()
            .and_then(|service| service.component().pruned_metrics())
        {
            if let Some(claimed) = metrics.claimed_seq {
                json.insert(
                    "pruned_claimed_seq".to_owned(),
                    JsonValue::Unsigned(u64::from(claimed)),
                );
            }
            json.insert(
                "pruned_to".to_owned(),
                JsonValue::Unsigned(u64::from(metrics.pruned_to)),
            );
            json.insert(
                "pruned_retained_floor".to_owned(),
                JsonValue::Unsigned(u64::from(metrics.retained_floor)),
            );
            json.insert(
                "pruned_unclaimed".to_owned(),
                JsonValue::Unsigned(metrics.unclaimed as u64),
            );
            json.insert(
                "pruned_verify_last_ok".to_owned(),
                JsonValue::Bool(metrics.verify_last_ok),
            );
        }
    }
}

impl<V: AppServerInfoView> crate::handlers::print::PrintSource for ApplicationServerInfo<V> {
    fn print_json(&self, path: Option<&str>) -> JsonValue {
        // rippled writes the Application property tree ("app"), with the
        // overlay as its "peers" child. quaxar reports the peers section's
        // manifest intake counters (rippled 3.5.0 1d952bdc29); the rest of
        // the tree is not ported.
        let Some(metrics) = self.view.app().and_then(|app| {
            app.overlay_runtime().map(|overlay_rt| {
                overlay_rt
                    .overlay()
                    .queued_inbound()
                    .manifest_intake()
                    .metrics()
            })
        }) else {
            return JsonValue::Object(BTreeMap::new());
        };
        let peers = JsonValue::Object(BTreeMap::from([
            (
                "manifest_queue_peak_size".to_owned(),
                JsonValue::Unsigned(metrics.queue_peak_size as u64),
            ),
            (
                "manifest_overflow_drops".to_owned(),
                JsonValue::Unsigned(metrics.overflow_drops),
            ),
            (
                "manifest_dead_peer_drops".to_owned(),
                JsonValue::Unsigned(metrics.dead_peer_drops),
            ),
            (
                "manifest_per_peer_cap_hits".to_owned(),
                JsonValue::Unsigned(metrics.per_peer_cap_hits),
            ),
        ]));
        match path {
            None => JsonValue::Object(BTreeMap::from([(
                "app".to_owned(),
                JsonValue::Object(BTreeMap::from([("peers".to_owned(), peers)])),
            )])),
            Some("peers") => JsonValue::Object(BTreeMap::from([("peers".to_owned(), peers)])),
            Some(_) => JsonValue::Object(BTreeMap::new()),
        }
    }
}

impl<V: AppServerInfoView> crate::handlers::validator_info::ValidatorInfoSource
    for ApplicationServerInfo<V>
{
    fn get_validation_public_key(&self) -> Option<protocol::NodePublicKey> {
        self.view.validation_public_key().map(|pk| pk.to_bytes())
    }
    fn get_master_key(
        &self,
        validation_public_key: protocol::NodePublicKey,
    ) -> protocol::NodePublicKey {
        let pk = protocol::PublicKey::from_bytes(validation_public_key);
        self.view.validators().master_key(pk).to_bytes()
    }
    // rippled doValidatorInfo: manifest, seq and domain from
    // getValidatorManifests().
    fn get_manifest_blob(&self, master_key: protocol::NodePublicKey) -> Option<Vec<u8>> {
        ManifestSource::get_manifest_blob(self, master_key)
    }
    fn get_manifest_sequence(&self, master_key: protocol::NodePublicKey) -> Option<u32> {
        ManifestSource::get_manifest_sequence(self, master_key)
    }
    fn get_manifest_domain(&self, master_key: protocol::NodePublicKey) -> Option<String> {
        ManifestSource::get_manifest_domain(self, master_key)
    }
}

impl<V: AppServerInfoView> crate::nft::nft_offers::NFTOffersSource for ApplicationServerInfo<V> {
    fn read_directory_page(
        &self,
        ledger: &LedgerLookupLedger,
        page_key: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(page_key))
    }
    fn read_nft_offer(
        &self,
        ledger: &LedgerLookupLedger,
        offer_key: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(offer_key))
    }
}

fn book_page_amount_as_number(amount: &protocol::STAmount) -> RuntimeNumber {
    if amount.native() {
        RuntimeNumber::from(amount.xrp())
    } else if amount.holds_mpt_issue() {
        RuntimeNumber::from(amount.mpt())
    } else {
        RuntimeNumber::from(amount.iou())
    }
}

/// Same as `min(taker_pays, multiply(funded, rate, taker_pays.asset()))`,
/// but compare the Number product before materializing it as an amount. This
/// keeps a fully-funded native TakerPays from attempting an unrepresentable
/// intermediate product.
fn funded_taker_pays(
    taker_pays: &protocol::STAmount,
    taker_gets_funded: &protocol::STAmount,
    rate: &protocol::STAmount,
) -> protocol::STAmount {
    let product = book_page_amount_as_number(taker_gets_funded) * book_page_amount_as_number(rate);
    if product >= book_page_amount_as_number(taker_pays) {
        return taker_pays.clone();
    }

    protocol::to_amount_from_number::<protocol::STAmount>(
        taker_pays.asset(),
        product,
        basics::number::get_rounding_mode(),
    )
    .expect("funded book amount below taker pays must be representable")
}

/// rippled `getBookPage` `saOwnerFundsLimit` for an offer charged a transfer
/// fee (rippled #7334, dc3bd9cf00, needed by #8213). An MPT balance is the raw
/// int64, so `divide`, which scales an IOU mantissa by 1e17, can leave u64
/// range; rippled uses `mulRatio(funds, parity, rate, roundUp = false)`
/// instead, which cannot overflow because `rate > parity`. Rounded down, so
/// reported liquidity is never overstated.
fn book_page_owner_funds_limit(
    owner_funds: &protocol::STAmount,
    offer_rate: protocol::Rate,
) -> protocol::STAmount {
    match owner_funds.asset() {
        asset @ protocol::Asset::MPTIssue(_) => protocol::mpt_amount::mul_ratio(
            owner_funds.mpt(),
            protocol::PARITY_RATE.value,
            offer_rate.value,
            false,
        )
        .map(|mpt| protocol::to_st_amount_with_asset(mpt, asset))
        .unwrap_or_else(|_| owner_funds.clone()),
        protocol::Asset::Issue(_) => protocol::divide_rate(owner_funds, offer_rate),
    }
}

/// rippled `getBookPage` `saOwnerPays`: what the owner pays for this offer,
/// charged against the running balance for the owner's later offers.
/// rippled #8213 (04eca6d6c3): an MPT owner's fee-grossed cost is rounded up
/// (`mulRatio(.., roundUp = true)`), as BookStep rounds it; `multiply` rounds
/// to nearest and left one unit per offer over-reported to the next offer.
/// It cannot overflow: `taker_gets_funded <= floor(owner_funds / rate)`.
fn book_page_owner_pays(
    owner_funds: &protocol::STAmount,
    taker_gets_funded: &protocol::STAmount,
    offer_rate: protocol::Rate,
) -> protocol::STAmount {
    if offer_rate == protocol::PARITY_RATE {
        return taker_gets_funded.clone();
    }
    let grossed = match owner_funds.asset() {
        asset @ protocol::Asset::MPTIssue(_) => protocol::mpt_amount::mul_ratio(
            taker_gets_funded.mpt(),
            offer_rate.value,
            protocol::PARITY_RATE.value,
            true,
        )
        .map(|mpt| protocol::to_st_amount_with_asset(mpt, asset))
        .unwrap_or_else(|_| owner_funds.clone()),
        protocol::Asset::Issue(_) => protocol::multiply_rate(taker_gets_funded, offer_rate),
    };
    std::cmp::min(owner_funds.clone(), grossed)
}

impl<V: AppServerInfoView> crate::handlers::book_offers::BookOffersRuntime
    for ApplicationServerInfo<V>
{
    fn get_book_page(
        &self,
        ledger: &LedgerLookupLedger,
        book: protocol::Book,
        _taker: AccountID,
        _proof: bool,
        limit: u32,
        _marker: JsonValue,
        result: &mut JsonValue,
    ) {
        use protocol::{
            JsonOptions, Keylet, LedgerEntryType, get_book_base, get_field_by_symbol,
            get_quality_next,
        };

        let offers_array = JsonValue::Array(Vec::new());
        let JsonValue::Object(obj) = result else {
            *result = JsonValue::Object(std::collections::BTreeMap::from([(
                "offers".to_owned(),
                offers_array,
            )]));
            return;
        };

        // rippled RPC::getBookPage walks the ledger selected by lookupLedger,
        // not the validated ledger: historical `ledger_index` requests must
        // see that ledger's book.
        let Some(ledger) = resolve_lookup_ledger(&self.view, ledger) else {
            obj.insert("offers".to_owned(), offers_array);
            return;
        };
        let book_base = get_book_base(book);
        let book_end = get_quality_next(book_base);
        let mut tip_index = book_base;
        let mut remaining = limit.min(256);
        let mut offers = Vec::new();
        let mut owner_balances = BTreeMap::<AccountID, protocol::STAmount>::new();
        let asset_is_global_frozen = |asset: protocol::Asset| match asset {
            protocol::Asset::Issue(issue) if issue.native() => false,
            protocol::Asset::Issue(issue) => Uint160::from_slice(issue.issuer().data())
                .and_then(|issuer| {
                    ledger::account_root_helpers::is_global_frozen(ledger.as_ref(), issuer).ok()
                })
                .unwrap_or(false),
            protocol::Asset::MPTIssue(issue) => {
                ledger::mptoken_helpers::is_global_frozen_mpt(ledger.as_ref(), &issue)
                    .unwrap_or(false)
            }
        };
        let global_freeze = asset_is_global_frozen(book.out) || asset_is_global_frozen(book.r#in);
        let transfer_rate = match book.out {
            protocol::Asset::Issue(issue) if issue.native() => protocol::PARITY_RATE,
            protocol::Asset::Issue(issue) => Uint160::from_slice(issue.issuer().data())
                .and_then(|issuer| {
                    ledger::account_root_helpers::transfer_rate(ledger.as_ref(), issuer).ok()
                })
                .map(protocol::Rate::new)
                .unwrap_or(protocol::PARITY_RATE),
            protocol::Asset::MPTIssue(issue) => {
                ledger::mptoken_helpers::transfer_rate_mpt(ledger.as_ref(), issue.mpt_id())
                    .unwrap_or(protocol::PARITY_RATE)
            }
        };

        // Quality directories are consecutive keys in [book_base, book_end):
        // read them with forward walks of the state map (batched) instead of a
        // successor search plus a lookup per directory.
        let mut directories = std::collections::VecDeque::<STLedgerEntry>::new();
        while remaining > 0 {
            if directories.is_empty() {
                let want = usize::try_from(remaining).unwrap_or(1).clamp(1, 64);
                match ledger.state_entries_after(tip_index, want) {
                    Ok(batch) => directories.extend(batch),
                    Err(_) => {
                        // Unresolvable node: fall back to the per-step path.
                        let Ok(Some(key)) = ledger.succ(tip_index, Some(book_end)) else {
                            break;
                        };
                        let Ok(Some(sle)) =
                            ledger.read(Keylet::new(LedgerEntryType::DirectoryNode, key))
                        else {
                            break;
                        };
                        directories.push_back(sle);
                    }
                }
            }
            let Some(dir_sle) = directories.pop_front() else {
                break;
            };
            let next = *dir_sle.key();
            // Same stopping rules as succ(tip, book_end) + read(DirectoryNode).
            if next >= book_end || dir_sle.get_type() != LedgerEntryType::DirectoryNode {
                break;
            }

            // rippled getBookPage walks every page of the quality directory
            // (cdirFirst/cdirNext follow sfIndexNext): a page holds at most
            // 32 entries, so a crowded price level spans several pages.
            let root_keylet = Keylet::new(LedgerEntryType::DirectoryNode, next);
            let mut offer_indexes: Vec<Uint256> = Vec::new();
            let mut page = dir_sle;
            loop {
                offer_indexes.extend(
                    page.get_field_v256(get_field_by_symbol("sfIndexes"))
                        .value()
                        .iter()
                        .copied(),
                );
                let next_page = page.get_field_u64(get_field_by_symbol("sfIndexNext"));
                if next_page == 0
                    || u64::try_from(offer_indexes.len()).unwrap_or(u64::MAX)
                        >= u64::from(remaining)
                {
                    break;
                }
                let Ok(Some(next_sle)) = ledger.read(protocol::page_keylet(root_keylet, next_page))
                else {
                    break;
                };
                page = next_sle;
            }
            for &offer_index in &offer_indexes {
                if remaining == 0 {
                    break;
                }
                let offer_keylet = Keylet::new(LedgerEntryType::Offer, offer_index);
                let Ok(Some(offer_sle)) = ledger.read(offer_keylet) else {
                    continue;
                };

                // Computed keys merged into the offer object (same order of
                // insertion as before; later inserts win).
                let mut offer_extras: Vec<(&str, JsonValue)> = Vec::with_capacity(5);
                {
                    offer_extras.push(("index", JsonValue::String(offer_index.to_string())));

                    // Compute quality from directory key (reference getQuality)
                    let quality_bytes = &next.data()[24..32];
                    let quality_u64 =
                        u64::from_be_bytes(quality_bytes.try_into().unwrap_or([0; 8]));
                    let dir_rate = protocol::amount_from_quality(quality_u64);
                    offer_extras.push(("quality", JsonValue::String(dir_rate.text())));

                    // Compute owner_funds: read owner's balance for the TakerGets asset.
                    let owner = offer_sle.get_account_id(get_field_by_symbol("sfAccount"));
                    let taker_gets = offer_sle.get_field_amount(get_field_by_symbol("sfTakerGets"));
                    let taker_pays = offer_sle.get_field_amount(get_field_by_symbol("sfTakerPays"));
                    let mut zero_out = taker_gets.clone();
                    zero_out.clear_with_asset(book.out);
                    let mut first_owner_offer = true;
                    let mut owner_funds = if book.out.issuer() == owner {
                        match book.out {
                            protocol::Asset::Issue(_) => taker_gets.clone(),
                            protocol::Asset::MPTIssue(issue) => {
                                if let Some(balance) = owner_balances.get(&owner) {
                                    first_owner_offer = false;
                                    balance.clone()
                                } else {
                                    ledger::mptoken_helpers::issuer_funds_to_self_issue(
                                        ledger.as_ref(),
                                        &issue,
                                    )
                                    .unwrap_or_else(|_| zero_out.clone())
                                }
                            }
                        }
                    } else if global_freeze {
                        zero_out.clone()
                    } else if let Some(balance) = owner_balances.get(&owner) {
                        first_owner_offer = false;
                        balance.clone()
                    } else {
                        let funds = ledger::account_funds(
                            ledger.as_ref(),
                            owner,
                            &taker_gets,
                            ledger::FreezeHandling::ZeroIfFrozen,
                        )
                        .unwrap_or_else(|_| zero_out.clone());
                        if funds < zero_out {
                            zero_out.clone()
                        } else {
                            funds
                        }
                    };

                    let owner_funds_before = owner_funds.clone();
                    let mut owner_funds_limit = owner_funds.clone();
                    let mut offer_rate = protocol::PARITY_RATE;
                    if transfer_rate != protocol::PARITY_RATE
                        && _taker != book.out.issuer()
                        && book.out.issuer() != owner
                    {
                        offer_rate = transfer_rate;
                        owner_funds_limit = book_page_owner_funds_limit(&owner_funds, offer_rate);
                    }

                    let taker_gets_funded = if owner_funds_limit >= taker_gets {
                        taker_gets.clone()
                    } else {
                        offer_extras.push((
                            "taker_gets_funded",
                            owner_funds_limit.json(JsonOptions::NONE),
                        ));
                        let pays_funded =
                            funded_taker_pays(&taker_pays, &owner_funds_limit, &dir_rate);
                        offer_extras
                            .push(("taker_pays_funded", pays_funded.json(JsonOptions::NONE)));
                        owner_funds_limit
                    };

                    let owner_pays =
                        book_page_owner_pays(&owner_funds, &taker_gets_funded, offer_rate);
                    owner_funds -= owner_pays;
                    owner_balances.insert(owner, owner_funds.clone());

                    if first_owner_offer {
                        offer_extras
                            .push(("owner_funds", JsonValue::String(owner_funds_before.text())));
                    }
                }
                offers.push(protocol::json_writer::ledger_entry_json_extended(
                    &offer_sle,
                    offer_extras,
                ));
                remaining -= 1;
            }

            tip_index = next;
        }

        obj.insert("offers".to_owned(), JsonValue::Array(offers));
    }
}

impl<V: AppServerInfoView + Sync> crate::handlers::ledger_data::LedgerDataSource
    for ApplicationServerInfo<V>
{
    fn resolve_ledger_data(
        &self,
        ledger: &LedgerLookupLedger,
        binary: bool,
        marker: Option<Uint256>,
        limit: i64,
        type_filter: LedgerEntryType,
    ) -> Result<crate::handlers::ledger_data::LedgerDataResolved, crate::status::RpcStatus> {
        let mut options = ledger::LedgerFillOptions::new(0);
        if binary {
            options |= ledger::LedgerFillOptions::BINARY;
        }
        // The header only; the handler sets ledger_index for the request's
        // API version.
        let ledger_json = self.render_selected_ledger(*ledger, options, 2)?;
        let mut entries = Vec::new();
        let remaining = limit;

        if resolve_lookup_ledger(&self.view, ledger).is_none() {
            return Err(crate::status::RpcStatus::new(
                crate::status::RpcErrorCode::LedgerNotFound,
            ));
        }
        // `doLedgerData` in rippled walks `sles.upperBound(marker)` and stops
        // before the first node beyond the requested page.  Do the same here.
        // Building an index/cache of every SLE before applying `limit` made a
        // cold `limit: 1` request scan and serialize the entire ledger.
        //
        // The page budget intentionally decrements *before* applying the type
        // filter.  That seemingly unusual ordering is rippled's observable
        // cursor contract: type-filtered queries advance through ledger keys,
        // not just matching entries.
        let mut cursor = marker.unwrap_or_default();
        let mut remaining = remaining;
        let mut next_marker = None;

        // Fast path: one forward walk of the closed/validated state map for
        // the whole page (plus the look-ahead entry that sets the marker).
        // Falls back to the per-entry successor/read loop for the open
        // ledger, missing nodes, or anything the walk cannot resolve.
        let page_batch = (!ledger.open)
            .then(|| resolve_lookup_ledger(&self.view, ledger))
            .flatten()
            .and_then(|resolved| {
                let want = usize::try_from(remaining.max(0)).unwrap_or(0) + 1;
                let batch = resolved.state_entries_after(cursor, want).ok()?;
                // A short batch is only trusted when it is the true end of the
                // map; otherwise let the tolerant loop decide.
                (batch.len() == want
                    || resolved
                        .succ(batch.last().map_or(cursor, |sle| *sle.key()), None)
                        .ok()?
                        .is_none())
                .then_some(batch)
            });
        let mut page_batch = page_batch.map(Vec::into_iter);
        let mut next_entry = |cursor: Uint256| -> Option<(Uint256, STLedgerEntry)> {
            if let Some(batch) = page_batch.as_mut() {
                return batch.next().map(|sle| (*sle.key(), sle));
            }
            let next_key = succ_lookup_ledger_key(&self.view, ledger, cursor, None)?;
            // A successor returned by a complete ledger must be readable.
            // Preserve the old tolerant behavior for a transient missing
            // node, but never advance past it: otherwise a page could
            // silently omit state.
            let sle = read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(next_key))?;
            Some((next_key, sle))
        };

        while let Some((next_key, sle)) = next_entry(cursor) {
            if remaining <= 0 {
                let mut resume_before = next_key;
                resume_before.decrement();
                next_marker = Some(resume_before);
                break;
            }
            remaining -= 1;
            cursor = next_key;

            if type_filter != LedgerEntryType::Any && sle.get_type() != type_filter {
                continue;
            }

            let binary_data = if binary {
                let mut serializer = Serializer::new(256);
                sle.add(&mut serializer);
                Arc::<[u8]>::from(serializer.data().to_vec())
            } else {
                Arc::<[u8]>::from([])
            };
            let json = if binary {
                JsonValue::Null
            } else {
                protocol::json_writer::ledger_entry_json(&sle)
            };

            entries.push(crate::handlers::ledger_data::LedgerDataEntry {
                key: next_key,
                entry_type: sle.get_type(),
                json,
                binary: binary_data,
            });
        }

        Ok(crate::handlers::ledger_data::LedgerDataResolved {
            base_json: JsonValue::Object(BTreeMap::new()),
            ledger_json,
            entries,
            marker: next_marker,
            pre_rendered: None,
        })
    }
}

impl<V: AppServerInfoView> crate::state::feature::FeatureSource for ApplicationServerInfo<V> {
    fn feature_table_json(&self, is_admin: bool) -> JsonValue {
        self.view.amendment_status().feature_table_json(is_admin)
    }
    fn feature_json(&self, feature: Uint256, is_admin: bool) -> Option<JsonValue> {
        self.view.amendment_status().feature_json(feature, is_admin)
    }
    fn veto_feature(&self, feature: Uint256) {
        // rippled AmendmentTable::veto: saved to wallet.db FeatureVotes.
        self.view.amendment_status().veto(feature);
    }
    fn unveto_feature(&self, feature: Uint256) {
        // rippled AmendmentTable::unVeto: a rejected amendment becomes
        // accepted (also for DefaultNo amendments), saved to wallet.db.
        self.view.amendment_status().unveto(feature);
    }
    fn majority_timestamps(&self) -> BTreeMap<Uint256, i64> {
        self.view.amendment_status().majority_timestamps()
    }
}

impl<V: AppServerInfoView> crate::commands::fetch_info::FetchInfoSource
    for ApplicationServerInfo<V>
{
    fn clear_ledger_fetch(&self) {
        if let Some(inbound) = self
            .view
            .app()
            .and_then(|app| app.ledger_master_runtime())
            .and_then(|runtime| runtime.inbound_ledgers.lock().ok()?.clone())
        {
            inbound.clear_failures();
        }
    }

    fn get_ledger_fetch_info(&self) -> JsonValue {
        self.view
            .app()
            .and_then(|app| app.ledger_master_runtime())
            .and_then(|runtime| runtime.inbound_ledgers.lock().ok()?.clone())
            .map(|inbound| inbound.fetch_info_bounded(16))
            .unwrap_or_else(|| JsonValue::Object(BTreeMap::new()))
    }
}

impl<V: AppServerInfoView> crate::amm::amm_info::AmmInfoSource for ApplicationServerInfo<V> {
    fn read_account_root(
        &self,
        ledger: &LedgerLookupLedger,
        account_id: AccountID,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(
            &self.view,
            ledger,
            account_keylet(Uint160::from_slice(account_id.data()).expect("account width")),
        )
    }
    fn read_ledger_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(entry_index))
    }

    fn parent_close_time(&self, ledger: &LedgerLookupLedger) -> u32 {
        if ledger.open {
            if let Some(open) = self.view.app().map(|app| app.open_ledger().current())
                && open.ledger_current_index == ledger.seq
                && open.close_time_resolution != 0
            {
                return open.parent_close_time;
            }

            // Bootstrap-only fallback for sources without a live ApplicationRoot.
            return [
                self.view.closed_ledger(),
                self.view.published_ledger(),
                self.view.validated_ledger(),
            ]
            .into_iter()
            .flatten()
            .filter(|candidate| candidate.header().seq.saturating_add(1) == ledger.seq)
            .max_by_key(|candidate| candidate.header().seq)
            .map(|parent| parent.header().close_time)
            .unwrap_or(0);
        }

        resolve_lookup_ledger(&self.view, ledger)
            .map(|resolved| resolved.header().parent_close_time)
            .unwrap_or(0)
    }
}

impl<V: AppServerInfoView> crate::handlers::vault_info::VaultInfoSource
    for ApplicationServerInfo<V>
{
    fn read_ledger_entry(
        &self,
        ledger: &LedgerLookupLedger,
        entry_index: Uint256,
    ) -> Option<STLedgerEntry> {
        read_lookup_ledger_entry(&self.view, ledger, unchecked_keylet(entry_index))
    }
}

impl<V: AppServerInfoView> crate::state::tx_reduce_relay::TxReduceRelaySource
    for ApplicationServerInfo<V>
{
    fn tx_metrics_json(&self) -> JsonValue {
        JsonValue::Object(BTreeMap::new())
    }
}

impl<V: AppServerInfoView> crate::handlers::get_aggregate_price::AggregatePriceSource
    for ApplicationServerInfo<V>
{
    fn read_oracle(
        &self,
        account: &str,
        document_id: u32,
    ) -> Option<crate::handlers::get_aggregate_price::OracleData> {
        let ledger = self
            .view
            .validated_ledger()
            .or_else(|| self.view.closed_ledger())?;
        let account_id = protocol::parse_base58_account_id(account)?;
        let keylet = protocol::oracle_keylet(Uint160::from_void(account_id.data()), document_id);
        let sle = ledger.read(keylet).ok().flatten()?;
        let last_update_time = sle.get_field_u32(protocol::get_field_by_symbol("sfLastUpdateTime"));
        let price_data_series_arr =
            sle.get_field_array(protocol::get_field_by_symbol("sfPriceDataSeries"));
        let mut entries = Vec::new();
        for entry in price_data_series_arr.iter() {
            let base_asset = protocol::currency_to_string(
                entry
                    .get_field_currency(protocol::get_field_by_symbol("sfBaseAsset"))
                    .currency(),
            );
            let quote_asset = protocol::currency_to_string(
                entry
                    .get_field_currency(protocol::get_field_by_symbol("sfQuoteAsset"))
                    .currency(),
            );
            let asset_price =
                if entry.is_field_present(protocol::get_field_by_symbol("sfAssetPrice")) {
                    Some(entry.get_field_u64(protocol::get_field_by_symbol("sfAssetPrice")))
                } else {
                    None
                };
            let scale = if entry.is_field_present(protocol::get_field_by_symbol("sfScale")) {
                entry.get_field_u8(protocol::get_field_by_symbol("sfScale"))
            } else {
                0
            };
            entries.push(crate::handlers::get_aggregate_price::PriceDataEntry {
                base_asset,
                quote_asset,
                asset_price,
                scale,
            });
        }
        Some(crate::handlers::get_aggregate_price::OracleData {
            last_update_time,
            price_data_series: entries,
        })
    }
}

impl<V: AppServerInfoView> crate::commands::black_list::BlackListSource
    for ApplicationServerInfo<V>
{
    /// rippled `doBlackList`: `app.getResourceManager().getJson()`.
    fn black_list_json(&self) -> JsonValue {
        self.view.app().map_or_else(
            || JsonValue::Object(BTreeMap::new()),
            crate::commands::black_list::BlackListSource::black_list_json,
        )
    }

    /// rippled `doBlackList`: `app.getResourceManager().getJson(threshold)`.
    fn black_list_json_with_threshold(&self, threshold: i64) -> JsonValue {
        self.view.app().map_or_else(
            || JsonValue::Object(BTreeMap::new()),
            |app| {
                crate::commands::black_list::BlackListSource::black_list_json_with_threshold(
                    app, threshold,
                )
            },
        )
    }
}

#[cfg(test)]
mod manifest_rpc_tests {
    use super::ApplicationServerInfo;
    use app::ApplicationRoot;
    use protocol::{JsonValue, KeyType, get_field_by_symbol};

    /// A signed manifest with a domain, built as the validator-keys tool does.
    fn signed_manifest(domain: &str) -> (protocol::PublicKey, protocol::PublicKey, Vec<u8>) {
        let master =
            protocol::generate_root_secret_key(KeyType::Secp256k1, &protocol::seed::random_seed())
                .expect("master");
        let eph =
            protocol::generate_root_secret_key(KeyType::Secp256k1, &protocol::seed::random_seed())
                .expect("ephemeral");
        let master_pk = protocol::derive_public_key(KeyType::Secp256k1, &master).expect("pk");
        let eph_pk = protocol::derive_public_key(KeyType::Secp256k1, &eph).expect("pk");
        let mut st = protocol::STObject::new(protocol::sf_generic());
        st.set_field_u32(get_field_by_symbol("sfSequence"), 3);
        st.set_field_vl(get_field_by_symbol("sfPublicKey"), master_pk.as_bytes());
        st.set_field_vl(get_field_by_symbol("sfSigningPubKey"), eph_pk.as_bytes());
        st.set_field_vl(get_field_by_symbol("sfDomain"), domain.as_bytes());
        let signing = |st: &protocol::STObject| {
            let mut s = protocol::Serializer::default();
            s.add32_prefix(protocol::HashPrefix::Manifest);
            st.add_without_signing_fields(&mut s);
            s.data().to_vec()
        };
        let sig = protocol::sign::sign(&eph_pk, &eph, &signing(&st)).expect("sign");
        st.set_field_vl(get_field_by_symbol("sfSignature"), &sig);
        let msig = protocol::sign::sign(&master_pk, &master, &signing(&st)).expect("sign");
        st.set_field_vl(get_field_by_symbol("sfMasterSignature"), &msig);
        (master_pk, eph_pk, st.get_serializer().data().to_vec())
    }

    /// rippled doManifest / doValidatorInfo read the manifest cache. Before
    /// this, both RPCs returned no manifest, seq or domain on mainnet.
    #[test]
    fn manifest_and_validator_info_report_the_cached_manifest() {
        let mut root = ApplicationRoot::new(0).expect("root");
        let (master, ephemeral, blob) = signed_manifest("quaxar.xyz");
        let manifest = app::state::manifest::deserialize_manifest(&blob).expect("manifest");
        assert_ne!(
            root.manifest_cache().apply_manifest(manifest),
            app::state::manifest::ManifestDisposition::Invalid
        );
        root.set_validation_public_key(ephemeral);
        let source = ApplicationServerInfo::new(&root);

        let mut params = std::collections::BTreeMap::new();
        params.insert(
            "public_key".to_owned(),
            JsonValue::String(master.to_node_public_base58()),
        );
        let JsonValue::Object(result) =
            crate::handlers::manifest::do_manifest(&JsonValue::Object(params), &source)
        else {
            panic!("object");
        };
        assert!(result.contains_key("manifest"), "{result:?}");
        let Some(JsonValue::Object(details)) = result.get("details") else {
            panic!("details missing: {result:?}");
        };
        assert_eq!(
            details.get("ephemeral_key"),
            Some(&JsonValue::String(ephemeral.to_node_public_base58()))
        );
        assert_eq!(details.get("seq"), Some(&JsonValue::Unsigned(3)));
        assert_eq!(
            details.get("domain"),
            Some(&JsonValue::String("quaxar.xyz".into()))
        );

        let JsonValue::Object(info) = crate::handlers::validator_info::do_validator_info(&source)
        else {
            panic!("object");
        };
        assert_eq!(
            info.get("master_key"),
            Some(&JsonValue::String(master.to_node_public_base58()))
        );
        assert_eq!(info.get("seq"), Some(&JsonValue::Unsigned(3)));
        assert_eq!(
            info.get("domain"),
            Some(&JsonValue::String("quaxar.xyz".into()))
        );
        assert!(info.contains_key("manifest"));
    }
}
