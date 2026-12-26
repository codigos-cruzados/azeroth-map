/**
 * Water layer: full-view RTC ground-plane procedural water rendered first in the opaque phase as a backdrop under
 * alpha-masked land imagery and terrain, driven by `/tiles/world/liquids.png`, `/tiles/world/coast.bin`, and an RGBA
 * world overview tile alpha fallback (`/tiles/world/0/0/0.webp`).
 */

import type { FrameInfo, Layer, LayerActivity, LayerContext, LayerPassContext } from "../../core/layer.js";
import { PRIORITY_BAND_BUILDINGS_TEX, schedulerPriority } from "../../core/scheduler.js";
import type { DecodeJob, DecodeOutcome } from "../../core/workers.js";
import { computeCoastFieldFromRgba, parseCoastField, type CoastField } from "../../formats/coast.js";
import { WaterGpu } from "./adapter.js";
import {
  MAELSTROM_CENTER_ADT,
  MAELSTROM_RADIUS_ADT,
  WATER_UNIFORM_FLOATS,
  evaluateWaterActivity,
  isMaelstromVisible,
  packWaterUniform,
} from "./planner.js";

/** Default asset path for the world liquids texture. */
const DEFAULT_LIQUIDS_PATH = "tiles/world/liquids.png";

/** Default asset path for the world coastal distance binary. */
const DEFAULT_COAST_PATH = "tiles/world/coast.bin";

/** Default asset path for the world overview tile whose alpha channel derives the fallback coast field. */
const DEFAULT_COAST_MASK_PATH = "tiles/world/0/0/0.webp";

/** Default asset path for the optional baked Maelstrom whirlpool texture. */
const DEFAULT_MAELSTROM_PATH = "tiles/world/maelstrom.png";

/** Loader function used to fetch `/tiles/world/coast.bin`. Returning `null` triggers the world overview alpha fallback. */
export type CoastLoader = (url: string, signal: AbortSignal) => Promise<ArrayBuffer | null>;

/** Options of {@link createWaterLayer}. */
export interface WaterLayerOptions {
  /** Layer id, unique in the engine. Defaults to `"water"`. */
  readonly id?: string;
  /** Asset version (`importedAtMs`) carried by `/tiles/world/liquids.png` and `/tiles/world/coast.bin`. */
  readonly assetVersion: number;
  /** Relative asset path for `liquids.png`. Defaults to `"tiles/world/liquids.png"`. */
  readonly liquidsPath?: string;
  /** Relative asset path for `coast.bin`. Defaults to `"tiles/world/coast.bin"`. */
  readonly coastPath?: string;
  /**
   * Relative asset path for the fallback RGBA world overview tile used to derive the coast distance field when
   * `coast.bin` is absent. Defaults to `"tiles/world/0/0/0.webp"`.
   */
  readonly coastMaskPath?: string;
  /**
   * Relative asset path for the optional packed Maelstrom whirlpool texture. Defaults to
   * `"tiles/world/maelstrom.png"`. When absent (`204`), the shader falls back to the procedural vortex.
   */
  readonly maelstromPath?: string;
  /**
   * Optional loader for `/tiles/world/coast.bin`. When omitted, `coast.bin` is fetched via `ctx.scheduler`
   * (`kind: "coast"`).
   */
  readonly coastLoader?: CoastLoader;
  /** Initial animated state. Defaults to `true`. */
  readonly animated?: boolean;
  /** Initial calm state (reduces surf, foam and glints). Defaults to `false`. */
  readonly calm?: boolean;
  /** World-cell `[x, y]` centre of The Maelstrom in ADT units. Defaults to {@link MAELSTROM_CENTER_ADT}. */
  readonly maelstromCenter?: readonly [number, number];
  /** Radius of The Maelstrom in ADT units. Defaults to {@link MAELSTROM_RADIUS_ADT}. */
  readonly maelstromRadius?: number;
}

/** Public interface of the water layer. */
export interface WaterLayer extends Layer {
  /**
   * Enables or disables water shader animation. When `false`, time freezes at `0` and the layer reports
   * `{ needsFrame: false, activeAnimation: false }` so idle rAF frames stay at `0`.
   *
   * @param animated - `true` to animate water on the engine clock; `false` to freeze.
   */
  setAnimated(animated: boolean): void;
}

