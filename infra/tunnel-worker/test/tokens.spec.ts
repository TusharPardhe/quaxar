import { env } from "cloudflare:workers";
import { runInDurableObject } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import { sha256Hex } from "../src/crypto";
import { utcDay } from "../src/tiers";
import type { Tunnel } from "../src/tunnel";
import { get, post, signIn, type Session } from "./google";
import { accountsStub, apiNode, fetchWorker, freshIp, Peer, type Frame } from "./helpers";

async function createToken(s: Session, name = "my token"): Promise<string> {
  const res = await post("/tokens/create", { name }, s);
  expect(res.status).toBe(200);
  const m = /<code id="new-token" class="secret">(qx_[A-Za-z0-9_-]{43})<\/code>/.exec(await res.text());
  expect(m).not.toBeNull();
  return m![1]!;
}

// API keys, tiers and quotas apply on the hosted API (api.quaxar.xyz) only,
// served here by the test operator node. Self-hosted names: traffic.spec.ts
// and hosted-api.spec.ts.
async function liveApi() {
  const { peer, base } = await apiNode();
  return { peer, name: "api", base };
}

/** Answers every request frame with 200 and records the frames. */
function autoRespond(peer: Peer): { frames: Frame[]; stop: () => void } {
  const frames: Frame[] = [];
  let stop = false;
  void (async () => {
    while (!stop) {
      let f: Frame;
      try {
        f = await peer.next(5000);
      } catch {
        return;
      }
      if (f.type === "request") {
        frames.push(f);
        peer.send({
          type: "response",
          id: f.id,
          status: 200,
          headers: [["x-quaxar-quota-remaining", "999999999"]],
          body: "",
        });
      }
    }
  })();
  return { frames, stop: () => (stop = true) };
}

