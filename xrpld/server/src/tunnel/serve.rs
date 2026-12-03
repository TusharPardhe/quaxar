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
    /// Frame bytes queued towards the relay and not yet written. A stream
    /// frame that does not fit is answered 503 (HTTP) or closes that
    /// stream with 1013 (WebSocket).
    pub outbound_budget: usize,
    /// Frames queued towards the relay.
    pub outbound_queue: usize,
    /// The node pings the relay this often.
    pub ping_interval: Duration,
    /// A relay silent for this long is gone.
    pub idle_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_body: MIB,
            max_ws_message: MIB,
            max_streams: 256,
            request_timeout: Duration::from_secs(30),
            // 2 MiB is ~2.7 MiB of base64, well under the relay's 8 MiB.
            max_response: 2 * MIB,
            max_out_frame: 8 * MIB - 64 * 1024,
            // A 1 MiB body is ~1.4 MiB of base64 plus the frame around it.
            max_frame: 4 * MIB,
            ws_buffer_budget: 64 * MIB,
            outbound_budget: 32 * MIB,
            outbound_queue: 1024,
            ping_interval: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(90),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub streams_active: AtomicUsize,
    pub requests_served: AtomicU64,
}

/// A client WebSocket message queued towards the node. Its bytes are
/// charged to the shared buffer budget until it is dropped, whether it was
/// written, discarded when its stream was killed, or left in a closed
/// channel.
struct Queued {
    text: String,
    len: usize,
    budget: Arc<AtomicUsize>,
}

impl Drop for Queued {
    fn drop(&mut self) {
        self.budget.fetch_sub(self.len, Ordering::AcqRel);
    }
}

enum WsIn {
    Text(Queued),
    Close(u16),
}

/// Bytes of one frame queued towards the relay, released when dropped (after
/// the writer has sent the frame, or with the frame if it is never sent).
pub(crate) struct Charge {
    len: usize,
    budget: Arc<AtomicUsize>,
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.budget.fetch_sub(self.len, Ordering::AcqRel);
    }
}

/// A frame queued towards the relay.
pub(crate) struct OutFrame {
    pub message: Message,
    pub charge: Charge,
}

/// The queue towards the relay writer, bounded in frames and in bytes.
#[derive(Clone)]
pub(crate) struct Outbound {
    sender: mpsc::Sender<OutFrame>,
    queued: Arc<AtomicUsize>,
    budget: usize,
}

impl Outbound {
    pub fn channel(capacity: usize, budget: usize) -> (Self, mpsc::Receiver<OutFrame>) {
        let (sender, receiver) = mpsc::channel(capacity.max(1));
        let outbound = Self {
            sender,
            queued: Arc::new(AtomicUsize::new(0)),
            budget,
        };
        (outbound, receiver)
    }

    fn charge(&self, len: usize) -> Charge {
        self.queued.fetch_add(len, Ordering::AcqRel);
        Charge {
            len,
            budget: Arc::clone(&self.queued),
        }
    }

    /// Charge `len` bytes unless that takes the queue over budget.
    fn try_charge(&self, len: usize) -> Option<Charge> {
        let charge = self.charge(len);
        let total = self.queued.load(Ordering::Acquire);
        (total <= self.budget).then_some(charge)
    }

    /// Queue a session frame (ping, pong, release, close). These are tiny
    /// and are charged but never refused.
    pub async fn send_control(&self, message: Message) {
        let charge = self.charge(message.len());
        let _ = self.sender.send(OutFrame { message, charge }).await;
    }

    /// Queue a session frame without waiting; dropped when the queue is full.
    pub fn try_send_control(&self, message: Message) -> bool {
        let charge = self.charge(message.len());
        self.sender.try_send(OutFrame { message, charge }).is_ok()
    }

    /// Bytes queued and not yet written.
    #[cfg(test)]
    pub fn queued_bytes(&self) -> usize {
        self.queued.load(Ordering::Acquire)
    }
}

/// What became of a stream frame.
enum Sent {
    Queued,
    /// Over the relay's frame limit; never queued.
    TooLarge,
    /// The outbound byte budget is full; dropped.
    Busy,
    /// The writer did not take it before the deadline; dropped.
    Stalled,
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
    outbound: Outbound,
    streams: Mutex<HashMap<u32, Slot>>,
    counters: Arc<Counters>,
    next_generation: AtomicU64,
    ws_buffered: Arc<AtomicUsize>,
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
        outbound: Outbound,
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
            ws_buffered: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Client WebSocket bytes queued towards the node.
    #[cfg(test)]
    pub(crate) fn ws_buffered(&self) -> usize {
        self.ws_buffered.load(Ordering::Acquire)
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
    }

    /// Queue a small stream frame (status, accept, reject, close) within
    /// the request deadline; it is dropped (and logged) if it cannot be.
    pub async fn send(&self, frame: NodeFrame) {
        let deadline = tokio::time::Instant::now() + self.limits.request_timeout;
        self.send_by(frame, deadline).await;
    }

