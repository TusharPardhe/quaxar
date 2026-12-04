import { env } from "cloudflare:workers";
import { runInDurableObject } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import {
  BH_BASIC,
  BH_FREE,
  BH_STANDARD,
  PRICE_POINTS,
  QN_ACCELERATE,
  QN_BUILD,
  QN_SCALE,
  QN_TRIAL,
  differences,
  percentCheaper,
  percentMore,
  times,
} from "../src/compare";
import { REGISTRY_INSTANCE } from "../src/registry";
import { TIERS, TIER_LIMITS, isTier, perMonth, utcDay, type Tier } from "../src/tiers";
import { get, post, signIn, type Session } from "./google";
import { accountsStub, connectNode, fetchWorker, freshIp, freshName, linkKey, linkStart, newKeypair, readyNode, type Peer, type Frame } from "./helpers";

const registry = () => env.REGISTRY.getByName(REGISTRY_INSTANCE);
const randomHash = () => (crypto.randomUUID() + crypto.randomUUID()).replace(/-/g, "");

async function setTier(sub: string, tier: Tier): Promise<void> {
  await runInDurableObject(accountsStub(), (_i, state) => {
    state.storage.sql.exec("UPDATE users SET tier = ? WHERE sub = ?", tier, sub);
  });
}

async function createToken(s: Session, name: string): Promise<string> {
  const res = await post("/tokens/create", { name }, s);
  const m = /<code id="new-token" class="secret">(qx_[A-Za-z0-9_-]{43})<\/code>/.exec(await res.text());
  expect(m).not.toBeNull();
  return m![1]!;
}

function autoRespond(peer: Peer): () => void {
  let stop = false;
  void (async () => {
    while (!stop) {
      let f: Frame;
      try {
        f = await peer.next(5000);
      } catch {
        return;
      }
      if (f.type === "request") peer.send({ type: "response", id: f.id, status: 200, headers: [], body: "" });
    }
  })();
  return () => (stop = true);
}

describe("tier table", () => {
  it("has exactly the published tiers and limits", () => {
    expect(TIERS).toEqual(["free", "standard", "pro", "scale"]);
    expect(TIER_LIMITS).toEqual({
      free: { label: "Free", priceUsd: 0, rps: 25, perDay: 60_000, maxTokens: 5, maxCustomNames: 3, maxLinkedKeys: 10 },
      standard: { label: "Standard", priceUsd: 29, rps: 70, perDay: 800_000, maxTokens: 20, maxCustomNames: 10, maxLinkedKeys: 25 },
      pro: { label: "Pro", priceUsd: 99, rps: 175, perDay: 4_000_000, maxTokens: 50, maxCustomNames: 25, maxLinkedKeys: 100 },
      scale: { label: "Scale", priceUsd: 299, rps: 350, perDay: 10_000_000, maxTokens: 100, maxCustomNames: 100, maxLinkedKeys: 250 },
    });
    expect(TIERS.map(perMonth)).toEqual([1_800_000, 24_000_000, 120_000_000, 300_000_000]);
    // Stored accounts keep working: the old ids are still tiers.
    for (const t of ["free", "standard", "pro", "scale"]) expect(isTier(t)).toBe(true);
    expect(isTier("enterprise")).toBe(false);
  });

  it("worst-case relay cost at $0.50 per million requests stays under the price", () => {
    for (const t of TIERS) {
      const cost = (perMonth(t) / 1_000_000) * 0.5;
      if (t !== "free") expect(cost).toBeLessThan(TIER_LIMITS[t].priceUsd);
    }
    expect((perMonth("standard") / 1e6) * 0.5).toBe(12);
    expect((perMonth("pro") / 1e6) * 0.5).toBe(60);
    expect((perMonth("scale") / 1e6) * 0.5).toBe(150);
  });
});

