/**
 * Reactive controller for character profiles and route-data catalogs. Owns every profile API call, in-flight request
 * cancellation, stale selection reset, E6 problem mapping, and innkeeper name lookup so UI components stay pure and
 * synchronously renderable under `svelte/server`.
 */
import {
  ApiError,
  NetworkError,
  isAbortError,
  type ApiClient,
  type Faction,
  type ProfileDto,
  type RouteCatalogDto,
} from "@wowmap/api-client";
import { log } from "../log";
import type { Locale } from "../i18n/i18n.svelte";
import {
  KNOWN_PROFILE_PATHS,
  fieldProblems,
  toProfileInput,
  type FieldProblemsResult,
  type ProfileFormValues,
} from "./profile-form";
import type { RouteMessage } from "./route-messages";
import type { RouteStore } from "./route-store.svelte";

/** Lifecycle status of the profile list request. */
export type ProfileListStatus = "idle" | "loading" | "ready" | "error";

/** Lifecycle status of the route catalog request. */
export type CatalogStatus = "idle" | "loading" | "ready" | "missing" | "error";

/** Boundary dependencies injected into {@link createProfileController}. */
export interface ProfileControllerDeps {
  /** Profile and route-catalog endpoints from `@wowmap/api-client`. */
  readonly client: Pick<
    ApiClient,
    "listProfiles" | "createProfile" | "updateProfile" | "deleteProfile" | "getRouteCatalog"
  >;
  /** Profile selection state from the route store. */
  readonly store: Pick<RouteStore, "profileId" | "selectProfile">;
  /** Displays a route-catalogue toast notification. */
  readonly notify: (message: RouteMessage) => void;
  /** Optional reader returning the active UI locale for localized catalog requests. */
  readonly getLocale?: () => Locale;
}

/** Reactive profile controller exposed to `RoutePanelView`, `ProfileSection`, and `ProfileEditor`. */
export interface ProfileController {
  /** All loaded character profiles, ordered as returned by the API. */
  readonly profiles: readonly ProfileDto[];
  /** Current status of `listProfiles()`. */
  readonly listStatus: ProfileListStatus;
  /** Latest loaded route catalog for the editor, or `null` when unavailable or unloaded. */
  readonly catalog: RouteCatalogDto | null;
  /** Current status of `getRouteCatalog(faction)`. */
  readonly catalogStatus: CatalogStatus;
  /** Validation problems from the latest failed `save()` (`E6`). */
  readonly problems: FieldProblemsResult;
  /** Sorted `lockedTaxiNodeIds` array sent in the latest `save()` call, for resolving `lockedTaxiNodeIds.<i>`. */
  readonly sentLockedTaxiNodeIds: readonly number[];
  /** `true` while a create, update, or delete request is in flight. */
  readonly saving: boolean;
  /**
   * Fetch all profiles, reset a stale `store.profileId` to `null`, and ensure the active profile's faction catalog is
   * loaded for innkeeper names.
   */
  load(): Promise<void>;
  /**
   * Fetch the flight-point and innkeeper catalog for `faction`, aborting any previous in-flight catalog request.
   *
   * @param faction - Player faction to fetch.
   */
  loadCatalog(faction: Faction): Promise<void>;
  /**
   * Ensure the innkeeper catalog for `faction` has been fetched at least once without re-fetching an already loaded
   * faction.
   *
   * @param faction - Player faction to warm.
   */
  ensureCatalog(faction: Faction): Promise<void>;
  /**
   * Create (`id === null`) or full-replace (`id !== null`) a profile, re-list profiles, select the saved profile, and
   * notify `route.profile.saved`.
   *
   * @param values - Current editor form values.
   * @param id - Existing profile id for update, or `null` for create.
   * @returns The saved {@link ProfileDto}, or `null` when the request fails or is aborted.
   */
  save(values: ProfileFormValues, id: number | null): Promise<ProfileDto | null>;
  /**
   * Delete a profile by id, re-list profiles, and clear `store.profileId` if it pointed to the removed profile.
   *
   * @param id - Profile id to delete.
   * @returns `true` when deleted, `false` on error or abort.
   */
  remove(id: number): Promise<boolean>;
  /**
   * Resolve an innkeeper NPC id to its display name from the loaded catalog, or `null` when unavailable.
   *
   * @param npcId - Innkeeper NPC identifier.
   * @returns Display name or `null`.
   */
  innkeeperName(npcId: number): string | null;
  /**
   * Switch the active catalog language; clears cached faction flags and re-fetches the active catalog when the
   * language changes.
   *
   * @param locale - New active UI locale.
   */
  setLocale(locale: Locale): void;
  /** Clear stored `E6` validation problems. */
  clearProblems(): void;
  /** Abort every in-flight request and ignore subsequent asynchronous completions. */
  dispose(): void;
}

