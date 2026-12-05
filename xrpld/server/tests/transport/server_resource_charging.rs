//! Per-client resource charging of RPC requests.
//!
//! rippled `ServerHandler::processRequest` (HTTP, including batch) and
//! `ServerHandler::processSession` (WebSocket) in
//! src/xrpld/rpc/detail/ServerHandler.cpp charge every request to the
//! client's `resource::Consumer`: unlimited roles get an unlimited endpoint,
//! others an inbound endpoint keyed by the remote IP (or the forwarded-for
//! address behind a secure gateway). A consumer over the drop threshold is
//! refused, a malformed or forbidden request is charged `kFeeMalformedRpc`,
//! and a served request is charged the handler's `loadType` and gets
//! `"warning": "load"` when the consumer is over the warning threshold.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use app::ServerPortSetup;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use basics::chrono::ManualStopwatch;
use futures::{SinkExt, StreamExt};
use protocol::JsonValue;
use rpc::resource::{NullCollector, NullJournal, ResourceManager};
use serde_json::{Value, json};
use server::{RpcDispatcher, RpcReply, RpcRequest, RpcServer};
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// Answers `{"ok": true}`; `heavy` sets the load type like
/// `context.loadType = kFeeHeavyBurdenRpc`.
#[derive(Default)]
struct LoadDispatcher {
    calls: AtomicUsize,
}

impl RpcDispatcher for LoadDispatcher {
    fn dispatch(&self, request: RpcRequest<'_>) -> RpcReply {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if request.method == "heavy" {
            rpc::set_load_type(rpc::RpcLoadType::HeavyBurden);
        }
        RpcReply::result(JsonValue::Object(BTreeMap::from([(
            "ok".to_owned(),
            JsonValue::Bool(true),
        )])))
    }
}

struct Fixture {
    dispatcher: Arc<LoadDispatcher>,
    manager: Arc<ResourceManager>,
}

struct SharedDispatcher(Arc<LoadDispatcher>);

impl RpcDispatcher for SharedDispatcher {
    fn dispatch(&self, request: RpcRequest<'_>) -> RpcReply {
        self.0.dispatch(request)
    }
}

fn port(admin_loopback: bool, gateway_loopback: bool) -> ServerPortSetup {
    let loopback = || vec!["127.0.0.0/8".parse().expect("loopback should parse")];
    ServerPortSetup {
        name: "port_rpc".to_owned(),
        ip: "127.0.0.1".to_owned(),
        port: 5005,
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
        admin_nets_v4: if admin_loopback {
            loopback()
        } else {
            Vec::new()
        },
        admin_nets_v6: Vec::new(),
        secure_gateway_nets_v4: if gateway_loopback {
            loopback()
        } else {
            Vec::new()
        },
        secure_gateway_nets_v6: Vec::new(),
        standalone_mode: false,
        send_queue_limit: 100,
    }
}

impl Fixture {
    fn new() -> Self {
        // A frozen clock keeps balances exact (no decay between requests).
        let manager = Arc::new(ResourceManager::new_with_clock(
            Arc::new(NullCollector),
            Arc::new(NullJournal),
            Arc::new(ManualStopwatch::new(Instant::now())),
        ));
        Self {
            dispatcher: Arc::new(LoadDispatcher::default()),
            manager,
        }
    }

    fn server(&self, admin_loopback: bool, gateway_loopback: bool) -> RpcServer<SharedDispatcher> {
        RpcServer::with_server_port(
            SharedDispatcher(Arc::clone(&self.dispatcher)),
            &port(admin_loopback, gateway_loopback),
        )
        .expect("server port should build")
        .with_resource_manager(Arc::clone(&self.manager))
    }

    fn calls(&self) -> usize {
        self.dispatcher.calls.load(Ordering::SeqCst)
    }

    fn balance(&self, ip: IpAddr) -> i64 {
        self.manager
            .new_inbound_endpoint(SocketAddr::new(ip, 0))
            .balance()
    }

    /// Charge `ip` until its balance reaches `target`.
    fn charge_to(&self, ip: IpAddr, target: i64) {
        let consumer = self.manager.new_inbound_endpoint(SocketAddr::new(ip, 0));
        while consumer.balance() < target {
            consumer.charge(rpc::resource::FEE_HEAVY_BURDEN_RPC.clone());
        }
    }
}

