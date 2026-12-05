//! Peer session ownership above the negotiated overlay handshake.

use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

use crate::Compressed;
use crate::message::{
    Message, MessageHeader, MessageRejection, ProtocolMessage, ProtocolMessageError,
    ProtocolMessageHandler, RejectedSize, invoke_protocol_message, protocol_message_name,
};
use crate::overlay_impl::OverlayError;
use crate::peer::{Peer, PeerId};
use crate::peer_imp::PeerImp;
use crate::tuning::{
    MAX_FRAME_BYTES, MAX_READ_BUFFER_BYTES, READ_ACTIVITY_DEADLINE, READ_BUFFER_BYTES,
    READ_BUFFER_HIGH_WATER, READ_BUFFER_SLACK_FACTOR, WRITE_DEADLINE,
};

/// The decoder rejects a declared payload or decompressed size above
/// `MAXIMUM_MESSAGE_SIZE`, and every complete frame is consumed, so the read
/// buffer holds at most one incomplete frame plus one read (rippled
/// `tuning::kMaxReadBufferBytes`).
const SESSION_RAW_BUFFER_CAPACITY: usize = MAX_READ_BUFFER_BYTES;

/// rippled `resource::kFeeMalformedData` (2000, "malformed data"): data no
/// honest peer would send, charged for a frame that cannot be read.
static FEE_MALFORMED_DATA: std::sync::LazyLock<resource::Charge> =
    std::sync::LazyLock::new(|| resource::Charge::new(2_000, "malformed data"));
/// Retry a transport-retained matching reply on rippled's documented
/// `InboundLedger::kLedgerAcquireTimeout` cadence (3 seconds), rather than
/// spinning at an invented one-millisecond transport interval. This is a
/// retry cadence adaptation only: the matching frame remains session-owned
/// until Worker 2 admits it or the session reaches terminal close/stop.
const DEFERRED_LEDGER_DATA_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

pub trait PeerSessionStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> PeerSessionStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

pub type BoxPeerSessionStream = Box<dyn PeerSessionStream>;

pub trait PeerSessionHooks: Send + Sync {
    fn max_manifests_message_size(&self) -> usize {
        crate::message::MAXIMUM_MANIFESTS_MESSAGE_SIZE
    }

    fn on_message_begin(&self, _peer: &Arc<PeerImp>, _header: &MessageHeader, _compressed: bool) {}
    fn on_message(&self, _peer: &Arc<PeerImp>, _message: &ProtocolMessage) {}
    /// Returns true only when one bounded ledger-data frame was retained for
    /// later admission. The session then pauses further reads from this peer.
    fn on_message_end(
        &self,
        _peer: &Arc<PeerImp>,
        _header: &MessageHeader,
        _message: &ProtocolMessage,
    ) -> bool {
        false
    }
    /// Retry the one transport-owned deferred frame for this peer. Returning
    /// true preserves the read pause; false releases it or observes a
    /// terminal route disposition.
    fn retry_deferred_ledger_data(&self, _peer: &Arc<PeerImp>) -> bool {
        false
    }
    /// A frame whose type has no handler. `received` is how much of its
    /// payload arrived with its header.
    fn on_message_unknown(&self, _peer: &Arc<PeerImp>, _message_type: u16, _received: usize) {}
    /// A frame dropped before it was parsed (rippled `onMessageRejected`).
    fn on_message_rejected(
        &self,
        _peer: &Arc<PeerImp>,
        _message_type: u16,
        _size: RejectedSize,
        _reason: MessageRejection,
    ) {
    }
    /// The rest of a frame handled from its header, dropped as it arrived.
    fn on_skipped_bytes(&self, _peer: &Arc<PeerImp>, _bytes: usize) {}
    fn on_session_closed(&self, _peer: &Arc<PeerImp>) {}
}

#[allow(dead_code)]
#[derive(Debug, Default)]
pub struct NoopPeerSessionHooks;

impl PeerSessionHooks for NoopPeerSessionHooks {}

pub struct PeerSessionStarter {
    stream: Option<BoxPeerSessionStream>,
    initial_buffer: Vec<u8>,
    initial_buffer_rejected: bool,
    stop_requested: watch::Receiver<bool>,
}

impl std::fmt::Debug for PeerSessionStarter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PeerSessionStarter")
            .finish_non_exhaustive()
    }
}

impl PeerSessionStarter {
    pub fn new(stream: BoxPeerSessionStream, stop_requested: watch::Receiver<bool>) -> Self {
        Self {
            stream: Some(stream),
            initial_buffer: Vec::new(),
            initial_buffer_rejected: false,
            stop_requested,
        }
    }

    /// Seed the session decoder with bytes read after the HTTP upgrade.
    pub fn with_initial_buffer(mut self, initial_buffer: Vec<u8>) -> Self {
        // Upgrade read-ahead must enter through the same finite raw-frame
        // envelope as subsequent socket reads. Drop excess immediately; the
        // started session takes the normal terminal disconnect path.
        if initial_buffer.len() > SESSION_RAW_BUFFER_CAPACITY {
            self.initial_buffer_rejected = true;
            self.initial_buffer.clear();
        } else {
            self.initial_buffer = initial_buffer;
        }
        self
    }

    pub fn start(
        self,
        peer: Arc<PeerImp>,
        hooks: Arc<dyn PeerSessionHooks>,
        on_close: Arc<dyn Fn(PeerId) + Send + Sync>,
    ) -> JoinHandle<Result<(), OverlayError>> {
        self.start_on(&tokio::runtime::Handle::current(), peer, hooks, on_close)
    }

    pub fn start_on(
        mut self,
        handle: &tokio::runtime::Handle,
        peer: Arc<PeerImp>,
        hooks: Arc<dyn PeerSessionHooks>,
        on_close: Arc<dyn Fn(PeerId) + Send + Sync>,
    ) -> JoinHandle<Result<(), OverlayError>> {
        let stream = self.stream.take().expect("peer session stream must exist");
        let initial_buffer = std::mem::take(&mut self.initial_buffer);
        let initial_buffer_rejected = self.initial_buffer_rejected;
        let stop_requested = self.stop_requested.clone();
        let (session_stop_tx, session_stop_rx) = watch::channel(false);
        // rippled's sendQueue_ is unbounded; PeerImp's timer disconnects a
        // peer whose queue stays large (kSendqIntervals ticks), and reply-like
        // traffic is shed at kDropSendQueue inside PeerImp::send.
        let (sender, receiver) = mpsc::unbounded_channel();
        let (pending, outbound_queue_depth, outbound_queue_bytes) =
            peer.attach_session(sender.clone(), session_stop_tx);
        tracing::debug!(
            target: "overlay",
            peer_id = %peer.id(),
            pending_messages = pending.len(),
            "Peer session starting"
        );
        handle.spawn(async move {
            let session = PeerSession::new(
                peer,
                stream,
                initial_buffer,
                initial_buffer_rejected,
                receiver,
                pending,
                outbound_queue_depth,
                outbound_queue_bytes,
                stop_requested,
                session_stop_rx,
                hooks,
                on_close,
            );
            session.run().await
        })
    }
}

