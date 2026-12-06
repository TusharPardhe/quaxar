//! App-owned `BuildLedger` orchestration above the landed ledger and tx cores.
//!
//! This ports the deterministic control flow from
//! `xrpld/app/ledger/detail/the reference source`:
//! - parent-ledger follow construction,
//! - consensus `applyTransactions(...)` pass ordering,
//! - replay ordering over pre-sorted transactions,
//! - flag-ledger negative-UNL update,
//! - skip-list, flush, unshare, and accept finalization order.
//!
//! The current Rust substrate still does not expose the exact reference
//! `OpenView`/`StorageTree` owner types, so this module keeps those seams
//! explicit through a view trait plus flush/unshare callbacks while preserving
//! the build ordering literally.

use std::{collections::BTreeSet, fmt::Display, sync::Arc};

use basics::base_uint::Uint256;
use basics::str_hex::str_hex;
pub use ledger::LedgerReplay;
use ledger::{CanonicalTXSet, Ledger, OpenView, TxsRawView, XRP_LEDGER_EARLIEST_FEES};
use protocol::{
    JsonOptions, Keylet, LedgerEntryType, STTx, Serializer, StBase, Ter, fee_settings_keylet,
    is_tes_success, skip_keylet,
};
use rayon::prelude::*;
use shamap::{mutation::MutationError, traversal::TraversalError};
use tx::{ApplyFlags, ApplyResult, ApplyTransactionResult};

use crate::{LEDGER_RETRY_PASSES, LEDGER_TOTAL_PASSES};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CanonicalRetryDisposition {
    Applied,
    Failed,
    Retry,
}

pub(crate) fn canonical_retry_disposition(result: ApplyResult) -> CanonicalRetryDisposition {
    match tx::classify_apply_transaction_result(result) {
        ApplyTransactionResult::Success => CanonicalRetryDisposition::Applied,
        ApplyTransactionResult::Fail => CanonicalRetryDisposition::Failed,
        ApplyTransactionResult::Retry => CanonicalRetryDisposition::Retry,
    }
}

/// Returns the flags for one canonical BuildLedger application pass.
///
/// Keep this shared with the live `ApplicationRoot` close path: an assured
/// retry pass must carry `TapRETRY`, while the final pass must not, so an
/// otherwise retryable `tec` can claim its fee exactly as rippled does.
pub(crate) const fn canonical_retry_flags(certain_retry: bool) -> ApplyFlags {
    if certain_retry {
        ApplyFlags::RETRY
    } else {
        ApplyFlags::NONE
    }
}

/// Advances rippled's `applyTransactions` retry state after one pass.
/// Returns `false` when the caller must stop.
pub(crate) fn advance_canonical_retry_pass(
    changes: usize,
    pass: usize,
    certain_retry: &mut bool,
) -> bool {
    if changes == 0 && !*certain_retry {
        return false;
    }
    if changes == 0 || pass >= LEDGER_RETRY_PASSES {
        *certain_retry = false;
    }
    true
}

/// The exact retry/final-pass driver used by the bootstrap builder and its
/// dependency regression. The live consensus close loop has richer metadata
/// handling, but shares the classification, flags, and pass-state helpers
/// above. LedgerReplay deliberately does not use this path because verified
/// TransactionMd indexes already define its application order.
fn run_canonical_retry_passes<T>(
    mut pending: Vec<T>,
    mut apply: impl FnMut(&T, ApplyFlags) -> Option<CanonicalRetryDisposition>,
) -> Option<usize> {
    let mut certain_retry = true;
    let mut applied = 0usize;
    for pass in 0..LEDGER_TOTAL_PASSES {
        if pending.is_empty() {
            break;
        }
        let mut changes = 0usize;
        let pass_txs = std::mem::take(&mut pending);
        let flags = canonical_retry_flags(certain_retry);

        for item in pass_txs {
            match apply(&item, flags)? {
                CanonicalRetryDisposition::Applied => {
                    changes += 1;
                    applied += 1;
                }
                CanonicalRetryDisposition::Failed => {}
                CanonicalRetryDisposition::Retry => pending.push(item),
            }
        }

        if !advance_canonical_retry_pass(changes, pass, &mut certain_retry) {
            break;
        }
    }
    debug_assert!(pending.is_empty() || !certain_retry);
    Some(applied)
}

fn full_sync_debug_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("QUAXAR_FULL_SYNC_DEBUG")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

macro_rules! full_sync_debug {
    ($($arg:tt)*) => {
        if crate::bootstrap::build_ledger::full_sync_debug_enabled() {
            tracing::debug!(target: "full_sync", $($arg)*);
        }
    };
}

pub trait BuildLedgerJournal {
    fn debug(&self, message: &str);
    fn warn(&self, message: &str);
}

#[derive(Debug, Default)]
pub struct NullBuildLedgerJournal;

impl BuildLedgerJournal for NullBuildLedgerJournal {
    fn debug(&self, _message: &str) {}

    fn warn(&self, _message: &str) {}
}

pub trait BuildLedgerView {
    fn open(&self) -> bool;
    fn tx_count(&self) -> usize;
    fn apply_to_ledger(self, ledger: &mut Ledger) -> Result<(), BuildLedgerError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildLedgerFlushReport {
    pub account_state_nodes: usize,
    pub transaction_nodes: usize,
}

#[derive(Debug)]
pub enum BuildLedgerError {
    Mutation(MutationError),
    Traversal(TraversalError),
    Persist(String),
    View(String),
}

impl From<MutationError> for BuildLedgerError {
    fn from(value: MutationError) -> Self {
        Self::Mutation(value)
    }
}

impl From<TraversalError> for BuildLedgerError {
    fn from(value: TraversalError) -> Self {
        Self::Traversal(value)
    }
}

pub fn apply_transactions<V, J, ApplyE>(
    built: &Ledger,
    txns: &mut CanonicalTXSet,
    failed: &mut BTreeSet<Uint256>,
    view: &mut V,
    journal: &J,
    apply_transaction: &mut impl FnMut(
        &mut V,
        &Arc<STTx>,
        bool,
        ApplyFlags,
    ) -> Result<ApplyTransactionResult, ApplyE>,
) -> usize
where
    J: BuildLedgerJournal,
    ApplyE: Display,
{
    let mut certain_retry = true;
    let mut count = 0usize;

    for pass in 0..LEDGER_TOTAL_PASSES {
        let pass_label = if certain_retry {
            "Pass: "
        } else {
            "Final pass: "
        };
        journal.debug(&format!(
            "{pass_label}{pass} begins ({} transactions)",
            txns.len()
        ));

        let mut changes = 0usize;
        let pending = txns.drain_ordered();

        for tx in pending {
            let txid = tx.get_transaction_id();

            if pass == 0 {
                match built.try_tx_exists(txid) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => {
                        // BuildLedger.cpp wraps both txExists and
                        // applyTransaction in the same per-transaction try
                        // block. A traversal exception rejects this
                        // transaction; it must never be interpreted as
                        // "absent" and replayed.
                        journal.warn(&format!(
                            "Transaction {txid} throws during parent transaction lookup: {error:?}"
                        ));
                        failed.insert(txid);
                        continue;
                    }
                }
            }

            match apply_transaction(view, &tx, certain_retry, ApplyFlags::NONE) {
                Ok(ApplyTransactionResult::Success) => {
                    changes += 1;
                }
                Ok(ApplyTransactionResult::Fail) => {
                    failed.insert(txid);
                }
                Ok(ApplyTransactionResult::Retry) => {
                    txns.insert(tx);
                }
                Err(error) => {
                    journal.warn(&format!("Transaction {txid} throws: {error}"));
                    failed.insert(txid);
                }
            }
        }

        journal.debug(&format!("{pass_label}{pass} completed ({changes} changes)"));

        count += changes;

        if changes == 0 && !certain_retry {
            break;
        }

        if changes == 0 || pass >= LEDGER_RETRY_PASSES {
            certain_retry = false;
        }
    }

