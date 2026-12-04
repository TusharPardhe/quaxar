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
directory. `quaxar run <startup flags>` does the same as `quaxar <startup
flags>`, and `quaxar run --help` lists every startup flag.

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

These work before or after the command.

| Option | Default | Purpose |
|--------|---------|---------|
| `--conf <path>`, `-c` | see below | Config file: used to find the RPC port, the log file and for `config` / `doctor` / `db-stats`. |
| `--rpc-url <url>` | from the config | RPC endpoint for commands that call the node. |
| `--json` | off | Print one JSON document on stdout and nothing else. |
| `--no-color` | off | No colour. Colour is also off when `NO_COLOR` is set (to any non-empty value) or when the output is not a terminal. |

`-c` is a short form of `--conf` for operator commands only; the server
startup path accepts only `--conf`.

### Config file and RPC endpoint

The config file is `--conf`, else `./quaxar.cfg`, else
`/etc/quaxar/quaxar.cfg` (the first that exists).

When `--rpc-url` is not given, the CLI uses the config's client port, as
rippled's command-line client does: the first `[port_*]` section that serves
`http`/`https` with admin access (`ip = 0.0.0.0` becomes `127.0.0.1`). The
port's `admin_user` / `admin_password` are added to every request, and its
`user` / `password` are sent as HTTP Basic credentials. Without a config the
endpoint is `http://127.0.0.1:5005`. With `--rpc-url` no credentials are sent.

## Output

- Text output uses one layout for every command: 2-space indent, muted
  labels, a bold accent title per section, tables without borders, and
  coloured status dots (green ok, amber warning, red error).
- Errors go to stderr as `error: <message>`, often followed by a
  `hint:` line. Connection errors name the URL, for example
  `error: cannot reach the node at http://127.0.0.1:5005/: connection refused`.
- Lists (`peers`, `validators`, `amendments`, `unl-list`, account lists) show
  every item. `--limit N` shows the first N and says how many were left out.
  Long values are never cut silently; only peer versions are shortened, with
  `…`.
- Spinners appear on stderr only when it is a terminal, and never with
  `--json`.

### JSON mode

With `--json`, stdout holds exactly one JSON document:

- RPC commands print the RPC `result` object unchanged.
- Local commands print an object: `config` (`file`, `valid`, `ok`,
  `warnings`, `errors`), `doctor` (`passed`, `checks`), `version`,
  `benchmark`, `health` (`status`, `healthy`, `server_state`, `peers`,
  `validated_ledger_age`, `reasons`), `amendments vote` (`amendment`, `name`,
  `before`, `after`, `changed`, `validator`, `result`), `logs` (`file`,
  `lines`).
- On failure the error object is printed instead: the node's error result
  (`error`, `error_code`, `error_message`, ...), or for a connection failure
  `{"status": "error", "error": "connection_failed", "error_message": ..., "url": ...}`.
- `status --watch --json` prints one compact JSON line per refresh.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | Success. |
| 1 | Failure: the node returned an error, the node is unreachable, a check failed (`config`, `doctor`), a key file is missing (`validator-keys`), a transaction was not applied (`submit`, see below). |
| 2 | Usage error: unknown command, unknown flag, missing or malformed argument (clap errors, bad ledger selectors, bad assets, bad positional RPC parameters). |
| 3 | `health` only: the node answers but is not healthy. |

`submit` exits 0 when `engine_result` is `tesSUCCESS` or `terQUEUED`, else 1.
The final result is known only after validation; check it with `quaxar tx`.

## Health

`health` applies the rules of rippled's `/health` endpoint to `server_info`:

| Check | Warning | Critical |
|-------|---------|----------|
| Validated ledger age | 7–19 s | 20 s or more, or no validated ledger |
| Peers | 1–7 | 0 |
| `server_state` | `syncing`, `tracking`, `connected` | any state other than `full`, `validating`, `proposing` |
| Load factor (`load_factor_server / load_base`) | over 100 | 1000 or more |
| Amendment blocked | | yes |

