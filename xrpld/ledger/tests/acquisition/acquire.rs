use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use basics::base_uint::Uint256;
use ledger::{
    Fees, InboundLedgerReason, Ledger, LedgerConfig, LedgerDeltaAcquire, LedgerReplayTask,
    LedgerReplayTaskParameter, REPLAY_SUB_TASK_FALLBACK_TIMEOUT, REPLAY_SUB_TASK_TIMEOUT,
    REPLAY_TASK_TIMEOUT, SkipListAcquire, TransactionAcquire,
};
use overlay::{Peer, PeerImp, PeerSet, ProtocolPayload, SimplePeerSet};
use protocol::{FeatureSet, PublicKey};
use shamap::{node_id::SHAMapNodeId, sync::SHAMapAddNode};

fn test_peer(id: u32) -> Arc<PeerImp> {
    PeerImp::new(
        id,
        SocketAddr::from(([127, 0, 0, 1], 5100 + id as u16)),
        PublicKey::from_bytes([0x02; 33]),
        format!("peer-{id}"),
    )
}

fn config() -> LedgerConfig {
    LedgerConfig::new(
        Fees {
            base: 10,
            reserve: 20,
            increment: 30,
        },
        FeatureSet::new([]),
    )
}

#[test]
fn transaction_acquire_requests_root_candidate() {
    let hash = Uint256::from_array([0xAA; 32]);
    let peer = test_peer(1);
    peer.record_tx_set(hash);
    let peer_dyn: Arc<dyn Peer> = peer.clone();

    let peer_set: Arc<dyn PeerSet> = Arc::new(SimplePeerSet::new(vec![peer_dyn]));
    let mut acquire = TransactionAcquire::new(hash, peer_set);
    acquire.init(1);

    let queued = peer.queued_messages();
    assert_eq!(queued.len(), 1);

    match &queued[0].protocol().payload {
        ProtocolPayload::GetLedger(message) => {
            assert_eq!(message.itype, 3);
            assert_eq!(message.ledger_hash.as_deref(), Some(hash.data().as_slice()));
            assert_eq!(message.node_i_ds.len(), 1);
            assert_eq!(message.query_depth, Some(3));
        }
        other => panic!("expected TMGetLedger request, got {other:?}"),
    }
}

#[test]
fn transaction_acquire_ignores_bad_root_node() {
    let hash = Uint256::from_array([0xAB; 32]);
    let peer_set: Arc<dyn PeerSet> = Arc::new(SimplePeerSet::new(Vec::new()));
    let mut acquire = TransactionAcquire::new(hash, peer_set);

    let result = acquire.take_nodes(&[(SHAMapNodeId::default(), vec![0xDE, 0xAD])], None, true);

    // rippled 3.5.0 e6137b4f8d: a bad root makes the reply invalid.
    assert_eq!(result, SHAMapAddNode::invalid());
    assert!(!acquire.has_root());
    assert!(!acquire.is_failed());
}

fn tx_set_root() -> (Uint256, Vec<u8>) {
    use shamap::{item::SHAMapItem, mutation::MutableTree, tree_node::SHAMapNodeType};
    let mut tree = MutableTree::new(1);
    for n in 0..3u8 {
        tree.add_item(
            SHAMapNodeType::TransactionNm,
            SHAMapItem::new(Uint256::from_array([n; 32]), vec![n; 24]),
        )
        .expect("tx leaf should insert");
    }
    tree.unshare();
    let root = tree.root();
    (
        *root.get_hash().as_uint256(),
        root.serialize_for_wire().expect("root wire form"),
    )
}

fn root_requests(peer: &PeerImp) -> usize {
    peer.queued_messages()
        .iter()
        .filter(|message| matches!(&message.protocol().payload, ProtocolPayload::GetLedger(m) if m.itype == 3))
        .count()
}

