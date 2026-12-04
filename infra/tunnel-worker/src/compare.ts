// "How this compares" on the plan page: published plan figures of two XRPL
// API providers next to ours, at comparable price points. Only request
// volume and rate are compared. Figures as published, checked December 2026.

import { DAYS_PER_MONTH, TIER_LIMITS, perMonth, type Tier } from "./tiers";

export const COMPARED_ON = "December 2026";

export interface Source {
  label: string;
  url: string;
}

export const SOURCES: readonly Source[] = [
  { label: "Quicknode pricing", url: "https://www.quicknode.com/pricing" },
  { label: "Quicknode API credits for XRP Ledger methods", url: "https://www.quicknode.com/api-credits/xrp" },
  { label: "Bithomp API plans (mainnet)", url: "https://docs.bithomp.com/" },
];

/** Every XRP Ledger method costs this many Quicknode API credits. */
export const QUICKNODE_CREDITS_PER_CALL = 40;

export interface OtherPlan {
  provider: "Quicknode" | "Bithomp";
  plan: string;
  /** Price as published (Bithomp prices are in euros). */
  price: string;
  /** Price in US dollars, when published in dollars (for the price difference). */
  priceUsd: number | null;
  /** Requests per month (Quicknode: credits / 40; Bithomp: per day x 30). */
  perMonth: number;
  /** Requests per second (Bithomp publishes per minute). */
  rps: number;
  /** How the monthly figure follows from the published one. */
  monthNote: string;
  /** How the rate follows from the published one ("" when published per second). */
  rpsNote: string;
}

function quicknode(plan: string, priceUsd: number, credits: number, rps: number, monthNote: string): OtherPlan {
  return {
    provider: "Quicknode",
    plan,
    price: priceUsd === 0 ? "$0" : `$${priceUsd}`,
    priceUsd,
    perMonth: credits / QUICKNODE_CREDITS_PER_CALL,
    rps,
    monthNote,
    rpsNote: "",
  };
}

function bithomp(plan: string, priceEur: number, perDay: number, perMinute: number): OtherPlan {
  return {
    provider: "Bithomp",
    plan,
    price: priceEur === 0 ? "€0" : `€${priceEur}`,
    priceUsd: null,
    perMonth: perDay * DAYS_PER_MONTH,
    rps: perMinute / 60,
    monthNote: `${perDay.toLocaleString("en-US")} per day × 30`,
    rpsNote: `${perMinute.toLocaleString("en-US")} per minute`,
  };
}

export const QN_TRIAL = quicknode("Free trial", 0, 10_000_000, 15, "10M credits ÷ 40, one month only");
export const QN_BUILD = quicknode("Build", 49, 80_000_000, 50, "80M credits ÷ 40");
export const QN_ACCELERATE = quicknode("Accelerate", 249, 450_000_000, 125, "450M credits ÷ 40");
export const QN_SCALE = quicknode("Scale", 499, 950_000_000, 250, "950M credits ÷ 40");
export const BH_FREE: OtherPlan = { ...bithomp("Free", 0, 500, 5), plan: "Free (non-commercial)" };
export const BH_BASIC = bithomp("Basic", 30, 30_000, 100);
export const BH_STANDARD = bithomp("Standard", 100, 120_000, 400);
export const BH_PREMIUM = bithomp("Premium", 250, 300_000, 1000);
export const BH_ENTERPRISE = bithomp("Enterprise", 500, 600_000, 2000);

export interface PricePoint {
  tier: Tier;
  quicknode: OtherPlan;
  bithomp: OtherPlan[];
}

export const PRICE_POINTS: readonly PricePoint[] = [
  { tier: "free", quicknode: QN_TRIAL, bithomp: [BH_FREE] },
  { tier: "standard", quicknode: QN_BUILD, bithomp: [BH_BASIC] },
  { tier: "pro", quicknode: QN_ACCELERATE, bithomp: [BH_STANDARD] },
  { tier: "scale", quicknode: QN_SCALE, bithomp: [BH_PREMIUM, BH_ENTERPRISE] },
];

/** "12×", "10.7×": one decimal, dropped when it is zero. */
export function times(ours: number, theirs: number): string {
  const r = Math.round((ours / theirs) * 10) / 10;
  return `${Number.isInteger(r) ? r.toFixed(0) : r.toFixed(1)}×`;
}

/** "+40%": how much more, rounded to a whole percent. */
export function percentMore(ours: number, theirs: number): string {
  const p = Math.round((ours / theirs - 1) * 100);
  return `${p >= 0 ? "+" : ""}${p}%`;
}

/** "41% cheaper": how much less the price is, rounded to a whole percent. */
export function percentCheaper(ours: number, theirs: number): string {
  return `${Math.round((1 - ours / theirs) * 100)}% cheaper`;
}

/** Differences of our tier against each plan of a price point, as short phrases. */
export function differences(p: PricePoint): { against: OtherPlan; phrases: string[] }[] {
  const l = TIER_LIMITS[p.tier];
  const month = perMonth(p.tier);
  const out: { against: OtherPlan; phrases: string[] }[] = [];
  const qn = p.quicknode;
  // A requests/s phrase only where ours is higher; the table shows both rates.
  const rpsPhrase = (theirs: number, phrase: string): string[] => (l.rps > theirs ? [phrase] : []);
  const qnPhrases =
    qn.priceUsd === 0
      ? [`${times(month, qn.perMonth)} the calls of the trial month, every month`, ...rpsPhrase(qn.rps, `${percentMore(l.rps, qn.rps)} requests/s`)]
      : [
          `${times(month, qn.perMonth)} the calls`,
          ...rpsPhrase(qn.rps, `${percentMore(l.rps, qn.rps)} requests/s`),
          percentCheaper(l.priceUsd, qn.priceUsd ?? 0),
        ];
  out.push({ against: qn, phrases: qnPhrases });
  for (const b of p.bithomp) {
    out.push({
      against: b,
      phrases: [`${times(month, b.perMonth)} the requests per day`, ...rpsPhrase(b.rps, `${times(l.rps, b.rps)} the requests/s`)],
    });
  }
  return out;
}

/** Requests per second for display: whole numbers as is, small rates with two significant digits. */
export function formatRps(rps: number): string {
  if (Number.isInteger(rps)) return rps.toLocaleString("en-US");
  return rps >= 1 ? rps.toFixed(1) : rps.toFixed(2);
}
