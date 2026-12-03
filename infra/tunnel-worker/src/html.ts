// HTML output for the dashboard. Every interpolated value goes through
// `escapeHtml` unless it is already an `Html` value built by `html`.

const ESCAPES: Readonly<Record<string, string>> = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&#39;",
  "`": "&#96;",
  "=": "&#61;",
};

/** Escapes text for HTML element content and quoted attribute values. */
export function escapeHtml(value: unknown): string {
  return String(value).replace(/[&<>"'`=]/g, (c) => ESCAPES[c]!);
}

/** Markup that is already safe. Only `html` and `raw` create it. */
export class Html {
  constructor(readonly value: string) {}
  toString(): string {
    return this.value;
  }
}

function render(v: unknown): string {
  if (v instanceof Html) return v.value;
  if (v === null || v === undefined || v === false) return "";
  if (Array.isArray(v)) return v.map(render).join("");
  return escapeHtml(v);
}

/** Tagged template: literal parts are trusted, values are escaped. */
export function html(strings: TemplateStringsArray, ...values: unknown[]): Html {
  let out = strings[0] ?? "";
  for (let i = 0; i < values.length; i++) out += render(values[i]) + (strings[i + 1] ?? "");
  return new Html(out);
}

/** Trusted constant markup (never pass user data). */
export function raw(s: string): Html {
  return new Html(s);
}

export const DASHBOARD_CSP =
  "default-src 'self'; img-src 'self' https://lh3.googleusercontent.com data:; " +
  "frame-ancestors 'none'; form-action 'self' https://accounts.google.com; base-uri 'none'";

/** Headers on every dashboard response. */
export const DASHBOARD_HEADERS: Readonly<Record<string, string>> = {
  "content-security-policy": DASHBOARD_CSP,
  "strict-transport-security": "max-age=31536000; includeSubDomains",
  "x-content-type-options": "nosniff",
  "referrer-policy": "strict-origin-when-cross-origin",
  "x-frame-options": "DENY",
  "permissions-policy": "camera=(), microphone=(), geolocation=(), payment=(), usb=()",
  "cross-origin-opener-policy": "same-origin",
};

export interface NavUser {
  name: string;
  email: string;
  picture: string | null;
  admin: boolean;
}

export interface PageOptions {
  title: string;
  user: NavUser | null;
  csrf?: string;
  /** Path of the current page, for aria-current. */
  current?: string;
  body: Html;
}

/** Dashboard sections (second header row, signed in only). */
const NAV: readonly [string, string][] = [
  ["/", "Overview"],
  ["/tokens", "API tokens"],
  ["/usage", "Usage"],
  ["/plan", "Plan"],
];

/** The quaxar.xyz header links, in the site's order. */
const SITE_NAV: readonly [string, string][] = [
  ["https://quaxar.xyz/why", "Why Rust"],
  ["https://quaxar.xyz/improvements", "Improvements"],
  ["https://quaxar.xyz/benchmarks", "Benchmarks"],
  ["https://quaxar.xyz/run", "Run a node"],
];

/** Bumped when an asset changes so browsers drop the cached copy. */
const ASSET_VERSION = "4";

function navLink(href: string, label: string, current: string | undefined): Html {
  return html`<a href="${href}"${current === href ? raw(' aria-current="page"') : ""}>${label}</a>`;
}

export function page(o: PageOptions): Html {
  const v = ASSET_VERSION;
  const subnav = o.user
    ? html`<nav class="subnav" aria-label="Dashboard">
    <div class="subnav-links">${NAV.map(([href, label]) => navLink(href, label, o.current))}${o.user.admin ? navLink("/admin", "Admin", o.current) : ""}</div>
    <div class="who">
      ${o.user.picture
        ? html`<img class="avatar" src="${o.user.picture}" alt="" width="24" height="24" referrerpolicy="no-referrer">`
        : ""}
      <span class="who-name">${o.user.name || o.user.email}</span>
      <form method="post" action="/auth/logout">
        <input type="hidden" name="csrf" value="${o.csrf ?? ""}">
        <button type="submit" class="link-button">Sign out</button>
      </form>
    </div>
  </nav>`
    : "";
  return html`<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<meta name="robots" content="noindex">
<meta name="theme-color" content="#f7f5ef">
<title>${o.title} · quaxar dashboard</title>
<link rel="icon" href="/favicon.ico?v=${v}" sizes="any">
<link rel="icon" href="/assets/favicon-32.png?v=${v}" type="image/png" sizes="32x32">
<link rel="icon" href="/assets/favicon-16.png?v=${v}" type="image/png" sizes="16x16">
<link rel="apple-touch-icon" href="/assets/apple-touch-icon.png?v=${v}" sizes="180x180">
<link rel="manifest" href="/assets/site.webmanifest?v=${v}">
<link rel="stylesheet" href="/assets/dashboard.css?v=${v}">
<script src="/assets/dashboard.js?v=${v}" defer></script>
</head>
<body>
<a class="skip-link" href="#main">Skip to content</a>
<header class="site-header">
  <nav class="nav" aria-label="quaxar.xyz">
    <div class="brand-group">
      <a class="brand" href="https://quaxar.xyz/"><img class="brand-mark" src="/assets/quaxar-mark.webp?v=${v}" width="34" height="34" alt="" aria-hidden="true"><span>quaxar</span></a>
      <a class="brand-section" href="/"${o.current === "/" ? raw(' aria-current="page"') : ""}>dashboard</a>
    </div>
    <div class="nav-links">${SITE_NAV.map(([href, label]) => html`<a href="${href}">${label}</a>`)}</div>
  </nav>
  ${subnav}
</header>
<main id="main" class="page">
${o.body}
</main>
<footer class="footer">
  <p>quaxar / public URL dashboard</p>
  <nav class="footer-links" aria-label="Footer">
    <a href="https://quaxar.xyz/">quaxar.xyz</a>
    <a href="https://github.com/TusharPardhe/quaxar">Source</a>
    <a href="/privacy">Privacy</a>
    <a href="/terms">Terms</a>
  </nav>
</footer>
</body>
</html>`;
}

export function formatTime(ms: number | null): string {
  if (ms === null) return "never";
  return new Date(ms).toISOString().replace("T", " ").slice(0, 16) + " UTC";
}

export function formatNumber(n: number): string {
  return n.toLocaleString("en-US");
}
