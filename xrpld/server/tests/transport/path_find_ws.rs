//! `path_find create` over a real WebSocket session receives the update
//! stream rippled sends (rippled 2975524653 `PathRequestManager::updateAll`,
//! driven by `LedgerMaster::updatePaths` from `newPathRequest`, `doAdvance`
//! and `newOrderBookDB`).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use app::{ApplicationRoot, NetworkOpsOperatingMode, ServerPortSetup};
use futures::{SinkExt, StreamExt};
use ledger::{Fees, Ledger};
use serde_json::{Value, json};
use server::{BuiltinDispatcher, RpcServer, RpcServerPortPolicy, SubscriptionManager};
use tokio_tungstenite::tungstenite::Message;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn port() -> ServerPortSetup {
    ServerPortSetup {
        name: "port_ws".to_owned(),
        ip: "127.0.0.1".to_owned(),
        port: 5006,
        limit: 0,
        protocols: vec!["ws".to_owned()],
        user: String::new(),
        password: String::new(),
        admin_user: String::new(),
        admin_password: String::new(),
        ssl_key: String::new(),
        ssl_cert: String::new(),
        ssl_chain: String::new(),
        ssl_ciphers: String::new(),
        admin_nets_v4: Vec::new(),
        admin_nets_v6: Vec::new(),
        secure_gateway_nets_v4: Vec::new(),
        secure_gateway_nets_v6: Vec::new(),
        standalone_mode: false,
        send_queue_limit: 100,
    }
}

/// A closed ledger closing now, holding funded account roots.
fn funded_ledger(seq: u32, accounts: &[[u8; 20]]) -> Arc<Ledger> {
    use ledger::RawView;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after unix epoch")
        .as_secs();
    let close_time = u32::try_from(now - 946_684_800).expect("ripple time fits u32");
    let mut ledger = Ledger::from_ledger_seq_and_close_time(seq, close_time, false);
    ledger.set_fees(Fees {
        base: 10,
        reserve: 10_000_000,
        increment: 2_000_000,
    });
    for id in accounts {
        let account = protocol::AccountID::from_array(*id);
        let keylet = protocol::account_keylet(
            basics::base_uint::Uint160::from_slice(account.data()).expect("account width"),
        );
        let mut entry = protocol::STLedgerEntry::from_type_and_key(
            protocol::LedgerEntryType::AccountRoot,
            keylet.key,
        );
        entry.set_account_id(protocol::get_field_by_symbol("sfAccount"), account);
        entry.set_field_u32(protocol::get_field_by_symbol("sfSequence"), 1);
        entry.set_field_amount(
            protocol::get_field_by_symbol("sfBalance"),
            protocol::STAmount::new_native(1_000_000_000, false),
        );
        entry.set_field_u32(protocol::get_field_by_symbol("sfOwnerCount"), 0);
        entry.set_field_u32(protocol::get_field_by_symbol("sfFlags"), 0);
        ledger
            .raw_insert(Arc::new(entry))
            .expect("account root should insert");
    }
    ledger.set_accepted(close_time, ledger::LEDGER_DEFAULT_TIME_RESOLUTION, true);
    Arc::new(ledger)
}

struct Node {
    app: ApplicationRoot,
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.task.abort();
    }
}

const ACCOUNTS: [[u8; 20]; 2] = [[1; 20], [2; 20]];

/// The app and dispatcher wired as `ServerRuntime::from_application_root`
/// wires them: the registry's PathRequestManager, the per-ledger path search
/// and the `newPathRequest` hook.
async fn node() -> Node {
    let mut app = ApplicationRoot::new(1).expect("root shell should build");
    let _ = app.attach_default_ledger_master_runtime();
    app.set_network_ops_operating_mode(NetworkOpsOperatingMode::Tracking);
    app.set_need_network_ledger(false);
    app.set_status_rpc_current_ledger_index(Some(101));
    app.set_path_search_max(3);
    let ledger = funded_ledger(100, &ACCOUNTS);
    app.on_closed_ledger(Arc::clone(&ledger));
    let _ = app.on_validated_ledger(ledger);

    let manager = Arc::new(SubscriptionManager::new(64));
    let source = rpc::ApplicationServerInfo::new(
        rpc::OwnedApplicationServerInfo::from_application_root(&app),
    );
    let path_source: Arc<dyn rpc::PathFinderSource + Send + Sync> = Arc::new(source.clone());
    app.set_path_update_source(rpc::ledger_path_finder_source);
    let hook_app = app.clone();
    let dispatcher = BuiltinDispatcher::new(source, (*manager).clone())
        .with_path_find(app.path_request_manager(), path_source)
        .with_new_path_request(Arc::new(move || hook_app.new_path_request()));
    let policy = RpcServerPortPolicy::try_from(&port()).expect("port policy");
    let server = RpcServer::with_port_policy_and_subscriptions(dispatcher, policy, manager, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener should bind");
    let addr = listener.local_addr().expect("local addr");
    let task = tokio::spawn(async move {
        server.serve(listener).await.expect("server should run");
    });
    Node { app, addr, task }
}

async fn connect(node: &Node) -> Socket {
    tokio_tungstenite::connect_async(format!("ws://{}/", node.addr))
        .await
        .expect("websocket connects")
        .0
}

async fn next(socket: &mut Socket, wait: Duration) -> Option<Value> {
    match tokio::time::timeout(wait, socket.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => Some(serde_json::from_str(&text).expect("json")),
        _ => None,
    }
}

async fn send(socket: &mut Socket, request: Value) {
    socket
        .send(Message::text(request.to_string()))
        .await
        .expect("send");
}

/// The next `type: path_find` update, skipping anything else.
async fn next_update(socket: &mut Socket) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while let Some(wait) = deadline.checked_duration_since(tokio::time::Instant::now()) {
        let message = next(socket, wait).await?;
        if message["type"] == "path_find" {
            return Some(message);
        }
    }
    None
}

