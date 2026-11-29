# Running Quaxar

Guide for node operators running the Rust implementation of the XRP Ledger server.

## Capacity Planning

| Resource | Starting point | Notes |
|----------|----------------|-------|
| CPU | 4 modern cores | More cores help builds, RPC, acquisition, and jobs. |
| RAM | 16 GiB testnet; 32 GiB public-network evaluation | Size for the chosen cache profile and workload. |
| Disk | Fast SSD/NVMe | Capacity depends primarily on history and deletion policy. |
| Network | Stable broadband with public peer ingress | Sustained catch-up and peer relay can be bandwidth intensive. |

These are planning baselines, not guarantees. Measure the actual network,
history, RPC traffic, and `[node_size]` profile before production use.

## Supported Platforms

- Linux x86_64 (Ubuntu 22.04+, Debian 12+, RHEL 9+)
- macOS arm64 (Apple Silicon)
- macOS x86_64
- Windows has a build/install script; server-service operation is not yet part
  of the qualified platform matrix.

## Building from Source

### Automated Setup (recommended)

```bash
# Download and run the interactive installer
curl -sSf https://raw.githubusercontent.com/TusharPardhe/quaxar/main/install.sh -o install.sh
chmod +x install.sh
./install.sh

# Or non-interactive (all defaults, local build)
./install.sh -y
```

The installer will:
- Assess your hardware and warn if below requirements
- Let you choose Docker or local build
- Install all dependencies
- Build and install `quaxar` to your PATH
- Generate config files with guided essential settings; set
  `QUAXAR_ADVANCED_CONFIG=1` for the additional installer prompts
- Optionally set up a systemd service

### Manual Setup

### Prerequisites

**Rust toolchain (1.90+):**
```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

**Linux (Ubuntu/Debian):**
```bash
sudo apt install build-essential pkg-config libssl-dev cmake git
```

**macOS:**
```bash
brew install openssl cmake
```

### Build & Install

```bash
git clone https://github.com/TusharPardhe/quaxar.git
cd quaxar
CC=clang CXX=clang++ cargo install --path xrpld/main --locked
```

This builds the release binary and installs it to `~/.cargo/bin/quaxar` (already in PATH).
For the dedicated system service below, install a root-owned copy:

```bash
sudo install -o root -g root -m 0755 ~/.cargo/bin/quaxar /usr/local/bin/quaxar
```

### Build Troubleshooting

**Rustc segfault during build (too many parallel jobs):**

```bash
CARGO_BUILD_JOBS=2 cargo install --path xrpld/main --locked
```

**OpenSSL build failure:**

```bash
sudo apt install libssl-dev pkg-config
```

### Build Notes

- **No C/C++ node store:** The fjall node store is pure Rust, so the build needs
  no `librocksdb-dev`, no `clang`, and no C++ toolchain for storage.
- **Low-memory machines:** Use `CARGO_BUILD_JOBS=2` to limit parallelism
- **Faster linking:** `.cargo/config.toml` contains commented examples. Install `clang` and `lld` before enabling the stanza for your target.

### Checksum-staged service deployment

For a Linux host that already has `quaxar.service`, build the exact clean
checkout with all available CPUs and incremental artifacts disabled. Run the
build as the checkout owner, not as root:

```bash
set -euo pipefail

cd /srv/quaxar/src/quaxar
test -z "$(git status --porcelain)"
jobs=$(nproc)
CARGO_BUILD_JOBS="$jobs" CARGO_INCREMENTAL=0 \
  cargo build --release --locked --jobs "$jobs" -p quaxar-main
test -x target/release/quaxar
sha256sum target/release/quaxar
```

Validate the intended configuration with the newly built binary before the
restart. Then checksum-stage that same binary, atomically replace the live
symlink, and restart only the existing unit:

For a persistent network node, set `fast_load = 1` in `[node_db]`. This makes
normal service restarts hydrate the newest complete ledger from the relational
database and NodeStore. Without `fast_load` (or an explicit `--load` startup
flag), both Quaxar and rippled intentionally start from genesis and reacquire a
network ledger. `fast_load` retains the safe first-install fallback to network
bootstrap when no complete local ledger exists.

```bash
set -euo pipefail

repo=/srv/quaxar/src/quaxar
config=/etc/quaxar/quaxar.cfg
stage_dir=/srv/quaxar/stage
live_link=/opt/quaxar/bin/quaxar
binary="$repo/target/release/quaxar"
commit=$(git -C "$repo" rev-parse --short=12 HEAD)
stage="$stage_dir/quaxar.$commit"
previous=$(readlink -f "$live_link")