/** Decoded RGBA8 image returned by a worker image job (`png-terrain` or `webp` with `output: "rgba8"`). */
interface RgbaPixels {
  /** Width in texels. */
  readonly width: number;
  /** Height in texels. */
  readonly height: number;
  /** Interleaved RGBA8 bytes (`width * height * 4`). */
  readonly data: Uint8Array;
}

/**
 * Creates the water layer.
 *
 * @param options - Asset version, optional coast loader, animation and Maelstrom settings.
 * @returns The {@link WaterLayer} instance.
 * @throws {RangeError} When `maelstromRadius` is negative or non-finite, or `maelstromCenter` has non-finite values.
 */
export function createWaterLayer(options: WaterLayerOptions): WaterLayer {
  return new WaterLayerImpl(options);
}

/**
 * Strips the `?v=<version>` suffix from `ctx.assetUrl` because the worker scheduler appends the version query itself.
 *
 * @param ctx - Render context that builds asset URLs.
 * @param path - Relative asset path.
 * @param version - Asset version.
 * @returns URL without the trailing `v` query parameter.
 */
function unversionedUrl(ctx: LayerContext, path: string, version: number): string {
  const full = ctx.assetUrl(path, version);
  const suffix = `?v=${encodeURIComponent(String(version))}`;
  return full.endsWith(suffix) ? full.slice(0, -suffix.length) : full;
}

/**
 * Validates that a worker decode payload is a non-empty RGBA8 image.
 *
 * @param payload - Payload returned by a worker RGBA8 image job.
 * @returns Validated {@link RgbaPixels}, or `null` when the shape does not match.
 */
function parseRgbaPayload(payload: unknown): RgbaPixels | null {
  if (typeof payload !== "object" || payload === null) {
    return null;
  }
  const candidate = payload as { readonly width?: unknown; readonly height?: unknown; readonly data?: unknown };
  if (
    typeof candidate.width !== "number" ||
    typeof candidate.height !== "number" ||
    !Number.isInteger(candidate.width) ||
    !Number.isInteger(candidate.height) ||
    candidate.width <= 0 ||
    candidate.height <= 0 ||
    !(candidate.data instanceof Uint8Array) ||
    candidate.data.byteLength !== candidate.width * candidate.height * 4
  ) {
    return null;
  }
  return { width: candidate.width, height: candidate.height, data: candidate.data };
}

/**
 * Implementation of {@link WaterLayer}, created by {@link createWaterLayer}.
 */
class WaterLayerImpl implements WaterLayer {
  /** Layer id. */
  readonly id: string;

  /** Layer configuration. */
  private readonly options: WaterLayerOptions;
  /** Maelstrom centre in ADT cells. */
  private readonly maelstromCenter: readonly [number, number];
  /** Maelstrom radius in ADT cells. */
  private readonly maelstromRadius: number;
  /** Whether animation is currently enabled. */
  private animated: boolean;
  /** Whether calm style is currently enabled. */
  private readonly calm: boolean;
  /** Active device context, cleared on `dispose()`. */
  private ctx: LayerContext | undefined;
  /** Active GPU adapter, cleared on `dispose()`. */
  private gpu: WaterGpu | undefined;
  /** Reusable scratch buffer for the uniform block (zero per-frame allocations). */
  private readonly uniformScratch = new Float32Array(WATER_UNIFORM_FLOATS);
  /** Reusable scratch buffer for double-precision matrix inversion. */
  private readonly invScratch = new Float64Array(16);
  /** Abort controller cancelling in-flight asset requests on `dispose()` or re-`init()`. */
  private abortController: AbortController | undefined;
  /** Whether the uniform buffer has been written at least once for the current device. */
  private committed = false;
  /** Width of the currently uploaded `liquids` texture in texels. */
  private liquidsTexSize = 1;
  /** Whether a real (or derived) coast field has been uploaded to the GPU. */
  private hasCoast = false;
  /** Whether the optional baked Maelstrom whirlpool texture has been uploaded to the GPU. */
  private hasMaelstromTex = false;
  /** Whether the Maelstrom overlay bounds intersected the frustum during the latest update. */
  private maelstromVisible = false;
  /** State of the coast fetch so `coast.bin` and the fallback world overview tile coordinate cleanly. */
  private coastState: "pending" | "fallback-requested" | "ready" | "missing" = "pending";

