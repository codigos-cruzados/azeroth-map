import { afterEach, describe, expect, it, vi } from "vitest";
import type { MapDto } from "@wowmap/api-client";
import {
  MapFrameTable,
  clientToEnginePlane,
  clientZToEngineZ,
  enginePlaneToClient,
  overlayClassOf,
  type BuildingsLayer,
  type Engine,
  type EngineStats,
  type GpuDeviceHandle,
  type GridLayer,
  type IconsLayer,
  type ImageryLayer,
  type LabelsLayer,
  type Layer,
  type LoadingChunksLayer,
  type MapLabel,
  type RouteLayer,
  type RouteMode,
  type RouteOverlayInput,
  type RouteSetResult,
  type RouteStyle,
  type TerrainLayer,
  type WalkabilityLayer,
  type WalkabilityLegendEntry,
  type WaterLayer,
} from "@wowmap/engine";
import {
  CLICK_DRAG_THRESHOLD_PX,
  DEFAULT_IMAGERY_TILE_FORMAT,
  DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS,
  EngineBridge,
  EngineBridgeError,
  errorCode,
  isClickWithinDragThreshold,
  readDebugFlags,
  registerLayers,
  registerPhaseALayers,
  toCameraPose,
  toCounterAttributes,
  toUiStats,
  type EngineLayerFactories,
  type PhaseALayerFactories,
} from "./engine-bridge";
import { MapUiState, defaultOptions, readOptions, writeOptions } from "./state/map-state.svelte";

/**
 * Create a minimal fake {@link Layer} with the given id.
 *
 * @param id - Unique layer id.
 * @returns A stub layer object.
 */
function stubLayer(id: string): Layer {
  return {
    id,
    init: () => Promise.resolve(),
    update: () => ({ needsFrame: false, activeAnimation: false }),
    encode: () => undefined,
    dispose: () => undefined,
  };
}

/**
 * Create a fake {@link Engine} and fake Phase A layer factories to inspect registration and visibility wiring.
 *
 * @returns Spies for engine methods and layer factories.
 */
function createFakeRegistrationRig(): {
  readonly engine: Engine;
  readonly addedLayers: Layer[];
  readonly setLayerVisible: ReturnType<typeof vi.fn>;
  readonly factories: PhaseALayerFactories;
  readonly createImageryLayer: ReturnType<typeof vi.fn>;
  readonly createTerrainLayer: ReturnType<typeof vi.fn>;
  readonly createGridLayer: ReturnType<typeof vi.fn>;
  readonly createLoadingChunksLayer: ReturnType<typeof vi.fn>;
  readonly imageryAtlas: ImageryLayer["atlas"];
  readonly imageryChunks: ImageryLayer["chunks"];
  readonly terrainChunks: TerrainLayer["chunks"];
  readonly terrainSurface: TerrainLayer["surface"];
  readonly addLayer: ReturnType<typeof vi.fn>;
} {
  const addedLayers: Layer[] = [];
  const setLayerVisible = vi.fn();
  const imageryAtlas: ImageryLayer["atlas"] = {
    textureId: "imagery/atlas",
    resolve: () => null,
  };
  const imageryChunks: ImageryLayer["chunks"] = {
    revision: 0,
    snapshot: () => [],
  };
  const terrainChunks: TerrainLayer["chunks"] = {
    revision: 0,
    snapshot: () => [],
  };

  const terrainSurface: TerrainLayer["surface"] = {
    revision: 0,
    batch: () => null,
  };
  const imageryLayer: ImageryLayer = { ...stubLayer("imagery"), atlas: imageryAtlas, chunks: imageryChunks };
  const terrainLayer: TerrainLayer = { ...stubLayer("terrain"), chunks: terrainChunks, surface: terrainSurface };
  const gridLayer: GridLayer = stubLayer("grid");
  const loadingChunksLayer: LoadingChunksLayer = stubLayer("loading-chunks");

  const createImageryLayer = vi.fn(() => imageryLayer);
  const createTerrainLayer = vi.fn(() => terrainLayer);
  const createGridLayer = vi.fn(() => gridLayer);
  const createLoadingChunksLayer = vi.fn(() => loadingChunksLayer);

  const addLayer = vi.fn((layer: Layer) => {
    addedLayers.push(layer);
  });
  const engine = {
    addLayer,
    setLayerVisible,
  } as unknown as Engine;

  const factories: PhaseALayerFactories = {
    createImageryLayer,
    createTerrainLayer,
    createGridLayer,
    createLoadingChunksLayer,
  };

  return {
    engine,
    addedLayers,
    setLayerVisible,
    factories,
    createImageryLayer,
    createTerrainLayer,
    createGridLayer,
    createLoadingChunksLayer,
    imageryAtlas,
    imageryChunks,
    terrainChunks,
    terrainSurface,
    addLayer,
  };
}

