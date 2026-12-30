import { afterEach, describe, expect, it, vi } from "vitest";
import { defaultOptions, readOptions, writeOptions } from "./map-state.svelte";

/**
 * Create an in-memory Storage stub for deterministic `localStorage` persistence tests.
 *
 * @returns Storage stub implementing `getItem` and `setItem`.
 */
function makeMemoryStorage(): Pick<Storage, "getItem" | "setItem"> {
  const store = new Map<string, string>();
  return {
    getItem(key: string): string | null {
      return store.get(key) ?? null;
    },
    setItem(key: string, value: string): void {
      store.set(key, value);
    },
  };
}

describe("MapOptions uiMode persistence", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("defaults uiMode to simple and persists simple and power transitions", () => {
    vi.stubGlobal("localStorage", makeMemoryStorage());
    expect(defaultOptions().uiMode).toBe("simple");
    expect(readOptions().uiMode).toBe("simple");

    writeOptions({ ...defaultOptions(), uiMode: "power" });
    expect(readOptions().uiMode).toBe("power");

    writeOptions({ ...defaultOptions(), uiMode: "simple" });
    expect(readOptions().uiMode).toBe("simple");
  });

  it("falls back to simple when stored uiMode is invalid or missing", () => {
    const storage = makeMemoryStorage();
    vi.stubGlobal("localStorage", storage);
    storage.setItem("wowmap.options", JSON.stringify({ uiMode: "invalid-mode", water: false }));

    const loaded = readOptions();
    expect(loaded.uiMode).toBe("simple");
    expect(loaded.water).toBe(false);
  });
});
