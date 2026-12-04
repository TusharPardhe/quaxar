// Wire protocol helpers shared by the Worker and the Durable Objects.
// See docs/design/2026-12-03-public-urls.md.

export const PROTOCOL_VERSION = 1;
export const SIGNATURE_CONTEXT = "quaxar-public-url-v1";

export const MiB = 1024 * 1024;
/** Client request body cap (spec: 1 MiB). */
export const MAX_REQUEST_BODY = 1 * MiB;
/** Client and node WebSocket text message cap (spec: 1 MiB). */
export const MAX_WS_MESSAGE = 1 * MiB;
/** Any control frame from the node (spec: 8 MiB, else close 1008). */
export const MAX_CONTROL_FRAME = 8 * MiB;
/** Decoded `response.body` cap. */
export const MAX_RESPONSE_BODY = 8 * MiB;

export const HELLO_TIMEOUT_MS = 10_000;
export const HTTP_TIMEOUT_MS = 30_000;
export const WS_OPEN_TIMEOUT_MS = 10_000;

/** Request headers copied into `request` frames (lower-case). */
export const FORWARDED_REQUEST_HEADERS: readonly string[] = [
  "content-type",
  "accept",
  "user-agent",
  "origin",
];
/** Headers copied into `ws_open` frames (adds the subprotocol header). */
export const FORWARDED_WS_HEADERS: readonly string[] = [
  ...FORWARDED_REQUEST_HEADERS,
  "sec-websocket-protocol",
];

/** Headers set by the relay on every client response. */
export const SECURITY_HEADERS: Readonly<Record<string, string>> = {
  "content-security-policy": "default-src 'none'; sandbox",
  "x-content-type-options": "nosniff",
  "referrer-policy": "no-referrer",
  "access-control-allow-origin": "*",
  "cache-control": "no-store",
  "access-control-expose-headers": "retry-after, x-quaxar-quota-limit, x-quaxar-quota-remaining",
};

/**
 * Response headers from the node that reach the client (allow-list; every
 * other header is dropped). `cache-control` is then overwritten with
 * `no-store` by SECURITY_HEADERS. A block list would let a node send things
 * like `Clear-Site-Data`, `Set-Cookie`, `Refresh` or `Link` to clients of
 * `*.quaxar.xyz`; the node serves only JSON-RPC and has no redirects, so
 * `Location` is not allowed either.
 */
export const ALLOWED_RESPONSE_HEADERS: ReadonlySet<string> = new Set([
  "content-type",
  "etag",
  "cache-control",
  "last-modified",
  "vary",
  "retry-after",
]);

export type HeaderPair = [string, string];

export function pickHeaders(src: Headers, allow: readonly string[]): HeaderPair[] {
  const out: HeaderPair[] = [];
  for (const name of allow) {
    const v = src.get(name);
    if (v !== null) out.push([name, v]);
  }
  return out;
}

/** Builds client response headers from node-supplied pairs. */
export function buildResponseHeaders(pairs: readonly HeaderPair[]): Headers {
  const h = new Headers();
  for (const [name, value] of pairs) {
    const lower = name.toLowerCase();
    if (!ALLOWED_RESPONSE_HEADERS.has(lower)) continue;
    try {
      h.append(lower, value);
    } catch {
      // invalid header name or value from the node: skip it
    }
  }
  for (const [k, v] of Object.entries(SECURITY_HEADERS)) h.set(k, v);
  return h;
}

/**
 * Answers a WebSocket upgrade with one protocol `error` frame and a 1008
 * close, on a socket that is never hibernated or stored.
 */
export function errorSocket(code: string, message: string): Response {
  const pair = new WebSocketPair();
  const [client, server] = [pair[0], pair[1]];
  server.accept();
  server.send(JSON.stringify({ type: "error", code, message }));
  server.close(1008, code);
  return new Response(null, { status: 101, webSocket: client });
}

/** Plain-text relay response with the security headers. */
export function textResponse(
  status: number,
  body: string,
  extra: Record<string, string> = {},
): Response {
  const h = new Headers({ "content-type": "text/plain; charset=utf-8", ...extra });
  for (const [k, v] of Object.entries(SECURITY_HEADERS)) h.set(k, v);
  return new Response(body, { status, headers: h });
}

/**
 * Error answer of the hosted API host (api.<base>): `{"error", "message"}`
 * JSON with the same security headers as every relay response.
 */
export function apiErrorResponse(
  status: number,
  error: string,
  message: string,
  extra: Record<string, string> = {},
): Response {
  const h = new Headers({ "content-type": "application/json", ...extra });
  for (const [k, v] of Object.entries(SECURITY_HEADERS)) h.set(k, v);
  return new Response(JSON.stringify({ error, message }), { status, headers: h });
}

