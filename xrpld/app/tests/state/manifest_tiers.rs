//! Port of rippled 3.5.0 `src/tests/libxrpl/server/ManifestCache.cpp`
//! (3d0dfea2bf): untrusted manifests are admitted to probation and promoted,
//! demoted and evicted by validation activity.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use protocol::{KeyType, PublicKey, SecretKey};

use super::manifest::{
    LIVENESS_WINDOW, ManifestCache, ManifestDisposition, ManifestRateLimitCapPolicy,
    ManualManifestClock, PROBATION_MULTIPLIER, RECENT_VALIDATORS_MULTIPLIER,
    UNTRUSTED_SWEEP_MIN_INTERVAL, UNTRUSTED_UPDATE_MIN_INTERVAL, UntrustedTier,
    deserialize_manifest,
};
use super::{build_manifest_object_from_secrets, indexed_secret, serialize};

const CAPPED: ManifestRateLimitCapPolicy = ManifestRateLimitCapPolicy::Capped;
const UNCAPPED: ManifestRateLimitCapPolicy = ManifestRateLimitCapPolicy::Uncapped;
const MAX: usize = 3;
const PROBATION: usize = MAX * PROBATION_MULTIPLIER;
const RECENT: usize = MAX * RECENT_VALIDATORS_MULTIPLIER;

static NEXT_KEY: AtomicU32 = AtomicU32::new(1);

fn fresh_secret(domain: u8) -> SecretKey {
    indexed_secret(domain, NEXT_KEY.fetch_add(1, Ordering::Relaxed))
}

/// A master key with a fresh signing key per rotation.
struct Validator {
    master_secret: SecretKey,
    master_public: PublicKey,
    signing_secret: SecretKey,
    signing_public: PublicKey,
}

impl Validator {
    fn new() -> Self {
        let mut validator = Self {
            master_secret: fresh_secret(0xC1),
            master_public: PublicKey::from_bytes([0; 33]),
            signing_secret: fresh_secret(0xC2),
            signing_public: PublicKey::from_bytes([0; 33]),
        };
        let (_, master_public, _, signing_public, _) = validator.object(0);
        validator.master_public = master_public;
        validator.signing_public = signing_public;
        validator
    }

    fn object(
        &self,
        seq: u32,
    ) -> (
        protocol::STObject,
        PublicKey,
        SecretKey,
        PublicKey,
        SecretKey,
    ) {
        let revocation = seq == u32::MAX;
        build_manifest_object_from_secrets(
            KeyType::Ed25519,
            self.master_secret.clone(),
            KeyType::Secp256k1,
            self.signing_secret.clone(),
            seq,
            None,
            !revocation,
            !revocation,
        )
    }

    fn manifest(&self, seq: u32) -> super::manifest::Manifest {
        deserialize_manifest(&serialize(&self.object(seq).0)).expect("manifest deserializes")
    }

    fn revocation(&self) -> super::manifest::Manifest {
        self.manifest(u32::MAX)
    }

    fn rotate(&mut self) {
        self.signing_secret = fresh_secret(0xC2);
        self.signing_public = self.object(0).3;
    }
}

fn validators(count: usize) -> Vec<Validator> {
    (0..count).map(|_| Validator::new()).collect()
}

struct Tiers {
    clock: Arc<ManualManifestClock>,
    cache: ManifestCache,
}

impl Tiers {
    fn new() -> Self {
        let clock = Arc::new(ManualManifestClock::default());
        let cache = ManifestCache::with_clock(MAX, clock.clone());
        Self { clock, cache }
    }

    fn advance(&self, by: std::time::Duration) {
        self.clock.advance(by);
    }

    fn tier(&self, master: &PublicKey) -> Option<UntrustedTier> {
        assert!(self.cached(master), "master key not cached");
        self.cache.untrusted_tier(master)
    }

    fn cached(&self, master: &PublicKey) -> bool {
        self.cache.known_master_keys().contains(master)
    }

    fn apply(&self, manifest: super::manifest::Manifest) -> ManifestDisposition {
        self.cache.apply_manifest_with_policy(manifest, CAPPED)
    }

    fn promote(&self, validator: &Validator) {
        assert_eq!(
            self.apply(validator.manifest(0)),
            ManifestDisposition::AcceptedProbation
        );
        assert!(self.cache.note_key_use(&validator.signing_public).is_some());
        assert_eq!(
            self.tier(&validator.master_public),
            Some(UntrustedTier::Live)
        );
    }

