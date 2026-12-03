// Device linking endpoints on tunnel.<base> ("Linking a node" in the spec).
//   POST /v1/link/start   {"public_key","timestamp","signature"}
//   POST /v1/link/poll    {"link_code"}
//   POST /v1/link/remove  {"public_key","timestamp","signature"}
// Errors: {"error":"<code>","message":"..."} with 400 (bad_request,
// stale_timestamp), 401 (bad_signature), 409 (replayed), 413, 429
// (rate_limited) or 503 (unavailable).

import { ACCOUNTS_INSTANCE, LINK_POLL_INTERVAL_S, LINK_TTL_MS } from "./accounts";
import { randomId, sha256Hex, verifyEd25519 } from "./crypto";
import { isPublicKey, readBounded } from "./protocol";
import { REGISTRY_INSTANCE } from "./registry";

export const LINK_CONTEXT = "quaxar-link-v1";
export const UNLINK_CONTEXT = "quaxar-unlink-v1";
export const TIMESTAMP_WINDOW_S = 300;
const MAX_BODY = 4096;
const LINK_CODE_RE = /^[A-Za-z0-9_-]{43}$/;

function json(status: number, body: unknown, extra: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "content-type": "application/json",
      "cache-control": "no-store",
      "x-content-type-options": "nosniff",
      ...extra,
    },
  });
}

function err(status: number, error: string, message: string): Response {
  return json(status, { error, message });
}

async function readJson(request: Request): Promise<Record<string, unknown> | Response> {
  if (request.method !== "POST") return err(405, "bad_request", "use POST");
  const declared = Number(request.headers.get("content-length") ?? "0");
  if (declared > MAX_BODY) return err(413, "bad_request", "body too large");
  const body = await readBounded(request.body, MAX_BODY);
  if (body === null) return err(413, "bad_request", "body too large");
  try {
    const v: unknown = JSON.parse(new TextDecoder().decode(body));
    if (typeof v === "object" && v !== null && !Array.isArray(v)) return v as Record<string, unknown>;
  } catch {
    // fall through
  }
  return err(400, "bad_request", "body must be a JSON object");
}

interface Signed {
  key: string;
  sigHash: string;
}

/** Checks `{public_key, timestamp, signature}` signed over `<context>:<key>:<ts>`. */
async function checkSigned(f: Record<string, unknown>, context: string): Promise<Signed | Response> {
  const { public_key: key, timestamp: ts, signature: sig } = f;
  if (!isPublicKey(key) || typeof sig !== "string" || sig.length > 128) {
    return err(400, "bad_request", "public_key and signature are required");
  }
  if (typeof ts !== "number" || !Number.isSafeInteger(ts)) {
    return err(400, "bad_request", "timestamp must be unix seconds");
  }
  const now = Math.floor(Date.now() / 1000);
  if (Math.abs(now - ts) > TIMESTAMP_WINDOW_S) {
    return err(400, "stale_timestamp", `timestamp must be within ${TIMESTAMP_WINDOW_S} s of ${now}`);
  }
  if (!(await verifyEd25519(key, `${context}:${key}:${ts}`, sig))) {
    return err(401, "bad_signature", "signature does not verify");
  }
  return { key, sigHash: await sha256Hex(`${context}:${sig}`) };
}

/**
 * `rk` is the caller's rate key (IPv4 address or IPv6 /64) and `country`
 * its Cloudflare country; both are shown on the approval page.
 */
export async function handleLink(
  request: Request,
  path: string,
  env: Env,
  rk: string,
  country: string | null,
): Promise<Response> {
  const accounts = env.ACCOUNTS.getByName(ACCOUNTS_INSTANCE);
  const f = await readJson(request);
  if (f instanceof Response) return f;

  if (path === "/v1/link/start") {
    const s = await checkSigned(f, LINK_CONTEXT);
    if (s instanceof Response) return s;
    const linkCode = randomId(32);
    const res = await accounts.linkStart({
      pubkey: s.key,
      rateKey: rk,
      country,
      codeHash: await sha256Hex(linkCode),
      sigHash: s.sigHash,
    });
    if (!res.ok) {
      return res.code === "replayed"
        ? err(409, "replayed", res.message)
        : err(429, "rate_limited", res.message);
    }
    return json(200, {
      link_code: linkCode,
      user_code: res.userCode,
      url: `https://${env.DASHBOARD_HOST}/link?code=${res.userCode}`,
      expires_in: LINK_TTL_MS / 1000,
      interval: LINK_POLL_INTERVAL_S,
    });
  }

  if (path === "/v1/link/poll") {
    const code = f.link_code;
    if (typeof code !== "string" || !LINK_CODE_RE.test(code)) {
      return err(400, "bad_request", "link_code is required");
    }
    return json(200, await accounts.linkPoll(await sha256Hex(code)));
  }

  if (path === "/v1/link/remove") {
    const s = await checkSigned(f, UNLINK_CONTEXT);
    if (s instanceof Response) return s;
    const res = await accounts.unlinkSigned(s.key, s.sigHash);
    if (!res.ok) return err(409, "replayed", "this signed request was already used");
    if (res.sub !== null) await detachAndEvict(env, s.key);
    return json(200, { status: res.sub !== null ? "unlinked" : "not_linked" });
  }

  return err(404, "bad_request", "not found");
}

/** The key left its account: detach its custom name and drop the live tunnel. */
export async function detachAndEvict(env: Env, key: string): Promise<void> {
  const name = await env.REGISTRY.getByName(REGISTRY_INSTANCE).detachKey(key);
  if (name !== null) await env.TUNNEL.getByName(name).evict(key);
}
