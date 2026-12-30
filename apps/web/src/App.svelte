<script lang="ts">
  import { onMount, untrack, type Component } from "svelte";
  import type { LayerName, MapDto, MapsResponse, SearchResultDto } from "@wowmap/api-client";
  import { fetchLayerPoints, fetchMaps } from "$lib/api";
  import { errorCode, isClickWithinDragThreshold, readDebugFlags } from "$lib/engine-bridge";
  import type { BridgeEvent, EngineBridge, IconPin, MapLabel } from "$lib/engine-bridge";
  import { installDebugHooks } from "$lib/debug-hooks";
  import { offerRouteStop } from "$lib/route/route-inbox";
  import { MAX_ROUTE_STOPS, readRouteState } from "$lib/route/route-persistence";
  import { Toaster, toast } from "$lib/components/ui/sonner/index.js";
  import * as Tooltip from "$lib/components/ui/tooltip/index.js";
  import FpsBadge from "$lib/components/FpsBadge.svelte";
  import InspectCard from "$lib/components/InspectCard.svelte";
  import LoadingPill from "$lib/components/LoadingPill.svelte";
  import MapControls from "$lib/components/MapControls.svelte";
  import NoDataScreen from "$lib/components/NoDataScreen.svelte";
  import TopBar from "$lib/components/TopBar.svelte";
  import UnsupportedScreen from "$lib/components/UnsupportedScreen.svelte";
  import type { OptionsPanelProps } from "$lib/components/options-panel-props";
  import type { RoutePanelProps } from "$lib/components/route-panel-props";
  import type { SearchPanelProps } from "$lib/components/search-panel-props";
  import { i18n, t } from "$lib/i18n/i18n.svelte";
  import { log } from "$lib/log";
  import { CONTINENT_FLIGHT_MS, motionDurationMs, TILT_PITCH_DEG, watchSystemReducedMotion } from "$lib/motion";
  import { MapUiState, type InspectedTarget } from "$lib/state/map-state.svelte";
  import { hideSplash } from "$lib/splash";
  import {
    CONTINENT_FIT_PADDING_PX,
    cameraForRect,
    continentRectYards,
    lngLatToWorldYards,
    orderedViewKeys,
    worldRectYards,
    WORLD_FIT_PADDING_PX,
    ZOOM_RANGE,
    type CameraGoal,
    type ContinentRegion,
    type RectYards,
    type ViewKey,
  } from "$lib/world-view";

  let { bridge }: { bridge: EngineBridge } = $props();

  /** Minimum interval in milliseconds between hover pick requests on pointer move. */
  const HOVER_PICK_INTERVAL_MS = 100;

  /** Point layers loaded from `/api/layers/:layer` for map pins and labels. */
  const POINT_LAYERS: readonly ("services" | "flights" | "transport")[] = ["services", "flights", "transport"];

  /** Cached map point record backing both GPU pins/labels and the click-to-inspect card. */
  interface PinRecord {
    readonly pinId: string;
    readonly layer: "services" | "flights" | "transport";
    readonly x: number;
    readonly y: number;
    readonly sprite: string;
    readonly label: string;
    readonly sublabel: string | null;
    readonly serviceKind: string | null;
    readonly faction: string | null;
    readonly priority: number;
  }

  /** What the maps request resolved to. */
  type LoadState =
    | { readonly kind: "loading" }
    | { readonly kind: "error" }
    | { readonly kind: "empty" }
    | {
        readonly kind: "ready";
        /** Side of the world grid in ADT cells. */
        readonly sizeAdt: number;
        /** The world footprint in yards. */
        readonly world: RectYards;
        /** The continents with a placement on the grid. */
        readonly regions: readonly ContinentRegion[];
        /** Import time in milliseconds, used as the asset version. */
        readonly version: number;
      };

  /**
   * Turn the API answer into the load state.
   *
   * @param response - The body of `GET /api/maps`.
   * @returns `empty` when nothing was imported yet, otherwise `ready` with the world and its continents.
   */
  function toLoadState(response: MapsResponse): LoadState {
    if (response.world.importedAt === null || response.maps.length === 0) {
      return { kind: "empty" };
    }
    const regions = response.maps.flatMap((map): ContinentRegion[] => {
      const rect = continentRectYards(map);
      return rect ? [{ id: map.id, rect }] : [];
    });
    const version = Date.parse(response.world.importedAt);
    return {
      kind: "ready",
      sizeAdt: response.world.sizeAdt,
      world: worldRectYards(response.world.sizeAdt),
      regions,
      version: Number.isNaN(version) ? 0 : version,
    };
  }

  /** Service kinds shown at intermediate zoom before minor vendors and trainers appear. */
  const HIGH_PRIORITY_SERVICE_KINDS: ReadonlySet<string> = new Set([
    "innkeeper",
    "banker",
    "auctioneer",
    "spirit",
    "stable",
  ]);

  /**
   * Resolve minimum camera zoom thresholds for a pin and its label.
   *
   * @param layer - Point layer name.
   * @param serviceKind - Optional service sub-kind for service pins.
   * @returns Minimum zoom for the icon pin and its label.
   */
  function pinZoomThresholds(
    layer: LayerName,
    serviceKind: string | null,
  ): { readonly pinMinZoom: number; readonly labelMinZoom: number } {
    if (layer === "flights" || layer === "transport") {
      return { pinMinZoom: 0, labelMinZoom: 3.5 };
    }
    const isHighPriorityService = serviceKind !== null && HIGH_PRIORITY_SERVICE_KINDS.has(serviceKind);
    if (isHighPriorityService) {
      return { pinMinZoom: 4.5, labelMinZoom: 5.5 };
    }
    return { pinMinZoom: 6, labelMinZoom: 6.5 };
  }

  /**
   * Map a layer name and priority rank to a label collision priority.
   *
   * @param layer - Point layer name.
   * @param rank - Optional numeric rank from the API.
   * @returns Collision priority (higher wins overlaps).
   */
  function pinLabelPriority(layer: LayerName, rank: number | null): number {
    const base = layer === "flights" ? 80 : layer === "transport" ? 70 : 50;
    return rank === null ? base : base + Math.max(0, 20 - rank);
  }

  const ui = new MapUiState();
  const debugFlags = typeof window === "undefined" ? {} : readDebugFlags(window.location.search);
  if (typeof localStorage !== "undefined") {
    ui.routeOpen = readRouteState(localStorage)?.open ?? false;
  }
  let load = $state<LoadState>({ kind: "loading" });
  let maps = $state.raw<readonly MapDto[]>([]);
  let canvas = $state<HTMLCanvasElement | undefined>(undefined);
  let optionsOpen = $state(false);
  let OptionsPanel = $state<Component<OptionsPanelProps> | null>(null);
  let RoutePanel = $state<Component<RoutePanelProps> | null>(null);
  let routePanelLoading = false;
  let searchOpen = $state(false);
  let SearchPanel = $state<Component<SearchPanelProps> | null>(null);
  let allPinRecords = $state.raw<readonly PinRecord[]>([]);
  let pinRecordById = $state.raw<ReadonlyMap<string, PinRecord>>(new Map());
  let attachStarted = false;

  const unsupported = $derived(ui.engineErrorCode === "webgpu-unavailable");
  const views = $derived(load.kind === "ready" ? orderedViewKeys(load.regions) : ([] as ViewKey[]));

  /**
   * Camera goal for a view, fitted to the canvas size.
   *
   * @param key - `"world"` or a map id.
   * @returns The goal, or `null` when the maps or the canvas are not ready, or the map has no placement.
   */
  function goalFor(key: ViewKey): CameraGoal | null {
    if (load.kind !== "ready" || !canvas) {
      return null;
    }
    const viewport = { width: canvas.clientWidth, height: canvas.clientHeight };
    if (key === "world") {
      return cameraForRect(load.world, viewport, WORLD_FIT_PADDING_PX, load.world.x1);
    }
    const region = load.regions.find((candidate) => candidate.id === key);
    return region ? cameraForRect(region.rect, viewport, CONTINENT_FIT_PADDING_PX, load.world.x1) : null;
  }

  /**
   * Fly the camera to a view. Instant under reduced motion.
   *
   * @param key - The view the person picked.
   */
  function selectView(key: ViewKey): void {
    ui.view = key;
    closeInspect();
    const goal = goalFor(key);
    if (!goal) {
      log.warn("view has no camera goal", { view: key });
      return;
    }
    void bridge.flyTo({ centre: goal.centre, zoom: goal.zoom }, ui.reducedMotion ? 0 : CONTINENT_FLIGHT_MS);
  }

  /**
   * Zoom one level in or out, clamped to the camera range. Instant under reduced motion.
   *
   * @param delta - `1` to zoom in, `-1` to zoom out.
   */
  function zoomBy(delta: number): void {
    const camera = bridge.getCamera();
    if (!camera) {
      return;
    }
    const zoom = Math.min(ZOOM_RANGE.max, Math.max(ZOOM_RANGE.min, camera.zoom + delta));
    void bridge.flyTo({ zoom }, motionDurationMs("base", ui.reducedMotion));
  }

  /** Turn the camera back to north. */
  function resetNorth(): void {
    void bridge.flyTo({ bearingDeg: 0 }, motionDurationMs("base", ui.reducedMotion));
  }

  /**
   * Load the Options panel on first open, then open it (spec L3).
   */
  async function openOptions(): Promise<void> {
    optionsOpen = true;
    if (OptionsPanel) {
      return;
    }
    try {
      const module = await import("$lib/components/OptionsPanel.svelte");
      OptionsPanel = module.default;
    } catch (error) {
      log.error("could not load the options panel", { err: error });
      optionsOpen = false;
      toast.error(t("engine.error.generic"));
    }
  }

  /**
   * Load the Route panel on first open, then open it so the shell stays within the 150 KB gzip budget.
   */
  async function openRoute(): Promise<void> {
    ui.routeOpen = true;
    if (RoutePanel || routePanelLoading) {
      return;
    }
    routePanelLoading = true;
    try {
      const module = await import("$lib/components/route/RoutePanel.svelte");
      RoutePanel = module.default;
    } catch (error) {
      log.error("could not load the route panel", { err: error });
      ui.routeOpen = false;
      toast.error(t("engine.error.generic"));
    } finally {
      routePanelLoading = false;
    }
  }

  /**
   * Load the Search panel on first open (or `Ctrl+K`), then open it so the shell stays within the 150 KB gzip budget.
   */
  async function openSearch(): Promise<void> {
    searchOpen = true;
    if (SearchPanel) {
      return;
    }
    try {
      const module = await import("$lib/components/SearchPanel.svelte");
      SearchPanel = module.default;
    } catch (error) {
      log.error("could not load the search panel", { err: error });
      searchOpen = false;
      toast.error(t("engine.error.generic"));
    }
  }

  /**
   * Close the inspection card and clear the selected pin highlight.
   */
  function closeInspect(): void {
    ui.inspected = null;
    ui.selectedPinId = null;
    bridge.setSelectedPin(null);
  }

  /**
   * Offer an inspected pin to the route planner, converting its engine-plane coordinates to client frame F.
   *
   * @param target - Inspected pin target.
   */
  function onAddPinToRoute(target: Extract<InspectedTarget, { readonly kind: "pin" }>): void {
    const clientPoint = bridge.toClientPoint(target.worldX, target.worldY);
    if (clientPoint === null) {
      toast.error(t("route.error.outsideMap"));
      return;
    }
    offerRouteStop(ui, {
      point: {
        mapId: clientPoint.mapId,
        x: clientPoint.x,
        y: clientPoint.y,
        z: null,
      },
      label: target.label,
      source: "pin",
    });
  }

  /**
   * Offer a search result to the route planner, converting its lng/lat to world yards and then client frame F.
   *
   * @param result - Search result chosen by the user.
   */
  function onAddSearchResultToRoute(result: SearchResultDto): void {
    if (load.kind !== "ready") {
      return;
    }
    const [worldX, worldY] = lngLatToWorldYards(result.lng, result.lat, load.sizeAdt);
    const clientPoint = bridge.toClientPoint(worldX, worldY);
    if (clientPoint === null) {
      toast.error(t("route.error.outsideMap"));
      return;
    }
    offerRouteStop(ui, {
      point: {
        mapId: clientPoint.mapId,
        x: clientPoint.x,
        y: clientPoint.y,
        z: null,
      },
      label: result.label,
      source: "search",
    });
  }

  /**
   * Fly to a chosen search result in world yards and open its inspection card.
   *
   * @param result - Ranked search result selected by the user.
   */
  function onSelectSearchResult(result: SearchResultDto): void {
    if (load.kind !== "ready") {
      return;
    }
    const [worldX, worldY] = lngLatToWorldYards(result.lng, result.lat, load.sizeAdt);
    const currentZoom = bridge.getCamera()?.zoom ?? 7;
    const targetZoom = Math.min(ZOOM_RANGE.max, Math.max(currentZoom, 7));
    void bridge.flyTo({ centre: [worldX, worldY], zoom: targetZoom }, ui.reducedMotion ? 0 : CONTINENT_FLIGHT_MS);
    const pinId = `${result.layer}:${result.mapId}:${result.id}`;
    ui.selectedPinId = pinId;
    bridge.setSelectedPin(pinId);
    ui.inspected = {
      kind: "pin",
      pinId,
      label: result.label,
      sublabel: result.sublabel,
      layer: result.layer,
      serviceKind: result.serviceKind,
      faction: result.faction,
      worldX,
      worldY,
    };
  }

  /**
   * Run a GPU pick at canvas-local CSS coordinates and update the inspection card.
   *
   * @param xCss - Canvas X coordinate in CSS pixels.
   * @param yCss - Canvas Y coordinate in CSS pixels.
   */
  async function handleCanvasClick(xCss: number, yCss: number): Promise<void> {
    const picked = await bridge.pick(xCss, yCss);
    const routePick = ui.routePick;
    if (routePick !== null) {
      if (picked !== null) {
        routePick(picked);
      } else {
        toast.error(t("route.error.outsideMap"));
      }
      return;
    }
    if (picked === null) {
      closeInspect();
      return;
    }
    if (picked.layerId === "route") {
      const leg = bridge.resolvePickedRouteLeg(picked.featureId);
      if (leg !== null && ui.routeSelectLeg !== null) {
        ui.routeSelectLeg(leg);
        return;
      }
    }
    if (picked.layerId === "icons") {
      const pinId = bridge.resolvePickedPinId(picked.featureId);
      const record = pinId === null ? undefined : pinRecordById.get(pinId);
      if (record !== undefined) {
        ui.selectedPinId = record.pinId;
        bridge.setSelectedPin(record.pinId);
        ui.inspected = {
          kind: "pin",
          pinId: record.pinId,
          label: record.label,
          sublabel: record.sublabel,
          layer: record.layer,
          serviceKind: record.serviceKind,
          faction: record.faction,
          worldX: record.x,
          worldY: record.y,
        };
        return;
      }
    }
    ui.selectedPinId = null;
    bridge.setSelectedPin(null);
    if (picked.layerId === "buildings") {
      ui.inspected = {
        kind: "building",
        featureId: picked.featureId,
        worldX: picked.worldX,
        worldY: picked.worldY,
      };
      return;
    }
    ui.inspected = {
      kind: "terrain",
      worldX: picked.worldX,
      worldY: picked.worldY,
    };
  }

  /**
   * Copy a bridge event into the UI and show the toasts that go with it.
   *
   * @param event - The event from the bridge.
   */
  function onBridgeEvent(event: BridgeEvent): void {
    ui.apply(event);
    switch (event.type) {
      case "device-lost":
        toast.error(t("engine.error.deviceLost"));
        return;
      case "device-restored":
        toast.success(t("engine.error.deviceRestored"));
        return;
      case "error":
        // Without WebGPU the unsupported screen replaces the map, so no toast is needed.
        if (event.code !== "webgpu-unavailable") {
          toast.error(t("engine.error.generic"));
        }
        return;
      default:
        return;
    }
  }

  onMount(() => {
    const controller = new AbortController();
    const unsubscribe = bridge.on(onBridgeEvent);
    const stopMotion = watchSystemReducedMotion((reduced) => {
      ui.systemReducedMotion = reduced;
    });
    bridge.device.catch((error: unknown) => {
      ui.markFailed(errorCode(error));
    });
    fetchMaps(controller.signal)
      .then((response) => {
        maps = response.maps;
        bridge.setMapFrames(response.maps);
        load = toLoadState(response);
        log.info("maps loaded", { kind: load.kind });
      })
      .catch((error: unknown) => {
        if (controller.signal.aborted) {
          return;
        }
        log.error("could not load the maps", { err: error });
        load = { kind: "error" };
        toast.error(t("toast.error.maps"));
      });
    /**
     * Open the search panel on `Ctrl+K` / `Cmd+K` and toggle Simple/Power mode on `Shift+P`.
     *
     * @param event - Window keydown event.
     */
    function onGlobalKeyDown(event: KeyboardEvent): void {
      if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "k") {
        event.preventDefault();
        void openSearch();
        return;
      }
      const activeTag = document.activeElement?.tagName ?? "";
      const isTyping = activeTag === "INPUT" || activeTag === "TEXTAREA" || activeTag === "SELECT";
      if (
        event.shiftKey &&
        !event.ctrlKey &&
        !event.metaKey &&
        !event.altKey &&
        !isTyping &&
        event.key.toLowerCase() === "p"
      ) {
        event.preventDefault();
        ui.setOption("uiMode", ui.options.uiMode === "power" ? "simple" : "power");
      }
    }

    window.addEventListener("keydown", onGlobalKeyDown);
    return () => {
      window.removeEventListener("keydown", onGlobalKeyDown);
      controller.abort();
      unsubscribe();
      stopMotion();
      bridge.dispose();
    };
  });

  // Attach the engine once the map canvas exists and the maps are known. The device request started at boot.
  $effect(() => {
    if (load.kind !== "ready" || !canvas || attachStarted || unsupported) {
      return;
    }
    attachStarted = true;
    const version = load.version;
    const reduced = untrack(() => ui.reducedMotion);
    const initialVisibility = untrack(() => ({
      water: ui.options.water,
      waterAnimated: ui.options.water && ui.options.waterAnimation && !reduced,
      buildings: ui.options.buildings,
      walkability: ui.options.uiMode === "power" && ui.options.walkability,
      icons: ui.options.services || ui.options.flights || ui.options.transport,
      labels: ui.options.labels,
      grid: ui.options.uiMode === "power" && ui.options.grid,
      loadingChunks: ui.options.uiMode === "power" && ui.options.loadingChunks,
    }));
    bridge
      .attach(canvas, { baseUrl: "", version }, reduced, initialVisibility, debugFlags)
      .then(() => {
        if (typeof window !== "undefined") {
          installDebugHooks(window, bridge, debugFlags);
        }
        const goal = goalFor(untrack(() => ui.view));
        if (goal) {
          bridge.setCamera({ centre: goal.centre, zoom: goal.zoom });
        }
      })
      .catch(() => {
        // The bridge has already logged the failure and emitted an error event.
      });
  });

  // Fetch service, flight, and transport points from `/api/layers/:layer` for every imported map.
  $effect(() => {
    if (load.kind !== "ready") {
      return;
    }
    const { regions, sizeAdt } = load;
    const controller = new AbortController();
    const requests = regions.flatMap((region) =>
      POINT_LAYERS.map(async (layer) => {
        const collection = await fetchLayerPoints(layer, region.id, controller.signal);
        return { layer, mapId: region.id, collection };
      }),
    );

    Promise.allSettled(requests).then((settled) => {
      if (controller.signal.aborted) {
        return;
      }
      const records: PinRecord[] = [];
      const lookup = new Map<string, PinRecord>();
      for (const outcome of settled) {
        if (outcome.status !== "fulfilled") {
          continue;
        }
        const { layer, mapId, collection } = outcome.value;
        for (const feature of collection.features) {
          const [lng, lat] = feature.geometry.coordinates;
          const [x, y] = lngLatToWorldYards(lng, lat, sizeAdt);
          const props = feature.properties;
          const pinId = `${layer}:${mapId}:${props.id}`;
          const record: PinRecord = {
            pinId,
            layer,
            x,
            y,
            sprite: props.icon || "default",
            label: props.label,
            sublabel: props.sublabel,
            serviceKind: props.serviceKind,
            faction: props.faction,
            priority: pinLabelPriority(layer, props.rank),
          };
          records.push(record);
          lookup.set(pinId, record);
        }
      }
      allPinRecords = records;
      pinRecordById = lookup;
    });

    return () => {
      controller.abort();
    };
  });

  // Push filtered pins and labels to the engine whenever point data or layer toggles change.
  $effect(() => {
    if (ui.enginePhase !== "ready") {
      return;
    }
    const { services, flights, transport } = ui.options;
    const visible = allPinRecords.filter((record) => {
      if (record.layer === "services") {
        return services;
      }
      if (record.layer === "flights") {
        return flights;
      }
      return transport;
    });
    const dpr = typeof window === "undefined" ? 1 : Math.min(window.devicePixelRatio || 1, 2);
    const labelFontSizePx = Math.round(15 * dpr);
    const labelOffsetPxY = Math.round(14 + 4 * dpr + 0.38 * labelFontSizePx);
    const pins: IconPin[] = [];
    const labels: MapLabel[] = [];
    for (const record of visible) {
      const thresholds = pinZoomThresholds(record.layer, record.serviceKind);
      pins.push({
        id: record.pinId,
        x: record.x,
        y: record.y,
        sprite: record.sprite,
        minZoom: thresholds.pinMinZoom,
      });
      labels.push({
        id: record.pinId,
        text: record.label,
        x: record.x,
        y: record.y,
        priority: record.priority,
        minZoom: thresholds.labelMinZoom,
        fontSizePx: labelFontSizePx,
        offsetPxY: labelOffsetPxY,
      });
    }
    bridge.setPins(pins);
    bridge.setLabels(labels);
  });

  // Pointer drag (left: pan, right: rotate and tilt), click-to-inspect (< 5 px), throttled hover pick, and wheel zoom.
  $effect(() => {
    const element = canvas;
    if (!element || ui.enginePhase !== "ready") {
      return;
    }
    let activePointerId: number | null = null;
    let dragMode: "pan" | "orbit" = "pan";
    let downX = 0;
    let downY = 0;
    let lastX = 0;
    let lastY = 0;
    let movedBeyondClick = false;
    let lastHoverPickMs = 0;
    let hoverPickInFlight = false;

    /**
     * Start tracking a pointer drag on the map canvas.
     *
     * @param event - Pointer down event.
     */
    function onPointerDown(event: PointerEvent): void {
      if (event.button !== 0 && event.button !== 2) {
        return;
      }
      activePointerId = event.pointerId;
      dragMode = event.button === 2 ? "orbit" : "pan";
      downX = event.clientX;
      downY = event.clientY;
      lastX = event.clientX;
      lastY = event.clientY;
      movedBeyondClick = false;
      element?.setPointerCapture(event.pointerId);
    }

    /**
     * Translate pointer movement into camera pan/orbit intents, or throttled hover picking when idle.
     *
     * @param event - Pointer move event.
     */
    function onPointerMove(event: PointerEvent): void {
      if (event.pointerId === activePointerId) {
        const dxCss = event.clientX - lastX;
        const dyCss = event.clientY - lastY;
        lastX = event.clientX;
        lastY = event.clientY;
        if (!movedBeyondClick && !isClickWithinDragThreshold(event.clientX - downX, event.clientY - downY)) {
          movedBeyondClick = true;
        }
        if (dragMode === "pan") {
          const dpr = Math.min(window.devicePixelRatio || 1, 2);
          bridge.sendIntent({ kind: "pan", dxPx: dxCss * dpr, dyPx: dyCss * dpr });
        } else {
          if (dxCss !== 0) {
            bridge.sendIntent({ kind: "rotate", deltaDeg: dxCss * 0.35 });
          }
          if (dyCss !== 0) {
            bridge.sendIntent({ kind: "tilt", deltaDeg: -dyCss * 0.25 });
          }
        }
        return;
      }

      if (activePointerId !== null || hoverPickInFlight || !element) {
        return;
      }
      const iconsEnabled = untrack(() => ui.options.services || ui.options.flights || ui.options.transport);
      const hasPickablePins = iconsEnabled && allPinRecords.length > 0;
      const hasRoute = bridge.hasRoute();
      if (!hasPickablePins && !hasRoute) {
        return;
      }
      const now = performance.now();
      if (now - lastHoverPickMs < HOVER_PICK_INTERVAL_MS) {
        return;
      }
      lastHoverPickMs = now;
      const rect = element.getBoundingClientRect();
      const xCss = event.clientX - rect.left;
      const yCss = event.clientY - rect.top;
      hoverPickInFlight = true;
      bridge
        .pick(xCss, yCss)
        .then((picked) => {
          const nextHoverId =
            picked !== null && picked.layerId === "icons" ? bridge.resolvePickedPinId(picked.featureId) : null;
          if (nextHoverId !== untrack(() => ui.hoveredPinId)) {
            ui.hoveredPinId = nextHoverId;
            bridge.setHoveredPin(nextHoverId);
          }
          const nextHoverLeg =
            picked !== null && picked.layerId === "route" ? bridge.resolvePickedRouteLeg(picked.featureId) : null;
          if (nextHoverLeg !== untrack(() => ui.hoveredRouteLeg)) {
            ui.hoveredRouteLeg = nextHoverLeg;
            bridge.setRouteHover(nextHoverLeg);
          }
        })
        .finally(() => {
          hoverPickInFlight = false;
        });
    }

    /**
     * Stop tracking the active pointer drag, or trigger click-to-inspect when movement stayed under 5 px.
     *
     * @param event - Pointer up or cancel event.
     */
    function onPointerEnd(event: PointerEvent): void {
      if (event.pointerId !== activePointerId) {
        return;
      }
      const isClick =
        event.type === "pointerup" &&
        dragMode === "pan" &&
        !movedBeyondClick &&
        isClickWithinDragThreshold(event.clientX - downX, event.clientY - downY);
      activePointerId = null;
      if (element?.hasPointerCapture(event.pointerId)) {
        element.releasePointerCapture(event.pointerId);
      }
      if (isClick && element) {
        const rect = element.getBoundingClientRect();
        const xCss = event.clientX - rect.left;
        const yCss = event.clientY - rect.top;
        void handleCanvasClick(xCss, yCss);
      }
    }

    /**
     * Clear any active pin and route leg hover state when the pointer leaves the map canvas.
     */
    function onPointerLeave(): void {
      if (untrack(() => ui.hoveredPinId) !== null) {
        ui.hoveredPinId = null;
        bridge.setHoveredPin(null);
      }
      if (untrack(() => ui.hoveredRouteLeg) !== null) {
        ui.hoveredRouteLeg = null;
        bridge.setRouteHover(null);
      }
    }

    /**
     * Translate wheel scroll into a cursor-anchored camera zoom intent.
     *
     * @param event - Wheel event.
     */
    function onWheel(event: WheelEvent): void {
      event.preventDefault();
      if (!element) {
        return;
      }
      const rect = element.getBoundingClientRect();
      const dpr = Math.min(window.devicePixelRatio || 1, 2);
      const anchorPxX = (event.clientX - rect.left) * dpr;
      const anchorPxY = (event.clientY - rect.top) * dpr;
      const clampedDelta = Math.max(-300, Math.min(300, event.deltaY));
      const factor = Math.pow(2, -clampedDelta / 300);
      bridge.sendIntent({ kind: "zoom", factor, anchorPxX, anchorPxY });
    }

    /**
     * Suppress the browser context menu so right-drag can rotate and tilt.
     *
     * @param event - Context menu event.
     */
    function onContextMenu(event: MouseEvent): void {
      event.preventDefault();
    }

    element.addEventListener("pointerdown", onPointerDown);
    element.addEventListener("pointermove", onPointerMove);
    element.addEventListener("pointerup", onPointerEnd);
    element.addEventListener("pointercancel", onPointerEnd);
    element.addEventListener("pointerleave", onPointerLeave);
    element.addEventListener("wheel", onWheel, { passive: false });
    element.addEventListener("contextmenu", onContextMenu);
    return () => {
      element.removeEventListener("pointerdown", onPointerDown);
      element.removeEventListener("pointermove", onPointerMove);
      element.removeEventListener("pointerup", onPointerEnd);
      element.removeEventListener("pointercancel", onPointerEnd);
      element.removeEventListener("pointerleave", onPointerLeave);
      element.removeEventListener("wheel", onWheel);
      element.removeEventListener("contextmenu", onContextMenu);
    };
  });

  // 2.5D toggle: animate the pitch between 0 and 52 degrees once the engine runs.
  $effect(() => {
    const tilted = ui.tilted;
    if (ui.enginePhase !== "ready") {
      return;
    }
    bridge.tiltTo(
      tilted ? TILT_PITCH_DEG : 0,
      motionDurationMs(
        "slow",
        untrack(() => ui.reducedMotion),
      ),
    );
  });

  // Layer toggles (spec U8). The engine ignores ids of layers it does not have yet.
  $effect(() => {
    if (ui.enginePhase !== "ready") {
      return;
    }
    const options = ui.options;
    const reduced = ui.reducedMotion;
    const powerMode = options.uiMode === "power";
    bridge.setLayerVisible("water", options.water);
    bridge.setWaterAnimated(options.water && options.waterAnimation && !reduced);
    bridge.setLayerVisible("buildings", options.buildings);
    bridge.setLayerVisible("walkability", powerMode && options.walkability);
    bridge.setLayerVisible("foliage", options.trees);
    bridge.setLayerVisible("icons", options.services || options.flights || options.transport);
    bridge.setLayerVisible("labels", options.labels);
    bridge.setLayerVisible("grid", powerMode && options.grid);
    bridge.setLayerVisible("loading-chunks", powerMode && options.loadingChunks);
  });

  // Reduced motion reaches the engine clock (spec A2).
  $effect(() => {
    if (ui.enginePhase === "ready") {
      bridge.setReducedMotion(ui.reducedMotion);
    }
  });

  // The user override is also a data attribute, read by the CSS motion tokens (app.css).
  $effect(() => {
    const override = ui.options.reducedMotion;
    const root = document.documentElement;
    if (override === null) {
      delete root.dataset.motion;
    } else {
      root.dataset.motion = override ? "reduce" : "full";
    }
  });

  $effect(() => {
    document.documentElement.lang = i18n.locale;
    document.title = t("app.title");
  });

  // Load the lazy route panel whenever routeOpen is true (restored at boot or set by the stop inbox).
  $effect(() => {
    if (ui.routeOpen && !RoutePanel) {
      void openRoute();
    }
  });

  /**
   * Toggle the Route planner panel open or closed.
   */
  function toggleRoute(): void {
    if (ui.routeOpen) {
      ui.routeOpen = false;
      return;
    }
    void openRoute();
  }

  // The CSS splash stays until the shell has a verdict: a map that runs, a message, or no WebGPU.
  $effect(() => {
    const settled = load.kind !== "loading" && (load.kind !== "ready" || ui.enginePhase !== "starting");
    if (settled) {
      hideSplash();
    }
  });
