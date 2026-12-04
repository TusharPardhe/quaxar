// The product model on the relay: self-hosted names are free (API keys are
// ignored there), and the hosted API at api.quaxar.xyz is the only host with
// keys and tiers, served by an operator node under the reserved name "api".

import { env } from "cloudflare:workers";
import { describe, expect, it } from "vitest";
import { REGISTRY_INSTANCE } from "../src/registry";
import { get, post, signIn, type Session } from "./google";
import {
  API_BASE,
  OPERATOR_PUBLIC_KEY,
  apiNode,
  connectNode,
  fetchWorker,
  freshIp,
  linkKey,
  newKeypair,
  openControl,
  operatorKeypair,
  readyNode,
  type Frame,
  type Peer,
} from "./helpers";

const registry = () => env.REGISTRY.getByName(REGISTRY_INSTANCE);

async function createToken(s: Session): Promise<string> {
  const res = await post("/tokens/create", { name: "k" }, s);
  const m = /<code id="new-token" class="secret">(qx_[A-Za-z0-9_-]{43})<\/code>/.exec(await res.text());
  expect(m).not.toBeNull();
  return m![1]!;
}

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
        peer.send({ type: "response", id: f.id, status: 200, headers: [], body: "" });
      }
    }
  })();
  return { frames, stop: () => (stop = true) };
}

async function waitOffline(): Promise<void> {
  for (let i = 0; i < 50; i++) {
    if (!(await env.TUNNEL.getByName("api").status()).online) return;
    await new Promise((r) => setTimeout(r, 20));
  }
  throw new Error("api tunnel still online");
}

describe("reserved name api: operator keys only", () => {
  it("a non-operator key is refused before the challenge", async () => {
    const { first } = await openControl(await newKeypair(), { name: "api", link: false });
    expect(first).toMatchObject({
      type: "error",
      code: "name_reserved",
      message: "this name is reserved for quaxar-operated nodes",
    });
  });

  it("a non-operator key is refused by the Registry, even with an account", async () => {
    const kp = await newKeypair();
    const sub = await linkKey(kp);
    const res = await registry().claim({
      key: kp.publicKey,
      requested: "api",
      target: "api",
      rateKey: freshIp(),
      account: { sub, suspended: false, tier: "scale" },
    });
    expect(res).toMatchObject({ ok: false, code: "name_reserved" });
  });

  it("a key that only looks like an operator entry is refused (exact match on the list)", async () => {
    const res = await registry().claim({
      key: OPERATOR_PUBLIC_KEY.slice(0, -1) + "A",
      requested: "api",
      target: "api",
      rateKey: freshIp(),
      account: null,
    });
    expect(res).toMatchObject({ ok: false, code: "name_reserved" });
  });

  it("the operator key claims api without an account and it is not a custom name", async () => {
    const { peer, reply } = await connectNode(await operatorKeypair(), { name: "api", link: false });
    expect(reply).toMatchObject({ type: "ready", name: "api", url: API_BASE });
    expect(await registry().ownerOf("api")).toMatchObject({ key: OPERATOR_PUBLIC_KEY, custom: false, account: null });
    expect((await env.TUNNEL.getByName("api").status()).online).toBe(true);
    peer.ws.close();
    await waitOffline();
  });

  it("random names never come out as api", async () => {
    const { peer, name } = await readyNode(await newKeypair(), { name: null });
    expect(name).not.toBe("api");
    peer.ws.close();
  });
});

