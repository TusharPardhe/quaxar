//! First concrete peer owner aligned with the current `PeerImp` role.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use basics::base_uint::Uint256;
use protocol::{JsonValue, PublicKey};
use resource::{Charge, Consumer, Disposition};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::message::{Message, ProtocolMessage, ProtocolPayload, TmHaveTransactions};
use crate::peer::{Peer, PeerId, ProtocolFeature};
use crate::protocol_version::ProtocolVersion;
use crate::slot::{MAX_TX_QUEUE_SIZE, SystemClock};
use crate::squelch::Squelch;
use crate::tuning::{
    CONVERGED_LEDGER_LIMIT, DIVERGED_LEDGER_LIMIT, DROP_SEND_QUEUE, DROP_SEND_QUEUE_BYTES,
    MAX_DIVERGED_TIME, MAX_SEND_QUEUE_BYTES, MAX_UNKNOWN_TIME, PEER_TIMER_INTERVAL,
    SEND_QUEUE_LOG_FREQ, SENDQ_INTERVALS, TARGET_SEND_QUEUE,
};

const RECENT_PEER_KNOWLEDGE_CAPACITY: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tracking {
    Unknown,
    Converged,
    Diverged,
}

#[derive(Clone, Copy)]
struct TrackingState {
    state: Tracking,
    since: Instant,
}

#[derive(Clone, Copy)]
struct TrackingDeadlines {
    diverged: Duration,
    unknown: Duration,
}

#[derive(Default)]
struct PeerLedgerStatus {
    recent_ledgers: VecDeque<Uint256>,
    closed_ledger_hash: Uint256,
    previous_ledger_hash: Uint256,
    min_ledger: u32,
    max_ledger: u32,
}

impl PeerLedgerStatus {
    fn remember(&mut self, hash: Uint256) {
        // Match rippled PeerImp::addLedger: every valid uint256, including
        // zero, participates in duplicate detection and the bounded ring.
        if self.recent_ledgers.iter().any(|known| *known == hash) {
            return;
        }
        if self.recent_ledgers.len() == RECENT_PEER_KNOWLEDGE_CAPACITY {
            self.recent_ledgers.pop_front();
        }
        self.recent_ledgers.push_back(hash);
    }

    fn normalized_range(min: u32, max: u32) -> (u32, u32) {
        if min == 0 || max == 0 || max < min {
            (0, 0)
        } else {
            (min, max)
        }
    }
}

/// Number of one-second-or-longer intervals in rippled's rolling average
/// (`boost::circular_buffer<std::uint64_t> rollingAvg_{30, 0ull}`).
const TRAFFIC_ROLLING_SLOTS: usize = 30;

/// rippled `PeerImp::Metrics`: total bytes plus a rolling average of bytes
/// per second over the last 30 measured intervals.
struct TrafficMetrics {
    inner: Mutex<TrafficMetricsInner>,
}

struct TrafficMetricsInner {
    interval_start: Instant,
    total_bytes: u64,
    accum_bytes: u64,
    /// Starts full of zeros, as `circular_buffer{30, 0ull}` does, so the
    /// average always divides by 30.
    rolling: VecDeque<u64>,
    rolling_avg_bytes: u64,
}

impl TrafficMetrics {
    fn new_at(now: Instant) -> Self {
        Self {
            inner: Mutex::new(TrafficMetricsInner {
                interval_start: now,
                total_bytes: 0,
                accum_bytes: 0,
                rolling: VecDeque::from(vec![0; TRAFFIC_ROLLING_SLOTS]),
                rolling_avg_bytes: 0,
            }),
        }
    }

    fn add_message(&self, bytes: u64) {
        self.add_message_at(bytes, Instant::now());
    }

    /// rippled `Metrics::addMessage`.
    fn add_message_at(&self, bytes: u64, now: Instant) {
        let mut inner = self.inner.lock().expect("peer traffic metrics lock");
        inner.total_bytes = inner.total_bytes.wrapping_add(bytes);
        inner.accum_bytes = inner.accum_bytes.wrapping_add(bytes);
        let elapsed_secs = now
            .saturating_duration_since(inner.interval_start)
            .as_secs();
        if elapsed_secs >= 1 {
            let average = inner.accum_bytes / elapsed_secs;
            if inner.rolling.len() == TRAFFIC_ROLLING_SLOTS {
                inner.rolling.pop_front();
            }
            inner.rolling.push_back(average);
            let total = inner
                .rolling
                .iter()
                .fold(0_u64, |sum, sample| sum.wrapping_add(*sample));
            inner.rolling_avg_bytes = total / inner.rolling.len() as u64;
            inner.interval_start = now;
            inner.accum_bytes = 0;
        }
    }

    fn average_bytes(&self) -> u64 {
        self.inner
            .lock()
            .expect("peer traffic metrics lock")
            .rolling_avg_bytes
    }

    fn total_bytes(&self) -> u64 {
        self.inner
            .lock()
            .expect("peer traffic metrics lock")
            .total_bytes
    }
}

/// `std::chrono::round<std::chrono::milliseconds>`: nearest millisecond,
/// ties to even.
fn rtt_millis(elapsed: Duration) -> u32 {
    let nanos = elapsed.as_nanos();
    let millis = nanos / 1_000_000;
    let remainder = nanos % 1_000_000;
    let rounded = if remainder > 500_000 || (remainder == 500_000 && millis % 2 == 1) {
        millis + 1
    } else {
        millis
    };
    rounded.min(u128::from(u32::MAX)) as u32
}

/// beast `IP::Endpoint::to_string`: `[v6]:port`, `v4:port`, and the bare
/// address when the port is zero.
fn endpoint_string(address: SocketAddr) -> String {
    if address.port() == 0 {
        address.ip().to_string()
    } else {
        address.to_string()
    }
}

/// The value of a handshake header as rippled's `headers_[name]` returns it:
/// the first value, or empty when absent.
fn header_string(headers: &http::HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .unwrap_or_default()
}

pub struct PeerImp {
    id: PeerId,
    remote_address: SocketAddr,
    inbound: bool,
    fixed: AtomicBool,
    node_public: PublicKey,
    fingerprint: String,
    clustered: AtomicBool,
    reserved: AtomicBool,
    high_latency: AtomicBool,
    /// Exponential moving average of ping RTT in milliseconds.
    latency_ms: AtomicU32,
    /// rippled keeps `latency_` as an optional: a measured 0 ms is distinct
    /// from "never measured".
    latency_measured: AtomicBool,
    /// The cluster name captured at protocol start (`PeerImp::name_`).
    name: RwLock<String>,
    /// Handshake `Network-ID` header (`headers_["Network-ID"]`).
    network_id: RwLock<String>,
    /// Handshake `Server-Domain` header (`PeerImp::domain`).
    server_domain: RwLock<String>,
    /// rippled `PeerImp::metrics_`: socket bytes read and written.
    recv_metrics: TrafficMetrics,
    sent_metrics: TrafficMetrics,
    /// Exponential moving average of useful bytes per request.
    /// Used for peer scoring: peers that return more useful data per
    /// request are preferred over peers that return mostly duplicates.
    useful_bytes_per_request: AtomicU32,
    /// Total requests sent to this peer (for averaging).
    total_requests: AtomicU32,
    compression_enabled: AtomicBool,
    tx_reduce_relay_enabled: AtomicBool,
    publisher_list_sequences: Mutex<HashMap<PublicKey, usize>>,
    outbound_state: Mutex<PeerOutboundState>,
    tx_queue: Mutex<HashSet<Uint256>>,
    ledger_status: Mutex<PeerLedgerStatus>,
    known_tx_sets: Mutex<VecDeque<Uint256>>,
    features: RwLock<HashSet<ProtocolFeature>>,
    protocol_version: RwLock<ProtocolVersion>,
    /// The peer's handshake software string (`PeerImp::getVersion`).
    software_version: RwLock<Option<String>>,
    /// The peer's handshake `Crawl: public` opt-in (`PeerImp::crawl`).
    crawl_public: AtomicBool,
    last_status: Mutex<Option<i32>>,
    /// `PeerImp.cpp` updates tracking and its entry time under one lock.
    /// Keeping the pair together prevents the timer from observing a new
    /// state with the previous state's age.
    tracking: Mutex<TrackingState>,
    tracking_deadlines: Mutex<TrackingDeadlines>,
    /// One active timer is owned by an activated peer and cancelled during
    /// overlay deactivation.
    lifecycle_timer: Mutex<Option<JoinHandle<()>>>,
    /// Consecutive timer intervals with a large send queue.
    large_sendq: AtomicUsize,
    outstanding_ping: Mutex<Option<OutstandingPing>>,
    resource: Mutex<PeerResourceState>,
    resource_drop_requested: AtomicBool,
    endpoint_accept_after: Mutex<Option<Instant>>,
    recent_endpoints: Mutex<HashMap<SocketAddr, RecentEndpoint>>,
    listener_check: Mutex<ListenerCheckState>,
    /// Charges applied to this peer, recorded for tests only. rippled's
    /// `PeerImp::charge` keeps nothing: the resource manager holds one
    /// decaying balance per peer. Production builds compile this out.
    #[cfg(any(test, feature = "charge-capture"))]
    charges: Mutex<Vec<(Charge, String)>>,
    squelch: Mutex<Squelch>,
    /// Set when a message cannot enter the send queue (byte memory guard or
    /// a closed session channel).
    /// The session stop signal then tears down the non-reading peer.
    disconnect_requested: AtomicBool,
    /// Installed by OverlayImpl for outbound peers. Mirrors
    /// PeerImp::onTimer calling peerFinder().onFailure(slot_) before close.
    outbound_failure_notifier: Mutex<Option<Arc<dyn Fn(SocketAddr, bool) + Send + Sync>>>,
    created_at: Instant,
    /// The requests made of this peer and relayed through it (rippled 3.5.0
    /// `objectRequests_`, `ledgerDataRequests_`, `relayedRequests_`, ...).
    requests: crate::peer::peer_requests::PeerRequestState,
}

#[derive(Debug, Clone, Copy)]
struct RecentEndpoint {
    hops: u32,
    last_seen: Instant,
}

#[derive(Debug, Clone, Copy)]
struct OutstandingPing {
    sequence: u32,
    sent_at: Instant,
}

#[derive(Default)]
struct PeerResourceState {
    consumer: Option<Consumer>,
    disconnect_counter: Option<Arc<std::sync::atomic::AtomicU64>>,
}

impl std::fmt::Debug for PeerImp {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PeerImp")
            .field("id", &self.id)
            .field("remote_address", &self.remote_address)
            .field("inbound", &self.inbound)
            .field("tracking", &self.tracking())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy)]
struct ListenerCheckState {
    checked: bool,
    can_accept: bool,
    in_progress: bool,
}

#[derive(Default)]
struct PeerOutboundState {
    queued_messages: Vec<Message>,
    queued_bytes: usize,
    session_tx: Option<mpsc::UnboundedSender<Message>>,
    /// Shared with the session writer, which decrements it only after each
    /// async socket write completes. This restores the active-session depth
    /// used by PeerImp's lifecycle admission timer.
    session_queue_depth: Option<Arc<AtomicUsize>>,
    session_queue_bytes: Option<Arc<AtomicUsize>>,
    session_stop: Option<watch::Sender<bool>>,
}

