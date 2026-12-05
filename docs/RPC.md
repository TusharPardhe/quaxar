# RPC API

quaxar serves the XRP Ledger JSON-RPC API over the HTTP and WebSocket ports
in `[server]`. Method names and result shapes follow rippled. quaxar is beta,
so clients should check for the fields they need and pin the quaxar version
they have tested against.

## Calling RPC

```bash
curl -fsS http://127.0.0.1:5005 \
  -H 'Content-Type: application/json' \
  -d '{"method":"server_info","params":[{}]}'

quaxar rpc server_info --raw
quaxar rpc ledger '{"ledger_index":"validated"}'
```

HTTP requests put one parameter object in `params: [{}]`. The CLI accepts a
JSON object or array. The repository `quaxar.cfg` serves HTTP on
`127.0.0.1:5005` and WebSocket on `127.0.0.1:6006`. Use WebSocket for
`subscribe` and `unsubscribe`.

### Batches and request limits

A request body or WebSocket message may be at most 1,000,000 bytes. A larger
HTTP body gets HTTP 400. A larger WebSocket message closes the connection with
code 1009 and no reply. A WebSocket message that is not a JSON object gets
`{"type":"error","error":"jsonInvalid","value":...}`, where `value` holds at
most the first 256 bytes of the message.

`POST /` with `"method": "batch"` runs each entry of `params` as a request,
as rippled does. Each entry carries its own `method` and fields:

```json
{"method":"batch","params":[{"method":"ping"},{"method":"server_info"}]}
```

quaxar also accepts `POST /v2/batch` with a JSON array of ordinary JSON-RPC
requests. Either form holds at most 100 entries, for admin clients too; a
larger batch gets HTTP 400 `Batch has too many entries`. A batch stops at the
first entry the client is too loaded to serve, so the reply can hold fewer
entries than the request.

A request rejected before it runs is charged to the client's resource
balance: a body that does not parse, a malformed or oversized batch, a batch
entry that is not an object, and an invalid `api_version`. A client that
keeps sending them is refused (HTTP 503) or disconnected (WebSocket close
code 1008). Admin clients are not charged.

## Access roles

Each request gets the user or admin role from its port's `admin`,
`admin_user`/`admin_password` and `secure_gateway` settings and the client
address. A user-role call to an admin method returns `noPermission`. Never
expose admin methods to untrusted clients: keep `admin = 127.0.0.1`, bind or
firewall the port, and use an SSH tunnel for remote administration.

## Methods

These are the methods the server dispatches, with the role each requires.

### Server and operations

| User | Admin |
|------|-------|
| `ping`, `server_info`, `server_state`, `server_definitions`, `version`, `random`, `fee`, `manifest`, `wallet_propose`, `subscribe`, `unsubscribe` | `connect`, `peers`, `stop`, `get_counts`, `print`, `consensus_info`, `fetch_info`, `blacklist`, `log_level`, `logrotate`, `can_delete`, `ledger_cleaner`, `export_snapshot`, `snapshot_status`, `peer_reservations_add`, `peer_reservations_del`, `peer_reservations_list` |

`logrotate` returns success without rotating anything. `log_rotate` is
registered as a name but is not dispatched. The CLI command is
`quaxar log-rotate`.

### Ledgers and transactions

| User | Admin |
|------|-------|
| `ledger`, `ledger_closed`, `ledger_current`, `ledger_entry`, `ledger_data`, `ledger_header`, `tx`, `transaction_entry`, `tx_history`, `submit`, `submit_multisigned`, `simulate`, `sign`, `sign_for` | `ledger_accept` (standalone mode only), `ledger_request` |

