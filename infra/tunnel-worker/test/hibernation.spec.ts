import { env } from "cloudflare:workers";
import { evictDurableObject } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import { fetchWorker, freshName, newKeypair, Peer, readyNode } from "./helpers";

describe("hibernation", () => {
  it("node and client sockets keep working after the object is evicted", async () => {
    const kp = await newKeypair();
    const { peer: node, name } = await readyNode(kp, { name: freshName() });
    const host = `https://${name}.quaxar.xyz`;

    const res = fetchWorker(`${host}/`, { headers: { upgrade: "websocket" } });
    const open = await node.nextOf("ws_open");
    node.send({ type: "ws_accept", id: open.id });
    const client = new Peer((await res).webSocket!);

    await evictDurableObject(env.TUNNEL.getByName(name));

    // HTTP after wake-up: the node socket is found from its attachment.
    const pending = fetchWorker(`${host}/after`);
    const req = await node.nextOf("request");
    expect(req.path).toBe("/after");
    node.send({ type: "response", id: req.id, status: 200, headers: [], body: btoa("awake") });
    expect(await (await pending).text()).toBe("awake");

    // The client WebSocket stream survived too.
    client.ws.send("hi");
    expect(await node.nextOf("ws_message")).toMatchObject({ id: open.id, text: "hi" });
    node.send({ type: "ws_message", id: open.id, text: "back" });
    expect(await client.nextRaw()).toBe("back");
    node.ws.close();
  });
});
