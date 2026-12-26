/**
 * Walkability overlay planner (pure). Computes desired world cells from the camera and viewport, manages slot
 * residency (`VramLru`), first-fit 256-byte-aligned surface arena allocation, thrash detection, class style table
 * encoding, and surface/link geometry packing.
 *
 * This module is pure: no WebGPU, DOM or clock globals. Time is passed in through a clock function.
 */

import { tiltFactorFromPitch } from "../../camera/projection.js";
import type { ViewportSize } from "../../camera/state.js";
import { computeCameraGeometry, worldFrustumPlanes } from "../../camera/view.js";
import type { CameraState } from "../../core/camera.js";
import { VramLru } from "../../resources/vram-lru.js";
import { type MapFrame, type MapFrameTable, TILE_YD } from "../../tiles/client-frame.js";
import { planTiles } from "../../tiles/planner.js";
import { aabbIntersectsFrustum, distanceToBox } from "../../tiles/quadtree.js";
import {
  DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS,
  TERRAIN_EXAGGERATION,
  type TerrainHeightBounds,
  effectiveTerrainHeightRange,
} from "../../tiles/terrain-grid.js";
import type { WwlkCellPayload } from "../../tiles/walk-cell.js";
import {
  LINK_STYLE,
  NO_DATA_STYLE,
  WALK_CLASSES,
  WALK_LEGEND,
  WALK_PATTERN_IDS,
  overlayClassOf,
  type WalkOverlayClass,
  type WalkStyle,
} from "../../tiles/walk-classes.js";
import { CELL_SIZE_YARDS, WORLD_CELLS_PER_AXIS } from "../../tiles/world-grid.js";

/** Edge length in texels of one walkability raster class layer (`512 x 512 r8uint`). */
export const WALK_CLASS_TILE_TEXELS = 512;

/** Byte size of one walkability class texture array layer (`512 * 512 * 1 = 262,144` bytes). */
export const WALK_CLASS_SLOT_BYTES = WALK_CLASS_TILE_TEXELS * WALK_CLASS_TILE_TEXELS;

/** Default VRAM budget for the walkability class texture array (`64 MiB`). */
export const WALK_CLASS_BUDGET_BYTES = 64 * 1024 * 1024;

/** Byte capacity of the walkability surface vertex and index arena (`56 MiB`). */
export const WALK_SURFACE_ARENA_BYTES = 56 * 1024 * 1024;

/** Required byte alignment of every surface arena allocation. */
export const WALK_ARENA_ALIGNMENT = 256;

/** Edge length of the world-cell lookup texture (`128 x 128 r16uint`, 32 KiB). */
export const WALK_LOOKUP_SIZE = WORLD_CELLS_PER_AXIS;

/** Lookup texture sentinel meaning the world cell is not resident. */
export const WALK_LOOKUP_NOT_RESIDENT = 0xffff;

/** Lookup texture sentinel meaning the world cell has no data (grey hatch). */
export const WALK_LOOKUP_NO_DATA = 0xfffe;

/** Maximum quadtree zoom used to select walkability cells (`2^7 = 128` world cells per axis). */
export const WALK_MAX_ZOOM = 7;

/** Terrain-aligned screen-space error threshold in pixels. */
export const WALK_ERROR_THRESHOLD_PX = 1;

/** Rolling window in milliseconds for thrash detection. */
export const WALK_THRASH_WINDOW_MS = 2000;

/** Number of entries in the GPU class style lookup table. */
export const WALK_STYLE_TABLE_ENTRIES = 32;

/** Index in the 32-entry style table reserved for off-mesh links. */
export const WALK_STYLE_LINK_INDEX = 30;

/** Index in the 32-entry style table reserved for `noData` cells. */
export const WALK_STYLE_NO_DATA_INDEX = 31;

/** Floats per packed surface vertex: `x`, `y`, `B`, `classId` (16 bytes). */
export const WALK_SURFACE_VERTEX_FLOATS = 4;

/** Byte stride of one packed surface vertex. */
export const WALK_SURFACE_VERTEX_BYTES = WALK_SURFACE_VERTEX_FLOATS * 4;

/** Floats per packed link instance: `ax, ay, az, bx, by, bz, horizLen, bidirectional` (32 bytes). */
export const WALK_LINK_INSTANCE_FLOATS = 8;

/** Byte stride of one packed link instance. */
export const WALK_LINK_INSTANCE_BYTES = WALK_LINK_INSTANCE_FLOATS * 4;

/** Maximum XY distance in yards for matching a link endpoint to a surface vertex's `B`. */
const LINK_SURFACE_MATCH_RADIUS_YD = 2.0;

/** One legend entry exposed by the walkability layer. */
export interface WalkabilityLegendEntry {
  /** Legend key (`options.walkability.legend.<key>`). */
  readonly key: string;
  /** CSS colour string (`#RRGGBB`). */
  readonly colour: string;
  /** Pattern name. */
  readonly pattern: string;
}

/** One world cell selected for the current frame. */
export interface DesiredWalkCell {
  /** Canonical cell key (`"{wx}_{wy}"`). */
  readonly key: string;
  /** World column (`0..127`). */
  readonly wx: number;
  /** World row (`0..127`). */
  readonly wy: number;
  /** Euclidean distance in yards from the camera eye to the cell AABB. */
  readonly distanceYards: number;
}

/** Discovered placed map footprint in world-cell coordinates. */
export interface MapFootprintRect {
  /** Map identifier. */
  readonly mapId: number;
  /** Map frame metadata. */
  readonly frame: MapFrame;
  /** Inclusive west world column. */
  readonly minWx: number;
  /** Inclusive east world column. */
  readonly maxWx: number;
  /** Inclusive north world row. */
  readonly minWy: number;
  /** Inclusive south world row. */
  readonly maxWy: number;
}

