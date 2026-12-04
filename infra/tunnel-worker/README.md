# quaxar-tunnel: relay for quaxar public URLs

A Cloudflare Worker that gives a quaxar node a public HTTPS/WSS URL such as
`https://brave-otter-42.quaxar.xyz` without opening ports on the node. The
node dials out to `wss://tunnel.quaxar.xyz/v1/connect`; client traffic for
`<name>.quaxar.xyz` is relayed over that socket. The protocol and the security
rules are in [`docs/design/2026-12-03-public-urls.md`](../../docs/design/2026-12-03-public-urls.md).

The product model in one paragraph: **self-hosting is free forever.** A node
on your own machine gets `<name>.quaxar.xyz` for free; random names need no
account, custom names need a Google sign-in (3 per account, 10 linked nodes,
more on request by email, also free). There are no tiers, prices or API keys
on `<name>.quaxar.xyz`, only fair-use limits that protect the relay. **The
hosted API at `https://api.quaxar.xyz` is what costs money:** quaxar-operated
nodes serve it through this relay under the reserved name `api`, and it is
the only host where API keys, tiers, quotas and usage counting apply.

Parts:

- `src/index.ts`: the Worker. Host routing, CORS preflight, 405/413, header
  allow-list, connect routing.
- `src/registry.ts`: `Registry` Durable Object (one instance). Owns names:
  first come first served, one name per key, 30-day expiry, 5 new keys per
  address per day, random-name holds (in memory only), and suspensions of
  names and keys.
- `src/ratelimit.ts`: `rateKey(ip)` (IPv4 as is, IPv6 as its /64) used by
  every per-address limit, and the Worker's per-isolate edge limiter.
- `src/tunnel.ts`: `Tunnel` Durable Object (one per name). Challenge and
  Ed25519 hello check, the node socket and the client WebSockets (Hibernation
  API), request/response relay, fair-use limits on every name, API keys,
  tiers, quotas and usage on the hosted API name `api` only, response header
  policy.
- `src/accounts.ts`: `Accounts` Durable Object (one instance). Users (Google
  `sub`), sessions and API tokens (SHA-256 hashes only), linked node keys,
  link codes, usage counters, upgrade requests.
- `src/dashboard.ts`: `dashboard.quaxar.xyz` (sign-in landing with the
  self-host / hosted split, overview, nodes, API keys, usage, pricing,
  settings with admin inside it, link approval, privacy, terms). `src/html.ts`: the escaping template and page layout (the
  quaxar.xyz header, article column and footer). `src/compare.ts`: the
  "How this compares" figures on the pricing page. `src/oidc.ts`: Google OpenID Connect
  (PKCE, signed state cookie, JWKS, ID token checks).
- `src/link.ts`: `/v1/link/start|poll|remove` on `tunnel.quaxar.xyz`.
- `src/tiers.ts`: hosted API tiers and prices, and the per-account
  self-hosting limits (see "Plans and costs").
- `src/names.ts`, `src/words.ts`, `src/protocol.ts`, `src/crypto.ts`: name
  rules, word lists, frame validation, WebCrypto helpers.
- `assets/`: dashboard CSS and JS (design tokens copied from the quaxar.xyz
  site), the star-and-orbit logo (`quaxar-mark.webp` in the header,
  `logo-120.png` for the Google consent screen, `logo-512.png`), favicons
  (`favicon.ico`, `favicon-16/32.png`, `apple-touch-icon.png`,
  `icon-192/512.png`, `site.webmanifest`), the Google "G" for the sign-in
  button, and the Departure Mono font (SIL Open Font License, copied from the
  quaxar.xyz site). Served by the Workers static assets binding from an
  allow-list in `src/dashboard.ts`, only on `dashboard.quaxar.xyz`
  (`/assets/*` and `/favicon.ico`).

No KV or D1: all three Durable Objects use their built-in SQLite storage.

## Develop and test

```sh
npm ci
npm test            # vitest inside workerd (@cloudflare/vitest-plugin)
npm run typecheck   # wrangler types --check + tsc (src and tests)
npx wrangler dev    # local; send a Host header, e.g.
curl -H 'Host: tunnel.quaxar.xyz' http://localhost:8787/
```

After changing `wrangler.jsonc`, run `npm run types` to regenerate
`worker-configuration.d.ts`.

## Deploy

