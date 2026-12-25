import { readdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { ApiError, NetworkError, type ApiErrorDetail, type WarningDto } from "@wowmap/api-client";
import routeEn from "../i18n/route.en.json";
import routeEs from "../i18n/route.es.json";
import type { RouteMessageKey } from "./route-i18n.svelte";
import {
  errorMessage,
  modeMessageKey,
  profileProblemMessage,
  stopLetter,
  unavailableMessage,
  warningMessage,
  type MessageContext,
} from "./route-messages";

/** Absolute path to the golden route fixtures directory. */
const FIXTURES_DIR = join(dirname(fileURLToPath(import.meta.url)), "../../../../../api/test/fixtures/route");

/**
 * Assert that a message key exists in both `route.en.json` and `route.es.json`.
 *
 * @param key - Route catalog key to verify.
 */
function expectKeyInBothCatalogs(key: RouteMessageKey): void {
  expect(Object.hasOwn(routeEn, key), `missing in route.en.json: ${key}`).toBe(true);
  expect(Object.hasOwn(routeEs, key), `missing in route.es.json: ${key}`).toBe(true);
}

/** Deterministic English message context used in unit tests. */
const TEST_CTX: MessageContext = {
  tr(key, params = {}) {
    const template = routeEn[key];
    return template.replace(/\{(\w+)\}/g, (match, name: string) =>
      Object.hasOwn(params, name) ? String(params[name]) : match,
    );
  },
  mapName(mapId) {
    return `Map ${String(mapId)}`;
  },
};

/**
 * Deterministic LCG PRNG for the seeded JSON property test (no external dependency).
 *
 * @param seed - Initial 32-bit seed.
 * @returns Function returning the next pseudo-random number in `[0, 1)`.
 */
function createSeededRandom(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0;
    return state / 0x1_0000_0000;
  };
}

/**
 * Generate an arbitrary JSON-like value for fuzzing `warningMessage` and `errorMessage`.
 *
 * @param rand - Seeded random generator.
 * @param depth - Current recursion depth (bounded at 3).
 * @returns Arbitrary JSON value.
 */
function randomJsonValue(rand: () => number, depth = 0): unknown {
  const keys = [
    "code",
    "name",
    "details",
    "stopIndex",
    "nearestYd",
    "segment",
    "gapYd",
    "mapId",
    "problem",
    "areaName",
    "areaId",
    "zoneMinLevel",
    "playerLevel",
    "levelIsEstimated",
    "hubFaction",
    "gapRatio",
  ];
  const codes = [
    "high_level_zone",
    "enemy_hub",
    "zone_level_unknown",
    "approximate_long_route",
    "transport_data_missing",
    "tiles_missing",
    "search_capped",
    "hearthstone_bind_missing",
    "hearthstone_bind_unreachable",
    "stop_unwalkable",
    "unreachable",
    "map_not_baked",
    "profile_not_found",
    "unknown_custom",
    "ApiError",
    "NetworkError",
  ];

  const roll = rand();
  if (depth >= 3 || roll < 0.55) {
    const leaf = rand();
    if (leaf < 0.15) {
      return null;
    }
    if (leaf < 0.3) {
      return leaf < 0.22;
    }
    if (leaf < 0.5) {
      return Math.floor((rand() - 0.5) * 100);
    }
    if (leaf < 0.65) {
      return (rand() - 0.5) * 1000;
    }
    if (leaf < 0.85) {
      return codes[Math.floor(rand() * codes.length)] ?? "";
    }
    return "";
  }
  if (roll < 0.72) {
    const len = Math.floor(rand() * 4);
    const arr: unknown[] = [];
    for (let i = 0; i < len; i += 1) {
      arr.push(randomJsonValue(rand, depth + 1));
    }
    return arr;
  }
  const obj: Record<string, unknown> = {};
  const count = Math.floor(rand() * 5);
  for (let i = 0; i < count; i += 1) {
    const k = keys[Math.floor(rand() * keys.length)] ?? "code";
    obj[k] = randomJsonValue(rand, depth + 1);
  }
  return obj;
}

describe("stopLetter", () => {
  it("maps 0..7 to A..H and invalid indexes to '?'", () => {
    expect([0, 1, 2, 3, 4, 5, 6, 7].map((i) => stopLetter(i))).toEqual(["A", "B", "C", "D", "E", "F", "G", "H"]);
    expect(stopLetter(-1)).toBe("?");
    expect(stopLetter(8)).toBe("?");
    expect(stopLetter(1.5)).toBe("?");
    expect(stopLetter(Number.NaN)).toBe("?");
  });
});

