//! FlowSandbox — reference flow() internal sandbox parity.
//!
//! A child view that captures all writes locally. Can be applied to the parent
//! view on success, or discarded on failure. This matches reference flow() behavior
//! where the flow sandbox is only applied if the flow succeeds (finishFlow).

use std::collections::BTreeMap;
use std::sync::Arc;

use basics::base_uint::{Uint160, Uint256};
use protocol::{
    AccountID, ApplyFlags, Keylet, LedgerEntryType, MPTIssue, Rules, SField, STAmount,
    STLedgerEntry, STObject, SerializedTypeId, StBase, XRPAmount, account_keylet,
    get_field_by_symbol,
};

use crate::raw_view::RawView;
use crate::read_view::{ReadView, ReadViewTx, ViewError};
use crate::{ApplyView, Fees, LedgerHeader};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Insert,
    Modify,
    Erase,
}

#[derive(Clone)]
pub struct Entry {
    pub action: Action,
    pub sle: Arc<STLedgerEntry>,
}

struct TxMetaPlan {
    meta: protocol::TxMeta,
    items: BTreeMap<Uint256, Entry>,
    new_mod: BTreeMap<Uint256, Arc<STLedgerEntry>>,
}

enum DeferredCreditEvent {
    Mpt {
        from: AccountID,
        to: AccountID,
        amount: STAmount,
        pre_credit_balance_holder: u64,
        pre_credit_balance_issuer: i64,
    },
    MptIssuerSelfDebit {
        issue: MPTIssue,
        amount: u64,
        orig_balance: i64,
    },
}

/// A child view that captures writes locally and can be applied or discarded.
/// Matches reference flow() internal sandbox: only applied on tesSUCCESS via finishFlow.
/// Outcome of [`FlowSandbox::apply_with_tx_meta_bounded`] (rippled
/// `ApplyOutcome`).
pub enum BoundedTxMetaApply<'a, V: ApplyView + ?Sized> {
    /// The state was written. `serialized` is the metadata serialized with
    /// the result and index the caller passed.
    Applied {
        meta: protocol::TxMeta,
        serialized: protocol::Serializer,
    },
    /// Nothing was written because the serialized metadata is larger than a
    /// transaction entry can hold (`metaDataTooLarge`).
    TooLarge(&'a mut V),
}

pub struct FlowSandbox<'a, V: ApplyView + ?Sized> {
    parent: &'a mut V,
    items: BTreeMap<Uint256, Entry>,
    drops_destroyed: XRPAmount,
    flags: Option<ApplyFlags>,
    deferred_credits: super::payment_sandbox::DeferredCredits,
    deferred_credit_events: Vec<DeferredCreditEvent>,
    deferred_owner_count_events: Vec<(AccountID, crate::OwnerCounts, crate::OwnerCounts)>,
    /// rippled 7b22c26670 `erasedRuns_`: this sandbox plays the per-transaction
    /// ApplyStateTable.
    erased_runs: super::erased_runs::ErasedRuns,
    /// Set on the sandbox a payment-engine strand runs in: its parent is the
    /// strand's base view, which `ReadView::strand_base_read` exposes.
    strand_root: bool,
    /// rippled #8739 `ApplyViewBase::persistent_`: keys of persistent
    /// deletes, merged into the parent on apply and dropped on discard.
    persistent_keys: std::collections::BTreeSet<Uint256>,
}

impl<'a, V: ApplyView + ?Sized> FlowSandbox<'a, V> {
    pub fn new(parent: &'a mut V) -> Self {
        Self {
            parent,
            items: BTreeMap::new(),
            drops_destroyed: XRPAmount::from_drops(0),
            flags: None,
            deferred_credits: super::payment_sandbox::DeferredCredits::default(),
            deferred_credit_events: Vec::new(),
            deferred_owner_count_events: Vec::new(),
            erased_runs: Default::default(),
            strand_root: false,
            persistent_keys: Default::default(),
        }
    }

    /// Create a child view with explicit apply flags for this transaction
    /// attempt. Used by consensus retry passes to provide rippled's TapRetry
    /// semantics while retaining the parent accumulator's normal flags.
    pub fn new_with_flags(parent: &'a mut V, flags: ApplyFlags) -> Self {
        Self {
            parent,
            items: BTreeMap::new(),
            drops_destroyed: XRPAmount::from_drops(0),
            flags: Some(flags),
            deferred_credits: super::payment_sandbox::DeferredCredits::default(),
            deferred_credit_events: Vec::new(),
            deferred_owner_count_events: Vec::new(),
            erased_runs: Default::default(),
            strand_root: false,
            persistent_keys: Default::default(),
        }
    }

    /// A sandbox for one payment-engine strand over `parent`, the strand's
    /// base view. Views nested in it answer `strand_base_read` from
    /// `parent` (rippled OfferStream `cancelView_`).
    pub fn new_strand_root(parent: &'a mut V) -> Self {
        let mut sandbox = Self::new(parent);
        sandbox.strand_root = true;
        sandbox
    }

    /// The view this sandbox was created over.
    pub fn parent_mut(&mut self) -> &mut V {
        self.parent
    }

    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    /// XRP destruction accumulated by this uncommitted transaction view.
    pub fn drops_destroyed(&self) -> XRPAmount {
        self.drops_destroyed
    }

    pub fn items(&self) -> &BTreeMap<Uint256, Entry> {
        &self.items
    }

    /// Returns the first entry that proves this transaction was already
    /// threaded into an earlier ledger. Callers must discard the uncommitted
    /// sandbox rather than invoke `STLedgerEntry::thread` again with a new
    /// ledger sequence. This is the state-level backstop for rippled's
    /// `ReadView::txExists` replay rejection when a historical tx-map branch
    /// is unavailable.
    pub fn replayed_threaded_entry(
        &self,
        tx_id: Uint256,
        ledger_seq: u32,
        rules: &Rules,
    ) -> Option<(Uint256, u32)> {
        self.items.iter().find_map(|(key, entry)| {
            if !matches!(entry.action, Action::Insert | Action::Modify)
                || !entry.sle.is_threaded_type(rules)
            {
                return None;
            }
            let prior_id = entry
                .sle
                .get_field_h256(get_field_by_symbol("sfPreviousTxnID"));
            let prior_seq = entry
                .sle
                .get_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq"));
            (prior_id == tx_id && prior_seq != ledger_seq).then_some((*key, prior_seq))
        })
    }

    /// Build the transaction metadata from this transaction's uncommitted
    /// delta. This is deliberately callable before `apply_with_tx_thread`
    /// consumes the sandbox: rippled's
    /// `ApplyStateTable::apply(OpenView&, STTx const&, ...)` constructs
    /// `TxMeta`, serializes the TransactionMd leaf, and only then applies the
    /// state table to the accumulator.
    pub fn to_tx_meta(
        &self,
        transaction_id: Uint256,
        ledger_seq: u32,
        delivered_amount: Option<protocol::STAmount>,
        rules: &Rules,
    ) -> Result<protocol::TxMeta, ViewError> {
        self.build_tx_meta_plan(transaction_id, ledger_seq, delivered_amount, rules)
            .map(|plan| plan.meta)
    }

    /// Build the one ordered transaction plan used for both metadata and the
    /// committed state. rippled does not calculate these in independent
    /// passes: `ApplyStateTable::apply` threads its `items_` while constructing
    /// `TxMeta`, then applies those exact mutated items. Keeping the threaded
    /// shadow entries in this plan prevents metadata/state drift for every
    /// transaction type and every Insert/Modify/Erase combination.
    fn build_tx_meta_plan(
        &self,
        transaction_id: Uint256,
        ledger_seq: u32,
        delivered_amount: Option<protocol::STAmount>,
        rules: &Rules,
    ) -> Result<TxMetaPlan, ViewError> {
        let mut meta = protocol::TxMeta::new(transaction_id, ledger_seq);
        meta.set_delivered_amount(delivered_amount);

        // rippled mutates entries in its ordered items_ map while metadata is
        // being built: threadOwners can change an AccountRoot that has not yet
        // reached its own map position. Work on a shadow map so that exact
        // ordering is represented without consuming the real transaction
        // delta before commit.
        let mut items = self.items.clone();
        let mut new_mod = BTreeMap::<Uint256, Arc<STLedgerEntry>>::new();
        let keys = items.keys().copied().collect::<Vec<_>>();

        for key in keys {
            let entry = items
                .get(&key)
                .cloned()
                .expect("metadata key came from the shadow state table");
            match entry.action {
                Action::Insert => {
                    // ApplyStateTable::apply calls setAffectedNode for the
                    // current map item before threadOwners may append a
                    // supplemental AccountRoot. Preserve that insertion
                    // order for the unsorted ledgerDelta representation too.
                    let _ = meta.get_affected_node_for_sle(
                        entry.sle.as_ref(),
                        protocol::get_field_by_symbol("sfCreatedNode"),
                    );
                    self.thread_owners_for_metadata(
                        entry.sle.as_ref(),
                        &mut items,
                        &mut new_mod,
                        &mut meta,
                        transaction_id,
                        ledger_seq,
                        rules,
                    )?;
                    let entry = items
                        .get(&key)
                        .cloned()
                        .expect("created entry remains in the shadow state table");
                    // rippled threads created entries before it selects their
                    // `sfNewFields`, so the leaf and committed state agree.
                    let current = crate::apply_state_table::thread_sle(
                        entry.sle.as_ref(),
                        transaction_id,
                        ledger_seq,
                        rules,
                    );
                    let node = meta.get_affected_node_for_sle(
                        &current,
                        protocol::get_field_by_symbol("sfCreatedNode"),
                    );
                    add_threading_previous_fields(node, entry.sle.as_ref(), transaction_id, rules);
                    let (fields, selected) = metadata_fields(&current, |field| {
                        !field.is_default()
                            && field
                                .fname()
                                .should_meta(SField::S_MD_CREATE | SField::S_MD_ALWAYS)
                    });
                    if selected {
                        node.set_field_object(protocol::get_field_by_symbol("sfNewFields"), fields);
                    }
                    items.get_mut(&key).expect("created entry remains").sle = Arc::new(current);
                }
                Action::Modify => {
                    let original = self
                        .parent
                        .read(Keylet::new(entry.sle.get_type(), key))?
                        .ok_or_else(|| {
                            ViewError::Conversion(
                                "FlowSandbox::to_tx_meta: modified parent entry disappeared"
                                    .to_owned(),
                            )
                        })?;
                    // Source parity: ApplyStateTable skips an unchanged
                    // modification before `threadItem` mutates it.
                    if entry.sle.as_ref() == original.as_ref() {
                        continue;
                    }
                    let current = crate::apply_state_table::thread_sle(
                        entry.sle.as_ref(),
                        transaction_id,
                        ledger_seq,
                        rules,
                    );
                    let node = meta.get_affected_node_for_sle(
                        &current,
                        protocol::get_field_by_symbol("sfModifiedNode"),
                    );
                    add_threading_previous_fields(node, entry.sle.as_ref(), transaction_id, rules);
                    let (previous, previous_selected) =
                        metadata_fields(original.as_ref(), |field| {
                            field.fname().should_meta(SField::S_MD_CHANGE_ORIG)
                                && !field_matches(&current, field)
                        });
                    if previous_selected {
                        node.set_field_object(
                            protocol::get_field_by_symbol("sfPreviousFields"),
                            previous,
                        );
                    }
                    let (final_fields, final_fields_selected) =
                        metadata_fields(&current, |field| {
                            field
                                .fname()
                                .should_meta(SField::S_MD_ALWAYS | SField::S_MD_CHANGE_NEW)
                        });
                    if final_fields_selected {
                        node.set_field_object(
                            protocol::get_field_by_symbol("sfFinalFields"),
                            final_fields,
                        );
                    }
                    items.get_mut(&key).expect("modified entry remains").sle = Arc::new(current);
                }
                Action::Erase => {
                    let original = self
                        .parent
                        .read(Keylet::new(entry.sle.get_type(), key))?
                        .ok_or_else(|| {
                            ViewError::Conversion(
                                "FlowSandbox::to_tx_meta: erased parent entry disappeared"
                                    .to_owned(),
                            )
                        })?;
                    // As with CreatedNode, rippled registers the DeletedNode
                    // before owner threading can append metadata entries.
                    let _ = meta.get_affected_node_for_sle(
                        entry.sle.as_ref(),
                        protocol::get_field_by_symbol("sfDeletedNode"),
                    );
                    self.thread_owners_for_metadata(
                        original.as_ref(),
                        &mut items,
                        &mut new_mod,
                        &mut meta,
                        transaction_id,
                        ledger_seq,
                        rules,
                    )?;
                    let node = meta.get_affected_node_for_sle(
                        entry.sle.as_ref(),
                        protocol::get_field_by_symbol("sfDeletedNode"),
                    );
                    let (previous, previous_selected) =
                        metadata_fields(original.as_ref(), |field| {
                            field.fname().should_meta(SField::S_MD_CHANGE_ORIG)
                                && !field_matches(entry.sle.as_ref(), field)
                        });
                    if previous_selected {
                        node.set_field_object(
                            protocol::get_field_by_symbol("sfPreviousFields"),
                            previous,
                        );
                    }
                    let (final_fields, final_fields_selected) =
                        metadata_fields(entry.sle.as_ref(), |field| {
                            field
                                .fname()
                                .should_meta(SField::S_MD_ALWAYS | SField::S_MD_DELETE_FINAL)
                        });
                    if final_fields_selected {
                        node.set_field_object(
                            protocol::get_field_by_symbol("sfFinalFields"),
                            final_fields,
                        );
                    }
                }
            }
        }

        Ok(TxMetaPlan {
            meta,
            items,
            new_mod,
        })
    }

