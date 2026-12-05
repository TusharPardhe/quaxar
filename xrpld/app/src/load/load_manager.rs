//! `LoadManager` port for the app runtime shell.

use crate::job::job_queue::JobQueue;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadManagerTiming {
    pub tick_interval: Duration,
    pub reporting_interval: Duration,
    pub stall_fatal_log_limit: Duration,
    pub stall_logic_error_limit: Duration,
    /// rippled 3.5.0 `Config::localLoadFeeUpdatesEnabled`
    /// (`[local_load_fee_updates]`, default true, e30982c3c3): whether each
    /// tick raises or lowers the local load fee. When false the fee stays at
    /// baseline; the stall checks still run.
    pub local_load_fee_updates: bool,
}

impl Default for LoadManagerTiming {
    fn default() -> Self {
        Self {
            tick_interval: Duration::from_secs(1),
            reporting_interval: Duration::from_secs(10),
            stall_fatal_log_limit: Duration::from_secs(90),
            stall_logic_error_limit: Duration::from_secs(600),
            local_load_fee_updates: true,
        }
    }
}

pub trait LoadFeeControl: Send + Sync + 'static {
    fn raise_local_fee(&self) -> bool;
    fn lower_local_fee(&self) -> bool;
}

#[derive(Debug, Default)]
pub struct NullLoadFeeControl;

impl LoadFeeControl for NullLoadFeeControl {
    fn raise_local_fee(&self) -> bool {
        false
    }

    fn lower_local_fee(&self) -> bool {
        false
    }
}

pub trait LoadManagerEvents: Send + Sync + 'static {
    fn report_fee_change(&self);
}

#[derive(Debug, Default)]
pub struct NullLoadManagerEvents;

impl LoadManagerEvents for NullLoadManagerEvents {
    fn report_fee_change(&self) {}
}

pub trait LoadManagerJournal: Send + Sync + 'static {
    fn debug(&self, message: &str);
    fn info(&self, message: &str);
    fn warn(&self, message: &str);
    fn fatal(&self, message: &str);
}

#[derive(Debug, Default)]
pub struct NullLoadManagerJournal;

impl LoadManagerJournal for NullLoadManagerJournal {
    fn debug(&self, _message: &str) {}
    fn info(&self, _message: &str) {}
    fn warn(&self, _message: &str) {}
    fn fatal(&self, _message: &str) {}
}

#[derive(Debug)]
struct LoadManagerControl {
    stop: bool,
    armed: bool,
    last_heartbeat: Instant,
    last_report_multiple: u128,
}

struct LoadManagerInner {
    job_queue: JobQueue,
    fee_control: Arc<dyn LoadFeeControl>,
    events: Arc<dyn LoadManagerEvents>,
    journal: Arc<dyn LoadManagerJournal>,
    timing: LoadManagerTiming,
    control: Mutex<LoadManagerControl>,
    condvar: Condvar,
    thread: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct LoadManager {
    inner: Arc<LoadManagerInner>,
}

impl std::fmt::Debug for LoadManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let control = self
            .inner
            .control
            .lock()
            .expect("load manager control mutex must not be poisoned");
        f.debug_struct("LoadManager")
            .field("armed", &control.armed)
            .field("stopped", &control.stop)
            .field("timing", &self.inner.timing)
            .finish()
    }
}

impl LoadManager {
    pub fn new(
        job_queue: JobQueue,
        fee_control: Arc<dyn LoadFeeControl>,
        events: Arc<dyn LoadManagerEvents>,
        journal: Arc<dyn LoadManagerJournal>,
    ) -> Self {
        Self::with_timing(
            job_queue,
            fee_control,
            events,
            journal,
            LoadManagerTiming::default(),
        )
    }

    pub fn with_timing(
        job_queue: JobQueue,
        fee_control: Arc<dyn LoadFeeControl>,
        events: Arc<dyn LoadManagerEvents>,
        journal: Arc<dyn LoadManagerJournal>,
        timing: LoadManagerTiming,
    ) -> Self {
        Self {
            inner: Arc::new(LoadManagerInner {
                job_queue,
                fee_control,
                events,
                journal,
                timing,
                control: Mutex::new(LoadManagerControl {
                    stop: false,
                    armed: false,
                    last_heartbeat: Instant::now(),
                    last_report_multiple: 0,
                }),
                condvar: Condvar::new(),
                thread: Mutex::new(None),
            }),
        }
    }

    pub fn activate_stall_detector(&self) {
        let mut control = self
            .inner
            .control
            .lock()
            .expect("load manager control mutex must not be poisoned");
        control.armed = true;
        control.last_heartbeat = Instant::now();
        control.last_report_multiple = 0;
    }

    pub fn heartbeat(&self) {
        let mut control = self
            .inner
            .control
            .lock()
            .expect("load manager control mutex must not be poisoned");
        control.last_heartbeat = Instant::now();
        control.last_report_multiple = 0;
    }

