// Google OpenID Connect (authorization code flow with PKCE S256).
// See "Google sign-in" in docs/design/2026-12-03-public-urls.md.

import type { Profile } from "./accounts";
import { randomId, safeEqual, sha256B64Url, signValue, verifyValue } from "./crypto";
import { base64UrlToBytes } from "./protocol";

export const GOOGLE_AUTH_URL = "https://accounts.google.com/o/oauth2/v2/auth";
export const GOOGLE_TOKEN_URL = "https://oauth2.googleapis.com/token";
export const GOOGLE_JWKS_URL = "https://www.googleapis.com/oauth2/v3/certs";
export const GOOGLE_ISSUERS: readonly string[] = ["https://accounts.google.com", "accounts.google.com"];
export const AVATAR_PREFIX = "https://lh3.googleusercontent.com/";

export const OAUTH_COOKIE = "__Host-qx_oauth";
export const OAUTH_TTL_S = 600;
const CLOCK_SKEW_S = 300;

export interface OidcConfig {
  clientId: string;
  clientSecret: string;
  sessionSecret: string;
  dashboardHost: string;
  redirectUri: string;
}

/** Null when sign-in is not configured (missing secrets): never fail open. */
export function oidcConfig(env: Env): OidcConfig | null {
  const clientId = typeof env.GOOGLE_CLIENT_ID === "string" ? env.GOOGLE_CLIENT_ID.trim() : "";
  const clientSecret = typeof env.GOOGLE_CLIENT_SECRET === "string" ? env.GOOGLE_CLIENT_SECRET : "";
  const sessionSecret = typeof env.SESSION_SECRET === "string" ? env.SESSION_SECRET : "";
  const dashboardHost = typeof env.DASHBOARD_HOST === "string" ? env.DASHBOARD_HOST.trim() : "";
  if (!clientId || !clientSecret || sessionSecret.length < 32 || !dashboardHost) return null;
  return {
    clientId,
    clientSecret,
    sessionSecret,
    dashboardHost,
    redirectUri: `https://${dashboardHost}/auth/callback`,
  };
}

export class OidcError extends Error {}

/** Contents of the signed `__Host-qx_oauth` cookie. */
export interface OAuthState {
  state: string;
  nonce: string;
  verifier: string;
  exp: number;
  /** Validated link user code to return to after sign-in, or "". */
  next: string;
}

/** Builds the Google authorization URL and the signed state cookie value. */
export async function startLogin(
  cfg: OidcConfig,
  next: string,
): Promise<{ location: string; cookie: string }> {
  const st: OAuthState = {
    state: randomId(32),
    nonce: randomId(32),
    verifier: randomId(48),
    exp: Math.floor(Date.now() / 1000) + OAUTH_TTL_S,
    next,
  };
  const url = new URL(GOOGLE_AUTH_URL);
  url.searchParams.set("client_id", cfg.clientId);
  url.searchParams.set("redirect_uri", cfg.redirectUri);
  url.searchParams.set("response_type", "code");
  url.searchParams.set("scope", "openid email profile");
  url.searchParams.set("state", st.state);
  url.searchParams.set("nonce", st.nonce);
  url.searchParams.set("code_challenge", await sha256B64Url(st.verifier));
  url.searchParams.set("code_challenge_method", "S256");
  url.searchParams.set("prompt", "select_account");
  return { location: url.toString(), cookie: await signValue(cfg.sessionSecret, "oauth", st) };
}

/** Verifies the cookie signature and expiry. */
export async function readOAuthState(cfg: OidcConfig, cookie: string | null): Promise<OAuthState | null> {
  if (!cookie) return null;
  const v = (await verifyValue(cfg.sessionSecret, "oauth", cookie)) as Partial<OAuthState> | null;
  if (
    !v ||
    typeof v.state !== "string" ||
    typeof v.nonce !== "string" ||
    typeof v.verifier !== "string" ||
    typeof v.exp !== "number" ||
    typeof v.next !== "string"
  ) {
    return null;
  }
  if (v.exp < Math.floor(Date.now() / 1000)) return null;
  return v as OAuthState;
}

/** Exchanges the authorization code for an ID token (client secret + PKCE verifier). */
export async function exchangeCode(cfg: OidcConfig, code: string, verifier: string): Promise<string> {
  const body = new URLSearchParams({
    code,
    client_id: cfg.clientId,
    client_secret: cfg.clientSecret,
    redirect_uri: cfg.redirectUri,
    grant_type: "authorization_code",
    code_verifier: verifier,
  });
  let res: Response;
  try {
    res = await fetch(GOOGLE_TOKEN_URL, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded", accept: "application/json" },
      body,
    });
  } catch {
    throw new OidcError("token endpoint unreachable");
  }
  const text = await res.text();
  if (!res.ok) throw new OidcError(`token endpoint returned ${res.status}`);
  if (text.length > 65_536) throw new OidcError("token response too large");
  let json: unknown;
  try {
    json = JSON.parse(text);
  } catch {
    throw new OidcError("token response is not JSON");
  }
  const idToken = (json as { id_token?: unknown } | null)?.id_token;
  if (typeof idToken !== "string") throw new OidcError("no id_token");
  return idToken;
}

// ------------------------------------------------------------------ JWKS

interface JwksCache {
  keys: Map<string, CryptoKey>;
  fetchedAt: number;
  expiresAt: number;
}

// Google's signing keys, shared by every request in this isolate. They are
// public data, not request state; refreshed per Cache-Control max-age.
let jwksCache: JwksCache | null = null;

