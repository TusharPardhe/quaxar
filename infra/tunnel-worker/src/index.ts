// quaxar public URL relay. Routes:
//   tunnel.<base>/            plain-text status
//   tunnel.<base>/v1/connect  node control WebSocket -> Tunnel DO
//   <name>.<base>/*           client HTTP / WebSocket -> Tunnel DO(name)
//                             (self-hosted nodes: free, fair-use limits only)
//   api.<base>/*              hosted API: API key required -> Tunnel DO("api"),
//                             served by an operator node (OPERATOR_KEYS)
//   tunnel.<base>/v1/link/*   device linking (start, poll, remove)
//   DASHBOARD_HOST/*          accounts dashboard (src/dashboard.ts)
// Everything else (apex, www, reserved and invalid names, deeper labels) is 404.

import { TOKEN_RE, sha256Hex } from "./crypto";
import { handleDashboard } from "./dashboard";
import { handleLink } from "./link";
import { API_NAME, checkName, isOperatorKey, parseBlocked } from "./names";
import {
  FORWARDED_REQUEST_HEADERS,
  apiErrorResponse,
  FORWARDED_WS_HEADERS,
  MAX_REQUEST_BODY,
  SECURITY_HEADERS,
  errorSocket,
  isPublicKey,
  pickHeaders,
  readBounded,
  textResponse,
} from "./protocol";
import { EDGE_LIMIT, EDGE_WINDOW_MS, EdgeLimiter, rateKey } from "./ratelimit";
import { OPERATOR_ONLY_MESSAGE, REGISTRY_INSTANCE, type ErrorCode } from "./registry";
import { H_IP, H_KEY, H_METHOD, H_NAME, H_OP, H_PATH, H_RATE, H_REQUESTED, H_TOKEN } from "./tunnel";

export { Accounts } from "./accounts";
export { Registry } from "./registry";
export { Tunnel } from "./tunnel";

const STATUS_TEXT = `quaxar public URL relay

Nodes connect to wss://tunnel.<base>/v1/connect and get a URL like
https://brave-otter-42.<base>. Each URL serves only that node's public
JSON-RPC / WebSocket API; admin methods are never reachable through it.
These URLs are free, with fair-use limits. https://api.<base> is the
hosted API: it needs an API key from https://dashboard.<base>.
`;

const ALLOWED_METHODS = "GET, POST, OPTIONS";

function clientIp(request: Request): string {
  return request.headers.get("cf-connecting-ip") ?? "0.0.0.0";
}

/**
 * Cheap first gate for the unauthenticated endpoints (/v1/connect and
 * /v1/link/*), checked before any Durable Object call so floods cost no DO
 * requests. Per isolate and approximate on purpose (see ratelimit.ts); the
 * README recommends a WAF rule or a Rate Limiting binding on top.
 * Module-level on purpose: the counts must outlive a single request.
 */
const edgeLimiter = new EdgeLimiter(EDGE_LIMIT, EDGE_WINDOW_MS);

/** Two-letter Cloudflare country of the request, or null. */
function cfCountry(request: Request): string | null {
  const cf = request.cf as { country?: unknown } | undefined;
  const c = cf?.country;
  return typeof c === "string" && /^[A-Z0-9]{2}$/.test(c) ? c : null;
}

function isWebSocketUpgrade(request: Request): boolean {
  return (request.headers.get("upgrade") ?? "").toLowerCase() === "websocket";
}

/** Sends a protocol `error` frame on a short-lived socket and closes it. */
function wsError(code: ErrorCode, message: string): Response {
  return errorSocket(code, message);
}

