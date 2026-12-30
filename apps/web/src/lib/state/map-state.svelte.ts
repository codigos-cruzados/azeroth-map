import type { LayerName } from "@wowmap/api-client";
import type { BridgeEvent, CameraState, PickResult, UiStats } from "../engine-bridge";
import { log } from "../log";
import { systemPrefersReducedMotion } from "../motion";
import type { PendingRouteStop } from "../route/route-inbox";
import type { ViewKey } from "../world-view";

/** localStorage key of the options the person changed. */
const OPTIONS_STORAGE_KEY = "wowmap.options";

/** Interface complexity mode controlling progressive disclosure of technical and GIS/dev controls. */
export type UiMode = "simple" | "power";

/** Persisted boolean option keys stored in `localStorage`. */
export type PersistedBooleanOptionKey =
  | "water"
  | "waterAnimation"
  | "buildings"
  | "trees"
  | "services"
  | "flights"
  | "transport"
  | "labels"
  | "grid"
  | "walkability"
  | "fps";

/**
 * Options of the map and the interface. The persisted ones are saved in localStorage; `loadingChunks` is session-only.
 */
export interface MapOptions {
  /** Show the water layer. */
  water: boolean;
  /** Animate procedural water shaders (automatically frozen under reduced motion). */
  waterAnimation: boolean;
  /** Show the 3D buildings layer (spec U8). */
  buildings: boolean;
  /** Show the trees and foliage impostors layer. */
  trees: boolean;
  /** Show city and town service pins (vendors, innkeepers, trainers, etc.). */
  services: boolean;
  /** Show flight master pins. */
  flights: boolean;
  /** Show transport pins (boats, zeppelins, trams, portals). */
  transport: boolean;
  /** Show MSDF map labels. */
  labels: boolean;
  /** Show the coordinate grid overlay. */
  grid: boolean;
  /** Show the walkability overlay. Hidden by default. */
  walkability: boolean;
  /** Show the FPS badge. */
  fps: boolean;
  /**
   * Show the loading-chunks overlay (spec O2). Off at every launch in every build. It is not read from or written to
   * storage, so a session change never carries over to the next launch.
   */
  loadingChunks: boolean;
  /** Reduced-motion override. `null` follows the system preference (spec U7). */
  reducedMotion: boolean | null;
  /** Interface mode: `"simple"` for quick lookup and A-to-B routing, `"power"` for full controls and diagnostics. */
  uiMode: UiMode;
}

/** Target currently shown in the click-to-inspect card. */
export type InspectedTarget =
  | {
      readonly kind: "pin";
      readonly pinId: string;
      readonly label: string;
      readonly sublabel: string | null;
      readonly layer: LayerName;
      readonly serviceKind: string | null;
      readonly faction: string | null;
      readonly worldX: number;
      readonly worldY: number;
    }
  | {
      readonly kind: "building";
      readonly featureId: number;
      readonly worldX: number;
      readonly worldY: number;
    }
  | {
      readonly kind: "terrain";
      readonly worldX: number;
      readonly worldY: number;
    };

/**
 * Options of a fresh install, and of every launch for the session-only options.
 *
 * @returns Default persisted and session-only map options.
 */
export function defaultOptions(): MapOptions {
  return {
    water: true,
    waterAnimation: true,
    buildings: true,
    trees: true,
    services: true,
    flights: true,
    transport: true,
    labels: true,
    grid: false,
    walkability: false,
    fps: false,
    loadingChunks: false,
    reducedMotion: null,
    uiMode: "simple",
  };
}

/**
 * Read the stored options. Unknown or mistyped fields fall back to their defaults. `loadingChunks` is never read from
 * storage: it is always the default.
 *
 * @returns The stored options merged over the defaults.
 */