impl std::fmt::Debug for PeerOutboundState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PeerOutboundState")
            .field("queued_messages", &self.queued_messages.len())
            .field("queued_bytes", &self.queued_bytes)
            .field("session_attached", &self.session_tx.is_some())
            .field(
                "session_queue_depth",
                &self
                    .session_queue_depth
                    .as_ref()
                    .map(|depth| depth.load(Ordering::Relaxed)),
            )
            .field(
                "session_queue_bytes",
                &self
                    .session_queue_bytes
                    .as_ref()
                    .map(|bytes| bytes.load(Ordering::Relaxed)),
            )
            .finish()
    }
}

impl PeerImp {
    pub fn new(
        id: PeerId,
        remote_address: SocketAddr,
        node_public: PublicKey,
        fingerprint: impl Into<String>,
    ) -> Arc<Self> {
        Self::new_with_inbound(id, remote_address, false, node_public, fingerprint)
    }

    pub fn new_with_inbound(
        id: PeerId,
        remote_address: SocketAddr,
        inbound: bool,
        node_public: PublicKey,
        fingerprint: impl Into<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            remote_address,
            inbound,
            fixed: AtomicBool::new(false),
            node_public,
            fingerprint: fingerprint.into(),
            clustered: AtomicBool::new(false),
            reserved: AtomicBool::new(false),
            high_latency: AtomicBool::new(false),
            latency_ms: AtomicU32::new(0),
            latency_measured: AtomicBool::new(false),
            name: RwLock::new(String::new()),
            network_id: RwLock::new(String::new()),
            server_domain: RwLock::new(String::new()),
            recv_metrics: TrafficMetrics::new_at(Instant::now()),
            sent_metrics: TrafficMetrics::new_at(Instant::now()),
            useful_bytes_per_request: AtomicU32::new(0),
            total_requests: AtomicU32::new(0),
            compression_enabled: AtomicBool::new(false),
            tx_reduce_relay_enabled: AtomicBool::new(false),
            publisher_list_sequences: Mutex::new(HashMap::new()),
            outbound_state: Mutex::new(PeerOutboundState::default()),
            tx_queue: Mutex::new(HashSet::new()),
            ledger_status: Mutex::new(PeerLedgerStatus::default()),
            known_tx_sets: Mutex::new(VecDeque::with_capacity(RECENT_PEER_KNOWLEDGE_CAPACITY)),
            features: RwLock::new(HashSet::new()),
            protocol_version: RwLock::new(ProtocolVersion::new(2, 2)),
            software_version: RwLock::new(None),
            crawl_public: AtomicBool::new(false),
            last_status: Mutex::new(None),
            tracking: Mutex::new(TrackingState {
                state: Tracking::Unknown,
                since: Instant::now(),
            }),
            tracking_deadlines: Mutex::new(TrackingDeadlines {
                diverged: MAX_DIVERGED_TIME,
                unknown: MAX_UNKNOWN_TIME,
            }),
            lifecycle_timer: Mutex::new(None),
            large_sendq: AtomicUsize::new(0),
            outstanding_ping: Mutex::new(None),
            resource: Mutex::new(PeerResourceState::default()),
            resource_drop_requested: AtomicBool::new(false),
            endpoint_accept_after: Mutex::new(None),
            recent_endpoints: Mutex::new(HashMap::new()),
            listener_check: Mutex::new(ListenerCheckState {
                checked: true,
                can_accept: true,
                in_progress: false,
            }),
            #[cfg(any(test, feature = "charge-capture"))]
            charges: Mutex::new(Vec::new()),
            squelch: Mutex::new(Squelch::new(Arc::new(SystemClock))),
            disconnect_requested: AtomicBool::new(false),
            outbound_failure_notifier: Mutex::new(None),
            created_at: Instant::now(),
            requests: crate::peer::peer_requests::PeerRequestState::default(),
        })
    }

    pub fn inbound(&self) -> bool {
        self.inbound
    }

    /// Time since this peer object was created at handshake completion.
    pub fn uptime(&self) -> Duration {
        self.created_at.elapsed()
    }

    /// Record the peer's handshake software string, as rippled keeps the
    /// handshake headers and reads them back in `PeerImp::getVersion`.
    pub fn set_software_version(&self, version: Option<String>) {
        *self
            .software_version
            .write()
            .expect("peer software version lock") = version;
    }

    pub fn software_version(&self) -> Option<String> {
        self.software_version
            .read()
            .expect("peer software version lock")
            .clone()
    }

    pub fn set_crawl_public(&self, crawl_public: bool) {
        self.crawl_public.store(crawl_public, Ordering::Relaxed);
    }

    pub fn crawl_public(&self) -> bool {
        self.crawl_public.load(Ordering::Relaxed)
    }

    /// Keep the handshake headers `PeerImp::json` reads back: rippled holds
    /// the whole header set (`headers_`) and reads `Network-ID` and
    /// `Server-Domain` from it.
    pub fn record_handshake_headers(&self, headers: &http::HeaderMap) {
        *self.network_id.write().expect("peer network id lock") =
            header_string(headers, "Network-ID");
        *self.server_domain.write().expect("peer server domain lock") =
            header_string(headers, "Server-Domain");
    }

    /// The cluster name rippled copies into `name_` at protocol start.
    pub fn set_name(&self, name: String) {
        *self.name.write().expect("peer name lock") = name;
    }

    pub fn name(&self) -> String {
        self.name.read().expect("peer name lock").clone()
    }

    /// rippled `PeerImp::domain`.
    pub fn domain(&self) -> String {
        self.server_domain
            .read()
            .expect("peer server domain lock")
            .clone()
    }

    /// Bytes read from the socket (`metrics_.recv.addMessage`).
    pub fn record_bytes_received(&self, bytes: u64) {
        self.recv_metrics.add_message(bytes);
    }

    /// Bytes written to the socket (`metrics_.sent.addMessage`).
    pub fn record_bytes_sent(&self, bytes: u64) {
        self.sent_metrics.add_message(bytes);
    }

    /// The resource consumer's balance (`usage_.balance()`); 0 before
    /// OverlayImpl attaches a consumer.
    fn load_balance(&self) -> i64 {
        self.resource
            .lock()
            .expect("peer resource lock")
            .consumer
            .as_ref()
            .map_or(0, Consumer::balance)
    }

    /// Attach the Resource::Consumer selected by OverlayImpl for this peer.
    /// The separate counter lets PeerImp mirror rippled's charge-disconnect
    /// metric without coupling it to OverlayImpl's lifetime.
    pub fn install_resource_consumer(
        &self,
        consumer: Consumer,
        disconnect_counter: Arc<std::sync::atomic::AtomicU64>,
    ) {
        let mut resource = self.resource.lock().expect("peer resource lock");
        resource.consumer = Some(consumer);
        resource.disconnect_counter = Some(disconnect_counter);
        self.resource_drop_requested.store(false, Ordering::Release);
    }

    /// Start exactly one 60-second PeerImp lifecycle timer after activation.
    pub fn start_lifecycle_timer(self: &Arc<Self>, handle: &tokio::runtime::Handle) {
        let mut timer = self.lifecycle_timer.lock().expect("peer timer lock");
        // rippled 6f5643057e: the timer is armed only on an open peer.
        if timer.is_some() || self.disconnect_requested() {
            return;
        }
        let peer = Arc::downgrade(self);
        *timer = Some(handle.spawn(async move {
            loop {
                tokio::time::sleep(PEER_TIMER_INTERVAL).await;
                let Some(peer) = peer.upgrade() else {
                    return;
                };
                peer.on_timer();
                if peer.disconnect_requested() {
                    return;
                }
            }
        }));
    }

    /// Cancel the lifecycle timer during deactivation. Aborting is safe here:
    /// the timer owns no socket state and all session teardown is separately
    /// idempotent through the session stop watch channel.
    pub fn stop_lifecycle_timer(&self) {
        if let Some(timer) = self.lifecycle_timer.lock().expect("peer timer lock").take() {
            timer.abort();
        }
    }

    pub fn lifecycle_timer_active(&self) -> bool {
        self.lifecycle_timer
            .lock()
            .expect("peer timer lock")
            .as_ref()
            .is_some_and(|timer| !timer.is_finished())
    }

    /// Record and validate a PONG against the locally generated outstanding
    /// ping cookie. Peer-provided timestamps are never used for RTT.
    pub fn acknowledge_ping(&self, sequence: Option<u32>) -> Option<u32> {
        let sequence = sequence?;
        let sent_at = {
            let mut outstanding = self.outstanding_ping.lock().expect("peer ping lock");
            let ping = (*outstanding)?;
            if ping.sequence != sequence {
                return None;
            }
            *outstanding = None;
            ping.sent_at
        };
        let rtt_ms = rtt_millis(sent_at.elapsed());
        self.update_latency(rtt_ms);
        Some(rtt_ms)
    }

    pub fn disconnect_requested(&self) -> bool {
        self.disconnect_requested.load(Ordering::Acquire)
    }

    pub fn set_outbound_failure_notifier(
        &self,
        notifier: Arc<dyn Fn(SocketAddr, bool) + Send + Sync>,
    ) {
        *self
            .outbound_failure_notifier
            .lock()
            .expect("peer outbound failure notifier lock") = Some(notifier);
    }

    fn set_tracking(&self, tracking: Tracking) {
        let mut state = self.tracking.lock().expect("peer tracking state lock");
        if state.state != tracking {
            *state = TrackingState {
                state: tracking,
                since: Instant::now(),
            };
        }
    }

    pub fn set_tracking_deadlines(&self, diverged: Duration, unknown: Duration) {
        *self
            .tracking_deadlines
            .lock()
            .expect("peer tracking deadlines lock") = TrackingDeadlines { diverged, unknown };
    }

    /// Return a safe snapshot of accepted outbound messages. A live
    /// session retains a message in this count until its socket write finishes.
    pub fn send_queue_size(&self) -> usize {
        let outbound = self.outbound_state.lock().expect("peer outbound lock");
        outbound.session_queue_depth.as_ref().map_or_else(
            || outbound.queued_messages.len(),
            |depth| depth.load(Ordering::Acquire),
        )
    }

    /// Port of PeerImp::onTimer: enforce sustained send-queue pressure and
    /// Not Useful deadlines, reject a missed prior ping, then send a newly
    /// cookie-bound PING.
    fn on_timer(&self) {
        // rippled `largeSendq_++ >= kSendqIntervals`: every tick counts, and
        // a send that finds the queue under the target count and under
        // DROP_SEND_QUEUE_BYTES resets the count. The ping sent below is such
        // a send for a peer that keeps reading.
        if self.large_sendq.fetch_add(1, Ordering::AcqRel) >= SENDQ_INTERVALS {
            tracing::warn!(
                target: "overlay",
                peer_id = %self.id,
                "send queue remained large; disconnecting peer"
            );
            self.request_disconnect();
            return;
        }

        if !self.inbound {
            let tracking = *self.tracking.lock().expect("peer tracking state lock");
            let deadlines = *self
                .tracking_deadlines
                .lock()
                .expect("peer tracking deadlines lock");
            let state = tracking.state;
            let state_age = tracking.since.elapsed();
            // rippled uses strict > (duration > maxDivergedTime/maxUnknownTime)
            let expired = matches!(state, Tracking::Diverged) && state_age > deadlines.diverged
                || matches!(state, Tracking::Unknown) && state_age > deadlines.unknown;
            if expired {
                tracing::warn!(
                    target: "overlay",
                    peer_id = %self.id,
                    ?state,
                    "peer remained Not Useful; disconnecting"
                );
                // rippled calls peerFinder().onFailure(slot_) before fail()
                // to lower bootcache valence for this endpoint.
                self.notify_outbound_failure();
                self.request_disconnect();
                return;
            }
        }

        let sequence = basics::random::rand_int_to(u32::MAX);
        {
            let mut outstanding = self.outstanding_ping.lock().expect("peer ping lock");
            if outstanding.is_some() {
                tracing::warn!(target: "overlay", peer_id = %self.id, "Ping Timeout");
                drop(outstanding);
                self.request_disconnect();
                return;
            }
            *outstanding = Some(OutstandingPing {
                sequence,
                sent_at: Instant::now(),
            });
        }
        self.send(Message::new(
            ProtocolMessage::new(ProtocolPayload::Ping(crate::message::TmPing {
                r#type: 0,
                seq: Some(sequence),
                ping_time: None,
                net_time: None,
            })),
            None,
        ));
    }

    #[cfg(test)]
    fn on_timer_for_test(&self) {
        self.on_timer();
    }

    #[cfg(test)]
    fn outstanding_ping_sequence(&self) -> Option<u32> {
        self.outstanding_ping
            .lock()
            .expect("peer ping lock")
            .as_ref()
            .map(|ping| ping.sequence)
    }

    pub fn set_fixed(&self, fixed: bool) {
        self.fixed.store(fixed, Ordering::Relaxed);
    }

    pub fn fixed(&self) -> bool {
        self.fixed.load(Ordering::Relaxed)
    }

    pub fn set_clustered(&self, clustered: bool) {
        self.clustered.store(clustered, Ordering::Relaxed);
    }

    pub fn set_reserved(&self, reserved: bool) {
        self.reserved.store(reserved, Ordering::Relaxed);
    }

    pub fn set_high_latency(&self, high_latency: bool) {
        self.high_latency.store(high_latency, Ordering::Relaxed);
    }

    /// Update latency from ping/pong RTT using reference exponential moving average.
    /// reference: latency_ = latency_ ? (*latency_ * 7 + rtt) / 8 : rtt
    /// Also updates high_latency flag (reference peerHighLatency = 300ms).
    pub fn update_latency(&self, rtt_ms: u32) {
        let new_latency = if self.latency_measured.load(Ordering::Relaxed) {
            let current = u64::from(self.latency_ms.load(Ordering::Relaxed));
            ((current * 7 + u64::from(rtt_ms)) / 8) as u32
        } else {
            rtt_ms
        };
        self.latency_ms.store(new_latency, Ordering::Relaxed);
        self.latency_measured.store(true, Ordering::Relaxed);
        self.high_latency
            .store(new_latency >= 300, Ordering::Relaxed);
    }

    /// The measured latency in ms (rippled `latency_`), `None` before the
    /// first PONG.
    pub fn latency(&self) -> Option<u32> {
        self.latency_measured
            .load(Ordering::Relaxed)
            .then(|| self.latency_ms.load(Ordering::Relaxed))
    }

    /// Current latency in ms; 0 is also returned before the first
    /// measurement (see [`PeerImp::latency`]).
    pub fn latency_ms(&self) -> u32 {
        self.latency_ms.load(Ordering::Relaxed)
    }

    /// Record useful bytes received from a request to this peer.
    /// Uses EMA: useful_bytes = (useful_bytes * 7 + new_bytes) / 8
    pub fn record_useful_bytes(&self, bytes: u32) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        let current = self.useful_bytes_per_request.load(Ordering::Relaxed);
        let new_avg = if current > 0 {
            (current * 7 + bytes) / 8
        } else {
            bytes
        };
        self.useful_bytes_per_request
            .store(new_avg, Ordering::Relaxed);
    }

    /// Get the useful-bytes-per-request score for this peer.
    pub fn useful_bytes_score(&self) -> u32 {
        self.useful_bytes_per_request.load(Ordering::Relaxed)
    }

    pub fn set_compression_enabled(&self, enabled: bool) {
        self.compression_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn set_tx_reduce_relay_enabled(&self, enabled: bool) {
        self.tx_reduce_relay_enabled
            .store(enabled, Ordering::Relaxed);
    }

    pub fn set_feature(&self, feature: ProtocolFeature, enabled: bool) {
        let mut features = self.features.write().expect("peer features lock");
        if enabled {
            features.insert(feature);
        } else {
            features.remove(&feature);
        }
    }

    pub fn set_protocol_version(&self, version: ProtocolVersion) {
        *self
            .protocol_version
            .write()
            .expect("peer protocol version lock") = version;
    }

    pub fn record_ledger(&self, hash: Uint256, _sequence: u32) {
        // Match rippled `addLedger`: this is recent-hash knowledge only.
        self.ledger_status
            .lock()
            .expect("peer ledger status lock")
            .remember(hash);
    }

    /// Atomically apply the status fields protected by rippled's
    /// `recentLock_`: current/prior hashes, recent-hash knowledge, and an
    /// optionally advertised validated range.
    pub fn apply_status_change(
        &self,
        current: Option<Uint256>,
        previous: Option<Uint256>,
        range: Option<(u32, u32)>,
    ) {
        let mut status = self.ledger_status.lock().expect("peer ledger status lock");
        match current {
            Some(hash) => {
                status.closed_ledger_hash = hash;
                status.remember(hash);
            }
            None => status.closed_ledger_hash = Uint256::zero(),
        }
        match previous {
            Some(hash) => {
                status.previous_ledger_hash = hash;
                status.remember(hash);
            }
            None => status.previous_ledger_hash = Uint256::zero(),
        }
        if let Some((min, max)) = range {
            (status.min_ledger, status.max_ledger) = PeerLedgerStatus::normalized_range(min, max);
        }
    }

    pub fn clear_status_ledgers(&self) {
        let mut status = self.ledger_status.lock().expect("peer ledger status lock");
        status.closed_ledger_hash = Uint256::zero();
        status.previous_ledger_hash = Uint256::zero();
    }

    pub fn record_tx_set(&self, hash: Uint256) {
        let mut known_tx_sets = self.known_tx_sets.lock().expect("peer known tx sets lock");
        if !known_tx_sets.contains(&hash) {
            if known_tx_sets.len() == RECENT_PEER_KNOWLEDGE_CAPACITY {
                known_tx_sets.pop_front();
            }
            known_tx_sets.push_back(hash);
        }
    }

    pub fn set_closed_ledger_hash(&self, hash: Uint256) {
        self.ledger_status
            .lock()
            .expect("peer ledger status lock")
            .closed_ledger_hash = hash;
    }

    pub fn clear_closed_ledger_hash(&self) {
        self.set_closed_ledger_hash(Uint256::zero());
    }

    pub fn set_previous_ledger_hash(&self, hash: Uint256) {
        self.ledger_status
            .lock()
            .expect("peer ledger status lock")
            .previous_ledger_hash = hash;
    }

    pub fn clear_previous_ledger_hash(&self) {
        self.set_previous_ledger_hash(Uint256::zero());
    }

    pub fn previous_ledger_hash(&self) -> Uint256 {
        self.ledger_status
            .lock()
            .expect("peer ledger status lock")
            .previous_ledger_hash
    }

    pub fn set_ledger_range(&self, min_sequence: u32, max_sequence: u32) {
        let mut status = self.ledger_status.lock().expect("peer ledger status lock");
        (status.min_ledger, status.max_ledger) =
            PeerLedgerStatus::normalized_range(min_sequence, max_sequence);
    }

    pub fn remember_status(&self, incoming_status: Option<i32>) -> Option<i32> {
        let mut last_status = self.last_status.lock().expect("peer last status lock");
        if let Some(status) = incoming_status {
            *last_status = Some(status);
            Some(status)
        } else {
            *last_status
        }
    }

    pub fn queued_messages(&self) -> Vec<Message> {
        self.outbound_state
            .lock()
            .expect("peer queued messages lock")
            .queued_messages
            .clone()
    }

    pub fn clear_queued_messages(&self) {
        let mut outbound = self
            .outbound_state
            .lock()
            .expect("peer queued messages lock");
        outbound.queued_messages.clear();
        outbound.queued_bytes = 0;
    }

    /// Returns a snapshot of resource charges applied through `Peer::charge`.
    #[cfg(any(test, feature = "charge-capture"))]
    pub fn charges(&self) -> Vec<(Charge, String)> {
        self.charges.lock().expect("peer charges lock").clone()
    }

    pub fn attach_session(
        &self,
        session_tx: mpsc::UnboundedSender<Message>,
        session_stop: watch::Sender<bool>,
    ) -> (Vec<Message>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let mut outbound_state = self.outbound_state.lock().expect("peer outbound lock");
        let pending = std::mem::take(&mut outbound_state.queued_messages);
        let pending_bytes = std::mem::take(&mut outbound_state.queued_bytes);
        let queue_depth = Arc::new(AtomicUsize::new(pending.len()));
        let queue_bytes = Arc::new(AtomicUsize::new(pending_bytes));
        outbound_state.session_tx = Some(session_tx);
        outbound_state.session_queue_depth = Some(Arc::clone(&queue_depth));
        outbound_state.session_queue_bytes = Some(Arc::clone(&queue_bytes));
        outbound_state.session_stop = Some(session_stop);
        (pending, queue_depth, queue_bytes)
    }

    pub fn detach_session(&self) {
        let mut outbound_state = self.outbound_state.lock().expect("peer outbound lock");
        if let Some(session_stop) = outbound_state.session_stop.take() {
            let _ = session_stop.send(true);
        }
        outbound_state.session_tx = None;
        outbound_state.session_queue_depth = None;
        outbound_state.session_queue_bytes = None;
    }

    pub fn has_dead_session_channel(&self) -> bool {
        self.outbound_state
            .lock()
            .expect("peer outbound lock")
            .session_tx
            .as_ref()
            .is_some_and(|sender| sender.is_closed())
    }

    pub fn clear_tx_queue(&self) {
        self.tx_queue.lock().expect("peer tx queue lock").clear();
    }

    pub fn apply_squelch(
        &self,
        validator: PublicKey,
        duration: Duration,
    ) -> crate::squelch::AddSquelchResult {
        self.squelch
            .lock()
            .expect("peer squelch lock")
            .add_squelch(validator, duration)
    }

    pub fn remove_squelch(&self, validator: PublicKey) {
        self.squelch
            .lock()
            .expect("peer squelch lock")
            .remove_squelch(validator);
    }

    pub fn is_squelched(&self, validator: PublicKey) -> bool {
        self.squelch
            .lock()
            .expect("peer squelch lock")
            .is_squelched(validator)
    }

    pub fn build_tx_queue_message(&self) -> Option<Message> {
        let mut tx_queue = self.tx_queue.lock().expect("peer tx queue lock");
        if tx_queue.is_empty() {
            return None;
        }
        let hashes = tx_queue
            .iter()
            .map(|hash| hash.data().to_vec())
            .collect::<Vec<_>>();
        tx_queue.clear();
        Some(Message::new(
            ProtocolMessage::new(ProtocolPayload::HaveTransactions(TmHaveTransactions {
                hashes,
            })),
            None,
        ))
    }

    pub fn reserved(&self) -> bool {
        self.reserved.load(Ordering::Relaxed)
    }

    pub fn tracking(&self) -> Tracking {
        self.tracking
            .lock()
            .expect("peer tracking state lock")
            .state
    }

    pub fn check_tracking(&self, validation_seq: u32) {
        let server_seq = self
            .ledger_status
            .lock()
            .expect("peer ledger status lock")
            .max_ledger;
        if server_seq != 0 {
            self.check_tracking_pair(server_seq, validation_seq);
        }
    }

    pub fn check_tracking_pair(&self, seq1: u32, seq2: u32) {
        let diff = seq1.abs_diff(seq2) as usize;

        if diff < CONVERGED_LEDGER_LIMIT {
            self.set_tracking(Tracking::Converged);
        }

        if diff > DIVERGED_LEDGER_LIMIT {
            self.set_tracking(Tracking::Diverged);
        }
    }

    pub fn begin_endpoint_accept_window(&self, now: Instant, interval: Duration) -> bool {
        let mut accept_after = self
            .endpoint_accept_after
            .lock()
            .expect("peer endpoint accept window lock");
        if accept_after.is_some_and(|deadline| deadline > now) {
            return false;
        }
        *accept_after = Some(now + interval);
        true
    }

    fn expire_recent_endpoints_locked(
        recent_endpoints: &mut HashMap<SocketAddr, RecentEndpoint>,
        now: Instant,
        ttl: Duration,
    ) {
        recent_endpoints
            .retain(|_, endpoint| now.saturating_duration_since(endpoint.last_seen) <= ttl);
    }

    pub fn set_listener_check_state(&self, checked: bool, can_accept: bool) {
        *self
            .listener_check
            .lock()
            .expect("peer listener check lock") = ListenerCheckState {
            checked,
            can_accept,
            in_progress: false,
        };
    }

    pub fn listener_checked(&self) -> bool {
        self.listener_check
            .lock()
            .expect("peer listener check lock")
            .checked
    }

    pub fn listener_can_accept(&self) -> bool {
        self.listener_check
            .lock()
            .expect("peer listener check lock")
            .can_accept
    }

    pub fn begin_listener_check(&self) -> bool {
        let mut listener_check = self
            .listener_check
            .lock()
            .expect("peer listener check lock");
        if listener_check.in_progress || listener_check.checked {
            return false;
        }
        listener_check.in_progress = true;
        true
    }

    pub fn finish_listener_check(&self, can_accept: bool) {
        let mut listener_check = self
            .listener_check
            .lock()
            .expect("peer listener check lock");
        listener_check.checked = true;
        listener_check.can_accept = can_accept;
        listener_check.in_progress = false;
    }
}

