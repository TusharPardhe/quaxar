use std::any::Any;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::ws::{Message, Utf8Bytes};
use http::{HeaderMap, Method, Request, Uri, Version};
use protocol::{AccountID, Book, JsonValue, MPTID};
use rpc::RpcRole;
use tokio::sync::mpsc::error::{SendError, TrySendError};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::subscriptions::{
    RoutedEvent, StreamKind, SubscriptionEvent, SubscriptionManager, exceeds_subscription_cap,
};

/// rippled `NetworkOPsImp::SubAccountHistoryIndex`, the forward part: the
/// state one connection keeps for one `account_history_tx_stream`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountHistoryIndex {
    /// Transactions in this ledger and earlier are history, not stream. Zero
    /// until a validated ledger is known (rippled `kickoffAccountHistory`).
    pub separation_ledger_seq: u32,
    /// `account_history_tx_index` of the next streamed transaction.
    pub forward_tx_index: u32,
    /// The account existed at the separation ledger, so its first transaction
    /// is in history (rippled `haveHistorical`).
    pub have_historical: bool,
}

/// One connection's account, real-time account, account history, order book
/// and MPT issuance subscriptions (rippled `InfoSub::normalSubscriptions_`,
/// `realTimeSubscriptions_`, `accountHistorySubscriptions_`,
/// `bookSubscriptions_` and `mptSubscriptions_`).
///
/// The sets use std's randomly seeded SipHash, so client-chosen keys cannot
/// force collisions (rippled 3.5.0 moved these sets to `HardenedHashSet`).
#[derive(Debug, Default)]
pub struct ConnectionSubscriptions {
    normal: HashSet<AccountID>,
    real_time: HashSet<AccountID>,
    history: HashMap<AccountID, AccountHistoryIndex>,
    books: HashSet<Book>,
    mpts: HashSet<MPTID>,
}

impl ConnectionSubscriptions {
    /// rippled `InfoSub::subscriptionCount`.
    pub fn count(&self) -> usize {
        self.normal.len()
            + self.real_time.len()
            + self.history.len()
            + self.mpts.len()
            + self.books.len()
    }

    fn is_empty(&self) -> bool {
        self.count() == 0
    }

    /// The messages one routed transaction produces for this connection, in
    /// rippled's order: `pubBookTransaction`, `pubAccountTransaction` (account
    /// subscribers, then account history), `pubMPTTransaction`. Each
    /// publisher sends at most once per connection, so a connection
    /// subscribed both to an affected book and to an affected account gets
    /// the message twice, as in rippled.
    fn deliveries(&mut self, event: &RoutedEvent) -> Vec<Utf8Bytes> {
        let mut out = Vec::new();
        let payload = || Utf8Bytes::try_from(event.payload.clone()).ok();
        if !event.validated {
            // pubProposedAccountTransaction: real-time account subscribers only.
            if event.accounts.iter().any(|a| self.real_time.contains(a)) {
                out.extend(payload());
            }
            return out;
        }
        if event.books.iter().any(|book| self.books.contains(book)) {
            out.extend(payload());
        }
        if event
            .accounts
            .iter()
            .any(|a| self.real_time.contains(a) || self.normal.contains(a))
        {
            out.extend(payload());
        }
        for account in &event.accounts {
            let Some(index) = self.history.get_mut(account) else {
                continue;
            };
            if index.separation_ledger_seq == 0 {
                // rippled kickoffAccountHistory: the first published ledger
                // becomes the separation ledger. Its transactions are history.
                index.separation_ledger_seq = event.ledger_seq;
            }
            if event.ledger_seq <= index.separation_ledger_seq {
                continue;
            }
            let mut message = event.json.clone();
            if let JsonValue::Object(object) = &mut message {
                if event.last_in_ledger {
                    object.insert("account_history_boundary".to_owned(), JsonValue::Bool(true));
                }
                if index.forward_tx_index == 0 && !index.have_historical {
                    object.insert("account_history_tx_first".to_owned(), JsonValue::Bool(true));
                }
                object.insert(
                    "account_history_tx_index".to_owned(),
                    JsonValue::Unsigned(u64::from(index.forward_tx_index)),
                );
            }
            index.forward_tx_index = index.forward_tx_index.wrapping_add(1);
            out.push(Utf8Bytes::from(
                sonic_rs::to_string(&message).unwrap_or_default(),
            ));
        }
        if event.mpt_ids.iter().any(|id| self.mpts.contains(id)) {
            out.extend(payload());
        }
        out
    }
}

