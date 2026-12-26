/**
 * Walkability overlay layer: raster drape on displayed terrain, WWLK surface triangles (decks, floors, tunnels,
 * doodads, M2s), and off-mesh links with bounded VRAM residency, upload cancellation, dedicated priority band,
 * and zero idle GPU submits.
 */

import { tiltFactorFromPitch } from "../../camera/projection.js";
import { computeCameraGeometry } from "../../camera/view.js";
import {
  IDLE_LAYER_ACTIVITY,
  type FrameInfo,
  type Layer,
  type LayerActivity,
  type LayerContext,
  type LayerPassContext,
} from "../../core/layer.js";
import { PRIORITY_BAND_CRITICAL, PRIORITY_BAND_WALKABILITY, schedulerPriority } from "../../core/scheduler.js";
import type { OpaqueDepthSource } from "../../core/opaque-depth.js";
import type { TerrainSurfaceSource } from "../../core/terrain-surface.js";
import type { DecodeOutcome } from "../../core/workers.js";
import { type MapFrame, type MapFrameTable, TILE_YD } from "../../tiles/client-frame.js";
import { DRAPE_DEPTH_MODE, type DrapeDepthMode } from "../../tiles/overlay-variants.js";
import {
  DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS,
  FLAT_PITCH_EPSILON_DEG,
  SKIRT_DEPTH_YARDS,
  TERRAIN_EXAGGERATION,
  type TerrainHeightBounds,
} from "../../tiles/terrain-grid.js";
import type { WwlkCellPayload } from "../../tiles/walk-cell.js";
import { overlayClassOf } from "../../tiles/walk-classes.js";
import type { WalkIndex, WalkIndexCell } from "../../tiles/walk-index.js";
import { WORLD_EXTENT_YARDS } from "../../tiles/world-grid.js";
import { MAX_WALK_LINKS, type SurfaceDrawEntry, WalkabilityGpu } from "./adapter.js";
import {
  ArenaAllocator,
  type ArenaRange,
  type MapFootprintRect,
  type ResidentCellHeightBounds,
  type ResolvedWalkLink,
  WALK_CLASS_SLOT_BYTES,
  WALK_CLASS_TILE_TEXELS,
  WALK_LINK_INSTANCE_FLOATS,
  WALK_LOOKUP_NOT_RESIDENT,
  WALK_LOOKUP_NO_DATA,
  WALK_SURFACE_ARENA_BYTES,
  WalkabilityResidency,
  type WalkabilityLegendEntry,
  computeWalkSlotCount,
  desiredCells,
  discoverMapFootprints,
  packSurfaceGeometry,
  resolveCellLinks,
  surfaceClassAt,
  walkCellKey,
  walkabilityLegend,
} from "./planner.js";

/** Maximum surface bytes uploaded in a single `UploadQueue` job (`1 MiB`). */
const SURFACE_UPLOAD_CHUNK_BYTES = 1024 * 1024;

/** Default layer identifier. */
const DEFAULT_LAYER_ID = "walkability";

/** Options of {@link createWalkabilityLayer}. */
export interface WalkabilityLayerOptions {
  /** Unique layer id. Defaults to `"walkability"`. */
  readonly id?: string;
  /** Displayed terrain surface source published by the terrain layer. */
  readonly terrain: TerrainSurfaceSource;
  /** Base URL of the tiles volume (for example `"/tiles"`). */
  readonly tilesBaseUrl: string;
  /** Raw terrain elevation bounds in yards (`DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS` in the bridge). */
  readonly heightRangeYards?: TerrainHeightBounds;
  /** Drape depth comparison variant (`"equal"` or `"lift"`). Defaults to {@link DRAPE_DEPTH_MODE}. */
  readonly drapeDepthMode?: DrapeDepthMode;
  /** When `true`, allocates a viewport-size `r8uint` debug class target and enables {@link WalkabilityLayer.debugClassAt}. Defaults to `false`. */
  readonly debugClassTarget?: boolean;
  /** Optional opaque occluder depth source (for example buildings) used to seed the debug depth buffer when `debugClassTarget` is enabled. */
  readonly debugDepthSource?: OpaqueDepthSource;
}

export type { WalkabilityLegendEntry };

/** The walkability overlay; hidden by default (the bridge applies `options.walkability`). */
export interface WalkabilityLayer extends Layer {
  /**
   * Sets the placed map frames used to map world cells to walkability indexes.
   *
   * @param frames - Map frames: placed maps and their footprints.
   */
  setMapFrames(frames: MapFrameTable): void;
  /** Legend entries in the order of section 6.2. */
  readonly legend: readonly WalkabilityLegendEntry[];
  /**
   * Overlay class at an engine-plane point from resident data; `"noData"` for a failed/pending/unreadable cell of a
   * placed map, or `null` when the cell is not resident.
   *
   * When `z` (displayed yards) is provided on a 3D structure pick, resolves strictly against resident `WWLK` surface
   * triangles (returning `null` when no surface triangle matches at that height) rather than falling back to the 2D
   * terrain raster underneath.
   *
   * @param x - Engine-plane X in yards.
   * @param y - Engine-plane Y in yards.
   * @param z - Optional displayed height in yards for 3D structure lookup.
   * @returns Overlay class name, `"noData"`, or `null`.
   */
  classAt(x: number, y: number, z?: number): string | null;
  /**
   * Reads back one texel from the optional `r8uint` debug class target at device pixel `(pxX, pxY)`.
   * Returns `null` when `debugClassTarget` is disabled or the pixel is out of bounds.
   *
   * @param pxX - Device-pixel X coordinate.
   * @param pxY - Device-pixel Y coordinate.
   * @returns Class code (`0..255`), or `null`.
   */
  debugClassAt(pxX: number, pxY: number): Promise<number | null>;
}