struct PeerSession {
    peer: Arc<PeerImp>,
    stream: Option<BoxPeerSessionStream>,
    initial_buffer: Vec<u8>,
    initial_buffer_rejected: bool,
    outbound: mpsc::UnboundedReceiver<Message>,
    pending_outbound: Vec<Message>,
    outbound_queue_depth: Arc<std::sync::atomic::AtomicUsize>,
    outbound_queue_bytes: Arc<std::sync::atomic::AtomicUsize>,
    stop_requested: watch::Receiver<bool>,
    session_stop: watch::Receiver<bool>,
    hooks: Arc<dyn PeerSessionHooks>,
    on_close: Arc<dyn Fn(PeerId) + Send + Sync>,
}

struct PeerSessionCloseGuard {
    peer: Arc<PeerImp>,
    hooks: Arc<dyn PeerSessionHooks>,
    on_close: Arc<dyn Fn(PeerId) + Send + Sync>,
    closed: bool,
}

impl PeerSessionCloseGuard {
    fn new(
        peer: Arc<PeerImp>,
        hooks: Arc<dyn PeerSessionHooks>,
        on_close: Arc<dyn Fn(PeerId) + Send + Sync>,
    ) -> Self {
        Self {
            peer,
            hooks,
            on_close,
            closed: false,
        }
    }

    fn close(&mut self) {
        if self.closed {
            return;
        }
        tracing::debug!(
            target: "overlay",
            peer_id = %self.peer.id(),
            "Session close guard triggered"
        );
        self.peer.detach_session();
        (self.on_close)(self.peer.id());
        self.hooks.on_session_closed(&self.peer);
        self.closed = true;
    }
}

impl Drop for PeerSessionCloseGuard {
    fn drop(&mut self) {
        self.close();
    }
}

impl PeerSession {
    #[allow(clippy::too_many_arguments)]
    fn new(
        peer: Arc<PeerImp>,
        stream: BoxPeerSessionStream,
        initial_buffer: Vec<u8>,
        initial_buffer_rejected: bool,
        outbound: mpsc::UnboundedReceiver<Message>,
        pending_outbound: Vec<Message>,
        outbound_queue_depth: Arc<std::sync::atomic::AtomicUsize>,
        outbound_queue_bytes: Arc<std::sync::atomic::AtomicUsize>,
        stop_requested: watch::Receiver<bool>,
        session_stop: watch::Receiver<bool>,
        hooks: Arc<dyn PeerSessionHooks>,
        on_close: Arc<dyn Fn(PeerId) + Send + Sync>,
    ) -> Self {
        Self {
            peer,
            stream: Some(stream),
            initial_buffer,
            initial_buffer_rejected,
            outbound,
            pending_outbound,
            outbound_queue_depth,
            outbound_queue_bytes,
            stop_requested,
            session_stop,
            hooks,
            on_close,
        }
    }

    async fn run(mut self) -> Result<(), OverlayError> {
        let mut close_guard = PeerSessionCloseGuard::new(
            Arc::clone(&self.peer),
            Arc::clone(&self.hooks),
            Arc::clone(&self.on_close),
        );
        if self.initial_buffer_rejected {
            self.peer.request_disconnect();
            return Err(OverlayError::InvalidRequest(
                "initial read-ahead exceeded session raw frame capacity".to_owned(),
            ));
        }
        tracing::info!(
            target: "overlay",
            peer_id = %self.peer.id(),
            ip = %self.peer.remote_address(),
            "Peer connected"
        );
        let result = self.run_inner().await;
        match &result {
            Ok(()) => tracing::info!(
                target: "overlay",
                peer_id = %self.peer.id(),
                ip = %self.peer.remote_address(),
                reason = "clean shutdown",
                "Peer disconnected"
            ),
            Err(error) => {
                tracing::warn!(
                    target: "overlay",
                    peer_id = %self.peer.id(),
                    error = %error,
                    "Bad data from peer"
                );
                tracing::info!(
                    target: "overlay",
                    peer_id = %self.peer.id(),
                    ip = %self.peer.remote_address(),
                    reason = %error,
                    "Peer disconnected"
                );
            }
        }
        close_guard.close();
        result
    }