    fn thread_owners_for_metadata(
        &self,
        owner_source: &STLedgerEntry,
        items: &mut BTreeMap<Uint256, Entry>,
        new_mod: &mut BTreeMap<Uint256, Arc<STLedgerEntry>>,
        meta: &mut protocol::TxMeta,
        transaction_id: Uint256,
        ledger_seq: u32,
        rules: &Rules,
    ) -> Result<(), ViewError> {
        for owner in owner_accounts(owner_source) {
            let keylet = account_keylet(Uint160::from_void(owner.data()));
            let unthreaded = if let Some(sle) = new_mod.get(&keylet.key) {
                Some(Arc::clone(sle))
            } else if let Some(entry) = items.get(&keylet.key) {
                (entry.action != Action::Erase).then(|| Arc::clone(&entry.sle))
            } else {
                self.parent.read(keylet)?
            };
            let Some(unthreaded) = unthreaded else {
                continue;
            };
            let current = Arc::new(crate::apply_state_table::thread_sle(
                unthreaded.as_ref(),
                transaction_id,
                ledger_seq,
                rules,
            ));
            let previous_transaction =
                unthreaded.get_field_h256(protocol::get_field_by_symbol("sfPreviousTxnID"));
            if unthreaded.is_threaded_type(rules)
                && !previous_transaction.is_zero()
                && previous_transaction != transaction_id
            {
                let node = meta.get_affected_node_for_sle(
                    current.as_ref(),
                    protocol::get_field_by_symbol("sfModifiedNode"),
                );
                add_threading_previous_fields(node, unthreaded.as_ref(), transaction_id, rules);
            }

            if let Some(entry) = items.get_mut(&keylet.key) {
                entry.sle = current;
            } else {
                new_mod.insert(keylet.key, current);
            }
        }
        Ok(())
    }

    pub fn peek_parent(&self, k: Keylet) -> Result<Option<Arc<STLedgerEntry>>, ViewError> {
        self.parent.read(k)
    }

    /// Apply all captured changes after threading each inserted or modified
    /// SLE with the current transaction. This is the per-transaction
    /// `ApplyStateTable::threadItem` equivalent used by ledger acceptance;
    /// the parent remains the cumulative view for subsequent transactions.
    pub fn apply_with_tx_thread(
        self,
        tx_id: Uint256,
        ledger_seq: u32,
        rules: &Rules,
    ) -> Result<(), ViewError> {
        let plan = self.build_tx_meta_plan(tx_id, ledger_seq, None, rules)?;
        self.apply_tx_meta_plan(plan).map(|_| ())
    }

    /// Canonical closed-ledger transaction boundary. This is the Rust
    /// equivalent of rippled's consuming `ApplyStateTable::apply`: metadata and
    /// committed SLEs come from one ordered threading pass.
    pub fn apply_with_tx_meta(
        self,
        tx_id: Uint256,
        ledger_seq: u32,
        delivered_amount: Option<protocol::STAmount>,
        parent_batch_id: Option<Uint256>,
        rules: &Rules,
    ) -> Result<protocol::TxMeta, ViewError> {
        let mut plan = self.build_tx_meta_plan(tx_id, ledger_seq, delivered_amount, rules)?;
        plan.meta.set_parent_batch_id(parent_batch_id);
        self.apply_tx_meta_plan(plan)
    }

    /// rippled dd67307e55 `ApplyStateTable::apply(OpenView&, ...)`: build the
    /// metadata, serialize it with `result` and `tx_index`, and write nothing
    /// when the serialized form is longer than a transaction entry can hold
    /// (`Serializer::kMaxValueOfLengthFor3ByteHeader`). In that case the
    /// sandbox is discarded, not even the owner threads built for the
    /// metadata reach the parent, and the parent is handed back so the caller
    /// can apply a fee claim instead.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_with_tx_meta_bounded(
        self,
        tx_id: Uint256,
        ledger_seq: u32,
        delivered_amount: Option<protocol::STAmount>,
        parent_batch_id: Option<Uint256>,
        rules: &Rules,
        result: protocol::Ter,
        tx_index: u32,
    ) -> Result<BoundedTxMetaApply<'a, V>, ViewError> {
        let mut plan = self.build_tx_meta_plan(tx_id, ledger_seq, delivered_amount, rules)?;
        plan.meta.set_parent_batch_id(parent_batch_id);
        let mut serialized = protocol::Serializer::default();
        plan.meta.add_raw(&mut serialized, result, tx_index);
        if serialized.data().len() > protocol::Serializer::MAX_VALUE_OF_LENGTH_FOR_3_BYTE_HEADER {
            tracing::debug!(
                target: "ledger",
                tx = %tx_id,
                bytes = serialized.data().len(),
                "transaction metadata is too large to record"
            );
            return Ok(BoundedTxMetaApply::TooLarge(self.parent));
        }
        let meta = self.apply_tx_meta_plan(plan)?;
        Ok(BoundedTxMetaApply::Applied { meta, serialized })
    }

    /// rippled `ApplyContext::discard`: drop every uncommitted change and
    /// return the parent view untouched.
    pub fn discard(self) -> &'a mut V {
        self.parent
    }

    fn apply_tx_meta_plan(mut self, plan: TxMetaPlan) -> Result<protocol::TxMeta, ViewError> {
        self.validate_parent_commit("FlowSandbox::apply_with_tx_thread")?;
        // `TapDryRun` must not burn the immutable ledger's XRP total.
        if self.drops_destroyed.drops() > 0
            && !protocol::any_apply_flags(self.flags() & ApplyFlags::DRY_RUN)
        {
            self.parent.destroy_xrp(self.drops_destroyed)?;
        }
        for (key, entry) in plan.items {
            match entry.action {
                Action::Insert => {
                    self.parent.insert(entry.sle)?;
                }
                Action::Modify => {
                    let keylet = Keylet::new(entry.sle.get_type(), key);
                    let original = self.parent.peek(keylet)?.ok_or_else(|| {
                        ViewError::Conversion(
                            "FlowSandbox::apply_with_tx_thread: modified parent entry disappeared"
                                .into(),
                        )
                    })?;
                    // rippled skips a no-op ModifiedNode before threadItem.
                    // Keep state commit aligned with to_tx_meta's same check.
                    if entry.sle.as_ref() == original.as_ref() {
                        continue;
                    }
                    self.parent.update(entry.sle)?;
                }
                Action::Erase => {
                    let keylet = Keylet::new(entry.sle.get_type(), key);
                    if self.parent.peek(keylet)?.is_none() {
                        return Err(ViewError::Conversion(
                            "FlowSandbox::apply_with_tx_thread: erased parent entry disappeared"
                                .into(),
                        ));
                    }
                    self.parent.erase(entry.sle)?;
                }
            }
        }
        // Rust commits direct changes before supplemental owner threads.
        // Same-key material mutations are excluded above, so supplemental
        // copies cannot overwrite them and the resulting state matches
        // rippled's newMod-before-state-table application order.
        for (key, owner) in plan.new_mod {
            let keylet = Keylet::new(LedgerEntryType::AccountRoot, key);
            if self.parent.peek(keylet)?.is_none() {
                return Err(ViewError::Conversion(
                    "FlowSandbox::apply_with_tx_thread: owner account disappeared".into(),
                ));
            }
            self.parent.update(owner)?;
        }
        Ok(plan.meta)
    }

    /// Apply all captured state and deferred payment adjustments to a parent
    /// payment sandbox. This is `PaymentSandbox::apply(PaymentSandbox&)`.
    pub fn apply(self) -> Result<(), ViewError> {
        self.apply_impl(true)
    }

    /// Apply only captured ledger state to a raw/open transaction boundary.
    /// This is `PaymentSandbox::apply(RawView&)`: deferred credit and owner
    /// count adjustments are scoped to one payment and must not cross into a
    /// later transaction (including the next inner transaction in a Batch).
    pub fn apply_state_only(self) -> Result<(), ViewError> {
        self.apply_impl(false)
    }

    fn apply_impl(mut self, propagate_deferred: bool) -> Result<(), ViewError> {
        self.validate_parent_commit("FlowSandbox::apply")?;
        // `TapDryRun` must not burn the immutable ledger's XRP total.
        if self.drops_destroyed.drops() > 0
            && !protocol::any_apply_flags(self.flags() & ApplyFlags::DRY_RUN)
        {
            self.parent.destroy_xrp(self.drops_destroyed)?;
        }
        for (key, entry) in self.items {
            match entry.action {
                Action::Insert => {
                    self.parent.insert(entry.sle)?;
                }
                Action::Modify => {
                    // A FlowSandbox may have obtained this SLE through `read`,
                    // which deliberately does not populate the parent's
                    // ApplyStateTable. `ApplyView::update` requires that
                    // checkout, so make it explicit before forwarding the
                    // child modification. This is essential for directory
                    // pages changed by one transaction to remain visible to
                    // later transactions in the same ledger build.
                    let keylet = Keylet::new(entry.sle.get_type(), key);
                    if self.parent.peek(keylet)?.is_none() {
                        return Err(ViewError::Conversion(
                            "FlowSandbox::apply: modified parent entry disappeared".into(),
                        ));
                    }
                    self.parent.update(entry.sle)?;
                }
                Action::Erase => {
                    // As with Modify, erase must first establish the parent's
                    // checkout. Otherwise an owner-directory removal can be
                    // rejected despite the child having resolved the page.
                    let keylet = Keylet::new(entry.sle.get_type(), key);
                    if self.parent.peek(keylet)?.is_none() {
                        return Err(ViewError::Conversion(
                            "FlowSandbox::apply: erased parent entry disappeared".into(),
                        ));
                    }
                    self.parent.erase(entry.sle)?;
                }
            }
        }
        if propagate_deferred {
            // IOU (and XRP) deferred credits merge with rippled
            // DeferredCredits::apply semantics: per-key summed debits, the
            // parent's original balance preserved when it already has one.
            let parent = &mut *self.parent;
            self.deferred_credits
                .merge_iou_into(|from, to, amount, pre_credit_balance| {
                    parent.credit_hook_iou(from, to, amount, pre_credit_balance)
                });
            for event in self.deferred_credit_events {
                match event {
                    DeferredCreditEvent::Mpt {
                        from,
                        to,
                        amount,
                        pre_credit_balance_holder,
                        pre_credit_balance_issuer,
                    } => self.parent.credit_hook_mpt(
                        from,
                        to,
                        amount,
                        pre_credit_balance_holder,
                        pre_credit_balance_issuer,
                    ),
                    DeferredCreditEvent::MptIssuerSelfDebit {
                        issue,
                        amount,
                        orig_balance,
                    } => self
                        .parent
                        .issuer_self_debit_hook_mpt(issue, amount, orig_balance),
                }
            }
            for (account, cur, next) in self.deferred_owner_count_events {
                self.parent.adjust_owner_count_hook(account, cur, next);
            }
        }
        // rippled `applyPersistent`: both `PaymentSandbox::apply` overloads
        // carry the persistent delete keys to the parent.
        for key in self.persistent_keys {
            self.parent.mark_persistent(key);
        }
        Ok(())
    }

    /// Validate all parent-side preconditions before the first child mutation.
    /// This gives FlowSandbox the same all-or-nothing transaction boundary as
    /// ../rippled/src/libxrpl/ledger/ApplyViewImpl.cpp::ApplyViewImpl::apply:
    /// a missing later entry is reported while the parent remains unchanged.
    fn validate_parent_commit(&mut self, operation: &str) -> Result<(), ViewError> {
        for (key, entry) in &self.items {
            let keylet = Keylet::new(entry.sle.get_type(), *key);
            let existing = self.parent.read(keylet)?;
            match entry.action {
                Action::Insert if existing.is_some() => {
                    return Err(ViewError::Conversion(format!(
                        "{operation}: inserted parent entry already exists"
                    )));
                }
                Action::Modify | Action::Erase if existing.is_none() => {
                    return Err(ViewError::Conversion(format!(
                        "{operation}: parent entry disappeared"
                    )));
                }
                Action::Modify | Action::Erase => {
                    // Establish ApplyStateTable checkout without exposing a
                    // mutation, so the later update/erase cannot fail solely
                    // because the child read through a non-checking path.
                    let _ = self.parent.peek(keylet)?;
                }
                Action::Insert => {}
            }
        }
        Ok(())
    }
}

