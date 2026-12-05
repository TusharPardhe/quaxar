use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use basics::base_uint::Uint256;
use http::Request;
use overlay::inbound::LedgerDataIngressDisposition;
use overlay::{
    Clock, ConnectAttemptError, ConnectionStep, Handoff, ManualClock, Message, Overlay,
    OverlayHandoff, OverlayImpl, OverlayInboundHandler, Peer, PeerImp, PeerSet, ProtocolMessage,
    ProtocolPayload, QueuedOverlayInboundHandler, Setup, SimplePeerSet, SlotState, TmLedgerData,
    TmPing, TmProposeSet, TmTransaction,
};
use protocol::{JsonValue, KeyType, PublicKey, SecretKey, derive_public_key};
use rcgen::generate_simple_self_signed;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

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

fn install_test_crypto_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

fn setup() -> Setup {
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
        reduce_relay_wait: Duration::from_secs(0),
        vp_reduce_relay_max_selected_peers: 3,
        ..Default::default()
    }
}

fn server_config() -> Arc<rustls::ServerConfig> {
    install_test_crypto_provider();

    let certified_key =
        generate_simple_self_signed(vec!["localhost".to_owned()]).expect("self-signed certificate");
    let cert = CertificateDer::from(certified_key.cert.der().to_vec());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certified_key.key_pair.serialize_der(),
    ));
    Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .expect("server tls config"),
    )
}

fn server_acceptor() -> Arc<openssl::ssl::SslAcceptor> {
    use basics::net::make_ssl_context::anonymous_tls_identity_der;
    use openssl::pkey::PKey;
    use openssl::ssl::{SslAcceptor, SslMethod, SslVerifyMode};
    use openssl::x509::X509;

    install_test_crypto_provider();
    let identity = anonymous_tls_identity_der().expect("anonymous identity");
    let mut builder = SslAcceptor::mozilla_intermediate(SslMethod::tls()).expect("ssl acceptor");
    let cert = X509::from_der(identity.certificate_der()).expect("certificate");
    builder.set_certificate(&cert).expect("set certificate");
    let key = PKey::private_key_from_pkcs8(identity.private_key_pkcs8_der()).expect("private key");
    builder.set_private_key(&key).expect("set private key");
    builder.set_verify(SslVerifyMode::NONE);
    Arc::new(builder.build())
}

fn public_key(seed: u8) -> PublicKey {
    let secret = SecretKey::from_bytes([seed; 32]);
    derive_public_key(KeyType::Secp256k1, &secret).expect("public key")
}

fn peer(id: u32, seed: u8) -> Arc<PeerImp> {
    PeerImp::new(
        id,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5000 + id as u16),
        public_key(seed),
        format!("peer-{id}"),
    )
}

#[test]
fn proposal_runtime_matches_slot_and_squelch_flow() {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(Duration::from_secs(1_000)));
    let overlay = OverlayImpl::with_clock(setup(), Arc::new(TestHandoff), clock).expect("overlay");
    let validator = public_key(99);

    let peers = [peer(1, 11), peer(2, 12), peer(3, 13), peer(4, 14)];
    for peer in &peers {
        overlay.activate(Arc::clone(peer));
    }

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

    // Rippled counts a peer toward a validator slot only when that peer
    // delivers a message we already relayed (OverlayImpl.cpp:1960-1966,
    // PeerImp.cpp onPropose). Relay each uid once, then admit it as an
    // inbound duplicate from every peer so each peer's slot count advances.
    for uid in 1..=25u64 {
        overlay.relay_proposal(proposal.clone(), Uint256::from_u64(uid), validator);
        for peer in &peers {
            overlay.admit_proposal_source(Uint256::from_u64(uid), validator, peer.id());
        }
    }

    assert_eq!(overlay.slot_state(validator), Some(SlotState::Selected));
    let squelched = peers
        .iter()
        .filter(|peer| {
            peer.queued_messages()
                .into_iter()
                .any(|message| matches!(message.protocol().payload, ProtocolPayload::Squelch(_)))
        })
        .count();
    assert_eq!(
        squelched, 1,
        "selection of 3 of 4 peers must squelch exactly one"
    );
}