/** Empty validation problem state. */
const EMPTY_PROBLEMS: FieldProblemsResult = {
  byPath: new Map(),
  formLevel: [],
};

/**
 * Extract a structured error code and HTTP status from an unknown caught error for logging.
 *
 * @param error - Unknown caught value.
 * @returns Error code string and numeric HTTP status (`0` for network or unknown errors).
 */
function errorLogFields(error: unknown): { readonly code: string; readonly http_status: number } {
  if (error instanceof ApiError) {
    return { code: error.code, http_status: error.status };
  }
  if (error instanceof NetworkError) {
    return { code: "network", http_status: 0 };
  }
  return { code: "unknown", http_status: 0 };
}

/**
 * Index a catalog's innkeepers by `npcId` for O(1) name lookups.
 *
 * @param catalog - Loaded route catalog.
 * @returns Map from `npcId` to display name.
 */
function indexInnkeepers(catalog: RouteCatalogDto): Map<number, string> {
  const index = new Map<number, string>();
  for (const innkeeper of catalog.innkeepers) {
    index.set(innkeeper.npcId, innkeeper.name);
  }
  return index;
}

/**
 * Create a reactive {@link ProfileController} backed by `@wowmap/api-client` and {@link RouteStore}.
 *
 * @param deps - Injected API client, route store selection port, and toast notifier.
 * @returns Controller exposing reactive state and asynchronous profile operations.
 */