fn owner_accounts(sle: &STLedgerEntry) -> Vec<protocol::AccountID> {
    if sle.get_type() == LedgerEntryType::AccountRoot {
        return Vec::new();
    }
    if sle.get_type() == LedgerEntryType::RippleState {
        return vec![
            sle.get_field_amount(get_field_by_symbol("sfLowLimit"))
                .issue()
                .issuer(),
            sle.get_field_amount(get_field_by_symbol("sfHighLimit"))
                .issue()
                .issuer(),
        ];
    }

    ["sfAccount", "sfDestination"]
        .into_iter()
        .filter_map(|name| {
            let field = get_field_by_symbol(name);
            sle.is_field_present(field)
                .then(|| sle.get_account_id(field))
        })
        .collect()
}

/// Copy the source's `for (auto const& obj : *sle)` metadata selection into a
/// serializable inner object. The boolean records whether rippled's typed-slot
/// loop selected anything. It deliberately differs from whether the result has
/// a serializable field: selecting a `NotPresent` template slot produces a
/// canonical empty object (`E6E1`) rather than no object at all.
fn metadata_fields(
    sle: &STLedgerEntry,
    mut include: impl FnMut(&dyn StBase) -> bool,
) -> (STObject, bool) {
    let mut fields = sle.clone_as_object();
    let mut selected = false;
    let absent = fields
        .iter()
        .filter(|field| {
            let keep = include(*field);
            selected |= keep;
            !keep || field.stype() == SerializedTypeId::NotPresent
        })
        .map(|field| field.fname())
        .collect::<Vec<_>>();
    for field in absent {
        fields.make_field_absent(field);
    }
    // `sfLedgerEntryType` identifies the outer affected-node object and is
    // never present inside NewFields, FinalFields, or PreviousFields.
    fields.make_field_absent(protocol::get_field_by_symbol("sfLedgerEntryType"));
    (fields, selected)
}

/// Preserve the outer fields that rippled's `ApplyStateTable::threadItem`
/// writes on an affected node before generating its PreviousFields object.
/// This only describes the already-planned threaded state; it never mutates
/// the FlowSandbox or its parent.
fn add_threading_previous_fields(
    node: &mut STObject,
    unthreaded: &STLedgerEntry,
    transaction_id: Uint256,
    rules: &Rules,
) {
    if !unthreaded.is_threaded_type(rules) {
        return;
    }

    let previous_transaction =
        unthreaded.get_field_h256(protocol::get_field_by_symbol("sfPreviousTxnID"));
    if previous_transaction.is_zero() || previous_transaction == transaction_id {
        return;
    }

    node.set_field_h256(
        protocol::get_field_by_symbol("sfPreviousTxnID"),
        previous_transaction,
    );
    node.set_field_u32(
        protocol::get_field_by_symbol("sfPreviousTxnLgrSeq"),
        unthreaded.get_field_u32(protocol::get_field_by_symbol("sfPreviousTxnLgrSeq")),
    );
}

/// Equivalent to rippled `curNode->hasMatchingEntry(obj)`.
fn field_matches(current: &STLedgerEntry, original_field: &dyn StBase) -> bool {
    current
        .peek_at_pfield(original_field.fname())
        .is_some_and(|field| {
            field.stype() == original_field.stype() && field.is_equivalent(original_field)
        })
}

impl<'a, V: ApplyView + ?Sized> std::fmt::Debug for FlowSandbox<'a, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlowSandbox")
            .field("items", &self.items.len())
            .finish()
    }
}

impl<'a, V: ApplyView + ?Sized> ReadView for FlowSandbox<'a, V> {
    fn open(&self) -> bool {
        self.parent.open()
    }

    fn strand_base_read(
        &self,
        keylet: Keylet,
    ) -> Option<Result<Option<Arc<STLedgerEntry>>, ViewError>> {
        if self.strand_root {
            Some(self.parent.read(keylet))
        } else {
            self.parent.strand_base_read(keylet)
        }
    }

    fn strand_base_balance_hook_iou(
        &self,
        account: AccountID,
        issuer: AccountID,
        amount: &STAmount,
    ) -> Option<STAmount> {
        if self.strand_root {
            Some(
                self.parent
                    .balance_hook_iou(account, issuer, amount.clone()),
            )
        } else {
            self.parent
                .strand_base_balance_hook_iou(account, issuer, amount)
        }
    }

    fn strand_base_balance_hook_mpt(
        &self,
        account: AccountID,
        issue: MPTIssue,
        amount: i64,
    ) -> Option<STAmount> {
        if self.strand_root {
            Some(self.parent.balance_hook_mpt(account, issue, amount))
        } else {
            self.parent
                .strand_base_balance_hook_mpt(account, issue, amount)
        }
    }

    fn strand_base_balance_hook_self_issue_mpt(
        &self,
        issue: MPTIssue,
        amount: i64,
    ) -> Option<STAmount> {
        if self.strand_root {
            Some(self.parent.balance_hook_self_issue_mpt(issue, amount))
        } else {
            self.parent
                .strand_base_balance_hook_self_issue_mpt(issue, amount)
        }
    }

    fn strand_base_owner_count_hook(
        &self,
        account: AccountID,
        count: crate::OwnerCounts,
    ) -> Option<crate::OwnerCounts> {
        if self.strand_root {
            Some(self.parent.owner_count_hook(account, count))
        } else {
            self.parent.strand_base_owner_count_hook(account, count)
        }
    }
    fn header(&self) -> LedgerHeader {
        self.parent.header()
    }
    fn fees(&self) -> Fees {
        self.parent.fees()
    }
    fn rules(&self) -> Rules {
        self.parent.rules()
    }

    fn exists(&self, k: Keylet) -> Result<bool, ViewError> {
        if let Some(entry) = self.items.get(&k.key) {
            return Ok(entry.action != Action::Erase);
        }
        self.parent.exists(k)
    }

    fn succ(&self, key: Uint256, last: Option<Uint256>) -> Result<Option<Uint256>, ViewError> {
        // Skip parent keys erased here, using memoized runs of them (rippled
        // 7b22c26670).
        let mut next = self.erased_runs.skip_erased_base(
            key,
            last,
            |current, last| self.parent.succ(current, last),
            |candidate| {
                self.items
                    .get(candidate)
                    .is_some_and(|entry| entry.action == Action::Erase)
            },
        )?;
        for (item_key, entry) in self
            .items
            .range((std::ops::Bound::Excluded(key), std::ops::Bound::Unbounded))
        {
            if entry.action != Action::Erase {
                if next.is_none() || next.unwrap() > *item_key {
                    next = Some(*item_key);
                }
                break;
            }
        }
        if let Some(n) = next
            && let Some(l) = last
            && n >= l
        {
            return Ok(None);
        }
        Ok(next)
    }

    fn read(&self, k: Keylet) -> Result<Option<Arc<STLedgerEntry>>, ViewError> {
        if let Some(entry) = self.items.get(&k.key) {
            if entry.action == Action::Erase {
                return Ok(None);
            }
            return Ok(Some(entry.sle.clone()));
        }
        self.parent.read(k)
    }

    fn sles(&self) -> Result<Vec<Arc<STLedgerEntry>>, ViewError> {
        self.parent.sles()
    }
    fn tx_exists(&self, key: Uint256) -> Result<bool, ViewError> {
        self.parent.tx_exists(key)
    }
    fn tx_read(&self, key: Uint256) -> Result<Option<ReadViewTx>, ViewError> {
        self.parent.tx_read(key)
    }
    fn txs(&self) -> Result<Vec<ReadViewTx>, ViewError> {
        self.parent.txs()
    }
    fn balance_hook_iou(
        &self,
        account: AccountID,
        issuer: AccountID,
        amount: STAmount,
    ) -> STAmount {
        let mut adjustments = Vec::new();
        self.collect_deferred_iou_adjustments(
            account,
            issuer,
            amount.issue().currency,
            &mut adjustments,
        );
        super::payment_sandbox::deferred_iou_balance(issuer, amount, &adjustments)
    }

    fn collect_deferred_iou_adjustments(
        &self,
        account: AccountID,
        issuer: AccountID,
        currency: protocol::Currency,
        out: &mut Vec<crate::read_view::DeferredIouAdjustment>,
    ) {
        if let Some(adjustment) = self
            .deferred_credits
            .adjustment_iou(account, issuer, currency)
        {
            out.push(adjustment);
        }
        self.parent
            .collect_deferred_iou_adjustments(account, issuer, currency, out);
    }

