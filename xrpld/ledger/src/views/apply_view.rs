//! Rust port of `xrpl::ApplyView` from `xrpl/ledger/ApplyView.h`.

use std::sync::Arc;

use basics::base_uint::Uint256;
use protocol::{
    AccountID, ApplyFlags, Keylet, MPTIssue, Rules, STAmount, STLedgerEntry, XRPAmount,
};

use crate::Fees;
use crate::apply_state_table::ApplyStateTable;
use crate::raw_view::RawView;
use crate::read_view::{ReadView, ViewError};

///
/// Provides the `peek`/`insert`/`update`/`erase` SLE checkout pattern,
/// directory helpers (`dirAppend`/`dirInsert`/`dirRemove`), and
/// owner-count adjustment hooks.
pub trait ApplyView: ReadView + RawView {
    fn flags(&self) -> ApplyFlags;

    /// Checkout a mutable SLE. Returns `None` if the key doesn't exist.
    fn peek(&mut self, k: Keylet) -> Result<Option<Arc<STLedgerEntry>>, ViewError>;

    /// Insert a new SLE into the view.
    fn insert(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError>;

    /// Mark a previously peeked SLE as updated.
    fn update(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError>;

    /// Erase a previously peeked SLE.
    fn erase(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError>;

    /// Destroy XRP (fee collection).
    fn destroy_xrp(&mut self, fee: XRPAmount) -> Result<(), ViewError>;

    /// Hook called when IOU credit occurs (overridden by PaymentSandbox).
    fn credit_hook_iou(
        &mut self,
        _from: AccountID,
        _to: AccountID,
        _amount: STAmount,
        _pre_credit_balance: STAmount,
    ) {
    }

    /// Hook called when MPT credit occurs.
    fn credit_hook_mpt(
        &mut self,
        _from: AccountID,
        _to: AccountID,
        _amount: STAmount,
        _pre_credit_balance_holder: u64,
        _pre_credit_balance_issuer: i64,
    ) {
    }

    /// Hook called when an MPT issuer-owned offer consumes issuance capacity
    /// without a physical issuer-to-issuer ledger transfer.
    fn issuer_self_debit_hook_mpt(&mut self, _issue: MPTIssue, _amount: u64, _orig_balance: i64) {}

    /// Hook called when owner count changes (overridden by PaymentSandbox).
    fn adjust_owner_count_hook(
        &mut self,
        _account: AccountID,
        _cur: crate::OwnerCounts,
        _next: crate::OwnerCounts,
    ) {
    }

    /// rippled #8739 `ApplyViewBase::markPersistent`: record `key` as a
    /// persistent delete, an erase that is valid whatever the transaction's
    /// outcome (an unfunded offer, an expired credential). The key is kept
    /// when this view is applied to its parent and dropped when the view is
    /// discarded. With fixCleanup3_6_0 the transactor erases the recorded
    /// entries again after a `tec` reset. Only views that can be reset or
    /// applied keep the keys; the default ignores them, as rippled's
    /// `applyPersistent` does for a non-`ApplyViewBase` target.
    fn mark_persistent(&mut self, _key: Uint256) {}

    /// The keys recorded with `mark_persistent` (rippled `persistentKeys`).
    fn persistent_keys(&self) -> std::collections::BTreeSet<Uint256> {
        std::collections::BTreeSet::new()
    }

    /// rippled `ApplyView::erasePersistent`: erase a peeked SLE and record
    /// its key as a persistent delete.
    fn erase_persistent(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        let key = *sle.key();
        self.erase(sle)?;
        self.mark_persistent(key);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ApplyViewImpl — concrete implementation backed by ApplyStateTable
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ApplyViewImpl<B> {
    base: Arc<B>,
    header: crate::LedgerHeader,
    table: ApplyStateTable,
    flags: ApplyFlags,
}

impl<B> ApplyViewImpl<B>
where
    B: ReadView,
{
    pub fn new(base: Arc<B>, flags: ApplyFlags) -> Self {
        let header = base.header();
        Self {
            base,
            header,
            table: ApplyStateTable::new(),
            flags,
        }
    }

    /// Construct an apply view whose state is based on `base`, but whose
    /// ledger context is the ledger being built.
    ///
    /// Consensus applies transactions to a child ledger while reading the
    /// parent's state tree. Keeping those two facts separate matches
    /// rippled's closed `OpenView`: transaction code must observe the child
    /// sequence and close-time header, not the parent header.
    pub fn new_with_header(base: Arc<B>, header: crate::LedgerHeader, flags: ApplyFlags) -> Self {
        Self {
            base,
            header,
            table: ApplyStateTable::new(),
            flags,
        }
    }

    pub fn table(&self) -> &ApplyStateTable {
        &self.table
    }

    pub fn into_table(self) -> ApplyStateTable {
        self.table
    }
}

impl<B> ReadView for ApplyViewImpl<B>
where
    B: ReadView,
{
    fn open(&self) -> bool {
        self.base.open()
    }

    fn header(&self) -> crate::LedgerHeader {
        self.header
    }

    fn fees(&self) -> Fees {
        self.base.fees()
    }

    fn rules(&self) -> Rules {
        self.base.rules()
    }

    fn exists(&self, k: Keylet) -> Result<bool, ViewError> {
        self.table.exists(self.base.as_ref(), k)
    }

    fn succ(&self, key: Uint256, last: Option<Uint256>) -> Result<Option<Uint256>, ViewError> {
        self.table.succ(self.base.as_ref(), key, last)
    }

    fn read(&self, k: Keylet) -> Result<Option<Arc<STLedgerEntry>>, ViewError> {
        self.table.read(self.base.as_ref(), k)
    }

    fn sles(&self) -> Result<Vec<Arc<STLedgerEntry>>, ViewError> {
        self.base.sles()
    }

    fn tx_exists(&self, key: Uint256) -> Result<bool, ViewError> {
        self.base.tx_exists(key)
    }

    fn tx_read(&self, key: Uint256) -> Result<Option<crate::read_view::ReadViewTx>, ViewError> {
        self.base.tx_read(key)
    }

    fn txs(&self) -> Result<Vec<crate::read_view::ReadViewTx>, ViewError> {
        self.base.txs()
    }

    fn balance_hook_iou(
        &self,
        account: AccountID,
        issuer: AccountID,
        amount: STAmount,
    ) -> STAmount {
        self.base.balance_hook_iou(account, issuer, amount)
    }

    fn collect_deferred_iou_adjustments(
        &self,
        account: AccountID,
        issuer: AccountID,
        currency: protocol::Currency,
        out: &mut Vec<crate::read_view::DeferredIouAdjustment>,
    ) {
        self.base
            .collect_deferred_iou_adjustments(account, issuer, currency, out)
    }

    fn balance_hook_mpt(&self, account: AccountID, issue: MPTIssue, amount: i64) -> STAmount {
        self.base.balance_hook_mpt(account, issue, amount)
    }

    fn balance_hook_self_issue_mpt(&self, issue: MPTIssue, amount: i64) -> STAmount {
        self.base.balance_hook_self_issue_mpt(issue, amount)
    }

    fn owner_count_hook(
        &self,
        account: AccountID,
        count: crate::OwnerCounts,
    ) -> crate::OwnerCounts {
        self.base.owner_count_hook(account, count)
    }
}

impl<B> RawView for ApplyViewImpl<B>
where
    B: ReadView,
{
    fn raw_erase(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        self.table.erase(self.base.as_ref(), sle)
    }

    fn raw_insert(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        self.table.insert(self.base.as_ref(), sle)
    }

    fn raw_replace(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        self.table.replace(self.base.as_ref(), sle)
    }

    fn raw_destroy_xrp(&mut self, fee: XRPAmount) -> Result<(), ViewError> {
        self.table.destroy_xrp(fee);
        Ok(())
    }
}

impl<B> ApplyView for ApplyViewImpl<B>
where
    B: ReadView,
{
    fn flags(&self) -> ApplyFlags {
        self.flags
    }

    fn peek(&mut self, k: Keylet) -> Result<Option<Arc<STLedgerEntry>>, ViewError> {
        self.table.peek(self.base.as_ref(), k)
    }

    fn insert(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        self.raw_insert(sle)
    }

    fn update(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        self.table.update(self.base.as_ref(), sle)
    }

    fn erase(&mut self, sle: Arc<STLedgerEntry>) -> Result<(), ViewError> {
        self.raw_erase(sle)
    }

    fn destroy_xrp(&mut self, fee: XRPAmount) -> Result<(), ViewError> {
        self.raw_destroy_xrp(fee)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use protocol::ApplyFlags;

    use super::ApplyViewImpl;
    use crate::{Ledger, ReadView};

    #[test]
    fn build_view_reads_parent_state_with_child_header() {
        let parent = Arc::new(Ledger::from_ledger_seq_and_close_time(10, 100, false));
        let child_header = Ledger::from_previous(&parent, 110).header();
        let view =
            ApplyViewImpl::new_with_header(Arc::clone(&parent), child_header, ApplyFlags::NONE);

        assert_eq!(parent.header().seq, 10);
        assert_eq!(view.seq(), 11);
        assert_eq!(view.header().parent_hash, parent.header().hash);
        assert_eq!(view.header().parent_close_time, parent.header().close_time);
    }
}

// ---------------------------------------------------------------------------
// Free-standing ledger helpers matching reference AccountRootHelpers.h
// ---------------------------------------------------------------------------

fn confine_owner_count(current: u32, adjustment: i32) -> u32 {
    let result = current as i64 + adjustment as i64;
    if result < 0 {
        0
    } else if result > u32::MAX as i64 {
        u32::MAX
    } else {
        result as u32
    }
}

pub fn adjust_owner_count(
    view: &mut dyn ApplyView,
    sle: &Arc<STLedgerEntry>,
    amount: i32,
) -> Result<(), ViewError> {
    let current = sle.get_field_u32(protocol::get_field_by_symbol("sfOwnerCount"));
    let account = sle.get_account_id(protocol::get_field_by_symbol("sfAccount"));
    let adjusted = confine_owner_count(current, amount);
    let mut updated = sle.clone_as_object();
    updated.set_field_u32(protocol::get_field_by_symbol("sfOwnerCount"), adjusted);
    let updated = Arc::new(STLedgerEntry::from_stobject(updated, *sle.key()));
    view.adjust_owner_count_hook(
        account,
        crate::OwnerCounts::from_sle(sle),
        crate::OwnerCounts::from_sle(&updated),
    );
    view.update(updated)
}

pub fn is_global_frozen(view: &dyn ReadView, issuer: &AccountID) -> Result<bool, ViewError> {
    if issuer.is_zero() {
        return Ok(false);
    }
    let account_keylet =
        protocol::account_keylet(basics::base_uint::Uint160::from_void(issuer.data()));
    let Some(sle) = view.read(account_keylet)? else {
        return Ok(false);
    };
    let flags = sle.get_field_u32(protocol::get_field_by_symbol("sfFlags"));
    // lsfGlobalFreeze = 0x00400000
    Ok(flags & 0x0040_0000 != 0)
}

pub fn xrp_liquid(
    view: &dyn ReadView,
    id: &AccountID,
    owner_count_adj: i32,
) -> Result<XRPAmount, ViewError> {
    let account_keylet = protocol::account_keylet(basics::base_uint::Uint160::from_void(id.data()));
    let Some(sle) = view.read(account_keylet)? else {
        return Ok(XRPAmount::new());
    };
    let balance = view.balance_hook_iou(
        *id,
        protocol::xrp_account(),
        sle.get_field_amount(protocol::get_field_by_symbol("sfBalance")),
    );
    let reserve = if crate::is_pseudo_account(&sle) {
        0
    } else {
        let owner_count = view
            .owner_count_hook(*id, crate::OwnerCounts::from_sle(&sle))
            .count();
        crate::effective_account_reserve_with_owner_count(
            view.fees(),
            &sle,
            owner_count,
            owner_count_adj,
            0,
        ) as i64
    };
    let liquid = balance.xrp().drops() - reserve;
    Ok(if liquid < 0 {
        XRPAmount::new()
    } else {
        XRPAmount::from_drops(liquid)
    })
}
