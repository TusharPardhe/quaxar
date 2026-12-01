<h1 align="center">
  <img src="assets/quaxar-icon.webp" alt="quaxar" width="120">
  <br>
  quaxar
</h1>

<p align="center">
  <strong>An XRP Ledger server written in Rust</strong>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue.svg" alt="License: Apache 2.0"></a>
  <a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/rust-1.90-orange.svg" alt="Rust 1.90"></a>
  <img src="https://img.shields.io/badge/status-beta-yellow.svg" alt="Beta">
</p>

<p align="center">
  <a href="#status">Status</a> ·
  <a href="#install">Install</a> ·
  <a href="#run">Run</a> ·
  <a href="#operator-cli">Operator CLI</a> ·
  <a href="#configuration">Configuration</a> ·
  <a href="#documentation">Documentation</a>
</p>

quaxar is an XRP Ledger server written in Rust. It follows `rippled`, the
reference server, and speaks the same peer protocol, ledger format and JSON
RPC. It syncs ledgers from peers, takes part in consensus as a validator, and
serves HTTP and WebSocket RPC. It ships with an operator CLI.

## Status

quaxar is beta software, version 0.10.0.

- A quaxar mainnet validator is running and proposing, public key
  `n9K4MSvBALQDBWbfJDzrssXi1FTxxYdkpJDgjV91R7FyEBaAa6Rw`. It is not on a
  published UNL.
- quaxar aims for byte-identical ledgers with rippled. Complete parity is not
  claimed; parity testing continues.