impl PeerImp {
    /// Notify the bootcache/peerfinder that an outbound peer was not useful,
    /// lowering its valence for future selection (rippled: peerFinder().onFailure(slot_)).
    fn notify_outbound_failure(&self) {
        // The bootcache valence decrement happens via the overlay runtime's
        // deactivation handler which already records failure for outbound peers.
        // This explicit marker ensures the "Not Useful" reason is logged.
        tracing::debug!(
            target: "overlay",
            peer_id = %self.id,
            remote = %self.remote_address,
            "PeerFinder outbound failure notification (Not Useful)"
        );
        if let Some(notifier) = self
            .outbound_failure_notifier
            .lock()
            .expect("peer outbound failure notifier lock")
            .as_ref()
            .map(Arc::clone)
        {
            notifier(self.remote_address, self.fixed());
        }
    }

    pub fn request_disconnect(&self) {
        if self.disconnect_requested.swap(true, Ordering::AcqRel) {
            return;
        }
        let session_stop = self
            .outbound_state
            .lock()
            .expect("peer outbound lock")
            .session_stop
            .clone();
        if let Some(session_stop) = session_stop {
            let _ = session_stop.send(true);
        }
    }
}

/// Which limit a send-queue reservation is refused at (rippled
/// `reserveSendQueueBytes` and `reserveRelayedSendQueueBytes`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reservation {
    /// Refused if the queue would then pass `MAX_SEND_QUEUE_BYTES`.
    Send,
    /// Refused if the queue is already at `DROP_SEND_QUEUE_BYTES`, so relayed
    /// messages alone never take the queue to the limit the peer is failed at.
    Relayed,
}

