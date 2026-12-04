import { describe, expect, it } from "vitest";
import { MiB } from "../src/protocol";
import { IP_RPS, MAX_CLIENT_WEBSOCKETS, MAX_PENDING_HTTP, NAME_RPS } from "../src/tunnel";
import { fetchWorker, freshIp, freshName, newKeypair, Peer, readyNode, type Frame } from "./helpers";

async function liveNode(): Promise<{ peer: Peer; name: string; base: string }> {
  const kp = await newKeypair();
  const { peer, name } = await readyNode(kp, { name: freshName() });
  return { peer, name, base: `https://${name}.quaxar.xyz` };
}

/** Answers every `request` frame with `reply(frame)` until the socket closes. */
function autoRespond(peer: Peer, reply: (f: Frame) => unknown): () => void {
  let stop = false;
  void (async () => {
    while (!stop) {
      let f: Frame;
      try {
        f = await peer.next(5000);
      } catch {
        return;
      }
      if (f.type === "request") peer.send(reply(f));
    }
  })();
  return () => {
    stop = true;
  };
}

describe("HTTP relay", () => {
  it("round-trips a request and filters headers both ways", async () => {
    const { peer, base } = await liveNode();
    const pending = fetchWorker(`${base}/rpc?x=1`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        accept: "application/json",
        "user-agent": "test-agent",
        origin: "https://example.org",
        authorization: "Bearer secret",
        "x-forwarded-for": "10.0.0.1",
        forwarded: "for=10.0.0.1",
        "x-user": "admin",
        cookie: "a=b",
        "cf-connecting-ip": "203.0.113.9",
      },
      body: '{"method":"server_info"}',
    });
    const req = await peer.nextOf("request");
    expect(req).toMatchObject({
      type: "request",
      method: "POST",
      path: "/rpc?x=1",
      client_ip: "203.0.113.9",
      body: btoa('{"method":"server_info"}'),
    });
    expect(typeof req.id).toBe("number");
    const sent = Object.fromEntries(req.headers as [string, string][]);
    expect(sent).toEqual({
      "content-type": "application/json",
      accept: "application/json",
      "user-agent": "test-agent",
      origin: "https://example.org",
    });

    peer.send({
      type: "response",
      id: req.id,
      status: 200,
      headers: [
        ["content-type", "application/json"],
        ["set-cookie", "session=1"],
        ["Set-Cookie", "other=2"],
        ["connection", "close"],
        ["transfer-encoding", "chunked"],
        ["content-security-policy", "default-src *"],
        ["access-control-allow-origin", "https://evil.example"],
        ["x-custom", "kept"],
      ],
      body: btoa('{"result":{}}'),
    });
    const res = await pending;
    expect(res.status).toBe(200);
    expect(await res.text()).toBe('{"result":{}}');
    expect(res.headers.get("set-cookie")).toBeNull();
    expect(res.headers.get("connection")).toBeNull();
    // Response headers from the node are an allow-list (audit L1).
    expect(res.headers.get("x-custom")).toBeNull();
    expect(res.headers.get("content-type")).toBe("application/json");
    expect(res.headers.get("content-security-policy")).toBe("default-src 'none'; sandbox");
    expect(res.headers.get("x-content-type-options")).toBe("nosniff");
    expect(res.headers.get("referrer-policy")).toBe("no-referrer");
    expect(res.headers.get("access-control-allow-origin")).toBe("*");
    expect(res.headers.get("cache-control")).toBe("no-store");
    peer.ws.close();
  });

  it("proxies GET / like any other request", async () => {
    const { peer, base } = await liveNode();
    const pending = fetchWorker(`${base}/`);
    const req = await peer.nextOf("request");
    expect(req).toMatchObject({ method: "GET", path: "/", body: "" });
    peer.send({ type: "response", id: req.id, status: 200, headers: [["content-type", "text/html"]], body: btoa("<p>hi</p>") });
    const res = await pending;
    expect(await res.text()).toBe("<p>hi</p>");
    peer.ws.close();
  });

  it("answers OPTIONS itself with CORS", async () => {
    const { peer, base } = await liveNode();
    const res = await fetchWorker(`${base}/`, { method: "OPTIONS" });
    expect(res.status).toBe(204);
    expect(res.headers.get("access-control-allow-origin")).toBe("*");
    expect(res.headers.get("access-control-allow-methods")).toBe("GET, POST, OPTIONS");
    expect(await peer.silentFor(200)).toBe(true);
    peer.ws.close();
  });

  it("returns 405 for other methods", async () => {
    const { peer, base } = await liveNode();
    for (const method of ["PUT", "DELETE", "PATCH", "HEAD"]) {
      const res = await fetchWorker(`${base}/`, { method });
      expect(res.status, method).toBe(405);
    }
    expect(await peer.silentFor(200)).toBe(true);
    peer.ws.close();
  });

  it("returns 413 for a large Content-Length and for a large streamed body", async () => {
    const { peer, base } = await liveNode();
    const big = new Uint8Array(MiB + 1);
    const r1 = await fetchWorker(`${base}/`, { method: "POST", body: big });
    expect(r1.status).toBe(413);

    // No Content-Length: the size is counted while reading.
    const stream = new ReadableStream<Uint8Array>({
      start(c) {
        for (let i = 0; i < 5; i++) c.enqueue(new Uint8Array(256 * 1024));
        c.close();
      },
    });
    const r2 = await fetchWorker(`${base}/`, { method: "POST", body: stream });
    expect(r2.status).toBe(413);

    // Exactly 1 MiB is allowed.
    const ok = fetchWorker(`${base}/`, { method: "POST", body: new Uint8Array(MiB) });
    const req = await peer.nextOf("request");
    expect(atob(req.body as string).length).toBe(MiB);
    peer.send({ type: "response", id: req.id, status: 200, headers: [], body: "" });
    expect((await ok).status).toBe(200);
    peer.ws.close();
  });

  it("returns 502 when no node is connected", async () => {
    const res = await fetchWorker(`https://${freshName()}.quaxar.xyz/`);
    expect(res.status).toBe(502);
    expect(await res.text()).toContain("this node is offline");
    expect(res.headers.get("x-content-type-options")).toBe("nosniff");
  });

  it("returns 502 to in-flight requests when the node drops", async () => {
    const { peer, base } = await liveNode();
    const pending = fetchWorker(`${base}/`);
    await peer.nextOf("request");
    peer.ws.close();
    expect((await pending).status).toBe(502);
  });

  it("returns 504 when the node does not answer in time", async () => {
    const { peer, base } = await liveNode();
    const res = await fetchWorker(`${base}/`); // HTTP_TIMEOUT_MS is 400 in tests
    expect(res.status).toBe(504);
    // A late answer for the expired stream is ignored.
    const req = await peer.nextOf("request");
    peer.send({ type: "response", id: req.id, status: 200, headers: [], body: "" });
    peer.ws.close();
  });

  it("rate limits anonymous clients per IP (5/s) with 429 and Retry-After", async () => {
    expect(IP_RPS).toBe(5);
    const { peer, base } = await liveNode();
    const stop = autoRespond(peer, (f) => ({ type: "response", id: f.id, status: 200, headers: [], body: "" }));
    const ip = freshIp();
    const started = Date.now();
    const results = await Promise.all(
      Array.from({ length: 20 }, () => fetchWorker(`${base}/`, { headers: { "cf-connecting-ip": ip } })),
    );
    const limited = results.filter((r) => r.status === 429);
    const refill = Math.ceil(((Date.now() - started) / 1000) * IP_RPS);
    expect(limited.length).toBeGreaterThanOrEqual(10);
    expect(limited[0]!.headers.get("retry-after")).toBe("1");
    expect(results.filter((r) => r.status === 200).length).toBeLessThanOrEqual(IP_RPS + refill);
    // Another IP still gets through.
    const other = await fetchWorker(`${base}/`, { headers: { "cf-connecting-ip": freshIp() } });
    expect(other.status).toBe(200);
    stop();
    peer.ws.close();
  });

  it("rate limits per name (100/s for all traffic together)", async () => {
    // Sized to measured node capacity: 100/s is ~20% of heavy-read capacity.
    expect(NAME_RPS).toBe(100);
    expect(MAX_CLIENT_WEBSOCKETS).toBe(200);
    expect(MAX_PENDING_HTTP).toBe(128);
    expect(IP_RPS).toBe(5);
    const { peer, base } = await liveNode();
    const stop = autoRespond(peer, (f) => ({ type: "response", id: f.id, status: 200, headers: [], body: "" }));
    // 60 addresses x 5 requests: every per-IP bucket allows its 5, so only
    // the per-name bucket (a burst of 100, refilled at 100/s) can refuse.
    const ips = Array.from({ length: 60 }, () => freshIp());
    const started = Date.now();
    const results = await Promise.all(
      Array.from({ length: 300 }, (_, i) =>
        fetchWorker(`${base}/`, { headers: { "cf-connecting-ip": ips[i % 60]! } }),
      ),
    );
    const refill = Math.ceil(((Date.now() - started) / 1000) * NAME_RPS);
    const ok = results.filter((r) => r.status === 200).length;
    const limited = results.filter((r) => r.status === 429);
    expect(ok + limited.length).toBe(300);
    // The 100/s per-name cap holds.
    expect(ok).toBeGreaterThan(50);
    expect(ok).toBeLessThanOrEqual(NAME_RPS + refill);
    if (refill < 100) expect(limited.length).toBeGreaterThan(0);
    stop();
    peer.ws.close();
  });
});

