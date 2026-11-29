//! Per-thread scheduling priority (`nice`) for quaxar's long-lived threads.
//!
//! rippled does not change thread priorities; quaxar raises the consensus
//! strand and lowers background maintenance threads. Linux keeps the nice
//! value per thread, so every call here targets the calling thread's id and
//! never the whole process.
//!
//! Raising priority (a negative nice value) needs permission. An unprivileged
//! service gets it from `RLIMIT_NICE`, which systemd sets with
//! `LimitNICE=-15` and Docker with `--ulimit nice=35`. Without it the kernel
//! answers `EPERM`; [`apply_current_thread_nice`] then logs a warning that
//! names the fix instead of failing silently.

/// Nice value requested for the consensus strand.
pub const CONSENSUS_STRAND_NICE: i32 = -15;

/// Nice value for background maintenance threads (pruning, deferred drops).
pub const BACKGROUND_NICE: i32 = 10;

/// Why the requested nice value is not in effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NiceError {
    /// The platform has no per-thread nice value (non-Linux).
    Unsupported,
    /// The kernel refused the change; the thread still runs at `current`.
    Denied { errno: i32, current: i32 },
    /// The call returned success but the read-back differs from the request.
    Mismatch { current: i32 },
}

impl std::fmt::Display for NiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("per-thread nice is not supported on this platform"),
            Self::Denied { errno, current } => write!(
                f,
                "setpriority failed: {} (thread stays at nice {current})",
                std::io::Error::from_raw_os_error(*errno)
            ),
            Self::Mismatch { current } => {
                write!(
                    f,
                    "setpriority succeeded but the thread reads back nice {current}"
                )
            }
        }
    }
}

impl std::error::Error for NiceError {}

/// Sets the calling thread's nice value and returns the value read back.
///
/// For a negative `nice`, the thread is first marked `SCHED_RESET_ON_FORK`
/// so threads it spawns later (tokio blocking threads, lazily built pools)
/// start at nice 0 instead of inheriting the raised priority. If the kernel
/// refuses because the soft `RLIMIT_NICE` is below the hard limit, the soft
/// limit is raised to the hard limit and the call is retried once.
pub fn set_current_thread_nice(nice: i32) -> Result<i32, NiceError> {
    imp::set_current_thread_nice(nice)
}

/// Returns the calling thread's nice value, or `None` off Linux.
pub fn current_thread_nice() -> Option<i32> {
    imp::current_thread_nice()
}

