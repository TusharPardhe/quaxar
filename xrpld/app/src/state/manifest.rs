#![cfg_attr(test, allow(dead_code))]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use basics::base_uint::Uint256;
use basics::base64::base64_decode;
use basics::basic_config::BasicConfig;
use basics::string_utilities::{is_properly_formed_toml_domain, str_unhex};
use protocol::{
    HashPrefix, PublicKey, SOEStyle, SOElement, SOTemplate, STObject, SecretKey, SerialIter,
    get_field_by_symbol, sf_generic, verify_st_object,
};
use quaxar_core::DatabaseCon;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub serialized: Vec<u8>,
    pub master_key: PublicKey,
    pub signing_key: Option<PublicKey>,
    pub sequence: u32,
    pub domain: String,
}

impl Manifest {
    pub const fn revoked_sequence(sequence: u32) -> bool {
        sequence == u32::MAX
    }

    pub const fn revoked(&self) -> bool {
        Self::revoked_sequence(self.sequence)
    }

    pub fn verify(&self) -> bool {
        let Some(st) = parse_manifest_stobject(&self.serialized) else {
            return false;
        };

        if !self.revoked() && self.signing_key.is_none() {
            return false;
        }

        if let Some(signing_key) = self.signing_key.as_ref()
            && !self.revoked()
            && !verify_st_object(
                &st,
                HashPrefix::Manifest,
                signing_key,
                get_field_by_symbol("sfSignature"),
            )
        {
            return false;
        }

        verify_st_object(
            &st,
            HashPrefix::Manifest,
            &self.master_key,
            get_field_by_symbol("sfMasterSignature"),
        )
    }

    pub fn hash(&self) -> Option<Uint256> {
        parse_manifest_stobject(&self.serialized).map(|st| st.get_hash(HashPrefix::Manifest))
    }

    pub fn get_signature(&self) -> Option<Vec<u8>> {
        let st = parse_manifest_stobject(&self.serialized)?;
        st.is_field_present(get_field_by_symbol("sfSignature"))
            .then(|| st.get_field_vl(get_field_by_symbol("sfSignature")))
    }

    pub fn get_master_signature(&self) -> Option<Vec<u8>> {
        let st = parse_manifest_stobject(&self.serialized)?;
        Some(st.get_field_vl(get_field_by_symbol("sfMasterSignature")))
    }
}

impl fmt::Display for Manifest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let master = self.master_key.to_node_public_base58();
        if self.revoked() {
            return write!(formatter, "Revocation Manifest {master}");
        }

        let signing = self
            .signing_key
            .map(PublicKey::to_node_public_base58)
            .unwrap_or_else(|| panic!("No SigningKey in manifest {master}"));
        write!(
            formatter,
            "Manifest {master} ({}: {signing})",
            self.sequence
        )
    }
}

#[derive(Debug, Clone)]
pub struct ValidatorToken {
    pub manifest: String,
    pub validation_secret: SecretKey,
}

pub const MAX_UNTRUSTED_MANIFESTS: usize = 300;
pub const MAX_TRUSTED_MANIFESTS: usize = 300;
pub const MIN_MANIFEST_COUNT: usize = 50;
pub const MAX_MANIFEST_COUNT: usize = 1000;

/// Resolved `[overlay]` manifest limits. Both settings default to 300 and are
/// constrained to the same 50–1000 range as rippled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManifestLimits {
    pub max_untrusted_count: usize,
    pub max_trusted_count: usize,
}

impl Default for ManifestLimits {
    fn default() -> Self {
        Self {
            max_untrusted_count: MAX_UNTRUSTED_MANIFESTS,
            max_trusted_count: MAX_TRUSTED_MANIFESTS,
        }
    }
}

impl ManifestLimits {
    pub fn from_config(config: &BasicConfig) -> Result<Self, String> {
        let overlay = config.section("overlay");
        let parse = |key: &str, default: usize| -> Result<usize, String> {
            let count = overlay.get::<usize>(key).map_err(|_| {
                format!("invalid [overlay] {key}: must be an integer count of manifests")
            })?;
            let count = count.unwrap_or(default);
            if !(MIN_MANIFEST_COUNT..=MAX_MANIFEST_COUNT).contains(&count) {
                return Err(format!(
                    "invalid [overlay] {key}: must be between {MIN_MANIFEST_COUNT} and {MAX_MANIFEST_COUNT}, inclusive"
                ));
            }
            Ok(count)
        };

        Ok(Self {
            max_untrusted_count: parse("max_untrusted_count", MAX_UNTRUSTED_MANIFESTS)?,
            max_trusted_count: parse("max_trusted_count", MAX_TRUSTED_MANIFESTS)?,
        })
    }