/** Per-map index fetch and generation state. */
interface MapIndexState {
  /** Lifecycle status of this map's index. */
  status: "loading" | "loaded" | "none";
  /** Last loaded `navGeneration`, or `null` before load. */
  navGeneration: string | null;
  /** Index entries keyed by canonical cell key (`"{wx}_{wy}"`). */
  cellsByKey: Map<string, WalkIndexCell>;
  /** Abort controller for the active index request, if any. */
  controller: AbortController | null;
}

/** In-flight `wwlk` decode request for one cell. */
interface InFlightCell {
  /** Map id of the cell. */
  readonly mapId: number;
  /** World column. */
  readonly wx: number;
  /** World row. */
  readonly wy: number;
  /** Expected SHA-256 of the requested file. */
  readonly sha256: string;
  /** Abort controller cancelled if the cell leaves the desired set. */
  readonly controller: AbortController;
}

/** Cell whose class raster and/or surface bytes are currently queued in `ctx.uploads`. */
interface UploadingCell {
  /** Canonical cell key. */
  readonly key: string;
  /** Upload job identifier shared by all jobs for this cell. */
  readonly uploadId: string;
  /** Reserved class array slot. */
  readonly slot: number;
  /** Reserved surface arena range, or `null` for an empty surface. */
  readonly arenaRange: ArenaRange | null;
  /** Remaining upload jobs before promotion to `ready`. */
  remainingJobs: number;
  /** Guard against running cancellation cleanup twice. */
  cancelled: boolean;
}

/** Resident cell ready to render and query via `classAt`. */
interface ResidentCell {
  /** Canonical cell key. */
  readonly key: string;
  /** Map id. */
  readonly mapId: number;
  /** World column. */
  readonly wx: number;
  /** World row. */
  readonly wy: number;
  /** SHA-256 of the resident payload. */
  readonly sha256: string;
  /** Class texture array layer index. */
  readonly slot: number;
  /** 512 x 512 raster classes kept on CPU for `classAt`. */
  readonly raster: Uint8Array | null;
  /** Decoded `WWLK` surface triangles kept on CPU only when `debugClassTarget` is enabled, for 3D `classAt`. */
  readonly surface: WwlkCellPayload["surface"] | null;
  /** Surface `B` minimum for culling refinement. */
  readonly bMin: number;
  /** Surface `B` maximum for culling refinement. */
  readonly bMax: number;
  /** Triangles whose placement was not found. */
  readonly withoutPlacement: number;
  /** Surface arena range, or `null` when the cell has no surface triangles. */
  readonly arenaRange: ArenaRange | null;
  /** Surface draw metadata, or `null` when empty. */
  readonly surfaceDraw: SurfaceDrawEntry | null;
  /** Resolved off-mesh links belonging to this cell. */
  readonly links: readonly ResolvedWalkLink[];
}

/**
 * Checks whether a decode payload is the `{ error: "hash_mismatch" }` sentinel.
 *
 * @param payload - Raw worker payload.
 * @returns `true` when the payload signals a SHA-256 mismatch.
 */
function isHashMismatch(payload: unknown): payload is { readonly error: "hash_mismatch" } {
  return (
    typeof payload === "object" &&
    payload !== null &&
    (payload as { readonly error?: unknown }).error === "hash_mismatch"
  );
}

/**
 * Checks whether a decode payload has the shape of a {@link WwlkCellPayload}.
 *
 * @param payload - Raw worker payload.
 * @returns `true` when the payload is a valid cell payload object.
 */
function isCellPayload(payload: unknown): payload is WwlkCellPayload {
  if (typeof payload !== "object" || payload === null) {
    return false;
  }
  const candidate = payload as Record<string, unknown>;
  return (
    typeof candidate["mapId"] === "number" &&
    typeof candidate["wx"] === "number" &&
    typeof candidate["wy"] === "number" &&
    typeof candidate["surface"] === "object" &&
    candidate["surface"] !== null
  );
}

/**
 * Normalizes the tiles base URL by removing trailing slashes.
 *
 * @param baseUrl - Configured tiles base URL.
 * @returns Normalized base URL.
 * @throws {RangeError} When `baseUrl` is empty or whitespace.
 */
function normalizeBaseUrl(baseUrl: string): string {
  const trimmed = baseUrl.trim();
  if (trimmed.length === 0) {
    throw new RangeError("tilesBaseUrl must be a non-empty string");
  }
  return trimmed.replace(/\/+$/, "");
}

/**
 * Creates the walkability overlay layer.
 *
 * @param options - Terrain surface source, tiles base URL, and optional height/debug/drape settings.
 * @returns A {@link WalkabilityLayer} instance.
 * @throws {RangeError} When `tilesBaseUrl` is empty or `heightRangeYards` is invalid.
 */
export function createWalkabilityLayer(options: WalkabilityLayerOptions): WalkabilityLayer {
  return new WalkabilityLayerImpl(options);
}

/**
 * Implementation of {@link WalkabilityLayer}.
 */
class WalkabilityLayerImpl implements WalkabilityLayer {
  /** Unique layer id. */
  readonly id: string;
  /** Legend entries in section 6.2 display order. */
  readonly legend: readonly WalkabilityLegendEntry[] = walkabilityLegend();

  /** Normalized tiles base URL without trailing slash. */
  private readonly baseUrl: string;
  /** Terrain surface source. */
  private readonly terrain: TerrainSurfaceSource;
  /** Raw height range in yards. */
  private readonly heightRangeYards: TerrainHeightBounds;
  /** Drape depth mode. */
  private readonly drapeDepthMode: DrapeDepthMode;
  /** Whether the optional debug class target is enabled. */
  private readonly debugClassTarget: boolean;
  /** Optional opaque occluder depth source seeded into the debug depth buffer. */
  private readonly debugDepthSource: OpaqueDepthSource | undefined;

  /** Active render context, set in `init`. */
  private ctx: LayerContext | undefined;
  /** Active GPU adapter, set in `init`. */
  private gpu: WalkabilityGpu | undefined;
  /** Pure slot residency manager, set in `init`. */
  private residency: WalkabilityResidency | undefined;
  /** Pure 56 MiB surface arena allocator, set in `init`. */
  private arena: ArenaAllocator | undefined;

