//! Overlay tuning constants mirrored from `detail/Tuning.h`.

use std::time::Duration;

/// `PeerImp.cpp` schedules each active peer's timer at this cadence.
pub const PEER_TIMER_INTERVAL: Duration = Duration::from_secs(60);
/// Outbound peers may not remain in the Not Useful diverged state indefinitely.
pub const MAX_DIVERGED_TIME: Duration = Duration::from_secs(300);
/// Outbound peers that never establish useful tracking are eventually dropped.
pub const MAX_UNKNOWN_TIME: Duration = Duration::from_secs(600);
/// A write must not permanently pin a session task. This is one peer timer interval.
pub const WRITE_DEADLINE: Duration = PEER_TIMER_INTERVAL;
/// Reads permit a full ping request/response interval before considering the session idle.
pub const READ_ACTIVITY_DEADLINE: Duration = Duration::from_secs(120);

pub const CONVERGED_LEDGER_LIMIT: usize = 24;
pub const DIVERGED_LEDGER_LIMIT: usize = 128;
pub const SOFT_MAX_REPLY_NODES: usize = 8192;
pub const HARD_MAX_REPLY_NODES: usize = 12288;
pub const SENDQ_INTERVALS: usize = 4;
pub const DROP_SEND_QUEUE: usize = 192;
pub const TARGET_SEND_QUEUE: usize = 128;
pub const SEND_QUEUE_LOG_FREQ: usize = 64;
pub const CHECK_IDLE_PEERS: usize = 4;
pub const MAX_QUERY_DEPTH: usize = 3;
pub const READ_BUFFER_BYTES: usize = 16_384;

/// rippled `tuning::kDropSendQueueBytes`: how many bytes on a send queue
/// before serving is refused and the queue counts as large. Send queue bytes
/// count each message's uncompressed size, whether or not it is sent
/// compressed.
pub const DROP_SEND_QUEUE_BYTES: usize = 32 * 1024 * 1024;
/// rippled `tuning::kMaxSendQueueBytes`: how many bytes a send queue may hold
/// before the peer is disconnected.
pub const MAX_SEND_QUEUE_BYTES: usize = 128 * 1024 * 1024;

/// rippled `tuning::kMaxFrameBytes`: the largest frame the protocol admits,
/// the maximum declared payload plus the longer header.
pub const MAX_FRAME_BYTES: usize =
    crate::message::MAXIMUM_MESSAGE_SIZE + crate::compression::HEADER_BYTES_COMPRESSED;

// Room for one largest message past the serving limit, so relayed messages,
// queued only below it, never take a queue to the limit at which the peer is
// failed.
const _: () = assert!(DROP_SEND_QUEUE_BYTES + MAX_FRAME_BYTES <= MAX_SEND_QUEUE_BYTES);

/// rippled `tuning::kMaxReadBufferBytes`: the ceiling on the read buffer,
/// which holds one incomplete frame until the rest arrives, plus one read.
pub const MAX_READ_BUFFER_BYTES: usize = MAX_FRAME_BYTES + READ_BUFFER_BYTES;

/// rippled `tuning::kReadBufferHighWater`: the capacity above which the read
/// loop may release the buffer, and the consumed-frame size above which it
/// does.
pub const READ_BUFFER_HIGH_WATER: usize = 4 * READ_BUFFER_BYTES;

/// rippled `tuning::kReadBufferSlackFactor`: the multiple of the readable size
/// above which the read loop treats the capacity as excess.
pub const READ_BUFFER_SLACK_FACTOR: usize = 4;

// The most the read loop can hold over is one byte short of the largest frame
// a header can declare, since a frame that long would be complete and
// consumed.
const _: () = assert!(
    MAX_READ_BUFFER_BYTES
        >= (crate::compression::MAX_PAYLOAD_BYTES as usize
            + crate::compression::HEADER_BYTES_COMPRESSED
            - 1)
            + READ_BUFFER_BYTES
);

// Differential Pricing Constants (protects against node-store seek attacks)
pub const FREE_OBJECTS_PER_REQUEST: usize = 16;
pub const COST_PER_LOOKUP_MISS: usize = 8;