async function handleConnect(request: Request, url: URL, env: Env): Promise<Response> {
  if (request.method !== "GET" || !isWebSocketUpgrade(request)) {
    return textResponse(426, "WebSocket upgrade required\n", { upgrade: "websocket" });
  }
  const ip = clientIp(request);
  const rk = rateKey(ip);
  if (!edgeLimiter.take(`connect|${rk}`)) {
    return wsError("rate_limited", "too many connection attempts, slow down");
  }
  const key = url.searchParams.get("key") || null;
  const name = url.searchParams.get("name") || null;

  // `?key=` is required on every connect: it lets the Tunnel DO turn away
  // other keys on a name that has a live owner without accepting a socket.
  if (key === null) {
    return wsError("bad_signature", "connect URL needs ?key=<public key>");
  }
  if (!isPublicKey(key)) {
    return wsError("bad_signature", "key must be the base64url Ed25519 public key");
  }
  let target: string;
  if (name !== null) {
    if (name === API_NAME) {
      // The hosted API name: only operator keys get past this point (the
      // Registry checks again after the signed hello).
      if (!isOperatorKey(env.OPERATOR_KEYS, key)) return wsError("name_reserved", OPERATOR_ONLY_MESSAGE);
    } else {
      const check = checkName(name);
      if (check !== "ok") return wsError(check, `name ${check.slice(5)}`);
    }
    if (parseBlocked(env.BLOCKED_NAMES).has(name)) {
      return wsError("name_reserved", "this name is blocked");
    }
    target = name;
  } else {
    const res = await env.REGISTRY.getByName(REGISTRY_INSTANCE).candidateFor(key, rk);
    if (!res.ok) return wsError(res.code, res.message);
    target = res.name;
  }

  const headers = new Headers({
    upgrade: "websocket",
    [H_OP]: "connect",
    [H_NAME]: target,
    [H_IP]: ip,
    [H_RATE]: rk,
    [H_KEY]: key,
    [H_REQUESTED]: name ?? "",
  });
  return env.TUNNEL.getByName(target).fetch("https://tunnel.internal/connect", { headers });
}

function corsPreflight(): Response {
  const h = new Headers({
    "access-control-allow-methods": ALLOWED_METHODS,
    "access-control-allow-headers": "content-type, accept, x-quaxar-token, authorization",
    "access-control-max-age": "86400",
  });
  for (const [k, v] of Object.entries(SECURITY_HEADERS)) h.set(k, v);
  return new Response(null, { status: 204, headers: h });
}

/**
 * The client's API key (a `qx_` token): `x-quaxar-token`, or
 * `Authorization: Bearer qx_...`. Read on the hosted API host only.
 * Returns undefined when there is none, null when one is present but malformed.
 * Other Authorization schemes are ignored (and, like every header outside the
 * allow-list, never forwarded).
 */
export function clientToken(h: Headers): string | null | undefined {
  const x = h.get("x-quaxar-token");
  if (x !== null) return TOKEN_RE.test(x.trim()) ? x.trim() : null;
  const auth = h.get("authorization");
  if (auth === null) return undefined;
  const m = /^Bearer\s+(\S+)\s*$/i.exec(auth);
  if (!m || !m[1]!.startsWith("qx_")) return undefined;
  return TOKEN_RE.test(m[1]!) ? m[1]! : null;
}

const WWW_AUTHENTICATE = { "www-authenticate": 'Bearer realm="quaxar"' };

/** 401 of the hosted API: no API key, or one that is not a `qx_` key. */
export function apiKeyRequired(env: Env, malformed: boolean): Response {
  const where = `https://${env.DASHBOARD_HOST}`;
  return malformed
    ? apiErrorResponse(
        401,
        "invalid_api_key",
        `This is not a valid quaxar API key. Create a free one at ${where}.`,
        WWW_AUTHENTICATE,
      )
    : apiErrorResponse(
        401,
        "api_key_required",
        `api.${env.BASE_DOMAIN} needs an API key. Create a free one at ${where} and send it as ` +
          "x-quaxar-token or Authorization: Bearer. Your own node's public URL needs no key.",
        WWW_AUTHENTICATE,
      );
}

/**
 * Client traffic. On a self-hosted name the request is anonymous: an API key
 * header is ignored (and, like every header outside the allow-list, never
 * forwarded), and only the fair-use limits apply. On the hosted API name a
 * key is required and its tier sets the limits.
 */
