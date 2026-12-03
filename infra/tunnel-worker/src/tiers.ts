// API token tiers ("API tokens and tiers" in the public-URLs spec).

export type Tier = "free" | "standard" | "pro";

export const TIERS: readonly Tier[] = ["free", "standard", "pro"];

export interface TierLimits {
  /** Requests per second per token (enforced per name, in the Tunnel DO). */
  rps: number;
  /** Requests per UTC day per account, over all its tokens (approximate, see README). */
  perDay: number;
  /** Active (not revoked) API tokens per account. */
  maxTokens: number;
  label: string;
}

export const TIER_LIMITS: Readonly<Record<Tier, TierLimits>> = {
  free: { rps: 20, perDay: 50_000, maxTokens: 5, label: "Free" },
  standard: { rps: 50, perDay: 1_000_000, maxTokens: 20, label: "Standard" },
  pro: { rps: 200, perDay: 10_000_000, maxTokens: 20, label: "Pro" },
};

export function isTier(v: unknown): v is Tier {
  return v === "free" || v === "standard" || v === "pro";
}

/** Custom names an account can hold on the free plan. */
export const MAX_CUSTOM_NAMES = 3;
/** Linked node keys per account. */
export const MAX_LINKED_KEYS = 10;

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
