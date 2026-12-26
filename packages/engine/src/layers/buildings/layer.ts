/**
 * Buildings layer: loads `/tiles/3d/index.json`, streams `WMB2` v2/v3 building meshes and their KTX2/WebP textures,
 * plans LOD tiers (`silhouette`, `chunk`, `detail`) with frustum culling, skips foliage batches, falls back to
 * per-vertex diffuse colours while textures stream or when `textureFdid === 0`, and renders in the `"opaque"` phase
 * in both 2D and 2.5D.
 */

import { tiltFactorFromPitch } from "../../camera/projection.js";
import type { FrameInfo, Layer, LayerActivity, LayerContext, LayerPassContext } from "../../core/layer.js";
import type { OpaqueDepthSource } from "../../core/opaque-depth.js";
import {
  PRIORITY_BAND_BUILDINGS_MESH,
  PRIORITY_BAND_BUILDINGS_TEX,
  PRIORITY_BAND_CRITICAL,
  schedulerPriority,
  type ScheduleRequest,
} from "../../core/scheduler.js";
import type { DecodeJob, DecodeOutcome } from "../../core/workers.js";
import type { BuildingsIndex } from "../../formats/index-json.js";
import type { Wmb2Mesh } from "../../formats/wmb2.js";
import {
  BUILDING_DRAW_UNIFORM_STRIDE,
  BUILDING_FRAME_UNIFORM_BYTES,
  BUILDING_TEXTURE_SIZE,
  BUILDING_WHITE_STANDIN_BYTES,
  BuildingsGpu,
  MAX_BUILDING_BATCH_DRAWS,
  buildingTextureSlotBytes,
  type CommittedBuildingDraw,
  type UploadedBuildingMesh,
} from "./adapter.js";
import {
  BUILDING_TERRAIN_EXAGGERATION,
  BUILDINGS_MAX_RETRY_ATTEMPTS,
  BUILDINGS_SUN_AZIMUTH_DEG,
  BUILDINGS_SUN_ELEVATION_DEG,
  BuildingTextureResidency,
  DEFAULT_BUILDING_HEIGHT_RANGE_YARDS,
  buildingRetryDelaySeconds,
  buildingSunDirection,
  planBuildingMeshes,
  type BuildingHeightBounds,
  type BuildingTextureRecord,
  type PlannedBuildingMesh,
} from "./planner.js";

/** Default VRAM budget for building textures in mebibytes (`building-texture` class). */
const DEFAULT_TEXTURE_BUDGET_MB = 256;

/** Maximum new WMB2 mesh requests issued in a single frame. */
const MAX_NEW_MESH_REQUESTS_PER_FRAME = 8;

/** Maximum new building texture requests issued in a single frame. */
const MAX_NEW_TEX_REQUESTS_PER_FRAME = 16;

/** Floats per dynamic draw uniform slot (`256 / 4`). */
const DRAW_UNIFORM_STRIDE_FLOATS = BUILDING_DRAW_UNIFORM_STRIDE / 4;

/** Options of {@link createBuildingsLayer}. */
export interface BuildingsLayerOptions {
  /** Unique layer id. Defaults to `"buildings"`. */
  readonly id?: string;
  /** Asset version (`importedAtMs`) carried by asset URLs. */
  readonly assetVersion: number;
  /** Preferred building texture format. Defaults to `"ktx2"` with automatic WebP fallback when supported. */
  readonly textureFormat?: "ktx2" | "webp";
  /** VRAM budget for the building texture array in mebibytes. Defaults to 256. */
  readonly textureVramBudgetMb?: number;
  /** Raw height bounds in yards used for frustum culling before tilt/exaggeration scaling. */
  readonly heightRangeYards?: BuildingHeightBounds;
  /** Sun azimuth in degrees clockwise from north. Defaults to 315. */
  readonly sunAzimuthDeg?: number;
  /** Sun elevation in degrees above the horizon. Defaults to 45. */
  readonly sunElevationDeg?: number;
}

/** Public interface of the buildings layer. */
export interface BuildingsLayer extends Layer {
  /** Whether `/tiles/3d/index.json` has been loaded and validated. */
  readonly indexLoaded: boolean;
  /** Read-only depth-only draw hook for debug overlay occlusion readbacks. */
  readonly depthSource: OpaqueDepthSource;
}

/** In-flight WMB2 mesh decode. */
interface InFlightMesh {
  /** Planned mesh entry being fetched. */
  readonly entry: PlannedBuildingMesh;
  /** Abort controller cancelled if the mesh leaves the view. */
  readonly controller: AbortController;
}

/** In-flight texture decode. */
interface InFlightTexture {
  /** Texture residency record. */
  readonly record: BuildingTextureRecord;
  /** Abort controller cancelled on dispose. */
  readonly controller: AbortController;
}

