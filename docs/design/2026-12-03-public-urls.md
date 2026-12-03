# Public URLs for nodes (`<name>.quaxar.xyz`)

- Date: 2026-12-03
- Status: implemented (node side); relay in `infra/tunnel-worker/`

A node operator can give their node's public JSON-RPC and WebSocket API a URL
like `https://brave-otter-42.quaxar.xyz` without opening ports, with a TLS
certificate, and with no admin access ever reachable through it.

## Parts

1. **Relay**: a Cloudflare Worker (`infra/tunnel-worker/`) on the route
   `*.quaxar.xyz/*`, with Durable Objects:
   - `Registry` (one instance, `idFromName("registry")`): owns names.
   - `Tunnel` (one per name, `idFromName(name)`): holds the node's WebSocket
     (hibernation API) and forwards client traffic to it.
2. **Node client**: inside the quaxar server process
   (`xrpld/server/src/tunnel/`). It dials the relay, and serves forwarded
   traffic through a dedicated RPC port policy that can never be admin.
3. **CLI**: `quaxar public-url start|status|stop|release`, which calls the
   admin-only `public_url` RPC on the local node. `[public_url]` in the config
   starts it at boot.

## Names

- Format: `^[a-z0-9]([a-z0-9-]{1,30}[a-z0-9])$` (3 to 32 characters), no `--`.
- Reserved (refused): `www tunnel api app admin dashboard docs status mail
  smtp imap ftp ns ns1 ns2 cdn static assets blog support help login auth
  account accounts wallet billing security abuse root test localhost
  validator validators node nodes rpc ws wss`, and any name containing
  `quaxar`, `ripple`, `xrpl`, `xrp-ledger`, `official`.
- **Random**: when the node asks for no name, it gets
  `<adjective>-<noun>-<2 digits>` (word lists in the Worker), retried until free.
- **Custom, first come first served**: the first key to claim a free name owns
  it. Another key asking for it gets `name_taken`.
- One name per key. Claiming a different name releases the old one.
- A name whose owner has not connected for 30 days is released.
- At most 5 new keys may register per source IP per 24 hours (stops squatting
  by generating keys).
- `release` frees the name at once.

## Identity

The node keeps an Ed25519 key in `[database_path]/public_url.key`
(created with mode 0600, never overwritten, 32-byte seed, hex). The public key
(raw 32 bytes, base64url without padding) is the owner of the name. The key is
separate from the node identity and validator keys, so leaking it can at worst
let someone take over the URL, not the node.

## Control protocol (node to relay)

WebSocket `wss://tunnel.quaxar.xyz/v1/connect?key=<public key>&name=<name>`.
Text frames, JSON. The node verifies the relay's TLS certificate with the
webpki roots.

The query parameters are routing hints only (see "Connect routing" below):
`key` is the node's public key (base64url, the same string as
`public_key` in the hello) and is required when no name is requested;
`name` is the requested name and is omitted for a random name. The signed
hello stays authoritative: the relay refuses a hello whose `public_key` or
`name` differs from the URL.

1. Relay → node: `{"type":"challenge","nonce":"<base64url 32 bytes>"}`.
   If the URL already fails (invalid, reserved or blocked `name`, missing or
   malformed `key`), the relay sends the `error` frame of step 3 instead of a
   challenge and closes, so the node must accept an `error` as the first frame.
2. Node → relay, within 10 s:
   `{"type":"hello","version":1,"public_key":"<b64url>","name":"<name or null>","signature":"<b64url>"}`
   where the Ed25519 signature is over the UTF-8 bytes
   `quaxar-public-url-v1:<nonce>:<name or empty>`.
3. Relay → node: `{"type":"ready","name":"brave-otter-42","url":"https://brave-otter-42.quaxar.xyz"}`
   or `{"type":"error","code":"name_taken|name_invalid|name_reserved|bad_signature|rate_limited|version","message":"..."}`
   and close.
4. Node → relay: `{"type":"release"}` frees the name and closes.

A new hello for a name that already has a live connection replaces the old
connection (the same key reconnecting after a network change). The old
socket is closed with code 1000.

`"name": null` means "the name this key already owns, or a new random name
if it owns none", so a node without a configured name keeps its random name
across restarts.

Ping: the relay sends `{"type":"ping"}` every 30 s; the node answers
`{"type":"pong"}`. The node may also send `{"type":"ping"}` at any time; the
relay answers `{"type":"pong"}` (without waking its Durable Object). The node
reconnects with backoff 1, 2, 4 … 60 s on any drop.

