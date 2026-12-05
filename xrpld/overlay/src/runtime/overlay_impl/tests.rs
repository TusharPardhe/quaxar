use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Once;
use std::sync::RwLock;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use basics::base_uint::Uint256;
use http::{HeaderMap, Request, Response};
use protocol::{
    AccountID, JsonValue, KeyType, PublicKey, STAmount, STTx, STValidation, SecretKey,
    VF_FULL_VALIDATION, calc_node_id, derive_public_key, get_field_by_symbol,
};
use resource::{Charge, Disposition};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::timeout;

use super::{
    ManifestAdmission, OverlayAcceptor, OverlayHandoff, OverlayImpl, OverlayInboundRouter,
    PEERFINDER_LIVE_CACHE_TTL, PEERFINDER_MAX_ACCEPTED_ENDPOINTS, PEERFINDER_MAX_HOPS,
    PEERFINDER_REDIRECT_ENDPOINT_COUNT, PeerReservation, PeerReservationSource,
    MIN_VALIDATION_BYTES, PeerReservationTable, RelayKind, ValidationSourceAdmission,
    is_valid_peer_endpoint, read_http_request,
    validated_ledger_is_recent_for_peer_tracking,
};
use crate::message::{
    Message, ProtocolMessage, ProtocolPayload, TmEndpoints, TmGetLedger, TmGetObjectByHash,
    TmHaveTransactionSet, TmHaveTransactions, TmLedgerData, TmManifests, TmPing,
    TmProofPathRequest, TmProofPathResponse, TmProposeSet, TmReplayDeltaRequest,
    TmReplayDeltaResponse, TmSquelch, TmStatusChange, TmTransaction, TmTransactions, TmValidation,
    TmValidatorList, TmValidatorListCollection, decode_protocol_message, wire,
};
use crate::overlay::Overlay;
use crate::overlay::{Handoff, Setup};
use crate::peer::{Peer, ProtocolFeature};
use crate::peer_imp::{PeerImp, Tracking};
use crate::router::MessageRouter;
use crate::session::PeerSessionStarter;
use crate::slot::{Clock, MAX_TX_QUEUE_SIZE, ManualClock, SlotState};
use crate::traffic_count::TrafficCategory;
use crate::{Cluster, ConnectAttemptError, ConnectAttemptResult};

#[derive(Debug)]
struct NoVerify;

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::ED25519,
        ]
    }
}

struct TestHandoff;

impl OverlayHandoff for TestHandoff {
    fn on_handoff(&self, _request: &Request<()>, _remote_address: SocketAddr) -> Handoff {
        Handoff::Accepted
    }
}

#[derive(Default)]
struct ExternalReservationSource {
    reservations: RwLock<BTreeMap<PublicKey, String>>,
}

impl ExternalReservationSource {
    fn insert(&self, node_public: PublicKey, description: &str) {
        self.reservations
            .write()
            .expect("external reservation source lock")
            .insert(node_public, description.to_owned());
    }

    fn erase(&self, node_public: PublicKey) {
        self.reservations
            .write()
            .expect("external reservation source lock")
            .remove(&node_public);
    }
}

impl PeerReservationSource for ExternalReservationSource {
    fn contains(&self, node_public: PublicKey) -> bool {
        self.reservations
            .read()
            .expect("external reservation source lock")
            .contains_key(&node_public)
    }
}

fn validator(seed: u8) -> PublicKey {
    let secret = SecretKey::from_bytes([seed; 32]);
    derive_public_key(KeyType::Secp256k1, &secret).expect("validator key")
}

fn install_test_crypto_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

fn peer(id: u32, seed: u8) -> Arc<PeerImp> {
    PeerImp::new(
        id,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51235 + id as u16),
        validator(seed),
        format!("peer-{id}"),
    )
}

fn inbound_peer(id: u32, seed: u8) -> Arc<PeerImp> {
    PeerImp::new_with_inbound(
        id,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51235 + id as u16),
        true,
        validator(seed),
        format!("inbound-peer-{id}"),
    )
}

fn directional_default_setup() -> Setup {
    Setup {
        peer_limit: 21,
        want_incoming: true,
        ..test_setup()
    }
}

#[test]
fn all_peer_tracking_uses_each_peer_advertised_ledger() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let tracked = peer(305, 205);
    tracked.record_ledger(Uint256::from_u64(500), 500);
    tracked.set_ledger_range(500, 500);
    assert!(overlay.activate(Arc::clone(&tracked)));

    overlay.check_tracking(100);

    assert_eq!(tracked.tracking(), Tracking::Diverged);
}

#[test]
fn default_rippled_budget_inbound_exhaustion_does_not_block_outbound() {
    let overlay =
        OverlayImpl::new(directional_default_setup(), Arc::new(TestHandoff)).expect("overlay");
    assert_eq!(
        overlay.peer_limits(),
        crate::overlay::PeerLimits {
            max_peers: 21,
            inbound_max: 11,
            outbound_max: 10,
        }
    );

    let inbound = (0..11)
        .map(|index| inbound_peer(100 + index, 100 + index as u8))
        .collect::<Vec<_>>();
    for peer in &inbound {
        assert!(overlay.activate(Arc::clone(peer)));
    }
    assert!(!overlay.activate(inbound_peer(111, 111)));
    assert_eq!(overlay.active_inbound_peers_count(), 11);
    assert_eq!(overlay.active_outbound_peers_count(), 0);

    // `Counts::canActivate` compares only outActive/outMax for an outbound
    // slot, so an exhausted inbound budget cannot block this peer.
    assert!(overlay.activate(peer(200, 200)));
    assert_eq!(overlay.active_outbound_peers_count(), 1);

    // Deactivation removes the direction-specific slot and immediately frees
    // one inbound admission, matching Counts::remove(Active).
    overlay.on_peer_deactivate(inbound[0].id());
    assert_eq!(overlay.active_inbound_peers_count(), 10);
    assert!(overlay.activate(inbound_peer(112, 112)));
    assert_eq!(overlay.active_inbound_peers_count(), 11);
}

#[test]
fn default_rippled_budget_outbound_exhaustion_does_not_block_inbound() {
    let overlay =
        OverlayImpl::new(directional_default_setup(), Arc::new(TestHandoff)).expect("overlay");
    assert_eq!(overlay.peer_limits().outbound_max, 10);
    assert_eq!(overlay.peer_limits().inbound_max, 11);

    for index in 0..10 {
        assert!(overlay.activate(peer(220 + index, 120 + index as u8)));
    }
    assert!(!overlay.activate(peer(230, 130)));
    assert_eq!(overlay.active_outbound_peers_count(), 10);
    assert_eq!(overlay.active_inbound_peers_count(), 0);

    // `Counts::canActivate` compares only inActive/inMax for an inbound slot.
    assert!(overlay.activate(inbound_peer(240, 140)));
    assert_eq!(overlay.active_inbound_peers_count(), 1);
}

/// Drop an overlay safely from within an async test context.
/// Tokio panics if a runtime is dropped inside another runtime,
/// so we move the drop to a dedicated std thread.
fn drop_overlay_safely(overlay: Arc<OverlayImpl>) {
    std::thread::spawn(move || drop(overlay))
        .join()
        .expect("overlay drop thread");
}

fn test_setup() -> Setup {
    install_test_crypto_provider();

    Setup {
        client_config: Some(Arc::new(
            rustls::ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoVerify))
                .with_no_client_auth(),
        )),
        tx_reduce_relay_min_peers: 1,
        tx_relay_percentage: 0,
        verify_endpoints: false,
        vp_reduce_relay_max_selected_peers: 3,
        reduce_relay_wait: Duration::from_secs(0),
        ..Default::default()
    }
}

fn account(hex: &str) -> AccountID {
    AccountID::from_hex(hex).expect("account hex")
}

fn payment_tx(sequence: u32) -> STTx {
    let source = account("1111111111111111111111111111111111111111");
    let destination = account("2222222222222222222222222222222222222222");

    STTx::new(protocol::TxType::PAYMENT, |tx| {
        tx.set_account_id(get_field_by_symbol("sfAccount"), source);
        tx.set_account_id(get_field_by_symbol("sfDestination"), destination);
        tx.set_field_amount(
            get_field_by_symbol("sfAmount"),
            STAmount::new_native(1_000_000, false),
        );
        tx.set_field_amount(
            get_field_by_symbol("sfFee"),
            STAmount::new_native(10, false),
        );
        tx.set_field_u32(get_field_by_symbol("sfSequence"), sequence);
    })
}

fn tx_message(sequence: u32) -> TmTransaction {
    let tx = payment_tx(sequence);
    TmTransaction {
        raw_transaction: tx.get_serializer().data().to_vec(),
        status: 1,
        receive_timestamp: None,
        deferred: None,
    }
}

fn validation_message(seed: u8, sign_time: u32, ledger_fill: u8) -> TmValidation {
    let secret = SecretKey::from_bytes([seed; 32]);
    let public = derive_public_key(KeyType::Secp256k1, &secret).expect("validation public");
    let node_id = calc_node_id(&public);
    let validation = STValidation::new_signed(sign_time, &public, node_id, &secret, |validation| {
        validation.set_field_h256(
            get_field_by_symbol("sfLedgerHash"),
            Uint256::from_array([ledger_fill; 32]),
        );
        validation.set_field_h256(
            get_field_by_symbol("sfConsensusHash"),
            Uint256::from_array([ledger_fill.wrapping_add(1); 32]),
        );
        validation.set_field_u32(get_field_by_symbol("sfLedgerSequence"), 55);
        validation.set_flag(VF_FULL_VALIDATION);
    })
    .expect("validation");

    #[allow(deprecated)]
    TmValidation {
        validation: validation.get_serialized(),
        checked_signature: None,
        hops: None,
    }
}

#[test]
fn reservation_table_replaces_and_lists_in_key_order() {
    let table = PeerReservationTable::default();
    let alpha = validator(1);
    let beta = validator(2);

    assert!(
        table
            .insert_or_assign(PeerReservation {
                node_public: beta,
                description: "beta".to_owned(),
            })
            .is_none()
    );
    assert!(
        table
            .insert_or_assign(PeerReservation {
                node_public: alpha,
                description: "alpha".to_owned(),
            })
            .is_none()
    );
    let previous = table
        .insert_or_assign(PeerReservation {
            node_public: alpha,
            description: "alpha-2".to_owned(),
        })
        .expect("previous reservation");
    assert_eq!(previous.description, "alpha");
    assert_eq!(table.list().len(), 2);
    assert!(table.contains(beta));
    assert_eq!(table.erase(beta).expect("removed").description, "beta");
}

#[test]
fn proposal_relay_updates_slot_and_sends_squelch_control() {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(Duration::from_secs(0)));
    let overlay = OverlayImpl::with_clock(test_setup(), Arc::new(TestHandoff), clock.clone())
        .expect("overlay");

    let a = peer(1, 11);
    let b = peer(2, 12);
    let c = peer(3, 13);
    let d = peer(4, 14);
    overlay.activate(a.clone());
    overlay.activate(b.clone());
    overlay.activate(c.clone());
    overlay.activate(d.clone());

    let validator = validator(99);
    let proposal = TmProposeSet {
        propose_seq: 1,
        current_tx_hash: vec![1; 32],
        node_pub_key: validator.as_bytes().to_vec(),
        close_time: 2,
        signature: vec![3; 64],
        previousledger: vec![4; 32],
        added_transactions: Vec::new(),
        removed_transactions: Vec::new(),
        ..Default::default()
    };

    let sources = [&a, &b, &c, &d];
    for uid in 1..=88 {
        let source = sources[(uid as usize - 1) % sources.len()];
        assert!(overlay.register_relay_source(
            RelayKind::Proposal,
            Uint256::from_u64(uid),
            source.id(),
        ));
        overlay.relay_proposal(proposal.clone(), Uint256::from_u64(uid), validator);
    }

    assert_eq!(overlay.slot_state(validator), Some(SlotState::Selected));
    let squelch_messages = [&a, &b, &c, &d]
        .into_iter()
        .flat_map(|peer| peer.queued_messages())
        .filter(|message| matches!(message.protocol().payload, ProtocolPayload::Squelch(_)))
        .count();
    assert!(squelch_messages > 0);
}

#[test]
fn recent_duplicate_ingress_updates_source_peer_slot() {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(Duration::from_secs(0)));
    let overlay =
        OverlayImpl::with_clock(test_setup(), Arc::new(TestHandoff), clock).expect("overlay");
    let first = peer(1, 11);
    let duplicate = peer(2, 12);
    overlay.activate(first.clone());
    overlay.activate(duplicate.clone());

    let validator = validator(99);
    let uid = Uint256::from_u64(99);
    let proposal = TmProposeSet {
        propose_seq: 1,
        current_tx_hash: vec![1; 32],
        node_pub_key: validator.as_bytes().to_vec(),
        close_time: 2,
        signature: vec![3; 64],
        previousledger: vec![4; 32],
        ..Default::default()
    };

    assert!(overlay.register_relay_source(RelayKind::Proposal, uid, first.id()));
    overlay.relay_proposal(proposal, uid, validator);
    assert!(!overlay.register_relay_source(RelayKind::Proposal, uid, duplicate.id()));
    overlay.update_slot_for_recent_duplicate(
        RelayKind::Proposal,
        uid,
        validator,
        duplicate.id(),
        crate::message::ProtocolMessageType::MtProposeLedger,
    );

    assert!(overlay.slot_peers(validator).contains_key(&duplicate.id()));
}