    fn balance_hook_mpt(&self, account: AccountID, issue: MPTIssue, amount: i64) -> STAmount {
        let amount = self.deferred_credits.balance_mpt(account, issue, amount);
        self.parent.balance_hook_mpt(account, issue, amount)
    }

    fn balance_hook_self_issue_mpt(&self, issue: MPTIssue, amount: i64) -> STAmount {
        let amount = self.deferred_credits.balance_self_issue_mpt(issue, amount);
        self.parent.balance_hook_self_issue_mpt(issue, amount)
    }

    fn owner_count_hook(
        &self,
        account: AccountID,
        count: crate::OwnerCounts,
    ) -> crate::OwnerCounts {
        let count = self
            .deferred_credits
            .get_owner_count(account)
            .unwrap_or(count)
            .max(count);
        self.parent.owner_count_hook(account, count)
    }
}

impl<'a, V: ApplyView + ?Sized> RawView for FlowSandbox<'a, V> {
    fn raw_insert(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        let key = *sle.key();
        // An erase followed by insert of the same key is a replacement of an
        // SLE that exists in the parent view (directory root/page recreation
        // after removing its final index is the canonical example). Propagate
        // it as Modify; treating it as Insert makes the parent ApplyStateTable
        // see an already-existing key and loses the replacement, leaving an
        // Offer SLE pointing at stale book-directory membership.
        let action = if self
            .items
            .get(&key)
            .is_some_and(|existing| existing.action == Action::Erase)
        {
            // Bringing an erased key back invalidates the memo.
            self.erased_runs.clear();
            Action::Modify
        } else {
            Action::Insert
        };
        self.items.insert(key, Entry { action, sle });
        Ok(())
    }
    fn raw_replace(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        let key = *sle.key();
        if self
            .items
            .get(&key)
            .is_some_and(|existing| existing.action == Action::Erase)
        {
            self.erased_runs.clear();
        }
        if let Some(existing) = self.items.get(&key)
            && existing.action == Action::Insert
        {
            self.items.insert(
                key,
                Entry {
                    action: Action::Insert,
                    sle,
                },
            );
            return Ok(());
        }
        self.items.insert(
            key,
            Entry {
                action: Action::Modify,
                sle,
            },
        );
        Ok(())
    }
    fn raw_erase(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        let key = *sle.key();
        if let Some(existing) = self.items.get(&key)
            && existing.action == Action::Insert
        {
            self.items.remove(&key);
            return Ok(());
        }
        self.items.insert(
            key,
            Entry {
                action: Action::Erase,
                sle,
            },
        );
        Ok(())
    }
    fn raw_destroy_xrp(&mut self, fee: XRPAmount) -> Result<(), ViewError> {
        self.drops_destroyed = XRPAmount::from_drops(self.drops_destroyed.drops() + fee.drops());
        Ok(())
    }
}

impl<'a, V: ApplyView + ?Sized> ApplyView for FlowSandbox<'a, V> {
    fn flags(&self) -> ApplyFlags {
        self.flags.unwrap_or_else(|| self.parent.flags())
    }
    fn peek(&mut self, k: Keylet) -> Result<Option<Arc<STLedgerEntry>>, ViewError> {
        if let Some(entry) = self.items.get(&k.key) {
            if entry.action == Action::Erase {
                return Ok(None);
            }
            return Ok(Some(entry.sle.clone()));
        }
        self.parent.peek(k)
    }
    fn insert(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        self.raw_insert(sle)
    }
    fn update(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        self.raw_replace(sle)
    }
    fn erase(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        self.raw_erase(sle)
    }
    fn destroy_xrp(&mut self, fee: XRPAmount) -> Result<(), ViewError> {
        self.raw_destroy_xrp(fee)
    }
    fn credit_hook_iou(
        &mut self,
        from: AccountID,
        to: AccountID,
        amount: STAmount,
        pre_credit_balance: STAmount,
    ) {
        self.deferred_credits
            .credit_iou(from, to, amount, pre_credit_balance);
    }

    fn credit_hook_mpt(
        &mut self,
        from: AccountID,
        to: AccountID,
        amount: STAmount,
        pre_credit_balance_holder: u64,
        pre_credit_balance_issuer: i64,
    ) {
        self.deferred_credits.credit_mpt(
            from,
            to,
            amount.clone(),
            pre_credit_balance_holder,
            pre_credit_balance_issuer,
        );
        self.deferred_credit_events.push(DeferredCreditEvent::Mpt {
            from,
            to,
            amount,
            pre_credit_balance_holder,
            pre_credit_balance_issuer,
        });
    }

    fn issuer_self_debit_hook_mpt(&mut self, issue: MPTIssue, amount: u64, orig_balance: i64) {
        self.deferred_credits
            .issuer_self_debit_mpt(issue, amount, orig_balance);
        self.deferred_credit_events
            .push(DeferredCreditEvent::MptIssuerSelfDebit {
                issue,
                amount,
                orig_balance,
            });
    }

    fn adjust_owner_count_hook(
        &mut self,
        account: AccountID,
        cur: crate::OwnerCounts,
        next: crate::OwnerCounts,
    ) {
        self.deferred_credits.owner_count(account, cur, next);
        self.deferred_owner_count_events.push((account, cur, next));
    }

    fn mark_persistent(&mut self, key: Uint256) {
        self.persistent_keys.insert(key);
    }

    fn persistent_keys(&self) -> std::collections::BTreeSet<Uint256> {
        self.persistent_keys.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Ledger, Sandbox};
    use basics::base_uint::Uint256;
    use protocol::{ApplyFlags, LedgerEntryType, StBase};
    use std::sync::Arc;

    fn usd(issuer: AccountID, mantissa: i64, exponent: i32) -> STAmount {
        STAmount::from_iou_amount(
            protocol::get_field_by_symbol("sfAmount"),
            protocol::IOUAmount::from_parts(mantissa, exponent).expect("valid amount"),
            protocol::Issue::new(protocol::currency_from_string("USD"), issuer),
        )
    }

    /// rippled #8739 PaymentSandbox_test: persistent delete keys survive an
    /// applied child view and are dropped with a discarded one.
    #[test]
    fn persistent_keys_follow_apply_and_discard() {
        let mut parent = Sandbox::new(
            Arc::new(Ledger::new(LedgerHeader::default(), false)),
            ApplyFlags::NONE,
        );
        let entry = |index: u64| {
            Arc::new(STLedgerEntry::from_type_and_key(
                LedgerEntryType::DID,
                Uint256::from_u64(index),
            ))
        };
        let mut base = FlowSandbox::new(&mut parent);
        for index in 1..=3 {
            base.insert(entry(index)).expect("insert");
        }
        {
            let mut applied = FlowSandbox::new(&mut base);
            applied.erase_persistent(entry(1)).expect("erase");
            applied.mark_persistent(Uint256::from_u64(9));
            applied.erase(entry(2)).expect("erase");
            assert_eq!(
                applied.persistent_keys().into_iter().collect::<Vec<_>>(),
                [Uint256::from_u64(1), Uint256::from_u64(9)]
            );
            applied.apply().expect("apply");
        }
        {
            let mut discarded = FlowSandbox::new(&mut base);
            discarded.erase_persistent(entry(3)).expect("erase");
        }
        assert_eq!(
            base.persistent_keys().into_iter().collect::<Vec<_>>(),
            [Uint256::from_u64(1), Uint256::from_u64(9)]
        );
        // A view that cannot be reset keeps no keys.
        assert!(parent.persistent_keys().is_empty());
    }

    /// rippled 7b22c26670 SuccMemo_test: succ over a run of erased parent
    /// keys returns the same key with the memo, and re-inserting an erased
    /// key is seen (the memo is cleared; debug builds also self-check every
    /// memo jump against the plain walk).
    #[test]
    fn succ_skips_erased_runs_and_sees_reinserted_keys() {
        let mut parent = Sandbox::new(
            Arc::new(Ledger::new(LedgerHeader::default(), false)),
            ApplyFlags::NONE,
        );
        let entry = |index: u64| {
            Arc::new(STLedgerEntry::from_type_and_key(
                LedgerEntryType::DID,
                Uint256::from_u64(index),
            ))
        };
        let mut base = FlowSandbox::new(&mut parent);
        for index in 1..=10 {
            base.insert(entry(index)).expect("insert");
        }
        let mut view = FlowSandbox::new(&mut base);
        for index in 1..=9 {
            view.erase(entry(index)).expect("erase");
        }
        for _ in 0..3 {
            assert_eq!(
                view.succ(Uint256::zero(), None).expect("succ"),
                Some(Uint256::from_u64(10))
            );
        }
        assert_eq!(
            view.succ(Uint256::zero(), Some(Uint256::from_u64(10)))
                .expect("succ"),
            None
        );
        view.insert(entry(5)).expect("re-insert");
        assert_eq!(
            view.succ(Uint256::zero(), None).expect("succ"),
            Some(Uint256::from_u64(5))
        );
        assert_eq!(
            view.succ(Uint256::from_u64(5), None).expect("succ"),
            Some(Uint256::from_u64(10))
        );
    }

    /// rippled dd67307e55: metadata longer than the VL encoder limit is
    /// reported as too large and nothing reaches the parent; at or under the
    /// limit the delta is committed and the serialized metadata returned.
    #[test]
    fn bounded_metadata_apply_writes_nothing_when_metadata_is_too_large() {
        let mut parent = Sandbox::new(
            Arc::new(Ledger::new(LedgerHeader::default(), false)),
            ApplyFlags::NONE,
        );
        let rules = parent.rules();
        let uri = get_field_by_symbol("sfURI");
        let did = |index: u64| {
            let mut sle = STLedgerEntry::from_type_and_key(
                LedgerEntryType::DID,
                Uint256::from_u64(index + 1),
            );
            sle.set_field_vl(uri, &[0xAB; 1000]);
            Arc::new(sle)
        };

        // About 1 KB of metadata per created DID: 1,000 of them overflow.
        let mut view = FlowSandbox::new(&mut parent);
        for index in 0..1000 {
            view.insert(did(index)).expect("insert DID");
        }
        let full = view
            .to_tx_meta(Uint256::from_u64(7), 5, None, &rules)
            .expect("metadata");
        let mut serialized = protocol::Serializer::default();
        full.clone()
            .add_raw(&mut serialized, protocol::Ter::TES_SUCCESS, 0);
        assert!(
            serialized.data().len() > protocol::Serializer::MAX_VALUE_OF_LENGTH_FOR_3_BYTE_HEADER
        );
        let parent_back = match view
            .apply_with_tx_meta_bounded(
                Uint256::from_u64(7),
                5,
                None,
                None,
                &rules,
                protocol::Ter::TES_SUCCESS,
                0,
            )
            .expect("bounded apply")
        {
            BoundedTxMetaApply::TooLarge(parent) => parent,
            BoundedTxMetaApply::Applied { .. } => panic!("oversized metadata must not apply"),
        };
        assert!(
            parent_back
                .peek(Keylet::new(LedgerEntryType::DID, Uint256::from_u64(1)))
                .expect("peek")
                .is_none(),
            "nothing may be written when the metadata is too large"
        );

        // A small delta commits and returns the same bytes add_raw writes.
        let mut view = FlowSandbox::new(&mut parent);
        for index in 0..10 {
            view.insert(did(index)).expect("insert DID");
        }
        let mut expected = view
            .to_tx_meta(Uint256::from_u64(8), 5, None, &rules)
            .expect("metadata");
        let mut expected_bytes = protocol::Serializer::default();
        expected.add_raw(&mut expected_bytes, protocol::Ter::TES_SUCCESS, 3);
        match view
            .apply_with_tx_meta_bounded(
                Uint256::from_u64(8),
                5,
                None,
                None,
                &rules,
                protocol::Ter::TES_SUCCESS,
                3,
            )
            .expect("bounded apply")
        {
            BoundedTxMetaApply::Applied { serialized, .. } => {
                assert_eq!(serialized.data(), expected_bytes.data());
            }
            BoundedTxMetaApply::TooLarge(_) => panic!("small metadata must apply"),
        }
        assert!(
            parent
                .peek(Keylet::new(LedgerEntryType::DID, Uint256::from_u64(1)))
                .expect("peek")
                .is_some()
        );
    }

