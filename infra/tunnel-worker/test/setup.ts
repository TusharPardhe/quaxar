// Tests never reach the network: any global fetch that a test did not mock
// (see test/google.ts) throws.
import { beforeEach, vi } from "vitest";

beforeEach(() => {
  vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
    const url = input instanceof Request ? input.url : String(input);
    throw new Error(`unexpected network fetch in a test: ${url}`);
  });
  return () => vi.restoreAllMocks();
});