    assert!(
        txns.is_empty() || !certain_retry,
        "xrpl::applyTransactions : retry transactions"
    );
    count
}

pub fn build_ledger<V, J, CreateView, Apply, FlushState, FlushTx, Unshare>(
    parent: Arc<Ledger>,
    close_time: u32,
    close_time_correct: bool,
    close_resolution: u8,
    txns: &mut CanonicalTXSet,
    failed_txns: &mut BTreeSet<Uint256>,
    journal: &J,
    create_view: CreateView,
    mut apply_transaction: Apply,
    flush_state: FlushState,
    flush_tx: FlushTx,
    unshare: Unshare,
) -> Result<Arc<Ledger>, BuildLedgerError>
where
    V: BuildLedgerView,
    J: BuildLedgerJournal,
    CreateView: FnOnce(&Ledger) -> V,
    Apply: FnMut(&mut V, &Arc<STTx>, bool, ApplyFlags) -> Result<ApplyTransactionResult, String>,
    FlushState: FnMut(&mut Ledger) -> Result<usize, BuildLedgerError>,
    FlushTx: FnMut(&mut Ledger) -> Result<usize, BuildLedgerError>,
    Unshare: FnMut(&mut Ledger),
{
    journal.debug(&format!(
        "Report: Transaction Set = {}, close {}{}",
        txns.key(),
        close_time,
        if close_time_correct {
            ""
        } else {
            " (incorrect)"
        }
    ));

    build_ledger_impl(
        parent,
        close_time,
        close_time_correct,
        close_resolution,
        journal,
        create_view,
        flush_state,
        flush_tx,
        unshare,
        |view, built, ledger_journal| {
            ledger_journal.debug(&format!("Attempting to apply {} transactions", txns.len()));

            let applied = apply_transactions(
                built,
                txns,
                failed_txns,
                view,
                ledger_journal,
                &mut apply_transaction,
            );

            if !txns.is_empty() || !failed_txns.is_empty() {
                ledger_journal.debug(&format!(
                    "Applied {applied} transactions; {} failed and {} will be retried. Total transactions in ledger (including Inner Batch): {}",
                    failed_txns.len(),
                    txns.len(),
                    view.tx_count()
                ));
            } else {
                ledger_journal.debug(&format!(
                    "Applied {applied} transactions. Total transactions in ledger (including Inner Batch): {}",
                    view.tx_count()
                ));
            }
        },
    )
}

pub fn build_ledger_from_view<V, J, CreateView, FlushState, FlushTx, Unshare>(
    parent: Arc<Ledger>,
    close_time: u32,
    close_time_correct: bool,
    close_resolution: u8,
    journal: &J,
    create_view: CreateView,
    flush_state: FlushState,
    flush_tx: FlushTx,
    unshare: Unshare,
) -> Result<Arc<Ledger>, BuildLedgerError>
where
    V: BuildLedgerView,
    J: BuildLedgerJournal,
    CreateView: FnOnce(&Ledger) -> V,
    FlushState: FnMut(&mut Ledger) -> Result<usize, BuildLedgerError>,
    FlushTx: FnMut(&mut Ledger) -> Result<usize, BuildLedgerError>,
    Unshare: FnMut(&mut Ledger),
{
    build_ledger_impl(
        parent,
        close_time,
        close_time_correct,
        close_resolution,
        journal,
        create_view,
        flush_state,
        flush_tx,
        unshare,
        |_view, _built, _journal| {},
    )
}

pub fn build_ledger_replay<V, J, CreateView, Preflight, Apply, FlushState, FlushTx, Unshare>(
    replay_data: &LedgerReplay,
    apply_flags: ApplyFlags,
    journal: &J,
    create_view: CreateView,
    mut preflight_and_preclaim: Preflight,
    mut apply_transaction: Apply,
    flush_state: FlushState,
    flush_tx: FlushTx,
    unshare: Unshare,
) -> Result<Arc<Ledger>, BuildLedgerError>
where
    V: BuildLedgerView,
    J: BuildLedgerJournal,
    CreateView: FnOnce(&Ledger) -> V,
    Preflight: FnMut(&V, &Arc<STTx>, ApplyFlags) -> Ter,
    Apply: FnMut(&mut V, &Arc<STTx>, ApplyFlags),
    FlushState: FnMut(&mut Ledger) -> Result<usize, BuildLedgerError>,
    FlushTx: FnMut(&mut Ledger) -> Result<usize, BuildLedgerError>,
    Unshare: FnMut(&mut Ledger),
{
    let replay_ledger = replay_data.replay();
    journal.debug(&format!(
        "Report: Replay Ledger {}",
        replay_ledger.header().hash
    ));

    build_ledger_impl(
        Arc::clone(replay_data.parent()),
        replay_ledger.header().close_time,
        (replay_ledger.header().close_flags & ledger::SLCF_NO_CONSENSUS_TIME) == 0,
        replay_ledger.header().close_time_resolution,
        journal,
        create_view,
        flush_state,
        flush_tx,
        unshare,
        |view, _built, _ledger_journal| {
            for entry in replay_data.ordered_txs().values() {
                let tx = entry.transaction();
                // Replay may only enter the mutation callback after the same
                // semantic-preflight-plus-ledger-preclaim gate used by the
                // consensus and acquired-ledger builders.
                let admission = preflight_and_preclaim(view, tx, apply_flags);
                if is_tes_success(admission) || protocol::is_tec_claim(admission) {
                    apply_transaction(view, tx, apply_flags);
                }
            }
        },
    )
}

fn build_ledger_impl<V, J, CreateView, FlushState, FlushTx, Unshare, ApplyTxs>(
    parent: Arc<Ledger>,
    close_time: u32,
    close_time_correct: bool,
    close_resolution: u8,
    journal: &J,
    create_view: CreateView,
    mut flush_state: FlushState,
    mut flush_tx: FlushTx,
    mut unshare: Unshare,
    apply_txs: ApplyTxs,
) -> Result<Arc<Ledger>, BuildLedgerError>
where
    V: BuildLedgerView,
    J: BuildLedgerJournal,
    CreateView: FnOnce(&Ledger) -> V,
    FlushState: FnMut(&mut Ledger) -> Result<usize, BuildLedgerError>,
    FlushTx: FnMut(&mut Ledger) -> Result<usize, BuildLedgerError>,
    Unshare: FnMut(&mut Ledger),
    ApplyTxs: FnOnce(&mut V, &Ledger, &J),
{
    let mut built = Ledger::from_previous(&parent, close_time);

    if built.is_flag_ledger() {
        built.update_negative_unl()?;
    }

    let mut accum = create_view(&built);
    assert!(!accum.open(), "xrpl::buildLedgerImpl : valid ledger state");
    apply_txs(&mut accum, &built, journal);
    accum.apply_to_ledger(&mut built)?;

    built.update_skip_list()?;
    let flush_report = BuildLedgerFlushReport {
        account_state_nodes: flush_state(&mut built)?,
        transaction_nodes: flush_tx(&mut built)?,
    };
    journal.debug(&format!(
        "Flushed {} accounts and {} transaction nodes",
        flush_report.account_state_nodes, flush_report.transaction_nodes
    ));
    unshare(&mut built);

    assert!(
        built.header().seq < XRP_LEDGER_EARLIEST_FEES
            || built.read(fee_settings_keylet())?.is_some(),
        "xrpl::buildLedgerImpl : valid ledger fees"
    );
    built.set_accepted(close_time, close_resolution, close_time_correct);

    Ok(Arc::new(built))
}