  /** Placed map frames supplied via `setMapFrames`. */
  private frames: MapFrameTable | undefined;
  /** Cached map footprints discovered from `frames`. */
  private footprints: readonly MapFootprintRect[] = [];
  /** Index state per placed map id. */
  private readonly mapStates = new Map<number, MapIndexState>();
  /** In-flight cell decode requests keyed by cell key. */
  private readonly inFlightCells = new Map<string, InFlightCell>();
  /** Cells currently queued in `ctx.uploads`, keyed by cell key. */
  private readonly uploadingCells = new Map<string, UploadingCell>();
  /** Resident cells keyed by cell key. */
  private readonly residentCells = new Map<string, ResidentCell>();
  /** Cached resident vertical bounds for culling refinement. */
  private readonly residentBounds = new Map<string, ResidentCellHeightBounds>();
  /** Cells that failed/pending/unreadable and draw as `noData`. */
  private readonly noDataCells = new Set<string>();
  /** Cells that already triggered a single hash-mismatch index re-read. */
  private readonly hashMismatchRetried = new Set<string>();
  /** Cells permanently marked unreadable (logged once). */
  private readonly unreadableCells = new Set<string>();
  /** Current frame's desired cell keys. */
  private desiredKeySet = new Set<string>();

  /** Dirty row bounds for incremental lookup texture writes. */
  private dirtyLookupMinRow = Number.POSITIVE_INFINITY;
  private dirtyLookupMaxRow = -1;

  /** Preallocated scratch buffer for per-slot RTC cell origins. */
  private cellOriginsScratch = new Float32Array(0);
  /** Preallocated scratch buffer for RTC link instances. */
  private readonly linksScratch = new Float32Array(MAX_WALK_LINKS * WALK_LINK_INSTANCE_FLOATS);
  /** Last RTC origin used to pack cell origins and links. */
  private lastOriginX = Number.NaN;
  private lastOriginY = Number.NaN;
  /** Whether resident cell origins changed since last write. */
  private originsDirty = false;
  /** Whether resident links changed since last write. */
  private linksDirty = false;
  /** Current number of links uploaded into the link instance buffer. */
  private uploadedLinkCount = 0;
  /** Reusable list of surface draws passed to `gpu.encode`. */
  private readonly surfaceDrawList: SurfaceDrawEntry[] = [];
  /** Cumulative count of arena-full waits. */
  private arenaWaits = 0;
  /** Whether the last planned frame was flat 2D. */
  private lastIs2d = true;
  /** Vertical exaggeration * tilt scale factor of the last planned frame. */
  private lastScale = 0;
  /** Whether the layer has been disposed. */
  private disposed = false;

  /**
   * Creates the layer instance.
   *
   * @param options - Layer options.
   * @throws {RangeError} When `tilesBaseUrl` or `heightRangeYards` is invalid.
   */
  constructor(options: WalkabilityLayerOptions) {
    this.id = options.id ?? DEFAULT_LAYER_ID;
    this.terrain = options.terrain;
    this.baseUrl = normalizeBaseUrl(options.tilesBaseUrl);
    const range = options.heightRangeYards ?? DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS;
    if (!Number.isFinite(range.min) || !Number.isFinite(range.max) || range.min > range.max) {
      throw new RangeError(`invalid heightRangeYards [${String(range.min)}, ${String(range.max)}]`);
    }
    this.heightRangeYards = range;
    this.drapeDepthMode = options.drapeDepthMode ?? DRAPE_DEPTH_MODE;
    this.debugClassTarget = options.debugClassTarget ?? false;
    this.debugDepthSource = options.debugDepthSource;
  }

  /**
   * Sets the placed map frames used to discover visible maps and decode `.wwlk` cells.
   *
   * @param frames - Validated map frame table.
   */
  setMapFrames(frames: MapFrameTable): void {
    this.frames = frames;
    this.footprints = discoverMapFootprints(frames);
    this.ctx?.requestFrame();
  }

  /**
   * Initializes GPU resources, pipelines, residency table, and arena allocator.
   *
   * @param ctx - Active render context.
   * @returns Resolves when GPU objects are built.
   */
  async init(ctx: LayerContext): Promise<void> {
    this.disposed = false;
    this.ctx = ctx;
    const maxLayers = ctx.capabilities.limits.maxTextureArrayLayers;
    const slotCount = computeWalkSlotCount(maxLayers);
    this.residency = new WalkabilityResidency(slotCount, () => ctx.clock.now() * 1000);
    this.arena = new ArenaAllocator(WALK_SURFACE_ARENA_BYTES);
    this.cellOriginsScratch = new Float32Array(slotCount * 4);
    this.gpu = new WalkabilityGpu(ctx, slotCount, this.drapeDepthMode, this.debugClassTarget);
    this.gpu.build();
    this.dirtyLookupMinRow = Number.POSITIVE_INFINITY;
    this.dirtyLookupMaxRow = -1;
    this.lastOriginX = Number.NaN;
    this.lastOriginY = Number.NaN;
    this.originsDirty = false;
    this.linksDirty = false;
    this.uploadedLinkCount = 0;
    this.arenaWaits = 0;
    await Promise.resolve();
  }

