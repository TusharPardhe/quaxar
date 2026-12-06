//! rippled 3.5.0 `BuildReadView` (aa479f18c8): a view of a ledger being
//! built that parses each entry once.
//!
//! `Ledger::read` walks the state map and parses the entry on every call, and
//! `Ledger::succ` walks the state map on every call. The transactions of one
//! ledger mostly read the same entries (order books, AMM pools), and a
//! payment reads them again on every liquidity pass. This view keeps what the
//! base returned and returns it again.
//!
//! Each cache holds at most `max_entries` keys, so a ledger that reads very
//! many distinct entries cannot make the build hold them all. Once a cache is
//! full it keeps the keys it has and answers other keys from the base,
//! without caching, exactly as if there were no cache. A limit of 0 turns the
//! cache off. The base must not change while the view is in use.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use basics::base_uint::Uint256;
use basics::unordered_containers::HardenedHashMap;
use protocol::{Keylet, STLedgerEntry};

use crate::read_view::{DigestAwareReadView, ReadView, ReadViewTx, ViewError};
use crate::{Fees, LedgerHeader};

/// rippled `BuildReadView::kDefaultMaxEntries`: the limit when
/// `[ledger_build] max_cached_items` is not set.
pub const DEFAULT_MAX_ENTRIES: usize = 250_000;

/// rippled `Config::kMaxLedgerBuildEntryCacheMaxEntries`.
pub const MAX_MAX_ENTRIES: usize = 10_000_000;

static CONFIGURED_MAX_ENTRIES: AtomicUsize = AtomicUsize::new(DEFAULT_MAX_ENTRIES);

/// Set the limit `BuildReadView::for_build` uses, from
/// `[ledger_build] max_cached_items` (0 turns the cache off).
pub fn set_configured_max_entries(max_entries: usize) {
    CONFIGURED_MAX_ENTRIES.store(max_entries, Ordering::Relaxed);
}

/// The limit `BuildReadView::for_build` uses.
pub fn configured_max_entries() -> usize {
    CONFIGURED_MAX_ENTRIES.load(Ordering::Relaxed)
}

#[derive(Debug)]
pub struct BuildReadView<B> {
    base: Arc<B>,
    max_entries: usize,
    /// By key; `None` if there is no such entry.
    entries: Mutex<HardenedHashMap<Uint256, Option<Arc<STLedgerEntry>>>>,
    /// The next key, if any.
    successors: Mutex<HardenedHashMap<Uint256, Option<Uint256>>>,
}

impl<B: ReadView> BuildReadView<B> {
    pub fn new(base: Arc<B>, max_entries: usize) -> Self {
        Self {
            base,
            max_entries,
            entries: Mutex::new(HardenedHashMap::default()),
            successors: Mutex::new(HardenedHashMap::default()),
        }
    }

    /// A view with the configured limit.
    pub fn for_build(base: Arc<B>) -> Self {
        Self::new(base, configured_max_entries())
    }

    pub fn base(&self) -> &Arc<B> {
        &self.base
    }

    /// How many keys each cache holds now.
    pub fn cached_counts(&self) -> (usize, usize) {
        (
            self.entries.lock().expect("entries mutex").len(),
            self.successors.lock().expect("successors mutex").len(),
        )
    }

    fn entry(&self, key: Uint256) -> Result<Option<Arc<STLedgerEntry>>, ViewError> {
        if let Some(sle) = self.entries.lock().expect("entries mutex").get(&key) {
            return Ok(sle.clone());
        }
        // Read untyped, so one cached result serves reads of any type.
        let sle = self.base.read(protocol::unchecked_keylet(key))?;
        let mut entries = self.entries.lock().expect("entries mutex");
        if entries.len() < self.max_entries {
            entries.insert(key, sle.clone());
        }
        Ok(sle)
    }

    fn successor(&self, key: Uint256) -> Result<Option<Uint256>, ViewError> {
        if let Some(next) = self.successors.lock().expect("successors mutex").get(&key) {
            return Ok(*next);
        }
        let next = self.base.succ(key, None)?;
        let mut successors = self.successors.lock().expect("successors mutex");
        if successors.len() < self.max_entries {
            successors.insert(key, next);
        }
        Ok(next)
    }
}

impl<B: ReadView> ReadView for BuildReadView<B> {
    fn open(&self) -> bool {
        self.base.open()
    }

    fn header(&self) -> LedgerHeader {
        self.base.header()
    }

    fn fees(&self) -> Fees {
        self.base.fees()
    }

