# Architecture

quaxar is an XRP Ledger server written in Rust. It keeps `rippled`'s ownership
and ordering model: one owner for each piece of shared state, with other work
handed to it through queues. The source keeps the `xrpld/` directory name so
files are easy to compare with upstream. Packages, binaries, config, metrics and
services use the `quaxar` name; internal crates use short domain names such as
`ledger`, `rpc` and `server`.

## Runtime ownership

`ApplicationRoot` owns the long-lived services: overlay and PeerFinder, resource
manager, JobQueue, NodeStore, the SHAMap `NodeFamily`, the acquisition
coordinator and its per-hash registry, LedgerMaster, validations, validator
lists, consensus, RPC and the shutdown tree.

The NetworkOps strand is the single owner of network and consensus state. Work
that blocks or runs in parallel goes to the JobQueue or a bounded worker pool,
and its result is handed back to the owner allowed to publish it. No two owners
compete for the closed, validated and published ledger heads.

Consensus quorum and peer transport are separate. Falling below the configured
peer threshold changes the operating mode but keeps usable peer sessions. With
`start_valid` the threshold is zero: consensus runs without peers, and peer
changes still pause or resume acquisition.

Components register with the stop tree, so producers stop before the queues and
storage they use. Metrics are recorded through the `quaxar-metrics` crate, but
bootstrap does not start a Prometheus exporter.

```mermaid
flowchart TB
    MAIN[quaxar-main<br/>configuration and ordered lifecycle] --> APP[ApplicationRoot]
    APP --> NET[NetworkOps strand<br/>LCL policy and consensus lifecycle]
    APP --> LEDGER[LedgerMaster<br/>validated and published heads]
    APP --> ACQ[Acquisition coordinator<br/>hash sessions and sync phase]
    APP --> OVERLAY[Overlay and PeerFinder]
    APP --> TX[Open ledger, transaction queue,<br/>and consensus application]
    APP --> RPC[RPC and subscriptions]
    APP --> STORE[NodeStore, SHAMapStore,<br/>history and relational databases]

    OVERLAY -->|peer status, validations,<br/>ledger and tx-set messages| NET
    NET -->|typed targets and lifecycle facts| ACQ
    ACQ -->|durable complete ledgers| LEDGER
    LEDGER -->|publication and LCL facts| NET
    NET -->|accepted parent and round result| TX
    TX -->|closed child| LEDGER
    LEDGER --> RPC
    STORE --> ACQ
    STORE --> LEDGER
```

The acquisition coordinator has its own document,
[ACQUISITION.md](ACQUISITION.md), covering ownership, the event/effect loop,
state machines, backpressure and sequence diagrams.

## Threads

The NetworkOps strand does all consensus work. JobQueue threads post commands
to it through a bounded queue, and it frees large ledger graphs on a
lower-priority thread. Pruning and acquisition run on their own threads.

```mermaid
flowchart LR
    JQ[JobQueue-N] -->|heartbeat and accept commands| CI[ConsensusIngress<br/>queue of 1,024]
    CI --> NS[networkops-strand<br/>nice -15]
    NS -->|large ledger graphs<br/>queue of 64| GD[quaxar-graph-drop<br/>nice +10]
    VL[Validated ledgers] --> PS[pruned-store<br/>nice +10]
    AO[acquisition-owner<br/>5 ms slices] --- AP[quaxar-acq-pool-N<br/>3 threads]
```

