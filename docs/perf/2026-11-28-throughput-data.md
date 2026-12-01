# Throughput test data, 28 November 2026

Per-run tables behind [the throughput report](2026-11-28-throughput-vs-rippled.md). Times are UTC. "quaxar (rippled ticks)" is the same code with the tick-timing changes #183 and #185 removed.

Each run has the same tables:

| Table | Contents |
|---|---|
| Ledgers | Ledger interval statistics for each step, and the largest ledger within 5 s and overall |
| Hosts | For every server in each step: host CPU, quaxar CPU in cores, memory, disk writes and load average |
| Load generators | Submit results, latency and fees for each step |
| Payments sent, by type | Payments of each type over the whole run |
| Validated transaction results | Results of payments in sampled validated ledgers |

## 1. Hold 250 TPS × 3,000 s, quaxar, 14:08:25

### Ledgers

| Target TPS | Landed TPS | Ledgers | Median | Mean | p90 | p99 | Max | >5 s | Share >5 s | Tx/ledger (mean) | Largest within 5 s | Largest overall |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 250 | 251 | 855 | 3.30 s | 3.49 s | 4.25 s | 4.71 s | 5.34 s | 4 | 0.5% | 875 | 1,348 | 2,241 |

### Hosts (mean over each step; quaxar CPU in cores; host CPU as % of all vCPUs)


**250 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 13.6% | 1.08 | 10.0 GB | 12.0 GB | 101.8 MB/s | 1.05 |
| v1 | 13.3% | 1.06 | 9.9 GB | 11.6 GB | 103.9 MB/s | 1.18 |
| v2 | 13.8% | 1.10 | 10.6 GB | 12.6 GB | 104.4 MB/s | 1.21 |
| v3 | 13.6% | 1.08 | 10.3 GB | 11.9 GB | 102.8 MB/s | 1.14 |
| v4 | 13.2% | 1.04 | 9.7 GB | 11.3 GB | 104.4 MB/s | 1.16 |
| p0 | 13.9% | 1.10 | 11.6 GB | 14.0 GB | 101.8 MB/s | 1.30 |
| p1 | 14.1% | 1.13 | 11.1 GB | 13.2 GB | 101.7 MB/s | 1.31 |
| p2 | 14.0% | 1.11 | 10.9 GB | 13.3 GB | 104.9 MB/s | 1.28 |
| p3 | 14.0% | 1.12 | 11.0 GB | 13.5 GB | 108.1 MB/s | 1.24 |
| l0 (load) | 0.8% | – | – | – | – | 0.05 |
| l1 (load) | 0.5% | – | – | – | – | 0.04 |
| l2 (load) | 0.8% | – | – | – | – | 0.06 |
| l3 (load) | 0.8% | – | – | – | – | 0.07 |

### Load generators (per second, over each step)

| Target TPS | Sent/s (all 4) | Submit p50 | Submit p90 | Submit p99 | Accepted at submit | Mean fee (drops) |
|---|---|---|---|---|---|---|
| 250 | 250 | 1.3 ms | 2.2 ms | 4.9 ms | 100.0% | 10743 |

### Payments sent, by type (whole run, all 4 load hosts)

| Type | Sent | Share |
|---|---|---|
| xrp | 150000 | 20.0% |
| iou | 150000 | 20.0% |
| p1 | 150000 | 20.0% |
| p3 | 150000 | 20.0% |
| p6 | 150000 | 20.0% |

### Validated transaction results (sampled ledgers, whole run)

| Type and result | Count |
|---|---|
| Payment tesSUCCESS | 50584 |

## 2. Hold 300 TPS × 3,600 s, quaxar, 12:01:32

### Ledgers

| Target TPS | Landed TPS | Ledgers | Median | Mean | p90 | p99 | Max | >5 s | Share >5 s | Tx/ledger (mean) | Largest within 5 s | Largest overall |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 300 | 300 | 866 | 4.10 s | 4.14 s | 4.80 s | 5.79 s | 6.21 s | 47 | 5.4% | 1243 | 2,104 | 2,324 |

### Hosts (mean over each step; quaxar CPU in cores; host CPU as % of all vCPUs)


**300 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 17.2% | 1.36 | 12.9 GB | 15.5 GB | 109.3 MB/s | 1.57 |
| v1 | 17.1% | 1.35 | 12.1 GB | 14.9 GB | 109.1 MB/s | 1.57 |
| v2 | 17.4% | 1.39 | 12.8 GB | 14.9 GB | 112.5 MB/s | 1.49 |
| v3 | 17.5% | 1.39 | 12.8 GB | 14.9 GB | 110.0 MB/s | 1.51 |
| v4 | 17.0% | 1.34 | 12.0 GB | 14.5 GB | 110.1 MB/s | 1.47 |
| p0 | 17.9% | 1.43 | 14.5 GB | 16.7 GB | 109.3 MB/s | 1.64 |
| p1 | 18.4% | 1.46 | 14.2 GB | 17.4 GB | 109.3 MB/s | 1.81 |
| p2 | 18.3% | 1.45 | 13.7 GB | 16.7 GB | 112.1 MB/s | 1.64 |
| p3 | 18.0% | 1.44 | 14.5 GB | 17.5 GB | 113.1 MB/s | 1.53 |
| l0 (load) | 0.8% | – | – | – | – | 0.06 |
| l1 (load) | 0.8% | – | – | – | – | 0.05 |
| l2 (load) | 0.9% | – | – | – | – | 0.06 |
| l3 (load) | 0.7% | – | – | – | – | 0.04 |

### Load generators (per second, over each step)

| Target TPS | Sent/s (all 4) | Submit p50 | Submit p90 | Submit p99 | Accepted at submit | Mean fee (drops) |
|---|---|---|---|---|---|---|
| 300 | 300 | 1.4 ms | 2.5 ms | 6.1 ms | 100.0% | 5897 |

### Payments sent, by type (whole run, all 4 load hosts)

| Type | Sent | Share |
|---|---|---|
| xrp | 216000 | 20.0% |
| iou | 216000 | 20.0% |
| p1 | 216000 | 20.0% |
| p3 | 216000 | 20.0% |
| p6 | 216000 | 20.0% |

### Validated transaction results (sampled ledgers, whole run)

| Type and result | Count |
|---|---|
| Payment tesSUCCESS | 72220 |

## 3. Hold 300 TPS × 3,600 s, quaxar (rippled ticks), 10:50:04

### Ledgers

| Target TPS | Landed TPS | Ledgers | Median | Mean | p90 | p99 | Max | >5 s | Share >5 s | Tx/ledger (mean) | Largest within 5 s | Largest overall |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 300 | 300 | 839 | 4.38 s | 4.27 s | 4.85 s | 5.57 s | 6.47 s | 45 | 5.4% | 1284 | 1,877 | 2,629 |

### Hosts (mean over each step; quaxar CPU in cores; host CPU as % of all vCPUs)


**300 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 17.2% | 1.36 | 12.3 GB | 14.9 GB | 107.6 MB/s | 1.52 |
| v1 | 17.1% | 1.35 | 12.5 GB | 14.4 GB | 108.1 MB/s | 1.52 |
| v2 | 17.5% | 1.40 | 13.3 GB | 15.5 GB | 110.0 MB/s | 1.50 |
| v3 | 17.9% | 1.42 | 13.6 GB | 15.7 GB | 109.3 MB/s | 1.51 |
| v4 | 17.2% | 1.37 | 12.4 GB | 14.8 GB | 108.4 MB/s | 1.52 |
| p0 | 18.3% | 1.46 | 15.7 GB | 18.4 GB | 108.8 MB/s | 1.57 |
| p1 | 18.5% | 1.47 | 14.9 GB | 17.7 GB | 107.4 MB/s | 1.60 |
| p2 | 18.7% | 1.48 | 14.6 GB | 16.8 GB | 110.9 MB/s | 1.75 |
| p3 | 18.7% | 1.49 | 15.6 GB | 18.9 GB | 111.1 MB/s | 1.74 |
| l0 (load) | 0.9% | – | – | – | – | 0.04 |
| l1 (load) | 0.8% | – | – | – | – | 0.04 |
| l2 (load) | 0.9% | – | – | – | – | 0.07 |
| l3 (load) | 0.9% | – | – | – | – | 0.03 |

### Load generators (per second, over each step)

