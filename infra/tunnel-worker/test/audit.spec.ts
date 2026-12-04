// Regression tests for the 2026-12 security audit of the relay
// (M2-M5, L1, L3-L6). Each test fails on the code before the fixes.

import { env } from "cloudflare:workers";
import { runInDurableObject } from "cloudflare:test";
import { describe, expect, it, vi } from "vitest";
import { PENDING_LINKS_PER_IP, MAX_PENDING_LINKS } from "../src/accounts";
import { deleteAccount } from "../src/dashboard";
import { checkName, damerauLevenshtein } from "../src/names";
import { buildResponseHeaders } from "../src/protocol";
import { PENDING_MAX, PENDING_PER_IP, REGISTRY_INSTANCE } from "../src/registry";
import { utcDay } from "../src/tiers";
import type { Tunnel } from "../src/tunnel";
import { get, post, signIn, type Session } from "./google";
import {
  accountsStub,
  connectNode,
  fetchWorker,
  freshIp,
  freshName,
  freshSub,
  linkKey,
  newKeypair,
  openControl,
  Peer,
  linkStart,
  postJson,
  readyNode,
  signedBody,
  type Frame,
  type Keypair,
} from "./helpers";

const registry = () => env.REGISTRY.getByName(REGISTRY_INSTANCE);

let v6Counter = 1;
/** A fresh IPv6 /64 prefix (documentation range), as "2001:db8:<a>:<b>". */
function freshV6Prefix(): string {
  const n = v6Counter++;
  return `2001:db8:${(n >> 16) & 0xffff || 1}:${n & 0xffff}`;
}

/** Raw /v1/connect: returns the Response (101 with a socket, or 429). */
function rawConnect(q: Record<string, string>, ip: string): Promise<Response> {
  return fetchWorker(`https://tunnel.quaxar.xyz/v1/connect?${new URLSearchParams(q)}`, {
    headers: { upgrade: "websocket", "cf-connecting-ip": ip },
  });
}

async function firstFrame(res: Response): Promise<{ peer: Peer; frame: Frame }> {
  expect(res.status).toBe(101);
  const peer = new Peer(res.webSocket!);
  return { peer, frame: await peer.next() };
}

async function pendingControl(name: string): Promise<number> {
  return runInDurableObject(env.TUNNEL.getByName(name), (_i, state) =>
    state.getWebSockets("control").filter((ws) => {
      const att = ws.deserializeAttachment() as { state: string } | null;
      return att !== null && (att.state === "pending" || att.state === "verifying");
    }).length,
  );
}

// ------------------------------------------------------------------ M2

interface Suspended {
  owner: Session;
  admin: Session;
  kp: Keypair;
  name: string;
}

/** An account with a live custom-name node, suspended by the admin. */
async function suspendedOwner(): Promise<Suspended> {
  const owner = await signIn();
  const kp = await newKeypair();
  await linkKey(kp, owner.sub);
  const name = freshName();
  const live = await readyNode(kp, { name, link: false });
  const admin = await signIn({ email: "admin@example.com" });
  expect((await post("/admin/suspend", { sub: owner.sub, action: "suspend" }, admin)).status).toBe(303);
  await live.peer.closed;
  return { owner, admin, kp, name };
}

