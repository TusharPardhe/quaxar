# Testnet node demotion churn: root-cause investigation (2026-10-03 to 2026-10-05)

## Summary

- What happened: a non-validator testnet node kept dropping out of `full`, about
  4.3 to 4.6 times an hour at first and about 10 an hour in a later baseline,
  with validated-ledger stalls of 37 to 54 s.
- Causes: trusted validations reached the trie one async hop late; acquisition
  of the next ledger demoted the operating mode; the single acquisition owner
  held a lock that consensus needed every round, and did all ledger-data work
  on one thread; the reconcile pass re-ran on every wake; and a plain forward catch-up
  was treated as a ledger switch.
- Fixes: 3979ff71, fde21eca, 21ce4b92, be3524bf, 4a57d61c + b0680510, 24907eb7,
  960cce19, 2f4c5c11, ab86d3b0, and the forward-advance series aff8e68f,
  dfe7739d, 45cedc33, b61bb1b8, 3256a611, e1614ba2. All were on branch
  `sync/rippled-aug-sept-2026`, deployed to testnet and measured.
- Status: in steady state the node stays `full`. The remaining demotions are
  genuine: the observer built a minority ledger and must switch, or the
  preferred ledger was not resident and had to be acquired. One rare case
  remains where ancestry could not be proven because intermediate ledgers were
  not resident.

## Symptom

The node is a non-validator (`pubkey_validator=none`, quorum=5, VL count=1, 6
trusted validators). It demoted out of `full` about 4.3 to 4.6 times an hour. On
the `phasefix-fde21eca` binary there were 36 transitions to `full` in 8.34
hours. Each dip went full, syncing, tracking, full and lasted 2 to 7 s.

## Ruled out

- Chain oscillation. The validated LCL only moved forward, with no backward or
  competing-hash movement. `validated_seq` advanced in single steps (1051 single
  steps against 10 jumps of +2 per hour).
- The operating-mode state machine. The `(Full,TargetRequired)=>Syncing` fix
  (fde21eca, deployed and confirmed) was correct but minor. The main trigger was
  elsewhere.
- Acquisition of many ledgers. `live_sessions` was mostly 0, with an occasional
  5 to 7 during the short catch-up.

## Cause 1: validations reached the trie late (fixed in 3979ff71)

The demotions were `consensusViewChange()` firing exactly as rippled does
(`rcl_consensus.rs` around line 908: `mode != WrongLedger && preferred !=
prev_ledger_id`, the same as `RCLConsensus.cpp:311-314`). Given its inputs, the
demotion was correct. The problem was upstream: `getPreferred` briefly returned
the parent (sequence N-1) right after the node closed ledger N.

Evidence from repeated `lcl_audit` preferred-LCL samples:

- `validation_trie_preferred` = N-1 (what `getPreferred` / `getPrevLedger`
  sees).
- `validation_working_preferred` = N (correct, the ledger we just closed).
- `selected_trusted_validation_count` over 30 minutes:

  | Count | 6 | 4 | 2 | 3 | 5 | 1 | 0 |
  |---|---|---|---|---|---|---|---|
  | Samples | 537 | 137 | 99 | 77 | 62 | 55 | 11 |

  About 44% of samples had fewer than quorum (5) trusted validations counted for
  the current ledger.

When `trie_preferred` (N-1) resolves and our LCL N descends from it, the working
logic (`validations.rs:1085-1109`) correctly returns N. When the N-1 trie node's
winning child is not yet N, because N's trusted validations have not arrived and
been inserted, `getPreferred` returns the N-1 branch. Then preferred (N-1)
differs from prev_ledger (N), `consensusViewChange` fires, and the node demotes.
It is a timing race: we close N quickly, then ask `getPreferred` before enough
trusted validations for N are in the trie.

The relevant code:

| What | Where |
|---|---|
| `getPreferred` decision | `xrpld/consensus/src/rcl_support/validations.rs:1064` `get_preferred_lcl_diagnostic`; `trie.get_preferred(largest)` where `largest = inner.local_seq_enforcer.largest()` |
| LedgerTrie | `xrpld/consensus/src/model/ledger_trie.rs` (ported line for line) |
| View-change trigger | `xrpld/app/src/consensus/rcl_consensus.rs:908` |
| Fact to mode | `xrpld/acquisition/src/phase.rs` (TargetRequired is now phase-neutral) |

The questions I started from: when does the node insert its own closed ledger N
into the trie and advance `local_seq_enforcer`; does a non-validator's trie
advance in time from trusted peer validations alone (rippled's `checkAccept` /
`handleNewValidation` insert trusted validations, and `getPrevLedger` queries on
the next round); and does `getPrevLedger` consume `selected` (the working value,
which already returns N) or a separate stale trie read.

