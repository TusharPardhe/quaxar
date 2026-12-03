import { env } from "cloudflare:workers";
import { runDurableObjectAlarm } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import { REGISTRY_INSTANCE } from "../src/registry";
import {
  connectNode,
  fetchWorker,
  freshIp,
  freshName,
  newKeypair,
  openControl,
  readyNode,
  sign,
} from "./helpers";

const registry = () => env.REGISTRY.getByName(REGISTRY_INSTANCE);

describe("control handshake", () => {
  it("sends a fresh 32-byte nonce per connection", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const a = await openControl(kp, { name });
    const b = await openControl(kp, { name });
    expect(a.first.type).toBe("challenge");
    expect(a.nonce).toMatch(/^[A-Za-z0-9_-]{43}$/);
    expect(a.nonce).not.toBe(b.nonce);
    a.peer.ws.close();
    b.peer.ws.close();
  });

  it("accepts a good signature and returns the URL", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const { peer, reply } = await connectNode(kp, { name });
    expect(reply).toEqual({ type: "ready", name, url: `https://${name}.quaxar.xyz` });
    expect((await registry().ownerOf(name))?.key).toBe(kp.publicKey);
    peer.ws.close();
  });

  it("refuses a signature by another key", async () => {
    const kp = await newKeypair();
    const other = await newKeypair();
    const name = freshName();
    const { peer, nonce } = await openControl(kp, { name });
    peer.send({
      type: "hello",
      version: 1,
      public_key: kp.publicKey,
      name,
      signature: await sign(other, nonce!, name),
    });
    expect(await peer.next()).toMatchObject({ type: "error", code: "bad_signature" });
    expect((await peer.closed).code).toBe(1008);
    expect(await registry().ownerOf(name)).toBeNull();
  });

  it("refuses a signature over the wrong nonce", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const { peer } = await openControl(kp, { name });
    peer.send({
      type: "hello",
      version: 1,
      public_key: kp.publicKey,
      name,
      signature: await sign(kp, "A".repeat(43), name),
    });
    expect(await peer.next()).toMatchObject({ type: "error", code: "bad_signature" });
  });

  it("refuses a signature over a different name", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const { peer, nonce } = await openControl(kp, { name });
    peer.send({
      type: "hello",
      version: 1,
      public_key: kp.publicKey,
      name,
      signature: await sign(kp, nonce!, "some-other-name"),
    });
    expect(await peer.next()).toMatchObject({ type: "error", code: "bad_signature" });
  });

  it("refuses a replay of an old hello on a new connection", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const first = await openControl(kp, { name });
    const hello = {
      type: "hello",
      version: 1,
      public_key: kp.publicKey,
      name,
      signature: await sign(kp, first.nonce!, name),
    };
    first.peer.send(hello);
    expect((await first.peer.next()).type).toBe("ready");

    const second = await openControl(kp, { name });
    second.peer.send(hello);
    expect(await second.peer.next()).toMatchObject({ type: "error", code: "bad_signature" });
    // The live connection is untouched by the failed replay.
    first.peer.send({ type: "ping" });
    expect((await first.peer.next()).type).toBe("pong");
    first.peer.ws.close();
  });

  it("allows only one hello per connection", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const { peer, nonce } = await openControl(kp, { name });
    const hello = {
      type: "hello",
      version: 1,
      public_key: kp.publicKey,
      name,
      signature: await sign(kp, nonce!, name),
    };
    peer.send(hello);
    expect((await peer.next()).type).toBe("ready");
    peer.send(hello);
    expect((await peer.closed).code).toBe(1008);
  });

  it("refuses an unknown protocol version", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const { peer, nonce } = await openControl(kp, { name });
    peer.send({
      type: "hello",
      version: 2,
      public_key: kp.publicKey,
      name,
      signature: await sign(kp, nonce!, name),
    });
    expect(await peer.next()).toMatchObject({ type: "error", code: "version" });
  });

  it("refuses a hello whose key or name differs from the connect URL", async () => {
    const kp = await newKeypair();
    const other = await newKeypair();
    const name = freshName();
    const a = await openControl(kp, { name });
    a.peer.send({
      type: "hello",
      version: 1,
      public_key: other.publicKey,
      name,
      signature: await sign(other, a.nonce!, name),
    });
    expect(await a.peer.next()).toMatchObject({ type: "error", code: "bad_signature" });

    const b = await openControl(kp, { name });
    const otherName = freshName();
    b.peer.send({
      type: "hello",
      version: 1,
      public_key: kp.publicKey,
      name: otherName,
      signature: await sign(kp, b.nonce!, otherName),
    });
    expect(await b.peer.next()).toMatchObject({ type: "error", code: "name_invalid" });
  });

  it("returns name_invalid / name_reserved before the challenge", async () => {
    const kp = await newKeypair();
    expect((await openControl(kp, { name: "a--b" })).first).toMatchObject({
      type: "error",
      code: "name_invalid",
    });
    expect((await openControl(kp, { name: "admin" })).first).toMatchObject({
      type: "error",
      code: "name_reserved",
    });
    expect((await openControl(kp, { name: "my-xrpl-node" })).first).toMatchObject({
      type: "error",
      code: "name_reserved",
    });
  });

  it("requires a WebSocket upgrade on /v1/connect", async () => {
    const res = await fetchWorker("https://tunnel.quaxar.xyz/v1/connect");
    expect(res.status).toBe(426);
  });

  it("closes a connection that never sends a hello", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const { peer } = await openControl(kp, { name });
    // Pretend the 10 s deadline passed by running the alarm after it.
    await new Promise((r) => setTimeout(r, 10));
    const stub = env.TUNNEL.getByName(name);
    await runInObjectWithClock(stub);
    expect((await peer.closed).code).toBe(1008);
  });
});

