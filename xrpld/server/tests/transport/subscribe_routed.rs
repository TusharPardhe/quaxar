//! `subscribe` over a real WebSocket session: accounts, accounts_proposed,
//! books, the per-connection cap, the admin-only account history stream and
//! the per-entry charge (rippled 3.5.0 Subscribe.cpp, NetworkOPs
//! pubAccountTransaction / pubProposedAccountTransaction /
//! pubBookTransaction).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use app::ApplicationRoot;
use app::ServerPortSetup;
use app::state::subscription_routing::{RoutedTransaction, RoutedTransactionSink};
use basics::chrono::ManualStopwatch;
use futures::{SinkExt, StreamExt};
use protocol::{AccountID, Book, Currency, Issue};
use rpc::resource::{NullCollector, NullJournal, ResourceManager};
use serde_json::{Value, json};
use server::{BuiltinDispatcher, RpcServer, RpcServerPortPolicy, SubscriptionManager};
use tokio_tungstenite::tungstenite::Message;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

fn port(admin: bool) -> ServerPortSetup {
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
        admin_nets_v4: if admin {
            vec!["127.0.0.0/8".parse().expect("loopback should parse")]
        } else {
            Vec::new()
        },
        admin_nets_v6: Vec::new(),
        secure_gateway_nets_v4: Vec::new(),
        secure_gateway_nets_v6: Vec::new(),
        standalone_mode: false,
        send_queue_limit: 100,
    }
}