#[test]
fn local_validation_suppression_deduplicates_echo_without_marking_relayed() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let source = peer(1, 31);
    let recipient = peer(2, 32);
    overlay.activate(source.clone());
    overlay.activate(recipient.clone());

    let uid = Uint256::from_u64(101);
    let signer = validator(100);
    overlay.suppress_validation(uid);
    assert!(!overlay.admit_validation_source(uid, signer, source.id()));

    // A suppression-only entry has no relay timestamp: the local broadcast
    // stays independent, while a later echo remains excluded as its source.
    let relayed = overlay.relay_validation(TmValidation::default(), uid, signer);
    assert_eq!(relayed, BTreeSet::from([source.id()]));
    assert!(source.queued_messages().is_empty());
    assert_eq!(recipient.queued_messages().len(), 1);
}

#[test]
fn rippled_hardening_queue_only_relay_targets_negotiated_peers() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let disabled = peer(1, 21);
    let enabled = peer(2, 22);
    disabled.set_tx_reduce_relay_enabled(false);
    enabled.set_tx_reduce_relay_enabled(true);
    overlay.activate(Arc::clone(&disabled));
    overlay.activate(Arc::clone(&enabled));

    // rippled 7e82b0660f: a queue-only relay emits TMHaveTransactions later,
    // so only a peer that negotiated tx-reduce-relay may receive the hash.
    overlay.relay_transaction(Uint256::from_u64(89), None, &BTreeSet::new());
    overlay.send_tx_queue();

    assert!(disabled.queued_messages().is_empty());
    assert_eq!(enabled.queued_messages().len(), 1);
}

#[test]
fn tx_reduce_relay_selects_enabled_peers_and_queues_the_rest() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");

    let disabled = peer(1, 21);
    let enabled_a = peer(2, 22);
    let enabled_b = peer(3, 23);
    disabled.set_tx_reduce_relay_enabled(false);
    enabled_a.set_tx_reduce_relay_enabled(true);
    enabled_b.set_tx_reduce_relay_enabled(true);
    overlay.activate(disabled.clone());
    overlay.activate(enabled_a.clone());
    overlay.activate(enabled_b.clone());

    overlay.relay_transaction(
        Uint256::from_u64(88),
        Some(crate::TmTransaction {
            raw_transaction: vec![1, 2, 3],
            status: 1,
            receive_timestamp: None,
            deferred: None,
        }),
        &BTreeSet::new(),
    );

    assert_eq!(disabled.queued_messages().len(), 1);
    assert_eq!(enabled_a.queued_messages().len(), 1);
    assert!(enabled_b.queued_messages().is_empty());
    overlay.send_tx_queue();
    assert!(!enabled_b.queued_messages().is_empty());
    let JsonValue::Object(metrics) = overlay.tx_metrics() else {
        panic!("tx metrics json");
    };
    assert!(metrics.contains_key("txr_selected_cnt"));
}

#[test]
fn activate_applies_cluster_and_reservation_membership() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let reserved = peer(10, 41);
    let clustered = peer(11, 42);

    overlay.reservations().insert_or_assign(PeerReservation {
        node_public: reserved.node_public(),
        description: "reserved".to_owned(),
    });
    assert!(
        overlay
            .cluster()
            .update(clustered.node_public(), "clustered", 0, SystemTime::now(),)
    );

    overlay.activate(Arc::clone(&reserved));
    overlay.activate(Arc::clone(&clustered));

    assert!(reserved.reserved());
    assert!(!reserved.cluster());
    assert!(clustered.cluster());
    assert!(!clustered.reserved());
}

#[test]
fn activate_can_use_external_peer_reservation_source_and_refresh_membership() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let reserved = peer(20, 51);
    let external = Arc::new(ExternalReservationSource::default());

    external.insert(reserved.node_public(), "wallet-backed");
    overlay.set_peer_reservation_source(external.clone());
    overlay.activate(Arc::clone(&reserved));

    assert!(overlay.reservations().list().is_empty());
    assert!(reserved.reserved());

    external.erase(reserved.node_public());
    overlay.refresh_membership_state();
    assert!(!reserved.reserved());

    external.insert(reserved.node_public(), "wallet-backed-again");
    overlay.refresh_membership_state();
    assert!(reserved.reserved());
}

#[test]
fn activate_can_use_external_cluster_source_and_refresh_membership() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let clustered = peer(21, 52);
    let external = Arc::new(Cluster::new());

    overlay.set_cluster_source(Arc::clone(&external));
    overlay.activate(Arc::clone(&clustered));
    assert!(!clustered.cluster());

    assert!(external.update(
        clustered.node_public(),
        "wallet-cluster",
        0,
        SystemTime::now(),
    ));
    overlay.refresh_membership_state();
    assert!(clustered.cluster());
    assert_eq!(
        overlay.cluster().member(clustered.node_public()),
        Some("wallet-cluster".to_owned())
    );
}

#[test]
fn activate_enforces_peer_limit_for_unreserved_peers_only() {
    let overlay = OverlayImpl::new(
        Setup {
            ip_limit: 99,
            peer_limit: 1,
            peer_limit_in: Some(0),
            peer_limit_out: Some(1),
            ..test_setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    let first = peer(22, 53);
    let second = peer(23, 54);
    let reserved = peer(24, 55);
    let clustered = peer(25, 56);

    assert!(overlay.activate(Arc::clone(&first)));
    assert!(!overlay.activate(Arc::clone(&second)));

    overlay.reservations().insert_or_assign(PeerReservation {
        node_public: reserved.node_public(),
        description: "reserved".to_owned(),
    });
    assert!(
        overlay
            .cluster()
            .update(clustered.node_public(), "clustered", 0, SystemTime::now(),)
    );

    assert!(overlay.activate(Arc::clone(&reserved)));
    assert!(overlay.activate(Arc::clone(&clustered)));
    // rippled e302e4eeed: maxPeers is inPeers + outPeers when explicit
    // directional limits are set (0 + 1 here).
    assert_eq!(overlay.limit(), 1);
    assert_eq!(overlay.size(), 3);
    assert!(reserved.reserved());
    assert!(clustered.cluster());
    assert!(overlay.find_peer_by_short_id(second.id()).is_none());
}

#[test]
fn active_outbound_peer_count_excludes_inbound_fixed_and_reserved_peers() {
    let overlay = OverlayImpl::new(
        Setup {
            fixed_peer_ips: HashSet::from([IpAddr::V4(Ipv4Addr::new(127, 0, 0, 99))]),
            ..test_setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    let outbound = peer(29, 60);
    let inbound = PeerImp::new_with_inbound(
        30,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51265),
        true,
        validator(61),
        "peer-30",
    );
    let fixed = PeerImp::new(
        31,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 99)), 51266),
        validator(62),
        "peer-31",
    );
    let reserved = peer(32, 63);

    overlay.reservations().insert_or_assign(PeerReservation {
        node_public: reserved.node_public(),
        description: "reserved".to_owned(),
    });

    assert!(overlay.activate(Arc::clone(&outbound)));
    assert!(overlay.activate(Arc::clone(&inbound)));
    assert!(overlay.activate(Arc::clone(&fixed)));
    assert!(overlay.activate(Arc::clone(&reserved)));
    assert!(fixed.fixed());
    assert!(reserved.reserved());
    assert_eq!(overlay.size(), 4);
    assert_eq!(overlay.active_outbound_peers_count(), 1);
}

#[test]
fn activate_enforces_peer_limit_for_fixed_peers_slots() {
    let overlay = OverlayImpl::new(
        Setup {
            peer_limit: 1,
            peer_limit_in: Some(0),
            peer_limit_out: Some(1),
            fixed_peer_ips: HashSet::from([IpAddr::V4(Ipv4Addr::new(127, 0, 0, 99))]),
            ..test_setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    let counted = peer(33, 64);
    let fixed = PeerImp::new(
        34,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 99)), 51267),
        validator(65),
        "peer-34",
    );

    assert!(overlay.activate(Arc::clone(&counted)));
    assert!(overlay.activate(Arc::clone(&fixed)));
    assert!(fixed.fixed());
    // rippled e302e4eeed: maxPeers is inPeers + outPeers when explicit
    // directional limits are set (0 + 1 here).
    assert_eq!(overlay.limit(), 1);
    assert_eq!(overlay.size(), 2);
    assert_eq!(overlay.active_outbound_peers_count(), 1);
}

#[test]
fn inbound_blacklisted_resource_consumer_is_rejected_before_peer_slot_and_released() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 51235);

    let blacklisted = overlay.resource_manager.new_inbound_endpoint(address);
    assert_eq!(
        blacklisted.charge(Charge::new(800_001, "blacklist test")),
        Disposition::Drop
    );
    assert!(blacklisted.disconnect_with_manager_journal());
    drop(blacklisted);

    assert!(
        overlay.reserve_inbound(address).is_none(),
        "a dropped Resource consumer must reject before peer admission"
    );
    assert!(
        overlay
            .inbound_reservations
            .lock()
            .expect("inbound reservation lock")
            .by_ip
            .is_empty(),
        "the rejected reservation must not retain an inbound IP slot"
    );
    assert!(
        overlay.resource_manager.on_write()["inbound"]
            .as_array()
            .expect("inbound resource list")
            .is_empty(),
        "the temporary dropped consumer must be released"
    );
}

#[test]
fn inbound_reservation_counts_pending_peer_admissions_and_transfers_on_activation() {
    let overlay = OverlayImpl::new(
        Setup {
            ip_limit: 1,
            ..test_setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 51235);

    let reservation = overlay.reserve_inbound(address).expect("first reservation");
    assert!(
        overlay.reserve_inbound(address).is_none(),
        "a pending peer handoff must consume its inbound IP slot"
    );
    drop(reservation);
    let reservation = overlay
        .reserve_inbound(address)
        .expect("released reservation");

    let active = PeerImp::new_with_inbound(91, address, true, validator(91), "inbound-91");
    assert!(overlay.activate_with_inbound_reservation(Arc::clone(&active), reservation));
    assert!(
        overlay.reserve_inbound(address).is_none(),
        "activation retains the reservation as the active peer's IP resource"
    );
    overlay.on_peer_deactivate(active.id());
    assert!(overlay.reserve_inbound(address).is_some());
}

#[test]
fn inbound_ip_limit_is_applied_only_to_public_remote_addresses() {
    let overlay = OverlayImpl::new(
        Setup {
            ip_limit: 1,
            ..test_setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    let private_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51235);

    let first = overlay
        .reserve_inbound(private_address)
        .expect("first private reservation");
    let second = overlay
        .reserve_inbound(private_address)
        .expect("second private reservation");
    assert!(
        overlay
            .inbound_reservations
            .lock()
            .expect("inbound reservation lock")
            .by_ip
            .is_empty(),
        "private addresses must not consume PeerFinder ip_limit slots"
    );
    drop(first);
    drop(second);
}

#[test]
fn connect_as_peer_token_matches_rippled_comma_list_semantics() {
    let peer = Request::builder()
        .header("Connect-As", "client, PeEr")
        .body(())
        .expect("peer request");
    let non_peer = Request::builder()
        .header("Connect-As", "client, public")
        .body(())
        .expect("non-peer request");

    assert!(super::request_connects_as_peer(&peer));
    assert!(!super::request_connects_as_peer(&non_peer));
}

#[test]
fn rippled_hardening_rejects_oversized_get_ledger_node_list_before_routing() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let peer = peer(99, 99);
    let mut router = OverlayInboundRouter {
        overlay: &overlay,
        peer: &peer,
        ledger_data_deferred: false,
    };
    let message = TmGetLedger {
        itype: 1,
        ltype: Some(2),
        node_i_ds: vec![Vec::new(); crate::HARD_MAX_REPLY_NODES + 1],
        ..Default::default()
    };

    // rippled 6099940c2c: the count gate precedes node-ID parsing and the
    // NodeStore-serving inbound route, even if entries themselves are invalid.
    let _ = router.on_get_ledger(&message);

    assert!(overlay.queued_inbound_snapshot().get_ledgers.is_empty());
    let charges = peer.charges();
    assert_eq!(charges.len(), 1);
    assert_eq!(charges[0].0, *resource::FEE_INVALID_DATA);
    assert_eq!(charges[0].1, "get_ledger too many node ids");
}

// rippled 3.5.0 b8dedb8aae: a ledger base request names no nodes. One that
// does is charged as invalid data and not routed, unless it was relayed.
#[test]
fn ledger_base_request_listing_node_ids_is_refused_unless_relayed() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let peer = peer(101, 101);
    let mut router = OverlayInboundRouter {
        overlay: &overlay,
        peer: &peer,
        ledger_data_deferred: false,
    };
    let root_id = vec![0u8; 33];
    let direct = TmGetLedger {
        itype: 0,
        ltype: Some(2),
        node_i_ds: vec![root_id.clone()],
        ..Default::default()
    };
    let _ = router.on_get_ledger(&direct);
    assert!(overlay.queued_inbound_snapshot().get_ledgers.is_empty());
    let charges = peer.charges();
    assert_eq!(charges.len(), 1);
    assert_eq!(charges[0].0, *resource::FEE_INVALID_DATA);
    assert_eq!(
        charges[0].1,
        "get_ledger Ledger base request lists node IDs"
    );

    let relayed = TmGetLedger {
        request_cookie: Some(7),
        ..direct
    };
    let _ = router.on_get_ledger(&relayed);
    assert_eq!(overlay.queued_inbound_snapshot().get_ledgers.len(), 1);
    assert_eq!(peer.charges().len(), 1);
}