/// Build a complete ledger locally from parent state + acquired TX map.
///
/// This matches reference consensus behavior: instead of acquiring the full state
/// tree from peers (25M nodes), we apply the transaction set to the parent
/// state to produce the new state locally. This guarantees a complete state
/// tree with no missing nodes.
///
/// Returns None if the resulting account_hash doesn't match the acquired
/// header (transactor produced different state — likely an unimplemented
/// transaction type).
///
/// Global counter: only log detailed state_map/sandbox mutations for first 2 builds
static BUILD_DETAIL_LOG_COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Check if detailed logging is enabled for this build
pub fn should_log_build_details() -> bool {
    BUILD_DETAIL_LOG_COUNT.load(std::sync::atomic::Ordering::Relaxed) < 2
}

/// Decode acquired transaction-map payloads into reference canonical apply order.
///
/// `CanonicalTXSet`, then applies from that canonical set. Applying raw SHAMap
/// leaf order can differ from reference when one account has multiple transactions.
pub fn decode_acquired_tx_set(
    tx_items: &[(Vec<u8>, basics::base_uint::Uint256)],
    salt: basics::base_uint::Uint256,
    node_type: shamap::tree_node::SHAMapNodeType,
) -> Vec<Arc<STTx>> {
    use protocol::SerialIter;
    use shamap::tree_node::SHAMapNodeType;

    let mut txns = CanonicalTXSet::new(salt);
    for (tx_data, _tx_id) in tx_items {
        // Matches reference TransactionMaster::fetchFromSHAMapItem exactly:
        // TransactionNm leaves (plain consensus TxSet) store the serialized
        // STTx directly with no outer VL-length wrapper. TransactionMd leaves
        // (a validated ledger's tx map, tx+metadata pairs) wrap the tx blob
        // in an outer VL-length field followed by the metadata blob.
        let sttx = match node_type {
            SHAMapNodeType::TransactionMd => {
                let mut outer = SerialIter::new(tx_data);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let tx_bytes = outer.get_vl();
                    let mut sit = SerialIter::new(&tx_bytes);
                    STTx::from_serial_iter(&mut sit)
                }));
                result.ok()
            }
            _ => {
                let mut sit = SerialIter::new(tx_data);
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    STTx::from_serial_iter(&mut sit)
                }))
                .ok()
            }
        };
        if let Some(sttx) = sttx {
            txns.insert(Arc::new(sttx));
        }
    }
    txns.drain_ordered()
}

/// Parallel canonical preflight validates the same semantic and signature
/// conditions as the sequential application path. It intentionally does not
/// treat raw signature validity as admission: Change pseudo-transactions have
/// no signature and all transaction families require typed semantic preflight.
fn parallel_preflight_precheck(
    txs: &[Arc<STTx>],
    rules: &protocol::Rules,
    node_network_id: u32,
) -> std::collections::HashSet<Uint256> {
    txs.par_iter()
        .filter_map(|tx| {
            (!protocol::is_tes_success(
                crate::state::application_root::transaction_preflight_ter_with_network_id(
                    tx,
                    rules,
                    node_network_id,
                ),
            ))
            .then(|| tx.get_transaction_id())
        })
        .collect()
}

fn replay_transactions_for_reconstruction(replay: &LedgerReplay) -> Vec<ledger::ReplayTransaction> {
    // LedgerReplayMsgHandler.cpp::processReplayDeltaResponse builds this map
    // from sfTransactionIndex, and BuildLedger.cpp iterates it directly.
    replay.ordered_txs().values().cloned().collect()
}

fn decode_acquired_transaction_metadata(
    tx_items: &[(Vec<u8>, basics::base_uint::Uint256)],
) -> Option<(
    Vec<Arc<STTx>>,
    std::collections::BTreeMap<basics::base_uint::Uint256, Arc<Serializer>>,
)> {
    let mut metadata = std::collections::BTreeMap::new();
    let mut ordered = std::collections::BTreeMap::new();
    for (payload, expected_id) in tx_items {
        let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut outer = protocol::SerialIter::new(payload);
            let tx_bytes = outer.get_vl();
            let metadata_bytes = outer.get_vl();
            let mut tx_serial = protocol::SerialIter::new(&tx_bytes);
            let tx = STTx::from_serial_iter(&mut tx_serial);
            let mut metadata_serial = protocol::SerialIter::new(&metadata_bytes);
            let metadata_object = protocol::STObject::from_serial_iter(
                &mut metadata_serial,
                protocol::get_field_by_symbol("sfMetadata"),
                0,
            );
            let transaction_index = protocol::get_field_by_symbol("sfTransactionIndex");
            if !metadata_object.is_field_present(transaction_index) {
                return None;
            }
            Some((
                tx.get_transaction_id(),
                tx,
                metadata_object.get_field_u32(transaction_index),
                metadata_bytes,
            ))
        }))
        .ok()??;
        let (transaction_id, transaction, transaction_index, metadata_bytes) = parsed;
        if transaction_id != *expected_id
            || metadata
                .insert(
                    transaction_id,
                    Arc::new(Serializer::from_bytes(metadata_bytes)),
                )
                .is_some()
            || ordered
                .insert(transaction_index, Arc::new(transaction))
                .is_some()
        {
            return None;
        }
    }
    Some((ordered.into_values().collect(), metadata))
}

pub fn build_ledger_from_replay_delta(
    replay: &LedgerReplay,
) -> Result<Arc<ledger::Ledger>, String> {
    build_ledger_from_replay_delta_with_network_id(replay, 0)
}

pub fn build_ledger_from_replay_delta_with_network_id(
    replay: &LedgerReplay,
    node_network_id: u32,
) -> Result<Arc<ledger::Ledger>, String> {
    // Do not send verified replay transactions through CanonicalTXSet:
    // dependent transactions require their TransactionMd ordering.
    let ordered = replay_transactions_for_reconstruction(replay);
    build_ledger_from_acquired_tx_with_order(
        replay.parent().as_ref(),
        replay.replay().header(),
        &[],
        Some(ordered),
        node_network_id,
    )
    .map(Arc::new)
    .ok_or_else(|| "replay ledger build did not match its verified header".to_owned())
}

pub fn build_ledger_from_acquired_tx(
    parent: &ledger::Ledger,
    acquired_header: protocol::LedgerHeader,
    tx_items: &[(Vec<u8>, basics::base_uint::Uint256)],
) -> Option<ledger::Ledger> {
    build_ledger_from_acquired_tx_with_order(parent, acquired_header, tx_items, None, 0)
}

