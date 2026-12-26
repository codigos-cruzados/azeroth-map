/**
 * Typed `index.json` schemas and their runtime validation. Each index carries a `version` field; a reader accepts only
 * the versions it knows and rejects anything else with a typed error.
 *
 * - `foliage/index.json`: version 1 (`FoliageIndex`), written by the foliage stage of the importer.
 * - `buildings/index.json` under `/tiles/3d`: version 2 or 3 (`BuildingsIndex`), written by the buildings stage.
 *
 * The validators check the shape field by field and name the failing path in the error message. They never coerce.
 *
 * This module is pure.
 */

import { FormatError } from "./format-error.js";

/** Format name used in errors for foliage indexes. */
const FOLIAGE = "foliage/index.json";

/** Format name used in errors for buildings indexes. */
const BUILDINGS = "buildings/index.json";

/** Version of `foliage/index.json` this reader accepts. */
export const FOLIAGE_INDEX_VERSION = 1;

/** Version of the buildings `index.json` this reader defaults to. */
export const BUILDINGS_INDEX_VERSION = 2;

/** Versions of the buildings `index.json` this reader accepts without breaking existing volumes. */
export const BUILDINGS_INDEX_SUPPORTED_VERSIONS = [2, 3] as const;

/** An atlas page entry of the foliage index. */
export interface FoliagePageEntry {
  /** Page index. */
  readonly index: number;
  /** Number of array layers in the page. */
  readonly layers: number;
  /** Albedo KTX2 file, relative to the foliage directory. */
  readonly albedo: string;
  /** Surface KTX2 file, relative to the foliage directory. */
  readonly surface: string;
}

/** One species of the foliage index. */
export interface FoliageSpeciesEntry {
  /** Global species index. */
  readonly index: number;
  /** Stable 32-bit species hash. */
  readonly hash: number;
  /** M2 FileDataID. */
  readonly fdid: number;
  /** Normalised client path of the M2. */
  readonly path: string;
  /** Atlas page index. */
  readonly page: number;
  /** First layer of the species inside its page. */
  readonly layerBase: number;
  /** Octahedral views per side. */
  readonly viewsPerSide: number;
  /** Impostor tile size in pixels. */
  readonly tileSize: number;
  /** Triangle count of the source mesh. */
  readonly triangles: number;
  /** Extent of the tree in yards. */
  readonly extentYards: number;
  /** Texture FileDataIDs used by the species. */
  readonly textureFdids: readonly number[];
  /** Tree height in yards, present when the species was measured. */
  readonly heightYards?: number;
  /** Bounding radius in yards, present when the species was measured. */
  readonly radiusYards?: number;
  /** Centre height in yards, present when the species was measured. */
  readonly centerZYards?: number;
  /** Half extent in yards, present when the species was measured. */
  readonly halfExtentYards?: number;
  /** `true` when a near mesh exists for the species. */
  readonly hasMeshes?: boolean;
}

/** One instance tile of the foliage index. */
export interface FoliageTileEntry {
  /** Tile column in the world grid. */
  readonly wx: number;
  /** Tile row in the world grid. */
  readonly wy: number;
  /** File name of the `WTI1` tile. */
  readonly file: string;
  /** Number of instances in the tile. */
  readonly instances: number;
  /** Size of the file in bytes. */
  readonly bytes: number;
}

/** Optional world-scale LOD 0 canopy metadata (`lod0.bin`). */
export interface FoliageLod0Entry {
  /** Buffer file name relative to `foliage/`. */
  readonly file: string;
  /** Number of tree instances stored in the buffer. */
  readonly count: number;
  /** Encoded buffer byte length. */
  readonly bytes: number;
  /** Total instances seen across WTI tiles before subsampling, when recorded. */
  readonly totalInstances?: number;
}