/// Sets the calling thread's nice value and logs the outcome for `role`.
///
/// Success is logged at info with the effective value. A refused negative
/// value is logged at warn with the configuration that fixes it. Returns the
/// value now in effect (`None` off Linux).
pub fn apply_current_thread_nice(role: &'static str, nice: i32) -> Option<i32> {
    match set_current_thread_nice(nice) {
        Ok(effective) => {
            tracing::info!(target: "runtime", role, nice = effective, "thread priority set");
            Some(effective)
        }
        Err(NiceError::Unsupported) => {
            tracing::debug!(target: "runtime", role, requested = nice, "thread priority not supported on this platform");
            None
        }
        Err(error) => {
            let current = match &error {
                NiceError::Denied { current, .. } | NiceError::Mismatch { current } => *current,
                NiceError::Unsupported => 0,
            };
            if nice < 0 {
                tracing::warn!(
                    target: "runtime",
                    role,
                    requested = nice,
                    current,
                    error = %error,
                    "thread priority not raised; allow it with LimitNICE={nice} in the systemd unit, \
                     --ulimit nice={} for Docker, or CAP_SYS_NICE",
                    20 - nice
                );
            } else {
                tracing::warn!(target: "runtime", role, requested = nice, current, error = %error, "thread priority not lowered");
            }
            Some(current)
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::NiceError;

    fn tid() -> libc::id_t {
        // SAFETY: gettid has no preconditions and cannot fail.
        unsafe { libc::syscall(libc::SYS_gettid) as libc::id_t }
    }

    fn errno() -> i32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    pub(super) fn current_thread_nice() -> Option<i32> {
        // getpriority can legitimately return -1, so clear errno first and
        // treat a non-zero errno as failure.
        // SAFETY: __errno_location returns this thread's errno slot;
        // getpriority only reads the target thread's scheduling state.
        unsafe {
            *libc::__errno_location() = 0;
            let value = libc::getpriority(libc::PRIO_PROCESS, tid());
            (errno() == 0).then_some(value)
        }
    }

    fn try_set(nice: i32) -> Result<(), i32> {
        // SAFETY: PRIO_PROCESS with this thread's id changes only this
        // thread's nice value.
        let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid(), nice) };
        if rc == 0 { Ok(()) } else { Err(errno()) }
    }

    /// Raises the soft RLIMIT_NICE to the hard limit. Returns true if it
    /// changed.
    fn raise_soft_nice_limit() -> bool {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid, writable rlimit.
        if unsafe { libc::getrlimit(libc::RLIMIT_NICE, &mut limit) } != 0 {
            return false;
        }
        if limit.rlim_cur >= limit.rlim_max {
            return false;
        }
        limit.rlim_cur = limit.rlim_max;
        // SAFETY: `limit` is a valid rlimit; raising soft up to hard is
        // always permitted.
        unsafe { libc::setrlimit(libc::RLIMIT_NICE, &limit) == 0 }
    }

    fn mark_reset_on_fork() {
        let param = libc::sched_param { sched_priority: 0 };
        // SAFETY: pid 0 targets the calling thread. SCHED_OTHER with priority
        // 0 keeps the current policy and nice; the flag only affects threads
        // created afterwards. Setting the flag never needs privilege, so a
        // failure here is ignored.
        unsafe {
            libc::sched_setscheduler(0, libc::SCHED_OTHER | libc::SCHED_RESET_ON_FORK, &param);
        }
    }

    pub(super) fn set_current_thread_nice(nice: i32) -> Result<i32, NiceError> {
        if nice < 0 {
            mark_reset_on_fork();
        }
        let mut result = try_set(nice);
        if let Err(code) = result
            && (code == libc::EPERM || code == libc::EACCES)
            && raise_soft_nice_limit()
        {
            result = try_set(nice);
        }
        let current = current_thread_nice().unwrap_or(0);
        match result {
            Err(errno) => Err(NiceError::Denied { errno, current }),
            Ok(()) if current == nice => Ok(current),
            Ok(()) => Err(NiceError::Mismatch { current }),
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::NiceError;

    pub(super) fn current_thread_nice() -> Option<i32> {
        None
    }

    pub(super) fn set_current_thread_nice(_nice: i32) -> Result<i32, NiceError> {
        Err(NiceError::Unsupported)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn on_fresh_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::spawn(f).join().expect("test thread")
    }

    #[test]
    fn lowering_priority_applies_to_the_calling_thread_only() {
        let before = current_thread_nice().expect("read nice");
        let (result, read_back) = on_fresh_thread(|| {
            let result = set_current_thread_nice(BACKGROUND_NICE);
            (result, current_thread_nice())
        });
        assert_eq!(result, Ok(BACKGROUND_NICE));
        assert_eq!(read_back, Some(BACKGROUND_NICE));
        assert_eq!(
            current_thread_nice(),
            Some(before),
            "other threads keep their nice value"
        );
    }

    #[test]
    fn raising_priority_never_reports_success_it_did_not_get() {
        // Unprivileged runs are refused and must say so with the unchanged
        // value; privileged runs (root, CAP_SYS_NICE, LimitNICE) must really
        // be at the requested value.
        let (result, read_back) = on_fresh_thread(|| {
            let result = set_current_thread_nice(CONSENSUS_STRAND_NICE);
            (result, current_thread_nice().expect("read nice"))
        });
        eprintln!("raise to {CONSENSUS_STRAND_NICE}: {result:?}, reads back {read_back}");
        match result {
            Ok(effective) => {
                assert_eq!(effective, CONSENSUS_STRAND_NICE);
                assert_eq!(read_back, CONSENSUS_STRAND_NICE);
            }
            Err(NiceError::Denied { current, .. }) => assert_eq!(current, read_back),
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn threads_spawned_by_a_raised_thread_start_at_normal_priority() {
        let outcome = on_fresh_thread(|| {
            let result = set_current_thread_nice(CONSENSUS_STRAND_NICE);
            let child = std::thread::spawn(|| current_thread_nice().expect("read nice"))
                .join()
                .expect("child thread");
            (result, child)
        });
        eprintln!(
            "raised thread: {:?}, spawned child nice {}",
            outcome.0, outcome.1
        );
        match outcome {
            // Only checkable when the raise was allowed.
            (Ok(_), child) => assert_eq!(child, 0, "child must not inherit nice -15"),
            (Err(NiceError::Denied { .. }), child) => assert!(child >= 0),
            (Err(other), _) => panic!("unexpected error: {other}"),
        }
    }
}
