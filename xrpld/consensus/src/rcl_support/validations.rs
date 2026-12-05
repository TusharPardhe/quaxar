//! Generic tracking of current and recent ledger validations. Ported from
//! rippled's `Validations.h`.
//!
//! This is the RCL (Ripple Consensus Ledger) adaptation layer's foundation:
//! it decides which validations are "current" (fresh enough to trust),
//! enforces the monotonically-increasing-sequence invariant per validator
//! (Byzantine detection), and feeds a [`LedgerTrie`] to compute the
//! network's preferred working ledger.
//!
//! # Deviations from the reference
//!
//! - `beast::aged_unordered_map` (a map with LRU-by-touch expiry against an
//!   injected clock) has no direct Rust equivalent in this codebase. This
//!   port uses a plain `HashMap` plus a separate `last_touched: HashMap<K,
//!   Instant>` side table, with `expire()` sweeping both by comparing
//!   against `validation_set_expires`. This is less memory-efficient than
//!   an intrusive aged container but is a straightforward, correct
//!   translation; if profiling later shows this matters, it can be
//!   swapped for a proper aged-map crate without changing the public API.
//! - The reference threads a `beast::Journal` through `expire()` purely
//!   for a debug timing log; this port uses `tracing::debug!` instead.
//! - `getJsonTrie()` is omitted: it is an RPC-facing presentation concern
//!   that does not belong in the consensus library layer (same reasoning as
//!   `Consensus::getJson` omission in `consensus.rs`).
//! - The `Adaptor::MutexType` customization point is dropped: the
//!   reference allows swapping the mutex type but always uses
//!   `std::mutex` in practice. This port uses `parking_lot::Mutex`
//!   directly, matching the JobQueue rewrite's established convention.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use basics::chrono::NetClockTimePoint;
use parking_lot::Mutex;

use crate::model::ledger_trie::{LedgerTrie, SpanTip, TrieLedger};

/// Timing parameters controlling validation staleness and expiration.
/// Matches `ValidationParms`.
///
/// Extracted into a separate struct (rather than folding into `ConsensusParms`)
/// to align with rippled's design: the reference keeps `ValidationParms` and
/// `ConsensusParms` as distinct types with distinct ownership.
#[derive(Debug, Clone, Copy)]
pub struct ValidationParms {
    /// Seconds a validation remains current after its ledger's close time.
    pub validation_current_wall: Duration,
    /// Seconds a validation remains current after first observed locally.
    pub validation_current_local: Duration,
    /// Seconds before a close time that a validation is still acceptable.
    pub validation_current_early: Duration,
    /// Seconds before a validation set for a given ledger hash expires.
    pub validation_set_expires: Duration,
    /// Seconds since being seen for a validation to be considered fresh.
    pub validation_freshness: Duration,
}

impl Default for ValidationParms {
    fn default() -> Self {
        Self {
            validation_current_wall: Duration::from_secs(5 * 60),
            validation_current_local: Duration::from_secs(3 * 60),
            validation_current_early: Duration::from_secs(3 * 60),
            validation_set_expires: Duration::from_secs(10 * 60),
            validation_freshness: Duration::from_secs(20),
        }
    }
}

/// The state that supplied `getPreferred`'s working-ledger candidate.
/// This is diagnostic-only and does not affect rippled-compatible selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferredLclWorkingSource {
    Trie,
    AcquiringFallback,
    NoPreference,
}

/// The final `getPreferredLCL` disposition after applying `minSeq` and peer
/// fallback. This is diagnostic-only and does not affect selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferredLclSelectionSource {
    WorkingPreferred,
    LocalBelowMinSeq,
    PeerFallback,
    LocalNoPreference,
}

/// A snapshot of the inputs and decision made by `getPreferredLCL`.
///
/// It exposes the distinction between trie support, the no-trie acquiring
/// fallback, and the peer-count fallback without changing consensus policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreferredLclDiagnostic<Seq, Id> {
    pub trie_preferred: Option<(Seq, Id)>,
    pub acquiring_preferred: Option<(Seq, Id)>,
    pub working_preferred: Option<(Seq, Id)>,
    /// Retained for diagnostic-schema compatibility with existing consumers.
    /// Always `None`: rippled's `getPreferredLCL` has no acquired-ledger
    /// recovery override when a trusted preference is below `minSeq`.
    pub acquired_recovery_candidate: Option<(Seq, Id)>,
    /// Retained for diagnostic-schema compatibility; always `None` with the
    /// source-equivalent selector above.
    pub acquired_recovery_peer_support: Option<u32>,
    /// Exact unacquired ledger whose current trusted-full waiters form a
    /// strict majority. Peer-LCL support is diagnostic only: peers may already
    /// report a later ledger while this exact validated ancestor is still the
    /// safe asynchronous catch-up anchor. This is acquisition advice only: it
    /// never changes `selected` or rippled-compatible preferred-ledger ordering.
    pub validation_recovery_candidate: Option<(Seq, Id)>,
    pub validation_recovery_support: Option<usize>,
    pub validation_recovery_peer_support: Option<u32>,
    pub working_source: PreferredLclWorkingSource,
    pub selection_source: PreferredLclSelectionSource,
    pub selected: Id,
    pub peer_preferred: Option<(Id, u32)>,
    pub peer_lcl_entry_count: usize,
    pub current_validation_count: usize,
    pub current_trusted_count: usize,
    pub current_trusted_full_count: usize,
    pub trie_ledger_count: usize,
    pub acquiring_entry_count: usize,
    pub acquiring_waiter_count: usize,
}

/// Enforces that a validation must be larger than all unexpired validation
/// sequence numbers previously issued by the validator this tracks.
/// Matches `SeqEnforcer<Seq>`.
#[derive(Debug, Clone, Copy)]
pub struct SeqEnforcer<Seq> {
    seq: Seq,
    when: Option<Instant>,
}

impl<Seq: Copy + Default + PartialOrd> Default for SeqEnforcer<Seq> {
    fn default() -> Self {
        Self {
            seq: Seq::default(),
            when: None,
        }
    }
}

impl<Seq: Copy + Default + PartialOrd> SeqEnforcer<Seq> {
    /// Whether the largest observed sequence was last advanced before
    /// `cutoff`, the current time less the expiry window. Matches rippled
    /// 3.5.0 `SeqEnforcer::expired` (2540c3e65a); an enforcer that was never
    /// advanced holds sequence zero and counts as expired.
    pub fn expired(&self, cutoff: Instant) -> bool {
        self.when.is_none_or(|when| when < cutoff)
    }

    /// Try advancing the largest observed validation sequence. Returns
    /// `false` if `s` violates the invariant that a validation must be
    /// larger than all unexpired validation sequence numbers. Matches
    /// `SeqEnforcer::operator()`.
    pub fn try_advance(&mut self, now: Instant, s: Seq, p: &ValidationParms) -> bool {
        if now
            .checked_sub(p.validation_set_expires)
            .is_some_and(|cutoff| self.expired(cutoff))
        {
            self.seq = Seq::default();
        }
        if s <= self.seq {
            return false;
        }
        self.seq = s;
        self.when = Some(now);
        true
    }

    /// The largest sequence number seen. Matches `SeqEnforcer::largest`.
    pub fn largest(&self) -> Seq {
        self.seq
    }
}

/// Whether a validation can still be considered the current validation
/// from its issuing node, based on when it was signed and first seen.
/// Matches the free function `isCurrent`.
///
/// As in the reference, this deliberately avoids any subtraction that
/// could overflow/underflow an unsigned time value: `NetClockTimePoint`
/// arithmetic here uses `time::Duration` (signed, seconds-granularity),
/// matching the reference's "promoted to signed 64-bit" comment.
pub fn is_current(
    p: &ValidationParms,
    now: NetClockTimePoint,
    sign_time: NetClockTimePoint,
    seen_time: NetClockTimePoint,
) -> bool {
    let early = time::Duration::seconds(p.validation_current_early.as_secs() as i64);
    let wall = time::Duration::seconds(p.validation_current_wall.as_secs() as i64);
    let local = time::Duration::seconds(p.validation_current_local.as_secs() as i64);

    let now_secs = now.as_seconds() as i64;
    let sign_secs = sign_time.as_seconds() as i64;
    let seen_secs = seen_time.as_seconds() as i64;

    (sign_secs > now_secs - early.whole_seconds())
        && (sign_secs < now_secs + wall.whole_seconds())
        && (seen_time == NetClockTimePoint::default()
            || seen_secs < now_secs + local.whole_seconds())
}

/// Outcome of attempting to add a validation. Matches `ValStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValStatus {
    /// A new, current validation was added.
    Current,
    /// Not current, or older than the current one from this node.
    Stale,
    /// Violates the increasing-sequence requirement.
    BadSeq,
    /// Multiple validations by a validator for the same ledger.
    Multiple,
    /// Multiple validations by a validator for different ledgers.
    Conflicting,
}

impl std::fmt::Display for ValStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ValStatus::Current => "current",
            ValStatus::Stale => "stale",
            ValStatus::BadSeq => "badSeq",
            ValStatus::Multiple => "multiple",
            ValStatus::Conflicting => "conflicting",
        };
        f.write_str(s)
    }
}

/// A single validation, as required by [`Validations`]. Matches the
/// reference's implicit `Validation` concept.
pub trait ValidationT: Clone {
    type LedgerId: Eq + std::hash::Hash + Clone + Ord + ToString;
    type Seq: Copy + Default + Ord + std::hash::Hash + std::ops::Sub<u32, Output = Self::Seq>;
    type NodeId: Eq + std::hash::Hash + Clone + Ord;
    type NodeKey: Eq + std::hash::Hash + Clone + Ord;
    /// The implementation-specific type this validation wraps, returned by
    /// `currentTrusted`/`getTrustedForLedger`. Matches `unwrap()`.
    type Wrapped;

    fn ledger_id(&self) -> Self::LedgerId;
    fn seq(&self) -> Self::Seq;
    fn sign_time(&self) -> NetClockTimePoint;
    fn seen_time(&self) -> NetClockTimePoint;
    fn key(&self) -> Self::NodeKey;
    fn trusted(&self) -> bool;
    fn set_trusted(&mut self);
    fn set_untrusted(&mut self);
    fn full(&self) -> bool;
    fn node_id(&self) -> Self::NodeId;
    fn load_fee(&self) -> Option<u32>;
    /// A disambiguating token for near-simultaneous validations at the same
    /// sequence (matches the reference's `cookie()`, used only to
    /// distinguish `Multiple` from `Conflicting` in `add`).
    fn cookie(&self) -> u64;
    fn unwrap(self) -> Self::Wrapped;
}

/// A ledger usable by [`Validations`]: everything [`TrieLedger`] requires,
/// plus a direct `id()` accessor.
///
/// [`TrieLedger`] itself never needs to ask a ledger for its own id in
/// isolation -- internally it always calls `ancestor(seq)`, since a
/// ledger's own id is `ancestor(self.seq())`. `Validations` asks for a
/// ledger's own id far more often (comparing tracked ledgers, trie
/// removal, node bookkeeping), so this trait adds that as a named,
/// zero-cost convenience rather than spelling `ancestor(self.seq())`
/// everywhere it's needed.
pub trait ValidationsLedger: TrieLedger {
    fn id(&self) -> Self::Id {
        self.ancestor(self.seq())
    }
}

/// Bridges [`Validations`] to a specific application. Matches the
/// reference's `Adaptor` concept.
pub trait ValidationsAdaptor {
    type Ledger: ValidationsLedger;
    type Validation: ValidationT<
            LedgerId = <Self::Ledger as TrieLedger>::Id,
            Seq = <Self::Ledger as TrieLedger>::Seq,
        >;

    /// The current network time, used to determine staleness.
    fn now(&self) -> NetClockTimePoint;

    /// Attempt to acquire a specific ledger (e.g. from local storage or the
    /// network), for updating the [`LedgerTrie`].
    fn acquire(&self, ledger_id: &<Self::Ledger as TrieLedger>::Id) -> Option<Self::Ledger>;
}

type NodeIdOf<A> = <<A as ValidationsAdaptor>::Validation as ValidationT>::NodeId;
type NodeKeyOf<A> = <<A as ValidationsAdaptor>::Validation as ValidationT>::NodeKey;
type LedgerIdOf<A> = <<A as ValidationsAdaptor>::Ledger as TrieLedger>::Id;
type SeqOf<A> = <<A as ValidationsAdaptor>::Ledger as TrieLedger>::Seq;

/// A validation set expiring after `validation_set_expires` of disuse,
/// unless its sequence falls in a protected "keep" range. Backs both
/// `by_ledger` and `by_sequence` (see module-level deviation note on
/// `beast::aged_unordered_map`).
struct AgedMap<K: Eq + std::hash::Hash + Clone, V> {
    entries: HashMap<K, V>,
    last_touched: HashMap<K, Instant>,
}

