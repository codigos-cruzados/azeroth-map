import { ApiError, NetworkError, type ApiErrorDetail, type WarningDto } from "@wowmap/api-client";
import type { RouteMessageKey } from "./route-i18n.svelte";

/** A route catalogue message key paired with its interpolation parameters, for the panel and toasts. */
export interface RouteMessage {
  /** Translation key in the route catalogue. */
  readonly key: RouteMessageKey;
  /** Interpolation parameters for `{name}` placeholders. */
  readonly params: Readonly<Record<string, string | number>>;
}

/** Lookup callbacks used to resolve nested labels (factions, unknown areas, map names) when building route messages. */
export interface MessageContext {
  /** Translate a route catalogue key into the active language. */
  tr(key: RouteMessageKey, params?: Readonly<Record<string, string | number>>): string;
  /** Resolve a map identifier to its display name. */
  mapName(mapId: number): string;
}

/** Mapped route API or network error for display in the route panel. */
export interface MappedRouteError {
  /** User-facing translated message descriptor. */
  readonly message: RouteMessage;
  /** Zero-based stop indexes highlighted by the error (`stop_unwalkable`, `map_not_baked`); empty otherwise. */
  readonly stops: number[];
  /** Whether the panel should offer a Retry action. */
  readonly retryable: boolean;
}

/** Stop letters for indexes `0..7` (8 stops maximum). */
const STOP_LETTERS = "ABCDEFGH";

/** Known leg mode strings mapped directly to their `route.mode.*` catalogue keys. */
const MODE_KEYS: Readonly<Record<string, RouteMessageKey>> = {
  walk: "route.mode.walk",
  swim: "route.mode.swim",
  steep: "route.mode.steep",
  flight: "route.mode.flight",
  boat: "route.mode.boat",
  zeppelin: "route.mode.zeppelin",
  tram: "route.mode.tram",
  elevator: "route.mode.elevator",
  portal: "route.mode.portal",
  crossing: "route.mode.crossing",
  hearthstone: "route.mode.hearthstone",
};

/** Known variant unavailability codes (excluding `"not_requested"`, which maps to `null`). */
const UNAVAILABLE_KEYS: Readonly<Record<string, RouteMessageKey>> = {
  unreachable_by_ground: "route.unavailable.unreachable_by_ground",
  no_danger_on_fastest: "route.unavailable.no_danger_on_fastest",
  no_safer_route: "route.unavailable.no_safer_route",
};

/** Known profile validation problem codes (`E6`) mapped to their `route.profile.problem.*` keys. */
const PROFILE_PROBLEM_KEYS: Readonly<Record<string, RouteMessageKey>> = {
  required: "route.profile.problem.required",
  type: "route.profile.problem.type",
  range: "route.profile.problem.range",
  length: "route.profile.problem.length",
  enum: "route.profile.problem.enum",
  unknown_taxi_node: "route.profile.problem.unknown_taxi_node",
  not_an_innkeeper: "route.profile.problem.not_an_innkeeper",
  hearthstone_npc_required: "route.profile.problem.hearthstone_npc_required",
};

/** Simple parameterless API error codes mapped to their key and retryable flag. */
const SIMPLE_ERROR_MAP: Readonly<Record<string, { readonly key: RouteMessageKey; readonly retryable: boolean }>> = {
  invalid_request: { key: "route.error.invalid_request", retryable: false },
  unsupported_version: { key: "route.error.unsupported_version", retryable: false },
  payload_too_large: { key: "route.error.payload_too_large", retryable: false },
  route_too_large: { key: "route.error.route_too_large", retryable: false },
  navmesh_unavailable: { key: "route.error.navmesh_unavailable", retryable: true },
  navmesh_incompatible: { key: "route.error.navmesh_incompatible", retryable: false },
  router_unavailable: { key: "route.error.router_unavailable", retryable: true },
  route_timeout: { key: "route.error.route_timeout", retryable: true },
  route_data_unavailable: { key: "route.error.route_data_unavailable", retryable: false },
  internal_error: { key: "route.error.internal_error", retryable: false },
};

/**
 * Checks whether an unknown value is a non-null plain object record.
 *
 * @param value - Unknown value to inspect.
 * @returns `true` when `value` is a non-null, non-array object.
 */
function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Checks whether an unknown value is a finite number.
 *
 * @param value - Unknown value to inspect.
 * @returns `true` when `value` is a finite number.
 */
function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

/**
 * Checks whether an unknown value is a finite integer.
 *
 * @param value - Unknown value to inspect.
 * @returns `true` when `value` is an integer.
 */
function isFiniteInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value);
}

/**
 * Convert a zero-based stop index (`0..7`) into its display letter (`A`..`H`).
 *
 * @param index - Zero-based stop index.
 * @returns `"A"` through `"H"` for indexes `0..7`, or `"?"` for any out-of-range or non-integer index.
 */
export function stopLetter(index: number): string {
  if (!Number.isInteger(index) || index < 0 || index >= STOP_LETTERS.length) {
    return "?";
  }
  return STOP_LETTERS[index] ?? "?";
}

