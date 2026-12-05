//! Path request owner aligned with the reference implementation.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use protocol::JsonValue;

use super::path_request::PathRequest;
use super::pathfinder::PathFinderSource;
use quaxar_core::{RpcErrorCode, Status};

pub trait PathFindSession {
    fn session_id(&self) -> u64;
    fn api_version(&self) -> u32;
    fn set_api_version(&self, api_version: u32);
    fn current_path_request_id(&self) -> Option<u64>;
    fn set_current_path_request_id(&self, request_id: Option<u64>);
}

#[derive(Debug, Default)]
pub struct PathRequestManager {
    next_request_id: AtomicU64,
    requests: Mutex<BTreeMap<u64, PathRequest>>,
}

impl PathRequestManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn next_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn make_path_request<S: PathFinderSource + ?Sized, Session: PathFindSession + ?Sized>(
        &self,
        session: &Session,
        source: &S,
        ledger_index: u32,
        params: &JsonValue,
    ) -> Result<JsonValue, Status> {
        let request_id = self.next_request_id();
        let mut request = PathRequest::new(request_id);
        let status = request.create(
            source,
            params,
            ledger_index,
            false,
            false,
            session.api_version(),
        )?;
        self.requests
            .lock()
            .expect("path request manager mutex poisoned")
            .insert(request_id, request);
        session.set_current_path_request_id(Some(request_id));
        Ok(status)
    }

    pub fn make_legacy_path_request<
        S: PathFinderSource + ?Sized,
        Session: PathFindSession + ?Sized,
    >(
        &self,
        session: &Session,
        source: &S,
        ledger_index: u32,
        params: &JsonValue,
    ) -> Result<JsonValue, Status> {
        let request_id = self.next_request_id();
        let mut request = PathRequest::new(request_id);
        let status = request.create(
            source,
            params,
            ledger_index,
            true,
            true,
            session.api_version(),
        )?;
        self.requests
            .lock()
            .expect("path request manager mutex poisoned")
            .insert(request_id, request);
        session.set_current_path_request_id(Some(request_id));
        Ok(status)
    }

    pub fn direct_legacy_path_request<S: PathFinderSource + ?Sized>(
        &self,
        source: &S,
        ledger_index: u32,
        params: &JsonValue,
        api_version: u32,
    ) -> Result<JsonValue, Status> {
        let mut request = PathRequest::new(self.next_request_id());
        request.create(source, params, ledger_index, true, true, api_version)
    }

    pub fn close_request<Session: PathFindSession + ?Sized>(
        &self,
        session: &Session,
    ) -> Result<JsonValue, Status> {
        let Some(request_id) = session.current_path_request_id() else {
            return Err(Status::new(RpcErrorCode::NoPathRequest));
        };
        let response = self
            .requests
            .lock()
            .expect("path request manager mutex poisoned")
            .remove(&request_id)
            .map(|mut request| request.close())
            .ok_or_else(|| Status::new(RpcErrorCode::NoPathRequest))?;
        session.set_current_path_request_id(None);
        Ok(response)
    }

    pub fn status_request<Session: PathFindSession + ?Sized>(
        &self,
        session: &Session,
    ) -> Result<JsonValue, Status> {
        let Some(request_id) = session.current_path_request_id() else {
            return Err(Status::new(RpcErrorCode::NoPathRequest));
        };
        self.requests
            .lock()
            .expect("path request manager mutex poisoned")
            .get(&request_id)
            .map(PathRequest::status)
            .ok_or_else(|| Status::new(RpcErrorCode::NoPathRequest))
    }

    /// rippled `PathRequestManager::updateAll`. `is_open_view` is
    /// `ReadView::open()` of the ledger being serviced: since rippled 3.5.0
    /// (2975524653) a request serviced from an open view is serviced once
    /// more when that ledger closes.
    pub fn update_all<S: PathFinderSource + ?Sized>(
        &self,
        source: &S,
        ledger_index: u32,
        is_open_view: bool,
    ) -> Result<Vec<(u64, JsonValue)>, Status> {
        let mut updates = Vec::new();
        let mut requests = self
            .requests
            .lock()
            .expect("path request manager mutex poisoned");
        for (request_id, request) in requests.iter_mut() {
            if request.needs_update(ledger_index, is_open_view) {
                updates.push((
                    *request_id,
                    request.update(source, ledger_index, false, false)?,
                ));
            }
        }
        Ok(updates)
    }

    /// rippled 3.5.0 `PathRequestManager::forceUpdateAll` (2975524653): after
    /// an order book rebuild every request is recomputed on the next
    /// `update_all`, even if the ledger has not advanced.
    pub fn force_update_all(&self) {
        for request in self
            .requests
            .lock()
            .expect("path request manager mutex poisoned")
            .values_mut()
        {
            request.force_update();
        }
    }

    pub fn request_count(&self) -> usize {
        self.requests
            .lock()
            .expect("path request manager mutex poisoned")
            .len()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use protocol::{Asset, STPathSet};

    use super::*;
    use crate::paths::{PathFinderRequest, PathFinderResult};

    #[derive(Default)]
    struct Session {
        request_id: Cell<Option<u64>>,
    }

    impl PathFindSession for Session {
        fn session_id(&self) -> u64 {
            1
        }
        fn api_version(&self) -> u32 {
            2
        }
        fn set_api_version(&self, _api_version: u32) {}
        fn current_path_request_id(&self) -> Option<u64> {
            self.request_id.get()
        }
        fn set_current_path_request_id(&self, request_id: Option<u64>) {
            self.request_id.set(request_id);
        }
    }

    #[derive(Default)]
    struct Source {
        calls: Cell<u32>,
        panic: Cell<bool>,
    }

    impl PathFinderSource for Source {
        fn find_paths(
            &self,
            _request: &PathFinderRequest,
            _params: &JsonValue,
            _search_level: u32,
            _is_legacy: bool,
            _api_version: u32,
            _previous_paths: &BTreeMap<Asset, STPathSet>,
        ) -> Result<PathFinderResult, Status> {
            self.calls.set(self.calls.get() + 1);
            if self.panic.get() {
                panic!("Can't add amounts that are't comparable!");
            }
            Ok(PathFinderResult::alternatives(JsonValue::Array(Vec::new())))
        }
    }

    fn params() -> JsonValue {
        let account = |fill| protocol::to_base58(protocol::AccountID::from_array([fill; 20]));
        JsonValue::Object(BTreeMap::from([
            ("source_account".to_owned(), JsonValue::String(account(1))),
            (
                "destination_account".to_owned(),
                JsonValue::String(account(2)),
            ),
            (
                "destination_amount".to_owned(),
                JsonValue::String("1000000".to_owned()),
            ),
        ]))
    }

    fn manager_with_request(source: &Source, ledger_index: u32) -> PathRequestManager {
        let manager = PathRequestManager::new();
        manager
            .make_path_request(&Session::default(), source, ledger_index, &params())
            .expect("create");
        manager
    }

    fn error_token(status: &JsonValue) -> Option<&str> {
        match status {
            JsonValue::Object(object) => match object.get("error") {
                Some(JsonValue::String(token)) => Some(token),
                _ => None,
            },
            _ => None,
        }
    }

    /// rippled 3.5.0 2975524653 `PathRequest::needsUpdate`: a request
    /// serviced from the open view of ledger N is serviced once more when
    /// ledger N closes, then not again until the ledger advances.
    #[test]
    fn update_all_reservices_an_open_view_once_it_closes() {
        let source = Source::default();
        let manager = manager_with_request(&source, 10);
        assert_eq!(source.calls.get(), 1);

        assert_eq!(
            manager.update_all(&source, 11, true).expect("open").len(),
            1
        );
        assert_eq!(
            manager.update_all(&source, 11, true).expect("open").len(),
            0
        );
        assert_eq!(
            manager
                .update_all(&source, 11, false)
                .expect("closed")
                .len(),
            1
        );
        assert_eq!(
            manager
                .update_all(&source, 11, false)
                .expect("closed")
                .len(),
            0
        );
        assert_eq!(
            manager.update_all(&source, 11, true).expect("open").len(),
            0
        );
        assert_eq!(
            manager.update_all(&source, 10, false).expect("old").len(),
            0
        );
        assert_eq!(
            manager.update_all(&source, 12, false).expect("next").len(),
            1
        );
        assert_eq!(source.calls.get(), 4);
    }

    /// rippled 3.5.0 2975524653 `forceUpdateAll`: after an order book
    /// rebuild a request is recomputed even at an already serviced, or an
    /// older, ledger, and the serviced index never moves back.
    #[test]
    fn force_update_all_recomputes_at_the_serviced_ledger() {
        let source = Source::default();
        let manager = manager_with_request(&source, 10);
        assert_eq!(
            manager.update_all(&source, 12, false).expect("next").len(),
            1
        );
        assert_eq!(
            manager.update_all(&source, 12, false).expect("same").len(),
            0
        );

        manager.force_update_all();
        assert_eq!(
            manager
                .update_all(&source, 12, false)
                .expect("forced")
                .len(),
            1
        );
        assert_eq!(
            manager.update_all(&source, 12, false).expect("same").len(),
            0
        );

        manager.force_update_all();
        assert_eq!(
            manager.update_all(&source, 11, true).expect("older").len(),
            1
        );
        // The older open view did not move the index back or mark it open.
        assert_eq!(
            manager.update_all(&source, 12, false).expect("same").len(),
            0
        );
    }

    /// rippled 3.5.0 ee94aee6cf `PathRequest::doUpdate`: an exception in the
    /// path search makes the status `rpcINTERNAL` instead of unwinding out
    /// of the update pass, and the request stays registered.
    #[test]
    fn a_panicking_path_search_reports_internal_and_keeps_the_request() {
        let source = Source::default();
        source.panic.set(true);
        let session = Session::default();
        let manager = PathRequestManager::new();
        let created = manager
            .make_path_request(&session, &source, 10, &params())
            .expect("a failed search still registers the request");
        assert_eq!(error_token(&created), Some("internal"));
        assert_eq!(manager.request_count(), 1);

        let updates = manager.update_all(&source, 11, false).expect("update");
        assert_eq!(updates.len(), 1);
        assert_eq!(error_token(&updates[0].1), Some("internal"));

        source.panic.set(false);
        let updates = manager.update_all(&source, 12, false).expect("update");
        assert_eq!(error_token(&updates[0].1), None);
        assert_eq!(
            error_token(&manager.status_request(&session).expect("status")),
            None
        );
    }
}
