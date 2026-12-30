import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import type { RouteCatalogDto, RouteResponseDto, SearchResultDto } from "@wowmap/api-client";
import { render } from "svelte/server";
import { afterEach, describe, expect, it } from "vitest";
import TooltipWrapper from "./__tests__/TooltipWrapper.svelte";
import FpsBadge from "./FpsBadge.svelte";
import InspectCard from "./InspectCard.svelte";
import SearchPanel from "./SearchPanel.svelte";
import ProfileEditorForm from "./route/ProfileEditorForm.svelte";
import RoutePanelView from "./route/RoutePanelView.svelte";
import { i18n, t } from "$lib/i18n/i18n.svelte";
import routeEn from "$lib/i18n/route.en.json";
import type { ProfileController } from "$lib/route/profile-controller.svelte";
import { emptyForm } from "$lib/route/profile-form";
import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
import type { MessageContext } from "$lib/route/route-messages";
import type { RouteStore } from "$lib/route/route-store.svelte";
import type { InspectedTarget } from "$lib/state/map-state.svelte";

/** Directory holding C5 route fixtures. */
const FIXTURES_DIR = resolve(process.cwd(), "../../api/test/fixtures/route");

/**
 * Translate a route key in English for deterministic SSR checks.
 *
 * @param key - Route catalog key.
 * @param params - Optional placeholder map.
 * @returns Formatted English string.
 */
function trEn(key: RouteMessageKey, params: Readonly<Record<string, string | number>> = {}): string {
  const template = routeEn[key];
  return template.replace(/\{(\w+)\}/g, (match, name: string) =>
    Object.hasOwn(params, name) ? String(params[name]) : match,
  );
}

const EN_CTX: MessageContext = {
  tr: trEn,
  mapName: (id: number) => `Map ${String(id)}`,
};

const SAMPLE_PIN: Extract<InspectedTarget, { readonly kind: "pin" }> = {
  kind: "pin",
  pinId: "flights:0:18",
  label: "Example Bay",
  sublabel: "Flight Master",
  layer: "flights",
  serviceKind: null,
  faction: "neutral",
  worldX: -14477,
  worldY: 464,
};

const SAMPLE_BUILDING: Extract<InspectedTarget, { readonly kind: "building" }> = {
  kind: "building",
  featureId: 48102,
  worldX: -8842,
  worldY: 512,
};

const SAMPLE_CATALOG: RouteCatalogDto = {
  generation: "gen-1",
  build: "1.12.1",
  importedAt: "2026-01-01T00:00:00.000Z",
  faction: "horde",
  taxiNodes: [
    { id: 11, name: "Example Keep", mapId: 0, x: 0, y: 0, z: 0, factionMask: 2, onGrid: true },
    { id: 13, name: "Example Mill", mapId: 0, x: 0, y: 0, z: 0, factionMask: 2, onGrid: true },
  ],
  innkeepers: [],
};

/**
 * Create a minimal fake {@link ProfileController}.
 *
 * @returns Fake profile controller.
 */
function makeController(): ProfileController {
  return {
    profiles: [],
    listStatus: "ready",
    catalog: SAMPLE_CATALOG,
    catalogStatus: "ready",
    problems: { byPath: new Map(), formLevel: [] },
    sentLockedTaxiNodeIds: [],
    saving: false,
    load: () => Promise.resolve(),
    loadCatalog: () => Promise.resolve(),
    ensureCatalog: () => Promise.resolve(),
    save: () => Promise.resolve(null),
    remove: () => Promise.resolve(false),
    innkeeperName: () => null,
    setLocale: () => {},
    clearProblems: () => {},
    dispose: () => {},
  };
}

/**
 * Create a minimal fake {@link RouteStore} with a loaded route response.
 *
 * @returns Fake route store.
 */
