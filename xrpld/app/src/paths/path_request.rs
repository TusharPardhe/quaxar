//! Stateful path request helper aligned with the reference implementation.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Instant;

use protocol::{Asset, JsonValue, STPathSet};
use std::collections::BTreeMap;

use super::pathfinder::{
    PathFindTuning, PathFinderRequest, PathFinderResult, PathFinderSource, make_path_find_status,
    parse_path_finder_request,
};
use quaxar_core::{RpcErrorCode, Status};

#[derive(Debug, Clone)]
pub struct PathRequest {
    id: u64,
    params: JsonValue,
    status: JsonValue,
    last_ledger_index: u32,
    /// rippled 3.5.0 `lastIndexWasOpen_` (2975524653): the last serviced
    /// ledger was an open view, so it is serviced once more when that ledger
    /// closes.
    last_index_was_open: bool,
    /// rippled 3.5.0 `forceUpdate_` (2975524653): the order books were
    /// rebuilt, so the next update runs even if the ledger has not advanced.
    force_update: bool,
    search_level: u32,
    tuning: PathFindTuning,
    last_success: bool,
    legacy: bool,
    api_version: u32,
    context: BTreeMap<Asset, STPathSet>,
    created_at: Instant,
}

/// rippled 3.5.0 `PathRequest::doUpdate` (ee94aee6cf) wraps `findPaths` in a
/// `try`: any exception other than `SHAMapMissingNode` is logged and the
/// request's status becomes `rpcINTERNAL`. Here a panic inside the path
/// search is contained the same way and returns `None`.
fn guarded_find_paths<S: PathFinderSource + ?Sized>(
    request_id: u64,
    source: &S,
    parsed: &PathFinderRequest,
    params: &JsonValue,
    search_level: u32,
    legacy: bool,
    api_version: u32,
    context: &BTreeMap<Asset, STPathSet>,
) -> Option<Result<PathFinderResult, Status>> {
    match catch_unwind(AssertUnwindSafe(|| {
        source.find_paths(parsed, params, search_level, legacy, api_version, context)
    })) {
        Ok(result) => Some(result),
        Err(payload) => {
            let reason = payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_owned());
            tracing::error!(
                target: "PathRequest",
                request_id,
                "pathfinding failed: {reason}"
            );
            None
        }
    }
}

fn internal_status() -> JsonValue {
    let mut status = JsonValue::Object(BTreeMap::new());
    Status::new(RpcErrorCode::Internal).inject(&mut status);
    status
}