/** Transcoded KTX2 level-0 payload subset inspected by the buildings layer. */
interface Ktx2Level0Image {
  readonly width: number;
  readonly height: number;
  readonly bytesPerRow: number;
  readonly blockRows: number;
  readonly bytes: Uint8Array;
}

/**
 * Creates a {@link BuildingsLayer}.
 *
 * @param options - Asset version, texture format, VRAM budget, and sun settings.
 * @returns The buildings layer instance.
 * @throws {RangeError} When `textureVramBudgetMb`, `heightRangeYards`, or sun angles are invalid.
 */
export function createBuildingsLayer(options: BuildingsLayerOptions): BuildingsLayer {
  return new BuildingsLayerImpl(options);
}

/**
 * Builds an unversioned asset URL for the scheduler (which appends `?v=` itself).
 *
 * @param ctx - Layer context.
 * @param path - Asset path relative to the asset base.
 * @param version - Asset version.
 * @returns URL without the `v` query suffix.
 */
function unversionedUrl(ctx: LayerContext, path: string, version: number): string {
  const full = ctx.assetUrl(path, version);
  const suffix = `?v=${encodeURIComponent(String(version))}`;
  return full.endsWith(suffix) ? full.slice(0, -suffix.length) : full;
}

/**
 * Type guard checking whether a decoded payload is a valid {@link BuildingsIndex}.
 *
 * @param payload - Decoded JSON payload.
 * @returns `true` when `payload` has `version === 2` or `version === 3` and a `tiles` array.
 */
function isBuildingsIndex(payload: unknown): payload is BuildingsIndex {
  if (typeof payload !== "object" || payload === null) {
    return false;
  }
  const candidate = payload as { readonly version?: unknown; readonly tiles?: unknown };
  return (candidate.version === 2 || candidate.version === 3) && Array.isArray(candidate.tiles);
}

/**
 * Type guard checking whether a decoded payload is a {@link Wmb2Mesh}.
 *
 * @param payload - Decoded WMB2 payload.
 * @returns `true` when `payload` carries the expected mesh arrays.
 */
function isWmb2Mesh(payload: unknown): payload is Wmb2Mesh {
  if (typeof payload !== "object" || payload === null) {
    return false;
  }
  const candidate = payload as {
    readonly vertexCount?: unknown;
    readonly batches?: unknown;
    readonly positions?: unknown;
    readonly uvs?: unknown;
    readonly normals?: unknown;
    readonly colors?: unknown;
  };
  return (
    typeof candidate.vertexCount === "number" &&
    Array.isArray(candidate.batches) &&
    candidate.positions instanceof Float32Array &&
    candidate.uvs instanceof Float32Array &&
    candidate.normals instanceof Float32Array &&
    candidate.colors instanceof Uint8Array
  );
}

/**
 * Extracts level-0 transcoded bytes from a KTX2 decode payload if dimensions fit the texture array.
 *
 * @param payload - Decoded KTX2 payload.
 * @returns Level-0 image descriptor, or `null` when incompatible.
 */
function extractKtx2Level0(payload: unknown): Ktx2Level0Image | null {
  if (typeof payload !== "object" || payload === null) {
    return null;
  }
  const candidate = payload as { readonly images?: unknown };
  if (!Array.isArray(candidate.images) || candidate.images.length === 0) {
    return null;
  }
  const img = candidate.images[0] as {
    readonly width?: unknown;
    readonly height?: unknown;
    readonly bytesPerRow?: unknown;
    readonly blockRows?: unknown;
    readonly bytes?: unknown;
  };
  if (
    typeof img.width !== "number" ||
    typeof img.height !== "number" ||
    img.width <= 0 ||
    img.height <= 0 ||
    img.width > BUILDING_TEXTURE_SIZE ||
    img.height > BUILDING_TEXTURE_SIZE ||
    typeof img.bytesPerRow !== "number" ||
    typeof img.blockRows !== "number" ||
    !(img.bytes instanceof Uint8Array)
  ) {
    return null;
  }
  return {
    width: img.width,
    height: img.height,
    bytesPerRow: img.bytesPerRow,
    blockRows: img.blockRows,
    bytes: img.bytes,
  };
}

/**
 * Computes the scheduler priority for a building mesh request from its squared horizontal distance.
 *
 * @param distanceSq - Squared horizontal distance in yards^2.
 * @returns Scheduler priority in `[4_000_000, 4_999_999]`.
 */
function meshPriority(distanceSq: number): number {
  const dist = Math.round(Math.sqrt(Math.max(0, distanceSq)));
  return schedulerPriority(PRIORITY_BAND_BUILDINGS_MESH, dist);
}

/**
 * Computes the scheduler priority for a building texture request from its owning tile's squared distance.
 *
 * @param distanceSq - Squared horizontal distance in yards^2.
 * @returns Scheduler priority in `[5_000_000, 5_999_999]`.
 */