async function handleClient(request: Request, url: URL, name: string, env: Env): Promise<Response> {
  const method = request.method;
  if (method === "OPTIONS") return corsPreflight();
  if (method !== "GET" && method !== "POST") {
    return textResponse(405, "method not allowed\n", { allow: ALLOWED_METHODS });
  }
  const stub = env.TUNNEL.getByName(name);
  const path = url.pathname + url.search;
  const ip = clientIp(request);
  let tokenHash: string | null = null;
  if (name === API_NAME) {
    const token = clientToken(request.headers);
    if (token === undefined || token === null) return apiKeyRequired(env, token === null);
    // Only the hash crosses into the Durable Object; the key is never forwarded.
    tokenHash = await sha256Hex(token);
  }

  if (isWebSocketUpgrade(request)) {
    if (method !== "GET") return textResponse(405, "method not allowed\n", { allow: ALLOWED_METHODS });
    // Only allow-listed client headers ever reach the Durable Object.
    const headers = new Headers(pickHeaders(request.headers, FORWARDED_WS_HEADERS));
    headers.set("upgrade", "websocket");
    headers.set(H_OP, "ws");
    headers.set(H_NAME, name);
    headers.set(H_IP, ip);
    headers.set(H_RATE, rateKey(ip));
    headers.set(H_PATH, path);
    if (tokenHash) headers.set(H_TOKEN, tokenHash);
    return stub.fetch("https://tunnel.internal/ws", { headers });
  }

  const declared = request.headers.get("content-length");
  if (declared !== null && Number(declared) > MAX_REQUEST_BODY) {
    return textResponse(413, "request body too large\n");
  }
  const body = await readBounded(request.body, MAX_REQUEST_BODY);
  if (body === null) return textResponse(413, "request body too large\n");

  const headers = new Headers(pickHeaders(request.headers, FORWARDED_REQUEST_HEADERS));
  headers.set(H_OP, "http");
  headers.set(H_NAME, name);
  headers.set(H_IP, ip);
  headers.set(H_RATE, rateKey(ip));
  headers.set(H_METHOD, method);
  headers.set(H_PATH, path);
  if (tokenHash) headers.set(H_TOKEN, tokenHash);
  return stub.fetch("https://tunnel.internal/http", { method: "POST", headers, body });
}

export async function route(request: Request, env: Env): Promise<Response> {
  const url = new URL(request.url);
  const host = url.hostname.toLowerCase();
  const suffix = `.${env.BASE_DOMAIN}`;
  if (!host.endsWith(suffix)) return textResponse(404, "not found\n");
  const label = host.slice(0, -suffix.length);
  if (label === "" || label.includes(".")) return textResponse(404, "not found\n");

  if (host === env.DASHBOARD_HOST.toLowerCase()) return handleDashboard(request, url, env);

  if (label === "tunnel") {
    if (url.pathname === "/v1/connect") return handleConnect(request, url, env);
    if (url.pathname.startsWith("/v1/link/")) {
      const rk = rateKey(clientIp(request));
      if (!edgeLimiter.take(`link|${rk}`)) {
        return new Response(
          JSON.stringify({ error: "rate_limited", message: "too many requests, slow down" }),
          {
            status: 429,
            headers: {
              "content-type": "application/json",
              "cache-control": "no-store",
              "x-content-type-options": "nosniff",
              "retry-after": String(EDGE_WINDOW_MS / 1000),
            },
          },
        );
      }
      return handleLink(request, url.pathname, env, rk, cfCountry(request));
    }
    if (url.pathname === "/" && (request.method === "GET" || request.method === "HEAD")) {
      return textResponse(200, STATUS_TEXT.replaceAll("<base>", env.BASE_DOMAIN));
    }
    return textResponse(404, "not found\n");
  }

  // The hosted API. Blocking "api" (BLOCKED_NAMES) takes it down like any name.
  if (label === API_NAME && !parseBlocked(env.BLOCKED_NAMES).has(label)) {
    return handleClient(request, url, label, env);
  }

  // Apex never reaches us (route is *.<base>/*); www and every other
  // reserved, invalid or blocked label is never proxied.
  if (checkName(label) !== "ok" || parseBlocked(env.BLOCKED_NAMES).has(label)) {
    return textResponse(404, "not found\n");
  }
  return handleClient(request, url, label, env);
}

export default {
  async fetch(request, env): Promise<Response> {
    try {
      return await route(request, env);
    } catch (e) {
      console.error(JSON.stringify({ event: "worker_error", error: String(e) }));
      return textResponse(500, "relay error\n");
    }
  },
} satisfies ExportedHandler<Env>;
