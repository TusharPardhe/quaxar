# quaxar-tunnel: relay for quaxar public URLs

A Cloudflare Worker that gives a quaxar node a public HTTPS/WSS URL such as
`https://brave-otter-42.quaxar.xyz` without opening ports on the node. The
node dials out to `wss://tunnel.quaxar.xyz/v1/connect`; client traffic for
`<name>.quaxar.xyz` is relayed over that socket. The protocol and the security
rules are in [`docs/design/2026-12-03-public-urls.md`](../../docs/design/2026-12-03-public-urls.md).

Parts:

- `src/index.ts`: the Worker. Host routing, CORS preflight, 405/413, header
  allow-list, connect routing.
- `src/registry.ts`: `Registry` Durable Object (one instance). Owns names:
  first come first served, one name per key, 30-day expiry, 5 new keys per
  IP per day, random-name holds.
- `src/tunnel.ts`: `Tunnel` Durable Object (one per name). Challenge and
  Ed25519 hello check, the node socket and the client WebSockets (Hibernation
  API), request/response relay, rate limits, response header policy.
- `src/names.ts`, `src/words.ts`, `src/protocol.ts`: name rules, word lists,
  frame validation and helpers.

No KV or D1: both Durable Objects use their built-in SQLite storage.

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

1. DNS in the `quaxar.xyz` zone (both **proxied**, orange cloud):

   | Type | Name     | Content | Proxy   |
   |------|----------|---------|---------|
   | AAAA | `*`      | `100::` | proxied |
   | AAAA | `tunnel` | `100::` | proxied |

   `100::` is a discard address; the records only exist so Cloudflare
   answers for the hostnames and runs the Worker route. Universal SSL
   covers `quaxar.xyz` and `*.quaxar.xyz` (one level), which is all the
   relay uses. The apex is not on the route (`*.quaxar.xyz/*`), so it can
   host a normal site.

2. `npx wrangler deploy`. This creates the Worker `quaxar-tunnel`, the route
   and the two SQLite-backed Durable Object classes (migration `v1`).

3. Recommended: a WAF rate limiting rule on `tunnel.quaxar.xyz/v1/connect`
   (the free plan includes one rule), e.g. 10 requests per 10 s per IP.

A deploy restarts the Durable Objects and closes every WebSocket. Nodes
reconnect on their own (backoff 1 to 60 s) and keep their names.

## Free plan limits

The relay runs on Workers Free. The limits that matter (check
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
  Setting `RELAY_PING_INTERVAL_S` to `"0"` stops relay pings; node pings
  (`{"type":"ping"}`) are answered by the runtime's WebSocket auto-response
  without waking the object, and the tunnel then only wakes for real
  traffic plus one alarm per day. Only do this once the node client sends
  its own pings (the spec allows it).
- Hibernation: idle tunnels hibernate and cost no duration. Pending HTTP
  requests and `ws_open` waits live in memory, but an in-flight client
  request keeps the object awake, so nothing in flight is lost to
  hibernation. If the object is restarted (deploy, crash), in-flight
  requests fail and all sockets close.
- The client WebSocket auto-response also applies to client sockets: a
  client that sends exactly `{"type":"ping"}` gets `{"type":"pong"}` from
  the relay instead of the node. rippled-style APIs never send that frame.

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
  No answer in 30 s: 504. Over 50 req/s per name, 20 req/s per client IP per
  name, or 256 in-flight requests: 429 with `Retry-After`. Over 200 client
  WebSockets per name: 429.
- Apex, `www`, reserved, invalid and blocked names, and `a.b.quaxar.xyz`:
  404, never proxied.
- Only `content-type`, `accept`, `user-agent`, `origin` (plus
  `sec-websocket-protocol` on `ws_open`) reach the node. `client_ip` is
  `CF-Connecting-IP`.
- Responses: `Set-Cookie`, hop-by-hop, `Content-Length` and
  `Content-Encoding` dropped; `Content-Security-Policy: default-src 'none';
  sandbox`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`,
  `Access-Control-Allow-Origin: *`, `Cache-Control: no-store` set.