/** Parsed `foliage/index.json`, version 1. */
export interface FoliageIndex {
  /** Always `1`. */
  readonly version: 1;
  /** `true` when the import did not cover every map. */
  readonly partial: boolean;
  /** `true` when the KTX2 atlas pages exist. */
  readonly atlasBaked: boolean;
  /** `true` when near meshes exist. */
  readonly hasMeshes: boolean;
  /** Octahedral views per side of the impostors. */
  readonly viewsPerSide: number;
  /** Impostor tile size in pixels. */
  readonly tileSize: number;
  /** Layers per species (`viewsPerSide` squared). */
  readonly layersPerSpecies: number;
  /** Layers per page. */
  readonly maxLayers: number;
  /** Import time in milliseconds since the epoch. Used as the asset version. */
  readonly importedAtMs: number;
  /** Supercompression marker of the pages, `"zstd"` after `foliage-repack`. Absent before. */
  readonly supercompression?: string;
  /** Optional world-scale LOD 0 canopy metadata (`FLT0`), absent on older indexes. */
  readonly lod0?: FoliageLod0Entry;
  /** Atlas pages. */
  readonly pages: readonly FoliagePageEntry[];
  /** Species table. */
  readonly species: readonly FoliageSpeciesEntry[];
  /** Instance tiles. */
  readonly tiles: readonly FoliageTileEntry[];
}

/** One building tile of the buildings index. */
export interface BuildingTileEntry {
  /** Tile column in the world grid. */
  readonly wx: number;
  /** Tile row in the world grid. */
  readonly wy: number;
  /** File name of the `WMB2` tile. */
  readonly file: string;
  /** Number of triangles. */
  readonly triangles: number;
  /** Size of the file in bytes. */
  readonly bytes: number;
}

/** One 4 x 4 ADT chunk of the buildings index. */
export interface BuildingChunkEntry {
  /** Chunk column. */
  readonly cx: number;
  /** Chunk row. */
  readonly cy: number;
  /** Smallest world column in the chunk. */
  readonly wxMin: number;
  /** Smallest world row in the chunk. */
  readonly wyMin: number;
  /** Largest world column in the chunk. */
  readonly wxMax: number;
  /** Largest world row in the chunk. */
  readonly wyMax: number;
  /** File name of the chunk. */
  readonly file: string;
  /** Number of triangles. */
  readonly triangles: number;
  /** Size of the file in bytes. */
  readonly bytes: number;
}

/** Parsed buildings `index.json`, version 2 or 3. */
export interface BuildingsIndex {
  /** Schema version: `2` (legacy Python volume) or `3` (Rust importer). */
  readonly version: 2 | 3;
  /** Per-cell tiles. */
  readonly tiles: readonly BuildingTileEntry[];
  /** 4 x 4 chunks, when written. */
  readonly chunks?: readonly BuildingChunkEntry[];
}

/**
 * Parses JSON text, mapping a syntax error to a {@link FormatError}.
 *
 * @param format - Name of the format for the error message.
 * @param text - JSON text.
 * @returns The parsed value, not yet validated.
 * @throws {FormatError} With code `invalid-index` when the text is not valid JSON.
 */
export function parseJsonText(format: string, text: string): unknown {
  try {
    return JSON.parse(text) as unknown;
  } catch (error) {
    const reason = error instanceof Error ? error.message : "unknown error";
    throw new FormatError(format, "invalid-index", `not valid JSON: ${reason}`);
  }
}

/**
 * Reads the `version` field of an index document.
 *
 * @param format - Name of the format for the error message.
 * @param json - Parsed document.
 * @returns The version number.
 * @throws {FormatError} With code `invalid-index` when the document is not an object or has no integer version.
 */
export function readIndexVersion(format: string, json: unknown): number {
  const object = expectObject(format, json, "$");
  const version = object["version"];
  if (typeof version !== "number" || !Number.isInteger(version)) {
    throw new FormatError(format, "invalid-index", "$.version must be an integer");
  }
  return version;
}

/**
 * Validates a foliage index document.
 *
 * @param json - Parsed document, for example from {@link parseJsonText}.
 * @returns The typed index.
 * @throws {FormatError} With code `unsupported-version` for other versions, or `invalid-index` when a field is missing or
 * has the wrong type.
 */