/** Moves every pending hello deadline into the past and fires the alarm. */
async function runInObjectWithClock(stub: DurableObjectStub): Promise<void> {
  const { runInDurableObject } = await import("cloudflare:test");
  await runInDurableObject(stub, (_instance, state) => {
    for (const ws of state.getWebSockets("control")) {
      const att = ws.deserializeAttachment() as { deadline: number };
      att.deadline = 0;
      ws.serializeAttachment(att);
    }
  });
  expect(await runDurableObjectAlarm(stub)).toBe(true);
}

describe("name ownership", () => {
  it("is first come, first served", async () => {
    const a = await newKeypair();
    const b = await newKeypair();
    const name = freshName();
    const first = await readyNode(a, { name });
    const { reply } = await connectNode(b, { name });
    expect(reply).toMatchObject({ type: "error", code: "name_taken" });
    // Still owned by a, even while a is offline.
    first.peer.ws.close();
    await first.peer.closed;
    const again = await connectNode(b, { name });
    expect(again.reply).toMatchObject({ type: "error", code: "name_taken" });
  });

  it("gives a key one name: claiming another releases the old one", async () => {
    const a = await newKeypair();
    const b = await newKeypair();
    const n1 = freshName();
    const n2 = freshName();
    const first = await readyNode(a, { name: n1 });
    const second = await readyNode(a, { name: n2 });
    expect(second.name).toBe(n2);
    // The old tunnel is evicted and the name is free.
    expect((await first.peer.closed).code).toBe(1000);
    expect(await registry().ownerOf(n1)).toBeNull();
    expect((await registry().ownerOf(n2))?.key).toBe(a.publicKey);
    const third = await readyNode(b, { name: n1 });
    expect(third.name).toBe(n1);
    second.peer.ws.close();
    third.peer.ws.close();
  });

  it("assigns a random name and keeps it for the same key", async () => {
    const kp = await newKeypair();
    const first = await readyNode(kp, { name: null });
    expect(first.name).toMatch(/^[a-z]+-[a-z]+-[0-9]{2}$/);
    first.peer.ws.close();
    await first.peer.closed;
    const again = await readyNode(kp, { name: null });
    expect(again.name).toBe(first.name);
    again.peer.ws.close();
  });

  it("a key with a custom name keeps it when it asks for no name", async () => {
    const kp = await newKeypair();
    const name = freshName();
    (await readyNode(kp, { name })).peer.ws.close();
    const again = await readyNode(kp, { name: null });
    expect(again.name).toBe(name);
    again.peer.ws.close();
  });

  it("needs ?key= when no name is requested", async () => {
    const kp = await newKeypair();
    const { first } = await openControl(kp, { keyInUrl: false });
    expect(first).toMatchObject({ type: "error", code: "bad_signature" });
  });

  it("limits new keys to 5 per source IP per 24 h", async () => {
    const ip = freshIp();
    const keys = [];
    for (let i = 0; i < 5; i++) {
      const kp = await newKeypair();
      keys.push(kp);
      const { peer } = await readyNode(kp, { name: freshName(), ip });
      peer.ws.close();
    }
    const sixth = await connectNode(await newKeypair(), { name: freshName(), ip });
    expect(sixth.reply).toMatchObject({ type: "error", code: "rate_limited" });
    // A known key from the same IP is not a new key.
    const back = await readyNode(keys[0]!, { name: null, ip });
    back.peer.ws.close();
    // Another IP is unaffected.
    const other = await readyNode(await newKeypair(), { name: freshName(), ip: freshIp() });
    other.peer.ws.close();
  });

  it("release frees the name and closes the tunnel", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const { peer } = await readyNode(kp, { name });
    peer.send({ type: "release" });
    expect((await peer.closed).code).toBe(1000);
    expect(await registry().ownerOf(name)).toBeNull();
    const res = await fetchWorker(`https://${name}.quaxar.xyz/`);
    expect(res.status).toBe(502);
    // Anyone can now take it.
    const b = await readyNode(await newKeypair(), { name });
    b.peer.ws.close();
  });

  it("a new connection for the same key replaces the old one", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const old = await readyNode(kp, { name });
    const fresh = await readyNode(kp, { name });
    expect((await old.peer.closed).code).toBe(1000);
    const pending = fetchWorker(`https://${name}.quaxar.xyz/x`);
    const req = await fresh.peer.nextOf("request");
    fresh.peer.send({ type: "response", id: req.id, status: 200, headers: [], body: btoa("new") });
    expect(await (await pending).text()).toBe("new");
    fresh.peer.ws.close();
  });

  it("releases names whose owner was not seen for 30 days", async () => {
    const a = await newKeypair();
    const b = await newKeypair();
    const name = freshName();
    const first = await readyNode(a, { name });
    first.peer.ws.close();
    await first.peer.closed;
    // Let the disconnect `touch` land before back-dating the row.
    await new Promise((r) => setTimeout(r, 100));
    const { runInDurableObject } = await import("cloudflare:test");
    await runInDurableObject(registry(), (_i, state) => {
      state.storage.sql.exec(
        "UPDATE names SET last_seen = ? WHERE name = ?",
        Date.now() - 31 * 24 * 3600 * 1000,
        name,
      );
    });
    // The Tunnel keeps the same "last seen" for its connect cheap path.
    await runInDurableObject(env.TUNNEL.getByName(name), async (_i, state) => {
      await state.storage.put("last_touch", Date.now() - 31 * 24 * 3600 * 1000);
    });
    const taken = await readyNode(b, { name });
    expect(taken.name).toBe(name);
    taken.peer.ws.close();
  });
});

describe("keepalive", () => {
  it("the relay pings from its alarm and answers node pings", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const { peer } = await readyNode(kp, { name });
    expect(await runDurableObjectAlarm(env.TUNNEL.getByName(name))).toBe(true);
    expect(await peer.next()).toEqual({ type: "ping" });
    peer.send({ type: "pong" });
    peer.send({ type: "ping" });
    expect(await peer.next()).toEqual({ type: "pong" });
    peer.ws.close();
  });
});