    pub fn start(&self) {
        let mut thread_slot = self
            .inner
            .thread
            .lock()
            .expect("load manager thread mutex must not be poisoned");
        if thread_slot.is_some() {
            return;
        }

        self.inner.journal.debug("Starting");
        let this = self.clone();
        *thread_slot = Some(thread::spawn(move || this.run()));
    }

    pub fn stop(&self) {
        {
            let mut control = self
                .inner
                .control
                .lock()
                .expect("load manager control mutex must not be poisoned");
            control.stop = true;
            self.inner.condvar.notify_all();
        }

        let handle = self
            .inner
            .thread
            .lock()
            .expect("load manager thread mutex must not be poisoned")
            .take();
        if let Some(handle) = handle {
            self.inner.journal.debug("Stopping");
            let _ = handle.join();
        }
    }

    pub fn timing(&self) -> LoadManagerTiming {
        self.inner.timing
    }

    /// rippled 3.5.0 `LoadManager::run` (e30982c3c3): once a tick, check for
    /// a stall when armed, then, if `local_load_fee_updates`, raise the local
    /// fee while the job queue is overloaded and lower it otherwise. A
    /// change is reported from a `JtClientFeeChange` job, so a stall holding
    /// the TxQ lock cannot block this thread. Before 3.5.0 the fee was
    /// updated only once, after the loop ended.
    fn run(&self) {
        let timing = self.inner.timing;
        let mut next_tick = Instant::now();
        loop {
            // After a late wakeup, wait a full interval from now rather than
            // replaying every missed tick back to back, which would raise
            // the fee several times at once.
            next_tick += timing.tick_interval;
            let now = Instant::now();
            if next_tick < now {
                next_tick = now + timing.tick_interval;
            }

            let (stop, armed, last_heartbeat, last_report_multiple) = {
                let mut control = self
                    .inner
                    .control
                    .lock()
                    .expect("load manager control mutex must not be poisoned");
                while !control.stop {
                    let now = Instant::now();
                    if now >= next_tick {
                        break;
                    }
                    control = self
                        .inner
                        .condvar
                        .wait_timeout(control, next_tick - now)
                        .expect("load manager condvar wait must not be poisoned")
                        .0;
                }
                (
                    control.stop,
                    control.armed,
                    control.last_heartbeat,
                    control.last_report_multiple,
                )
            };

            if stop {
                break;
            }

            if self.check_stall(armed, last_heartbeat, last_report_multiple) {
                break;
            }

            if !timing.local_load_fee_updates {
                continue;
            }

            let change = if self.inner.job_queue.is_overloaded() {
                self.inner.journal.info(&format!(
                    "Raising local fee (JQ overload): {}",
                    self.inner.job_queue.get_json(0)
                ));
                self.inner.fee_control.raise_local_fee()
            } else {
                self.inner.fee_control.lower_local_fee()
            };

            if change {
                let events = Arc::clone(&self.inner.events);
                let _ = self.inner.job_queue.add_job(
                    crate::job::job_types::JobType::JtClientFeeChange,
                    "ReportFee",
                    move || events.report_fee_change(),
                );
            }
        }
    }

    /// The stall checks of one tick. Returns true once the stall passes the
    /// logic-error limit, which ends the thread.
    fn check_stall(
        &self,
        armed: bool,
        last_heartbeat: Instant,
        last_report_multiple: u128,
    ) -> bool {
        let time_spent_stalled = Instant::now().saturating_duration_since(last_heartbeat);
        if !armed || time_spent_stalled < self.inner.timing.reporting_interval {
            return false;
        }

        let multiple = duration_multiple(time_spent_stalled, self.inner.timing.reporting_interval);
        if multiple <= last_report_multiple {
            return false;
        }

        {
            let mut control = self
                .inner
                .control
                .lock()
                .expect("load manager control mutex must not be poisoned");
            if multiple > control.last_report_multiple {
                control.last_report_multiple = multiple;
            }
        }

        let seconds = time_spent_stalled.as_secs();
        if time_spent_stalled < self.inner.timing.stall_fatal_log_limit {
            self.inner
                .journal
                .warn(&format!("Server stalled for {seconds} seconds."));
            if self.inner.job_queue.is_overloaded() {
                self.inner
                    .journal
                    .warn(&format!("JobQueue: {}", self.inner.job_queue.get_json(0)));
            }
        } else {
            self.inner
                .journal
                .fatal(&format!("Server stalled for {seconds} seconds."));
            self.inner
                .journal
                .fatal(&format!("JobQueue: {}", self.inner.job_queue.get_json(0)));
        }

        if time_spent_stalled >= self.inner.timing.stall_logic_error_limit {
            self.inner.journal.fatal(&format!(
                "LogicError: Fatal server stall detected. Stalled time: {seconds}s"
            ));
            self.inner
                .journal
                .fatal(&format!("JobQueue: {}", self.inner.job_queue.get_json(0)));
            return true;
        }
        false
    }
}