// rippled 3.5.0 76e2ddd917: a transaction hash announced more than once is
// requested once.
#[test]
fn have_transactions_repeats_are_requested_once() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let peer = peer(102, 102);
    peer.set_tx_reduce_relay_enabled(true);
    let mut router = OverlayInboundRouter {
        overlay: &overlay,
        peer: &peer,
        ledger_data_deferred: false,
    };
    let first = Uint256::from_u64(1);
    let second = Uint256::from_u64(2);
    let message = crate::message::TmHaveTransactions {
        hashes: vec![
            first.data().to_vec(),
            second.data().to_vec(),
            first.data().to_vec(),
        ],
    };
    let _ = router.on_have_transactions(&message);
    let snapshot = overlay.queued_inbound_snapshot();
    assert_eq!(snapshot.have_transactions[0].hashes, vec![first, second]);
    assert_eq!(snapshot.have_transactions[0].message.hashes.len(), 2);
    assert!(peer.charges().is_empty());
}

#[test]
fn rippled_hardening_rejects_oversized_transactions_and_charges_invalid_entries() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let peer = peer(100, 100);
    peer.set_tx_reduce_relay_enabled(true);
    let mut router = OverlayInboundRouter {
        overlay: &overlay,
        peer: &peer,
        ledger_data_deferred: false,
    };

    // rippled 9aebb5ebea: reject the whole oversized list before expanding it.
    let oversized = TmTransactions {
        transactions: vec![TmTransaction::default(); MAX_TX_QUEUE_SIZE + 1],
    };
    let _ = router.on_transactions(&oversized);
    assert!(overlay.queued_inbound_snapshot().transactions.is_empty());
    let charges = peer.charges();
    assert_eq!(charges.len(), 1);
    assert_eq!(charges[0].0, *resource::FEE_MALFORMED_REQUEST);
    assert_eq!(charges[0].1, "Transaction list too large");

    // An in-limit member that cannot deserialize still costs invalid-data fee.
    let _ = router.on_transactions(&TmTransactions {
        transactions: vec![TmTransaction {
            raw_transaction: vec![0xFF],
            ..Default::default()
        }],
    });
    assert!(overlay.queued_inbound_snapshot().transactions.is_empty());
    let charges = peer.charges();
    assert_eq!(charges.len(), 2);
    assert_eq!(charges[1].0, *resource::FEE_INVALID_DATA);
    assert_eq!(charges[1].1, "tx invalid");
}

#[test]
fn transaction_get_objects_query_precedes_generic_ledger_hash_validation() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let peer = peer(97, 97);
    peer.set_tx_reduce_relay_enabled(true);
    let mut router = OverlayInboundRouter {
        overlay: &overlay,
        peer: &peer,
        ledger_data_deferred: false,
    };
    let request = TmGetObjectByHash {
        r#type: wire::tm_get_object_by_hash::ObjectType::OtTransactions as i32,
        query: true,
        // Transaction queries are dispatched before generic ledger-hash
        // validation in rippled, so this irrelevant malformed selector must
        // not prevent queueing the request.
        ledger_hash: Some(vec![0; 31]),
        fat: None,
        objects: Vec::new(),
    };

    let _ = router.on_get_objects(&request);

    assert_eq!(overlay.queued_inbound_snapshot().get_objects.len(), 1);
    assert!(peer.charges().is_empty());
}

#[test]
fn disabled_transaction_get_objects_query_is_charged_as_malformed_request() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let peer = peer(98, 98);
    peer.set_tx_reduce_relay_enabled(false);
    let mut router = OverlayInboundRouter {
        overlay: &overlay,
        peer: &peer,
        ledger_data_deferred: false,
    };
    let request = TmGetObjectByHash {
        r#type: wire::tm_get_object_by_hash::ObjectType::OtTransactions as i32,
        query: true,
        ledger_hash: Some(vec![0; 31]),
        fat: None,
        objects: Vec::new(),
    };

    let _ = router.on_get_objects(&request);

    assert!(overlay.queued_inbound_snapshot().get_objects.is_empty());
    assert_eq!(peer.charges().len(), 1);
    let (charge, context) = &peer.charges()[0];
    assert_eq!(charge, &*resource::FEE_MALFORMED_REQUEST);
    assert_eq!(context, "tx reduce-relay disabled");
}

/// rippled Config.h: `compression` and `ledger_replay` default off, so they
/// are neither advertised nor used even when the peer offers them.
#[test]
fn compression_and_ledger_replay_are_off_by_default_like_rippled() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let (compr, replay, _, _) = overlay.inbound_handshake_features();
    assert!(!compr && !replay);
    let peer = peer(14, 45);
    let mut headers = HeaderMap::new();
    headers.insert(
        "X-Protocol-Ctl",
        "compr=lz4;ledgerreplay=1".parse().expect("header"),
    );
    let result = overlay
        .finalize_connect_result(ConnectAttemptResult {
            peer: Arc::clone(&peer),
            response: Response::builder().status(101).body(()).expect("response"),
            negotiated_features: headers,
            session: None,
        })
        .expect("connect result should finalize");
    assert!(!result.peer.compression_enabled());
    assert!(!result.peer.supports_feature(ProtocolFeature::LedgerReplay));
}

#[test]
fn inbound_feature_advertisement_honors_runtime_feature_switches() {
    let overlay = OverlayImpl::new(
        Setup {
            compression_enabled: true,
            ledger_replay_enabled: true,
            tx_reduce_relay_enabled: false,
            vp_reduce_relay_base_squelch_enabled: false,
            ..test_setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    let request = crate::handshake::make_request(true, true, true, true, true);
    let (compr, replay, txrr, vprr) = overlay.inbound_handshake_features();
    let response = crate::handshake::make_response(
        true,
        &request,
        &overlay.handshake_context(),
        crate::ProtocolVersion::new(2, 2),
        compr,
        replay,
        txrr,
        vprr,
    );
    let features = response.headers()["X-Protocol-Ctl"]
        .to_str()
        .expect("feature header");

    assert!(features.contains("compr=lz4"));
    assert!(features.contains("ledgerreplay=1"));
    assert!(!features.contains("txrr=1"));
    assert!(!features.contains("vprr=1"));

    let requested_peer = peer(96, 96);
    overlay.configure_connected_peer(&requested_peer, request.headers());
    assert!(
        !requested_peer.tx_reduce_relay_enabled(),
        "a peer request must not enable a locally disabled tx relay feature"
    );
}

#[tokio::test]
async fn listener_accepts_next_socket_while_earlier_tls_handshake_is_pending() {
    let overlay = Arc::new(OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay"));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("listener");
    let endpoint = listener.local_addr().expect("listener endpoint");
    let acceptor = OverlayAcceptor {
        listener: Arc::new(listener),
        acceptor: Arc::new(
            openssl::ssl::SslAcceptor::mozilla_intermediate(openssl::ssl::SslMethod::tls())
                .expect("ssl acceptor")
                .build(),
        ),
        port_limit: crate::PortConnectionLimit::default(),
    };

    let first_once = {
        let overlay = Arc::clone(&overlay);
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            overlay
                .run_listener_once(&acceptor, overlay.stop_receiver())
                .await
        })
    };
    let first_client = tokio::net::TcpStream::connect(endpoint)
        .await
        .expect("first client");
    timeout(Duration::from_secs(1), first_once)
        .await
        .expect("first accept must not wait for TLS")
        .expect("first accept join")
        .expect("first accept result");

    let second_once = {
        let overlay = Arc::clone(&overlay);
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            overlay
                .run_listener_once(&acceptor, overlay.stop_receiver())
                .await
        })
    };
    let second_client = tokio::net::TcpStream::connect(endpoint)
        .await
        .expect("second client");
    timeout(Duration::from_secs(1), second_once)
        .await
        .expect("second accept must not be blocked by first TLS handshake")
        .expect("second accept join")
        .expect("second accept result");

    assert_eq!(
        *overlay
            .session_tasks
            .active
            .lock()
            .expect("overlay session task lock"),
        2,
        "both unfinished TLS handshakes must remain independently tracked"
    );

    overlay.signal_stop();
    timeout(Duration::from_secs(1), async {
        loop {
            if *overlay
                .session_tasks
                .active
                .lock()
                .expect("overlay session task lock")
                == 0
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stop must cancel tracked inbound handshakes");

    drop(first_client);
    drop(second_client);
    drop_overlay_safely(overlay);
}

#[test]
fn activation_rejects_duplicate_node_key_and_deactivation_keeps_the_owner_mapping() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let first = peer(92, 92);
    let duplicate = PeerImp::new(
        93,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51328),
        first.node_public(),
        "duplicate-node-key",
    );

    assert!(overlay.activate(Arc::clone(&first)));
    assert!(!overlay.activate(Arc::clone(&duplicate)));
    assert_eq!(overlay.size(), 1);
    assert_eq!(
        overlay
            .find_peer_by_public_key(first.node_public())
            .expect("first key mapping")
            .id(),
        first.id()
    );

    overlay.on_peer_deactivate(duplicate.id());
    assert_eq!(
        overlay
            .find_peer_by_public_key(first.node_public())
            .expect("duplicate close must not erase owner mapping")
            .id(),
        first.id()
    );
    overlay.on_peer_deactivate(first.id());
    assert!(
        overlay
            .find_peer_by_public_key(first.node_public())
            .is_none()
    );
}

#[test]
fn outbound_endpoint_activity_covers_active_and_pending_connections() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7)), 51235);

    assert!(!overlay.outbound_endpoint_is_active_or_pending(target));
    let reservation = overlay
        .reserve_outbound_attempt(target)
        .expect("attempt reservation");
    assert!(overlay.outbound_endpoint_is_active_or_pending(target));
    drop(reservation);

    let active = PeerImp::new(94, target, validator(94), "outbound-94");
    assert!(overlay.activate(active));
    assert!(overlay.outbound_endpoint_is_active_or_pending(target));
}

#[tokio::test]
async fn duplicate_outbound_attempt_is_suppression_not_protocol_failure() {
    let overlay = Arc::new(OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay"));
    let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 8)), 51235);

    let _reservation = overlay
        .reserve_outbound_attempt(target)
        .expect("attempt reservation");
    assert!(matches!(
        overlay.connect(target).await,
        Err(ConnectAttemptError::DuplicateOutboundAttempt)
    ));
    drop_overlay_safely(overlay);
}

#[tokio::test]
async fn healthy_active_fixed_peer_suppresses_duplicate_without_failure_backoff() {
    let overlay = Arc::new(OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay"));
    let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9)), 51235);
    overlay.remember_fixed_peer_endpoint(target);
    let failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    overlay.set_outbound_peer_failure_handler({
        let failures = Arc::clone(&failures);
        move |_address, _fixed| {
            failures.fetch_add(1, Ordering::Relaxed);
        }
    });

    let active = PeerImp::new(95, target, validator(95), "healthy-fixed-peer");
    assert!(overlay.activate(Arc::clone(&active)));
    assert!(active.fixed());
    assert!(matches!(
        overlay.connect(target).await,
        Err(ConnectAttemptError::DuplicateOutboundAttempt)
    ));
    assert_eq!(failures.load(Ordering::Relaxed), 0);
    drop_overlay_safely(overlay);
}

#[test]
fn outbound_attempt_registration_duplicate_ip_suppression() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 51235);

    let first = overlay
        .reserve_outbound_attempt(target)
        .expect("first attempt");
    assert!(overlay.reserve_outbound_attempt(target).is_none());
    drop(first);
    let second = overlay
        .reserve_outbound_attempt(target)
        .expect("released attempt");
    drop(second);

    let active = PeerImp::new(
        31,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 51236),
        validator(62),
        "peer-31",
    );
    assert!(overlay.activate(active));
    assert!(overlay.reserve_outbound_attempt(target).is_none());
}

