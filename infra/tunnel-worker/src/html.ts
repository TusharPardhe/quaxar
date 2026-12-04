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
  /** Dashboard tab of the current page (one of the TABS paths), for aria-current. */
  current?: string;
  /** Eyebrow above the tabs and the page heading. */
  kicker?: string;
  body: Html;
}

/** Dashboard sections in the header (signed in only). */
export const TABS: readonly [string, string][] = [
  ["/", "Overview"],
  ["/nodes", "Nodes"],
  ["/keys", "API keys"],
  ["/usage", "Usage"],
  ["/pricing", "Pricing"],
  ["/settings", "Settings"],
];

/**
 * The quaxar.xyz header links, in the site's order. The site does not link
 * the dashboard from its header for now, so neither does this one.
 */
export const SITE_NAV: readonly [string, string][] = [
  ["https://quaxar.xyz/why", "Why Rust"],
  ["https://quaxar.xyz/improvements", "Improvements"],
  ["https://quaxar.xyz/benchmarks", "Benchmarks"],
  ["https://quaxar.xyz/run", "Run a node"],
  ["https://quaxar.xyz/pricing", "Pricing"],
];

/** Bumped when an asset changes so browsers drop the cached copy. */
export const ASSET_VERSION = "9";

function current(on: boolean): Html | "" {
  return on ? raw(' aria-current="page"') : "";
}

/**
 * The header links. One navbar: signed in, the header carries the dashboard
 * sections (plus a link back to quaxar.xyz); signed out, it carries the
 * quaxar.xyz links with Dashboard current, as on the site.
 */
function headerLinks(o: PageOptions): Html {
  if (o.user) {
    return html`${TABS.map(([href, label]) => html`<a href="${href}"${current(o.current === href)}>${label}</a>`)}<a class="nav-site" href="https://quaxar.xyz/">quaxar.xyz</a>`;
  }
  return html`${SITE_NAV.map(([href, label]) => html`<a href="${href}">${label}</a>`)}`;
}

export function page(o: PageOptions): Html {
  const v = ASSET_VERSION;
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
  <nav class="nav" aria-label="${o.user ? "Dashboard" : "Primary"}">
    <a class="brand" href="https://quaxar.xyz/"><img class="brand-mark" src="/assets/quaxar-mark.webp?v=${v}" width="34" height="34" alt="" aria-hidden="true"><span>quaxar</span></a>
    <div class="nav-links${o.user ? " nav-app" : ""}">${headerLinks(o)}</div>
  </nav>
</header>
<main id="main" class="article-page">
<div class="article">
${o.kicker ? html`<p class="kicker">${o.kicker}</p>` : ""}
${o.body}
</div>
</main>
<footer class="footer">
  <p>quaxar / dashboard</p>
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

export function formatDate(ms: number): string {
  return new Date(ms).toISOString().slice(0, 10);
}
