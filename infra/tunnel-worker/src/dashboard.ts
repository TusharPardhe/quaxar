// dashboard.<base>: Google sign-in, linked nodes (self-hosting, free), API
// keys, usage and plans of the hosted API (api.<base>, paid tiers), link
// approval, admin. Server-rendered HTML, no inline script or style.
//
// UI text says "API key"; the code, routes of the forms and the `qx_` format
// keep the older name "token".
//
// Rules applied to every request:
// - Responses carry DASHBOARD_HEADERS and `Cache-Control: no-store`.
// - Every state change is a POST with a same-origin `Origin`, a session, and
//   a CSRF token = HMAC(SESSION_SECRET, "csrf:" + session id).
// - Redirects only go to fixed paths (plus a validated link user code).
// - Admin = signed in, email in ADMIN_EMAILS, email_verified; checked on
//   every admin GET and POST.

import {
  ACCOUNTS_INSTANCE,
  REASON_MAX,
  USER_CODE_RE,
  type LinkLookup,
  type SessionUser,
} from "./accounts";
import { hmac, newApiToken, randomId, safeEqual, sha256Hex } from "./crypto";
import {
  DASHBOARD_HEADERS,
  formatDate,
  formatNumber,
  formatTime,
  html,
  page,
  raw,
  type Html,
  type NavUser,
} from "./html";
import { detachAndEvict } from "./link";
import {
  AVATAR_PREFIX,
  OAUTH_COOKIE,
  OAUTH_TTL_S,
  OidcError,
  exchangeCode,
  oidcConfig,
  readOAuthState,
  startLogin,
  verifyIdToken,
  type OidcConfig,
} from "./oidc";
import { isPublicKey, readBounded } from "./protocol";
import { API_NAME } from "./names";
import { REGISTRY_INSTANCE } from "./registry";
import { COMPARED_ON, PRICE_POINTS, SOURCES, differences, formatRps, type OtherPlan } from "./compare";
import { IP_RPS, MAX_CLIENT_WEBSOCKETS, MAX_PENDING_HTTP, NAME_RPS } from "./tunnel";
import {
  LINKED_KEYS_PER_ACCOUNT,
  MAX_CUSTOM_NAMES_OVERRIDE,
  TIERS,
  TIER_LIMITS,
  customNamesLimit,
  isTier,
  perMonth,
  utcDay,
  type Tier,
} from "./tiers";

export const SESSION_COOKIE = "__Host-qx_session";
const SESSION_MAX_AGE_S = 30 * 24 * 3600;
const SESSION_ID_RE = /^[A-Za-z0-9_-]{43}$/;
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const MAX_FORM = 16 * 1024;

/** Static files served from the assets binding (allow-list). */
const ASSET_FILES: ReadonlySet<string> = new Set([
  "dashboard.css",
  "dashboard.js",
  "logo-120.png",
  "logo-512.png",
  "quaxar-mark.webp",
  "google-g.svg",
  "favicon.ico",
  "favicon-16.png",
  "favicon-32.png",
  "apple-touch-icon.png",
  "icon-192.png",
  "icon-512.png",
  "site.webmanifest",
  "DepartureMono-Regular.woff2",
]);

// ------------------------------------------------------------- helpers

function headers(extra: Record<string, string> = {}): Headers {
  const h = new Headers(DASHBOARD_HEADERS);
  h.set("cache-control", "no-store");
  for (const [k, v] of Object.entries(extra)) h.set(k, v);
  return h;
}

function htmlResponse(status: number, body: Html, cookies: string[] = []): Response {
  const h = headers({ "content-type": "text/html; charset=utf-8" });
  for (const c of cookies) h.append("set-cookie", c);
  return new Response(body.value, { status, headers: h });
}

/** 303 to a fixed path on this host. */
function redirect(path: string, cookies: string[] = []): Response {
  const h = headers({ location: path });
  for (const c of cookies) h.append("set-cookie", c);
  return new Response(null, { status: 303, headers: h });
}

function cookie(name: string, value: string, maxAge: number): string {
  return `${name}=${value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=${maxAge}`;
}

function clearCookie(name: string): string {
  return `${name}=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0`;
}

export function readCookie(request: Request, name: string): string | null {
  const raw = request.headers.get("cookie");
  if (!raw) return null;
  for (const part of raw.split(";")) {
    const eq = part.indexOf("=");
    if (eq < 0) continue;
    if (part.slice(0, eq).trim() === name) return part.slice(eq + 1).trim();
  }
  return null;
}

export function parseAdminEmails(raw: string | undefined): Set<string> {
  const out = new Set<string>();
  for (const p of (raw ?? "").split(",")) {
    const e = p.trim().toLowerCase();
    if (e) out.add(e);
  }
  return out;
}

export function isAdmin(user: SessionUser | null, env: Env): boolean {
  if (!user || !user.emailVerified) return false;
  return parseAdminEmails(env.ADMIN_EMAILS).has(user.email.toLowerCase());
}

/** Normalizes a typed user code ("abcd efgh" -> "ABCD-EFGH"); null if invalid. */
export function normalizeUserCode(input: string | null): string | null {
  if (input === null) return null;
  const letters = input.toUpperCase().replace(/[\s-]/g, "");
  if (letters.length !== 8) return null;
  const code = `${letters.slice(0, 4)}-${letters.slice(4)}`;
  return USER_CODE_RE.test(code) ? code : null;
}

function fingerprint(key: string): string {
  return key.slice(0, 8);
}

interface Ctx {
  request: Request;
  url: URL;
  env: Env;
  cfg: OidcConfig;
  user: SessionUser | null;
  sessionId: string | null;
  sessionHash: string | null;
  csrf: string;
}

function nav(c: Ctx): NavUser | null {
  if (!c.user) return null;
  const picture = c.user.picture && c.user.picture.startsWith(AVATAR_PREFIX) ? c.user.picture : null;
  return { name: c.user.name, email: c.user.email, picture, admin: isAdmin(c.user, c.env) };
}

interface ViewOptions {
  /** Eyebrow above the tabs (default "Dashboard"). */
  kicker?: string;
  cookies?: string[];
}

function view(c: Ctx, status: number, title: string, current: string, body: Html, o: ViewOptions = {}) {
  return htmlResponse(status, page({ title, user: nav(c), current, kicker: o.kicker, body }), o.cookies ?? []);
}

/** Short page for errors and confirmations (the eyebrow comes from the page). */
function notice(title: string, body: Html | string, action: Html | string = ""): Html {
  return html`<section class="notice">
      <h1>${title}</h1>
      <p class="lede">${body}</p>
      ${action ? html`<p class="action-row">${action}</p>` : ""}
    </section>`;
}

function messagePage(c: Ctx, status: number, title: string, message: string, back = "/"): Response {
  return view(c, status, title, "", notice(title, message, html`<a class="action-link" href="${back}">Back</a>`), {
    kicker: `Error ${status}`,
  });
}

function csrfField(c: Ctx): Html {
  return html`<input type="hidden" name="csrf" value="${c.csrf}">`;
}

function pageHead(title: Html | string, lede: Html | string = ""): Html {
  return html`<header class="page-head">
      <h1>${title}</h1>
      ${lede ? html`<p class="lede">${lede}</p>` : ""}
    </header>`;
}

/** An email address that wraps before "@" and "." instead of mid-word. */
function email(address: string): Html {
  const parts = address.split(/(?=[@.])/);
  return html`<span class="email">${parts.map((p, i) => (i === 0 ? p : html`<wbr>${p}`))}</span>`;
}

/** Section heading in the site's "01 / Title" style. */
function sectionTitle(id: string, n: number, title: string): Html {
  return html`<h2 class="section-title" id="${id}"><span class="section-num" aria-hidden="true">${String(n).padStart(2, "0")} /</span> ${title}</h2>`;
}

/** Google's sign-in button: white, official "G" mark, plain label. */
function googleButton(href: string): Html {
  return html`<a class="btn-google" href="${href}"><img src="/assets/google-g.svg" alt="" width="18" height="18"><span>Sign in with Google</span></a>`;
}

/**
 * A destructive POST behind a disclosure: the first click opens a short
 * confirmation, the second submits. Works without JavaScript.
 */
function confirmAction(
  c: Ctx,
  o: { label: string; subject: string; question: Html | string; action: string; fields: Html; submit: string; danger?: boolean },
): Html {
  return html`<details class="confirm">
      <summary class="btn-quiet">${o.label}<span class="sr-only"> ${o.subject}</span></summary>
      <div class="confirm-panel">
        <p>${o.question}</p>
        <form method="post" action="${o.action}">${csrfField(c)}${o.fields}
          <button type="submit" class="${o.danger === false ? "btn-secondary" : "btn-danger"} btn-small">${o.submit}</button></form>
      </div>
    </details>`;
}

const accounts = (env: Env) => env.ACCOUNTS.getByName(ACCOUNTS_INSTANCE);
const registry = (env: Env) => env.REGISTRY.getByName(REGISTRY_INSTANCE);

// ------------------------------------------------------------- the model
//
// Self-hosting is free: a node on your own machine, its public URL
// <name>.<base>, custom names with sign-in. The hosted API (api.<base>) is
// the only thing with API keys, tiers and prices.

