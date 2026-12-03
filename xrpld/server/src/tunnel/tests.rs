//! Public URL tests: a fake relay on 127.0.0.1 (plain `ws://`, which only
//! test builds may dial) drives the real client and router.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use super::serve::Limits;
use super::*;
use crate::session::RequestMetadata;
use crate::transport::{RpcReply, RpcRequest};

const WAIT: Duration = Duration::from_secs(20);
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const B64URL: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// Tests that dispatch RPCs hold the lock of the router test that counts
/// requests waiting for a lane (a process-wide counter).
pub(crate) fn lane_counter_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::transport::router::tests::WAITING_COUNTER
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

pub(crate) fn temp_dir(tag: &str) -> PathBuf {
    let mut seed = [0_u8; 8];
    getrandom::fill(&mut seed).expect("randomness");
    let dir = std::env::temp_dir().join(format!(
        "quaxar-public-url-{tag}-{}-{}",
        std::process::id(),
        u64::from_le_bytes(seed)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

// ---------------------------------------------------------------------------
// Fake relay
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Mode {
    Ready,
    /// `error` after a valid hello.
    Error(&'static str),
    /// `error` instead of the challenge (the connect URL was refused).
    RefuseUrl(&'static str),
}

struct FakeRelay {
    url: String,
    conns: mpsc::UnboundedReceiver<RelayConn>,
}

struct RelayConn {
    hello: Value,
    /// Query of the connect URL (`key=…&name=…`).
    query: String,
    ws: WebSocketStream<TcpStream>,
    pending: VecDeque<Value>,
}

/// Check the hello exactly as the relay must: Ed25519 over
/// `quaxar-public-url-v1:<nonce>:<name or empty>` with the sent key.
fn verify_hello(hello: &Value, nonce: &str) -> Option<()> {
    (hello["type"] == "hello" && hello["version"] == 1).then_some(())?;
    let public: [u8; 32] = B64URL
        .decode(hello["public_key"].as_str()?)
        .ok()?
        .try_into()
        .ok()?;
    let signature: [u8; 64] = B64URL
        .decode(hello["signature"].as_str()?)
        .ok()?
        .try_into()
        .ok()?;
    let name = match &hello["name"] {
        Value::Null => "",
        Value::String(name) => name.as_str(),
        _ => return None,
    };
    let message = format!("quaxar-public-url-v1:{nonce}:{name}");
    ed25519_dalek::VerifyingKey::from_bytes(&public)
        .ok()?
        .verify_strict(
            message.as_bytes(),
            &ed25519_dalek::Signature::from_bytes(&signature),
        )
        .ok()
}

impl FakeRelay {
    async fn start(mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!(
            "ws://127.0.0.1:{}/v1/connect",
            listener.local_addr().expect("addr").port()
        );
        let (sender, conns) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let sender = sender.clone();
                let mode = mode.clone();
                tokio::spawn(async move {
                    let uri = Arc::new(Mutex::new(String::new()));
                    let seen_uri = Arc::clone(&uri);
                    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(
                        tcp,
                        move |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                              response| {
                            *seen_uri.lock().expect("uri") = request.uri().to_string();
                            Ok(response)
                        },
                    )
                    .await
                    else {
                        return;
                    };
                    let uri = uri.lock().expect("uri").clone();
                    let (path, query) = uri.split_once('?').unwrap_or((&uri, ""));
                    assert_eq!(path, "/v1/connect");
                    let query = query.to_owned();
                    if let Mode::RefuseUrl(code) = mode {
                        let error = json!({"type": "error", "code": code, "message": "refused"});
                        let _ = ws.send(Message::text(error.to_string())).await;
                        let _ = ws.close(None).await;
                        let _ = sender.send(RelayConn {
                            hello: Value::Null,
                            query,
                            ws,
                            pending: VecDeque::new(),
                        });
                        return;
                    }
                    let mut nonce = [0_u8; 32];
                    getrandom::fill(&mut nonce).expect("randomness");
                    let nonce = B64URL.encode(nonce);
                    let challenge = json!({"type": "challenge", "nonce": nonce});
                    if ws.send(Message::text(challenge.to_string())).await.is_err() {
                        return;
                    }
                    let hello = loop {
                        match ws.next().await {
                            Some(Ok(Message::Text(text))) => {
                                break serde_json::from_str::<Value>(text.as_str())
                                    .expect("hello is JSON");
                            }
                            Some(Ok(_)) => continue,
                            _ => return,
                        }
                    };
                    // The URL routing hints must match the signed hello.
                    let mut expected =
                        format!("key={}", hello["public_key"].as_str().unwrap_or(""));
                    if let Some(name) = hello["name"].as_str() {
                        expected.push_str("&name=");
                        expected.push_str(name);
                    }
                    assert_eq!(query, expected, "connect URL query must match the hello");
                    if verify_hello(&hello, &nonce).is_none() {
                        let error =
                            json!({"type": "error", "code": "bad_signature", "message": "bad"});
                        let _ = ws.send(Message::text(error.to_string())).await;
                        let _ = ws.close(None).await;
                        panic!("hello did not verify: {hello}");
                    }
                    match mode {
                        Mode::Error(code) => {
                            let error = json!({"type": "error", "code": code, "message": "no"});
                            let _ = ws.send(Message::text(error.to_string())).await;
                            let _ = ws.close(None).await;
                        }
                        Mode::RefuseUrl(_) => unreachable!(),
                        Mode::Ready => {
                            let name = hello["name"]
                                .as_str()
                                .unwrap_or("brave-otter-42")
                                .to_owned();
                            let ready = json!({
                                "type": "ready",
                                "name": name,
                                "url": format!("https://{name}.quaxar.xyz"),
                            });
                            if ws.send(Message::text(ready.to_string())).await.is_err() {
                                return;
                            }
                        }
                    }
                    let _ = sender.send(RelayConn {
                        hello,
                        query,
                        ws,
                        pending: VecDeque::new(),
                    });
                });
            }
        });
        Self { url, conns }
    }

    fn relay_url(&self) -> RelayUrl {
        RelayUrl::parse_loopback_for_tests(&self.url).expect("loopback relay")
    }

    fn config(&self, name: Option<&str>) -> PublicUrlConfig {
        PublicUrlConfig {
            enabled: true,
            name: name.map(str::to_owned),
            relay: self.relay_url(),
            key: KeyLocation::Memory,
        }
    }

    async fn next_conn(&mut self) -> RelayConn {
        tokio::time::timeout(WAIT, self.conns.recv())
            .await
            .expect("node should connect to the relay")
            .expect("relay is running")
    }

    async fn no_new_conn(&mut self, wait: Duration) {
        assert!(
            tokio::time::timeout(wait, self.conns.recv()).await.is_err(),
            "the node must not have reconnected"
        );
    }
}

impl RelayConn {
    async fn send(&mut self, frame: Value) {
        self.send_raw(Message::text(frame.to_string())).await;
    }

    async fn send_raw(&mut self, message: Message) {
        self.ws.send(message).await.expect("relay send");
    }

    async fn recv_any(&mut self) -> Option<Value> {
        loop {
            let message = tokio::time::timeout(WAIT, self.ws.next())
                .await
                .expect("frame from the node in time")?;
            match message {
                Ok(Message::Text(text)) => {
                    return Some(
                        serde_json::from_str(text.as_str()).expect("node frames are JSON"),
                    );
                }
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => continue,
            }
        }
    }

    async fn recv_where(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        if let Some(index) = self.pending.iter().position(&wanted) {
            return self.pending.remove(index).expect("index is valid");
        }
        loop {
            let frame = self.recv_any().await.expect("node connection is open");
            if wanted(&frame) {
                return frame;
            }
            self.pending.push_back(frame);
        }
    }

    async fn recv_for(&mut self, id: u32) -> Value {
        self.recv_where(|frame| frame["id"] == id).await
    }

    /// Wait until the node closes the connection.
    async fn closed(&mut self) {
        while self.recv_any().await.is_some() {}
    }

    async fn request(
        &mut self,
        id: u32,
        path: &str,
        headers: Value,
        client_ip: Value,
        body: &[u8],
    ) -> (u16, Vec<u8>) {
        self.send(json!({
            "type": "request",
            "id": id,
            "method": "POST",
            "path": path,
            "headers": headers,
            "client_ip": client_ip,
            "body": B64.encode(body),
        }))
        .await;
        let response = self.recv_for(id).await;
        assert_eq!(response["type"], "response", "{response}");
        let body = B64
            .decode(response["body"].as_str().expect("body"))
            .expect("base64 body");
        (
            u16::try_from(response["status"].as_u64().expect("status")).expect("u16"),
            body,
        )
    }

    async fn rpc(&mut self, id: u32, method: &str, params: Value, client_ip: &str) -> (u16, Value) {
        let body = json!({"method": method, "params": [params]}).to_string();
        let (status, body) = self
            .request(
                id,
                "/",
                json!([["content-type", "application/json"]]),
                json!(client_ip),
                body.as_bytes(),
            )
            .await;
        let value = serde_json::from_slice(&body)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()));
        (status, value)
    }

    async fn ws_open(&mut self, id: u32) -> Value {
        self.send(json!({
            "type": "ws_open",
            "id": id,
            "path": "/",
            "headers": [["user-agent", "test"]],
            "client_ip": "203.0.113.9",
        }))
        .await;
        self.recv_for(id).await
    }
}

