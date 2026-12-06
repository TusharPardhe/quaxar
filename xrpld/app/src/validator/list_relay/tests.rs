use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use basics::base_uint::Uint256;
use overlay::{Peer, ProtocolFeature, ProtocolPayload};
use protocol::{JsonValue, PublicKey};
use resource::Charge;
use xrpl_core::{HashRouter, HashRouterSetup};

use super::{
    PeerListIntake, broadcast_blobs, build_v1_message, build_v2_messages, disposition_charge,
    intake_collection, intake_v1,
};
use crate::validator::validator_list::{
    ListDisposition, MAX_MANIFEST_BASE64_BYTES, ValidatorBlobInfo, ValidatorListBroadcastBlob,
    ValidatorListCollectionForBroadcast,
};

struct TestPeer {
    id: u32,
    protocol_minor: u16,
    sequences: Mutex<HashMap<PublicKey, usize>>,
    sent: Mutex<Vec<ProtocolPayload>>,
}

impl TestPeer {
    fn new(id: u32, protocol_minor: u16) -> Arc<Self> {
        Arc::new(Self {
            id,
            protocol_minor,
            sequences: Mutex::new(HashMap::new()),
            sent: Mutex::new(Vec::new()),
        })
    }

    fn sent(&self) -> Vec<ProtocolPayload> {
        self.sent.lock().expect("sent").clone()
    }
}

impl Peer for TestPeer {
    fn send(&self, message: overlay::Message) {
        self.sent
            .lock()
            .expect("sent")
            .push(message.protocol().payload.clone());
    }
    fn remote_address(&self) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51235)
    }
    fn send_tx_queue(&self) {}
    fn add_tx_queue(&self, _hash: Uint256) {}
    fn remove_tx_queue(&self, _hash: Uint256) {}
    fn charge(&self, _fee: Charge, _context: String) {}
    fn id(&self) -> u32 {
        self.id
    }
    fn cluster(&self) -> bool {
        false
    }
    fn is_high_latency(&self) -> bool {
        false
    }
    fn score(&self, _clustered: bool) -> i32 {
        0
    }
    fn node_public(&self) -> PublicKey {
        PublicKey::from_bytes([2; 33])
    }
    fn json(&self) -> JsonValue {
        JsonValue::Null
    }
    // Matches PeerImp: v1 from protocol 2.1, v2 from 2.2.
    fn supports_feature(&self, feature: ProtocolFeature) -> bool {
        match feature {
            ProtocolFeature::ValidatorListPropagation => self.protocol_minor >= 1,
            ProtocolFeature::ValidatorList2Propagation => self.protocol_minor >= 2,
            ProtocolFeature::LedgerReplay => false,
        }
    }
    fn publisher_list_sequence(&self, publisher: PublicKey) -> Option<usize> {
        self.sequences
            .lock()
            .expect("sequences")
            .get(&publisher)
            .copied()
    }
    fn set_publisher_list_sequence(&self, publisher: PublicKey, sequence: usize) {
        self.sequences
            .lock()
            .expect("sequences")
            .insert(publisher, sequence);
    }
    fn fingerprint(&self) -> String {
        String::new()
    }
    fn closed_ledger_hash(&self) -> Uint256 {
        Uint256::zero()
    }
    fn previous_ledger_hash(&self) -> Uint256 {
        Uint256::zero()
    }
    fn has_ledger(&self, _hash: Uint256, _sequence: u32) -> bool {
        false
    }
    fn ledger_range(&self) -> (u32, u32) {
        (0, 0)
    }
    fn has_tx_set(&self, _hash: Uint256) -> bool {
        false
    }
    fn cycle_status(&self) {}
    fn has_range(&self, _min_sequence: u32, _max_sequence: u32) -> bool {
        false
    }
    fn compression_enabled(&self) -> bool {
        false
    }
    fn tx_reduce_relay_enabled(&self) -> bool {
        false
    }
    fn features(&self) -> HashSet<ProtocolFeature> {
        HashSet::new()
    }
}

