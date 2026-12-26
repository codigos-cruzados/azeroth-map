import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import type { RouteResponseDto, VariantKind } from "@wowmap/api-client";
import { render } from "svelte/server";
import { describe, expect, it } from "vitest";
import type { RouteMode, RouteStyle } from "$lib/engine-bridge";
import routeEn from "$lib/i18n/route.en.json";
import routeEs from "$lib/i18n/route.es.json";
import type { ProfileController } from "$lib/route/profile-controller.svelte";
import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
import type { MessageContext, RouteMessage } from "$lib/route/route-messages";
import type { RouteStatus, RouteStop, RouteStore } from "$lib/route/route-store.svelte";
import { buildStopRows } from "$lib/route/route-view";
import RoutePanelView from "./RoutePanelView.svelte";
import StopList from "./StopList.svelte";

/** Directory holding the C5 golden route fixtures. */
const FIXTURES_DIR = resolve(process.cwd(), "../../api/test/fixtures/route");

/**
 * Load a golden route response fixture from `api/test/fixtures/route/`.
 *
 * @param name - Fixture file name.
 * @returns Parsed {@link RouteResponseDto}.
 */
function loadFixture(name: string): RouteResponseDto {
  return JSON.parse(readFileSync(resolve(FIXTURES_DIR, name), "utf8")) as RouteResponseDto;
}

/**
 * Translate a route catalogue key in English for deterministic SSR assertions.
 *
 * @param key - Route catalogue key.
 * @param params - Optional placeholder values.
 * @returns Translated English string.
 */
function trEn(key: RouteMessageKey, params: Readonly<Record<string, string | number>> = {}): string {
  const template = routeEn[key];
  return template.replace(/\{(\w+)\}/g, (match, name: string) =>
    Object.hasOwn(params, name) ? String(params[name]) : match,
  );
}

/** Deterministic English message context. */
const EN_CTX: MessageContext = {
  tr: trEn,
  mapName(mapId: number): string {
    return `Map ${String(mapId)}`;
  },
};

/** Synthetic per-mode style table for legend and step chips. */
const FAKE_STYLES: Readonly<Record<RouteMode, RouteStyle>> = {
  walk: { geometryKind: "ground", colour: "#f59e0b", widthPx: 4, ringPx: null, pattern: "solid" },
  swim: { geometryKind: "swim", colour: "#38bdf8", widthPx: 4, ringPx: null, pattern: "wave" },
  steep: { geometryKind: "ground", colour: "#ef4444", widthPx: 4, ringPx: null, pattern: "dashed" },
  flight: { geometryKind: "air", colour: "#a855f7", widthPx: 4, ringPx: null, pattern: "solid" },
  boat: { geometryKind: "rings", colour: "#0ea5e9", widthPx: 0, ringPx: 12, pattern: "solid" },
  zeppelin: { geometryKind: "air", colour: "#f97316", widthPx: 4, ringPx: null, pattern: "dashed" },
  tram: { geometryKind: "ground", colour: "#eab308", widthPx: 4, ringPx: null, pattern: "solid" },
  elevator: { geometryKind: "lift", colour: "#10b981", widthPx: 4, ringPx: null, pattern: "solid" },
  portal: { geometryKind: "rings", colour: "#c084fc", widthPx: 0, ringPx: 12, pattern: "solid" },
  crossing: { geometryKind: "ground", colour: "#14b8a6", widthPx: 4, ringPx: null, pattern: "dashed" },
  hearthstone: { geometryKind: "rings", colour: "#22c55e", widthPx: 0, ringPx: 14, pattern: "solid" },
};

/**
 * Create a synthetic stop.
 *
 * @param index - Zero-based stop index.
 * @param label - Optional stop label.
 * @returns Synthetic {@link RouteStop}.
 */
function makeStop(index: number, label: string | null = `Stop ${String(index + 1)}`): RouteStop {
  return {
    id: `id-${String(index)}`,
    point: { mapId: 9001, x: index * 10, y: index * 20, z: null },
    label,
    source: "map",
  };
}

/**
 * Create a plain-object fake {@link RouteStore} for synchronous `svelte/server` rendering tests.
 *
 * @param overrides - Partial store state overrides.
 * @returns Fake {@link RouteStore}.
 */
