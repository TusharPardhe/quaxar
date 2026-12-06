//! Narrow fetch-pack and node-store seams for ledger sync filters.
//!
//! The reference `AccountStateSF` and `TransactionStateSF` classes sit at the edge
//! between `SHAMapSyncFilter`, a fetch-pack source, and NodeStore writes. This
//! file keeps that adapter boundary explicit without forcing the wider
//! application `NodeStore::Database` graph into Rust yet.

use basics::base_uint::Uint256;
use basics::blob::Blob;
use basics::hardened_hash::HardenedHashBuilder;
use basics::tagged_cache::{CacheClock, MonotonicClock, TaggedCache};
use protocol::sha512_half;
use shamap::storage::{NodeObjectType, NodeStoreSink, StoredNode};
use std::hash::BuildHasher;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use time::Duration;

/// The most state map nodes `makeFetchPack` adds for one ledger
/// (`LedgerMaster::kFetchPackStateNodes`).
pub const FETCH_PACK_STATE_NODES: usize = 16_384;

/// The most transaction map nodes `makeFetchPack` adds for one ledger
/// (`LedgerMaster::kFetchPackTxNodes`).
pub const FETCH_PACK_TX_NODES: usize = 512;

/// `makeFetchPack` stops adding ledgers once a pack holds this many objects
/// (`LedgerMaster::kFetchPackTargetObjects`).
pub const FETCH_PACK_TARGET_OBJECTS: usize = 512;

/// The most objects a fetch pack built by `makeFetchPack` can hold
/// (`LedgerMaster::kFetchPackMaxObjects`). A fetch pack holding more is
/// rejected.
pub const FETCH_PACK_MAX_OBJECTS: usize =
    (FETCH_PACK_TARGET_OBJECTS - 1) + 1 + FETCH_PACK_STATE_NODES + FETCH_PACK_TX_NODES;

/// The largest node the fetch-pack cache holds (`LedgerMaster::kFetchPackMaxNodeBytes`).
pub const FETCH_PACK_MAX_NODE_BYTES: usize = 2 * 1024 * 1024;

/// The most node data the fetch-pack cache holds, shared by fetch packs and
/// replies to by-hash queries (`LedgerMaster::kFetchPackCacheBytes`).
pub const FETCH_PACK_CACHE_BYTES: usize = 64 * 1024 * 1024;

const _: () = assert!(FETCH_PACK_MAX_NODE_BYTES <= FETCH_PACK_CACHE_BYTES);

/// Whether fetch-pack or by-hash reply data hashes to the hash it is stored
/// under. `getFetchPack` returns only such data, so data that fails this can
/// never be used.
pub fn fetch_pack_data_matches(hash: Uint256, data: &[u8]) -> bool {
    sha512_half(data) == hash
}

/// One cached node. Its bytes leave the cache's count however the cache
/// drops it, as the deleter rippled 3.5.0 installs does (5fdfbc988e).
#[derive(Debug)]
pub struct FetchPackNode {
    data: Blob,
    held: Arc<AtomicUsize>,
}

impl Drop for FetchPackNode {
    fn drop(&mut self) {
        self.held.fetch_sub(self.data.len(), Ordering::AcqRel);
    }
}

#[derive(Debug)]
pub struct FetchPackCache<C = MonotonicClock, S = HardenedHashBuilder> {
    cache: TaggedCache<Uint256, FetchPackNode, C, S>,
    held: Arc<AtomicUsize>,
}

impl<C> FetchPackCache<C, HardenedHashBuilder>
where
    C: CacheClock,
{
    pub fn new(size: usize, age: Duration, clock: C) -> Self {
        Self::with_hasher(size, age, clock, HardenedHashBuilder::default())
    }
}