  /**
   * Stores options and validates Maelstrom geometry. GPU resources are created in `init()`.
   *
   * @param options - Layer options.
   * @throws {RangeError} When `maelstromCenter` or `maelstromRadius` is invalid.
   */
  constructor(options: WaterLayerOptions) {
    const center = options.maelstromCenter ?? MAELSTROM_CENTER_ADT;
    const radius = options.maelstromRadius ?? MAELSTROM_RADIUS_ADT;
    if (!Number.isFinite(center[0]) || !Number.isFinite(center[1])) {
      throw new RangeError("maelstromCenter coordinates must be finite");
    }
    if (!Number.isFinite(radius) || radius < 0) {
      throw new RangeError(`maelstromRadius must be non-negative and finite, got ${String(radius)}`);
    }
    this.id = options.id ?? "water";
    this.options = options;
    this.maelstromCenter = center;
    this.maelstromRadius = radius;
    this.animated = options.animated ?? true;
    this.calm = options.calm ?? false;
  }

  /**
   * Enables or disables water shader animation and requests a redraw when the state changes.
   *
   * @param animated - `true` to animate water; `false` to freeze at `time = 0`.
   */
  setAnimated(animated: boolean): void {
    if (this.animated === animated) {
      return;
    }
    this.animated = animated;
    this.ctx?.requestFrame();
  }

  /**
   * Creates the pipeline, uniform buffer, and 1x1 stand-in textures, then kicks off loading `/tiles/world/liquids.png`
   * (via `ctx.scheduler`) and `/tiles/world/coast.bin` (via `coastLoader` or `fetch`).
   *
   * @param ctx - Render context of the current device.
   * @returns Resolves once GPU objects are ready and asset loads are queued.
   * @throws {Error} When the VRAM budget cannot hold the stand-in resources or GPU creation fails.
   */
  init(ctx: LayerContext): Promise<void> {
    this.releaseAll();
    this.ctx = ctx;
    this.gpu = new WaterGpu(ctx);
    this.gpu.build();

    const controller = new AbortController();
    this.abortController = controller;
    this.requestLiquids(ctx, controller.signal);
    this.requestCoast(ctx, controller.signal);
    this.requestMaelstrom(ctx, controller.signal);

    ctx.logger.info("water.init", { animated: this.animated, calm: this.calm });
    return Promise.resolve();
  }

  /**
   * Touches owned VRAM resources, packs the per-frame uniform scratch buffer, writes it directly via
   * `ctx.gpu.queue.writeBuffer` (never `ctx.uploads`), and returns strict animation/idle activity.
   *
   * @param frame - Current frame information.
   * @returns `{ needsFrame: false, activeAnimation: false }` when frozen/reduced-motion; `activeAnimation: true` when
   * animating.
   */
  update(frame: FrameInfo): LayerActivity {
    const ctx = this.ctx;
    const gpu = this.gpu;
    if (ctx === undefined || gpu === undefined) {
      return { needsFrame: false, activeAnimation: false };
    }
    gpu.touchOwned();

    const { centerX, centerY, zoom } = frame.camera.state;
    const viewProjection = frame.camera.relativeMatrix(centerX, centerY);
    const useMaelstromTex = this.hasMaelstromTex && gpu.hasMaelstromTexture();
    this.maelstromVisible =
      useMaelstromTex &&
      isMaelstromVisible(viewProjection, centerX, centerY, this.maelstromCenter, this.maelstromRadius);
    packWaterUniform(
      {
        viewProjection,
        originX: centerX,
        originY: centerY,
        zoom,
        timeSeconds: frame.timeSeconds,
        animated: this.animated,
        reducedMotion: frame.reducedMotion,
        calm: this.calm,
        hasCoast: this.hasCoast,
        liquidsTexSize: this.liquidsTexSize,
        hasMaelstromTex: useMaelstromTex,
        maelstromCenter: this.maelstromCenter,
        maelstromRadius: this.maelstromRadius,
      },
      this.uniformScratch,
      this.invScratch,
    );

    if (gpu.writeUniform(this.uniformScratch)) {
      this.committed = true;
    }
    return evaluateWaterActivity(this.animated, frame.reducedMotion);
  }