fn post(path: &str, body: Value) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("request should build");
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(LOCALHOST, 51_234)));
    request
}

async fn send(server: RpcServer<SharedDispatcher>, request: Request<Body>) -> (StatusCode, String) {
    let response = server
        .router()
        .oneshot(request)
        .await
        .expect("router should respond");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body should read");
    (
        status,
        String::from_utf8(body.to_vec()).expect("utf-8 body"),
    )
}

fn method(name: &str) -> Value {
    json!({"method": name, "params": [{}]})
}

#[tokio::test]
async fn http_request_is_charged_the_handler_load_type() {
    let fixture = Fixture::new();
    let (status, _) = send(fixture.server(false, false), post("/", method("heavy"))).await;
    assert_eq!(status, StatusCode::OK);
    // kFeeHeavyBurdenRpc 3000, balance is the decaying sum / 32.
    assert_eq!(fixture.balance(LOCALHOST), 3_000 / 32);

    for _ in 0..32 {
        send(fixture.server(false, false), post("/", method("ping"))).await;
    }
    // 32 x kFeeReferenceRpc (20).
    assert_eq!(fixture.balance(LOCALHOST), (3_000 + 32 * 20) / 32);
}

#[tokio::test]
async fn http_overloaded_client_gets_503_and_is_not_dispatched() {
    let fixture = Fixture::new();
    fixture.charge_to(LOCALHOST, rpc::resource::DROP_THRESHOLD);
    let (status, body) = send(fixture.server(false, false), post("/", method("ping"))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, "Server is overloaded\r\n");
    assert_eq!(fixture.calls(), 0);
}

