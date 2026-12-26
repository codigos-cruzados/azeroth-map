import type { MapDto } from "@wowmap/api-client";
import type {
  CameraIntent,
  CameraPose,
  CameraState,
  ClientPoint,
  Engine,
  EngineEvent,
  EngineStats,
  GpuDeviceHandle,
  IconPin,
  IconsLayer,
  LabelsLayer,
  MapFrame,
  MapFrameTable,
  MapLabel,
  PickResult,
  RouteGeometry,
  RouteLayer,
  RouteMode,
  RouteOverlayInput,
  RouteOverlayLeg,
  RouteOverlayPiece,
  RouteOverlayStop,
  RouteSetResult,
  RouteStyle,
  WalkabilityLayer,
  WalkabilityLegendEntry,
  WaterLayer,
} from "@wowmap/engine";
import { log } from "./log";
import { CONTINENT_FLIGHT_MS } from "./motion";
import type { DebugCounters, FlushSamplePick, RouteFlushReport } from "./route/route-flush";
import { ADT_SIZE_YARDS, cameraForRect } from "./world-view";

export type {
  CameraState,
  ClientPoint,
  DebugCounters,
  IconPin,
  MapLabel,
  PickResult,
  RouteFlushReport,
  RouteGeometry,
  RouteMode,
  RouteOverlayInput,
  RouteOverlayLeg,
  RouteOverlayPiece,
  RouteOverlayStop,
  RouteSetResult,
  RouteStyle,
  WalkabilityLegendEntry,
};

/** Result of {@link EngineBridge.walkabilityAt} comparing picked layer, drawn class, and expected class. */
export interface WalkabilityAtResult {
  /** Layer picked at the pixel, or `null` when nothing was hit. */
  readonly layer: string | null;
  /** Overlay class decoded from the debug class target, `"code:<n>"` for a reserved code, or `null`. */
  readonly drawn: string | null;
  /** Expected overlay class from `WalkabilityLayer.classAt` at the picked surface, or `null`. */
  readonly expected: string | null;
}

/**
 * Waits one animation frame so layer visibility changes take effect before GPU picking.
 * Falls back to a microtask when `requestAnimationFrame` is absent (unit tests in Node).
 *
 * @returns Promise resolving on the next frame.
 */
function waitOneFrame(): Promise<void> {
  if (typeof globalThis.requestAnimationFrame === "function") {
    return new Promise((resolve) => {
      globalThis.requestAnimationFrame(() => {
        resolve();
      });
    });
  }
  return Promise.resolve();
}

/*
 * EngineBridge is the only module that imports `@wowmap/engine` (spec U13). Components send typed commands to it and
 * receive typed events. The UI never holds an engine object and never reads engine internals.
 *
 * The engine names used here are the public ones of `packages/engine/src/index.ts`: `requestGpuDevice`, `createEngine`,
 * the layer factories (`createImageryLayer`, `createTerrainLayer`, `createWaterLayer`, `createBuildingsLayer`,
 * `createIconsLayer`, `createLabelsLayer`, `createGridLayer`, `createLoadingChunksLayer`), the types below,
 * `Engine.camera` (`state`, `setState`, `flyTo`, `tiltTo`, `intent`), `Engine.clock.setReducedMotion`,
 * `Engine.addLayer`, `Engine.setLayerVisible`, `Engine.pick`, `Engine.stats`, `Engine.requestFrame` and
 * `Engine.dispose`.
 */

/** Layer ids the UI can switch on and off. Each equals the `Layer.id` the engine layer reports. */
export type EngineLayerId =
  | "imagery"
  | "terrain"
  | "water"
  | "buildings"
  | "walkability"
  | "route"
  | "foliage"
  | "icons"
  | "labels"
  | "grid"
  | "loading-chunks";

/** Maximum pointer travel in CSS pixels treated as a click rather than a pan drag. */
export const CLICK_DRAG_THRESHOLD_PX = 5;

/** Padding around a route leg bounding box when flying the camera to it, in CSS pixels. */
const ROUTE_LEG_FIT_PADDING_PX = 48;

/** Half-width in yards used when framing a single-point route leg (for example a cross-map dock). */
const POINT_LEG_FOCUS_PAD_YD = 100;

/** Side of the world grid in ADT cells, used for route leg camera framing. */
const WORLD_GRID_SIZE_ADT = 128;

/** Collision priority for route stop letter labels (`A`, `B`, ...) so they stay visible above map pins. */
const ROUTE_STOP_LABEL_PRIORITY = 1000;

/** Empty {@link RouteSetResult} returned when `setRoute` is called before the route layer is registered. */
const EMPTY_ROUTE_SET_RESULT: RouteSetResult = Object.freeze({ samples: 0, spacingYd: 0, skippedLegs: [] });

/** Optional debug instrumentation flags parsed from the page URL at boot. */
export interface LayerDebugFlags {
  /** Allocate the walkability debug class target (`?debug=walkability`). */
  readonly walkability?: boolean;
  /** Allocate the route height readback probe buffer (`?debug=route`). */
  readonly route?: boolean;
}

/**
 * Determine whether a pointer down-to-up displacement stays under the click drag threshold (`< 5 px`).
 *
 * @param dxCss - Horizontal travel in CSS pixels.
 * @param dyCss - Vertical travel in CSS pixels.
 * @returns `true` when Euclidean travel is strictly less than {@link CLICK_DRAG_THRESHOLD_PX}.
 */
export function isClickWithinDragThreshold(dxCss: number, dyCss: number): boolean {
  return Math.hypot(dxCss, dyCss) < CLICK_DRAG_THRESHOLD_PX;
}

/**
 * Parse optional overlay debug flags from the page query string (`?debug=walkability`, `?debug=route`).
 *
 * @param search - URL query string (for example `window.location.search`).
 * @returns Parsed debug flags.
 */
export function readDebugFlags(search: string): LayerDebugFlags {
  const params = new URLSearchParams(search);
  const values = params.getAll("debug").flatMap((entry) => entry.split(","));
  return {
    walkability: values.includes("walkability"),
    route: values.includes("route"),
  };
}

/**
 * Resolve the non-empty tiles volume base URL required by walkability and route layers from an {@link AssetSource}.
 *
 * @param baseUrl - Asset base URL (`""` for same origin, or an origin prefix).
 * @returns Non-empty tiles base URL ending in `/tiles`.
 */
function tilesBaseUrlFor(baseUrl: string): string {
  const trimmed = baseUrl.replace(/\/+$/, "");
  return trimmed.endsWith("/tiles") ? trimmed : `${trimmed}/tiles`;
}

/** Supported container formats for world imagery tiles. */
export type ImageryTileFormat = "ktx2" | "webp";

/** Terrain elevation bounds in yards used for DEM quadtree frustum culling. */
export interface TerrainHeightRange {
  /** Minimum terrain elevation in yards. */
  readonly min: number;
  /** Maximum terrain elevation in yards. */
  readonly max: number;
}

/**
 * Default imagery container format for Phase A. WebP is used until the Basis Universal WASM transcoder is vendored
 * under `/basis/basis_transcoder.js`.
 */
export const DEFAULT_IMAGERY_TILE_FORMAT: ImageryTileFormat = "webp";

/**
 * Default terrain elevation bounds in yards for Azeroth worlds. Narrower than the 24-bit Terrain-RGB encoding limit
 * (`-10000` to `1,667,721.5` yd) so frustum culling and quadtree screen-space error stay well-behaved at overview zooms.
 */
export const DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS: TerrainHeightRange = { min: -500, max: 1500 };