/** Vertical `B` bounds of a resident cell used to refine 2.5D frustum culling. */
export interface ResidentCellHeightBounds {
  /** Lowest baked `B` over the cell's surface vertices. */
  readonly bMin: number;
  /** Highest baked `B` over the cell's surface vertices. */
  readonly bMax: number;
}

/** Inputs to {@link desiredCells}. */
export interface DesiredCellsOptions {
  /** Current camera pose. */
  readonly camera: CameraState;
  /** Viewport dimensions in pixels. */
  readonly viewport: ViewportSize;
  /** Maximum number of cells to return (pool slot count). */
  readonly slotCount: number;
  /** Raw terrain elevation bounds in yards. Defaults to {@link DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS}. */
  readonly heightRangeYards?: TerrainHeightBounds;
  /** Screen-space error threshold in pixels. Defaults to {@link WALK_ERROR_THRESHOLD_PX}. */
  readonly errorThresholdPx?: number;
  /** Optional placed map footprints to restrict candidate cells to placed maps. */
  readonly mapFootprints?: readonly MapFootprintRect[] | undefined;
  /** Optional per-cell resident surface `B` bounds used to refine culling `[S * bMin, S * bMax]`. */
  readonly residentBounds?: ReadonlyMap<string, ResidentCellHeightBounds>;
}

/** Result of {@link desiredCells}. */
export interface DesiredCellsResult {
  /** Selected world cells, nearest first, capped at `slotCount`. */
  readonly cells: readonly DesiredWalkCell[];
  /** `true` when more visible cells existed than `slotCount`. */
  readonly partial: boolean;
  /** Effective terrain height bounds applied for this frame's pitch. */
  readonly heightRange: TerrainHeightBounds;
}

/** Byte range allocated inside the surface arena. */
export interface ArenaRange {
  /** Start byte offset, aligned to {@link WALK_ARENA_ALIGNMENT}. */
  readonly offset: number;
  /** Allocated byte length, aligned to {@link WALK_ARENA_ALIGNMENT} (or `0` for empty). */
  readonly size: number;
}

/** Packed vertex and `u32` index arrays ready to upload into the surface arena. */
export interface PackedSurfaceGeometry {
  /** Interleaved vertex floats (`x, y, B, classId`), 4 floats per vertex. */
  readonly vertices: Float32Array;
  /** `u32` triangle indices sorted by average `B` ascending so upper levels win in 2D. */
  readonly indices: Uint32Array;
  /** Number of vertices. */
  readonly vertexCount: number;
  /** Number of indices (`3 * triangleCount`). */
  readonly indexCount: number;
  /** Byte length of the vertex region. */
  readonly vertexBytes: number;
  /** Byte offset of the index region relative to the cell's arena offset (aligned to 256 bytes). */
  readonly indexOffsetBytes: number;
  /** Total arena bytes required (aligned to 256 bytes). */
  readonly totalBytes: number;
}

/** One resolved off-mesh link in world-plane float64 coordinates (converted to RTC on upload). */
export interface ResolvedWalkLink {
  /** World-plane X of end A in yards. */
  readonly ax: number;
  /** World-plane Y of end A in yards. */
  readonly ay: number;
  /** Height `B` (or `zEngine` fallback) of end A in yards. */
  readonly az: number;
  /** World-plane X of end B in yards. */
  readonly bx: number;
  /** World-plane Y of end B in yards. */
  readonly by: number;
  /** Height `B` (or `zEngine` fallback) of end B in yards. */
  readonly bz: number;
  /** Horizontal distance between ends A and B in yards. */
  readonly horizLength: number;
  /** `1` when bidirectional, else `0`. */
  readonly bidirectional: number;
}

/** Lifecycle state of a tracked walkability cell in residency. */
export type WalkCellState = "queued" | "uploading" | "ready" | "noData";

/**
 * Formats the canonical key of a world cell.
 *
 * @param wx - World column (`0..127`).
 * @param wy - World row (`0..127`).
 * @returns Key string `"{wx}_{wy}"`.
 */
export function walkCellKey(wx: number, wy: number): string {
  return `${String(wx)}_${String(wy)}`;
}

/**
 * Computes the number of class texture array layers that fit within both device limits and the 64 MiB class budget.
 *
 * @param maxTextureArrayLayers - `device.limits.maxTextureArrayLayers`, must be a positive integer.
 * @param budgetBytes - Byte budget for the class texture array. Defaults to {@link WALK_CLASS_BUDGET_BYTES}.
 * @returns `min(maxTextureArrayLayers, floor(budgetBytes / WALK_CLASS_SLOT_BYTES))`.
 * @throws {RangeError} When `maxTextureArrayLayers` is not a positive integer or `budgetBytes` cannot hold one slot.
 */
export function computeWalkSlotCount(
  maxTextureArrayLayers: number,
  budgetBytes: number = WALK_CLASS_BUDGET_BYTES,
): number {
  if (!Number.isInteger(maxTextureArrayLayers) || maxTextureArrayLayers < 1) {
    throw new RangeError(`maxTextureArrayLayers must be a positive integer, got ${String(maxTextureArrayLayers)}`);
  }
  if (!Number.isFinite(budgetBytes) || budgetBytes < WALK_CLASS_SLOT_BYTES) {
    throw new RangeError(
      `class budget must hold at least one slot (${String(WALK_CLASS_SLOT_BYTES)} B), got ${String(budgetBytes)}`,
    );
  }
  const byBudget = Math.floor(budgetBytes / WALK_CLASS_SLOT_BYTES);
  return Math.min(maxTextureArrayLayers, byBudget);
}

/**
 * Returns the 11 walkability legend entries in section 6.2 display order.
 *
 * @returns Frozen array of legend entries.
 */
export function walkabilityLegend(): readonly WalkabilityLegendEntry[] {
  return WALK_LEGEND;
}

/**
 * Discovers every placed map footprint stored in a {@link MapFrameTable} by scanning the 128 x 128 world grid once
 * and skipping across each discovered rectangle.
 *
 * @param frames - Validated map frame table.
 * @returns Discovered map footprints sorted by `mapId`.
 */
