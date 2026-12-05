//! `TransactionAcquire` owner port above the landed Rust `SyncTree` and
//! overlay peer-set seams.

use basics::base_uint::Uint256;
use basics::sha_map_hash::SHAMapHash;
use overlay::{Candidates, Peer, PeerSet, ProtocolMessage, ProtocolPayload, TmGetLedger};
use shamap::family::NullFullBelowCache;
use shamap::fetch::SHAMapSyncFilter;
use shamap::node_id::{SHAMapNodeId, deserialize_shamap_node_id};
use shamap::sync::{SHAMapAddNode, SHAMapType, SyncTree};
use std::sync::Arc;

const LI_TS_CANDIDATE: i32 = 3;
const QT_INDIRECT: i32 = 0;
const QUERY_DEPTH: u32 = 3;
pub const TX_ACQUIRE_NORM_TIMEOUTS: i32 = 4;
pub const TX_ACQUIRE_MAX_TIMEOUTS: i32 = 20;

pub trait TransactionAcquireFilterFactory: Send + Sync {
    fn build_filter(&self) -> Box<dyn SHAMapSyncFilter>;
}

pub struct TransactionAcquire {
    hash: Uint256,
    map: SyncTree,
    have_root: bool,
    filter_factory: Option<Arc<dyn TransactionAcquireFilterFactory>>,
    peer_set: Arc<dyn PeerSet>,
    complete: bool,
    failed: bool,
    stopping: bool,
    progress: bool,
    timeouts: i32,
    /// How many peers `init` asked for, so a timer tick with none in the set
    /// asks as many again (rippled 552bf4e0c0).
    start_peers: usize,
    /// Data none was asked for made progress, so the next tick asks every
    /// peer (rippled e6137b4f8d).
    ask_on_timer: bool,
    /// A requested reply added nothing, so a tick without progress asks every
    /// peer (rippled e6137b4f8d).
    ask_after_duplicate: bool,
}

impl TransactionAcquire {
    pub fn new(hash: Uint256, peer_set: Arc<dyn PeerSet>) -> Self {
        Self::with_filter_factory(hash, peer_set, None)
    }

    pub fn with_filter_factory(
        hash: Uint256,
        peer_set: Arc<dyn PeerSet>,
        filter_factory: Option<Arc<dyn TransactionAcquireFilterFactory>>,
    ) -> Self {
        let mut map = SyncTree::new_synching_with_type(SHAMapType::Transaction, true, 0);
        map.set_unbacked();
        Self {
            hash,
            map,
            have_root: false,
            filter_factory,
            peer_set,
            complete: false,
            failed: false,
            stopping: false,
            progress: false,
            timeouts: 0,
            start_peers: 1,
            ask_on_timer: false,
            ask_after_duplicate: false,
        }
    }

    pub fn hash(&self) -> Uint256 {
        self.hash
    }

    pub fn map(&self) -> &SyncTree {
        &self.map
    }

    pub fn is_done(&self) -> bool {
        self.complete || self.failed || self.stopping
    }

    pub fn is_complete(&self) -> bool {
        self.complete
    }

    pub fn is_failed(&self) -> bool {
        self.failed
    }

    pub fn is_stopped(&self) -> bool {
        self.stopping
    }

    pub fn has_root(&self) -> bool {
        self.have_root
    }

    pub fn timeouts(&self) -> i32 {
        self.timeouts
    }

    pub fn init(&mut self, start_peers: usize) {
        if self.is_done() {
            return;
        }
        self.start_peers = start_peers;
        self.add_peers(start_peers, Candidates::WithItem);
    }

    /// Asked for again by consensus. A running acquisition keeps the wait it
    /// has; a failed one is revived (rippled e6137b4f8d).
    pub fn still_need(&mut self) {
        if self.stopping {
            return;
        }
        self.timeouts = self.timeouts.min(TX_ACQUIRE_NORM_TIMEOUTS);
        self.failed = false;
    }

