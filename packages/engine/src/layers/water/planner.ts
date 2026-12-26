/**
 * Water planner (pure). Decodes liquid categories and river flow vectors, evaluates animation activity and idle rules,
 * computes continent silhouette outline strength, and packs the per-frame uniform block into reusable scratch storage.
 *
 * This module is pure: no WebGPU, DOM, or clock globals. Time is passed as a parameter.
 */

import type { LayerActivity } from "../../core/layer.js";
import { WORLD_CELLS_PER_AXIS, WORLD_EXTENT_YARDS } from "../../tiles/world-grid.js";

/** World-cell `[x, y]` centre of The Maelstrom vortex, in ADT units. */
export const MAELSTROM_CENTER_ADT: readonly [number, number] = [65.5, 63.0];

/** Radius of influence of The Maelstrom vortex, in ADT units. */
export const MAELSTROM_RADIUS_ADT = 8.5;

/** Zoom threshold below which the subtle continent silhouette outline is rendered. */
export const CONTINENT_OUTLINE_MAX_ZOOM = 5.5;

/** Zoom level at or below which the continent silhouette outline reaches full strength. */
export const CONTINENT_OUTLINE_FULL_ZOOM = 4.0;

/** Floats in the water uniform block: `mat4x4` (16) + 4 `vec4`s (16) = 32 floats (128 bytes). */
export const WATER_UNIFORM_FLOATS = 32;

/** Byte size of the water uniform block (`WATER_UNIFORM_FLOATS * 4`). */
export const WATER_UNIFORM_BYTES = WATER_UNIFORM_FLOATS * 4;

/** The 7 discrete liquid categories encoded in the red channel of `liquids.png`. */
export type LiquidCategory = "ocean" | "lake" | "river" | "swamp" | "magma" | "slime" | "tar";

/** Inputs required to pack one frame's water uniform block. */
export interface WaterUniformInput {
  /** Column-major 4x4 view-projection matrix relative to `(originX, originY)`. */
  readonly viewProjection: ArrayLike<number>;
  /** Camera origin X in world yards. */
  readonly originX: number;
  /** Camera origin Y in world yards. */
  readonly originY: number;
  /** Continuous camera zoom level. */
  readonly zoom: number;
  /** Scaled engine time in seconds. */
  readonly timeSeconds: number;
  /** Whether water animation is enabled. */
  readonly animated: boolean;
  /** Whether reduced motion is active (forces `time = 0`). */
  readonly reducedMotion: boolean;
  /** Whether calm style is active (reduces surf/foam/glints). */
  readonly calm: boolean;
  /** Whether a real coast distance field has been uploaded (`false` while only 1x1 stand-in exists). */
  readonly hasCoast: boolean;
  /** Width of the currently bound `liquids` texture in texels. */
  readonly liquidsTexSize: number;
  /**
   * Whether a baked Maelstrom whirlpool texture has been uploaded. When `true` and `maelstromRadius > 0`,
   * `maelstrom.z` is set to `0` to suppress the flat procedural fallback in `water.wgsl` and `outline.z` carries the
   * active overlay radius for `maelstrom.wgsl`.
   */
  readonly hasMaelstromTex?: boolean;
  /** World-cell `[x, y]` centre of The Maelstrom in ADT units. */
  readonly maelstromCenter: readonly [number, number];
  /** Radius of The Maelstrom in ADT units. */
  readonly maelstromRadius: number;
}

/**
 * Classifies a `liquids.png` red-channel byte (`0..255`) into one of the 7 liquid categories, matching the thresholds
 * used by `water.wgsl`.
 *
 * @param redByte - Red channel byte in `0..255`.
 * @returns The discrete {@link LiquidCategory}.
 */
export function classifyLiquidCategory(redByte: number): LiquidCategory {
  const cat = Math.min(255, Math.max(0, redByte)) / 255;
  if (cat < 0.08) {
    return "ocean";
  }
  if (cat < 0.25) {
    return "lake";
  }
  if (cat < 0.42) {
    return "river";
  }
  if (cat < 0.58) {
    return "swamp";
  }
  if (cat < 0.75) {
    return "magma";
  }
  if (cat < 0.92) {
    return "slime";
  }
  return "tar";
}

/**
 * Decodes a `liquids.png` `(G, B)` river flow byte pair (centred at `(128, 128)`) into a unit 2D direction vector,
 * matching `decode_river_dir` in `water.wgsl`. Neutral or near-zero vectors fall back to south (`[0, 1]`).
 *
 * @param greenByte - Green channel byte (`0..255`) encoding horizontal flow.
 * @param blueByte - Blue channel byte (`0..255`) encoding vertical flow.
 * @returns Unit flow direction `[dx, dy]`.
 */