export function discoverMapFootprints(frames: MapFrameTable): readonly MapFootprintRect[] {
  const seen = new Map<number, MapFootprintRect>();
  for (let wy = 0; wy < WORLD_CELLS_PER_AXIS; wy += 1) {
    const py = (wy + 0.5) * TILE_YD;
    for (let wx = 0; wx < WORLD_CELLS_PER_AXIS; wx += 1) {
      const px = (wx + 0.5) * TILE_YD;
      const frame = frames.mapAt(px, py);
      if (frame === null) {
        continue;
      }
      const maxWx = frame.worldX + frame.footprint.maxX;
      if (!seen.has(frame.mapId)) {
        seen.set(frame.mapId, {
          mapId: frame.mapId,
          frame,
          minWx: frame.worldX + frame.footprint.minX,
          maxWx,
          minWy: frame.worldY + frame.footprint.minY,
          maxWy: frame.worldY + frame.footprint.maxY,
        });
      }
      wx = maxWx;
    }
  }
  const result = [...seen.values()];
  result.sort((a, b) => a.mapId - b.mapId);
  return result;
}

/**
 * Selects visible world cells for the walkability overlay at any zoom level, using terrain SSE and the tilt-scaled
 * height range, refining frustum culling for resident cells with `[S * bMin, S * bMax]`, and capping demand to
 * `slotCount` nearest first.
 *
 * @param options - Camera, viewport, slot cap, height range and optional footprints/resident bounds.
 * @returns Selected cells, whether demand was capped (`partial`), and the effective height range used.
 * @throws {RangeError} When `slotCount` is not a positive integer or camera/viewport inputs are invalid.
 */
export function desiredCells(options: DesiredCellsOptions): DesiredCellsResult {
  if (!Number.isInteger(options.slotCount) || options.slotCount < 1) {
    throw new RangeError(`slotCount must be a positive integer, got ${String(options.slotCount)}`);
  }
  const rawRange = options.heightRangeYards ?? DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS;
  const effectiveRange = effectiveTerrainHeightRange(rawRange, options.camera.pitchDeg);
  const errorThresholdPx = options.errorThresholdPx ?? WALK_ERROR_THRESHOLD_PX;
  const scale = TERRAIN_EXAGGERATION * tiltFactorFromPitch(options.camera.pitchDeg);

  const selection = planTiles(options.camera, options.viewport, {
    dataMaxZoom: WALK_MAX_ZOOM,
    overzoomLevels: 0,
    errorThresholdPx,
    heightRangeYards: effectiveRange,
  });

  const geometry = computeCameraGeometry(options.camera, options.viewport);
  const planes = worldFrustumPlanes(geometry);
  const visited = new Uint8Array(WORLD_CELLS_PER_AXIS * WORLD_CELLS_PER_AXIS);
  const candidates: DesiredWalkCell[] = [];
  const footprints = options.mapFootprints;
  const residentBounds = options.residentBounds;

  const considerCell = (wx: number, wy: number): void => {
    const idx = wy * WORLD_CELLS_PER_AXIS + wx;
    if (visited[idx] === 1) {
      return;
    }
    visited[idx] = 1;

    const bounds = {
      minX: wx * CELL_SIZE_YARDS,
      minY: wy * CELL_SIZE_YARDS,
      maxX: (wx + 1) * CELL_SIZE_YARDS,
      maxY: (wy + 1) * CELL_SIZE_YARDS,
    };
    const key = walkCellKey(wx, wy);
    const resident = residentBounds?.get(key);
    let zMin = effectiveRange.min;
    let zMax = effectiveRange.max;
    if (resident !== undefined) {
      if (scale > 0) {
        zMin = scale * resident.bMin;
        zMax = scale * resident.bMax;
      } else {
        zMin = 0;
        zMax = 0;
      }
    }
    if (!aabbIntersectsFrustum(bounds, zMin, zMax, planes)) {
      return;
    }
    const distanceYards = distanceToBox(geometry.eye, bounds, zMin, zMax);
    candidates.push({ key, wx, wy, distanceYards });
  };

  for (const tile of selection.tiles) {
    const { z, x, y } = tile.dataId;
    const span = 1 << Math.max(0, WALK_MAX_ZOOM - z);
    const minWx = x * span;
    const maxWx = Math.min(WORLD_CELLS_PER_AXIS - 1, minWx + span - 1);
    const minWy = y * span;
    const maxWy = Math.min(WORLD_CELLS_PER_AXIS - 1, minWy + span - 1);

    if (footprints !== undefined) {
      for (const rect of footprints) {
        const startX = Math.max(minWx, rect.minWx);
        const endX = Math.min(maxWx, rect.maxWx);
        const startY = Math.max(minWy, rect.minWy);
        const endY = Math.min(maxWy, rect.maxWy);
        if (startX > endX || startY > endY) {
          continue;
        }
        for (let wy = startY; wy <= endY; wy += 1) {
          for (let wx = startX; wx <= endX; wx += 1) {
            considerCell(wx, wy);
          }
        }
      }
    } else {
      for (let wy = minWy; wy <= maxWy; wy += 1) {
        for (let wx = minWx; wx <= maxWx; wx += 1) {
          considerCell(wx, wy);
        }
      }
    }
  }

  candidates.sort((a, b) => a.distanceYards - b.distanceYards || a.wy - b.wy || a.wx - b.wx);
  const partial = candidates.length > options.slotCount;
  const capped = partial ? candidates.slice(0, options.slotCount) : candidates;
  return {
    cells: capped,
    partial,
    heightRange: effectiveRange,
  };
}

/**
 * Pure first-fit range allocator with fixed byte alignment (256 bytes by default) and coalescing on free.
 */
export class ArenaAllocator {
  /** Total arena capacity in bytes. */
  private readonly capacity: number;
  /** Allocation alignment in bytes. */
  private readonly alignment: number;
  /** Free blocks sorted by ascending offset. */
  private readonly freeBlocks: { offset: number; size: number }[];
  /** Currently allocated bytes. */
  private used = 0;