fn build_ledger_from_acquired_tx_with_order(
    parent: &ledger::Ledger,
    acquired_header: protocol::LedgerHeader,
    tx_items: &[(Vec<u8>, basics::base_uint::Uint256)],
    replay_order: Option<Vec<ledger::ReplayTransaction>>,
    node_network_id: u32,
) -> Option<ledger::Ledger> {
    use crate::state::application_root::{
        apply_submit_transactor_shell_with_flags_batch_outcome_and_preclaim_and_network_id,
        commit_closed_transaction_metadata, queue_apply_preclaim_ter,
    };
    use std::sync::Arc;

    let build_num = BUILD_DETAIL_LOG_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _detail_log = build_num < 2; // Only log detailed mutations for first 2 builds

    // Create new ledger from parent with mutable state snapshot.
    let mut built = ledger::Ledger::from_previous(parent, acquired_header.close_time);

    full_sync_debug!(
        "[full_debug][build_start] seq={} parent_seq={} parent_hash={} parent_account_hash={} parent_tx_hash={} parent_drops={} parent_fetcher={} parent_writer={} parent_state_full={} parent_tx_full={} parent_fees_base={} parent_fees_reserve={} parent_fees_inc={} target_hash={} target_account_hash={} target_tx_hash={} target_drops={} tx_count={}",
        acquired_header.seq,
        parent.header().seq,
        parent.header().hash,
        parent.header().account_hash,
        parent.header().tx_hash,
        parent.header().drops,
        parent.has_node_fetcher(),
        parent.has_node_writer(),
        parent.state_map().is_full(),
        parent.tx_map().is_full(),
        parent.fees().base,
        parent.fees().reserve,
        parent.fees().increment,
        acquired_header.hash,
        acquired_header.account_hash,
        acquired_header.tx_hash,
        acquired_header.drops,
        tx_items.len()
    );

    // Override header fields from the acquired header.
    let mut header = built.header();
    header.close_time = acquired_header.close_time;
    header.parent_close_time = acquired_header.parent_close_time;
    header.close_time_resolution = acquired_header.close_time_resolution;
    header.close_flags = acquired_header.close_flags;
    header.tx_hash = acquired_header.tx_hash;
    built.set_ledger_info(header);

    // Acquisition builds use CanonicalTXSet ordering. Replay builds are
    // different: their verified TransactionMd metadata explicitly defines the
    // order (BuildLedger.cpp::buildLedger(LedgerReplay const&)).
    let (ordered_txs, transaction_metadata) = if let Some(replay_order) = replay_order {
        let mut transaction_metadata = std::collections::BTreeMap::new();
        let ordered_txs = replay_order
            .into_iter()
            .map(|entry| {
                transaction_metadata.insert(
                    entry.transaction().get_transaction_id(),
                    Arc::clone(entry.metadata()),
                );
                Arc::clone(entry.transaction())
            })
            .collect();
        (ordered_txs, transaction_metadata)
    } else {
        decode_acquired_transaction_metadata(tx_items)?
    };
    let tx_count = ordered_txs.len();

    // Parallel semantic + signature preflight: reject invalid transactions
    // before the sequential immutable preclaim and sandbox stages.
    let bad_preflights = parallel_preflight_precheck(&ordered_txs, built.rules(), node_network_id);
    if !bad_preflights.is_empty() {
        tracing::debug!(target: "ledger",
            "[build] parallel sig precheck rejected {} of {} txs in seq={}",
            bad_preflights.len(), tx_count, acquired_header.seq
        );
    }

    let mut tx_type_counts: std::collections::HashMap<String, u32> =
        std::collections::HashMap::new();

    // Note: fees are already destroyed via view.destroy_xrp() inside
    // apply_submit_transactor_shell, which reduces header.drops when
    // the sandbox is applied. No need to manually adjust drops here.

    // reference: updateNegativeUNL on flag ledgers (every 256 ledgers)
    if ledger::is_flag_ledger(acquired_header.seq) {
        tracing::debug!(target: "ledger",
            "[build] FLAG_LEDGER seq={} — calling update_negative_unl",
            acquired_header.seq
        );
        if let Err(error) = built.update_negative_unl() {
            tracing::error!(target: "ledger", ?error, seq = acquired_header.seq,
                "[build] negative-UNL commit failed; refusing to publish acquired ledger");
            return None;
        }
    }

    // Each tx gets a Sandbox wrapping a snapshot of the accumulator (cheap:
    // clones only the BTreeMap of SLE Arc pointers, not the SHAMap).
    // After all txs, accum.apply(&mut built) commits once to the SHAMap.
    // rippled 3.5.0 (aa479f18c8): read through a BuildReadView, so each
    // entry is parsed once per build ([ledger_build] max_cached_items).
    let mut accum = OpenView::new_closed(Arc::new(ledger::BuildReadView::for_build(Arc::new(
        built.clone(),
    ))));

    for (tx_index, sttx) in ordered_txs.iter().enumerate() {
        let txn_type = sttx.get_txn_type();
        let tx_id = sttx.get_transaction_id();

        // rippled's LedgerReplay applies inner Batch transactions only while
        // applying their outer Batch. TransactionMd contains separate leaves
        // for them, but replaying those leaves as standalone transactions
        // would execute or thread them twice.
        if sttx.get_flags() & protocol::INNER_BATCH_TRANSACTION_FLAG != 0 {
            continue;
        }

        match parent.try_tx_exists(tx_id) {
            Ok(true) => {
                tracing::debug!(target: "ledger",
                    "[build] SKIP parent-accepted replay tx_index={} txid={} seq={}",
                    tx_index, tx_id, acquired_header.seq
                );
                continue;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::error!(target: "ledger", ?error, seq = acquired_header.seq,
                    tx = %tx_id,
                    "[build] parent transaction lookup failed; refusing acquired ledger");
                return None;
            }
        }

        // Skip transactions with bad signatures (already rejected in parallel)
        if bad_preflights.contains(&tx_id) {
            tracing::debug!(target: "ledger",
                "[build] SKIP bad sig tx_index={} txid={} seq={}",
                tx_index, tx_id, acquired_header.seq
            );
            continue;
        }

        let tx_flags = sttx.get_flags();
        let tx_fee_drops = if sttx.is_field_present(protocol::get_field_by_symbol("sfFee")) {
            sttx.get_field_amount(protocol::get_field_by_symbol("sfFee"))
                .xrp()
                .drops()
        } else {
            0
        };

        let preclaim = queue_apply_preclaim_ter(
            &accum,
            sttx,
            acquired_header.seq,
            protocol::ApplyFlags::NONE,
        );
        if !protocol::is_tes_success(preclaim) && !protocol::is_tec_claim(preclaim) {
            tracing::debug!(target: "ledger",
                "[build] SKIP preclaim tx_index={}/{} type={} ter={:?}",
                tx_index, tx_count, txn_type, preclaim
            );
            continue;
        }

        // Sandbox wraps a snapshot of the accumulator — reads see all prior
        // tx changes via the accumulator's delta table, then fall through to
        // the original built ledger. No SHAMap clone needed.
        let mut tx_parent =
            ledger::ApplyViewImpl::new(Arc::new(accum.clone()), protocol::ApplyFlags::default());
        let mut view = ledger::FlowSandbox::new(&mut tx_parent);

        // Wrap individual tx application in catch_unwind for diagnostics
        let tx_type_name = format!("{:?}", txn_type);
        *tx_type_counts.entry(tx_type_name.clone()).or_insert(0) += 1;
        let tx_account = sttx.get_account_id(protocol::get_field_by_symbol("sfAccount"));
        full_sync_debug!(
            "[full_debug][tx_pre] seq={} tx_index={} tx_count={} txid={} type={} account={} flags=0x{:08x} fee_drops={} ledger_drops_before={}",
            acquired_header.seq,
            tx_index,
            tx_count,
            tx_id,
            tx_type_name,
            tx_account,
            tx_flags,
            tx_fee_drops,
            built.header().drops
        );
        let apply_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            apply_submit_transactor_shell_with_flags_batch_outcome_and_preclaim_and_network_id(
                &mut view,
                sttx,
                txn_type,
                protocol::ApplyFlags::NONE,
                preclaim,
                node_network_id,
            )
        }));

        match apply_result {
            Ok(mut outcome) if outcome.applied => {
                let ter = outcome.result;
                // === DEBUG: Log sandbox modifications before apply ===
                let mods = format!("{} changes", view.item_count());
                tracing::debug!(target: "ledger",
                    "[build] TX_PRE_APPLY seq={} tx={}/{} type={} ter={:?} txid={:02x}{:02x}{:02x}{:02x} account={:02x}{:02x}{:02x}{:02x} mods={}",
                    acquired_header.seq,
                    tx_index,
                    tx_count,
                    tx_type_name,
                    ter,
                    tx_id.data()[0],
                    tx_id.data()[1],
                    tx_id.data()[2],
                    tx_id.data()[3],
                    tx_account.data()[0],
                    tx_account.data()[1],
                    tx_account.data()[2],
                    tx_account.data()[3],
                    mods,
                );
                let rules = built.rules().clone();
                let Some(metadata) = transaction_metadata.get(&tx_id) else {
                    tracing::error!(target: "ledger", seq = acquired_header.seq,
                        tx = %tx_id,
                        "[build] verified transaction metadata missing; refusing acquired ledger");
                    return None;
                };
                let canonical_meta =
                    protocol::TxMeta::from_raw(tx_id, acquired_header.seq, metadata.data());
                let computed = match commit_closed_transaction_metadata(
                    view,
                    &mut outcome,
                    sttx,
                    txn_type,
                    protocol::ApplyFlags::NONE,
                    node_network_id,
                    acquired_header.seq,
                    canonical_meta.get_index(),
                    &rules,
                ) {
                    Ok(Some(computed)) => computed,
                    Ok(None) => {
                        tracing::error!(target: "ledger", seq = acquired_header.seq,
                            tx = %tx_id, result = ?outcome.result,
                            "[build] canonical transaction not applied after metadata bound; refusing acquired ledger");
                        return None;
                    }
                    Err(error) => {
                        tracing::error!(target: "ledger", ?error, seq = acquired_header.seq,
                            tx = %tx_id,
                            "[build] transaction metadata/state commit failed; refusing acquired ledger");
                        return None;
                    }
                };
                let ter = outcome.result;
                let computed_raw = computed.serialized;
                if computed_raw.data() != metadata.data() {
                    tracing::error!(target: "ledger", seq = acquired_header.seq, tx = %tx_id,
                        canonical_result = ?canonical_meta.get_result_ter(),
                        computed_result = ?ter,
                        "[build] reconstructed transaction metadata differs from canonical ledger");
                    return None;
                }
                if let Err(error) = tx_parent.into_table().apply(&mut accum) {
                    tracing::error!(target: "ledger", ?error, seq = acquired_header.seq,
                        tx = %tx_id,
                        "[build] transaction accumulator commit failed; refusing acquired ledger");
                    return None;
                }
                if let Err(error) = accum.raw_tx_insert(
                    tx_id,
                    Arc::new(Serializer::from_bytes(sttx.get_serializer().data())),
                    Some(Arc::clone(metadata)),
                ) {
                    tracing::error!(target: "ledger", ?error, seq = acquired_header.seq,
                        tx = %tx_id,
                        "[build] transaction-map commit failed; refusing acquired ledger");
                    return None;
                }
                for inner in outcome.applied_batch_inner_transactions {
                    let inner_tx_id = inner.transaction.get_transaction_id();
                    let Some(inner_canonical_raw) = transaction_metadata.get(&inner_tx_id) else {
                        tracing::error!(target: "ledger", seq = acquired_header.seq,
                            tx = %inner_tx_id, parent_batch = %tx_id,
                            "[build] canonical inner Batch metadata missing");
                        return None;
                    };
                    let inner_canonical_meta = protocol::TxMeta::from_raw(
                        inner_tx_id,
                        acquired_header.seq,
                        inner_canonical_raw.data(),
                    );
                    let mut inner_meta = inner.metadata;
                    let mut inner_computed_raw = Serializer::default();
                    inner_meta.add_raw(
                        &mut inner_computed_raw,
                        inner.result,
                        inner_canonical_meta.get_index(),
                    );
                    if inner_computed_raw.data() != inner_canonical_raw.data() {
                        tracing::error!(target: "ledger", seq = acquired_header.seq,
                            tx = %inner_tx_id, parent_batch = %tx_id,
                            "[build] reconstructed inner Batch metadata differs from canonical ledger");
                        return None;
                    }
                    if let Err(error) = accum.raw_tx_insert(
                        inner_tx_id,
                        Arc::new(Serializer::from_bytes(
                            inner.transaction.get_serializer().data(),
                        )),
                        Some(Arc::clone(inner_canonical_raw)),
                    ) {
                        tracing::error!(target: "ledger", ?error, seq = acquired_header.seq,
                            tx = %inner_tx_id, parent_batch = %tx_id,
                            "[build] inner Batch transaction-map commit failed; refusing acquired ledger");
                        return None;
                    }
                }

                // Log TX result (without computing state hash — that's destructive
                // because recompute_hashes_recursive calls update_hash_deep which
                // stores new hashes in child_hashes, corrupting the tree for
                // subsequent operations).
                full_sync_debug!(
                    "[full_debug][tx_post] seq={} tx_index={} txid={} type={} ter={:?} drops_after={} drops_delta={} mods={}",
                    acquired_header.seq,
                    tx_index,
                    tx_id,
                    tx_type_name,
                    ter,
                    built.header().drops,
                    built.header().drops as i128 - parent.header().drops as i128,
                    mods
                );

                if full_sync_debug_enabled() {
                    let mut hash_probe = built.clone();
                    hash_probe.set_immutable(true);
                    tracing::debug!(target: "ledger",
                        "[full_debug][tx_hash_probe] seq={} tx_index={} txid={} account_hash={} tx_hash={} ledger_hash={} drops={}",
                        acquired_header.seq,
                        tx_index,
                        tx_id,
                        hash_probe.header().account_hash,
                        hash_probe.header().tx_hash,
                        protocol::calculate_ledger_hash(&hash_probe.header()),
                        hash_probe.header().drops
                    );
                }
            }
            Ok(outcome) => {
                let ter = outcome.result;
                tracing::debug!(target: "ledger",
                    "[build] SKIP unapplied tx_index={}/{} type={} ter={:?}",
                    tx_index, tx_count, tx_type_name, ter
                );
            }
            Err(panic_info) => {
                let panic_msg = if let Some(s) = panic_info.downcast_ref::<String>() {
                    s.clone()
                } else if let Some(s) = panic_info.downcast_ref::<&str>() {
                    s.to_string()
                } else {
                    "unknown panic".to_string()
                };
                tracing::debug!(target: "ledger",
                    "[build] TX PANIC seq={} tx_index={}/{} type={} account={:02x}{:02x}{:02x}{:02x} panic={}",
                    acquired_header.seq,
                    tx_index,
                    tx_count,
                    tx_type_name,
                    tx_account.data()[0],
                    tx_account.data()[1],
                    tx_account.data()[2],
                    tx_account.data()[3],
                    panic_msg
                );
                full_sync_debug!(
                    "[full_debug][tx_panic] seq={} tx_index={} txid={} type={} account={} panic={}",
                    acquired_header.seq,
                    tx_index,
                    tx_id,
                    tx_type_name,
                    tx_account,
                    panic_msg
                );
                // Skip this tx — don't apply its changes
            }
        }
    }

    // Commit state and transaction-map changes together. A reconstructed
    // ledger with threaded SLE state but no TransactionMd leaves causes the
    // next candidate's parent txExists admission to miss accepted replays.
    if let Err(error) = accum.apply(&mut built) {
        tracing::error!(target: "ledger", ?error, seq = acquired_header.seq,
            "[build] accumulator commit failed; refusing to publish acquired ledger");
        return None;
    }

    // Update skip list (reference does this after applying all txs)
    if let Err(error) = built.update_skip_list() {
        tracing::error!(target: "ledger", ?error, seq = acquired_header.seq,
            "[build] skip-list commit failed; refusing to publish acquired ledger");
        return None;
    }

    // Must flush BEFORE set_immutable so state_map.hash() reflects all mutations.
    // apply_state_batch writes to mutable_state; flush_state_map_to_store
    // propagates mutable_state → state_map so finalize_immutable gets the right hash.
    built.flush_state_map_to_store();
    built.flush_tx_map_to_store();

    // Finalize: compute state hash (now reads from updated state_map)
    built.set_immutable(true);
    debug_dump_build_state_bytes(&built, acquired_header.seq);
    let drops_match = built.header().drops == acquired_header.drops;
    full_sync_debug!(
        "[full_debug][build_final] seq={} hash={} expected_hash={} account_hash={} expected_account_hash={} tx_hash={} expected_tx_hash={} drops={} expected_drops={} drops_match={}",
        acquired_header.seq,
        protocol::calculate_ledger_hash(&built.header()),
        acquired_header.hash,
        built.header().account_hash,
        acquired_header.account_hash,
        built.header().tx_hash,
        acquired_header.tx_hash,
        built.header().drops,
        acquired_header.drops,
        drops_match
    );

    // Verify account_hash matches what the network validated
    if built.header().account_hash != acquired_header.account_hash {
        tracing::debug!(target: "ledger",
            "[build] HASH MISMATCH seq={} tx_count={} expected_prefix={:02x}{:02x}{:02x}{:02x} got_prefix={:02x}{:02x}{:02x}{:02x}",
            acquired_header.seq,
            tx_count,
            acquired_header.account_hash.as_uint256().data()[0],
            acquired_header.account_hash.as_uint256().data()[1],
            acquired_header.account_hash.as_uint256().data()[2],
            acquired_header.account_hash.as_uint256().data()[3],
            built.header().account_hash.as_uint256().data()[0],
            built.header().account_hash.as_uint256().data()[1],
            built.header().account_hash.as_uint256().data()[2],
            built.header().account_hash.as_uint256().data()[3],
        );
        // Log tx type breakdown for diagnosis
        let mut types_vec: Vec<_> = tx_type_counts.iter().collect();
        types_vec.sort_by(|a, b| b.1.cmp(a.1));
        let types_str: String = types_vec
            .iter()
            .map(|(k, v)| format!("{}:{}", k, v))
            .collect::<Vec<_>>()
            .join(" ");
        tracing::debug!(target: "ledger", "[build] TX TYPES seq={} {}", acquired_header.seq, types_str);
        full_sync_debug!(
            "[full_debug][build_mismatch] seq={} reason=account_hash expected={} got={} tx_count={} drops={} expected_drops={} tx_types={}",
            acquired_header.seq,
            acquired_header.account_hash,
            built.header().account_hash,
            tx_count,
            built.header().drops,
            acquired_header.drops,
            types_str
        );
        // The next build uses this ledger as parent — it needs the state nodes
        // in the node store to read account/directory state via the fetcher.
        built.flush_state_map_to_store();
        built.flush_tx_map_to_store();
        return None;
    }

    // Verify full ledger hash
    let computed_hash = protocol::calculate_ledger_hash(&built.header());
    if computed_hash != acquired_header.hash {
        full_sync_debug!(
            "[full_debug][build_mismatch] seq={} reason=ledger_hash expected={} got={} account_hash={} tx_hash={}",
            acquired_header.seq,
            acquired_header.hash,
            computed_hash,
            built.header().account_hash,
            built.header().tx_hash
        );
        built.flush_state_map_to_store(); // flush even on full-hash mismatch
        built.flush_tx_map_to_store();
        return None;
    }

    // State already flushed before set_immutable above.
    // No additional flush needed here.

    Some(built)
}

