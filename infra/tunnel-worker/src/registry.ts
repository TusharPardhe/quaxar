// Registry Durable Object: one instance (getByName("registry")) that owns
// every name. All methods are synchronous SQL between awaits, so each call
// is atomic with respect to other calls.

import { DurableObject } from "cloudflare:workers";
import { API_NAME, checkName, isOperatorKey, parseBlocked, randomName } from "./names";
import { customNamesLimit, type Tier } from "./tiers";

export const REGISTRY_INSTANCE = "registry";

const DAY_MS = 24 * 60 * 60 * 1000;
/** A name whose owner has not been seen for this long is free again. */
export const NAME_EXPIRY_MS = 30 * DAY_MS;
/** New keys per source IP per 24 h. */
export const NEW_KEYS_PER_IP = 5;
/** A random name handed out before the hello is held this long. */
export const PENDING_TTL_MS = 60_000;
/**
 * Unverified random-name holds in total / per rate key (IPv4 address or
 * IPv6 /64). One rate key never gets more than 1% of the total.
 */
export const PENDING_MAX = 10_000;
export const PENDING_PER_IP = Math.min(20, PENDING_MAX / 100);
/** Message of the `login_required` error for a suspended name or key. */
export const SUSPENDED_MESSAGE = "this name is suspended";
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

/** Message of `name_reserved` when a non-operator key asks for API_NAME. */
export const OPERATOR_ONLY_MESSAGE = "this name is reserved for quaxar-operated nodes";

/** Message of the `name_limit` error. */
export function nameLimitMessage(max: number): string {
  return `custom names are free; an account can hold ${max}. Write to team@quaxar.xyz for more`;
}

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
  /** Rate key (IPv4 or IPv6 /64, see ratelimit.ts) of the node connection. */
  rateKey: string;
  /** Account the key is linked to (looked up by the Tunnel DO), or null. */
  account?: { sub: string; suspended: boolean; tier?: Tier; customNamesLimit?: number | null } | null;
}

type NameRow = {
  name: string;
  pubkey: string;
  last_seen: number;
  custom: number;
  account: string | null;
  /** Account whose suspension suspended this name, or null. */
  suspended_by: string | null;
};

const NAME_COLS = "name, pubkey, last_seen, custom, account, suspended_by";