function texturePriority(distanceSq: number): number {
  const dist = Math.round(Math.sqrt(Math.max(0, distanceSq)));
  return schedulerPriority(PRIORITY_BAND_BUILDINGS_TEX, dist);
}

/**
 * Closes a decoded `ImageBitmap` payload if present to prevent decoder leaks on early returns.
 *
 * @param payload - Decode outcome payload.
 */
function closeBitmapIfPresent(payload: unknown): void {
  if (typeof ImageBitmap !== "undefined" && payload instanceof ImageBitmap) {
    payload.close();
  }
}

/**
 * Implementation of {@link BuildingsLayer}.
 */
class BuildingsLayerImpl implements BuildingsLayer {
  /** Unique layer id. */
  readonly id: string;

  /** Layer options. */
  private readonly options: BuildingsLayerOptions;
  /** Precomputed unit sun vector matching terrain. */
  private readonly sun: readonly [number, number, number];
  /** Active render context, replaced on `init()`. */
  private ctx: LayerContext | undefined;
  /** GPU adapter, replaced on `init()`. */
  private gpu: BuildingsGpu | undefined;
  /** Active texture format of the building texture array. */
  private arrayFormat: GPUTextureFormat = "rgba8unorm";
  /** Texture-array slot residency and LRU. */
  private texResidency: BuildingTextureResidency | undefined;
  /** Validated `/tiles/3d/index.json` once loaded. */
  private index: BuildingsIndex | undefined;
  /** Abort controller for the index JSON fetch. */
  private indexController: AbortController | undefined;
  /** In-flight WMB2 mesh decodes keyed by residency key. */
  private readonly inFlightMeshes = new Map<string, InFlightMesh>();
  /** Keys of WMB2 tiles known to be empty or permanently missing. */
  private readonly emptyMeshes = new Set<string>();
  /** Failed WMB2 tiles with retry timestamps (engine seconds). */
  private readonly failedMeshes = new Map<string, number>();
  /** Failure attempt counts per WMB2 tile key across retry cooldowns. */
  private readonly failedMeshAttempts = new Map<string, number>();
  /** In-flight building texture decodes keyed by FileDataID. */
  private readonly inFlightTextures = new Map<number, InFlightTexture>();
  /** Decoded WebP `ImageBitmap`s waiting in `UploadQueue`, keyed by FileDataID. */
  private readonly pendingBitmaps = new Map<number, ImageBitmap>();
  /** Reusable scratch array for frame uniforms (`96 bytes = 24 floats`). */
  private readonly frameScratch = new Float32Array(BUILDING_FRAME_UNIFORM_BYTES / 4);
  /** Reusable scratch array for per-batch dynamic uniforms. */
  private readonly drawScratch = new Float32Array(MAX_BUILDING_BATCH_DRAWS * DRAW_UNIFORM_STRIDE_FLOATS);
  /** Uint32 view over {@link drawScratch} used to pack exact uint32 pick IDs into slot `w`. */
  private readonly drawScratchU32 = new Uint32Array(this.drawScratch.buffer);
  /** Reusable set of currently visible mesh keys. */
  private readonly visibleKeys = new Set<string>();
  /** Reusable set of unique texture FileDataIDs desired this frame (capped at `texResidency.slotCount`). */
  private readonly desiredTextures = new Set<number>();
  /** Reusable list of visible uploaded meshes collected during the first pass of `update()`. */
  private readonly visibleUploaded: {
    readonly entry: PlannedBuildingMesh;
    readonly uploaded: UploadedBuildingMesh;
  }[] = [];
  /** Committed batch draws for the current frame. */
  private readonly committedDraws: CommittedBuildingDraw[] = [];
  /** Latest engine time in seconds for failure cooldowns. */
  private lastTimeSeconds = 0;

  /**
   * Stores options and validates numeric parameters.
   *
   * @param options - Layer options.
   * @throws {RangeError} When a budget, height range, or sun angle is invalid.
   */
  constructor(options: BuildingsLayerOptions) {
    if (options.textureVramBudgetMb !== undefined && !(options.textureVramBudgetMb > 0)) {
      throw new RangeError("buildings texture VRAM budget must be positive");
    }
    if (options.heightRangeYards !== undefined && !(options.heightRangeYards.min <= options.heightRangeYards.max)) {
      throw new RangeError("buildings height range is inverted");
    }
    this.id = options.id ?? "buildings";
    this.options = options;
    this.sun = buildingSunDirection(
      options.sunAzimuthDeg ?? BUILDINGS_SUN_AZIMUTH_DEG,
      options.sunElevationDeg ?? BUILDINGS_SUN_ELEVATION_DEG,
    );
  }

