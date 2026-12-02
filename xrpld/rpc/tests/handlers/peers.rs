//! Tests for the `peers` handler (rippled `doPeers`, Peers.cpp).

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use basics::chrono::NetClockTimePoint;
use protocol::{JsonValue, KeyType, PublicKey, SecretKey, derive_public_key};
use rpc::{
    JsonContextHeaders, PeersSource, RpcLoadType, RpcRequestContext, RpcRole, RpcRuntime, do_peers,
    peers_cluster_json, peers_response,
};

fn object(entries: impl IntoIterator<Item = (&'static str, JsonValue)>) -> JsonValue {
    JsonValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn string(value: &str) -> JsonValue {
    JsonValue::String(value.to_owned())
}

fn key(seed: u8) -> PublicKey {
    derive_public_key(KeyType::Secp256k1, &SecretKey::from_bytes([seed; 32])).expect("key")
}

fn run<Runtime: RpcRuntime>(runtime: &Runtime, api_version: u32) -> JsonValue {
    let params = object([]);
    do_peers(&RpcRequestContext {
        params: &params,
        env: &PeersSource,
        runtime,
        role: RpcRole::Admin,
        api_version,
        headers: JsonContextHeaders::default(),
        request_headers: BTreeMap::new(),
        unlimited: true,
        remote_ip: None,
        load_type: RpcLoadType::Reference,
    })
    .expect("peers")
}

/// `cluster` is always present, and with no active peers rippled's
/// `Overlay::json()` is a null value, so `peers` is `null`.
#[test]
fn no_overlay_returns_null_peers_and_empty_cluster() {
    assert_eq!(
        run(&(), 2),
        object([("cluster", object([])), ("peers", JsonValue::Null)])
    );
}

struct FixedPeers(JsonValue);

impl RpcRuntime for FixedPeers {
    fn peers_get(&self) -> JsonValue {
        self.0.clone()
    }
}

/// API v1 adds the legacy `sanity` field derived from `track`; later
/// versions do not.
#[test]
fn api_v1_adds_legacy_sanity_from_track() {
    let runtime = FixedPeers(object([
        ("cluster", object([])),
        (
            "peers",
            JsonValue::Array(vec![
                object([("address", string("a")), ("track", string("diverged"))]),
                object([("address", string("b")), ("track", string("unknown"))]),
                object([("address", string("c"))]),
            ]),
        ),
    ]));

    let JsonValue::Object(v1) = run(&runtime, 1) else {
        panic!("result object");
    };
    assert_eq!(
        v1["peers"],
        JsonValue::Array(vec![
            object([
                ("address", string("a")),
                ("sanity", string("insane")),
                ("track", string("diverged")),
            ]),
            object([
                ("address", string("b")),
                ("sanity", string("unknown")),
                ("track", string("unknown")),
            ]),
            object([("address", string("c"))]),
        ])
    );
    assert_eq!(run(&runtime, 2), runtime.0);
}

/// `peers` is the array of peer objects when any peer is active, and null
/// (`Json::Value` default) when none is.
#[test]
fn peers_response_wraps_peer_objects_with_cluster() {
    let peer = object([("address", string("198.51.100.7:51235"))]);
    assert_eq!(
        peers_response(vec![peer.clone()], object([])),
        object([
            ("cluster", object([])),
            ("peers", JsonValue::Array(vec![peer]))
        ])
    );
    assert_eq!(
        peers_response(Vec::new(), object([])),
        object([("cluster", object([])), ("peers", JsonValue::Null)])
    );
}

/// The `cluster` object lists every member except this node, keyed by node
/// public key: `tag` when named, `fee` (loadFee / loadBase) when it is
/// neither the base nor 0, and `age` only when a report time is set.
#[test]
fn cluster_json_matches_rippled_do_peers() {
    let cluster = overlay::Cluster::new();
    // NetClock: 800_000_000 seconds after 2000-01-01.
    let net_epoch = SystemTime::UNIX_EPOCH + Duration::from_secs(946_684_800);
    let now_net = 800_000_000_u32;
    let at = |net: u32| net_epoch + Duration::from_secs(u64::from(net));
    let now = NetClockTimePoint::new(now_net);

    let this_node = key(1);
    cluster.update(this_node, "self", 512, at(now_net));
    // [cluster_nodes] entries: no report yet (Unix epoch in Quaxar).
    cluster.update(key(2), "configured", 0, SystemTime::UNIX_EPOCH);
    // Reported 10 s ago at twice the base fee.
    cluster.update(key(3), "", 512, at(now_net - 10));
    // At the base fee, reported in the future: age 0.
    cluster.update(key(4), "hub", 256, at(now_net + 5));
    // A report at the NetClock epoch itself is "not set" in rippled.
    cluster.update(key(5), "", 384, net_epoch);

    let json = peers_cluster_json(&cluster, Some(this_node), 256, now);
    let member = |seed: u8| key(seed).to_node_public_base58();
    let JsonValue::Object(members) = &json else {
        panic!("cluster object");
    };
    assert!(!members.contains_key(&member(1)), "this node is skipped");
    assert_eq!(members[&member(2)], object([("tag", string("configured"))]));
    assert_eq!(
        serde_json::to_string(&members[&member(3)]).expect("serialize"),
        r#"{"age":10,"fee":2}"#
    );
    assert_eq!(
        members[&member(4)],
        object([("age", JsonValue::Unsigned(0)), ("tag", string("hub"))])
    );
    assert_eq!(
        serde_json::to_string(&members[&member(5)]).expect("serialize"),
        r#"{"fee":1.5}"#
    );
    assert_eq!(members.len(), 4);

    assert_eq!(
        peers_cluster_json(&overlay::Cluster::new(), Some(this_node), 256, now),
        object([])
    );
}

struct AcceptHandoff;

impl overlay::OverlayHandoff for AcceptHandoff {
    fn on_handoff(
        &self,
        _request: &http::Request<()>,
        _remote_address: std::net::SocketAddr,
    ) -> overlay::Handoff {
        overlay::Handoff::Accepted
    }
}

/// A client TLS config that the test never dials with.
fn client_config() -> std::sync::Arc<rustls::ClientConfig> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    std::sync::Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth(),
    )
}