| Thread (name) | Count | What runs there | Source |
| --- | --- | --- | --- |
| `networkops-strand` | 1 | All consensus work: proposals, tx-set completions, heartbeat handling, `doAccept → endConsensus → startRound`, preferred-LCL checks and mode changes. It reads a FIFO command queue (`ConsensusIngress`, a bounded `std::sync::mpsc::sync_channel` of 1,024). Trusted proposals block when the queue is full; accepts retry. | `xrpld/app/src/network/network_ops_strand.rs`, `xrpld/app/src/runtime/component_runtime.rs` |
| `JobQueue-N` | 2 + min(cores, 4) by default | Jobs of every `JobType`. The heartbeat timer (`JtNetopTimer`) and accept (`JtAccept`) jobs only post a command to the strand's queue; the work itself runs on the strand. Other jobs include transactions, ledger requests and data, validations, writes and fetch packs. | `xrpld/app/src/job/job_queue.rs`, `default_job_queue_threads` in `xrpld/app/src/bootstrap/bootstrap.rs` |
| `quaxar-server-<port>` | 1 per RPC listener | A Tokio runtime with 4 workers and up to 128 blocking threads for HTTP and WebSocket RPC. | `xrpld/server/src/runtime/runtime.rs` |
| `quaxar-overlay-session` | Tokio default (one per core) | Peer sessions. | `xrpld/overlay/src/runtime/overlay_impl.rs` |
| `quaxar-peerfinder` | 1 | PeerFinder slot and connection management. | `xrpld/app/src/runtime/overlay_runtime.rs` |
| `start-mode-consensus` | 1 | Overlay service loop: serves GetLedger requests, drains completed acquisitions, processes fetch packs and inbound transactions. | `xrpld/app/src/bootstrap/bootstrap.rs` |
| `acquisition-owner` | 1 | The acquisition coordinator, in 5 ms slices. | `xrpld/app/src/ledger/inbound_ledgers/registry.rs` |
| `quaxar-acq-pool-N`, `ledger-data-N` | 3 each | Ledger-data work, matching rippled's `JtLedgerData` limit of 3. | `inbound_ledgers/worker_pool.rs`, `xrpld/acquisition/src/runner.rs` |
| `pruned-store` | 1 | Continuous online deletion. | `xrpld/app/src/shamap/pruned_driver.rs` |
| `quaxar-graph-drop` | 1 | Frees large ledger graphs off the hot path (queue of 64). | `xrpld/app/src/network/background_dropper.rs` |
| `io svc #N` | 6, or `[io_workers]` | Application I/O runtime. | `xrpld/app/src/state/basic_app.rs` |

JobQueue size depends on `[node_size]` and the core count: `large` on 8 or more
cores uses 4 + min(cores, 6), `huge` on 16 or more cores uses 6 + min(cores, 8),
and standalone mode uses 1. `[workers]` overrides the formula.

### RPC lanes

`xrpld/server/src/transport/router.rs` admits each request through one of three
semaphores, per listener:

| Lane | Permits | Methods |
| --- | --- | --- |
| `p0` | 128 | `submit`, `fee` |
| `p1` | 2 × handler threads | Every method not in `p0` or `p2` |
| `p2` | handler threads | Heavy pages: `ledger_data`, `book_offers`, `account_objects`, `account_tx`, `account_lines`, `account_offers`, `account_nfts`, `account_channels`, `ledger`, `tx_history`, `noripple_check`, `gateway_balances` |

Handler threads default to the core count (at least 2) and can be set with
`QUAXAR_RPC_HANDLER_THREADS`. `ping` and `random` run inline on the async
worker; every other handler runs on the blocking pool. When `p1` or `p2` is
full and the server reports itself unhealthy, non-admin requests get `tooBusy`.

### Thread priority

rippled does not change thread priorities. On Linux, quaxar sets a per-thread
nice value (`xrpld/app/src/runtime/thread_priority.rs`):

| Thread | Nice |
| --- | --- |
| `networkops-strand` | -15 |
| `pruned-store` | +10 |
| `quaxar-graph-drop` | +10 |

Raising priority needs `LimitNICE=-15` in the systemd unit or
`--ulimit nice=35` in Docker. Without it quaxar logs `thread priority not
raised` and the strand runs at nice 0. Threads spawned from the strand start
at nice 0 (`SCHED_RESET_ON_FORK`). Other platforms skip this step.

## Ledger flow