/// Reserve one message on the queue in one atomic step per counter, so
/// concurrent senders cannot all pass the check. Returns the queue's message
/// count and bytes before this message.
///
/// rippled's `sendQueue_` has no message cap, and neither has this queue: a
/// reply is held back by the busy checks made before a request is served
/// (`Peer::is_send_queue_busy`, `is_send_queue_over_bytes`), not here.
fn reserve_send(
    depth: &AtomicUsize,
    bytes: &AtomicUsize,
    message_bytes: usize,
    reservation: Reservation,
) -> Option<(usize, usize)> {
    let mut reserved = bytes.load(Ordering::Acquire);
    loop {
        let refused = match reservation {
            Reservation::Send => reserved.saturating_add(message_bytes) > MAX_SEND_QUEUE_BYTES,
            Reservation::Relayed => reserved >= DROP_SEND_QUEUE_BYTES,
        };
        if refused {
            return None;
        }
        match bytes.compare_exchange_weak(
            reserved,
            reserved + message_bytes,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(current) => reserved = current,
        }
    }
    let depth_before = depth.fetch_add(1, Ordering::AcqRel);
    Some((depth_before, reserved))
}

/// rippled `isSendQueueBusy`: at `DROP_SEND_QUEUE` messages or
/// `DROP_SEND_QUEUE_BYTES` bytes.
fn send_queue_busy(depth: usize, bytes: usize) -> bool {
    depth >= DROP_SEND_QUEUE || bytes >= DROP_SEND_QUEUE_BYTES
}

impl PeerImp {
    /// The uncompressed bytes of the messages accepted for outbound delivery
    /// and not yet written (rippled `sendQueueBytes_`).
    pub fn send_queue_bytes(&self) -> usize {
        let outbound = self.outbound_state.lock().expect("peer outbound lock");
        outbound.session_queue_bytes.as_ref().map_or_else(
            || outbound.queued_bytes,
            |bytes| bytes.load(Ordering::Acquire),
        )
    }

    /// rippled `PeerImp::droppedOversized`: a message whose payload is larger
    /// than the header can describe (`Message::oversized`, which `Message::new`
    /// leaves unserialized) is dropped, and the peer kept.
    fn dropped_oversized(&self, message: &Message) -> bool {
        if !message.oversized() {
            return false;
        }
        tracing::debug!(
            target: "overlay",
            peer_id = %self.id,
            category = message.category().as_str(),
            "dropping oversized message"
        );
        true
    }

    /// Queue `message` under `reservation`. Returns whether it was queued, or
    /// `None` if the reservation was refused.
    fn enqueue(&self, message: Message, reservation: Reservation) -> Option<bool> {
        let message_bytes = message.get_buffer_size();
        let mut outbound_state = self.outbound_state.lock().expect("peer outbound lock");
        let Some(session_tx) = outbound_state.session_tx.clone() else {
            // Before the session starts, messages wait here under the same
            // limits.
            let depth_before = outbound_state.queued_messages.len();
            let bytes_before = outbound_state.queued_bytes;
            let refused = match reservation {
                Reservation::Send => {
                    bytes_before.saturating_add(message_bytes) > MAX_SEND_QUEUE_BYTES
                }
                Reservation::Relayed => bytes_before >= DROP_SEND_QUEUE_BYTES,
            };
            if refused {
                return None;
            }
            outbound_state.queued_messages.push(message);
            outbound_state.queued_bytes += message_bytes;
            self.note_send_queue_before_push(depth_before, bytes_before);
            return Some(true);
        };
        let depth = Arc::clone(
            outbound_state
                .session_queue_depth
                .as_ref()
                .expect("active session must have queue depth"),
        );
        let bytes = Arc::clone(
            outbound_state
                .session_queue_bytes
                .as_ref()
                .expect("active session must have queue bytes"),
        );
        drop(outbound_state);

        let (depth_before, bytes_before) =
            reserve_send(depth.as_ref(), bytes.as_ref(), message_bytes, reservation)?;
        match session_tx.send(message) {
            Ok(()) => {
                self.note_send_queue_before_push(depth_before, bytes_before);
                Some(true)
            }
            Err(_) => {
                // A message that is not queued gives back what it reserved.
                depth.fetch_sub(1, Ordering::AcqRel);
                bytes.fetch_sub(message_bytes, Ordering::AcqRel);
                Some(false)
            }
        }
    }

    /// rippled `enqueue`: a peer is expected to have a small queue
    /// periodically, under the target count and under the byte limit for
    /// serving, measured before the new message.
    fn note_send_queue_before_push(&self, depth_before: usize, bytes_before: usize) {
        if depth_before < TARGET_SEND_QUEUE && bytes_before < DROP_SEND_QUEUE_BYTES {
            self.large_sendq.store(0, Ordering::Release);
        } else if depth_before.is_multiple_of(SEND_QUEUE_LOG_FREQ) {
            tracing::debug!(
                target: "overlay",
                peer_id = %self.id,
                "{} sendq: {depth_before} messages, {bytes_before} bytes",
                self.name()
            );
        }
    }
}

impl Peer for PeerImp {
    /// rippled `PeerImp::send`: a message too large to frame is dropped, and
    /// a peer whose queue would pass `MAX_SEND_QUEUE_BYTES` is failed.
    fn send(&self, message: Message) {
        // rippled 3.5.0 b8dedb8aae, b44db94fed: a message too large to frame
        // is not serialized, and is dropped rather than sent.
        if self.disconnect_requested.load(Ordering::Acquire) || self.dropped_oversized(&message) {
            return;
        }
        // Record what the message asks of this peer, so its reply is accepted.
        self.requests
            .note_outbound_at(&message.protocol().payload, Instant::now());
        if self.enqueue(message, Reservation::Send).is_none() {
            tracing::warn!(
                target: "overlay",
                peer_id = %self.id,
                "Send queue over byte limit"
            );
            self.request_disconnect();
        }
    }

