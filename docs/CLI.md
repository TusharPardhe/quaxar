# CLI reference

The `quaxar` binary is both the server and the operator CLI. It is built from
the `quaxar-main` package (`xrpld/main`); the commands live in the
`quaxar-cli` library (`xrpld/cli`).

## Starting the node

```bash
quaxar --conf /etc/quaxar/quaxar.cfg
```

Running `quaxar` with no arguments prints help and exits. Services should
always pass `--conf`. Without it the server reads `quaxar.cfg` from the current
directory.

The server also accepts these startup flags:

| Flag | Purpose |
|------|---------|
| `--standalone`, `-a` | Run without the peer network. |
| `--start` | Create a fresh ledger for a private network. |
| `--net` | Acquire the initial ledger from the network. |
| `--load` | Load the current ledger from the local database. |
| `--import` | Run the node-database import startup path. |
| `--valid` | Treat the initial ledger as a valid network ledger. |
| `--quorum <n>` | Override the minimum validation quorum. |
| `--nodeid <seed>` | Use this seed for the node identity, ahead of `[node_seed]` and the wallet database. The wallet is not changed. |
| `--newnodeid` | Delete the identity in the wallet database and generate a new one. Has no effect when `--nodeid` or `[node_seed]` is set. |

`--quorum` overrides the quorum derived from the trusted validator list. It is
unsafe on a public network; use it only on a lab or private network whose
validator set you control. `--start` and `--import` change which ledger the
node starts from, so use them only with a known database and network plan.

The startup parser also accepts other rippled flags, such as `--ledger`,
`--replay` and `--force_ledger_present_range`. They are for recovery and
testing and are not covered here.

## Global options

| Option | Default | Purpose |
|--------|---------|---------|
| `--conf <path>` | see below | Config file for the node and for commands that read it. |
| `--rpc-url <url>` | auto-discovered | RPC endpoint for commands that call the node. |

`-c` is a short form of `--conf` for operator commands only; the server
startup path accepts only `--conf`.

### RPC endpoint discovery

When `--rpc-url` is not given, the CLI:

1. reads the `--conf` file, or `./quaxar.cfg` if it exists;
2. uses the first `[port_*]` section whose `protocol` includes `http`
   (`ip = 0.0.0.0` becomes `127.0.0.1`);
3. otherwise uses `http://127.0.0.1:5005`.

## Commands