```mermaid
flowchart TD
    INPUT[Peer messages and local transactions] --> DISPATCH[Overlay dispatch and JobQueue]
    DISPATCH --> STRAND[NetworkOps strand<br/>single policy owner]
    STRAND --> PREF[Current rippled-compatible<br/>preferred-LCL decision]
    STRAND --> ADVICE[Validation-recovery advice<br/>phase-neutral only]
    PREF --> SESSIONS[Independent per-hash acquisitions]
    ADVICE --> SESSIONS
    SESSIONS --> RESIDENT[Shared NodeFamily caches,<br/>fetch pack, and NodeStore]
    SESSIONS --> PEERS[Bounded peer requests]
    RESIDENT --> MAPS[Complete immutable state<br/>and transaction SHAMaps]
    PEERS --> MAPS
    MAPS --> DURABLE[Writes, durability fence,<br/>and exact handoff]
    DURABLE --> RECHECK[Accepted-boundary preferred-LCL recheck]
    RECHECK --> LCL[Installed canonical LCL<br/>and current open-ledger view]
    LCL --> CONSENSUS[Consensus builds child]
    CONSENSUS --> ACCEPT[NetworkOps accepts close]
    ACCEPT --> HEADS[LedgerMaster validated<br/>then published]
    HEADS --> OUTPUT[RPC views, history,<br/>and relational metadata]
```

The acquisition coordinator turns typed events into phase transitions and
effects. It owns retries, per-hash session lifecycle and the durable completion
handoff. A recovery acquisition may keep a stable fetch anchor so a moving peer
tip does not throw away traversal work. The anchor is advisory. It never
replaces NetworkOps' current preferred-LCL decision, selects `networkClosed`,
vetoes an accepted consensus result or changes the consensus parent. Only that
decision can select a ledger to install, and only once the ledger is complete,
current and compatible.

A retained session keeps its traversal plan and frontier across timeouts and
deferred I/O. After cancellation the plan may be released, but verified nodes
stay reusable through the shared tree cache, fetch pack and NodeStore.

NetworkOps owns the closed-ledger (LCL) switch. LedgerMaster owns validation
acceptance and the validated and published heads. Small gaps publish in order
without skipping a ledger; the first publication or a large gap jumps to the
validated tip and logs the gap.

The `need_network_ledger` startup latch is separate from the coordinator's
phase. It clears only on an authoritative LCL switch or a full-ledger
publication. Once an LCL is installed, Consensus, Generic and History
acquisitions do not change the phase. Only a serialized, actionable
preferred-LCL divergence demotes Tracking or Full into recovery with a target.
A consensus view change seen at timer time only changes the mode (Tracking or
Full to Connected); `checkLastClosedLedger` still picks and acquires the target.
During recovery, history acquisition waits behind the current validated chain.

Validation-trie support follows each validator's latest trusted validation, not
the ledger index. If validator N waits on ledger A and then validates ledger B,
the B waiter replaces A. A late completion of A stays in history and storage but
does not restore N's support for A. Removing B's unacquired waiter does not
remove A if A is N's last acquired support; support is withdrawn only for an
exact hash match.

LedgerMaster reports the published head as a fact; it does not change the
mode. NetworkOps forwards an installed, chain-contiguous published head to the
coordinator even when open-ledger timing is stale. The separate `fresh` flag is
set only on a non-divergent end-of-consensus pass with a fresh open-ledger
parent. It can promote `tracking` to `full`. It does not gate publication
updates for a node that is already `full`.

See [SYNCING.md](SYNCING.md) for the operator-visible states.

## Payment and offer flow

These rules decide ledger hashes. Changing any of them can change a transaction
result or a ledger hash even when the same offers and balances are present.

### Child-ledger view

Consensus builds a child through an apply view that reads state from the
immutable parent tree but exposes the child's sequence, parent hash and close
time. Account creation, expiration, offers and metadata depend on this; showing
the parent header instead changes the ledger hash.

### Metadata

