//! Bounded inbound manifest intake (rippled 3.5.0 `OverlayImpl::enqueueManifests`
//! and `processManifestQueue`, 1d952bdc29).
//!
//! Manifest messages received from peers are queued here and drained by a
//! single `JtManifest` job, so manifest processing is serialized and cannot
//! fan out across the worker pool. The queue is bounded by a message count
//! and a byte budget; a message that arrives when either is reached is
//! dropped without a charge. Each peer may have at most
//! [`MAX_MANIFEST_QUEUED_PER_PEER`] messages waiting; one more is refused and
//! the sender is charged `kFeeHeavyBurdenPeer`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::message::TmManifests;
use crate::message::wire::TmManifest;
use crate::peer::PeerId;

/// `tuning::kMaxManifestQueue`: messages held in the intake queue.
pub const MAX_MANIFEST_QUEUE: usize = 10_000;
/// `tuning::kMaxManifestQueueBytes`: the byte budget, summed over the
/// in-memory size of the queued messages.
pub const MAX_MANIFEST_QUEUE_BYTES: usize = 1 << 30;
/// `tuning::kMaxManifestQueuedPerPeer`: messages one peer may have waiting.
pub const MAX_MANIFEST_QUEUED_PER_PEER: usize = 100;
/// `tuning::kManifestOverflowLogInterval`: warn once per this many drops.
pub const MANIFEST_OVERFLOW_LOG_INTERVAL: u64 = 1_000;
/// `tuning::kManifestDrainBatch`: messages one drain pass processes before
/// handing its worker back.
pub const MANIFEST_DRAIN_BATCH: usize = 1_024;
/// `tuning::kManifestDrainMaxElapsed`: wall-clock ceiling on a drain pass.
pub const MANIFEST_DRAIN_MAX_ELAPSED: Duration = Duration::from_millis(500);
/// `tuning::kManifestSlowProcessWarn`: warn when one message takes longer.
pub const MANIFEST_SLOW_PROCESS_WARN: Duration = Duration::from_millis(500);

/// The in-memory size of a `TMManifests` message, as protobuf's
/// `SpaceUsedLong` estimates it: the message object, the repeated field's
/// allocation and each entry with its string's allocation. This tracks
/// retained heap rather than the smaller serialized size, so a flood of tiny
/// entries cannot stay under the budget while pinning far more memory.
pub fn manifests_space_used(message: &TmManifests) -> usize {
    message.list.iter().fold(
        std::mem::size_of::<TmManifests>().saturating_add(
            message
                .list
                .capacity()
                .saturating_mul(std::mem::size_of::<TmManifest>()),
        ),
        |total, entry| total.saturating_add(entry.stobject.capacity()),
    )
}

/// The counters `print` reports in its `peers` section.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ManifestIntakeMetrics {
    pub queue_peak_size: usize,
    pub overflow_drops: u64,
    pub dead_peer_drops: u64,
    pub per_peer_cap_hits: u64,
}

/// What happened to a message offered to the intake queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestEnqueue {
    /// Queued. `start_job` is true when the caller must post the drain job.
    Queued { start_job: bool },
    /// Refused: the sender already has the per-peer maximum waiting. The
    /// caller charges it `kFeeHeavyBurdenPeer`.
    PerPeerCapExceeded,
    /// Dropped at the count or byte bound. Not charged.
    Overflow,
}

#[derive(Debug)]
struct QueuedManifest {
    message: TmManifests,
    from: PeerId,
    bytes: usize,
}

#[derive(Debug, Default)]
struct IntakeState {
    queue: VecDeque<QueuedManifest>,
    bytes: usize,
    by_peer: HashMap<PeerId, usize>,
    /// True while a drain job is pending or running.
    job_running: bool,
    /// False until the application installs its drain-job starter. Messages
    /// queue meanwhile and are drained once it is installed.
    starter_installed: bool,
    high_water: usize,
    overflow_count: u64,
    dead_peer_drops: u64,
    per_peer_cap_hits: u64,
}

type DrainStarter = Arc<dyn Fn() -> bool + Send + Sync>;

/// The bounded queue plus the single-job gate.
#[derive(Default)]
pub struct ManifestIntakeQueue {
    state: Mutex<IntakeState>,
    starter: Mutex<Option<DrainStarter>>,
}

impl std::fmt::Debug for ManifestIntakeQueue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ManifestIntakeQueue")
            .field("metrics", &self.metrics())
            .finish_non_exhaustive()
    }
}