/** Initial visibility and animation flags applied immediately when engine layers are registered. */
export interface InitialLayerVisibility {
  /** Initial visibility of the imagery layer. Defaults to `true`. */
  readonly imagery?: boolean;
  /** Initial visibility of the terrain layer. Defaults to `true`. */
  readonly terrain?: boolean;
  /** Initial visibility of the water layer. Defaults to `true`. */
  readonly water?: boolean;
  /** Initial animated state of the water shader. Defaults to `true`. */
  readonly waterAnimated?: boolean;
  /** Initial visibility of the 3D buildings layer. Defaults to `true`. */
  readonly buildings?: boolean;
  /** Initial visibility of the walkability overlay. Defaults to `false`. */
  readonly walkability?: boolean;
  /** Initial visibility of the route overlay. Defaults to `true`. */
  readonly route?: boolean;
  /** Initial visibility of the map pins/icons layer. Defaults to `true`. */
  readonly icons?: boolean;
  /** Initial visibility of the MSDF labels layer. Defaults to `true`. */
  readonly labels?: boolean;
  /** Initial visibility of the coordinate grid overlay. Defaults to `true`. */
  readonly grid?: boolean;
  /** Initial visibility of the loading-chunks dev overlay. Defaults to `true`. */
  readonly loadingChunks?: boolean;
}

/** Subset of the `@wowmap/engine` module needed to build the Phase A layers. */
export type PhaseALayerFactories = Pick<
  typeof import("@wowmap/engine"),
  "createImageryLayer" | "createTerrainLayer" | "createGridLayer" | "createLoadingChunksLayer"
>;

/** Subset of the `@wowmap/engine` module needed to build all registered layers. */
export type EngineLayerFactories = Pick<
  typeof import("@wowmap/engine"),
  | "createImageryLayer"
  | "createTerrainLayer"
  | "createWaterLayer"
  | "createBuildingsLayer"
  | "createWalkabilityLayer"
  | "createRouteLayer"
  | "createIconsLayer"
  | "createLabelsLayer"
  | "createGridLayer"
  | "createLoadingChunksLayer"
>;

/** Handles to interactive layers retained privately by {@link EngineBridge} for typed UI commands. */
export interface RegisteredInteractiveLayers {
  /** Water layer handle for animation toggle commands. */
  readonly water: WaterLayer;
  /** Walkability overlay handle for map frames and legend queries. */
  readonly walkability: WalkabilityLayer;
  /** Route overlay handle for route updates, hover/selection, picking, and leg bounds. */
  readonly route: RouteLayer;
  /** Icons layer handle for pin updates, hover/selection state, and feature ID lookup. */
  readonly icons: IconsLayer;
  /** Labels layer handle for MSDF label updates. */
  readonly labels: LabelsLayer;
}

/** Optional dependency overrides for {@link EngineBridge.prepare}, used in unit tests with a fake engine module. */
export interface EngineBridgePrepareOptions {
  /** Custom loader replacing the dynamic `import("@wowmap/engine")` call. */
  readonly loadEngine?: () => Promise<typeof import("@wowmap/engine")>;
  /** Override for WebGPU feature detection. Defaults to {@link supportsWebGpu}. */
  readonly hasWebGpu?: boolean;
}

/** Where the engine loads its assets from. `version` is the import time in milliseconds (`importedAtMs`). */
export interface AssetSource {
  /** Base URL of the tile volume. Empty string: same origin. */
  readonly baseUrl: string;
  /** Import time of the world in milliseconds, used as the asset version in every tile URL. */
  readonly version: number;
  /** Imagery tile container format. Defaults to {@link DEFAULT_IMAGERY_TILE_FORMAT}. */
  readonly tileFormat?: ImageryTileFormat;
  /** Terrain elevation bounds in yards. Defaults to {@link DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS}. */
  readonly terrainHeightRangeYards?: TerrainHeightRange;
}

/**
 * A camera goal in the UI's terms. Every field is optional; the missing ones keep their value. The bridge translates it to
 * the engine pose ({@link CameraPose}), so the UI never uses the engine's field names.
 */
export interface ViewGoal {
  /** Centre in yards, `[x, y]` with y pointing south. */
  readonly centre?: readonly [number, number];
  /** Tile zoom: `0` shows the whole grid in one 512 px tile. */
  readonly zoom?: number;
  /** Bearing in degrees. `0` is north. */
  readonly bearingDeg?: number;
}

/** The subset of engine statistics the UI shows. Built by `toUiStats`, so the UI does not depend on the engine shape. */
export interface UiStats {
  /** Frames per second over the engine's sampling window. */
  readonly fps: number;
  /** Uploads still waiting for the frame budget, all resource classes. Zero when the map is idle. */
  readonly pendingUploads: number;
  /** Named counters set by engine layers (for example `route.legs`), each at its last value. */
  readonly counters: Readonly<Record<string, number>>;
}

/** Events the bridge emits to the UI. */
export type BridgeEvent =
  | { readonly type: "ready" }
  | { readonly type: "stats"; readonly stats: UiStats }
  | { readonly type: "camera-changed"; readonly camera: CameraState }
  | { readonly type: "budget-exceeded"; readonly budget: "upload-bytes" | "cpu-ms"; readonly used: number }
  | { readonly type: "device-lost" }
  | { readonly type: "device-restored" }
  | { readonly type: "error"; readonly code: string };

/** A subscriber of {@link BridgeEvent}s. */
export type BridgeListener = (event: BridgeEvent) => void;

/** Error raised by the bridge itself. Engine errors keep the `code` they carry. */
export class EngineBridgeError extends Error {
  /** Stable error code, for example `webgpu-unavailable`. Mapped to a translated message by the UI. */
  readonly code: string;

  /**
   * Build a bridge error.
   *
   * @param code - Stable error code.
   * @param message - English description for the console. Never shown to the person.
   */
  constructor(code: string, message: string) {
    super(message);
    this.name = "EngineBridgeError";
    this.code = code;
  }
}

/** Interval between two statistics samples, in milliseconds. The camera is not sampled: it arrives as an event. */
const STATS_INTERVAL_MS = 1000;

/** Minimum interval between intermediate `camera-changed` emissions to the UI (~15 Hz). */
export const CAMERA_EMIT_INTERVAL_MS = 66;

/** Minimum bearing delta in degrees required to propagate an intermediate bearing change before motion settles. */
export const CAMERA_BEARING_EPSILON_DEG = 0.1;

/** Timer handle type used by {@link CameraEventThrottler}. */
type TimerHandle = ReturnType<typeof setTimeout>;

/** Options for {@link CameraEventThrottler}. */
export interface CameraEventThrottlerOptions {
  /** Minimum interval in milliseconds between intermediate emissions. Defaults to {@link CAMERA_EMIT_INTERVAL_MS}. */
  readonly intervalMs?: number;
  /** Minimum bearing delta in degrees for intermediate bearing updates. Defaults to {@link CAMERA_BEARING_EPSILON_DEG}. */
  readonly bearingEpsilonDeg?: number;
  /** Monotonic clock in milliseconds. Defaults to `performance.now`. */
  readonly now?: () => number;
  /** Schedules a trailing flush callback. Defaults to `globalThis.setTimeout`. */
  readonly setTimer?: (callback: () => void, delayMs: number) => TimerHandle;
  /** Cancels a scheduled trailing flush callback. Defaults to `globalThis.clearTimeout`. */
  readonly clearTimer?: (handle: TimerHandle) => void;
}

/**
 * Checks whether two camera poses have identical scalar fields.
 *
 * @param a - First pose.
 * @param b - Second pose.
 * @returns `true` when every field matches.
 */
function sameCameraPose(a: CameraState, b: CameraState): boolean {
  return (
    a.centerX === b.centerX &&
    a.centerY === b.centerY &&
    a.zoom === b.zoom &&
    a.bearingDeg === b.bearingDeg &&
    a.pitchDeg === b.pitchDeg
  );
}