- The only intentional behaviour differences from rippled are two consensus
  timing changes: the heartbeat runs on whole wall-clock seconds (#183), and the
  establish phase ticks one interval after the local close (#185).
- Interfaces and configuration may still change.

## Results

- 250 payments per second sustained on RippleX's own benchmark layout, against
  rippled's published 161.22 ([report](docs/perf/2026-11-28-throughput-vs-rippled.md)).
- On mainnet, 1.77x lower median RPC latency than rippled 3.4.1 over 113 request
  types ([report](docs/perf/2026-11-quaxar-vs-rippled.md)).
- The mainnet validator uses 5.6 GiB of memory after 38.5 hours of uptime
  (30 November 2026), against 15.3 GiB for rippled 3.4.1 in the same report:
  2.7x less.

The tests are explained at [quaxar.xyz/benchmarks](https://quaxar.xyz/benchmarks), and each change behind them at [quaxar.xyz/improvements](https://quaxar.xyz/improvements).

## Install

### Installer (macOS and Linux)

```bash
curl -sSf https://raw.githubusercontent.com/TusharPardhe/quaxar/main/install.sh -o install.sh
bash install.sh        # interactive
bash install.sh -y     # unattended, with defaults
```

`install.sh` checks the host, installs build dependencies and Rust, builds
`quaxar` with `cargo install`, and writes a `quaxar.cfg`. On Linux with systemd
it can also install a `quaxar.service` unit.

### Installer (Windows)

```powershell
irm https://raw.githubusercontent.com/TusharPardhe/quaxar/main/install.ps1 -OutFile install.ps1
.\install.ps1
```

`install.ps1` installs Rust if needed, checks for the Visual Studio Build Tools,
and builds `quaxar.exe` from source. It does not write a config; start from the
repository's [`quaxar.cfg`](quaxar.cfg).

### From source

The toolchain is pinned to Rust 1.90.0 in `rust-toolchain.toml`. Install the
native build tools first:

```bash
sudo apt install build-essential pkg-config libssl-dev cmake git   # Debian/Ubuntu
brew install openssl cmake                                         # macOS
```

Then build and install the `quaxar` binary:

```bash
git clone https://github.com/TusharPardhe/quaxar.git
cd quaxar
cargo install --path xrpld/main --locked
```

### Docker

```bash
docker compose up -d
```

The compose file mounts [`infra/docker/quaxar.cfg`](infra/docker/quaxar.cfg) at
`/etc/quaxar/quaxar.cfg` and stores data in `/var/lib/quaxar`. Ports 5005 (RPC)
and 6006 (WebSocket) are published on host loopback only; 51235 (peer) is
public. The entrypoint fixes ownership of an old root-owned data volume once,
then runs as the `quaxar` user. Admin access is unrestricted inside the compose
network, so do not attach untrusted containers to it.

Two environment variables select the config and the data volume:

| Variable | Default | Use |
| --- | --- | --- |
| `QUAXAR_CONFIG_FILE` | `./infra/docker/quaxar.cfg` | Your own config file. |
| `QUAXAR_DATA_VOLUME` | `quaxar_xrpld-data` | Physical volume name. The default keeps the volume name from before the rename, so an upgrade does not start on an empty database. Use `quaxar-data` only for a fresh install. |

Upgrading from an old `xrpld.cfg` container: do not mount the old file as is.
Copy `infra/docker/quaxar.cfg`, merge your settings into it, change
`/var/lib/xrpld` to `/var/lib/quaxar`, drop `debug_logfile` (the container logs to
stdout), and either move `[validators_file]` keys into `[validators]` or mount
that file at an absolute path. Check the old volume name with `docker volume ls`
and set `QUAXAR_DATA_VOLUME` if it differs. Validate the merged config and keep
the original for rollback.

## Run

Start the node with an explicit config file. Running `quaxar` with no arguments
prints help.

```bash
quaxar --conf quaxar.cfg
```

Check it:

```bash
quaxar health          # exits 0 if server_info answers, 1 if not
quaxar sync-status
quaxar server-info
quaxar fetch-info
```

Sample these over several ledger closes. One `full` or `proposing` reading does
not prove the node stays in sync.

Call any RPC method, passing parameters as one JSON object:

```bash
quaxar rpc account_info '{"account":"rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh","ledger_index":"validated"}'
```

On Linux, quaxar raises the consensus thread to nice -15. That needs
`LimitNICE=-15` in the systemd unit (the installer adds it) or
`--ulimit nice=35` in Docker (the compose files set it). Without it quaxar logs
`thread priority not raised` and runs that thread at nice 0. See
[RUNNING.md](docs/RUNNING.md).

## Operator CLI

CLI commands talk to the node over RPC. They read the RPC port from
`./quaxar.cfg` or the `--conf` file, and fall back to `http://127.0.0.1:5005`;
`--rpc-url` overrides both. `quaxar cli` opens an interactive shell with search
and command suggestions.

| Command | Purpose |
| --- | --- |
| `status` | Server state, peers, validated ledger and uptime. |
| `health` | Reachability check; exit code 0 or 1. |
| `sync-status` | Whether the node is connected, syncing, tracking or full. |
| `peers` | Connected peers with latency and protocol details. |
| `fee` | Current transaction fee. |
| `ledger [seq]` | The validated ledger, or ledger `seq`. |
| `account <address>` | Account balance and account root. |
| `rpc <method> [params]` | Any RPC method with JSON parameters (`--raw` for compact output). |
| `ping` | Ping the RPC server. |
| `server-info`, `server-state` | Raw `server_info` / `server_state`. |
| `server-definitions` | Protocol definitions from the node. |
| `ledger-closed`, `ledger-current`, `ledger-header` | Latest closed ledger, open ledger index, validated ledger header. |
| `fetch-info` | Acquisition phase, per-hash sessions and recovery counters. |
| `get-counts` | Cache, ledger and node store counters. |
| `db-stats` | Node store size and database counters. |
| `can-delete [value]` | Get or set the advisory online-delete ledger. |
| `config` | Validate the config file without starting the node. |
| `doctor` | Check config, ports, disk and connectivity. |
| `connect <ip:port>` | Ask the node to connect to a peer. |
| `log-level [level]` | Set the log level. Reading the current level returns an empty list for now. |
| `log-rotate` | Accepted for compatibility; does not rotate a file yet. |
| `random` | Random bytes from the node. |
| `validator-info`, `validator-list-sites`, `unl-list`, `validators` | Validator identity, list sites, UNL and trusted validators. |
| `consensus-info` | Raw consensus state. |
| `tx-reduce-relay` | Transaction relay reduction state. |
| `amendments` | Amendment status and votes. |
| `validator-keys <action>` | Generate, show, sign with and revoke validator keys; create tokens; set and attest a domain. |
| `export-snapshot -o <file>` | Export the node store while the node runs. |
| `load-snapshot -i <file>` | Verify and import a snapshot (node offline). |
| `sign-snapshot`, `snapshot-keygen` | Sign snapshots and create the signing key. |
| `benchmark` | Run crypto and serialization benchmarks. |
| `cli` | Interactive shell. |
| `stop` | Graceful shutdown. |
| `version` | Version, git commit and build info. |

See [CLI.md](docs/CLI.md) for the full reference.

## Configuration

A minimal config:

```ini
[server]
port_rpc_admin_local
port_peer

[port_rpc_admin_local]
port = 5005
ip = 127.0.0.1
protocol = http,ws
admin = 127.0.0.1

[port_peer]
port = 51235
ip = 0.0.0.0
protocol = peer

[node_size]
medium

[node_db]
type = fjall
path = /var/lib/quaxar/db/fjall
online_delete = 512

[ledger_history]
256

[validator_list_sites]
https://vl.ripple.com

[validator_list_keys]
ED2677ABFFD1B33AC6FBC3062B71F1E8397C1505E1C42C64D11AD1B28FF73F4734
```

- `[node_size]` (`tiny`, `small`, `medium`, `large`, `huge`; default `medium`)
  is the main tuning setting. It sizes caches and some worker pools.
- `[node_db] type = fjall` is the only supported node store. It is pure Rust and
  prunes continuously, keeping the last `online_delete` validated ledgers.
  `online_delete` defaults to 0 (keep everything); a non-zero value must be at
  least 256 and at least `[ledger_history]`.
- `[ledger_history] full` needs `online_delete = 0` and much more disk.
- quaxar does not start a Prometheus exporter, so there is no `/metrics`
  endpoint.

The repository's [`quaxar.cfg`](quaxar.cfg) is a complete mainnet example. See
[CONFIGURATION.md](docs/CONFIGURATION.md) for every key.

## Documentation

| Document | Contents |
| --- | --- |
| [RUNNING.md](docs/RUNNING.md) | Installation, service setup, operations and troubleshooting. |
| [CONFIGURATION.md](docs/CONFIGURATION.md) | Configuration reference. |
| [CLI.md](docs/CLI.md) | Command line reference. |
| [RPC.md](docs/RPC.md) | Supported RPC methods and examples. |
| [VALIDATORS.md](docs/VALIDATORS.md) | Running a validator. |
| [SYNCING.md](docs/SYNCING.md) | Server states, sync and how to check it. |
| [ARCHITECTURE.md](docs/ARCHITECTURE.md) | Crates, threads and runtime design. |
| [ACQUISITION.md](docs/ACQUISITION.md) | How ledgers are fetched from peers. |
| [perf/2026-11-28-throughput-vs-rippled.md](docs/perf/2026-11-28-throughput-vs-rippled.md) | Payment throughput on RippleX's benchmark layout. |
| [perf/2026-11-quaxar-vs-rippled.md](docs/perf/2026-11-quaxar-vs-rippled.md) | RPC latency and resource use on mainnet. |
| [perf/BENCHMARKS.md](docs/perf/BENCHMARKS.md) | RPC and WebSocket benchmark method and reproduction. |
| [perf/IMPROVEMENTS.md](docs/perf/IMPROVEMENTS.md) | Each RPC performance change, compared with the rippled source. |

The source keeps rippled's `xrpld/` directory layout so files are easy to compare
with upstream. Packages, binaries, services and config use the `quaxar` name.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Commits follow Conventional Commits.
Report security issues as described in [SECURITY.md](SECURITY.md).

## License

[Apache License 2.0](LICENSE)
