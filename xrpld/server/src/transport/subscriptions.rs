use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use protocol::{AccountID, Book, JsonValue, MPTID};
use tokio::sync::broadcast;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamKind {
    Ledger,
    LedgerDelta,
    /// Validated/accepted transaction events only.
    Transactions,
    /// Real-time transaction events: proposed application events and the
    /// terminal validated publication for the same transaction.
    TransactionsProposed,
    BookChanges,
    Server,
    Manifests,
    Validations,
    PeerStatus,
    Consensus,
}

impl StreamKind {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "ledger" => Some(Self::Ledger),
            "ledger_delta" => Some(Self::LedgerDelta),
            "transactions" => Some(Self::Transactions),
            "rt_transactions" | "transactions_proposed" => Some(Self::TransactionsProposed),
            "book_changes" => Some(Self::BookChanges),
            "server" => Some(Self::Server),
            "manifests" => Some(Self::Manifests),
            "validations" => Some(Self::Validations),
            "peer_status" => Some(Self::PeerStatus),
            "consensus" => Some(Self::Consensus),
            _ => None,
        }
    }

    pub fn as_name(self) -> &'static str {
        match self {
            Self::Ledger => "ledger",
            Self::LedgerDelta => "ledger_delta",
            Self::Transactions => "transactions",
            Self::TransactionsProposed => "transactions_proposed",
            Self::BookChanges => "book_changes",
            Self::Server => "server",
            Self::Manifests => "manifests",
            Self::Validations => "validations",
            Self::PeerStatus => "peer_status",
            Self::Consensus => "consensus",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubscriptionEvent {
    pub stream: StreamKind,
    pub payload: bytes::Bytes,
}

/// rippled `kMaxSubscriptionsPerConnection`: the default per-connection bound
/// on the subscriptions counted by `InfoSub::totalSubscriptionCount` (accounts,
/// real-time accounts, account histories, MPT issuances and order books).
/// `[max_subscriptions_per_connection]` overrides it.
pub const MAX_SUBSCRIPTIONS_PER_CONNECTION: usize = 100_000;

/// The config section rippled reads into `Config::maxSubscriptionsPerConnection`.
pub const MAX_SUBSCRIPTIONS_PER_CONNECTION_SECTION: &str = "max_subscriptions_per_connection";

/// rippled `Config::loadFromString`: `[max_subscriptions_per_connection]` is
/// one unsigned integer (`beast::lexicalCastThrow<std::size_t>`); anything
/// else stops startup. `None` when the section is absent or empty.
pub fn max_subscriptions_per_connection_from_config(
    config: &basics::basic_config::BasicConfig,
) -> Result<Option<usize>, String> {
    let section = config.section(MAX_SUBSCRIPTIONS_PER_CONNECTION_SECTION);
    let Some(value) = section.values().first() else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "invalid [{MAX_SUBSCRIPTIONS_PER_CONNECTION_SECTION}] configuration: \
             expected one unsigned integer"
        ));
    }
    value.parse::<usize>().map(Some).map_err(|_| {
        format!(
            "invalid [{MAX_SUBSCRIPTIONS_PER_CONNECTION_SECTION}] configuration: \
             expected one unsigned integer"
        )
    })
}

/// rippled `exceedsSubscriptionCap`.
pub fn exceeds_subscription_cap(current: usize, additional: usize, cap: usize) -> bool {
    additional > cap || current > cap - additional
}

/// A transaction for the account, real-time account, account history, order
/// book and MPT issuance subscriptions. Each connection's delivery task
/// matches the keys against what it subscribed to (rippled looks them up in
/// `subAccount_`, `subRTAccount_`, `subAccountHistory_`, `subBook_` and
/// `subMPT_`).
#[derive(Debug, Clone, PartialEq)]
pub struct RoutedEvent {
    /// A transaction in a published ledger (`pubValidatedTransaction`), or
    /// one applied to the open ledger (`pubProposedTransaction`).
    pub validated: bool,
    pub ledger_seq: u32,
    /// Validated: the metadata's affected accounts. Proposed: the accounts the
    /// transaction mentions.
    pub accounts: BTreeSet<AccountID>,
    /// Books the transaction's offers touch; empty unless it succeeded.
    pub books: BTreeSet<Book>,
    pub mpt_ids: BTreeSet<MPTID>,
    /// Last transaction of its ledger (`account_history_boundary`).
    pub last_in_ledger: bool,
    /// The message, for account history messages that add fields to it.
    pub json: JsonValue,
    /// The message serialized once and shared by every connection.
    pub payload: bytes::Bytes,
}

