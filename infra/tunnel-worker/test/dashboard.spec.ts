import { env } from "cloudflare:workers";
import { runInDurableObject } from "cloudflare:test";
import { describe, expect, it } from "vitest";
import { escapeHtml, html, raw } from "../src/html";
import { REGISTRY_INSTANCE } from "../src/registry";
import { DASH, get, post, signIn } from "./google";
import { accountsStub, fetchWorker, freshName, linkKey, newKeypair, readyNode } from "./helpers";

const CSP =
  "default-src 'self'; img-src 'self' https://lh3.googleusercontent.com data:; frame-ancestors 'none'; " +
  "form-action 'self' https://accounts.google.com; base-uri 'none'";

function expectSecurityHeaders(res: Response): void {
  expect(res.headers.get("content-security-policy")).toBe(CSP);
  expect(res.headers.get("strict-transport-security")).toBe("max-age=31536000; includeSubDomains");
  expect(res.headers.get("x-content-type-options")).toBe("nosniff");
  expect(res.headers.get("referrer-policy")).toBe("strict-origin-when-cross-origin");
  expect(res.headers.get("x-frame-options")).toBe("DENY");
  expect(res.headers.get("permissions-policy")).toContain("camera=()");
}

describe("escape helper", () => {
  it("escapes every HTML-significant character", () => {
    expect(escapeHtml(`<script>alert("x")</script>&'\`=`)).toBe(
      "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;&amp;&#39;&#96;&#61;",
    );
    expect(escapeHtml(42)).toBe("42");
  });

  it("the html template escapes values but not nested html or raw", () => {
    const evil = '"><img src=x onerror=alert(1)>';
    const out = html`<a title="${evil}">${evil}${html`<b>${evil}</b>`}${raw("<i>ok</i>")}${[evil, null, false, undefined]}</a>`;
    expect(out.value).not.toContain("<img");
    expect(out.value).toContain("<b>&quot;&gt;&lt;img");
    expect(out.value).toContain("<i>ok</i>");
  });
});

describe("dashboard pages", () => {
  it("serve security headers everywhere and no-store on pages", async () => {
    const s = await signIn();
    for (const path of ["/", "/tokens", "/usage", "/plan", "/settings", "/settings/admin", "/link", "/privacy", "/terms", "/nope"]) {
      const res = await get(path, s);
      expectSecurityHeaders(res);
      expect(res.headers.get("cache-control"), path).toBe("no-store");
    }
    expectSecurityHeaders(await get("/"));
    const css = await get("/assets/dashboard.css");
    expect(css.status).toBe(200);
    expectSecurityHeaders(css);
    expect(await css.text()).toContain("oklch(52% 0.2 268)");
    expect((await get("/assets/logo-120.png")).status).toBe(200);
    expect((await get("/assets/DepartureMono-Regular.woff2")).status).toBe(200);
    for (const f of ["quaxar-mark.webp", "google-g.svg", "favicon-32.png", "apple-touch-icon.png", "site.webmanifest"]) {
      expect((await get(`/assets/${f}`)).status, f).toBe(200);
    }
    const ico = await get("/favicon.ico");
    expect(ico.status).toBe(200);
    expectSecurityHeaders(ico);
    expect((await get("/assets/../wrangler.jsonc")).status).toBe(404);
    expect((await get("/assets/secret.txt")).status).toBe(404);
  });

  it("pages have no inline script or style", async () => {
    const s = await signIn();
    const admin = await signIn({ email: "admin@example.com" });
    for (const [path, who] of [["/", s], ["/tokens", s], ["/usage", s], ["/plan", s], ["/settings", s], ["/settings/admin", admin], ["/privacy", s]] as const) {
      const text = await (await get(path, who)).text();
      expect(text).not.toMatch(/<script(?![^>]*\bsrc=)/);
      expect(text).not.toMatch(/\sstyle=/);
      expect(text).not.toMatch(/\son[a-z]+=/);
      if (["/tokens", "/plan", "/settings"].includes(path)) expect(text).toMatch(/<label for=/);
    }
  });

  it("assets are only served on the dashboard host", async () => {
    // On a node's name the path is just client traffic (no node here: 502).
    expect((await fetchWorker(`https://${freshName()}.quaxar.xyz/assets/dashboard.css`)).status).toBe(502);
  });

  it("privacy and terms are public, honest and give the contact", async () => {
    const privacy = await (await get("/privacy")).text();
    for (const s of ["Google account id", "email address", "profile picture", "public keys", "hash", "Request counts", "do not sell", "Delete my account", "team@quaxar.xyz"]) {
      expect(privacy).toContain(s);
    }
    expect(await (await get("/terms")).text()).toContain("team@quaxar.xyz");
  });

  it("never redirects to a user-supplied location", async () => {
    for (const next of ["//evil.example", "https://evil.example", "/\\evil.example", "javascript:alert(1)"]) {
      const res = await get(`/auth/start?next=${encodeURIComponent(next)}`);
      expect(new URL(res.headers.get("location")!).origin).toBe("https://accounts.google.com");
    }
    const s = await signIn({}, "//evil.example");
    expect(s.res.headers.get("location")).toBe("/");
  });
});