    /// rippled `PeerImp::sendRelayed`: never fails the peer, since traffic
    /// other peers make this node pass on must not disconnect this one.
    fn send_relayed(&self, message: Message) -> bool {
        if self.disconnect_requested.load(Ordering::Acquire) || self.dropped_oversized(&message) {
            return false;
        }
        match self.enqueue(message, Reservation::Relayed) {
            Some(queued) => queued,
            None => {
                tracing::debug!(
                    target: "overlay",
                    peer_id = %self.id,
                    "send queue busy, dropping relayed message"
                );
                false
            }
        }
    }

    fn is_send_queue_busy(&self) -> bool {
        send_queue_busy(self.send_queue_size(), self.send_queue_bytes())
    }

    fn is_send_queue_over_bytes(&self) -> bool {
        self.send_queue_bytes() >= DROP_SEND_QUEUE_BYTES
    }

    fn send_queue_size(&self) -> usize {
        PeerImp::send_queue_size(self)
    }

    fn remote_address(&self) -> SocketAddr {
        self.remote_address
    }

    fn send_tx_queue(&self) {
        if let Some(message) = self.build_tx_queue_message() {
            self.send(message);
        }
    }

    fn add_tx_queue(&self, hash: Uint256) {
        if self.tx_queue.lock().expect("peer tx queue lock").len() >= MAX_TX_QUEUE_SIZE {
            self.send_tx_queue();
        }
        self.tx_queue
            .lock()
            .expect("peer tx queue lock")
            .insert(hash);
    }

    fn remove_tx_queue(&self, hash: Uint256) {
        self.tx_queue
            .lock()
            .expect("peer tx queue lock")
            .remove(&hash);
    }

