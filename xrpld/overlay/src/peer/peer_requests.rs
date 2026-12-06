//! What a peer was asked for, and what requests relayed through it cost.
//!
//! Ports rippled 3.5.0 `PeerRequests.h` and the per-peer request state of
//! `PeerImp` (rippled 5fdfbc988e, 677472aa7a, e6137b4f8d): a reply is accepted
//! only when it answers a request made of the peer that sent it, and requests
//! relayed for other peers are bounded by the balance they build up.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use basics::base_uint::Uint256;
use resource::{Charge, DECAY_WINDOW_SECONDS, DecayingSample, WARNING_THRESHOLD};

use crate::compression::HEADER_BYTES;
use crate::message::ProtocolPayload;
use crate::message::wire::tm_get_object_by_hash::ObjectType;
use crate::peer::{Peer, PeerId};

const fn megabytes(n: usize) -> usize {
    n * 1024 * 1024
}

/// How long a reply is awaited (`PeerRequests::kTimeout`).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a fetch pack request is awaited (`tuning::kFetchPackRequestTimeout`).
pub const FETCH_PACK_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a ledger data request is awaited (`tuning::kLedgerDataRequestTimeout`).
pub const LEDGER_DATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(240);

/// The most awaited replies kept per ledger or transaction set per peer
/// (`tuning::kMaxAwaitedRepliesPerHash`).
pub const MAX_AWAITED_REPLIES_PER_HASH: u32 = 4;

/// The cap on the bytes of data in one TMLedgerData, TMGetObjectByHash or
/// TMTransactions reply, fetch packs aside (`tuning::kSoftMaxReplyBytes`). A
/// reply stops taking entries once it reaches this.
pub const SOFT_MAX_REPLY_BYTES: usize = megabytes(8);

/// The largest TMLedgerData reply passed on for another peer
/// (`tuning::kMaxRelayedReplyBytes`, rippled b44db94fed). A larger one is not
/// passed on, so it never fills the requester's queue, and its requester is
/// charged as for a full-size reply. Its sender is not charged: a 3.4.1 server
/// caps replies by node count and can honestly build one over this size.
pub const MAX_RELAYED_REPLY_BYTES: usize = SOFT_MAX_REPLY_BYTES + megabytes(2);

/// Bytes of reply served before a reply is charged by its size
/// (`tuning::kFreeReplyBytes`).
pub const FREE_REPLY_BYTES: usize = megabytes(1);

/// Bytes of reply past `FREE_REPLY_BYTES` that cost one unit
/// (`tuning::kReplyBytesPerUnit`).
pub const REPLY_BYTES_PER_UNIT: usize = 4 * 1024;

/// The least a relayed TMGetLedger request is charged, in units
/// (`tuning::kRelayedRequestBaseUnits`).
pub const RELAYED_REQUEST_BASE_UNITS: usize = 25;

/// Node IDs a relayed TMGetLedger request lists per unit of its minimum charge
/// (`tuning::kRelayedNodeIdsPerUnit`).
pub const RELAYED_NODE_IDS_PER_UNIT: usize = 256;

/// The most balance requests relayed to one peer, and their replies, may build
/// up at that peer (`tuning::kMaxRelayedBalance`).
pub const MAX_RELAYED_BALANCE: i64 = 2_500;

/// The most replies one requester's relayed requests may await from one peer
/// (`tuning::kMaxRelayedRepliesPerRequester`).
pub const MAX_RELAYED_REPLIES_PER_REQUESTER: usize = 10;

/// The most transaction set data jobs one peer may have queued or running
/// before more unrequested data from it is dropped
/// (`tuning::kMaxTxSetDataJobsPerPeer`).
pub const MAX_TX_SET_DATA_JOBS_PER_PEER: i32 = 4;

/// Objects a request may ask for before per-lookup billing begins, and the most
/// objects a reply to this node's by-hash query may hold
/// (`tuning::kFreeObjectsPerRequest`).
pub const FREE_OBJECTS_PER_REQUEST: usize = 16;
const COST_PER_LOOKUP_HIT: i32 = 1;
const COST_PER_LOOKUP_MISS: i32 = 8;
const COST_BAND_SMALL: i32 = 0;
const COST_BAND_MEDIUM: i32 = 100;
const COST_BAND_LARGE: i32 = 1000;
const LEGIT_HASHES_PER_TYPE: usize = 4;
const BRANCH_FACTOR: usize = 16;
const BAND_SMALL_MAX: usize = LEGIT_HASHES_PER_TYPE * BRANCH_FACTOR;
const BAND_MEDIUM_MAX: usize = BAND_SMALL_MAX * BRANCH_FACTOR;