</script>

<Tooltip.Provider delayDuration={300}>
  <div class="flex h-full flex-col">
    {#if unsupported}
      <main class="flex min-h-0 flex-1 flex-col">
        <UnsupportedScreen />
      </main>
    {:else}
      <main class="relative flex min-h-0 flex-1 flex-col">
        {#if load.kind === "loading"}
          <div class="m-auto text-muted-foreground" role="status">{t("status.loading")}</div>
        {:else if load.kind === "error"}
          <div class="m-auto max-w-md p-6 text-center text-destructive" role="alert">{t("status.error")}</div>
        {:else if load.kind === "empty"}
          <NoDataScreen />
        {:else}
          <canvas
            bind:this={canvas}
            class="absolute inset-0 block size-full {ui.routePick !== null ? 'cursor-crosshair' : ''}"
            aria-label={t("map.canvas.aria")}
          ></canvas>
          {#if ui.options.uiMode === "power" && ui.options.fps}
            <FpsBadge fps={ui.stats?.fps ?? null} counters={ui.stats?.counters ?? {}} shifted={ui.routeOpen} />
          {/if}
          {#if ui.inspected !== null}
            <InspectCard
              target={ui.inspected}
              onClose={closeInspect}
              onAddToRoute={onAddPinToRoute}
              routeStopsFull={ui.routeStopCount >= MAX_ROUTE_STOPS}
              routeStopCount={ui.routeStopCount}
              uiMode={ui.options.uiMode}
              onSwitchToPower={() => ui.setOption("uiMode", "power")}
            />
          {/if}
          <LoadingPill visible={ui.loading} />
          <MapControls
            bearingDeg={ui.camera?.bearingDeg ?? 0}
            bind:tilted={ui.tilted}
            onZoomIn={() => zoomBy(1)}
            onZoomOut={() => zoomBy(-1)}
            onResetNorth={resetNorth}
          />
        {/if}

        <TopBar
          {views}
          selected={ui.view}
          loading={load.kind === "loading"}
          routeOpen={ui.routeOpen}
          uiMode={ui.options.uiMode}
          onSelect={selectView}
          onToggleRoute={toggleRoute}
          onOpenSearch={openSearch}
          onOpenOptions={openOptions}
          onUiModeChange={(mode) => ui.setOption("uiMode", mode)}
        />

        {#if RoutePanel && ui.routeOpen}
          <RoutePanel
            {ui}
            {bridge}
            {maps}
            open={ui.routeOpen}
            onOpenChange={(value: boolean) => {
              ui.routeOpen = value;
            }}
          />
        {/if}
      </main>

      {#if SearchPanel}
        <SearchPanel
          open={searchOpen}
          onOpenChange={(value: boolean) => (searchOpen = value)}
          onSelectResult={onSelectSearchResult}
          onAddToRoute={onAddSearchResultToRoute}
          routeStopsFull={ui.routeStopCount >= MAX_ROUTE_STOPS}
        />
      {/if}

      {#if OptionsPanel}
        <OptionsPanel {ui} {bridge} open={optionsOpen} onOpenChange={(value: boolean) => (optionsOpen = value)} />
      {/if}
    {/if}
    <Toaster />
  </div>
</Tooltip.Provider>
