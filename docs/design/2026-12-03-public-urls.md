# Public URLs for nodes (`<name>.quaxar.xyz`)

- Date: 2026-12-03
- Status: implemented (node: `xrpld/server/src/tunnel/`, relay: `infra/tunnel-worker/`)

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
  `quaxar`, `ripple`, `xrpl`, `xrp-ledger`, `official`, `dashboard`,
  `login`, `signin`, `sign-in`, `google`, `wallet`, `support`, `admin`,
  `verify`, `secure`.
- `api` is the hosted API name (see "Hosted API"): only node keys listed in
  the Worker var `OPERATOR_KEYS` may claim it; for every other key it stays
  `name_reserved`.
- Look-alikes of `quaxar` are reserved too: a name is refused if the whole
  name, the name without hyphens, or any hyphen-separated part of it is
  within Damerau-Levenshtein distance 2 of `quaxar` (`quasar`, `qu-axar`,
  `my-quaxor`). Added by the 2026-12 audit (L6).
- **Random**: when the node asks for no name, it gets
  `<adjective>-<noun>-<2 digits>` (word lists in the Worker), retried until free.
- **Custom, first come first served**: the first key to claim a free name owns
  it. Another key asking for it gets `name_taken`.
- One name per key. Claiming a different name releases the old one.
- A name whose owner has not connected for 30 days is released.
- At most 5 new keys may register per source address per 24 hours (stops
  squatting by generating keys). "Per source address" means per rate key,
  see "Rate keys" below.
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
`public_key` in the hello) and is **required on every connect** (since the
2026-12 audit, M3; the node client always sent it); `name` is the requested
name and is omitted for a random name. The signed hello stays
authoritative: the relay refuses a hello whose `public_key` or `name`
differs from the URL.

1. Relay → node: `{"type":"challenge","nonce":"<base64url 32 bytes>"}`.
   If the URL already fails (invalid, reserved or blocked `name`, missing or
   malformed `key`), the relay sends the `error` frame of step 3 instead of a
   challenge and closes, so the node must accept an `error` as the first frame.
   The same happens with `name_taken` when the name has a live owner (stored
   owner key, seen within 30 days) and `key` is a different key: the relay
   refuses before it accepts the socket, so other keys cannot fill the
   name's pending slots. Too many connects from one address
   (`rate_limited` first frame, see "Rate keys") are refused the same way.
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
  for 60 s (at most 20 holds per rate key, 10 000 in total; one rate key
  never gets more than 1% of the total). Holds do not change ownership, do
  not count as a key registration and are never written to storage: they
  live in the Registry's memory, and `claim` checks again that the name is
  free. A hold lost to a restart only costs a retryable `name_taken`.

Pending connections (challenge sent, no verified hello yet) are capped per
name at 32 in total and 2 per rate key; beyond that the upgrade gets HTTP
429 with `Retry-After: 10`. The 10 s hello deadline is a Durable Object
alarm, rewritten only when it would move earlier.

The `Tunnel` DO sends the challenge, checks the hello (version, URL match,
Ed25519 signature over its own nonce), and only then calls
`Registry.claim`, which enforces first come first served, one name per key,
the 30-day expiry and the 5-new-keys-per-IP limit, atomically. If the claim
released an older name of the same key, the old `Tunnel` DO closes that
connection. In the rare case where a key asked for no name but claimed a
different name between `candidateFor` and its hello, the relay answers
`name_taken`; a node that asked for no name should treat that as retryable.

### Rate keys

