//! Serving forwarded streams.
//!
//! Every `request` / `ws_open` frame becomes one in-memory HTTP/1.1
//! connection (`tokio::io::duplex`) to the server's own RPC router, built
//! with the `public_url` port policy (never admin). Nothing else on the
//! machine is reachable: there is no socket, no file and no other service on
//! the far side of the duplex.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::connect_info::IntoMakeServiceWithConnectInfo;
use base64::Engine;
use futures::{SinkExt, StreamExt};
use http::{HeaderName, HeaderValue, Method, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::service::TowerToHyperService;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tower::Service;

use super::protocol::NodeFrame;

/// The router's service factory; `call(client_addr)` yields the service for
/// one connection with `ConnectInfo` set to the client address.
pub(crate) type MakeService = IntoMakeServiceWithConnectInfo<Router, SocketAddr>;

const MIB: usize = 1024 * 1024;

/// Request headers passed into the node. Everything else is dropped.
const ALLOWED_HEADERS: &[&str] = &[
    "content-type",
    "accept",
    "user-agent",
    "origin",
    "sec-websocket-protocol",
];

/// Response headers passed back to the relay.
const RESPONSE_HEADERS: &[&str] = &["content-type", "etag"];

const MAX_HEADERS: usize = 32;
const MAX_HEADER_VALUE: usize = 4096;
const MAX_PATH: usize = 2048;

#[derive(Debug, Clone)]
pub(crate) struct Limits {
    /// Largest request body forwarded (design: 1 MiB, else 413).
    pub max_body: usize,
    /// Largest client WebSocket message forwarded (1 MiB, else close 1009).
    pub max_ws_message: usize,
    /// Concurrent streams (256, else 503 / ws_reject 503).
    pub max_streams: usize,
    /// Time for one HTTP request (30 s, else 504).
    pub request_timeout: Duration,
    /// Largest response body or node WebSocket message sent back.
    pub max_response: usize,
    /// Largest frame sent to the relay (it closes the tunnel on frames over
    /// 8 MiB). A bigger response is answered 502, a bigger node WebSocket
    /// message closes that stream with 1009.
    pub max_out_frame: usize,
    /// Largest relay frame parsed; bigger frames are ignored.
    pub max_frame: usize,
    /// Client WebSocket bytes queued towards the node across all streams.
    pub ws_buffer_budget: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_body: MIB,
            max_ws_message: MIB,
            max_streams: 256,
            request_timeout: Duration::from_secs(30),
            // 6 MiB is 8 MiB of base64.
            max_response: 6 * MIB,
            max_out_frame: 8 * MIB - 64 * 1024,
            // A 1 MiB body is ~1.4 MiB of base64 plus the frame around it.
            max_frame: 4 * MIB,
            ws_buffer_budget: 64 * MIB,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub streams_active: AtomicUsize,
    pub requests_served: AtomicU64,
}

enum WsIn {
    Text(String),
    Close(u16),
}

struct Slot {
    generation: u64,
    abort: Option<AbortHandle>,
    ws: Option<mpsc::Sender<WsIn>>,
}

/// Streams of one relay session.
pub(crate) struct StreamServer {
    make_service: MakeService,
    limits: Limits,
    host: HeaderValue,
    outbound: mpsc::Sender<Message>,
    streams: Mutex<HashMap<u32, Slot>>,
    counters: Arc<Counters>,
    next_generation: AtomicU64,
    ws_buffered: AtomicUsize,
}

enum Admit {
    Spawned,
    Full,
    Duplicate,
}

impl StreamServer {
    pub fn new(
        make_service: MakeService,
        limits: Limits,
        host: &str,
        outbound: mpsc::Sender<Message>,
        counters: Arc<Counters>,
    ) -> Arc<Self> {
        let host =
            HeaderValue::from_str(host).unwrap_or_else(|_| HeaderValue::from_static("localhost"));
        Arc::new(Self {
            make_service,
            limits,
            host,
            outbound,
            streams: Mutex::new(HashMap::new()),
            counters,
            next_generation: AtomicU64::new(1),
            ws_buffered: AtomicUsize::new(0),
        })
    }

    fn streams(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Slot>> {
        self.streams
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn publish_count(&self, streams: &HashMap<u32, Slot>) {
        self.counters
            .streams_active
            .store(streams.len(), Ordering::Relaxed);
    }

    /// End every stream (the relay session is gone).
    pub fn shutdown(&self) {
        let mut streams = self.streams();
        for (_, slot) in streams.drain() {
            if let Some(abort) = slot.abort {
                abort.abort();
            }
        }
        self.publish_count(&streams);
        self.ws_buffered.store(0, Ordering::Relaxed);
    }

    pub async fn send(&self, frame: NodeFrame) {
        let _ = self.send_checked(frame).await;
    }

    /// Send `frame` unless it is over the relay's frame limit.
    async fn send_checked(&self, frame: NodeFrame) -> bool {
        let text = frame.to_text();
        if text.len() > self.limits.max_out_frame {
            return false;
        }
        let _ = self.outbound.send(Message::text(text)).await;
        true
    }

    async fn send_status(&self, id: u32, status: StatusCode) {
        self.send(NodeFrame::Response {
            id,
            status: status.as_u16(),
            headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
            body: base64::engine::general_purpose::STANDARD
                .encode(status.canonical_reason().unwrap_or("Error").as_bytes()),
        })
        .await;
    }

    fn admit<F>(self: &Arc<Self>, id: u32, ws: Option<mpsc::Sender<WsIn>>, task: F) -> Admit
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut streams = self.streams();
        if streams.contains_key(&id) {
            return Admit::Duplicate;
        }
        if streams.len() >= self.limits.max_streams {
            return Admit::Full;
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        streams.insert(
            id,
            Slot {
                generation,
                abort: None,
                ws,
            },
        );
        self.publish_count(&streams);
        let this = Arc::clone(self);
        let handle = tokio::spawn(async move {
            task.await;
            this.finish(id, generation);
        });
        if let Some(slot) = streams.get_mut(&id) {
            slot.abort = Some(handle.abort_handle());
        }
        Admit::Spawned
    }

    fn finish(&self, id: u32, generation: u64) {
        let mut streams = self.streams();
        if streams
            .get(&id)
            .is_some_and(|slot| slot.generation == generation)
        {
            streams.remove(&id);
        }
        self.publish_count(&streams);
    }

    /// Drop a stream at once (its task is aborted, which closes the
    /// in-memory connection).
    fn kill(&self, id: u32) {
        let mut streams = self.streams();
        if let Some(slot) = streams.remove(&id)
            && let Some(abort) = slot.abort
        {
            abort.abort();
        }
        self.publish_count(&streams);
    }

    /// A `request` frame.
    #[allow(clippy::too_many_arguments)]
    pub async fn on_request(
        self: &Arc<Self>,
        id: u32,
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        client_ip: Option<String>,
        body: Option<String>,
    ) {
        let body = body.unwrap_or_default();
        // Refuse before decoding: base64 is 4 bytes per 3.
        if body.len() > self.limits.max_body.div_ceil(3) * 4 + 4 {
            return self.send_status(id, StatusCode::PAYLOAD_TOO_LARGE).await;
        }
        let Some(body) = decode_body(&body) else {
            tracing::debug!(target: "server", id, "public URL request body is not base64");
            return self.send_status(id, StatusCode::BAD_REQUEST).await;
        };
        if body.len() > self.limits.max_body {
            return self.send_status(id, StatusCode::PAYLOAD_TOO_LARGE).await;
        }
        let method = match method.as_str() {
            "GET" => Method::GET,
            "POST" => Method::POST,
            "OPTIONS" => Method::OPTIONS,
            _ => return self.send_status(id, StatusCode::METHOD_NOT_ALLOWED).await,
        };
        let Some(path) = valid_path(&path) else {
            return self.send_status(id, StatusCode::BAD_REQUEST).await;
        };
        let request = HttpForward {
            method,
            path,
            headers: filter_headers(&headers),
            body,
            client_addr: client_addr(client_ip.as_deref()),
        };
        let this = Arc::clone(self);
        let admitted = self.admit(id, None, async move {
            let status_reply = match tokio::time::timeout(
                this.limits.request_timeout,
                forward_http(
                    &this.make_service,
                    &this.host,
                    request,
                    this.limits.max_response,
                ),
            )
            .await
            {
                Ok(Ok(frame)) => {
                    let (status, headers, body) = frame;
                    this.counters
                        .requests_served
                        .fetch_add(1, Ordering::Relaxed);
                    let sent = this
                        .send_checked(NodeFrame::Response {
                            id,
                            status,
                            headers,
                            body: base64::engine::general_purpose::STANDARD.encode(body),
                        })
                        .await;
                    if sent {
                        return;
                    }
                    StatusCode::BAD_GATEWAY
                }
                Ok(Err(status)) => status,
                Err(_) => StatusCode::GATEWAY_TIMEOUT,
            };
            this.send_status(id, status_reply).await;
        });
        match admitted {
            Admit::Spawned => {}
            Admit::Full => self.send_status(id, StatusCode::SERVICE_UNAVAILABLE).await,
            Admit::Duplicate => {
                tracing::debug!(target: "server", id, "public URL request reuses a live stream id; ignored");
            }
        }
    }

    /// A `ws_open` frame.
    pub async fn on_ws_open(
        self: &Arc<Self>,
        id: u32,
        path: String,
        headers: Vec<(String, String)>,
        client_ip: Option<String>,
    ) {
        let Some(path) = valid_path(&path) else {
            return self
                .send(NodeFrame::WsReject {
                    id,
                    status: StatusCode::BAD_REQUEST.as_u16(),
                })
                .await;
        };
        let (sender, receiver) = mpsc::channel(32);
        let open = WsForward {
            path,
            headers: filter_headers(&headers),
            client_addr: client_addr(client_ip.as_deref()),
        };
        let this = Arc::clone(self);
        let admitted = self.admit(id, Some(sender), async move {
            this.run_ws(id, open, receiver).await;
        });
        match admitted {
            Admit::Spawned => {}
            Admit::Full => {
                self.send(NodeFrame::WsReject {
                    id,
                    status: StatusCode::SERVICE_UNAVAILABLE.as_u16(),
                })
                .await;
            }
            Admit::Duplicate => {
                tracing::debug!(target: "server", id, "public URL ws_open reuses a live stream id; ignored");
            }
        }
    }

    /// A `ws_message` frame.
    pub async fn on_ws_message(self: &Arc<Self>, id: u32, text: String) {
        let sender = self.streams().get(&id).and_then(|slot| slot.ws.clone());
        let Some(sender) = sender else {
            tracing::debug!(target: "server", id, "public URL ws_message for an unknown stream; ignored");
            return;
        };
        if text.len() > self.limits.max_ws_message {
            tracing::debug!(target: "server", id, len = text.len(), "public URL WebSocket message too large; closing 1009");
            self.send(NodeFrame::WsClose { id, code: 1009 }).await;
            if sender.try_send(WsIn::Close(1009)).is_err() {
                self.kill(id);
            }
            return;
        }
        let len = text.len();
        let buffered = self.ws_buffered.fetch_add(len, Ordering::AcqRel) + len;
        if buffered > self.limits.ws_buffer_budget || sender.try_send(WsIn::Text(text)).is_err() {
            self.ws_buffered.fetch_sub(len, Ordering::AcqRel);
            tracing::debug!(target: "server", id, "public URL WebSocket client sends faster than the node reads; closing 1008");
            self.send(NodeFrame::WsClose { id, code: 1008 }).await;
            self.kill(id);
        }
    }

    /// A `ws_close` frame.
    pub fn on_ws_close(self: &Arc<Self>, id: u32, code: Option<u16>) {
        let sender = self.streams().get(&id).and_then(|slot| slot.ws.clone());
        let Some(sender) = sender else {
            tracing::debug!(target: "server", id, "public URL ws_close for an unknown stream; ignored");
            return;
        };
        if sender.try_send(WsIn::Close(code.unwrap_or(1000))).is_err() {
            self.kill(id);
        }
    }

    async fn run_ws(self: Arc<Self>, id: u32, open: WsForward, mut receiver: mpsc::Receiver<WsIn>) {
        let opened = tokio::time::timeout(
            self.limits.request_timeout,
            open_ws(
                &self.make_service,
                &self.host,
                open,
                self.limits.max_response,
            ),
        )
        .await;
        let mut open = match opened {
            Ok(Ok(open)) => open,
            Ok(Err(status)) => {
                // The relay accepts 400-599 only.
                let status = if (400..=599).contains(&status.as_u16()) {
                    status
                } else {
                    StatusCode::BAD_GATEWAY
                };
                return self
                    .send(NodeFrame::WsReject {
                        id,
                        status: status.as_u16(),
                    })
                    .await;
            }
            Err(_) => {
                return self
                    .send(NodeFrame::WsReject {
                        id,
                        status: StatusCode::GATEWAY_TIMEOUT.as_u16(),
                    })
                    .await;
            }
        };
        self.send(NodeFrame::WsAccept { id }).await;
        let socket = &mut open.socket;
        loop {
            tokio::select! {
                incoming = receiver.recv() => match incoming {
                    Some(WsIn::Text(text)) => {
                        self.ws_buffered.fetch_sub(text.len(), Ordering::AcqRel);
                        if socket.send(Message::text(text)).await.is_err() {
                            self.send(NodeFrame::WsClose { id, code: 1011 }).await;
                            break;
                        }
                    }
                    Some(WsIn::Close(code)) => {
                        let _ = socket
                            .close(Some(CloseFrame {
                                code: CloseCode::from(code),
                                reason: "".into(),
                            }))
                            .await;
                        break;
                    }
                    None => {
                        let _ = socket.close(None).await;
                        break;
                    }
                },
                local = socket.next() => match local {
                    Some(Ok(Message::Text(text))) => {
                        if text.len() > self.limits.max_response {
                            self.send(NodeFrame::WsClose { id, code: 1009 }).await;
                            break;
                        }
                        let sent = self
                            .send_checked(NodeFrame::WsMessage {
                                id,
                                text: text.as_str().to_owned(),
                            })
                            .await;
                        if !sent {
                            self.send(NodeFrame::WsClose { id, code: 1009 }).await;
                            break;
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let code = frame.map_or(1000, |frame| u16::from(frame.code));
                        self.send(NodeFrame::WsClose { id, code }).await;
                        break;
                    }
                    // Binary is not part of the protocol; ping/pong are
                    // answered by the WebSocket layer.
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        self.send(NodeFrame::WsClose { id, code: 1011 }).await;
                        break;
                    }
                },
            }
        }
        receiver.close();
        while let Ok(item) = receiver.try_recv() {
            if let WsIn::Text(text) = item {
                self.ws_buffered.fetch_sub(text.len(), Ordering::AcqRel);
            }
        }
    }
}

fn decode_body(body: &str) -> Option<Vec<u8>> {
    let engine = base64::engine::general_purpose::STANDARD;
    engine.decode(body).ok().or_else(|| {
        base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(body)
            .ok()
    })
}

/// An origin-form request target (`/` and `/v2/batch` are the router's
/// routes; anything else is answered 404 by the router).
fn valid_path(path: &str) -> Option<http::uri::PathAndQuery> {
    if !path.starts_with('/') || path.starts_with("//") || path.len() > MAX_PATH {
        return None;
    }
    path.parse::<http::uri::PathAndQuery>().ok()
}

/// `client_ip` as the remote address the router sees (port 0). Anything that
/// is not a bare IP address becomes `0.0.0.0`, charged as one client.
pub(crate) fn client_addr(client_ip: Option<&str>) -> SocketAddr {
    let ip = client_ip
        .and_then(|text| text.trim().parse::<IpAddr>().ok())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    SocketAddr::new(ip, 0)
}

/// Keep only the allow-listed headers, with valid names and values.
pub(crate) fn filter_headers(headers: &[(String, String)]) -> Vec<(HeaderName, HeaderValue)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let name = name.trim().to_ascii_lowercase();
            if !ALLOWED_HEADERS.contains(&name.as_str()) || value.len() > MAX_HEADER_VALUE {
                return None;
            }
            Some((
                HeaderName::from_bytes(name.as_bytes()).ok()?,
                HeaderValue::from_str(value).ok()?,
            ))
        })
        .take(MAX_HEADERS)
        .collect()
}