  /**
   * CPU-only per-frame planning: selects desired cells, touches resident and uploading slots, cancels off-screen
   * decodes and uploads, requests visible map indexes and cells, flushes dirty uniform/lookup ranges, and reports
   * activity and counters.
   *
   * @param frame - Frame info.
   * @returns `IDLE_LAYER_ACTIVITY` when settled, or `{ needsFrame: true, activeAnimation: false }` while pending.
   */
  update(frame: FrameInfo): LayerActivity {
    const ctx = this.ctx;
    const gpu = this.gpu;
    const residency = this.residency;
    if (this.disposed || ctx === undefined || gpu === undefined || residency === undefined) {
      return IDLE_LAYER_ACTIVITY;
    }

    gpu.touchOwned();
    if (this.debugClassTarget) {
      gpu.ensureDebugTarget(frame.viewportWidth, frame.viewportHeight);
    }

    residency.beginFrame();
    const cameraState = frame.camera.state;
    const plan = desiredCells({
      camera: cameraState,
      viewport: { widthPx: frame.viewportWidth, heightPx: frame.viewportHeight },
      slotCount: residency.slotCount,
      heightRangeYards: this.heightRangeYards,
      mapFootprints: this.frames !== undefined ? this.footprints : undefined,
      residentBounds: this.residentBounds,
    });

    const nextDesired = new Set<string>();
    for (const cell of plan.cells) {
      nextDesired.add(cell.key);
    }
    this.desiredKeySet = nextDesired;
    residency.touchVisible(nextDesired);

    // Abort in-flight decodes and cancel queued uploads for cells that left the desired set.
    for (const [key, inflight] of this.inFlightCells) {
      if (!nextDesired.has(key)) {
        inflight.controller.abort();
        this.inFlightCells.delete(key);
      }
    }
    for (const [key, uploading] of this.uploadingCells) {
      if (!nextDesired.has(key)) {
        ctx.uploads.cancel((job) => job.class === "walkability" && job.id === uploading.uploadId);
      }
    }

    // Request visible map indexes and missing desired cells.
    let hasPendingWork = false;
    const frames = this.frames;
    if (frames !== undefined) {
      const visibleMaps = new Set<number>();
      for (const cell of plan.cells) {
        const mapFrame = frames.mapAt((cell.wx + 0.5) * TILE_YD, (cell.wy + 0.5) * TILE_YD);
        if (mapFrame === null) {
          continue;
        }
        visibleMaps.add(mapFrame.mapId);
      }
      for (const mapId of visibleMaps) {
        const state = this.mapStates.get(mapId);
        if (state === undefined) {
          this.requestMapIndex(mapId);
          hasPendingWork = true;
        } else if (state.status === "loading") {
          hasPendingWork = true;
        }
      }

      for (const cell of plan.cells) {
        const mapFrame = frames.mapAt((cell.wx + 0.5) * TILE_YD, (cell.wy + 0.5) * TILE_YD);
        if (mapFrame === null) {
          continue;
        }
        const mapState = this.mapStates.get(mapFrame.mapId);
        if (mapState === undefined || mapState.status === "loading") {
          hasPendingWork = true;
          continue;
        }
        if (mapState.status === "none") {
          continue;
        }
        const indexCell = mapState.cellsByKey.get(cell.key);
        if (indexCell === undefined) {
          continue;
        }
        if (indexCell.status === "failed" || indexCell.status === "pending" || this.unreadableCells.has(cell.key)) {
          this.markNoData(cell.key, cell.wx, cell.wy);
          continue;
        }
        const resident = this.residentCells.get(cell.key);
        if (resident !== undefined && resident.sha256 === indexCell.sha256) {
          continue;
        }
        if (this.uploadingCells.has(cell.key) || this.inFlightCells.has(cell.key)) {
          hasPendingWork = true;
          continue;
        }
        this.requestCellDecode(mapFrame, indexCell, cell.distanceYards);
        hasPendingWork = true;
      }
    }

    if (this.inFlightCells.size > 0 || this.uploadingCells.size > 0) {
      hasPendingWork = true;
    }

    // Flush dirty lookup texture rows.
    if (this.dirtyLookupMinRow <= this.dirtyLookupMaxRow) {
      gpu.flushLookupRows(this.dirtyLookupMinRow, this.dirtyLookupMaxRow);
      this.dirtyLookupMinRow = Number.POSITIVE_INFINITY;
      this.dirtyLookupMaxRow = -1;
    }

    // Write frame uniform only when changed (camera, viewport, RTC origin, or pitch).
    const originX = this.terrain.frameBuffer !== null ? this.terrain.originX : cameraState.centerX;
    const originY = this.terrain.frameBuffer !== null ? this.terrain.originY : cameraState.centerY;
    const vp = frame.camera.relativeMatrix(originX, originY);
    const geometry = computeCameraGeometry(cameraState, {
      widthPx: frame.viewportWidth,
      heightPx: frame.viewportHeight,
    });
    const tilt = tiltFactorFromPitch(cameraState.pitchDeg);
    const is2d = cameraState.pitchDeg <= FLAT_PITCH_EPSILON_DEG;
    this.lastIs2d = is2d;
    this.lastScale = is2d ? 0 : TERRAIN_EXAGGERATION * tilt;

    gpu.writeFrameUniformIfDirty(
      vp,
      TERRAIN_EXAGGERATION,
      tilt,
      SKIRT_DEPTH_YARDS,
      originX / TILE_YD,
      originY / TILE_YD,
      frame.viewportWidth,
      frame.viewportHeight,
      geometry.eye.x - originX,
      geometry.eye.y - originY,
      geometry.eye.z,
      is2d ? 1 : 0,
    );

    // Refresh RTC cell origins and links only when resident set or RTC origin changed.
    const originChanged = originX !== this.lastOriginX || originY !== this.lastOriginY;
    if (originChanged) {
      this.lastOriginX = originX;
      this.lastOriginY = originY;
    }
    if ((this.originsDirty || originChanged) && this.residentCells.size > 0) {
      this.flushCellOrigins(originX, originY);
      this.originsDirty = false;
    }
    if ((this.linksDirty || originChanged) && this.residentCells.size > 0) {
      this.flushLinks(originX, originY);
      this.linksDirty = false;
    } else if (this.linksDirty && this.residentCells.size === 0) {
      this.uploadedLinkCount = 0;
      this.linksDirty = false;
    }

    // Update all 6 stats counters.
    let withoutPlacementTotal = 0;
    for (const cell of this.residentCells.values()) {
      withoutPlacementTotal += cell.withoutPlacement;
    }
    ctx.stats.setCounter("walkability.resident", this.residentCells.size);
    ctx.stats.setCounter("walkability.partial", plan.partial ? 1 : 0);
    ctx.stats.setCounter("walkability.thrash", residency.thrash.thrash);
    ctx.stats.setCounter("walkability.evictedWhileDesired", residency.thrash.evictedWhileDesired);
    ctx.stats.setCounter("walkability.arenaWaits", this.arenaWaits);
    ctx.stats.setCounter("walkability.surfaceWithoutPlacement", withoutPlacementTotal);

    if (hasPendingWork) {
      return { needsFrame: true, activeAnimation: false };
    }
    return IDLE_LAYER_ACTIVITY;
  }