describe("EngineBridge Phase A layer wiring", () => {
  it("registers imagery, terrain, grid, and loading-chunks in dependency order with defaults", () => {
    const rig = createFakeRegistrationRig();

    registerPhaseALayers(rig.engine, rig.factories, { baseUrl: "", version: 1700000000000 });

    expect(rig.addedLayers.map((layer) => layer.id)).toEqual(["imagery", "terrain", "grid", "loading-chunks"]);
    expect(rig.createImageryLayer).toHaveBeenCalledWith({
      tileFormat: DEFAULT_IMAGERY_TILE_FORMAT,
      assetVersion: 1700000000000,
      heightRangeYards: DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS,
    });
    expect(rig.createTerrainLayer).toHaveBeenCalledWith({
      assetVersion: 1700000000000,
      imagery: rig.imageryAtlas,
      heightRangeYards: DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS,
    });
    expect(rig.createGridLayer).toHaveBeenCalledTimes(1);
    expect(rig.createLoadingChunksLayer).toHaveBeenCalledWith({
      sources: [rig.imageryChunks, rig.terrainChunks],
    });
    expect(rig.setLayerVisible).not.toHaveBeenCalled();
  });

  it("forwards custom tile format, terrain height bounds, and initial layer visibility", () => {
    const rig = createFakeRegistrationRig();

    registerPhaseALayers(
      rig.engine,
      rig.factories,
      {
        baseUrl: "https://tiles.local",
        version: 99,
        tileFormat: "ktx2",
        terrainHeightRangeYards: { min: -200, max: 900 },
      },
      { grid: false, loadingChunks: true, terrain: true, imagery: true },
    );

    expect(rig.createImageryLayer).toHaveBeenCalledWith({
      tileFormat: "ktx2",
      assetVersion: 99,
      heightRangeYards: { min: -200, max: 900 },
    });
    expect(rig.createTerrainLayer).toHaveBeenCalledWith({
      assetVersion: 99,
      imagery: rig.imageryAtlas,
      heightRangeYards: { min: -200, max: 900 },
    });
    expect(rig.setLayerVisible).toHaveBeenCalledWith("imagery", true);
    expect(rig.setLayerVisible).toHaveBeenCalledWith("terrain", true);
    expect(rig.setLayerVisible).toHaveBeenCalledWith("grid", false);
    expect(rig.setLayerVisible).toHaveBeenCalledWith("loading-chunks", true);
  });

  it("maps engine stats and view goals cleanly", () => {
    const stats = {
      frameTime: { avgMs: 8, p5Ms: 6, maxMs: 12, fps: 120 },
      uploadQueueLength: {
        imagery: 3,
        dem: 2,
        "building-texture": 0,
        "foliage-page": 0,
        "instance-buffer": 1,
        "near-mesh": 0,
        "glyph-atlas": 0,
        "icon-atlas": 0,
        "id-buffer": 0,
        walkability: 0,
      },
      counters: { "route.legs": 9 },
    } as unknown as EngineStats;

    expect(toUiStats(stats)).toEqual({ fps: 120, pendingUploads: 6, counters: { "route.legs": 9 } });
    expect(toCameraPose({ centre: [100, 200], zoom: 5 })).toEqual({ centerX: 100, centerY: 200, zoom: 5 });
    expect(toCameraPose({ bearingDeg: 45 })).toEqual({ bearingDeg: 45 });
  });

  it("maps counters to data attributes with the dotted name verbatim", () => {
    expect(toCounterAttributes({ "route.legs": 9 })).toEqual({ "data-route.legs": "9" });
    expect(toCounterAttributes({})).toEqual({});
    expect(toCounterAttributes({ "walkability.cells": 0, "route.length": 12.5 })).toEqual({
      "data-walkability.cells": "0",
      "data-route.length": "12.5",
    });
  });

  it("rejects with webgpu-unavailable when navigator.gpu is absent", async () => {
    const bridge = EngineBridge.prepare();
    await expect(bridge.device).rejects.toBeInstanceOf(EngineBridgeError);
    await expect(bridge.device).rejects.toMatchObject({ code: "webgpu-unavailable" });
    expect(errorCode(new EngineBridgeError("device-lost", "lost"))).toBe("device-lost");
    expect(errorCode(new Error("boom"))).toBe("unknown");
    await expect(bridge.pick(10, 20)).resolves.toBeNull();
    expect(bridge.resolvePickedPinId(1)).toBeNull();
    bridge.dispose();
  });

  it("registers all layers in order: buildings, walkability, route, icons, labels last, and forwards debug flags", () => {
    const rig = createFakeRegistrationRig();
    const waterLayer: WaterLayer = { ...stubLayer("water"), setAnimated: vi.fn() };
    const buildingsLayer: BuildingsLayer = {
      ...stubLayer("buildings"),
      indexLoaded: false,
      depthSource: { encodeDebugDepth: vi.fn() },
    };
    const walkabilityLayer: WalkabilityLayer = {
      ...stubLayer("walkability"),
      setMapFrames: vi.fn(),
      legend: [{ key: "walkable", colour: "#34C759", pattern: "solid" }],
      classAt: vi.fn(() => null),
      debugClassAt: vi.fn(() => Promise.resolve(null)),
    };
    const routeLayer: RouteLayer = {
      ...stubLayer("route"),
      setMapFrames: vi.fn(),
      setRoute: vi.fn(() => ({ samples: 0, spacingYd: 0, skippedLegs: [] })),
      setHoveredLeg: vi.fn(),
      setSelectedLeg: vi.fn(),
      legForFeature: vi.fn(() => null),
      legBounds: vi.fn(() => null),
      styles: {} as Readonly<Record<RouteMode, RouteStyle>>,
      probeSamples: vi.fn(() => []),
    };
    const iconsLayer: IconsLayer = {
      ...stubLayer("icons"),
      setPins: vi.fn(),
      setHoveredPin: vi.fn(),
      setSelectedPin: vi.fn(),
      pinIdForFeature: vi.fn((id: number) => (id === 42 ? "services:0:100" : null)),
    };
    const labelsLayer: LabelsLayer = { ...stubLayer("labels"), setLabels: vi.fn() };

    const createWaterLayer = vi.fn(() => waterLayer);
    const createBuildingsLayer = vi.fn(() => buildingsLayer);
    const createWalkabilityLayer = vi.fn(() => walkabilityLayer);
    const createRouteLayer = vi.fn(() => routeLayer);
    const createIconsLayer = vi.fn(() => iconsLayer);
    const createLabelsLayer = vi.fn(() => labelsLayer);

    const factories: EngineLayerFactories = {
      ...rig.factories,
      createWaterLayer,
      createBuildingsLayer,
      createWalkabilityLayer,
      createRouteLayer,
      createIconsLayer,
      createLabelsLayer,
    };

    const handles = registerLayers(
      rig.engine,
      factories,
      { baseUrl: "", version: 42 },
      { water: true, waterAnimated: false, buildings: true, icons: true, labels: false, grid: false },
      { walkability: true, route: true },
    );

    expect(rig.addedLayers.map((layer) => layer.id)).toEqual([
      "water",
      "imagery",
      "terrain",
      "buildings",
      "walkability",
      "route",
      "icons",
      "labels",
      "grid",
      "loading-chunks",
    ]);
    expect(createWaterLayer).toHaveBeenCalledWith({ assetVersion: 42, animated: false });
    expect(createBuildingsLayer).toHaveBeenCalledWith({ assetVersion: 42 });
    expect(createWalkabilityLayer).toHaveBeenCalledWith({
      terrain: rig.terrainSurface,
      tilesBaseUrl: "/tiles",
      heightRangeYards: DEFAULT_TERRAIN_HEIGHT_RANGE_YARDS,
      debugClassTarget: true,
      debugDepthSource: buildingsLayer.depthSource,
    });
    expect(createRouteLayer).toHaveBeenCalledWith({
      terrain: rig.terrainSurface,
      tilesBaseUrl: "/tiles",
      debugProbe: true,
    });
    expect(createIconsLayer).toHaveBeenCalledWith({ assetVersion: 42 });
    expect(createLabelsLayer).toHaveBeenCalledWith({ assetVersion: 42 });
    expect(rig.setLayerVisible).toHaveBeenCalledWith("water", true);
    expect(rig.setLayerVisible).toHaveBeenCalledWith("buildings", true);
    expect(rig.setLayerVisible).toHaveBeenCalledWith("walkability", false);
    expect(rig.setLayerVisible).toHaveBeenCalledWith("icons", true);
    expect(rig.setLayerVisible).toHaveBeenCalledWith("labels", false);
    expect(rig.setLayerVisible).toHaveBeenCalledWith("grid", false);
    expect(handles.water).toBe(waterLayer);
    expect(handles.walkability).toBe(walkabilityLayer);
    expect(handles.route).toBe(routeLayer);
    expect(handles.icons).toBe(iconsLayer);
    expect(handles.labels).toBe(labelsLayer);
    expect(handles.icons.pinIdForFeature(42)).toBe("services:0:100");
  });
});

