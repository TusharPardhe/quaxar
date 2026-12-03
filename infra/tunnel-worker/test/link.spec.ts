import { runInDurableObject } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import { bytesToBase64Url } from "../src/protocol";
import { get, post, signIn } from "./google";
import { accountsStub, fetchWorker, freshIp, newKeypair, type Keypair } from "./helpers";

const TUNNEL = "https://tunnel.quaxar.xyz";

async function signText(kp: Keypair, text: string): Promise<string> {
  const sig = await crypto.subtle.sign({ name: "Ed25519" }, kp.privateKey, new TextEncoder().encode(text));
  return bytesToBase64Url(new Uint8Array(sig));
}

export async function signedBody(kp: Keypair, context: string, ts = Math.floor(Date.now() / 1000)) {
  return { public_key: kp.publicKey, timestamp: ts, signature: await signText(kp, `${context}:${kp.publicKey}:${ts}`) };
}

export function postJson(path: string, body: unknown, ip = freshIp()): Promise<Response> {
  return fetchWorker(`${TUNNEL}${path}`, {
    method: "POST",
    headers: { "content-type": "application/json", "cf-connecting-ip": ip },
    body: JSON.stringify(body),
  });
}

interface Started {
  link_code: string;
  user_code: string;
  url: string;
  expires_in: number;
  interval: number;
}

export async function linkStart(kp: Keypair, ip?: string): Promise<Started> {
  const res = await postJson("/v1/link/start", await signedBody(kp, "quaxar-link-v1"), ip);
  if (res.status !== 200) throw new Error(`start ${res.status}: ${await res.text()}`);
  return (await res.json()) as Started;
}

const poll = async (code: string) => (await postJson("/v1/link/poll", { link_code: code })).json();