/**
 * Map a leg travel mode string to its `route.mode.*` catalogue key, falling back to `route.mode.unknown`.
 *
 * @param mode - Travel mode string from a route leg.
 * @returns Translation key for the mode.
 */
export function modeMessageKey(mode: string): RouteMessageKey {
  if (Object.hasOwn(MODE_KEYS, mode)) {
    return MODE_KEYS[mode] ?? "route.mode.unknown";
  }
  return "route.mode.unknown";
}

/**
 * Map a variant unavailability code to a display message, or `null` for `"not_requested"`.
 *
 * @param code - Absence code from `RouteResponseDto.unavailable[].code`.
 * @returns Message descriptor, or `null` when the variant was simply not requested.
 */
export function unavailableMessage(code: string): RouteMessage | null {
  if (code === "not_requested") {
    return null;
  }
  if (Object.hasOwn(UNAVAILABLE_KEYS, code)) {
    const key = UNAVAILABLE_KEYS[code];
    if (key !== undefined) {
      return { key, params: {} };
    }
  }
  return { key: "route.error.generic", params: { code } };
}

/**
 * Map a profile validation problem code (`E6`) to its catalogue message.
 *
 * @param problem - Problem code from a profile error detail.
 * @returns Message descriptor for the problem.
 */
export function profileProblemMessage(problem: string): RouteMessage {
  if (Object.hasOwn(PROFILE_PROBLEM_KEYS, problem)) {
    const key = PROFILE_PROBLEM_KEYS[problem];
    if (key !== undefined) {
      return { key, params: {} };
    }
  }
  return { key: "route.profile.problem.generic", params: { problem } };
}

/**
 * Resolve an area label from a warning record using `areaName`, falling back to `"#" + areaId` or `fallback`.
 *
 * @param record - Warning record.
 * @param fallback - Value returned when neither `areaName` nor `areaId` is usable.
 * @returns Display label for the area.
 */
function resolveWarningArea(record: Record<string, unknown>, fallback: string): string {
  if (typeof record.areaName === "string" && record.areaName.length > 0) {
    return record.areaName;
  }
  if (isFiniteNumber(record.areaId)) {
    return `#${String(record.areaId)}`;
  }
  return fallback;
}

/**
 * Map a route warning DTO to a translated message descriptor.
 *
 * Handles missing fields and arbitrary runtime shapes defensively without throwing, substituting `"?"` for missing
 * parameters.
 *
 * @param warning - Warning entry from a leg or response.
 * @param ctx - Translation and map-name lookup context.
 * @returns Message descriptor for the warning.
 */
export function warningMessage(warning: WarningDto, ctx: MessageContext): RouteMessage {
  if (!isRecord(warning)) {
    return { key: "route.warning.generic", params: { code: "?" } };
  }
  const code = typeof warning.code === "string" ? warning.code : "?";
  switch (code) {
    case "high_level_zone": {
      const key: RouteMessageKey =
        warning.levelIsEstimated === true ? "route.warning.high_level_zone_estimated" : "route.warning.high_level_zone";
      const area = resolveWarningArea(warning, "?");
      const zoneLevel = isFiniteNumber(warning.zoneMinLevel) ? warning.zoneMinLevel : "?";
      const level = isFiniteNumber(warning.playerLevel) ? warning.playerLevel : "?";
      return { key, params: { area, zoneLevel, level } };
    }
    case "enemy_hub": {
      const area = resolveWarningArea(warning, "?");
      let faction = "?";
      if (warning.hubFaction === "alliance") {
        faction = ctx.tr("route.faction.alliance");
      } else if (warning.hubFaction === "horde") {
        faction = ctx.tr("route.faction.horde");
      }
      return { key: "route.warning.enemy_hub", params: { area, faction } };
    }
    case "zone_level_unknown": {
      const area = resolveWarningArea(warning, ctx.tr("route.area.unknown"));
      return { key: "route.warning.zone_level_unknown", params: { area } };
    }
    case "approximate_long_route": {
      const ratio = isFiniteNumber(warning.gapRatio) ? warning.gapRatio.toFixed(2) : "?";
      return { key: "route.warning.approximate_long_route", params: { ratio } };
    }
    case "transport_data_missing": {
      const map = isFiniteInteger(warning.mapId) ? ctx.mapName(warning.mapId) : "?";
      return { key: "route.warning.transport_data_missing", params: { map } };
    }
    case "tiles_missing": {
      const map = isFiniteInteger(warning.mapId) ? ctx.mapName(warning.mapId) : "?";
      return { key: "route.warning.tiles_missing", params: { map } };
    }
    case "search_capped":
      return { key: "route.warning.search_capped", params: {} };
    case "hearthstone_bind_missing":
      return { key: "route.warning.hearthstone_bind_missing", params: {} };
    case "hearthstone_bind_unreachable":
      return { key: "route.warning.hearthstone_bind_unreachable", params: {} };
    default:
      return { key: "route.warning.generic", params: { code } };
  }
}

/**
 * Extract unique non-negative integer `stopIndex` values from error details in order of appearance.
 *
 * @param details - Error detail records from `ApiError.details`.
 * @returns Deduplicated stop indexes.
 */