  /**
   * Records drape, surface triangle, and link draws into the `"transparent"` render pass.
   *
   * @param pass - Active phase context.
   */
  encode(pass: LayerPassContext): void {
    if (this.disposed || this.gpu === undefined || pass.phase !== "transparent") {
      return;
    }
    this.collectSurfaceDraws();
    this.gpu.encode(pass, this.terrain, this.surfaceDrawList, this.uploadedLinkCount, this.lastIs2d);
  }

  /**
   * Populates {@link surfaceDrawList} with resident, desired cells that hold surface geometry.
   */
  private collectSurfaceDraws(): void {
    this.surfaceDrawList.length = 0;
    for (const cell of this.residentCells.values()) {
      if (cell.surfaceDraw !== null && this.desiredKeySet.has(cell.key)) {
        this.surfaceDrawList.push(cell.surfaceDraw);
      }
    }
  }

  /**
   * Returns the overlay class at an engine-plane point from resident data, `"noData"` for a
   * `failed`/`pending`/unreadable cell of a placed map, or `null` for a non-resident cell or 204 map.
   *
   * When `z` (displayed yards) is provided, resolves against resident 3D `WWLK` surface triangles (kept when
   * `debugClassTarget` is enabled) and returns `null` when no surface triangle matches at that height.
   *
   * @param x - Engine-plane X in yards.
   * @param y - Engine-plane Y in yards.
   * @param z - Optional displayed height in yards for 3D structure lookup.
   * @returns Overlay class string, `"noData"`, or `null`.
   */
  classAt(x: number, y: number, z?: number): string | null {
    if (!Number.isFinite(x) || !Number.isFinite(y)) {
      return null;
    }
    if (x < 0 || y < 0 || x >= WORLD_EXTENT_YARDS || y >= WORLD_EXTENT_YARDS) {
      return null;
    }
    const wx = Math.floor(x / TILE_YD);
    const wy = Math.floor(y / TILE_YD);
    const key = walkCellKey(wx, wy);

    const resident = this.residentCells.get(key);
    if (resident !== undefined) {
      const localYardsX = x - wx * TILE_YD;
      const localYardsY = y - wy * TILE_YD;
      if (z !== undefined && Number.isFinite(z)) {
        if (resident.surface === null) {
          return null;
        }
        return surfaceClassAt(resident.surface, localYardsX, localYardsY, z, this.lastScale, this.lastIs2d);
      }
      if (resident.raster === null) {
        return null;
      }
      const localX = localYardsX / TILE_YD;
      const localY = localYardsY / TILE_YD;
      const tx = Math.min(WALK_CLASS_TILE_TEXELS - 1, Math.max(0, Math.floor(localX * WALK_CLASS_TILE_TEXELS)));
      const ty = Math.min(WALK_CLASS_TILE_TEXELS - 1, Math.max(0, Math.floor(localY * WALK_CLASS_TILE_TEXELS)));
      const rasterClass = resident.raster[ty * WALK_CLASS_TILE_TEXELS + tx] ?? 0;
      return overlayClassOf(rasterClass);
    }

    if (z !== undefined && Number.isFinite(z)) {
      return null;
    }

    if (this.noDataCells.has(key) || this.unreadableCells.has(key)) {
      return "noData";
    }
    if (this.frames !== undefined) {
      const mapFrame = this.frames.mapAt(x, y);
      if (mapFrame !== null) {
        const mapState = this.mapStates.get(mapFrame.mapId);
        if (mapState?.status === "loaded") {
          const indexCell = mapState.cellsByKey.get(key);
          if (indexCell !== undefined && (indexCell.status === "failed" || indexCell.status === "pending")) {
            return "noData";
          }
        }
      }
    }
    return null;
  }

  /**
   * Reads back the class code at device pixel `(pxX, pxY)` from the optional `r8uint` debug class target.
   *
   * @param pxX - Device-pixel X coordinate.
   * @param pxY - Device-pixel Y coordinate.
   * @returns The class code (`0..255`), or `null` when disabled or out of bounds.
   */
  debugClassAt(pxX: number, pxY: number): Promise<number | null> {
    if (this.disposed || this.gpu === undefined) {
      return Promise.resolve(null);
    }
    this.collectSurfaceDraws();
    return this.gpu.readDebugClassAt(
      pxX,
      pxY,
      this.terrain,
      this.surfaceDrawList,
      this.lastIs2d,
      this.debugDepthSource,
    );
  }

  /**
   * Aborts all in-flight decodes, cancels all queued `"walkability"` uploads, and releases GPU resources.
   */
  dispose(): void {
    this.disposed = true;
    for (const state of this.mapStates.values()) {
      state.controller?.abort();
    }
    this.mapStates.clear();
    for (const inflight of this.inFlightCells.values()) {
      inflight.controller.abort();
    }
    this.inFlightCells.clear();
    this.ctx?.uploads.cancel((job) => job.class === "walkability");
    this.uploadingCells.clear();
    this.residentCells.clear();
    this.residentBounds.clear();
    this.noDataCells.clear();
    this.hashMismatchRetried.clear();
    this.unreadableCells.clear();
    this.residency?.clear();
    this.gpu?.dispose();
    this.gpu = undefined;
    this.ctx = undefined;
    this.residency = undefined;
    this.arena = undefined;
  }