| Target TPS | Sent/s (all 4) | Submit p50 | Submit p90 | Submit p99 | Accepted at submit | Mean fee (drops) |
|---|---|---|---|---|---|---|
| 300 | 300 | 1.4 ms | 2.6 ms | 6.8 ms | 100.0% | 5162 |

### Payments sent, by type (whole run, all 4 load hosts)

| Type | Sent | Share |
|---|---|---|
| xrp | 216000 | 20.0% |
| iou | 216000 | 20.0% |
| p1 | 216000 | 20.0% |
| p3 | 216000 | 20.0% |
| p6 | 216000 | 20.0% |

### Validated transaction results (sampled ledgers, whole run)

| Type and result | Count |
|---|---|
| Payment tesSUCCESS | 70721 |

## 4. Ramp, quaxar, 10:02:02

### Ledgers

| Target TPS | Landed TPS | Ledgers | Median | Mean | p90 | p99 | Max | >5 s | Share >5 s | Tx/ledger (mean) | Largest within 5 s | Largest overall |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 100 | 107 | 33 | 3.01 s | 3.15 s | 4.09 s | 4.22 s | 4.22 s | 0 | 0.0% | 336 | 870 | 870 |
| 150 | 150 | 35 | 3.00 s | 3.00 s | 3.09 s | 3.17 s | 3.17 s | 0 | 0.0% | 450 | 452 | 452 |
| 200 | 200 | 35 | 3.01 s | 3.00 s | 3.03 s | 3.12 s | 3.12 s | 0 | 0.0% | 600 | 607 | 607 |
| 250 | 253 | 31 | 3.09 s | 3.41 s | 4.18 s | 4.67 s | 4.67 s | 0 | 0.0% | 863 | 1,064 | 1,064 |
| 300 | 299 | 25 | 4.03 s | 4.09 s | 4.73 s | 5.23 s | 5.23 s | 2 | 8.0% | 1222 | 1,653 | 1,653 |
| 350 | 350 | 23 | 4.48 s | 4.56 s | 5.48 s | 5.74 s | 5.74 s | 7 | 30.4% | 1596 | 1,939 | 1,939 |
| 400 | 398 | 21 | 5.02 s | 4.97 s | 5.64 s | 5.82 s | 5.82 s | 11 | 52.4% | 1977 | 1,841 | 2,432 |
| 500 | 497 | 15 | 6.69 s | 6.90 s | 7.67 s | 8.29 s | 8.29 s | 15 | 100.0% | 3425 | – | 4,363 |
| 600 | 509 | 7 | 13.35 s | 12.43 s | 17.00 s | 17.00 s | 17.00 s | 7 | 100.0% | 6325 | – | 12,538 |

### Hosts (mean over each step; quaxar CPU in cores; host CPU as % of all vCPUs)


**100 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 6.1% | 0.51 | 2.1 GB | 2.5 GB | 35.0 MB/s | 1.41 |
| v1 | 6.0% | 0.51 | 2.0 GB | 2.5 GB | 34.7 MB/s | 1.41 |
| v2 | 6.2% | 0.52 | 2.1 GB | 2.6 GB | 35.4 MB/s | 1.40 |
| v3 | 5.2% | 0.44 | 2.1 GB | 2.5 GB | 40.5 MB/s | 1.92 |
| v4 | 6.2% | 0.52 | 2.1 GB | 2.5 GB | 55.2 MB/s | 2.05 |
| p0 | 5.5% | 0.47 | 2.1 GB | 2.5 GB | 33.8 MB/s | 1.46 |
| p1 | 5.8% | 0.49 | 2.2 GB | 2.6 GB | 35.2 MB/s | 2.00 |
| p2 | 5.9% | 0.50 | 2.2 GB | 2.6 GB | 33.4 MB/s | 1.94 |
| p3 | 5.9% | 0.50 | 2.3 GB | 2.6 GB | 34.5 MB/s | 1.39 |
| l0 (load) | 0.6% | – | – | – | – | 0.02 |
| l1 (load) | 0.5% | – | – | – | – | 0.02 |
| l2 (load) | 0.6% | – | – | – | – | 0.04 |
| l3 (load) | 0.6% | – | – | – | – | 0.00 |

**150 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 7.6% | 0.60 | 3.1 GB | 3.5 GB | 70.6 MB/s | 0.56 |
| v1 | 7.6% | 0.60 | 3.1 GB | 3.4 GB | 70.6 MB/s | 0.66 |
| v2 | 8.0% | 0.64 | 3.2 GB | 3.6 GB | 73.4 MB/s | 0.53 |
| v3 | 7.5% | 0.62 | 3.3 GB | 3.7 GB | 50.1 MB/s | 0.96 |
| v4 | 6.8% | 0.54 | 3.0 GB | 3.4 GB | 49.3 MB/s | 0.79 |
| p0 | 7.3% | 0.57 | 3.1 GB | 3.4 GB | 70.5 MB/s | 0.79 |
| p1 | 8.2% | 0.68 | 3.2 GB | 3.6 GB | 72.0 MB/s | 0.87 |
| p2 | 10.0% | 0.84 | 3.2 GB | 3.7 GB | 95.4 MB/s | 0.91 |
| p3 | 9.4% | 0.77 | 3.2 GB | 3.5 GB | 95.1 MB/s | 0.77 |
| l0 (load) | 0.7% | – | – | – | – | 0.06 |
| l1 (load) | 0.5% | – | – | – | – | 0.02 |
| l2 (load) | 0.7% | – | – | – | – | 0.00 |
| l3 (load) | 0.7% | – | – | – | – | 0.04 |

**200 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 8.8% | 0.70 | 4.0 GB | 4.4 GB | 69.6 MB/s | 0.62 |
| v1 | 8.9% | 0.72 | 4.1 GB | 4.5 GB | 68.6 MB/s | 0.71 |
| v2 | 10.5% | 0.84 | 4.2 GB | 4.6 GB | 91.4 MB/s | 0.63 |
| v3 | 9.5% | 0.75 | 4.3 GB | 4.6 GB | 93.1 MB/s | 0.69 |
| v4 | 10.0% | 0.78 | 4.0 GB | 4.3 GB | 96.7 MB/s | 0.80 |
| p0 | 8.3% | 0.66 | 4.0 GB | 4.3 GB | 69.3 MB/s | 1.12 |
| p1 | 10.4% | 0.85 | 4.2 GB | 4.7 GB | 87.9 MB/s | 0.96 |
| p2 | 9.6% | 0.75 | 4.2 GB | 4.6 GB | 87.2 MB/s | 0.78 |
| p3 | 9.2% | 0.72 | 4.2 GB | 4.6 GB | 81.1 MB/s | 0.87 |
| l0 (load) | 0.7% | – | – | – | – | 0.06 |
| l1 (load) | 0.6% | – | – | – | – | 0.05 |
| l2 (load) | 0.7% | – | – | – | – | 0.02 |
| l3 (load) | 0.7% | – | – | – | – | 0.04 |

**250 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 14.0% | 1.09 | 5.1 GB | 5.5 GB | 101.7 MB/s | 1.31 |
| v1 | 14.2% | 1.14 | 5.3 GB | 5.7 GB | 107.4 MB/s | 1.03 |
| v2 | 13.3% | 1.06 | 5.4 GB | 5.9 GB | 108.5 MB/s | 0.96 |
| v3 | 15.5% | 1.16 | 5.8 GB | 6.4 GB | 113.4 MB/s | 1.35 |
| v4 | 14.0% | 1.12 | 5.3 GB | 5.9 GB | 104.6 MB/s | 1.01 |
| p0 | 14.7% | 1.20 | 5.4 GB | 6.1 GB | 124.1 MB/s | 1.23 |
| p1 | 13.8% | 1.11 | 5.6 GB | 6.1 GB | 106.0 MB/s | 0.97 |
| p2 | 14.4% | 1.16 | 5.7 GB | 6.3 GB | 106.1 MB/s | 1.05 |
| p3 | 13.2% | 1.06 | 5.7 GB | 6.2 GB | 88.7 MB/s | 0.98 |
| l0 (load) | 0.9% | – | – | – | – | 0.09 |
| l1 (load) | 0.7% | – | – | – | – | 0.04 |
| l2 (load) | 0.8% | – | – | – | – | 0.01 |
| l3 (load) | 0.8% | – | – | – | – | 0.03 |