function extractStopIndexes(details: readonly ApiErrorDetail[]): number[] {
  const seen = new Set<number>();
  const indexes: number[] = [];
  for (const detail of details) {
    if (!isRecord(detail)) {
      continue;
    }
    const idx = detail.stopIndex;
    if (isFiniteInteger(idx) && idx >= 0 && !seen.has(idx)) {
      seen.add(idx);
      indexes.push(idx);
    }
  }
  return indexes;
}

/**
 * Checks whether an unknown error value has the shape of an {@link ApiError}.
 *
 * @param value - Unknown caught value.
 * @returns `true` when `value` is an `ApiError` instance or an error-like object with `name === "ApiError"` and a string `code`.
 */
function isApiErrorLike(value: unknown): value is { readonly code: string; readonly details?: unknown } {
  return value instanceof ApiError || (isRecord(value) && value.name === "ApiError" && typeof value.code === "string");
}

/**
 * Map a rejected `POST /api/route` error (`ApiError`, `NetworkError`, or any unknown value) to a panel error descriptor.
 *
 * Reads structured details only through `ApiError.details`; missing detail fields produce `"?"` and never throw.
 *
 * @param error - Caught error value.
 * @param mapName - Optional resolver turning a `mapId` into a display name for `map_not_baked`.
 * @returns Mapped message, highlighted stop indexes and retryability flag.
 */
export function errorMessage(error: unknown, mapName?: (mapId: number) => string): MappedRouteError {
  if (error instanceof NetworkError || (isRecord(error) && error.name === "NetworkError")) {
    return {
      message: { key: "route.error.network", params: {} },
      stops: [],
      retryable: true,
    };
  }

  if (!isApiErrorLike(error)) {
    return {
      message: { key: "route.error.generic", params: { code: "unknown" } },
      stops: [],
      retryable: false,
    };
  }

  const code: string = error.code;
  const rawDetails = Array.isArray(error.details) ? (error.details as readonly ApiErrorDetail[]) : [];
  const firstDetail = rawDetails.length > 0 && isRecord(rawDetails[0]) ? rawDetails[0] : null;

  if (Object.hasOwn(SIMPLE_ERROR_MAP, code)) {
    const simple = SIMPLE_ERROR_MAP[code];
    if (simple !== undefined) {
      return {
        message: { key: simple.key, params: {} },
        stops: [],
        retryable: simple.retryable,
      };
    }
  }

  switch (code) {
    case "profile_not_found": {
      const hasNoDefault = rawDetails.some((detail) => isRecord(detail) && detail.problem === "no_default_profile");
      const key: RouteMessageKey = hasNoDefault ? "route.profile.none" : "route.error.profile_not_found";
      return { message: { key, params: {} }, stops: [], retryable: false };
    }
    case "stop_unwalkable": {
      const stops = extractStopIndexes(rawDetails);
      const stop =
        firstDetail !== null && isFiniteInteger(firstDetail.stopIndex) ? stopLetter(firstDetail.stopIndex) : "?";
      if (firstDetail !== null && firstDetail.nearestYd === null) {
        return {
          message: { key: "route.error.stop_unwalkable_far", params: { stop } },
          stops,
          retryable: false,
        };
      }
      const yd = firstDetail !== null && isFiniteNumber(firstDetail.nearestYd) ? firstDetail.nearestYd : "?";
      return {
        message: { key: "route.error.stop_unwalkable", params: { stop, yd } },
        stops,
        retryable: false,
      };
    }
    case "unreachable": {
      const segment =
        firstDetail !== null && isFiniteInteger(firstDetail.segment) && firstDetail.segment >= 0
          ? firstDetail.segment
          : null;
      const from = segment !== null ? stopLetter(segment) : "?";
      const to = segment !== null ? stopLetter(segment + 1) : "?";
      if (firstDetail === null || !isFiniteNumber(firstDetail.gapYd)) {
        return {
          message: { key: "route.error.unreachable_no_approach", params: { from, to } },
          stops: [],
          retryable: false,
        };
      }
      const roundedGapYd = Math.round(firstDetail.gapYd);
      const yd = Object.is(roundedGapYd, -0) ? 0 : roundedGapYd;
      return {
        message: { key: "route.error.unreachable", params: { from, to, yd } },
        stops: [],
        retryable: false,
      };
    }
    case "map_not_baked": {
      const stops = extractStopIndexes(rawDetails);
      const stop =
        firstDetail !== null && isFiniteInteger(firstDetail.stopIndex) ? stopLetter(firstDetail.stopIndex) : "?";
      const map =
        firstDetail !== null && isFiniteInteger(firstDetail.mapId)
          ? mapName
            ? mapName(firstDetail.mapId)
            : String(firstDetail.mapId)
          : "?";
      return {
        message: { key: "route.error.map_not_baked", params: { stop, map } },
        stops,
        retryable: false,
      };
    }
    default:
      return {
        message: { key: "route.error.generic", params: { code } },
        stops: [],
        retryable: false,
      };
  }
}