  /**
   * Requests `{tilesBaseUrl}/walk/v1/{mapId}/index.json` at `PRIORITY_BAND_CRITICAL`.
   *
   * @param mapId - Map identifier.
   */
  private requestMapIndex(mapId: number): void {
    const ctx = this.ctx;
    if (ctx === undefined || this.disposed) {
      return;
    }
    const existing = this.mapStates.get(mapId);
    existing?.controller?.abort();
    const controller = new AbortController();
    const state: MapIndexState = {
      status: "loading",
      navGeneration: existing?.navGeneration ?? null,
      cellsByKey: existing?.cellsByKey ?? new Map<string, WalkIndexCell>(),
      controller,
    };
    this.mapStates.set(mapId, state);

    const url = `${this.baseUrl}/walk/v1/${String(mapId)}/index.json`;
    ctx.scheduler.request({
      job: { kind: "walk-index", url, mapId },
      priority: schedulerPriority(PRIORITY_BAND_CRITICAL, mapId),
      signal: controller.signal,
      onResult: (outcome: DecodeOutcome) => {
        this.onMapIndexResult(mapId, controller, outcome);
      },
    });
  }

  /**
   * Applies the result of a `walk-index` decode job.
   *
   * @param mapId - Map identifier.
   * @param controller - Request controller to guard against stale deliveries.
   * @param outcome - Decode outcome.
   */
  private onMapIndexResult(mapId: number, controller: AbortController, outcome: DecodeOutcome): void {
    if (this.disposed || this.ctx === undefined) {
      return;
    }
    const state = this.mapStates.get(mapId);
    if (state === undefined || state.controller !== controller) {
      return;
    }
    state.controller = null;

    if (!outcome.ok || outcome.payload === null) {
      state.status = "none";
      state.cellsByKey.clear();
      this.ctx.requestFrame();
      return;
    }

    const index = outcome.payload as WalkIndex;
    const prevGeneration = state.navGeneration;
    const nextCells = new Map<string, WalkIndexCell>();
    for (const cell of index.cells) {
      nextCells.set(walkCellKey(cell.wx, cell.wy), cell);
    }
    state.status = "loaded";
    state.navGeneration = index.navGeneration;
    state.cellsByKey = nextCells;

    this.ctx.logger.info("walkability.index.loaded", {
      map_id: mapId,
      cells: index.cells.length,
    });

    if (prevGeneration !== null && prevGeneration !== index.navGeneration) {
      // Replace changed cells while keeping resident cells whose sha256 did not change.
      for (const [key, resident] of [...this.residentCells]) {
        if (resident.mapId !== mapId) {
          continue;
        }
        const nextEntry = nextCells.get(key);
        const isUnchanged =
          nextEntry !== undefined &&
          (nextEntry.status === "baked" || nextEntry.status === "empty") &&
          nextEntry.sha256 === resident.sha256;
        if (!isUnchanged) {
          this.evictResidentCell(key);
        }
      }
    }

    // Mark failed/pending cells in this map as noData immediately.
    for (const [key, cell] of nextCells) {
      if (cell.status === "failed" || cell.status === "pending") {
        this.markNoData(key, cell.wx, cell.wy);
      }
    }
    this.ctx.requestFrame();
  }

  /**
   * Schedules a `wwlk` decode job for a desired cell in `PRIORITY_BAND_WALKABILITY`.
   *
   * @param mapFrame - Placed map frame.
   * @param indexCell - Cell entry from the map's index.
   * @param distanceYards - Distance from eye to cell AABB.
   */
  private requestCellDecode(mapFrame: MapFrame, indexCell: WalkIndexCell, distanceYards: number): void {
    const ctx = this.ctx;
    const residency = this.residency;
    if (ctx === undefined || residency === undefined || indexCell.file === null || indexCell.sha256 === null) {
      return;
    }
    const key = walkCellKey(indexCell.wx, indexCell.wy);
    if (residency.thrash.recordRequest(key)) {
      ctx.logger.warn("walkability.slot_thrash", { wx: indexCell.wx, wy: indexCell.wy });
    }
    const controller = new AbortController();
    const inflight: InFlightCell = {
      mapId: mapFrame.mapId,
      wx: indexCell.wx,
      wy: indexCell.wy,
      sha256: indexCell.sha256,
      controller,
    };
    this.inFlightCells.set(key, inflight);

    const url = `${this.baseUrl}/walk/v1/${String(mapFrame.mapId)}/${indexCell.file}`;
    ctx.scheduler.request({
      job: {
        kind: "wwlk",
        url,
        cell: { ...indexCell, mapId: mapFrame.mapId },
        frame: mapFrame,
        structuresOnly: false,
      },
      priority: schedulerPriority(PRIORITY_BAND_WALKABILITY, Math.round(distanceYards)),
      signal: controller.signal,
      onResult: (outcome: DecodeOutcome) => {
        this.onCellDecodeResult(key, inflight, outcome);
      },
    });
  }