struct HttpForward {
    method: Method,
    path: http::uri::PathAndQuery,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: Vec<u8>,
    client_addr: SocketAddr,
}

struct WsForward {
    path: http::uri::PathAndQuery,
    headers: Vec<(HeaderName, HeaderValue)>,
    client_addr: SocketAddr,
}

/// Aborts a task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Start the router on the server half of a new in-memory connection and
/// return the client half.
async fn connect_router(
    make_service: &MakeService,
    client_addr: SocketAddr,
) -> (tokio::io::DuplexStream, AbortOnDrop) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let mut make_service = make_service.clone();
    let service = match make_service.call(client_addr).await {
        Ok(service) => service,
        Err(error) => match error {},
    };
    let server = tokio::spawn(async move {
        let service = TowerToHyperService::new(service);
        let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
        if let Err(error) = builder
            .serve_connection_with_upgrades(TokioIo::new(server_io), service)
            .await
        {
            tracing::debug!(target: "server", "public URL stream ended: {error}");
        }
    });
    (client_io, AbortOnDrop(server))
}

fn build_request(
    method: Method,
    path: http::uri::PathAndQuery,
    host: &HeaderValue,
    headers: Vec<(HeaderName, HeaderValue)>,
) -> http::request::Builder {
    let mut builder = http::Request::builder()
        .method(method)
        .uri(http::Uri::from(path))
        .header(http::header::HOST, host.clone());
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    builder
}