    async fn send_by(&self, frame: NodeFrame, deadline: tokio::time::Instant) {
        match self.send_frame(frame, deadline).await {
            Sent::Queued => {}
            Sent::TooLarge => {
                tracing::debug!(target: "server", "public URL frame over the relay limit; dropped");
            }
            Sent::Busy | Sent::Stalled => {
                tracing::debug!(target: "server", "public URL relay writer is backed up; frame dropped");
            }
        }
    }

    /// Queue `frame` unless it is over the relay's frame limit or the
    /// outbound byte budget, waiting for a queue slot until `deadline`.
    async fn send_frame(&self, frame: NodeFrame, deadline: tokio::time::Instant) -> Sent {
        let text = frame.to_text();
        if text.len() > self.limits.max_out_frame {
            return Sent::TooLarge;
        }
        let Some(charge) = self.outbound.try_charge(text.len()) else {
            return Sent::Busy;
        };
        let frame = OutFrame {
            message: Message::text(text),
            charge,
        };
        // A frame (and its charge) still waiting at the deadline is dropped.
        match tokio::time::timeout_at(deadline, self.outbound.sender.send(frame)).await {
            Ok(_) => Sent::Queued,
            Err(_) => Sent::Stalled,
        }
    }

    async fn send_status(&self, id: u32, status: StatusCode) {
        let deadline = tokio::time::Instant::now() + self.limits.request_timeout;
        self.send_status_by(id, status, deadline).await;
    }

