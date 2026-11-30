# Acquisition architecture

This document describes how quaxar fetches a complete XRP Ledger from peers,
how per-hash sessions are scheduled, and how the `xrpld/acquisition`
coordinator owns their lifecycle. The production runtime is in
`xrpld/app/src/ledger/inbound_ledgers/` and keeps rippled's
`InboundLedger`/`JtLedgerData` boundary.

For operator-visible states, see [SYNCING.md](SYNCING.md). For the wider
process, see [ARCHITECTURE.md](ARCHITECTURE.md).

## Ownership and the coordinator

Fetching a ledger involves many moving parts:

- a preferred-ledger policy that can change;
- one session per ledger hash, shared by every caller;
- state-map and transaction-map traversal;
- cache, fetch-pack and NodeStore reads;
- verified peer replies and retry timers;
- bounded writes and a final durability fence;
- exact completion delivery to LedgerMaster and NetworkOps;
- cancellation, shutdown and late completions;
- the public `disconnected`, `connected`, `syncing`, `tracking` and `full`
  modes.

If callbacks each owned part of this, a late read, timer, packet or write could
revive a cancelled session or install a ledger chosen by stale policy. So one
`CoordinatorRunner` owns every per-hash `SessionPlan`, retry, storage
generation and terminal transition. Overlay and NodeStore callbacks send it
typed events through bounded lanes.

NetworkOps does not run the coordinator. A dedicated `acquisition-owner` thread
runs it in five-millisecond slices of resident-tree work and keeps the exact
continuation between slices. This is quaxar's version of rippled's
`gotLedgerData -> jtLEDGER_DATA` boundary: consensus stays responsive, and
background recovery work survives a moving preferred hash. A retained session
is advisory and cannot override the current preferred-LCL decision. At most
three ledger-data jobs run at once, matching rippled's `JtLedgerData` limit.

The crate sits below `xrpld/app`. It depends on ledger types but not on the
overlay, NetworkOps, LedgerMaster, JobQueue or concrete storage, so the state
machine is deterministic and resource locks stay outside it.

```mermaid
flowchart TB
    subgraph Policy[Application policy owners]
        NO[NetworkOps strand<br/>preferred LCL and operating mode]
        LM[LedgerMaster<br/>validated and published heads]
        VA[Validations<br/>trusted support and trie]
    end

    subgraph Runtime[Production inbound-ledger runtime]
        RG[Hash-keyed registry<br/>demand and cooldown]
        CO[CoordinatorRunner<br/>sole lifecycle owner]
        EX[acquisition-owner<br/>bounded CPU slices]
        RG --> CO --> EX
    end

    subgraph Resources[Resource owners]
        OV[Peer overlay]
        NS[NodeStore]
        NF[NodeFamily caches]
        FP[Fetch-pack cache]
        WK[Worker and timer pools]
    end

    NO -->|target demand only| RG
    LM -->|history demand| RG
    VA -->|validated target demand| RG
    OV -->|bounded packet lease| RG
    EX --> OV
    EX --> NS
    EX --> NF
    EX --> FP
    EX -->|exact completion| LM
    WK --- EX
```

| State or resource | Sole owner | What others may do |
| --- | --- | --- |
| Acquisition service phase | Coordinator phase machine | NetworkOps supplies preferred-LCL and publication facts |
| Per-hash session lifecycle | `CoordinatorRunner` | The registry coalesces demand; ingress routes packets |
| Preferred-LCL policy and LCL switch | NetworkOps strand | Acquisition never installs a ledger on its own |
| Validated and published heads | LedgerMaster | Sessions deliver a complete ledger by exact hash |
| SHAMap traversal plan | Coordinator's `SessionPlan` | `acquisition-owner` advances it in 5 ms slices |
| Peer connections and sends | Overlay | The coordinator picks bounded requests from its peer snapshot |
| NodeStore reads and writes | Read broker and NodeStore | Typed completions wake the coordinator |
| Admission accounting | Per-session packet and byte leases | Overlay reserves and settles exact leases |
| Shared immutable nodes | NodeFamily caches, fetch pack, NodeStore | Any later session may reuse verified nodes |

NetworkOps picks targets and enqueues demand. It never advances a SHAMap plan
or does acquisition I/O.