  /**
   * Records the full-view water backdrop draw during the `"opaque"` phase once uniforms are committed.
   *
   * @param pass - Phase objects. Only `"opaque"` records commands.
   */
  encode(pass: LayerPassContext): void {
    if (pass.phase !== "opaque" || this.gpu === undefined || !this.committed) {
      return;
    }
    this.gpu.encode(pass, this.maelstromVisible);
  }

  /**
   * Aborts pending asset loads and releases all GPU resources. Safe after failed `init()` or device loss.
   */
  dispose(): void {
    this.releaseAll();
  }

  /**
   * Requests `/tiles/world/liquids.png` through `ctx.scheduler` using `kind: "png-terrain"`.
   *
   * @param ctx - Active layer context.
   * @param signal - Abort signal for this init epoch.
   */
  private requestLiquids(ctx: LayerContext, signal: AbortSignal): void {
    const path = this.options.liquidsPath ?? DEFAULT_LIQUIDS_PATH;
    const job: DecodeJob = {
      kind: "png-terrain",
      url: unversionedUrl(ctx, path, this.options.assetVersion),
      version: this.options.assetVersion,
    };
    ctx.scheduler.request({
      job,
      priority: 0,
      signal,
      onResult: (outcome: DecodeOutcome) => {
        this.onLiquidsDecoded(ctx, signal, outcome);
      },
    });
  }

  /**
   * Requests `/tiles/world/coast.bin` through the injected `coastLoader` or via `ctx.scheduler` (`kind: "coast"`).
   *
   * @param ctx - Active layer context.
   * @param signal - Abort signal for this init epoch.
   */
  private requestCoast(ctx: LayerContext, signal: AbortSignal): void {
    const path = this.options.coastPath ?? DEFAULT_COAST_PATH;
    const loader = this.options.coastLoader;

    if (loader === undefined) {
      const job: DecodeJob = {
        kind: "coast",
        url: unversionedUrl(ctx, path, this.options.assetVersion),
        version: this.options.assetVersion,
      };
      ctx.scheduler.request({
        job,
        priority: 0,
        signal,
        onResult: (outcome: DecodeOutcome) => {
          if (signal.aborted || this.ctx !== ctx) {
            return;
          }
          if (!outcome.ok) {
            ctx.logger.warn("water.coast-load-failed", { error: outcome.error.message });
            this.onCoastMissing(ctx, signal);
            return;
          }
          if (!(outcome.payload instanceof ArrayBuffer)) {
            this.onCoastMissing(ctx, signal);
            return;
          }
          this.handleCoastBuffer(ctx, signal, outcome.payload);
        },
      });
      return;
    }

    const url = ctx.assetUrl(path, this.options.assetVersion);
    loader(url, signal).then(
      (buffer: ArrayBuffer | null) => {
        if (signal.aborted || this.ctx !== ctx) {
          return;
        }
        if (buffer === null) {
          this.onCoastMissing(ctx, signal);
          return;
        }
        this.handleCoastBuffer(ctx, signal, buffer);
      },
      (error: unknown) => {
        if (signal.aborted || this.ctx !== ctx) {
          return;
        }
        ctx.logger.warn("water.coast-load-failed", { error: String(error) });
        this.onCoastMissing(ctx, signal);
      },
    );
  }

