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
  // Phishing look-alikes (audit L6), e.g. `quaxar-dashboard-login`.
  "dashboard",
  "login",
  "signin",
  "sign-in",
  "google",
  "wallet",
  "support",
  "admin",
  "verify",
  "secure",
];

/** Names (or hyphen-separated parts of names) this close to "quaxar" are reserved. */
export const LOOKALIKE_TARGET = "quaxar";
export const LOOKALIKE_DISTANCE = 2;

/**
 * Damerau-Levenshtein distance (optimal string alignment: insertions,
 * deletions, substitutions and adjacent transpositions, each 1).
 */
export function damerauLevenshtein(a: string, b: string): number {
  const d: number[][] = [];
  for (let i = 0; i <= a.length; i++) d.push(new Array<number>(b.length + 1).fill(0));
  for (let i = 0; i <= a.length; i++) d[i]![0] = i;
  for (let j = 0; j <= b.length; j++) d[0]![j] = j;
  for (let i = 1; i <= a.length; i++) {
    for (let j = 1; j <= b.length; j++) {
      const cost = a[i - 1] === b[j - 1] ? 0 : 1;
      let v = Math.min(d[i - 1]![j]! + 1, d[i]![j - 1]! + 1, d[i - 1]![j - 1]! + cost);
      if (i > 1 && j > 1 && a[i - 1] === b[j - 2] && a[i - 2] === b[j - 1]) {
        v = Math.min(v, d[i - 2]![j - 2]! + 1);
      }
      d[i]![j] = v;
    }
  }
  return d[a.length]![b.length]!;
}

/**
 * True if the name, any hyphen-separated part of it, or the name without
 * hyphens is within LOOKALIKE_DISTANCE of "quaxar" (`quasar`, `quaxr`,
 * `qu-axar`, `my-quaxxar`).
 */
export function looksLikeQuaxar(name: string): boolean {
  const close = (s: string) =>
    Math.abs(s.length - LOOKALIKE_TARGET.length) <= LOOKALIKE_DISTANCE &&
    damerauLevenshtein(s, LOOKALIKE_TARGET) <= LOOKALIKE_DISTANCE;
  return close(name) || close(name.replaceAll("-", "")) || name.split("-").some(close);
}

export type NameCheck = "ok" | "name_invalid" | "name_reserved";

/** Checks format first, then the reserved list. */
export function checkName(name: string): NameCheck {
  if (!NAME_RE.test(name) || name.includes("--")) return "name_invalid";
  if (RESERVED_NAMES.has(name)) return "name_reserved";
  for (const s of RESERVED_SUBSTRINGS) {
    if (name.includes(s)) return "name_reserved";
  }
  if (looksLikeQuaxar(name)) return "name_reserved";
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

/**
 * Reserved name of the hosted API (api.<base>). Only node keys listed in the
 * OPERATOR_KEYS var may claim it; for everyone else it stays name_reserved.
 */
export const API_NAME = "api";

/** Parses the comma-separated OPERATOR_KEYS var (base64url public keys). */
export function parseOperatorKeys(raw: string | undefined): Set<string> {
  const out = new Set<string>();
  for (const part of (raw ?? "").split(",")) {
    const k = part.trim();
    if (k) out.add(k);
  }
  return out;
}

/** True if `key` is an operator key (may serve the hosted API). */
export function isOperatorKey(raw: string | undefined, key: string | null): boolean {
  return key !== null && parseOperatorKeys(raw).has(key);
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