export function readOptions(): MapOptions {
  const defaults = defaultOptions();
  try {
    const raw = localStorage.getItem(OPTIONS_STORAGE_KEY);
    if (!raw) {
      return defaults;
    }
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null) {
      return defaults;
    }
    const stored = parsed as Partial<Record<keyof MapOptions, unknown>>;
    const flag = (key: PersistedBooleanOptionKey): boolean => {
      const value = stored[key];
      return typeof value === "boolean" ? value : defaults[key];
    };
    const reduced = stored.reducedMotion;
    const storedMode = stored.uiMode;
    const uiMode: UiMode = storedMode === "power" || storedMode === "simple" ? storedMode : defaults.uiMode;
    return {
      water: flag("water"),
      waterAnimation: flag("waterAnimation"),
      buildings: flag("buildings"),
      trees: flag("trees"),
      services: flag("services"),
      flights: flag("flights"),
      transport: flag("transport"),
      labels: flag("labels"),
      grid: flag("grid"),
      walkability: flag("walkability"),
      fps: flag("fps"),
      loadingChunks: defaults.loadingChunks,
      reducedMotion: typeof reduced === "boolean" ? reduced : null,
      uiMode,
    };
  } catch (error) {
    log.warn("could not read the stored options", { err: error });
    return defaults;
  }
}

/**
 * Save the persisted options. `loadingChunks` is left out on purpose. A failure is logged and the options keep working for
 * this session.
 *
 * @param options - The options to store. Only the persisted fields are written.
 */
export function writeOptions(options: MapOptions): void {
  const persisted = {
    water: options.water,
    waterAnimation: options.waterAnimation,
    buildings: options.buildings,
    trees: options.trees,
    services: options.services,
    flights: options.flights,
    transport: options.transport,
    labels: options.labels,
    grid: options.grid,
    walkability: options.walkability,
    fps: options.fps,
    reducedMotion: options.reducedMotion,
    uiMode: options.uiMode,
  };
  try {
    localStorage.setItem(OPTIONS_STORAGE_KEY, JSON.stringify(persisted));
  } catch (error) {
    log.warn("could not persist the options", { err: error });
  }
}

/** Where the engine is in its life. */
export type EnginePhase = "starting" | "ready" | "failed";

/**
 * Checks whether two camera poses have identical scalar fields.
 *
 * @param a - Existing camera pose.
 * @param b - Incoming camera pose.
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
 * Checks whether two UI statistics snapshots are identical.
 *
 * @param a - Existing UI statistics.
 * @param b - Incoming UI statistics.
 * @returns `true` when every field matches.
 */
function sameUiStats(a: UiStats, b: UiStats): boolean {
  const sameScalars = a.fps === b.fps && a.pendingUploads === b.pendingUploads;
  if (!sameScalars) {
    return false;
  }
  const namesA = Object.keys(a.counters);
  const hasSameKeyCount = namesA.length === Object.keys(b.counters).length;
  if (!hasSameKeyCount) {
    return false;
  }
  return namesA.every((name) => Object.hasOwn(b.counters, name) && a.counters[name] === b.counters[name]);
}

/**
 * Reactive UI state of the map page. Engine state arrives as {@link BridgeEvent}s and is copied here. The UI never
 * mutates engine objects.
 */
export class MapUiState {
  /** Options. The persisted ones are saved on every change. */
  options = $state<MapOptions>(readOptions());

  /** The selected view: the whole world or one continent. */
  view = $state<ViewKey>("world");

  /** 2.5D (true, pitch 52 degrees) or 2D (false, pitch 0). */
  tilted = $state(false);

  /** The system reduced-motion preference. Updated by the App when the preference changes. */
  systemReducedMotion = $state(systemPrefersReducedMotion());

  /** Engine phase. `failed` is set for WebGPU, device and engine errors. */
  enginePhase = $state<EnginePhase>("starting");

  /** Error code of the last engine failure, or `null`. The UI maps it to a translated message. */
  engineErrorCode = $state<string | null>(null);

  /** `true` while the GPU device is lost and being restored. */
  deviceLost = $state(false);