    pub const fn maximum_message_size(self) -> usize {
        overlay::message::maximum_manifests_message_size(
            self.max_trusted_count,
            self.max_untrusted_count,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestRateLimitCapPolicy {
    Capped,
    Uncapped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestDisposition {
    Accepted = 0,
    Stale,
    BadMasterKey,
    BadEphemeralKey,
    /// A new unlisted key refused at the probation cap (rippled 3.5.0
    /// `UntrustedCapacity`).
    UntrustedCapacity,
    Invalid,
    /// Valid; stored locally, not relayed and not served to peers.
    AcceptedProbation,
    /// Valid; stored locally, relay deferred.
    UntrustedThrottled,
}

impl ManifestDisposition {
    /// rippled `to_string(ManifestDisposition)`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Stale => "stale",
            Self::BadMasterKey => "badMasterKey",
            Self::BadEphemeralKey => "badEphemeralKey",
            Self::Invalid => "invalid",
            Self::UntrustedCapacity => "untrustedCapacity",
            Self::AcceptedProbation => "acceptedProbation",
            Self::UntrustedThrottled => "untrustedThrottled",
        }
    }
}

/// Tier of a cached manifest for an unlisted key (rippled 3.5.0
/// `UntrustedTier`, 3d0dfea2bf).
///
/// `Probation` entries are held locally only: never relayed and never sent to
/// connecting peers. A signature-valid validation from the key's signing key
/// promotes it to `Live`, which is relayed and served like any other manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UntrustedTier {
    Probation,
    Live,
}

/// Probation keys kept per live slot (`kProbationMultiplier`).
pub const PROBATION_MULTIPLIER: usize = 4;
/// Unknown signers remembered per live slot (`kRecentValidatorsMultiplier`).
pub const RECENT_VALIDATORS_MULTIPLIER: usize = 10;
/// Minimum time between relayed updates to one untrusted key
/// (`kUntrustedUpdateMinInterval`).
pub const UNTRUSTED_UPDATE_MIN_INTERVAL: Duration = Duration::from_secs(60);
/// How recently an untrusted key must have signed a valid validation to be
/// considered active (`kLivenessWindow`).
pub const LIVENESS_WINDOW: Duration = Duration::from_secs(3600);
/// Minimum time between sweeps of the live untrusted tier
/// (`kUntrustedSweepMinInterval`).
pub const UNTRUSTED_SWEEP_MIN_INTERVAL: Duration = Duration::from_secs(10);
/// Warn once per this many refused live slots (`kUntrustedRejectCount`).
const UNTRUSTED_REJECT_COUNT: u64 = 10_000;

/// Monotonic clock for the manifest tiers. rippled uses `Stopwatch`; tests
/// inject a manual clock.
pub trait ManifestClock: fmt::Debug + Send + Sync + 'static {
    fn now(&self) -> Duration;
}

/// The default steady clock, measured from the first time it is read.
#[derive(Debug, Default, Clone, Copy)]
pub struct SteadyManifestClock;

impl ManifestClock for SteadyManifestClock {
    fn now(&self) -> Duration {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed()
    }
}

/// A clock that only moves when told to, for tests.
#[derive(Debug, Default)]
pub struct ManualManifestClock {
    nanos: AtomicU64,
}

impl ManualManifestClock {
    pub fn advance(&self, by: Duration) {
        self.nanos.fetch_add(duration_nanos(by), Ordering::Relaxed);
    }
}

impl ManifestClock for ManualManifestClock {
    fn now(&self) -> Duration {
        Duration::from_nanos(self.nanos.load(Ordering::Relaxed))
    }
}

impl<T: ManifestClock> ManifestClock for Arc<T> {
    fn now(&self) -> Duration {
        self.as_ref().now()
    }
}

fn duration_nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Per-key state for a cached manifest of an unlisted validator.
///
/// `last_accepted` is when the key's manifest was last relayed (or first
/// cached); `relay_pending` marks a stored update the throttle held back.
/// `last_use` is atomic so `note_key_use` can store it under the read lock.
/// `last_placed` is the `last_use` value the key's probation position
/// reflects.
#[derive(Debug)]
struct UntrustedKeyState {
    tier: UntrustedTier,
    last_accepted: Duration,
    relay_pending: bool,
    last_use: AtomicU64,
    last_placed: Duration,
}

impl UntrustedKeyState {
    fn new(tier: UntrustedTier, now: Duration) -> Self {
        Self {
            tier,
            last_accepted: now,
            relay_pending: false,
            last_use: AtomicU64::new(duration_nanos(now)),
            last_placed: now,
        }
    }

    fn last_use(&self) -> Duration {
        Duration::from_nanos(self.last_use.load(Ordering::Relaxed))
    }

    fn relay_due(&self, now: Duration) -> bool {
        self.relay_pending
            && now.saturating_sub(self.last_accepted) >= UNTRUSTED_UPDATE_MIN_INTERVAL
    }
}

impl Clone for UntrustedKeyState {
    fn clone(&self) -> Self {
        Self {
            tier: self.tier,
            last_accepted: self.last_accepted,
            relay_pending: self.relay_pending,
            last_use: AtomicU64::new(self.last_use.load(Ordering::Relaxed)),
            last_placed: self.last_placed,
        }
    }
}

#[derive(Debug, Default, Clone)]
struct ManifestCacheState {
    manifests: HashMap<PublicKey, Manifest>,
    signing_to_master_keys: HashMap<PublicKey, PublicKey>,
    /// Tier state of cached manifests for validators this node does not list.
    /// A key is added when first cached under `Capped` and removed when it
    /// becomes listed, an `Uncapped` update arrives, or it is evicted.
    untrusted: HashMap<PublicKey, UntrustedKeyState>,
    /// Probation keys, oldest first. Bounded by the probation cap.
    probation_order: VecDeque<PublicKey>,
    live_untrusted_count: usize,
    last_sweep: Option<Duration>,
    promoted_total: u64,
    demoted_total: u64,
    probation_evicted_total: u64,
    throttled_total: u64,
    deferred_relay_total: u64,
}

