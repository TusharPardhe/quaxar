// Name rules from docs/design/2026-12-03-public-urls.md ("Names").

import { ADJECTIVES, NOUNS } from "./words";

export const NAME_RE = /^[a-z0-9]([a-z0-9-]{1,30}[a-z0-9])$/;

export const RESERVED_NAMES: ReadonlySet<string> = new Set(
  (
    "www tunnel api app admin dashboard docs status mail smtp imap ftp ns ns1 ns2 " +
    "cdn static assets blog support help login auth account accounts wallet " +
    "billing security abuse root test localhost validator validators node nodes " +
    "rpc ws wss"
  ).split(" "),
);

export const RESERVED_SUBSTRINGS: readonly string[] = [
  "quaxar",
  "ripple",
  "xrpl",
  "xrp-ledger",
  "official",
];

export type NameCheck = "ok" | "name_invalid" | "name_reserved";

/** Checks format first, then the reserved list. */
export function checkName(name: string): NameCheck {
  if (!NAME_RE.test(name) || name.includes("--")) return "name_invalid";
  if (RESERVED_NAMES.has(name)) return "name_reserved";
  for (const s of RESERVED_SUBSTRINGS) {
    if (name.includes(s)) return "name_reserved";
  }
  return "ok";
}

/** Parses the comma-separated BLOCKED_NAMES var. */
export function parseBlocked(raw: string | undefined): Set<string> {
  const out = new Set<string>();
  for (const part of (raw ?? "").split(",")) {
    const n = part.trim().toLowerCase();
    if (n) out.add(n);
  }
  return out;
}

function randomIndex(n: number): number {
  // Rejection sampling over a u32 so every index is equally likely.
  const limit = Math.floor(0x1_0000_0000 / n) * n;
  const buf = new Uint32Array(1);
  for (;;) {
    crypto.getRandomValues(buf);
    const v = buf[0]!;
    if (v < limit) return v % n;
  }
}

/** `<adjective>-<noun>-<10..99>`. Uses crypto.getRandomValues. */
export function randomName(): string {
  const adj = ADJECTIVES[randomIndex(ADJECTIVES.length)]!;
  const noun = NOUNS[randomIndex(NOUNS.length)]!;
  const num = 10 + randomIndex(90);
  return `${adj}-${noun}-${num}`;
}
