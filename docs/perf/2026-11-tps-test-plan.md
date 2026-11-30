# Throughput test plan: a quaxar network under RippleX's 2025 method

This is the plan written before the 28 November 2026 run; the results are in
[2026-11-28-throughput-vs-rippled.md](2026-11-28-throughput-vs-rippled.md).
Prices were checked on 2026-11-26. The tools it names (`tps.py`, `tps-fork`,
`tps-loadgen`) are not in this repository.

## 1. Goal

Measure the sustained transaction throughput of a private network of quaxar
nodes, set up the way RippleX set up rippled in its
[Batch Transaction Performance Testing Report (2025)](https://dev.to/ripplexdev/batch-transaction-performance-testing-report-13j8).
We do not run rippled; RippleX's numbers are quoted for comparison.

## 2. What the 2025 report specifies, and what we choose

| Item | RippleX 2025 | This test |
|---|---|---|
| Nodes | 5 validators, 4 P2P nodes taking the load | same |
| Hosts | `z1d.2xlarge` (8 cores, 64 GB, 300 GB NVMe for the database) | same |
| Load | 4 load servers submitting continuously to the 4 P2P nodes | 4 load hosts; their type is not given, we use `c7i.xlarge` |
| Network | one AWS region, shared VPC | one zone of us-east-2, own VPC security group |
| Ledger | mainnet snapshot (2024-08-22) plus 250k synthetic accounts | mainnet snapshot taken on test day, plus 250k accounts |
| Accounts | sources and destinations unique within each consensus cycle | same |
| Config | taken from a UNL mainnet validator, minimal changes to isolate the network | our mainnet validator's config, the same minimal changes; default `[transaction_queue]` |
| Workload | payment mix: XRP-XRP, IOU direct, AMM/LOB with 1 path × 1 step, 3 × 3, 6 × 8 | same five types; weights are not given, we use 20% each |
| Deadline | ledgers validated within 5 s; each miss counted as an "overvalidation" | same |
| Reported | TPS, ledger throughput, ledger publish latency, response time, overvalidations, CPU, memory | same |
| Result | payment mix: 161 TPS, 2 of 936 ledgers late, 10% CPU, 16 GB RAM | to be measured |

One run in the report covers about 900–1,000 ledgers, about an hour.

## 3. Network and isolation

| Role | Count | Instance | Spot, us-east-2b |
|---|---|---|---|
| Validators | 5 | `z1d.2xlarge` | $0.176/h |
| P2P nodes | 4 | `z1d.2xlarge` | $0.176/h |
| Load hosts | 4 | `c7i.xlarge` (4 vCPU, 8 GB) | $0.061/h |

- One security group: peer, RPC and WebSocket traffic only between members,
  SSH only from the operator's IP.
- Config changes from the mainnet validator: `network_id 1000`, `[ips_fixed]`
  with private IPs only, `peer_private = 1`, a `[validators]` list of the 5
  test keys, data paths on the NVMe. `[node_size]` is `huge`, to use the
  64 GB.
- After the snapshot sync (section 4) the security group's outbound peer port
  is closed, so no node can reach mainnet.
- Every resource is tagged `quaxar-tps=<run-id>`. Each host terminates itself
  after 5 hours. `down` deletes everything with the tag and then checks that
  nothing is left.

## 4. Ledger: mainnet snapshot with controlled funds

Funding 250k accounts needs XRP, and we hold no mainnet funds. RippleX does
not say how it funded its accounts. Our method:

1. **Sync.** One P2P host starts first, alone, as a non-validating mainnet
   node, and syncs. The mainnet validator is not touched.
2. **Fork offline.** Stop it. A new offline tool, `tools/tps-fork`, opens the
   store and takes the last validated ledger L. In ledger L+1 it sets a
   `RegularKey` that we control on one account holding a large liquid XRP
   balance, and changes nothing else. No XRP is created or moved. The tool
   writes L+1's state, header and SQLite rows.
3. **Copy.** The forked store (about 8 GB) is copied to the other 8 nodes over
   the private network, in about 10 s per host.
4. **Start.** All 9 nodes start with `--load --valid`, on the same ledger,
   with mainnet's amendments and fees.

## 5. Workload

- **Market.** Built by transactions at setup: 4 issuers with currencies USD,
  EUR, JPY and GBP; trust lines and balances for the accounts that make IOU
  and path payments; AMM pools and order books for XRP and every currency
  pair. Liquidity is sized so that payments do not drain it.
- **Payments.** Validators do no path finding, so the load generator builds
  the `Paths` and `SendMax` itself:
  - XRP to XRP;
  - IOU direct;
  - cross-currency with 1 path of 1 step;
  - 3 paths of 3 steps;
  - 6 paths of 8 steps (the protocol maximum).
- **Fees.** Paid at the open-ledger fee reported by `fee`, so the default fee
  escalation stays in effect as it would on mainnet.
- **Optional baseline.** XRP payments only, to give context for RippleX's
  2022 figure of 2,199 TPS.

## 6. Making setup fast

| Item | How |
|---|---|
| quaxar and the load generator | Cross-built locally for x86-64 with `cargo zigbuild` (glibc 2.35). Fallback: one `c7i.8xlarge` spot build host for about 10 minutes. |
| Bundle | Binaries, configs, 5 validator keys and 250k account seeds, made locally. Uploaded once to the first host, fetched by the others over the private network. |
| Boot | cloud-init mounts the NVMe and installs the bundle in about 90 s. No `apt update`, no compiling. |
| Order of launch | The sync host runs alone first. The other 12 hosts launch only after the fork is ready, so we don't pay for them while the sync runs. |
| Baseline copy | After funding and the market setup, every node saves a copy of its store on its own NVMe. Each later run restores it in seconds instead of repeating the setup. |
| Orchestration | `infra/tps/tps.py` with subcommands `sync`, `fork`, `up`, `install`, `start`, `setup`, `baseline`, `run`, `collect`, `down` and `status`. It uses the AWS CLI and parallel SSH, every step is idempotent and checks its own result, and all output goes to one run directory. |

## 7. Load generator (`tools/tps-loadgen`)

- **Distribution.** One process per load host, each sending to one P2P node
  over WebSocket. The four processes are coordinated by start time and
  account ranges.
- **Sending.** Open loop at a fixed target rate. Signing runs on a thread pool
  just ahead of sending. Each account's sequence number is tracked, and no
  account is sent from twice within one ledger.
- **Measurement.** A validated-ledger subscription on one validator records,
  per ledger: transaction count by type, close time, and publish latency
  (time from the previous validated ledger). The load generator records the
  submit response time and engine result. `resource_sampler.sh` runs on every
  host.
- **Schedule.** Fixed target rates, as in the report. First 2-minute steps
  (50, 100, 150, 200, 300, 400, 600, 800, 1,000 TPS, …) to find where ledgers
  start missing the 5 s deadline. Then a 60-minute run at the highest rate
  with at most 1% of ledgers late, and one run one step above it.

## 8. Testing before money is spent

| Gate | What | Cost |
|---|---|---|
| G1 | Unit tests: load-generator rate control, sequence tracking, ledger statistics; `tps-fork` on a small store | free |
| G2 | Local 9-node quaxar network, started from a forked local ledger, running the full `tps.py` flow (setup, baseline, 1-minute steps) at 20–100 TPS, with ledger-hash agreement checked | free |
| G3 | `tps-fork` on a synced mainnet store, on the G5 host; quaxar opens the result with `--load` in standalone mode and a payment from the controlled account succeeds | in G5 |
| G4 | `aws ec2 run-instances --dry-run`: permissions, key pair and security group in us-east-2 | free |
| G5 | One spot z1d for up to an hour: boot, NVMe mount, bundle install, mainnet sync time, G3 on that host, teardown leaves nothing tagged | ~$0.20 |
| Lint | `shellcheck` and `ruff` on the scripts; `clippy` and tests on both tools | free |

The 13-host run starts only after G1–G5 pass. If the run follows directly,
the G5 host becomes its sync host.

## 9. Timeline and cost

| Step | Hosts | Time |
|---|---|---|
| Mainnet sync and fork (timed in G5) | 1 | ~30–60 min |
| Launch and install the other 12 | 13 | 5 min |
| Start the network, fund 250k accounts, build the market | 13 | ~25 min |
| Save the baseline copy | 13 | 5 min |
| Ramp with 2-minute steps | 13 | ~25 min |
| 60-minute run at the chosen rate, plus one step above | 13 | ~70 min |
| Optional XRP-only baseline (ramp and 20-minute hold) | 13 | ~40 min |
| `collect` and `down` | 13 | 10 min |

| | Rate | Time | Cost |
|---|---|---|---|
| Sync host alone | $0.18/h | ~1 h | $0.18 |
| 13 hosts (9 × z1d + 4 × c7i.xlarge, spot) | $1.83/h | ~2.3 h (3 h with the baseline) | **$4.2–5.5** |
| Worst case, all on-demand | $7.41/h | 3 h | $22 |

Sources:
- spot prices: `aws ec2 describe-spot-price-history`, us-east-2b, 2026-11-26;
- on-demand prices: [ec2.shop](https://ec2.shop) (z1d.2xlarge $0.744/h, c7i.xlarge $0.1785/h);
- the cheapest zone came from comparing 7 US and EU regions. us-east-2b's 7-day spot maximum was $0.184/h; London was $0.247/h.

The Spot Advisor lists z1d interruptions above 20% per month in every region.
A lost host is relaunched on demand, restored from the baseline copy, and the
current step is rerun.

## 10. Risks

| Risk | Mitigation |
|---|---|
| quaxar cannot `--load` a forked mainnet ledger as a private network | Proved in G3 before the full run |
| Forks or stalls under load | Hash agreement checked every ledger. Stop, keep logs, fix, restore the baseline, rerun. |
| Load hosts are the limit | CPU sampled on each. Switch to `c7i.2xlarge` if one passes 70%. |
| Our 20% workload weights differ from RippleX's | Stated in the report, and the XRP-only run gives a second, weight-free number |
| The mainnet sync takes longer than estimated | Only 1 host is running during the sync; timed in G5 |