    /// rippled PaymentSandbox::balanceHookIOU sums the debits of every nested
    /// payment-sandbox level and subtracts once from the outermost original
    /// balance. Testnet 21540882 depends on it: 4239.787237248943 minus the
    /// eight earlier debits is 446.436933219075, 5e-13 below the line balance
    /// that the level-by-level bound would allow.
    #[test]
    fn nested_payment_sandboxes_fold_deferred_debits_like_rippled() {
        let issuer = AccountID::from_array([0x11; 20]);
        let holder = AccountID::from_array([0x22; 20]);
        let line_balance = usd(issuer, 4_464_369_332_190_755, -13);
        let mut parent = Sandbox::new(
            Arc::new(Ledger::new(LedgerHeader::default(), false)),
            ApplyFlags::NONE,
        );
        let mut aggregate = FlowSandbox::new(&mut parent);
        aggregate.credit_hook_iou(
            holder,
            issuer,
            usd(issuer, 3_791_986_009_364_741, -12),
            usd(issuer, 4_239_787_237_248_943, -12),
        );
        let mut pass = FlowSandbox::new(&mut aggregate);
        pass.credit_hook_iou(
            holder,
            issuer,
            usd(issuer, 1_364_294_665_126_513, -15),
            usd(issuer, 4_478_012_278_842_020, -13),
        );

        let expected = usd(issuer, 4_464_369_332_190_750, -13);
        assert_eq!(
            pass.balance_hook_iou(holder, issuer, line_balance.clone()),
            expected,
            "delta = 3791.986009364741 + 1.364294665126513 rounds to 3793.350304029868"
        );

        // Committing the pass merges its summed debits into the aggregate
        // (rippled DeferredCredits::apply), giving the same spendable balance.
        pass.apply().expect("commit pass");
        assert_eq!(
            aggregate.balance_hook_iou(holder, issuer, line_balance),
            expected
        );
    }

    #[test]
    fn selected_nested_flow_defers_credited_liquidity_and_owner_count() {
        let issuer = AccountID::from_array([0x11; 20]);
        let holder = AccountID::from_array([0x22; 20]);
        let currency = protocol::currency_from_string("USD");
        let issue = protocol::Issue::new(currency, issuer);
        let credited = STAmount::from_iou_amount(
            protocol::get_field_by_symbol("sfAmount"),
            protocol::IOUAmount::from_parts(50, 0).expect("valid credit"),
            issue,
        );
        let original = credited.zeroed();
        let current = credited.clone();
        let mut parent = Sandbox::new(
            Arc::new(Ledger::new(LedgerHeader::default(), false)),
            ApplyFlags::NONE,
        );
        let mut aggregate = FlowSandbox::new(&mut parent);

        {
            let mut discarded = FlowSandbox::new(&mut aggregate);
            discarded.credit_hook_iou(issuer, holder, credited.clone(), original.clone());
        }
        assert_eq!(
            aggregate.balance_hook_iou(holder, issuer, current.clone()),
            current,
            "a rejected candidate must not poison later strands"
        );

        let before = crate::OwnerCounts {
            owner: 0,
            sponsored: 0,
            sponsoring: 0,
        };
        let after = crate::OwnerCounts {
            owner: 1,
            sponsored: 0,
            sponsoring: 0,
        };
        {
            let mut selected = FlowSandbox::new(&mut aggregate);
            selected.credit_hook_iou(issuer, holder, credited, original);
            selected.adjust_owner_count_hook(holder, before, after);
            selected.apply().expect("select candidate");
        }

        assert_eq!(
            aggregate.balance_hook_iou(holder, issuer, current).signum(),
            0,
            "IOUs credited earlier in one payment cannot fund a later strand"
        );
        assert_eq!(
            aggregate.owner_count_hook(holder, before),
            after,
            "later reserve checks retain the maximum selected owner count"
        );
    }

    #[test]
    fn batch_inner_state_only_commit_drops_tx1_deferred_credit_before_tx2() {
        let issuer = AccountID::from_array([0x31; 20]);
        let holder = AccountID::from_array([0x32; 20]);
        let issue = protocol::Issue::new(protocol::currency_from_string("USD"), issuer);
        let credited = STAmount::from_iou_amount(
            protocol::get_field_by_symbol("sfAmount"),
            protocol::IOUAmount::from_parts(50, 0).expect("valid credit"),
            issue,
        );
        let mut parent = Sandbox::new(
            Arc::new(Ledger::new(LedgerHeader::default(), false)),
            ApplyFlags::NONE,
        );
        let mut whole_batch = FlowSandbox::new(&mut parent);

        // Inner tx1's payment sandbox records a deferred credit while its
        // ledger delta materializes the corresponding current balance.
        let before = crate::OwnerCounts {
            owner: 0,
            sponsored: 0,
            sponsoring: 0,
        };
        let after = crate::OwnerCounts {
            owner: 1,
            sponsored: 0,
            sponsoring: 0,
        };
        {
            let mut tx1 = FlowSandbox::new(&mut whole_batch);
            tx1.credit_hook_iou(issuer, holder, credited.clone(), credited.zeroed());
            tx1.adjust_owner_count_hook(holder, before, after);
            tx1.apply_state_only().expect("commit tx1 state only");
        }

        // A fresh per-transaction view must not inherit tx1's payment tab.
        // It therefore sees tx1's committed balance as spendable. Replaying
        // the event here would incorrectly clamp this balance back to zero.
        let tx2 = FlowSandbox::new(&mut whole_batch);
        assert_eq!(
            tx2.balance_hook_iou(holder, issuer, credited.clone()),
            credited,
            "tx2 sees tx1's committed credit after the raw Batch boundary",
        );
        assert_eq!(
            tx2.owner_count_hook(holder, before),
            before,
            "tx2 does not inherit tx1's payment-local owner-count adjustment",
        );
    }

    #[test]
    fn apply_checks_out_parent_directory_page_before_propagating_replace() {
        let page_keylet = Keylet::new(LedgerEntryType::DirectoryNode, Uint256::from_u64(88));
        let mut page = STLedgerEntry::new(page_keylet);
        page.set_field_u64(protocol::get_field_by_symbol("sfIndexNext"), 0);

        let mut base = Ledger::new(LedgerHeader::default(), false);
        base.raw_insert(Arc::new(page.clone()))
            .expect("seed parent directory page");
        let mut parent = Sandbox::new(Arc::new(base), ApplyFlags::default());

        {
            let mut child = FlowSandbox::new(&mut parent);
            // Read intentionally bypasses the parent ApplyStateTable checkout.
            let read_page = child
                .read(page_keylet)
                .expect("child read")
                .expect("directory page exists");
            let mut replacement = read_page.clone_as_object();
            replacement.set_field_u64(protocol::get_field_by_symbol("sfIndexNext"), 1);
            child
                .raw_replace(Arc::new(STLedgerEntry::from_stobject(
                    replacement,
                    page_keylet.key,
                )))
                .expect("stage page replacement");
            child.apply().expect("propagate directory page replacement");
        }

        assert_eq!(
            parent
                .read(page_keylet)
                .expect("read propagated page")
                .expect("directory page remains")
                .get_field_u64(protocol::get_field_by_symbol("sfIndexNext")),
            1
        );
    }

    #[test]
    fn failed_commit_leaves_parent_without_earlier_child_insert() {
        // ../rippled/src/libxrpl/tx/apply.cpp::applyTransaction exposes a
        // child view only after it passes all parent preconditions.
        let base = Arc::new(Ledger::new(LedgerHeader::default(), false));
        let mut parent = Sandbox::new(base, ApplyFlags::default());
        let inserted_key = Keylet::new(LedgerEntryType::AccountRoot, Uint256::from_u64(1));
        let missing_key = Keylet::new(LedgerEntryType::AccountRoot, Uint256::from_u64(2));

        let result = {
            let mut child = FlowSandbox::new(&mut parent);
            child
                .insert(Arc::new(STLedgerEntry::new(inserted_key)))
                .expect("stage insert");
            child
                .raw_replace(Arc::new(STLedgerEntry::new(missing_key)))
                .expect("stage invalid replacement");
            child.apply()
        };

        assert!(result.is_err());
        assert!(
            !parent
                .exists(inserted_key)
                .expect("read parent after failed commit"),
            "a failed FlowSandbox commit must not expose an earlier insert"
        );
    }

    #[test]
    fn delta_metadata_retains_insert_modify_and_erase_before_commit() {
        // rippled ApplyStateTable::apply builds TxMeta from the isolated
        // transaction delta before it commits the accumulated state table.
        let modify_keylet = Keylet::new(LedgerEntryType::AccountRoot, Uint256::from_u64(11));
        let erase_keylet = Keylet::new(LedgerEntryType::Offer, Uint256::from_u64(12));
        let insert_keylet = Keylet::new(LedgerEntryType::AccountRoot, Uint256::from_u64(13));

        let mut base = Ledger::new(LedgerHeader::default(), false);
        let mut modified = STLedgerEntry::new(modify_keylet);
        let previous_transaction = Uint256::from_u64(0xBEEF);
        modified.set_field_u32(protocol::get_field_by_symbol("sfSequence"), 1);
        modified.set_field_h256(
            protocol::get_field_by_symbol("sfPreviousTxnID"),
            previous_transaction,
        );
        modified.set_field_u32(protocol::get_field_by_symbol("sfPreviousTxnLgrSeq"), 41);
        base.raw_insert(Arc::new(modified.clone()))
            .expect("seed modified entry");
        base.raw_insert(Arc::new(STLedgerEntry::new(erase_keylet)))
            .expect("seed erased entry");
        let mut parent = Sandbox::new(Arc::new(base), ApplyFlags::default());
        let rules = parent.rules();

        let metadata = {
            let mut delta = FlowSandbox::new(&mut parent);
            let mut replacement = modified.clone_as_object();
            replacement.set_field_u32(protocol::get_field_by_symbol("sfSequence"), 2);
            delta
                .raw_replace(Arc::new(STLedgerEntry::from_stobject(
                    replacement,
                    modify_keylet.key,
                )))
                .expect("stage modified entry");
            delta
                .raw_erase(Arc::new(STLedgerEntry::new(erase_keylet)))
                .expect("stage erased entry");
            delta
                .raw_insert(Arc::new(STLedgerEntry::new(insert_keylet)))
                .expect("stage inserted entry");

            delta
                .to_tx_meta(Uint256::from_u64(0xA11CE), 42, None, &rules)
                .expect("delta metadata should build before commit")
        };

        let nodes = metadata.get_nodes();
        assert_eq!(nodes.len(), 3, "every state-delta action needs metadata");
        let modified_node = nodes
            .iter()
            .find(|node| {
                node.fname() == protocol::get_field_by_symbol("sfModifiedNode")
                    && node.get_field_h256(protocol::get_field_by_symbol("sfLedgerIndex"))
                        == modify_keylet.key
            })
            .expect("modified delta needs a ModifiedNode");
        assert_eq!(
            modified_node.get_field_h256(protocol::get_field_by_symbol("sfPreviousTxnID")),
            previous_transaction,
            "threadItem records the prior transaction on the affected node"
        );
        assert_eq!(
            modified_node.get_field_u32(protocol::get_field_by_symbol("sfPreviousTxnLgrSeq")),
            41,
            "threadItem records the prior ledger sequence on the affected node"
        );
        assert!(nodes.iter().any(|node| {
            node.fname() == protocol::get_field_by_symbol("sfDeletedNode")
                && node.get_field_h256(protocol::get_field_by_symbol("sfLedgerIndex"))
                    == erase_keylet.key
        }));
        assert!(nodes.iter().any(|node| {
            node.fname() == protocol::get_field_by_symbol("sfCreatedNode")
                && node.get_field_h256(protocol::get_field_by_symbol("sfLedgerIndex"))
                    == insert_keylet.key
        }));
    }