#[test]
fn outbound_attempt_registration_normalizes_ipv4_mapped_addresses() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let mapped = SocketAddr::new(
        IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x0a00, 0x0001)),
        51235,
    );
    let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 51236);

    let mapped_reservation = overlay
        .reserve_outbound_attempt(mapped)
        .expect("mapped attempt");
    assert!(overlay.reserve_outbound_attempt(v4).is_none());
    drop(mapped_reservation);
    let v4_reservation = overlay.reserve_outbound_attempt(v4).expect("v4 attempt");
    drop(v4_reservation);
}

#[test]
fn refresh_membership_state_drops_excess_peers_after_reservation_loss() {
    let overlay = OverlayImpl::new(
        Setup {
            peer_limit: 1,
            peer_limit_in: Some(0),
            peer_limit_out: Some(1),
            ..test_setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    let external = Arc::new(ExternalReservationSource::default());
    let first = peer(26, 57);
    let reserved = peer(27, 58);

    external.insert(reserved.node_public(), "wallet-backed");
    overlay.set_peer_reservation_source(external.clone());

    assert!(overlay.activate(Arc::clone(&first)));
    assert!(overlay.activate(Arc::clone(&reserved)));
    assert_eq!(overlay.size(), 2);
    assert!(reserved.reserved());

    external.erase(reserved.node_public());
    overlay.refresh_membership_state();

    assert_eq!(overlay.size(), 1);
    assert!(!reserved.reserved());
    assert!(overlay.find_peer_by_short_id(first.id()).is_some());
    assert!(overlay.find_peer_by_short_id(reserved.id()).is_none());
}

#[test]
fn resource_drop_charge_disconnects_and_deactivates_peer() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let charged = peer(40, 80);

    assert!(overlay.activate(Arc::clone(&charged)));
    assert!(charged.lifecycle_timer_active());
    charged.charge(
        Charge::new(800_001, "resource drop test"),
        "sustained abusive peer load".to_owned(),
    );

    assert!(charged.disconnect_requested());
    assert_eq!(overlay.peer_disconnect_charges(), 1);
    assert_eq!(
        overlay.size(),
        0,
        "disconnect request must prune active peer"
    );
    assert!(!charged.lifecycle_timer_active());
    assert_eq!(overlay.peer_disconnect(), 1);
}

#[test]
fn check_tracking_updates_active_peer_tracking_state() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let tracked = peer(12, 43);
    tracked.record_ledger(Uint256::from_u64(12), 200);
    tracked.set_ledger_range(200, 200);
    overlay.activate(Arc::clone(&tracked));

    assert!(tracked.has_range(200, 200));
    overlay.check_tracking(400);
    assert!(!tracked.has_range(200, 200));
    overlay.check_tracking(210);
    assert!(tracked.has_range(200, 200));
}