impl ManifestCacheState {
    fn erase_manifest(&mut self, master_key: &PublicKey) {
        if let Some(manifest) = self.manifests.remove(master_key)
            && let Some(signing_key) = manifest.signing_key
        {
            self.signing_to_master_keys.remove(&signing_key);
        }
    }

    /// Drop a key's tier entry. The manifest itself stays cached.
    fn erase_untrusted(&mut self, master_key: &PublicKey) {
        let Some(state) = self.untrusted.remove(master_key) else {
            return;
        };
        match state.tier {
            UntrustedTier::Live => self.live_untrusted_count -= 1,
            UntrustedTier::Probation => self.unlink_probation(master_key),
        }
    }

    fn unlink_probation(&mut self, master_key: &PublicKey) {
        if let Some(position) = self
            .probation_order
            .iter()
            .position(|key| key == master_key)
        {
            self.probation_order.remove(position);
        }
    }

    /// Evict the oldest probation keys entirely until the tier is within
    /// its cap.
    fn trim_probation(&mut self, max_probation: usize) {
        while self.probation_order.len() > max_probation {
            let Some(master_key) = self.probation_order.pop_front() else {
                break;
            };
            let sequence = self.manifests.get(&master_key).map_or(0, |m| m.sequence);
            self.erase_manifest(&master_key);
            self.untrusted.remove(&master_key);
            self.probation_evicted_total += 1;
            tracing::debug!(target: "manifest", master_key = %master_key.to_node_public_base58(),
                sequence, evicted = self.probation_evicted_total, "Manifest: ProbationEvicted");
        }
    }

    fn tier_counts(&self, max_untrusted: usize) -> String {
        format!(
            "Live: {}/{};Probation: {}/{};",
            self.live_untrusted_count,
            max_untrusted,
            self.probation_order.len(),
            max_untrusted * PROBATION_MULTIPLIER
        )
    }
}

#[derive(Debug, Default, Clone)]
struct RecentValidators {
    by_key: HashMap<PublicKey, (Duration, u64)>,
    order: BTreeMap<u64, PublicKey>,
    next_stamp: u64,
}

pub struct ManifestCache {
    state: RwLock<ManifestCacheState>,
    /// Signing keys of valid validations whose manifest is not cached yet.
    /// Taken alone or inside `state`, never the other way round.
    recent: Mutex<RecentValidators>,
    sequence: AtomicU32,
    max_untrusted_count: AtomicUsize,
    untrusted_reject_count: AtomicU64,
    clock: Arc<dyn ManifestClock>,
}

impl fmt::Debug for ManifestCache {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ManifestCache")
            .field("sequence", &self.sequence())
            .field("max_untrusted_count", &self.max_untrusted_count())
            .finish_non_exhaustive()
    }
}

impl Default for ManifestCache {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for ManifestCache {
    fn clone(&self) -> Self {
        Self {
            state: RwLock::new(self.state.read().expect("manifest cache read lock").clone()),
            recent: Mutex::new(self.recent.lock().expect("manifest recent lock").clone()),
            sequence: AtomicU32::new(self.sequence.load(Ordering::Relaxed)),
            max_untrusted_count: AtomicUsize::new(self.max_untrusted_count()),
            untrusted_reject_count: AtomicU64::new(
                self.untrusted_reject_count.load(Ordering::Relaxed),
            ),
            clock: Arc::clone(&self.clock),
        }
    }
}

impl ManifestCache {
    pub fn new() -> Self {
        Self::with_clock(MAX_UNTRUSTED_MANIFESTS, Arc::new(SteadyManifestClock))
    }

    /// A cache with an injected clock, for the update throttle, liveness
    /// window and sweep interval.
    pub fn with_clock(max_untrusted_count: usize, clock: Arc<dyn ManifestClock>) -> Self {
        Self {
            state: RwLock::new(ManifestCacheState::default()),
            recent: Mutex::new(RecentValidators::default()),
            sequence: AtomicU32::new(0),
            max_untrusted_count: AtomicUsize::new(max_untrusted_count),
            untrusted_reject_count: AtomicU64::new(0),
            clock,
        }
    }

    /// Set the size of the live untrusted tier. Probation holds
    /// `PROBATION_MULTIPLIER` times this many keys.
    pub fn set_max_untrusted_count(&self, max_untrusted_count: usize) {
        self.max_untrusted_count
            .store(max_untrusted_count, Ordering::Relaxed);
    }

    fn max_untrusted_count(&self) -> usize {
        self.max_untrusted_count.load(Ordering::Relaxed)
    }

    fn max_probation_count(&self) -> usize {
        self.max_untrusted_count() * PROBATION_MULTIPLIER
    }

    fn max_recent_validators(&self) -> usize {
        self.max_untrusted_count() * RECENT_VALIDATORS_MULTIPLIER
    }

    pub fn sequence(&self) -> u32 {
        self.sequence.load(Ordering::Relaxed)
    }