Transaction metadata is part of the transaction SHAMap. `DeliveredAmount` is
written only at rippled's `ApplyContext::deliver` call sites: partial path
payments whose output differs from `Amount`, the applicable CheckCash
deliveries, and AccountDelete's remaining XRP. Exact path payments must not add
it. Metadata follows the typed SLE slots: when a selected original slot is
`NotPresent`, the node keeps an empty `PreviousFields: {}`, and dropping it
changes the transaction-map root. Owner directories use the shared owner
describer and sorted `dirInsert` capacity rules for every transaction type, so
`sfOwner`, ordering and `tecDIR_FULL` match rippled. Book-quality directories
stay append-ordered.

### Assets in strands

Flow strands carry the full `Asset`. XRP, IOU and MPT endpoints keep their
native amount type in both passes, and book steps do not turn MPT into XRP or
IOU placeholders. MPT funding, authorization, locks, issuance capacity and
transfer-rate rounding are checked before commit. `CheckCash` uses the same
flow for issued assets, including the temporary destination limit and the
actual delivered amount for `DeliverMin`. Fill-or-kill switches from the old
input rule to the corrected output rule only when `fixFillOrKill` is enabled.

### AMM context

One AMM context is shared by the whole flow, not one per `BookStep`, and both
passes use it. It holds the transaction account, whether more than one strand
is active, the selected strand's AMM use and iteration state, and the pool's
initial balances in both directions. Candidate state is cleared before each
strand and committed only for the selected one, so rejected candidates do not
use up the multipath AMM iteration budget.

### AMM before CLOB

Within a book quality, AMM liquidity is tried before the order book, as in
rippled. Single-path maximum offers use the pool's spot quality. CLOB-targeted
AMM offers use their generated quality, account-aware auction-slot fees and the
active AMM amendments. Multipath execution derives its Fibonacci-sized offers
from the shared initial balances and iteration state.

### Balances

`creditBalance` is credit from the queried account, with that account as
issuer. `accountHolds` is the account's spendable balance, with the asset
issuer as issuer. Payment, DirectStep, BookStep and AMM use the spendable form.
A missing trust line returns a typed zero in the same orientation.

### Self-crossing

Direct OfferCreate crossing follows rippled's callback order within a book
quality: check funding and same-quality eligibility, cancel an eligible
self-cross, check authorization, then apply the quality threshold. A self offer
is cancelled only when both strand endpoints are its owner and its quality
meets the taker's limit; a worse self offer stays on the book. The cancellation
is recorded outside speculative strand state, so it survives a later dry
strand.

## Storage and caches

```mermaid
flowchart LR
    PLAN[SHAMap traversal] --> TC[Tree-node cache]
    PLAN --> FB[FullBelow cache]
    PLAN --> FP[Fetch-pack cache]
    PLAN --> NS[NodeStore abstraction]
    NS --> FJ[fjall LSM store]
    FJ --> NODES[nodes keyspace<br/>hash to encoded node]
    FJ --> IDX[notebook / counts / meta / unclaimed<br/>pruned index]
    HEAD[LedgerMaster] --> HIST[Ledger history indexes]
    HEAD --> RDB[Relational ledger and tx metadata]
```

| Store or cache | Owner and contents |
| --- | --- |
| NodeStore | Immutable ledger objects in the fjall pruned store. |
| NodeFamily | Shared tree-node and FullBelow caches for acquisition and SHAMap reads. |
| Fetch-pack cache | LedgerMaster. |
| Read, negative and write-dedup caches | NodeStore and acquisition services. |
| Ledger history | Complete ledgers by sequence and hash. |
| Relational databases | Ledger and transaction metadata for RPC. |

`[node_size]` sets most cache limits and the sweep cadence. Closing a ledger
does not clear the NodeFamily; periodic maintenance sweeps it by age and size.
When a per-hash acquisition expires, only its registry entry goes. Verified
nodes already in the shared caches or NodeStore stay, so a later target can
finish from earlier partial work.