  /** Read-only depth-only draw hook exposing this frame's committed opaque buildings to debug overlays. */
  readonly depthSource: OpaqueDepthSource = {
    encodeDebugDepth: (
      renderPass: GPURenderPassEncoder,
      colorFormat: GPUTextureFormat,
      depthFormat: GPUTextureFormat,
    ): void => {
      if (this.gpu === undefined || this.committedDraws.length === 0) {
        return;
      }
      this.gpu.encodeDebugDepth(renderPass, this.committedDraws, colorFormat, depthFormat);
    },
  };

  /**
   * Whether `/tiles/3d/index.json` has been loaded and validated.
   *
   * @returns `true` once the index is loaded.
   */
  get indexLoaded(): boolean {
    return this.index !== undefined;
  }

  /**
   * Allocates GPU resources (1x1 white stand-in written immediately, building texture array, uniform buffers,
   * opaque lit pipeline) and requests `/tiles/3d/index.json`.
   *
   * @param ctx - Render context of the current device.
   * @returns Resolves once GPU resources are created.
   * @throws {Error} When a VRAM budget cannot hold the layer's resources.
   */
  init(ctx: LayerContext): Promise<void> {
    this.releaseAll();
    // Building KTX2 textures are stored as VK_FORMAT_R8G8B8A8_UNORM + ZLIB (and WebP falls back to RGBA8),
    // so allocate the building texture array in rgba8unorm across all GPUs to avoid BC7/RGBA8 format mismatches.
    this.arrayFormat = "rgba8unorm";

    const slotBytes = buildingTextureSlotBytes(this.arrayFormat);
    const budgetBytes = (this.options.textureVramBudgetMb ?? DEFAULT_TEXTURE_BUDGET_MB) * 1024 * 1024;
    const slotBudgetBytes = Math.max(0, budgetBytes - BUILDING_WHITE_STANDIN_BYTES);
    const slotCount = Math.max(
      1,
      Math.min(ctx.capabilities.limits.maxTextureArrayLayers, 256, Math.floor(slotBudgetBytes / slotBytes)),
    );

    this.ctx = ctx;
    this.texResidency = new BuildingTextureResidency(slotCount, slotBytes);
    this.gpu = new BuildingsGpu(ctx, this.arrayFormat, slotCount, slotBytes);
    this.gpu.build();

    this.requestIndex(ctx);
    ctx.logger.info("buildings.init", {
      format: this.arrayFormat,
      textureSlots: slotCount,
      slotBytes,
    });
    return Promise.resolve();
  }