const PUBLISHER: PublicKey = PublicKey::from_bytes([3; 33]);

fn text_blob(sequence: usize, fill: u8) -> ValidatorListBroadcastBlob {
    ValidatorListBroadcastBlob {
        sequence,
        blob: ValidatorBlobInfo {
            blob: basics::base64::base64_encode(&[fill; 96]),
            signature: basics::str_hex::str_hex([fill; 64]),
            manifest: None,
        },
    }
}

fn collection(blobs: Vec<ValidatorListBroadcastBlob>) -> ValidatorListCollectionForBroadcast {
    ValidatorListCollectionForBroadcast {
        publisher_key: PUBLISHER,
        max_sequence: blobs.iter().map(|blob| blob.sequence).max().unwrap_or(0),
        version: 2,
        manifest: basics::base64::base64_encode(&[0xAB; 40]),
        blobs,
    }
}

fn hash_router() -> HashRouter {
    HashRouter::new(HashRouterSetup::default())
}

#[test]
fn v1_message_carries_the_current_list_as_site_text() {
    let mut lists = collection(vec![text_blob(4, 1), text_blob(5, 2)]);
    let own_manifest = basics::base64::base64_encode(&[0xCD; 40]);
    lists.blobs[0].blob.manifest = Some(own_manifest.clone());
    let message = build_v1_message(&lists).expect("current list");
    let ProtocolPayload::ValidatorList(v1) = &message.message.protocol().payload else {
        panic!("expected TMValidatorList");
    };
    assert_eq!(v1.version, 1);
    assert_eq!(v1.manifest, own_manifest.as_bytes());
    assert_eq!(v1.blob, lists.blobs[0].blob.blob.as_bytes());
    assert_eq!(v1.signature, lists.blobs[0].blob.signature.as_bytes());
}