  /**
   * Handles a completed `wwlk` decode job: hash-mismatch retry, arena allocation, slot reservation, and chunked
   * upload queueing.
   *
   * @param key - Canonical cell key.
   * @param inflight - In-flight record.
   * @param outcome - Worker decode outcome.
   */
  private onCellDecodeResult(key: string, inflight: InFlightCell, outcome: DecodeOutcome): void {
    const ctx = this.ctx;
    const gpu = this.gpu;
    const residency = this.residency;
    const arena = this.arena;
    if (this.disposed || ctx === undefined || gpu === undefined || residency === undefined || arena === undefined) {
      return;
    }
    if (this.inFlightCells.get(key) !== inflight) {
      return;
    }
    this.inFlightCells.delete(key);

    if (inflight.controller.signal.aborted || !this.desiredKeySet.has(key)) {
      return;
    }

    if (!outcome.ok || outcome.payload === null) {
      this.markUnreadable(inflight.mapId, key, inflight.wx, inflight.wy, outcome.ok ? "missing" : "decode_failed");
      return;
    }

    if (isHashMismatch(outcome.payload)) {
      if (!this.hashMismatchRetried.has(key)) {
        this.hashMismatchRetried.add(key);
        this.requestMapIndex(inflight.mapId);
        ctx.requestFrame();
        return;
      }
      this.markUnreadable(inflight.mapId, key, inflight.wx, inflight.wy, "hash_mismatch");
      return;
    }

    if (!isCellPayload(outcome.payload)) {
      this.markUnreadable(inflight.mapId, key, inflight.wx, inflight.wy, "invalid_payload");
      return;
    }

    const payload = outcome.payload;
    const packed = packSurfaceGeometry(payload.surface);
    let arenaRange: ArenaRange | null = null;
    if (packed !== null) {
      arenaRange = arena.alloc(packed.totalBytes);
      while (arenaRange === null) {
        const evicted = residency.evictOneNotDesired(this.desiredKeySet);
        if (evicted === null) {
          break;
        }
        this.cleanupEvictedResident(evicted.key);
        arenaRange = arena.alloc(packed.totalBytes);
      }
      if (arenaRange === null) {
        this.arenaWaits += 1;
        ctx.logger.warn("walkability.arena_full", {
          wx: payload.wx,
          wy: payload.wy,
          bytes: packed.totalBytes,
        });
        ctx.stats.setCounter("walkability.arenaWaits", this.arenaWaits);
        return;
      }
    }

    const reserved = residency.reserveSlot(key, this.desiredKeySet);
    if (reserved === null) {
      if (arenaRange !== null) {
        arena.free(arenaRange);
      }
      return;
    }
    for (const evictedKey of reserved.evicted) {
      this.cleanupEvictedResident(evictedKey);
    }

    const slot = reserved.slot;
    const uploadId = `walkability/${key}`;
    const raster = payload.raster ?? new Uint8Array(WALK_CLASS_SLOT_BYTES);
    const totalUploadBytes = WALK_CLASS_SLOT_BYTES + (packed?.vertexBytes ?? 0) + (packed?.indices.byteLength ?? 0);

    // Build list of surface write chunks (at most 1 MiB per job).
    const surfaceChunks: { readonly offset: number; readonly bytes: Uint8Array }[] = [];
    if (packed !== null && arenaRange !== null) {
      const vBytes = new Uint8Array(packed.vertices.buffer, packed.vertices.byteOffset, packed.vertices.byteLength);
      for (let pos = 0; pos < vBytes.byteLength; pos += SURFACE_UPLOAD_CHUNK_BYTES) {
        const end = Math.min(vBytes.byteLength, pos + SURFACE_UPLOAD_CHUNK_BYTES);
        surfaceChunks.push({ offset: arenaRange.offset + pos, bytes: vBytes.subarray(pos, end) });
      }
      const iBytes = new Uint8Array(packed.indices.buffer, packed.indices.byteOffset, packed.indices.byteLength);
      const idxBase = arenaRange.offset + packed.indexOffsetBytes;
      for (let pos = 0; pos < iBytes.byteLength; pos += SURFACE_UPLOAD_CHUNK_BYTES) {
        const end = Math.min(iBytes.byteLength, pos + SURFACE_UPLOAD_CHUNK_BYTES);
        surfaceChunks.push({ offset: idxBase + pos, bytes: iBytes.subarray(pos, end) });
      }
    }

    const uploading: UploadingCell = {
      key,
      uploadId,
      slot,
      arenaRange,
      remainingJobs: 1 + surfaceChunks.length,
      cancelled: false,
    };
    this.uploadingCells.set(key, uploading);

    const onCancel = (): void => {
      if (uploading.cancelled) {
        return;
      }
      uploading.cancelled = true;
      this.uploadingCells.delete(key);
      this.residency?.releaseSlot(key);
      if (uploading.arenaRange !== null) {
        this.arena?.free(uploading.arenaRange);
      }
    };

    const completeJob = (): void => {
      if (uploading.cancelled || this.disposed) {
        return;
      }
      uploading.remainingJobs -= 1;
      if (uploading.remainingJobs > 0) {
        return;
      }
      this.uploadingCells.delete(key);
      this.hashMismatchRetried.delete(key);
      this.noDataCells.delete(key);

      const surfaceDraw: SurfaceDrawEntry | null =
        packed !== null && arenaRange !== null
          ? {
              slotIndex: slot,
              vertexOffsetBytes: arenaRange.offset,
              vertexBytes: packed.vertexBytes,
              indexOffsetBytes: arenaRange.offset + packed.indexOffsetBytes,
              indexCount: packed.indexCount,
            }
          : null;

      const resident: ResidentCell = {
        key,
        mapId: inflight.mapId,
        wx: payload.wx,
        wy: payload.wy,
        sha256: inflight.sha256,
        slot,
        raster: payload.raster,
        surface: this.debugClassTarget ? payload.surface : null,
        bMin: payload.bMin,
        bMax: payload.bMax,
        withoutPlacement: payload.withoutPlacement,
        arenaRange,
        surfaceDraw,
        links: resolveCellLinks(payload),
      };
      const previous = this.residentCells.get(key);
      if (previous !== undefined && previous.arenaRange !== null) {
        this.arena?.free(previous.arenaRange);
      }
      this.residentCells.set(key, resident);
      this.residentBounds.set(key, { bMin: payload.bMin, bMax: payload.bMax });
      this.setLookup(payload.wx, payload.wy, slot);
      this.originsDirty = true;
      this.linksDirty = true;

      this.ctx?.logger.debug("walkability.cell.ready", {
        wx: payload.wx,
        wy: payload.wy,
        bytes: totalUploadBytes,
        duration_ms: outcome.durationMs,
      });
      this.ctx?.requestFrame();
    };

    // Enqueue 1 class raster upload job (256 KiB).
    ctx.uploads.enqueue({
      id: uploadId,
      class: "walkability",
      bytes: WALK_CLASS_SLOT_BYTES,
      run: () => {
        if (uploading.cancelled || this.disposed) {
          return false;
        }
        gpu.writeClassSlot(slot, raster);
        completeJob();
        return true;
      },
      onCancel,
    });

    // Enqueue surface upload jobs (<= 1 MiB each).
    for (const chunk of surfaceChunks) {
      ctx.uploads.enqueue({
        id: uploadId,
        class: "walkability",
        bytes: chunk.bytes.byteLength,
        run: () => {
          if (uploading.cancelled || this.disposed) {
            return false;
          }
          gpu.writeArenaSlice(chunk.offset, chunk.bytes);
          completeJob();
          return true;
        },
        onCancel,
      });
    }
  }

