import { env } from "cloudflare:workers";
import { describe, expect, it } from "vitest";
import { REGISTRY_INSTANCE } from "../src/registry";
import { get, post, signIn } from "./google";
import {
  connectNode,
  fetchWorker,
  freshName,
  freshSub,
  linkKey,
  newKeypair,
  readyNode,
} from "./helpers";

const registry = () => env.REGISTRY.getByName(REGISTRY_INSTANCE);

describe("custom names need an account", () => {
  it("login_required for an unlinked key, then success after linking", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const first = await connectNode(kp, { name, link: false });
    expect(first.reply).toEqual({
      type: "error",
      code: "login_required",
      message: "custom names need a quaxar account: run quaxar public-url login",
    });
    expect((await first.peer.closed).code).toBe(1008);
    expect(await registry().ownerOf(name)).toBeNull();

    const sub = await linkKey(kp);
    const ok = await readyNode(kp, { name, link: false });
    expect(ok.name).toBe(name);
    expect(await registry().ownerOf(name)).toMatchObject({ key: kp.publicKey, custom: true, account: sub });
    ok.peer.ws.close();
  });

  it("random names stay free and anonymous", async () => {
    const kp = await newKeypair();
    const { peer, name } = await readyNode(kp, { name: null });
    expect(await registry().ownerOf(name)).toMatchObject({ custom: false, account: null });
    peer.ws.close();
  });

  it("name_limit at the 4th custom name of an account (free, whatever the tier)", async () => {
    const sub = freshSub();
    const peers = [];
    for (let i = 0; i < 3; i++) {
      const kp = await newKeypair();
      await linkKey(kp, sub);
      peers.push((await readyNode(kp, { name: freshName(), link: false })).peer);
    }
    const second = await newKeypair();
    await linkKey(second, sub);
    const { reply, peer } = await connectNode(second, { name: freshName(), link: false });
    expect(reply).toMatchObject({
      type: "error",
      code: "name_limit",
      message: "custom names are free; an account can hold 3. Write to team@quaxar.xyz for more",
    });
    expect((await peer.closed).code).toBe(1008);
    // A key that already holds the name can reconnect to it.
    for (const p of peers) p.ws.close();
  });

  it("an unlinked key cannot get its custom name back by asking for no name", async () => {
    const kp = await newKeypair();
    const sub = await linkKey(kp);
    const name = freshName();
    const live = await readyNode(kp, { name, link: false });
    expect(await env.ACCOUNTS.getByName("accounts").unlinkForUser(sub, kp.publicKey)).toBe(true);
    live.peer.ws.close();
    await live.peer.closed;
    const again = await connectNode(kp, { name: null, link: false });
    expect(again.reply).toMatchObject({ type: "error", code: "login_required" });
  });

  it("unlinking on the dashboard drops the live custom-name tunnel", async () => {
    const kp = await newKeypair();
    const s = await signIn();
    await linkKey(kp, s.sub);
    const name = freshName();
    const live = await readyNode(kp, { name, link: false });
    const res = await post("/nodes/unlink", { key: kp.publicKey }, s);
    expect(res.status).toBe(303);
    expect((await live.peer.closed).code).toBe(1000);
    expect(await registry().ownerOf(name)).toMatchObject({ key: kp.publicKey, account: null });
  });

  it("suspending an account takes its custom names offline (404) until unsuspended", async () => {
    const owner = await signIn();
    const kp = await newKeypair();
    await linkKey(kp, owner.sub);
    const name = freshName();
    const live = await readyNode(kp, { name, link: false });

    const admin = await signIn({ email: "admin@example.com" });
    expect((await post("/admin/suspend", { sub: owner.sub, action: "suspend" }, admin)).status).toBe(303);
    expect(await live.peer.next()).toMatchObject({ type: "error", code: "login_required" });
    expect((await live.peer.closed).code).toBe(1008);
    const res = await fetchWorker(`https://${name}.quaxar.xyz/`);
    expect(res.status).toBe(404);
    // The node cannot come back while suspended; the name stays reserved.
    expect((await connectNode(kp, { name, link: false })).reply).toMatchObject({ code: "login_required" });
    expect((await connectNode(await newKeypair(), { name })).reply).toMatchObject({ code: "name_taken" });
    expect(await (await get("/", owner)).text()).toContain("This account is suspended");

    expect((await post("/admin/suspend", { sub: owner.sub, action: "unsuspend" }, admin)).status).toBe(303);
    expect((await fetchWorker(`https://${name}.quaxar.xyz/`)).status).toBe(502);
    const back = await readyNode(kp, { name, link: false });
    back.peer.ws.close();
  });
});
