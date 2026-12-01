# Synchronization

quaxar can join an XRPL network from an empty database. To sync, it fetches a
validated ledger header and its complete state and transaction SHAMaps, stores
the nodes, and moves LedgerMaster onto the network's validated chain.

How sessions, workers, backpressure, cache lookups and durability work is in
[ACQUISITION.md](ACQUISITION.md).

## Server states

```mermaid
stateDiagram-v2
    disconnected --> connected: peer count reaches network_quorum
    connected --> syncing: preferred ledger must be fetched
    connected --> tracking: compatible local ledger installed
    syncing --> tracking: preferred ledger installed
    tracking --> full: on the network chain, timing fresh
    full --> syncing: preferred ledger changes
    tracking --> syncing: preferred ledger changes
    full --> connected: readiness lost, no new target
    tracking --> connected: readiness lost, no new target
    note right of full
        A validator that passes its checks
        reports proposing instead of full.
    end note
```

Any state drops to `disconnected` when the peer count falls below
`[network_quorum]`.

| State | Meaning |
| --- | --- |
| `disconnected` | Fewer peers than the consensus threshold. Existing peer sessions and acquisitions may continue; the state reflects the consensus threshold only. |
| `connected` | Enough peers to observe the network, but no suitable current ledger installed. |
| `syncing` | Fetching or reconciling the preferred validated ledger. |
| `tracking` | Following closes on a recent validated chain, with some readiness check still open. |
| `full` | The local closed ledger is current, and the validated and published heads advance together. |
| `proposing` | A configured validator that is `full` and passes the trust, quorum, clock and validation checks. Whether others trust it is their validator-list decision. |

A real branch change can produce `full -> syncing -> tracking -> full`. Repeated
flapping, a growing gap between closed and validated ledgers, an acquisition
that never moves, or acquisitions that keep restarting need investigation.

Losing readiness without a new target follows rippled's mode rules. A `full`
node with no usable consensus positions, an amendment or UNL block, or too few
peers demotes at once, and keeps its SHAMap nodes. The blocked and
zero-position cases request rippled's Connected mode; with a fresh validated
ledger the public label may read `syncing`, and a blocked node stays at
`connected`. Falling below `[network_quorum]` gives `disconnected` until the
peer count recovers. With `start_valid` the threshold is zero, so losing all
peers does not change the mode, but acquisitions pause until peers return.

On an empty database, quaxar may close a short local chain while the network's
preferred state tree is still being fetched. During that time `server_state`
can stay `connected`, local sequence numbers are not network progress, and
consensus diagnostics report a wrong LCL. Readiness starts only once a complete
preferred ledger is installed and the validated and published chain advances.

## Current-ledger acquisition

1. Trusted validations and peer status pick a preferred ledger hash.
2. NetworkOps holds the recovery decision while the registry runs one session
   per hash. Heavy acquisition work never runs on the NetworkOps strand.
3. The ledger header names the state-map and transaction-map roots.
4. For each map node, quaxar checks the NodeFamily tree cache, the fetch-pack
   cache and the NodeStore before asking peers.
5. Peer replies are checked by hash and added to the tree. A retained session
   keeps its frontier across retries. After cleanup, verified nodes stay
   reusable in the caches and the store.
6. When both maps are complete and match their roots, the ledger is added to
   history by hash, stored, and handed back through the registry. Validation
   support is updated only for validators still waiting on that exact sequence
   and hash. A late completion of an older, replaced validation stays reusable
   but does not restore that validator's old support. A durability failure
   withdraws provisional support. Removal always matches an exact hash.
7. At the accepted boundary, NetworkOps recomputes the preferred ledger and
   installs it only if it is complete and still compatible. LedgerMaster then
   applies its validation checks and advances the validated and published heads
   in order.

A hash-only anchor gains a sequence only from a verified header for that same
hash. Installing it moves the node to `tracking`. The published head may be
ahead of or behind the installed LCL; when both are on the same chain and
open-ledger timing is fresh, the node can become `full`. Later closes and
publications update the LCL and published identity separately. The
`need_network_ledger` startup latch clears only after an authoritative LCL
switch or a full-ledger publication, not when a fetch finishes.

