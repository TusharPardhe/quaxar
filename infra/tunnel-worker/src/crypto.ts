// Small WebCrypto helpers for sessions, tokens, CSRF and signed cookies.

import { base64UrlToBytes, bytesToBase64Url } from "./protocol";

const enc = new TextEncoder();

export function randomBytes(n: number): Uint8Array {
  const b = new Uint8Array(n);
  crypto.getRandomValues(b);
  return b;
}

/** base64url of `n` random bytes. */
export function randomId(n = 32): string {
  return bytesToBase64Url(randomBytes(n));
}

function toHex(buf: ArrayBuffer): string {
  return [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

/** SHA-256 of a UTF-8 string, lower-case hex. */
export async function sha256Hex(s: string): Promise<string> {
  return toHex(await crypto.subtle.digest("SHA-256", enc.encode(s)));
}

/** SHA-256 of a string, base64url (PKCE S256 challenge). */
export async function sha256B64Url(s: string): Promise<string> {
  return bytesToBase64Url(new Uint8Array(await crypto.subtle.digest("SHA-256", enc.encode(s))));
}

async function hmacKey(secret: string): Promise<CryptoKey> {
  return crypto.subtle.importKey("raw", enc.encode(secret), { name: "HMAC", hash: "SHA-256" }, false, [
    "sign",
  ]);
}

/** HMAC-SHA256(secret, msg), base64url. */
export async function hmac(secret: string, msg: string): Promise<string> {
  const sig = await crypto.subtle.sign("HMAC", await hmacKey(secret), enc.encode(msg));
  return bytesToBase64Url(new Uint8Array(sig));
}

/** Constant-time string comparison (lengths are not secret). */
export function safeEqual(a: string, b: string): boolean {
  const x = enc.encode(a);
  const y = enc.encode(b);
  if (x.byteLength !== y.byteLength) return false;
  return crypto.subtle.timingSafeEqual(x, y);
}

/** `<b64url(json)>.<hmac>` with a purpose label mixed into the MAC. */
export async function signValue(secret: string, purpose: string, value: unknown): Promise<string> {
  const body = bytesToBase64Url(enc.encode(JSON.stringify(value)));
  return `${body}.${await hmac(secret, `${purpose}:${body}`)}`;
}

/** Verifies `signValue` output. Returns the parsed value or null. */
export async function verifyValue(secret: string, purpose: string, signed: string): Promise<unknown> {
  if (signed.length > 4096) return null;
  const dot = signed.indexOf(".");
  if (dot <= 0) return null;
  const body = signed.slice(0, dot);
  const mac = signed.slice(dot + 1);
  if (!safeEqual(mac, await hmac(secret, `${purpose}:${body}`))) return null;
  const bytes = base64UrlToBytes(body);
  if (bytes === null) return null;
  try {
    return JSON.parse(new TextDecoder().decode(bytes)) as unknown;
  } catch {
    return null;
  }
}

/** API token: `qx_` + 32 random bytes base64url. */
export const TOKEN_RE = /^qx_[A-Za-z0-9_-]{43}$/;

export function newApiToken(): string {
  return `qx_${randomId(32)}`;
}

/** Ed25519 verify of a UTF-8 message. Never throws. */
export async function verifyEd25519(publicKey: string, message: string, signature: string): Promise<boolean> {
  const pk = base64UrlToBytes(publicKey);
  const sig = base64UrlToBytes(signature);
  if (pk === null || pk.length !== 32 || sig === null || sig.length !== 64) return false;
  try {
    const key = await crypto.subtle.importKey("raw", pk, { name: "Ed25519" }, false, ["verify"]);
    return await crypto.subtle.verify({ name: "Ed25519" }, key, sig, enc.encode(message));
  } catch {
    return false;
  }
}