// rippled 3.5.0 ee216bc48a: the first peers asked are those that announced
// the set; a tick without progress also asks peers that did not.
#[test]
fn transaction_acquire_asks_unannounced_peers_after_a_tick_without_progress() {
    let hash = Uint256::from_array([0xA1; 32]);
    let announcer = test_peer(1);
    announcer.record_tx_set(hash);
    let silent = test_peer(2);
    let peers: Vec<Arc<dyn Peer>> = vec![announcer.clone(), silent.clone()];
    let peer_set: Arc<dyn PeerSet> = Arc::new(SimplePeerSet::new(peers));
    let mut acquire = TransactionAcquire::new(hash, peer_set);

    acquire.init(2);
    assert_eq!(root_requests(&announcer), 1);
    assert_eq!(root_requests(&silent), 0);

    acquire.invoke_on_timer();
    assert_eq!(root_requests(&silent), 1);
}

// rippled 552bf4e0c0: a tick with no peer in the set asks as many as init did.
#[test]
fn transaction_acquire_tick_with_no_peers_asks_the_start_count() {
    let hash = Uint256::from_array([0xA2; 32]);
    let peers: Vec<Arc<dyn Peer>> = (1..=3).map(|id| test_peer(id) as Arc<dyn Peer>).collect();
    let peer_set: Arc<dyn PeerSet> = Arc::new(SimplePeerSet::new(peers));
    let mut acquire = TransactionAcquire::new(hash, Arc::clone(&peer_set));
    // No peer announced the set, so init adds none.
    acquire.init(2);
    assert_eq!(peer_set.peer_count(), 0);
    acquire.invoke_on_timer();
    assert_eq!(peer_set.peer_count(), 2);
}

// rippled 552bf4e0c0: a root request goes to the peer just added, not again
// to every peer already in the set.
#[test]
fn transaction_acquire_sends_each_added_peer_one_root_request() {
    let hash = Uint256::from_array([0xA3; 32]);
    let first = test_peer(1);
    let second = test_peer(2);
    first.record_tx_set(hash);
    second.record_tx_set(hash);
    let peers: Vec<Arc<dyn Peer>> = vec![first.clone(), second.clone()];
    let mut acquire = TransactionAcquire::new(hash, Arc::new(SimplePeerSet::new(peers)));
    acquire.init(2);
    assert_eq!(root_requests(&first), 1);
    assert_eq!(root_requests(&second), 1);
}

// rippled 552bf4e0c0, e6137b4f8d: nodes already held are not progress, so a
// reply repeating the root is a duplicate and the timer counts a timeout.
#[test]
fn transaction_acquire_duplicate_root_is_not_progress() {
    let (hash, root) = tx_set_root();
    let peer_set: Arc<dyn PeerSet> = Arc::new(SimplePeerSet::new(Vec::new()));
    let mut acquire = TransactionAcquire::new(hash, peer_set);

    let first = acquire.take_nodes(&[(SHAMapNodeId::default(), root.clone())], None, true);
    assert_eq!(first, SHAMapAddNode::useful());
    acquire.invoke_on_timer();
    assert_eq!(acquire.timeouts(), 0);

    let again = acquire.take_nodes(&[(SHAMapNodeId::default(), root)], None, true);
    assert_eq!(again, SHAMapAddNode::duplicate());
    acquire.invoke_on_timer();
    assert_eq!(acquire.timeouts(), 1);
}

// rippled 485a5d689f: data for a set that is complete or has failed is not
// parsed.
#[test]
fn transaction_acquire_does_not_parse_data_for_a_failed_set() {
    use overlay::message::wire::TmLedgerNode;
    let hash = Uint256::from_array([0xA4; 32]);
    let mut acquire = TransactionAcquire::new(hash, Arc::new(SimplePeerSet::new(Vec::new())));
    let packet = overlay::TmLedgerData {
        ledger_hash: hash.data().to_vec(),
        ledger_seq: 0,
        r#type: 3,
        nodes: vec![TmLedgerNode {
            nodedata: vec![1, 2, 3],
            nodeid: None,
            reference: None,
        }],
        request_cookie: None,
        error: None,
    };
    assert_eq!(
        acquire.take_ledger_data(&packet, None, false),
        ledger::TransactionAcquireDataResult::MissingNodeId
    );
    for _ in 0..=ledger::TX_ACQUIRE_MAX_TIMEOUTS + 1 {
        acquire.invoke_on_timer();
    }
    assert!(acquire.is_failed());
    assert!(!acquire.wants_nodes());
    assert_eq!(
        acquire.take_ledger_data(&packet, None, false),
        ledger::TransactionAcquireDataResult::Applied(SHAMapAddNode::default())
    );
    acquire.still_need();
    assert!(acquire.wants_nodes());
}

