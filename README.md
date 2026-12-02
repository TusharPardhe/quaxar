<h1 align="center">
  <img src="assets/quaxar-icon.webp" alt="quaxar" width="110">
  <br>
  quaxar
</h1>

<p align="center">
  <strong>An XRP Ledger server, written in Rust.</strong><br>
  Same protocol and same ledgers as rippled. Faster answers, a fraction of the memory.
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache_2.0-blue.svg" alt="License: Apache 2.0"></a>
  <a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/rust-1.90-orange.svg" alt="Rust 1.90"></a>
  <img src="https://img.shields.io/badge/status-beta-yellow.svg" alt="Beta">
  <a href="https://xrpscan.com/validator/n9K4MSvBALQDBWbfJDzrssXi1FTxxYdkpJDgjV91R7FyEBaAa6Rw"><img src="https://img.shields.io/badge/mainnet-validating-brightgreen.svg" alt="Mainnet validator"></a>
</p>

<p align="center">
  <a href="https://quaxar.xyz">Website</a> ·
  <a href="https://quaxar.xyz/benchmarks">Benchmarks</a> ·
  <a href="https://quaxar.xyz/improvements">Improvements</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#documentation">Docs</a>
</p>

---

quaxar is an independent implementation of the XRP Ledger server. It joins the
same peer network as rippled, syncs the ledger, takes part in consensus as a
validator, and serves the same HTTP and WebSocket JSON-RPC that wallets,
explorers and exchanges use. Its ledgers are byte-identical to rippled's.

## Results

Measured against rippled on mainnet and on RippleX's own benchmark layout.

| | quaxar | rippled | |
| --- | --- | --- | --- |
| Sustained payments per second | **250** | 161 | **+55%** |
| Median (p50) RPC latency, averaged over 113 request types | faster on every type | | **43% lower** |
| Memory on a mainnet validator | **5.6 GiB** | 15.3 GiB | **63% less** |
| Disk writes on a mainnet validator | **14 GB/h** | 279 GB/h | **95% less** |