#[test]
fn v2_messages_carry_site_text_are_filtered_and_split_to_fit() {
    let lists = collection(vec![text_blob(1, 1), text_blob(2, 2), text_blob(3, 3)]);
    let one = collection(vec![lists.blobs[0].clone()]);
    let max_size = build_v2_messages(&one, 0, usize::MAX)
        .pop()
        .expect("single blob")
        .message
        .get_buffer_size();

    let messages = build_v2_messages(&lists, 0, max_size);
    assert_eq!(messages.len(), 3);
    assert!(
        messages
            .iter()
            .all(|message| message.message.get_buffer_size() <= max_size)
    );
    assert_eq!(
        messages
            .iter()
            .map(|message| message.hash)
            .collect::<HashSet<_>>()
            .len(),
        3
    );

    let later = build_v2_messages(&lists, 1, usize::MAX);
    assert_eq!(later.len(), 1);
    let ProtocolPayload::ValidatorListCollection(v2) = &later[0].message.protocol().payload else {
        panic!("expected TMValidatorListCollection");
    };
    assert_eq!(v2.version, 2);
    assert_eq!(v2.manifest, lists.manifest.as_bytes());
    let blobs = v2
        .blobs
        .iter()
        .map(|blob| (blob.blob.clone(), blob.signature.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        blobs,
        lists.blobs[1..]
            .iter()
            .map(|entry| (
                entry.blob.blob.as_bytes().to_vec(),
                entry.blob.signature.as_bytes().to_vec()
            ))
            .collect::<Vec<_>>()
    );
}

#[test]
fn intake_keeps_the_wire_text_and_applies_parse_blobs_rules() {
    let collection_message = overlay::TmValidatorListCollection {
        version: 2,
        manifest: b"bWFuaWZlc3Q=".to_vec(),
        blobs: vec![overlay::message::wire::ValidatorBlobInfo {
            manifest: Some(b"b3du".to_vec()),
            blob: b"YmxvYg==".to_vec(),
            signature: b"ABCDEF".to_vec(),
        }],
    };
    assert_eq!(
        intake_collection(&collection_message),
        PeerListIntake::Ready {
            manifest: "bWFuaWZlc3Q=".to_owned(),
            version: 2,
            blobs: vec![ValidatorBlobInfo {
                blob: "YmxvYg==".to_owned(),
                signature: "ABCDEF".to_owned(),
                manifest: Some("b3du".to_owned()),
            }],
        }
    );

    let v1 = overlay::TmValidatorList {
        manifest: b"bWFuaWZlc3Q=".to_vec(),
        blob: b"YmxvYg==".to_vec(),
        signature: b"ABCDEF".to_vec(),
        version: 1,
    };
    assert_eq!(
        intake_v1(&v1),
        PeerListIntake::Ready {
            manifest: "bWFuaWZlc3Q=".to_owned(),
            version: 1,
            blobs: vec![ValidatorBlobInfo {
                blob: "YmxvYg==".to_owned(),
                signature: "ABCDEF".to_owned(),
                manifest: None,
            }],
        }
    );

    // parseBlobs returns nothing past kMaxSupportedBlobs.
    let too_many = overlay::TmValidatorListCollection {
        blobs: vec![collection_message.blobs[0].clone(); 6],
        ..collection_message.clone()
    };
    assert_eq!(intake_collection(&too_many), PeerListIntake::NoBlobs);
    let none = overlay::TmValidatorListCollection {
        blobs: Vec::new(),
        ..collection_message.clone()
    };
    assert_eq!(intake_collection(&none), PeerListIntake::NoBlobs);
}

// The oversize bound measures the base64 text on the wire, as rippled does:
// a 480-character manifest (the encoding of a 358-byte manifest) passes and
// 481 characters is charged.
#[test]
fn oversize_check_measures_the_base64_text() {
    assert_eq!(MAX_MANIFEST_BASE64_BYTES, 480);
    let largest = basics::base64::base64_encode(&[7; 358]);
    assert_eq!(largest.len(), MAX_MANIFEST_BASE64_BYTES);
    let blob = overlay::message::wire::ValidatorBlobInfo {
        manifest: None,
        blob: b"YmxvYg==".to_vec(),
        signature: b"AB".to_vec(),
    };
    let message =
        |manifest: Vec<u8>, blob_manifest: Option<Vec<u8>>| overlay::TmValidatorListCollection {
            version: 2,
            manifest,
            blobs: vec![overlay::message::wire::ValidatorBlobInfo {
                manifest: blob_manifest,
                ..blob.clone()
            }],
        };
    assert!(matches!(
        intake_collection(&message(largest.clone().into_bytes(), None)),
        PeerListIntake::Ready { .. }
    ));
    assert_eq!(
        intake_collection(&message(vec![b'A'; 481], None)),
        PeerListIntake::OversizedManifest
    );
    assert_eq!(
        intake_collection(&message(
            largest.clone().into_bytes(),
            Some(vec![b'A'; 481])
        )),
        PeerListIntake::OversizedManifest
    );
    let v1 = overlay::TmValidatorList {
        manifest: vec![b'A'; 481],
        blob: b"YmxvYg==".to_vec(),
        signature: b"AB".to_vec(),
        version: 1,
    };
    assert_eq!(intake_v1(&v1), PeerListIntake::OversizedManifest);
}

#[test]
fn dispositions_are_charged_as_peerimp_charges_them() {
    for good in [
        ListDisposition::Accepted,
        ListDisposition::Expired,
        ListDisposition::Pending,
    ] {
        assert!(disposition_charge(good).is_none());
    }
    let charge = |disposition| {
        let (fee, reason) = disposition_charge(disposition).expect("charged");
        (fee.cost(), reason)
    };
    assert_eq!(
        charge(ListDisposition::Invalid),
        (
            resource::FEE_INVALID_SIGNATURE.cost(),
            "invalid list disposition"
        )
    );
    assert_eq!(
        charge(ListDisposition::Untrusted),
        (resource::FEE_USELESS_DATA.cost(), "untrusted")
    );
    assert_eq!(
        charge(ListDisposition::Stale),
        (resource::FEE_INVALID_DATA.cost(), "expired")
    );
    assert_eq!(
        charge(ListDisposition::UnsupportedVersion),
        (resource::FEE_INVALID_DATA.cost(), "version")
    );
    assert_eq!(
        charge(ListDisposition::KnownSequence).0,
        resource::FEE_USELESS_DATA.cost()
    );
}

// rippled broadcastBlobs: one shouldRelay decision covers every peer. A
// 2.2 peer gets only the v2 collection, a 2.1 peer only the v1 current list,
// the source peer nothing, and all of them join the suppression set. Before
// this change the v1 broadcast took the relay slot and the v2 collection
// broadcast for the same hash then sent nothing.
#[test]
fn broadcast_sends_each_peer_the_version_it_negotiated() {
    let router = hash_router();
    let hash = Uint256::from_slice(&[9; 32]).expect("hash");
    let source = TestPeer::new(1, 2);
    let v2_peer = TestPeer::new(2, 2);
    let v1_peer = TestPeer::new(3, 1);
    let no_lists = TestPeer::new(4, 0);
    router.add_suppression_peer(hash, source.id());

    let lists = collection(vec![text_blob(5, 1), text_blob(6, 2)]);
    let peers = vec![
        Arc::clone(&source),
        Arc::clone(&v2_peer),
        Arc::clone(&v1_peer),
        Arc::clone(&no_lists),
    ];
    broadcast_blobs(&peers, &lists, hash, &router);

    assert!(source.sent().is_empty());
    let v2_sent = v2_peer.sent();
    assert_eq!(v2_sent.len(), 1);
    let ProtocolPayload::ValidatorListCollection(v2) = &v2_sent[0] else {
        panic!("2.2 peer must get a collection");
    };
    assert_eq!(v2.blobs.len(), 2);
    assert_eq!(v2_peer.publisher_list_sequence(PUBLISHER), Some(6));

    let v1_sent = v1_peer.sent();
    assert_eq!(v1_sent.len(), 1);
    let ProtocolPayload::ValidatorList(v1) = &v1_sent[0] else {
        panic!("2.1 peer must get a v1 list");
    };
    assert_eq!(v1.blob, lists.blobs[0].blob.blob.as_bytes());
    assert_eq!(v1_peer.publisher_list_sequence(PUBLISHER), Some(5));

    assert!(no_lists.sent().is_empty());
    assert_eq!(no_lists.publisher_list_sequence(PUBLISHER), None);

    // Every considered peer is suppressed, so a refresh inside the relay
    // window sends nothing and the next one skips them all.
    broadcast_blobs(&peers, &lists, hash, &router);
    assert_eq!(v2_peer.sent().len(), 1);
    assert_eq!(v1_peer.sent().len(), 1);
}

#[test]
fn broadcast_skips_peers_that_already_have_the_latest_sequence() {
    let router = hash_router();
    let hash = Uint256::from_slice(&[8; 32]).expect("hash");
    let current = TestPeer::new(1, 2);
    current.set_publisher_list_sequence(PUBLISHER, 6);
    let behind = TestPeer::new(2, 2);
    behind.set_publisher_list_sequence(PUBLISHER, 5);
    let v1_current = TestPeer::new(3, 1);
    v1_current.set_publisher_list_sequence(PUBLISHER, 5);

    let lists = collection(vec![text_blob(5, 1), text_blob(6, 2)]);
    let peers = vec![
        Arc::clone(&current),
        Arc::clone(&behind),
        Arc::clone(&v1_current),
    ];
    broadcast_blobs(&peers, &lists, hash, &router);

    assert!(current.sent().is_empty());
    let sent = behind.sent();
    assert_eq!(sent.len(), 1);
    let ProtocolPayload::ValidatorListCollection(v2) = &sent[0] else {
        panic!("expected a collection");
    };
    // Only the list above the peer's sequence.
    assert_eq!(v2.blobs.len(), 1);
    assert_eq!(v2.blobs[0].blob, lists.blobs[1].blob.blob.as_bytes());
    // A v1 peer already holding the current list gets nothing.
    assert!(v1_current.sent().is_empty());
}