  /**
   * Plans visible building meshes for the current frame, queues missing WMB2 tiles and textures,
   * and writes frame and per-batch uniforms directly to `ctx.gpu.queue.writeBuffer`.
   *
   * @param frame - Current frame information.
   * @returns Activity flags: `needsFrame` only when requests were deferred by per-frame caps; `activeAnimation: false`.
   */
  update(frame: FrameInfo): LayerActivity {
    const ctx = this.ctx;
    const gpu = this.gpu;
    const texResidency = this.texResidency;
    if (ctx === undefined || gpu === undefined || texResidency === undefined) {
      return { needsFrame: false, activeAnimation: false };
    }

    this.lastTimeSeconds = frame.timeSeconds;
    gpu.touchOwned();
    texResidency.beginFrame();
    texResidency.expireFailures(frame.timeSeconds);
    for (const [key, retryAt] of this.failedMeshes) {
      if (frame.timeSeconds >= retryAt) {
        this.failedMeshes.delete(key);
      }
    }

    const index = this.index;
    if (index === undefined) {
      this.committedDraws.length = 0;
      return { needsFrame: false, activeAnimation: false };
    }

    const plan = planBuildingMeshes(
      index,
      frame.camera.state,
      { widthPx: frame.viewportWidth, heightPx: frame.viewportHeight },
      this.options.heightRangeYards ?? DEFAULT_BUILDING_HEIGHT_RANGE_YARDS,
    );

    this.visibleKeys.clear();
    for (const entry of plan.visible) {
      this.visibleKeys.add(entry.key);
    }

    for (const [key, flight] of this.inFlightMeshes) {
      if (!this.visibleKeys.has(key)) {
        flight.controller.abort();
        this.inFlightMeshes.delete(key);
      }
    }

    this.desiredTextures.clear();
    this.visibleUploaded.length = 0;

    if (plan.tier === "silhouette" || plan.visible.length === 0) {
      this.syncActiveTextures(ctx, texResidency);
      this.committedDraws.length = 0;
      return { needsFrame: false, activeAnimation: false };
    }

    let meshIssued = 0;
    let meshDeferred = false;
    let texIssued = 0;
    let texDeferred = false;

    let scannedBatches = 0;
    for (const entry of plan.visible) {
      const uploaded = gpu.touchMesh(entry.key);
      if (uploaded === undefined) {
        if (
          !this.inFlightMeshes.has(entry.key) &&
          !this.emptyMeshes.has(entry.key) &&
          !this.failedMeshes.has(entry.key)
        ) {
          if (meshIssued < MAX_NEW_MESH_REQUESTS_PER_FRAME) {
            this.requestMesh(ctx, entry);
            meshIssued += 1;
          } else {
            meshDeferred = true;
          }
        }
        continue;
      }

      this.visibleUploaded.push({ entry, uploaded });
      for (const batch of uploaded.batches) {
        if (scannedBatches >= MAX_BUILDING_BATCH_DRAWS) {
          break;
        }
        scannedBatches += 1;
        if (
          batch.textureFdid !== 0 &&
          this.desiredTextures.size < texResidency.slotCount &&
          texResidency.record(batch.textureFdid)?.state !== "missing"
        ) {
          this.desiredTextures.add(batch.textureFdid);
        }
      }
    }

    this.syncActiveTextures(ctx, texResidency);

    const originX = frame.camera.state.centerX;
    const originY = frame.camera.state.centerY;
    this.committedDraws.length = 0;

    for (const { entry, uploaded } of this.visibleUploaded) {
      const relX = uploaded.originX - originX;
      const relY = uploaded.originY - originY;
      for (const batch of uploaded.batches) {
        if (this.committedDraws.length >= MAX_BUILDING_BATCH_DRAWS) {
          break;
        }
        let texLayer = -1;
        if (batch.textureFdid !== 0 && this.desiredTextures.has(batch.textureFdid)) {
          texLayer = texResidency.touchVisible(batch.textureFdid);
          if (texLayer < 0 && texResidency.record(batch.textureFdid) === undefined && texResidency.canReserveSlot()) {
            if (texIssued < MAX_NEW_TEX_REQUESTS_PER_FRAME) {
              const preferWebp = !uploaded.usesKtx2Textures;
              this.requestTexture(ctx, texResidency, batch.textureFdid, entry.distanceSq, preferWebp);
              texIssued += 1;
            } else {
              texDeferred = true;
            }
          }
        }

        const slot = this.committedDraws.length;
        const base = slot * DRAW_UNIFORM_STRIDE_FLOATS;
        this.drawScratch[base] = relX;
        this.drawScratch[base + 1] = relY;
        this.drawScratch[base + 2] = texLayer;
        this.drawScratch[base + 3] = 0;
        this.committedDraws.push({ mesh: uploaded, batch, uniformSlot: slot });
      }
    }

    if (this.committedDraws.length > 0) {
      this.frameScratch.set(frame.camera.relativeMatrix(originX, originY), 0);
      this.frameScratch[16] = BUILDING_TERRAIN_EXAGGERATION;
      this.frameScratch[17] = tiltFactorFromPitch(frame.camera.state.pitchDeg);
      this.frameScratch[18] = 0;
      this.frameScratch[19] = 0;
      this.frameScratch[20] = this.sun[0];
      this.frameScratch[21] = this.sun[1];
      this.frameScratch[22] = this.sun[2];
      this.frameScratch[23] = 0;
      if (!gpu.writeFrameUniforms(this.frameScratch, this.drawScratch, this.committedDraws.length)) {
        this.committedDraws.length = 0;
      }
    }

    return { needsFrame: meshDeferred || texDeferred, activeAnimation: false };
  }

  /**
   * Encodes committed building batch draws during the `"opaque"` and `"picking"` phases in both 2D and 2.5D.
   *
   * @param pass - Active render pass context.
   */
  encode(pass: LayerPassContext): void {
    if (this.gpu === undefined || this.committedDraws.length === 0) {
      return;
    }
    if (pass.phase === "opaque") {
      this.gpu.encode(pass, this.committedDraws);
      return;
    }
    if (pass.phase === "picking" && pass.pick !== undefined) {
      for (const item of this.committedDraws) {
        const featureId = item.batch.textureFdid !== 0 ? item.batch.textureFdid : item.uniformSlot;
        const pickId = pass.pick.register(this.id, featureId);
        const base = item.uniformSlot * DRAW_UNIFORM_STRIDE_FLOATS;
        this.drawScratchU32[base + 3] = pickId >>> 0;
      }
      this.gpu.encodePick(pass, this.committedDraws, this.drawScratch);
    }
  }

  /**
   * Aborts all pending requests and releases GPU buffers, textures, and registry entries.
   */
  dispose(): void {
    this.releaseAll();
  }

  /**
   * Requests `/tiles/3d/index.json` through the scheduler.
   *
   * @param ctx - Active layer context.
   */
  private requestIndex(ctx: LayerContext): void {
    const controller = new AbortController();
    this.indexController = controller;
    const job: DecodeJob = {
      kind: "json",
      index: "buildings-index",
      url: unversionedUrl(ctx, "tiles/3d/index.json", this.options.assetVersion),
      version: this.options.assetVersion,
    };
    const req: ScheduleRequest = {
      job,
      priority: PRIORITY_BAND_CRITICAL,
      signal: controller.signal,
      onResult: (outcome: DecodeOutcome) => {
        this.onIndexDecoded(outcome);
      },
    };
    ctx.scheduler.request(req);
  }