describe("device linking", () => {
  it("start (signed) -> approve on the page -> poll linked", async () => {
    const kp = await newKeypair();
    const st = await linkStart(kp);
    expect(st.user_code).toMatch(/^[BCDFGHJKLMNPQRSTVWXZ]{4}-[BCDFGHJKLMNPQRSTVWXZ]{4}$/);
    expect(st.link_code).toMatch(/^[A-Za-z0-9_-]{43}$/);
    expect(st.url).toBe(`https://dashboard.quaxar.xyz/link?code=${st.user_code}`);
    expect(st.expires_in).toBe(600);
    expect(st.interval).toBe(5);
    expect(await poll(st.link_code)).toEqual({ status: "pending" });

    // Not signed in: the page asks for sign-in and reveals nothing about the code.
    const anon = await (await get(`/link?code=${st.user_code}`)).text();
    expect(anon).toContain("Sign in with Google");
    expect(anon).not.toContain(kp.publicKey.slice(0, 8));

    const s = await signIn({ email: "alice@gmail.com" });
    const pageText = await (await get(`/link?code=${st.user_code}`, s)).text();
    expect(pageText).toContain(kp.publicKey.slice(0, 8));
    expect(pageText).toContain(st.user_code);

    const res = await post("/link/approve", { code: st.user_code }, s);
    expect(res.status).toBe(200);
    expect(await res.text()).toContain("Node linked");
    expect(await poll(st.link_code)).toEqual({ status: "linked", email: "a***@gmail.com" });
    expect(await accountsStub().accountForKey(kp.publicKey)).toEqual({ sub: s.sub, suspended: false });

    // The overview lists the node.
    expect(await (await get("/", s)).text()).toContain(kp.publicKey.slice(0, 8));
  });

  it("deny is reported to the node", async () => {
    const kp = await newKeypair();
    const st = await linkStart(kp);
    const s = await signIn();
    expect((await post("/link/deny", { code: st.user_code }, s)).status).toBe(200);
    expect(await poll(st.link_code)).toEqual({ status: "denied" });
    expect(await accountsStub().accountForKey(kp.publicKey)).toBeNull();
  });

  it("refuses a wrong signature, a stale timestamp and a replayed start", async () => {
    const kp = await newKeypair();
    const other = await newKeypair();
    const ts = Math.floor(Date.now() / 1000);
    const forged = { public_key: kp.publicKey, timestamp: ts, signature: await signText(other, `quaxar-link-v1:${kp.publicKey}:${ts}`) };
    const r1 = await postJson("/v1/link/start", forged);
    expect(r1.status).toBe(401);
    expect(await r1.json()).toMatchObject({ error: "bad_signature" });

    // Signed over the unlink context: not valid for start.
    const wrongContext = await signedBody(kp, "quaxar-unlink-v1");
    expect((await postJson("/v1/link/start", wrongContext)).status).toBe(401);

    for (const off of [-301, 301]) {
      const r = await postJson("/v1/link/start", await signedBody(kp, "quaxar-link-v1", ts + off));
      expect(r.status).toBe(400);
      expect(await r.json()).toMatchObject({ error: "stale_timestamp" });
    }

    const body = await signedBody(kp, "quaxar-link-v1");
    expect((await postJson("/v1/link/start", body)).status).toBe(200);
    const again = await postJson("/v1/link/start", body);
    expect(again.status).toBe(409);
    expect(await again.json()).toMatchObject({ error: "replayed" });
  });

  it("rejects malformed bodies", async () => {
    for (const body of ["not json", "[]", JSON.stringify({ public_key: "x", timestamp: 1, signature: "y" })]) {
      const res = await fetchWorker(`${TUNNEL}/v1/link/start`, { method: "POST", body });
      expect(res.status).toBe(400);
    }
    expect((await fetchWorker(`${TUNNEL}/v1/link/start`)).status).toBe(405);
    expect((await fetchWorker(`${TUNNEL}/v1/link/start`, { method: "POST", body: "x".repeat(5000) })).status).toBe(413);
    expect((await postJson("/v1/link/poll", { link_code: "../../etc" })).status).toBe(400);
  });

  it("limits link starts to 10 per IP per hour", async () => {
    const ip = freshIp();
    for (let i = 0; i < 10; i++) await linkStart(await newKeypair(), ip);
    const res = await postJson("/v1/link/start", await signedBody(await newKeypair(), "quaxar-link-v1"), ip);
    expect(res.status).toBe(429);
    expect(await res.json()).toMatchObject({ error: "rate_limited" });
  });

  it("an expired code cannot be approved and polls as expired", async () => {
    const kp = await newKeypair();
    const st = await linkStart(kp);
    await runInDurableObject(accountsStub(), (_i, state) => {
      state.storage.sql.exec("UPDATE link_codes SET expires_at = ? WHERE user_code = ?", Date.now() - 1, st.user_code);
    });
    const s = await signIn();
    const res = await post("/link/approve", { code: st.user_code }, s);
    expect(res.status).toBe(400);
    expect(await res.text()).toContain("unknown or has expired");
    expect(await poll(st.link_code)).toEqual({ status: "expired" });
    expect(await accountsStub().accountForKey(kp.publicKey)).toBeNull();
  });

  it("a code is single-use", async () => {
    const kp = await newKeypair();
    const st = await linkStart(kp);
    const a = await signIn();
    expect((await post("/link/approve", { code: st.user_code }, a)).status).toBe(200);
    const b = await signIn();
    const res = await post("/link/approve", { code: st.user_code }, b);
    expect(res.status).toBe(400);
    expect(await res.text()).toContain("already used");
    expect((await accountsStub().accountForKey(kp.publicKey))?.sub).toBe(a.sub);
  });

  it("stops a session after 5 wrong codes, even for the right code", async () => {
    const kp = await newKeypair();
    const st = await linkStart(kp);
    const s = await signIn();
    const guesses = ["BBBB-BBBB", "CCCC-CCCC", "DDDD-DDDD", "FFFF-FFFF"];
    for (const g of guesses) expect((await post("/link/approve", { code: g }, s)).status).toBe(400);
    // Viewing a wrong code counts too, so the page is not a guessing oracle.
    expect((await get("/link?code=GGGG-GGGG", s)).status).toBe(404);
    const blocked = await post("/link/approve", { code: st.user_code }, s);
    expect(blocked.status).toBe(429);
    expect((await get(`/link?code=${st.user_code}`, s)).status).toBe(429);
    expect(await accountsStub().accountForKey(kp.publicKey)).toBeNull();
  });

  it("approve needs CSRF and a same-origin Origin", async () => {
    const kp = await newKeypair();
    const st = await linkStart(kp);
    const s = await signIn();
    expect((await post("/link/approve", { code: st.user_code }, s, { withCsrf: false })).status).toBe(403);
    expect((await post("/link/approve", { code: st.user_code }, s, { origin: "https://evil.example" })).status).toBe(403);
    expect(await poll(st.link_code)).toEqual({ status: "pending" });
  });

  it("signed /v1/link/remove unlinks the key", async () => {
    const kp = await newKeypair();
    const st = await linkStart(kp);
    const s = await signIn();
    await post("/link/approve", { code: st.user_code }, s);
    const forged = await signedBody(await newKeypair(), "quaxar-unlink-v1");
    expect((await postJson("/v1/link/remove", { ...forged, public_key: kp.publicKey })).status).toBe(401);
    const body = await signedBody(kp, "quaxar-unlink-v1");
    const res = await postJson("/v1/link/remove", body);
    expect(await res.json()).toEqual({ status: "unlinked" });
    expect(await accountsStub().accountForKey(kp.publicKey)).toBeNull();
    expect((await postJson("/v1/link/remove", body)).status).toBe(409);
    // A fresh signature (Ed25519 is deterministic, so a new timestamp) is not a replay.
    const later = await signedBody(kp, "quaxar-unlink-v1", body.timestamp + 1);
    expect(await (await postJson("/v1/link/remove", later)).json()).toEqual({
      status: "not_linked",
    });
  });
});
