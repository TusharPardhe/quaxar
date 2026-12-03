import { describe, expect, it } from "vitest";
import { MiB } from "../src/protocol";
import { fetchWorker, freshName, newKeypair, Peer, readyNode } from "./helpers";

async function liveNode() {
  const kp = await newKeypair();
  const { peer, name } = await readyNode(kp, { name: freshName() });
  return { node: peer, host: `https://${name}.quaxar.xyz` };
}

async function openClient(node: Peer, host: string, headers: Record<string, string> = {}) {
  const res = fetchWorker(`${host}/ws?x=1`, { headers: { upgrade: "websocket", ...headers } });
  const open = await node.nextOf("ws_open");
  return { res, open };
}

describe("WebSocket relay", () => {
  it("round-trips text messages and closes both ways", async () => {
    const { node, host } = await liveNode();
    const { res, open } = await openClient(node, host, {
      origin: "https://example.org",
      authorization: "Bearer x",
      "x-forwarded-for": "10.1.1.1",
      "cf-connecting-ip": "203.0.113.7",
    });
    expect(open).toMatchObject({ type: "ws_open", path: "/ws?x=1", client_ip: "203.0.113.7" });
    const hdrs = Object.fromEntries(open.headers as [string, string][]);
    expect(hdrs.origin).toBe("https://example.org");
    expect(hdrs.authorization).toBeUndefined();
    expect(hdrs["x-forwarded-for"]).toBeUndefined();

    node.send({ type: "ws_accept", id: open.id });
    const r = await res;
    expect(r.status).toBe(101);
    const client = new Peer(r.webSocket!);

    client.ws.send('{"command":"server_info"}');
    expect(await node.nextOf("ws_message")).toEqual({
      type: "ws_message",
      id: open.id,
      text: '{"command":"server_info"}',
    });

    // Binary from the client is dropped.
    client.ws.send(new Uint8Array([1, 2]));
    client.ws.send("after-binary");
    expect((await node.nextOf("ws_message")).text).toBe("after-binary");

    node.send({ type: "ws_message", id: open.id, text: '{"result":{}}' });
    expect(await client.nextRaw()).toBe('{"result":{}}');

    node.send({ type: "ws_close", id: open.id, code: 4000 });
    expect((await client.closed).code).toBe(4000);
    node.ws.close();
  });

  it("tells the node when the client closes", async () => {
    const { node, host } = await liveNode();
    const { res, open } = await openClient(node, host);
    node.send({ type: "ws_accept", id: open.id });
    const client = new Peer((await res).webSocket!);
    client.ws.close(1000, "bye");
    expect(await node.nextOf("ws_close")).toMatchObject({ id: open.id, code: 1000 });
    node.ws.close();
  });

  it("passes on a ws_reject status", async () => {
    const { node, host } = await liveNode();
    const { res, open } = await openClient(node, host);
    node.send({ type: "ws_reject", id: open.id, status: 403 });
    expect((await res).status).toBe(403);
    node.ws.close();
  });

  it("returns 504 when the node never accepts", async () => {
    const { node, host } = await liveNode();
    const { res, open } = await openClient(node, host);
    expect((await res).status).toBe(504);
    expect(await node.nextOf("ws_close")).toMatchObject({ id: open.id });
    node.ws.close();
  });

  it("returns 502 with no node", async () => {
    const res = await fetchWorker(`https://${freshName()}.quaxar.xyz/`, {
      headers: { upgrade: "websocket" },
    });
    expect(res.status).toBe(502);
  });

  it("closes the client with 1009 on a message over 1 MiB", async () => {
    const { node, host } = await liveNode();
    const { res, open } = await openClient(node, host);
    node.send({ type: "ws_accept", id: open.id });
    const client = new Peer((await res).webSocket!);
    client.ws.send("x".repeat(MiB + 1));
    expect((await client.closed).code).toBe(1009);
    expect(await node.nextOf("ws_close")).toMatchObject({ id: open.id, code: 1009 });
    node.ws.close();
  });

  it("closes the client with 1009 when the node sends over 1 MiB", async () => {
    const { node, host } = await liveNode();
    const { res, open } = await openClient(node, host);
    node.send({ type: "ws_accept", id: open.id });
    const client = new Peer((await res).webSocket!);
    node.send({ type: "ws_message", id: open.id, text: "y".repeat(MiB + 1) });
    expect((await client.closed).code).toBe(1009);
    node.ws.close();
  });

  it("closes client sockets when the node goes away", async () => {
    const { node, host } = await liveNode();
    const { res, open } = await openClient(node, host);
    node.send({ type: "ws_accept", id: open.id });
    const client = new Peer((await res).webSocket!);
    node.ws.close();
    expect((await client.closed).code).toBe(1001);
  });
});
