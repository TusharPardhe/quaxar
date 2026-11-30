# quaxar sustains 1.55× rippled's payment load on RippleX's benchmark

*Measured on AWS on 28 November 2026. All times are UTC.*

In 2025 RippleX published how much payment traffic rippled can carry before
its ledgers fall behind. I rebuilt their test network on AWS, ran quaxar on it,
and pushed it until it broke. This post covers what I found.

- quaxar processed **250 payments per second for 50 minutes** and kept
  **99.5% of ledgers inside the 5-second deadline**. RippleX's published
  figure for rippled on the same layout is **161 per second**, so that is
  **1.55×**.
- With no deadline, quaxar landed up to **497 payments per second**. The
  largest ledger held **12,538 transactions**.
- All five validators built byte-identical ledgers in every run: **0 hash
  mismatches**.
- The next limit is known. At 300 payments per second, turning the agreed
  payments into a ledger takes about a second.

![Throughput: rippled 161 TPS, quaxar 250 TPS sustained, 497 TPS peak](img/2026-11-28-throughput-vs-rippled/fig1-headline.svg)

---

## The number to beat

RippleX measured rippled in its
[*Batch Transaction Performance Testing Report*](https://dev.to/ripplexdev/batch-transaction-performance-testing-report-13j8)
(Qi Zhao and Luc des Trois Maisons, 2025). Its baseline row, "Payment Mixed
load", is **161.22 payments per second, with 2 of 936 ledgers late, 10% CPU
and 16 GB of memory**. I did not run rippled myself; every rippled number here
is theirs.

I ran two builds of quaxar on the same network:

- **quaxar** is `main` at `975aee9a`.
- **quaxar (rippled ticks)** is the same code with my two tick-timing changes
  (#183 and #185) reverted, so its consensus heartbeat behaves exactly like
  rippled's. I built it locally; it is not a published branch.

Comparing the two shows which gains come from faster code and which come from
timing.

## The test network

```
              4 load generators (c7i.xlarge)
              l0        l1        l2        l3
              │         │         │         │      payments over WebSocket
              ▼         ▼         ▼         ▼
             p0        p1        p2        p3      4 gateway nodes (z1d.2xlarge)
              └────┬────┴────┬────┴────┬────┘
                   ▼         ▼         ▼           relay and consensus
             v0    v1    v2    v3    v4            5 validators (z1d.2xlarge)
```

| | RippleX (rippled) | This test (quaxar) |
|---|---|---|
| Validators / gateway nodes | 5 / 4 | 5 / 4 |
| Server | `z1d.2xlarge`: 8 cores, 64 GB, 300 GB NVMe | same |
| Load servers | 4, type not stated | 4 × `c7i.xlarge` |
| Network | one AWS region, shared VPC | one zone (us-east-2b), private security group |
| Ledger | mainnet copy (2024-08-22) + 250,000 accounts | mainnet copy (ledger 108,624,611, test day) + 250,000 accounts |
| A late ledger | validated more than 5 s after the previous one | same |

Once the mainnet copy was made, the network was cut off from mainnet. Clocks
were synced with chrony to the Amazon Time Sync Service.

### The payments

RippleX's mixed load has five payment types. It doesn't publish their shares,
so I used 20% each. The load generators' own counts confirm the split: 150,000
of each type in the 250-per-second hold.

| Type | What it is |
|---|---|
| XRP-XRP | send XRP |
| IOU-Direct | send an issued currency along a trust line |
| AMM/LOB 1path1step | convert XRP to a currency through one market |
| AMM/LOB 3path3step | 3 alternative routes, each through 3 currencies |
| AMM/LOB 6path8step | 6 alternative routes, each through all 8 currencies (the protocol maximum) |

The 3- and 6-route payments are the expensive ones, because each crosses
several AMM pools and order books. They are two fifths of the load.

Before the runs I built markets on the test ledger: one issuer with 8
currencies (USD, EUR, JPY, GBP, CHF, AUD, CAD, SGD), 160,008 trust lines, 36
AMM pools (XRP with each currency, plus every currency pair) and 72 order-book
offers. Each account sends at most once per ledger. Fees follow the network's
normal fee escalation: 1.2× the current fee, capped at 1 XRP.

### The runs

| Run | What it shows |
|---|---|
| **Ramp**: 100 → 600 per second in 120 s steps | where ledgers start missing the deadline |
| **Hold**: one rate for 50–60 minutes | whether a rate is sustainable (at most 1% of ledgers late) |
| **Stress**: 300 → 1,300 per second | what happens past the limit |

Every run started from the same saved copy of the ledger.

## Results

### 250 per second holds; 300 doesn't

![Ledger interval over each hold](img/2026-11-28-throughput-vs-rippled/fig5-holds.svg)

| Hold | Ledgers | Late (>5 s) | Mean interval | Typical ledger | Largest within 5 s | Largest overall |
|---|---|---|---|---|---|---|
| **quaxar, 250 per second, 50 min** | 855 | **4 (0.47%) ✓** | 3.49 s | 766 tx | 1,348 | 2,241 |
| quaxar, 300 per second, 60 min | 866 | 47 (5.4%) ✗ | 4.14 s | – | 2,104 | 2,324 |
| quaxar (rippled ticks), 300 per second, 60 min | 839 | 45 (5.4%) ✗ | 4.27 s | – | 1,877 | 2,629 |
| *rippled (RippleX), 161 per second, ~1 h* | *936* | *2 (0.21%)* | *3.91 s* | *~630 tx* | *–* | *–* |

At 250 per second, quaxar's ledgers came faster than rippled's did at 161:
3.49 s against 3.91 s on average. The 250 hold ran 50 minutes instead of 60
because the servers were close to their shutdown time.

### Where the deadline breaks

![Payments landing per second against payments sent](img/2026-11-28-throughput-vs-rippled/fig2-landed.svg)

![Ledger interval during the ramp](img/2026-11-28-throughput-vs-rippled/fig3-interval.svg)

![Share of late ledgers per ramp step](img/2026-11-28-throughput-vs-rippled/fig4-late-share.svg)

**quaxar**

| Sent per second | Landed per second | Mean interval | Late | Largest within 5 s | Largest overall |
|---|---|---|---|---|---|
| 100 | 107 | 3.15 s | 0/33 | 870 | 870 |
| 150 | 150 | 3.00 s | 0/35 | 452 | 452 |
| 200 | 200 | 3.00 s | 0/35 | 607 | 607 |
| **250** | **253** | **3.41 s** | **0/31** | **1,064** | **1,064** |
| 300 | 299 | 4.09 s | 2/25 | 1,653 | 1,653 |
| 350 | 350 | 4.56 s | 7/23 | 1,939 | 1,939 |
| 400 | 398 | 4.97 s | 11/21 | 1,841 | 2,432 |
| 500 | **497** | 6.90 s | 15/15 | – | 4,363 |
| 600 | 509 | 12.43 s | 7/7 | – | **12,538** |

**quaxar (rippled ticks)**

| Sent per second | Landed per second | Mean interval | Late | Largest within 5 s | Largest overall |
|---|---|---|---|---|---|
| 100 | 107 | 3.60 s | 0/29 | 832 | 832 |
| 150 | 150 | 3.72 s | 0/28 | 632 | 632 |
| 200 | 200 | 3.61 s | 0/29 | 808 | 808 |
| **250** | **249** | **4.01 s** | **0/26** | **1,060** | **1,060** |
| 300 | 301 | 4.34 s | 1/24 | 1,445 | 1,445 |
| 350 | 348 | 4.64 s | 8/23 | 1,761 | 2,134 |
| 400 | 396 | 5.18 s | 12/20 | 1,494 | 2,502 |
| 500 | 488 | 7.14 s | 15/15 | – | 5,232 |
| 600 | 481 | 13.30 s | 8/8 | – | 9,870 |

At the start of each run, payments queue for a few seconds while the fee
settles, and that backlog lands in the first step. That's why 100 sent shows
as 107 landed.

- Up to 250 per second, everything sent lands and no ledger is late.
- From 300 to 400, payments still land, but more and more ledgers take longer
  than 5 s.
- At 500, every ledger is late (about 7 s), yet quaxar still lands 497 per
  second.
- **Both builds break at the same point.** The tick changes make ledgers 0.5
  to 0.7 s quicker at normal load. They don't add capacity.

### Past the limit

| Sent per second | quaxar landed | Mean interval | Largest ledger | rippled ticks landed | Mean interval | Largest ledger |
|---|---|---|---|---|---|---|
| 300 | 293 | 4.14 s | 3,500 | 315 | 4.44 s | 2,458 |
| 400 | 396 | 5.07 s | 2,298 | 397 | 5.04 s | 2,388 |
| 500 | 464 | 7.12 s | 5,521 | 488 | 7.42 s | 5,090 |
| 600 | 504 | 10.84 s | 6,674 | 304 | 17.22 s | 11,243 |
| 800 | – (no ledger validated during the step) | – | – | 291 | 13.63 s | 7,701 |
| 1,000 | – | – | – | – | – | – |
| 1,300 | – | – | – | – | – | – |

The stress run starts straight at 300 per second. Its start-up backlog built
ledgers of 1,011, 1,691, 2,470 and then 3,500 transactions in the first
minute, which is where the 3,500 comes from.

What each payment got back on submission shows how the network protects
itself:

| Sent per second | quaxar | quaxar (rippled ticks) |
|---|---|---|
| 300 | applied 75%, queued 25% | applied 87%, queued 13% |
| 600 | applied 51%, queued 49% | queued 59%, applied 41% |
| 800 | queued 97% | refused, queue full 99% |
| 1,300 | refused, queue full 51%; queued 24% | out of sequence 59%; expired 21% |

As load rises, the open-ledger fee climbs, from about 11,000 drops at 250 per
second to the 1 XRP cap at 800 and above. Payments that don't pay enough are
queued, then refused once the queue is full. This is the XRP Ledger's normal
fee escalation, the same as in rippled.

No ledger validated during the 800 step (quaxar) or the 1,000 step (rippled
ticks). Before each following test I restored the saved ledger and confirmed
that the network was validating again.

### How big a ledger gets

![Largest ledgers within 5 s and overall](img/2026-11-28-throughput-vs-rippled/fig6-ledger-size.svg)

| Run | Largest validated within 5 s | Largest overall |
|---|---|---|
| Hold 250, quaxar | 1,348 | 2,241 (5.3 s) |
| Hold 300, quaxar | 2,104 | 2,324 (5.0 s) |
| Hold 300, rippled ticks | 1,877 | 2,629 (6.2 s) |
| Ramp, quaxar | 1,939 | **12,538** (15.5 s) |
| Ramp, rippled ticks | 1,761 | 9,870 (20.7 s) |
| Stress, quaxar | 1,292 | 6,674 (10.3 s) |
| Stress, rippled ticks | 2,063 | 11,243 |

A ledger counts as "within 5 s" only if it and the ledger before it were both
on time, so a ledger that just caught up after a late one isn't credited.

For scale, mainnet's record is 3,254 transactions in one ledger (ledger
106,965,249, September 2026,
[reported here](https://crypto.news/xrp-ledger-records-3254-transactions-in-one-ledger/)).
That ledger was mostly one-drop XRP payments, the cheapest kind. Two fifths of
these ledgers are multi-route payments, so the counts aren't directly
comparable.

### CPU and memory

![CPU and memory per node at 250 TPS](img/2026-11-28-throughput-vs-rippled/fig8-resources.svg)

Means over the 250-per-second hold:

| Node | Host CPU | quaxar CPU | Memory (RSS) mean / max | Disk writes |
|---|---|---|---|---|
| v0–v4 (validators) | 13.2–13.8% | 1.04–1.10 cores | 9.7–10.6 GB / 11.3–12.6 GB | 102–104 MB/s |
| p0–p3 (gateways) | 13.9–14.1% | 1.10–1.13 cores | 10.9–11.6 GB / 13.2–14.0 GB | 102–108 MB/s |
| l0–l3 (load) | 0.5–0.8% | – | – | – |
| *rippled (RippleX), 161 per second* | *10%* | *–* | *16 GB* | *–* |

quaxar used about one of each server's 8 cores and less memory than rippled,
while carrying 55% more load. RippleX doesn't say how it measured CPU, so its
10% may not be measured the same way.

## What made the difference

Every change keeps ledgers byte-identical to rippled's and the consensus rules
unchanged. The rippled-ticks build has every change except the two tick
changes, and it breaks at the same load. So the capacity comes from the code
changes, and the tick changes only shorten ledgers.

The changes are described one by one at
[quaxar.xyz/improvements](https://quaxar.xyz/improvements):

- [Reading each ledger entry once](https://quaxar.xyz/improvements/parse-once) (#181, #182)
- [Forgetting old transactions cheaply](https://quaxar.xyz/improvements/hash-router) (#184)
- [Saving a ledger in one pass](https://quaxar.xyz/improvements/saving-ledgers) (#179, #180)
- [Ticking on the same second](https://quaxar.xyz/improvements/heartbeat) (#183, #185), the only
  place where quaxar intentionally behaves differently from rippled, and in
  timing only

## What limits quaxar now

![Accept time at 300 TPS](img/2026-11-28-throughput-vs-rippled/fig7-accept.svg)

At 300 per second, a validator needs about **1 second** to turn the agreed
payments into a ledger:

| Step | Median |
|---|---|
| Build the ledger (apply 1,236 payments) | 613 ms |
| Save changed data | 128 ms |
| Rebuild the open ledger for the next round | 305 ms |
| Whole accept | 987 ms (about 0.8 ms per payment) |

With accept taking about a second, a validator that falls one heartbeat tick
behind can't catch up. If two or three of the five fall behind together, no
80% group forms and the round drags to 4–6 s. Those are the late ledgers:

| 300 per second hold | Rounds | All in step | 1 behind | 2 behind | 3 behind | 4 behind |
|---|---|---|---|---|---|---|
| quaxar | 856 | 243 | 362 | 182 | 57 | 12 |
| quaxar (rippled ticks) | 835 | 202 | 307 | 229 | 91 | 6 |

No thread was CPU-bound; the cost is the accept step itself, which runs in
series. Getting accept well under a second, with a faster build, a smaller
rebuild and cheaper saving, is the path to 2× rippled (about 320 per second).

## Caveats

- **Payment shares.** RippleX lists the same five types but not their shares.
  If its mix is lighter than 20% each, 1.55× understates quaxar; if heavier, it
  overstates it.
- **I didn't run rippled.** Its figures are RippleX's, on a 2024 ledger and an
  unstated rippled version.
- **One run per threshold.** The 250 hold was 50 minutes, not 60.
- **The rippled-ticks build wasn't held at 250**, so the comparison of the two
  builds rests on the ramps and the 300 holds.
- **CPU.** RippleX's CPU measure is not defined. Memory is comparable: their
  RES is RSS.
- **Lateness** is measured from one validator's ledger stream.

## How the numbers were measured

| Number | How |
|---|---|
| Ledger interval, late | time between validated ledgers on one validator's stream; over 5 s is late; the first 15 s of each step are skipped |
| Landed per second | payments in validated ledgers ÷ time |
| Hash agreement | all 5 validators asked for each ledger's hash |
| CPU, memory, writes | sampled every 10 s on all 13 servers |
| Submit results, latency, fee | per second on each load generator |
| Accept timing | validator log |

The per-run tables are in [2026-11-28-throughput-data.md](2026-11-28-throughput-data.md).
The charts are drawn by [`scripts/tps_charts.py`](../../scripts/tps_charts.py)
from the run's results directory (needs matplotlib). The AWS harness and the
load generator live in a separate repository that is not published yet. The
servers ran from 08:52 to 15:07 and cost about $19.

## Appendix: setup details

### Servers

| Host | Role | Instance | Market |
|---|---|---|---|
| v0–v4 | validator | z1d.2xlarge | spot |
| p0 | gateway, mainnet sync host | z1d.2xlarge | on-demand |
| p1–p3 | gateway | z1d.2xlarge | spot |
| l0–l3 | load generator | c7i.xlarge | on-demand |

All ran Ubuntu 24.04 with the ledger store on the instance NVMe (ext4). Config:
`network_id 1000`, private `[ips_fixed]`, `peer_private = 1`,
`[node_size] huge`, `[node_db] type = fjall`, `online_delete = 512`, default
`[transaction_queue]`.

### Ledger setup

| Item | Count |
|---|---|
| Mainnet sync time (p0, running quaxar) | 1,153 s |
| Keys derived | 251,003 |
| Funding accounts (1 issuer, 1 market maker, 1,000 hubs) | 1,002 |
| Test accounts / accounts for IOU and route payments | 250,000 / 20,000 |
| Trust lines / issued balances | 160,008 / 20,008 |
| AMM pools / offers | 36 / 72 |
| Saved copy per node | 9.3–9.6 GB |

The forked ledger gives one large mainnet XRP account
(`rMQ98K56yXJbDGv49ZSmW51sLn94Xe1mu1`) a RegularKey under my control on the
isolated network only. No XRP was created or moved on mainnet.

### Run schedule

| Run | Build | Start | Steps |
|---|---|---|---|
| ramp | quaxar | 10:02:02 | 100, 150, 200, 250, 300, 350, 400, 500, 600 per second, 120 s each |
| ramp | quaxar (rippled ticks) | 10:25:50 | same |
| hold 300 | quaxar (rippled ticks) | 10:50:04 | 300 per second, 3,600 s |
| hold 300 | quaxar | 12:01:32 | 300 per second, 3,600 s |
| stress | quaxar | 13:12:15 | 300, 400, 500, 600, 800, 1,000, 1,300 per second, 120 s each |
| stress | quaxar (rippled ticks) | 13:43:31 | same (a first attempt was cut off and discarded) |
| hold 250 | quaxar | 14:08:25 | 250 per second, 3,000 s |