struct Node {
    manager: Arc<SubscriptionManager>,
    resources: Arc<ResourceManager>,
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn node(admin: bool, cap: Option<usize>) -> Node {
    let app = ApplicationRoot::new(0).expect("root shell should build");
    let manager = Arc::new(SubscriptionManager::new(64));
    manager.set_max_subscriptions_per_connection(cap);
    let source = rpc::ApplicationServerInfo::new(
        rpc::OwnedApplicationServerInfo::from_application_root(&app),
    );
    let dispatcher = BuiltinDispatcher::new(source, (*manager).clone());
    let policy = RpcServerPortPolicy::try_from(&port(admin)).expect("port policy");
    // A frozen clock keeps balances exact.
    let resources = Arc::new(ResourceManager::new_with_clock(
        Arc::new(NullCollector),
        Arc::new(NullJournal),
        Arc::new(ManualStopwatch::new(Instant::now())),
    ));
    let server = RpcServer::with_port_policy_and_subscriptions(
        dispatcher,
        policy,
        Arc::clone(&manager),
        None,
    )
    .with_resource_manager(Arc::clone(&resources));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener should bind");
    let addr = listener.local_addr().expect("local addr");
    let task = tokio::spawn(async move {
        server.serve(listener).await.expect("server should run");
    });
    Node {
        manager,
        resources,
        addr,
        task,
    }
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

async fn call(socket: &mut Socket, request: Value) -> Value {
    socket
        .send(Message::text(request.to_string()))
        .await
        .expect("send");
    next(socket, Duration::from_secs(5))
        .await
        .expect("reply in time")
}

fn account(n: u8) -> AccountID {
    AccountID::from_array([n; 20])
}

fn usd_xrp_book() -> Book {
    let mut usd = Currency::zero();
    assert!(protocol::to_currency(&mut usd, "USD"));
    Book::new(
        Issue::new(usd, account(0xEE)),
        Issue::new(Currency::zero(), protocol::xrp_account()),
        None,
    )
}

fn transaction(
    validated: bool,
    accounts: &[AccountID],
    books: &[Book],
    seq: u32,
) -> RoutedTransaction {
    RoutedTransaction {
        validated,
        ledger_seq: seq,
        accounts: accounts.iter().copied().collect(),
        books: books.iter().copied().collect(),
        mpt_ids: Default::default(),
        last_in_ledger: false,
        event: server::to_protocol_json(json!({
            "type": "transaction",
            "validated": validated,
            "ledger_index": seq,
            "status": if validated { "closed" } else { "proposed" },
        })),
    }
}

/// Before rippled 3.5.0 was ported, `accounts`, `accounts_proposed` and
/// `books` were answered "subscribed" and nothing was ever delivered.
#[tokio::test]
async fn accounts_and_books_are_delivered_over_websocket() {
    let node = node(false, None).await;
    let mut ws = connect(&node).await;
    let alice = protocol::to_base58(account(1));
    let bob = protocol::to_base58(account(2));
    let reply = call(
        &mut ws,
        json!({
            "command": "subscribe",
            "id": 1,
            "accounts": [alice],
            "accounts_proposed": [bob],
            "books": [{
                "taker_pays": {"currency": "USD", "issuer": protocol::to_base58(account(0xEE))},
                "taker_gets": {"currency": "XRP"},
            }],
        }),
    )
    .await;
    assert_eq!(reply["status"], "success", "{reply}");
    assert_eq!(reply["result"], json!({}), "{reply}");
    tokio::time::sleep(Duration::from_millis(50)).await;

    let sink: &dyn RoutedTransactionSink = &*node.manager;
    assert!(sink.wanted());
    // Validated, affecting alice: one `transaction` message.
    sink.publish(transaction(true, &[account(1)], &[], 10));
    let message = next(&mut ws, Duration::from_secs(2))
        .await
        .expect("account message");
    assert_eq!(message["type"], "transaction");
    assert_eq!(message["ledger_index"], 10);
    // Proposed, mentioning alice (`accounts`): not delivered.
    sink.publish(transaction(false, &[account(1)], &[], 11));
    // Proposed, mentioning bob (`accounts_proposed`): delivered.
    sink.publish(transaction(false, &[account(2)], &[], 11));
    let message = next(&mut ws, Duration::from_secs(2))
        .await
        .expect("proposed message");
    assert_eq!(message["status"], "proposed");
    // A change in the subscribed book.
    sink.publish(transaction(true, &[account(9)], &[usd_xrp_book()], 12));
    let message = next(&mut ws, Duration::from_secs(2))
        .await
        .expect("book message");
    assert_eq!(message["ledger_index"], 12);
    // Unrelated.
    sink.publish(transaction(true, &[account(9)], &[], 13));
    assert!(next(&mut ws, Duration::from_millis(200)).await.is_none());

    let reply = call(
        &mut ws,
        json!({"command": "unsubscribe", "id": 2, "accounts": [alice]}),
    )
    .await;
    assert_eq!(reply["status"], "success", "{reply}");
    sink.publish(transaction(true, &[account(1)], &[], 14));
    assert!(next(&mut ws, Duration::from_millis(200)).await.is_none());
}

/// rippled 06ab08fc9d and 9a94a263a9: the cap covers books and accounts on
/// one connection, and a list is charged per 20 entries.
#[tokio::test]
async fn cap_and_list_charge_apply_over_websocket() {
    let node = node(false, Some(3)).await;
    let mut ws = connect(&node).await;
    let reply = call(
        &mut ws,
        json!({
            "command": "subscribe",
            "id": 1,
            "accounts": [protocol::to_base58(account(1)), protocol::to_base58(account(2))],
            "books": [{
                "taker_pays": {"currency": "USD", "issuer": protocol::to_base58(account(0xEE))},
                "taker_gets": {"currency": "XRP"},
                "both": true,
            }],
        }),
    )
    .await;
    assert_eq!(reply["status"], "error", "{reply}");
    assert_eq!(reply["error"], "invalidParams", "{reply}");
    assert_eq!(
        reply["error_message"], "Too many subscriptions for this connection.",
        "{reply}"
    );

    // 400 entries, all malformed: charged kFeeReferenceRpc * (1 + 400 / 20).
    let consumer = node
        .resources
        .new_inbound_endpoint(SocketAddr::new(LOCALHOST, 0));
    let before = consumer.balance();
    let reply = call(
        &mut ws,
        json!({"command": "subscribe", "id": 2, "accounts": vec!["x"; 400]}),
    )
    .await;
    assert_eq!(reply["error"], "actMalformed", "{reply}");
    let charged = consumer.balance() - before;
    assert_eq!(charged, 20 * 21 / 32, "balance is the decaying sum / 32");
}

/// rippled 80d5b568b7: `account_history_tx_stream` needs an admin
/// connection.
#[tokio::test]
async fn account_history_needs_admin_over_websocket() {
    let alice = protocol::to_base58(account(1));
    let request = json!({
        "command": "subscribe",
        "id": 1,
        "account_history_tx_stream": {"account": alice},
    });
    let guest = node(false, None).await;
    let mut ws = connect(&guest).await;
    let reply = call(&mut ws, request.clone()).await;
    assert_eq!(reply["error"], "noPermission", "{reply}");
    assert_eq!(reply["error_code"], 6, "{reply}");

    let admin = node(true, None).await;
    let mut ws = connect(&admin).await;
    let reply = call(&mut ws, request).await;
    // An admin passes the role check; the shell root has no tx tables.
    assert_ne!(reply["error"], "noPermission", "{reply}");
}