**300 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 15.2% | 1.22 | 6.4 GB | 6.9 GB | 104.2 MB/s | 1.43 |
| v1 | 15.4% | 1.22 | 6.6 GB | 7.1 GB | 104.5 MB/s | 0.94 |
| v2 | 18.4% | 1.49 | 6.7 GB | 7.5 GB | 133.4 MB/s | 1.59 |
| v3 | 16.9% | 1.38 | 7.2 GB | 8.2 GB | 107.8 MB/s | 1.11 |
| v4 | 15.8% | 1.28 | 6.9 GB | 7.5 GB | 96.2 MB/s | 1.15 |
| p0 | 17.2% | 1.40 | 7.1 GB | 8.0 GB | 104.8 MB/s | 1.68 |
| p1 | 18.8% | 1.52 | 7.4 GB | 8.1 GB | 124.5 MB/s | 1.19 |
| p2 | 17.7% | 1.44 | 7.4 GB | 8.1 GB | 97.0 MB/s | 1.21 |
| p3 | 18.0% | 1.45 | 7.1 GB | 7.5 GB | 131.4 MB/s | 1.66 |
| l0 (load) | 0.9% | – | – | – | – | 0.03 |
| l1 (load) | 0.7% | – | – | – | – | 0.03 |
| l2 (load) | 0.9% | – | – | – | – | 0.07 |
| l3 (load) | 0.8% | – | – | – | – | 0.01 |

**350 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 18.8% | 1.50 | 7.5 GB | 8.0 GB | 137.7 MB/s | 1.84 |
| v1 | 19.9% | 1.60 | 8.1 GB | 8.5 GB | 141.1 MB/s | 1.23 |
| v2 | 18.2% | 1.46 | 8.1 GB | 8.6 GB | 123.9 MB/s | 1.88 |
| v3 | 19.7% | 1.48 | 9.0 GB | 9.6 GB | 138.4 MB/s | 1.11 |
| v4 | 18.2% | 1.45 | 8.4 GB | 8.7 GB | 126.2 MB/s | 1.96 |
| p0 | 20.0% | 1.57 | 9.0 GB | 9.8 GB | 125.2 MB/s | 1.16 |
| p1 | 19.4% | 1.55 | 9.2 GB | 9.8 GB | 124.3 MB/s | 1.67 |
| p2 | 20.8% | 1.64 | 9.4 GB | 10.0 GB | 126.8 MB/s | 2.04 |
| p3 | 20.3% | 1.63 | 8.7 GB | 9.5 GB | 123.4 MB/s | 1.37 |
| l0 (load) | 1.0% | – | – | – | – | 0.19 |
| l1 (load) | 0.8% | – | – | – | – | 0.03 |
| l2 (load) | 0.9% | – | – | – | – | 0.06 |
| l3 (load) | 0.9% | – | – | – | – | 0.11 |

**400 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 19.9% | 1.61 | 8.9 GB | 9.0 GB | 130.1 MB/s | 1.20 |
| v1 | 20.4% | 1.65 | 9.3 GB | 9.8 GB | 127.2 MB/s | 1.20 |
| v2 | 21.2% | 1.66 | 9.4 GB | 9.7 GB | 142.7 MB/s | 1.44 |
| v3 | 19.5% | 1.57 | 10.2 GB | 10.4 GB | 132.9 MB/s | 1.90 |
| v4 | 20.0% | 1.59 | 9.3 GB | 9.6 GB | 137.4 MB/s | 1.57 |
| p0 | 19.8% | 1.57 | 10.8 GB | 11.2 GB | 115.3 MB/s | 1.64 |
| p1 | 21.6% | 1.75 | 10.7 GB | 11.2 GB | 129.9 MB/s | 1.42 |
| p2 | 22.4% | 1.78 | 10.7 GB | 11.2 GB | 145.5 MB/s | 1.97 |
| p3 | 21.4% | 1.74 | 10.1 GB | 10.4 GB | 143.2 MB/s | 2.37 |
| l0 (load) | 1.0% | – | – | – | – | 0.07 |
| l1 (load) | 0.9% | – | – | – | – | 0.06 |
| l2 (load) | 1.0% | – | – | – | – | 0.12 |
| l3 (load) | 0.8% | – | – | – | – | 0.04 |

**500 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 22.1% | 1.77 | 9.8 GB | 10.1 GB | 128.5 MB/s | 1.78 |
| v1 | 21.3% | 1.73 | 10.6 GB | 11.0 GB | 109.4 MB/s | 1.63 |
| v2 | 21.6% | 1.75 | 10.6 GB | 11.1 GB | 112.8 MB/s | 1.58 |
| v3 | 22.3% | 1.80 | 11.1 GB | 11.5 GB | 110.1 MB/s | 2.17 |
| v4 | 20.5% | 1.65 | 10.4 GB | 10.8 GB | 108.8 MB/s | 1.60 |
| p0 | 24.6% | 1.92 | 12.1 GB | 12.6 GB | 132.7 MB/s | 2.33 |
| p1 | 25.4% | 2.08 | 12.1 GB | 12.7 GB | 131.1 MB/s | 2.01 |
| p2 | 23.6% | 1.92 | 12.2 GB | 12.7 GB | 114.1 MB/s | 2.00 |
| p3 | 22.3% | 1.81 | 11.3 GB | 12.0 GB | 112.2 MB/s | 2.64 |
| l0 (load) | 1.2% | – | – | – | – | 0.11 |
| l1 (load) | 0.9% | – | – | – | – | 0.02 |
| l2 (load) | 1.1% | – | – | – | – | 0.04 |
| l3 (load) | 1.0% | – | – | – | – | 0.08 |

**600 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 24.1% | 1.93 | 11.0 GB | 11.3 GB | 106.1 MB/s | 1.98 |
| v1 | 26.8% | 2.08 | 11.7 GB | 12.2 GB | 112.3 MB/s | 2.22 |
| v2 | 26.8% | 2.07 | 12.0 GB | 12.3 GB | 111.1 MB/s | 2.19 |
| v3 | 25.8% | 2.05 | 12.4 GB | 12.6 GB | 104.7 MB/s | 2.15 |
| v4 | 26.4% | 2.08 | 11.7 GB | 12.1 GB | 131.8 MB/s | 2.19 |
| p0 | 31.3% | 2.43 | 13.5 GB | 13.9 GB | 131.4 MB/s | 2.50 |
| p1 | 31.1% | 2.53 | 13.7 GB | 14.2 GB | 129.9 MB/s | 2.68 |
| p2 | 26.4% | 2.07 | 13.4 GB | 13.6 GB | 131.4 MB/s | 2.13 |
| p3 | 30.3% | 2.38 | 12.7 GB | 13.0 GB | 106.8 MB/s | 2.91 |
| l0 (load) | 1.3% | – | – | – | – | 0.07 |
| l1 (load) | 1.0% | – | – | – | – | 0.06 |
| l2 (load) | 1.2% | – | – | – | – | 0.09 |
| l3 (load) | 1.2% | – | – | – | – | 0.07 |

### Load generators (per second, over each step)

| Target TPS | Sent/s (all 4) | Submit p50 | Submit p90 | Submit p99 | Accepted at submit | Mean fee (drops) |
|---|---|---|---|---|---|---|
| 100 | 100 | 1.4 ms | 2.2 ms | 3.3 ms | 100.0% | 12718 |
| 150 | 150 | 1.2 ms | 2.1 ms | 3.4 ms | 100.0% | 5010 |
| 200 | 200 | 1.2 ms | 2.1 ms | 5.3 ms | 100.0% | 21713 |
| 250 | 250 | 1.3 ms | 2.2 ms | 4.9 ms | 100.0% | 36731 |
| 300 | 300 | 1.3 ms | 2.3 ms | 12.5 ms | 99.9% | 8790 |
| 350 | 350 | 1.4 ms | 2.5 ms | 13.9 ms | 100.0% | 3414 |
| 400 | 400 | 1.5 ms | 2.5 ms | 20.1 ms | 100.0% | 5663 |
| 500 | 500 | 1.8 ms | 4.3 ms | 47.8 ms | 100.0% | 12849 |
| 600 | 600 | 9.0 ms | 365.3 ms | 510.1 ms | 98.2% | 389933 |

### Payments sent, by type (whole run, all 4 load hosts)

| Type | Sent | Share |
|---|---|---|
| xrp | 68400 | 20.0% |
| iou | 68400 | 20.0% |
| p1 | 68400 | 20.0% |
| p3 | 68400 | 20.0% |
| p6 | 68400 | 20.0% |

