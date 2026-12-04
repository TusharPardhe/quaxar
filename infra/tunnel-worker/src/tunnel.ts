// Tunnel Durable Object: one per name (getByName(name)). Holds the node's
// control WebSocket and the client WebSockets with the Hibernation API, and
// relays client HTTP requests as `request` frames.
//
// Two kinds of names share this code. A self-hosted name (<name>.<base>) is
// free: every request is anonymous and only the fair-use limits apply
// (NAME_RPS, IP_RPS, MAX_CLIENT_WEBSOCKETS, MAX_PENDING_HTTP). The hosted API
// name (API_NAME, api.<base>) is served by an operator node and needs an API
// key: tiers, daily quotas and usage counting live there only.
//
// State that survives hibernation: the per-socket attachments and the
// `owner`/`name`/`last_touch` storage keys. In-memory state (pending HTTP
// requests, pending ws_open waiters, rate-limit buckets) only exists while a
// client request is in flight, and an in-flight request keeps the object
// awake, so nothing that matters is lost to hibernation.

import { DurableObject } from "cloudflare:workers";
import {
  FORWARDED_REQUEST_HEADERS,
  apiErrorResponse,
  FORWARDED_WS_HEADERS,
  HELLO_TIMEOUT_MS,
  HTTP_TIMEOUT_MS,
  MAX_CONTROL_FRAME,
  MAX_REQUEST_BODY,
  MAX_WS_MESSAGE,
  PROTOCOL_VERSION,
  WS_OPEN_TIMEOUT_MS,
  buildResponseHeaders,
  bytesToBase64,
  errorSocket,
  isPublicKey,
  isU32,
  parseResponseFrame,
  pickHeaders,
  randomNonce,
  safeClose,
  safeSend,
  sanitizeCloseCode,
  textResponse,
  verifyHello,
  type ResponseFrame,
} from "./protocol";
import { ACCOUNTS_INSTANCE, type TokenCheck } from "./accounts";
import { API_NAME, isOperatorKey } from "./names";
import { NAME_EXPIRY_MS, REGISTRY_INSTANCE, type ErrorCode } from "./registry";
import { TIER_LIMITS, secondsToUtcMidnight, utcDay, type Tier } from "./tiers";

/** Internal headers set by the Worker on requests to this object. */
export const H_OP = "x-quaxar-op";
export const H_NAME = "x-quaxar-name";
export const H_IP = "x-quaxar-ip";
/** `rateKey(ip)`: the key of every per-address limit (IPv4 or IPv6 /64). */
export const H_RATE = "x-quaxar-rate-key";
export const H_KEY = "x-quaxar-key";
export const H_REQUESTED = "x-quaxar-requested";
export const H_METHOD = "x-quaxar-method";
export const H_PATH = "x-quaxar-path";
/** SHA-256 (hex) of the client's API key, set by the Worker on the hosted API name only. */
export const H_TOKEN = "x-quaxar-token-hash";

/**
 * Fair use: all requests per name per second (every client together):
 * about 20% of what one 4-core node serves for heavy reads (README "Capacity").
 * Also the total of the hosted API name over every API key.
 */
export const NAME_RPS = 100;
/** Fair use: requests per client IP per self-hosted name. */
export const IP_RPS = 5;
/** Token lookups are cached this long; usage is flushed at most this often. */
export const TOKEN_CACHE_MS = 60_000;
export const USAGE_FLUSH_MS = 60_000;
const MAX_TOKEN_ENTRIES = 10_000;
/** Open client WebSockets per name. */
export const MAX_CLIENT_WEBSOCKETS = 200;
/**
 * In-flight HTTP requests per name. The node has its own stream cap
 * (`max_streams`, 256 today) and answers 503 above it.
 */
export const MAX_PENDING_HTTP = 128;
/** Unauthenticated control connections waiting for a hello. */
export const MAX_PENDING_CONTROL = 32;
/** ... of which at most this many from one rate key (IPv4 or IPv6 /64). */
export const MAX_PENDING_CONTROL_PER_RATE_KEY = 2;
const TOUCH_INTERVAL_MS = 24 * 60 * 60 * 1000;
const MAX_IP_BUCKETS = 10_000;

type ControlState = "pending" | "verifying" | "ready" | "closed";

interface ControlAttachment {
  kind: "control";
  state: ControlState;
  nonce: string;
  deadline: number;
  ip: string;
  /** Rate key of `ip` (missing on sockets accepted before the audit fixes). */
  rk?: string;
  /** `key` query parameter (routing hint, must match the hello). */
  queryKey: string | null;
  /** `name` query parameter (null = random / current name). */
  queryName: string | null;
  /** Verified owner key once ready. */
  key: string | null;
}

interface ClientAttachment {
  kind: "client";
  id: number;
  state: "opening" | "open" | "closed";
}

type Attachment = ControlAttachment | ClientAttachment;

type WsOpenResult = { accept: true } | { accept: false; status: number };

interface Waiter<T> {
  resolve: (v: T) => void;
}

