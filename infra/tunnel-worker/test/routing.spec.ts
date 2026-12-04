import { describe, expect, it } from "vitest";
import { fetchWorker } from "./helpers";

describe("host routing", () => {
  it("serves a plain-text status on tunnel.quaxar.xyz/", async () => {
    const res = await fetchWorker("https://tunnel.quaxar.xyz/");
    expect(res.status).toBe(200);
    expect(res.headers.get("content-type")).toContain("text/plain");
    expect(await res.text()).toContain("quaxar public URL relay");
  });

  it("404s other tunnel paths", async () => {
    expect((await fetchWorker("https://tunnel.quaxar.xyz/admin")).status).toBe(404);
    expect((await fetchWorker("https://tunnel.quaxar.xyz/v1/connect/x")).status).toBe(404);
  });

  it("never proxies the apex, www, reserved, invalid, deeper or foreign hosts", async () => {
    for (const host of [
      "quaxar.xyz",
      "www.quaxar.xyz",
      "admin.quaxar.xyz",
      "status.quaxar.xyz",
      "my-quaxar-node.quaxar.xyz",
      "ripple-fan.quaxar.xyz",
      "a--b.quaxar.xyz",
      "ab.quaxar.xyz",
      "a.b.quaxar.xyz",
      "brave-otter-42.tunnel.quaxar.xyz",
      "example.com",
      "quaxar.xyz.evil.com",
    ]) {
      const res = await fetchWorker(`https://${host}/`);
      expect(res.status, host).toBe(404);
    }
  });
});

describe("hosted API host", () => {
  it("api.quaxar.xyz is the hosted API, not a 404: without a key it is 401", async () => {
    expect((await fetchWorker("https://api.quaxar.xyz/")).status).toBe(401);
  });
});

describe("admin block list (BLOCKED_NAMES)", () => {
  it("404s client traffic for a blocked name", async () => {
    expect((await fetchWorker("https://blocked-name.quaxar.xyz/")).status).toBe(404);
    expect((await fetchWorker("https://also-blocked.quaxar.xyz/")).status).toBe(404);
  });

  it("refuses to register a blocked name", async () => {
    const { newKeypair, openControl } = await import("./helpers");
    const { first } = await openControl(await newKeypair(), { name: "blocked-name" });
    expect(first).toMatchObject({ type: "error", code: "name_reserved" });
  });
});
