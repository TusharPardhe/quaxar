use basics::base_uint::Uint256;
use basics::tagged_cache::ManualClock;
use ledger::{FetchPackCache, sweep_ledger_master_like};
use std::sync::Arc;
use time::Duration;

fn sha512_half(data: &[u8]) -> Uint256 {
    use sha2::{Digest, Sha512};

    let digest = Sha512::digest(data);
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest[..32]);
    Uint256::from_array(bytes)
}

#[test]
fn fetch_pack_cache_returns_matching_blob_and_erases_entry() {
    let clock = ManualClock::new(0);
    let cache = FetchPackCache::new(8, Duration::seconds(60), clock);
    let blob = vec![1u8, 2, 3, 4];
    let hash = sha512_half(&blob);

    cache.add_fetch_pack(hash, blob.clone());

    assert_eq!(cache.get_cache_size(), 1);
    assert_eq!(cache.get_fetch_pack(hash), Some(blob));
    assert_eq!(cache.get_cache_size(), 0);
    assert_eq!(cache.get_fetch_pack(hash), None);
}

// Hardening beyond rippled 3.5.0: data that does not hash to the hash it is
// offered under is never cached (rippled stores it and drops it only in
// getFetchPack).
#[test]
fn fetch_pack_cache_refuses_data_under_the_wrong_hash() {
    let clock = ManualClock::new(0);
    let cache = FetchPackCache::new(8, Duration::seconds(60), clock);
    let blob = vec![9u8, 8, 7, 6];

    assert!(!cache.add_fetch_pack(Uint256::from_array([0x55; 32]), blob));

    assert_eq!(cache.get_cache_size(), 0);
    assert_eq!(cache.get_cache_bytes(), 0);
    assert_eq!(cache.get_fetch_pack(Uint256::from_array([0x55; 32])), None);
}

// A peer cannot fill the shared byte budget with junk: mismatched nodes are
// refused before any bytes are reserved, so a real node still fits after a
// full budget's worth of junk.
#[test]
fn junk_under_claimed_hashes_cannot_fill_the_fetch_pack_budget() {
    use ledger::fetch_pack::{FETCH_PACK_CACHE_BYTES, FETCH_PACK_MAX_NODE_BYTES};

    let cache = FetchPackCache::new(1024, Duration::seconds(60), ManualClock::new(0));
    for n in 0..(FETCH_PACK_CACHE_BYTES / FETCH_PACK_MAX_NODE_BYTES) {
        let junk = vec![n as u8; FETCH_PACK_MAX_NODE_BYTES];
        assert!(!cache.add_fetch_pack(Uint256::from_array([n as u8; 32]), junk));
    }
    assert_eq!(cache.get_cache_bytes(), 0);
    assert_eq!(cache.get_cache_size(), 0);

    let node = vec![7u8; FETCH_PACK_MAX_NODE_BYTES];
    let hash = sha512_half(&node);
    assert!(cache.add_fetch_pack(hash, node.clone()));
    assert_eq!(cache.get_fetch_pack(hash), Some(node));
}

#[test]
fn ledger_master_sweep_calls_history_and_fetch_pack() {
    let history_clock = Arc::new(ManualClock::new(0));
    let history = ledger::LedgerHistory::new(8, Duration::seconds(1), history_clock.clone());

    let fetch_pack_clock = Arc::new(ManualClock::new(0));
    let fetch_pack = FetchPackCache::new(8, Duration::seconds(1), fetch_pack_clock.clone());
    let blob = vec![4u8, 3, 2, 1];
    let hash = sha512_half(&blob);
    fetch_pack.add_fetch_pack(hash, blob);

    assert_eq!(fetch_pack.get_cache_size(), 1);
    history_clock.advance_seconds(5);
    fetch_pack_clock.advance_seconds(5);
    sweep_ledger_master_like(&history, &fetch_pack);
    assert_eq!(fetch_pack.get_cache_size(), 0);
}

// rippled 3.5.0 5fdfbc988e: a node over kFetchPackMaxNodeBytes is not cached,
// the cache holds at most kFetchPackCacheBytes, and a node's bytes leave the
// count when the cache drops it.
#[test]
fn fetch_pack_cache_bounds_node_and_total_bytes() {
    use ledger::fetch_pack::{FETCH_PACK_CACHE_BYTES, FETCH_PACK_MAX_NODE_BYTES};

    let cache = FetchPackCache::new(1024, Duration::seconds(60), ManualClock::new(0));
    let too_large = vec![1u8; FETCH_PACK_MAX_NODE_BYTES + 1];
    cache.add_fetch_pack(sha512_half(&too_large), too_large);
    assert_eq!(cache.get_cache_size(), 0);
    assert_eq!(cache.get_cache_bytes(), 0);

    let mut hashes = Vec::new();
    for n in 0..(FETCH_PACK_CACHE_BYTES / FETCH_PACK_MAX_NODE_BYTES) {
        let mut node = vec![0u8; FETCH_PACK_MAX_NODE_BYTES];
        node[0] = n as u8;
        let hash = sha512_half(&node);
        cache.add_fetch_pack(hash, node);
        hashes.push(hash);
    }
    assert_eq!(cache.get_cache_bytes(), FETCH_PACK_CACHE_BYTES);

    // Full: one more byte is not cached.
    let extra = vec![9u8; 1];
    cache.add_fetch_pack(sha512_half(&extra), extra.clone());
    assert_eq!(cache.get_fetch_pack(sha512_half(&extra)), None);

    // A copy of a cached node is not counted again.
    let mut copy = vec![0u8; FETCH_PACK_MAX_NODE_BYTES];
    copy[0] = 0;
    cache.add_fetch_pack(hashes[0], copy);
    assert_eq!(cache.get_cache_bytes(), FETCH_PACK_CACHE_BYTES);

    assert!(cache.get_fetch_pack(hashes[0]).is_some());
    assert_eq!(
        cache.get_cache_bytes(),
        FETCH_PACK_CACHE_BYTES - FETCH_PACK_MAX_NODE_BYTES
    );
    cache.add_fetch_pack(sha512_half(&extra), extra.clone());
    assert_eq!(cache.get_fetch_pack(sha512_half(&extra)), Some(extra));
}