fn debug_dump_build_state_bytes(built: &ledger::Ledger, seq: u32) {
    let Ok(target_seq) = std::env::var("XRPL_DEBUG_BUILD_SEQ") else {
        return;
    };
    if target_seq.parse::<u32>().ok() != Some(seq) {
        return;
    }

    let default_keys = if seq == 17_254_684 {
        format!(
            "AccountRoot:BD90E00001AB09941B2814A1F2B441C7661B889F39236B19EE12CCDA1EE8D03E,\
             AccountRoot:55FC1B596115716D5DC58F4B443E5CC4D0988C381B2E8F3225F34865493893F3,\
             RippleState:7200F873DB6454148CD4013BC32640AE6E8C14E893EA3396D6253768DE3A1434,\
             LedgerHashes:{}",
            skip_keylet().key
        )
    } else {
        String::new()
    };
    let keys = std::env::var("XRPL_DEBUG_BUILD_STATE_KEYS").unwrap_or(default_keys);
    for item in keys
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let Some((entry_type_name, key_hex)) = item.split_once(':') else {
            tracing::debug!(target: "ledger", "[state_diff] seq={} invalid_key_spec={}", seq, item);
            continue;
        };
        let Some(entry_type) = parse_debug_ledger_entry_type(entry_type_name) else {
            tracing::debug!(target: "ledger",
                "[state_diff] seq={} unsupported_entry_type={}",
                seq, entry_type_name
            );
            continue;
        };
        let Ok(key) = Uint256::from_hex(key_hex) else {
            tracing::debug!(target: "ledger", "[state_diff] seq={} invalid_key_hex={}", seq, key_hex);
            continue;
        };
        match built.read(Keylet::new(entry_type, key)) {
            Ok(Some(sle)) => {
                let mut serializer = Serializer::new(256);
                sle.add(&mut serializer);
                tracing::debug!(target: "ledger",
                    "[state_diff] seq={} type={:?} key={} hex={} json={:?}",
                    seq,
                    entry_type,
                    key,
                    str_hex(serializer.data()),
                    sle.json(JsonOptions::NONE)
                );
            }
            Ok(None) => tracing::debug!(target: "ledger",
                "[state_diff] seq={} type={:?} key={} missing=true",
                seq, entry_type, key
            ),
            Err(error) => tracing::debug!(target: "ledger",
                "[state_diff] seq={} type={:?} key={} error={:?}",
                seq, entry_type, key, error
            ),
        }
    }
}