/**
 * Throttles high-frequency engine `camera-changed` events (~60-144 Hz) down to ~15 Hz for Svelte UI state, suppresses
 * sub-0.1 degree intermediate bearing jitter, and flushes the exact final camera pose once motion settles.
 */
export class CameraEventThrottler {
  readonly #emit: (camera: CameraState) => void;
  readonly #intervalMs: number;
  readonly #bearingEpsilonDeg: number;
  readonly #now: () => number;
  readonly #setTimer: (callback: () => void, delayMs: number) => TimerHandle;
  readonly #clearTimer: (handle: TimerHandle) => void;
  #lastEmitted: CameraState | null = null;
  #lastEmitMs = Number.NEGATIVE_INFINITY;
  #pending: CameraState | null = null;
  #timer: TimerHandle | null = null;
  #disposed = false;

  /**
   * Create a camera event throttler.
   *
   * @param emit - Callback invoked when a camera pose should be forwarded to UI subscribers.
   * @param options - Optional timing, quantization and clock overrides.
   */
  constructor(emit: (camera: CameraState) => void, options: CameraEventThrottlerOptions = {}) {
    this.#emit = emit;
    this.#intervalMs = options.intervalMs ?? CAMERA_EMIT_INTERVAL_MS;
    this.#bearingEpsilonDeg = options.bearingEpsilonDeg ?? CAMERA_BEARING_EPSILON_DEG;
    this.#now = options.now ?? (() => performance.now());
    this.#setTimer = options.setTimer ?? ((callback, delayMs) => globalThis.setTimeout(callback, delayMs));
    this.#clearTimer =
      options.clearTimer ??
      ((handle) => {
        globalThis.clearTimeout(handle);
      });
  }

  /**
   * Record a new camera pose emitted by the engine. Emits immediately on the first pose or when the throttle interval
   * has elapsed with a meaningful change, and schedules a trailing flush for the exact final pose.
   *
   * @param camera - Latest camera pose from the engine.
   */
  push(camera: CameraState): void {
    if (this.#disposed) {
      return;
    }
    const now = this.#now();
    if (this.#lastEmitted === null) {
      this.#cancelTimer();
      this.#pending = null;
      this.#lastEmitted = camera;
      this.#lastEmitMs = now;
      this.#emit(camera);
      return;
    }
    if (sameCameraPose(camera, this.#lastEmitted)) {
      this.#pending = null;
      this.#cancelTimer();
      return;
    }

    const elapsed = now - this.#lastEmitMs;
    if (elapsed < this.#intervalMs) {
      this.#pending = camera;
      if (this.#timer === null) {
        this.#armTimer(Math.max(0, this.#intervalMs - elapsed));
      }
      return;
    }

    const bearingDelta = Math.abs(camera.bearingDeg - this.#lastEmitted.bearingDeg);
    const hasSignificantBearing = bearingDelta > this.#bearingEpsilonDeg;
    const hasOtherChange =
      camera.centerX !== this.#lastEmitted.centerX ||
      camera.centerY !== this.#lastEmitted.centerY ||
      camera.zoom !== this.#lastEmitted.zoom ||
      camera.pitchDeg !== this.#lastEmitted.pitchDeg;

    if (hasSignificantBearing) {
      this.#cancelTimer();
      this.#pending = null;
      this.#lastEmitted = camera;
      this.#lastEmitMs = now;
      this.#emit(camera);
      return;
    }

    if (hasOtherChange) {
      const hasSubThresholdBearing = camera.bearingDeg !== this.#lastEmitted.bearingDeg;
      const emitted: CameraState = hasSubThresholdBearing
        ? { ...camera, bearingDeg: this.#lastEmitted.bearingDeg }
        : camera;
      this.#cancelTimer();
      this.#lastEmitted = emitted;
      this.#lastEmitMs = now;
      this.#emit(emitted);
      if (hasSubThresholdBearing) {
        this.#pending = camera;
        this.#armTimer(this.#intervalMs);
      } else {
        this.#pending = null;
      }
      return;
    }

    // Only a sub-threshold bearing change occurred; wait until motion settles or crosses the threshold.
    this.#pending = camera;
    this.#cancelTimer();
    this.#armTimer(this.#intervalMs);
  }

  /**
   * Flush any buffered camera pose immediately with exact unquantized values.
   */
  flush(): void {
    this.#cancelTimer();
    if (this.#disposed) {
      return;
    }
    this.#flushPending();
  }

  /**
   * Cancel any pending trailing flush and ignore future updates.
   */
  dispose(): void {
    this.#disposed = true;
    this.#pending = null;
    this.#cancelTimer();
  }

  /**
   * Arm the trailing flush timer.
   *
   * @param delayMs - Delay before flushing the exact pending pose.
   */
  #armTimer(delayMs: number): void {
    this.#timer = this.#setTimer(() => {
      this.#timer = null;
      if (!this.#disposed) {
        this.#flushPending();
      }
    }, delayMs);
  }

  /**
   * Cancel the active trailing flush timer, if any.
   */
  #cancelTimer(): void {
    if (this.#timer !== null) {
      this.#clearTimer(this.#timer);
      this.#timer = null;
    }
  }

  /**
   * Emit the pending exact pose if it differs from the last emitted pose.
   */
  #flushPending(): void {
    const pending = this.#pending;
    this.#pending = null;
    if (pending === null) {
      return;
    }
    if (this.#lastEmitted !== null && sameCameraPose(pending, this.#lastEmitted)) {
      return;
    }
    this.#lastEmitted = pending;
    this.#lastEmitMs = this.#now();
    this.#emit(pending);
  }
}

/**
 * Whether the browser exposes WebGPU. Checked before the engine chunk is requested, so an unsupported browser never
 * downloads the engine.
 *
 * @returns `true` when `navigator.gpu` exists.
 */
export function supportsWebGpu(): boolean {
  return typeof navigator !== "undefined" && "gpu" in navigator;
}

/**
 * Read the error code of anything thrown or rejected.
 *
 * @param error - The thrown value.
 * @returns The `code` property when it is a string, otherwise `"unknown"`.
 */
export function errorCode(error: unknown): string {
  if (typeof error === "object" && error !== null && "code" in error && typeof error.code === "string") {
    return error.code;
  }
  return "unknown";
}

/**
 * Map the engine statistics to the subset the UI uses. This is the only place that reads the engine statistics shape.
 *
 * @param stats - A snapshot from `engine.stats()`.
 * @returns The UI statistics.
 */
export function toUiStats(stats: EngineStats): UiStats {
  const pendingUploads = Object.values(stats.uploadQueueLength).reduce<number>((sum, count) => sum + count, 0);
  return { fps: stats.frameTime.fps, pendingUploads, counters: { ...stats.counters } };
}

/**
 * Map engine counters to HTML data attributes, one per counter, with the dotted name verbatim.
 *
 * @param counters - Counter values keyed by name, for example `{ "route.legs": 9 }`.
 * @returns Attributes keyed `data-<name>` with the value as a string, for example `{ "data-route.legs": "9" }`.
 */
export function toCounterAttributes(counters: Readonly<Record<string, number>>): Readonly<Record<string, string>> {
  const attributes: Record<string, string> = {};
  for (const [name, value] of Object.entries(counters)) {
    attributes[`data-${name}`] = String(value);
  }
  return attributes;
}

/**
 * Create and register the four Phase A layers (`imagery`, `terrain`, `grid`, `loading-chunks`) on an engine instance
 * in dependency order, wiring the imagery atlas to terrain and both chunk trackers to loading-chunks.
 *
 * @param engine - Target engine instance.
 * @param factories - Public layer factory functions exported by `@wowmap/engine`.
 * @param assets - Asset source supplying version, tile format, and terrain height range.
 * @param initialVisibility - Optional initial visibility overrides applied right after registration.
 */