describe("M2: a suspension cannot be undone by the suspended user", () => {
  it("relinking the key to a fresh account does not bring the name back", async () => {
    const { kp, name } = await suspendedOwner();
    await linkKey(kp, freshSub());
    for (const asked of [name, null]) {
      const r = await connectNode(kp, { name: asked, link: false });
      expect(r.reply, String(asked)).toEqual({
        type: "error",
        code: "login_required",
        message: "this name is suspended",
      });
    }
    expect((await fetchWorker(`https://${name}.quaxar.xyz/`)).status).toBe(404);
    expect(await registry().ownerOf(name)).toMatchObject({ key: kp.publicKey, suspended: true });
  });

  it("deleting the account is refused, and even a deletion does not free or unsuspend the name", async () => {
    const { owner, kp, name } = await suspendedOwner();
    const res = await post("/account/delete", { confirm: "delete" }, owner);
    expect(res.status).toBe(403);
    expect(await res.text()).toContain("Suspended accounts cannot be deleted");
    expect(await accountsStub().user(owner.sub)).not.toBeNull();

    // Whatever path deletes the account, the suspension stays in the Registry.
    await deleteAccount(env, owner.sub);
    expect(await registry().ownerOf(name)).toMatchObject({ key: kp.publicKey, suspended: true });
    await linkKey(kp, freshSub());
    expect((await connectNode(kp, { name, link: false })).reply).toMatchObject({
      code: "login_required",
      message: "this name is suspended",
    });
    // Nobody else can claim it either.
    const other = await newKeypair();
    await linkKey(other, freshSub());
    expect((await connectNode(other, { name, link: false })).reply).toMatchObject({ type: "error" });
    expect(await registry().ownerOf(name)).toMatchObject({ key: kp.publicKey, suspended: true });
    expect((await fetchWorker(`https://${name}.quaxar.xyz/`)).status).toBe(404);
  });

  it("a suspended name is not released by the 30-day expiry", async () => {
    const { name } = await suspendedOwner();
    await runInDurableObject(registry(), (_i, state) => {
      state.storage.sql.exec("UPDATE names SET last_seen = 0 WHERE name = ?", name);
    });
    await runInDurableObject(env.TUNNEL.getByName(name), async (_i, state) => {
      await state.storage.put("last_touch", 0);
    });
    const other = await newKeypair();
    await linkKey(other, freshSub());
    expect((await connectNode(other, { name, link: false })).reply).toMatchObject({
      code: "login_required",
      message: "this name is suspended",
    });
  });

  it("unlinking a node is refused for a suspended account", async () => {
    const { owner, kp } = await suspendedOwner();
    const res = await post("/nodes/unlink", { key: kp.publicKey }, owner);
    expect(res.status).toBe(403);
    expect(await res.text()).toContain("Suspended accounts cannot unlink nodes");
    expect((await accountsStub().accountForKey(kp.publicKey))?.sub).toBe(owner.sub);
  });

  it("suspension covers random names of the account's keys too", async () => {
    const owner = await signIn();
    const kp = await newKeypair();
    await linkKey(kp, owner.sub);
    const live = await readyNode(kp, { name: null });
    const admin = await signIn({ email: "admin@example.com" });
    await post("/admin/suspend", { sub: owner.sub, action: "suspend" }, admin);
    expect(await live.peer.next()).toMatchObject({ type: "error", code: "login_required" });
    expect((await fetchWorker(`https://${live.name}.quaxar.xyz/`)).status).toBe(404);
    expect((await connectNode(kp, { name: null })).reply).toMatchObject({
      code: "login_required",
      message: "this name is suspended",
    });
    // A suspended key cannot take a fresh name elsewhere either.
    expect((await connectNode(kp, { name: freshName(), link: false })).reply).toMatchObject({
      code: "login_required",
      message: "this name is suspended",
    });
  });

  it("a successful hello never clears a suspension (only the admin does)", async () => {
    const kp = await newKeypair();
    const name = freshName();
    (await readyNode(kp, { name })).peer.ws.close();
    // The Tunnel is marked suspended while the Registry would grant the name.
    await env.TUNNEL.getByName(name).setSuspended(true);
    const back = await readyNode(kp, { name });
    expect((await fetchWorker(`https://${name}.quaxar.xyz/`)).status).toBe(404);
    back.peer.ws.close();
  });

  it("unsuspend reverses exactly that suspension", async () => {
    const a = await suspendedOwner();
    const b = await suspendedOwner();
    await post("/admin/suspend", { sub: a.owner.sub, action: "unsuspend" }, a.admin);
    expect(await registry().ownerOf(a.name)).toMatchObject({ suspended: false });
    const back = await readyNode(a.kp, { name: a.name, link: false });
    back.peer.ws.close();
    // b's suspension is untouched.
    expect(await registry().ownerOf(b.name)).toMatchObject({ suspended: true });
    expect((await connectNode(b.kp, { name: b.name, link: false })).reply).toMatchObject({
      code: "login_required",
    });
  });
});