/** A random-name hold (memory only: holds are never written to storage). */
interface Hold {
  key: string;
  rateKey: string;
  expiresAt: number;
}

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
        DROP TABLE IF EXISTS pending;
        CREATE TABLE IF NOT EXISTS suspended_keys (
          pubkey TEXT NOT NULL,
          sub TEXT NOT NULL,
          at INTEGER NOT NULL,
          PRIMARY KEY (pubkey, sub)
        );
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
      // Audit fix M2: suspension lives here, on names and keys.
      if (!cols.has("suspended_by")) {
        this.ctx.storage.sql.exec("ALTER TABLE names ADD COLUMN suspended_by TEXT");
      }
      this.ctx.storage.sql.exec("CREATE INDEX IF NOT EXISTS names_account ON names(account)");
    });
  }

  /** Random-name holds by name, and the held name per key. */
  private readonly holds = new Map<string, Hold>();
  private readonly holdByKey = new Map<string, string>();
  private readonly holdsPerRateKey = new Map<string, number>();

  private get sql(): SqlStorage {
    return this.ctx.storage.sql;
  }

  private dropHold(name: string): void {
    const h = this.holds.get(name);
    if (!h) return;
    this.holds.delete(name);
    if (this.holdByKey.get(h.key) === name) this.holdByKey.delete(h.key);
    const n = (this.holdsPerRateKey.get(h.rateKey) ?? 1) - 1;
    if (n <= 0) this.holdsPerRateKey.delete(h.rateKey);
    else this.holdsPerRateKey.set(h.rateKey, n);
  }

  private dropHoldsOf(key: string, name: string): void {
    const held = this.holdByKey.get(key);
    if (held !== undefined) this.dropHold(held);
    this.dropHold(name);
  }

  private addHold(name: string, key: string, rateKey: string, expiresAt: number): void {
    this.holds.set(name, { key, rateKey, expiresAt });
    this.holdByKey.set(key, name);
    this.holdsPerRateKey.set(rateKey, (this.holdsPerRateKey.get(rateKey) ?? 0) + 1);
  }

  private keySuspended(key: string): boolean {
    return (
      this.sql.exec<{ n: number }>("SELECT COUNT(*) AS n FROM suspended_keys WHERE pubkey = ?", key).one()
        .n > 0
    );
  }

  private blocked(): Set<string> {
    return parseBlocked(this.env.BLOCKED_NAMES);
  }

  private rowByName(name: string): NameRow | null {
    return (
      this.sql
        .exec<NameRow>(`SELECT ${NAME_COLS} FROM names WHERE name = ?`, name)
        .toArray()[0] ?? null
    );
  }

  private rowByKey(key: string): NameRow | null {
    return (
      this.sql
        .exec<NameRow>(`SELECT ${NAME_COLS} FROM names WHERE pubkey = ?`, key)
        .toArray()[0] ?? null
    );
  }

  /**
   * True if `key` may take `name` now. Drops an expired owner row; a
   * suspended name never expires and is never free.
   */
  private isFreeFor(name: string, key: string, now: number): boolean {
    const row = this.rowByName(name);
    if (row && row.suspended_by !== null) return false;
    if (row && row.pubkey !== key) {
      if (row.last_seen > now - NAME_EXPIRY_MS) return false;
      this.sql.exec("DELETE FROM names WHERE name = ?", name);
    }
    const hold = this.holds.get(name);
    return !hold || hold.expiresAt <= now || hold.key === key;
  }

  private purgeHolds(now: number): void {
    for (const [name, h] of this.holds) if (h.expiresAt <= now) this.dropHold(name);
  }

  /**
   * Picks the Tunnel DO a node that asked for no name should connect to:
   * the name the key already owns, or a fresh random name held for
   * PENDING_TTL_MS. Not authenticated (the hello comes later), so it never
   * changes ownership and writes nothing to storage: the hold lives in this
   * object's memory, and `claim` re-checks that the name is free after the
   * signature is checked. A lost hold (object restart) only means a rare
   * `name_taken` the node retries.
   */
  async candidateFor(key: string, rateKey: string): Promise<CandidateResult> {
    const now = Date.now();
    this.purgeHolds(now);
    const owned = this.rowByKey(key);
    if (owned) return { ok: true, name: owned.name };

    const heldName = this.holdByKey.get(key);
    if (heldName !== undefined) {
      const h = this.holds.get(heldName)!;
      h.expiresAt = now + PENDING_TTL_MS;
      return { ok: true, name: heldName };
    }

    if ((this.holdsPerRateKey.get(rateKey) ?? 0) >= PENDING_PER_IP || this.holds.size >= PENDING_MAX) {
      return { ok: false, code: "rate_limited", message: "too many pending connections" };
    }

    const blocked = this.blocked();
    for (let i = 0; i < RANDOM_ATTEMPTS; i++) {
      const name = randomName();
      if (blocked.has(name) || checkName(name) !== "ok") continue;
      // Read-only check here: an expired owner row is only dropped by claim.
      const row = this.rowByName(name);
      if (row && (row.suspended_by !== null || row.last_seen > now - NAME_EXPIRY_MS)) continue;
      if (this.holds.has(name)) continue;
      this.addHold(name, key, rateKey, now + PENDING_TTL_MS);
      return { ok: true, name };
    }
    return { ok: false, code: "rate_limited", message: "no free random name, try again" };
  }

  /** Assigns a name to a verified key. Called by the Tunnel DO after the hello. */
  async claim(req: ClaimRequest): Promise<ClaimResult> {
    const now = Date.now();
    const { key, requested, target, rateKey } = req;
    const name = requested ?? target;

    // The hosted API name: operator keys only, never a custom name of an
    // account (no sign-in, not counted against any limit).
    const operatorName = name === API_NAME;
    if (operatorName) {
      if (!isOperatorKey(this.env.OPERATOR_KEYS, key)) {
        return { ok: false, code: "name_reserved", message: OPERATOR_ONLY_MESSAGE };
      }
    } else {
      const check = checkName(name);
      if (check !== "ok") return { ok: false, code: check, message: `name ${check.slice(5)}` };
    }
    if (this.blocked().has(name)) {
      return { ok: false, code: "name_reserved", message: "this name is blocked" };
    }
    if (requested !== null && requested !== target) {
      return { ok: false, code: "name_invalid", message: "name does not match the connect URL" };
    }

    // A suspended key, or a suspended name, is refused whatever account the
    // key is linked to now (relinking or deleting the account changes nothing).
    const existing = this.rowByKey(key);
    const wanted = this.rowByName(name);
    if (
      this.keySuspended(key) ||
      (existing !== null && existing.suspended_by !== null) ||
      (wanted !== null && wanted.suspended_by !== null)
    ) {
      return { ok: false, code: "login_required", message: SUSPENDED_MESSAGE };
    }
    // A custom name is one the hello asked for, or one this key already holds
    // as custom and gets back with `"name": null`. Custom names need a linked,
    // active account and count against its limit; random names do not.
    const custom =
      !operatorName &&
      (requested !== null || (existing !== null && existing.name === name && existing.custom === 1));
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
      // The same for every account whatever its hosted API tier, unless an
      // admin raised it for this account.
      const max = customNamesLimit(acc.customNamesLimit);
      if (held >= max) return { ok: false, code: "name_limit", message: nameLimitMessage(max) };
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
      this.dropHoldsOf(key, name);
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

    if (!this.isFreeFor(name, key, now)) {
      return { ok: false, code: "name_taken", message: "this name belongs to another key" };
    }

    if (!existing) {
      // A key with no name is a new key: at most NEW_KEYS_PER_IP per IP per day.
      this.sql.exec("DELETE FROM key_regs WHERE at <= ?", now - DAY_MS);
      const n = this.sql
        .exec<{ n: number }>(
          "SELECT COUNT(*) AS n FROM key_regs WHERE ip = ? AND pubkey != ?",
          rateKey,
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
        rateKey,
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
    this.dropHoldsOf(key, name);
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
  ): Promise<{
    key: string;
    lastSeen: number;
    custom: boolean;
    account: string | null;
    suspended: boolean;
  } | null> {
    const row = this.rowByName(name);
    return row
      ? {
          key: row.pubkey,
          lastSeen: row.last_seen,
          custom: row.custom === 1,
          account: row.account,
          suspended: row.suspended_by !== null,
        }
      : null;
  }

  /** True if this name is held for a key right now (memory only; tests). */
  async isHeld(name: string): Promise<boolean> {
    const h = this.holds.get(name);
    return h !== undefined && h.expiresAt > Date.now();
  }

  /**
   * Admin suspension of account `sub` with linked keys `keys`: suspends the
   * keys and every name they hold (random included) plus the account's
   * custom names. Returns the names newly suspended, so the caller can take
   * their tunnels offline. Only `unsuspendAccount(sub)` undoes it.
   */
  async suspendAccount(sub: string, keys: string[]): Promise<string[]> {
    const now = Date.now();
    const names = new Set<string>();
    for (const key of keys.slice(0, 100)) {
      this.sql.exec(
        "INSERT OR IGNORE INTO suspended_keys (pubkey, sub, at) VALUES (?, ?, ?)",
        key,
        sub,
        now,
      );
      const r = this.rowByKey(key);
      if (r && r.suspended_by === null) names.add(r.name);
    }
    for (const r of this.sql
      .exec<{ name: string }>(
        "SELECT name FROM names WHERE account = ? AND custom = 1 AND suspended_by IS NULL",
        sub,
      )
      .toArray()) {
      names.add(r.name);
    }
    for (const name of names) {
      this.sql.exec("UPDATE names SET suspended_by = ? WHERE name = ?", sub, name);
    }
    return [...names];
  }

  /** Reverses exactly what `suspendAccount(sub, ...)` did. Returns the names restored. */
  async unsuspendAccount(sub: string): Promise<string[]> {
    const names = this.sql
      .exec<{ name: string }>("SELECT name FROM names WHERE suspended_by = ?", sub)
      .toArray()
      .map((r) => r.name);
    this.sql.exec("UPDATE names SET suspended_by = NULL, last_seen = ? WHERE suspended_by = ?", Date.now(), sub);
    this.sql.exec("DELETE FROM suspended_keys WHERE sub = ?", sub);
    return names;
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

  /**
   * Account deletion: frees every custom name of the account that is not
   * suspended. Suspended names stay reserved (nobody can claim them).
   */
  async releaseAccount(sub: string): Promise<{ name: string; key: string }[]> {
    const rows = this.sql
      .exec<{ name: string; pubkey: string }>(
        "SELECT name, pubkey FROM names WHERE account = ? AND custom = 1 AND suspended_by IS NULL",
        sub,
      )
      .toArray()
      .map((r) => ({ name: r.name, key: r.pubkey }));
    this.sql.exec("DELETE FROM names WHERE account = ? AND custom = 1 AND suspended_by IS NULL", sub);
    return rows;
  }

  private async ensureAlarm(): Promise<void> {
    if ((await this.ctx.storage.getAlarm()) === null) {
      await this.ctx.storage.setAlarm(Date.now() + DAY_MS);
    }
  }

  /** Daily cleanup of expired names, holds and IP counters. Suspended names never expire. */
  override async alarm(): Promise<void> {
    const now = Date.now();
    this.sql.exec(
      "DELETE FROM names WHERE last_seen <= ? AND suspended_by IS NULL",
      now - NAME_EXPIRY_MS,
    );
    this.purgeHolds(now);
    this.sql.exec("DELETE FROM key_regs WHERE at <= ?", now - DAY_MS);
    const left = this.sql.exec<{ n: number }>("SELECT COUNT(*) AS n FROM names").one().n;
    if (left > 0) await this.ctx.storage.setAlarm(now + DAY_MS);
  }
}
