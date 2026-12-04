import { env, exports } from "cloudflare:workers";
import { runInDurableObject } from "cloudflare:test";
import { ACCOUNTS_INSTANCE } from "../src/accounts";
import { bytesToBase64Url, signedMessage } from "../src/protocol";

export type Frame = Record<string, unknown> & { type?: string };

let ipCounter = 1;
/** A fresh documentation-range IP per call so Registry limits do not leak between tests. */
export function freshIp(): string {
  const n = ipCounter++;
  return `198.51.${(n >> 8) & 255}.${n & 255}`;
}

let nameCounter = 0;
export function freshName(prefix = "node"): string {
  nameCounter++;
  return `${prefix}-${Date.now().toString(36)}-${nameCounter}`;
}

export interface Keypair {
  publicKey: string;
  privateKey: CryptoKey;
}

export async function newKeypair(): Promise<Keypair> {
  const kp = (await crypto.subtle.generateKey({ name: "Ed25519" }, true, [
    "sign",
    "verify",
  ])) as CryptoKeyPair;
  const raw = (await crypto.subtle.exportKey("raw", kp.publicKey)) as ArrayBuffer;
  return { publicKey: bytesToBase64Url(new Uint8Array(raw)), privateKey: kp.privateKey };
}

export async function sign(kp: Keypair, nonce: string, name: string | null): Promise<string> {
  const sig = await crypto.subtle.sign({ name: "Ed25519" }, kp.privateKey, signedMessage(nonce, name));
  return bytesToBase64Url(new Uint8Array(sig));
}

export const accountsStub = () => env.ACCOUNTS.getByName(ACCOUNTS_INSTANCE);

let subCounter = 0;
export function freshSub(): string {
  subCounter++;
  return `test-sub-${Date.now().toString(36)}-${subCounter}`;
}

/**
 * Links a key to an account directly in the Accounts DO (the full device
 * flow is tested in link.spec.ts). Creates the account if needed.
 */
export async function linkKey(kp: Keypair | string, sub = freshSub(), email = `${sub}@example.com`): Promise<string> {
  const key = typeof kp === "string" ? kp : kp.publicKey;
  await runInDurableObject(accountsStub(), (_i, state) => {
    const now = Date.now();
    state.storage.sql.exec(
      `INSERT OR IGNORE INTO users (sub, email, email_verified, name, picture, created_at, last_login)
       VALUES (?, ?, 1, ?, NULL, ?, ?)`,
      sub,
      email,
      "Test User",
      now,
      now,
    );
    state.storage.sql.exec(
      "INSERT OR REPLACE INTO linked_keys (pubkey, sub, linked_at) VALUES (?, ?, ?)",
      key,
      sub,
      now,
    );
  });
  return sub;
}

export function fetchWorker(url: string, init?: RequestInit): Promise<Response> {
  return exports.default.fetch(url, init);
}

/** One side of a WebSocket with an awaitable message queue. */
export class Peer {
  private readonly queue: (string | ArrayBuffer)[] = [];
  private waiters: ((m: string | ArrayBuffer) => void)[] = [];
  readonly closed: Promise<{ code: number; reason: string }>;

  constructor(readonly ws: WebSocket) {
    ws.accept();
    ws.addEventListener("message", (e) => {
      const w = this.waiters.shift();
      if (w) w(e.data);
      else this.queue.push(e.data);
    });
    this.closed = new Promise((resolve) => {
      ws.addEventListener("close", (e) => resolve({ code: e.code, reason: e.reason }));
    });
  }

  nextRaw(timeoutMs = 3000): Promise<string | ArrayBuffer> {
    const m = this.queue.shift();
    if (m !== undefined) return Promise.resolve(m);
    return new Promise((resolve, reject) => {
      const t = setTimeout(() => {
        this.waiters = this.waiters.filter((w) => w !== done);
        reject(new Error("timed out waiting for a message"));
      }, timeoutMs);
      const done = (msg: string | ArrayBuffer) => {
        clearTimeout(t);
        resolve(msg);
      };
      this.waiters.push(done);
    });
  }

  async next(timeoutMs = 3000): Promise<Frame> {
    const m = await this.nextRaw(timeoutMs);
    if (typeof m !== "string") throw new Error("binary message");
    return JSON.parse(m) as Frame;
  }

  /** Next frame of the given type, skipping pings. */
  async nextOf(type: string, timeoutMs = 3000): Promise<Frame> {
    for (;;) {
      const f = await this.next(timeoutMs);
      if (f.type === type) return f;
      if (f.type !== "ping") throw new Error(`expected ${type}, got ${JSON.stringify(f)}`);
    }
  }

  /** Resolves true if nothing arrives within `ms`. */
  async silentFor(ms: number): Promise<boolean> {
    try {
      await this.nextRaw(ms);
      return false;
    } catch {
      return true;
    }
  }

  send(f: unknown): void {
    this.ws.send(typeof f === "string" ? f : JSON.stringify(f));
  }
}

const autoLinked = new Set<string>();