Exit 0 when no check fires (healthy), 3 for warning or critical (the reasons
are printed), 1 when the node is unreachable. A standalone node has no peers
and is always reported as critical.

## Commands

`quaxar --help` lists the commands by group; `quaxar <command> --help` shows
the flags of one command.

### Node

| Command | Description |
|---------|-------------|
| `status [--watch] [--interval N]` | Server state, ledgers, peers, uptime, fee, reserve, load. `--watch` redraws every N seconds (default 2) until Ctrl+C. |
| `health` | Health check, see [Health](#health). |
| `sync-status` | Synced or syncing, complete ledgers, ledger age, peers. |
| `server-info [--raw] [--counters]` | `server_info`, formatted: summary, time in each state, other fields. `--raw` prints the JSON. |
| `server-state [--raw]` | The same for `server_state`. |
| `peers [--limit N]` | Table of connected peers: address, direction, latency, ledger range, version, uptime. |
| `fee` | Base, minimum, open-ledger and median fee; queue and open ledger size. |
| `validators [--limit N]` | Trusted validator keys and signing keys, quorum, list status, publisher lists. |
| `validator-info` | This node's validator keys (validators only). |
| `validator-list-sites` | Status of each `[validator_list_sites]` URL. |
| `unl-list` | Validators in the UNL. |
| `consensus-info` | Consensus state. |
| `fetch-info [--clear]` | Ledger and object acquisition state. |
| `get-counts [--min-count N]` | Object counts (sorted table) and cache statistics. |
| `db-stats` | Node store path and size (from the config), read/write counters. |
| `tx-reduce-relay` | Transaction relay reduction state. |
| `logs [-f] [-n N]` | Last N lines (default 100) of `[debug_logfile]`; `-f` follows new lines and reopens the file after rotation. The path is resolved relative to the config directory, as the node does. Without `[debug_logfile]` the node logs to stdout; under systemd use `journalctl -u quaxar -f`. |

### Ledger and transactions

| Command | Description |
|---------|-------------|
| `ledger [seq\|hash\|validated\|current\|closed] [--transactions]` | Ledger header fields; `--transactions` adds a table of its transactions. Default `validated`. |
| `ledger-closed` | Last closed ledger sequence and hash. |
| `ledger-current` | Current open ledger index. |
| `ledger-header [seq\|hash]` | Ledger header, including the hex form. |
| `ledger-entry <selector> [--binary] [--ledger L]` | One ledger object. Selectors: `--index <hex>`, `--account-root <address>`, `--offer <address> <seq>`, `--ripple-state <address> <address2> <currency>`, `--directory <owner>`. |
| `ledger-accept` | Close the open ledger. Standalone mode only; a networked node answers `notStandalone`. |
| `ledger-request <seq\|hash>` | Ask peers for a ledger (admin). |
| `tx <hash\|ctid> [--binary]` | Transaction type, result, accounts, amount, delivered amount, fee, ledger, validated. |
| `submit <tx_blob> [--fail-hard]` | Submit a signed blob. |
| `submit --tx-json '<json>' --secret <s>` | Sign and submit in one step (see [Secrets](#secrets)). |
| `sign --tx-json '<json>' --secret <s> [--offline]` | Sign and print the blob and hash (see [Secrets](#secrets)). |
| `simulate <json\|blob> [--binary]` | Apply a transaction to a copy of the open ledger and print the result; nothing is submitted. |
| `wallet-propose [--key-type secp256k1\|ed25519] [--passphrase P]` | New key pair and address. The node creates the secret; against a remote URL it travels over the network, and the CLI warns. |

#### Secrets

`submit --tx-json` and `sign` send the secret to the node. The CLI refuses
unless the RPC URL is on this machine (`127.0.0.0/8`, `::1`, `localhost`),
because anyone on the network path, or the remote operator, could take the
account. It also warns that a secret on the command line can end up in shell
history and is visible to other local users. To use a remote node, sign
elsewhere and send the blob with `quaxar submit <tx_blob>`.

### Accounts and DEX

| Command | Description |
|---------|-------------|
| `account <address> [--ledger L]` | Same as `account info`. |
| `account info <address>` | Balance, sequence, owner count, flags with names, regular key, domain, last transaction. |
| `account lines <address> [--peer P]` | Trust lines. |
| `account offers <address>` | Open offers. |
| `account objects <address> [--type T]` | Owned ledger objects (`offer`, `state`, `check`, `escrow`, ...). |
| `account nfts <address>` | NFTs. |
| `account channels <address> [--destination D]` | Payment channels. |
| `account currencies <address>` | Currencies the account can send and receive. |
| `account tx <address> [--ledger-min N] [--ledger-max N] [--forward]` | Transaction history (default: all available ledgers, newest first). |
| `book-offers <taker_gets> <taker_pays> [--taker A] [--limit N]` | Order book. Assets are `XRP` or `CUR/issuer` (3-letter or 40-hex currency), e.g. `book-offers XRP USD/rIssuer`. |
| `amm-info <asset> <asset2>` / `amm-info --amm-account <address>` | AMM pool amounts, LP tokens, trading fee, auction slot. |
| `gateway-balances <account> [--hotwallet A]...` | Issued currencies and balances of an issuer. |
| `deposit-authorized <source> <destination> [--credential ID]...` | Whether the source may send to the destination. |
| `noripple-check <account> [--role gateway\|user] [--transactions]` | Problems with NoRipple / DefaultRipple settings and suggested fixes. |

The list commands (`lines`, `offers`, `objects`, `nfts`, `channels`, `tx`)
take `--limit N` and `--marker M`. When the node returns a marker, the CLI
prints the `--marker` to pass for the next page. All account and DEX commands
take `--ledger <seq|hash|validated|current|closed>`.

### Administration

| Command | Description |
|---------|-------------|
| `amendments [--limit N]` | Every amendment: name, short ID, enabled, supported, this node's vote, and support (votes / threshold, or the date it reached majority). Counts at the top. |
| `amendments show <name\|id>` | One amendment in detail, including the expected activation date when it has a majority. |
| `amendments vote <name\|id> accept\|reject` | Change this node's vote (see [Amendment voting](#amendment-voting)). |
| `log-level [level] [--partition P]` | Without a level, print the levels (the node does not report them yet, so the list is empty). With one, set it (`trace`, `debug`, `info`, `warn`, `error`). |
| `log-rotate` | Ask the node to reopen its log file. |
| `can-delete [seq\|hash\|now\|always\|never]` | Get or set the online-delete limit (needs `advisory_delete`). |
| `connect <ip[:port]> [port]` | Ask the node to connect to a peer. |
| `peer-reservations add <pubkey> [description]` | Reserve a peer slot for a node key. |
| `peer-reservations del <pubkey>` | Remove a reservation. |
| `peer-reservations list` | List reservations. |
| `manifest <pubkey>` | The manifest the node has for a validator key. |
| `stop` | Ask the node to shut down. |

#### Amendment voting

```bash
quaxar amendments                         # list all, with this node's votes
quaxar amendments show fixAMMv1_3
quaxar amendments vote fixAMMv1_3 accept
quaxar amendments vote SomeAmendment reject
```

`vote` sends the admin RPC `feature` with `{"feature": <name or id>,
"vetoed": true}` for reject and `false` for accept, as rippled's
`feature <name> reject|accept`. It prints the vote before and after.

- Only a validator's vote counts: the node puts its accepted amendments in its
  flag-ledger validations. On a non-validator the CLI warns that the vote has
  no effect on the network.
- An amendment that is already enabled no longer needs votes. An obsolete
  amendment's vote cannot change. An amendment this build does not support is
  never voted for, whatever the setting.
- The vote is saved in `wallet.db` (`[database_path]/wallet.db`, table
  `FeatureVotes`, as in rippled) and survives restarts. In standalone mode
  wallet.db is temporary.
- The config sections `[amendments]` (accept) and `[veto_amendments]` (reject)
  hold lines of `<64-hex id> <name>`. They are copied into wallet.db the first
  time the node starts with an empty wallet.db; after that wallet.db wins and
  the node logs that the sections are ignored. Use `amendments vote` to
  change votes later.

### Public URL

The node's public JSON-RPC/WebSocket API at `https://<name>.quaxar.xyz`
through the quaxar relay (see `[public_url]` in docs/CONFIGURATION.md). The
URL is free, with fair-use limits (per name 100 requests/s, 200 WebSockets,
128 requests in flight; 5 requests/s per visitor IP); it has no plans and
needs no API key. API keys and paid plans are only for the hosted API at
`https://api.quaxar.xyz`. Every command calls the admin-only `public_url`
RPC, so it must reach an admin port.

| Command | Description |
|---------|-------------|
| `public-url [status]` | State, URL, name, key fingerprint (first 8 characters of the public key), login state, active streams, requests served, last error. |
| `public-url start [--name <name>]` | Connect and wait up to 20 s for the node to come online, then print the URL. Exit 1 if it fails or is still connecting. Without `--name`: the configured name, else the name this node's key owns, else a random one. |
| `public-url stop` | Disconnect. The name stays reserved for this node's key. |
| `public-url release [--yes]` | Free the name at the relay (anyone can claim it). Asks first unless `--yes`; without a terminal or with `--json`, `--yes` is required (exit 2 otherwise). |
| `public-url login [--no-browser]` | Link this node to a quaxar account (Google sign-in). See below. |
| `public-url logout` | Unlink this node's key from its account. |
| `login [--no-browser]` | Same as `public-url login`. |

Random names need no account. **Custom names need `quaxar public-url
login`** first: the relay refuses a custom name from a key that is not linked
(`login_required`). Custom names are free: an account holds at most 3 and
links at most 10 nodes (`name_limit`; write to team@quaxar.xyz for more). `start --name` prints a hint when the node has no linked
account, and on either error.

#### Login flow

```bash
quaxar login
```

```
  Sign in to quaxar

  Open this URL to sign in with Google: https://dashboard.quaxar.xyz/link?code=BCDF-GHJK
  Code: BCDF-GHJK

  approve the code on the dashboard; Ctrl+C stops waiting (the code stays valid until it expires)
  ● linked to a***@gmail.com
  claim a custom name with `quaxar public-url start --name <name>`
```

1. The node posts a request signed with its public URL key to the relay and
   gets a sign-in URL and a code (valid 10 minutes). The secret link code
   stays inside the node; the RPC never returns it.
2. The CLI prints the URL and the code. When stdout is a terminal and
   `--no-browser` is not given, it opens the URL with `open` (macOS),
   `xdg-open` (Linux) or `rundll32 url.dll,FileProtocolHandler` (Windows),
   with the URL as a single argument and no shell, and only when the URL
   starts with `https://dashboard.quaxar.xyz/` or the dashboard host of the
   configured relay (`wss://tunnel.<domain>` → `https://dashboard.<domain>/`).
3. Sign in with Google on the dashboard, check the key fingerprint and the
   code, and approve. The node polls the relay until the link is linked,
   expired or denied; the CLI polls the node every 2 s with a spinner.
   Ctrl+C stops the CLI waiting; the node keeps polling until the code
   expires, and `quaxar public-url status` shows the result.
4. Exit 0 when linked, 1 when expired, denied or failed.

With `--json`, `login` prints `{"user_code", "url", "expires_in"}` and exits
at once; poll `quaxar public-url status --json` (field `login`) for the
result. The login state is kept in memory: after a node restart it reads
`none` until the next `login`, but the link at the relay stays.

### Snapshots

`export-snapshot`, `load-snapshot`, `sign-snapshot` and `snapshot-keygen`,
described in [Snapshots](#snapshots-1).

### Tools

| Command | Description |
|---------|-------------|
| `config` | Check the config file without starting the node. Exit 1 when it has errors. |
| `doctor` | Checks the config, the database path is writable, the RPC port accepts connections, the node answers, and DNS. Exit 1 when a check fails. |
| `version` | Version, commit, rustc, target, profile, build date. |
| `benchmark` | SHA-512-half, secp256k1 and ed25519 sign/verify, JSON serialization, per second on this machine. |
| `validator-keys <action>` | Validator key tools (below). |
| `rpc <method> [params] [--raw]` | Call any RPC method; `params` is a JSON object or an array of objects; prints the `result` as pretty JSON (`--raw`: compact). |
| `ping` | Check that the RPC server answers. |
| `random` | 256 random bits from the node. |
| `server-definitions` | The binary-format definitions (JSON). |
| `completions <bash\|zsh\|fish\|powershell\|elvish>` | Print a shell completion script. |
| `cli` | Interactive shell (below). |
| `run [startup flags]` | Start the node; `run --help` lists the startup flags. |

Completions, for example:

```bash
quaxar completions bash > /etc/bash_completion.d/quaxar
quaxar completions zsh > "${fpath[1]}/_quaxar"
quaxar completions fish > ~/.config/fish/completions/quaxar.fish
```

#### validator-keys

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

`validator-keys` exits 1 when the action fails (for example when
`validator-keys.json` is missing).

### Interactive shell

`quaxar cli` opens a shell over every command above. Type a command with its
arguments, for example `account rXXX`, `ledger 5 --transactions` or
`amendments vote AMM reject`. Quote JSON arguments with `'...'`.

- While the first word is typed, matching commands are listed (prefix matches
  first, then substring, then letters in order). ↑/↓ select, Tab completes,
  Enter runs.
- ↑/↓ on an empty line, or after the first word, walk the history. History is
  kept in `~/.quaxar_history` (last 500 lines).
- `stop` and `amendments vote` ask for confirmation; `public-url release`
  asks itself unless `--yes`.
- rippled-style method names (`server_info`) work too.
- `help` lists the commands; `exit`, `quit` or Ctrl+D leave; Ctrl+C clears
  the line or leaves when it is empty.
- When stdin is not a terminal, each input line is run as a command with no
  prompt and no confirmation.

## rippled-style positional commands

When the first word is not a quaxar command but is a method of rippled's
command-line client (or an RPC method this node registers), quaxar works like
`rippled <method> <params>`:

```bash
quaxar server_info
quaxar ledger_closed
quaxar account_info rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh validated
quaxar account_tx rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh -1 -1 20 binary
quaxar book_offers XRP USD/rIssuer
quaxar feature fixAMMv1_3 reject
quaxar json ledger '{"ledger_index":"validated"}'
```

- Parameters are mapped to JSON fields exactly as rippled's `RPCCall`
  parsers do (positions, ledger selectors, `binary`/`count`/`descending`
  flags for `account_tx`, `CUR/issuer` books, `accept`/`reject` for
  `feature`, and so on). `api_version` 1 is added.
- The endpoint is the config's client port with its admin credentials,
  overridden by rippled's `--rpc_ip IP[:PORT]` / `--rpc_port PORT`, or by
  `--rpc-url`.
- The output is the node's whole reply as pretty JSON (`{"result": {...}}`),
  as rippled prints it.
- A parameter error (wrong count, malformed account) prints rippled's error
  object (`error`, `error_code`, `error_message`, `rpc`) and nothing is sent.

Exit codes follow the rest of quaxar, not rippled: 0 success, 1 error result
or node unreachable, 2 parameter error. (rippled exits with the error code
for parameter errors and 0 for server-side errors.)

A word that is neither a quaxar command nor an RPC method is an unknown
command: the CLI suggests close matches from the command list and exits 2.

## Examples

```bash
quaxar health; echo $?
quaxar status --watch
quaxar --json status | jq .info.server_state
quaxar account rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh
quaxar account lines rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh --limit 50
quaxar ledger 95000000 --transactions
quaxar tx 495A9446FCFAF6ABFECC3DDABB9DB6EF132B0A3AE581F9F73700E46AC979428A
quaxar amendments vote fixAMMv1_3 accept
quaxar logs -f
quaxar rpc ledger '{"ledger_index":"validated"}'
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