// ------------------------------------------------------------------ M3

describe("M3: nobody can block a node from reconnecting", () => {
  it("every connect needs ?key=, also with a name", async () => {
    const kp = await newKeypair();
    const { first } = await openControl(kp, { name: freshName(), keyInUrl: false });
    expect(first).toMatchObject({ type: "error", code: "bad_signature" });
  });

  it("a name with a live owner refuses other keys before any challenge", async () => {
    const owner = await newKeypair();
    const name = freshName();
    const live = await readyNode(owner, { name });
    live.peer.ws.close();
    await live.peer.closed;
    const before = await pendingControl(name);
    const res = await rawConnect({ key: (await newKeypair()).publicKey, name }, freshIp());
    const { frame, peer } = await firstFrame(res);
    expect(frame).toEqual({ type: "error", code: "name_taken", message: "this name belongs to another key" });
    expect((await peer.closed).code).toBe(1008);
    expect(await pendingControl(name)).toBe(before);
  });

  it("caps pending connections per IPv4 address or IPv6 /64 at 2 per name", async () => {
    const owner = await newKeypair();
    const name = freshName();
    const live = await readyNode(owner, { name });
    live.peer.ws.close();
    await live.peer.closed;
    // The owner's public key is public, so an attacker can put it in the URL.
    const prefix = freshV6Prefix();
    const q = { key: owner.publicKey, name };
    const held: Peer[] = [];
    for (const host of ["1", "2"]) {
      const { peer, frame } = await firstFrame(await rawConnect(q, `${prefix}::${host}`));
      expect(frame.type).toBe("challenge");
      held.push(peer);
    }
    expect((await rawConnect(q, `${prefix}:ffff::3`)).status).toBe(429);
    expect((await rawConnect(q, `${prefix}::4`)).status).toBe(429);
    // The owner, from its own address, still gets in.
    const back = await readyNode(owner, { name });
    back.peer.ws.close();
    for (const p of held) p.ws.close();
  });
});

// ------------------------------------------------------------------ M4