const EARLY_ACCESS =
  "Early access: the hosted API opens once our first API node is online. Until then, run your own node for free.";

/** True while an operator node serves api.<base> (Tunnel(API_NAME) online). */
async function hostedApiLive(env: Env): Promise<boolean> {
  try {
    return (await env.TUNNEL.getByName(API_NAME).status()).online;
  } catch {
    return false;
  }
}

function apiStatus(live: boolean): Html {
  return live
    ? html`<span class="status status-online">Live</span>`
    : html`<span class="status status-pending">Not live yet</span>`;
}

function apiHost(env: Env): string {
  return `api.${env.BASE_DOMAIN}`;
}

/** The fair-use limits of a self-hosted public URL, as a list. */
function fairUseList(): Html {
  return html`<ul class="fair-use">
      <li><span class="fair-num">${formatNumber(NAME_RPS)}</span> requests a second per name</li>
      <li><span class="fair-num">${formatNumber(MAX_CLIENT_WEBSOCKETS)}</span> open WebSockets per name</li>
      <li><span class="fair-num">${formatNumber(MAX_PENDING_HTTP)}</span> requests in flight per name</li>
      <li><span class="fair-num">${formatNumber(IP_RPS)}</span> requests a second per visitor IP per name</li>
    </ul>`;
}

/** The label row of a self-host / hosted card. */
function offerLabel(label: string, mark: Html): Html {
  return html`<p class="offer-label"><span>${label}</span>${mark}</p>`;
}

const FREE_BADGE = raw('<span class="badge-free">Free forever</span>');

interface NodeSummary {
  keys: { pubkey: string; linkedAt: number }[];
  rows: Html[];
  online: number;
  custom: number;
  customLimit: number;
}

/** Linked nodes of the signed-in account with their names and live status. */
async function loadNodes(c: Ctx): Promise<NodeSummary> {
  const user = c.user!;
  const keys = await accounts(c.env).linkedKeys(user.sub);
  const names = await registry(c.env).namesForKeys(keys.map((k) => k.pubkey));
  const byKey = new Map(names.map((n) => [n.key, n]));
  const rows: Html[] = [];
  let online = 0;
  for (const k of keys) {
    const n = byKey.get(k.pubkey);
    let up = false;
    if (n) {
      try {
        up = (await c.env.TUNNEL.getByName(n.name).status()).online;
      } catch {
        up = false;
      }
    }
    if (up) online++;
    const fp = fingerprint(k.pubkey);
    rows.push(html`<tr>
      <td data-label="Public URL">${n
        ? html`<a class="host" href="https://${n.name}.${c.env.BASE_DOMAIN}">${n.name}<span class="host-base">.${c.env.BASE_DOMAIN}</span></a> <span class="tag">${n.custom ? "custom" : "random"}</span>`
        : html`<span class="muted">No name yet</span>`}</td>
      <td data-label="Key"><code class="fp">${fp}</code></td>
      <td data-label="Status">${n
        ? html`<span class="status ${up ? "status-online" : "status-offline"}">${up ? "online" : "offline"}</span>`
        : html`<span class="status status-offline">no tunnel</span>`}</td>
      <td data-label="Linked" class="time">${formatTime(k.linkedAt)}</td>
      <td class="actions">${confirmAction(c, {
        label: "Unlink",
        subject: `node ${fp}`,
        question: html`Unlink <code>${fp}</code>? The node is disconnected and loses its custom name.`,
        action: "/nodes/unlink",
        fields: html`<input type="hidden" name="key" value="${k.pubkey}">`,
        submit: "Unlink node",
      })}</td>
    </tr>`);
  }
  return {
    keys,
    rows,
    online,
    custom: names.filter((n) => n.custom).length,
    customLimit: customNamesLimit(user.customNamesLimit),
  };
}

/** Hosted API requests of the account today (all keys). */
async function usedToday(c: Ctx): Promise<number> {
  const today = utcDay(Date.now());
  return (await accounts(c.env).usage(c.user!.sub))
    .filter((r) => r.day === today)
    .reduce((a, r) => a + r.count, 0);
}

// ------------------------------------------------------------- entry

export async function handleDashboard(request: Request, url: URL, env: Env): Promise<Response> {
  const path = url.pathname;
  const method = request.method;

  if (path.startsWith("/assets/")) return serveAsset(request, path.slice("/assets/".length), env);
  if (path === "/favicon.ico") return serveAsset(request, "favicon.ico", env);
  if (method !== "GET" && method !== "HEAD" && method !== "POST") {
    return new Response("method not allowed\n", { status: 405, headers: headers({ allow: "GET, POST" }) });
  }
  if (path === "/privacy" || path === "/terms") {
    const body = path === "/privacy" ? privacyBody(env) : termsBody(env);
    const title = path === "/privacy" ? "Privacy" : "Terms";
    return htmlResponse(200, page({ title, user: null, kicker: title, body }));
  }

  const cfg = oidcConfig(env);
  if (cfg === null) {
    return htmlResponse(
      503,
      page({
        title: "Sign-in is not configured",
        user: null,
        kicker: "Error 503",
        body: notice(
          "Sign-in is not configured",
          "The dashboard needs its Google sign-in settings before anyone can use it. Random public URLs keep working without an account.",
          html`<a class="action-link" href="https://quaxar.xyz/">quaxar.xyz</a>`,
        ),
      }),
    );
  }

  // Session (optional).
  let user: SessionUser | null = null;
  let sessionId = readCookie(request, SESSION_COOKIE);
  let sessionHash: string | null = null;
  if (sessionId !== null && SESSION_ID_RE.test(sessionId)) {
    sessionHash = await sha256Hex(sessionId);
    user = await accounts(env).getSession(sessionHash);
  }
  if (user === null) {
    sessionId = null;
    sessionHash = null;
  }
  const csrf = sessionId ? await hmac(cfg.sessionSecret, `csrf:${sessionId}`) : "";
  const c: Ctx = { request, url, env, cfg, user, sessionId, sessionHash, csrf };

  if (method === "POST") return handlePost(c, path);

  switch (path) {
    case "/":
      return user ? overview(c) : signInPage(c, "");
    case "/login":
      return signInPage(c, "");
    case "/auth/start":
      return authStart(c);
    case "/auth/callback":
      return authCallback(c);
    case "/link":
      return linkPage(c);
    case "/nodes":
      return user ? nodesPage(c) : redirect("/");
    case "/keys":
      return user ? tokensPage(c, null) : redirect("/");
    case "/usage":
      return user ? usagePage(c) : redirect("/");
    case "/pricing":
      return user ? planPage(c, null) : redirect("/");
    // Old addresses of API keys and Pricing.
    case "/tokens":
      return redirect("/keys");
    case "/plan":
      return redirect("/pricing");
    case "/settings":
      return user ? settingsPage(c) : redirect("/");
    case "/settings/admin":
      return adminPage(c);
    case "/admin":
      // Old address: the same checks, then the page inside Settings.
      if (!user) return redirect("/");
      if (!isAdmin(user, env)) return forbidden(c);
      return redirect("/settings/admin");
    default:
      return messagePage(c, 404, "Not found", "There is no page at this address.");
  }
}

async function serveAsset(request: Request, file: string, env: Env): Promise<Response> {
  if ((request.method !== "GET" && request.method !== "HEAD") || !ASSET_FILES.has(file)) {
    return new Response("not found\n", { status: 404, headers: headers() });
  }
  const res = await env.ASSETS.fetch(new Request(`https://assets.local/${file}`, { method: request.method }));
  const h = new Headers(res.headers);
  for (const [k, v] of Object.entries(DASHBOARD_HEADERS)) h.set(k, v);
  h.set("cache-control", "public, max-age=3600");
  return new Response(res.body, { status: res.status, headers: h });
}

// ------------------------------------------------------------- sign in