### Validated transaction results (sampled ledgers, whole run)

| Type and result | Count |
|---|---|
| Payment tesSUCCESS | 21849 |

## 5. Ramp, quaxar (rippled ticks), 10:25:50

### Ledgers

| Target TPS | Landed TPS | Ledgers | Median | Mean | p90 | p99 | Max | >5 s | Share >5 s | Tx/ledger (mean) | Largest within 5 s | Largest overall |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 100 | 107 | 29 | 3.68 s | 3.60 s | 3.80 s | 4.00 s | 4.00 s | 0 | 0.0% | 387 | 832 | 832 |
| 150 | 150 | 28 | 3.75 s | 3.72 s | 4.10 s | 4.56 s | 4.56 s | 0 | 0.0% | 558 | 632 | 632 |
| 200 | 200 | 29 | 3.78 s | 3.61 s | 4.02 s | 4.09 s | 4.09 s | 0 | 0.0% | 722 | 808 | 808 |
| 250 | 249 | 26 | 4.18 s | 4.01 s | 4.42 s | 4.48 s | 4.48 s | 0 | 0.0% | 1000 | 1,060 | 1,060 |
| 300 | 301 | 24 | 4.42 s | 4.34 s | 4.70 s | 5.83 s | 5.83 s | 1 | 4.2% | 1305 | 1,445 | 1,445 |
| 350 | 348 | 23 | 4.84 s | 4.64 s | 5.41 s | 5.79 s | 5.79 s | 8 | 34.8% | 1618 | 1,761 | 2,134 |
| 400 | 396 | 20 | 5.27 s | 5.18 s | 5.89 s | 6.29 s | 6.29 s | 12 | 60.0% | 2050 | 1,494 | 2,502 |
| 500 | 488 | 15 | 7.39 s | 7.14 s | 8.37 s | 8.49 s | 8.49 s | 15 | 100.0% | 3485 | – | 5,232 |
| 600 | 481 | 8 | 11.98 s | 13.30 s | 20.66 s | 20.66 s | 20.66 s | 8 | 100.0% | 6394 | – | 9,870 |

### Hosts (mean over each step; quaxar CPU in cores; host CPU as % of all vCPUs)


**100 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 7.7% | 0.64 | 2.1 GB | 2.7 GB | 34.4 MB/s | 1.34 |
| v1 | 7.7% | 0.64 | 2.1 GB | 2.7 GB | 34.2 MB/s | 1.52 |
| v2 | 7.7% | 0.65 | 2.3 GB | 2.9 GB | 34.5 MB/s | 1.72 |
| v3 | 8.6% | 0.72 | 2.2 GB | 2.8 GB | 44.6 MB/s | 1.86 |
| v4 | 8.5% | 0.71 | 2.2 GB | 2.8 GB | 54.4 MB/s | 1.62 |
| p0 | 7.5% | 0.64 | 2.3 GB | 2.8 GB | 32.9 MB/s | 1.73 |
| p1 | 7.7% | 0.65 | 2.3 GB | 2.8 GB | 34.4 MB/s | 1.76 |
| p2 | 8.2% | 0.69 | 2.4 GB | 2.9 GB | 32.5 MB/s | 1.44 |
| p3 | 7.4% | 0.62 | 2.5 GB | 3.0 GB | 33.6 MB/s | 1.74 |
| l0 (load) | 0.6% | – | – | – | – | 0.00 |
| l1 (load) | 0.5% | – | – | – | – | 0.00 |
| l2 (load) | 0.5% | – | – | – | – | 0.00 |
| l3 (load) | 0.5% | – | – | – | – | 0.02 |

**150 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 11.2% | 0.88 | 3.5 GB | 4.1 GB | 69.6 MB/s | 1.09 |
| v1 | 11.1% | 0.87 | 3.5 GB | 4.3 GB | 68.9 MB/s | 0.97 |
| v2 | 10.7% | 0.85 | 3.9 GB | 4.5 GB | 71.8 MB/s | 0.92 |
| v3 | 10.9% | 0.86 | 3.7 GB | 4.4 GB | 48.6 MB/s | 0.91 |
| v4 | 10.6% | 0.83 | 3.6 GB | 4.2 GB | 47.7 MB/s | 0.80 |
| p0 | 11.4% | 0.88 | 3.6 GB | 4.2 GB | 69.2 MB/s | 0.91 |
| p1 | 11.7% | 0.92 | 3.6 GB | 4.0 GB | 71.0 MB/s | 0.72 |
| p2 | 13.3% | 1.05 | 3.9 GB | 4.5 GB | 93.8 MB/s | 0.92 |
| p3 | 12.9% | 1.04 | 3.8 GB | 4.4 GB | 93.2 MB/s | 1.44 |
| l0 (load) | 0.7% | – | – | – | – | 0.03 |
| l1 (load) | 0.7% | – | – | – | – | 0.01 |
| l2 (load) | 0.7% | – | – | – | – | 0.03 |
| l3 (load) | 0.6% | – | – | – | – | 0.07 |

**200 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 13.9% | 1.09 | 5.3 GB | 6.2 GB | 67.0 MB/s | 1.19 |
| v1 | 13.2% | 1.05 | 5.4 GB | 6.1 GB | 67.3 MB/s | 1.08 |
| v2 | 14.6% | 1.19 | 5.6 GB | 6.3 GB | 90.3 MB/s | 1.29 |
| v3 | 13.1% | 1.05 | 5.3 GB | 6.1 GB | 92.0 MB/s | 0.99 |
| v4 | 12.7% | 1.02 | 5.0 GB | 5.5 GB | 98.5 MB/s | 0.98 |
| p0 | 13.3% | 1.08 | 5.5 GB | 6.5 GB | 67.8 MB/s | 0.86 |
| p1 | 14.4% | 1.15 | 5.2 GB | 6.1 GB | 86.1 MB/s | 1.27 |
| p2 | 14.4% | 1.16 | 5.6 GB | 6.4 GB | 85.8 MB/s | 1.07 |
| p3 | 13.1% | 1.06 | 5.5 GB | 6.2 GB | 87.3 MB/s | 1.03 |
| l0 (load) | 0.7% | – | – | – | – | 0.04 |
| l1 (load) | 0.7% | – | – | – | – | 0.07 |
| l2 (load) | 0.7% | – | – | – | – | 0.08 |
| l3 (load) | 0.7% | – | – | – | – | 0.01 |

**250 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 16.6% | 1.33 | 7.2 GB | 7.7 GB | 97.3 MB/s | 1.18 |
| v1 | 15.8% | 1.28 | 7.0 GB | 7.6 GB | 112.4 MB/s | 1.26 |
| v2 | 15.0% | 1.23 | 7.1 GB | 7.7 GB | 103.2 MB/s | 1.36 |
| v3 | 17.7% | 1.37 | 7.4 GB | 8.2 GB | 111.7 MB/s | 1.71 |
| v4 | 15.0% | 1.19 | 6.6 GB | 7.3 GB | 100.4 MB/s | 1.11 |
| p0 | 16.0% | 1.30 | 7.9 GB | 8.5 GB | 118.3 MB/s | 1.34 |
| p1 | 15.3% | 1.24 | 7.2 GB | 8.0 GB | 100.8 MB/s | 1.22 |
| p2 | 15.2% | 1.21 | 7.5 GB | 8.2 GB | 81.7 MB/s | 1.16 |
| p3 | 14.2% | 1.14 | 7.4 GB | 8.1 GB | 82.9 MB/s | 1.58 |
| l0 (load) | 0.8% | – | – | – | – | 0.07 |
| l1 (load) | 0.8% | – | – | – | – | 0.07 |
| l2 (load) | 0.8% | – | – | – | – | 0.09 |
| l3 (load) | 0.8% | – | – | – | – | 0.00 |