describe("M4: per-IP limits use the IPv6 /64", () => {
  it("new keys per day are counted per /64", async () => {
    const prefix = freshV6Prefix();
    for (let i = 1; i <= 5; i++) {
      const { peer } = await readyNode(await newKeypair(), { name: freshName(), ip: `${prefix}::${i}` });
      peer.ws.close();
    }
    const sixth = await connectNode(await newKeypair(), { name: freshName(), ip: `${prefix}:1:2:3:4` });
    expect(sixth.reply).toMatchObject({ type: "error", code: "rate_limited" });
    const elsewhere = await readyNode(await newKeypair(), { name: freshName(), ip: `${freshV6Prefix()}::1` });
    elsewhere.peer.ws.close();
  });

  it("anonymous traffic is limited per /64, and the node still sees the full address", async () => {
    const { peer, name } = await readyNode(await newKeypair(), { name: freshName() });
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
    const prefix = freshV6Prefix();
    const results = await Promise.all(
      Array.from({ length: 20 }, (_, i) =>
        fetchWorker(`https://${name}.quaxar.xyz/`, { headers: { "cf-connecting-ip": `${prefix}::${i + 1}` } }),
      ),
    );
    expect(results.filter((r) => r.status === 429).length).toBeGreaterThanOrEqual(10);
    expect(frames.length).toBeGreaterThan(0);
    for (const f of frames) expect(f.client_ip).toMatch(new RegExp(`^${prefix}::\\d+$`));
    stop = true;
    peer.ws.close();
  });

  it("random-name holds are capped per rate key at 1% of the total", async () => {
    expect(PENDING_PER_IP).toBeLessThanOrEqual(PENDING_MAX / 100);
    const rk = `${freshV6Prefix()}::/64`;
    for (let i = 0; i < PENDING_PER_IP; i++) {
      expect((await registry().candidateFor((await newKeypair()).publicKey, rk)).ok).toBe(true);
    }
    expect(await registry().candidateFor((await newKeypair()).publicKey, rk)).toMatchObject({
      ok: false,
      code: "rate_limited",
    });
  });

  it("link starts are keyed by /64, and pending links per key are capped at 1%", async () => {
    const prefix = freshV6Prefix();
    const st = await linkStart(await newKeypair(), `${prefix}::abcd`);
    await runInDurableObject(accountsStub(), (_i, state) => {
      const row = state.storage.sql
        .exec<{ ip_key: string }>("SELECT ip_key FROM link_codes WHERE user_code = ?", st.user_code)
        .one();
      expect(row.ip_key).toBe(`${prefix}::/64`);
    });

    expect(PENDING_LINKS_PER_IP).toBe(MAX_PENDING_LINKS / 100);
    const rk = `${freshV6Prefix()}::/64`;
    await runInDurableObject(accountsStub(), (_i, state) => {
      for (let i = 0; i < PENDING_LINKS_PER_IP; i++) {
        state.storage.sql.exec(
          `INSERT INTO link_codes (code_hash, user_code, pubkey, status, created_at, expires_at, ip_key)
           VALUES (?, ?, 'k', 'pending', ?, ?, ?)`,
          `h-${rk}-${i}`,
          `U-${rk}-${i}`,
          Date.now(),
          Date.now() + 600_000,
          rk,
        );
      }
    });
    const res = await accountsStub().linkStart({
      pubkey: (await newKeypair()).publicKey,
      rateKey: rk,
      country: null,
      codeHash: crypto.randomUUID(),
      sigHash: crypto.randomUUID(),
    });
    expect(res).toMatchObject({ ok: false, code: "rate_limited" });
    await runInDurableObject(accountsStub(), (_i, state) => {
      state.storage.sql.exec("DELETE FROM link_codes WHERE ip_key = ?", rk);
    });
  });
});

// ------------------------------------------------------------------ M5

describe("M5: unauthenticated connects are cheap", () => {
  it("a connect that never sends a hello writes nothing to the Registry or the Tunnel", async () => {
    const kp = await newKeypair();
    const ip = freshIp();
    const { peer, first } = await openControl(kp, { name: null, ip });
    expect(first.type).toBe("challenge");
    // The same key gets the same held name back (from memory).
    const held = await registry().candidateFor(kp.publicKey, ip);
    expect(held.ok).toBe(true);
    const name = (held as { name: string }).name;
    expect(await registry().isHeld(name)).toBe(true);
    await runInDurableObject(registry(), (_i, state) => {
      const sql = state.storage.sql;
      const tables = sql
        .exec<{ name: string }>("SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'pending'")
        .toArray();
      expect(tables).toEqual([]);
      expect(sql.exec<{ n: number }>("SELECT COUNT(*) AS n FROM names WHERE pubkey = ? OR name = ?", kp.publicKey, name).one().n).toBe(0);
      expect(sql.exec<{ n: number }>("SELECT COUNT(*) AS n FROM key_regs WHERE pubkey = ?", kp.publicKey).one().n).toBe(0);
    });
    await runInDurableObject(env.TUNNEL.getByName(name), async (_i, state) => {
      expect((await state.storage.list()).size).toBe(0);
      expect(state.getWebSockets("control")).toHaveLength(1);
    });
    peer.ws.close();
  });

  it("a second pending connect does not rewrite the alarm", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const a = await openControl(kp, { name });
    const stub = env.TUNNEL.getByName(name);
    const calls = await runInDurableObject(stub, (_i, state) => {
      const spy = vi.spyOn(state.storage, "setAlarm");
      return () => spy.mock.calls.length;
    });
    const b = await openControl(kp, { name });
    expect(b.first.type).toBe("challenge");
    expect(calls()).toBe(0);
    a.peer.ws.close();
    b.peer.ws.close();
  });

  it("the Worker limits /v1/connect to 10 per 10 s per address before any Durable Object call", async () => {
    const ip = freshIp();
    const kp = await newKeypair();
    for (let i = 0; i < 10; i++) {
      const { peer, first } = await openControl(kp, { name: freshName(), ip });
      expect(first.type).toBe("challenge");
      peer.ws.close();
    }
    const res = await rawConnect({ key: kp.publicKey, name: freshName() }, ip);
    const { frame } = await firstFrame(res);
    expect(frame).toMatchObject({ type: "error", code: "rate_limited" });
    // Another address is not affected.
    const other = await openControl(kp, { name: freshName(), ip: freshIp() });
    expect(other.first.type).toBe("challenge");
    other.peer.ws.close();
  });

  it("the Worker limits /v1/link/* to 10 per 10 s per /64", async () => {
    const prefix = freshV6Prefix();
    for (let i = 0; i < 10; i++) {
      const r = await postJson("/v1/link/poll", { link_code: "A".repeat(43) }, `${prefix}::${i + 1}`);
      expect(r.status).toBe(200);
    }
    const r = await postJson("/v1/link/poll", { link_code: "A".repeat(43) }, `${prefix}::99`);
    expect(r.status).toBe(429);
    expect(await r.json()).toMatchObject({ error: "rate_limited" });
  });
});