/// The application runtime builds `peers` from the overlay's active peers
/// and `cluster` from the overlay's cluster, skipping this node's identity.
#[test]
fn application_peers_lists_active_peers_and_cluster_without_self() {
    use overlay::Overlay;

    let this_secret = SecretKey::from_bytes([0x21; 32]);
    let this_node = derive_public_key(KeyType::Secp256k1, &this_secret).expect("self key");
    let mut app = app::ApplicationRoot::new(0).expect("root shell should build");
    app.set_node_identity((this_node, this_secret.clone()));
    let overlay = std::sync::Arc::new(
        overlay::OverlayImpl::new(
            overlay::Setup {
                client_config: Some(client_config()),
                node_identity: Some((this_node, this_secret)),
                ..Default::default()
            },
            std::sync::Arc::new(AcceptHandoff),
        )
        .expect("overlay"),
    );
    let peer = overlay::PeerImp::new(
        7,
        "198.51.100.22:51235".parse().expect("endpoint"),
        key(0x22),
        "hub",
    );
    overlay.activate(std::sync::Arc::clone(&peer));
    app.attach_overlay_runtime(std::sync::Arc::new(app::AppOverlayRuntime::new(
        std::sync::Arc::clone(&overlay),
        None,
        false,
        true,
        Vec::new(),
        Vec::new(),
        false,
        None,
        None,
        None,
    )));
    // The application installs its own cluster on attach; populate that one.
    let cluster = overlay.cluster();
    cluster.update(this_node, "", 256, SystemTime::now());
    cluster.update(key(0x22), "peer-hub", 0, SystemTime::UNIX_EPOCH);
    overlay.refresh_membership_state();

    let JsonValue::Object(result) = RpcRuntime::peers_get(&app) else {
        panic!("peers result object");
    };
    assert_eq!(
        result["cluster"],
        JsonValue::Object(BTreeMap::from([(
            key(0x22).to_node_public_base58(),
            object([("tag", string("peer-hub"))]),
        )]))
    );
    assert_eq!(
        result["peers"],
        JsonValue::Array(overlay.peers_json()),
        "peers are the overlay's peer objects"
    );
    let JsonValue::Array(peers) = &result["peers"] else {
        panic!("peers array");
    };
    assert_eq!(peers.len(), 1);
}