    fn charge(&self, fee: Charge, context: String) {
        // Retain the local diagnostic snapshot used by existing callers and
        // tests, but make the Resource Manager disposition authoritative.
        #[cfg(any(test, feature = "charge-capture"))]
        self.charges
            .lock()
            .expect("peer charges lock")
            .push((fee.clone(), context.clone()));

        let (consumer, disconnect_counter) = {
            let resource = self.resource.lock().expect("peer resource lock");
            (
                resource.consumer.clone(),
                resource.disconnect_counter.clone(),
            )
        };
        let Some(consumer) = consumer else {
            return;
        };
        if consumer.charge_with_context(fee, context) != Disposition::Drop
            || self.resource_drop_requested.swap(true, Ordering::AcqRel)
        {
            return;
        }
        if consumer.disconnect_with_manager_journal() {
            if let Some(counter) = disconnect_counter {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            tracing::warn!(target: "overlay", peer_id = %self.id, "charge: Resources");
            self.request_disconnect();
        }
    }

    fn id(&self) -> PeerId {
        self.id
    }

    fn requests(&self) -> Option<&crate::peer::peer_requests::PeerRequestState> {
        Some(&self.requests)
    }

    fn cluster(&self) -> bool {
        self.clustered.load(Ordering::Relaxed)
    }

    fn is_high_latency(&self) -> bool {
        self.high_latency.load(Ordering::Relaxed)
    }

    fn score(&self, have_item: bool) -> i32 {
        // Exact reference PeerImp::getScore constants
        const SP_RANDOM_MAX: i32 = 9_999;
        const SP_HAVE_ITEM: i32 = 10_000;
        const SP_LATENCY: i32 = 30; // per millisecond
        const SP_NO_LATENCY: i32 = 8_000;

        let mut score = basics::random::rand_int_to(SP_RANDOM_MAX as u32) as i32;
        if have_item {
            score += SP_HAVE_ITEM;
        }
        if let Some(latency) = self.latency() {
            score -= (latency as i32) * SP_LATENCY;
        } else {
            score -= SP_NO_LATENCY;
        }
        score
    }

    fn node_public(&self) -> PublicKey {
        self.node_public
    }

    /// rippled `PeerImp::json()`.
    fn json(&self) -> JsonValue {
        let mut ret = std::collections::BTreeMap::new();
        let string = |value: String| JsonValue::String(value);

        ret.insert(
            "public_key".to_owned(),
            string(self.node_public.to_node_public_base58()),
        );
        ret.insert(
            "address".to_owned(),
            string(endpoint_string(self.remote_address)),
        );
        if self.inbound {
            ret.insert("inbound".to_owned(), JsonValue::Bool(true));
        }
        if self.cluster() {
            ret.insert("cluster".to_owned(), JsonValue::Bool(true));
            let name = self.name();
            if !name.is_empty() {
                ret.insert("name".to_owned(), string(name));
            }
        }
        let domain = self.domain();
        if !domain.is_empty() {
            ret.insert("server_domain".to_owned(), string(domain));
        }
        let network_id = self
            .network_id
            .read()
            .expect("peer network id lock")
            .clone();
        if !network_id.is_empty() {
            ret.insert("network_id".to_owned(), string(network_id));
        }
        ret.insert("load".to_owned(), JsonValue::Signed(self.load_balance()));
        if let Some(version) = self.software_version().filter(|v| !v.is_empty()) {
            ret.insert("version".to_owned(), string(version));
        }
        ret.insert(
            "protocol".to_owned(),
            string(
                self.protocol_version
                    .read()
                    .expect("peer protocol version lock")
                    .to_string(),
            ),
        );
        if let Some(latency) = self.latency() {
            ret.insert(
                "latency".to_owned(),
                JsonValue::Unsigned(u64::from(latency)),
            );
        }
        ret.insert(
            "uptime".to_owned(),
            JsonValue::Unsigned(self.uptime().as_secs().min(u64::from(u32::MAX))),
        );

        let (min_seq, max_seq, closed_ledger_hash) = {
            let status = self.ledger_status.lock().expect("peer ledger status lock");
            (
                status.min_ledger,
                status.max_ledger,
                status.closed_ledger_hash,
            )
        };
        if min_seq != 0 || max_seq != 0 {
            ret.insert(
                "complete_ledgers".to_owned(),
                string(format!("{min_seq} - {max_seq}")),
            );
        }
        match self.tracking() {
            Tracking::Diverged => {
                ret.insert("track".to_owned(), string("diverged".to_owned()));
            }
            Tracking::Unknown => {
                ret.insert("track".to_owned(), string("unknown".to_owned()));
            }
            Tracking::Converged => {}
        }
        if closed_ledger_hash != Uint256::zero() {
            ret.insert("ledger".to_owned(), string(closed_ledger_hash.to_string()));
        }
        let last_status = *self.last_status.lock().expect("peer last status lock");
        // protocol::NodeStatus; rippled logs and skips any other value.
        let status = match last_status {
            Some(1) => Some("connecting"),
            Some(2) => Some("connected"),
            Some(3) => Some("monitoring"),
            Some(4) => Some("validating"),
            Some(5) => Some("shutting"),
            Some(other) => {
                tracing::warn!(target: "overlay", peer_id = %self.id, "Unknown status: {other}");
                None
            }
            None => None,
        };
        if let Some(status) = status {
            ret.insert("status".to_owned(), string(status.to_owned()));
        }

        ret.insert(
            "metrics".to_owned(),
            JsonValue::Object(std::collections::BTreeMap::from([
                (
                    "total_bytes_recv".to_owned(),
                    string(self.recv_metrics.total_bytes().to_string()),
                ),
                (
                    "total_bytes_sent".to_owned(),
                    string(self.sent_metrics.total_bytes().to_string()),
                ),
                (
                    "avg_bps_recv".to_owned(),
                    string(self.recv_metrics.average_bytes().to_string()),
                ),
                (
                    "avg_bps_sent".to_owned(),
                    string(self.sent_metrics.average_bytes().to_string()),
                ),
            ])),
        );
        JsonValue::Object(ret)
    }

    fn supports_feature(&self, feature: ProtocolFeature) -> bool {
        match feature {
            ProtocolFeature::ValidatorListPropagation => {
                *self
                    .protocol_version
                    .read()
                    .expect("peer protocol version lock")
                    >= ProtocolVersion::new(2, 1)
            }
            ProtocolFeature::ValidatorList2Propagation => {
                *self
                    .protocol_version
                    .read()
                    .expect("peer protocol version lock")
                    >= ProtocolVersion::new(2, 2)
            }
            ProtocolFeature::LedgerReplay => self
                .features
                .read()
                .expect("peer features lock")
                .contains(&feature),
        }
    }

    fn publisher_list_sequence(&self, publisher: PublicKey) -> Option<usize> {
        self.publisher_list_sequences
            .lock()
            .expect("peer publisher sequence lock")
            .get(&publisher)
            .copied()
    }

    fn set_publisher_list_sequence(&self, publisher: PublicKey, sequence: usize) {
        self.publisher_list_sequences
            .lock()
            .expect("peer publisher sequence lock")
            .insert(publisher, sequence);
    }

    fn fingerprint(&self) -> String {
        self.fingerprint.clone()
    }

    fn closed_ledger_hash(&self) -> Uint256 {
        self.ledger_status
            .lock()
            .expect("peer ledger status lock")
            .closed_ledger_hash
    }

    fn previous_ledger_hash(&self) -> Uint256 {
        self.ledger_status
            .lock()
            .expect("peer ledger status lock")
            .previous_ledger_hash
    }

    fn has_ledger(&self, hash: Uint256, sequence: u32) -> bool {
        let status = self.ledger_status.lock().expect("peer ledger status lock");
        if sequence != 0
            && sequence >= status.min_ledger
            && sequence <= status.max_ledger
            && self.tracking() == Tracking::Converged
        {
            return true;
        }
        status
            .recent_ledgers
            .iter()
            .any(|known_hash| *known_hash == hash)
    }

    fn ledger_range(&self) -> (u32, u32) {
        let status = self.ledger_status.lock().expect("peer ledger status lock");
        (status.min_ledger, status.max_ledger)
    }

    fn has_tx_set(&self, hash: Uint256) -> bool {
        self.known_tx_sets
            .lock()
            .expect("peer known tx sets lock")
            .iter()
            .any(|known_hash| *known_hash == hash)
    }

    fn cycle_status(&self) {
        let mut status = self.ledger_status.lock().expect("peer ledger status lock");
        status.previous_ledger_hash = status.closed_ledger_hash;
        status.closed_ledger_hash = Uint256::zero();
    }

    fn has_range(&self, min_sequence: u32, max_sequence: u32) -> bool {
        let status = self.ledger_status.lock().expect("peer ledger status lock");
        self.tracking() != Tracking::Diverged
            && status.min_ledger <= min_sequence
            && status.max_ledger >= max_sequence
    }

    fn compression_enabled(&self) -> bool {
        self.compression_enabled.load(Ordering::Relaxed)
    }

    fn tx_reduce_relay_enabled(&self) -> bool {
        self.tx_reduce_relay_enabled.load(Ordering::Relaxed)
    }

    fn features(&self) -> HashSet<ProtocolFeature> {
        self.features.read().expect("peer features lock").clone()
    }

    fn should_filter_recent_endpoint(
        &self,
        endpoint: SocketAddr,
        hops: u32,
        now: Instant,
        ttl: Duration,
    ) -> bool {
        let mut recent_endpoints = self
            .recent_endpoints
            .lock()
            .expect("peer recent endpoints lock");
        Self::expire_recent_endpoints_locked(&mut recent_endpoints, now, ttl);
        recent_endpoints
            .get(&endpoint)
            .is_some_and(|recent| recent.hops <= hops)
    }

    fn remember_recent_endpoint(
        &self,
        endpoint: SocketAddr,
        hops: u32,
        now: Instant,
        ttl: Duration,
    ) {
        let mut recent_endpoints = self
            .recent_endpoints
            .lock()
            .expect("peer recent endpoints lock");
        Self::expire_recent_endpoints_locked(&mut recent_endpoints, now, ttl);
        recent_endpoints
            .entry(endpoint)
            .and_modify(|recent| {
                if hops <= recent.hops {
                    recent.hops = hops;
                }
                recent.last_seen = now;
            })
            .or_insert(RecentEndpoint {
                hops,
                last_seen: now,
            });
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::{Duration, Instant};

    use basics::base_uint::Uint256;
    use protocol::{KeyType, SecretKey, derive_public_key};

    use super::{PeerImp, Tracking};
    use crate::message::ProtocolPayload;
    use crate::peer::{Peer, ProtocolFeature};
    use crate::protocol_version::ProtocolVersion;

    #[test]
    fn outbound_failure_notifies_peerfinder_callback() {
        let secret = SecretKey::from_bytes([0x41; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let endpoint: SocketAddr = "198.51.100.41:51235".parse().expect("endpoint");
        let peer = PeerImp::new(41, endpoint, public, "failure-peer");
        peer.set_fixed(true);
        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_callback = std::sync::Arc::clone(&observed);
        peer.set_outbound_failure_notifier(std::sync::Arc::new(move |address, fixed| {
            observed_callback
                .lock()
                .expect("observed failure callback")
                .push((address, fixed));
        }));

        peer.notify_outbound_failure();
        assert_eq!(
            observed
                .lock()
                .expect("observed failure callback")
                .as_slice(),
            &[(endpoint, true)]
        );
    }

    #[test]
    fn attached_session_queue_depth_tracks_enqueued_messages() {
        let secret = SecretKey::from_bytes([2u8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            6,
            "127.0.0.1:51234".parse().expect("endpoint"),
            public,
            "queue-depth",
        );
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let (stop, _stop_rx) = tokio::sync::watch::channel(false);
        let (_pending, _depth, _bytes) = peer.attach_session(sender, stop);

        peer.send(crate::Message::new(
            crate::ProtocolMessage::new(ProtocolPayload::Ping(crate::TmPing {
                r#type: 0,
                seq: Some(1),
                ping_time: None,
                net_time: None,
            })),
            None,
        ));
        assert_eq!(peer.send_queue_size(), 1);
        let peer_view: std::sync::Arc<dyn Peer> =
            std::sync::Arc::clone(&peer) as std::sync::Arc<dyn Peer>;
        assert_eq!(peer_view.send_queue_size(), 1);
    }

    #[test]
    fn large_sendq_reset_uses_queue_depth_before_push() {
        let secret = SecretKey::from_bytes([0x16; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            16,
            "127.0.0.1:51244".parse().expect("endpoint"),
            public,
            "sendq-reset",
        );
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let (stop, _stop_rx) = tokio::sync::watch::channel(false);
        let (_pending, _depth, _bytes) = peer.attach_session(sender, stop);

        for sequence in 0..crate::tuning::TARGET_SEND_QUEUE - 1 {
            peer.send(crate::Message::new(
                crate::ProtocolMessage::new(ProtocolPayload::Ping(crate::TmPing {
                    r#type: 0,
                    seq: Some(sequence as u32),
                    ping_time: None,
                    net_time: None,
                })),
                None,
            ));
        }
        peer.large_sendq
            .store(3, std::sync::atomic::Ordering::Release);
        peer.send(crate::Message::new(
            crate::ProtocolMessage::new(ProtocolPayload::Ping(crate::TmPing {
                r#type: 0,
                seq: Some(crate::tuning::TARGET_SEND_QUEUE as u32),
                ping_time: None,
                net_time: None,
            })),
            None,
        ));

        assert_eq!(peer.send_queue_size(), crate::tuning::TARGET_SEND_QUEUE);
        assert_eq!(
            peer.large_sendq.load(std::sync::atomic::Ordering::Acquire),
            0,
            "a pre-push depth below the target must reset largeSendq"
        );
    }

    #[test]
    fn tx_queue_builds_have_transactions_message_and_clears_queue() {
        let secret = SecretKey::from_bytes([3u8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            7,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51235),
            public,
            "peer-7",
        );

        peer.add_tx_queue(Uint256::from_u64(1));
        peer.add_tx_queue(Uint256::from_u64(2));
        let message = peer.build_tx_queue_message().expect("queue message");
        assert_eq!(
            message.protocol().message_type as i32,
            crate::ProtocolMessageType::MtHaveTransactions as i32
        );
        assert!(peer.build_tx_queue_message().is_none());
    }

    #[test]
    fn peer_tracks_runtime_flags_and_squelch_state() {
        let secret = SecretKey::from_bytes([8u8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            9,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51235),
            public,
            "peer-9",
        );

        assert!(!peer.cluster());
        peer.set_clustered(true);
        peer.set_reserved(true);
        peer.set_tx_reduce_relay_enabled(true);
        assert!(peer.cluster());
        assert!(peer.reserved());
        assert!(peer.tx_reduce_relay_enabled());

        assert_eq!(
            peer.apply_squelch(public, Duration::from_secs(300)),
            crate::squelch::AddSquelchResult::Added
        );
        assert!(peer.is_squelched(public));
        peer.remove_squelch(public);
        assert!(!peer.is_squelched(public));
    }

    #[test]
    fn configured_diverged_deadline_disconnects_after_divergence() {
        let secret = SecretKey::from_bytes([0x19; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            19,
            "127.0.0.1:51244".parse().expect("endpoint"),
            public,
            "configured-tracking-deadline",
        );
        peer.set_tracking_deadlines(Duration::ZERO, Duration::from_secs(600));
        peer.check_tracking_pair(500, 1);

        peer.on_timer_for_test();

        assert!(peer.disconnect_requested());
    }

    #[test]
    fn peer_tracking_changes_has_range_when_divergence_changes() {
        let secret = SecretKey::from_bytes([9u8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            11,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51236),
            public,
            "peer-11",
        );

        let hash = Uint256::from_u64(55);
        peer.record_ledger(hash, 200);
        peer.set_ledger_range(200, 200);
        assert!(peer.has_range(200, 200));

        peer.check_tracking(400);
        assert_eq!(peer.tracking(), Tracking::Diverged);
        assert!(!peer.has_range(200, 200));

        peer.check_tracking(210);
        assert_eq!(peer.tracking(), Tracking::Converged);
        assert!(peer.has_range(200, 200));
    }

    #[test]
    fn peer_recent_ledger_and_txset_knowledge_is_capped_at_rippled_capacity() {
        let secret = SecretKey::from_bytes([9u8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            9,
            "127.0.0.1:51235".parse().expect("endpoint"),
            public,
            "recent-cap",
        );
        peer.apply_status_change(Some(Uint256::zero()), None, None);
        assert!(
            peer.has_ledger(Uint256::zero(), 0),
            "an explicit zero status hash is retained in recent ledger knowledge"
        );
        for value in 1..=128u64 {
            peer.record_ledger(Uint256::from_u64(value), value as u32 + 1);
            peer.record_tx_set(Uint256::from_u64(value));
        }
        assert!(
            !peer.has_ledger(Uint256::zero(), 0),
            "the zero hash is evicted first once the same 128-entry capacity is exceeded"
        );
        assert!(peer.has_ledger(Uint256::from_u64(128), 0));
        assert!(!peer.has_tx_set(Uint256::from_u64(0)));
        assert!(peer.has_tx_set(Uint256::from_u64(128)));
    }

    #[test]
    fn status_change_missing_or_malformed_hashes_clear_without_remembering_zero() {
        let secret = SecretKey::from_bytes([0x0au8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            10,
            "127.0.0.1:51236".parse().expect("endpoint"),
            public,
            "status-missing-hash",
        );

        // The status-change decoder maps both absent and non-32-byte hashes to None.
        peer.apply_status_change(None, None, None);

        assert_eq!(peer.closed_ledger_hash(), Uint256::zero());
        assert_eq!(peer.previous_ledger_hash(), Uint256::zero());
        assert!(
            !peer.has_ledger(Uint256::zero(), 0),
            "absent or malformed status hashes must not create zero-hash knowledge"
        );
    }

    #[test]
    fn status_change_explicit_zero_hash_is_remembered() {
        let secret = SecretKey::from_bytes([0x0bu8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            11,
            "127.0.0.1:51237".parse().expect("endpoint"),
            public,
            "status-zero-hash",
        );

        peer.apply_status_change(Some(Uint256::zero()), None, None);

        assert_eq!(peer.closed_ledger_hash(), Uint256::zero());
        assert_eq!(peer.previous_ledger_hash(), Uint256::zero());
        assert!(
            peer.has_ledger(Uint256::zero(), 0),
            "an explicit zero status hash must create zero-hash knowledge"
        );
    }

    #[test]
    fn has_ledger_recent_hash_and_converged_range_behavior() {
        let secret = SecretKey::from_bytes([11u8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            13,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51238),
            public,
            "peer-13",
        );

        let hash = Uint256::from_u64(77);
        peer.record_ledger(hash, 300);
        peer.set_ledger_range(300, 300);
        peer.check_tracking(300);

        assert!(peer.has_ledger(Uint256::zero(), 300));
        assert!(peer.has_ledger(hash, 0));

        peer.check_tracking(600);
        assert_eq!(peer.tracking(), Tracking::Diverged);
        assert!(!peer.has_ledger(Uint256::zero(), 300));
        assert!(peer.has_ledger(hash, 0));
    }

    #[test]
    fn peer_supports_validator_list_features_from_protocol_version() {
        let secret = SecretKey::from_bytes([10u8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            12,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51237),
            public,
            "peer-12",
        );

        peer.set_protocol_version(ProtocolVersion::new(2, 0));
        assert!(!peer.supports_feature(ProtocolFeature::ValidatorListPropagation));
        assert!(!peer.supports_feature(ProtocolFeature::ValidatorList2Propagation));

        peer.set_protocol_version(ProtocolVersion::new(2, 1));
        assert!(peer.supports_feature(ProtocolFeature::ValidatorListPropagation));
        assert!(!peer.supports_feature(ProtocolFeature::ValidatorList2Propagation));

        peer.set_protocol_version(ProtocolVersion::new(2, 2));
        assert!(peer.supports_feature(ProtocolFeature::ValidatorListPropagation));
        assert!(peer.supports_feature(ProtocolFeature::ValidatorList2Propagation));
    }

    #[test]
    fn remember_status_preserves_previous_status_for_event_only_messages() {
        let secret = SecretKey::from_bytes([12u8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            14,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51239),
            public,
            "peer-14",
        );

        assert_eq!(peer.remember_status(None), None);
        assert_eq!(peer.remember_status(Some(2)), Some(2));
        assert_eq!(peer.remember_status(None), Some(2));
        assert_eq!(peer.remember_status(Some(4)), Some(4));
        assert_eq!(peer.remember_status(None), Some(4));
    }

    #[test]
    fn matching_pong_uses_local_cookie_and_ignores_peer_timestamp() {
        let secret = SecretKey::from_bytes([14u8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            16,
            "127.0.0.1:51241".parse().expect("endpoint"),
            public,
            "ping-cookie",
        );

        peer.on_timer_for_test();
        let ping = peer.queued_messages().pop().expect("timer ping");
        let ProtocolPayload::Ping(ping) = ping.protocol().payload.clone() else {
            panic!("timer must send TMPing");
        };
        let rtt = peer
            .acknowledge_ping(Some(ping.seq.expect("ping sequence")))
            .expect("matching local cookie");
        assert_eq!(peer.latency_ms(), rtt);

        peer.on_timer_for_test();
        let second_ping = peer.queued_messages().pop().expect("second timer ping");
        let ProtocolPayload::Ping(second_ping) = second_ping.protocol().payload.clone() else {
            panic!("timer must send TMPing");
        };
        assert!(
            peer.acknowledge_ping(Some(
                second_ping
                    .seq
                    .expect("second ping sequence")
                    .wrapping_add(1)
            ))
            .is_none()
        );
        assert!(peer.acknowledge_ping(None).is_none());
        assert!(!peer.disconnect_requested());
    }

    #[test]
    fn recent_endpoint_filter_same_or_lower_hops_behavior() {
        let secret = SecretKey::from_bytes([13u8; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            15,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51240),
            public,
            "peer-15",
        );

        let endpoint = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 51235);
        let now = Instant::now();
        peer.remember_recent_endpoint(endpoint, 2, now, Duration::from_secs(30));

        assert!(peer.should_filter_recent_endpoint(
            endpoint,
            2,
            now + Duration::from_secs(1),
            Duration::from_secs(30)
        ));
        assert!(peer.should_filter_recent_endpoint(
            endpoint,
            3,
            now + Duration::from_secs(1),
            Duration::from_secs(30)
        ));
        assert!(!peer.should_filter_recent_endpoint(
            endpoint,
            1,
            now + Duration::from_secs(1),
            Duration::from_secs(30)
        ));
        assert!(!peer.should_filter_recent_endpoint(
            endpoint,
            2,
            now + Duration::from_secs(31),
            Duration::from_secs(30)
        ));
    }
}

/// `PeerImp::json` parity with rippled `PeerImp::json()` (PeerImp.cpp).
#[cfg(test)]
mod json_tests {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    use basics::base_uint::Uint256;
    use protocol::{JsonValue, KeyType, SecretKey, derive_public_key};

    use super::PeerImp;
    use crate::peer::Peer;
    use crate::protocol_version::ProtocolVersion;

    fn peer(seed: u8, inbound: bool) -> Arc<PeerImp> {
        let secret = SecretKey::from_bytes([seed; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let address: SocketAddr = "198.51.100.7:51235".parse().expect("endpoint");
        PeerImp::new_with_inbound(u32::from(seed), address, inbound, public, "json-peer")
    }

    fn object(peer: &PeerImp) -> BTreeMap<String, JsonValue> {
        match peer.json() {
            JsonValue::Object(object) => object,
            other => panic!("peer json must be an object, got {other:?}"),
        }
    }

    fn string(value: &str) -> JsonValue {
        JsonValue::String(value.to_owned())
    }

    fn keys(object: &BTreeMap<String, JsonValue>) -> Vec<&str> {
        object.keys().map(String::as_str).collect()
    }

    /// A fresh outbound peer: no `id`, no `inbound` (rippled emits it only
    /// when true), no `version` (empty `Server` header), no `latency` (not
    /// measured), `protocol` as `XRPL/x.y`, `track: unknown`, `load` from the
    /// consumer and string-valued `metrics`.
    #[test]
    fn fresh_outbound_peer_json_matches_rippled_shape() {
        let peer = peer(0x51, false);
        let json = object(&peer);

        assert_eq!(
            keys(&json),
            [
                "address",
                "load",
                "metrics",
                "protocol",
                "public_key",
                "track",
                "uptime"
            ]
        );
        assert_eq!(json["address"], string("198.51.100.7:51235"));
        assert_eq!(
            json["public_key"],
            string(&peer.node_public().to_node_public_base58())
        );
        assert_eq!(json["load"], JsonValue::Signed(0));
        assert_eq!(json["protocol"], string("XRPL/2.2"));
        assert_eq!(json["track"], string("unknown"));
        assert_eq!(json["uptime"], JsonValue::Unsigned(0));
        assert_eq!(
            json["metrics"],
            JsonValue::Object(BTreeMap::from([
                ("avg_bps_recv".to_owned(), string("0")),
                ("avg_bps_sent".to_owned(), string("0")),
                ("total_bytes_recv".to_owned(), string("0")),
                ("total_bytes_sent".to_owned(), string("0")),
            ]))
        );
    }

    /// The ledger, tracking, status, version and latency fields follow
    /// rippled's presence rules and formats.
    #[test]
    fn connected_inbound_peer_json_matches_rippled_fields() {
        let peer = peer(0x52, true);
        peer.set_software_version(Some("rippled-2.4.0".to_owned()));
        peer.set_protocol_version(ProtocolVersion::new(2, 1));
        let closed =
            Uint256::from_hex("0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF")
                .expect("closed hash");
        let previous =
            Uint256::from_hex("FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210")
                .expect("previous hash");
        peer.apply_status_change(Some(closed), Some(previous), Some((32_570, 98_765_432)));
        peer.remember_status(Some(4));
        peer.check_tracking_pair(1_000, 1_000);
        // A measured 0 ms round trip is still a measurement.
        peer.update_latency(0);

        let json = object(&peer);
        assert_eq!(json["inbound"], JsonValue::Bool(true));
        assert_eq!(json["version"], string("rippled-2.4.0"));
        assert_eq!(json["protocol"], string("XRPL/2.1"));
        assert_eq!(json["complete_ledgers"], string("32570 - 98765432"));
        assert_eq!(json["ledger"], string(&closed.to_string()));
        assert_eq!(json["status"], string("validating"));
        assert_eq!(json["latency"], JsonValue::Unsigned(0));
        assert!(!json.contains_key("track"), "converged emits no track");
        assert!(
            !json.contains_key("previous_ledger"),
            "rippled does not report the previous ledger hash"
        );
        assert!(!json.contains_key("id"));

        peer.check_tracking_pair(0, 1_000);
        assert_eq!(object(&peer)["track"], string("diverged"));

        // Unknown NodeStatus values are not reported.
        peer.remember_status(Some(9));
        assert!(!object(&peer).contains_key("status"));
        for (status, name) in [
            (1, "connecting"),
            (2, "connected"),
            (3, "monitoring"),
            (5, "shutting"),
        ] {
            peer.remember_status(Some(status));
            assert_eq!(object(&peer)["status"], string(name));
        }
    }

    /// rippled seeds the moving average with the first sample, even 0 ms:
    /// `latency_ ? (*latency_ * 7 + rtt) / 8 : rtt`.
    #[test]
    fn zero_millisecond_first_sample_seeds_the_latency_average() {
        let peer = peer(0x53, false);
        peer.update_latency(0);
        peer.update_latency(80);
        assert_eq!(peer.latency_ms(), 10);
        assert_eq!(object(&peer)["latency"], JsonValue::Unsigned(10));
    }

    /// rippled `getScore`: a measured latency (even 0 ms) costs
    /// `latency * spLatency`, never the `spNoLatency` penalty.
    #[test]
    fn measured_zero_latency_does_not_take_the_no_latency_penalty() {
        let peer = peer(0x54, false);
        peer.update_latency(0);
        for _ in 0..64 {
            assert!(peer.score(false) >= 0);
        }
    }

    /// `load` is the resource consumer's balance (`usage_.balance()`).
    #[test]
    fn load_reports_the_resource_consumer_balance() {
        let peer = peer(0x55, true);
        let manager = resource::make_manager(
            Arc::new(resource::NullCollector),
            Arc::new(resource::NullJournal),
        );
        let consumer = manager.new_inbound_endpoint(peer.remote_address());
        consumer.charge(resource::Charge::new(250, "test"));
        let balance = consumer.balance();
        assert!(balance > 0);
        peer.install_resource_consumer(consumer, Arc::new(AtomicU64::new(0)));
        assert_eq!(object(&peer)["load"], JsonValue::Signed(balance));
        manager.stop();
    }

    /// `network_id` and `server_domain` are the raw handshake headers,
    /// reported only when non-empty.
    #[test]
    fn handshake_network_id_and_server_domain_are_reported() {
        let peer = peer(0x56, false);
        let mut headers = http::HeaderMap::new();
        headers.insert("Network-ID", http::HeaderValue::from_static("21338"));
        headers.insert(
            "Server-Domain",
            http::HeaderValue::from_static("example.com"),
        );
        peer.record_handshake_headers(&headers);
        let json = object(&peer);
        assert_eq!(json["network_id"], string("21338"));
        assert_eq!(json["server_domain"], string("example.com"));

        let bare = self::peer(0x57, false);
        let mut empty = http::HeaderMap::new();
        empty.insert("Network-ID", http::HeaderValue::from_static(""));
        bare.record_handshake_headers(&empty);
        let json = object(&bare);
        assert!(!json.contains_key("network_id"));
        assert!(!json.contains_key("server_domain"));
    }

    /// `cluster: true` for cluster members, plus `name` when the member has
    /// one. A name is never reported for a non-member.
    #[test]
    fn cluster_membership_and_name_are_reported() {
        let peer = peer(0x58, false);
        peer.set_name("alpha".to_owned());
        assert!(!object(&peer).contains_key("cluster"));
        assert!(!object(&peer).contains_key("name"));

        peer.set_clustered(true);
        let json = object(&peer);
        assert_eq!(json["cluster"], JsonValue::Bool(true));
        assert_eq!(json["name"], string("alpha"));

        peer.set_name(String::new());
        let json = object(&peer);
        assert_eq!(json["cluster"], JsonValue::Bool(true));
        assert!(!json.contains_key("name"));
    }

    /// Bytes moved through the session show up as string totals.
    #[test]
    fn recorded_traffic_appears_in_metrics() {
        let peer = peer(0x59, false);
        peer.record_bytes_received(1_200);
        peer.record_bytes_received(34);
        peer.record_bytes_sent(56);
        let JsonValue::Object(metrics) = object(&peer)["metrics"].clone() else {
            panic!("metrics object");
        };
        assert_eq!(metrics["total_bytes_recv"], string("1234"));
        assert_eq!(metrics["total_bytes_sent"], string("56"));
    }

    /// rippled `Metrics::addMessage`: once at least a second has passed,
    /// the interval's bytes per second enter a 30-slot ring that starts full
    /// of zeros (`circular_buffer{30, 0ull}`), and the average is over all 30.
    #[test]
    fn traffic_average_uses_a_thirty_slot_zero_filled_ring() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let metrics = super::TrafficMetrics::new_at(start);
        metrics.add_message_at(500, start + Duration::from_millis(400));
        assert_eq!(metrics.average_bytes(), 0, "under one second: no sample");
        metrics.add_message_at(2_500, start + Duration::from_millis(1_500));
        // 3000 bytes over 1 whole second, averaged over 30 slots.
        assert_eq!(metrics.average_bytes(), 100);
        assert_eq!(metrics.total_bytes(), 3_000);

        // 9000 bytes over 3 (truncated) seconds = 3000/s.
        metrics.add_message_at(9_000, start + Duration::from_millis(4_900));
        assert_eq!(metrics.average_bytes(), (3_000 + 3_000) / 30);

        // The ring holds 30 samples: after 30 more 60/s samples the earlier
        // ones are gone.
        let mut now = start + Duration::from_millis(4_900);
        for _ in 0..30 {
            now += Duration::from_secs(1);
            metrics.add_message_at(60, now);
        }
        assert_eq!(metrics.average_bytes(), 60);
        assert_eq!(metrics.total_bytes(), 3_000 + 9_000 + 30 * 60);
    }

    /// rippled rounds the ping round trip to the nearest millisecond
    /// (`std::chrono::round`, ties to even) instead of truncating.
    #[test]
    fn ping_round_trip_rounds_to_nearest_millisecond() {
        use std::time::Duration;

        assert_eq!(super::rtt_millis(Duration::from_micros(1_499)), 1);
        assert_eq!(super::rtt_millis(Duration::from_micros(1_500)), 2);
        assert_eq!(super::rtt_millis(Duration::from_micros(2_500)), 2);
        assert_eq!(super::rtt_millis(Duration::from_micros(2_501)), 3);
        assert_eq!(super::rtt_millis(Duration::from_micros(999)), 1);
        assert_eq!(super::rtt_millis(Duration::from_micros(400)), 0);
    }

    /// beast `IP::Endpoint::to_string` omits a zero port (and the IPv6
    /// brackets that only frame a port).
    #[test]
    fn address_matches_beast_endpoint_formatting() {
        assert_eq!(
            super::endpoint_string("198.51.100.7:51235".parse().expect("v4")),
            "198.51.100.7:51235"
        );
        assert_eq!(
            super::endpoint_string("[2001:db8::7]:51235".parse().expect("v6")),
            "[2001:db8::7]:51235"
        );
        assert_eq!(
            super::endpoint_string("198.51.100.7:0".parse().expect("v4 no port")),
            "198.51.100.7"
        );
        assert_eq!(
            super::endpoint_string("[2001:db8::7]:0".parse().expect("v6 no port")),
            "2001:db8::7"
        );
    }
}

/// rippled 3.5.0 send-queue byte accounting (d160d1f9cb, b44db94fed).
#[cfg(test)]
mod send_queue_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use protocol::{KeyType, SecretKey, derive_public_key};

    use super::PeerImp;
    use crate::message::{Message, ProtocolMessage, ProtocolPayload, TmLedgerData, TmPing};
    use crate::peer::Peer;
    use crate::tuning::{
        DROP_SEND_QUEUE, DROP_SEND_QUEUE_BYTES, MAX_SEND_QUEUE_BYTES, SENDQ_INTERVALS,
    };

    fn attached_peer(seed: u8) -> (Arc<PeerImp>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let secret = SecretKey::from_bytes([seed; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let peer = PeerImp::new(
            u32::from(seed),
            format!("127.0.0.1:{}", 40_000 + u16::from(seed))
                .parse()
                .expect("endpoint"),
            public,
            "send-queue",
        );
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        // Keep the receiver alive so sends are accepted.
        std::mem::forget(receiver);
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        std::mem::forget(stop_rx);
        let (_pending, depth, bytes) = peer.attach_session(sender, stop);
        (peer, depth, bytes)
    }

    fn ping(seq: u32) -> Message {
        Message::new(
            ProtocolMessage::new(ProtocolPayload::Ping(TmPing {
                r#type: 0,
                seq: Some(seq),
                ping_time: None,
                net_time: None,
            })),
            None,
        )
    }

    fn ledger_data() -> Message {
        Message::new(
            ProtocolMessage::new(ProtocolPayload::LedgerData(TmLedgerData {
                ledger_hash: vec![1; 32],
                ledger_seq: 1,
                r#type: 1,
                ..TmLedgerData::default()
            })),
            None,
        )
    }

    #[test]
    fn constants_match_rippled_tuning() {
        assert_eq!(DROP_SEND_QUEUE_BYTES, 32 * 1024 * 1024);
        assert_eq!(MAX_SEND_QUEUE_BYTES, 128 * 1024 * 1024);
    }

    #[test]
    fn send_fails_the_peer_only_past_the_max_send_queue_bytes() {
        let (peer, _depth, bytes) = attached_peer(0x31);
        let size = ping(1).get_buffer_size();

        bytes.store(MAX_SEND_QUEUE_BYTES - size, Ordering::Release);
        peer.send(ping(1));
        assert!(
            !peer.disconnect_requested(),
            "exactly at the limit is allowed"
        );
        assert_eq!(peer.send_queue_bytes(), MAX_SEND_QUEUE_BYTES);

        peer.send(ping(2));
        assert!(peer.disconnect_requested(), "past the limit fails the peer");
        assert_eq!(peer.send_queue_bytes(), MAX_SEND_QUEUE_BYTES);
    }

    #[test]
    fn relayed_messages_are_dropped_at_the_drop_bytes_without_failing_the_peer() {
        let (peer, depth, bytes) = attached_peer(0x32);

        bytes.store(DROP_SEND_QUEUE_BYTES - 1, Ordering::Release);
        assert!(peer.send_relayed(ping(1)));
        assert_eq!(depth.load(Ordering::Acquire), 1);

        let before = bytes.load(Ordering::Acquire);
        assert!(before >= DROP_SEND_QUEUE_BYTES);
        assert!(!peer.send_relayed(ping(2)));
        assert!(!peer.disconnect_requested());
        assert_eq!(bytes.load(Ordering::Acquire), before);
        assert_eq!(depth.load(Ordering::Acquire), 1);
    }

    #[test]
    fn the_queue_is_busy_by_message_count_or_bytes() {
        let (peer, depth, bytes) = attached_peer(0x33);
        assert!(!peer.is_send_queue_busy());

        bytes.store(DROP_SEND_QUEUE_BYTES, Ordering::Release);
        assert!(peer.is_send_queue_busy());
        assert!(peer.is_send_queue_over_bytes());
        // As in rippled, `send` does not shed replies: the busy checks are
        // made before a request is served, and a reply is queued.
        peer.send(ledger_data());
        assert_eq!(depth.load(Ordering::Acquire), 1);
        assert!(!peer.disconnect_requested());

        bytes.store(0, Ordering::Release);
        depth.store(DROP_SEND_QUEUE, Ordering::Release);
        assert!(peer.is_send_queue_busy());
        assert!(!peer.is_send_queue_over_bytes());
    }

    #[test]
    fn a_queue_over_the_drop_bytes_counts_as_large() {
        let (peer, _depth, bytes) = attached_peer(0x34);
        bytes.store(DROP_SEND_QUEUE_BYTES, Ordering::Release);

        // Each timer tick pings; answering keeps the ping timeout away, but
        // the queue stays over the byte limit, so the count is never reset.
        for _ in 0..=SENDQ_INTERVALS {
            assert!(!peer.disconnect_requested());
            peer.on_timer_for_test();
            let _ = peer.acknowledge_ping(peer.outstanding_ping_sequence());
        }
        assert!(peer.disconnect_requested(), "large send queue by bytes");
    }

    #[test]
    fn a_small_queue_resets_the_large_count() {
        let (peer, _depth, _bytes) = attached_peer(0x35);
        for _ in 0..=SENDQ_INTERVALS + 2 {
            peer.on_timer_for_test();
            let _ = peer.acknowledge_ping(peer.outstanding_ping_sequence());
        }
        assert!(!peer.disconnect_requested());
    }

    #[test]
    fn an_oversized_message_is_dropped_and_the_peer_kept() {
        let (peer, depth, _bytes) = attached_peer(0x36);
        // A payload one byte past what the header's size field can describe.
        let oversized = Message::new(
            ProtocolMessage::new(ProtocolPayload::Validation(crate::message::TmValidation {
                validation: vec![0; crate::MAXIMUM_MESSAGE_SIZE - 4],
                ..crate::message::TmValidation::default()
            })),
            None,
        );
        assert!(oversized.oversized());
        assert!(peer.dropped_oversized(&oversized));
        peer.send(oversized.clone());
        assert_eq!(depth.load(Ordering::Acquire), 0);
        assert!(!peer.disconnect_requested());
        assert!(!peer.send_relayed(oversized));
        assert_eq!(depth.load(Ordering::Acquire), 0);
        peer.send(ping(1));
        assert_eq!(depth.load(Ordering::Acquire), 1);
        assert!(!peer.dropped_oversized(&ping(2)));
    }

    // After merging overlay-a and overlay-b, `send` records an outbound
    // request once, and not for a message it drops as oversized.
    #[test]
    fn send_records_a_request_once_and_not_for_an_oversized_message() {
        use crate::message::TmGetLedger;
        let (peer, depth, _bytes) = attached_peer(0x39);
        let hash = basics::base_uint::Uint256::from_slice(&[7; 32]).expect("hash");
        let get_ledger = |node_id: Vec<u8>| {
            Message::new(
                ProtocolMessage::new(ProtocolPayload::GetLedger(TmGetLedger {
                    itype: 2,
                    ledger_hash: Some(hash.data().to_vec()),
                    node_i_ds: vec![node_id],
                    ..TmGetLedger::default()
                })),
                None,
            )
        };
        let requests = peer.requests().expect("PeerImp keeps request state");

        let oversized = get_ledger(vec![0; crate::MAXIMUM_MESSAGE_SIZE]);
        assert!(oversized.oversized());
        peer.send(oversized);
        assert_eq!(depth.load(Ordering::Acquire), 0);
        assert!(!requests.consume_ledger_data_request(hash));

        peer.send(get_ledger(vec![0; 33]));
        assert_eq!(depth.load(Ordering::Acquire), 1);
        assert!(requests.consume_ledger_data_request(hash));
        assert!(
            !requests.consume_ledger_data_request(hash),
            "one send records one request"
        );
    }

    // rippled 6f5643057e: the peer timer is armed only on an open peer.
    #[tokio::test]
    async fn the_lifecycle_timer_is_not_armed_on_a_closed_peer() {
        let (peer, _depth, _bytes) = attached_peer(0x37);
        peer.request_disconnect();
        peer.start_lifecycle_timer(&tokio::runtime::Handle::current());
        assert!(!peer.lifecycle_timer_active());

        let (open, _depth, _bytes) = attached_peer(0x38);
        open.start_lifecycle_timer(&tokio::runtime::Handle::current());
        assert!(open.lifecycle_timer_active());
        open.stop_lifecycle_timer();
    }
}
