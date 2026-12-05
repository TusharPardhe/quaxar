//! Path request owner aligned with the reference implementation.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use protocol::JsonValue;

use super::path_request::PathRequest;
use super::pathfinder::PathFinderSource;
use quaxar_core::{RpcErrorCode, Status};

/// Where a `path_find` subscription's updates go (rippled's `InfoSub` as
/// `PathRequest::getSubscriber` sees it).
pub trait PathFindSink: Send + Sync {
    /// rippled `getSubscriber`: the subscriber is still connected and its
    /// current request is `request_id`. A request whose subscriber is gone or
    /// has moved on is aborted and dropped.
    fn is_subscribed(&self, request_id: u64) -> bool;
    /// rippled `InfoSub::send(update, false)`.
    fn send(&self, update: &JsonValue);
}

pub trait PathFindSession {
    fn session_id(&self) -> u64;
    fn api_version(&self) -> u32;
    fn set_api_version(&self, api_version: u32);
    fn current_path_request_id(&self) -> Option<u64>;
    fn set_current_path_request_id(&self, request_id: Option<u64>);
    /// The subscriber that receives this session's `path_find` updates. A
    /// session without one gets the create reply only, and its request is
    /// dropped on the next update pass.
    fn path_find_sink(&self) -> Option<Arc<dyn PathFindSink>> {
        None
    }
}

struct RequestEntry {
    request: Arc<Mutex<PathRequest>>,
    sink: Option<Arc<dyn PathFindSink>>,
}

impl std::fmt::Debug for RequestEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RequestEntry")
            .field("subscribed", &self.sink.is_some())
            .finish()
    }
}

#[derive(Debug, Default)]
pub struct PathRequestManager {
    next_request_id: AtomicU64,
    requests: Mutex<BTreeMap<u64, RequestEntry>>,
}

/// A request's update after an `update_all` pass sent it.
pub type PathFindUpdate = (u64, JsonValue);

fn lock_request(request: &Mutex<PathRequest>) -> std::sync::MutexGuard<'_, PathRequest> {
    request
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn status_json(status: Status) -> JsonValue {
    let mut value = JsonValue::Object(BTreeMap::new());
    status.inject(&mut value);
    value
}

/// rippled `PathRequest::doUpdate` builds a fresh status object: source and
/// destination, `full_reply`, `id` and `alternatives`, with no ledger fields
/// (those are only in the create status `isValid` builds). `updateAll` adds
/// `type: path_find`.
fn update_message(mut update: JsonValue) -> JsonValue {
    if let JsonValue::Object(object) = &mut update {
        object.remove("ledger_hash");
        object.remove("ledger_index");
        object.remove("validated");
        object.insert("type".to_owned(), JsonValue::String("path_find".to_owned()));
    }
    update
}

