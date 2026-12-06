//! App-level wiring for the generic `Validations<Adaptor>` tracker
//! against real `STValidation`/`Ledger` types, plus the `NetworkOPs`
//! validation-ingress support types (`RclValidationJournal`,
//! `RclValidationAcceptanceSink`, `RclValidationTrustSource`) and the
//! `SharedAppValidations<Clock>` handle used throughout
//! `network_ops_validation_runtime.rs`, `application_root.rs`, and
//! `validator_list.rs`. Ported from `RCLValidations.h`'s
//! `handleNewValidation` free function and the app-level ownership that
//! wraps `RCLValidations` in the reference `Application`.

use std::sync::{Arc, Mutex};

use basics::base_uint::Uint256;
use consensus::rcl_support::Validations;
use consensus::rcl_support::validations::PreferredLclDiagnostic;
use protocol::{PublicKey, STValidation, calc_node_id};

use crate::consensus::rcl_validation::{RclValidatedLedger, RclValidation, RclValidationsAdaptor};
use crate::ledger::ledger_master_runtime::AppLedgerMasterRuntime;

/// Journal sink for validation-processing diagnostics. Matches the
/// reference's `beast::Journal` usage inside `handleNewValidation`.
pub trait RclValidationJournal {
    fn trace(&self, message: &str);
    fn info(&self, message: &str);
    fn error(&self, message: &str);
    fn warn(&self, message: &str);
}

/// Resolves trusted/listed signing keys for a validator identity. Matches
/// the reference's `ValidatorList::getTrustedKey` / `getListedKey` usage
/// inside `handleNewValidation`.
pub trait RclValidationTrustSource {
    fn get_trusted_key(&self, identity: &PublicKey) -> Option<PublicKey>;
    fn get_listed_key(&self, identity: &PublicKey) -> Option<PublicKey>;
}

/// Persists validations for later retrieval (e.g. by RPC or local
/// storage). Matches the reference's `Application::getValidationsDB`
/// forwarding: `handleNewValidation` calls this fire-and-forget for every
/// full validation, trusted or not, once it has been accepted as current.
///
/// Distinct from [`SharedAppValidations::store`] (which returns a
/// [`RclValidationsStoreView`] over the tracker's own historical query
/// surface, matching the reference's `RCLValidations` being both tracker
/// and queryable store in one type) -- this trait is the narrower
/// external-persistence hook passed into [`handle_new_validation_with_store`],
/// kept separate so a caller can plug in real disk/database persistence
/// without that concern leaking into the query-facing `store()` accessor.
pub trait RclValidationPersistence: Send + Sync {
    fn persist(&self, validation: &STValidation);
}

/// A no-op persistence hook, used where the caller has no external
/// validation storage configured.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullRclValidationPersistence;

impl RclValidationPersistence for NullRclValidationPersistence {
    fn persist(&self, _validation: &STValidation) {}
}

/// Notified synchronously when a validation for the *current* working
/// ledger is accepted, so the caller (typically `NetworkOPs`) can trigger
/// an immediate `checkAccept`-style re-evaluation of whether that ledger
/// now has enough validation support to promote, without waiting for the
/// next timer tick. Matches the reference's
/// `app_.getLedgerMaster().checkAccept(ledgerHash, ledgerSeq)` call at the
/// end of `NetworkOPsImp::recvValidation`.
pub trait RclValidationAcceptanceSink {
    fn check_accept(&self, ledger_hash: Uint256, ledger_seq: u32);
}

/// A view over [`SharedAppValidations`]'s tracker exposing its historical
/// query surface, matching the reference's `RCLValidations` being usable
/// directly as both the live tracker and a queryable store of past
/// validations. Returned by [`SharedAppValidations::store`] so callers
/// (see `xrpld/main`'s ledger-catch-up and fee-voting logic) can chain
/// `.validations().store().trusted_for_ledger_by_sequence(...)` /
/// `.fees_for_ledger(...)` directly.
pub struct RclValidationsStoreView<'a, Clock: crate::state::time_keeper::TimeKeeperClock> {
    shared: &'a SharedAppValidations<Clock>,
}

