import { describe, expect, it } from "vitest";
import { EdgeLimiter, rateKey } from "../src/ratelimit";

describe("rateKey (audit M4)", () => {
  it("keeps IPv4 addresses as they are", () => {
    expect(rateKey("203.0.113.9")).toBe("203.0.113.9");
    expect(rateKey(" 198.51.100.1 ")).toBe("198.51.100.1");
  });

  it("maps IPv6 addresses to their /64", () => {
    expect(rateKey("2001:db8:1:2:3:4:5:6")).toBe("2001:db8:1:2::/64");
    expect(rateKey("2001:0DB8:0001:0002:ffff:0:0:1")).toBe("2001:db8:1:2::/64");
    // Compressed forms.
    expect(rateKey("2001:db8::1")).toBe("2001:db8:0:0::/64");
    expect(rateKey("2001:db8:1:2::")).toBe("2001:db8:1:2::/64");
    expect(rateKey("2001:db8:1::2:3")).toBe("2001:db8:1:0::/64");
    expect(rateKey("::1")).toBe("0:0:0:0::/64");
    expect(rateKey("::")).toBe("0:0:0:0::/64");
    expect(rateKey("fe80::1%eth0")).toBe("fe80:0:0:0::/64");
    expect(rateKey("[2001:db8::7]")).toBe("2001:db8:0:0::/64");
    // Every address of one /64 is one key; the next /64 is another.
    const a = rateKey("2600:1700:abcd:1234:1::1");
    expect(rateKey("2600:1700:abcd:1234:ffff:ffff:ffff:ffff")).toBe(a);
    expect(rateKey("2600:1700:abcd:1235::1")).not.toBe(a);
  });

  it("maps IPv4-mapped IPv6 addresses to the IPv4 address", () => {
    expect(rateKey("::ffff:203.0.113.5")).toBe("203.0.113.5");
    expect(rateKey("::FFFF:203.0.113.5")).toBe("203.0.113.5");
    expect(rateKey("::ffff:cb00:7105")).toBe("203.0.113.5");
    expect(rateKey("0:0:0:0:0:ffff:203.0.113.5")).toBe("203.0.113.5");
    // An IPv4 tail without the ffff marker is a plain IPv6 address.
    expect(rateKey("64:ff9b::203.0.113.5")).toBe("64:ff9b:0:0::/64");
  });

  it("returns junk as one capped bucket instead of throwing", () => {
    for (const bad of ["", "not-an-ip", "1:2:3", "1::2::3", "2001:db8::g", "256.1.1.1", "1.2.3", "::ffff:1.2.3.999"]) {
      expect(() => rateKey(bad), bad).not.toThrow();
      expect(rateKey(bad).length, bad).toBeLessThanOrEqual(64);
    }
    expect(rateKey("x".repeat(200)).length).toBe(64);
    expect(rateKey("1::2::3")).toBe("1::2::3");
  });
});

describe("EdgeLimiter (audit M5)", () => {
  it("allows `limit` events per window per key, then resets", () => {
    const l = new EdgeLimiter(10, 10_000);
    const t0 = 1_000_000;
    for (let i = 0; i < 10; i++) expect(l.take("a", t0 + i)).toBe(true);
    expect(l.take("a", t0 + 100)).toBe(false);
    expect(l.take("b", t0 + 100)).toBe(true);
    expect(l.take("a", t0 + 9_999)).toBe(false);
    expect(l.take("a", t0 + 10_000)).toBe(true);
  });

  it("bounds its memory", () => {
    const l = new EdgeLimiter(1, 10_000, 100);
    for (let i = 0; i < 1000; i++) expect(l.take(`k${i}`, 5)).toBe(true);
    // Still works after the table was cleared.
    expect(l.take("k999", 5)).toBe(false);
  });
});