class TokenBucket {
  private tokens: number;
  private last: number;
  constructor(readonly rate: number) {
    this.tokens = rate;
    this.last = Date.now();
  }
  take(now: number): boolean {
    this.tokens = Math.min(this.rate, this.tokens + ((now - this.last) / 1000) * this.rate);
    this.last = now;
    if (this.tokens < 1) return false;
    this.tokens -= 1;
    return true;
  }
  idle(now: number): boolean {
    return now - this.last > 2000;
  }
}

interface TokenEntry {
  fetchedAt: number;
  info: { id: string; tier: Tier; sub: string } | null;
  bucket: TokenBucket | null;
}

/** Requests today of one account, as last read from Accounts plus our flushes. */
interface AccountCount {
  day: string;
  base: number;
}

interface UnflushedRow {
  id: string;
  sub: string;
  day: string;
  n: number;
}

interface Quota {
  limit: number;
  remaining: number;
}

function quotaHeaders(q: Quota): Record<string, string> {
  return {
    "x-quaxar-quota-limit": String(q.limit),
    "x-quaxar-quota-remaining": String(Math.max(0, q.remaining)),
  };
}

function utf8Length(s: string): number {
  // Cheap upper bound first: UTF-8 uses at most 3 bytes per UTF-16 unit.
  if (s.length * 3 <= MAX_WS_MESSAGE) return s.length;
  return new TextEncoder().encode(s).length;
}

function log(event: string, fields: Record<string, unknown>): void {
  console.log(JSON.stringify({ event, ...fields }));
}