fn account(fill: u8) -> String {
    protocol::to_base58(protocol::AccountID::from_array([fill; 20]))
}

/// The update shape rippled sends: `PathRequest::doUpdate` with
/// `full_reply: true`, plus `type: path_find` from `updateAll`, carrying the
/// client's `id` and no ledger fields.
fn assert_rippled_update(update: &Value) {
    assert_eq!(update["type"], "path_find");
    assert_eq!(update["full_reply"], true);
    assert_eq!(update["id"], 42);
    assert_eq!(update["source_account"], account(1));
    assert_eq!(update["destination_account"], account(2));
    assert_eq!(update["destination_amount"], "1000000");
    assert!(update["alternatives"].is_array());
    assert!(update.get("ledger_index").is_none());
    assert!(update.get("ledger_hash").is_none());
    assert!(update.get("status").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn path_find_create_receives_updates_over_websocket() {
    let node = node().await;
    let mut ws = connect(&node).await;

    send(
        &mut ws,
        json!({
            "id": 42,
            "command": "path_find",
            "subcommand": "create",
            "source_account": account(1),
            "destination_account": account(2),
            "destination_amount": "1000000",
        }),
    )
    .await;

    // The create reply is the fast search; the first full reply follows from
    // the JtUpdatePf job newPathRequest scheduled.
    let reply = next(&mut ws, Duration::from_secs(5))
        .await
        .expect("create reply");
    assert_eq!(reply["status"], "success", "{reply}");
    assert_eq!(reply["result"]["full_reply"], false, "{reply}");
    let first = next_update(&mut ws).await.expect("first full reply");
    assert_rippled_update(&first);

    // Nothing more until something changes.
    assert!(next(&mut ws, Duration::from_millis(300)).await.is_none());

    // A new validated ledger (doAdvance's newPFWork("PthFindNewLed")).
    let ledger = funded_ledger(101, &ACCOUNTS);
    node.app.on_closed_ledger(Arc::clone(&ledger));
    let _ = node.app.on_validated_ledger(ledger);
    assert!(node.app.new_path_find_work("PthFindNewLed"));
    assert_rippled_update(&next_update(&mut ws).await.expect("update on new ledger"));

    // An order book rebuild (newOrderBookDB) forces an update at the
    // ledger already serviced.
    assert!(node.app.new_order_book_db());
    assert_rippled_update(&next_update(&mut ws).await.expect("update after rebuild"));

    // After close the subscription gets no more updates and the request is
    // dropped.
    send(
        &mut ws,
        json!({"id": 43, "command": "path_find", "subcommand": "close"}),
    )
    .await;
    let closed = next(&mut ws, Duration::from_secs(5))
        .await
        .expect("close reply");
    assert_eq!(closed["result"]["closed"], true, "{closed}");
    assert_eq!(node.app.path_request_manager().request_count(), 0);
    assert!(!node.app.new_order_book_db());
    assert!(next(&mut ws, Duration::from_millis(300)).await.is_none());
}

/// A subscriber that disconnects leaves no request behind: the next pass
/// finds its connection gone and drops it (rippled `getSubscriber`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnected_subscriber_is_dropped_on_the_next_pass() {
    let node = node().await;
    let mut ws = connect(&node).await;
    send(
        &mut ws,
        json!({
            "id": 42,
            "command": "path_find",
            "subcommand": "create",
            "source_account": account(1),
            "destination_account": account(2),
            "destination_amount": "1000000",
        }),
    )
    .await;
    let _ = next(&mut ws, Duration::from_secs(5)).await.expect("reply");
    let _ = next_update(&mut ws).await.expect("first full reply");
    assert_eq!(node.app.path_request_manager().request_count(), 1);
    drop(ws);

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while node.app.path_request_manager().request_count() != 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "request was not dropped"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = node.app.new_order_book_db();
    }
}