    async fn run_inner(&mut self) -> Result<(), OverlayError> {
        let stream = self.stream.take().expect("peer session stream must exist");
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut buffer = std::mem::take(&mut self.initial_buffer);
        let mut handler = PeerSessionDispatch::new(Arc::clone(&self.peer), Arc::clone(&self.hooks));

        if *self.stop_requested.borrow() || *self.session_stop.borrow() {
            return Ok(());
        }

        let compression = self.peer.compression_enabled();

        // Pending messages remain in the queue depth until their socket write
        // completes, matching rippled's sendQueue_ ownership.
        for message in self.pending_outbound.drain(..) {
            let write_result =
                write_message_with_deadline(&mut writer, &message, compression).await;
            self.outbound_queue_depth
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            self.outbound_queue_bytes.fetch_sub(
                message.get_buffer_size(),
                std::sync::atomic::Ordering::AcqRel,
            );
            self.peer.record_bytes_sent(write_result? as u64);
        }

        // Spawn a dedicated writer task — runs independently from the reader.
        // in-flight simultaneously. This split matches that: the reader task
        // dispatches inbound messages while the writer task drains outbound
        // messages, both running concurrently on the tokio runtime.
        let mut outbound_rx = std::mem::replace(
            &mut self.outbound,
            mpsc::unbounded_channel().1, // placeholder — won't be used
        );
        let mut writer_stop = self.stop_requested.clone();
        let mut writer_session_stop = self.session_stop.clone();
        let (writer_dead_tx, mut writer_dead_rx) = watch::channel(false);
        let outbound_queue_depth = Arc::clone(&self.outbound_queue_depth);
        let outbound_queue_bytes = Arc::clone(&self.outbound_queue_bytes);
        let writer_peer = Arc::clone(&self.peer);
        let writer_task = tokio::spawn(async move {
            let mut write_failed = false;
            loop {
                tokio::select! {
                    biased; // prioritize shutdown signals
                    changed = writer_stop.changed() => {
                        let _ = changed;
                        break;
                    }
                    changed = writer_session_stop.changed() => {
                        let _ = changed;
                        break;
                    }
                    Some(message) = outbound_rx.recv() => {
                        let write_result = write_message_with_deadline(&mut writer, &message, compression).await;
                        outbound_queue_depth.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                        outbound_queue_bytes.fetch_sub(message.get_buffer_size(), std::sync::atomic::Ordering::AcqRel);
                        let Ok(written) = write_result else {
                            write_failed = true;
                            break;
                        };
                        writer_peer.record_bytes_sent(written as u64);
                        // Drain immediately available work in one batch. A
                        // message leaves the depth only after its write returns.
                        while let Ok(message) = outbound_rx.try_recv() {
                            let write_result = write_message_with_deadline(&mut writer, &message, compression).await;
                            outbound_queue_depth.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                            outbound_queue_bytes.fetch_sub(message.get_buffer_size(), std::sync::atomic::Ordering::AcqRel);
                            let Ok(written) = write_result else {
                                write_failed = true;
                                break;
                            };
                            writer_peer.record_bytes_sent(written as u64);
                        }
                        if write_failed {
                            break;
                        }
                    }
                    else => break,
                }
            }

            // `AsyncWrite::shutdown` on the TLS stream sends close_notify.
            // Bound it so a non-cooperating peer cannot stall application
            // shutdown after the writer has been told to stop.
            if !write_failed {
                let _ = timeout(WRITE_DEADLINE, writer.shutdown()).await;
            }
            let _ = writer_dead_tx.send(true);
        });

        // Reader loop — runs independently from the writer task.
        // Reads from the socket, parses messages, dispatches to handlers.
        let read_result = async {
            let mut deferred_retry_at = None;
            let mut reader_state = ReadState::default();
            loop {
                let consumed = consume_frames(&mut buffer, &mut reader_state, &mut handler)?;
                if consumed.deferred_ledger_data {
                    // A deferred ledger reply retains the one bounded
                    // transport frame, but must not block protocol control
                    // traffic behind it. In particular, PING/PONG remains
                    // live while the coordinator retries admission.
                    deferred_retry_at.get_or_insert_with(|| {
                        Instant::now() + DEFERRED_LEDGER_DATA_RETRY_INTERVAL
                    });
                }
                release_read_buffer(&mut buffer, consumed.largest_frame);

                if *self.stop_requested.borrow() || *self.session_stop.borrow() {
                    break;
                }

                let retry_deferred = async {
                    match deferred_retry_at {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    result = read_message_with_deadline(
                        &mut reader,
                        &mut buffer,
                        reader_state.frame_bytes,
                    ) => {
                        match result? {
                            ReadOutcome::EndOfStream => break,
                            ReadOutcome::Progress(read) => {
                                self.peer.record_bytes_received(read as u64);
                            }
                        }
                    }
                    _ = retry_deferred => {
                        if self.hooks.retry_deferred_ledger_data(&self.peer) {
                            deferred_retry_at = Some(
                                Instant::now() + DEFERRED_LEDGER_DATA_RETRY_INTERVAL,
                            );
                        } else {
                            deferred_retry_at = None;
                        }
                    }
                    changed = self.stop_requested.changed() => {
                        let _ = changed;
                        break;
                    }
                    changed = self.session_stop.changed() => {
                        let _ = changed;
                        break;
                    }
                    changed = writer_dead_rx.changed() => {
                        // Writer died — tear down the session immediately.
                        // Without this, the peer looks connected but all
                        // outbound requests are silently dropped.
                        let _ = changed;
                        tracing::warn!(
                            target: "overlay",
                            peer_id = %self.peer.id(),
                            "Peer timeout — no response"
                        );
                        break;
                    }
                }
            }
            Ok::<(), OverlayError>(())
        }
        .await;

        // Remove the sender and request the writer's graceful TLS shutdown.
        // Joining it avoids dropping an in-flight close_notify on application
        // stop and leaves no detached session writer behind.
        self.peer.detach_session();
        let _ = writer_task.await;

        read_result
    }
}

enum ReadOutcome {
    /// Bytes read from the socket.
    Progress(usize),
    EndOfStream,
}

struct PeerSessionDispatch {
    peer: Arc<PeerImp>,
    hooks: Arc<dyn PeerSessionHooks>,
    deferred_ledger_data: bool,
}

impl PeerSessionDispatch {
    fn new(peer: Arc<PeerImp>, hooks: Arc<dyn PeerSessionHooks>) -> Self {
        Self {
            peer,
            hooks,
            deferred_ledger_data: false,
        }
    }

    fn take_deferred_ledger_data(&mut self) -> bool {
        std::mem::take(&mut self.deferred_ledger_data)
    }
}

impl ProtocolMessageHandler for PeerSessionDispatch {
    fn compression_enabled(&self) -> bool {
        self.peer.compression_enabled()
    }

    fn max_manifests_message_size(&self) -> usize {
        self.hooks.max_manifests_message_size()
    }

    fn cluster(&self) -> bool {
        self.peer.cluster()
    }

    fn on_message_begin(&mut self, header: &MessageHeader, compressed: bool) {
        tracing::debug!(
            target: "overlay",
            peer_id = %self.peer.id(),
            msg_type = header.message_type,
            size_bytes = header.total_wire_size,
            "Message received"
        );
        self.hooks.on_message_begin(&self.peer, header, compressed);
    }

    fn on_message(&mut self, message: &ProtocolMessage) {
        self.hooks.on_message(&self.peer, message);
    }

    fn on_message_end(&mut self, header: &MessageHeader, message: &ProtocolMessage) {
        self.deferred_ledger_data = self.hooks.on_message_end(&self.peer, header, message);
    }

    fn on_message_unknown(&mut self, message_type: u16, received: usize) {
        tracing::trace!(
            target: "overlay",
            peer_id = %self.peer.id(),
            msg_type = message_type,
            "onMessageUnknown"
        );
        self.hooks
            .on_message_unknown(&self.peer, message_type, received);
    }