impl<Clock: crate::state::time_keeper::TimeKeeperClock + 'static>
    RclValidationsStoreView<'_, Clock>
{
    /// The signer public keys of trusted, full validations tracked for
    /// `ledger_id` at sequence `seq`. Matches the reference's
    /// `RCLValidations::getTrustedForLedger` usage in
    /// `NegativeUNLVote`/ledger-catch-up code (see `xrpld/main`'s
    /// `try_promote_ledger_with_validations` and negative-UNL voting call
    /// sites, which feed the result directly into
    /// `ValidatorList::negative_unl_filter_validations(Vec<STValidation>)`).
    /// Returns owned `STValidation`s (cloned out of the tracker's shared
    /// `Arc<STValidation>` wrapper) rather than just signer keys, since
    /// that filter needs the full validation to look up the signer's
    /// current master key.
    pub fn trusted_for_ledger_by_sequence(
        &self,
        ledger_id: Uint256,
        seq: u32,
    ) -> Vec<STValidation> {
        self.shared
            .inner
            .lock()
            .expect("shared app validations mutex must not be poisoned")
            .get_trusted_for_ledger(&ledger_id, seq)
            .into_iter()
            .map(|wrapped| (*wrapped).clone())
            .collect()
    }

    /// Fees reported by trusted, full validators for `ledger_id`,
    /// substituting `base_fee` for any validation that did not report a
    /// load fee. Matches `Validations::fees`; the `seq` parameter is
    /// accepted for call-site symmetry with `trusted_for_ledger_by_sequence`
    /// but not used for filtering -- the reference's own `fees()` likewise
    /// has no sequence filter, since fee-voting only cares about which
    /// ledger id validators are on, not which round each individual
    /// validation was issued in.
    pub fn fees_for_ledger(&self, ledger_id: Uint256, _seq: u32, base_fee: u32) -> Vec<u32> {
        self.shared
            .inner
            .lock()
            .expect("shared app validations mutex must not be poisoned")
            .fees(&ledger_id, base_fee)
    }
}

/// The concrete `Validations<RclValidationsAdaptor>` instantiation used by
/// the running node. Matches the reference's `RCLValidations` alias.
pub type RclValidationsInner = Validations<RclValidationsAdaptor>;

/// Shared, clonable handle to the node's validation tracker plus its
/// persistence store, generic over the time-keeper clock so it can be
/// constructed against either the system clock or a deterministic test
/// clock. Matches the reference's `Application`-owned `RCLValidations&`
/// accessor, minus the `Application` coupling.
pub struct SharedAppValidations<Clock: crate::state::time_keeper::TimeKeeperClock> {
    inner: Arc<Mutex<RclValidationsInner>>,
    persistence: Arc<dyn RclValidationPersistence>,
    ledger_master_state: Arc<crate::ledger::ledger_master_state::SharedLedgerMasterState>,
    journal: Arc<crate::state::app_registry::AppJournal>,
    ledger_master_runtime: Arc<Mutex<Option<Arc<AppLedgerMasterRuntime>>>>,
    _clock: std::marker::PhantomData<Clock>,
}

impl<Clock: crate::state::time_keeper::TimeKeeperClock> std::fmt::Debug
    for SharedAppValidations<Clock>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedAppValidations")
            .finish_non_exhaustive()
    }
}

impl<Clock: crate::state::time_keeper::TimeKeeperClock> Clone for SharedAppValidations<Clock> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            persistence: Arc::clone(&self.persistence),
            ledger_master_state: Arc::clone(&self.ledger_master_state),
            journal: Arc::clone(&self.journal),
            ledger_master_runtime: Arc::clone(&self.ledger_master_runtime),
            _clock: std::marker::PhantomData,
        }
    }
}