impl ManifestIntakeQueue {
    /// Offer a message. Checks the per-peer quota first, then the count and
    /// byte bounds. `bytes` is [`manifests_space_used`], computed by the
    /// caller outside the queue lock.
    pub fn enqueue(&self, message: TmManifests, from: PeerId, bytes: usize) -> ManifestEnqueue {
        let mut overflow_log = None;
        let outcome = {
            let mut state = self.state.lock().expect("manifest intake lock");
            if state
                .by_peer
                .get(&from)
                .is_some_and(|queued| *queued >= MAX_MANIFEST_QUEUED_PER_PEER)
            {
                state.per_peer_cap_hits += 1;
                ManifestEnqueue::PerPeerCapExceeded
            } else if state.queue.len() >= MAX_MANIFEST_QUEUE
                || state.bytes.saturating_add(bytes) > MAX_MANIFEST_QUEUE_BYTES
            {
                state.overflow_count += 1;
                if state.overflow_count % MANIFEST_OVERFLOW_LOG_INTERVAL == 1 {
                    overflow_log = Some((state.overflow_count, state.queue.len(), state.bytes));
                }
                ManifestEnqueue::Overflow
            } else {
                state.queue.push_back(QueuedManifest {
                    message,
                    from,
                    bytes,
                });
                state.bytes += bytes;
                *state.by_peer.entry(from).or_default() += 1;
                state.high_water = state.high_water.max(state.queue.len());
                let start_job = state.starter_installed && !state.job_running;
                if start_job {
                    state.job_running = true;
                }
                ManifestEnqueue::Queued { start_job }
            }
        };
        // Logged after the lock is released: the overflow path fires during a
        // flood, the contention this queue exists to relieve.
        if let Some((dropped, queued, queued_bytes)) = overflow_log {
            tracing::warn!(target: "overlay",
                "Manifests: intake queue full ({queued} message(s), {queued_bytes} byte(s)); dropped {dropped} message(s), this one {bytes} byte(s)");
        }
        if outcome == (ManifestEnqueue::Queued { start_job: true }) {
            self.arm();
        }
        outcome
    }

    /// Install the function that posts the drain job. It returns false when
    /// the job queue refused the job. Anything queued before it was installed
    /// is drained now.
    pub fn set_drain_starter(&self, starter: Box<dyn Fn() -> bool + Send + Sync>) {
        *self.starter.lock().expect("manifest intake starter lock") = Some(Arc::from(starter));
        let start = {
            let mut state = self.state.lock().expect("manifest intake lock");
            state.starter_installed = true;
            let start = !state.queue.is_empty() && !state.job_running;
            if start {
                state.job_running = true;
            }
            start
        };
        if start {
            self.arm();
        }
    }

    /// Post the drain job, keeping `job_running` true iff a job is pending or
    /// running. A refused job clears the gate so intake cannot wedge.
    pub fn arm(&self) {
        let starter = self
            .starter
            .lock()
            .expect("manifest intake starter lock")
            .clone();
        if !starter.is_some_and(|starter| starter()) {
            tracing::debug!(target: "overlay", "Manifests: drain job rejected");
            self.state.lock().expect("manifest intake lock").job_running = false;
        }
    }

    /// Forget a disconnected peer's per-peer count. Its queued messages are
    /// skipped at drain time.
    pub fn on_peer_deactivate(&self, peer: PeerId) {
        self.state
            .lock()
            .expect("manifest intake lock")
            .by_peer
            .remove(&peer);
    }

    pub fn metrics(&self) -> ManifestIntakeMetrics {
        let state = self.state.lock().expect("manifest intake lock");
        ManifestIntakeMetrics {
            queue_peak_size: state.high_water,
            overflow_drops: state.overflow_count,
            dead_peer_drops: state.dead_peer_drops,
            per_peer_cap_hits: state.per_peer_cap_hits,
        }
    }

    /// Remove every queued message without processing it, oldest first.
    /// The per-peer counts and byte total are reset with it.
    pub fn take_all(&self) -> Vec<(PeerId, TmManifests)> {
        let mut state = self.state.lock().expect("manifest intake lock");
        state.bytes = 0;
        state.by_peer.clear();
        state
            .queue
            .drain(..)
            .map(|item| (item.from, item.message))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.state.lock().expect("manifest intake lock").queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// One drain pass (rippled `processManifestQueue`). Processes at most
    /// [`MANIFEST_DRAIN_BATCH`] messages or [`MANIFEST_DRAIN_MAX_ELAPSED`] of
    /// wall-clock, whichever comes first, counting messages skipped because
    /// their peer disconnected. Returns true when work remains and the caller
    /// must post a follow-up job (the gate stays set across the hand-off).
    ///
    /// `peer_alive` decides whether the sender is still connected; `process`
    /// handles one message. A panic in `process` is caught and logged so it
    /// cannot wedge the gate.
    pub fn drain_pass(
        &self,
        is_stopping: &dyn Fn() -> bool,
        peer_alive: &dyn Fn(PeerId) -> bool,
        process: &mut dyn FnMut(PeerId, TmManifests),
    ) -> bool {
        // Clears the gate if anything below unwinds.
        struct ClearGate<'a>(&'a ManifestIntakeQueue, bool);
        impl Drop for ClearGate<'_> {
            fn drop(&mut self) {
                if self.1 {
                    self.0
                        .state
                        .lock()
                        .map(|mut state| state.job_running = false)
                        .ok();
                }
            }
        }
        let mut guard = ClearGate(self, true);