  /**
   * Creates an empty arena allocator.
   *
   * @param capacityBytes - Total byte capacity; must be a positive integer multiple of `alignment`.
   * @param alignment - Byte alignment for every allocation. Defaults to {@link WALK_ARENA_ALIGNMENT}.
   * @throws {RangeError} When `capacityBytes` or `alignment` is invalid.
   */
  constructor(capacityBytes: number, alignment: number = WALK_ARENA_ALIGNMENT) {
    if (!Number.isInteger(alignment) || alignment < 1) {
      throw new RangeError(`alignment must be a positive integer, got ${String(alignment)}`);
    }
    if (!Number.isInteger(capacityBytes) || capacityBytes < alignment || capacityBytes % alignment !== 0) {
      throw new RangeError(
        `capacityBytes must be a positive multiple of ${String(alignment)}, got ${String(capacityBytes)}`,
      );
    }
    this.capacity = capacityBytes;
    this.alignment = alignment;
    this.freeBlocks = [{ offset: 0, size: capacityBytes }];
  }

  /**
   * Allocates the first free range large enough to hold `bytes` rounded up to alignment.
   *
   * @param bytes - Requested byte size (`>= 0`). `0` returns an empty range `{ offset: 0, size: 0 }`.
   * @returns The allocated range, or `null` when no contiguous free block fits.
   * @throws {RangeError} When `bytes` is negative or not finite.
   */
  alloc(bytes: number): ArenaRange | null {
    if (!Number.isFinite(bytes) || bytes < 0) {
      throw new RangeError(`allocation size must be a non-negative finite number, got ${String(bytes)}`);
    }
    if (bytes === 0) {
      return { offset: 0, size: 0 };
    }
    const alignedSize = Math.ceil(bytes / this.alignment) * this.alignment;
    for (let i = 0; i < this.freeBlocks.length; i += 1) {
      const block = this.freeBlocks[i] as { offset: number; size: number };
      if (block.size < alignedSize) {
        continue;
      }
      const offset = block.offset;
      if (block.size === alignedSize) {
        this.freeBlocks.splice(i, 1);
      } else {
        block.offset += alignedSize;
        block.size -= alignedSize;
      }
      this.used += alignedSize;
      return { offset, size: alignedSize };
    }
    return null;
  }

  /**
   * Returns a previously allocated range to the free list and coalesces adjacent free blocks.
   *
   * @param range - Range returned by {@link ArenaAllocator.alloc}. Empty ranges (`size === 0`) are ignored.
   * @throws {RangeError} When the range is out of bounds, misaligned, or overlaps an already-free block.
   */
  free(range: ArenaRange): void {
    if (range.size === 0) {
      return;
    }
    if (
      !Number.isInteger(range.offset) ||
      !Number.isInteger(range.size) ||
      range.offset < 0 ||
      range.size < 0 ||
      range.offset % this.alignment !== 0 ||
      range.size % this.alignment !== 0 ||
      range.offset + range.size > this.capacity
    ) {
      throw new RangeError(`invalid arena range [${String(range.offset)}, +${String(range.size)})`);
    }
    const end = range.offset + range.size;
    let insertAt = 0;
    while (
      insertAt < this.freeBlocks.length &&
      (this.freeBlocks[insertAt] as { offset: number }).offset < range.offset
    ) {
      insertAt += 1;
    }
    const prev = insertAt > 0 ? this.freeBlocks[insertAt - 1] : undefined;
    const next = insertAt < this.freeBlocks.length ? this.freeBlocks[insertAt] : undefined;
    if (prev !== undefined && prev.offset + prev.size > range.offset) {
      throw new RangeError(`arena double-free or overlap at offset ${String(range.offset)}`);
    }
    if (next !== undefined && end > next.offset) {
      throw new RangeError(`arena double-free or overlap at offset ${String(range.offset)}`);
    }

    const mergesPrev = prev !== undefined && prev.offset + prev.size === range.offset;
    const mergesNext = next !== undefined && end === next.offset;
    if (mergesPrev && mergesNext) {
      prev.size += range.size + next.size;
      this.freeBlocks.splice(insertAt, 1);
    } else if (mergesPrev) {
      prev.size += range.size;
    } else if (mergesNext) {
      next.offset = range.offset;
      next.size += range.size;
    } else {
      this.freeBlocks.splice(insertAt, 0, { offset: range.offset, size: range.size });
    }
    this.used -= range.size;
  }

  /**
   * Returns total bytes currently allocated.
   *
   * @returns Used bytes.
   */
  usedBytes(): number {
    return this.used;
  }

  /**
   * Returns total free bytes across all free blocks.
   *
   * @returns Free bytes.
   */
  freeBytes(): number {
    return this.capacity - this.used;
  }

  /**
   * Returns total arena capacity in bytes.
   *
   * @returns Capacity in bytes.
   */
  capacityBytes(): number {
    return this.capacity;
  }

  /**
   * Returns the size of the largest contiguous free block in bytes.
   *
   * @returns Largest free block size.
   */
  largestFreeBlock(): number {
    let best = 0;
    for (const block of this.freeBlocks) {
      if (block.size > best) {
        best = block.size;
      }
    }
    return best;
  }
}

/** Tracked eviction entry for {@link ThrashDetector}. */
interface EvictionEntry {
  /** Timestamp in milliseconds when the cell was evicted. */
  readonly atMs: number;
  /** Remains `true` only while the cell stayed continuously desired after eviction. */
  stayedDesired: boolean;
}

/**
 * Pure detector for slot thrashing and evictions of desired cells.
 *
 * A cell evicted while desired increments `evictedWhileDesired`. If that same cell is requested again within
 * `windowMs` (2 seconds by default) while it stayed desired, `thrash` increments.
 */
