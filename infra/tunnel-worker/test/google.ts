// A fake Google for the OIDC tests: an RSA signing key, a JWKS endpoint and
// a token endpoint, served by stubbing global fetch in the test isolate.
// Nothing here talks to the network.

import { env } from "cloudflare:workers";
import { vi } from "vitest";
import { sha256B64Url } from "../src/crypto";
import { GOOGLE_JWKS_URL, GOOGLE_TOKEN_URL } from "../src/oidc";
import { bytesToBase64Url } from "../src/protocol";
import { fetchWorker } from "./helpers";

export const CLIENT_ID = "test-client.apps.googleusercontent.com";
export const DASH = "https://dashboard.quaxar.xyz";
export const KID = "test-kid-1";

const enc = new TextEncoder();

function b64json(v: unknown): string {
  return bytesToBase64Url(enc.encode(JSON.stringify(v)));
}

async function rsaKey(): Promise<CryptoKeyPair> {
  return (await crypto.subtle.generateKey(
    { name: "RSASSA-PKCS1-v1_5", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" },
    true,
    ["sign", "verify"],
  )) as CryptoKeyPair;
}

let googleKey: Promise<CryptoKeyPair> | null = null;
/** The key "Google" signs with (one per test isolate, so the JWKS cache stays valid). */
export function googleKeyPair(): Promise<CryptoKeyPair> {
  googleKey ??= rsaKey();
  return googleKey;
}

let attackerKey: Promise<CryptoKeyPair> | null = null;
export function attackerKeyPair(): Promise<CryptoKeyPair> {
  attackerKey ??= rsaKey();
  return attackerKey;
}

export async function signJwt(
  claims: Record<string, unknown>,
  opts: { key?: CryptoKeyPair; kid?: string; alg?: string } = {},
): Promise<string> {
  const key = opts.key ?? (await googleKeyPair());
  const h = b64json({ alg: opts.alg ?? "RS256", kid: opts.kid ?? KID, typ: "JWT" });
  const p = b64json(claims);
  const sig = await crypto.subtle.sign({ name: "RSASSA-PKCS1-v1_5" }, key.privateKey, enc.encode(`${h}.${p}`));
  return `${h}.${p}.${bytesToBase64Url(new Uint8Array(sig))}`;
}

export function baseClaims(nonce: string, over: Record<string, unknown> = {}): Record<string, unknown> {
  const now = Math.floor(Date.now() / 1000);
  return {
    iss: "https://accounts.google.com",
    aud: CLIENT_ID,
    azp: CLIENT_ID,
    sub: `google-${crypto.randomUUID()}`,
    email: `user-${crypto.randomUUID().slice(0, 8)}@example.com`,
    email_verified: true,
    name: "Test User",
    picture: "https://lh3.googleusercontent.com/a/test-avatar=s96-c",
    iat: now,
    exp: now + 3600,
    nonce,
    ...over,
  };
}

export interface TokenCall {
  body: URLSearchParams;
}

/** Installs the fake Google. `idTokenFor` builds the ID token for a token request. */
export async function mockGoogle(
  idTokenFor: (body: URLSearchParams) => Promise<string> | string,
): Promise<{ calls: TokenCall[]; restore: () => void }> {
  const kp = await googleKeyPair();
  const jwk = (await crypto.subtle.exportKey("jwk", kp.publicKey)) as JsonWebKey;
  const calls: TokenCall[] = [];
  // test/setup.ts installed a fetch spy that throws; stack on top of it.
  const spy = vi.spyOn(globalThis, "fetch");
  const previous = spy.getMockImplementation();
  const guard = (input: RequestInfo | URL, init?: RequestInit): Promise<Response> =>
    previous ? previous(input, init) : Promise.reject(new Error("unexpected network fetch"));
  spy.mockImplementation(async (input, init) => {
    const req = new Request(input as RequestInfo, init as RequestInit);
    if (req.url === GOOGLE_JWKS_URL) {
      return Response.json(
        { keys: [{ kty: "RSA", alg: "RS256", use: "sig", kid: KID, n: jwk.n, e: jwk.e }] },
        { headers: { "cache-control": "public, max-age=3600" } },
      );
    }
    if (req.url === GOOGLE_TOKEN_URL && req.method === "POST") {
      const body = new URLSearchParams(await req.text());
      calls.push({ body });
      return Response.json({ id_token: await idTokenFor(body), access_token: "x", token_type: "Bearer" });
    }
    if (req.url.startsWith("https://accounts.google.com") || req.url.includes("googleapis.com")) {
      throw new Error(`unexpected Google call ${req.url}`);
    }
    return guard(input as RequestInfo, init as RequestInit);
  });
  return { calls, restore: () => spy.mockImplementation(guard) };
}

export interface Started {
  oauthCookie: string;
  state: string;
  nonce: string;
  challenge: string;
  location: URL;
}

/** GET /auth/start: returns the signed state cookie and the Google URL parameters. */
export async function startAuth(next?: string): Promise<Started> {
  const res = await fetchWorker(`${DASH}/auth/start${next ? `?next=${encodeURIComponent(next)}` : ""}`, {
    redirect: "manual",
  });
  if (res.status !== 302) throw new Error(`start: ${res.status}`);
  const location = new URL(res.headers.get("location")!);
  const setCookie = res.headers.get("set-cookie") ?? "";
  const m = /__Host-qx_oauth=([^;]+)/.exec(setCookie);
  if (!m) throw new Error("no oauth cookie");
  return {
    oauthCookie: m[1]!,
    state: location.searchParams.get("state")!,
    nonce: location.searchParams.get("nonce")!,
    challenge: location.searchParams.get("code_challenge")!,
    location,
  };
}

export function callback(st: Started, params: Record<string, string>, cookie = `__Host-qx_oauth=${st.oauthCookie}`) {
  const q = new URLSearchParams(params);
  return fetchWorker(`${DASH}/auth/callback?${q}`, { headers: { cookie }, redirect: "manual" });
}

export interface Session {
  cookie: string;
  csrf: string;
  sub: string;
  email: string;
}

/** Full sign-in through the fake Google. Returns the session cookie and CSRF token. */
export async function signIn(over: Record<string, unknown> = {}, next?: string): Promise<Session & { res: Response }> {
  const st = await startAuth(next);
  const claims = baseClaims(st.nonce, over);
  const g = await mockGoogle(async (body) => {
    if ((await sha256B64Url(body.get("code_verifier") ?? "")) !== st.challenge) throw new Error("PKCE mismatch");
    return signJwt(claims);
  });
  try {
    const res = await callback(st, { code: "auth-code", state: st.state });
    if (res.status !== 303) throw new Error(`callback: ${res.status} ${await res.text()}`);
    const m = /__Host-qx_session=([^;]+)/.exec(res.headers.getSetCookie().join("\n"));
    if (!m) throw new Error("no session cookie");
    const cookie = `__Host-qx_session=${m[1]}`;
    return { cookie, csrf: await csrfFor(cookie), sub: claims.sub as string, email: claims.email as string, res };
  } finally {
    g.restore();
  }
}

/** Reads the CSRF token from a rendered page. */
export async function csrfFor(cookie: string): Promise<string> {
  const page = await (await fetchWorker(`${DASH}/tokens`, { headers: { cookie } })).text();
  const m = /name="csrf" value="([^"]+)"/.exec(page);
  if (!m) throw new Error("no csrf token on the page");
  return m[1]!;
}

/** Form POST to the dashboard, same origin unless overridden. */
export function post(
  path: string,
  fields: Record<string, string>,
  s: { cookie?: string; csrf?: string } | null,
  opts: { origin?: string | null; withCsrf?: boolean } = {},
): Promise<Response> {
  const body = new URLSearchParams(fields);
  if (s?.csrf && opts.withCsrf !== false && !("csrf" in fields)) body.set("csrf", s.csrf);
  const headers: Record<string, string> = { "content-type": "application/x-www-form-urlencoded" };
  if (s?.cookie) headers.cookie = s.cookie;
  const origin = opts.origin === undefined ? DASH : opts.origin;
  if (origin !== null) headers.origin = origin;
  return fetchWorker(`${DASH}${path}`, { method: "POST", headers, body, redirect: "manual" });
}

export function get(path: string, s: { cookie: string } | null = null): Promise<Response> {
  return fetchWorker(`${DASH}${path}`, { headers: s ? { cookie: s.cookie } : {}, redirect: "manual" });
}

export { env };