    #[test]
    fn no_op_modify_is_neither_threaded_nor_reported() {
        let keylet = Keylet::new(LedgerEntryType::RippleState, Uint256::from_u64(0xB6E1));
        let mut original = STLedgerEntry::new(keylet);
        let prior_tx = Uint256::from_u64(0x347A);
        original.set_field_h256(get_field_by_symbol("sfPreviousTxnID"), prior_tx);
        original.set_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq"), 41);

        let mut base = Ledger::new(LedgerHeader::default(), false);
        base.raw_insert(Arc::new(original.clone()))
            .expect("seed trust line");
        let mut parent = Sandbox::new(Arc::new(base), ApplyFlags::default());
        let rules = parent.rules();
        let current_tx = Uint256::from_u64(0xA5EA);

        let metadata = {
            let mut delta = FlowSandbox::new(&mut parent);
            delta
                .raw_replace(Arc::new(original.clone()))
                .expect("stage redundant TrustSet result");
            let metadata = delta
                .to_tx_meta(current_tx, 42, None, &rules)
                .expect("metadata");
            delta
                .apply_with_tx_thread(current_tx, 42, &rules)
                .expect("commit");
            metadata
        };

        assert!(metadata.get_nodes().is_empty());
        let retained = ReadView::read(&parent, keylet)
            .expect("read trust line")
            .expect("trust line remains");
        assert_eq!(
            retained.as_ref(),
            &original,
            "redundant TrustSet must retain the existing transaction thread"
        );
    }

    #[test]
    fn ticket_count_creation_emits_canonical_empty_previous_fields() {
        // TicketCreate materializes an optional sfTicketCount slot. rippled's
        // typed SLE loop selects the original NotPresent slot, so metadata
        // contains an empty PreviousFields object rather than omitting it.
        let account_keylet = Keylet::new(LedgerEntryType::AccountRoot, Uint256::from_u64(0xD4E087));
        let original = STLedgerEntry::new(account_keylet);
        let mut base = Ledger::new(LedgerHeader::default(), false);
        base.raw_insert(Arc::new(original.clone()))
            .expect("seed account root without TicketCount");
        let mut parent = Sandbox::new(Arc::new(base), ApplyFlags::default());
        let rules = parent.rules();

        let metadata = {
            let mut delta = FlowSandbox::new(&mut parent);
            let mut updated = original.clone_as_object();
            updated.set_field_u32(protocol::get_field_by_symbol("sfTicketCount"), 140);
            delta
                .raw_replace(Arc::new(STLedgerEntry::from_stobject(
                    updated,
                    account_keylet.key,
                )))
                .expect("stage TicketCount creation");
            delta
                .to_tx_meta(Uint256::from_u64(0xB61E52), 20_111_099, None, &rules)
                .expect("build TicketCreate metadata")
        };

        let modified = metadata
            .get_nodes()
            .iter()
            .find(|node| {
                node.fname() == protocol::get_field_by_symbol("sfModifiedNode")
                    && node.get_field_h256(protocol::get_field_by_symbol("sfLedgerIndex"))
                        == account_keylet.key
            })
            .expect("account root needs a ModifiedNode");
        let previous_field = protocol::get_field_by_symbol("sfPreviousFields");
        assert!(
            modified.is_field_present(previous_field),
            "selected NotPresent slot must still materialize PreviousFields"
        );
        let previous = modified.get_field_object(previous_field);
        assert!(
            previous
                .iter()
                .all(|field| field.stype() == SerializedTypeId::NotPresent),
            "the selected absent TicketCount slot must serialize as an empty object"
        );
        assert!(
            protocol::serialize_blob(modified)
                .windows(2)
                .any(|bytes| bytes == [0xE6, 0xE1]),
            "affected-node serialization needs canonical empty PreviousFields E6E1"
        );
    }

    #[test]
    fn directed_nftoken_create_offer_threads_destination_account_and_metadata() {
        // A created NFTokenOffer carries sfDestination. rippled threadOwners
        // therefore adds a thread-only modification for that AccountRoot even
        // though the transactor does not otherwise mutate the destination.
        let destination = protocol::AccountID::from_array([0x22; 20]);
        let destination_keylet = account_keylet(Uint160::from_void(destination.data()));
        let offer_keylet = Keylet::new(LedgerEntryType::NFTokenOffer, Uint256::from_u64(0x0FFE12));
        let prior_tx = Uint256::from_u64(0xBEEF);
        let current_tx = Uint256::from_u64(0xA11CE);
        let ledger_seq = 20_115_081;

        let mut destination_root = STLedgerEntry::new(destination_keylet);
        destination_root.set_account_id(get_field_by_symbol("sfAccount"), destination);
        destination_root.set_field_h256(get_field_by_symbol("sfPreviousTxnID"), prior_tx);
        destination_root.set_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq"), ledger_seq - 1);

        let mut base = Ledger::new(LedgerHeader::default(), false);
        base.raw_insert(Arc::new(destination_root))
            .expect("seed directed-offer destination");
        let mut parent = Sandbox::new(Arc::new(base), ApplyFlags::default());
        let rules = parent.rules();

        let metadata = {
            let mut delta = FlowSandbox::new(&mut parent);
            let mut offer = STLedgerEntry::new(offer_keylet);
            offer.set_account_id(get_field_by_symbol("sfDestination"), destination);
            delta.insert(Arc::new(offer)).expect("stage directed offer");

            let metadata = delta
                .to_tx_meta(current_tx, ledger_seq, None, &rules)
                .expect("build directed-offer metadata");
            delta
                .apply_with_tx_thread(current_tx, ledger_seq, &rules)
                .expect("commit directed offer with owner threads");
            metadata
        };

        let destination_after = parent
            .read(destination_keylet)
            .expect("read destination after commit")
            .expect("destination remains present");
        assert_eq!(
            destination_after.get_field_h256(get_field_by_symbol("sfPreviousTxnID")),
            current_tx
        );
        assert_eq!(
            destination_after.get_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq")),
            ledger_seq
        );

        let destination_meta = metadata
            .get_nodes()
            .iter()
            .find(|node| {
                node.fname() == get_field_by_symbol("sfModifiedNode")
                    && node.get_field_h256(get_field_by_symbol("sfLedgerIndex"))
                        == destination_keylet.key
            })
            .expect("destination needs a supplemental ModifiedNode");
        assert_eq!(
            destination_meta.get_field_h256(get_field_by_symbol("sfPreviousTxnID")),
            prior_tx
        );
        assert_eq!(
            destination_meta.get_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq")),
            ledger_seq - 1
        );
        assert!(
            !destination_meta.is_field_present(get_field_by_symbol("sfFinalFields")),
            "rippled newMod owner threads contain only the prior transaction thread"
        );
        assert!(
            !destination_meta.is_field_present(get_field_by_symbol("sfPreviousFields")),
            "thread-only owner metadata must not synthesize PreviousFields"
        );
        assert_eq!(
            destination_meta.iter().count(),
            4,
            "supplemental ModifiedNode must contain only its type, index, and prior thread pair"
        );
        assert_eq!(
            metadata
                .get_nodes()
                .iter()
                .next()
                .expect("created offer metadata node")
                .get_field_h256(get_field_by_symbol("sfLedgerIndex")),
            offer_keylet.key,
            "rippled registers the CreatedNode before supplemental owner metadata"
        );
    }

    #[test]
    fn owner_thread_without_prior_transaction_updates_state_without_empty_metadata_node() {
        // threadItem mutates a never-threaded AccountRoot, but rippled only
        // creates a supplemental ModifiedNode when prevTxID is non-zero.
        let destination = protocol::AccountID::from_array([0x24; 20]);
        let destination_keylet = account_keylet(Uint160::from_void(destination.data()));
        let offer_keylet = Keylet::new(LedgerEntryType::NFTokenOffer, Uint256::from_u64(0x2400));
        let current_tx = Uint256::from_u64(0x2401);

        let mut destination_root = STLedgerEntry::new(destination_keylet);
        destination_root.set_account_id(get_field_by_symbol("sfAccount"), destination);
        let mut base = Ledger::new(LedgerHeader::default(), false);
        base.raw_insert(Arc::new(destination_root))
            .expect("seed never-threaded destination");
        let mut parent = Sandbox::new(Arc::new(base), ApplyFlags::default());
        let rules = parent.rules();

        let metadata = {
            let mut delta = FlowSandbox::new(&mut parent);
            let mut offer = STLedgerEntry::new(offer_keylet);
            offer.set_account_id(get_field_by_symbol("sfDestination"), destination);
            delta.insert(Arc::new(offer)).expect("stage directed offer");
            let metadata = delta
                .to_tx_meta(current_tx, 42, None, &rules)
                .expect("build metadata");
            delta
                .apply_with_tx_thread(current_tx, 42, &rules)
                .expect("commit owner thread");
            metadata
        };

        assert!(!metadata.get_nodes().iter().any(|node| {
            node.fname() == get_field_by_symbol("sfModifiedNode")
                && node.get_field_h256(get_field_by_symbol("sfLedgerIndex"))
                    == destination_keylet.key
        }));
        let destination_after = parent
            .read(destination_keylet)
            .expect("read destination")
            .expect("destination remains present");
        assert_eq!(
            destination_after.get_field_h256(get_field_by_symbol("sfPreviousTxnID")),
            current_tx
        );
    }

