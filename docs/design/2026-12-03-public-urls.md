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
3. **CLI**: `quaxar public-url start|status|stop|release|login|logout` (and
   `quaxar login`), which calls the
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
  or world readable, a symlink, or owned by another user.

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
  never rewritten. The file is opened with `O_NOFOLLOW` and checked on the
  open handle (`fstat`: regular file, owner is the effective uid, no group
  or other bits), so the file read is the file checked. New keys are written to a private temp file (mode 0600,
  `create_new`) and hard-linked into place, so an existing file is never
  replaced.
- The node always sends `?key=` and, when it requests one, `&name=`. A node
  with no configured name keeps sending `name: null` on reconnect.
- Relay error codes `name_taken` (when a name was requested), `name_invalid`,
  `name_reserved`, `bad_signature` and `version` stop the client with
  `state: "error"`; others (`rate_limited`, unknown) reconnect with backoff
  1, 2, 4 … 60 s, ±20 % jitter, reset after a successful `ready`.
- Liveness: the node sends `{"type":"ping"}` every 30 s (the relay answers
  `pong` by auto-response). Any frame from the relay (its pings, pongs,
  traffic) resets a 90 s silence timer; when it runs out the node drops the
  connection and reconnects. A ping is skipped when the outbound queue is
  full.
- Request methods `GET`, `POST`, `OPTIONS` only (else 405); `path` must be an
  origin-form target (`/…`, not `//…`, ≤ 2048 bytes; else 400); a body that
  is not base64 is 400. At most 32 allow-listed headers, values ≤ 4 KiB; the
  router sees `Host: <name>.quaxar.xyz`. Response headers passed back:
  `content-type` and `etag` only.
- Node → relay size: response bodies over 2 MiB (~2.7 MiB of base64) are
  answered 502, a node WebSocket message over 2 MiB closes that stream with
  1009, and a node WebSocket message whose frame would exceed
  8 MiB − 64 KiB closes that stream with 1009, so the node never sends a
  frame that makes the relay close the tunnel. Relay frames over 4 MiB are
  ignored (logged at debug).
- Client WebSocket messages queued towards the node: 32 per stream and 64 MiB
  across streams; a client over either is closed with 1008. A queued
  message gives its bytes back when it is dropped (written, or discarded
  with a killed stream), so the 64 MiB count cannot leak.
- Frames queued towards the relay: at most 1024 frames and 32 MiB not yet
  written. A frame is charged when queued and released once the writer has
  sent it (or when it is dropped unsent). A response that does not fit is
  answered 503 (that small frame is charged too, and dropped with a debug
  log if even it does not fit); a node WebSocket message that does not fit
  closes the stream with 1013. Session frames (ping, pong, release, close)
  are charged but never refused. Producing a response and queueing it share
  the 30 s request deadline: a stalled writer ends the request (504 if the
  queue has room, else dropped) instead of holding the stream forever.
- `ws_reject` status is the router's 4xx/5xx, 503 at the stream cap, 504 if
  the upgrade takes over 30 s; anything else becomes 502.
- `public_url` RPC: `action` defaults to `status`; `name` is accepted with
  `start` only. `release` returns the status plus `released: bool`; when the
  node is not online it connects once (up to 3 attempts) just to release.
  `connected_since` is Unix seconds. A name passed to `start` is not written
  to the config; it lasts until restart.
- Account link (`link.rs`, addendum below): `public_url` actions `login`,
  `login_status`, `logout`. The relay HTTPS base is the relay URL's host and
  port with `https` (`https://tunnel.quaxar.xyz` by default). Requests are
  HTTP/1.1 over hyper + rustls (webpki roots, verification on), 10 s for the
  whole call, response body capped at 64 KiB, parsed with serde into typed
  structs (`link_code` must decode to 32 bytes, `user_code` must match
  `XXXX-XXXX` over `BCDFGHJKLMNPQRSTVWXZ`, `url` must be `https://`,
  `expires_in` 1-3600, `interval` clamped to 1-60, poll `status` one of the
  four values; unknown extra fields are ignored). Plain `http://` only
  follows from a loopback `ws://` relay (test builds).
- `login` returns `{user_code, url, expires_in}` and keeps `link_code` in
  the controller only (not in any RPC output or `Debug`). A second `login`
  while a link is still pending returns the same code without a new
  `link/start`. The node polls `/v1/link/poll` every `interval` s until
  `linked`, `expired` or `denied`, a local expiry, or a terminal error (an
  HTTP 4xx other than 408/429, or a malformed answer); network errors, 5xx
  and 429 are retried at the next interval and shown in `last_error`. An
  unmasked email from the relay is masked by the node (`a***@domain`).
- `login_status`: `{login, email, url, user_code, expires_at, last_error}`;
  `status` gains `login` (same states) and `relay`. The login state is
  in memory only: after a restart it reads `none` until the next `login`
  (the link at the relay is unaffected).
- `logout` posts the signed `/v1/link/remove` and expects an empty body or a
  JSON object; it cancels a pending login. On failure a linked state is
  kept with `last_error` set.
- Relay errors `login_required` and `name_limit` are terminal like
  `name_taken` for a requested name (`state: "error"`, `last_error` carries
  the relay message).