    fn on_message_rejected(
        &mut self,
        message_type: u16,
        size: RejectedSize,
        reason: MessageRejection,
    ) {
        tracing::debug!(
            target: "overlay",
            peer_id = %self.peer.id(),
            "onMessageRejected: {}, {} of {} wire bytes received, {} uncompressed, {}",
            protocol_message_name(i32::from(message_type)),
            size.received,
            size.wire,
            size.uncompressed,
            reason.reason()
        );
        self.hooks
            .on_message_rejected(&self.peer, message_type, size, reason);
    }
}

enum DispatchOutcome {
    /// The frame at the front is incomplete; `hint` more bytes complete it,
    /// if its header is known.
    Incomplete { hint: usize },
    Consumed {
        consumed: usize,
        deferred_ledger_data: bool,
    },
}

fn dispatch_available(
    buffer: &[u8],
    handler: &mut PeerSessionDispatch,
) -> Result<DispatchOutcome, OverlayError> {
    let mut hint = 0usize;
    match invoke_protocol_message(buffer, handler, &mut hint) {
        Ok(0) => Ok(DispatchOutcome::Incomplete { hint }),
        Ok(consumed) => Ok(DispatchOutcome::Consumed {
            consumed,
            deferred_ledger_data: handler.take_deferred_ledger_data(),
        }),
        Err(e) => {
            tracing::warn!(
                target: "overlay",
                peer_id = %handler.peer.id(),
                error = %e,
                "Bad data from peer"
            );
            // A frame that cannot be read leaves no way to find the next one.
            handler
                .peer
                .charge(FEE_MALFORMED_DATA.clone(), "malformed frame".to_owned());
            Err(session_error(e))
        }
    }
}

/// The read loop's state across reads.
#[derive(Debug, Default)]
struct ReadState {
    /// Bytes still to arrive of a frame handled from its header, dropped as
    /// they arrive (rippled `skipBytes_`).
    skip_bytes: usize,
    /// The size of the incomplete frame at the front of the buffer, if its
    /// header has been read, so the buffer grows to it and no further.
    frame_bytes: Option<usize>,
}

struct ConsumedFrames {
    /// The largest frame consumed from the buffer.
    largest_frame: usize,
    deferred_ledger_data: bool,
}

/// rippled `PeerImp::consumeFrames`: drop what is left of a frame handled
/// from its header, then dispatch every complete frame in the buffer.
fn consume_frames(
    buffer: &mut Vec<u8>,
    state: &mut ReadState,
    handler: &mut PeerSessionDispatch,
) -> Result<ConsumedFrames, OverlayError> {
    let skipped = state.skip_bytes.min(buffer.len());
    if skipped > 0 {
        buffer.drain(..skipped);
        state.skip_bytes -= skipped;
        handler.hooks.on_skipped_bytes(&handler.peer, skipped);
    }

    let mut result = ConsumedFrames {
        largest_frame: 0,
        deferred_ledger_data: false,
    };
    let mut offset = 0;
    state.frame_bytes = None;
    while offset < buffer.len() {
        match dispatch_available(&buffer[offset..], handler)? {
            DispatchOutcome::Incomplete { hint } => {
                if hint > 0 {
                    state.frame_bytes = Some(buffer.len() - offset + hint);
                }
                break;
            }
            DispatchOutcome::Consumed {
                consumed,
                deferred_ledger_data,
            } => {
                // A frame handled from its header is consumed whole, the
                // bytes yet to arrive included.
                let buffered = consumed.min(buffer.len() - offset);
                state.skip_bytes = consumed - buffered;
                offset += buffered;
                result.largest_frame = result.largest_frame.max(buffered);
                result.deferred_ledger_data |= deferred_ledger_data;
            }
        }
        // A charge may have disconnected the peer: no frame after it is
        // handled.
        if handler.peer.disconnect_requested() {
            break;
        }
    }
    buffer.drain(..offset);
    Ok(result)
}

/// rippled `PeerImp::onReadMessage`'s release test and `rebuildReadBuffer`:
/// once a large frame is consumed, or the capacity is well past what is
/// still readable, move the readable bytes into a fresh buffer so the
/// memory a large frame grew does not outlive it.
fn release_read_buffer(buffer: &mut Vec<u8>, largest_frame: usize) {
    debug_assert!(buffer.len() <= MAX_FRAME_BYTES);
    let excess_capacity =
        buffer.capacity() > READ_BUFFER_HIGH_WATER.max(READ_BUFFER_SLACK_FACTOR * buffer.len());
    let drained_large_frame = largest_frame > READ_BUFFER_HIGH_WATER;
    if excess_capacity || drained_large_frame {
        let mut rebuilt = Vec::with_capacity(buffer.len());
        rebuilt.extend_from_slice(buffer);
        *buffer = rebuilt;
    }
}

#[cfg(test)]
async fn wait_for_deferred_ledger_data(
    peer: &Arc<PeerImp>,
    hooks: &dyn PeerSessionHooks,
    stop_requested: &mut watch::Receiver<bool>,
    session_stop: &mut watch::Receiver<bool>,
) {
    while hooks.retry_deferred_ledger_data(peer) {
        tokio::select! {
            biased;
            changed = stop_requested.changed() => {
                let _ = changed;
                return;
            }
            changed = session_stop.changed() => {
                let _ = changed;
                return;
            }
            _ = tokio::time::sleep(DEFERRED_LEDGER_DATA_RETRY_INTERVAL) => {}
        }
    }
}

/// One read of at most `READ_BUFFER_BYTES` (rippled `kReadBufferBytes`).
/// The buffer grows to the incomplete frame's declared size and no further,
/// so a frame's bytes never take more than twice their size.
async fn read_message<R>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
    frame_bytes: Option<usize>,
) -> Result<ReadOutcome, OverlayError>
where
    R: AsyncRead + Unpin,
{
    let mut chunk = [0u8; READ_BUFFER_BYTES];
    let read = reader.read(&mut chunk).await.map_err(OverlayError::Io)?;
    if read == 0 {
        return Ok(ReadOutcome::EndOfStream);
    }
    tracing::trace!(target: "overlay", bytes = read, "Raw bytes received");
    let needed = buffer.len().saturating_add(read);
    if needed > SESSION_RAW_BUFFER_CAPACITY {
        return Err(OverlayError::InvalidRequest(
            "session raw frame buffer exceeded its bounded capacity".to_owned(),
        ));
    }
    if needed > buffer.capacity() {
        let doubled = buffer.capacity().saturating_mul(2).max(needed);
        let target = frame_bytes.map_or(doubled, |frame| doubled.min(frame.max(needed)));
        buffer.reserve_exact(target - buffer.len());
    }
    buffer.extend_from_slice(&chunk[..read]);
    Ok(ReadOutcome::Progress(read))
}