impl From<app::state::subscription_routing::RoutedTransaction> for RoutedEvent {
    fn from(value: app::state::subscription_routing::RoutedTransaction) -> Self {
        let payload = bytes::Bytes::from(sonic_rs::to_string(&value.event).unwrap_or_default());
        Self {
            validated: value.validated,
            ledger_seq: value.ledger_seq,
            accounts: value.accounts,
            books: value.books,
            mpt_ids: value.mpt_ids,
            last_in_ledger: value.last_in_ledger,
            json: value.event,
            payload,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SubscriptionManager {
    ledger: Arc<broadcast::Sender<SubscriptionEvent>>,
    ledger_delta: Arc<broadcast::Sender<SubscriptionEvent>>,
    transactions: Arc<broadcast::Sender<SubscriptionEvent>>,
    transactions_proposed: Arc<broadcast::Sender<SubscriptionEvent>>,
    book_changes: Arc<broadcast::Sender<SubscriptionEvent>>,
    server: Arc<broadcast::Sender<SubscriptionEvent>>,
    manifests: Arc<broadcast::Sender<SubscriptionEvent>>,
    validations: Arc<broadcast::Sender<SubscriptionEvent>>,
    peer_status: Arc<broadcast::Sender<SubscriptionEvent>>,
    consensus: Arc<broadcast::Sender<SubscriptionEvent>>,
    routed: Arc<broadcast::Sender<Arc<RoutedEvent>>>,
    /// rippled `Config::maxSubscriptionsPerConnection`, resolved against the
    /// default. Shared by every clone.
    max_subscriptions_per_connection: Arc<AtomicUsize>,
}

/// Per-stream broadcast ring size. Each subscriber's forwarding task moves
/// events into its own bounded egress queue (`WS_SEND_QUEUE_LIMIT`), so this
/// only needs to absorb publish bursts (a ledger close publishes every
/// transaction back-to-back) while forwarding tasks are scheduled. A
/// subscriber that still lags is disconnected, never silently skipped.
pub const DEFAULT_STREAM_CAPACITY: usize = 1024;

impl Default for SubscriptionManager {
    fn default() -> Self {
        Self::new(DEFAULT_STREAM_CAPACITY)
    }
}

impl SubscriptionManager {
    pub fn new(capacity: usize) -> Self {
        fn channel(capacity: usize) -> Arc<broadcast::Sender<SubscriptionEvent>> {
            Arc::new(broadcast::channel(capacity).0)
        }

        Self {
            ledger: channel(capacity),
            ledger_delta: channel(capacity),
            transactions: channel(capacity),
            transactions_proposed: channel(capacity),
            book_changes: channel(capacity),
            server: channel(capacity),
            manifests: channel(capacity),
            validations: channel(capacity),
            peer_status: channel(capacity),
            consensus: channel(capacity),
            routed: Arc::new(broadcast::channel(capacity).0),
            max_subscriptions_per_connection: Arc::new(AtomicUsize::new(
                MAX_SUBSCRIPTIONS_PER_CONNECTION,
            )),
        }
    }

    /// The effective per-connection subscription cap (rippled
    /// `maxSubscriptionsPerConnection.value_or(kMaxSubscriptionsPerConnection)`).
    pub fn max_subscriptions_per_connection(&self) -> usize {
        self.max_subscriptions_per_connection
            .load(Ordering::Relaxed)
    }

    /// Apply `[max_subscriptions_per_connection]`; `None` restores the
    /// default.
    pub fn set_max_subscriptions_per_connection(&self, cap: Option<usize>) {
        self.max_subscriptions_per_connection.store(
            cap.unwrap_or(MAX_SUBSCRIPTIONS_PER_CONNECTION),
            Ordering::Relaxed,
        );
    }

    pub fn subscribe_routed(&self) -> broadcast::Receiver<Arc<RoutedEvent>> {
        self.routed.subscribe()
    }

    /// Whether any connection holds an account, book, account history or MPT
    /// subscription.
    pub fn has_routed_subscribers(&self) -> bool {
        self.routed.receiver_count() != 0
    }

    /// Send one transaction to the account, book and MPT subscriptions.
    /// Returns the number of connections that received it for matching.
    pub fn publish_routed(&self, event: RoutedEvent) -> usize {
        if !self.has_routed_subscribers() {
            return 0;
        }
        self.routed.send(Arc::new(event)).unwrap_or(0)
    }

    /// rippled `NetworkOPsImp::pubMPTTransaction` alone: a validated
    /// transaction that affects `mpt_ids` and no account or book.
    pub fn publish_mpt_transaction(&self, mpt_ids: BTreeSet<MPTID>, payload: &JsonValue) -> usize {
        if mpt_ids.is_empty() {
            return 0;
        }
        self.publish_routed(RoutedEvent::from(
            app::state::subscription_routing::RoutedTransaction {
                validated: true,
                ledger_seq: 0,
                accounts: BTreeSet::new(),
                books: BTreeSet::new(),
                mpt_ids,
                last_in_ledger: false,
                event: payload.clone(),
            },
        ))
    }

    pub fn subscribe(&self, stream: StreamKind) -> broadcast::Receiver<SubscriptionEvent> {
        tracing::debug!(target: "server", stream = stream.as_name(), "Client subscribed");
        match stream {
            StreamKind::Ledger => self.ledger.subscribe(),
            StreamKind::LedgerDelta => self.ledger_delta.subscribe(),
            StreamKind::Transactions => self.transactions.subscribe(),
            StreamKind::TransactionsProposed => self.transactions_proposed.subscribe(),
            StreamKind::BookChanges => self.book_changes.subscribe(),
            StreamKind::Server => self.server.subscribe(),
            StreamKind::Manifests => self.manifests.subscribe(),
            StreamKind::Validations => self.validations.subscribe(),
            StreamKind::PeerStatus => self.peer_status.subscribe(),
            StreamKind::Consensus => self.consensus.subscribe(),
        }
    }

    /// Whether any client currently receives `stream`, so a publisher can
    /// skip building a payload nobody reads.
    pub fn has_subscribers(&self, stream: StreamKind) -> bool {
        let sender = match stream {
            StreamKind::Ledger => &self.ledger,
            StreamKind::LedgerDelta => &self.ledger_delta,
            StreamKind::Transactions => &self.transactions,
            StreamKind::TransactionsProposed => &self.transactions_proposed,
            StreamKind::BookChanges => &self.book_changes,
            StreamKind::Server => &self.server,
            StreamKind::Manifests => &self.manifests,
            StreamKind::Validations => &self.validations,
            StreamKind::PeerStatus => &self.peer_status,
            StreamKind::Consensus => &self.consensus,
        };
        sender.receiver_count() != 0
    }

    pub fn publish(&self, event: SubscriptionEvent) -> usize {
        let stream = event.stream;
        let subscriber_count = match stream {
            StreamKind::Ledger => self.ledger.send(event),
            StreamKind::LedgerDelta => self.ledger_delta.send(event),
            StreamKind::Transactions => self.transactions.send(event),
            StreamKind::TransactionsProposed => self.transactions_proposed.send(event),
            StreamKind::BookChanges => self.book_changes.send(event),
            StreamKind::Server => self.server.send(event),
            StreamKind::Manifests => self.manifests.send(event),
            StreamKind::Validations => self.validations.send(event),
            StreamKind::PeerStatus => self.peer_status.send(event),
            StreamKind::Consensus => self.consensus.send(event),
        }
        .unwrap_or(0);
        tracing::debug!(target: "server", stream = stream.as_name(), subscriber_count, "Subscription event published");
        subscriber_count
    }

    pub fn publish_json(&self, stream: StreamKind, payload: JsonValue) -> usize {
        // Serialized once per event and shared (refcounted) by all
        // subscribers. The protocol tree is serialized directly: same sorted
        // key output as converting to serde_json::Value first.
        let text = sonic_rs::to_string(&payload).unwrap_or_default();
        self.publish(SubscriptionEvent {
            stream,
            payload: bytes::Bytes::from(text),
        })
    }

    pub fn unsubscribe(&self, stream: StreamKind) {
        tracing::debug!(target: "server", stream = stream.as_name(), "Client unsubscribed");
    }
}

/// The application's sink for routed transactions, backed by this manager.
impl app::state::subscription_routing::RoutedTransactionSink for SubscriptionManager {
    fn wanted(&self) -> bool {
        self.has_routed_subscribers()
    }

    fn publish(&self, transaction: app::state::subscription_routing::RoutedTransaction) {
        self.publish_routed(RoutedEvent::from(transaction));
    }
}

#[cfg(test)]
mod tests {
    use super::StreamKind;

    fn config(section: Option<&str>) -> basics::basic_config::BasicConfig {
        let mut config = basics::basic_config::BasicConfig::default();
        if let Some(value) = section {
            config
                .section_mut(super::MAX_SUBSCRIPTIONS_PER_CONNECTION_SECTION.to_owned())
                .append(value);
        }
        config
    }

    /// rippled Config: `[max_subscriptions_per_connection]` overrides the
    /// 100,000 default and must be an unsigned integer.
    #[test]
    fn max_subscriptions_per_connection_is_read_from_config() {
        use super::{SubscriptionManager, max_subscriptions_per_connection_from_config as parse};
        assert_eq!(parse(&config(None)), Ok(None));
        assert_eq!(parse(&config(Some("250"))), Ok(Some(250)));
        assert_eq!(parse(&config(Some("0"))), Ok(Some(0)));
        for bad in ["-1", "ten", "1.5", "18446744073709551616"] {
            assert!(parse(&config(Some(bad))).is_err(), "{bad}");
        }

        let manager = SubscriptionManager::default();
        assert_eq!(manager.max_subscriptions_per_connection(), 100_000);
        let shared = manager.clone();
        manager.set_max_subscriptions_per_connection(Some(7));
        assert_eq!(shared.max_subscriptions_per_connection(), 7);
        manager.set_max_subscriptions_per_connection(None);
        assert_eq!(shared.max_subscriptions_per_connection(), 100_000);
    }

    #[test]
    fn accepted_and_real_time_transaction_streams_are_distinct() {
        assert_eq!(
            StreamKind::from_name("transactions"),
            Some(StreamKind::Transactions)
        );
        assert_eq!(
            StreamKind::from_name("transactions_proposed"),
            Some(StreamKind::TransactionsProposed)
        );
        assert_eq!(
            StreamKind::from_name("rt_transactions"),
            Some(StreamKind::TransactionsProposed)
        );
        assert_ne!(
            StreamKind::Transactions,
            StreamKind::TransactionsProposed,
            "proposed events must not be multiplexed into accepted-only subscriptions"
        );
    }
}
