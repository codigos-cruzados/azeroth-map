import type pg from "pg";
import { describe, expect, it } from "vitest";
import { createRouteDataRepository } from "../src/db/route-data.repository.js";

/**
 * Fake pool answering every query with fixed rows and recording the SQL text.
 *
 * @param rows - Rows returned by every query.
 * @returns The pool and the recorded statements.
 */
function fakePool(rows: unknown[]) {
  const texts: string[] = [];
  const calls: { text: string; params: unknown[] | undefined }[] = [];
  const pool = {
    query: (text: string, params?: unknown[]) => {
      texts.push(text);
      calls.push({ text, params });
      return Promise.resolve({ rows });
    },
  } as unknown as pg.Pool;
  return { pool, texts, calls };
}

describe("route data repository", () => {
  it("converts imported_at to an ISO string and maps columns", async () => {
    const { pool } = fakePool([
      {
        generation: "0123456789abcdef",
        build: "example-build",
        curated_version: 1,
        curated_revision: 3,
        imported_at: new Date("2030-01-02T03:04:05.000Z"),
      },
    ]);

    const latest = await createRouteDataRepository(pool).latestImport();

    expect(latest).toEqual({
      generation: "0123456789abcdef",
      build: "example-build",
      curatedVersion: 1,
      curatedRevision: 3,
      importedAt: "2030-01-02T03:04:05.000Z",
    });
  });

  it("asks for the most recent import only", async () => {
    const { pool, calls } = fakePool([]);

    await createRouteDataRepository(pool).latestImport();

    expect(calls[0]?.text).toContain("ORDER BY imported_at DESC");
    expect(calls[0]?.text).toContain("LIMIT 1");
  });

  it("returns null when there is no import row", async () => {
    const { pool } = fakePool([]);

    expect(await createRouteDataRepository(pool).latestImport()).toBeNull();
  });

  it("returns an empty set without a query for no ids", async () => {
    const { pool, texts } = fakePool([]);

    const found = await createRouteDataRepository(pool).existingTaxiNodeIds([]);

    expect(found.size).toBe(0);
    expect(texts).toEqual([]);
  });

  it("returns the ids found among the candidates", async () => {
    const { pool, calls } = fakePool([{ id: 4 }, { id: 9 }]);

    const found = await createRouteDataRepository(pool).existingTaxiNodeIds([4, 9, 11]);

    expect([...found]).toEqual([4, 9]);
    expect(calls[0]?.params).toEqual([[4, 9, 11]]);
  });

  it("returns null for an unknown innkeeper", async () => {
    const missing = await createRouteDataRepository(fakePool([]).pool).innkeeper(1);

    expect(missing).toBeNull();
  });

  it("maps an innkeeper row to its DTO and binds the npc id", async () => {
    const { pool, calls } = fakePool([
      { npc_id: 77, name: "Example Keeper", faction: "horde", map_id: 9001, x_yd: 1.5, y_yd: -2.5 },
    ]);

    const keeper = await createRouteDataRepository(pool).innkeeper(77);

    expect(keeper).toEqual({ npcId: 77, name: "Example Keeper", faction: "horde", mapId: 9001, x: 1.5, y: -2.5 });
    expect(calls[0]?.params).toEqual([77]);
  });

  it("maps taxi node rows to camelCase DTOs and binds the faction bit", async () => {
    const { pool, calls } = fakePool([
      { id: 2, name: "Example Node", map_id: 9001, x_yd: 1, y_yd: 2, z_yd: 3, faction_mask: 2, on_grid: true },
    ]);

    const nodes = await createRouteDataRepository(pool).catalogTaxiNodes(2);

    expect(nodes).toEqual([
      { id: 2, name: "Example Node", mapId: 9001, x: 1, y: 2, z: 3, factionMask: 2, onGrid: true },
    ]);
    expect(calls[0]?.params).toEqual([2]);
    expect(calls[0]?.text).toContain("(faction_mask & $1) <> 0");
    expect(calls[0]?.text).toContain("ORDER BY id");
    expect(calls[0]?.text).not.toContain("map_points");
  });

  it("enriches taxi node names from English map_points flights rows when lang=en", async () => {
    const { pool, calls } = fakePool([
      { id: 2, name: "Example Town, Zone", map_id: 9001, x_yd: 1, y_yd: 2, z_yd: 3, faction_mask: 1, on_grid: true },
    ]);

    const nodes = await createRouteDataRepository(pool).catalogTaxiNodes(1, "en");

    expect(nodes).toEqual([
      { id: 2, name: "Example Town, Zone", mapId: 9001, x: 1, y: 2, z: 3, factionMask: 1, onGrid: true },
    ]);
    expect(calls[0]?.params).toEqual([1]);
    expect(calls[0]?.text).toContain("FROM map_points mp");
    expect(calls[0]?.text).toContain("mp.layer = 'flights'");
    expect(calls[0]?.text).toContain("COALESCE(NULLIF(mp_en.label, ''), tn.name)");
    expect(calls[0]?.text).toContain("taxi_node_id");
  });

  it("maps catalog innkeeper rows and binds the requested faction", async () => {
    const { pool, calls } = fakePool([
      {
        npc_id: 5,
        name: "Example Keeper",
        faction: "neutral",
        map_id: 9001,
        x_yd: 4,
        y_yd: 6,
        area_name: "Example Glades",
      },
      {
        npc_id: 6,
        name: "Other Keeper",
        faction: "alliance",
        map_id: 9001,
        x_yd: 8,
        y_yd: 10,
        area_name: null,
      },
    ]);

    const keepers = await createRouteDataRepository(pool).catalogInnkeepers("alliance");

    expect(keepers).toEqual([
      {
        npcId: 5,
        name: "Example Keeper",
        faction: "neutral",
        mapId: 9001,
        x: 4,
        y: 6,
        areaName: "Example Glades",
      },
      { npcId: 6, name: "Other Keeper", faction: "alliance", mapId: 9001, x: 8, y: 10 },
    ]);
    expect(calls[0]?.params).toEqual(["alliance"]);
    expect(calls[0]?.text).toContain("ri.faction IN ($1, 'neutral')");
    expect(calls[0]?.text).toContain("LEFT JOIN areas");
    expect(calls[0]?.text).toContain("ORDER BY ri.npc_id");
  });
});