#[tokio::test]
async fn http_unlimited_client_is_not_refused() {
    let fixture = Fixture::new();
    fixture.charge_to(LOCALHOST, rpc::resource::DROP_THRESHOLD);
    let (status, body) = send(fixture.server(true, false), post("/", method("ping"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(fixture.calls(), 1);
    assert!(!body.contains("warning"), "{body}");
}

#[tokio::test]
async fn http_client_over_the_warning_threshold_gets_load_warning() {
    let fixture = Fixture::new();
    fixture.charge_to(LOCALHOST, rpc::resource::WARNING_THRESHOLD);
    let (status, body) = send(fixture.server(false, false), post("/", method("ping"))).await;
    assert_eq!(status, StatusCode::OK);
    let reply: Value = serde_json::from_str(&body).expect("json reply");
    assert_eq!(reply["result"]["warning"], json!("load"), "{body}");
    assert_eq!(reply["result"]["ok"], json!(true));
}

#[tokio::test]
async fn http_admin_method_from_guest_is_forbidden_and_charged_malformed() {
    let fixture = Fixture::new();
    let (status, body) = send(fixture.server(false, false), post("/", method("stop"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, "Forbidden\r\n");
    assert_eq!(fixture.calls(), 0);
    // kFeeMalformedRpc 100.
    assert_eq!(fixture.balance(LOCALHOST), 100 / 32);
}

#[tokio::test]
async fn http_request_without_method_is_charged_malformed() {
    let fixture = Fixture::new();
    for _ in 0..32 {
        send(
            fixture.server(false, false),
            post("/", json!({"params": [{}]})),
        )
        .await;
    }
    assert_eq!(fixture.calls(), 0);
    assert_eq!(fixture.balance(LOCALHOST), 100);
}

/// rippled `newInboundEndpoint(remote, role == PROXY, forwardedFor)`: a
/// request from a secure gateway without `X-User` is charged to the
/// forwarded-for address.
#[tokio::test]
async fn http_proxy_request_is_charged_to_the_forwarded_address() {
    let fixture = Fixture::new();
    let mut request = post("/", method("heavy"));
    request.headers_mut().insert(
        header::HeaderName::from_static("x-forwarded-for"),
        header::HeaderValue::from_static("203.0.113.9"),
    );
    let (status, _) = send(fixture.server(false, true), request).await;
    assert_eq!(status, StatusCode::OK);
    let forwarded: IpAddr = "203.0.113.9".parse().expect("address");
    assert_eq!(fixture.balance(forwarded), 3_000 / 32);
    assert_eq!(fixture.balance(LOCALHOST), 0);
}

/// rippled batch: an overloaded client gets a per-entry
/// `{"error": {"code": -32604, "message": "Server is overloaded"}}`.
#[tokio::test]
async fn batch_entries_from_an_overloaded_client_report_server_overloaded() {
    let fixture = Fixture::new();
    fixture.charge_to(LOCALHOST, rpc::resource::DROP_THRESHOLD);
    let (status, body) = send(
        fixture.server(false, false),
        post("/v2/batch", json!([method("ping"), method("ping")])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reply: Value = serde_json::from_str(&body).expect("json reply");
    let entries = reply.as_array().expect("batch reply is an array");
    assert_eq!(entries.len(), 2);
    for entry in entries {
        assert_eq!(
            entry["error"],
            json!({"code": -32604, "message": "Server is overloaded"}),
            "{body}"
        );
    }
    assert_eq!(fixture.calls(), 0);
}

#[tokio::test]
async fn batch_entries_are_charged_their_load_types() {
    let fixture = Fixture::new();
    let (status, _) = send(
        fixture.server(false, false),
        post("/v2/batch", json!([method("heavy"), method("heavy")])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fixture.balance(LOCALHOST), 6_000 / 32);
}

async fn serve(server: RpcServer<SharedDispatcher>) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener should bind");
    let addr = listener.local_addr().expect("local addr");
    let task = tokio::spawn(async move {
        server.serve(listener).await.expect("server should run");
    });
    (addr, task)
}

async fn next_message(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Message {
    tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("websocket reply in time")
        .expect("websocket stream open")
        .expect("websocket message")
}

/// rippled `processSession`: the reply is charged; over the warning threshold
/// the response object (not `result`) carries `"warning": "load"`.
#[tokio::test]
async fn websocket_request_is_charged_and_warned() {
    let fixture = Fixture::new();
    let (addr, task) = serve(fixture.server(false, false)).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("websocket connects");

    socket
        .send(Message::text(
            json!({"command": "heavy", "id": 1}).to_string(),
        ))
        .await
        .expect("send");
    let Message::Text(text) = next_message(&mut socket).await else {
        panic!("expected a text reply");
    };
    let reply: Value = serde_json::from_str(&text).expect("json reply");
    assert_eq!(reply["status"], json!("success"), "{text}");
    assert!(reply.get("warning").is_none(), "{text}");
    assert_eq!(fixture.balance(LOCALHOST), 3_000 / 32);

    fixture.charge_to(LOCALHOST, rpc::resource::WARNING_THRESHOLD);
    socket
        .send(Message::text(
            json!({"command": "ping", "id": 2}).to_string(),
        ))
        .await
        .expect("send");
    let Message::Text(text) = next_message(&mut socket).await else {
        panic!("expected a text reply");
    };
    let reply: Value = serde_json::from_str(&text).expect("json reply");
    assert_eq!(reply["warning"], json!("load"), "{text}");
    assert_eq!(reply["result"]["ok"], json!(true), "{text}");
    task.abort();
}

/// rippled `processSession`: an overloaded consumer's session is closed with
/// `policy_error` "threshold exceeded" and the request is not run.
#[tokio::test]
async fn websocket_overloaded_client_is_closed_with_threshold_exceeded() {
    let fixture = Fixture::new();
    let (addr, task) = serve(fixture.server(false, false)).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("websocket connects");
    fixture.charge_to(LOCALHOST, rpc::resource::DROP_THRESHOLD);

    socket
        .send(Message::text(
            json!({"command": "ping", "id": 1}).to_string(),
        ))
        .await
        .expect("send");
    let Message::Close(Some(frame)) = next_message(&mut socket).await else {
        panic!("expected a close frame");
    };
    assert_eq!(u16::from(frame.code), 1008);
    assert_eq!(frame.reason.as_str(), "threshold exceeded");
    assert_eq!(fixture.calls(), 0);
    task.abort();
}

/// rippled `processSession`: an admin-only command from a guest gets
/// `forbidden` and is charged `kFeeMalformedRpc`.
#[tokio::test]
async fn websocket_admin_method_from_guest_is_forbidden_and_charged_malformed() {
    let fixture = Fixture::new();
    let (addr, task) = serve(fixture.server(false, false)).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("websocket connects");
    socket
        .send(Message::text(
            json!({"command": "stop", "id": 1}).to_string(),
        ))
        .await
        .expect("send");
    let Message::Text(text) = next_message(&mut socket).await else {
        panic!("expected a text reply");
    };
    let reply: Value = serde_json::from_str(&text).expect("json reply");
    assert_eq!(reply["status"], json!("error"), "{text}");
    assert_eq!(reply["error"], json!("forbidden"), "{text}");
    assert_eq!(reply["error_code"], json!(3), "{text}");
    assert_eq!(reply["error_message"], json!("Bad credentials."), "{text}");
    assert_eq!(fixture.calls(), 0);
    assert_eq!(fixture.balance(LOCALHOST), 100 / 32);
    task.abort();
}

/// rippled `processSession`: a message without `command`/`method` is
/// answered `missingCommand` and charged `kFeeMalformedRpc`; so is an invalid
/// `api_version`. quaxar sent no reply to the first and charged neither.
#[tokio::test]
async fn websocket_malformed_messages_are_answered_and_charged_malformed() {
    let fixture = Fixture::new();
    let (addr, task) = serve(fixture.server(false, false)).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("websocket connects");

    socket
        .send(Message::text(json!({"id": 5, "foo": 1}).to_string()))
        .await
        .expect("send");
    let Message::Text(text) = next_message(&mut socket).await else {
        panic!("expected a text reply");
    };
    let reply: Value = serde_json::from_str(&text).expect("json reply");
    assert_eq!(
        reply,
        json!({"type": "response", "status": "error", "error": "missingCommand",
               "id": 5, "request": {"id": 5, "foo": 1}})
    );

    for _ in 0..31 {
        socket
            .send(Message::text(
                json!({"command": "ping", "api_version": 99}).to_string(),
            ))
            .await
            .expect("send");
        let Message::Text(text) = next_message(&mut socket).await else {
            panic!("expected a text reply");
        };
        assert!(text.contains("invalid_API_version"), "{text}");
    }
    assert_eq!(fixture.calls(), 0);
    // 32 x kFeeMalformedRpc (100).
    assert_eq!(fixture.balance(LOCALHOST), 100);
    task.abort();
}

/// A request padded past rippled `tuning::kMaxRequestSize` (1,000,000 bytes).
fn oversized_ping() -> Value {
    json!({"method": "ping", "params": [{"padding": "x".repeat(1_000_000)}]})
}

/// rippled `processRequest` answers a body over `kMaxRequestSize` with 400
/// before parsing it.
#[tokio::test]
async fn http_request_over_the_size_cap_is_rejected() {
    let fixture = Fixture::new();
    let (status, _) = send(fixture.server(false, false), post("/", oversized_ping())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(fixture.calls(), 0);
}

/// rippled `onWSMessage` answers a message over `kMaxRequestSize` with an
/// error and does not run it.
#[tokio::test]
async fn websocket_message_over_the_size_cap_is_rejected() {
    let fixture = Fixture::new();
    let (addr, task) = serve(fixture.server(false, false)).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
        .await
        .expect("websocket connects");
    let mut request = oversized_ping();
    request["command"] = json!("ping");
    socket
        .send(Message::text(request.to_string()))
        .await
        .expect("send");
    let Message::Text(text) = next_message(&mut socket).await else {
        panic!("expected a text reply");
    };
    let reply: Value = serde_json::from_str(&text).expect("json reply");
    assert_eq!(
        reply["status"],
        json!("error"),
        "{}",
        &text[..text.len().min(200)]
    );
    assert_eq!(fixture.calls(), 0);
    task.abort();
}

/// rippled ebc499e908: an overloaded consumer is disconnected, and charged
/// `kFeeDrop`, once per batch, not once per element.
#[tokio::test]
async fn an_overloaded_batch_is_charged_the_drop_fee_once() {
    let fixture = Fixture::new();
    fixture.charge_to(LOCALHOST, rpc::resource::DROP_THRESHOLD);
    let before = fixture.balance(LOCALHOST);
    let (status, body) = send(
        fixture.server(false, false),
        post(
            "/v2/batch",
            json!([
                method("ping"),
                method("ping"),
                method("ping"),
                method("ping")
            ]),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reply: Value = serde_json::from_str(&body).expect("json reply");
    assert_eq!(reply.as_array().expect("array").len(), 4);
    // kFeeDrop is 6000; the balance is the decaying sum / 32.
    assert_eq!(fixture.balance(LOCALHOST) - before, 6_000 / 32, "{body}");
    assert_eq!(fixture.calls(), 0);
}