  /**
   * Parses a loaded `coast.bin` buffer and enqueues its GPU upload, falling back to the world overview tile alpha on
   * parse error.
   *
   * @param ctx - Active layer context.
   * @param signal - Abort signal for this init epoch.
   * @param buffer - Raw `coast.bin` bytes.
   */
  private handleCoastBuffer(ctx: LayerContext, signal: AbortSignal, buffer: ArrayBuffer): void {
    try {
      const field = parseCoastField(buffer);
      this.coastState = "ready";
      this.enqueueCoastUpload(ctx, signal, field);
    } catch (error) {
      ctx.logger.warn("water.coast-parse-failed", { error: String(error) });
      this.onCoastMissing(ctx, signal);
    }
  }

  /**
   * Handles the decoded `liquids.png` result from the worker scheduler.
   *
   * @param ctx - Context for which the request was issued.
   * @param signal - Abort signal for this init epoch.
   * @param outcome - Worker decode outcome.
   */
  private onLiquidsDecoded(ctx: LayerContext, signal: AbortSignal, outcome: DecodeOutcome): void {
    if (signal.aborted || this.ctx !== ctx) {
      return;
    }
    if (!outcome.ok) {
      ctx.logger.warn("water.liquids-failed", { error: outcome.error.message });
      return;
    }
    if (outcome.payload === null || outcome.payload === undefined) {
      ctx.logger.debug("water.liquids-missing", {});
      return;
    }
    const pixels = parseRgbaPayload(outcome.payload);
    if (pixels === null) {
      ctx.logger.warn("water.liquids-invalid-shape", {});
      return;
    }

    const bytes = pixels.width * pixels.height * 4;
    ctx.uploads.enqueue({
      id: "water/liquids",
      class: "imagery",
      bytes,
      run: () => {
        if (signal.aborted || this.ctx !== ctx || this.gpu === undefined) {
          return;
        }
        if (this.gpu.uploadLiquids(pixels.width, pixels.height, pixels.data, this.options.assetVersion)) {
          this.liquidsTexSize = pixels.width;
          ctx.requestFrame();
          ctx.logger.debug("water.liquids-ready", { width: pixels.width, height: pixels.height });
        }
      },
    });
  }

  /**
   * Requests `/tiles/world/maelstrom.png` through `ctx.scheduler` at a priority strictly below imagery and DEM.
   *
   * @param ctx - Active layer context.
   * @param signal - Abort signal for this init epoch.
   */
  private requestMaelstrom(ctx: LayerContext, signal: AbortSignal): void {
    const path = this.options.maelstromPath ?? DEFAULT_MAELSTROM_PATH;
    const job: DecodeJob = {
      kind: "png-terrain",
      url: unversionedUrl(ctx, path, this.options.assetVersion),
      version: this.options.assetVersion,
    };
    ctx.scheduler.request({
      job,
      priority: schedulerPriority(PRIORITY_BAND_BUILDINGS_TEX, 0),
      signal,
      onResult: (outcome: DecodeOutcome) => {
        this.onMaelstromDecoded(ctx, signal, outcome);
      },
    });
  }

  /**
   * Handles the decoded `maelstrom.png` result from the worker scheduler, leaving the stand-in and procedural
   * fallback active when the asset is absent or invalid.
   *
   * @param ctx - Context for which the request was issued.
   * @param signal - Abort signal for this init epoch.
   * @param outcome - Worker decode outcome.
   */
  private onMaelstromDecoded(ctx: LayerContext, signal: AbortSignal, outcome: DecodeOutcome): void {
    if (signal.aborted || this.ctx !== ctx) {
      return;
    }
    if (!outcome.ok) {
      ctx.logger.warn("water.maelstrom-failed", { error: outcome.error.message });
      return;
    }
    if (outcome.payload === null || outcome.payload === undefined) {
      ctx.logger.debug("water.maelstrom-missing", {});
      return;
    }
    const pixels = parseRgbaPayload(outcome.payload);
    if (pixels === null) {
      ctx.logger.warn("water.maelstrom-invalid-shape", {});
      return;
    }

    const bytes = pixels.width * pixels.height * 4;
    ctx.uploads.enqueue({
      id: "water/maelstrom",
      class: "imagery",
      bytes,
      run: () => {
        if (signal.aborted || this.ctx !== ctx || this.gpu === undefined) {
          return;
        }
        if (this.gpu.uploadMaelstrom(pixels.width, pixels.height, pixels.data, this.options.assetVersion)) {
          this.hasMaelstromTex = true;
          ctx.requestFrame();
          ctx.logger.debug("water.maelstrom-ready", { width: pixels.width, height: pixels.height });
        }
      },
    });
  }