describe("api.quaxar.xyz", () => {
  it("401 JSON pointing to the dashboard without an API key", async () => {
    for (const init of [{}, { headers: { authorization: "Basic dXNlcjpwYXNz" } }]) {
      const res = await fetchWorker(`${API_BASE}/`, { method: "POST", ...init, body: "{}" });
      expect(res.status).toBe(401);
      expect(res.headers.get("content-type")).toBe("application/json");
      expect(res.headers.get("www-authenticate")).toContain("Bearer");
      expect(res.headers.get("content-security-policy")).toBe("default-src 'none'; sandbox");
      const body = (await res.json()) as { error: string; message: string };
      expect(body.error).toBe("api_key_required");
      expect(body.message).toContain("https://dashboard.quaxar.xyz");
    }
    const ws = await fetchWorker(`${API_BASE}/`, { headers: { upgrade: "websocket" } });
    expect(ws.status).toBe(401);
  });

  it("503 hosted_api_offline when no operator node is connected", async () => {
    const s = await signIn();
    const token = await createToken(s);
    const { peer } = await apiNode();
    peer.ws.close();
    await waitOffline();
    const res = await fetchWorker(`${API_BASE}/`, { headers: { "x-quaxar-token": token } });
    expect(res.status).toBe(503);
    expect(res.headers.get("content-type")).toBe("application/json");
    expect(await res.json()).toMatchObject({ error: "hosted_api_offline" });
    const ws = await fetchWorker(`${API_BASE}/`, { headers: { upgrade: "websocket", "x-quaxar-token": token } });
    expect(ws.status).toBe(503);
  });

  it("serves requests with a key once the operator node is online", async () => {
    const s = await signIn();
    const token = await createToken(s);
    const { peer } = await apiNode();
    const r = autoRespond(peer);
    const res = await fetchWorker(`${API_BASE}/`, { method: "POST", headers: { authorization: `Bearer ${token}` }, body: "{}" });
    expect(res.status).toBe(200);
    expect(res.headers.get("x-quaxar-quota-limit")).toBe("10000");
    expect(r.frames).toHaveLength(1);
    expect(JSON.stringify(r.frames[0])).not.toContain(token);
    r.stop();
    peer.ws.close();
    await waitOffline();
  });

  it("the dashboard shows the hosted API as Not live yet, then Live", async () => {
    const s = await signIn();
    await waitOffline();
    for (const path of ["/", "/keys", "/pricing"]) {
      const text = await (await get(path, s)).text();
      expect(text, path).toContain("Not live yet");
      expect(text, path).toContain("Early access: the hosted API opens once our first API node is online.");
    }
    const { peer } = await apiNode();
    const text = await (await get("/", s)).text();
    expect(text).toContain('<span class="status status-online">Live</span>');
    expect(text).not.toContain("Not live yet");
    peer.ws.close();
    await waitOffline();
  });
});

describe("self-hosted names are free: API keys are ignored", () => {
  it("a valid key on <name>.quaxar.xyz is not used, not counted and not forwarded", async () => {
    const s = await signIn();
    const token = await createToken(s);
    const { peer, name } = await readyNode(await newKeypair(), { name: null });
    const r = autoRespond(peer);
    const ip = freshIp();
    const results = await Promise.all(
      Array.from({ length: 12 }, () =>
        fetchWorker(`https://${name}.quaxar.xyz/`, { headers: { "cf-connecting-ip": ip, "x-quaxar-token": token } }),
      ),
    );
    // Held to the anonymous fair-use rate (5/s per IP), not the key's tier.
    const ok = results.filter((x) => x.status === 200);
    expect(ok.length).toBeGreaterThan(0);
    expect(ok.length).toBeLessThanOrEqual(6);
    expect(results.some((x) => x.status === 429)).toBe(true);
    for (const x of ok) expect(x.headers.get("x-quaxar-quota-limit")).toBeNull();
    for (const f of r.frames) {
      const names = (f.headers as [string, string][]).map(([k]) => k);
      expect(names).not.toContain("x-quaxar-token");
      expect(names).not.toContain("authorization");
      expect(JSON.stringify(f)).not.toContain(token);
    }
    expect(await accountsUsage(s.sub)).toBe(0);
    r.stop();
    peer.ws.close();
  });

  it("a malformed or revoked key on a self-hosted name is not a 401", async () => {
    const { peer, name } = await readyNode(await newKeypair(), { name: null });
    const r = autoRespond(peer);
    const cases: Record<string, string>[] = [
      { "x-quaxar-token": "nope" },
      { authorization: "Bearer qx_short" },
      { "x-quaxar-token": `qx_${"A".repeat(43)}` },
    ];
    for (const headers of cases) {
      const res = await fetchWorker(`https://${name}.quaxar.xyz/`, { headers: { "cf-connecting-ip": freshIp(), ...headers } });
      expect(res.status).toBe(200);
    }
    r.stop();
    peer.ws.close();
  });

  it("the fair-use 429 says so", async () => {
    const { peer, name } = await readyNode(await newKeypair(), { name: null });
    const r = autoRespond(peer);
    const ip = freshIp();
    const results = await Promise.all(
      Array.from({ length: 10 }, () => fetchWorker(`https://${name}.quaxar.xyz/`, { headers: { "cf-connecting-ip": ip } })),
    );
    const limited = results.find((x) => x.status === 429)!;
    expect(await limited.text()).toContain("fair-use limit");
    expect(limited.headers.get("retry-after")).toBe("1");
    r.stop();
    peer.ws.close();
  });
});

async function accountsUsage(sub: string): Promise<number> {
  const { accountsStub } = await import("./helpers");
  return (await accountsStub().usage(sub)).reduce((a, r) => a + r.count, 0);
}