#[derive(Debug, Default)]
struct WsRpcState {
    api_version: u32,
    path_request_id: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct RequestMetadata {
    pub remote_addr: SocketAddr,
    pub local_addr: Option<SocketAddr>,
    pub headers: HeaderMap,
    pub method: Method,
    pub uri: Uri,
    pub version: Version,
    pub keep_alive: bool,
    pub role: RpcRole,
    pub user: String,
    pub forwarded_for: String,
    pub api_version: u32,
    pub unlimited: bool,
    pub is_websocket: bool,
}

impl RequestMetadata {
    pub fn new(remote_addr: SocketAddr, request: &Request<Body>) -> Self {
        Self::from_parts(
            remote_addr,
            request.headers().clone(),
            request.method().clone(),
            request.uri().clone(),
            request.version(),
        )
    }

    /// Metadata for a request whose body has already been consumed by the
    /// router. Equivalent to `new` over a default (`GET / HTTP/1.1`) request
    /// carrying `headers`, without building and cloning a throwaway request.
    pub fn from_headers(remote_addr: SocketAddr, headers: &HeaderMap) -> Self {
        Self::from_parts(
            remote_addr,
            headers.clone(),
            Method::GET,
            Uri::from_static("/"),
            Version::HTTP_11,
        )
    }

    fn from_parts(
        remote_addr: SocketAddr,
        headers: HeaderMap,
        method: Method,
        uri: Uri,
        version: Version,
    ) -> Self {
        let keep_alive = headers
            .get(http::header::CONNECTION)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("keep-alive"))
            || version >= Version::HTTP_11;

        Self {
            remote_addr,
            local_addr: None,
            headers,
            method,
            uri,
            version,
            keep_alive,
            role: RpcRole::Guest,
            user: String::new(),
            forwarded_for: String::new(),
            api_version: 1,
            unlimited: false,
            is_websocket: false,
        }
    }

    pub fn request_headers(&self) -> BTreeMap<String, String> {
        self.headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|text| (name.as_str().to_owned(), text.to_owned()))
            })
            .collect()
    }
}

pub struct Session {
    request: Request<Body>,
    metadata: RequestMetadata,
}

impl Session {
    pub fn new(request: Request<Body>, metadata: RequestMetadata) -> Self {
        Self { request, metadata }
    }

    pub fn request(&self) -> &Request<Body> {
        &self.request
    }

    pub fn metadata(&self) -> &RequestMetadata {
        &self.metadata
    }

    pub fn into_parts(self) -> (Request<Body>, RequestMetadata) {
        (self.request, self.metadata)
    }
}

pub struct WSSession {
    id: u64,
    metadata: RequestMetadata,
    sender: mpsc::Sender<Message>,
    /// Cancelled when the bounded egress queue overflows or a subscription
    /// falls behind; the connection is then closed (rippled closes slow
    /// clients rather than silently dropping messages).
    too_slow: CancellationToken,
    subscriptions: Arc<SubscriptionManager>,
    tasks: Mutex<HashMap<StreamKind, Vec<JoinHandle<()>>>>,
    /// The account, book, account history and MPT subscriptions, shared with
    /// the routed delivery task.
    routed_subscriptions: Arc<Mutex<ConnectionSubscriptions>>,
    routed_task: Mutex<Option<JoinHandle<()>>>,
    app_defined: Mutex<Option<Arc<dyn Any + Send + Sync>>>,
    rpc_state: Arc<Mutex<WsRpcState>>,
}

/// Enqueue without waiting; a full queue marks the client as too slow.
fn enqueue(
    sender: &mpsc::Sender<Message>,
    too_slow: &CancellationToken,
    message: Message,
) -> Result<(), SendError<Message>> {
    match sender.try_send(message) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(message)) => {
            too_slow.cancel();
            Err(SendError(message))
        }
        Err(TrySendError::Closed(message)) => Err(SendError(message)),
    }
}