  /**
   * Handles `coast.bin` being absent (`null`) or failing to load/parse by requesting the RGBA world overview tile
   * (`coastMaskPath`, defaulting to `tiles/world/0/0/0.webp`) to derive the coast distance field from its alpha channel.
   *
   * @param ctx - Active layer context.
   * @param signal - Abort signal for this init epoch.
   */
  private onCoastMissing(ctx: LayerContext, signal: AbortSignal): void {
    if (signal.aborted || this.ctx !== ctx || this.coastState !== "pending") {
      return;
    }
    this.coastState = "fallback-requested";
    const path = this.options.coastMaskPath ?? DEFAULT_COAST_MASK_PATH;
    const isWebp = path.toLowerCase().endsWith(".webp");
    const url = unversionedUrl(ctx, path, this.options.assetVersion);
    const job: DecodeJob = isWebp
      ? { kind: "webp", output: "rgba8", url, version: this.options.assetVersion }
      : { kind: "png-terrain", url, version: this.options.assetVersion };
    ctx.scheduler.request({
      job,
      priority: 0,
      signal,
      onResult: (outcome: DecodeOutcome) => {
        this.onCoastMaskDecoded(ctx, signal, outcome);
      },
    });
  }

  /**
   * Handles the decoded fallback world overview tile and derives the coast distance field from its alpha channel.
   *
   * @param ctx - Context for which the request was issued.
   * @param signal - Abort signal for this init epoch.
   * @param outcome - Worker decode outcome.
   */
  private onCoastMaskDecoded(ctx: LayerContext, signal: AbortSignal, outcome: DecodeOutcome): void {
    if (signal.aborted || this.ctx !== ctx || this.coastState === "ready") {
      return;
    }
    if (!outcome.ok) {
      this.coastState = "missing";
      ctx.logger.warn("water.coast-mask-failed", { error: outcome.error.message });
      return;
    }
    if (outcome.payload === null || outcome.payload === undefined) {
      this.coastState = "missing";
      ctx.logger.debug("water.coast-mask-missing", {});
      return;
    }
    const pixels = parseRgbaPayload(outcome.payload);
    if (pixels === null) {
      this.coastState = "missing";
      ctx.logger.warn("water.coast-mask-invalid-shape", {});
      return;
    }
    const derived = computeCoastFieldFromRgba(pixels.data, pixels.width, pixels.height);
    this.coastState = "ready";
    this.enqueueCoastUpload(ctx, signal, derived);
  }

  /**
   * Enqueues a byte-budgeted GPU upload for a decoded or derived {@link CoastField}.
   *
   * @param ctx - Active layer context.
   * @param signal - Abort signal for this init epoch.
   * @param field - Coast field to upload.
   */
  private enqueueCoastUpload(ctx: LayerContext, signal: AbortSignal, field: CoastField): void {
    ctx.uploads.enqueue({
      id: "water/coast",
      class: "imagery",
      bytes: field.width * field.height,
      run: () => {
        if (signal.aborted || this.ctx !== ctx || this.gpu === undefined) {
          return;
        }
        if (this.gpu.uploadCoast(field.width, field.height, field.distances, this.options.assetVersion)) {
          this.hasCoast = true;
          ctx.requestFrame();
          ctx.logger.debug("water.coast-ready", { width: field.width, height: field.height });
        }
      },
    });
  }

  /**
   * Aborts pending loads, clears cached buffers, and disposes GPU objects.
   */
  private releaseAll(): void {
    this.abortController?.abort();
    this.abortController = undefined;
    this.gpu?.dispose();
    this.gpu = undefined;
    this.ctx = undefined;
    this.committed = false;
    this.liquidsTexSize = 1;
    this.hasCoast = false;
    this.hasMaelstromTex = false;
    this.maelstromVisible = false;
    this.coastState = "pending";
  }
}