const _: () = assert!(2 * MAX_RELAYED_BALANCE <= WARNING_THRESHOLD);
const _: () = assert!(SOFT_MAX_REPLY_BYTES * 2 < crate::MAXIMUM_MESSAGE_SIZE);

/// What a reply answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// A request whose reply is awaited.
    Awaited,
    /// A request whose timeout ran out within the last timeout.
    Late,
    /// No request kept for it.
    Unrequested,
}

#[derive(Debug, Clone, Copy)]
struct Kept {
    count: u32,
    expires: Instant,
    forgotten: Instant,
}

/// The requests made of one peer, each allowing one reply.
///
/// Asking again for something still kept allows one more reply. Requests for
/// the same thing expire together, a timeout after the latest was sent. An
/// expired request is kept for one more timeout, so a reply that arrives in
/// that time is known to be late rather than unrequested.
#[derive(Debug)]
pub struct PeerRequests<K> {
    requests: Mutex<HashMap<K, Kept>>,
}

impl<K> Default for PeerRequests<K> {
    fn default() -> Self {
        Self {
            requests: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Eq + Hash + Clone> PeerRequests<K> {
    pub fn add_at(&self, key: K, timeout: Duration, now: Instant) {
        let mut requests = self.requests.lock().expect("peer requests lock");
        drop_forgotten(&mut requests, now);
        record(&mut requests, key, now, timeout, u32::MAX);
    }

    /// Records one more request for `key`, keeping at most `max_replies`.
    pub fn add_up_to_at(&self, key: K, max_replies: u32, timeout: Duration, now: Instant) {
        if max_replies == 0 {
            return;
        }
        let mut requests = self.requests.lock().expect("peer requests lock");
        drop_forgotten(&mut requests, now);
        record(&mut requests, key, now, timeout, max_replies);
    }

    /// Replies still allowed to the requests `matches` selects, counting those
    /// whose timeout ran out.
    pub fn pending_replies_at(&self, now: Instant, matches: impl Fn(&K) -> bool) -> usize {
        let requests = self.requests.lock().expect("peer requests lock");
        requests
            .iter()
            .filter(|(key, kept)| now <= kept.forgotten && matches(key))
            .map(|(_, kept)| kept.count as usize)
            .sum()
    }

    /// Consumes one request for each of `keys`. A key listed more than once
    /// consumes one request; its later copies are unrequested.
    pub fn take_each_at(&self, keys: &[K], now: Instant) -> Vec<Answer> {
        let mut requests = self.requests.lock().expect("peer requests lock");
        drop_forgotten(&mut requests, now);
        let mut taken: Vec<&K> = Vec::new();
        keys.iter()
            .map(|key| {
                if taken.contains(&key) {
                    return Answer::Unrequested;
                }
                let answer = consume(&mut requests, key, now);
                if answer != Answer::Unrequested {
                    taken.push(key);
                }
                answer
            })
            .collect()
    }

    pub fn take_at(&self, key: &K, now: Instant) -> Answer {
        let mut requests = self.requests.lock().expect("peer requests lock");
        drop_forgotten(&mut requests, now);
        consume(&mut requests, key, now)
    }
}

fn record<K: Eq + Hash>(
    requests: &mut HashMap<K, Kept>,
    key: K,
    now: Instant,
    timeout: Duration,
    max_replies: u32,
) {
    let kept = requests.entry(key).or_insert(Kept {
        count: 0,
        expires: now,
        forgotten: now,
    });
    if kept.count < max_replies {
        kept.count += 1;
    }
    kept.expires = now + timeout;
    kept.forgotten = kept.expires + timeout;
}

fn consume<K: Eq + Hash>(requests: &mut HashMap<K, Kept>, key: &K, now: Instant) -> Answer {
    let Some(kept) = requests.get_mut(key) else {
        return Answer::Unrequested;
    };
    let answer = if now > kept.expires {
        Answer::Late
    } else {
        Answer::Awaited
    };
    kept.count -= 1;
    if kept.count == 0 {
        requests.remove(key);
    }
    answer
}

fn drop_forgotten<K>(requests: &mut HashMap<K, Kept>, now: Instant) {
    requests.retain(|_, kept| now <= kept.forgotten);
}

/// What a TMGetObjectByHash request asks a peer for: the object type and hash,
/// or, for a fetch pack, `otFETCH_PACK` and the ledger hash the request named.
pub type ObjectRequest = (i32, Uint256);

/// A request relayed to a peer: the requester, the ledger or transaction set
/// hash, and the info type, which the reply repeats.
pub type RelayedRequest = (PeerId, Uint256, i32);

type RelayedBalance = DecayingSample<DECAY_WINDOW_SECONDS>;

const OT_FETCH_PACK: i32 = ObjectType::OtFetchPack as i32;
const OT_TRANSACTIONS: i32 = ObjectType::OtTransactions as i32;
const LI_TS_CANDIDATE: i32 = 3;

/// The per-peer request state `PeerImp` keeps in rippled 3.5.0.
#[derive(Debug)]
pub struct PeerRequestState {
    objects: PeerRequests<ObjectRequest>,
    ledger_data: PeerRequests<Uint256>,
    tx_sets: PeerRequests<Uint256>,
    relayed: PeerRequests<RelayedRequest>,
    /// What this peer charges for the requests relayed to it and their replies.
    relayed_balance: Mutex<RelayedBalance>,
    /// What this node charges this peer for the requests it relays here.
    served_relayed_balance: Mutex<RelayedBalance>,
    tx_set_data_jobs: AtomicI32,
}

impl Default for PeerRequestState {
    fn default() -> Self {
        Self::new_at(Instant::now())
    }
}

impl PeerRequestState {
    pub fn new_at(now: Instant) -> Self {
        Self {
            objects: PeerRequests::default(),
            ledger_data: PeerRequests::default(),
            tx_sets: PeerRequests::default(),
            relayed: PeerRequests::default(),
            relayed_balance: Mutex::new(RelayedBalance::new(now)),
            served_relayed_balance: Mutex::new(RelayedBalance::new(now)),
            tx_set_data_jobs: AtomicI32::new(0),
        }
    }

    /// Records the requests an outbound message makes of this peer, as
    /// rippled's `addObjectRequests` and `sendLedgerDataRequest` do at their
    /// call sites. Recording at the send keeps every sender covered.
    pub fn note_outbound_at(&self, payload: &ProtocolPayload, now: Instant) {
        match payload {
            ProtocolPayload::GetObjects(message) if message.query => {
                if message.r#type == OT_FETCH_PACK {
                    if let Some(hash) = message.ledger_hash.as_deref().and_then(Uint256::from_slice)
                    {
                        self.add_object_requests_at(&[(OT_FETCH_PACK, hash)], now);
                    }
                } else if message.r#type != OT_TRANSACTIONS {
                    let requests = message
                        .objects
                        .iter()
                        .filter_map(|object| object.hash.as_deref().and_then(Uint256::from_slice))
                        .map(|hash| (message.r#type, hash))
                        .collect::<Vec<_>>();
                    self.add_object_requests_at(&requests, now);
                }
            }
            ProtocolPayload::GetLedger(message) if message.request_cookie.is_none() => {
                let Some(hash) = message.ledger_hash.as_deref().and_then(Uint256::from_slice)
                else {
                    return;
                };
                if message.itype == LI_TS_CANDIDATE {
                    self.add_tx_set_request_at(hash, now);
                } else {
                    self.add_ledger_data_request_at(hash, now);
                }
            }
            _ => {}
        }
    }

    pub fn add_object_requests_at(&self, requests: &[ObjectRequest], now: Instant) {
        for request in requests {
            self.objects
                .add_at(*request, object_request_timeout(request.0), now);
        }
    }

    pub fn take_object_requests_at(&self, requests: &[ObjectRequest], now: Instant) -> Vec<Answer> {
        self.objects.take_each_at(requests, now)
    }

    pub fn take_object_requests(&self, requests: &[ObjectRequest]) -> Vec<Answer> {
        self.take_object_requests_at(requests, Instant::now())
    }

    pub fn add_ledger_data_request_at(&self, hash: Uint256, now: Instant) {
        self.ledger_data.add_up_to_at(
            hash,
            MAX_AWAITED_REPLIES_PER_HASH,
            LEDGER_DATA_REQUEST_TIMEOUT,
            now,
        );
    }

    pub fn take_ledger_data_request_at(&self, hash: Uint256, now: Instant) -> Answer {
        self.ledger_data.take_at(&hash, now)
    }

    /// Whether ledger data for `hash` answers a request made of this peer that
    /// is still awaited (`consumeLedgerDataRequest`).
    pub fn consume_ledger_data_request(&self, hash: Uint256) -> bool {
        self.take_ledger_data_request_at(hash, Instant::now()) == Answer::Awaited
    }

    pub fn add_tx_set_request_at(&self, hash: Uint256, now: Instant) {
        // A set is acquired in seconds, so its requests keep the default timeout.
        self.tx_sets
            .add_up_to_at(hash, MAX_AWAITED_REPLIES_PER_HASH, REQUEST_TIMEOUT, now);
    }

    pub fn take_tx_set_request_at(&self, hash: Uint256, now: Instant) -> Answer {
        self.tx_sets.take_at(&hash, now)
    }

    /// `consumeTxSetRequest`.
    pub fn consume_tx_set_request(&self, hash: Uint256) -> bool {
        self.take_tx_set_request_at(hash, Instant::now()) == Answer::Awaited
    }

    /// Records a request relayed to this peer for `request.0`, and what this
    /// peer charges for it, unless `has_relayed_request_room` refuses it.
    pub fn add_relayed_request_at(
        &self,
        request: RelayedRequest,
        fee: &Charge,
        now: Instant,
    ) -> bool {
        let mut balance = self.relayed_balance.lock().expect("relayed balance lock");
        let value = balance.value(now);
        if !self.has_relayed_balance_room(value, request.0, now) {
            return false;
        }
        self.relayed.add_at(request, REQUEST_TIMEOUT, now);
        balance.add(i64::from(fee.cost()), now);
        true
    }

    pub fn add_relayed_request(&self, request: RelayedRequest, fee: &Charge) -> bool {
        self.add_relayed_request_at(request, fee, Instant::now())
    }

    /// Whether a request from `requester` may be relayed to this peer.
    pub fn has_relayed_request_room_at(&self, requester: PeerId, now: Instant) -> bool {
        let mut balance = self.relayed_balance.lock().expect("relayed balance lock");
        let value = balance.value(now);
        self.has_relayed_balance_room(value, requester, now)
    }

    pub fn has_relayed_request_room(&self, requester: PeerId) -> bool {
        self.has_relayed_request_room_at(requester, Instant::now())
    }

    fn has_relayed_balance_room(&self, balance: i64, requester: PeerId, now: Instant) -> bool {
        // Until a reply arrives, it counts as a full-size reply's charge,
        // measured over the decay window.
        let reserve =
            i64::from(compute_reply_bytes_fee(SOFT_MAX_REPLY_BYTES).cost()) / DECAY_WINDOW_SECONDS;
        let pending = self.relayed.pending_replies_at(now, |_| true) as i64;
        if balance + pending * reserve >= MAX_RELAYED_BALANCE {
            return false;
        }
        self.relayed
            .pending_replies_at(now, |request| request.0 == requester)
            < MAX_RELAYED_REPLIES_PER_REQUESTER
    }

    /// Takes the relayed request a reply of `reply_bytes` answers. This peer
    /// charged this node for any reply to a request it relayed, even a late
    /// one, so the reply's charge joins the balance in the same step.
    pub fn take_relayed_reply_at(
        &self,
        request: RelayedRequest,
        reply_bytes: usize,
        now: Instant,
    ) -> Answer {
        let mut balance = self.relayed_balance.lock().expect("relayed balance lock");
        let answer = self.relayed.take_at(&request, now);
        if answer != Answer::Unrequested {
            balance.add(i64::from(compute_reply_bytes_fee(reply_bytes).cost()), now);
        }
        answer
    }

    pub fn take_relayed_reply(&self, request: RelayedRequest, reply_bytes: usize) -> Answer {
        self.take_relayed_reply_at(request, reply_bytes, Instant::now())
    }

    /// Records the charge for a request this peer relays here, unless the
    /// requests it relayed have built up `MAX_RELAYED_BALANCE` here.
    pub fn admit_relayed_request_at(&self, fee: &Charge, now: Instant) -> bool {
        let mut balance = self
            .served_relayed_balance
            .lock()
            .expect("served relayed balance lock");
        if balance.value(now) >= MAX_RELAYED_BALANCE {
            return false;
        }
        balance.add(i64::from(fee.cost()), now);
        true
    }

    pub fn admit_relayed_request(&self, fee: &Charge) -> bool {
        self.admit_relayed_request_at(fee, Instant::now())
    }

    pub fn has_relayed_allowance_at(&self, now: Instant) -> bool {
        self.served_relayed_balance
            .lock()
            .expect("served relayed balance lock")
            .value(now)
            < MAX_RELAYED_BALANCE
    }

    pub fn has_relayed_allowance(&self) -> bool {
        self.has_relayed_allowance_at(Instant::now())
    }

    /// Adds what a reply to a relayed request was charged to the balance the
    /// requests this peer relays here build up.
    pub fn note_served_relayed_reply_at(&self, cost: i32, now: Instant) {
        self.served_relayed_balance
            .lock()
            .expect("served relayed balance lock")
            .add(i64::from(cost), now);
    }

    pub fn note_served_relayed_reply(&self, cost: i32) {
        self.note_served_relayed_reply_at(cost, Instant::now());
    }

    pub fn tx_set_data_jobs(&self) -> i32 {
        self.tx_set_data_jobs.load(Ordering::Acquire)
    }

    pub fn begin_tx_set_data_job(&self) {
        self.tx_set_data_jobs.fetch_add(1, Ordering::AcqRel);
    }

    pub fn end_tx_set_data_job(&self) {
        self.tx_set_data_jobs.fetch_sub(1, Ordering::AcqRel);
    }
}

fn object_request_timeout(object_type: i32) -> Duration {
    if object_type == OT_FETCH_PACK {
        FETCH_PACK_REQUEST_TIMEOUT
    } else {
        REQUEST_TIMEOUT
    }
}

/// The size of a message as framed, uncompressed (`Message::totalSize`).
pub fn total_size(payload: &ProtocolPayload) -> usize {
    payload.encoded_len() + HEADER_BYTES
}

/// `total_size` for one protocol message, without building a payload.
pub fn message_total_size<M: prost::Message>(message: &M) -> usize {
    message.encoded_len() + HEADER_BYTES
}

/// The charge for a reply of `reply_bytes` (`PeerImp::computeReplyBytesFee`):
/// free up to `FREE_REPLY_BYTES`, then one unit per `REPLY_BYTES_PER_UNIT` or
/// part of it.
pub fn compute_reply_bytes_fee(reply_bytes: usize) -> Charge {
    if reply_bytes <= FREE_REPLY_BYTES {
        return Charge::new(0, "reply size");
    }
    let billable = reply_bytes - FREE_REPLY_BYTES;
    let units = billable.div_ceil(REPLY_BYTES_PER_UNIT);
    Charge::new(i32::try_from(units).unwrap_or(i32::MAX), "reply size")
}

/// The least a relayed TMGetLedger request listing `node_ids` is charged
/// (`PeerImp::computeRelayedRequestFee`).
pub fn compute_relayed_request_fee(node_ids: usize) -> Charge {
    let units = RELAYED_REQUEST_BASE_UNITS + node_ids / RELAYED_NODE_IDS_PER_UNIT;
    let trivial = resource::FEE_TRIVIAL_PEER.cost();
    Charge::new(
        trivial.saturating_mul(i32::try_from(units).unwrap_or(i32::MAX)),
        "trivial peer request",
    )
}

/// Differential pricing of a TMGetObjectByHash request
/// (`PeerImp::computeGetObjectByHashFee`): misses are billed first against the
/// billable budget, plus a surcharge by size band.
pub fn compute_get_object_by_hash_fee(requested: usize, found: usize) -> Charge {
    let requested = i32::try_from(requested).unwrap_or(i32::MAX);
    let found = i32::try_from(found).unwrap_or(i32::MAX);
    let billable = (requested - FREE_OBJECTS_PER_REQUEST as i32).max(0);
    let missed = (requested - found).max(0);
    let billable_misses = missed.min(billable);
    let billable_hits = billable - billable_misses;
    let size_band = if requested > BAND_MEDIUM_MAX as i32 {
        COST_BAND_LARGE
    } else if requested > BAND_SMALL_MAX as i32 {
        COST_BAND_MEDIUM
    } else {
        COST_BAND_SMALL
    };
    Charge::new(
        billable_hits * COST_PER_LOOKUP_HIT + billable_misses * COST_PER_LOOKUP_MISS + size_band,
        "GetObject differential",
    )
}

/// The charge for a TMGetObjectByHash holding more than `limit` objects
/// (`PeerImp::computeOversizedGetObjectByHashFee`).
pub fn compute_oversized_get_object_by_hash_fee(query: bool, limit: usize) -> Charge {
    let limit_fee = compute_get_object_by_hash_fee(limit, if query { 0 } else { limit });
    Charge::new(
        limit_fee.cost() + resource::FEE_INVALID_DATA.cost(),
        "oversized get object",
    )
}

/// The charge for `entries` objects that answer no request
/// (`PeerImp::computeUnrequestedFee`).
pub fn compute_unrequested_fee(entries: usize) -> Charge {
    let size_fee = compute_get_object_by_hash_fee(entries, entries);
    if size_fee > *resource::FEE_USELESS_DATA {
        size_fee
    } else {
        (*resource::FEE_USELESS_DATA).clone()
    }
}

/// The charge a message handler builds up and applies once, as rippled's
/// `ChargeWithContext::raiseTo` does with the per-message fee.
#[derive(Debug, Default)]
pub struct RaisedCharge {
    fee: Option<Charge>,
    context: String,
}

impl RaisedCharge {
    /// Raises the charge to `fee` if that is higher than the charge so far.
    pub fn raise_to(&mut self, fee: Charge, reason: &str) {
        if self.fee.as_ref().is_some_and(|current| fee <= *current) || fee.cost() <= 0 {
            return;
        }
        self.fee = Some(fee);
        if !self.context.is_empty() {
            self.context.push(' ');
        }
        self.context.push_str(reason);
    }

    pub fn fee(&self) -> Option<&Charge> {
        self.fee.as_ref()
    }

    /// Applies the charge, if any, to `peer`.
    pub fn apply(self, peer: &dyn Peer) {
        if let Some(fee) = self.fee {
            peer.charge(fee, self.context);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_request_is_awaited_then_late_then_forgotten() {
        let requests = PeerRequests::<u32>::default();
        let start = Instant::now();
        requests.add_at(1, REQUEST_TIMEOUT, start);
        requests.add_at(2, REQUEST_TIMEOUT, start);
        assert_eq!(requests.take_at(&1, start), Answer::Awaited);
        assert_eq!(requests.take_at(&1, start), Answer::Unrequested);
        let late = start + REQUEST_TIMEOUT + SECOND;
        assert_eq!(requests.take_at(&2, late), Answer::Late);
        requests.add_at(3, REQUEST_TIMEOUT, start);
        let forgotten = start + REQUEST_TIMEOUT * 2 + SECOND;
        assert_eq!(requests.take_at(&3, forgotten), Answer::Unrequested);
    }

    #[test]
    fn take_each_consumes_one_request_per_distinct_key() {
        let requests = PeerRequests::<u32>::default();
        let now = Instant::now();
        requests.add_at(1, REQUEST_TIMEOUT, now);
        requests.add_at(1, REQUEST_TIMEOUT, now);
        assert_eq!(
            requests.take_each_at(&[1, 1, 2], now),
            vec![Answer::Awaited, Answer::Unrequested, Answer::Unrequested]
        );
        assert_eq!(requests.take_at(&1, now), Answer::Awaited);
    }

    #[test]
    fn pending_replies_count_each_request_until_taken_or_forgotten() {
        let requests = PeerRequests::<u32>::default();
        let start = Instant::now();
        requests.add_at(1, REQUEST_TIMEOUT, start);
        requests.add_at(1, REQUEST_TIMEOUT, start);
        requests.add_at(2, REQUEST_TIMEOUT, start);
        assert_eq!(requests.pending_replies_at(start, |_| true), 3);
        assert_eq!(requests.pending_replies_at(start, |key| *key == 1), 2);
        assert_eq!(requests.take_at(&1, start), Answer::Awaited);
        assert_eq!(requests.pending_replies_at(start, |_| true), 2);
        let late = start + REQUEST_TIMEOUT + SECOND;
        assert_eq!(requests.pending_replies_at(late, |_| true), 2);
        let forgotten = late + REQUEST_TIMEOUT;
        assert_eq!(requests.pending_replies_at(forgotten, |_| true), 0);
    }

    #[test]
    fn add_up_to_keeps_at_most_the_cap_and_refreshes_the_timeout() {
        let requests = PeerRequests::<u32>::default();
        let start = Instant::now();
        for _ in 0..10 {
            requests.add_up_to_at(7, MAX_AWAITED_REPLIES_PER_HASH, REQUEST_TIMEOUT, start);
        }
        assert_eq!(requests.pending_replies_at(start, |_| true), 4);
        let later = start + REQUEST_TIMEOUT / 2;
        requests.add_up_to_at(7, MAX_AWAITED_REPLIES_PER_HASH, REQUEST_TIMEOUT, later);
        let after_first = start + REQUEST_TIMEOUT + SECOND;
        assert_eq!(requests.take_at(&7, after_first), Answer::Awaited);
    }

    #[test]
    fn reply_bytes_fee_matches_reference_units() {
        assert_eq!(compute_reply_bytes_fee(FREE_REPLY_BYTES).cost(), 0);
        assert_eq!(compute_reply_bytes_fee(FREE_REPLY_BYTES + 1).cost(), 1);
        assert_eq!(compute_reply_bytes_fee(FREE_REPLY_BYTES + 4096).cost(), 1);
        assert_eq!(compute_reply_bytes_fee(FREE_REPLY_BYTES + 4097).cost(), 2);
        assert_eq!(compute_reply_bytes_fee(SOFT_MAX_REPLY_BYTES).cost(), 1792);
    }

    #[test]
    fn relayed_request_fee_is_25_units_plus_one_per_256_node_ids() {
        assert_eq!(compute_relayed_request_fee(0).cost(), 25);
        assert_eq!(compute_relayed_request_fee(255).cost(), 25);
        assert_eq!(compute_relayed_request_fee(256).cost(), 26);
        assert_eq!(compute_relayed_request_fee(8192).cost(), 57);
    }

    #[test]
    fn get_object_fees_match_reference() {
        assert_eq!(compute_get_object_by_hash_fee(16, 0).cost(), 0);
        assert_eq!(compute_get_object_by_hash_fee(17, 0).cost(), 8);
        assert_eq!(compute_get_object_by_hash_fee(17, 17).cost(), 1);
        assert_eq!(compute_get_object_by_hash_fee(65, 65).cost(), 49 + 100);
        assert_eq!(
            compute_oversized_get_object_by_hash_fee(true, 12_288).cost(),
            12_272 * 8 + 1000 + 400
        );
        assert_eq!(
            compute_oversized_get_object_by_hash_fee(false, 16).cost(),
            400
        );
        assert_eq!(compute_unrequested_fee(1).cost(), 150);
        assert_eq!(compute_unrequested_fee(1024).cost(), 1008 + 100);
    }

    #[test]
    fn outbound_requests_are_recorded_by_kind() {
        use crate::message::wire::TmIndexedObject;
        use crate::message::{TmGetLedger, TmGetObjectByHash};

        let state = PeerRequestState::default();
        let now = Instant::now();
        let hash = Uint256::from_slice(&[7u8; 32]).expect("hash");
        let object = TmIndexedObject {
            hash: Some(hash.data().to_vec()),
            ..Default::default()
        };
        state.note_outbound_at(
            &ProtocolPayload::GetObjects(TmGetObjectByHash {
                r#type: ObjectType::OtStateNode as i32,
                query: true,
                objects: vec![object.clone()],
                ..Default::default()
            }),
            now,
        );
        state.note_outbound_at(
            &ProtocolPayload::GetObjects(TmGetObjectByHash {
                r#type: OT_TRANSACTIONS,
                query: true,
                objects: vec![object],
                ..Default::default()
            }),
            now,
        );
        state.note_outbound_at(
            &ProtocolPayload::GetLedger(TmGetLedger {
                itype: 3,
                ledger_hash: Some(hash.data().to_vec()),
                ..Default::default()
            }),
            now,
        );
        // A relayed request is recorded as relayed, not as this node's own.
        state.note_outbound_at(
            &ProtocolPayload::GetLedger(TmGetLedger {
                itype: 2,
                ledger_hash: Some(hash.data().to_vec()),
                request_cookie: Some(9),
                ..Default::default()
            }),
            now,
        );
        assert_eq!(
            state.take_object_requests_at(
                &[
                    (ObjectType::OtStateNode as i32, hash),
                    (OT_TRANSACTIONS, hash)
                ],
                now
            ),
            vec![Answer::Awaited, Answer::Unrequested]
        );
        assert_eq!(state.take_tx_set_request_at(hash, now), Answer::Awaited);
        assert_eq!(
            state.take_ledger_data_request_at(hash, now),
            Answer::Unrequested
        );
    }

    #[test]
    fn relayed_requests_stop_at_the_per_requester_share() {
        let state = PeerRequestState::default();
        let now = Instant::now();
        let fee = compute_relayed_request_fee(0);
        for n in 0..MAX_RELAYED_REPLIES_PER_REQUESTER {
            let hash = Uint256::from_slice(&[n as u8; 32]).expect("hash");
            assert!(state.add_relayed_request_at((1, hash, 2), &fee, now));
        }
        let hash = Uint256::from_slice(&[0xff; 32]).expect("hash");
        assert!(!state.add_relayed_request_at((1, hash, 2), &fee, now));
        assert!(state.has_relayed_request_room_at(2, now));
    }

    #[test]
    fn relayed_balance_with_reserved_replies_stops_relaying() {
        let state = PeerRequestState::default();
        let now = Instant::now();
        // Each awaited reply reserves 1792 / 32 = 56. 44 pending replies from
        // distinct requesters reserve 2464, so the 45th still fits; the 46th
        // does not.
        let fee = Charge::new(0, "test");
        let mut added = 0;
        for requester in 0..100u32 {
            let hash = Uint256::from_slice(&[requester as u8; 32]).expect("hash");
            if state.add_relayed_request_at((requester, hash, 2), &fee, now) {
                added += 1;
            }
        }
        assert_eq!(added, 45);
    }

    #[test]
    fn a_relayed_reply_is_awaited_once_and_adds_its_charge() {
        let state = PeerRequestState::default();
        let now = Instant::now();
        let hash = Uint256::from_slice(&[3; 32]).expect("hash");
        let fee = Charge::new(0, "test");
        assert!(state.add_relayed_request_at((5, hash, 1), &fee, now));
        assert_eq!(
            state.take_relayed_reply_at((5, hash, 1), SOFT_MAX_REPLY_BYTES, now),
            Answer::Awaited
        );
        assert_eq!(
            state.take_relayed_reply_at((5, hash, 1), SOFT_MAX_REPLY_BYTES, now),
            Answer::Unrequested
        );
        // The type is part of what was asked.
        assert!(state.add_relayed_request_at((5, hash, 1), &fee, now));
        assert_eq!(
            state.take_relayed_reply_at((5, hash, 2), 10, now),
            Answer::Unrequested
        );
    }

    #[test]
    fn served_relayed_requests_are_refused_past_the_balance() {
        let state = PeerRequestState::default();
        let now = Instant::now();
        // The balance is measured over the decay window, so it takes
        // 2500 * 32 units of charge to reach it.
        state.note_served_relayed_reply_at(
            (MAX_RELAYED_BALANCE * DECAY_WINDOW_SECONDS) as i32 - 1,
            now,
        );
        assert!(state.has_relayed_allowance_at(now));
        assert!(state.admit_relayed_request_at(&compute_relayed_request_fee(0), now));
        assert!(!state.has_relayed_allowance_at(now));
        assert!(!state.admit_relayed_request_at(&compute_relayed_request_fee(0), now));
    }

    #[test]
    fn raised_charge_keeps_the_highest() {
        let mut raised = RaisedCharge::default();
        raised.raise_to(Charge::new(150, "a"), "a");
        raised.raise_to(Charge::new(100, "b"), "b");
        raised.raise_to(Charge::new(400, "c"), "c");
        assert_eq!(raised.fee().map(Charge::cost), Some(400));
    }
}