function signInPage(c: Ctx, next: string): Promise<Response> {
  const href = next ? `/auth/start?next=${next}` : "/auth/start";
  const base = c.env.BASE_DOMAIN;
  return hostedApiLive(c.env).then((live) =>
    view(
      c,
      200,
      "Sign in",
      "/",
      html`<section class="signin">
      <header class="page-head">
        <h1>Run a node for free, or use ours.</h1>
        <p class="lede">quaxar is open source. Your own node and its public URL cost nothing. The hosted API is for people who would rather not run a node.</p>
      </header>
      <div class="offers">
        <section class="offer" aria-labelledby="offer-self">
          ${offerLabel("Self-host", FREE_BADGE)}
          <h2 class="offer-title" id="offer-self">Run your own node</h2>
          <ul class="offer-list">
            <li>quaxar on your own machine, with every method of the node.</li>
            <li>A public URL like <code>my-node.${base}</code> through our relay. Random names need no account.</li>
            <li>Custom names with Google sign-in, ${formatNumber(customNamesLimit(null))} per account, first come first served.</li>
          </ul>
          <pre><code>quaxar public-url start</code></pre>
          <p class="offer-actions"><a class="action-link" href="https://quaxar.xyz/run">How to run a node</a></p>
        </section>
        <section class="offer" aria-labelledby="offer-hosted">
          ${offerLabel("Hosted", apiStatus(live))}
          <h2 class="offer-title" id="offer-hosted">Hosted API</h2>
          <ul class="offer-list">
            <li>JSON-RPC and WebSocket at <code>${apiHost(c.env)}</code>, run by us. No node needed.</li>
            <li>A free API key with ${formatNumber(TIER_LIMITS.free.perDay)} requests a day.</li>
            <li>Paid plans from $${TIER_LIMITS.standard.priceUsd} a month for more.</li>
          </ul>
          ${live ? "" : html`<p class="offer-note">${EARLY_ACCESS}</p>`}
          <p class="offer-actions"><a class="action-link" href="https://quaxar.xyz/pricing">See plans</a></p>
        </section>
      </div>
      <section class="section signin-panel" aria-labelledby="signin-title">
        ${sectionTitle("signin-title", 1, "Sign in")}
        <div class="split">
          <div>
            <p class="split-copy">Sign in to claim custom names, link your nodes and create API keys for the hosted API. Random names need no account.</p>
            <p class="signin-action">${googleButton(href)}</p>
            <p class="fine">We only ask Google for your name, email address and profile picture.
            See the <a href="/privacy">privacy notice</a>.</p>
          </div>
          <ol class="steps" aria-label="How linking a node works">
            <li><span class="step-num" aria-hidden="true">01</span><div><strong>Run the CLI</strong><p>On your node, run <code>quaxar public-url login</code>.</p></div></li>
            <li><span class="step-num" aria-hidden="true">02</span><div><strong>Sign in</strong><p>Open the link it prints and sign in with Google.</p></div></li>
            <li><span class="step-num" aria-hidden="true">03</span><div><strong>Approve</strong><p>Check the code and key fingerprint, then approve.</p></div></li>
          </ol>
        </div>
      </section>
    </section>`,
    ),
  );
}

function authStart(c: Ctx): Promise<Response> | Response {
  const next = normalizeUserCode(c.url.searchParams.get("next")) ?? "";
  return startLogin(c.cfg, next).then(({ location, cookie: value }) => {
    const h = headers({ location });
    h.append("set-cookie", cookie(OAUTH_COOKIE, value, OAUTH_TTL_S));
    return new Response(null, { status: 302, headers: h });
  });
}

async function authCallback(c: Ctx): Promise<Response> {
  const clear = clearCookie(OAUTH_COOKIE);
  const fail = (msg: string) =>
    view(c, 400, "Sign-in failed", "", notice("Sign-in failed", msg, googleButton("/auth/start")), {
      kicker: "Sign in",
      cookies: [clear],
    });
  const st = await readOAuthState(c.cfg, readCookie(c.request, OAUTH_COOKIE));
  const p = c.url.searchParams;
  if (p.get("error")) return fail("Google did not complete the sign-in.");
  const state = p.get("state");
  const code = p.get("code");
  if (st === null || state === null || code === null || code.length > 2048 || !safeEqual(state, st.state)) {
    return fail("The sign-in request expired or did not come from this browser.");
  }
  let profile;
  try {
    const idToken = await exchangeCode(c.cfg, code, st.verifier);
    profile = await verifyIdToken(c.cfg, idToken, st.nonce);
  } catch (e) {
    console.log(JSON.stringify({ event: "oidc_rejected", reason: e instanceof OidcError ? e.message : "error" }));
    return fail("Google's answer could not be verified.");
  }
  if (c.sessionHash) await accounts(c.env).logout(c.sessionHash);
  const sessionId = randomId(32);
  await accounts(c.env).login(profile, await sha256Hex(sessionId));
  const target = st.next && USER_CODE_RE.test(st.next) ? `/link?code=${st.next}` : "/";
  return redirect(target, [clear, cookie(SESSION_COOKIE, sessionId, SESSION_MAX_AGE_S)]);
}

// ------------------------------------------------------------- POST

async function readForm(request: Request): Promise<URLSearchParams | null> {
  const type = (request.headers.get("content-type") ?? "").split(";")[0]!.trim().toLowerCase();
  if (type !== "application/x-www-form-urlencoded") return null;
  if (Number(request.headers.get("content-length") ?? "0") > MAX_FORM) return null;
  const body = await readBounded(request.body, MAX_FORM);
  if (body === null) return null;
  return new URLSearchParams(new TextDecoder().decode(body));
}

async function handlePost(c: Ctx, path: string): Promise<Response> {
  // Same-origin only: browsers send Origin on every form POST.
  const origin = c.request.headers.get("origin");
  const site = c.request.headers.get("sec-fetch-site");
  if (origin !== `https://${c.cfg.dashboardHost}` || (site !== null && site !== "same-origin")) {
    return messagePage(c, 403, "Forbidden", "This request did not come from the dashboard.");
  }
  const form = await readForm(c.request);
  if (form === null) return messagePage(c, 400, "Bad request", "The form could not be read.");
  if (!c.user || !c.sessionHash) return redirect("/");
  const token = form.get("csrf") ?? "";
  if (!c.csrf || !safeEqual(token, c.csrf)) {
    return messagePage(c, 403, "Forbidden", "The form expired. Reload the page and try again.");
  }
  const user = c.user;

  switch (path) {
    case "/auth/logout":
      await accounts(c.env).logout(c.sessionHash);
      return redirect("/", [clearCookie(SESSION_COOKIE)]);

    case "/tokens/create": {
      if (user.suspended) return messagePage(c, 403, "Account suspended", "Suspended accounts cannot create API keys.");
      const name = (form.get("name") ?? "").trim();
      if (name.length < 1 || name.length > 64 || /[\u0000-\u001f\u007f]/.test(name)) {
        return tokensPage(c, { error: "Give the key a name of 1 to 64 characters." });
      }
      const secret = newApiToken();
      const res = await accounts(c.env).createToken(user.sub, name, await sha256Hex(secret), secret.slice(0, 7));
      if (!res.ok) return tokensPage(c, { error: res.message });
      return tokensPage(c, { secret, name });
    }

    case "/tokens/revoke": {
      const id = form.get("id") ?? "";
      if (UUID_RE.test(id)) await accounts(c.env).revokeToken(user.sub, id);
      return redirect("/keys");
    }

    case "/nodes/unlink": {
      // A suspended account keeps its keys: unlinking (and relinking the key
      // elsewhere) must not be a way out of the suspension.
      if (user.suspended) {
        return messagePage(c, 403, "Account suspended", "Suspended accounts cannot unlink nodes. Contact team@quaxar.xyz.");
      }
      const key = form.get("key") ?? "";
      if (isPublicKey(key) && (await accounts(c.env).unlinkForUser(user.sub, key))) {
        await detachAndEvict(c.env, key);
      }
      return redirect("/nodes");
    }

    case "/link/review": {
      const code = normalizeUserCode(form.get("code"));
      if (code === null) return linkPage(c, { ok: false, code: "not_found", message: "Enter the code shown by the CLI." });
      return linkReview(c, code);
    }

    case "/link/approve":
    case "/link/deny": {
      const code = normalizeUserCode(form.get("code"));
      if (code === null) return linkPage(c, { ok: false, code: "not_found", message: "Enter the code shown by the CLI." });
      const approve = path === "/link/approve";
      if (approve && user.suspended) {
        return messagePage(c, 403, "Account suspended", "Suspended accounts cannot link nodes.");
      }
      const res = await accounts(c.env).linkDecide(c.sessionHash, user.sub, code, approve);
      if (!res.ok) return linkPage(c, res);
      if (approve && res.previous && res.previous !== user.sub) await detachAndEvict(c.env, res.pubkey);
      return view(
        c,
        200,
        approve ? "Node linked" : "Link denied",
        "",
        approve
          ? notice(
              "Node linked",
              html`The node with key fingerprint <code>${fingerprint(res.pubkey)}</code> is now linked to your account. The CLI will notice within a few seconds.`,
              html`<a class="action-link" href="/nodes">Your nodes</a>`,
            )
          : notice(
              "Link denied",
              "The node was not linked. The CLI will report that the request was denied.",
              html`<a class="action-link" href="/nodes">Your nodes</a>`,
            ),
        { kicker: "Link a node" },
      );
    }

    case "/plan/upgrade": {
      if (user.suspended) return messagePage(c, 403, "Account suspended", "Suspended accounts cannot request upgrades.");
      const tier = form.get("tier");
      const reason = (form.get("reason") ?? "").trim();
      if (!isTier(tier) || tier === "free") return planPage(c, "Pick the Standard, Pro or Scale plan.");
      if (reason.length < 1 || reason.length > REASON_MAX) {
        return planPage(c, `Describe what you need in 1 to ${REASON_MAX} characters.`);
      }
      const res = await accounts(c.env).requestUpgrade(user.sub, tier, reason);
      if (!res.ok) return planPage(c, res.message);
      return redirect("/pricing");
    }

    case "/account/delete": {
      if (user.suspended) {
        return messagePage(c, 403, "Account suspended", "Suspended accounts cannot be deleted from the dashboard. Contact team@quaxar.xyz.");
      }
      if ((form.get("confirm") ?? "").trim().toLowerCase() !== "delete") {
        return messagePage(c, 400, "Not deleted", 'Type "delete" in the box to confirm.');
      }
      await deleteAccount(c.env, user.sub);
      return htmlResponse(
        200,
        page({
          title: "Account deleted",
          user: null,
          kicker: "Account",
          body: notice(
            "Account deleted",
            "Your account, sessions, API keys, usage records and upgrade requests are gone, your nodes are unlinked and your custom names are free again.",
            html`<a class="action-link" href="https://quaxar.xyz/">quaxar.xyz</a>`,
          ),
        }),
        [clearCookie(SESSION_COOKIE)],
      );
    }

    case "/admin/upgrade":
    case "/admin/suspend":
    case "/admin/limits":
      return adminPost(c, path, form);

    default:
      return messagePage(c, 404, "Not found", "There is no action at this address.");
  }
}

