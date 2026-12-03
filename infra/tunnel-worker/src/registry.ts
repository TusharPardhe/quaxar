// Registry Durable Object: one instance (getByName("registry")) that owns
// every name. All methods are synchronous SQL between awaits, so each call
// is atomic with respect to other calls.

import { DurableObject } from "cloudflare:workers";
import { checkName, parseBlocked, randomName } from "./names";
import { MAX_CUSTOM_NAMES } from "./tiers";

export const REGISTRY_INSTANCE = "registry";

const DAY_MS = 24 * 60 * 60 * 1000;
/** A name whose owner has not been seen for this long is free again. */
export const NAME_EXPIRY_MS = 30 * DAY_MS;
/** New keys per source IP per 24 h. */
export const NEW_KEYS_PER_IP = 5;
/** A random name handed out before the hello is held this long. */
export const PENDING_TTL_MS = 60_000;
/** Unverified random-name holds per source IP / in total. */
export const PENDING_PER_IP = 20;
export const PENDING_MAX = 10_000;
const RANDOM_ATTEMPTS = 64;

export type ErrorCode =
  | "name_taken"
  | "name_invalid"
  | "name_reserved"
  | "bad_signature"
  | "rate_limited"
  | "version"
  | "login_required"
  | "name_limit";

export const LOGIN_REQUIRED_MESSAGE =
  "custom names need a quaxar account: run quaxar public-url login";

export type CandidateResult = { ok: true; name: string } | { ok: false; code: ErrorCode; message: string };

export type ClaimResult =
  | { ok: true; name: string; released: string | null }
  | { ok: false; code: ErrorCode; message: string };

export interface ClaimRequest {
  /** Verified public key (base64url). */
  key: string;
  /** Name from the signed hello, or null for "random / my current name". */
  requested: string | null;
  /** Name of the Tunnel DO that holds the connection. */
  target: string;
  /** Source IP of the node connection ("" if unknown). */
  ip: string;
  /** Account the key is linked to (looked up by the Tunnel DO), or null. */
  account?: { sub: string; suspended: boolean } | null;
}

type NameRow = { name: string; pubkey: string; last_seen: number; custom: number; account: string | null };

export interface KeyName {
  key: string;
  name: string;
  custom: boolean;
  lastSeen: number;
}

