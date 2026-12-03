import { env } from "cloudflare:workers";
import { describe, expect, it } from "vitest";
import { checkName, parseBlocked, randomName, RESERVED_NAMES } from "../src/names";
import { REGISTRY_INSTANCE } from "../src/registry";
import { ADJECTIVES, NOUNS } from "../src/words";
import { freshIp, newKeypair } from "./helpers";

describe("name validation", () => {
  it("accepts valid names", () => {
    for (const n of ["abc", "brave-otter-42", "a1b", "0x0", "a".repeat(32), "my-node"]) {
      expect(checkName(n), n).toBe("ok");
    }
  });

  it("rejects invalid formats", () => {
    for (const n of [
      "",
      "ab",
      "a".repeat(33),
      "-abc",
      "abc-",
      "a--b",
      "ABC",
      "a_b",
      "a.b",
      "héllo",
      "a b",
    ]) {
      expect(checkName(n), n).toBe("name_invalid");
    }
  });

  it("refuses every reserved name and reserved substring", () => {
    for (const n of RESERVED_NAMES) {
      // "ns" and "ws" are too short to be valid at all; the rest are reserved.
      expect(checkName(n), n).not.toBe("ok");
    }
    for (const n of ["www", "tunnel", "api", "admin", "validators", "wss", "localhost"]) {
      expect(checkName(n), n).toBe("name_reserved");
    }
    for (const n of ["my-quaxar", "ripplenode", "xrpl-1", "the-xrp-ledger", "official-node"]) {
      expect(checkName(n), n).toBe("name_reserved");
    }
  });

  it("parses the block list", () => {
    expect([...parseBlocked(" bad-one, Bad-Two ,,")]).toEqual(["bad-one", "bad-two"]);
    expect(parseBlocked("").size).toBe(0);
  });
});

describe("random names", () => {
  it("word lists are about 100 friendly lowercase words each, without duplicates", () => {
    for (const list of [ADJECTIVES, NOUNS]) {
      expect(list.length).toBeGreaterThanOrEqual(95);
      expect(new Set(list).size).toBe(list.length);
      for (const w of list) expect(w).toMatch(/^[a-z]{2,10}$/);
    }
  });

  it("generates valid, non-reserved adjective-noun-NN names", () => {
    for (let i = 0; i < 2000; i++) {
      const n = randomName();
      expect(n).toMatch(/^[a-z]+-[a-z]+-[1-9][0-9]$/);
      expect(checkName(n), n).toBe("ok");
    }
  });

  it("the Registry never hands the same random name to two keys", async () => {
    const registry = env.REGISTRY.getByName(REGISTRY_INSTANCE);
    const seen = new Set<string>();
    for (let i = 0; i < 150; i++) {
      const kp = await newKeypair();
      const r = await registry.candidateFor(kp.publicKey, freshIp());
      expect(r.ok).toBe(true);
      if (r.ok) {
        expect(seen.has(r.name)).toBe(false);
        seen.add(r.name);
      }
    }
  });

  it("the same key gets the same pending candidate back", async () => {
    const registry = env.REGISTRY.getByName(REGISTRY_INSTANCE);
    const kp = await newKeypair();
    const ip = freshIp();
    const a = await registry.candidateFor(kp.publicKey, ip);
    const b = await registry.candidateFor(kp.publicKey, ip);
    expect(a).toEqual(b);
  });
});
