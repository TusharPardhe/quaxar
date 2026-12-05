# Configuration reference

quaxar reads a rippled-style config file. Start from the repository
`quaxar.cfg` and use this page for what each section does.

## Loading a config

```bash
quaxar --conf /etc/quaxar/quaxar.cfg
quaxar --conf /etc/quaxar/quaxar.cfg config   # validate without starting
```

Without `--conf` the server reads `./quaxar.cfg`. It never loads an old
`xrpld.cfg` on its own; if you migrate one, check the paths and validator
credentials in the new `/etc/quaxar/quaxar.cfg` before starting.

The root `quaxar.cfg` binds administration to `127.0.0.1` and is the
bare-metal example. Docker Compose mounts `infra/docker/quaxar.cfg` at
`/etc/quaxar/quaxar.cfg` instead. That file listens on all container
interfaces and allows admin requests from the Compose network, because Docker's
port forwarding does not arrive from container loopback. Compose publishes the
admin ports only on host loopback. Keep that network private and do not
publish the admin ports on any other host address.

Sections that take a single value fail startup if they contain more than one.
This applies to `[node_size]`, `[ledger_history]`, `[fetch_depth]`,
`[network_id]`, `[peers_max]`, `[network_quorum]`, `[workers]`,
`[debug_logfile]` and the other single-value sections below.

## Ports

### `[server]`

Lists the `[port_*]` sections to open, one per line. Keys set in `[server]`
are defaults for every listed port.

```ini
[server]
port_rpc_admin_local
port_ws_admin_local
port_peer
```

### `[port_*]`

| Key | Meaning |
|-----|---------|
| `port` | TCP port. |
| `ip` | Bind address, for example `127.0.0.1` or `0.0.0.0`. |
| `protocol` | Comma-separated: `http`, `https`, `ws`, `wss`, `peer`. |
| `admin` | Addresses or CIDR ranges (IPv4 or IPv6) that get the admin role, usually `127.0.0.1`. |
| `secure_gateway` | Addresses or CIDR ranges of trusted proxies whose forwarded client details are used. |
| `user`, `password` | Optional basic-auth credentials for ordinary requests. |
| `admin_user`, `admin_password` | Optional basic-auth credentials for admin requests. |
| `ssl_key`, `ssl_cert`, `ssl_chain`, `ssl_ciphers` | TLS key, certificate, chain and ciphers. |
| `limit` | Connection limit, `0` (the default) for none. As in rippled, a new connection is closed when the port's open HTTP sessions, counting it, reach the limit, so `limit = 3` admits two at a time. A connection stops counting once it upgrades to WebSocket or is handed to the overlay as a peer. An HTTP or WebSocket port reserves at least 256 file descriptors; a peer port reserves twice its limit. |
| `send_queue_limit` | Per-client WebSocket send queue, `1`–`65535`, default `100`. A client that falls this far behind is disconnected, as in rippled. Read from the `[port_*]` section only. |

## Resources

### `[node_size]`

The main tuning setting. Accepts `tiny`, `small`, `medium`, `large` or `huge`
in any case, or `0`–`4` (larger numbers mean `huge`), as in rippled; any other
value fails startup. Without the section, the size is picked from the host as
rippled picks it: the first size whose RAM floor (6, 8, 12 or 24 GiB) the host
is under, else `huge`, capped at hardware threads / 2. A standalone node is
`tiny`. `server_info` (admin) reports the size in use as `node_size`.

| Size | Tree-node cache entries | Cache age | Sweep | Adjacent history fetch | Use |
|------|------------------------:|----------:|------:|-----------------------:|-----|
| `tiny` | 262,144 | 30 s | 10 s | 2 | Small or development machines |
| `small` | 524,288 | 60 s | 30 s | 3 | Light nodes |
| `medium` | 2,097,152 | 90 s | 60 s | 4 | 12–24 GiB hosts |
| `large` | 4,194,304 | 120 s | 90 s | 5 | Larger machines |
| `huge` | 8,388,608 | 900 s | 120 s | 8 | Ample memory and fast disk |

The size also sets the ledger-history cache, the number of concurrent ledger
acquisitions and the default `[workers]` count. The FullBelow cache is
524,288 entries with a 600-second expiry for every size.