    pub fn get_signing_key(&self, master_key: &PublicKey) -> PublicKey {
        let state = self.state.read().expect("manifest cache read lock");
        state
            .manifests
            .get(master_key)
            .filter(|manifest| !manifest.revoked())
            .and_then(|manifest| manifest.signing_key)
            .unwrap_or(*master_key)
    }

    /// The current signing key of `master_key`'s manifest, if one is held
    /// (rippled `forEachManifest` + `manifest.signingKey`).
    pub fn manifest_signing_key(&self, master_key: &PublicKey) -> Option<PublicKey> {
        let state = self.state.read().expect("manifest cache read lock");
        state
            .manifests
            .get(master_key)
            .filter(|manifest| !manifest.revoked())
            .and_then(|manifest| manifest.signing_key)
    }

    pub fn get_master_key(&self, signing_key: &PublicKey) -> PublicKey {
        let state = self.state.read().expect("manifest cache read lock");
        state
            .signing_to_master_keys
            .get(signing_key)
            .copied()
            .unwrap_or(*signing_key)
    }

    pub fn get_sequence(&self, master_key: &PublicKey) -> Option<u32> {
        let state = self.state.read().expect("manifest cache read lock");
        state
            .manifests
            .get(master_key)
            .filter(|manifest| !manifest.revoked())
            .map(|manifest| manifest.sequence)
    }

    pub fn get_domain(&self, master_key: &PublicKey) -> Option<String> {
        let state = self.state.read().expect("manifest cache read lock");
        state
            .manifests
            .get(master_key)
            .filter(|manifest| !manifest.revoked())
            .map(|manifest| manifest.domain.clone())
    }

    pub fn get_manifest(&self, master_key: &PublicKey) -> Option<Vec<u8>> {
        let state = self.state.read().expect("manifest cache read lock");
        state
            .manifests
            .get(master_key)
            .filter(|manifest| !manifest.revoked())
            .map(|manifest| manifest.serialized.clone())
    }

    /// Snapshot every current manifest, including revocations and probation
    /// entries.
    pub fn serialized_manifests(&self) -> Vec<Vec<u8>> {
        self.state
            .read()
            .expect("manifest cache read lock")
            .manifests
            .values()
            .map(|manifest| manifest.serialized.clone())
            .collect()
    }

    /// Snapshot the manifests this node sends to a connecting peer. rippled
    /// 3.5.0 `getManifestsMessage` skips probation entries: they are held
    /// locally until the key validates.
    pub fn relayable_serialized_manifests(&self) -> Vec<Vec<u8>> {
        let state = self.state.read().expect("manifest cache read lock");
        state
            .manifests
            .iter()
            .filter(|(master_key, _)| {
                state
                    .untrusted
                    .get(*master_key)
                    .is_none_or(|untrusted| untrusted.tier != UntrustedTier::Probation)
            })
            .map(|(_, manifest)| manifest.serialized.clone())
            .collect()
    }

    /// The untrusted tier of `master_key`, or `None` if it is not cached or
    /// not tracked as untrusted.
    pub fn untrusted_tier(&self, master_key: &PublicKey) -> Option<UntrustedTier> {
        self.state
            .read()
            .expect("manifest cache read lock")
            .untrusted
            .get(master_key)
            .map(|state| state.tier)
    }