**300 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 16.6% | 1.31 | 8.7 GB | 9.3 GB | 104.0 MB/s | 1.45 |
| v1 | 16.5% | 1.26 | 8.5 GB | 9.2 GB | 104.5 MB/s | 1.37 |
| v2 | 18.6% | 1.48 | 8.7 GB | 9.2 GB | 131.3 MB/s | 1.74 |
| v3 | 17.5% | 1.37 | 9.2 GB | 9.9 GB | 107.2 MB/s | 1.70 |
| v4 | 16.2% | 1.27 | 8.0 GB | 8.4 GB | 107.3 MB/s | 1.44 |
| p0 | 16.7% | 1.32 | 9.7 GB | 10.4 GB | 104.5 MB/s | 1.37 |
| p1 | 17.6% | 1.39 | 9.3 GB | 10.0 GB | 105.6 MB/s | 1.26 |
| p2 | 19.5% | 1.52 | 9.6 GB | 10.4 GB | 109.7 MB/s | 1.55 |
| p3 | 17.7% | 1.41 | 9.3 GB | 10.0 GB | 111.7 MB/s | 1.50 |
| l0 (load) | 0.9% | – | – | – | – | 0.06 |
| l1 (load) | 0.9% | – | – | – | – | 0.03 |
| l2 (load) | 0.9% | – | – | – | – | 0.06 |
| l3 (load) | 0.8% | – | – | – | – | 0.04 |

**350 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 20.3% | 1.63 | 10.0 GB | 10.7 GB | 135.6 MB/s | 1.62 |
| v1 | 19.4% | 1.46 | 10.0 GB | 10.5 GB | 117.0 MB/s | 1.26 |
| v2 | 17.3% | 1.40 | 10.0 GB | 10.3 GB | 113.1 MB/s | 1.36 |
| v3 | 19.5% | 1.47 | 10.8 GB | 11.2 GB | 118.4 MB/s | 1.84 |
| v4 | 19.0% | 1.53 | 9.3 GB | 9.9 GB | 128.5 MB/s | 1.51 |
| p0 | 20.3% | 1.65 | 11.4 GB | 12.1 GB | 137.3 MB/s | 1.57 |
| p1 | 20.8% | 1.67 | 10.9 GB | 11.5 GB | 133.1 MB/s | 1.17 |
| p2 | 22.3% | 1.81 | 11.4 GB | 12.4 GB | 136.8 MB/s | 1.90 |
| p3 | 20.2% | 1.64 | 11.0 GB | 11.6 GB | 136.4 MB/s | 1.92 |
| l0 (load) | 0.9% | – | – | – | – | 0.12 |
| l1 (load) | 0.9% | – | – | – | – | 0.08 |
| l2 (load) | 0.9% | – | – | – | – | 0.03 |
| l3 (load) | 0.9% | – | – | – | – | 0.00 |

**400 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 19.6% | 1.54 | 11.5 GB | 12.1 GB | 111.6 MB/s | 2.24 |
| v1 | 19.2% | 1.54 | 11.4 GB | 11.9 GB | 107.1 MB/s | 2.00 |
| v2 | 20.3% | 1.64 | 11.0 GB | 11.4 GB | 152.6 MB/s | 1.81 |
| v3 | 21.7% | 1.76 | 11.9 GB | 12.4 GB | 154.3 MB/s | 1.19 |
| v4 | 20.0% | 1.59 | 10.8 GB | 11.4 GB | 127.3 MB/s | 1.79 |
| p0 | 20.3% | 1.58 | 13.2 GB | 14.0 GB | 112.2 MB/s | 1.58 |
| p1 | 20.8% | 1.67 | 12.5 GB | 13.1 GB | 131.2 MB/s | 1.79 |
| p2 | 23.3% | 1.79 | 13.7 GB | 14.6 GB | 121.8 MB/s | 2.07 |
| p3 | 22.0% | 1.76 | 12.5 GB | 13.5 GB | 128.6 MB/s | 1.47 |
| l0 (load) | 1.0% | – | – | – | – | 0.02 |
| l1 (load) | 0.9% | – | – | – | – | 0.10 |
| l2 (load) | 1.0% | – | – | – | – | 0.05 |
| l3 (load) | 1.0% | – | – | – | – | 0.03 |

**500 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 24.6% | 1.91 | 13.0 GB | 13.5 GB | 142.5 MB/s | 2.15 |
| v1 | 24.2% | 1.94 | 12.5 GB | 12.8 GB | 156.4 MB/s | 2.75 |
| v2 | 21.8% | 1.75 | 12.3 GB | 12.7 GB | 135.6 MB/s | 1.50 |
| v3 | 22.0% | 1.78 | 13.2 GB | 13.6 GB | 131.0 MB/s | 2.02 |
| v4 | 24.3% | 1.89 | 12.3 GB | 12.7 GB | 133.2 MB/s | 1.53 |
| p0 | 25.2% | 2.01 | 14.6 GB | 15.1 GB | 129.8 MB/s | 2.45 |
| p1 | 23.9% | 1.85 | 13.9 GB | 14.3 GB | 129.8 MB/s | 2.28 |
| p2 | 24.6% | 1.90 | 15.3 GB | 15.7 GB | 111.1 MB/s | 1.73 |
| p3 | 22.2% | 1.74 | 14.3 GB | 14.6 GB | 118.9 MB/s | 1.95 |
| l0 (load) | 1.1% | – | – | – | – | 0.00 |
| l1 (load) | 1.0% | – | – | – | – | 0.04 |
| l2 (load) | 1.0% | – | – | – | – | 0.12 |
| l3 (load) | 1.1% | – | – | – | – | 0.05 |

**600 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 26.8% | 2.17 | 14.3 GB | 14.6 GB | 133.5 MB/s | 2.08 |
| v1 | 28.2% | 2.30 | 13.9 GB | 14.1 GB | 119.3 MB/s | 2.26 |
| v2 | 27.4% | 2.16 | 13.5 GB | 13.8 GB | 104.3 MB/s | 2.27 |
| v3 | 27.8% | 2.14 | 14.5 GB | 14.7 GB | 89.3 MB/s | 2.51 |
| v4 | 29.8% | 2.34 | 13.6 GB | 13.9 GB | 91.8 MB/s | 1.79 |
| p0 | 30.5% | 2.49 | 16.0 GB | 16.3 GB | 103.3 MB/s | 2.70 |
| p1 | 29.3% | 2.28 | 15.2 GB | 15.5 GB | 90.7 MB/s | 2.58 |
| p2 | 30.8% | 2.39 | 16.7 GB | 17.0 GB | 92.6 MB/s | 2.73 |
| p3 | 30.2% | 2.36 | 15.7 GB | 15.9 GB | 92.4 MB/s | 2.70 |
| l0 (load) | 1.2% | – | – | – | – | 0.07 |
| l1 (load) | 1.1% | – | – | – | – | 0.02 |
| l2 (load) | 1.2% | – | – | – | – | 0.03 |
| l3 (load) | 1.1% | – | – | – | – | 0.00 |

### Load generators (per second, over each step)

| Target TPS | Sent/s (all 4) | Submit p50 | Submit p90 | Submit p99 | Accepted at submit | Mean fee (drops) |
|---|---|---|---|---|---|---|
| 100 | 100 | 1.5 ms | 2.4 ms | 4.1 ms | 100.0% | 14001 |
| 150 | 150 | 1.3 ms | 2.3 ms | 4.9 ms | 100.0% | 4454 |
| 200 | 200 | 1.3 ms | 2.4 ms | 5.0 ms | 100.0% | 4325 |
| 250 | 250 | 1.3 ms | 2.3 ms | 7.9 ms | 100.0% | 11365 |
| 300 | 300 | 1.4 ms | 2.5 ms | 13.5 ms | 100.0% | 7613 |
| 350 | 350 | 1.4 ms | 2.6 ms | 16.9 ms | 100.0% | 8559 |
| 400 | 400 | 1.6 ms | 2.8 ms | 19.5 ms | 100.0% | 4683 |
| 500 | 500 | 2.0 ms | 4.8 ms | 45.3 ms | 100.0% | 21842 |
| 600 | 600 | 51.4 ms | 520.2 ms | 627.0 ms | 99.9% | 226758 |

### Payments sent, by type (whole run, all 4 load hosts)

| Type | Sent | Share |
|---|---|---|
| xrp | 68400 | 20.0% |
| iou | 68400 | 20.0% |
| p1 | 68400 | 20.0% |
| p3 | 68400 | 20.0% |
| p6 | 68400 | 20.0% |

### Validated transaction results (sampled ledgers, whole run)

| Type and result | Count |
|---|---|
| Payment tesSUCCESS | 20987 |

## 6. Stress, quaxar, 13:12:15

### Ledgers

