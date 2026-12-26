import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import type { ProfileDto, RouteResponseDto } from "@wowmap/api-client";
import { render } from "svelte/server";
import { describe, expect, it } from "vitest";
import routeEn from "$lib/i18n/route.en.json";
import type { ProfileController } from "$lib/route/profile-controller.svelte";
import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
import type { MessageContext } from "$lib/route/route-messages";
import type { RouteStore } from "$lib/route/route-store.svelte";
import ProfileSection from "./ProfileSection.svelte";
import RoutePanelView from "./RoutePanelView.svelte";

/** Directory holding the C5 golden route fixtures. */
const FIXTURES_DIR = resolve(process.cwd(), "../../api/test/fixtures/route");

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

/**
 * Create a synthetic {@link ProfileDto}.
 *
 * @param id - Profile id.
 * @param name - Profile display name.
 * @param isDefault - Whether the profile is the default.
 * @returns Synthetic profile DTO.
 */
function makeProfile(id: number, name: string, isDefault: boolean): ProfileDto {
  return {
    id,
    name,
    faction: "alliance",
    level: 40,
    movementMode: "walk",
    speedBonusPct: 0,
    lockedTaxiNodeIds: [],
    hearthstone: { enabled: false, npcId: null },
    enemyHubWarnings: true,
    isDefault,
    createdAt: "2026-01-01T00:00:00.000Z",
    updatedAt: "2026-01-01T00:00:00.000Z",
  };
}

/**
 * Create a plain-object fake {@link ProfileController} for synchronous `svelte/server` rendering tests.
 *
 * @param overrides - Partial controller overrides.
 * @returns Fake {@link ProfileController}.
 */
function makeFakeController(overrides: Partial<ProfileController> = {}): ProfileController {
  return {
    profiles: overrides.profiles ?? [],
    listStatus: overrides.listStatus ?? "ready",
    catalog: overrides.catalog ?? null,
    catalogStatus: overrides.catalogStatus ?? "idle",
    problems: overrides.problems ?? { byPath: new Map(), formLevel: [] },
    sentLockedTaxiNodeIds: overrides.sentLockedTaxiNodeIds ?? [],
    saving: overrides.saving ?? false,
    load: () => Promise.resolve(),
    loadCatalog: () => Promise.resolve(),
    ensureCatalog: () => Promise.resolve(),
    save: () => Promise.resolve(null),
    remove: () => Promise.resolve(false),
    innkeeperName: overrides.innkeeperName ?? (() => null),
    setLocale: () => {},
    clearProblems: () => {},
    dispose: () => {},
  };
}

/**
 * Create a plain-object fake {@link RouteStore} for `RoutePanelView` rendering tests.
 *
 * @param overrides - Partial store overrides.
 * @returns Fake {@link RouteStore}.
 */
function makeFakeStore(overrides: Partial<RouteStore> = {}): RouteStore {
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

describe("ProfileSection server rendering", () => {
  it("shows route.profile.none and the Create profile button when the profile list is empty", () => {
    const controller = makeFakeController({ profiles: [], listStatus: "ready" });
    const { body } = render(ProfileSection, {
      props: {
        controller,
        selectedProfileId: null,
        tr: trEn,
        mapName: (id: number) => EN_CTX.mapName(id),
        onSelectProfile: () => {},
      },
    });

    expect(body).toContain('data-profile-empty="true"');
    expect(body).toContain(trEn("route.profile.none"));
    expect(body).toContain(trEn("route.profile.create"));
    expect(body).not.toContain("<select");
  });

  it("shows the create-first state in place of the error when the route store has route.profile.none", () => {
    const controller = makeFakeController({ profiles: [], listStatus: "ready" });
    const store = makeFakeStore({
      status: "error",
      error: { key: "route.profile.none", params: {} },
      retryable: false,
    });
    const { body } = render(RoutePanelView, {
      props: {
        store,
        profiles: controller,
        styles: null,
        tr: trEn,
        ctx: EN_CTX,
        onClose: () => {},
      },
    });

    expect(body).toContain('data-profile-empty="true"');
    expect(body).toContain(trEn("route.profile.none"));
    expect(body).toContain(trEn("route.profile.create"));
    expect(body).not.toContain('role="alert"');
    expect(body).not.toContain(trEn("route.error.retry"));
  });

  it("marks the default profile in the selector", () => {
    const controller = makeFakeController({
      profiles: [makeProfile(1, "Example Main", true), makeProfile(2, "Example Alt", false)],
      listStatus: "ready",
    });
    const { body } = render(ProfileSection, {
      props: {
        controller,
        selectedProfileId: 2,
        tr: trEn,
        mapName: (id: number) => EN_CTX.mapName(id),
        onSelectProfile: () => {},
      },
    });

    expect(body).toContain(`Example Main ${trEn("route.profile.default")}`);
    expect(body).toContain(">Example Alt<");
    expect(body).not.toContain(`Example Alt ${trEn("route.profile.default")}`);
  });

  it("supplies innkeeperName from the controller to StepList hearthstone steps", () => {
    const response = JSON.parse(
      readFileSync(resolve(FIXTURES_DIR, "hearthstone-guessed-level.json"), "utf8"),
    ) as RouteResponseDto;

    const store = makeFakeStore({
      stops: [
        { id: "s0", point: { mapId: 9001, x: 0, y: 0, z: null }, label: "Start", source: "map" },
        { id: "s1", point: { mapId: 9001, x: 10, y: 10, z: null }, label: "End", source: "map" },
      ],
      status: "ready",
      response,
      selectedVariant: "fastest",
    });

    const namedController = makeFakeController({
      profiles: [makeProfile(1, "Example Main", true)],
      innkeeperName: () => "Example Tavern",
    });
    const namedHtml = render(RoutePanelView, {
      props: {
        store,
        profiles: namedController,
        styles: null,
        tr: trEn,
        ctx: EN_CTX,
        onClose: () => {},
      },
    }).body;
    expect(namedHtml).toContain(trEn("route.step.hearth", { inn: "Example Tavern" }));

    const missingController = makeFakeController({
      profiles: [makeProfile(1, "Example Main", true)],
      catalogStatus: "missing",
      innkeeperName: () => null,
    });
    const unnamedHtml = render(RoutePanelView, {
      props: {
        store,
        profiles: missingController,
        styles: null,
        tr: trEn,
        ctx: EN_CTX,
        onClose: () => {},
      },
    }).body;
    expect(unnamedHtml).toContain(trEn("route.step.hearthUnnamed"));
  });
});