  /** Latest camera pose reported by the engine through the bridge. Stored raw because poses are replaced wholesale. */
  camera = $state.raw<CameraState | null>(null);

  /** Latest statistics reported by the bridge. Stored raw because snapshots are replaced wholesale. */
  stats = $state.raw<UiStats | null>(null);

  /** Currently inspected pin, building, or terrain coordinate shown in the inspect card. */
  inspected = $state.raw<InspectedTarget | null>(null);

  /** Currently hovered map pin id, or `null`. */
  hoveredPinId = $state.raw<string | null>(null);

  /** Currently selected map pin id, or `null`. */
  selectedPinId = $state.raw<string | null>(null);

  /** Whether the route planner panel is open (restored at boot from `wowmap.route`). */
  routeOpen = $state(false);

  /** Active route map-pick callback; while set, canvas clicks (< 5 px drag) deliver their pick here instead of inspecting. */
  routePick = $state.raw<((pick: PickResult) => void) | null>(null);

  /** Zero-based index of the currently hovered route leg, or `null`. */
  hoveredRouteLeg = $state.raw<number | null>(null);

  /** Route leg click handler registered by the mounted route panel, or `null`. */
  routeSelectLeg = $state.raw<((leg: number) => void) | null>(null);

  /** Live stop receiver registered by the mounted route store, or `null`. */
  routeAddStop = $state.raw<((stop: PendingRouteStop) => void) | null>(null);

  /** Stops queued by the shell before the route panel has mounted. */
  routePendingStops = $state.raw<readonly PendingRouteStop[]>([]);

  /** Current number of stops in the route planner (`0..8`). */
  routeStopCount = $state(0);

  /**
   * Whether motion is reduced: the person's override when set, otherwise the system preference.
   *
   * @returns `true` when animations must be reduced.
   */
  get reducedMotion(): boolean {
    return this.options.reducedMotion ?? this.systemReducedMotion;
  }

  /**
   * Whether the bridge is still loading the map, so the bottom loading pill shows.
   *
   * @returns `true` while the engine is starting or uploads are waiting.
   */
  get loading(): boolean {
    return this.enginePhase === "starting" || (this.stats?.pendingUploads ?? 0) > 0;
  }

  /**
   * Change one option and persist the persisted ones.
   *
   * @param key - The option to change.
   * @param value - The new value.
   */
  setOption<K extends keyof MapOptions>(key: K, value: MapOptions[K]): void {
    this.options = { ...this.options, [key]: value };
    writeOptions(this.options);
  }

  /** Restore the default options and persist them. */
  resetOptions(): void {
    this.options = defaultOptions();
    writeOptions(this.options);
  }

  /**
   * Copy a bridge event into the UI state.
   *
   * @param event - The event from {@link EngineBridge}.
   */
  apply(event: BridgeEvent): void {
    switch (event.type) {
      case "ready":
        this.enginePhase = "ready";
        this.engineErrorCode = null;
        return;
      case "stats":
        if (this.stats !== null && sameUiStats(this.stats, event.stats)) {
          return;
        }
        this.stats = event.stats;
        return;
      case "camera-changed":
        if (this.camera !== null && sameCameraPose(this.camera, event.camera)) {
          return;
        }
        this.camera = event.camera;
        return;
      case "budget-exceeded":
        // Informational: the engine moves the work to the next frame. The bridge logs it.
        return;
      case "device-lost":
        this.deviceLost = true;
        return;
      case "device-restored":
        this.deviceLost = false;
        return;
      case "error":
        this.enginePhase = "failed";
        this.engineErrorCode = event.code;
        return;
    }
  }

  /**
   * Mark the engine as failed before it was created (for example when WebGPU is missing).
   *
   * @param code - Error code of the failure.
   */
  markFailed(code: string): void {
    this.enginePhase = "failed";
    this.engineErrorCode = code;
  }
}