impl<Clock: crate::state::time_keeper::TimeKeeperClock + 'static> SharedAppValidations<Clock> {
    /// Construct a new shared validations tracker bound to `time_keeper`'s
    /// network-time source (see [`RclValidationsAdaptor::new`]),
    /// `ledger_master_state` (consulted for ledger-close-time-driven
    /// staleness bookkeeping shared with the rest of the ledger-master
    /// subsystem), and `journal` for diagnostics. Matches the reference's
    /// `Application`-owned `RCLValidations` construction, which similarly
    /// threads the shared clock and journal through at startup.
    pub fn new(
        time_keeper: Arc<crate::state::time_keeper::TimeKeeper<Clock>>,
        ledger_master_state: Arc<crate::ledger::ledger_master_state::SharedLedgerMasterState>,
        journal: Arc<crate::state::app_registry::AppJournal>,
    ) -> Self {
        let now_source = move || time_keeper.close_time();
        let adaptor = RclValidationsAdaptor::new(now_source);
        Self {
            inner: Arc::new(Mutex::new(Validations::new(
                consensus::rcl_support::ValidationParms::default(),
                adaptor,
            ))),
            persistence: Arc::new(NullRclValidationPersistence),
            ledger_master_state,
            journal,
            ledger_master_runtime: Arc::new(Mutex::new(None)),
            _clock: std::marker::PhantomData,
        }
    }

    /// Attach an external validation persistence hook (defaults to a
    /// no-op when constructed via [`Self::new`]).
    pub fn with_persistence(mut self, persistence: Arc<dyn RclValidationPersistence>) -> Self {
        self.persistence = persistence;
        self
    }

    /// The raw validation tracker, guarded by a `std::sync::Mutex` (a
    /// separate lock layer from `Validations<A>`'s own internal
    /// `parking_lot::Mutex`, which only guards that struct's private
    /// bookkeeping). Callers such as `handle_new_validation_with_store`
    /// lock this to get exclusive access to call through to the tracker.
    pub fn validations(&self) -> &Mutex<RclValidationsInner> {
        &self.inner
    }

    /// The external validation persistence hook.
    pub fn persistence(&self) -> &Arc<dyn RclValidationPersistence> {
        &self.persistence
    }

    /// A queryable view over this tracker's historical validation data.
    /// Matches the reference's `RCLValidations` being directly usable for
    /// both live tracking and historical queries; see
    /// [`RclValidationsStoreView`].
    pub fn store(&self) -> RclValidationsStoreView<'_, Clock> {
        RclValidationsStoreView { shared: self }
    }

    /// The ledger-master state this tracker was constructed against.
    pub fn ledger_master_state(
        &self,
    ) -> &Arc<crate::ledger::ledger_master_state::SharedLedgerMasterState> {
        &self.ledger_master_state
    }

    /// The diagnostics journal this tracker was constructed against.
    pub fn journal(&self) -> &Arc<crate::state::app_registry::AppJournal> {
        &self.journal
    }

    /// Register a newly-validated ledger with the underlying adaptor so
    /// `Validations::add`'s trie bookkeeping can resolve its ancestry.
    /// Matches the reference's `RCLValidationsAdaptor::onLedgerAcquired`-style
    /// hook, called wherever the node processes a newly built or acquired
    /// ledger.
    pub fn register_ledger(&self, ledger: &ledger::Ledger) {
        let validated_ledger = RclValidatedLedger::from_ledger(ledger);
        let validations = self
            .inner
            .lock()
            .expect("shared app validations mutex must not be poisoned");
        validations.adaptor().register_ledger(ledger);
        validations.on_ledger_acquired(validated_ledger);
    }

    /// Retract a provisional resolver ledger after its NodeStore durability
    /// fence failed, so validation ancestry lookup cannot retain it.
    pub fn unregister_ledger(&self, hash: basics::base_uint::Uint256) -> bool {
        let validations = self
            .inner
            .lock()
            .expect("shared app validations mutex must not be poisoned");
        let removed = validations.adaptor().unregister_ledger(hash);
        validations.on_ledger_unacquired(&hash);
        removed
    }

    /// Return the preferred-LCL decision together with sampled diagnostic
    /// state identifying whether it came from the validation trie, pending
    /// acquisition fallback, or peer fallback. This preserves the selection
    /// behavior of `Validations::getPreferredLCL`.
    pub fn preferred_lcl_diagnostic(
        &self,
        lcl: &RclValidatedLedger,
        min_seq: u32,
        peer_counts: &std::collections::BTreeMap<Uint256, u32>,
    ) -> PreferredLclDiagnostic<u32, Uint256> {
        self.inner
            .lock()
            .expect("shared app validations mutex must not be poisoned")
            .get_preferred_lcl_diagnostic(lcl, min_seq, peer_counts)
    }

    /// Align validation-recovery proof ownership with the coordinator's
    /// actual stable anchor and latest successor before observing a new tip.
    pub fn reconcile_validation_recovery_latch(
        &self,
        actual_anchor: Option<(u32, Uint256)>,
        actual_candidate: Option<(u32, Uint256)>,
    ) {
        self.inner
            .lock()
            .expect("shared app validations mutex must not be poisoned")
            .reconcile_validation_recovery_latch(actual_anchor, actual_candidate);
    }

    /// Number of trusted, full validations tracked for `ledger_hash`.
    /// Matches `Validations::numTrustedForLedger`, exposed directly since
    /// `bootstrap.rs`'s catch-up loop calls this without needing the full
    /// tracker.
    pub fn num_trusted_for_ledger(&self, ledger_hash: Uint256) -> usize {
        self.inner
            .lock()
            .expect("shared app validations mutex must not be poisoned")
            .num_trusted_for_ledger(&ledger_hash)
    }

    /// Fees reported by trusted, full validators for `ledger_id`.
    /// Matches `Validations::fees`; delegates to the inner tracker's
    /// `fees()` method.
    pub fn fees_for_ledger(&self, ledger_id: Uint256, _seq: u32, base_fee: u32) -> Vec<u32> {
        self.inner
            .lock()
            .expect("shared app validations mutex must not be poisoned")
            .fees(&ledger_id, base_fee)
    }

    /// Attach (or detach) the ledger master runtime this validations
    /// tracker should coordinate with when ledgers are attached/rotated.
    /// Returns the previously-attached runtime, if any. This is a thin
    /// bookkeeping slot -- `Validations<RclValidationsAdaptor>` resolves
    /// ledger ancestry through `register_ledger`/`acquire`, not through
    /// this runtime directly; it is retained here purely so
    /// `ApplicationRoot::attach_ledger_master_runtime` has a place to wire
    /// the two together for future extension (e.g. auto-registering newly
    /// validated ledgers).
    pub fn set_ledger_master_runtime(
        &self,
        runtime: Option<Arc<AppLedgerMasterRuntime>>,
    ) -> Option<Arc<AppLedgerMasterRuntime>> {
        let mut slot = self
            .ledger_master_runtime
            .lock()
            .expect("shared app validations ledger master runtime mutex must not be poisoned");
        let previous = std::mem::replace(&mut *slot, runtime.clone());
        self.inner
            .lock()
            .expect("shared app validations mutex must not be poisoned")
            .adaptor()
            .set_ledger_master_runtime(runtime);
        previous
    }

    /// Provide the application-owned cache/provider/current-closed-LCL
    /// exact-hash lookup path to the validation adaptor. This is wired independently of
    /// inbound acquisition because it must complete before `GetConsL2` is
    /// scheduled, matching rippled's `LedgerMaster::getLedgerByHash` call.
    pub fn set_loaded_ledger_runtime(
        &self,
        runtime: Option<Arc<crate::ledger::loaded_ledger_runtime::AppLoadedLedgerRuntime>>,
    ) {
        self.inner
            .lock()
            .expect("shared app validations mutex must not be poisoned")
            .adaptor()
            .set_loaded_ledger_runtime(runtime);
    }

    /// Provide the overlay to the inner validation adaptor so it can resolve
    /// ledger sequence numbers from peers when the local cache misses.
    pub fn set_overlay(&self, overlay: Option<Arc<overlay::runtime::overlay_impl::OverlayImpl>>) {
        self.inner
            .lock()
            .expect("shared app validations mutex must not be poisoned")
            .adaptor()
            .set_overlay(overlay);
    }

    /// Provide the application job queue for reference-equivalent deferred
    /// consensus-ledger cache-miss acquisition work.
    pub fn set_job_queue(&self, job_queue: Option<Arc<crate::job::job_queue::JobQueue>>) {
        self.inner
            .lock()
            .expect("shared app validations mutex must not be poisoned")
            .adaptor()
            .set_job_queue(job_queue);
    }
}

