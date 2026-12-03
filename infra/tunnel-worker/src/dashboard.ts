// dashboard.<base>: Google sign-in, linked nodes, API tokens, usage, plan,
// link approval, admin. Server-rendered HTML, no inline script or style.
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
import { REGISTRY_INSTANCE } from "./registry";
import { MAX_CUSTOM_NAMES, MAX_LINKED_KEYS, TIER_LIMITS, isTier, utcDay, type Tier } from "./tiers";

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

function view(c: Ctx, status: number, title: string, current: string, body: Html, cookies: string[] = []) {
  return htmlResponse(status, page({ title, user: nav(c), csrf: c.csrf, current, body }), cookies);
}

function messagePage(c: Ctx, status: number, title: string, message: string, back = "/"): Response {
  return view(
    c,
    status,
    title,
    "",
    html`<section class="card"><h1>${title}</h1><p>${message}</p><p><a href="${back}">Back</a></p></section>`,
  );
}

function csrfField(c: Ctx): Html {
  return html`<input type="hidden" name="csrf" value="${c.csrf}">`;
}

const accounts = (env: Env) => env.ACCOUNTS.getByName(ACCOUNTS_INSTANCE);
const registry = (env: Env) => env.REGISTRY.getByName(REGISTRY_INSTANCE);

// ------------------------------------------------------------- entry