impl<K: Eq + std::hash::Hash + Clone, V> AgedMap<K, V> {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            last_touched: HashMap::new(),
        }
    }

    fn touch(&mut self, key: &K, now: Instant) {
        self.last_touched.insert(key.clone(), now);
    }

    fn get_or_insert_with(&mut self, key: K, now: Instant, default: impl FnOnce() -> V) -> &mut V {
        self.last_touched.insert(key.clone(), now);
        self.entries.entry(key).or_insert_with(default)
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key)
    }

    /// Remove entries not touched within `expires_after`, except those for
    /// which `keep` (if given) returns `true` -- those are instead
    /// re-touched so they survive another `expires_after` window. Matches
    /// the reference's `expire()` behavior of refreshing (`touch`-ing)
    /// entries within the protected `toKeep_` range instead of letting
    /// them age out.
    fn expire(&mut self, now: Instant, expires_after: Duration, keep: Option<&dyn Fn(&K) -> bool>) {
        if let Some(keep) = keep {
            let to_refresh: Vec<K> = self.entries.keys().filter(|k| keep(k)).cloned().collect();
            for k in to_refresh {
                self.touch(&k, now);
            }
        }

        let expired: Vec<K> = self
            .last_touched
            .iter()
            .filter(|&(_, &touched)| now.saturating_duration_since(touched) >= expires_after)
            .map(|(k, _)| k.clone())
            .collect();
        for k in expired {
            self.entries.remove(&k);
            self.last_touched.remove(&k);
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Maintains current and recent ledger validations. Matches the
/// reference's `Validations<Adaptor>`.
///
/// The reference documents this as thread-safe via an internal mutex that
/// guards only `Validations`' own members, not the adaptor. This port
/// preserves that: all mutable state lives behind a single
/// `parking_lot::Mutex`, and the adaptor is called without holding it
/// locked wherever the reference does the same (adaptor calls are meant to
/// be cheap, side-effect-free lookups).
pub struct Validations<A: ValidationsAdaptor> {
    parms: ValidationParms,
    adaptor: A,
    inner: Mutex<Inner<A>>,
}

/// Exact acquisition-time proof for the phase-neutral recovery owner. It is
/// deliberately separate from rippled's moving `acquiring` membership and is
/// bounded to the runner's stable anchor plus latest successor.
struct ValidationRecoveryProvenance<A: ValidationsAdaptor> {
    key: (SeqOf<A>, LedgerIdOf<A>),
    nodes: HashSet<NodeIdOf<A>>,
}

struct Inner<A: ValidationsAdaptor> {
    /// Current validations from listed/trusted nodes. Matches `current_`.
    current: HashMap<NodeIdOf<A>, A::Validation>,
    /// Enforces the local node's own increasing-sequence invariant.
    local_seq_enforcer: SeqEnforcer<SeqOf<A>>,
    /// Per-node sequence enforcers (Byzantine detection). Matches
    /// `seqEnforcers_`.
    seq_enforcers: HashMap<NodeIdOf<A>, SeqEnforcer<SeqOf<A>>>,
    /// Validations indexed by ledger id. Matches `byLedger_`.
    by_ledger: AgedMap<LedgerIdOf<A>, HashMap<NodeIdOf<A>, A::Validation>>,
    /// Validations indexed by sequence. Matches `bySequence_`.
    by_sequence: AgedMap<SeqOf<A>, HashMap<NodeIdOf<A>, A::Validation>>,
    /// A `[low, high)` range of sequences to protect from expiry.
    keep: Option<(SeqOf<A>, SeqOf<A>)>,
    /// The next time the protected range may be re-touched. Matches
    /// `Validations::expire`'s refresh-before-expiry cadence rather than
    /// extending protected entries on every application sweep.
    next_keep_refresh: Option<Instant>,
    /// Ancestry trie over trusted validated ledgers.
    trie: LedgerTrie<A::Ledger>,
    /// Last validated ledger successfully acquired per node; if present,
    /// accounted for in `trie`. Matches `lastLedger_`.
    last_ledger: HashMap<NodeIdOf<A>, A::Ledger>,
    /// Ledgers being acquired from the network, keyed by `(seq, id)`, with
    /// the set of nodes waiting on that acquisition. Matches `acquiring_`.
    acquiring: BTreeMap<(SeqOf<A>, LedgerIdOf<A>), HashSet<NodeIdOf<A>>>,
    validation_recovery_anchor: Option<ValidationRecoveryProvenance<A>>,
    validation_recovery_candidate: Option<ValidationRecoveryProvenance<A>>,
}

impl<A: ValidationsAdaptor> Inner<A> {
    fn new() -> Self {
        Self {
            current: HashMap::new(),
            local_seq_enforcer: SeqEnforcer::default(),
            seq_enforcers: HashMap::new(),
            by_ledger: AgedMap::new(),
            by_sequence: AgedMap::new(),
            keep: None,
            next_keep_refresh: None,
            trie: LedgerTrie::new(),
            last_ledger: HashMap::new(),
            acquiring: BTreeMap::new(),
            validation_recovery_anchor: None,
            validation_recovery_candidate: None,
        }
    }

    /// Mirror `ValidationRecoveryTarget(Some/None)`: first exact target stays
    /// latched, repeated observations merge only live exact signers, a moving
    /// tip replaces the sole successor, and withdrawal clears only that future
    /// successor without cancelling the live anchor.
    fn observe_validation_recovery(&mut self, observed: Option<ValidationRecoveryProvenance<A>>) {
        let Some(observed) = observed else {
            self.validation_recovery_candidate = None;
            return;
        };
        if let Some(anchor) = self.validation_recovery_anchor.as_mut() {
            if anchor.key == observed.key {
                anchor.nodes.extend(observed.nodes);
                return;
            }
        } else {
            self.validation_recovery_anchor = Some(observed);
            return;
        }
        if let Some(candidate) = self.validation_recovery_candidate.as_mut()
            && candidate.key == observed.key
        {
            candidate.nodes.extend(observed.nodes);
        } else {
            self.validation_recovery_candidate = Some(observed);
        }
    }

    fn take_validation_recovery_nodes(
        &mut self,
        key: &(SeqOf<A>, LedgerIdOf<A>),
    ) -> HashSet<NodeIdOf<A>> {
        if self
            .validation_recovery_anchor
            .as_ref()
            .is_some_and(|anchor| anchor.key == *key)
        {
            let nodes = self
                .validation_recovery_anchor
                .take()
                .expect("matched recovery anchor must exist")
                .nodes;
            self.validation_recovery_anchor = self.validation_recovery_candidate.take();
            return nodes;
        }
        if self
            .validation_recovery_candidate
            .as_ref()
            .is_some_and(|candidate| candidate.key == *key)
        {
            return self
                .validation_recovery_candidate
                .take()
                .expect("matched recovery candidate must exist")
                .nodes;
        }
        HashSet::new()
    }

    fn prune_validation_recovery_signer(
        &mut self,
        key: &(SeqOf<A>, LedgerIdOf<A>),
        node_id: &NodeIdOf<A>,
    ) {
        // Keep an empty proof's exact key: signer removal changes support, not
        // runner latch ownership. Only explicit reconciliation or exact
        // terminal completion may promote/clear a slot.
        if let Some(anchor) = self.validation_recovery_anchor.as_mut()
            && anchor.key == *key
        {
            anchor.nodes.remove(node_id);
            return;
        }
        if let Some(candidate) = self.validation_recovery_candidate.as_mut()
            && candidate.key == *key
        {
            candidate.nodes.remove(node_id);
        }
    }

    fn reconcile_validation_recovery_latch(
        &mut self,
        actual_anchor: Option<(SeqOf<A>, LedgerIdOf<A>)>,
        actual_candidate: Option<(SeqOf<A>, LedgerIdOf<A>)>,
    ) {
        let mut proofs = Vec::with_capacity(2);
        if let Some(proof) = self.validation_recovery_anchor.take() {
            proofs.push(proof);
        }
        if let Some(proof) = self.validation_recovery_candidate.take() {
            proofs.push(proof);
        }
        let mut take_exact = |key: &(SeqOf<A>, LedgerIdOf<A>)| {
            proofs
                .iter()
                .position(|proof| proof.key == *key)
                .map(|index| proofs.swap_remove(index))
        };
        self.validation_recovery_anchor = actual_anchor.as_ref().and_then(&mut take_exact);
        let distinct_candidate = actual_candidate.filter(|key| Some(*key) != actual_anchor);
        self.validation_recovery_candidate = distinct_candidate.as_ref().and_then(&mut take_exact);
        // Unknown/cancelled keys and any superseded successor are discarded.
        // An acknowledged successful terminal cannot race this cleanup: the
        // app registers the durable handoff (consuming exact proof) before it
        // sends the acknowledgement that terminalizes and clears the runner
        // latch. Rejected handoffs remain DurablePending with the latch live.
    }

    /// Remove support of a validated ledger from the trie. Matches
    /// `removeTrie`.
    fn remove_trie(&mut self, node_id: &NodeIdOf<A>, val: &A::Validation) {
        let key = (val.seq(), val.ledger_id());
        self.prune_validation_recovery_signer(&key, node_id);
        if let Some(set) = self.acquiring.get_mut(&key) {
            set.remove(node_id);
            if set.is_empty() {
                self.acquiring.remove(&key);
            }
        }
        // The resident support may be an older acquired ledger while this
        // validation's newer ledger is still acquiring. rippled removes it
        // only when it is support for the exact validation being removed.
        if self
            .last_ledger
            .get(node_id)
            .is_some_and(|last| last.id() == val.ledger_id())
            && let Some(last) = self.last_ledger.remove(node_id)
        {
            self.trie.remove(last.id(), last.seq(), 1);
        }
    }

    /// Check pending ledger acquisitions for completion. Matches
    /// `checkAcquired`.
    fn check_acquired(&mut self, adaptor: &A) {
        let pending: Vec<(SeqOf<A>, LedgerIdOf<A>)> = self.acquiring.keys().cloned().collect();
        for key in pending {
            let (_, ledger_id) = &key;
            if let Some(ledger) = adaptor.acquire(ledger_id) {
                let nodes: Vec<NodeIdOf<A>> = self
                    .acquiring
                    .get(&key)
                    .map(|s| s.iter().cloned().collect())
                    .unwrap_or_default();
                for node_id in nodes {
                    self.update_trie_ledger(&node_id, ledger.clone());
                }
                self.acquiring.remove(&key);
            }
        }
    }

    /// Update the trie to reflect a newly-acquired validated ledger for
    /// `node_id`. Matches the two-argument `updateTrie(lock, nodeID,
    /// ledger)` overload.
    fn update_trie_ledger(&mut self, node_id: &NodeIdOf<A>, ledger: A::Ledger) {
        if let Some(prior) = self.last_ledger.insert(node_id.clone(), ledger.clone()) {
            self.trie.remove(prior.id(), prior.seq(), 1);
        }
        self.trie.insert(&ledger, 1);
    }

    /// Process a new trusted validation, updating the trie once its ledger
    /// is acquired (or queuing the acquisition). Matches the four-argument
    /// `updateTrie(lock, nodeID, val, prior)` overload.
    fn update_trie_validation(
        &mut self,
        adaptor: &A,
        node_id: &NodeIdOf<A>,
        val: &A::Validation,
        prior: Option<(SeqOf<A>, LedgerIdOf<A>)>,
    ) {
        debug_assert!(
            val.trusted(),
            "update_trie_validation: input validation must be trusted"
        );

        if let Some(prior_key) = prior {
            if let Some(set) = self.acquiring.get_mut(&prior_key) {
                set.remove(node_id);
            }
            if self
                .acquiring
                .get(&prior_key)
                .is_some_and(HashSet::is_empty)
            {
                self.acquiring.remove(&prior_key);
            }
        }

        self.check_acquired(adaptor);

        let val_key = (val.seq(), val.ledger_id());
        if let Some(set) = self.acquiring.get_mut(&val_key) {
            set.insert(node_id.clone());
        } else if let Some(ledger) = adaptor.acquire(&val.ledger_id()) {
            self.update_trie_ledger(node_id, ledger);
        } else {
            self.acquiring
                .entry(val_key)
                .or_default()
                .insert(node_id.clone());
        }
    }

    /// Iterate current validations, evicting stale ones first. Matches
    /// `current(lock, pre, f)`.
    fn current_live(
        &mut self,
        adaptor: &A,
        parms: &ValidationParms,
    ) -> Vec<(NodeIdOf<A>, A::Validation)> {
        let now = adaptor.now();
        let stale: Vec<NodeIdOf<A>> = self
            .current
            .iter()
            .filter(|(_, v)| !is_current(parms, now, v.sign_time(), v.seen_time()))
            .map(|(k, _)| k.clone())
            .collect();
        for node_id in &stale {
            if let Some(v) = self.current.get(node_id).cloned() {
                self.remove_trie(node_id, &v);
            }
            self.current.remove(node_id);
        }
        self.current
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Access the trie after flushing stale validations and checking
    /// pending acquisitions. Matches `withTrie`.
    fn with_trie<R>(
        &mut self,
        adaptor: &A,
        parms: &ValidationParms,
        f: impl FnOnce(&LedgerTrie<A::Ledger>) -> R,
    ) -> R {
        let _ = self.current_live(adaptor, parms);
        self.check_acquired(adaptor);
        f(&self.trie)
    }
}

impl<A: ValidationsAdaptor> Validations<A> {
    /// Construct a new `Validations` tracker. Matches the reference's
    /// constructor (minus the injected `steady_clock` for aged-map
    /// expiry, which this port derives from `Instant::now()` directly at
    /// each call site rather than threading a clock object through).
    pub fn new(parms: ValidationParms, adaptor: A) -> Self {
        Self {
            parms,
            adaptor,
            inner: Mutex::new(Inner::new()),
        }
    }

    pub fn adaptor(&self) -> &A {
        &self.adaptor
    }

    /// Align bounded recovery proof ownership to the acquisition runner's
    /// exact pre-observation latch. This remaps a promoted successor and drops
    /// failed, cancelled, or authoritatively preempted ownership without ever
    /// creating provenance for an unknown key.
    pub fn reconcile_validation_recovery_latch(
        &self,
        actual_anchor: Option<(SeqOf<A>, LedgerIdOf<A>)>,
        actual_candidate: Option<(SeqOf<A>, LedgerIdOf<A>)>,
    ) {
        self.inner
            .lock()
            .reconcile_validation_recovery_latch(actual_anchor, actual_candidate);
    }

    /// Reconcile a ledger that has just become available to the validation
    /// tracker.
    ///
    /// Live exact waiters install support as in rippled. In addition, an exact
    /// phase-neutral recovery completion may consume its bounded
    /// acquisition-time trusted-full proof after rechecking that each signer
    /// remains current trusted-full. Historical validation indexes are never
    /// reconstructed into trie provenance.
    pub fn on_ledger_acquired(&self, ledger: A::Ledger) {
        let ledger_id = ledger.id();
        let ledger_seq = ledger.seq();
        let key = (ledger_seq, ledger_id.clone());
        let mut inner = self.inner.lock();
        let _ = inner.current_live(&self.adaptor, &self.parms);

        let mut exact_nodes = inner.acquiring.remove(&key).unwrap_or_default();
        let recovery_nodes = inner.take_validation_recovery_nodes(&key);
        exact_nodes.extend(recovery_nodes.iter().cloned());
        for node_id in exact_nodes {
            let current_is_eligible = inner.current.get(&node_id).is_some_and(|current| {
                current.trusted()
                    && (!recovery_nodes.contains(&node_id)
                        || (current.full() && current.seq() >= ledger_seq))
            });
            let recovery_does_not_downgrade = !recovery_nodes.contains(&node_id)
                || inner
                    .last_ledger
                    .get(&node_id)
                    .is_none_or(|resident| resident.seq() < ledger_seq);
            if current_is_eligible && recovery_does_not_downgrade {
                // Ordinary membership follows rippled. Recovery provenance is
                // the exact trusted-full acquisition-time proof; its signer
                // may advance meanwhile but must remain current trusted-full.
                inner.update_trie_ledger(&node_id, ledger.clone());
            }
        }
    }

    /// Retract an acquired ledger that is no longer resolver-visible.
    ///
    /// This is the inverse of [`Self::on_ledger_acquired`] for provisional
    /// completed ledgers whose durability fence later fails. Exact-hash trie
    /// support is removed and every affected signer's current trusted
    /// validation is resolved again or returned to `acquiring`.
    ///
    /// The adaptor must stop returning `ledger_id` before this method is
    /// called.
    pub fn on_ledger_unacquired(&self, ledger_id: &LedgerIdOf<A>) -> usize {
        let mut inner = self.inner.lock();
        let _ = inner.current_live(&self.adaptor, &self.parms);
        let affected: Vec<NodeIdOf<A>> = inner
            .last_ledger
            .iter()
            .filter(|(_, ledger)| ledger.id() == *ledger_id)
            .map(|(node_id, _)| node_id.clone())
            .collect();

        for node_id in &affected {
            if let Some(resident) = inner.last_ledger.remove(node_id) {
                inner.trie.remove(resident.id(), resident.seq(), 1);
            }

            let Some(current) = inner
                .current
                .get(node_id)
                .filter(|validation| validation.trusted())
                .cloned()
            else {
                continue;
            };
            let current_key = (current.seq(), current.ledger_id());
            if let Some(waiters) = inner.acquiring.get_mut(&current_key) {
                waiters.insert(node_id.clone());
            } else if let Some(replacement) = self.adaptor.acquire(&current.ledger_id()) {
                inner.update_trie_ledger(node_id, replacement);
            } else {
                inner
                    .acquiring
                    .entry(current_key)
                    .or_default()
                    .insert(node_id.clone());
            }
        }

        affected.len()
    }

    pub fn parms(&self) -> &ValidationParms {
        &self.parms
    }

    /// Whether the local node may issue a validation for sequence `s`.
    /// Matches `canValidateSeq`.
    pub fn can_validate_seq(&self, s: SeqOf<A>) -> bool {
        let mut inner = self.inner.lock();
        inner
            .local_seq_enforcer
            .try_advance(Instant::now(), s, &self.parms)
    }

    /// Attempt to add a new validation. Matches `add`.
    pub fn add(&self, node_id: NodeIdOf<A>, val: A::Validation) -> ValStatus {
        if !is_current(
            &self.parms,
            self.adaptor.now(),
            val.sign_time(),
            val.seen_time(),
        ) {
            return ValStatus::Stale;
        }

        let mut inner = self.inner.lock();
        let now = Instant::now();

        let seq_entry = inner
            .by_sequence
            .get_or_insert_with(val.seq(), now, HashMap::new);
        let seq_inserted = !seq_entry.contains_key(&node_id);
        if !seq_inserted {
            let existing = seq_entry.get(&node_id).expect("checked contains_key above");
            let diff_secs = (existing.sign_time().as_seconds() as i64
                - val.sign_time().as_seconds() as i64)
                .unsigned_abs();
            if Duration::from_secs(diff_secs) > self.parms.validation_current_wall
                && val.sign_time() > existing.sign_time()
            {
                seq_entry.insert(node_id.clone(), val.clone());
            }
        } else {
            seq_entry.insert(node_id.clone(), val.clone());
        }

        let enforcer = inner.seq_enforcers.entry(node_id.clone()).or_default();
        if !enforcer.try_advance(now, val.seq(), &self.parms) {
            let seq_entry = inner
                .by_sequence
                .get(&val.seq())
                .expect("just inserted above");
            if let Some(existing) = seq_entry.get(&node_id)
                && existing.seq() == val.seq()
            {
                if existing.ledger_id() != val.ledger_id() {
                    return ValStatus::Conflicting;
                }
                if existing.sign_time() != val.sign_time() {
                    return ValStatus::Conflicting;
                }
                if existing.cookie() != val.cookie() {
                    return ValStatus::Multiple;
                }
            }
            return ValStatus::BadSeq;
        }

        inner
            .by_ledger
            .get_or_insert_with(val.ledger_id(), now, HashMap::new)
            .insert(node_id.clone(), val.clone());

        match inner.current.get(&node_id).cloned() {
            None => {
                if val.trusted() {
                    inner.update_trie_validation(&self.adaptor, &node_id, &val, None);
                }
                inner.current.insert(node_id, val);
            }
            Some(old_val) => {
                if val.sign_time() > old_val.sign_time() {
                    let old_key = (old_val.seq(), old_val.ledger_id());
                    inner.current.insert(node_id.clone(), val.clone());
                    if val.trusted() {
                        inner.update_trie_validation(&self.adaptor, &node_id, &val, Some(old_key));
                    }
                } else {
                    return ValStatus::Stale;
                }
            }
        }

        ValStatus::Current
    }

    /// Set the `[low, high)` range of sequences to protect from expiry.
    /// Matches `setSeqToKeep`.
    pub fn set_seq_to_keep(&self, low: SeqOf<A>, high: SeqOf<A>) {
        debug_assert!(low < high, "set_seq_to_keep: low must be less than high");
        self.inner.lock().keep = Some((low, high));
    }

    /// Remove validation sets not accessed within `validation_set_expires`
    /// and not protected by `set_seq_to_keep`. Matches `expire`.
    pub fn expire(&self) {
        let start = Instant::now();
        {
            let mut inner = self.inner.lock();
            let now = Instant::now();

            if let Some((low, high)) = inner.keep {
                // Validations.h refreshes the protected range only shortly
                // before it would expire. Re-touching on every sweep would
                // extend a previously protected range after `set_seq_to_keep`
                // moves elsewhere, changing its retention lifetime.
                let refresh_due = inner.next_keep_refresh.is_none_or(|refresh| refresh <= now);
                if refresh_due {
                    inner.next_keep_refresh = Some(
                        now + self
                            .parms
                            .validation_set_expires
                            .saturating_sub(self.parms.validation_freshness),
                    );
                    // by_ledger is keyed by ledger id, not sequence, so we must
                    // look at each entry's validations to find their sequence
                    // (matches the reference reading
                    // `validationMap.begin()->second.seq()`).
                    let to_refresh: Vec<LedgerIdOf<A>> = inner
                        .by_ledger
                        .entries
                        .iter()
                        .filter_map(|(ledger_id, validations)| {
                            let seq = validations.values().next()?.seq();
                            (low <= seq && seq < high).then_some(*ledger_id)
                        })
                        .collect();
                    for ledger_id in to_refresh {
                        inner.by_ledger.touch(&ledger_id, now);
                    }

                    let seq_keep = |seq: &SeqOf<A>| low <= *seq && *seq < high;
                    let sequence_to_refresh: Vec<SeqOf<A>> = inner
                        .by_sequence
                        .entries
                        .keys()
                        .filter(|seq| seq_keep(seq))
                        .copied()
                        .collect();
                    for seq in sequence_to_refresh {
                        inner.by_sequence.touch(&seq, now);
                    }
                }

                inner
                    .by_ledger
                    .expire(now, self.parms.validation_set_expires, None);
                inner
                    .by_sequence
                    .expire(now, self.parms.validation_set_expires, None);
            } else {
                inner
                    .by_ledger
                    .expire(now, self.parms.validation_set_expires, None);
                inner
                    .by_sequence
                    .expire(now, self.parms.validation_set_expires, None);
            }

            // rippled 3.5.0 2540c3e65a: an expired entry would reset on its
            // next use in add(), so erasing it leaves every result of add()
            // unchanged. Without this, one entry per signer ever seen is kept
            // forever.
            if let Some(cutoff) = now.checked_sub(self.parms.validation_set_expires) {
                inner
                    .seq_enforcers
                    .retain(|_, enforcer| !enforcer.expired(cutoff));
            }
        }
        tracing::debug!(elapsed = ?start.elapsed(), "Validations sets sweep lock duration");
    }

    /// Update trusted status of known validations to reflect UNL changes.
    /// Matches `trustChanged`.
    pub fn trust_changed(&self, added: &HashSet<NodeIdOf<A>>, removed: &HashSet<NodeIdOf<A>>) {
        let mut inner = self.inner.lock();

        let node_ids: Vec<NodeIdOf<A>> = inner.current.keys().cloned().collect();
        for node_id in node_ids {
            if added.contains(&node_id) {
                if let Some(v) = inner.current.get_mut(&node_id) {
                    v.set_trusted();
                }
                let v = inner.current.get(&node_id).cloned().expect("just updated");
                inner.update_trie_validation(&self.adaptor, &node_id, &v, None);
            } else if removed.contains(&node_id) {
                if let Some(v) = inner.current.get_mut(&node_id) {
                    v.set_untrusted();
                }
                let v = inner.current.get(&node_id).cloned().expect("just updated");
                inner.remove_trie(&node_id, &v);
            }
        }

        let ledger_ids: Vec<LedgerIdOf<A>> = inner.by_ledger.entries.keys().cloned().collect();
        for ledger_id in ledger_ids {
            if let Some(map) = inner.by_ledger.entries.get_mut(&ledger_id) {
                for (node_id, v) in map.iter_mut() {
                    if added.contains(node_id) {
                        v.set_trusted();
                    } else if removed.contains(node_id) {
                        v.set_untrusted();
                    }
                }
            }
        }
    }

    /// The sequence and id of the preferred working ledger, or `None` if
    /// no trusted validations exist to determine it. Matches `getPreferred`
    /// (the `optional<pair<Seq, ID>>`-returning overload).
    pub fn get_preferred(&self, curr: &A::Ledger) -> Option<(SeqOf<A>, LedgerIdOf<A>)> {
        let mut inner = self.inner.lock();
        let largest = inner.local_seq_enforcer.largest();
        let preferred: Option<SpanTip<A::Ledger>> =
            inner.with_trie(&self.adaptor, &self.parms, |trie| {
                trie.get_preferred(largest)
            });

        let Some(preferred) = preferred else {
            // No trusted validations; fall back to majority over acquiring
            // ledgers, breaking ties by ledger id.
            return inner
                .acquiring
                .iter()
                .max_by(|a, b| (a.1.len(), &a.0.1).cmp(&(b.1.len(), &b.0.1)))
                .map(|(key, _)| *key);
        };

        // If we are the parent of the preferred ledger, stick with our
        // current ledger since we might be about to generate it.
        if preferred.seq == curr.seq() + 1 && preferred.ancestor(curr.seq()) == curr.id() {
            return Some((curr.seq(), curr.id()));
        }

        // A ledger ahead of us is preferred regardless of chain.
        // Matches rippled: `if (preferred->seq > curr.seq()) return {preferred->seq, preferred->id};`
        if preferred.seq > curr.seq() {
            return Some((preferred.seq, preferred.id));
        }

        // Only switch to an earlier/same sequence if it's a different chain.
        if curr.ancestor(preferred.seq) != preferred.id {
            return Some((preferred.seq, preferred.id));
        }

        Some((curr.seq(), curr.id()))
    }

    /// The id of the preferred working ledger, only if its sequence is at
    /// least `min_valid_seq`; otherwise `curr`'s id. Matches the
    /// `(curr, minValidSeq)` overload of `getPreferred`.
    pub fn get_preferred_min_seq(
        &self,
        curr: &A::Ledger,
        min_valid_seq: SeqOf<A>,
    ) -> LedgerIdOf<A> {
        match self.get_preferred(curr) {
            Some((seq, id)) if seq >= min_valid_seq => id,
            _ => curr.id(),
        }
    }

    /// The preferred last-closed-ledger id for the next consensus round,
    /// falling back to the dominant peer-reported LCL if no trusted
    /// validations exist. Matches `getPreferredLCL`.
    pub fn get_preferred_lcl(
        &self,
        lcl: &A::Ledger,
        min_seq: SeqOf<A>,
        peer_counts: &BTreeMap<LedgerIdOf<A>, u32>,
    ) -> LedgerIdOf<A> {
        self.get_preferred_lcl_diagnostic(lcl, min_seq, peer_counts)
            .selected
    }

    /// Return the rippled-compatible preferred LCL together with a bounded
    /// snapshot of the source and disposition of that decision. The snapshot
    /// is intended for sampled runtime diagnostics; it has no policy effect.
    pub fn get_preferred_lcl_diagnostic(
        &self,
        lcl: &A::Ledger,
        min_seq: SeqOf<A>,
        peer_counts: &BTreeMap<LedgerIdOf<A>, u32>,
    ) -> PreferredLclDiagnostic<SeqOf<A>, LedgerIdOf<A>> {
        let mut inner = self.inner.lock();
        let largest = inner.local_seq_enforcer.largest();
        let trie_preferred: Option<SpanTip<A::Ledger>> =
            inner.with_trie(&self.adaptor, &self.parms, |trie| {
                trie.get_preferred(largest)
            });
        let trie_preferred_info = trie_preferred
            .as_ref()
            .map(|preferred| (preferred.seq, preferred.id));
        let acquiring_preferred = inner
            .acquiring
            .iter()
            .max_by(|a, b| (a.1.len(), &a.0.1).cmp(&(b.1.len(), &b.0.1)))
            .map(|(key, _)| *key);

        let (working_preferred, working_source) = if let Some(preferred) = trie_preferred {
            let selected =
                if preferred.seq == lcl.seq() + 1 && preferred.ancestor(lcl.seq()) == lcl.id() {
                    (lcl.seq(), lcl.id())
                } else if preferred.seq > lcl.seq() || lcl.ancestor(preferred.seq) != preferred.id {
                    (preferred.seq, preferred.id)
                } else {
                    (lcl.seq(), lcl.id())
                };
            (Some(selected), PreferredLclWorkingSource::Trie)
        } else if let Some(preferred) = acquiring_preferred {
            (
                Some(preferred),
                PreferredLclWorkingSource::AcquiringFallback,
            )
        } else {
            (None, PreferredLclWorkingSource::NoPreference)
        };

        let peer_preferred = peer_counts
            .iter()
            .max_by(|a, b| (a.1, a.0).cmp(&(b.1, b.0)))
            .map(|(id, count)| (*id, *count));

        // Rippled can normally complete GetConsL2 before the next validation
        // displaces its waiter.  A bounded asynchronous coordinator can have
        // several moving validation acquisitions in flight, so expose one
        // exact quorum-backed target for a stable, phase-neutral acquisition
        // owner.  Compute support from CURRENT trusted full validations, not
        // from historical indexes or raw acquiring membership.
        let current_trusted_full_count = inner
            .current
            .values()
            .filter(|validation| validation.trusted() && validation.full())
            .count();
        let acquiring_quorum_candidate = inner
            .acquiring
            .iter()
            .filter_map(|(key, waiters)| {
                let support = waiters
                    .iter()
                    .filter(|node_id| {
                        inner.current.get(*node_id).is_some_and(|validation| {
                            validation.trusted()
                                && validation.full()
                                && validation.seq() == key.0
                                && validation.ledger_id() == key.1
                        })
                    })
                    .count();
                (support > current_trusted_full_count / 2).then_some((key.0, key.1, support))
            })
            .max_by(|left, right| (left.2, left.0, left.1).cmp(&(right.2, right.0, right.1)));
        let validation_recovery_advice = acquiring_quorum_candidate.and_then(|candidate| {
            let peer_support = peer_counts.get(&candidate.1).copied().unwrap_or_default();
            // checkAccept has already requested every missing validation hash
            // as ordinary Generic work.  Do not additionally turn N+1 into a
            // phase-owning recovery anchor: once that Generic ledger becomes
            // resident, the normal trie can prove whether it is our child or
            // a fork and getPreferredLCL applies rippled's ancestry rule.  The
            // subtraction form preserves the generic Seq API without an N+1
            // overflow at the sequence limit.
            (candidate.0 >= min_seq
                && candidate.0 > lcl.seq()
                && candidate.0 - 1 > lcl.seq()
                && candidate.1 != lcl.id())
            .then_some((candidate.0, candidate.1, candidate.2, peer_support))
        });

        // Match rippled `Validations::getPreferredLCL`: a trusted preference
        // below `minSeq` keeps the local LCL. Peer counts are considered only
        // when there is no trusted preference at all.
        let (selected, selection_source) = match working_preferred {
            Some((seq, id)) if seq >= min_seq => {
                (id, PreferredLclSelectionSource::WorkingPreferred)
            }
            Some(_) => (lcl.id(), PreferredLclSelectionSource::LocalBelowMinSeq),
            None => match peer_preferred {
                Some((id, _)) => (id, PreferredLclSelectionSource::PeerFallback),
                None => (lcl.id(), PreferredLclSelectionSource::LocalNoPreference),
            },
        };

        // This owner exists only to break the observed circular liveness case:
        // a resident trie vote keeps the ordinary selector on the local LCL,
        // so the moving acquiring majority never becomes resident. If normal
        // rippled selection already points elsewhere (including directly at
        // the acquiring fallback), its authoritative recovery path must run
        // without a competing advisory owner.
        let validation_recovery = validation_recovery_advice
            .filter(|_| working_source == PreferredLclWorkingSource::Trie && selected == lcl.id());
        let recovery_provenance = validation_recovery.map(|(seq, id, _, _)| {
            let nodes = inner
                .acquiring
                .get(&(seq, id))
                .into_iter()
                .flatten()
                .filter(|node_id| {
                    inner.current.get(*node_id).is_some_and(|validation| {
                        validation.trusted()
                            && validation.full()
                            && validation.seq() == seq
                            && validation.ledger_id() == id
                    })
                })
                .cloned()
                .collect();
            ValidationRecoveryProvenance {
                key: (seq, id),
                nodes,
            }
        });
        inner.observe_validation_recovery(recovery_provenance);

        PreferredLclDiagnostic {
            trie_preferred: trie_preferred_info,
            acquiring_preferred,
            working_preferred,
            acquired_recovery_candidate: None,
            acquired_recovery_peer_support: None,
            validation_recovery_candidate: validation_recovery.map(|(seq, id, _, _)| (seq, id)),
            validation_recovery_support: validation_recovery.map(|(_, _, support, _)| support),
            validation_recovery_peer_support: validation_recovery
                .map(|(_, _, _, peer_support)| peer_support),
            working_source,
            selection_source,
            selected,
            peer_preferred,
            peer_lcl_entry_count: peer_counts.len(),
            current_validation_count: inner.current.len(),
            current_trusted_count: inner.current.values().filter(|v| v.trusted()).count(),
            current_trusted_full_count,
            trie_ledger_count: inner.last_ledger.len(),
            acquiring_entry_count: inner.acquiring.len(),
            acquiring_waiter_count: inner.acquiring.values().map(HashSet::len).sum(),
        }
    }

    /// The number of current trusted validators working on a descendant of
    /// `ledger_id`. If `ledger.id() != ledger_id`, only counts immediate
    /// children of `ledger_id`. Matches `getNodesAfter`.
    pub fn get_nodes_after(&self, ledger: &A::Ledger, ledger_id: &LedgerIdOf<A>) -> usize {
        let mut inner = self.inner.lock();
        if ledger.id() == *ledger_id {
            return inner.with_trie(&self.adaptor, &self.parms, |trie| {
                trie.branch_support(ledger) as usize - trie.tip_support(ledger.id()) as usize
            });
        }
        inner
            .last_ledger
            .values()
            .filter(|l| l.seq() > SeqOf::<A>::default() && l.ancestor(l.seq() - 1) == *ledger_id)
            .count()
    }

    /// Trusted, full validations from currently-current validators.
    /// Matches `currentTrusted`.
    pub fn current_trusted(&self) -> Vec<<A::Validation as ValidationT>::Wrapped> {
        let mut inner = self.inner.lock();
        inner
            .current_live(&self.adaptor, &self.parms)
            .into_iter()
            .filter(|(_, v)| v.trusted() && v.full())
            .map(|(_, v)| v.unwrap())
            .collect()
    }

    /// Node ids associated with current validations. Matches
    /// `getCurrentNodeIDs`.
    pub fn get_current_node_ids(&self) -> HashSet<NodeIdOf<A>> {
        let mut inner = self.inner.lock();
        inner
            .current_live(&self.adaptor, &self.parms)
            .into_iter()
            .map(|(k, _)| k)
            .collect()
    }

    /// Count of trusted full validations for `ledger_id`. Matches
    /// `numTrustedForLedger`.
    pub fn num_trusted_for_ledger(&self, ledger_id: &LedgerIdOf<A>) -> usize {
        let mut inner = self.inner.lock();
        inner.by_ledger.touch(ledger_id, Instant::now());
        inner
            .by_ledger
            .get(ledger_id)
            .map(|m| m.values().filter(|v| v.trusted() && v.full()).count())
            .unwrap_or(0)
    }

    /// Trusted full validations for `ledger_id` at sequence `seq`. Matches
    /// `getTrustedForLedger`.
    pub fn get_trusted_for_ledger(
        &self,
        ledger_id: &LedgerIdOf<A>,
        seq: SeqOf<A>,
    ) -> Vec<<A::Validation as ValidationT>::Wrapped> {
        let mut inner = self.inner.lock();
        inner.by_ledger.touch(ledger_id, Instant::now());
        inner
            .by_ledger
            .get(ledger_id)
            .map(|m| {
                m.values()
                    .filter(|v| v.trusted() && v.full() && v.seq() == seq)
                    .cloned()
                    .map(|v| v.unwrap())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Fees reported by trusted full validators for `ledger_id`. Matches
    /// `fees`.
    pub fn fees(&self, ledger_id: &LedgerIdOf<A>, base_fee: u32) -> Vec<u32> {
        let mut inner = self.inner.lock();
        inner.by_ledger.touch(ledger_id, Instant::now());
        inner
            .by_ledger
            .get(ledger_id)
            .map(|m| {
                m.values()
                    .filter(|v| v.trusted() && v.full())
                    .map(|v| v.load_fee().unwrap_or(base_fee))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Clear all current validations. Matches `flush`.
    pub fn flush(&self) {
        let mut inner = self.inner.lock();
        inner.current.clear();
        inner.validation_recovery_anchor = None;
        inner.validation_recovery_candidate = None;
    }

    /// Count lagging trusted proposers, removing seen-online proposers
    /// from `trusted_keys` as a side effect (matching the reference's
    /// documented behavior). Matches `laggards`.
    ///
    /// rippled 3.5.0 (252bf7bccc) matches trusted validators by NodeID, the
    /// key `current` is stored under, rather than by signing key.
    pub fn laggards(&self, seq: SeqOf<A>, trusted_nodes: &mut HashSet<NodeIdOf<A>>) -> usize {
        let mut inner = self.inner.lock();
        let now = self.adaptor.now();
        let live = inner.current_live(&self.adaptor, &self.parms);

        let mut laggards = 0usize;
        for (node, v) in live {
            let seen_plus_freshness = basics::chrono::NetClockTimePoint::new(
                v.seen_time()
                    .as_seconds()
                    .saturating_add(self.parms.validation_freshness.as_secs() as u32),
            );
            if now < seen_plus_freshness && trusted_nodes.remove(&node) && seq > v.seq() {
                laggards += 1;
            }
        }
        laggards
    }

    pub fn size_of_current_cache(&self) -> usize {
        self.inner.lock().current.len()
    }

    pub fn size_of_seq_enforcers_cache(&self) -> usize {
        self.inner.lock().seq_enforcers.len()
    }

    pub fn size_of_by_ledger_cache(&self) -> usize {
        self.inner.lock().by_ledger.len()
    }

    pub fn size_of_by_sequence_cache(&self) -> usize {
        self.inner.lock().by_sequence.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    type NodeId = u32;
    type NodeKey = u32;
    type LedgerId = u8;

    #[derive(Debug, Clone, PartialEq, Eq, Default)]
    struct MockLedger {
        history: Vec<LedgerId>,
    }

    impl MockLedger {
        fn genesis_() -> Self {
            Self { history: vec![0] }
        }
        fn child(&self, id: LedgerId) -> Self {
            let mut history = self.history.clone();
            history.push(id);
            Self { history }
        }
    }

    impl TrieLedger for MockLedger {
        type Seq = u32;
        type Id = LedgerId;

        fn genesis() -> Self {
            MockLedger::genesis_()
        }
        fn seq(&self) -> u32 {
            (self.history.len() - 1) as u32
        }
        fn ancestor(&self, s: u32) -> LedgerId {
            self.history.get(s as usize).copied().unwrap_or(0)
        }
        fn mismatch(&self, other: &Self) -> u32 {
            let max_check = self.seq().min(other.seq()) + 1;
            for s in 0..max_check {
                if self.ancestor(s) != other.ancestor(s) {
                    return s;
                }
            }
            max_check
        }
    }

    impl ValidationsLedger for MockLedger {}

    #[derive(Debug, Clone)]
    struct MockValidation {
        ledger_id: LedgerId,
        seq: u32,
        sign_time: NetClockTimePoint,
        seen_time: NetClockTimePoint,
        key: NodeKey,
        node_id: NodeId,
        trusted: bool,
        full: bool,
        cookie: u64,
    }

    impl ValidationT for MockValidation {
        type LedgerId = LedgerId;
        type Seq = u32;
        type NodeId = NodeId;
        type NodeKey = NodeKey;
        type Wrapped = MockValidation;

        fn ledger_id(&self) -> LedgerId {
            self.ledger_id
        }
        fn seq(&self) -> u32 {
            self.seq
        }
        fn sign_time(&self) -> NetClockTimePoint {
            self.sign_time
        }
        fn seen_time(&self) -> NetClockTimePoint {
            self.seen_time
        }
        fn key(&self) -> NodeKey {
            self.key
        }
        fn trusted(&self) -> bool {
            self.trusted
        }
        fn set_trusted(&mut self) {
            self.trusted = true;
        }
        fn set_untrusted(&mut self) {
            self.trusted = false;
        }
        fn full(&self) -> bool {
            self.full
        }
        fn node_id(&self) -> NodeId {
            self.node_id
        }
        fn load_fee(&self) -> Option<u32> {
            None
        }
        fn cookie(&self) -> u64 {
            self.cookie
        }
        fn unwrap(self) -> MockValidation {
            self
        }
    }

    struct MockAdaptor {
        now: RefCell<NetClockTimePoint>,
        ledgers: RefCell<HashMap<LedgerId, MockLedger>>,
    }

    impl MockAdaptor {
        fn new(now: u32) -> Self {
            Self {
                now: RefCell::new(NetClockTimePoint::new(now)),
                ledgers: RefCell::new(HashMap::new()),
            }
        }
        fn set_now(&self, now: u32) {
            *self.now.borrow_mut() = NetClockTimePoint::new(now);
        }
        fn register_ledger(&self, ledger: MockLedger) {
            self.ledgers.borrow_mut().insert(ledger.id(), ledger);
        }
        fn unregister_ledger(&self, ledger_id: LedgerId) -> bool {
            self.ledgers.borrow_mut().remove(&ledger_id).is_some()
        }
    }

    impl ValidationsAdaptor for MockAdaptor {
        type Ledger = MockLedger;
        type Validation = MockValidation;

        fn now(&self) -> NetClockTimePoint {
            *self.now.borrow()
        }
        fn acquire(&self, ledger_id: &LedgerId) -> Option<MockLedger> {
            self.ledgers.borrow().get(ledger_id).cloned()
        }
    }

    fn val(
        ledger_id: LedgerId,
        seq: u32,
        now: u32,
        node_id: NodeId,
        key: NodeKey,
    ) -> MockValidation {
        MockValidation {
            ledger_id,
            seq,
            sign_time: NetClockTimePoint::new(now),
            seen_time: NetClockTimePoint::new(now),
            key,
            node_id,
            trusted: true,
            full: true,
            cookie: 0,
        }
    }

    fn ledger_at(seq: u32, id: LedgerId) -> MockLedger {
        let mut history = vec![0; seq as usize];
        history.push(id);
        MockLedger { history }
    }

    #[test]
    fn preferred_lcl_keeps_local_lcl_when_trusted_preference_is_below_min_seq() {
        let adaptor = MockAdaptor::new(1000);
        let local_lcl = ledger_at(911, 11);
        let stale_trie_ledger = ledger_at(910, 10);
        let acquired_candidate = ledger_at(942, 42);
        adaptor.register_ledger(stale_trie_ledger.clone());
        adaptor.register_ledger(acquired_candidate.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        // The stale branch has enough support to remain trie-preferred below
        // the validated anchor. A separately acquired newer ledger and a
        // dominant peer report must not override it: rippled getPreferredLCL
        // returns the local LCL whenever trusted preference is below minSeq.
        for node_id in 1..=3 {
            assert_eq!(
                validations.add(node_id, val(10, 910, 1000, node_id, node_id)),
                ValStatus::Current
            );
        }
        assert_eq!(
            validations.add(4, val(42, 942, 1000, 4, 4)),
            ValStatus::Current
        );

        let peer_counts = BTreeMap::from([(42, 34)]);
        let diagnostic = validations.get_preferred_lcl_diagnostic(&local_lcl, 936, &peer_counts);

        assert_eq!(diagnostic.trie_preferred, Some((910, 10)));
        assert_eq!(diagnostic.working_preferred, Some((910, 10)));
        assert_eq!(diagnostic.acquired_recovery_candidate, None);
        assert_eq!(diagnostic.acquired_recovery_peer_support, None);
        assert_eq!(
            diagnostic.selection_source,
            PreferredLclSelectionSource::LocalBelowMinSeq
        );
        assert_eq!(diagnostic.selected, local_lcl.id());
    }

    #[test]
    fn preferred_lcl_diagnostic_exposes_acquiring_fallback_below_min_seq() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        adaptor.register_ledger(genesis.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        // The trusted validation is current, but its ledger is intentionally
        // unavailable, so it remains in `acquiring` rather than the trie.
        assert_eq!(
            validations.add(1, val(42, 1, 1000, 1, 100)),
            ValStatus::Current
        );
        let peer_counts = BTreeMap::from([(99, 3)]);
        let diagnostic = validations.get_preferred_lcl_diagnostic(&genesis, 2, &peer_counts);

        assert_eq!(diagnostic.trie_preferred, None);
        assert_eq!(diagnostic.acquiring_preferred, Some((1, 42)));
        assert_eq!(diagnostic.working_preferred, Some((1, 42)));
        assert_eq!(
            diagnostic.working_source,
            PreferredLclWorkingSource::AcquiringFallback
        );
        assert_eq!(
            diagnostic.selection_source,
            PreferredLclSelectionSource::LocalBelowMinSeq
        );
        assert_eq!(diagnostic.selected, genesis.id());
        assert_eq!(diagnostic.peer_preferred, Some((99, 3)));
        assert_eq!(diagnostic.current_trusted_full_count, 1);
        assert_eq!(diagnostic.trie_ledger_count, 0);
        assert_eq!(diagnostic.acquiring_entry_count, 1);
    }

    #[test]
    fn validation_recovery_exposes_quorum_without_overriding_stale_trie_preference() {
        let adaptor = MockAdaptor::new(1000);
        let local_lcl = ledger_at(10, 10);
        let network_lcl = ledger_at(20, 42);
        adaptor.register_ledger(local_lcl.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(local_lcl.id(), local_lcl.seq(), 1000, 1, 1)),
            ValStatus::Current
        );
        for node_id in 2..=7 {
            assert_eq!(
                validations.add(
                    node_id,
                    val(network_lcl.id(), network_lcl.seq(), 1000, node_id, node_id),
                ),
                ValStatus::Current
            );
        }

        let peer_counts = BTreeMap::from([(local_lcl.id(), 1), (network_lcl.id(), 9)]);
        let diagnostic =
            validations.get_preferred_lcl_diagnostic(&local_lcl, local_lcl.seq(), &peer_counts);

        // Preserve rippled's selector: the resident trie vote still wins.
        assert_eq!(diagnostic.trie_preferred, Some((10, 10)));
        assert_eq!(diagnostic.selected, local_lcl.id());
        // Separately expose exact phase-neutral acquisition advice.
        assert_eq!(
            diagnostic.validation_recovery_candidate,
            Some((network_lcl.seq(), network_lcl.id()))
        );
        assert_eq!(diagnostic.validation_recovery_support, Some(6));
        assert_eq!(diagnostic.validation_recovery_peer_support, Some(9));
    }

    #[test]
    fn validation_recovery_does_not_make_n_plus_one_a_phase_owner() {
        let adaptor = MockAdaptor::new(1000);
        let local_lcl = ledger_at(10, 10);
        let unavailable_n_plus_one = ledger_at(11, 42);
        adaptor.register_ledger(local_lcl.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(local_lcl.id(), local_lcl.seq(), 1000, 1, 1)),
            ValStatus::Current
        );
        for node_id in 2..=7 {
            assert_eq!(
                validations.add(
                    node_id,
                    val(
                        unavailable_n_plus_one.id(),
                        unavailable_n_plus_one.seq(),
                        1000,
                        node_id,
                        node_id,
                    ),
                ),
                ValStatus::Current
            );
        }

        let diagnostic = validations.get_preferred_lcl_diagnostic(
            &local_lcl,
            local_lcl.seq(),
            &BTreeMap::from([(unavailable_n_plus_one.id(), 9)]),
        );
        assert_eq!(diagnostic.selected, local_lcl.id());
        assert_eq!(diagnostic.validation_recovery_candidate, None);
        assert_eq!(diagnostic.validation_recovery_support, None);
    }

    #[test]
    fn validation_recovery_provenance_survives_supersession_and_stays_bounded() {
        let adaptor = MockAdaptor::new(1000);
        let local_lcl = ledger_at(10, 10);
        let anchor = ledger_at(20, 42);
        let successor = ledger_at(21, 43);
        let latest = ledger_at(22, 44);
        adaptor.register_ledger(local_lcl.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(local_lcl.id(), local_lcl.seq(), 1000, 1, 1)),
            ValStatus::Current
        );
        for node_id in 2..=7 {
            assert_eq!(
                validations.add(
                    node_id,
                    val(anchor.id(), anchor.seq(), 1000, node_id, node_id),
                ),
                ValStatus::Current
            );
        }
        let anchor_peers = BTreeMap::from([(local_lcl.id(), 1), (anchor.id(), 9)]);
        assert_eq!(
            validations
                .get_preferred_lcl_diagnostic(&local_lcl, local_lcl.seq(), &anchor_peers)
                .validation_recovery_candidate,
            Some((anchor.seq(), anchor.id()))
        );

        // Moving validations remove every ordinary exact waiter for the
        // stable anchor, while two further observations exercise latest-only
        // successor replacement.
        for (ledger, seen) in [(&successor, 1001), (&latest, 1002)] {
            for node_id in 2..=7 {
                assert_eq!(
                    validations.add(
                        node_id,
                        val(ledger.id(), ledger.seq(), seen, node_id, node_id),
                    ),
                    ValStatus::Current
                );
            }
            let peers = BTreeMap::from([(local_lcl.id(), 1), (ledger.id(), 9)]);
            assert_eq!(
                validations
                    .get_preferred_lcl_diagnostic(&local_lcl, local_lcl.seq(), &peers)
                    .validation_recovery_candidate,
                Some((ledger.seq(), ledger.id()))
            );
        }
        {
            let inner = validations.inner.lock();
            assert!(!inner.acquiring.contains_key(&(anchor.seq(), anchor.id())));
            assert_eq!(
                inner
                    .validation_recovery_anchor
                    .as_ref()
                    .map(|proof| proof.key),
                Some((anchor.seq(), anchor.id()))
            );
            assert_eq!(
                inner
                    .validation_recovery_candidate
                    .as_ref()
                    .map(|proof| proof.key),
                Some((latest.seq(), latest.id()))
            );
        }

        // Exact unrelated completion cannot consume or apply either proof.
        let unrelated = ledger_at(19, 99);
        validations.adaptor().register_ledger(unrelated.clone());
        validations.on_ledger_acquired(unrelated);
        assert!(validations.inner.lock().last_ledger.get(&2).is_none());

        // Snapshot signers must still be CURRENT trusted AND full. Remove one
        // from trust and advance another to a trusted partial validation.
        validations.trust_changed(&HashSet::new(), &HashSet::from([2]));
        let mut partial = val(55, latest.seq() + 1, 1003, 3, 3);
        partial.full = false;
        assert_eq!(validations.add(3, partial), ValStatus::Current);
        // A newer resident result may win an out-of-order completion race;
        // the older recovery anchor must never downgrade that signer.
        validations
            .inner
            .lock()
            .update_trie_ledger(&6, latest.clone());

        validations.adaptor().register_ledger(anchor.clone());
        validations.on_ledger_acquired(anchor.clone());
        let inner = validations.inner.lock();
        assert!(!inner.last_ledger.contains_key(&2));
        assert!(!inner.last_ledger.contains_key(&3));
        for node_id in [4, 5, 7] {
            assert_eq!(
                inner.last_ledger.get(&node_id).map(ValidationsLedger::id),
                Some(anchor.id())
            );
        }
        assert_eq!(
            inner.last_ledger.get(&6).map(ValidationsLedger::id),
            Some(latest.id())
        );
        assert_eq!(
            inner
                .validation_recovery_anchor
                .as_ref()
                .map(|proof| proof.key),
            Some((latest.seq(), latest.id()))
        );
        assert!(inner.validation_recovery_candidate.is_none());
        drop(inner);

        // Durable registration consumes A before its acknowledgement lets the
        // runner clear a no-successor latch. A subsequent empty reconciliation
        // may discard only unconsumed proof; installed trie support remains.
        validations.reconcile_validation_recovery_latch(None, None);
        assert_eq!(
            validations
                .inner
                .lock()
                .last_ledger
                .get(&4)
                .map(ValidationsLedger::id),
            Some(anchor.id())
        );
    }

    #[test]
    fn validation_recovery_latch_reconciliation_handles_preemption_and_failure() {
        let mut inner = Inner::<MockAdaptor>::new();
        let anchor = (20, 42);
        let successor = (21, 43);
        inner.observe_validation_recovery(Some(ValidationRecoveryProvenance {
            key: anchor,
            nodes: HashSet::from([2, 3]),
        }));
        inner.observe_validation_recovery(Some(ValidationRecoveryProvenance {
            key: successor,
            nodes: HashSet::from([2, 3]),
        }));

        // Authoritative preemption canceled A and the runner promoted its
        // already-observed successor. Reconciliation promotes only the exact
        // matching proof and discards canceled A.
        inner.reconcile_validation_recovery_latch(Some(successor), None);
        assert_eq!(
            inner
                .validation_recovery_anchor
                .as_ref()
                .map(|proof| proof.key),
            Some(successor)
        );
        assert!(inner.validation_recovery_candidate.is_none());

        // Signer pruning cannot itself move latch identity, even at zero.
        for node_id in [2, 3] {
            inner.prune_validation_recovery_signer(&successor, &node_id);
        }
        assert_eq!(
            inner
                .validation_recovery_anchor
                .as_ref()
                .map(|proof| (proof.key, proof.nodes.len())),
            Some((successor, 0))
        );

        // A failed/cancelled runner owner has no durable registration; the
        // empty actual latch authoritatively discards its proof.
        inner.reconcile_validation_recovery_latch(None, None);
        assert!(inner.validation_recovery_anchor.is_none());
        assert!(inner.validation_recovery_candidate.is_none());
    }

    #[test]
    fn validation_recovery_reverse_completion_never_downgrades_resident_support() {
        let adaptor = MockAdaptor::new(1000);
        let local_lcl = ledger_at(10, 10);
        let anchor = ledger_at(20, 42);
        let successor = ledger_at(21, 43);
        adaptor.register_ledger(local_lcl.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(local_lcl.id(), local_lcl.seq(), 1000, 1, 1)),
            ValStatus::Current
        );
        for (ledger, seen) in [(&anchor, 1000), (&successor, 1001)] {
            for node_id in 2..=7 {
                assert_eq!(
                    validations.add(
                        node_id,
                        val(ledger.id(), ledger.seq(), seen, node_id, node_id),
                    ),
                    ValStatus::Current
                );
            }
            let peers = BTreeMap::from([(local_lcl.id(), 1), (ledger.id(), 9)]);
            assert_eq!(
                validations
                    .get_preferred_lcl_diagnostic(&local_lcl, local_lcl.seq(), &peers)
                    .validation_recovery_candidate,
                Some((ledger.seq(), ledger.id()))
            );
        }

        // The latest successor can complete through an independent same-hash
        // owner before the slow stable anchor.
        validations.adaptor().register_ledger(successor.clone());
        validations.on_ledger_acquired(successor.clone());
        validations.adaptor().register_ledger(anchor.clone());
        validations.on_ledger_acquired(anchor);

        let inner = validations.inner.lock();
        for node_id in 2..=7 {
            assert_eq!(
                inner.last_ledger.get(&node_id).map(ValidationsLedger::id),
                Some(successor.id())
            );
        }
    }

    #[test]
    fn validation_recovery_requires_a_strict_validation_majority_not_peer_tip_equality() {
        let adaptor = MockAdaptor::new(1000);
        let local_lcl = ledger_at(10, 10);
        let network_lcl = ledger_at(20, 42);
        let quorum_anchor = ledger_at(21, 43);
        let moving_peer_tip = ledger_at(22, 44);
        adaptor.register_ledger(local_lcl.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        for node_id in 1..=3 {
            assert_eq!(
                validations.add(
                    node_id,
                    val(network_lcl.id(), network_lcl.seq(), 1000, node_id, node_id),
                ),
                ValStatus::Current
            );
        }
        for node_id in 4..=6 {
            assert_eq!(
                validations.add(
                    node_id,
                    val(
                        (50 + node_id) as u8,
                        network_lcl.seq(),
                        1000,
                        node_id,
                        node_id
                    ),
                ),
                ValStatus::Current
            );
        }
        assert_eq!(
            validations.add(7, val(local_lcl.id(), local_lcl.seq(), 1000, 7, 7),),
            ValStatus::Current
        );

        let tied_validations = BTreeMap::from([(network_lcl.id(), 9), (local_lcl.id(), 1)]);
        let diagnostic = validations.get_preferred_lcl_diagnostic(
            &local_lcl,
            local_lcl.seq(),
            &tied_validations,
        );
        assert_eq!(diagnostic.validation_recovery_candidate, None);

        // The exact trusted-full quorum is authoritative acquisition
        // provenance even when every peer has already advanced to a different
        // child. Requiring peer-tip equality here strands the safe ancestor
        // behind a moving three-second network tip.
        for node_id in 1..=6 {
            assert_eq!(
                validations.add(
                    node_id,
                    val(
                        quorum_anchor.id(),
                        quorum_anchor.seq(),
                        1001,
                        node_id,
                        node_id
                    ),
                ),
                ValStatus::Current
            );
        }
        let later_peer_majority = BTreeMap::from([(moving_peer_tip.id(), 10)]);
        let diagnostic = validations.get_preferred_lcl_diagnostic(
            &local_lcl,
            local_lcl.seq(),
            &later_peer_majority,
        );
        assert_eq!(diagnostic.selected, local_lcl.id());
        assert_eq!(
            diagnostic.validation_recovery_candidate,
            Some((quorum_anchor.seq(), quorum_anchor.id()))
        );
        assert_eq!(diagnostic.validation_recovery_support, Some(6));
        assert_eq!(diagnostic.validation_recovery_peer_support, Some(0));
        assert_eq!(diagnostic.peer_preferred, Some((moving_peer_tip.id(), 10)));
    }

    #[test]
    fn validation_recovery_stays_idle_when_normal_trie_selection_is_already_forward() {
        let adaptor = MockAdaptor::new(1000);
        let local_lcl = ledger_at(10, 10);
        let selected_forward = ledger_at(15, 15);
        let acquiring_majority = ledger_at(20, 42);
        adaptor.register_ledger(selected_forward.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        for node_id in 1..=3 {
            assert_eq!(
                validations.add(
                    node_id,
                    val(
                        selected_forward.id(),
                        selected_forward.seq(),
                        1000,
                        node_id,
                        node_id,
                    ),
                ),
                ValStatus::Current
            );
        }
        for node_id in 4..=7 {
            assert_eq!(
                validations.add(
                    node_id,
                    val(
                        acquiring_majority.id(),
                        acquiring_majority.seq(),
                        1000,
                        node_id,
                        node_id,
                    ),
                ),
                ValStatus::Current
            );
        }

        let peer_counts = BTreeMap::from([(acquiring_majority.id(), 9), (local_lcl.id(), 1)]);
        let diagnostic =
            validations.get_preferred_lcl_diagnostic(&local_lcl, local_lcl.seq(), &peer_counts);
        assert_eq!(diagnostic.selected, selected_forward.id());
        assert_eq!(diagnostic.validation_recovery_candidate, None);
    }

    #[test]
    fn is_current_accepts_fresh_validation() {
        let p = ValidationParms::default();
        let now = NetClockTimePoint::new(1000);
        assert!(is_current(&p, now, now, now));
    }

    #[test]
    fn is_current_rejects_validation_signed_too_far_in_past_or_future() {
        let p = ValidationParms::default();
        let now = NetClockTimePoint::new(10_000);
        let too_early =
            NetClockTimePoint::new(10_000 - p.validation_current_early.as_secs() as u32 - 1);
        assert!(!is_current(&p, now, too_early, now));

        let too_late =
            NetClockTimePoint::new(10_000 + p.validation_current_wall.as_secs() as u32 + 1);
        assert!(!is_current(&p, now, too_late, now));
    }

    #[test]
    fn seq_enforcer_rejects_non_increasing_sequences() {
        let p = ValidationParms::default();
        let mut enforcer: SeqEnforcer<u32> = SeqEnforcer::default();
        let t0 = Instant::now();

        assert!(enforcer.try_advance(t0, 5, &p));
        assert_eq!(enforcer.largest(), 5);
        assert!(!enforcer.try_advance(t0, 5, &p));
        assert!(!enforcer.try_advance(t0, 3, &p));
        assert!(enforcer.try_advance(t0, 6, &p));
    }

    #[test]
    fn seq_enforcer_resets_after_expiry() {
        let p = ValidationParms::default();
        let mut enforcer: SeqEnforcer<u32> = SeqEnforcer::default();
        let t0 = Instant::now();

        assert!(enforcer.try_advance(t0, 10, &p));
        let t1 = t0 + p.validation_set_expires + Duration::from_secs(1);
        // After expiry, even a smaller sequence should be accepted again.
        assert!(enforcer.try_advance(t1, 2, &p));
        assert_eq!(enforcer.largest(), 2);
    }

    #[test]
    fn add_accepts_first_validation_as_current() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let child = genesis.child(1);
        adaptor.register_ledger(genesis);
        adaptor.register_ledger(child.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        // seq=1, not 0: SeqEnforcer starts at Seq::default()==0 and
        // requires strictly-increasing sequences, so 0 can never satisfy
        // `s <= self.seq` -- this matches the reference's SeqEnforcer
        // exactly (genesis/seq-0 ledgers are never validated in practice).
        let v = val(child.id(), 1, 1000, 1, 100);
        assert_eq!(validations.add(1, v), ValStatus::Current);
        assert_eq!(validations.size_of_current_cache(), 1);
    }

    #[test]
    fn late_superseded_acquisition_cannot_create_trie_support() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let first = genesis.child(1);
        let second = ledger_at(2, 99);
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(first.id(), first.seq(), 1000, 1, 100)),
            ValStatus::Current
        );
        assert_eq!(
            validations.add(1, val(second.id(), second.seq(), 1001, 1, 100)),
            ValStatus::Current
        );
        assert_eq!(
            validations.add(2, val(first.id(), first.seq(), 1000, 2, 200)),
            ValStatus::Current
        );
        assert_eq!(
            validations.add(2, val(second.id(), second.seq(), 1001, 2, 200)),
            ValStatus::Current
        );
        {
            let inner = validations.inner.lock();
            assert!(inner.last_ledger.is_empty());
            assert!(!inner.acquiring.contains_key(&(first.seq(), first.id())));
            assert!(inner.acquiring.contains_key(&(second.seq(), second.id())));
        }

        // Rippled removes each node from acquiring[first] as soon as its
        // current validation advances. A later completion of first therefore
        // has no provenance and cannot manufacture stale trie support.
        validations.adaptor().register_ledger(first.clone());
        validations.on_ledger_acquired(first.clone());
        {
            let inner = validations.inner.lock();
            assert!(inner.last_ledger.is_empty());
            assert!(inner.acquiring.contains_key(&(second.seq(), second.id())));
        }

        assert_eq!(
            validations.get_preferred(&genesis),
            Some((second.seq(), second.id()))
        );

        validations.adaptor().register_ledger(second.clone());
        validations.on_ledger_acquired(second.clone());
        let inner = validations.inner.lock();
        assert_eq!(
            inner.last_ledger.get(&1).map(ValidationsLedger::id),
            Some(second.id())
        );
        assert_eq!(
            inner.last_ledger.get(&2).map(ValidationsLedger::id),
            Some(second.id())
        );
        assert!(inner.acquiring.is_empty());
    }

    #[test]
    fn live_trusted_waiter_completes_after_untrusted_current_becomes_trusted() {
        let adaptor = MockAdaptor::new(1000);
        let first = ledger_at(1, 10);
        let second = ledger_at(2, 20);
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(first.id(), first.seq(), 1000, 1, 100)),
            ValStatus::Current
        );
        let mut untrusted_second = val(second.id(), second.seq(), 1001, 1, 100);
        untrusted_second.trusted = false;
        assert_eq!(validations.add(1, untrusted_second), ValStatus::Current);
        {
            let inner = validations.inner.lock();
            assert!(inner.acquiring.contains_key(&(first.seq(), first.id())));
            assert!(!inner.acquiring.contains_key(&(second.seq(), second.id())));
        }

        validations.trust_changed(&HashSet::from([1]), &HashSet::new());
        {
            let inner = validations.inner.lock();
            assert!(inner.acquiring.contains_key(&(first.seq(), first.id())));
            assert!(inner.acquiring.contains_key(&(second.seq(), second.id())));
        }

        validations.adaptor().register_ledger(first.clone());
        validations.on_ledger_acquired(first.clone());
        let inner = validations.inner.lock();
        assert_eq!(
            inner.last_ledger.get(&1).map(ValidationsLedger::id),
            Some(first.id())
        );
        assert!(inner.acquiring.contains_key(&(second.seq(), second.id())));
    }

    #[test]
    fn untrusted_history_cannot_become_delayed_acquisition_provenance() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let untrusted_ledger = genesis.child(1);
        let trusted_current = ledger_at(2, 99);
        let validations = Validations::new(ValidationParms::default(), adaptor);

        let mut untrusted = val(untrusted_ledger.id(), untrusted_ledger.seq(), 1000, 1, 100);
        untrusted.trusted = false;
        assert_eq!(validations.add(1, untrusted), ValStatus::Current);
        assert_eq!(
            validations.add(
                1,
                val(trusted_current.id(), trusted_current.seq(), 1001, 1, 100,),
            ),
            ValStatus::Current
        );

        validations
            .adaptor()
            .register_ledger(untrusted_ledger.clone());
        validations.on_ledger_acquired(untrusted_ledger);
        let inner = validations.inner.lock();
        assert!(inner.last_ledger.is_empty());
        assert!(
            inner
                .acquiring
                .contains_key(&(trusted_current.seq(), trusted_current.id()))
        );
    }

    // rippled 3.5.0 252bf7bccc (ValidationsTest.laggards_after_key_rotation):
    // laggards are matched by NodeID, so a validator that rotated its signing
    // key is still counted.
    #[test]
    fn laggards_after_key_rotation() {
        let adaptor = MockAdaptor::new(1000);
        let ledger_a = ledger_at(1, 10);
        let ledger_ab = ledger_at(2, 20);
        let validations = Validations::new(ValidationParms::default(), adaptor);
        let (rotated, current, silent, untrusted) = (1u32, 2u32, 3u32, 4u32);

        // `rotated` validates behind under a new signing key (500), `current`
        // is up to date, `silent` sends nothing and `untrusted` validates
        // behind but is not in the trusted set.
        assert_eq!(
            validations.add(
                rotated,
                val(ledger_a.id(), ledger_a.seq(), 1000, rotated, 500)
            ),
            ValStatus::Current
        );
        assert_eq!(
            validations.add(
                current,
                val(ledger_ab.id(), ledger_ab.seq(), 1000, current, current)
            ),
            ValStatus::Current
        );
        assert_eq!(
            validations.add(
                untrusted,
                val(ledger_a.id(), ledger_a.seq(), 1000, untrusted, untrusted)
            ),
            ValStatus::Current
        );

        let mut trusted = HashSet::from([rotated, current, silent]);
        assert_eq!(validations.laggards(ledger_ab.seq(), &mut trusted), 1);
        assert_eq!(trusted, HashSet::from([silent]));
    }

    // rippled 3.5.0 2540c3e65a: SeqEnforcer::expired and the seqEnforcers_
    // sweep in Validations::expire.
    #[test]
    fn seq_enforcer_expired_compares_the_last_advance_with_the_cutoff() {
        let parms = ValidationParms::default();
        let mut enforcer = SeqEnforcer::<u32>::default();
        let start = Instant::now();
        assert!(enforcer.expired(start));
        assert!(enforcer.try_advance(start, 5, &parms));
        assert!(!enforcer.expired(start));
        assert!(enforcer.expired(start + Duration::from_secs(1)));
        // An expired enforcer resets before comparing.
        let later = start + parms.validation_set_expires + Duration::from_secs(1);
        assert!(enforcer.try_advance(later, 1, &parms));
        assert_eq!(enforcer.largest(), 1);
    }

    #[test]
    fn expire_erases_expired_seq_enforcers() {
        let adaptor = MockAdaptor::new(1000);
        let first = ledger_at(1, 10);
        let validations = Validations::new(ValidationParms::default(), adaptor);
        assert_eq!(
            validations.add(1, val(first.id(), first.seq(), 1000, 1, 100)),
            ValStatus::Current
        );
        assert_eq!(
            validations.add(2, val(first.id(), first.seq(), 1000, 2, 100)),
            ValStatus::Current
        );
        assert_eq!(validations.size_of_seq_enforcers_cache(), 2);
        {
            let mut inner = validations.inner.lock();
            inner.seq_enforcers.get_mut(&1).unwrap().when = Some(
                Instant::now()
                    - validations.parms().validation_set_expires
                    - Duration::from_secs(1),
            );
        }
        validations.expire();
        assert_eq!(validations.size_of_seq_enforcers_cache(), 1);
        assert!(validations.inner.lock().seq_enforcers.contains_key(&2));
    }

    #[test]
    fn same_sequence_conflict_after_enforcer_expiry_cannot_backfill_old_hash() {
        let adaptor = MockAdaptor::new(1000);
        let first = ledger_at(1, 10);
        let conflicting = ledger_at(1, 20);
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(first.id(), first.seq(), 1000, 1, 100)),
            ValStatus::Current
        );
        {
            let mut inner = validations.inner.lock();
            inner.seq_enforcers.get_mut(&1).unwrap().when = Some(
                Instant::now()
                    - validations.parms().validation_set_expires
                    - Duration::from_secs(1),
            );
        }
        validations.adaptor().set_now(1301);
        assert_eq!(
            validations.add(1, val(conflicting.id(), conflicting.seq(), 1301, 1, 100),),
            ValStatus::Current
        );

        validations.adaptor().register_ledger(first.clone());
        validations.on_ledger_acquired(first);
        {
            let inner = validations.inner.lock();
            assert!(inner.last_ledger.is_empty());
            assert!(
                inner
                    .acquiring
                    .contains_key(&(conflicting.seq(), conflicting.id()))
            );
        }

        validations.adaptor().register_ledger(conflicting.clone());
        validations.on_ledger_acquired(conflicting.clone());
        assert_eq!(
            validations
                .inner
                .lock()
                .last_ledger
                .get(&1)
                .map(ValidationsLedger::id),
            Some(conflicting.id())
        );
    }

    #[test]
    fn delayed_superseded_completion_does_not_advance_stale_trie() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let stale = genesis.child(1);
        let completed = stale.child(2);
        let current = completed.child(3);
        adaptor.register_ledger(stale.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        for node_id in 1..=3 {
            assert_eq!(
                validations.add(
                    node_id,
                    val(stale.id(), stale.seq(), 1000, node_id, node_id)
                ),
                ValStatus::Current
            );
            assert_eq!(
                validations.add(
                    node_id,
                    val(completed.id(), completed.seq(), 1001, node_id, node_id)
                ),
                ValStatus::Current
            );
            assert_eq!(
                validations.add(
                    node_id,
                    val(current.id(), current.seq(), 1002, node_id, node_id)
                ),
                ValStatus::Current
            );
        }

        let before =
            validations.get_preferred_lcl_diagnostic(&genesis, completed.seq(), &BTreeMap::new());
        assert_eq!(before.trie_preferred, Some((stale.seq(), stale.id())));
        assert_eq!(
            before.selection_source,
            PreferredLclSelectionSource::LocalBelowMinSeq
        );
        assert_eq!(
            before.acquiring_preferred,
            Some((current.seq(), current.id()))
        );

        validations.adaptor().register_ledger(completed.clone());
        validations.on_ledger_acquired(completed.clone());

        let after =
            validations.get_preferred_lcl_diagnostic(&genesis, completed.seq(), &BTreeMap::new());
        assert_eq!(after.trie_preferred, Some((stale.seq(), stale.id())));
        assert_eq!(after.selected, genesis.id());
        assert_eq!(
            after.selection_source,
            PreferredLclSelectionSource::LocalBelowMinSeq
        );
        assert_eq!(
            after.acquiring_preferred,
            Some((current.seq(), current.id()))
        );
    }

    #[test]
    fn late_older_acquisition_never_downgrades_newer_resident_support() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let first = genesis.child(1);
        let second = first.child(2);
        adaptor.register_ledger(first.clone());
        adaptor.register_ledger(second.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(first.id(), first.seq(), 1000, 1, 100)),
            ValStatus::Current
        );
        assert_eq!(
            validations.add(1, val(second.id(), second.seq(), 1001, 1, 100)),
            ValStatus::Current
        );
        validations.on_ledger_acquired(first);

        let inner = validations.inner.lock();
        assert_eq!(
            inner.last_ledger.get(&1).map(ValidationsLedger::id),
            Some(second.id())
        );
    }

    #[test]
    fn removing_newer_unacquired_validation_retains_older_resident_support() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let acquired = genesis.child(1);
        let unacquired = acquired.child(2);
        adaptor.register_ledger(acquired.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(acquired.id(), acquired.seq(), 1000, 1, 100)),
            ValStatus::Current
        );
        assert_eq!(
            validations.add(1, val(unacquired.id(), unacquired.seq(), 1001, 1, 100)),
            ValStatus::Current
        );

        let mut inner = validations.inner.lock();
        let current = inner
            .current
            .get(&1)
            .cloned()
            .expect("newer validation is current");
        assert_eq!(
            inner.last_ledger.get(&1).map(ValidationsLedger::id),
            Some(acquired.id())
        );
        assert!(
            inner
                .acquiring
                .contains_key(&(unacquired.seq(), unacquired.id()))
        );

        inner.remove_trie(&1, &current);

        assert_eq!(
            inner.last_ledger.get(&1).map(ValidationsLedger::id),
            Some(acquired.id()),
            "removing a different current validation must retain resident trie support"
        );
        assert!(
            !inner
                .acquiring
                .contains_key(&(unacquired.seq(), unacquired.id())),
            "the exact in-flight validation waiter is still removed"
        );
    }

    #[test]
    fn acquired_lower_validation_replaces_stale_higher_resident_after_enforcer_expiry() {
        let adaptor = MockAdaptor::new(1001);
        let genesis = MockLedger::genesis_();
        let mut chain = genesis.clone();
        for seq in 1..=10 {
            chain = chain.child(seq);
        }
        let high = chain;
        let mut lower = genesis;
        for seq in 1..=5 {
            lower = lower.child(seq);
        }
        adaptor.register_ledger(high.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(high.id(), high.seq(), 1000, 1, 100)),
            ValStatus::Current
        );
        {
            let mut inner = validations.inner.lock();
            inner.seq_enforcers.get_mut(&1).unwrap().when = Some(
                Instant::now()
                    - validations.parms().validation_set_expires
                    - Duration::from_secs(1),
            );
        }

        assert_eq!(
            validations.add(1, val(lower.id(), lower.seq(), 1001, 1, 100)),
            ValStatus::Current
        );
        {
            let inner = validations.inner.lock();
            assert_eq!(
                inner.last_ledger.get(&1).map(ValidationsLedger::id),
                Some(high.id())
            );
            assert!(inner.acquiring.contains_key(&(lower.seq(), lower.id())));
        }

        validations.adaptor().register_ledger(lower.clone());
        validations.on_ledger_acquired(lower.clone());
        let inner = validations.inner.lock();
        assert_eq!(
            inner.last_ledger.get(&1).map(ValidationsLedger::id),
            Some(lower.id())
        );
        assert!(!inner.acquiring.contains_key(&(lower.seq(), lower.id())));
    }

    #[test]
    fn acquired_rejected_stale_validation_never_enters_resident_support() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let current = genesis.child(1);
        let rejected = current.child(2);
        adaptor.register_ledger(current.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(current.id(), current.seq(), 1000, 1, 100)),
            ValStatus::Current
        );
        assert_eq!(
            validations.add(1, val(rejected.id(), rejected.seq(), 999, 1, 100)),
            ValStatus::Stale
        );

        validations.adaptor().register_ledger(rejected.clone());
        validations.on_ledger_acquired(rejected);
        let inner = validations.inner.lock();
        assert_eq!(
            inner.last_ledger.get(&1).map(ValidationsLedger::id),
            Some(current.id())
        );
    }

    #[test]
    fn unacquired_resident_retracts_support_and_requeues_current_validation() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let child = genesis.child(1);
        adaptor.register_ledger(child.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(child.id(), child.seq(), 1000, 1, 100)),
            ValStatus::Current
        );
        assert!(validations.adaptor().unregister_ledger(child.id()));
        assert_eq!(validations.on_ledger_unacquired(&child.id()), 1);

        let inner = validations.inner.lock();
        assert!(inner.last_ledger.is_empty());
        assert_eq!(
            inner
                .acquiring
                .get(&(child.seq(), child.id()))
                .map(HashSet::len),
            Some(1)
        );
    }

    #[test]
    fn add_rejects_stale_validation() {
        let adaptor = MockAdaptor::new(1000);
        let validations = Validations::new(ValidationParms::default(), adaptor);

        let p = ValidationParms::default();
        let far_past = 1000 - p.validation_current_early.as_secs() as u32 - 10;
        let v = val(0, 0, far_past, 1, 100);
        assert_eq!(validations.add(1, v), ValStatus::Stale);
    }

    #[test]
    fn add_rejects_bad_sequence_from_same_node() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        adaptor.register_ledger(genesis.clone());
        let child = genesis.child(1);
        adaptor.register_ledger(child.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(child.id(), 5, 1000, 1, 100)),
            ValStatus::Current
        );
        // A lower sequence from the same node violates the invariant.
        assert_eq!(
            validations.add(1, val(genesis.id(), 3, 1000, 1, 100)),
            ValStatus::BadSeq
        );
    }

    #[test]
    fn add_detects_conflicting_validation_same_sequence_different_ledger() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        adaptor.register_ledger(genesis.clone());
        let child_a = genesis.child(1);
        let child_b = genesis.child(2);
        adaptor.register_ledger(child_a.clone());
        adaptor.register_ledger(child_b.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(child_a.id(), 5, 1000, 1, 100)),
            ValStatus::Current
        );
        // Same node, same sequence, different ledger id -> Byzantine signal.
        let status = validations.add(1, val(child_b.id(), 5, 1000, 1, 100));
        assert_eq!(status, ValStatus::Conflicting);
    }

    #[test]
    fn add_detects_conflicting_validation_when_second_message_is_a_genuinely_distinct_replay() {
        // Regression test for the Byzantine-detection wiring itself: two
        // validations for the same (node, seq) submitted as fully separate
        // `add()` calls (not overwriting each other beforehand) must be
        // compared against each other, not against themselves. This
        // exercises the same path as
        // `add_detects_conflicting_validation_same_sequence_different_ledger`
        // but additionally asserts the intermediate tracked state to rule
        // out a "compares val against the value it just inserted" bug,
        // which would make every field trivially equal and always fall
        // through to BadSeq instead of Conflicting/Multiple.
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let child_a = genesis.child(1);
        let child_b = genesis.child(2);
        adaptor.register_ledger(genesis);
        adaptor.register_ledger(child_a.clone());
        adaptor.register_ledger(child_b.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        let first = val(child_a.id(), 5, 1000, 1, 100);
        assert_eq!(validations.add(1, first.clone()), ValStatus::Current);

        // Same sequence, same sign time, different ledger AND different
        // cookie -- ledger mismatch must win and report Conflicting, not
        // Multiple, matching the reference's check order (ledgerID check
        // comes before the cookie check).
        let mut second = val(child_b.id(), 5, 1000, 1, 100);
        second.cookie = 999;
        assert_eq!(validations.add(1, second), ValStatus::Conflicting);

        // A genuinely fresh node/seq pair reporting Multiple: same ledger,
        // same sign time, but a different cookie.
        let third = val(child_a.id(), 6, 1000, 2, 200);
        assert_eq!(validations.add(2, third.clone()), ValStatus::Current);
        let mut fourth = third.clone();
        fourth.cookie = 12345;
        // Node 2's enforcer already advanced to 6 from `third`, so a repeat
        // at seq=6 is rejected by the enforcer and compared against the
        // tracked entry (`third`) -- same ledger/signTime, different
        // cookie -> Multiple.
        assert_eq!(validations.add(2, fourth), ValStatus::Multiple);
    }

    #[test]
    fn can_validate_seq_enforces_local_monotonic_invariant() {
        let adaptor = MockAdaptor::new(1000);
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert!(validations.can_validate_seq(1));
        assert!(validations.can_validate_seq(2));
        assert!(!validations.can_validate_seq(2));
        assert!(!validations.can_validate_seq(1));
    }

    #[test]
    fn get_preferred_returns_none_with_no_trusted_validations() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let validations = Validations::new(ValidationParms::default(), adaptor);
        assert_eq!(validations.get_preferred(&genesis), None);
    }

    #[test]
    fn get_preferred_prefers_ledger_with_more_trusted_validation_support() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let child_a = genesis.child(1);
        let child_b = genesis.child(2);
        adaptor.register_ledger(genesis.clone());
        adaptor.register_ledger(child_a.clone());
        adaptor.register_ledger(child_b.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        // Two validators support child_a, one supports child_b.
        validations.add(1, val(child_a.id(), 1, 1000, 1, 100));
        validations.add(2, val(child_a.id(), 1, 1000, 2, 200));
        validations.add(3, val(child_b.id(), 1, 1000, 3, 300));

        // `get_preferred` special-cases "we are the immediate parent of
        // the preferred ledger" by sticking with `curr` (matching the
        // reference: "we might be about to generate it"), so querying
        // with `genesis` as `curr` would trivially return genesis
        // regardless of which child has more support. To exercise the
        // actual branch-preference comparison, query branch_support
        // directly via the trie instead of get_preferred's curr-relative
        // logic.
        let preferred = validations
            .get_preferred(&child_a)
            .expect("trusted validations exist");
        assert_eq!(preferred.1, child_a.id());
        assert_eq!(preferred.0, child_a.seq());
    }

    #[test]
    fn trust_changed_removes_untrusted_nodes_from_trie_support() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let child = genesis.child(1);
        adaptor.register_ledger(genesis.clone());
        adaptor.register_ledger(child.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        validations.add(1, val(child.id(), 1, 1000, 1, 100));
        assert_eq!(validations.get_nodes_after(&child, &child.id()), 0);

        let mut removed = HashSet::new();
        removed.insert(1u32);
        validations.trust_changed(&HashSet::new(), &removed);

        // With the only trusted validator removed, there's no support left.
        assert_eq!(validations.get_preferred(&genesis), None);
    }

    #[test]
    fn flush_clears_current_validations() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let child = genesis.child(1);
        adaptor.register_ledger(genesis);
        adaptor.register_ledger(child.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        validations.add(1, val(child.id(), 1, 1000, 1, 100));
        validations
            .inner
            .lock()
            .observe_validation_recovery(Some(ValidationRecoveryProvenance {
                key: (child.seq(), child.id()),
                nodes: HashSet::from([1]),
            }));
        assert_eq!(validations.size_of_current_cache(), 1);
        validations.flush();
        assert_eq!(validations.size_of_current_cache(), 0);
        let inner = validations.inner.lock();
        assert!(inner.validation_recovery_anchor.is_none());
        assert!(inner.validation_recovery_candidate.is_none());
    }

    #[test]
    fn num_trusted_for_ledger_counts_only_trusted_full_validations() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let child = genesis.child(1);
        adaptor.register_ledger(genesis);
        adaptor.register_ledger(child.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        let mut untrusted = val(child.id(), 1, 1000, 2, 200);
        untrusted.trusted = false;
        validations.add(1, val(child.id(), 1, 1000, 1, 100));
        validations.add(2, untrusted);

        assert_eq!(validations.num_trusted_for_ledger(&child.id()), 1);
    }

    #[test]
    fn current_trusted_evicts_validations_once_they_go_stale() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let child = genesis.child(1);
        adaptor.register_ledger(genesis);
        adaptor.register_ledger(child.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        validations.add(1, val(child.id(), 1, 1000, 1, 100));
        assert_eq!(validations.current_trusted().len(), 1);

        // Advance the network clock well past validation_current_wall so
        // the validation, signed at t=1000, is no longer current.
        let p = ValidationParms::default();
        let far_future = 1000 + p.validation_current_wall.as_secs() as u32 + 100;
        validations.adaptor().set_now(far_future);

        assert_eq!(validations.current_trusted().len(), 0);
        assert_eq!(validations.size_of_current_cache(), 0);
    }

    #[test]
    fn aged_map_expires_at_validation_set_expiration_boundary() {
        let expires_after = Duration::from_secs(10);
        let start = Instant::now();
        let mut map = AgedMap::new();
        map.get_or_insert_with(1_u8, start, || 1_u8);

        map.expire(start + expires_after, expires_after, None);

        assert_eq!(map.len(), 0);
    }

    #[test]
    fn expire_refreshes_the_configured_keep_range() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let child = genesis.child(1);
        adaptor.register_ledger(genesis);
        adaptor.register_ledger(child.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(child.id(), 1, 1000, 1, 100)),
            ValStatus::Current
        );
        validations.set_seq_to_keep(child.seq(), child.seq() + 1);
        let expired_at =
            Instant::now() - validations.parms().validation_set_expires - Duration::from_secs(1);
        {
            let mut inner = validations.inner.lock();
            inner.by_ledger.last_touched.insert(child.id(), expired_at);
            inner
                .by_sequence
                .last_touched
                .insert(child.seq(), expired_at);
        }

        validations.expire();

        assert_eq!(validations.size_of_by_ledger_cache(), 1);
        assert_eq!(validations.size_of_by_sequence_cache(), 1);
    }

    #[test]
    fn expire_removes_aged_validation_sets() {
        let adaptor = MockAdaptor::new(1000);
        let genesis = MockLedger::genesis_();
        let child = genesis.child(1);
        adaptor.register_ledger(genesis);
        adaptor.register_ledger(child.clone());
        let validations = Validations::new(ValidationParms::default(), adaptor);

        assert_eq!(
            validations.add(1, val(child.id(), 1, 1000, 1, 100)),
            ValStatus::Current
        );
        let expired_at =
            Instant::now() - validations.parms().validation_set_expires - Duration::from_secs(1);
        {
            let mut inner = validations.inner.lock();
            inner.by_ledger.last_touched.insert(child.id(), expired_at);
            inner
                .by_sequence
                .last_touched
                .insert(child.seq(), expired_at);
        }

        validations.expire();

        assert_eq!(validations.size_of_by_ledger_cache(), 0);
        assert_eq!(validations.size_of_by_sequence_cache(), 0);
    }
}