// ------------------------------------------------------------------ L1

describe("L1: response headers from the node are an allow-list", () => {
  it("drops everything outside the list", () => {
    const h = buildResponseHeaders([
      ["Content-Type", "application/json"],
      ["ETag", '"abc"'],
      ["Last-Modified", "Tue, 01 Dec 2026 00:00:00 GMT"],
      ["Vary", "Accept"],
      ["Retry-After", "5"],
      ["Cache-Control", "public, max-age=3600"],
      ["Clear-Site-Data", '"cookies", "storage"'],
      ["Set-Cookie", "a=b"],
      ["Link", "<https://evil.example>; rel=preload"],
      ["Refresh", "0; url=https://evil.example"],
      ["Location", "https://evil.example"],
      ["Content-Security-Policy", "default-src *"],
      ["Strict-Transport-Security", "max-age=0"],
      ["Access-Control-Allow-Credentials", "true"],
      ["Content-Disposition", "attachment; filename=x.html"],
      ["X-Quaxar-Quota-Remaining", "999"],
      ["X-Custom", "x"],
    ]);
    expect(h.get("content-type")).toBe("application/json");
    expect(h.get("etag")).toBe('"abc"');
    expect(h.get("last-modified")).toBe("Tue, 01 Dec 2026 00:00:00 GMT");
    expect(h.get("vary")).toBe("Accept");
    expect(h.get("retry-after")).toBe("5");
    expect(h.get("cache-control")).toBe("no-store");
    for (const dropped of [
      "clear-site-data",
      "set-cookie",
      "link",
      "refresh",
      "location",
      "strict-transport-security",
      "access-control-allow-credentials",
      "content-disposition",
      "x-quaxar-quota-remaining",
      "x-custom",
    ]) {
      expect(h.get(dropped), dropped).toBeNull();
    }
    expect(h.get("content-security-policy")).toBe("default-src 'none'; sandbox");
  });
});

// ------------------------------------------------------------- L3 / L4

