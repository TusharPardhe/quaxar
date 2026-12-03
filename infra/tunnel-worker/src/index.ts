// quaxar public URL relay. Routes:
//   tunnel.<base>/            plain-text status
//   tunnel.<base>/v1/connect  node control WebSocket -> Tunnel DO
//   <name>.<base>/*           client HTTP / WebSocket -> Tunnel DO(name)
// Everything else (apex, www, reserved and invalid names, deeper labels) is 404.

import { checkName, parseBlocked } from "./names";
import {
  FORWARDED_REQUEST_HEADERS,
  FORWARDED_WS_HEADERS,
  MAX_REQUEST_BODY,
  SECURITY_HEADERS,
  isPublicKey,
  pickHeaders,
  textResponse,
} from "./protocol";
import { REGISTRY_INSTANCE, type ErrorCode } from "./registry";
import { H_IP, H_KEY, H_METHOD, H_NAME, H_OP, H_PATH, H_REQUESTED } from "./tunnel";

export { Registry } from "./registry";
export { Tunnel } from "./tunnel";

const STATUS_TEXT = `quaxar public URL relay

Nodes connect to wss://tunnel.<base>/v1/connect and get a URL like
https://brave-otter-42.<base>. Each URL serves only that node's public
JSON-RPC / WebSocket API; admin methods are never reachable through it.
`;

const ALLOWED_METHODS = "GET, POST, OPTIONS";

function clientIp(request: Request): string {
  return request.headers.get("cf-connecting-ip") ?? "0.0.0.0";
}

function isWebSocketUpgrade(request: Request): boolean {
  return (request.headers.get("upgrade") ?? "").toLowerCase() === "websocket";
}

/** Sends a protocol `error` frame on a short-lived socket and closes it. */
function wsError(code: ErrorCode, message: string): Response {
  const pair = new WebSocketPair();
  const [client, server] = [pair[0], pair[1]];
  server.accept();
  server.send(JSON.stringify({ type: "error", code, message }));
  server.close(1008, code);
  return new Response(null, { status: 101, webSocket: client });
}

/** Reads at most `max` bytes. Returns null if the body is larger. */
async function readBounded(
  body: ReadableStream<Uint8Array> | null,
  max: number,
): Promise<Uint8Array | null> {
  if (body === null) return new Uint8Array(0);
  const reader = body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    total += value.byteLength;
    if (total > max) {
      await reader.cancel();
      return null;
    }
    chunks.push(value);
  }
  const out = new Uint8Array(total);
  let off = 0;
  for (const c of chunks) {
    out.set(c, off);
    off += c.byteLength;
  }
  return out;
}

async function handleConnect(request: Request, url: URL, env: Env): Promise<Response> {
  if (request.method !== "GET" || !isWebSocketUpgrade(request)) {
    return textResponse(426, "WebSocket upgrade required\n", { upgrade: "websocket" });
  }
  const ip = clientIp(request);
  const key = url.searchParams.get("key") || null;
  const name = url.searchParams.get("name") || null;

  if (key !== null && !isPublicKey(key)) {
    return wsError("bad_signature", "key must be the base64url Ed25519 public key");
  }
  let target: string;
  if (name !== null) {
    const check = checkName(name);
    if (check !== "ok") return wsError(check, `name ${check.slice(5)}`);
    if (parseBlocked(env.BLOCKED_NAMES).has(name)) {
      return wsError("name_reserved", "this name is blocked");
    }
    target = name;
  } else {
    if (key === null) {
      return wsError("bad_signature", "connect URL needs ?key=<public key> when no name is given");
    }
    const res = await env.REGISTRY.getByName(REGISTRY_INSTANCE).candidateFor(key, ip);
    if (!res.ok) return wsError(res.code, res.message);
    target = res.name;
  }

  const headers = new Headers({
    upgrade: "websocket",
    [H_OP]: "connect",
    [H_NAME]: target,
    [H_IP]: ip,
    [H_KEY]: key ?? "",
    [H_REQUESTED]: name ?? "",
  });
  return env.TUNNEL.getByName(target).fetch("https://tunnel.internal/connect", { headers });
}

function corsPreflight(): Response {
  const h = new Headers({
    "access-control-allow-methods": ALLOWED_METHODS,
    "access-control-allow-headers": "content-type, accept",
    "access-control-max-age": "86400",
  });
  for (const [k, v] of Object.entries(SECURITY_HEADERS)) h.set(k, v);
  return new Response(null, { status: 204, headers: h });
}

async function handleClient(request: Request, url: URL, name: string, env: Env): Promise<Response> {
  const method = request.method;
  if (method === "OPTIONS") return corsPreflight();
  if (method !== "GET" && method !== "POST") {
    return textResponse(405, "method not allowed\n", { allow: ALLOWED_METHODS });
  }
  const stub = env.TUNNEL.getByName(name);
  const path = url.pathname + url.search;
  const ip = clientIp(request);

  if (isWebSocketUpgrade(request)) {
    if (method !== "GET") return textResponse(405, "method not allowed\n", { allow: ALLOWED_METHODS });
    // Only allow-listed client headers ever reach the Durable Object.
    const headers = new Headers(pickHeaders(request.headers, FORWARDED_WS_HEADERS));
    headers.set("upgrade", "websocket");
    headers.set(H_OP, "ws");
    headers.set(H_NAME, name);
    headers.set(H_IP, ip);
    headers.set(H_PATH, path);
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
  headers.set(H_METHOD, method);
  headers.set(H_PATH, path);
  return stub.fetch("https://tunnel.internal/http", { method: "POST", headers, body });
}

export async function route(request: Request, env: Env): Promise<Response> {
  const url = new URL(request.url);
  const host = url.hostname.toLowerCase();
  const suffix = `.${env.BASE_DOMAIN}`;
  if (!host.endsWith(suffix)) return textResponse(404, "not found\n");
  const label = host.slice(0, -suffix.length);
  if (label === "" || label.includes(".")) return textResponse(404, "not found\n");

  if (label === "tunnel") {
    if (url.pathname === "/v1/connect") return handleConnect(request, url, env);
    if (url.pathname === "/" && (request.method === "GET" || request.method === "HEAD")) {
      return textResponse(200, STATUS_TEXT.replaceAll("<base>", env.BASE_DOMAIN));
    }
    return textResponse(404, "not found\n");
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