Every per-address limit (new keys per day, random-name holds, pending
connections, link starts and pending links, anonymous requests per name,
the Worker's edge limiter) is keyed by the *rate key* of
`CF-Connecting-IP`: an IPv4 address as is, an IPv6 address as its /64
(`2001:db8:1:2::/64`), an IPv4-mapped IPv6 address (`::ffff:192.0.2.1`)
as the IPv4 address. A host can use any address of its /64, so per-address
limits on full IPv6 addresses would be free to bypass. `client_ip` sent to
the node stays the full address.

Before any Durable Object call, the Worker limits `/v1/connect` and
`/v1/link/*` to 10 requests per 10 s per rate key in each isolate's memory
(approximate: per isolate and per location). Over it, connect gets a
`rate_limited` error frame and link endpoints a 429 `rate_limited`.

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
- Per-name rate limit 100 requests/s and 200 concurrent client WebSockets,
  sized to measured node capacity on 2026-12-04 (about 500 heavy or 2,200
  light read requests/s on 4 cores; public traffic for one name may use at
  most ~20% of heavy capacity; see the relay README, "Capacity"). Before:
  500 and 1,000 (2026-12 pricing update), 50 and 200 originally. Per client
  IP 5 requests/s per name (10 before the capacity update, 20 before the
  accounts addendum). These are the fair-use limits of every self-hosted
  name; API keys do not change them (keys only apply on `api.quaxar.xyz`,
  see "Hosted API: API keys and plans"). Over → 429.
- Responses: only these node headers reach the client: `content-type`,
  `etag`, `cache-control` (then replaced by `no-store`), `last-modified`,
  `vary`, `retry-after`. Everything else (`Set-Cookie`, `Clear-Site-Data`,
  `Link`, `Refresh`, `Location`, ...) is dropped (allow-list since the
  2026-12 audit, L1; it was a block list). Added:
  `Content-Security-Policy: default-src 'none'; sandbox`,
  `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`,
  `Access-Control-Allow-Origin: *` (it is a public API).
- Per-IP limits are per rate key (IPv4, or IPv6 /64), see "Rate keys".
- Apex `quaxar.xyz` is never handled by the Worker (the route is
  `*.quaxar.xyz/*`). `www`, every other reserved or invalid name, names on
  the admin block list (`BLOCKED_NAMES`) and hosts deeper than one label
  (`a.b.quaxar.xyz`) get a 404 from the Worker and are never proxied.
- Relay details: `OPTIONS` is answered by the Worker (CORS preflight,
  never forwarded). Responses also get `Cache-Control: no-store`; hop-by-hop,
  `Content-Length` and `Content-Encoding` headers from the node are not on
  the allow-list either. A `response` frame is ignored unless `id` is an open stream,
  `status` is an integer 100-599, `headers` is an array of string pairs and
  `body` is valid base64 of at most 8 MiB; a 1xx status becomes 502.
  `ws_reject` status must be 400-599 (else 403). `ws_open` waits 10 s for
  `ws_accept`/`ws_reject` (then 504 and a `ws_close` to the node). Only
  `ws_open` carries `sec-websocket-protocol`; the relay does not negotiate
  a subprotocol on the client's 101. At most 128 HTTP requests in flight
  per name (else 429; 1,024 before the capacity update, 256 before the
  2026-12 pricing update; memory is the node's tightest resource). The node's
  own stream cap (`max_streams`, 256) still answers 503 above it.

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

## Accounts, dashboard and API keys (addendum, 2026-12-04; product model 2026-12-05)

The product model:

1. **Self-host is free forever.** Anyone can run a quaxar node on their own
   machine, and its public URL `<name>.quaxar.xyz` through the relay is free.
   Random names need no account. Custom names are free too and need a Google
   sign-in only so names cannot be squatted (first come first served stays).
   There are no tiers, prices or API keys on `<name>.quaxar.xyz`. Fair-use
   limits protect the relay: per name 100 requests/s, 200 client WebSockets,
   128 requests in flight; 5 requests/s per client IP per name. Per account:
   3 custom names and 10 linked nodes, more on request (free, by email to
   team@quaxar.xyz).
2. **The hosted API is what costs money.** `https://api.quaxar.xyz`
   (JSON-RPC and WebSocket) is a quaxar-operated endpoint for people who do
   not want to run a node. It is the only place where API keys and the tiers
   apply. Keys are created on the dashboard. Free plan with a key, paid plans
   below, Enterprise on request. Requests without a key get 401 with a short
   JSON message pointing to the dashboard.
3. **How `api.quaxar.xyz` is served:** through the same relay, by
   quaxar-operated nodes connected as tunnels under the reserved name `api`.
   See "Hosted API" below.

(Before 2026-12-05, API tokens worked on every `<name>.quaxar.xyz` and the
tier also set the custom-name and linked-node limits. The UI now says "API
key"; the `qx_` format, the `x-quaxar-token` header and the code keep the
name "token".)

### Dashboard

`https://dashboard.quaxar.xyz` is served by the Worker itself (the name is
reserved, so no tunnel can take it). Signed out, `/` shows the two offers
side by side (Run your own node: free forever; Hosted API: with its live
status) and Google sign-in, explained as needed for custom names and API
keys only. Signed in, the header carries:

- Overview (`/`): a "Your nodes" summary (free: linked, online, custom names
  used) next to a "Hosted API" summary (plan, today's usage, keys, live
  status).
- Nodes (`/nodes`): linked nodes, their names and status, unlink; custom
  names used (x of 3); how to link another node and how to run one. No
  prices.
- API keys (`/keys`, for `api.quaxar.xyz`): create, name, revoke; the secret
  is shown once.
- Usage (`/usage`): hosted API requests per day per key for the last 30
  days. Self-hosted URLs are not metered.
- Pricing (`/pricing`, hosted API only): the free self-host row with the
  fair-use limits, the plan table with the current plan, a plan request form
  with a reason, a comparison with other XRPL API providers, and questions.
- Settings (`/settings`): account details, sign out, account deletion, and
  for admins (emails in `ADMIN_EMAILS` with `email_verified`) a link to
  `/settings/admin` (plan requests with approve/deny, suspend an account,
  set one account's custom-name limit). `/admin` redirects there after the
  same check.

`/tokens` and `/plan` redirect to `/keys` and `/pricing`. The link-a-node
approval page is `/link`. The dashboard uses the quaxar.xyz header (signed
out, the site's links; the site does not link the dashboard for now),
article column and footer.

While no operator node is connected, every page that shows the hosted API
says "Not live yet" and "Early access: the hosted API opens once our first
API node is online. Until then, run your own node for free." It reads the
status from `Tunnel("api").status()`.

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
3. The CLI prints the URL and the code. The user opens it and signs in with
   Google. The page shows the code and a **Continue** button (a POST with
   CSRF); only then does the relay look the code up and show the node's key
   fingerprint (first 8 characters of the public key), the code, where the
   link was started (rate key: IPv4 address or IPv6 /64, and the Cloudflare
   country of that request), when, and the warning "Only approve if you just
   ran `quaxar public-url login` on your own machine". The user presses
   Approve (POST with CSRF).
4. The node polls `POST /v1/link/poll {"link_code":"..."}` every `interval`
   s: `{"status":"pending"}`, `{"status":"linked","email":"a***@gmail.com"}`
   (masked), `{"status":"expired"}` or `{"status":"denied"}`. The RPC action
   `login_status` returns the latest state; the CLI polls it.
5. `public_url {"action":"logout"}` posts a signed
   `/v1/link/remove` (same signature scheme, message
   `quaxar-unlink-v1:<public_key>:<timestamp>`) and the dashboard can also
   unlink a node.

Limits: a link code is single-use and expires after 10 minutes; at most 5
wrong user codes per session per hour; at most 10 link starts per rate key
per hour and at most 100 pending link codes per rate key (1% of the 10 000
total); at most 10 linked keys per account (more on request).

Relay details (implementation, 2026-12-04):
- Errors from `/v1/link/*` are `{"error":"<code>","message":"..."}` with
  HTTP 400 `bad_request` or `stale_timestamp`, 401 `bad_signature`, 409
  `replayed`, 413 `bad_request` (body over 4 KiB), 429 `rate_limited`.
  Success bodies are exactly as above; `/v1/link/remove` answers
  `{"status":"unlinked"}` or `{"status":"not_linked"}`.
- A signed `start` or `remove` body is accepted once (its signature is
  remembered for 10 minutes); Ed25519 is deterministic, so a retry needs a
  new timestamp.
- After `linked` or `denied`, `poll` keeps returning that status until the
  code expires (then `expired`), so a lost poll answer can be retried.
- `GET /link?code=` never looks the code up and never counts anything, so a
  cross-site link cannot burn a user's attempts. The lookup happens on
  `POST /link/review` (and approve/deny), where an unknown code counts as a
  wrong code, so the page is not a guessing oracle. Wrong codes are also
  limited to 10 per account per hour.
- Approving a key that was linked to another account moves it; its custom
  name is detached from the old account and its live tunnel is dropped.
- A suspended account cannot unlink nodes or delete itself on the
  dashboard.
- Unlinking a key (CLI `logout`, dashboard, or account deletion) detaches
  its custom name from the account and drops the live tunnel. The name stays
  with the key (first come first served, 30-day expiry), but the next hello
  for it needs a linked account again (`login_required`), also when the node
  asks for `"name": null`.

### Custom names

A hello asking for a custom name from a key that is not linked to an active
account gets `{"type":"error","code":"login_required","message":"custom names need a quaxar account: run quaxar public-url login"}`
and close 1008. `login_required` is terminal for the node client (it stops
and reports it, like `name_taken`). Random names are unchanged. Custom names
are free: an account can hold at most 3, whatever its hosted API plan
(`name_limit` error code beyond that). An admin can raise or lower one
account's limit on the admin page (0 to 100; empty = the default). Suspending
an account takes its names offline (404) until unsuspended; the names stay
reserved for it.

Relay details (implementation): `name_limit` is
`{"type":"error","code":"name_limit","message":"custom names are free; an account can hold 3. Write to team@quaxar.xyz for more"}`
(the number is the account's limit; nodes match on the code only)
and close 1008. Names held before this addendum count as random. The `api`
name of an operator node is never a custom name: it needs no account and
does not count against any limit.

Suspension (since the 2026-12 audit, M2) is recorded in the `Registry`, on
names and on keys, not only on the account. Suspending an account suspends
every key linked to it and every name those keys hold (random names
included) plus the account's custom names. A hello from a suspended key,
or for a suspended name, gets
`{"type":"error","code":"login_required","message":"this name is suspended"}`
whatever account the key is linked to now, so relinking the key to another
Google account, or deleting the account, changes nothing. Suspending also
sends a `login_required` frame to the live node and closes it (1008).
A successful hello never lifts a suspension; only the admin's unsuspend
does, and it reverses exactly what that suspension did. Suspended names
never expire and are not freed by account deletion. (Before the audit the
hello for a custom name of a suspended account got
`this quaxar account is suspended`; that check is still there for an
account suspended without a Registry entry.)

### Hosted API: API keys and plans

Clients of `https://api.quaxar.xyz` send `x-quaxar-token: <key>` (or
`Authorization: Bearer <key>`). The relay consumes the header and never
forwards it to the node. Keys are `qx_` + 32 random bytes base64url, stored
as SHA-256 only, scoped to the account, revocable. On `<name>.quaxar.xyz`
the same headers are ignored: they are stripped like every header outside
the allow-list, never looked up and never counted, and only the fair-use
limits apply.

| Plan | Price/month | Requests/s per key | Requests/day per account | ≈ per month | Active keys |
|---|---|---|---|---|---|
| free (signed in, key required) | $0 | 5 | 10,000 | 300,000 | 3 |
| standard | $19 | 20 | 100,000 | 3,000,000 | 10 |
| pro | $49 | 40 | 400,000 | 12,000,000 | 25 |
| scale | $149 | 80 | 1,000,000 | 30,000,000 | 50 |
| enterprise | custom | custom | custom | custom | custom |

Enterprise: write to team@quaxar.xyz. The ids `free`, `standard`, `pro`,
`scale` are unchanged, so stored accounts keep their plan. (Earlier figures:
before the capacity update of 2026-12-04, free $0, 25/s, 60,000/day;
standard $29, 70/s, 800,000/day; pro $99, 175/s, 4,000,000/day; scale $299,
350/s, 10,000,000/day; the tier also set custom names and linked keys.)
These plans need Workers Paid; the cost model (about $0.50 per million
proxied requests) is in the relay README, "Plans and costs".

The daily quota is per account: requests of all its keys count together
(since the 2026-12 audit, L5).

**Operator nodes.** `api` is a reserved name. Only node keys listed in the
Worker var `OPERATOR_KEYS` (comma-separated base64url Ed25519 public keys;
empty in `wrangler.jsonc` today) may claim it: the Worker checks before the
challenge and the `Registry` checks again after the signed hello; every
other key gets `name_reserved` ("this name is reserved for quaxar-operated
nodes"). The operator node needs no linked account. One node serves `api`
at a time (a newer connection of the same key replaces the older one). The
`Tunnel("api")` object also re-checks the connected key against
`OPERATOR_KEYS` before serving a request and in `status()`.

Responses of `api.quaxar.xyz` (JSON bodies `{"error","message"}`):

- No key, or an `Authorization` header that is not `Bearer qx_...`: 401
  `api_key_required`, with `WWW-Authenticate: Bearer` and the dashboard URL
  in the message. Checked in the Worker, before any Durable Object call.
- A malformed key: 401 `invalid_api_key` (Worker). An unknown or revoked
  key, or a key of a suspended account: 401 `invalid_api_key` (Tunnel).
- No operator node connected: 503 `hosted_api_offline` with
  `Retry-After: 300`, and a pointer to running your own node.
- Over the plan's requests/s: 429 `rate_limited`, `Retry-After: 1`. Over the
  daily quota: 429 `daily_quota_exceeded`, `Retry-After` = seconds to
  00:00 UTC. Both carry `x-quaxar-quota-limit` and
  `x-quaxar-quota-remaining`, as do successful responses. The node cannot
  set `x-quaxar-*` response headers.
- If the key check itself is unavailable: 503 `key_check_unavailable` (fail
  closed).

Plan changes are requests that an admin approves on the admin page; there is
no payment integration (payment is arranged by email after approval).

Relay details (implementation):
- The per-second limit is enforced per key in the `Tunnel("api")` object.
  The per-name total (100 requests/s, all keys together) is above every
  plan's rate (at most 80/s).
- `Tunnel("api")` caches a key lookup for 60 s and counts requests in
  memory, flushing aggregated counts to the `Accounts` object at most once a
  minute. Each lookup also returns the account's total for today. So quotas
  are approximate (about a minute of traffic), and counts not yet flushed
  are lost if the object is restarted. Revocations, suspensions and plan
  changes take effect within 60 s.
- A key lookup that is not cached is charged to the client IP's bucket
  (5/s), so random keys cannot flood `Accounts`.