export async function handleDashboard(request: Request, url: URL, env: Env): Promise<Response> {
  const path = url.pathname;
  const method = request.method;

  if (path.startsWith("/assets/")) return serveAsset(request, path, env);
  if (method !== "GET" && method !== "HEAD" && method !== "POST") {
    return new Response("method not allowed\n", { status: 405, headers: headers({ allow: "GET, POST" }) });
  }
  if (path === "/privacy" || path === "/terms") {
    const body = path === "/privacy" ? privacyBody(env) : termsBody(env);
    return htmlResponse(200, page({ title: path === "/privacy" ? "Privacy" : "Terms", user: null, body }));
  }

  const cfg = oidcConfig(env);
  if (cfg === null) {
    return htmlResponse(
      503,
      page({
        title: "Sign-in is not configured",
        user: null,
        body: html`<section class="card"><h1>Sign-in is not configured</h1>
          <p>The dashboard needs its Google sign-in settings before anyone can use it.
          Random public URLs keep working without an account.</p></section>`,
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
    case "/tokens":
      return user ? tokensPage(c, null) : redirect("/");
    case "/usage":
      return user ? usagePage(c) : redirect("/");
    case "/plan":
      return user ? planPage(c, null) : redirect("/");
    case "/admin":
      return adminPage(c);
    default:
      return messagePage(c, 404, "Not found", "There is no page at this address.");
  }
}

async function serveAsset(request: Request, path: string, env: Env): Promise<Response> {
  const file = path.slice("/assets/".length);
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

function signInPage(c: Ctx, next: string): Response {
  const href = next ? `/auth/start?next=${next}` : "/auth/start";
  return view(
    c,
    200,
    "Sign in",
    "/",
    html`<section class="hero">
      <p class="kicker">quaxar public URLs</p>
      <h1>Sign in to the quaxar dashboard</h1>
      <p class="lede">Link your nodes, claim custom names like <code>my-node.quaxar.xyz</code>,
      and create API tokens with higher limits. Random names stay free without an account.</p>
      <p><a class="button" href="${href}">Sign in with Google</a></p>
      <p class="muted">We only ask Google for your name, email address and profile picture.
      See the <a href="/privacy">privacy notice</a>.</p>
    </section>`,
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
    view(
      c,
      400,
      "Sign-in failed",
      "",
      html`<section class="card"><h1>Sign-in failed</h1><p>${msg}</p>
        <p><a class="button" href="/auth/start">Try again</a></p></section>`,
      [clear],
    );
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
      if (user.suspended) return messagePage(c, 403, "Account suspended", "Suspended accounts cannot create tokens.");
      const name = (form.get("name") ?? "").trim();
      if (name.length < 1 || name.length > 64 || /[\u0000-\u001f\u007f]/.test(name)) {
        return tokensPage(c, { error: "Give the token a name of 1 to 64 characters." });
      }
      const secret = newApiToken();
      const res = await accounts(c.env).createToken(user.sub, name, await sha256Hex(secret), secret.slice(0, 7));
      if (!res.ok) return tokensPage(c, { error: res.message });
      return tokensPage(c, { secret, name });
    }

    case "/tokens/revoke": {
      const id = form.get("id") ?? "";
      if (UUID_RE.test(id)) await accounts(c.env).revokeToken(user.sub, id);
      return redirect("/tokens");
    }

    case "/nodes/unlink": {
      // A suspended account keeps its keys: unlinking (and relinking the key
      // elsewhere) must not be a way out of the suspension.
      if (user.suspended) {
        return messagePage(c, 403, "Account suspended", "Suspended accounts cannot unlink nodes. Contact tpardhe@gmail.com.");
      }
      const key = form.get("key") ?? "";
      if (isPublicKey(key) && (await accounts(c.env).unlinkForUser(user.sub, key))) {
        await detachAndEvict(c.env, key);
      }
      return redirect("/");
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
        html`<section class="card"><h1>${approve ? "Node linked" : "Link denied"}</h1>
          <p>${approve
            ? html`The node with key <code>${fingerprint(res.pubkey)}</code> is now linked to your account. The CLI will notice within a few seconds.`
            : "The node was not linked. The CLI will report that the request was denied."}</p>
          <p><a href="/">Back to the overview</a></p></section>`,
      );
    }

    case "/plan/upgrade": {
      if (user.suspended) return messagePage(c, 403, "Account suspended", "Suspended accounts cannot request upgrades.");
      const tier = form.get("tier");
      const reason = (form.get("reason") ?? "").trim();
      if (!isTier(tier) || tier === "free") return planPage(c, "Pick the Standard or Pro tier.");
      if (reason.length < 1 || reason.length > REASON_MAX) {
        return planPage(c, `Describe what you need in 1 to ${REASON_MAX} characters.`);
      }
      const res = await accounts(c.env).requestUpgrade(user.sub, tier, reason);
      if (!res.ok) return planPage(c, res.message);
      return redirect("/plan");
    }

    case "/account/delete": {
      if (user.suspended) {
        return messagePage(c, 403, "Account suspended", "Suspended accounts cannot be deleted from the dashboard. Contact tpardhe@gmail.com.");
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
          body: html`<section class="card"><h1>Account deleted</h1>
            <p>Your account, sessions, API tokens, usage records and upgrade requests are gone,
            your nodes are unlinked and your custom names are free again.</p></section>`,
        }),
        [clearCookie(SESSION_COOKIE)],
      );
    }

    case "/admin/upgrade":
    case "/admin/suspend":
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

async function overview(c: Ctx): Promise<Response> {
  const user = c.user!;
  const keys = await accounts(c.env).linkedKeys(user.sub);
  const names = await registry(c.env).namesForKeys(keys.map((k) => k.pubkey));
  const byKey = new Map(names.map((n) => [n.key, n]));
  const rows: Html[] = [];
  for (const k of keys) {
    const n = byKey.get(k.pubkey);
    let online = false;
    if (n) {
      try {
        online = (await c.env.TUNNEL.getByName(n.name).status()).online;
      } catch {
        online = false;
      }
    }
    rows.push(html`<tr>
      <td><code>${fingerprint(k.pubkey)}</code></td>
      <td>${n ? html`<a href="https://${n.name}.${c.env.BASE_DOMAIN}">${n.name}</a> <span class="tag">${n.custom ? "custom" : "random"}</span>` : html`<span class="muted">no name yet</span>`}</td>
      <td>${n ? html`<span class="${online ? "ok" : "muted"}">${online ? "online" : "offline"}</span>` : ""}</td>
      <td>${formatTime(k.linkedAt)}</td>
      <td><form method="post" action="/nodes/unlink">${csrfField(c)}
        <input type="hidden" name="key" value="${k.pubkey}">
        <button type="submit" class="button-quiet" aria-label="Unlink node ${fingerprint(k.pubkey)}">Unlink</button></form></td>
    </tr>`);
  }
  const custom = names.filter((n) => n.custom).length;
  return view(
    c,
    200,
    "Overview",
    "/",
    html`${user.suspended ? html`<p class="banner" role="alert">This account is suspended. Its custom names are offline and its API tokens are refused. Contact tpardhe@gmail.com.</p>` : ""}
    <section>
      <p class="kicker">Overview</p>
      <h1>Hello, ${user.name || user.email}</h1>
      <p class="muted">Signed in as ${user.email}. Plan: ${TIER_LIMITS[user.tier].label}.
      Custom names: ${custom} of ${MAX_CUSTOM_NAMES}. Linked nodes: ${keys.length} of ${MAX_LINKED_KEYS}.</p>
    </section>
    <section class="card">
      <h2>Linked nodes</h2>
      ${keys.length === 0
        ? html`<p>No nodes yet. On your node, run <code>quaxar public-url login</code> and open the link it prints.</p>`
        : html`<div class="table-wrap"><table>
          <caption class="sr-only">Linked nodes</caption>
          <thead><tr><th scope="col">Key</th><th scope="col">Name</th><th scope="col">Status</th><th scope="col">Linked</th><th scope="col"><span class="sr-only">Actions</span></th></tr></thead>
          <tbody>${rows}</tbody></table></div>
          <p class="muted">To link another node, run <code>quaxar public-url login</code> on it.</p>`}
    </section>
    <section class="card danger">
      <h2>Delete account</h2>
      <p>Deletes your account, sessions, API tokens and usage, unlinks your nodes and frees your custom names. This cannot be undone.</p>
      <form method="post" action="/account/delete" class="stack">${csrfField(c)}
        <label for="confirm">Type <strong>delete</strong> to confirm</label>
        <input id="confirm" name="confirm" type="text" autocomplete="off" required>
        <button type="submit" class="button-danger">Delete my account</button>
      </form>
    </section>`,
  );
}

async function tokensPage(
  c: Ctx,
  notice: { secret: string; name: string } | { error: string } | null,
): Promise<Response> {
  const tokens = await accounts(c.env).listTokens(c.user!.sub);
  const created =
    notice && "secret" in notice
      ? html`<section class="card highlight" aria-live="polite">
          <h2>Token "${notice.name}" created</h2>
          <p>Copy it now. It is shown only once; we keep only a hash.</p>
          <p><code id="new-token" class="secret">${notice.secret}</code>
          <button type="button" class="button-quiet" data-copy="new-token">Copy</button></p>
          <p class="muted">Send it as <code>x-quaxar-token: &lt;token&gt;</code> or <code>Authorization: Bearer &lt;token&gt;</code>.</p>
        </section>`
      : "";
  const error = notice && "error" in notice ? html`<p class="banner" role="alert">${notice.error}</p>` : "";
  return view(
    c,
    notice && "error" in notice ? 400 : 200,
    "API tokens",
    "/tokens",
    html`${created}${error}
    <section>
      <p class="kicker">API tokens</p>
      <h1>API tokens</h1>
      <p class="muted">Tokens raise your limits on any <code>&lt;name&gt;.${c.env.BASE_DOMAIN}</code> URL. The relay reads the header and never forwards it to the node.</p>
    </section>
    <section class="card">
      <h2>Create a token</h2>
      <form method="post" action="/tokens/create" class="row">${csrfField(c)}
        <label for="token-name">Name</label>
        <input id="token-name" name="name" type="text" maxlength="64" required placeholder="e.g. my explorer">
        <button type="submit" class="button">Create token</button>
      </form>
    </section>
    <section class="card">
      <h2>Your tokens</h2>
      ${tokens.length === 0
        ? html`<p class="muted">No tokens yet.</p>`
        : html`<div class="table-wrap"><table>
        <thead><tr><th scope="col">Name</th><th scope="col">Token</th><th scope="col">Created</th><th scope="col">Last used</th><th scope="col">Status</th></tr></thead>
        <tbody>${tokens.map(
          (t) => html`<tr>
            <td>${t.name}</td><td><code>${t.prefix}…</code></td><td>${formatTime(t.createdAt)}</td><td>${formatTime(t.lastUsed)}</td>
            <td>${t.revokedAt !== null
              ? html`<span class="muted">revoked</span>`
              : html`<form method="post" action="/tokens/revoke">${csrfField(c)}<input type="hidden" name="id" value="${t.id}">
                <button type="submit" class="button-quiet" aria-label="Revoke token ${t.name}">Revoke</button></form>`}</td>
          </tr>`,
        )}</tbody></table></div>`}
    </section>`,
  );
}

async function usagePage(c: Ctx): Promise<Response> {
  const rows = await accounts(c.env).usage(c.user!.sub);
  const today = utcDay(Date.now());
  const limits = TIER_LIMITS[c.user!.tier];
  return view(
    c,
    200,
    "Usage",
    "/usage",
    html`<section>
      <p class="kicker">Usage</p>
      <h1>Requests per day</h1>
      <p class="muted">Last 30 days, per token, UTC days. Counts are flushed about once a minute, so today's numbers can lag a little.
      Your plan allows ${formatNumber(limits.perDay)} requests per day for the whole account (all tokens together).</p>
    </section>
    <section class="card">
      ${rows.length === 0
        ? html`<p class="muted">No token requests yet.</p>`
        : html`<div class="table-wrap"><table>
        <thead><tr><th scope="col">Day</th><th scope="col">Token</th><th scope="col" class="num">Requests</th></tr></thead>
        <tbody>${rows.map(
          (r) => html`<tr${r.day === today ? raw(' class="today"') : ""}><td>${r.day}</td><td>${r.tokenName}</td><td class="num">${formatNumber(r.count)}</td></tr>`,
        )}</tbody></table></div>`}
    </section>`,
  );
}

async function planPage(c: Ctx, error: string | null): Promise<Response> {
  const user = c.user!;
  const requests = await accounts(c.env).myUpgrades(user.sub);
  const pending = requests.some((r) => r.status === "pending");
  const tierRow = (t: Tier) => {
    const l = TIER_LIMITS[t];
    return html`<tr${t === user.tier ? raw(' class="today"') : ""}><td>${l.label}${t === user.tier ? " (current)" : ""}</td>
      <td class="num">${formatNumber(l.rps)}</td><td class="num">${formatNumber(l.perDay)}</td><td class="num">${l.maxTokens}</td><td>${t === "free" ? "free" : "on request"}</td></tr>`;
  };
  return view(
    c,
    error ? 400 : 200,
    "Plan",
    "/plan",
    html`${error ? html`<p class="banner" role="alert">${error}</p>` : ""}
    <section>
      <p class="kicker">Plan</p>
      <h1>Your plan: ${TIER_LIMITS[user.tier].label}</h1>
    </section>
    <section class="card">
      <h2>Tiers</h2>
      <div class="table-wrap"><table>
        <thead><tr><th scope="col">Tier</th><th scope="col" class="num">Requests/s per token</th><th scope="col" class="num">Requests/day per account</th><th scope="col" class="num">API tokens</th><th scope="col">Price</th></tr></thead>
        <tbody><tr><td>Anonymous (no token)</td><td class="num">10 per IP per name</td><td class="num">none</td><td class="num">0</td><td>free</td></tr>
        ${tierRow("free")}${tierRow("standard")}${tierRow("pro")}</tbody>
      </table></div>
      <p class="muted">Per-name limits (50 requests/s, 200 WebSockets) apply on top.</p>
    </section>
    <section class="card">
      <h2>Request an upgrade</h2>
      ${pending
        ? html`<p>You have a pending request. We will look at it soon.</p>`
        : html`<form method="post" action="/plan/upgrade" class="stack">${csrfField(c)}
          <label for="tier">Tier</label>
          <select id="tier" name="tier" required>
            <option value="standard">Standard</option>
            <option value="pro">Pro</option>
          </select>
          <label for="reason">What do you need it for? (up to ${REASON_MAX} characters)</label>
          <textarea id="reason" name="reason" maxlength="${REASON_MAX}" rows="5" required></textarea>
          <button type="submit" class="button">Send request</button>
        </form>`}
      ${requests.length > 0
        ? html`<h3>Your requests</h3><ul class="plain">${requests.map(
            (r) => html`<li>${formatTime(r.createdAt)}: ${TIER_LIMITS[r.tier].label}, <strong>${r.status}</strong><br><span class="muted">${r.reason}</span></li>`,
          )}</ul>`
        : ""}
    </section>`,
  );
}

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
      html`<section class="hero"><p class="kicker">Link a node</p>
        <h1>Sign in to link your node</h1>
        <p>Code <code>${code}</code>. Sign in with Google, then check the key and approve.</p>
        <p><a class="button" href="/auth/start?next=${code}">Sign in with Google</a></p></section>`,
    );
  }
  // Entering a code is a POST with CSRF: only POSTs look a code up and count
  // wrong codes, so a cross-site link to /link?code=... cannot lock linking.
  const enterForm = html`<form method="post" action="/link/review" class="row">${csrfField(c)}
      <label for="code">Code from the CLI</label>
      <input id="code" name="code" type="text" inputmode="text" autocomplete="off" maxlength="9" placeholder="ABCD-EFGH" required>
      <button type="submit" class="button">Continue</button></form>`;
  if (result && !result.ok) {
    return view(c, result.code === "rate_limited" ? 429 : 400, "Link a node", "",
      html`<section class="card"><h1>Link a node</h1><p class="banner" role="alert">${result.message}</p>${enterForm}</section>`);
  }
  if (code === null) {
    return view(c, 200, "Link a node", "",
      html`<section class="card"><h1>Link a node</h1><p>Run <code>quaxar public-url login</code> on the node and enter the code it prints.</p>${enterForm}</section>`);
  }
  // GET with a code: show it and ask to continue. No lookup here.
  return view(
    c,
    200,
    "Link a node",
    "",
    html`<section class="card">
      <p class="kicker">Link a node</p>
      <h1>Link a node to your account</h1>
      <p>Code <code class="big">${code}</code></p>
      <p class="banner" role="alert">Only continue if you just ran <code>quaxar public-url login</code> on your own machine and it printed this code.</p>
      <form method="post" action="/link/review" class="row">${csrfField(c)}
        <input type="hidden" name="code" value="${code}">
        <button type="submit" class="button">Continue</button></form>
    </section>`,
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
    html`<section class="card">
      <p class="kicker">Link a node</p>
      <h1>Link this node to your account?</h1>
      <p class="banner" role="alert">Only approve if you just ran <code>quaxar public-url login</code> on your own machine.
      Someone who sent you this link or code could otherwise take over your account's custom names.</p>
      <dl class="facts">
        <dt>Code</dt><dd><code>${found.userCode}</code></dd>
        <dt>Node key fingerprint</dt><dd><code class="big">${fingerprint(found.pubkey)}</code></dd>
        <dt>Requested from</dt><dd><code>${found.fromIp || "unknown"}</code>${found.country ? html` (${found.country})` : ""}</dd>
        <dt>Requested at</dt><dd>${formatTime(found.createdAt)}</dd>
        <dt>Expires</dt><dd>${formatTime(found.expiresAt)}</dd>
      </dl>
      <p>Check that the code and fingerprint match what <code>quaxar public-url login</code> printed, and that the address and country are yours. Approve only nodes you run.</p>
      <div class="row">
        <form method="post" action="/link/approve">${csrfField(c)}<input type="hidden" name="code" value="${found.userCode}">
          <button type="submit" class="button">Approve</button></form>
        <form method="post" action="/link/deny">${csrfField(c)}<input type="hidden" name="code" value="${found.userCode}">
          <button type="submit" class="button-quiet">Deny</button></form>
      </div>
    </section>`,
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
    "/admin",
    html`<section><p class="kicker">Admin</p><h1>Upgrade requests and accounts</h1></section>
    <section class="card">
      <h2>Pending upgrade requests</h2>
      ${pending.length === 0
        ? html`<p class="muted">None.</p>`
        : html`<ul class="plain">${pending.map(
            (r) => html`<li class="request">
              <p><strong>${r.name || r.email}</strong> (${r.email}): ${TIER_LIMITS[r.currentTier].label} → ${TIER_LIMITS[r.tier].label}, ${formatTime(r.createdAt)}</p>
              <p class="reason">${r.reason}</p>
              <div class="row">
                <form method="post" action="/admin/upgrade">${csrfField(c)}<input type="hidden" name="id" value="${r.id}"><input type="hidden" name="decision" value="approve">
                  <button type="submit" class="button">Approve</button></form>
                <form method="post" action="/admin/upgrade">${csrfField(c)}<input type="hidden" name="id" value="${r.id}"><input type="hidden" name="decision" value="deny">
                  <button type="submit" class="button-quiet">Deny</button></form>
              </div></li>`,
          )}</ul>`}
      ${recent.length > 0
        ? html`<h3>Recent decisions</h3><ul class="plain">${recent.map(
            (r) => html`<li>${r.email}: ${TIER_LIMITS[r.tier].label} <strong>${r.status}</strong> ${formatTime(r.decidedAt)}</li>`,
          )}</ul>`
        : ""}
    </section>
    <section class="card">
      <h2>Accounts</h2>
      <div class="table-wrap"><table>
        <thead><tr><th scope="col">Email</th><th scope="col">Name</th><th scope="col">Tier</th><th scope="col">Nodes</th><th scope="col">Created</th><th scope="col">State</th></tr></thead>
        <tbody>${users.map(
          (u) => html`<tr><td>${u.email}</td><td>${u.name}</td><td>${TIER_LIMITS[u.tier].label}</td><td class="num">${u.keys}</td><td>${formatTime(u.createdAt)}</td>
            <td><form method="post" action="/admin/suspend">${csrfField(c)}<input type="hidden" name="sub" value="${u.sub}">
              <input type="hidden" name="action" value="${u.suspended ? "unsuspend" : "suspend"}">
              <button type="submit" class="${u.suspended ? "button-quiet" : "button-danger"}" aria-label="${u.suspended ? "Unsuspend" : "Suspend"} ${u.email}">${u.suspended ? "Unsuspend" : "Suspend"}</button></form></td></tr>`,
        )}</tbody></table></div>
    </section>`,
  );
}

