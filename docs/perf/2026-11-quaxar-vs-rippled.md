# quaxar vs rippled: RPC latency and resource use on XRPL mainnet

November 2026 · quaxar `0.10.0` (`d769bdb7` for latency, `d5a22b7a` for resources) · rippled `3.4.1`

## Abstract

quaxar is a Rust implementation of the XRP Ledger server. We compared it with
rippled 3.4.1 on XRPL mainnet, each running as a validator. Over 113 RPC
request types, quaxar's latency is **1.77x lower at p50** and **1.84x lower
at p90** (geometric mean), and it is faster at p50 and p90 for every type. It
uses **3.2x less memory** and writes **20x less** to disk. Its median node
store size equals rippled's, not counting quaxar's 1 GB reserve file, and its
peak is **34% smaller**. quaxar reads more from disk than rippled, and its p99
is higher for 11 small request types; both are open work. quaxar ran on a
host with half the CPU cores and a quarter of the memory.

xrpld is rippled's binary name from 3.x; the tables below say rippled.

## 1. Setup

| | quaxar | rippled |
|---|---|---|
| Build | `0.10.0` | xrpld `3.4.1-2`, XRPLF apt package |
| Host (AWS eu-west-2a, local NVMe) | `c7gd.xlarge`: 4 Graviton (arm64) vCPUs, 8 GB | `m6id.2xlarge`: 8 x86-64 vCPUs, 32 GB |
| Role | mainnet validator, proposing | mainnet validator, proposing |
| On a published UNL | no | no |
| Node store | fjall, `online_delete 512` | NuDB, `online_delete 512` |
| Other settings | `ledger_history 256`, `node_size medium` | same |

quaxar has run as a mainnet validator since at least 1 October 2026. The
rippled host ran only for this comparison and was shut down on 25 November at
04:51 UTC.

**Latency method.** Each server was benchmarked from its own host over
`127.0.0.1`, so no network time is included. Each request set was generated
from that server's recent ledgers and pinned to a validated ledger 10 below
the tip.

| | rippled (run 5) | quaxar (run 7) |
|---|---|---|
| Requests sent | 14,400 | 14,520 |
| Duration | 16.9 min | 15.9 min |
| Average rate | 14 requests/s (850/min) | 15 requests/s (910/min) |
| Samples per request type | 120 | 120 |

- **Load.** Requests went one at a time over one keep-alive HTTP connection,
  with a 50 ms pause after each (200 ms after heavy ones). Most of each run's
  duration is these pauses. This measures single-request latency on a
  validator doing its normal work, not maximum throughput.
- **Rounds.** Each run made 4 rounds. In each round every request type was
  called 30 times in a row, and the order of the types was shuffled. That
  gives 120 samples per type. `ledger_entry_offer` appears twice in the
  request set and so has 240.
- **Statistics.** Percentiles are nearest-rank over the 120 samples of a
  type, pooled across the 4 rounds. Each server's figures come from one run;
  ratios are not averaged across runs.
- **Runs.** quaxar was benchmarked 7 times between 24 and 25 November, 5 of
  them side by side with rippled. The earlier runs were used to find and fix
  differences. The headline ratios are rippled's run 5 against quaxar's run 7.
  quaxar's own p50 changed by 1.4% between runs 5 and 7 (geometric mean over
  the same types).

The request types cover every public method both servers serve; `ledger_entry`
for every object type, in JSON and binary; API v1 and v2; second pages; the
busiest DEX books and AMM pools; read-only admin methods; and 16 error paths.
Requests whose answer depends on the open ledger at that moment
(`book_changes`, `ledger_header_method`, `simulate`) are left out.

The rippled figures are from run 5 (25 November, 04:27 UTC) and the quaxar
figures from run 7 (25 November, 21:41 UTC). In run 5, which ran both servers
side by side, quaxar measured 1.79x / 1.85x / 2.27x at p50 / p90 / p99, in
line with run 7.

**Resource method.** [`resource_sampler.sh`](../../infra/bench/rpc-latency/resource_sampler.sh)
read `/proc` and `du -sb` of the store directory every 30 s.