export function decodeRiverFlow(greenByte: number, blueByte: number): readonly [number, number] {
  const gx = (Math.min(255, Math.max(0, greenByte)) / 255) * 2 - 1;
  const gy = (Math.min(255, Math.max(0, blueByte)) / 255) * 2 - 1;
  const len = Math.hypot(gx, gy);
  if (len > 0.05) {
    return [gx / len, gy / len];
  }
  return [0, 1];
}

/**
 * Computes the subtle continent silhouette outline strength (`0..1`) for the current camera zoom. The outline fades in
 * smoothly below {@link CONTINENT_OUTLINE_MAX_ZOOM} (`5.5`) and vanishes at or above `5.5`.
 *
 * @param zoom - Continuous camera zoom level.
 * @returns Outline strength in `[0, 1]`.
 */
export function continentOutlineStrength(zoom: number): number {
  if (!Number.isFinite(zoom) || zoom >= CONTINENT_OUTLINE_MAX_ZOOM) {
    return 0;
  }
  if (zoom <= CONTINENT_OUTLINE_FULL_ZOOM) {
    return 1;
  }
  const t = (CONTINENT_OUTLINE_MAX_ZOOM - zoom) / (CONTINENT_OUTLINE_MAX_ZOOM - CONTINENT_OUTLINE_FULL_ZOOM);
  return t * t * (3 - 2 * t);
}

/**
 * Returns the effective shader time in seconds, frozen at `0` when animation is disabled or reduced motion is active.
 *
 * @param timeSeconds - Scaled engine time in seconds.
 * @param animated - Whether water animation is enabled.
 * @param reducedMotion - Whether reduced motion is active.
 * @returns `timeSeconds` when animating, otherwise `0`.
 */
export function effectiveWaterTime(timeSeconds: number, animated: boolean, reducedMotion: boolean): number {
  if (!animated || reducedMotion) {
    return 0;
  }
  return timeSeconds;
}

/**
 * Computes the {@link LayerActivity} reported by `WaterLayer.update`. Guarantees zero idle rAF frames when animation
 * is disabled or reduced motion is active.
 *
 * @param animated - Whether water animation is enabled.
 * @param reducedMotion - Whether reduced motion is active.
 * @returns `{ needsFrame: false, activeAnimation }` where `activeAnimation` is `true` only when `animated && !reducedMotion`.
 */
export function evaluateWaterActivity(animated: boolean, reducedMotion: boolean): LayerActivity {
  return {
    needsFrame: false,
    activeAnimation: animated && !reducedMotion,
  };
}

/**
 * Reads an entry of an array, treating a missing entry as zero.
 *
 * @param values - Source array.
 * @param index - Entry index.
 * @returns Entry value or `0`.
 */
function at(values: ArrayLike<number>, index: number): number {
  return values[index] ?? 0;
}

/**
 * Inverts a column-major 4x4 matrix in double precision, writing into `out` when provided to avoid per-frame
 * allocations.
 *
 * @param m - Source 16-element column-major matrix.
 * @param out - Optional 16-element output buffer to reuse.
 * @returns The inverted 16-element column-major matrix.
 * @throws {RangeError} When `m` does not have 16 elements, `out` is too small, or the matrix is singular.
 */