function makeReadyStore(): RouteStore {
  const response = JSON.parse(readFileSync(resolve(FIXTURES_DIR, "danger-safer.json"), "utf8")) as RouteResponseDto;
  return {
    stops: [
      { id: "a", point: { mapId: 0, x: 0, y: 0, z: null }, label: "Start", source: "map" },
      { id: "b", point: { mapId: 0, x: 100, y: 100, z: null }, label: "End", source: "map" },
    ],
    status: "ready",
    response,
    selectedVariant: "fastest",
    hoveredLeg: null,
    selectedLeg: null,
    error: null,
    errorStops: [],
    pickMode: false,
    options: { avoidSteep: false, useHearthstone: false },
    profileId: null,
    skippedLegs: [],
    retryable: false,
    addStop: () => {},
    removeStop: () => {},
    moveStop: () => {},
    reverse: () => {},
    clear: () => {},
    chooseFloor: () => {},
    selectVariant: () => {},
    hoverLeg: () => {},
    selectLeg: () => {},
    setPickMode: () => {},
    setOption: () => {},
    selectProfile: () => {},
    retry: () => {},
    dispose: () => {},
  };
}

afterEach(() => {
  i18n.locale = "es";
});

describe("UX refresh Simple and Power contracts", () => {
  it("renders floating TopBar HUD with Ctrl+K hint and Simple/Power segmented toggle", () => {
    i18n.locale = "en";
    const { body } = render(TooltipWrapper, {
      props: {
        topBarProps: {
          views: [1, "world", 0],
          selected: "world",
          loading: false,
          routeOpen: true,
          uiMode: "simple",
          onSelect: () => {},
          onToggleRoute: () => {},
          onOpenSearch: () => {},
          onOpenOptions: () => {},
          onUiModeChange: () => {},
        },
      },
    });

    expect(body).toContain('data-testid="ui-mode-switch"');
    expect(body).toContain("Ctrl+K");
    expect(body).toContain('data-testid="open-route-btn"');
    expect(body).toContain('aria-pressed="true"');
  });

  it("groups Compass, 2.5D tilt, and Zoom controls inside MapControls", () => {
    i18n.locale = "en";
    const { body } = render(TooltipWrapper, {
      props: {
        mapControlsProps: {
          bearingDeg: 0,
          tilted: true,
          onZoomIn: () => {},
          onZoomOut: () => {},
          onResetNorth: () => {},
        },
      },
    });

    expect(body).toContain('data-testid="map-controls"');
    expect(body).toContain('data-testid="toggle-25d-btn"');
    expect(body).toContain(t("viewMode.toggle"));
    expect(body).toContain('aria-pressed="true"');
  });

  it("hides technical coordinates in Simple InspectCard and reveals them in Power mode", () => {
    i18n.locale = "en";
    const simplePin = render(InspectCard, {
      props: {
        target: SAMPLE_PIN,
        uiMode: "simple",
        routeStopCount: 0,
        onClose: () => {},
        onAddToRoute: () => {},
      },
    }).body;
    expect(simplePin).toContain(t("inspect.routeHere"));
    expect(simplePin).not.toContain(t("inspect.coords"));
    expect(simplePin).not.toContain(t("inspect.adt"));

    const simpleBuilding = render(InspectCard, {
      props: {
        target: SAMPLE_BUILDING,
        uiMode: "simple",
        onClose: () => {},
        onSwitchToPower: () => {},
      },
    }).body;
    expect(simpleBuilding).toContain(t("ui.mode.switchToPower"));
    expect(simpleBuilding).not.toContain("48102");

    const powerBuilding = render(InspectCard, {
      props: {
        target: SAMPLE_BUILDING,
        uiMode: "power",
        onClose: () => {},
      },
    }).body;
    expect(powerBuilding).toContain("48102");
    expect(powerBuilding).toContain(t("inspect.coords"));
    expect(powerBuilding).toContain(t("inspect.adt"));
  });

  it("streamlines RoutePanelView in Simple mode and reveals Power controls in Power mode", () => {
    const store = makeReadyStore();
    const simpleHtml = render(RoutePanelView, {
      props: {
        store,
        styles: null,
        tr: trEn,
        ctx: EN_CTX,
        uiMode: "simple",
        onSwitchToPower: () => {},
        onClose: () => {},
      },
    }).body;

    expect(simpleHtml).toContain(trEn("route.panel.bestRoute"));
    expect(simpleHtml).toContain(trEn("route.panel.compareVariants"));
    expect(simpleHtml).not.toContain('data-testid="route-options"');
    expect(simpleHtml).not.toContain('data-testid="route-legend"');

    const powerHtml = render(RoutePanelView, {
      props: {
        store,
        styles: null,
        tr: trEn,
        ctx: EN_CTX,
        uiMode: "power",
        onClose: () => {},
      },
    }).body;

    expect(powerHtml).toContain('data-testid="route-options"');
    expect(powerHtml).toContain('data-route-variant="fastest"');
    expect(powerHtml).not.toContain(trEn("route.panel.compareVariants"));
  });

  it("renders ProfileEditorForm with 3 clean tabs, segmented controls, and continent unlocked summary", () => {
    const { body } = render(ProfileEditorForm, {
      props: {
        values: { ...emptyForm(false), name: "Example Hero", faction: "horde", lockedTaxiNodeIds: new Set([13]) },
        controller: makeController(),
        tr: trEn,
        mapName: (id) => `Map ${String(id)}`,
        onChange: () => {},
        onSave: () => {},
        onCancel: () => {},
      },
    });

    expect(body).toContain('data-testid="profile-tab-identity"');
    expect(body).toContain('data-testid="profile-tab-flights"');
    expect(body).toContain('data-testid="profile-tab-hearthstone"');
    expect(body).not.toContain('type="radio"');
    expect(body).toContain(trEn("route.profile.unlockedCount", { unlocked: 1, total: 2 }));
    expect(body).toContain(trEn("route.profile.hearthstoneOffNote"));
  });

  it("renders SearchPanel filter chips, icon-based faction dot, continent disambiguation, and keyboard hints", () => {
    i18n.locale = "en";
    const flightResult: SearchResultDto = {
      id: 99,
      layer: "flights",
      mapId: 0,
      label: "Example Landing",
      sublabel: "Flight Master",
      faction: null,
      lng: 0,
      lat: 0,
      score: 1,
      kind: "flight",
      icon: "flight_alliance",
      npcId: null,
      category: null,
      serviceKind: null,
      rank: null,
    };
    const boatA: SearchResultDto = {
      ...flightResult,
      id: 101,
      layer: "transport",
      mapId: 0,
      label: "Harbor - Isle",
      sublabel: "Boat",
      kind: "boat",
      icon: "boat",
    };
    const boatB: SearchResultDto = { ...boatA, id: 102, mapId: 1 };
    const { body } = render(SearchPanel, {
      props: {
        open: true,
        onOpenChange: () => {},
        onSelectResult: () => {},
        onAddToRoute: () => {},
        initialResults: [flightResult, boatA, boatB],
      },
    });

    expect(body).toContain('data-testid="search-filter-all"');
    expect(body).toContain('data-testid="search-filter-flights"');
    expect(body).toContain("bg-faction-alliance");
    expect(body).toContain("Boat · Eastern Kingdoms");
    expect(body).toContain("Boat · Kalimdor");
    expect(body).toContain("Shift+↵");
    expect(body).toContain(t("layer.flights"));
  });

  it("disambiguates duplicate flight-point names with #id in ProfileEditorForm", () => {
    const dupCatalog: RouteCatalogDto = {
      ...SAMPLE_CATALOG,
      taxiNodes: [
        { id: 70, name: "Example Point", mapId: 0, x: 0, y: 0, z: 0, factionMask: 2, onGrid: true },
        { id: 71, name: "Example Point", mapId: 0, x: 1, y: 1, z: 0, factionMask: 2, onGrid: true },
      ],
    };
    const { body } = render(ProfileEditorForm, {
      props: {
        values: { ...emptyForm(false), name: "Example Hero", faction: "horde" },
        controller: { ...makeController(), catalog: dupCatalog },
        tr: trEn,
        mapName: (id) => `Map ${String(id)}`,
        onChange: () => {},
        onSave: () => {},
        onCancel: () => {},
      },
    });

    expect(body).toContain("#70");
    expect(body).toContain("#71");
  });

  it("shifts FpsBadge clear of the left Route rail when shifted is true", () => {
    const shifted = render(FpsBadge, { props: { fps: 60, shifted: true } }).body;
    const unshifted = render(FpsBadge, { props: { fps: 60, shifted: false } }).body;
    expect(shifted).toContain("left-[400px]");
    expect(unshifted).toContain("left-3");
  });
});
