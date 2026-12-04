// Hosted API tiers ("Hosted API" in the public-URLs spec). They apply only
// to api.<base>, the quaxar-operated endpoint. Self-hosted nodes and their
// <name>.<base> URLs are free and have fair-use limits instead (tunnel.ts).
// Prices and the cost model behind them: README "Plans and costs".

export type Tier = "free" | "standard" | "pro" | "scale";

/** Paid and free tiers, cheapest first. Stored accounts keep their id. */
export const TIERS: readonly Tier[] = ["free", "standard", "pro", "scale"];

export interface TierLimits {
  label: string;
  /** Price per month in US dollars (0 = free). */
  priceUsd: number;
  /** Requests per second per API key on api.<base>. */
  rps: number;
  /** Requests per UTC day per account, over all its API keys (approximate, see README). */
  perDay: number;
  /** Active (not revoked) API keys per account. */
  maxTokens: number;
}

// Sized to measured node capacity (README "Capacity"): one 4-core node serves
// about 500 heavy read requests/s, and the hosted API name takes at most
// 100/s of it (NAME_RPS), so the per-key rates stay well below that.
export const TIER_LIMITS: Readonly<Record<Tier, TierLimits>> = {
  free: { label: "Free", priceUsd: 0, rps: 5, perDay: 10_000, maxTokens: 3 },
  standard: { label: "Standard", priceUsd: 19, rps: 20, perDay: 100_000, maxTokens: 10 },
  pro: { label: "Pro", priceUsd: 49, rps: 40, perDay: 400_000, maxTokens: 25 },
  scale: { label: "Scale", priceUsd: 149, rps: 80, perDay: 1_000_000, maxTokens: 50 },
};

/**
 * Self-hosting limits per account. The same for every account, whatever its
 * hosted API tier: custom names and linked nodes are free. An admin can raise
 * the custom-name limit of one account (users.custom_names_limit).
 */
export const CUSTOM_NAMES_PER_ACCOUNT = 3;
export const LINKED_KEYS_PER_ACCOUNT = 10;
/** Largest per-account custom-name limit an admin can set. */
export const MAX_CUSTOM_NAMES_OVERRIDE = 100;

/** Custom names an account may hold: its admin override, or the default. */
export function customNamesLimit(override: number | null | undefined): number {
  return typeof override === "number" && Number.isInteger(override) && override >= 0
    ? Math.min(override, MAX_CUSTOM_NAMES_OVERRIDE)
    : CUSTOM_NAMES_PER_ACCOUNT;
}

/** Month length used for "per month" figures (requests/day x 30). */
export const DAYS_PER_MONTH = 30;

export function perMonth(t: Tier): number {
  return TIER_LIMITS[t].perDay * DAYS_PER_MONTH;
}

export function isTier(v: unknown): v is Tier {
  return v === "free" || v === "standard" || v === "pro" || v === "scale";
}

/** Limits for a stored tier value; anything unknown gets the free limits. */
export function limitsFor(v: unknown): TierLimits {
  return TIER_LIMITS[isTier(v) ? v : "free"];
}

/** UTC day as YYYY-MM-DD. */
export function utcDay(ms: number): string {
  return new Date(ms).toISOString().slice(0, 10);
}

/** Seconds until the next 00:00 UTC (at least 1). */
export function secondsToUtcMidnight(ms: number): number {
  const d = new Date(ms);
  const next = Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), d.getUTCDate() + 1);
  return Math.max(1, Math.ceil((next - ms) / 1000));
}