| Target TPS | Landed TPS | Ledgers | Median | Mean | p90 | p99 | Max | >5 s | Share >5 s | Tx/ledger (mean) | Largest within 5 s | Largest overall |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 300 | 293 | 26 | 4.07 s | 4.14 s | 5.16 s | 6.41 s | 6.41 s | 3 | 11.5% | 1212 | 1,292 | 3,500 |
| 400 | 396 | 21 | 5.24 s | 5.07 s | 5.58 s | 6.01 s | 6.01 s | 13 | 61.9% | 2010 | – | 2,298 |
| 500 | 464 | 14 | 6.87 s | 7.12 s | 9.89 s | 9.92 s | 9.92 s | 14 | 100.0% | 3306 | – | 5,521 |
| 600 | 504 | 5 | 10.33 s | 10.84 s | 14.38 s | 14.38 s | 14.38 s | 5 | 100.0% | 5459 | – | 6,674 |
| 800 | – | 0 | – | – | – | – | – | – | – | – | – | – |
| 1000 | – | 0 | – | – | – | – | – | – | – | – | – | – |
| 1300 | – | 0 | – | – | – | – | – | – | – | – | – | – |

### Hosts (mean over each step; quaxar CPU in cores; host CPU as % of all vCPUs)


**300 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 17.8% | 1.50 | 2.8 GB | 3.9 GB | 94.7 MB/s | 2.20 |
| v1 | 16.9% | 1.44 | 2.7 GB | 3.7 GB | 95.3 MB/s | 1.78 |
| v2 | 17.6% | 1.51 | 2.8 GB | 3.8 GB | 88.4 MB/s | 2.08 |
| v3 | 18.3% | 1.55 | 2.8 GB | 4.1 GB | 94.9 MB/s | 2.44 |
| v4 | 18.2% | 1.53 | 2.9 GB | 4.3 GB | 94.3 MB/s | 2.04 |
| p0 | 17.8% | 1.53 | 2.8 GB | 3.9 GB | 95.1 MB/s | 2.05 |
| p1 | 17.9% | 1.54 | 3.0 GB | 4.1 GB | 85.8 MB/s | 2.34 |
| p2 | 18.8% | 1.60 | 3.1 GB | 4.3 GB | 95.9 MB/s | 2.21 |
| p3 | 17.7% | 1.50 | 3.0 GB | 4.1 GB | 96.2 MB/s | 1.75 |
| l0 (load) | 0.9% | – | – | – | – | 0.07 |
| l1 (load) | 0.8% | – | – | – | – | 0.02 |
| l2 (load) | 0.9% | – | – | – | – | 0.00 |
| l3 (load) | 0.7% | – | – | – | – | 0.07 |

**400 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 22.0% | 1.75 | 5.0 GB | 5.7 GB | 136.6 MB/s | 1.25 |
| v1 | 21.9% | 1.76 | 4.8 GB | 5.5 GB | 141.7 MB/s | 1.72 |
| v2 | 23.8% | 1.94 | 5.2 GB | 6.3 GB | 140.7 MB/s | 1.49 |
| v3 | 24.1% | 1.93 | 5.5 GB | 6.2 GB | 162.3 MB/s | 2.80 |
| v4 | 22.0% | 1.78 | 5.6 GB | 6.5 GB | 135.5 MB/s | 1.34 |
| p0 | 23.8% | 1.89 | 5.5 GB | 6.5 GB | 135.5 MB/s | 3.21 |
| p1 | 24.8% | 1.98 | 5.5 GB | 6.4 GB | 138.1 MB/s | 2.45 |
| p2 | 25.4% | 2.04 | 5.9 GB | 6.9 GB | 140.2 MB/s | 1.71 |
| p3 | 24.9% | 1.99 | 5.8 GB | 6.7 GB | 147.5 MB/s | 2.61 |
| l0 (load) | 1.0% | – | – | – | – | 0.05 |
| l1 (load) | 1.0% | – | – | – | – | 0.06 |
| l2 (load) | 1.0% | – | – | – | – | 0.05 |
| l3 (load) | 0.7% | – | – | – | – | 0.04 |

**500 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 20.8% | 1.66 | 6.7 GB | 7.4 GB | 127.0 MB/s | 1.42 |
| v1 | 22.8% | 1.82 | 6.6 GB | 7.2 GB | 137.6 MB/s | 1.88 |
| v2 | 24.7% | 2.01 | 7.4 GB | 8.1 GB | 143.8 MB/s | 1.74 |
| v3 | 25.5% | 2.08 | 7.4 GB | 8.0 GB | 148.1 MB/s | 2.87 |
| v4 | 24.1% | 1.96 | 7.6 GB | 8.2 GB | 147.8 MB/s | 2.17 |
| p0 | 26.4% | 2.17 | 7.7 GB | 8.5 GB | 143.3 MB/s | 2.30 |
| p1 | 24.1% | 1.94 | 7.5 GB | 8.0 GB | 138.4 MB/s | 2.09 |
| p2 | 26.4% | 2.13 | 8.2 GB | 8.9 GB | 128.2 MB/s | 2.52 |
| p3 | 25.3% | 2.07 | 7.9 GB | 8.7 GB | 135.6 MB/s | 2.68 |
| l0 (load) | 1.1% | – | – | – | – | 0.03 |
| l1 (load) | 1.1% | – | – | – | – | 0.10 |
| l2 (load) | 1.1% | – | – | – | – | 0.06 |
| l3 (load) | 0.9% | – | – | – | – | 0.00 |

**600 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 25.2% | 1.90 | 8.3 GB | 8.8 GB | 80.1 MB/s | 1.97 |
| v1 | 24.5% | 1.90 | 8.2 GB | 8.7 GB | 82.4 MB/s | 2.46 |
| v2 | 23.8% | 1.88 | 9.0 GB | 9.5 GB | 76.2 MB/s | 2.08 |
| v3 | 25.2% | 2.00 | 9.0 GB | 9.5 GB | 82.1 MB/s | 2.51 |
| v4 | 23.5% | 1.83 | 9.3 GB | 9.8 GB | 79.7 MB/s | 2.36 |
| p0 | 22.8% | 1.78 | 9.3 GB | 9.8 GB | 73.2 MB/s | 2.45 |
| p1 | 26.1% | 2.06 | 8.9 GB | 9.4 GB | 79.7 MB/s | 2.62 |
| p2 | 24.8% | 1.94 | 9.8 GB | 10.3 GB | 83.9 MB/s | 2.49 |
| p3 | 25.4% | 2.01 | 9.5 GB | 10.3 GB | 76.8 MB/s | 2.36 |
| l0 (load) | 1.3% | – | – | – | – | 0.00 |
| l1 (load) | 1.1% | – | – | – | – | 0.01 |
| l2 (load) | 1.2% | – | – | – | – | 0.01 |
| l3 (load) | 0.9% | – | – | – | – | 0.00 |

**800 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 20.1% | 1.63 | 9.6 GB | 10.2 GB | 73.3 MB/s | 1.67 |
| v1 | 14.5% | 1.11 | 9.0 GB | 9.4 GB | 55.9 MB/s | 1.52 |
| v2 | 18.5% | 1.49 | 10.1 GB | 10.2 GB | 72.4 MB/s | 1.70 |
| v3 | 28.3% | 2.34 | 10.3 GB | 11.1 GB | 61.6 MB/s | 2.51 |
| v4 | 24.3% | 1.98 | 10.3 GB | 10.5 GB | 75.8 MB/s | 2.29 |
| p0 | 24.8% | 1.99 | 10.6 GB | 11.3 GB | 33.0 MB/s | 2.35 |
| p1 | 28.6% | 2.25 | 10.6 GB | 11.0 GB | 67.7 MB/s | 2.35 |
| p2 | 24.8% | 1.96 | 11.2 GB | 11.7 GB | 60.5 MB/s | 2.17 |
| p3 | 33.0% | 2.64 | 12.0 GB | 12.6 GB | 57.7 MB/s | 2.85 |
| l0 (load) | 1.2% | – | – | – | – | 0.11 |
| l1 (load) | 1.2% | – | – | – | – | 0.03 |
| l2 (load) | 1.3% | – | – | – | – | 0.16 |
| l3 (load) | 0.8% | – | – | – | – | 0.01 |

