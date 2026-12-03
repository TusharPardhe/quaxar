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
        },
      },
    }),
  ],
  test: {
    testTimeout: 20_000,
  },
});