Closes from the relay: invalid JSON, a binary frame, a frame over 8 MiB, or
a second hello on the same connection → close 1008. No valid hello within
10 s → close 1008 with no `error` frame. After an `error` frame → close 1008.
`release`, replacement, or this key claiming another name elsewhere → 1000.

### Connect routing (relay implementation)

A WebSocket cannot move between Durable Objects, so the connection has to
land on the `Tunnel` DO of the final name before the hello arrives. The
Worker therefore routes on the URL:

- `name` given: the Worker checks it (format, reserved, block list) and
  forwards to `Tunnel(name)`.
- no `name`: the Worker asks `Registry.candidateFor(key)`, which returns the
  name the key owns, or picks a free random name and holds it for that key
  for 60 s (at most 20 holds per source IP, 10 000 in total). Holds do not
  change ownership and do not count as a key registration.

The `Tunnel` DO sends the challenge, checks the hello (version, URL match,
Ed25519 signature over its own nonce), and only then calls
`Registry.claim`, which enforces first come first served, one name per key,
the 30-day expiry and the 5-new-keys-per-IP limit, atomically. If the claim
released an older name of the same key, the old `Tunnel` DO closes that
connection. In the rare case where a key asked for no name but claimed a
different name between `candidateFor` and its hello, the relay answers
`name_taken`; a node that asked for no name should treat that as retryable.

## Traffic protocol (over the same WebSocket)

Each client request or client WebSocket is a stream with a relay-chosen
`id` (u32).

HTTP:
- relay → node `{"type":"request","id":7,"method":"POST","path":"/","headers":[["content-type","application/json"]],"client_ip":"203.0.113.9","body":"<base64>"}`
- node → relay `{"type":"response","id":7,"status":200,"headers":[["content-type","application/json"]],"body":"<base64>"}`

WebSocket (client opened `wss://<name>.quaxar.xyz/`):
- relay → node `{"type":"ws_open","id":8,"path":"/","headers":[...],"client_ip":"..."}`
- node → relay `{"type":"ws_accept","id":8}` or `{"type":"ws_reject","id":8,"status":403}`
- both ways `{"type":"ws_message","id":8,"text":"..."}` (text only; binary dropped)
- both ways `{"type":"ws_close","id":8,"code":1000}`

## Security rules