  /**
   * Handles the `/tiles/3d/index.json` decode outcome.
   *
   * @param outcome - Scheduler decode outcome.
   */
  private onIndexDecoded(outcome: DecodeOutcome): void {
    const ctx = this.ctx;
    this.indexController = undefined;
    if (ctx === undefined) {
      return;
    }
    if (!outcome.ok) {
      ctx.logger.error("buildings.index-failed", outcome.error, {});
      return;
    }
    if (outcome.payload === null || outcome.payload === undefined) {
      ctx.logger.info("buildings.index-missing", {});
      return;
    }
    if (!isBuildingsIndex(outcome.payload)) {
      ctx.logger.error("buildings.index-invalid", new Error("buildings index payload has unexpected shape"), {});
      return;
    }
    this.index = outcome.payload;
    ctx.requestFrame();
  }

  /**
   * Queues a WMB2 mesh decode request for a visible tile or chunk.
   *
   * @param ctx - Active layer context.
   * @param entry - Planned mesh entry.
   */
  private requestMesh(ctx: LayerContext, entry: PlannedBuildingMesh): void {
    const controller = new AbortController();
    this.inFlightMeshes.set(entry.key, { entry, controller });
    const job: DecodeJob = {
      kind: "wmb2",
      url: unversionedUrl(ctx, `tiles/3d/${entry.file}`, this.options.assetVersion),
      version: this.options.assetVersion,
    };
    const req: ScheduleRequest = {
      job,
      priority: meshPriority(entry.distanceSq),
      signal: controller.signal,
      onResult: (outcome: DecodeOutcome) => {
        this.onMeshDecoded(entry, outcome);
      },
    };
    ctx.scheduler.request(req);
  }

  /**
   * Handles a completed WMB2 mesh decode and uploads its vertex/index buffers into `"near-mesh"`.
   *
   * @param entry - Planned mesh entry.
   * @param outcome - Decode outcome.
   */
  private onMeshDecoded(entry: PlannedBuildingMesh, outcome: DecodeOutcome): void {
    const ctx = this.ctx;
    const gpu = this.gpu;
    this.inFlightMeshes.delete(entry.key);
    if (ctx === undefined || gpu === undefined) {
      return;
    }
    if (!outcome.ok) {
      this.recordMeshFailure(entry.key);
      ctx.logger.error("buildings.mesh-failed", outcome.error, { tile: entry.key });
      return;
    }
    if (outcome.payload === null || outcome.payload === undefined) {
      this.failedMeshAttempts.delete(entry.key);
      this.emptyMeshes.add(entry.key);
      return;
    }
    if (!isWmb2Mesh(outcome.payload)) {
      this.recordMeshFailure(entry.key);
      ctx.logger.error("buildings.mesh-shape", new Error("WMB2 payload has unexpected shape"), { tile: entry.key });
      return;
    }
    const mesh = outcome.payload;
    if (mesh.vertexCount === 0 || mesh.batches.length === 0) {
      this.failedMeshAttempts.delete(entry.key);
      this.emptyMeshes.add(entry.key);
      return;
    }
    const uploaded = gpu.uploadMesh(entry.key, mesh, entry.originX, entry.originY, this.options.assetVersion);
    if (uploaded === null) {
      this.failedMeshAttempts.delete(entry.key);
      this.emptyMeshes.add(entry.key);
      return;
    }
    this.failedMeshAttempts.delete(entry.key);
    ctx.requestFrame();
  }

  /**
   * Records a failed WMB2 mesh fetch with exponential backoff, marking the tile permanently empty once
   * {@link BUILDINGS_MAX_RETRY_ATTEMPTS} failures have occurred in this session.
   *
   * @param key - Mesh residency key.
   */
  private recordMeshFailure(key: string): void {
    const attempts = (this.failedMeshAttempts.get(key) ?? 0) + 1;
    if (attempts >= BUILDINGS_MAX_RETRY_ATTEMPTS) {
      this.failedMeshAttempts.delete(key);
      this.failedMeshes.delete(key);
      this.emptyMeshes.add(key);
      return;
    }
    this.failedMeshAttempts.set(key, attempts);
    this.failedMeshes.set(key, this.lastTimeSeconds + buildingRetryDelaySeconds(attempts));
  }