```mermaid
sequenceDiagram
    autonumber
    participant Producer as Overlay / NetworkOps / worker
    participant Registry as Hash registry
    participant Queue as Typed bounded lanes
    participant Owner as acquisition-owner
    participant Plan as Per-ledger SessionPlan
    participant Resource as Cache / NodeStore / peer

    Producer->>Registry: target demand or peer packet
    Registry->>Queue: coalesce by hash / reserve lease
    Queue->>Owner: generation wake
    Owner->>Plan: consume exact typed fact
    Plan->>Resource: bounded traversal, reads, requests, writes
    Resource->>Queue: exact typed completion
    Plan-->>Owner: retain continuation and yield
    Note over Producer,Resource: NetworkOps remains free for heartbeats,<br/>proposals and transaction sets
```

## Source files

### `xrpld/acquisition`

| File | Contents |
| --- | --- |
| `event.rs` | Every fact the coordinator consumes |
| `effect.rs` | Every typed output |
| `runner.rs` | Coordinator state, budgets, scheduling and session ownership |
| `phase.rs` | Legal service-phase transitions |
| `session.rs` | Legal per-session transitions |
| `plan.rs` | Mailbox, traversal frontier, read and network needs, persistence intent |
| `identity.rs` | Session and operation generations |
| `ingress.rs` | Admission leases and routing snapshots |
| `io.rs`, `peer.rs`, `timer.rs` | Typed resource requests and completions |
| `handoff.rs` | Durable-ledger delivery and acknowledgement |
| `port.rs` | Interfaces the application adapters implement |
| `shadow.rs` | Optional read-only comparison runner, off unless `QUAXAR_ACQUISITION_SHADOW=1`; never a second owner |

### `xrpld/app/src/ledger/inbound_ledgers`

| File | Contents |
| --- | --- |
| `registry.rs` | Hash-keyed service, coordinator setup, the `acquisition-owner` thread, demand coalescing, failure cooldown, completion delivery |
| `acquisition.rs`, `scheduler.rs` | Older implementation and parity fixtures; not the production owner |
| `coordinator_adapter.rs`, `coordinator_engine.rs`, `coordinator_ports.rs`, `coordinator_handoff.rs` | Production adapter, retained tree engine, resource ports and durable handoff |
| `read_broker.rs` | Bounded, coalesced, prioritized NodeStore reads |
| `worker_pool.rs` | Ledger-data workers (`quaxar-acq-pool-N`, 3 threads) and the timer thread |
| `wire_ledger_node.rs` | Checked conversion of wire node IDs and payloads |

`InboundLedgersLocal` in `mod.rs` is only an RPC request cache. It is not the
network acquisition registry and must stay separate from it.

## Demand, preference and advisory recovery

Three responsibilities are kept apart:

1. **Preferred-LCL decision.** NetworkOps applies rippled's validation-trie and
   peer fallback policy at each accepted-boundary check. Only this decides
   `networkClosed`, a consensus-parent change, and whether a completed ledger
   may become the LCL.
2. **Advisory recovery.** The coordinator may keep a bounded fetch anchor,
   backed by trusted validations, so SHAMap work survives a moving tip. It does
   not change the phase, override the preferred LCL, demote the node, veto
   accepted work or change the parent the node proposes on.
3. **Per-hash sessions.** Different ledger hashes are fetched and reused
   independently. A session never becomes authoritative.

```mermaid
flowchart LR
    TV[Trusted validations] --> PREF[Moving preferred-LCL policy]
    PS[Peer status] --> PREF
    PREF -->|authoritative missing target| SESS[Hash-keyed sessions]
    ADVICE[Trusted validation recovery advice] -->|phase-neutral fetch only| SESS
    ADVICE -->|bounded lifecycle| ANCHOR[Advisory recovery anchor]
    ANCHOR -->|same hash only| REFINE[Optional sequence refinement]
    SESS -->|complete durable candidate| CHECK[Accepted-boundary policy recheck]
    PREF -->|must still select candidate| CHECK
    CHECK -->|candidate is still compatible| INSTALL[NetworkOps installs LCL]
    CHECK -->|policy moved elsewhere| REUSE[Keep ledger in history/cache/store]
    INSTALL --> TRACK[Tracking]
```

A `ConsensusViewChange` only changes the mode: it can demote Tracking or Full
to Connected, but creates no acquisition target. The serialized
`checkLastClosedLedger` path emits the actionable `PreferredLclDivergence` and
the acquisition demand.

## Per-hash session lifecycle

Each target hash has at most one live session. Callers share it.
Consensus or recovery priority can promote an existing generic session without
discarding its plan.