    async fn send_status_by(&self, id: u32, status: StatusCode, deadline: tokio::time::Instant) {
        self.send_by(
            NodeFrame::Response {
                id,
                status: status.as_u16(),
                headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
                body: base64::engine::general_purpose::STANDARD
                    .encode(status.canonical_reason().unwrap_or("Error").as_bytes()),
            },
            deadline,
        )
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
            // One deadline for producing the response and queueing it.
            let deadline = tokio::time::Instant::now() + this.limits.request_timeout;
            let status_reply = match tokio::time::timeout_at(
                deadline,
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
                    let frame = NodeFrame::Response {
                        id,
                        status,
                        headers,
                        body: base64::engine::general_purpose::STANDARD.encode(body),
                    };
                    match this.send_frame(frame, deadline).await {
                        Sent::Queued => return,
                        Sent::TooLarge => StatusCode::BAD_GATEWAY,
                        Sent::Busy => {
                            tracing::debug!(target: "server", id, "public URL outbound budget full; answering 503");
                            StatusCode::SERVICE_UNAVAILABLE
                        }
                        Sent::Stalled => {
                            tracing::debug!(target: "server", id, "public URL relay writer stalled; request timed out");
                            StatusCode::GATEWAY_TIMEOUT
                        }
                    }
                }
                Ok(Err(status)) => status,
                Err(_) => StatusCode::GATEWAY_TIMEOUT,
            };
            // Past the deadline this is one attempt to queue the status.
            this.send_status_by(id, status_reply, deadline).await;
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
        // From here the bytes are released when `queued` is dropped: below on
        // refusal, or wherever the channel lets go of it.
        let queued = Queued {
            text,
            len,
            budget: Arc::clone(&self.ws_buffered),
        };
        let accepted =
            buffered <= self.limits.ws_buffer_budget && sender.try_send(WsIn::Text(queued)).is_ok();
        if !accepted {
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
                    Some(WsIn::Text(mut queued)) => {
                        let text = std::mem::take(&mut queued.text);
                        let sent = socket.send(Message::text(text)).await;
                        drop(queued);
                        if sent.is_err() {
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
                        let deadline = tokio::time::Instant::now() + self.limits.request_timeout;
                        let frame = NodeFrame::WsMessage {
                            id,
                            text: text.as_str().to_owned(),
                        };
                        let code = match self.send_frame(frame, deadline).await {
                            Sent::Queued => continue,
                            Sent::TooLarge => 1009,
                            // Try again later: the tunnel is backed up.
                            Sent::Busy | Sent::Stalled => 1013,
                        };
                        self.send(NodeFrame::WsClose { id, code }).await;
                        break;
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
        // Messages still queued release their bytes when `receiver` drops.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::tests::{TestDispatcher, lane_counter_lock, test_router};

    fn server(limits: Limits, outbound: Outbound) -> (Arc<StreamServer>, Arc<Counters>) {
        let make_service = test_router(&TestDispatcher::default())
            .into_make_service_with_connect_info::<SocketAddr>();
        let counters = Arc::new(Counters::default());
        let server = StreamServer::new(
            make_service,
            limits,
            "test.quaxar.xyz",
            outbound,
            Arc::clone(&counters),
        );
        (server, counters)
    }

    async fn eventually(what: &str, check: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(tokio::time::Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn rpc(server: &Arc<StreamServer>, id: u32, method: &str) {
        let body = format!(r#"{{"method":"{method}","params":[{{}}]}}"#);
        server
            .on_request(
                id,
                "POST".to_owned(),
                "/".to_owned(),
                vec![("content-type".to_owned(), "application/json".to_owned())],
                Some("203.0.113.9".to_owned()),
                Some(base64::engine::general_purpose::STANDARD.encode(body)),
            )
            .await;
    }

    fn frame_json(frame: &OutFrame) -> serde_json::Value {
        let Message::Text(text) = &frame.message else {
            panic!("stream frames are text");
        };
        serde_json::from_str(text.as_str()).expect("json")
    }

    /// Single-threaded, so a stream's task has not started when its
    /// messages are queued and its kill drops them unread.
    #[tokio::test(flavor = "current_thread")]
    async fn killed_streams_release_their_queued_ws_bytes() {
        let limits = Limits {
            ws_buffer_budget: 64 * 1024,
            ..Limits::default()
        };
        let (outbound, _receiver) = Outbound::channel(1024, 32 * MIB);
        let (server, counters) = server(limits, outbound);
        for id in 0..8 {
            server
                .on_ws_open(id, "/".to_owned(), Vec::new(), None)
                .await;
            for _ in 0..32 {
                server.on_ws_message(id, "x".repeat(1024)).await;
            }
            assert_eq!(server.ws_buffered(), 32 * 1024, "stream {id} queued 32 KiB");
            server.kill(id);
            eventually("the killed stream's bytes are released", || {
                server.ws_buffered() == 0
            })
            .await;
        }
        // A 33rd message overflows the 32-slot queue: 1008, and the bytes
        // of all 33 go back.
        server
            .on_ws_open(50, "/".to_owned(), Vec::new(), None)
            .await;
        for _ in 0..33 {
            server.on_ws_message(50, "x".repeat(1024)).await;
        }
        eventually("the overflowed stream's bytes are released", || {
            server.ws_buffered() == 0
        })
        .await;
        // A fresh stream still accepts messages.
        server
            .on_ws_open(100, "/".to_owned(), Vec::new(), None)
            .await;
        server.on_ws_message(100, "x".repeat(1024)).await;
        assert_eq!(server.ws_buffered(), 1024);
        assert_eq!(counters.streams_active.load(Ordering::Relaxed), 1);
        server.shutdown();
        eventually("shutdown releases everything", || server.ws_buffered() == 0).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn outbound_budget_answers_503_and_returns_to_zero() {
        let _lock = lane_counter_lock();
        let budget = 64 * 1024;
        let (outbound, mut receiver) = Outbound::channel(1024, budget);
        let (server, counters) = server(Limits::default(), outbound.clone());

        // A ~270 KiB response frame does not fit the 64 KiB budget.
        rpc(&server, 1, "big").await;
        let frame = tokio::time::timeout(Duration::from_secs(10), receiver.recv())
            .await
            .expect("an answer")
            .expect("open");
        let value = frame_json(&frame);
        assert_eq!(value["id"], 1);
        assert_eq!(value["status"], 503, "{value}");
        assert!(outbound.queued_bytes() <= budget);
        assert_eq!(outbound.queued_bytes(), frame.message.len());
        drop(frame);
        assert_eq!(outbound.queued_bytes(), 0);

        // Small answers still go out, and are released once written.
        rpc(&server, 2, "ping").await;
        let frame = tokio::time::timeout(Duration::from_secs(10), receiver.recv())
            .await
            .expect("an answer")
            .expect("open");
        assert_eq!(frame_json(&frame)["status"], 200);
        drop(frame);
        assert_eq!(outbound.queued_bytes(), 0);
        eventually("streams end", || {
            counters.streams_active.load(Ordering::Relaxed) == 0
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stalled_writer_times_the_request_out() {
        let _lock = lane_counter_lock();
        let limits = Limits {
            request_timeout: Duration::from_secs(1),
            ..Limits::default()
        };
        // One slot and a writer that never reads.
        let (outbound, receiver) = Outbound::channel(1, 32 * MIB);
        let (server, counters) = server(limits, outbound.clone());
        rpc(&server, 1, "ping").await;
        eventually("the first answer fills the queue", || {
            outbound.queued_bytes() > 0
        })
        .await;
        let first = outbound.queued_bytes();
        let started = std::time::Instant::now();
        rpc(&server, 2, "ping").await;
        eventually("the stalled request ends", || {
            counters.streams_active.load(Ordering::Relaxed) == 0
        })
        .await;
        assert!(started.elapsed() < Duration::from_secs(3));
        // The frame that never got a slot left the budget with it.
        assert_eq!(outbound.queued_bytes(), first);
        drop(receiver);
    }
}