async fn wait_for(
    public_url: &PublicUrl,
    wanted: impl Fn(&PublicUrlStatus) -> bool,
) -> PublicUrlStatus {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = public_url.status();
        if wanted(&status) {
            return status;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "status never matched: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ---------------------------------------------------------------------------
// Test dispatcher
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub(crate) struct TestDispatcher {
    seen: Arc<Mutex<Vec<RequestMetadata>>>,
    methods: Arc<Mutex<Vec<String>>>,
}

impl TestDispatcher {
    fn seen(&self) -> Vec<RequestMetadata> {
        self.seen.lock().expect("seen").clone()
    }

    fn methods(&self) -> Vec<String> {
        self.methods.lock().expect("methods").clone()
    }
}

impl crate::RpcDispatcher for TestDispatcher {
    fn dispatch(&self, request: RpcRequest<'_>) -> RpcReply {
        self.seen
            .lock()
            .expect("seen")
            .push(request.metadata.clone());
        self.methods
            .lock()
            .expect("methods")
            .push(request.method.to_owned());
        if request.method == "slow" {
            std::thread::sleep(Duration::from_secs(3));
        }
        if request.method == "big" {
            // A ~200 KiB result.
            return RpcReply::result(::protocol::JsonValue::String("x".repeat(200 * 1024)));
        }
        RpcReply::result(::protocol::JsonValue::Object(
            [(
                "role".to_owned(),
                ::protocol::JsonValue::String(format!("{:?}", request.metadata.role)),
            )]
            .into_iter()
            .collect(),
        ))
    }
}

pub(crate) fn test_router(dispatcher: &TestDispatcher) -> axum::Router {
    public_url_router(
        dispatcher.clone(),
        Arc::new(SubscriptionManager::default()),
        None,
        None,
    )
}

async fn online(
    dispatcher: &TestDispatcher,
    limits: Limits,
    name: Option<&str>,
) -> (Arc<PublicUrl>, FakeRelay, RelayConn) {
    let mut relay = FakeRelay::start(Mode::Ready).await;
    let public_url = PublicUrl::new(relay.config(None));
    public_url.set_limits(limits);
    public_url.install_router(test_router(dispatcher));
    public_url.start(name.map(str::to_owned)).expect("start");
    let conn = relay.next_conn().await;
    wait_for(&public_url, |status| status.state == State::Online).await;
    (public_url, relay, conn)
}

// ---------------------------------------------------------------------------
// Role: the policy can never be admin
// ---------------------------------------------------------------------------

#[test]
fn public_url_policy_never_yields_admin() {
    use crate::auth::{ServerAuth, request_role};
    use rpc::RpcRole;

    let policy = public_url_policy();
    assert_eq!(policy.name, POLICY_NAME);
    assert_eq!(policy.auth, ServerAuthConfig::default());
    assert!(!policy.auth.standalone_mode);
    assert!(policy.tls_config.is_none());
    let auth = ServerAuth::new(policy.auth.clone());
    let params = ::protocol::JsonValue::Object(
        [
            ("admin_user", "admin"),
            ("admin_password", "admin"),
            ("command", "stop"),
        ]
        .into_iter()
        .map(|(key, value)| {
            (
                key.to_owned(),
                ::protocol::JsonValue::String(value.to_owned()),
            )
        })
        .collect(),
    );
    let mut headers = http::HeaderMap::new();
    headers.insert(
        "authorization",
        "Basic YWRtaW46YWRtaW4=".parse().expect("header"),
    );
    headers.insert("x-user", "root".parse().expect("header"));
    headers.insert("x-forwarded-for", "127.0.0.1".parse().expect("header"));
    headers.insert("forwarded", "for=127.0.0.1".parse().expect("header"));
    for ip in [
        "127.0.0.1",
        "::1",
        "0.0.0.0",
        "10.0.0.1",
        "::ffff:127.0.0.1",
        "203.0.113.9",
    ] {
        let metadata =
            RequestMetadata::from_headers(SocketAddr::new(ip.parse().expect("ip"), 0), &headers);
        for required in [
            RpcRole::Admin,
            RpcRole::User,
            RpcRole::Guest,
            RpcRole::Forbid,
        ] {
            let role = request_role(required, &auth, &metadata, &params, "root");
            assert_eq!(
                role,
                if required == RpcRole::Admin {
                    RpcRole::Forbid
                } else {
                    RpcRole::Guest
                },
                "{ip} {required:?}"
            );
        }
    }
}

#[test]
fn client_ip_maps_to_the_remote_address() {
    assert_eq!(
        serve::client_addr(Some("203.0.113.9")),
        "203.0.113.9:0".parse().expect("addr")
    );
    assert_eq!(
        serve::client_addr(Some("2001:db8::1")),
        "[2001:db8::1]:0".parse().expect("addr")
    );
    for bad in [Some("203.0.113.9:80"), Some("nope"), Some(""), None] {
        assert_eq!(serve::client_addr(bad), "0.0.0.0:0".parse().expect("addr"));
    }
}

#[test]
fn only_allow_listed_headers_pass() {
    let headers: Vec<(String, String)> = [
        ("Content-Type", "application/json"),
        ("accept", "*/*"),
        ("User-Agent", "curl"),
        ("origin", "https://example.com"),
        ("sec-websocket-protocol", "json"),
        ("authorization", "Basic YWRtaW46YWRtaW4="),
        ("x-forwarded-for", "127.0.0.1"),
        ("x-user", "root"),
        ("forwarded", "for=127.0.0.1"),
        ("host", "localhost"),
        ("cookie", "a=b"),
        ("x-real-ip", "127.0.0.1"),
        ("accept", "bad\r\nvalue"),
    ]
    .iter()
    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
    .collect();
    let names: Vec<String> = serve::filter_headers(&headers)
        .into_iter()
        .map(|(name, _)| name.as_str().to_owned())
        .collect();
    assert_eq!(
        names,
        [
            "content-type",
            "accept",
            "user-agent",
            "origin",
            "sec-websocket-protocol"
        ]
    );
}

// ---------------------------------------------------------------------------
// Handshake and control
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handshake_signs_the_challenge_and_goes_online() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let (public_url, _relay, mut conn) = online(&dispatcher, Limits::default(), None).await;
    assert_eq!(conn.hello["name"], Value::Null);
    let status = public_url.status();
    assert!(status.enabled);
    assert_eq!(status.state, State::Online);
    assert_eq!(status.name.as_deref(), Some("brave-otter-42"));
    assert_eq!(
        status.url.as_deref(),
        Some("https://brave-otter-42.quaxar.xyz")
    );
    assert_eq!(
        status.public_key.as_deref(),
        conn.hello["public_key"].as_str()
    );
    assert!(status.connected_since.is_some());

    conn.send(json!({"type": "ping"})).await;
    let pong = conn.recv_where(|frame| frame["type"] == "pong").await;
    assert_eq!(pong, json!({"type": "pong"}));

    public_url.stop();
    conn.closed().await;
    assert_eq!(public_url.status().state, State::Off);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn custom_name_is_claimed_and_signed() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let (public_url, _relay, conn) =
        online(&dispatcher, Limits::default(), Some("my-node-1")).await;
    assert_eq!(conn.hello["name"], "my-node-1");
    assert_eq!(public_url.status().name.as_deref(), Some("my-node-1"));
    assert!(public_url.start(Some("Bad Name".to_owned())).is_err());
    assert!(public_url.start(Some("admin".to_owned())).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_relay_error_stops_without_reconnecting() {
    let _lock = lane_counter_lock();
    let mut relay = FakeRelay::start(Mode::Error("name_taken")).await;
    let public_url = PublicUrl::new(relay.config(Some("taken-name")));
    public_url.install_router(test_router(&TestDispatcher::default()));
    public_url.start(None).expect("start");
    let conn = relay.next_conn().await;
    assert_eq!(conn.hello["name"], "taken-name");
    let status = wait_for(&public_url, |status| status.state == State::Error).await;
    assert!(!status.enabled);
    assert!(
        status
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("name_taken"),
        "{status:?}"
    );
    relay.no_new_conn(Duration::from_secs(3)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn error_instead_of_challenge_is_reported() {
    let _lock = lane_counter_lock();
    let mut relay = FakeRelay::start(Mode::RefuseUrl("name_reserved")).await;
    let public_url = PublicUrl::new(relay.config(Some("blocked-name")));
    public_url.install_router(test_router(&TestDispatcher::default()));
    public_url.start(None).expect("start");
    let conn = relay.next_conn().await;
    assert!(conn.query.ends_with("&name=blocked-name"), "{}", conn.query);
    let status = wait_for(&public_url, |status| status.state == State::Error).await;
    assert!(
        status
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("name_reserved"),
        "{status:?}"
    );
    relay.no_new_conn(Duration::from_secs(3)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnects_after_a_drop() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let (public_url, mut relay, mut conn) = online(&dispatcher, Limits::default(), None).await;
    conn.ws.close(None).await.expect("close");
    drop(conn);
    let mut conn = relay.next_conn().await;
    // No name asked: the relay hands back the name this key owns.
    assert_eq!(conn.hello["name"], Value::Null);
    assert!(conn.query.starts_with("key="), "{}", conn.query);
    wait_for(&public_url, |status| status.state == State::Online).await;
    let (status, body) = conn.rpc(1, "ping", json!({}), "203.0.113.9").await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn release_frees_the_name_and_stops() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let (public_url, mut relay, mut conn) =
        online(&dispatcher, Limits::default(), Some("free-me-1")).await;
    let releasing = tokio::task::spawn_blocking({
        let public_url = Arc::clone(&public_url);
        move || public_url.release()
    });
    let frame = conn.recv_where(|frame| frame["type"] == "release").await;
    assert_eq!(frame, json!({"type": "release"}));
    conn.ws.close(None).await.expect("close");
    assert!(releasing.await.expect("join").expect("release"));
    let status = public_url.status();
    assert_eq!(status.state, State::Off);
    assert!(!status.enabled);
    assert_eq!(status.name, None);
    relay.no_new_conn(Duration::from_secs(3)).await;
}

fn fast_ping_limits() -> Limits {
    Limits {
        ping_interval: Duration::from_millis(200),
        idle_timeout: Duration::from_secs(1),
        ..Limits::default()
    }
}

/// The fake relay never pings. Answering the node's own pings keeps the
/// connection up well past the silence window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_pings_keep_a_quiet_relay_connection_up() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let (public_url, mut relay, mut conn) = online(&dispatcher, fast_ping_limits(), None).await;
    let until = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut pings = 0;
    while tokio::time::Instant::now() < until {
        let ping = conn.recv_where(|frame| frame["type"] == "ping").await;
        assert_eq!(ping, json!({"type": "ping"}));
        pings += 1;
        conn.send(json!({"type": "pong"})).await;
    }
    assert!(pings >= 10, "{pings} pings in 4 s");
    relay.no_new_conn(Duration::from_millis(100)).await;
    assert_eq!(public_url.status().state, State::Online);
    let (status, body) = conn.rpc(1, "ping", json!({}), "203.0.113.9").await;
    assert_eq!(status, 200, "{body}");
}

/// Pings go unanswered: the node gives up after the silence window and
/// reconnects.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unanswered_pings_drop_the_connection() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let (public_url, mut relay, mut conn) = online(&dispatcher, fast_ping_limits(), None).await;
    conn.recv_where(|frame| frame["type"] == "ping").await;
    let started = std::time::Instant::now();
    let _conn = relay.next_conn().await;
    assert!(started.elapsed() < Duration::from_secs(5));
    wait_for(&public_url, |status| status.state == State::Online).await;
}

// ---------------------------------------------------------------------------
// HTTP forwarding and caps
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forwarded_request_is_guest_with_filtered_headers() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let (public_url, _relay, mut conn) = online(&dispatcher, Limits::default(), None).await;
    let body = json!({"method": "ping", "params": [{"admin_user": "a", "admin_password": "b"}]})
        .to_string();
    let (status, body) = conn
        .request(
            1,
            "/",
            json!([
                ["content-type", "application/json"],
                ["user-agent", "curl/8"],
                ["authorization", "Basic YWRtaW46YWRtaW4="],
                ["x-forwarded-for", "127.0.0.1"],
                ["x-user", "root"],
                ["forwarded", "for=127.0.0.1"],
                ["host", "localhost"],
                ["cookie", "a=b"],
            ]),
            json!("127.0.0.1"),
            body.as_bytes(),
        )
        .await;
    assert_eq!(status, 200);
    let body: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(body["result"]["role"], "Guest", "{body}");
    let seen = dispatcher.seen();
    assert_eq!(seen.len(), 1);
    let metadata = &seen[0];
    assert_eq!(metadata.role, rpc::RpcRole::Guest);
    assert_eq!(metadata.remote_addr, "127.0.0.1:0".parse().expect("addr"));
    assert!(metadata.user.is_empty());
    assert!(metadata.forwarded_for.is_empty());
    let mut names: Vec<&str> = metadata.headers.keys().map(|name| name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["content-length", "content-type", "host", "user-agent"]
    );
    assert_eq!(metadata.headers["host"], "brave-otter-42.quaxar.xyz");
    assert_eq!(public_url.status().requests_served, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn body_over_one_mib_is_413_and_not_forwarded() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let (_public_url, _relay, mut conn) = online(&dispatcher, Limits::default(), None).await;
    let body = vec![b' '; 1024 * 1024 + 1];
    let (status, _) = conn
        .request(1, "/", json!([]), json!("203.0.113.9"), &body)
        .await;
    assert_eq!(status, 413);
    assert!(dispatcher.methods().is_empty());
    let (status, body) = conn.rpc(2, "ping", json!({}), "203.0.113.9").await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_request_is_504() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let limits = Limits {
        request_timeout: Duration::from_secs(1),
        ..Limits::default()
    };
    let (_public_url, _relay, mut conn) = online(&dispatcher, limits, None).await;
    let started = std::time::Instant::now();
    let (status, _) = conn.rpc(1, "slow", json!({}), "203.0.113.9").await;
    assert_eq!(status, 504);
    assert!(started.elapsed() < Duration::from_millis(2900));
    let (status, _) = conn.rpc(2, "ping", json!({}), "203.0.113.9").await;
    assert_eq!(status, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_257_is_refused_with_503() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let (public_url, _relay, mut conn) = online(&dispatcher, Limits::default(), None).await;
    for id in 1..=256 {
        conn.send(json!({"type": "ws_open", "id": id, "path": "/", "headers": [], "client_ip": "203.0.113.9"}))
            .await;
    }
    for id in 1..=256 {
        let frame = conn.recv_for(id).await;
        assert_eq!(frame["type"], "ws_accept", "{frame}");
    }
    assert_eq!(public_url.status().streams_active, 256);
    let (status, _) = conn.rpc(1000, "ping", json!({}), "203.0.113.9").await;
    assert_eq!(status, 503);
    let frame = conn.ws_open(1001).await;
    assert_eq!(
        frame,
        json!({"type": "ws_reject", "id": 1001, "status": 503})
    );

    conn.send(json!({"type": "ws_close", "id": 1, "code": 1000}))
        .await;
    wait_for(&public_url, |status| status.streams_active == 255).await;
    let frame = conn.ws_open(1002).await;
    assert_eq!(frame["type"], "ws_accept");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn malformed_frames_are_ignored() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let limits = Limits {
        max_frame: 64 * 1024,
        ..Limits::default()
    };
    let (public_url, mut relay, mut conn) = online(&dispatcher, limits, None).await;
    for text in [
        "not json".to_owned(),
        "{}".to_owned(),
        r#"{"type":"request"}"#.to_owned(),
        r#"{"type":"request","id":-1,"method":"POST","path":"/"}"#.to_owned(),
        r#"{"type":"request","id":4294967296,"method":"POST","path":"/"}"#.to_owned(),
        r#"{"type":"teleport","id":1}"#.to_owned(),
        r#"{"type":"ws_message","id":77,"text":"hi"}"#.to_owned(),
        r#"{"type":"ws_close","id":78,"code":1000}"#.to_owned(),
        r#"{"type":"challenge","nonce":"x"}"#.to_owned(),
        r#"{"type":"ready","name":"other-name","url":"https://evil"}"#.to_owned(),
        format!(
            r#"{{"type":"request","id":5,"method":"POST","path":"/","body":"{}"}}"#,
            "A".repeat(100 * 1024)
        ),
        "[".repeat(10_000),
    ] {
        conn.send_raw(Message::text(text)).await;
    }
    conn.send_raw(Message::binary(vec![0_u8; 16])).await;
    // Invalid requests are answered, not forwarded.
    conn.send(json!({"type": "request", "id": 9, "method": "POST", "path": "/", "body": "%%%"}))
        .await;
    assert_eq!(conn.recv_for(9).await["status"], 400);
    conn.send(json!({"type": "request", "id": 10, "method": "DELETE", "path": "/", "body": ""}))
        .await;
    assert_eq!(conn.recv_for(10).await["status"], 405);
    conn.send(json!({"type": "request", "id": 11, "method": "GET", "path": "http://169.254.169.254/", "body": ""}))
        .await;
    assert_eq!(conn.recv_for(11).await["status"], 400);
    conn.send(json!({"type": "request", "id": 12, "method": "GET", "path": "//evil.example/", "body": ""}))
        .await;
    assert_eq!(conn.recv_for(12).await["status"], 400);

    let (status, body) = conn.rpc(13, "ping", json!({}), "203.0.113.9").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(dispatcher.methods(), ["ping"]);
    let status = public_url.status();
    assert_eq!(status.state, State::Online);
    assert_eq!(status.name.as_deref(), Some("brave-otter-42"));
    assert!(
        conn.pending.iter().all(|frame| frame["id"] != 5),
        "an oversized frame is dropped without an answer"
    );
    relay.no_new_conn(Duration::from_millis(500)).await;
}

// ---------------------------------------------------------------------------
// WebSocket forwarding
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn websocket_round_trip() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let (public_url, _relay, mut conn) = online(&dispatcher, Limits::default(), None).await;
    assert_eq!(conn.ws_open(5).await, json!({"type": "ws_accept", "id": 5}));
    conn.send(json!({"type": "ws_message", "id": 5, "text": r#"{"id":1,"command":"ping"}"#}))
        .await;
    let frame = conn.recv_where(|frame| frame["type"] == "ws_message").await;
    assert_eq!(frame["id"], 5);
    let reply: Value = serde_json::from_str(frame["text"].as_str().expect("text")).expect("json");
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["status"], "success");
    assert_eq!(reply["result"]["role"], "Guest");
    let seen = dispatcher.seen();
    assert_eq!(seen[0].remote_addr, "203.0.113.9:0".parse().expect("addr"));
    assert!(seen[0].is_websocket);

    conn.send(json!({"type": "ws_close", "id": 5, "code": 1000}))
        .await;
    wait_for(&public_url, |status| status.streams_active == 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn websocket_message_over_one_mib_is_closed_1009() {
    let _lock = lane_counter_lock();
    let dispatcher = TestDispatcher::default();
    let (public_url, _relay, mut conn) = online(&dispatcher, Limits::default(), None).await;
    assert_eq!(conn.ws_open(6).await["type"], "ws_accept");
    conn.send(json!({"type": "ws_message", "id": 6, "text": " ".repeat(1024 * 1024 + 1)}))
        .await;
    let frame = conn.recv_where(|frame| frame["type"] == "ws_close").await;
    assert_eq!(frame, json!({"type": "ws_close", "id": 6, "code": 1009}));
    wait_for(&public_url, |status| status.streams_active == 0).await;
    assert!(dispatcher.methods().is_empty());
    let (status, _) = conn.rpc(7, "ping", json!({}), "203.0.113.9").await;
    assert_eq!(status, 200);
}

// ---------------------------------------------------------------------------
// The real server: admin is never reachable through the tunnel
// ---------------------------------------------------------------------------

fn operator_port(
    name: &str,
    admin_v4: &[&str],
    admin_v6: &[&str],
    standalone: bool,
) -> app::ServerPortSetup {
    app::ServerPortSetup {
        name: name.to_owned(),
        ip: "127.0.0.1".to_owned(),
        port: 0,
        limit: 0,
        protocols: vec!["http".to_owned(), "ws".to_owned()],
        user: String::new(),
        password: String::new(),
        admin_user: String::new(),
        admin_password: String::new(),
        ssl_key: String::new(),
        ssl_cert: String::new(),
        ssl_chain: String::new(),
        ssl_ciphers: String::new(),
        admin_nets_v4: admin_v4
            .iter()
            .map(|net| net.parse().expect("net"))
            .collect(),
        admin_nets_v6: admin_v6
            .iter()
            .map(|net| net.parse().expect("net"))
            .collect(),
        secure_gateway_nets_v4: Vec::new(),
        secure_gateway_nets_v6: Vec::new(),
        standalone_mode: standalone,
        send_queue_limit: 100,
    }
}

async fn local_rpc(addr: SocketAddr, method: &str, params: Value) -> (u16, Value) {
    let body = json!({"method": method, "params": [params]}).to_string();
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let request = format!(
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = Vec::new();
    tokio::time::timeout(WAIT, stream.read_to_end(&mut response))
        .await
        .expect("response in time")
        .expect("read");
    let text = String::from_utf8_lossy(&response).into_owned();
    let status = text[9..12].parse().expect("status code");
    let body = text.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    let value = serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.to_owned()));
    (status, value)
}

#[test]
fn tunnel_is_never_admin_on_a_wide_open_standalone_node() {
    let _lock = lane_counter_lock();
    use app::ManagedComponent;

    let mut app = app::ApplicationRoot::new(0).expect("root shell should build");
    app.attach_server_ports_setup(Arc::new(app::ServerPortsSetup {
        ports: vec![
            // admin = 0.0.0.0, ::  (and standalone)
            operator_port("port_any", &["0.0.0.0/0"], &["::/0"], true),
            // admin = 127.0.0.1 (and standalone)
            operator_port("port_local", &["127.0.0.1/32"], &[], true),
            // a public port
            operator_port("port_public", &[], &[], false),
        ],
        client: None,
        overlay: None,
        grpc: None,
    }));
    let runtime = crate::ServerRuntime::from_application_root(&app).expect("runtime");
    let tokio = tokio::runtime::Runtime::new().expect("tokio");
    let mut relay = tokio.block_on(FakeRelay::start(Mode::Ready));
    runtime.configure_public_url(relay.config(Some("sec-test-1")));
    runtime.start().expect("server starts");
    let addrs = runtime.bound_listener_addrs();
    let (admin_any, admin_local, public) = (addrs[0], addrs[1], addrs[2]);
    let public_url = Arc::clone(runtime.public_url());

    tokio.block_on(async {
        let mut conn = relay.next_conn().await;
        assert_eq!(conn.hello["name"], "sec-test-1");
        wait_for(&public_url, |status| status.state == State::Online).await;

        // The operator's own ports are admin (that is what makes this test
        // meaningful): server_info there carries the admin-only `load`.
        let (status, local) = local_rpc(admin_local, "server_info", json!({})).await;
        assert_eq!(status, 200);
        assert!(local["result"]["info"].get("load").is_some(), "{local}");
        let (status, local) = local_rpc(admin_any, "public_url", json!({"action": "status"})).await;
        assert_eq!(status, 200);
        assert_eq!(local["result"]["state"], "online", "{local}");
        assert_eq!(local["result"]["name"], "sec-test-1");
        assert_eq!(local["result"]["url"], "https://sec-test-1.quaxar.xyz");
        // A non-admin port refuses the public_url RPC, every action.
        for action in ["status", "start", "stop", "release", "login", "login_status", "logout"] {
            let (status, body) = local_rpc(public, "public_url", json!({"action": action})).await;
            assert_eq!(status, 403, "{action}: {body}");
        }

        // Through the tunnel every admin method is forbidden, whatever the
        // client address, credentials or headers claim.
        let admin_calls = [
            ("stop", json!({})),
            ("log_level", json!({"severity": "trace"})),
            ("peer_reservations_add", json!({"public_key": "n9KorY8QtTdRx7TVDpwnG9NvyxsDwHUKUEeDLY3AkiGncVaSXZi5"})),
            ("public_url", json!({"action": "stop"})),
            ("public_url", json!({"action": "release"})),
            ("public_url", json!({"action": "status"})),
            ("public_url", json!({"action": "login"})),
            ("public_url", json!({"action": "login_status"})),
            ("public_url", json!({"action": "logout"})),
            ("connect", json!({"ip": "127.0.0.1"})),
            ("ledger_accept", json!({})),
            ("validation_create", json!({})),
        ];
        let mut id = 0;
        for client_ip in ["127.0.0.1", "::1", "0.0.0.0", "not-an-ip"] {
            for (method, params) in &admin_calls {
                id += 1;
                let mut params = params.clone();
                params["admin_user"] = json!("admin");
                params["admin_password"] = json!("admin");
                let body = json!({"method": method, "params": [params]}).to_string();
                let (status, body) = conn
                    .request(
                        id,
                        "/",
                        json!([
                            ["content-type", "application/json"],
                            ["authorization", "Basic YWRtaW46YWRtaW4="],
                            ["x-forwarded-for", "127.0.0.1"],
                            ["x-user", "admin"],
                            ["forwarded", "for=127.0.0.1"],
                        ]),
                        json!(client_ip),
                        body.as_bytes(),
                    )
                    .await;
                assert_eq!(status, 403, "{method} from {client_ip}");
                assert_eq!(String::from_utf8_lossy(&body).trim(), "Forbidden");
            }
        }
        // `feature` is a user method (as in rippled) that refuses a vote from
        // a non-admin caller inside the handler.
        id += 1;
        let (status, body) = conn
            .rpc(id, "feature", json!({"feature": "fixUniversalNumber", "vetoed": true}), "127.0.0.1")
            .await;
        assert_eq!(status, 200);
        assert_eq!(body["result"]["error"], "noPermission", "{body}");

        // Batch entries are checked one by one.
        id += 1;
        let batch = json!([{"method": "stop"}, {"method": "log_level", "params": [{"severity": "trace"}]}]).to_string();
        let (status, body) = conn
            .request(id, "/v2/batch", json!([["content-type", "application/json"]]), json!("127.0.0.1"), batch.as_bytes())
            .await;
        assert_eq!(status, 200);
        let body: Value = serde_json::from_slice(&body).expect("batch json");
        for entry in body.as_array().expect("array") {
            assert_eq!(entry["error"]["message"], "Forbidden", "{entry}");
        }

        // WebSocket: the same, as rippled's `forbidden` error.
        id += 1;
        let ws = id;
        assert_eq!(conn.ws_open(ws).await["type"], "ws_accept");
        for (index, (method, _)) in admin_calls.iter().enumerate() {
            let text = json!({"id": index, "command": method, "admin_user": "admin", "admin_password": "admin"}).to_string();
            conn.send(json!({"type": "ws_message", "id": ws, "text": text})).await;
            let frame = conn
                .recv_where(|frame| frame["type"] == "ws_message" && frame["id"] == ws)
                .await;
            let reply: Value = serde_json::from_str(frame["text"].as_str().expect("text")).expect("json");
            assert_eq!(reply["error"], "forbidden", "{method}: {reply}");
            assert_eq!(reply["id"], index);
        }

        // The node is still running and still public.
        assert_eq!(public_url.status().state, State::Online);
        id += 1;
        let (status, info) = conn.rpc(id, "server_info", json!({}), "127.0.0.1").await;
        assert_eq!(status, 200);
        assert!(info["result"]["info"].is_object(), "{info}");
        assert!(info["result"]["info"].get("load").is_none(), "admin-only field leaked: {info}");
        let (status, local) = local_rpc(admin_local, "server_info", json!({})).await;
        assert_eq!(status, 200, "{local}");

        // Admin control from the operator's port: stop, start a new name,
        // release.
        let (status, local) = local_rpc(admin_local, "public_url", json!({"action": "stop"})).await;
        assert_eq!(status, 200);
        assert_eq!(local["result"]["state"], "off", "{local}");
        assert_eq!(local["result"]["enabled"], false);
        conn.closed().await;

        let (status, local) =
            local_rpc(admin_local, "public_url", json!({"action": "start", "name": "sec-test-2"})).await;
        assert_eq!(status, 200, "{local}");
        assert_eq!(local["result"]["enabled"], true);
        let mut conn = relay.next_conn().await;
        assert_eq!(conn.hello["name"], "sec-test-2");
        wait_for(&public_url, |status| status.state == State::Online && status.name.as_deref() == Some("sec-test-2"))
            .await;
        let (status, local) =
            local_rpc(admin_local, "public_url", json!({"action": "start", "name": "Not Valid"})).await;
        assert_eq!(status, 200);
        assert_eq!(local["result"]["error"], "invalidParams", "{local}");
        let (status, local) = local_rpc(admin_local, "public_url", json!({"action": "teleport"})).await;
        assert_eq!(status, 200);
        assert_eq!(local["result"]["error"], "invalidParams", "{local}");

        let release = tokio::spawn(local_rpc(admin_local, "public_url", json!({"action": "release"})));
        let frame = conn.recv_where(|frame| frame["type"] == "release").await;
        assert_eq!(frame, json!({"type": "release"}));
        conn.ws.close(None).await.expect("close");
        let (status, local) = release.await.expect("join");
        assert_eq!(status, 200, "{local}");
        assert_eq!(local["result"]["released"], true, "{local}");
        assert_eq!(local["result"]["state"], "off");
        assert_eq!(local["result"]["name"], Value::Null);
    });

    runtime.stop();
    drop(tokio);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_refuses_a_readable_key_file() {
    let _lock = lane_counter_lock();
    use app::ManagedComponent;
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("startup");
    let path = dir.join(key::KEY_FILE_NAME);
    PublicUrlKey::load_or_create(&KeyLocation::File(path.clone())).expect("create");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");

    let mut policy = public_url_policy();
    policy.name = "port_rpc".to_owned();
    policy.socket_addr = "127.0.0.1:0".parse().expect("addr");
    let runtime = crate::ServerRuntime::new(
        tokio::runtime::Handle::current(),
        TestDispatcher::default(),
        vec![policy],
    );
    let relay = FakeRelay::start(Mode::Ready).await;
    runtime.configure_public_url(PublicUrlConfig {
        key: KeyLocation::File(path.clone()),
        ..relay.config(None)
    });
    let error = runtime
        .start()
        .expect_err("a readable key file stops startup");
    assert!(error.contains("readable by group or others"), "{error}");
    assert!(runtime.bound_listener_addrs().is_empty());

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    runtime.start().expect("starts with a private key file");
    runtime.stop();
    std::fs::remove_dir_all(dir).ok();
}

// ---------------------------------------------------------------------------
// Account link (login / login_status / logout) against a fake HTTP relay
// ---------------------------------------------------------------------------

/// The secret link code the fake relay hands out (32 bytes, base64url).
fn fake_link_code() -> String {
    let mut code = [0_u8; 32];
    getrandom::fill(&mut code).expect("randomness");
    B64URL.encode(code)
}

#[derive(Default)]
struct LinkRelayState {
    link_code: String,
    /// Answers to `/v1/link/poll`, in order; the last one repeats.
    polls: VecDeque<Value>,
    starts: Vec<Value>,
    poll_bodies: Vec<Value>,
    removes: Vec<Value>,
}

type LinkRelayShared = Arc<Mutex<LinkRelayState>>;

/// Check a signed link body exactly as the relay must: Ed25519 over
/// `<domain>:<public_key>:<timestamp>`, timestamp within 300 s.
fn verify_link_body(body: &Value, domain: &str) -> bool {
    let (Some(public_key), Some(timestamp), Some(signature)) = (
        body["public_key"].as_str(),
        body["timestamp"].as_u64(),
        body["signature"].as_str(),
    ) else {
        return false;
    };
    if body.as_object().map(serde_json::Map::len) != Some(3) {
        return false;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    if now.abs_diff(timestamp) > 300 {
        return false;
    }
    let Some(public) = B64URL
        .decode(public_key)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
    else {
        return false;
    };
    let Some(signature) = B64URL
        .decode(signature)
        .ok()
        .and_then(|bytes| <[u8; 64]>::try_from(bytes).ok())
    else {
        return false;
    };
    let message = format!("{domain}:{public_key}:{timestamp}");
    ed25519_dalek::VerifyingKey::from_bytes(&public).is_ok_and(|key| {
        key.verify_strict(
            message.as_bytes(),
            &ed25519_dalek::Signature::from_bytes(&signature),
        )
        .is_ok()
    })
}

async fn start_link_relay(polls: Vec<Value>) -> (RelayUrl, LinkRelayShared) {
    use axum::extract::State as AxumState;
    use axum::http::StatusCode;
    use axum::routing::post;

    let shared: LinkRelayShared = Arc::new(Mutex::new(LinkRelayState {
        link_code: fake_link_code(),
        polls: polls.into(),
        ..LinkRelayState::default()
    }));
    let start = |AxumState(shared): AxumState<LinkRelayShared>, body: String| async move {
        let body: Value = serde_json::from_str(&body).expect("start body is JSON");
        let ok = verify_link_body(&body, "quaxar-link-v1");
        let mut state = shared.lock().expect("state");
        state.starts.push(body);
        if !ok {
            return (
                StatusCode::UNAUTHORIZED,
                json!({"error": "bad_signature", "message": "bad"}).to_string(),
            );
        }
        let reply = json!({
            "link_code": state.link_code,
            "user_code": "BCDF-GHJK",
            "url": "https://dashboard.quaxar.xyz/link?code=BCDF-GHJK",
            "expires_in": 600,
            "interval": 1,
        });
        (StatusCode::OK, reply.to_string())
    };
    let poll = |AxumState(shared): AxumState<LinkRelayShared>, body: String| async move {
        let body: Value = serde_json::from_str(&body).expect("poll body is JSON");
        let mut state = shared.lock().expect("state");
        let known = body == json!({"link_code": state.link_code});
        state.poll_bodies.push(body);
        if !known {
            return (
                StatusCode::NOT_FOUND,
                json!({"error": "unknown_code"}).to_string(),
            );
        }
        let reply = if state.polls.len() > 1 {
            state.polls.pop_front().expect("poll answer")
        } else {
            state
                .polls
                .front()
                .cloned()
                .unwrap_or(json!({"status": "pending"}))
        };
        (StatusCode::OK, reply.to_string())
    };
    let remove = |AxumState(shared): AxumState<LinkRelayShared>, body: String| async move {
        let body: Value = serde_json::from_str(&body).expect("remove body is JSON");
        let ok = verify_link_body(&body, "quaxar-unlink-v1");
        shared.lock().expect("state").removes.push(body);
        if ok {
            (StatusCode::OK, json!({"status": "removed"}).to_string())
        } else {
            (
                StatusCode::UNAUTHORIZED,
                json!({"error": "bad_signature"}).to_string(),
            )
        }
    };
    let router = axum::Router::new()
        .route("/v1/link/start", post(start))
        .route("/v1/link/poll", post(poll))
        .route("/v1/link/remove", post(remove))
        .with_state(Arc::clone(&shared));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let relay = RelayUrl::parse_loopback_for_tests(&format!("ws://127.0.0.1:{port}/v1/connect"))
        .expect("loopback relay");
    (relay, shared)
}

fn link_controller(relay: RelayUrl) -> Arc<PublicUrl> {
    PublicUrl::new(PublicUrlConfig {
        enabled: false,
        name: None,
        relay,
        key: KeyLocation::Memory,
    })
}

/// Call the `public_url` RPC (blocking, as the dispatcher does) and return
/// the result as JSON text.
async fn link_rpc(public_url: &Arc<PublicUrl>, params: Value) -> Result<Value, String> {
    let handle = public_url.handle();
    tokio::task::spawn_blocking(move || {
        handle
            .rpc(&::protocol::JsonValue::from(params))
            .map(|value| serde_json::to_value(&value).expect("json"))
            .map_err(|status| format!("{status:?}"))
    })
    .await
    .expect("join")
}

async fn wait_for_login(public_url: &Arc<PublicUrl>, wanted: &str) -> Value {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let status = link_rpc(public_url, json!({"action": "login_status"}))
            .await
            .expect("login_status");
        if status["login"] == wanted {
            return status;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "login never became {wanted}: {status}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_goes_pending_then_linked_and_never_shows_the_link_code() {
    let (relay, shared) = start_link_relay(vec![
        json!({"status": "pending"}),
        json!({"status": "linked", "email": "a***@gmail.com"}),
    ])
    .await;
    let public_url = link_controller(relay);
    let link_code = shared.lock().expect("state").link_code.clone();
    let mut outputs = Vec::new();

    let status = link_rpc(&public_url, json!({})).await.expect("status");
    assert_eq!(status["login"], "none", "{status}");
    let none = link_rpc(&public_url, json!({"action": "login_status"}))
        .await
        .expect("login_status");
    assert_eq!(
        none,
        json!({"login": "none", "email": null, "url": null, "user_code": null, "expires_at": null, "last_error": null})
    );

    let login = link_rpc(&public_url, json!({"action": "login"}))
        .await
        .expect("login");
    assert_eq!(
        login,
        json!({
            "user_code": "BCDF-GHJK",
            "url": "https://dashboard.quaxar.xyz/link?code=BCDF-GHJK",
            "expires_in": 600,
        })
    );
    outputs.push(login);
    // The relay verified the signed start body (it answered 200).
    {
        let state = shared.lock().expect("state");
        assert_eq!(state.starts.len(), 1);
        assert_eq!(
            state.starts[0]["public_key"].as_str(),
            public_url.status().public_key.as_deref()
        );
    }

    let pending = link_rpc(&public_url, json!({"action": "login_status"}))
        .await
        .expect("login_status");
    assert_eq!(pending["login"], "pending", "{pending}");
    assert_eq!(pending["user_code"], "BCDF-GHJK");
    assert!(pending["expires_at"].as_u64().is_some());
    outputs.push(pending);
    // A second login while one is pending returns the same code.
    let again = link_rpc(&public_url, json!({"action": "login"}))
        .await
        .expect("login");
    assert_eq!(again["user_code"], "BCDF-GHJK");
    assert_eq!(shared.lock().expect("state").starts.len(), 1);
    outputs.push(again);

    let linked = wait_for_login(&public_url, "linked").await;
    assert_eq!(linked["email"], "a***@gmail.com", "{linked}");
    outputs.push(linked);
    let status = link_rpc(&public_url, json!({"action": "status"}))
        .await
        .expect("status");
    assert_eq!(status["login"], "linked");
    outputs.push(status);
    {
        let state = shared.lock().expect("state");
        assert!(state.poll_bodies.len() >= 2, "polled until linked");
        assert!(
            state
                .poll_bodies
                .iter()
                .all(|body| *body == json!({"link_code": link_code}))
        );
    }
    // Polling stopped once linked.
    let polls = shared.lock().expect("state").poll_bodies.len();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(shared.lock().expect("state").poll_bodies.len(), polls);

    let logout = link_rpc(&public_url, json!({"action": "logout"}))
        .await
        .expect("logout");
    assert_eq!(logout["login"], "none", "{logout}");
    assert_eq!(logout["logged_out"], true);
    outputs.push(logout);
    assert_eq!(shared.lock().expect("state").removes.len(), 1);

    for output in outputs {
        assert!(
            !output.to_string().contains(&link_code),
            "link code leaked: {output}"
        );
        assert!(output.get("link_code").is_none());
    }
    assert!(!format!("{public_url:?}").contains(&link_code));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_expired_and_denied_stop_polling() {
    for (answer, state) in [("expired", "expired"), ("denied", "denied")] {
        let (relay, shared) = start_link_relay(vec![json!({"status": answer})]).await;
        let public_url = link_controller(relay);
        link_rpc(&public_url, json!({"action": "login"}))
            .await
            .expect("login");
        let status = wait_for_login(&public_url, state).await;
        assert_eq!(status["email"], Value::Null, "{status}");
        let polls = shared.lock().expect("state").poll_bodies.len();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(
            shared.lock().expect("state").poll_bodies.len(),
            polls,
            "{answer}: polling must stop"
        );
        // A new login starts a new link.
        link_rpc(&public_url, json!({"action": "login"}))
            .await
            .expect("login again");
        assert_eq!(shared.lock().expect("state").starts.len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_against_an_unreachable_relay_reports_an_error() {
    // Nothing listens on this port once the listener is dropped.
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    let relay = RelayUrl::parse_loopback_for_tests(&format!("ws://127.0.0.1:{port}/v1/connect"))
        .expect("relay");
    let public_url = link_controller(relay);
    let error = link_rpc(&public_url, json!({"action": "login"}))
        .await
        .expect_err("unreachable");
    assert!(error.contains("cannot connect"), "{error}");
    let status = link_rpc(&public_url, json!({"action": "login_status"}))
        .await
        .expect("login_status");
    assert_eq!(status["login"], "error");
    assert!(
        status["last_error"]
            .as_str()
            .unwrap_or("")
            .contains("cannot connect")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn login_required_and_name_limit_stop_the_client() {
    let _lock = lane_counter_lock();
    for code in ["login_required", "name_limit"] {
        let mut relay = FakeRelay::start(Mode::Error(code)).await;
        let public_url = PublicUrl::new(relay.config(None));
        public_url.install_router(test_router(&TestDispatcher::default()));
        public_url
            .start(Some("my-custom-1".to_owned()))
            .expect("start");
        let conn = relay.next_conn().await;
        assert_eq!(conn.hello["name"], "my-custom-1");
        let status = wait_for(&public_url, |status| status.state == State::Error).await;
        let error = status.last_error.unwrap_or_default();
        assert!(error.contains(code), "{code}: {error}");
        assert!(error.ends_with(": no"), "relay message kept: {error}");
        relay.no_new_conn(Duration::from_secs(3)).await;
    }
}

#[test]
fn link_actions_reject_a_name() {
    let public_url = link_controller(
        RelayUrl::parse_loopback_for_tests("ws://127.0.0.1:9/v1/connect").expect("relay"),
    );
    for action in ["login", "login_status", "logout"] {
        let params = ::protocol::JsonValue::from(json!({"action": action, "name": "x-y-z"}));
        assert!(public_url.handle().rpc(&params).is_err(), "{action}");
    }
}