impl Drop for LoadManager {
    fn drop(&mut self) {
        if Arc::strong_count(&self.inner) == 1 {
            self.stop();
        }
    }
}

fn duration_multiple(duration: Duration, interval: Duration) -> u128 {
    if interval.is_zero() {
        return 0;
    }
    duration.as_nanos() / interval.as_nanos()
}

#[cfg(test)]
mod tests {
    use super::{
        LoadFeeControl, LoadManager, LoadManagerEvents, LoadManagerJournal, LoadManagerTiming,
    };
    use crate::job::job_queue::JobQueue;
    use crate::job::job_types::JobType;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Default)]
    struct RecordingFees {
        raised: AtomicUsize,
        lowered: AtomicUsize,
    }

    impl LoadFeeControl for RecordingFees {
        fn raise_local_fee(&self) -> bool {
            self.raised.fetch_add(1, Ordering::Relaxed);
            true
        }

        fn lower_local_fee(&self) -> bool {
            self.lowered.fetch_add(1, Ordering::Relaxed);
            true
        }
    }

    #[derive(Default)]
    struct RecordingEvents {
        reports: AtomicUsize,
    }

    impl LoadManagerEvents for RecordingEvents {
        fn report_fee_change(&self) {
            self.reports.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[derive(Default)]
    struct RecordingJournal {
        entries: Mutex<Vec<String>>,
    }

    impl LoadManagerJournal for RecordingJournal {
        fn debug(&self, message: &str) {
            self.entries
                .lock()
                .expect("journal mutex")
                .push(message.to_owned());
        }

        fn info(&self, message: &str) {
            self.entries
                .lock()
                .expect("journal mutex")
                .push(message.to_owned());
        }

        fn warn(&self, message: &str) {
            self.entries
                .lock()
                .expect("journal mutex")
                .push(message.to_owned());
        }

        fn fatal(&self, message: &str) {
            self.entries
                .lock()
                .expect("journal mutex")
                .push(message.to_owned());
        }
    }

    /// Runs the manager for `ticks` ticks of 5 ms, then stops it and waits
    /// for the fee-change jobs.
    fn run_ticks(
        queue: JobQueue,
        ticks: u32,
        local_load_fee_updates: bool,
    ) -> (Arc<RecordingFees>, Arc<RecordingEvents>) {
        let fees = Arc::new(RecordingFees::default());
        let events = Arc::new(RecordingEvents::default());
        let tick = Duration::from_millis(5);
        let manager = LoadManager::with_timing(
            queue.clone(),
            fees.clone(),
            events.clone(),
            Arc::new(RecordingJournal::default()),
            LoadManagerTiming {
                tick_interval: tick,
                local_load_fee_updates,
                ..LoadManagerTiming::default()
            },
        );
        manager.start();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while local_load_fee_updates
            && fees.raised.load(Ordering::Relaxed) + fees.lowered.load(Ordering::Relaxed)
                < ticks as usize
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(tick);
        }
        if !local_load_fee_updates {
            std::thread::sleep(tick * ticks);
        }
        manager.stop();
        queue.rendezvous();
        (fees, events)
    }

    /// rippled 3.5.0 e30982c3c3: every tick raises the local fee while a job
    /// type is over its latency target, and reports the change from a job.
    /// Before, the fee changed only once, after the loop ended.
    #[test]
    fn load_manager_raises_the_fee_on_every_tick_while_overloaded() {
        let queue = JobQueue::default();
        queue.add_load_events(JobType::JtClientRpc, 1, Duration::from_secs(10));
        assert!(queue.is_overloaded());
        let (fees, events) = run_ticks(queue, 3, true);
        let raised = fees.raised.load(Ordering::Relaxed);
        assert!(raised >= 3, "raised {raised} times");
        assert_eq!(fees.lowered.load(Ordering::Relaxed), 0);
        assert_eq!(events.reports.load(Ordering::Relaxed), raised);
    }

    #[test]
    fn load_manager_lowers_the_fee_on_every_tick_without_slow_jobs() {
        let queue = JobQueue::default();
        assert!(!queue.is_overloaded());
        let (fees, _) = run_ticks(queue, 3, true);
        assert!(fees.lowered.load(Ordering::Relaxed) >= 3);
        assert_eq!(fees.raised.load(Ordering::Relaxed), 0);
    }

    /// `[local_load_fee_updates] 0`: the fee is never touched.
    #[test]
    fn load_manager_leaves_the_fee_alone_when_updates_are_off() {
        let queue = JobQueue::default();
        queue.add_load_events(JobType::JtClientRpc, 1, Duration::from_secs(10));
        let (fees, events) = run_ticks(queue, 3, false);
        assert_eq!(fees.raised.load(Ordering::Relaxed), 0);
        assert_eq!(fees.lowered.load(Ordering::Relaxed), 0);
        assert_eq!(events.reports.load(Ordering::Relaxed), 0);
    }
}