async function adminPost(c: Ctx, path: string, form: URLSearchParams): Promise<Response> {
  if (!isAdmin(c.user, c.env)) return forbidden(c);
  if (path === "/admin/upgrade") {
    const id = Number(form.get("id"));
    const decision = form.get("decision");
    if (!Number.isSafeInteger(id) || id <= 0 || (decision !== "approve" && decision !== "deny")) {
      return messagePage(c, 400, "Bad request", "Unknown request or decision.", "/admin");
    }
    await accounts(c.env).decideUpgrade(id, decision === "approve", c.user!.sub);
    return redirect("/admin");
  }
  const sub = form.get("sub") ?? "";
  const action = form.get("action");
  if (sub.length < 1 || sub.length > 255 || (action !== "suspend" && action !== "unsuspend")) {
    return messagePage(c, 400, "Bad request", "Unknown account or action.", "/admin");
  }
  if (sub === c.user!.sub) return messagePage(c, 400, "Not allowed", "You cannot suspend your own account.", "/admin");
  await setAccountSuspended(c.env, sub, action === "suspend");
  return redirect("/admin");
}

// ------------------------------------------------------------- legal

function privacyBody(env: Env): Html {
  return html`<article class="card prose">
  <p class="kicker">Privacy</p>
  <h1>Privacy notice</h1>
  <p>This notice covers <code>${env.DASHBOARD_HOST}</code> and the public URL relay at <code>*.${env.BASE_DOMAIN}</code>, run by Tushar Pardhe for the quaxar project.</p>
  <h2>What we store</h2>
  <ul>
    <li>From Google sign-in: your Google account id (<code>sub</code>), email address, name and profile picture URL. We do not get your password or access to your Google data.</li>
    <li>The public keys of the nodes you link, and the public URL names they hold.</li>
    <li>For sessions and API tokens, only a SHA-256 hash of the secret, never the secret itself.</li>
    <li>Request counts per API token per day (last 31 days), and upgrade requests you send with their reason.</li>
    <li>For abuse limits and the link approval page, source IP addresses (IPv6 shortened to the /64) of link requests and new node keys, and the country of link requests, for at most a day.</li>
  </ul>
  <p>The relay does not store the content of requests that pass through it. Cloudflare, which hosts the service, processes traffic under its own privacy policy.</p>
  <h2>What we do not do</h2>
  <p>We do not sell or share your data, show ads, or use it for anything other than running this service. We use one cookie, for your session, and no trackers.</p>
  <h2>Deleting your data</h2>
  <p>Sign in and use "Delete my account" on the overview page. It removes your account, sessions, tokens, usage records and upgrade requests at once, unlinks your nodes and frees your custom names. You can also email us.</p>
  <h2>Contact</h2>
  <p><a href="mailto:tpardhe@gmail.com">tpardhe@gmail.com</a></p>
</article>`;
}

function termsBody(env: Env): Html {
  return html`<article class="card prose">
  <p class="kicker">Terms</p>
  <h1>Terms of use</h1>
  <p>quaxar public URLs (<code>*.${env.BASE_DOMAIN}</code>) and this dashboard are a free service offered as is, without warranty or uptime guarantee. We may change or stop it.</p>
  <ul>
    <li>Use it only for nodes you run and for lawful purposes. Do not use it to attack, spam, phish or impersonate anyone.</li>
    <li>Custom names are first come, first served. We may block or reclaim names that are misleading or abusive, and suspend accounts that break these terms.</li>
    <li>Limits and tiers can change. Paid tiers are granted on request; there is no automatic billing.</li>
    <li>You can delete your account at any time from the overview page.</li>
  </ul>
  <p>Questions: <a href="mailto:tpardhe@gmail.com">tpardhe@gmail.com</a>. See also the <a href="/privacy">privacy notice</a>.</p>
</article>`;
}