export class ThrashDetector {
  /** Clock function returning monotonic milliseconds. */
  private readonly nowMs: () => number;
  /** Thrash detection window in milliseconds. */
  private readonly windowMs: number;
  /** Recent evictions keyed by cell key. */
  private readonly evictions = new Map<string, EvictionEntry>();
  /** Cumulative count of thrash events. */
  private thrashCount = 0;
  /** Cumulative count of evictions of desired cells. */
  private evictedDesiredCount = 0;

  /**
   * Creates a thrash detector.
   *
   * @param nowMs - Clock function returning milliseconds.
   * @param windowMs - Thrash window in milliseconds. Defaults to {@link WALK_THRASH_WINDOW_MS} (2000 ms).
   * @throws {RangeError} When `windowMs` is negative or not finite.
   */
  constructor(nowMs: () => number, windowMs: number = WALK_THRASH_WINDOW_MS) {
    if (!Number.isFinite(windowMs) || windowMs < 0) {
      throw new RangeError(`windowMs must be a non-negative finite number, got ${String(windowMs)}`);
    }
    this.nowMs = nowMs;
    this.windowMs = windowMs;
  }

  /**
   * Cumulative count of cells evicted and re-requested within the window while staying desired.
   *
   * @returns Thrash count.
   */
  get thrash(): number {
    return this.thrashCount;
  }

  /**
   * Cumulative count of cells evicted while present in the desired set.
   *
   * @returns Evicted-while-desired count.
   */
  get evictedWhileDesired(): number {
    return this.evictedDesiredCount;
  }

  /**
   * Records a cell eviction.
   *
   * @param key - Canonical cell key.
   * @param wasDesired - `true` when the evicted cell was in the desired set at eviction time.
   * @returns Whether the eviction counted as `evictedWhileDesired`.
   */
  recordEviction(key: string, wasDesired: boolean): boolean {
    const now = this.nowMs();
    this.evictions.set(key, { atMs: now, stayedDesired: wasDesired });
    if (wasDesired) {
      this.evictedDesiredCount += 1;
    }
    return wasDesired;
  }

  /**
   * Updates eviction entries against the current frame's desired set and prunes expired entries.
   *
   * @param desiredKeys - Set of cell keys desired in the current frame.
   */
  onDesiredSet(desiredKeys: ReadonlySet<string>): void {
    const now = this.nowMs();
    for (const [key, entry] of this.evictions) {
      if (now - entry.atMs > this.windowMs) {
        this.evictions.delete(key);
        continue;
      }
      if (!desiredKeys.has(key)) {
        entry.stayedDesired = false;
      }
    }
  }

  /**
   * Records a request for a cell and reports whether it counts as a thrash event.
   *
   * @param key - Canonical cell key being requested.
   * @returns `true` when the cell was evicted within `windowMs` while staying desired.
   */
  recordRequest(key: string): boolean {
    const entry = this.evictions.get(key);
    if (entry === undefined) {
      return false;
    }
    const elapsed = this.nowMs() - entry.atMs;
    if (elapsed > this.windowMs) {
      this.evictions.delete(key);
      return false;
    }
    if (entry.stayedDesired) {
      this.thrashCount += 1;
      this.evictions.delete(key);
      return true;
    }
    return false;
  }

  /**
   * Clears tracked evictions and resets both counters to 0.
   */
  reset(): void {
    this.evictions.clear();
    this.thrashCount = 0;
    this.evictedDesiredCount = 0;
  }
}

/**
 * Parses a `#RRGGBB` CSS colour string into linear/sRGB `[0..1]` RGB channels, or `[0, 0, 0]` for `"transparent"`.
 *
 * @param colour - CSS hex colour or `"transparent"`.
 * @returns `[r, g, b]` in `0..1`.
 */
function parseStyleRgb(colour: string): readonly [number, number, number] {
  if (colour === "transparent" || !colour.startsWith("#") || colour.length !== 7) {
    return [0, 0, 0];
  }
  const r = Number.parseInt(colour.slice(1, 3), 16) / 255;
  const g = Number.parseInt(colour.slice(3, 5), 16) / 255;
  const b = Number.parseInt(colour.slice(5, 7), 16) / 255;
  return [r, g, b];
}

/**
 * Writes one {@link WalkStyle} into the 32-entry GPU style table at `index`.
 *
 * @param table - Destination float array (32 entries x 8 floats).
 * @param index - Entry index (`0..31`).
 * @param style - Style to encode.
 */
function writeStyleEntry(table: Float32Array, index: number, style: WalkStyle): void {
  const [r, g, b] = parseStyleRgb(style.colour);
  const base = index * 8;
  table[base] = r;
  table[base + 1] = g;
  table[base + 2] = b;
  table[base + 3] = style.alpha;
  table[base + 4] = WALK_PATTERN_IDS[style.pattern];
  table[base + 5] = 0;
  table[base + 6] = 0;
  table[base + 7] = 0;
}

/**
 * Builds the 32-entry GPU class style uniform table (256 floats / 1024 bytes): entries `0..18` from
 * {@link WALK_CLASSES}, entry 30 from {@link LINK_STYLE}, and entry 31 from {@link NO_DATA_STYLE}. Pattern ids come
 * directly from {@link WALK_PATTERN_IDS}.
 *
 * @returns Float32Array of length `32 * 8 = 256`.
 */
export function buildClassStyleTable(): Float32Array {
  const table = new Float32Array(WALK_STYLE_TABLE_ENTRIES * 8);
  for (const [key, entry] of Object.entries(WALK_CLASSES)) {
    const idx = Number(key);
    if (Number.isInteger(idx) && idx >= 0 && idx < WALK_STYLE_TABLE_ENTRIES) {
      writeStyleEntry(table, idx, entry);
    }
  }
  writeStyleEntry(table, WALK_STYLE_LINK_INDEX, LINK_STYLE);
  writeStyleEntry(table, WALK_STYLE_NO_DATA_INDEX, NO_DATA_STYLE);
  return table;
}

