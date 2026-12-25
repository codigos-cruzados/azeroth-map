/**
 * Pure form model, validation, error-detail mapping, and catalog filtering/grouping helpers for the character profile
 * editor. Every rule mirrors the server's profile schema (part 03 section 7.1) so client and server problems share one
 * display path.
 */
import type {
  ApiErrorDetail,
  CatalogInnkeeperDto,
  CatalogTaxiNodeDto,
  Faction,
  HearthstoneSettingDto,
  MovementMode,
  ProfileDto,
  ProfileInput,
} from "@wowmap/api-client";

/** Minimum trimmed character length of a profile name. */
export const PROFILE_NAME_MIN = 1;

/** Maximum trimmed character length of a profile name. */
export const PROFILE_NAME_MAX = 40;

/** Minimum character level. */
export const PROFILE_LEVEL_MIN = 1;

/** Maximum character level. */
export const PROFILE_LEVEL_MAX = 255;

/** Minimum on-foot speed bonus percentage. */
export const PROFILE_SPEED_BONUS_MIN = 0;

/** Maximum on-foot speed bonus percentage. */
export const PROFILE_SPEED_BONUS_MAX = 100;

/** Maximum number of locked flight points allowed in a profile. */
export const PROFILE_LOCKED_TAXI_MAX = 500;

/** Field paths the profile editor displays inline beneath their controls. */
export const KNOWN_PROFILE_PATHS: ReadonlySet<string> = new Set([
  "name",
  "faction",
  "level",
  "movementMode",
  "speedBonusPct",
  "lockedTaxiNodeIds",
  "hearthstone",
  "hearthstone.enabled",
  "hearthstone.npcId",
  "enemyHubWarnings",
  "isDefault",
]);

/** Allowed player faction values. */
const VALID_FACTIONS: ReadonlySet<string> = new Set(["alliance", "horde"]);

/** Allowed character movement mode values. */
const VALID_MOVEMENT_MODES: ReadonlySet<string> = new Set(["walk", "mount60", "mount100"]);

/** Pattern matching indexed locked flight point paths (`lockedTaxiNodeIds.<non-negative-int>`). */
const LOCKED_TAXI_INDEX_PATTERN = /^lockedTaxiNodeIds\.(\d+)$/;

/** Editable state of the character profile form. */
export interface ProfileFormValues {
  /** Profile display name (trimmed to 1..40 characters on submit). */
  readonly name: string;
  /** Player faction (`"alliance"` or `"horde"`). */
  readonly faction: Faction;
  /** Character level (`1..255`). */
  readonly level: number;
  /** Character movement mode (`"walk"`, `"mount60"`, or `"mount100"`). */
  readonly movementMode: MovementMode;
  /** On-foot speed bonus percentage (`0..100`; stored in every movement mode). */
  readonly speedBonusPct: number;
  /** Set of taxi node ids the character has not unlocked. */
  readonly lockedTaxiNodeIds: ReadonlySet<number>;
  /** Hearthstone configuration (`npcId` required when `enabled` is `true`). */
  readonly hearthstone: HearthstoneSettingDto;
  /** Whether to warn when a route passes near an enemy hub. */
  readonly enemyHubWarnings: boolean;
  /** Whether this profile is the default profile for route requests. */
  readonly isDefault: boolean;
}

/** One validation problem using the server's `E6` path and problem code shape. */
export interface ProfileFieldProblem {
  /** Dot-separated field path (for example `"name"`, `"hearthstone.npcId"`, `"lockedTaxiNodeIds.3"`). */
  readonly path: string;
  /** Machine-readable problem code matching `route.profile.problem.<problem>`. */
  readonly problem: string;
}

/** Partitioned validation problems for field-level and form-level display. */
export interface FieldProblemsResult {
  /** Problems mapped to known field paths (including indexed `lockedTaxiNodeIds.<i>` entries). */
  readonly byPath: ReadonlyMap<string, readonly string[]>;
  /** Problems whose path is unknown or missing, displayed at the top of the form. */
  readonly formLevel: readonly string[];
}

/** Flight points grouped by map for the editor checklist. */
export interface TaxiNodeGroup {
  /** Map identifier. */
  readonly mapId: number;
  /** Localized display name of the map. */
  readonly mapName: string;
  /** Matching taxi nodes on this map, sorted by name. */
  readonly nodes: readonly CatalogTaxiNodeDto[];
}

/** Indexed `lockedTaxiNodeIds.<i>` problems resolved against the sorted id list sent to the server. */
export interface LockedTaxiNodeProblems {
  /** Problems mapped to a concrete taxi node id from the sent list. */
  readonly byNodeId: ReadonlyMap<number, readonly string[]>;
  /** Problems whose index did not resolve to a sent id, plus problems at the base `"lockedTaxiNodeIds"` path. */
  readonly sectionLevel: readonly string[];
}