type HttpReply = (u16, Vec<(String, String)>, Vec<u8>);

async fn forward_http(
    make_service: &MakeService,
    host: &HeaderValue,
    request: HttpForward,
    max_response: usize,
) -> Result<HttpReply, StatusCode> {
    let (client_io, _server) = connect_router(make_service, request.client_addr).await;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake::<_, axum::body::Body>(TokioIo::new(client_io))
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let _connection = AbortOnDrop(tokio::spawn(async move {
        let _ = connection.await;
    }));
    let length = request.body.len();
    let http_request = build_request(request.method, request.path, host, request.headers)
        .header(http::header::CONTENT_LENGTH, length)
        .body(axum::body::Body::from(request.body))
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let response = sender
        .send_request(http_request)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(axum::body::Body::new(body), max_response)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let headers = parts
        .headers
        .iter()
        .filter(|(name, _)| RESPONSE_HEADERS.contains(&name.as_str()))
        .filter_map(|(name, value)| {
            Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect();
    Ok((parts.status.as_u16(), headers, body.to_vec()))
}

type LocalSocket = WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>;

/// An open local WebSocket and the tasks of its in-memory connection,
/// which end with it.
struct OpenWs {
    socket: LocalSocket,
    _server: AbortOnDrop,
    _connection: AbortOnDrop,
}

async fn open_ws(
    make_service: &MakeService,
    host: &HeaderValue,
    open: WsForward,
    max_message: usize,
) -> Result<OpenWs, StatusCode> {
    let (client_io, server) = connect_router(make_service, open.client_addr).await;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake::<_, axum::body::Body>(TokioIo::new(client_io))
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let connection = AbortOnDrop(tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    }));
    let mut key = [0_u8; 16];
    getrandom::fill(&mut key).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let request = build_request(Method::GET, open.path, host, open.headers)
        .header(http::header::CONNECTION, "Upgrade")
        .header(http::header::UPGRADE, "websocket")
        .header(http::header::SEC_WEBSOCKET_VERSION, "13")
        .header(
            http::header::SEC_WEBSOCKET_KEY,
            base64::engine::general_purpose::STANDARD.encode(key),
        )
        .body(axum::body::Body::empty())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut response = sender
        .send_request(request)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        let status = response.status();
        return Err(if status.is_success() {
            StatusCode::BAD_GATEWAY
        } else {
            status
        });
    }
    let upgraded = hyper::upgrade::on(&mut response)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(max_message))
        .max_frame_size(Some(max_message));
    let socket =
        WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Client, Some(config)).await;
    Ok(OpenWs {
        socket,
        _server: server,
        _connection: connection,
    })
}