test -x "$previous"
systemctl cat quaxar.service >/dev/null
unit_user=$(systemctl show -p User --value quaxar.service)
unit_group=$(systemctl show -p Group --value quaxar.service)
unit_user=${unit_user:-root}
if test -z "$unit_group"; then
  unit_group=$(id -gn "$unit_user")
fi
sudo -u "$unit_user" -g "$unit_group" -- "$binary" --conf "$config" config
sudo -u "$unit_user" -g "$unit_group" -- \
  grep -Eq '^[[:space:]]*fast_load[[:space:]]*=[[:space:]]*(1|true)[[:space:]]*$' "$config"
expected=$(sha256sum "$binary" | awk '{print $1}')
sudo install -o "$unit_user" -g "$unit_group" -m 0755 "$binary" "$stage"
actual=$(sha256sum "$stage" | awk '{print $1}')
test "$actual" = "$expected"

sudo ln -sfn "$stage" "${live_link}.new"
sudo mv -Tf "${live_link}.new" "$live_link"
sudo systemctl restart quaxar.service

pid=$(systemctl show -p MainPID --value quaxar.service)
test "$pid" -gt 0
test "$(sha256sum "$(readlink -f "$live_link")" | awk '{print $1}')" = "$expected"
echo "rollback=$previous"
```

The procedure resolves ownership from the existing unit, including upgraded
hosts that still run under a legacy account. After restart, sample
`server_info`, `fetch_info`, local closed hashes, validated/published
advancement, RSS, and the journal across several closes. Keep the prior staged
path as the rollback target; do not declare readiness from process liveness or
memory growth alone.
If post-restart validation fails, atomically repoint the symlink and restart
the same unit:

```bash
set -euo pipefail

live_link=/opt/quaxar/bin/quaxar
previous='/srv/quaxar/stage/quaxar.REPLACE_WITH_PRINTED_COMMIT'
test -x "$previous"
sudo ln -sfn "$previous" "${live_link}.rollback"
sudo mv -Tf "${live_link}.rollback" "$live_link"
sudo systemctl restart quaxar.service
```

## Configuration

Use the repository `quaxar.cfg` as the default starting point. The following is
a smaller bare-metal example; detailed parameter explanations are kept in
[CONFIGURATION.md](CONFIGURATION.md).

```ini
[server]
port_rpc_admin_local
port_peer

[port_rpc_admin_local]
port = 5005
ip = 127.0.0.1
protocol = http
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
advisory_delete = 0

[database_path]
/var/lib/quaxar/db

[ledger_history]
256

[validator_list_sites]
https://vl.ripple.com

[validator_list_keys]
ED2677ABFFD1B33AC6FBC3062B71F1E8397C1505E1C42C64D11AD1B28FF73F4734

[ips]
s1.ripple.com 51235
s2.ripple.com 51235
```

### Validator List

Configure the trusted validator-list publisher directly in `quaxar.cfg`:

```ini
[validator_list_sites]
https://vl.ripple.com

