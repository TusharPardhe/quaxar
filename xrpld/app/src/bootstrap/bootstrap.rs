//! App-owned bootstrap assembly for the migrated runtime shell.
//!
//! This stays inside the app crate and only assembles the pieces that the app
//! crate can truthfully own today: config loading, `ApplicationRoot` setup,
//! default node-family ownership, optional SHAMap store ownership, and the
//! `MainRuntime` shell.

use crate::state::app_registry::RelayUntrustedPolicy;
use crate::state::manifest::ManifestLimits;
use crate::{
    ApplicationRoot, ApplicationRootOptions, BootstrapOverlayHandoff, DescriptorLimitProvider,
    MainRuntime, PendingReplayStartup, SHAMapStoreComponent, SHAMapStoreComponentRuntime,
    SHAMapStoreHealthRuntime, SHAMapStoreOperatingMode, SHAMapStoreRuntime,
    adjust_descriptor_limit, bootstrap_shamap_store,
};
use basics::base_uint::Uint256;
use basics::basic_config::{BasicConfig, IniFileSections};
use basics::blob::Blob;
use basics::chrono::NetClockTimePoint;
use basics::memory::malloc_trim::{MallocTrimLogger, MallocTrimReport, malloc_trim};
use basics::string_utilities::str_unhex;
use basics::tagged_cache::{CacheClock, MonotonicClock, TaggedCache};
use ledger::{
    Ledger, LedgerConfig, LedgerHeader, LedgerInfoProvider, LedgerJournal, LedgerReplay,
    NullOrderBookDBJournal, NullOrderBookDBRuntime, load_by_hash, load_by_index,
};
use nodestore::{FetchType, ManagerImp, NodeObjectType as NodeStoreObjectType};
use overlay::Overlay;
use overlay::inbound::LedgerDataIngressDisposition;
use protocol::{
    JsonValue, REGISTERED_FEATURES, STLedgerEntry, STParsedJSONObject, STTx, SerialIter,
    Serializer, TxMeta, feature_id,
};
use quaxar_core::{
    DatabaseCon, LEDGER_DB_INIT, LEDGER_DB_NAME, TRANSACTION_DB_INIT, TRANSACTION_DB_NAME,
    WALLET_DB_INIT, WALLET_DB_NAME, build_database_con_setup,
};
use rusqlite::{OptionalExtension, params};
use shamap::family::{
    NullFullBelowCache, NullMissingNodeReporter, SHAMapFamily, SHAMapNodeFetcher,
};
use shamap::item::SHAMapItem;
use shamap::mutation::MutableTree;
use shamap::node_object::NodeObject as SHAMapNodeObject;
use shamap::search::NodePathEntry;
use shamap::storage::NodeObjectType as SHAMapNodeObjectType;
use shamap::sync::{SHAMapType, SyncState, SyncTree};
use shamap::tree_node::SHAMapNodeType;
use shamap::tree_node_cache::TreeNodeCache;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use xrpl_core::{HashRouter, ServiceRegistry, StartUpType};

/// Match rippled `ApplicationImp::doSweep`: trim only after periodic cache cleanup.
const APPLICATION_SWEEP_MALLOC_TRIM_TAG: &str = "Application::doSweep";
#[derive(Debug, Clone, Copy)]
struct SweepMallocTrimLogger;
impl MallocTrimLogger for SweepMallocTrimLogger {
    fn debug(&self, message: &str) {
        tracing::debug!(target: "app", "{message}");
    }
}
fn trim_after_application_sweep_with(
    trim: impl FnOnce(&str) -> MallocTrimReport,
) -> MallocTrimReport {
    trim(APPLICATION_SWEEP_MALLOC_TRIM_TAG)
}
fn trim_after_application_sweep() -> MallocTrimReport {
    trim_after_application_sweep_with(|tag| malloc_trim(tag, &SweepMallocTrimLogger))
}

/// Sweep rippled's application-owned NodeCache as part of `Application::doSweep`.
fn sweep_temp_node_cache<C>(cache: &TaggedCache<Uint256, Blob, C>)
where
    C: CacheClock,
{
    cache.sweep();
}

/// The cache and lifecycle work performed by one configured `Application::doSweep`.
/// Both the housekeeping timer and deterministic tests use this sequence so new
/// sweep work cannot be added to one without exercising the other.
trait ApplicationSweepActions {
    fn sweep_inbound_ledgers(&self);
    fn sweep_node_family(&self);
    fn sweep_ledger_master(&self);
    fn sweep_transaction_master(&self);
    fn expire_validations(&self);
    fn sweep_cached_sles(&self);
    fn trim_allocator(&self);
}

fn run_application_sweep<C>(
    temp_node_cache: &TaggedCache<Uint256, Blob, C>,
    actions: &impl ApplicationSweepActions,
) where
    C: CacheClock,
{
    actions.sweep_inbound_ledgers();
    sweep_temp_node_cache(temp_node_cache);
    actions.sweep_node_family();
    actions.sweep_ledger_master();
    actions.sweep_transaction_master();
    actions.expire_validations();
    // rippled doSweep sweeps `cachedSLEs_` last, just before mallocTrim.
    actions.sweep_cached_sles();
    // Keep allocator purging after every cache/lifecycle sweep, as rippled's
    // ApplicationImp::doSweep does.
    actions.trim_allocator();
}

struct ProductionApplicationSweep<'a> {
    root: &'a ApplicationRoot,
    inbound: &'a crate::ledger::inbound_ledgers::InboundLedgers,
}

impl ApplicationSweepActions for ProductionApplicationSweep<'_> {
    fn sweep_inbound_ledgers(&self) {
        self.inbound.sweep();
    }

    fn sweep_node_family(&self) {
        let before_size = self
            .root
            .shared_tree_cache()
            .map(|cache| cache.size())
            .unwrap_or(0);
        if let Some(node_family) = self.root.node_family() {
            // NodeFamily owns both caches, so its sweep is the only lifecycle
            // path for the shared FullBelow generation and tree-node entries.
            node_family.sweep();
        }
        let after_size = self
            .root
            .shared_tree_cache()
            .map(|cache| cache.size())
            .unwrap_or(0);
        if before_size != after_size {
            tracing::info!(target: "app",
                before_size, after_size,
                freed = before_size.saturating_sub(after_size),
                "TreeNodeCache sweep (matching rippled doSweep)"
            );
        }

        // NodeFamily::sweep() above expires the shared FullBelow cache used by
        // every inbound acquisition.
    }

    fn sweep_ledger_master(&self) {
        // LedgerMaster sweep — matching rippled's doSweep. This expires
        // completed inbound-ledger history and fetch-pack cache entries once
        // their normal cache policy permits it.
        if let Some(ledger_master_runtime) = self.root.ledger_master_runtime() {
            ledger_master_runtime.ledger_master().sweep();
        }
    }

    fn sweep_transaction_master(&self) {
        // TransactionMaster sweep — matching rippled's doSweep which sweeps
        // the MasterTransaction TaggedCache (65,536 entries, 30min TTL).
        // Without this, completed transactions accumulate indefinitely.
        self.root.transaction_master().sweep();
    }

    fn expire_validations(&self) {
        // Application::doSweep expires validation maps on the same configured
        // SweepInterval; without it, historical validation sets never age out.
        self.root.expire_validations();
    }

    fn sweep_cached_sles(&self) {
        // The open ledger reads its parent through this cache
        // (`OpenLedger::create`); doSweep expires it.
        self.root.cached_sles().sweep();
    }

    fn trim_allocator(&self) {
        let trim = trim_after_application_sweep();
        tracing::debug!(target: "app", event = "application_sweep_allocator_trim",
            supported = trim.supported, trim_result = trim.trim_result,
            rss_delta_kb = trim.delta_kb(), duration_us = trim.duration_us,
            minflt_delta = trim.minflt_delta, majflt_delta = trim.majflt_delta,
            "allocator trim completed after periodic cache sweep");
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppBootstrapOptions {
    pub config_path: PathBuf,
    pub standalone: bool,
    pub start_valid: bool,
    pub elb_support: bool,
    pub io_threads: usize,
    pub job_queue_threads: usize,
    pub debug: bool,
    pub silent: bool,
    pub verbose: bool,
    pub quiet: bool,
    pub quorum: Option<usize>,
    pub newnodeid: bool,
    pub nodeid: Option<String>,
    pub definitions: bool,
    pub start_type: StartUpType,
    pub start_ledger: Option<String>,
    pub trap_tx_hash: Option<Uint256>,
    pub force_ledger_present_range: Option<(u32, u32)>,
    pub vacuum: bool,
    pub import: bool,
    pub rpc_ip: Option<String>,
    pub rpc_port: Option<u16>,
    pub unittest: Option<String>,
    pub unittest_arg: Option<String>,
    pub unittest_log: bool,
    pub unittest_ipv6: bool,
    pub unittest_jobs: Option<usize>,
    pub rpc_parameters: Vec<String>,
}

impl Default for AppBootstrapOptions {
    fn default() -> Self {
        Self {
            config_path: PathBuf::from("quaxar.cfg"),
            standalone: false,
            start_valid: false,
            elb_support: false,
            io_threads: 6,
            job_queue_threads: 0,
            debug: false,
            silent: false,
            verbose: false,
            quiet: false,
            quorum: None,
            newnodeid: false,
            nodeid: None,
            definitions: false,
            start_type: StartUpType::Normal,
            start_ledger: None,
            trap_tx_hash: None,
            force_ledger_present_range: None,
            vacuum: false,
            import: false,
            rpc_ip: None,
            rpc_port: None,
            unittest: None,
            unittest_arg: None,
            unittest_log: false,
            unittest_ipv6: false,
            unittest_jobs: None,
            rpc_parameters: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppBootstrapReport {
    pub config_path: PathBuf,
    pub startup_ledger_mode: StartUpType,
    pub io_threads: usize,
    pub job_queue_threads: usize,
    pub sweep_interval_seconds: u64,
    pub ledger_history: u32,
    pub path_search_old: u32,
    pub path_search: u32,
    pub path_search_fast: u32,
    pub path_search_max: u32,
    pub has_overlay_runtime: bool,
    pub overlay_network_id: Option<u32>,
    pub cluster_node_count: usize,
    pub has_node_family: bool,
    pub has_server_ports_setup: bool,
    pub has_server_runtime: bool,
    pub server_configured_ports: Vec<String>,
    pub deferred_protocols: Vec<String>,
    pub has_resolver_runtime: bool,
    pub has_ledger_runtime: bool,
    pub has_ledger_master_runtime: bool,
    pub has_network_ops_runtime: bool,
    pub has_network_ops_validation_runtime: bool,
    pub has_consensus_runtime: bool,
    pub has_validator_site_runtime: bool,
    pub has_perf_log_runtime: bool,
    pub has_node_store: bool,
    pub node_store_kind: Option<String>,
    pub has_shamap_store_service: bool,
    /// True only while replay startup is waiting for the exact incomplete
    /// parent to finish the normal inbound History acquisition lifecycle.
    pub replay_startup_pending: bool,
    pub fd_required: usize,
}

#[derive(Debug)]
pub struct AppBootstrapRoot {
    pub root: ApplicationRoot,
    pub report: AppBootstrapReport,
}

#[derive(Debug)]
pub struct AppBootstrapRuntime {
    pub runtime: Arc<MainRuntime>,
    pub report: AppBootstrapReport,
    pub sweep_interval_seconds: u64,
}

#[derive(Debug, Default)]
struct BootstrapSHAMapStoreRuntime {
    stopping: AtomicBool,
}

impl SHAMapStoreRuntime for BootstrapSHAMapStoreRuntime {
    fn start_background_work(&mut self) {}

    fn stop_background_work(&mut self) {
        self.stopping.store(true, Ordering::Release);
    }

    fn minimum_sql_seq(&self) -> Option<u32> {
        None
    }
}

impl SHAMapStoreHealthRuntime for BootstrapSHAMapStoreRuntime {
    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    fn operating_mode(&self) -> SHAMapStoreOperatingMode {
        SHAMapStoreOperatingMode::Other
    }

    fn validated_ledger_age(&self) -> Duration {
        Duration::default()
    }
}

impl SHAMapStoreComponentRuntime for BootstrapSHAMapStoreRuntime {}

struct PendingProductionSHAMapStore {
    bootstrap: crate::SHAMapStoreBootstrap,
}

#[derive(Clone)]
struct BootstrapLedgerDbProvider {
    relational: Arc<crate::SqliteSHAMapStoreRelational>,
}

#[derive(Debug, Default)]
struct BootstrapLedgerJournal;

impl LedgerJournal for BootstrapLedgerJournal {
    fn info(&self, message: &str) {
        tracing::info!(target: "bootstrap", %message, "durable ledger load");
    }

    fn warn(&self, message: &str) {
        tracing::warn!(target: "bootstrap", %message, "durable ledger load");
    }
}

impl BootstrapLedgerDbProvider {
    fn new(relational: Arc<crate::SqliteSHAMapStoreRelational>) -> Self {
        Self { relational }
    }

    fn query_one(&self, sql: &str, bind: impl rusqlite::Params) -> Option<LedgerHeader> {
        let ledger_db = self.relational.ledger_db();
        let connection = ledger_db.get_session();
        match connection
            .query_row(sql, bind, |row| {
                let close_time_resolution = row.get::<_, u32>(6)?;
                let close_flags = row.get::<_, u32>(7)?;
                Ok(LedgerHeader {
                    hash: parse_sql_hash(row.get::<_, String>(0)?)?,
                    seq: row.get::<_, u32>(1)?,
                    parent_hash: parse_sql_hash(row.get::<_, String>(2)?)?,
                    drops: row.get::<_, u64>(3)?,
                    close_time: row.get::<_, u32>(4)?,
                    parent_close_time: row.get::<_, u32>(5)?,
                    close_time_resolution: u8::try_from(close_time_resolution).map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            6,
                            rusqlite::types::Type::Integer,
                            Box::new(std::io::Error::other("invalid close time resolution")),
                        )
                    })?,
                    close_flags: u8::try_from(close_flags).map_err(|_| {
                        rusqlite::Error::FromSqlConversionFailure(
                            7,
                            rusqlite::types::Type::Integer,
                            Box::new(std::io::Error::other("invalid close flags")),
                        )
                    })?,
                    account_hash: parse_sql_hash(row.get::<_, String>(8)?)?,
                    tx_hash: parse_sql_hash(row.get::<_, String>(9)?)?,
                    ..LedgerHeader::default()
                })
            })
            .optional()
        {
            // rippled 3.5.0 `getLedgerInfo` (0c90967606): an unknown close
            // time resolution is corruption, so the ledger is not found.
            Ok(Some(header)) if !ledger::is_valid_time_resolution(header.close_time_resolution) => {
                tracing::warn!(target: "bootstrap", seq = header.seq,
                    resolution = header.close_time_resolution,
                    "Invalid close time resolution for ledger");
                None
            }
            Ok(header) => header,
            Err(error) => {
                tracing::warn!(target: "bootstrap", %error,
                    "durable ledger header query failed");
                None
            }
        }
    }
}

impl LedgerInfoProvider for BootstrapLedgerDbProvider {
    fn get_ledger_info_by_index(&self, ledger_index: u32) -> Option<LedgerHeader> {
        self.query_one(
            "SELECT LedgerHash, LedgerSeq, PrevHash, TotalCoins, ClosingTime, PrevClosingTime, CloseTimeRes, CloseFlags, AccountSetHash, TransSetHash FROM Ledgers WHERE LedgerSeq = ?1 ORDER BY LedgerSeq DESC LIMIT 1",
            params![i64::from(ledger_index)],
        )
    }

    fn get_ledger_info_by_hash(
        &self,
        ledger_hash: basics::sha_map_hash::SHAMapHash,
    ) -> Option<LedgerHeader> {
        self.query_one(
            "SELECT LedgerHash, LedgerSeq, PrevHash, TotalCoins, ClosingTime, PrevClosingTime, CloseTimeRes, CloseFlags, AccountSetHash, TransSetHash FROM Ledgers WHERE LedgerHash = ?1 LIMIT 1",
            params![ledger_hash.as_uint256().to_string()],
        )
    }

    fn get_newest_ledger_info(&self) -> Option<LedgerHeader> {
        self.query_one(
            "SELECT LedgerHash, LedgerSeq, PrevHash, TotalCoins, ClosingTime, PrevClosingTime, CloseTimeRes, CloseFlags, AccountSetHash, TransSetHash FROM Ledgers ORDER BY LedgerSeq DESC LIMIT 1",
            [],
        )
    }
}

#[derive(Clone)]
struct BootstrapNodeStoreFetcher {
    node_store: crate::SHAMapStoreNodeStore,
}

/// Bootstrap adapter for the shared validator-site owner. ApplicationRoot
/// performs list application, trusted-manifest durability, and v1 suppression
/// aware rebroadcasting; this sink only bridges the generic site interface.
struct BootstrapValidatorSiteSink(crate::ApplicationRoot);

impl crate::ValidatorSiteSink for BootstrapValidatorSiteSink {
    fn apply_lists(
        &mut self,
        manifest: &str,
        version: u32,
        blobs: &[crate::ValidatorBlobInfo],
        site_uri: String,
        hash: basics::base_uint::Uint256,
    ) -> crate::PublisherListStats {
        let stats = self
            .0
            .apply_validator_lists(manifest, version, blobs, site_uri, hash);
        synchronize_unl_blocked(&self.0);
        broadcast_validator_list_collection(&self.0, &stats, hash);
        stats
    }

    fn load_lists(&self) -> Vec<String> {
        self.0.validators().load_lists()
    }
}

impl BootstrapNodeStoreFetcher {
    fn new(node_store: crate::SHAMapStoreNodeStore) -> Self {
        Self { node_store }
    }
}

impl SHAMapNodeFetcher for BootstrapNodeStoreFetcher {
    fn fetch_node_object(
        &self,
        hash: basics::sha_map_hash::SHAMapHash,
        ledger_seq: u32,
    ) -> Option<SHAMapNodeObject> {
        let fetched = match &self.node_store {
            crate::SHAMapStoreNodeStore::Single(database) => database.fetch_node_object(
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

pub fn parse_bootstrap_args<I>(args: I) -> Result<AppBootstrapOptions, String>
where
    I: IntoIterator<Item = String>,
{
    let mut options = AppBootstrapOptions::default();
    let mut iter = args.into_iter();
    let _ = iter.next(); // Skip binary name

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--conf" => {
                let Some(raw_path) = iter.next() else {
                    return Err("--conf requires a file path".to_owned());
                };
                options.config_path = PathBuf::from(raw_path);
            }
            "--debug" => {
                options.debug = true;
            }
            "--help" | "-h" => {
                return Err(usage());
            }
            "--quorum" => {
                let Some(raw_value) = iter.next() else {
                    return Err("--quorum requires a numeric value".to_owned());
                };
                let quorum = raw_value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --quorum value: {raw_value}"))?;
                if quorum == 0 {
                    return Err("invalid --quorum value: 0".to_owned());
                }
                options.quorum = Some(quorum);
            }
            "--silent" => {
                options.silent = true;
            }
            "--standalone" | "-a" => {
                options.standalone = true;
            }
            "--verbose" | "-v" => {
                options.verbose = true;
            }
            "--quiet" | "-q" => {
                options.quiet = true;
            }
            "--newnodeid" => {
                options.newnodeid = true;
            }
            "--nodeid" => {
                let Some(id) = iter.next() else {
                    return Err("--nodeid requires a value".to_owned());
                };
                options.nodeid = Some(id);
            }
            "--definitions" => {
                options.definitions = true;
            }
            "--force_ledger_present_range" => {
                let Some(range_str) = iter.next() else {
                    return Err(
                        "--force_ledger_present_range requires a value (min,max)".to_owned()
                    );
                };
                let parts: Vec<&str> = range_str.split(',').collect();
                if parts.len() != 2 {
                    return Err(format!(
                        "invalid --force_ledger_present_range: expected min,max got {range_str}"
                    ));
                }
                let min = parts[0].parse::<u32>().map_err(|_| {
                    format!("invalid min in --force_ledger_present_range: {}", parts[0])
                })?;
                let max = parts[1].parse::<u32>().map_err(|_| {
                    format!("invalid max in --force_ledger_present_range: {}", parts[1])
                })?;
                options.force_ledger_present_range = Some((min, max));
            }
            "--version" => {
                options.rpc_parameters.push("version".to_string());
                return Ok(options);
            }
            "--import" => {
                options.import = true;
            }
            "--ledger" => {
                let Some(ledger) = iter.next() else {
                    return Err("--ledger requires a value".to_owned());
                };
                options.start_ledger = Some(ledger);
                if options.start_type != StartUpType::Replay {
                    options.start_type = StartUpType::Load;
                }
            }
            "--ledgerfile" => {
                let Some(ledger) = iter.next() else {
                    return Err("--ledgerfile requires a value".to_owned());
                };
                options.start_ledger = Some(ledger);
                options.start_type = StartUpType::LoadFile;
            }
            "--load" => {
                options.start_type = StartUpType::Load;
            }
            "--net" => {
                options.start_type = StartUpType::Network;
            }
            "--replay" => {
                options.start_type = StartUpType::Replay;
            }
            "--trap_tx_hash" => {
                let Some(hash_str) = iter.next() else {
                    return Err("--trap_tx_hash requires a hex value".to_owned());
                };
                let hash = Uint256::from_hex(&hash_str)
                    .map_err(|_| format!("invalid --trap_tx_hash value: {hash_str}"))?;
                options.trap_tx_hash = Some(hash);
            }
            "--start" => {
                options.start_type = StartUpType::Fresh;
            }
            "--vacuum" => {
                options.vacuum = true;
            }
            "--valid" => {
                options.start_valid = true;
            }
            "--rpc" => {
                // Marker flag
            }
            "--rpc_ip" => {
                let Some(ip) = iter.next() else {
                    return Err("--rpc_ip requires a value".to_owned());
                };
                options.rpc_ip = Some(ip);
            }
            "--rpc_port" => {
                let Some(raw_port) = iter.next() else {
                    return Err("--rpc_port requires a numeric value".to_owned());
                };
                options.rpc_port = Some(
                    raw_port
                        .parse::<u16>()
                        .map_err(|_| format!("invalid --rpc_port value: {raw_port}"))?,
                );
            }
            "--unittest" | "-u" => {
                options.unittest = Some(iter.next().unwrap_or_default());
            }
            "--unittest-arg" => {
                options.unittest_arg = Some(iter.next().unwrap_or_default());
            }
            "--unittest-log" => {
                options.unittest_log = true;
            }
            "--unittest-ipv6" => {
                options.unittest_ipv6 = true;
            }
            "--unittest-jobs" => {
                let Some(raw_value) = iter.next() else {
                    return Err("--unittest-jobs requires a numeric value".to_owned());
                };
                options.unittest_jobs = Some(
                    raw_value
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --unittest-jobs value: {raw_value}"))?,
                );
            }
            "--io-threads" => {
                let Some(raw_value) = iter.next() else {
                    return Err("--io-threads requires a numeric value".to_owned());
                };
                options.io_threads = raw_value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --io-threads value: {raw_value}"))?;
            }
            "--job-queue-threads" => {
                let Some(raw_value) = iter.next() else {
                    return Err("--job-queue-threads requires a numeric value".to_owned());
                };
                options.job_queue_threads = raw_value
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --job-queue-threads value: {raw_value}"))?;
            }
            other if other.starts_with('-') => {
                return Err(format!("unrecognized argument: {other}"));
            }
            positional => {
                options.rpc_parameters.push(positional.to_string());
            }
        }
    }

    Ok(options)
}

pub fn load_basic_config_file(path: impl AsRef<Path>) -> Result<BasicConfig, String> {
    let path = path.as_ref();
    tracing::info!(target: "bootstrap", config_path = %path.display(), "Loading configuration");
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("failed to read config file {}: {error}", path.display()))?;
    let mut config = parse_basic_config_text(&contents)?;

    // Load [validators_file] if present (mimics C++ Config::loadValidatorFile)
    if config.exists("validators_file") {
        let validators_file = config
            .section("validators_file")
            .legacy()
            .unwrap_or_default();
        if !validators_file.is_empty() {
            let vf_path = if Path::new(&validators_file).is_absolute() {
                PathBuf::from(&validators_file)
            } else {
                path.parent()
                    .unwrap_or(Path::new("."))
                    .join(&validators_file)
            };
            match fs::read_to_string(&vf_path) {
                Ok(vf_contents) => {
                    tracing::info!(target: "bootstrap", path = %vf_path.display(), "Loading validators file");
                    let vf_config = parse_basic_config_text(&vf_contents)?;
                    // Merge validator sections into main config
                    for section_name in
                        ["validator_list_sites", "validator_list_keys", "validators"]
                    {
                        if vf_config.exists(section_name) {
                            let values = vf_config.section(section_name).values().to_vec();
                            if !values.is_empty() {
                                config.section_mut(section_name).append_lines(values);
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(target: "bootstrap", path = %vf_path.display(), error = %e, "Failed to load validators file");
                }
            }
        }
    }

    Ok(config)
}

pub fn build_bootstrap_runtime(
    config: &BasicConfig,
    options: &AppBootstrapOptions,
) -> Result<AppBootstrapRuntime, String> {
    let bootstrap = build_bootstrap_root(config, options)?;
    let node_size_profile = crate::NodeSizeResourceProfile::for_node_size(
        bootstrap.root.status_rpc_node_size().as_deref(),
    );
    let sweep_interval_seconds =
        configured_sweep_interval(config, node_size_profile.sweep_interval_seconds)?;
    let runtime = Arc::new(MainRuntime::new(bootstrap.root));
    // - standalone → Full (node operates without network)
    // - start_valid → Full (node starts fully synced)
    // - non-standalone → Connected (node starts connected to network)
    {
        use crate::network::network_ops::NetworkOpsOperatingMode;
        let mode = if options.standalone || options.start_valid {
            NetworkOpsOperatingMode::Full
        } else {
            NetworkOpsOperatingMode::Connected
        };
        runtime
            .root()
            .set_network_ops_operating_mode_with_reason(mode, "startup");
    }
    Ok(AppBootstrapRuntime {
        runtime,
        report: bootstrap.report,
        sweep_interval_seconds,
    })
}

pub fn build_bootstrap_root(
    config: &BasicConfig,
    options: &AppBootstrapOptions,
) -> Result<AppBootstrapRoot, String> {
    let manifest_limits = ManifestLimits::from_config(config)?;
    let configured_node_size = Some(effective_node_size(config, options.standalone));
    let node_size_profile =
        crate::NodeSizeResourceProfile::for_node_size(configured_node_size.as_deref());
    let mut effective_options = options.clone();
    let fast_load = node_db_fast_load(config);
    if fast_load
        && !matches!(
            effective_options.start_type,
            StartUpType::Replay | StartUpType::LoadFile
        )
    {
        // Matches rippled Main.cpp: fast_load selects Load unless an earlier
        // explicit Replay or LoadFile branch already selected the startup mode.
        effective_options.start_type = StartUpType::Load;
    }
    let options = &effective_options;
    let io_threads = config_legacy_usize(config, "io_workers").unwrap_or(options.io_threads);
    // rippled's order: standalone runs one thread (quaxar's
    // `--job-queue-threads` can still raise it, like the `forceMultiThread`
    // rippled's test harness sets), then `[workers]`, then the formula.
    // `--job-queue-threads` fills in where `[workers]` is unset.
    let job_queue_threads = if options.standalone && options.job_queue_threads != 0 {
        options.job_queue_threads
    } else {
        job_queue_thread_count(
            config_legacy_usize(config, "workers")
                .filter(|&workers| workers != 0)
                .or(Some(options.job_queue_threads)),
            options.standalone,
            default_job_queue_threads(config, options.standalone),
        )
    }
    .max(1);
    validate_rippled_config_values(config)?;
    ledger::build_read_view::set_configured_max_entries(config_ledger_build_max_cached_items(
        config,
    )?);
    protocol::set_beta_rpc_api(
        config_single_legacy(config, "beta_rpc_api")?
            .and_then(|raw| config_bool(&raw))
            .unwrap_or(false),
    );
    configure_outbound_tls_from_config(config)?;
    let ledger_history = config_ledger_history(config, options.standalone)?;
    let ledger_fetch_depth = config_fetch_depth(config)?;
    // Match rippled Config: [network_quorum] is an exact single unsigned
    // value and is checked against raw legacy [peers_max] (zero/absent = 21),
    // not the derived directional overlay limits.
    let network_quorum = config_single_unsigned(config, "network_quorum")?.unwrap_or(1);
    let raw_peers_max = config_single_unsigned(config, "peers_max")?.unwrap_or(0);
    let effective_peers_max = if raw_peers_max == 0 {
        21
    } else {
        raw_peers_max
    };
    if network_quorum > effective_peers_max {
        return Err(format!(
            "[network_quorum] {network_quorum} exceeds configured [peers_max] {effective_peers_max}"
        ));
    }
    let path_search_old = config_legacy_u32(config, "path_search_old").unwrap_or(2);
    let path_search = config_legacy_u32(config, "path_search").unwrap_or(2);
    let path_search_fast = config_legacy_u32(config, "path_search_fast").unwrap_or(2);
    let path_search_max = config_path_search_max(config);

    let mut root = ApplicationRoot::with_options(ApplicationRootOptions {
        io_threads,
        job_queue_threads,
        start_valid: options.start_valid,
        elb_support: options.elb_support,
        standalone: options.standalone,
        start_type: options.start_type,
        start_ledger: options.start_ledger.clone(),
        import: options.import,
        quorum: options.quorum,
        network_quorum,
        ledger_fetch_depth,
        fee_setup: config_fee_setup(config),
        load_manager_timing: crate::load::load_manager::LoadManagerTiming {
            local_load_fee_updates: config_local_load_fee_updates(config)?,
            ..crate::load::load_manager::LoadManagerTiming::default()
        },
        ..ApplicationRootOptions::default()
    })
    .map_err(|error| error.to_string())?;
    crate::state::application_root::register_preflight_hash_router(root.shared_hash_router());
    root.configure_manifest_limits(manifest_limits);

    root.set_path_search_levels(path_search_old, path_search, path_search_fast);
    root.set_max_transactions(config_max_transactions(config)?);
    let _ = root.set_path_search_max(path_search_max);
    let _ = root.set_signing_support(
        config_single_legacy(config, "signing_support")?
            .and_then(|raw| config_bool(&raw))
            .unwrap_or(false),
    );
    // rippled 3.5.0 `[disabled_public_rpcs]` (12a1d6fd7b), one method per
    // line. The server runtime checks that each names a method.
    root.set_disabled_public_rpcs(
        config
            .section("disabled_public_rpcs")
            .lines()
            .iter()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect(),
    );
    for (section, is_validation) in [("relay_validations", true), ("relay_proposals", false)] {
        if config.exists(section) {
            let value = config.section(section).legacy().unwrap_or_default();
            let policy = RelayUntrustedPolicy::parse(&value)
                .map_err(|_| format!("invalid value specified in [{section}] section"))?;
            if is_validation {
                root.set_relay_untrusted_validations_policy(policy);
            } else {
                root.set_relay_untrusted_proposals_policy(policy);
            }
        }
    }
    // Configure TxQ for standalone mode (higher min_txn prevents fee escalation).
    if options.standalone {
        root.tx_q().set_standalone(true);
    }
    // Apply [transaction_queue] config overrides.
    if config.exists("transaction_queue") {
        root.tx_q()
            .reconfigure_setup(parse_txq_setup(config, options.standalone)?);
    }
    let _ = root.attach_default_resolver_runtime();
    // Construct LedgerMaster from the already-resolved node-size policy rather
    // than retaining its generic defaults (medium: 64 ledgers / 180 seconds).
    let ledger_master_runtime = Arc::new(crate::AppLedgerMasterRuntime::new(
        node_size_profile.ledger_master_config(),
    ));
    // rippled 3.5.0 LedgerMaster (a2e85db565): a queued transaction is also
    // held, so allow as many held network transactions per account as the
    // queue takes from one account.
    ledger_master_runtime
        .set_held_transactions_per_account(root.tx_q().maximum_txn_per_account() as usize);
    let _ = root.attach_ledger_master_runtime(ledger_master_runtime);
    let _ = root.attach_default_network_ops_validation_runtime();
    let _ = root.attach_default_network_ops_runtime();
    attach_relational_database_if_configured(&mut root, config, options, ledger_history)?;
    let _ = root
        .attach_server_ports_from_config(config, options.standalone)
        .map_err(|error| error.to_string())?;
    let _ = root.load_peer_reservations()?;
    let _ = root.load_cluster_nodes_from_config(config)?;

    // rippled Application::setup -> getNodeIdentity: `--nodeid`, then
    // `[node_seed]`, then the wallet database's identity (generated once;
    // `--newnodeid` clears it first). It is
    // loaded before the overlay, whose handshake signs with it.
    {
        let node_seed = config.exists("node_seed").then(|| {
            config
                .section("node_seed")
                .lines()
                .first()
                .cloned()
                .unwrap_or_default()
        });
        let identity = crate::state::node_identity::get_node_identity(
            &crate::state::node_identity::NodeIdentityOptions {
                node_id: options.nodeid.clone(),
                new_node_id: options.newnodeid,
            },
            node_seed.as_deref(),
            root.wallet_db().as_ref(),
        )
        .map_err(|error| error.to_string())?;
        root.set_node_identity(identity);
    }

    // Standalone mode operates without network peers — skip overlay entirely.
    if !options.standalone {
        let _ =
            root.attach_configured_overlay_runtime(config, Arc::new(BootstrapOverlayHandoff))?;
    }

    // Start built-in SNTP client if [sntp_servers] is configured.  This
    // allows nodes in LXC containers, Docker, or managed VPS environments
    // (where host NTP cannot be configured by the operator) to discipline
    // their clock independently, matching rippled's former [sntp_servers]
    // support.
    if !options.standalone {
        let sntp_servers: Vec<String> = config
            .section("sntp_servers")
            .values()
            .iter()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !sntp_servers.is_empty() {
            tracing::info!(target: "bootstrap",
                count = sntp_servers.len(),
                "Starting built-in SNTP client ([sntp_servers] configured)"
            );
            root.start_sntp_client(sntp_servers);
        }
    }

    // Preserve section presence: ValidatorKeys distinguishes no configured
    // source from a present-but-invalid source. `legacy` also enforces the
    // single-value configuration contract instead of silently ignoring it.
    if config.exists("validation_seed") {
        let seed = config
            .legacy("validation_seed")
            .map_err(|error| format!("invalid [validation_seed] configuration: {error}"))?;
        root.set_validation_seed(seed);
    }
    // Preserve [validator_token] presence even when empty so ValidatorKeys
    // rejects malformed configured tokens rather than treating them as absent.
    if let Some(token_lines) = configured_validator_token(config) {
        root.set_validator_token(token_lines);
        tracing::info!(target: "app", "Validator token configured");
    }

    let _ = root.attach_default_consensus_runtime();

    let pending_shamap_store = bootstrap_shamap_store_if_configured(
        &mut root,
        config,
        options.standalone,
        ledger_history,
        io_threads,
    )?;
    let node_store_kind = pending_shamap_store
        .as_ref()
        .map(|pending| pending.bootstrap.node_store_kind().to_owned());
    let sweep_interval_seconds =
        configured_sweep_interval(config, node_size_profile.sweep_interval_seconds)?;
    root.set_status_rpc_node_size(configured_node_size.clone());
    attach_bootstrap_node_family(&mut root, configured_node_size.as_deref());
    attach_production_shamap_store_runtime(&mut root, pending_shamap_store)?;
    // LedgerHistory falls back to the store for uncached ledgers, as rippled's
    // getLedgerByHash/getLedgerBySeq do via loadByHash/loadByIndex.
    if crate::ledger::loaded_ledger_runtime::AppLedgerStoreLoader::install(&root) {
        tracing::info!(target: "bootstrap", "ledger history store loader installed");
    }
    initialize_startup_ledger_state(&root, options, config)?;
    root.bind_default_component_runtimes();

    // Restore persisted validator/publisher manifests before ValidatorList
    // resolves configured and live signing keys, matching ApplicationImp
    // startup's ValidatorManifests/PublisherManifests load sequence.
    root.manifest_cache()
        .load_from_wallet(root.wallet_db().as_ref(), "ValidatorManifests")?;
    root.publisher_manifest_cache()
        .load_from_wallet(root.wallet_db().as_ref(), "PublisherManifests")?;

    // Match ApplicationImp::setup: validate one local key source, install the
    // configured validator manifest and any revocations into the same cache
    // used by ValidatorList, then pass the derived signing key to load().
    let validator_keys = crate::validator::validator_keys::ValidatorKeys::from_sources(
        root.config().validation_seed.as_deref(),
        root.config().validator_token.as_deref(),
    );
    if validator_keys.config_invalid() {
        return Err("invalid [validation_seed] or [validator_token] configuration".to_owned());
    }
    if let Some(keys) = validator_keys.keys.as_ref() {
        root.set_validation_public_key(keys.public_key);
    }
    if !validator_keys.manifest.is_empty() {
        let manifest = crate::validator::validator_list::deserialize_manifest_base64_bounded(
            &validator_keys.manifest,
        )
        .ok_or_else(|| "invalid configured validator manifest".to_owned())?;
        if root.manifest_cache().apply_manifest(manifest)
            == crate::state::manifest::ManifestDisposition::Invalid
        {
            return Err("configured validator manifest rejected".to_owned());
        }
    }
    let raw_revocation = config
        .section("validator_key_revocation")
        .values()
        .iter()
        .map(|line| line.trim())
        .collect::<String>();
    if !raw_revocation.is_empty() {
        let revocation =
            crate::validator::validator_list::deserialize_manifest_base64_bounded(&raw_revocation)
                .filter(crate::state::manifest::Manifest::revoked)
                .ok_or_else(|| "invalid [validator_key_revocation] manifest".to_owned())?;
        if root.manifest_cache().apply_manifest(revocation)
            == crate::state::manifest::ManifestDisposition::Invalid
        {
            return Err("validator key revocation rejected".to_owned());
        }
    }

    // Rippled parity: setMaxDisallowedLedger after the local signing key has
    // been configured, so validators reject stale proposal ledgers.
    if root.validation_public_key().is_some()
        && let Some(max_seq) = root
            .relational_database()
            .as_ref()
            .and_then(|db| db.max_ledger_seq())
    {
        root.set_max_disallowed_ledger(max_seq);
    }

    // Wire up validator list publisher keys from config, matching reference
    // Application::setup() → validators->load(...)
    {
        let publisher_keys: Vec<String> = config.section("validator_list_keys").values().to_vec();
        let list_threshold = validator_list_threshold_from_config(config, publisher_keys.len())?;
        tracing::debug!(target: "bootstrap", ?publisher_keys, ?list_threshold,
            "Validator list keys and threshold loaded");
        let config_keys: Vec<String> = config.section("validators").values().to_vec();
        if !root.validators().load(
            root.validation_public_key(),
            &config_keys,
            &publisher_keys,
            list_threshold,
        ) {
            return Err("invalid entry in validator configuration".to_owned());
        }
        // Configured local manifests become durable as soon as their master
        // keys are listed, rather than waiting for shutdown.
        root.persist_manifest_caches()?;
        install_trusted_first_manifest_provider(&root);
        // When using static [validators] (no validator_list_sites), we must
        // explicitly promote key_listings to trusted_master_keys. Without this,
        // validations from peers are dropped as "untrusted".
        if config.section("validator_list_sites").empty() && !config_keys.is_empty() {
            root.validators()
                .update_trusted(&std::collections::HashSet::new(), 0);
        }
    }

    // Wire up validator list sites from config and do initial fetch,
    // matching reference Application::setup() → validatorSites_->start()
    {
        let site_uris: Vec<String> = config.section("validator_list_sites").values().to_vec();
        tracing::debug!(target: "bootstrap", ?site_uris, "Validator list sites loaded");
        let site = root.validator_sites();
        if !site.load(&site_uris) {
            return Err("invalid entry in [validator_list_sites]".to_owned());
        }
        let mut sink = BootstrapValidatorSiteSink(root.clone());
        // With no configured endpoint, rippled starts from usable persisted
        // cache files. On configured-endpoint failure, ValidatorSite performs
        // this same fallback during its owned refresh loop.
        if site_uris.is_empty() {
            let _ = site.load_cached_lists(&sink);
        }
        let transport = crate::ReqwestValidatorSiteTransport;
        site.refresh_due(&mut sink, &transport, std::time::SystemTime::now());
        // Initial trusted manifests must survive a crash before the recurring
        // runtime receives its first later refresh.
        root.persist_manifest_caches()?;
        // Mark validators as trusted after loading the list.
        let validators = root.validators();
        validators.update_trusted(
            &std::collections::HashSet::new(),
            root.current_close_time_seconds(),
        );
        synchronize_unl_blocked(&root);
    }

    let report = AppBootstrapReport {
        config_path: options.config_path.clone(),
        startup_ledger_mode: options.start_type,
        io_threads,
        job_queue_threads,
        sweep_interval_seconds,
        ledger_history,
        path_search_old,
        path_search,
        path_search_fast,
        path_search_max,
        has_overlay_runtime: root.overlay_runtime().is_some(),
        overlay_network_id: root
            .overlay_runtime()
            .and_then(|overlay| overlay.network_id()),
        cluster_node_count: root.shared_cluster().size(),
        has_node_family: root.node_family().is_some(),
        has_server_ports_setup: root.server_ports_setup().is_some(),
        has_server_runtime: root.runtime_bindings().server.is_some(),
        server_configured_ports: root
            .server_ports_setup()
            .map(|setup| setup.ports.iter().map(|port| port.name.clone()).collect())
            .unwrap_or_default(),
        deferred_protocols: root.server_handler().snapshot().deferred_protocols,
        has_resolver_runtime: root.resolver_runtime().is_some(),
        has_ledger_runtime: root.runtime_bindings().ledger.is_some(),
        has_ledger_master_runtime: root.ledger_master_runtime().is_some(),
        has_network_ops_runtime: root.network_ops_runtime().is_some(),
        has_network_ops_validation_runtime: root.network_ops_validation_runtime().is_some(),
        has_consensus_runtime: root.consensus_runtime().is_some(),
        has_validator_site_runtime: root.runtime_bindings().validator_site.is_some(),
        has_perf_log_runtime: root.runtime_bindings().perf_log.is_some(),
        has_node_store: node_store_kind.is_some(),
        node_store_kind,
        has_shamap_store_service: root.shamap_store_service().is_some(),
        replay_startup_pending: root.pending_replay_startup().is_some(),
        fd_required: root.fd_required(),
    };

    // rippled Application::setup: a standalone server calls
    // NetworkOPs::setStandAlone, which sets the mode to FULL.
    if options.standalone {
        root.set_network_ops_operating_mode_with_reason(
            crate::NetworkOpsOperatingMode::Full,
            "standalone",
        );
    }

    Ok(AppBootstrapRoot { root, report })
}

pub fn build_bootstrap_runtime_from_path(
    path: impl AsRef<Path>,
    mut options: AppBootstrapOptions,
) -> Result<AppBootstrapRuntime, String> {
    options.config_path = path.as_ref().to_path_buf();
    let config = load_basic_config_file(&options.config_path)?;
    build_bootstrap_runtime(&config, &options)
}

pub fn build_bootstrap_runtime_from_args<I>(args: I) -> Result<AppBootstrapRuntime, String>
where
    I: IntoIterator<Item = String>,
{
    let options = parse_bootstrap_args(args)?;
    let config_path = options.config_path.clone();
    build_bootstrap_runtime_from_path(config_path, options)
}

pub fn run_from_args<I>(args: I) -> Result<(), String>
where
    I: IntoIterator<Item = String>,
{
    let bootstrap = build_bootstrap_runtime_from_args(args)?;
    run_bootstrap_runtime(bootstrap)
}

pub fn run_bootstrap_runtime(bootstrap: AppBootstrapRuntime) -> Result<(), String> {
    let runtime = Arc::clone(&bootstrap.runtime);
    let standalone = runtime.root().standalone();
    let confidential_crypto_required = protocol::REGISTERED_FEATURES.iter().any(|feature| {
        feature.name == protocol::FEATURE_CONFIDENTIAL_TRANSFER_NAME && feature.supported
    });
    protocol::confidential_transfer::validate_confidential_crypto_startup(
        confidential_crypto_required,
    )?;
    ensure_descriptor_budget(bootstrap.report.fd_required)?;
    runtime.start()?;
    tracing::info!(target: "app", "Node startup complete");

    // For --start mode: `root.on_closed_ledger` (called during genesis
    // ledger load, see `build_bootstrap_root`) already seeded
    // `ApplicationRoot`'s single closed-ledger tracker with the genesis
    // ledger, so consensus can find it as a parent. The first round is
    // started in the event loop once peers are connected (so proposals
    // arrive before the idle timeout closes it).

    // Standalone mode: no overlay, no consensus thread. The node operates in
    // Full mode with the genesis ledger as validated. Ledger advancement is
    // driven exclusively by `ledger_accept` RPC calls.
    if standalone {
        tracing::info!(
            target: "app",
            validated_seq = runtime.root().validated_ledger_seq(),
            "Standalone mode active — no peers, no consensus. Use ledger_accept to advance."
        );

        let stop_requested = Arc::new(AtomicBool::new(false));
        let stop_thread = spawn_shutdown_watcher(Arc::clone(&runtime), Arc::clone(&stop_requested));

        runtime.wait_for_stop();

        stop_requested.store(true, Ordering::Release);
        let _ = stop_thread.join();
        if let Err(error) = runtime.root().persist_manifest_caches() {
            tracing::error!(target: "manifest", %error,
                "failed to persist manifests during standalone shutdown");
        }
        runtime.shutdown();
        return Ok(());
    }

    // Spawn a dedicated consensus event loop for --start mode (private networks).
    //
    // WHY: In normal operation, the catchup loop in main.rs drives consensus by
    // draining proposals/validations from the overlay and ticking the consensus
    // timer. However, when using --start mode (StartUpType::Fresh), the node
    // boots directly into bootstrap without entering the catchup loop. Without
    // this thread, proposals and validations from peers are never consumed and
    // the consensus timer never fires, so the network stalls after genesis.
    //
    // This thread replicates only the consensus-driving subset of the catchup
    // loop: proposal processing, validation processing, map-complete handling,
    // and timer ticks. It does NOT do ledger acquisition or inbound ledger
    // processing — those are unnecessary when starting fresh.
    let consensus_stop = Arc::new(AtomicBool::new(false));

    // Spawn JobQueue worker threads (matches rippled's JobQueue thread pool).
    // Without these, jobs added via add_job() (e.g. RPC-submitted transactions
    // routed through submit_transaction_to_network_ops) sit in the queue
    // forever and never reach process_transaction, so they never enter the
    // open ledger's transaction set or get included in consensus.
    {
        let jq_template = runtime.root().job_queue();
        let worker_count = jq_template.worker_thread_count().max(1);
        for i in 0..worker_count {
            let jq = jq_template.clone();
            std::thread::Builder::new()
                .name(format!("jobqueue-worker-{i}"))
                .spawn(move || {
                    jq.run_worker_loop();
                })
                .expect("failed to spawn jobqueue worker thread");
        }
    }
    let consensus_thread = if bootstrap.report.has_overlay_runtime {
        // Unified consensus path for all startup modes (mirrors rippled's single
        // Application::run() path). The strand drives consensus from whatever the
        // current closed ledger is, regardless of how it was obtained.
        //
        // need_network_ledger control (matching rippled):
        //   - Network mode: set true in initialize_startup_ledger_state.
        //     The node still starts consensus immediately (rippled does too),
        //     but mode promotion to TRACKING is blocked until a network ledger
        //     is acquired and accepted.
        //   - All other modes: stays false unless explicitly set.
        //
        // NOTE: rippled always calls beginConsensus() regardless of
        // needNetworkLedger. The flag only gates mode promotion and tx
        // submission — NOT consensus timer ticks or round starts.
        let stop_flag = Arc::clone(&consensus_stop);
        let rt = Arc::clone(&runtime);
        let sweep_interval_seconds = bootstrap.sweep_interval_seconds;
        Some(
            std::thread::Builder::new()
                .name("start-mode-consensus".into())
                .spawn(move || {
                    run_start_mode_consensus_loop(
                        rt.clone(),
                        stop_flag.clone(),
                        bootstrap.report.ledger_history,
                        sweep_interval_seconds,
                    );
                })
                .expect("failed to spawn start-mode-consensus thread"),
        )
    } else {
        None
    };

    let stop_requested = Arc::new(AtomicBool::new(false));
    let stop_thread = spawn_shutdown_watcher(Arc::clone(&runtime), Arc::clone(&stop_requested));

    runtime.wait_for_stop();

    // Quiesce bootstrap-owned consensus/acquisition work before managed
    // shutdown reaches NodeStore. MainRuntime::run() cannot do this itself
    // because these handles are owned only by this bootstrap path.
    consensus_stop.store(true, Ordering::Release);
    if let Some(handle) = consensus_thread {
        let _ = handle.join();
    }

    stop_requested.store(true, Ordering::Release);
    let _ = stop_thread.join();
    if let Err(error) = runtime.root().persist_manifest_caches() {
        tracing::error!(target: "manifest", %error,
            "failed to persist manifests after consensus shutdown");
    }
    runtime.shutdown();
    Ok(())
}

/// Overlay service loop for --start mode private networks.
///
/// Consensus is delegated to `NetworkOpsStrand` which owns the runner and
/// drives proposals, timer ticks, accept, and mode promotion on a dedicated
/// thread.  This loop handles the remaining overlay duties: serving
/// GetLedger requests, draining completed ledger acquisitions, processing
/// fetch packs, ticking inbound transactions, and draining validator lists.
const CANDIDATE_ACQUIRE_TICK: Duration = Duration::from_millis(250);

fn ledger_data_sequence_is_admissible(
    packet_type: i32,
    ledger_seq: u32,
    valid_ledger_seq: Option<u32>,
    validated_age: Duration,
) -> bool {
    // Matches PeerImp::onMessage(TMLedgerData): candidate transaction sets
    // never carry a ledger sequence. Ordinary data is rejected only while the
    // local validated ledger is fresh, avoiding a permanent future-sequence
    // gate during initial catchup.
    if packet_type == 3 {
        return ledger_seq == 0;
    }
    validated_age > Duration::from_secs(10)
        || valid_ledger_seq.is_none_or(|valid_seq| ledger_seq <= valid_seq.saturating_add(10))
}

/// PeerImp rejects empty and oversized TMLedgerData node vectors before
/// relaying or scheduling them. Candidate payloads need this explicit gate so
/// an empty transaction-set reply incurs kFeeInvalidData rather than entering
/// InboundTransactions as a no-op.
fn ledger_data_nodes_are_admissible(node_count: usize) -> bool {
    (1..=HARD_MAX_REPLY_NODES).contains(&node_count)
}

/// Charges for ledger data that answers no awaited request, which is dropped,
/// as useless data; unrequested data is also charged by its size, if that
/// costs more (`PeerImp::chargeUnawaitedLedgerData`, rippled 677472aa7a).
fn charge_unawaited_ledger_data(peer: &dyn overlay::Peer, late: bool, bytes: usize, what: &str) {
    let reason = format!("{}{what}", if late { "late " } else { "unrequested " });
    tracing::debug!(target: "overlay", peer_id = peer.id(), "{reason}");
    let mut fee = overlay::peer_requests::RaisedCharge::default();
    fee.raise_to((*resource::FEE_USELESS_DATA).clone(), &reason);
    if !late {
        fee.raise_to(
            overlay::peer_requests::compute_reply_bytes_fee(bytes),
            &reason,
        );
    }
    fee.apply(peer);
}

/// A ledger replay request a peer may make of this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LedgerReplayRequest {
    ProofPath,
    ReplayDelta,
}

impl LedgerReplayRequest {
    /// The context rippled charges a failed request under.
    const fn name(self) -> &'static str {
        match self {
            Self::ProofPath => "proof_path_request",
            Self::ReplayDelta => "replay_delta_request",
        }
    }
}

/// The `PeerImp::onMessage` checks before a ledger replay request takes a job:
/// a peer without ledger replay negotiated is charged `feeMalformedRequest`;
/// otherwise the request is charged `feeModerateBurdenPeer` and refused,
/// uncharged beyond that, while the peer's send queue is busy (rippled
/// d160d1f9cb). Returns whether to queue the job.
fn admit_ledger_replay_request(peer: &dyn overlay::Peer, request: LedgerReplayRequest) -> bool {
    if !peer.supports_feature(overlay::ProtocolFeature::LedgerReplay) {
        peer.charge(
            (*resource::FEE_MALFORMED_REQUEST).clone(),
            format!("{} disabled", request.name()),
        );
        return false;
    }
    let received = match request {
        LedgerReplayRequest::ProofPath => "received a proof path request",
        LedgerReplayRequest::ReplayDelta => "received a replay delta request",
    };
    peer.charge(
        (*resource::FEE_MODERATE_BURDEN_PEER).clone(),
        received.to_owned(),
    );
    if peer.is_send_queue_busy() {
        tracing::debug!(target: "overlay", peer_id = peer.id(), ?request,
            "ledger replay request: Large send queue");
        return false;
    }
    true
}

/// Checked again in the job, since the queue may have filled while it waited.
fn ledger_replay_job_may_serve(peer: &dyn overlay::Peer, request: LedgerReplayRequest) -> bool {
    if peer.is_send_queue_busy() {
        tracing::debug!(target: "overlay", peer_id = peer.id(), ?request,
            "ledger replay job: Large send queue");
        return false;
    }
    true
}

/// A reply with an error is not sent: `reBAD_REQUEST` is charged
/// `feeMalformedRequest` and any other error `feeRequestNoReply`, as rippled's
/// job does. A rippled requester charges an error reply as bad data.
fn finish_ledger_replay_request(
    peer: &dyn overlay::Peer,
    request: LedgerReplayRequest,
    error: Option<i32>,
    reply: impl FnOnce() -> overlay::Message,
) {
    const RE_BAD_REQUEST: i32 = 3;
    match error {
        Some(RE_BAD_REQUEST) => peer.charge(
            (*resource::FEE_MALFORMED_REQUEST).clone(),
            request.name().to_owned(),
        ),
        Some(_) => peer.charge(
            (*resource::FEE_REQUEST_NO_REPLY).clone(),
            request.name().to_owned(),
        ),
        None => peer.send(reply()),
    }
}

/// rippled `isSendQueueBusyFor`: whether `peer` has no room for ledger data
/// of `itype`. A transaction set candidate (`liTS_CANDIDATE`, 3), which
/// consensus needs promptly, is held back only by bytes (rippled d160d1f9cb).
fn is_send_queue_busy_for(peer: &dyn overlay::Peer, itype: i32) -> bool {
    if itype == 3 {
        peer.is_send_queue_over_bytes()
    } else {
        peer.is_send_queue_busy()
    }
}

/// Passes a reply back to the peer whose request this node relayed to its
/// sender, charging the requester as this node was charged, up to a full-size
/// reply's charge. A reply to no request this node relayed to the sender is
/// dropped and charged (`PeerImp::onMessage(TMLedgerData)`, rippled 677472aa7a).
///
/// A reply over `MAX_RELAYED_REPLY_BYTES` is dropped and its requester charged
/// as for a full-size reply. A reply the requester has no room for is dropped
/// uncharged, and the requester asks again. The reply is queued with
/// `send_relayed`, which drops it rather than fail the requester if other
/// relays filled the queue since the check (rippled d160d1f9cb, b44db94fed).
fn relay_ledger_data_reply(
    find_peer: impl Fn(overlay::PeerId) -> Option<Arc<dyn overlay::Peer>>,
    sender_id: overlay::PeerId,
    requester_id: u32,
    message: overlay::TmLedgerData,
) {
    use overlay::peer_requests::{
        Answer, MAX_RELAYED_REPLY_BYTES, SOFT_MAX_REPLY_BYTES, compute_reply_bytes_fee,
        message_total_size,
    };

    let Some(sender) = find_peer(sender_id) else {
        return;
    };
    let Some(hash) = Uint256::from_slice(&message.ledger_hash) else {
        return;
    };
    let request = (requester_id, hash, message.r#type);
    // Its size as framed, as the sender's charge for it counts it.
    let bytes = message_total_size(&message);
    let mut message = message;
    let answer = sender.requests().map_or(Answer::Unrequested, |requests| {
        requests.take_relayed_reply(request, bytes)
    });
    if answer != Answer::Awaited {
        charge_unawaited_ledger_data(
            sender.as_ref(),
            answer == Answer::Late,
            bytes,
            "relayed ledger data",
        );
        return;
    }
    let Some(requester) = find_peer(requester_id) else {
        tracing::info!(target: "overlay", "Unable to route TX/ledger data reply");
        return;
    };
    // quaxar keeps no inbound frame size and does not rewrite depths as node
    // IDs (it has no LedgerNodeDepth feature), so the size as received and as
    // parsed are the same and one check covers both of rippled's.
    if bytes > MAX_RELAYED_REPLY_BYTES {
        tracing::debug!(target: "overlay", peer_id = sender_id, bytes,
            "TMLedgerData: dropping relayed reply of {bytes} bytes before rewriting");
        requester.charge(
            compute_reply_bytes_fee(SOFT_MAX_REPLY_BYTES),
            "TMLedgerData: oversized relayed reply".to_owned(),
        );
        return;
    }
    if is_send_queue_busy_for(requester.as_ref(), message.r#type) {
        tracing::debug!(target: "overlay", peer_id = sender_id,
            "TMLedgerData: requester's send queue is busy");
        return;
    }
    message.request_cookie = None;
    let relayed = overlay::Message::new(
        overlay::ProtocolMessage::new(overlay::ProtocolPayload::LedgerData(message)),
        None,
    );
    let charged_bytes = relayed.get_buffer_size().min(SOFT_MAX_REPLY_BYTES);
    if !requester.send_relayed(relayed) {
        return;
    }
    let fee = compute_reply_bytes_fee(charged_bytes);
    if fee.cost() > 0 {
        requester.charge(fee, "TMLedgerData: relayed reply".to_owned());
    }
}

/// Route one parsed Base/transaction/state reply through the same live
/// bootstrap admission branch installed below. This preserves Worker 2's
/// ownership boundary: an admitted lease is consumed exactly once by actor
/// routing, while `Deferred` creates no actor route or lease ownership.
///
/// rippled 3.5.0 charges no ledger data a peer sends (e6137b4f8d: an older
/// relay forwards data unchecked) and discards data for a ledger no longer
/// being acquired rather than stashing it (e91e17413d).
fn route_bootstrap_ledger_data(
    inbound: &Arc<crate::ledger::inbound_ledgers::InboundLedgers>,
    hash: Uint256,
    peer_id: overlay::PeerId,
    message: &overlay::TmLedgerData,
) -> LedgerDataIngressDisposition {
    let packet_type = match message.r#type {
        0 => ledger::InboundLedgerDataType::Base,
        1 => ledger::InboundLedgerDataType::TransactionNode,
        2 => ledger::InboundLedgerDataType::StateNode,
        _ => unreachable!("bootstrap ledger-data helper only accepts non-candidate types"),
    };
    let mut nodes = Vec::with_capacity(message.nodes.len());
    for (packet_index, node) in message.nodes.iter().enumerate() {
        let Some(node) = crate::ledger::inbound_ledgers::wire_ledger_node::decode_wire_ledger_node(
            node,
            packet_type,
            packet_index,
        ) else {
            tracing::debug!(target: "inbound", %hash, peer_id, "Got invalid node data for ledger");
            return LedgerDataIngressDisposition::Delivered;
        };
        nodes.push(node);
    }
    inbound.note_wire_ledger_data(nodes.len());
    let packet = ledger::InboundLedgerPacket::new(packet_type, nodes);

    // An admission lease is the only authority to enqueue actor-owned work.
    // On Deferred, this function returns before any route handling; the
    // overlay transport retains exactly its decoded frame for retry.
    let routed = match inbound.reserve_response_admission(&hash, &packet) {
        crate::ledger::inbound_ledgers::LedgerDataAdmission::Admitted(lease) => inbound
            .route_admitted_response_with_seq(
                &hash,
                lease,
                peer_id as u64,
                Some(message.ledger_seq),
                packet,
            ),
        crate::ledger::inbound_ledgers::LedgerDataAdmission::Deferred => {
            return LedgerDataIngressDisposition::Deferred;
        }
        crate::ledger::inbound_ledgers::LedgerDataAdmission::Unmatched => {
            crate::ledger::inbound_ledgers::LedgerDataRouteDisposition::Unmatched
        }
        crate::ledger::inbound_ledgers::LedgerDataAdmission::Terminal => {
            crate::ledger::inbound_ledgers::LedgerDataRouteDisposition::Terminal
        }
    };
    if routed != crate::ledger::inbound_ledgers::LedgerDataRouteDisposition::Accepted {
        tracing::trace!(target: "inbound", %hash, ?routed,
            "Discarded data for ledger which we're no longer acquiring");
    }
    LedgerDataIngressDisposition::Delivered
}

/// Mirrors `InboundTransactionsImp::gotData`: candidate-set data is charged by
/// its delivery outcome, rather than silently discarding an unknown or bad set.
/// Takes candidate transaction-set data on `JtTxnData`. rippled 3.5.0
/// (e6137b4f8d) charges none of it: an older relay forwards data unchecked,
/// so its sender may not be the peer at fault.
fn process_candidate_ledger_data(
    root: &crate::ApplicationRoot,
    overlay: &Arc<overlay::OverlayImpl>,
    peer_id: overlay::PeerId,
    hash: Uint256,
    message: overlay::TmLedgerData,
    requested: bool,
) {
    let peer = overlay.find_peer_by_short_id(peer_id);
    let mut guard = root
        .inbound_transactions()
        .lock()
        .expect("inbound_transactions mutex");
    let status = guard.got_data(hash, peer, &message, requested);
    if !matches!(status, ledger::InboundTransactionsDataStatus::Applied(_)) {
        tracing::debug!(target: "consensus", %hash, peer_id, ?status,
            "Got invalid node data for TX set");
    }
    if let Some(acquire) = guard.acquire(hash)
        && acquire.is_complete()
    {
        let set = Arc::new(acquire.map().clone());
        guard.give_set(hash, set, true);
    }
}

/// Whether candidate data from a peer takes a job: data for a set not being
/// acquired never does, and data answering no request made of the peer does
/// only while it has fewer than `MAX_TX_SET_DATA_JOBS_PER_PEER` queued
/// (rippled e6137b4f8d).
fn candidate_data_is_admissible(acquiring: bool, requested: bool, peer_jobs: i32) -> bool {
    acquiring && (requested || peer_jobs < overlay::peer_requests::MAX_TX_SET_DATA_JOBS_PER_PEER)
}

/// Every `PeerImp::getLedger` selector resolves to a ledger before this single
/// retention gate is applied. Keep hash, sequence, and closed selectors on the
/// same floor rather than letting hash-only requests bypass history policy.
fn sequence_is_fetchable_at_floor(sequence: u32, earliest_fetch: u32) -> bool {
    sequence >= earliest_fetch
}

fn run_start_mode_consensus_loop(
    runtime: Arc<MainRuntime>,
    stop: Arc<AtomicBool>,
    configured_ledger_history: u32,
    configured_sweep_interval_seconds: u64,
) {
    use crate::network::network_ops_strand::{NetworkOpsStrand, NetworkOpsStrandDeps};

    tracing::info!(target: "consensus", "Overlay service loop starting (consensus delegated to NetworkOpsStrand)");

    let consensus_rt = match runtime.root().consensus_runtime() {
        Some(rt) => rt,
        None => {
            tracing::error!(target: "consensus", "No consensus runtime available, exiting");
            return;
        }
    };

    let (shared_completed_tx, shared_completed_rx) = std::sync::mpsc::sync_channel::<
        crate::ledger::inbound_ledgers::CompletedInboundLedger,
    >(1_024);

    let lm_rt_for_shared_inbound = runtime.root().ledger_master_runtime();
    let mut worker_handles = Vec::<std::thread::JoinHandle<()>>::new();
    // Bootstrap installs the one NodeFamily before this loop. Inbound SHAMap
    // acquisition must use its exact tree and full-below caches; creating a
    // fallback cache would split traversal generation/lifecycle ownership.
    let Some(app_tree_cache) = runtime.root().shared_tree_cache_arc().map(Arc::clone) else {
        tracing::error!(target: "consensus", "NodeFamily tree cache missing before consensus loop");
        return;
    };
    let Some(node_family_full_below_cache) = runtime.root().node_family_full_below_cache() else {
        tracing::error!(target: "consensus", "NodeFamily FullBelow cache missing before consensus loop");
        return;
    };

    let shared_inbound = match lm_rt_for_shared_inbound
        .as_ref()
        .and_then(|lm_rt| lm_rt.inbound_ledgers.lock().ok()?.clone())
    {
        Some(inbound) => {
            if !Arc::ptr_eq(inbound.full_below_cache(), &node_family_full_below_cache) {
                tracing::error!(target: "consensus", "existing InboundLedgers does not use the NodeFamily FullBelow cache");
                return;
            }
            inbound
        }
        None => Arc::new(
            crate::ledger::inbound_ledgers::InboundLedgers::new_with_budget(
                Arc::clone(&app_tree_cache),
                Arc::clone(&node_family_full_below_cache),
                lm_rt_for_shared_inbound
                    .as_ref()
                    .map(|runtime| runtime.ledger_master().fetch_pack_cache_arc())
                    .unwrap_or_else(|| {
                        Arc::new(ledger::FetchPackCache::new(
                            65_536,
                            time::Duration::seconds(45),
                            basics::tagged_cache::MonotonicClock::default(),
                        ))
                    }),
                shared_completed_tx.clone(),
                runtime.root().network_ops_state().need_network_ledger_arc(),
                crate::NodeSizeResourceProfile::for_node_size(
                    runtime.root().status_rpc_node_size().as_deref(),
                )
                .acquisition_budget(),
            ),
        ),
    };

    // Tree and FullBelow cache ownership was established by NodeFamily before
    // this loop. Do not attach registry-owned aliases on ApplicationRoot.

    if let Some(lm_rt) = lm_rt_for_shared_inbound.as_ref() {
        lm_rt.install_inbound_ledgers(Arc::clone(&shared_inbound));
    }

    // Match rippled InboundLedger::done: a structurally complete Consensus or
    // Generic ledger enters LedgerHistory before its queued AcqDone-equivalent
    // work. The callback is intentionally installed before acquisitions begin;
    // History material follows its separately validated persistence path.
    if let Some(lm_rt) = lm_rt_for_shared_inbound.as_ref() {
        let ledger_master = lm_rt.ledger_master();
        let root = runtime.root().clone();
        shared_inbound.set_completed_ledger_store(Arc::new(move |ledger| {
            // Publish one normalized ledger instance to both early exact-hash
            // consumers. A fast next validation can otherwise supersede the
            // only waiter before this completion reaches the validation trie.
            let ledger = root.ledger_with_node_fetcher(ledger);
            ledger_master
                .ledger_history()
                .insert(Arc::clone(&ledger), false);
            root.validations().register_ledger(&ledger);
        }));
        let root = runtime.root().clone();
        shared_inbound.set_completed_ledger_revoker(Arc::new(move |identity| {
            root.revoke_provisional_inbound_ledger(identity);
        }));
        let root = runtime.root().clone();
        shared_inbound.set_publication_advance_notifier(Arc::new(move || {
            root.request_publication_advance();
        }));
    }

    // Attach the synchronous SHAMap node store before acquisitions begin.
    if let Some(ns) = runtime.root().node_store().as_ref() {
        shared_inbound.set_node_store(ns.clone());
    }
    if let Some(overlay_rt) = runtime.root().overlay_runtime() {
        {
            let mut guard = runtime
                .root()
                .inbound_transactions()
                .lock()
                .expect("inbound_transactions mutex");
            guard.set_peer_set_builder(Arc::new(overlay::OverlayPeerSetBuilder::new(
                overlay_rt.overlay(),
            )));
        }
        if let Ok(mut replayer) = runtime.root().get_ledger_replayer().lock() {
            replayer.set_peer_set_builder(Arc::new(overlay::OverlayPeerSetBuilder::new(
                overlay_rt.overlay(),
            )));
        } else {
            tracing::error!(target: "ledger", "ledger replayer lock poisoned; replay peer set remains unavailable");
        }
        shared_inbound.set_overlay_rt(overlay_rt);
    }

    // Install one typed lifecycle owner, then run its SHAMap plan turns on a
    // dedicated execution lane. This preserves Quaxar's Rust state-machine
    // ownership while matching rippled's essential boundary:
    // gotLedgerData/TimeoutCounter only enqueue work and jtLEDGER_DATA performs
    // reconstruction away from NetworkOPs and consensus.
    install_trusted_restart_baseline(runtime.root());
    // rippled JtAdvance: publication never runs on the consensus strand.
    match runtime.root().start_ledger_advance_worker(Arc::clone(&stop)) {
        Ok(handle) => worker_handles.push(handle),
        Err(error) => tracing::error!(
            target: "app",
            %error,
            "could not start the ledger-advance worker; publication stays inline"
        ),
    }
    shared_inbound.set_phase_mode_owner(runtime.root().network_ops_mode_owner());
    if shared_inbound.install_coordinator() {
        shared_inbound.coordinator_startup(startup_coordinator_phase(runtime.root()));
        if let Some(owner) = shared_inbound.spawn_coordinator_owner(Arc::clone(&stop)) {
            worker_handles.push(owner);
        }
        tracing::info!(
            target: "inbound_ledger",
            persistence_limit = 3,
            "dedicated serialized inbound-ledger coordinator enabled"
        );
    } else {
        tracing::error!(
            target: "inbound_ledger",
            "could not install production inbound-ledger coordinator"
        );
        return;
    }

    // Validation processing. The overlay invokes the installed validation
    // router synchronously on receipt (see QueuedInbound::on_validation,
    // which early-returns once a router is set), so there is no separate
    // forwarder thread or notify/queue fallback: the router runs the
    // validation job directly, matching rippled's synchronous
    // PeerImp::checkValidation -> NetworkOPsImp::recvValidation path.
    {
        if let Some(overlay_rt) = runtime.root().overlay_runtime() {
            install_manifest_drain_job(runtime.root(), overlay_rt.overlay());
            let validation_root = runtime.root().clone();
            let validation_overlay = overlay_rt.overlay();
            overlay_rt
                .overlay()
                .queued_inbound()
                .set_validation_router(Box::new(move |mut queued| {
                    // rippled 3.5.0 PeerImp::onMessage(TMValidation)
                    // (d58e19e42a): the key hashes the raw bytes, so a copy
                    // is found before any parse. A copy of bytes flagged bad
                    // is charged; a parse failure flags the bytes and is
                    // charged.
                    let charge = |fee: &resource::Charge, context: &str| {
                        if let Some(peer) = validation_overlay.find_peer_by_short_id(queued.peer_id) {
                            peer.charge(fee.clone(), context.to_owned());
                        }
                    };
                    match validation_overlay.admit_validation_bytes(queued.suppression, queued.peer_id) {
                        overlay::ValidationSourceAdmission::New => {}
                        overlay::ValidationSourceAdmission::Duplicate => return,
                        overlay::ValidationSourceAdmission::DuplicateOfBad => {
                            tracing::debug!(target: "overlay", peer = queued.peer_id,
                                "Validation: copy of an invalid validation");
                            charge(&resource::FEE_INVALID_DATA, "copy of an invalid validation");
                            return;
                        }
                    }
                    let now = validation_root.shared_time_keeper().close_time();
                    // The signer's master key if it is trusted (rippled
                    // 16b144b423): one lookup decides trust and the NodeID.
                    let mut trusted_master = None;
                    let validators = validation_root.validators();
                    let mut serial = protocol::SerialIter::new(&queued.message.validation);
                    let mut validation = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        protocol::STValidation::from_serial_iter(
                            &mut serial,
                            |signer| {
                                trusted_master = validators.get_trusted_key(*signer);
                                crate::consensus::rcl_validations::signer_node_id(
                                    signer,
                                    trusted_master,
                                    |key| validators.master_key(*key),
                                )
                            },
                            false,
                        )
                    }))
                    .ok()
                    .and_then(Result::ok);
                    let Some(ref mut parsed_validation) = validation else {
                        validation_overlay.flag_validation_bad(queued.suppression);
                        tracing::warn!(target: "overlay", peer = queued.peer_id,
                            "Validation: Exception, malformed validation");
                        charge(&resource::FEE_INVALID_DATA, "malformed validation");
                        return;
                    };
                    parsed_validation.set_seen(now.as_seconds());
                    let current = {
                        let validations = validation_root
                            .validations()
                            .validations()
                            .lock()
                            .expect("shared app validations mutex must not be poisoned");
                        consensus::rcl_support::is_current(
                            validations.parms(),
                            now,
                            NetClockTimePoint::from(parsed_validation.get_sign_time()),
                            NetClockTimePoint::from(parsed_validation.get_seen_time()),
                        )
                    };
                    // Not flagged bad: whether a validation is current
                    // depends on the time, not on its bytes.
                    if !current {
                        tracing::trace!(target: "overlay", peer = queued.peer_id,
                            "Validation: Not current");
                        charge(&resource::FEE_USELESS_DATA, "not current");
                        return;
                    }
                    let trusted = trusted_master.is_some();
                    // PeerImp::queueValidation: an operator who drops
                    // untrusted validations stops them here, before the
                    // signature check.
                    if !trusted
                        && validation_root
                            .relay_untrusted_validations_policy()
                            .should_drop()
                    {
                        return;
                    }
                    if !trusted
                        && (validation_overlay.peer_is_diverged(queued.peer_id)
                            || validation_root.load_fee_track_loaded_local())
                    {
                        return;
                    }
                    let job_type = if trusted {
                        crate::job::job_types::JobType::JtValidationT
                    } else {
                        crate::job::job_types::JobType::JtValidationUt
                    };
                    let job_app = validation_root.clone();
                    queued.validation = validation;
                    if !validation_root.job_queue().add_job(
                        job_type,
                        "checkValidation",
                        move || {
                            // Match rippled PeerImp::checkValidation ->
                            // NetworkOPsImp::recvValidation: process the
                            // validation synchronously on the validation job
                            // thread (signature check, ingress into
                            // Validations::add/updateTrie, relay). Running it
                            // here instead of forwarding a
                            // ConsensusEvent::Validation removes an extra
                            // shared-event-loop hop that could delay a trusted
                            // validation past the next consensus
                            // getPrevLedger read, which transiently skewed the
                            // preferred ledger and demoted the node out of
                            // full.
                            crate::consensus::driver::process_validation_inline(
                                &job_app,
                                Box::new(queued),
                            );
                        },
                    ) {
                        tracing::debug!(target: "consensus", "validation job rejected during shutdown");
                    }
                }));
        }
    }

    // Transaction relay router. PeerImp schedules `RcvCheckTx` on the JobQueue;
    // the worker stages the transaction and NetworkOPs schedules `JtBatch`.
    if let Some(overlay_rt) = runtime.root().overlay_runtime() {
        let router_root = runtime.root().clone();
        let job_queue = router_root.job_queue().clone();
        overlay_rt
            .overlay()
            .queued_inbound()
            .set_transaction_router(Box::new(move |peer_id, message| {
                // Mirror PeerImp::handleTransaction: record the inbound
                // source and reject a recently processed relay before it
                // consumes a JtTransaction worker. The source record also
                // prevents `should_relay` from echoing the transaction back
                // to this peer after it enters the local open ledger.
                let Some(network_ops_runtime) = router_root.network_ops_runtime() else {
                    return;
                };
                // rippled checks isNeedNetworkLedger before deserializing or
                // touching the HashRouter.
                if router_root.need_network_ledger() {
                    return;
                }
                if !should_schedule_relayed_transaction(
                    network_ops_runtime.hash_router().as_ref(),
                    message.id,
                    peer_id,
                ) {
                    return;
                }
                // A cold-syncing node used to apply and re-relay every peer
                // transaction to every peer, filling send queues until all
                // peers were disconnected (mainnet first sync, 2026-10-21).
                match classify_relayed_transaction(
                    false,
                    router_root.validated_ledger_age(),
                    job_queue.job_count(crate::job::job_types::JobType::JtTransaction),
                    router_root.config().max_transactions,
                ) {
                    RelayedTransactionAdmission::Schedule => {}
                    RelayedTransactionAdmission::QueueFull => {
                        tracing::info!(target: "overlay", "Transaction queue is full");
                        return;
                    }
                    RelayedTransactionAdmission::NeedNetworkLedger
                    | RelayedTransactionAdmission::NotSynchronized => {
                        tracing::trace!(target: "overlay", "No new transactions until synchronized");
                        return;
                    }
                }

                let root = router_root.clone();
                let queue = job_queue.clone();
                let inbound = message.message;
                let raw_transaction = inbound.raw_transaction;
                let relay_metadata = crate::tx_queue::transaction::TransactionRelayMetadata::new(
                    inbound.status,
                    inbound.receive_timestamp,
                    inbound.deferred,
                );
                let _ = queue.add_job(
                    crate::job::job_types::JobType::JtTransaction,
                    "RcvCheckTx",
                    move || {
                        let mut serial = protocol::SerialIter::new(&raw_transaction);
                        let st_tx =
                            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                protocol::STTx::from_serial_iter(&mut serial)
                            })) {
                                Ok(tx) => tx,
                                Err(_) => return,
                            };
                        let st_tx = Arc::new(st_tx);
                        let mut transaction: crate::SharedTransaction =
                            Arc::new(std::sync::Mutex::new(
                                crate::tx_queue::transaction::Transaction::new_with_relay_metadata(
                                    Arc::clone(&st_tx),
                                    relay_metadata,
                                ),
                            ));
                        if let Some(network_ops_runtime) = root.network_ops_runtime() {
                            let batch_root = root.clone();
                            let _ = network_ops_runtime.process_transaction(
                                &mut transaction,
                                false,
                                false,
                                false,
                                || batch_root.enqueue_network_ops_transaction_batch(),
                                || {},
                            );
                        }
                    },
                );
            }));
    }

    // Replay delta router. This is the live bridge for the parity-flow edge
    // `peer replay response -> LedgerReplayer::got_replay_delta`; malformed
    // payloads are charged exactly where rippled rejects them in PeerImp.
    if let Some(overlay_rt) = runtime.root().overlay_runtime() {
        let router_root = runtime.root().clone();
        let router_overlay = overlay_rt.overlay();
        overlay_rt
            .overlay()
            .queued_inbound()
            .set_replay_delta_response_router(Box::new(move |peer_id, response| {
                if !router_root.on_replay_delta_response(&response)
                    && let Some(peer) = router_overlay.find_peer_by_short_id(peer_id)
                {
                    peer.charge(
                        (*resource::FEE_INVALID_DATA).clone(),
                        "replay_delta_response".to_owned(),
                    );
                }
            }));
    }

    // Ledger-replay request/response routing. These are the peer-facing
    // counterparts of LedgerReplayMsgHandler.cpp's four message methods.
    if let Some(overlay_rt) = runtime.root().overlay_runtime() {
        let overlay = overlay_rt.overlay();
        let inbound = overlay.queued_inbound();
        let request_root = runtime.root().clone();
        let request_overlay = Arc::clone(&overlay);
        // `PeerImp::onMessage(TMProofPathRequest)`: charged on receipt, and
        // refused while the peer's send queue is busy, before the job and
        // again in it (rippled d160d1f9cb).
        inbound.set_proof_path_request_router(Box::new(move |peer_id, request| {
            let Some(peer) = request_overlay.find_peer_by_short_id(peer_id) else {
                return;
            };
            if !admit_ledger_replay_request(peer.as_ref(), LedgerReplayRequest::ProofPath) {
                return;
            }
            let job_root = request_root.clone();
            let job_overlay = Arc::clone(&request_overlay);
            let _ = request_root.job_queue().add_job(
                crate::job::job_types::JobType::JtReplayReq,
                "RcvProofPReq",
                move || {
                    let Some(peer) = job_overlay.find_peer_by_short_id(peer_id) else {
                        return;
                    };
                    if !ledger_replay_job_may_serve(peer.as_ref(), LedgerReplayRequest::ProofPath) {
                        return;
                    }
                    let response = job_root.proof_path_response_for(&request);
                    finish_ledger_replay_request(
                        peer.as_ref(),
                        LedgerReplayRequest::ProofPath,
                        response.error,
                        || {
                            overlay::Message::new(
                                overlay::ProtocolMessage::new(
                                    overlay::ProtocolPayload::ProofPathResponse(response),
                                ),
                                None,
                            )
                        },
                    );
                },
            );
        }));

        let proof_root = runtime.root().clone();
        let proof_overlay = Arc::clone(&overlay);
        inbound.set_proof_path_response_router(Box::new(move |peer_id, response| {
            if !proof_root.on_proof_path_response(&response)
                && let Some(peer) = proof_overlay.find_peer_by_short_id(peer_id)
            {
                peer.charge(
                    (*resource::FEE_INVALID_DATA).clone(),
                    "proof_path_response".to_owned(),
                );
            }
        }));

        let delta_root = runtime.root().clone();
        let delta_overlay = Arc::clone(&overlay);
        // `PeerImp::onMessage(TMReplayDeltaRequest)`, as for a proof path.
        inbound.set_replay_delta_request_router(Box::new(move |peer_id, request| {
            let Some(peer) = delta_overlay.find_peer_by_short_id(peer_id) else {
                return;
            };
            if !admit_ledger_replay_request(peer.as_ref(), LedgerReplayRequest::ReplayDelta) {
                return;
            }
            let job_root = delta_root.clone();
            let job_overlay = Arc::clone(&delta_overlay);
            let _ = delta_root.job_queue().add_job(
                crate::job::job_types::JobType::JtReplayReq,
                "RcvReplDReq",
                move || {
                    let Some(peer) = job_overlay.find_peer_by_short_id(peer_id) else {
                        return;
                    };
                    if !ledger_replay_job_may_serve(peer.as_ref(), LedgerReplayRequest::ReplayDelta)
                    {
                        return;
                    }
                    let response = job_root.replay_delta_response_for(&request);
                    finish_ledger_replay_request(
                        peer.as_ref(),
                        LedgerReplayRequest::ReplayDelta,
                        response.error,
                        || {
                            overlay::Message::new(
                                overlay::ProtocolMessage::new(
                                    overlay::ProtocolPayload::ReplayDeltaResponse(response),
                                ),
                                None,
                            )
                        },
                    );
                },
            );
        }));
    }

    // LedgerData router
    if let Some(overlay_rt) = runtime.root().overlay_runtime() {
        let router_root = runtime.root().clone();
        let router_overlay = overlay_rt.overlay();
        let router_shared_inbound = Arc::clone(&shared_inbound);
        overlay_rt
            .overlay()
            .queued_inbound()
            .set_ledger_data_router(Box::new(move |peer_id, message| {
                use overlay::Overlay;

                if !ledger_data_sequence_is_admissible(
                    message.r#type,
                    message.ledger_seq,
                    router_root.validated_ledger_seq(),
                    router_root.validated_ledger_age(),
                ) {
                    router_shared_inbound.note_wire_ledger_data_invalid_hash();
                    // Each node judges the range by its own validated ledger,
                    // so a relay may pass on data out of range here: dropped,
                    // but not charged (rippled e6137b4f8d). A candidate set
                    // naming a sequence is still invalid data.
                    if message.r#type == 3
                        && let Some(peer) = router_overlay.find_peer_by_short_id(peer_id)
                    {
                        peer.charge(
                            (*resource::FEE_INVALID_DATA).clone(),
                            "TMLedgerData invalid ledger sequence".to_owned(),
                        );
                    }
                    return overlay::inbound::LedgerDataIngressDisposition::Delivered;
                }

                // PeerImp validates the node vector before cookie relaying.
                // In particular, an empty candidate payload is invalid data,
                // not a harmless incomplete response.
                if !ledger_data_nodes_are_admissible(message.nodes.len()) {
                    router_shared_inbound.note_wire_ledger_data_invalid_hash();
                    if let Some(peer) = router_overlay.find_peer_by_short_id(peer_id) {
                        peer.charge(
                            (*resource::FEE_INVALID_DATA).clone(),
                            "TMLedgerData invalid node count".to_owned(),
                        );
                    }
                    return LedgerDataIngressDisposition::Delivered;
                }

                // Request-cookie relay (matching rippled PeerImp::onMessage TMLedgerData)
                if let Some(cookie) = message.request_cookie {
                    router_shared_inbound.note_wire_ledger_data_relayed();
                    relay_ledger_data_reply(
                        |id| router_overlay.find_peer_by_short_id(id),
                        peer_id,
                        cookie,
                        message,
                    );
                    return LedgerDataIngressDisposition::Delivered; // Don't process relayed responses locally
                }

                let Some(hash) = Uint256::from_slice(&message.ledger_hash) else {
                    router_shared_inbound.note_wire_ledger_data_invalid_hash();
                    return LedgerDataIngressDisposition::Delivered;
                };
                let sender = router_overlay.find_peer_by_short_id(peer_id);
                match message.r#type {
                    3 => {
                        // PeerImp::onMessage(TMLedgerData) moves candidate-set
                        // processing to JtTxnData. Keep the peer callback
                        // bounded: `got_data` can advance a SHAMap acquisition.
                        let acquiring = router_root
                            .inbound_transactions()
                            .lock()
                            .expect("inbound_transactions mutex")
                            .is_acquiring(hash);
                        let requests = sender.as_ref().and_then(|peer| peer.requests());
                        let requested = acquiring
                            && requests
                                .is_some_and(|requests| requests.consume_tx_set_request(hash));
                        let jobs = requests.map_or(0, |requests| requests.tx_set_data_jobs());
                        if !candidate_data_is_admissible(acquiring, requested, jobs) {
                            tracing::debug!(target: "consensus", peer_id, %hash, acquiring,
                                "TMLedgerData: candidate data dropped before taking a job");
                            return LedgerDataIngressDisposition::Delivered;
                        }
                        let candidate_root = router_root.clone();
                        let candidate_overlay = router_overlay.clone();
                        let queued_message = message;
                        let counted = sender.clone();
                        if let Some(requests) = counted.as_ref().and_then(|peer| peer.requests()) {
                            requests.begin_tx_set_data_job();
                        }
                        let job_counted = counted.clone();
                        if !router_root.job_queue().add_job(
                            crate::job::job_types::JobType::JtTxnData,
                            "RcvPeerData",
                            move || {
                                process_candidate_ledger_data(
                                    &candidate_root,
                                    &candidate_overlay,
                                    peer_id,
                                    hash,
                                    queued_message,
                                    requested,
                                );
                                if let Some(requests) =
                                    job_counted.as_ref().and_then(|peer| peer.requests())
                                {
                                    requests.end_tx_set_data_job();
                                }
                            },
                        ) {
                            if let Some(requests) =
                                counted.as_ref().and_then(|peer| peer.requests())
                            {
                                requests.end_tx_set_data_job();
                            }
                            tracing::debug!(target: "consensus", peer_id,
                                "candidate ledger-data job rejected during shutdown");
                        }
                    }
                    0..=2 => {
                        // The data is used whether or not it answers a request
                        // made of its sender, but only a sender it answers is
                        // asked for more straight away (rippled e6137b4f8d).
                        let requested = sender
                            .as_ref()
                            .and_then(|peer| peer.requests())
                            .is_some_and(|requests| requests.consume_ledger_data_request(hash));
                        // M4.2-C3: coordinator-owned sessions admit and route
                        // through the coordinator first. The coordinator
                        // enforces the bounded packet/byte budget and enqueues
                        // an owned PacketAdmitted event; an admitted frame is
                        // never routed twice. `Unmatched` (no coordinator
                        // route) falls through to the legacy actor admission
                        // path so base/transaction unmatched replies keep
                        // their source-equivalent useless-data charge.
                        if router_shared_inbound.coordinator_installed() {
                            use crate::ledger::inbound_ledgers::CoordinatorLedgerDataDisposition;
                            let disposition = router_shared_inbound
                                .coordinator_route_ledger_data(peer_id, &message, requested);
                            match disposition {
                                // No coordinator route: fall through only to
                                // the rippled-equivalent unmatched treatment.
                                // In coordinator mode the registry returns
                                // `Unmatched` before consulting any legacy
                                // actor, so state nodes may seed fetch-pack
                                // while base/transaction replies retain their
                                // source-equivalent useless-data charge.
                                CoordinatorLedgerDataDisposition::Unmatched => {}
                                // Admission capacity exhausted: the overlay
                                // retains the frame for retry, with no
                                // actor-side effect and no peer charge.
                                CoordinatorLedgerDataDisposition::Deferred => {
                                    return LedgerDataIngressDisposition::Deferred;
                                }
                                // Consumed by the coordinator owner loop or a
                                // terminal session; never routed again.
                                CoordinatorLedgerDataDisposition::Delivered
                                | CoordinatorLedgerDataDisposition::Terminal => {
                                    return LedgerDataIngressDisposition::Delivered;
                                }
                                // Malformed coordinator payload: dropped. rippled
                                // 3.5.0 (e6137b4f8d) charges no ledger data, as
                                // an older relay forwards it unchecked.
                                CoordinatorLedgerDataDisposition::Invalid => {
                                    tracing::debug!(target: "inbound", %hash, peer_id,
                                        "TMLedgerData invalid node payload");
                                    return LedgerDataIngressDisposition::Delivered;
                                }
                            }
                        }
                        return route_bootstrap_ledger_data(
                            &router_shared_inbound,
                            hash,
                            peer_id,
                            &message,
                        );
                    }
                    _ => {}
                }
                LedgerDataIngressDisposition::Delivered
            }));
        let drained = overlay_rt
            .overlay()
            .queued_inbound()
            .drain_ledger_data_to_router();
        if drained > 0 {
            tracing::info!(target: "consensus", drained, "Replayed buffered ledger-data packets after router installation");
        }
    }

    // Wire instant-wake notification for proposals arriving from peers.
    // This removes the 50ms poll latency in the consensus strand loop.
    if let Some(overlay_rt) = runtime.root().overlay_runtime() {
        let notify_root = runtime.root().clone();
        overlay_rt
            .overlay()
            .queued_inbound()
            .set_proposal_notify(Box::new(move || {
                notify_root.notify_consensus_event();
            }));
    }

    fn startup_coordinator_phase(root: &ApplicationRoot) -> acquisition::SyncPhase {
        if root.config().start_valid {
            if let (Some(lcl), Some(published)) = (root.closed_ledger(), root.published_ledger()) {
                return acquisition::SyncPhase::Full {
                    lcl: acquisition::LedgerIdentity::new(
                        *lcl.header().hash.as_uint256(),
                        lcl.header().seq,
                    ),
                    published: acquisition::LedgerIdentity::new(
                        *published.header().hash.as_uint256(),
                        published.header().seq,
                    ),
                };
            }
        }
        acquisition::SyncPhase::Connected
    }

    fn recover_deferred_replay_parent(
        root: &ApplicationRoot,
        shared_inbound: &Arc<crate::ledger::inbound_ledgers::InboundLedgers>,
        shared_completed_rx: &std::sync::mpsc::Receiver<
            crate::ledger::inbound_ledgers::CompletedInboundLedger,
        >,
        stop: &AtomicBool,
        sweep_interval_seconds: u64,
    ) -> bool {
        let Some(initial) = root.pending_replay_startup() else {
            return true;
        };

        // The replay parent must become a normal completed inbound ledger before
        // it can be installed as the closed ledger. Do not start a consensus
        // strand against a synthetic or partial parent, and do not block that
        // strand waiting for peer I/O: acquisition workers and the overlay router
        // continue independently while this bootstrap coordinator retries.
        //
        // M6-D: when the coordinator is installed it owns the mode from
        // `install_coordinator`; the recovery intent is submitted as acquire
        // demand (a coordinator input fact) instead of this direct Syncing
        // write. The legacy write remains the rollback path for the
        // coordinator-less setup. rippled reaches the same Syncing state via
        // NetworkOPs `setState` from `InboundLedgers::acquire` promotion
        // (`NetworkOPs.cpp` `beginConsensus`/`setState` paths).
        if !shared_inbound.coordinator_installed() {
            root.set_network_ops_operating_mode_with_reason(
                crate::NetworkOpsOperatingMode::Syncing,
                "replay_parent_recovery",
            );
        }
        tracing::info!(target: "bootstrap",
            parent_seq = initial.parent_seq,
            parent_hash = %initial.parent_hash,
            "requesting incomplete replay parent through inbound history acquisition"
        );

        let mut last_sweep = std::time::Instant::now();
        let sweep_interval = Duration::from_secs(sweep_interval_seconds.max(1));
        while !stop.load(Ordering::Acquire) {
            let Some(pending) = root.pending_replay_startup() else {
                return true;
            };

            // acquire() only starts/touches an acquisition and returns immediately.
            // Its worker-owned AccountStateSF/TransactionStateSF lifecycle writes
            // all accepted nodes and performs the NodeStore sync before exposing a
            // completed ledger here.
            //
            // M6-D: in coordinator mode acquire() mints a coordinator session and
            // returns None for a new start, exactly like rippled
            // `InboundLedgers::acquire`. The durable completion then arrives on
            // the completed-ledger channel the strand would otherwise drain (it is
            // not yet spawned while replay is gated). Consume that channel here so
            // replay can proceed; the coordinator durably persisted the parent
            // before the handoff, so the skipped strand `storeLedger` is redundant.
            let coordinator_mode = shared_inbound.coordinator_installed();
            // The registry's `need_network_ledger` admission gate rejects
            // `History` acquires whenever the derived atomic is true. Legacy
            // replay startups never set the atomic (StartUpType::Replay), but
            // the coordinator derives it true for `Connected`/`Syncing`, so the
            // replay parent must be requested as `Generic` in coordinator mode:
            // it is a required startup ledger, not history backfill.
            let parent_reason = if coordinator_mode {
                crate::ledger::inbound_ledgers::AcquireReason::Generic
            } else {
                crate::ledger::inbound_ledgers::AcquireReason::History
            };
            let parent_complete = if coordinator_mode {
                shared_inbound.acquire(pending.parent_hash, pending.parent_seq, parent_reason);
                let mut complete = false;
                while let Ok(completed) = shared_completed_rx.try_recv() {
                    if completed.ledger.header().hash.as_uint256() == &pending.parent_hash {
                        complete = true;
                    }
                }
                complete
            } else {
                shared_inbound
                    .acquire(pending.parent_hash, pending.parent_seq, parent_reason)
                    .is_some()
            };
            if parent_complete {
                match replay_startup_ledger_from_storage(
                    root,
                    pending.start_ledger.as_deref(),
                    pending.trap_tx_hash,
                ) {
                    Ok(ReplayStartupResult::Complete) => {
                        root.clear_pending_replay_startup(pending.parent_hash);
                        tracing::info!(target: "bootstrap",
                            parent_seq = pending.parent_seq,
                            parent_hash = %pending.parent_hash,
                            "inbound history acquisition completed replay parent; replay startup resumed"
                        );
                        return true;
                    }
                    Ok(ReplayStartupResult::ParentIncomplete(updated)) => {
                        // A completed acquisition must normally make this false.
                        // Retain the exact (possibly reloaded) request rather than
                        // admitting a partial parent if a store/backend race is
                        // observed; the existing sweep/retry lifecycle will retry.
                        root.defer_replay_startup(updated);
                    }
                    Err(error) => {
                        tracing::error!(target: "bootstrap", %error,
                            "replay startup failed after parent acquisition"
                        );
                        root.signal_stop(format!(
                            "replay startup failed after historical parent acquisition: {error}"
                        ));
                        return false;
                    }
                }
            }

            // NetworkOps normally owns this at the configured sweep cadence. It
            // has not been started while replay is gated, so invoke the same
            // registry lifecycle here to allow failed history requests to age out
            // and retry without any consensus-strand work.
            if last_sweep.elapsed() >= sweep_interval {
                shared_inbound.sweep();
                last_sweep = std::time::Instant::now();
            }
            root.wait_consensus_or_timeout(Duration::from_millis(250));
        }
        false
    }

    if !recover_deferred_replay_parent(
        runtime.root(),
        &shared_inbound,
        &shared_completed_rx,
        stop.as_ref(),
        configured_sweep_interval_seconds,
    ) {
        // The coordinator either observed shutdown or recorded a fatal replay
        // error. In both cases no strand was started, so stop the shared
        // acquisition workers before returning to the bootstrap owner.
        shared_inbound.stop();
        return;
    }

    // ===================================================================
    // Spawn NetworkOpsStrand — it owns the ConsensusRunner and drives
    // proposals, timer ticks, accept, checkAccept, tryAdvance, mode
    // promotion, and history backfill on its own dedicated thread.
    // The strand also now handles storeLedger drain and pending acquisition.
    // ===================================================================
    let mut strand = NetworkOpsStrand::spawn(NetworkOpsStrandDeps {
        root: runtime.root().clone(),
        consensus_rt: Arc::clone(&consensus_rt),
        shared_inbound: Arc::clone(&shared_inbound),
        configured_ledger_history,
        configured_ledger_fetch_size: crate::NodeSizeResourceProfile::for_node_size(
            runtime.root().status_rpc_node_size().as_deref(),
        )
        .ledger_fetch_size,
        min_peer_count: if runtime.root().config().start_valid {
            0
        } else {
            runtime.root().config().network_quorum
        },
        shared_completed_rx: Some(shared_completed_rx),
    });

    // `TransactionAcquire::mapComplete` publishes directly into the sole
    // consensus FIFO. There is no intermediate receiver/forwarder that a
    // later heartbeat could overtake. Saturation returns false so
    // InboundTransactions retains its durable replay marker.
    {
        let ingress = strand.ingress.clone();
        runtime
            .root()
            .inbound_transactions()
            .lock()
            .expect("inbound_transactions mutex")
            .set_map_complete_sink(Arc::new(move |hash, set| ingress.publish_tx_set(hash, set)));
    }

    // ===================================================================
    // Wire verified trusted proposals into the same FIFO as consensus timers.
    // Proposals arriving from peers enter the strand command FIFO directly,
    // bypassing the polling loop without creating another ordering domain.
    // ===================================================================
    if let Some(overlay_rt) = runtime.root().overlay_runtime() {
        let consensus_ingress = strand.ingress.clone();
        let proposal_root = runtime.root().clone();
        let proposal_overlay = overlay_rt.overlay();
        overlay_rt
            .overlay()
            .queued_inbound()
            .set_proposal_router(Box::new(move |proposal| {
                // rippled 3.5.0 16b144b423: one getTrustedKey lookup decides
                // trust (the signer's master key if trusted).
                let trusted = proposal_root
                    .validators()
                    .get_trusted_key(proposal.public_key)
                    .is_some();
                let policy = proposal_root.relay_untrusted_proposals_policy();
                // Drop policy precedes HashRouter source admission and the
                // later signature check, exactly as in PeerImp::onMessage.
                if !trusted && policy.should_drop() {
                    return;
                }
                if !proposal_overlay.admit_proposal_source(
                    proposal.suppression,
                    proposal.public_key,
                    proposal.peer_id,
                ) {
                    return;
                }
                let cluster = proposal_overlay
                    .find_peer_by_short_id(proposal.peer_id)
                    .is_some_and(|peer| peer.cluster());
                if !trusted
                    && (proposal_overlay.peer_is_diverged(proposal.peer_id)
                        || (!cluster && proposal_root.load_fee_track_loaded_local()))
                {
                    return;
                }
                let ingress = consensus_ingress.clone();
                let job_root = proposal_root.clone();
                let job_type = if trusted {
                    crate::job::job_types::JobType::JtProposalT
                } else {
                    crate::job::job_types::JobType::JtProposalUt
                };
                if !proposal_root
                    .job_queue()
                    .add_job(job_type, "checkPropose", move || {
                        // Only cluster traffic bypasses the scheduled
                        // signature check. Untrusted traffic never enters the
                        // consensus strand; it may still relay under `all`.
                        if !cluster && !proposal.check_sign() {
                            // rippled PeerImp::checkPropose charges a bad
                            // signature.
                            tracing::warn!(target: "consensus", peer = proposal.peer_id,
                                "Proposal fails sig check");
                            if let Some(peer) = job_root.overlay_runtime().and_then(|overlay_rt| {
                                overlay_rt.overlay().find_peer_by_short_id(proposal.peer_id)
                            }) {
                                peer.charge(
                                    (*resource::FEE_INVALID_SIGNATURE).clone(),
                                    "Proposal fails sig check".to_owned(),
                                );
                            }
                            return;
                        }
                        if trusted {
                            // rippled's JtProposalT calls directly into the
                            // mutex-protected consensus engine, so a busy
                            // consensus owner applies backpressure rather than
                            // silently discarding a trusted proposal. The
                            // strand is Quaxar's single owner; blocking until
                            // it drains is the equivalent lossless handoff.
                            if !ingress.publish_trusted_proposal(proposal) {
                                tracing::debug!(
                                    target: "consensus",
                                    "trusted proposal dropped because the consensus strand stopped"
                                );
                            }
                        } else if policy.should_relay() || cluster {
                            if let Some(overlay_runtime) = job_root.overlay_runtime() {
                                overlay_runtime.overlay().relay_proposal(
                                    proposal.message,
                                    proposal.suppression,
                                    proposal.public_key,
                                );
                            }
                        }
                    })
                {
                    tracing::debug!(target: "consensus", "proposal job rejected during shutdown");
                }
            }));
    }

    // ===================================================================
    // NEW: Wire get_ledger_router → JobQueue dispatch
    // GetLedger requests are dispatched directly to the job queue from the
    // network thread, matching rippled's PeerImp::onMessage(TMGetLedger).
    // ===================================================================
    if let Some(overlay_rt) = runtime.root().overlay_runtime() {
        let router_root = runtime.root().clone();
        let router_overlay_rt = Arc::clone(&overlay_rt);
        // rippled PeerImp/LedgerMaster::getEarliestFetch use fetchDepth (the
        // configured [fetch_depth] clamped to online_delete), not
        // ledger_history.
        let get_ledger_fetch_depth = runtime.root().ledger_fetch_depth();
        overlay_rt
            .overlay()
            .queued_inbound()
            .set_get_ledger_router(Box::new(move |peer_id, message| {
                // PeerImp rejects a request more than ten ledgers ahead while
                // the validated ledger is fresh. This app-owned router has the
                // live LedgerMaster age/sequence required for that check.
                if router_root.validated_ledger_age() <= Duration::from_secs(10)
                    && message.ledger_seq.is_some_and(|seq| {
                        seq > router_root
                            .validated_ledger_seq()
                            .unwrap_or_default()
                            .saturating_add(10)
                    })
                {
                    // A relay judges the sequence by its own validated ledger,
                    // so one ahead of this node passes on requests this node
                    // finds out of range: dropped, not charged (677472aa7a).
                    if message.request_cookie.is_some() {
                        tracing::debug!(target: "overlay", peer_id,
                            "TMGetLedger: relayed request for ledger sequence out of range");
                        return;
                    }
                    if let Some(peer) = router_overlay_rt.overlay().find_peer_by_short_id(peer_id) {
                        peer.charge(
                            (*resource::FEE_INVALID_DATA).clone(),
                            "TMGetLedger invalid ledger sequence".to_owned(),
                        );
                    }
                    return;
                }
                // A relayed request skips the per-request charge, which its
                // relay charged its origin. Any peer can set the cookie, so it
                // pays a minimum instead, admitted and charged before it takes
                // a job (rippled 677472aa7a).
                if message.request_cookie.is_some() {
                    let Some(peer) = router_overlay_rt.overlay().find_peer_by_short_id(peer_id)
                    else {
                        return;
                    };
                    let Some(fee) = admit_relayed_get_ledger(peer.as_ref(), &message) else {
                        tracing::debug!(target: "overlay", peer_id,
                            "TMGetLedger: relayed requests are over their allowance");
                        return;
                    };
                    peer.charge(fee, "TMGetLedger: relayed request minimum".to_owned());
                }
                let req = overlay::PeerMessage { peer_id, message };
                // `PeerImp::onMessage(TMGetLedger)` queues every valid request,
                // including liTS_CANDIDATE, on JtLedgerReq. Candidate-set map
                // walks are just as peer-controlled and must not run inline on
                // the overlay callback path.
                let job_root = router_root.clone();
                let job_overlay_rt = Arc::clone(&router_overlay_rt);
                router_root.job_queue().add_job(
                    crate::job::job_types::JobType::JtLedgerReq,
                    "RcvGetLedger",
                    move || {
                        serve_one_get_ledger_request(
                            &job_root,
                            &job_overlay_rt,
                            req,
                            get_ledger_fetch_depth,
                        );
                    },
                );
            }));
    }

    // ===================================================================
    // NEW: Wire get_objects_router → JobQueue dispatch
    // GetObjectByHash/FetchPack requests are dispatched directly to the job
    // queue from the network thread.
    // ===================================================================
    if let Some(overlay_rt) = runtime.root().overlay_runtime() {
        let router_root = runtime.root().clone();
        let router_overlay_rt = Arc::clone(&overlay_rt);
        let router_shared_inbound = Arc::clone(&shared_inbound);
        // `LedgerMaster::getEarliestFetch` uses the configured history depth.
        // Keep that policy with the live overlay router rather than deriving a
        // separate retention range in a transport-only helper.
        let fetch_pack_depth = runtime.root().ledger_fetch_depth();
        overlay_rt
            .overlay()
            .queued_inbound()
            .set_get_objects_router(Box::new(move |peer_id, message| {
                let msg_envelope = overlay::PeerMessage { peer_id, message };
                let msg = &msg_envelope.message;
                // A query asking for too many objects is charged whatever its
                // type (rippled 5fdfbc988e `rejectOversized`).
                if msg.query && msg.objects.len() > HARD_MAX_REPLY_NODES {
                    if let Some(peer) = router_overlay_rt.overlay().find_peer_by_short_id(peer_id) {
                        peer.charge(
                            overlay::peer_requests::compute_oversized_get_object_by_hash_fee(
                                true,
                                HARD_MAX_REPLY_NODES,
                            ),
                            "oversized get object request".to_owned(),
                        );
                    }
                    return;
                }
                // PeerImp's send-queue overload admission applies to every
                // query before dispatching by object type, including FetchPack
                // and otTRANSACTIONS requests.
                if msg.query
                    && router_overlay_rt
                        .overlay()
                        .find_peer_by_short_id(peer_id)
                        .is_some_and(|peer| {
                            !get_object_query_send_queue_is_admissible(peer.as_ref())
                        })
                {
                    tracing::debug!(target: "overlay", peer_id, "GetObject: Large send queue");
                    return;
                }
                if !msg.query {
                    // rippled 3.5.0 (5fdfbc988e, 514f295f92): a reply is
                    // accepted only for what this node asked its sender for,
                    // and the rest is charged.
                    let Some(peer) = router_overlay_rt.overlay().find_peer_by_short_id(peer_id)
                    else {
                        return;
                    };
                    let is_fetch_pack = msg.r#type
                        == overlay::message::wire::tm_get_object_by_hash::ObjectType::OtFetchPack
                            as i32;
                    let ledger_master = router_root
                        .ledger_master_runtime()
                        .map(|runtime| runtime.ledger_master());

                    if is_fetch_pack {
                        let outcome = take_fetch_pack_reply(msg, peer.requests(), |seq| {
                            ledger_master
                                .as_ref()
                                .is_some_and(|master| master.have_ledger(seq))
                        });
                        let stored = outcome.store.len();
                        for (hash, data) in outcome.store {
                            // InboundLedgers and LedgerMaster share the one
                            // rippled-parity fetch-pack cache owner.
                            router_shared_inbound.store_fetch_pack(hash, data);
                        }
                        outcome.fee.apply(peer.as_ref());
                        tracing::debug!(target: "consensus", peer_id,
                            pack_seq = outcome.pack_seq, stored, progress = outcome.progress,
                            "processed fetch-pack reply");
                        if !outcome.got_fetch_pack {
                            return;
                        }
                        let dispatch = ledger_master.as_ref().is_none_or(|master| {
                            master.got_fetch_pack(outcome.progress, outcome.pack_seq)
                        });
                        if dispatch {
                            let ready_root = router_root.clone();
                            let ready_inbound = Arc::clone(&router_shared_inbound);
                            let ready_master = ledger_master.clone();
                            let rejected_master = ledger_master.clone();
                            let queued = router_root.job_queue().add_job(
                                crate::job::job_types::JobType::JtLedgerData,
                                "GotFetchPack",
                                move || {
                                    // A reply can contain no useful/complete
                                    // nodes; it still releases the single-flight
                                    // completion path, as in gotFetchPack.
                                    ready_root.signal_fetch_pack_ready();
                                    ready_inbound.finish_fetch_pack_pass();
                                    if let Some(master) = ready_master {
                                        master.finish_got_fetch_pack();
                                    }
                                },
                            );
                            if !queued {
                                // `gotFetchPack` owns an atomic single-flight
                                // flag. Clear it synchronously when shutdown
                                // refuses the completion job.
                                if let Some(master) = rejected_master {
                                    master.finish_got_fetch_pack();
                                }
                            }
                        }
                        return;
                    }

                    let outcome = take_object_reply(msg, peer.requests());
                    let stored = outcome.store.len();
                    for (hash, data) in outcome.store {
                        router_shared_inbound.store_fetch_pack(hash, data);
                    }
                    outcome.fee.apply(peer.as_ref());
                    if should_schedule_coordinator_fetch_pack_wake(
                        stored,
                        router_shared_inbound.coordinator_installed(),
                    ) {
                        // Coordinator plans request state and transaction nodes
                        // through TMGetObjectByHash. Those replies populate the
                        // same fetch-pack cache as rippled's PeerImp reply path,
                        // but are not `otFETCH_PACK` and therefore do not enter
                        // LedgerMaster's gotFetchPack single-flight. Wake the
                        // coordinator through its typed pass on JtLedgerData,
                        // never from the overlay callback: this makes the newly
                        // cached nodes visible to the owning plan immediately
                        // and preserves the no-blocking-ingress boundary.
                        let ready_inbound = Arc::clone(&router_shared_inbound);
                        let _ = router_root.job_queue().add_job(
                            crate::job::job_types::JobType::JtLedgerData,
                            "CoordinatorGetObjectReply",
                            move || ready_inbound.finish_fetch_pack_pass(),
                        );
                    }
                } else if msg.r#type
                    == overlay::message::wire::tm_get_object_by_hash::ObjectType::OtFetchPack as i32
                {
                    // PeerImp handles FetchPack separately from generic object
                    // serving: fast admission happens on ingress, then the
                    // expensive history/map traversal is serialized on JtPack.
                    let Some(peer) = router_overlay_rt.overlay().find_peer_by_short_id(peer_id)
                    else {
                        return;
                    };
                    match classify_fetch_pack_request(
                        router_root.load_fee_track_loaded_local(),
                        router_root.validated_ledger_age(),
                        router_root
                            .job_queue()
                            .job_count(crate::job::job_types::JobType::JtPack),
                        msg.ledger_hash.as_deref(),
                    ) {
                        FetchPackAdmission::Busy => (),
                        FetchPackAdmission::Malformed => {
                            peer.charge(
                                (*resource::FEE_MALFORMED_REQUEST).clone(),
                                "FetchPack hash size malformed".to_owned(),
                            );
                        }
                        FetchPackAdmission::Accepted(ledger_hash) => {
                            peer.charge(
                                (*resource::FEE_HEAVY_BURDEN_PEER).clone(),
                                "FetchPack request".to_owned(),
                            );
                            let job_root = router_root.clone();
                            let job_overlay_rt = Arc::clone(&router_overlay_rt);
                            let job_peer_id = peer_id;
                            let issued_at = std::time::Instant::now();
                            let job_fetch_depth = fetch_pack_depth;
                            let _ = router_root.job_queue().add_job(
                                crate::job::job_types::JobType::JtPack,
                                "MakeFetchPack",
                                move || {
                                    serve_fetch_pack_request(
                                        &job_root,
                                        &job_overlay_rt,
                                        job_peer_id,
                                        ledger_hash,
                                        issued_at,
                                        job_fetch_depth,
                                    );
                                },
                            );
                        }
                    }
                } else if msg.r#type
                    == overlay::message::wire::tm_get_object_by_hash::ObjectType::OtTransactions
                        as i32
                {
                    // PeerImp routes reduce-relay object requests through its
                    // dedicated JtRequestedTxn lane and answers with a
                    // TMTransactions batch rather than a GetObjects reply.
                    let Some(peer) = router_overlay_rt.overlay().find_peer_by_short_id(peer_id)
                    else {
                        return;
                    };
                    if !peer.tx_reduce_relay_enabled() {
                        peer.charge(
                            (*resource::FEE_MALFORMED_REQUEST).clone(),
                            "TMGetObjectByHash transactions disabled".to_owned(),
                        );
                        return;
                    }
                    // The batch size and hashes are checked by the job, after
                    // this request has paid for its admission (`doTransactions`).
                    let job_root = router_root.clone();
                    let job_overlay_rt = Arc::clone(&router_overlay_rt);
                    if !router_root.job_queue().add_job(
                        crate::job::job_types::JobType::JtRequestedTxn,
                        "DoTxs",
                        move || {
                            serve_requested_transactions(&job_root, &job_overlay_rt, &msg_envelope);
                        },
                    ) {
                        tracing::debug!(target: "overlay", peer_id,
                            "requested-transaction job rejected during shutdown");
                        return;
                    }
                    // Charged on admission, like an object request (rippled
                    // 76e2ddd917).
                    peer.charge(
                        (*resource::FEE_MODERATE_BURDEN_PEER).clone(),
                        "received a transactions request".to_owned(),
                    );
                } else {
                    match classify_generic_get_object_request(
                        msg.ledger_hash.as_deref(),
                        msg.objects.len(),
                    ) {
                        GenericGetObjectAdmission::MalformedLedgerHash => {
                            if let Some(peer) =
                                router_overlay_rt.overlay().find_peer_by_short_id(peer_id)
                            {
                                peer.charge(
                                    (*resource::FEE_MALFORMED_REQUEST).clone(),
                                    "get object ledger hash".to_owned(),
                                );
                            }
                        }
                        GenericGetObjectAdmission::Oversized => {
                            if let Some(peer) =
                                router_overlay_rt.overlay().find_peer_by_short_id(peer_id)
                            {
                                peer.charge(
                                    (*resource::FEE_INVALID_DATA).clone(),
                                    "oversized get object request".to_owned(),
                                );
                            }
                        }
                        GenericGetObjectAdmission::Accepted => {
                            let job_root = router_root.clone();
                            let job_overlay_rt = Arc::clone(&router_overlay_rt);
                            let queued = router_root.job_queue().add_job(
                                crate::job::job_types::JobType::JtLedgerReq,
                                "RcvGetObjByHash",
                                move || {
                                    serve_get_object_by_hash_request(
                                        &job_root,
                                        &job_overlay_rt,
                                        &msg_envelope,
                                    );
                                },
                            );
                            // PeerImp bills this base burden only after bounded
                            // job admission succeeds, closing the enqueue-flood
                            // window without charging shutdown rejections.
                            if queued
                                && let Some(peer) =
                                    router_overlay_rt.overlay().find_peer_by_short_id(peer_id)
                            {
                                peer.charge(
                                    (*resource::FEE_MODERATE_BURDEN_PEER).clone(),
                                    "received a get object by hash request".to_owned(),
                                );
                            }
                        }
                    }
                }
            }));
    }

    // TransactionAcquire is a TimeoutCounter with a 250 ms interval in
    // rippled. Keep its retry/add-peer cadence independent from the one-second
    // cache/overlay housekeeping loop below.
    {
        let candidate_stop = Arc::clone(&stop);
        let candidate_root = runtime.root().clone();
        worker_handles.push(
            std::thread::Builder::new()
                .name("candidate-acquire-timer".into())
                .spawn(move || {
                    while !candidate_stop.load(Ordering::Acquire) {
                        std::thread::sleep(CANDIDATE_ACQUIRE_TICK);
                        if candidate_stop.load(Ordering::Acquire) {
                            break;
                        }
                        candidate_root
                            .inbound_transactions()
                            .lock()
                            .expect("inbound_transactions mutex")
                            .tick_pending_acquires();
                    }
                })
                .expect("spawn candidate-acquire-timer thread"),
        );
    }

    // ===================================================================
    // NEW: Spawn housekeeping timer thread (1s interval)
    // Handles validator list draining, inbound_transactions tick, and
    // TreeNodeCache sweep — matching rippled's doSweep timer.
    // ===================================================================
    {
        let hk_stop = Arc::clone(&stop);
        let hk_runtime = Arc::clone(&runtime);
        let hk_shared_inbound = Arc::clone(&shared_inbound);
        let hk_sweep_interval = configured_sweep_interval_seconds;
        worker_handles.push(
            std::thread::Builder::new()
            .name("housekeeping-timer".into())
            .spawn(move || {
                // rippled sweeps TreeNodeCache every SweepInterval (60s for medium)
                let mut last_cache_sweep = std::time::Instant::now();
                while !hk_stop.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_secs(1));
                    if hk_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let root = hk_runtime.root();

                    // TreeNodeCache sweep — matching rippled's doSweep which calls
                    // nodeFamily_.sweep() at SweepInterval cadence (config-based per node_size).
                    // InboundLedgers::sweep belongs to this same doSweep cadence:
                    // rippled does not sweep inbound ledgers on every overlay tick.
                    if last_cache_sweep.elapsed() >= Duration::from_secs(hk_sweep_interval) {
                        run_application_sweep(
                            root.temp_node_cache(),
                            &ProductionApplicationSweep {
                                root,
                                inbound: hk_shared_inbound.as_ref(),
                            },
                        );

                        last_cache_sweep = std::time::Instant::now();
                    }

                    let Some(overlay_rt) = root.overlay_runtime() else {
                        continue;
                    };

                    // ─── Overlay timer duties (matching rippled OverlayImpl::Timer) ───
                    // Ping peers every 60s and delete_idle_peers every 4s.
                    {
                        use overlay::Overlay;

                        // delete_idle_peers every 4 ticks (matching CHECK_IDLE_PEERS = 4)
                        static IDLE_TICK: std::sync::atomic::AtomicU32 =
                            std::sync::atomic::AtomicU32::new(0);
                        let tick = IDLE_TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if tick.is_multiple_of(4) {
                            overlay_rt.overlay().delete_idle_peers();
                        }

                        // relay_history sweep every 60s — prunes entries for disconnected peers
                        // preventing unbounded memory growth on long-lived nodes.
                        static LAST_RELAY_SWEEP: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        let now_secs = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let last_sweep =
                            LAST_RELAY_SWEEP.load(std::sync::atomic::Ordering::Relaxed);
                        if now_secs.saturating_sub(last_sweep) >= 60 {
                            LAST_RELAY_SWEEP.store(now_secs, std::sync::atomic::Ordering::Relaxed);
                            overlay_rt.overlay().sweep_relay_history(5000);
                        }

                        // OverlayImpl calls sendEndpoints every second, but
                        // PeerFinder::buildEndpointsForPeers handouts only when
                        // its 151-second broadcast deadline is due. Build a
                        // distinct, bounded handout for each peer: an IPv6
                        // unspecified self entry at hop 0 plus filtered live
                        // endpoints, never a once-per-second full fanout.
                        static LAST_ENDPOINT_HANDOUT_SECS: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        let now_secs = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let last_handout = LAST_ENDPOINT_HANDOUT_SECS
                            .load(std::sync::atomic::Ordering::Relaxed);
                        if now_secs.saturating_sub(last_handout)
                            >= ENDPOINT_HANDOUT_INTERVAL.as_secs()
                        {
                            LAST_ENDPOINT_HANDOUT_SECS.store(
                                now_secs,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            let peers = overlay_rt.overlay().active_peers();
                            let listener_port = overlay_rt
                                .listener_setup()
                                .map(|setup| setup.port);
                            let candidates = peers
                                .iter()
                                .map(|peer| peer.remote_address())
                                .collect::<Vec<_>>();
                            let now = std::time::Instant::now();

                            for peer in &peers {
                                let endpoints_v2 = build_endpoint_handout(
                                    listener_port,
                                    peer.remote_address(),
                                    candidates.iter().copied(),
                                    |endpoint, hops| {
                                        if peer.should_filter_recent_endpoint(
                                            endpoint,
                                            hops,
                                            now,
                                            ENDPOINT_HANDOUT_TTL,
                                        ) {
                                            return false;
                                        }
                                        peer.remember_recent_endpoint(
                                            endpoint,
                                            hops,
                                            now,
                                            ENDPOINT_HANDOUT_TTL,
                                        );
                                        true
                                    },
                                );
                                if !endpoints_v2.is_empty() {
                                    peer.send(overlay::Message::new(
                                        overlay::ProtocolMessage::new(
                                            overlay::ProtocolPayload::Endpoints(
                                                overlay::TmEndpoints {
                                                    version: 2,
                                                    endpoints_v2,
                                                },
                                            ),
                                        ),
                                        None,
                                    ));
                                }
                            }
                        }

                        // Per-peer PeerImp timers send cookie-bound pings and
                        // enforce the matching timeout. Do not duplicate that
                        // lifecycle in this global housekeeping loop.
                    }

                    // Manifests are drained by the single JtManifest job
                    // (rippled 3.5.0 1d952bdc29), not by this loop.
                    let (validator_lists, validator_list_collections) =
                        take_validator_list_inbound(&overlay_rt.overlay());

                    // Drain validator list messages and apply them to the local UNL
                    let messages = validator_lists;
                    if !messages.is_empty() {
                        for msg in messages {
                            let tm = &msg.message;
                            if validator_list_manifest_oversized(&tm.manifest, std::iter::empty()) {
                                charge_oversized_validator_list_manifest(
                                    root,
                                    msg.peer_id,
                                    "ValidatorList",
                                );
                                continue;
                            }
                            let manifest_b64 = basics::base64::base64_encode(&tm.manifest);
                            let blob_info = crate::validator::validator_list::ValidatorBlobInfo {
                                blob: basics::base64::base64_encode(&tm.blob),
                                signature: basics::str_hex::str_hex(&tm.signature),
                                manifest: None,
                            };
                            let hash = crate::validator::validator_list::validator_list_collection_hash(
                                &manifest_b64,
                                tm.version,
                                std::slice::from_ref(&blob_info),
                            );
                            let stats = root.apply_validator_lists_from_peer(
                                msg.peer_id,
                                &manifest_b64,
                                tm.version,
                                &[blob_info],
                                String::new(),
                                hash,
                            );
                            synchronize_unl_blocked(root);
                            broadcast_validator_list_collection(root, &stats, hash);
                            tracing::trace!(
                                target: "overlay",
                                version = tm.version,
                                ?stats,
                                "applied TMValidatorList from peer"
                            );
                        }
                    }

                    // v2 validator-list collections use the same application
                    // and replay semantics as v1, but preserve all current and
                    // pending blobs for peers that negotiated the v2 feature.
                    for collection in validator_list_collections {
                        apply_validator_list_collection_from_peer(
                            root,
                            collection.peer_id,
                            &collection.message,
                        );
                    }
                }
            })
            .expect("spawn housekeeping-timer thread"),
        );
    }

    // ===================================================================
    // Wait for stop signal (replaces the polling while loop)
    // All duties are now callback-driven or timer-driven.
    // ===================================================================
    while !stop.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(500));
    }

    // Mirror ApplicationImp::run: NetworkOPs stops first, then the active
    // InboundLedgers registry quiesces its acquisitions and worker pool before
    // bootstrap returns to MainRuntime::shutdown (which stops NodeStore).
    strand.stop();
    shared_inbound.stop();
    for handle in worker_handles {
        let _ = handle.join();
    }
    tracing::info!(target: "consensus", "Overlay service loop stopped");
}

/// PeerFinder::Tuning::kSecondsPerMessage. OverlayImpl ticks every second,
/// but peer endpoint handouts are intentionally much less frequent.
const ENDPOINT_HANDOUT_INTERVAL: Duration = Duration::from_secs(151);
const ENDPOINT_HANDOUT_TTL: Duration = Duration::from_secs(30);
const ENDPOINT_HANDOUT_LIMIT: usize = 12; // 2 * PeerFinder::kMaxHops

fn canonical_endpoint_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(ipv6) => ipv6
            .to_ipv4_mapped()
            .map(std::net::IpAddr::V4)
            .unwrap_or(std::net::IpAddr::V6(ipv6)),
        std::net::IpAddr::V4(_) => ip,
    }
}

/// Bootstrap-local equivalent of PeerFinder::Logic::buildEndpointsForPeers:
/// give each target a bounded, deduplicated handout and let its recent-endpoint
/// state suppress repeated work. Active peer addresses are the live endpoints
/// available to this bootstrap-owned runtime; the application PeerFinder owns
/// longer-lived cache discovery separately.
fn build_endpoint_handout<F>(
    listening_port: Option<u16>,
    recipient: std::net::SocketAddr,
    candidates: impl IntoIterator<Item = std::net::SocketAddr>,
    mut admit: F,
) -> Vec<overlay::message::wire::tm_endpoints::TmEndpointv2>
where
    F: FnMut(std::net::SocketAddr, u32) -> bool,
{
    let mut endpoints = Vec::with_capacity(ENDPOINT_HANDOUT_LIMIT);
    if let Some(port) = listening_port {
        endpoints.push(overlay::message::wire::tm_endpoints::TmEndpointv2 {
            // Rippled advertises an unspecified IPv6 address: recipients use
            // their socket's remote address for hop-zero self advertisements.
            endpoint: std::net::SocketAddr::new(std::net::Ipv6Addr::UNSPECIFIED.into(), port)
                .to_string(),
            hops: 0,
        });
    }

    let mut seen_ips = std::collections::BTreeSet::new();
    let candidates = candidates
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
    for endpoint in candidates {
        if endpoints.len() >= ENDPOINT_HANDOUT_LIMIT
            || canonical_endpoint_ip(endpoint.ip()) == canonical_endpoint_ip(recipient.ip())
        {
            continue;
        }
        let hops = 1;
        if !seen_ips.insert(canonical_endpoint_ip(endpoint.ip())) || !admit(endpoint, hops) {
            continue;
        }
        endpoints.push(overlay::message::wire::tm_endpoints::TmEndpointv2 {
            endpoint: endpoint.to_string(),
            hops,
        });
    }
    endpoints
}

const MAX_MANIFEST_BYTES: usize = 358;

/// Select startup manifest gossip like rippled OverlayImpl::getManifestsMessage:
/// every listed (trusted) manifest precedes an independently capped tail of
/// untrusted gossip. The caller snapshots cache bytes before consulting the
/// ValidatorList, avoiding manifest-cache/validator-list lock inversion.
fn trusted_first_manifest_payloads(
    entries: impl IntoIterator<Item = (bool, Vec<u8>)>,
    manifest_limits: ManifestLimits,
) -> Vec<Vec<u8>> {
    let mut trusted = Vec::new();
    let mut untrusted = Vec::new();
    for (is_trusted, serialized) in entries {
        if is_trusted {
            trusted.push(serialized);
        } else {
            untrusted.push(serialized);
        }
    }
    // rippled 54cfdda00b: trusted manifests are never dropped. max_trusted_count
    // only sizes the largest accepted message; it must not cap relay contents,
    // since dropping a trusted manifest would delay a validator key rotation.
    trusted.extend(
        untrusted
            .into_iter()
            .take(manifest_limits.max_untrusted_count),
    );
    trusted
}

/// The application root attaches an early generic provider while constructing
/// the overlay. Reinstall it after manifests and ValidatorList have loaded so
/// newly connected peers receive all listed identities first, then only the
/// bounded untrusted tail used by the reference startup gossip path.
fn install_trusted_first_manifest_provider(root: &crate::ApplicationRoot) {
    let Some(overlay_rt) = root.overlay_runtime() else {
        return;
    };
    let manifests = Arc::clone(root.manifest_cache());
    let validators = root.validators();
    let manifest_limits = root.manifest_limits();
    overlay_rt
        .overlay()
        .set_manifests_message_provider(move || {
            let entries = manifests
                .relayable_serialized_manifests()
                .into_iter()
                .filter_map(|serialized| {
                    if serialized.len() > crate::validator::validator_list::MAX_MANIFEST_BYTES {
                        return None;
                    }
                    let manifest = crate::state::manifest::deserialize_manifest(&serialized)?;
                    Some((validators.listed(manifest.master_key), serialized))
                });
            let payloads = trusted_first_manifest_payloads(entries, manifest_limits);
            // Whether our own manifest goes to the new peer: VHS and explorers
            // learn a validator's manifest (and so its domain) only from peers
            // that received it.
            let includes_own = validators.local_public_key().is_some_and(|own| {
                payloads.iter().any(|serialized| {
                    crate::state::manifest::deserialize_manifest(serialized)
                        .is_some_and(|manifest| manifest.master_key == own)
                })
            });
            tracing::info!(
                target: "overlay",
                event = "manifests_sent",
                total = payloads.len(),
                includes_own,
                "sending manifests to a newly connected peer"
            );
            let list = payloads
                .into_iter()
                .map(|stobject| overlay::message::wire::TmManifest { stobject })
                .collect::<Vec<_>>();
            (!list.is_empty()).then(|| {
                overlay::ProtocolMessage::new(overlay::ProtocolPayload::Manifests(
                    overlay::TmManifests {
                        list,
                        ..Default::default()
                    },
                ))
            })
        });
}

fn synchronize_unl_blocked(root: &crate::ApplicationRoot) {
    root.set_unl_blocked(root.validators().unl_blocked());
}

/// `Config::validatorListThreshold`: no value and explicit zero select the
/// computed default; a nonzero threshold must be a single positive integer no
/// greater than the number of configured publisher keys.
fn validator_list_threshold_from_config(
    config: &BasicConfig,
    publisher_key_count: usize,
) -> Result<Option<usize>, String> {
    let values = config.section("validator_list_threshold").values();
    match values {
        [] => Ok(None),
        [raw] => {
            let threshold = raw.trim().parse::<usize>().map_err(|_| {
                "[validator_list_threshold] must contain a non-negative integer".to_owned()
            })?;
            if threshold == 0 {
                return Ok(None);
            }
            if threshold > publisher_key_count {
                return Err(
                    "Value in config section [validator_list_threshold] exceeds the number of configured list keys"
                        .to_owned(),
                );
            }
            Ok(Some(threshold))
        }
        _ => Err(
            "Config section [validator_list_threshold] should contain single value only".to_owned(),
        ),
    }
}

/// Convert a peer collection only after the same bounded manifest admission
/// used by `Manifest.cpp`; version and blob-count checks mirror PeerImp.
fn validator_list_collection_blobs(
    collection: &overlay::TmValidatorListCollection,
) -> Option<(String, u32, Vec<crate::ValidatorBlobInfo>)> {
    if collection.version < 2
        || collection.manifest.is_empty()
        || collection.manifest.len() > crate::validator::validator_list::MAX_MANIFEST_BYTES
        || collection.blobs.is_empty()
        || collection.blobs.len() > crate::validator::validator_list::MAX_SUPPORTED_BLOBS
    {
        return None;
    }
    let mut blobs = Vec::with_capacity(collection.blobs.len());
    for blob in &collection.blobs {
        if blob.manifest.as_ref().is_some_and(|manifest| {
            manifest.len() > crate::validator::validator_list::MAX_MANIFEST_BYTES
        }) {
            return None;
        }
        blobs.push(crate::ValidatorBlobInfo {
            blob: basics::base64::base64_encode(&blob.blob),
            signature: basics::str_hex::str_hex(&blob.signature),
            manifest: blob
                .manifest
                .as_ref()
                .map(|manifest| basics::base64::base64_encode(manifest)),
        });
    }
    Some((
        basics::base64::base64_encode(&collection.manifest),
        collection.version,
        blobs,
    ))
}

#[derive(Debug)]
struct ValidatorListCollectionMessage {
    message: overlay::Message,
    hash: Uint256,
}

fn build_validator_list_collection_messages(
    collection: &crate::ValidatorListCollectionForBroadcast,
    peer_sequence: usize,
    max_message_size: usize,
) -> Vec<ValidatorListCollectionMessage> {
    let blobs = collection
        .blobs
        .iter()
        .filter(|entry| entry.sequence > peer_sequence)
        .filter_map(|entry| {
            Some(overlay::message::wire::ValidatorBlobInfo {
                manifest: entry
                    .blob
                    .manifest
                    .as_ref()
                    .map(|manifest| basics::base64::base64_decode(manifest)),
                blob: basics::base64::base64_decode(&entry.blob.blob),
                signature: basics::string_utilities::str_unhex(&entry.blob.signature)?,
            })
        })
        .collect::<Vec<_>>();
    if blobs.is_empty() {
        return Vec::new();
    }

    fn build_part(
        version: u32,
        manifest: &[u8],
        blobs: &[overlay::message::wire::ValidatorBlobInfo],
        max_message_size: usize,
        messages: &mut Vec<ValidatorListCollectionMessage>,
    ) {
        let collection = overlay::TmValidatorListCollection {
            version,
            manifest: manifest.to_vec(),
            blobs: blobs.to_vec(),
        };
        let payload = overlay::ProtocolPayload::ValidatorListCollection(collection);
        if overlay::HEADER_BYTES.saturating_add(payload.encoded_len()) <= max_message_size {
            let hash = protocol::sha512_half(payload.encode_to_vec());
            messages.push(ValidatorListCollectionMessage {
                message: overlay::Message::new(overlay::ProtocolMessage::new(payload), None),
                hash,
            });
        } else if blobs.len() > 1 {
            let middle = blobs.len() / 2;
            build_part(
                version,
                manifest,
                &blobs[..middle],
                max_message_size,
                messages,
            );
            build_part(
                version,
                manifest,
                &blobs[middle..],
                max_message_size,
                messages,
            );
        }
    }

    let mut messages = Vec::new();
    build_part(
        collection.version.max(2),
        &basics::base64::base64_decode(&collection.manifest),
        &blobs,
        max_message_size,
        &mut messages,
    );
    messages
}

/// Send v2 collections with PeerImp-compatible recipient filtering, bounded
/// frames, and both original and emitted-message suppression records.
fn broadcast_validator_list_collection(
    root: &crate::ApplicationRoot,
    stats: &crate::PublisherListStats,
    hash: Uint256,
) {
    use overlay::{Overlay, ProtocolFeature};

    if stats.best_disposition() > crate::ListDisposition::KnownSequence {
        return;
    }
    let Some(publisher) = stats.publisher_key else {
        return;
    };
    let Some(to_skip) = root.validator_list_relay_skip(hash) else {
        return;
    };
    let Some(collection) = root.validators().collection_for_broadcast(publisher) else {
        return;
    };
    let Some(overlay_rt) = root.overlay_runtime() else {
        return;
    };
    for peer in overlay_rt.overlay().active_peers() {
        if to_skip.contains(&peer.id())
            || !peer.supports_feature(ProtocolFeature::ValidatorList2Propagation)
        {
            continue;
        }
        let peer_sequence = peer.publisher_list_sequence(publisher).unwrap_or_default();
        if peer_sequence >= collection.max_sequence {
            continue;
        }
        let messages = build_validator_list_collection_messages(
            &collection,
            peer_sequence,
            overlay::MAXIMUM_MESSAGE_SIZE,
        );
        // Match the reference empty-placeholder behavior: do not rebuild an
        // unsendable oversized collection for this peer on every refresh.
        peer.set_publisher_list_sequence(publisher, collection.max_sequence);
        for message in messages {
            peer.send(message.message);
            root.add_validator_list_suppression_peer(message.hash, peer.id());
        }
        root.add_validator_list_suppression_peer(hash, peer.id());
    }
}

/// Apply a received v2 collection through the shared ValidatorList state and
/// then run the bootstrap-owned UNL synchronization and v2 propagation.
fn apply_validator_list_collection_from_peer(
    root: &crate::ApplicationRoot,
    peer_id: overlay::PeerId,
    collection: &overlay::TmValidatorListCollection,
) {
    // rippled 3.5.0 a41c0679f2: reject oversized manifests before hashing or
    // applying the message, and charge kFeeMalformedData.
    if validator_list_manifest_oversized(
        &collection.manifest,
        collection
            .blobs
            .iter()
            .filter_map(|blob| blob.manifest.as_deref()),
    ) {
        charge_oversized_validator_list_manifest(root, peer_id, "ValidatorListCollection");
        return;
    }
    let Some((manifest, version, blobs)) = validator_list_collection_blobs(collection) else {
        return;
    };
    let hash = crate::validator::validator_list::validator_list_collection_hash(
        &manifest, version, &blobs,
    );
    let stats = root.apply_validator_lists_from_peer(
        peer_id,
        &manifest,
        version,
        &blobs,
        String::new(),
        hash,
    );
    synchronize_unl_blocked(root);
    broadcast_validator_list_collection(root, &stats, hash);
}

/// Whether a validator-list message carries a collection or blob manifest
/// over `kMaxManifestBase64` (rippled 3.5.0 a41c0679f2). rippled puts the
/// site's base64 text on the wire; this bound is never exceeded by an honest
/// peer under that encoding or under quaxar's decoded-bytes reading, so the
/// charge cannot hit one. A manifest between the raw and base64 bounds is
/// still refused, uncharged, by `validator_list_collection_blobs`.
fn validator_list_manifest_oversized<'a>(
    manifest: &[u8],
    mut blob_manifests: impl Iterator<Item = &'a [u8]>,
) -> bool {
    let max = crate::validator::validator_list::MAX_MANIFEST_BASE64_BYTES;
    manifest.len() > max || blob_manifests.any(|blob_manifest| blob_manifest.len() > max)
}

fn charge_oversized_validator_list_manifest(
    root: &crate::ApplicationRoot,
    peer_id: overlay::PeerId,
    message_type: &str,
) {
    tracing::warn!(target: "overlay", peer_id, "Ignored {message_type} with oversized manifest");
    if let Some(peer) = root
        .overlay_runtime()
        .and_then(|overlay_rt| overlay_rt.overlay().find_peer_by_short_id(peer_id))
    {
        peer.charge(
            (*resource::FEE_MALFORMED_DATA).clone(),
            "oversized manifest".to_owned(),
        );
    }
}

/// Atomically consume only bootstrap-owned validator queues, leaving every
/// unrelated inbound family to its designated consumer.
fn take_validator_list_inbound(
    overlay: &Arc<overlay::OverlayImpl>,
) -> (
    Vec<overlay::PeerMessage<overlay::TmValidatorList>>,
    Vec<overlay::PeerMessage<overlay::TmValidatorListCollection>>,
) {
    overlay.queued_inbound().take_validator_messages()
}

/// Install the manifest intake drain job (rippled 3.5.0
/// `OverlayImpl::armManifestDrainJob`, 1d952bdc29). The intake queue posts
/// the job when the first message arrives and no job is pending; a pass that
/// stops at its batch or time bound posts the follow-up.
fn install_manifest_drain_job(root: &crate::ApplicationRoot, overlay: Arc<overlay::OverlayImpl>) {
    let starter_root = root.clone();
    let starter_overlay = Arc::clone(&overlay);
    overlay
        .queued_inbound()
        .manifest_intake()
        .set_drain_starter(Box::new(move || {
            arm_manifest_drain_job(starter_root.clone(), Arc::clone(&starter_overlay))
        }));
}

fn arm_manifest_drain_job(
    root: crate::ApplicationRoot,
    overlay: Arc<overlay::OverlayImpl>,
) -> bool {
    let job_root = root.clone();
    root.job_queue().add_job(
        crate::job::job_types::JobType::JtManifest,
        "RcvManifests",
        move || {
            let intake = overlay.queued_inbound().manifest_intake();
            let rearm = intake.drain_pass(
                &|| job_root.job_queue().is_stopping(),
                &|peer_id| overlay.find_peer_by_short_id(peer_id).is_some(),
                &mut |peer_id, message| {
                    process_manifests_message(&job_root, &overlay, peer_id, message);
                },
            );
            if rearm {
                intake.arm();
            }
        },
    )
}

/// rippled 3.5.0 `OverlayImpl::onManifests`: apply one TMManifests message to
/// the validator manifest cache and relay the newly accepted entries.
///
/// Every trusted manifest is processed; untrusted ones stop once the
/// configured count has been handled. An invalid manifest charges the sender
/// `kFeeInvalidSignature` and ends the message. A manifest held in probation
/// or with its relay throttled is stored but not relayed.
fn process_manifests_message(
    root: &crate::ApplicationRoot,
    overlay: &Arc<overlay::OverlayImpl>,
    peer_id: overlay::PeerId,
    message: overlay::TmManifests,
) {
    use crate::state::manifest::ManifestDisposition;

    let total = message.list.len();
    let mut relay_list = Vec::new();
    let mut trusted_manifest_accepted = false;
    let max_untrusted_count = root.manifest_limits().max_untrusted_count;
    let mut untrusted_processed = 0usize;
    let mut skipped_untrusted = false;
    let mut throttled = 0usize;

    for (index, wire_manifest) in message.list.into_iter().enumerate() {
        if wire_manifest.stobject.len() > MAX_MANIFEST_BYTES {
            continue;
        }
        let Some(manifest) = crate::state::manifest::deserialize_manifest(&wire_manifest.stobject)
        else {
            tracing::debug!(target: "overlay", peer_id, "Malformed manifest #{}", index + 1);
            continue;
        };

        // Resolve trust before taking the manifest-cache lock.
        let master_key = manifest.master_key;
        let is_trusted = root.validators().listed(master_key);
        let Some(policy) =
            manifest_rate_limit_policy(is_trusted, &mut untrusted_processed, max_untrusted_count)
        else {
            skipped_untrusted = true;
            continue;
        };

        let disposition = root
            .manifest_cache()
            .apply_manifest_with_policy(manifest, policy);
        if disposition == ManifestDisposition::Invalid {
            // Every node verifies a manifest before relaying it, so a
            // well-behaved peer never sends one that fails here. One message
            // costs at most one failed check.
            if let Some(peer) = overlay.find_peer_by_short_id(peer_id) {
                peer.charge(
                    (*resource::FEE_INVALID_SIGNATURE).clone(),
                    "invalid manifest".to_owned(),
                );
            }
            tracing::debug!(target: "overlay", peer_id,
                "Manifests: stopped at #{} of {total}: invalid", index + 1);
            break;
        }
        if disposition == ManifestDisposition::UntrustedThrottled {
            throttled += 1;
        }
        if relay_accepted_manifest(disposition) {
            if is_trusted {
                root.manifest_cache().promote_to_trusted(&master_key);
                trusted_manifest_accepted = true;
            }
            relay_list.push(wire_manifest);
        }
    }

    if skipped_untrusted {
        if let Some(peer) = overlay.find_peer_by_short_id(peer_id) {
            peer.charge(
                (*resource::FEE_MALFORMED_REQUEST).clone(),
                "too many untrusted manifests".to_owned(),
            );
        }
        tracing::warn!(target: "overlay", peer_id,
            "Manifests: message had {total} entries; processed all trusted plus the first {max_untrusted_count} untrusted");
    }
    if throttled > 0 {
        tracing::debug!(target: "overlay", peer_id,
            "Manifests: {throttled} of {total} untrusted updates stored with relay deferred");
    }

    if trusted_manifest_accepted && let Err(error) = root.persist_manifest_caches() {
        tracing::error!(target: "manifest", %error,
            "failed to persist newly accepted trusted manifest");
    }

    if !relay_list.is_empty() {
        let message = overlay::Message::new(
            overlay::ProtocolMessage::new(overlay::ProtocolPayload::Manifests(
                overlay::TmManifests {
                    list: relay_list,
                    ..Default::default()
                },
            )),
            None,
        );
        // quaxar does not echo a peer's accepted manifests back to it.
        for peer in overlay.active_peers() {
            if peer.id() != peer_id {
                peer.send(message.clone());
            }
        }
    }
}

/// Apply rippled's trust-first `TMManifests` admission rule. Trusted entries
/// never consume the untrusted-work budget, so they remain processable after
/// a peer has sent its 300th untrusted manifest.
fn manifest_rate_limit_policy(
    is_trusted: bool,
    untrusted_processed: &mut usize,
    max_untrusted_count: usize,
) -> Option<crate::state::manifest::ManifestRateLimitCapPolicy> {
    if is_trusted {
        return Some(crate::state::manifest::ManifestRateLimitCapPolicy::Uncapped);
    }
    if *untrusted_processed >= max_untrusted_count {
        return None;
    }
    *untrusted_processed += 1;
    Some(crate::state::manifest::ManifestRateLimitCapPolicy::Capped)
}

fn relay_accepted_manifest(disposition: crate::state::manifest::ManifestDisposition) -> bool {
    disposition == crate::state::manifest::ManifestDisposition::Accepted
}

/// Matches PeerImp::processLedgerRequest: a request is refused while the
/// peer's send queue is busy for its type, `DROP_SEND_QUEUE` messages or
/// `DROP_SEND_QUEUE_BYTES` bytes, and bytes alone for a candidate set
/// (rippled d160d1f9cb). A relay cookie bypasses resource charging only; it
/// does not bypass this overload gate.
fn get_ledger_send_queue_is_admissible(itype: i32, peer: &dyn overlay::Peer) -> bool {
    !is_send_queue_busy_for(peer, itype)
}

/// The node IDs a TMGetLedger request is served, as rippled 3.5.0's
/// `onMessage(TMGetLedger)` job reads them (b8dedb8aae): at most
/// `SOFT_MAX_REPLY_NODES` are read, counting repeats, and a node ID listed
/// more than once is served once.
#[derive(Debug, Default, PartialEq, Eq)]
struct RequestedNodeIds {
    node_ids: Vec<shamap::nodes::node_id::SHAMapNodeId>,
    too_many: bool,
    repeats: bool,
}

/// `None` when a node ID does not parse, which rippled charges as invalid data.
fn requested_node_ids(message: &overlay::TmGetLedger) -> Option<RequestedNodeIds> {
    let mut requested = RequestedNodeIds::default();
    if message.itype == 0 {
        return Some(requested);
    }
    let mut seen = std::collections::BTreeSet::new();
    // Every node ID read counts, including those listed more than once.
    for (scanned, raw) in message.node_i_ds.iter().enumerate() {
        if scanned == overlay::SOFT_MAX_REPLY_NODES {
            requested.too_many = true;
            break;
        }
        let parsed = shamap::nodes::node_id::deserialize_shamap_node_id(raw)?;
        if seen.insert(parsed) {
            requested.node_ids.push(parsed);
        } else {
            requested.repeats = true;
        }
    }
    Some(requested)
}

/// Sends `message`, first charging `peer` by the reply's size if it is large
/// enough to be charged (`PeerImp::sendChargedReply`). Returns the cost.
fn send_charged_reply(peer: &dyn overlay::Peer, message: overlay::Message, context: &str) -> i32 {
    let fee = overlay::peer_requests::compute_reply_bytes_fee(message.get_buffer_size());
    let cost = fee.cost();
    if cost > 0 {
        peer.charge(fee, context.to_owned());
    }
    peer.send(message);
    cost
}

/// Relays a request this node cannot answer to the best peer with the data
/// and room for another request from the requester (`PeerImp::getLedger`,
/// `PeerImp::getTxSet`, rippled 677472aa7a).
fn relay_get_ledger_request(
    overlay_rt: &Arc<crate::runtime::overlay_runtime::AppOverlayRuntime>,
    req: &overlay::PeerMessage<overlay::TmGetLedger>,
    hash: Uint256,
    has_item: impl Fn(&Arc<dyn overlay::Peer>) -> bool,
) {
    use overlay::Overlay;

    let requester = req.peer_id;
    let mut best: Option<(i32, Arc<dyn overlay::Peer>)> = None;
    for peer in overlay_rt.overlay().active_peers() {
        if peer.id() == requester
            || !has_item(&peer)
            || !peer
                .requests()
                .is_none_or(|requests| requests.has_relayed_request_room(requester))
        {
            continue;
        }
        let score = peer.score(true);
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, peer));
        }
    }
    let Some((_, peer)) = best else {
        tracing::trace!(target: "overlay", %hash, "No peer to relay request to has room for it");
        return;
    };
    let fee = overlay::peer_requests::compute_relayed_request_fee(req.message.node_i_ds.len());
    let request = (requester, hash, req.message.itype);
    if !peer
        .requests()
        .is_none_or(|requests| requests.add_relayed_request(request, &fee))
    {
        return;
    }
    let mut relayed = req.message.clone();
    relayed.request_cookie = Some(u64::from(requester));
    peer.send(overlay::Message::new(
        overlay::ProtocolMessage::new(overlay::ProtocolPayload::GetLedger(relayed)),
        None,
    ));
}

/// The charge applied before a relayed TMGetLedger takes a job, or `None` when
/// the peer's relayed requests are over their allowance and it is dropped
/// (rippled 677472aa7a).
fn admit_relayed_get_ledger(
    peer: &dyn overlay::Peer,
    message: &overlay::TmGetLedger,
) -> Option<resource::Charge> {
    let listed = if message.itype == 0 {
        0
    } else {
        message.node_i_ds.len().min(overlay::SOFT_MAX_REPLY_NODES)
    };
    let fee = overlay::peer_requests::compute_relayed_request_fee(listed);
    if !peer
        .requests()
        .is_none_or(|requests| requests.admit_relayed_request(&fee))
    {
        return None;
    }
    Some(fee)
}

fn serve_one_get_ledger_request(
    root: &crate::ApplicationRoot,
    overlay_rt: &Arc<crate::runtime::overlay_runtime::AppOverlayRuntime>,
    mut req: overlay::PeerMessage<overlay::TmGetLedger>,
    fetch_depth: u32,
) {
    use overlay::Overlay;

    let itype = req.message.itype;
    let relayed = req.message.request_cookie.is_some();
    let Some(peer) = overlay_rt.overlay().find_peer_by_short_id(req.peer_id) else {
        return;
    };

    // Replies served since this relayed request was admitted may have used up
    // the allowance. It has paid its minimum, so it is dropped uncharged.
    if relayed
        && !peer
            .requests()
            .is_none_or(overlay::peer_requests::PeerRequestState::has_relayed_allowance)
    {
        tracing::debug!(target: "overlay", peer_id = req.peer_id,
            "TMGetLedger: relayed requests went over their allowance while queued");
        return;
    }

    let Some(requested) = requested_node_ids(&req.message) else {
        peer.charge(
            (*resource::FEE_INVALID_DATA).clone(),
            "TMGetLedger: Invalid node ID".to_owned(),
        );
        return;
    };
    // A relayed request is not charged for too many node IDs or for repeats,
    // which an older relay forwards unchanged; it paid the relayed minimum.
    if !relayed {
        if requested.too_many {
            peer.charge(
                (*resource::FEE_MODERATE_BURDEN_PEER).clone(),
                "TMGetLedger: too many node IDs".to_owned(),
            );
        }
        if requested.repeats {
            peer.charge(
                (*resource::FEE_USELESS_DATA).clone(),
                "TMGetLedger: duplicate node IDs".to_owned(),
            );
        }
    }
    // Reduce the request to the node IDs served, so a relay forwards no
    // excess or repeats.
    if requested.too_many || requested.repeats {
        req.message.node_i_ds = requested
            .node_ids
            .iter()
            .map(shamap::nodes::node_id::SHAMapNodeId::get_raw_string)
            .collect();
    }
    if !relayed {
        peer.charge(
            (*resource::FEE_MODERATE_BURDEN_PEER).clone(),
            "TMGetLedger: get ledger request".to_owned(),
        );
    }

    if !get_ledger_send_queue_is_admissible(itype, peer.as_ref()) {
        tracing::debug!(target: "overlay", peer_id = req.peer_id,
            "processLedgerRequest: Large send queue");
        return;
    }
    if itype != 3 && root.load_fee_track_loaded_local() && !peer.cluster() {
        return;
    }

    // `PeerImp::getLedger` selects by hash, then sequence, then ltCLOSED.
    let hash = if let Some(hash_bytes) = req.message.ledger_hash.as_deref() {
        match Uint256::from_slice(hash_bytes) {
            Some(h) => h,
            None => return,
        }
    } else if let Some(seq) = req.message.ledger_seq {
        // Seq-only request: look up hash from validated range.
        // rippled rejects sequences below getEarliestFetch() (PeerImp.cpp:3336).
        if let Some(lm_rt) = root.ledger_master_runtime() {
            let lm = lm_rt.ledger_master();
            if !sequence_is_fetchable_at_floor(seq, root.earliest_ledger_fetch(fetch_depth)) {
                return;
            }
            match lm.get_ledger_by_seq(seq, &ledger::NullLedgerJournal) {
                Some(ledger) if ledger.header().seq == seq => *ledger.header().hash.as_uint256(),
                _ => return,
            }
        } else {
            return;
        }
    } else if req.message.ltype == Some(2) {
        match root.closed_ledger() {
            Some(ledger) => *ledger.header().hash.as_uint256(),
            None => return,
        }
    } else {
        return;
    };

    let default_depth = if peer.is_high_latency() { 2 } else { 1 };
    let query_depth = req.message.query_depth.unwrap_or(default_depth);
    let reply_cookie = req.message.request_cookie.map(|c| c as u32);

    // Every node reply is charged by its size, so a large reply costs the
    // same whether the request was relayed or not (rippled 677472aa7a).
    let send_node_reply = |data: overlay::TmLedgerData| {
        let message = overlay::Message::new(
            overlay::ProtocolMessage::new(overlay::ProtocolPayload::LedgerData(data)),
            None,
        );
        if !relayed {
            send_charged_reply(peer.as_ref(), message, "TMGetLedger: reply size");
            return;
        }
        let cost = send_charged_reply(peer.as_ref(), message, "TMGetLedger: relayed reply size");
        if cost > 0
            && let Some(requests) = peer.requests()
        {
            requests.note_served_relayed_reply(cost);
        }
    };

    // liTS_CANDIDATE (3) uses InboundTransactions, not LedgerMaster.
    // Handle it before the ledger lookup which would early-return for
    // tx-set hashes that aren't ledger hashes.
    if itype == 3 {
        let set = root
            .inbound_transactions()
            .lock()
            .expect("inbound_transactions mutex")
            .get_set(hash, false);
        let Some(sync_tree) = set else {
            // `PeerImp::getTxSet` relays an indirect miss exactly once. The
            // cookie identifies the requesting peer so the eventual reply
            // routes back without a second relay loop.
            if req.message.query_type.is_some() && !relayed {
                relay_get_ledger_request(overlay_rt, &req, hash, |candidate| {
                    candidate.has_tx_set(hash)
                });
            }
            return;
        };
        let mut fetch = |_h: basics::sha_map_hash::SHAMapHash| -> Option<SharedTreeNode> { None };
        // Candidate sets follow the same requested-node traversal contract as
        // rippled: no transaction leaves, and the reply limits applied while
        // it is assembled.
        let nodes = shamap_reply_nodes(
            &sync_tree,
            &requested.node_ids,
            query_depth,
            false,
            &mut fetch,
        );
        if nodes.is_empty() {
            tracing::warn!(target: "consensus", %hash, "liTS_CANDIDATE: serialization produced empty nodes");
            return;
        }
        tracing::debug!(target: "consensus", %hash, nodes_count = nodes.len(),
            "liTS_CANDIDATE: sending response (as type 3)");
        send_node_reply(overlay::TmLedgerData {
            ledger_hash: hash.data().to_vec(),
            ledger_seq: 0,
            r#type: 3,
            nodes,
            request_cookie: reply_cookie,
            error: None,
        });
        return;
    }

    let Some(lm_rt) = root.ledger_master_runtime() else {
        return;
    };
    let lm = lm_rt.ledger_master();
    let earliest_fetch = root.earliest_ledger_fetch(fetch_depth);

    let ledger = lm
        .get_ledger_by_hash(basics::sha_map_hash::SHAMapHash::new(hash))
        .or_else(|| {
            root.closed_ledger()
                .filter(|ledger| ledger.header().hash.as_uint256() == &hash)
        });
    let Some(ledger) = ledger else {
        // `PeerImp::getLedger` relays an indirect miss only when it did not
        // already carry a cookie.
        if req.message.query_type.is_some() && !relayed {
            let sequence = req.message.ledger_seq.unwrap_or_default();
            relay_get_ledger_request(overlay_rt, &req, hash, |candidate| {
                candidate.has_ledger(hash, sequence)
            });
        }
        return;
    };
    // Apply the same earliest-fetch retention guard after every selector
    // resolves: hash, sequence, and ltCLOSED all share this PeerImp rule.
    if !sequence_is_fetchable_at_floor(ledger.header().seq, earliest_fetch) {
        return;
    }
    if req
        .message
        .ledger_seq
        .is_some_and(|sequence| sequence != ledger.header().seq)
    {
        if !relayed {
            peer.charge(
                (*resource::FEE_MALFORMED_REQUEST).clone(),
                "TMGetLedger resolved ledger sequence mismatch".to_owned(),
            );
        }
        return;
    }

    let mut reply = overlay::TmLedgerData {
        ledger_hash: hash.data().to_vec(),
        ledger_seq: ledger.header().seq,
        r#type: itype,
        nodes: Vec::new(),
        request_cookie: reply_cookie,
        error: None,
    };
    match itype {
        0 => {
            // li_BASE: header + state root + tx root (matching rippled sendLedgerBase)
            let header_data = protocol::serialize_ledger_header(&ledger.header(), false);
            reply.nodes.push(overlay::message::wire::TmLedgerNode {
                nodeid: None,
                nodedata: header_data,
                reference: None,
            });
            // State map root
            if !ledger.header().account_hash.is_zero() {
                if let Ok(root_data) = ledger.state_map().serialize_root() {
                    reply.nodes.push(overlay::message::wire::TmLedgerNode {
                        nodeid: None,
                        nodedata: root_data,
                        reference: None,
                    });
                }
            }
            // Tx map root
            if !ledger.header().tx_hash.is_zero() {
                if let Ok(root_data) = ledger.tx_map().serialize_root() {
                    reply.nodes.push(overlay::message::wire::TmLedgerNode {
                        nodeid: None,
                        nodedata: root_data,
                        reference: None,
                    });
                }
            }
            // `sendLedgerBase` sends the header without a size charge.
            peer.send(overlay::Message::new(
                overlay::ProtocolMessage::new(overlay::ProtocolPayload::LedgerData(reply)),
                None,
            ));
        }
        1 | 2 => {
            // liTX_NODE (1) or liAS_NODE (2): serve requested SHAMap nodes
            let map = if itype == 1 {
                ledger.tx_map()
            } else {
                ledger.state_map()
            };
            let store = root.node_fetcher_from_store();
            let mut fetch = |hash| store.as_ref().and_then(|fetch| fetch(hash));
            reply.nodes =
                shamap_reply_nodes(map, &requested.node_ids, query_depth, true, &mut fetch);
            if !reply.nodes.is_empty() {
                send_node_reply(reply);
            }
        }
        _ => {}
    }
}

/// Nodes for one liTX_NODE / liAS_NODE / liTS_CANDIDATE reply, as rippled's
/// `PeerImp::processLedgerRequest` builds them with `getNodeFat`: no new
/// requested node once `SOFT_MAX_REPLY_NODES` are collected or the node data
/// reaches `SOFT_MAX_REPLY_BYTES`, and at most `HARD_MAX_REPLY_NODES`
/// (rippled 3.5.0 b8dedb8aae).
///
/// A ledger's backed maps can release child nodes and reload them from the
/// node store. `fetch` must read the store, as rippled's `descendThrow`
/// does; with no store, a request below a released node found nothing and
/// the peer's request went unanswered.
type SharedTreeNode =
    basics::memory::intrusive_pointer::SharedIntrusive<shamap::nodes::tree_node::SHAMapTreeNode>;

fn shamap_reply_nodes<F>(
    map: &shamap::sync::SyncTree,
    node_ids: &[shamap::nodes::node_id::SHAMapNodeId],
    depth: u32,
    fat_leaves: bool,
    fetch: &mut F,
) -> Vec<overlay::message::wire::TmLedgerNode>
where
    F: FnMut(basics::sha_map_hash::SHAMapHash) -> Option<SharedTreeNode>,
{
    let mut nodes = Vec::new();
    let mut spent = 0usize;
    let exhausted = |spent: usize| spent >= overlay::peer_requests::SOFT_MAX_REPLY_BYTES;
    for node_id in node_ids {
        if nodes.len() >= overlay::SOFT_MAX_REPLY_NODES || exhausted(spent) {
            break;
        }
        let mut data = Vec::new();
        if map
            .get_node_fat(*node_id, &mut data, fat_leaves, depth, fetch)
            .is_ok()
        {
            for (nid, ndata) in data {
                if nodes.len() >= HARD_MAX_REPLY_NODES || exhausted(spent) {
                    break;
                }
                spent += ndata.len();
                nodes.push(overlay::message::wire::TmLedgerNode {
                    nodeid: Some(nid.get_raw_string()),
                    nodedata: ndata,
                    reference: None,
                });
            }
        }
    }
    nodes
}

/// What one TMGetObjectByHash reply leaves: the objects to cache and the
/// charge for the rest (rippled 3.5.0 5fdfbc988e, 514f295f92).
#[derive(Debug, Default)]
struct ObjectReplyOutcome {
    store: Vec<(Uint256, Vec<u8>)>,
    fee: overlay::peer_requests::RaisedCharge,
}

/// What one fetch pack leaves: as `ObjectReplyOutcome`, plus whether it
/// reaches `gotFetchPack` and with what.
#[derive(Debug, Default)]
struct FetchPackReplyOutcome {
    store: Vec<(Uint256, Vec<u8>)>,
    fee: overlay::peer_requests::RaisedCharge,
    /// Whether the pack is passed to `gotFetchPack`: it answered an awaited
    /// request and was not oversized.
    got_fetch_pack: bool,
    progress: bool,
    pack_seq: u32,
}

/// `PeerImp::chargeUnusedBytes`.
fn charge_unused_bytes(fee: &mut overlay::peer_requests::RaisedCharge, bytes: usize, reason: &str) {
    let charge = overlay::peer_requests::compute_reply_bytes_fee(bytes);
    if charge.cost() > 0 {
        fee.raise_to(charge, reason);
    }
}

/// `PeerImp::chargeUnawaited`.
fn charge_unawaited(
    fee: &mut overlay::peer_requests::RaisedCharge,
    late: bool,
    entries: usize,
    what: &str,
) {
    if late {
        fee.raise_to(
            (*resource::FEE_USELESS_DATA).clone(),
            &format!("late {what}"),
        );
        return;
    }
    fee.raise_to(
        overlay::peer_requests::compute_unrequested_fee(entries),
        &format!("unrequested {what}"),
    );
}

/// A by-hash reply is accepted only for objects this node asked its sender
/// for, and charged by the size of the data that answers no request
/// (`PeerImp::onObjectReply`, rippled 5fdfbc988e and 514f295f92).
fn take_object_reply(
    reply: &overlay::TmGetObjectByHash,
    requests: Option<&overlay::peer_requests::PeerRequestState>,
) -> ObjectReplyOutcome {
    use overlay::peer_requests::{
        Answer, FREE_OBJECTS_PER_REQUEST, compute_oversized_get_object_by_hash_fee,
        compute_unrequested_fee, message_total_size,
    };

    let mut outcome = ObjectReplyOutcome::default();
    let bytes = message_total_size(reply);
    // A reply holds at most the few objects this node's query asked for.
    if reply.objects.len() > FREE_OBJECTS_PER_REQUEST {
        outcome.fee.raise_to(
            compute_oversized_get_object_by_hash_fee(false, FREE_OBJECTS_PER_REQUEST),
            "oversized get object reply",
        );
        charge_unused_bytes(&mut outcome.fee, bytes, "oversized get object reply");
        return outcome;
    }

    // The objects with a usable hash. One too large to cache is dropped
    // without taking its request, which stays awaited.
    let mut keys = Vec::with_capacity(reply.objects.len());
    let mut data = Vec::with_capacity(reply.objects.len());
    let mut without_hash = 0usize;
    for object in &reply.objects {
        let Some(hash) = object.hash.as_deref().and_then(Uint256::from_slice) else {
            without_hash += 1;
            continue;
        };
        let bytes = object.data.as_deref().unwrap_or_default();
        if bytes.len() <= ledger::fetch_pack::FETCH_PACK_MAX_NODE_BYTES {
            keys.push((reply.r#type, hash));
            data.push(bytes);
        }
    }

    // No usable object, so no request is taken.
    if keys.is_empty() {
        charge_unused_bytes(
            &mut outcome.fee,
            bytes,
            "get object reply with no usable object",
        );
        if without_hash > 0 {
            outcome.fee.raise_to(
                compute_unrequested_fee(without_hash),
                "get object reply objects without a usable hash",
            );
        }
        return outcome;
    }

    let answers = requests.map_or_else(
        || vec![Answer::Unrequested; keys.len()],
        |requests| requests.take_object_requests(&keys),
    );
    let late = answers.contains(&Answer::Late);
    let unrequested = without_hash
        + answers
            .iter()
            .filter(|answer| **answer == Answer::Unrequested)
            .count();

    // Store each object whose request was awaited. The reply is charged by
    // its size less the data that answers a request, awaited or late.
    let mut used_bytes = 0usize;
    for ((key, object), answer) in keys.iter().zip(data).zip(&answers) {
        if *answer == Answer::Awaited {
            outcome.store.push((key.1, object.to_vec()));
        }
        if *answer != Answer::Unrequested {
            used_bytes += object.len();
        }
    }
    charge_unused_bytes(
        &mut outcome.fee,
        bytes - used_bytes.min(bytes),
        "unused get object reply data",
    );
    if late || unrequested > 0 {
        charge_unawaited(&mut outcome.fee, late, unrequested, "get object reply");
    }
    outcome
}

/// A fetch pack is accepted only when this node asked its sender for it
/// (`PeerImp::onFetchPackReply`, rippled 5fdfbc988e and 514f295f92).
fn take_fetch_pack_reply(
    pack: &overlay::TmGetObjectByHash,
    requests: Option<&overlay::peer_requests::PeerRequestState>,
    have_ledger: impl Fn(u32) -> bool,
) -> FetchPackReplyOutcome {
    use overlay::message::wire::tm_get_object_by_hash::ObjectType;
    use overlay::peer_requests::{
        Answer, compute_oversized_get_object_by_hash_fee, message_total_size,
    };

    let mut outcome = FetchPackReplyOutcome::default();
    let bytes = message_total_size(pack);
    if pack.objects.len() > ledger::fetch_pack::FETCH_PACK_MAX_OBJECTS {
        outcome.fee.raise_to(
            compute_oversized_get_object_by_hash_fee(
                false,
                ledger::fetch_pack::FETCH_PACK_MAX_OBJECTS,
            ),
            "oversized get object reply",
        );
        charge_unused_bytes(&mut outcome.fee, bytes, "oversized fetch pack");
        return outcome;
    }

    let answer = pack
        .ledger_hash
        .as_deref()
        .and_then(Uint256::from_slice)
        .zip(requests)
        .map_or(Answer::Unrequested, |(hash, requests)| {
            requests.take_object_requests(&[(ObjectType::OtFetchPack as i32, hash)])[0]
        });
    let late = answer == Answer::Late;
    if answer != Answer::Awaited {
        charge_unawaited(&mut outcome.fee, late, pack.objects.len(), "fetch pack");
    }
    if answer == Answer::Unrequested {
        charge_unused_bytes(&mut outcome.fee, bytes, "unrequested fetch pack");
        return outcome;
    }

    // Nothing is stored until an object names a ledger this node lacks, and
    // nothing from a late pack.
    let mut pack_seq = 0u32;
    let mut store_current = false;
    let mut used_bytes = 0usize;
    for object in &pack.objects {
        let Some(hash) = object.hash.as_deref().and_then(Uint256::from_slice) else {
            continue;
        };
        if let Some(ledger_seq) = object.ledger_seq
            && ledger_seq != pack_seq
        {
            pack_seq = ledger_seq;
            store_current = !late && !have_ledger(ledger_seq);
            outcome.progress |= store_current;
        }
        let data = object.data.as_deref().unwrap_or_default();
        // An object while no ledger is named is not used. One too large to
        // cache is not stored, and is charged by its size.
        if pack_seq == 0 || data.len() > ledger::fetch_pack::FETCH_PACK_MAX_NODE_BYTES {
            continue;
        }
        if store_current {
            outcome.store.push((hash, data.to_vec()));
        }
        used_bytes += data.len();
    }
    // makeFetchPack names a ledger on every object, so a pack naming none is
    // useless.
    if pack_seq == 0 {
        outcome.fee.raise_to(
            (*resource::FEE_USELESS_DATA).clone(),
            "get object fetch pack without ledger",
        );
    }
    charge_unused_bytes(
        &mut outcome.fee,
        bytes - used_bytes.min(bytes),
        "unused fetch pack data",
    );
    outcome.got_fetch_pack = !late;
    outcome.pack_seq = pack_seq;
    outcome
}

/// FetchPack requests use dedicated PeerImp/JtPack admission, rather than the
/// generic `JtLedgerReq` node-store route. This mirrors the reference limits:
/// never queue under local load, when the validated ledger is old, or once the
/// pack queue already contains more than ten waiting jobs.
const FETCH_PACK_MAX_QUEUED_JOBS: usize = 10;
const FETCH_PACK_MAX_VALIDATED_LEDGER_AGE: Duration = Duration::from_secs(40);
const FETCH_PACK_REQUEST_STALE_AFTER: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchPackAdmission {
    Busy,
    Malformed,
    Accepted(Uint256),
}

fn classify_fetch_pack_request(
    loaded_local: bool,
    validated_ledger_age: Duration,
    queued_pack_jobs: usize,
    ledger_hash: Option<&[u8]>,
) -> FetchPackAdmission {
    if loaded_local
        || validated_ledger_age > FETCH_PACK_MAX_VALIDATED_LEDGER_AGE
        || queued_pack_jobs > FETCH_PACK_MAX_QUEUED_JOBS
    {
        return FetchPackAdmission::Busy;
    }
    ledger_hash
        .and_then(Uint256::from_slice)
        .map_or(FetchPackAdmission::Malformed, FetchPackAdmission::Accepted)
}

fn fetch_pack_failure_charge(
    error: ledger::FetchPackBuildError,
) -> Option<(resource::Charge, &'static str)> {
    match error {
        ledger::FetchPackBuildError::Stale => None,
        ledger::FetchPackBuildError::RequestedLedgerMissing
        | ledger::FetchPackBuildError::RequestedLedgerPredecessorMissing
        | ledger::FetchPackBuildError::Traversal => Some((
            (*resource::FEE_REQUEST_NO_REPLY).clone(),
            "get_object ledger",
        )),
        ledger::FetchPackBuildError::RequestedLedgerOpen => Some((
            (*resource::FEE_MALFORMED_REQUEST).clone(),
            "get_object ledger open",
        )),
        ledger::FetchPackBuildError::RequestedLedgerTooEarly => Some((
            (*resource::FEE_MALFORMED_REQUEST).clone(),
            "get_object ledger early",
        )),
    }
}

/// Execute a previously admitted FetchPack request. The peer is looked up only
/// after cheap stale/load checks, which is the Rust equivalent of rippled's
/// weak peer capture: a disconnected peer cannot keep an expensive map walk
/// alive or receive a stale response.
fn serve_fetch_pack_request(
    root: &crate::ApplicationRoot,
    overlay_rt: &Arc<crate::runtime::overlay_runtime::AppOverlayRuntime>,
    peer_id: overlay::PeerId,
    have_hash: Uint256,
    issued_at: std::time::Instant,
    fetch_depth: u32,
) {
    use overlay::Overlay;

    if issued_at.elapsed() > FETCH_PACK_REQUEST_STALE_AFTER
        || root.load_fee_track_loaded_local()
        || root.validated_ledger_age() > FETCH_PACK_MAX_VALIDATED_LEDGER_AGE
    {
        return;
    }
    let Some(peer) = overlay_rt.overlay().find_peer_by_short_id(peer_id) else {
        return;
    };
    // Checked again here, since the queue may have filled while this job
    // waited (rippled d160d1f9cb).
    if !get_object_query_send_queue_is_admissible(peer.as_ref()) {
        tracing::debug!(target: "overlay", peer_id, "MakeFetchPack: Large send queue");
        return;
    }
    let Some(lm_rt) = root.ledger_master_runtime() else {
        return;
    };
    let lm = lm_rt.ledger_master();
    let Some(node_fetcher) = root.node_fetcher_from_store() else {
        peer.charge(
            (*resource::FEE_REQUEST_NO_REPLY).clone(),
            "get_object ledger node store unavailable".to_owned(),
        );
        return;
    };
    let deadline = issued_at + FETCH_PACK_REQUEST_STALE_AFTER;
    let objects = match lm.make_fetch_pack_with_fetcher(
        have_hash,
        root.earliest_ledger_fetch(fetch_depth),
        deadline,
        node_fetcher.as_ref(),
    ) {
        Ok(objects) => objects,
        Err(error) => {
            let Some((fee, context)) = fetch_pack_failure_charge(error) else {
                return;
            };
            peer.charge(fee, context.to_owned());
            return;
        }
    };
    if objects.is_empty() {
        return;
    }

    let object_count = objects.len();
    let response_objects = objects
        .into_iter()
        .map(|object| overlay::message::wire::TmIndexedObject {
            hash: Some(object.hash.data().to_vec()),
            node_id: None,
            index: None,
            data: Some(object.data),
            ledger_seq: Some(object.ledger_seq),
        })
        .collect();
    tracing::info!(target: "consensus", peer_id, objects = object_count,
        "Serving ledger-master fetch pack to peer");

    peer.send(overlay::Message::new(
        overlay::ProtocolMessage::new(overlay::ProtocolPayload::GetObjects(
            overlay::TmGetObjectByHash {
                r#type: overlay::message::wire::tm_get_object_by_hash::ObjectType::OtFetchPack
                    as i32,
                query: false,
                ledger_hash: Some(have_hash.data().to_vec()),
                fat: None,
                objects: response_objects,
            },
        )),
        None,
    ));
}

// --- GetObjectByHash rate limiting constants (matching rippled Tuning.h) ---

/// Hard ceiling: reject requests asking for more than this many objects.
const HARD_MAX_REPLY_NODES: usize = 12_288;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GenericGetObjectAdmission {
    MalformedLedgerHash,
    Oversized,
    Accepted,
}

/// All PeerImp TMGetObjectByHash query types share this overload gate before
/// their FetchPack, transaction-reduction, or generic serving branch. Each
/// serving job checks it again, since the queue may have filled while the job
/// waited (rippled d160d1f9cb `isSendQueueBusy`).
fn get_object_query_send_queue_is_admissible(peer: &dyn overlay::Peer) -> bool {
    !peer.is_send_queue_busy()
}

/// `PeerImp::doTransactions` rejects an oversized batch or a malformed/missing
/// hash as a complete request failure, rather than returning a partial batch.
fn transaction_object_request_is_admissible(
    objects: &[overlay::message::wire::TmIndexedObject],
) -> bool {
    objects.len() <= overlay::slot::MAX_TX_QUEUE_SIZE
        && objects.iter().all(|object| {
            object
                .hash
                .as_deref()
                .and_then(Uint256::from_slice)
                .is_some()
        })
}

/// Match the cheap PeerImp admission checks before queueing any NodeStore work.
/// Object hashes are intentionally validated by the worker and count as
/// misses; only the optional ledger hash is a request-level structural field.
fn classify_generic_get_object_request(
    ledger_hash: Option<&[u8]>,
    requested: usize,
) -> GenericGetObjectAdmission {
    if ledger_hash.is_some_and(|hash| Uint256::from_slice(hash).is_none()) {
        GenericGetObjectAdmission::MalformedLedgerHash
    } else if requested > HARD_MAX_REPLY_NODES {
        GenericGetObjectAdmission::Oversized
    } else {
        GenericGetObjectAdmission::Accepted
    }
}

fn requested_transaction_envelope(transaction: &crate::Transaction) -> overlay::TmTransaction {
    overlay::TmTransaction {
        raw_transaction: transaction
            .get_s_transaction()
            .get_serializer()
            .data()
            .to_vec(),
        // PeerImp sends tsCURRENT only for included transactions; every
        // other cached state is tsNEW in a requested transaction batch.
        status: if transaction.get_status() == crate::TransStatus::INCLUDED {
            2
        } else {
            1
        },
        // rippled #8702: receiveTimestamp is no longer sent.
        receive_timestamp: None,
        deferred: Some(transaction.get_submit_result().queued),
    }
}

/// Serve a transaction-reduction object query through TMTransactions, matching
/// PeerImp::doTransactions. Any cache miss invalidates the whole request and
/// emits no partial reply.
fn serve_requested_transactions(
    root: &crate::ApplicationRoot,
    overlay_rt: &Arc<crate::runtime::overlay_runtime::AppOverlayRuntime>,
    req: &overlay::PeerMessage<overlay::TmGetObjectByHash>,
) {
    use overlay::Overlay;

    let Some(peer) = overlay_rt.overlay().find_peer_by_short_id(req.peer_id) else {
        return;
    };
    if req.message.objects.len() > overlay::slot::MAX_TX_QUEUE_SIZE {
        tracing::debug!(target: "overlay", peer_id = req.peer_id,
            "doTransactions, invalid number of hashes");
        peer.charge(
            (*resource::FEE_MALFORMED_REQUEST).clone(),
            "TMGetObjectByHash: too many transactions".to_owned(),
        );
        return;
    }
    // Checked again here, since the queue may have filled while this job
    // waited (rippled d160d1f9cb).
    if !get_object_query_send_queue_is_admissible(peer.as_ref()) {
        tracing::debug!(target: "overlay", peer_id = req.peer_id,
            "doTransactions: Large send queue");
        return;
    }
    // Every hash is checked before any lookup, as for an object request.
    if !transaction_object_request_is_admissible(&req.message.objects) {
        peer.charge(
            (*resource::FEE_MALFORMED_REQUEST).clone(),
            "TMGetObjectByHash: transaction hash size".to_owned(),
        );
        return;
    }

    // A hash listed more than once is served once, and the reply stops
    // taking transactions once it reaches `SOFT_MAX_REPLY_BYTES` (rippled
    // 76e2ddd917).
    let mut seen = std::collections::HashSet::with_capacity(req.message.objects.len());
    let mut repeats = false;
    let mut spent = 0usize;
    let mut transactions = Vec::with_capacity(req.message.objects.len());
    for object in &req.message.objects {
        if spent >= overlay::peer_requests::SOFT_MAX_REPLY_BYTES {
            break;
        }
        let hash = Uint256::from_slice(
            object
                .hash
                .as_deref()
                .expect("transaction request was prevalidated"),
        )
        .expect("transaction request hash was prevalidated");
        if !seen.insert(hash) {
            repeats = true;
            continue;
        }
        let Some(transaction) = root.fetch_cached_transaction(&hash) else {
            peer.charge(
                (*resource::FEE_MALFORMED_REQUEST).clone(),
                "TMGetObjectByHash: transaction not found".to_owned(),
            );
            // The transactions already serialized are charged as a reply of
            // their size would be.
            let fee = overlay::peer_requests::compute_reply_bytes_fee(spent);
            if fee.cost() > 0 {
                peer.charge(fee, "TMGetObjectByHash: transactions reply size".to_owned());
            }
            return;
        };
        let transaction = transaction
            .lock()
            .expect("canonical transaction mutex must not be poisoned");
        let envelope = requested_transaction_envelope(&transaction);
        spent += envelope.raw_transaction.len();
        transactions.push(envelope);
    }

    if repeats {
        peer.charge(
            (*resource::FEE_USELESS_DATA).clone(),
            "TMGetObjectByHash: repeated transaction hashes".to_owned(),
        );
    }

    if !transactions.is_empty() {
        send_charged_reply(
            peer.as_ref(),
            overlay::Message::new(
                overlay::ProtocolMessage::new(overlay::ProtocolPayload::Transactions(
                    overlay::TmTransactions { transactions },
                )),
                None,
            ),
            "TMGetObjectByHash: transactions reply size",
        );
    }
}

/// Serve a generic GetObjectByHash query from a peer (matching rippled 3.5.0
/// `PeerImp::processGetObjectByHash`).
///
/// Every hash is checked before any lookup; a hash listed more than once is
/// served once; the reply stops taking objects once its data reaches
/// `SOFT_MAX_REPLY_BYTES`; and the request is charged per object and the
/// reply by its size (rippled 76e2ddd917).
fn serve_get_object_by_hash_request(
    root: &crate::ApplicationRoot,
    overlay_rt: &Arc<crate::runtime::overlay_runtime::AppOverlayRuntime>,
    req: &overlay::PeerMessage<overlay::TmGetObjectByHash>,
) {
    use overlay::Overlay;

    let msg = &req.message;
    let requested = msg.objects.len();

    // The router performs request-level admission before queueing. Preserve
    // this defensive worker gate for direct callers without reclassifying it.
    if !matches!(
        classify_generic_get_object_request(msg.ledger_hash.as_deref(), requested),
        GenericGetObjectAdmission::Accepted
    ) {
        return;
    }
    let Some(peer) = overlay_rt.overlay().find_peer_by_short_id(req.peer_id) else {
        return;
    };
    // Checked again here, since the queue may have filled while this job
    // waited (rippled d160d1f9cb).
    if !get_object_query_send_queue_is_admissible(peer.as_ref()) {
        tracing::debug!(target: "overlay", peer_id = req.peer_id,
            "processGetObjectByHash: Large send queue");
        return;
    }

    let node_store = root.node_store().clone();
    // Case 17: serve hot nodes from the in-memory SHAMap TreeNodeCache before
    // touching the node store. Storage is content-addressed and every cached
    // node was hash-verified when created, so bytes from memory are exactly
    // the bytes on disk and the peer re-verifies the hash. This keeps nodes
    // servable for as long as any live ledger holds them, independent of
    // prune timing, and lets hot consensus-era requests skip disk/LSM reads.
    let tree_cache = root.shared_tree_cache_arc().map(Arc::clone);
    let lookup = |hash: &Uint256, ledger_seq: u32| -> Option<Vec<u8>> {
        // Tier 1: in-memory SHAMap node. Serialize with the node prefix so the
        // bytes are byte-identical to the stored NodeObject encoding.
        let from_memory = tree_cache.as_ref().and_then(|cache| {
            cache
                .fetch(hash)
                .and_then(|node| node.serialize_with_prefix().ok())
        });
        // Tier 2: the node store (its own NodeObject cache, then fjall `nodes`).
        from_memory.or_else(|| {
            node_store
                .as_ref()
                .and_then(|node_store| match node_store {
                    crate::SHAMapStoreNodeStore::Single(database) => {
                        database.fetch_node_object(hash, ledger_seq, FetchType::Synchronous, false)
                    }
                })
                .map(|node_object| node_object.data().clone())
        })
    };

    let Some(served) = serve_object_lookups(&msg.objects, lookup) else {
        peer.charge(
            (*resource::FEE_MALFORMED_REQUEST).clone(),
            "TMGetObjectByHash: object hash size".to_owned(),
        );
        return;
    };

    if served.repeats {
        peer.charge(
            (*resource::FEE_USELESS_DATA).clone(),
            "TMGetObjectByHash: repeated hashes".to_owned(),
        );
    }
    // Charged by the request's size, not the lookups done, to discourage
    // large requests. A repeated hash, or one left out once the reply is
    // full, is billed as a miss.
    let found = served.objects.len();
    let fee = overlay::peer_requests::compute_get_object_by_hash_fee(requested, found);
    if fee.cost() > 0 {
        peer.charge(fee, "processed get object by hash request".to_owned());
    }

    tracing::trace!(target: "overlay",
        peer_id = req.peer_id,
        found,
        requested,
        bytes = served.bytes,
        "GetObjectByHash: serving reply"
    );

    // PeerImp always sends the query-shaped reply, including an empty object
    // list for an all-miss request. The per-object charge does not see how
    // large the objects are, so the reply is also charged by its size.
    let reply = overlay::TmGetObjectByHash {
        r#type: msg.r#type,
        query: false,
        ledger_hash: msg.ledger_hash.clone(),
        fat: msg.fat,
        objects: served.objects,
    };
    send_charged_reply(
        peer.as_ref(),
        overlay::Message::new(
            overlay::ProtocolMessage::new(overlay::ProtocolPayload::GetObjects(reply)),
            None,
        ),
        "TMGetObjectByHash: reply size",
    );
}

/// The objects one TMGetObjectByHash query is served.
#[derive(Debug, Default)]
struct ServedObjects {
    objects: Vec<overlay::message::wire::TmIndexedObject>,
    repeats: bool,
    bytes: usize,
}

/// Looks up the objects a query asks for, as rippled 3.5.0
/// `processGetObjectByHash` does: `None` if any hash is malformed, checked
/// before any lookup; each repeated hash served once; no lookup once the data
/// reaches `SOFT_MAX_REPLY_BYTES`; at most `HARD_MAX_REPLY_NODES` read.
fn serve_object_lookups(
    objects: &[overlay::message::wire::TmIndexedObject],
    mut lookup: impl FnMut(&Uint256, u32) -> Option<Vec<u8>>,
) -> Option<ServedObjects> {
    let entries = &objects[..objects.len().min(HARD_MAX_REPLY_NODES)];
    let hashes = entries
        .iter()
        .map(|object| object.hash.as_deref().and_then(Uint256::from_slice))
        .collect::<Option<Vec<_>>>()?;
    let mut served = ServedObjects::default();
    let mut seen = std::collections::HashSet::with_capacity(hashes.len());
    for (object, hash) in entries.iter().zip(hashes) {
        if served.bytes >= overlay::peer_requests::SOFT_MAX_REPLY_BYTES {
            break;
        }
        if !seen.insert(hash) {
            served.repeats = true;
            continue;
        }
        let Some(data) = lookup(&hash, object.ledger_seq.unwrap_or(0)) else {
            continue;
        };
        served.bytes += data.len();
        served
            .objects
            .push(overlay::message::wire::TmIndexedObject {
                hash: Some(hash.data().to_vec()),
                node_id: None,
                // rippled #8701: the request's nodeID is no longer echoed as index.
                index: None,
                data: Some(data),
                ledger_seq: object.ledger_seq,
            });
    }
    Some(served)
}

fn ensure_descriptor_budget(required: usize) -> Result<(), String> {
    let required = required.max(1024) as u64;
    let provider = SystemDescriptorLimitProvider;
    if adjust_descriptor_limit(required, &provider) {
        Ok(())
    } else {
        Err(format!(
            "Insufficient number of file descriptors: {required} are needed"
        ))
    }
}

fn spawn_shutdown_watcher(
    runtime: Arc<MainRuntime>,
    stop_requested: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        // Docker's `stop` sends SIGTERM before it escalates to SIGKILL. Keep
        // this aligned with rippled's ApplicationImp::setup, which observes
        // both SIGINT and SIGTERM and routes either through signalStop.
        #[cfg(unix)]
        let mut terminate = runtime.root().basic_app().block_on(async {
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler must install")
        });

        loop {
            if stop_requested.load(Ordering::Acquire) {
                return;
            }

            let shutdown_signal_seen = runtime.root().basic_app().block_on(async {
                #[cfg(unix)]
                {
                    tokio::select! {
                        result = tokio::signal::ctrl_c() => result.is_ok(),
                        _ = terminate.recv() => true,
                        _ = tokio::time::sleep(Duration::from_millis(100)) => false,
                    }
                }

                #[cfg(not(unix))]
                {
                    tokio::select! {
                        result = tokio::signal::ctrl_c() => result.is_ok(),
                        _ = tokio::time::sleep(Duration::from_millis(100)) => false,
                    }
                }
            });

            if stop_requested.load(Ordering::Acquire) {
                return;
            }

            if shutdown_signal_seen {
                let _ = runtime.signal_stop("received shutdown signal");
                return;
            }
        }
    })
}

fn bootstrap_shamap_store_if_configured(
    root: &mut ApplicationRoot,
    config: &BasicConfig,
    standalone: bool,
    ledger_history: u32,
    io_threads: usize,
) -> Result<Option<PendingProductionSHAMapStore>, String> {
    if !config.exists("node_db") {
        return Ok(None);
    }

    let manager: Arc<dyn nodestore::Manager> = Arc::new(ManagerImp::new());
    let scheduler: Arc<dyn nodestore::Scheduler> = Arc::new(root.node_store_scheduler().clone());
    let journal: Arc<dyn nodestore::NodeStoreJournal> = root.get_journal("NodeStore");
    let bootstrap = bootstrap_shamap_store(
        config,
        standalone,
        ledger_history,
        io_threads.max(1) as i32,
        40_000,
        64,
        2,
        manager.as_ref(),
        Arc::clone(&scheduler),
        Arc::clone(&journal),
    )?;
    let _ = bootstrap.attach_node_store(root);
    Ok(Some(PendingProductionSHAMapStore { bootstrap }))
}

/// Wire the trusted committed baseline
/// (`docs/design/2026-10-11-trusted-baseline-restart.md`,
/// `docs/design/2026-10-15-continuous-prune-fast-recovery.md`). Set
/// `QUAXAR_TRUSTED_RESTART=0` to disable.
fn install_trusted_restart_baseline(root: &ApplicationRoot) {
    if std::env::var("QUAXAR_TRUSTED_RESTART").is_ok_and(|value| value == "0") {
        tracing::info!(target: "acquisition_trace", "trusted restart baseline disabled by QUAXAR_TRUSTED_RESTART=0");
        return;
    }
    let Some(driver) = root
        .shamap_store_service()
        .and_then(|service| service.component().pruned_driver())
    else {
        return;
    };
    wire_trusted_baseline(&driver);
}

/// Register the rolling baseline on every claim, then install the store's
/// last claimed ledger (if any) as the startup baseline.
///
/// The rolling registration must not depend on a claimed ledger existing at
/// startup: a node that cold-syncs from an empty store has none, and without
/// the callback fork recovery walked whole state trees for hours
/// (testnet 2026-10-16, 02:25-04:27 UTC).
fn wire_trusted_baseline(driver: &crate::shamap::pruned_driver::PrunedDriver) {
    use crate::ledger::inbound_ledgers::trusted_baseline as baseline;
    let store = Arc::clone(driver.store());
    // Read through the index's key-value path, not the node-store fetch: a
    // baseline lookup must not pin dead-pending nodes (restore watch), and
    // baseline nodes are live by construction.
    let fetch_store = Arc::clone(&store);
    let fetch: baseline::BaselineFetch = Arc::new(move |hash| {
        fetch_store
            .fetch_unwatched(hash)
            .map(|object| object.data().to_vec())
    });
    let max_age = baseline::max_age_for(driver.online_delete());
    // Roll the baseline to every claimed ledger. Fork recovery and catch-up
    // then skip every subtree shared with the newest committed tree, even
    // though the FullBelowCache is cleared whenever a prune deletes nodes.
    let roll_fetch = Arc::clone(&fetch);
    driver.set_on_claimed(Box::new(move |seq, root_hash| {
        baseline::advance(Arc::new(baseline::TrustedBaseline::with_max_age(
            seq,
            root_hash,
            Arc::clone(&roll_fetch),
            max_age,
        )));
    }));
    tracing::info!(
        target: "acquisition_trace",
        event = "trusted_baseline_rolling_registered",
        max_age,
        "trusted committed baseline will roll with every claimed ledger"
    );
    // Before the first claim, a completed durable acquisition seeds the
    // baseline (cold sync); see `install_from_completed_acquisition`.
    let claimed_seq = store.metrics().claimed_seq;
    let record_store = Arc::clone(&store);
    let record: baseline::CompletionRecord = Arc::new(move |seq, root| {
        if let Err(error) = record_store.record_completed(seq, root) {
            tracing::warn!(target: "acquisition_trace", %error, seq, "trusted baseline: completed ledger not recorded");
        }
    });
    baseline::register_completion_source(
        Arc::clone(&fetch),
        max_age,
        claimed_seq.is_some(),
        Some(record),
    );

    let Some(seq) = claimed_seq else {
        // No claim yet: reinstall the newest completed acquisition recorded
        // before a restart (cold sync interrupted between the initial state
        // download and the first validated claim).
        if let Ok(Some((seq, root_hash))) = store.completed()
            && baseline::install_from_completed_acquisition(seq, root_hash)
        {
            tracing::info!(
                target: "acquisition_trace",
                event = "trusted_baseline_installed_from_recorded_completion",
                baseline_seq = seq,
                baseline_root = %root_hash,
                "trusted baseline reinstalled from a recorded completed acquisition"
            );
        }
        return;
    };
    let root_hash = match store.claimed_state_root() {
        Ok(Some(hash)) => hash,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(target: "acquisition_trace", %error, "trusted restart baseline: claimed root unreadable");
            return;
        }
    };
    if fetch(&root_hash).is_none() {
        tracing::warn!(target: "acquisition_trace", seq, %root_hash, "trusted restart baseline: claimed root missing from store");
        return;
    }
    baseline::install(Arc::new(baseline::TrustedBaseline::with_max_age(
        seq, root_hash, fetch, max_age,
    )));
    tracing::info!(
        target: "acquisition_trace",
        event = "trusted_baseline_installed",
        baseline_seq = seq,
        baseline_root = %root_hash,
        "trusted committed baseline installed for restart catch-up"
    );
}

/// Build the pruned-store driver for a fjall single store. `online_delete` is
/// the value validated by rippled's SHAMapStore rules: 0 means online deletion
/// is off and every ledger is kept (no driver, nothing is ever deleted), as in
/// rippled. Returns None if the store does not export a key-value-capable
/// backend (should not happen for fjall, but keeps the path non-fatal).
fn build_pruned_driver(
    node_store: &crate::SHAMapStoreNodeStore,
    online_delete: u32,
    can_delete: u32,
) -> Result<Option<Arc<crate::shamap::pruned_driver::PrunedDriver>>, String> {
    use crate::shamap::pruned_driver::{PrunedDriver, pruned_config};
    if online_delete == 0 {
        tracing::info!(
            target: "nodestore",
            "online_delete is 0 or unset: online deletion disabled, every ledger is kept"
        );
        return Ok(None);
    }
    let Some(backend) = node_store.export_backend() else {
        return Ok(None);
    };
    if !backend.supports_kv() {
        return Ok(None);
    }
    let config = pruned_config(online_delete, can_delete);
    let driver = PrunedDriver::open(backend, config)?;
    Ok(Some(Arc::new(driver)))
}

fn attach_production_shamap_store_runtime(
    root: &mut ApplicationRoot,
    pending: Option<PendingProductionSHAMapStore>,
) -> Result<(), String> {
    let Some(pending) = pending else {
        return Ok(());
    };
    let PendingProductionSHAMapStore { bootstrap } = pending;

    // Every node store is now a single database: the fjall pruned store, or
    // the in-memory/null stores. The rotating online-delete worker has been
    // removed, so there is no rotating branch. The fjall path additionally
    // attaches a PrunedDriver that prunes continuously.
    {
        // The fjall path is a single store that prunes continuously through a
        // PrunedDriver instead of rotating. Detect it from the config and, when
        // present, attach the driver over the backend the store exports.
        let node_db = &bootstrap.effective_node_db_config;
        let is_fjall = node_db
            .get::<String>("type")
            .ok()
            .flatten()
            .is_some_and(|t| t.eq_ignore_ascii_case("fjall"));
        let pruned_driver = if is_fjall {
            build_pruned_driver(
                &bootstrap.node_store,
                bootstrap.online_delete,
                bootstrap.store.get_can_delete(),
            )?
        } else {
            None
        };
        let mut component = SHAMapStoreComponent::new(
            bootstrap.store,
            Box::new(BootstrapSHAMapStoreRuntime::default()),
            bootstrap.state_db,
        );
        if let Some(driver) = pruned_driver {
            // Invalidate the FullBelowCache whenever a prune deletes nodes, so a
            // stale "subtree fully present" claim cannot survive the removal of
            // nodes beneath it (design Case 16).
            if let Some(full_below) = root.node_family_full_below_cache() {
                use shamap::family::FullBelowCache as _;
                driver.set_on_prune(Box::new(move || full_below.clear()));
            }
            // Lower the advertised complete_ledgers range to the retained floor
            // in lockstep with the prune cursor, so peers are never told about
            // ledgers whose nodes may already be deleted (design Case 18), and
            // delete relational history (Ledgers/Transactions/AccountTransactions)
            // below the same floor, which the removed rotation worker used to
            // do. This runs on the pruned-store worker, never on the publish
            // path; SQL deletes run only when the floor actually advances and
            // proceed in bounded batches with back-off.
            let ledger_master_runtime = root.ledger_master_runtime();
            let relational = root.relational_database().clone();
            let last_sql_floor = std::sync::atomic::AtomicU32::new(0);
            driver.set_on_floor_advanced(Box::new(move |retained_floor| {
                if let Some(runtime) = &ledger_master_runtime {
                    runtime.ledger_master().clear_prior_ledgers(retained_floor);
                }
                let previous = last_sql_floor.load(std::sync::atomic::Ordering::Acquire);
                if retained_floor > previous.max(1)
                    && let Some(relational) = &relational
                {
                    use crate::shamap::shamap_store_relational::SHAMapStoreRelationalRuntime as _;
                    match relational.clear_prior(retained_floor, &|| false) {
                        Ok(()) => last_sql_floor
                            .store(retained_floor, std::sync::atomic::Ordering::Release),
                        Err(error) => tracing::warn!(
                            target: "nodestore",
                            retained_floor,
                            %error,
                            "relational history clear below the retained floor failed"
                        ),
                    }
                }
            }));
            component = component.with_pruned_driver(driver);
        }
        let _ = root.attach_shamap_store_component(Arc::new(component));
        return Ok(());
    }
}

fn attach_relational_database_if_configured(
    root: &mut ApplicationRoot,
    config: &BasicConfig,
    options: &AppBootstrapOptions,
    ledger_history: u32,
) -> Result<bool, String> {
    if !config.exists("database_path") {
        return Ok(false);
    }

    let setup = build_database_con_setup(
        config,
        to_core_startup_type(options.start_type),
        options.standalone,
        ledger_history,
    )?;
    if !setup.data_dir.as_os_str().is_empty() {
        if let Err(error) = fs::create_dir_all(&setup.data_dir) {
            let is_existing_dir = setup.data_dir.is_dir();
            if !is_existing_dir {
                return Err(format!(
                    "failed to create bootstrap database directory {}: {error}",
                    setup.data_dir.display()
                ));
            }
        }
    }
    let ledger_db = Arc::new(DatabaseCon::new_from_setup(
        &setup,
        LEDGER_DB_NAME,
        &setup.lgr_pragma,
        LEDGER_DB_INIT,
    )?);
    let transaction_db = Arc::new(DatabaseCon::new_from_setup(
        &setup,
        TRANSACTION_DB_NAME,
        &setup.tx_pragma,
        TRANSACTION_DB_INIT,
    )?);
    let relational = Arc::new(crate::SqliteSHAMapStoreRelational::new(
        ledger_db,
        Some(transaction_db),
        true,
        100,
        Duration::from_millis(0),
    ));
    let _ = root.attach_relational_database(Some(relational));

    // rippled initRelationalDatabase -> makeWalletDB: the wallet database
    // (node identity, peer reservations, manifests) lives at
    // `[database_path]/wallet.db`, or is temporary in standalone mode, and
    // does not use the global pragma.
    let wallet_setup = quaxar_core::DatabaseConSetup {
        common_pragma: None,
        ..setup.clone()
    };
    let wallet_db = Arc::new(DatabaseCon::new_from_setup(
        &wallet_setup,
        WALLET_DB_NAME,
        &[],
        WALLET_DB_INIT,
    )?);
    // rippled AmendmentTableImpl: amendment votes live in wallet.db
    // FeatureVotes, seeded once from [amendments] / [veto_amendments].
    if let Err(error) = root.amendment_status().load_votes(
        Arc::clone(&wallet_db),
        config.section("amendments").lines(),
        config.section("veto_amendments").lines(),
    ) {
        tracing::error!(target: "amendments", %error, "cannot load amendment votes from wallet.db");
    }
    root.set_wallet_db(wallet_db, setup.data_dir.clone());

    // Open rdb::LedgerDb for header persistence (compatibility: the reference source Ledgers table).
    // Used on restart to load the last validated ledger without peer re-acquisition.
    let rdb_path = setup.data_dir.join("ledger_headers.db");
    tracing::info!(target: "ledger",
        "[bootstrap] opening ledger_headers.db at {}",
        rdb_path.display()
    );
    match rdb::LedgerDb::open(&rdb_path) {
        Ok(db) => {
            root.attach_ledger_db(Some(std::sync::Arc::new(db)));
        }
        Err(e) => {
            tracing::info!(target: "ledger", "[bootstrap] failed to open ledger_headers.db: {e}");
        }
    }

    Ok(true)
}

/// rippled Application.cpp JobQueue size: one thread when standalone, else
/// `[workers]` when set and non-zero, else the node-size formula.
fn job_queue_thread_count(workers: Option<usize>, standalone: bool, default: usize) -> usize {
    if standalone {
        return 1;
    }
    match workers {
        Some(workers) if workers != 0 => workers,
        _ => default,
    }
}

fn default_job_queue_threads(config: &BasicConfig, standalone: bool) -> usize {
    // rippled Application.cpp JobQueue construction: standalone uses one
    // worker; otherwise the count follows `job_queue_threads_for`.
    if standalone {
        return 1;
    }
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1);
    job_queue_threads_for(
        Some(effective_node_size(config, standalone).as_str()),
        cores,
    )
}

/// rippled Application.cpp: `nodeSize >= 4 && count >= 16` gives
/// 6 + min(count, 8), else `nodeSize >= 3 && count >= 8` gives
/// 4 + min(count, 6), else 2 + min(count, 4). The second test is `>= 3`, so
/// a huge node with 8 to 15 cores takes it too.
fn job_queue_threads_for(node_size: Option<&str>, cores: usize) -> usize {
    let at_least_large = matches!(node_size, Some("large" | "huge"));
    match node_size {
        Some("huge") if cores >= 16 => 6 + cores.min(8),
        _ if at_least_large && cores >= 8 => 4 + cores.min(6),
        _ => 2 + cores.min(4),
    }
}

fn node_db_fast_load(config: &BasicConfig) -> bool {
    let section = config.section("node_db");
    section
        .get::<bool>("fast_load")
        .ok()
        .flatten()
        .or_else(|| {
            section
                .get::<i32>("fast_load")
                .ok()
                .flatten()
                .map(|value| value != 0)
        })
        .unwrap_or(false)
}

/// rippled `[node_size]`: tiny/small/medium/large/huge (case-insensitive) or a
/// number, capped at 4 (huge).
fn node_size_name(raw: &str) -> Option<&'static str> {
    const NAMES: [&str; 5] = ["tiny", "small", "medium", "large", "huge"];
    let raw = raw.trim();
    NAMES
        .iter()
        .find(|name| name.eq_ignore_ascii_case(raw))
        .copied()
        .or_else(|| raw.parse::<usize>().ok().map(|n| NAMES[n.min(4)]))
}

/// Startup errors rippled raises from `Config::loadFromString` for values that
/// quaxar otherwise reads leniently.
/// `[validator_token]` lines, as rippled ValidatorKeys reads them
/// (`section(...).lines()`). IMPORTANT: not `values()`: a base64 line ending
/// in `=` padding parses as `key=value` and is missing from `values()`.
fn configured_validator_token(config: &BasicConfig) -> Option<Vec<String>> {
    config
        .exists("validator_token")
        .then(|| config.section("validator_token").lines().to_vec())
}

/// Sections rippled `Config::loadFromString` reads with `getSingleSection`.
const RIPPLED_SINGLE_VALUE_SECTIONS: [&str; 36] = [
    "database_path",
    "network_id",
    "peer_private",
    "peers_max",
    "peers_in_max",
    "peers_out_max",
    "node_size",
    "signing_support",
    "elb_support",
    "local_load_fee_updates",
    "ssl_verify_file",
    "ssl_verify_dir",
    "ssl_verify",
    "relay_validations",
    "relay_proposals",
    "network_quorum",
    "max_subscriptions_per_connection",
    "fee_default",
    "ledger_history",
    "fetch_depth",
    "path_search_old",
    "path_search",
    "path_search_fast",
    "path_search_max",
    "debug_logfile",
    "sweep_interval",
    "workers",
    "io_workers",
    "prefetch_workers",
    "compression",
    "ledger_replay",
    "max_transactions",
    "server_domain",
    "amendment_majority_time",
    "beta_rpc_api",
    "validators_file",
];

fn validate_rippled_config_values(config: &BasicConfig) -> Result<(), String> {
    // rippled #8669 getSingleSection: a repeated single-value section hides
    // the value the operator meant, so startup fails. An empty section keeps
    // the default.
    for section in RIPPLED_SINGLE_VALUE_SECTIONS {
        let count = config.section(section).values().len();
        if count > 1 {
            return Err(format!("[{section}] requires exactly one value, not {count}"));
        }
    }
    if let Some(raw) = config_single_legacy(config, "node_size")?
        && node_size_name(&raw).is_none()
    {
        return Err(format!("[node_size] is invalid: {raw}"));
    }
    for raw in config.section("features").values() {
        let name = raw.trim();
        match REGISTERED_FEATURES.iter().find(|feature| feature.name == name) {
            None => return Err(format!("Unknown feature: {name}  in config file.")),
            Some(feature) if !protocol::registered_feature_supported(feature) => {
                return Err(format!(
                    "Feature {name} in config file is not supported by this build."
                ));
            }
            Some(_) => {}
        }
    }
    for section in [
        "compression",
        "ledger_replay",
        "beta_rpc_api",
        "signing_support",
    ] {
        if let Some(raw) = config_single_legacy(config, section)?
            && config_bool(&raw).is_none()
        {
            return Err(format!("[{section}] is invalid: {raw}"));
        }
    }
    Ok(())
}

/// rippled `Config::nodeSize`: `[node_size]` when set; otherwise tiny when
/// standalone, else detected from RAM and hardware threads
/// (`Config::setupControl`).
fn effective_node_size(config: &BasicConfig, standalone: bool) -> String {
    if let Some(configured) = configured_node_size_from_config(config) {
        return configured;
    }
    if standalone {
        return "tiny".to_owned();
    }
    let threads = std::thread::available_parallelism().map_or(0, |count| count.get());
    auto_node_size(total_ram_gib(), threads).to_owned()
}

/// rippled `Config::setupControl`: the first node size whose
/// `SizedItem::RamSizeGb` floor (6, 8, 12, 24, none) the machine's RAM is
/// under, capped at hardware threads / 2 when the thread count is known.
fn auto_node_size(ram_gib: u64, hardware_threads: usize) -> &'static str {
    const NAMES: [&str; 5] = ["tiny", "small", "medium", "large", "huge"];
    const RAM_FLOOR_GIB: [u64; 5] = [6, 8, 12, 24, 0];
    let mut index = RAM_FLOOR_GIB
        .iter()
        .position(|&limit| limit == 0 || ram_gib < limit)
        .unwrap_or(4);
    if hardware_threads != 0 {
        index = index.min(hardware_threads / 2);
    }
    NAMES[index.min(4)]
}

/// rippled `detail::getMemorySize() / (1024 * 1024 * 1024)`: whole GiB of
/// physical memory, 0 when it cannot be read.
fn total_ram_gib() -> u64 {
    total_ram_bytes() / (1024 * 1024 * 1024)
}

#[cfg(target_os = "linux")]
fn total_ram_bytes() -> u64 {
    // SAFETY: sysinfo writes into the zeroed struct we pass and nothing else.
    let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
    if unsafe { libc::sysinfo(&mut info) } == 0 {
        u64::from(info.totalram).saturating_mul(u64::from(info.mem_unit))
    } else {
        0
    }
}

#[cfg(target_os = "macos")]
fn total_ram_bytes() -> u64 {
    let mut ram: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
    // SAFETY: sysctl writes at most `len` bytes into `ram`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut ram as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 { ram } else { 0 }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn total_ram_bytes() -> u64 {
    0
}

fn configured_node_size_from_config(config: &BasicConfig) -> Option<String> {
    if !config.exists("node_size") {
        return None;
    }

    let section = config.section("node_size");
    match section.values() {
        [node_size] => {
            node_size_name(node_size).map(str::to_owned)
        }
        values => {
            tracing::warn!(
                "Section 'node_size': requires 1 line not {} lines.",
                values.len()
            );
            None
        }
    }
}

fn attach_bootstrap_node_family(root: &mut ApplicationRoot, node_size: Option<&str>) {
    if let Some(node_store) = root.node_store().clone() {
        let profile = crate::NodeSizeResourceProfile::for_node_size(node_size);
        // rippled has ONE TreeNodeCache shared between NodeFamily and all
        // InboundLedger acquisitions (Application.cpp:236, InboundLedger.cpp:236,
        // SHAMap.cpp:1156,1168). Create it here and publish as shared_tree_cache
        // so acquisitions reuse the same instance.
        let tree_cache = Arc::new(TreeNodeCache::new(
            "tree-node-cache",
            profile.tree_cache_size,
            time::Duration::seconds(profile.tree_cache_age_seconds),
            MonotonicClock::default(),
        ));
        root.attach_shared_tree_cache(Arc::clone(&tree_cache));
        let family = crate::NodeFamily::new_with_owned_full_below_cache(
            tree_cache,
            1,
            profile.full_below_target_size,
            time::Duration::seconds(profile.full_below_expiration_seconds),
            BootstrapNodeStoreFetcher::new(node_store),
            NullMissingNodeReporter,
        );
        let _ = root.attach_node_family(Arc::new(family));
        let _ = root.wire_node_family_reset();
        return;
    }

    let _ = root.attach_default_node_family();
}

fn initialize_startup_ledger_state(
    root: &ApplicationRoot,
    options: &AppBootstrapOptions,
    config: &BasicConfig,
) -> Result<(), String> {
    match options.start_type {
        StartUpType::Load => match load_startup_ledger_from_storage(root, options) {
            Ok(()) => Ok(()),
            Err(error) if node_db_fast_load(config) => {
                tracing::warn!(target: "bootstrap", %error,
                    "fast_load durable ledger unavailable; falling back to genesis startup");
                // `fast_load` changes the effective startup type to `Load`, but
                // rippled's failure branch calls startGenesisLedger(), not the
                // synthetic Load placeholder. Select Normal only for the seed
                // operation so genesis receives its master AccountRoot and
                // setup entries while the application retains Load's original
                // need-network-ledger semantics.
                let mut genesis_options = options.clone();
                genesis_options.start_type = StartUpType::Normal;
                seed_startup_ledger_state(root, &genesis_options, config)
            }
            Err(error) => Err(error),
        },
        StartUpType::Replay => match replay_startup_ledger_from_storage(
            root,
            options.start_ledger.as_deref(),
            options.trap_tx_hash,
        )? {
            ReplayStartupResult::Complete => Ok(()),
            ReplayStartupResult::ParentIncomplete(pending) if root.standalone() => Err(format!(
                "Replay parent ledger {} is incomplete in local NodeStore; standalone mode cannot acquire {}",
                pending.parent_seq, pending.parent_hash
            )),
            ReplayStartupResult::ParentIncomplete(pending) => {
                tracing::warn!(target: "bootstrap",
                    parent_seq = pending.parent_seq,
                    parent_hash = %pending.parent_hash,
                    "replay parent is incomplete; deferring replay until inbound history acquisition persists it"
                );
                root.defer_replay_startup(pending);
                Ok(())
            }
        },
        StartUpType::LoadFile => load_startup_ledger_from_file(root, options),
        StartUpType::Network => {
            if !root.config().standalone {
                // Match rippled's independent network-startup latch. Operating
                // mode changes do not set it; a real LCL switch/publication
                // clears it later.
                root.set_need_network_ledger(true);
            }
            seed_startup_ledger_state(root, options, config)
        }
        StartUpType::Normal => {
            // Matches rippled Application.cpp normal startup branch: Normal
            // falls through to startGenesisLedger(). Durable getLastFullLedger
            // recovery is reserved for explicit Load/LoadFile/Replay modes.
            // node store remains attached and available for later node/history
            // acquisition; this changes startup selection, not retention.
            seed_startup_ledger_state(root, options, config)
        }
        StartUpType::Fresh | StartUpType::Snapshot => {
            // Rippled parity: --start (Fresh) does NOT set need_network_ledger.
            // Only explicit Network mode requires network-ledger acquisition
            // at startup; Normal begins from genesis like rippled.
            seed_startup_ledger_state(root, options, config)
        }
    }
}

// Unwired startup history-rehydration helper, retained for the M6-E
// `need_network_ledger` / history audit; removed in the M7 compatibility sweep
// if still unused.
#[allow(dead_code)]
fn rehydrate_configured_history(root: &ApplicationRoot, history_depth: u32) -> Result<(), String> {
    if history_depth == 0 {
        return Ok(());
    }

    let Some(latest) = root.closed_ledger().or_else(|| root.validated_ledger()) else {
        return Ok(());
    };
    let latest_seq = latest.header().seq;
    if latest_seq <= 1 {
        return Ok(());
    }
    let Some(relational) = root.relational_database().as_ref().map(Arc::clone) else {
        return Ok(());
    };
    let Some(node_store) = root.node_store().clone() else {
        return Ok(());
    };
    let Some(ledger_master_runtime) = root.ledger_master_runtime() else {
        return Ok(());
    };

    let provider = BootstrapLedgerDbProvider::new(relational);
    let family = SHAMapFamily::new(
        Arc::new(TreeNodeCache::new(
            "app-bootstrap-history-loader",
            256,
            time::Duration::seconds(30),
            MonotonicClock::default(),
        )),
        NullFullBelowCache::new(0),
        BootstrapNodeStoreFetcher::new(node_store),
        NullMissingNodeReporter,
    );
    let journal = BootstrapLedgerJournal;
    let config = LedgerConfig::default();
    let earliest = if history_depth == u32::MAX {
        1
    } else {
        latest_seq.saturating_sub(history_depth).max(1)
    };

    let master = ledger_master_runtime.ledger_master();
    let mut child = latest;
    for seq in (earliest..latest_seq).rev() {
        let Some(mut ledger) = load_by_index(seq, false, &journal, &config, &family, &provider)
            .map_err(|error| format!("history ledger {seq} load failed: {error:?}"))?
        else {
            break;
        };
        ledger
            .finish_load_by_index_or_hash(&journal)
            .map_err(|error| format!("history ledger {seq} setup failed: {error:?}"))?;
        if ledger.header().hash != child.header().parent_hash {
            tracing::warn!(target: "bootstrap", seq,
                expected = %child.header().parent_hash,
                actual = %ledger.header().hash,
                "stopping history rehydration at a non-contiguous persisted ledger");
            break;
        }

        let ledger = root.ledger_with_node_fetcher(Arc::new(ledger));
        master.ledger_history().insert(Arc::clone(&ledger), true);
        master.mark_ledger_complete(seq);
        child = ledger;
    }

    let range = master.complete_ledgers();
    if !range.empty() {
        root.set_status_rpc_complete_ledgers(Some(range.to_string()));
    }
    Ok(())
}

fn load_startup_ledger_from_storage(
    root: &ApplicationRoot,
    options: &AppBootstrapOptions,
) -> Result<(), String> {
    let Some(ledger_master_runtime) = root.ledger_master_runtime() else {
        return Err("Load startup requires an attached LedgerMaster runtime".to_owned());
    };
    let loaded = load_complete_ledger_from_storage(
        root,
        options.start_ledger.as_deref(),
        "app-bootstrap-ledger-loader",
    )?
    .ok_or_else(|| "Requested startup ledger was not found in local storage".to_owned())?;

    hydrate_loaded_ledger(
        root,
        Arc::new(loaded),
        ledger_master_runtime.ledger_master(),
    )?;
    Ok(())
}

fn load_complete_ledger_from_storage(
    root: &ApplicationRoot,
    requested: Option<&str>,
    cache_name: &'static str,
) -> Result<Option<Ledger>, String> {
    let Some(relational) = root.relational_database().as_ref().map(Arc::clone) else {
        return Err(
            "Storage ledger load requires an attached relational ledger database".to_owned(),
        );
    };
    let Some(node_store) = root.node_store().clone() else {
        return Err("Storage ledger load requires an attached NodeStore".to_owned());
    };

    let provider = BootstrapLedgerDbProvider::new(relational);
    let family = SHAMapFamily::new(
        Arc::new(TreeNodeCache::new(
            cache_name,
            8,
            time::Duration::seconds(1),
            MonotonicClock::default(),
        )),
        NullFullBelowCache::new(0),
        BootstrapNodeStoreFetcher::new(node_store),
        NullMissingNodeReporter,
    );
    let journal = BootstrapLedgerJournal;
    let config = LedgerConfig::default();

    let mut loaded = load_bootstrap_ledger(requested, &journal, &config, &family, &provider)?;
    let Some(mut loaded) = loaded.take() else {
        return Ok(None);
    };

    // Explicit Load/LoadFile in rippled loadOldLedger requires a complete
    // walkLedger(..., true) before switchLCL/setFullLedger. Unlike normal
    // getLastFullLedger recovery, this mode must reject a partial local ledger.
    if !loaded.walk_ledger_with_family(&journal, true, &family) {
        tracing::warn!(target: "bootstrap", seq = loaded.header().seq,
            "Explicit startup ledger is missing SHAMap nodes");
        return Ok(None);
    }

    // Finish fee/rule setup after the complete walk. Normal startup no longer
    // reaches this path; it follows rippled startGenesisLedger instead.
    match loaded.finish_load_by_index_or_hash(&journal) {
        Ok(()) => {}
        Err(error) => {
            tracing::warn!(target: "bootstrap",
                seq = loaded.header().seq,
                error = ?error,
                "Startup ledger FeeSettings/setup not resolvable from local NodeStore; falling back to network"
            );
            return Ok(None);
        }
    }
    loaded.assert_sensible();
    Ok(Some(loaded))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReplayStartupResult {
    Complete,
    ParentIncomplete(PendingReplayStartup),
}

fn replay_startup_ledger_from_storage(
    root: &ApplicationRoot,
    start_ledger: Option<&str>,
    trap_tx_hash: Option<Uint256>,
) -> Result<ReplayStartupResult, String> {
    let Some(relational) = root.relational_database().as_ref().map(Arc::clone) else {
        return Err("Replay startup requires an attached relational ledger database".to_owned());
    };
    let Some(node_store) = root.node_store().clone() else {
        return Err("Replay startup requires an attached NodeStore".to_owned());
    };
    let Some(ledger_master_runtime) = root.ledger_master_runtime() else {
        return Err("Replay startup requires an attached LedgerMaster runtime".to_owned());
    };

    let provider = BootstrapLedgerDbProvider::new(relational);
    let family = SHAMapFamily::new(
        Arc::new(TreeNodeCache::new(
            "app-bootstrap-ledger-replay-loader",
            8,
            time::Duration::seconds(1),
            MonotonicClock::default(),
        )),
        NullFullBelowCache::new(0),
        BootstrapNodeStoreFetcher::new(node_store),
        NullMissingNodeReporter,
    );
    let journal = BootstrapLedgerJournal;
    let config = LedgerConfig::default();

    let mut replay_ledger =
        load_bootstrap_ledger(start_ledger, &journal, &config, &family, &provider)?
            .ok_or_else(|| "Requested replay ledger was not found in local storage".to_owned())?;

    if !replay_ledger.walk_ledger_with_family(&journal, false, &family) {
        return Err(format!(
            "Replay ledger {} is incomplete in local NodeStore",
            replay_ledger.header().seq
        ));
    }
    replay_ledger
        .finish_load_by_index_or_hash(&journal)
        .map_err(|error| format!("replay ledger setup failed: {error:?}"))?;
    replay_ledger.assert_sensible();

    let mut parent_ledger = load_by_hash(
        replay_ledger.header().parent_hash,
        false,
        &journal,
        &config,
        &family,
        &provider,
    )
    .map_err(|error| format!("replay parent ledger load failed: {error:?}"))?
    .ok_or_else(|| "Replay parent ledger was not found in local storage".to_owned())?;

    if !parent_ledger.walk_ledger_with_family(&journal, false, &family) {
        return Ok(ReplayStartupResult::ParentIncomplete(
            PendingReplayStartup {
                // Acquire by the replay header's parent hash, not by a locally
                // reconstructed header. This keeps the request pinned to the
                // exact immutable parent that replay is about to consume.
                parent_hash: *replay_ledger.header().parent_hash.as_uint256(),
                parent_seq: parent_ledger.header().seq,
                start_ledger: start_ledger.map(str::to_owned),
                trap_tx_hash,
            },
        ));
    }
    parent_ledger
        .finish_load_by_index_or_hash(&journal)
        .map_err(|error| format!("replay parent setup failed: {error:?}"))?;
    parent_ledger.assert_sensible();

    let parent = root.ledger_with_node_fetcher(Arc::new(parent_ledger));
    hydrate_loaded_ledger(
        root,
        Arc::clone(&parent),
        ledger_master_runtime.ledger_master(),
    )?;
    inject_replay_transactions(root, parent, Arc::new(replay_ledger), &family, trap_tx_hash)?;
    Ok(ReplayStartupResult::Complete)
}

fn load_startup_ledger_from_file(
    root: &ApplicationRoot,
    options: &AppBootstrapOptions,
) -> Result<(), String> {
    let Some(path) = options.start_ledger.as_deref() else {
        return Err("Ledger-file startup requires a file path".to_owned());
    };
    let Some(ledger_master_runtime) = root.ledger_master_runtime() else {
        return Err("Ledger-file startup requires an attached LedgerMaster runtime".to_owned());
    };

    let ledger = load_bootstrap_ledger_from_file(path)?;
    hydrate_loaded_ledger(
        root,
        Arc::new(ledger),
        ledger_master_runtime.ledger_master(),
    )?;
    Ok(())
}

fn load_bootstrap_ledger<P, CLOCK, S, FB, F, MR, NS, J>(
    requested: Option<&str>,
    journal: &J,
    config: &LedgerConfig,
    family: &SHAMapFamily<CLOCK, S, FB, F, MR, NS>,
    provider: &P,
) -> Result<Option<Ledger>, String>
where
    P: LedgerInfoProvider,
    CLOCK: basics::tagged_cache::CacheClock,
    S: std::hash::BuildHasher + Clone,
    FB: shamap::family::FullBelowCache,
    F: SHAMapNodeFetcher,
    MR: shamap::family::MissingNodeReporter,
    J: LedgerJournal,
{
    let requested = requested.map(str::trim).filter(|value| !value.is_empty());
    if requested.is_none() || requested == Some("latest") {
        return ledger::get_latest_ledger(journal, config, family, provider)
            .map(|(ledger, _, _)| ledger)
            .map_err(|error| format!("latest local ledger load failed: {error:?}"));
    }

    let requested = requested.expect("requested startup ledger should be present");
    if requested.len() == 64 {
        let hash = Uint256::from_hex(requested)
            .map_err(|_| format!("invalid startup ledger hash: {requested}"))?;
        return load_by_hash(
            basics::sha_map_hash::SHAMapHash::new(hash),
            false,
            journal,
            config,
            family,
            provider,
        )
        .map_err(|error| format!("hash ledger load failed: {error:?}"));
    }

    let ledger_index = requested
        .parse::<u32>()
        .map_err(|_| format!("invalid startup ledger selector: {requested}"))?;
    load_by_index(ledger_index, false, journal, config, family, provider)
        .map_err(|error| format!("indexed ledger load failed: {error:?}"))
}

fn hydrate_loaded_ledger(
    root: &ApplicationRoot,
    ledger: Arc<Ledger>,
    ledger_master: Arc<crate::AppLedgerMaster>,
) -> Result<(), String> {
    let persistence = ledger::LedgerPersistence::new(root.build_ledger_persistence_runtime());
    let ledger = root.ledger_with_node_fetcher(ledger);

    // Matches rippled loadOldLedger(): switchLCL(loadLedger), mark the ledger
    // validated, then setFullLedger(loadLedger, true, false). Avoid direct
    // wrapped-master closed/pub/valid writes: ApplicationRoot owns the
    // canonical closed slot and app-visible bridges.
    root.on_closed_ledger(Arc::clone(&ledger));
    ledger_master
        .set_full_ledger(&persistence, Arc::clone(&ledger), true, false, None, None)
        .map_err(|error| format!("ledger master bootstrap failed: {error:?}"))?;
    let _ = root.on_validated_ledger(Arc::clone(&ledger));
    if let Some(published) = ledger_master.published_ledger() {
        // setFullLedger selects the publication ledger in the wrapped
        // LedgerMaster. Mirror that authoritative selection into the app-owned
        // publication tracker rather than independently selecting `ledger`.
        root.on_published_ledger(published);
    }

    let next_index = ledger.header().seq.saturating_add(1);
    let base_fee = ledger.fees().base.max(10);
    let _ = root.open_ledger().modify(|view| {
        *view = crate::AppOpenLedgerView::with_parent_timing(
            next_index,
            base_fee,
            *ledger.header().hash.as_uint256(),
            ledger.header().close_time,
            ledger.header().close_time_resolution,
        );
        true
    });

    let _ = root.order_book_db().setup(
        Arc::clone(&ledger),
        Arc::new(NullOrderBookDBRuntime),
        Arc::new(NullOrderBookDBJournal),
    );

    Ok(())
}

/// Preserve the replay ledger's metadata ordering for startup injection. Unlike
/// normal admission, replay startup does not independently preflight or apply
/// historical transactions: it restores the transaction set that the later
/// replay build will process cumulatively.
fn ordered_replay_open_ledger_transactions(replay_data: &LedgerReplay) -> Vec<Arc<STTx>> {
    replay_data
        .ordered_txs()
        .values()
        .map(|entry| Arc::clone(entry.transaction()))
        .collect()
}

fn inject_replay_transactions<CLOCK, S, FB, F, MR, NS>(
    root: &ApplicationRoot,
    parent: Arc<Ledger>,
    replay: Arc<Ledger>,
    family: &SHAMapFamily<CLOCK, S, FB, F, MR, NS>,
    trap_tx_hash: Option<Uint256>,
) -> Result<(), String>
where
    CLOCK: basics::tagged_cache::CacheClock,
    S: std::hash::BuildHasher + Clone,
    FB: shamap::family::FullBelowCache,
    F: SHAMapNodeFetcher,
    MR: shamap::family::MissingNodeReporter,
{
    let replay_data = build_replay_data_with_family(parent, replay, family)?;

    // Parity: ../rippled/src/xrpld/app/main/Application.cpp::
    // ApplicationImp::loadOldLedger iterates LedgerReplay::orderedTxns and
    // calls OpenView::rawTxInsert. Startup must keep that raw, ordered set
    // intact: dependent sequence transactions are applied by the later
    // cumulative replay build, not preclaimed independently against parent.
    let admitted = ordered_replay_open_ledger_transactions(&replay_data);
    let found_trap = trap_tx_hash.is_none()
        || admitted
            .iter()
            .any(|tx| trap_tx_hash == Some(tx.get_transaction_id()));
    if !found_trap {
        return Err("Replay ledger does not contain the requested trap transaction".to_owned());
    }

    let _ = root.open_ledger().modify(|view| {
        for tx in admitted {
            view.push_transaction(tx);
        }
        true
    });

    Ok(())
}

fn build_replay_data_with_family<CLOCK, S, FB, F, MR, NS>(
    parent: Arc<Ledger>,
    replay: Arc<Ledger>,
    family: &SHAMapFamily<CLOCK, S, FB, F, MR, NS>,
) -> Result<LedgerReplay, String>
where
    CLOCK: basics::tagged_cache::CacheClock,
    S: std::hash::BuildHasher + Clone,
    FB: shamap::family::FullBelowCache,
    F: SHAMapNodeFetcher,
    MR: shamap::family::MissingNodeReporter,
{
    let mut ordered_txs = std::collections::BTreeMap::new();
    let mut stack: Vec<NodePathEntry> = Vec::new();
    let mut current = replay
        .tx_map()
        .peek_first_item_with_family(&mut stack, family)
        .map_err(|error| format!("replay tx traversal failed: {error:?}"))?;

    while let Some(node) = current {
        if !node.is_leaf() {
            break;
        }
        let item = node
            .peek_item()
            .ok_or_else(|| "replay tx leaf did not contain an item".to_owned())?;
        let (entry, meta_index) = decode_replay_tx_item(replay.header().seq, &item)?;
        ordered_txs.entry(meta_index).or_insert(entry);
        current = replay
            .tx_map()
            .peek_next_item_with_family(item.key(), &mut stack, family)
            .map_err(|error| format!("replay tx traversal failed: {error:?}"))?;
    }

    Ok(LedgerReplay::new_with_metadata(parent, replay, ordered_txs))
}

fn decode_replay_tx_item(
    ledger_seq: u32,
    item: &SHAMapItem,
) -> Result<(ledger::ReplayTransaction, u32), String> {
    let (tx_bytes, meta_bytes) = catch_unwind(AssertUnwindSafe(|| {
        let mut serial = SerialIter::new(item.data());
        (serial.get_vl(), serial.get_vl())
    }))
    .map_err(|_| "failed to split replay transaction-with-meta payload".to_owned())?;

    let tx = catch_unwind(AssertUnwindSafe(|| {
        let mut serial = SerialIter::new(&tx_bytes);
        Arc::new(STTx::from_serial_iter(&mut serial))
    }))
    .map_err(|_| "failed to parse replay STTx".to_owned())?;

    let meta = catch_unwind(AssertUnwindSafe(|| {
        TxMeta::from_raw(item.key(), ledger_seq, &meta_bytes)
    }))
    .map_err(|_| "failed to parse replay TxMeta".to_owned())?;

    Ok((
        ledger::ReplayTransaction::new(tx, Arc::new(Serializer::from_bytes(meta_bytes))),
        meta.get_index(),
    ))
}

fn load_bootstrap_ledger_from_file(path: &str) -> Result<Ledger, String> {
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("failed to read ledger file {path}: {error}"))?;
    let parsed: serde_json::Value = serde_json::from_str(&contents)
        .map_err(|error| format!("failed to parse ledger JSON {path}: {error}"))?;
    let mut ledger = JsonValue::from(parsed);

    if let Some(result) = ledger.get("result").cloned() {
        ledger = result;
    }
    if let Some(inner) = ledger.get("ledger").cloned() {
        ledger = inner;
    }

    let mut seq = 1u32;
    let mut close_time = 0u32;
    let mut close_time_resolution = 30u8;
    let mut close_time_estimated = false;
    let mut total_drops = 0u64;
    let state_entries = if let Some(account_state) = ledger.get("accountState").cloned() {
        if let Some(index) = ledger.get("ledger_index").and_then(JsonValue::as_u64) {
            seq = index as u32;
        }
        if let Some(file_close_time) = ledger.get("close_time").and_then(JsonValue::as_u64) {
            close_time = file_close_time as u32;
        }
        if let Some(resolution) = ledger
            .get("close_time_resolution")
            .and_then(JsonValue::as_u64)
        {
            // rippled 3.5.0 `loadLedgerFromFile` (0c90967606): a resolution
            // that is not a protocol bin fails the load. Before, quaxar
            // truncated it to u8.
            close_time_resolution = u8::try_from(resolution)
                .ok()
                .filter(|resolution| ledger::is_valid_time_resolution(*resolution))
                .ok_or_else(|| {
                    format!("Ledger file has an invalid close_time_resolution: {resolution}")
                })?;
        }
        if let Some(estimated) = ledger.get("close_time_estimated") {
            close_time_estimated = matches!(estimated, JsonValue::Bool(true));
        }
        if let Some(total_coins) = ledger.get("total_coins") {
            total_drops = match total_coins {
                JsonValue::String(value) => value
                    .parse::<u64>()
                    .map_err(|_| "invalid total_coins in ledger file".to_owned())?,
                JsonValue::Unsigned(value) => *value,
                JsonValue::Signed(value) if *value >= 0 => *value as u64,
                _ => return Err("invalid total_coins in ledger file".to_owned()),
            };
        }
        account_state
    } else {
        ledger
    };

    let JsonValue::Array(entries) = state_entries else {
        return Err("ledger file accountState must be an array".to_owned());
    };

    let mut state_tree = MutableTree::new(seq.max(1));
    for entry in entries {
        let JsonValue::Object(mut object) = entry else {
            return Err("invalid entry in ledger file".to_owned());
        };
        let Some(index_text) = object
            .remove("index")
            .and_then(|value| value.as_str().map(ToOwned::to_owned))
        else {
            return Err("ledger file entry missing index".to_owned());
        };
        let index = Uint256::from_hex(&index_text)
            .map_err(|_| format!("invalid ledger entry index in {path}"))?;
        let sle = if let Some(blob_text) = object
            .remove("blob")
            .and_then(|value| value.as_str().map(ToOwned::to_owned))
        {
            let bytes = str_unhex(&blob_text)
                .ok_or_else(|| format!("invalid ledger entry blob in {path}"))?;
            let mut iter = SerialIter::new(&bytes);
            let entry = STLedgerEntry::try_from_serial_iter(&mut iter, index)
                .map_err(|error| format!("invalid ledger entry blob in {path}: {error}"))?;
            if !iter.empty() {
                return Err(format!(
                    "invalid trailing bytes in ledger entry blob {path}"
                ));
            }
            entry
        } else {
            let parsed = STParsedJSONObject::new("sle", &JsonValue::Object(object));
            let st_object = parsed
                .object
                .ok_or_else(|| format!("invalid ledger file entry in {path}"))?;
            STLedgerEntry::try_from_stobject(st_object, index)
                .map_err(|error| format!("invalid ledger file entry in {path}: {error}"))?
        };
        state_tree
            .add_item(
                SHAMapNodeType::AccountState,
                SHAMapItem::new(index, sle.get_serializer().data().to_vec()),
            )
            .map_err(|error| format!("failed to add ledger file entry: {error:?}"))?;
    }

    let mut ledger = Ledger::from_maps(
        LedgerHeader {
            seq,
            close_time,
            close_time_resolution,
            ..LedgerHeader::default()
        },
        SyncTree::from_root_with_type(
            state_tree.root(),
            SHAMapType::State,
            false,
            seq,
            SyncState::Modifying,
        ),
        SyncTree::new_with_type(SHAMapType::Transaction, false, seq),
    );
    ledger.set_total_drops(total_drops);
    let _ = ledger
        .set_accepted_and_setup_from_config(
            close_time,
            close_time_resolution,
            !close_time_estimated,
            &LedgerConfig::default(),
        )
        .map_err(|error| format!("failed to finalize ledger file state: {error:?}"))?;
    Ok(ledger)
}

fn parse_sql_hash(value: String) -> rusqlite::Result<basics::sha_map_hash::SHAMapHash> {
    Uint256::from_hex(&value)
        .map(basics::sha_map_hash::SHAMapHash::new)
        .map_err(|_| {
            rusqlite::Error::FromSqlConversionFailure(
                value.len(),
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::other("invalid ledger hash")),
            )
        })
}

fn to_core_startup_type(start_type: StartUpType) -> quaxar_core::StartUpType {
    match start_type {
        StartUpType::Fresh => quaxar_core::StartUpType::Fresh,
        StartUpType::Normal => quaxar_core::StartUpType::Normal,
        StartUpType::Load => quaxar_core::StartUpType::Load,
        StartUpType::LoadFile => quaxar_core::StartUpType::LoadFile,
        StartUpType::Replay => quaxar_core::StartUpType::Replay,
        StartUpType::Network => quaxar_core::StartUpType::Network,
        StartUpType::Snapshot => quaxar_core::StartUpType::Snapshot,
    }
}

fn seed_startup_ledger_state(
    root: &ApplicationRoot,
    options: &AppBootstrapOptions,
    config: &BasicConfig,
) -> Result<(), String> {
    let seed_seq = options
        .start_ledger
        .as_deref()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|seq| *seq > 0)
        .unwrap_or(1);
    let backed = root.node_store().is_some();

    let closed = match options.start_type {
        StartUpType::Fresh | StartUpType::Normal | StartUpType::Network | StartUpType::Snapshot => {
            // All these modes call startGenesisLedger() in rippled.
            // Normal with no local DB, Fresh, Network, and Snapshot all
            // create a proper genesis ledger with state tree and computed hash.
            let preset_features = configured_feature_ids(config);
            let genesis_amendments = amendments_from_config(config, options.start_type);
            // rippled startGenesisLedger: the genesis FeeSettings come from
            // `config.FEES`, the [voting] values or their defaults.
            let genesis_config = LedgerConfig {
                fees: config_fee_setup(config).to_fees(),
                features: protocol::FeatureSet::new(preset_features),
            };
            Ledger::create_genesis(backed, &genesis_config, genesis_amendments)
                .unwrap_or_else(|_| Ledger::from_ledger_seq_and_close_time(1, 0, backed))
        }
        StartUpType::Replay => {
            Ledger::from_ledger_seq_and_close_time(seed_seq.max(2) - 1, 0, backed)
        }
        StartUpType::Load | StartUpType::LoadFile => {
            Ledger::from_ledger_seq_and_close_time(seed_seq, 0, backed)
        }
    };
    let closed = Arc::new(closed);
    tracing::info!(target: "bootstrap", ledger_seq = closed.header().seq, "Genesis ledger loaded");
    let hydrate_seed_as_loaded = !matches!(
        options.start_type,
        StartUpType::Fresh | StartUpType::Normal | StartUpType::Network
    );
    if hydrate_seed_as_loaded
        && closed.is_immutable()
        && let Some(ledger_master_runtime) = root.ledger_master_runtime()
    {
        hydrate_loaded_ledger(
            root,
            Arc::clone(&closed),
            ledger_master_runtime.ledger_master(),
        )?;
        return Ok(());
    }

    // =========================================================================
    // GENESIS PERSISTENCE — MUST happen BEFORE on_closed_ledger.
    //
    // rippled parity: `Ledger::Ledger(kCreateGenesis, ...)` calls
    //   stateMap_.flushDirty(AccountNode)   ← persists ALL nodes to the node store + tree cache
    //   setImmutable()
    // BEFORE `switchLCL` / `storeLedger` ever touches the ledger.
    //
    // Persist the full tree before the first closed-LCL installation, matching
    // rippled's genesis construction. The active LCL remains resident after
    // installation; it must not be forcibly evicted from the consensus path.
    // =========================================================================
    if root.node_store().is_some() {
        let writer = root.node_writer_result_from_store();
        let tree_cache = root.shared_tree_cache();
        if writer.is_some() || tree_cache.is_some() {
            let mut genesis_for_persist = closed.as_ref().clone();
            let writer = writer.ok_or_else(|| {
                "missing fallible node writer while persisting genesis ledger".to_owned()
            })?;
            genesis_for_persist.set_node_writer_result(writer);
            let batch_writer = root.node_batch_writer_result_from_store().ok_or_else(|| {
                "missing fallible node batch writer while persisting genesis ledger".to_owned()
            })?;
            genesis_for_persist.set_node_batch_writer_result(batch_writer);
            genesis_for_persist.state_map_mut().set_backed();
            genesis_for_persist.tx_map_mut().set_backed();
            // Persist dirty nodes to the node store + tree cache. Propagate failure:
            // rippled flushDirty/writeNode does not silently continue after a
            // backend write failure, and startup must not release an
            // unpersisted genesis tree.
            genesis_for_persist
                .persist_dirty_nodes_to_store_result(tree_cache)
                .map_err(|error| format!("genesis node-store persistence failed: {error}"))?;
            tracing::info!(
                target: "bootstrap",
                seq = closed.header().seq,
                has_fallible_writer = genesis_for_persist.has_node_writer_result(),
                has_tree_cache = tree_cache.is_some(),
                "Genesis state nodes persisted to the node store (before on_closed_ledger)"
            );
        }
    }

    // Construct the immutable next ledger before releasing the genesis tree.
    // This is rippled ApplicationImp::startGenesisLedger(): store genesis,
    // create next from genesis, update its skip list, set immutable, emplace
    // open ledger from next, store next, then switchLCL(next).
    let mut next = Ledger::from_previous(closed.as_ref(), root.current_close_time_seconds());
    if root.node_store().is_some() {
        let writer = root.node_writer_result_from_store().ok_or_else(|| {
            "missing fallible node writer while constructing initial next ledger".to_owned()
        })?;
        next.set_node_writer_result(writer);
        let batch_writer = root.node_batch_writer_result_from_store().ok_or_else(|| {
            "missing fallible node batch writer while constructing initial next ledger".to_owned()
        })?;
        next.set_node_batch_writer_result(batch_writer);
        if let Some(fetcher) = root.node_fetcher_from_store() {
            next.set_node_fetcher(fetcher);
        }
        next.state_map_mut().set_backed();
        next.tx_map_mut().set_backed();
    }
    next.update_skip_list()
        .map_err(|error| format!("initial next-ledger skip list failed: {error:?}"))?;
    if root.node_store().is_some() {
        next.persist_dirty_nodes_to_store_result(root.shared_tree_cache())
            .map_err(|error| {
                format!("initial next-ledger node-store persistence failed: {error}")
            })?;
        // A start-valid forge is immediately copied and reopened by Pulsar.
        // Persisting dirty SHAMap nodes schedules backend writes; force the
        // NodeStore durability barrier before the validated header can be
        // written, otherwise `--load` finds metadata without its full tree.
        match root.node_store().as_ref() {
            Some(crate::SHAMapStoreNodeStore::Single(database)) => database.sync(),
            None => unreachable!("node store presence was checked above"),
        }
    }
    next.set_immutable(true);
    let next = Arc::new(next);

    // Rippld stores genesis but does not switch LCL to it. Store by hash, then
    // switch directly to the immutable next ledger below.
    if let Some(runtime) = root.ledger_master_runtime() {
        runtime
            .ledger_master()
            .ledger_history()
            .insert(Arc::clone(&closed), false);
    }

    let next_open_index = next.header().seq.saturating_add(1);
    let _ = root.open_ledger().modify(|view| {
        *view = crate::AppOpenLedgerView::with_parent_timing(
            next_open_index,
            next.fees().base.max(10),
            *next.header().hash.as_uint256(),
            next.header().close_time,
            next.header().close_time_resolution,
        );
        true
    });
    // `--valid` is an explicit operator assertion that the initial LCL is a
    // valid network ledger. Hydrate it through the same `setFullLedger` /
    // application bridge as a durable load before installing the acquisition
    // coordinator; otherwise the coordinator sees a closed-but-unpublished
    // Fresh LCL and overwrites the requested Full startup mode with Connected.
    // Ordinary Fresh startup deliberately remains closed-only.
    if options.start_valid && !options.standalone {
        let ledger_master = root
            .ledger_master_runtime()
            .ok_or_else(|| "missing ledger master while honoring --valid startup".to_owned())?
            .ledger_master();
        hydrate_loaded_ledger(root, Arc::clone(&next), ledger_master)?;
        return Ok(());
    }

    // switchLCL(next) occurs after the open ledger is based on next.
    root.on_closed_ledger(Arc::clone(&next));

    // Only standalone startup promotes the initial next LCL through the same
    // switchLCL branch used by accepted children, including setFullLedger,
    // tryAdvance, and the app publication bridge.
    if options.standalone {
        root.install_consensus_child(Arc::clone(&next));
    }

    Ok(())
}

fn configured_feature_ids(config: &BasicConfig) -> Vec<Uint256> {
    config
        .section("features")
        .values()
        .iter()
        .filter_map(|line| {
            let name = line.split_whitespace().next()?;
            REGISTERED_FEATURES
                .iter()
                .find(|feature| {
                    protocol::registered_feature_supported(feature) && feature.name == name
                })
                .map(|feature| feature_id(feature.name))
        })
        .collect()
}

fn amendments_from_config(config: &BasicConfig, start_type: StartUpType) -> Vec<Uint256> {
    if start_type != StartUpType::Fresh {
        return Vec::new();
    }

    let section = config.section("amendments");
    let values = section.values();
    if !values.is_empty() {
        return values
            .iter()
            .filter_map(|line| {
                let hex = line.split_whitespace().next()?;
                if hex.len() != 64 {
                    return None;
                }
                let bytes = str_unhex(hex)?;
                Uint256::from_slice(&bytes)
            })
            .collect();
    }

    // Pulsar's generated private-network configs use named features rather
    // than a hexadecimal [amendments] section. Preserve that explicit desired
    // set at Fresh genesis; falling through to every supported feature changes
    // the harness contract and left the full nodes with a no-amendment ledger.
    let configured = configured_feature_ids(config);
    if !configured.is_empty() {
        return configured;
    }

    REGISTERED_FEATURES
        .iter()
        .filter(|feature| protocol::registered_feature_supported(feature))
        .map(|f| feature_id(f.name))
        .collect()
}

/// rippled `[ssl_verify_file]`, `[ssl_verify_dir]`, `[ssl_verify]`
/// (`HTTPClient::initializeSSLContext`); invalid values fail startup.
fn configure_outbound_tls_from_config(config: &BasicConfig) -> Result<(), String> {
    let file = config_single_legacy(config, "ssl_verify_file")?.unwrap_or_default();
    let dir = config_single_legacy(config, "ssl_verify_dir")?.unwrap_or_default();
    let verify = match config_single_legacy(config, "ssl_verify")? {
        None => true,
        Some(raw) => config_bool(&raw).ok_or_else(|| format!("[ssl_verify] is invalid: {raw}"))?,
    };
    crate::work::configure_outbound_tls(crate::work::outbound_tls_from(&dir, &file, verify)?);
    Ok(())
}

/// `beast::lexicalCastThrow<bool>`: 0/1 and true/false.
/// rippled 3.5.0 `[ledger_build] max_cached_items` (aa479f18c8): the most
/// ledger entries a ledger build parses once and reuses. Default 250,000; 0
/// turns the cache off; at most 10,000,000. A value that is not a count, or
/// is out of range, stops startup.
fn config_ledger_build_max_cached_items(config: &BasicConfig) -> Result<usize, String> {
    let section = config.section("ledger_build");
    let raw = section.get::<String>("max_cached_items").ok().flatten();
    let Some(raw) = raw else {
        return Ok(ledger::build_read_view::DEFAULT_MAX_ENTRIES);
    };
    // beast::lexicalCastThrow<std::size_t>: an optional '+', then digits only.
    let digits = raw.strip_prefix('+').unwrap_or(&raw);
    let value = (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| digits.parse::<u64>().ok())
        .flatten()
        .ok_or_else(|| {
            "Invalid value 'max_cached_items' in ledger_build: must be of the form '<number>' \
             representing a count of ledger entries."
                .to_owned()
        })?;
    if value > ledger::build_read_view::MAX_MAX_ENTRIES as u64 {
        return Err(format!(
            "Invalid value 'max_cached_items' in ledger_build: the count must be between 0 and \
             {}, inclusive. 0 turns the cache off.",
            ledger::build_read_view::MAX_MAX_ENTRIES
        ));
    }
    Ok(value as usize)
}

/// rippled 3.5.0 `Config::localLoadFeeUpdatesEnabled` (e30982c3c3):
/// `[local_load_fee_updates]` takes 0, 1, true or false in any letter case;
/// default true. Any other value stops startup.
fn config_local_load_fee_updates(config: &BasicConfig) -> Result<bool, String> {
    match config_single_legacy(config, "local_load_fee_updates")? {
        None => Ok(true),
        Some(raw) => config_bool(&raw).ok_or_else(|| {
            "Invalid value in [local_load_fee_updates]: must be 0, 1, true or false.".to_owned()
        }),
    }
}

fn config_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

/// rippled `Config::loadFromString` `[ledger_history]`: default 256, `full` is
/// unlimited, `none` is 0, anything else must be an unsigned 32-bit integer
/// (a malformed value is a startup error). Standalone forces 0.
fn config_ledger_history(config: &BasicConfig, standalone: bool) -> Result<u32, String> {
    let value = config_single_legacy(config, "ledger_history")?.map_or(Ok(256), |raw| {
        match raw.to_ascii_lowercase().as_str() {
            "full" => Ok(u32::MAX),
            "none" => Ok(0),
            _ => raw
                .parse::<u32>()
                .map_err(|_| format!("[ledger_history] is invalid: {raw}")),
        }
    })?;
    Ok(if standalone { 0 } else { value })
}

/// rippled `[fetch_depth]`: default 1,000,000,000; `none` is 0, `full` is
/// unlimited; a configured value is raised to at least 10. LedgerMaster then
/// clamps it to `online_delete` (`SHAMapStoreImp::clampFetchDepth`).
/// rippled `setupFeeVote(section(Sections::kVoting))`: each value overrides
/// the built-in default only when present and parseable (`reference_fee` as
/// u64 within the XRPAmount range, the reserves as u32). A validator without
/// `[voting]` votes the defaults (10 drops, 1 XRP, 0.2 XRP), which also set
/// the genesis ledger's fees.
fn config_fee_setup(config: &BasicConfig) -> crate::load::fee_vote::FeeSetup {
    let mut setup = crate::load::fee_vote::FeeSetup::default();
    let voting = config.section("voting");
    if let Ok(Some(value)) = voting.get::<u64>("reference_fee")
        && i64::try_from(value).is_ok()
    {
        setup.reference_fee = protocol::XRPAmount::from_drops(value as i64);
    }
    if let Ok(Some(value)) = voting.get::<u32>("account_reserve") {
        setup.account_reserve = protocol::XRPAmount::from_drops(i64::from(value));
    }
    if let Ok(Some(value)) = voting.get::<u32>("owner_reserve") {
        setup.owner_reserve = protocol::XRPAmount::from_drops(i64::from(value));
    }
    setup
}

fn config_fetch_depth(config: &BasicConfig) -> Result<u32, String> {
    let fetch_depth = match config_single_legacy(config, "fetch_depth")? {
        None => 1_000_000_000,
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "none" => 0,
            "full" => u32::MAX,
            _ => raw
                .parse::<u32>()
                .map_err(|_| format!("[fetch_depth] is invalid: {raw}"))?,
        }
        .max(10),
    };
    let online_delete = config
        .section("node_db")
        .get::<u32>("online_delete")
        .ok()
        .flatten()
        .unwrap_or(0);
    Ok(if online_delete != 0 {
        fetch_depth.min(online_delete)
    } else {
        fetch_depth
    })
}

/// rippled `getSingleSection`: the section's single value, trimmed. More than
/// one line is logged and treated as absent, so the default applies.
fn config_single_legacy(config: &BasicConfig, section: &str) -> Result<Option<String>, String> {
    match config.section(section).values() {
        [] => Ok(None),
        [value] => Ok(Some(value.trim().to_owned())),
        values => {
            tracing::warn!(
                target: "config",
                section,
                lines = values.len(),
                "Section '{section}': requires 1 line not {} lines.",
                values.len()
            );
            Ok(None)
        }
    }
}

fn config_legacy_u32(config: &BasicConfig, section: &str) -> Option<u32> {
    let value = config.legacy(section).ok()?;
    let trimmed = value.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "full" => Some(u32::MAX),
        "none" => Some(0),
        _ => trimmed.parse::<u32>().ok(),
    }
}

fn config_legacy_usize(config: &BasicConfig, section: &str) -> Option<usize> {
    config.legacy(section).ok()?.trim().parse::<usize>().ok()
}

/// Strict legacy-section parser for Config values where malformed, signed, or
/// multiple entries must fail bootstrap rather than silently choosing a default.
/// rippled Config.cpp: `maxTransactions = std::clamp(lexicalCastThrow<int>(v),
/// kMinJobQueueTx, kMaxJobQueueTx)` when `[max_transactions]` is present.
fn config_max_transactions(config: &BasicConfig) -> Result<usize, String> {
    use crate::state::app_registry::{DEFAULT_MAX_TRANSACTIONS, MAX_TRANSACTIONS_RANGE};
    let values = config.section("max_transactions").values();
    let Some(value) = values.first() else {
        return Ok(DEFAULT_MAX_TRANSACTIONS);
    };
    let parsed = value
        .trim()
        .parse::<i32>()
        .map_err(|_| "invalid [max_transactions] configuration: expected an integer".to_owned())?;
    let (min, max) = (
        *MAX_TRANSACTIONS_RANGE.start() as i32,
        *MAX_TRANSACTIONS_RANGE.end() as i32,
    );
    Ok(parsed.clamp(min, max) as usize)
}

/// rippled PeerImp::handleTransaction admission after `shouldProcess`:
/// never-synced servers and servers whose validated ledger is older than four
/// minutes drop relayed transactions ("No new transactions until
/// synchronized"), and a full JtTransaction backlog drops them too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayedTransactionAdmission {
    NeedNetworkLedger,
    NotSynchronized,
    QueueFull,
    Schedule,
}

const RELAYED_TRANSACTION_MAX_VALIDATED_AGE: Duration = Duration::from_secs(4 * 60);

fn classify_relayed_transaction(
    need_network_ledger: bool,
    validated_ledger_age: Duration,
    queued_transaction_jobs: usize,
    max_transactions: usize,
) -> RelayedTransactionAdmission {
    if need_network_ledger {
        RelayedTransactionAdmission::NeedNetworkLedger
    } else if validated_ledger_age > RELAYED_TRANSACTION_MAX_VALIDATED_AGE {
        RelayedTransactionAdmission::NotSynchronized
    } else if queued_transaction_jobs > max_transactions {
        RelayedTransactionAdmission::QueueFull
    } else {
        RelayedTransactionAdmission::Schedule
    }
}

fn config_single_unsigned(config: &BasicConfig, section: &str) -> Result<Option<usize>, String> {
    let values = config.section(section).values();
    match values {
        [] => Ok(None),
        [value] => value.trim().parse::<usize>().map(Some).map_err(|_| {
            format!("invalid [{section}] configuration: expected one unsigned integer")
        }),
        _ => Err(format!(
            "invalid [{section}] configuration: expected one value"
        )),
    }
}

/// Match rippled Config's `[sweep_interval]`: administrators may override the
/// node-size SweepInterval, but only with a value in the reference's 10–600
/// second range.
fn configured_sweep_interval(config: &BasicConfig, default: u64) -> Result<u64, String> {
    if !config.exists("sweep_interval") {
        return Ok(default);
    }
    let raw = config
        .legacy("sweep_interval")
        .map_err(|error| format!("invalid [sweep_interval] configuration: {error}"))?;
    let seconds = raw
        .trim()
        .parse::<u64>()
        .map_err(|_| "invalid [sweep_interval]: must be an integer from 10 to 600".to_owned())?;
    if !(10..=600).contains(&seconds) {
        return Err("invalid [sweep_interval]: must be between 10 and 600 inclusive".to_owned());
    }
    Ok(seconds)
}

/// Parse the `[transaction_queue]` config section.
/// All fields are optional — unset fields use TxQSetup::default().
/// rippled `setup_TxQ`: the `[transaction_queue]` keys are `key = value`
/// lines, so they are read through the section's key lookup by
/// `tx::setup_txq`. A maximum below a minimum fails startup, as in rippled.
fn parse_txq_setup(config: &BasicConfig, standalone: bool) -> Result<tx::TxQSetup, String> {
    let setup = tx::setup_txq(config, standalone).map_err(|error| error.to_string())?;
    tracing::info!(target: "bootstrap",
        ledgers_in_queue = setup.ledgers_in_queue,
        queue_size_min = setup.queue_size_min,
        minimum_txn_in_ledger = setup.minimum_txn_in_ledger,
        target_txn_in_ledger = setup.target_txn_in_ledger,
        maximum_txn_per_account = setup.maximum_txn_per_account,
        "Loaded [transaction_queue] config"
    );
    Ok(setup)
}

fn config_path_search_max(config: &BasicConfig) -> u32 {
    if let Some(explicit) = config_legacy_u32(config, "path_search_max") {
        return explicit;
    }

    if config.exists("validation_seed") || config.exists("validator_token") {
        0
    } else {
        3
    }
}

fn parse_basic_config_text(text: &str) -> Result<BasicConfig, String> {
    let mut sections = IniFileSections::new();
    let mut current_section = String::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            current_section = line[1..line.len() - 1].trim().to_owned();
            let _ = sections.entry(current_section.clone()).or_default();
            continue;
        }

        sections
            .entry(current_section.clone())
            .or_default()
            .push(raw_line.to_owned());
    }

    let mut config = BasicConfig::new();
    config.build(&sections);
    Ok(config)
}

/// The node's startup flags (`quaxar run --help`).
pub fn startup_usage() -> String {
    usage()
}

fn usage() -> String {
    [
        "usage: quaxar [options]            start the node (see also `quaxar --help`)",
        "General Options:",
        "  --conf PATH         Specify the configuration file.",
        "  --debug             Enable normally suppressed debug logging",
        "  --definitions       Output server definitions as JSON and exit.",
        "  --help, -h          Display this message.",
        "  --newnodeid         Generate a new node identity for this server.",
        "  --nodeid ID         Specify the node identity for this server.",
        "  --quorum N          Override the minimum validation quorum.",
        "  --silent            No output to the console after startup.",
        "  --standalone, -a    Run with no peers.",
        "  --verbose, -v       Verbose logging.",
        "  --version           Display the build version.",
        "",
        "Ledger/Data Options:",
        "  --force_ledger_present_range MIN,MAX",
        "                      Specify the range of present ledgers for testing.",
        "  --import            Import an existing node database.",
        "  --ledger ID         Load the specified ledger and start from the value given.",
        "  --ledgerfile PATH   Load the specified ledger file.",
        "  --load              Load the current ledger from the local DB.",
        "  --net               Get the initial ledger from the network.",
        "  --replay            Replay a ledger close.",
        "  --trap_tx_hash HASH Trap a specific transaction during replay.",
        "  --start             Start from a fresh Ledger.",
        "  --vacuum            VACUUM the transaction db.",
        "  --valid             Consider the initial ledger a valid network ledger.",
        "",
        "RPC Client Options:",
        "  --rpc               Perform rpc command. Assumed if any positional parameters provided.",
        "  --rpc_ip IP[:PORT]  Specify the IP address for RPC command.",
        "  --rpc_port PORT     Specify the port number for RPC command.",
        "",
        "Unit Test Options:",
        "  --quiet, -q         Suppress test suite messages.",
        "  --unittest [SEL]    Perform unit tests.",
        "  --unittest-arg ARG  Supplies an argument string to unit tests.",
        "  --unittest-ipv6     Use IPv6 localhost when running unittests.",
        "  --unittest-log      Force unit test log message output.",
        "  --unittest-jobs N   Number of unittest jobs to run in parallel.",
    ]
    .join("\n")
}

struct SystemDescriptorLimitProvider;

impl DescriptorLimitProvider for SystemDescriptorLimitProvider {
    fn current_descriptor_limit(&self) -> Option<u64> {
        #[cfg(unix)]
        {
            use libc::{RLIM_INFINITY, RLIMIT_NOFILE, getrlimit, rlimit};
            let mut limits = rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            let status = unsafe { getrlimit(RLIMIT_NOFILE, &mut limits) };
            if status != 0 || limits.rlim_cur == RLIM_INFINITY {
                return None;
            }
            Some(limits.rlim_cur)
        }

        #[cfg(not(unix))]
        {
            None
        }
    }

    fn set_descriptor_limit(&self, requested: u64) -> Option<u64> {
        #[cfg(unix)]
        {
            use libc::{RLIMIT_NOFILE, getrlimit, rlimit, setrlimit};
            let mut limits = rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if unsafe { getrlimit(RLIMIT_NOFILE, &mut limits) } != 0 {
                return None;
            }
            limits.rlim_cur = requested;
            if unsafe { setrlimit(RLIMIT_NOFILE, &limits) } != 0 {
                return None;
            }
            Some(requested)
        }

        #[cfg(not(unix))]
        {
            let _ = requested;
            None
        }
    }
}

fn should_schedule_relayed_transaction(
    hash_router: &HashRouter,
    transaction_id: Uint256,
    peer_id: overlay::PeerId,
) -> bool {
    // rippled PeerImp::handleTransaction uses a ten-second per-transaction
    // process interval before queuing the RcvCheckTx job.
    const TX_PROCESS_INTERVAL: Duration = Duration::from_secs(10);
    hash_router
        .should_process(transaction_id, peer_id, TX_PROCESS_INTERVAL)
        .0
}

/// Generic `TMGetObjectByHash` replies are cache updates for coordinator
/// sessions, but unlike `otFETCH_PACK` replies they do not enter LedgerMaster's
/// gotFetchPack single-flight. Schedule one coordinator wake only after at
/// least one valid object was cached and only once coordinator ownership is
/// active; legacy acquisition retains its established timeout/worker path.
const fn should_schedule_coordinator_fetch_pack_wake(
    stored: usize,
    coordinator_installed: bool,
) -> bool {
    stored > 0 && coordinator_installed
}

#[cfg(test)]
mod tests {
    /// rippled Application.cpp JobQueue thread count: nodeSize >= 4 (huge)
    /// with 16+ cores gets 6 + min(cores, 8); otherwise nodeSize >= 3 (large
    /// or huge) with 8+ cores gets 4 + min(cores, 6); else 2 + min(cores, 4).
    /// rippled `Config::setupControl`: without `[node_size]`, pick the first
    /// size whose RAM floor (6, 8, 12, 24 GiB) the machine is under, then cap
    /// it at hardware threads / 2. Standalone stays tiny.
    #[test]
    fn node_size_is_auto_detected_like_rippled_when_not_configured() {
        use super::auto_node_size as auto;
        assert_eq!(auto(4, 8), "tiny");
        assert_eq!(auto(6, 8), "small");
        assert_eq!(auto(8, 8), "medium");
        assert_eq!(auto(15, 8), "large");
        assert_eq!(auto(24, 8), "huge");
        assert_eq!(auto(64, 4), "medium", "capped at 4 threads / 2");
        assert_eq!(auto(64, 2), "small");
        assert_eq!(auto(64, 1), "tiny");
        assert_eq!(auto(64, 0), "huge", "unknown thread count: no cap");

        let empty = super::parse_basic_config_text("").expect("config parses");
        assert_eq!(super::effective_node_size(&empty, true), "tiny");
        let set = super::parse_basic_config_text("[node_size]\nLarge\n").expect("config parses");
        assert_eq!(super::effective_node_size(&set, false), "large");
        assert_eq!(super::effective_node_size(&set, true), "large");
    }

    /// rippled Application.cpp: standalone runs one JobQueue thread before
    /// `[workers]` is consulted.
    #[test]
    fn standalone_uses_one_job_thread_even_with_workers() {
        assert_eq!(super::job_queue_thread_count(Some(8), true, 6), 1);
        assert_eq!(super::job_queue_thread_count(Some(8), false, 6), 8);
        assert_eq!(super::job_queue_thread_count(None, false, 6), 6);
        assert_eq!(super::job_queue_thread_count(Some(0), false, 6), 6);
    }

    #[test]
    fn job_queue_threads_follow_rippled_formula() {
        use super::job_queue_threads_for as threads;
        assert_eq!(threads(None, 4), 6);
        assert_eq!(threads(Some("medium"), 16), 6);
        assert_eq!(threads(Some("large"), 4), 6);
        assert_eq!(threads(Some("large"), 8), 10);
        assert_eq!(threads(Some("large"), 32), 10);
        assert_eq!(threads(Some("huge"), 4), 6);
        assert_eq!(
            threads(Some("huge"), 8),
            10,
            "huge with 8-15 cores takes the large branch"
        );
        assert_eq!(threads(Some("huge"), 12), 10);
        assert_eq!(threads(Some("huge"), 16), 14);
        assert_eq!(threads(Some("huge"), 64), 14);
    }

    fn legacy_config(entries: &[(&str, &str)]) -> basics::basic_config::BasicConfig {
        let mut config = basics::basic_config::BasicConfig::new();
        for (section, value) in entries {
            if let Some(key) = value.strip_prefix("node_db:") {
                let (k, v) = key.split_once('=').expect("k=v");
                config.section_mut("node_db").set(k, v);
            } else {
                config.section_mut(*section).append(*value);
            }
        }
        config
    }

    /// rippled Config.h `ledgerHistory = 256`; full / none / number; a
    /// malformed value throws; standalone forces 0.
    /// rippled `[node_size]`: names (any case) or a number capped at 4; a bad
    /// value fails startup. `[features]` rejects unknown names; boolean
    /// sections reject non-booleans.
    #[test]
    fn rippled_config_values_are_validated_like_rippled() {
        assert_eq!(super::node_size_name("Medium"), Some("medium"));
        assert_eq!(super::node_size_name("0"), Some("tiny"));
        assert_eq!(super::node_size_name("3"), Some("large"));
        assert_eq!(super::node_size_name("9"), Some("huge"));
        assert_eq!(super::node_size_name("enormous"), None);
        let check = |entries: &[(&str, &str)]| super::validate_rippled_config_values(&legacy_config(entries));
        assert!(check(&[("node_size", "2")]).is_ok());
        assert!(check(&[("node_size", "enormous")]).is_err());
        assert!(check(&[("features", "NotARealAmendment")]).is_err());
        assert!(check(&[("features", "Flow")]).is_ok());
        assert!(check(&[("compression", "1")]).is_ok());
        assert!(check(&[("ledger_replay", "yes")]).is_err());
        assert!(check(&[("beta_rpc_api", "maybe")]).is_err());
    }

    fn ledger_build_config(value: &str) -> basics::basic_config::BasicConfig {
        let mut config = basics::basic_config::BasicConfig::new();
        config
            .section_mut("ledger_build")
            .set("max_cached_items", value);
        config
    }

    /// rippled 3.5.0 aa479f18c8 `[ledger_build] max_cached_items`.
    #[test]
    fn ledger_build_max_cached_items_is_parsed_like_rippled() {
        let parse =
            |value: &str| super::config_ledger_build_max_cached_items(&ledger_build_config(value));
        assert_eq!(
            super::config_ledger_build_max_cached_items(&basics::basic_config::BasicConfig::new()),
            Ok(250_000)
        );
        assert_eq!(parse("0"), Ok(0));
        assert_eq!(parse("+12"), Ok(12));
        assert_eq!(parse("10000000"), Ok(10_000_000));
        let not_a_count = Err(
            "Invalid value 'max_cached_items' in ledger_build: must be of the form \
             '<number>' representing a count of ledger entries."
                .to_owned(),
        );
        for bad in ["-1", "ten", "", "1.5", "99999999999999999999999"] {
            assert_eq!(parse(bad), not_a_count, "{bad}");
        }
        assert_eq!(
            parse("10000001"),
            Err(
                "Invalid value 'max_cached_items' in ledger_build: the count must be between 0 \
                 and 10000000, inclusive. 0 turns the cache off."
                    .to_owned()
            )
        );
    }

    /// rippled 3.5.0 e30982c3c3 `[local_load_fee_updates]`: 0, 1, true or
    /// false in any case, default true; another value or a repeated section
    /// stops startup.
    #[test]
    fn local_load_fee_updates_is_parsed_like_rippled() {
        let parse = |entries: &[(&str, &str)]| {
            super::config_local_load_fee_updates(&legacy_config(entries))
        };
        assert_eq!(parse(&[]), Ok(true));
        assert_eq!(parse(&[("local_load_fee_updates", "0")]), Ok(false));
        assert_eq!(parse(&[("local_load_fee_updates", "FALSE")]), Ok(false));
        assert_eq!(parse(&[("local_load_fee_updates", "True")]), Ok(true));
        assert_eq!(parse(&[("local_load_fee_updates", "1")]), Ok(true));
        assert_eq!(
            parse(&[("local_load_fee_updates", "yes")]),
            Err(
                "Invalid value in [local_load_fee_updates]: must be 0, 1, true or false."
                    .to_owned()
            )
        );
        let repeated = legacy_config(&[
            ("local_load_fee_updates", "0"),
            ("local_load_fee_updates", "1"),
        ]);
        assert!(super::validate_rippled_config_values(&repeated).is_err());
    }

    /// A peer asks for state nodes of a ledger whose backed map has released
    /// its children (they are in the node store only). The reply must read
    /// them from the store. Before, a quaxar-only network could not serve
    /// such ledgers: a validator that built a ledger alone left the others
    /// unable to acquire it, and they never joined its chain.
    #[test]
    fn shamap_replies_read_released_nodes_from_the_store() {
        use basics::base_uint::Uint256;
        use basics::memory::intrusive_pointer::SharedIntrusive;
        use basics::sha_map_hash::SHAMapHash;
        use shamap::item::SHAMapItem;
        use shamap::mutation::MutableTree;
        use shamap::nodes::tree_node::SHAMapTreeNode;
        use shamap::sync::{SHAMapType, SyncState, SyncTree};
        use shamap::tree_node::SHAMapNodeType;
        use std::collections::HashMap;

        let mut tree = MutableTree::new(7);
        for i in 0..64u64 {
            let key = Uint256::from_array(*protocol::sha512_half(i.to_le_bytes()).data());
            let item = SHAMapItem::new(key, vec![i as u8; 40]);
            let added = tree.add_item(SHAMapNodeType::AccountState, item);
            added.expect("leaf inserts");
        }
        tree.unshare();
        // The node store: every node by hash, in prefix format.
        let mut store: HashMap<SHAMapHash, Vec<u8>> = HashMap::new();
        let mut stack = vec![tree.root()];
        while let Some(node) = stack.pop() {
            let raw = node.serialize_with_prefix().expect("serializes");
            store.insert(node.get_hash(), raw);
            if node.is_inner() {
                for branch in 0..16 {
                    if let Some(child) = node.get_child(branch) {
                        stack.push(child);
                    }
                }
            }
        }
        let root_hash = tree.root().get_hash();
        // A root read back from the store has no children in memory.
        let root = SHAMapTreeNode::make_from_prefix(&store[&root_hash], root_hash).expect("root");
        let state = SyncState::Immutable;
        let map = SyncTree::from_root_with_type(root, SHAMapType::State, true, 7, state);
        let request = vec![shamap::nodes::node_id::SHAMapNodeId::default()];

        let mut no_store = |_: SHAMapHash| -> Option<SharedIntrusive<SHAMapTreeNode>> { None };
        assert!(super::shamap_reply_nodes(&map, &request, 1, true, &mut no_store).is_empty());

        let mut from_store = |hash: SHAMapHash| {
            let raw = store.get(&hash)?;
            SHAMapTreeNode::make_from_prefix(raw, hash).ok()
        };
        let nodes = super::shamap_reply_nodes(&map, &request, 1, true, &mut from_store);
        assert!(nodes.len() > 1, "root and children, got {}", nodes.len());
        assert!(nodes.iter().all(|n| n.nodeid.is_some()));
    }

    fn test_peer(id: u32) -> Arc<overlay::PeerImp> {
        let secret = protocol::SecretKey::from_bytes([id as u8; 32]);
        let public =
            protocol::derive_public_key(protocol::KeyType::Secp256k1, &secret).expect("public key");
        overlay::PeerImp::new(
            id,
            std::net::SocketAddr::from(([127, 0, 0, 1], 6000 + id as u16)),
            public,
            format!("peer-{id}"),
        )
    }

    /// rippled 3.5.0 b8dedb8aae: a reply stops taking nodes once their data
    /// reaches `kSoftMaxReplyBytes`, so it exceeds it by at most one node.
    #[test]
    fn shamap_replies_stop_at_the_soft_byte_budget() {
        use basics::base_uint::Uint256;
        use basics::memory::intrusive_pointer::SharedIntrusive;
        use basics::sha_map_hash::SHAMapHash;
        use shamap::item::SHAMapItem;
        use shamap::mutation::MutableTree;
        use shamap::nodes::tree_node::SHAMapTreeNode;
        use shamap::sync::{SHAMapType, SyncState, SyncTree};
        use shamap::tree_node::SHAMapNodeType;

        const LEAF_BYTES: usize = 512 * 1024;
        let mut tree = MutableTree::new(7);
        for i in 0..32u64 {
            let key = Uint256::from_array(*protocol::sha512_half(i.to_le_bytes()).data());
            let item = SHAMapItem::new(key, vec![i as u8; LEAF_BYTES]);
            tree.add_item(SHAMapNodeType::AccountState, item)
                .expect("leaf inserts");
        }
        tree.unshare();
        let state = SyncState::Immutable;
        let map = SyncTree::from_root_with_type(tree.root(), SHAMapType::State, true, 7, state);
        let request = vec![shamap::nodes::node_id::SHAMapNodeId::default()];
        let mut no_store = |_: SHAMapHash| -> Option<SharedIntrusive<SHAMapTreeNode>> { None };

        let nodes = super::shamap_reply_nodes(&map, &request, 3, true, &mut no_store);
        let bytes: usize = nodes.iter().map(|node| node.nodedata.len()).sum();
        let budget = overlay::peer_requests::SOFT_MAX_REPLY_BYTES;
        assert!(bytes >= budget, "reply holds {bytes} bytes");
        assert!(
            bytes < budget + LEAF_BYTES + 1024,
            "reply holds {bytes} bytes"
        );
        // Without the budget every one of the 32 leaves would be served.
        let leaves = nodes
            .iter()
            .filter(|node| node.nodedata.len() >= LEAF_BYTES)
            .count();
        assert!(leaves < 32, "{leaves} leaves served");
    }

    /// rippled 3.5.0 b8dedb8aae: a node ID listed more than once is served
    /// once, and at most `kSoftMaxReplyNodes` IDs are read, counting repeats.
    #[test]
    fn requested_node_ids_serve_repeats_once_and_stop_at_the_soft_cap() {
        use shamap::nodes::node_id::SHAMapNodeId;

        let root = SHAMapNodeId::default();
        let child = root.get_child_node_id(3).expect("child");
        let message = overlay::TmGetLedger {
            itype: 2,
            node_i_ds: vec![
                root.get_raw_string(),
                child.get_raw_string(),
                root.get_raw_string(),
            ],
            ..Default::default()
        };
        let requested = super::requested_node_ids(&message).expect("parses");
        assert_eq!(requested.node_ids, vec![root, child]);
        assert!(requested.repeats);
        assert!(!requested.too_many);

        let flood = overlay::TmGetLedger {
            itype: 2,
            node_i_ds: vec![root.get_raw_string(); overlay::SOFT_MAX_REPLY_NODES + 1],
            ..Default::default()
        };
        let requested = super::requested_node_ids(&flood).expect("parses");
        assert_eq!(requested.node_ids, vec![root]);
        assert!(requested.repeats);
        assert!(requested.too_many);

        let base = overlay::TmGetLedger {
            itype: 0,
            node_i_ds: vec![vec![0xff; 3]],
            ..Default::default()
        };
        assert_eq!(
            super::requested_node_ids(&base),
            Some(super::RequestedNodeIds::default())
        );
        let invalid = overlay::TmGetLedger {
            itype: 1,
            node_i_ds: vec![vec![0xff; 3]],
            ..Default::default()
        };
        assert_eq!(super::requested_node_ids(&invalid), None);
    }

    fn object(
        hash: Uint256,
        data: Vec<u8>,
        seq: Option<u32>,
    ) -> overlay::message::wire::TmIndexedObject {
        overlay::message::wire::TmIndexedObject {
            hash: Some(hash.data().to_vec()),
            node_id: None,
            index: None,
            data: Some(data),
            ledger_seq: seq,
        }
    }

    fn object_reply(
        objects: Vec<overlay::message::wire::TmIndexedObject>,
    ) -> overlay::TmGetObjectByHash {
        overlay::TmGetObjectByHash {
            r#type: overlay::message::wire::tm_get_object_by_hash::ObjectType::OtStateNode as i32,
            query: false,
            ledger_hash: None,
            fat: None,
            objects,
        }
    }

    /// rippled 5fdfbc988e: an object reply is stored only for objects this
    /// node asked its sender for; the rest is charged as unrequested.
    #[test]
    fn object_reply_is_stored_only_when_requested() {
        use overlay::peer_requests::PeerRequestState;
        let state_node =
            overlay::message::wire::tm_get_object_by_hash::ObjectType::OtStateNode as i32;
        let asked = Uint256::from_array([1; 32]);
        let other = Uint256::from_array([2; 32]);
        let requests = PeerRequestState::default();
        requests.add_object_requests_at(&[(state_node, asked)], std::time::Instant::now());

        let reply = object_reply(vec![
            object(asked, vec![7; 40], None),
            object(other, vec![8; 40], None),
        ]);
        let outcome = super::take_object_reply(&reply, Some(&requests));
        assert_eq!(outcome.store, vec![(asked, vec![7; 40])]);
        assert_eq!(
            outcome.fee.fee().map(resource::Charge::cost),
            Some(resource::FEE_USELESS_DATA.cost())
        );

        // Asked once, so a second copy is unrequested and not stored.
        let again = super::take_object_reply(&reply, Some(&requests));
        assert!(again.store.is_empty());

        // A peer that tracks nothing stores nothing.
        let untracked = super::take_object_reply(&reply, None);
        assert!(untracked.store.is_empty());
        assert!(untracked.fee.fee().is_some());
    }

    /// rippled 5fdfbc988e, 514f295f92: a reply holding more objects than a
    /// query asks for, or only data answering no request, is charged by size.
    #[test]
    fn object_reply_charges_oversized_and_unused_data() {
        use overlay::peer_requests::{
            FREE_OBJECTS_PER_REQUEST, compute_oversized_get_object_by_hash_fee,
        };
        let many = (0..=FREE_OBJECTS_PER_REQUEST as u8)
            .map(|n| object(Uint256::from_array([n; 32]), vec![n; 4], None))
            .collect();
        let outcome = super::take_object_reply(&object_reply(many), None);
        assert!(outcome.store.is_empty());
        assert_eq!(
            outcome.fee.fee().map(resource::Charge::cost),
            Some(compute_oversized_get_object_by_hash_fee(false, FREE_OBJECTS_PER_REQUEST).cost())
        );

        // 2 MiB of unrequested data costs more than the useless-data charge.
        let big = object(Uint256::from_array([9; 32]), vec![0; 2 * 1024 * 1024], None);
        let outcome = super::take_object_reply(&object_reply(vec![big]), None);
        assert!(outcome.fee.fee().map(resource::Charge::cost) > Some(256));

        // An empty reply holds nothing usable and is free.
        let outcome = super::take_object_reply(&object_reply(Vec::new()), None);
        assert!(outcome.fee.fee().is_none());
    }

    /// rippled 5fdfbc988e: a fetch pack is stored only when this node asked
    /// its sender for it, and not for ledgers this node holds.
    #[test]
    fn fetch_pack_is_stored_only_when_requested() {
        use overlay::message::wire::tm_get_object_by_hash::ObjectType;
        use overlay::peer_requests::PeerRequestState;
        let have = Uint256::from_array([0x44; 32]);
        let pack = overlay::TmGetObjectByHash {
            r#type: ObjectType::OtFetchPack as i32,
            query: false,
            ledger_hash: Some(have.data().to_vec()),
            fat: None,
            objects: vec![
                object(Uint256::from_array([1; 32]), vec![1; 8], Some(10)),
                object(Uint256::from_array([2; 32]), vec![2; 8], Some(10)),
                object(Uint256::from_array([3; 32]), vec![3; 8], Some(9)),
            ],
        };

        let unrequested = super::take_fetch_pack_reply(&pack, None, |_| false);
        assert!(unrequested.store.is_empty());
        assert!(!unrequested.got_fetch_pack);
        assert!(unrequested.fee.fee().is_some());

        let requests = PeerRequestState::default();
        requests.add_object_requests_at(
            &[(ObjectType::OtFetchPack as i32, have)],
            std::time::Instant::now(),
        );
        let outcome = super::take_fetch_pack_reply(&pack, Some(&requests), |seq| seq == 9);
        assert_eq!(outcome.store.len(), 2);
        assert!(outcome.got_fetch_pack);
        assert!(outcome.progress);
        assert_eq!(outcome.pack_seq, 9);
        assert!(outcome.fee.fee().is_none());
    }

    /// rippled 76e2ddd917: a malformed hash ends the request before any
    /// lookup; a repeated hash is looked up once; lookups stop once the reply
    /// reaches the soft byte budget.
    #[test]
    fn object_lookups_check_hashes_first_serve_repeats_once_and_stop_at_the_budget() {
        let first = Uint256::from_array([1; 32]);
        let mut malformed = vec![object(first, Vec::new(), None)];
        malformed.push(overlay::message::wire::TmIndexedObject {
            hash: Some(vec![1, 2, 3]),
            ..Default::default()
        });
        let mut lookups = 0;
        assert!(
            super::serve_object_lookups(&malformed, |_, _| {
                lookups += 1;
                Some(Vec::new())
            })
            .is_none()
        );
        assert_eq!(lookups, 0);

        let second = Uint256::from_array([2; 32]);
        let repeated = vec![
            object(first, Vec::new(), None),
            object(second, Vec::new(), None),
            object(first, Vec::new(), None),
        ];
        let mut looked_up = Vec::new();
        let served = super::serve_object_lookups(&repeated, |hash, _| {
            looked_up.push(*hash);
            Some(vec![0; 10])
        })
        .expect("well formed");
        assert_eq!(looked_up, vec![first, second]);
        assert!(served.repeats);
        assert_eq!(served.objects.len(), 2);

        let many = (0..20u8)
            .map(|n| object(Uint256::from_array([n; 32]), Vec::new(), None))
            .collect::<Vec<_>>();
        let served = super::serve_object_lookups(&many, |_, _| Some(vec![0; 1024 * 1024]))
            .expect("well formed");
        assert_eq!(served.objects.len(), 8);
    }

    /// rippled 677472aa7a: a relayed reply is passed back only when this node
    /// relayed the request to its sender; the requester is charged by size.
    #[test]
    fn relayed_ledger_data_is_passed_back_only_when_relayed() {
        use overlay::Peer;
        let sender = test_peer(51);
        let requester = test_peer(52);
        let hash = Uint256::from_array([0x77; 32]);
        let reply = overlay::TmLedgerData {
            ledger_hash: hash.data().to_vec(),
            ledger_seq: 5,
            r#type: 2,
            nodes: vec![overlay::message::wire::TmLedgerNode {
                nodedata: vec![1; 2 * 1024 * 1024],
                nodeid: Some(vec![0; 33]),
                reference: None,
            }],
            request_cookie: Some(52),
            error: None,
        };
        let find = |id: u32| -> Option<Arc<dyn overlay::Peer>> {
            match id {
                51 => Some(sender.clone()),
                52 => Some(requester.clone()),
                _ => None,
            }
        };

        // Unrequested: dropped, and its sender charged at least useless data.
        super::relay_ledger_data_reply(find, 51, 52, reply.clone());
        assert!(requester.queued_messages().is_empty());
        let charges = sender.charges();
        assert_eq!(charges.len(), 1);
        assert!(charges[0].0.cost() > resource::FEE_USELESS_DATA.cost());

        let requests = sender.requests().expect("tracks requests");
        assert!(requests.add_relayed_request(
            (52, hash, 2),
            &overlay::peer_requests::compute_relayed_request_fee(1)
        ));
        super::relay_ledger_data_reply(find, 51, 52, reply);
        assert_eq!(requester.queued_messages().len(), 1);
        let charged = requester.charges();
        assert_eq!(charged.len(), 1);
        assert_eq!(charged[0].1, "TMLedgerData: relayed reply");
        assert_eq!(sender.charges().len(), 1);
    }

    /// rippled 677472aa7a: a relayed request pays 25 units plus one per 256
    /// node IDs before it takes a job, and none once the peer's relayed
    /// requests are over their allowance.
    #[test]
    fn relayed_get_ledger_pays_its_minimum_until_over_the_allowance() {
        use overlay::Peer;
        use overlay::peer_requests::MAX_RELAYED_BALANCE;

        let peer = test_peer(41);
        let message = overlay::TmGetLedger {
            itype: 2,
            node_i_ds: vec![Vec::new(); 600],
            request_cookie: Some(9),
            ..Default::default()
        };
        let fee = super::admit_relayed_get_ledger(peer.as_ref(), &message).expect("admitted");
        assert_eq!(fee.cost(), 27);
        let base = overlay::TmGetLedger {
            itype: 0,
            node_i_ds: vec![Vec::new(); 600],
            request_cookie: Some(9),
            ..Default::default()
        };
        assert_eq!(
            super::admit_relayed_get_ledger(peer.as_ref(), &base)
                .expect("admitted")
                .cost(),
            25
        );
        let requests = peer.requests().expect("peer tracks requests");
        requests.note_served_relayed_reply(
            (MAX_RELAYED_BALANCE * resource::DECAY_WINDOW_SECONDS) as i32,
        );
        assert!(super::admit_relayed_get_ledger(peer.as_ref(), &message).is_none());
    }

    /// `[transaction_queue]` settings are `key = value` lines. They used to be
    /// read from the section's bare values, where such lines never appear,
    /// so every setting was silently left at its default.
    #[test]
    fn transaction_queue_key_value_lines_are_applied() {
        const Q: &str = "transaction_queue";
        let config = legacy_config(&[
            (Q, "minimum_txn_in_ledger = 4294967295"),
            (Q, "target_txn_in_ledger = 4294967295"),
            (Q, "normal_consensus_increase_percent = 5000"),
            (Q, "maximum_txn_per_account = 21"),
        ]);
        let setup = super::parse_txq_setup(&config, false).expect("valid queue config");
        assert_eq!(setup.minimum_txn_in_ledger, 4_294_967_295);
        assert_eq!(setup.target_txn_in_ledger, 4_294_967_295);
        // Clamped to 1000, as in rippled.
        assert_eq!(setup.normal_consensus_increase_percent, 1000);
        assert_eq!(setup.maximum_txn_per_account, 21);

        let bad = legacy_config(&[
            (Q, "minimum_txn_in_ledger = 50"),
            (Q, "maximum_txn_in_ledger = 40"),
        ]);
        assert!(super::parse_txq_setup(&bad, false).is_err());
    }

    /// A token whose last base64 line ends in `=` padding must reach
    /// ValidatorKeys whole (mainnet Nov 12: the node refused to start).
    #[test]
    fn padded_validator_token_lines_are_all_read() {
        let mut config = basics::basic_config::BasicConfig::new();
        config
            .section_mut("validator_token")
            .append_lines(["eyJhYmMiOiAx", "fQ=="]);
        assert_eq!(
            config.section("validator_token").values(),
            ["eyJhYmMiOiAx".to_owned()],
            "values() drops the padded line (why lines() is required)"
        );
        assert_eq!(
            super::configured_validator_token(&config),
            Some(vec!["eyJhYmMiOiAx".to_owned(), "fQ==".to_owned()])
        );
        assert_eq!(super::configured_validator_token(&basics::basic_config::BasicConfig::new()), None);
    }

    /// rippled #8669 (Config_test): a repeated single-value section fails.
    #[test]
    fn repeated_single_value_section_is_rejected_like_rippled() {
        let check = |entries: &[(&str, &str)]| super::validate_rippled_config_values(&legacy_config(entries));
        assert_eq!(
            check(&[("network_id", "main"), ("network_id", "testnet")]),
            Err("[network_id] requires exactly one value, not 2".to_owned())
        );
        assert!(check(&[("ledger_history", "256"), ("ledger_history", "512")]).is_err());
        assert!(check(&[("network_id", "main")]).is_ok());
        // Multi-value sections are unaffected.
        assert!(check(&[("ips", "a 51235"), ("ips", "b 51235")]).is_ok());
    }

    #[test]
    fn ledger_history_matches_rippled() {
        assert_eq!(super::config_ledger_history(&legacy_config(&[]), false), Ok(256));
        let full = legacy_config(&[("ledger_history", "full")]);
        assert_eq!(super::config_ledger_history(&full, false), Ok(u32::MAX));
        let none = legacy_config(&[("ledger_history", "None")]);
        assert_eq!(super::config_ledger_history(&none, false), Ok(0));
        let n = legacy_config(&[("ledger_history", "2000")]);
        assert_eq!(super::config_ledger_history(&n, false), Ok(2000));
        assert_eq!(super::config_ledger_history(&n, true), Ok(0));
        let bad = legacy_config(&[("ledger_history", "lots")]);
        assert!(super::config_ledger_history(&bad, false).is_err());
    }

    /// rippled Config.h `fetchDepth = 1000000000`; none / full / number, then
    /// at least 10; LedgerMaster clamps it to online_delete.
    #[test]
    fn fetch_depth_matches_rippled_and_is_clamped_to_online_delete() {
        assert_eq!(super::config_fetch_depth(&legacy_config(&[])), Ok(1_000_000_000));
        let none = legacy_config(&[("fetch_depth", "none")]);
        assert_eq!(super::config_fetch_depth(&none), Ok(10));
        let small = legacy_config(&[("fetch_depth", "3")]);
        assert_eq!(super::config_fetch_depth(&small), Ok(10));
        let full = legacy_config(&[("fetch_depth", "full")]);
        assert_eq!(super::config_fetch_depth(&full), Ok(u32::MAX));
        let clamped = legacy_config(&[("x", "node_db:online_delete=512")]);
        assert_eq!(super::config_fetch_depth(&clamped), Ok(512));
        let bad = legacy_config(&[("fetch_depth", "deep")]);
        assert!(super::config_fetch_depth(&bad).is_err());
    }

    /// rippled `setupFeeVote`: [voting] overrides each default only when the
    /// value is present and parseable; account/owner reserves are u32.
    #[test]
    fn voting_section_overrides_fee_vote_defaults_like_rippled() {
        use protocol::XRPAmount;
        let mut config = basics::basic_config::BasicConfig::new();
        let defaults = super::config_fee_setup(&config);
        assert_eq!(defaults.reference_fee, XRPAmount::from_drops(10));
        assert_eq!(defaults.account_reserve, XRPAmount::from_drops(1_000_000));
        assert_eq!(defaults.owner_reserve, XRPAmount::from_drops(200_000));

        let voting = config.section_mut("voting");
        voting.set("reference_fee", "10");
        voting.set("account_reserve", "10000000");
        voting.set("owner_reserve", "2000000");
        let set = super::config_fee_setup(&config);
        assert_eq!(set.reference_fee, XRPAmount::from_drops(10));
        assert_eq!(set.account_reserve, XRPAmount::from_drops(10_000_000));
        assert_eq!(set.owner_reserve, XRPAmount::from_drops(2_000_000));

        let mut bad = basics::basic_config::BasicConfig::new();
        let voting = bad.section_mut("voting");
        voting.set("account_reserve", "5000000000"); // over u32
        voting.set("owner_reserve", "lots");
        let kept = super::config_fee_setup(&bad);
        assert_eq!(kept.account_reserve, XRPAmount::from_drops(1_000_000));
        assert_eq!(kept.owner_reserve, XRPAmount::from_drops(200_000));
    }

    /// online_delete 0 keeps every ledger: no pruning driver is built, so the
    /// store never deletes nodes (rippled SHAMapStoreImp with deleteInterval 0).
    /// Regression for the 2026-10-16 testnet stall: a node that cold-syncs
    /// from an empty store has no claimed ledger at startup, but must still
    /// roll the trusted baseline on its first claim.
    #[test]
    fn empty_store_still_rolls_the_trusted_baseline_on_first_claim() {
        use crate::ledger::inbound_ledgers::trusted_baseline as baseline;
        use std::sync::Arc;
        let dir = tempfile::TempDir::new().expect("tempdir");
        let mut config = basics::basic_config::BasicConfig::new();
        config.set_legacy("database_path", dir.path().join("sql").to_string_lossy());
        let node_db = config.section_mut("node_db");
        node_db.set("type", "fjall");
        node_db.set("path", dir.path().join("fjall").to_string_lossy());
        node_db.set("reserve_mb", "0");
        let bootstrap = crate::bootstrap_shamap_store(
            &config,
            false,
            256,
            1,
            8,
            64,
            2,
            &nodestore::ManagerImp::new(),
            Arc::new(nodestore::DummyScheduler) as Arc<dyn nodestore::Scheduler>,
            Arc::new(nodestore::NullJournal),
        )
        .expect("bootstrap");
        let driver = super::build_pruned_driver(&bootstrap.node_store, 512, u32::MAX)
            .expect("build")
            .expect("fjall pruning driver");
        assert_eq!(driver.store().metrics().claimed_seq, None, "empty store");

        let _serial = baseline::serial_for_test();
        baseline::clear_for_test();
        super::wire_trusted_baseline(&driver);
        assert!(baseline::active().is_none(), "nothing claimed yet");

        let root = basics::base_uint::Uint256::from_array([7; 32]);
        driver.notify_claimed_for_test(10, root);
        let active = baseline::active().expect("first claim installs a baseline");
        assert_eq!(active.stats().seq, 10);
        baseline::clear_for_test();
    }

    #[test]
    fn online_delete_zero_builds_no_pruning_driver() {
        use std::sync::Arc;
        let dir = tempfile::TempDir::new().expect("tempdir");
        let mut config = basics::basic_config::BasicConfig::new();
        config.set_legacy("database_path", dir.path().join("sql").to_string_lossy());
        let node_db = config.section_mut("node_db");
        node_db.set("type", "Memory");
        node_db.set("path", dir.path().join("node").to_string_lossy());
        let bootstrap = crate::bootstrap_shamap_store(
            &config,
            false,
            256,
            1,
            8,
            64,
            2,
            &nodestore::ManagerImp::new(),
            Arc::new(nodestore::DummyScheduler) as Arc<dyn nodestore::Scheduler>,
            Arc::new(nodestore::NullJournal),
        )
        .expect("bootstrap");
        let node_db = config.section("node_db").clone();
        let none = super::build_pruned_driver(&bootstrap.node_store, 0, u32::MAX)
            .expect("build");
        assert!(none.is_none(), "online_delete 0 must not prune");
        let some = super::build_pruned_driver(&bootstrap.node_store, 512, u32::MAX)
            .expect("build");
        assert_eq!(some.expect("pruning driver").online_delete(), 512);
    }

    use super::{
        APPLICATION_SWEEP_MALLOC_TRIM_TAG, ENDPOINT_HANDOUT_LIMIT, FetchPackAdmission,
        GenericGetObjectAdmission, LedgerDataIngressDisposition, LedgerReplayRequest, MainRuntime,
        StartUpType, admit_ledger_replay_request, amendments_from_config, build_endpoint_handout,
        build_validator_list_collection_messages, candidate_data_is_admissible,
        classify_fetch_pack_request, classify_generic_get_object_request, configured_feature_ids,
        configured_sweep_interval, fetch_pack_failure_charge, finish_ledger_replay_request,
        get_ledger_send_queue_is_admissible, get_object_query_send_queue_is_admissible,
        ledger_data_nodes_are_admissible, ledger_data_sequence_is_admissible,
        ledger_replay_job_may_serve, load_bootstrap_ledger_from_file, manifest_rate_limit_policy,
        parse_basic_config_text, relay_accepted_manifest, requested_transaction_envelope,
        route_bootstrap_ledger_data, sequence_is_fetchable_at_floor,
        should_schedule_coordinator_fetch_pack_wake, should_schedule_relayed_transaction,
        spawn_shutdown_watcher, transaction_object_request_is_admissible,
        trim_after_application_sweep_with, trusted_first_manifest_payloads,
        validator_list_collection_blobs, validator_list_threshold_from_config,
    };
    use super::{ApplicationSweepActions, run_application_sweep};
    use crate::state::manifest::{
        MAX_UNTRUSTED_MANIFESTS, ManifestDisposition, ManifestLimits, ManifestRateLimitCapPolicy,
    };
    use crate::{ApplicationRoot, ValidatorListBroadcastBlob, ValidatorListCollectionForBroadcast};
    use basics::base_uint::Uint256;
    use basics::basic_config::BasicConfig;
    use basics::blob::Blob;
    use basics::hardened_hash::HardenedHashBuilder;
    use basics::memory::malloc_trim::MallocTrimReport;
    use basics::tagged_cache::{ManualClock, MonotonicClock, TaggedCache};
    use ledger::FetchPackCache;
    use nodestore::{DummyScheduler, ManagerImp, NullJournal, Scheduler};
    use shamap::family::FullBelowCacheImpl;
    use shamap::tree_node_cache::TreeNodeCache;
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::fs;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;
    use tempfile::TempDir;
    use xrpl_core::HashRouter;

    #[test]
    fn allocator_trim_runs_at_the_application_sweep_boundary() {
        let mut tags = Vec::new();
        let report = trim_after_application_sweep_with(|tag| {
            tags.push(tag.to_owned());
            MallocTrimReport {
                supported: true,
                trim_result: 1,
                rss_before_kb: 100,
                rss_after_kb: 90,
                duration_us: 7,
                minflt_delta: 2,
                majflt_delta: 0,
            }
        });
        assert_eq!(tags, vec![APPLICATION_SWEEP_MALLOC_TRIM_TAG]);
        assert!(report.supported);
        assert_eq!(report.delta_kb(), -10);
    }

    struct DeterministicApplicationSweep {
        actions: RefCell<Vec<&'static str>>,
    }

    impl ApplicationSweepActions for DeterministicApplicationSweep {
        fn sweep_inbound_ledgers(&self) {
            self.actions.borrow_mut().push("inbound_ledgers");
        }

        fn sweep_node_family(&self) {
            self.actions.borrow_mut().push("node_family");
        }

        fn sweep_ledger_master(&self) {
            self.actions.borrow_mut().push("ledger_master");
        }

        fn sweep_transaction_master(&self) {
            self.actions.borrow_mut().push("transaction_master");
        }

        fn expire_validations(&self) {
            self.actions.borrow_mut().push("validations");
        }

        fn sweep_cached_sles(&self) {
            self.actions.borrow_mut().push("cached_sles");
        }

        fn trim_allocator(&self) {
            self.actions.borrow_mut().push("allocator_trim");
        }
    }

    #[test]
    fn configured_application_sweep_expires_temp_node_cache_before_allocator_trim() {
        let clock = Arc::new(ManualClock::new(0));
        let cache = TaggedCache::<Uint256, Blob, _>::new(
            "NodeCache",
            1,
            time::Duration::seconds(1),
            Arc::clone(&clock),
        );
        let hash = Uint256::from_u64(1);
        let sweep = DeterministicApplicationSweep {
            actions: RefCell::new(Vec::new()),
        };

        assert!(!cache.insert(hash, vec![0xCA, 0xFE]));
        assert_eq!(cache.get_cache_size(), 1);

        clock.advance_seconds(1);
        run_application_sweep(&cache, &sweep);

        assert_eq!(cache.get_cache_size(), 0);
        assert_eq!(cache.get_track_size(), 0);
        assert_eq!(cache.retrieve(&hash), None);
        assert_eq!(
            *sweep.actions.borrow(),
            [
                "inbound_ledgers",
                "node_family",
                "ledger_master",
                "transaction_master",
                "validations",
                "cached_sles",
                "allocator_trim",
            ]
        );
    }

    /// rippled 3.5.0 0c90967606 `loadLedgerFromFile`: `close_time_resolution`
    /// must be one of {10, 20, 30, 60, 90, 120}.
    #[test]
    fn bootstrap_ledger_file_rejects_an_invalid_close_time_resolution() {
        let dir = TempDir::new().expect("tempdir");
        for (resolution, valid) in [
            (10, true),
            (120, true),
            (15, false),
            (0, false),
            (286, false),
        ] {
            let path = dir.path().join(format!("ledger-{resolution}.json"));
            fs::write(
                &path,
                format!(r#"{{"ledger_index": 1, "close_time_resolution": {resolution}, "accountState": []}}"#),
            )
            .expect("ledger fixture");
            let loaded = load_bootstrap_ledger_from_file(path.to_str().expect("UTF-8 path"));
            if valid {
                if let Err(error) = &loaded {
                    assert!(!error.contains("close_time_resolution"), "{error}");
                }
            } else {
                assert_eq!(
                    loaded.err(),
                    Some(format!(
                        "Ledger file has an invalid close_time_resolution: {resolution}"
                    ))
                );
            }
        }
    }

    #[test]
    fn bootstrap_ledger_file_rejects_unknown_sle_type_without_unwinding() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("invalid-ledger.json");
        fs::write(
            &path,
            r#"{
                "ledger_index": 1,
                "accountState": [{
                    "index": "0000000000000000000000000000000000000000000000000000000000000000",
                    "blob": "11FFFF"
                }]
            }"#,
        )
        .expect("invalid ledger fixture");

        let loaded = std::panic::catch_unwind(|| {
            load_bootstrap_ledger_from_file(path.to_str().expect("UTF-8 temporary path"))
        });

        assert!(
            loaded.is_ok(),
            "invalid ledger input must not unwind bootstrap"
        );
        assert!(
            loaded
                .expect("caught bootstrap loader")
                .expect_err("unknown LedgerEntryType must be rejected")
                .contains("invalid ledger entry blob"),
            "the bootstrap error must identify the rejected blob"
        );
    }

    #[test]
    fn generic_object_reply_wakes_only_an_installed_coordinator_after_cache_progress() {
        assert!(should_schedule_coordinator_fetch_pack_wake(1, true));
        assert!(should_schedule_coordinator_fetch_pack_wake(8, true));
        assert!(
            !should_schedule_coordinator_fetch_pack_wake(0, true),
            "an empty reply must not manufacture a coordinator plan advance"
        );
        assert!(
            !should_schedule_coordinator_fetch_pack_wake(1, false),
            "legacy acquisition retains its existing fetch-pack wake path"
        );
    }

    #[test]
    fn relayed_transaction_admission_matches_rippled_handle_transaction() {
        use super::{RelayedTransactionAdmission as A, classify_relayed_transaction as c};
        let fresh = Duration::from_secs(5);
        let four_min = Duration::from_secs(240);
        assert_eq!(c(true, fresh, 0, 250), A::NeedNetworkLedger);
        // `getValidatedLedgerAge() > 4min`: exactly four minutes still admits.
        assert_eq!(c(false, four_min, 0, 250), A::Schedule);
        assert_eq!(c(false, four_min + Duration::from_secs(1), 0, 250), A::NotSynchronized);
        // Never validated (two weeks) is a cold sync: drop, never re-relay.
        assert_eq!(c(false, Duration::from_secs(14 * 24 * 3600), 0, 250), A::NotSynchronized);
        // `getJobCount(jtTRANSACTION) > maxTransactions`.
        assert_eq!(c(false, fresh, 250, 250), A::Schedule);
        assert_eq!(c(false, fresh, 251, 250), A::QueueFull);
    }

    #[test]
    fn max_transactions_config_is_clamped_like_rippled() {
        let parse = |value: Option<&str>| {
            let mut config = basics::basic_config::BasicConfig::new();
            if let Some(value) = value {
                config.section_mut("max_transactions").append(value);
            }
            super::config_max_transactions(&config)
        };
        assert_eq!(parse(None), Ok(250));
        assert_eq!(parse(Some("500")), Ok(500));
        assert_eq!(parse(Some("5")), Ok(100));
        assert_eq!(parse(Some("-3")), Ok(100));
        assert_eq!(parse(Some("5000")), Ok(1000));
        assert!(parse(Some("many")).is_err());
    }

    #[test]
    fn relayed_transaction_ingress_suppresses_duplicates_and_skips_source_peer() {
        let hash_router = HashRouter::default();
        let tx_id = Uint256::from_u64(0xC0FFEE);
        let source_peer = 41;

        assert!(should_schedule_relayed_transaction(
            &hash_router,
            tx_id,
            source_peer,
        ));
        assert!(
            !should_schedule_relayed_transaction(&hash_router, tx_id, 42),
            "the ten-second HashRouter interval suppresses duplicate relay work"
        );
        assert_eq!(
            hash_router.should_relay(tx_id),
            Some(BTreeSet::from([source_peer, 42])),
            "all inbound sources, including suppressed duplicates, are withheld from re-relay"
        );
    }

    #[test]
    fn fresh_genesis_honors_pulsar_named_features() {
        let config = parse_basic_config_text("[features]\nDID\nCredentials\nunknown_feature\n")
            .expect("Pulsar-style feature config parses");
        let amendments = amendments_from_config(&config, StartUpType::Fresh);

        assert_eq!(amendments.len(), 2);
        assert!(amendments.contains(&protocol::feature_id("DID")));
        assert!(amendments.contains(&protocol::feature_id("Credentials")));
        let genesis = ledger::Ledger::create_genesis(
            false,
            &ledger::LedgerConfig {
                features: protocol::FeatureSet::new(amendments.clone()),
                ..ledger::LedgerConfig::default()
            },
            amendments,
        )
        .expect("Fresh genesis should build");
        assert!(genesis.rules().enabled(&protocol::feature_id("DID")));
        assert!(
            genesis
                .rules()
                .enabled(&protocol::feature_id("Credentials"))
        );
        assert!(
            amendments_from_config(&config, StartUpType::Normal).is_empty(),
            "only Fresh genesis applies configured amendment desires"
        );
    }

    #[test]
    fn network_bootstrap_uses_named_presets_without_genesis_amendments() {
        let config = parse_basic_config_text("[features]\nPriceOracle\n")
            .expect("rippled-style named feature preset parses");
        let presets = configured_feature_ids(&config);
        let amendments = amendments_from_config(&config, StartUpType::Network);

        assert_eq!(presets, vec![protocol::feature_id("PriceOracle")]);
        assert!(
            amendments.is_empty(),
            "Network genesis must not synthesize an Amendments SLE from presets"
        );

        let genesis = ledger::Ledger::create_genesis(
            false,
            &ledger::LedgerConfig {
                features: protocol::FeatureSet::new(presets),
                ..ledger::LedgerConfig::default()
            },
            amendments,
        )
        .expect("Network genesis should build");
        assert!(
            genesis
                .rules()
                .enabled(&protocol::feature_id("PriceOracle"))
        );
        assert!(
            genesis
                .read(protocol::amendments_keylet())
                .expect("genesis amendments read should succeed")
                .is_none(),
            "rippled Network startup leaves the genesis Amendments SLE absent"
        );
        assert!(amendments_from_config(&config, StartUpType::Normal).is_empty());
    }

    #[test]
    fn sweep_interval_matches_rippled_default_and_explicit_override_rules() {
        let unset = parse_basic_config_text("[node_size]\nmedium\n").expect("config parses");
        assert_eq!(configured_sweep_interval(&unset, 60), Ok(60));

        let configured = parse_basic_config_text("[sweep_interval]\n120\n").expect("config parses");
        assert_eq!(configured_sweep_interval(&configured, 60), Ok(120));

        let too_small = parse_basic_config_text("[sweep_interval]\n9\n").expect("config parses");
        assert!(
            configured_sweep_interval(&too_small, 60)
                .expect_err("rippled rejects intervals below 10 seconds")
                .contains("between 10 and 600")
        );

        let malformed = parse_basic_config_text("[sweep_interval]\nnope\n").expect("config parses");
        assert!(
            configured_sweep_interval(&malformed, 60)
                .expect_err("non-numeric sweep interval is invalid")
                .contains("integer")
        );
    }

    #[test]
    fn validator_list_threshold_matches_config_source_validation() {
        let configured = parse_basic_config_text(
            "[validator_list_threshold]\n2\n[validator_list_keys]\na\nb\nc\n",
        )
        .expect("config parses");
        assert_eq!(
            validator_list_threshold_from_config(&configured, 3),
            Ok(Some(2))
        );

        let computed =
            parse_basic_config_text("[validator_list_threshold]\n0\n").expect("config parses");
        assert_eq!(validator_list_threshold_from_config(&computed, 0), Ok(None));

        let multiple =
            parse_basic_config_text("[validator_list_threshold]\n1\n2\n").expect("config parses");
        assert!(
            validator_list_threshold_from_config(&multiple, 2)
                .expect_err("multiple threshold values are invalid")
                .contains("single value")
        );

        let exceeds =
            parse_basic_config_text("[validator_list_threshold]\n3\n").expect("config parses");
        assert!(
            validator_list_threshold_from_config(&exceeds, 2)
                .expect_err("threshold may not exceed publisher keys")
                .contains("exceeds")
        );
    }

    #[test]
    fn manifest_limits_parse_defaults_independently_and_enforce_bounds() {
        let defaults = parse_basic_config_text("[overlay]\n").expect("config parses");
        assert_eq!(
            ManifestLimits::from_config(&defaults),
            Ok(ManifestLimits::default())
        );

        let configured = parse_basic_config_text(
            "[overlay]\nmax_untrusted_count = 50\nmax_trusted_count = 1000\n",
        )
        .expect("config parses");
        assert_eq!(
            ManifestLimits::from_config(&configured),
            Ok(ManifestLimits {
                max_untrusted_count: 50,
                max_trusted_count: 1000,
            })
        );

        for config in [
            "[overlay]\nmax_untrusted_count = 49\n",
            "[overlay]\nmax_trusted_count = 1001\n",
            "[overlay]\nmax_untrusted_count = invalid\n",
        ] {
            let config = parse_basic_config_text(config).expect("config parses");
            assert!(ManifestLimits::from_config(&config).is_err());
        }
    }

    #[test]
    fn startup_manifest_gossip_is_trusted_first_with_independent_bounded_suffix() {
        let entries = std::iter::once((true, vec![1]))
            .chain(std::iter::once((true, vec![2])))
            .chain(std::iter::once((true, vec![3])))
            .chain(
                (0..MAX_UNTRUSTED_MANIFESTS + 1)
                    .map(|n| (false, vec![u8::try_from(n % 255).expect("bounded byte")])),
            );
        let selected = trusted_first_manifest_payloads(entries, ManifestLimits::default());
        assert_eq!(selected.len(), MAX_UNTRUSTED_MANIFESTS + 3);
        assert_eq!(&selected[..3], &[vec![1], vec![2], vec![3]]);

        let entries = [(true, vec![1]), (true, vec![2]), (true, vec![3])]
            .into_iter()
            .chain([(false, vec![4]), (false, vec![5]), (false, vec![6])]);
        let selected = trusted_first_manifest_payloads(
            entries,
            ManifestLimits {
                max_untrusted_count: 2,
                max_trusted_count: 2,
            },
        );
        // rippled 54cfdda00b: trusted manifests are never capped; only the
        // untrusted suffix is bounded.
        assert_eq!(selected, vec![vec![1], vec![2], vec![3], vec![4], vec![5]]);
    }

    #[test]
    fn validator_list_v2_messages_are_recipient_filtered_size_bounded_and_chunk_hashed() {
        let blob = |sequence, fill| ValidatorListBroadcastBlob {
            sequence,
            blob: crate::ValidatorBlobInfo {
                blob: basics::base64::base64_encode(&vec![fill; 128]),
                signature: basics::str_hex::str_hex(&vec![fill; 72]),
                manifest: None,
            },
        };
        let collection = ValidatorListCollectionForBroadcast {
            publisher_key: protocol::PublicKey::from_bytes([2; 33]),
            max_sequence: 3,
            version: 2,
            manifest: basics::base64::base64_encode(&[0xAB; 16]),
            blobs: vec![blob(1, 1), blob(2, 2), blob(3, 3)],
        };
        let one_blob = ValidatorListCollectionForBroadcast {
            blobs: vec![collection.blobs[0].clone()],
            ..collection.clone()
        };
        let max_size = build_validator_list_collection_messages(&one_blob, 0, usize::MAX)
            .pop()
            .expect("single blob collection")
            .message
            .get_buffer_size();
        let messages = build_validator_list_collection_messages(&collection, 0, max_size);
        assert_eq!(messages.len(), 3);
        assert!(
            messages
                .iter()
                .all(|message| message.message.get_buffer_size() <= max_size)
        );
        assert_eq!(
            messages
                .iter()
                .map(|message| message.hash)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            3
        );

        let later_peer = build_validator_list_collection_messages(&collection, 1, max_size);
        assert_eq!(later_peer.len(), 2);
        let fills = later_peer
            .iter()
            .map(|message| match &message.message.protocol().payload {
                overlay::ProtocolPayload::ValidatorListCollection(collection) => {
                    collection.blobs[0].blob[0]
                }
                _ => panic!("expected validator list collection"),
            })
            .collect::<Vec<_>>();
        assert_eq!(fills, vec![2, 3]);
    }

    #[test]
    fn validator_list_collection_conversion_enforces_manifest_bounds() {
        let collection = overlay::TmValidatorListCollection {
            version: 2,
            manifest: vec![7; crate::validator::validator_list::MAX_MANIFEST_BYTES],
            blobs: vec![overlay::message::wire::ValidatorBlobInfo {
                manifest: Some(vec![
                    8;
                    crate::validator::validator_list::MAX_MANIFEST_BYTES
                ]),
                blob: vec![9],
                signature: vec![10],
            }],
        };
        let (manifest, version, blobs) =
            validator_list_collection_blobs(&collection).expect("bounded collection is accepted");
        assert_eq!(version, 2);
        assert_eq!(
            basics::base64::base64_decode(&manifest),
            collection.manifest
        );
        assert_eq!(blobs.len(), 1);
        assert_eq!(
            blobs[0]
                .manifest
                .as_ref()
                .map(|m| basics::base64::base64_decode(m)),
            collection.blobs[0].manifest
        );

        let oversized = overlay::TmValidatorListCollection {
            manifest: vec![0; crate::validator::validator_list::MAX_MANIFEST_BYTES + 1],
            ..collection
        };
        assert!(validator_list_collection_blobs(&oversized).is_none());
    }

    // rippled 3.5.0 a41c0679f2: a collection or blob manifest over
    // kMaxManifestBase64 is charged kFeeMalformedData before hashing.
    #[test]
    fn oversized_validator_list_manifests_are_detected_before_hashing() {
        let max = crate::validator::validator_list::MAX_MANIFEST_BASE64_BYTES;
        assert_eq!(max, 480);
        let ok = vec![0u8; max];
        let big = vec![0u8; max + 1];
        use super::validator_list_manifest_oversized;
        assert!(!validator_list_manifest_oversized(&ok, std::iter::empty()));
        assert!(validator_list_manifest_oversized(&big, std::iter::empty()));
        assert!(!validator_list_manifest_oversized(
            &ok,
            [ok.as_slice()].into_iter()
        ));
        assert!(validator_list_manifest_oversized(
            &ok,
            [ok.as_slice(), big.as_slice()].into_iter()
        ));
    }

    #[test]
    fn ledger_data_sequence_admission_matches_peerimp_rules() {
        assert!(ledger_data_sequence_is_admissible(
            3,
            0,
            Some(100),
            Duration::from_secs(1),
        ));
        assert!(!ledger_data_sequence_is_admissible(
            3,
            1,
            Some(100),
            Duration::from_secs(1),
        ));
        assert!(ledger_data_sequence_is_admissible(
            0,
            110,
            Some(100),
            Duration::from_secs(10),
        ));
        assert!(!ledger_data_sequence_is_admissible(
            0,
            111,
            Some(100),
            Duration::from_secs(10),
        ));
        assert!(ledger_data_sequence_is_admissible(
            0,
            50_000,
            Some(100),
            Duration::from_secs(11),
        ));
    }

    fn busy_test_peer(id: u32) -> Arc<overlay::PeerImp> {
        let secret = protocol::SecretKey::from_bytes([id as u8; 32]);
        let public =
            protocol::derive_public_key(protocol::KeyType::Secp256k1, &secret).expect("public key");
        overlay::PeerImp::new(
            id,
            std::net::SocketAddr::from(([127, 0, 0, 1], 6100 + id as u16)),
            public,
            format!("busy-peer-{id}"),
        )
    }

    fn ping_message(seq: u32) -> overlay::Message {
        overlay::Message::new(
            overlay::ProtocolMessage::new(overlay::ProtocolPayload::Ping(overlay::TmPing {
                r#type: 0,
                seq: Some(seq),
                ping_time: None,
                net_time: None,
            })),
            None,
        )
    }

    /// Queues `DROP_SEND_QUEUE` small messages: busy by count, not by bytes.
    fn fill_send_queue_by_count(peer: &overlay::PeerImp) {
        use overlay::Peer;
        for seq in 0..overlay::DROP_SEND_QUEUE as u32 {
            peer.send(ping_message(seq));
        }
        assert!(peer.is_send_queue_busy());
        assert!(!peer.is_send_queue_over_bytes());
    }

    /// Queues one message of `DROP_SEND_QUEUE_BYTES`: busy by bytes.
    fn fill_send_queue_by_bytes(peer: &overlay::PeerImp) {
        use overlay::Peer;
        peer.send(overlay::Message::new(
            overlay::ProtocolMessage::new(overlay::ProtocolPayload::LedgerData(
                overlay::TmLedgerData {
                    ledger_hash: vec![1; 32],
                    ledger_seq: 1,
                    r#type: 2,
                    nodes: vec![overlay::message::wire::TmLedgerNode {
                        nodedata: vec![0; overlay::tuning::DROP_SEND_QUEUE_BYTES],
                        nodeid: Some(vec![0; 33]),
                        reference: None,
                    }],
                    request_cookie: None,
                    error: None,
                },
            )),
            None,
        ));
        assert!(peer.is_send_queue_over_bytes());
    }

    /// rippled d160d1f9cb `processLedgerRequest`: a request is refused while
    /// the queue is busy, by messages or bytes; a candidate set only by bytes.
    #[test]
    fn get_ledger_send_queue_gate_rejects_all_normal_requests_at_drop_limit() {
        let idle = busy_test_peer(60);
        for itype in 0..=3 {
            assert!(get_ledger_send_queue_is_admissible(itype, idle.as_ref()));
        }

        let by_count = busy_test_peer(61);
        fill_send_queue_by_count(&by_count);
        for itype in 0..=2 {
            // Relayed normal requests use the same overload gate; only their
            // resource charge is cookie-exempt.
            assert!(!get_ledger_send_queue_is_admissible(
                itype,
                by_count.as_ref()
            ));
        }
        assert!(get_ledger_send_queue_is_admissible(3, by_count.as_ref()));

        let by_bytes = busy_test_peer(62);
        fill_send_queue_by_bytes(&by_bytes);
        for itype in 0..=3 {
            assert!(!get_ledger_send_queue_is_admissible(
                itype,
                by_bytes.as_ref()
            ));
        }
    }

    /// rippled d160d1f9cb: a ledger replay request is charged on receipt and
    /// refused, with no reply and no further charge, while the queue is busy.
    /// Without ledger replay negotiated it is malformed. An error reply is
    /// charged and not sent.
    #[test]
    fn ledger_replay_requests_are_charged_then_refused_while_busy() {
        use overlay::ProtocolFeature;

        let disabled = busy_test_peer(63);
        assert!(!admit_ledger_replay_request(
            disabled.as_ref(),
            LedgerReplayRequest::ProofPath
        ));
        let charges = disabled.charges();
        assert_eq!(charges.len(), 1);
        assert_eq!(charges[0].0, *resource::FEE_MALFORMED_REQUEST);
        assert_eq!(charges[0].1, "proof_path_request disabled");

        let idle = busy_test_peer(64);
        idle.set_feature(ProtocolFeature::LedgerReplay, true);
        assert!(admit_ledger_replay_request(
            idle.as_ref(),
            LedgerReplayRequest::ReplayDelta
        ));
        assert!(ledger_replay_job_may_serve(
            idle.as_ref(),
            LedgerReplayRequest::ReplayDelta
        ));
        assert_eq!(idle.charges().len(), 1);
        assert_eq!(idle.charges()[0].0, *resource::FEE_MODERATE_BURDEN_PEER);

        let busy = busy_test_peer(65);
        busy.set_feature(ProtocolFeature::LedgerReplay, true);
        fill_send_queue_by_count(&busy);
        let queued = busy.queued_messages().len();
        for request in [
            LedgerReplayRequest::ProofPath,
            LedgerReplayRequest::ReplayDelta,
        ] {
            assert!(!admit_ledger_replay_request(busy.as_ref(), request));
            assert!(!ledger_replay_job_may_serve(busy.as_ref(), request));
        }
        let charges = busy.charges();
        assert_eq!(charges.len(), 2, "only the receipt charge: {charges:?}");
        assert!(
            charges
                .iter()
                .all(|(fee, _)| *fee == *resource::FEE_MODERATE_BURDEN_PEER)
        );
        assert_eq!(busy.queued_messages().len(), queued);

        let errors = busy_test_peer(66);
        finish_ledger_replay_request(
            errors.as_ref(),
            LedgerReplayRequest::ProofPath,
            Some(3),
            || unreachable!("an error reply is not sent"),
        );
        finish_ledger_replay_request(
            errors.as_ref(),
            LedgerReplayRequest::ReplayDelta,
            Some(1),
            || unreachable!("an error reply is not sent"),
        );
        let charges = errors.charges();
        assert_eq!(charges[0].0, *resource::FEE_MALFORMED_REQUEST);
        assert_eq!(charges[0].1, "proof_path_request");
        assert_eq!(charges[1].0, *resource::FEE_REQUEST_NO_REPLY);
        assert_eq!(charges[1].1, "replay_delta_request");
        assert!(errors.queued_messages().is_empty());
        finish_ledger_replay_request(
            errors.as_ref(),
            LedgerReplayRequest::ProofPath,
            None,
            || ping_message(1),
        );
        assert_eq!(errors.queued_messages().len(), 1);
    }

    /// rippled d160d1f9cb, b44db94fed: a relayed TMLedgerData reply is dropped
    /// if the requester is busy for its type (bytes only for a candidate set)
    /// or if `sendRelayed` refuses it. Neither charges the requester.
    #[test]
    fn relayed_ledger_data_is_dropped_while_the_requester_is_busy() {
        use overlay::Peer;
        let hash = Uint256::from_array([0x78; 32]);
        let reply = |itype: i32| overlay::TmLedgerData {
            ledger_hash: hash.data().to_vec(),
            ledger_seq: if itype == 3 { 0 } else { 5 },
            r#type: itype,
            nodes: vec![overlay::message::wire::TmLedgerNode {
                nodedata: vec![1; 64],
                nodeid: Some(vec![0; 33]),
                reference: None,
            }],
            request_cookie: Some(72),
            error: None,
        };
        let relay =
            |sender: &Arc<overlay::PeerImp>, requester: &Arc<overlay::PeerImp>, itype: i32| {
                let requests = sender.requests().expect("tracks requests");
                assert!(requests.add_relayed_request(
                    (requester.id(), hash, itype),
                    &overlay::peer_requests::compute_relayed_request_fee(1)
                ));
                let find = |id: u32| -> Option<Arc<dyn overlay::Peer>> {
                    if id == sender.id() {
                        Some(sender.clone())
                    } else if id == requester.id() {
                        Some(requester.clone())
                    } else {
                        None
                    }
                };
                let mut message = reply(itype);
                message.request_cookie = Some(requester.id());
                super::relay_ledger_data_reply(find, sender.id(), requester.id(), message);
            };

        // Busy by count: state data is dropped, a candidate set passed on.
        let sender = busy_test_peer(70);
        let requester = busy_test_peer(72);
        fill_send_queue_by_count(&requester);
        let queued = requester.queued_messages().len();
        relay(&sender, &requester, 2);
        assert_eq!(requester.queued_messages().len(), queued);
        relay(&sender, &requester, 3);
        assert_eq!(requester.queued_messages().len(), queued + 1);
        assert!(requester.charges().is_empty(), "small replies are free");
        assert!(sender.charges().is_empty(), "both replies were awaited");

        // Busy by bytes: a candidate set is dropped too.
        let sender = busy_test_peer(73);
        let requester = busy_test_peer(74);
        fill_send_queue_by_bytes(&requester);
        let queued = requester.queued_messages().len();
        relay(&sender, &requester, 3);
        relay(&sender, &requester, 1);
        assert_eq!(requester.queued_messages().len(), queued);
        assert!(requester.charges().is_empty());
        assert!(!requester.disconnect_requested());
    }

    /// rippled b44db94fed: a relayed reply over `kMaxRelayedReplyBytes` is not
    /// passed on; its requester is charged as for a full-size reply and its
    /// sender is not charged.
    #[test]
    fn an_oversized_relayed_reply_is_dropped_and_its_requester_charged() {
        use overlay::Peer;
        use overlay::peer_requests::{
            MAX_RELAYED_REPLY_BYTES, SOFT_MAX_REPLY_BYTES, compute_reply_bytes_fee,
        };
        assert_eq!(MAX_RELAYED_REPLY_BYTES, 10 * 1024 * 1024);
        let sender = busy_test_peer(75);
        let requester = busy_test_peer(76);
        let hash = Uint256::from_array([0x79; 32]);
        let requests = sender.requests().expect("tracks requests");
        assert!(requests.add_relayed_request(
            (76, hash, 2),
            &overlay::peer_requests::compute_relayed_request_fee(1)
        ));
        let message = overlay::TmLedgerData {
            ledger_hash: hash.data().to_vec(),
            ledger_seq: 5,
            r#type: 2,
            nodes: vec![overlay::message::wire::TmLedgerNode {
                nodedata: vec![1; MAX_RELAYED_REPLY_BYTES],
                nodeid: Some(vec![0; 33]),
                reference: None,
            }],
            request_cookie: Some(76),
            error: None,
        };
        let find = |id: u32| -> Option<Arc<dyn overlay::Peer>> {
            match id {
                75 => Some(sender.clone()),
                76 => Some(requester.clone()),
                _ => None,
            }
        };
        super::relay_ledger_data_reply(find, 75, 76, message);
        assert!(requester.queued_messages().is_empty());
        let charges = requester.charges();
        assert_eq!(charges.len(), 1);
        assert_eq!(charges[0].0, compute_reply_bytes_fee(SOFT_MAX_REPLY_BYTES));
        assert_eq!(charges[0].1, "TMLedgerData: oversized relayed reply");
        assert!(sender.charges().is_empty());
    }

    #[test]
    fn manifest_gossip_processes_trusted_after_untrusted_cap_and_relays_only_accepts() {
        let mut untrusted_processed = 0;
        for _ in 0..MAX_UNTRUSTED_MANIFESTS {
            assert_eq!(
                manifest_rate_limit_policy(
                    false,
                    &mut untrusted_processed,
                    MAX_UNTRUSTED_MANIFESTS
                ),
                Some(ManifestRateLimitCapPolicy::Capped)
            );
        }
        assert_eq!(
            manifest_rate_limit_policy(false, &mut untrusted_processed, MAX_UNTRUSTED_MANIFESTS),
            None,
            "the 301st untrusted manifest must not consume work"
        );
        assert_eq!(
            manifest_rate_limit_policy(true, &mut untrusted_processed, MAX_UNTRUSTED_MANIFESTS),
            Some(ManifestRateLimitCapPolicy::Uncapped),
            "trusted manifests remain processable beyond the untrusted cap"
        );
        assert_eq!(untrusted_processed, MAX_UNTRUSTED_MANIFESTS);
        assert!(relay_accepted_manifest(ManifestDisposition::Accepted));
        assert!(
            !relay_accepted_manifest(ManifestDisposition::Stale),
            "stale cache entries must not be relayed"
        );
        assert!(!relay_accepted_manifest(
            ManifestDisposition::UntrustedCapacity,
        ));
        // rippled 3.5.0 (3d0dfea2bf): probation entries are held locally and
        // a throttled update is relayed later by the cache.
        assert!(!relay_accepted_manifest(
            ManifestDisposition::AcceptedProbation,
        ));
        assert!(!relay_accepted_manifest(
            ManifestDisposition::UntrustedThrottled,
        ));
    }

    /// rippled d160d1f9cb `isSendQueueBusy`: every TMGetObjectByHash query
    /// type, and each serving job, is refused at `kDropSendQueue` messages or
    /// `kDropSendQueueBytes` bytes.
    #[test]
    fn get_object_query_send_queue_gate_applies_to_every_query_type() {
        let idle = busy_test_peer(67);
        assert!(get_object_query_send_queue_is_admissible(idle.as_ref()));
        let by_count = busy_test_peer(68);
        fill_send_queue_by_count(&by_count);
        assert!(!get_object_query_send_queue_is_admissible(
            by_count.as_ref()
        ));
        let by_bytes = busy_test_peer(69);
        fill_send_queue_by_bytes(&by_bytes);
        assert!(!get_object_query_send_queue_is_admissible(
            by_bytes.as_ref()
        ));
    }

    #[test]
    fn transaction_object_requests_require_bounded_well_formed_hashes() {
        let valid = overlay::message::wire::TmIndexedObject {
            hash: Some(basics::base_uint::Uint256::from_u64(7).data().to_vec()),
            node_id: None,
            index: None,
            data: None,
            ledger_seq: None,
        };
        assert!(transaction_object_request_is_admissible(
            std::slice::from_ref(&valid)
        ));
        let malformed = overlay::message::wire::TmIndexedObject {
            hash: Some(vec![0; 31]),
            ..valid.clone()
        };
        assert!(!transaction_object_request_is_admissible(&[malformed]));
        let oversized = vec![valid; overlay::slot::MAX_TX_QUEUE_SIZE + 1];
        assert!(!transaction_object_request_is_admissible(&oversized));
    }

    #[test]
    fn requested_transaction_envelope_matches_peerimp_tmtransactions_fields() {
        let st_tx = Arc::new(protocol::STTx::new(protocol::TxType::PAYMENT, |_| {}));
        let mut transaction = crate::Transaction::new(Arc::clone(&st_tx));
        transaction.set_status(crate::TransStatus::INCLUDED);
        transaction.set_queued();

        let envelope = requested_transaction_envelope(&transaction);
        assert_eq!(envelope.raw_transaction, st_tx.get_serializer().data());
        assert_eq!(envelope.status, 2, "included transactions use tsCURRENT");
        assert_eq!(envelope.receive_timestamp, None, "rippled #8702 stopped sending it");
        assert_eq!(envelope.deferred, Some(true));

        transaction.set_status(crate::TransStatus::HELD);
        assert_eq!(requested_transaction_envelope(&transaction).status, 1);
    }

    #[test]
    fn endpoint_handout_is_per_peer_bounded_and_uses_unspecified_self_entry() {
        let recipient = "192.0.2.1:51235".parse().expect("socket address");
        let candidates = vec![
            recipient,
            "192.0.2.2:51235".parse().expect("socket address"),
            "192.0.2.2:51236".parse().expect("socket address"),
            "192.0.2.3:51235".parse().expect("socket address"),
        ];
        let handout = build_endpoint_handout(Some(51235), recipient, candidates, |_, _| true);
        assert_eq!(handout[0].endpoint, "[::]:51235");
        assert_eq!(handout[0].hops, 0);
        assert!(handout.iter().skip(1).all(|endpoint| endpoint.hops == 1));
        assert!(
            handout
                .iter()
                .all(|endpoint| endpoint.endpoint != "192.0.2.1:51235")
        );
        assert_eq!(handout.len(), 3, "the same endpoint IP is handed out once");
        assert!(handout.len() <= ENDPOINT_HANDOUT_LIMIT);
    }

    #[test]
    fn generic_get_object_admission_matches_peerimp_structural_gates() {
        assert_eq!(
            classify_generic_get_object_request(Some(&[7; 31]), 1),
            GenericGetObjectAdmission::MalformedLedgerHash,
        );
        assert_eq!(
            classify_generic_get_object_request(None, 12_289),
            GenericGetObjectAdmission::Oversized,
        );
        assert_eq!(
            classify_generic_get_object_request(
                Some(basics::base_uint::Uint256::from_u64(7).data()),
                1,
            ),
            GenericGetObjectAdmission::Accepted,
        );
    }

    #[test]
    fn candidate_ledger_data_node_count_matches_peerimp_invalid_data_gate() {
        assert!(!ledger_data_nodes_are_admissible(0));
        assert!(ledger_data_nodes_are_admissible(1));
        assert!(ledger_data_nodes_are_admissible(
            overlay::HARD_MAX_REPLY_NODES
        ));
        assert!(!ledger_data_nodes_are_admissible(
            overlay::HARD_MAX_REPLY_NODES + 1,
        ));
    }

    #[test]
    fn candidate_data_takes_a_job_only_while_acquiring_and_within_the_peer_limit() {
        // rippled e6137b4f8d: data for a set not being acquired never takes a
        // job; unrequested data stops at kMaxTxSetDataJobsPerPeer; a reply to
        // a request made of the peer always takes one.
        let limit = overlay::peer_requests::MAX_TX_SET_DATA_JOBS_PER_PEER;
        assert_eq!(limit, 4);
        assert!(!candidate_data_is_admissible(false, true, 0));
        assert!(candidate_data_is_admissible(true, false, limit - 1));
        assert!(!candidate_data_is_admissible(true, false, limit));
        assert!(candidate_data_is_admissible(true, true, limit + 10));
    }

    #[test]
    fn earliest_fetch_floor_applies_independently_of_selector() {
        assert!(!sequence_is_fetchable_at_floor(99, 100));
        assert!(sequence_is_fetchable_at_floor(100, 100));
        assert!(sequence_is_fetchable_at_floor(101, 100));
    }

    #[test]
    fn fetch_pack_admission_matches_peerimp_load_age_queue_and_hash_gates() {
        let valid = basics::base_uint::Uint256::from_u64(0x42);
        assert_eq!(
            classify_fetch_pack_request(false, Duration::from_secs(40), 10, Some(valid.data())),
            FetchPackAdmission::Accepted(valid),
        );
        assert_eq!(
            classify_fetch_pack_request(true, Duration::default(), 0, Some(valid.data())),
            FetchPackAdmission::Busy,
        );
        assert_eq!(
            classify_fetch_pack_request(false, Duration::from_secs(41), 0, Some(valid.data())),
            FetchPackAdmission::Busy,
        );
        assert_eq!(
            classify_fetch_pack_request(false, Duration::default(), 11, Some(valid.data())),
            FetchPackAdmission::Busy,
        );
        assert_eq!(
            classify_fetch_pack_request(false, Duration::default(), 0, Some(&[7; 31])),
            FetchPackAdmission::Malformed,
        );
        assert_eq!(
            classify_fetch_pack_request(false, Duration::default(), 0, None),
            FetchPackAdmission::Malformed,
        );
    }

    #[test]
    fn fetch_pack_missing_initial_predecessor_charges_no_reply() {
        let (fee, context) = fetch_pack_failure_charge(
            ledger::FetchPackBuildError::RequestedLedgerPredecessorMissing,
        )
        .expect("missing initial predecessor must charge rather than silently return");
        assert_eq!(fee.cost(), resource::FEE_REQUEST_NO_REPLY.cost());
        assert_eq!(context, "get_object ledger");
        assert!(fetch_pack_failure_charge(ledger::FetchPackBuildError::Stale).is_none());
        let (traversal_fee, traversal_context) =
            fetch_pack_failure_charge(ledger::FetchPackBuildError::Traversal)
                .expect("unresolved historical SHAMap traversal must not emit a partial pack");
        assert_eq!(traversal_fee.cost(), resource::FEE_REQUEST_NO_REPLY.cost());
        assert_eq!(traversal_context, "get_object ledger");
    }

    #[test]
    fn shutdown_watcher_exits_when_stop_is_already_requested() {
        let runtime = Arc::new(MainRuntime::new(
            ApplicationRoot::new(0).expect("root should build"),
        ));
        let stop_requested = Arc::new(AtomicBool::new(true));

        let handle = spawn_shutdown_watcher(runtime, stop_requested);
        handle.join().expect("watcher should exit cleanly");
    }

    #[test]
    fn b1_resource_charge_vectors_use_reference_fee_schedule() {
        assert_eq!(resource::FEE_INVALID_DATA.cost(), 400);
        assert_eq!(resource::FEE_USELESS_DATA.cost(), 150);
        assert_eq!(resource::FEE_MALFORMED_REQUEST.cost(), 200);
        assert_eq!(resource::FEE_MODERATE_BURDEN_PEER.cost(), 250);
    }

    #[test]
    fn bootstrap_ledger_data_router_maps_all_admission_dispositions_without_deferred_actor_route() {
        use crate::ledger::inbound_ledgers::{AcquireReason, InboundLedgers};

        /// Build the same real in-memory node store used by the inbound-ledger
        /// fixtures. `acquire` rejects creation without an attached store, so
        /// an admitted response can only reach actor routing through a real
        /// registry entry.
        fn test_node_store() -> (TempDir, crate::SHAMapStoreNodeStore) {
            let dir = TempDir::new().expect("tempdir");
            let mut config = BasicConfig::new();
            config.set_legacy("database_path", dir.path().join("sql").to_string_lossy());
            let node_db = config.section_mut("node_db");
            node_db.set("type", "Memory");
            node_db.set("path", dir.path().join("node").to_string_lossy());

            let bootstrap = crate::bootstrap_shamap_store(
                &config,
                false,
                128,
                1,
                8,
                64,
                2,
                &ManagerImp::new(),
                Arc::new(DummyScheduler) as Arc<dyn Scheduler>,
                Arc::new(NullJournal),
            )
            .expect("bootstrap");
            (dir, bootstrap.node_store)
        }

        fn registry() -> (TempDir, Arc<InboundLedgers>) {
            let (dir, node_store) = test_node_store();
            let (completed_tx, _completed_rx) = mpsc::sync_channel(1);
            let registry = Arc::new(InboundLedgers::new(
                Arc::new(TreeNodeCache::new(
                    "bootstrap-ledger-data-router-test",
                    8,
                    time::Duration::seconds(60),
                    MonotonicClock::default(),
                )),
                Arc::new(FullBelowCacheImpl::new(
                    1,
                    MonotonicClock::default(),
                    HardenedHashBuilder::default(),
                    8,
                )),
                Arc::new(FetchPackCache::new(
                    8,
                    time::Duration::seconds(60),
                    MonotonicClock::default(),
                )),
                completed_tx,
                Arc::new(AtomicBool::new(false)),
            ));
            registry.set_node_store(node_store);
            (dir, registry)
        }

        fn base_reply(hash: Uint256) -> overlay::TmLedgerData {
            overlay::TmLedgerData {
                ledger_hash: hash.data().to_vec(),
                ledger_seq: 1,
                r#type: 0,
                nodes: vec![overlay::message::wire::TmLedgerNode {
                    nodeid: None,
                    nodedata: vec![0],
                    reference: None,
                }],
                request_cookie: None,
                error: None,
            }
        }

        let (_admitted_dir, admitted) = registry();
        let admitted_hash = Uint256::from_array([0xA1; 32]);
        assert!(
            admitted
                .acquire(admitted_hash, 1, AcquireReason::Generic)
                .is_none()
        );
        let first_routing =
            route_bootstrap_ledger_data(&admitted, admitted_hash, 7, &base_reply(admitted_hash));
        assert_eq!(
            first_routing,
            LedgerDataIngressDisposition::Delivered,
            "LedgerDataAdmission::Admitted consumes exactly one lease into actor routing"
        );
        let admitted_lifecycle = admitted.lifecycle_snapshot();
        assert_eq!(admitted_lifecycle.route_attempts, 1);
        assert_eq!(admitted_lifecycle.route_accepted, 1);
        admitted.stop();

        let (_deferred_dir, deferred) = registry();
        let deferred_hash = Uint256::from_array([0xD2; 32]);
        assert!(
            deferred
                .acquire(deferred_hash, 1, AcquireReason::Generic)
                .is_none()
        );
        let reservation_packet =
            ledger::InboundLedgerPacket::new(ledger::InboundLedgerDataType::Base, Vec::new());
        let mut leases =
            Vec::with_capacity(crate::ledger::inbound_ledgers::ACQ_MAILBOX_PACKET_CAPACITY);
        for _ in 0..crate::ledger::inbound_ledgers::ACQ_MAILBOX_PACKET_CAPACITY {
            let crate::ledger::inbound_ledgers::LedgerDataAdmission::Admitted(lease) =
                deferred.reserve_response_admission(&deferred_hash, &reservation_packet)
            else {
                panic!("every mailbox reservation through the exact capacity must admit");
            };
            leases.push(lease);
        }
        assert_eq!(
            route_bootstrap_ledger_data(&deferred, deferred_hash, 8, &base_reply(deferred_hash)),
            LedgerDataIngressDisposition::Deferred,
            "LedgerDataAdmission::Deferred retains the frame in transport and does not route it"
        );
        let deferred_lifecycle = deferred.lifecycle_snapshot();
        assert_eq!(deferred_lifecycle.route_attempts, 0);
        assert_eq!(deferred_lifecycle.route_accepted, 0);
        drop(leases);
        deferred.stop();

        let (_unmatched_dir, unmatched) = registry();
        let unmatched_hash = Uint256::from_array([0xC3; 32]);
        assert_eq!(
            route_bootstrap_ledger_data(&unmatched, unmatched_hash, 9, &base_reply(unmatched_hash)),
            LedgerDataIngressDisposition::Delivered,
            "LedgerDataAdmission::Unmatched is discarded uncharged (rippled e91e17413d)"
        );
        assert_eq!(unmatched.lifecycle_snapshot().route_attempts, 0);
        unmatched.stop();

        let (_terminal_dir, terminal) = registry();
        let terminal_hash = Uint256::from_array([0xE4; 32]);
        assert!(
            terminal
                .acquire(terminal_hash, 1, AcquireReason::Generic)
                .is_none()
        );
        terminal.on_failed(terminal_hash);
        assert_eq!(
            route_bootstrap_ledger_data(&terminal, terminal_hash, 10, &base_reply(terminal_hash)),
            LedgerDataIngressDisposition::Delivered,
            "LedgerDataAdmission::Terminal does not defer or enqueue a failed acquisition reply"
        );
        let terminal_lifecycle = terminal.lifecycle_snapshot();
        assert_eq!(terminal_lifecycle.route_attempts, 0);
        assert_eq!(terminal_lifecycle.route_accepted, 0);
        terminal.stop();
    }
}