impl PathRequestManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn next_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn insert(&self, request_id: u64, request: PathRequest, sink: Option<Arc<dyn PathFindSink>>) {
        self.requests
            .lock()
            .expect("path request manager mutex poisoned")
            .insert(
                request_id,
                RequestEntry {
                    request: Arc::new(Mutex::new(request)),
                    sink,
                },
            );
    }

    /// rippled `makePathRequest`. The caller then calls
    /// `LedgerMaster::newPathRequest` (in quaxar, the server's path-find
    /// hook) so an update job services the request.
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
        self.insert(request_id, request, session.path_find_sink());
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
        // quaxar answers ripple_path_find from the create search, so the
        // request has no subscriber and the next update pass drops it.
        self.insert(request_id, request, None);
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

    fn request(&self, request_id: u64) -> Option<Arc<Mutex<PathRequest>>> {
        self.requests
            .lock()
            .expect("path request manager mutex poisoned")
            .get(&request_id)
            .map(|entry| Arc::clone(&entry.request))
    }

    pub fn close_request<Session: PathFindSession + ?Sized>(
        &self,
        session: &Session,
    ) -> Result<JsonValue, Status> {
        let Some(request_id) = session.current_path_request_id() else {
            return Err(Status::new(RpcErrorCode::NoPathRequest));
        };
        let entry = self
            .requests
            .lock()
            .expect("path request manager mutex poisoned")
            .remove(&request_id)
            .ok_or_else(|| Status::new(RpcErrorCode::NoPathRequest))?;
        let response = lock_request(&entry.request).close();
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
        self.request(request_id)
            .map(|request| lock_request(&request).status())
            .ok_or_else(|| Status::new(RpcErrorCode::NoPathRequest))
    }

    /// The requests in rippled's `requests_` order: unserviced requests
    /// before serviced ones (`insertPathRequest`), oldest first in each.
    fn snapshot(&self) -> Vec<(u64, Arc<Mutex<PathRequest>>, Option<Arc<dyn PathFindSink>>)> {
        let requests = self
            .requests
            .lock()
            .expect("path request manager mutex poisoned");
        let mut snapshot = requests
            .iter()
            .map(|(id, entry)| (*id, Arc::clone(&entry.request), entry.sink.clone()))
            .collect::<Vec<_>>();
        drop(requests);
        snapshot.sort_by_key(|(id, request, _)| (!lock_request(request).is_new(), *id));
        snapshot
    }

    /// rippled `PathRequestManager::updateAll`, for the ledger `source`
    /// searches. `is_open_view` is that ledger's `ReadView::open()`: since
    /// rippled 3.5.0 (2975524653) a request serviced from an open view is
    /// serviced once more when that ledger closes.
    ///
    /// Each request that needs an update gets a full reply, tagged
    /// `type: path_find`, sent to its subscriber. A request whose subscriber
    /// is gone is dropped. `is_new_path_request` is
    /// `LedgerMaster::isNewPathRequest`: a request created during the pass
    /// interrupts it, and a pass that handled only new requests is followed
    /// by one over all of them. Returns the updates sent.
    pub fn update_all<S: PathFinderSource + ?Sized>(
        &self,
        source: &S,
        ledger_index: u32,
        is_open_view: bool,
        is_new_path_request: &dyn Fn() -> bool,
        is_stopping: &dyn Fn() -> bool,
    ) -> Vec<PathFindUpdate> {
        let mut sent = Vec::new();
        let mut new_requests = is_new_path_request();
        loop {
            let mut must_break = false;
            for (request_id, request, sink) in self.snapshot() {
                if is_stopping() {
                    break;
                }
                let mut remove = true;
                {
                    let mut request = lock_request(&request);
                    if !request.needs_update(new_requests, ledger_index, is_open_view) {
                        remove = false;
                    } else if let Some(sink) = sink.filter(|sink| sink.is_subscribed(request_id)) {
                        let legacy = request.is_legacy();
                        let update = request
                            .update(source, ledger_index, true, legacy)
                            .unwrap_or_else(status_json);
                        let update = update_message(update);
                        if sink.is_subscribed(request_id) {
                            sink.send(&update);
                            sent.push((request_id, update));
                            remove = false;
                        }
                    }
                }
                if remove {
                    self.requests
                        .lock()
                        .expect("path request manager mutex poisoned")
                        .remove(&request_id);
                }
                must_break = !new_requests && is_new_path_request();
                if must_break {
                    break;
                }
            }

            if must_break {
                // A new request came in while working.
                new_requests = true;
            } else if new_requests {
                // Only new requests were handled, so one more pass is due.
                new_requests = is_new_path_request();
            } else {
                new_requests = is_new_path_request();
                if !new_requests {
                    break;
                }
            }
            if self.request_count() == 0 || is_stopping() {
                break;
            }
        }
        sent
    }

    /// rippled 3.5.0 `PathRequestManager::forceUpdateAll` (2975524653): after
    /// an order book rebuild every request is recomputed on the next
    /// `update_all`, even if the ledger has not advanced.
    pub fn force_update_all(&self) {
        let requests = self
            .requests
            .lock()
            .expect("path request manager mutex poisoned")
            .values()
            .map(|entry| Arc::clone(&entry.request))
            .collect::<Vec<_>>();
        for request in requests {
            lock_request(&request).force_update();
        }
    }

    /// rippled `PathRequestManager::requestsPending`.
    pub fn requests_pending(&self) -> bool {
        self.request_count() != 0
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
    use std::sync::atomic::AtomicBool;

    use protocol::{Asset, STPathSet};

    use super::*;
    use crate::paths::{PathFinderRequest, PathFinderResult};

    #[derive(Default)]
    struct Sink {
        current: Mutex<Option<u64>>,
        gone: AtomicBool,
        sent: Mutex<Vec<JsonValue>>,
    }

    impl PathFindSink for Sink {
        fn is_subscribed(&self, request_id: u64) -> bool {
            !self.gone.load(Ordering::Relaxed)
                && *self.current.lock().expect("current") == Some(request_id)
        }
        fn send(&self, update: &JsonValue) {
            self.sent.lock().expect("sent").push(update.clone());
        }
    }

    #[derive(Default)]
    struct Session {
        sink: Arc<Sink>,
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
            *self.sink.current.lock().expect("current")
        }
        fn set_current_path_request_id(&self, request_id: Option<u64>) {
            *self.sink.current.lock().expect("current") = request_id;
        }
        fn path_find_sink(&self) -> Option<Arc<dyn PathFindSink>> {
            Some(Arc::clone(&self.sink) as Arc<dyn PathFindSink>)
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
            let mut result = PathFinderResult::alternatives(JsonValue::Array(Vec::new()));
            result.ledger_index = Some(9);
            result.ledger_hash = Some("AB".to_owned());
            Ok(result)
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
            ("id".to_owned(), JsonValue::Unsigned(7)),
        ]))
    }

    fn no_new() -> bool {
        false
    }

    fn not_stopping() -> bool {
        false
    }

    fn update(manager: &PathRequestManager, source: &Source, index: u32, open: bool) -> usize {
        manager
            .update_all(source, index, open, &no_new, &not_stopping)
            .len()
    }

    fn manager_with_request(source: &Source, ledger_index: u32) -> (PathRequestManager, Session) {
        let manager = PathRequestManager::new();
        let session = Session::default();
        manager
            .make_path_request(&session, source, ledger_index, &params())
            .expect("create");
        (manager, session)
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

    /// rippled doCreate leaves `lastIndex_` at 0, so the first updateAll at
    /// the create ledger sends the first full reply, shaped as rippled's
    /// update: `type: path_find`, `full_reply: true`, the client `id`, and no
    /// ledger fields.
    #[test]
    fn first_update_pushes_a_full_reply_in_the_rippled_shape() {
        let source = Source::default();
        let (manager, session) = manager_with_request(&source, 10);
        assert_eq!(update(&manager, &source, 10, false), 1);
        let sent = session.sink.sent.lock().expect("sent").clone();
        assert_eq!(sent.len(), 1);
        let JsonValue::Object(message) = &sent[0] else {
            panic!("object");
        };
        assert_eq!(
            message.get("type"),
            Some(&JsonValue::String("path_find".to_owned()))
        );
        assert_eq!(message.get("full_reply"), Some(&JsonValue::Bool(true)));
        assert_eq!(message.get("id"), Some(&JsonValue::Unsigned(7)));
        assert!(message.contains_key("alternatives"));
        assert!(!message.contains_key("ledger_index"));
        assert!(!message.contains_key("ledger_hash"));
        assert_eq!(update(&manager, &source, 10, false), 0);
    }

    /// rippled 3.5.0 2975524653 `PathRequest::needsUpdate`: a request
    /// serviced from the open view of ledger N is serviced once more when
    /// ledger N closes, then not again until the ledger advances.
    #[test]
    fn update_all_reservices_an_open_view_once_it_closes() {
        let source = Source::default();
        let (manager, _session) = manager_with_request(&source, 10);
        assert_eq!(source.calls.get(), 1);

        assert_eq!(update(&manager, &source, 11, true), 1);
        assert_eq!(update(&manager, &source, 11, true), 0);
        assert_eq!(update(&manager, &source, 11, false), 1);
        assert_eq!(update(&manager, &source, 11, false), 0);
        assert_eq!(update(&manager, &source, 11, true), 0);
        assert_eq!(update(&manager, &source, 10, false), 0);
        assert_eq!(update(&manager, &source, 12, false), 1);
        assert_eq!(source.calls.get(), 4);
    }

    /// rippled 3.5.0 2975524653 `forceUpdateAll`: after an order book
    /// rebuild a request is recomputed even at an already serviced, or an
    /// older, ledger, and the serviced index never moves back.
    #[test]
    fn force_update_all_recomputes_at_the_serviced_ledger() {
        let source = Source::default();
        let (manager, _session) = manager_with_request(&source, 10);
        assert_eq!(update(&manager, &source, 12, false), 1);
        assert_eq!(update(&manager, &source, 12, false), 0);

        manager.force_update_all();
        assert_eq!(update(&manager, &source, 12, false), 1);
        assert_eq!(update(&manager, &source, 12, false), 0);

        manager.force_update_all();
        assert_eq!(update(&manager, &source, 11, true), 1);
        // The older open view did not move the index back or mark it open.
        assert_eq!(update(&manager, &source, 12, false), 0);
    }

    /// rippled `getSubscriber`: a request whose subscriber disconnected, or
    /// that the subscriber replaced with a newer request, is aborted and
    /// removed on the next pass.
    #[test]
    fn a_request_without_a_live_subscriber_is_dropped() {
        let source = Source::default();
        let (manager, session) = manager_with_request(&source, 10);
        session.sink.gone.store(true, Ordering::Relaxed);
        assert_eq!(update(&manager, &source, 11, false), 0);
        assert_eq!(manager.request_count(), 0);

        let (manager, session) = manager_with_request(&source, 10);
        manager
            .make_path_request(&session, &source, 10, &params())
            .expect("second create replaces the first");
        assert_eq!(manager.request_count(), 2);
        assert_eq!(update(&manager, &source, 11, false), 1);
        assert_eq!(manager.request_count(), 1);
    }

    /// rippled updateAll: a pass over new requests only (`newOnly`) skips a
    /// request already serviced, and is followed by a pass over all of them.
    #[test]
    fn a_new_request_pass_services_new_requests_first() {
        let source = Source::default();
        let (manager, _old) = manager_with_request(&source, 10);
        assert_eq!(update(&manager, &source, 10, false), 1);
        let fresh = Session::default();
        manager
            .make_path_request(&fresh, &source, 10, &params())
            .expect("create");
        let flag = AtomicBool::new(true);
        let is_new = || flag.swap(false, Ordering::Relaxed);
        let sent = manager.update_all(&source, 11, false, &is_new, &not_stopping);
        // The new request first, then the old one in the follow-up pass.
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, 2);
        assert_eq!(sent[1].0, 1);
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

        let updates = manager.update_all(&source, 11, false, &no_new, &not_stopping);
        assert_eq!(updates.len(), 1);
        assert_eq!(error_token(&updates[0].1), Some("internal"));

        source.panic.set(false);
        let updates = manager.update_all(&source, 12, false, &no_new, &not_stopping);
        assert_eq!(error_token(&updates[0].1), None);
        assert_eq!(
            error_token(&manager.status_request(&session).expect("status")),
            None
        );
    }
}