impl WSSession {
    pub fn new(
        id: u64,
        metadata: RequestMetadata,
        sender: mpsc::Sender<Message>,
        subscriptions: Arc<SubscriptionManager>,
    ) -> Self {
        Self {
            id,
            metadata,
            sender,
            too_slow: CancellationToken::new(),
            subscriptions,
            tasks: Mutex::new(HashMap::new()),
            routed_subscriptions: Arc::new(Mutex::new(ConnectionSubscriptions::default())),
            routed_task: Mutex::new(None),
            app_defined: Mutex::new(None),
            rpc_state: Arc::new(Mutex::new(WsRpcState::default())),
        }
    }

    /// Token cancelled when this client can no longer keep up.
    pub fn too_slow_token(&self) -> CancellationToken {
        self.too_slow.clone()
    }

    pub fn is_too_slow(&self) -> bool {
        self.too_slow.is_cancelled()
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn request(&self) -> &RequestMetadata {
        &self.metadata
    }

    pub fn remote_endpoint(&self) -> SocketAddr {
        self.metadata.remote_addr
    }

    pub fn send_text(&self, text: impl Into<String>) -> Result<(), SendError<Message>> {
        enqueue(
            &self.sender,
            &self.too_slow,
            Message::Text(text.into().into()),
        )
    }

    /// Enqueue an RPC reply, waiting for egress capacity (backpressure on
    /// this connection's request loop) instead of disconnecting when the
    /// queue is momentarily full of subscription events.
    pub async fn send_reply(&self, text: String) -> Result<(), SendError<Message>> {
        let message = Message::Text(text.into());
        tokio::select! {
            biased;
            _ = self.too_slow.cancelled() => Err(SendError(Message::Close(None))),
            sent = self.sender.send(message) => sent,
        }
    }

    pub fn send_json(&self, value: &JsonValue) -> Result<(), SendError<Message>> {
        // Serialize the protocol tree directly (sorted keys, same bytes as
        // converting to serde_json::Value first).
        let text = sonic_rs::to_string(value).unwrap_or_default();
        enqueue(&self.sender, &self.too_slow, Message::Text(text.into()))
    }

    pub fn close(&self) -> Result<(), SendError<Message>> {
        enqueue(&self.sender, &self.too_slow, Message::Close(None))
    }

    /// Queue a close frame with `code` and `reason` (rippled
    /// `WSSession::close({code, reason})`), waiting for egress capacity.
    pub async fn close_with(&self, code: u16, reason: &str) -> Result<(), SendError<Message>> {
        let frame = axum::extract::ws::CloseFrame {
            code,
            reason: reason.to_owned().into(),
        };
        self.sender.send(Message::Close(Some(frame))).await
    }

    pub fn set_app_defined(&self, value: Arc<dyn Any + Send + Sync>) {
        *self.app_defined.lock().expect("app_defined mutex poisoned") = Some(value);
    }

    pub fn app_defined(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.app_defined
            .lock()
            .expect("app_defined mutex poisoned")
            .clone()
    }

    pub fn subscribe_stream(&self, stream: StreamKind) {
        let mut rx = self.subscriptions.subscribe(stream);
        let sender = self.sender.clone();
        let too_slow = self.too_slow.clone();
        let handle = tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(SubscriptionEvent { payload, .. }) => {
                        let Ok(text) = Utf8Bytes::try_from(payload) else {
                            continue;
                        };
                        // Wait for egress capacity: a ledger close publishes
                        // every transaction back-to-back, far faster than a
                        // healthy client drains, so the shared broadcast ring
                        // absorbs the burst. A client that falls a whole ring
                        // behind is disconnected below (Lagged).
                        tokio::select! {
                            biased;
                            _ = too_slow.cancelled() => break,
                            sent = sender.send(Message::Text(text)) => {
                                if sent.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    // Falling behind the publisher would leave a silent gap in
                    // the stream; treat it like an egress overflow instead.
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        too_slow.cancel();
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        self.tasks
            .lock()
            .expect("tasks mutex poisoned")
            .entry(stream)
            .or_default()
            .push(handle);
    }

    pub fn unsubscribe_stream(&self, stream: StreamKind) {
        if let Some(handles) = self
            .tasks
            .lock()
            .expect("tasks mutex poisoned")
            .remove(&stream)
        {
            for handle in handles {
                handle.abort();
            }
        }
    }

    /// rippled `InfoSub::totalSubscriptionCount`.
    pub fn total_subscription_count(&self) -> usize {
        self.routed().count()
    }

    fn routed(&self) -> std::sync::MutexGuard<'_, ConnectionSubscriptions> {
        self.routed_subscriptions
            .lock()
            .expect("routed subscriptions mutex poisoned")
    }

    /// rippled `InfoSub::tryReserveAccountSubscriptions` followed by
    /// `NetworkOPs::subAccount` for both sets: under one lock, count the
    /// net-new accounts of both sets together, check them against `cap`, and
    /// insert all of them or nothing.
    pub fn try_subscribe_accounts(
        &self,
        proposed: &HashSet<AccountID>,
        normal: &HashSet<AccountID>,
        cap: usize,
    ) -> bool {
        {
            let mut held = self.routed();
            let fresh = proposed
                .iter()
                .filter(|id| !held.real_time.contains(*id))
                .count()
                + normal
                    .iter()
                    .filter(|id| !held.normal.contains(*id))
                    .count();
            if exceeds_subscription_cap(held.count(), fresh, cap) {
                return false;
            }
            held.real_time.extend(proposed.iter().copied());
            held.normal.extend(normal.iter().copied());
        }
        self.ensure_routed_delivery_task();
        true
    }

    /// rippled `NetworkOPs::unsubAccount`.
    pub fn unsubscribe_accounts(&self, accounts: &HashSet<AccountID>, real_time: bool) {
        {
            let mut held = self.routed();
            let set = if real_time {
                &mut held.real_time
            } else {
                &mut held.normal
            };
            for account in accounts {
                set.remove(account);
            }
        }
        self.release_routed_task_if_idle();
    }

    /// rippled `InfoSub::tryReserveMPTSubscriptions` followed by
    /// `NetworkOPs::subMPT`: under one lock, charge only net-new issuances
    /// against `cap` and insert all of them, or record nothing.
    pub fn try_subscribe_mpts(&self, mpt_ids: &HashSet<MPTID>, cap: usize) -> bool {
        {
            let mut held = self.routed();
            let fresh = mpt_ids.iter().filter(|id| !held.mpts.contains(*id)).count();
            if exceeds_subscription_cap(held.count(), fresh, cap) {
                return false;
            }
            held.mpts.extend(mpt_ids.iter().copied());
        }
        self.ensure_routed_delivery_task();
        true
    }

    /// rippled `NetworkOPs::unsubMPT`.
    pub fn unsubscribe_mpts(&self, mpt_ids: &HashSet<MPTID>) {
        {
            let mut held = self.routed();
            for id in mpt_ids {
                held.mpts.remove(id);
            }
        }
        self.release_routed_task_if_idle();
    }

    /// rippled `InfoSub::tryReserveBookSubscriptions` followed by
    /// `NetworkOPs::subBook` for each book (06ab08fc9d): the net-new books
    /// are checked against `cap` together with every other subscription, and
    /// all are inserted or none.
    pub fn try_subscribe_books(&self, books: &HashSet<Book>, cap: usize) -> bool {
        {
            let mut held = self.routed();
            let fresh = books
                .iter()
                .filter(|book| !held.books.contains(*book))
                .count();
            if exceeds_subscription_cap(held.count(), fresh, cap) {
                return false;
            }
            held.books.extend(books.iter().copied());
        }
        self.ensure_routed_delivery_task();
        true
    }

    /// rippled `NetworkOPs::unsubBook`; `false` when the book was not
    /// subscribed.
    pub fn unsubscribe_book(&self, book: &Book) -> bool {
        let removed = self.routed().books.remove(book);
        self.release_routed_task_if_idle();
        removed
    }

    /// rippled `InfoSub::hasAccountHistorySubscription`.
    pub fn has_account_history_subscription(&self, account: &AccountID) -> bool {
        self.routed().history.contains_key(account)
    }

    /// rippled `NetworkOPs::subAccountHistory`: `false` if this connection
    /// already streams `account` (rippled returns rpcINVALID_PARAMS).
    pub fn subscribe_account_history(
        &self,
        account: AccountID,
        index: AccountHistoryIndex,
    ) -> bool {
        {
            let mut held = self.routed();
            if held.history.contains_key(&account) {
                return false;
            }
            held.history.insert(account, index);
        }
        self.ensure_routed_delivery_task();
        true
    }

    /// rippled `NetworkOPs::unsubAccountHistory`. With `history_only` only the
    /// historical part stops, and quaxar streams no historical part, so the
    /// subscription is kept.
    pub fn unsubscribe_account_history(&self, account: &AccountID, history_only: bool) {
        if history_only {
            return;
        }
        self.routed().history.remove(account);
        self.release_routed_task_if_idle();
    }

    fn release_routed_task_if_idle(&self) {
        if !self.routed().is_empty() {
            return;
        }
        if let Some(handle) = self
            .routed_task
            .lock()
            .expect("routed task mutex poisoned")
            .take()
        {
            handle.abort();
        }
    }

    fn ensure_routed_delivery_task(&self) {
        let mut task = self.routed_task.lock().expect("routed task mutex poisoned");
        if task.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return;
        }
        let mut rx = self.subscriptions.subscribe_routed();
        let sender = self.sender.clone();
        let too_slow = self.too_slow.clone();
        let held = Arc::clone(&self.routed_subscriptions);
        *task = Some(tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        let messages = held
                            .lock()
                            .expect("routed subscriptions mutex poisoned")
                            .deliveries(&event);
                        for text in messages {
                            // Same egress policy as subscribe_stream.
                            tokio::select! {
                                biased;
                                _ = too_slow.cancelled() => return,
                                sent = sender.send(Message::Text(text)) => {
                                    if sent.is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        too_slow.cancel();
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }));
    }

    pub fn complete(&self) {
        if let Some(handle) = self
            .routed_task
            .lock()
            .expect("routed task mutex poisoned")
            .take()
        {
            handle.abort();
        }
        *self.routed() = ConnectionSubscriptions::default();
        let mut tasks = self.tasks.lock().expect("tasks mutex poisoned");
        for handles in tasks.values_mut() {
            for handle in handles.drain(..) {
                handle.abort();
            }
        }
        tasks.clear();
        let _ = self.close();
    }

    pub fn api_version(&self) -> u32 {
        self.rpc_state
            .lock()
            .expect("rpc state mutex poisoned")
            .api_version
    }

    pub fn set_api_version(&self, api_version: u32) {
        self.rpc_state
            .lock()
            .expect("rpc state mutex poisoned")
            .api_version = api_version;
    }

    pub fn path_request_id(&self) -> Option<u64> {
        self.rpc_state
            .lock()
            .expect("rpc state mutex poisoned")
            .path_request_id
    }

    pub fn set_path_request_id(&self, path_request_id: Option<u64>) {
        self.rpc_state
            .lock()
            .expect("rpc state mutex poisoned")
            .path_request_id = path_request_id;
    }
}

/// The `path_find` subscriber for one WebSocket connection (rippled
/// `WSInfoSub`). It holds the connection weakly: once the connection is
/// gone the request it carried is dropped on the next update pass.
struct WsPathFindSink {
    sender: mpsc::WeakSender<Message>,
    too_slow: CancellationToken,
    rpc_state: std::sync::Weak<Mutex<WsRpcState>>,
}

impl rpc::PathFindSink for WsPathFindSink {
    fn is_subscribed(&self, request_id: u64) -> bool {
        let Some(state) = self.rpc_state.upgrade() else {
            return false;
        };
        let current = state
            .lock()
            .expect("rpc state mutex poisoned")
            .path_request_id;
        current == Some(request_id) && self.sender.upgrade().is_some()
    }

    fn send(&self, update: &JsonValue) {
        let Some(sender) = self.sender.upgrade() else {
            return;
        };
        let text = sonic_rs::to_string(update).unwrap_or_default();
        let _ = enqueue(&sender, &self.too_slow, Message::Text(text.into()));
    }
}

impl rpc::PathFindSession for WSSession {
    fn path_find_sink(&self) -> Option<Arc<dyn rpc::PathFindSink>> {
        Some(Arc::new(WsPathFindSink {
            sender: self.sender.downgrade(),
            too_slow: self.too_slow.clone(),
            rpc_state: Arc::downgrade(&self.rpc_state),
        }))
    }

    fn session_id(&self) -> u64 {
        self.id()
    }

    fn api_version(&self) -> u32 {
        WSSession::api_version(self)
    }

    fn set_api_version(&self, api_version: u32) {
        WSSession::set_api_version(self, api_version);
    }

    fn current_path_request_id(&self) -> Option<u64> {
        WSSession::path_request_id(self)
    }

    fn set_current_path_request_id(&self, request_id: Option<u64>) {
        WSSession::set_path_request_id(self, request_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(
        capacity: usize,
        subscriptions: Arc<SubscriptionManager>,
    ) -> (WSSession, mpsc::Receiver<Message>) {
        let (sender, receiver) = mpsc::channel(capacity);
        let metadata =
            RequestMetadata::from_headers("127.0.0.1:1".parse().unwrap(), &HeaderMap::new());
        (WSSession::new(1, metadata, sender, subscriptions), receiver)
    }

    #[test]
    fn full_egress_queue_marks_client_too_slow_instead_of_growing() {
        let (session, _receiver) = session(2, Arc::new(SubscriptionManager::default()));
        assert!(session.send_text("a").is_ok());
        assert!(session.send_text("b").is_ok());
        assert!(!session.is_too_slow());
        assert!(session.send_text("c").is_err());
        assert!(session.is_too_slow());
    }

    #[test]
    fn from_headers_matches_default_request_metadata() {
        let mut headers = HeaderMap::new();
        headers.insert("x-user", "alice".parse().unwrap());
        let mut request = Request::new(Body::empty());
        *request.headers_mut() = headers.clone();
        let addr: SocketAddr = "10.0.0.1:5".parse().unwrap();
        let a = RequestMetadata::new(addr, &request);
        let b = RequestMetadata::from_headers(addr, &headers);
        assert_eq!(a.headers, b.headers);
        assert_eq!(a.method, b.method);
        assert_eq!(a.uri, b.uri);
        assert_eq!(a.version, b.version);
        assert_eq!(a.keep_alive, b.keep_alive);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn publish_burst_larger_than_egress_queue_is_delivered_in_order() {
        let subscriptions = Arc::new(SubscriptionManager::default());
        let (session, mut receiver) = session(8, subscriptions.clone());
        session.subscribe_stream(StreamKind::Transactions);
        tokio::task::yield_now().await;
        // A ledger-close-sized burst, far beyond the 8-frame egress queue.
        for i in 0..500_u64 {
            subscriptions.publish_json(StreamKind::Transactions, JsonValue::Unsigned(i));
        }
        for expected in 0..500_u64 {
            let message = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
                .await
                .expect("burst must drain")
                .expect("channel open");
            let Message::Text(text) = message else {
                panic!("text frame expected");
            };
            assert_eq!(text.as_str(), expected.to_string());
        }
        assert!(!session.is_too_slow());
    }

    #[tokio::test]
    async fn lagging_subscriber_is_disconnected_not_silently_skipped() {
        let subscriptions = Arc::new(SubscriptionManager::new(4));
        // Egress queue large enough that only the broadcast ring can lag.
        let (session, mut receiver) = session(1024, subscriptions.clone());
        session.subscribe_stream(StreamKind::Ledger);
        tokio::task::yield_now().await;
        // Publish faster than the forwarding task is scheduled.
        for i in 0..64 {
            subscriptions.publish_json(StreamKind::Ledger, JsonValue::Unsigned(i));
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            session.too_slow_token().cancelled(),
        )
        .await
        .expect("lagging subscriber must be flagged too slow");
        // Whatever was delivered is a gap-free prefix.
        let mut expected = 0;
        while let Ok(Message::Text(text)) = receiver.try_recv() {
            assert_eq!(text.as_str(), expected.to_string());
            expected += 1;
        }
    }
}