[validator_list_keys]
ED2677ABFFD1B33AC6FBC3062B71F1E8397C1505E1C42C64D11AD1B28FF73F4734
```

### Configuration Sections

| Section | Purpose |
|---------|---------|
| `[server]` | Lists port definitions to activate |
| `[port_*]` | Port binding: port number, IP, protocol (http/ws/peer) |
| `[node_db]` | Database backend (fjall), path, deletion policy |
| `[node_size]` | Memory tuning: tiny, small, medium, large, huge |
| `[validator_list_sites]` | URLs to fetch trusted validator lists |
| `[validator_list_keys]` | Public keys of validator list publishers |
| `[ips]` | Peer endpoints to connect to on startup |

See [CONFIGURATION.md](CONFIGURATION.md) for operator-facing config sections
and compatibility notes.

The root example binds HTTP/WebSocket administration to `127.0.0.1` and is safe
for the bare-metal service below. Docker Compose uses separate files under
`infra/docker/` that listen inside the container while publishing admin ports
only on host loopback. Never expose an admin listener publicly.

## Starting the Node

```bash
RUST_LOG=info ./target/release/quaxar --conf quaxar.cfg
```

Background:
```bash
RUST_LOG=info nohup ./target/release/quaxar --conf quaxar.cfg > quaxar.log 2>&1 &
```

## Systemd Service

Create a dedicated account and writable state directories when not using the
interactive installer:

```bash
sudo useradd --system --home /var/lib/quaxar --shell /usr/sbin/nologin quaxar
sudo install -d -o quaxar -g quaxar /var/lib/quaxar
sudo install -d -o root -g quaxar -m 0750 /etc/quaxar
sudo install -o root -g quaxar -m 0640 quaxar.cfg /etc/quaxar/quaxar.cfg
```

Then create `/etc/systemd/system/quaxar.service`:

```ini
[Unit]
Description=Quaxar XRP Ledger Node
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=quaxar
Group=quaxar
ExecStart=/usr/local/bin/quaxar --conf /etc/quaxar/quaxar.cfg
Restart=on-failure
RestartSec=10
LimitNOFILE=65536
LimitNICE=-15
Environment=RUST_LOG=info

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now quaxar
```

`LimitNICE=-15` lets the consensus thread raise its own priority to nice −15
without root, so heavy RPC load cannot starve it. Without it the node still
runs, but logs `thread priority not raised` at startup. For an existing unit,
add the line with `sudo systemctl edit quaxar` and restart. Docker needs
`--ulimit nice=35` (already set in the bundled compose files). Check the result
with `ps -L -o ni,comm -p "$(pgrep -x quaxar)"`: `networkops-stra` should show
`-15`.

For an older or custom-layout host, first record the unit's `User`, `Group`,
`ExecStart`, config path, database paths, and a tested rollback point. Build and
stage the new binary before the outage; then stop both old and new units before
moving data or changing ownership. Copy (do not remove) the protected legacy
config to `/etc/quaxar/quaxar.cfg`, update and validate its paths/listeners, and
transfer only the directories actually named by that config. Start Quaxar
without disabling the old unit, require sustained `full`/`proposing` operation,
advancing local-closed and validated ledgers, no recurring mode churn, and a
writable database before enabling Quaxar and disabling the old unit. On
failure, stop Quaxar, restore paths/ownership, and restart the old unit. Never
run both daemons against one node store. Deployments that still intentionally run
`quaxar.service` under an `xrpld` account must keep that ownership in deployment
commands until this explicit cutover is performed.

### ConfidentialTransfer native artifact

ConfidentialTransfer proof verification uses the official
`mpt-crypto/1.0.2` C ABI. It is a consensus dependency, not an optional RPC
accelerator. Releases must keep the amendment unsupported until exact replay
certification is complete. Once a release advertises support, package the
versioned native library beside the Quaxar binary and set an absolute path in
the service unit:

```ini
Environment=QUAXAR_MPT_CRYPTO_LIBRARY=/opt/quaxar/lib/libmpt-crypto.so.1
```

On macOS the versioned artifact is `libmpt-crypto.1.dylib`; Windows uses
`mpt-crypto.dll`. Build the shared artifact from the pinned Conan package with
`mpt-crypto/*:shared=True` and its pinned OpenSSL, secp256k1, and zlib
dependencies. Stage those runtime dependencies, preserve the major-versioned
name, ownership, and mode, and record checksums for the binary and every native
library in the deployment manifest. Do not point production at an unversioned
developer build.

At startup Quaxar resolves every required symbol and runs pinned context-hash
ABI vectors before starting application components. A supported release with a
missing library, or any explicitly configured path that is missing,
ABI-incompatible, or fails the vectors, is a fatal startup error. After
staging, verify the runtime dependency closure (`ldd` on Linux or `otool -L` on
macOS), restart the service, and confirm the journal contains no native
capability failure. Staging only the `quaxar` executable is insufficient for a
ConfidentialTransfer-capable release.

## Monitoring

### Liveness and readiness

```bash
quaxar health
# Exit code 0 = reachable (including while syncing)
# Exit code 1 = unreachable (down)
```

`health` is a liveness check, not a readiness gate. Sample these commands over
multiple ledger closes before declaring a node ready:

```bash
quaxar ledger-closed
quaxar ledger-current
quaxar server-info
quaxar fetch-info
quaxar get-counts
```

Or via RPC:

```bash
curl -s http://127.0.0.1:5005 -d '{"method":"server_info"}' | jq .result.info.server_state
```

A non-validator node normally progresses through `connected`, `syncing`, `tracking`, and `full`; it must not enter `proposing` without validator credentials.

On a fresh database, an early small local ledger sequence is only the bootstrap
chain. The process can consume substantial RAM while the shared NodeFamily
fills from partial state trees and still remain unready. Require installation
of a current network LCL and consecutive canonical validated/published
advances; neither a target RSS nor one `full` sample is a readiness test.

### System Time

Quaxar reads the host operating system's UTC clock. On hosts where NTP can be
configured, use your platform's standard time synchronisation:

```bash
timedatectl status
sudo timedatectl set-ntp true
```

**For LXC containers, Docker, or managed VPS** where host NTP cannot be
configured, quaxar supports a built-in SNTP client via the `[sntp_servers]`
configuration section (matching rippled's former `[sntp_servers]` support):

```ini
[sntp_servers]
time.windows.com
time.apple.com
time.nist.gov
pool.ntp.org
```

When configured, quaxar queries these servers in the background and applies the
computed clock offset to the node's time. This ensures correct time
synchronisation even in containerised environments where the host kernel's NTP
daemon is inaccessible.

Use your platform's standard NTP service or the `[sntp_servers]` section before
running a production node.

### Database Usage

```bash
quaxar db-stats --conf /etc/quaxar/quaxar.cfg
```

Shows the configured node-store path, fjall data file sizes, total disk
usage, and live node-store counters when the local RPC server is reachable.

For raw counters:

```bash
quaxar get-counts
```

For one-off RPC checks:

```bash
quaxar server-info
quaxar server-state
quaxar rpc ledger '{"ledger_index":"validated"}'
```

### Prometheus metrics

The `quaxar-metrics` package defines `quaxar_*` Prometheus instruments and the
runtime currently records acquisition queue/latency and operating-mode events.
Normal `quaxar` bootstrap does not initialize the package's HTTP exporter, so
the standard binary and Docker Compose files do not expose a `/metrics`
endpoint. Use `server_info`, `fetch_info`, `get_counts`, the process supervisor,
and host monitoring for packaged deployments. A custom embedding may call the
metrics package's `init_prometheus` API, but that is an application integration
surface rather than a supported `quaxar.cfg` setting.

## Log Management

Control log verbosity with the `RUST_LOG` environment variable:

```bash
# Levels: error, warn, info, debug, trace
RUST_LOG=info quaxar --conf quaxar.cfg

# Per-module control
RUST_LOG=info,consensus=debug,overlay=warn quaxar --conf quaxar.cfg
```

Change at runtime:

```bash
quaxar log-level debug
```

`quaxar log-rotate` is currently a compatibility no-op because the runtime
does not own a logfile; use the systemd/Docker supervisor's rotation policy.

## Rebuilding the NodeStore with Current Options

**IMPORTANT:** fjall saves each keyspace's options when the keyspace is
created and reuses them on every open. A change to the nodes keyspace options
(for example partitioned indexes, #135) applies only to stores created after
it. Check with `fjall-inspect` on a hard-linked snapshot: `index_region None`
means whole-table indexes.

`tools/fjall-rebuild` rewrites a stopped store into a new one with the current
options, keeping all data and pruning bookkeeping, so nothing is downloaded
again. Measured on mainnet (2026-11-06, 59.5M nodes, 4-core ARM): 191 s copy
plus 160 s compaction.

```bash
cargo build --release --manifest-path tools/fjall-rebuild/Cargo.toml
sudo systemctl stop quaxar
sudo ./tools/fjall-rebuild/target/release/fjall-rebuild \
    /srv/quaxar/rippled/db/fjall /srv/quaxar/rippled/db/fjall.new
sudo mv /srv/quaxar/rippled/db/fjall /srv/quaxar/fjall.old
sudo mv /srv/quaxar/rippled/db/fjall.new /srv/quaxar/rippled/db/fjall
sudo chown -R rippled:rippled /srv/quaxar/rippled/db/fjall
sudo systemctl start quaxar
```

The tool's nodes options must match `keyspace_options` in
`xrpld/nodestore/src/backends/fjall_backend.rs`. It creates the new store with
`compaction_base_mb` from `FJALL_REBUILD_BASE_MB` (default `2048`, the quaxar
default); set the same value in `[node_db]`. Keep the old directory until the
node has run cleanly.
Needs free disk of about twice the store size during compaction. The copy
writes each node once and no tombstones, so a plain rebuild also removes all
deleted entries.

### Dropping untracked nodes (`--reachable`)

Nodes written before the leak fix (`docs/design/2026-11-09-pruned-store-leak.md`)
are in no retained ledger and in none of the pruning bookkeeping, so the
pruned store never deletes them. `--reachable` copies only the `nodes` entries
that are:

- reachable from a ledger at or above the retained floor (`meta/pruned_to + 1`):
  the state, transaction and header roots of each such row in `ledger.db` and
  `ledger_headers.db`, plus the claimed and completed state roots in `meta`;
- named by a `counts`, `notebook` or `unclaimed` row;
- ledger header objects.

All other keyspaces are copied whole. The copy stops if the claimed state tree
is incomplete in the old store. After compaction the tool walks every root
again in the new store and fails unless it finds exactly the nodes found in
the old one.

Run it as the service user, so that SQLite creates no root-owned files beside
the databases:

```bash
sudo systemctl stop quaxar
sudo -u rippled ./tools/fjall-rebuild/target/release/fjall-rebuild --reachable \
    /srv/quaxar/rippled/db/fjall /srv/quaxar/rippled/db/fjall.new /srv/quaxar/rippled/db
sudo mv /srv/quaxar/rippled/db/fjall /srv/quaxar/fjall.old
sudo mv /srv/quaxar/rippled/db/fjall.new /srv/quaxar/rippled/db/fjall
sudo systemctl start quaxar
```

`--reachable-dry-run <store> <db-dir>` walks and counts without writing. It can
run on a hard-linked copy of the store (journals and version files copied,
`keyspaces/*/tables` linked with `cp -al`) and of the SQLite files. The walk's
node set takes about 75 bytes per node (2.2 GB at 30M nodes), plus the block
cache (`FJALL_REBUILD_CACHE_MB`, default 2048). Beside a live node on an 8 GB
host that does not fit: a dry run there with a 2.2 GB cap was killed at the
end of the claimed tree walk.

Measured on mainnet (2026-11-25, 4-core ARM, NVMe): 30.4M of 76.3M nodes kept
(11.3 GB of 37.3 GB), the store went from 28.0 GB to 6.4 GB on disk, and the
run took 22.5 minutes: 10.5 min walking, 2 min copying, 1 min compacting,
8.7 min verifying. Peak memory was 6.1 GB. The walk is bound by random reads
(about 48k nodes/s with 16 threads, `FJALL_REBUILD_THREADS`). The node was
proposing 3 minutes after the start.

## Priming the NodeStore from a Snapshot

A snapshot transfers immutable node objects from an existing node. Importing
one can reduce later network fetches, but it does not currently install
relational ledger metadata, select the snapshot ledger as the startup LCL, or
bypass normal network synchronization by itself.

**On the source node (online):**

```bash
quaxar export-snapshot --output /var/lib/quaxar/snapshots/bootstrap.xrpls
```

The node exports in a background job and remains online. The CLI displays a
spinner while it polls the admin `snapshot_status` RPC, then reports completion
or failure and the resulting file size. On an older node without
`snapshot_status`, the CLI reports that export was started and instructs the
operator to monitor snapshot logs instead. The snapshot uses LZ4-compressed
chunks with SHA-256 integrity verification; duration depends on store size and
host I/O.

**On the new node (stopped):**

```bash
quaxar load-snapshot --input /path/to/snapshot.xrpls --conf /etc/quaxar/quaxar.cfg
```

The CLI displays a spinner while it imports and verifies all chunk and final
file hashes. After it reports completion, start the node normally. Network
acquisition can reuse matching objects from the primed NodeStore while the node
establishes its current validated chain and relational metadata normally.

See [CLI.md](CLI.md) for command details and [SYNCING.md](SYNCING.md) for
alternative sync methods.

## Common Issues

| Problem | Cause | Fix |
|---------|-------|-----|
| OOM during sync | Cache/workload exceeds available memory | Select a smaller `[node_size]`, reduce competing workloads, or add RAM |
| OpenSSL build failure | Missing system OpenSSL | `sudo apt install libssl-dev pkg-config` |
| Node stuck in "connected" | No suitable current LCL has been installed | Check peers and trust data, preferred target, coordinator sessions/phase, `last_recovery_lcl_decision`, recovery latch, and current-open freshness |
| Node reports "disconnected" with peers listed | Active peer count is below `[network_quorum]` | Compare the configured threshold with repeated peer counts; retained peers may still serve acquisition while consensus is paused |
| Slow sync | Slow storage, limited bandwidth, or unstable peers | Use fast SSD storage and verify sustained network throughput and peer stability |
| Full/proposing repeatedly returns to syncing | Preferred-LCL reconciliation is not converging | Compare repeated local closed, validated, published, and coordinator phase identities; capture mode-transition logs and `last_recovery_lcl_decision` |
| Validated advances while local closed/coordinator LCL lags | Local consensus or recovery-anchor state is stale | Capture `server_info`, `ledger-closed`, `fetch-info`, session counters, and a redacted config; do not treat RAM growth as proof of correctness |
| Port already in use | Another process on same port | Check with `lsof -i :51235`, change port in config |
| No peers connecting | Firewall blocking port 51235 | Open TCP 51235 inbound |
| Linker error after enabling optional config | The selected linker is unavailable | Install the configured linker or comment out only the operator-enabled target stanza |