describe("modeMessageKey", () => {
  it("maps every known mode to its catalog key and unknown modes to route.mode.unknown", () => {
    const modes = [
      "walk",
      "swim",
      "steep",
      "flight",
      "boat",
      "zeppelin",
      "tram",
      "elevator",
      "portal",
      "crossing",
      "hearthstone",
    ];
    for (const mode of modes) {
      const key = modeMessageKey(mode);
      expect(key).toBe(`route.mode.${mode}`);
      expectKeyInBothCatalogs(key);
    }
    expect(modeMessageKey("teleport_future")).toBe("route.mode.unknown");
    expectKeyInBothCatalogs("route.mode.unknown");
  });
});

describe("unavailableMessage", () => {
  it("maps every known unavailability code, returns null for not_requested, and falls back to generic", () => {
    expect(unavailableMessage("not_requested")).toBeNull();
    const known = ["unreachable_by_ground", "no_danger_on_fastest", "no_safer_route"];
    for (const code of known) {
      const msg = unavailableMessage(code);
      expect(msg).not.toBeNull();
      if (msg !== null) {
        expect(msg.key).toBe(`route.unavailable.${code}`);
        expectKeyInBothCatalogs(msg.key);
      }
    }
    const unknown = unavailableMessage("future_reason");
    expect(unknown).toEqual({ key: "route.error.generic", params: { code: "future_reason" } });
    if (unknown !== null) {
      expectKeyInBothCatalogs(unknown.key);
    }
  });
});

describe("profileProblemMessage", () => {
  it("maps every E6 profile problem code and unknown problem codes to catalog keys", () => {
    const known = [
      "required",
      "type",
      "range",
      "length",
      "enum",
      "unknown_taxi_node",
      "not_an_innkeeper",
      "hearthstone_npc_required",
    ];
    for (const problem of known) {
      const msg = profileProblemMessage(problem);
      expect(msg.key).toBe(`route.profile.problem.${problem}`);
      expectKeyInBothCatalogs(msg.key);
    }
    const unknown = profileProblemMessage("weird_problem");
    expect(unknown).toEqual({ key: "route.profile.problem.generic", params: { problem: "weird_problem" } });
    expectKeyInBothCatalogs(unknown.key);
  });
});

describe("warningMessage", () => {
  it("maps every known warning code and unknown codes to keys in both catalogs", () => {
    const cases: readonly {
      readonly warning: WarningDto;
      readonly expectedKey: RouteMessageKey;
      readonly expectedParams: Record<string, string | number>;
    }[] = [
      {
        warning: {
          code: "high_level_zone",
          fromIndex: 0,
          toIndex: 2,
          areaId: 44,
          areaName: "Test Highlands",
          zoneMinLevel: 35,
          playerLevel: 20,
          levelIsEstimated: false,
        },
        expectedKey: "route.warning.high_level_zone",
        expectedParams: { area: "Test Highlands", zoneLevel: 35, level: 20 },
      },
      {
        warning: {
          code: "high_level_zone",
          fromIndex: null,
          toIndex: null,
          areaId: 44,
          areaName: null,
          zoneMinLevel: 35,
          playerLevel: 20,
          levelIsEstimated: true,
        },
        expectedKey: "route.warning.high_level_zone_estimated",
        expectedParams: { area: "#44", zoneLevel: 35, level: 20 },
      },
      {
        warning: {
          code: "enemy_hub",
          fromIndex: 1,
          toIndex: 3,
          areaId: 12,
          areaName: "Crossroads Outpost",
          hubFaction: "horde",
        },
        expectedKey: "route.warning.enemy_hub",
        expectedParams: { area: "Crossroads Outpost", faction: "Horde" },
      },
      {
        warning: {
          code: "enemy_hub",
          fromIndex: null,
          toIndex: null,
          areaId: 15,
          areaName: "North Post",
          hubFaction: "alliance",
        },
        expectedKey: "route.warning.enemy_hub",
        expectedParams: { area: "North Post", faction: "Alliance" },
      },
      {
        warning: {
          code: "zone_level_unknown",
          fromIndex: null,
          toIndex: null,
          areaId: null,
          areaName: null,
        },
        expectedKey: "route.warning.zone_level_unknown",
        expectedParams: { area: "an unknown area" },
      },
      {
        warning: {
          code: "approximate_long_route",
          fromIndex: null,
          toIndex: null,
          gapRatio: 1.456,
        },
        expectedKey: "route.warning.approximate_long_route",
        expectedParams: { ratio: "1.46" },
      },
      {
        warning: {
          code: "transport_data_missing",
          fromIndex: null,
          toIndex: null,
          mapId: 9001,
        },
        expectedKey: "route.warning.transport_data_missing",
        expectedParams: { map: "Map 9001" },
      },
      {
        warning: {
          code: "tiles_missing",
          fromIndex: null,
          toIndex: null,
          mapId: 9002,
        },
        expectedKey: "route.warning.tiles_missing",
        expectedParams: { map: "Map 9002" },
      },
      {
        warning: { code: "search_capped", fromIndex: null, toIndex: null },
        expectedKey: "route.warning.search_capped",
        expectedParams: {},
      },
      {
        warning: { code: "hearthstone_bind_missing", fromIndex: null, toIndex: null },
        expectedKey: "route.warning.hearthstone_bind_missing",
        expectedParams: {},
      },
      {
        warning: { code: "hearthstone_bind_unreachable", fromIndex: null, toIndex: null },
        expectedKey: "route.warning.hearthstone_bind_unreachable",
        expectedParams: {},
      },
      {
        warning: { code: "future_warning", fromIndex: null, toIndex: null },
        expectedKey: "route.warning.generic",
        expectedParams: { code: "future_warning" },
      },
    ];

    for (const item of cases) {
      const msg = warningMessage(item.warning, TEST_CTX);
      expect(msg.key).toBe(item.expectedKey);
      expect(msg.params).toEqual(item.expectedParams);
      expectKeyInBothCatalogs(msg.key);
    }
  });

  it("substitutes '?' when optional warning fields are missing", () => {
    const missingHighLevel = warningMessage({ code: "high_level_zone", fromIndex: null, toIndex: null }, TEST_CTX);
    expect(missingHighLevel).toEqual({
      key: "route.warning.high_level_zone",
      params: { area: "?", zoneLevel: "?", level: "?" },
    });

    const missingRatio = warningMessage({ code: "approximate_long_route", fromIndex: null, toIndex: null }, TEST_CTX);
    expect(missingRatio).toEqual({
      key: "route.warning.approximate_long_route",
      params: { ratio: "?" },
    });
  });
});