    fn rules(&self) -> protocol::Rules {
        self.base.rules()
    }

    fn exists(&self, keylet: Keylet) -> Result<bool, ViewError> {
        // Like `Ledger::exists`, the type is not checked. An entry that has
        // not been read is not parsed just to answer this. A cached miss is
        // still asked of the base: `Ledger::read` also misses an entry that
        // does not parse, which `Ledger::exists` reports as present.
        if matches!(
            self.entries.lock().expect("entries mutex").get(&keylet.key),
            Some(Some(_))
        ) {
            return Ok(true);
        }
        self.base.exists(keylet)
    }

    fn succ(&self, key: Uint256, last: Option<Uint256>) -> Result<Option<Uint256>, ViewError> {
        let next = self.successor(key)?;
        Ok(next.filter(|next| last.is_none_or(|last| *next < last)))
    }

    fn read(&self, keylet: Keylet) -> Result<Option<Arc<STLedgerEntry>>, ViewError> {
        Ok(self
            .entry(keylet.key)?
            .filter(|sle| keylet.check_ledger_entry(sle.get_type(), *sle.key())))
    }

    fn sles(&self) -> Result<Vec<Arc<STLedgerEntry>>, ViewError> {
        self.base.sles()
    }

    fn tx_exists(&self, key: Uint256) -> Result<bool, ViewError> {
        self.base.tx_exists(key)
    }

    fn tx_read(&self, key: Uint256) -> Result<Option<ReadViewTx>, ViewError> {
        self.base.tx_read(key)
    }

    fn txs(&self) -> Result<Vec<ReadViewTx>, ViewError> {
        self.base.txs()
    }

    fn balance_hook_iou(
        &self,
        account: protocol::AccountID,
        issuer: protocol::AccountID,
        amount: protocol::STAmount,
    ) -> protocol::STAmount {
        self.base.balance_hook_iou(account, issuer, amount)
    }

    fn collect_deferred_iou_adjustments(
        &self,
        account: protocol::AccountID,
        issuer: protocol::AccountID,
        currency: protocol::Currency,
        out: &mut Vec<crate::read_view::DeferredIouAdjustment>,
    ) {
        self.base
            .collect_deferred_iou_adjustments(account, issuer, currency, out)
    }

    fn balance_hook_mpt(
        &self,
        account: protocol::AccountID,
        issue: protocol::MPTIssue,
        amount: i64,
    ) -> protocol::STAmount {
        self.base.balance_hook_mpt(account, issue, amount)
    }

    fn balance_hook_self_issue_mpt(
        &self,
        issue: protocol::MPTIssue,
        amount: i64,
    ) -> protocol::STAmount {
        self.base.balance_hook_self_issue_mpt(issue, amount)
    }

    fn owner_count_hook(
        &self,
        account: protocol::AccountID,
        count: crate::OwnerCounts,
    ) -> crate::OwnerCounts {
        self.base.owner_count_hook(account, count)
    }
}

