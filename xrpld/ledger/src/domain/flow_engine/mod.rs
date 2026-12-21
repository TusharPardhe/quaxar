//! Full reference flow engine parity.

pub mod steps;
pub mod strand_builder;
pub mod strand_flow;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    rc::Rc,
};

use basics::base_uint::Uint256;
use protocol::{AccountID, Asset, Keylet, LedgerEntryType, MPTIssue, STAmount, Ter};

const MAX_AMM_ITERATIONS: u16 = 30;

#[derive(Debug, Clone)]
pub struct AmmContext {
    inner: Rc<RefCell<AmmContextState>>,
}

#[derive(Debug)]
struct AmmContextState {
    account: AccountID,
    multi_path: bool,
    amm_used: bool,
    iterations: u16,
    initial_balances: HashMap<(Asset, Asset), (STAmount, STAmount)>,
}

impl AmmContext {
    pub fn new(account: AccountID, multi_path: bool) -> Self {
        Self {
            inner: Rc::new(RefCell::new(AmmContextState {
                account,
                multi_path,
                amm_used: false,
                iterations: 0,
                initial_balances: HashMap::new(),
            })),
        }
    }

    pub fn account(&self) -> AccountID {
        self.inner.borrow().account
    }
    pub fn multi_path(&self) -> bool {
        self.inner.borrow().multi_path
    }
    pub fn set_multi_path(&self, value: bool) {
        self.inner.borrow_mut().multi_path = value;
    }
    pub fn set_amm_used(&self) {
        self.inner.borrow_mut().amm_used = true;
    }
    pub fn clear(&self) {
        self.inner.borrow_mut().amm_used = false;
    }
    pub fn update(&self) {
        let mut state = self.inner.borrow_mut();
        if state.amm_used {
            state.iterations += 1;
        }
        state.amm_used = false;
    }
    pub fn iterations(&self) -> u16 {
        self.inner.borrow().iterations
    }
    pub fn max_iterations_reached(&self) -> bool {
        self.iterations() >= MAX_AMM_ITERATIONS
    }
    pub fn initial_balances(
        &self,
        book: (Asset, Asset),
        current: &(STAmount, STAmount),
    ) -> (STAmount, STAmount) {
        let mut state = self.inner.borrow_mut();
        if let Some(initial) = state.initial_balances.get(&book) {
            return initial.clone();
        }
        state.initial_balances.insert(book, current.clone());
        state
            .initial_balances
            .insert((book.1, book.0), (current.1.clone(), current.0.clone()));
        current.clone()
    }
}

/// A Strand is an ordered sequence of StepKind from source to destination.
pub type Strand = Vec<StepKind>;

/// Cancellation-only counterpart to rippled's `psbCancel`.
///
/// A direct OfferCreate crossing records offers that must be removed even when
/// the tentative flow sandbox is discarded (self-crossed, malformed, or unfunded).
/// Flow sandboxes remain disposable and therefore never own these deletions:
/// after the flow outcome is known, the caller applies this accumulator to the
/// transaction view with the canonical offer deletion helper. This deliberately
/// cannot carry transfers or partial trade state from a dry strand.
#[derive(Debug, Clone, Default)]
pub struct SelfCrossCancellation {
    offer_keys: Rc<RefCell<BTreeSet<Uint256>>>,
    /// FlowOfferStream puts an unfunded or tiny reduced offer in its
    /// permanent-removal set only when the owner's funds in the "all funds"
    /// view equal the funds the working view observed. In rippled that view
    /// (StrandFlow `afView`) is the flow sandbox at the START OF THE CURRENT
    /// STRAND, which already includes earlier liquidity passes, not the
    /// transaction's pristine view. Each strand resolves these candidates
    /// against its own parent with `resolve_funding_against`.
    funding_sensitive_offer_keys: Rc<RefCell<BTreeMap<Uint256, STAmount>>>,
    /// Offers recorded during the current liquidity pass. rippled deletes
    /// `ofrsToRm` from the flow sandbox after every pass, so later passes do
    /// not see them.
    iteration_keys: Rc<RefCell<BTreeSet<Uint256>>>,
    /// Offers this pass added to the permanent set (rippled
    /// `ofrsToRmOnFail`). rippled 4f1af6369d adds a pass's offers to that
    /// set only at the end of the pass, and leaves out those whose removal
    /// may be caused by earlier passes (see `keep_only_on_success`).
    pass_new_keys: Rc<RefCell<BTreeSet<Uint256>>>,
    /// Whether the strand being executed marked any offer for removal
    /// (rippled: its `StrandResult::ofrsToRm` is not empty).
    strand_recorded: Rc<std::cell::Cell<bool>>,
    /// rippled #8772 `FlowOfferStream::selfCrossed_`: offers removed because
    /// the taker crossed its own offer, over all strands and runs. Their
    /// removal is caused by the transaction, so with fixCleanup3_6_0 it is
    /// not persistent.
    self_crossed_keys: Rc<RefCell<BTreeSet<Uint256>>>,
}