**1000 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 5.5% | 0.44 | 10.2 GB | 10.3 GB | 8.6 MB/s | 0.91 |
| v1 | 5.7% | 0.47 | 9.5 GB | 9.6 GB | 8.5 MB/s | 0.81 |
| v2 | 5.8% | 0.48 | 10.1 GB | 10.2 GB | 9.2 MB/s | 0.91 |
| v3 | 8.4% | 0.59 | 11.2 GB | 11.3 GB | 8.6 MB/s | 1.66 |
| v4 | 18.4% | 1.50 | 10.8 GB | 11.1 GB | 10.9 MB/s | 1.87 |
| p0 | 14.9% | 1.16 | 11.7 GB | 11.8 GB | 36.9 MB/s | 1.88 |
| p1 | 13.2% | 0.96 | 11.3 GB | 11.3 GB | 12.5 MB/s | 1.55 |
| p2 | 14.1% | 1.11 | 11.8 GB | 11.9 GB | 37.0 MB/s | 1.42 |
| p3 | 19.9% | 1.51 | 13.3 GB | 13.5 GB | 32.9 MB/s | 2.17 |
| l0 (load) | 1.8% | – | – | – | – | 0.09 |
| l1 (load) | 2.2% | – | – | – | – | 0.07 |
| l2 (load) | 1.9% | – | – | – | – | 0.05 |
| l3 (load) | 1.0% | – | – | – | – | 0.06 |

**1300 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 4.9% | 0.39 | 10.2 GB | 10.2 GB | 12.5 MB/s | 0.68 |
| v1 | 6.5% | 0.54 | 9.5 GB | 9.6 GB | 34.9 MB/s | 0.44 |
| v2 | 4.7% | 0.38 | 10.0 GB | 10.1 GB | 13.3 MB/s | 0.46 |
| v3 | 5.6% | 0.45 | 11.1 GB | 11.2 GB | 15.7 MB/s | 0.35 |
| v4 | 17.0% | 1.35 | 10.9 GB | 11.0 GB | 12.4 MB/s | 1.31 |
| p0 | 10.3% | 0.84 | 11.8 GB | 11.8 GB | 12.8 MB/s | 0.99 |
| p1 | 7.7% | 0.61 | 11.3 GB | 11.4 GB | 13.9 MB/s | 0.60 |
| p2 | 7.2% | 0.61 | 12.0 GB | 12.2 GB | 13.4 MB/s | 0.49 |
| p3 | 19.7% | 1.59 | 13.4 GB | 13.8 GB | 17.1 MB/s | 1.45 |
| l0 (load) | 2.2% | – | – | – | – | 0.25 |
| l1 (load) | 2.3% | – | – | – | – | 0.08 |
| l2 (load) | 2.5% | – | – | – | – | 0.40 |
| l3 (load) | 2.8% | – | – | – | – | 0.05 |

### Load generators (per second, over each step)

| Target TPS | Sent/s (all 4) | Submit p50 | Submit p90 | Submit p99 | Accepted at submit | Mean fee (drops) |
|---|---|---|---|---|---|---|
| 300 | 300 | 1.5 ms | 2.8 ms | 7.4 ms | 100.0% | 165395 |
| 400 | 400 | 1.6 ms | 2.9 ms | 15.2 ms | 100.0% | 1872 |
| 500 | 500 | 1.9 ms | 8.7 ms | 73.5 ms | 99.1% | 28418 |
| 600 | 600 | 166.9 ms | 647.0 ms | 818.8 ms | 100.0% | 541863 |
| 800 | 800 | 0.0 ms | 0.0 ms | 0.0 ms | 97.5% | 979312 |
| 1000 | 1000 | 0.7 ms | 0.9 ms | 1.0 ms | 38.5% | 990667 |
| 1300 | 1300 | 0.7 ms | 1.0 ms | 23.8 ms | 24.3% | 992000 |

### Payments sent, by type (whole run, all 4 load hosts)

| Type | Sent | Share |
|---|---|---|
| xrp | 117851 | 20.0% |
| iou | 116039 | 19.7% |
| p1 | 117830 | 20.0% |
| p3 | 118267 | 20.1% |
| p6 | 118013 | 20.1% |

### Validated transaction results (sampled ledgers, whole run)

| Type and result | Count |
|---|---|
| Payment tesSUCCESS | 8967 |

## 7. Stress, quaxar (rippled ticks), 13:43:31

### Ledgers

| Target TPS | Landed TPS | Ledgers | Median | Mean | p90 | p99 | Max | >5 s | Share >5 s | Tx/ledger (mean) | Largest within 5 s | Largest overall |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 300 | 315 | 24 | 4.35 s | 4.44 s | 5.23 s | 6.33 s | 6.33 s | 4 | 16.7% | 1400 | 1,404 | 2,458 |
| 400 | 397 | 20 | 4.78 s | 5.04 s | 6.19 s | 6.22 s | 6.22 s | 9 | 45.0% | 2000 | 2,063 | 2,388 |
| 500 | 488 | 14 | 7.70 s | 7.42 s | 8.63 s | 9.41 s | 9.41 s | 14 | 100.0% | 3619 | – | 5,090 |
| 600 | 304 | 6 | 12.55 s | 17.22 s | 38.98 s | 38.98 s | 38.98 s | 6 | 100.0% | 5233 | – | 11,243 |
| 800 | 291 | 2 | 13.63 s | 13.63 s | 26.81 s | 26.81 s | 26.81 s | 1 | 50.0% | 3962 | – | 7,701 |
| 1000 | – | 0 | – | – | – | – | – | – | – | – | – | – |
| 1300 | – | 0 | – | – | – | – | – | – | – | – | – | – |

### Hosts (mean over each step; quaxar CPU in cores; host CPU as % of all vCPUs)


**300 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 19.2% | 1.56 | 3.0 GB | 4.2 GB | 96.6 MB/s | 2.06 |
| v1 | 18.7% | 1.53 | 2.9 GB | 3.9 GB | 99.2 MB/s | 2.02 |
| v2 | 20.0% | 1.66 | 3.1 GB | 4.1 GB | 116.9 MB/s | 2.11 |
| v3 | 19.4% | 1.61 | 3.0 GB | 4.0 GB | 99.2 MB/s | 2.70 |
| v4 | 18.9% | 1.55 | 3.0 GB | 4.0 GB | 96.6 MB/s | 1.98 |
| p0 | 19.1% | 1.59 | 3.1 GB | 4.3 GB | 97.5 MB/s | 1.74 |
| p1 | 20.6% | 1.70 | 3.1 GB | 4.2 GB | 114.0 MB/s | 1.66 |
| p2 | 21.2% | 1.76 | 3.2 GB | 4.1 GB | 119.9 MB/s | 2.17 |
| p3 | 18.9% | 1.58 | 3.3 GB | 4.4 GB | 99.8 MB/s | 1.97 |
| l0 (load) | 0.9% | – | – | – | – | 0.05 |
| l1 (load) | 0.8% | – | – | – | – | 0.01 |
| l2 (load) | 0.9% | – | – | – | – | 0.00 |
| l3 (load) | 0.9% | – | – | – | – | 0.19 |

**400 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 23.3% | 1.84 | 5.4 GB | 6.4 GB | 145.6 MB/s | 2.12 |
| v1 | 22.2% | 1.78 | 5.1 GB | 6.0 GB | 139.6 MB/s | 1.55 |
| v2 | 20.5% | 1.62 | 5.4 GB | 6.2 GB | 116.4 MB/s | 2.25 |
| v3 | 23.9% | 1.88 | 5.5 GB | 6.4 GB | 157.9 MB/s | 1.54 |
| v4 | 23.6% | 1.85 | 5.4 GB | 6.3 GB | 143.7 MB/s | 2.65 |
| p0 | 23.8% | 1.86 | 5.5 GB | 6.3 GB | 136.6 MB/s | 1.68 |
| p1 | 21.6% | 1.70 | 5.6 GB | 6.5 GB | 113.7 MB/s | 1.85 |
| p2 | 22.4% | 1.77 | 5.5 GB | 6.3 GB | 118.4 MB/s | 2.51 |
| p3 | 24.1% | 1.89 | 6.0 GB | 6.8 GB | 149.3 MB/s | 1.51 |
| l0 (load) | 1.0% | – | – | – | – | 0.01 |
| l1 (load) | 0.9% | – | – | – | – | 0.03 |
| l2 (load) | 1.0% | – | – | – | – | 0.00 |
| l3 (load) | 0.9% | – | – | – | – | 0.10 |