impl<B: DigestAwareReadView> DigestAwareReadView for BuildReadView<B> {
    fn digest(&self, key: Uint256) -> Result<Option<Uint256>, ViewError> {
        self.base.digest(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Rules;
    use protocol::LedgerEntryType;
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;

    /// A base that counts reads and successor walks.
    #[derive(Debug, Default)]
    struct CountingView {
        items: BTreeMap<Uint256, Arc<STLedgerEntry>>,
        reads: AtomicUsize,
        succs: AtomicUsize,
    }

    impl ReadView for CountingView {
        fn open(&self) -> bool {
            false
        }
        fn header(&self) -> LedgerHeader {
            LedgerHeader::default()
        }
        fn fees(&self) -> Fees {
            Fees::default()
        }
        fn rules(&self) -> Rules {
            Rules::default()
        }
        fn exists(&self, k: Keylet) -> Result<bool, ViewError> {
            Ok(self.items.contains_key(&k.key))
        }
        fn succ(&self, key: Uint256, last: Option<Uint256>) -> Result<Option<Uint256>, ViewError> {
            self.succs.fetch_add(1, Ordering::Relaxed);
            Ok(self
                .items
                .range((std::ops::Bound::Excluded(key), std::ops::Bound::Unbounded))
                .next()
                .map(|(k, _)| *k)
                .filter(|next| last.is_none_or(|last| *next < last)))
        }
        fn read(&self, k: Keylet) -> Result<Option<Arc<STLedgerEntry>>, ViewError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(self
                .items
                .get(&k.key)
                .filter(|sle| k.check_ledger_entry(sle.get_type(), *sle.key()))
                .cloned())
        }
        fn sles(&self) -> Result<Vec<Arc<STLedgerEntry>>, ViewError> {
            Ok(self.items.values().cloned().collect())
        }
        fn tx_exists(&self, _key: Uint256) -> Result<bool, ViewError> {
            Ok(false)
        }
        fn tx_read(&self, _key: Uint256) -> Result<Option<ReadViewTx>, ViewError> {
            Ok(None)
        }
        fn txs(&self) -> Result<Vec<ReadViewTx>, ViewError> {
            Ok(vec![])
        }
    }

    fn key(fill: u8) -> Uint256 {
        Uint256::from_array([fill; 32])
    }

    fn base() -> Arc<CountingView> {
        let mut items = BTreeMap::new();
        for fill in [0x10, 0x20, 0x30] {
            items.insert(
                key(fill),
                Arc::new(STLedgerEntry::from_type_and_key(
                    LedgerEntryType::Offer,
                    key(fill),
                )),
            );
        }
        Arc::new(CountingView {
            items,
            ..CountingView::default()
        })
    }

    fn offer(k: Uint256) -> Keylet {
        Keylet::new(LedgerEntryType::Offer, k)
    }

    #[test]
    fn each_entry_is_read_from_the_base_once() {
        let base = base();
        let view = BuildReadView::new(Arc::clone(&base), 100);
        for _ in 0..5 {
            assert!(view.read(offer(key(0x10))).unwrap().is_some());
            assert!(view.read(offer(key(0x99))).unwrap().is_none());
            assert_eq!(view.succ(key(0x10), None).unwrap(), Some(key(0x20)));
        }
        assert_eq!(base.reads.load(Ordering::Relaxed), 2);
        assert_eq!(base.succs.load(Ordering::Relaxed), 1);
    }

    /// A cached entry still answers a read of another type with nothing.
    #[test]
    fn a_cached_entry_is_checked_against_the_keylet_type() {
        let view = BuildReadView::new(base(), 100);
        assert!(view.read(offer(key(0x10))).unwrap().is_some());
        let account = Keylet::new(LedgerEntryType::AccountRoot, key(0x10));
        assert!(view.read(account).unwrap().is_none());
        assert!(
            view.exists(account).unwrap(),
            "exists does not check the type"
        );
    }

    #[test]
    fn succ_applies_last_to_the_cached_successor() {
        let base = base();
        let view = BuildReadView::new(Arc::clone(&base), 100);
        assert_eq!(view.succ(key(0x10), None).unwrap(), Some(key(0x20)));
        assert_eq!(view.succ(key(0x10), Some(key(0x20))).unwrap(), None);
        assert_eq!(
            view.succ(key(0x10), Some(key(0x21))).unwrap(),
            Some(key(0x20))
        );
        assert_eq!(view.succ(key(0x30), None).unwrap(), None);
        assert_eq!(base.succs.load(Ordering::Relaxed), 2);
    }

    /// A full cache keeps its keys and reads others from the base each time;
    /// a limit of 0 caches nothing.
    #[test]
    fn the_cache_stops_growing_at_its_limit() {
        let base = base();
        let view = BuildReadView::new(Arc::clone(&base), 1);
        for _ in 0..3 {
            view.read(offer(key(0x10))).unwrap();
            view.read(offer(key(0x20))).unwrap();
        }
        assert_eq!(view.cached_counts().0, 1);
        assert_eq!(base.reads.load(Ordering::Relaxed), 1 + 3);

        let base = self::base();
        let off = BuildReadView::new(Arc::clone(&base), 0);
        for _ in 0..3 {
            assert!(off.read(offer(key(0x10))).unwrap().is_some());
        }
        assert_eq!(off.cached_counts(), (0, 0));
        assert_eq!(base.reads.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn exists_uses_a_cached_hit_and_asks_the_base_otherwise() {
        let view = BuildReadView::new(base(), 100);
        assert!(!view.exists(offer(key(0x99))).unwrap());
        assert!(view.exists(offer(key(0x20))).unwrap());
        view.read(offer(key(0x20))).unwrap();
        assert!(view.exists(offer(key(0x20))).unwrap());
    }

    #[test]
    fn the_configured_limit_defaults_to_250000() {
        assert_eq!(DEFAULT_MAX_ENTRIES, 250_000);
        assert_eq!(MAX_MAX_ENTRIES, 10_000_000);
    }
}