impl SelfCrossCancellation {
    /// rippled #8772 `FlowOfferStream::rmSelfCrossedOffer`: mark an offer the
    /// taker crossed with its own new offer for removal.
    pub fn record_self_crossed(&self, offer_key: Uint256) {
        self.record(offer_key);
        self.self_crossed_keys.borrow_mut().insert(offer_key);
    }

    /// Whether `offer_key` was removed because the taker crossed its own
    /// offer (rippled `selfCrossedOffers`).
    pub fn is_self_crossed(&self, offer_key: &Uint256) -> bool {
        self.self_crossed_keys.borrow().contains(offer_key)
    }

    pub fn record(&self, offer_key: Uint256) {
        self.strand_recorded.set(true);
        if self.offer_keys.borrow_mut().insert(offer_key) {
            self.pass_new_keys.borrow_mut().insert(offer_key);
        }
        self.iteration_keys.borrow_mut().insert(offer_key);
    }

    /// The offers the current liquidity pass marked for removal (rippled
    /// `ofrsToRm`), in key order, clearing the pass's set.
    pub fn take_iteration_keys(&self) -> BTreeSet<Uint256> {
        std::mem::take(&mut *self.iteration_keys.borrow_mut())
    }

    /// rippled 4f1af6369d: an offer this pass marked whose removal may be
    /// caused only by earlier passes is removed only if the flow succeeds,
    /// so it does not join `ofrsToRmOnFail`. An offer an earlier pass
    /// already put there stays.
    pub fn keep_only_on_success(&self, offer_key: Uint256) {
        if self.pass_new_keys.borrow().contains(&offer_key) {
            self.offer_keys.borrow_mut().remove(&offer_key);
        }
    }

    /// Start tracking the removals of one strand execution.
    pub fn begin_strand(&self) {
        self.strand_recorded.set(false);
    }

    /// Whether the strand since `begin_strand` marked any offer for removal.
    pub fn strand_recorded(&self) -> bool {
        self.strand_recorded.get()
    }

    /// Close the current liquidity pass.
    pub fn end_pass(&self) {
        self.pass_new_keys.borrow_mut().clear();
    }

    /// Decide funding-sensitive candidates against `view`, the flow sandbox
    /// as it was when the strand started (rippled `afView`): equal funds
    /// make the removal permanent, otherwise the offer only "became
    /// unfunded" during this strand and is kept.
    pub fn resolve_funding_against<V: crate::ApplyView>(&self, view: &mut V) -> Ter {
        let pending = std::mem::take(&mut *self.funding_sensitive_offer_keys.borrow_mut());
        for (offer_key, observed) in pending {
            let offer = match view.read(Keylet::new(LedgerEntryType::Offer, offer_key)) {
                Ok(Some(offer)) => offer,
                Ok(None) => continue,
                Err(_) => return Ter::TEF_BAD_LEDGER,
            };
            let owner = offer.get_account_id(protocol::get_field_by_symbol("sfAccount"));
            let owner_gives = offer.get_field_amount(protocol::get_field_by_symbol("sfTakerGets"));
            match crate::domain::ripple_calc::book_step::get_owner_funds(view, &owner, &owner_gives)
            {
                Ok(funds) if funds == observed => self.record(offer_key),
                Ok(_) => {}
                Err(_) => return Ter::TEF_BAD_LEDGER,
            }
        }
        Ter::TES_SUCCESS
    }

    /// Discard funding-sensitive candidates observed by a replay that was
    /// already resolved from its probe.
    pub fn clear_funding_sensitive(&self) {
        self.funding_sensitive_offer_keys.borrow_mut().clear();
    }