/**
 * Create a {@link ProfileFormValues} copy from a server {@link ProfileDto}.
 *
 * @param dto - Profile returned by the API.
 * @returns Editable form state preserving every writable field.
 */
export function formFromProfile(dto: ProfileDto): ProfileFormValues {
  return {
    name: dto.name,
    faction: dto.faction,
    level: dto.level,
    movementMode: dto.movementMode,
    speedBonusPct: dto.speedBonusPct,
    lockedTaxiNodeIds: new Set(dto.lockedTaxiNodeIds),
    hearthstone: {
      enabled: dto.hearthstone.enabled,
      npcId: dto.hearthstone.npcId,
    },
    enemyHubWarnings: dto.enemyHubWarnings,
    isDefault: dto.isDefault,
  };
}

/**
 * Create an empty {@link ProfileFormValues} holding the schema defaults (part 03 section 7.1).
 *
 * @param isDefault - Optional initial state of the default-profile switch; defaults to `false`.
 * @returns Default form values for creating a new profile.
 */
export function emptyForm(isDefault = false): ProfileFormValues {
  return {
    name: "",
    faction: "alliance",
    level: 1,
    movementMode: "walk",
    speedBonusPct: 0,
    lockedTaxiNodeIds: new Set<number>(),
    hearthstone: {
      enabled: false,
      npcId: null,
    },
    enemyHubWarnings: true,
    isDefault,
  };
}

/**
 * Convert {@link ProfileFormValues} into a full {@link ProfileInput} payload suitable for `POST` or full-replace `PUT`.
 *
 * Trims `name`, sorts `lockedTaxiNodeIds` ascending, and sends every optional field explicitly.
 *
 * @param values - Current form values.
 * @returns Complete profile input DTO.
 */
export function toProfileInput(values: ProfileFormValues): ProfileInput {
  const sortedLockedIds = [...values.lockedTaxiNodeIds].sort((a, b) => a - b);
  const input: ProfileInput = {
    name: values.name.trim(),
    faction: values.faction,
    level: values.level,
    movementMode: values.movementMode,
    speedBonusPct: values.speedBonusPct,
    lockedTaxiNodeIds: sortedLockedIds,
    hearthstone: {
      enabled: values.hearthstone.enabled,
      npcId: values.hearthstone.npcId,
    },
    enemyHubWarnings: values.enemyHubWarnings,
    isDefault: values.isDefault,
  };
  return input;
}

/**
 * Run client-side validation over {@link ProfileFormValues}, mirroring the server's `E6` paths and problem codes.
 *
 * Collects every problem instead of stopping at the first error and never throws on malformed values.
 *
 * @param values - Form values to validate.
 * @returns Readonly list of validation problems; empty when every field is within range.
 */
export function clientProblems(values: ProfileFormValues): readonly ProfileFieldProblem[] {
  const problems: ProfileFieldProblem[] = [];

  if (typeof values.name !== "string") {
    problems.push({ path: "name", problem: "type" });
  } else {
    const trimmedLength = values.name.trim().length;
    if (trimmedLength < PROFILE_NAME_MIN || trimmedLength > PROFILE_NAME_MAX) {
      problems.push({ path: "name", problem: "length" });
    }
  }

  if (typeof values.faction !== "string" || !VALID_FACTIONS.has(values.faction)) {
    problems.push({ path: "faction", problem: "enum" });
  }

  if (typeof values.level !== "number" || !Number.isInteger(values.level)) {
    problems.push({ path: "level", problem: "type" });
  } else if (values.level < PROFILE_LEVEL_MIN || values.level > PROFILE_LEVEL_MAX) {
    problems.push({ path: "level", problem: "range" });
  }

  if (typeof values.movementMode !== "string" || !VALID_MOVEMENT_MODES.has(values.movementMode)) {
    problems.push({ path: "movementMode", problem: "enum" });
  }

  if (typeof values.speedBonusPct !== "number" || !Number.isInteger(values.speedBonusPct)) {
    problems.push({ path: "speedBonusPct", problem: "type" });
  } else if (values.speedBonusPct < PROFILE_SPEED_BONUS_MIN || values.speedBonusPct > PROFILE_SPEED_BONUS_MAX) {
    problems.push({ path: "speedBonusPct", problem: "range" });
  }

  const rawLocked: unknown = values.lockedTaxiNodeIds;
  if (!(rawLocked instanceof Set)) {
    problems.push({ path: "lockedTaxiNodeIds", problem: "type" });
  } else {
    if (values.lockedTaxiNodeIds.size > PROFILE_LOCKED_TAXI_MAX) {
      problems.push({ path: "lockedTaxiNodeIds", problem: "length" });
    }
    const sortedIds: readonly number[] = [...values.lockedTaxiNodeIds].sort((a, b) => a - b);
    for (let index = 0; index < sortedIds.length; index += 1) {
      const id: unknown = sortedIds[index];
      if (typeof id !== "number" || !Number.isInteger(id)) {
        problems.push({ path: `lockedTaxiNodeIds.${String(index)}`, problem: "type" });
      } else if (id < 1) {
        problems.push({ path: `lockedTaxiNodeIds.${String(index)}`, problem: "range" });
      }
    }
  }

  const rawHearthstone: unknown = values.hearthstone;
  if (typeof rawHearthstone !== "object" || rawHearthstone === null) {
    problems.push({ path: "hearthstone", problem: "type" });
  } else {
    const hs = values.hearthstone;
    if (typeof hs.enabled !== "boolean") {
      problems.push({ path: "hearthstone.enabled", problem: "type" });
    }
    const npcId: unknown = hs.npcId;
    if (hs.enabled && npcId === null) {
      problems.push({ path: "hearthstone.npcId", problem: "hearthstone_npc_required" });
    } else if (npcId !== null) {
      if (typeof npcId !== "number" || !Number.isInteger(npcId)) {
        problems.push({ path: "hearthstone.npcId", problem: "type" });
      } else if (npcId < 1) {
        problems.push({ path: "hearthstone.npcId", problem: "range" });
      }
    }
  }

  if (typeof values.enemyHubWarnings !== "boolean") {
    problems.push({ path: "enemyHubWarnings", problem: "type" });
  }

  if (typeof values.isDefault !== "boolean") {
    problems.push({ path: "isDefault", problem: "type" });
  }

  return problems;
}