// --- Reproduction of the rippled 3.5.0 bug this hardening prevents ---
//
// `FetchPackPreFix` models rippled 3.5.0 `LedgerMaster::addFetchPack` /
// `getFetchPack` exactly (src/xrpld/app/ledger/detail/LedgerMaster.cpp
// ~2065-2130): the data is stored under the hash the peer names, the hash is
// checked only in `getFetchPack`, and the 64 MiB budget is reserved before
// the (absent) check. It shows why a peer this node asked can fill the shared
// budget with junk. quaxar's `FetchPackCache` (above) checks the hash first,
// so the same junk is refused.
struct FetchPackPreFix {
    held: usize,
    entries: std::collections::HashMap<Uint256, Vec<u8>>,
}

impl FetchPackPreFix {
    const MAX_NODE_BYTES: usize = 2 * 1024 * 1024;
    const CACHE_BYTES: usize = 64 * 1024 * 1024;

    fn new() -> Self {
        Self { held: 0, entries: std::collections::HashMap::new() }
    }

    // rippled addFetchPack: no hash check, reserve against the budget, store.
    fn add_fetch_pack(&mut self, hash: Uint256, data: Vec<u8>) -> bool {
        if data.len() > Self::MAX_NODE_BYTES {
            return false;
        }
        if self.entries.contains_key(&hash) {
            return true;
        }
        if self.held + data.len() > Self::CACHE_BYTES {
            return false; // "cache full"
        }
        self.held += data.len();
        self.entries.insert(hash, data);
        true
    }

    // rippled getFetchPack: the hash is checked here, and a mismatch is dropped.
    fn get_fetch_pack(&mut self, hash: Uint256) -> Option<Vec<u8>> {
        let data = self.entries.remove(&hash)?;
        self.held -= data.len();
        if sha512_half(&data) == hash {
            Some(data)
        } else {
            None
        }
    }

    fn held_bytes(&self) -> usize {
        self.held
    }
}

// Confirms the rippled 3.5.0 bug: a peer this node asked can fill the whole
// 64 MiB budget with junk under made-up hashes, at which point a real node is
// refused with "cache full". The junk can never be served, since getFetchPack
// checks the hash, so the budget is wasted until the junk ages out (~45 s).
#[test]
fn rippled_pre_fix_fetch_pack_budget_is_filled_by_junk() {
    let mut cache = FetchPackPreFix::new();

    // One 64 MiB fetch-pack reply: 32 objects of 2 MiB each, junk under
    // arbitrary hashes.
    let n_junk = FetchPackPreFix::CACHE_BYTES / FetchPackPreFix::MAX_NODE_BYTES;
    for n in 0..n_junk {
        let junk = vec![n as u8; FetchPackPreFix::MAX_NODE_BYTES];
        assert!(
            cache.add_fetch_pack(Uint256::from_array([n as u8; 32]), junk),
            "rippled caches junk under the claimed hash without checking it"
        );
    }
    // The budget is now full of unretrievable junk.
    assert_eq!(cache.held_bytes(), FetchPackPreFix::CACHE_BYTES);

    // A real node from an honest peer no longer fits.
    let real = vec![0xAAu8; FetchPackPreFix::MAX_NODE_BYTES];
    let real_hash = sha512_half(&real);
    assert!(
        !cache.add_fetch_pack(real_hash, real),
        "the honest node is refused: cache full of junk"
    );
    assert_eq!(cache.get_fetch_pack(real_hash), None);

    // And the junk itself can never be served: getFetchPack checks the hash.
    assert_eq!(cache.get_fetch_pack(Uint256::from_array([0u8; 32])), None);

    // quaxar's hardened cache refuses the same junk up front, so the real node
    // fits straight away.
    let fixed = FetchPackCache::new(1024, Duration::seconds(60), ManualClock::new(0));
    for n in 0..n_junk {
        let junk = vec![n as u8; FetchPackPreFix::MAX_NODE_BYTES];
        assert!(!fixed.add_fetch_pack(Uint256::from_array([n as u8; 32]), junk));
    }
    assert_eq!(fixed.get_cache_bytes(), 0);
    let real = vec![0xAAu8; FetchPackPreFix::MAX_NODE_BYTES];
    let real_hash = sha512_half(&real);
    assert!(fixed.add_fetch_pack(real_hash, real.clone()));
    assert_eq!(fixed.get_fetch_pack(real_hash), Some(real));
}