export function parseFoliageIndex(json: unknown): FoliageIndex {
  const version = readIndexVersion(FOLIAGE, json);
  if (version !== FOLIAGE_INDEX_VERSION) {
    throw new FormatError(
      FOLIAGE,
      "unsupported-version",
      `version ${String(version)}, this reader reads ${String(FOLIAGE_INDEX_VERSION)}`,
    );
  }
  const root = expectObject(FOLIAGE, json, "$");
  const pages = expectArray(FOLIAGE, root, "pages", "$").map((item, i) => {
    const path = `$.pages[${String(i)}]`;
    const page = expectObject(FOLIAGE, item, path);
    return {
      index: expectInteger(FOLIAGE, page, "index", path),
      layers: expectInteger(FOLIAGE, page, "layers", path),
      albedo: expectString(FOLIAGE, page, "albedo", path),
      surface: expectString(FOLIAGE, page, "surface", path),
    };
  });
  const species = expectArray(FOLIAGE, root, "species", "$").map((item, i) => {
    const path = `$.species[${String(i)}]`;
    const entry = expectObject(FOLIAGE, item, path);
    const textureFdids = expectArray(FOLIAGE, entry, "textureFdids", path).map((value, j) => {
      if (typeof value !== "number" || !Number.isInteger(value)) {
        throw new FormatError(FOLIAGE, "invalid-index", `${path}.textureFdids[${String(j)}] must be an integer`);
      }
      return value;
    });
    const heightYards = optionalNumber(FOLIAGE, entry, "heightYards", path);
    const radiusYards = optionalNumber(FOLIAGE, entry, "radiusYards", path);
    const centerZYards = optionalNumber(FOLIAGE, entry, "centerZYards", path);
    const halfExtentYards = optionalNumber(FOLIAGE, entry, "halfExtentYards", path);
    const hasMeshes = optionalBoolean(FOLIAGE, entry, "hasMeshes", path);
    return {
      index: expectInteger(FOLIAGE, entry, "index", path),
      hash: expectInteger(FOLIAGE, entry, "hash", path),
      fdid: expectInteger(FOLIAGE, entry, "fdid", path),
      path: expectString(FOLIAGE, entry, "path", path),
      page: expectInteger(FOLIAGE, entry, "page", path),
      layerBase: expectInteger(FOLIAGE, entry, "layerBase", path),
      viewsPerSide: expectInteger(FOLIAGE, entry, "viewsPerSide", path),
      tileSize: expectInteger(FOLIAGE, entry, "tileSize", path),
      triangles: expectInteger(FOLIAGE, entry, "triangles", path),
      extentYards: expectNumber(FOLIAGE, entry, "extentYards", path),
      textureFdids,
      ...(heightYards === undefined ? {} : { heightYards }),
      ...(radiusYards === undefined ? {} : { radiusYards }),
      ...(centerZYards === undefined ? {} : { centerZYards }),
      ...(halfExtentYards === undefined ? {} : { halfExtentYards }),
      ...(hasMeshes === undefined ? {} : { hasMeshes }),
    };
  });
  const tiles = expectArray(FOLIAGE, root, "tiles", "$").map((item, i) => {
    const path = `$.tiles[${String(i)}]`;
    const tile = expectObject(FOLIAGE, item, path);
    return {
      wx: expectInteger(FOLIAGE, tile, "wx", path),
      wy: expectInteger(FOLIAGE, tile, "wy", path),
      file: expectString(FOLIAGE, tile, "file", path),
      instances: expectInteger(FOLIAGE, tile, "instances", path),
      bytes: expectInteger(FOLIAGE, tile, "bytes", path),
    };
  });
  const supercompression = optionalString(FOLIAGE, root, "supercompression", "$");
  let lod0: FoliageLod0Entry | undefined;
  if (root["lod0"] !== undefined) {
    const lod0Obj = expectObject(FOLIAGE, root["lod0"], "$.lod0");
    const totalInstances = optionalInteger(FOLIAGE, lod0Obj, "totalInstances", "$.lod0");
    lod0 = {
      file: expectString(FOLIAGE, lod0Obj, "file", "$.lod0"),
      count: expectInteger(FOLIAGE, lod0Obj, "count", "$.lod0"),
      bytes: expectInteger(FOLIAGE, lod0Obj, "bytes", "$.lod0"),
      ...(totalInstances === undefined ? {} : { totalInstances }),
    };
  }
  return {
    version: 1,
    partial: expectBoolean(FOLIAGE, root, "partial", "$"),
    atlasBaked: expectBoolean(FOLIAGE, root, "atlasBaked", "$"),
    hasMeshes: expectBoolean(FOLIAGE, root, "hasMeshes", "$"),
    viewsPerSide: expectInteger(FOLIAGE, root, "viewsPerSide", "$"),
    tileSize: expectInteger(FOLIAGE, root, "tileSize", "$"),
    layersPerSpecies: expectInteger(FOLIAGE, root, "layersPerSpecies", "$"),
    maxLayers: expectInteger(FOLIAGE, root, "maxLayers", "$"),
    importedAtMs: expectNumber(FOLIAGE, root, "importedAtMs", "$"),
    ...(supercompression === undefined ? {} : { supercompression }),
    ...(lod0 === undefined ? {} : { lod0 }),
    pages,
    species,
    tiles,
  };
}