- rippled: 3 hours (25 November, 01:27–04:27 UTC). The window included five
  store rotations and three 15-minute benchmark runs. During those runs
  rippled used 0.51–0.71 cores, less than its 3-hour mean, so the benchmark
  did not inflate its figures.
- quaxar: 45 minutes (26 November, 12:18–13:02 UTC), after the store change in
  #174.

GB means 10^9 bytes and GiB means 2^30 bytes.

## 2. Results

### 2.1 Latency

![Speedup at p50, p90 and p99](img/2026-11-quaxar-vs-rippled/fig1-speedup.svg)

**Figure 1.** rippled latency ÷ quaxar latency over 113 request types. Values
above 1 mean quaxar is faster.

| | geometric mean | median | types where quaxar is slower |
|---|---|---|---|
| p50 | **1.77x** | **1.51x** | 0 of 113 |
| p90 | **1.84x** | **1.47x** | 0 of 113 |
| p99 | **2.32x** | **1.80x** | 11 of 113 |

For the median request type, p50 latency is 0.370 ms on quaxar and 0.541 ms on
rippled, and p90 is 0.456 ms and 0.701 ms.

![p50 latency by tier](img/2026-11-quaxar-vs-rippled/fig2-tiers.svg)

**Figure 2.** Median p50 latency for each tier of request types (number of
types in brackets). Labels show the geometric-mean speedup.

The largest gains are on requests that read many ledger objects: second pages
(2.88x), heavy requests (2.40x), DEX and AMM (2.22x) and medium requests
(2.03x). Small requests are 1.40x–1.49x faster.

![p50 speedup per request type](img/2026-11-quaxar-vs-rippled/fig3-per-type-p50.svg)

**Figure 3.** p50 speedup for each request type, sorted. The lowest is 1.22x
(`err_ledger_entry_not_found`) and the highest is 4.88x
(`server_definitions`).

![p90 speedup per request type](img/2026-11-quaxar-vs-rippled/fig4-per-type-p90.svg)

**Figure 4.** The same for p90. The lowest is 1.09x and the highest is 9.12x.

