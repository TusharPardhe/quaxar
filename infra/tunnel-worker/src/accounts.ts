// Accounts Durable Object: one instance (getByName("accounts")). Owns users,
// sessions (SHA-256 of the id only), API tokens (SHA-256 only), linked node
// keys, link codes, usage counters and upgrade requests. Every method is
// synchronous SQL between awaits, so each call is atomic.
//
// Callers (the Worker and the Tunnel DOs) are trusted code; every value that
// came from a client has already been validated by the caller, and the
// methods below still bound lengths before storing anything.

import { DurableObject } from "cloudflare:workers";
import { LINKED_KEYS_PER_ACCOUNT, MAX_CUSTOM_NAMES_OVERRIDE, isTier, limitsFor, utcDay, type Tier } from "./tiers";

export const ACCOUNTS_INSTANCE = "accounts";

const HOUR_MS = 60 * 60 * 1000;
const DAY_MS = 24 * HOUR_MS;
export const SESSION_TTL_MS = 30 * DAY_MS;
export const LINK_TTL_MS = 10 * 60 * 1000;
export const LINK_POLL_INTERVAL_S = 5;
/** Link starts per rate key (IPv4 address or IPv6 /64) per hour. */
export const LINK_STARTS_PER_IP = 10;
/** Wrong user codes per session per hour. */
export const WRONG_CODES_PER_SESSION = 5;
/** Wrong user codes per account per hour (sessions are cheap to create). */
export const WRONG_CODES_PER_ACCOUNT = 10;
/** Sessions kept per account (oldest dropped). */
const MAX_SESSIONS = 20;
export const MAX_PENDING_LINKS = 10_000;
/** Pending link codes per rate key: at most 1% of MAX_PENDING_LINKS. */
export const PENDING_LINKS_PER_IP = MAX_PENDING_LINKS / 100;
const USAGE_DAYS = 31;
export const REASON_MAX = 1000;

export const USER_CODE_ALPHABET = "BCDFGHJKLMNPQRSTVWXZ";
export const USER_CODE_RE = /^[BCDFGHJKLMNPQRSTVWXZ]{4}-[BCDFGHJKLMNPQRSTVWXZ]{4}$/;

export interface Profile {
  sub: string;
  email: string;
  emailVerified: boolean;
  name: string;
  picture: string | null;
}

export interface SessionUser {
  sub: string;
  email: string;
  emailVerified: boolean;
  name: string;
  picture: string | null;
  /** Hosted API tier (api.<base> only). */
  tier: Tier;
  suspended: boolean;
  createdAt: number;
  /** Admin override of the custom-name limit, or null for the default. */
  customNamesLimit: number | null;
}

export type LinkStatus = "pending" | "linked" | "denied" | "expired";

export type LinkStartResult =
  | { ok: true; userCode: string; expiresAt: number }
  | { ok: false; code: "rate_limited" | "replayed"; message: string };

export type LinkLookup =
  | {
      ok: true;
      pubkey: string;
      userCode: string;
      expiresAt: number;
      status: LinkStatus;
      /** Rate key (IPv4 or IPv6 /64) that started the link, "" if unknown. */
      fromIp: string;
      /** Cloudflare country of the start request, or null. */
      country: string | null;
      createdAt: number;
    }
  | { ok: false; code: "not_found" | "rate_limited" | "key_limit" | "used"; message: string };

export type TokenCheck =
  | {
      ok: true;
      id: string;
      sub: string;
      tier: Tier;
      day: string;
      /** Requests today by every token of the account (flushed counts). */
      accountUsedToday: number;
    }
  | { ok: false };

export interface TokenRow {
  id: string;
  name: string;
  prefix: string;
  createdAt: number;
  revokedAt: number | null;
  lastUsed: number | null;
}

export interface UsageRow {
  tokenId: string;
  tokenName: string;
  day: string;
  count: number;
}

export interface UpgradeRow {
  id: number;
  sub: string;
  email: string;
  name: string;
  tier: Tier;
  currentTier: Tier;
  reason: string;
  status: "pending" | "approved" | "denied";
  createdAt: number;
  decidedAt: number | null;
}