export class Tunnel extends DurableObject<Env> {
  private name: string | null = null;
  private readonly pendingHttp = new Map<number, Waiter<ResponseFrame | null>>();
  private readonly pendingWs = new Map<number, Waiter<WsOpenResult>>();
  private nameBucket = new TokenBucket(NAME_RPS);
  private readonly ipBuckets = new Map<string, TokenBucket>();
  private readonly tokens = new Map<string, TokenEntry>();
  /** In-flight Accounts lookups, so a burst with one new token costs one lookup. */
  private readonly tokenLookups = new Map<string, Promise<TokenEntry | "error">>();
  /** Unflushed request counts, keyed `<token id>|<day>`. */
  private readonly unflushed = new Map<string, UnflushedRow>();
  /** Unflushed request counts per account, keyed `<sub>|<day>`. */
  private readonly accountUnflushed = new Map<string, number>();
  /** Account-wide daily totals (all tokens, all names) from Accounts. */
  private readonly accountCounts = new Map<string, AccountCount>();
  private flushing = false;
  private lastFlush = Date.now();
  private suspended: boolean | null = null;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // A node may ping too; answer without waking the object.
    ctx.setWebSocketAutoResponse(
      new WebSocketRequestResponsePair('{"type":"ping"}', '{"type":"pong"}'),
    );
  }

  private timeoutMs(raw: string, fallback: number): number {
    const n = Number(raw);
    return Number.isFinite(n) && n > 0 ? n : fallback;
  }

  private pingIntervalMs(): number {
    const s = Number(this.env.RELAY_PING_INTERVAL_S);
    return Number.isFinite(s) && s > 0 ? s * 1000 : 0;
  }

  private async myName(): Promise<string | null> {
    if (this.name === null) this.name = (await this.ctx.storage.get<string>("name")) ?? null;
    return this.name;
  }

  // ------------------------------------------------------------ fetch

  override async fetch(request: Request): Promise<Response> {
    const name = request.headers.get(H_NAME);
    if (name) this.name = name;
    switch (request.headers.get(H_OP)) {
      case "connect":
        return this.acceptControl(request);
      case "http":
        return this.relayHttp(request);
      case "ws":
        return this.relayWebSocket(request);
      default:
        return textResponse(400, "bad internal request\n");
    }
  }

  // ------------------------------------------------- control connection

  private controlSockets(): { ws: WebSocket; att: ControlAttachment }[] {
    const out: { ws: WebSocket; att: ControlAttachment }[] = [];
    for (const ws of this.ctx.getWebSockets("control")) {
      const att = ws.deserializeAttachment() as Attachment | null;
      if (att && att.kind === "control") out.push({ ws, att });
    }
    return out;
  }

  /** The authenticated node socket, if any. */
  private node(): { ws: WebSocket; att: ControlAttachment } | null {
    for (const c of this.controlSockets()) if (c.att.state === "ready") return c;
    return null;
  }

  private async acceptControl(request: Request): Promise<Response> {
    const ip = request.headers.get(H_IP) ?? "0.0.0.0";
    const rk = request.headers.get(H_RATE) || ip;
    const queryKey = request.headers.get(H_KEY) || null;
    // Cheap path: a name with a live owner only ever accepts that owner's
    // key, so nobody else can fill its pending slots. One storage read, no
    // socket accepted, no alarm.
    const stored = await this.ctx.storage.get<string | number>(["owner", "last_touch"]);
    const owner = stored.get("owner");
    const lastTouch = stored.get("last_touch");
    if (
      typeof owner === "string" &&
      owner !== queryKey &&
      typeof lastTouch === "number" &&
      lastTouch > Date.now() - NAME_EXPIRY_MS
    ) {
      return errorSocket("name_taken", "this name belongs to another key");
    }
    let waiting = 0;
    let fromRk = 0;
    for (const c of this.controlSockets()) {
      if (c.att.state !== "pending" && c.att.state !== "verifying") continue;
      waiting++;
      if ((c.att.rk ?? c.att.ip) === rk) fromRk++;
    }
    if (waiting >= MAX_PENDING_CONTROL || fromRk >= MAX_PENDING_CONTROL_PER_RATE_KEY) {
      return textResponse(429, "too many pending connections\n", { "retry-after": "10" });
    }
    const pair = new WebSocketPair();
    const [client, server] = [pair[0], pair[1]];
    this.ctx.acceptWebSocket(server, ["control"]);
    const nonce = randomNonce();
    const att: ControlAttachment = {
      kind: "control",
      state: "pending",
      nonce,
      deadline: Date.now() + HELLO_TIMEOUT_MS,
      ip,
      rk,
      queryKey,
      queryName: request.headers.get(H_REQUESTED) || null,
      key: null,
    };
    server.serializeAttachment(att);
    server.send(JSON.stringify({ type: "challenge", nonce }));
    await this.scheduleAlarm();
    return new Response(null, { status: 101, webSocket: client });
  }

  private fail(ws: WebSocket, att: ControlAttachment, code: ErrorCode, message: string): void {
    att.state = "closed";
    ws.serializeAttachment(att);
    safeSend(ws, JSON.stringify({ type: "error", code, message }));
    safeClose(ws, 1008, code);
    log("hello_refused", { name: this.name, code });
  }

  private closeControl(ws: WebSocket, att: ControlAttachment, code: number, reason: string): void {
    const wasReady = att.state === "ready";
    att.state = "closed";
    ws.serializeAttachment(att);
    safeClose(ws, code, reason);
    if (wasReady) this.nodeGone();
  }

  private async onHello(ws: WebSocket, att: ControlAttachment, f: Record<string, unknown>) {
    att.state = "verifying";
    ws.serializeAttachment(att);

    if (f.version !== PROTOCOL_VERSION) {
      return this.fail(ws, att, "version", `relay speaks protocol version ${PROTOCOL_VERSION}`);
    }
    const key = f.public_key;
    const sig = f.signature;
    const requested = f.name === undefined || f.name === null ? null : f.name;
    if (!isPublicKey(key) || typeof sig !== "string") {
      return this.fail(ws, att, "bad_signature", "malformed public_key or signature");
    }
    if (requested !== null && typeof requested !== "string") {
      return this.fail(ws, att, "name_invalid", "name must be a string or null");
    }
    if (att.queryKey !== null && att.queryKey !== key) {
      return this.fail(ws, att, "bad_signature", "public_key does not match the connect URL");
    }
    if (requested !== att.queryName) {
      return this.fail(ws, att, "name_invalid", "name does not match the connect URL");
    }
    if (!(await verifyHello(key, att.nonce, requested, sig))) {
      return this.fail(ws, att, "bad_signature", "signature does not verify");
    }
    const name = await this.myName();
    if (name === null) return this.fail(ws, att, "name_invalid", "no name");

    let account: { sub: string; suspended: boolean; tier: Tier; customNamesLimit: number | null } | null = null;
    try {
      account = await this.env.ACCOUNTS.getByName(ACCOUNTS_INSTANCE).accountForKey(key);
    } catch (e) {
      // Fail closed: without the account a custom name gets login_required.
      log("account_lookup_failed", { name, error: String(e) });
    }
    const registry = this.env.REGISTRY.getByName(REGISTRY_INSTANCE);
    const res = await registry.claim({
      key,
      requested,
      target: name,
      rateKey: att.rk ?? att.ip,
      account,
    });
    // The socket may have closed or timed out while we awaited.
    const now = ws.deserializeAttachment() as ControlAttachment | null;
    if (!now || now.state !== "verifying") return;
    if (!res.ok) return this.fail(ws, att, res.code, res.message);
    // A successful claim never clears a suspension: only the admin's
    // unsuspend (setSuspended(false) from the dashboard) does.

    // Replace any older node connection (same key after a network change).
    for (const c of this.controlSockets()) {
      if (c.ws !== ws && c.att.state === "ready") {
        this.closeControl(c.ws, c.att, 1000, "replaced by a newer connection");
      }
    }
    att.state = "ready";
    att.key = key;
    ws.serializeAttachment(att);
    await this.ctx.storage.put({ owner: key, name, last_touch: Date.now() });
    safeSend(
      ws,
      JSON.stringify({ type: "ready", name, url: `https://${name}.${this.env.BASE_DOMAIN}` }),
    );
    log("node_ready", { name, released: res.released });

    if (res.released !== null && res.released !== name) {
      try {
        await this.env.TUNNEL.getByName(res.released).evict(key);
      } catch (e) {
        log("evict_failed", { name: res.released, error: String(e) });
      }
    }
    await this.scheduleAlarm();
  }

  private async onRelease(ws: WebSocket, att: ControlAttachment): Promise<void> {
    const name = await this.myName();
    if (name !== null && att.key !== null) {
      await this.env.REGISTRY.getByName(REGISTRY_INSTANCE).release(name, att.key);
    }
    await this.ctx.storage.delete("owner");
    this.closeControl(ws, att, 1000, "released");
    log("released", { name });
    await this.scheduleAlarm();
  }

  /** RPC from another Tunnel DO: this key now owns a different name. */
  async evict(key: string): Promise<void> {
    for (const c of this.controlSockets()) {
      if (c.att.state === "ready" && c.att.key === key) {
        this.closeControl(c.ws, c.att, 1000, "name released: this key claimed another name");
      }
    }
    if ((await this.ctx.storage.get<string>("owner")) === key) await this.ctx.storage.delete("owner");
  }

  /**
   * RPC from the dashboard: the owner account was suspended (or restored).
   * A suspended name answers 404 and its node is disconnected; the name
   * stays registered.
   */
  async setSuspended(suspended: boolean): Promise<void> {
    this.suspended = suspended;
    if (suspended) {
      await this.ctx.storage.put("suspended", true);
      for (const c of this.controlSockets()) {
        if (c.att.state !== "closed") {
          this.fail(c.ws, c.att, "login_required", "this quaxar account is suspended");
          if (c.att.key !== null) this.nodeGone();
        }
      }
    } else {
      await this.ctx.storage.delete("suspended");
    }
  }

  /**
   * RPC for the dashboard. On the hosted API name, only an operator node
   * counts as online (OPERATOR_KEYS can shrink while a node is connected).
   */
  async status(): Promise<{ online: boolean }> {
    return { online: (await this.servingNode()) !== null };
  }

  /** The node that may serve clients now, if any. */
  private async servingNode(): Promise<{ ws: WebSocket; att: ControlAttachment } | null> {
    const node = this.node();
    if (node === null) return null;
    if ((await this.myName()) === API_NAME && !isOperatorKey(this.env.OPERATOR_KEYS, node.att.key)) return null;
    return node;
  }

  private async isApi(): Promise<boolean> {
    return (await this.myName()) === API_NAME;
  }

  /** 503 of the hosted API when no operator node is connected. */
  private hostedApiOffline(): Response {
    return apiErrorResponse(
      503,
      "hosted_api_offline",
      `The hosted API at api.${this.env.BASE_DOMAIN} is not live yet. ` +
        "Run your own quaxar node for free: https://quaxar.xyz/run",
      { "retry-after": "300" },
    );
  }

  private async isSuspended(): Promise<boolean> {
    if (this.suspended === null) this.suspended = (await this.ctx.storage.get<boolean>("suspended")) === true;
    return this.suspended;
  }
  /** Fails every stream of the node connection that just went away. */
  private nodeGone(): void {
    for (const w of this.pendingHttp.values()) w.resolve(null);
    this.pendingHttp.clear();
    for (const w of this.pendingWs.values()) w.resolve({ accept: false, status: 502 });
    this.pendingWs.clear();
    for (const ws of this.ctx.getWebSockets("client")) {
      const att = ws.deserializeAttachment() as ClientAttachment | null;
      if (att) {
        att.state = "closed";
        ws.serializeAttachment(att);
      }
      safeClose(ws, 1001, "node went offline");
    }
  }

  // ------------------------------------------------------ socket events

  override async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    const att = ws.deserializeAttachment() as Attachment | null;
    if (!att) return;
    try {
      if (att.kind === "control") await this.onControlMessage(ws, att, message);
      else this.onClientMessage(ws, att, message);
    } catch (e) {
      // Never let one bad frame take the object down.
      log("frame_error", { name: this.name, error: String(e) });
    }
  }

  private async onControlMessage(
    ws: WebSocket,
    att: ControlAttachment,
    message: string | ArrayBuffer,
  ): Promise<void> {
    if (att.state === "closed") return;
    if (typeof message !== "string") {
      return this.closeControl(ws, att, 1008, "text frames only");
    }
    if (message.length > MAX_CONTROL_FRAME) {
      return this.closeControl(ws, att, 1008, "frame too large");
    }
    let parsed: unknown;
    try {
      parsed = JSON.parse(message);
    } catch {
      return this.closeControl(ws, att, 1008, "invalid JSON");
    }
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) return;
    const f = parsed as Record<string, unknown>;
    const type = f.type;

    if (type === "hello") {
      if (att.state !== "pending") return this.closeControl(ws, att, 1008, "one hello per connection");
      return this.onHello(ws, att, f);
    }
    if (att.state !== "ready") return; // nothing else before the hello is verified

    switch (type) {
      case "pong":
        return;
      case "ping":
        safeSend(ws, '{"type":"pong"}');
        return;
      case "release":
        return this.onRelease(ws, att);
      case "response": {
        const id = f.id;
        if (!isU32(id)) return;
        const w = this.pendingHttp.get(id);
        if (!w) return; // only open streams can be answered
        const r = parseResponseFrame(f);
        if (r === null) return; // malformed: ignore, the client gets 504
        this.pendingHttp.delete(id);
        w.resolve(r);
        return;
      }
      case "ws_accept":
      case "ws_reject": {
        const id = f.id;
        if (!isU32(id)) return;
        const w = this.pendingWs.get(id);
        if (!w) return;
        this.pendingWs.delete(id);
        if (type === "ws_accept") {
          const client = this.clientSocket(id);
          if (client) {
            client.att.state = "open";
            client.ws.serializeAttachment(client.att);
          }
          w.resolve({ accept: true });
        } else {
          const s = f.status;
          const status =
            typeof s === "number" && Number.isInteger(s) && s >= 400 && s <= 599 ? s : 403;
          w.resolve({ accept: false, status });
        }
        return;
      }
      case "ws_message": {
        const id = f.id;
        const text = f.text;
        if (!isU32(id) || typeof text !== "string") return;
        const client = this.clientSocket(id);
        if (!client || client.att.state !== "open") return;
        if (utf8Length(text) > MAX_WS_MESSAGE) {
          this.closeClient(client.ws, client.att, 1009, "message too big");
          safeSend(ws, JSON.stringify({ type: "ws_close", id, code: 1009 }));
          return;
        }
        if (!safeSend(client.ws, text)) {
          this.closeClient(client.ws, client.att, 1011, "send failed");
          safeSend(ws, JSON.stringify({ type: "ws_close", id, code: 1011 }));
        }
        return;
      }
      case "ws_close": {
        const id = f.id;
        if (!isU32(id)) return;
        const client = this.clientSocket(id);
        if (!client) return;
        this.closeClient(client.ws, client.att, sanitizeCloseCode(f.code), "");
        return;
      }
      default:
        return; // unknown frame types are ignored
    }
  }

  private clientSocket(id: number): { ws: WebSocket; att: ClientAttachment } | null {
    for (const ws of this.ctx.getWebSockets(`s:${id}`)) {
      const att = ws.deserializeAttachment() as Attachment | null;
      if (att && att.kind === "client" && att.state !== "closed") return { ws, att };
    }
    return null;
  }

  private closeClient(ws: WebSocket, att: ClientAttachment, code: number, reason: string): void {
    att.state = "closed";
    ws.serializeAttachment(att);
    safeClose(ws, code, reason);
  }

  private onClientMessage(ws: WebSocket, att: ClientAttachment, message: string | ArrayBuffer) {
    if (att.state !== "open") return;
    if (typeof message !== "string") return; // binary dropped
    const node = this.node();
    if (!node) return this.closeClient(ws, att, 1011, "node offline");
    if (utf8Length(message) > MAX_WS_MESSAGE) {
      this.closeClient(ws, att, 1009, "message too big");
      safeSend(node.ws, JSON.stringify({ type: "ws_close", id: att.id, code: 1009 }));
      return;
    }
    safeSend(node.ws, JSON.stringify({ type: "ws_message", id: att.id, text: message }));
  }

  override async webSocketClose(ws: WebSocket, code: number, reason: string): Promise<void> {
    await this.onSocketGone(ws, code, reason);
  }

  override async webSocketError(ws: WebSocket): Promise<void> {
    await this.onSocketGone(ws, 1011, "");
  }

  private async onSocketGone(ws: WebSocket, code: number, reason: string): Promise<void> {
    // Complete the closing handshake.
    safeClose(ws, sanitizeCloseCode(code), reason);
    const att = ws.deserializeAttachment() as Attachment | null;
    if (!att) return;
    if (att.kind === "client") {
      const wasLive = att.state !== "closed";
      att.state = "closed";
      ws.serializeAttachment(att);
      this.pendingWs.get(att.id)?.resolve({ accept: false, status: 502 });
      this.pendingWs.delete(att.id);
      const node = this.node();
      if (wasLive && node) {
        safeSend(node.ws, JSON.stringify({ type: "ws_close", id: att.id, code: sanitizeCloseCode(code) }));
      }
      return;
    }
    if (att.state === "ready") {
      att.state = "closed";
      ws.serializeAttachment(att);
      this.nodeGone();
      const name = await this.myName();
      if (name !== null && att.key !== null) {
        // Same moment the Registry records, so the connect cheap path and the
        // Registry agree on when the owner was last seen.
        await this.ctx.storage.put("last_touch", Date.now());
        try {
          await this.env.REGISTRY.getByName(REGISTRY_INSTANCE).touch(name, att.key);
        } catch (e) {
          log("touch_failed", { name, error: String(e) });
        }
      }
      log("node_gone", { name, code });
      await this.scheduleAlarm();
    } else {
      att.state = "closed";
      ws.serializeAttachment(att);
    }
  }

  // ------------------------------------------------------------- alarm

  private async scheduleAlarm(): Promise<void> {
    const now = Date.now();
    let next = Infinity;
    for (const c of this.controlSockets()) {
      if (c.att.state === "pending" || c.att.state === "verifying") {
        next = Math.min(next, c.att.deadline);
      }
    }
    if (this.unflushed.size > 0) next = Math.min(next, this.lastFlush + USAGE_FLUSH_MS);
    if (this.node()) {
      const ping = this.pingIntervalMs();
      if (ping > 0) next = Math.min(next, now + ping);
      const lastTouch = (await this.ctx.storage.get<number>("last_touch")) ?? now;
      next = Math.min(next, lastTouch + TOUCH_INTERVAL_MS);
    }
    // getAlarm is a read; skip the write when the alarm already fires in time
    // (alarm() always reschedules, so an early alarm is harmless).
    const current = await this.ctx.storage.getAlarm();
    if (next === Infinity) {
      if (current !== null) await this.ctx.storage.deleteAlarm();
      return;
    }
    const at = Math.max(next, now + 1);
    if (current !== null && current <= at) return;
    await this.ctx.storage.setAlarm(at);
  }

  override async alarm(): Promise<void> {
    const now = Date.now();
    if (this.unflushed.size > 0 && now - this.lastFlush >= USAGE_FLUSH_MS) await this.flushUsage();
    for (const c of this.controlSockets()) {
      if ((c.att.state === "pending" || c.att.state === "verifying") && c.att.deadline <= now) {
        this.closeControl(c.ws, c.att, 1008, "hello timeout");
      }
    }
    const node = this.node();
    if (node) {
      if (this.pingIntervalMs() > 0) safeSend(node.ws, '{"type":"ping"}');
      const lastTouch = (await this.ctx.storage.get<number>("last_touch")) ?? 0;
      const name = await this.myName();
      if (now - lastTouch >= TOUCH_INTERVAL_MS && name !== null && node.att.key !== null) {
        await this.env.REGISTRY.getByName(REGISTRY_INSTANCE).touch(name, node.att.key);
        await this.ctx.storage.put("last_touch", now);
      }
    }
    await this.scheduleAlarm();
  }

  // ------------------------------------------------------ client traffic

  /** Anonymous bucket per rate key (IPv4 address or IPv6 /64). */
  private ipBucket(rk: string, now: number): TokenBucket {
    let b = this.ipBuckets.get(rk);
    if (!b) {
      if (this.ipBuckets.size >= MAX_IP_BUCKETS) {
        for (const [k, v] of this.ipBuckets) if (v.idle(now)) this.ipBuckets.delete(k);
        if (this.ipBuckets.size >= MAX_IP_BUCKETS) this.ipBuckets.clear();
      }
      b = new TokenBucket(IP_RPS);
      this.ipBuckets.set(rk, b);
    }
    return b;
  }

  /** Ages every cached token lookup past the cache TTL (tests, and ops via RPC). */
  async expireTokenCache(): Promise<void> {
    for (const e of this.tokens.values()) e.fetchedAt = 0;
  }

  /** Sends aggregated token usage to Accounts (at most once a minute). */
  async flushUsage(): Promise<void> {
    if (this.unflushed.size === 0 || this.flushing) return;
    const rows = [...this.unflushed.values()].map((r) => ({ ...r }));
    this.flushing = true;
    this.lastFlush = Date.now();
    try {
      await this.env.ACCOUNTS.getByName(ACCOUNTS_INSTANCE).addUsage(
        rows.map(({ id, day, n }) => ({ id, day, n })),
      );
    } catch (e) {
      // Keep the counts; the next flush retries.
      log("usage_flush_failed", { name: this.name, error: String(e) });
      return;
    } finally {
      this.flushing = false;
    }
    // The flushed counts now live in Accounts: move them from "unflushed"
    // into the cached account totals (requests counted meanwhile stay).
    for (const r of rows) {
      const k = `${r.id}|${r.day}`;
      const cur = this.unflushed.get(k);
      if (cur) {
        cur.n -= r.n;
        if (cur.n <= 0) this.unflushed.delete(k);
      }
      const ak = `${r.sub}|${r.day}`;
      const left = (this.accountUnflushed.get(ak) ?? 0) - r.n;
      if (left <= 0) this.accountUnflushed.delete(ak);
      else this.accountUnflushed.set(ak, left);
      const acct = this.accountCounts.get(r.sub);
      if (acct && acct.day === r.day) acct.base += r.n;
    }
  }

  private async lookupToken(hash: string, now: number): Promise<TokenEntry | "error"> {
    const cached = this.tokens.get(hash);
    let check: TokenCheck;
    try {
      check = await this.env.ACCOUNTS.getByName(ACCOUNTS_INSTANCE).checkToken(hash);
    } catch (e) {
      log("token_lookup_failed", { name: this.name, error: String(e) });
      return "error";
    }
    if (this.tokens.size >= MAX_TOKEN_ENTRIES) {
      for (const [k, v] of this.tokens) if (now - v.fetchedAt >= TOKEN_CACHE_MS) this.tokens.delete(k);
      if (this.tokens.size >= MAX_TOKEN_ENTRIES) {
        this.tokens.clear();
        this.accountCounts.clear();
      }
    }
    if (check.ok) {
      // Account-wide total of today (every token, flushed by every name).
      this.accountCounts.set(check.sub, { day: check.day, base: check.accountUsedToday });
    }
    const entry: TokenEntry = {
      fetchedAt: now,
      info: check.ok ? { id: check.id, tier: check.tier, sub: check.sub } : null,
      bucket: cached?.bucket ?? null,
    };
    this.tokens.set(hash, entry);
    return entry;
  }

  /**
   * Rate limits and quotas for one client request. Self-hosted name: fair
   * use only (per client IP and per name), any API key header is ignored.
   * Hosted API name: the API key's tier (per second here, per day from the
   * flushed totals plus the local count) and the name's total.
   */
  private async admit(request: Request, rk: string, api: boolean): Promise<Response | { quota: Quota | null }> {
    const now = Date.now();
    if (!api) {
      // Check the IP first so one noisy client does not drain the name's budget.
      if (!this.ipBucket(rk, now).take(now) || !this.nameBucket.take(now)) {
        return textResponse(429, "too many requests (fair-use limit)\n", { "retry-after": "1" });
      }
      return { quota: null };
    }
    const hash = request.headers.get(H_TOKEN);
    if (!hash || !/^[0-9a-f]{64}$/.test(hash)) {
      // The Worker always sets it on this name; never serve the API without a key.
      return apiErrorResponse(401, "api_key_required", `api.${this.env.BASE_DOMAIN} needs an API key`, {
        "www-authenticate": 'Bearer realm="quaxar"',
      });
    }
    const cached = this.tokens.get(hash);
    let entry: TokenEntry | "error";
    if (cached && now - cached.fetchedAt < TOKEN_CACHE_MS) {
      entry = cached;
    } else {
      let lookup = this.tokenLookups.get(hash);
      if (!lookup) {
        // A lookup costs an Accounts request: charge it to the client IP so
        // random tokens cannot flood Accounts.
        if (!this.ipBucket(rk, now).take(now)) {
          return apiErrorResponse(429, "rate_limited", "too many requests, slow down", { "retry-after": "1" });
        }
        lookup = this.lookupToken(hash, now).finally(() => this.tokenLookups.delete(hash));
        this.tokenLookups.set(hash, lookup);
      }
      entry = await lookup;
    }
    if (entry === "error") {
      return apiErrorResponse(503, "key_check_unavailable", "API key check unavailable, try again", { "retry-after": "5" });
    }
    if (entry.info === null) {
      return apiErrorResponse(
        401,
        "invalid_api_key",
        `invalid or revoked API key; manage your keys at https://${this.env.DASHBOARD_HOST}/keys`,
        { "www-authenticate": 'Bearer realm="quaxar"' },
      );
    }
    const today = utcDay(now);
    const { id, sub, tier } = entry.info;
    const acct = this.accountCounts.get(sub);
    const base = acct && acct.day === today ? acct.base : 0;
    const limits = TIER_LIMITS[tier];
    // The daily quota is per account: the total from Accounts (refetched
    // every 60 s) plus what this name counted and has not flushed yet.
    const used = base + (this.accountUnflushed.get(`${sub}|${today}`) ?? 0);
    if (used >= limits.perDay) {
      return apiErrorResponse(429, "daily_quota_exceeded", "daily request quota of your plan used up; it resets at 00:00 UTC", {
        "retry-after": String(secondsToUtcMidnight(now)),
        ...quotaHeaders({ limit: limits.perDay, remaining: 0 }),
      });
    }
    if (entry.bucket === null || entry.bucket.rate !== limits.rps) entry.bucket = new TokenBucket(limits.rps);
    if (!entry.bucket.take(now) || !this.nameBucket.take(now)) {
      return apiErrorResponse(429, "rate_limited", "requests per second of your plan exceeded", {
        "retry-after": "1",
        ...quotaHeaders({ limit: limits.perDay, remaining: limits.perDay - used }),
      });
    }
    const key = `${id}|${today}`;
    const first = this.unflushed.size === 0;
    const row = this.unflushed.get(key);
    if (row) row.n++;
    else this.unflushed.set(key, { id, sub, day: today, n: 1 });
    const ak = `${sub}|${today}`;
    this.accountUnflushed.set(ak, (this.accountUnflushed.get(ak) ?? 0) + 1);
    if (now - this.lastFlush >= USAGE_FLUSH_MS) this.ctx.waitUntil(this.flushUsage());
    else if (first) await this.scheduleAlarm();
    return { quota: { limit: limits.perDay, remaining: limits.perDay - used - 1 } };
  }

  private newStreamId(): number {
    const buf = new Uint32Array(1);
    for (;;) {
      crypto.getRandomValues(buf);
      const id = buf[0]!;
      if (this.pendingHttp.has(id) || this.pendingWs.has(id)) continue;
      if (this.ctx.getWebSockets(`s:${id}`).length > 0) continue;
      return id;
    }
  }

  private async relayHttp(request: Request): Promise<Response> {
    if (await this.isSuspended()) return textResponse(404, "not found\n");
    const api = await this.isApi();
    const node = await this.servingNode();
    if (!node) return api ? this.hostedApiOffline() : textResponse(502, "this node is offline\n");
    const ip = request.headers.get(H_IP) ?? "0.0.0.0";
    const gate = await this.admit(request, request.headers.get(H_RATE) || ip, api);
    if (gate instanceof Response) return gate;
    if (this.pendingHttp.size >= MAX_PENDING_HTTP) {
      return textResponse(429, "too many requests in flight\n", { "retry-after": "1" });
    }
    const body = new Uint8Array(await request.arrayBuffer());
    if (body.length > MAX_REQUEST_BODY) return textResponse(413, "request body too large\n");

    const id = this.newStreamId();
    const frame = {
      type: "request",
      id,
      method: request.headers.get(H_METHOD) ?? "GET",
      path: request.headers.get(H_PATH) ?? "/",
      headers: pickHeaders(request.headers, FORWARDED_REQUEST_HEADERS),
      client_ip: ip,
      body: bytesToBase64(body),
    };
    let timer = 0;
    const result = new Promise<ResponseFrame | null | "timeout">((resolve) => {
      this.pendingHttp.set(id, { resolve });
      timer = setTimeout(
        () => resolve("timeout"),
        this.timeoutMs(this.env.HTTP_TIMEOUT_MS, HTTP_TIMEOUT_MS),
      );
    });
    if (!safeSend(node.ws, JSON.stringify(frame))) {
      this.pendingHttp.delete(id);
      clearTimeout(timer);
      return textResponse(502, "this node is offline\n");
    }
    const r = await result;
    clearTimeout(timer);
    this.pendingHttp.delete(id);
    if (r === "timeout") return textResponse(504, "the node did not answer in time\n");
    if (r === null) return textResponse(502, "this node is offline\n");
    if (r.status < 200) return textResponse(502, "invalid response from the node\n");
    const nullBody = r.status === 204 || r.status === 205 || r.status === 304;
    const headers = buildResponseHeaders(r.headers);
    if (gate.quota) for (const [k, v] of Object.entries(quotaHeaders(gate.quota))) headers.set(k, v);
    return new Response(nullBody ? null : r.body, { status: r.status, headers });
  }

  private async relayWebSocket(request: Request): Promise<Response> {
    if (await this.isSuspended()) return textResponse(404, "not found\n");
    const api = await this.isApi();
    const node = await this.servingNode();
    if (!node) return api ? this.hostedApiOffline() : textResponse(502, "this node is offline\n");
    const ip = request.headers.get(H_IP) ?? "0.0.0.0";
    const gate = await this.admit(request, request.headers.get(H_RATE) || ip, api);
    if (gate instanceof Response) return gate;
    if (this.ctx.getWebSockets("client").length >= MAX_CLIENT_WEBSOCKETS) {
      return textResponse(429, "too many WebSocket connections\n", { "retry-after": "10" });
    }

    const id = this.newStreamId();
    const pair = new WebSocketPair();
    const [client, server] = [pair[0], pair[1]];
    this.ctx.acceptWebSocket(server, ["client", `s:${id}`]);
    const att: ClientAttachment = { kind: "client", id, state: "opening" };
    server.serializeAttachment(att);

    let timer = 0;
    const result = new Promise<WsOpenResult | "timeout">((resolve) => {
      this.pendingWs.set(id, { resolve });
      timer = setTimeout(
        () => resolve("timeout"),
        this.timeoutMs(this.env.WS_OPEN_TIMEOUT_MS, WS_OPEN_TIMEOUT_MS),
      );
    });
    const frame = {
      type: "ws_open",
      id,
      path: request.headers.get(H_PATH) ?? "/",
      headers: pickHeaders(request.headers, FORWARDED_WS_HEADERS),
      client_ip: ip,
    };
    if (!safeSend(node.ws, JSON.stringify(frame))) {
      this.pendingWs.delete(id);
      clearTimeout(timer);
      this.closeClient(server, att, 1011, "node offline");
      return textResponse(502, "this node is offline\n");
    }
    const r = await result;
    clearTimeout(timer);
    this.pendingWs.delete(id);
    if (r === "timeout" || !r.accept) {
      this.closeClient(server, att, 1011, "not accepted");
      if (r === "timeout") {
        // Tell the node to drop the stream if it accepts late.
        const n = this.node();
        if (n) safeSend(n.ws, JSON.stringify({ type: "ws_close", id, code: 1001 }));
        return textResponse(504, "the node did not answer in time\n");
      }
      return textResponse(r.status, r.status === 502 ? "this node is offline\n" : "WebSocket refused by the node\n");
    }
    return new Response(null, { status: 101, webSocket: client });
  }
}