Non-admin `sign`, `sign_for`, and `submit` with a secret need
`[signing_support]` (see [CONFIGURATION.md](CONFIGURATION.md#signing_support)).

### Accounts, paths, books and objects (user)

`account_info`, `account_lines`, `account_tx`, `account_channels`,
`account_currencies`, `account_nfts`, `account_objects`, `account_offers`,
`gateway_balances`, `deposit_authorized`, `book_offers`,
`book_changes`, `path_find`, `ripple_path_find`, `no_ripple_check`,
`noripple_check`, `nft_buy_offers`, `nft_sell_offers`, `amm_info`,
`vault_info`, `get_aggregate_price`, `channel_authorize`, `channel_verify`.

`owner_info` is deprecated and admin-only (as in rippled 3.5.0). Use
`account_objects` instead.

### Validators, amendments and relay

| User | Admin |
|------|-------|
| `tx_reduce_relay` | `validator_info`, `validators`, `validator_list_sites`, `unl_list`, `feature`, `validation_create` |

## Common requests

### Server and sync state

```json
{"method":"server_info","params":[{}]}
```

Useful fields: `server_state`, `validated_ledger`, `complete_ledgers`,
`peers`, `pubkey_validator`, `validator_list`, `load` and `fetch_pack`.

`server_state` is the operating mode: `disconnected`, `connected`, `syncing`,
`tracking`, `full`, or `proposing` on a validator. It is a point-in-time
value. `disconnected` means the peer count is below `[network_quorum]`; peers
may still be connected and serving ledger data. On an empty database the node
can briefly report a small bootstrap `closed_ledger` until it installs a
network ledger, so do not compare that sequence with the network yet.

```json
{"method":"fetch_info","params":[{}]}
```

`fetch_info` (admin) reports the ledger-acquisition phase, the ledgers it is
tracking, per-hash acquisition sessions, completion and cancellation counters,
and the last recovery decision. Pair it with `get_counts` when diagnosing
cache or node-store behaviour. Ending a session does not discard the SHAMap
nodes it fetched: verified nodes stay in the shared cache and node store.

To judge readiness, sample `server_info`, `ledger_closed` and `fetch_info`
over several ledger closes and confirm that the closed and validated ledgers
advance together.

### Account lookup

```json
{
  "method": "account_info",
  "params": [{
    "account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
    "ledger_index": "validated"
  }]
}
```

### Paging `account_currencies` and `noripple_check`

Both methods page the account's owner directory with `limit` and `marker`, as
`account_lines` does (rippled 3.5.0). Follow `marker` until a response has
none, passing it back unchanged. To page consistently, request a validated
ledger and pass its `ledger_index` or `ledger_hash` with each `marker`.

- `account_currencies`: `limit` counts owner directory entries, not
  currencies. The default and maximum are 10,000 (no maximum for admin). A
  page can hold zero to `limit` currencies, and a currency can repeat across
  pages, so merge the pages.
- `noripple_check`: `limit` (default 300, at most 400) counts problems. One
  request inspects at most 10,000 owner directory entries. The account-level
  default ripple problem is reported on the first page only. With
  `transactions`, each page numbers its suggested transactions from the
  account's current `Sequence`.

A `marker` that does not parse, or whose page does not hold its entry,
returns `invalidParams`. A walk of at most 400 entries is charged as a medium
request, a longer one as heavy.

### Snapshot export

`export_snapshot` (admin) starts a background export:

```json
{
  "method": "export_snapshot",
  "params": [{"output":"/var/lib/quaxar/snapshots/bootstrap.xrpls"}]
}
```

Only one export runs at a time. Poll it with:

```json
{"method":"snapshot_status","params":[{}]}
```

`state` is `idle`, `running`, `completed` or `failed`. A completed result has
the output path, ledger sequence and file size; a failed result has an error.
The status is kept in memory and resets to `idle` when the node restarts.

### Log level

```json
{"method":"log_level","params":[{"severity":"debug"}]}
{"method":"log_level","params":[{"severity":"debug","partition":"consensus"}]}
```

Without `severity` the call returns `{"levels": {}}`: the current levels are
not reported yet. Set the level back after diagnostics.

## Errors

An RPC error comes back inside `result` with `status: "error"`, a symbolic
`error`, a numeric `error_code` and an `error_message`. An HTTP success
status does not mean the call succeeded.

```json
{
  "result": {
    "error": "noPermission",
    "error_code": 6,
    "error_message": "You don't have permission for this command.",
    "status": "error"
  }
}
```

Branch on `result.status` and the symbolic `error`, not on the message text.