fn parse_debug_ledger_entry_type(value: &str) -> Option<LedgerEntryType> {
    match value {
        "AccountRoot" => Some(LedgerEntryType::AccountRoot),
        "RippleState" => Some(LedgerEntryType::RippleState),
        "LedgerHashes" => Some(LedgerEntryType::LedgerHashes),
        "DirectoryNode" => Some(LedgerEntryType::DirectoryNode),
        "Offer" => Some(LedgerEntryType::Offer),
        "Ticket" => Some(LedgerEntryType::Ticket),
        _ => None,
    }
}

/// Build a ledger from consensus TX set — no hash verification.
/// This matches reference buildLedgerImpl: apply TXs to parent, compute hashes,
/// return the built ledger. The caller (consensus) accepts it as the new LCL.
pub fn build_ledger_from_consensus(
    parent: &ledger::Ledger,
    header: protocol::LedgerHeader,
    tx_items: &[(Vec<u8>, basics::base_uint::Uint256)],
    node_fetcher: Option<
        std::sync::Arc<
            dyn Fn(
                    basics::sha_map_hash::SHAMapHash,
                ) -> Option<
                    basics::memory::intrusive_pointer::SharedIntrusive<
                        shamap::nodes::tree_node::SHAMapTreeNode,
                    >,
                > + Send
                + Sync,
        >,
    >,
) -> Option<ledger::Ledger> {
    build_ledger_from_consensus_with_network_id(parent, header, tx_items, node_fetcher, 0)
}