export function registerPhaseALayers(
  engine: Engine,
  factories: PhaseALayerFactories,
  assets: AssetSource,
  initialVisibility?: InitialLayerVisibility,
): void {
  const imagery = factories.createImageryLayer({
    tileFormat: assets.tileFormat ?? DEFAULT_IMAGERY_TILE_FORMAT,
    assetVersion: assets.version,
    heightRangeYards: assets.terrainHeightRangeYards ?? DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS,
  });
  const terrain = factories.createTerrainLayer({
    assetVersion: assets.version,
    imagery: imagery.atlas,
    heightRangeYards: assets.terrainHeightRangeYards ?? DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS,
  });
  const grid = factories.createGridLayer();
  const loadingChunks = factories.createLoadingChunksLayer({
    sources: [imagery.chunks, terrain.chunks],
  });

  engine.addLayer(imagery);
  engine.addLayer(terrain);
  engine.addLayer(grid);
  engine.addLayer(loadingChunks);

  if (initialVisibility?.imagery !== undefined) {
    engine.setLayerVisible("imagery", initialVisibility.imagery);
  }
  if (initialVisibility?.terrain !== undefined) {
    engine.setLayerVisible("terrain", initialVisibility.terrain);
  }
  if (initialVisibility?.grid !== undefined) {
    engine.setLayerVisible("grid", initialVisibility.grid);
  }
  if (initialVisibility?.loadingChunks !== undefined) {
    engine.setLayerVisible("loading-chunks", initialVisibility.loadingChunks);
  }
}

/**
 * Create and register all engine layers (`water`, `imagery`, `terrain`, `buildings`, `walkability`, `route`, `icons`,
 * `labels`, `grid`, `loading-chunks`) on an engine instance in render and dependency order so the opaque water backdrop
 * renders under alpha-masked imagery and terrain, the route draws over walkability, and labels draw over pins.
 *
 * @param engine - Target engine instance.
 * @param factories - Public layer factory functions exported by `@wowmap/engine`.
 * @param assets - Asset source supplying version, tile format, and terrain height range.
 * @param initialVisibility - Optional initial visibility and animation overrides applied right after registration.
 * @param debug - Optional debug instrumentation flags parsed at boot.
 * @returns Handles to the interactive layers (`water`, `walkability`, `route`, `icons`, `labels`) used by {@link EngineBridge}.
 */
export function registerLayers(
  engine: Engine,
  factories: EngineLayerFactories,
  assets: AssetSource,
  initialVisibility?: InitialLayerVisibility,
  debug?: LayerDebugFlags,
): RegisteredInteractiveLayers {
  const heightRangeYards = assets.terrainHeightRangeYards ?? DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS;
  const tilesBaseUrl = tilesBaseUrlFor(assets.baseUrl);
  const imagery = factories.createImageryLayer({
    tileFormat: assets.tileFormat ?? DEFAULT_IMAGERY_TILE_FORMAT,
    assetVersion: assets.version,
    heightRangeYards,
  });
  const terrain = factories.createTerrainLayer({
    assetVersion: assets.version,
    imagery: imagery.atlas,
    heightRangeYards,
  });
  const water = factories.createWaterLayer({
    assetVersion: assets.version,
    animated: initialVisibility?.waterAnimated ?? true,
  });
  const buildings = factories.createBuildingsLayer({
    assetVersion: assets.version,
  });
  const walkability = factories.createWalkabilityLayer({
    terrain: terrain.surface,
    tilesBaseUrl,
    heightRangeYards,
    ...(debug?.walkability ? { debugClassTarget: true, debugDepthSource: buildings.depthSource } : {}),
  });
  const route = factories.createRouteLayer({
    terrain: terrain.surface,
    tilesBaseUrl,
    ...(debug?.route ? { debugProbe: true } : {}),
  });
  const icons = factories.createIconsLayer({
    assetVersion: assets.version,
  });
  const labels = factories.createLabelsLayer({
    assetVersion: assets.version,
  });
  const grid = factories.createGridLayer();
  const loadingChunks = factories.createLoadingChunksLayer({
    sources: [imagery.chunks, terrain.chunks],
  });

  engine.addLayer(water);
  engine.addLayer(imagery);
  engine.addLayer(terrain);
  engine.addLayer(buildings);
  engine.addLayer(walkability);
  engine.addLayer(route);
  engine.addLayer(icons);
  engine.addLayer(labels);
  engine.addLayer(grid);
  engine.addLayer(loadingChunks);

  if (initialVisibility?.imagery !== undefined) {
    engine.setLayerVisible("imagery", initialVisibility.imagery);
  }
  if (initialVisibility?.terrain !== undefined) {
    engine.setLayerVisible("terrain", initialVisibility.terrain);
  }
  if (initialVisibility?.water !== undefined) {
    engine.setLayerVisible("water", initialVisibility.water);
  }
  if (initialVisibility?.buildings !== undefined) {
    engine.setLayerVisible("buildings", initialVisibility.buildings);
  }
  engine.setLayerVisible("walkability", initialVisibility?.walkability ?? false);
  if (initialVisibility?.route !== undefined) {
    engine.setLayerVisible("route", initialVisibility.route);
  }
  if (initialVisibility?.icons !== undefined) {
    engine.setLayerVisible("icons", initialVisibility.icons);
  }
  if (initialVisibility?.labels !== undefined) {
    engine.setLayerVisible("labels", initialVisibility.labels);
  }
  if (initialVisibility?.grid !== undefined) {
    engine.setLayerVisible("grid", initialVisibility.grid);
  }
  if (initialVisibility?.loadingChunks !== undefined) {
    engine.setLayerVisible("loading-chunks", initialVisibility.loadingChunks);
  }

  return { water, walkability, route, icons, labels };
}

/**
 * Translate a UI camera goal to the engine pose. Only the fields the goal sets are in the pose.
 *
 * @param goal - The goal from the UI.
 * @returns A partial engine pose with the engine field names.
 */
export function toCameraPose(goal: ViewGoal): CameraPose {
  return {
    ...(goal.centre === undefined ? {} : { centerX: goal.centre[0], centerY: goal.centre[1] }),
    ...(goal.zoom === undefined ? {} : { zoom: goal.zoom }),
    ...(goal.bearingDeg === undefined ? {} : { bearingDeg: goal.bearingDeg }),
  };
}

/**
 * Typed façade over the engine. One instance lives for the page.
 *
 * Lifecycle: {@link EngineBridge.prepare} starts the GPU request at boot, before the canvas exists. {@link
 * EngineBridge.attach} creates the engine once the canvas is mounted. {@link EngineBridge.dispose} releases it.
 */
export class EngineBridge {
  /** Resolves with the GPU device, or rejects with `webgpu-unavailable` when the browser has no WebGPU adapter. */
  readonly device: Promise<GpuDeviceHandle>;