export function createProfileController(deps: ProfileControllerDeps): ProfileController {
  let profiles = $state.raw<readonly ProfileDto[]>([]);
  let listStatus = $state<ProfileListStatus>("idle");
  let catalog = $state.raw<RouteCatalogDto | null>(null);
  let catalogStatus = $state<CatalogStatus>("idle");
  let problems = $state.raw<FieldProblemsResult>(EMPTY_PROBLEMS);
  let sentLockedTaxiNodeIds = $state.raw<readonly number[]>([]);
  let saving = $state(false);
  let innkeepersByFaction = $state.raw<ReadonlyMap<Faction, ReadonlyMap<number, string>>>(new Map());

  const attemptedFactions = new Set<Faction>();
  let activeLocale: Locale | null = deps.getLocale?.() ?? null;
  let listAbort: AbortController | null = null;
  let catalogAbort: AbortController | null = null;
  let disposed = false;

  /**
   * Check whether the controller has been disposed.
   *
   * @returns `true` after `dispose()` has been called.
   */
  function isDisposed(): boolean {
    return disposed;
  }

  /**
   * Resolve the currently active profile (explicitly selected, or the default profile).
   *
   * @param list - Loaded profile list.
   * @returns Active profile, or `null` when no profile applies.
   */
  function resolveActiveProfile(list: readonly ProfileDto[]): ProfileDto | null {
    if (deps.store.profileId !== null) {
      const selected = list.find((item) => item.id === deps.store.profileId);
      if (selected !== undefined) {
        return selected;
      }
    }
    return list.find((item) => item.isDefault) ?? null;
  }

  /**
   * Update the cached innkeeper map for one faction.
   *
   * @param faction - Faction key.
   * @param entries - Indexed innkeeper names, or `null` to clear the faction entry.
   */
  function setFactionInnkeepers(faction: Faction, entries: ReadonlyMap<number, string> | null): void {
    const next = new Map(innkeepersByFaction);
    if (entries === null) {
      next.delete(faction);
    } else {
      next.set(faction, entries);
    }
    innkeepersByFaction = next;
  }

  /**
   * Fetch the route catalog for `faction`, cancelling any older in-flight catalog request.
   *
   * @param faction - Player faction.
   */
  async function loadCatalog(faction: Faction): Promise<void> {
    if (disposed) {
      return;
    }
    if (catalogAbort !== null) {
      catalogAbort.abort();
    }
    const controller = new AbortController();
    catalogAbort = controller;
    catalogStatus = "loading";

    try {
      const lang = deps.getLocale?.() ?? activeLocale ?? undefined;
      const result = await deps.client.getRouteCatalog(faction, {
        signal: controller.signal,
        ...(lang === undefined ? {} : { lang }),
      });
      if (isDisposed() || controller.signal.aborted || catalogAbort !== controller) {
        return;
      }
      attemptedFactions.add(faction);
      catalog = result;
      catalogStatus = "ready";
      setFactionInnkeepers(faction, indexInnkeepers(result));
    } catch (error) {
      if (isDisposed() || controller.signal.aborted || catalogAbort !== controller || isAbortError(error)) {
        return;
      }
      attemptedFactions.add(faction);
      const { code } = errorLogFields(error);
      log.warn("route.catalog.failed", { code });
      catalog = null;
      setFactionInnkeepers(faction, null);
      if (error instanceof ApiError && error.code === "route_data_unavailable") {
        catalogStatus = "missing";
      } else {
        catalogStatus = "error";
      }
    } finally {
      if (catalogAbort === controller) {
        catalogAbort = null;
      }
    }
  }

  /**
   * Load the catalog for `faction` only if it has not been requested yet in this session.
   *
   * @param faction - Player faction.
   */
  async function ensureCatalog(faction: Faction): Promise<void> {
    if (disposed || attemptedFactions.has(faction)) {
      return;
    }
    await loadCatalog(faction);
  }

  /**
   * Fetch all profiles, reset any stale `store.profileId`, and load the active profile's faction catalog once.
   */
  async function load(): Promise<void> {
    if (disposed) {
      return;
    }
    if (listAbort !== null) {
      listAbort.abort();
    }
    const controller = new AbortController();
    listAbort = controller;
    listStatus = "loading";

    try {
      const list = await deps.client.listProfiles({ signal: controller.signal });
      if (isDisposed() || controller.signal.aborted || listAbort !== controller) {
        return;
      }
      profiles = list;
      listStatus = "ready";

      if (deps.store.profileId !== null && !list.some((item) => item.id === deps.store.profileId)) {
        deps.store.selectProfile(null);
      }

      const active = resolveActiveProfile(list);
      if (active !== null) {
        await ensureCatalog(active.faction);
      }
    } catch (error) {
      if (isDisposed() || controller.signal.aborted || listAbort !== controller || isAbortError(error)) {
        return;
      }
      listStatus = "error";
    } finally {
      if (listAbort === controller) {
        listAbort = null;
      }
    }
  }

  /**
   * Create or replace a profile, re-list profiles, select the saved profile, and notify on success.
   *
   * @param values - Form values to submit.
   * @param id - Profile id to update, or `null` to create a new profile.
   * @returns The saved profile, or `null` on failure.
   */
  async function save(values: ProfileFormValues, id: number | null): Promise<ProfileDto | null> {
    if (disposed) {
      return null;
    }
    const input = toProfileInput(values);
    const operation = id === null ? "create" : "update";
    sentLockedTaxiNodeIds = input.lockedTaxiNodeIds ?? [];
    problems = EMPTY_PROBLEMS;
    saving = true;

    try {
      const saved = id === null ? await deps.client.createProfile(input) : await deps.client.updateProfile(id, input);
      if (isDisposed()) {
        return null;
      }
      log.info("route.profile.saved", { profile_id: saved.id, operation });
      const list = await deps.client.listProfiles();
      if (isDisposed()) {
        return null;
      }
      profiles = list;
      listStatus = "ready";
      deps.store.selectProfile(saved.id);
      deps.notify({ key: "route.profile.saved", params: {} });
      await ensureCatalog(saved.faction);
      return saved;
    } catch (error) {
      if (isDisposed() || isAbortError(error)) {
        return null;
      }
      const { code, http_status } = errorLogFields(error);
      log.warn("route.profile.save_failed", { code, http_status });
      if (error instanceof ApiError && error.code === "invalid_profile") {
        problems = fieldProblems(error.details, KNOWN_PROFILE_PATHS);
      } else if (error instanceof ApiError && error.code === "profile_not_found") {
        deps.notify({ key: "route.error.profile_not_found", params: {} });
      } else if (error instanceof NetworkError) {
        deps.notify({ key: "route.error.network", params: {} });
      } else {
        deps.notify({ key: "route.error.generic", params: { code } });
      }
      return null;
    } finally {
      saving = false;
    }
  }

  /**
   * Delete a profile, re-list remaining profiles, and clear a removed selection.
   *
   * @param id - Profile id to delete.
   * @returns `true` when deleted, `false` otherwise.
   */
  async function remove(id: number): Promise<boolean> {
    if (disposed) {
      return false;
    }
    saving = true;

    try {
      await deps.client.deleteProfile(id);
      if (isDisposed()) {
        return false;
      }
      log.info("route.profile.saved", { profile_id: id, operation: "delete" });
      const list = await deps.client.listProfiles();
      if (isDisposed()) {
        return false;
      }
      profiles = list;
      listStatus = "ready";
      if (
        deps.store.profileId === id ||
        (deps.store.profileId !== null && !list.some((item) => item.id === deps.store.profileId))
      ) {
        deps.store.selectProfile(null);
      }
      return true;
    } catch (error) {
      if (isDisposed() || isAbortError(error)) {
        return false;
      }
      const { code, http_status } = errorLogFields(error);
      log.warn("route.profile.save_failed", { code, http_status });
      if (error instanceof ApiError && error.code === "profile_is_default") {
        deps.notify({ key: "route.profile.isDefault", params: {} });
      } else if (error instanceof ApiError && error.code === "profile_not_found") {
        deps.notify({ key: "route.error.profile_not_found", params: {} });
      } else if (error instanceof NetworkError) {
        deps.notify({ key: "route.error.network", params: {} });
      } else {
        deps.notify({ key: "route.error.generic", params: { code } });
      }
      return false;
    } finally {
      saving = false;
    }
  }

  /**
   * Look up an innkeeper display name from the active profile's faction catalog or the latest loaded catalog.
   *
   * @param npcId - Innkeeper NPC identifier.
   * @returns Display name or `null`.
   */
  function innkeeperName(npcId: number): string | null {
    const active = resolveActiveProfile(profiles);
    if (active !== null) {
      const factionMap = innkeepersByFaction.get(active.faction);
      if (factionMap !== undefined) {
        return factionMap.get(npcId) ?? null;
      }
    }
    if (catalog !== null) {
      const found = catalog.innkeepers.find((item) => item.npcId === npcId);
      if (found !== undefined) {
        return found.name;
      }
    }
    return null;
  }

  /**
   * Update the active catalog locale and re-fetch the active faction catalog when it changed.
   *
   * @param locale - New UI locale.
   */
  function setLocale(locale: Locale): void {
    if (disposed || locale === activeLocale) {
      return;
    }
    activeLocale = locale;
    attemptedFactions.clear();
    const targetFaction = catalog?.faction ?? resolveActiveProfile(profiles)?.faction;
    if (targetFaction !== undefined) {
      void loadCatalog(targetFaction);
    }
  }

  /** Clear stored validation problems. */
  function clearProblems(): void {
    problems = EMPTY_PROBLEMS;
  }

  /** Cancel every in-flight request and mark the controller disposed. */
  function dispose(): void {
    disposed = true;
    if (listAbort !== null) {
      listAbort.abort();
      listAbort = null;
    }
    if (catalogAbort !== null) {
      catalogAbort.abort();
      catalogAbort = null;
    }
  }

  return {
    get profiles() {
      return profiles;
    },
    get listStatus() {
      return listStatus;
    },
    get catalog() {
      return catalog;
    },
    get catalogStatus() {
      return catalogStatus;
    },
    get problems() {
      return problems;
    },
    get sentLockedTaxiNodeIds() {
      return sentLockedTaxiNodeIds;
    },
    get saving() {
      return saving;
    },
    load,
    loadCatalog,
    ensureCatalog,
    save,
    remove,
    innkeeperName,
    setLocale,
    clearProblems,
    dispose,
  };
}