describe("L3/L4: link approval", () => {
  it("shows where and when the link was requested, with a warning", async () => {
    const kp = await newKeypair();
    const prefix = freshV6Prefix();
    const ts = Math.floor(Date.now() / 1000);
    const res = await fetchWorker("https://tunnel.quaxar.xyz/v1/link/start", {
      method: "POST",
      headers: { "content-type": "application/json", "cf-connecting-ip": `${prefix}::5` },
      body: JSON.stringify(await signedBody(kp, "quaxar-link-v1", ts)),
      cf: { country: "DE" },
    } as RequestInit);
    expect(res.status).toBe(200);
    const st = (await res.json()) as { user_code: string; link_code: string };
    const s = await signIn();
    const page = await (await post("/link/review", { code: st.user_code }, s)).text();
    expect(page).toContain(`${prefix}::/64`);
    expect(page).toContain("Requested at");
    expect(page).toContain("Only approve if you just ran <code>quaxar public-url login</code> on your own machine");
    await runInDurableObject(accountsStub(), (_i, state) => {
      const row = state.storage.sql
        .exec<{ country: string | null }>("SELECT country FROM link_codes WHERE user_code = ?", st.user_code)
        .one();
      // The test runtime may not pass request.cf through; when it does, it is stored and shown.
      if (row.country !== null) {
        expect(row.country).toBe("DE");
        expect(page).toContain("(DE)");
      }
    });
    // The poll still returns the masked email to the CLI.
    await post("/link/approve", { code: st.user_code }, s);
    expect(await (await postJson("/v1/link/poll", { link_code: st.link_code })).json()).toMatchObject({
      status: "linked",
      email: expect.stringMatching(/^.\*\*\*@example\.com$/),
    });
  });

  it("the country stored at link start is shown on the review page", async () => {
    const kp = await newKeypair();
    const started = await accountsStub().linkStart({
      pubkey: kp.publicKey,
      rateKey: "192.0.2.77",
      country: "NL",
      codeHash: crypto.randomUUID(),
      sigHash: crypto.randomUUID(),
    });
    expect(started.ok).toBe(true);
    const code = (started as { userCode: string }).userCode;
    const s = await signIn();
    const page = await (await post("/link/review", { code }, s)).text();
    expect(page).toContain("192.0.2.77");
    expect(page).toContain("(NL)");
  });

  it("GET /link?code= never looks a code up or counts a wrong code", async () => {
    const kp = await newKeypair();
    const st = await linkStart(kp);
    const s = await signIn();
    for (const wrong of ["BBBB-BBBB", "CCCC-CCCC", "DDDD-DDDD", "FFFF-FFFF", "GGGG-GGGG", "HHHH-HHHH", "JJJJ-JJJJ"]) {
      const res = await get(`/link?code=${wrong}`, s);
      expect(res.status, wrong).toBe(200);
      const text = await res.text();
      expect(text).toContain(wrong);
      expect(text).toContain('action="/link/review"');
      expect(text).not.toContain("unknown or has expired");
    }
    const page = await post("/link/review", { code: st.user_code }, s);
    expect(page.status).toBe(200);
    expect(await page.text()).toContain(kp.publicKey.slice(0, 8));
  });

  it("the review POST needs CSRF and a same-origin Origin", async () => {
    const st = await linkStart(await newKeypair());
    const s = await signIn();
    expect((await post("/link/review", { code: st.user_code }, s, { withCsrf: false })).status).toBe(403);
    expect((await post("/link/review", { code: st.user_code }, s, { origin: "https://evil.example" })).status).toBe(403);
  });
});

// ------------------------------------------------------------------ L5

async function createToken(s: Session, name: string): Promise<string | null> {
  const res = await post("/tokens/create", { name }, s);
  const m = /<code id="new-token" class="secret">(qx_[A-Za-z0-9_-]{43})<\/code>/.exec(await res.text());
  return m ? m[1]! : null;
}