/** Test hook: forget cached keys. */
export function resetJwksCache(): void {
  jwksCache = null;
}

function maxAge(cacheControl: string | null): number {
  const m = /max-age=(\d+)/i.exec(cacheControl ?? "");
  const s = m ? Number(m[1]) : 3600;
  return Math.min(Math.max(s, 60), 86_400);
}

async function fetchJwks(now: number): Promise<JwksCache> {
  let res: Response;
  try {
    res = await fetch(GOOGLE_JWKS_URL, { headers: { accept: "application/json" } });
  } catch {
    throw new OidcError("JWKS unreachable");
  }
  if (!res.ok) throw new OidcError(`JWKS returned ${res.status}`);
  const text = await res.text();
  if (text.length > 65_536) throw new OidcError("JWKS too large");
  let json: { keys?: unknown };
  try {
    json = JSON.parse(text) as { keys?: unknown };
  } catch {
    throw new OidcError("JWKS is not JSON");
  }
  const keys = new Map<string, CryptoKey>();
  if (Array.isArray(json.keys)) {
    for (const k of json.keys.slice(0, 20) as Record<string, unknown>[]) {
      if (k.kty !== "RSA" || typeof k.kid !== "string" || typeof k.n !== "string" || typeof k.e !== "string") {
        continue;
      }
      if (k.alg !== undefined && k.alg !== "RS256") continue;
      try {
        const key = await crypto.subtle.importKey(
          "jwk",
          { kty: "RSA", n: k.n, e: k.e },
          { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" },
          false,
          ["verify"],
        );
        keys.set(k.kid, key);
      } catch {
        // skip a malformed key
      }
    }
  }
  return { keys, fetchedAt: now, expiresAt: now + maxAge(res.headers.get("cache-control")) * 1000 };
}

async function signingKey(kid: string): Promise<CryptoKey> {
  const now = Date.now();
  if (jwksCache === null || jwksCache.expiresAt <= now) jwksCache = await fetchJwks(now);
  let key = jwksCache.keys.get(kid);
  // Google rotates keys: refetch once for an unknown kid, at most every 60 s.
  if (!key && now - jwksCache.fetchedAt > 60_000) {
    jwksCache = await fetchJwks(now);
    key = jwksCache.keys.get(kid);
  }
  if (!key) throw new OidcError("unknown signing key");
  return key;
}

function decodeJson(seg: string): Record<string, unknown> {
  const bytes = base64UrlToBytes(seg);
  if (bytes === null) throw new OidcError("bad JWT encoding");
  let v: unknown;
  try {
    v = JSON.parse(new TextDecoder().decode(bytes));
  } catch {
    throw new OidcError("bad JWT JSON");
  }
  if (typeof v !== "object" || v === null || Array.isArray(v)) throw new OidcError("bad JWT JSON");
  return v as Record<string, unknown>;
}

/** Verifies a Google ID token and returns the profile. Throws OidcError. */
export async function verifyIdToken(cfg: OidcConfig, idToken: string, nonce: string): Promise<Profile> {
  if (idToken.length > 16_384) throw new OidcError("ID token too large");
  const parts = idToken.split(".");
  if (parts.length !== 3) throw new OidcError("malformed ID token");
  const [h, p, s] = parts as [string, string, string];
  const header = decodeJson(h);
  if (header.alg !== "RS256" || typeof header.kid !== "string") throw new OidcError("unexpected JWT alg");
  const sig = base64UrlToBytes(s);
  if (sig === null) throw new OidcError("bad signature encoding");
  const key = await signingKey(header.kid);
  const ok = await crypto.subtle.verify(
    { name: "RSASSA-PKCS1-v1_5" },
    key,
    sig,
    new TextEncoder().encode(`${h}.${p}`),
  );
  if (!ok) throw new OidcError("bad signature");

  const c = decodeJson(p);
  const now = Math.floor(Date.now() / 1000);
  if (typeof c.iss !== "string" || !GOOGLE_ISSUERS.includes(c.iss)) throw new OidcError("wrong iss");
  const aud = c.aud;
  if (typeof aud === "string") {
    if (aud !== cfg.clientId) throw new OidcError("wrong aud");
  } else if (Array.isArray(aud)) {
    if (!aud.includes(cfg.clientId) || c.azp !== cfg.clientId) throw new OidcError("wrong aud");
  } else {
    throw new OidcError("wrong aud");
  }
  if (typeof c.exp !== "number" || c.exp <= now) throw new OidcError("expired");
  if (typeof c.iat !== "number" || c.iat > now + CLOCK_SKEW_S) throw new OidcError("bad iat");
  if (typeof c.nonce !== "string" || !safeEqual(c.nonce, nonce)) throw new OidcError("wrong nonce");
  if (c.email_verified !== true && c.email_verified !== "true") throw new OidcError("email not verified");
  if (typeof c.sub !== "string" || c.sub.length === 0 || c.sub.length > 255) throw new OidcError("bad sub");
  if (typeof c.email !== "string" || c.email.length > 320 || !c.email.includes("@")) {
    throw new OidcError("bad email");
  }
  const name = typeof c.name === "string" ? c.name.slice(0, 200) : "";
  const picture =
    typeof c.picture === "string" && c.picture.startsWith(AVATAR_PREFIX) && c.picture.length <= 2048
      ? c.picture
      : null;
  return { sub: c.sub, email: c.email.toLowerCase(), emailVerified: true, name, picture };
}