How each test was run: [quaxar.xyz/benchmarks](https://quaxar.xyz/benchmarks).
What made the difference: [quaxar.xyz/improvements](https://quaxar.xyz/improvements).
The raw reports are in [docs/perf](docs/perf).

## How it fits together

```mermaid
flowchart LR
    P[Peers] <--> O[Overlay runtime]
    O --> JQ[JobQueue<br/>rippled's ranks and limits]
    JQ -->|commands| S[Consensus thread<br/>networkops-strand]
    S --> L[Ledger build and accept]
    L --> N[(fjall node store<br/>pruned continuously)]
    C[Clients] <--> R[RPC runtimes<br/>light and heavy lanes]
    R --> L
    R --> N
```

Consensus runs on one dedicated thread. RPC runs on its own runtimes, so heavy
client requests never take threads from consensus. See
[ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full thread model.

## Status

quaxar is beta, version 0.10.0.

- A quaxar validator runs on mainnet and proposes:
  `n9K4MSvBALQDBWbfJDzrssXi1FTxxYdkpJDgjV91R7FyEBaAa6Rw`. It is not on a
  published UNL.
- Ledgers are meant to be byte-identical to rippled's. Complete parity is not
  claimed, and parity testing continues.
- The one intentional difference from rippled is consensus timing: the
  heartbeat ticks on whole wall-clock seconds (#183), and the establish phase
  ticks from the local close (#185). The rules are unchanged.
- Interfaces and configuration can still change.

## Quick start

**1. Install** (macOS or Linux):

```bash
curl -sSf https://raw.githubusercontent.com/TusharPardhe/quaxar/main/install.sh -o install.sh
bash install.sh          # asks a few questions
bash install.sh -y       # or take every default
```

The installer checks the host, installs Rust and the build tools, builds
`quaxar`, writes a `quaxar.cfg`, and on Linux can install a systemd service.

**2. Start the node:**

```bash
quaxar --conf quaxar.cfg
```

**3. Check it:**

```bash
quaxar health        # exit 0 if the node answers, 1 if not
quaxar sync-status   # connected, syncing, tracking or full
quaxar server-info
```

Check these over several ledger closes. One `full` reading doesn't prove the
node keeps up.

<details>
<summary><strong>Other ways to install</strong></summary>

**From source.** The toolchain is pinned to Rust 1.90.0 in
`rust-toolchain.toml`.

```bash
sudo apt install build-essential pkg-config libssl-dev cmake git   # Debian or Ubuntu
brew install openssl cmake                                         # macOS

git clone https://github.com/TusharPardhe/quaxar.git
cd quaxar
cargo install --path xrpld/main --locked
```

**Docker.**

```bash
docker compose up -d
```

The compose file mounts [`infra/docker/quaxar.cfg`](infra/docker/quaxar.cfg),
keeps data in a named volume, and publishes RPC (5005) and WebSocket (6006) on
host loopback only and the peer port (51235) publicly. Volume names and
upgrading an old `xrpld.cfg` container are covered in
[RUNNING.md](docs/RUNNING.md#docker).

**Windows.**

```powershell
irm https://raw.githubusercontent.com/TusharPardhe/quaxar/main/install.ps1 -OutFile install.ps1
.\install.ps1
```

It installs Rust if needed and builds `quaxar.exe`. It doesn't write a config,
so start from the repository's [`quaxar.cfg`](quaxar.cfg).

</details>

<details>
<summary><strong>Consensus thread priority on Linux</strong></summary>

quaxar asks the kernel to run its consensus thread at nice −15. That needs
`LimitNICE=-15` in the systemd unit, which the installer adds, or
`--ulimit nice=35` in Docker, which the compose files set. Without it the node
still runs, logs `thread priority not raised`, and keeps that thread at nice 0.

</details>

## Everyday commands

The same `quaxar` binary is the operator CLI. Commands talk to the node over
RPC, using the port from `./quaxar.cfg` or `--conf`, or `--rpc-url` if given.

| Command | What it shows or does |
| --- | --- |
| `status` | State, peers, validated ledger and uptime |
| `health` | Whether the node answers (exit code 0 or 1) |
| `sync-status` | Where the node is in syncing |
| `peers` | Connected peers |
| `ledger [seq]` | The validated ledger, or ledger `seq` |
| `account <address>` | An account's balance and settings |
| `rpc <method> [json]` | Any RPC method |
| `fetch-info` | Ledger downloads in progress |
| `db-stats` | Node store size and counters |
| `doctor` | Checks the config, ports, disk and connectivity |
| `validator-keys <action>` | Validator key tools |
| `export-snapshot`, `load-snapshot` | Copy a node store to another node |
| `cli` | An interactive shell with search |
| `stop` | Graceful shutdown |

Every command is in [CLI.md](docs/CLI.md).

```bash
quaxar rpc account_info '{"account":"rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh","ledger_index":"validated"}'
```

## Configuration

quaxar reads a rippled-style config file. The repository's
[`quaxar.cfg`](quaxar.cfg) is a complete mainnet example. The settings most
people change:

| Section | What it does |
| --- | --- |
| `[node_size]` | The main tuning knob: `tiny`, `small`, `medium`, `large` or `huge`. It sizes caches and some worker pools. Unset, it is picked from the host's RAM and cores, as in rippled. |
| `[node_db]` | The node store. `type = fjall` is the only one. `online_delete = 512` keeps the last 512 validated ledgers and deletes older data continuously. `0` keeps everything. |
| `[ledger_history]` | How many validated ledgers to fetch and keep. `full` needs `online_delete = 0` and much more disk. |
| `[validation_seed]` | Turns the node into a validator. See [VALIDATORS.md](docs/VALIDATORS.md). |

A non-zero `online_delete` must be at least 256 and at least
`[ledger_history]`. There is no Prometheus `/metrics` endpoint. Every section
is in [CONFIGURATION.md](docs/CONFIGURATION.md).

## Documentation

**Run a node**

| | |
| --- | --- |
| [RUNNING.md](docs/RUNNING.md) | Install, service setup, upgrades and troubleshooting |
| [CONFIGURATION.md](docs/CONFIGURATION.md) | Every config section |
| [CLI.md](docs/CLI.md) | Every command |
| [RPC.md](docs/RPC.md) | RPC methods and examples |
| [VALIDATORS.md](docs/VALIDATORS.md) | Running a validator |
| [SYNCING.md](docs/SYNCING.md) | Server states and how syncing works |

**Understand the code**

| | |
| --- | --- |
| [ARCHITECTURE.md](docs/ARCHITECTURE.md) | Crates, threads and runtime design |
| [ACQUISITION.md](docs/ACQUISITION.md) | How ledgers are fetched from peers |
| [docs/design](docs/design) | Design notes, such as the pruned node store |
| [docs/incidents](docs/incidents) | What went wrong, and how it was fixed |

**Measurements**

| | |
| --- | --- |
| [Mainnet RPC and resources](docs/perf/2026-11-quaxar-vs-rippled.md) | quaxar against xrpld 3.4.1, both as mainnet validators |
| [Payment throughput](docs/perf/2026-11-28-throughput-vs-rippled.md) | RippleX's benchmark layout on AWS |
| [Container RPC benchmark](docs/perf/BENCHMARKS.md) | quaxar against xrpld 3.4.0, 8 methods |
| [RPC changes, line by line](docs/perf/IMPROVEMENTS.md) | Each change compared with rippled's source |

The source keeps rippled's `xrpld/` directory layout, so files are easy to
compare with upstream. The binary, service and config files use the `quaxar`
name.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) to build, test and send a change.
Commits follow Conventional Commits. Report security problems as described in
[SECURITY.md](SECURITY.md).

## License

[Apache License 2.0](LICENSE)