/**
 * Partition server `E6` error details into per-field lists (for known paths and indexed `lockedTaxiNodeIds.<i>`) and a
 * form-level list for unknown or missing paths.
 *
 * @param details - Error detail records from `ApiError.details`.
 * @param knownPaths - Set of recognized field paths; defaults to {@link KNOWN_PROFILE_PATHS}.
 * @returns Problems grouped by path plus unknown-path problems at the form level.
 */
export function fieldProblems(
  details: readonly ApiErrorDetail[],
  knownPaths: ReadonlySet<string> = KNOWN_PROFILE_PATHS,
): FieldProblemsResult {
  const byPath = new Map<string, string[]>();
  const formLevel: string[] = [];

  for (const detail of details) {
    const entry: unknown = detail;
    if (typeof entry !== "object" || entry === null) {
      continue;
    }
    const rawProblem = detail.problem;
    if (typeof rawProblem !== "string" || rawProblem.length === 0) {
      continue;
    }
    const rawPath = detail.path;
    if (typeof rawPath !== "string" || rawPath.length === 0) {
      formLevel.push(rawProblem);
      continue;
    }
    const isIndexedLockedTaxi = LOCKED_TAXI_INDEX_PATTERN.test(rawPath) && knownPaths.has("lockedTaxiNodeIds");
    if (knownPaths.has(rawPath) || isIndexedLockedTaxi) {
      const existing = byPath.get(rawPath);
      if (existing !== undefined) {
        existing.push(rawProblem);
      } else {
        byPath.set(rawPath, [rawProblem]);
      }
    } else {
      formLevel.push(rawProblem);
    }
  }

  return { byPath, formLevel };
}

/**
 * Map `lockedTaxiNodeIds.<i>` problems in `byPath` onto the concrete taxi node ids at index `i` of the sorted list
 * sent to the server.
 *
 * @param byPath - Per-path problem map from {@link fieldProblems}.
 * @param sortedLockedIds - Sorted `lockedTaxiNodeIds` array sent in the request.
 * @returns Node-keyed problem map plus any unmapped or base-path problems for the flight points section.
 */
export function lockedTaxiNodeProblems(
  byPath: ReadonlyMap<string, readonly string[]>,
  sortedLockedIds: readonly number[],
): LockedTaxiNodeProblems {
  const byNodeId = new Map<number, string[]>();
  const sectionLevel: string[] = [];

  const baseProblems = byPath.get("lockedTaxiNodeIds");
  if (baseProblems !== undefined) {
    sectionLevel.push(...baseProblems);
  }

  for (const [path, list] of byPath.entries()) {
    const match = LOCKED_TAXI_INDEX_PATTERN.exec(path);
    if (match === null) {
      continue;
    }
    const index = Number(match[1]);
    const nodeId =
      Number.isInteger(index) && index >= 0 && index < sortedLockedIds.length ? sortedLockedIds[index] : undefined;
    if (nodeId !== undefined) {
      const existing = byNodeId.get(nodeId);
      if (existing !== undefined) {
        existing.push(...list);
      } else {
        byNodeId.set(nodeId, [...list]);
      }
    } else {
      sectionLevel.push(...list);
    }
  }

  return { byNodeId, sectionLevel };
}