/**
 * Validates a buildings index document.
 *
 * @param json - Parsed document.
 * @returns The typed index.
 * @throws {FormatError} With code `unsupported-version` for other versions, or `invalid-index` when a field is missing or
 * has the wrong type.
 */
export function parseBuildingsIndex(json: unknown): BuildingsIndex {
  const version = readIndexVersion(BUILDINGS, json);
  if (version !== 2 && version !== 3) {
    throw new FormatError(BUILDINGS, "unsupported-version", `version ${String(version)}, this reader reads 2 or 3`);
  }
  const root = expectObject(BUILDINGS, json, "$");
  const tiles = expectArray(BUILDINGS, root, "tiles", "$").map((item, i) => {
    const path = `$.tiles[${String(i)}]`;
    const tile = expectObject(BUILDINGS, item, path);
    return {
      wx: expectInteger(BUILDINGS, tile, "wx", path),
      wy: expectInteger(BUILDINGS, tile, "wy", path),
      file: expectString(BUILDINGS, tile, "file", path),
      triangles: expectInteger(BUILDINGS, tile, "triangles", path),
      bytes: expectInteger(BUILDINGS, tile, "bytes", path),
    };
  });
  const chunks =
    root["chunks"] === undefined
      ? undefined
      : expectArray(BUILDINGS, root, "chunks", "$").map((item, i) => {
          const path = `$.chunks[${String(i)}]`;
          const chunk = expectObject(BUILDINGS, item, path);
          return {
            cx: expectInteger(BUILDINGS, chunk, "cx", path),
            cy: expectInteger(BUILDINGS, chunk, "cy", path),
            wxMin: expectInteger(BUILDINGS, chunk, "wxMin", path),
            wyMin: expectInteger(BUILDINGS, chunk, "wyMin", path),
            wxMax: expectInteger(BUILDINGS, chunk, "wxMax", path),
            wyMax: expectInteger(BUILDINGS, chunk, "wyMax", path),
            file: expectString(BUILDINGS, chunk, "file", path),
            triangles: expectInteger(BUILDINGS, chunk, "triangles", path),
            bytes: expectInteger(BUILDINGS, chunk, "bytes", path),
          };
        });
  return { version, tiles, ...(chunks === undefined ? {} : { chunks }) };
}

/**
 * Asserts that a value is a plain object.
 *
 * @param format - Format name for the error message.
 * @param value - Value to check.
 * @param path - JSON path of the value, for the message.
 * @returns The value as a record.
 * @throws {FormatError} With code `invalid-index` when the value is not an object or is an array.
 */
function expectObject(format: string, value: unknown, path: string): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new FormatError(format, "invalid-index", `${path} must be an object`);
  }
  return value as Record<string, unknown>;
}

/**
 * Reads an array field.
 *
 * @param format - Format name for the error message.
 * @param object - Parent object.
 * @param key - Field name.
 * @param path - JSON path of the parent, for the message.
 * @returns The array.
 * @throws {FormatError} With code `invalid-index` when the field is not an array.
 */
function expectArray(format: string, object: Record<string, unknown>, key: string, path: string): unknown[] {
  const value = object[key];
  if (!Array.isArray(value)) {
    throw new FormatError(format, "invalid-index", `${path}.${key} must be an array`);
  }
  return value;
}

/**
 * Reads a finite number field.
 *
 * @param format - Format name for the error message.
 * @param object - Parent object.
 * @param key - Field name.
 * @param path - JSON path of the parent, for the message.
 * @returns The number.
 * @throws {FormatError} With code `invalid-index` when the field is not a finite number.
 */