describe("comparison figures", () => {
  it("derives the other plans from the published figures", () => {
    expect([QN_TRIAL, QN_BUILD, QN_ACCELERATE, QN_SCALE].map((p) => p.perMonth)).toEqual([
      250_000, 2_000_000, 11_250_000, 23_750_000,
    ]);
    expect([QN_TRIAL, QN_BUILD, QN_ACCELERATE, QN_SCALE].map((p) => p.rps)).toEqual([15, 50, 125, 250]);
    expect(BH_FREE.perMonth).toBe(15_000);
    expect(BH_BASIC.perMonth).toBe(900_000);
    expect(BH_STANDARD.rps).toBeCloseTo(400 / 60);
  });

  it("computes the stated differences", () => {
    expect(times(24_000_000, 2_000_000)).toBe("12×");
    expect(times(120_000_000, 11_250_000)).toBe("10.7×");
    expect(times(300_000_000, 23_750_000)).toBe("12.6×");
    expect(percentMore(70, 50)).toBe("+40%");
    expect(percentMore(175, 125)).toBe("+40%");
    expect(percentMore(350, 250)).toBe("+40%");
    expect(percentMore(25, 15)).toBe("+67%");
    expect(percentCheaper(29, 49)).toBe("41% cheaper");
    expect(percentCheaper(99, 249)).toBe("60% cheaper");
    expect(percentCheaper(299, 499)).toBe("40% cheaper");
    const phrases = PRICE_POINTS.map((p) => differences(p)[0]!.phrases.join(", "));
    expect(phrases).toEqual([
      "7.2× the calls in the trial month, and the free quota does not end, +67% requests/s",
      "12× the calls, +40% requests/s, 41% cheaper",
      "10.7× the calls, +40% requests/s, 60% cheaper",
      "12.6× the calls, +40% requests/s, 40% cheaper",
    ]);
  });

  it("the plan page shows the tiers, the current one and the comparison with sources", async () => {
    const s = await signIn();
    await setTier(s.sub, "pro");
    const page = await (await get("/plan", s)).text();
    for (const text of [
      "$29", "$99", "$299", "800,000", "4,000,000", "10,000,000", "24,000,000", "120,000,000", "300,000,000",
      "Enterprise", "custom", "Payment is arranged by email after approval", "team@quaxar.xyz",
      "How this compares", "December 2026",
      "12× the calls", "+40% requests/s", "41% cheaper", "10.7× the calls", "60% cheaper", "12.6× the calls", "40% cheaper", "+67% requests/s",
      "Quicknode Build", "Quicknode Accelerate", "Quicknode Scale", "Quicknode Free trial",
      "Bithomp Basic", "Bithomp Free (non-commercial)", "2,000,000", "11,250,000", "23,750,000", "250,000",
      "https://www.quicknode.com/pricing", "https://www.quicknode.com/api-credits/xrp", "https://docs.bithomp.com/",
      "community-run quaxar nodes", "500 requests/s", "1,000 client WebSockets", "1,024 requests in flight",
    ]) {
      expect(page, text).toContain(text);
    }
    // Exactly one tier row is the current one, and it is Pro.
    const current = [...page.matchAll(/<tr class="is-current" aria-current="true">\s*<th[^>]*><span class="tier-label"><span class="tier-name">([^<]+)<\/span><span class="pill">Current<\/span>/g)];
    expect(current.map((m) => m[1])).toEqual(["Pro"]);
    // The upgrade form offers the other paid tiers only.
    expect(page).toContain('<option value="standard">');
    expect(page).toContain('<option value="scale">');
    expect(page).not.toContain('<option value="pro">');
    expect(page).not.toContain('<option value="free">');
  });

  it("an upgrade to scale can be requested and approved", async () => {
    const user = await signIn();
    expect((await post("/plan/upgrade", { tier: "scale", reason: "explorer" }, user)).status).toBe(303);
    const admin = await signIn({ email: "admin@example.com" });
    const mine = (await accountsStub().listUpgrades()).pending.find((r) => r.sub === user.sub)!;
    expect((await post("/admin/upgrade", { id: String(mine.id), decision: "approve" }, admin)).status).toBe(303);
    expect((await accountsStub().user(user.sub))?.tier).toBe("scale");
    expect((await post("/plan/upgrade", { tier: "enterprise", reason: "x" }, user)).status).toBe(400);
  });
});