/// rippled 3.5.0 `signerNodeID` (16b144b423): a trusted signer's NodeID is
/// derived from its trusted master key without a second lookup; an untrusted
/// signer's from the master key `master_key_of` returns for it.
pub fn signer_node_id(
    signer: &PublicKey,
    trusted_master: Option<PublicKey>,
    master_key_of: impl FnOnce(&PublicKey) -> PublicKey,
) -> protocol::NodeId {
    calc_node_id(&trusted_master.unwrap_or_else(|| master_key_of(signer)))
}

/// Process a newly-received validation against the tracker, mirroring the
/// reference's `handleNewValidation` free function: resolve the signer's
/// trust status via `trust_source`, add it to `validations`, notify
/// `accept_sink` if it became the current validation for its round, and
/// persist it via `store` regardless of trust (matching the reference's
/// unconditional store-on-accept behavior).
///
/// rippled 3.5.0: a validation whose signer is neither trusted nor listed is
/// not added, and the status is `None` (19000f18d4). The validation's NodeID
/// is set from the master key its signer maps to now, since a manifest
/// applied after deserialization can change it, and a validation this node
/// signed is marked untrusted once a manifest has revoked or replaced its
/// signing key (252bf7bccc).
///
/// Every current trusted validation returns acceptance work. The caller must
/// run that work after releasing the validations mutex so each arrival can
/// re-evaluate quorum without self-deadlocking.
pub fn handle_new_validation_with_store(
    trust_source: &dyn RclValidationTrustSource,
    validations: &mut RclValidationsInner,
    validation: &mut STValidation,
    bypass_accept: bool,
    persistence: Option<&dyn RclValidationPersistence>,
    journal: Option<&dyn RclValidationJournal>,
) -> (Option<consensus::ValidationStatus>, Option<(Uint256, u32)>) {
    let signing_key = *validation.get_signer_public();

    // A validation arrives trusted only when this node signed it; a manifest
    // applied during the round can revoke or replace that signing key.
    let trusted_master_key = trust_source.get_trusted_key(&signing_key);
    if trusted_master_key.is_some() {
        if !validation.is_trusted() {
            validation.set_trusted();
        }
    } else if validation.is_trusted() {
        validation.set_untrusted();
        if let Some(journal) = journal {
            journal.warn(&format!(
                "This node's validation is signed with {}, a key no longer trusted",
                signing_key.to_node_public_base58()
            ));
        }
    }

    // Validators are tracked under the master key of a trusted or listed
    // signer. A signer on no list is not tracked at all.
    let Some(master_key) = trusted_master_key.or_else(|| trust_source.get_listed_key(&signing_key))
    else {
        return (None, None);
    };
    let node_id = calc_node_id(&master_key);
    validation.set_node_id(node_id);
    let wrapped = RclValidation::new(Arc::new(validation.clone()));
    let status = validations.add(node_id, wrapped);

    if let Some(journal) = journal {
        journal.trace(&format!(
            "handleNewValidation: {status} for ledger {}",
            validation.get_ledger_hash()
        ));
    }

    let mut check_accept_args = None;
    if status == consensus::ValidationStatus::Current {
        if validation.is_trusted() && !bypass_accept {
            // Matches the reference (RCLValidations.cpp):
            // `if (outcome == ValStatus::current && isTrusted)`
            //     `app.getLedgerMaster().checkAccept(...)`.
            // Returning the args here instead of invoking the sink directly
            // lets the caller run it AFTER releasing the validations lock it
            // is holding, avoiding a self-deadlock (num_trusted_for_ledger
            // inside check_accept re-locks the same mutex).
            check_accept_args = Some((
                validation.get_ledger_hash(),
                validation.get_field_u32(protocol::get_field_by_symbol("sfLedgerSequence")),
            ));
        }
        if let Some(persistence) = persistence {
            persistence.persist(validation);
        }
    }

    (Some(status), check_accept_args)
}