  /**
   * Marks a cell as permanently unreadable, logs `walkability.cell.unreadable` once, and sets its lookup entry to
   * `noData`.
   *
   * @param mapId - Map id.
   * @param key - Canonical cell key.
   * @param wx - World column.
   * @param wy - World row.
   * @param reason - Machine-readable reason.
   */
  private markUnreadable(mapId: number, key: string, wx: number, wy: number, reason: string): void {
    if (!this.unreadableCells.has(key)) {
      this.unreadableCells.add(key);
      this.ctx?.logger.warn("walkability.cell.unreadable", {
        map_id: mapId,
        wx,
        wy,
        reason,
      });
    }
    this.markNoData(key, wx, wy);
    this.ctx?.requestFrame();
  }

  /**
   * Marks a cell as `noData` and updates its lookup entry.
   *
   * @param key - Canonical cell key.
   * @param wx - World column.
   * @param wy - World row.
   */
  private markNoData(key: string, wx: number, wy: number): void {
    this.noDataCells.add(key);
    this.setLookup(wx, wy, WALK_LOOKUP_NO_DATA);
  }

  /**
   * Removes a resident cell's slot, arena range, and lookup entry (for map generation replacement).
   *
   * @param key - Canonical cell key.
   */
  private evictResidentCell(key: string): void {
    this.residency?.releaseSlot(key);
    this.cleanupEvictedResident(key);
  }

  /**
   * Frees CPU/arena/lookup state for a cell whose slot was already evicted from `WalkabilityResidency`.
   *
   * @param key - Canonical cell key.
   */
  private cleanupEvictedResident(key: string): void {
    const resident = this.residentCells.get(key);
    if (resident === undefined) {
      return;
    }
    this.residentCells.delete(key);
    this.residentBounds.delete(key);
    if (resident.arenaRange !== null) {
      this.arena?.free(resident.arenaRange);
    }
    this.setLookup(resident.wx, resident.wy, WALK_LOOKUP_NOT_RESIDENT);
    this.originsDirty = true;
    this.linksDirty = true;
  }

  /**
   * Updates one lookup table entry and widens the dirty row range if the value changed.
   *
   * @param wx - World column.
   * @param wy - World row.
   * @param value - Slot index or sentinel (`WALK_LOOKUP_NOT_RESIDENT` / `WALK_LOOKUP_NO_DATA`).
   */
  private setLookup(wx: number, wy: number, value: number): void {
    if (this.gpu === undefined) {
      return;
    }
    if (this.gpu.setLookupEntry(wx, wy, value)) {
      if (wy < this.dirtyLookupMinRow) {
        this.dirtyLookupMinRow = wy;
      }
      if (wy > this.dirtyLookupMaxRow) {
        this.dirtyLookupMaxRow = wy;
      }
    }
  }

  /**
   * Packs per-slot RTC cell origins into the scratch array and uploads via `queue.writeBuffer`.
   *
   * @param originX - Active RTC origin X in yards.
   * @param originY - Active RTC origin Y in yards.
   */
  private flushCellOrigins(originX: number, originY: number): void {
    if (this.gpu === undefined) {
      return;
    }
    let maxSlot = -1;
    for (const cell of this.residentCells.values()) {
      const base = cell.slot * 4;
      this.cellOriginsScratch[base] = cell.wx * TILE_YD - originX;
      this.cellOriginsScratch[base + 1] = cell.wy * TILE_YD - originY;
      this.cellOriginsScratch[base + 2] = 0;
      this.cellOriginsScratch[base + 3] = 0;
      if (cell.slot > maxSlot) {
        maxSlot = cell.slot;
      }
    }
    if (maxSlot >= 0) {
      this.gpu.writeCellOrigins(this.cellOriginsScratch, (maxSlot + 1) * 4);
    }
  }

  /**
   * Packs resident cells' off-mesh links into the scratch array in RTC coordinates and uploads via `queue.writeBuffer`.
   *
   * @param originX - Active RTC origin X in yards.
   * @param originY - Active RTC origin Y in yards.
   */
  private flushLinks(originX: number, originY: number): void {
    if (this.gpu === undefined) {
      return;
    }
    let count = 0;
    for (const cell of this.residentCells.values()) {
      for (const link of cell.links) {
        if (count >= MAX_WALK_LINKS) {
          break;
        }
        const base = count * WALK_LINK_INSTANCE_FLOATS;
        this.linksScratch[base] = link.ax - originX;
        this.linksScratch[base + 1] = link.ay - originY;
        this.linksScratch[base + 2] = link.az;
        this.linksScratch[base + 3] = link.horizLength;
        this.linksScratch[base + 4] = link.bx - originX;
        this.linksScratch[base + 5] = link.by - originY;
        this.linksScratch[base + 6] = link.bz;
        this.linksScratch[base + 7] = link.bidirectional;
        count += 1;
      }
      if (count >= MAX_WALK_LINKS) {
        break;
      }
    }
    this.uploadedLinkCount = count;
    if (count > 0) {
      this.gpu.writeLinks(this.linksScratch, count * WALK_LINK_INSTANCE_FLOATS);
    }
  }
}