  /**
   * Reconciles in-flight and queued-upload textures against {@link desiredTextures}: aborts and forgets
   * unwanted in-flight requests, protects desired uploading slots in the LRU, cancels unwanted upload jobs
   * (closing their pending bitmaps), and touches all resident desired textures.
   *
   * @param ctx - Active layer context.
   * @param texResidency - Texture slot residency table.
   */
  private syncActiveTextures(ctx: LayerContext, texResidency: BuildingTextureResidency): void {
    for (const [fdid, flight] of this.inFlightTextures) {
      if (!this.desiredTextures.has(fdid)) {
        flight.controller.abort();
        this.inFlightTextures.delete(fdid);
        texResidency.forget(fdid);
      }
    }

    for (const fdid of texResidency.uploadingFdids()) {
      if (this.desiredTextures.has(fdid)) {
        texResidency.touchVisible(fdid);
      } else {
        const uploadId = `buildings/tex/${String(fdid)}`;
        ctx.uploads.cancel((j) => j.class === "building-texture" && j.id === uploadId);
        this.closePendingBitmap(fdid);
        texResidency.cancelUploading(fdid);
      }
    }

    for (const fdid of this.desiredTextures) {
      texResidency.touchVisible(fdid);
    }
  }

  /**
   * Handles eviction of a building texture slot by cancelling any queued upload job and closing its bitmap.
   *
   * @param ctx - Active layer context.
   * @param evicted - Evicted texture residency record.
   */
  private onTextureEvicted(ctx: LayerContext, evicted: BuildingTextureRecord): void {
    const uploadId = `buildings/tex/${String(evicted.fdid)}`;
    ctx.uploads.cancel((j) => j.class === "building-texture" && j.id === uploadId);
    this.closePendingBitmap(evicted.fdid);
  }

  /**
   * Closes and removes any pending decoded WebP `ImageBitmap` queued for `fdid`.
   *
   * @param fdid - Texture FileDataID.
   */
  private closePendingBitmap(fdid: number): void {
    const pending = this.pendingBitmaps.get(fdid);
    if (pending !== undefined) {
      this.pendingBitmaps.delete(fdid);
      pending.close();
    }
  }

  /**
   * Queues a building texture decode (`ktx2` default, `webp` fallback).
   *
   * @param ctx - Active layer context.
   * @param residency - Texture slot residency table.
   * @param fdid - Texture FileDataID.
   * @param distanceSq - Owning tile's squared horizontal distance to the camera.
   * @param forceWebp - Force WebP request (used on fallback after KTX2 misses).
   */
  private requestTexture(
    ctx: LayerContext,
    residency: BuildingTextureResidency,
    fdid: number,
    distanceSq: number,
    forceWebp: boolean,
  ): void {
    const useWebp = forceWebp || this.options.textureFormat === "webp";
    const record = residency.markQueued(fdid, useWebp);
    const controller = new AbortController();
    this.inFlightTextures.set(fdid, { record, controller });
    const ext = useWebp ? "webp" : "ktx2";
    const url = unversionedUrl(ctx, `tiles/3d/tex/${String(fdid)}.${ext}`, this.options.assetVersion);
    const job: DecodeJob = useWebp
      ? {
          kind: "webp",
          url,
          version: this.options.assetVersion,
          resizeWidth: BUILDING_TEXTURE_SIZE,
          resizeHeight: BUILDING_TEXTURE_SIZE,
        }
      : { kind: "ktx2", url, version: this.options.assetVersion, levels: 1 };
    const req: ScheduleRequest = {
      job,
      priority: texturePriority(distanceSq),
      signal: controller.signal,
      onResult: (outcome: DecodeOutcome) => {
        this.onTextureDecoded(record, outcome, distanceSq, useWebp);
      },
    };
    ctx.scheduler.request(req);
  }