async fn write_message<W>(
    writer: &mut W,
    message: &Message,
    compression_enabled: bool,
) -> Result<usize, OverlayError>
where
    W: AsyncWrite + Unpin,
{
    let bytes = if compression_enabled {
        message.get_buffer(Compressed::On)
    } else {
        message.get_buffer(Compressed::Off)
    };
    tracing::debug!(
        target: "overlay",
        msg_type = ?message.protocol().message_type,
        size_bytes = bytes.len(),
        "Message sent"
    );
    writer.write_all(bytes).await.map_err(OverlayError::Io)?;
    writer.flush().await.map_err(OverlayError::Io)?;
    Ok(bytes.len())
}

async fn write_message_with_deadline<W>(
    writer: &mut W,
    message: &Message,
    compression_enabled: bool,
) -> Result<usize, OverlayError>
where
    W: AsyncWrite + Unpin,
{
    timeout(
        WRITE_DEADLINE,
        write_message(writer, message, compression_enabled),
    )
    .await
    .map_err(|_| OverlayError::InvalidRequest("session write deadline exceeded".to_owned()))?
}

async fn read_message_with_deadline<R>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
    frame_bytes: Option<usize>,
) -> Result<ReadOutcome, OverlayError>
where
    R: AsyncRead + Unpin,
{
    timeout(
        READ_ACTIVITY_DEADLINE,
        read_message(reader, buffer, frame_bytes),
    )
    .await
    .map_err(|_| {
        OverlayError::InvalidRequest("session read activity deadline exceeded".to_owned())
    })?
}