Online deletion is continuous. Each validated ledger is handed to the
`pruned-store` worker, so the publish path does no pruning I/O. For each ledger
the worker diffs its state tree against the last claimed one (reading released
subtrees back from the store), records reference counts for new nodes and death
records for retired ones, then deletes nodes that died below the retention
floor (`validated - online_delete`, capped by `can_delete`). A node written
again after it died is kept until the next claim decides. Every prune that
deletes nodes clears the FullBelow cache, and lowers the advertised
`complete_ledgers` range and relational history to the retained floor in the
same step. A periodic verify halts pruning if a required node is missing. See
[the pruned node store design](design/2026-10-07-fjall-pruned-nodestore.md).

## Networking and trust

The overlay handles encrypted peer sessions, the XRPL handshake, message
framing, relay policy and endpoint exchange. PeerFinder owns slot accounting,
the boot cache, fixed peers, connection attempts and inbound/outbound limits.
The resource manager charges each client for load before work is accepted.

Validator-list publishers, configured validators, manifests, revocations and
the local validation key are application services. A peer connection grants no
trust: only trusted validations count toward the preferred ledger and quorum.

## Crate map

| Path | Responsibility |
|------|----------------|
| `xrpl/basics` | Configuration, time, base integers, utility types |
| `xrpl/core` | XRPL cryptography and key/seed handling |
| `xrpl/protocol` | Serialized types, protocol fields, messages and amendments |
| `xrpl/shamap` | SHAMap nodes, traversal, synchronization and caches |
| `xrpl/resource` | Resource and load accounting |
| `xrpld/acquisition` | Acquisition coordinator, phase machine, sessions, retries and durable handoff |
| `xrpld/app` | Application owner, bootstrap, NetworkOps, jobs and orchestration |
| `xrpld/core` | Port configuration, RPC status and SQLite state utilities (`quaxar-core`) |
| `xrpld/consensus` | Consensus algorithm and timing |
| `xrpld/ledger` | Ledger model, history, acquisition and LedgerMaster |
| `xrpld/overlay` | Peer protocol, PeerFinder and overlay runtime |
| `xrpld/nodestore` | Node-object storage, fjall backend and pruned index |
| `xrpld/rdb` | Relational ledger and transaction metadata |
| `xrpld/tx` | Transaction checks, application and queueing |
| `xrpld/rpc` | RPC handlers, request roles and subscriptions |
| `xrpld/server` | HTTP/WebSocket transport and RPC dispatch |
| `xrpld/perflog` | Runtime activity and performance counters |
| `xrpld/metrics` | Metrics recording (`quaxar-metrics`); bootstrap does not start its Prometheus exporter |
| `xrpld/cli` | Operator CLI (`quaxar-cli`) |
| `xrpld/main` | Bootstrap and the `quaxar` executable (`quaxar-main`) |

`xrpld/rpc-integration-tests` is a test-only workspace member.

## Concurrency rules

When changing the runtime, keep these invariants:

1. One owner mutates network and consensus lifecycle state.
2. One inbound acquisition is active per object hash.
3. Blocking work runs off the strand and returns through an explicit
   completion path.
4. Ledger heads only point at complete, immutable ledgers.
5. Caches are shared and swept by policy, not cleared on every ledger.
6. Shutdown stops producers before queues, storage and shared state.
7. A recovery anchor may keep fetch work, but only the current preferred-LCL
   result controls consensus and LCL changes.
8. The phase LCL tracks the local closed ledger; publication advances
   separately, only along the proven contiguous chain.
9. Full needs advancing, coherent LCL and publication state, not just a
   finished acquisition.
10. Tracking records publication when freshness promotes it to Full; once Full,
    newer contiguous identities update regardless of freshness.
11. Balance orientation and self-cross callback order must match rippled's call
    sites, not just give equal-looking amounts in isolated tests.
12. Child-ledger views read parent state but expose the child header. Metadata
    fields and owner-directory describers are ledger-hash inputs.
13. A validation acquisition completion updates only exact current waiters. It
    never revives a superseded validation from history.

For parity changes, compare the matching rippled owner and call sequence, not
just the shape of one function.