/**
 * Deletes the account and frees what it held. Never unsuspends anything:
 * suspended names and keys stay suspended in the Registry (the dashboard
 * refuses deletion of a suspended account anyway).
 */
export async function deleteAccount(env: Env, sub: string): Promise<void> {
  // Unlink first so a hello racing with the deletion gets login_required.
  const keys = await accounts(env).deleteUser(sub);
  const freed = await registry(env).releaseAccount(sub);
  for (const { name, key } of freed) await env.TUNNEL.getByName(name).evict(key);
  for (const key of keys) await detachAndEvict(env, key);
}

/**
 * Suspends or restores an account. Suspending also suspends, in the
 * Registry, every key linked to the account and every name those keys hold
 * (random names included) plus the account's custom names, so relinking a
 * key to another account or deleting the account does not lift it.
 * Unsuspending reverses exactly that.
 */
export async function setAccountSuspended(env: Env, sub: string, suspended: boolean): Promise<boolean> {
  if (!(await accounts(env).setSuspended(sub, suspended))) return false;
  let names: string[];
  if (suspended) {
    const keys = (await accounts(env).linkedKeys(sub)).map((k) => k.pubkey);
    names = await registry(env).suspendAccount(sub, keys);
  } else {
    names = await registry(env).unsuspendAccount(sub);
  }
  for (const name of names) await env.TUNNEL.getByName(name).setSuspended(suspended);
  return true;
}

// ------------------------------------------------------------- pages

function suspendedCallout(c: Ctx): Html | "" {
  return c.user!.suspended
    ? html`<p class="callout callout-danger" role="alert"><strong>This account is suspended.</strong> Its custom names are offline and its API keys are refused. Contact team@quaxar.xyz.</p>`
    : "";
}

async function overview(c: Ctx): Promise<Response> {
  const user = c.user!;
  const nodes = await loadNodes(c);
  const live = await hostedApiLive(c.env);
  const keys = (await accounts(c.env).listTokens(user.sub)).filter((t) => t.revokedAt === null).length;
  const today = await usedToday(c);
  const limits = TIER_LIMITS[user.tier];
  return view(
    c,
    200,
    "Overview",
    "/",
    html`${suspendedCallout(c)}
    ${pageHead(html`Hello, ${user.name || user.email}`)}
    <div class="offers">
      <section class="offer" aria-labelledby="ov-nodes">
        ${offerLabel("Self-host", FREE_BADGE)}
        <h2 class="offer-title" id="ov-nodes">Your nodes</h2>
        <dl class="offer-facts">
          <div><dt>Linked nodes</dt><dd>${nodes.keys.length}<span class="of"> / ${LINKED_KEYS_PER_ACCOUNT}</span></dd></div>
          <div><dt>Online now</dt><dd>${nodes.online}</dd></div>
          <div><dt>Custom names</dt><dd>${nodes.custom}<span class="of"> / ${nodes.customLimit}</span></dd></div>
        </dl>
        <p class="offer-note">Public URLs of your own nodes are free. No plan, no API key, only fair-use limits.</p>
        <p class="offer-actions"><a class="action-link" href="/nodes">Your nodes</a></p>
      </section>
      <section class="offer" aria-labelledby="ov-api">
        ${offerLabel("Hosted API", apiStatus(live))}
        <h2 class="offer-title" id="ov-api">${apiHost(c.env)}</h2>
        <dl class="offer-facts">
          <div><dt>Plan</dt><dd>${limits.label}</dd></div>
          <div><dt>Today</dt><dd>${formatNumber(today)}<span class="of"> / ${formatNumber(limits.perDay)}</span></dd></div>
          <div><dt>API keys</dt><dd>${keys}<span class="of"> / ${limits.maxTokens}</span></dd></div>
        </dl>
        <p class="offer-note">${live ? "Send one of your API keys with every request. Usage counts towards your plan." : EARLY_ACCESS}</p>
        <p class="offer-actions"><a class="action-link" href="/keys">API keys</a><a class="action-link" href="/pricing">Plans</a></p>
      </section>
    </div>`,
  );
}

async function nodesPage(c: Ctx): Promise<Response> {
  const nodes = await loadNodes(c);
  return view(
    c,
    200,
    "Nodes",
    "/nodes",
    html`${suspendedCallout(c)}
    ${pageHead(html`Nodes ${FREE_BADGE}`, html`Your linked nodes and their public URLs. Self-hosting is free: there is no plan and no API key for <code>&lt;name&gt;.${c.env.BASE_DOMAIN}</code>.`)}
    <dl class="ledger ledger-3">
      <div><dt>Linked nodes</dt><dd>${nodes.keys.length}<span class="of"> / ${LINKED_KEYS_PER_ACCOUNT}</span></dd></div>
      <div><dt>Online now</dt><dd>${nodes.online}</dd></div>
      <div><dt>Custom names</dt><dd>${nodes.custom}<span class="of"> / ${nodes.customLimit}</span></dd></div>
    </dl>
    <section class="section" aria-labelledby="nodes-title">
      ${sectionTitle("nodes-title", 1, "Linked nodes")}
      ${nodes.keys.length === 0
        ? html`<div class="empty">
            <p>No nodes yet. On your node, run</p>
            <pre><code>quaxar public-url login</code></pre>
            <p>and open the link it prints.</p></div>`
        : html`<div class="table-wrap"><table class="data-table stack">
          <caption class="sr-only">Linked nodes</caption>
          <thead><tr><th scope="col">Public URL</th><th scope="col">Key</th><th scope="col">Status</th><th scope="col">Linked</th><th scope="col"><span class="sr-only">Actions</span></th></tr></thead>
          <tbody>${nodes.rows}</tbody></table></div>`}
      <p class="fine">Custom names are free: ${nodes.customLimit} per account and ${LINKED_KEYS_PER_ACCOUNT} linked nodes. For more, write to <a href="mailto:team@quaxar.xyz">team@quaxar.xyz</a>.</p>
    </section>
    <section class="section" aria-labelledby="link-title">
      ${sectionTitle("link-title", 2, "Link another node")}
      <div class="split">
        <p class="split-copy">On the node, run this and open the link it prints. Linking lets the node take a custom name.</p>
        <pre><code>quaxar public-url login</code></pre>
      </div>
    </section>
    <section class="section" aria-labelledby="run-title">
      ${sectionTitle("run-title", 3, "Run a node")}
      <div class="split">
        <div>
          <p class="split-copy">Start the public URL on any running quaxar node. A random name needs no account.</p>
          <p class="offer-actions"><a class="action-link" href="https://quaxar.xyz/run">How to run a node</a></p>
        </div>
        <pre><code>quaxar public-url start</code></pre>
      </div>
      <h3 class="subhead">Fair use, per public URL</h3>
      ${fairUseList()}
      <p class="fine">These limits keep the shared relay fast for everyone. Above them the relay answers 429 for a moment. Nothing is billed.</p>
    </section>`,
  );
}

