import { env } from "cloudflare:workers";
import { runInDurableObject } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import { sha256Hex } from "../src/crypto";
import { utcDay } from "../src/tiers";
import type { Tunnel } from "../src/tunnel";
import { get, post, signIn, type Session } from "./google";
import { accountsStub, fetchWorker, freshIp, freshName, newKeypair, Peer, readyNode, type Frame } from "./helpers";

async function createToken(s: Session, name = "my token"): Promise<string> {
  const res = await post("/tokens/create", { name }, s);
  expect(res.status).toBe(200);
  const m = /<code id="new-token" class="secret">(qx_[A-Za-z0-9_-]{43})<\/code>/.exec(await res.text());
  expect(m).not.toBeNull();
  return m![1]!;
}

async function liveNode() {
  const { peer, name } = await readyNode(await newKeypair(), { name: null });
  return { peer, name, base: `https://${name}.quaxar.xyz` };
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

describe("API tokens", () => {
  it("shows the secret once and stores only its hash", async () => {
    const s = await signIn();
    const token = await createToken(s, "explorer");
    const list = await (await get("/tokens", s)).text();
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

  it("a valid token raises the per-IP limit and is never forwarded to the node", async () => {
    const s = await signIn();
    // Standard (20/s per token) is above the anonymous 5/s per IP, so more
    // than 5 successes show the token is not held to the per-IP bucket.
    await runInDurableObject(accountsStub(), (_i, state) => {
      state.storage.sql.exec("UPDATE users SET tier = 'standard' WHERE sub = ?", s.sub);
    });
    const token = await createToken(s);
    const { peer, base } = await liveNode();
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

  it("an invalid, malformed or revoked token gets 401", async () => {
    const s = await signIn();
    const token = await createToken(s);
    const { peer, name, base } = await liveNode();
    const r = autoRespond(peer);
    expect((await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": token } })).status).toBe(200);
    expect((await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": "nope" } })).status).toBe(401);
    expect((await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": `qx_${"A".repeat(43)}` } })).status).toBe(401);
    expect((await fetchWorker(`${base}/`, { headers: { authorization: "Bearer qx_short" } })).status).toBe(401);
    // Other Authorization schemes are ignored (treated as anonymous).
    expect((await fetchWorker(`${base}/`, { headers: { authorization: "Basic dXNlcjpwYXNz" } })).status).toBe(200);

    const id = (await accountsStub().listTokens(s.sub))[0]!.id;
    expect((await post("/tokens/revoke", { id }, s)).status).toBe(303);
    // Each Tunnel caches a lookup for up to 60 s (documented); a tunnel that
    // has not cached it, or the same one after 60 s, refuses it.
    const other = await liveNode();
    const res = await fetchWorker(`${other.base}/`, { headers: { "x-quaxar-token": token } });
    expect(res.status).toBe(401);
    expect(res.headers.get("www-authenticate")).toContain("Bearer");
    expect(await other.peer.silentFor(100)).toBe(true);
    await runInDurableObject(env.TUNNEL.getByName(name), (inst: Tunnel) => inst.expireTokenCache());
    expect((await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": token } })).status).toBe(401);
    r.stop();
    peer.ws.close();
    other.peer.ws.close();
  });

  it("a client cannot inject the internal token-hash header", async () => {
    const s = await signIn();
    const token = await createToken(s);
    const { peer, base } = await liveNode();
    const r = autoRespond(peer);
    // Anonymous request carrying a forged internal header: treated as anonymous.
    const res = await fetchWorker(`${base}/`, { headers: { "x-quaxar-token-hash": await sha256Hex(token) } });
    expect(res.status).toBe(200);
    expect(res.headers.get("x-quaxar-quota-limit")).toBeNull();
    r.stop();
    peer.ws.close();
  });

  it("a token over its daily quota gets 429 with Retry-After and quota headers", async () => {
    const s = await signIn();
    const token = await createToken(s);
    const id = (await accountsStub().listTokens(s.sub))[0]!.id;
    await accountsStub().addUsage([{ id, day: utcDay(Date.now()), n: 10_000 }]);
    const { peer, base } = await liveNode();
    const res = await fetchWorker(`${base}/`, { headers: { "x-quaxar-token": token } });
    expect(res.status).toBe(429);
    expect(Number(res.headers.get("retry-after"))).toBeGreaterThan(0);
    expect(Number(res.headers.get("retry-after"))).toBeLessThanOrEqual(86_400);
    expect(res.headers.get("x-quaxar-quota-limit")).toBe("10000");
    expect(res.headers.get("x-quaxar-quota-remaining")).toBe("0");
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
    const { peer, base } = await liveNode();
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
    const { peer, name, base } = await liveNode();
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