A sub-agent confirmed the cause. Trusted validations took an extra async hop:
the JtValidation job sent `ConsensusEvent::Validation` over a
`sync_channel(1024)` to a single shared event loop, which then added it. rippled
goes straight from `checkValidation` to `recvValidation` to `add`. The shared
loop also handled `LedgerDone`, so head-of-line blocking delayed trusted
validations past the next `getPrevLedger` read.

The fix:

- Added `driver::process_validation_inline(app, queued)` with the same verify,
  ingress and relay logic (`xrpld/app/src/consensus/driver.rs`).
- The JtValidationT/Ut job in `bootstrap.rs` now calls
  `process_validation_inline` directly and synchronously, as rippled does,
  instead of enqueuing `ConsensusEvent::Validation`.
- Removed the unused validation-forwarder thread, the `val_notify` channel,
  `set_validation_notify` and `direct_event_tx`. Overlay `on_validation` returns
  early when a router is installed, so the queue and forwarder path never ran in
  production.
- `ConsensusEvent::LedgerDone` is never emitted anywhere in the workspace, so
  the whole consensus event loop (`spawn_event_loop`, `consensus_event_channel`,
  `ConsensusEvent`) was dead. The acquisition and durable-handoff path persists
  ledgers itself (`inbound_completion_persisted` and others). The event loop was
  removed in the same commit.

Deployed to testnet (3.9.172.38) as `quaxar.valsync-3979ff71`, with
`quaxar.phasefix-fde21eca` as the rollback target. Over 41 minutes after
reaching `full`:

- One transition to `full` (the clean startup), against 4.3 to 4.6 an hour
  before.
- Zero full-to-syncing demotions in a 35-minute steady window (about 2 per 25
  minutes before).
- Once `full` (at about 324 s), it stayed there for 2136 s straight.
- In lockstep with the network: sequence 21253361 (age 4) to 21253364 (age 2) in
  9 s, `state=full`.
- `selected_trusted_validation_count=0` no longer occurred (11 times before; the
  minimum is now 1), so the ingestion delay was gone.

## Residual: solo closes on rounds with no proposers

After the validation fix, a few full-to-syncing demotions remained: 5 in 3
hours, 0 in the last 2. They had a different cause.

Traced at 19:48:38 to 19:49:12:

- The node closed ledger N locally in `consensus_mode=Observing` on its own
  transaction set (21254622, `tx_set_id=B35D6F17`, `open_tx_count=6`).
- Peers did not agree. `selected_peer_lcl_support` for the node's LCL fell from
  16 to 3 to 1 within one second, with 184 `preferred_lcl_selected` evaluations
  in 19:48:41 alone.
- The node started acquiring the network's ledger and transaction set
  (F5B58FC4), stalled for about 33 s at 21254621 while peers moved on to about
  21254627, then caught up in an out-of-order burst
  (`inbound_completion_persisted` for 22, 24, 25, 27, then 23; 10 out-of-order
  completions in 3 hours).
- During the stall the preferred LCL really did diverge, so the
  `consensusViewChange` / `PreferredLclDivergence` demotion was correct.
- `selected_trusted_validation_count` was 6 throughout, so validation ingestion
  was not involved.

The impact was small: rare, self-correcting, 0 in the last 2 hours, 96.9%
`full`, closing in lockstep with the network (one sequence every 3 s).

### Close time looked like the cause

- All 3206 accepts were `consensus_state=Yes`, with zero MovedOn, so this was
  not the recovery path.
- Divergent ledger 21254622: `consensus_tx_count=4`, `converge_pct=41`,
  `raw_close_time_self=844372119`, `raw_close_time_peer_votes={844372118:5,
  844372119:1}`, `effective_close_time=844372121`, `close_time_correct=true`.
- Five peers voted 844372118 and we kept our own 844372119; the effective time
  became 844372121. Close time is part of the ledger hash, so our ledger
  differed from the network's.
- The close-time vote loop (`consensus.rs:1012-1050`) matches rippled
  (`Consensus.h:1489-1600`): reverse iteration, `participantsNeeded`, self-vote
  only when Proposing, `av_ct_consensus_pct=75`. `effective_close_time` in
  `rcl_consensus.rs:1313-1325` comes from `result.position.close_time()` (raw
  844372119, our own), not from the voted `consensus_close_time`.
- Open questions at that point: why the loop left our position at 844372119
  instead of the 5-vote majority (perhaps a high `thresh_vote` at
  `converge_pct=41`, or `have_close_time_consensus` false despite the gate at
  `consensus.rs:856-858`), and why 844372121 matches neither vote.

### The real mechanism: rounds with zero proposers

- Divergent ledger 21254998: we built 0A048D3579 (`consensus_state=Yes`, 23
  transactions) and the network validated 3BA45A02.
  `raw_close_time_peer_votes={}`: no peer votes at accept.
- In that round's `phase_open`, `proposers_closed=0`, `proposers_validated=0`
  and `prev_proposers=6`. The next round had `prev_proposers=0`, then back to 6.
  The node lost every proposer and validator for 1 to 2 rounds and closed alone.