/**
 * Rounds `value` up to a multiple of `alignment`.
 *
 * @param value - Non-negative integer.
 * @param alignment - Positive alignment.
 * @returns Aligned byte size.
 */
function alignUp(value: number, alignment: number): number {
  return Math.ceil(value / alignment) * alignment;
}

/**
 * Packs a decoded cell's surface triangles into arena-ready vertex (`x, y, B, classId`) and `u32` index buffers,
 * splitting shared vertices that belong to triangles of different area classes and sorting triangles by ascending
 * average `B` so upper levels draw over lower levels in 2D.
 *
 * @param surface - Surface data from {@link WwlkCellPayload}.
 * @returns Packed geometry and aligned arena layout, or `null` when the cell has no surface triangles.
 */
export function packSurfaceGeometry(surface: WwlkCellPayload["surface"]): PackedSurfaceGeometry | null {
  const triangleCount = surface.classes.length;
  if (triangleCount === 0 || surface.indices.length < triangleCount * 3) {
    return null;
  }

  const order = new Uint32Array(triangleCount);
  const avgB = new Float32Array(triangleCount);
  for (let t = 0; t < triangleCount; t += 1) {
    order[t] = t;
    const i0 = surface.indices[t * 3] as number;
    const i1 = surface.indices[t * 3 + 1] as number;
    const i2 = surface.indices[t * 3 + 2] as number;
    const b0 = surface.positions[i0 * 4 + 2] ?? 0;
    const b1 = surface.positions[i1 * 4 + 2] ?? 0;
    const b2 = surface.positions[i2 * 4 + 2] ?? 0;
    avgB[t] = (b0 + b1 + b2) / 3;
  }
  order.sort((a, b) => (avgB[a] as number) - (avgB[b] as number));

  const remap = new Map<number, number>();
  const verticesScratch = new Float32Array(triangleCount * 3 * WALK_SURFACE_VERTEX_FLOATS);
  const indices = new Uint32Array(triangleCount * 3);
  let vertexCount = 0;

  for (let outTri = 0; outTri < triangleCount; outTri += 1) {
    const t = order[outTri] as number;
    const cls = surface.classes[t] as number;
    for (let c = 0; c < 3; c += 1) {
      const srcIdx = surface.indices[t * 3 + c] as number;
      const remapKey = srcIdx * 256 + cls;
      let dstIdx = remap.get(remapKey);
      if (dstIdx === undefined) {
        dstIdx = vertexCount;
        vertexCount += 1;
        remap.set(remapKey, dstIdx);
        const srcBase = srcIdx * 4;
        const dstBase = dstIdx * WALK_SURFACE_VERTEX_FLOATS;
        verticesScratch[dstBase] = surface.positions[srcBase] ?? 0;
        verticesScratch[dstBase + 1] = surface.positions[srcBase + 1] ?? 0;
        verticesScratch[dstBase + 2] = surface.positions[srcBase + 2] ?? 0;
        verticesScratch[dstBase + 3] = cls;
      }
      indices[outTri * 3 + c] = dstIdx;
    }
  }

  const vertices = verticesScratch.slice(0, vertexCount * WALK_SURFACE_VERTEX_FLOATS);
  const vertexBytes = vertices.byteLength;
  const indexOffsetBytes = alignUp(vertexBytes, WALK_ARENA_ALIGNMENT);
  const totalBytes = alignUp(indexOffsetBytes + indices.byteLength, WALK_ARENA_ALIGNMENT);

  return {
    vertices,
    indices,
    vertexCount,
    indexCount: indices.length,
    vertexBytes,
    indexOffsetBytes,
    totalBytes,
  };
}

/**
 * Matches a cell-relative link endpoint against the closest surface vertex within {@link LINK_SURFACE_MATCH_RADIUS_YD}
 * to pick its baked `B`, falling back to the endpoint's `zEngine` when no surface vertex matches.
 *
 * @param x - Cell-relative X in yards.
 * @param y - Cell-relative Y in yards.
 * @param zEngine - Fallback `zEngine` height in yards.
 * @param positions - Surface vertex positions (`x, y, B, zEngine`).
 * @returns Matched `B` or `zEngine`.
 */
function matchLinkEndHeight(x: number, y: number, zEngine: number, positions: Float32Array): number {
  const maxDistSq = LINK_SURFACE_MATCH_RADIUS_YD * LINK_SURFACE_MATCH_RADIUS_YD;
  let bestDistSq = maxDistSq;
  let bestB = zEngine;
  const count = positions.length / 4;
  for (let i = 0; i < count; i += 1) {
    const dx = (positions[i * 4] as number) - x;
    const dy = (positions[i * 4 + 1] as number) - y;
    const dSq = dx * dx + dy * dy;
    if (dSq <= bestDistSq) {
      bestDistSq = dSq;
      bestB = positions[i * 4 + 2] as number;
    }
  }
  return bestB;
}

/**
 * Converts a cell's decoded off-mesh links into world-plane {@link ResolvedWalkLink} entries, matching each end to
 * the `B` of its surface triangle (or falling back to `zEngine` for terrain ends).
 *
 * @param payload - Decoded cell payload.
 * @returns Resolved links for this cell.
 */
export function resolveCellLinks(payload: WwlkCellPayload): readonly ResolvedWalkLink[] {
  const count = payload.linkIds.length;
  if (count === 0) {
    return [];
  }
  const baseX = payload.wx * TILE_YD;
  const baseY = payload.wy * TILE_YD;
  const links: ResolvedWalkLink[] = [];
  for (let i = 0; i < count; i += 1) {
    const off = i * 6;
    const axRel = payload.links[off] ?? 0;
    const ayRel = payload.links[off + 1] ?? 0;
    const azRaw = payload.links[off + 2] ?? 0;
    const bxRel = payload.links[off + 3] ?? 0;
    const byRel = payload.links[off + 4] ?? 0;
    const bzRaw = payload.links[off + 5] ?? 0;
    const az = matchLinkEndHeight(axRel, ayRel, azRaw, payload.surface.positions);
    const bz = matchLinkEndHeight(bxRel, byRel, bzRaw, payload.surface.positions);
    const horizLength = Math.hypot(bxRel - axRel, byRel - ayRel);
    links.push({
      ax: baseX + axRel,
      ay: baseY + ayRel,
      az,
      bx: baseX + bxRel,
      by: baseY + byRel,
      bz,
      horizLength,
      bidirectional: payload.linkBidirectional[i] ?? 0,
    });
  }
  return links;
}