pub fn build_ledger_from_consensus_with_network_id(
    parent: &ledger::Ledger,
    header: protocol::LedgerHeader,
    tx_items: &[(Vec<u8>, basics::base_uint::Uint256)],
    node_fetcher: Option<
        std::sync::Arc<
            dyn Fn(
                    basics::sha_map_hash::SHAMapHash,
                ) -> Option<
                    basics::memory::intrusive_pointer::SharedIntrusive<
                        shamap::nodes::tree_node::SHAMapTreeNode,
                    >,
                > + Send
                + Sync,
        >,
    >,
    node_network_id: u32,
) -> Option<ledger::Ledger> {
    use crate::state::application_root::{
        apply_submit_transactor_shell_with_flags_batch_outcome_and_preclaim_and_network_id,
        commit_closed_transaction_metadata, queue_apply_preclaim_ter,
    };
    use std::sync::Arc;

    let mut built = ledger::Ledger::from_previous(parent, header.close_time);
    // Ensure built ledger has node_fetcher for state map reads
    if !built.has_node_fetcher() {
        if let Some(fetcher) = node_fetcher {
            built.set_node_fetcher(fetcher);
        }
    }

    // Override header fields from consensus
    let mut h = built.header();
    h.close_time = header.close_time;
    h.parent_close_time = header.parent_close_time;
    h.close_time_resolution = header.close_time_resolution;
    h.close_flags = header.close_flags;
    built.set_ledger_info(h);

    // reference: updateNegativeUNL on flag ledgers
    if ledger::is_flag_ledger(header.seq)
        && let Err(error) = built.update_negative_unl()
    {
        tracing::error!(target: "consensus", ?error, seq = header.seq,
            "[build] negative-UNL commit failed; refusing consensus ledger");
        return None;
    }

    // Apply transactions using OpenView accumulator (reference buildLedgerImpl parity)
    // rippled 3.5.0 (aa479f18c8): read through a BuildReadView, so each
    // entry is parsed once per build ([ledger_build] max_cached_items).
    let mut accum = OpenView::new_closed(Arc::new(ledger::BuildReadView::for_build(Arc::new(
        built.clone(),
    ))));

    // The consensus TxSet stores plain TransactionNm leaves (no metadata yet).
    let ordered_txs = decode_acquired_tx_set(
        tx_items,
        *header.tx_hash.as_uint256(),
        shamap::tree_node::SHAMapNodeType::TransactionNm,
    );

    // Parallel semantic + signature preflight; this is not a raw-signature
    // admission shortcut.
    let bad_preflights = parallel_preflight_precheck(&ordered_txs, built.rules(), node_network_id);

    // BuildLedger.cpp::applyTransactions keeps the canonical set pending
    // across TapRetry passes.  A transaction encountered before the
    // transaction that satisfies its sequence/ticket dependency must not be
    // dropped permanently; it is retried after the accumulator changes, then
    // receives one final non-retry attempt where a tec result may claim its
    // fee.  LedgerReplay is intentionally different and remains the
    // TransactionMd-index ordered path above.
    let mut pending = Vec::with_capacity(ordered_txs.len());
    for sttx in ordered_txs {
        let tx_id = sttx.get_transaction_id();

        // `BuildLedger.cpp::applyTransactions` removes a transaction already
        // accepted by the captured parent on its first pass. This must use the
        // fallible lookup: treating an unreadable backed branch as absent can
        // replay a parent transaction into this child and re-thread an SLE
        // with the same ID at a different ledger sequence.
        match parent.try_tx_exists(tx_id) {
            Ok(true) => {
                tracing::debug!(target: "consensus", "SKIP parent-accepted replay tx={}", tx_id);
                continue;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::error!(target: "consensus", ?error, tx = %tx_id,
                    "[build] parent transaction lookup failed; refusing consensus ledger");
                return None;
            }
        }

        // Skip transactions with bad signatures (already rejected in parallel)
        if bad_preflights.contains(&tx_id) {
            continue;
        }

        pending.push(sttx);
    }

    run_canonical_retry_passes(pending, |sttx, apply_flags| {
        let tx_id = sttx.get_transaction_id();

        let txn_type = sttx.get_txn_type();

        let preclaim = queue_apply_preclaim_ter(&accum, &sttx, header.seq, apply_flags);
        if !protocol::is_tes_success(preclaim) && !protocol::is_tec_claim(preclaim) {
            tracing::debug!(target: "consensus", retry_pass = protocol::any_apply_flags(apply_flags & protocol::ApplyFlags::RETRY),
                "SKIP preclaim replay tx={} ter={:?}", tx_id, preclaim);
            return Some(canonical_retry_disposition(ApplyResult::new(
                preclaim, false, false,
            )));
        }

        // Keep the transaction's mutable parent separate from the cumulative
        // OpenView so FlowSandbox can reproduce rippled's single ordered
        // metadata/threading pass before that delta is committed.
        let mut tx_parent =
            ledger::ApplyViewImpl::new(Arc::new(accum.clone()), protocol::ApplyFlags::default());
        let mut view = ledger::FlowSandbox::new(&mut tx_parent);
        let apply_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            apply_submit_transactor_shell_with_flags_batch_outcome_and_preclaim_and_network_id(
                &mut view,
                &sttx,
                txn_type,
                apply_flags,
                preclaim,
                node_network_id,
            )
        }));

        match apply_result {
            Ok(mut outcome) if outcome.applied => {
                // Match rippled ApplyStateTable::apply ordering: derive the
                // TransactionMd payload from the uncommitted delta, serialize
                // and bound it (rippled dd67307e55), thread and commit its
                // state, then record the accepted transaction in the same
                // cumulative OpenView. Without this insertion a later child
                // cannot recognize a parent-accepted transaction and replays
                // it into already-threaded state.
                let rules = built.rules().clone();
                let tx_index = accum.tx_count() as u32;
                let committed = match commit_closed_transaction_metadata(
                    view,
                    &mut outcome,
                    sttx,
                    txn_type,
                    apply_flags,
                    node_network_id,
                    header.seq,
                    tx_index,
                    &rules,
                ) {
                    Ok(committed) => committed,
                    Err(error) => {
                        tracing::error!(target: "consensus", ?error, tx = %tx_id,
                            "[build] transaction metadata/state commit failed; refusing consensus ledger");
                        return None;
                    }
                };
                let Some(committed) = committed else {
                    tracing::debug!(target: "consensus",
                        "SKIP oversized-metadata replay tx={} ter={:?}", tx_id, outcome.result);
                    return Some(canonical_retry_disposition(ApplyResult::new(
                        outcome.result,
                        false,
                        false,
                    )));
                };
                if let Err(error) = tx_parent.into_table().apply(&mut accum) {
                    tracing::error!(target: "consensus", ?error, tx = %tx_id,
                        "[build] transaction accumulator commit failed; refusing consensus ledger");
                    return None;
                }
                if let Err(error) = accum.raw_tx_insert(
                    tx_id,
                    Arc::new(protocol::Serializer::from_bytes(
                        sttx.get_serializer().data(),
                    )),
                    Some(Arc::new(committed.serialized)),
                ) {
                    tracing::error!(target: "consensus", ?error, tx = %tx_id,
                        "[build] transaction-map commit failed; refusing consensus ledger");
                    return None;
                }
                for inner in outcome.applied_batch_inner_transactions {
                    let inner_tx_id = inner.transaction.get_transaction_id();
                    let mut inner_meta = inner.metadata;
                    let mut inner_metadata = protocol::Serializer::default();
                    inner_meta.add_raw(&mut inner_metadata, inner.result, accum.tx_count() as u32);
                    if let Err(error) = accum.raw_tx_insert(
                        inner_tx_id,
                        Arc::new(protocol::Serializer::from_bytes(
                            inner.transaction.get_serializer().data(),
                        )),
                        Some(Arc::new(inner_metadata)),
                    ) {
                        tracing::error!(target: "consensus", ?error, tx = %inner_tx_id,
                            parent_batch = %tx_id,
                            "[build] inner Batch transaction-map commit failed; refusing consensus ledger");
                        return None;
                    }
                }
                Some(CanonicalRetryDisposition::Applied)
            }
            Ok(outcome) => {
                tracing::debug!(target: "consensus", "SKIP unapplied replay tx={} ter={:?}", tx_id, outcome.result);
                Some(canonical_retry_disposition(ApplyResult::new(
                    outcome.result,
                    false,
                    false,
                )))
            }
            Err(_) => {
                // Skip panicking transactions (reference catches exceptions)
                Some(CanonicalRetryDisposition::Failed)
            }
        }
    })?;

    if let Err(error) = accum.apply(&mut built) {
        tracing::error!(target: "consensus", ?error,
            "[build] accumulator commit failed; refusing consensus ledger");
        return None;
    }

    // Update skip list and finalize
    if let Err(error) = built.update_skip_list() {
        tracing::error!(target: "consensus", ?error,
            "[build] skip-list commit failed; refusing consensus ledger");
        return None;
    }
    built.flush_state_map_to_store();
    built.flush_tx_map_to_store();
    built.set_immutable(true);

    Some(built)
}