    /// Whether `take_nodes` would use nodes for this set now, so data for a
    /// complete or failed set is not parsed (rippled 485a5d689f).
    pub fn wants_nodes(&self) -> bool {
        !self.is_done()
    }

    pub fn stop(&mut self) {
        self.stopping = true;
    }

    pub fn invoke_on_timer(&mut self) {
        if self.is_done() {
            return;
        }

        if !self.progress {
            self.timeouts += 1;
            self.on_timer(false);
        } else {
            self.progress = false;
            self.on_timer(true);
        }
    }

    pub fn take_nodes(
        &mut self,
        data: &[(SHAMapNodeId, Vec<u8>)],
        peer: Option<Arc<dyn Peer>>,
        requested: bool,
    ) -> SHAMapAddNode {
        if self.is_done() {
            return SHAMapAddNode::default();
        }

        if data.is_empty() {
            return SHAMapAddNode::invalid();
        }

        let mut no_filter: Option<&mut dyn SHAMapSyncFilter> = None;
        let full_below = NullFullBelowCache::new(1);
        let mut fetch = |_| None;

        let mut san = SHAMapAddNode::default();
        for (node_id, raw_node) in data {
            if node_id.is_root() {
                if self.have_root {
                    san.inc_duplicate();
                    continue;
                }
                let result =
                    self.map
                        .add_root_node(SHAMapHash::new(self.hash), raw_node, &mut no_filter);
                if !result.is_good() {
                    return SHAMapAddNode::invalid();
                }
                self.have_root = true;
                san += result;
            } else {
                let result = Self::with_built_filter(self.filter_factory.clone(), |filter| {
                    self.map
                        .add_known_node(*node_id, raw_node, filter, &full_below, &mut fetch)
                });
                if !result.is_good() {
                    return SHAMapAddNode::invalid();
                }
                san += result;
            }
        }

        // Nodes already held are not progress. Another peer may have sent them
        // first, so a requested reply has the next tick without progress ask
        // every peer once. Whether the set is now complete is still checked,
        // without asking anyone (rippled 552bf4e0c0, e6137b4f8d).
        if !san.is_useful() {
            if requested {
                self.ask_after_duplicate = true;
            }
            self.trigger(peer, false);
            return SHAMapAddNode::duplicate();
        }

        self.progress = true;
        // Only a peer whose data answers a request is asked for the rest;
        // otherwise the next tick asks every peer.
        self.ask_on_timer = !requested;
        self.trigger(peer, requested);
        SHAMapAddNode::useful()
    }

    pub fn take_ledger_data(
        &mut self,
        packet: &overlay::TmLedgerData,
        peer: Option<Arc<dyn Peer>>,
        requested: bool,
    ) -> TransactionAcquireDataResult {
        // A complete or failed set uses none of the nodes, so they are not
        // parsed (rippled 485a5d689f).
        if !self.wants_nodes() {
            return TransactionAcquireDataResult::Applied(SHAMapAddNode::default());
        }

        let mut data = Vec::with_capacity(packet.nodes.len());

        for node in &packet.nodes {
            let Some(node_id) = node.nodeid.as_ref() else {
                return TransactionAcquireDataResult::MissingNodeId;
            };
            let Some(parsed) = deserialize_shamap_node_id(node_id) else {
                return TransactionAcquireDataResult::InvalidNodeId;
            };
            data.push((parsed, node.nodedata.clone()));
        }

        TransactionAcquireDataResult::Applied(self.take_nodes(&data, peer, requested))
    }

    fn on_timer(&mut self, progress: bool) {
        if self.timeouts > TX_ACQUIRE_MAX_TIMEOUTS {
            self.failed = true;
            return;
        }

        let ask_again = std::mem::take(&mut self.ask_on_timer);
        // A reply that added nothing asks every peer only once a tick passes
        // without progress, so the peer being asked is not hedged against
        // while it delivers.
        let after_duplicate = !progress && std::mem::take(&mut self.ask_after_duplicate);
        if ask_again || after_duplicate || self.timeouts >= TX_ACQUIRE_NORM_TIMEOUTS {
            self.trigger(None, true);
        }

        // A tick without progress also asks peers that did not announce the
        // set: a hub that relays a proposal it does not trust never announces
        // the set, and an announcer may never send it (rippled ee216bc48a).
        let limit = if self.peer_set.peer_count() == 0 {
            self.start_peers
        } else {
            1
        };
        let candidates = if progress {
            Candidates::WithItem
        } else {
            Candidates::Any
        };
        self.add_peers(limit, candidates);
    }