Node side (these are the ones that protect the operator's machine):

- Forwarded traffic never touches a TCP port on the node. It is served
  in-process through a dedicated `RpcServerPortPolicy` named `public_url`
  with **no admin nets, no admin user/password, no secure_gateway nets**.
  So every forwarded request has role Guest, whatever `admin =` the
  operator's own ports use (including `admin = 0.0.0.0`). Admin methods
  (`stop`, `connect`, `peer_reservations_*`, `feature` votes, `log_level`,
  `public_url` itself, …) answer `forbidden`, exactly as on a public port.
- The remote address the node sees is `client_ip` from the frame (the relay
  copies `CF-Connecting-IP`), used for resource charging only. A frame
  without a valid IP uses `0.0.0.0` charged as one shared client.
- Only these headers are passed into the node: `content-type`, `accept`,
  `user-agent`, `origin`, `sec-websocket-protocol`. Never `authorization`,
  `x-forwarded-for`, `x-user`, `forwarded`.
- Caps: request body 1 MiB, WebSocket message 1 MiB, 256 concurrent streams,
  30 s per HTTP request, 256 KiB per relay frame chunk is not used (whole
  bodies only, within the caps). Over a cap: the stream gets a 413 or close
  1009, the tunnel stays up.
- Only the server's own JSON-RPC/WebSocket router is reachable. No peer port,
  no files, no shell, no other local service.
- `public_url` RPC (start/stop/status/release) is admin-only and is never
  reachable through the tunnel (tunnel role is Guest).
- The key file is created 0600 and the node refuses a key file that is group
  or world readable.

Relay side:

- Ed25519 verification of the hello over a fresh random nonce (no replay).
- Client requests: only `GET`, `POST`, `OPTIONS`; body over 1 MiB → 413;
  30 s timeout → 504; no tunnel → 502 with a plain message.
- Per-name rate limit 50 requests/s and 200 concurrent WebSockets; per client
  IP 20 requests/s per name. Over → 429.
- Responses: `Set-Cookie` removed; added
  `Content-Security-Policy: default-src 'none'; sandbox`,
  `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`,
  `Access-Control-Allow-Origin: *` (it is a public API).
- Apex `quaxar.xyz` is never handled by the Worker (the route is
  `*.quaxar.xyz/*`). `www`, every other reserved or invalid name, names on
  the admin block list (`BLOCKED_NAMES`) and hosts deeper than one label
  (`a.b.quaxar.xyz`) get a 404 from the Worker and are never proxied.
- Relay details: `OPTIONS` is answered by the Worker (CORS preflight,
  never forwarded). Responses also get `Cache-Control: no-store`, and
  hop-by-hop, `Content-Length` and `Content-Encoding` headers from the node
  are dropped. A `response` frame is ignored unless `id` is an open stream,
  `status` is an integer 100-599, `headers` is an array of string pairs and
  `body` is valid base64 of at most 8 MiB; a 1xx status becomes 502.
  `ws_reject` status must be 400-599 (else 403). `ws_open` waits 10 s for
  `ws_accept`/`ws_reject` (then 504 and a `ws_close` to the node). Only
  `ws_open` carries `sec-websocket-protocol`; the relay does not negotiate
  a subprotocol on the client's 101. At most 256 HTTP requests in flight
  per name (else 429).

## Node implementation notes

Code: `xrpld/server/src/tunnel/` (`protocol.rs` frames and name/relay rules,
`key.rs`, `config.rs`, `client.rs` relay connection, `serve.rs` forwarded
streams, `mod.rs` controller and `public_url` RPC). Admin exclusion:
`tunnel::public_url_policy()` builds a `ServerAuthConfig` equal to
`ServerAuthConfig::default()` (asserted in `public_url_router`), so
`auth::is_admin` is false for every remote address and `request_role`
yields Guest, or Forbid for `Role::Admin` methods. `public_url` is
registered `Role::Admin` in `rpc::commands::server_handler`.

Details and deviations:

- Relay URL: only `wss://`. `ws://` to a loopback host is accepted by test
  builds only (`RelayUrl::parse_loopback_for_tests`); production code has no
  path to it. URLs with credentials are refused.
- `[public_url]` keys: `enabled`, `name`, `relay`, `key_file`. Unknown keys
  and bad values fail startup. A key file that is group/world readable, a
  symlink, or not a 64-hex-digit seed fails startup (when enabled) and is
  never rewritten. New keys are written to a private temp file (mode 0600,
  `create_new`) and hard-linked into place, so an existing file is never
  replaced.
- The node always sends `?key=` and, when it requests one, `&name=`. A node
  with no configured name keeps sending `name: null` on reconnect.
- Relay error codes `name_taken` (when a name was requested), `name_invalid`,
  `name_reserved`, `bad_signature` and `version` stop the client with
  `state: "error"`; others (`rate_limited`, unknown) reconnect with backoff
  1, 2, 4 … 60 s, ±20 % jitter, reset after a successful `ready`.
- Liveness: no frame from the relay for 90 s (three missed pings) drops the
  connection and reconnects. The node does not send its own pings.
- Request methods `GET`, `POST`, `OPTIONS` only (else 405); `path` must be an
  origin-form target (`/…`, not `//…`, ≤ 2048 bytes; else 400); a body that
  is not base64 is 400. At most 32 allow-listed headers, values ≤ 4 KiB; the
  router sees `Host: <name>.quaxar.xyz`. Response headers passed back:
  `content-type` and `etag` only.
- Node → relay size: response bodies over 6 MiB (8 MiB of base64) are
  answered 502, and a node WebSocket message whose frame would exceed
  8 MiB − 64 KiB closes that stream with 1009, so the node never sends a
  frame that makes the relay close the tunnel. Relay frames over 4 MiB are
  ignored (logged at debug).
- Client WebSocket messages queued towards the node: 32 per stream and 64 MiB
  across streams; a client over either is closed with 1008.
- `ws_reject` status is the router's 4xx/5xx, 503 at the stream cap, 504 if
  the upgrade takes over 30 s; anything else becomes 502.
- `public_url` RPC: `action` defaults to `status`; `name` is accepted with
  `start` only. `release` returns the status plus `released: bool`; when the
  node is not online it connects once (up to 3 attempts) just to release.
  `connected_since` is Unix seconds. A name passed to `start` is not written
  to the config; it lasts until restart.