  readonly #engineModule: Promise<typeof import("@wowmap/engine")> | null;
  readonly #listeners = new Set<BridgeListener>();
  readonly #cameraThrottler = new CameraEventThrottler((camera: CameraState) => {
    this.#emit({ type: "camera-changed", camera });
  });
  #engine: Engine | null = null;
  #engineRuntime: Pick<
    typeof import("@wowmap/engine"),
    "MapFrameTable" | "clientToEnginePlane" | "clientZToEngineZ" | "enginePlaneToClient" | "overlayClassOf"
  > | null = null;
  #canvas: HTMLCanvasElement | null = null;
  #routeVisible = true;
  #waterLayer: WaterLayer | null = null;
  #walkabilityLayer: WalkabilityLayer | null = null;
  #routeLayer: RouteLayer | null = null;
  #iconsLayer: IconsLayer | null = null;
  #labelsLayer: LabelsLayer | null = null;
  #frameTable: MapFrameTable | null = null;
  readonly #loggedMissingBaselineMaps = new Set<number>();
  #pendingWaterAnimated: boolean | null = null;
  #pendingMaps: readonly MapDto[] | null = null;
  #pendingRoute: RouteOverlayInput | null = null;
  #pendingHoveredRouteLeg: number | null = null;
  #pendingSelectedRouteLeg: number | null = null;
  #pendingPins: readonly IconPin[] | null = null;
  #pendingLabels: readonly MapLabel[] | null = null;
  #userLabels: readonly MapLabel[] = [];
  #routeStopLabels: readonly MapLabel[] = [];
  #pendingHoveredPinId: string | null = null;
  #pendingSelectedPinId: string | null = null;
  #attaching: Promise<void> | null = null;
  #statsTimer: ReturnType<typeof setInterval> | null = null;

  /**
   * Use {@link EngineBridge.prepare} instead.
   *
   * @param engineModule - The lazily loaded engine module, or `null` when WebGPU is missing.
   * @param device - The pending GPU device request.
   */
  private constructor(engineModule: Promise<typeof import("@wowmap/engine")> | null, device: Promise<GpuDeviceHandle>) {
    this.#engineModule = engineModule;
    this.device = device;
    // Every rejection is logged here once. Callers that await `device` still receive it.
    device.catch((error: unknown) => {
      const code = errorCode(error);
      if (code === "webgpu-unavailable") {
        log.warn("WebGPU is not available", { code });
      } else {
        log.error("GPU device request failed", { code, err: error });
      }
    });
  }

  /**
   * Start the engine chunk download and the GPU device request. Call this at boot, before the canvas is mounted, so
   * both run in parallel with the UI (spec L1, L2). Without `navigator.gpu` the engine chunk is never requested.
   *
   * @param options - Optional overrides for testing with a fake engine module.
   * @returns The bridge. Its `device` promise tells whether WebGPU works.
   */
  static prepare(options?: EngineBridgePrepareOptions): EngineBridge {
    const hasWebGpu = options?.hasWebGpu ?? supportsWebGpu();
    if (!hasWebGpu) {
      const failed = Promise.reject(new EngineBridgeError("webgpu-unavailable", "navigator.gpu is not present"));
      return new EngineBridge(null, failed);
    }
    const started = performance.now();
    const engineModule = options?.loadEngine ? options.loadEngine() : import("@wowmap/engine");
    const device = engineModule.then(async (engine) => {
      const handle = await engine.requestGpuDevice();
      log.info("GPU device ready", { durationMs: Math.round(performance.now() - started) });
      return handle;
    });
    return new EngineBridge(engineModule, device);
  }

  /**
   * Subscribe to bridge events.
   *
   * @param listener - Called with each event.
   * @returns A function that removes the subscription.
   */
  on(listener: BridgeListener): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  /**
   * Create the engine on the canvas and register all layers. Safe to call more than once: the second call
   * returns the first attempt.
   *
   * @param canvas - The canvas the engine draws into.
   * @param assets - Asset location, version, and layer configuration.
   * @param reducedMotion - Initial reduced-motion state of the engine clock.
   * @param initialVisibility - Optional initial visibility flags applied before the first frame.
   * @param debug - Optional overlay debug flags parsed from the page URL at boot.
   * @returns A promise that resolves when the engine exists.
   * @throws EngineBridgeError with code `webgpu-unavailable` when WebGPU is missing. Engine errors pass through with
   *   their own code. Every failure is logged and emitted as an `error` event.
   */
  attach(
    canvas: HTMLCanvasElement,
    assets: AssetSource,
    reducedMotion: boolean,
    initialVisibility?: InitialLayerVisibility,
    debug?: LayerDebugFlags,
  ): Promise<void> {
    if (!this.#attaching) {
      this.#attaching = this.#create(canvas, assets, reducedMotion, initialVisibility, debug).catch(
        (error: unknown) => {
          this.#attaching = null;
          this.#emit({ type: "error", code: errorCode(error) });
          throw error;
        },
      );
    }
    return this.#attaching;
  }

  /**
   * Read the current camera pose.
   *
   * @returns The camera pose, or `null` before the engine exists.
   */
  getCamera(): CameraState | null {
    return this.#engine ? this.#engine.camera.state : null;
  }

  /**
   * Move the camera without animation.
   *
   * @param goal - Fields to set. Omitted fields keep their value.
   */
  setCamera(goal: ViewGoal): void {
    this.#requireEngine("setCamera")?.camera.setState(toCameraPose(goal));
  }

  /**
   * Fly the camera to a goal on the engine clock. The fly-to uses the `emphasized` easing (spec A6). A user gesture
   * cancels it. A cancelled flight is not an error.
   *
   * @param goal - Fields to reach. Omitted fields keep their value.
   * @param durationMs - Flight duration in milliseconds. `0` jumps.
   * @returns A promise that resolves when the flight ends or is cancelled.
   */
  async flyTo(goal: ViewGoal, durationMs: number): Promise<void> {
    const engine = this.#requireEngine("flyTo");
    if (!engine) {
      return;
    }
    try {
      await engine.camera.flyTo(toCameraPose(goal), durationMs, "emphasized");
    } catch (error) {
      log.warn("camera flight failed", { err: error, code: errorCode(error) });
    }
  }

  /**
   * Animate the camera pitch (0 is the 2D view, 52 is the 2.5D view).
   *
   * @param pitchDeg - Target pitch in degrees, from 0 to 60.
   * @param durationMs - Animation duration in milliseconds. `0` is instant.
   */
  tiltTo(pitchDeg: number, durationMs: number): void {
    this.#requireEngine("tiltTo")?.camera.tiltTo(pitchDeg, durationMs);
  }

  /**
   * Queue a camera input intent (pan, zoom about cursor, rotate, tilt, or keyboard step).
   *
   * @param intent - The camera input intent.
   */
  sendIntent(intent: CameraIntent): void {
    this.#requireEngine("sendIntent")?.camera.intent(intent);
  }

  /**
   * Show or hide an engine layer. No reload.
   *
   * @param id - The layer to switch.
   * @param visible - `true` to show the layer.
   */
  setLayerVisible(id: EngineLayerId, visible: boolean): void {
    if (id === "route") {
      this.#routeVisible = visible;
    }
    this.#requireEngine("setLayerVisible")?.setLayerVisible(id, visible);
  }

  /**
   * Set the reduced-motion state of the engine clock (spec A2).
   *
   * @param reduced - `true` for reduced motion.
   */
  setReducedMotion(reduced: boolean): void {
    this.#requireEngine("setReducedMotion")?.clock.setReducedMotion(reduced);
  }

  /**
   * Pick the feature under a canvas CSS pixel coordinate. The engine's GPU pick service applies the capped
   * device pixel ratio (`<= 2`, matching `MAX_DEVICE_PIXEL_RATIO`) when projecting into the backing ID buffer.
   *
   * @param xCss - Canvas X coordinate in CSS pixels.
   * @param yCss - Canvas Y coordinate in CSS pixels.
   * @returns Picked feature and world coordinates, or `null` when nothing is hit or the engine is not ready.
   */
  async pick(xCss: number, yCss: number): Promise<PickResult | null> {
    if (!Number.isFinite(xCss) || !Number.isFinite(yCss) || xCss < 0 || yCss < 0) {
      return null;
    }
    const engine = this.#engine;
    if (!engine) {
      return null;
    }
    try {
      return await engine.pick(xCss, yCss);
    } catch (error) {
      log.warn("pick failed", { err: error, code: errorCode(error) });
      return null;
    }
  }

  /**
   * Enable or disable procedural water shader animation. When `false`, water freezes at `t = 0` so stationary
   * frames remain completely idle (0 rAF frames, 0 GPU submits).
   *
   * @param animated - `true` to animate water on the engine clock; `false` to freeze.
   */
  setWaterAnimated(animated: boolean): void {
    this.#pendingWaterAnimated = animated;
    if (this.#waterLayer) {
      this.#waterLayer.setAnimated(animated);
      this.#engine?.requestFrame();
    }
  }

  /**
   * Replace the active set of map pins rendered by the icons layer.
   *
   * @param pins - Map pins to display.
   */
  setPins(pins: readonly IconPin[]): void {
    this.#pendingPins = pins;
    this.#iconsLayer?.setPins(pins);
  }

  /**
   * Replace the active set of MSDF map labels rendered by the labels layer while keeping any active route stop
   * letter labels (`route-stop-<i>`) merged in.
   *
   * @param labels - Map labels to display.
   */
  setLabels(labels: readonly MapLabel[]): void {
    this.#userLabels = labels;
    this.#flushLabels();
  }

  /**
   * Build the validated map frame table from `GET /api/maps` records and push it to the walkability and route layers.
   *
   * Maps with a null placement field are omitted silently. Maps with a valid placement and a null
   * `displayBaselineZYards` are omitted and logged once per map id as `route.frame.missing` (`reason: "no_baseline"`).
   * If `MapFrameTable` rejects the frames, `route.frame.invalid` is logged and an empty table is kept.
   *
   * @param maps - Map DTO records returned by `GET /api/maps`.
   */
  setMapFrames(maps: readonly MapDto[]): void {
    this.#pendingMaps = maps;
    if (this.#engineRuntime !== null) {
      this.#applyMapFrames(maps);
    }
  }

  /**
   * Convert an engine-plane coordinate `(x, y)` in yards to client frame F `(mapId, x, y)` using the active map
   * frame table.
   *
   * @param x - Engine-plane X in yards (east).
   * @param y - Engine-plane Y in yards (south).
   * @returns Client frame F point `{ mapId, x, y }`, or `null` before frames are ready or outside every footprint.
   */
  toClientPoint(x: number, y: number): Omit<ClientPoint, "z"> | null {
    if (this.#frameTable === null || this.#engineRuntime === null) {
      return null;
    }
    return this.#engineRuntime.enginePlaneToClient(this.#frameTable, x, y);
  }

  /**
   * Render a route on the route overlay layer, or clear it with `null`, and merge stop letter labels (`A`, `B`, ...)
   * into the labels layer.
   *
   * Before the route layer is registered, stores the input to apply on attach and returns an empty result.
   *
   * @param input - Route overlay input in frame F, or `null` to clear the route and stop labels.
   * @returns Planned sample count, spacing, and skipped leg indices.
   */
  setRoute(input: RouteOverlayInput | null): RouteSetResult {
    this.#pendingRoute = input;
    this.#rebuildStopLabels();
    this.#flushLabels();
    if (this.#routeLayer === null) {
      return EMPTY_ROUTE_SET_RESULT;
    }
    return this.#routeLayer.setRoute(input);
  }

  /**
   * Report whether a non-empty route is currently set on the bridge.
   *
   * @returns `true` when the active route has at least one leg.
   */
  hasRoute(): boolean {
    return this.#pendingRoute !== null && this.#pendingRoute.legs.length > 0;
  }

  /**
   * Highlight a route leg as hovered, or pass `null` to clear hover state.
   *
   * @param index - Zero-based leg index, or `null`.
   */
  setRouteHover(index: number | null): void {
    this.#pendingHoveredRouteLeg = index;
    this.#routeLayer?.setHoveredLeg(index);
  }

  /**
   * Mark a route leg as selected, or pass `null` to clear selection.
   *
   * @param index - Zero-based leg index, or `null`.
   */
  setRouteSelection(index: number | null): void {
    this.#pendingSelectedRouteLeg = index;
    this.#routeLayer?.setSelectedLeg(index);
  }

  /**
   * Fly the camera to frame the bounding box of a drawn route leg.
   *
   * For multi-piece cross-map legs (for example a zeppelin, boat, or crossing across continents), frames only the
   * departure piece instead of zooming into the ocean midpoint between continents.
   *
   * @param index - Zero-based leg index.
   * @param durationMs - Optional flight duration in milliseconds. Defaults to {@link CONTINENT_FLIGHT_MS}.
   * @returns A promise that resolves when the flight completes or immediately when the leg has no bounds.
   */
  async flyToRouteLeg(index: number, durationMs = CONTINENT_FLIGHT_MS): Promise<void> {
    const bounds = this.#focusBoundsForLeg(index);
    if (bounds === null) {
      return;
    }
    const isPoint = bounds.maxX - bounds.minX < 1 && bounds.maxY - bounds.minY < 1;
    const x0 = isPoint ? bounds.minX - POINT_LEG_FOCUS_PAD_YD : bounds.minX;
    const y0 = isPoint ? bounds.minY - POINT_LEG_FOCUS_PAD_YD : bounds.minY;
    const x1 = isPoint ? bounds.maxX + POINT_LEG_FOCUS_PAD_YD : bounds.maxX;
    const y1 = isPoint ? bounds.maxY + POINT_LEG_FOCUS_PAD_YD : bounds.maxY;
    const viewport = {
      width: this.#canvas && this.#canvas.clientWidth > 0 ? this.#canvas.clientWidth : 1280,
      height: this.#canvas && this.#canvas.clientHeight > 0 ? this.#canvas.clientHeight : 720,
    };
    const goal = cameraForRect(
      { x0, y0, x1, y1 },
      viewport,
      ROUTE_LEG_FIT_PADDING_PX,
      WORLD_GRID_SIZE_ADT * ADT_SIZE_YARDS,
    );
    await this.flyTo({ centre: goal.centre, zoom: goal.zoom }, durationMs);
  }

  /**
   * Compute camera-framing bounds for a route leg.
   *
   * Uses the first mapped piece (`pieces[0]`) when a leg spans multiple pieces (cross-continent ride), falling back to
   * `RouteLayer.legBounds(index)` for single-piece legs.
   *
   * @param index - Zero-based leg index.
   * @returns Engine-plane bounding box, or `null` when unavailable.
   */
  #focusBoundsForLeg(index: number): {
    readonly minX: number;
    readonly minY: number;
    readonly maxX: number;
    readonly maxY: number;
  } | null {
    const leg = this.#pendingRoute?.legs[index];
    const table = this.#frameTable;
    const runtime = this.#engineRuntime;
    if (leg !== undefined && leg.pieces.length > 1 && table !== null && runtime !== null) {
      for (const piece of leg.pieces) {
        const frame = table.get(piece.mapId);
        if (frame === null || piece.points.length < 3) {
          continue;
        }
        let minX = Number.POSITIVE_INFINITY;
        let minY = Number.POSITIVE_INFINITY;
        let maxX = Number.NEGATIVE_INFINITY;
        let maxY = Number.NEGATIVE_INFINITY;
        for (let i = 0; i + 2 < piece.points.length; i += 3) {
          const fx = piece.points[i] as number;
          const fy = piece.points[i + 1] as number;
          const plane = runtime.clientToEnginePlane(frame, fx, fy);
          if (plane.x < minX) {
            minX = plane.x;
          }
          if (plane.y < minY) {
            minY = plane.y;
          }
          if (plane.x > maxX) {
            maxX = plane.x;
          }
          if (plane.y > maxY) {
            maxY = plane.y;
          }
        }
        if (Number.isFinite(minX) && Number.isFinite(minY)) {
          return { minX, minY, maxX, maxY };
        }
      }
    }
    return this.#routeLayer?.legBounds(index) ?? null;
  }

  /**
   * Resolve a numeric `featureId` returned by {@link EngineBridge.pick} for the `"route"` layer back to its
   * zero-based leg index.
   *
   * @param featureId - Numeric feature id from {@link PickResult}.
   * @returns Zero-based leg index, or `null` when unknown or before the route layer is ready.
   */
  resolvePickedRouteLeg(featureId: number): number | null {
    return this.#routeLayer?.legForFeature(featureId) ?? null;
  }

  /**
   * Return the route layer's per-mode visual styles for legends and step chips.
   *
   * @returns Style map keyed by {@link RouteMode}, or `null` before the route layer is ready.
   */
  routeStyles(): Readonly<Record<RouteMode, RouteStyle>> | null {
    return this.#routeLayer?.styles ?? null;
  }

  /**
   * Return the walkability layer's ordered legend entries for the options panel.
   *
   * @returns Ordered legend entries, or an empty array before the walkability layer is ready.
   */
  walkabilityLegend(): readonly WalkabilityLegendEntry[] {
    return this.#walkabilityLayer?.legend ?? [];
  }

  /**
   * Return a snapshot of the engine's dotted counters (matching `FpsBadge`).
   *
   * @returns Counter map, or an empty object before the engine is ready.
   */
  counters(): DebugCounters {
    if (!this.#engine) {
      return {};
    }
    return { ...this.#engine.stats().counters };
  }

  /**
   * Probe flush alignment of the active route against the underlying terrain and building surfaces (`?debug=route`).
   *
   * Hides the route layer, waits one frame, picks each probed sample pixel and its right neighbour (`(px + 1, py)`),
   * restores route visibility even when a pick rejects, and returns the summarized {@link RouteFlushReport}.
   *
   * @param max - Maximum number of samples to read from `RouteLayer.probeSamples`. Defaults to `512`.
   * @returns Flush report with per-row gap/excess statistics and per-sample records.
   */
  async probeRouteFlush(max = 512): Promise<RouteFlushReport> {
    const { summarizeFlush } = await import("./route/route-flush");
    const engine = this.#engine;
    const routeLayer = this.#routeLayer;
    if (!engine || !routeLayer) {
      return summarizeFlush([], [], 0);
    }

    const samples = routeLayer.probeSamples(max);
    const wasVisible = this.#routeVisible;
    engine.setLayerVisible("route", false);
    this.#routeVisible = false;
    try {
      await waitOneFrame();
      const picks: (FlushSamplePick | null)[] = [];
      for (const sample of samples) {
        if (sample.kind === "air") {
          picks.push(null);
          continue;
        }
        const center = await engine.pick(sample.x, sample.y);
        const right = center !== null && center.surface !== null ? await engine.pick(sample.x + 1, sample.y) : null;
        picks.push({ center, right });
      }
      return summarizeFlush(samples, picks, engine.camera.state.pitchDeg);
    } finally {
      engine.setLayerVisible("route", wasVisible);
      this.#routeVisible = wasVisible;
    }
  }

  /**
   * Inspect the walkability overlay at device pixel `(pxX, pxY)` (`?debug=walkability`), comparing the picked layer,
   * the raster class drawn into the debug class target, and the expected class from resident `WWLK` data.
   *
   * Reserved raster class codes returned by `debugClassAt` are formatted as `"code:<n>"`.
   *
   * @param pxX - Device-pixel X coordinate.
   * @param pxY - Device-pixel Y coordinate.
   * @returns Picked layer, drawn class string, and expected class string.
   */
  async walkabilityAt(pxX: number, pxY: number): Promise<WalkabilityAtResult> {
    const engine = this.#engine;
    const walkability = this.#walkabilityLayer;
    const runtime = this.#engineRuntime;
    if (!engine || !walkability || !runtime) {
      return { layer: null, drawn: null, expected: null };
    }
    const dpr = typeof window === "undefined" ? 1 : Math.min(window.devicePixelRatio || 1, 2);
    const picked = await this.pick(pxX / dpr, pxY / dpr);
    const code = await walkability.debugClassAt(pxX, pxY);
    let drawn: string | null = null;
    if (code !== null) {
      try {
        drawn = runtime.overlayClassOf(code);
      } catch (error) {
        if (error instanceof RangeError) {
          drawn = `code:${String(code)}`;
        } else {
          throw error;
        }
      }
    }
    const expected =
      picked !== null && picked.surface !== null
        ? walkability.classAt(
            picked.surface.x,
            picked.surface.y,
            picked.layerId === "buildings" ? picked.surface.displayedZ : undefined,
          )
        : null;
    return {
      layer: picked?.layerId ?? null,
      drawn,
      expected,
    };
  }

  /**
   * Highlight a map pin as hovered, or pass `null` to clear hover state.
   *
   * @param id - Pin string id, or `null`.
   */
  setHoveredPin(id: string | null): void {
    this.#pendingHoveredPinId = id;
    this.#iconsLayer?.setHoveredPin(id);
  }

  /**
   * Mark a map pin as selected, or pass `null` to clear selection.
   *
   * @param id - Pin string id, or `null`.
   */
  setSelectedPin(id: string | null): void {
    this.#pendingSelectedPinId = id;
    this.#iconsLayer?.setSelectedPin(id);
  }

  /**
   * Resolve a numeric `featureId` returned by {@link EngineBridge.pick} for the `"icons"` layer back to the pin's
   * string identifier.
   *
   * @param featureId - Numeric feature id from {@link PickResult}.
   * @returns Pin string id, or `null` when unknown.
   */
  resolvePickedPinId(featureId: number): string | null {
    return this.#iconsLayer?.pinIdForFeature(featureId) ?? null;
  }

  /**
   * Stop the statistics timer, release the engine and drop every listener. The bridge cannot be used afterwards.
   */
  dispose(): void {
    if (this.#statsTimer !== null) {
      globalThis.clearInterval(this.#statsTimer);
      this.#statsTimer = null;
    }
    this.#cameraThrottler.dispose();
    this.#engine?.dispose();
    this.#engine = null;
    this.#engineRuntime = null;
    this.#canvas = null;
    this.#waterLayer = null;
    this.#walkabilityLayer = null;
    this.#routeLayer = null;
    this.#iconsLayer = null;
    this.#labelsLayer = null;
    this.#frameTable = null;
    this.#attaching = null;
    this.#listeners.clear();
  }

  /**
   * Build the engine: load the module, wait for the device, create the engine, register all layers, replay pending
   * state, and start the statistics timer.
   *
   * @param canvas - The canvas the engine draws into.
   * @param assets - Asset location, version, and layer configuration.
   * @param reducedMotion - Initial reduced-motion state.
   * @param initialVisibility - Optional initial visibility flags applied before the first frame.
   * @param debug - Optional overlay debug flags parsed from the page URL at boot.
   * @returns A promise that resolves when the engine is ready.
   * @throws EngineBridgeError when the engine chunk is unavailable. Engine errors pass through.
   */
  async #create(
    canvas: HTMLCanvasElement,
    assets: AssetSource,
    reducedMotion: boolean,
    initialVisibility?: InitialLayerVisibility,
    debug?: LayerDebugFlags,
  ): Promise<void> {
    const started = performance.now();
    if (!this.#engineModule) {
      throw new EngineBridgeError("webgpu-unavailable", "navigator.gpu is not present");
    }
    const engineModule = await this.#engineModule;
    const device = await this.device;
    const engine = await engineModule.createEngine(
      {
        canvas,
        assets: { baseUrl: assets.baseUrl, version: assets.version },
        clock: { reducedMotion },
        ...(debug?.route ? { logLevel: "debug" as const } : {}),
        events: (event: EngineEvent) => {
          this.#onEngineEvent(event);
        },
      },
      device,
    );
    const interactive = registerLayers(engine, engineModule, assets, initialVisibility, debug);
    this.#engine = engine;
    this.#engineRuntime = engineModule;
    this.#canvas = canvas;
    this.#routeVisible = initialVisibility?.route ?? true;
    this.#waterLayer = interactive.water;
    this.#walkabilityLayer = interactive.walkability;
    this.#routeLayer = interactive.route;
    this.#iconsLayer = interactive.icons;
    this.#labelsLayer = interactive.labels;
    if (this.#pendingWaterAnimated !== null) {
      this.#waterLayer.setAnimated(this.#pendingWaterAnimated);
    }
    if (this.#pendingMaps !== null) {
      this.#applyMapFrames(this.#pendingMaps);
    }
    if (this.#pendingRoute !== null) {
      this.#routeLayer.setRoute(this.#pendingRoute);
      this.#rebuildStopLabels();
    }
    if (this.#pendingHoveredRouteLeg !== null) {
      this.#routeLayer.setHoveredLeg(this.#pendingHoveredRouteLeg);
    }
    if (this.#pendingSelectedRouteLeg !== null) {
      this.#routeLayer.setSelectedLeg(this.#pendingSelectedRouteLeg);
    }
    if (this.#pendingPins !== null) {
      this.#iconsLayer.setPins(this.#pendingPins);
    }
    if (this.#pendingLabels !== null || this.#routeStopLabels.length > 0) {
      this.#flushLabels();
    }
    if (this.#pendingHoveredPinId !== null) {
      this.#iconsLayer.setHoveredPin(this.#pendingHoveredPinId);
    }
    if (this.#pendingSelectedPinId !== null) {
      this.#iconsLayer.setSelectedPin(this.#pendingSelectedPinId);
    }
    this.#statsTimer = globalThis.setInterval(() => {
      this.#sampleStats();
    }, STATS_INTERVAL_MS);
    queueMicrotask(() => {
      this.#sampleStats();
    });
    log.info("engine created", { durationMs: Math.round(performance.now() - started) });
    this.#emit({ type: "ready" });
  }

  /**
   * Filter `MapDto` rows into valid {@link MapFrame} entries, construct a {@link MapFrameTable}, and forward it to
   * both overlay layers. Invalid tables are logged and replaced with an empty table.
   *
   * @param maps - Map records from `GET /api/maps`.
   */
  #applyMapFrames(maps: readonly MapDto[]): void {
    const runtime = this.#engineRuntime;
    if (runtime === null) {
      return;
    }
    const frames: MapFrame[] = [];
    for (const map of maps) {
      const hasPlacement =
        map.worldX !== null &&
        map.worldY !== null &&
        map.adtMinX !== null &&
        map.adtMaxX !== null &&
        map.adtMinY !== null &&
        map.adtMaxY !== null;
      if (!hasPlacement) {
        continue;
      }
      if (map.displayBaselineZYards === null) {
        if (!this.#loggedMissingBaselineMaps.has(map.id)) {
          this.#loggedMissingBaselineMaps.add(map.id);
          log.warn("route.frame.missing", { map_id: map.id, reason: "no_baseline" });
        }
        continue;
      }
      frames.push({
        mapId: map.id,
        worldX: map.worldX,
        worldY: map.worldY,
        footprint: {
          minX: map.adtMinX,
          maxX: map.adtMaxX,
          minY: map.adtMinY,
          maxY: map.adtMaxY,
        },
        displayBaselineZ: map.displayBaselineZYards,
      });
    }

    let table: MapFrameTable;
    try {
      table = new runtime.MapFrameTable(frames);
    } catch (error) {
      log.warn("route.frame.invalid", { err: error });
      table = new runtime.MapFrameTable([]);
    }

    this.#frameTable = table;
    this.#walkabilityLayer?.setMapFrames(table);
    this.#routeLayer?.setMapFrames(table);
    if (this.#pendingRoute !== null) {
      this.#rebuildStopLabels();
      this.#flushLabels();
    }
  }

  /**
   * Recompute stop letter labels (`A`, `B`, ..., id `route-stop-<i>`) from `#pendingRoute` and `#frameTable`.
   */
  #rebuildStopLabels(): void {
    const route = this.#pendingRoute;
    const table = this.#frameTable;
    const runtime = this.#engineRuntime;
    if (route === null || table === null || runtime === null) {
      this.#routeStopLabels = [];
      return;
    }
    const labels: MapLabel[] = [];
    for (let i = 0; i < route.stops.length; i += 1) {
      const stop = route.stops[i];
      if (stop === undefined) {
        continue;
      }
      const frame = table.get(stop.mapId);
      if (frame === null) {
        continue;
      }
      try {
        const plane = runtime.clientToEnginePlane(frame, stop.snapped.x, stop.snapped.y);
        const z = runtime.clientZToEngineZ(frame, stop.snapped.z);
        labels.push({
          id: `route-stop-${i}`,
          text: String.fromCharCode(65 + i),
          x: plane.x,
          y: plane.y,
          z,
          priority: ROUTE_STOP_LABEL_PRIORITY,
          minZoom: 0,
        });
      } catch {
        // Non-finite stop coordinate is skipped; the route layer validates and reports route input errors.
      }
    }
    this.#routeStopLabels = labels;
  }

  /**
   * Push the merged user map labels and active route stop labels to the labels layer.
   */
  #flushLabels(): void {
    const merged =
      this.#routeStopLabels.length === 0 ? this.#userLabels : [...this.#userLabels, ...this.#routeStopLabels];
    this.#pendingLabels = merged;
    this.#labelsLayer?.setLabels(merged);
  }

  /**
   * Translate an engine event into a bridge event.
   *
   * @param event - The event the engine emitted.
   */
  #onEngineEvent(event: EngineEvent): void {
    switch (event.type) {
      case "camera-changed":
        this.#cameraThrottler.push(event.camera);
        return;
      case "budget-exceeded":
        log.debug("frame budget exceeded", { budget: event.budget, used: event.used });
        this.#emit({ type: "budget-exceeded", budget: event.budget, used: event.used });
        return;
      case "device-lost":
        log.error("GPU device lost", { code: "device-lost" });
        this.#emit({ type: "device-lost" });
        return;
      case "device-restored":
        log.info("GPU device restored");
        this.#emit({ type: "device-restored" });
        return;
      case "error":
        log.error("engine error", { code: errorCode(event.error) });
        this.#emit({ type: "error", code: errorCode(event.error) });
        return;
      case "ready":
        return;
    }
  }

  /**
   * Send the statistics once per interval. Runs only while the page is visible. It uses a timer, not
   * `requestAnimationFrame`, so it never keeps the engine's frame loop awake (spec A4).
   */
  #sampleStats(): void {
    const isHidden = typeof document !== "undefined" && document.visibilityState !== "visible";
    if (isHidden || !this.#engine) {
      return;
    }
    this.#emit({ type: "stats", stats: toUiStats(this.#engine.stats()) });
  }

  /**
   * Return the engine for a command, or log a warning when it does not exist yet. A command sent too early is never
   * dropped silently.
   *
   * @param command - Name of the command, for the log.
   * @returns The engine, or `null` when it is not attached.
   */
  #requireEngine(command: string): Engine | null {
    if (!this.#engine) {
      log.warn("engine command before the engine is ready", { command });
    }
    return this.#engine;
  }

  /**
   * Send an event to every listener. A throwing listener is logged and does not stop the others.
   *
   * @param event - The event to send.
   */
  #emit(event: BridgeEvent): void {
    for (const listener of this.#listeners) {
      try {
        listener(event);
      } catch (error) {
        log.error("bridge listener failed", { err: error, event: event.type });
      }
    }
  }
}
