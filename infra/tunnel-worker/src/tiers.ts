// API token tiers ("API tokens and tiers" in the public-URLs spec).
// Prices and the cost model behind them: README "Plans and costs".

export type Tier = "free" | "standard" | "pro" | "scale";

/** Paid and free tiers, cheapest first. Stored accounts keep their id. */
export const TIERS: readonly Tier[] = ["free", "standard", "pro", "scale"];

export interface TierLimits {
  label: string;
  /** Price per month in US dollars (0 = free). */
  priceUsd: number;
  /** Requests per second per token (enforced per name, in the Tunnel DO). */
  rps: number;
  /** Requests per UTC day per account, over all its tokens (approximate, see README). */
  perDay: number;
  /** Active (not revoked) API tokens per account. */
  maxTokens: number;
  /** Custom names an account can hold. */
  maxCustomNames: number;
  /** Node keys linked to one account. */
  maxLinkedKeys: number;
}

export const TIER_LIMITS: Readonly<Record<Tier, TierLimits>> = {
  free: { label: "Free", priceUsd: 0, rps: 25, perDay: 60_000, maxTokens: 5, maxCustomNames: 3, maxLinkedKeys: 10 },
  standard: { label: "Standard", priceUsd: 29, rps: 70, perDay: 800_000, maxTokens: 20, maxCustomNames: 10, maxLinkedKeys: 25 },
  pro: { label: "Pro", priceUsd: 99, rps: 175, perDay: 4_000_000, maxTokens: 50, maxCustomNames: 25, maxLinkedKeys: 100 },
  scale: { label: "Scale", priceUsd: 299, rps: 350, perDay: 10_000_000, maxTokens: 100, maxCustomNames: 100, maxLinkedKeys: 250 },
};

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
