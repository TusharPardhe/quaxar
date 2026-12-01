# Running quaxar

How to install, run, monitor and maintain a quaxar node.

## Capacity

The installer checks the host against these figures and warns below the
minimum.

| Resource | Minimum | Recommended |
|----------|---------|-------------|
| CPU | 4 cores | 8+ cores |
| RAM | 16 GB | 32 GB |
| Disk | 500 GB free | 1 TB NVMe |
| Network | Stable broadband with inbound TCP 51235 | |

Disk use depends mostly on `[ledger_history]` and `online_delete`. Measure
your own network, RPC load and `[node_size]` before relying on a host.

## Platforms

Release binaries are built for Linux x86_64 and aarch64 and for macOS x86_64
and arm64 (Apple Silicon). Windows has a build-and-install script
(`install.ps1`) but is not tested as a server platform. Per-thread priority
(see [Systemd service](#systemd-service)) works on Linux only.

## Installing

### Installer

```bash
curl -sSf https://raw.githubusercontent.com/TusharPardhe/quaxar/main/install.sh -o install.sh
bash install.sh       # interactive
bash install.sh -y    # all defaults
```

The installer checks the hardware, lets you choose a local build or Docker,
installs dependencies, builds `quaxar` with `cargo install`, writes a config,
and can install a systemd service. It asks only the essential questions; set
`QUAXAR_ADVANCED_CONFIG=1` for the rest. It writes `/etc/quaxar/quaxar.cfg`
when it can use `sudo`, and `~/.config/quaxar/quaxar.cfg` otherwise.

### Manual build

Install Rust 1.90 or newer:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Then the system packages:

```bash
sudo apt install build-essential pkg-config libssl-dev cmake git   # Ubuntu/Debian
brew install openssl cmake                                         # macOS
```

Build and install:

```bash
git clone https://github.com/TusharPardhe/quaxar.git
cd quaxar
cargo install --path xrpld/main --locked
```

This installs `~/.cargo/bin/quaxar`. For the dedicated service account below,
install a root-owned copy:

```bash
sudo install -o root -g root -m 0755 ~/.cargo/bin/quaxar /usr/local/bin/quaxar
```

Build notes:

- The fjall node store is pure Rust, so storage needs no RocksDB or C++
  toolchain.
- If `rustc` crashes or the machine runs out of memory during the build, limit
  parallel jobs: `CARGO_BUILD_JOBS=2 cargo install --path xrpld/main --locked`.
  The installer does this on hosts with 16 GB of RAM or less.
- An OpenSSL build failure usually means `libssl-dev` and `pkg-config` are
  missing.
- `.cargo/config.toml` has commented `clang` + `lld` linker settings for faster
  links. Install both before enabling them.

## Configuration

Start from the repository `quaxar.cfg`. It binds RPC (5005) and WebSocket
(6006) administration to `127.0.0.1` and peers to `0.0.0.0:51235`, and uses
the fjall store at `/var/lib/quaxar/db/fjall` with `online_delete = 512`. On a
persistent node also set `fast_load = 1` in `[node_db]` so restarts load the
local ledger instead of starting from genesis.

[CONFIGURATION.md](CONFIGURATION.md) describes every section. Docker uses the
separate files in `infra/docker/`. Never expose an admin port publicly.

## Starting the node

```bash
RUST_LOG=info quaxar --conf quaxar.cfg
```

For anything long-running, use systemd or Docker.

## Systemd service

Without the installer, create a service account and directories:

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

The installer writes the same unit, but runs it as the user who ran the
installer and points `ExecStart` at that user's `quaxar` binary.

`LimitNICE=-15` lets the consensus thread raise itself to nice −15 without
root, so it keeps getting CPU time when RPC load spikes. The pruned-store and
graph-dropper threads lower themselves to nice +10, which needs no permission.
Without the limit the node still runs, but logs `thread priority not raised`
and keeps the consensus thread at nice 0. To add it to an existing unit, run
`sudo systemctl edit quaxar`, add `LimitNICE=-15` under `[Service]`, and
restart. Docker needs `--ulimit nice=35` instead (the bundled compose files
set it). To check, run `ps -L -o ni,comm -p "$(pgrep -x quaxar)"`: the
`networkops-stra` thread should show `-15`.

## Docker

```bash
docker compose up -d
```

`docker-compose.yml` builds the image from the `Dockerfile` and:

- mounts `infra/docker/quaxar.cfg` (or `$QUAXAR_CONFIG_FILE`) read-only at
  `/etc/quaxar/quaxar.cfg`;
- publishes admin RPC 5005 and WebSocket 6006 on host loopback only, and the
  peer port 51235 on all interfaces;
- sets `ulimits: nice: 35` and a 16 GB memory limit;
- stores data in a named volume at `/var/lib/quaxar`.

The entrypoint fixes ownership of an existing root-owned data volume once,
then runs quaxar as the `quaxar` user. `docker-compose-testnet.yml` is the
testnet equivalent; it mounts `infra/docker/quaxar-testnet.cfg` (or
`$QUAXAR_TESTNET_CONFIG_FILE`). Admin access is unrestricted inside the
compose network, so don't attach untrusted containers to it.

Two environment variables pick the config file and the data volume:

| Variable | Default | Use |
| --- | --- | --- |
| `QUAXAR_CONFIG_FILE` | `./infra/docker/quaxar.cfg` | Your own config file. |
| `QUAXAR_DATA_VOLUME` | `quaxar_xrpld-data` | The volume name. The default keeps the name from before the rename, so an upgrade doesn't start on an empty database. Use `quaxar-data` only for a fresh install. |

### Upgrading an old `xrpld.cfg` container

Don't mount the old file as it is. Copy `infra/docker/quaxar.cfg` and merge
your settings into it. Change `/var/lib/xrpld` to `/var/lib/quaxar`, and drop
`debug_logfile`, because the container logs to stdout. Either move the
`[validators_file]` keys into `[validators]` or mount that file at an absolute
path. Check the old volume name with `docker volume ls`, and set
`QUAXAR_DATA_VOLUME` if it differs. Validate the merged config and keep the
original for rollback.

## Upgrading

### Checksum-staged deployment

This procedure fits a Linux host that already runs `quaxar.service` from a
symlink (`/opt/quaxar/bin/quaxar` here). Change the paths to match your
layout.

Build a clean checkout as its owner, not as root:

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

Then validate the config with the new binary as the unit's account, stage the
binary under its commit, swap the symlink atomically, and restart:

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

The script reads the account from the unit, so it also works on hosts that
still run under an older account. It refuses to continue unless the config
sets `fast_load`, so the restart does not start from genesis.

After the restart, sample `server_info`, `fetch_info`, local closed hashes,
validated ledger progress, RSS and the journal over several ledger closes. A
running process or growing memory does not show the node is healthy. If the
checks fail, point the symlink back at the printed rollback path:

```bash
set -euo pipefail

live_link=/opt/quaxar/bin/quaxar
previous='/srv/quaxar/stage/quaxar.REPLACE_WITH_PRINTED_COMMIT'
test -x "$previous"
sudo ln -sfn "$previous" "${live_link}.rollback"
sudo mv -Tf "${live_link}.rollback" "$live_link"
sudo systemctl restart quaxar.service
```

### Moving from an older layout

Before you start, record the old unit's `User`, `Group`, `ExecStart`, config
path, database paths and a tested rollback point. Build and stage the new
binary before the outage. Then:

1. Stop the old unit. Never run two daemons against one node store.
2. Copy (do not move) the old config to `/etc/quaxar/quaxar.cfg`, update its
   paths and listeners, and validate it.
3. Move only the directories that config names, and fix their ownership.
4. Start quaxar, leaving the old unit installed.
5. Enable quaxar and disable the old unit only after the node stays `full` or
   `proposing`, the closed and validated ledgers advance, modes stop changing,
   and the database is writable.

On failure, stop quaxar, restore the paths and ownership, and start the old
unit. A host that deliberately keeps running `quaxar.service` under an `xrpld`
account must keep that ownership in deployment commands until it is migrated.

## ConfidentialTransfer native library

ConfidentialTransfer proofs need the official `mpt-crypto/1.0.2` C library.
The amendment is not supported in this release, so a normal deployment needs
no library.

If `QUAXAR_MPT_CRYPTO_LIBRARY` is set, startup loads that library, resolves
every required symbol and runs pinned ABI test vectors. A missing,
incompatible or failing library is then a fatal startup error. The same check
will be mandatory in a release that supports the amendment. To deploy it:

- build the shared library from the pinned Conan package
  (`mpt-crypto/*:shared=True`, with its pinned OpenSSL, secp256k1 and zlib);
- install the versioned file next to the binary (`libmpt-crypto.so.1` on
  Linux, `libmpt-crypto.1.dylib` on macOS, `mpt-crypto.dll` on Windows) with
  its runtime dependencies, and record checksums for all of them;
- set an absolute path in the unit:

  ```ini
  Environment=QUAXAR_MPT_CRYPTO_LIBRARY=/opt/quaxar/lib/libmpt-crypto.so.1
  ```

- check the dependencies with `ldd` (Linux) or `otool -L` (macOS), restart,
  and confirm the journal shows no native library error.

Do not use an unversioned developer build in production.

## Monitoring

### Health and readiness

```bash
quaxar health   # exit 0: reachable (including while syncing); exit 1: down
```

`health` checks reachability only. Before calling a node ready, sample these
over several ledger closes:

```bash
quaxar ledger-closed
quaxar ledger-current
quaxar server-info
quaxar fetch-info
quaxar get-counts
```

Or over RPC:

```bash
curl -s http://127.0.0.1:5005 -d '{"method":"server_info"}' | jq .result.info.server_state
```

A non-validator moves through `connected`, `syncing`, `tracking` and `full`.
It never reaches `proposing`, which needs validator keys.

On a fresh database the first small local ledger sequence is only the
bootstrap chain. The node can use a lot of RAM while it fills its cache from
partial state trees and still not be ready. It is ready once it has installed
a current network ledger and its validated ledger keeps advancing with the
network. Neither a memory figure nor one `full` sample shows that.

### System time

quaxar uses the host's UTC clock. Where you can, run the platform's NTP
service:

```bash
timedatectl status
sudo timedatectl set-ntp true
```

Where you cannot (LXC, Docker, managed VPS), list servers in `[sntp_servers]`
and quaxar applies the measured offset itself, as rippled once did:

```ini
[sntp_servers]
time.windows.com
time.apple.com
time.nist.gov
pool.ntp.org
```

Use one of the two before running a production node.

### Disk and counters

```bash
quaxar db-stats --conf /etc/quaxar/quaxar.cfg
quaxar get-counts
```

`db-stats` shows the node-store path, fjall file sizes, total disk use and,
when RPC is reachable, live node-store counters. `get-counts` prints the raw
counters, including the fjall sizing values described in
[CONFIGURATION.md](CONFIGURATION.md#sizing-compaction_base_mb).

### Prometheus

There is no `/metrics` endpoint. The `quaxar-metrics` crate defines `quaxar_*`
instruments and records some acquisition and mode events, but the `quaxar`
binary never starts its exporter. Monitor with `server_info`, `fetch_info`,
`get_counts`, the supervisor and host metrics.

## Logs

`RUST_LOG` sets the level and per-module filters:

```bash
RUST_LOG=info quaxar --conf quaxar.cfg
RUST_LOG=info,consensus=debug,overlay=warn quaxar --conf quaxar.cfg
```

Change the level at runtime with `quaxar log-level debug`.

By default the node logs to stdout for systemd or Docker to collect. With
`[debug_logfile]` it writes its own file and rotates it at 256 MB, keeping 8
old files (see [CONFIGURATION.md](CONFIGURATION.md#debug_logfile)).
`quaxar log-rotate` does nothing.

## Rebuilding the NodeStore with current options

A change to the node keyspace options, such as partitioned indexes (#135) or
`compaction_base_mb`, applies only to stores created after it. fjall saves
each keyspace's options when the keyspace is created and reuses them on every
open.

`tools/fjall-rebuild` copies a stopped store into a new one with the current
options. It keeps all data and pruning bookkeeping, so nothing is downloaded
again, and it drops all deleted entries because it copies each live node once.
It sets the new store's `compaction_base_mb` from `FJALL_REBUILD_BASE_MB`
(default `2048`, the quaxar default); set the same value in `[node_db]`. The
tool's node keyspace options must match `keyspace_options` in
`xrpld/nodestore/src/backends/fjall_backend.rs`. You need free disk of about
twice the store size during compaction.

The examples use the default paths (`/var/lib/quaxar/db/fjall` for the store,
`/var/lib/quaxar/db` for the SQLite files) and the `quaxar` service account.
Run the tool as the service account so it creates no root-owned files.

```bash
cargo build --release --manifest-path tools/fjall-rebuild/Cargo.toml
sudo systemctl stop quaxar
sudo -u quaxar ./tools/fjall-rebuild/target/release/fjall-rebuild \
    /var/lib/quaxar/db/fjall /var/lib/quaxar/db/fjall.new
sudo mv /var/lib/quaxar/db/fjall /var/lib/quaxar/fjall.old
sudo mv /var/lib/quaxar/db/fjall.new /var/lib/quaxar/db/fjall
sudo systemctl start quaxar
```

Keep the old directory until the node has run cleanly. On mainnet
(2026-11-06, 59.5M nodes, 4-core ARM) the copy took 191 s and compaction
160 s.

### Dropping untracked nodes (`--reachable`)

Nodes written before the leak fix
([design note](design/2026-11-09-pruned-store-leak.md)) belong to no retained
ledger and to none of the pruning bookkeeping, so the pruned store never
deletes them. `--reachable` copies only the `nodes` entries that are:

- reachable from a ledger at or above the retained floor
  (`meta/pruned_to + 1`): the state, transaction and header roots of each such
  row in `ledger.db` and `ledger_headers.db`, plus the claimed and completed
  state roots in `meta`;
- named by a `counts`, `notebook` or `unclaimed` row;
- ledger header objects.

All other keyspaces are copied whole. The copy stops if the claimed state tree
is incomplete in the old store. After compaction the tool walks every root
again in the new store and fails unless it finds exactly the nodes it found in
the old one.

```bash
sudo systemctl stop quaxar
sudo -u quaxar ./tools/fjall-rebuild/target/release/fjall-rebuild --reachable \
    /var/lib/quaxar/db/fjall /var/lib/quaxar/db/fjall.new /var/lib/quaxar/db
sudo mv /var/lib/quaxar/db/fjall /var/lib/quaxar/fjall.old
sudo mv /var/lib/quaxar/db/fjall.new /var/lib/quaxar/db/fjall
sudo systemctl start quaxar
```

`--reachable-dry-run <store> <db-dir>` walks and counts without writing. It
can run on a hard-linked copy of the store (copy the journals and version
files, link `keyspaces/*/tables` with `cp -al`) and of the SQLite files. The
walk needs about 75 bytes per node (2.2 GB at 30M nodes) plus the block cache
(`FJALL_REBUILD_CACHE_MB`, default 2048). That does not fit next to a live node
on an 8 GB host: a dry run there with a 2.2 GB cache was killed at the end of
the claimed-tree walk.

On mainnet (2026-11-25, 4-core ARM, NVMe) it kept 30.4M of 76.3M nodes
(11.3 GB of 37.3 GB), and the store shrank from 28.0 GB to 6.4 GB on disk. The
run took 22.5 minutes: 10.5 walking, 2 copying, 1 compacting and 8.7
verifying, with 6.1 GB peak memory. The walk is limited by random reads, about
48k nodes/s with 16 threads (`FJALL_REBUILD_THREADS`). The node was proposing
3 minutes after it started.

## Priming the NodeStore from a snapshot

A snapshot copies node objects from an existing node. Loading one reduces
later network fetches, but the node still syncs normally: the snapshot does
not install relational ledger data or become the startup ledger.

On the source node, while it runs:

```bash
quaxar export-snapshot --output /var/lib/quaxar/snapshots/bootstrap.xrpls
```

On the new node, while it is stopped:

```bash
quaxar load-snapshot --input /path/to/snapshot.xrpls --conf /etc/quaxar/quaxar.cfg
```

The snapshot is made of LZ4-compressed chunks, each with a SHA-256 hash that
the loader verifies. Start the node normally afterwards. See
[CLI.md](CLI.md#snapshots) for the flags and signed snapshots, and
[SYNCING.md](SYNCING.md) for other ways to sync.

## Common issues

| Problem | Cause | Fix |
|---------|-------|-----|
| `thread priority not raised` in the log | No `LimitNICE` (systemd) or `nice` ulimit (Docker) | Add `LimitNICE=-15` or `--ulimit nice=35` and restart |
| OOM during sync | Cache and workload exceed memory | Use a smaller `[node_size]`, cut other workloads, or add RAM |
| Stuck in `connected` | No current network ledger installed yet | Check peers, validator lists, `fetch-info` sessions and phase, and `last_recovery_lcl_decision` |
| `disconnected` with peers listed | Peer count below `[network_quorum]` | Compare the threshold with repeated peer counts |
| Slow sync | Slow disk, limited bandwidth or unstable peers | Use SSD/NVMe and check sustained throughput and peer stability |
| `full`/`proposing` keeps dropping to `syncing` | Preferred-ledger choice not converging | Sample local closed, validated and `fetch-info` phase repeatedly; capture mode-change logs and `last_recovery_lcl_decision` |
| Validated advances but local closed lags | Stale local consensus or recovery state | Capture `server_info`, `ledger-closed`, `fetch-info`, session counters and a redacted config |
| Missed ledgers about every 30 minutes, `fjall_base_undersized = 1` | `compaction_base_mb` too small for a pruned store | Rebuild the store with `fjall_recommended_base_mb` (see [CONFIGURATION.md](CONFIGURATION.md#sizing-compaction_base_mb)) |
| Port already in use | Another process on the port | `lsof -i :51235`, then change the port |
| No inbound peers | Firewall blocks 51235 | Open TCP 51235 inbound |
| Linker error after editing `.cargo/config.toml` | Configured linker missing | Install `clang` and `lld`, or comment the stanza out again |
