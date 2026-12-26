import type { RouteCatalogDto } from "@wowmap/api-client";
import { render } from "svelte/server";
import { describe, expect, it } from "vitest";
import routeEn from "$lib/i18n/route.en.json";
import type { ProfileController } from "$lib/route/profile-controller.svelte";
import { KNOWN_PROFILE_PATHS, emptyForm, fieldProblems, type ProfileFormValues } from "$lib/route/profile-form";
import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
import ProfileEditorForm from "./ProfileEditorForm.svelte";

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

/** Synthetic route catalog for editor rendering tests. */
const FAKE_CATALOG: RouteCatalogDto = {
  generation: "gen-1",
  build: "1.12.1",
  importedAt: "2026-01-01T00:00:00.000Z",
  faction: "alliance",
  taxiNodes: [
    { id: 10, name: "Example Ridge", mapId: 9001, x: 0, y: 0, z: 0, factionMask: 1, onGrid: true },
    { id: 20, name: "Example Harbor", mapId: 9002, x: 0, y: 0, z: 0, factionMask: 1, onGrid: false },
  ],
  innkeepers: [
    {
      npcId: 501,
      name: "Example Innkeeper",
      faction: "alliance",
      mapId: 9001,
      x: 0,
      y: 0,
      areaName: "Example Glades",
    },
  ],
};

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
    catalog: overrides.catalog === undefined ? FAKE_CATALOG : overrides.catalog,
    catalogStatus: overrides.catalogStatus ?? "ready",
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
 * Create valid {@link ProfileFormValues} with optional overrides.
 *
 * @param overrides - Partial overrides.
 * @returns Form values.
 */
function makeValues(overrides: Partial<ProfileFormValues> = {}): ProfileFormValues {
  return {
    ...emptyForm(false),
    name: "Example Hero",
    ...overrides,
  };
}

describe("ProfileEditor server rendering", () => {
  it("shows the on-foot speed bonus field for walk and hides it for mount60", () => {
    const controller = makeFakeController();

    const walkHtml = render(ProfileEditorForm, {
      props: {
        values: makeValues({ movementMode: "walk", speedBonusPct: 15 }),
        controller,
        tr: trEn,
        mapName: (id) => `Map ${String(id)}`,
        onChange: () => {},
        onSave: () => {},
        onCancel: () => {},
      },
    }).body;
    expect(walkHtml).toContain('data-profile-field="speedBonusPct"');
    expect(walkHtml).toContain(trEn("route.profile.speedBonus"));

    const mountHtml = render(ProfileEditorForm, {
      props: {
        values: makeValues({ movementMode: "mount60", speedBonusPct: 15 }),
        controller,
        tr: trEn,
        mapName: (id) => `Map ${String(id)}`,
        onChange: () => {},
        onSave: () => {},
        onCancel: () => {},
      },
    }).body;
    expect(mountHtml).not.toContain('data-profile-field="speedBonusPct"');
    expect(mountHtml).not.toContain(trEn("route.profile.speedBonus"));
  });

  it("shows route.profile.catalogMissing in both lists on E16 and keeps Save enabled for valid values", () => {
    const controller = makeFakeController({ catalog: null, catalogStatus: "missing" });
    const { body } = render(ProfileEditorForm, {
      props: {
        values: makeValues(),
        controller,
        tr: trEn,
        mapName: (id) => `Map ${String(id)}`,
        onChange: () => {},
        onSave: () => {},
        onCancel: () => {},
      },
    });

    expect(body).toContain('data-profile-flight-catalog-missing="true"');
    expect(body).toContain('data-profile-inn-catalog-missing="true"');
    expect(body.split(trEn("route.profile.catalogMissing")).length - 1).toBe(2);
    expect(body).not.toMatch(/<button[^>]*type="submit"[^>]*\sdisabled=""/);
  });

  it("renders each E6 problem under its field and unknown paths in the form-level list", () => {
    const problems = fieldProblems(
      [
        { path: "name", problem: "length" },
        { path: "level", problem: "range" },
        { path: "hearthstone.npcId", problem: "hearthstone_npc_required" },
        { path: "lockedTaxiNodeIds.1", problem: "unknown_taxi_node" },
        { path: "unknownField", problem: "required" },
      ],
      KNOWN_PROFILE_PATHS,
    );
    const controller = makeFakeController({
      problems,
      sentLockedTaxiNodeIds: [10, 20],
    });

    const { body } = render(ProfileEditorForm, {
      props: {
        values: makeValues({ lockedTaxiNodeIds: new Set([10, 20]) }),
        controller,
        tr: trEn,
        mapName: (id) => `Map ${String(id)}`,
        onChange: () => {},
        onSave: () => {},
        onCancel: () => {},
      },
    });

    expect(body).toContain(trEn("route.profile.problem.length"));
    expect(body).toContain(trEn("route.profile.problem.range"));
    expect(body).toContain(trEn("route.profile.problem.hearthstone_npc_required"));
    expect(body).toContain(trEn("route.profile.problem.unknown_taxi_node"));
    expect(body).toContain('data-profile-form-errors="true"');
    expect(body).toContain(trEn("route.profile.problem.required"));
    expect(body).toContain(trEn("route.profile.offGrid"));
    expect(body).toContain("Example Innkeeper - Example Glades (Map 9001)");
  });

  it("disables Save when client validation fails", () => {
    const controller = makeFakeController();
    const { body } = render(ProfileEditorForm, {
      props: {
        values: makeValues({ name: "" }),
        controller,
        tr: trEn,
        mapName: (id) => `Map ${String(id)}`,
        onChange: () => {},
        onSave: () => {},
        onCancel: () => {},
      },
    });

    expect(body).toMatch(/<button[^>]*disabled=""[^>]*>[\s\S]*?Save/);
  });
});