        let start = Instant::now();
        let mut processed = 0usize;
        let mut drained = 0usize;
        let mut manifests = 0usize;
        let mut dead_peer_drops = 0u64;
        let mut max_depth = 0usize;
        let mut rearm = false;

        loop {
            if is_stopping() {
                break;
            }
            if processed == MANIFEST_DRAIN_BATCH || start.elapsed() >= MANIFEST_DRAIN_MAX_ELAPSED {
                let state = self.state.lock().expect("manifest intake lock");
                rearm = !state.queue.is_empty();
                break;
            }
            let item = {
                let mut state = self.state.lock().expect("manifest intake lock");
                max_depth = max_depth.max(state.queue.len());
                let Some(item) = state.queue.pop_front() else {
                    break;
                };
                state.bytes -= item.bytes;
                if let Some(queued) = state.by_peer.get_mut(&item.from) {
                    *queued = queued.saturating_sub(1);
                    if *queued == 0 {
                        state.by_peer.remove(&item.from);
                    }
                }
                item
            };
            processed += 1;

            if !peer_alive(item.from) {
                dead_peer_drops += 1;
                continue;
            }
            drained += 1;
            manifests += item.message.list.len();

            let process_start = Instant::now();
            let from = item.from;
            if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                process(from, item.message)
            })) {
                let message = payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                tracing::warn!(target: "overlay", "Manifests: processing exception: {message}");
            }
            let elapsed = process_start.elapsed();
            if elapsed >= MANIFEST_SLOW_PROCESS_WARN {
                tracing::warn!(target: "overlay",
                    "Manifests: slow processing {}ms for one message from peer {from}",
                    elapsed.as_millis());
            }
        }

        {
            let mut state = self.state.lock().expect("manifest intake lock");
            state.dead_peer_drops += dead_peer_drops;
            // The gate stays set across a re-arm hand-off.
            if !rearm {
                state.job_running = false;
            }
        }
        guard.1 = false;

        if drained != 0 || dead_peer_drops != 0 {
            tracing::debug!(target: "overlay",
                "Manifests: drained {drained} message(s), {manifests} manifest(s), {dead_peer_drops} dead-peer drop(s), max queue depth {max_depth}");
        }
        rearm
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn message(entries: usize) -> TmManifests {
        TmManifests {
            list: (0..entries)
                .map(|index| TmManifest {
                    stobject: vec![index as u8; 8],
                })
                .collect(),
            ..Default::default()
        }
    }

    fn queue_with_counting_starter() -> (ManifestIntakeQueue, Arc<AtomicUsize>) {
        let queue = ManifestIntakeQueue::default();
        let started = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&started);
        queue.set_drain_starter(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        }));
        (queue, started)
    }

    #[test]
    fn constants_match_rippled_3_5_0() {
        assert_eq!(MAX_MANIFEST_QUEUE, 10_000);
        assert_eq!(MAX_MANIFEST_QUEUE_BYTES, 1_073_741_824);
        assert_eq!(MAX_MANIFEST_QUEUED_PER_PEER, 100);
        assert_eq!(MANIFEST_OVERFLOW_LOG_INTERVAL, 1_000);
        assert_eq!(MANIFEST_DRAIN_BATCH, 1_024);
        assert_eq!(MANIFEST_DRAIN_MAX_ELAPSED, Duration::from_millis(500));
        assert_eq!(MANIFEST_SLOW_PROCESS_WARN, Duration::from_millis(500));
    }

    #[test]
    fn only_one_drain_job_is_started_while_one_is_pending() {
        let (queue, started) = queue_with_counting_starter();
        for _ in 0..5 {
            queue.enqueue(message(1), 1, 64);
        }
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert!(!queue.drain_pass(&|| false, &|_| true, &mut |_, _| {}));
        assert!(queue.is_empty());
        queue.enqueue(message(1), 1, 64);
        assert_eq!(started.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_peer_over_its_quota_is_refused_and_counted() {
        let (queue, _) = queue_with_counting_starter();
        for _ in 0..MAX_MANIFEST_QUEUED_PER_PEER {
            assert!(matches!(
                queue.enqueue(message(1), 7, 64),
                ManifestEnqueue::Queued { .. }
            ));
        }
        assert_eq!(
            queue.enqueue(message(1), 7, 64),
            ManifestEnqueue::PerPeerCapExceeded
        );
        // Another peer is unaffected.
        assert!(matches!(
            queue.enqueue(message(1), 8, 64),
            ManifestEnqueue::Queued { .. }
        ));
        assert_eq!(queue.metrics().per_peer_cap_hits, 1);
        assert_eq!(
            queue.metrics().queue_peak_size,
            MAX_MANIFEST_QUEUED_PER_PEER + 1
        );
    }

    #[test]
    fn the_count_and_byte_bounds_tail_drop() {
        let (queue, _) = queue_with_counting_starter();
        // The byte budget.
        assert!(matches!(
            queue.enqueue(message(1), 1, MAX_MANIFEST_QUEUE_BYTES),
            ManifestEnqueue::Queued { .. }
        ));
        assert_eq!(queue.enqueue(message(1), 2, 1), ManifestEnqueue::Overflow);
        assert_eq!(queue.metrics().overflow_drops, 1);
        queue.drain_pass(&|| false, &|_| true, &mut |_, _| {});

        // The message count, spread over enough peers to stay under quota.
        for index in 0..MAX_MANIFEST_QUEUE {
            assert!(matches!(
                queue.enqueue(message(0), (index / 50) as PeerId, 1),
                ManifestEnqueue::Queued { .. }
            ));
        }
        assert_eq!(
            queue.enqueue(message(0), 100_000, 1),
            ManifestEnqueue::Overflow
        );
        assert_eq!(queue.metrics().overflow_drops, 2);
    }

    #[test]
    fn a_pass_stops_at_the_batch_and_asks_for_a_follow_up_job() {
        let (queue, _) = queue_with_counting_starter();
        for index in 0..(MANIFEST_DRAIN_BATCH + 10) {
            queue.enqueue(message(1), (index / 50) as PeerId, 64);
        }
        let mut seen = 0usize;
        assert!(queue.drain_pass(&|| false, &|_| true, &mut |_, _| seen += 1));
        assert_eq!(seen, MANIFEST_DRAIN_BATCH);
        assert_eq!(queue.len(), 10);
        // The gate stayed set across the hand-off, so new ingress does not
        // start a second job.
        assert_eq!(
            queue.enqueue(message(1), 999, 64),
            ManifestEnqueue::Queued { start_job: false }
        );
        assert!(!queue.drain_pass(&|| false, &|_| true, &mut |_, _| seen += 1));
        assert_eq!(seen, MANIFEST_DRAIN_BATCH + 11);
    }

    #[test]
    fn messages_from_disconnected_peers_are_skipped_and_counted() {
        let (queue, _) = queue_with_counting_starter();
        queue.enqueue(message(1), 1, 64);
        queue.enqueue(message(1), 2, 64);
        queue.on_peer_deactivate(2);
        let mut from = Vec::new();
        queue.drain_pass(&|| false, &|peer| peer != 2, &mut |peer, _| from.push(peer));
        assert_eq!(from, vec![1]);
        assert_eq!(queue.metrics().dead_peer_drops, 1);
    }

    #[test]
    fn a_panic_while_processing_does_not_wedge_the_gate() {
        let (queue, started) = queue_with_counting_starter();
        queue.enqueue(message(1), 1, 64);
        queue.enqueue(message(1), 1, 64);
        let mut calls = 0;
        assert!(!queue.drain_pass(&|| false, &|_| true, &mut |_, _| {
            calls += 1;
            panic!("bad manifest");
        }));
        assert_eq!(calls, 2);
        queue.enqueue(message(1), 1, 64);
        assert_eq!(started.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_refused_job_clears_the_gate() {
        let queue = ManifestIntakeQueue::default();
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        queue.set_drain_starter(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            false
        }));
        queue.enqueue(message(1), 1, 64);
        queue.enqueue(message(1), 1, 64);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn messages_queued_before_the_starter_is_installed_are_drained_once_it_is() {
        let queue = ManifestIntakeQueue::default();
        assert_eq!(
            queue.enqueue(message(1), 1, 64),
            ManifestEnqueue::Queued { start_job: false }
        );
        let started = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&started);
        queue.set_drain_starter(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        }));
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn space_used_counts_allocations_not_wire_bytes() {
        let small = message(1);
        let many = message(100);
        assert!(manifests_space_used(&many) > manifests_space_used(&small));
        assert!(manifests_space_used(&many) > many.list.len() * 8);
    }
}