describe("errorMessage", () => {
  it("maps every golden error fixture to a key in both catalogs with expected stops and retryable flag", () => {
    const errorFiles = readdirSync(FIXTURES_DIR)
      .filter((name) => name.startsWith("error-") && name.endsWith(".json"))
      .sort();
    expect(errorFiles.length).toBeGreaterThan(0);

    const retryableCodes = new Set(["navmesh_unavailable", "router_unavailable", "route_timeout"]);

    for (const file of errorFiles) {
      const match = /^error-(\d+)-(.+)\.json$/.exec(file);
      expect(match, `unexpected error fixture filename: ${file}`).not.toBeNull();
      const status = Number(match?.[1] ?? 0);
      const parsed = JSON.parse(readFileSync(join(FIXTURES_DIR, file), "utf8")) as {
        readonly error: string;
        readonly message: string;
        readonly requestId?: string;
        readonly details?: readonly ApiErrorDetail[];
      };

      const apiErr = new ApiError({
        status,
        code: parsed.error,
        method: "POST",
        path: "/api/route",
        traceId: "00000000000000000000000000000001",
        message: parsed.message,
        details: parsed.details ?? [],
        requestId: parsed.requestId ?? null,
      });

      const mapped = errorMessage(apiErr, (id) => `Map ${String(id)}`);
      expectKeyInBothCatalogs(mapped.message.key);
      expect(mapped.retryable).toBe(retryableCodes.has(parsed.error));

      if (parsed.error === "profile_not_found") {
        expect(mapped.message.key).toBe("route.profile.none");
      }
      if (parsed.error === "stop_unwalkable") {
        expect(mapped.stops).toEqual([1, 0]);
        expect(mapped.message).toEqual({
          key: "route.error.stop_unwalkable",
          params: { stop: "B", yd: 57.3 },
        });
      }
      if (parsed.error === "unreachable") {
        expect(mapped.stops).toEqual([]);
        expect(mapped.message).toEqual({
          key: "route.error.unreachable",
          params: { from: "A", to: "B", yd: 313 },
        });
      }
      if (parsed.error === "map_not_baked") {
        expect(mapped.stops).toEqual([1]);
        expect(mapped.message).toEqual({
          key: "route.error.map_not_baked",
          params: { stop: "B", map: "Map 9002" },
        });
      }
    }
  });

  it("handles E4 without no_default_profile, E8 with null nearestYd, NetworkError, unknown codes and missing details", () => {
    const profileGone = new ApiError({
      status: 404,
      code: "profile_not_found",
      method: "POST",
      path: "/api/route",
      traceId: "trace-1",
      message: "not found",
      details: [],
    });
    expect(errorMessage(profileGone)).toEqual({
      message: { key: "route.error.profile_not_found", params: {} },
      stops: [],
      retryable: false,
    });

    const unwalkableFar = new ApiError({
      status: 422,
      code: "stop_unwalkable",
      method: "POST",
      path: "/api/route",
      traceId: "trace-2",
      message: "far",
      details: [{ stopIndex: 2, nearestYd: null }],
    });
    expect(errorMessage(unwalkableFar)).toEqual({
      message: { key: "route.error.stop_unwalkable_far", params: { stop: "C" } },
      stops: [2],
      retryable: false,
    });

    const missingDetails = new ApiError({
      status: 422,
      code: "unreachable",
      method: "POST",
      path: "/api/route",
      traceId: "trace-3",
      message: "unreachable",
      details: [],
    });
    expect(errorMessage(missingDetails)).toEqual({
      message: { key: "route.error.unreachable_no_approach", params: { from: "?", to: "?" } },
      stops: [],
      retryable: false,
    });

    const unreachableNullGap = new ApiError({
      status: 422,
      code: "unreachable",
      method: "POST",
      path: "/api/route",
      traceId: "trace-3b",
      message: "unreachable",
      details: [{ segment: 0, gapYd: null }],
    });
    const mappedNullGap = errorMessage(unreachableNullGap);
    expect(mappedNullGap).toEqual({
      message: { key: "route.error.unreachable_no_approach", params: { from: "A", to: "B" } },
      stops: [],
      retryable: false,
    });
    expectKeyInBothCatalogs(mappedNullGap.message.key);
    expect(TEST_CTX.tr(mappedNullGap.message.key, mappedNullGap.message.params)).toBe("No route from A to B.");
    expect(routeEs[mappedNullGap.message.key]).not.toContain("lo más cerca");
    expect(routeEn[mappedNullGap.message.key]).not.toContain("closest approach");

    const unreachableNonFiniteGap = new ApiError({
      status: 422,
      code: "unreachable",
      method: "POST",
      path: "/api/route",
      traceId: "trace-3c",
      message: "unreachable",
      details: [{ segment: 1, gapYd: Number.POSITIVE_INFINITY }],
    });
    expect(errorMessage(unreachableNonFiniteGap)).toEqual({
      message: { key: "route.error.unreachable_no_approach", params: { from: "B", to: "C" } },
      stops: [],
      retryable: false,
    });

    const unreachableNumericGap = new ApiError({
      status: 422,
      code: "unreachable",
      method: "POST",
      path: "/api/route",
      traceId: "trace-3d",
      message: "unreachable",
      details: [{ segment: 0, gapYd: 1932.0916330446748 }],
    });
    const mappedNumericGap = errorMessage(unreachableNumericGap);
    expect(mappedNumericGap).toEqual({
      message: { key: "route.error.unreachable", params: { from: "A", to: "B", yd: 1932 } },
      stops: [],
      retryable: false,
    });
    expect(TEST_CTX.tr(mappedNumericGap.message.key, mappedNumericGap.message.params)).toBe(
      "No route from A to B; closest approach 1932 yd.",
    );

    const netErr = new NetworkError({ method: "POST", path: "/api/route", traceId: "trace-4" });
    expect(errorMessage(netErr)).toEqual({
      message: { key: "route.error.network", params: {} },
      stops: [],
      retryable: true,
    });

    const unknownCode = new ApiError({
      status: 418,
      code: "future_error_code",
      method: "POST",
      path: "/api/route",
      traceId: "trace-5",
      message: "teapot",
    });
    expect(errorMessage(unknownCode)).toEqual({
      message: { key: "route.error.generic", params: { code: "future_error_code" } },
      stops: [],
      retryable: false,
    });
  });

  it("never throws for arbitrary seeded JSON values in warningMessage and errorMessage", () => {
    const rand = createSeededRandom(0x5eed1234);
    for (let i = 0; i < 300; i += 1) {
      const candidate = randomJsonValue(rand);
      const wMsg = warningMessage(candidate as WarningDto, TEST_CTX);
      expectKeyInBothCatalogs(wMsg.key);

      const eMsg = errorMessage(candidate);
      expectKeyInBothCatalogs(eMsg.message.key);
      expect(Array.isArray(eMsg.stops)).toBe(true);
      expect(typeof eMsg.retryable).toBe("boolean");
    }
  });
});