export interface AdminUserRow {
  sub: string;
  email: string;
  name: string;
  tier: Tier;
  suspended: boolean;
  createdAt: number;
  keys: number;
  customNamesLimit: number | null;
}

type UserDb = {
  sub: string;
  email: string;
  email_verified: number;
  name: string;
  picture: string | null;
  tier: string;
  suspended: number;
  created_at: number;
  custom_names_limit: number | null;
};

function cap(s: string, n: number): string {
  return s.length > n ? s.slice(0, n) : s;
}

/** `a***@gmail.com`. */
export function maskEmail(email: string): string {
  const at = email.lastIndexOf("@");
  if (at <= 0) return "***";
  return `${email[0]}***${email.slice(at)}`;
}

function randomUserCode(): string {
  const buf = new Uint8Array(8);
  let out = "";
  while (out.length < 8) {
    crypto.getRandomValues(buf);
    for (const b of buf) {
      // 20 letters: 240 = 12 * 20, reject the rest so every letter is equally likely.
      if (b < 240 && out.length < 8) out += USER_CODE_ALPHABET[b % 20];
    }
  }
  return `${out.slice(0, 4)}-${out.slice(4)}`;
}

function toUser(r: UserDb): SessionUser {
  return {
    sub: r.sub,
    email: r.email,
    emailVerified: r.email_verified === 1,
    name: r.name,
    picture: r.picture,
    tier: isTier(r.tier) ? r.tier : "free",
    suspended: r.suspended === 1,
    createdAt: r.created_at,
    customNamesLimit: r.custom_names_limit ?? null,
  };
}

