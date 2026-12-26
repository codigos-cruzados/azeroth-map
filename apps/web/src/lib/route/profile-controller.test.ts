import {
  ApiError,
  type ApiErrorDetail,
  type Faction,
  type ProfileDto,
  type ProfileInput,
  type RequestOptions,
  type RouteCatalogDto,
} from "@wowmap/api-client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { log } from "../log";
import { createProfileController, type ProfileControllerDeps } from "./profile-controller.svelte";
import { emptyForm, toProfileInput, type ProfileFormValues } from "./profile-form";
import type { RouteMessage } from "./route-messages";

/** Deferred promise handle for controlling fake API responses. */
interface Deferred<T> {
  readonly promise: Promise<T>;
  readonly resolve: (value: T) => void;
  readonly reject: (reason: unknown) => void;
}

/**
 * Create a manually resolvable promise.
 *
 * @returns Deferred promise handle.
 */
function createDeferred<T>(): Deferred<T> {
  let resolveFn!: (value: T) => void;
  let rejectFn!: (reason: unknown) => void;
  const promise = new Promise<T>((resolve, reject) => {
    resolveFn = resolve;
    rejectFn = reject;
  });
  return { promise, resolve: resolveFn, reject: rejectFn };
}

/**
 * Build an {@link ApiError} with the given HTTP status, code, and optional details.
 *
 * @param status - HTTP status code.
 * @param code - Machine-readable API error code.
 * @param details - Optional structured details.
 * @returns Constructed {@link ApiError}.
 */
function makeApiError(status: number, code: string, details: readonly ApiErrorDetail[] = []): ApiError {
  return new ApiError({
    status,
    code,
    method: "POST",
    path: "/api/profiles",
    traceId: "00000000000000000000000000000001",
    message: code,
    details,
    requestId: null,
  });
}

/**
 * Create a synthetic {@link ProfileDto}.
 *
 * @param id - Profile id.
 * @param overrides - Optional overrides.
 * @returns Synthetic profile DTO.
 */
function makeProfile(id: number, overrides: Partial<ProfileDto> = {}): ProfileDto {
  return {
    id,
    name: `Example Hero ${String(id)}`,
    faction: "alliance",
    level: 40,
    movementMode: "walk",
    speedBonusPct: 0,
    lockedTaxiNodeIds: [],
    hearthstone: { enabled: false, npcId: null },
    enemyHubWarnings: true,
    isDefault: id === 1,
    createdAt: "2026-01-01T00:00:00.000Z",
    updatedAt: "2026-01-01T00:00:00.000Z",
    ...overrides,
  };
}

/**
 * Create a synthetic {@link RouteCatalogDto} for a faction.
 *
 * @param faction - Player faction.
 * @returns Synthetic catalog DTO.
 */
function makeCatalog(faction: Faction): RouteCatalogDto {
  return {
    generation: "gen-1",
    build: "1.12.1",
    importedAt: "2026-01-01T00:00:00.000Z",
    faction,
    taxiNodes: [
      { id: 101, name: `Example Post (${faction})`, mapId: 9001, x: 10, y: 20, z: 0, factionMask: 1, onGrid: true },
    ],
    innkeepers: [{ npcId: 5001, name: `Example Inn (${faction})`, faction, mapId: 9001, x: 10, y: 20 }],
  };
}

/** Options for {@link makeDeps}. */
interface MakeDepsOptions {
  /** Initial `store.profileId` value. */
  readonly initialProfileId?: number | null;
  /** Partial fake API client overrides. */
  readonly client?: Partial<ProfileControllerDeps["client"]>;
}

/**
 * Create a fake {@link ProfileControllerDeps} bundle with recorded calls.
 *
 * @param overrides - Optional client and store overrides.
 * @returns Deps plus recorded notifications and fake store state.
 */
