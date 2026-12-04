import { env } from "cloudflare:workers";
import { runInDurableObject } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import {
  BH_BASIC,
  BH_ENTERPRISE,
  BH_FREE,
  BH_PREMIUM,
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
import { IP_RPS, MAX_CLIENT_WEBSOCKETS, MAX_PENDING_HTTP, NAME_RPS } from "../src/tunnel";
import {
  CUSTOM_NAMES_PER_ACCOUNT,
  LINKED_KEYS_PER_ACCOUNT,
  TIERS,
  TIER_LIMITS,
  customNamesLimit,
  isTier,
  perMonth,
  utcDay,
  type Tier,
} from "../src/tiers";
import { get, post, signIn, type Session } from "./google";
import { accountsStub, apiNode, connectNode, fetchWorker, freshIp, freshName, linkKey, linkStart, newKeypair, readyNode, type Peer, type Frame } from "./helpers";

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
      free: { label: "Free", priceUsd: 0, rps: 5, perDay: 10_000, maxTokens: 3 },
      standard: { label: "Standard", priceUsd: 19, rps: 20, perDay: 100_000, maxTokens: 10 },
      pro: { label: "Pro", priceUsd: 49, rps: 40, perDay: 400_000, maxTokens: 25 },
      scale: { label: "Scale", priceUsd: 149, rps: 80, perDay: 1_000_000, maxTokens: 50 },
    });
    // Self-hosting limits do not depend on the hosted API tier.
    expect(CUSTOM_NAMES_PER_ACCOUNT).toBe(3);
    expect(LINKED_KEYS_PER_ACCOUNT).toBe(10);
    expect(customNamesLimit(null)).toBe(3);
    expect(customNamesLimit(7)).toBe(7);
    expect(customNamesLimit(0)).toBe(0);
    expect(customNamesLimit(-1)).toBe(3);
    expect(customNamesLimit(1.5)).toBe(3);
    expect(customNamesLimit(10_000)).toBe(100);
    expect(TIERS.map(perMonth)).toEqual([300_000, 3_000_000, 12_000_000, 30_000_000]);
    // Stored accounts keep working: the old ids are still tiers.
    for (const t of ["free", "standard", "pro", "scale"]) expect(isTier(t)).toBe(true);
    expect(isTier("enterprise")).toBe(false);
  });

  it("no tier's per-token rate exceeds the per-name total", () => {
    expect(NAME_RPS).toBe(100);
    expect(MAX_CLIENT_WEBSOCKETS).toBe(200);
    expect(MAX_PENDING_HTTP).toBe(128);
    expect(IP_RPS).toBe(5);
    for (const t of TIERS) expect(TIER_LIMITS[t].rps).toBeLessThan(NAME_RPS);
  });

  it("worst-case relay cost at $0.50 per million requests stays under the price", () => {
    for (const t of TIERS) {
      const cost = (perMonth(t) / 1_000_000) * 0.5;
      if (t !== "free") expect(cost).toBeLessThan(TIER_LIMITS[t].priceUsd);
    }
    expect((perMonth("standard") / 1e6) * 0.5).toBe(1.5);
    expect((perMonth("pro") / 1e6) * 0.5).toBe(6);
    expect((perMonth("scale") / 1e6) * 0.5).toBe(15);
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
    // Calls ratio vs Quicknode, from requests/day x 30 and credits / 40.
    expect(perMonth("free") / QN_TRIAL.perMonth).toBe(1.2);
    expect(times(300_000, 250_000)).toBe("1.2×");
    expect(times(3_000_000, 2_000_000)).toBe("1.5×");
    expect(3_000_000 / 2_000_000).toBe(1.5);
    expect(12_000_000 / 11_250_000).toBeCloseTo(1.0667, 4);
    expect(times(12_000_000, 11_250_000)).toBe("1.1×");
    expect(30_000_000 / 23_750_000).toBeCloseTo(1.2632, 4);
    expect(times(30_000_000, 23_750_000)).toBe("1.3×");
    expect(times(24_000_000, 2_000_000)).toBe("12×");
    expect(times(120_000_000, 11_250_000)).toBe("10.7×");
    expect(percentMore(70, 50)).toBe("+40%");
    expect(percentCheaper(19, 49)).toBe("61% cheaper");
    expect(percentCheaper(49, 249)).toBe("80% cheaper");
    expect(percentCheaper(149, 499)).toBe("70% cheaper");
    // Our requests/s is lower than Quicknode's at every price point.
    for (const p of PRICE_POINTS) expect(TIER_LIMITS[p.tier].rps).toBeLessThan(p.quicknode.rps);
    const phrases = PRICE_POINTS.map((p) => differences(p)[0]!.phrases.join(", "));
    expect(phrases).toEqual([
      "1.2× the calls of the trial month, every month",
      "1.5× the calls, 61% cheaper",
      "1.1× the calls, 80% cheaper",
      "1.3× the calls, 70% cheaper",
    ]);
    // No requests/s phrase where ours is lower.
    for (const p of PRICE_POINTS) {
      for (const d of differences(p)) {
        const hasRps = d.phrases.some((x) => x.includes("requests/s"));
        expect(hasRps, `${p.tier} vs ${d.against.plan}`).toBe(TIER_LIMITS[p.tier].rps > d.against.rps);
      }
    }
    // Bithomp: per-day ratio and rate ratio.
    const bh = PRICE_POINTS.flatMap((p) => differences(p).slice(1).map((d) => `${d.against.plan}: ${d.phrases.join(", ")}`));
    expect(bh).toEqual([
      "Free (non-commercial): 20× the requests per day, 60× the requests/s",
      "Basic: 3.3× the requests per day, 12× the requests/s",
      "Standard: 3.3× the requests per day, 6× the requests/s",
      "Premium: 3.3× the requests per day, 4.8× the requests/s",
      "Enterprise: 1.7× the requests per day, 2.4× the requests/s",
    ]);
    expect(times(perMonth("free"), BH_FREE.perMonth)).toBe("20×");
    expect(times(TIER_LIMITS.free.rps, BH_FREE.rps)).toBe("60×");
    expect(times(perMonth("standard"), BH_BASIC.perMonth)).toBe("3.3×");
    expect(times(TIER_LIMITS.standard.rps, BH_BASIC.rps)).toBe("12×");
    expect(times(TIER_LIMITS.pro.rps, BH_STANDARD.rps)).toBe("6×");
    expect(times(TIER_LIMITS.scale.rps, BH_PREMIUM.rps)).toBe("4.8×");
    expect(times(perMonth("scale"), BH_ENTERPRISE.perMonth)).toBe("1.7×");
    expect(times(TIER_LIMITS.scale.rps, BH_ENTERPRISE.rps)).toBe("2.4×");
  });

  it("the pricing page shows free self-hosting, the hosted API tiers, the current one and the comparison", async () => {
    const s = await signIn();
    await setTier(s.sub, "pro");
    const page = await (await get("/pricing", s)).text();
    for (const text of [
      "$19", "$49", "$149", "10,000", "100,000", "400,000", "1,000,000", "300,000", "3,000,000", "12,000,000", "30,000,000",
      "Enterprise", "custom", "Payment is arranged by email after approval", "team@quaxar.xyz",
      "How this compares", "December 2026",
      "1.2× the calls of the trial month, every month", "1.5× the calls, 61% cheaper", "1.1× the calls, 80% cheaper", "1.3× the calls, 70% cheaper",
      "20× the requests per day, 60× the requests/s", "1.7× the requests per day, 2.4× the requests/s",
      "Quicknode Build", "Quicknode Accelerate", "Quicknode Scale", "Quicknode Free trial",
      "Bithomp Basic", "Bithomp Free (non-commercial)", "2,000,000", "11,250,000", "23,750,000", "250,000",
      "https://www.quicknode.com/pricing", "https://www.quicknode.com/api-credits/xrp", "https://docs.bithomp.com/",
      "Self-hosting is free. These plans are for the hosted API at <code>api.quaxar.xyz</code>.",
      "Free forever", "$0", "Fair use, per public URL",
      '<span class="fair-num">100</span> requests a second per name', '<span class="fair-num">200</span> open WebSockets per name',
      '<span class="fair-num">128</span> requests in flight per name', '<span class="fair-num">5</span> requests a second per visitor IP per name',
      "Custom names with sign-in: 3 per account, 10 linked nodes.",
      "This compares the hosted API at <code>api.quaxar.xyz</code>, served by quaxar-operated nodes",
      "quaxar hosted Standard", "Requests/s per key",
      "Do I pay for my &lt;name&gt;.quaxar.xyz URL?", "Do I need an API key for my own node&#39;s URL?",
      "What happens if I go over fair use on my URL?", "When do I need an API key?", "Is the hosted API live?", "Can I run my own node instead?",
      "Limits are sized to what one quaxar node serves without affecting consensus: about 500 heavy or 2,200 light read requests a second on 4 cores, of which one name may use at most 100 a second.",
    ]) {
      expect(page, text).toContain(text);
    }
    // Our rates are lower than Quicknode's, so no "+N% requests/s" phrase.
    expect(page).not.toMatch(/[+-]\d+% requests\/s/);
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

describe("limits per tier and per account", () => {
  it("active tokens: free 3, standard 10, pro 25, scale 50", async () => {
    for (const tier of TIERS) {
      const s = await signIn();
      await setTier(s.sub, tier);
      const max = TIER_LIMITS[tier].maxTokens;
      for (let i = 0; i < max; i++) {
        const r = await accountsStub().createToken(s.sub, `t${i}`, randomHash(), "qx_aaaa");
        expect(r.ok, `${tier} token ${i}`).toBe(true);
      }
      const over = await accountsStub().createToken(s.sub, "over", randomHash(), "qx_aaaa");
      expect(over).toEqual({ ok: false, message: `at most ${max} active API keys on your plan` });
    }
  });

  it("custom names: 3 per account whatever the hosted API tier", async () => {
    for (const tier of TIERS) {
      const sub = `names-${tier}-${crypto.randomUUID()}`;
      const max = CUSTOM_NAMES_PER_ACCOUNT;
      const account = { sub, suspended: false, tier };
      for (let i = 0; i < max; i++) {
        const name = freshName();
        const res = await registry().claim({ key: (await newKeypair()).publicKey, requested: name, target: name, rateKey: freshIp(), account });
        expect(res.ok, `${tier} name ${i}`).toBe(true);
      }
      const name = freshName();
      const over = await registry().claim({ key: (await newKeypair()).publicKey, requested: name, target: name, rateKey: freshIp(), account });
      expect(over).toMatchObject({
        ok: false,
        code: "name_limit",
        message: "custom names are free; an account can hold 3. Write to team@quaxar.xyz for more",
      });
    }
  });

  it("custom names: an admin override raises (or lowers) one account's limit", async () => {
    const sub = `names-override-${crypto.randomUUID()}`;
    const claim = async (account: { sub: string; suspended: boolean; customNamesLimit: number | null }) => {
      const name = freshName();
      return registry().claim({ key: (await newKeypair()).publicKey, requested: name, target: name, rateKey: freshIp(), account });
    };
    for (let i = 0; i < 3; i++) expect((await claim({ sub, suspended: false, customNamesLimit: null })).ok).toBe(true);
    expect(await claim({ sub, suspended: false, customNamesLimit: null })).toMatchObject({ ok: false, code: "name_limit" });
    expect((await claim({ sub, suspended: false, customNamesLimit: 4 })).ok).toBe(true);
    expect(await claim({ sub, suspended: false, customNamesLimit: 4 })).toMatchObject({
      ok: false,
      message: "custom names are free; an account can hold 4. Write to team@quaxar.xyz for more",
    });
  });

  it("custom names end to end: a paid tier does not change the limit, an admin override does", async () => {
    const sub = await linkKey(await newKeypair());
    const peers: Peer[] = [];
    for (let i = 0; i < CUSTOM_NAMES_PER_ACCOUNT; i++) {
      const kp = await newKeypair();
      await linkKey(kp, sub);
      peers.push((await readyNode(kp, { name: freshName(), link: false })).peer);
    }
    const extra = await newKeypair();
    await linkKey(extra, sub);
    expect((await connectNode(extra, { name: freshName(), link: false })).reply).toMatchObject({ type: "error", code: "name_limit" });
    await setTier(sub, "scale");
    expect((await connectNode(extra, { name: freshName(), link: false })).reply).toMatchObject({ type: "error", code: "name_limit" });
    expect(await accountsStub().setCustomNamesLimit(sub, 4)).toBe(true);
    const ok = await readyNode(extra, { name: freshName(), link: false });
    expect(ok.name).toBeTruthy();
    ok.peer.ws.close();
    for (const p of peers) p.ws.close();
  });

  it("linked nodes: 10 per account whatever the tier", async () => {
    const s = await signIn();
    await setTier(s.sub, "scale");
    for (let i = 0; i < LINKED_KEYS_PER_ACCOUNT; i++) await linkKey(`key-${s.sub}-${i}`.padEnd(43, "A"), s.sub);
    const st = await linkStart(await newKeypair());
    const refused = await post("/link/approve", { code: st.user_code }, s);
    expect(refused.status).toBe(400);
    expect(await refused.text()).toContain("an account can link at most 10 nodes; linking is free, write to team@quaxar.xyz for more");
    expect(await accountsStub().linkedKeys(s.sub)).toHaveLength(LINKED_KEYS_PER_ACCOUNT);
  });
});

describe("per-key rate on the hosted API", () => {
  it("a Scale token gets more than the Standard 20/s, within its 80/s", async () => {
    const s = await signIn();
    await setTier(s.sub, "scale");
    const token = await createToken(s, "scale");
    const { peer, base } = await apiNode();
    const stop = autoRespond(peer);
    const started = Date.now();
    const results = await Promise.all(
      Array.from({ length: 150 }, () => fetchWorker(`${base}/`, { headers: { "x-quaxar-token": token } })),
    );
    const refill = Math.ceil(((Date.now() - started) / 1000) * TIER_LIMITS.scale.rps);
    const ok = results.filter((r) => r.status === 200).length;
    expect(ok).toBeGreaterThan(TIER_LIMITS.standard.rps);
    expect(ok).toBeLessThanOrEqual(TIER_LIMITS.scale.rps + refill);
    expect(results.find((r) => r.status === 200)!.headers.get("x-quaxar-quota-limit")).toBe("1000000");
    stop();
    peer.ws.close();
  });

  it("a Free token is held to 5/s", async () => {
    const s = await signIn();
    const token = await createToken(s, "free");
    const { peer, base } = await apiNode();
    const stop = autoRespond(peer);
    const started = Date.now();
    const results = await Promise.all(
      Array.from({ length: 30 }, () => fetchWorker(`${base}/`, { headers: { "x-quaxar-token": token } })),
    );
    const refill = Math.ceil(((Date.now() - started) / 1000) * TIER_LIMITS.free.rps);
    const ok = results.filter((r) => r.status === 200).length;
    expect(ok).toBeGreaterThan(0);
    expect(ok).toBeLessThanOrEqual(TIER_LIMITS.free.rps + refill);
    expect(results.some((r) => r.status === 429)).toBe(true);
    expect(utcDay(Date.now())).toMatch(/^\d{4}-\d{2}-\d{2}$/);
    stop();
    peer.ws.close();
  });
});