/** Reads at most `max` bytes. Returns null if the body is larger. */
export async function readBounded(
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

// ---------------------------------------------------------------- base64

export function bytesToBase64(bytes: Uint8Array): string {
  let bin = "";
  const CHUNK = 0x8000;
  for (let i = 0; i < bytes.length; i += CHUNK) {
    bin += String.fromCharCode(...bytes.subarray(i, i + CHUNK));
  }
  return btoa(bin);
}

/** Strict standard base64 (padding optional). Returns null on bad input. */
export function base64ToBytes(s: string): Uint8Array<ArrayBuffer> | null {
  if (!/^[A-Za-z0-9+/]*={0,2}$/.test(s)) return null;
  try {
    const bin = atob(s);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  } catch {
    return null;
  }
}

export function bytesToBase64Url(bytes: Uint8Array): string {
  return bytesToBase64(bytes).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

/** base64url without padding. Returns null unless the input is canonical. */
export function base64UrlToBytes(s: string): Uint8Array<ArrayBuffer> | null {
  if (!/^[A-Za-z0-9_-]*$/.test(s)) return null;
  const std = s.replace(/-/g, "+").replace(/_/g, "/");
  const bytes = base64ToBytes(std + "=".repeat((4 - (std.length % 4)) % 4));
  if (bytes === null) return null;
  // Reject non-canonical encodings so one key has exactly one string form.
  if (bytesToBase64Url(bytes) !== s) return null;
  return bytes;
}

/** A public key as sent on the wire: base64url of 32 raw bytes. */
export function isPublicKey(s: unknown): s is string {
  if (typeof s !== "string" || s.length !== 43) return false;
  const b = base64UrlToBytes(s);
  return b !== null && b.length === 32;
}

// ---------------------------------------------------------- frame checks

export function isU32(v: unknown): v is number {
  return typeof v === "number" && Number.isInteger(v) && v >= 0 && v <= 0xffff_ffff;
}

export function isHeaderPairs(v: unknown): v is HeaderPair[] {
  return (
    Array.isArray(v) &&
    v.length <= 256 &&
    v.every(
      (p) =>
        Array.isArray(p) && p.length === 2 && typeof p[0] === "string" && typeof p[1] === "string",
    )
  );
}

export interface ResponseFrame {
  type: "response";
  id: number;
  status: number;
  headers: HeaderPair[];
  body: Uint8Array<ArrayBuffer>;
}

/** Validates a node `response` frame. Returns null if malformed. */
export function parseResponseFrame(f: Record<string, unknown>): ResponseFrame | null {
  const { id, status, headers, body } = f;
  if (!isU32(id)) return null;
  if (typeof status !== "number" || !Number.isInteger(status) || status < 100 || status > 599) {
    return null;
  }
  if (headers !== undefined && !isHeaderPairs(headers)) return null;
  let bytes: Uint8Array<ArrayBuffer> = new Uint8Array(0);
  if (body !== undefined && body !== null) {
    if (typeof body !== "string" || body.length > Math.ceil(MAX_RESPONSE_BODY / 3) * 4) return null;
    const decoded = base64ToBytes(body);
    if (decoded === null || decoded.length > MAX_RESPONSE_BODY) return null;
    bytes = decoded;
  }
  return { type: "response", id, status, headers: (headers as HeaderPair[] | undefined) ?? [], body: bytes };
}

/** Close codes a server may send (RFC 6455 7.4). Anything else maps to 1000. */
export function sanitizeCloseCode(code: unknown): number {
  if (typeof code !== "number" || !Number.isInteger(code)) return 1000;
  if (code >= 3000 && code <= 4999) return code;
  if (code >= 1000 && code <= 1014 && code !== 1004 && code !== 1005 && code !== 1006) return code;
  return 1000;
}

/** Closes a socket, ignoring errors (already closed, bad code, ...). */
export function safeClose(ws: WebSocket, code: number, reason = ""): void {
  try {
    ws.close(code, reason.slice(0, 120));
  } catch {
    try {
      ws.close();
    } catch {
      // already closed
    }
  }
}

export function safeSend(ws: WebSocket, msg: string): boolean {
  try {
    ws.send(msg);
    return true;
  } catch {
    return false;
  }
}

export function signedMessage(nonce: string, name: string | null): Uint8Array {
  return new TextEncoder().encode(`${SIGNATURE_CONTEXT}:${nonce}:${name ?? ""}`);
}

/** Ed25519 verify with WebCrypto. Never throws. */
export async function verifyHello(
  publicKey: string,
  nonce: string,
  name: string | null,
  signature: string,
): Promise<boolean> {
  const pk = base64UrlToBytes(publicKey);
  const sig = base64UrlToBytes(signature);
  if (pk === null || pk.length !== 32 || sig === null || sig.length !== 64) return false;
  try {
    const key = await crypto.subtle.importKey("raw", pk, { name: "Ed25519" }, false, ["verify"]);
    return await crypto.subtle.verify({ name: "Ed25519" }, key, sig, signedMessage(nonce, name));
  } catch {
    return false;
  }
}

export function randomNonce(): string {
  const b = new Uint8Array(32);
  crypto.getRandomValues(b);
  return bytesToBase64Url(b);
}