impl<C, S> FetchPackCache<C, S>
where
    C: CacheClock,
    S: BuildHasher + Clone,
{
    pub fn with_hasher(size: usize, age: Duration, clock: C, hasher: S) -> Self {
        Self {
            cache: TaggedCache::with_hasher("FetchPack", size, age, clock, hasher),
            held: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Caches one node. A node larger than `FETCH_PACK_MAX_NODE_BYTES`, one
    /// whose data does not hash to `hash`, or one that would take the cache
    /// past `FETCH_PACK_CACHE_BYTES`, is not cached, and a node already cached
    /// is kept rather than copied again. Returns whether the node is cached.
    ///
    /// The hash check is a hardening beyond rippled 3.5.0, whose
    /// `LedgerMaster::addFetchPack` stores data under the peer-claimed hash
    /// and checks it only in `getFetchPack`. There a peer this node asked
    /// could fill the shared 64 MiB budget with junk that can never be
    /// retrieved, and so stall by-hash recovery until the junk ages out of
    /// the cache. Checking first never changes which data `getFetchPack`
    /// returns, so it has no consensus effect.
    pub fn add_fetch_pack(&self, hash: Uint256, data: Blob) -> bool {
        let bytes = data.len();
        if bytes > FETCH_PACK_MAX_NODE_BYTES {
            tracing::debug!(target: "ledger", %hash, bytes, "addFetchPack: node too large to cache");
            return false;
        }
        if !fetch_pack_data_matches(hash, &data) {
            tracing::debug!(target: "ledger", %hash, bytes,
                "addFetchPack: node data does not match its hash, not cached");
            return false;
        }
        if self.cache.touch_if_exists(&hash) {
            return true;
        }
        // Reserve atomically, so nodes added at once cannot take the cache past
        // its budget.
        let reserved = self
            .held
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                (held + bytes <= FETCH_PACK_CACHE_BYTES).then_some(held + bytes)
            });
        if reserved.is_err() {
            tracing::debug!(target: "ledger", %hash, bytes, "addFetchPack: cache full, node not cached");
            return false;
        }
        self.cache.insert(
            hash,
            FetchPackNode {
                data,
                held: Arc::clone(&self.held),
            },
        );
        true
    }

    pub fn get_fetch_pack(&self, hash: Uint256) -> Option<Blob> {
        let data = self.cache.fetch(&hash).map(|node| node.data.clone())?;
        self.cache.del(&hash, false);
        if sha512_half(&data) == hash {
            return Some(data);
        }
        tracing::debug!(target: "ledger", %hash, "getFetchPack: cached node does not match its hash");
        None
    }

    pub fn sweep(&self)
    where
        S: Send,
    {
        self.cache.sweep();
    }

    pub fn get_cache_size(&self) -> usize {
        self.cache.get_cache_size()
    }

    /// Bytes of node data currently held (`LedgerMaster::getFetchPackCacheBytes`).
    pub fn get_cache_bytes(&self) -> usize {
        self.held.load(Ordering::Acquire)
    }
}

impl<C, S> FetchPackContainer for FetchPackCache<C, S>
where
    C: CacheClock,
    S: BuildHasher + Clone,
{
    fn get_fetch_pack(&mut self, hash: Uint256) -> Option<Blob> {
        FetchPackCache::get_fetch_pack(self, hash)
    }
}

impl<C, S> FetchPackStore for FetchPackCache<C, S>
where
    C: CacheClock,
    S: BuildHasher + Clone,
{
    fn add_fetch_pack(&mut self, hash: Uint256, data: Blob) {
        let _ = FetchPackCache::add_fetch_pack(self, hash, data);
    }
}

pub trait FetchPackContainer {
    fn get_fetch_pack(&mut self, hash: Uint256) -> Option<Blob>;
}

pub trait FetchPackStore {
    fn add_fetch_pack(&mut self, hash: Uint256, data: Blob);
}

impl<T> FetchPackContainer for &mut T
where
    T: FetchPackContainer + ?Sized,
{
    fn get_fetch_pack(&mut self, hash: Uint256) -> Option<Blob> {
        (**self).get_fetch_pack(hash)
    }
}

impl<T> FetchPackStore for &mut T
where
    T: FetchPackStore + ?Sized,
{
    fn add_fetch_pack(&mut self, hash: Uint256, data: Blob) {
        (**self).add_fetch_pack(hash, data);
    }
}

pub trait LedgerSyncFilterStore {
    fn store_shamap_node(
        &mut self,
        object_type: NodeObjectType,
        data: Blob,
        hash: Uint256,
        ledger_seq: u32,
    );

    /// Check if this hash should be stored. Returns false for duplicates.
    /// Called before serialization to avoid wasted work.
    fn should_store_hash(&mut self, hash: Uint256) -> bool {
        let _ = hash;
        true
    }

    /// Fetch node data from local persistent storage (reference getNode fallback).
    /// Used to avoid re-requesting nodes that already exist in the store.
    fn fetch_node_data(&self, hash: Uint256) -> Option<Blob> {
        let _ = hash;
        None
    }
}

impl<T> LedgerSyncFilterStore for T
where
    T: NodeStoreSink,
{
    fn store_shamap_node(
        &mut self,
        object_type: NodeObjectType,
        data: Blob,
        hash: Uint256,
        ledger_seq: u32,
    ) {
        self.store(StoredNode::new(object_type, data, hash, ledger_seq));
    }
}
