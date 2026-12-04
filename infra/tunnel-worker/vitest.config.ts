import { cloudflareTest } from "@cloudflare/vitest-plugin";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [
    cloudflareTest({
      wrangler: { configPath: "./wrangler.jsonc" },
      miniflare: {
        // Short stream timeouts so the 504 paths run quickly.
        bindings: {
          HTTP_TIMEOUT_MS: "400",
          WS_OPEN_TIMEOUT_MS: "400",
          BLOCKED_NAMES: "blocked-name, also-blocked",
          // Test-only OAuth values; Google itself is mocked in test/oidc.ts.
          GOOGLE_CLIENT_ID: "test-client.apps.googleusercontent.com",
          GOOGLE_CLIENT_SECRET: "test-client-secret",
          SESSION_SECRET: "test-session-secret-0123456789abcdef0123456789abcdef",
          ADMIN_EMAILS: "admin@example.com",
          // Test-only operator key (private half in test/helpers.ts) plus a
          // second entry, to check list parsing. Production keeps it empty.
          OPERATOR_KEYS: " Q97Eyo1XVR-LjML7GZUD7VkX4wn4W0z7YjkpC9JJW3Q , AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        },
      },
    }),
  ],
  test: {
    testTimeout: 20_000,
    setupFiles: ["./test/setup.ts"],
  },
});