describe("L5: the daily quota is per account", () => {
  it("counts every token of the account against one quota", async () => {
    const s = await signIn();
    const a = (await createToken(s, "a"))!;
    const b = (await createToken(s, "b"))!;
    const ids = await accountsStub().listTokens(s.sub);
    const idOf = (n: string) => ids.find((t) => t.name === n)!.id;
    const day = utcDay(Date.now());
    await accountsStub().addUsage([
      { id: idOf("a"), day, n: 30_000 },
      { id: idOf("b"), day, n: 30_000 },
    ]);
    const { peer, name } = await readyNode(await newKeypair(), { name: null });
    const res = await fetchWorker(`https://${name}.quaxar.xyz/`, { headers: { "x-quaxar-token": b } });
    expect(res.status).toBe(429);
    expect(res.headers.get("x-quaxar-quota-remaining")).toBe("0");
    expect(a).toBeTruthy();
    peer.ws.close();
  });

  it("adds this name's unflushed requests of any token of the account", async () => {
    const s = await signIn();
    const a = (await createToken(s, "a"))!;
    const b = (await createToken(s, "b"))!;
    const id = (await accountsStub().listTokens(s.sub)).find((t) => t.name === "a")!.id;
    await accountsStub().addUsage([{ id, day: utcDay(Date.now()), n: 59_999 }]);
    const { peer, name } = await readyNode(await newKeypair(), { name: null });
    const base = `https://${name}.quaxar.xyz/`;
    const first = fetchWorker(base, { headers: { "x-quaxar-token": a } });
    const req = await peer.nextOf("request");
    peer.send({ type: "response", id: req.id, status: 200, headers: [], body: "" });
    expect((await first).status).toBe(200);
    // Token b is looked up fresh (59,999 flushed) plus 1 unflushed here.
    const second = await fetchWorker(base, { headers: { "x-quaxar-token": b } });
    expect(second.status).toBe(429);
    // After a flush the count moves to the account total; still over.
    await runInDurableObject(env.TUNNEL.getByName(name), (inst: Tunnel) => inst.flushUsage());
    expect((await fetchWorker(base, { headers: { "x-quaxar-token": b } })).status).toBe(429);
    peer.ws.close();
  });

  it("the free tier has at most 5 active tokens", async () => {
    const s = await signIn();
    for (let i = 0; i < 5; i++) expect(await createToken(s, `t${i}`)).not.toBeNull();
    const res = await post("/tokens/create", { name: "t5" }, s);
    expect(res.status).toBe(400);
    expect(await res.text()).toContain("at most 5 active tokens");
    expect(await accountsStub().listTokens(s.sub)).toHaveLength(5);
  });
});

// ------------------------------------------------------------------ L6

describe("L6: look-alike names are reserved", () => {
  it("refuses the new reserved substrings", () => {
    for (const n of [
      "my-dashboard",
      "login-here",
      "signin-now",
      "please-sign-in",
      "google-auth",
      "my-wallet-1",
      "support-desk",
      "sysadmin",
      "verify-account",
      "secure-node",
    ]) {
      expect(checkName(n), n).toBe("name_reserved");
    }
  });

  it("refuses names within Damerau-Levenshtein distance 2 of quaxar", () => {
    expect(damerauLevenshtein("quaxar", "quaxar")).toBe(0);
    expect(damerauLevenshtein("quaxar", "quasar")).toBe(1);
    expect(damerauLevenshtein("quaxar", "qauxar")).toBe(1);
    expect(damerauLevenshtein("quaxar", "quxr")).toBe(2);
    expect(damerauLevenshtein("quaxar", "bcd")).toBe(6);
    for (const n of ["quasar", "quaxr", "qauxar", "quaxxar", "kwaxar", "qu-axar", "quasar-node", "my-quaxor", "quaxar1"]) {
      expect(checkName(n), n).toBe("name_reserved");
    }
    for (const n of ["quail-node", "quick-otter-12", "aquarium", "brave-otter-42", "my-node"]) {
      expect(checkName(n), n).toBe("ok");
    }
  });

  it("the relay refuses a look-alike before the challenge", async () => {
    const { first } = await openControl(await newKeypair(), { name: "quasar-node" });
    expect(first).toMatchObject({ type: "error", code: "name_reserved" });
    expect((await fetchWorker("https://quasar.quaxar.xyz/")).status).toBe(404);
  });
});