function makeFakeStore(
  overrides: Partial<{
    stops: readonly RouteStop[];
    status: RouteStatus;
    response: RouteResponseDto | null;
    selectedVariant: VariantKind;
    hoveredLeg: number | null;
    selectedLeg: number | null;
    error: RouteMessage | null;
    errorStops: readonly number[];
    pickMode: boolean;
    options: { readonly avoidSteep: boolean; readonly useHearthstone: boolean };
    profileId: number | null;
    skippedLegs: readonly number[];
    retryable: boolean;
  }> = {},
): RouteStore {
  return {
    stops: overrides.stops ?? [],
    status: overrides.status ?? "idle",
    response: overrides.response ?? null,
    selectedVariant: overrides.selectedVariant ?? "fastest",
    hoveredLeg: overrides.hoveredLeg ?? null,
    selectedLeg: overrides.selectedLeg ?? null,
    error: overrides.error ?? null,
    errorStops: overrides.errorStops ?? [],
    pickMode: overrides.pickMode ?? false,
    options: overrides.options ?? { avoidSteep: false, useHearthstone: true },
    profileId: overrides.profileId ?? null,
    skippedLegs: overrides.skippedLegs ?? [],
    retryable: overrides.retryable ?? false,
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

describe("RoutePanelView server rendering", () => {
  it("renders the empty state when fewer than two stops exist", () => {
    const store = makeFakeStore({ stops: [makeStop(0, "Goldshire")], status: "idle" });
    const { body } = render(RoutePanelView, {
      props: { store, styles: FAKE_STYLES, tr: trEn, ctx: EN_CTX, locale: "en", onClose: () => {} },
    });

    expect(body).toContain(trEn("route.panel.empty"));
    expect(body).toContain(trEn("route.panel.hint"));
    expect(body).toContain(trEn("route.legend.title"));
  });

  it("renders the requesting state while a route calculation is in flight", () => {
    const store = makeFakeStore({ stops: [makeStop(0), makeStop(1)], status: "requesting" });
    const { body } = render(RoutePanelView, {
      props: { store, styles: FAKE_STYLES, tr: trEn, ctx: EN_CTX, locale: "en", onClose: () => {} },
    });

    expect(body).toContain(trEn("route.panel.requesting"));
    expect(body).not.toContain("data-route-step=");
  });

  it("renders comparison cards with sameAs and unavailable states plus step rows", () => {
    const response = loadFixture("transports.json");
    const store = makeFakeStore({
      stops: [makeStop(0, "Start"), makeStop(1, "Mid"), makeStop(2, "End")],
      status: "ready",
      response,
      selectedVariant: "fastest",
    });
    const { body } = render(RoutePanelView, {
      props: { store, styles: FAKE_STYLES, tr: trEn, ctx: EN_CTX, locale: "en", onClose: () => {} },
    });

    expect(body).toContain('data-route-variant="fastest"');
    expect(body).toContain('data-route-variant="safer"');
    expect(body).toContain('data-route-variant="cheapest"');
    expect(body).toContain('data-route-variant="groundOnly"');
    expect(body).toContain(trEn("route.variant.sameAs", { kind: "Fastest" }));
    expect(body).toContain(trEn("route.unavailable.no_safer_route"));
    expect(body).toContain(trEn("route.unavailable.unreachable_by_ground"));
    expect(body).toContain('data-route-step="0"');
    expect(body).toContain('data-route-step="7"');
  });

  it("renders route.profile.none without a Retry button", () => {
    const store = makeFakeStore({
      stops: [makeStop(0), makeStop(1)],
      status: "error",
      error: { key: "route.profile.none", params: {} },
      retryable: false,
    });
    const { body } = render(RoutePanelView, {
      props: { store, styles: FAKE_STYLES, tr: trEn, ctx: EN_CTX, locale: "en", onClose: () => {} },
    });

    expect(body).toContain(trEn("route.profile.none"));
    expect(body).not.toContain(trEn("route.error.retry"));
  });

  it("marks E8 error stop rows and renders E9 unreachable message with no steps", () => {
    const e8Store = makeFakeStore({
      stops: [makeStop(0, "Bad Stop"), makeStop(1, "Good Stop")],
      status: "error",
      error: { key: "route.error.stop_unwalkable", params: { stop: "A", yd: 12 } },
      errorStops: [0],
      retryable: false,
    });
    const e8Html = render(RoutePanelView, {
      props: { store: e8Store, styles: FAKE_STYLES, tr: trEn, ctx: EN_CTX, locale: "en", onClose: () => {} },
    }).body;

    expect(e8Html).toContain('data-route-stop="0" data-route-stop-error="true"');
    expect(e8Html).not.toContain('data-route-stop="1" data-route-stop-error="true"');
    expect(e8Html).toContain(trEn("route.error.stop_unwalkable", { stop: "A", yd: 12 }));

    const e9Store = makeFakeStore({
      stops: [makeStop(0), makeStop(1)],
      status: "error",
      error: { key: "route.error.unreachable", params: { from: "A", to: "B", yd: 45 } },
      errorStops: [],
      retryable: false,
    });
    const e9Html = render(RoutePanelView, {
      props: { store: e9Store, styles: FAKE_STYLES, tr: trEn, ctx: EN_CTX, locale: "en", onClose: () => {} },
    }).body;

    expect(e9Html).toContain(trEn("route.error.unreachable", { from: "A", to: "B", yd: 45 }));
    expect(e9Html).not.toContain("data-route-step=");
  });

  it("renders the floor menu of a level-guessed stop and the hearthstone guessed badges", () => {
    const response = loadFixture("hearthstone-guessed-level.json");
    const store = makeFakeStore({
      stops: [makeStop(0, "Tower"), makeStop(1, "Destination")],
      status: "ready",
      response,
      selectedVariant: "fastest",
    });
    const { body } = render(RoutePanelView, {
      props: { store, styles: FAKE_STYLES, tr: trEn, ctx: EN_CTX, locale: "en", onClose: () => {} },
    });

    expect(body).toContain(trEn("route.stops.levelGuessed"));
    expect(body).toContain(trEn("route.stops.floor"));
    expect(body).toContain(trEn("route.stops.floorCurrent"));
    expect(body).toContain("+34 yd");
    expect(body).toContain(trEn("route.stops.floorTop"));
    expect(body).toContain(trEn("route.hearthstone.levelGuessed"));
    expect(body).toContain(trEn("route.hearthstone.alternatives.one", { count: 1 }));
  });

  it("uses singular warning badge wording for 1 warning and hides 0 yd on cross-map ride cards", () => {
    const response = loadFixture("danger-safer.json");
    const fastest = response.variants[0];
    if (fastest !== undefined) {
      fastest.summary.warningCodes = ["high_level_zone"];
      fastest.summary.distanceYd = 0;
    }
    const store = makeFakeStore({
      stops: [makeStop(0), makeStop(1)],
      status: "ready",
      response,
      selectedVariant: "fastest",
    });
    const { body } = render(RoutePanelView, {
      props: { store, styles: FAKE_STYLES, tr: trEn, ctx: EN_CTX, locale: "en", onClose: () => {} },
    });

    expect(body).toContain("1 warning");
    expect(body).not.toContain("1 warnings");
    expect(body).toContain("1 risky stop");
    expect(body).not.toContain("1 risky stops");
    expect(body).toContain("whitespace-nowrap");
    expect(body).not.toContain(">0 yd<");
  });

  it("stacks variant card titles above duration and metrics so Spanish labels never collide with wide durations", () => {
    const trEs = (key: RouteMessageKey, params: Readonly<Record<string, string | number>> = {}): string => {
      const template = routeEs[key];
      return template.replace(/\{(\w+)\}/g, (match, name: string) =>
        Object.hasOwn(params, name) ? String(params[name]) : match,
      );
    };
    const esCtx: MessageContext = { tr: trEs, mapName: (mapId: number) => `Mapa ${String(mapId)}` };
    const response = loadFixture("danger-safer.json");
    const cheapest = response.variants.find((variant) => variant.kind === "cheapest");
    if (cheapest !== undefined) {
      cheapest.sameAs = null;
      cheapest.summary.durationSec = 776;
    }
    const groundOnly = response.variants.find((variant) => variant.kind === "groundOnly");
    if (groundOnly !== undefined) {
      groundOnly.sameAs = null;
      groundOnly.summary.durationSec = 123;
    }
    const store = makeFakeStore({
      stops: [makeStop(0), makeStop(1)],
      status: "ready",
      response,
      selectedVariant: "fastest",
    });
    const { body } = render(RoutePanelView, {
      props: { store, styles: FAKE_STYLES, tr: trEs, ctx: esCtx, locale: "es", onClose: () => {} },
    });

    expect(body).toContain("flex flex-col gap-0.5");
    expect(body).toContain("Más barata / Eco");
    expect(body).toContain("Solo por tierra");
    expect(body).toContain("12 min 56 s");
    expect(body).toContain("2 min 3 s");
  });

  it("shows an inline hint when useHearthstone is on while the active profile has hearthstone disabled", () => {
    const fakeProfiles: ProfileController = {
      profiles: [
        {
          id: 1,
          name: "Walker",
          faction: "alliance",
          level: 10,
          movementMode: "walk",
          speedBonusPct: 0,
          lockedTaxiNodeIds: [],
          hearthstone: { enabled: false, npcId: null },
          enemyHubWarnings: true,
          isDefault: true,
          createdAt: "2026-01-01T00:00:00.000Z",
          updatedAt: "2026-01-01T00:00:00.000Z",
        },
      ],
      listStatus: "ready",
      catalog: null,
      catalogStatus: "idle",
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
    const store = makeFakeStore({
      stops: [makeStop(0), makeStop(1)],
      status: "idle",
      options: { avoidSteep: false, useHearthstone: true },
      profileId: 1,
    });
    const { body } = render(RoutePanelView, {
      props: {
        store,
        profiles: fakeProfiles,
        styles: FAKE_STYLES,
        tr: trEn,
        ctx: EN_CTX,
        locale: "en",
        onClose: () => {},
      },
    });

    expect(body).toContain('data-hearthstone-hint="true"');
    expect(body).toContain(trEn("route.options.hearthstoneHint"));
  });

  it("shows the Retry button only when store.retryable is true", () => {
    const retryStore = makeFakeStore({
      stops: [makeStop(0), makeStop(1)],
      status: "error",
      error: { key: "route.error.route_timeout", params: {} },
      retryable: true,
    });
    const retryHtml = render(RoutePanelView, {
      props: { store: retryStore, styles: FAKE_STYLES, tr: trEn, ctx: EN_CTX, locale: "en", onClose: () => {} },
    }).body;
    expect(retryHtml).toContain(trEn("route.error.retry"));

    const nonRetryStore = makeFakeStore({
      stops: [makeStop(0), makeStop(1)],
      status: "error",
      error: { key: "route.error.invalid_request", params: {} },
      retryable: false,
    });
    const nonRetryHtml = render(RoutePanelView, {
      props: { store: nonRetryStore, styles: FAKE_STYLES, tr: trEn, ctx: EN_CTX, locale: "en", onClose: () => {} },
    }).body;
    expect(nonRetryHtml).not.toContain(trEn("route.error.retry"));
  });
});

describe("StopList 8-stop limit", () => {
  it("enables the add control at 7 stops and disables it with route.stops.limit at 8 stops", () => {
    const sevenRows = buildStopRows(
      Array.from({ length: 7 }, (_, index) => makeStop(index)),
      null,
      [],
    );
    const sevenHtml = render(StopList, {
      props: {
        rows: sevenRows,
        pickMode: false,
        tr: trEn,
        onTogglePickMode: () => {},
        onRemove: () => {},
        onMove: () => {},
        onReverse: () => {},
        onClear: () => {},
        onChooseFloor: () => {},
      },
    }).body;

    expect(sevenHtml).toContain(trEn("route.stops.addOnMap"));
    expect(sevenHtml).not.toContain(trEn("route.stops.limit"));
    expect(sevenHtml).not.toMatch(/<button[^>]*\sdisabled=""[^>]*>[\s\S]*?Add on map/);

    const eightRows = buildStopRows(
      Array.from({ length: 8 }, (_, index) => makeStop(index)),
      null,
      [],
    );
    const eightHtml = render(StopList, {
      props: {
        rows: eightRows,
        pickMode: false,
        tr: trEn,
        onTogglePickMode: () => {},
        onRemove: () => {},
        onMove: () => {},
        onReverse: () => {},
        onClear: () => {},
        onChooseFloor: () => {},
      },
    }).body;

    expect(eightHtml).toContain(trEn("route.stops.limit"));
    expect(eightHtml).toMatch(/<button[^>]*\sdisabled=""[^>]*>[\s\S]*?At most 8 stops\./);
  });
});