```mermaid
stateDiagram-v2
    [*] --> Active: coordinator creates exact SessionRef
    Active --> Reading: brokered local reads
    Reading --> Active: typed read batch completes
    Active --> WaitingPeer: bounded network frontier
    WaitingPeer --> Active: admitted packet arrives
    Active --> Active: CPU slice yields exact continuation
    Active --> Complete: both maps verified and stored
    Active --> Failed: timeout, invalid node, or storage failure
    Reading --> Cancelled: replaced, stopped, or swept
    WaitingPeer --> Cancelled: replaced, stopped, or swept
    Complete --> [*]
    Failed --> [*]
    Cancelled --> [*]
```

Only the coordinator changes a session. Wakes that arrive during a turn are
merged by the typed queues; a slice continuation keeps the existing tree and
frontier instead of rebuilding them.

## Identity and stale completions

A hash alone does not identify a callback. Work carries:

```text
SessionRef   = run epoch + session id + target hash + plan epoch + store generation
OperationRef = SessionRef + operation kind + id + generation
PacketLease  = SessionRef + routing generation + packet and byte charge
```

The coordinator accepts work only if the full identity still names the live
session. After replacement, cancellation or restart, old packet, timer, read
and worker callbacks no longer match and are dropped.

```mermaid
flowchart TD
    C[Work or completion arrives] --> S{Hash and acquisition id match?}
    S -- no --> STALE[Settle lease and ignore as stale]
    S -- yes --> G{Run, plan, timer, or store generation current?}
    G -- no --> STALE
    G -- yes --> O{Session is active and expected this work?}
    O -- no --> STALE
    O -- yes --> APPLY[Apply on serialized coordinator owner]
```

## Current-ledger acquisition, end to end

```mermaid
sequenceDiagram
    autonumber
    participant V as Validations / NetworkOps
    participant R as Hash registry
    participant O as Overlay peers
    participant Q as Typed event lanes
    participant W as acquisition-owner
    participant N as NodeFamily / FetchPack / NodeStore
    participant L as LedgerMaster / NetworkOps handoff

    V->>R: acquire preferred hash
    R->>W: coalesce or create exact session
    W->>O: bounded base-ledger request
    O-->>Q: reserve lease and append packet
    Q->>W: generation wake
    loop State SHAMap, then transaction SHAMap
        W->>N: check tree cache, FullBelow, fetch pack, NodeStore
        alt object requires disk lookup
            W->>N: bounded NodeStore read
        else object requires network
            W->>O: bounded node-id/hash request
            O-->>R: admitted validated packet
        end
        W->>Q: retain exact continuation after CPU slice
    end
    W->>N: store verified nodes and ledger
    W->>L: exact completed-ledger message
    L->>L: history insert and current-policy recheck
    L->>L: install compatible LCL and advance validated/published
```

Both the state root and the transaction root must match the ledger header
before the ledger counts as complete. A complete ledger does not automatically
become the LCL: NetworkOps rechecks current policy at the accepted boundary.

## Node lookup and reuse

The plan checks shared in-memory sources before asking peers:

```mermaid
flowchart LR
    NEED[Required SHAMap hash] --> TC{Tree-node cache hit?}
    TC -- yes --> USE[Canonical verified node]
    TC -- no --> FB{FullBelow says subtree complete?}
    FB -- yes --> SKIP[Skip completed subtree]
    FB -- no --> FP{Fetch-pack hit?}
    FP -- yes --> DECODE[Decode, hash-check, canonicalize]
    FP -- no --> DB{NodeStore hit?}
    DB -- yes --> CACHE[Decode and canonicalize]
    DB -- no --> PEER[Request exact missing nodes from peers]
    DECODE --> USE
    CACHE --> USE
    PEER --> VERIFY[Validate node id, encoding, and hash]
    VERIFY --> CACHE
```

Cleaning up a session releases its ownership, mailboxes, timers and frontier.
It does not remove verified nodes already in the tree cache, fetch pack,
FullBelow cache or NodeStore. Partial work therefore speeds up a later session
without keeping a stale session alive.

## Backpressure and scheduling

Packet admission is separate from execution, so a flood of ledger data cannot
take over NetworkOps:

```mermaid
flowchart TB
    OVERLAY[Overlay ledger packets] --> LOOKUP[Hash registry lookup]
    LOOKUP --> GATE[Per-actor packet and byte lease]
    GATE --> MAILBOX[Bounded actor mailbox]
    MAILBOX --> READY[Unique ready entry per actor]
    TIMEOUT[Timer completion] --> QUEUE[Reserved control lane]
    READ[Read or fetch-pack completion] --> QUEUE
    PACKET[Overlay packet] --> PACKETS[Bounded packet lane]
    QUEUE --> OWNER[Serialized acquisition owner]
    PACKETS --> OWNER
    OWNER --> SLICE[Retained five-millisecond SHAMap slice]
    SLICE --> OWNER
```