describe("CSRF", () => {
  const actions: [string, Record<string, string>][] = [
    ["/auth/logout", {}],
    ["/tokens/create", { name: "x" }],
    ["/tokens/revoke", { id: "00000000-0000-0000-0000-000000000000" }],
    ["/nodes/unlink", { key: "A".repeat(43) }],
    ["/link/approve", { code: "BCDF-GHJK" }],
    ["/link/deny", { code: "BCDF-GHJK" }],
    ["/plan/upgrade", { tier: "pro", reason: "x" }],
    ["/account/delete", { confirm: "delete" }],
    ["/admin/upgrade", { id: "1", decision: "approve" }],
    ["/admin/suspend", { sub: "x", action: "suspend" }],
  ];

  it("every POST needs the session's CSRF token and a same-origin Origin", async () => {
    const s = await signIn({ email: "admin@example.com" });
    const other = await signIn();
    for (const [path, fields] of actions) {
      expect((await post(path, fields, s, { withCsrf: false })).status, `${path} no csrf`).toBe(403);
      expect((await post(path, { ...fields, csrf: "wrong" }, s)).status, `${path} wrong csrf`).toBe(403);
      expect((await post(path, { ...fields, csrf: other.csrf }, s)).status, `${path} other session's csrf`).toBe(403);
      expect((await post(path, fields, s, { origin: "https://evil.example" })).status, `${path} cross-origin`).toBe(403);
      expect((await post(path, fields, s, { origin: "https://brave-otter-42.quaxar.xyz" })).status, `${path} sibling`).toBe(403);
      expect((await post(path, fields, s, { origin: null })).status, `${path} no origin`).toBe(403);
    }
    // Nothing happened: the session and the account are still there.
    expect(await (await get("/", s)).text()).toContain("Hello");
    expect(await accountsStub().listTokens(s.sub)).toEqual([]);
  });

  it("GET never changes state", async () => {
    const s = await signIn();
    for (const [path] of actions) await get(path, s);
    expect(await (await get("/", s)).text()).toContain("Hello");
  });
});