**500 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 23.7% | 1.87 | 7.6 GB | 8.3 GB | 131.2 MB/s | 2.26 |
| v1 | 25.2% | 2.01 | 7.0 GB | 7.8 GB | 141.7 MB/s | 2.06 |
| v2 | 24.7% | 1.96 | 7.2 GB | 7.9 GB | 143.5 MB/s | 2.27 |
| v3 | 24.4% | 1.92 | 7.3 GB | 8.0 GB | 140.5 MB/s | 1.94 |
| v4 | 24.6% | 1.96 | 7.4 GB | 8.1 GB | 145.8 MB/s | 2.47 |
| p0 | 26.2% | 2.07 | 7.4 GB | 8.0 GB | 149.0 MB/s | 1.46 |
| p1 | 27.3% | 2.17 | 7.7 GB | 8.3 GB | 141.7 MB/s | 2.01 |
| p2 | 27.9% | 2.24 | 7.5 GB | 8.1 GB | 149.9 MB/s | 2.18 |
| p3 | 26.6% | 2.12 | 8.0 GB | 8.7 GB | 150.5 MB/s | 1.90 |
| l0 (load) | 1.1% | – | – | – | – | 0.01 |
| l1 (load) | 1.0% | – | – | – | – | 0.07 |
| l2 (load) | 1.0% | – | – | – | – | 0.08 |
| l3 (load) | 1.0% | – | – | – | – | 0.02 |

**600 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 26.2% | 2.01 | 9.2 GB | 9.6 GB | 71.5 MB/s | 2.14 |
| v1 | 23.4% | 1.86 | 8.6 GB | 9.0 GB | 62.9 MB/s | 2.29 |
| v2 | 24.1% | 1.91 | 8.9 GB | 9.3 GB | 63.1 MB/s | 2.62 |
| v3 | 25.2% | 1.99 | 8.9 GB | 9.5 GB | 74.0 MB/s | 2.46 |
| v4 | 24.2% | 1.91 | 9.2 GB | 10.0 GB | 37.2 MB/s | 2.31 |
| p0 | 25.2% | 2.01 | 8.9 GB | 9.5 GB | 59.6 MB/s | 2.44 |
| p1 | 25.1% | 2.04 | 9.3 GB | 9.9 GB | 61.6 MB/s | 2.20 |
| p2 | 25.5% | 2.05 | 8.9 GB | 9.5 GB | 62.4 MB/s | 2.10 |
| p3 | 25.1% | 1.98 | 9.6 GB | 10.0 GB | 43.1 MB/s | 2.07 |
| l0 (load) | 1.1% | – | – | – | – | 0.10 |
| l1 (load) | 1.0% | – | – | – | – | 0.12 |
| l2 (load) | 1.1% | – | – | – | – | 0.06 |
| l3 (load) | 1.2% | – | – | – | – | 0.05 |

**800 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 16.8% | 1.36 | 9.8 GB | 9.8 GB | 11.9 MB/s | 1.74 |
| v1 | 13.2% | 1.06 | 9.3 GB | 9.3 GB | 24.4 MB/s | 1.58 |
| v2 | 14.9% | 1.21 | 9.5 GB | 9.6 GB | 30.7 MB/s | 1.69 |
| v3 | 19.2% | 1.57 | 9.6 GB | 9.8 GB | 13.5 MB/s | 1.75 |
| v4 | 18.8% | 1.53 | 10.1 GB | 10.4 GB | 33.0 MB/s | 1.97 |
| p0 | 19.8% | 1.58 | 10.1 GB | 10.2 GB | 9.6 MB/s | 2.09 |
| p1 | 20.5% | 1.62 | 10.4 GB | 10.4 GB | 25.1 MB/s | 1.75 |
| p2 | 20.4% | 1.64 | 10.2 GB | 10.3 GB | 11.0 MB/s | 1.86 |
| p3 | 22.1% | 1.83 | 10.5 GB | 10.7 GB | 53.2 MB/s | 1.80 |
| l0 (load) | 1.3% | – | – | – | – | 0.08 |
| l1 (load) | 0.9% | – | – | – | – | 0.09 |
| l2 (load) | 1.3% | – | – | – | – | 0.07 |
| l3 (load) | 1.3% | – | – | – | – | 0.12 |

**1000 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 16.9% | 1.30 | 10.3 GB | 10.4 GB | 43.7 MB/s | 1.68 |
| v1 | 11.4% | 0.87 | 9.7 GB | 9.8 GB | 30.0 MB/s | 1.38 |
| v2 | 11.7% | 0.81 | 9.9 GB | 10.0 GB | 25.1 MB/s | 1.24 |
| v3 | 25.1% | 1.88 | 9.9 GB | 10.0 GB | 50.7 MB/s | 1.70 |
| v4 | 14.1% | 1.01 | 10.6 GB | 10.8 GB | 21.3 MB/s | 1.43 |
| p0 | 25.3% | 1.86 | 10.8 GB | 10.8 GB | 46.6 MB/s | 1.80 |
| p1 | 25.5% | 2.02 | 11.0 GB | 11.0 GB | 45.5 MB/s | 1.85 |
| p2 | 26.2% | 2.15 | 10.8 GB | 10.9 GB | 58.6 MB/s | 2.08 |
| p3 | 22.9% | 1.70 | 11.3 GB | 11.3 GB | 24.1 MB/s | 1.71 |
| l0 (load) | 1.2% | – | – | – | – | 0.14 |
| l1 (load) | 1.2% | – | – | – | – | 0.01 |
| l2 (load) | 1.2% | – | – | – | – | 0.07 |
| l3 (load) | 1.1% | – | – | – | – | 0.18 |

**1300 TPS step**

| Host | Host CPU | quaxar CPU (cores) | quaxar RSS mean | RSS max | Writes | Load avg (1 min) |
|---|---|---|---|---|---|---|
| v0 | 3.4% | 0.26 | 10.3 GB | 10.3 GB | 25.6 MB/s | 0.43 |
| v1 | 3.2% | 0.26 | 9.7 GB | 9.7 GB | 25.8 MB/s | 0.49 |
| v2 | 3.2% | 0.26 | 9.9 GB | 10.0 GB | 27.0 MB/s | 0.35 |
| v3 | 13.7% | 1.08 | 9.9 GB | 9.9 GB | 0.0 MB/s | 1.25 |
| v4 | 2.9% | 0.18 | 10.5 GB | 10.6 GB | 25.9 MB/s | 0.43 |
| p0 | 14.7% | 1.15 | 10.8 GB | 10.9 GB | 0.0 MB/s | 1.24 |
| p1 | 12.9% | 0.95 | 11.2 GB | 11.2 GB | 26.3 MB/s | 1.21 |
| p2 | 12.6% | 0.94 | 10.9 GB | 11.0 GB | 27.4 MB/s | 1.11 |
| p3 | 14.6% | 1.13 | 11.4 GB | 11.4 GB | 29.2 MB/s | 1.22 |
| l0 (load) | 1.4% | – | – | – | – | 0.10 |
| l1 (load) | 4.8% | – | – | – | – | 0.06 |
| l2 (load) | 5.4% | – | – | – | – | 0.06 |
| l3 (load) | 4.5% | – | – | – | – | 0.27 |

### Load generators (per second, over each step)

| Target TPS | Sent/s (all 4) | Submit p50 | Submit p90 | Submit p99 | Accepted at submit | Mean fee (drops) |
|---|---|---|---|---|---|---|
| 300 | 300 | 1.6 ms | 2.9 ms | 6.7 ms | 100.0% | 85115 |
| 400 | 400 | 1.5 ms | 3.0 ms | 30.6 ms | 100.0% | 4683 |
| 500 | 500 | 2.1 ms | 6.7 ms | 71.1 ms | 100.0% | 13870 |
| 600 | 600 | 2.8 ms | 19.6 ms | 96.9 ms | 100.0% | 675112 |
| 800 | 800 | 0.0 ms | 0.0 ms | 0.0 ms | 1.1% | 1000000 |
| 1000 | 1000 | 0.0 ms | 0.0 ms | 0.0 ms | 0.0% | 1000000 |
| 1300 | 1300 | 0.0 ms | 0.0 ms | 0.0 ms | 14.7% | 563473 |

### Payments sent, by type (whole run, all 4 load hosts)

| Type | Sent | Share |
|---|---|---|
| xrp | 121542 | 20.7% |
| iou | 101910 | 17.3% |
| p1 | 121519 | 20.7% |
| p3 | 121493 | 20.7% |
| p6 | 121536 | 20.7% |

### Validated transaction results (sampled ledgers, whole run)

| Type and result | Count |
|---|---|
| Payment tesSUCCESS | 7964 |
