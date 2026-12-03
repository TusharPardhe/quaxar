// Rate-limit keys and the per-isolate edge limiter.
//
// Every per-address limit in the relay is keyed by `rateKey(ip)`, not by the
// full address: one IPv6 /64 is one subscriber (a host can pick any address
// in it), so per-IP limits keyed by the full IPv6 address are free to bypass.
// The full address still goes to the node as `client_ip`.

/** Parses an IPv4 dotted quad. Returns the four octets or null. */
function parseIpv4(s: string): number[] | null {
  const parts = s.split(".");
  if (parts.length !== 4) return null;
  const out: number[] = [];
  for (const p of parts) {
    if (!/^\d{1,3}$/.test(p)) return null;
    const n = Number(p);
    if (n > 255) return null;
    out.push(n);
  }
  return out;
}

/** Parses an IPv6 address (compressed forms and an IPv4 tail allowed) into 8 hextets. */
function parseIpv6(s: string): number[] | null {
  let addr = s;
  const zone = addr.indexOf("%");
  if (zone >= 0) addr = addr.slice(0, zone);
  if (addr.startsWith("[") && addr.endsWith("]")) addr = addr.slice(1, -1);
  if (addr.length === 0 || addr.length > 45) return null;

  // An IPv4 tail (`::ffff:192.0.2.1`) becomes two hextets.
  let tail: number[] = [];
  const lastColon = addr.lastIndexOf(":");
  if (addr.slice(lastColon + 1).includes(".")) {
    const v4 = parseIpv4(addr.slice(lastColon + 1));
    if (v4 === null) return null;
    tail = [(v4[0]! << 8) | v4[1]!, (v4[2]! << 8) | v4[3]!];
    addr = addr.slice(0, lastColon + 1);
    // "::ffff:" -> "::ffff:" + placeholder handling below; a trailing single
    // colon (not "::") must be removed so the split is clean.
    if (addr.endsWith(":") && !addr.endsWith("::")) addr = addr.slice(0, -1);
  }

  const parseGroups = (part: string): number[] | null => {
    if (part === "") return [];
    const out: number[] = [];
    for (const g of part.split(":")) {
      if (!/^[0-9a-f]{1,4}$/.test(g)) return null;
      out.push(parseInt(g, 16));
    }
    return out;
  };

  const dbl = addr.indexOf("::");
  let groups: number[];
  if (dbl >= 0) {
    if (addr.indexOf("::", dbl + 1) >= 0) return null;
    const head = parseGroups(addr.slice(0, dbl));
    const rest = parseGroups(addr.slice(dbl + 2));
    if (head === null || rest === null) return null;
    const missing = 8 - head.length - rest.length - tail.length;
    if (missing < 1) return null;
    groups = [...head, ...new Array<number>(missing).fill(0), ...rest, ...tail];
  } else {
    const all = parseGroups(addr);
    if (all === null) return null;
    groups = [...all, ...tail];
  }
  return groups.length === 8 ? groups : null;
}

/**
 * The key per-address limits use: an IPv4 address as is, an IPv6 address
 * as its /64 prefix (`2001:db8:1:2::/64`), and an IPv4-mapped IPv6
 * address (`::ffff:192.0.2.1`) as the IPv4 address. Anything unparseable is
 * returned lower-cased (capped), so it still forms one bucket.
 */
export function rateKey(ip: string): string {
  const s = ip.trim().toLowerCase();
  const v4 = parseIpv4(s);
  if (v4 !== null) return v4.join(".");
  if (s.includes(":")) {
    const g = parseIpv6(s);
    if (g !== null) {
      if (g[0] === 0 && g[1] === 0 && g[2] === 0 && g[3] === 0 && g[4] === 0 && g[5] === 0xffff) {
        return [g[6]! >> 8, g[6]! & 255, g[7]! >> 8, g[7]! & 255].join(".");
      }
      return `${g.slice(0, 4).map((h) => h.toString(16)).join(":")}::/64`;
    }
  }
  return s.slice(0, 64);
}

/**
 * Fixed-window counter per key, kept in the isolate's memory. It is a cheap
 * first gate in front of Durable Object calls, not an exact limit: every
 * isolate (and every Cloudflare location) counts on its own, and a restart
 * forgets the counts.
 */
export class EdgeLimiter {
  private readonly windows = new Map<string, { start: number; count: number }>();

  constructor(
    readonly limit: number,
    readonly windowMs: number,
    private readonly maxKeys = 10_000,
  ) {}

  /** Counts one event for `key`; false if the key is over its limit. */
  take(key: string, now = Date.now()): boolean {
    let w = this.windows.get(key);
    if (!w || now - w.start >= this.windowMs) {
      if (!w && this.windows.size >= this.maxKeys) {
        for (const [k, v] of this.windows) if (now - v.start >= this.windowMs) this.windows.delete(k);
        if (this.windows.size >= this.maxKeys) this.windows.clear();
      }
      w = { start: now, count: 0 };
      this.windows.set(key, w);
    }
    if (w.count >= this.limit) return false;
    w.count++;
    return true;
  }
}

/** /v1/connect and /v1/link/* per rate key: 10 per 10 s per isolate. */
export const EDGE_LIMIT = 10;
export const EDGE_WINDOW_MS = 10_000;