/**
 * Group catalog flight points by `mapId` ascending, sorting nodes by name within each map and filtering
 * case-insensitively on the node name. Nodes with `onGrid: false` remain listed.
 *
 * @param nodes - Flight points from `RouteCatalogDto.taxiNodes`.
 * @param filter - Case-insensitive substring filter on node name.
 * @param mapName - Resolver turning a `mapId` into its localized display name.
 * @returns Ordered map groups containing matching taxi nodes.
 */
export function groupTaxiNodes(
  nodes: readonly CatalogTaxiNodeDto[],
  filter: string,
  mapName: (mapId: number) => string,
): TaxiNodeGroup[] {
  const query = filter.trim().toLowerCase();
  const buckets = new Map<number, CatalogTaxiNodeDto[]>();

  for (const node of nodes) {
    if (query.length > 0 && !node.name.toLowerCase().includes(query)) {
      continue;
    }
    const bucket = buckets.get(node.mapId);
    if (bucket !== undefined) {
      bucket.push(node);
    } else {
      buckets.set(node.mapId, [node]);
    }
  }

  const mapIds = [...buckets.keys()].sort((a, b) => a - b);
  const groups: TaxiNodeGroup[] = [];
  for (const mapId of mapIds) {
    const mapNodes = buckets.get(mapId);
    if (mapNodes === undefined || mapNodes.length === 0) {
      continue;
    }
    mapNodes.sort((a, b) => a.name.localeCompare(b.name));
    groups.push({
      mapId,
      mapName: mapName(mapId),
      nodes: mapNodes,
    });
  }

  return groups;
}

/**
 * Format an innkeeper display label with zone and map context when available.
 *
 * @param inn - Innkeeper entry from `RouteCatalogDto.innkeepers`.
 * @param mapName - Resolver turning a `mapId` into its localized display name.
 * @returns `"Name - Zone (Map)"` when `areaName` is present, otherwise `"Name (Map)"`.
 */
export function formatInnkeeperLabel(inn: CatalogInnkeeperDto, mapName: (mapId: number) => string): string {
  const map = mapName(inn.mapId);
  const zone = typeof inn.areaName === "string" ? inn.areaName.trim() : "";
  if (zone.length > 0) {
    return `${inn.name} - ${zone} (${map})`;
  }
  return `${inn.name} (${map})`;
}

/**
 * Filter catalog innkeepers case-insensitively on their name, zone (`areaName`), and map name, and sort
 * alphabetically by name.
 *
 * @param innkeepers - Innkeepers from `RouteCatalogDto.innkeepers`.
 * @param filter - Case-insensitive substring filter.
 * @param mapName - Optional resolver turning a `mapId` into its localized display name for map-name filtering.
 * @returns Matching innkeepers sorted by name.
 */
export function filterInnkeepers(
  innkeepers: readonly CatalogInnkeeperDto[],
  filter: string,
  mapName?: (mapId: number) => string,
): CatalogInnkeeperDto[] {
  const query = filter.trim().toLowerCase();
  const matched =
    query.length === 0
      ? [...innkeepers]
      : innkeepers.filter((inn) => {
          if (inn.name.toLowerCase().includes(query)) {
            return true;
          }
          if (typeof inn.areaName === "string" && inn.areaName.toLowerCase().includes(query)) {
            return true;
          }
          if (mapName !== undefined && mapName(inn.mapId).toLowerCase().includes(query)) {
            return true;
          }
          return false;
        });
  matched.sort((a, b) => a.name.localeCompare(b.name));
  return matched;
}

/**
 * Return updated form values for a new movement mode, resetting an invalid `speedBonusPct` to `0` when the
 * speed-bonus input is hidden (`movementMode !== "walk"`).
 *
 * Valid `speedBonusPct` values are preserved across mode switches so the stored on-foot bonus is not lost.
 *
 * @param values - Current form values.
 * @param movementMode - Newly selected movement mode.
 * @returns Updated form values.
 */
export function withMovementMode(values: ProfileFormValues, movementMode: MovementMode): ProfileFormValues {
  const isValidBonus =
    Number.isInteger(values.speedBonusPct) &&
    values.speedBonusPct >= PROFILE_SPEED_BONUS_MIN &&
    values.speedBonusPct <= PROFILE_SPEED_BONUS_MAX;
  const speedBonusPct = movementMode !== "walk" && !isValidBonus ? 0 : values.speedBonusPct;
  return { ...values, movementMode, speedBonusPct };
}