describe("limits per tier", () => {
  it("active tokens: free 5, standard 20, pro 50, scale 100", async () => {
    for (const tier of TIERS) {
      const s = await signIn();
      await setTier(s.sub, tier);
      const max = TIER_LIMITS[tier].maxTokens;
      for (let i = 0; i < max; i++) {
        const r = await accountsStub().createToken(s.sub, `t${i}`, randomHash(), "qx_aaaa");
        expect(r.ok, `${tier} token ${i}`).toBe(true);
      }
      const over = await accountsStub().createToken(s.sub, "over", randomHash(), "qx_aaaa");
      expect(over).toEqual({ ok: false, message: `at most ${max} active tokens on your plan` });
    }
  });

  it("custom names: the account's tier sets the limit in the Registry", async () => {
    for (const tier of TIERS) {
      const sub = `names-${tier}-${crypto.randomUUID()}`;
      const max = TIER_LIMITS[tier].maxCustomNames;
      const account = { sub, suspended: false, tier };
      for (let i = 0; i < max; i++) {
        const name = freshName();
        const res = await registry().claim({ key: (await newKeypair()).publicKey, requested: name, target: name, rateKey: freshIp(), account });
        expect(res.ok, `${tier} name ${i}`).toBe(true);
      }
      const name = freshName();
      const over = await registry().claim({ key: (await newKeypair()).publicKey, requested: name, target: name, rateKey: freshIp(), account });
      expect(over).toMatchObject({ ok: false, code: "name_limit" });
    }
  });

  it("custom names end to end: a standard account gets a 4th name, a free one does not", async () => {
    const sub = await linkKey(await newKeypair());
    const peers = [];
    for (let i = 0; i < 3; i++) {
      const kp = await newKeypair();
      await linkKey(kp, sub);
      peers.push((await readyNode(kp, { name: freshName(), link: false })).peer);
    }
    const fourth = await newKeypair();
    await linkKey(fourth, sub);
    const refused = await connectNode(fourth, { name: freshName(), link: false });
    expect(refused.reply).toMatchObject({ type: "error", code: "name_limit" });
    await setTier(sub, "standard");
    const ok = await readyNode(fourth, { name: freshName(), link: false });
    expect(ok.name).toBeTruthy();
    ok.peer.ws.close();
    for (const p of peers) p.ws.close();
  });

  it("linked nodes: free 10, then more after an upgrade", async () => {
    const s = await signIn();
    for (let i = 0; i < 10; i++) await linkKey(`key-${s.sub}-${i}`.padEnd(43, "A"), s.sub);
    const approve = async () => {
      const st = await linkStart(await newKeypair());
      return post("/link/approve", { code: st.user_code }, s);
    };
    const refused = await approve();
    expect(refused.status).toBe(400);
    expect(await refused.text()).toContain("at most 10 nodes");
    await setTier(s.sub, "standard");
    expect((await approve()).status).toBe(200);
    expect(await accountsStub().linkedKeys(s.sub)).toHaveLength(11);
  });
});

describe("per-token rate on one name", () => {
  it("a Scale token gets more than the old 50/s name cap, within its 350/s", async () => {
    const s = await signIn();
    await setTier(s.sub, "scale");
    const token = await createToken(s, "scale");
    const { peer, name } = await readyNode(await newKeypair(), { name: null });
    const stop = autoRespond(peer);
    const started = Date.now();
    const results = await Promise.all(
      Array.from({ length: 450 }, () => fetchWorker(`https://${name}.quaxar.xyz/`, { headers: { "x-quaxar-token": token } })),
    );
    const refill = Math.ceil(((Date.now() - started) / 1000) * TIER_LIMITS.scale.rps);
    const ok = results.filter((r) => r.status === 200).length;
    expect(ok).toBeGreaterThan(50);
    expect(ok).toBeLessThanOrEqual(TIER_LIMITS.scale.rps + refill);
    expect(results.find((r) => r.status === 200)!.headers.get("x-quaxar-quota-limit")).toBe("10000000");
    stop();
    peer.ws.close();
  });

  it("a Free token is held to 25/s", async () => {
    const s = await signIn();
    const token = await createToken(s, "free");
    const { peer, name } = await readyNode(await newKeypair(), { name: null });
    const stop = autoRespond(peer);
    const started = Date.now();
    const results = await Promise.all(
      Array.from({ length: 60 }, () => fetchWorker(`https://${name}.quaxar.xyz/`, { headers: { "x-quaxar-token": token } })),
    );
    const refill = Math.ceil(((Date.now() - started) / 1000) * TIER_LIMITS.free.rps);
    const ok = results.filter((r) => r.status === 200).length;
    expect(ok).toBeGreaterThan(10);
    expect(ok).toBeLessThanOrEqual(TIER_LIMITS.free.rps + refill);
    expect(results.some((r) => r.status === 429)).toBe(true);
    expect(utcDay(Date.now())).toMatch(/^\d{4}-\d{2}-\d{2}$/);
    stop();
    peer.ws.close();
  });
});