impl PathRequest {
    pub fn new(id: u64) -> Self {
        Self {
            id,
            params: JsonValue::Null,
            status: JsonValue::Null,
            last_ledger_index: 0,
            last_index_was_open: false,
            force_update: false,
            search_level: 0,
            tuning: PathFindTuning::default(),
            last_success: false,
            legacy: false,
            api_version: 1,
            context: BTreeMap::new(),
            created_at: Instant::now(),
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn age_ms(&self) -> u128 {
        self.created_at.elapsed().as_millis()
    }

    pub fn create<S: PathFinderSource + ?Sized>(
        &mut self,
        source: &S,
        params: &JsonValue,
        ledger_index: u32,
        full_reply: bool,
        legacy: bool,
        api_version: u32,
    ) -> Result<JsonValue, Status> {
        let parsed = parse_path_finder_request(params)?;
        self.tuning = source.path_find_tuning();
        self.search_level = if legacy {
            self.tuning.old.max(1)
        } else if full_reply {
            self.tuning.search.max(1)
        } else {
            self.tuning.fast.max(1)
        };
        let found = guarded_find_paths(
            self.id,
            source,
            &parsed,
            params,
            self.search_level,
            legacy,
            api_version,
            &self.context,
        );
        self.params = params.clone();
        // rippled doCreate runs the fast search without recording a serviced
        // ledger: lastIndex_ stays 0, so the first updateAll pass services
        // the request as new and pushes its first full reply.
        let _ = ledger_index;
        self.last_index_was_open = false;
        self.legacy = legacy;
        self.api_version = api_version;
        let Some(result) = found else {
            // rippled keeps a valid request registered after a failed search
            // and reports `rpcINTERNAL` as its status.
            self.last_success = false;
            self.status = internal_status();
            return Ok(self.status.clone());
        };
        let result = result?;
        self.status = make_path_find_status(self.id, &parsed, result.clone(), full_reply, legacy);
        self.last_success =
            !matches!(result.alternatives, JsonValue::Array(ref values) if values.is_empty());
        self.context = result.path_context.clone();
        Ok(self.status.clone())
    }

    /// rippled 3.5.0 `PathRequest::needsUpdate(newOnly, index, isOpenView)`
    /// (2975524653). Returns whether the request must be recomputed for the
    /// ledger `ledger_index`, and records that ledger as serviced.
    ///
    /// A pass that handles only new requests (`new_only`) skips one already
    /// serviced. A request is skipped for an older ledger, and for the same
    /// ledger unless the last service used an open view and this one is
    /// closed. A forced update always runs and never moves the serviced
    /// index back. rippled's `inProgress_` guard is the manager's per-request
    /// lock, held from this check to the end of the update.
    pub fn needs_update(&mut self, new_only: bool, ledger_index: u32, is_open_view: bool) -> bool {
        if new_only && self.last_ledger_index != 0 {
            return false;
        }
        if !self.force_update && self.last_ledger_index > ledger_index {
            return false;
        }
        if !self.force_update
            && self.last_ledger_index == ledger_index
            && (!self.last_index_was_open || is_open_view)
        {
            return false;
        }
        if self.last_ledger_index <= ledger_index {
            self.last_index_was_open = is_open_view;
        }
        self.last_ledger_index = self.last_ledger_index.max(ledger_index);
        self.force_update = false;
        true
    }

    /// rippled 3.5.0 `PathRequest::forceUpdate` (2975524653).
    pub fn force_update(&mut self) {
        self.force_update = true;
    }

    pub fn update<S: PathFinderSource + ?Sized>(
        &mut self,
        source: &S,
        ledger_index: u32,
        full_reply: bool,
        legacy: bool,
    ) -> Result<JsonValue, Status> {
        if self.last_success {
            let floor = if self.legacy {
                self.tuning.old.max(1)
            } else {
                self.tuning.search.max(1)
            };
            if self.search_level > floor {
                self.search_level -= 1;
            }
        } else if self.search_level < self.tuning.max.max(1) {
            self.search_level += 1;
        }
        let parsed = parse_path_finder_request(&self.params)?;
        let found = guarded_find_paths(
            self.id,
            source,
            &parsed,
            &self.params,
            self.search_level,
            legacy,
            self.api_version,
            &self.context,
        );
        self.last_ledger_index = self.last_ledger_index.max(ledger_index);
        self.legacy = legacy;
        let Some(result) = found else {
            self.last_success = false;
            self.status = internal_status();
            return Ok(self.status.clone());
        };
        let result = result?;
        self.status = make_path_find_status(self.id, &parsed, result.clone(), full_reply, legacy);
        self.last_success =
            !matches!(result.alternatives, JsonValue::Array(ref values) if values.is_empty());
        self.context = result.path_context.clone();
        Ok(self.status.clone())
    }

    pub fn close(&mut self) -> JsonValue {
        match &mut self.status {
            JsonValue::Object(status) => {
                status.insert("closed".to_owned(), JsonValue::Bool(true));
            }
            _ => {
                self.status = JsonValue::Object(std::collections::BTreeMap::from([(
                    "closed".to_owned(),
                    JsonValue::Bool(true),
                )]));
            }
        }
        self.status.clone()
    }

    pub fn status(&self) -> JsonValue {
        self.status.clone()
    }

    pub fn last_ledger_index(&self) -> u32 {
        self.last_ledger_index
    }

    /// rippled `PathRequest::isNew`: the request still needs its first full
    /// reply.
    pub fn is_new(&self) -> bool {
        self.last_ledger_index == 0
    }

    pub fn is_legacy(&self) -> bool {
        self.legacy
    }
}