function expectNumber(format: string, object: Record<string, unknown>, key: string, path: string): number {
  const value = object[key];
  if (typeof value !== "number" || !Number.isFinite(value)) {
    throw new FormatError(format, "invalid-index", `${path}.${key} must be a finite number`);
  }
  return value;
}

/**
 * Reads an integer field.
 *
 * @param format - Format name for the error message.
 * @param object - Parent object.
 * @param key - Field name.
 * @param path - JSON path of the parent, for the message.
 * @returns The integer.
 * @throws {FormatError} With code `invalid-index` when the field is not an integer.
 */
function expectInteger(format: string, object: Record<string, unknown>, key: string, path: string): number {
  const value = object[key];
  if (typeof value !== "number" || !Number.isInteger(value)) {
    throw new FormatError(format, "invalid-index", `${path}.${key} must be an integer`);
  }
  return value;
}

/**
 * Reads a string field.
 *
 * @param format - Format name for the error message.
 * @param object - Parent object.
 * @param key - Field name.
 * @param path - JSON path of the parent, for the message.
 * @returns The string.
 * @throws {FormatError} With code `invalid-index` when the field is not a string.
 */
function expectString(format: string, object: Record<string, unknown>, key: string, path: string): string {
  const value = object[key];
  if (typeof value !== "string") {
    throw new FormatError(format, "invalid-index", `${path}.${key} must be a string`);
  }
  return value;
}

/**
 * Reads a boolean field.
 *
 * @param format - Format name for the error message.
 * @param object - Parent object.
 * @param key - Field name.
 * @param path - JSON path of the parent, for the message.
 * @returns The boolean.
 * @throws {FormatError} With code `invalid-index` when the field is not a boolean.
 */
function expectBoolean(format: string, object: Record<string, unknown>, key: string, path: string): boolean {
  const value = object[key];
  if (typeof value !== "boolean") {
    throw new FormatError(format, "invalid-index", `${path}.${key} must be a boolean`);
  }
  return value;
}

/**
 * Reads an optional finite number field.
 *
 * @param format - Format name for the error message.
 * @param object - Parent object.
 * @param key - Field name.
 * @param path - JSON path of the parent, for the message.
 * @returns The number, or `undefined` when the field is absent.
 * @throws {FormatError} With code `invalid-index` when the field is present but not a finite number.
 */
function optionalNumber(
  format: string,
  object: Record<string, unknown>,
  key: string,
  path: string,
): number | undefined {
  return object[key] === undefined ? undefined : expectNumber(format, object, key, path);
}

/**
 * Reads an optional boolean field.
 *
 * @param format - Format name for the error message.
 * @param object - Parent object.
 * @param key - Field name.
 * @param path - JSON path of the parent, for the message.
 * @returns The boolean, or `undefined` when the field is absent.
 * @throws {FormatError} With code `invalid-index` when the field is present but not a boolean.
 */
function optionalBoolean(
  format: string,
  object: Record<string, unknown>,
  key: string,
  path: string,
): boolean | undefined {
  return object[key] === undefined ? undefined : expectBoolean(format, object, key, path);
}

/**
 * Reads an optional string field.
 *
 * @param format - Format name for the error message.
 * @param object - Parent object.
 * @param key - Field name.
 * @param path - JSON path of the parent, for the message.
 * @returns The string, or `undefined` when the field is absent.
 * @throws {FormatError} With code `invalid-index` when the field is present but not a string.
 */
function optionalString(
  format: string,
  object: Record<string, unknown>,
  key: string,
  path: string,
): string | undefined {
  return object[key] === undefined ? undefined : expectString(format, object, key, path);
}

/**
 * Reads an optional integer field.
 *
 * @param format - Format name for the error message.
 * @param object - Parent object.
 * @param key - Field name.
 * @param path - JSON path of the parent, for the message.
 * @returns The integer, or `undefined` when the field is absent.
 * @throws {FormatError} With code `invalid-index` when the field is present but not an integer.
 */
function optionalInteger(
  format: string,
  object: Record<string, unknown>,
  key: string,
  path: string,
): number | undefined {
  return object[key] === undefined ? undefined : expectInteger(format, object, key, path);
}