fn session_error(error: ProtocolMessageError) -> OverlayError {
    OverlayError::InvalidRequest(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        NoopPeerSessionHooks, PeerSessionHooks, PeerSessionStarter, wait_for_deferred_ledger_data,
    };
    use protocol::{KeyType, SecretKey, derive_public_key};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::sync::watch;
    use tokio::time::{Duration, timeout};

    use crate::Compressed;
    use crate::inbound::{
        LedgerDataIngressDisposition, OverlayInboundHandler, QueuedOverlayInboundHandler,
    };
    use crate::message::{
        Message, ProtocolMessage, ProtocolMessageType, ProtocolPayload, TmLedgerData, TmPing,
        TmTransaction, decode_protocol_message,
    };
    use crate::peer::{Peer, PeerId};
    use crate::peer_imp::PeerImp;

    fn public_key(seed: u8) -> protocol::PublicKey {
        let secret = SecretKey::from_bytes([seed; 32]);
        derive_public_key(KeyType::Secp256k1, &secret).expect("public key")
    }

    fn peer(id: u32) -> Arc<PeerImp> {
        PeerImp::new(
            id,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5000 + id as u16),
            public_key(id as u8 + 10),
            format!("peer-{id}"),
        )
    }

    #[derive(Default)]
    struct RecordingHooks {
        messages: Mutex<Vec<u16>>,
        closed: AtomicBool,
        unknown_received: AtomicUsize,
        skipped: AtomicUsize,
        rejected: Mutex<
            Vec<(
                crate::message::RejectedSize,
                crate::message::MessageRejection,
            )>,
        >,
    }

    impl PeerSessionHooks for RecordingHooks {
        fn on_message(&self, _peer: &Arc<PeerImp>, message: &ProtocolMessage) {
            self.messages
                .lock()
                .expect("messages lock")
                .push(message.message_type as u16);
        }

        fn on_message_unknown(&self, _peer: &Arc<PeerImp>, message_type: u16, received: usize) {
            self.messages
                .lock()
                .expect("messages lock")
                .push(message_type);
            self.unknown_received.fetch_add(received, Ordering::SeqCst);
        }

        fn on_message_rejected(
            &self,
            _peer: &Arc<PeerImp>,
            _message_type: u16,
            size: crate::message::RejectedSize,
            reason: crate::message::MessageRejection,
        ) {
            self.rejected
                .lock()
                .expect("rejected lock")
                .push((size, reason));
        }

        fn on_skipped_bytes(&self, _peer: &Arc<PeerImp>, bytes: usize) {
            self.skipped.fetch_add(bytes, Ordering::SeqCst);
        }

        fn on_session_closed(&self, _peer: &Arc<PeerImp>) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    struct RetryThenAdmitHooks {
        attempts: AtomicUsize,
    }

    impl PeerSessionHooks for RetryThenAdmitHooks {
        fn retry_deferred_ledger_data(&self, _peer: &Arc<PeerImp>) -> bool {
            self.attempts.fetch_add(1, Ordering::AcqRel) == 0
        }
    }

    #[tokio::test]
    async fn wait_for_deferred_ledger_data_retries_until_admission_without_frame_loss() {
        let peer = peer(70);
        let hooks = RetryThenAdmitHooks {
            attempts: AtomicUsize::new(0),
        };
        let (_stop_tx, mut stop_requested) = watch::channel(false);
        let (_session_stop_tx, mut session_stop) = watch::channel(false);

        wait_for_deferred_ledger_data(&peer, &hooks, &mut stop_requested, &mut session_stop).await;

        assert_eq!(
            hooks.attempts.load(Ordering::Acquire),
            2,
            "the retained frame is retried once and then released only by admission"
        );
    }

    struct DeferredLedgerControlHooks {
        messages: Mutex<Vec<u16>>,
    }

    impl PeerSessionHooks for DeferredLedgerControlHooks {
        fn on_message(&self, _peer: &Arc<PeerImp>, message: &ProtocolMessage) {
            self.messages
                .lock()
                .expect("messages lock")
                .push(message.message_type as u16);
        }

        fn on_message_end(
            &self,
            _peer: &Arc<PeerImp>,
            _header: &crate::message::MessageHeader,
            message: &ProtocolMessage,
        ) -> bool {
            matches!(message.payload, ProtocolPayload::LedgerData(_))
        }

        fn retry_deferred_ledger_data(&self, _peer: &Arc<PeerImp>) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn peer_session_dispatches_control_frames_while_ledger_data_is_deferred() {
        let peer = peer(72);
        let (local, mut remote) = duplex(4096);
        let (stop_requested, stop_rx) = watch::channel(false);
        let hooks = Arc::new(DeferredLedgerControlHooks {
            messages: Mutex::new(Vec::new()),
        });
        let session = PeerSessionStarter::new(Box::new(local), stop_rx);
        let handle = session.start(
            Arc::clone(&peer),
            Arc::clone(&hooks) as Arc<dyn PeerSessionHooks>,
            Arc::new(move |_peer_id: PeerId| {}),
        );

        let deferred = Message::new(
            ProtocolMessage::new(ProtocolPayload::LedgerData(TmLedgerData::default())),
            None,
        );
        let ping = Message::new(
            ProtocolMessage::new(ProtocolPayload::Ping(TmPing {
                r#type: 0,
                seq: Some(9),
                ping_time: None,
                net_time: None,
            })),
            None,
        );
        remote
            .write_all(deferred.get_buffer(Compressed::Off))
            .await
            .expect("write deferred ledger data");
        remote
            .write_all(ping.get_buffer(Compressed::Off))
            .await
            .expect("write ping behind deferred ledger data");
        remote.flush().await.expect("flush frames");

        timeout(Duration::from_secs(1), async {
            loop {
                if hooks
                    .messages
                    .lock()
                    .expect("messages lock")
                    .contains(&(ProtocolMessageType::MtPing as u16))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("PING dispatch is not blocked by deferred ledger data");

        let _ = stop_requested.send(true);
        handle.await.expect("session join").expect("session");
    }

    struct StopReleaseHooks {
        handler: Arc<QueuedOverlayInboundHandler>,
    }

    impl PeerSessionHooks for StopReleaseHooks {
        fn on_session_closed(&self, peer: &Arc<PeerImp>) {
            self.handler.discard_deferred_ledger_data(peer.id());
        }
    }

    #[tokio::test]
    async fn peer_session_stop_releases_transport_owned_deferred_frame() {
        let peer = peer(71);
        let handler = Arc::new(QueuedOverlayInboundHandler::default());
        handler.set_ledger_data_router(Box::new(|_, _| LedgerDataIngressDisposition::Deferred));
        assert_eq!(
            handler.on_ledger_data(&peer, TmLedgerData::default()),
            LedgerDataIngressDisposition::Deferred
        );

        let (local, _remote) = duplex(4096);
        let (_stop_requested, stop_rx) = watch::channel(false);
        let session = PeerSessionStarter::new(Box::new(local), stop_rx);
        let handle = session.start(
            Arc::clone(&peer),
            Arc::new(StopReleaseHooks {
                handler: Arc::clone(&handler),
            }),
            Arc::new(move |_peer_id: PeerId| {}),
        );
        tokio::task::yield_now().await;
        peer.detach_session();
        timeout(Duration::from_secs(1), handle)
            .await
            .expect("session stop")
            .expect("session join")
            .expect("session result");

        assert!(
            !handler.retry_deferred_ledger_data(peer.id()),
            "session close is terminal release for the transport-owned frame"
        );
    }

    #[tokio::test]
    async fn peer_session_forwards_queued_messages_and_dispatches_incoming_frames() {
        let peer = peer(1);
        let pending = Message::new(
            ProtocolMessage::new(ProtocolPayload::Ping(TmPing {
                r#type: 0,
                seq: Some(7),
                ping_time: None,
                net_time: None,
            })),
            None,
        );
        peer.send(pending.clone());

        let (local, mut remote) = duplex(4096);
        let (stop_requested, stop_rx) = watch::channel(false);
        let hooks = Arc::new(RecordingHooks::default());
        let session = PeerSessionStarter::new(Box::new(local), stop_rx);
        let handle = session.start(
            Arc::clone(&peer),
            hooks.clone(),
            Arc::new(move |_peer_id: PeerId| {}),
        );

        let mut outbound = vec![0u8; pending.get_buffer_size()];
        remote
            .read_exact(&mut outbound)
            .await
            .expect("read outbound");
        let decoded = decode_protocol_message(&outbound, false).expect("decode outbound");
        assert!(matches!(
            decoded.message,
            Some(ProtocolMessage {
                payload: ProtocolPayload::Ping(_),
                ..
            })
        ));
        assert!(peer.queued_messages().is_empty());
        assert_eq!(peer.send_queue_size(), 0);

        let live = Message::new(
            ProtocolMessage::new(ProtocolPayload::Ping(TmPing {
                r#type: 0,
                seq: Some(8),
                ping_time: None,
                net_time: None,
            })),
            None,
        );
        peer.send(live.clone());
        let mut live_bytes = vec![0u8; live.get_buffer_size()];
        remote.read_exact(&mut live_bytes).await.expect("read live");
        let live_decoded = decode_protocol_message(&live_bytes, false).expect("decode live");
        assert!(matches!(
            live_decoded.message,
            Some(ProtocolMessage {
                payload: ProtocolPayload::Ping(_),
                ..
            })
        ));

        let incoming = Message::new(
            ProtocolMessage::new(ProtocolPayload::Transaction(TmTransaction {
                raw_transaction: vec![1, 2, 3, 4],
                status: 1,
                receive_timestamp: None,
                deferred: None,
            })),
            None,
        );
        remote
            .write_all(incoming.get_buffer(Compressed::Off))
            .await
            .expect("write incoming");
        remote.flush().await.expect("flush incoming");

        timeout(Duration::from_secs(1), async {
            loop {
                if hooks
                    .messages
                    .lock()
                    .expect("messages lock")
                    .contains(&(ProtocolMessageType::MtTransaction as u16))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("incoming dispatch");

        let _ = stop_requested.send(true);
        handle.await.expect("session join").expect("session");
        assert!(hooks.closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn peer_session_queue_depth_includes_a_message_until_its_write_completes() {
        let peer = peer(2);
        let (local, mut remote) = duplex(1);
        let (stop_requested, stop_rx) = watch::channel(false);
        let session = PeerSessionStarter::new(Box::new(local), stop_rx);
        let handle = session.start(
            Arc::clone(&peer),
            Arc::new(NoopPeerSessionHooks),
            Arc::new(move |_peer_id: PeerId| {}),
        );
        let message = Message::new(
            ProtocolMessage::new(ProtocolPayload::Transaction(TmTransaction {
                raw_transaction: vec![0x55; 1024],
                status: 1,
                receive_timestamp: None,
                deferred: None,
            })),
            None,
        );
        let wire_len = message.get_buffer_size();
        peer.send(message);

        // Reading one byte proves the writer started. The tiny duplex still
        // blocks write_all for the remaining frame, so depth must remain one.
        let mut first_byte = [0; 1];
        timeout(Duration::from_secs(1), remote.read_exact(&mut first_byte))
            .await
            .expect("writer starts blocked socket write")
            .expect("first blocked-write byte");
        assert_eq!(peer.send_queue_size(), 1);

        let mut remaining_wire = vec![0; wire_len - first_byte.len()];
        remote
            .read_exact(&mut remaining_wire)
            .await
            .expect("drain blocked write");
        timeout(Duration::from_secs(1), async {
            loop {
                if peer.send_queue_size() == 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("queue depth falls after write completion");

        let _ = stop_requested.send(true);
        handle.await.expect("session join").expect("session");
    }

    #[tokio::test]
    async fn peer_session_stops_when_peer_is_detached() {
        let peer = peer(3);
        let (local, _remote) = duplex(4096);
        let (_stop_requested, stop_rx) = watch::channel(false);
        let hooks = Arc::new(RecordingHooks::default());
        let session = PeerSessionStarter::new(Box::new(local), stop_rx);
        let handle = session.start(
            Arc::clone(&peer),
            hooks.clone(),
            Arc::new(move |_peer_id: PeerId| {}),
        );

        peer.detach_session();
        let result = timeout(Duration::from_secs(1), handle)
            .await
            .expect("session task must stop")
            .expect("session join should succeed");
        assert!(result.is_ok());
        assert!(hooks.closed.load(Ordering::SeqCst));

        let probe = Message::new(
            ProtocolMessage::new(ProtocolPayload::Ping(TmPing {
                r#type: 0,
                seq: Some(9),
                ping_time: None,
                net_time: None,
            })),
            None,
        );
        peer.send(probe);
        assert_eq!(peer.queued_messages().len(), 1);
    }

    #[tokio::test]
    async fn peer_session_dispatches_initial_read_ahead_frame() {
        let peer = peer(4);
        let (local, _remote) = duplex(4096);
        let (_stop_requested, stop_rx) = watch::channel(false);
        let hooks = Arc::new(RecordingHooks::default());
        let initial = Message::new(
            ProtocolMessage::new(ProtocolPayload::Transaction(TmTransaction {
                raw_transaction: vec![4, 5, 6],
                status: 1,
                receive_timestamp: None,
                deferred: None,
            })),
            None,
        )
        .get_buffer(Compressed::Off)
        .to_vec();
        let session =
            PeerSessionStarter::new(Box::new(local), stop_rx).with_initial_buffer(initial);
        let handle = session.start(
            Arc::clone(&peer),
            hooks.clone(),
            Arc::new(move |_peer_id: PeerId| {}),
        );

        timeout(Duration::from_secs(1), async {
            loop {
                if hooks
                    .messages
                    .lock()
                    .expect("messages lock")
                    .contains(&(ProtocolMessageType::MtTransaction as u16))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("initial frame dispatch");

        peer.detach_session();
        handle.await.expect("session join").expect("session");
    }

    #[test]
    fn noop_hooks_compile() {
        let hooks: Arc<dyn PeerSessionHooks> = Arc::new(NoopPeerSessionHooks);
        let peer = peer(2);
        hooks.on_session_closed(&peer);
    }

    // === rippled 3.5.0 read loop (1571eeb04c, a12eb8a9b6, 47c3541eb5, a6a82fecf1) ===

    fn unknown_frame_header(payload: u32) -> Vec<u8> {
        let mut frame = payload.to_be_bytes().to_vec();
        frame.extend(999u16.to_be_bytes());
        frame
    }

    fn ping_frame(seq: u32) -> Vec<u8> {
        Message::new(
            ProtocolMessage::new(ProtocolPayload::Ping(TmPing {
                r#type: 0,
                seq: Some(seq),
                ping_time: None,
                net_time: None,
            })),
            None,
        )
        .get_buffer(Compressed::Off)
        .to_vec()
    }

    #[test]
    fn a_frame_handled_from_its_header_is_skipped_as_it_arrives() {
        let hooks = Arc::new(RecordingHooks::default());
        let mut handler = super::PeerSessionDispatch::new(peer(40), hooks.clone());
        let mut state = super::ReadState::default();

        // A 1 MiB frame of an unknown type: only its header and 10 bytes
        // have arrived.
        let mut buffer = unknown_frame_header(1 << 20);
        buffer.extend([0u8; 10]);
        super::consume_frames(&mut buffer, &mut state, &mut handler).expect("consume");
        assert!(buffer.is_empty(), "nothing of the frame is kept");
        assert_eq!(state.skip_bytes, (1 << 20) - 10);
        assert_eq!(hooks.unknown_received.load(Ordering::SeqCst), 10);

        // The rest arrives with a ping behind it.
        buffer = vec![0u8; (1 << 20) - 10];
        buffer.extend(ping_frame(7));
        super::consume_frames(&mut buffer, &mut state, &mut handler).expect("consume");
        assert_eq!(state.skip_bytes, 0);
        assert_eq!(hooks.skipped.load(Ordering::SeqCst), (1 << 20) - 10);
        assert!(buffer.is_empty());
        assert_eq!(
            *hooks.messages.lock().expect("messages"),
            vec![999, ProtocolMessageType::MtPing as u16]
        );
    }

    #[test]
    fn an_oversized_frame_is_rejected_before_it_is_buffered() {
        let hooks = Arc::new(RecordingHooks::default());
        let mut handler = super::PeerSessionDispatch::new(peer(41), hooks.clone());
        let mut state = super::ReadState::default();

        // A TMValidation declared at 8 MiB, over its 64 KiB limit.
        let mut buffer = (8u32 << 20).to_be_bytes().to_vec();
        buffer.extend((ProtocolMessageType::MtValidation as u16).to_be_bytes());
        buffer.extend([0u8; 100]);
        super::consume_frames(&mut buffer, &mut state, &mut handler).expect("consume");
        assert!(buffer.is_empty());
        assert_eq!(state.skip_bytes, (8 << 20) - 100);
        let rejected = hooks.rejected.lock().expect("rejected").clone();
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].0.received, 100);
        assert_eq!(rejected[0].1, crate::message::MessageRejection::Oversized);
    }

    #[test]
    fn an_incomplete_frame_reports_its_size_so_the_buffer_grows_to_it() {
        let hooks = Arc::new(RecordingHooks::default());
        let mut handler = super::PeerSessionDispatch::new(peer(42), hooks);
        let mut state = super::ReadState::default();
        let frame = ping_frame(1);
        let mut buffer = frame[..frame.len() - 1].to_vec();
        super::consume_frames(&mut buffer, &mut state, &mut handler).expect("consume");
        assert_eq!(state.frame_bytes, Some(frame.len()));
        assert_eq!(buffer.len(), frame.len() - 1);
    }

    #[test]
    fn the_read_buffer_is_rebuilt_after_a_large_frame() {
        // A drained 1 MiB frame leaves a buffer that held it.
        let mut buffer = Vec::with_capacity(1 << 20);
        buffer.extend([1u8; 3]);
        super::release_read_buffer(&mut buffer, 1 << 20);
        assert_eq!(buffer, vec![1u8; 3]);
        assert!(buffer.capacity() < super::READ_BUFFER_HIGH_WATER);

        // Excess capacity alone also releases it.
        let mut buffer = Vec::with_capacity(1 << 20);
        buffer.extend([2u8; 1000]);
        super::release_read_buffer(&mut buffer, 0);
        assert!(buffer.capacity() < super::READ_BUFFER_HIGH_WATER);

        // Ordinary traffic keeps its one block.
        let mut buffer = Vec::with_capacity(super::READ_BUFFER_BYTES);
        buffer.extend([3u8; 100]);
        super::release_read_buffer(&mut buffer, 200);
        assert_eq!(buffer.capacity(), super::READ_BUFFER_BYTES);

        // A frame still arriving is not released mid-delivery.
        let mut buffer = Vec::with_capacity(4 << 20);
        buffer.resize(3 << 20, 0);
        super::release_read_buffer(&mut buffer, 0);
        assert_eq!(buffer.capacity(), 4 << 20);
    }

    #[tokio::test]
    async fn a_malformed_frame_is_charged_and_ends_the_session() {
        let peer = peer(43);
        let (local, mut remote) = duplex(1024);
        let (_stop_requested, stop_rx) = watch::channel(false);
        let session = PeerSessionStarter::new(Box::new(local), stop_rx);
        let handle = session.start(
            Arc::clone(&peer),
            Arc::new(NoopPeerSessionHooks),
            Arc::new(move |_peer_id: PeerId| {}),
        );
        // A first byte that is neither header form.
        remote
            .write_all(&[0x40, 0, 0, 0, 0, 0])
            .await
            .expect("write");
        let result = timeout(Duration::from_secs(1), handle)
            .await
            .expect("session ends")
            .expect("join");
        assert!(result.is_err());
        let charges = peer.charges();
        assert!(
            charges
                .iter()
                .any(|(fee, context)| fee.cost() == 2_000 && context == "malformed frame"),
            "{charges:?}"
        );
    }
}

/// rippled `PeerImp::onReadMessage` / `onWriteMessage` feed every socket
/// read and completed write into `metrics_`, which `peers` reports.
#[cfg(test)]
mod traffic_metrics_tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use protocol::{JsonValue, KeyType, SecretKey, derive_public_key};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::sync::watch;
    use tokio::time::{Duration, timeout};

    use super::{NoopPeerSessionHooks, PeerSessionStarter};
    use crate::Compressed;
    use crate::message::{Message, ProtocolMessage, ProtocolPayload, TmPing};
    use crate::peer::{Peer, PeerId};
    use crate::peer_imp::PeerImp;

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

    fn totals(peer: &PeerImp) -> (String, String) {
        let JsonValue::Object(json) = peer.json() else {
            panic!("peer json object");
        };
        let Some(JsonValue::Object(metrics)) = json.get("metrics") else {
            panic!("metrics object");
        };
        let field = |name: &str| match metrics.get(name) {
            Some(JsonValue::String(value)) => value.clone(),
            other => panic!("{name} must be a string, got {other:?}"),
        };
        (field("total_bytes_recv"), field("total_bytes_sent"))
    }

    #[tokio::test]
    async fn session_reads_and_writes_are_counted_in_peer_metrics() {
        let secret = SecretKey::from_bytes([0x61; 32]);
        let public = derive_public_key(KeyType::Secp256k1, &secret).expect("public key");
        let address: SocketAddr = "127.0.0.1:5061".parse().expect("endpoint");
        let peer = PeerImp::new(61, address, public, "metrics-peer");
        let pending = ping(1);
        peer.send(pending.clone());

        // Bytes left over from the handshake read are not socket reads of
        // the protocol session (rippled calls `onReadMessage(ec, 0)`).
        let leftover = ping(2);
        let (local, mut remote) = duplex(1 << 16);
        let (stop_requested, stop_rx) = watch::channel(false);
        let handle = PeerSessionStarter::new(Box::new(local), stop_rx)
            .with_initial_buffer(leftover.get_buffer(Compressed::Off).to_vec())
            .start(
                Arc::clone(&peer),
                Arc::new(NoopPeerSessionHooks),
                Arc::new(move |_peer_id: PeerId| {}),
            );

        let mut outbound = vec![0u8; pending.get_buffer_size()];
        remote.read_exact(&mut outbound).await.expect("pending");
        let live = ping(3);
        peer.send(live.clone());
        let mut live_bytes = vec![0u8; live.get_buffer_size()];
        remote.read_exact(&mut live_bytes).await.expect("live");

        let incoming = ping(4);
        let incoming_bytes = incoming.get_buffer(Compressed::Off).to_vec();
        remote.write_all(&incoming_bytes).await.expect("incoming");
        remote.flush().await.expect("flush");

        let expected = (
            incoming_bytes.len().to_string(),
            (pending.get_buffer_size() + live.get_buffer_size()).to_string(),
        );
        timeout(Duration::from_secs(2), async {
            while totals(&peer) != expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("metrics {:?}, expected {expected:?}", totals(&peer)));

        let _ = stop_requested.send(true);
        handle.await.expect("session join").expect("session");
    }
}