/// Marker type distinguishing the ledger type used by
/// [`SharedAppValidations`] from the generic `A::Ledger` associated type,
/// kept here purely for documentation discoverability from
/// `rcl_consensus.rs`.
pub type SharedAppValidationsLedger = RclValidatedLedger;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::ledger_master_state::{
        LedgerMasterCloseTimeProvider, SharedLedgerMasterState,
    };
    use crate::state::app_registry::AppJournal;
    use crate::state::time_keeper::{SystemTimeKeeperClock, TimeKeeper};
    use protocol::{
        KeyType, calc_node_id, derive_public_key, generate_secret_key, get_field_by_symbol,
        random_seed,
    };

    struct AllTrusted;
    impl RclValidationTrustSource for AllTrusted {
        fn get_trusted_key(&self, identity: &PublicKey) -> Option<PublicKey> {
            Some(*identity)
        }
        fn get_listed_key(&self, identity: &PublicKey) -> Option<PublicKey> {
            Some(*identity)
        }
    }

    struct NoneTrusted;
    impl RclValidationTrustSource for NoneTrusted {
        fn get_trusted_key(&self, _identity: &PublicKey) -> Option<PublicKey> {
            None
        }
        fn get_listed_key(&self, _identity: &PublicKey) -> Option<PublicKey> {
            None
        }
    }

    struct SharedMasterKey {
        master_key: PublicKey,
    }

    impl RclValidationTrustSource for SharedMasterKey {
        fn get_trusted_key(&self, _identity: &PublicKey) -> Option<PublicKey> {
            Some(self.master_key)
        }

        fn get_listed_key(&self, _identity: &PublicKey) -> Option<PublicKey> {
            Some(self.master_key)
        }
    }

    fn signed_validation(ledger_hash: Uint256, seq: u32, sign_time: u32) -> STValidation {
        let seed = random_seed();
        let secret_key = generate_secret_key(KeyType::Secp256k1, &seed)
            .expect("secret key generation should succeed");
        let public_key = derive_public_key(KeyType::Secp256k1, &secret_key)
            .expect("public key derivation should succeed");
        let node_id = calc_node_id(&public_key);

        STValidation::new_signed(sign_time, &public_key, node_id, &secret_key, |v| {
            v.set_field_h256(get_field_by_symbol("sfLedgerHash"), ledger_hash);
            v.set_field_u32(get_field_by_symbol("sfLedgerSequence"), seq);
            v.set_field_u32(get_field_by_symbol("sfFlags"), protocol::VF_FULL_VALIDATION);
        })
        .expect("validation signing should succeed")
    }

    fn shared_validations() -> (SharedAppValidations<SystemTimeKeeperClock>, u32) {
        let time_keeper = Arc::new(TimeKeeper::new());
        let now = time_keeper.close_time().as_seconds();
        let close_time_provider =
            Arc::clone(&time_keeper) as Arc<dyn LedgerMasterCloseTimeProvider>;
        let ledger_master_state = Arc::new(SharedLedgerMasterState::new(close_time_provider));
        (
            SharedAppValidations::new(
                time_keeper,
                ledger_master_state,
                Arc::new(AppJournal::new("Validations")),
            ),
            now,
        )
    }

    #[test]
    fn handle_new_validation_marks_trusted_and_returns_current() {
        let (shared, now) = shared_validations();
        let ledger = ledger::Ledger::from_ledger_seq_and_close_time(1, 100, false);
        shared.register_ledger(&ledger);
        let ledger_hash = *ledger.header().hash.as_uint256();

        let mut validation = signed_validation(ledger_hash, 1, now);
        let mut inner = shared.validations().lock().unwrap();
        let status = handle_new_validation_with_store(
            &AllTrusted,
            &mut inner,
            &mut validation,
            false,
            None,
            None,
        )
        .0;

        assert_eq!(status, Some(consensus::ValidationStatus::Current));
        assert!(validation.is_trusted());
    }

    #[test]
    fn handle_new_validation_marks_untrusted_when_not_listed() {
        let (shared, now) = shared_validations();
        let ledger = ledger::Ledger::from_ledger_seq_and_close_time(1, 100, false);
        shared.register_ledger(&ledger);
        let ledger_hash = *ledger.header().hash.as_uint256();

        let mut validation = signed_validation(ledger_hash, 1, now);
        let mut inner = shared.validations().lock().unwrap();
        let _ = handle_new_validation_with_store(
            &NoneTrusted,
            &mut inner,
            &mut validation,
            false,
            None,
            None,
        );

        assert!(!validation.is_trusted());
    }

    #[test]
    fn handle_new_validation_uses_master_key_identity_for_rotated_signing_keys() {
        let (shared, now) = shared_validations();
        let mut first_ledger = ledger::Ledger::from_ledger_seq_and_close_time(1, 100, false);
        let mut first_header = first_ledger.header();
        first_header.hash = basics::sha_map_hash::SHAMapHash::new(Uint256::from_u64(1));
        first_ledger.set_ledger_info(first_header);
        let mut second_ledger = ledger::Ledger::from_ledger_seq_and_close_time(1, 101, false);
        let mut second_header = second_ledger.header();
        second_header.hash = basics::sha_map_hash::SHAMapHash::new(Uint256::from_u64(2));
        second_ledger.set_ledger_info(second_header);
        shared.register_ledger(&first_ledger);
        shared.register_ledger(&second_ledger);

        let master_secret = generate_secret_key(KeyType::Secp256k1, &random_seed())
            .expect("master secret key generation should succeed");
        let master_key = derive_public_key(KeyType::Secp256k1, &master_secret)
            .expect("master public key derivation should succeed");
        let trust_source = SharedMasterKey { master_key };

        let mut first = signed_validation(*first_ledger.header().hash.as_uint256(), 1, now);
        let mut second = signed_validation(*second_ledger.header().hash.as_uint256(), 1, now);
        let mut inner = shared.validations().lock().unwrap();

        assert_eq!(
            handle_new_validation_with_store(
                &trust_source,
                &mut inner,
                &mut first,
                false,
                None,
                None,
            )
            .0,
            Some(consensus::ValidationStatus::Current)
        );
        assert_eq!(
            handle_new_validation_with_store(
                &trust_source,
                &mut inner,
                &mut second,
                false,
                None,
                None,
            )
            .0,
            Some(consensus::ValidationStatus::Conflicting)
        );
    }

    #[test]
    fn num_trusted_for_ledger_reflects_added_validation() {
        let (shared, now) = shared_validations();
        let ledger = ledger::Ledger::from_ledger_seq_and_close_time(1, 100, false);
        shared.register_ledger(&ledger);
        let ledger_hash = *ledger.header().hash.as_uint256();

        let mut validation = signed_validation(ledger_hash, 1, now);
        {
            let mut inner = shared.validations().lock().unwrap();
            let _ = handle_new_validation_with_store(
                &AllTrusted,
                &mut inner,
                &mut validation,
                false,
                None,
                None,
            );
        }

        assert_eq!(shared.num_trusted_for_ledger(ledger_hash), 1);
    }

    struct ListedOnly {
        master_key: PublicKey,
    }

    impl RclValidationTrustSource for ListedOnly {
        fn get_trusted_key(&self, _identity: &PublicKey) -> Option<PublicKey> {
            None
        }
        fn get_listed_key(&self, _identity: &PublicKey) -> Option<PublicKey> {
            Some(self.master_key)
        }
    }

    // rippled 3.5.0 19000f18d4: a validation whose signer is on no list is
    // not tracked, and the outcome is unset.
    #[test]
    fn handle_new_validation_does_not_track_a_signer_on_no_list() {
        let (shared, now) = shared_validations();
        let ledger = ledger::Ledger::from_ledger_seq_and_close_time(1, 100, false);
        shared.register_ledger(&ledger);
        let ledger_hash = *ledger.header().hash.as_uint256();

        let mut validation = signed_validation(ledger_hash, 1, now);
        validation.set_untrusted();
        let mut inner = shared.validations().lock().unwrap();
        let (status, accept) = handle_new_validation_with_store(
            &NoneTrusted,
            &mut inner,
            &mut validation,
            false,
            None,
            None,
        );
        assert_eq!(status, None);
        assert_eq!(accept, None);
        assert_eq!(inner.size_of_current_cache(), 0);
        assert_eq!(inner.size_of_seq_enforcers_cache(), 0);
    }

    // rippled 3.5.0 252bf7bccc: the validation is stored under, and carries,
    // the NodeID of the master key its signer maps to now.
    #[test]
    fn handle_new_validation_sets_the_node_id_from_the_master_key() {
        let (shared, now) = shared_validations();
        let ledger = ledger::Ledger::from_ledger_seq_and_close_time(1, 100, false);
        shared.register_ledger(&ledger);
        let ledger_hash = *ledger.header().hash.as_uint256();

        let master_secret = generate_secret_key(KeyType::Secp256k1, &random_seed())
            .expect("master secret key generation should succeed");
        let master_key = derive_public_key(KeyType::Secp256k1, &master_secret)
            .expect("master public key derivation should succeed");
        let mut validation = signed_validation(ledger_hash, 1, now);
        validation.set_untrusted();
        assert_ne!(validation.get_node_id(), calc_node_id(&master_key));
        let mut inner = shared.validations().lock().unwrap();
        let (status, _) = handle_new_validation_with_store(
            &ListedOnly { master_key },
            &mut inner,
            &mut validation,
            false,
            None,
            None,
        );
        assert_eq!(status, Some(consensus::ValidationStatus::Current));
        assert!(!validation.is_trusted());
        assert_eq!(validation.get_node_id(), calc_node_id(&master_key));
    }

    // rippled 3.5.0 252bf7bccc: this node's own validation, which arrives
    // trusted, is marked untrusted once its signing key is no longer trusted.
    #[test]
    fn handle_new_validation_untrusts_a_local_validation_with_a_replaced_key() {
        let (shared, now) = shared_validations();
        let ledger = ledger::Ledger::from_ledger_seq_and_close_time(1, 100, false);
        shared.register_ledger(&ledger);
        let ledger_hash = *ledger.header().hash.as_uint256();

        let mut validation = signed_validation(ledger_hash, 1, now);
        validation.set_trusted();
        let mut inner = shared.validations().lock().unwrap();
        let _ = handle_new_validation_with_store(
            &NoneTrusted,
            &mut inner,
            &mut validation,
            false,
            None,
            None,
        );
        assert!(!validation.is_trusted());
    }

    #[test]
    fn signer_node_id_uses_the_trusted_master_without_a_lookup() {
        let seed = random_seed();
        let secret = generate_secret_key(KeyType::Secp256k1, &seed).expect("secret");
        let signer = derive_public_key(KeyType::Secp256k1, &secret).expect("public");
        let master_secret =
            generate_secret_key(KeyType::Secp256k1, &random_seed()).expect("secret");
        let master = derive_public_key(KeyType::Secp256k1, &master_secret).expect("public");
        assert_eq!(
            signer_node_id(&signer, Some(master), |_| panic!(
                "no lookup for a trusted signer"
            )),
            calc_node_id(&master)
        );
        assert_eq!(
            signer_node_id(&signer, None, |_| master),
            calc_node_id(&master)
        );
    }
}