async function tokensPage(
  c: Ctx,
  notice: { secret: string; name: string } | { error: string } | null,
): Promise<Response> {
  const tokens = await accounts(c.env).listTokens(c.user!.sub);
  const active = tokens.filter((t) => t.revokedAt === null).length;
  const max = TIER_LIMITS[c.user!.tier].maxTokens;
  const created =
    notice && "secret" in notice
      ? html`<section class="callout callout-accent secret-panel" aria-labelledby="secret-title">
          <h2 id="secret-title">API key “${notice.name}” created</h2>
          <p><strong>Copy it now. You will not see it again:</strong> we keep only a hash.</p>
          <div class="secret-row">
            <code id="new-token" class="secret">${notice.secret}</code>
            <button type="button" class="btn-secondary" data-copy="new-token" data-copied="copy-status">Copy</button>
          </div>
          <p id="copy-status" class="copy-status" role="status" aria-live="polite"></p>
          <p class="fine">Send it to <code>https://${apiHost(c.env)}</code> as <code>x-quaxar-token: &lt;key&gt;</code> or <code>Authorization: Bearer &lt;key&gt;</code>.</p>
        </section>`
      : "";
  const error = notice && "error" in notice ? html`<p class="callout callout-danger" role="alert">${notice.error}</p>` : "";
  const live = await hostedApiLive(c.env);
  return view(
    c,
    notice && "error" in notice ? 400 : 200,
    "API keys",
    "/keys",
    html`${pageHead(
      "API keys",
      html`For the hosted API at <code>${apiHost(c.env)}</code> only. Your own node's public URL needs no key. The relay reads the key and never forwards it to the node.`,
    )}
    ${live ? "" : html`<p class="callout callout-warning" role="note">${apiStatus(false)} ${EARLY_ACCESS} Keys you create now will work from the first day.</p>`}
    ${created}${error}
    <section class="section" aria-labelledby="create-title">
      ${sectionTitle("create-title", 1, "Create a key")}
      <form method="post" action="/tokens/create" class="form-line">${csrfField(c)}
        <div class="field field-grow">
          <label for="token-name">Name</label>
          <input id="token-name" name="name" type="text" maxlength="64" autocomplete="off" required placeholder="e.g. my explorer">
        </div>
        <button type="submit" class="btn">Create key</button>
      </form>
      <p class="fine">${active} of ${max} active keys on the hosted API ${TIER_LIMITS[c.user!.tier].label} plan.</p>
    </section>
    <section class="section" aria-labelledby="list-title">
      ${sectionTitle("list-title", 2, "Your keys")}
      ${tokens.length === 0
        ? html`<p class="muted">No API keys yet.</p>`
        : html`<div class="table-wrap"><table class="data-table stack">
        <caption class="sr-only">Your API keys</caption>
        <thead><tr><th scope="col">Name</th><th scope="col">Key</th><th scope="col">Created</th><th scope="col">Last used</th><th scope="col" class="actions">Status</th></tr></thead>
        <tbody>${tokens.map(
          (t) => html`<tr${t.revokedAt !== null ? raw(' class="is-revoked"') : ""}>
            <td data-label="Name" class="strong">${t.name}</td>
            <td data-label="Key"><code class="fp">${t.prefix}…</code></td>
            <td data-label="Created" class="time">${formatTime(t.createdAt)}</td>
            <td data-label="Last used" class="time">${formatTime(t.lastUsed)}</td>
            <td data-label="Status" class="actions">${t.revokedAt !== null
              ? html`<span class="status status-offline">revoked</span>`
              : confirmAction(c, {
                  label: "Revoke",
                  subject: `key ${t.name}`,
                  question: html`Revoke “${t.name}”? Requests with it are refused at once.`,
                  action: "/tokens/revoke",
                  fields: html`<input type="hidden" name="id" value="${t.id}">`,
                  submit: "Revoke key",
                })}</td>
          </tr>`,
        )}</tbody></table></div>`}
    </section>`,
  );
}

const DAY_MS = 24 * 3600 * 1000;
/** Bar heights are quantised to 5 % steps (CSS classes, no inline style). */
function barClass(count: number, max: number): string {
  if (count <= 0 || max <= 0) return "bar-0";
  return `bar-${Math.max(5, Math.round((count / max) * 20) * 5)}`;
}

async function usagePage(c: Ctx): Promise<Response> {
  const rows = await accounts(c.env).usage(c.user!.sub);
  const now = Date.now();
  const today = utcDay(now);
  const limits = TIER_LIMITS[c.user!.tier];

  // Per-day totals for the chart (oldest first) and a day x token grid for the table.
  const days: string[] = [];
  for (let i = 29; i >= 0; i--) days.push(utcDay(now - i * DAY_MS));
  const totals = new Map<string, number>();
  const tokenNames = new Map<string, string>();
  const cell = new Map<string, number>();
  for (const r of rows) {
    totals.set(r.day, (totals.get(r.day) ?? 0) + r.count);
    tokenNames.set(r.tokenId, r.tokenName);
    cell.set(`${r.day}|${r.tokenId}`, r.count);
  }
  const tokenIds = [...tokenNames.keys()].sort((a, b) => tokenNames.get(a)!.localeCompare(tokenNames.get(b)!));
  const max = Math.max(0, ...totals.values());
  const sum = [...totals.values()].reduce((a, b) => a + b, 0);
  const peakDay = days.find((d) => (totals.get(d) ?? 0) === max && max > 0);
  const usedDays = days.filter((d) => totals.has(d)).reverse();
  const todayCount = totals.get(today) ?? 0;

  const chart = html`<figure class="chart">
      <div class="chart-plot">
        <div class="chart-scale" aria-hidden="true"><span>${formatNumber(max)}</span><span>0</span></div>
        <ol class="bars" aria-hidden="true">${days.map(
          (d) => html`<li class="${barClass(totals.get(d) ?? 0, max)}${d === today ? " is-today" : ""}" title="${d}: ${formatNumber(totals.get(d) ?? 0)} requests"><span></span></li>`,
        )}</ol>
      </div>
      <div class="chart-axis" aria-hidden="true"><span>${days[0]}</span><span>${today}</span></div>
      <figcaption>Hosted API requests per UTC day, all keys together. ${formatNumber(sum)} in the last 30 days${peakDay ? `, peak ${formatNumber(max)} on ${peakDay}` : ""}.</figcaption>
    </figure>`;

  return view(
    c,
    200,
    "Usage",
    "/usage",
    html`${pageHead(
      "Hosted API usage",
      html`Requests to <code>${apiHost(c.env)}</code> with your API keys over the last 30 UTC days. Counts are flushed about once a minute, so today's numbers can lag a little.`,
    )}
    <dl class="ledger ledger-3">
      <div><dt>Today</dt><dd>${formatNumber(todayCount)}</dd></div>
      <div><dt>Daily limit (${limits.label}, whole account)</dt><dd>${formatNumber(limits.perDay)}</dd></div>
      <div><dt>Last 30 days</dt><dd>${formatNumber(sum)}</dd></div>
    </dl>
    ${rows.length === 0
      ? html`<section class="section"><div class="empty">
          <p>No hosted API requests yet.</p>
          <p>Traffic to your own node's public URL is not metered and never shows up here: it is free, with fair-use limits only.</p>
        </div></section>`
      : html`<section class="section" aria-labelledby="chart-title">
      ${sectionTitle("chart-title", 1, "Daily total")}
      ${chart}
    </section>
    <section class="section" aria-labelledby="table-title">
      ${sectionTitle("table-title", 2, "Per key")}
      <div class="table-wrap"><table class="data-table numeric stack">
        <caption class="sr-only">Requests per day and API key</caption>
        <thead><tr><th scope="col">Day</th>${tokenIds.map((id) => html`<th scope="col" class="num"><span class="col-name">${tokenNames.get(id)}</span></th>`)}${tokenIds.length > 1 ? html`<th scope="col" class="num">Total</th>` : ""}</tr></thead>
        <tbody>${usedDays.map(
          (d) => html`<tr${d === today ? raw(' class="today"') : ""}><th scope="row" class="day" data-label="Day">${d}${d === today ? html` <span class="tag">today</span>` : ""}</th>${tokenIds.map(
            (id) => html`<td class="num" data-label="${tokenNames.get(id)}">${formatNumber(cell.get(`${d}|${id}`) ?? 0)}</td>`,
          )}${tokenIds.length > 1 ? html`<td class="num total" data-label="Total">${formatNumber(totals.get(d) ?? 0)}</td>` : ""}</tr>`,
        )}</tbody></table></div>
    </section>`}`,
  );
}

function tierRow(t: Tier, currentTier: Tier): Html {
  const l = TIER_LIMITS[t];
  const isCurrent = t === currentTier;
  return html`<tr${isCurrent ? raw(' class="is-current" aria-current="true"') : ""}>
      <th scope="row" data-label="Plan"><span class="tier-label"><span class="tier-name">${l.label}</span>${isCurrent ? html`<span class="pill">Current</span>` : ""}</span></th>
      <td data-label="Price / month" class="num">${l.priceUsd === 0 ? "$0" : `$${l.priceUsd}`}</td>
      <td data-label="Requests / day" class="num">${formatNumber(l.perDay)}</td>
      <td data-label="≈ per month" class="num">${formatNumber(perMonth(t))}</td>
      <td data-label="Requests/s per key" class="num">${formatNumber(l.rps)}</td>
      <td data-label="API keys" class="num">${formatNumber(l.maxTokens)}</td>
    </tr>`;
}

function compareRow(name: Html | string, price: string, month: number, monthNote: string, rps: number, rpsNote: string, ours = false): Html {
  return html`<tr${ours ? raw(' class="is-ours"') : ""}>
      <th scope="row" data-label="Plan">${name}</th>
      <td data-label="Price / month" class="num">${price}</td>
      <td data-label="Requests / month" class="num"><span class="cell">${formatNumber(month)}${monthNote ? html`<span class="cell-note">${monthNote}</span>` : ""}</span></td>
      <td data-label="Requests/s" class="num"><span class="cell">${formatRps(rps)}${rpsNote ? html`<span class="cell-note">${rpsNote}</span>` : ""}</span></td>
    </tr>`;
}

function otherRow(p: OtherPlan): Html {
  return compareRow(`${p.provider} ${p.plan}`, p.price, p.perMonth, p.monthNote, p.rps, p.rpsNote);
}

function comparison(): Html {
  return html`<p class="section-lede">Request volume and rate at comparable prices, from the providers' published plans (${COMPARED_ON}). Months are 30 days.</p>
    ${PRICE_POINTS.map((p) => {
      const l = TIER_LIMITS[p.tier];
      const price = l.priceUsd === 0 ? "$0" : `$${l.priceUsd}`;
      return html`<div class="compare">
        <div class="table-wrap"><table class="data-table compare-table stack">
          <caption>${l.priceUsd === 0 ? "Free" : `${l.label}, ${price} a month`}</caption>
          <thead><tr><th scope="col">Plan</th><th scope="col" class="num">Price / month</th><th scope="col" class="num">Requests / month</th><th scope="col" class="num">Requests/s</th></tr></thead>
          <tbody>
            ${compareRow(
              html`quaxar hosted ${l.label}`,
              price,
              perMonth(p.tier),
              `${formatNumber(l.perDay)} per day${l.priceUsd === 0 ? ", every month" : ""}`,
              l.rps,
              "per key",
              true,
            )}
            ${otherRow(p.quicknode)}
            ${p.bithomp.map(otherRow)}
          </tbody>
        </table></div>
        <ul class="diff-list">${differences(p).map(
          (d) => html`<li><span class="diff-against">vs ${d.against.provider} ${d.against.plan}</span> ${d.phrases.join(", ")}${d.against.priceUsd === null && l.priceUsd > 0 ? " (Bithomp prices are in euros)" : ""}.</li>`,
        )}</ul>
      </div>`;
    })}
    <p class="fine footnote">This compares the hosted API at <code>api.quaxar.xyz</code>, served by quaxar-operated nodes, by request volume and rate only.
    The feature sets differ: Quicknode and Bithomp run their own infrastructure, offer archive data and support with response times or SLAs, and Bithomp adds its own indexed APIs.
    The quaxar hosted API has no SLA and is not live yet. Running your own node is free and is not part of this comparison. Quicknode: monthly prices, every XRP Ledger method counted at 40 API credits. Bithomp: mainnet API plans, prices in euros, the free plan is for non-commercial use.</p>
    <p class="fine">Sources, checked ${COMPARED_ON}: ${SOURCES.map(
      (s, i) => html`${i > 0 ? ", " : ""}<a href="${s.url}">${s.label}</a>`,
    )}.</p>`;
}

/** Questions and answers of the pricing page (the same answers as quaxar.xyz/pricing). */
function faq(env: Env, live: boolean): Html {
  const base = env.BASE_DOMAIN;
  const items: [string, Html][] = [
    [
      `Do I pay for my <name>.${base} URL?`,
      html`No. The public URL of a node you run is free, with a random or a custom name. There are no plans or prices for it.`,
    ],
    [
      "Do I need an API key for my own node's URL?",
      html`No. API keys are not used on <code>&lt;name&gt;.${base}</code>. If a request carries one, the relay ignores it and never forwards it to your node.`,
    ],
    [
      "What happens if I go over fair use on my URL?",
      html`The relay answers 429 Too Many Requests for a moment, then lets requests through again. Nothing is billed.`,
    ],
    ["When do I need an API key?", html`Only for the hosted API at <code>${apiHost(env)}</code>. Requests there without a key get 401.`],
    [
      "Is the hosted API live?",
      live
        ? html`Yes, it is live now. It has no SLA.`
        : html`Not yet. It opens once our first API node is online. Keys you create now will work from the first day.`,
    ],
    [
      "Can I run my own node instead?",
      html`Yes, and it is free. See <a href="https://quaxar.xyz/run">how to run a node</a>, then run <code>quaxar public-url start</code>.`,
    ],
  ];
  return html`<dl class="faq">${items.map(([q, a]) => html`<div><dt>${q}</dt><dd>${a}</dd></div>`)}</dl>`;
}

async function planPage(c: Ctx, error: string | null): Promise<Response> {
  const user = c.user!;
  const requests = await accounts(c.env).myUpgrades(user.sub);
  const pending = requests.some((r) => r.status === "pending");
  const choices = TIERS.filter((t) => t !== "free" && t !== user.tier);
  const live = await hostedApiLive(c.env);
  const base = c.env.BASE_DOMAIN;
  return view(
    c,
    error ? 400 : 200,
    "Pricing",
    "/pricing",
    html`${error ? html`<p class="callout callout-danger" role="alert">${error}</p>` : ""}
    ${pageHead(
      "Pricing",
      html`Self-hosting is free. These plans are for the hosted API at <code>${apiHost(c.env)}</code>.`,
    )}
    <section class="free-row" aria-labelledby="free-title">
      <div class="free-head">
        ${offerLabel("Self-host", FREE_BADGE)}
        <h2 class="offer-title" id="free-title">Your own node</h2>
        <p class="free-price">$0<span class="of">, always</span></p>
      </div>
      <ul class="offer-list">
        <li>The open-source quaxar node on your machine.</li>
        <li>A public URL <code>&lt;name&gt;.${base}</code>, no account needed.</li>
        <li>Custom names with sign-in: ${formatNumber(customNamesLimit(user.customNamesLimit))} per account, ${LINKED_KEYS_PER_ACCOUNT} linked nodes. More on request, also free.</li>
      </ul>
      <div class="free-limits">
        <p class="subhead">Fair use, per public URL</p>
        ${fairUseList()}
      </div>
    </section>
    <section class="section" aria-labelledby="tiers-title">
      ${sectionTitle("tiers-title", 1, "Hosted API plans")}
      <p class="callout ${live ? "callout-accent" : "callout-warning"}" role="note">${apiStatus(live)} ${live ? `The hosted API at ${apiHost(c.env)} is live.` : EARLY_ACCESS}</p>
      <div class="table-wrap"><table class="data-table tier-table stack">
        <caption class="sr-only">Hosted API plans and their limits</caption>
        <thead><tr><th scope="col">Plan</th><th scope="col" class="num">Price / month</th><th scope="col" class="num">Requests / day</th><th scope="col" class="num">≈ per month</th><th scope="col" class="num">Requests/s per key</th><th scope="col" class="num">API keys</th></tr></thead>
        <tbody>
          ${TIERS.map((t) => tierRow(t, user.tier))}
          <tr>
            <th scope="row" data-label="Plan"><span class="tier-name">Enterprise</span></th>
            <td data-label="Price / month" class="num">custom</td>
            <td data-label="Requests / day" class="num">custom</td>
            <td data-label="≈ per month" class="num">custom</td>
            <td data-label="Requests/s per key" class="num">custom</td>
            <td data-label="API keys" class="num">custom</td>
          </tr>
        </tbody></table></div>
      <p class="fine">Every request to ${apiHost(c.env)} needs an API key; the Free plan only needs sign-in. The daily quota counts every key of the account and resets at 00:00 UTC. Over a limit, requests get 429 until it resets; nothing is billed automatically. Enterprise: write to <a href="mailto:team@quaxar.xyz">team@quaxar.xyz</a>.</p>
      <p>Limits are sized to what one quaxar node serves without affecting consensus: about 500 heavy or 2,200 light read requests a second on 4 cores, of which one name may use at most ${formatNumber(NAME_RPS)} a second.</p>
    </section>
    <section class="section" aria-labelledby="upgrade-title">
      ${sectionTitle("upgrade-title", 2, "Request a paid plan")}
      ${pending
        ? html`<p class="callout">You have a pending request. We will look at it soon and write to you at ${email(user.email)}.</p>`
        : choices.length === 0
          ? html`<p class="callout">You are on the largest plan. For more, write to <a href="mailto:team@quaxar.xyz">team@quaxar.xyz</a>.</p>`
          : html`<p class="section-lede">An administrator reviews each request. Payment is arranged by email after approval: we write to ${email(user.email)} from team@quaxar.xyz. There is no automatic billing.</p>
        <form method="post" action="/plan/upgrade" class="form-stack">${csrfField(c)}
          <div class="field">
            <label for="tier">Plan</label>
            <select id="tier" name="tier" required>
              ${choices.map((t) => html`<option value="${t}">${TIER_LIMITS[t].label} ($${TIER_LIMITS[t].priceUsd} a month)</option>`)}
            </select>
          </div>
          <div class="field">
            <label for="reason">What do you need it for?</label>
            <textarea id="reason" name="reason" maxlength="${REASON_MAX}" rows="5" required aria-describedby="reason-hint"></textarea>
            <p class="hint" id="reason-hint">Up to ${REASON_MAX} characters.</p>
          </div>
          <div><button type="submit" class="btn">Send request</button></div>
        </form>`}
      ${requests.length > 0
        ? html`<h3 class="subhead">Your requests</h3><ul class="record-list">${requests.map(
            (r) => html`<li><div class="record-meta"><span class="time">${formatTime(r.createdAt)}</span> <span>${TIER_LIMITS[r.tier].label}</span> <span class="status status-${r.status}">${r.status}</span></div><p class="reason">${r.reason}</p></li>`,
          )}</ul>`
        : ""}
    </section>
    <section class="section" aria-labelledby="compare-title">
      ${sectionTitle("compare-title", 3, "How this compares")}
      ${comparison()}
    </section>
    <section class="section" aria-labelledby="faq-title">
      ${sectionTitle("faq-title", 4, "Questions")}
      ${faq(c.env, live)}
    </section>`,
  );
}

/** Admin entry inside Settings: a section with one link, admins only. */
function adminSection(c: Ctx): Html | "" {
  if (!isAdmin(c.user, c.env)) return "";
  return html`<section class="section" aria-labelledby="admin-title">
      ${sectionTitle("admin-title", 4, "Admin")}
      <div class="split">
        <p class="split-copy">Hosted API plan requests, accounts and custom-name limits. Shown because your verified email is an admin email.</p>
        <a class="btn-secondary" href="/settings/admin">Open admin</a>
      </div>
    </section>`;
}

function settingsPage(c: Ctx): Response {
  const user = c.user!;
  const n = nav(c)!;
  return view(
    c,
    200,
    "Settings",
    "/settings",
    html`${user.suspended ? html`<p class="callout callout-danger" role="alert"><strong>This account is suspended.</strong> It cannot be deleted from the dashboard. Contact team@quaxar.xyz.</p>` : ""}
    ${pageHead("Settings", "Your account, this session, and deleting the account.")}
    <section class="section" aria-labelledby="account-title">
      ${sectionTitle("account-title", 1, "Account")}
      <div class="profile">
        ${n.picture
          ? html`<img class="avatar" src="${n.picture}" alt="" width="48" height="48" referrerpolicy="no-referrer">`
          : html`<span class="avatar avatar-empty" aria-hidden="true">${(user.name || user.email).slice(0, 1).toUpperCase()}</span>`}
        <div class="profile-text">
          <p class="profile-name">${user.name || user.email}</p>
          <p class="profile-email">${email(user.email)}</p>
        </div>
      </div>
      <dl class="facts">
        <div><dt>Name</dt><dd>${user.name || html`<span class="muted">not set</span>`}</dd></div>
        <div><dt>Email</dt><dd>${email(user.email)} <span class="muted">(${user.emailVerified ? "verified by Google" : "not verified by Google"})</span></dd></div>
        <div><dt>Signed in with</dt><dd><span class="provider"><img src="/assets/google-g.svg" alt="" width="16" height="16">Google</span></dd></div>
        <div><dt>Account created</dt><dd><time datetime="${formatDate(user.createdAt)}">${formatDate(user.createdAt)}</time></dd></div>
        <div><dt>Hosted API plan</dt><dd>${TIER_LIMITS[user.tier].label} <a class="action-link" href="/pricing">See plans</a></dd></div>
      </dl>
    </section>
    <section class="section" aria-labelledby="session-title">
      ${sectionTitle("session-title", 2, "Sign out")}
      <div class="split">
        <p class="split-copy">Ends this session in this browser. Your nodes, API keys and names stay as they are.</p>
        <form method="post" action="/auth/logout" class="form-line">${csrfField(c)}
          <button type="submit" class="btn-secondary">Sign out</button>
        </form>
      </div>
    </section>
    <section class="section" aria-labelledby="delete-title">
      ${sectionTitle("delete-title", 3, "Delete account")}
      <div class="split">
        <p class="split-copy">Deletes your account, sessions, API keys and usage, unlinks your nodes and frees your custom names. This cannot be undone.</p>
        <form method="post" action="/account/delete" class="form-line">${csrfField(c)}
          <div class="field">
            <label for="confirm">Type <strong>delete</strong> to confirm</label>
            <input id="confirm" name="confirm" type="text" autocomplete="off" spellcheck="false" required>
          </div>
          <button type="submit" class="btn-danger">Delete my account</button>
        </form>
      </div>
    </section>
    ${adminSection(c)}`,
  );
}

const LINK_WARNING = raw(
  "Only approve if you just ran <code>quaxar public-url login</code> on your own machine.",
);

async function linkPage(c: Ctx, result?: LinkLookup): Promise<Response> {
  const typed = c.url.searchParams.get("code");
  const code = normalizeUserCode(typed);
  if (!c.user) {
    if (code === null) return signInPage(c, "");
    return view(
      c,
      200,
      "Link a node",
      "",
      html`<section class="notice">
        <h1>Sign in to link your node</h1>
        <p class="lede">Your code is <code class="code-chip">${code}</code>. Sign in with Google, then check the key and approve.</p>
        <p class="action-row">${googleButton(`/auth/start?next=${code}`)}</p></section>`,
      { kicker: "Link a node" },
    );
  }
  // Entering a code is a POST with CSRF: only POSTs look a code up and count
  // wrong codes, so a cross-site link to /link?code=... cannot lock linking.
  const enterForm = html`<form method="post" action="/link/review" class="form-line">${csrfField(c)}
      <div class="field">
        <label for="code">Code from the CLI</label>
        <input id="code" name="code" type="text" inputmode="text" autocomplete="off" autocapitalize="characters" spellcheck="false" maxlength="9" placeholder="ABCD-EFGH" class="input-code" required>
      </div>
      <button type="submit" class="btn">Continue</button></form>`;
  if (result && !result.ok) {
    return view(c, result.code === "rate_limited" ? 429 : 400, "Link a node", "",
      html`<section class="notice">
        <h1>Link a node</h1>
        <p class="callout callout-danger" role="alert">${result.message}</p>${enterForm}</section>`, { kicker: "Link a node" });
  }
  if (code === null) {
    return view(c, 200, "Link a node", "",
      html`<section class="notice">
        <h1>Link a node</h1>
        <p class="lede">Run <code>quaxar public-url login</code> on the node and enter the code it prints.</p>${enterForm}</section>`, { kicker: "Link a node" });
  }
  // GET with a code: show it and ask to continue. No lookup here.
  return view(
    c,
    200,
    "Link a node",
    "",
    html`<section class="notice">
      <h1>Link a node to your account</h1>
      <p class="code-display"><span class="label">Code</span><code class="code-big">${code}</code></p>
      <div class="callout callout-warning" role="note"><p>Only continue if you just ran <code>quaxar public-url login</code> on your own machine and it printed this code.</p></div>
      <form method="post" action="/link/review" class="action-row">${csrfField(c)}
        <input type="hidden" name="code" value="${code}">
        <button type="submit" class="btn">Continue</button></form>
    </section>`,
    { kicker: "Link a node" },
  );
}

/** POST /link/review: looks the code up (counting misses) and shows what would be linked. */
async function linkReview(c: Ctx, code: string): Promise<Response> {
  const found = await accounts(c.env).linkPeek(c.sessionHash!, c.user!.sub, code);
  if (!found.ok) return linkPage(c, found);
  return view(
    c,
    200,
    "Link a node",
    "",
    html`<section class="notice notice-wide">
      <h1>Link this node to your account?</h1>
      <div class="callout callout-warning" role="alert">
        <p><strong>${LINK_WARNING}</strong>
        Someone who sent you this link or code could otherwise take over your account's custom names.</p>
      </div>
      <dl class="facts">
        <div><dt>Code</dt><dd><code class="code-big">${found.userCode}</code></dd></div>
        <div><dt>Node key fingerprint</dt><dd><code class="code-big">${fingerprint(found.pubkey)}</code></dd></div>
        <div><dt>Requested from</dt><dd><code>${found.fromIp || "unknown"}</code>${found.country ? html` (${found.country})` : ""}</dd></div>
        <div><dt>Requested at</dt><dd>${formatTime(found.createdAt)}</dd></div>
        <div><dt>Expires</dt><dd>${formatTime(found.expiresAt)}</dd></div>
      </dl>
      <p>Check that the code and fingerprint match what <code>quaxar public-url login</code> printed, and that the address and country are yours. Approve only nodes you run.</p>
      <div class="action-row">
        <form method="post" action="/link/approve">${csrfField(c)}<input type="hidden" name="code" value="${found.userCode}">
          <button type="submit" class="btn">Approve</button></form>
        <form method="post" action="/link/deny">${csrfField(c)}<input type="hidden" name="code" value="${found.userCode}">
          <button type="submit" class="btn-secondary">Deny</button></form>
      </div>
    </section>`,
    { kicker: "Link a node" },
  );
}

// ------------------------------------------------------------- admin

function forbidden(c: Ctx): Response {
  return messagePage(c, 403, "Forbidden", "This page is for administrators.");
}

async function adminPage(c: Ctx): Promise<Response> {
  if (!c.user) return redirect("/");
  if (!isAdmin(c.user, c.env)) return forbidden(c);
  const { pending, recent } = await accounts(c.env).listUpgrades();
  const users = await accounts(c.env).listUsers();
  return view(
    c,
    200,
    "Admin",
    "/settings",
    html`    ${pageHead("Admin", "Hosted API plan requests, accounts and custom-name limits. Only accounts in ADMIN_EMAILS with a verified email see this page.")}
    <dl class="ledger ledger-3">
      <div><dt>Pending requests</dt><dd>${pending.length}</dd></div>
      <div><dt>Accounts</dt><dd>${users.length}</dd></div>
      <div><dt>Suspended</dt><dd>${users.filter((u) => u.suspended).length}</dd></div>
    </dl>
    <section class="section" aria-labelledby="pending-title">
      ${sectionTitle("pending-title", 1, "Pending plan requests")}
      ${pending.length === 0
        ? html`<p class="muted">None.</p>`
        : html`<ul class="record-list">${pending.map(
            (r) => html`<li class="request">
              <div class="request-main">
                <p class="record-meta"><strong>${r.name || r.email}</strong> <span class="muted">${r.email}</span></p>
                <p class="record-meta"><span>${TIER_LIMITS[r.currentTier].label} → ${TIER_LIMITS[r.tier].label}</span> <span class="time">${formatTime(r.createdAt)}</span></p>
                <p class="reason">${r.reason}</p>
              </div>
              <div class="action-row">
                <form method="post" action="/admin/upgrade">${csrfField(c)}<input type="hidden" name="id" value="${r.id}"><input type="hidden" name="decision" value="approve">
                  <button type="submit" class="btn btn-small">Approve</button></form>
                <form method="post" action="/admin/upgrade">${csrfField(c)}<input type="hidden" name="id" value="${r.id}"><input type="hidden" name="decision" value="deny">
                  <button type="submit" class="btn-secondary btn-small">Deny</button></form>
              </div></li>`,
          )}</ul>`}
      ${recent.length > 0
        ? html`<h3 class="subhead">Recent decisions</h3><ul class="record-list record-list-compact">${recent.map(
            (r) => html`<li class="record-meta"><span>${r.email}</span> <span>${TIER_LIMITS[r.tier].label}</span> <span class="status status-${r.status}">${r.status}</span> <span class="time">${formatTime(r.decidedAt)}</span></li>`,
          )}</ul>`
        : ""}
    </section>
    <section class="section" aria-labelledby="accounts-title">
      ${sectionTitle("accounts-title", 2, "Accounts")}
      <div class="table-wrap"><table class="data-table stack">
        <caption class="sr-only">Accounts</caption>
        <thead><tr><th scope="col">Email</th><th scope="col">Name</th><th scope="col">API plan</th><th scope="col" class="num">Nodes</th><th scope="col">Custom names</th><th scope="col">Created</th><th scope="col" class="actions">State</th></tr></thead>
        <tbody>${users.map(
          (u) => html`<tr${u.suspended ? raw(' class="is-suspended"') : ""}><td data-label="Email" class="strong">${u.email}</td><td data-label="Name">${u.name}</td><td data-label="API plan">${TIER_LIMITS[u.tier].label}</td><td data-label="Nodes" class="num">${u.keys}</td>
            <td data-label="Custom names"><form method="post" action="/admin/limits" class="limit-form">${csrfField(c)}<input type="hidden" name="sub" value="${u.sub}">
              <label class="sr-only" for="limit-${u.sub}">Custom-name limit of ${u.email}</label>
              <input id="limit-${u.sub}" name="limit" type="number" inputmode="numeric" min="0" max="${MAX_CUSTOM_NAMES_OVERRIDE}" placeholder="${customNamesLimit(null)}" value="${u.customNamesLimit ?? ""}" aria-describedby="limit-hint">
              <button type="submit" class="btn-secondary btn-small">Save</button></form></td>
            <td data-label="Created" class="time">${formatTime(u.createdAt)}</td>
            <td data-label="State" class="actions">${u.suspended ? html`<span class="status status-denied">suspended</span> ` : ""}${confirmAction(c, {
              label: u.suspended ? "Unsuspend" : "Suspend",
              subject: u.email,
              question: u.suspended
                ? html`Unsuspend ${u.email}? Their names and tokens work again.`
                : html`Suspend ${u.email}? Their custom names go offline and their tokens are refused.`,
              action: "/admin/suspend",
              fields: html`<input type="hidden" name="sub" value="${u.sub}"><input type="hidden" name="action" value="${u.suspended ? "unsuspend" : "suspend"}">`,
              submit: u.suspended ? "Unsuspend account" : "Suspend account",
              danger: !u.suspended,
            })}</td></tr>`,
        )}</tbody></table></div>
      <p class="fine" id="limit-hint">Custom names per account: empty means the default of ${customNamesLimit(null)}; at most ${MAX_CUSTOM_NAMES_OVERRIDE}. Linked nodes stay at ${LINKED_KEYS_PER_ACCOUNT} for every account.</p>
    </section>`,
  );
}

async function adminPost(c: Ctx, path: string, form: URLSearchParams): Promise<Response> {
  if (!isAdmin(c.user, c.env)) return forbidden(c);
  if (path === "/admin/upgrade") {
    const id = Number(form.get("id"));
    const decision = form.get("decision");
    if (!Number.isSafeInteger(id) || id <= 0 || (decision !== "approve" && decision !== "deny")) {
      return messagePage(c, 400, "Bad request", "Unknown request or decision.", "/settings/admin");
    }
    await accounts(c.env).decideUpgrade(id, decision === "approve", c.user!.sub);
    return redirect("/settings/admin");
  }
  if (path === "/admin/limits") {
    const sub = form.get("sub") ?? "";
    const raw = (form.get("limit") ?? "").trim();
    const limit = raw === "" ? null : /^\d{1,3}$/.test(raw) ? Number(raw) : NaN;
    if (sub.length < 1 || sub.length > 255 || (limit !== null && Number.isNaN(limit))) {
      return messagePage(c, 400, "Bad request", "Unknown account or limit.", "/settings/admin");
    }
    if (!(await accounts(c.env).setCustomNamesLimit(sub, limit))) {
      return messagePage(c, 400, "Not saved", `Use a whole number from 0 to ${MAX_CUSTOM_NAMES_OVERRIDE}, or leave it empty.`, "/settings/admin");
    }
    return redirect("/settings/admin");
  }
  const sub = form.get("sub") ?? "";
  const action = form.get("action");
  if (sub.length < 1 || sub.length > 255 || (action !== "suspend" && action !== "unsuspend")) {
    return messagePage(c, 400, "Bad request", "Unknown account or action.", "/settings/admin");
  }
  if (sub === c.user!.sub) return messagePage(c, 400, "Not allowed", "You cannot suspend your own account.", "/settings/admin");
  await setAccountSuspended(c.env, sub, action === "suspend");
  return redirect("/settings/admin");
}

// ------------------------------------------------------------- legal

function privacyBody(env: Env): Html {
  return html`<article class="legal">
  <h1>Privacy notice</h1>
  <p class="lede">This notice covers <code>${env.DASHBOARD_HOST}</code> and the public URL relay at <code>*.${env.BASE_DOMAIN}</code>, run by Tushar Pardhe for the quaxar project.</p>
  <h2>What we store</h2>
  <ul class="plain-list">
    <li>From Google sign-in: your Google account id (<code>sub</code>), email address, name and profile picture URL. We do not get your password or access to your Google data.</li>
    <li>The public keys of the nodes you link, and the public URL names they hold.</li>
    <li>For sessions and API keys, only a SHA-256 hash of the secret, never the secret itself.</li>
    <li>For the hosted API (<code>api.${env.BASE_DOMAIN}</code>): request counts per API key per day (last 31 days), and plan requests you send with their reason. Traffic to your own node's public URL is not counted per account.</li>
    <li>For abuse limits and the link approval page, source IP addresses (IPv6 shortened to the /64) of link requests and new node keys, and the country of link requests, for at most a day.</li>
  </ul>
  <p>The relay does not store the content of requests that pass through it. Cloudflare, which hosts the service, processes traffic under its own privacy policy.</p>
  <h2>What we do not do</h2>
  <p>We do not sell or share your data, show ads, or use it for anything other than running this service. If you request a paid hosted API plan, we use your email address to arrange payment. We use one cookie, for your session, and no trackers.</p>
  <h2>Deleting your data</h2>
  <p>Sign in and use "Delete my account" on the Settings page. It removes your account, sessions, API keys, usage records and plan requests at once, unlinks your nodes and frees your custom names. You can also email us.</p>
  <h2>Contact</h2>
  <p><a href="mailto:team@quaxar.xyz">team@quaxar.xyz</a></p>