export class Accounts extends DurableObject<Env> {
  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    ctx.blockConcurrencyWhile(async () => {
      this.ctx.storage.sql.exec(`
        CREATE TABLE IF NOT EXISTS users (
          sub TEXT PRIMARY KEY,
          email TEXT NOT NULL,
          email_verified INTEGER NOT NULL,
          name TEXT NOT NULL,
          picture TEXT,
          tier TEXT NOT NULL DEFAULT 'free',
          suspended INTEGER NOT NULL DEFAULT 0,
          created_at INTEGER NOT NULL,
          last_login INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sessions (
          id_hash TEXT PRIMARY KEY,
          sub TEXT NOT NULL,
          created_at INTEGER NOT NULL,
          expires_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS sessions_sub ON sessions(sub);
        CREATE TABLE IF NOT EXISTS linked_keys (
          pubkey TEXT PRIMARY KEY,
          sub TEXT NOT NULL,
          linked_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS linked_keys_sub ON linked_keys(sub);
        CREATE TABLE IF NOT EXISTS link_codes (
          code_hash TEXT PRIMARY KEY,
          user_code TEXT NOT NULL UNIQUE,
          pubkey TEXT NOT NULL,
          status TEXT NOT NULL,
          email_masked TEXT,
          created_at INTEGER NOT NULL,
          expires_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS used_sigs (
          sig_hash TEXT PRIMARY KEY,
          expires_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS events (
          kind TEXT NOT NULL,
          k TEXT NOT NULL,
          at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS events_kind_k ON events(kind, k, at);
        CREATE TABLE IF NOT EXISTS tokens (
          id TEXT PRIMARY KEY,
          sub TEXT NOT NULL,
          name TEXT NOT NULL,
          hash TEXT NOT NULL UNIQUE,
          prefix TEXT NOT NULL,
          created_at INTEGER NOT NULL,
          revoked_at INTEGER,
          last_used INTEGER
        );
        CREATE INDEX IF NOT EXISTS tokens_sub ON tokens(sub);
        CREATE TABLE IF NOT EXISTS usage (
          token_id TEXT NOT NULL,
          day TEXT NOT NULL,
          count INTEGER NOT NULL,
          PRIMARY KEY (token_id, day)
        );
        CREATE TABLE IF NOT EXISTS upgrades (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          sub TEXT NOT NULL,
          tier TEXT NOT NULL,
          reason TEXT NOT NULL,
          status TEXT NOT NULL,
          created_at INTEGER NOT NULL,
          decided_at INTEGER,
          decided_by TEXT
        );
        CREATE INDEX IF NOT EXISTS upgrades_sub ON upgrades(sub);
      `);
      // Audit fix L3: where a link request came from, shown on approval.
      const cols = new Set(
        this.ctx.storage.sql
          .exec<{ name: string }>("SELECT name FROM pragma_table_info('link_codes')")
          .toArray()
          .map((r) => r.name),
      );
      if (!cols.has("ip_key")) {
        this.ctx.storage.sql.exec("ALTER TABLE link_codes ADD COLUMN ip_key TEXT NOT NULL DEFAULT ''");
      }
      if (!cols.has("country")) this.ctx.storage.sql.exec("ALTER TABLE link_codes ADD COLUMN country TEXT");
      this.ctx.storage.sql.exec("CREATE INDEX IF NOT EXISTS link_codes_ip ON link_codes(ip_key)");
      // Free self-hosting model: an admin can raise one account's custom-name
      // limit (NULL = the default CUSTOM_NAMES_PER_ACCOUNT).
      const userCols = new Set(
        this.ctx.storage.sql
          .exec<{ name: string }>("SELECT name FROM pragma_table_info('users')")
          .toArray()
          .map((r) => r.name),
      );
      if (!userCols.has("custom_names_limit")) {
        this.ctx.storage.sql.exec("ALTER TABLE users ADD COLUMN custom_names_limit INTEGER");
      }
    });
  }

  private get sql(): SqlStorage {
    return this.ctx.storage.sql;
  }

  private count(query: string, ...args: SqlStorageValue[]): number {
    return this.sql.exec<{ n: number }>(query, ...args).one().n;
  }

  private userRow(sub: string): UserDb | null {
    return this.sql.exec<UserDb>("SELECT * FROM users WHERE sub = ?", sub).toArray()[0] ?? null;
  }

  private async ensureAlarm(): Promise<void> {
    if ((await this.ctx.storage.getAlarm()) === null) {
      await this.ctx.storage.setAlarm(Date.now() + DAY_MS);
    }
  }

  // ------------------------------------------------------------ sessions

  /** Upserts the Google profile and stores a new session (hash only). */
  async login(p: Profile, sessionHash: string): Promise<void> {
    const now = Date.now();
    const email = cap(p.email, 320);
    const name = cap(p.name, 200);
    const picture = p.picture === null ? null : cap(p.picture, 2048);
    this.sql.exec(
      `INSERT INTO users (sub, email, email_verified, name, picture, created_at, last_login)
       VALUES (?, ?, ?, ?, ?, ?, ?)
       ON CONFLICT(sub) DO UPDATE SET email = excluded.email,
         email_verified = excluded.email_verified, name = excluded.name,
         picture = excluded.picture, last_login = excluded.last_login`,
      cap(p.sub, 255),
      email,
      p.emailVerified ? 1 : 0,
      name,
      picture,
      now,
      now,
    );
    this.sql.exec(
      "INSERT INTO sessions (id_hash, sub, created_at, expires_at) VALUES (?, ?, ?, ?)",
      sessionHash,
      p.sub,
      now,
      now + SESSION_TTL_MS,
    );
    this.sql.exec(
      `DELETE FROM sessions WHERE sub = ? AND id_hash NOT IN
         (SELECT id_hash FROM sessions WHERE sub = ? ORDER BY created_at DESC LIMIT ?)`,
      p.sub,
      p.sub,
      MAX_SESSIONS,
    );
    await this.ensureAlarm();
  }

  async getSession(sessionHash: string): Promise<SessionUser | null> {
    const row = this.sql
      .exec<UserDb>(
        `SELECT u.* FROM sessions s JOIN users u ON u.sub = s.sub
         WHERE s.id_hash = ? AND s.expires_at > ?`,
        sessionHash,
        Date.now(),
      )
      .toArray()[0];
    return row ? toUser(row) : null;
  }

  async logout(sessionHash: string): Promise<void> {
    this.sql.exec("DELETE FROM sessions WHERE id_hash = ?", sessionHash);
  }

  async user(sub: string): Promise<SessionUser | null> {
    const r = this.userRow(sub);
    return r ? toUser(r) : null;
  }

  // ------------------------------------------------------------- linking

  private recentEvents(kind: string, k: string, now: number): number {
    return this.count(
      "SELECT COUNT(*) AS n FROM events WHERE kind = ? AND k = ? AND at > ?",
      kind,
      k,
      now - HOUR_MS,
    );
  }

  /** Records a signature hash; false if it was already used in its window. */
  private useSignature(sigHash: string, now: number): boolean {
    this.sql.exec("DELETE FROM used_sigs WHERE expires_at <= ?", now);
    const seen = this.count("SELECT COUNT(*) AS n FROM used_sigs WHERE sig_hash = ?", sigHash);
    if (seen > 0) return false;
    // Timestamps are accepted within +-300 s, so 600 s covers every reuse.
    this.sql.exec("INSERT INTO used_sigs (sig_hash, expires_at) VALUES (?, ?)", sigHash, now + 600_000);
    return true;
  }

  /** `/v1/link/start` after the Worker checked the signature and timestamp. */
  async linkStart(req: {
    pubkey: string;
    /** `rateKey(ip)`: IPv4 address or IPv6 /64. */
    rateKey: string;
    country: string | null;
    codeHash: string;
    sigHash: string;
  }): Promise<LinkStartResult> {
    const now = Date.now();
    const rk = cap(req.rateKey, 64);
    this.sql.exec("DELETE FROM link_codes WHERE expires_at <= ?", now);
    if (this.recentEvents("start", rk, now) >= LINK_STARTS_PER_IP) {
      return { ok: false, code: "rate_limited", message: "too many link requests from this address" };
    }
    if (
      this.count("SELECT COUNT(*) AS n FROM link_codes") >= MAX_PENDING_LINKS ||
      this.count("SELECT COUNT(*) AS n FROM link_codes WHERE ip_key = ?", rk) >= PENDING_LINKS_PER_IP
    ) {
      return { ok: false, code: "rate_limited", message: "too many pending link requests" };
    }
    if (!this.useSignature(req.sigHash, now)) {
      return { ok: false, code: "replayed", message: "this signed request was already used" };
    }
    this.sql.exec("INSERT INTO events (kind, k, at) VALUES ('start', ?, ?)", rk, now);
    let userCode = randomUserCode();
    while (this.count("SELECT COUNT(*) AS n FROM link_codes WHERE user_code = ?", userCode) > 0) {
      userCode = randomUserCode();
    }
    const expiresAt = now + LINK_TTL_MS;
    this.sql.exec(
      `INSERT INTO link_codes (code_hash, user_code, pubkey, status, created_at, expires_at, ip_key, country)
       VALUES (?, ?, ?, 'pending', ?, ?, ?, ?)`,
      req.codeHash,
      userCode,
      req.pubkey,
      now,
      expiresAt,
      rk,
      req.country === null ? null : cap(req.country, 2),
    );
    await this.ensureAlarm();
    return { ok: true, userCode, expiresAt };
  }

  /** `/v1/link/poll`. Unknown or expired codes read as `expired`. */
  async linkPoll(codeHash: string): Promise<{ status: LinkStatus; email?: string }> {
    const row = this.sql
      .exec<{ status: string; email_masked: string | null; expires_at: number }>(
        "SELECT status, email_masked, expires_at FROM link_codes WHERE code_hash = ?",
        codeHash,
      )
      .toArray()[0];
    if (!row || row.expires_at <= Date.now()) return { status: "expired" };
    if (row.status === "linked") return { status: "linked", email: row.email_masked ?? "***" };
    if (row.status === "denied") return { status: "denied" };
    return { status: "pending" };
  }

  /**
   * Finds a pending link by user code for a signed-in user. Every miss counts
   * as a wrong code (5 per session and 10 per account per hour). Only called
   * from POSTs with CSRF (review, approve, deny): a GET of /link?code= never
   * looks a code up, so cross-site navigations cannot burn the attempts.
   */
  private findLink(sessionHash: string, sub: string, userCode: string, now: number): LinkLookup {
    if (
      this.recentEvents("wrong", sessionHash, now) >= WRONG_CODES_PER_SESSION ||
      this.recentEvents("wrong_sub", sub, now) >= WRONG_CODES_PER_ACCOUNT
    ) {
      return { ok: false, code: "rate_limited", message: "too many wrong codes, try again in an hour" };
    }
    const row = this.sql
      .exec<{
        pubkey: string;
        status: string;
        expires_at: number;
        user_code: string;
        ip_key: string;
        country: string | null;
        created_at: number;
      }>(
        `SELECT pubkey, status, expires_at, user_code, ip_key, country, created_at
         FROM link_codes WHERE user_code = ?`,
        userCode,
      )
      .toArray()[0];
    if (!row || row.expires_at <= now) {
      this.sql.exec("INSERT INTO events (kind, k, at) VALUES ('wrong', ?, ?)", sessionHash, now);
      this.sql.exec("INSERT INTO events (kind, k, at) VALUES ('wrong_sub', ?, ?)", sub, now);
      return { ok: false, code: "not_found", message: "this code is unknown or has expired" };
    }
    if (row.status !== "pending") {
      return { ok: false, code: "used", message: "this code was already used" };
    }
    return {
      ok: true,
      pubkey: row.pubkey,
      userCode: row.user_code,
      expiresAt: row.expires_at,
      status: "pending",
      fromIp: row.ip_key,
      country: row.country,
      createdAt: row.created_at,
    };
  }

  async linkPeek(sessionHash: string, sub: string, userCode: string): Promise<LinkLookup> {
    return this.findLink(sessionHash, sub, userCode, Date.now());
  }

  /**
   * Approves or denies a pending link code. Returns the key and the account
   * it was linked to before (null if none) so the caller can detach its
   * custom name.
   */
  async linkDecide(
    sessionHash: string,
    sub: string,
    userCode: string,
    approve: boolean,
  ): Promise<LinkLookup & { previous?: string | null }> {
    const now = Date.now();
    const user = this.userRow(sub);
    if (!user) return { ok: false, code: "not_found", message: "no account" };
    const found = this.findLink(sessionHash, sub, userCode, now);
    if (!found.ok) return found;
    if (!approve) {
      this.sql.exec("UPDATE link_codes SET status = 'denied' WHERE user_code = ?", userCode);
      return { ...found, status: "denied", previous: null };
    }
    const prev = this.sql
      .exec<{ sub: string }>("SELECT sub FROM linked_keys WHERE pubkey = ?", found.pubkey)
      .toArray()[0];
    if (prev?.sub !== sub) {
      const n = this.count("SELECT COUNT(*) AS n FROM linked_keys WHERE sub = ?", sub);
      const max = LINKED_KEYS_PER_ACCOUNT;
      if (n >= max) {
        return {
          ok: false,
          code: "key_limit",
          message: `an account can link at most ${max} nodes; linking is free, write to team@quaxar.xyz for more`,
        };
      }
    }
    this.sql.exec(
      "INSERT OR REPLACE INTO linked_keys (pubkey, sub, linked_at) VALUES (?, ?, ?)",
      found.pubkey,
      sub,
      now,
    );
    this.sql.exec(
      "UPDATE link_codes SET status = 'linked', email_masked = ? WHERE user_code = ?",
      maskEmail(user.email),
      userCode,
    );
    return { ...found, status: "linked", previous: prev ? prev.sub : null };
  }

  /** `/v1/link/remove` (signature already checked). */
  async unlinkSigned(pubkey: string, sigHash: string): Promise<{ ok: boolean; replayed?: boolean; sub: string | null }> {
    const now = Date.now();
    if (!this.useSignature(sigHash, now)) return { ok: false, replayed: true, sub: null };
    const prev = this.sql
      .exec<{ sub: string }>("SELECT sub FROM linked_keys WHERE pubkey = ?", pubkey)
      .toArray()[0];
    this.sql.exec("DELETE FROM linked_keys WHERE pubkey = ?", pubkey);
    return { ok: true, sub: prev ? prev.sub : null };
  }

  /** Dashboard unlink: only keys of `sub`. */
  async unlinkForUser(sub: string, pubkey: string): Promise<boolean> {
    return this.sql.exec("DELETE FROM linked_keys WHERE pubkey = ? AND sub = ?", pubkey, sub).rowsWritten > 0;
  }

  async accountForKey(
    pubkey: string,
  ): Promise<{ sub: string; suspended: boolean; tier: Tier; customNamesLimit: number | null } | null> {
    const row = this.sql
      .exec<{ sub: string; suspended: number; tier: string; custom_names_limit: number | null }>(
        `SELECT u.sub, u.suspended, u.tier, u.custom_names_limit FROM linked_keys k JOIN users u ON u.sub = k.sub
         WHERE k.pubkey = ?`,
        pubkey,
      )
      .toArray()[0];
    return row
      ? {
          sub: row.sub,
          suspended: row.suspended === 1,
          tier: isTier(row.tier) ? row.tier : "free",
          customNamesLimit: row.custom_names_limit ?? null,
        }
      : null;
  }

  async linkedKeys(sub: string): Promise<{ pubkey: string; linkedAt: number }[]> {
    return this.sql
      .exec<{ pubkey: string; linked_at: number }>(
        "SELECT pubkey, linked_at FROM linked_keys WHERE sub = ? ORDER BY linked_at",
        sub,
      )
      .toArray()
      .map((r) => ({ pubkey: r.pubkey, linkedAt: r.linked_at }));
  }

  // -------------------------------------------------------------- tokens

  async createToken(
    sub: string,
    name: string,
    hash: string,
    prefix: string,
  ): Promise<{ ok: true; id: string } | { ok: false; message: string }> {
    const user = this.userRow(sub);
    if (!user) return { ok: false, message: "no account" };
    const max = limitsFor(user.tier).maxTokens;
    const active = this.count(
      "SELECT COUNT(*) AS n FROM tokens WHERE sub = ? AND revoked_at IS NULL",
      sub,
    );
    if (active >= max) return { ok: false, message: `at most ${max} active API keys on your plan` };
    const id = crypto.randomUUID();
    this.sql.exec(
      "INSERT INTO tokens (id, sub, name, hash, prefix, created_at) VALUES (?, ?, ?, ?, ?, ?)",
      id,
      sub,
      cap(name, 64),
      hash,
      cap(prefix, 16),
      Date.now(),
    );
    return { ok: true, id };
  }

  async listTokens(sub: string): Promise<TokenRow[]> {
    return this.sql
      .exec<{
        id: string;
        name: string;
        prefix: string;
        created_at: number;
        revoked_at: number | null;
        last_used: number | null;
      }>(
        `SELECT id, name, prefix, created_at, revoked_at, last_used FROM tokens
         WHERE sub = ? ORDER BY created_at DESC`,
        sub,
      )
      .toArray()
      .map((r) => ({
        id: r.id,
        name: r.name,
        prefix: r.prefix,
        createdAt: r.created_at,
        revokedAt: r.revoked_at,
        lastUsed: r.last_used,
      }));
  }

  async revokeToken(sub: string, id: string): Promise<boolean> {
    return (
      this.sql.exec(
        "UPDATE tokens SET revoked_at = ? WHERE id = ? AND sub = ? AND revoked_at IS NULL",
        Date.now(),
        id,
        sub,
      ).rowsWritten > 0
    );
  }

  /**
   * Token lookup for the Tunnel DO cache. The daily quota is per account, so
   * this returns the account's total for today over all its tokens.
   */
  async checkToken(hash: string): Promise<TokenCheck> {
    const row = this.sql
      .exec<{ id: string; sub: string; tier: string; suspended: number }>(
        `SELECT t.id, t.sub, u.tier, u.suspended FROM tokens t JOIN users u ON u.sub = t.sub
         WHERE t.hash = ? AND t.revoked_at IS NULL`,
        hash,
      )
      .toArray()[0];
    if (!row || row.suspended === 1) return { ok: false };
    const day = utcDay(Date.now());
    const used = this.count(
      `SELECT COALESCE(SUM(u.count), 0) AS n FROM usage u JOIN tokens t ON t.id = u.token_id
       WHERE t.sub = ? AND u.day = ?`,
      row.sub,
      day,
    );
    return {
      ok: true,
      id: row.id,
      sub: row.sub,
      tier: isTier(row.tier) ? row.tier : "free",
      day,
      accountUsedToday: used,
    };
  }

  /** Aggregated counts flushed by Tunnel DOs (at most once a minute each). */
  async addUsage(rows: { id: string; day: string; n: number }[]): Promise<void> {
    const now = Date.now();
    for (const r of rows.slice(0, 10_000)) {
      if (!Number.isInteger(r.n) || r.n <= 0 || !/^\d{4}-\d{2}-\d{2}$/.test(r.day)) continue;
      this.sql.exec(
        `INSERT INTO usage (token_id, day, count) SELECT id, ?, ? FROM tokens WHERE id = ?
         ON CONFLICT(token_id, day) DO UPDATE SET count = count + excluded.count`,
        r.day,
        r.n,
        r.id,
      );
      this.sql.exec("UPDATE tokens SET last_used = ? WHERE id = ?", now, r.id);
    }
    await this.ensureAlarm();
  }

  async usage(sub: string): Promise<UsageRow[]> {
    const since = utcDay(Date.now() - 29 * DAY_MS);
    return this.sql
      .exec<{ token_id: string; name: string; day: string; count: number }>(
        `SELECT u.token_id, t.name, u.day, u.count FROM usage u JOIN tokens t ON t.id = u.token_id
         WHERE t.sub = ? AND u.day >= ? ORDER BY u.day DESC, t.name`,
        sub,
        since,
      )
      .toArray()
      .map((r) => ({ tokenId: r.token_id, tokenName: r.name, day: r.day, count: r.count }));
  }

  // ------------------------------------------------------------ upgrades

  async requestUpgrade(
    sub: string,
    tier: Tier,
    reason: string,
  ): Promise<{ ok: true } | { ok: false; message: string }> {
    const user = this.userRow(sub);
    if (!user) return { ok: false, message: "no account" };
    if (tier === "free") return { ok: false, message: "pick a paid tier" };
    if (reason.length > REASON_MAX) return { ok: false, message: `reason is over ${REASON_MAX} characters` };
    const pending = this.count(
      "SELECT COUNT(*) AS n FROM upgrades WHERE sub = ? AND status = 'pending'",
      sub,
    );
    if (pending > 0) return { ok: false, message: "you already have a pending request" };
    this.sql.exec(
      "INSERT INTO upgrades (sub, tier, reason, status, created_at) VALUES (?, ?, ?, 'pending', ?)",
      sub,
      tier,
      reason,
      Date.now(),
    );
    return { ok: true };
  }

  private upgradeRows(where: string, ...args: SqlStorageValue[]): UpgradeRow[] {
    return this.sql
      .exec<{
        id: number;
        sub: string;
        email: string;
        name: string;
        tier: string;
        current: string;
        reason: string;
        status: string;
        created_at: number;
        decided_at: number | null;
      }>(
        `SELECT g.id, g.sub, u.email, u.name, g.tier, u.tier AS current, g.reason, g.status,
                g.created_at, g.decided_at
         FROM upgrades g JOIN users u ON u.sub = g.sub ${where}`,
        ...args,
      )
      .toArray()
      .map((r) => ({
        id: r.id,
        sub: r.sub,
        email: r.email,
        name: r.name,
        tier: isTier(r.tier) ? r.tier : "free",
        currentTier: isTier(r.current) ? r.current : "free",
        reason: r.reason,
        status: r.status === "approved" || r.status === "denied" ? r.status : "pending",
        createdAt: r.created_at,
        decidedAt: r.decided_at,
      }));
  }

  async myUpgrades(sub: string): Promise<UpgradeRow[]> {
    return this.upgradeRows("WHERE g.sub = ? ORDER BY g.created_at DESC LIMIT 10", sub);
  }

  async listUpgrades(): Promise<{ pending: UpgradeRow[]; recent: UpgradeRow[] }> {
    return {
      pending: this.upgradeRows("WHERE g.status = 'pending' ORDER BY g.created_at LIMIT 200"),
      recent: this.upgradeRows("WHERE g.status != 'pending' ORDER BY g.decided_at DESC LIMIT 20"),
    };
  }

  async decideUpgrade(id: number, approve: boolean, adminSub: string): Promise<boolean> {
    const row = this.sql
      .exec<{ sub: string; tier: string }>(
        "SELECT sub, tier FROM upgrades WHERE id = ? AND status = 'pending'",
        id,
      )
      .toArray()[0];
    if (!row) return false;
    this.sql.exec(
      "UPDATE upgrades SET status = ?, decided_at = ?, decided_by = ? WHERE id = ?",
      approve ? "approved" : "denied",
      Date.now(),
      adminSub,
      id,
    );
    if (approve && isTier(row.tier)) {
      this.sql.exec("UPDATE users SET tier = ? WHERE sub = ?", row.tier, row.sub);
    }
    return true;
  }

  async listUsers(): Promise<AdminUserRow[]> {
    return this.sql
      .exec<{
        sub: string;
        email: string;
        name: string;
        tier: string;
        suspended: number;
        created_at: number;
        keys: number;
        custom_names_limit: number | null;
      }>(
        `SELECT u.sub, u.email, u.name, u.tier, u.suspended, u.created_at, u.custom_names_limit,
                (SELECT COUNT(*) FROM linked_keys k WHERE k.sub = u.sub) AS keys
         FROM users u ORDER BY u.created_at DESC LIMIT 500`,
      )
      .toArray()
      .map((r) => ({
        sub: r.sub,
        email: r.email,
        name: r.name,
        tier: isTier(r.tier) ? r.tier : "free",
        suspended: r.suspended === 1,
        createdAt: r.created_at,
        keys: r.keys,
        customNamesLimit: r.custom_names_limit ?? null,
      }));
  }

  /**
   * Admin: sets one account's custom-name limit (null = back to the
   * default). Returns false for an unknown account or an out-of-range value.
   */
  async setCustomNamesLimit(sub: string, limit: number | null): Promise<boolean> {
    if (limit !== null && (!Number.isInteger(limit) || limit < 0 || limit > MAX_CUSTOM_NAMES_OVERRIDE)) return false;
    return this.sql.exec("UPDATE users SET custom_names_limit = ? WHERE sub = ?", limit, sub).rowsWritten > 0;
  }

  async setSuspended(sub: string, suspended: boolean): Promise<boolean> {
    return (
      this.sql.exec("UPDATE users SET suspended = ? WHERE sub = ?", suspended ? 1 : 0, sub)
        .rowsWritten > 0
    );
  }

  // ------------------------------------------------------------ deletion

  /** Deletes the account and everything tied to it. Returns its former keys. */
  async deleteUser(sub: string): Promise<string[]> {
    const keys = this.sql
      .exec<{ pubkey: string }>("SELECT pubkey FROM linked_keys WHERE sub = ?", sub)
      .toArray()
      .map((r) => r.pubkey);
    this.sql.exec(
      "DELETE FROM usage WHERE token_id IN (SELECT id FROM tokens WHERE sub = ?)",
      sub,
    );
    this.sql.exec("DELETE FROM tokens WHERE sub = ?", sub);
    this.sql.exec("DELETE FROM sessions WHERE sub = ?", sub);
    this.sql.exec("DELETE FROM linked_keys WHERE sub = ?", sub);
    this.sql.exec("DELETE FROM upgrades WHERE sub = ?", sub);
    this.sql.exec("DELETE FROM events WHERE kind = 'wrong_sub' AND k = ?", sub);
    this.sql.exec("DELETE FROM users WHERE sub = ?", sub);
    return keys;
  }

  /** Daily cleanup. */
  override async alarm(): Promise<void> {
    const now = Date.now();
    this.sql.exec("DELETE FROM sessions WHERE expires_at <= ?", now);
    this.sql.exec("DELETE FROM link_codes WHERE expires_at <= ?", now);
    this.sql.exec("DELETE FROM used_sigs WHERE expires_at <= ?", now);
    this.sql.exec("DELETE FROM events WHERE at <= ?", now - HOUR_MS);
    this.sql.exec("DELETE FROM usage WHERE day < ?", utcDay(now - USAGE_DAYS * DAY_MS));
    await this.ctx.storage.setAlarm(now + DAY_MS);
  }
}