describe("malformed node frames", () => {
  it("are ignored without affecting the tunnel or other names", async () => {
    const a = await liveNode();
    const b = await liveNode();
    const pending = fetchWorker(`${a.base}/`);
    const req = await a.peer.nextOf("request");
    const id = req.id as number;
    for (const bad of [
      {},
      [1, 2, 3],
      JSON.stringify("a JSON string, not an object"),
      "null",
      "42",
      { type: "response" },
      { type: "response", id: id + 1, status: 200, headers: [], body: "" },
      { type: "response", id: -1, status: 200 },
      { type: "response", id, status: "200", headers: [], body: "" },
      { type: "response", id, status: 99, headers: [], body: "" },
      { type: "response", id, status: 600, headers: [], body: "" },
      { type: "response", id, status: 200.5, headers: [], body: "" },
      { type: "response", id, status: 200, headers: "content-type: x", body: "" },
      { type: "response", id, status: 200, headers: [["a"]], body: "" },
      { type: "response", id, status: 200, headers: [[1, 2]], body: "" },
      { type: "response", id, status: 200, headers: [], body: "not base64!!" },
      { type: "response", id, status: 200, headers: [], body: 42 },
      { type: "ws_message", id: 12345, text: "nobody" },
      { type: "ws_close", id: 12345, code: 1000 },
      { type: "ws_accept", id: 12345 },
      { type: "unknown_type", id },
      { type: "hello_not" },
    ]) {
      a.peer.send(bad);
    }
    // Still alive and the real answer still goes through.
    a.peer.send({ type: "response", id, status: 201, headers: [["bad header name", "x"]], body: btoa("ok") });
    const res = await pending;
    expect(res.status).toBe(201);
    expect(await res.text()).toBe("ok");

    // The other name is unaffected.
    const pb = fetchWorker(`${b.base}/`);
    const rb = await b.peer.nextOf("request");
    b.peer.send({ type: "response", id: rb.id, status: 200, headers: [], body: btoa("b") });
    expect(await (await pb).text()).toBe("b");
    a.peer.ws.close();
    b.peer.ws.close();
  });

  it("an oversize response body is ignored (8 MiB cap)", async () => {
    const { peer, base } = await liveNode();
    const res = fetchWorker(`${base}/`);
    const req = await peer.nextOf("request");
    // A body over 8 MiB also makes the frame exceed the 8 MiB frame cap.
    const body = btoa("x".repeat(8 * MiB + 3));
    expect(body.length).toBeGreaterThan(8 * MiB);
    peer.send({ type: "response", id: req.id, status: 200, headers: [], body });
    // Either the frame cap (close 1008) or the body cap rejects it; never a 200.
    expect((await res).status).not.toBe(200);
  });

  it("invalid JSON closes the control socket with 1008", async () => {
    const { peer, base } = await liveNode();
    peer.send("{not json");
    expect((await peer.closed).code).toBe(1008);
    expect((await fetchWorker(`${base}/`)).status).toBe(502);
  });

  it("a control frame over 8 MiB closes the socket with 1008", async () => {
    const { peer } = await liveNode();
    peer.send(JSON.stringify({ type: "pong", pad: "x".repeat(8 * MiB) }));
    expect((await peer.closed).code).toBe(1008);
  });

  it("binary control frames close the socket with 1008", async () => {
    const { peer } = await liveNode();
    peer.ws.send(new Uint8Array([1, 2, 3]));
    expect((await peer.closed).code).toBe(1008);
  });

  it("traffic frames before the hello are ignored", async () => {
    const kp = await newKeypair();
    const name = freshName();
    const { openControl } = await import("./helpers");
    const { peer } = await openControl(kp, { name });
    peer.send({ type: "release" });
    peer.send({ type: "response", id: 1, status: 200, headers: [], body: "" });
    expect((await fetchWorker(`https://${name}.quaxar.xyz/`)).status).toBe(502);
    peer.ws.close();
  });
});