/**
 * Build a synthetic {@link MapDto} for frame table tests (ids 9001, 9002, ...).
 *
 * @param overrides - Fields overriding the default synthetic map.
 * @returns Synthetic {@link MapDto}.
 */
function makeSyntheticMap(overrides: Partial<MapDto> = {}): MapDto {
  return {
    id: 9001,
    internalName: "SyntheticContinentA",
    build: "1.12.1",
    minZoom: 0,
    maxZoom: 8,
    tileSize: 512,
    adtMinX: 10,
    adtMaxX: 15,
    adtMinY: 10,
    adtMaxY: 15,
    worldX: 0,
    worldY: 0,
    displayBaselineZYards: 120,
    importedAt: "2026-01-01T00:00:00.000Z",
    ...overrides,
  };
}

/**
 * Build a fake `@wowmap/engine` module and attached {@link EngineBridge} for bridge contract tests.
 *
 * @returns Attached bridge, fake layers, spies, and label observer.
 */
async function createAttachedBridgeRig(): Promise<{
  readonly bridge: EngineBridge;
  readonly engine: Engine;
  readonly flyTo: ReturnType<typeof vi.fn>;
  readonly setLayerVisible: ReturnType<typeof vi.fn>;
  readonly walkabilitySetMapFrames: ReturnType<typeof vi.fn>;
  readonly routeSetMapFrames: ReturnType<typeof vi.fn>;
  readonly routeSetRoute: ReturnType<typeof vi.fn>;
  readonly routeSetHoveredLeg: ReturnType<typeof vi.fn>;
  readonly routeSetSelectedLeg: ReturnType<typeof vi.fn>;
  readonly walkabilityLayer: WalkabilityLayer;
  readonly routeLayer: RouteLayer;
  readonly labelsLayer: LabelsLayer;
  readonly legend: readonly WalkabilityLegendEntry[];
  readonly styles: Readonly<Record<RouteMode, RouteStyle>>;
  readonly lastLabels: () => readonly MapLabel[];
}> {
  const rig = createFakeRegistrationRig();
  const flyTo = vi.fn(() => Promise.resolve());
  const legend: readonly WalkabilityLegendEntry[] = [
    { key: "walkable", colour: "#34C759", pattern: "solid" },
    { key: "swim", colour: "#2F80ED", pattern: "solid" },
  ];
  const styles = {
    walk: { geometryKind: "ground", colour: "#22C55E", widthPx: 4, ringPx: null, pattern: "solid" },
  } as unknown as Readonly<Record<RouteMode, RouteStyle>>;

  let latestLabels: readonly MapLabel[] = [];
  const waterLayer: WaterLayer = { ...stubLayer("water"), setAnimated: vi.fn() };
  const buildingsLayer: BuildingsLayer = {
    ...stubLayer("buildings"),
    indexLoaded: false,
    depthSource: { encodeDebugDepth: vi.fn() },
  };
  const walkabilitySetMapFrames = vi.fn();
  const walkabilityLayer: WalkabilityLayer = {
    ...stubLayer("walkability"),
    setMapFrames: walkabilitySetMapFrames,
    legend,
    classAt: vi.fn(() => null),
    debugClassAt: vi.fn(() => Promise.resolve(null)),
  };
  const routeSetMapFrames = vi.fn();
  const routeSetRoute = vi.fn((input: RouteOverlayInput | null): RouteSetResult =>
    input === null ? { samples: 0, spacingYd: 0, skippedLegs: [] } : { samples: 42, spacingYd: 4, skippedLegs: [] },
  );
  const routeSetHoveredLeg = vi.fn();
  const routeSetSelectedLeg = vi.fn();
  const routeLayer: RouteLayer = {
    ...stubLayer("route"),
    setMapFrames: routeSetMapFrames,
    setRoute: routeSetRoute,
    setHoveredLeg: routeSetHoveredLeg,
    setSelectedLeg: routeSetSelectedLeg,
    legForFeature: vi.fn((featureId: number) => (featureId === 7 ? 2 : null)),
    legBounds: vi.fn((index: number) => (index === 1 ? { minX: 6000, minY: 6000, maxX: 7000, maxY: 7000 } : null)),
    styles,
    probeSamples: vi.fn(() => []),
  };
  const iconsLayer: IconsLayer = {
    ...stubLayer("icons"),
    setPins: vi.fn(),
    setHoveredPin: vi.fn(),
    setSelectedPin: vi.fn(),
    pinIdForFeature: vi.fn(() => null),
  };
  const labelsLayer: LabelsLayer = {
    ...stubLayer("labels"),
    setLabels: vi.fn((labels: readonly MapLabel[]) => {
      latestLabels = labels;
    }),
  };

  const engine = {
    addLayer: rig.addLayer,
    setLayerVisible: rig.setLayerVisible,
    camera: {
      state: { centerX: 0, centerY: 0, zoom: 2, bearingDeg: 0, pitchDeg: 0 },
      setState: vi.fn(),
      flyTo,
      tiltTo: vi.fn(),
      intent: vi.fn(),
    },
    clock: { setReducedMotion: vi.fn() },
    pick: vi.fn(() => Promise.resolve(null)),
    stats: vi.fn(() => ({
      frameTime: { avgMs: 8, p5Ms: 8, maxMs: 8, fps: 120 },
      uploadQueueLength: {},
      counters: {},
    })),
    requestFrame: vi.fn(),
    dispose: vi.fn(),
  } as unknown as Engine;

  const fakeEngineModule = {
    ...rig.factories,
    requestGpuDevice: vi.fn(() => Promise.resolve({} as GpuDeviceHandle)),
    createEngine: vi.fn(() => Promise.resolve(engine)),
    createWaterLayer: vi.fn(() => waterLayer),
    createBuildingsLayer: vi.fn(() => buildingsLayer),
    createWalkabilityLayer: vi.fn(() => walkabilityLayer),
    createRouteLayer: vi.fn(() => routeLayer),
    createIconsLayer: vi.fn(() => iconsLayer),
    createLabelsLayer: vi.fn(() => labelsLayer),
    MapFrameTable,
    clientToEnginePlane,
    clientZToEngineZ,
    enginePlaneToClient,
  } as unknown as typeof import("@wowmap/engine");

  const bridge = EngineBridge.prepare({
    hasWebGpu: true,
    loadEngine: () => Promise.resolve(fakeEngineModule),
  });
  const fakeCanvas = { clientWidth: 1280, clientHeight: 720 } as unknown as HTMLCanvasElement;
  await bridge.attach(fakeCanvas, { baseUrl: "", version: 1 }, false);

  return {
    bridge,
    engine,
    flyTo,
    setLayerVisible: rig.setLayerVisible,
    walkabilitySetMapFrames,
    routeSetMapFrames,
    routeSetRoute,
    routeSetHoveredLeg,
    routeSetSelectedLeg,
    walkabilityLayer,
    routeLayer,
    labelsLayer,
    legend,
    styles,
    lastLabels: () => latestLabels,
  };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("EngineBridge route and walkability integration", () => {
  it("skips maps with null placement or null displayBaselineZYards, logs route.frame.missing once per map, and converts client points", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const rig = await createAttachedBridgeRig();

    const validMap = makeSyntheticMap({
      id: 9001,
      worldX: 0,
      worldY: 0,
      adtMinX: 10,
      adtMaxX: 15,
      adtMinY: 10,
      adtMaxY: 15,
      displayBaselineZYards: 120,
    });
    const missingPlacement = makeSyntheticMap({ id: 9002, worldX: null });
    const missingBaselineOnly = makeSyntheticMap({ id: 9003, worldX: 20, worldY: 0, displayBaselineZYards: null });

    rig.bridge.setMapFrames([validMap, missingPlacement, missingBaselineOnly]);
    // Calling a second time must not duplicate the missing-baseline warning for map 9003.
    rig.bridge.setMapFrames([validMap, missingPlacement, missingBaselineOnly]);

    const missingWarnings = warnSpy.mock.calls
      .map((args) => JSON.parse(String(args[0])) as Record<string, unknown>)
      .filter((entry) => entry.msg === "route.frame.missing");
    expect(missingWarnings).toHaveLength(1);
    expect(missingWarnings[0]).toMatchObject({ map_id: 9003, reason: "no_baseline" });

    expect(rig.walkabilitySetMapFrames).toHaveBeenCalledTimes(2);
    expect(rig.routeSetMapFrames).toHaveBeenCalledTimes(2);

    // Point inside map 9001 footprint (ADTs 10..15 -> yards 5333.33..8533.33).
    const inside = rig.bridge.toClientPoint(6000, 6000);
    expect(inside).not.toBeNull();
    expect(inside?.mapId).toBe(9001);

    // Point outside every kept footprint (including map 9003 whose baseline was null).
    expect(rig.bridge.toClientPoint(100, 100)).toBeNull();
    expect(rig.bridge.toClientPoint(17000, 6000)).toBeNull();

    rig.bridge.dispose();
  });

  it("logs route.frame.invalid and keeps an empty table when MapFrameTable rejects overlapping frames", async () => {
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const rig = await createAttachedBridgeRig();

    const mapA = makeSyntheticMap({
      id: 9001,
      worldX: 0,
      worldY: 0,
      adtMinX: 10,
      adtMaxX: 15,
      adtMinY: 10,
      adtMaxY: 15,
    });
    const mapB = makeSyntheticMap({
      id: 9002,
      worldX: 0,
      worldY: 0,
      adtMinX: 12,
      adtMaxX: 18,
      adtMinY: 12,
      adtMaxY: 18,
    });
    rig.bridge.setMapFrames([mapA, mapB]);

    const invalidWarnings = warnSpy.mock.calls
      .map((args) => JSON.parse(String(args[0])) as Record<string, unknown>)
      .filter((entry) => entry.msg === "route.frame.invalid");
    expect(invalidWarnings).toHaveLength(1);
    expect(rig.bridge.toClientPoint(6000, 6000)).toBeNull();

    rig.bridge.dispose();
  });

  it("delegates setRoute, hover, selection, resolvePickedRouteLeg, flyToRouteLeg, routeStyles, and walkabilityLegend", async () => {
    const rig = await createAttachedBridgeRig();
    const mapA = makeSyntheticMap({ id: 9001 });
    rig.bridge.setMapFrames([mapA]);

    const userLabel: MapLabel = { id: "pin:9001:1", text: "Town", x: 6000, y: 6000, priority: 50 };
    rig.bridge.setLabels([userLabel]);

    const route: RouteOverlayInput = {
      legs: [{ mode: "walk", geometry: "path", pieces: [], highlightRanges: [] }],
      stops: [
        { mapId: 9001, requested: { x: 100, y: 200, z: null }, snapped: { x: 100, y: 200, z: 150 }, stub: false },
        { mapId: 9001, requested: { x: 300, y: 400, z: null }, snapped: { x: 300, y: 400, z: 160 }, stub: false },
      ],
    };

    const result = rig.bridge.setRoute(route);
    expect(result).toEqual({ samples: 42, spacingYd: 4, skippedLegs: [] });
    expect(rig.bridge.hasRoute()).toBe(true);
    expect(rig.routeSetRoute).toHaveBeenCalledWith(route);

    // Stop letters A and B merged with existing user labels.
    expect(rig.lastLabels().map((label) => ({ id: label.id, text: label.text }))).toEqual([
      { id: "pin:9001:1", text: "Town" },
      { id: "route-stop-0", text: "A" },
      { id: "route-stop-1", text: "B" },
    ]);

    rig.bridge.setRouteHover(0);
    expect(rig.routeSetHoveredLeg).toHaveBeenCalledWith(0);

    rig.bridge.setRouteSelection(1);
    expect(rig.routeSetSelectedLeg).toHaveBeenCalledWith(1);

    expect(rig.bridge.resolvePickedRouteLeg(7)).toBe(2);
    expect(rig.bridge.resolvePickedRouteLeg(999)).toBeNull();

    await rig.bridge.flyToRouteLeg(1, 250);
    expect(rig.flyTo).toHaveBeenCalledTimes(1);
    expect(rig.flyTo).toHaveBeenCalledWith(
      expect.objectContaining({ centerX: 6500, centerY: 6500 }),
      250,
      "emphasized",
    );

    // Missing bounds is a no-op.
    await rig.bridge.flyToRouteLeg(99);
    expect(rig.flyTo).toHaveBeenCalledTimes(1);

    expect(rig.bridge.routeStyles()).toBe(rig.styles);
    expect(rig.bridge.walkabilityLegend()).toBe(rig.legend);

    // Clearing the route removes stop letters while preserving user labels.
    rig.bridge.setRoute(null);
    expect(rig.bridge.hasRoute()).toBe(false);
    expect(rig.lastLabels().map((label) => label.id)).toEqual(["pin:9001:1"]);

    rig.bridge.dispose();
  });

  it("frames the departure piece instead of ocean midpoint for multi-piece cross-map route legs", async () => {
    const rig = await createAttachedBridgeRig();
    const mapEast = makeSyntheticMap({
      id: 9001,
      worldX: 60,
      worldY: 20,
      adtMinX: 0,
      adtMaxX: 20,
      adtMinY: 0,
      adtMaxY: 20,
      displayBaselineZYards: 0,
    });
    const mapWest = makeSyntheticMap({
      id: 9002,
      worldX: 10,
      worldY: 20,
      adtMinX: 0,
      adtMaxX: 20,
      adtMinY: 0,
      adtMaxY: 20,
      displayBaselineZYards: 0,
    });
    rig.bridge.setMapFrames([mapEast, mapWest]);

    const crossMapRoute: RouteOverlayInput = {
      legs: [
        {
          mode: "zeppelin",
          geometry: "path",
          pieces: [
            { mapId: 9001, points: new Float64Array([100, 200, 50, 120, 220, 50]) },
            { mapId: 9002, points: new Float64Array([500, 600, 50, 520, 620, 50]) },
          ],
          highlightRanges: [],
        },
      ],
      stops: [],
    };
    rig.bridge.setRoute(crossMapRoute);

    await rig.bridge.flyToRouteLeg(0, 200);
    expect(rig.flyTo).toHaveBeenCalledTimes(1);
    const call = rig.flyTo.mock.calls[0]?.[0] as { centerX: number; centerY: number; zoom: number };
    // Map 9001 starts at worldX=60 ADTs (> 32,000 yd), far east of the mid-ocean midpoint.
    expect(call.centerX).toBeGreaterThan(30000);

    rig.bridge.dispose();
  });

  it("hides walkability by default and persists options.walkability in wowmap.options", async () => {
    const store = new Map<string, string>();
    vi.stubGlobal("localStorage", {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, value: string) => {
        store.set(key, value);
      },
    });

    expect(defaultOptions().walkability).toBe(false);
    const ui = new MapUiState();
    expect(ui.options.walkability).toBe(false);

    const rig = await createAttachedBridgeRig();
    expect(rig.setLayerVisible).toHaveBeenCalledWith("walkability", false);

    ui.setOption("walkability", true);
    rig.bridge.setLayerVisible("walkability", ui.options.walkability);
    expect(rig.setLayerVisible).toHaveBeenCalledWith("walkability", true);
    expect(readOptions().walkability).toBe(true);

    writeOptions({ ...defaultOptions(), walkability: false });
    expect(readOptions().walkability).toBe(false);

    rig.bridge.dispose();
    vi.unstubAllGlobals();
  });

  it("treats a click of exactly 5 px drag as a drag, and under 5 px as a click", () => {
    expect(CLICK_DRAG_THRESHOLD_PX).toBe(5);
    expect(isClickWithinDragThreshold(5, 0)).toBe(false);
    expect(isClickWithinDragThreshold(3, 4)).toBe(false);
    expect(isClickWithinDragThreshold(4.99, 0)).toBe(true);
    expect(isClickWithinDragThreshold(0, 0)).toBe(true);
  });

  it("queues setMapFrames and setRoute before attach and replays them once layers register", async () => {
    const rig = createFakeRegistrationRig();
    const waterLayer: WaterLayer = { ...stubLayer("water"), setAnimated: vi.fn() };
    const buildingsLayer: BuildingsLayer = {
      ...stubLayer("buildings"),
      indexLoaded: false,
      depthSource: { encodeDebugDepth: vi.fn() },
    };
    const walkabilitySetMapFrames = vi.fn();
    const walkabilityLayer: WalkabilityLayer = {
      ...stubLayer("walkability"),
      setMapFrames: walkabilitySetMapFrames,
      legend: [],
      classAt: vi.fn(() => null),
      debugClassAt: vi.fn(() => Promise.resolve(null)),
    };
    const routeSetMapFrames = vi.fn();
    const routeSetRoute = vi.fn(() => ({ samples: 10, spacingYd: 4, skippedLegs: [] }));
    const routeLayer: RouteLayer = {
      ...stubLayer("route"),
      setMapFrames: routeSetMapFrames,
      setRoute: routeSetRoute,
      setHoveredLeg: vi.fn(),
      setSelectedLeg: vi.fn(),
      legForFeature: vi.fn(() => null),
      legBounds: vi.fn(() => null),
      styles: {} as Readonly<Record<RouteMode, RouteStyle>>,
      probeSamples: vi.fn(() => []),
    };
    const iconsLayer: IconsLayer = {
      ...stubLayer("icons"),
      setPins: vi.fn(),
      setHoveredPin: vi.fn(),
      setSelectedPin: vi.fn(),
      pinIdForFeature: vi.fn(() => null),
    };
    const labelsSetLabels = vi.fn();
    const labelsLayer: LabelsLayer = { ...stubLayer("labels"), setLabels: labelsSetLabels };
    const engine = {
      addLayer: rig.addLayer,
      setLayerVisible: rig.setLayerVisible,
      camera: {
        state: { centerX: 0, centerY: 0, zoom: 2, bearingDeg: 0, pitchDeg: 0 },
        setState: vi.fn(),
        flyTo: vi.fn(() => Promise.resolve()),
        tiltTo: vi.fn(),
        intent: vi.fn(),
      },
      clock: { setReducedMotion: vi.fn() },
      pick: vi.fn(() => Promise.resolve(null)),
      stats: vi.fn(() => ({
        frameTime: { avgMs: 8, p5Ms: 8, maxMs: 8, fps: 120 },
        uploadQueueLength: {},
        counters: {},
      })),
      requestFrame: vi.fn(),
      dispose: vi.fn(),
    } as unknown as Engine;
    const fakeEngineModule = {
      ...rig.factories,
      requestGpuDevice: vi.fn(() => Promise.resolve({} as GpuDeviceHandle)),
      createEngine: vi.fn(() => Promise.resolve(engine)),
      createWaterLayer: vi.fn(() => waterLayer),
      createBuildingsLayer: vi.fn(() => buildingsLayer),
      createWalkabilityLayer: vi.fn(() => walkabilityLayer),
      createRouteLayer: vi.fn(() => routeLayer),
      createIconsLayer: vi.fn(() => iconsLayer),
      createLabelsLayer: vi.fn(() => labelsLayer),
      MapFrameTable,
      clientToEnginePlane,
      clientZToEngineZ,
      enginePlaneToClient,
    } as unknown as typeof import("@wowmap/engine");

    const bridge = EngineBridge.prepare({
      hasWebGpu: true,
      loadEngine: () => Promise.resolve(fakeEngineModule),
    });

    const route: RouteOverlayInput = {
      legs: [{ mode: "walk", geometry: "path", pieces: [], highlightRanges: [] }],
      stops: [{ mapId: 9001, requested: { x: 10, y: 20, z: null }, snapped: { x: 10, y: 20, z: 120 }, stub: false }],
    };

    expect(bridge.routeStyles()).toBeNull();
    expect(bridge.walkabilityLegend()).toEqual([]);
    expect(bridge.toClientPoint(6000, 6000)).toBeNull();
    bridge.setMapFrames([makeSyntheticMap({ id: 9001 })]);
    expect(bridge.setRoute(route)).toEqual({ samples: 0, spacingYd: 0, skippedLegs: [] });

    const fakeCanvas = { clientWidth: 1280, clientHeight: 720 } as unknown as HTMLCanvasElement;
    await bridge.attach(fakeCanvas, { baseUrl: "", version: 1 }, false);

    expect(walkabilitySetMapFrames).toHaveBeenCalledTimes(1);
    expect(routeSetMapFrames).toHaveBeenCalledTimes(1);
    expect(routeSetRoute).toHaveBeenCalledWith(route);
    expect(labelsSetLabels).toHaveBeenCalledWith([expect.objectContaining({ id: "route-stop-0", text: "A" })]);
    expect(bridge.toClientPoint(6000, 6000)?.mapId).toBe(9001);

    bridge.dispose();
  });

  it("parses debug=walkability and debug=route query flags", () => {
    expect(readDebugFlags("")).toEqual({ walkability: false, route: false });
    expect(readDebugFlags("?debug=walkability")).toEqual({ walkability: true, route: false });
    expect(readDebugFlags("?debug=route")).toEqual({ walkability: false, route: true });
    expect(readDebugFlags("?debug=walkability&debug=route")).toEqual({ walkability: true, route: true });
  });

  it("probeRouteFlush hides the route layer, summarizes picks, and restores visibility even when a pick rejects", async () => {
    const rig = createFakeRegistrationRig();
    const waterLayer: WaterLayer = { ...stubLayer("water"), setAnimated: vi.fn() };
    const buildingsLayer: BuildingsLayer = {
      ...stubLayer("buildings"),
      indexLoaded: false,
      depthSource: { encodeDebugDepth: vi.fn() },
    };
    const walkabilityClassAt = vi.fn((x: number, y: number) => (x === 500 && y === 600 ? "walkable" : null));
    const walkabilityLayer: WalkabilityLayer = {
      ...stubLayer("walkability"),
      setMapFrames: vi.fn(),
      legend: [],
      classAt: walkabilityClassAt,
      debugClassAt: vi.fn((pxX: number) => Promise.resolve(pxX === 10 ? 8 : pxX === 20 ? 99 : null)),
    };
    const probeSamples = vi.fn(() => [
      {
        x: 100,
        y: 200,
        kind: "terrain" as const,
        sourceKind: "none" as const,
        leg: 0,
        expectedZ: 10.04,
        clamped: false,
      },
    ]);
    const routeLayer: RouteLayer = {
      ...stubLayer("route"),
      setMapFrames: vi.fn(),
      setRoute: vi.fn(() => ({ samples: 0, spacingYd: 0, skippedLegs: [] })),
      setHoveredLeg: vi.fn(),
      setSelectedLeg: vi.fn(),
      legForFeature: vi.fn(() => null),
      legBounds: vi.fn(() => null),
      styles: {} as Readonly<Record<RouteMode, RouteStyle>>,
      probeSamples,
    };
    const iconsLayer: IconsLayer = {
      ...stubLayer("icons"),
      setPins: vi.fn(),
      setHoveredPin: vi.fn(),
      setSelectedPin: vi.fn(),
      pinIdForFeature: vi.fn(() => null),
    };
    const labelsLayer: LabelsLayer = { ...stubLayer("labels"), setLabels: vi.fn() };

    const pick = vi.fn((x: number, y: number) => {
      if (x === 100 && y === 200) {
        return Promise.resolve({
          layerId: "terrain",
          featureId: 1,
          worldX: 500,
          worldY: 600,
          surface: { x: 500, y: 600, displayedZ: 10.0 },
        });
      }
      if (x === 101 && y === 200) {
        return Promise.resolve({
          layerId: "terrain",
          featureId: 1,
          worldX: 501,
          worldY: 600,
          surface: { x: 501, y: 600, displayedZ: 10.0 },
        });
      }
      return Promise.resolve({
        layerId: "terrain",
        featureId: 1,
        worldX: 500,
        worldY: 600,
        surface: { x: 500, y: 600, displayedZ: 10.0 },
      });
    });

    const engine = {
      addLayer: rig.addLayer,
      setLayerVisible: rig.setLayerVisible,
      camera: {
        state: { centerX: 0, centerY: 0, zoom: 5, bearingDeg: 0, pitchDeg: 0 },
        setState: vi.fn(),
        flyTo: vi.fn(() => Promise.resolve()),
        tiltTo: vi.fn(),
        intent: vi.fn(),
      },
      clock: { setReducedMotion: vi.fn() },
      pick,
      stats: vi.fn(() => ({
        frameTime: { avgMs: 8, p5Ms: 8, maxMs: 8, fps: 120 },
        uploadQueueLength: {},
        counters: { "route.legs": 9 },
      })),
      requestFrame: vi.fn(),
      dispose: vi.fn(),
    } as unknown as Engine;

    const fakeEngineModule = {
      ...rig.factories,
      requestGpuDevice: vi.fn(() => Promise.resolve({} as GpuDeviceHandle)),
      createEngine: vi.fn(() => Promise.resolve(engine)),
      createWaterLayer: vi.fn(() => waterLayer),
      createBuildingsLayer: vi.fn(() => buildingsLayer),
      createWalkabilityLayer: vi.fn(() => walkabilityLayer),
      createRouteLayer: vi.fn(() => routeLayer),
      createIconsLayer: vi.fn(() => iconsLayer),
      createLabelsLayer: vi.fn(() => labelsLayer),
      MapFrameTable,
      clientToEnginePlane,
      clientZToEngineZ,
      enginePlaneToClient,
      overlayClassOf,
    } as unknown as typeof import("@wowmap/engine");

    const bridge = EngineBridge.prepare({
      hasWebGpu: true,
      loadEngine: () => Promise.resolve(fakeEngineModule),
    });

    const fakeCanvas = { clientWidth: 1280, clientHeight: 720 } as unknown as HTMLCanvasElement;
    await bridge.attach(
      fakeCanvas,
      { baseUrl: "", version: 1 },
      false,
      { route: true },
      { route: true, walkability: true },
    );

    expect(bridge.counters()).toEqual({ "route.legs": 9 });

    rig.setLayerVisible.mockClear();
    const report = await bridge.probeRouteFlush(64);
    expect(probeSamples).toHaveBeenCalledWith(64);
    expect(report.terrain.count).toBe(1);
    expect(report.terrain.excessP95Yd).toBeCloseTo(0.04, 6);
    expect(rig.setLayerVisible).toHaveBeenNthCalledWith(1, "route", false);
    expect(rig.setLayerVisible).toHaveBeenNthCalledWith(2, "route", true);

    // When a pick rejects, probeRouteFlush must still restore route layer visibility in finally.
    rig.setLayerVisible.mockClear();
    pick.mockRejectedValueOnce(new Error("pick failed"));
    await expect(bridge.probeRouteFlush(64)).rejects.toThrow("pick failed");
    expect(rig.setLayerVisible).toHaveBeenNthCalledWith(1, "route", false);
    expect(rig.setLayerVisible).toHaveBeenNthCalledWith(2, "route", true);

    // walkabilityAt maps valid raster classes via overlayClassOf and reserved codes to "code:<n>".
    expect(await bridge.walkabilityAt(10, 20)).toEqual({
      layer: "terrain",
      drawn: "walkable",
      expected: "walkable",
    });
    expect(await bridge.walkabilityAt(20, 20)).toEqual({
      layer: "terrain",
      drawn: "code:99",
      expected: "walkable",
    });
    expect(await bridge.walkabilityAt(30, 20)).toEqual({
      layer: "terrain",
      drawn: null,
      expected: "walkable",
    });

    // On a building pick, walkabilityAt passes picked.surface.displayedZ to classAt for 3D surface lookup.
    pick.mockResolvedValueOnce({
      layerId: "buildings",
      featureId: 42,
      worldX: 500,
      worldY: 600,
      surface: { x: 500, y: 600, displayedZ: 12.5 },
    });
    expect(await bridge.walkabilityAt(10, 20)).toEqual({
      layer: "buildings",
      drawn: "walkable",
      expected: "walkable",
    });
    expect(walkabilityClassAt).toHaveBeenLastCalledWith(500, 600, 12.5);

    bridge.dispose();
  });
});