</article>`;
}

function termsBody(env: Env): Html {
  return html`<article class="legal">
  <h1>Terms of use</h1>
  <p class="lede">quaxar public URLs (<code>&lt;name&gt;.${env.BASE_DOMAIN}</code>), the hosted API (<code>api.${env.BASE_DOMAIN}</code>) and this dashboard are offered as is, without warranty, uptime guarantee or SLA, free and paid plans alike. We may change or stop the service.</p>
  <ul class="plain-list">
    <li>Public URLs and custom names for nodes you run are free. We do not charge for them; fair-use limits apply.</li>
    <li>Use the relay only for nodes you run and for lawful purposes. Do not use it to attack, spam, phish or impersonate anyone.</li>
    <li>Custom names are first come, first served. We may block or reclaim names that are misleading or abusive, and suspend accounts that break these terms.</li>
    <li>Only the hosted API has paid plans. Limits and prices can change; the current ones are on the pricing page. Paid plans are granted by an administrator on request, and payment is arranged by email after approval. There is no automatic billing.</li>
    <li>You can delete your account at any time from the Settings page.</li>
  </ul>
  <p>Questions: <a href="mailto:team@quaxar.xyz">team@quaxar.xyz</a>. See also the <a href="/privacy">privacy notice</a>.</p>
</article>`;
}