export interface ConnectOptions {
  name?: string | null;
  ip?: string;
  /** Put ?key= in the URL (default true). */
  keyInUrl?: boolean;
  /**
   * Custom names need a linked account. By default a key that asks for a
   * custom name is linked to a fresh account first; `false` skips that.
   */
  link?: boolean;
}

/** Opens the control WebSocket and returns the peer plus the challenge nonce. */
export async function openControl(
  kp: Keypair,
  opts: ConnectOptions = {},
): Promise<{ peer: Peer; nonce: string | null; first: Frame }> {
  const q = new URLSearchParams();
  if (opts.keyInUrl !== false) q.set("key", kp.publicKey);
  if (opts.name) q.set("name", opts.name);
  if (opts.name && opts.link !== false && !autoLinked.has(kp.publicKey)) {
    autoLinked.add(kp.publicKey);
    await linkKey(kp);
  }
  const res = await fetchWorker(`https://tunnel.quaxar.xyz/v1/connect?${q}`, {
    headers: { upgrade: "websocket", "cf-connecting-ip": opts.ip ?? freshIp() },
  });
  if (res.status !== 101 || !res.webSocket) throw new Error(`connect failed: ${res.status}`);
  const peer = new Peer(res.webSocket);
  const first = await peer.next();
  return { peer, nonce: first.type === "challenge" ? (first.nonce as string) : null, first };
}

/** Full handshake. Returns the peer and the `ready` or `error` frame. */
export async function connectNode(
  kp: Keypair,
  opts: ConnectOptions = {},
): Promise<{ peer: Peer; reply: Frame }> {
  const { peer, nonce, first } = await openControl(kp, opts);
  if (nonce === null) return { peer, reply: first };
  const name = opts.name ?? null;
  peer.send({
    type: "hello",
    version: 1,
    public_key: kp.publicKey,
    name,
    signature: await sign(kp, nonce, name),
  });
  return { peer, reply: await peer.next() };
}

/** Connects and asserts `ready`. */
export async function readyNode(
  kp: Keypair,
  opts: ConnectOptions = {},
): Promise<{ peer: Peer; name: string }> {
  const { peer, reply } = await connectNode(kp, opts);
  if (reply.type !== "ready") throw new Error(`not ready: ${JSON.stringify(reply)}`);
  return { peer, name: reply.name as string };
}

/**
 * The test-only operator key listed in OPERATOR_KEYS (vitest.config.ts):
 * the only key that may claim the hosted API name "api" in the tests.
 */
const OPERATOR_PKCS8 = "MC4CAQAwBQYDK2VwBCIEID50JZF952FBFMftUfrkOArWsfzRBYpVhUc4k9xg34zr";
export const OPERATOR_PUBLIC_KEY = "Q97Eyo1XVR-LjML7GZUD7VkX4wn4W0z7YjkpC9JJW3Q";
export const API_BASE = "https://api.quaxar.xyz";

export async function operatorKeypair(): Promise<Keypair> {
  const der = Uint8Array.from(atob(OPERATOR_PKCS8), (ch) => ch.charCodeAt(0));
  const privateKey = await crypto.subtle.importKey("pkcs8", der, { name: "Ed25519" }, false, ["sign"]);
  return { publicKey: OPERATOR_PUBLIC_KEY, privateKey };
}

/**
 * Connects the operator node under "api" (serving api.quaxar.xyz). A newer
 * connection replaces an older one, so each test can call this afresh.
 */
export async function apiNode(): Promise<{ peer: Peer; base: string }> {
  const { peer, name } = await readyNode(await operatorKeypair(), { name: "api", link: false });
  if (name !== "api") throw new Error(`operator node got ${name}`);
  return { peer, base: API_BASE };
}

export function b64(s: string): string {
  return btoa(s);
}

// ------------------------------------------------------------ device linking


export async function signText(kp: Keypair, text: string): Promise<string> {
  const sig = await crypto.subtle.sign({ name: "Ed25519" }, kp.privateKey, new TextEncoder().encode(text));
  return bytesToBase64Url(new Uint8Array(sig));
}

export async function signedBody(kp: Keypair, context: string, ts = Math.floor(Date.now() / 1000)) {
  return { public_key: kp.publicKey, timestamp: ts, signature: await signText(kp, `${context}:${kp.publicKey}:${ts}`) };
}

export function postJson(path: string, body: unknown, ip = freshIp()): Promise<Response> {
  return fetchWorker(`https://tunnel.quaxar.xyz${path}`, {
    method: "POST",
    headers: { "content-type": "application/json", "cf-connecting-ip": ip },
    body: JSON.stringify(body),
  });
}

export interface LinkStarted {
  link_code: string;
  user_code: string;
  url: string;
  expires_in: number;
  interval: number;
}

export async function linkStart(kp: Keypair, ip?: string): Promise<LinkStarted> {
  const res = await postJson("/v1/link/start", await signedBody(kp, "quaxar-link-v1"), ip);
  if (res.status !== 200) throw new Error(`start ${res.status}: ${await res.text()}`);
  return (await res.json()) as LinkStarted;
}

