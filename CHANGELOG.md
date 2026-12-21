# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/).

## [Unreleased]

### rippled develop sync, December 2026 part 2

- rippled develop sync `7057cff334..02092423c4` (Dec 1-21; 91 commits, 44
  code or test). See docs/incidents/2026-12-21-rippled-dec-2026-sync-2.md.
- **Consensus, under `fixCleanup3_6_0`:** confidential-MPT outstanding check
  (#8953), no IOU issuance to unauthorized holders (#8650), explicit
  persistent deletes across tec resets and no self-crossed offer removal on
  failure (#8739, #8772), AccountDelete on unowned entries (#8869).
- **Serialization:** 3-byte VL lengths above 918,744 bytes are refused, as in
  rippled 3.5.0; `STValidation::is_valid` no longer panics on a
  re-serialization failure.
- **Peers:** `get_node_fat` stops at the reply's node limit (#8656).
- **RPC:** `book_offers` and `get_aggregate_price` error order and ledger
  fields (#8626); `account_objects` deletion blockers (#8869); fee autofill
  falls back to the ledger base fee (#8725).

### Fixed

- **Consensus:** a Payment on the path branch (SendMax, Paths or an IOU
  amount) creates a missing destination account before RippleCalc, as rippled
  `Payment::doApply` does. Before, a cross-currency payment that funded a new
  account failed with tecPATH_DRY (mainnet fork at 109090059). See
  docs/incidents/2026-12-19-mainnet-fork-captures-review.md.

### Added

- `scripts/repair_sparse_capture.py` adds the read-only entries a fork capture
  misses (Tickets, Delegates, domain Credentials, book directory pages).
- `QUAXAR_REPLAY_TRACE` prints per-transaction results from the sparse replay
  harness, including each inner Batch transaction.

### rippled 3.5.0 sync

- All 114 rippled 3.5.0 commits that never reached `develop` are now
  ported or classified. See
  docs/incidents/2026-12-05-rippled-3.5.0-sync.md.
- **Consensus:** the `fixCleanup3_5_0` behaviour now matches rippled 3.5.0:
  - LPToken pool-asset authorization.
  - AMMBid LPToken floor and nonzero price.
  - Payment strand fills, overflow handling and funded-offer retention.
  - Canonical paths (temBAD_PATH) and array element types (temMALFORMED).
  - Weak Ed25519 keys.
  - The Batch sequence check.
  - PaymentChannel, Escrow, LoanSet and LedgerStateFix checks.
  - TransfersNotFrozen issuer grouping.
  - The NFToken page walk.
- **Without an amendment:**
  - The transaction size limit is 918,744 bytes.
  - Oversized metadata gives tecOVERSIZE or tefTOO_BIG instead of a panic.
  - STObject/STArray end markers are required.
- **Peer DoS hardening:**
  - Per-type message limits are checked before parsing.
  - LZ4 frames may expand at most 255×.
  - The send queue counts bytes (busy at 32 MiB, fail at 128 MiB).
  - Replies to TMGetLedger and TMGetObjectByHash have byte budgets and are
    charged by size.
  - Replies and fetch packs are accepted only when this node requested them.
  - Squelches are capped at 1,000 per peer.
  - Manifest intake is bounded, with a probation tier for unlisted
    validators.
  - Duplicate validations are dropped before parsing.
  - Validations from signers on no list are not tracked, and
    `seq_enforcers` is pruned.
- **Validators:**
  - Validators are tracked by master-key NodeID.
  - A validator stops when its own key is revoked or replaced.
  - Publisher revocations survive a restart.
  - Validator lists use the same wire format as rippled.
- **RPC:**
  - `owner_info` is admin-only.
  - `account_currencies` and `noripple_check` have markers.
  - JSON-RPC batches hold at most 100 entries.
  - WebSocket messages over 1,000,000 bytes are closed with 1009.
  - `subscribe` supports `accounts`, `accounts_proposed`, `books` and
    `account_history_tx_stream`, with rippled's caps.
  - path_find updates are pushed.
  - `simulate` reports tecOVERSIZE.
- **New config:** `[disabled_public_rpcs]`, `[local_load_fee_updates]`,
  `[ledger_build] max_cached_items`, `[max_subscriptions_per_connection]`.

### Added

- Public URLs: `[public_url]` and the admin-only `public_url` RPC give the
  node's JSON-RPC/WebSocket API a `https://<name>.quaxar.xyz` URL through the
  quaxar relay, with no open port. Forwarded traffic is served in-process by a
  port policy with no admin networks, credentials or gateways, so it is never
  admin; only five request headers pass; body/message 1 MiB, 256 streams and
  30 s caps. The Ed25519 name key is `[database_path]/public_url.key` (0600,
  never overwritten, refused if readable by others).
- Public URL accounts: `quaxar public-url status|start [--name]|stop|release
  [--yes]|login [--no-browser]|logout` and the `quaxar login` alias. Custom
  names need the node's key linked to a quaxar account (Google sign-in on
  the dashboard, device-code flow); random names need none. The
  `public_url` RPC gains `login`, `login_status` and `logout` (signed
  `/v1/link/start|poll|remove` calls to the relay over verified HTTPS; the
  secret link code never leaves the node), status gains `login` and `relay`,
  and the relay errors `login_required` and `name_limit` stop the client.
- CLI overhaul (`quaxar-cli`). One output style for every command (2-space
  layout, quaxar.xyz colours, borderless tables, `error:`/`hint:` messages
  that name the URL), a QUAXAR banner, and `--json` / `--no-color` global
  flags (`NO_COLOR` and non-terminal output also disable colour). Exit codes
  are 0 ok, 1 failure, 2 usage error, 3 `health` degraded. See docs/CLI.md.
- New commands: `account info|lines|offers|objects|nfts|channels|currencies|tx`,
  `tx`, `submit` (blob, or sign-and-submit to a local node only), `sign`,
  `simulate`, `wallet-propose`, `book-offers`, `amm-info`, `gateway-balances`,
  `deposit-authorized`, `noripple-check`, `ledger-entry`, `ledger-accept`,
  `ledger-request`, `peer-reservations add|del|list`, `manifest`, `logs [-f]`,
  `completions <shell>`, `run` (start the node; `run --help` lists the
  startup flags), `status --watch`, `amendments show` and
  `amendments vote <name> accept|reject`. `server-info`, `get-counts`,
  `fetch-info`, `consensus-info` and the other raw-JSON views are formatted;
  `--raw` / `--json` give the JSON.
- rippled-style positional commands: `quaxar server_info`,
  `quaxar account_info <address>`, `quaxar feature <name> reject`, ...
  `rpc_cmd_to_json` now parses every rippled `kCommandArray` method with
  rippled's parameter positions and adds the config port's
  `admin_user`/`admin_password`.
- `quaxar cli` runs every command with arguments, keeps history in
  `~/.quaxar_history`, and asks before `stop` and amendment votes.
- `--limit N` on `peers`, `validators` and `amendments`.

- `[debug_logfile]` is honoured, as in rippled. A `quaxar-log-writer` thread
  writes the node log to that file through a bounded queue (lines are dropped
  and counted, never blocking) and rotates it at 256 MB, keeping 8 files.
  Relative paths are relative to the config directory. Without the section the
  node logs to stdout as before. (#150)
- `strand_turn_slow` carries `host=` with the major page faults and PSI stall
  milliseconds (memory, io, cpu) during the turn; `strand_step_slow` carries
  `majflt`. (#150)
- Consensus-thread timing logs: `strand_step_slow` (a named step >= 250 ms),
  `strand_turn_slow` (a turn's work >= 1 s, with a per-section breakdown) and
  `update_positions_slow` (>= 100 ms). (#149)
- Signed snapshots: `snapshot-keygen`, `sign-snapshot`, and `load-snapshot
  --trusted-key/--require-signature/--check-ledger`, with a detached Ed25519
  `<file>.sig`. The snapshot format is unchanged. (#149)
- `get_counts` `memory` section: charged components (SHAMap nodes and items,
  fjall cache and memtables), jemalloc allocated/resident, process RSS, and
  the gaps between them (`untracked_bytes`, `allocator_overhead_bytes`,
  `rss_minus_resident_bytes`). (#149)
- `validator-keys set-domain <domain>` and `validator-keys attest-domain`,
  matching rippled's validator-keys tool: a new token whose manifest carries
  sfDomain, and the `xrp-ledger.toml` attestation over
  `[domain-attestation-blob:<domain>:<master key>]`. (#147)
- fixCleanup3_6_0 registered as supported (rippled #8681). (#148)
- `validated_ledger_missing` and `validated_ledger_available` (with
  `waited_ms`) log how long a ledger named by a trusted validation takes to
  become usable. (#146)
- `tools/fjall-rebuild` copies a stopped store into a new one with the current
  nodes keyspace options and compacts it (#143). `--reachable` keeps only
  nodes reachable from retained ledgers or named by the pruning bookkeeping,
  which drops nodes leaked before #145 and #156 (#165).
- `[node_db] journal_mb` (default 128, minimum 64) sets fjall's journal size;
  it applies on restart. (#174)
- `server_info` `load.job_types` reports `per_second`, `peak_time`,
  `avg_time` and `over_target` from a port of rippled's `LoadMonitor`. (#171)
- `consensus_info` reports the consensus round in rippled's
  `Consensus::getJson` shape; it returned `{"info": {}}` before. (#169)
- `ledger_save_failed` and `ledger_save_recovered` log events with failure
  counts. quaxar keeps validating when a validated ledger fails to save, where
  rippled exits. (#158)

### Changed

- RPC requests are charged to the client that sent them, at rippled's rates
  (reference 20, medium 400, heavy 3000, malformed 100), on HTTP, `/v2/batch`
  and WebSocket. A client over the warning threshold gets `"warning": "load"`;
  over the drop threshold it gets HTTP 503 "Server is overloaded" or a
  WebSocket close "threshold exceeded". Admin and identified clients are not
  limited. RPC and peers share one resource manager, and `blacklist` reports
  it. Non-admin load tests from one IP now hit these limits.
- `tooBusy` counts RPC requests waiting for a lane along with queued jobs at
  `JtClient` priority or higher, so rippled's limit of 500 covers the same
  work. The quaxar-only "lane full and server unhealthy" gate is removed.
- Requests over 1,000,000 bytes are rejected before parsing (rippled
  `kMaxRequestSize`).
- Without `[node_size]`, the node size is chosen from RAM and hardware
  threads as rippled does (6/8/12/24 GiB floors, capped at threads / 2);
  standalone stays `tiny`. This changes cache sizes on hosts that relied on
  the old `medium` default.
- The peer handshake signs with the node identity from `[node_seed]` or the
  wallet database, the same key `server_info` reports as `pubkey_node`.
  It was a random key per process.
- `peers` returns rippled's fields (`cluster`, `name`, `load`, `protocol`,
  `version` from the peer's User-Agent or Server header, `network_id`,
  `server_domain`, `complete_ledgers`, `track`, `ledger`, `status`,
  `metrics`) and the top-level `cluster` object.
- Cluster members exchange `TMCluster` reports every 10 seconds, and a
  node sets its cluster fee from the members' fresh reports, as in rippled.

- A panic hook sends emulated C++ exceptions (panics caught by
  `basics::contract::try_catch`, e.g. the `mulRatio` overflow that becomes
  tecINTERNAL) to the node log at info (`target: exception`) instead of
  stderr/journald. Any other panic is logged as an error and still printed to
  stderr. Flow, AMM offer, offer crossing, invariant, transactor math and
  manifest parsing catches use `try_catch`. (#155)
- rippled develop sync to `58b73715c7`: receiveTimestamp is no longer sent
  (#8702); object-by-hash replies no longer echo nodeID as index (#8701); a
  repeated single-value config section fails startup (#8669); `log_level`
  rejects non-string `severity`/`partition` with `invalidParams` (#7595).
  See `docs/incidents/2026-11-11-rippled-nov-2026-sync.md`. (#148)
- rippled develop sync `58b73715c7..82217fbd0a` (Nov 11-20). A failed ledger
  database write clears the ledger's save state so a retry runs (rippled
  #8662), and the SAVED flag lives in the shared HashRouter. No ledger results
  change. See `docs/incidents/2026-11-21-rippled-nov-2026-sync-2.md`. (#157)
- rippled develop sync `4087861411..1f46f75318` (Oct 2026 part 3), with the
  XChainBridge removal and rpc-spec parity. (#126)
- rippled develop sync `ede8af8191..4087861411`. See
  `docs/incidents/2026-10-16-rippled-oct-2026-sync-2.md`. (#93)
- Config parsing matches rippled (#92):
  - `[ledger_history]` defaults to 256.
  - `[fetch_depth]` is read and bounds the ledgers served to peers.
  - `[compression]` and `[ledger_replay]` default off and are applied.
  - `[beta_rpc_api]` gates API version 3; an invalid `api_version` is
    rejected with `invalid_API_version`.
  - `[ssl_verify]`, `[ssl_verify_file]` and `[ssl_verify_dir]` apply to
    outbound HTTPS.
  - Per-port `send_queue_limit` is applied.
  - Numeric `[node_size]` is accepted.
  - Unknown `[features]`, malformed values and setting both reduce-relay vp
    keys fail startup.
- The RPC command-line client uses the configured admin port. (#92)
- Node deletes in the fjall store write weak tombstones and nodes are
  write-once, so deletes no longer pile up in the level above the bottom. The
  `compaction_base_mb` default is now 2048 and the sizing formula is a quarter
  of the live data. The mainnet validator's store had grown from 6.4 GB to
  12.76 GB in 17 hours. (#174)
- The consensus heartbeat ticks on whole wall-clock seconds (#183). In the
  establish phase it ticks one interval after the local close, so a validator
  that closed late gets back on the others' cadence (#185). Still one tick per
  second, with no consensus rule change.
- HashRouter expires suppressions in touch order, as rippled's
  `aged_unordered_map` does. Each insert used to scan the whole map, which was
  45% of overlay-thread CPU at 300 TPS on an r4 validator. (#184)
- Cheaper field, amendment, keylet and rules lookups on the transaction hot
  path. (#182)
- Open and consensus ledger bases are read through CachedSLEs, as rippled's
  OpenLedger does. (#181)
- Dirty ledger nodes are persisted in one walk, and node existence is checked
  in parallel. (#180)
- `ledger_delta` metadata JSON is built only while the stream has
  subscribers. (#179)
- RPC reads of SQLite use a WAL read-only connection beside the writer, so
  `tx_history`, `account_tx` and `tx` no longer wait for ledger saves. (#164)
- RPC fee reports read the TxQ with `try_lock` and no longer wait on the
  queue mutex; `fee` reads the live queue and open ledger. (#161)
- RPC reuses the last 4 node-store-attached older ledgers across reads. (#172)
- Faster not-found state reads, binary `account_tx` and ledger transaction
  dumps. (#160)
- Coordinator peer reports and heartbeat facts are sent once per second, as
  rippled's heartbeat does, instead of on every strand wake (about 22% of the
  consensus thread's time on mainnet). (#142)
- Publication runs on a dedicated `ledger-advance` worker, as rippled's
  JtAdvance does, instead of in the consensus strand. (#124)
- Consensus-thread work that rippled does not do there is gone: signature
  checks are cached through the HashRouter, BookStep reads the order book
  lazily, and the heartbeat no longer waits for the acquisition owner. The
  TreeNodeCache uses the fixed `node_size` target. (#123)
- SHAMap snapshots share immutable subtrees instead of deep-copying them, and
  relay-history expiry runs at most once per second. The mainnet validator had
  been dropping out of `full` about 33 times an hour. (#114)
- Peer reply nodes are looked up in the NodeStore off the acquisition owner,
  as rippled's `fetchNodeNT` does, so nodes already on disk are not written
  again (about 12k duplicate writes/s on a cold mainnet catch-up). (#105)
- The docs were rewritten for accuracy and plain language, with the 28 Nov
  throughput report, the mainnet RPC latency report and the TPS test plan
  added (#189). The README quotes the live validator's memory (#190), and the
  docs link the website benchmarks page (#192).

### Removed

- The `[node_db]` keys `prune_mode`, `prune_batch` and `verify_interval` are
  now fixed internals. (#92)
- The `[rpc_ip]` and `[rpc_port]` config sections are gone; use
  `--rpc_ip`/`--rpc_port`. `quaxar config` warns if either is still present.
  (#92)
- The TreeNodeCache miss-ratio sampler and `QUAXAR_MRC_CACHE`. The sampler
  cost about 6.5% of consensus-thread CPU and shrank the cache below its
  target. (#123)

### Fixed

- Amendment votes are saved in wallet.db (`FeatureVotes`) and survive
  restarts, as in rippled's AmendmentTable. `[amendments]` and
  `[veto_amendments]` (`<id> <name>` lines) are copied into wallet.db on the
  first start; after that wallet.db wins. Before, votes changed with
  `feature ... vetoed` were lost on restart and `[veto_amendments]` was
  ignored.
- `feature {"vetoed": false}` on a DefaultNo amendment now votes for it, as
  rippled's `unVeto` does; it used to reset the vote to the default (still
  reject). `feature` is a user method again (rippled Role::USER); vote
  details and voting stay admin-only.
- `quaxar account_tx <account>` with fewer than five arguments panicked.
- Bad flags on `export-snapshot`, `load-snapshot`, `sign-snapshot` and
  `snapshot-keygen` printed "Unknown command"; the command list for errors and
  suggestions now comes from the clap definition.
- `config`, `doctor`, `benchmark` and `validator-keys` exit 1 when they fail;
  `health` exits 3 when the node is degraded (rippled `/health` rules).
- `config` no longer rejects `[node_db] type = Memory` (or `none`), which the
  node accepts.
- `validators` and `amendments` no longer cut the list at 20 and 15 entries;
  peer addresses and versions no longer panic on multi-byte text.
- `benchmark` measured an XOR loop labelled SHA-512; it now times SHA-512-half
  and secp256k1/ed25519 signing and verification.
- `quaxar doctor` checked a hard-coded port 5055; it now checks the RPC URL in
  use and that `[database_path]` is writable.

- rippled sync to `7057cff334` (Dec 1 2026,
  [notes](docs/incidents/2026-12-03-rippled-dec-2026-sync.md)):
  - The default fee vote is 10 drops, 1 XRP and 0.2 XRP, as rippled #8292
    (was 10 XRP and 2 XRP). Only validators without `[voting]` vote
    differently.
  - A genesis ledger takes its fees from `[voting]` or those defaults, as
    rippled `startGenesisLedger` does. It used fixed 10 XRP/2 XRP reserves.
  - `CurrentTransactionRulesGuard` restores the Number mantissa scale active
    before it (rippled #8724).
  - sahyadri.isrdc.in is no longer a default bootstrap hub (rippled #6956).
- The wallet database is `[database_path]/wallet.db`, as in rippled (temporary
  in standalone mode). It was a new temporary database on every start, so the
  node identity, peer reservations and saved manifests were lost on restart.
  A node without `[node_seed]` generates its identity once more on the first
  start after this change, and keeps it from then on.
- `--nodeid <seed>` and `--newnodeid` take effect. They were parsed and
  ignored. The order is rippled's `getNodeIdentity`: `--nodeid`, then
  `[node_seed]`, then the wallet, which `--newnodeid` clears first.
- The `[port_*]` `limit` setting is enforced on HTTP, WebSocket and peer
  ports, as in rippled `ServerHandler::onAccept`: a connection is closed when
  the port's open HTTP sessions reach the limit. It was read and ignored.
- A port shared by peers and HTTP/WebSocket clients accepts WebSocket
  upgrades. Connections on that port were served without upgrade support.
- `JobQueue::is_overloaded` matches rippled `isOverloaded`: overloaded only
  while a job type's recent latency is over its target. It was true forever
  after any job waited for its type's limit, or with 1,000 jobs waiting.
- A validated ledger's base fee no longer sets the cluster fee. On a network
  with a base fee above 256 drops it raised the load factor and the load fee
  in validations.
- A `huge` node with 8 to 15 cores gets 4 + min(cores, 6) job threads, and
  standalone runs one job thread regardless of `[workers]`, as in rippled.
- Batch, delegated and fee-sponsored transactions are never queued
  (`telCAN_NOT_QUEUE`), as in rippled `TxQ::canBeHeld`.
- Fee metrics count every closed-ledger transaction for the expected ledger
  size and take the escalation median only over those with a computable fee
  level.
- After a transaction is included, up to 10 of the account's held
  transactions are resubmitted and an eleventh is popped and dropped, as in
  rippled `NetworkOPsImp::apply`.
- `server_info` and `server_state` read the TxQ's live fee levels, so
  `load_factor` and `load_factor_fee_escalation` rise as the open ledger
  fills. They showed the state of the last close.
- A standalone `submit` no longer closes the ledger, and a standalone node
  reports `full`, as in rippled.
- `channel_authorize` refuses non-admin callers when signing is disabled.
- Admin-only methods from non-admin clients get 403 / `forbidden`; a
  WebSocket message without a command gets `missingCommand`.

- Peers and crawlers see `quaxar-<version>` (e.g. `quaxar-0.10.0`) in the
  handshake and HTTP headers instead of `quaxar/overlay`, and `/crawl`
  returns rippled's shape; its `counts` and `unl` sections are not produced
  yet. (#191)
- The consensus strand's nice -15 takes effect. An unprivileged service was
  refused (`RLIMIT_NICE` 0) and ran at nice 0; the node now raises the soft
  limit and logs the result, and the install unit and compose files allow it.
  (#188)
- `book_offers` reads every page of a quality directory; it returned at most
  32 offers per price level. (#187)
- A zero-fee inner Batch transaction paid by a Delegate or fee sponsor leaves
  the payer unwritten, as rippled `Transactor::payFee` does (mainnet, seven
  ledgers since 2026-11-26, latest 108635597). (#186)
- The consensus heartbeat stays free-running across round starts, as rippled
  `setHeartbeatTimer` does. (#178)
- A relayed retry-class transaction is held once, so it is retried when its
  predecessor applies, and a malformed one is marked bad, as rippled
  `NetworkOPsImp::apply` does. (#177)
- Peer requests for state and transaction nodes are answered from the node
  store when the node was released from memory. A quaxar-only network stalled
  because no node could acquire another's ledger. (#176)
- `[transaction_queue]` `key = value` settings are applied; every setting
  stayed at its default. An invalid maximum below a minimum now fails startup,
  as in rippled. (#175)
- `consensus_info` wakes the consensus strand instead of waiting for its idle
  timeout (p50 4.48 ms to 1.32 ms on the mainnet validator). (#173)
- JSON amounts are parsed by a port of rippled's `amountFromJson` in every
  `tx_json` and RPC amount field. (#168)
- Every saved validated ledger stores its header object in the node store, as
  rippled `saveValidatedLedger` does. (#167)
- `sign` and `submit` without `tx_blob` follow rippled's
  `transactionPreProcessImpl`: a given Fee is kept, the fee otherwise comes
  from the current network fee, `tfFullyCanonicalSig` is no longer added, and
  `offline` and the ledger checks match rippled. (#166)
- RPC reads of older ledgers go through the node store; `book_offers` 300
  ledgers back returned no offers. (#163)
- `validated`, `book_offers` and `owner_funds` are correct for ledgers more
  than 256 back. (#162)
- `ledger` fills `owner_funds` on expanded OfferCreate entries. (#160)
- RPC responses match rippled for `validated`, `book_changes`,
  `ledger_header`, `validator_list_sites`, `simulate`, `account_tx`,
  `ledger`, `ledger_data` and `tx` (from the 2026-11-24 mainnet comparison).
  (#159)
- The pruned store's unclaimed list is kept on disk; each restart leaked about
  100k-170k nodes (~50 MB) on the mainnet validator. (#156)
- AMM spot-price offers on a near-empty pool match rippled
  `changeSpotPriceQuality`: a takerGets that rounds to zero gives a dropped
  zero-output offer, and an output that would empty the pool is priced at
  `toMaxAmount` so `reduceOffer` retries. quaxar fell back to `maxOffer` in
  both cases (mainnet forks 108321532, 108321579, 108328631). (#154)
- `manifest` and `validator_info` RPCs read the validator manifest cache, as
  rippled `doManifest`/`doValidatorInfo` do; they returned no manifest, `seq`
  or `domain` before. A `manifests_sent` log line shows whether the local
  validator's manifest goes to each new peer. (#152, #153)
- `[validator_token]` is read with `lines()`, as rippled ValidatorKeys does.
  A token line ending in base64 `=` padding parsed as `key=value` and was
  missing from `values()`, so the node refused to start ("invalid
  [validation_seed] or [validator_token] configuration"). (#151)
- The resident-tree trim and acquired-graph release no longer free SHAMap
  subtrees on the consensus thread. They detach the subtrees there, and a
  low-priority `quaxar-graph-drop` thread frees them and purges jemalloc. On
  mainnet a trim stalled the round for 6.85 s (Nov 12 02:46 UTC). (#149)
- Pruned fjall stores no longer keep nodes that only lived in a ledger whose
  claim was skipped. The claim worker kept only the newest validated ledger,
  so about 13% of ledgers were never claimed. Nodes created and replaced
  inside such a gap got no reference count and were never deleted, and the
  orphan sweep never saw them because ledger building and acquisition
  bypassed its tracking. On the mainnet validator this was 59% of the store
  (44M of 74.5M entries), growing about 1.4 GB a day. Every validated ledger
  is now claimed in order, and nodes first inserted by any write are tracked
  until a claim adopts them or the orphan sweep retires them. Nodes leaked
  before this change stay until the store is rebuilt. (#145)
- An issuer's AMMWithdraw gets the reserve check, as in rippled (mainnet fork
  108184801). (#144)
- `mul_ratio` fails on IOU overflow, like rippled `mulRatio` (mainnet fork
  108127746). (#141)
- Expired domain credentials are deleted when a domain payment succeeds, as
  rippled `Payment::doApply` does under fixCleanup3_4_0. (#140)
- EscrowFinish keeps the recycled owner count when the escrow pays its owner
  (mainnet fork 108115745). (#139)
- The accountSend transfer fee rounds to nearest, like rippled `multiply`
  (mainnet fork 108108176). (#138)
- Generated AMM offers with a zero amount are dropped, like rippled
  `AMMLiquidity::getOffer` (mainnet fork 108071418). (#137)
- The fjall node keyspace now writes partitioned index and filter blocks at
  every level and pins only their top-level blocks. With the larger
  `compaction_base_mb` default, tables are about 1 GiB and their whole-table
  indexes 10-20 MB. Unpinned, those overflowed the block cache, so each read
  reloaded them; on the mainnet validator that saturated the host and
  stalled the pruned claim. Stores created before this change need a
  `cache_mb` above their index and filter total (about 2.5% of the store)
  until they are rebuilt. (#135)
- Pruned fjall stores no longer fill with tombstones and stall writes. A
  `compaction_base_mb` that is small next to the live node data left the
  next-to-last level under its target, so deletes never reached the bottom
  level where fjall drops them. The mainnet validator (base 64 MB, live
  8 GB) grew to 46 GB with 575 million tombstones and missed ledgers every
  ~30 minutes. The default became 4096, the accepted range is 16-65536, and
  the sizing formula was `≈ (state + online_delete × ledger) ÷ 2` (256 for
  full history); #174 later changed both. Pruned stores warn hourly when the
  base is under a quarter of the live data, and `get_counts` reports
  `fjall_effective_base_mb`, `fjall_live_mb`, `fjall_recommended_base_mb`,
  `fjall_l0_tables` and `fjall_base_undersized`. The value is fixed at store
  creation, so existing stores need a rebuild. (#134)
- AMMWithdraw and AMMDeposit subtract the adjusted amount in two STAmount
  steps, as rippled does (mainnet forks 108014599 and 108066553). (#133, #136)
- XRP balance arithmetic in accountSend stays unchecked, like rippled
  (mainnet fork 107998578). (#132)
- AMM `maxOut` is computed under the current rounding mode (mainnet forks
  107966155, 107966507, 107966508, 107969541). (#131)
- AMMWithdraw and AMMDeposit use rippled's `ammHolds` asset order (mainnet
  fork 107939175). (#130)
- Unfunded offers found by a strand that then runs dry are removed (mainnet
  fork 107899967). (#129)
- OfferCreate cancels its OfferSequence offer outside the crossing's deferred
  owner count (mainnet fork 107873839). (#128)
- A destination-submitted IOU EscrowFinish skips the trust-line limit check
  (mainnet fork 107858924). (#127)
- A forward pass consumes a sub-drop remainder, like rippled `fwdImp` (mainnet
  forks 107854167, 107854248, 107854836, 107855265). (#125)
- An XRP SendMax inserts the issuer element before an explicit account path,
  like rippled `toStrand` (mainnet forks 107838783, 107838791, 107838795).
  (#122)
- A fjall L0 write halt that memtable rotation cannot release triggers a
  major compaction after 30 s; `load-snapshot` of a mainnet snapshot stopped
  at 8 GB. (#121)
- `export_snapshot` holds pruning at the exported ledger until the export
  ends; an online mainnet export failed after 35 minutes. (#120)
- Tiny offers stepped past after a consumed quality are removed, like rippled
  `shouldRmSmallIncreasedQOffer` (mainnet fork 107829916). (#119)
- Small-offer removal uses the book-directory quality, and a preclaim `tec` is
  applied only in the final pass (mainnet forks 107827095 and 107827814).
  (#115)
- Consensus accept, validation processing and publication no longer wait
  behind acquisition drains: fire-and-forget acquires skip the owner drain
  and the coordinator lock is handed over fairly. (#116, #117, #118)
- The consensus accept passes `roundTime > 5s` to the TxQ as `timeLeap`, like
  rippled `doAccept`. It always passed `false`, so slow rounds never cut the
  expected ledger size; the open ledger grew to ~1800 transactions while
  peers proposed ~400, rounds ended `MovedOn`, and the validator dropped out
  of `full` (mainnet 107815330). (#113)
- Offer crossing waives the issuer transfer fee on the taker's own offer
  reached from its DirectStepI, and on an offer owned by the strand
  destination after a BookStep, like rippled `BookOfferCrossingStep`
  `getOfrInRate`/`getOfrOutRate`. Testnet forked five times on 2026-10-21
  (21710926, 21713046, 21714093, 21714828, 21715843). (#111)
- A restart whose last pruned-store claim is older than the baseline age limit
  now seeds the restart baseline from its first completed acquisition. The
  stale claim used to be retired with no replacement, so every later tip
  acquisition walked the whole state tree and the validator stayed
  `connected` (mainnet 2026-10-21). (#110)
- Cold sync no longer drops every peer. Like rippled, a full send queue never
  disconnects a peer (only the large-sendq timer does; reply traffic is shed
  at `kDropSendQueue`), peer transactions are ignored until synchronized or
  when `max_transactions` jobs are waiting (`[max_transactions]` is now read),
  and disputed transactions are relayed only when `HashRouter::shouldRelay`
  allows it. (#109)
- `book_offers` reads the ledger selected by `ledger_index`/`ledger_hash`
  like rippled `getBookPage`; it always walked the validated ledger, so
  historical requests returned the wrong book. (#109)
- Consensus close on a flag ledger promotes the pending Negative UNL change
  before applying transactions, like rippled `buildLedgerImpl`. A UNLModify
  in that ledger used to fail with `tefFAILURE` and fork (mainnet 107805952).
  (#109)
- The initial Fibonacci AMM offer is one multiply by `25e-5`, as in rippled
  (mainnet ledgers 107803330, 107804135, 107805301, 107805957). (#109)
- Expired, unfunded or malformed offers found during a pass are removed for
  payments too, not only OfferCreate (mainnet ledgers 107803763 and
  107806372). (#109)
- The genesis FeeSettings entry is byte-identical to rippled's. (#109)
- `composed_quality` checks are debug-only, like rippled `XRPL_ASSERT`; in
  release builds they panicked where rippled returns a zero quality. (#104)
- A recursive read of the manifest cache in `save_to_wallet` no longer
  deadlocks; the mainnet validator froze at 2026-10-21 05:14 UTC. (#103)
- A cold-synced node seeds the trusted baseline from its completed initial
  acquisition before the first claim (#101) and keeps it across restarts
  (#102); every tip acquisition used to re-walk the whole state tree.
- Acquisition sessions no longer re-write cached nodes that are already
  durable (2.27M node writes in 3 minutes on a mainnet catch-up). (#100)
- Validators read `[voting]` (`reference_fee`, `account_reserve`,
  `owner_reserve`) like rippled `setupFeeVote`; the section was ignored, so a
  validator always voted the 10 XRP / 2 XRP defaults. (#99)
- `fixCleanup3_2_0` default vote is `DefaultNo`, matching rippled. (#99)
- Testnet forks 21660851, 21661277 and 21661304 (#98):
  - AccountDelete by a Delegate's delegatee removes the entry from the
    delegator's and delegatee's directories and decrements the delegator's
    OwnerCount, like rippled `DelegateSet::deleteDelegate` (it returned
    `tefBAD_LEDGER`, dropping the transaction).
  - Equal AMMWithdraw, AMMDeposit and AMMClawback compute the LP fraction as
    an STAmount quotient like rippled `divide(tokens, lptAMMBalance, ...)`,
    not a higher-precision Number quotient.
- NetworkOps no longer stalls its transaction queue. A synchronous batch
  (ledger close with held transactions, or a local submit) that saw new
  arrivals left the dispatch state `Scheduled` with no job queued, so every
  later transaction was only queued: relayed and submitted transactions were
  never applied and memory grew by about 1 GB a day. Each batch now ends at
  `None` like rippled, synchronous callers hand leftover work to a fresh
  JtBatch job, and the batch job returns if another batch is running. (#97)
- Testnet forks 21632948, 21633206, 21633429 and 21636525 (#96):
  - AMMDeposit checks the depositor's IOU and MPT funds before each send
    (`tecUNFUNDED_AMM`), not just XRP.
  - AMMWithdraw and AMMClawback return `tecINTERNAL` when the withdrawn LP
    tokens exceed the AMM's `LPTokenBalance`, like rippled.
  - IOU EscrowCreate uses rippled's `canAdd` precision check
    (`tecPRECISION_LOSS`), not just an overflow check.
- An IOU offer owned by its issuer is funded at ownerGives, like rippled
  `TOffer::isFunded` (testnet forks 21603107, 21603465, 21603899, 21604683).
  (#95)
- The single-path AMM quality composes the incoming transfer rate for offer
  crossing, and flow tags its totals with the requested assets (testnet forks
  21588856, 21592544, 21598425). (#94)
- An offer crossing that sells XRP may use one more owner reserve when the
  delivered asset's trust line or MPToken does not exist yet (testnet fork
  21568551). The rolling trusted baseline is registered even when the store
  starts empty, and transaction deserialization rejects malformed blobs as
  rippled does. (#93)
- Cold sync on 2 vCPU hosts no longer deadlocks when fjall reaches 30 L0
  runs: at least 4 fjall workers, plus a watchdog that forces a flush when L0
  stays high. (#92)
- The disk-full ballast now allocates real blocks on every OS (it was a sparse
  file) and is released and re-created as free space changes. (#92)
- `online_delete = 0` or unset now disables online deletion like rippled; it
  was silently pruning to 512 ledgers. (#92)

### Security

- `sign`, `sign_for` and `submit` with a secret are admin-only unless
  `[signing_support]` is set, as in rippled, and the signing key must be the
  account's master or regular key. Any caller could sign before. (#166)

## [0.10.0] - 2026-10-15

### Added

- `heap-profiling` build feature (jemalloc profiling), off by default.
- `scripts/capture_sparse_replay.py` captures a network ledger as a replay
  fixture for fork investigation.
- jemalloc and miss-ratio-curve fields in `get_counts`.

### Changed

- Fork recovery and restart catch-up skip every subtree shared with the
  newest claimed ledger (a rolling trusted baseline). Measured on testnet:
  catch-up to an out-of-window ledger takes 10-16 s instead of not finishing,
  with RSS under 1 GB instead of 3-5.6 GB.
- Bounded memory: `LedgerHistory` bookkeeping, the validation trie and the
  validations ledger map are swept like rippled; the journal and peer charge
  history are not kept in memory; acquisitions release durable subtrees.
- The TreeNodeCache is sized from a sampled miss-ratio curve. Set
  `QUAXAR_MRC_CACHE=0` to keep the configured size.
- Removed the NodeObject cache; node-store reads go to fjall and the OS page
  cache, as in rippled with `online_delete`.
- Snapshot format v2 stores only leaves and rebuilds inner nodes on load, with
  bulk ingestion and parallel export. v1 snapshots can no longer be loaded;
  re-export them.
- Mismatched built and validated ledgers are logged with rippled's
  `handleMismatch` detail, including per-transaction metadata.
- Since 0.9.0 (#83-#90): rippled 3.4.1 and Oct 2026 develop sync, confidential
  MPT key rotation, the `mpt_issuances` stream, a faster RPC/WS path, hot
  restart convergence, a bounded resident ledger tree, and `account_tx`
  `ledger_index_min` from the full validated range.

### Fixed

- Five testnet consensus forks, each with a byte-exact sparse replay of the
  network ledger as a regression test:
  - 21534114: a FillOrKill OfferCreate now removes an offer unfunded by an
    earlier liquidity pass, comparing funds against the strand's `afView`.
  - 21540882: IOU transfers record PaymentSandbox deferred credits and
    `accountHolds` applies `balanceHookIOU` across nested sandboxes; AMM pool
    balances stay hook-free (`ammAccountHolds`).
  - 21558891: CheckCash by the issuer waives the writer's line limit before
    `fixCleanup3_4_0`, so flow may issue up to `SendMax`.
  - 21511422: an over-range unchecked `Number` mantissa is truncated when
    converted to amount parts.
  - 21485530: flow engine exceptions are contained as `tecINTERNAL` with
    rippled's exception classes at every catch site.
- Fork recovery no longer cancels the network ledger acquisition when the
  local LCL forks, and the pruned store rebuilds its dead-pending set on
  restart.
- A lost wakeup in the timer service on stop.
- History ledgers no longer in the cache are loaded from the store, so the
  `ledger` RPC no longer reports `lgrNotFound` inside `complete_ledgers`.
- A dead node read by an acquisition is kept by the pruned store instead of
  being deleted under the ledger being acquired; a read or write racing a
  delete batch is written back.

## [0.9.0] - 2026-10-08

### Added

- A continuously pruned, fjall-backed node store as the only node-store
  backend. Each validated ledger is claimed as an exact add/remove delta;
  reference counts and self-validating death-sequence records drive deletion
  once nodes fall more than `online_delete` ledgers behind, with incremental
  and full-window verification that halts pruning on any inconsistency.
- `[node_db] compaction_base_mb` sizes the first leveled-compaction level of
  the node keyspace (range and default revised later; see Unreleased).
- A disk-full ballast (`reserve_mb`), pruned-aware snapshot load with anchor
  adoption, and pruned-store health in `server_info` and `get_counts`.

### Changed

- Ported `rippled` Aug-Sept 2026 parity work: serialization and preflight
  hardening, peer/overlay DoS limits, lending/vault invariant relaxations and
  precision fixes, and canonical rounding for issued amounts, the NFT royalty
  cut, and the CLOB/flow strand ordering (several testnet fork fixes with
  byte-exact regression tests).
- Consensus and acquisition stability: validations processed synchronously,
  parallel per-session SHAMap read-apply, lock-free status reads,
  edge-triggered preferred-LCL reconciliation, no mode demotion on a pure
  forward LCL catch-up, and only trusted UNL proposals influencing consensus.
- Consensus child-ledger application matches rippled: transaction state is
  based on the parent tree, while sequence and close-time reads use the child
  header being built.
- Transaction-map construction matches `rippled` for Payment delivered
  metadata, CheckCash and AccountDelete delivery handoff, owner-directory
  descriptors and capacity, TicketCreate insertion, and OfferCreate
  transfer-rate quality thresholds.
- Payment and offer strands are asset-aware for MPT endpoints and books,
  including issuer capacity, authorization, freeze/lock, transfer-rate and
  owner-funding rules; issued/MPT CheckCash flow and amendment-gated
  FillOrKill completion semantics are restored.
- Late acquisition of a superseded validation no longer resurrects historical
  trie support, and timer-time consensus view changes stay mode-only until
  serialized preferred-LCL reconciliation selects a target.
- Canonical empty affected-node metadata objects selected from typed
  `NotPresent` SLE slots are preserved, and a signer's older acquired
  validation-trie support is kept when a different, newer unacquired
  validation is removed.
- Targetless NetworkOps demotions match rippled for zero consensus positions,
  amendment/UNL blocking, and peer counts below the configured network quorum,
  while zero-threshold acquisition transport updates stay phase-neutral.
- `ApplyStateTable` owner threading is restored for created and deleted ledger
  entries, unauthorized synthetic AMM liquidity is rejected during offer
  crossing, and proposals, transaction-set completions and consensus timers
  go through one ordered owner ingress.
- Current-ledger recovery is reworked around the application-owned NetworkOps
  strand, a typed acquisition coordinator, preferred-ledger retargeting,
  durable exact-identity handoff, an independent startup/recovery latch, and
  the NetworkOps-to-LedgerMaster promotion boundary.
- Live acquisition traversal plans survive deferred work, and verified nodes
  are reused through the shared NodeFamily tree cache, fetch pack, and
  NodeStore after individual per-hash sessions finish or expire.
- Coordinator publication identity is decoupled from the fresh end-consensus
  proof used for `tracking` to `full` promotion, while contiguous-chain checks
  and updates for an already-full node are kept.
- The distinction between issued-currency `creditBalance` and spendable
  `accountHolds` is restored, including canonical account orientation and
  typed zero amounts for absent trust lines.
- Direct OfferCreate self-cross callback ordering and quality gates match
  rippled, so eligible self offers are cancelled without deleting
  worse-than-limit offers or leaking speculative strand state.
- Operator-facing packages, binaries, metrics, environment variables,
  configuration paths, containers and services moved from `xrpld` to Quaxar
  names. `xrpld/` stays as the source comparison layout, and the legacy Docker
  physical-volume default stays as a data-safe upgrade exception.
- Validator key generation emits XRPL node-public/node-private encodings, a
  family validation seed, RFC-1751 words, and a protected non-overwriting
  `validator-keys.json`.
- Validator token, local sign and revocation helpers remain experimental even
  though earlier releases exposed those commands; `[validation_seed]` is the
  documented operational path.
- Operator and contributor documentation updated for the current
  architecture, synchronization states, validator setup, CLI, RPC and
  deployment paths.
- AWS provisioning refuses legacy in-place state before changing services,
  data or config, and requires config plus local RPC readiness before enabling
  the new service.

### Removed

- The NuDB and RocksDB node-store backends, the rotating node store, and the
  associated clang/librocksdb build chain. `type = fjall` is the default;
  `NuDB` and `RocksDB` are rejected with a migration hint.

### Credits

- The pruned node-store design follows the work of @shortthefomo in
  [XRPLF/rippled#6549](https://github.com/XRPLF/rippled/pull/6549) (null-backend
  object-cache, priming-retry and `completeLedgers`/purge-interval fixes),
  @sublimator, whose design discussion and gist shaped the null-backend
  pruned approach, and @RichardAH and contributors in
  [Xahau/xahaud#728](https://github.com/Xahau/xahaud/pull/728) (RWDB null
  node-store and online-delete behaviour). This release is built on their
  ideas; thank you.

## [0.3.1] - 2026-06-26

### Added

- Consensus participation lifecycle rewritten to follow rippled's
  architecture: one 1 s heartbeat thread, a channel-driven validation
  processor, immediate ledger promotion, and a `parking_lot::Mutex`-based
  ConsensusDriver.
- A dedicated validation thread blocks on an mpsc channel and wakes when
  validations arrive from peers.
- `ConsensusDriver`, a single consensus entry point with a peer count gate,
  canValidateSeq monotonicity and the `spawn_heartbeat` API.

### Changed

- The 200 ms polling timer is replaced by one 1 s heartbeat thread
  (ledgerGRANULARITY). The `maybe_tick_consensus` macro and the inline ticks
  that caused the 5x speed bug are removed.
- `get_prev_ledger` is a plain validation trie query with no peer voting; peer
  voting moved to endConsensus/checkLastClosedLedger.
- Validation emission requires a strictly increasing canValidateSeq, no
  consensusFail and proposers > 0, so stale fork validations stay out of the
  trie.
- `acquire_ledger` has a relaxed immutability check, and
  `store_consensus_ledger` makes a ledger available in LedgerHistory at once.

### Fixed

- Nodes converge in the tested configurations (5q, 3r+2q, 4r+1q, 2r+3q).
- Consensus timers ran at 5x real speed because `tick_fixed(1s)` was called
  every 200 ms.
- Solo-built ledger validations no longer enter the validation trie, which
  caused spurious wrong-ledger detection.
- Validated-ledger advancement moved closer to the reference acceptance
  sequence, reducing ledger promotion lag.

## [0.2.0] - 2026-06-08

### Added

- `export_snapshot` exports a live snapshot in the background while the node
  keeps running.
- Snapshot import has a bulk mode with a pre-allocated hash table, skipped
  existence checks and deferred bucket splits.
- `export-snapshot` CLI command: triggers an export on the running node over
  RPC and returns at once, with progress in the logs.
- `load-snapshot` CLI command: offline import with sharded NuDB path
  resolution and crash recovery markers.
- `log_level` RPC changes the log level at runtime through a
  tracing-subscriber reload handle, scoped by partition and input-validated.
- Snapshot scheduler: automatic exports every N ledgers on a background
  thread.
- PowerShell installer script for Windows.
- The binary is renamed from `xrpld` to `quaxar`.

### Changed

- Dockerfile uses `debian:bookworm-slim` for both build and runtime stages to
  avoid a glibc mismatch, and links RocksDB statically.
- `install.sh` binds RPC and WebSocket to `0.0.0.0` by default with
  `admin = 127.0.0.1`, so admin commands work locally.
- NuDB `bulk_import_start/finish` skips existence checks, burst checkpoints
  and bucket splits during snapshot loading.
- Export processes records during bucket iteration instead of collecting them
  all first.
- Bulk import pre-creates buckets from the estimated node count, avoiding
  26.5M incremental split operations.

### Fixed

- An off-by-one in `sample_peer_ids` caused a `swap_remove` panic when
  `rand_int_to` (inclusive) returned `len` instead of `len-1`. Reported by
  [@donovanihide](https://github.com/donovanihide).
- The peer listener failed to bind because no TLS identity was generated for
  non-secure ports. Anonymous TLS is now always generated for the peer
  protocol.
- The CLI connected to `0.0.0.0` instead of `127.0.0.1` when the config bound
  all interfaces, causing admin permission failures.
- `export_snapshot` and `log_level_set` were not delegated from
  `ApplicationServerInfo` to `ApplicationRoot` and returned "Not implemented".
- Snapshot export ran synchronously on the RPC thread and ran out of memory on
  32 GB machines; it now runs on a background thread.
- NuDB `scan_indexed_records` loaded all 26.5M records into a Vec before
  iterating; it now streams one record at a time through bucket traversal.

## [0.1.0] - 2026-05-25

### Added

- Syncs with XRPL mainnet and tracks validated ledgers.
- Multi-threaded ledger and state-map acquisition.
- JSON-RPC API with parity for core methods: `server_info`, `ledger`,
  `account_info`, `fee`, `tx`, `account_tx`, `ledger_data` and more.
- Interactive CLI with fuzzy-search command completion, a gradient logo and
  formatted output.
- Validator key generation, rotation, signing and revocation from the CLI.
- Metrics recorder hooks for sync, peer, RPC and storage activity.
- `tracing`-based structured logs with levels configurable at runtime via CLI
  or RPC.
- A pure Rust NuDB implementation for node object persistence.
- P2P overlay with TLS-encrypted peer connections, protocol handshake,
  message routing and peer management.
- `doctor` command: pre-flight checks of config, ports, disk space and network
  connectivity.

### Fixed

- NuDB key space handling that corrupted databases exceeding 2^48 entries.
- A panic when timer futures were dropped during shutdown.
- Validator manifest signing with ephemeral key rotation.
- The network time offset calculation that caused validation timestamp drift.

[Unreleased]: https://github.com/TusharPardhe/quaxar/compare/v0.10.0...HEAD
[0.10.0]: https://github.com/TusharPardhe/quaxar/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/TusharPardhe/quaxar/compare/v0.8.0...v0.9.0
[0.3.1]: https://github.com/TusharPardhe/quaxar/compare/v0.3.0...v0.3.1
[0.2.0]: https://github.com/TusharPardhe/quaxar/releases/tag/v0.2.0