The full table is in [Appendix A](#appendix-a-latency-per-request-type).

### 2.2 Resource use

![Resource use](img/2026-11-quaxar-vs-rippled/fig5-resources.svg)

**Figure 5.** Mean resource use over each sampling window. Store size is the
median and the maximum of the 30 s samples.

| | quaxar | rippled | quaxar vs rippled |
|---|---|---|---|
| Memory (process RSS) | 4.8 GiB at 9 h uptime | 15.3 GiB at 4–7 h uptime | **3.2x less** |
| CPU | 0.31 cores of 4 | 0.86 cores of 8 | **2.8x less** |
| Disk writes | 14 GB/h | 279 GB/h | **20x less** |
| Disk reads | 4.5 MiB/s | 0.7 MiB/s | 6.1x more |
| Disk busy time | 4.2% mean, 7.4% p90 | 10.6% mean, 43% p90 | less |
| I/O pressure (PSI some) | 1.9% mean | 1.6% mean | about the same |

- **Memory.** quaxar's RSS grows as its caches fill after a restart: 4.0–4.3 GiB
  at 3–3.6 h, 4.8 GiB at 9 h, and 5.5 GiB at 18.7 h (an October build). The
  table uses the 9 h reading, which is later in uptime than rippled's.
- **Disk writes.** rippled rewrites its whole store at every rotation, every
  ~34 minutes. quaxar deletes old nodes continuously.
- **Disk reads.** quaxar's working set does not fit in 8 GB of RAM with a 1 GB
  block cache, so it reads from disk. rippled has 32 GB of RAM and about 15 GB
  of caches.

### 2.3 Node store size

![Store size over time](img/2026-11-quaxar-vs-rippled/fig6-store-over-time.svg)

**Figure 6.** Store size on disk. rippled's store briefly doubles at each
rotation. quaxar's store has no rotation.

| | quaxar | rippled |
|---|---|---|
| Median | 8.8 GB (7.7 GB without the reserve) | 7.7 GB |
| Mean | 9.0 GB | 9.1 GB |
| Peak | 9.8 GB | 14.9 GB |

quaxar keeps a 1.07 GB preallocated reserve file in the store directory and
releases it when the disk fills, so compaction and deletes still have room.
rippled has no equivalent.

PR #174 brought the store to this size. It made node deletes weak tombstones,
which are dropped as soon as a compaction pairs them with the deleted node.
Before #174 the store had reached 12.8 GB, and 87% of the entries in its
second-to-last level were tombstones.

### 2.4 Response parity

Responses were compared field by field: an exact match for requests pinned to
a ledger, and matching structure and types for time-dependent methods.

| capture | identical request types |
|---|---|
| run 1, before the parity fixes | 18 of 124 |
| run 5, recent ledger | 107 of 122 |
| run 4, ledger about 300 back | 112 of 126 |

Each remaining difference has a known cause:

| method | difference | cause |
|---|---|---|
| `server_definitions`, `feature` | amendment and type lists | quaxar follows rippled `develop`; 3.4.1 is a release |
| `ledger` | `ctid` on transactions | rippled `develop` #6401, not in 3.4.1 |
| `server_info` | `pruned_store` field | quaxar-only admin field |
| admin counters, `peers`, `fetch_info` | different fields or values | implementation internals and timing |
| `owner_info`, `tx_history` | different contents | open ledger at capture time, or row order within a ledger |

Since those captures, `server_info.load.job_types` (#171) and `consensus_info`
(#169, #173) have been changed to match rippled.

### 2.5 Validation record

From [xrpscan](https://api.xrpscan.com/api/v1/validator/n9K4MSvBALQDBWbfJDzrssXi1FTxxYdkpJDgjV91R7FyEBaAa6Rw)
on 26 November at 13:03 UTC:

| window | ledgers agreed | score |
|---|---|---|
| 1 hour | 932 of 932 | 100.0% |
| 24 hours | 21,396 of 21,811 | 98.1% |
| 30 days (xrpscan marks this window incomplete) | 633,967 of 638,002 | 99.4% |

Most of the 415 misses in the last 24 hours fall in two planned store rebuilds
(22.5 minutes on 25 November and 3.2 minutes on 26 November).

## 3. Limitations

- **Different hardware.** quaxar ran with half the cores, a quarter of the
  memory and a different CPU architecture. This favours rippled in the latency
  results, and the memory and disk-read results partly reflect each host.
- **Different times.** rippled and quaxar were measured 17 hours apart, each
  against its own recent ledger. In the side-by-side run 5 quaxar measured
  1.79x at p50, matching run 7's 1.77x.
- **Sample size.** With 120 samples per type, p99 is about the second-slowest
  sample. In the 11 types where quaxar's p99 is higher, all values are under
  2 ms and p50 and p90 are 1.1x–1.5x faster. In a separate run of 5.1 million
  requests every request over 5 ms arrived within about 1 s of a ledger close.
- **Short resource window for quaxar.** The 45-minute sample does not
  include a merge of quaxar's second-to-last store level into its last level.
  That merge rewrites the last level (about 6 GB) and temporarily raises the
  peak. It is expected to be rare. A sample over several days is planned.
- **Not covered.** Path finding (disabled on validators), `submit` and `sign`
  (they need secrets), WebSocket subscriptions, and behaviour under many
  concurrent clients.

## 4. Next steps

- Reduce disk reads on small hosts with better cache sizing and read paths.
- Find the source of the p99 spikes around ledger close.
- Repeat the measurements side by side on equal hardware, with concurrent
  clients and a resource sample of several days.

## Appendix A. Latency per request type

Times in ms; ratio = rippled ÷ quaxar. The faster server's time is in bold.

| request type | tier | rippled p50 | quaxar p50 | p50 ratio | rippled p90 | quaxar p90 | p90 ratio |
|---|---|---|---|---|---|---|---|
| `fee` | trivial | 0.403 | **0.304** | **1.32x** | 0.445 | **0.385** | **1.16x** |
| `ledger_closed` | trivial | 0.415 | **0.290** | **1.43x** | 0.474 | **0.363** | **1.30x** |
| `ledger_current` | trivial | 0.390 | **0.285** | **1.37x** | 0.433 | **0.323** | **1.34x** |
| `ping` | trivial | 0.393 | **0.220** | **1.78x** | 0.470 | **0.246** | **1.91x** |
| `server_info` | trivial | 0.589 | **0.397** | **1.49x** | 0.659 | **0.464** | **1.42x** |
| `server_state` | trivial | 0.618 | **0.382** | **1.62x** | 0.701 | **0.443** | **1.58x** |
| `feature_all` | meta | 1.18 | **0.415** | **2.84x** | 4.28 | **0.469** | **9.12x** |
| `feature_amm` | meta | 0.419 | **0.307** | **1.36x** | 0.473 | **0.374** | **1.26x** |
| `manifest_quaxar` | meta | 0.406 | **0.321** | **1.27x** | 0.464 | **0.414** | **1.12x** |
| `random` | meta | 0.423 | **0.231** | **1.83x** | 0.470 | **0.302** | **1.55x** |
| `server_definitions` | meta | 4.74 | **0.972** | **4.88x** | 5.51 | **1.12** | **4.92x** |
| `server_info_counters` | meta | 1.12 | **0.407** | **2.76x** | 1.26 | **0.464** | **2.71x** |
| `version` | meta | 0.380 | **0.285** | **1.33x** | 0.429 | **0.320** | **1.34x** |
| `consensus_info` | admin | 2.94 | **1.00** | **2.93x** | 5.25 | **1.54** | **3.41x** |
| `fetch_info` | admin | 0.589 | **0.382** | **1.54x** | 0.862 | **0.498** | **1.73x** |
| `peers` | admin | 0.863 | **0.436** | **1.98x** | 0.940 | **0.504** | **1.86x** |
| `unl_list` | admin | 0.541 | **0.356** | **1.52x** | 0.615 | **0.456** | **1.35x** |
| `validator_list_sites` | admin | 0.440 | **0.301** | **1.46x** | 0.489 | **0.386** | **1.27x** |
| `validators` | admin | 0.779 | **0.418** | **1.87x** | 0.851 | **0.491** | **1.73x** |
| `account_currencies_issuer` | point | 283 | **196** | **1.44x** | 298 | **203** | **1.47x** |
| `account_info_busy` | point | 0.509 | **0.365** | **1.40x** | 0.580 | **0.419** | **1.39x** |
| `account_info_issuer` | point | 0.540 | **0.347** | **1.55x** | 2.95 | **0.412** | **7.15x** |
| `account_info_small` | point | 0.522 | **0.355** | **1.47x** | 0.588 | **0.409** | **1.44x** |
| `amm_info_xrp_rlusd` | point | 0.646 | **0.407** | **1.59x** | 0.706 | **0.504** | **1.40x** |
| `deposit_authorized` | point | 0.479 | **0.356** | **1.35x** | 0.554 | **0.428** | **1.29x** |
| `ledger_entry_account` | point | 0.468 | **0.366** | **1.28x** | 0.523 | **0.443** | **1.18x** |
| `ledger_entry_check` | point | 0.492 | **0.352** | **1.40x** | 0.569 | **0.436** | **1.30x** |
| `ledger_entry_credential` | point | 0.510 | **0.323** | **1.58x** | 0.574 | **0.380** | **1.51x** |
| `ledger_entry_delegate` | point | 0.497 | **0.348** | **1.43x** | 0.558 | **0.441** | **1.27x** |
| `ledger_entry_nftokenoffer` | point | 0.498 | **0.357** | **1.40x** | 0.586 | **0.447** | **1.31x** |
| `ledger_entry_nftokenpage` | point | 0.477 | **0.370** | **1.29x** | 0.530 | **0.442** | **1.20x** |
| `ledger_entry_offer` | point | 0.514 | **0.354** | **1.45x** | 0.622 | **0.439** | **1.42x** |
| `ledger_entry_ripplestate` | point | 0.498 | **0.335** | **1.49x** | 0.578 | **0.399** | **1.45x** |
| `ledger_entry_ticket` | point | 0.487 | **0.321** | **1.52x** | 0.565 | **0.383** | **1.48x** |
| `ledger_header` | point | 0.485 | **0.325** | **1.49x** | 0.559 | **0.372** | **1.50x** |
| `transaction_entry` | point | 0.541 | **0.405** | **1.34x** | 0.634 | **0.507** | **1.25x** |
| `tx_recent` | point | 0.657 | **0.511** | **1.29x** | 0.759 | **0.592** | **1.28x** |
| `account_info_signer_lists` | variant | 0.505 | **0.335** | **1.51x** | 0.570 | **0.384** | **1.48x** |
| `account_info_v2` | variant | 0.500 | **0.347** | **1.44x** | 0.562 | **0.404** | **1.39x** |
| `account_lines_peer` | variant | 1.67 | **1.18** | **1.42x** | 1.84 | **1.31** | **1.40x** |
| `account_objects_type_offer` | variant | 0.760 | **0.470** | **1.62x** | 0.846 | **0.577** | **1.46x** |
| `account_objects_type_state` | variant | 1.71 | **0.697** | **2.45x** | 2.07 | **0.809** | **2.56x** |
| `account_tx_binary` | variant | 1.57 | **1.05** | **1.50x** | 1.74 | **1.23** | **1.42x** |
| `account_tx_forward` | variant | 7.85 | **2.63** | **2.98x** | 9.46 | **2.92** | **3.24x** |
| `account_tx_one_ledger` | variant | 9.23 | **3.29** | **2.80x** | 11.9 | **3.55** | **3.36x** |
| `account_tx_v2` | variant | 8.10 | **2.72** | **2.98x** | 9.72 | **2.99** | **3.26x** |
| `book_offers_iou_iou` | variant | 1.39 | **0.691** | **2.01x** | 1.56 | **0.788** | **1.98x** |
| `book_offers_reverse` | variant | 3.59 | **1.14** | **3.14x** | 3.93 | **1.26** | **3.11x** |
| `book_offers_taker` | variant | 4.21 | **1.44** | **2.92x** | 4.61 | **1.60** | **2.89x** |
| `ledger_by_hash` | variant | 0.489 | **0.329** | **1.49x** | 0.565 | **0.394** | **1.44x** |
| `ledger_data_type_amm` | variant | 0.680 | **0.392** | **1.74x** | 0.783 | **0.433** | **1.81x** |
| `ledger_data_v2` | variant | 8.90 | **2.07** | **4.30x** | 10.8 | **2.23** | **4.86x** |
| `ledger_entry_amm_typed` | variant | 0.615 | **0.365** | **1.68x** | 0.707 | **0.417** | **1.69x** |
| `ledger_entry_check_binary` | variant | 0.488 | **0.328** | **1.49x** | 0.566 | **0.369** | **1.53x** |
| `ledger_entry_credential_binary` | variant | 0.487 | **0.341** | **1.43x** | 0.547 | **0.418** | **1.31x** |
| `ledger_entry_delegate_binary` | variant | 0.510 | **0.318** | **1.60x** | 0.562 | **0.364** | **1.54x** |
| `ledger_entry_directory_owner` | variant | 0.520 | **0.333** | **1.56x** | 0.597 | **0.405** | **1.47x** |
| `ledger_entry_nftokenoffer_binary` | variant | 0.505 | **0.332** | **1.52x** | 0.586 | **0.388** | **1.51x** |
| `ledger_entry_nftokenpage_binary` | variant | 0.501 | **0.356** | **1.41x** | 2.77 | **0.496** | **5.60x** |
| `ledger_entry_offer_binary` | variant | 0.503 | **0.336** | **1.50x** | 0.564 | **0.381** | **1.48x** |
| `ledger_entry_offer_typed` | variant | 0.503 | **0.367** | **1.37x** | 0.579 | **0.443** | **1.31x** |
| `ledger_entry_ripplestate_binary` | variant | 0.470 | **0.337** | **1.39x** | 0.544 | **0.385** | **1.41x** |
| `ledger_entry_ripplestate_typed` | variant | 0.505 | **0.332** | **1.52x** | 0.580 | **0.409** | **1.42x** |
| `ledger_entry_ticket_binary` | variant | 0.483 | **0.334** | **1.45x** | 0.540 | **0.409** | **1.32x** |
| `ledger_entry_ticket_typed` | variant | 0.487 | **0.329** | **1.48x** | 0.552 | **0.380** | **1.45x** |
| `ledger_expanded_v2` | variant | 15.8 | **5.30** | **2.99x** | 19.5 | **5.76** | **3.39x** |
| `ledger_owner_funds` | variant | 16.6 | **5.64** | **2.93x** | 21.3 | **6.07** | **3.50x** |
| `ledger_tx_binary` | variant | 5.66 | **3.82** | **1.48x** | 6.15 | **4.02** | **1.53x** |
| `tx_recent_binary` | variant | 0.644 | **0.455** | **1.42x** | 0.710 | **0.554** | **1.28x** |
| `tx_recent_v2` | variant | 0.677 | **0.490** | **1.38x** | 0.780 | **0.600** | **1.30x** |
| `account_lines_200` | medium | 3.15 | **1.53** | **2.05x** | 3.77 | **1.67** | **2.25x** |
| `account_nfts_minter` | medium | 1.42 | **0.872** | **1.63x** | 1.70 | **0.956** | **1.78x** |
| `account_objects_200` | medium | 5.76 | **1.84** | **3.13x** | 7.99 | **2.10** | **3.80x** |
| `account_offers_trader` | medium | 0.726 | **0.455** | **1.59x** | 0.798 | **0.552** | **1.44x** |
| `account_tx_busy_50` | medium | 7.92 | **2.63** | **3.01x** | 9.68 | **2.94** | **3.29x** |
| `book_offers_rlusd_200` | medium | 13.8 | **3.86** | **3.58x** | 15.4 | **4.17** | **3.69x** |
| `book_offers_usd_50` | medium | 4.33 | **1.48** | **2.93x** | 4.90 | **1.62** | **3.02x** |
| `ledger_tx_hashes` | medium | 3.81 | **2.43** | **1.57x** | 5.89 | **2.64** | **2.23x** |
| `nft_buy_offers` | medium | 0.470 | **0.330** | **1.43x** | 0.548 | **0.374** | **1.46x** |
| `noripple_check_50` | medium | 248 | **190** | **1.30x** | 261 | **195** | **1.34x** |
| `owner_info` | medium | 1.39 | **0.746** | **1.86x** | 1.69 | **0.838** | **2.02x** |
| `tx_history` | medium | 1.19 | **0.698** | **1.71x** | 1.40 | **0.827** | **1.70x** |
| `account_lines_200_page2` | page | 3.08 | **1.65** | **1.87x** | 3.72 | **1.76** | **2.11x** |
| `account_objects_200_page2` | page | 5.72 | **1.66** | **3.46x** | 6.82 | **1.83** | **3.73x** |
| `account_tx_busy_50_page2` | page | 7.96 | **2.69** | **2.96x** | 9.86 | **2.88** | **3.43x** |
| `ledger_data_256_page2` | page | 6.25 | **1.74** | **3.60x** | 7.62 | **1.91** | **3.99x** |
| `dex_amm_info_top1` | dex | 0.650 | **0.467** | **1.39x** | 0.737 | **0.569** | **1.29x** |
| `dex_amm_info_top2` | dex | 0.618 | **0.399** | **1.55x** | 0.698 | **0.454** | **1.54x** |
| `dex_book_offers_top1` | dex | 2.05 | **0.841** | **2.44x** | 2.31 | **0.949** | **2.43x** |
| `dex_book_offers_top2` | dex | 2.24 | **0.762** | **2.94x** | 2.51 | **0.861** | **2.92x** |
| `dex_book_offers_top3` | dex | 2.05 | **0.589** | **3.48x** | 2.28 | **0.666** | **3.43x** |
| `account_lines_400` | heavy | 5.63 | **2.78** | **2.03x** | 6.09 | **3.06** | **1.99x** |
| `account_tx_busy_200` | heavy | 29.6 | **9.84** | **3.00x** | 32.6 | **10.4** | **3.13x** |
| `gateway_balances_rlusd` | heavy | 593 | **435** | **1.36x** | 641 | **446** | **1.44x** |
| `ledger_data_2048_binary` | heavy | 26.1 | **13.4** | **1.95x** | 28.0 | **14.1** | **1.98x** |
| `ledger_data_256` | heavy | 8.96 | **2.20** | **4.07x** | 10.7 | **2.43** | **4.41x** |
| `ledger_full_expanded` | heavy | 15.2 | **5.18** | **2.94x** | 19.1 | **5.66** | **3.37x** |
| `err_account_lines_bad_marker` | error | 0.466 | **0.310** | **1.50x** | 0.542 | **0.370** | **1.47x** |
| `err_account_malformed` | error | 0.441 | **0.340** | **1.30x** | 0.502 | **0.416** | **1.21x** |
| `err_account_missing` | error | 0.393 | **0.285** | **1.38x** | 0.443 | **0.317** | **1.40x** |
| `err_account_not_found` | error | 0.470 | **0.332** | **1.41x** | 0.520 | **0.400** | **1.30x** |
| `err_account_tx_bad_range` | error | 0.434 | **0.295** | **1.47x** | 0.491 | **0.360** | **1.36x** |
| `err_amm_not_found` | error | 0.494 | **0.330** | **1.50x** | 2.33 | **0.400** | **5.84x** |
| `err_bad_api_version` | error | 0.366 | **0.222** | **1.65x** | 0.408 | **0.302** | **1.35x** |
| `err_book_offers_no_gets` | error | 0.457 | **0.350** | **1.30x** | 0.515 | **0.424** | **1.21x** |
| `err_ledger_bad_index` | error | 0.410 | **0.310** | **1.32x** | 0.466 | **0.385** | **1.21x** |
| `err_ledger_entry_no_selector` | error | 0.458 | **0.311** | **1.47x** | 0.518 | **0.385** | **1.35x** |
| `err_ledger_entry_not_found` | error | 0.441 | **0.361** | **1.22x** | 0.493 | **0.435** | **1.13x** |
| `err_ledger_future` | error | 0.519 | **0.353** | **1.47x** | 0.596 | **0.457** | **1.30x** |
| `err_ledger_pruned` | error | 0.523 | **0.353** | **1.48x** | 0.600 | **0.408** | **1.47x** |
| `err_tx_malformed` | error | 0.407 | **0.327** | **1.25x** | 0.451 | **0.413** | **1.09x** |
| `err_tx_not_found` | error | 0.485 | **0.364** | **1.34x** | 0.536 | **0.474** | **1.13x** |
| `err_unknown_method` | error | 0.392 | **0.292** | **1.34x** | 0.437 | **0.381** | **1.15x** |


## Appendix B. Data and reproduction

All files are in [`infra/bench/rpc-latency/`](../../infra/bench/rpc-latency/).

| data | file |
|---|---|
| rippled latency samples (run 5) and request set | `2026-11-25-run5-rippled.jsonl`, `2026-11-25-run5-cases.json` |
| quaxar latency samples (run 7) and request set | `2026-11-25-run7-quaxar.jsonl`, `2026-11-25-run7-cases.json` |
| rippled resources, 3 h | `2026-11-25-run5-resources-rippled.csv`; rotation times in `2026-11-25-rippled-rotations.csv` |
| quaxar resources, 45 min after #174 | `2026-11-26-resources-quaxar-d5a22b7a.csv` |
| quaxar resources during run 7 | `2026-11-25-run7-resources-quaxar.csv` |

```bash
# Tables
python3 scripts/rpc_latency_report.py OUT \
    infra/bench/rpc-latency/2026-11-25-run5-rippled.jsonl \
    infra/bench/rpc-latency/2026-11-25-run7-quaxar.jsonl
# Figures (needs matplotlib)
D=infra/bench/rpc-latency
python3 scripts/perf_compare_charts.py docs/perf/img/2026-11-quaxar-vs-rippled \
    $D/2026-11-25-run5-rippled.jsonl $D/2026-11-25-run7-quaxar.jsonl \
    $D/2026-11-25-run5-resources-rippled.csv $D/2026-11-26-resources-quaxar-d5a22b7a.csv 4.8
# A new run, on the node's own host (30 calls per round, as in section 1)
python3 scripts/rpc_latency_bench.py generate --out cases.json
python3 scripts/rpc_latency_bench.py run --cases cases.json --server quaxar --calls 30 --out samples.jsonl
bash infra/bench/rpc-latency/resource_sampler.sh quaxar resources.csv 30 2700
```

`resource_sampler.sh` has the test hosts' store paths and NVMe device names at the top;
edit them for another host.