function makeDeps(overrides: MakeDepsOptions = {}): {
  deps: ProfileControllerDeps;
  notifications: RouteMessage[];
  storeState: { profileId: number | null; selectedCalls: (number | null)[] };
} {
  const notifications: RouteMessage[] = [];
  const storeState = {
    profileId: overrides.initialProfileId ?? null,
    selectedCalls: [] as (number | null)[],
  };

  const client: ProfileControllerDeps["client"] = {
    listProfiles: overrides.client?.listProfiles ?? (() => Promise.resolve([])),
    createProfile:
      overrides.client?.createProfile ?? ((input) => Promise.resolve(makeProfile(1, { name: input.name }))),
    updateProfile:
      overrides.client?.updateProfile ?? ((id, input) => Promise.resolve(makeProfile(id, { name: input.name }))),
    deleteProfile: overrides.client?.deleteProfile ?? (() => Promise.resolve()),
    getRouteCatalog: overrides.client?.getRouteCatalog ?? ((faction) => Promise.resolve(makeCatalog(faction))),
  };

  const deps: ProfileControllerDeps = {
    client,
    store: {
      get profileId() {
        return storeState.profileId;
      },
      selectProfile(id: number | null) {
        storeState.profileId = id;
        storeState.selectedCalls.push(id);
      },
    },
    notify(message) {
      notifications.push(message);
    },
  };

  return { deps, notifications, storeState };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("createProfileController", () => {
  it("save creates a profile with toProfileInput, re-lists, selects the saved id, and logs id without field values", async () => {
    const infoSpy = vi.spyOn(log, "info").mockImplementation(() => {});
    const createdDto = makeProfile(7, { name: "Example Scout", faction: "horde", level: 55 });
    let capturedInput: ProfileInput | null = null;
    let listCalls = 0;

    const { deps, notifications, storeState } = makeDeps({
      client: {
        createProfile: (input) => {
          capturedInput = input;
          return Promise.resolve(createdDto);
        },
        listProfiles: () => {
          listCalls += 1;
          return Promise.resolve([createdDto]);
        },
      },
    });

    const controller = createProfileController(deps);
    const values: ProfileFormValues = {
      ...emptyForm(true),
      name: "  Example Scout  ",
      faction: "horde",
      level: 55,
      lockedTaxiNodeIds: new Set([30, 10]),
    };

    const saved = await controller.save(values, null);

    expect(saved).toEqual(createdDto);
    expect(capturedInput).toEqual(toProfileInput(values));
    expect(listCalls).toBe(1);
    expect(storeState.profileId).toBe(7);
    expect(controller.profiles).toEqual([createdDto]);
    expect(notifications).toContainEqual({ key: "route.profile.saved", params: {} });
    expect(infoSpy).toHaveBeenCalledWith("route.profile.saved", { profile_id: 7, operation: "create" });
  });

  it("save updates an existing profile with updateProfile, re-lists, and keeps the updated id selected", async () => {
    const infoSpy = vi.spyOn(log, "info").mockImplementation(() => {});
    const updatedDto = makeProfile(3, { name: "Example Guard", level: 60 });
    let capturedId: number | null = null;
    let capturedInput: ProfileInput | null = null;

    const { deps, storeState } = makeDeps({
      initialProfileId: 3,
      client: {
        updateProfile: (id, input) => {
          capturedId = id;
          capturedInput = input;
          return Promise.resolve(updatedDto);
        },
        listProfiles: () => Promise.resolve([updatedDto]),
      },
    });

    const controller = createProfileController(deps);
    const values: ProfileFormValues = { ...emptyForm(false), name: "Example Guard", level: 60 };
    const saved = await controller.save(values, 3);

    expect(saved).toEqual(updatedDto);
    expect(capturedId).toBe(3);
    expect(capturedInput).toEqual(toProfileInput(values));
    expect(storeState.profileId).toBe(3);
    expect(infoSpy).toHaveBeenCalledWith("route.profile.saved", { profile_id: 3, operation: "update" });
  });

  it("populates problems and keeps the selection on E6 invalid_profile", async () => {
    const warnSpy = vi.spyOn(log, "warn").mockImplementation(() => {});
    const { deps, storeState } = makeDeps({
      initialProfileId: 2,
      client: {
        updateProfile: () =>
          Promise.reject(
            makeApiError(400, "invalid_profile", [
              { path: "name", problem: "length" },
              { path: "lockedTaxiNodeIds.1", problem: "unknown_taxi_node" },
              { path: "unexpected", problem: "required" },
            ]),
          ),
      },
    });

    const controller = createProfileController(deps);
    const values: ProfileFormValues = {
      ...emptyForm(false),
      name: "Example",
      lockedTaxiNodeIds: new Set([20, 10]),
    };
    const saved = await controller.save(values, 2);

    expect(saved).toBeNull();
    expect(storeState.profileId).toBe(2);
    expect(storeState.selectedCalls).toEqual([]);
    expect(controller.problems.byPath.get("name")).toEqual(["length"]);
    expect(controller.problems.byPath.get("lockedTaxiNodeIds.1")).toEqual(["unknown_taxi_node"]);
    expect(controller.problems.formLevel).toEqual(["required"]);
    expect(controller.sentLockedTaxiNodeIds).toEqual([10, 20]);
    expect(warnSpy).toHaveBeenCalledWith("route.profile.save_failed", { code: "invalid_profile", http_status: 400 });
  });

  it("notifies route.error.profile_not_found on E4 when updating a deleted profile", async () => {
    const { deps, notifications, storeState } = makeDeps({
      initialProfileId: 9,
      client: {
        updateProfile: () => Promise.reject(makeApiError(404, "profile_not_found")),
      },
    });

    const controller = createProfileController(deps);
    const saved = await controller.save({ ...emptyForm(false), name: "Example" }, 9);

    expect(saved).toBeNull();
    expect(storeState.profileId).toBe(9);
    expect(notifications).toContainEqual({ key: "route.error.profile_not_found", params: {} });
  });

  it("remove notifies route.profile.isDefault on E5 profile_is_default", async () => {
    const warnSpy = vi.spyOn(log, "warn").mockImplementation(() => {});
    const { deps, notifications } = makeDeps({
      initialProfileId: 1,
      client: {
        deleteProfile: () => Promise.reject(makeApiError(409, "profile_is_default")),
      },
    });

    const controller = createProfileController(deps);
    const deleted = await controller.remove(1);

    expect(deleted).toBe(false);
    expect(notifications).toContainEqual({ key: "route.profile.isDefault", params: {} });
    expect(warnSpy).toHaveBeenCalledWith("route.profile.save_failed", { code: "profile_is_default", http_status: 409 });
  });

  it("remove deletes a non-default profile, re-lists, and resets a removed selection to null", async () => {
    const infoSpy = vi.spyOn(log, "info").mockImplementation(() => {});
    const remaining = [makeProfile(1, { isDefault: true })];
    const { deps, storeState } = makeDeps({
      initialProfileId: 2,
      client: {
        deleteProfile: () => Promise.resolve(),
        listProfiles: () => Promise.resolve(remaining),
      },
    });

    const controller = createProfileController(deps);
    const deleted = await controller.remove(2);

    expect(deleted).toBe(true);
    expect(controller.profiles).toEqual(remaining);
    expect(storeState.profileId).toBeNull();
    expect(infoSpy).toHaveBeenCalledWith("route.profile.saved", { profile_id: 2, operation: "delete" });
  });

  it("load resets a stored profileId missing from the list to null", async () => {
    const { deps, storeState } = makeDeps({
      initialProfileId: 99,
      client: {
        listProfiles: () => Promise.resolve([makeProfile(1, { isDefault: true })]),
      },
    });

    const controller = createProfileController(deps);
    await controller.load();

    expect(controller.listStatus).toBe("ready");
    expect(storeState.profileId).toBeNull();
    expect(storeState.selectedCalls).toEqual([null]);
  });

  it("aborts the older catalog request on faction change and sets catalogStatus = missing on E16", async () => {
    const warnSpy = vi.spyOn(log, "warn").mockImplementation(() => {});
    const firstDeferred = createDeferred<RouteCatalogDto>();
    const secondDeferred = createDeferred<RouteCatalogDto>();
    const signals: (AbortSignal | undefined)[] = [];

    const { deps } = makeDeps({
      client: {
        getRouteCatalog: (faction: Faction, opts?: RequestOptions) => {
          signals.push(opts?.signal);
          if (faction === "alliance") {
            return firstDeferred.promise;
          }
          return secondDeferred.promise;
        },
      },
    });

    const controller = createProfileController(deps);
    const allianceReq = controller.loadCatalog("alliance");
    const hordeReq = controller.loadCatalog("horde");

    expect(signals[0]?.aborted).toBe(true);
    expect(signals[1]?.aborted).toBe(false);

    firstDeferred.resolve(makeCatalog("alliance"));
    await allianceReq;
    expect(controller.catalog).toBeNull();

    secondDeferred.reject(makeApiError(503, "route_data_unavailable"));
    await hordeReq;

    expect(controller.catalogStatus).toBe("missing");
    expect(controller.catalog).toBeNull();
    expect(controller.innkeeperName(5001)).toBeNull();
    expect(warnSpy).toHaveBeenCalledWith("route.catalog.failed", { code: "route_data_unavailable" });
  });

  it("returns the catalog innkeeper name when loaded and null for unknown ids", async () => {
    const { deps } = makeDeps({
      client: {
        listProfiles: () => Promise.resolve([makeProfile(1, { faction: "alliance", isDefault: true })]),
        getRouteCatalog: (faction) => Promise.resolve(makeCatalog(faction)),
      },
    });

    const controller = createProfileController(deps);
    await controller.load();

    expect(controller.innkeeperName(5001)).toBe("Example Inn (alliance)");
    expect(controller.innkeeperName(9999)).toBeNull();
  });

  it("ensureCatalog retries a faction whose earlier catalog fetch was aborted", async () => {
    const firstAlliance = createDeferred<RouteCatalogDto>();
    const hordeDeferred = createDeferred<RouteCatalogDto>();
    const requestedFactions: Faction[] = [];

    const { deps } = makeDeps({
      client: {
        getRouteCatalog: (faction: Faction) => {
          requestedFactions.push(faction);
          if (requestedFactions.length === 1) {
            return firstAlliance.promise;
          }
          if (faction === "horde") {
            return hordeDeferred.promise;
          }
          return Promise.resolve(makeCatalog(faction));
        },
      },
    });

    const controller = createProfileController(deps);
    const abortedAlliance = controller.loadCatalog("alliance");
    const hordeReq = controller.loadCatalog("horde");

    firstAlliance.resolve(makeCatalog("alliance"));
    await abortedAlliance;
    hordeDeferred.resolve(makeCatalog("horde"));
    await hordeReq;

    await controller.ensureCatalog("alliance");
    expect(requestedFactions).toEqual(["alliance", "horde", "alliance"]);
    expect(controller.catalog?.faction).toBe("alliance");

    await controller.ensureCatalog("alliance");
    expect(requestedFactions).toEqual(["alliance", "horde", "alliance"]);
  });

  it("dispose aborts in-flight list and catalog requests and ignores late resolutions", async () => {
    const listDeferred = createDeferred<ProfileDto[]>();
    const catalogDeferred = createDeferred<RouteCatalogDto>();
    let listSignal: AbortSignal | undefined;
    let catalogSignal: AbortSignal | undefined;
    let listCalls = 0;
    let catalogCalls = 0;
    let createCalls = 0;
    let deleteCalls = 0;

    const { deps, storeState } = makeDeps({
      initialProfileId: 99,
      client: {
        listProfiles: (opts?: RequestOptions) => {
          listCalls += 1;
          listSignal = opts?.signal;
          return listDeferred.promise;
        },
        getRouteCatalog: (_faction: Faction, opts?: RequestOptions) => {
          catalogCalls += 1;
          catalogSignal = opts?.signal;
          return catalogDeferred.promise;
        },
        createProfile: () => {
          createCalls += 1;
          return Promise.resolve(makeProfile(1));
        },
        deleteProfile: () => {
          deleteCalls += 1;
          return Promise.resolve();
        },
      },
    });

    const controller = createProfileController(deps);
    const loadReq = controller.load();
    const catalogReq = controller.loadCatalog("alliance");

    controller.dispose();

    expect(listSignal?.aborted).toBe(true);
    expect(catalogSignal?.aborted).toBe(true);

    listDeferred.resolve([makeProfile(1, { isDefault: true })]);
    catalogDeferred.resolve(makeCatalog("alliance"));
    await loadReq;
    await catalogReq;

    expect(controller.profiles).toEqual([]);
    expect(controller.listStatus).toBe("loading");
    expect(controller.catalog).toBeNull();
    expect(controller.catalogStatus).toBe("loading");
    expect(storeState.selectedCalls).toEqual([]);

    await controller.load();
    await controller.loadCatalog("horde");
    const saved = await controller.save({ ...emptyForm(false), name: "Example" }, null);
    const removed = await controller.remove(1);

    expect(saved).toBeNull();
    expect(removed).toBe(false);
    expect(listCalls).toBe(1);
    expect(catalogCalls).toBe(1);
    expect(createCalls).toBe(0);
    expect(deleteCalls).toBe(0);
  });

  it("passes active locale to getRouteCatalog and re-fetches when setLocale switches languages", async () => {
    let locale: "en" | "es" = "en";
    const calls: { faction: Faction; lang: "en" | "es" | undefined }[] = [];
    const { deps } = makeDeps({
      client: {
        listProfiles: () => Promise.resolve([makeProfile(1, { faction: "horde", isDefault: true })]),
        getRouteCatalog: (faction: Faction, opts?: RequestOptions & { readonly lang?: "en" | "es" }) => {
          calls.push({ faction, lang: opts?.lang });
          return Promise.resolve(makeCatalog(faction));
        },
      },
    });

    const controller = createProfileController({ ...deps, getLocale: () => locale });
    await controller.load();
    expect(calls).toEqual([{ faction: "horde", lang: "en" }]);

    // Calling setLocale with the current locale is a no-op.
    controller.setLocale("en");
    expect(calls).toHaveLength(1);

    // Switching locale invalidates attemptedFactions and re-fetches with the new language.
    locale = "es";
    controller.setLocale("es");
    await Promise.resolve();
    expect(calls).toEqual([
      { faction: "horde", lang: "en" },
      { faction: "horde", lang: "es" },
    ]);
  });
});