1. DNS in the `quaxar.xyz` zone (all **proxied**, orange cloud):

   | Type | Name        | Content | Proxy   |
   |------|-------------|---------|---------|
   | AAAA | `*`         | `100::` | proxied |
   | AAAA | `tunnel`    | `100::` | proxied |
   | AAAA | `dashboard` | `100::` | proxied |

   `100::` is a discard address; the records only exist so Cloudflare
   answers for the hostnames and runs the Worker route. Universal SSL
   covers `quaxar.xyz` and `*.quaxar.xyz` (one level), which is all the
   relay uses. The apex is not on the route (`*.quaxar.xyz/*`), so it can
   host a normal site.

2. Secrets (once; never put them in `wrangler.jsonc` or the shell history):

   ```sh
   # Google OAuth client secret of the "Quaxar dashboard" client. It was
   # saved to this file (mode 0600) when the client was created:
   npx wrangler secret put GOOGLE_CLIENT_SECRET < ~/.config/quaxar/google_client_secret
   # 48 random bytes for session CSRF tokens and the signed sign-in cookie:
   openssl rand -base64 48 | tr -d '\n' | npx wrangler secret put SESSION_SECRET
   ```

   Then delete `~/.config/quaxar/google_client_secret` (or keep it in a
   password manager). Without both secrets the dashboard shows "Sign-in is
   not configured" and custom names cannot be linked; the relay and random
   names keep working. Public contact address on the dashboard: `team@quaxar.xyz`
   (Cloudflare Email Routing forwards it to the owner). Rotating `SESSION_SECRET` invalidates CSRF tokens of
   open pages and pending sign-ins, not sessions.

   Vars in `wrangler.jsonc`: `GOOGLE_CLIENT_ID` (public), `DASHBOARD_HOST`
   (`dashboard.quaxar.xyz`), `ADMIN_EMAILS` (the owner's verified Google email).

3. `npx wrangler deploy`. This creates the Worker `quaxar-tunnel`, the route
   and the SQLite-backed Durable Object classes (migrations `v1`: Registry
   and Tunnel, `v2`: Accounts), and uploads `assets/`.

4. Recommended: a WAF rate limiting rule on `tunnel.quaxar.xyz/v1/*`
   (the free plan includes one rule), e.g. 20 requests per 10 s per IP. It
   covers connects and the link endpoints. The Worker already limits
   `/v1/connect` and `/v1/link/*` to 10 per 10 s per rate key before any
   Durable Object call, but only in each isolate's memory, so a flood spread
   over many isolates or locations gets through. A
   [Workers Rate Limiting binding](https://developers.cloudflare.com/workers/runtime-apis/bindings/rate-limit/)
   (`ratelimits` in `wrangler.jsonc`, `simple: { limit: 10, period: 10 }`,
   keyed by `rateKey(ip)`) would share counts per location. It is not
   configured here because Cloudflare's docs do not say whether it is
   included on Workers Free; check before adding it.

5. Publish the Google app (checklist below) once `/privacy` and `/terms`
   answer on the live dashboard.

## Google OAuth app

Status: created on 2026-12-03 with the owner's Google account: project **Quaxar**
(`quaxar-516618`), branding, data access scopes and the web client
**Quaxar dashboard** (client id in `wrangler.jsonc`), External audience.
Published to production and brand-verified on 2026-12-03: any Google account
can sign in, and the consent screen shows "Quaxar" with the logo. `quaxar.xyz`
is a verified Search Console domain property (TXT
`google-site-verification=...` on the apex; keep that record). The home page
links the privacy notice and terms from its footer, which brand verification
checks.

Checklist (for reference or to recreate it), in
[Google Cloud console](https://console.cloud.google.com/) signed in as
the owner's Google account:

1. Create a project (Quaxar). Open **Google Auth Platform** and press
   **Get started**.
2. **Branding**
   - App name: `Quaxar`
   - User support email: the owner's Google account (Google requires an address the account owns)
   - App logo: `infra/tunnel-worker/assets/logo-120.png` (120x120 PNG)
   - Application home page: `https://quaxar.xyz`
   - Privacy policy: `https://dashboard.quaxar.xyz/privacy`
   - Terms of service: `https://dashboard.quaxar.xyz/terms`
   - Authorised domains: `quaxar.xyz`
   - Developer contact: the owner's Google account
3. **Audience**: User type **External**. While the app is in *Testing*, only
   the listed test users (add the owner's account) can sign in, and their
   grants expire after 7 days. Press **Publish app** to move it to
   *In production*. The basic scopes (`openid`, `email`, `profile`) need no
   Google verification, but the consent screen only shows the app name and
   logo after **brand verification** (Verification centre). It asks you to
   verify ownership of `quaxar.xyz` in Google Search Console and checks that
   the home page and privacy policy are live, so deploy first. Until then
   users see the consent screen without the logo.
4. **Clients** → Create client → **Web application**, name
   `Quaxar dashboard`
   - Authorised JavaScript origins: `https://dashboard.quaxar.xyz`
   - Authorised redirect URIs: `https://dashboard.quaxar.xyz/auth/callback`
     (must match exactly; the Worker sends this URI)
   - Copy the client id into `GOOGLE_CLIENT_ID` and store the client secret
     with `wrangler secret put GOOGLE_CLIENT_SECRET`. Google shows the secret
     only once.
5. **Data access** → Add or remove scopes: `openid`,
   `.../auth/userinfo.email`, `.../auth/userinfo.profile`. Save.
6. Add test users (Audience) or publish (step 3).

A deploy restarts the Durable Objects and closes every WebSocket. Nodes
reconnect on their own (backoff 1 to 60 s) and keep their names.

## Plans and costs

Two offers, and only the second has prices:

| | Self-host: `<name>.quaxar.xyz` | Hosted API: `api.quaxar.xyz` |
|---|---|---|
| Who runs the node | you | quaxar (operator nodes, `OPERATOR_KEYS`) |
| Price | free forever | Free plan with a key, paid plans below |
| Account | random names: none; custom names: Google sign-in | Google sign-in, API key required |
| API keys | not used (ignored, never forwarded) | required: `401 api_key_required` without one |
| Limits | fair use, the same for everyone | the plan's requests/s per key and requests/day per account |

**Self-host fair use** (`src/tunnel.ts`, per name, every client together):
100 requests/s (`NAME_RPS`), 200 client WebSockets, 128 HTTP requests in
flight (the node's own `max_streams`, 256 today, answers 503 above it), and
5 requests/s per client IP (IPv6: per /64) per name (`IP_RPS`). Over a limit
the relay answers 429 with `Retry-After`; nothing is billed. Per account
(`src/tiers.ts`): 3 custom names (`CUSTOM_NAMES_PER_ACCOUNT`) and 10 linked
nodes (`LINKED_KEYS_PER_ACCOUNT`), whatever the account's hosted API plan.
An admin can raise or lower the custom-name limit of one account on the
admin page (`users.custom_names_limit`, 0 to 100, empty = default). The
linked-node limit has no override yet; raise `LINKED_KEYS_PER_ACCOUNT` if
needed.

**Hosted API plans** (`src/tiers.ts`; months are 30 days; requests/day
count every key of the account):

| Plan | Price/month | Requests/day per account | ≈ per month | Requests/s per key | Active keys |
|---|---|---|---|---|---|
| Free | $0 | 10,000 | 300,000 | 5 | 3 |
| Standard | $19 | 100,000 | 3,000,000 | 20 | 10 |
| Pro | $49 | 400,000 | 12,000,000 | 40 | 25 |
| Scale | $149 | 1,000,000 | 30,000,000 | 80 | 50 |
| Enterprise | custom | custom | custom | custom | custom |

Enterprise: write to team@quaxar.xyz. The `api` name also has the per-name
total of 100 requests/s over all keys, sized for one operator node. Paid
plans are granted by an admin from a plan request; payment is arranged by
email after approval. There is no payment integration.

The paid plans need Cloudflare **Workers Paid** ($5 a month). Prices as
checked in December 2026 (see
[Workers pricing](https://developers.cloudflare.com/workers/platform/pricing/)
and [Durable Objects pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/)):

- Workers: 10 million requests a month included, then $0.30 per million.
- Durable Objects: 1 million requests a month included, then $0.15 per
  million. Incoming WebSocket messages are billed 20:1 (20 messages = one
  request). Duration: 400,000 GB-s a month included, then $12.50 per
  million GB-s.

**Hosted API status.** `api.quaxar.xyz` is served only while a node whose
key is in `OPERATOR_KEYS` (comma-separated base64url Ed25519 public keys in
`wrangler.jsonc`, empty today) is connected under the name `api`. Without
one it answers `503 {"error":"hosted_api_offline", ...}` and the dashboard
shows the hosted API as "Not live yet" (it reads `Tunnel("api").status()`).
To open it: add the operator node's public key to `OPERATOR_KEYS`, deploy,
and connect that node with the name `api` (no account link needed). Not
possible yet: the node's own name check (`validate_name` in
`xrpld/server/src/tunnel/protocol.rs`) still refuses `api` as reserved, so
the node needs an operator exception there first (the relay enforces
`OPERATOR_KEYS` either way). One operator node serves `api` at a time; a newer connection of
the same key replaces the older one. Serving it from several operator nodes
at once (load balancing, failover between different keys) is not built.

### Capacity

Measured 2026-12-04 on a quaxar 0.10.0 mainnet validator while proposing:
4 vCPU, 7.6 GB RAM with about 400 MB available. Method: read-only JSON-RPC
calls over HTTP on localhost, concurrency ramped 1, 2, 4, 8, 16, 32 in
10-second steps, set to abort on signs of stress (server state, load
factor and validated ledger age watched throughout; no abort was needed).

| Mix | Concurrency | Requests/s | p50 | p99 | Consensus |
|---|---|---|---|---|---|
| Light (`server_info`, `fee`, `ledger_current`, `account_info`, ledger header) | 1-32 | ~2,200 | 0.5 ms (1) to 13 ms (32) | 29 ms (32) | unaffected |
| Heavy (`book_offers` limit 50, `ledger` with expanded transactions, `account_lines` limit 200, `account_tx` limit 20) | 1 | 249 | 2.8 ms | 11 ms | unaffected |
| Heavy | 2 | 421 | | | unaffected |
| Heavy | 4 | 507 | | | unaffected |
| Heavy | 8 | 468 | | | unaffected |
| Heavy | 16 | 529 | 29 ms | 65 ms | unaffected |

"Unaffected": state stayed `proposing`, `load_factor` 1, validated ledger
age at most 5 s throughout. Heavy reads level off at about 500 requests/s
from 4 concurrent requests on.

Budget rule: public traffic for one name may use at most about 20% of the
node's heavy-read capacity, 100 requests/s (`NAME_RPS`), so the node keeps
headroom for consensus. Memory is the tightest resource (about 400 MB
free), which is why client WebSockets (200) and requests in flight (128)
are capped well below the old values. Every hosted API plan's per-key rate
is below the per-name total.

A validator should not serve public traffic in production. Run a separate
non-validating node for public URLs; the measurement above used a validator
only to size the limits conservatively.

Cost model. One proxied HTTP request costs about **$0.50 per million**:
one Worker request ($0.30/M), one Tunnel DO request ($0.15/M), the node's
reply frame as an incoming WebSocket message (1/20 of a DO request,
$0.0075/M) and CPU time (the rest, rounded up). A month of full quota then
costs at most:

| Tier | Requests/month | Relay cost | Price |
|---|---|---|---|
| Free | 300,000 | $0.15 | $0 |
| Standard | 3,000,000 | $1.50 | $19 |
| Pro | 12,000,000 | $6 | $49 |
| Scale | 30,000,000 | $15 | $149 |

Not in that per-request figure: DO duration. A Tunnel object that serves
traffic around the clock stays awake: 30 days x 128 MB = 324,000 GB-s,
about $4 a month per busy name once the 400,000 GB-s included are used
(idle tunnels hibernate and cost nothing). Usage flushes add one Accounts
request and one row write per token per name per minute at most. Free
accounts are covered by the $5 base plan and the included requests.

The pricing page compares the hosted API's request volume and rate with
Quicknode and Bithomp at similar prices (`src/compare.ts`, figures from
their published pricing pages, December 2026). That is the like-for-like
comparison: all three are provider-run endpoints. Our requests/s per key
are lower than Quicknode's at each price point, so the page states a
requests/s difference only where ours is higher (the tables still show both
rates). It compares volume and rate only: those providers run their own
infrastructure with archive data and SLAs, and the quaxar hosted API has no
SLA. Self-hosting is free and not part of the comparison.

## Platform limits

With Workers Free (no paid tiers) the limits that matter are below (check
[Workers limits](https://developers.cloudflare.com/workers/platform/limits/)
and [Durable Objects pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/)
for current values):

- Workers: 100,000 requests per day across all names. Each client HTTP
  request or WebSocket open is one Worker request.
- Durable Objects: 100,000 requests per day (HTTP requests, RPC calls,
  alarms, and incoming WebSocket messages counted 20:1), 13,000 GB-s of
  duration per day, 100,000 SQLite rows written per day, 5 GB stored.
  Over a daily limit, further operations fail until 00:00 UTC.
- Cost per connected node: the 30 s relay ping is a DO alarm, so one DO
  request and one row write every 30 s, which is 2,880 of each per node per
  day. That alone caps the free plan at roughly 30 always-connected nodes.
  The default stays `RELAY_PING_INTERVAL_S = "30"`. Setting it to `"0"`
  stops relay pings; node pings (`{"type":"ping"}`) are answered by the
  runtime's WebSocket auto-response without waking the object, and the
  tunnel then only wakes for real traffic plus one alarm per day. The node
  client is being changed to send a ping every 30 s; setting `"0"` is safe
  once every node you care about runs that version. Older nodes never ping,
  so with `"0"` an idle connection to them can be dropped by a middlebox
  without either side noticing until the next request.
- Unauthenticated connects are cheap: the Worker's edge limiter runs before
  any DO call; a random-name hold is kept in the Registry's memory (no row
  written); a name with a live owner refuses other keys from one storage
  read without accepting a socket; and a pending connect only writes the
  hello-deadline alarm when no earlier alarm is set.
- Hibernation: idle tunnels hibernate and cost no duration. Pending HTTP
  requests and `ws_open` waits live in memory, but an in-flight client
  request keeps the object awake, so nothing in flight is lost to
  hibernation. If the object is restarted (deploy, crash), in-flight
  requests fail and all sockets close.
- The client WebSocket auto-response also applies to client sockets: a
  client that sends exactly `{"type":"ping"}` gets `{"type":"pong"}` from
  the relay instead of the node. rippled-style APIs never send that frame.

## Accounts, dashboard and API keys

See "Accounts, dashboard and API keys" in the spec. The UI says "API key";
the code, the form routes and the `qx_` format keep the older name "token".
Summary:

- `https://dashboard.quaxar.xyz`, signed out: a landing page with the two
  offers side by side (Run your own node, free forever; Hosted API, with its
  live status) and Google sign-in, explained as needed for custom names and
  API keys only. Signed in, the header carries Overview (`/`), Nodes
  (`/nodes`: linked nodes, public URLs, unlink, custom names used, how to
  link and run), API keys (`/keys`, for `api.quaxar.xyz`; secret shown
  once), Usage (`/usage`, hosted API only, 30 days per key), Pricing
  (`/pricing`: the free self-host row, the hosted API plans, plan requests,
  "How this compares", questions) and Settings (`/settings`: account, sign
  out, deletion; `/settings/admin` for admins). `/tokens` and `/plan`
  redirect to `/keys` and `/pricing`. Also `/link?code=ABCD-EFGH`,
  `/privacy`, `/terms`. Signed out, the header is the quaxar.xyz header,
  which does not link the dashboard for now.
- Admin = signed in with an email in `ADMIN_EMAILS` that Google reports as
  verified. The admin page (`/settings/admin`, linked from Settings for
  admins only; `/admin` redirects there after the same check) lists plan
  requests (approve sets the tier, deny records it) and accounts
  (suspend/unsuspend, custom-name limit). Every admin action is a POST with
  CSRF and the admin check. There are no admin HTTP endpoints outside the
  signed-in dashboard.
- Custom names need a linked account (`login_required`), at most 3 per
  account whatever its plan (`name_limit`: "custom names are free; an
  account can hold 3. Write to team@quaxar.xyz for more"). Random names need
  nothing. The reserved name `api` is claimable only by `OPERATOR_KEYS` and
  is never an account's custom name.
- Suspending an account (admin page) suspends, in the Registry, its linked
  keys and every name they hold (random included) plus its custom names:
  they answer 404, the live nodes are dropped, and a hello gets
  `login_required` / `this name is suspended` whatever account the key is
  linked to later. Suspended accounts cannot unlink nodes or delete
  themselves; suspended names never expire. Only unsuspend lifts it, and it
  restores exactly what that suspension took. Their API keys are refused.
- Link approval: `/link?code=...` (GET) only shows the code and a Continue
  button; the lookup (which counts wrong codes) is the CSRF-protected POST.
  The review page shows the key fingerprint, the address (IPv4 or IPv6 /64)
  and Cloudflare country the CLI started from, and when, with a warning to
  approve only a `quaxar public-url login` you just ran yourself.
- API keys: `x-quaxar-token: qx_...` or `Authorization: Bearer qx_...` on
  `api.quaxar.xyz` requests. Never forwarded to the node. Without a key:
  `401 {"error":"api_key_required"}` pointing to the dashboard (checked in
  the Worker, before any Durable Object call); a malformed, unknown or
  revoked key: `401 {"error":"invalid_api_key"}`; over a limit: 429 JSON
  with `Retry-After`, `x-quaxar-quota-limit` and `x-quaxar-quota-remaining`.
  The daily quota counts all keys of the account. On `<name>.quaxar.xyz` a
  key header is ignored (stripped like every header outside the allow-list,
  never looked up, never counted) and only fair use applies.
- Approximate by design (free plan write budget): the `api` tunnel caches
  key lookups for 60 s (each lookup also brings the account's total for
  today) and flushes aggregated counts to `Accounts` at most once a minute.
  Revocation, suspension and plan changes take up to 60 s; counts not yet
  flushed are lost if the tunnel object restarts.
- Security: sessions are random 32-byte ids in `__Host-qx_session`
  (`Secure; HttpOnly; SameSite=Lax; Path=/`, no `Domain`), stored as SHA-256,
  30 days. CSRF token = HMAC(`SESSION_SECRET`, session id) plus a
  same-origin `Origin` check on every POST. Strict CSP without inline script
  or style, HSTS, `X-Frame-Options: DENY`, `Cache-Control: no-store`.
  Redirects only go to fixed paths.

Free plan cost of accounts: a page view is one `Accounts` request (session
lookup) plus a few more, and one `Tunnel("api")` status call on pages that
show the hosted API status; a key's first request per minute is one
`Accounts` request; the `api` tunnel flushes usage at most once a minute
(one request, one row write per key). Self-hosted names never call
`Accounts` for client traffic. Rows are cleaned by a daily alarm.

## Blocking an abusive name

There is no admin HTTP endpoint. Block names in config and redeploy:

1. Add the name to `BLOCKED_NAMES` in `wrangler.jsonc`
   (comma-separated, e.g. `"bad-name,other-bad"`).
2. `npx wrangler deploy`.

A blocked name gets 404 for all client traffic, is refused on connect
(`name_reserved`) and is never handed out as a random name. The deploy
drops the live tunnel, and it cannot reconnect. The registry row stays
(the owner key cannot take the name back), and expires 30 days after the
owner was last seen. To unblock, remove the name and redeploy. You can also
edit the variable in the dashboard (Workers > quaxar-tunnel > Settings >
Variables), which creates a new deployment the same way.

## Behaviour summary

- `tunnel.quaxar.xyz/` returns a plain-text description;
  `tunnel.quaxar.xyz/v1/connect` is the node control WebSocket; other paths 404.
- `<name>.quaxar.xyz`: `GET`/`POST` proxied, `OPTIONS` answered with CORS,
  others 405. Body over 1 MiB: 413. No node: 502 `this node is offline`.
  No answer in 30 s: 504. Over 100 req/s per name, 5 req/s per client IP
  (IPv6: per /64) per name, or 128 in-flight requests: 429 with
  `Retry-After` (fair use). Over 200 client WebSockets per name: 429. API
  key headers are ignored.
- `api.quaxar.xyz`: the hosted API. No key: 401 JSON. No operator node
  connected: 503 `hosted_api_offline` JSON. Otherwise as a name above, with
  the key's plan limits (requests/s per key, requests/day per account) and
  the per-name totals; JSON error bodies.
- Apex, `www`, reserved (other than `api`), invalid and blocked names, and
  `a.b.quaxar.xyz`: 404, never proxied.
- Only `content-type`, `accept`, `user-agent`, `origin` (plus
  `sec-websocket-protocol` on `ws_open`) reach the node. `client_ip` is
  `CF-Connecting-IP`.
- Responses: only `Content-Type`, `ETag`, `Cache-Control`, `Last-Modified`,
  `Vary` and `Retry-After` from the node are kept (allow-list; everything
  else, e.g. `Set-Cookie`, `Clear-Site-Data`, `Link`, `Refresh`, `Location`,
  is dropped); `Content-Security-Policy: default-src 'none'; sandbox`,
  `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`,
  `Access-Control-Allow-Origin: *`, `Cache-Control: no-store` set.
- `/v1/connect` needs `?key=<public key>` on every connect. A name with a
  live owner answers other keys with a `name_taken` first frame at once.
  At most 2 pending (pre-hello) connections per address (IPv6 /64) per name,
  32 in total; more get 429. The Worker allows 10 connects and 10
  `/v1/link/*` calls per 10 s per address per isolate.
- Names containing `dashboard`, `login`, `signin`, `sign-in`, `google`,
  `wallet`, `support`, `admin`, `verify` or `secure`, and look-alikes of
  `quaxar` (Damerau-Levenshtein distance 2 or less, per hyphen-separated
  part too) are reserved.