Publication and promotion are separate. Once an LCL is installed, NetworkOps
forwards every chain-contiguous publication. In `tracking`, only a
non-divergent observation with fresh timing promotes to `full`. In `full`, newer
contiguous publications are recorded on every pass.

Execution is bounded by schedulers, worker pools, read brokers, mailboxes and
outbound credits; `[node_size]` does not limit the number of sessions.
`[node_size]` sets tree-cache capacity and age, maintenance cadence, the
history-fetch window, and some JobQueue defaults. A session can expire or be
replaced without losing its verified nodes: the registry is short-lived, the
NodeFamily and NodeStore are not. During a catch-up from empty, memory use
rises as the caches fill and can later level off or fall after sweeps.

## Preferred-ledger changes

The preferred hash can change while a node catches up. NetworkOps follows the
change; sessions keyed by hash keep their work. Older and newer sessions can
finish independently, and cleaned-up sessions still leave verified nodes in
the caches and store. After the anchor is installed, NetworkOps checks the
current preference again. A header or completed tree alone never authorizes
installation or publication.

A consensus timer view change does not turn its sampled hash into a recovery
target. It only requests rippled's mode demotion. The serialized
`checkLastClosedLedger` path picks, verifies and fetches the target, so a
passing timer observation cannot become a lasting anchor.

## History acquisition

Once the current chain is established, history is filled in without blocking
live validated-ledger advancement. `[ledger_history]` sets how much history to
fetch. `[node_db] online_delete` sets how much to keep: the fjall store prunes
continuously to the last `online_delete` validated ledgers, and deletes
relational rows below the same floor. The advertised `complete_ledgers` range
drops to that floor in the same step, so peers are never offered a ledger whose
nodes may be gone. During recovery, current-ledger work goes before history.

## Monitoring

```bash
quaxar status
quaxar sync-status
quaxar ledger-closed
quaxar ledger-current
quaxar fetch-info
quaxar get-counts
quaxar server-info
```

Take repeated samples and compare: the closed ledger, the open-ledger index,
the validated and published heads, acquisition completion counters, worker
pressure and mode transitions. A single `full` or `proposing` reading is not
enough.

Memory is not a correctness signal. It depends on `[node_size]`, cache
occupancy, the allocator, history and network activity. Rising memory and
NodeStore writes show work is happening, not that a map is complete, and a
steady memory plateau is normal once caches are full. Judge progress by
completed maps, an advancing validated and published sequence, and stable
modes. A synced node has a current LCL and consecutive validated and published
advances.

To get more log detail, raise the level and restore it afterwards:

```bash
quaxar log-level debug
journalctl -u quaxar.service -f
quaxar log-level info
```

The coordinator runs on its own `acquisition-owner` thread, separate from
NetworkOps, so rebuilding SHAMaps cannot delay consensus. Its optional shadow
runner (`QUAXAR_ACQUISITION_SHADOW=1`) only observes.

## Diagnosing a stuck node

Check in this order:

1. `quaxar peers` shows stable, protocol-compatible peers.
2. `quaxar validator-list-sites` and `quaxar unl-list` show usable trust data.
3. `quaxar fetch-info` shows sessions receiving nodes, not being recreated
   over and over.
4. `quaxar get-counts` shows SHAMap and NodeStore activity and bounded caches.
5. The closed, validated, published and acquisition-target identities are not
   drifting apart, and none is stuck while the others move.
6. Logs show no repeated Full/Syncing transitions. Check
   `last_recovery_lcl_decision` in `fetch-info` and the session completion and
   cancellation counters.
7. The service account can write the database and log directories, and the
   disk has space.
8. The host clock is synchronized.
9. `network_id`, validator list publishers and fixed peers all belong to the
   same network.

When reporting a defect, include `server_info`, `fetch_info`, `get_counts`,
recent logs, the commit from `quaxar version`, and a redacted config. Remove
validation seeds and all other secrets.