#[test]
fn finalize_connected_peer_activates_and_applies_negotiated_flags() {
    let overlay = OverlayImpl::new(
        Setup {
            compression_enabled: true,
            ledger_replay_enabled: true,
            ..test_setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    let peer = peer(13, 44);
    let mut headers = HeaderMap::new();
    headers.insert(
        "X-Protocol-Ctl",
        "compr=lz4;txrr=1;ledgerreplay=1".parse().expect("header"),
    );

    let result = overlay
        .finalize_connect_result(ConnectAttemptResult {
            peer: Arc::clone(&peer),
            response: Response::builder().status(101).body(()).expect("response"),
            negotiated_features: headers,
            session: None,
        })
        .expect("connect result should finalize");

    assert_eq!(overlay.size(), 1);
    assert!(overlay.find_peer_by_short_id(peer.id()).is_some());
    assert!(result.peer.compression_enabled());
    assert!(result.peer.tx_reduce_relay_enabled());
    assert!(result.peer.supports_feature(ProtocolFeature::LedgerReplay));
}

#[test]
fn finalize_connected_peer_sends_cached_manifests() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    overlay.set_manifests_message_provider(|| {
        Some(ProtocolMessage::new(ProtocolPayload::Manifests(
            TmManifests {
                list: vec![wire::TmManifest {
                    stobject: vec![1, 2, 3],
                }],
                ..Default::default()
            },
        )))
    });
    let peer = peer(130, 71);

    overlay
        .finalize_connect_result(ConnectAttemptResult {
            peer: Arc::clone(&peer),
            response: Response::builder().status(101).body(()).expect("response"),
            negotiated_features: HeaderMap::new(),
            session: None,
        })
        .expect("connect result should finalize");

    let messages = peer.queued_messages();
    assert_eq!(messages.len(), 1);
    assert!(matches!(
        messages[0].protocol().payload,
        ProtocolPayload::Manifests(TmManifests { ref list, .. }) if list.len() == 1
    ));
}

#[tokio::test]
async fn http_request_preserves_coalesced_overlay_read_ahead() {
    let request = b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n";
    let frame = [0_u8, 0, 0, 1, 0, 3, 0x08];
    let (mut reader, mut writer) = duplex(2048);
    writer.write_all(request).await.expect("write request");
    writer.write_all(&frame).await.expect("write frame");
    let (_stop_tx, stop_rx) = watch::channel(false);

    let (parsed, read_ahead) = read_http_request(&mut reader, stop_rx)
        .await
        .expect("read request")
        .expect("request available");

    assert_eq!(parsed.uri().path(), "/");
    assert_eq!(read_ahead, frame);
}

#[test]
fn finalize_connected_peer_rejects_unreserved_peer_when_limit_is_full() {
    let overlay = OverlayImpl::new(
        Setup {
            peer_limit: 1,
            peer_limit_in: Some(0),
            peer_limit_out: Some(1),
            ..test_setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    assert!(overlay.activate(peer(28, 59)));

    let peer = peer(29, 60);
    let result = overlay.finalize_connect_result(ConnectAttemptResult {
        peer: Arc::clone(&peer),
        response: Response::builder().status(101).body(()).expect("response"),
        negotiated_features: HeaderMap::new(),
        session: None,
    });

    assert!(matches!(
        result,
        Err(reason) if reason == "peer limit reached for unreserved peer"
    ));
    assert_eq!(overlay.size(), 1);
    assert!(overlay.find_peer_by_short_id(peer.id()).is_none());
}

#[tokio::test]
async fn inbound_session_routes_runtime_messages_and_tracks_metrics() {
    let clock = Arc::new(ManualClock::new(Duration::from_secs(0)));
    let overlay = OverlayImpl::with_clock(
        test_setup(),
        Arc::new(TestHandoff),
        Arc::clone(&clock) as Arc<dyn Clock>,
    )
    .expect("overlay");
    let peer = peer(14, 45);
    let validator = validator(46);
    let tx_set_hash = Uint256::from_u64(99);
    let closed_hash = Uint256::from_u64(300);
    let previous_hash = Uint256::from_u64(299);

    let (local, mut remote) = duplex(4096);
    let (stop_requested, stop_rx) = watch::channel(false);
    let result = overlay
        .finalize_connect_result(ConnectAttemptResult {
            peer: Arc::clone(&peer),
            response: Response::builder().status(101).body(()).expect("response"),
            negotiated_features: HeaderMap::new(),
            session: Some(PeerSessionStarter::new(Box::new(local), stop_rx)),
        })
        .expect("connect result should finalize");
    assert!(result.session.is_none());

    let inbound_ping = Message::new(
        ProtocolMessage::new(ProtocolPayload::Ping(TmPing {
            r#type: 0,
            seq: Some(19),
            ping_time: Some(20),
            net_time: Some(21),
        })),
        None,
    );
    remote
        .write_all(inbound_ping.get_buffer(crate::Compressed::Off))
        .await
        .expect("write inbound ping");
    remote.flush().await.expect("flush inbound ping");

    let expected_pong = Message::new(
        ProtocolMessage::new(ProtocolPayload::Ping(TmPing {
            r#type: 1,
            seq: Some(19),
            ping_time: Some(20),
            net_time: Some(21),
        })),
        None,
    );
    let mut pong_bytes = vec![0u8; expected_pong.get_buffer_size()];
    timeout(Duration::from_secs(1), remote.read_exact(&mut pong_bytes))
        .await
        .expect("read pong")
        .expect("pong bytes");
    let decoded_pong = decode_protocol_message(&pong_bytes, false).expect("decode pong");
    assert!(matches!(
        decoded_pong.message,
        Some(ProtocolMessage {
            payload: ProtocolPayload::Ping(TmPing { r#type: 1, .. }),
            ..
        })
    ));

    let inbound_status = Message::new(
        ProtocolMessage::new(ProtocolPayload::StatusChange(TmStatusChange {
            new_status: Some(2),
            new_event: Some(2),
            ledger_seq: Some(300),
            ledger_hash: Some(closed_hash.data().to_vec()),
            ledger_hash_previous: Some(previous_hash.data().to_vec()),
            network_time: Some(55),
            first_seq: Some(250),
            last_seq: Some(300),
        })),
        None,
    );
    remote
        .write_all(inbound_status.get_buffer(crate::Compressed::Off))
        .await
        .expect("write inbound status");
    remote.flush().await.expect("flush inbound status");

    let inbound_have_set = Message::new(
        ProtocolMessage::new(ProtocolPayload::HaveSet(TmHaveTransactionSet {
            status: 1,
            hash: tx_set_hash.data().to_vec(),
        })),
        None,
    );
    remote
        .write_all(inbound_have_set.get_buffer(crate::Compressed::Off))
        .await
        .expect("write inbound have set");
    remote.flush().await.expect("flush inbound have set");

    let inbound_squelch = Message::new(
        ProtocolMessage::new(ProtocolPayload::Squelch(TmSquelch {
            squelch: true,
            validator_pub_key: validator.as_bytes().to_vec(),
            squelch_duration: Some(300),
        })),
        None,
    );
    remote
        .write_all(inbound_squelch.get_buffer(crate::Compressed::Off))
        .await
        .expect("write inbound squelch");
    remote.flush().await.expect("flush inbound squelch");

    let inbound_tx = Message::new(
        ProtocolMessage::new(ProtocolPayload::Transaction(TmTransaction {
            raw_transaction: vec![7; 1024],
            status: 1,
            receive_timestamp: None,
            deferred: None,
        })),
        None,
    );
    remote
        .write_all(inbound_tx.get_buffer(crate::Compressed::Off))
        .await
        .expect("write inbound transaction");
    remote.flush().await.expect("flush inbound transaction");

    clock.advance(Duration::from_secs(1));
    remote
        .write_all(inbound_tx.get_buffer(crate::Compressed::Off))
        .await
        .expect("write second inbound transaction");
    remote
        .flush()
        .await
        .expect("flush second inbound transaction");

    timeout(Duration::from_secs(1), async {
        loop {
            if peer.closed_ledger_hash() == closed_hash
                && peer.previous_ledger_hash() == previous_hash
                && peer.ledger_range() == (250, 300)
                && peer.has_tx_set(tx_set_hash)
                && peer.is_squelched(validator)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("wait for inbound routing");

    timeout(Duration::from_secs(1), async {
        loop {
            let counts = overlay.traffic.counts();
            let total = counts.get(&TrafficCategory::Total).expect("total traffic");
            let transactions = counts
                .get(&TrafficCategory::Transaction)
                .expect("transaction traffic");
            if total.messages_in.load(Ordering::Relaxed) >= 5
                && transactions.messages_in.load(Ordering::Relaxed) >= 2
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("wait for traffic metrics");

    let total = overlay
        .traffic
        .counts()
        .get(&TrafficCategory::Total)
        .expect("total traffic");
    assert!(total.bytes_in.load(Ordering::Relaxed) > 0);

    let transactions = overlay
        .traffic
        .counts()
        .get(&TrafficCategory::Transaction)
        .expect("transaction traffic");
    assert!(transactions.messages_in.load(Ordering::Relaxed) >= 2);

    let JsonValue::Object(metrics) = overlay.tx_metrics() else {
        panic!("tx metrics json");
    };
    assert_ne!(
        metrics.get("txr_tx_sz").and_then(|value| match value {
            JsonValue::String(value) => Some(value.as_str()),
            _ => None,
        }),
        Some("0")
    );

    let _ = stop_requested.send(true);
    std::thread::spawn(move || drop(overlay))
        .join()
        .expect("overlay drop");
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn inbound_status_change_preserves_status_publishes_and_skips_lost_sync() {
    let clock = Arc::new(ManualClock::new(Duration::from_secs(0)));
    let overlay = OverlayImpl::with_clock(
        test_setup(),
        Arc::new(TestHandoff),
        Arc::clone(&clock) as Arc<dyn Clock>,
    )
    .expect("overlay");
    overlay.set_validated_ledger_status_provider(|| Some((301, Duration::from_secs(119))));
    let published = Arc::new(Mutex::new(Vec::<JsonValue>::new()));
    overlay.set_peer_status_publisher({
        let published = Arc::clone(&published);
        move |payload| {
            published
                .lock()
                .expect("published peer status lock")
                .push(payload);
        }
    });

    let peer = peer(30, 70);
    let (local, mut remote) = duplex(4096);
    let (stop_requested, stop_rx) = watch::channel(false);
    overlay
        .finalize_connect_result(ConnectAttemptResult {
            peer: Arc::clone(&peer),
            response: Response::builder().status(101).body(()).expect("response"),
            negotiated_features: HeaderMap::new(),
            session: Some(PeerSessionStarter::new(Box::new(local), stop_rx)),
        })
        .expect("connect result should finalize");

    let accepted = Message::new(
        ProtocolMessage::new(ProtocolPayload::StatusChange(TmStatusChange {
            new_status: Some(2),
            new_event: Some(2),
            ledger_seq: Some(300),
            ledger_hash: Some(Uint256::from_u64(300).data().to_vec()),
            ledger_hash_previous: Some(Uint256::from_u64(299).data().to_vec()),
            network_time: Some(55),
            first_seq: Some(250),
            last_seq: Some(300),
        })),
        None,
    );
    remote
        .write_all(accepted.get_buffer(crate::Compressed::Off))
        .await
        .expect("write accepted status");
    remote.flush().await.expect("flush accepted status");

    let switched = Message::new(
        ProtocolMessage::new(ProtocolPayload::StatusChange(TmStatusChange {
            new_status: None,
            new_event: Some(3),
            ledger_seq: Some(301),
            ledger_hash: Some(Uint256::from_u64(301).data().to_vec()),
            ledger_hash_previous: Some(Uint256::from_u64(300).data().to_vec()),
            network_time: Some(56),
            first_seq: Some(400),
            last_seq: Some(300),
        })),
        None,
    );
    remote
        .write_all(switched.get_buffer(crate::Compressed::Off))
        .await
        .expect("write switched status");
    remote.flush().await.expect("flush switched status");

    timeout(Duration::from_secs(1), async {
        loop {
            if published.lock().expect("published peer status lock").len() >= 2
                && peer.closed_ledger_hash() == Uint256::from_u64(301)
                && peer.previous_ledger_hash() == Uint256::from_u64(300)
                && peer.ledger_range() == (0, 0)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("wait for published status events");

    assert!(peer.has_ledger(Uint256::from_u64(301), 0));
    assert!(peer.has_ledger(Uint256::from_u64(300), 0));
    assert_eq!(peer.tracking(), Tracking::Converged);

    let published_events = published.lock().expect("published peer status lock");
    let JsonValue::Object(first) = &published_events[0] else {
        panic!("first peer status event should be an object");
    };
    assert_eq!(
        first.get("status"),
        Some(&JsonValue::String("CONNECTED".to_owned()))
    );
    assert_eq!(
        first.get("action"),
        Some(&JsonValue::String("ACCEPTED_LEDGER".to_owned()))
    );

    let JsonValue::Object(second) = &published_events[1] else {
        panic!("second peer status event should be an object");
    };
    assert_eq!(
        second.get("status"),
        Some(&JsonValue::String("CONNECTED".to_owned()))
    );
    assert_eq!(
        second.get("action"),
        Some(&JsonValue::String("SWITCHED_LEDGER".to_owned()))
    );
    assert_eq!(
        second.get("ledger_index_min"),
        Some(&JsonValue::Unsigned(400))
    );
    assert_eq!(
        second.get("ledger_index_max"),
        Some(&JsonValue::Unsigned(300))
    );
    drop(published_events);

    let lost_sync = Message::new(
        ProtocolMessage::new(ProtocolPayload::StatusChange(TmStatusChange {
            new_status: None,
            new_event: Some(4),
            ledger_seq: None,
            ledger_hash: None,
            ledger_hash_previous: None,
            network_time: Some(57),
            first_seq: None,
            last_seq: None,
        })),
        None,
    );
    remote
        .write_all(lost_sync.get_buffer(crate::Compressed::Off))
        .await
        .expect("write lost-sync status");
    remote.flush().await.expect("flush lost-sync status");

    timeout(Duration::from_secs(1), async {
        loop {
            if peer.closed_ledger_hash().is_zero() && peer.previous_ledger_hash().is_zero() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("wait for lost sync clear");

    assert_eq!(
        published.lock().expect("published peer status lock").len(),
        2
    );

    let _ = stop_requested.send(true);
}

#[test]
fn peer_status_tracking_requires_strictly_recent_validated_ledger() {
    assert!(validated_ledger_is_recent_for_peer_tracking(
        Duration::from_secs(119)
    ));
    assert!(!validated_ledger_is_recent_for_peer_tracking(
        Duration::from_secs(120)
    ));
}

#[tokio::test]
async fn inbound_session_queues_remaining_heavy_families() {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(Duration::from_secs(0)));
    let overlay = OverlayImpl::with_clock(test_setup(), Arc::new(TestHandoff), Arc::clone(&clock))
        .expect("overlay");
    let peer = peer(15, 61);
    let (local, mut remote) = duplex(64 * 1024);
    let (_stop_requested, stop_rx) = watch::channel(false);
    let mut headers = HeaderMap::new();
    headers.insert("Upgrade", "XRPL/2.2".parse().expect("upgrade header"));
    headers.insert(
        "X-Protocol-Ctl",
        "txrr=1;ledgerreplay=1".parse().expect("control header"),
    );

    let _ = overlay
        .finalize_connect_result(ConnectAttemptResult {
            peer: Arc::clone(&peer),
            response: Response::builder().status(101).body(()).expect("response"),
            negotiated_features: headers,
            session: Some(PeerSessionStarter::new(Box::new(local), stop_rx)),
        })
        .expect("connect result should finalize");

    peer.record_ledger(Uint256::from_u64(900), 900);
    peer.set_ledger_range(900, 900);
    peer.check_tracking(900);
    // This fixture uses a synthetic legacy proposal signature. Rippled
    // bypasses proposal signature verification for trusted cluster peers.
    peer.set_clustered(true);

    // Kept for compatibility with the legacy overlay wire fixtures; these
    // deprecated fields still exist on the protobuf surface we ingest.
    // rippled 3.5.0 drops a manifest entry smaller than the smallest
    // manifest that can verify (MIN_MANIFEST_ENTRY_BYTES) before parsing.
    #[allow(deprecated)]
    let manifests = Message::new(
        ProtocolMessage::new(ProtocolPayload::Manifests(TmManifests {
            list: vec![wire::TmManifest {
                stobject: vec![1; 60],
            }],
            history: None,
        })),
        None,
    );
    remote
        .write_all(manifests.get_buffer(crate::Compressed::Off))
        .await
        .expect("write manifests");

    let endpoints = Message::new(
        ProtocolMessage::new(ProtocolPayload::Endpoints(TmEndpoints {
            version: 2,
            endpoints_v2: vec![
                wire::tm_endpoints::TmEndpointv2 {
                    endpoint: "10.0.0.1:51235".to_owned(),
                    hops: 0,
                },
                wire::tm_endpoints::TmEndpointv2 {
                    endpoint: "not-an-endpoint".to_owned(),
                    hops: 2,
                },
            ],
        })),
        None,
    );
    remote
        .write_all(endpoints.get_buffer(crate::Compressed::Off))
        .await
        .expect("write endpoints");

    let single_tx = Message::new(
        ProtocolMessage::new(ProtocolPayload::Transaction(tx_message(7))),
        None,
    );
    remote
        .write_all(single_tx.get_buffer(crate::Compressed::Off))
        .await
        .expect("write transaction");

    let get_ledger = Message::new(
        ProtocolMessage::new(ProtocolPayload::GetLedger(TmGetLedger {
            itype: 0,
            ltype: Some(0),
            ledger_hash: Some(Uint256::from_u64(700).data().to_vec()),
            ledger_seq: None,
            node_i_ds: Vec::new(),
            request_cookie: None,
            query_type: None,
            query_depth: None,
        })),
        None,
    );
    remote
        .write_all(get_ledger.get_buffer(crate::Compressed::Off))
        .await
        .expect("write get ledger");

    let ledger_data = Message::new(
        ProtocolMessage::new(ProtocolPayload::LedgerData(TmLedgerData {
            ledger_hash: Uint256::from_u64(701).data().to_vec(),
            ledger_seq: 700,
            r#type: 0,
            nodes: vec![wire::TmLedgerNode {
                nodedata: vec![9, 9, 9],
                nodeid: None,
                ..wire::TmLedgerNode::default()
            }],
            request_cookie: None,
            error: None,
        })),
        None,
    );
    remote
        .write_all(ledger_data.get_buffer(crate::Compressed::Off))
        .await
        .expect("write ledger data");

    // Kept for compatibility with the legacy overlay wire fixtures; these
    // deprecated fields still exist on the protobuf surface we ingest.
    #[allow(deprecated)]
    let proposal = Message::new(
        ProtocolMessage::new(ProtocolPayload::ProposeLedger(TmProposeSet {
            propose_seq: 3,
            current_tx_hash: Uint256::from_u64(800).data().to_vec(),
            node_pub_key: validator(62).as_bytes().to_vec(),
            close_time: 44,
            signature: vec![4; 64],
            previousledger: Uint256::from_u64(799).data().to_vec(),
            added_transactions: Vec::new(),
            removed_transactions: Vec::new(),
            checked_signature: None,
            hops: None,
        })),
        None,
    );
    remote
        .write_all(proposal.get_buffer(crate::Compressed::Off))
        .await
        .expect("write proposal");

    let validation = Message::new(
        ProtocolMessage::new(ProtocolPayload::Validation(validation_message(
            63, 1000, 0xA1,
        ))),
        None,
    );
    remote
        .write_all(validation.get_buffer(crate::Compressed::Off))
        .await
        .expect("write validation");

    let validator_list = Message::new(
        ProtocolMessage::new(ProtocolPayload::ValidatorList(TmValidatorList {
            manifest: vec![1, 2],
            blob: vec![3, 4],
            signature: vec![5, 6],
            version: 1,
        })),
        None,
    );
    remote
        .write_all(validator_list.get_buffer(crate::Compressed::Off))
        .await
        .expect("write validator list");

    let validator_list_collection = Message::new(
        ProtocolMessage::new(ProtocolPayload::ValidatorListCollection(
            TmValidatorListCollection {
                version: 2,
                manifest: vec![7, 8],
                blobs: vec![wire::ValidatorBlobInfo {
                    manifest: Some(vec![9]),
                    blob: vec![10, 11],
                    signature: vec![12, 13],
                }],
            },
        )),
        None,
    );
    remote
        .write_all(validator_list_collection.get_buffer(crate::Compressed::Off))
        .await
        .expect("write validator list collection");

    let get_objects = Message::new(
        ProtocolMessage::new(ProtocolPayload::GetObjects(TmGetObjectByHash {
            r#type: wire::tm_get_object_by_hash::ObjectType::OtTransactions as i32,
            query: true,
            ledger_hash: Some(Uint256::from_u64(801).data().to_vec()),
            fat: None,
            objects: vec![wire::TmIndexedObject {
                hash: Some(Uint256::from_u64(802).data().to_vec()),
                node_id: None,
                index: None,
                data: None,
                ledger_seq: None,
            }],
        })),
        None,
    );
    remote
        .write_all(get_objects.get_buffer(crate::Compressed::Off))
        .await
        .expect("write get objects");

    let have_transactions = Message::new(
        ProtocolMessage::new(ProtocolPayload::HaveTransactions(TmHaveTransactions {
            hashes: vec![Uint256::from_u64(803).data().to_vec()],
        })),
        None,
    );
    remote
        .write_all(have_transactions.get_buffer(crate::Compressed::Off))
        .await
        .expect("write have transactions");

    let transactions = Message::new(
        ProtocolMessage::new(ProtocolPayload::Transactions(TmTransactions {
            transactions: vec![tx_message(8), tx_message(9)],
        })),
        None,
    );
    remote
        .write_all(transactions.get_buffer(crate::Compressed::Off))
        .await
        .expect("write transactions batch");

    let proof_request = Message::new(
        ProtocolMessage::new(ProtocolPayload::ProofPathRequest(TmProofPathRequest {
            key: Uint256::from_u64(810).data().to_vec(),
            ledger_hash: Uint256::from_u64(811).data().to_vec(),
            r#type: 1,
        })),
        None,
    );
    remote
        .write_all(proof_request.get_buffer(crate::Compressed::Off))
        .await
        .expect("write proof request");

    let proof_response = Message::new(
        ProtocolMessage::new(ProtocolPayload::ProofPathResponse(TmProofPathResponse {
            key: Uint256::from_u64(810).data().to_vec(),
            ledger_hash: Uint256::from_u64(811).data().to_vec(),
            r#type: 1,
            ledger_header: Some(vec![1, 2, 3]),
            path: vec![vec![4, 5, 6]],
            error: None,
        })),
        None,
    );
    remote
        .write_all(proof_response.get_buffer(crate::Compressed::Off))
        .await
        .expect("write proof response");

    let replay_request = Message::new(
        ProtocolMessage::new(ProtocolPayload::ReplayDeltaRequest(TmReplayDeltaRequest {
            ledger_hash: Uint256::from_u64(812).data().to_vec(),
        })),
        None,
    );
    remote
        .write_all(replay_request.get_buffer(crate::Compressed::Off))
        .await
        .expect("write replay request");

    let replay_response = Message::new(
        ProtocolMessage::new(ProtocolPayload::ReplayDeltaResponse(
            TmReplayDeltaResponse {
                ledger_hash: Uint256::from_u64(813).data().to_vec(),
                ledger_header: Some(vec![7, 8]),
                transaction: vec![payment_tx(10).get_serializer().data().to_vec()],
                error: None,
            },
        )),
        None,
    );
    remote
        .write_all(replay_response.get_buffer(crate::Compressed::Off))
        .await
        .expect("write replay response");
    remote.flush().await.expect("flush heavy families");

    timeout(Duration::from_secs(1), async {
        loop {
            let snapshot = overlay.queued_inbound_snapshot();
            if overlay.queued_inbound().manifest_intake().len() == 1
                && snapshot.endpoints.len() == 1
                && snapshot.transactions.len() == 3
                && snapshot.get_ledgers.len() == 1
                && snapshot.ledger_data.len() == 1
                && snapshot.proposals.len() == 1
                && snapshot.validations.len() == 1
                && snapshot.validator_lists.len() == 1
                && snapshot.validator_list_collections.len() == 1
                && snapshot.get_objects.len() == 1
                && snapshot.have_transactions.len() == 1
                && snapshot.proof_path_requests.len() == 1
                && snapshot.proof_path_responses.len() == 1
                && snapshot.replay_delta_requests.len() == 1
                && snapshot.replay_delta_responses.len() == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("wait for heavy families");

    let snapshot = overlay.queued_inbound_snapshot();
    assert_eq!(
        overlay.queued_inbound().manifest_intake().take_all()[0].0,
        peer.id()
    );
    assert_eq!(snapshot.endpoints[0].malformed, 1);
    assert_eq!(
        snapshot.endpoints[0].endpoints[0].endpoint,
        SocketAddr::new(peer.remote_address().ip(), 51235)
    );
    assert_eq!(snapshot.endpoints[0].endpoints[0].hops, 1);
    assert_eq!(
        snapshot.transactions[0].id,
        payment_tx(7).get_transaction_id()
    );
    assert!(!snapshot.transactions[0].batch);
    assert!(snapshot.transactions[1].batch);
    assert!(snapshot.transactions[2].batch);
    assert_eq!(
        snapshot.proposals[0].current_tx_hash,
        Uint256::from_u64(800)
    );
    assert_eq!(
        snapshot.have_transactions[0].hashes,
        vec![Uint256::from_u64(803)]
    );
}

#[test]
fn manifest_prepolicy_admission_bounds_retention_and_defers_bounded_delivery() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let peer = peer(95, 95);
    let mut router = OverlayInboundRouter {
        overlay: &overlay,
        peer: &peer,
        ledger_data_deferred: false,
    };

    // This direct-router regression deliberately exercises the same payload
    // cap the transport enforces before decode: policy-unset input must still
    // be checked before a decoded batch is cloned into the fallback queue.
    overlay.set_max_manifests_message_size(1);
    let _ = router.on_manifests(&TmManifests {
        list: vec![wire::TmManifest {
            stobject: b"oversized".to_vec(),
        }],
        ..Default::default()
    });
    assert!(overlay.queued_inbound().manifest_intake().is_empty());

    overlay.set_max_manifests_message_size(crate::message::MAXIMUM_MANIFESTS_MESSAGE_SIZE);
    let _ = router.on_manifests(&TmManifests {
        list: (0..=crate::message::DEFAULT_MAX_UNTRUSTED_MANIFESTS)
            .map(|_| wire::TmManifest {
                stobject: b"untrusted".to_vec(),
            })
            .collect(),
        ..Default::default()
    });
    assert!(
        overlay.queued_inbound().manifest_intake().is_empty(),
        "an over-budget startup batch must not retain a full clone"
    );

    // A batch at the startup cap remains available for application processing
    // after the ValidatorList-backed policy comes online. The policy must not
    // discard this already bounded deferred packet before its app-side owner
    // can classify it.
    let _ = router.on_manifests(&TmManifests {
        list: (0..crate::message::DEFAULT_MAX_UNTRUSTED_MANIFESTS)
            .map(|index| wire::TmManifest {
                stobject: format!("trusted-later-{index}").into_bytes(),
            })
            .collect(),
        ..Default::default()
    });
    overlay.set_manifest_admission_policy(1, |_| ManifestAdmission::Trusted);
    let deferred = overlay
        .queued_inbound()
        .manifest_intake()
        .take_all()
        .into_iter()
        .map(|(peer_id, message)| crate::inbound::PeerMessage { peer_id, message })
        .collect::<Vec<_>>();
    assert_eq!(deferred.len(), 1);
    assert_eq!(deferred[0].peer_id, peer.id());
    assert_eq!(
        deferred[0].message.list.len(),
        crate::message::DEFAULT_MAX_UNTRUSTED_MANIFESTS
    );
    assert_eq!(deferred[0].message.list[0].stobject, b"trusted-later-0");
    assert_eq!(
        deferred[0]
            .message
            .list
            .last()
            .expect("bounded batch is nonempty")
            .stobject,
        format!(
            "trusted-later-{}",
            crate::message::DEFAULT_MAX_UNTRUSTED_MANIFESTS - 1
        )
        .into_bytes()
    );

    // Each rejected startup batch is charged once. A message with more than
    // 100 entries is also charged a moderate burden ("oversize"), as
    // PeerImp::onMessage(TMManifests) does, even when it is processed.
    assert_eq!(
        peer.charges(),
        vec![
            (
                (*resource::FEE_MALFORMED_REQUEST).clone(),
                "oversized manifest batch".to_owned()
            ),
            (
                (*resource::FEE_MODERATE_BURDEN_PEER).clone(),
                "oversize".to_owned()
            ),
            (
                (*resource::FEE_MALFORMED_REQUEST).clone(),
                "too many untrusted manifests".to_owned()
            ),
            (
                (*resource::FEE_MODERATE_BURDEN_PEER).clone(),
                "oversize".to_owned()
            ),
        ]
    );
}
#[test]
fn manifest_prequeue_admission_keeps_trusted_after_untrusted_and_charges_once() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    overlay.set_manifest_admission_policy(1, |serialized| match serialized {
        b"trusted" => ManifestAdmission::Trusted,
        b"reject" => ManifestAdmission::Reject,
        _ => ManifestAdmission::Untrusted,
    });
    let peer = peer(96, 96);
    let mut router = OverlayInboundRouter {
        overlay: &overlay,
        peer: &peer,
        ledger_data_deferred: false,
    };

    let _ = router.on_manifests(&TmManifests {
        list: vec![
            wire::TmManifest {
                stobject: b"untrusted-first".to_vec(),
            },
            wire::TmManifest {
                stobject: b"untrusted-skipped".to_vec(),
            },
            wire::TmManifest {
                stobject: b"trusted".to_vec(),
            },
            wire::TmManifest {
                stobject: b"reject".to_vec(),
            },
        ],
        ..Default::default()
    });

    let queued = overlay.queued_inbound().manifest_intake().take_all();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].0, peer.id());
    assert_eq!(
        queued[0]
            .1
            .list
            .iter()
            .map(|manifest| manifest.stobject.as_slice())
            .collect::<Vec<_>>(),
        vec![b"untrusted-first".as_slice(), b"trusted".as_slice()],
        "trusted manifests are retained even after untrusted work is skipped"
    );
    let charges = peer.charges();
    assert_eq!(charges.len(), 1, "one charge covers the skipped work");
    assert_eq!(charges[0].1, "too many untrusted manifests");
}

#[tokio::test(flavor = "current_thread")]
async fn inbound_endpoints_drop_excess_hops_and_cap_batch_size_peerfinder() {
    let overlay = Arc::new(OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay"));
    let secret = SecretKey::from_bytes([91u8; 32]);
    let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
    let peer = Arc::new(PeerImp::new(
        91,
        SocketAddr::new("127.0.0.1".parse().expect("ip"), 51235),
        public,
        "peer-91",
    ));
    peer.set_listener_check_state(true, true);
    peer.record_ledger(Uint256::from_u64(900), 900);
    peer.set_ledger_range(900, 900);
    peer.check_tracking(900);

    let mut router = OverlayInboundRouter {
        overlay: overlay.as_ref(),
        peer: &peer,
        ledger_data_deferred: false,
    };

    let mut endpoints_v2 = Vec::new();
    for index in 0..70u16 {
        endpoints_v2.push(wire::tm_endpoints::TmEndpointv2 {
            endpoint: format!("10.0.0.{}:{}", (index % 250) + 1, 5000 + index),
            hops: 1,
        });
    }
    endpoints_v2.push(wire::tm_endpoints::TmEndpointv2 {
        endpoint: "10.1.0.1:6000".to_owned(),
        hops: PEERFINDER_MAX_HOPS + 1,
    });

    let _ = router.on_endpoints(&TmEndpoints {
        version: 2,
        endpoints_v2,
    });

    let snapshot = overlay.queued_inbound_snapshot();
    assert_eq!(snapshot.endpoints.len(), 1);
    assert!(snapshot.endpoints[0].endpoints.len() <= PEERFINDER_MAX_ACCEPTED_ENDPOINTS);
    assert!(
        snapshot.endpoints[0]
            .endpoints
            .iter()
            .all(|endpoint| endpoint.hops <= PEERFINDER_MAX_HOPS + 1)
    );
    drop_overlay_safely(overlay);
}

#[tokio::test(flavor = "current_thread")]
async fn inbound_endpoints_rate_limit_and_dedupe_peerfinder() {
    let overlay = Arc::new(OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay"));
    let secret = SecretKey::from_bytes([92u8; 32]);
    let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
    let peer = Arc::new(PeerImp::new(
        92,
        SocketAddr::new("127.0.0.1".parse().expect("ip"), 51235),
        public,
        "peer-92",
    ));
    peer.set_listener_check_state(true, true);
    peer.record_ledger(Uint256::from_u64(901), 901);
    peer.set_ledger_range(901, 901);
    peer.check_tracking(901);

    let mut router = OverlayInboundRouter {
        overlay: overlay.as_ref(),
        peer: &peer,
        ledger_data_deferred: false,
    };

    let message = TmEndpoints {
        version: 2,
        endpoints_v2: vec![
            wire::tm_endpoints::TmEndpointv2 {
                endpoint: "10.0.0.1:51235".to_owned(),
                hops: 1,
            },
            wire::tm_endpoints::TmEndpointv2 {
                endpoint: "10.0.0.1:51235".to_owned(),
                hops: 1,
            },
            wire::tm_endpoints::TmEndpointv2 {
                endpoint: "[::]:51235".to_owned(),
                hops: 0,
            },
            wire::tm_endpoints::TmEndpointv2 {
                endpoint: "[::]:51236".to_owned(),
                hops: 0,
            },
        ],
    };

    let _ = router.on_endpoints(&message);
    let first = overlay.take_queued_inbound_snapshot();
    assert_eq!(first.endpoints.len(), 1);
    assert_eq!(first.endpoints[0].endpoints.len(), 2);
    assert!(first.endpoints[0].endpoints.iter().any(|endpoint| {
        endpoint.endpoint == SocketAddr::new(peer.remote_address().ip(), 51235)
    }));
    assert!(first.endpoints[0].endpoints.iter().any(|endpoint| {
        endpoint.endpoint == "10.0.0.1:51235".parse().expect("deduped endpoint")
    }));

    let _ = router.on_endpoints(&message);
    let second = overlay.queued_inbound_snapshot();
    assert!(second.endpoints.is_empty());
    drop_overlay_safely(overlay);
}

#[test]
fn endpoint_verification_rejects_private_loopback_and_zero_ports() {
    assert!(is_valid_peer_endpoint(
        "8.8.8.8:51235".parse().expect("public endpoint")
    ));
    assert!(!is_valid_peer_endpoint(
        "10.0.0.1:51235".parse().expect("private endpoint")
    ));
    assert!(!is_valid_peer_endpoint(
        "127.0.0.1:51235".parse().expect("loopback endpoint")
    ));
    assert!(!is_valid_peer_endpoint(
        "[::1]:51235".parse().expect("ipv6 loopback endpoint")
    ));
    assert!(!is_valid_peer_endpoint(
        "8.8.8.8:0".parse().expect("zero port endpoint")
    ));
}

#[test]
fn overlay_json_exposes_verify_endpoints_config_surface() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");

    assert!(!overlay.stats().verify_endpoints);
    match overlay.json() {
        JsonValue::Object(object) => {
            assert_eq!(
                object.get("verify_endpoints"),
                Some(&JsonValue::Bool(false))
            );
        }
        other => panic!("overlay json should be an object, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn inbound_neighbor_endpoint_requires_listener_check_before_acceptance() {
    let overlay = Arc::new(OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay"));
    let secret = SecretKey::from_bytes([93u8; 32]);
    let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
    let peer = Arc::new(PeerImp::new(
        93,
        SocketAddr::new("127.0.0.1".parse().expect("ip"), 51235),
        public,
        "peer-93",
    ));
    peer.set_listener_check_state(false, false);
    peer.record_ledger(Uint256::from_u64(902), 902);
    peer.set_ledger_range(902, 902);
    peer.check_tracking(902);

    let mut router = OverlayInboundRouter {
        overlay: overlay.as_ref(),
        peer: &peer,
        ledger_data_deferred: false,
    };

    let message = TmEndpoints {
        version: 2,
        endpoints_v2: vec![wire::tm_endpoints::TmEndpointv2 {
            endpoint: "[::]:51235".to_owned(),
            hops: 0,
        }],
    };

    let _ = router.on_endpoints(&message);
    assert!(overlay.take_queued_inbound_snapshot().endpoints.is_empty());

    let checked_peer = Arc::new(PeerImp::new(
        94,
        SocketAddr::new("127.0.0.1".parse().expect("ip"), 51235),
        public,
        "peer-94",
    ));
    checked_peer.set_listener_check_state(true, true);
    checked_peer.record_ledger(Uint256::from_u64(902), 902);
    checked_peer.set_ledger_range(902, 902);
    checked_peer.check_tracking(902);
    let mut checked_router = OverlayInboundRouter {
        overlay: overlay.as_ref(),
        peer: &checked_peer,
        ledger_data_deferred: false,
    };
    let _ = checked_router.on_endpoints(&message);
    let snapshot = overlay.take_queued_inbound_snapshot();
    assert_eq!(snapshot.endpoints.len(), 1);
    assert_eq!(snapshot.endpoints[0].endpoints.len(), 1);
    assert_eq!(
        snapshot.endpoints[0].endpoints[0].endpoint,
        SocketAddr::new(checked_peer.remote_address().ip(), 51235)
    );
    drop_overlay_safely(overlay);
}

#[test]
fn redirect_response_uses_filtered_discovered_endpoints_peerfinder() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let now = SystemTime::now();

    overlay.remember_redirect_endpoint(
        SocketAddr::new("10.0.0.1".parse().expect("ip"), 51235),
        0,
        now,
    );
    overlay.remember_redirect_endpoint(
        SocketAddr::new("10.0.0.2".parse().expect("ip"), 51235),
        1,
        now,
    );
    overlay.remember_redirect_endpoint(
        SocketAddr::new("10.0.0.2".parse().expect("ip"), 51236),
        1,
        now,
    );
    overlay.remember_redirect_endpoint(
        SocketAddr::new("10.0.0.3".parse().expect("ip"), 51235),
        PEERFINDER_MAX_HOPS + 1,
        now,
    );
    overlay.remember_redirect_endpoint(
        SocketAddr::new("10.0.0.4".parse().expect("ip"), 51235),
        1,
        now - PEERFINDER_LIVE_CACHE_TTL - Duration::from_secs(1),
    );
    for index in 6..14u8 {
        overlay.remember_redirect_endpoint(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, index)), 51235),
            1,
            now,
        );
    }

    let request = Request::builder()
        .version(http::Version::HTTP_11)
        .body(())
        .expect("request");
    let (_, wire) = overlay
        .make_redirect_response(
            &request,
            SocketAddr::new("10.0.0.5".parse().expect("ip"), 51235),
        )
        .expect("redirect response");
    let body_offset = wire
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .expect("header terminator");
    let body = std::str::from_utf8(&wire[body_offset..]).expect("utf8 body");
    let json: serde_json::Value = serde_json::from_str(body).expect("json body");
    let peers = json["peer-ips"].as_array().expect("peer-ips array");

    assert!(
        !peers
            .iter()
            .any(|peer| peer.as_str() == Some("10.0.0.1:51235"))
    );
    assert!(
        !peers
            .iter()
            .any(|peer| peer.as_str() == Some("10.0.0.3:51235"))
    );
    assert!(
        !peers
            .iter()
            .any(|peer| peer.as_str() == Some("10.0.0.4:51235"))
    );
    assert!(
        !peers
            .iter()
            .any(|peer| peer.as_str() == Some("10.0.0.5:51235"))
    );
    assert_eq!(
        peers
            .iter()
            .filter(|peer| peer
                .as_str()
                .is_some_and(|text| text.starts_with("10.0.0.2:")))
            .count(),
        1
    );
    assert!(peers.len() <= PEERFINDER_REDIRECT_ENDPOINT_COUNT);
}

#[test]
fn queued_inbound_snapshot_can_be_cleared() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    assert!(overlay.queued_inbound().manifest_intake().is_empty());
    overlay.clear_queued_inbound();
    assert!(overlay.queued_inbound_snapshot().transactions.is_empty());
}

mod relay_history_expiry {
    use super::super::{
        RELAY_HISTORY_EXPIRY_INTERVAL, RELAY_HISTORY_HOLD_TIME, RelayHistoryEntry, RelayKey,
        RelayKind, relay_history_entry,
    };
    use basics::base_uint::Uint256;
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    fn key(byte: u8) -> RelayKey {
        RelayKey {
            kind: RelayKind::Proposal,
            uid: Uint256::from([byte; 32]),
        }
    }

    fn aged(now: Instant, peer: u32) -> RelayHistoryEntry {
        let mut entry = RelayHistoryEntry {
            last_touched: Some(now - RELAY_HISTORY_HOLD_TIME - Duration::from_secs(1)),
            relayed_at: Some(now - RELAY_HISTORY_HOLD_TIME - Duration::from_secs(1)),
            ..RelayHistoryEntry::default()
        };
        entry.peers.insert(peer);
        entry
    }

    #[test]
    fn aged_entry_is_treated_as_absent_without_a_full_walk() {
        let now = Instant::now() + RELAY_HISTORY_HOLD_TIME * 2;
        let mut history = HashMap::new();
        history.insert(key(1), aged(now, 7));
        history.insert(key(2), aged(now, 8));
        // A walk ran just now, so this access must not walk again.
        let mut last_expiry = Some(now);
        let (entry, inserted) = relay_history_entry(&mut history, &mut last_expiry, key(1), now);
        assert!(inserted, "an aged entry must behave like a new HashRouter entry");
        assert!(entry.peers.is_empty());
        assert!(entry.relayed_at.is_none());
        // The other aged key is still resident until the amortized walk.
        assert!(history.contains_key(&key(2)));
    }

    #[test]
    fn live_entry_is_kept_and_walk_runs_once_per_interval() {
        let now = Instant::now() + RELAY_HISTORY_HOLD_TIME * 2;
        let mut history = HashMap::new();
        let mut live = RelayHistoryEntry {
            last_touched: Some(now - Duration::from_secs(10)),
            ..RelayHistoryEntry::default()
        };
        live.peers.insert(3);
        history.insert(key(1), live);
        history.insert(key(2), aged(now, 8));
        let mut last_expiry = Some(now - RELAY_HISTORY_EXPIRY_INTERVAL);
        let (entry, inserted) = relay_history_entry(&mut history, &mut last_expiry, key(1), now);
        assert!(!inserted);
        assert_eq!(entry.peers.len(), 1);
        assert!(!history.contains_key(&key(2)), "interval elapsed: aged keys are expired");
        assert_eq!(last_expiry, Some(now));
    }
}

fn crawl_setup() -> Setup {
    Setup {
        crawl_options: crate::overlay::CRAWL_OPTION_OVERLAY
            | crate::overlay::CRAWL_OPTION_SERVER_INFO,
        ..test_setup()
    }
}

fn json_object(value: &JsonValue) -> &BTreeMap<String, JsonValue> {
    match value {
        JsonValue::Object(object) => object,
        other => panic!("expected JSON object, got {other:?}"),
    }
}

#[test]
fn configure_connected_peer_records_handshake_software_version_and_crawl() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let mut headers = HeaderMap::new();
    headers.insert("User-Agent", "rippled-3.5.0".parse().expect("header"));
    headers.insert("Server", "xrpla-0.4.6".parse().expect("header"));
    headers.insert("Crawl", "public".parse().expect("header"));

    let inbound = inbound_peer(301, 31);
    overlay.configure_connected_peer(&inbound, &headers);
    assert_eq!(inbound.software_version().as_deref(), Some("rippled-3.5.0"));
    assert!(inbound.crawl_public());

    let outbound = peer(302, 32);
    headers.insert("Crawl", "private".parse().expect("header"));
    overlay.configure_connected_peer(&outbound, &headers);
    assert_eq!(outbound.software_version().as_deref(), Some("xrpla-0.4.6"));
    assert!(!outbound.crawl_public());
}

#[test]
fn crawl_reports_rippled_shaped_overlay_and_server_sections() {
    let overlay = OverlayImpl::new(crawl_setup(), Arc::new(TestHandoff)).expect("overlay");

    let public_peer = peer(311, 41);
    public_peer.set_software_version(Some("rippled-3.5.0".to_owned()));
    public_peer.set_crawl_public(true);
    public_peer.set_ledger_range(100, 200);
    let private_peer = inbound_peer(312, 42);
    private_peer.set_software_version(Some(protocol::get_full_version_string().to_owned()));
    assert!(overlay.activate(Arc::clone(&public_peer)));
    assert!(overlay.activate(Arc::clone(&private_peer)));

    let crawl = overlay.crawl_json();
    let body = json_object(&crawl);
    assert_eq!(body.get("version"), Some(&JsonValue::Unsigned(2)));

    // Without an app source, the server section still names the build,
    // using the bare version like rippled's server_info.build_version.
    let server = json_object(body.get("server").expect("server section"));
    assert_eq!(
        server.get("build_version"),
        Some(&JsonValue::String(env!("CARGO_PKG_VERSION").to_owned()))
    );

    let overlay_info = json_object(body.get("overlay").expect("overlay section"));
    let JsonValue::Array(active) = overlay_info.get("active").expect("active") else {
        panic!("active must be an array");
    };
    assert_eq!(active.len(), 2);
    let first = json_object(&active[0]);
    assert_eq!(
        first.get("public_key"),
        Some(&JsonValue::String(basics::base64::base64_encode(
            public_peer.node_public().as_bytes()
        )))
    );
    assert_eq!(
        first.get("type"),
        Some(&JsonValue::String("out".to_owned()))
    );
    assert_eq!(
        first.get("version"),
        Some(&JsonValue::String("rippled-3.5.0".to_owned()))
    );
    assert_eq!(
        first.get("ip"),
        Some(&JsonValue::String("127.0.0.1".to_owned()))
    );
    assert_eq!(
        first.get("port"),
        Some(&JsonValue::Unsigned(u64::from(
            public_peer.remote_address().port()
        )))
    );
    assert_eq!(
        first.get("complete_ledgers"),
        Some(&JsonValue::String("100-200".to_owned()))
    );

    let second = json_object(&active[1]);
    assert_eq!(
        second.get("type"),
        Some(&JsonValue::String("in".to_owned()))
    );
    assert_eq!(
        second.get("version"),
        Some(&JsonValue::String(format!(
            "quaxar-{}",
            env!("CARGO_PKG_VERSION")
        )))
    );
    assert!(
        second.get("ip").is_none(),
        "private peers hide their address"
    );
    assert!(second.get("complete_ledgers").is_none());
}

#[test]
fn crawl_server_section_filters_provider_output_like_rippled() {
    let overlay = OverlayImpl::new(crawl_setup(), Arc::new(TestHandoff)).expect("overlay");
    overlay.set_crawl_server_info_provider(|| {
        JsonValue::Object(BTreeMap::from([
            (
                "build_version".to_owned(),
                JsonValue::String(protocol::get_version_string().to_owned()),
            ),
            ("hostid".to_owned(), JsonValue::String("HOST".to_owned())),
            ("validation_quorum".to_owned(), JsonValue::Unsigned(28)),
            ("load_factor_fee_queue".to_owned(), JsonValue::Unsigned(256)),
            (
                "load_factor_fee_escalation".to_owned(),
                JsonValue::Unsigned(256),
            ),
            (
                "validated_ledger".to_owned(),
                JsonValue::Object(BTreeMap::from([
                    ("seq".to_owned(), JsonValue::Unsigned(7)),
                    ("base_fee".to_owned(), JsonValue::Unsigned(10)),
                    ("reserve_base_xrp".to_owned(), JsonValue::Unsigned(1)),
                    ("reserve_inc_xrp".to_owned(), JsonValue::Unsigned(1)),
                ])),
            ),
        ]))
    });

    let server = overlay.crawl_server_info();
    let server = json_object(&server);
    assert_eq!(
        server.get("build_version"),
        Some(&JsonValue::String(env!("CARGO_PKG_VERSION").to_owned()))
    );
    for removed in [
        "hostid",
        "validation_quorum",
        "load_factor_fee_queue",
        "load_factor_fee_escalation",
    ] {
        assert!(server.get(removed).is_none(), "{removed} must be filtered");
    }
    let validated = json_object(server.get("validated_ledger").expect("validated"));
    assert_eq!(validated.get("seq"), Some(&JsonValue::Unsigned(7)));
    assert_eq!(validated.len(), 1);
}

#[test]
fn crawl_http_reply_carries_server_header_and_json_body() {
    let overlay = OverlayImpl::new(crawl_setup(), Arc::new(TestHandoff)).expect("overlay");
    let request = Request::builder().uri("/crawl").body(()).expect("request");
    let wire = overlay
        .crawl_response_wire(&request)
        .expect("crawl enabled");
    let text = String::from_utf8(wire).expect("utf8");
    let (head, body) = text.split_once("\r\n\r\n").expect("header terminator");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        head.lines().any(|line| line
            .eq_ignore_ascii_case(&format!("server: quaxar-{}", env!("CARGO_PKG_VERSION")))),
        "{head}"
    );
    let parsed: serde_json::Value = serde_json::from_str(body).expect("json body");
    assert_eq!(parsed["version"], 2);
    assert_eq!(parsed["server"]["build_version"], env!("CARGO_PKG_VERSION"));

    let disabled = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    assert!(disabled.crawl_response_wire(&request).is_none());
}

#[test]
fn redirect_reply_advertises_full_version_in_server_header() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let request = Request::builder().uri("/").body(()).expect("request");
    let (response, _) = overlay
        .make_redirect_response(
            &request,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)), 51235),
        )
        .expect("redirect");
    assert_eq!(
        response.headers()["Server"],
        format!("quaxar-{}", env!("CARGO_PKG_VERSION")).as_str()
    );
}

/// rippled signs the handshake with `Application::nodeIdentity`; a configured
/// identity must be the key this overlay advertises.
#[test]
fn configured_node_identity_is_the_handshake_key() {
    let secret = SecretKey::from_bytes([7u8; 32]);
    let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
    let overlay = OverlayImpl::new(
        Setup {
            node_identity: Some((public, secret)),
            ..test_setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    assert_eq!(overlay.identity.public_key(), public);
}

#[test]
fn cluster_report_times_use_rippled_net_clock() {
    let net = 800_000_000_u32;
    assert_eq!(
        super::net_clock_seconds(super::cluster_report_time(net)),
        net
    );
    assert_eq!(
        super::cluster_report_time(0),
        SystemTime::UNIX_EPOCH + Duration::from_secs(946_684_800),
        "NetClock's epoch is 2000-01-01"
    );
}

/// rippled `NetworkOPsImp::processClusterTimer`.
#[test]
fn cluster_timer_records_own_report_like_rippled() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    assert!(!overlay.process_cluster_timer(), "no cluster configured");

    let member = derive_public_key(KeyType::Secp256k1, &SecretKey::from_bytes([9u8; 32]))
        .expect("public key");
    overlay
        .cluster()
        .update(member, "peer", 0, SystemTime::UNIX_EPOCH);
    overlay.set_local_load_fee_provider(|| 512);
    overlay.set_validated_ledger_status_provider(|| Some((100, Duration::from_secs(10))));

    assert!(overlay.process_cluster_timer());
    let own = overlay.identity.public_key();
    let mut own_fee = None;
    overlay.cluster().for_each(|node| {
        if node.identity() == own {
            own_fee = Some(node.load_fee());
        }
    });
    assert_eq!(
        own_fee,
        Some(512),
        "local fee while the validated ledger is fresh"
    );

    let stale = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    stale
        .cluster()
        .update(member, "peer", 0, SystemTime::UNIX_EPOCH);
    stale.set_local_load_fee_provider(|| 512);
    stale.set_validated_ledger_status_provider(|| Some((100, Duration::from_secs(5 * 60))));
    assert!(stale.process_cluster_timer());
    let own = stale.identity.public_key();
    let mut own_fee = None;
    stale.cluster().for_each(|node| {
        if node.identity() == own {
            own_fee = Some(node.load_fee());
        }
    });
    assert_eq!(
        own_fee,
        Some(0),
        "0 once the validated ledger is over 4 minutes old"
    );
}

#[tokio::test]
async fn listener_drops_connections_once_the_peer_port_is_full() {
    // rippled ServerHandler::onAccept: `++count_[port]`, refuse when
    // `c >= port.limit`. With `limit = 2` one handshake may be pending.
    let overlay = Arc::new(OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay"));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("listener");
    let endpoint = listener.local_addr().expect("listener endpoint");
    let acceptor = OverlayAcceptor {
        listener: Arc::new(listener),
        acceptor: Arc::new(
            openssl::ssl::SslAcceptor::mozilla_intermediate(openssl::ssl::SslMethod::tls())
                .expect("ssl acceptor")
                .build(),
        ),
        port_limit: crate::PortConnectionLimit::new(2),
    };
    let accept_once = || {
        let overlay = Arc::clone(&overlay);
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            overlay
                .run_listener_once(&acceptor, overlay.stop_receiver())
                .await
        })
    };

    let first = accept_once();
    let _first_client = tokio::net::TcpStream::connect(endpoint)
        .await
        .expect("first client");
    first.await.expect("first join").expect("first accept");
    assert_eq!(acceptor.port_limit.count(), 1);

    let second = accept_once();
    let mut second_client = tokio::net::TcpStream::connect(endpoint)
        .await
        .expect("second client");
    second.await.expect("second join").expect("second accept");
    let mut byte = [0_u8; 1];
    let read = timeout(Duration::from_secs(1), second_client.read(&mut byte))
        .await
        .expect("the full port closes the connection at once");
    assert!(
        matches!(read, Ok(0) | Err(_)),
        "second connection is dropped"
    );
    assert_eq!(acceptor.port_limit.count(), 1);
    assert_eq!(
        *overlay
            .session_tasks
            .active
            .lock()
            .expect("overlay session task lock"),
        1,
        "only the first connection is handled"
    );
    overlay.signal_stop();
}

// === rippled 3.5.0 overlay hardening (1571eeb04c, b93a7249f2, 4ac50000b8, ebc499e908) ===

#[test]
fn rejected_messages_are_charged_as_rippled_3_5_0_charges_them() {
    use crate::ProtocolMessageType as Mt;
    use crate::message::MessageRejection as Rejection;
    let charge =
        |message_type: Mt, reason| super::rejected_message_charge(message_type as u16, reason);

    // Older releases relay these as received, so the sender may be honest.
    for message_type in [
        Mt::MtValidation,
        Mt::MtProposeLedger,
        Mt::MtGetLedger,
        Mt::MtLedgerData,
    ] {
        for reason in [
            Rejection::Oversized,
            Rejection::TooManyEntries,
            Rejection::TooManyUnknownFields,
        ] {
            assert_eq!(
                charge(message_type, reason).0.cost(),
                1,
                "{message_type:?} {reason:?}"
            );
        }
    }
    // (12288 - 16) * 8 + 1000 + 400.
    assert_eq!(
        charge(Mt::MtGetObjects, Rejection::TooManyEntries).0.cost(),
        99_576
    );
    assert_eq!(
        charge(Mt::MtEndpoints, Rejection::TooManyEntries).0.cost(),
        400
    );
    assert_eq!(
        charge(Mt::MtManifests, Rejection::EntryTooSmall).0.cost(),
        400
    );
    assert_eq!(
        charge(Mt::MtSquelch, Rejection::RepeatedSingularField)
            .0
            .cost(),
        400
    );
    assert_eq!(
        charge(Mt::MtPing, Rejection::TooManyUnknownFields).0.cost(),
        400
    );
    assert_eq!(
        charge(Mt::MtTransaction, Rejection::Oversized).0.cost(),
        150
    );
    assert_eq!(
        charge(Mt::MtCluster, Rejection::NotFromCluster).0.cost(),
        150
    );
    assert_eq!(
        charge(Mt::MtManifests, Rejection::OverConfiguredSize)
            .0
            .cost(),
        1
    );
    assert_eq!(
        charge(Mt::MtCluster, Rejection::NotFromCluster).1,
        "unknown cluster"
    );
}

#[test]
fn unknown_and_rejected_frames_are_counted_and_charged() {
    use crate::session::PeerSessionHooks;
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let peer = peer(101, 101);
    let hooks = super::OverlayPeerSessionHooks::new(overlay.clone_for_tasks());

    hooks.on_message_unknown(&peer, 999, 40);
    hooks.on_skipped_bytes(&peer, 60);
    hooks.on_message_rejected(
        &peer,
        crate::ProtocolMessageType::MtEndpoints as u16,
        crate::message::RejectedSize {
            received: 5,
            wire: 200_000,
            uncompressed: 200_000,
        },
        crate::message::MessageRejection::Oversized,
    );

    let charges = peer.charges();
    assert_eq!(charges.len(), 2);
    assert_eq!(charges[0].0, *resource::FEE_USELESS_DATA);
    assert_eq!(charges[0].1, "unknown type");
    assert_eq!(charges[1].0, *resource::FEE_USELESS_DATA);
    assert_eq!(charges[1].1, "oversized message");

    let unknown = &overlay.traffic.counts()[&TrafficCategory::Unknown];
    assert_eq!(unknown.messages_in.load(Ordering::Relaxed), 2);
    assert_eq!(unknown.bytes_in.load(Ordering::Relaxed), 40 + 60 + 5);
}

#[test]
fn a_squelch_with_an_out_of_range_duration_is_charged_but_one_past_the_cap_is_not() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let peer = peer(102, 102);
    let mut router = OverlayInboundRouter {
        overlay: &overlay,
        peer: &peer,
        ledger_data_deferred: false,
    };
    let validator = |seed: u8| {
        derive_public_key(KeyType::Ed25519, &SecretKey::from_bytes([seed; 32])).expect("validator")
    };
    let squelch = |key: PublicKey, duration: u32| crate::message::TmSquelch {
        squelch: true,
        validator_pub_key: key.as_bytes().to_vec(),
        squelch_duration: Some(duration),
    };

    let _ = router.on_squelch(&squelch(validator(1), 10));
    let charges = peer.charges();
    assert_eq!(charges.len(), 1);
    assert_eq!(charges[0].0, *resource::FEE_INVALID_DATA);
    assert_eq!(charges[0].1, "squelch duration");

    let _ = router.on_squelch(&squelch(validator(2), 300));
    assert_eq!(peer.charges().len(), 1);
    assert!(peer.is_squelched(validator(2)));

    let _ = router.on_squelch(&crate::message::TmSquelch {
        squelch: true,
        validator_pub_key: vec![1, 2, 3],
        squelch_duration: Some(300),
    });
    let charges = peer.charges();
    assert_eq!(charges.len(), 2);
    assert_eq!(charges[1].0, *resource::FEE_INVALID_DATA);
    assert_eq!(charges[1].1, "squelch bad pubkey");
}

#[test]
fn a_cluster_load_source_cost_is_clamped_to_the_int_range() {
    assert_eq!(super::load_source_balance(5), 5);
    assert_eq!(
        super::load_source_balance(i32::MAX as u32),
        i64::from(i32::MAX)
    );
    assert_eq!(super::load_source_balance(u32::MAX), i64::from(i32::MAX));
}

// rippled 3.5.0 d58e19e42a: validations are admitted by the key of their raw
// bytes before parsing. A copy of bytes flagged bad is reported so the
// sender can be charged, and a copy of a relayed validation reaches the
// squelch slots under the signer recorded at relay time.
#[test]
fn validation_bytes_are_admitted_before_parsing_and_bad_copies_are_reported() {
    let overlay = OverlayImpl::new(test_setup(), Arc::new(TestHandoff)).expect("overlay");
    let first = peer(1, 41);
    let second = peer(2, 42);
    overlay.activate(first.clone());
    overlay.activate(second.clone());

    let bad = Uint256::from_u64(201);
    assert_eq!(
        overlay.admit_validation_bytes(bad, first.id()),
        ValidationSourceAdmission::New
    );
    overlay.flag_validation_bad(bad);
    assert_eq!(
        overlay.admit_validation_bytes(bad, second.id()),
        ValidationSourceAdmission::DuplicateOfBad
    );

    let good = Uint256::from_u64(202);
    let signer = validator(110);
    assert_eq!(
        overlay.admit_validation_bytes(good, first.id()),
        ValidationSourceAdmission::New
    );
    assert_eq!(
        overlay.admit_validation_bytes(good, first.id()),
        ValidationSourceAdmission::Duplicate
    );
    overlay.relay_validation(TmValidation::default(), good, signer);
    assert_eq!(
        overlay.admit_validation_bytes(good, second.id()),
        ValidationSourceAdmission::Duplicate
    );
}

#[test]
fn min_validation_bytes_matches_rippled() {
    assert_eq!(MIN_VALIDATION_BYTES, 50);
}