    /// rippled StrandFlow: after each liquidity pass, `offerDelete(sb, ...)`
    /// every offer in `ofrsToRm`.
    pub fn delete_iteration_offers<V: crate::ApplyView>(&self, view: &mut V) -> Ter {
        let keys = std::mem::take(&mut *self.iteration_keys.borrow_mut());
        for offer_key in keys {
            match view.peek(Keylet::new(LedgerEntryType::Offer, offer_key)) {
                Ok(Some(offer)) => match crate::offer_helpers::offer_delete(view, offer) {
                    Ok(Ter::TES_SUCCESS) => {}
                    Ok(ter) => return ter,
                    Err(_) => return Ter::TEF_BAD_LEDGER,
                },
                Ok(None) => {}
                Err(_) => return Ter::TEF_BAD_LEDGER,
            }
        }
        Ter::TES_SUCCESS
    }

    pub fn record_if_funding_unchanged(&self, offer_key: Uint256, observed_funds: STAmount) {
        self.funding_sensitive_offer_keys
            .borrow_mut()
            .insert(offer_key, observed_funds);
    }

    /// Apply the accumulated offer deletions to the transaction view. Missing
    /// offers are already gone through ordinary flow processing and therefore
    /// require no further action.
    pub fn apply_to<V: crate::ApplyView>(&self, view: &mut V) -> Ter {
        let fix_cleanup_3_6_0 = view.rules().enabled(&protocol::fix_cleanup_3_6_0());
        let permanent = self.offer_keys.borrow().clone();
        let mut offer_keys = permanent.clone();
        offer_keys.extend(self.funding_sensitive_offer_keys.borrow().keys().copied());

        for offer_key in offer_keys {
            let keylet = Keylet::new(LedgerEntryType::Offer, offer_key);
            let offer = match view.peek(keylet) {
                Ok(Some(offer)) => Some(offer),
                // ApplyStateTable::peek already resolves the effective base
                // entry and honors a staged erase. Falling back to read here
                // can resurrect an offer which the successful flow just
                // deleted and attempt its directory removal a second time.
                Ok(None) => None,
                Err(_) => return Ter::TEF_BAD_LEDGER,
            };

            if let Some(offer) = offer {
                if !permanent.contains(&offer_key) {
                    let owner = offer.get_account_id(protocol::get_field_by_symbol("sfAccount"));
                    let owner_gives =
                        offer.get_field_amount(protocol::get_field_by_symbol("sfTakerGets"));
                    let observed = self
                        .funding_sensitive_offer_keys
                        .borrow()
                        .get(&offer_key)
                        .cloned();
                    match crate::domain::ripple_calc::book_step::get_owner_funds(
                        view,
                        &owner,
                        &owner_gives,
                    ) {
                        Ok(funds) if observed.as_ref() != Some(&funds) => continue,
                        Ok(_) => {}
                        Err(_) => return Ter::TEF_BAD_LEDGER,
                    }
                }
                match crate::offer_helpers::offer_delete(view, offer) {
                    // rippled #8739/#8772 OfferCreate::flowCross: a stale
                    // offer removal is a persistent delete. With
                    // fixCleanup3_6_0 a self-crossed offer is removed only
                    // because of this transaction, so its removal is not.
                    Ok(Ter::TES_SUCCESS) => {
                        if !(fix_cleanup_3_6_0 && self.is_self_crossed(&offer_key)) {
                            view.mark_persistent(offer_key);
                        }
                    }
                    Ok(ter) => return ter,
                    Err(_) => return Ter::TEF_BAD_LEDGER,
                }
            }
        }

        Ter::TES_SUCCESS
    }
}

/// Step types that can appear in a strand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepKind {
    Direct {
        src: AccountID,
        dst: AccountID,
        currency: protocol::Currency,
    },
    XrpEndpoint {
        account: AccountID,
        is_last: bool,
        /// rippled `XRPEndpointOfferCrossingStep::reserveReduction_`: `-1`
        /// when this is the first step of an offer-crossing strand and the
        /// account does not yet hold the delivered asset's trust line /
        /// MPToken, else `0`. Fixed when the strand is built.
        reserve_reduction: i32,
    },
    /// An MPT may only ripple at a strand endpoint.  The issuer is therefore
    /// always one side of this step (holder->issuer or issuer->holder).
    MptEndpoint {
        src: AccountID,
        dst: AccountID,
        issue: MPTIssue,
        is_first: bool,
        is_last: bool,
        offer_crossing: bool,
    },
    Book {
        book_in: Asset,
        book_out: Asset,
        domain: Option<Uint256>,
        /// Offer crossing charges the offer owner; payments charge the path
        /// sender according to the surrounding step rules.
        owner_pays_transfer_fee: bool,
        /// rippled only removes a taker's own tip offer for direct/default
        /// offer crossing.  Explicit paths skip self offers instead.
        remove_self_crossing: bool,
    },
}