/** Default vertical tolerance in displayed yards when matching a 3D pick height to a WWLK surface triangle. */
export const SURFACE_Z_TOLERANCE_YD = 1.0;

/** Barycentric edge tolerance when testing whether a 2D point lies inside a WWLK surface triangle. */
const SURFACE_TRI_EPS = 1e-4;

/** Minimum absolute triangle signed area (2x) required to avoid degenerate divisions. */
const SURFACE_TRI_MIN_DENOM = 1e-6;

/**
 * Resolves the overlay class of a cell's 3D `WWLK` surface triangle covering cell-local `(localX, localY)` at
 * displayed height `targetDisplayedZ`.
 *
 * In 2.5D mode, picks the covering non-zero-class triangle whose interpolated `B * scale` is closest to
 * `targetDisplayedZ` within `zToleranceYd`. In flat 2D mode (`is2d` or `scale <= 0`), picks the covering triangle with
 * the highest baked `B` (matching `surface2dPipeline`'s ascending-`B` draw order).
 *
 * @param surface - Decoded `WWLK` surface triangle arrays of the cell.
 * @param localX - Cell-local X coordinate in yards (`0..TILE_YD`).
 * @param localY - Cell-local Y coordinate in yards (`0..TILE_YD`).
 * @param targetDisplayedZ - Picked surface height in displayed yards.
 * @param scale - Vertical scale factor (`TERRAIN_EXAGGERATION * tiltFactorFromPitch(pitchDeg)`).
 * @param is2d - `true` when the camera is in flat 2D mode.
 * @param zToleranceYd - Maximum vertical distance in displayed yards allowed in 2.5D mode.
 * @returns Overlay class name, or `null` when no surface triangle matches.
 */
export function surfaceClassAt(
  surface: WwlkCellPayload["surface"],
  localX: number,
  localY: number,
  targetDisplayedZ: number,
  scale: number,
  is2d: boolean,
  zToleranceYd: number = SURFACE_Z_TOLERANCE_YD,
): WalkOverlayClass | null {
  const triCount = surface.classes.length;
  if (triCount === 0 || surface.indices.length < triCount * 3) {
    return null;
  }
  const positions = surface.positions;
  const indices = surface.indices;
  const classes = surface.classes;
  const flatMode = is2d || scale <= 0;

  let bestClass: number | null = null;
  let bestMetric = flatMode ? Number.NEGATIVE_INFINITY : zToleranceYd;

  for (let t = 0; t < triCount; t += 1) {
    const cls = classes[t] ?? 0;
    if (cls === 0) {
      continue;
    }
    const i0 = (indices[t * 3] ?? 0) * 4;
    const i1 = (indices[t * 3 + 1] ?? 0) * 4;
    const i2 = (indices[t * 3 + 2] ?? 0) * 4;

    const x0 = positions[i0] ?? 0;
    const y0 = positions[i0 + 1] ?? 0;
    const x1 = positions[i1] ?? 0;
    const y1 = positions[i1 + 1] ?? 0;
    const x2 = positions[i2] ?? 0;
    const y2 = positions[i2 + 1] ?? 0;

    // Fast AABB rejection before computing barycentric weights.
    const minX = Math.min(x0, x1, x2) - SURFACE_TRI_EPS;
    const maxX = Math.max(x0, x1, x2) + SURFACE_TRI_EPS;
    const minY = Math.min(y0, y1, y2) - SURFACE_TRI_EPS;
    const maxY = Math.max(y0, y1, y2) + SURFACE_TRI_EPS;
    if (localX < minX || localX > maxX || localY < minY || localY > maxY) {
      continue;
    }

    const v0x = x1 - x0;
    const v0y = y1 - y0;
    const v1x = x2 - x0;
    const v1y = y2 - y0;
    const denom = v0x * v1y - v1x * v0y;
    if (Math.abs(denom) < SURFACE_TRI_MIN_DENOM) {
      continue;
    }
    const vpx = localX - x0;
    const vpy = localY - y0;
    const invDenom = 1 / denom;
    const u = (vpx * v1y - v1x * vpy) * invDenom;
    const v = (v0x * vpy - vpx * v0y) * invDenom;
    const w = 1 - u - v;
    if (u < -SURFACE_TRI_EPS || v < -SURFACE_TRI_EPS || w < -SURFACE_TRI_EPS) {
      continue;
    }

    const b0 = positions[i0 + 2] ?? 0;
    const b1 = positions[i1 + 2] ?? 0;
    const b2 = positions[i2 + 2] ?? 0;
    const interpB = w * b0 + u * b1 + v * b2;

    if (flatMode) {
      if (interpB > bestMetric) {
        bestMetric = interpB;
        bestClass = cls;
      }
    } else {
      const delta = Math.abs(interpB * scale - targetDisplayedZ);
      if (delta <= bestMetric) {
        bestMetric = delta;
        bestClass = cls;
      }
    }
  }

  return bestClass === null ? null : overlayClassOf(bestClass);
}

/**
 * Pure residency manager pairing the class texture array `VramLru(slotCount * WALK_CLASS_SLOT_BYTES)` with the free
 * slot pool and {@link ThrashDetector}.
 */
export class WalkabilityResidency {
  /** Number of class texture array layers. */
  readonly slotCount: number;
  /** LRU tracking resident and uploading class slots. */
  private readonly lru: VramLru<string, number>;
  /** Unallocated class array slot indices. */
  private readonly freeSlots: number[];
  /** Thrash detector for eviction/re-request monitoring. */
  readonly thrash: ThrashDetector;