export class Registry extends DurableObject<Env> {
  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    ctx.blockConcurrencyWhile(async () => {
      this.ctx.storage.sql.exec(`
        CREATE TABLE IF NOT EXISTS names (
          name TEXT PRIMARY KEY,
          pubkey TEXT NOT NULL UNIQUE,
          created_at INTEGER NOT NULL,
          last_seen INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS pending (
          name TEXT PRIMARY KEY,
          pubkey TEXT NOT NULL,
          ip TEXT NOT NULL,
          expires_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS pending_pubkey ON pending(pubkey);
        CREATE INDEX IF NOT EXISTS pending_ip ON pending(ip);
        CREATE TABLE IF NOT EXISTS key_regs (
          ip TEXT NOT NULL,
          pubkey TEXT NOT NULL,
          at INTEGER NOT NULL,
          PRIMARY KEY (ip, pubkey)
        );
      `);
      // Accounts addendum: custom names belong to an account. Rows from
      // before the addendum count as random (custom = 0).
      const cols = new Set(
        this.ctx.storage.sql
          .exec<{ name: string }>("SELECT name FROM pragma_table_info('names')")
          .toArray()
          .map((r) => r.name),
      );
      if (!cols.has("custom")) {
        this.ctx.storage.sql.exec("ALTER TABLE names ADD COLUMN custom INTEGER NOT NULL DEFAULT 0");
      }
      if (!cols.has("account")) this.ctx.storage.sql.exec("ALTER TABLE names ADD COLUMN account TEXT");
      this.ctx.storage.sql.exec("CREATE INDEX IF NOT EXISTS names_account ON names(account)");
    });
  }

  private get sql(): SqlStorage {
    return this.ctx.storage.sql;
  }

  private blocked(): Set<string> {
    return parseBlocked(this.env.BLOCKED_NAMES);
  }

  private rowByName(name: string): NameRow | null {
    return (
      this.sql
        .exec<NameRow>("SELECT name, pubkey, last_seen, custom, account FROM names WHERE name = ?", name)
        .toArray()[0] ?? null
    );
  }

  private rowByKey(key: string): NameRow | null {
    return (
      this.sql
        .exec<NameRow>(
          "SELECT name, pubkey, last_seen, custom, account FROM names WHERE pubkey = ?",
          key,
        )
        .toArray()[0] ?? null
    );
  }

  /** True if `key` may take `name` now. Drops an expired owner row. */
  private isFreeFor(name: string, key: string, now: number): boolean {
    const row = this.rowByName(name);
    if (row && row.pubkey !== key) {
      if (row.last_seen > now - NAME_EXPIRY_MS) return false;
      this.sql.exec("DELETE FROM names WHERE name = ?", name);
    }
    const hold = this.sql
      .exec<{ pubkey: string }>(
        "SELECT pubkey FROM pending WHERE name = ? AND expires_at > ?",
        name,
        now,
      )
      .toArray()[0];
    return !hold || hold.pubkey === key;
  }

  private purgePending(now: number): void {
    this.sql.exec("DELETE FROM pending WHERE expires_at <= ?", now);
  }

  /**
   * Picks the Tunnel DO a node that asked for no name should connect to:
   * the name the key already owns, or a fresh random name held for
   * PENDING_TTL_MS. Not authenticated (the hello comes later), so it never
   * changes ownership; `claim` does that after the signature is checked.
   */
  async candidateFor(key: string, ip: string): Promise<CandidateResult> {
    const now = Date.now();
    this.purgePending(now);
    const owned = this.rowByKey(key);
    if (owned) return { ok: true, name: owned.name };

    const held = this.sql
      .exec<{ name: string }>("SELECT name FROM pending WHERE pubkey = ?", key)
      .toArray()[0];
    if (held) {
      this.sql.exec(
        "UPDATE pending SET expires_at = ? WHERE name = ?",
        now + PENDING_TTL_MS,
        held.name,
      );
      return { ok: true, name: held.name };
    }

    const perIp = this.sql
      .exec<{ n: number }>("SELECT COUNT(*) AS n FROM pending WHERE ip = ?", ip)
      .one().n;
    const total = this.sql.exec<{ n: number }>("SELECT COUNT(*) AS n FROM pending").one().n;
    if (perIp >= PENDING_PER_IP || total >= PENDING_MAX) {
      return { ok: false, code: "rate_limited", message: "too many pending connections" };
    }

    const blocked = this.blocked();
    for (let i = 0; i < RANDOM_ATTEMPTS; i++) {
      const name = randomName();
      if (blocked.has(name) || checkName(name) !== "ok") continue;
      if (!this.isFreeFor(name, key, now)) continue;
      this.sql.exec(
        "INSERT OR REPLACE INTO pending (name, pubkey, ip, expires_at) VALUES (?, ?, ?, ?)",
        name,
        key,
        ip,
        now + PENDING_TTL_MS,
      );
      return { ok: true, name };
    }
    return { ok: false, code: "rate_limited", message: "no free random name, try again" };
  }

  /** Assigns a name to a verified key. Called by the Tunnel DO after the hello. */
  async claim(req: ClaimRequest): Promise<ClaimResult> {
    const now = Date.now();
    const { key, requested, target, ip } = req;
    const name = requested ?? target;

    const check = checkName(name);
    if (check !== "ok") return { ok: false, code: check, message: `name ${check.slice(5)}` };
    if (this.blocked().has(name)) {
      return { ok: false, code: "name_reserved", message: "this name is blocked" };
    }
    if (requested !== null && requested !== target) {
      return { ok: false, code: "name_invalid", message: "name does not match the connect URL" };
    }

    const existing = this.rowByKey(key);
    // A custom name is one the hello asked for, or one this key already holds
    // as custom and gets back with `"name": null`. Custom names need a linked,
    // active account and count against its limit; random names do not.
    const custom = requested !== null || (existing !== null && existing.name === name && existing.custom === 1);
    let account: string | null = null;
    if (custom) {
      const acc = req.account ?? null;
      if (acc === null) return { ok: false, code: "login_required", message: LOGIN_REQUIRED_MESSAGE };
      if (acc.suspended) {
        return { ok: false, code: "login_required", message: "this quaxar account is suspended" };
      }
      const held = this.sql
        .exec<{ n: number }>(
          "SELECT COUNT(*) AS n FROM names WHERE account = ? AND custom = 1 AND pubkey != ?",
          acc.sub,
          key,
        )
        .one().n;
      if (held >= MAX_CUSTOM_NAMES) {
        return {
          ok: false,
          code: "name_limit",
          message: `an account can hold at most ${MAX_CUSTOM_NAMES} custom names on the free plan`,
        };
      }
      account = acc.sub;
    }
    if (existing && existing.name === name) {
      this.sql.exec(
        "UPDATE names SET last_seen = ?, custom = ?, account = ? WHERE name = ?",
        now,
        custom ? 1 : 0,
        account,
        name,
      );
      this.sql.exec("DELETE FROM pending WHERE pubkey = ?", key);
      await this.ensureAlarm();
      return { ok: true, name, released: null };
    }
    if (requested === null && existing) {
      // The key gained another name between candidateFor and the hello.
      return {
        ok: false,
        code: "name_taken",
        message: `this key now owns ${existing.name}; reconnect`,
      };
    }

    this.purgePending(now);
    if (!this.isFreeFor(name, key, now)) {
      return { ok: false, code: "name_taken", message: "this name belongs to another key" };
    }

    if (!existing) {
      // A key with no name is a new key: at most NEW_KEYS_PER_IP per IP per day.
      this.sql.exec("DELETE FROM key_regs WHERE at <= ?", now - DAY_MS);
      const n = this.sql
        .exec<{ n: number }>(
          "SELECT COUNT(*) AS n FROM key_regs WHERE ip = ? AND pubkey != ?",
          ip,
          key,
        )
        .one().n;
      if (n >= NEW_KEYS_PER_IP) {
        return {
          ok: false,
          code: "rate_limited",
          message: "too many new keys from this address today",
        };
      }
      this.sql.exec(
        "INSERT OR REPLACE INTO key_regs (ip, pubkey, at) VALUES (?, ?, ?)",
        ip,
        key,
        now,
      );
    } else {
      // One name per key: claiming a new name releases the old one.
      this.sql.exec("DELETE FROM names WHERE pubkey = ?", key);
    }
    this.sql.exec(
      "INSERT INTO names (name, pubkey, created_at, last_seen, custom, account) VALUES (?, ?, ?, ?, ?, ?)",
      name,
      key,
      now,
      now,
      custom ? 1 : 0,
      account,
    );
    this.sql.exec("DELETE FROM pending WHERE pubkey = ? OR name = ?", key, name);
    await this.ensureAlarm();
    return { ok: true, name, released: existing ? existing.name : null };
  }

  /** Marks the owner as seen (on disconnect and once a day while connected). */
  async touch(name: string, key: string): Promise<void> {
    this.sql.exec(
      "UPDATE names SET last_seen = ? WHERE name = ? AND pubkey = ?",
      Date.now(),
      name,
      key,
    );
  }

  /** Frees `name` if `key` owns it. */
  async release(name: string, key: string): Promise<boolean> {
    const cur = this.sql.exec("DELETE FROM names WHERE name = ? AND pubkey = ?", name, key);
    return cur.rowsWritten > 0;
  }

  /** Owner of a name (expired owners included), for admin and tests. */
  async ownerOf(
    name: string,
  ): Promise<{ key: string; lastSeen: number; custom: boolean; account: string | null } | null> {
    const row = this.rowByName(name);
    return row
      ? { key: row.pubkey, lastSeen: row.last_seen, custom: row.custom === 1, account: row.account }
      : null;
  }

  /** Names held by these keys (dashboard overview). */
  async namesForKeys(keys: string[]): Promise<KeyName[]> {
    const out: KeyName[] = [];
    for (const key of keys.slice(0, 100)) {
      const r = this.rowByKey(key);
      if (r) out.push({ key, name: r.name, custom: r.custom === 1, lastSeen: r.last_seen });
    }
    return out;
  }

  /**
   * The key was unlinked or moved to another account: its custom name no
   * longer counts for (or belongs to) the old account. The name stays with
   * the key, but the next hello needs a linked account again. Returns the
   * custom name, if any, so the caller can drop the live tunnel.
   */
  async detachKey(key: string): Promise<string | null> {
    const r = this.rowByKey(key);
    if (!r || r.custom !== 1) return null;
    this.sql.exec("UPDATE names SET account = NULL WHERE pubkey = ?", key);
    return r.name;
  }

  /** Custom names that belong to an account (for suspension). */
  async customNamesOf(sub: string): Promise<{ name: string; key: string }[]> {
    return this.sql
      .exec<{ name: string; pubkey: string }>(
        "SELECT name, pubkey FROM names WHERE account = ? AND custom = 1",
        sub,
      )
      .toArray()
      .map((r) => ({ name: r.name, key: r.pubkey }));
  }

  /** Account deletion: frees every custom name of the account. */
  async releaseAccount(sub: string): Promise<{ name: string; key: string }[]> {
    const rows = await this.customNamesOf(sub);
    this.sql.exec("DELETE FROM names WHERE account = ? AND custom = 1", sub);
    return rows;
  }

  private async ensureAlarm(): Promise<void> {
    if ((await this.ctx.storage.getAlarm()) === null) {
      await this.ctx.storage.setAlarm(Date.now() + DAY_MS);
    }
  }

  /** Daily cleanup of expired names, holds and IP counters. */
  override async alarm(): Promise<void> {
    const now = Date.now();
    this.sql.exec("DELETE FROM names WHERE last_seen <= ?", now - NAME_EXPIRY_MS);
    this.purgePending(now);
    this.sql.exec("DELETE FROM key_regs WHERE at <= ?", now - DAY_MS);
    const left = this.sql.exec<{ n: number }>("SELECT COUNT(*) AS n FROM names").one().n;
    if (left > 0) await this.ctx.storage.setAlarm(now + DAY_MS);
  }
}