#[test]
fn skip_list_acquire_prefers_local_ledger_skip_list() {
    let genesis = Ledger::create_genesis(false, &config(), []).expect("genesis should build");
    let mut next = Ledger::from_previous(&genesis, 10);
    next.update_skip_list().expect("skip list should update");
    let next = Arc::new(next);

    let mut acquire = SkipListAcquire::new(
        *next.header().hash.as_uint256(),
        Arc::new(SimplePeerSet::new(Vec::new())),
    );

    acquire.init(
        1,
        &mut |hash| {
            if hash == *next.header().hash.as_uint256() {
                Some(Arc::clone(&next))
            } else {
                None
            }
        },
        &mut |_, _, _| panic!("local ledger path should not fall back"),
    );

    let data = acquire.get_data().expect("skip list should be available");
    assert!(acquire.is_complete());
    assert_eq!(data.ledger_seq, next.header().seq);
    assert_eq!(data.skip_list, vec![*genesis.header().hash.as_uint256()]);
}

#[test]
fn delta_acquire_builds_replay_and_surfaces_reasons() {
    let cfg = config();
    let parent = Arc::new(Ledger::create_genesis(false, &cfg, []).expect("genesis should build"));
    let replay = Arc::new(Ledger::from_previous(&parent, 10));
    let hash = *replay.header().hash.as_uint256();

    let mut delta = LedgerDeltaAcquire::new(
        hash,
        replay.header().seq,
        Arc::new(SimplePeerSet::new(Vec::new())),
    );
    delta.add_data_reason(InboundLedgerReason::Generic);
    delta.process_data(replay.header(), BTreeMap::new(), &cfg);

    let built = delta
        .try_build(&parent, &mut |replay_data| {
            Ok::<Arc<Ledger>, ()>(Arc::clone(replay_data.replay()))
        })
        .expect("replay builder should succeed")
        .expect("verified replay should build immediately");

    assert_eq!(built.header().hash, replay.header().hash);
    assert_eq!(
        delta.drain_ready_reasons(),
        vec![InboundLedgerReason::Generic]
    );
}

#[test]
fn replay_acquires_ignore_featureless_peers() {
    let ledger_hash = Uint256::from_array([0xCC; 32]);
    let ledger_seq = 11;
    let peer = test_peer(3);
    peer.record_ledger(ledger_hash, 0);
    peer.record_ledger(ledger_hash, ledger_seq);
    let peer_dyn: Arc<dyn Peer> = peer.clone();
    let peer_set: Arc<dyn PeerSet> = Arc::new(SimplePeerSet::new(vec![peer_dyn]));

    let mut skip_acquire = SkipListAcquire::new(ledger_hash, Arc::clone(&peer_set));
    let mut lookup_ledger = |_| None;
    let mut fallback_calls = 0usize;
    {
        let mut fallback = |_, _, _| fallback_calls += 1;
        skip_acquire.init(1, &mut lookup_ledger, &mut fallback);
        skip_acquire.invoke_on_timer(&mut lookup_ledger, &mut fallback);
    }

    assert_eq!(fallback_calls, 0);
    assert!(!skip_acquire.is_fallback());
    assert!(peer.queued_messages().is_empty());

    let mut delta_acquire = LedgerDeltaAcquire::new(ledger_hash, ledger_seq, Arc::clone(&peer_set));
    {
        let mut fallback = |_, _, _| fallback_calls += 1;
        delta_acquire.init(1, &mut lookup_ledger, &mut fallback);
        delta_acquire.invoke_on_timer(&mut lookup_ledger, &mut fallback);
    }

    assert_eq!(fallback_calls, 0);
    assert!(!delta_acquire.is_complete());
    assert!(!delta_acquire.is_failed());
    assert!(peer.queued_messages().is_empty());
}