#[test]
fn tx_reduce_relay_matches_disabled_send_and_enabled_queue_split() {
    let overlay = OverlayImpl::new(setup(), Arc::new(TestHandoff)).expect("overlay");
    let disabled = peer(1, 21);
    let enabled_a = peer(2, 22);
    let enabled_b = peer(3, 23);
    disabled.set_tx_reduce_relay_enabled(false);
    enabled_a.set_tx_reduce_relay_enabled(true);
    enabled_b.set_tx_reduce_relay_enabled(true);
    overlay.activate(Arc::clone(&disabled));
    overlay.activate(Arc::clone(&enabled_a));
    overlay.activate(Arc::clone(&enabled_b));

    overlay.relay_transaction(
        Uint256::from_u64(88),
        Some(TmTransaction {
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
}

#[test]
fn tx_metrics_surface_cpp_runtime_keys() {
    let overlay = OverlayImpl::new(setup(), Arc::new(TestHandoff)).expect("overlay");
    let peer = peer(7, 31);
    overlay.activate(peer);

    overlay.broadcast(&overlay::ProtocolMessage::new(
        ProtocolPayload::Transaction(TmTransaction {
            raw_transaction: vec![9; 64],
            status: 1,
            receive_timestamp: None,
            deferred: None,
        }),
    ));

    let JsonValue::Object(object) = overlay.tx_metrics() else {
        panic!("expected object");
    };
    assert!(object.contains_key("txr_tx_cnt"));
    assert!(object.contains_key("txr_selected_cnt"));
}

#[test]
fn activation_applies_runtime_membership_flags() {
    let overlay = OverlayImpl::new(setup(), Arc::new(TestHandoff)).expect("overlay");
    let reserved = peer(8, 41);
    let clustered = peer(9, 42);

    overlay
        .reservations()
        .insert_or_assign(overlay::PeerReservation {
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
fn activation_enforces_peer_limit_but_allows_reserved_or_cluster_bypass() {
    let overlay = OverlayImpl::new(
        Setup {
            ip_limit: 32,
            peer_limit: 1,
            peer_limit_in: Some(0),
            peer_limit_out: Some(1),
            ..setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    let first = peer(11, 44);
    let second = peer(12, 45);
    let reserved = peer(13, 46);
    let clustered = peer(14, 47);

    assert!(overlay.activate(Arc::clone(&first)));
    assert!(!overlay.activate(Arc::clone(&second)));

    overlay
        .reservations()
        .insert_or_assign(overlay::PeerReservation {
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
    // rippled e302e4eeed: the reported total is the sum of the explicit
    // directional budgets, while enforcement still runs on those budgets.
    assert_eq!(overlay.peer_limits().max_peers, 1);
    assert_eq!(overlay.peer_limits().inbound_max, 0);
    assert_eq!(overlay.peer_limits().outbound_max, 1);
    assert_eq!(overlay.size(), 3);
    assert!(overlay.find_peer_by_short_id(second.id()).is_none());
}

#[test]
fn refresh_membership_state_evicts_excess_unreserved_peers_after_owner_source_change() {
    let overlay = OverlayImpl::new(
        Setup {
            peer_limit: 1,
            peer_limit_in: Some(0),
            peer_limit_out: Some(1),
            ..setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");
    let external = Arc::new(overlay::PeerReservationTable::default());
    let first = peer(15, 48);
    let reserved = peer(16, 49);

    external.insert_or_assign(overlay::PeerReservation {
        node_public: reserved.node_public(),
        description: "wallet-backed".to_owned(),
    });
    overlay.set_peer_reservation_source(external.clone());

    assert!(overlay.activate(Arc::clone(&first)));
    assert!(overlay.activate(Arc::clone(&reserved)));
    assert_eq!(overlay.size(), 2);

    assert!(external.erase(reserved.node_public()).is_some());
    overlay.refresh_membership_state();

    assert_eq!(overlay.size(), 1);
    assert!(overlay.find_peer_by_short_id(first.id()).is_some());
    assert!(overlay.find_peer_by_short_id(reserved.id()).is_none());
}

#[test]
fn check_tracking_diverged_then_converged_range_behavior() {
    let overlay = OverlayImpl::new(setup(), Arc::new(TestHandoff)).expect("overlay");
    let tracked = peer(10, 43);
    tracked.record_ledger(Uint256::from_u64(10), 200);
    tracked.set_ledger_range(200, 200);
    overlay.activate(Arc::clone(&tracked));

    assert!(tracked.has_range(200, 200));
    overlay.check_tracking(400);
    assert!(!tracked.has_range(200, 200));

    overlay.check_tracking(210);
    assert!(tracked.has_range(200, 200));
}

#[test]
fn peer_set_add_peers_score_order_and_duplicate_suppression() {
    let first: Arc<dyn Peer> = peer(1, 51);
    let second: Arc<dyn Peer> = peer(2, 52);
    let third: Arc<dyn Peer> = peer(3, 53);
    let peer_set = SimplePeerSet::new(vec![
        Arc::clone(&third),
        Arc::clone(&first),
        Arc::clone(&second),
    ]);

    let mut added = Vec::new();
    peer_set.add_peers(2, &mut |peer| peer.id() != 1, &mut |peer| {
        added.push(peer.id())
    });
    {
        let mut s = added.clone();
        s.sort();
        assert_eq!(s, vec![2, 3]);
    }

    let mut second_pass = Vec::new();
    peer_set.add_peers(3, &mut |_| true, &mut |peer| second_pass.push(peer.id()));
    assert_eq!(second_pass, vec![1]);
}

#[test]
fn deactivate_clears_relay_history_and_counts_disconnects() {
    let overlay = OverlayImpl::new(setup(), Arc::new(TestHandoff)).expect("overlay");
    let validator = public_key(77);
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
    let uid = Uint256::from_u64(99);
    let first_peer = peer(5, 61);

    overlay.activate(Arc::clone(&first_peer));
    assert!(
        overlay
            .relay_proposal(proposal.clone(), uid, validator)
            .is_empty()
    );
    assert_eq!(first_peer.queued_messages().len(), 1);

    overlay.on_peer_deactivate(first_peer.id());
    assert_eq!(overlay.peer_disconnect(), 1);
    assert_eq!(overlay.size(), 0);

    let second_peer = peer(5, 61);
    overlay.activate(Arc::clone(&second_peer));

    // Rippled HashRouter::shouldRelay keeps the original suppression key
    // silenced for the relay window (HashRouter.cpp:110-120), so a reconnected
    // peer does not receive the already-relayed proposal.
    assert!(
        overlay
            .relay_proposal(proposal.clone(), uid, validator)
            .is_empty()
    );
    assert_eq!(second_peer.queued_messages().len(), 0);

    // A fresh suppression key reaches the reconnected peer.
    let next_uid = Uint256::from_u64(100);
    assert!(
        overlay
            .relay_proposal(proposal, next_uid, validator)
            .is_empty()
    );
    assert_eq!(second_peer.queued_messages().len(), 1);
}

#[tokio::test]
async fn listener_runtime_honors_overlay_stop_signal() {
    let overlay = OverlayImpl::new(
        Setup {
            server_config: Some(server_config()),
            server_ssl_acceptor: Some(server_acceptor()),
            ..setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("listener");
    let acceptor = overlay.bind(listener).expect("acceptor");
    let task = overlay.spawn_listener(acceptor);

    overlay.signal_stop();

    let result = timeout(Duration::from_secs(1), task)
        .await
        .expect("listener task must stop")
        .expect("listener join should succeed");
    assert!(result.is_ok());
    assert!(overlay.is_stopping());
    std::thread::spawn(move || drop(overlay))
        .join()
        .expect("overlay drop");
}

#[tokio::test]
async fn listener_runtime_honors_overlay_stop_signal_during_tls_handshake() {
    let overlay = OverlayImpl::new(
        Setup {
            server_config: Some(server_config()),
            server_ssl_acceptor: Some(server_acceptor()),
            ..setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("overlay");

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("listener");
    let endpoint = listener.local_addr().expect("listener address");
    let acceptor = overlay.bind(listener).expect("acceptor");
    let task = overlay.spawn_listener(acceptor);

    let _client = TcpStream::connect(endpoint)
        .await
        .expect("client must connect");
    tokio::time::sleep(Duration::from_millis(50)).await;

    overlay.signal_stop();

    let result = timeout(Duration::from_secs(1), task)
        .await
        .expect("listener task must stop")
        .expect("listener join should succeed");
    assert!(result.is_ok());
    assert!(overlay.is_stopping());
    std::thread::spawn(move || drop(overlay))
        .join()
        .expect("overlay drop");
}

#[tokio::test]
async fn outbound_connect_runtime_honors_overlay_stop_signal() {
    let overlay = OverlayImpl::new(setup(), Arc::new(TestHandoff)).expect("overlay");

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("listener");
    let endpoint = listener.local_addr().expect("listener address");
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_socket, _remote_address) = listener.accept().await.expect("accept");
        let _ = accepted_tx.send(());
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let task = tokio::spawn(overlay.connect(endpoint));
    accepted_rx.await.expect("server must accept");
    overlay.signal_stop();

    let result = timeout(Duration::from_secs(1), task)
        .await
        .expect("connect task must stop")
        .expect("connect join should succeed");

    match result {
        Err(ConnectAttemptError::Timeout(ConnectionStep::ShutdownStarted)) => {}
        other => panic!("expected shutdown cancellation, got {other:?}"),
    }

    server.abort();
    assert!(overlay.is_stopping());
    std::thread::spawn(move || drop(overlay))
        .join()
        .expect("overlay drop");
}

#[tokio::test]
async fn overlay_peer_round_trip_activates_both_sides() {
    let listener_overlay = OverlayImpl::new(
        Setup {
            server_config: Some(server_config()),
            server_ssl_acceptor: Some(server_acceptor()),
            ..setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("listener overlay");
    let client_overlay = OverlayImpl::new(setup(), Arc::new(TestHandoff)).expect("client overlay");

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("listener");
    let endpoint = listener.local_addr().expect("listener address");
    let acceptor = listener_overlay.bind(listener).expect("acceptor");
    let task = listener_overlay.spawn_listener(acceptor);

    let result = client_overlay
        .connect(endpoint)
        .await
        .expect("connect should succeed");
    assert_eq!(result.response.status().as_u16(), 101);

    timeout(Duration::from_secs(1), async {
        while listener_overlay.size() == 0 || client_overlay.size() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("peer activation should complete");

    let client_peer = client_overlay
        .active_peers()
        .into_iter()
        .next()
        .expect("client peer should activate");
    let listener_peer = listener_overlay
        .active_peers()
        .into_iter()
        .next()
        .expect("listener peer should activate");

    assert_ne!(client_peer.node_public(), listener_peer.node_public());

    listener_overlay.signal_stop();
    let stop_result = timeout(Duration::from_secs(1), task)
        .await
        .expect("listener task must stop")
        .expect("listener join should succeed");
    assert!(stop_result.is_ok());
}

#[tokio::test]
async fn outbound_connect_reports_service_unavailable_when_listener_peer_limit_is_full() {
    let listener_overlay = OverlayImpl::new(
        Setup {
            server_config: Some(server_config()),
            server_ssl_acceptor: Some(server_acceptor()),
            peer_limit: 2,
            peer_limit_in: Some(1),
            peer_limit_out: Some(1),
            ..setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("listener overlay");
    let client_overlay = OverlayImpl::new(setup(), Arc::new(TestHandoff)).expect("client overlay");

    assert!(listener_overlay.activate(PeerImp::new_with_inbound(
        17,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5017),
        true,
        public_key(50),
        "inbound-peer-17",
    )));
    // Register a known redirect endpoint so the 503 response includes peer-ips
    listener_overlay.remember_redirect_endpoint(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100)), 5017),
        1,
        std::time::SystemTime::now(),
    );

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("listener");
    let endpoint = listener.local_addr().expect("listener address");
    let acceptor = listener_overlay.bind(listener).expect("acceptor");
    let task = listener_overlay.spawn_listener(acceptor);

    let result = client_overlay.connect(endpoint).await;
    match result {
        Err(ConnectAttemptError::Redirect(peers)) => {
            assert_eq!(peers.len(), 1);
            assert_eq!(
                peers[0],
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100)), 5017)
            );
        }
        other => panic!("expected redirect response, got {other:?}"),
    }
    assert_eq!(listener_overlay.size(), 1);

    listener_overlay.signal_stop();
    let stop_result = timeout(Duration::from_secs(1), task)
        .await
        .expect("listener task must stop")
        .expect("listener join should succeed");
    assert!(stop_result.is_ok());
    std::thread::spawn(move || drop(listener_overlay))
        .join()
        .expect("overlay drop");
    std::thread::spawn(move || drop(client_overlay))
        .join()
        .expect("client overlay drop");
}

#[test]
fn deferred_ledger_data_has_no_global_peer_cap_and_retries_31_32_33_without_loss() {
    let handler = QueuedOverlayInboundHandler::default();
    let attempts = Arc::new(AtomicUsize::new(0));
    handler.set_ledger_data_router(Box::new({
        let attempts = Arc::clone(&attempts);
        move |_, _| {
            if attempts.fetch_add(1, Ordering::AcqRel) < 33 {
                LedgerDataIngressDisposition::Deferred
            } else {
                LedgerDataIngressDisposition::Delivered
            }
        }
    }));

    let peers = (1..=33)
        .map(|id| peer(90 + id, 90 + id as u8))
        .collect::<Vec<_>>();
    // Production derives the aggregate deferred-frame envelope from the
    // configured active-session count (OverlayImpl::with_clock_and_inbound_handler).
    // Without this, the fixture-wide default admits a single frame.
    handler.set_deferred_ledger_data_session_limit(peers.len());
    for peer in &peers {
        assert_eq!(
            handler.on_ledger_data(peer, TmLedgerData::default()),
            LedgerDataIngressDisposition::Deferred,
            "peer {} retains its sole matching frame without a global paused-peer eviction",
            peer.id()
        );
        assert!(!peer.disconnect_requested());
    }
    for peer in &peers {
        assert!(
            !handler.retry_deferred_ledger_data(peer.id()),
            "retry must hand the original frame to the admission route exactly once"
        );
    }
    assert_eq!(attempts.load(Ordering::Acquire), 66);
}

#[test]
fn duplicate_deferred_ledger_data_is_dropped_without_replacing_the_retained_frame() {
    let handler = QueuedOverlayInboundHandler::default();
    let peer = peer(124, 124);
    let attempts = Arc::new(AtomicUsize::new(0));
    handler.set_ledger_data_router(Box::new({
        let attempts = Arc::clone(&attempts);
        move |_, _| {
            attempts.fetch_add(1, Ordering::AcqRel);
            LedgerDataIngressDisposition::Deferred
        }
    }));

    assert_eq!(
        handler.on_ledger_data(&peer, TmLedgerData::default()),
        LedgerDataIngressDisposition::Deferred
    );
    assert_eq!(
        handler.on_ledger_data(&peer, TmLedgerData::default()),
        LedgerDataIngressDisposition::Delivered,
        "a duplicate cannot replace the session-owned frame"
    );
    assert!(
        !peer.disconnect_requested(),
        "the duplicate must be dropped so control traffic remains live"
    );
    assert_eq!(
        attempts.load(Ordering::Acquire),
        1,
        "the duplicate is dropped before Worker 2 admission"
    );

    handler.discard_deferred_ledger_data(peer.id());
    assert!(
        !handler.retry_deferred_ledger_data(peer.id()),
        "terminal release leaves no deferred frame or lease"
    );
}

#[test]
fn reply_traffic_is_refused_by_the_busy_check_at_drop_send_queue_without_disconnect() {
    // rippled does not serve TMGetLedger/TMGetObjectByHash once
    // sendQueue_.size() >= kDropSendQueue (192); the peer stays connected.
    // The refusal is the serving side's `isSendQueueBusy` check (rippled
    // d160d1f9cb). `send` itself queues a reply, as rippled's does.
    let peer = peer(126, 126);
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let (stop, _stop_rx) = tokio::sync::watch::channel(false);
    let (_pending, depth, _bytes) = peer.attach_session(sender, stop);
    let reply = || {
        Message::new(
            ProtocolMessage::new(ProtocolPayload::LedgerData(TmLedgerData {
                ledger_hash: Uint256::from_u64(7).data().to_vec(),
                ledger_seq: 7,
                ..TmLedgerData::default()
            })),
            None,
        )
    };
    for _ in 0..191 {
        peer.send(reply());
    }
    assert!(!peer.is_send_queue_busy());
    peer.send(reply());
    assert_eq!(depth.load(Ordering::Acquire), 192);
    assert!(peer.is_send_queue_busy(), "kDropSendQueue messages is busy");
    assert!(
        !peer.is_send_queue_over_bytes(),
        "a candidate set is still served"
    );
    peer.send(reply());
    assert_eq!(depth.load(Ordering::Acquire), 193, "send does not shed");
    assert!(!peer.disconnect_requested());
}

#[test]
fn active_send_queue_is_unbounded_for_control_traffic_like_rippled_send_queue() {
    // rippled PeerImp::send pushes every message onto an unbounded sendQueue_;
    // only onTimer disconnects a peer whose queue stays >= kTargetSendQueue
    // for kSendqIntervals ticks. Disconnecting on a momentary burst dropped
    // every peer during a mainnet cold sync (2026-10-21).
    let peer = peer(125, 125);
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let (stop, _stop_rx) = tokio::sync::watch::channel(false);
    let (_pending, depth, bytes) = peer.attach_session(sender, stop);
    let large = Message::new(
        ProtocolMessage::new(ProtocolPayload::Transaction(TmTransaction {
            raw_transaction: vec![0xA5; 1024 * 1024],
            status: 1,
            receive_timestamp: None,
            deferred: None,
        })),
        None,
    );
    let large_bytes = large.get_buffer_size();
    peer.send(large);
    assert_eq!(depth.load(Ordering::Acquire), 1);
    assert_eq!(bytes.load(Ordering::Acquire), large_bytes);

    let ping = |sequence: u32| {
        Message::new(
            ProtocolMessage::new(ProtocolPayload::Ping(TmPing {
                r#type: 0,
                seq: Some(sequence),
                ping_time: None,
                net_time: None,
            })),
            None,
        )
    };
    for sequence in 1..=400 {
        peer.send(ping(sequence));
    }
    assert_eq!(
        depth.load(Ordering::Acquire),
        401,
        "control traffic past kDropSendQueue (192) is still queued"
    );
    assert!(bytes.load(Ordering::Acquire) > large_bytes);
    assert!(
        !peer.disconnect_requested(),
        "a send burst never disconnects; only the large-sendq timer does"
    );
}

/// rippled `PeerImp::json` reads `Network-ID` from the handshake headers it
/// kept, and the cluster `name_` captured at protocol start.
#[tokio::test]
async fn peer_json_reports_handshake_network_id_and_cluster_name() {
    let listener_secret = SecretKey::from_bytes([0x71; 32]);
    let listener_public =
        derive_public_key(KeyType::Secp256k1, &listener_secret).expect("listener key");
    let listener_overlay = OverlayImpl::new(
        Setup {
            server_config: Some(server_config()),
            server_ssl_acceptor: Some(server_acceptor()),
            node_identity: Some((listener_public, listener_secret)),
            network_id: Some(21_338),
            ..setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("listener overlay");
    let client_overlay = OverlayImpl::new(
        Setup {
            network_id: Some(21_338),
            ..setup()
        },
        Arc::new(TestHandoff),
    )
    .expect("client overlay");
    let cluster = Arc::new(overlay::Cluster::new());
    cluster.update(listener_public, "hub", 0, SystemTime::UNIX_EPOCH);
    client_overlay.set_cluster_source(cluster);

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("listener");
    let endpoint = listener.local_addr().expect("listener address");
    let acceptor = listener_overlay.bind(listener).expect("acceptor");
    let task = listener_overlay.spawn_listener(acceptor);

    client_overlay
        .connect(endpoint)
        .await
        .expect("connect should succeed");
    timeout(Duration::from_secs(1), async {
        while client_overlay.size() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("peer activation should complete");

    let peers = client_overlay.peers_json();
    assert_eq!(peers.len(), 1);
    let JsonValue::Object(peer) = &peers[0] else {
        panic!("peer json object");
    };
    assert_eq!(
        peer.get("network_id"),
        Some(&JsonValue::String("21338".to_owned()))
    );
    assert_eq!(peer.get("cluster"), Some(&JsonValue::Bool(true)));
    assert_eq!(peer.get("name"), Some(&JsonValue::String("hub".to_owned())));
    assert_eq!(
        peer.get("public_key"),
        Some(&JsonValue::String(listener_public.to_node_public_base58()))
    );
    assert!(!peer.contains_key("inbound"), "outbound peer");

    listener_overlay.signal_stop();
    let _ = timeout(Duration::from_secs(1), task).await;
}