    #[test]
    fn multiple_created_entries_reuse_one_supplemental_owner_thread() {
        // ApplyStateTable's newMod map is shared across the full ordered pass.
        // Two created objects for one otherwise-untouched owner must update
        // that AccountRoot once and emit one supplemental ModifiedNode.
        let destination = protocol::AccountID::from_array([0x25; 20]);
        let destination_keylet = account_keylet(Uint160::from_void(destination.data()));
        let prior_tx = Uint256::from_u64(0x2500);
        let current_tx = Uint256::from_u64(0x2501);
        let ledger_seq = 20_115_081;
        let mut destination_root = STLedgerEntry::new(destination_keylet);
        destination_root.set_account_id(get_field_by_symbol("sfAccount"), destination);
        destination_root.set_field_h256(get_field_by_symbol("sfPreviousTxnID"), prior_tx);
        destination_root.set_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq"), ledger_seq - 1);

        let mut base = Ledger::new(LedgerHeader::default(), false);
        base.raw_insert(Arc::new(destination_root))
            .expect("seed shared destination");
        let mut parent = Sandbox::new(Arc::new(base), ApplyFlags::default());
        let rules = parent.rules();
        let metadata = {
            let mut delta = FlowSandbox::new(&mut parent);
            for key in [Uint256::zero(), Uint256::from_array([0xFF; 32])] {
                let mut offer = STLedgerEntry::new(Keylet::new(LedgerEntryType::NFTokenOffer, key));
                offer.set_account_id(get_field_by_symbol("sfDestination"), destination);
                delta.insert(Arc::new(offer)).expect("stage directed offer");
            }
            let metadata = delta
                .to_tx_meta(current_tx, ledger_seq, None, &rules)
                .expect("build shared-owner metadata");
            delta
                .apply_with_tx_thread(current_tx, ledger_seq, &rules)
                .expect("commit shared owner thread");
            metadata
        };

        assert_eq!(
            metadata
                .get_nodes()
                .iter()
                .filter(|node| {
                    node.fname() == get_field_by_symbol("sfModifiedNode")
                        && node.get_field_h256(get_field_by_symbol("sfLedgerIndex"))
                            == destination_keylet.key
                })
                .count(),
            1
        );
        assert_eq!(
            metadata
                .get_nodes()
                .iter()
                .map(|node| node.get_field_h256(get_field_by_symbol("sfLedgerIndex")))
                .collect::<Vec<_>>(),
            vec![
                Uint256::zero(),
                destination_keylet.key,
                Uint256::from_array([0xFF; 32]),
            ],
            "newMod is inserted once between the two ordered CreatedNodes"
        );
        assert_eq!(
            parent
                .read(destination_keylet)
                .expect("read shared destination")
                .expect("shared destination remains")
                .get_field_h256(get_field_by_symbol("sfPreviousTxnID")),
            current_tx
        );
    }

    #[test]
    fn owner_thread_revives_unchanged_modify_in_either_item_order() {
        // ApplyStateTable::getForMod aliases an existing Modify entry. The
        // state result is order-independent, but rippled's metadata is not:
        // an owner threaded before its own map position later runs through the
        // ordinary ModifiedNode branch and gains FinalFields; an owner whose
        // unchanged item was already skipped remains thread-only.
        let destination = protocol::AccountID::from_array([0x33; 20]);
        let destination_keylet = account_keylet(Uint160::from_void(destination.data()));
        for offer_key in [Uint256::zero(), Uint256::from_array([0xFF; 32])] {
            let offer_keylet = Keylet::new(LedgerEntryType::NFTokenOffer, offer_key);
            let prior_tx = Uint256::from_u64(0xCAFE);
            let current_tx = Uint256::from_u64(0xF00D);
            let ledger_seq = 20_115_082;

            let mut destination_root = STLedgerEntry::new(destination_keylet);
            destination_root.set_account_id(get_field_by_symbol("sfAccount"), destination);
            destination_root.set_field_h256(get_field_by_symbol("sfPreviousTxnID"), prior_tx);
            destination_root
                .set_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq"), ledger_seq - 1);

            let mut base = Ledger::new(LedgerHeader::default(), false);
            base.raw_insert(Arc::new(destination_root.clone()))
                .expect("seed unchanged destination");
            let mut parent = Sandbox::new(Arc::new(base), ApplyFlags::default());
            let rules = parent.rules();

            let metadata = {
                let mut delta = FlowSandbox::new(&mut parent);
                delta
                    .raw_replace(Arc::new(destination_root.clone()))
                    .expect("stage unchanged Modify");
                let mut offer = STLedgerEntry::new(offer_keylet);
                offer.set_account_id(get_field_by_symbol("sfDestination"), destination);
                delta
                    .insert(Arc::new(offer))
                    .expect("stage owner-bearing entry");

                let metadata = delta
                    .to_tx_meta(current_tx, ledger_seq, None, &rules)
                    .expect("owner threading must revive unchanged Modify metadata");
                delta
                    .apply_with_tx_thread(current_tx, ledger_seq, &rules)
                    .expect("owner threading must commit unchanged Modify");
                metadata
            };

            let matching_nodes = metadata
                .get_nodes()
                .iter()
                .filter(|node| {
                    node.fname() == get_field_by_symbol("sfModifiedNode")
                        && node.get_field_h256(get_field_by_symbol("sfLedgerIndex"))
                            == destination_keylet.key
                })
                .collect::<Vec<_>>();
            assert_eq!(matching_nodes.len(), 1, "owner thread must be deduplicated");
            assert_eq!(
                matching_nodes[0].get_field_h256(get_field_by_symbol("sfPreviousTxnID")),
                prior_tx
            );
            let source_precedes_owner = offer_key < destination_keylet.key;
            assert_eq!(
                matching_nodes[0].is_field_present(get_field_by_symbol("sfFinalFields")),
                source_precedes_owner,
                "FinalFields presence must follow rippled's ordered items_ mutation"
            );
            if source_precedes_owner {
                assert_eq!(
                    matching_nodes[0]
                        .get_field_object(get_field_by_symbol("sfFinalFields"))
                        .get_account_id(get_field_by_symbol("sfAccount")),
                    destination,
                    "revived normal ModifiedNode must carry canonical AccountRoot FinalFields"
                );
            }
            assert_eq!(
                matching_nodes[0].iter().count(),
                if source_precedes_owner { 5 } else { 4 },
                "owner metadata must contain exactly the rippled fields for its ordering case"
            );

            let destination_after = parent
                .read(destination_keylet)
                .expect("read revived destination")
                .expect("destination remains present");
            assert_eq!(
                destination_after.get_field_h256(get_field_by_symbol("sfPreviousTxnID")),
                current_tx
            );
            assert_eq!(
                destination_after.get_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq")),
                ledger_seq
            );
        }
    }

    #[test]
    fn erased_owner_source_revives_unchanged_modify_in_either_item_order() {
        // DeletedNode runs threadOwners at the same point as CreatedNode.
        // Cover both sides of the ordered-map alias case independently so an
        // EscrowFinish/PayChannelClaim deletion cannot regress while fixing a
        // TrustSet-style supplemental owner.
        let destination = protocol::AccountID::from_array([0x35; 20]);
        let destination_keylet = account_keylet(Uint160::from_void(destination.data()));
        for escrow_key in [Uint256::from_u64(1), Uint256::from_array([0xFF; 32])] {
            let escrow_keylet = Keylet::new(LedgerEntryType::Escrow, escrow_key);
            let prior_tx = Uint256::from_u64(0x3500);
            let current_tx = Uint256::from_u64(0x3501);
            let ledger_seq = 20_115_083;
            let mut destination_root = STLedgerEntry::new(destination_keylet);
            destination_root.set_account_id(get_field_by_symbol("sfAccount"), destination);
            destination_root.set_field_h256(get_field_by_symbol("sfPreviousTxnID"), prior_tx);
            destination_root
                .set_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq"), ledger_seq - 1);
            let mut escrow = STLedgerEntry::new(escrow_keylet);
            escrow.set_account_id(get_field_by_symbol("sfDestination"), destination);

            let mut base = Ledger::new(LedgerHeader::default(), false);
            base.raw_insert(Arc::new(destination_root.clone()))
                .expect("seed unchanged destination");
            base.raw_insert(Arc::new(escrow.clone()))
                .expect("seed erased owner source");
            let mut parent = Sandbox::new(Arc::new(base), ApplyFlags::default());
            let rules = parent.rules();
            let metadata = {
                let mut delta = FlowSandbox::new(&mut parent);
                delta
                    .raw_replace(Arc::new(destination_root.clone()))
                    .expect("stage unchanged Modify");
                delta
                    .raw_erase(Arc::new(escrow))
                    .expect("stage Escrow erase");
                let metadata = delta
                    .to_tx_meta(current_tx, ledger_seq, None, &rules)
                    .expect("build erased-owner metadata");
                delta
                    .apply_with_tx_thread(current_tx, ledger_seq, &rules)
                    .expect("commit erased-owner thread");
                metadata
            };

            let destination_node = metadata
                .get_nodes()
                .iter()
                .find(|node| {
                    node.fname() == get_field_by_symbol("sfModifiedNode")
                        && node.get_field_h256(get_field_by_symbol("sfLedgerIndex"))
                            == destination_keylet.key
                })
                .expect("erased source must thread destination");
            assert_eq!(
                destination_node.is_field_present(get_field_by_symbol("sfFinalFields")),
                escrow_key < destination_keylet.key,
                "DeletedNode owner metadata must retain rippled's ordered alias behavior"
            );
            if escrow_key < destination_keylet.key {
                assert_eq!(
                    destination_node
                        .get_field_object(get_field_by_symbol("sfFinalFields"))
                        .get_account_id(get_field_by_symbol("sfAccount")),
                    destination
                );
            }
            assert_eq!(
                parent
                    .read(destination_keylet)
                    .expect("read threaded destination")
                    .expect("destination remains")
                    .get_field_h256(get_field_by_symbol("sfPreviousTxnID")),
                current_tx
            );
        }
    }

    #[test]
    fn deleted_ripple_state_threads_both_issuer_accounts_and_metadata() {
        let low = protocol::AccountID::from_array([0x41; 20]);
        let high = protocol::AccountID::from_array([0x42; 20]);
        let low_keylet = account_keylet(Uint160::from_void(low.data()));
        let high_keylet = account_keylet(Uint160::from_void(high.data()));
        let line_keylet = Keylet::new(LedgerEntryType::RippleState, Uint256::from_u64(0x5157));
        let prior_tx = Uint256::from_u64(0x1111);
        let current_tx = Uint256::from_u64(0x2222);
        let ledger_seq = 20_115_083;

        let make_account = |keylet: Keylet, account: protocol::AccountID| {
            let mut root = STLedgerEntry::new(keylet);
            root.set_account_id(get_field_by_symbol("sfAccount"), account);
            root.set_field_h256(get_field_by_symbol("sfPreviousTxnID"), prior_tx);
            root.set_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq"), ledger_seq - 1);
            root
        };
        let currency = protocol::currency_from_string("USD");
        let mut line = STLedgerEntry::new(line_keylet);
        line.set_field_amount(
            get_field_by_symbol("sfLowLimit"),
            protocol::STAmount::from_iou_amount(
                get_field_by_symbol("sfLowLimit"),
                protocol::IOUAmount::new(),
                protocol::Issue::new(currency, low),
            ),
        );
        line.set_field_amount(
            get_field_by_symbol("sfHighLimit"),
            protocol::STAmount::from_iou_amount(
                get_field_by_symbol("sfHighLimit"),
                protocol::IOUAmount::new(),
                protocol::Issue::new(currency, high),
            ),
        );

        let mut base = Ledger::new(LedgerHeader::default(), false);
        base.raw_insert(Arc::new(make_account(low_keylet, low)))
            .expect("seed low issuer");
        base.raw_insert(Arc::new(make_account(high_keylet, high)))
            .expect("seed high issuer");
        base.raw_insert(Arc::new(line.clone()))
            .expect("seed trust line");
        let mut parent = Sandbox::new(Arc::new(base), ApplyFlags::default());
        let rules = parent.rules();

        let metadata = {
            let mut delta = FlowSandbox::new(&mut parent);
            delta.raw_erase(Arc::new(line)).expect("erase trust line");
            let metadata = delta
                .to_tx_meta(current_tx, ledger_seq, None, &rules)
                .expect("build trust-line deletion metadata");
            delta
                .apply_with_tx_thread(current_tx, ledger_seq, &rules)
                .expect("commit trust-line deletion");
            metadata
        };

        for owner_keylet in [low_keylet, high_keylet] {
            let owner = parent
                .read(owner_keylet)
                .expect("read threaded issuer")
                .expect("issuer remains present");
            assert_eq!(
                owner.get_field_h256(get_field_by_symbol("sfPreviousTxnID")),
                current_tx
            );
            assert_eq!(
                owner.get_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq")),
                ledger_seq
            );
            let nodes = metadata
                .get_nodes()
                .iter()
                .filter(|node| {
                    node.fname() == get_field_by_symbol("sfModifiedNode")
                        && node.get_field_h256(get_field_by_symbol("sfLedgerIndex"))
                            == owner_keylet.key
                })
                .collect::<Vec<_>>();
            assert_eq!(nodes.len(), 1, "each issuer needs one supplemental node");
            assert_eq!(
                nodes[0].get_field_h256(get_field_by_symbol("sfPreviousTxnID")),
                prior_tx
            );
            assert_eq!(
                nodes[0].get_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq")),
                ledger_seq - 1
            );
        }
        assert_eq!(
            metadata
                .get_nodes()
                .iter()
                .next()
                .expect("deleted trust-line metadata node")
                .get_field_h256(get_field_by_symbol("sfLedgerIndex")),
            line_keylet.key,
            "rippled registers the DeletedNode before supplemental owner metadata"
        );
        assert!(
            !parent.exists(line_keylet).expect("read erased trust line"),
            "trust line must remain erased"
        );
    }

