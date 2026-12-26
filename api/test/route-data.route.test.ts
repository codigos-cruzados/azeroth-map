import pino from "pino";
import { describe, expect, it } from "vitest";
import type { RouteDataRepository } from "../src/db/route-data.repository.js";
import { createApp } from "../src/http/app.js";
import type { AnnotationsService } from "../src/services/annotations.service.js";
import type { HealthService } from "../src/services/health.service.js";
import type { MapsService } from "../src/services/maps.service.js";
import { createRouteDataService } from "../src/services/route-data.service.js";

const IMPORT = {
  generation: "0123456789abcdef",
  build: "example-build",
  curatedVersion: 1,
  curatedRevision: 1,
  importedAt: "2030-01-02T03:04:05.000Z",
};

/**
 * Build a repository fake that serves one horde node and the given innkeepers.
 *
 * @param overrides - Methods to replace.
 * @returns The fake repository.
 */
function fakeRepository(overrides: Partial<RouteDataRepository> = {}): RouteDataRepository {
  return {
    latestImport: () => Promise.resolve(IMPORT),
    existingTaxiNodeIds: () => Promise.resolve(new Set<number>()),
    innkeeper: () => Promise.resolve(null),
    catalogTaxiNodes: (bit) =>
      Promise.resolve([
        { id: 2, name: "Example Node", mapId: 9001, x: 1.5, y: 2.5, z: 3.5, factionMask: bit, onGrid: true },
      ]),
    catalogInnkeepers: () =>
      Promise.resolve([
        { npcId: 5, name: "Example Horde Keeper", faction: "horde" as const, mapId: 9001, x: 1, y: 2 },
        { npcId: 6, name: "Example Neutral Keeper", faction: "neutral" as const, mapId: 9001, x: 3, y: 4 },
      ]),
    ...overrides,
  };
}

/**
 * Build an app with the route-data service over a fake repository.
 *
 * @param repository - Fake repository, or undefined to leave the service unmounted.
 * @param records - Optional sink for log records.
 * @returns The Hono app.
 */
function buildApp(repository?: RouteDataRepository, records: Record<string, unknown>[] = []) {
  const logger = pino(
    { level: "info" },
    {
      write(chunk: string): void {
        records.push(JSON.parse(chunk) as Record<string, unknown>);
      },
    },
  );
  const health: HealthService = {
    check: () =>
      Promise.resolve({
        status: "ok",
        db: "ok",
        router: "ok",
        routeData: { status: "ok", dbGeneration: null, routerGeneration: null },
      }),
  };
  const maps = { listMaps: () => Promise.resolve({ world: {}, maps: [] }) } as unknown as MapsService;
  return createApp({
    logger,
    health,
    maps,
    annotations: {} as AnnotationsService,
    ...(repository ? { routeData: createRouteDataService({ routeData: repository, logger }) } : {}),
  });
}

describe("GET /api/route-data/catalog", () => {
  it("returns the full catalog for horde", async () => {
    const res = await buildApp(fakeRepository()).request("/api/route-data/catalog?faction=horde");

    expect(res.status).toBe(200);
    expect(res.headers.get("content-type")).toContain("application/json");
    expect(await res.json()).toEqual({
      generation: "0123456789abcdef",
      build: "example-build",
      importedAt: "2030-01-02T03:04:05.000Z",
      faction: "horde",
      taxiNodes: [{ id: 2, name: "Example Node", mapId: 9001, x: 1.5, y: 2.5, z: 3.5, factionMask: 2, onGrid: true }],
      innkeepers: [
        { npcId: 5, name: "Example Horde Keeper", faction: "horde", mapId: 9001, x: 1, y: 2 },
        { npcId: 6, name: "Example Neutral Keeper", faction: "neutral", mapId: 9001, x: 3, y: 4 },
      ],
    });
  });

  it.each(["/api/route-data/catalog", "?faction=neutral", "?faction=Horde", "?faction=", "?faction=horde%00"])(
    "rejects an invalid faction (%s) with 400 invalid_faction",
    async (suffix) => {
      const url = suffix.startsWith("/") ? suffix : `/api/route-data/catalog${suffix}`;
      const res = await buildApp(fakeRepository()).request(url);

      expect(res.status).toBe(400);
      expect(await res.json()).toEqual({
        error: "invalid_faction",
        message: "The faction must be alliance or horde.",
        details: [{ path: "faction", problem: "enum" }],
      });
    },
  );

  it("forwards optional lang=en and lang=es and rejects invalid lang with 400", async () => {
    const langs: (string | undefined)[] = [];
    const app = buildApp(
      fakeRepository({
        catalogTaxiNodes: (bit, lang) => {
          langs.push(lang);
          const name = lang === "en" ? "Example English Node" : "Example Node";
          return Promise.resolve([
            { id: 2, name, mapId: 9001, x: 1.5, y: 2.5, z: 3.5, factionMask: bit, onGrid: true },
          ]);
        },
      }),
    );

    const enRes = await app.request("/api/route-data/catalog?faction=alliance&lang=en");
    expect(enRes.status).toBe(200);
    expect(await enRes.json()).toMatchObject({ taxiNodes: [{ name: "Example English Node" }] });

    const esRes = await app.request("/api/route-data/catalog?faction=horde&lang=es");
    expect(esRes.status).toBe(200);
    expect(await esRes.json()).toMatchObject({ taxiNodes: [{ name: "Example Node" }] });

    const defaultRes = await app.request("/api/route-data/catalog?faction=horde");
    expect(defaultRes.status).toBe(200);

    expect(langs).toEqual(["en", "es", undefined]);

    const badRes = await app.request("/api/route-data/catalog?faction=horde&lang=de");
    expect(badRes.status).toBe(400);
    expect(await badRes.json()).toEqual({
      error: "invalid_lang",
      message: "The lang must be en or es.",
      details: [{ path: "lang", problem: "enum" }],
    });
  });

  it("answers 503 route_data_unavailable when there is no import", async () => {
    const app = buildApp(fakeRepository({ latestImport: () => Promise.resolve(null) }));

    const res = await app.request("/api/route-data/catalog?faction=alliance");

    expect(res.status).toBe(503);
    expect(await res.json()).toEqual({
      error: "route_data_unavailable",
      message: "Route data is not loaded.",
      details: [],
    });
  });

  it("answers 500 internal_error and logs the error once as err", async () => {
    const records: Record<string, unknown>[] = [];
    const app = buildApp(
      fakeRepository({ latestImport: () => Promise.reject(new Error("db down: secret detail")) }),
      records,
    );

    const res = await app.request("/api/route-data/catalog?faction=alliance");

    expect(res.status).toBe(500);
    expect(await res.json()).toEqual({ error: "internal_error", message: "Internal error.", details: [] });
    const withErr = records.filter((record) => record.err !== undefined);
    expect(withErr).toHaveLength(1);
  });

  it("answers the existing 404 not_found when routeData is not wired", async () => {
    const res = await buildApp().request("/api/route-data/catalog?faction=horde");

    expect(res.status).toBe(404);
    expect(await res.json()).toEqual({ error: "not_found" });
  });
});