  /**
   * Handles a completed building texture decode, falling back to WebP when appropriate or enqueuing the GPU upload.
   *
   * @param record - Texture residency record.
   * @param outcome - Decode outcome.
   * @param distanceSq - Original squared horizontal distance for fallback requests.
   * @param wasWebp - Whether this decode used WebP.
   */
  private onTextureDecoded(
    record: BuildingTextureRecord,
    outcome: DecodeOutcome,
    distanceSq: number,
    wasWebp: boolean,
  ): void {
    const ctx = this.ctx;
    const gpu = this.gpu;
    const residency = this.texResidency;
    if (this.inFlightTextures.get(record.fdid)?.record === record) {
      this.inFlightTextures.delete(record.fdid);
    }
    if (ctx === undefined || gpu === undefined || residency === undefined) {
      if (wasWebp && outcome.ok) {
        closeBitmapIfPresent(outcome.payload);
      }
      return;
    }
    if (residency.record(record.fdid) !== record) {
      if (wasWebp && outcome.ok) {
        closeBitmapIfPresent(outcome.payload);
      }
      return;
    }

    const canFallbackToWebp = !wasWebp && !record.triedWebpFallback && this.arrayFormat === "rgba8unorm";
    if (!outcome.ok) {
      if (canFallbackToWebp) {
        residency.forget(record.fdid);
        this.requestTexture(ctx, residency, record.fdid, distanceSq, true);
        return;
      }
      residency.markFailed(record, this.lastTimeSeconds);
      ctx.logger.error("buildings.texture-failed", outcome.error, { fdid: record.fdid });
      return;
    }
    if (outcome.payload === null || outcome.payload === undefined) {
      if (canFallbackToWebp) {
        residency.forget(record.fdid);
        this.requestTexture(ctx, residency, record.fdid, distanceSq, true);
        return;
      }
      residency.markMissing(record);
      return;
    }

    const texture = gpu.textureArray();
    if (texture === undefined) {
      if (wasWebp) {
        closeBitmapIfPresent(outcome.payload);
      }
      residency.forget(record.fdid);
      return;
    }

    const handleEvict = (evicted: BuildingTextureRecord): void => {
      this.onTextureEvicted(ctx, evicted);
    };

    if (!wasWebp) {
      const level0 = extractKtx2Level0(outcome.payload);
      if (level0 === null) {
        residency.markFailed(record, this.lastTimeSeconds);
        return;
      }
      if (!residency.reserveSlot(record, handleEvict)) {
        residency.forget(record.fdid);
        return;
      }
      const slot = record.slot.index;
      ctx.uploads.enqueue({
        id: `buildings/tex/${String(record.fdid)}`,
        class: "building-texture",
        bytes: level0.bytes.byteLength,
        onCancel: () => {
          if (
            this.texResidency === residency &&
            residency.record(record.fdid) === record &&
            record.state === "uploading"
          ) {
            residency.cancelUploading(record.fdid);
          }
        },
        run: () => {
          const currentCtx = this.ctx;
          if (
            currentCtx === undefined ||
            this.gpu === undefined ||
            residency.record(record.fdid) !== record ||
            record.state !== "uploading"
          ) {
            return false;
          }
          if (
            this.gpu.writeTextureBytes(
              texture,
              slot,
              level0.bytes,
              level0.bytesPerRow,
              level0.blockRows,
              level0.width,
              level0.height,
            )
          ) {
            residency.markReady(record);
            currentCtx.requestFrame();
            return true;
          }
          return false;
        },
      });
      return;
    }

    if (typeof ImageBitmap === "undefined" || !(outcome.payload instanceof ImageBitmap)) {
      residency.markFailed(record, this.lastTimeSeconds);
      return;
    }
    const bitmap = outcome.payload;
    if (!residency.reserveSlot(record, handleEvict)) {
      bitmap.close();
      residency.forget(record.fdid);
      return;
    }
    const slot = record.slot.index;
    const approxBytes =
      Math.min(bitmap.width, BUILDING_TEXTURE_SIZE) * Math.min(bitmap.height, BUILDING_TEXTURE_SIZE) * 4;
    this.closePendingBitmap(record.fdid);
    this.pendingBitmaps.set(record.fdid, bitmap);
    ctx.uploads.enqueue({
      id: `buildings/tex/${String(record.fdid)}`,
      class: "building-texture",
      bytes: approxBytes,
      onCancel: () => {
        if (this.pendingBitmaps.get(record.fdid) === bitmap) {
          this.pendingBitmaps.delete(record.fdid);
          bitmap.close();
        }
        if (
          this.texResidency === residency &&
          residency.record(record.fdid) === record &&
          record.state === "uploading"
        ) {
          residency.cancelUploading(record.fdid);
        }
      },
      run: () => {
        try {
          const currentCtx = this.ctx;
          if (
            currentCtx === undefined ||
            this.gpu === undefined ||
            residency.record(record.fdid) !== record ||
            record.state !== "uploading"
          ) {
            return false;
          }
          if (this.gpu.writeTextureBitmap(texture, slot, bitmap)) {
            residency.markReady(record);
            currentCtx.requestFrame();
            return true;
          }
          return false;
        } finally {
          if (this.pendingBitmaps.get(record.fdid) === bitmap) {
            this.pendingBitmaps.delete(record.fdid);
          }
          bitmap.close();
        }
      },
    });
  }

  /**
   * Aborts all in-flight requests and releases all GPU and residency resources.
   */
  private releaseAll(): void {
    this.indexController?.abort();
    this.indexController = undefined;
    for (const flight of this.inFlightMeshes.values()) {
      flight.controller.abort();
    }
    this.inFlightMeshes.clear();
    for (const flight of this.inFlightTextures.values()) {
      flight.controller.abort();
    }
    this.inFlightTextures.clear();
    this.ctx?.uploads.cancel((j) => j.class === "building-texture");
    for (const bitmap of this.pendingBitmaps.values()) {
      bitmap.close();
    }
    this.pendingBitmaps.clear();
    this.emptyMeshes.clear();
    this.failedMeshes.clear();
    this.failedMeshAttempts.clear();
    this.desiredTextures.clear();
    this.visibleKeys.clear();
    this.visibleUploaded.length = 0;
    this.committedDraws.length = 0;
    this.gpu?.dispose();
    this.gpu = undefined;
    this.texResidency = undefined;
    this.index = undefined;
    this.ctx = undefined;
  }
}