export function invertMatrix4(m: ArrayLike<number>, out?: Float64Array): Float64Array {
  if (m.length !== 16) {
    throw new RangeError(`a 4 x 4 matrix has 16 entries, got ${String(m.length)}`);
  }
  if (out !== undefined && out.length < 16) {
    throw new RangeError(`inverse output buffer needs at least 16 entries, got ${String(out.length)}`);
  }
  const a0 = at(m, 0);
  const a1 = at(m, 1);
  const a2 = at(m, 2);
  const a3 = at(m, 3);
  const a4 = at(m, 4);
  const a5 = at(m, 5);
  const a6 = at(m, 6);
  const a7 = at(m, 7);
  const a8 = at(m, 8);
  const a9 = at(m, 9);
  const a10 = at(m, 10);
  const a11 = at(m, 11);
  const a12 = at(m, 12);
  const a13 = at(m, 13);
  const a14 = at(m, 14);
  const a15 = at(m, 15);

  const i0 = a5 * a10 * a15 - a5 * a11 * a14 - a9 * a6 * a15 + a9 * a7 * a14 + a13 * a6 * a11 - a13 * a7 * a10;
  const i4 = -a4 * a10 * a15 + a4 * a11 * a14 + a8 * a6 * a15 - a8 * a7 * a14 - a12 * a6 * a11 + a12 * a7 * a10;
  const i8 = a4 * a9 * a15 - a4 * a11 * a13 - a8 * a5 * a15 + a8 * a7 * a13 + a12 * a5 * a11 - a12 * a7 * a9;
  const i12 = -a4 * a9 * a14 + a4 * a10 * a13 + a8 * a5 * a14 - a8 * a6 * a13 - a12 * a5 * a10 + a12 * a6 * a9;

  const determinant = a0 * i0 + a1 * i4 + a2 * i8 + a3 * i12;
  if (!Number.isFinite(determinant) || Math.abs(determinant) < 1e-300) {
    throw new RangeError("matrix is singular");
  }
  const invDet = 1 / determinant;
  const target = out ?? new Float64Array(16);

  target[0] = i0 * invDet;
  target[4] = i4 * invDet;
  target[8] = i8 * invDet;
  target[12] = i12 * invDet;
  target[1] =
    (-a1 * a10 * a15 + a1 * a11 * a14 + a9 * a2 * a15 - a9 * a3 * a14 - a13 * a2 * a11 + a13 * a3 * a10) * invDet;
  target[5] =
    (a0 * a10 * a15 - a0 * a11 * a14 - a8 * a2 * a15 + a8 * a3 * a14 + a12 * a2 * a11 - a12 * a3 * a10) * invDet;
  target[9] =
    (-a0 * a9 * a15 + a0 * a11 * a13 + a8 * a1 * a15 - a8 * a3 * a13 - a12 * a1 * a11 + a12 * a3 * a9) * invDet;
  target[13] =
    (a0 * a9 * a14 - a0 * a10 * a13 - a8 * a1 * a14 + a8 * a2 * a13 + a12 * a1 * a10 - a12 * a2 * a9) * invDet;
  target[2] = (a1 * a6 * a15 - a1 * a7 * a14 - a5 * a2 * a15 + a5 * a3 * a14 + a13 * a2 * a7 - a13 * a3 * a6) * invDet;
  target[6] = (-a0 * a6 * a15 + a0 * a7 * a14 + a4 * a2 * a15 - a4 * a3 * a14 - a12 * a2 * a7 + a12 * a3 * a6) * invDet;
  target[10] = (a0 * a5 * a15 - a0 * a7 * a13 - a4 * a1 * a15 + a4 * a3 * a13 + a12 * a1 * a7 - a12 * a3 * a5) * invDet;
  target[14] =
    (-a0 * a5 * a14 + a0 * a6 * a13 + a4 * a1 * a14 - a4 * a2 * a13 - a12 * a1 * a6 + a12 * a2 * a5) * invDet;
  target[3] = (-a1 * a6 * a11 + a1 * a7 * a10 + a5 * a2 * a11 - a5 * a3 * a10 - a9 * a2 * a7 + a9 * a3 * a6) * invDet;
  target[7] = (a0 * a6 * a11 - a0 * a7 * a10 - a4 * a2 * a11 + a4 * a3 * a10 + a8 * a2 * a7 - a8 * a3 * a6) * invDet;
  target[11] = (-a0 * a5 * a11 + a0 * a7 * a9 + a4 * a1 * a11 - a4 * a3 * a9 - a8 * a1 * a7 + a8 * a3 * a5) * invDet;
  target[15] = (a0 * a5 * a10 - a0 * a6 * a9 - a4 * a1 * a10 + a4 * a2 * a9 + a8 * a1 * a6 - a8 * a2 * a5) * invDet;
  return target;
}

/**
 * Packs the water uniform block for one frame, writing into optional reusable scratch buffers for zero per-frame
 * allocations.
 *
 * @param input - Camera, animation, Maelstrom, and texture state for this frame.
 * @param out - Optional reusable output buffer of at least {@link WATER_UNIFORM_FLOATS} floats.
 * @param invScratch - Optional reusable 16-element scratch buffer for matrix inversion.
 * @returns The packed uniform block ({@link WATER_UNIFORM_FLOATS} floats).
 * @throws {RangeError} When the matrix is singular, origin is non-finite, or `out` is too small.
 */
