/**
 * Unit tests for `index-json.ts` version compatibility and validation.
 */
import { describe, expect, it } from "vitest";
import { FormatError } from "./format-error.js";
import { parseBuildingsIndex, parseFoliageIndex } from "./index-json.js";

describe("parseBuildingsIndex", () => {
  it("accepts version 2 (existing volume) and version 3 (Rust importer) indexes", () => {
    const baseTiles = [{ wx: 89, wy: 69, file: "89_69.wmb", triangles: 120, bytes: 4096 }];
    const chunks = [
      {
        cx: 22,
        cy: 17,
        wxMin: 88,
        wyMin: 68,
        wxMax: 91,
        wyMax: 71,
        file: "chunk_22_17.wmb",
        triangles: 120,
        bytes: 4096,
      },
    ];

    const v2 = parseBuildingsIndex({ version: 2, tiles: baseTiles, chunks });
    expect(v2.version).toBe(2);
    expect(v2.tiles).toEqual(baseTiles);
    expect(v2.chunks).toEqual(chunks);

    const v3 = parseBuildingsIndex({ version: 3, tiles: baseTiles });
    expect(v3.version).toBe(3);
    expect(v3.tiles).toEqual(baseTiles);
    expect(v3.chunks).toBeUndefined();

    const v3Chunks = parseBuildingsIndex({ version: 3, tiles: baseTiles, chunks });
    expect(v3Chunks.version).toBe(3);
    expect(v3Chunks.chunks).toEqual(chunks);
  });

  it("rejects unsupported versions and malformed tile or chunk fields", () => {
    for (const version of [1, 4, 99]) {
      expect(() => parseBuildingsIndex({ version, tiles: [] })).toThrow(FormatError);
    }
    expect(() => parseBuildingsIndex({ version: 3 })).toThrow(FormatError);
    expect(() =>
      parseBuildingsIndex({ version: 3, tiles: [{ wx: "bad", wy: 0, file: "0_0.wmb", triangles: 1, bytes: 1 }] }),
    ).toThrow(FormatError);
    expect(() => parseBuildingsIndex({ version: 3, tiles: [], chunks: [{ cx: 0 }] })).toThrow(FormatError);
  });
});

describe("parseFoliageIndex", () => {
  const validFoliage = {
    version: 1,
    partial: false,
    atlasBaked: true,
    hasMeshes: true,
    viewsPerSide: 8,
    tileSize: 128,
    layersPerSpecies: 64,
    maxLayers: 64,
    importedAtMs: 1_700_000_000_000,
    pages: [{ index: 0, layers: 64, albedo: "pages/0000_albedo.ktx2", surface: "pages/0000_surface.ktx2" }],
    species: [],
    tiles: [],
    lod0: { file: "lod0.bin", count: 10, bytes: 168 },
  };

  it("accepts version 1 foliage index with optional lod0 metadata present or absent", () => {
    const withLod0 = parseFoliageIndex(validFoliage);
    expect(withLod0.version).toBe(1);
    expect(withLod0.pages).toHaveLength(1);
    expect(withLod0.lod0).toEqual({ file: "lod0.bin", count: 10, bytes: 168 });

    const withTotal = parseFoliageIndex({
      ...validFoliage,
      lod0: { file: "lod0.bin", count: 10, bytes: 168, totalInstances: 42 },
    });
    expect(withTotal.lod0).toEqual({ file: "lod0.bin", count: 10, bytes: 168, totalInstances: 42 });

    const withoutLod0 = parseFoliageIndex({ ...validFoliage, lod0: undefined });
    expect(withoutLod0.lod0).toBeUndefined();
  });

  it("rejects unsupported versions, missing required fields, and malformed lod0", () => {
    expect(() => parseFoliageIndex({ ...validFoliage, version: 2 })).toThrow(FormatError);
    expect(() => parseFoliageIndex({ ...validFoliage, pages: undefined })).toThrow(FormatError);
    expect(() => parseFoliageIndex({ ...validFoliage, tileSize: "128" })).toThrow(FormatError);
    expect(() => parseFoliageIndex({ ...validFoliage, lod0: { file: "lod0.bin" } })).toThrow(FormatError);
    expect(() =>
      parseFoliageIndex({
        ...validFoliage,
        lod0: { file: "lod0.bin", count: 10, bytes: 168, totalInstances: "many" },
      }),
    ).toThrow(FormatError);
  });
});