    /// A new key whose validation arrived first.
    fn admit_validated(&self, validator: &Validator) -> ManifestDisposition {
        assert!(self.cache.note_key_use(&validator.signing_public).is_none());
        self.apply(validator.manifest(0))
    }

    fn fill_live(&self, validators: &[Validator]) {
        for validator in validators {
            assert_eq!(
                self.admit_validated(validator),
                ManifestDisposition::Accepted
            );
            assert_eq!(
                self.tier(&validator.master_public),
                Some(UntrustedTier::Live)
            );
        }
    }

    fn fill_probation(&self, validators: &[Validator]) {
        for validator in validators {
            assert_eq!(
                self.apply(validator.manifest(0)),
                ManifestDisposition::AcceptedProbation
            );
        }
    }
}

#[test]
fn disposition_names_match_rippled() {
    assert_eq!(
        ManifestDisposition::AcceptedProbation.as_str(),
        "acceptedProbation"
    );
    assert_eq!(
        ManifestDisposition::UntrustedThrottled.as_str(),
        "untrustedThrottled"
    );
    assert_eq!(
        ManifestDisposition::UntrustedCapacity.as_str(),
        "untrustedCapacity"
    );
}

#[test]
fn constants_match_rippled_3_5_0() {
    assert_eq!(PROBATION_MULTIPLIER, 4);
    assert_eq!(RECENT_VALIDATORS_MULTIPLIER, 10);
    assert_eq!(UNTRUSTED_UPDATE_MIN_INTERVAL.as_secs(), 60);
    assert_eq!(LIVENESS_WINDOW.as_secs(), 3600);
    assert_eq!(UNTRUSTED_SWEEP_MIN_INTERVAL.as_secs(), 10);
}