The bounds:

- per-session packet and byte leases, charged until settled;
- one coordinator owner for all sessions;
- three concurrent ledger-data jobs, matching rippled's `jtLEDGER_DATA` limit;
- a five-millisecond CPU slice during resident SHAMap traversal;
- bounded reads, mailbox packets and bytes, and network request batches;
- request batch sizes that match the corresponding rippled code.

No session gets its own thread.

## Service phase and session phase

The service phase says whether the node is current. A session phase describes
one hash. They are independent: History and Generic sessions can run while the
service stays Full, and finishing a non-preferred session does not promote the
service.

```mermaid
stateDiagram-v2
    [*] --> Disconnected
    Disconnected --> Connected: consensus quorum available
    Connected --> Syncing: concrete preferred target required
    Connected --> Tracking: compatible resident LCL installed
    Syncing --> Tracking: target durable, accepted, and installed
    Tracking --> Full: LCL/publication contiguous and fresh
    Full --> Syncing: actionable preferred-LCL divergence
    Tracking --> Syncing: actionable preferred-LCL divergence
    Full --> Connected: targetless view/readiness loss
    Tracking --> Connected: targetless consensus view change
    Connected --> Disconnected: quorum lost
    Syncing --> Disconnected: quorum lost
    Tracking --> Disconnected: quorum lost
    Full --> Disconnected: quorum lost
    Disconnected --> Stopping: shutdown
    Connected --> Stopping: shutdown
    Syncing --> Stopping: shutdown
    Tracking --> Stopping: shutdown
    Full --> Stopping: shutdown
```

With `start_valid` the consensus-peer threshold can be zero. Peer connectivity
then still pauses and resumes acquisition and removes departed peer IDs, but
does not change the service mode.

## Durability and handoff

Each step is a separate gate:

```mermaid
flowchart LR
    STRUCT[Both maps structurally complete] --> WRITE[Verified nodes and ledger stored]
    WRITE --> DELIVER[Exact completed-ledger message]
    DELIVER --> POLICY[Current preferred-policy check]
    POLICY --> INSTALL[Compatible LCL installation]
    INSTALL --> PUBLISH[Validated and published advancement]
```

A storage failure produces no ledger that can be adopted. The completion
message names the exact hash and session; LedgerMaster and NetworkOps still
recheck current policy before installing or publishing.

## History and validation acquisition

- Current-ledger work goes before history.
- Once an LCL is installed, history acquisition does not change the phase.
- The history floor comes from the application's LCL and the configured fetch
  depth.
- A validator's newer validation replaces its older waiter. A late completion
  of the older hash stays reusable but does not restore the old trie support.
- Removing an unacquired newer waiter keeps the validator's older acquired
  support; removal matches the exact hash.

## Shutdown

Shutdown marks the registry as stopping and cancels session and scheduler
identities, so later callbacks are stale. The application then stops overlay,
worker and timer producers before releasing storage and shared caches.

The store generation in `SessionRef` exists for a NodeStore that rotates. The
fjall pruned store does not rotate, so in production the generation stays
fixed.

## Observability

- `server_info.state_accounting`: time spent in each operating mode and the
  number of transitions;
- `fetch_info`: per-session reason, target, lifecycle, plan turns, pending
  reads, packets, peers and persistence state;
- read-broker and worker-pool snapshots: queue and admission pressure;
- `last_recovery_lcl_decision`: why a preferred candidate was adopted,
  deferred or ignored;
- `complete_ledgers`, the validated sequence and repeated publication samples:
  proof that the chain is advancing.

One Full sample, rising memory or NodeStore writes do not prove sync. See
[SYNCING.md](SYNCING.md) for the checklist.

## Change checklist

Before changing acquisition behaviour, check that:

1. NetworkOps never runs a SHAMap traversal or plan turn.
2. Each acquisition identity has exactly one mutable owner.
3. Every asynchronous callback carries the identity and generation needed to
   reject stale work.
4. Each hash has one live session. Advisory recovery may keep fetch work but
   never overrides the current preferred-LCL result.
5. Cancelling a session cannot remove reusable cached or stored data.
6. Structural completion cannot skip storage, exact delivery or the
   accepted-boundary policy check.
7. Packet pressure cannot bypass mailbox packet and byte limits.
8. Current-ledger work stays ahead of history work.
9. Only the NetworkOps strand writes the public service mode.
10. You compared the matching rippled owner and call order, not just one
    helper function.