The tree-node figure is an entry target, not a memory limit. One shared cache
serves the node and every ledger acquisition, and verified nodes stay in it
after an acquisition ends. Change `node_size` before reaching for the expert
settings below. A larger cache does not fix repeated mode changes or a growing
gap between closed and validated ledgers.

### `[sweep_interval]`

Cache sweep interval in seconds, `10`–`600`. Default: the `[node_size]` value.

### `[workers]`, `[io_workers]` and path search

| Section | Meaning |
|---------|---------|
| `[workers]` | Job-queue threads. `0` or omitted: `huge` with 16+ cores `6 + min(cores, 8)`; `large` or `huge` with 8+ cores `4 + min(cores, 6)`; otherwise `2 + min(cores, 4)`. Standalone always uses `1` (`--job-queue-threads` overrides). |
| `[io_workers]` | I/O runtime threads. |
| `[path_search_old]`, `[path_search]`, `[path_search_fast]` | Path-search levels; default `2`. |
| `[path_search_max]` | Maximum path-search level. Default `0` on a node with `[validation_seed]` or `[validator_token]`, otherwise `3`. |

A malformed value in these sections is ignored and the default is used. Use
plain unsigned integers.

### `[local_load_fee_updates]`

Whether the server raises its local load fee while its job queue is
overloaded, meaning a recent job of some type took longer than that type's
latency target. `1` (the default): the check runs once a second. One
overloaded second marks the server as loaded; the next normal second clears
that unless the fee has risen. Two overloaded seconds in a row raise the fee
by a quarter, and each further one raises it again. Each normal second lowers
it by a quarter, down to baseline.

While loaded, the server drops untrusted validations and untrusted proposals
from outside its cluster, refuses fetch packs, and refuses ledger data
requests from peers outside its cluster except for transaction sets. Some
non-admin RPC requests can return a busy error.

`0`: the local fee stays at baseline and the server never marks itself loaded
because of its own job queue. Stall checks still run. The value may be `0`,
`1`, `true` or `false` in any letter case; anything else stops startup.

Before rippled 3.5.0 (and in quaxar before the 3.5.0 sync), the local fee was
updated only when the load manager stopped, so a running server never raised
it.

## Node store

### `[node_db]`