describe("admin", () => {
  it("is forbidden for a non-admin and for signed-out users", async () => {
    const s = await signIn({ email: "someone@example.com" });
    for (const path of ["/settings/admin", "/admin"]) {
      expect((await get(path, s)).status, path).toBe(403);
      const out = await get(path);
      expect(out.status, path).toBe(303);
      expect(out.headers.get("location"), path).toBe("/");
    }
    expect((await post("/admin/suspend", { sub: s.sub, action: "suspend" }, s)).status).toBe(403);
    expect((await post("/admin/upgrade", { id: "1", decision: "approve" }, s)).status).toBe(403);
    expect((await accountsStub().user(s.sub))?.suspended).toBe(false);
  });

  it("is forbidden for an admin email whose email_verified is false", async () => {
    const s = await signIn({ email: "admin@example.com" });
    expect((await get("/settings/admin", s)).status).toBe(200);
    const old = await get("/admin", s);
    expect(old.status).toBe(303);
    expect(old.headers.get("location")).toBe("/settings/admin");
    await runInDurableObject(accountsStub(), (_i, state) => {
      state.storage.sql.exec("UPDATE users SET email_verified = 0 WHERE sub = ?", s.sub);
    });
    const victim = await signIn();
    expect((await get("/settings/admin", s)).status).toBe(403);
    expect((await get("/admin", s)).status).toBe(403);
    expect(await (await get("/settings", s)).text()).not.toContain('href="/settings/admin"');
    expect((await post("/admin/suspend", { sub: victim.sub, action: "suspend" }, s)).status).toBe(403);
    expect((await accountsStub().user(victim.sub))?.suspended).toBe(false);
  });

  it("the Admin entry is only rendered for admins, and only inside Settings", async () => {
    const user = await signIn({ email: "someone@example.com" });
    for (const path of ["/", "/tokens", "/usage", "/plan", "/settings"]) {
      const text = await (await get(path, user)).text();
      expect(text, path).not.toContain('href="/settings/admin"');
      expect(text, path).not.toContain('href="/admin"');
      expect(text, path).not.toMatch(/>\s*Admin\s*</);
    }
    const admin = await signIn({ email: "admin@example.com" });
    for (const path of ["/", "/tokens", "/usage", "/plan"]) {
      const text = await (await get(path, admin)).text();
      expect(text, path).not.toContain('href="/settings/admin"');
      expect(text, path).not.toContain('href="/admin"');
    }
    const settings = await (await get("/settings", admin)).text();
    // No second navigation row: admins get an Admin section with one link.
    expect(settings).not.toContain("sub-tabs");
    expect(settings).toContain('<a class="btn-secondary" href="/settings/admin">Open admin</a>');
    // On the admin page, Settings is the current tab.
    const page = await (await get("/settings/admin", admin)).text();
    expect(page).toContain('<a href="/settings" aria-current="page">Settings</a>');
    expect(page).not.toContain("← Settings");
    expect(page).not.toContain("sub-tabs");
    expect(page).toContain("Pending upgrade requests");
  });

  it("admin actions return to the admin page inside Settings", async () => {
    const admin = await signIn({ email: "admin@example.com" });
    const victim = await signIn();
    const res = await post("/admin/suspend", { sub: victim.sub, action: "suspend" }, admin);
    expect(res.status).toBe(303);
    expect(res.headers.get("location")).toBe("/settings/admin");
    expect((await accountsStub().user(victim.sub))?.suspended).toBe(true);
    expect((await post("/admin/suspend", { sub: victim.sub, action: "unsuspend" }, admin)).headers.get("location")).toBe("/settings/admin");
  });

  it("upgrade requests: user asks, admin approves or denies", async () => {
    const user = await signIn();
    const reason = "<script>alert('reason')</script> I run an explorer";
    expect((await post("/plan/upgrade", { tier: "pro", reason }, user)).status).toBe(303);
    expect((await post("/plan/upgrade", { tier: "pro", reason: "again" }, user)).status).toBe(400);
    expect((await post("/plan/upgrade", { tier: "free", reason: "x" }, user)).status).toBe(400);
    const plan = await (await get("/plan", user)).text();
    expect(plan).toContain("pending");
    expect(plan).not.toContain("<script>alert");

    const admin = await signIn({ email: "admin@example.com" });
    const page = await (await get("/settings/admin", admin)).text();
    expect(page).toContain("&lt;script&gt;alert(&#39;reason&#39;)&lt;/script&gt;");
    expect(page).not.toContain("<script>alert");
    const { pending } = await accountsStub().listUpgrades();
    const mine = pending.find((r) => r.sub === user.sub)!;
    expect((await post("/admin/upgrade", { id: String(mine.id), decision: "approve" }, admin)).status).toBe(303);
    expect((await accountsStub().user(user.sub))?.tier).toBe("pro");

    expect((await post("/plan/upgrade", { tier: "standard", reason: "x" }, user)).status).toBe(303);
    const next = (await accountsStub().listUpgrades()).pending.find((r) => r.sub === user.sub)!;
    expect((await post("/admin/upgrade", { id: String(next.id), decision: "deny" }, admin)).status).toBe(303);
    expect((await accountsStub().user(user.sub))?.tier).toBe("pro");
    expect((await accountsStub().myUpgrades(user.sub)).map((r) => r.status)).toEqual(["denied", "approved"]);
  });

  it("rejects an upgrade reason over 1000 characters", async () => {
    const user = await signIn();
    expect((await post("/plan/upgrade", { tier: "pro", reason: "x".repeat(1001) }, user)).status).toBe(400);
    expect(await accountsStub().myUpgrades(user.sub)).toEqual([]);
  });
});