    #[test]
    fn erased_generic_entry_threads_account_and_destination_and_skips_absent_owner() {
        let account = protocol::AccountID::from_array([0x51; 20]);
        let destination = protocol::AccountID::from_array([0x52; 20]);
        let account_key = account_keylet(Uint160::from_void(account.data()));
        let destination_key = account_keylet(Uint160::from_void(destination.data()));
        let escrow_key = Keylet::new(LedgerEntryType::Escrow, Uint256::from_u64(0xE5C20));
        let prior_tx = Uint256::from_u64(0x3333);
        let current_tx = Uint256::from_u64(0x4444);
        let ledger_seq = 20_115_084;

        let make_account = |keylet: Keylet, id: protocol::AccountID| {
            let mut root = STLedgerEntry::new(keylet);
            root.set_account_id(get_field_by_symbol("sfAccount"), id);
            root.set_field_h256(get_field_by_symbol("sfPreviousTxnID"), prior_tx);
            root.set_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq"), ledger_seq - 1);
            root
        };
        let mut escrow = STLedgerEntry::new(escrow_key);
        escrow.set_account_id(get_field_by_symbol("sfAccount"), account);
        escrow.set_account_id(get_field_by_symbol("sfDestination"), destination);

        let mut base = Ledger::new(LedgerHeader::default(), false);
        base.raw_insert(Arc::new(make_account(account_key, account)))
            .expect("seed escrow owner");
        base.raw_insert(Arc::new(make_account(destination_key, destination)))
            .expect("seed escrow destination");
        base.raw_insert(Arc::new(escrow.clone()))
            .expect("seed escrow");
        let mut parent = Sandbox::new(Arc::new(base), ApplyFlags::default());
        let rules = parent.rules();

        let metadata = {
            let mut delta = FlowSandbox::new(&mut parent);
            delta.raw_erase(Arc::new(escrow)).expect("erase escrow");
            let metadata = delta
                .to_tx_meta(current_tx, ledger_seq, None, &rules)
                .expect("build escrow deletion metadata");
            delta
                .apply_with_tx_thread(current_tx, ledger_seq, &rules)
                .expect("commit escrow deletion");
            metadata
        };

        for owner_keylet in [account_key, destination_key] {
            let owner = parent
                .read(owner_keylet)
                .expect("read threaded escrow party")
                .expect("escrow party remains present");
            assert_eq!(
                owner.get_field_h256(get_field_by_symbol("sfPreviousTxnID")),
                current_tx
            );
            assert_eq!(
                owner.get_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq")),
                ledger_seq
            );
            assert!(metadata.get_nodes().iter().any(|node| {
                node.fname() == get_field_by_symbol("sfModifiedNode")
                    && node.get_field_h256(get_field_by_symbol("sfLedgerIndex")) == owner_keylet.key
                    && node.get_field_h256(get_field_by_symbol("sfPreviousTxnID")) == prior_tx
                    && node.get_field_u32(get_field_by_symbol("sfPreviousTxnLgrSeq"))
                        == ledger_seq - 1
            }));
        }

        // A missing referenced account matches getForMod's nullptr path: the
        // existing party still threads, while no synthetic account or metadata
        // node is created for the absent destination.
        let missing = protocol::AccountID::from_array([0x53; 20]);
        let missing_key = account_keylet(Uint160::from_void(missing.data()));
        let missing_current_tx = Uint256::from_u64(0x5555);
        let missing_escrow_key = Keylet::new(LedgerEntryType::Escrow, Uint256::from_u64(0xE5C21));
        let mut missing_escrow = STLedgerEntry::new(missing_escrow_key);
        missing_escrow.set_account_id(get_field_by_symbol("sfAccount"), account);
        missing_escrow.set_account_id(get_field_by_symbol("sfDestination"), missing);
        parent
            .insert(Arc::new(missing_escrow.clone()))
            .expect("seed escrow with missing destination");

        let missing_meta = {
            let mut delta = FlowSandbox::new(&mut parent);
            delta
                .raw_erase(Arc::new(missing_escrow))
                .expect("erase escrow with missing destination");
            let metadata = delta
                .to_tx_meta(missing_current_tx, ledger_seq + 1, None, &rules)
                .expect("missing destination is non-fatal");
            delta
                .apply_with_tx_thread(missing_current_tx, ledger_seq + 1, &rules)
                .expect("commit with missing destination");
            metadata
        };
        assert!(!parent.exists(missing_key).expect("missing stays absent"));
        assert!(!missing_meta.get_nodes().iter().any(|node| {
            node.get_field_h256(get_field_by_symbol("sfLedgerIndex")) == missing_key.key
        }));
    }

    #[test]
    fn dropped_sandbox_never_mutates_parent() {
        let base = Arc::new(Ledger::new(LedgerHeader::default(), false));
        let mut parent = Sandbox::new(base, ApplyFlags::default());
        let keylet = Keylet::new(LedgerEntryType::AccountRoot, Uint256::from_u64(77));
        let entry = Arc::new(STLedgerEntry::new(keylet));

        {
            let mut dry = FlowSandbox::new(&mut parent);
            dry.insert(entry).expect("stage dry mutation");
            assert!(dry.exists(keylet).expect("read dry sandbox"));
        }

        assert!(!parent.exists(keylet).expect("parent stays unchanged"));
    }
}

/// A read-only view of the base of the payment-engine strand that `view` is
/// nested in (rippled OfferStream `cancelView_`). Reads and balance hooks
/// fall back to `view` itself outside a strand. Its `ApplyView` side only
/// serves reads (`peek`); every mutation fails.
#[derive(Debug)]
pub struct StrandBaseView<'a, V: ReadView + ?Sized> {
    view: &'a V,
}

impl<'a, V: ReadView + ?Sized> StrandBaseView<'a, V> {
    pub fn new(view: &'a V) -> Self {
        Self { view }
    }
}

impl<V: ReadView + ?Sized> ReadView for StrandBaseView<'_, V> {
    fn open(&self) -> bool {
        self.view.open()
    }
    fn header(&self) -> LedgerHeader {
        self.view.header()
    }
    fn fees(&self) -> Fees {
        self.view.fees()
    }
    fn rules(&self) -> Rules {
        self.view.rules()
    }
    fn exists(&self, keylet: Keylet) -> Result<bool, ViewError> {
        Ok(self.read(keylet)?.is_some())
    }
    fn succ(&self, key: Uint256, last: Option<Uint256>) -> Result<Option<Uint256>, ViewError> {
        self.view.succ(key, last)
    }
    fn read(&self, keylet: Keylet) -> Result<Option<Arc<STLedgerEntry>>, ViewError> {
        self.view
            .strand_base_read(keylet)
            .unwrap_or_else(|| self.view.read(keylet))
    }
    fn sles(&self) -> Result<Vec<Arc<STLedgerEntry>>, ViewError> {
        self.view.sles()
    }
    fn tx_exists(&self, key: Uint256) -> Result<bool, ViewError> {
        self.view.tx_exists(key)
    }
    fn tx_read(&self, key: Uint256) -> Result<Option<ReadViewTx>, ViewError> {
        self.view.tx_read(key)
    }
    fn txs(&self) -> Result<Vec<ReadViewTx>, ViewError> {
        self.view.txs()
    }
    fn balance_hook_iou(
        &self,
        account: AccountID,
        issuer: AccountID,
        amount: STAmount,
    ) -> STAmount {
        match self
            .view
            .strand_base_balance_hook_iou(account, issuer, &amount)
        {
            Some(balance) => balance,
            None => self.view.balance_hook_iou(account, issuer, amount),
        }
    }
    fn balance_hook_mpt(&self, account: AccountID, issue: MPTIssue, amount: i64) -> STAmount {
        self.view
            .strand_base_balance_hook_mpt(account, issue, amount)
            .unwrap_or_else(|| self.view.balance_hook_mpt(account, issue, amount))
    }
    fn balance_hook_self_issue_mpt(&self, issue: MPTIssue, amount: i64) -> STAmount {
        self.view
            .strand_base_balance_hook_self_issue_mpt(issue, amount)
            .unwrap_or_else(|| self.view.balance_hook_self_issue_mpt(issue, amount))
    }
    fn owner_count_hook(
        &self,
        account: AccountID,
        count: crate::OwnerCounts,
    ) -> crate::OwnerCounts {
        self.view
            .strand_base_owner_count_hook(account, count)
            .unwrap_or_else(|| self.view.owner_count_hook(account, count))
    }
}

fn strand_base_view_is_read_only() -> ViewError {
    ViewError::Conversion("the strand base view is read-only".to_owned())
}

impl<V: ReadView + ?Sized> RawView for StrandBaseView<'_, V> {
    fn raw_erase(&mut self, _sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        Err(strand_base_view_is_read_only())
    }
    fn raw_insert(&mut self, _sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        Err(strand_base_view_is_read_only())
    }
    fn raw_replace(&mut self, _sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        Err(strand_base_view_is_read_only())
    }
    fn raw_destroy_xrp(&mut self, _fee: XRPAmount) -> Result<(), ViewError> {
        Err(strand_base_view_is_read_only())
    }
}

impl<V: ReadView + ?Sized> ApplyView for StrandBaseView<'_, V> {
    fn flags(&self) -> ApplyFlags {
        ApplyFlags::NONE
    }
    fn peek(&mut self, k: Keylet) -> Result<Option<Arc<STLedgerEntry>>, ViewError> {
        self.read(k)
    }
    fn insert(&mut self, _sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        Err(strand_base_view_is_read_only())
    }
    fn update(&mut self, _sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        Err(strand_base_view_is_read_only())
    }
    fn erase(&mut self, _sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        Err(strand_base_view_is_read_only())
    }
    fn destroy_xrp(&mut self, _fee: XRPAmount) -> Result<(), ViewError> {
        Err(strand_base_view_is_read_only())
    }
}