| Key | Default | Meaning |
|-----|---------|---------|
| `type` | `fjall` | Storage backend. `fjall` is the only supported type. |
| `path` | none | Node-store directory. |
| `online_delete` | `0` | Ledgers to keep. `0` keeps everything and never prunes. Otherwise at least `256` (`8` in standalone). |
| `advisory_delete` | `0` | When enabled, pruning waits for the `can_delete` boundary. |
| `fast_load` | `0` | `1` loads the newest complete local ledger on restart (rippled's `Load` startup). See below. |
| `cache_mb` | `256` | fjall block cache, in MB. Not derived from `node_size`. |
| `reserve_mb` | `1024` | Disk-full ballast created at open, in MB; `0` disables it. It is released when the disk is nearly full so compaction and deletes can run. |
| `journal_mb` | `128` | Cap on fjall's write-ahead journals, in MB. Values below `64` are raised to `64`. Past the cap fjall flushes the memtables holding the oldest journal. Applies on restart. |
| `compaction_base_mb` | `2048` | Size of the first compaction level of the node keyspace, `16`–`65536` MB. Fixed when the store is created. See [Sizing `compaction_base_mb`](#sizing-compaction_base_mb). |
| `delete_batch` | `100` | Rows per relational cleanup batch. |
| `back_off_milliseconds` | `100` | Pause between relational cleanup batches. The legacy key `backOff` is also read. |

Set `fast_load = 1` on persistent network nodes. Without it (and without
`--load`), quaxar and rippled both start from genesis on every restart and
acquire a network ledger again. If no complete local ledger exists, a node
with `fast_load` starts from genesis and acquires from the network.

When `online_delete` is nonzero it must be at least `[ledger_history]`. The
fjall store prunes continuously: as each validated ledger is claimed, nodes
that no ledger in the last `online_delete` validated ledgers still needs are
deleted in bounded batches. The retained floor advertised to peers follows the
prune cursor, so the node keeps exactly the last `online_delete` ledgers.
There is no rotation interval. SQL ledger and transaction rows below the
retained floor are deleted in batches too.

### Sizing `compaction_base_mb`

> [!WARNING]
> On a pruned node (`online_delete > 0`), a `compaction_base_mb` that is small
> next to the live data stalls writes, and only a new store can fix it.

Deleted entries pile up until writes stall, and the node then misses ledgers,
about every 30 minutes on mainnet. fjall fixes the value when the store is
created, so changing it later needs a clean resync, a snapshot load, or a
rebuild (see
[RUNNING.md](RUNNING.md#rebuilding-the-nodestore-with-current-options)).

#### Why a small base stalls writes

The node store is an LSM tree. New writes land in level 0 and are merged into
larger levels, each 10 times the size of the one above, starting from
`compaction_base_mb`. A delete writes a tombstone, and fjall drops an ordinary
tombstone only when it reaches the bottom level. A pruned node deletes
millions of nodes a day. With a small base, the live data spans many levels,
the level above the bottom never fills to its target, and tombstones never
reach the bottom. The mainnet validator on 2026-11-01 (base 64 MB) had 8 GB of
live data in a 46 GB store, 575 million tombstones, and level 0 at fjall's
20-table write limit.

#### Weak tombstones

Nodes are content-addressed and written once, so node deletes use weak
tombstones. fjall drops a weak tombstone together with its node whenever a
compaction merges the two, at any level, and a node written and deleted
before its memtable is flushed leaves nothing on disk. The other keyspaces
still use ordinary tombstones. A weak tombstone still waits in the level above
the bottom until that level merges down, so a smaller base helps here too. On
2026-11-26 (base 4096 MB, ordinary tombstones) the mainnet validator's level
above the bottom held 4.17 GB, and 87% of its 44.7M entries were tombstones.
At 3.9 GiB it stayed under its 4 GiB target and never merged.

#### Choosing a value

Set the base to about a quarter of the store's live data:

```
live_MB            ≈ state_MB + online_delete × ledger_MB
compaction_base_mb ≈ live_MB ÷ 4, rounded up to a power of two
```

| Input | Mainnet (2026-11) | How to measure |
|-------|-------------------|----------------|
| `state_MB` (current ledger state) | ≈ 6,500 | `fjall_live_mb` minus `online_delete × ledger_MB` |
| `ledger_MB` (nodes written per validated ledger) | ≈ 2.7 (≈ 5,500 nodes × 484 B) | Δ`node_written_bytes` ÷ Δ`pruned_claimed_seq` in `get_counts` |

| Network, `online_delete` | Live data | `compaction_base_mb` |
|--------------------------|-----------|----------------------|
| mainnet, 512 | ≈ 7.9 GB | **2048** (the default) |
| mainnet, 2,000 | ≈ 11.9 GB | 4096 |
| mainnet, 10,000 | ≈ 33.5 GB | 16384 |
| testnet or devnet, 256–512 | ≈ 4–6 GB | 1024–2048 (2048 above 4 GB) |
| any network, `0` (full history) | grows without bound | **256** |

#### Measurements

A benchmark of the same write-once, delete-later pattern (250 MB live) kept the
store's size steady, with level 0 at 7 tables or fewer, when the base was ¼ to
1× the live data. At 1/31 the store kept growing and level 0 reached 26 tables.
At 1/125, the old 64 MB mainnet setting, writes stopped. A second run with weak
tombstones (2M keys, 290 MB live, 30,000 steps of 370 deletes and 370 inserts,
3 MB memtable; 2026-11-26):

| Base ÷ live | Mainnet equivalent | Tombstones | End size | Peak size | Peak L0 tables |
|-------------|--------------------|------------|----------|-----------|----------------|
| 0.64 | 4096 | ordinary | 1.75× | 1.79× | 7 |
| 0.64 | 4096 | weak | 1.69× | 1.76× | 5 |
| 0.32 | 2048 | weak | 1.37× | 1.45× | 4 |
| 0.16 | 1024 | weak | 1.26× | 1.28× | 4 |

A smaller base keeps fewer stale entries because upper levels merge down
sooner, at the cost of more frequent merges into the bottom level. Do not go
below the ¼ ratio the watchdog checks. Do not set the base far above the live
data either: larger bases mean larger merges out of level 0 and more disk
writes.

#### Installer

`install.sh` computes the value with this formula from the chosen network and
`online_delete`, and writes it with a comment noting that it is fixed when the
store is created. `QUAXAR_COMPACTION_BASE_MB` overrides it.

#### Full history (`online_delete = 0`)

Nothing is deleted, so the ratio does not apply. Keep the base small (`256`);
a large base only makes each merge rewrite more data.

#### Tables and the block cache

fjall sizes each table at `compaction_base_mb ÷ 4` (512 MiB at the default).
New stores partition the node keyspace's index and filter blocks and pin only
their top levels, so a point read loads one 4 KiB index block. Stores created
before this change have one index per table, 10–20 MB for a 1 GiB table. For
those, keep `cache_mb` above the total size of the indexes and filters (about
2.5% of the store, so `cache_mb = 1024` for a 10 GB mainnet store), or rebuild
the store.

#### Monitoring the ratio

On a pruned node quaxar checks the ratio at open and then hourly. `get_counts`
reports `fjall_effective_base_mb` (the value the store was created with),
`fjall_live_mb`, `fjall_recommended_base_mb`, `fjall_l0_tables` and
`fjall_base_undersized`. When the base falls below a quarter of the live data,
`fjall_base_undersized` becomes `1` and the log warns. This happens as ledger
state grows or after `online_delete` is raised. Rebuild the store with the
recommended value before stalls begin.

### `[ledger_build]`

Options for building ledgers after consensus and when replaying. They change
how fast a ledger is built and how much memory the build takes, not the
ledger that is built.

```ini
[ledger_build]
max_cached_items = 250000
```

`max_cached_items`: while a ledger is built, each ledger entry is parsed once
and reused for later reads in the same build, for at most this many entries
(and as many successor lookups). Once the cache is full, other entries are
read from the ledger without caching. `0` turns the cache off. The default is
250,000 and the maximum is 10,000,000. A value that is not a count, or is out
of range, stops startup. A cached entry takes about 2 KB, so the default
usually holds under 500 MB, and only while a ledger is being built.

The live consensus close in quaxar also reads through the shared parsed-entry
cache (`CachedView`); this setting applies to the replay and acquired-ledger
builders.

### `[database_path]`

Directory for the relational (SQLite) databases, including `wallet.db`, which
holds the node identity, peer reservations and saved manifests. In standalone
mode (except with `--load`, `--replay` or a ledger file) these databases are
temporary, as in rippled.

## History

### `[ledger_history]`

How many validated ledgers to acquire and keep. A number, `none` (`0`) or
`full`. Default `256`; standalone always uses `0`. Any other value fails
startup. `full` requires `online_delete = 0`, and a number may not exceed a
nonzero `online_delete`.

### `[fetch_depth]`

How far back this node serves ledgers and fetch packs to peers. A number,
`none` or `full`. Default `1000000000`. Configured values below `10`,
including `none`, become `10`. A nonzero `online_delete` caps it.

## Validator identity and lists

### `[validation_seed]`

The validator's secret family seed. Keep the file readable only by the
service account. See [VALIDATORS.md](VALIDATORS.md).

### `[validator_token]`

A validator token, used instead of `[validation_seed]`. It is required to
publish a domain. `quaxar validator-keys set-domain` and `create-token` build
tokens the same way as rippled's validator-keys tool. An invalid token fails
startup.

### `[validators]`

Trusted validator public keys, one per line. Public networks normally use
signed validator lists instead.

### `[validators_file]`

Path to a file with `[validators]`, `[validator_list_sites]` and
`[validator_list_keys]` sections, which are merged into the config. A relative
path is resolved from the config file's directory. A missing file is logged
as a warning; startup continues.

### `[validator_list_sites]` and `[validator_list_keys]`

Validator-list publisher URLs and their public keys.

### `[validator_list_threshold]`

How many publisher lists must agree. Omitted or `0` uses the computed default.
A nonzero value may not exceed the number of `[validator_list_keys]`.

### `[validator_key_revocation]`

A base64 revocation manifest. Startup fails if it is malformed or not a valid
revocation.

### `[voting]`

Fee and reserve values this validator votes for, in drops: `reference_fee`
(default `10`), `account_reserve` (default `1000000`, 1 XRP) and
`owner_reserve` (default `200000`, 0.2 XRP), as in rippled. A validator
without this section votes for the defaults, so set the values your network
currently uses. A new network started with `--start` uses these values for
its genesis ledger.

## Peers

### `[ips]` and `[ips_fixed]`

```ini
[ips]
s1.ripple.com 51235
s2.ripple.com 51235
```

`[ips]` seeds outbound peer discovery. `[ips_fixed]` lists peers the node
always tries to stay connected to.

### `[node_seed]` and `[cluster_nodes]`

`[node_seed]` is a base58 seed for the node identity: the key the peer
handshake signs with and `server_info` reports as `pubkey_node`. Without it the
identity is generated once and kept in `[database_path]/wallet.db`, as in
rippled. `--nodeid <seed>` overrides both for one run, and `--newnodeid`
replaces the stored identity.

`[cluster_nodes]` lists trusted nodes, one per line as `<node public key>
[name]`. Members send each other a report every 10 seconds, and each node's
cluster fee is the median of the members' reports from the last 90 seconds.

### `[peer_private]`

`1` stops the node from advertising itself for inbound peers and from dialling
the ordinary boot cache. `[ips_fixed]` peers stay active.

### `[network_id]`

`main` (`0`), `testnet` (`1`), `devnet` (`2`), or a number.

### `[peers_max]`

Total peer slots. Omitted or `0` means 21; a nonzero value below `10` becomes
`10`. When present, even as `0`, it overrides `[peers_in_max]` and
`[peers_out_max]`.

### `[peers_in_max]` and `[peers_out_max]`

Inbound (`0`–`1000`) and outbound (`10`–`1000`) peer limits. Set both, and
omit `[peers_max]`. Setting only one fails startup.

### `[network_quorum]`

Minimum peer count for the node to consider itself connected. Default `1`. It
may not exceed `[peers_max]` (21 when omitted or `0`). Below the quorum the
node reports `disconnected`, even if some peers remain and still serve ledger
data. Once the quorum is met again it returns to `connected` and syncs as
usual.

### `[overlay]`

| Key | Meaning |
|-----|---------|
| `public_ip` | Advertised public IP; must be a public address. |
| `ip_limit` | Inbound peers allowed per IP. |
| `verify_endpoints` | Check advertised peer endpoints before using them. |
| `max_diverged_time` | Seconds a peer may stay diverged before it is dropped; `60`–`900`, default `300`. |
| `max_unknown_time` | Seconds a peer's ledger may stay unknown before it is dropped; `300`–`1800`, default `600`. |

### `[crawl]`

The section value `1` or `0` enables or disables peer-crawl responses. Keys
select what a crawl returns: `overlay`, `server` and `unl` (default on) and
`counts` (default off).

### `[vl]`

`enabled` is parsed but currently has no effect.

### `[compression]` and `[ledger_replay]`

`1` enables lz4 peer-message compression or the ledger-replay peer feature.
Both default to `0`, and a feature is used with a peer only when both sides
enable it.

### `[reduce_relay]`

| Key | Default | Meaning |
|-----|---------|---------|
| `vp_base_squelch_enable` | `0` | Validation relay squelching. The deprecated `vp_enable` is accepted; setting both fails startup. |
| `vp_base_squelch_max_selected_peers` | `5` | Peers selected to relay validations; at least `3`. |
| `tx_enable` | `0` | Transaction relay reduction. |
| `tx_min_peers` | `20` | Peers needed before transaction relay reduction applies; at least `10`. |
| `tx_relay_percentage` | `25` | Share of peers that receive each transaction; `10`–`100`. |

### `[relay_validations]` and `[relay_proposals]`

How to handle untrusted validations and proposals: `all`, `trusted` or
`drop_untrusted` (any case). Defaults: `all` for validations, `trusted` for
proposals. `all` processes and relays them; `trusted` processes them locally
without relaying; `drop_untrusted` discards them. None of these give an
untrusted validator consensus weight.

### `[cluster_nodes]`

Trusted cluster peers: one node public key per line, optionally followed by a
name. An invalid entry fails startup. Clustering changes how peers report
load to each other, so use it only between servers you operate.

## RPC

### `[beta_rpc_api]`

`1` accepts `api_version` 3 (beta). Default `0` accepts versions 1 and 2. Any
other version is rejected with `invalid_API_version`, as HTTP 400 for a
single JSON-RPC request.

### `[signing_support]`

`1` lets non-admin callers use `sign`, `sign_for`, and `submit` with a secret.
Default `0`: they get `notSupported` ("Signing is not supported by this
server."), as in rippled. Admin callers can always sign.

### `[disabled_public_rpcs]`

A list of RPC methods, one per line, that the server does not run for
non-admin callers. A non-admin request for a listed method gets
`notSupported`. Admin callers can still run every method. If any line is not
the name of a method, the server logs all such lines ("Unknown methods in
[disabled_public_rpcs]: 'a', 'b'") and does not start. The list applies to
JSON-RPC and WebSocket requests.

```ini
[disabled_public_rpcs]
gateway_balances
simulate
```

rippled 3.5.0 has no `[simulate_support]` section; list `simulate` here to
keep non-admin callers from simulating transactions.

### `[transaction_queue]`

Optional `key = value` overrides: `ledgers_in_queue`, `minimum_queue_size`,
`retry_sequence_percent`, `minimum_escalation_multiplier`,
`minimum_txn_in_ledger`, `minimum_txn_in_ledger_standalone`,
`target_txn_in_ledger`, `maximum_txn_in_ledger`,
`normal_consensus_increase_percent`, `slow_consensus_decrease_percent`,
`maximum_txn_per_account` and `minimum_last_ledger_buffer`. Omitted keys keep
their defaults. A `maximum_txn_in_ledger` below the minimum fails startup.
`maximum_txn_per_account` (default 10) also caps how many transactions from
the network are held for one account to retry in the next open ledger; for
held transactions 0 counts as 1. Locally submitted transactions are not
capped, and a transaction is held only if its signer may sign for its account.

### `[rpc_startup]`

Not executed. Set `RUST_LOG` in the service environment or run
`quaxar log-level` after startup instead.

### `[public_url]`

Gives the node's public JSON-RPC and WebSocket API a URL like
`https://brave-otter-42.quaxar.xyz` without opening a port. The node dials the
quaxar relay over `wss://` (the relay's certificate is checked against the
webpki roots) and serves the traffic the relay forwards. Off unless enabled.
The URL is free for any node you run, with fair-use limits at the relay
(per name 100 requests/s, 200 WebSockets, 128 requests in flight; 5
requests/s per visitor IP; over them the relay answers 429). There are no
plans or API keys for it; those are only for the hosted API at
`https://api.quaxar.xyz`.

```
[public_url]
enabled = true            # default false; start at boot
name = brave-otter-42     # optional; a custom name needs `quaxar public-url login`
relay = wss://tunnel.quaxar.xyz/v1/connect   # optional; must be wss://
key_file = /var/lib/quaxar/db/public_url.key  # optional
```

- Forwarded traffic is **always non-admin**. It is served in-process through
  a dedicated port policy (`public_url`) with no admin networks, no admin
  user/password, no secure gateways and no standalone override, so every
  request is a guest whatever `admin =` your own ports use (including
  `admin = 0.0.0.0`) and in standalone mode. Admin methods (`stop`,
  `connect`, `log_level`, `peer_reservations_*`, `feature` votes,
  `public_url`, …) answer `forbidden`.
- Only JSON-RPC (`POST /`, `POST /v2/batch`), WebSocket (`/`) and the status
  page are reachable. Never the peer port, files, or any other local service.
  Only the headers `content-type`, `accept`, `user-agent`, `origin` and
  `sec-websocket-protocol` reach the node; `Authorization`, `X-Forwarded-For`,
  `X-User`, `Forwarded` and the rest are dropped.
- Limits: request body 1 MiB (413), WebSocket message 1 MiB (close 1009), 256
  concurrent requests and WebSockets (503), 30 s per HTTP request (504).
- The name is owned by an Ed25519 key in `[database_path]/public_url.key`
  (32-byte seed, hex), created with mode 0600 and never overwritten. The node
  refuses to start if that file is readable by group or others, is a symlink,
  or is not a valid key. Without `[database_path]` (standalone) the key lives
  in memory and the name does not survive a restart. The key is separate from
  the node and validator keys.
- A bad `name`, a `ws://` relay or an unknown setting fails startup.
- **Random names need no account.** Without `name`, the relay hands out a
  random name (`<adjective>-<noun>-<2 digits>`) that the key keeps.
- **Custom names need a quaxar account.** Run `quaxar public-url login` (or
  `quaxar login`) once: it prints a dashboard URL and a code, you sign in with
  Google and approve, and the node's key is linked to your account. Until
  then the relay refuses a custom name with `login_required`, and the node
  stops with `state: "error"` instead of retrying. Custom names are free; an
  account holds at most 3 (`name_limit`, also terminal; write to
  team@quaxar.xyz for more). `quaxar public-url logout`
  unlinks the key.
- Control it at runtime with the admin-only `public_url` RPC:
  `{"action": "status" | "start" | "stop" | "release" | "login" |
  "login_status" | "logout", "name": "..."}` (`name` with `start` only).
  `start` with a name claims it (first come, first served); `release` frees
  the name at the relay and stops. `status` returns `enabled`, `state`
  (`off`, `connecting`, `online`, `error`), `name`, `url`, `public_key`,
  `last_error`, `connected_since` (Unix seconds), `streams_active`,
  `requests_served`, `login` and `relay`. `login` returns `user_code`, `url`
  and `expires_in`; `login_status` returns `login` (`none`, `pending`,
  `linked`, `expired`, `denied`, `error`), `email` (masked), `url`,
  `user_code`, `expires_at` (Unix seconds) and `last_error`. The relay calls
  go to the relay host over HTTPS (`https://tunnel.quaxar.xyz/v1/link/…` for
  the default relay), verified against the webpki roots, 10 s timeout.

## Time, logs and TLS

### `[sntp_servers]`

Built-in SNTP client for hosts where you cannot configure NTP (LXC, Docker,
managed VPS). One server per line. The node queries them in the background and
applies the clock offset. Not used in standalone mode.

```ini
[sntp_servers]
time.windows.com
time.apple.com
time.nist.gov
pool.ntp.org
```

### `[debug_logfile]`

The node log file, as in rippled. A relative path is relative to the config
file's directory, and the directory is created if missing.

```ini
[debug_logfile]
/var/log/quaxar/debug.log
```

- A `quaxar-log-writer` thread writes lines from a bounded queue, so a slow
  disk never blocks consensus. If the queue fills, lines are dropped and a
  `log queue full, dropped N lines` warning is written.
- The file rotates at 256 MB, keeping `debug.log.1` to `debug.log.8` and
  deleting the oldest, so it uses at most about 2.3 GB.
- Without this section the node logs to stdout, for systemd, Docker or another
  supervisor to collect.

On a validator, prefer the log file to journald. Reading a large
journal back (`journalctl --since …`) pulls it through the page cache and, on
a host with little free memory, evicts pages the node needs.

### `[ssl_verify]`, `[ssl_verify_file]` and `[ssl_verify_dir]`

Certificate checks for outbound HTTPS, such as validator-list sites.
`[ssl_verify]` defaults to `1`; `0` disables verification. `[ssl_verify_file]`
replaces the built-in roots with the certificates in that PEM file;
`[ssl_verify_dir]` adds every PEM file in the directory. A missing file or
directory fails startup.

## Private networks

### `[features]` and `[amendments]`

Amendments enabled in the genesis ledger when a private network is created
with `--start`: `[features]` takes names, `[amendments]` takes amendment IDs.
They do not change the amendments of an existing network. An unknown or
unsupported `[features]` name fails startup, as in rippled.

## Diagnostic environment

`QUAXAR_ACQUISITION_SHADOW=1` (or `true`, `yes`) runs a bounded, read-only
mirror of the ledger-acquisition coordinator for parity comparison. It adds
observations only; the coordinator stays the only writer.