#[cfg(test)]
mod replay_reconstruction_tests {
    use std::{collections::BTreeMap, sync::Arc};

    use basics::base_uint::Uint256;
    use ledger::Ledger;
    use protocol::{AccountID, STObject, STTx, Serializer, StBase, TxType, get_field_by_symbol};

    use super::{
        CanonicalRetryDisposition, LedgerReplay, canonical_retry_disposition,
        decode_acquired_transaction_metadata, replay_transactions_for_reconstruction,
        run_canonical_retry_passes,
    };

    #[test]
    fn production_consensus_retry_driver_resolves_later_dependency() {
        let unlocked = std::cell::Cell::new(false);
        let blocked_calls = std::cell::Cell::new(0usize);
        let order = std::cell::RefCell::new(Vec::new());
        let applied = run_canonical_retry_passes(vec!["blocked", "unlocker"], |item, flags| {
            if *item == "blocked" && !unlocked.get() {
                assert!(protocol::any_apply_flags(
                    flags & protocol::ApplyFlags::RETRY
                ));
                blocked_calls.set(blocked_calls.get() + 1);
                return Some(CanonicalRetryDisposition::Retry);
            }
            if *item == "unlocker" {
                unlocked.set(true);
            }
            order.borrow_mut().push(*item);
            Some(CanonicalRetryDisposition::Applied)
        })
        .expect("retry driver should not fail");

        assert_eq!(applied, 2);
        assert_eq!(blocked_calls.get(), 1);
        assert_eq!(*order.borrow(), vec!["unlocker", "blocked"]);
    }

    #[test]
    fn production_consensus_retry_driver_runs_a_final_non_retry_pass() {
        let flags_seen = std::cell::RefCell::new(Vec::new());
        let applied = run_canonical_retry_passes(vec!["tec-on-final"], |_, flags| {
            flags_seen.borrow_mut().push(flags);
            if protocol::any_apply_flags(flags & protocol::ApplyFlags::RETRY) {
                Some(CanonicalRetryDisposition::Retry)
            } else {
                Some(canonical_retry_disposition(tx::ApplyResult::new(
                    protocol::Ter::TEC_CLAIM,
                    true,
                    false,
                )))
            }
        })
        .expect("retry driver should not fail");

        assert_eq!(applied, 1);
        assert_eq!(flags_seen.borrow().len(), 2);
        assert!(protocol::any_apply_flags(
            flags_seen.borrow()[0] & protocol::ApplyFlags::RETRY
        ));
        assert!(!protocol::any_apply_flags(
            flags_seen.borrow()[1] & protocol::ApplyFlags::RETRY
        ));
        assert_eq!(
            canonical_retry_disposition(tx::ApplyResult::new(
                protocol::Ter::TEL_CAN_NOT_QUEUE,
                false,
                false,
            )),
            CanonicalRetryDisposition::Failed,
            "the shared apply classifier must retain tel as a terminal failure"
        );
    }

    fn transaction(sequence: u32) -> Arc<STTx> {
        Arc::new(STTx::new(TxType::PAYMENT, |tx| {
            tx.set_account_id(
                get_field_by_symbol("sfAccount"),
                AccountID::from_array([1; 20]),
            );
            tx.set_field_u32(get_field_by_symbol("sfSequence"), sequence);
        }))
    }

    fn transaction_md(tx: &STTx, index: Option<u32>) -> (Vec<u8>, Uint256) {
        let mut tx_bytes = Serializer::new(128);
        tx.add(&mut tx_bytes);
        let mut metadata = STObject::new(get_field_by_symbol("sfMetadata"));
        if let Some(index) = index {
            metadata.set_field_u32(get_field_by_symbol("sfTransactionIndex"), index);
        }
        let mut metadata_bytes = Serializer::new(64);
        metadata.add(&mut metadata_bytes);
        let mut payload = Serializer::new(256);
        payload.add_vl(tx_bytes.data());
        payload.add_vl(metadata_bytes.data());
        (payload.data().to_vec(), tx.get_transaction_id())
    }

    #[test]
    fn reconstructed_replay_keeps_transaction_md_dependency_order() {
        // ../rippled/src/xrpld/app/ledger/detail/LedgerReplayMsgHandler.cpp::
        // processReplayDeltaResponse keys orderedTxns by sfTransactionIndex;
        // BuildLedger.cpp::buildLedger(LedgerReplay const&) applies that map
        // directly. Sequence 2 must therefore remain after sequence 1 even
        // when their transaction IDs would sort differently canonically.
        let parent = Arc::new(Ledger::from_ledger_seq_and_close_time(10, 100, false));
        let replay = Arc::new(Ledger::from_previous(&parent, 110));
        let first = transaction(1);
        let dependent = transaction(2);
        let replay = LedgerReplay::new(
            parent,
            replay,
            BTreeMap::from([(9, Arc::clone(&dependent)), (4, Arc::clone(&first))]),
        );

        let sequences = replay_transactions_for_reconstruction(&replay)
            .into_iter()
            .map(|tx| tx.get_field_u32(get_field_by_symbol("sfSequence")))
            .collect::<Vec<_>>();
        assert_eq!(sequences, vec![1, 2]);
        assert_ne!(first.get_transaction_id(), Uint256::zero());
    }

    #[test]
    fn acquired_transaction_md_uses_metadata_index_not_canonical_tx_order() {
        let first = transaction(1);
        let dependent = transaction(2);
        let items = vec![
            transaction_md(&dependent, Some(9)),
            transaction_md(&first, Some(4)),
        ];
        let (ordered, metadata) =
            decode_acquired_transaction_metadata(&items).expect("valid TransactionMd set");
        assert_eq!(
            ordered
                .iter()
                .map(|tx| tx.get_field_u32(get_field_by_symbol("sfSequence")))
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(metadata.len(), 2);
    }

    #[test]
    fn acquired_transaction_md_rejects_missing_and_duplicate_indexes() {
        let first = transaction(1);
        let dependent = transaction(2);
        assert!(decode_acquired_transaction_metadata(&[transaction_md(&first, None)]).is_none());
        assert!(
            decode_acquired_transaction_metadata(&[
                transaction_md(&first, Some(7)),
                transaction_md(&dependent, Some(7)),
            ])
            .is_none()
        );
    }
}