#[test]
fn replay_acquires_use_rippled_timer_cadence_and_fallback() {
    let ledger_hash = Uint256::from_array([0xCD; 32]);
    let ledger_seq = 12;
    let first = test_peer(30);
    let second = test_peer(31);
    for peer in [&first, &second] {
        peer.record_ledger(ledger_hash, 0);
        peer.record_ledger(ledger_hash, ledger_seq);
    }
    let peer_set: Arc<dyn PeerSet> = Arc::new(SimplePeerSet::new(vec![
        first.clone() as Arc<dyn Peer>,
        second.clone() as Arc<dyn Peer>,
    ]));
    let mut lookup_ledger = |_| None;

    let mut skip = SkipListAcquire::new(ledger_hash, Arc::clone(&peer_set));
    assert_eq!(skip.timer_interval(), REPLAY_SUB_TASK_TIMEOUT);
    let mut fallback_calls = 0;
    skip.init(2, &mut lookup_ledger, &mut |_, _, _| fallback_calls += 1);
    assert!(skip.is_fallback());
    assert_eq!(skip.timer_interval(), REPLAY_SUB_TASK_FALLBACK_TIMEOUT);
    assert_eq!(fallback_calls, 1);

    let delta_peer_set: Arc<dyn PeerSet> = Arc::new(SimplePeerSet::new(vec![
        first.clone() as Arc<dyn Peer>,
        second.clone() as Arc<dyn Peer>,
    ]));
    let mut delta = LedgerDeltaAcquire::new(ledger_hash, ledger_seq, delta_peer_set);
    assert_eq!(delta.timer_interval(), REPLAY_SUB_TASK_TIMEOUT);
    delta.init(2, &mut lookup_ledger, &mut |_, _, _| fallback_calls += 1);
    assert!(delta.is_fallback());
    assert_eq!(delta.timer_interval(), REPLAY_SUB_TASK_FALLBACK_TIMEOUT);
    assert_eq!(fallback_calls, 2);

    let task_skip = Arc::new(std::sync::Mutex::new(SkipListAcquire::new(
        ledger_hash,
        peer_set,
    )));
    let task = LedgerReplayTask::new(
        LedgerReplayTaskParameter::new(InboundLedgerReason::Generic, ledger_hash, 1),
        task_skip,
    );
    assert_eq!(task.timer_interval(), REPLAY_TASK_TIMEOUT);
}

#[test]
fn transaction_and_replay_acquires_stop_shutdown() {
    let hash = Uint256::from_array([0xBB; 32]);
    let peer = test_peer(2);
    let peer_dyn: Arc<dyn Peer> = peer.clone();
    let peer_set: Arc<dyn PeerSet> = Arc::new(SimplePeerSet::new(vec![peer_dyn]));

    let mut tx_acquire = TransactionAcquire::new(hash, Arc::clone(&peer_set));
    tx_acquire.stop();
    tx_acquire.init(1);
    assert!(tx_acquire.is_stopped());
    assert!(tx_acquire.is_done());
    assert!(peer.queued_messages().is_empty());

    let mut skip_acquire = SkipListAcquire::new(hash, Arc::clone(&peer_set));
    skip_acquire.stop();
    skip_acquire.init(
        1,
        &mut |_| panic!("stopped skip-list acquire should not consult local ledger"),
        &mut |_, _, _| panic!("stopped skip-list acquire should not fall back"),
    );
    assert!(skip_acquire.is_stopped());
    assert!(skip_acquire.is_done());

    let cfg = config();
    let parent = Arc::new(Ledger::create_genesis(false, &cfg, []).expect("genesis should build"));
    let replay = Arc::new(Ledger::from_previous(&parent, 10));
    let mut delta = LedgerDeltaAcquire::new(
        *replay.header().hash.as_uint256(),
        replay.header().seq,
        Arc::new(SimplePeerSet::new(Vec::new())),
    );
    delta.stop();
    delta.add_data_reason(InboundLedgerReason::Generic);
    delta.process_data(replay.header(), BTreeMap::new(), &cfg);
    assert!(delta.is_stopped());
    assert!(delta.is_done());
    assert!(
        delta
            .try_build(&parent, &mut |replay_data| Ok::<Arc<Ledger>, ()>(
                Arc::clone(replay_data.replay())
            ))
            .expect("stopped delta build should not fail")
            .is_none()
    );
}