- Frequency: 4 zero-proposer rounds in 3209 (0.12%); 5 demotions in 3237 ledgers
  advanced (0.15%). They came in pairs about an hour apart (19:05, 20:09).
- With no peers, `check_consensus_reached` takes the `total==0` path and returns
  `reached_max`. After `ledger_max_consensus` the node declares Yes and closes
  on its own set, which the network rejects, so it reacquires and demotes.

Our `check_consensus_reached` (`functions.rs:103-123`) is the same as rippled's
`checkConsensusReached` (`Consensus.cpp:91-124`): `if total==0 { return
reachedMax }`. rippled's own comment says that reaching consensus this way
"means that the peer will likely desync". rippled would do the same with zero
proposers.

Two independent line-by-line reviews (mine and a sub-agent's) found no
difference from rippled in `shouldCloseLedger`, the `updateOurPositions`
close-time vote loop, the avalanche parameters (Init50/Mid65/Late70/Stuck95,
`av_ct_consensus_pct=75`, `min_consensus_pct=80`) or `effective_close_time`
binning. Also ruled out:

- Peer churn. `active_peers` was steady at 21 over 3 consecutive samples. The
  "peer_count=5" was `initial_peer_count=5`, the acquisition fan-out.
- Close-time rounding. `round_close_time` and `effective_close_time` are
  byte-exact with rippled's `roundCloseTime` / `effCloseTime` in
  `LedgerTiming.h` (`closeTime += res/2`, minus `epoch % res`, then
  `max(rounded, prior+1)`).
- Tree-cache tuning. The medium profile (`tree_cache_size=2097152`,
  `tree_cache_age=90`, `sweep_interval=60`) equals rippled's SizedItem table,
  index 2 (`src/xrpld/core/detail/Config.cpp:122-124`). `TaggedCache::sweep`
  holds the single mutex across the parallel partition sweep in both (rippled
  `TaggedCache.ipp:245-274`, ours `tagged_cache.rs:609` onward).
  `expiration_cutoff` is the same (`now - targetAge*targetSize/size`, minimum 1
  s).

What causes a round to see zero proposers was a stall of about 4 s on the
consensus thread (an observed gap from 20:09:39 to 20:09:43). The two
zero-proposer clusters were near large tree-node-cache sweeps (ThreadId 96, up
to 1.6M demotions per sweep about every 60 s). Proving whether a stock rippled
node on the same testnet would also hit these rounds needs a reference rippled
node there, which I did not have.

At this point the fixed bugs (3979ff71 validation ingestion, fde21eca operating
mode) had taken the demotion rate from 4.6 an hour to 0 in the trailing hour,
with 97.2% `full`, 99.85% ledger agreement and ledger age of at most 3 s.

## Cause 2: consensus-thread stalls behind the acquisition owner

### The cache is not the problem

- `node_object_cache` had `eviction_policy=disabled` and 221M reads, 100%
  misses. That matches rippled: `DatabaseRotatingImp::fetchNodeObject`
  (`DatabaseRotatingImp.cpp:142`) has no cache either; only the non-rotating
  `DatabaseNodeImp` caches. Both rely on the SHAMap TreeNodeCache.
- The tree-node cache at 11M to 29M entries is not a leak. `get_counts` showed
  `active_leaf` 7,902,355, about equal to `allocated_items` (SLEs) 7,901,830, a
  ratio of 1.39 nodes per item. The cache holds about one full current state
  tree, and this testnet's ledger has about 7.9M state entries. Structural
  sharing works (one leaf per SLE). A stock rippled node on this testnet would
  hold the same ~11M nodes and sweep the same volume.

The conclusion then was that every quaxar-specific hypothesis was either fixed
or matched rippled, and the remaining ~1.67 demotions an hour were rippled's
`total==0` solo close on rare zero-proposer rounds on a large-ledger testnet.
The stall investigation below showed there was more to fix.

### Lock contention during read bursts

A stall-watcher thread captured kernel stacks from 22:50:51 to 22:51:03, during
a 20 s stall stuck at sequence 21257912. The only runnable threads were `db
prefetch #2-6` and `acquisition-own`, all blocked in `futex_wait`
(`futex_do_wait`, `__futex_wait`, `do_futex`, `__x64_sys_futex`). That is mutex
contention. It is not disk I/O (`pread` uses `read_exact_at` positioned reads,
which need no lock) and not the cache sweep (the sweep thread, ThreadId 96, was
idle, and the stall came after the sweep finished).

The read fast path takes no lock: `NuDbBackend::fetch` calls
`find_bucket_entry`, and `read_bucket` / `pread_data` use
`FileExt::read_exact_at` on a persistent file descriptor. So the contended lock
was elsewhere: the NuDbBackend runtime `Mutex`, `bucket_cache` DashMap eviction,
the `burst_originals` `Mutex`, or the acquisition coordinator's single-writer
state mutex (where `acquisition-own` and `networkops-stra` serialize).

With `node_object_cache` disabled (221M reads, 100% misses, 835 s of cumulative
disk time), read bursts are as large as they can be. The stalls came about 20 to
30 minutes apart, each 8 to 54 s, and caused short node-behind demotions. The
host had `ptrace_scope=1` and no gdb or eu-stack, so only kernel stacks were
available and I could not name the userspace mutex from them.

The thread stacks pointed at the single global `RegistryInner` mutex.
`xrpld/app/src/ledger/inbound_ledgers/registry.rs:3` says "ONE global registry:
HashMap<Uint256, Entry>. A single Mutex protects..."; the field is `inner:
Arc<Mutex<RegistryInner>>` (line 741), taken through `timed_inner_lock` (line
90), which records the `registry_lock_wait` metric.

rippled (`InboundLedgers.cpp`) holds the map's `lock_` only briefly to find the
InboundLedger (the `sl` scope at line 163) and then releases it. The heavy
per-ledger processing runs as a JobQueue job under the per-InboundLedger lock
(`gotData` / `runData`, lines 203-206:
`addJob(JtLedgerData,...,[ledger](){ledger->runData();})`). The global lock is
for lookup only.

quaxar held the one global `RegistryInner` mutex across the owner's whole
per-ledger drain (`coordinator_drain_with_status`). Overlay packet ingress and
db-prefetch read completions all waited behind it. During an acquisition burst
(the node slightly behind, fetching several ledgers) the owner held the lock for
seconds, the db-prefetch and acquisition-own threads blocked in `futex_wait`,
the validated sequence stalled for 8 to 54 s, the node fell behind and demoted,
then caught up. The full fix is to narrow the global lock to map lookups and
move per-ledger processing onto per-entry locks and the job pool, as rippled
does.

### The fixes, in order

Each step below removed a measured bottleneck. Test counts are the suites that
passed for that change.

1. Non-blocking fact submission (21ce4b92, `quaxar.lockfix-21ce4b92`).
   `submit_coordinator_fact` tries `try_lock` first and falls back to a
   non-blocking control lane, for every consensus and NetworkOps fact submitter.
   Tests 189 + 69 + 250 + 7. Stalls dropped but did not stop (one 45 s gap and
   several 10 to 20 s stalls). A stack capture during a 20 s stall (00:08:30,
   stuck at 21259317) showed every `tokio-rt-worker` (consensus runtime) thread,
   `networkops-stra` and `db-prefetch` parked in `futex_wait`, while
   `acquisition-own` was the only running thread (`st=R`, cycling `futex_wake` /
   `futex_wait`). The owner was processing a whole multi-ledger burst in one
   serialized drain (inserting millions of SHAMap nodes and persisting them,
   slowed by 100% disk reads), and consensus waited until it finished. rippled
   runs per-ledger `gotData` / `runData` as separate JobQueue jobs that
   interleave with consensus.
2. Lock-free NuDB key header (be3524bf, `quaxar.nudbhdr-be3524bf`). The key
   header is served through an `ArcSwapOption` (`key_header_cache`), so reads do
   not wait on `store()`'s runtime `Mutex` during write bursts. nodestore lib
   tests 114 pass; 4 integration failures were pre-existing (identical on a
   clean HEAD). Stalls of 12 to 16 s remained. During a stall `acquisition-own`
   used 90% CPU and the disk was only about 6% busy. Load was 1 to 2.8 on 4
   cores, so 3 cores sat idle while one thread did all the burst work (SHAMap
   node insert and verify, NuDB write encoding, about 11.4k writes/s).
3. Batched, bounded read notify (4a57d61c plus follow-up b0680510,
   `quaxar.batchread-4a57d61c`). `perf` on the owner thread (dwarf) during a
   stall showed a futex wake storm: `futex_wake` / `try_to_wake_up` about 17%
   and `spin_lock_slowpath` 11%, with `async_fetch` and
   `NodeReadBroker::complete` as the top application frames, not hashing or
   disk. `submit_ready_to_node_store` issued one `async_fetch` per node, each
   taking the lock and calling `notify_one`. The fix adds
   `Database::async_fetch_batch` (one lock and a bounded notify) and routes the
   broker through it. The follow-up limits the wake to `min(admitted, threads)`,
   because `notify_all` woke too many. Tests 114 + 21 + 250. The storm shrank,
   but stalls continued and the owner rose to 99.9% CPU. The new profile spread
   across the `async_fetch_batch` wake (still about 16%),
   `MissingNodeContinuation::advance_with_budget` (SHAMap traversal, 8.8%),
   `NodeReadBroker::request_with_priority` (8.3%), `BrokerReadPort::try_submit`
   (7%), `TaggedCache::canonicalize_with` and `PartitionedUnorderedMap::get_mut`
   (about 9%), and `Instant::elapsed` / `clock_gettime` (4.8%).
4. Read volume. `get_counts` showed `node_reads_total` up by 543,000 in about 20
   s, about 27,000 reads a second, with `node_object_cache_hits=0`. Every
   acquisition was `reason=Consensus phase=Full`, about one a round. The node
   seemed to re-read a large part of the state tree from disk every round
   through the read broker and the owner. I checked the SHAMap descend path
   (`traverse/traversal.rs` `descend_no_store`): `get_child(branch)` returns the
   resident in-memory child without fetching, and only calls
   `fetch_cached_node_or_acquire_by_seq` when the child is not materialized in
   the current tree (a copy-on-write partial subtree). So the 8k to 27k reads a
   second are real on-demand fetches during ledger build and apply. Tree cache
   state: strong=214k against a 2M target, `track_size=10.8M` (weak references
   to live SHAMap nodes). `expiration_cutoff` ages entries at about 16 s because
   `track_size` (10.8M) is far above the target (2M) in
   `targetAge*targetSize/len`. That formula is the same as rippled
   `TaggedCache.ipp:253`, and the tuning (2097152/90/60) is rippled's medium
   SizedItem. A rippled medium node on a 7.9M-SLE ledger would see the same
   undersized cache, the same ~16 s aging and the same re-reads. The real
   difference from rippled is the single owner thread doing read brokering and
   traversal on one core (90 to 99% CPU, 3 cores idle), where rippled spreads
   ledger-data processing across the JtLedgerData JobQueue pool. At this point
   the deployed binary was `quaxar.boundednotify-177c4a41`.
5. Decode offload (24907eb7, `decodeoffload-24907eb7`). The `BrokerReadPort`
   read sink, which runs on the db-prefetch worker, now decodes with
   `make_from_prefix` and passes the decoded node through
   `ReadOutcome::Settled{node,decoded}`, so the owner skips decoding. This
   matches rippled, where `processData` decoding is off the serialized owner.
   Tests 250 acquisition + 189 inbound + 69 consensus + 114 nodestore. Stalls
   continued and the owner stayed at 90% CPU, so decoding was not most of the
   work. `get_counts` also confirmed the cache matches rippled: `treenode_track`
   (map) 8.47M, `weak_in_map` 7.76M, about equal to `shamap_active_nodes` 8.04M
   (the difference is negative). The weak entries are live SHAMap nodes held by
   the current trees, not retained garbage. Node `full` 82 to 97%.
6. Lock-free coordinator status mirror (960cce19,
   `quaxar.statusmirror-960cce19`, 2026-10-04). `coordinator_installed()`,
   `coordinator_snapshot()` and `coordinator_validation_recovery_latch()` all
   took `self.coordinator.lock()`, the same mutex the acquisition owner holds
   for its whole multi-second drain. NetworkOps and consensus call them every
   round, so consensus waited behind the owner. Now the owner publishes
   lock-free `ArcSwap` mirrors (installed flag, `RunnerSnapshot`, recovery
   latch) at install, after every drain turn, after every synchronous fact
   application (the `submit_coordinator_fact` fast path) and after
   `coordinator_acquire_inner`. Consensus reads the mirrors without locking.
   Tests 189 inbound_ledgers + 69 consensus + 250 acquisition + 7
   operating_mode. Over 3.1 hours on testnet:
   - `full_pct` 96.9% (12 transitions in 3.1 hours).
   - About 3 to 5 demotions an hour, down from about 10 (a 60 to 70% cut).
   - Validated gap over 1578 ledgers (90 minutes): median 3 s, p90 4 s, p99 5 s,
     max 26 s. Only 5 stalls of 8 s or more (0.3%); lockstep 99.7% of the time.

   During the remaining stalls, `acquisition-own` was CPU-bound:
   `async_fetch_batch` about 20%, `futex_wake` / `wake_up_q` / `try_to_wake_up`
   about 15%, `MissingNodeContinuation::advance_with_budget` about 10%,
   `read_broker::request_with_priority` about 8%. The read notify was already
   batched (`notify_one` times `min(admitted, threads)` per batch). What
   remained was the owner's single-threaded SHAMap drain during multi-ledger
   catch-up; `networkops-stra` still showed `futex_do_wait` in these bursts, but
   less often and for less time. Rollback: `quaxar.decodeoffload-24907eb7`.
7. Parallel ledger-data apply (2f4c5c11, `quaxar.parallelapply-2f4c5c11`,
   2026-10-04). The owner applied every session's batched NodeStore read
   completions one after another (`plan.on_read` into `engine.apply_read`, the
   SHAMap attach), then ran each session's traversal. rippled runs each
   `InboundLedger::runData` as its own JtLedgerData job (`JobTypes.h`:
   `add(JtLedgerData,"ledgerData",3,...)`), so up to 3 ledgers' nodes are
   decoded and attached in parallel. `on_read_batch` (`runner.rs`) now groups
   read completions by session and applies each session's reads on a bounded
   pool of 3 threads (`LEDGER_DATA_PARALLELISM = 3`, threads
   `ledger-data-{0,1,2}`). This is safe because each session owns a separate
   SHAMap tree (`engine: Box<dyn TreeEngine + Send + Sync>`) and `apply_read`
   touches only that session's engine. Header reads and all shared runner state
   (ids, peer_view, stats, effects, resuming traversal through `run_plan_turn`)
   stay serial on the owner, which keeps the single-writer rule. A batch with
   one session is applied inline. Resume and stale results fold back serially
   through a `BTreeSet`, so the result is deterministic. Tests 250 acquisition +
   189 inbound_ledgers + 69 consensus and a full build; 2 unrelated failures in
   bootstrap/overlay_runtime were pre-existing (checked with `git stash`). Over
   1.04 hours on testnet:
   - `full_tr` = 1: it reached `full` once and never dropped.
   - 0 demotions an hour (status mirror: 3 to 5; original: about 10).
   - Validated gap over 1017 ledgers (60 minutes): median 3 s, p90 4 s, p99 5 s,
     max 5 s, with no gaps of 8 s or more (the status mirror had 5 in 1578
     ledgers, including 13 to 26 s).
   - No `wchan` stall captures in the whole window; `networkops-stra` never
     blocked behind the owner.
   - The 3 ledger-data pool threads stayed up.

   Rollback: `quaxar.statusmirror-960cce19` or `quaxar.decodeoffload-24907eb7`.

Across this part of the investigation demotions went from about 10 an hour to 0,
and the maximum validated-sequence gap went from 37 to 54 s down to 5 s.

## Cause 3: the reconcile pass re-ran on every wake (fixed in ab86d3b0)

I read the live log at the exact moment of the remaining ~1/hr demotion:

```
consensusViewChange: demoting to Connected (preferred ledger differs)
 current_mode=Tracking requested=<old parent 21279159> preferred=<21279170>
```

There were two layers:

1. This node is a non-validator observer. Its local consensus sometimes builds a
   minority ledger that loses to the quorum-backed sibling (`LCL_AUDIT observer
   local child vetoed for quorum-backed canonical sibling`,
   `observer_quorum_alternate_same_seq` in `rcl_consensus.rs:1849`). It defers
   to the validator quorum and waits for validation adoption to move it onto the
   canonical chain. The view-change demotion that follows (preferred differs
   from the local parent) matches rippled (`RCLConsensus.cpp:313-316`) and is
   expected when an observer loses a round.
2. The fixable part. While consensus sat in `Accepted` waiting for validation
   recovery, `should_run_end_consensus_reconciliation` checked only
   `phase==Accepted`. The full preferred-LCL computation and
   `cycle_obsolete_peer_statuses` re-ran on every strand wake (heartbeats,
   proposals, validations): 540 log lines and dozens of identical
   `preferred_lcl_already_local` evaluations in one second. That used the
   consensus strand's own CPU, delayed the validation that would move it
   forward, and stretched a one-round divergence into a 42 s validated-sequence
   gap.

The fix (`quaxar.edgetrigger-ab86d3b0`) runs the endConsensus / preferred-LCL
reconciliation only when the `(closed_ledger_hash, valid_ledger_seq)` signal
changes. Within an Accepted dwell where neither changed and no registry
completion arrived, the pass would do nothing, so it is skipped. rippled runs
endConsensus once per accepted round, not once per wake.

Compared with the parallel-apply baseline:

- The spin is gone: at most 1 `preferred_lcl_already_local` a second (was
  dozens). Log lines during a divergence went from 540 to 299.
- 0 `consensus_view_change_demotion` events in 30 minutes.
- The same observer round loss happened again (a veto at 19:16:53), but recovery
  took 13 s instead of 42 s, and the validated chain went straight back to 3 to
  4 s lockstep.
- p99 validated gap 4 s (was 5 s).

Tests 69 consensus + 189 inbound_ledgers + 124 network. Rollback:
`quaxar.parallelapply-2f4c5c11`.

## Parity audit of the remaining dips (2026-10-04, late)

The goal was zero oscillations while keeping rippled parity. I did a
line-by-line audit with citations, with a separate sub-agent audit of close and
accept timing. The short full, syncing or connected, tracking, full dips match
rippled at every level:

- Close and accept timing, all ConsensusParms (`ledgerMIN_CLOSE`, `IDLE`,
  `MIN_CONSENSUS`, `MAX_CONSENSUS`, avalanche, `minCONSENSUS_PCT=80`), the
  close-time resolution ladder, `effCloseTime` / `roundCloseTime` rounding, and
  observer dispute-vote adoption (yays > nays) all match rippled
  (`Consensus.h/.cpp`, `ConsensusParms.h`, `LedgerTiming.h`, `DisputedTx.h`).
  Only abnormal zero or negative close-time edge cases differ, and normal
  testnet operation never reaches them.
- `get_prev_ledger` calls `consensusViewChange()` when preferred differs from
  `prev_ledger_id` and the mode is not WrongLedger, exactly as
  `RCLConsensus.cpp:303-317`.
- `checkLastClosedLedger` matches `NetworkOPs.cpp:2072-2162`:
  `peer_counts[our_hash]+=1` when mode is at least Tracking, `getPreferredLCL`,
  demote on `switchLedgers`, the `canBeCurrent` / `isCompatible` gate before
  demoting, and `getLedgerByHash` (resident) before acquiring.
- rippled's own `endConsensus` (`NetworkOPs.cpp`) demotes to CONNECTED on an LCL
  switch (`ledgerChange=true`) and promotes back through TRACKING to FULL over
  the next 1 to 2 rounds; both promotion blocks require `!ledgerChange`. That
  gives the same short dip we see.

Measured on `edgetrigger-ab86d3b0` over 2.9 hours: `full_pct=96.6%`, but the
dips added up to only about 26 s (syncing 4.3 s and tracking 21.6 s across 14
transitions), so about 99.75% `full`. Closes were in lockstep (2 to 5 s, against
testnet's 3.5 s). Persistence took 1.7 to 7.5 ms per ledger, sometimes 26 to 35
ms. Local-closed tracked validated, often one ahead. About 5 demotions an hour:
about 1.25 from observer vetoes, and the rest from local-closed briefly trailing
validated by 3 to 4 on a heavier ledger, followed by the rippled-style switch
and demote.

So zero oscillations and full rippled parity conflict. Removing the dips
completely would mean suppressing the LCL-switch demotion, which parity rules
out.

## Cause 4: forward catch-up treated as a switch

### First version (aff8e68f, dfe7739d)

This change removes spurious demotions and keeps rippled's demotion for real
forks. On an LCL switch, skip the FULL-to-SYNCING/CONNECTED demotion when the
switch is only a forward catch-up: our consensus parent or local-closed ledger
is a true ancestor of the newer preferred ledger on the same validated chain. To
confirm it, the resident preferred ledger looks down its skip list to our
parent's sequence (`Ledger::hash_of_seq`, rippled `areCompatible` / `hashOfSeq`
semantics). If the hash there equals our parent's hash, it is a forward advance
and the node does not demote. It applies to both demote paths: `rcl_consensus`
`get_prev_ledger` / `consensusViewChange` and the `network_ops_strand`
`reconcile_preferred_lcl` switch. The first version (aff8e68f) used
`is_compatible`, which returns false when the parent trails the validated anchor
by many ledgers, exactly the case that oscillated, so dfe7739d switched to true
`hashOfSeq` ancestry.

Real divergence still demotes as in rippled: a non-resident preferred ledger
(must acquire), a same-sequence sibling (observer veto or fork), or a different
ancestor at our sequence.

Measured on `quaxar.ancestry-dfe7739d` over 2 hours: `forward_advance_no_demote`
fired 11 times (11 spurious demotions avoided), demotions about 2 an hour (from
about 5), and all 4 remaining view-change demotions were real (1 with
`preferred_resident=None`, so acquisition was required, and 3 where our
local-closed ledger was a vetoed fork sibling, so `hashOfSeq` did not match).
There were 11 vetoes in 2 hours (observer minority ledgers; the count depends
on network contention). `full_pct` was 92.8%, pulled down by the cold start.
Tests: 69 consensus, 124 network, 189 inbound_ledgers and 7 operating_mode
pass. Rollback: `quaxar.fwdadvance-aff8e68f` (the `is_compatible` version) or
`edgetrigger-ab86d3b0`.

### Ancestry from the validated ledger (b61bb1b8)

The ancestry check still missed real forward advances. Neither the newly adopted
preferred ledger's state map nor the ledgers between our trailing local-closed
ledger and the preferred one were resident, so neither `hash_of_seq` nor a
parent-chain walk could confirm ancestry, and the node demoted. Example: at
01:58:37 a demotion from Full, previous sequence 21287108, `preferred_resident`
sequence 21287112 (resident, 4 ahead, no veto), `forward_advance=0`.

The fix (`quaxar.valskip-b61bb1b8`) makes `is_forward_ancestor` ask the live
validated ledger first. Its state map is always materialized, so it can look
down its skip list to our sequence. If the validated chain's hash at our
sequence equals our hash, our ledger is on the validated chain, so this is a
forward catch-up and the node does not demote. The parent-chain walk and the
candidate skip list stay as second and third fallbacks. Both demote paths share
it.

Measured on `valskip-b61bb1b8` over 1.38 hours in steady state:

- `full_tr=1`: it reached `full` once after startup and never dropped.
- 0 demotions in the last hour, and 0 after the first ~6 minutes of startup
  catch-up.
- 6 `forward_advance_no_demote` and 6 vetoes in 2 hours, all with zero mode
  demotions.
- Total time outside `full`: syncing 2 s and tracking 4 s, 6 seconds over the
  run, all during startup.
- The validated sequence never went backward, and there were 0 wrong-ledger,
  invariant or fork errors.

Tests 69 consensus + 124 network + 189 inbound_ledgers + 7 operating_mode.
Rollback: `quaxar.fwdwalk-45cedc33`, `fwdadvance-aff8e68f` or
`edgetrigger-ab86d3b0`.

### State at the end of the five iterations (2026-10-05)

The fixes in this phase (branch `sync/rippled-aug-sept-2026`, all tested,
deployed and verified on testnet):

| Commit | Change | Effect |
|---|---|---|
| 960cce19 | Status mirror: consensus status reads (installed, snapshot, recovery latch) go through lock-free `ArcSwap` mirrors instead of the owner's drain mutex | Removed the 37 to 54 s validated-ledger stalls and about 10 node-behind demotions an hour |
| 2f4c5c11 | Owner parallelization (rippled JtLedgerData model): per-session SHAMap read apply on a bounded 3-thread pool | Removed owner-drain throughput stalls |
| ab86d3b0 | Edge-triggered endConsensus reconciliation | Stopped the per-wake preferred-LCL recompute during an Accepted dwell |
| aff8e68f, 45cedc33, b61bb1b8, 3256a611 | Forward-advance no-demote: no mode demotion when the switch is a pure forward catch-up, with ancestry confirmed through the LedgerMaster hash-by-sequence history index (`get_ledger_by_seq`), which does not depend on state maps and holds up while the validated chain advances quickly. Both demote paths. | Removed spurious forward-advance demotions |

On `histidx-3256a611` over about 2.5 hours the node was about 99% `full`
(`full_pct` 93 to 95% including one cold start; steady-state time outside `full`
was seconds). Five forward-advance demotions were avoided. Every remaining
demotion was real and needed for correctness:

- acquire-required: the preferred ledger was not resident and had to be
  acquired;
- same-sequence fork: previous sequence equals preferred sequence with a
  different hash, so the observer built a minority ledger and must switch to the
  quorum;
- veto-correlated: our closed ledger was a minority fork and must be switched.

The chain never went backward, with 0 wrong-ledger, invariant or fork errors.
Tests 250 acquisition + 189 inbound_ledgers + 69 consensus + 124 network + 7
operating_mode.

Observer minority ledgers are inherent. A non-validator observer under
transaction contention sometimes resolves disputed-transaction avalanche votes
to a different set from the quorum, as rippled would, loses the round, and must
switch and demote. Suppressing those demotions would leave the node on a ledger
known to be wrong. This node has `pubkey_validator=none`; the only way to remove
genuine-fork demotions as well is to run it as a proposing validator, which
needs testnet UNL trust.

Net result: from validated-ledger stalls and about 10 demotions an hour to about
1 to 2 genuine observer-fork recoveries an hour, with the node about 99 to 100%
`full` and on the correct chain.

### Checking every ancestry source (e1614ba2)

A live check of `histidx-3256a611` found one more resident-and-ahead demotion
(06:23:57, previous 21291837, preferred 21291841). The forward-advance check
declined because the primary check, the validated-chain index, could return
early with a stale or None answer when our local close was ahead of the
validated index.

The fix (`quaxar.allsrc-e1614ba2`) restructures `is_forward_ancestor` so that a
negative answer from one source never ends the check. It tries every source, and
only a positive match exempts the switch:

1. the LedgerMaster hash-by-sequence history index;
2. the live validated ledger's skip list;
3. the preferred descendant's own parent-hash chain walk (authoritative for its
   own ancestry);
4. the descendant's skip list.

It also logs `event=forward_ancestor_unconfirmed` when it declines, so every
remaining demotion can be classified.

On `allsrc-e1614ba2` over 1.43 hours there were 7 demotions, each classified
by the new event:

- 1 acquire-required (preferred not resident, at startup).
- 4 proven forks. The parent walk of the resident preferred ledger (source 3)
  reached our sequence and found a different hash, so our local ledger was off
  the validated chain and the demotion was correct. 2 vetoes correlate.
- 1 `forward_ancestor_unconfirmed` (07:48, previous 21293341, preferred
  21293350). The preferred ledger was resident, but 21293342 to 349 were not,
  and neither the index nor the skip lists could confirm ancestry, so the node
  demoted to be safe. This may have been a forward advance that could not be
  proven; it is not a proven fork.

So 6 of 7 were proven genuine, and 1 was the rare case where the intermediate
ledgers were not resident. The chain never went backward, with 0 wrong-ledger or
invariant errors, and the node was about 99% `full`. Rollback:
`quaxar.histidx-3256a611`.
