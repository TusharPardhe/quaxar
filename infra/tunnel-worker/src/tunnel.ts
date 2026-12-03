// Tunnel Durable Object: one per name (getByName(name)). Holds the node's
// control WebSocket and the client WebSockets with the Hibernation API, and
// relays client HTTP requests as `request` frames.
//
// State that survives hibernation: the per-socket attachments and the
// `owner`/`name`/`last_touch` storage keys. In-memory state (pending HTTP
// requests, pending ws_open waiters, rate-limit buckets) only exists while a
// client request is in flight, and an in-flight request keeps the object
// awake, so nothing that matters is lost to hibernation.

import { DurableObject } from "cloudflare:workers";
import {
  FORWARDED_REQUEST_HEADERS,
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
import { REGISTRY_INSTANCE, type ErrorCode } from "./registry";

/** Internal headers set by the Worker on requests to this object. */
export const H_OP = "x-quaxar-op";
export const H_NAME = "x-quaxar-name";
export const H_IP = "x-quaxar-ip";
export const H_KEY = "x-quaxar-key";
export const H_REQUESTED = "x-quaxar-requested";
export const H_METHOD = "x-quaxar-method";
export const H_PATH = "x-quaxar-path";

export const NAME_RPS = 50;
export const IP_RPS = 20;
export const MAX_CLIENT_WEBSOCKETS = 200;
/** In-flight HTTP requests per name (the node caps streams at 256). */
export const MAX_PENDING_HTTP = 256;
/** Unauthenticated control connections waiting for a hello. */
export const MAX_PENDING_CONTROL = 32;
const TOUCH_INTERVAL_MS = 24 * 60 * 60 * 1000;
const MAX_IP_BUCKETS = 10_000;

type ControlState = "pending" | "verifying" | "ready" | "closed";

interface ControlAttachment {
  kind: "control";
  state: ControlState;
  nonce: string;
  deadline: number;
  ip: string;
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
  constructor(private readonly rate: number) {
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
    const waiting = this.controlSockets().filter(
      (c) => c.att.state === "pending" || c.att.state === "verifying",
    ).length;
    if (waiting >= MAX_PENDING_CONTROL) {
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
      ip: request.headers.get(H_IP) ?? "0.0.0.0",
      queryKey: request.headers.get(H_KEY) || null,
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

    const registry = this.env.REGISTRY.getByName(REGISTRY_INSTANCE);
    const res = await registry.claim({ key, requested, target: name, ip: att.ip });
    // The socket may have closed or timed out while we awaited.
    const now = ws.deserializeAttachment() as ControlAttachment | null;
    if (!now || now.state !== "verifying") return;
    if (!res.ok) return this.fail(ws, att, res.code, res.message);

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
    if (this.node()) {
      const ping = this.pingIntervalMs();
      if (ping > 0) next = Math.min(next, now + ping);
      const lastTouch = (await this.ctx.storage.get<number>("last_touch")) ?? now;
      next = Math.min(next, lastTouch + TOUCH_INTERVAL_MS);
    }
    if (next === Infinity) await this.ctx.storage.deleteAlarm();
    else await this.ctx.storage.setAlarm(Math.max(next, now + 1));
  }

  override async alarm(): Promise<void> {
    const now = Date.now();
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

  private rateLimited(ip: string): Response | null {
    const now = Date.now();
    let b = this.ipBuckets.get(ip);
    if (!b) {
      if (this.ipBuckets.size >= MAX_IP_BUCKETS) {
        for (const [k, v] of this.ipBuckets) if (v.idle(now)) this.ipBuckets.delete(k);
        if (this.ipBuckets.size >= MAX_IP_BUCKETS) this.ipBuckets.clear();
      }
      b = new TokenBucket(IP_RPS);
      this.ipBuckets.set(ip, b);
    }
    // Check the IP first so one noisy client does not drain the name's budget.
    if (!b.take(now) || !this.nameBucket.take(now)) {
      return textResponse(429, "too many requests\n", { "retry-after": "1" });
    }
    return null;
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
    const node = this.node();
    if (!node) return textResponse(502, "this node is offline\n");
    const ip = request.headers.get(H_IP) ?? "0.0.0.0";
    const limited = this.rateLimited(ip);
    if (limited) return limited;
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
    return new Response(nullBody ? null : r.body, {
      status: r.status,
      headers: buildResponseHeaders(r.headers),
    });
  }

  private async relayWebSocket(request: Request): Promise<Response> {
    const node = this.node();
    if (!node) return textResponse(502, "this node is offline\n");
    const ip = request.headers.get(H_IP) ?? "0.0.0.0";
    const limited = this.rateLimited(ip);
    if (limited) return limited;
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