| Command | Description |
|---------|-------------|
| `status` | Server state, uptime, peers and complete-ledger range |
| `health` | RPC reachability with the current state label (see [Health](#health)) |
| `peers` | Connected peers with latency and version |
| `fee` | Current transaction fee |
| `ledger [seq]` | Latest validated ledger, or the ledger with that sequence |
| `account <address>` | Account balance and details |
| `sync-status` | Operating mode and validated-ledger progress |
| `rpc <method> [params] [--raw]` | Call any RPC method; `params` is a JSON object or array, `--raw` prints compact JSON |
| `ping` | Ping the RPC server |
| `server-info` | Raw `server_info` |
| `server-state` | Raw `server_state` |
| `server-definitions` | Raw `server_definitions` |
| `ledger-closed` | Last closed ledger sequence and hash |
| `ledger-current` | Current open ledger index |
| `ledger-header` | Validated ledger header |
| `fetch-info` | Raw `fetch_info`: acquisition phase, sessions and counters |
| `get-counts` | Raw `get_counts`: cache, ledger and node-store counters |
| `can-delete [value]` | Get or set the advisory online-delete ledger (sequence, hash, `now`, `always` or `never`) |
| `config` | Validate a config file without starting the node |
| `connect <ip:port>` | Ask the node to connect to a peer |
| `log-level [level]` | Set the log level; see the note below |
| `log-rotate` | Calls `logrotate`, which currently does nothing |
| `random` | Random bytes from the node |
| `validator-info` | Raw `validator_info` |
| `validator-list-sites` | Raw `validator_list_sites` |
| `unl-list` | Raw `unl_list` |
| `consensus-info` | Raw `consensus_info` |
| `tx-reduce-relay` | Raw `tx_reduce_relay` |
| `validators` | Trusted validators and agreement |
| `amendments` | Amendment status and votes |
| `db-stats` | Node-store path, file sizes and counters |
| `benchmark` | Built-in crypto and serialization benchmarks |
| `validator-keys <action>` | Validator key tools (see below) |
| `cli` | Interactive shell |
| `export-snapshot` | Export the node store to a snapshot file while the node runs |
| `load-snapshot` | Import a snapshot into a stopped node's store |
| `sign-snapshot` | Sign a snapshot file (writes `<file>.sig`) |
| `snapshot-keygen` | Create an Ed25519 snapshot-signing key |
| `doctor` | Check config, ports, disk and connectivity |
| `stop` | Graceful shutdown |
| `version` | Build version, commit and build time |

`config` and `doctor` read `--conf`, or `/etc/quaxar/quaxar.cfg` when it is
not given. `db-stats` reads `--conf`, then `./quaxar.cfg`, then
`/etc/quaxar/quaxar.cfg`.

`log-level <level>` sets the level (`trace`, `debug`, `info`, `warn`,
`error`). Without an argument it prints the current levels, but the server
does not report them yet, so the list is empty. `log-rotate` succeeds without
rotating anything; `[debug_logfile]` rotates itself (see
[CONFIGURATION.md](CONFIGURATION.md#debug_logfile)).

An unknown command exits 1 and suggests close matches.

### validator-keys

| Action | Description |
|--------|-------------|
| `generate` | Write a new key pair to `./validator-keys.json` |
| `show` | Print the saved public key and creation time |
| `create-token [--secret <hex>]` | Print a validator token (manifest sequence 1, no domain) |
| `set-domain <domain>` | Set the validator domain: issues a new token with `sfDomain` and prints the TOML attestation; `""` clears it |
| `attest-domain` | Print the attestation for the domain stored in the key file |
| `sign <data>` | Experimental signing helper |
| `revoke` | Experimental revocation payload; not rippled-compatible |

All actions read or write `validator-keys.json` in the current directory.
`generate` creates it with mode `0600` and never overwrites it.
`create-token` and `set-domain` build tokens the same way as rippled's
validator-keys tool. See [VALIDATORS.md](VALIDATORS.md).

### Interactive shell

`quaxar cli` opens a shell with fuzzy command search. Type to filter, use ↑/↓
to select, Tab to complete and Enter to run. ↑ on an empty line recalls
history. Esc clears the line. Ctrl+C clears the line, or exits when it is
empty; Ctrl+D exits.

## Examples

```bash
quaxar health
quaxar sync-status
quaxar account rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh
quaxar ledger 95000000
quaxar rpc ledger '{"ledger_index":"validated"}'
quaxar rpc server_info --raw
quaxar db-stats --conf /etc/quaxar/quaxar.cfg
quaxar log-level debug
quaxar --conf /etc/quaxar/quaxar.cfg config
```

## Snapshots

### export-snapshot

```bash
quaxar export-snapshot --output /var/lib/quaxar/snapshots/testnet.xrpls
```

`--output` (`-o`) is required. The node exports in a background job and stays
online. The CLI polls the admin `snapshot_status` RPC once a second and prints
the file size when the export completes. If the node does not support
`snapshot_status`, or polling fails three times in a row, the CLI reports only
that the export started; check the node log for the result. See
[RPC.md](RPC.md#snapshot-export).

### load-snapshot

Stop the node first.

```bash
quaxar load-snapshot --input /path/to/snapshot.xrpls --conf /etc/quaxar/quaxar.cfg
```

| Flag | Required | Description |
|------|----------|-------------|
| `--input`, `-i` | yes | Snapshot file |
| `--conf` | no | Config whose `[node_db]` is loaded; default `/etc/quaxar/quaxar.cfg` |
| `--trusted-key <n...>` | no | Ed25519 key whose `<input>.sig` is accepted; repeatable; implies a signature check |
| `--require-signature` | no | Refuse to load without a valid signature from a trusted key |
| `--check-ledger <url>` | no | JSON-RPC URL (for example `https://s2.ripple.com:51234`) that must report the snapshot ledger as validated with the same hash |

The loader writes nodes in batches and verifies every chunk hash, the file
hash and both SHAMap roots. It then makes the snapshot ledger the pruned
store's anchor and deletes nodes outside the snapshot. Load into an empty
store: a store that already has claimed history is refused before anything is
deleted. Runtime depends on snapshot size, disk, CPU and memory.

### Signed snapshots

The loader already checks that a snapshot is internally consistent. A
signature also proves who made it.

```bash
# once, on the publisher (prints the public key)
quaxar snapshot-keygen --output /etc/quaxar/snapshot-key.json
# after each export
quaxar sign-snapshot --input snap.xrpls --key-file /etc/quaxar/snapshot-key.json
# on the new node; both checks run before anything is imported
quaxar load-snapshot --input snap.xrpls --conf /etc/quaxar/quaxar.cfg \
  --trusted-key nH... --require-signature --check-ledger https://s2.ripple.com:51234
```

`snapshot-keygen` creates the key file with mode `0600` and never overwrites
it. `<file>.sig` is JSON with `ledger_seq`, `ledger_hash`, `file_sha256`,
`public_key` and an Ed25519 `signature` over
`quaxar-snapshot-v1:<seq>:<ledger hash>:<file sha256>`, so a signature cannot
be moved to another file or ledger. Keep the key file private. Publish the
public key somewhere other than where the snapshots are served.

## Exit codes

| Case | Exit code |
|------|-----------|
| `health`, node answers `server_info` (any state) | 0 |
| `health`, node unreachable | 1 |
| Other RPC commands: connection or RPC error | 1 |
| Parse error or unknown command | 1 |
| `config`, `doctor`, `benchmark`, `cli`, `version`, `validator-keys` | always 0, even after printing an error |

Do not script against the exit status of the commands in the last row.

## Health

| `server_state` | Display |
|----------------|---------|
| `full`, `proposing`, `validating` | ● Reachable (green) |
| `tracking`, `syncing`, `connected` | ◐ Syncing (yellow) |
| any other state, such as `disconnected` | ● Degraded (red) |
| no answer | ● Down (red) |

`health` checks reachability, not readiness. A single `full` sample does not
show that the node keeps up. To check readiness, sample `ledger-closed`,
`server-info` and `fetch-info` over several ledger closes and confirm that the
closed and validated ledgers advance together.