#[test]
fn first_sight_capped_enters_probation() {
    let t = Tiers::new();
    let v = Validator::new();
    let seq = t.cache.sequence();
    assert_eq!(
        t.apply(v.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    assert_eq!(t.cache.sequence(), seq);
    assert_eq!(t.cache.get_master_key(&v.signing_public), v.master_public);
    assert_eq!(t.cache.get_signing_key(&v.master_public), v.signing_public);
    assert_eq!(t.cache.get_sequence(&v.master_public), Some(0));
    assert_eq!(t.tier(&v.master_public), Some(UntrustedTier::Probation));
    // Probation entries are not served to connecting peers.
    assert!(t.cache.relayable_serialized_manifests().is_empty());
}

#[test]
fn first_sight_recently_validated_is_live() {
    let t = Tiers::new();
    let v = Validator::new();
    assert!(t.cache.note_key_use(&v.signing_public).is_none());
    let seq = t.cache.sequence();
    assert_eq!(t.apply(v.manifest(0)), ManifestDisposition::Accepted);
    assert!(t.cache.sequence() > seq);
    assert_eq!(t.tier(&v.master_public), Some(UntrustedTier::Live));
    assert_eq!(t.cache.relayable_serialized_manifests().len(), 1);
}

#[test]
fn first_sight_expired_validation_enters_probation() {
    let t = Tiers::new();
    let v = Validator::new();
    assert!(t.cache.note_key_use(&v.signing_public).is_none());
    t.advance(LIVENESS_WINDOW);
    assert_eq!(
        t.apply(v.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
}

#[test]
fn probation_displaces_oldest() {
    let t = Tiers::new();
    let live = validators(MAX);
    t.fill_live(&live);
    let vs = validators(PROBATION);
    t.fill_probation(&vs);
    let seq = t.cache.sequence();

    for v in validators(PROBATION) {
        assert_eq!(
            t.apply(v.manifest(0)),
            ManifestDisposition::UntrustedCapacity
        );
        assert!(!t.cached(&v.master_public));
    }
    assert_eq!(t.cache.sequence(), seq);
    assert_eq!(t.cache.len(), MAX + PROBATION);

    let validated = Validator::new();
    assert_eq!(
        t.admit_validated(&validated),
        ManifestDisposition::AcceptedProbation
    );
    assert_eq!(t.cache.sequence(), seq);
    assert_eq!(t.cache.len(), MAX + PROBATION);
    assert!(!t.cached(&vs[0].master_public));
    assert_eq!(
        t.cache.get_master_key(&vs[0].signing_public),
        vs[0].signing_public
    );

    // The displaced key is refused until it validates again.
    assert_eq!(
        t.apply(vs[0].manifest(0)),
        ManifestDisposition::UntrustedCapacity
    );
    assert_eq!(
        t.admit_validated(&vs[0]),
        ManifestDisposition::AcceptedProbation
    );
    assert!(!t.cached(&vs[1].master_public));
}

#[test]
fn probation_update_throttled() {
    let t = Tiers::new();
    let mut v = Validator::new();
    assert_eq!(
        t.apply(v.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    let first_signing = v.signing_public;
    v.rotate();

    let seq = t.cache.sequence();
    assert_eq!(
        t.apply(v.manifest(1)),
        ManifestDisposition::UntrustedThrottled
    );
    assert_eq!(t.cache.sequence(), seq);
    assert_eq!(t.cache.get_sequence(&v.master_public), Some(1));
    assert_eq!(t.cache.get_signing_key(&v.master_public), v.signing_public);
    assert_eq!(t.cache.get_master_key(&first_signing), first_signing);

    // The throttled store does not move the window.
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL / 2);
    v.rotate();
    assert_eq!(
        t.apply(v.manifest(2)),
        ManifestDisposition::UntrustedThrottled
    );

    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL / 2);
    v.rotate();
    assert_eq!(
        t.apply(v.manifest(3)),
        ManifestDisposition::AcceptedProbation
    );
    assert_eq!(t.cache.sequence(), seq);
    assert_eq!(t.tier(&v.master_public), Some(UntrustedTier::Probation));
}

#[test]
fn probation_update_keeps_order() {
    let t = Tiers::new();
    t.fill_live(&validators(MAX));
    let mut vs = validators(PROBATION);
    t.fill_probation(&vs);

    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL);
    vs[0].rotate();
    assert_eq!(
        t.apply(vs[0].manifest(1)),
        ManifestDisposition::AcceptedProbation
    );

    let fresh = Validator::new();
    assert_eq!(
        t.admit_validated(&fresh),
        ManifestDisposition::AcceptedProbation
    );
    assert!(!t.cached(&vs[0].master_public));
    for v in &vs[1..] {
        assert_eq!(t.tier(&v.master_public), Some(UntrustedTier::Probation));
    }
}

#[test]
fn live_update_throttled_relays_on_validation() {
    let t = Tiers::new();
    let mut v = Validator::new();
    t.promote(&v);
    v.rotate();
    let m = v.manifest(1);
    let serialized = m.serialized.clone();

    let seq = t.cache.sequence();
    assert_eq!(t.apply(m), ManifestDisposition::UntrustedThrottled);
    assert!(t.cache.sequence() > seq);
    assert_eq!(t.cache.get_signing_key(&v.master_public), v.signing_public);

    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL / 2);
    assert!(t.cache.note_key_use(&v.signing_public).is_none());

    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL / 2);
    assert_eq!(t.cache.note_key_use(&v.signing_public), Some(serialized));
    assert!(t.cache.note_key_use(&v.signing_public).is_none());

    // The release restarts the window.
    v.rotate();
    assert_eq!(
        t.apply(v.manifest(2)),
        ManifestDisposition::UntrustedThrottled
    );
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL);
    v.rotate();
    assert_eq!(t.apply(v.manifest(3)), ManifestDisposition::Accepted);
}

#[test]
fn deferred_relay_superseded_by_update() {
    let t = Tiers::new();
    let mut live = Validator::new();
    t.promote(&live);
    live.rotate();
    assert_eq!(
        t.apply(live.manifest(1)),
        ManifestDisposition::UntrustedThrottled
    );
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL);
    live.rotate();
    assert_eq!(t.apply(live.manifest(2)), ManifestDisposition::Accepted);
    assert!(t.cache.note_key_use(&live.signing_public).is_none());

    let mut probation = Validator::new();
    assert_eq!(
        t.apply(probation.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    probation.rotate();
    assert_eq!(
        t.apply(probation.manifest(1)),
        ManifestDisposition::UntrustedThrottled
    );
    assert!(t.cache.note_key_use(&probation.signing_public).is_some());
    assert_eq!(t.tier(&probation.master_public), Some(UntrustedTier::Live));
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL);
    assert!(t.cache.note_key_use(&probation.signing_public).is_none());
}