/// Context for strand building.
#[derive(Debug, Clone)]
pub struct StrandContext {
    pub src: AccountID,
    pub dst: AccountID,
    pub deliver: Asset,
    pub is_default_path: bool,
    pub owner_pays_transfer_fee: bool,
    pub offer_crossing: bool,
}

/// Result of flow execution.
#[derive(Debug, Clone)]
pub struct FlowResult {
    pub ter: Ter,
    pub actual_in: STAmount,
    pub actual_out: STAmount,
}

#[cfg(test)]
mod cancellation_tests {
    use std::sync::Arc;

    use basics::base_uint::{Uint160, Uint256};
    use protocol::{ApplyFlags, XRPAmount, get_field_by_symbol};

    use super::SelfCrossCancellation;
    use crate::{ApplyView, ApplyViewImpl, Ledger, RawView};

    fn sf(name: &str) -> &'static protocol::SField {
        get_field_by_symbol(name)
    }

    #[test]
    fn cancellation_does_not_resurrect_a_staged_offer_erase() {
        let offer_key = Uint256::from_array([0x71; 32]);
        let offer_keylet = protocol::Keylet::new(protocol::LedgerEntryType::Offer, offer_key);
        let offer = Arc::new(protocol::STLedgerEntry::new(offer_keylet));
        let mut base = Ledger::from_ledger_seq_and_close_time(1, 1, false);
        base.raw_insert(offer).expect("seed offer");
        let mut view = ApplyViewImpl::new(Arc::new(base), ApplyFlags::NONE);

        let staged = view
            .peek(offer_keylet)
            .expect("effective offer read")
            .expect("seeded offer");
        view.raw_erase(staged).expect("stage erase");

        let cancellations = SelfCrossCancellation::default();
        cancellations.record(offer_key);
        assert_eq!(
            cancellations.apply_to(&mut view),
            protocol::Ter::TES_SUCCESS
        );
        assert!(
            view.peek(offer_keylet)
                .expect("effective post-cancel read")
                .is_none(),
            "the cancellation view must honor the staged erase instead of reading the base offer"
        );
    }

    #[test]
    fn transiently_unfunded_candidate_is_rechecked_in_parent_view() {
        let owner = protocol::AccountID::from_array([0x22; 20]);
        let account_keylet = protocol::account_keylet(Uint160::from_void(owner.data()));
        let mut account = protocol::STLedgerEntry::new(account_keylet);
        account.set_field_amount(
            sf("sfBalance"),
            protocol::STAmount::from_xrp_amount(XRPAmount::from_drops(100_000_000)),
        );
        account.set_field_u32(sf("sfOwnerCount"), 0);

        let offer_key = Uint256::from_array([0x72; 32]);
        let offer_keylet = protocol::Keylet::new(protocol::LedgerEntryType::Offer, offer_key);
        let mut offer = protocol::STLedgerEntry::new(offer_keylet);
        offer.set_account_id(sf("sfAccount"), owner);
        offer.set_field_amount(
            sf("sfTakerGets"),
            protocol::STAmount::from_xrp_amount(XRPAmount::from_drops(1)),
        );

        let mut base = Ledger::from_ledger_seq_and_close_time(1, 1, false);
        base.raw_insert(Arc::new(account)).expect("seed owner");
        base.raw_insert(Arc::new(offer)).expect("seed offer");
        let mut view = ApplyViewImpl::new(Arc::new(base), ApplyFlags::NONE);

        let cancellations = SelfCrossCancellation::default();
        cancellations.record_if_funding_unchanged(
            offer_key,
            protocol::STAmount::from_xrp_amount(XRPAmount::from_drops(0)),
        );
        assert_eq!(
            cancellations.apply_to(&mut view),
            protocol::Ter::TES_SUCCESS
        );
        assert!(
            view.peek(offer_keylet)
                .expect("effective offer read")
                .is_some(),
            "an offer funded in the pristine parent is not a permanent FlowOfferStream removal"
        );
    }
}
