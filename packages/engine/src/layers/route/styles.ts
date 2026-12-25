/**
 * Single style table for route overlay modes and auxiliary segments (route design part 05 section 2.6 and part 00
 * Table 4.1).
 *
 * This module is pure: no WebGPU, DOM or global reads.
 */

import { ROUTE_MODES, type RouteMode, type RouteStyle } from "./types.js";

/** Style index reserved for transfer arcs. */
export const STYLE_INDEX_TRANSFER_ARC = 253;

/** Style index reserved for snap stubs. */
export const STYLE_INDEX_SNAP_STUB = 254;

/** Style index reserved for unknown modes drawn with {@link GENERIC_ROUTE_STYLE}. */
export const STYLE_INDEX_GENERIC = 255;

/** Default ring diameter in CSS pixels for cross-map `points` legs whose base style has no ring size. */
export const DEFAULT_RING_PX = 14;

/** Style table covering every known {@link RouteMode}; adding a mode fails typecheck until styled here. */
export const ROUTE_STYLES = Object.freeze({
  walk: Object.freeze({
    geometryKind: "ground",
    colour: "#F5C542",
    widthPx: 5,
    ringPx: null,
    pattern: "solid",
  }),
  swim: Object.freeze({
    geometryKind: "swim",
    colour: "#3FA9F5",
    widthPx: 5,
    ringPx: null,
    pattern: "wave",
  }),
  steep: Object.freeze({
    geometryKind: "ground",
    colour: "#FF7A1A",
    widthPx: 5,
    ringPx: null,
    pattern: "dashed",
  }),
  flight: Object.freeze({
    geometryKind: "air",
    colour: "#B78CFF",
    widthPx: 4,
    ringPx: null,
    pattern: "solid",
  }),
  boat: Object.freeze({
    geometryKind: "ground",
    colour: "#2EC4B6",
    widthPx: 5,
    ringPx: null,
    pattern: "solid",
  }),
  zeppelin: Object.freeze({
    geometryKind: "air",
    colour: "#E36BAE",
    widthPx: 5,
    ringPx: null,
    pattern: "solid",
  }),
  tram: Object.freeze({
    geometryKind: "ground",
    colour: "#9AA5B1",
    widthPx: 5,
    ringPx: null,
    pattern: "solid",
  }),
  elevator: Object.freeze({
    geometryKind: "lift",
    colour: "#FFFFFF",
    widthPx: 6,
    ringPx: 14,
    pattern: "solid",
  }),
  portal: Object.freeze({
    geometryKind: "rings",
    colour: "#7CFF6B",
    widthPx: 0,
    ringPx: 14,
    pattern: "solid",
  }),
  crossing: Object.freeze({
    geometryKind: "ground",
    colour: "#C9A46A",
    widthPx: 5,
    ringPx: null,
    pattern: "solid",
  }),
  hearthstone: Object.freeze({
    geometryKind: "rings",
    colour: "#E879F9",
    widthPx: 0,
    ringPx: 14,
    pattern: "solid",
  }),
} satisfies Readonly<Record<RouteMode, RouteStyle>>);

/** Fallback ground ribbon style used for any mode outside {@link ROUTE_MODES}. */
export const GENERIC_ROUTE_STYLE: RouteStyle = Object.freeze({
  geometryKind: "ground",
  colour: "#808080",
  widthPx: 3,
  ringPx: null,
  pattern: "solid",
});

/** Dashed ground segment style used for stop snap stubs. */
export const SNAP_STUB_STYLE: RouteStyle = Object.freeze({
  geometryKind: "ground",
  colour: "#9E9E9E",
  widthPx: 3,
  ringPx: null,
  pattern: "dashed",
});

/** Dashed air arc style used for cross-map transfer arcs; rendered with the leg's colour. */
export const TRANSFER_ARC_STYLE: RouteStyle = Object.freeze({
  geometryKind: "air",
  colour: "#FFFFFF",
  widthPx: 3,
  ringPx: null,
  pattern: "dashed",
});

/** Lookup result returned by {@link routeStyleOf}. */
export interface RouteStyleLookup {
  /** Resolved visual style. */
  readonly style: RouteStyle;
  /** Packed style index (`0..ROUTE_MODES.length - 1` for known modes, `255` for generic). */
  readonly index: number;
  /** `true` when the mode is in {@link ROUTE_MODES}. */
  readonly known: boolean;
}

/** Map from known mode name to its lookup result, built once from {@link ROUTE_MODES}. */
const MODE_LOOKUP = new Map<string, RouteStyleLookup>(
  ROUTE_MODES.map((mode, index) => [
    mode,
    Object.freeze({
      style: ROUTE_STYLES[mode],
      index,
      known: true,
    }),
  ]),
);

/** Reusable lookup result for unknown modes. */
const GENERIC_LOOKUP: RouteStyleLookup = Object.freeze({
  style: GENERIC_ROUTE_STYLE,
  index: STYLE_INDEX_GENERIC,
  known: false,
});

/**
 * Resolves a leg mode string to its {@link RouteStyle}, packed style index and known flag.
 *
 * @param mode - Leg mode string from the route response.
 * @returns The resolved style, its index (`0..10` or `255`), and whether the mode is known.
 */
export function routeStyleOf(mode: string): RouteStyleLookup {
  return MODE_LOOKUP.get(mode) ?? GENERIC_LOOKUP;
}