    /// Number of cached manifests.
    pub fn len(&self) -> usize {
        self.state
            .read()
            .expect("manifest cache read lock")
            .manifests
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Snapshot all known master keys, including revoked entries. TMManifests
    /// relay policy must compare against the cache state before the message,
    /// not the state after another entry in the same message was admitted.
    pub fn known_master_keys(&self) -> HashSet<PublicKey> {
        self.state
            .read()
            .expect("manifest cache read lock")
            .manifests
            .keys()
            .copied()
            .collect()
    }

    pub fn revoked(&self, master_key: &PublicKey) -> bool {
        let state = self.state.read().expect("manifest cache read lock");
        state
            .manifests
            .get(master_key)
            .is_some_and(Manifest::revoked)
    }

    /// Load persisted manifests from the wallet database. Malformed or stale
    /// rows are ignored just as rippled's ManifestCache only retains accepted
    /// entries; SQLite failures remain startup errors.
    pub fn load_from_wallet(&self, wallet_db: &DatabaseCon, table: &str) -> Result<(), String> {
        let table = manifest_wallet_table(table)?;
        let rows = {
            let connection = wallet_db.get_session();
            let mut statement = connection
                .prepare(&format!("SELECT RawData FROM {table}"))
                .map_err(|error| error.to_string())?;
            let rows = statement
                .query_map([], |row| row.get::<_, Vec<u8>>(0))
                .map_err(|error| error.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?
        };
        for raw in rows {
            if let Some(manifest) = deserialize_manifest(&raw) {
                let _ = self.apply_manifest(manifest);
            }
        }
        Ok(())
    }

    /// Replace one persisted manifest table atomically with the cache entries
    /// selected by the caller, matching rippled's shutdown-time filtered save.
    pub fn save_to_wallet(
        &self,
        wallet_db: &DatabaseCon,
        table: &str,
        include: impl Fn(&PublicKey) -> bool,
    ) -> Result<(), String> {
        let table = manifest_wallet_table(table)?;
        // Snapshot under the lock, then filter with it released. `include` is
        // ValidatorList::listed, which re-reads this cache (get_master_key).
        // rippled's ManifestCache::save holds a shared_lock across the same
        // callback, which pthread's reader-preferring rwlock tolerates; Rust's
        // std RwLock is writer-preferring, so a recursive read behind a queued
        // writer (apply_manifest) deadlocked validation, overlay and consensus
        // (mainnet 2026-10-21 05:14 UTC).
        let snapshot = self
            .state
            .read()
            .expect("manifest cache read lock")
            .manifests
            .iter()
            .map(|(public_key, manifest)| (*public_key, manifest.serialized.clone()))
            .collect::<Vec<_>>();
        let rows = snapshot
            .into_iter()
            .filter(|(public_key, _)| include(public_key))
            .map(|(_, serialized)| serialized)
            .collect::<Vec<_>>();
        let mut connection = wallet_db.get_session();
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        transaction
            .execute(&format!("DELETE FROM {table}"), [])
            .map_err(|error| error.to_string())?;
        for raw in rows {
            transaction
                .execute(&format!("INSERT INTO {table} (RawData) VALUES (?1)"), [raw])
                .map_err(|error| error.to_string())?;
        }
        transaction.commit().map_err(|error| error.to_string())
    }

    pub fn apply_manifest(&self, manifest: Manifest) -> ManifestDisposition {
        self.apply_manifest_with_policy(manifest, ManifestRateLimitCapPolicy::Uncapped)
    }

    /// Whether `signing_key` signed a valid validation within
    /// `LIVENESS_WINDOW`.
    fn recently_validated(&self, signing_key: &PublicKey, now: Duration) -> bool {
        self.recent
            .lock()
            .expect("manifest recent lock")
            .by_key
            .get(signing_key)
            .is_some_and(|(seen, _)| now.saturating_sub(*seen) < LIVENESS_WINDOW)
    }

    /// Record a valid validation from a signing key with no cached manifest.
    fn note_unknown_signer(&self, signing_key: &PublicKey, now: Duration) {
        let max = self.max_recent_validators();
        let mut recent = self.recent.lock().expect("manifest recent lock");
        let stamp = recent.next_stamp;
        recent.next_stamp += 1;
        if let Some((seen, old_stamp)) = recent.by_key.get_mut(signing_key) {
            *seen = now;
            let old = std::mem::replace(old_stamp, stamp);
            recent.order.remove(&old);
            recent.order.insert(stamp, *signing_key);
            return;
        }
        if recent.by_key.len() >= max
            && let Some((_, oldest)) = recent.order.pop_first()
        {
            recent.by_key.remove(&oldest);
        }
        recent.by_key.insert(*signing_key, (now, stamp));
        recent.order.insert(stamp, *signing_key);
    }

    /// Ensure a live slot exists, sweeping first if the sweep interval has
    /// elapsed (rippled `liveSlotAvailable`).
    fn live_slot_available(&self, state: &mut ManifestCacheState, now: Duration) -> bool {
        let max_untrusted = self.max_untrusted_count();
        let swept = state
            .last_sweep
            .is_none_or(|last| now.saturating_sub(last) >= UNTRUSTED_SWEEP_MIN_INTERVAL);
        if swept {
            state.last_sweep = Some(now);
            self.sweep_live(state, now);
        }
        if state.live_untrusted_count < max_untrusted {
            return true;
        }
        let refused = self.untrusted_reject_count.fetch_add(1, Ordering::Relaxed) + 1;
        if refused.is_multiple_of(UNTRUSTED_REJECT_COUNT) {
            tracing::warn!(target: "manifest", refused,
                tiers = %state.tier_counts(max_untrusted), sweep_deferred = !swept,
                "Live untrusted tier full");
        }
        false
    }

    /// Demote stale live keys to probation at their `last_use` position,
    /// trimming probation if over its cap (rippled `sweepLive`).
    fn sweep_live(&self, state: &mut ManifestCacheState, now: Duration) {
        let mut stale = state
            .untrusted
            .iter()
            .filter(|(_, untrusted)| {
                untrusted.tier == UntrustedTier::Live
                    && now.saturating_sub(untrusted.last_use()) >= LIVENESS_WINDOW
            })
            .map(|(master_key, untrusted)| (untrusted.last_use(), *master_key))
            .collect::<Vec<_>>();
        if stale.is_empty() {
            return;
        }
        // Demote in last_use order so a stale key cannot outlive probation
        // keys validated more recently. The probation order is walked once.
        stale.sort_by_key(|(last_use, _)| *last_use);
        let mut position = 0usize;
        for (last_use, master_key) in &stale {
            while position < state.probation_order.len()
                && state
                    .untrusted
                    .get(&state.probation_order[position])
                    .is_some_and(|untrusted| untrusted.last_use() <= *last_use)
            {
                position += 1;
            }
            state.probation_order.insert(position, *master_key);
            // Keep `position` on the element it pointed at before the insert.
            position += 1;
            let untrusted = state
                .untrusted
                .get_mut(master_key)
                .expect("stale key is tracked");
            untrusted.tier = UntrustedTier::Probation;
            untrusted.last_placed = *last_use;
            state.live_untrusted_count -= 1;
            state.demoted_total += 1;
        }
        state.trim_probation(self.max_probation_count());
        tracing::info!(target: "manifest", demoted = stale.len(),
            tiers = %state.tier_counts(self.max_untrusted_count()),
            promoted_total = state.promoted_total, demoted_total = state.demoted_total,
            probation_evicted_total = state.probation_evicted_total,
            throttled_total = state.throttled_total,
            relay_released_total = state.deferred_relay_total, "Manifest sweep");
        self.sequence.fetch_add(1, Ordering::Relaxed);
    }

    /// Apply a manifest under rippled 3.5.0's tiered admission (3d0dfea2bf).
    ///
    /// A brand-new `Capped` key lands in probation, displacing the oldest
    /// probation entry when full, or directly in the live tier if its signing
    /// key recently signed a valid validation. Once probation is full, a new
    /// capped key that has not validated recently is refused before its
    /// signature is checked. Updates to a tiered key are always stored but
    /// relayed at most once per `UNTRUSTED_UPDATE_MIN_INTERVAL`; revocations
    /// are exempt. `Uncapped` manifests (listed, configured, wallet-loaded)
    /// have no tier and release any tier they held.
    pub fn apply_manifest_with_policy(
        &self,
        manifest: Manifest,
        policy: ManifestRateLimitCapPolicy,
    ) -> ManifestDisposition {
        let uncapped = matches!(policy, ManifestRateLimitCapPolicy::Uncapped);
        let now = self.clock.now();
        let max_untrusted = self.max_untrusted_count();
        let mut state = self.state.write().expect("manifest cache write lock");
        let existing_sequence = state
            .manifests
            .get(&manifest.master_key)
            .map(|existing| existing.sequence);

        if let Some(existing_sequence) = existing_sequence
            && manifest.sequence <= existing_sequence
        {
            return ManifestDisposition::Stale;
        }
        let first_sight = existing_sequence.is_none();

        // At the probation cap, a new capped key must have validated
        // recently. Checked before the signature so a flood costs a lookup
        // per key.
        if first_sight
            && !uncapped
            && state.probation_order.len() >= self.max_probation_count()
            && !manifest
                .signing_key
                .is_some_and(|signing_key| self.recently_validated(&signing_key, now))
        {
            tracing::debug!(target: "manifest",
                master_key = %manifest.master_key.to_node_public_base58(),
                sequence = manifest.sequence, "Manifest: Refused");
            return ManifestDisposition::UntrustedCapacity;
        }

        if !manifest.verify() {
            return ManifestDisposition::Invalid;
        }

        let revoked = manifest.revoked();

        if state
            .signing_to_master_keys
            .contains_key(&manifest.master_key)
        {
            return ManifestDisposition::BadMasterKey;
        }

        if !revoked {
            let Some(signing_key) = manifest.signing_key else {
                return ManifestDisposition::Invalid;
            };

            if state.signing_to_master_keys.contains_key(&signing_key) {
                return ManifestDisposition::BadEphemeralKey;
            }

            if state.manifests.contains_key(&signing_key) {
                return ManifestDisposition::BadEphemeralKey;
            }
        }

        let master_key = manifest.master_key;

        if first_sight {
            let validated_recently = !uncapped
                && !revoked
                && manifest
                    .signing_key
                    .is_some_and(|signing_key| self.recently_validated(&signing_key, now));
            let tier = (!uncapped).then(|| {
                if validated_recently && self.live_slot_available(&mut state, now) {
                    UntrustedTier::Live
                } else {
                    UntrustedTier::Probation
                }
            });
            if let Some(signing_key) = manifest.signing_key {
                state.signing_to_master_keys.insert(signing_key, master_key);
            }
            let sequence = manifest.sequence;
            state.manifests.insert(master_key, manifest);
            if let Some(tier) = tier {
                state
                    .untrusted
                    .insert(master_key, UntrustedKeyState::new(tier, now));
                match tier {
                    UntrustedTier::Live => state.live_untrusted_count += 1,
                    UntrustedTier::Probation => {
                        state.probation_order.push_back(master_key);
                        state.trim_probation(self.max_probation_count());
                    }
                }
            }
            tracing::info!(target: "manifest", master_key = %master_key.to_node_public_base58(),
                sequence, tiers = %state.tier_counts(max_untrusted),
                "Manifest: {}",
                if tier == Some(UntrustedTier::Probation) { "AcceptedProbation" } else { "AcceptedNew" });
            if tier == Some(UntrustedTier::Probation) {
                return ManifestDisposition::AcceptedProbation;
            }
            self.sequence.fetch_add(1, Ordering::Relaxed);
            return ManifestDisposition::Accepted;
        }

        // A tiered key that now arrives uncapped frees its slot without
        // waiting for promote_to_trusted.
        if uncapped {
            state.erase_untrusted(&master_key);
        }
        let tiered = state.untrusted.contains_key(&master_key);
        // An update to a tiered key inside the minimum interval is stored but
        // not relayed; revocations, uncapped manifests and untiered keys are
        // exempt.
        let throttle = tiered
            && !revoked
            && state.untrusted.get(&master_key).is_some_and(|untrusted| {
                now.saturating_sub(untrusted.last_accepted) < UNTRUSTED_UPDATE_MIN_INTERVAL
            });
        if throttle {
            state.throttled_total += 1;
        }

        if let Some(old_signing_key) = state
            .manifests
            .get(&master_key)
            .and_then(|existing| existing.signing_key)
        {
            state.signing_to_master_keys.remove(&old_signing_key);
        }
        if let Some(signing_key) = manifest.signing_key {
            state.signing_to_master_keys.insert(signing_key, master_key);
        }
        state.manifests.insert(master_key, manifest);

        if let Some(untrusted) = state.untrusted.get_mut(&master_key) {
            // Probation order is refreshed by validation only, so an update
            // cannot keep an unvalidated key ahead of older honest ones.
            if untrusted.tier == UntrustedTier::Probation {
                if !throttle {
                    untrusted.last_accepted = now;
                }
                return if throttle {
                    ManifestDisposition::UntrustedThrottled
                } else {
                    ManifestDisposition::AcceptedProbation
                };
            }
            // Live: the throttled copy is served to new peers (the sequence
            // bumps) and relayed by note_key_use once the interval passes.
            if throttle {
                untrusted.relay_pending = true;
                self.sequence.fetch_add(1, Ordering::Relaxed);
                return ManifestDisposition::UntrustedThrottled;
            }
            untrusted.last_accepted = now;
            untrusted.relay_pending = false;
        }

        self.sequence.fetch_add(1, Ordering::Relaxed);
        ManifestDisposition::Accepted
    }

    /// Record a signature-valid validation from an unlisted signing key
    /// (rippled 3.5.0 `noteKeyUse`, 3d0dfea2bf).
    ///
    /// Refreshes liveness of a live key and releases its deferred relay once
    /// `UNTRUSTED_UPDATE_MIN_INTERVAL` has passed; promotes a probation key
    /// to live when a slot is available; remembers an unknown signing key so
    /// its manifest is admitted live on arrival.
    ///
    /// Returns the serialized manifest if this call promoted the key or
    /// released a deferred relay, so the caller can relay it once.
    pub fn note_key_use(&self, signing_key: &PublicKey) -> Option<Vec<u8>> {
        let now = self.clock.now();
        let now_nanos = duration_nanos(now);
        let max_untrusted = self.max_untrusted_count();

        let unknown = {
            let state = self.state.read().expect("manifest cache read lock");
            match state.signing_to_master_keys.get(signing_key) {
                None => true,
                Some(master_key) => {
                    let untrusted = state.untrusted.get(master_key)?;
                    untrusted.last_use.store(now_nanos, Ordering::Relaxed);
                    if untrusted.tier == UntrustedTier::Live {
                        if !untrusted.relay_due(now) {
                            return None;
                        }
                    } else {
                        // Take the write lock only when it can do something:
                        // promote into a free slot, run a due sweep, or
                        // refresh this key's probation position, at most once
                        // per interval.
                        let slot_free = state.live_untrusted_count < max_untrusted;
                        let sweep_due = state.last_sweep.is_none_or(|last| {
                            now.saturating_sub(last) >= UNTRUSTED_SWEEP_MIN_INTERVAL
                        });
                        let refresh_due = now.saturating_sub(untrusted.last_placed)
                            >= UNTRUSTED_SWEEP_MIN_INTERVAL;
                        if !slot_free && !sweep_due && !refresh_due {
                            return None;
                        }
                    }
                    false
                }
            }
        };

        if unknown {
            self.note_unknown_signer(signing_key, now);
            return None;
        }

        let mut state = self.state.write().expect("manifest cache write lock");
        let master_key = *state.signing_to_master_keys.get(signing_key)?;
        let untrusted = state.untrusted.get_mut(&master_key)?;
        untrusted.last_use.store(now_nanos, Ordering::Relaxed);

        if untrusted.tier == UntrustedTier::Live {
            if !untrusted.relay_due(now) {
                return None;
            }
            untrusted.relay_pending = false;
            untrusted.last_accepted = now;
            state.deferred_relay_total += 1;
            tracing::info!(target: "manifest", master_key = %master_key.to_node_public_base58(),
                released = state.deferred_relay_total, "Manifest: RelayReleased");
            return state
                .manifests
                .get(&master_key)
                .map(|manifest| manifest.serialized.clone());
        }

        // Unlink first: a sweep may demote into a full probation tier and
        // evict its front, which must not be this key.
        state.unlink_probation(&master_key);

        if !self.live_slot_available(&mut state, now) {
            state.probation_order.push_back(master_key);
            if let Some(untrusted) = state.untrusted.get_mut(&master_key) {
                untrusted.last_placed = now;
            }
            state.trim_probation(self.max_probation_count());
            return None;
        }

        // The promotion relay starts the per-key relay interval.
        let untrusted = state
            .untrusted
            .get_mut(&master_key)
            .expect("probation key is tracked");
        untrusted.tier = UntrustedTier::Live;
        untrusted.relay_pending = false;
        untrusted.last_accepted = now;
        state.live_untrusted_count += 1;
        state.promoted_total += 1;
        tracing::info!(target: "manifest", master_key = %master_key.to_node_public_base58(),
            tiers = %state.tier_counts(max_untrusted), promoted = state.promoted_total,
            "Manifest: Promoted");
        self.sequence.fetch_add(1, Ordering::Relaxed);
        state
            .manifests
            .get(&master_key)
            .map(|manifest| manifest.serialized.clone())
    }

    /// Stop tracking a master key in the untrusted tiers once it is listed.
    /// Idempotent, and a no-op for keys that were never tracked. A key is
    /// not re-added when it is later delisted.
    pub fn promote_to_trusted(&self, master_key: &PublicKey) {
        let mut state = self.state.write().expect("manifest cache write lock");
        if !state.untrusted.contains_key(master_key) {
            return;
        }
        state.erase_untrusted(master_key);
        // The key now goes out as trusted (a probation key was withheld).
        self.sequence.fetch_add(1, Ordering::Relaxed);
    }
}

fn manifest_wallet_table(table: &str) -> Result<&'static str, String> {
    match table {
        "ValidatorManifests" => Ok("ValidatorManifests"),
        "PublisherManifests" => Ok("PublisherManifests"),
        _ => Err(format!("unsupported manifest wallet table: {table}")),
    }
}

pub fn deserialize_manifest(serialized: &[u8]) -> Option<Manifest> {
    if serialized.is_empty() {
        return None;
    }

    let st = parse_manifest_stobject(serialized)?;

    if st.is_field_present(get_field_by_symbol("sfVersion"))
        && st.get_field_u16(get_field_by_symbol("sfVersion")) != 0
    {
        return None;
    }

    let master_key = PublicKey::from_slice(&protocol::exchange_get::<Vec<u8>>(
        &st,
        get_field_by_symbol("sfPublicKey"),
    )?)
    .ok()?;
    let sequence = st.get_field_u32(get_field_by_symbol("sfSequence"));

    let domain = if let Some(domain_bytes) =
        protocol::exchange_get::<Vec<u8>>(&st, get_field_by_symbol("sfDomain"))
    {
        let domain = String::from_utf8(domain_bytes).ok()?;
        if !is_properly_formed_toml_domain(&domain) {
            return None;
        }
        domain
    } else {
        String::new()
    };

    let has_ephemeral_key = st.is_field_present(get_field_by_symbol("sfSigningPubKey"));
    let has_ephemeral_signature = st.is_field_present(get_field_by_symbol("sfSignature"));

    let signing_key = if Manifest::revoked_sequence(sequence) {
        if has_ephemeral_key || has_ephemeral_signature {
            return None;
        }
        None
    } else {
        if !has_ephemeral_key || !has_ephemeral_signature {
            return None;
        }

        let signing_key = PublicKey::from_slice(&protocol::exchange_get::<Vec<u8>>(
            &st,
            get_field_by_symbol("sfSigningPubKey"),
        )?)
        .ok()?;
        if signing_key == master_key {
            return None;
        }
        Some(signing_key)
    };

    Some(Manifest {
        serialized: serialized.to_vec(),
        master_key,
        signing_key,
        sequence,
        domain,
    })
}

pub fn deserialize_manifest_base64(serialized: &str) -> Option<Manifest> {
    deserialize_manifest(&base64_decode(serialized))
}

pub fn load_validator_token<I, S>(blob: I) -> Option<ValidatorToken>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut token_string = String::new();
    for line in blob {
        token_string.push_str(line.as_ref().trim());
    }