describe("API keys on the hosted API", () => {
  it("shows the secret once and stores only its hash", async () => {
    const s = await signIn();
    const token = await createToken(s, "explorer");
    const list = await (await get("/keys", s)).text();
    expect(list).toContain("explorer");
    expect(list).toContain(token.slice(0, 7));
    expect(list).not.toContain(token);
    await runInDurableObject(accountsStub(), async (_i, state) => {
      const rows = state.storage.sql.exec("SELECT * FROM tokens WHERE sub = ?", s.sub).toArray();
      expect(rows).toHaveLength(1);
      expect(rows[0]!.hash).toBe(await sha256Hex(token));
      expect(JSON.stringify(rows)).not.toContain(token);
    });
  });

  it("a valid key gets its tier's rate, not the per-IP fair-use rate, and is never forwarded", async () => {
    const s = await signIn();
    // Standard (20/s per token) is above the anonymous 5/s per IP, so more
    // than 5 successes show the token is not held to the per-IP bucket.
    await runInDurableObject(accountsStub(), (_i, state) => {
      state.storage.sql.exec("UPDATE users SET tier = 'standard' WHERE sub = ?", s.sub);
    });
    const token = await createToken(s);
    const { peer, base } = await liveApi();
    const r = autoRespond(peer);
    const ip = freshIp();
    const results = await Promise.all(
      Array.from({ length: 20 }, (_, i) =>
        fetchWorker(`${base}/`, {
          headers:
            i % 2 === 0
              ? { "cf-connecting-ip": ip, "x-quaxar-token": token }
              : { "cf-connecting-ip": ip, authorization: `Bearer ${token}` },
        }),
      ),
    );
    // Anonymous is 5/s per IP; the standard tier is 20/s per token.
    expect(results.filter((x) => x.status === 200).length).toBeGreaterThan(5);
    const ok = results.find((x) => x.status === 200)!;
    expect(ok.headers.get("x-quaxar-quota-limit")).toBe("100000");
    // The node cannot fake the relay's quota headers.
    expect(Number(ok.headers.get("x-quaxar-quota-remaining"))).toBeLessThan(100000);
    for (const f of r.frames) {
      const names = (f.headers as [string, string][]).map(([k]) => k);
      expect(names).not.toContain("authorization");
      expect(names).not.toContain("x-quaxar-token");
      expect(JSON.stringify(f)).not.toContain(token);
    }
    r.stop();
    peer.ws.close();
  });

  it("an invalid, malformed or revoked key gets 401 JSON", async () => {
    const s = await signIn();
    const token = await createToken(s);
    const { peer, name, base } = await liveApi();
    const r = autoRespond(peer);
    expect((await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": token } })).status).toBe(200);
    const malformed = await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": "nope" } });
    expect(malformed.status).toBe(401);
    expect(await malformed.json()).toMatchObject({ error: "invalid_api_key" });
    const unknown = await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": `qx_${"A".repeat(43)}` } });
    expect(unknown.status).toBe(401);
    expect(unknown.headers.get("content-type")).toBe("application/json");
    expect(await unknown.json()).toMatchObject({ error: "invalid_api_key" });
    expect((await fetchWorker(`${base}/`, { headers: { authorization: "Bearer qx_short" } })).status).toBe(401);
    // Other Authorization schemes are not an API key: 401, key required.
    const basic = await fetchWorker(`${base}/`, { headers: { authorization: "Basic dXNlcjpwYXNz" } });
    expect(basic.status).toBe(401);
    expect(await basic.json()).toMatchObject({ error: "api_key_required" });

    const id = (await accountsStub().listTokens(s.sub))[0]!.id;
    expect((await post("/tokens/revoke", { id }, s)).status).toBe(303);
    // The api Tunnel caches a lookup for up to 60 s (documented); after the
    // cache expires it refuses the revoked key, and the node sees nothing.
    await runInDurableObject(env.TUNNEL.getByName(name), (inst: Tunnel) => inst.expireTokenCache());
    const res = await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": token } });
    expect(res.status).toBe(401);
    expect(res.headers.get("www-authenticate")).toContain("Bearer");
    r.stop();
    expect(await peer.silentFor(100)).toBe(true);
    peer.ws.close();
  });

  it("a client cannot inject the internal key-hash header", async () => {
    const s = await signIn();
    const token = await createToken(s);
    const { peer, base } = await liveApi();
    // A request carrying only a forged internal header has no key: 401.
    const res = await fetchWorker(`${base}/`, { headers: { "x-quaxar-token-hash": await sha256Hex(token) } });
    expect(res.status).toBe(401);
    expect(res.headers.get("x-quaxar-quota-limit")).toBeNull();
    expect(await peer.silentFor(100)).toBe(true);
    peer.ws.close();
  });

  it("a key over its daily quota gets 429 with Retry-After and quota headers", async () => {
    const s = await signIn();
    const token = await createToken(s);
    const id = (await accountsStub().listTokens(s.sub))[0]!.id;
    await accountsStub().addUsage([{ id, day: utcDay(Date.now()), n: 10_000 }]);
    const { peer, base } = await liveApi();
    const res = await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": token } });
    expect(res.status).toBe(429);
    expect(Number(res.headers.get("retry-after"))).toBeGreaterThan(0);
    expect(Number(res.headers.get("retry-after"))).toBeLessThanOrEqual(86_400);
    expect(res.headers.get("x-quaxar-quota-limit")).toBe("10000");
    expect(res.headers.get("x-quaxar-quota-remaining")).toBe("0");
    expect(await res.json()).toMatchObject({ error: "daily_quota_exceeded" });
    expect(await peer.silentFor(100)).toBe(true);
    peer.ws.close();
  });

  it("an upgraded tier raises the daily quota", async () => {
    const s = await signIn();
    const token = await createToken(s);
    const id = (await accountsStub().listTokens(s.sub))[0]!.id;
    await accountsStub().addUsage([{ id, day: utcDay(Date.now()), n: 10_000 }]);
    await runInDurableObject(accountsStub(), (_i, state) => {
      state.storage.sql.exec("UPDATE users SET tier = 'standard' WHERE sub = ?", s.sub);
    });
    const { peer, base } = await liveApi();
    const r = autoRespond(peer);
    const res = await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": token } });
    expect(res.status).toBe(200);
    expect(res.headers.get("x-quaxar-quota-limit")).toBe("100000");
    r.stop();
    peer.ws.close();
  });

  it("counts usage in the Tunnel and flushes aggregated totals to Accounts", async () => {
    const s = await signIn();
    const token = await createToken(s, "counted");
    const { peer, name, base } = await liveApi();
    const r = autoRespond(peer);
    for (let i = 0; i < 5; i++) {
      expect((await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": token } })).status).toBe(200);
    }
    await runInDurableObject(env.TUNNEL.getByName(name), (inst: Tunnel) => inst.flushUsage());
    const usage = await accountsStub().usage(s.sub);
    expect(usage).toEqual([{ tokenId: expect.any(String), tokenName: "counted", day: utcDay(Date.now()), count: 5 }]);
    expect(await (await get("/usage", s)).text()).toContain("counted");
    r.stop();
    peer.ws.close();
  });
});