- HTTP errors from the link endpoints: the node reads `error` (or `code`)
  and `message` from a JSON body when present, else reports the HTTP status.


## Accounts, dashboard and API tokens (addendum, 2026-12-04)

Random names stay free and need no account. **Custom names need a quaxar
account**: a Google sign-in, linked to the node's public URL key. The same
account gets a dashboard and API tokens with usage tiers (like Bithomp's
`x-bithomp-token`).

### Dashboard

`https://dashboard.quaxar.xyz` is served by the Worker itself (the name is
reserved, so no tunnel can take it). Pages: sign in, overview (linked nodes,
their names and status), API tokens (create, name, revoke; the secret is shown
once), usage (requests per day per token for the last 30 days), plan (current
tier, "request an upgrade" form with a reason), link-a-node approval page, and
an admin page (only for emails in `ADMIN_EMAILS`) listing upgrade requests
with approve/deny and a way to suspend an account.

### Google sign-in

OpenID Connect authorization code flow with PKCE (S256), `state` and `nonce`,
scopes `openid email profile`, redirect URI
`https://dashboard.quaxar.xyz/auth/callback`. The Worker exchanges the code at
Google's token endpoint and verifies the ID token signature against Google's
JWKS (RS256, cached by `kid`), `iss` (`https://accounts.google.com` or
`accounts.google.com`), `aud` = client id, `exp`, `nonce`, and
`email_verified = true`. The account key is the Google `sub`, not the email.
`GOOGLE_CLIENT_ID` is a var; `GOOGLE_CLIENT_SECRET` and `SESSION_SECRET` are
Worker secrets.

Sessions: random 32-byte id, only its SHA-256 stored, 30-day expiry, cookie
`__Host-qx_session` (`Secure; HttpOnly; SameSite=Lax; Path=/`, no `Domain`,
so sibling `<name>.quaxar.xyz` hosts can neither read nor set it). Every
state-changing request is a POST with a CSRF token bound to the session and
a same-origin `Origin` check. Pages send `Content-Security-Policy` with
`default-src 'self'`, no inline script, `frame-ancestors 'none'`. Sign-out
deletes the session row.

### Linking a node (device flow, used by the CLI)

1. `quaxar public-url login` calls the admin-only `public_url` RPC with
   `{"action":"login"}`. The node posts to
   `https://tunnel.quaxar.xyz/v1/link/start`
   `{"public_key":"<b64url>","timestamp":<unix s>,"signature":"<b64url>"}`,
   signed over `quaxar-link-v1:<public_key>:<timestamp>` (timestamp within
   300 s of the relay clock).
2. The relay answers `{"link_code":"<secret, 32 bytes b64url>","user_code":"ABCD-EFGH","url":"https://dashboard.quaxar.xyz/link?code=ABCD-EFGH","expires_in":600,"interval":5}`.
   `user_code` uses `BCDFGHJKLMNPQRSTVWXZ` (no vowels, no 0/O/1/I).
3. The CLI prints the URL and the code. The user opens it, signs in with
   Google, sees the node's key fingerprint (first 8 characters of the public
   key) and the code, and presses Approve (POST with CSRF).
4. The node polls `POST /v1/link/poll {"link_code":"..."}` every `interval`
   s: `{"status":"pending"}`, `{"status":"linked","email":"a***@gmail.com"}`
   (masked), `{"status":"expired"}` or `{"status":"denied"}`. The RPC action
   `login_status` returns the latest state; the CLI polls it.
5. `public_url {"action":"logout"}` posts a signed
   `/v1/link/remove` (same signature scheme, message
   `quaxar-unlink-v1:<public_key>:<timestamp>`) and the dashboard can also
   unlink a node.

Limits: a link code is single-use and expires after 10 minutes; at most 5
wrong user codes per session per hour; at most 10 link starts per IP per
hour; at most 10 linked keys per account (more on request).

### Custom names

A hello asking for a custom name from a key that is not linked to an active
account gets `{"type":"error","code":"login_required","message":"custom names need a quaxar account: run quaxar public-url login"}`
and close 1008. `login_required` is terminal for the node client (it stops
and reports it, like `name_taken`). Random names are unchanged. An account can
hold at most 3 custom names on the free plan (`name_limit` error code beyond
that). Suspending an account takes its custom names offline (404) until
unsuspended; the names stay reserved for it.

### API tokens and tiers

Clients may send `x-quaxar-token: <token>` (or `Authorization: Bearer
<token>`) on requests to any `<name>.quaxar.xyz`. The relay consumes the
header and never forwards it to the node. Tokens are `qx_` + 32 random bytes
base64url, stored as SHA-256 only, scoped to the account, revocable.

| Tier | Requests/s per token | Requests/day per token | Price |
|---|---|---|---|
| anonymous (no token) | 10 per client IP per name | none (subject to name limits) | free |
| free (signed in) | 20 | 50,000 | free |
| standard | 50 | 1,000,000 | on request |
| pro | 200 | 10,000,000 | on request |

An invalid or revoked token gets 401; an over-quota token 429 with
`Retry-After` and `x-quaxar-quota-*` headers. Upgrades are requests that an
admin approves on the admin page; there is no payment integration.
Per-name limits from the earlier section still apply on top.