export function packWaterUniform(
  input: WaterUniformInput,
  out?: Float32Array,
  invScratch?: Float64Array,
): Float32Array {
  if (!Number.isFinite(input.originX) || !Number.isFinite(input.originY)) {
    throw new RangeError("water origin must be finite");
  }
  if (out !== undefined && out.length < WATER_UNIFORM_FLOATS) {
    throw new RangeError(
      `water uniform buffer needs at least ${String(WATER_UNIFORM_FLOATS)} floats, got ${String(out.length)}`,
    );
  }

  const inverse = invertMatrix4(input.viewProjection, invScratch);
  const data = out ?? new Float32Array(WATER_UNIFORM_FLOATS);
  for (let i = 0; i < 16; i += 1) {
    data[i] = inverse[i] ?? 0;
  }

  data[16] = input.originX;
  data[17] = input.originY;
  data[18] = WORLD_EXTENT_YARDS;
  data[19] = WORLD_CELLS_PER_AXIS;

  data[20] = effectiveWaterTime(input.timeSeconds, input.animated, input.reducedMotion);
  data[21] = input.calm ? 0.0 : 1.0;
  data[22] = input.zoom;
  data[23] = input.hasCoast ? 1.0 : 0.0;

  const useMaelstromTex = input.hasMaelstromTex === true && input.maelstromRadius > 0;
  data[24] = input.maelstromCenter[0];
  data[25] = input.maelstromCenter[1];
  data[26] = useMaelstromTex ? 0 : input.maelstromRadius;
  data[27] = Math.max(1, input.liquidsTexSize);

  data[28] = continentOutlineStrength(input.zoom);
  data[29] = CONTINENT_OUTLINE_MAX_ZOOM;
  data[30] = useMaelstromTex ? input.maelstromRadius : 0;
  data[31] = 0;

  return data;
}

/**
 * Tests conservatively whether the Maelstrom bounding square `[cx ± r, cy ± r]` on `z = 0` intersects the camera
 * frustum using zero heap allocations.
 *
 * @param viewProjection - Column-major 4x4 RTC view-projection matrix relative to `(originX, originY)`.
 * @param originX - Camera origin X in world yards.
 * @param originY - Camera origin Y in world yards.
 * @param centerAdt - Maelstrom `[x, y]` centre in ADT cells.
 * @param radiusAdt - Maelstrom radius in ADT cells.
 * @returns `true` when the bounding square may be visible; `false` when wholly outside any clip plane or invalid.
 */
export function isMaelstromVisible(
  viewProjection: ArrayLike<number>,
  originX: number,
  originY: number,
  centerAdt: readonly [number, number],
  radiusAdt: number,
): boolean {
  const hasValidParams =
    viewProjection.length >= 16 &&
    Number.isFinite(radiusAdt) &&
    radiusAdt > 0 &&
    Number.isFinite(centerAdt[0]) &&
    Number.isFinite(centerAdt[1]) &&
    Number.isFinite(originX) &&
    Number.isFinite(originY);
  if (!hasValidParams) {
    return false;
  }

  const yardsPerAdt = WORLD_EXTENT_YARDS / WORLD_CELLS_PER_AXIS;
  const minX = (centerAdt[0] - radiusAdt) * yardsPerAdt - originX;
  const maxX = (centerAdt[0] + radiusAdt) * yardsPerAdt - originX;
  const minY = (centerAdt[1] - radiusAdt) * yardsPerAdt - originY;
  const maxY = (centerAdt[1] + radiusAdt) * yardsPerAdt - originY;

  const m0 = at(viewProjection, 0);
  const m1 = at(viewProjection, 1);
  const m3 = at(viewProjection, 3);
  const m4 = at(viewProjection, 4);
  const m5 = at(viewProjection, 5);
  const m7 = at(viewProjection, 7);
  const m12 = at(viewProjection, 12);
  const m13 = at(viewProjection, 13);
  const m15 = at(viewProjection, 15);

  let outLeft = 0;
  let outRight = 0;
  let outBottom = 0;
  let outTop = 0;
  let outBehind = 0;

  for (let i = 0; i < 4; i += 1) {
    const x = (i & 1) === 0 ? minX : maxX;
    const y = (i & 2) === 0 ? minY : maxY;
    const cx = m0 * x + m4 * y + m12;
    const cy = m1 * x + m5 * y + m13;
    const cw = m3 * x + m7 * y + m15;
    if (cw <= 0) {
      outBehind += 1;
    }
    if (cx + cw < 0) {
      outLeft += 1;
    }
    if (cw - cx < 0) {
      outRight += 1;
    }
    if (cy + cw < 0) {
      outBottom += 1;
    }
    if (cw - cy < 0) {
      outTop += 1;
    }
  }

  const fullyOutside = outBehind === 4 || outLeft === 4 || outRight === 4 || outBottom === 4 || outTop === 4;
  return !fullyOutside;
}