describe("XSS", () => {
  it("escapes a Google name and drops a non-Google avatar", async () => {
    const s = await signIn({
      name: '<script>alert("name")</script>',
      picture: "https://evil.example/x.png",
    });
    for (const path of ["/", "/settings"]) {
      const page = await (await get(path, s)).text();
      expect(page).not.toContain('<script>alert("name")');
      expect(page).toContain("&lt;script&gt;alert(&quot;name&quot;)&lt;/script&gt;");
      expect(page).not.toContain("evil.example");
    }
  });

  it("escapes a Google avatar URL", async () => {
    const s = await signIn({ picture: 'https://lh3.googleusercontent.com/a"><script>alert(1)</script>' });
    const page = await (await get("/settings", s)).text();
    expect(page).not.toContain("<script>alert(1)");
    expect(page).toContain("&quot;&gt;&lt;script&gt;");
  });

  it("escapes token names", async () => {
    const s = await signIn();
    await post("/tokens/create", { name: "<img src=x onerror=alert(1)>" }, s);
    const page = await (await get("/tokens", s)).text();
    expect(page).not.toContain("<img src=x");
  });
});

describe("settings", () => {
  it("requires sign-in", async () => {
    for (const path of ["/settings", "/settings/admin"]) {
      const res = await get(path);
      expect(res.status, path).toBe(303);
      expect(res.headers.get("location"), path).toBe("/");
    }
  });

  it("shows the account, sign out and account deletion; the overview no longer does", async () => {
    const s = await signIn({ name: "Ada Lovelace", picture: "https://lh3.googleusercontent.com/a/ada" });
    const page = await (await get("/settings", s)).text();
    // Email addresses carry <wbr> break hints before "@" and ".".
    expect(page.replaceAll("<wbr>", "")).toContain(s.email);
    for (const text of ["Ada Lovelace", "verified by Google", "Signed in with", "Google", "Account created", "Free", 'src="https://lh3.googleusercontent.com/a/ada"']) {
      expect(page, text).toContain(text);
    }
    const created = new Date((await accountsStub().user(s.sub))!.createdAt).toISOString().slice(0, 10);
    expect(page).toContain(`<time datetime="${created}">${created}</time>`);
    expect(page).toContain('action="/auth/logout"');
    expect(page).toContain('action="/account/delete"');
    expect(page).toContain("Type <strong>delete</strong> to confirm");
    expect(page).toMatch(/<a href="\/settings" aria-current="page">/);
    const overview = await (await get("/", s)).text();
    expect(overview).not.toContain('action="/account/delete"');
    expect(overview).not.toContain("Delete account");
    expect(overview).toContain('href="/settings"');
  });

  const headerLinks = (page: string) => {
    const header = /<header class="site-header">([\s\S]*?)<\/header>/.exec(page)![1]!;
    return { header, links: [...header.matchAll(/<a ([^>]*)>([^<]*(?:<img[^>]*><span>[^<]*<\/span>)?)<\/a>/g)].map((m) => m[1]) };
  };

  it("signed out, the header is the quaxar.xyz header with Dashboard as the current page", async () => {
    for (const page of [await (await get("/")).text(), await (await get("/privacy")).text()]) {
      const { header, links } = headerLinks(page);
      expect(links).toEqual([
        'class="brand" href="https://quaxar.xyz/"',
        'href="https://quaxar.xyz/why"',
        'href="https://quaxar.xyz/improvements"',
        'href="https://quaxar.xyz/benchmarks"',
        'href="https://quaxar.xyz/run"',
        'aria-current="page" href="/"',
      ]);
      expect(header).toContain(">Dashboard</a>");
    }
  });

  it("signed in, there is one navbar: the header carries the dashboard sections", async () => {
    const s = await signIn();
    const page = await (await get("/usage", s)).text();
    const { header, links } = headerLinks(page);
    expect(links).toEqual([
      'class="brand" href="https://quaxar.xyz/"',
      'href="/"',
      'href="/tokens"',
      'href="/usage" aria-current="page"',
      'href="/plan"',
      'href="/settings"',
      'class="nav-site" href="https://quaxar.xyz/"',
    ]);
    // No eyebrow, no "signed in as" line: the heading comes right after the header.
    for (const path of ["/", "/tokens", "/usage", "/plan", "/settings"]) {
      const body = /<main[\s\S]*<\/main>/.exec(await (await get(path, s)).text())![0];
      expect(body, path).not.toContain('class="kicker"');
      expect(body, path).not.toContain("Signed in as");
    }
    // No second navigation bar under the header.
    const main = /<main[\s\S]*<\/main>/.exec(page)![0];
    expect(main).not.toContain('aria-label="Dashboard"');
    expect(main).not.toContain("dash-tabs");
    // Nothing about the signed-in user lives in the header.
    expect(header).not.toContain("avatar");
    expect(header).not.toContain("Sign out");
  });
});