#[test]
fn promotion_starts_relay_interval() {
    let t = Tiers::new();
    let mut v = Validator::new();
    assert_eq!(
        t.apply(v.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL / 2);
    assert!(t.cache.note_key_use(&v.signing_public).is_some());

    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL - std::time::Duration::from_secs(1));
    v.rotate();
    let m = v.manifest(1);
    let serialized = m.serialized.clone();
    assert_eq!(t.apply(m), ManifestDisposition::UntrustedThrottled);
    assert!(t.cache.note_key_use(&v.signing_public).is_none());

    t.advance(std::time::Duration::from_secs(1));
    assert_eq!(t.cache.note_key_use(&v.signing_public), Some(serialized));
}

#[test]
fn stale_replay_not_throttled() {
    let t = Tiers::new();
    let v = Validator::new();
    assert_eq!(
        t.apply(v.manifest(1)),
        ManifestDisposition::AcceptedProbation
    );
    assert_eq!(t.apply(v.manifest(1)), ManifestDisposition::Stale);
    assert_eq!(t.apply(v.manifest(0)), ManifestDisposition::Stale);
}

#[test]
fn revocation_not_throttled() {
    let t = Tiers::new();
    let probation = Validator::new();
    assert_eq!(
        t.apply(probation.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    assert_eq!(
        t.apply(probation.revocation()),
        ManifestDisposition::AcceptedProbation
    );
    assert!(t.cache.revoked(&probation.master_public));

    let live = Validator::new();
    t.promote(&live);
    let seq = t.cache.sequence();
    assert_eq!(t.apply(live.revocation()), ManifestDisposition::Accepted);
    assert!(t.cache.sequence() > seq);
    assert!(t.cache.revoked(&live.master_public));
    assert_eq!(t.tier(&live.master_public), Some(UntrustedTier::Live));
}

#[test]
fn uncapped_never_throttled() {
    let t = Tiers::new();
    let mut v = Validator::new();
    for seq in 0..3 {
        assert_eq!(
            t.cache
                .apply_manifest_with_policy(v.manifest(seq), UNCAPPED),
            ManifestDisposition::Accepted
        );
        v.rotate();
    }
    assert_eq!(t.tier(&v.master_public), None);
}

#[test]
fn uncapped_update_clears_tier() {
    let t = Tiers::new();
    let mut v = Validator::new();
    assert_eq!(
        t.apply(v.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    v.rotate();
    assert_eq!(
        t.cache.apply_manifest_with_policy(v.manifest(1), UNCAPPED),
        ManifestDisposition::Accepted
    );
    assert_eq!(t.tier(&v.master_public), None);
    v.rotate();
    assert_eq!(t.apply(v.manifest(2)), ManifestDisposition::Accepted);
    assert_eq!(t.tier(&v.master_public), None);
}

#[test]
fn uncapped_update_frees_live_slot() {
    let t = Tiers::new();
    let mut vs = validators(MAX);
    for v in &vs {
        t.promote(v);
    }
    let d = Validator::new();
    assert_eq!(
        t.apply(d.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    assert!(t.cache.note_key_use(&d.signing_public).is_none());

    vs[0].rotate();
    assert_eq!(
        t.cache
            .apply_manifest_with_policy(vs[0].manifest(1), UNCAPPED),
        ManifestDisposition::Accepted
    );
    assert!(t.cache.note_key_use(&d.signing_public).is_some());
    assert_eq!(t.tier(&d.master_public), Some(UntrustedTier::Live));
}

#[test]
fn promote_to_trusted_clears_tier() {
    let t = Tiers::new();
    let mut probation = Validator::new();
    assert_eq!(
        t.apply(probation.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    let seq = t.cache.sequence();
    t.cache.promote_to_trusted(&probation.master_public);
    assert_eq!(t.cache.sequence(), seq + 1);
    assert_eq!(t.tier(&probation.master_public), None);
    probation.rotate();
    assert_eq!(
        t.apply(probation.manifest(1)),
        ManifestDisposition::Accepted
    );

    let live = Validator::new();
    t.promote(&live);
    let seq = t.cache.sequence();
    t.cache.promote_to_trusted(&live.master_public);
    assert_eq!(t.cache.sequence(), seq + 1);
    t.cache.promote_to_trusted(&live.master_public);
    assert_eq!(t.cache.sequence(), seq + 1);

    t.cache.promote_to_trusted(&Validator::new().master_public);
    assert_eq!(t.cache.sequence(), seq + 1);
}

#[test]
fn note_key_use_promotes_probation_key() {
    let t = Tiers::new();
    let v = Validator::new();
    let m = v.manifest(0);
    let serialized = m.serialized.clone();
    assert_eq!(t.apply(m), ManifestDisposition::AcceptedProbation);

    let seq = t.cache.sequence();
    assert_eq!(t.cache.note_key_use(&v.signing_public), Some(serialized));
    assert!(t.cache.sequence() > seq);
    assert!(t.cache.note_key_use(&v.signing_public).is_none());
    assert_eq!(t.cache.sequence(), seq + 1);

    let listed = Validator::new();
    assert_eq!(
        t.cache
            .apply_manifest_with_policy(listed.manifest(0), UNCAPPED),
        ManifestDisposition::Accepted
    );
    assert!(t.cache.note_key_use(&listed.signing_public).is_none());
    assert_eq!(t.tier(&listed.master_public), None);
}

#[test]
fn unknown_signers_bounded() {
    let t = Tiers::new();
    let vs = validators(RECENT + 1);
    for v in &vs {
        assert!(t.cache.note_key_use(&v.signing_public).is_none());
    }
    assert_eq!(
        t.apply(vs[0].manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    assert_eq!(
        t.apply(vs[RECENT].manifest(0)),
        ManifestDisposition::Accepted
    );
}

#[test]
fn live_full_promotion_waits_for_stale_keys() {
    let t = Tiers::new();
    let vs = validators(MAX);
    for v in &vs {
        t.promote(v);
    }
    let d = Validator::new();
    assert_eq!(
        t.apply(d.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    assert!(t.cache.note_key_use(&d.signing_public).is_none());

    t.advance(LIVENESS_WINDOW);
    let seq = t.cache.sequence();
    assert!(t.cache.note_key_use(&d.signing_public).is_some());
    assert!(t.cache.sequence() > seq);
    assert_eq!(t.tier(&d.master_public), Some(UntrustedTier::Live));
    for v in &vs {
        assert_eq!(t.tier(&v.master_public), Some(UntrustedTier::Probation));
        assert_eq!(t.cache.get_master_key(&v.signing_public), v.master_public);
    }
}

#[test]
fn sweep_keeps_active_live_keys() {
    let t = Tiers::new();
    let vs = validators(MAX);
    for v in &vs {
        t.promote(v);
    }
    let d = Validator::new();
    assert_eq!(
        t.apply(d.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );

    t.advance(LIVENESS_WINDOW);
    assert!(t.cache.note_key_use(&vs[0].signing_public).is_none());
    assert!(t.cache.note_key_use(&d.signing_public).is_some());
    assert_eq!(t.tier(&vs[0].master_public), Some(UntrustedTier::Live));
    assert_eq!(t.tier(&vs[1].master_public), Some(UntrustedTier::Probation));
    assert_eq!(t.tier(&vs[2].master_public), Some(UntrustedTier::Probation));
    assert_eq!(t.tier(&d.master_public), Some(UntrustedTier::Live));
}

#[test]
fn sweep_deferred_within_interval() {
    let t = Tiers::new();
    let vs = validators(MAX);
    for v in &vs {
        t.promote(v);
    }
    let d = Validator::new();
    let e = Validator::new();
    assert_eq!(
        t.apply(d.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    assert_eq!(
        t.apply(e.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );

    assert!(t.cache.note_key_use(&d.signing_public).is_none());
    t.advance(UNTRUSTED_SWEEP_MIN_INTERVAL / 2);
    let seq = t.cache.sequence();
    assert!(t.cache.note_key_use(&e.signing_public).is_none());
    assert_eq!(t.cache.sequence(), seq);
    for v in &vs {
        assert_eq!(t.tier(&v.master_public), Some(UntrustedTier::Live));
    }
}

#[test]
fn sweep_demotes_stale_key_before_tier_full() {
    let t = Tiers::new();
    let a = Validator::new();
    t.promote(&a);
    let b = Validator::new();
    assert_eq!(
        t.apply(b.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );

    t.advance(LIVENESS_WINDOW);
    assert!(t.cache.note_key_use(&b.signing_public).is_some());
    assert_eq!(t.tier(&a.master_public), Some(UntrustedTier::Probation));
    assert_eq!(t.cache.get_master_key(&a.signing_public), a.master_public);
    assert_eq!(t.tier(&b.master_public), Some(UntrustedTier::Live));
}

#[test]
fn demotion_into_full_probation_displaces_front() {
    let t = Tiers::new();
    let live = validators(MAX);
    for v in &live {
        t.promote(v);
    }
    let probation = validators(PROBATION);
    t.fill_probation(&probation);

    t.advance(LIVENESS_WINDOW);
    assert!(t.cache.note_key_use(&probation[0].signing_public).is_some());
    assert_eq!(
        t.tier(&probation[0].master_public),
        Some(UntrustedTier::Live)
    );
    for v in &live {
        assert_eq!(t.tier(&v.master_public), Some(UntrustedTier::Probation));
    }
    assert!(!t.cached(&probation[1].master_public));
    assert!(!t.cached(&probation[2].master_public));
    assert_eq!(t.cache.len(), PROBATION + 1);
}

#[test]
fn demotion_orders_by_last_use() {
    let t = Tiers::new();
    let live = validators(MAX);
    for v in &live {
        t.promote(v);
    }
    let probation = validators(PROBATION);
    t.fill_probation(&probation);

    t.advance(LIVENESS_WINDOW / 2);
    for v in &probation {
        assert!(t.cache.note_key_use(&v.signing_public).is_none());
    }
    t.advance(LIVENESS_WINDOW / 2);
    assert!(t.cache.note_key_use(&probation[0].signing_public).is_some());

    assert_eq!(
        t.tier(&probation[0].master_public),
        Some(UntrustedTier::Live)
    );
    for v in &probation[1..] {
        assert_eq!(t.tier(&v.master_public), Some(UntrustedTier::Probation));
    }
    let kept = live.iter().filter(|v| t.cached(&v.master_public)).count();
    assert_eq!(kept, 1);
    assert_eq!(t.cache.len(), PROBATION + 1);
}

#[test]
fn demotion_of_many_keys_interleaves_by_last_use() {
    let minutes = |n: u64| std::time::Duration::from_secs(60 * n);
    let t = Tiers::new();
    let live = validators(MAX);
    for v in &live {
        t.promote(v);
    }
    let probation = validators(PROBATION);
    t.fill_probation(&probation);

    let validate = |from: usize, to: usize| {
        for v in &probation[from..to] {
            assert!(t.cache.note_key_use(&v.signing_public).is_none());
        }
    };
    t.advance(minutes(5));
    validate(0, 4);
    t.advance(minutes(5));
    assert!(t.cache.note_key_use(&live[1].signing_public).is_none());
    t.advance(minutes(5));
    validate(4, 8);
    t.advance(minutes(5));
    assert!(t.cache.note_key_use(&live[2].signing_public).is_none());
    t.advance(minutes(5));
    validate(8, 12);

    t.advance(LIVENESS_WINDOW);
    let newcomer = Validator::new();
    assert!(t.cache.note_key_use(&newcomer.signing_public).is_none());
    assert_eq!(t.apply(newcomer.manifest(0)), ManifestDisposition::Accepted);

    assert!(!t.cached(&live[0].master_public));
    assert!(!t.cached(&probation[0].master_public));
    assert!(!t.cached(&probation[1].master_public));
    assert_eq!(t.cache.len(), PROBATION + 1);

    t.fill_live(&validators(MAX - 1));

    let expected = [
        probation[2].master_public,
        probation[3].master_public,
        live[1].master_public,
        probation[4].master_public,
        probation[5].master_public,
        probation[6].master_public,
        probation[7].master_public,
        live[2].master_public,
        probation[8].master_public,
    ];
    for victim in expected {
        assert!(t.cached(&victim));
        let filler = Validator::new();
        assert_eq!(
            t.admit_validated(&filler),
            ManifestDisposition::AcceptedProbation
        );
        assert!(!t.cached(&victim));
    }
    assert!(t.cached(&probation[9].master_public));
}

#[test]
fn probation_position_refreshes_once_per_interval() {
    let t = Tiers::new();
    for v in validators(MAX) {
        t.promote(&v);
    }
    let probation = validators(PROBATION);
    t.fill_probation(&probation);

    t.advance(UNTRUSTED_SWEEP_MIN_INTERVAL);
    assert!(t.cache.note_key_use(&probation[0].signing_public).is_none());
    t.advance(UNTRUSTED_SWEEP_MIN_INTERVAL / 2);
    assert!(t.cache.note_key_use(&probation[1].signing_public).is_none());
    assert!(t.cache.note_key_use(&probation[0].signing_public).is_none());

    for v in &probation[2..] {
        let filler = Validator::new();
        assert_eq!(
            t.admit_validated(&filler),
            ManifestDisposition::AcceptedProbation
        );
        assert!(!t.cached(&v.master_public));
    }
    assert!(t.cached(&probation[0].master_public));
    assert!(t.cached(&probation[1].master_public));

    let filler = Validator::new();
    assert_eq!(
        t.admit_validated(&filler),
        ManifestDisposition::AcceptedProbation
    );
    assert!(!t.cached(&probation[0].master_public));
    assert!(t.cached(&probation[1].master_public));
}

#[test]
fn probation_position_refreshes_for_frequent_validator() {
    let t = Tiers::new();
    for v in validators(MAX) {
        t.promote(&v);
    }
    let probation = validators(PROBATION);
    t.fill_probation(&probation);

    for _ in 0..5 {
        t.advance(UNTRUSTED_SWEEP_MIN_INTERVAL / 5);
        assert!(t.cache.note_key_use(&probation[0].signing_public).is_none());
        assert!(t.cache.note_key_use(&probation[1].signing_public).is_none());
    }

    let filler = Validator::new();
    assert_eq!(
        t.admit_validated(&filler),
        ManifestDisposition::AcceptedProbation
    );
    assert!(t.cached(&probation[0].master_public));
    assert!(t.cached(&probation[1].master_public));
    assert!(!t.cached(&probation[2].master_public));
}

#[test]
fn displaced_key_returns_live_after_validation() {
    let t = Tiers::new();
    t.fill_live(&validators(MAX));
    let vs = validators(PROBATION);
    t.fill_probation(&vs);
    let newcomer = Validator::new();
    assert_eq!(
        t.admit_validated(&newcomer),
        ManifestDisposition::AcceptedProbation
    );
    assert!(!t.cached(&vs[0].master_public));

    t.advance(LIVENESS_WINDOW);
    assert_eq!(t.admit_validated(&vs[0]), ManifestDisposition::Accepted);
    assert_eq!(t.tier(&vs[0].master_public), Some(UntrustedTier::Live));
}

#[test]
fn probation_full_refuses_unvalidated_new_key() {
    let t = Tiers::new();
    let probation = validators(PROBATION);
    t.fill_probation(&probation);
    let seq = t.cache.sequence();

    let flood = Validator::new();
    assert_eq!(
        t.apply(flood.manifest(0)),
        ManifestDisposition::UntrustedCapacity
    );
    assert!(!t.cached(&flood.master_public));
    assert_eq!(t.cache.sequence(), seq);
    assert_eq!(t.cache.len(), PROBATION);
}

#[test]
fn probation_not_full_admits_unvalidated_new_key() {
    let t = Tiers::new();
    t.fill_probation(&validators(PROBATION - 1));
    let v = Validator::new();
    assert_eq!(
        t.apply(v.manifest(0)),
        ManifestDisposition::AcceptedProbation
    );
    assert_eq!(t.cache.len(), PROBATION);
}

#[test]
fn probation_full_refuses_unknown_revocation() {
    let t = Tiers::new();
    let probation = validators(PROBATION);
    t.fill_probation(&probation);

    let unknown = Validator::new();
    assert_eq!(
        t.apply(unknown.revocation()),
        ManifestDisposition::UntrustedCapacity
    );
    assert!(!t.cached(&unknown.master_public));
    assert_eq!(
        t.apply(probation[0].revocation()),
        ManifestDisposition::AcceptedProbation
    );
    assert!(t.cache.revoked(&probation[0].master_public));
}

#[test]
fn probation_full_forged_signing_key_fails_verification() {
    let t = Tiers::new();
    t.fill_probation(&validators(PROBATION));
    let honest = Validator::new();
    assert!(t.cache.note_key_use(&honest.signing_public).is_none());

    // A manifest naming the honest signing key but signed by another key
    // gets past the admission check, then fails verification.
    let forger = Validator::new();
    let (mut st, ..) = forger.object(0);
    st.set_field_vl(
        protocol::get_field_by_symbol("sfSigningPubKey"),
        honest.signing_public.as_bytes(),
    );
    let forged = deserialize_manifest(&serialize(&st)).expect("forged manifest parses");
    assert_eq!(t.apply(forged), ManifestDisposition::Invalid);
    assert!(!t.cached(&forger.master_public));
    assert_eq!(t.cache.len(), PROBATION);
}