    fn trigger(&mut self, peer: Option<Arc<dyn Peer>>, ask: bool) {
        if self.is_done() {
            return;
        }

        if !self.have_root {
            if !ask {
                return;
            }
            let request = ProtocolMessage::new(ProtocolPayload::GetLedger(TmGetLedger {
                itype: LI_TS_CANDIDATE,
                ltype: None,
                ledger_hash: Some(self.hash.data().to_vec()),
                ledger_seq: None,
                node_i_ds: vec![SHAMapNodeId::default().get_raw_string()],
                request_cookie: None,
                query_type: (self.timeouts != 0).then_some(QT_INDIRECT),
                query_depth: Some(QUERY_DEPTH),
            }));
            // As rippled's `sendRequest`: the peer just added, or every peer
            // in the set when there is none.
            self.send_request(&request, peer);
            return;
        }

        if !self.map.is_valid() {
            self.failed = true;
            return;
        }

        let full_below = NullFullBelowCache::new(1);
        let mut fetch = |_| None;
        let mut next_first_child = || 0;
        // Without asking, only whether any node is missing matters.
        let max = if ask { 256 } else { 1 };
        let missing = Self::with_built_filter(self.filter_factory.clone(), |filter| {
            self.map
                .get_missing_nodes(max, filter, &full_below, &mut fetch, &mut next_first_child)
        });

        if missing.is_empty() {
            if self.map.is_valid() {
                self.complete = true;
            } else {
                self.failed = true;
            }
            return;
        }

        if !ask {
            return;
        }

        let request = ProtocolMessage::new(ProtocolPayload::GetLedger(TmGetLedger {
            itype: LI_TS_CANDIDATE,
            ltype: None,
            ledger_hash: Some(self.hash.data().to_vec()),
            ledger_seq: None,
            node_i_ds: missing
                .into_iter()
                .map(|(node_id, _)| node_id.get_raw_string())
                .collect(),
            request_cookie: None,
            query_type: (self.timeouts != 0).then_some(QT_INDIRECT),
            query_depth: None,
        }));
        self.send_request(&request, peer);
    }

    fn add_peers(&mut self, limit: usize, candidates: Candidates) {
        if self.is_done() {
            return;
        }

        let mut peers = Vec::new();
        self.peer_set.add_peers_from(
            limit,
            candidates,
            &mut |peer| peer.has_tx_set(self.hash),
            &mut |peer| peers.push(Arc::clone(peer)),
        );

        for peer in peers {
            self.trigger(Some(peer), true);
        }
    }

    fn send_request(&self, request: &ProtocolMessage, peer: Option<Arc<dyn Peer>>) {
        if self.is_done() {
            return;
        }

        if let Some(peer) = peer {
            self.peer_set.send_request(request, Some(&peer));
            return;
        }

        // Broadcast to all peers via the PeerSet's None path.
        self.peer_set.send_request(request, None);
    }

    fn with_built_filter<T>(
        filter_factory: Option<Arc<dyn TransactionAcquireFilterFactory>>,
        apply: impl FnOnce(&mut Option<&mut dyn SHAMapSyncFilter>) -> T,
    ) -> T {
        let mut owned_filter = filter_factory.map(|factory| factory.build_filter());
        let mut filter: Option<&mut dyn SHAMapSyncFilter> = match owned_filter.as_mut() {
            Some(filter) => Some(filter.as_mut()),
            None => None,
        };
        apply(&mut filter)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransactionAcquireDataResult {
    MissingNodeId,
    InvalidNodeId,
    Applied(SHAMapAddNode),
}
