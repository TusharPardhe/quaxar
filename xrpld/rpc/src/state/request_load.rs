//! Per-request resource accounting shared by the RPC handlers and the server.
//!
//! rippled passes `resource::Charge& loadType` in `rpc::Context`
//! (src/xrpld/rpc/Context.h). `ServerHandler::processSession` and
//! `ServerHandler::processRequest` initialise it to `kFeeReferenceRpc`,
//! handlers overwrite it (for example `doSubmit` sets `kFeeMediumBurdenRpc`),
//! and after the command returns the server charges the client's
//! `resource::Consumer` with the final value.
//!
//! The quaxar handlers have different signatures and most do not take a
//! mutable context, so the value lives in a thread-local slot instead. The
//! server opens a [`LoadTypeScope`] on the thread that runs the handler, the
//! handler calls [`set_load_type`], and the server reads the final value from
//! the scope. Handlers run synchronously on that thread, so the slot always
//! belongs to the request being served. Outside a scope [`set_load_type`] does
//! nothing.
//!
//! The module also holds the count of RPC requests that are waiting for a
//! handler lane. In rippled every HTTP and WebSocket request is a `JtClient`
//! coroutine job, so `JobQueue::getJobCountGE(JtClient)` (used by
//! `fillHandler` in src/xrpld/rpc/detail/RPCHandler.cpp and by `doBookOffers`)
//! includes requests that are queued and not yet running. quaxar runs RPC
//! handlers on its own lanes, so those queued requests are counted here and
//! added to the job queue count.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::state::context::RpcLoadType;

impl RpcLoadType {
    /// The rippled charge for this load type (src/libxrpl/resource/Fees.cpp):
    /// `kFeeReferenceRpc` 20, `kFeeMediumBurdenRpc` 400,
    /// `kFeeHeavyBurdenRpc` 3000, `kFeeExceptionRpc` 100.
    pub fn charge(self) -> resource::Charge {
        match self {
            Self::Reference => resource::FEE_REFERENCE_RPC.clone(),
            Self::MediumBurden => resource::FEE_MEDIUM_BURDEN_RPC.clone(),
            Self::HeavyBurden => resource::FEE_HEAVY_BURDEN_RPC.clone(),
            Self::Exception => resource::FEE_EXCEPTION_RPC.clone(),
            Self::Cost(cost) => resource::Charge::new(cost, "reference RPC"),
        }
    }
}

thread_local! {
    static CURRENT_LOAD_TYPE: Cell<Option<RpcLoadType>> = const { Cell::new(None) };
}

/// Set the load type of the request running on this thread, like the
/// `context.loadType = ...` assignments in the rippled handlers. Does nothing
/// when no [`LoadTypeScope`] is open.
pub fn set_load_type(load_type: RpcLoadType) {
    CURRENT_LOAD_TYPE.with(|slot| {
        if slot.get().is_some() {
            slot.set(Some(load_type));
        }
    });
}

/// The load type of the request running on this thread, if a scope is open.
pub fn current_load_type() -> Option<RpcLoadType> {
    CURRENT_LOAD_TYPE.with(Cell::get)
}

/// Opens the per-request load type slot on this thread, initialised to
/// `Reference` (rippled `resource::Charge loadType = resource::kFeeReferenceRpc`
/// in `ServerHandler::processRequest` / `processSession`). Dropping the scope
/// restores the previous slot value, also during unwinding.
#[must_use = "the load type is only recorded while the scope is alive"]
pub struct LoadTypeScope {
    previous: Option<RpcLoadType>,
}

impl LoadTypeScope {
    pub fn enter() -> Self {
        let previous = CURRENT_LOAD_TYPE.with(|slot| slot.replace(Some(RpcLoadType::Reference)));
        Self { previous }
    }

    /// The value the handler left in the slot.
    pub fn load_type(&self) -> RpcLoadType {
        current_load_type().unwrap_or_default()
    }
}

impl Drop for LoadTypeScope {
    fn drop(&mut self) {
        let previous = self.previous;
        CURRENT_LOAD_TYPE.with(|slot| slot.set(previous));
    }
}

/// Run `f` inside a [`LoadTypeScope`] and return its result with the final
/// load type.
pub fn with_load_type_scope<R>(f: impl FnOnce() -> R) -> (R, RpcLoadType) {
    let scope = LoadTypeScope::enter();
    let result = f();
    let load_type = scope.load_type();
    (result, load_type)
}

/// rippled `callMethod` (src/xrpld/rpc/detail/RPCHandler.cpp): when a handler
/// throws, rippled 3.5.0 (97b6019519) sets `context.loadType =
/// std::max(context.loadType, kFeeExceptionRpc)`, comparing by cost. Before,
/// only a `kFeeReferenceRpc` load type was raised. With quaxar's load types
/// (Reference 20, Exception 100, MediumBurden 400, HeavyBurden 3000) both
/// rules give the same charge.
pub fn mark_handler_exception() {
    if let Some(current) = current_load_type()
        && current.charge().cost() < RpcLoadType::Exception.charge().cost()
    {
        set_load_type(RpcLoadType::Exception);
    }
}

static WAITING_RPC_REQUESTS: AtomicUsize = AtomicUsize::new(0);

/// Number of RPC requests admitted by the server that are waiting for a
/// handler lane.
pub fn waiting_rpc_requests() -> usize {
    WAITING_RPC_REQUESTS.load(Ordering::Relaxed)
}

/// Counts one RPC request as waiting for a handler lane for as long as the
/// guard lives. The server creates it before awaiting a lane permit and drops
/// it once the permit is held; dropping the request future also drops the
/// guard, so a cancelled wait cannot leave the count raised.
#[must_use = "the request is only counted while the guard is alive"]
pub struct RpcLaneWaitGuard(());

impl RpcLaneWaitGuard {
    pub fn new() -> Self {
        WAITING_RPC_REQUESTS.fetch_add(1, Ordering::Relaxed);
        Self(())
    }
}

impl Default for RpcLaneWaitGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for RpcLaneWaitGuard {
    fn drop(&mut self) {
        WAITING_RPC_REQUESTS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// rippled `JobQueue::getJobCountGE(JtClient)` for quaxar: job queue jobs
/// waiting at `JtClient` priority or higher plus RPC requests waiting for a
/// handler lane.
pub fn client_job_count_with_waiting_rpc(job_queue_count: usize) -> u32 {
    u32::try_from(job_queue_count.saturating_add(waiting_rpc_requests())).unwrap_or(u32::MAX)
}