  /**
   * Creates an empty residency table.
   *
   * @param slotCount - Number of layers in the class texture array.
   * @param nowMs - Clock function in milliseconds for {@link ThrashDetector}.
   * @throws {RangeError} When `slotCount` is not a positive integer.
   */
  constructor(slotCount: number, nowMs: () => number) {
    if (!Number.isInteger(slotCount) || slotCount < 1) {
      throw new RangeError(`slotCount must be a positive integer, got ${String(slotCount)}`);
    }
    this.slotCount = slotCount;
    this.lru = new VramLru<string, number>(slotCount * WALK_CLASS_SLOT_BYTES);
    this.freeSlots = [];
    for (let i = slotCount - 1; i >= 0; i -= 1) {
      this.freeSlots.push(i);
    }
    this.thrash = new ThrashDetector(nowMs);
  }

  /**
   * Advances the LRU frame counter so protection applies only to cells touched in this frame.
   */
  beginFrame(): void {
    this.lru.beginFrame();
  }

  /**
   * Touches every desired cell that holds a slot (both `ready` and `uploading`) so it cannot be evicted this frame.
   *
   * @param desiredKeys - Desired cell keys of the current frame.
   */
  touchVisible(desiredKeys: ReadonlySet<string>): void {
    for (const key of desiredKeys) {
      this.lru.touch(key);
    }
    this.thrash.onDesiredSet(desiredKeys);
  }

  /**
   * Returns the slot index held by a cell, or `undefined` when it holds no slot.
   *
   * @param key - Canonical cell key.
   * @returns Slot index or `undefined`.
   */
  slotOf(key: string): number | undefined {
    if (!this.lru.has(key)) {
      return undefined;
    }
    return this.lru.touch(key);
  }

  /**
   * Tells whether a cell currently holds a slot in the LRU without touching it.
   *
   * @param key - Canonical cell key.
   * @returns `true` when the cell is in the LRU.
   */
  has(key: string): boolean {
    return this.lru.has(key);
  }

  /**
   * Returns the number of slots currently occupied (`ready` + `uploading`).
   *
   * @returns Occupied slot count (`<= slotCount`).
   */
  occupiedCount(): number {
    return this.lru.count();
  }

  /**
   * Reserves a class array slot for `key`, evicting at most one untouched LRU cell if all slots are full.
   *
   * @param key - Canonical cell key.
   * @param desiredKeys - Current frame's desired set, for thrash accounting.
   * @returns Allocated slot index and any evicted cell keys, or `null` when every slot is protected this frame.
   */
  reserveSlot(
    key: string,
    desiredKeys: ReadonlySet<string>,
  ): { readonly slot: number; readonly evicted: readonly string[] } | null {
    const existing = this.lru.touch(key);
    if (existing !== undefined) {
      return { slot: existing, evicted: [] };
    }
    const slot = this.freeSlots.pop();
    if (slot === undefined) {
      // Reserve against the LRU with a placeholder slot to let VramLru pick the untouched LRU victim.
      const probe = this.lru.reserve(key, WALK_CLASS_SLOT_BYTES, -1);
      if (!probe.accepted) {
        return null;
      }
      const evictedKeys: string[] = [];
      let reclaimedSlot = -1;
      for (const ev of probe.evicted) {
        evictedKeys.push(ev.key);
        this.thrash.recordEviction(ev.key, desiredKeys.has(ev.key));
        if (reclaimedSlot < 0) {
          reclaimedSlot = ev.payload;
        } else {
          this.freeSlots.push(ev.payload);
        }
      }
      if (reclaimedSlot < 0) {
        this.lru.remove(key);
        return null;
      }
      // Update the entry payload to the reclaimed slot index.
      this.lru.reserve(key, WALK_CLASS_SLOT_BYTES, reclaimedSlot);
      return { slot: reclaimedSlot, evicted: evictedKeys };
    }
    const result = this.lru.reserve(key, WALK_CLASS_SLOT_BYTES, slot);
    if (!result.accepted) {
      this.freeSlots.push(slot);
      return null;
    }
    const evictedKeys: string[] = [];
    for (const ev of result.evicted) {
      evictedKeys.push(ev.key);
      this.thrash.recordEviction(ev.key, desiredKeys.has(ev.key));
      this.freeSlots.push(ev.payload);
    }
    return { slot, evicted: evictedKeys };
  }

  /**
   * Releases a cell's slot (for example on upload cancellation or map generation replacement) without counting an
   * eviction.
   *
   * @param key - Canonical cell key.
   * @returns Released slot index, or `undefined` if the cell held no slot.
   */
  releaseSlot(key: string): number | undefined {
    const slot = this.lru.remove(key);
    if (slot !== undefined) {
      this.freeSlots.push(slot);
    }
    return slot;
  }

  /**
   * Evicts the single least-recently-used cell that is NOT in `desiredKeys` (used to reclaim arena bytes when the
   * surface arena is full).
   *
   * @param desiredKeys - Desired cell keys protected from eviction.
   * @returns The evicted cell key and freed slot, or `null` when every occupied cell is desired.
   */
  evictOneNotDesired(desiredKeys: ReadonlySet<string>): { readonly key: string; readonly slot: number } | null {
    for (const key of this.lru.keys()) {
      if (desiredKeys.has(key)) {
        continue;
      }
      const slot = this.lru.remove(key);
      if (slot !== undefined) {
        this.freeSlots.push(slot);
        this.thrash.recordEviction(key, false);
        return { key, slot };
      }
    }
    return null;
  }

  /**
   * Clears all slots and resets the free list.
   */
  clear(): void {
    for (const key of this.lru.keys()) {
      this.lru.remove(key);
    }
    this.freeSlots.length = 0;
    for (let i = this.slotCount - 1; i >= 0; i -= 1) {
      this.freeSlots.push(i);
    }
  }
}
