import { env } from "cloudflare:workers";
import { describe, expect, it } from "vitest";
import { sha256B64Url, sha256Hex } from "../src/crypto";
import { route } from "../src/index";
import {
  attackerKeyPair,
  baseClaims,
  callback,
  CLIENT_ID,
  DASH,
  get,
  mockGoogle,
  signIn,
  signJwt,
  startAuth,
  type Started,
} from "./google";
import { accountsStub } from "./helpers";

/** Runs one callback with an ID token built from `claims(started)`. */
async function callbackWith(
  claims: (st: Started) => Record<string, unknown>,
  opts: { key?: CryptoKeyPair; state?: (st: Started) => string; cookie?: (st: Started) => string } = {},
): Promise<Response> {
  const st = await startAuth();
  const g = await mockGoogle(() => signJwt(claims(st), opts.key ? { key: opts.key } : {}));
  try {
    return await callback(
      st,
      { code: "c", state: opts.state ? opts.state(st) : st.state },
      opts.cookie ? opts.cookie(st) : undefined,
    );
  } finally {
    g.restore();
  }
}

function setCookies(res: Response): string {
  return res.headers.getSetCookie().join("\n");
}

describe("Google sign-in", () => {
  it("starts the flow with PKCE S256, state, nonce and the exact redirect URI", async () => {
    const st = await startAuth();
    const p = st.location.searchParams;
    expect(st.location.origin + st.location.pathname).toBe("https://accounts.google.com/o/oauth2/v2/auth");
    expect(p.get("client_id")).toBe(CLIENT_ID);
    expect(p.get("redirect_uri")).toBe("https://dashboard.quaxar.xyz/auth/callback");
    expect(p.get("response_type")).toBe("code");
    expect(p.get("scope")).toBe("openid email profile");
    expect(p.get("code_challenge_method")).toBe("S256");
    expect(st.state).toMatch(/^[A-Za-z0-9_-]{43}$/);
    expect(st.nonce).toMatch(/^[A-Za-z0-9_-]{43}$/);
    const res = await fetchStart();
    const c = res.headers.get("set-cookie")!;
    expect(c).toMatch(/^__Host-qx_oauth=/);
    expect(c).toContain("Secure");
    expect(c).toContain("HttpOnly");
    expect(c).toContain("SameSite=Lax");
    expect(c).toContain("Path=/");
    expect(c).toContain("Max-Age=600");
    expect(c).not.toMatch(/Domain=/i);
  });

  it("a good ID token creates a session (hash stored only) with strict cookie attributes", async () => {
    const s = await signIn({ name: "Ada", email: "Ada@Example.com" });
    expect(s.res.status).toBe(303);
    expect(s.res.headers.get("location")).toBe("/");
    const sc = setCookies(s.res);
    const line = sc.split("\n").find((l) => l.startsWith("__Host-qx_session="))!;
    expect(line).toContain("Secure");
    expect(line).toContain("HttpOnly");
    expect(line).toContain("SameSite=Lax");
    expect(line).toContain("Path=/");
    expect(line).toContain("Max-Age=2592000");
    expect(line).not.toMatch(/Domain=/i);
    // The state cookie is cleared.
    expect(sc).toMatch(/__Host-qx_oauth=; [^\n]*Max-Age=0/);

    const id = s.cookie.slice("__Host-qx_session=".length);
    const { runInDurableObject } = await import("cloudflare:test");
    await runInDurableObject(accountsStub(), async (_i, state) => {
      const rows = state.storage.sql.exec<{ id_hash: string }>("SELECT id_hash FROM sessions WHERE sub = ?", s.sub).toArray();
      expect(rows).toEqual([{ id_hash: await sha256Hex(id) }]);
      const user = state.storage.sql.exec<{ email: string; name: string }>("SELECT email, name FROM users WHERE sub = ?", s.sub).one();
      expect(user).toEqual({ email: "ada@example.com", name: "Ada" });
    });
    const page = await (await get("/", s)).text();
    expect(page).toContain("Hello, Ada");
  });

  it("sends the client secret and the PKCE verifier to the token endpoint", async () => {
    const st = await startAuth();
    const g = await mockGoogle(() => signJwt(baseClaims(st.nonce)));
    try {
      const res = await callback(st, { code: "the-code", state: st.state });
      expect(res.status).toBe(303);
      const body = g.calls[0]!.body;
      expect(body.get("client_secret")).toBe("test-client-secret");
      expect(body.get("client_id")).toBe(CLIENT_ID);
      expect(body.get("code")).toBe("the-code");
      expect(body.get("grant_type")).toBe("authorization_code");
      expect(body.get("redirect_uri")).toBe("https://dashboard.quaxar.xyz/auth/callback");
      expect(await sha256B64Url(body.get("code_verifier")!)).toBe(st.challenge);
    } finally {
      g.restore();
    }
  });

  const rejected: [string, (st: Started) => Record<string, unknown>][] = [
    ["wrong aud", (st) => baseClaims(st.nonce, { aud: "someone-else.apps.googleusercontent.com" })],
    ["wrong iss", (st) => baseClaims(st.nonce, { iss: "https://evil.example" })],
    ["expired", (st) => baseClaims(st.nonce, { exp: Math.floor(Date.now() / 1000) - 10 })],
    ["iat in the future", (st) => baseClaims(st.nonce, { iat: Math.floor(Date.now() / 1000) + 3600 })],
    ["wrong nonce", () => baseClaims("not-the-nonce")],
    ["email_verified=false", (st) => baseClaims(st.nonce, { email_verified: false })],
    ["no email_verified", (st) => baseClaims(st.nonce, { email_verified: undefined })],
  ];
  for (const [label, claims] of rejected) {
    it(`rejects an ID token with ${label}`, async () => {
      const res = await callbackWith(claims);
      expect(res.status).toBe(400);
      expect(setCookies(res)).not.toContain("__Host-qx_session=");
    });
  }

  it("rejects an ID token with a bad signature", async () => {
    const res = await callbackWith((st) => baseClaims(st.nonce), { key: await attackerKeyPair() });
    expect(res.status).toBe(400);
    expect(setCookies(res)).not.toContain("__Host-qx_session=");
  });

  it("rejects a bad state, a missing or forged state cookie", async () => {
    const wrong = await callbackWith((st) => baseClaims(st.nonce), { state: () => "x".repeat(43) });
    expect(wrong.status).toBe(400);
    const noCookie = await callbackWith((st) => baseClaims(st.nonce), { cookie: () => "" });
    expect(noCookie.status).toBe(400);
    const forged = await callbackWith((st) => baseClaims(st.nonce), {
      cookie: (st) => `__Host-qx_oauth=${st.oauthCookie.split(".")[0]}.AAAA`,
    });
    expect(forged.status).toBe(400);
    for (const r of [wrong, noCookie, forged]) expect(setCookies(r)).not.toContain("__Host-qx_session=");
  });

  it("does not accept an alg other than RS256", async () => {
    const st = await startAuth();
    const g = await mockGoogle(async () => {
      const t = await signJwt(baseClaims(st.nonce), { alg: "none" });
      return t;
    });
    try {
      expect((await callback(st, { code: "c", state: st.state })).status).toBe(400);
    } finally {
      g.restore();
    }
  });

  it("returns to the link page after sign-in only for a valid user code", async () => {
    const s = await signIn({}, "bcdf-ghjk");
    expect(s.res.headers.get("location")).toBe("/link?code=BCDF-GHJK");
    const t = await signIn({}, "https://evil.example/");
    expect(t.res.headers.get("location")).toBe("/");
  });

  it("sign-out deletes the session row", async () => {
    const s = await signIn();
    const { post } = await import("./google");
    const res = await post("/auth/logout", {}, s);
    expect(res.status).toBe(303);
    expect(setCookies(res)).toMatch(/__Host-qx_session=; [^\n]*Max-Age=0/);
    expect((await (await get("/", s)).text())).toContain("Sign in with Google");
  });

  it('shows "sign-in is not configured" instead of failing open when secrets are missing', async () => {
    for (const broken of [
      { ...env, GOOGLE_CLIENT_SECRET: "" },
      { ...env, SESSION_SECRET: "" },
      { ...env, SESSION_SECRET: "too-short" },
    ]) {
      for (const path of ["/", "/auth/start", "/auth/callback?code=a&state=b", "/admin", "/tokens"]) {
        const res = await route(new Request(`${DASH}${path}`), broken);
        expect(res.status, path).toBe(503);
        expect(await res.text()).toContain("Sign-in is not configured");
      }
      // The public pages and the relay keep working.
      expect((await route(new Request(`${DASH}/privacy`), broken)).status).toBe(200);
    }
  });
});

function fetchStart(): Promise<Response> {
  return get("/auth/start");
}