describe("account deletion", () => {
  it("removes the user, sessions, tokens, usage, upgrades, linked keys and frees custom names", async () => {
    const s = await signIn();
    await post("/tokens/create", { name: "t" }, s);
    await post("/plan/upgrade", { tier: "pro", reason: "please" }, s);
    const kp = await newKeypair();
    await linkKey(kp, s.sub);
    const name = freshName();
    const live = await readyNode(kp, { name, link: false });
    const id = (await accountsStub().listTokens(s.sub))[0]!.id;
    await accountsStub().addUsage([{ id, day: "2026-12-01", n: 3 }]);

    expect((await post("/account/delete", { confirm: "nope" }, s)).status).toBe(400);
    const res = await post("/account/delete", { confirm: "delete" }, s);
    expect(res.status).toBe(200);
    expect(res.headers.getSetCookie().join("\n")).toMatch(/__Host-qx_session=; [^\n]*Max-Age=0/);

    await runInDurableObject(accountsStub(), (_i, state) => {
      const count = (sql: string, ...a: string[]) => state.storage.sql.exec<{ n: number }>(sql, ...a).one().n;
      expect(count("SELECT COUNT(*) AS n FROM users WHERE sub = ?", s.sub)).toBe(0);
      expect(count("SELECT COUNT(*) AS n FROM sessions WHERE sub = ?", s.sub)).toBe(0);
      expect(count("SELECT COUNT(*) AS n FROM tokens WHERE sub = ?", s.sub)).toBe(0);
      expect(count("SELECT COUNT(*) AS n FROM usage WHERE token_id = ?", id)).toBe(0);
      expect(count("SELECT COUNT(*) AS n FROM upgrades WHERE sub = ?", s.sub)).toBe(0);
      expect(count("SELECT COUNT(*) AS n FROM linked_keys WHERE sub = ?", s.sub)).toBe(0);
    });
    expect((await live.peer.closed).code).toBe(1000);
    expect(await env.REGISTRY.getByName(REGISTRY_INSTANCE).ownerOf(name)).toBeNull();
    // The name is free for anyone, and the old session is dead.
    const taker = await readyNode(await newKeypair(), { name });
    taker.peer.ws.close();
    expect(await (await get("/", s)).text()).toContain("Sign in with Google");
  });
});

describe("routing", () => {
  it("the dashboard host is never proxied to a tunnel", async () => {
    const res = await fetchWorker(`${DASH}/`, { headers: { upgrade: "websocket" } });
    expect(res.status).toBe(200);
    expect(await res.text()).toContain("Sign in");
  });
});