    let decoded = base64_decode(&token_string);
    let token: Value = serde_json::from_slice(&decoded).ok()?;
    let manifest = token.get("manifest")?.as_str()?.to_owned();
    let validation_secret_key = token.get("validation_secret_key")?.as_str()?;
    let secret_bytes = str_unhex(validation_secret_key)?;
    let validation_secret = SecretKey::from_slice(&secret_bytes).ok()?;

    Some(ValidatorToken {
        manifest,
        validation_secret,
    })
}

fn parse_manifest_stobject(serialized: &[u8]) -> Option<STObject> {
    basics::contract::try_catch(|| {
        let mut sit = SerialIter::new(serialized);
        let mut st = STObject::from_serial_iter(&mut sit, sf_generic(), 0);
        if !sit.empty() {
            return None;
        }
        st.apply_template(manifest_template());
        Some(st)
    })
    .ok()
    .flatten()
}

fn manifest_template() -> &'static SOTemplate {
    static TEMPLATE: OnceLock<SOTemplate> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        SOTemplate::new(
            vec![
                SOElement::new(get_field_by_symbol("sfPublicKey"), SOEStyle::Required)
                    .expect("manifest sfPublicKey"),
                SOElement::new(get_field_by_symbol("sfMasterSignature"), SOEStyle::Required)
                    .expect("manifest sfMasterSignature"),
                SOElement::new(get_field_by_symbol("sfSequence"), SOEStyle::Required)
                    .expect("manifest sfSequence"),
                SOElement::new(get_field_by_symbol("sfVersion"), SOEStyle::Default)
                    .expect("manifest sfVersion"),
                SOElement::new(get_field_by_symbol("sfDomain"), SOEStyle::Optional)
                    .expect("manifest sfDomain"),
                SOElement::new(get_field_by_symbol("sfSigningPubKey"), SOEStyle::Optional)
                    .expect("manifest sfSigningPubKey"),
                SOElement::new(get_field_by_symbol("sfSignature"), SOEStyle::Optional)
                    .expect("manifest sfSignature"),
            ],
            vec![],
        )
        .expect("manifest template")
    })
}
