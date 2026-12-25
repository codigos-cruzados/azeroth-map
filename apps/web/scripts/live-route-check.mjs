/**
 * Live Playwright WebGPU verification pass for route overlay and walkability overlay (issue #17, part 00 section 10.5,
 * part 05 section 9).
 *
 * Imports nothing from `playwright`: the lead invokes {@link runLiveRouteCheck} from the repository's Playwright MCP
 * server with its active `page` object. Pure validation, sampling, agreement, detail-stretch extraction, gate
 * evaluation, and summary formatting helpers are exported for unit tests.
 */

import { join } from "node:path";

/** The eleven valid route leg modes (C5 / C6). */
export const ROUTE_MODES = Object.freeze([
  "walk",
  "swim",
  "steep",
  "flight",
  "boat",
  "zeppelin",
  "tram",
  "elevator",
  "portal",
  "crossing",
  "hearthstone",
]);

/** Set of valid route leg modes for O(1) validation. */
const ROUTE_MODE_SET = new Set(ROUTE_MODES);

/** The four required sample checks of the live pass (part 00 Table 12.1 LC34). */
export const REQUIRED_SAMPLE_CHECKS = Object.freeze(["elevator", "zeppelinBlend", "bridge", "tunnel"]);

/** Set of valid required sample check names. */
const REQUIRED_CHECK_SET = new Set(REQUIRED_SAMPLE_CHECKS);

/** Minimum number of stops in a corridor. */
const MIN_STOPS = 2;

/** Maximum number of stops in a corridor. */
const MAX_STOPS = 8;

/** Maximum permitted terrain flush excess p95 in displayed yards. */
export const MAX_TERRAIN_EXCESS_P95_YD = 0.05;

/** Maximum permitted structure flush excess p95 in displayed yards. */
export const MAX_STRUCTURE_EXCESS_P95_YD = 0.25;

/** Minimum walkability agreement numerator (99 / 100 = 99.0%). */
const MIN_AGREEMENT_NUMERATOR = 99;

/** Walkability agreement denominator (99 / 100 = 99.0%). */
const MIN_AGREEMENT_DENOMINATOR = 100;

/** Minimum idle window duration in seconds. */
export const MIN_IDLE_SECONDS = 5;

/** Default number of seeded on-screen pixels sampled for walkability agreement. */
const DEFAULT_SAMPLE_PIXELS = 500;

/** Default PRNG seed for deterministic pixel sampling. */
const DEFAULT_SEED = 1;

/** Default timeout waiting for route legs in milliseconds. */
const DEFAULT_ROUTE_TIMEOUT_MS = 15000;

/** Regex matching Dawn lazy-clear warnings in console/log messages. */
const LAZY_CLEAR_RE = /lazy[- ]?clear/i;

/**
 * Browser instrumentation snippet injected via CDP `Page.addScriptToEvaluateOnNewDocument` to count rAF callbacks,
 * `GPUQueue.prototype.submit` calls, and `uncapturederror` events on the active `GPUDevice`.
 */
const LIVE_INSTRUMENTATION_SCRIPT = `
(() => {
  if (window.__wowmapLiveProbe) return;
  const probe = {
    rafTotal: 0,
    gpuSubmits: 0,
    uncapturedGpuErrors: [],
  };
  window.__wowmapLiveProbe = probe;

  const origRaf = window.requestAnimationFrame.bind(window);
  window.requestAnimationFrame = function(cb) {
    return origRaf((ts) => {
      probe.rafTotal += 1;
      return cb(ts);
    });
  };

  if (typeof GPUQueue !== 'undefined' && GPUQueue.prototype && GPUQueue.prototype.submit) {
    const origSubmit = GPUQueue.prototype.submit;
    GPUQueue.prototype.submit = function(buffers) {
      probe.gpuSubmits += 1;
      return origSubmit.call(this, buffers);
    };
  }

  if (typeof GPUAdapter !== 'undefined' && GPUAdapter.prototype && GPUAdapter.prototype.requestDevice) {
    const origReq = GPUAdapter.prototype.requestDevice;
    GPUAdapter.prototype.requestDevice = async function(...args) {
      const dev = await origReq.apply(this, args);
      try {
        dev.addEventListener('uncapturederror', (ev) => {
          probe.uncapturedGpuErrors.push(
            ev.error ? (ev.error.constructor.name + ': ' + ev.error.message) : String(ev),
          );
        });
      } catch (_) {}
      return dev;
    };
  }
})();
`;

/**
 * @typedef {object} PlaywrightMouseLike
 * @property {(x: number, y: number) => Promise<void>} move - Move the pointer to CSS `(x, y)`.
 * @property {(options?: { button?: "left" | "right" | "middle" }) => Promise<void>} down - Press a mouse button.
 * @property {(options?: { button?: "left" | "right" | "middle" }) => Promise<void>} up - Release a mouse button.
 */

/**
 * @typedef {object} CdpSessionLike
 * @property {(method: string, params?: Record<string, unknown>) => Promise<unknown>} send - Send a CDP command.
 * @property {(event: string, listener: (payload: unknown) => void) => void} [on] - Subscribe to a CDP event.
 * @property {() => Promise<void>} [detach] - Detach the CDP session.
 */

/**
 * @typedef {object} PlaywrightContextLike
 * @property {(page: PlaywrightPageLike) => Promise<CdpSessionLike>} [newCDPSession] - Open a CDP session for `page`.
 */

/**
 * @typedef {object} PlaywrightPageLike
 * @property {(url: string, options?: Record<string, unknown>) => Promise<unknown>} goto - Navigate to a URL.
 * @property {<T, A = unknown>(fn: ((arg: A) => T | Promise<T>) | string, arg?: A) => Promise<T>} evaluate - Evaluate in page.
 * @property {(fn: ((arg: unknown) => unknown) | string, arg?: unknown, options?: { timeout?: number }) => Promise<unknown>} waitForFunction - Wait for a predicate in page.
 * @property {PlaywrightMouseLike} [mouse] - Mouse controller for orbiting and hovering.
 * @property {(options: { path: string }) => Promise<unknown>} screenshot - Capture a PNG screenshot to `path`.
 * @property {(options?: Record<string, unknown>) => Promise<unknown>} reload - Reload the current page.
 * @property {() => PlaywrightContextLike} [context] - Return the owning browser context.
 * @property {(event: string, listener: (payload: unknown) => void) => void} [on] - Optional Playwright event listener.
 * @property {(event: string, listener: (payload: unknown) => void) => void} [off] - Optional Playwright event removal.
 */

/**
 * @typedef {object} CorridorStop
 * @property {number} mapId - Non-negative integer map id in client frame F.
 * @property {number} x - Finite client frame F X coordinate (north) in yards.
 * @property {number} y - Finite client frame F Y coordinate (west) in yards.
 * @property {number | null} z - Finite client frame F Z coordinate (up) in yards, or `null`.
 * @property {string | null} label - Optional display label, or `null`.
 */

/**
 * @typedef {object} Corridor
 * @property {string} id - Unique identifier for screenshot filenames and reporting.
 * @property {string} name - Human-readable corridor name.
 * @property {CorridorStop[]} stops - Between 2 and 8 ordered stops in frame F.
 * @property {string[]} expectModes - Subset of the 11 route modes expected in this corridor.
 * @property {string[]} checks - Subset of `elevator`, `zeppelinBlend`, `bridge`, `tunnel`.
 */

/**
 * @typedef {object} PixelPoint
 * @property {number} x - Integer X pixel in `[0, width - 1]`.
 * @property {number} y - Integer Y pixel in `[0, height - 1]`.
 */

/**
 * @typedef {object} WalkabilitySample
 * @property {string | null} layer - Picked layer id, or `null`.
 * @property {string | null} drawn - Drawn overlay class from the debug class target, or `null`.
 * @property {string | null} expected - Expected overlay class from `classAt`, or `null`.
 */

/**
 * @typedef {object} AgreementResult
 * @property {number} total - Total samples inspected.
 * @property {number} scored - Samples on `"terrain"` or `"buildings"` with non-null `expected`.
 * @property {number} matched - Scored samples where `drawn === expected`.
 * @property {number} mismatched - Scored samples where `drawn !== expected`.
 * @property {number} excluded - Samples excluded from scoring.
 * @property {number} rate - Fraction `matched / scored` in `[0, 1]`, or `0` when `scored === 0`.
 * @property {number} pct - Percentage `(matched / scored) * 100` in `[0, 100]`, or `0` when `scored === 0`.
 * @property {boolean} passed - `true` when `scored > 0` and agreement is at least 99.0%.
 */

/**
 * @typedef {object} DetailStretch
 * @property {number} leg - Zero-based leg index.
 * @property {number} startIndex - First sample index of the contiguous stretch.
 * @property {number} endIndex - Last sample index of the contiguous stretch.
 * @property {number} count - Number of detail samples in the stretch.
 * @property {number} gapP95Yd - 95th percentile raw gap of the stretch in displayed yards.
 * @property {number} gapMaxYd - Maximum raw gap of the stretch in displayed yards.
 */

/**
 * @typedef {object} GateCheck
 * @property {string} name - Gate identifier.
 * @property {boolean} passed - Whether the gate passed.
 * @property {string | number} actual - Measured value summary.
 * @property {string} expected - Threshold description.
 */

/**
 * @typedef {object} LiveRunOptions
 * @property {string} baseUrl - Base URL of the running web stack (for example `http://127.0.0.1:8080`).
 * @property {string | null} [screenshotDir] - Directory where PNG screenshots are written, or `null` to skip writing.
 * @property {number} [samplePixels] - Number of seeded pixels sampled for walkability agreement (default `500`).
 * @property {number} [seed] - Deterministic PRNG seed for pixel sampling (default `1`).
 * @property {number} [idleSeconds] - Stationary idle measurement window in seconds (default `5`).
 * @property {number} [timeoutMs] - Maximum wait for a corridor route to become ready in ms (default `15000`).
 */

/**
 * Checks whether a value is a non-null, non-array plain object.
 *
 * @param {unknown} value - Candidate value.
 * @returns {boolean} `true` when `value` is a plain object record.
 */
function isRecord(value) {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Computes an interpolated percentile over an ascending numeric array.
 *
 * @param {readonly number[]} values - Unsorted numeric samples.
 * @param {number} p - Percentile in `[0, 100]`.
 * @returns {number} Interpolated percentile, or `0` when `values` is empty.
 */
function percentile(values, p) {
  const count = values.length;
  if (count === 0) {
    return 0;
  }
  const sorted = [...values].sort((a, b) => a - b);
  if (count === 1) {
    return sorted[0];
  }
  const rank = (p / 100) * (count - 1);
  const low = Math.floor(rank);
  const high = Math.ceil(rank);
  const interpolated = sorted[low] + (sorted[high] - sorted[low]) * (rank - low);
  return interpolated;
}

/**
 * Rounds a finite number to a fixed number of decimal places.
 *
 * @param {number} value - Input value.
 * @param {number} digits - Decimal digits.
 * @returns {number} Rounded number.
 */
function roundTo(value, digits) {
  const factor = Math.pow(10, digits);
  return Math.round(value * factor) / factor;
}

/**
 * Validates one stop entry and appends every validation error to `errors`.
 *
 * @param {unknown} raw - Raw stop entry.
 * @param {string} path - Path prefix for error messages.
 * @param {string[]} errors - Aggregated validation error list.
 * @returns {CorridorStop | null} Validated stop or `null` when invalid.
 */
function validateStop(raw, path, errors) {
  if (!isRecord(raw)) {
    errors.push(`${path}: must be an object`);
    return null;
  }
  const before = errors.length;
  const { mapId, x, y, z, label } = raw;
  if (typeof mapId !== "number" || !Number.isInteger(mapId) || mapId < 0) {
    errors.push(`${path}.mapId: must be a non-negative integer`);
  }
  if (typeof x !== "number" || !Number.isFinite(x)) {
    errors.push(`${path}.x: must be a finite number`);
  }
  if (typeof y !== "number" || !Number.isFinite(y)) {
    errors.push(`${path}.y: must be a finite number`);
  }
  const isValidZ = z === null || z === undefined || (typeof z === "number" && Number.isFinite(z));
  if (!isValidZ) {
    errors.push(`${path}.z: must be a finite number or null`);
  }
  const isValidLabel = label === null || label === undefined || typeof label === "string";
  if (!isValidLabel) {
    errors.push(`${path}.label: must be a string or null`);
  }
  if (errors.length > before) {
    return null;
  }
  return {
    mapId,
    x,
    y,
    z: z === undefined ? null : z,
    label: label === undefined ? null : label,
  };
}

/**
 * Validates one corridor entry and appends every validation error to `errors`.
 *
 * @param {unknown} raw - Raw corridor entry.
 * @param {number} index - Zero-based corridor index.
 * @param {Set<string>} seenIds - Set of previously seen corridor ids for uniqueness checking.
 * @param {string[]} errors - Aggregated validation error list.
 * @returns {Corridor | null} Validated corridor or `null` when invalid.
 */
function validateCorridor(raw, index, seenIds, errors) {
  const path = `corridors[${String(index)}]`;
  if (!isRecord(raw)) {
    errors.push(`${path}: must be an object`);
    return null;
  }
  const before = errors.length;
  const { id, name, stops, expectModes, checks } = raw;

  if (typeof id !== "string" || id.trim().length === 0) {
    errors.push(`${path}.id: must be a non-empty string`);
  } else if (seenIds.has(id)) {
    errors.push(`${path}.id: duplicate corridor id '${id}'`);
  } else {
    seenIds.add(id);
  }

  if (typeof name !== "string" || name.trim().length === 0) {
    errors.push(`${path}.name: must be a non-empty string`);
  }

  const parsedStops = [];
  if (!Array.isArray(stops)) {
    errors.push(`${path}.stops: must be an array of ${String(MIN_STOPS)} to ${String(MAX_STOPS)} stops`);
  } else {
    if (stops.length < MIN_STOPS || stops.length > MAX_STOPS) {
      errors.push(
        `${path}.stops: must have between ${String(MIN_STOPS)} and ${String(MAX_STOPS)} stops, got ${String(stops.length)}`,
      );
    }
    for (let s = 0; s < stops.length; s += 1) {
      const parsed = validateStop(stops[s], `${path}.stops[${String(s)}]`, errors);
      if (parsed !== null) {
        parsedStops.push(parsed);
      }
    }
  }

  const parsedModes = [];
  if (expectModes !== undefined) {
    if (!Array.isArray(expectModes)) {
      errors.push(`${path}.expectModes: must be an array`);
    } else {
      for (let m = 0; m < expectModes.length; m += 1) {
        const mode = expectModes[m];
        if (typeof mode !== "string" || !ROUTE_MODE_SET.has(mode)) {
          errors.push(`${path}.expectModes[${String(m)}]: unknown mode '${String(mode)}'`);
        } else {
          parsedModes.push(mode);
        }
      }
    }
  }

  const parsedChecks = [];
  if (checks !== undefined) {
    if (!Array.isArray(checks)) {
      errors.push(`${path}.checks: must be an array`);
    } else {
      for (let c = 0; c < checks.length; c += 1) {
        const check = checks[c];
        if (typeof check !== "string" || !REQUIRED_CHECK_SET.has(check)) {
          errors.push(`${path}.checks[${String(c)}]: unknown check '${String(check)}'`);
        } else {
          parsedChecks.push(check);
        }
      }
    }
  }

  if (errors.length > before) {
    return null;
  }

  return {
    id,
    name,
    stops: parsedStops,
    expectModes: parsedModes,
    checks: parsedChecks,
  };
}

/**
 * Parses and validates a corridors JSON payload, aggregating every validation error before throwing.
 *
 * Accepts either a JSON string or a parsed object `{ version: 1, corridors: [...] }`.
 *
 * @param {string | unknown} json - Raw JSON string or parsed corridors object.
 * @returns {Corridor[]} Validated list of corridors.
 * @throws {Error} When the JSON is malformed or any field fails validation; the message lists every problem found.
 */
export function parseCorridors(json) {
  let parsed = json;
  if (typeof json === "string") {
    try {
      parsed = JSON.parse(json);
    } catch (err) {
      throw new Error(`Invalid corridors JSON: ${err instanceof Error ? err.message : String(err)}`);
    }
  }

  const errors = [];
  if (!isRecord(parsed)) {
    throw new Error("corridors: root value must be an object");
  }
  if (parsed.version !== 1) {
    errors.push(`version: expected 1, got ${String(parsed.version)}`);
  }

  const corridorsOut = [];
  if (!Array.isArray(parsed.corridors)) {
    errors.push("corridors: must be a non-empty array");
  } else if (parsed.corridors.length === 0) {
    errors.push("corridors: must contain at least one corridor");
  } else {
    const seenIds = new Set();
    for (let i = 0; i < parsed.corridors.length; i += 1) {
      const corridor = validateCorridor(parsed.corridors[i], i, seenIds, errors);
      if (corridor !== null) {
        corridorsOut.push(corridor);
      }
    }
  }

  if (errors.length > 0) {
    const error = new Error(`Invalid corridors (${String(errors.length)} errors):\n- ${errors.join("\n- ")}`);
    error.errors = errors;
    throw error;
  }

  return corridorsOut;
}

/**
 * Creates a deterministic Mulberry32 PRNG returning floats in `[0, 1)`.
 *
 * @param {number} seed - Initial 32-bit integer seed.
 * @returns {() => number} Next pseudorandom float in `[0, 1)`.
 */
function mulberry32(seed) {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/**
 * Deterministically samples `count` unique integer pixel coordinates inside `[0, width) x [0, height)`.
 *
 * @param {number} width - Canvas width in pixels (positive integer).
 * @param {number} height - Canvas height in pixels (positive integer).
 * @param {number} count - Number of unique pixels to sample (non-negative integer `<= width * height`).
 * @param {number} [seed=1] - Deterministic PRNG seed.
 * @returns {PixelPoint[]} Array of `count` unique `{ x, y }` pixel points.
 * @throws {RangeError} When dimensions are not positive integers, `count` is negative or exceeds `width * height`,
 *   or `seed` is not finite.
 */
export function samplePixels(width, height, count, seed = DEFAULT_SEED) {
  if (!Number.isInteger(width) || width <= 0) {
    throw new RangeError(`width must be a positive integer, got ${String(width)}`);
  }
  if (!Number.isInteger(height) || height <= 0) {
    throw new RangeError(`height must be a positive integer, got ${String(height)}`);
  }
  if (!Number.isInteger(count) || count < 0) {
    throw new RangeError(`count must be a non-negative integer, got ${String(count)}`);
  }
  if (typeof seed !== "number" || !Number.isFinite(seed)) {
    throw new RangeError(`seed must be a finite number, got ${String(seed)}`);
  }
  const total = width * height;
  if (count > total) {
    throw new RangeError(`count (${String(count)}) exceeds canvas pixel count (${String(total)})`);
  }
  if (count === 0) {
    return [];
  }

  const nextRand = mulberry32(seed);
  const points = [];

  if (count <= total / 2) {
    const used = new Set();
    while (points.length < count) {
      const idx = Math.floor(nextRand() * total);
      if (used.has(idx)) {
        continue;
      }
      used.add(idx);
      const y = Math.floor(idx / width);
      const x = idx - y * width;
      points.push({ x, y });
    }
    return points;
  }

  // Partial Fisher-Yates shuffle guarantees O(total) termination without collision loops for dense samples.
  const indices = new Uint32Array(total);
  for (let i = 0; i < total; i += 1) {
    indices[i] = i;
  }
  for (let i = 0; i < count; i += 1) {
    const swapIdx = i + Math.floor(nextRand() * (total - i));
    const chosen = indices[swapIdx];
    indices[swapIdx] = indices[i];
    indices[i] = chosen;
    const y = Math.floor(chosen / width);
    const x = chosen - y * width;
    points.push({ x, y });
  }
  return points;
}

/**
 * Computes walkability overlay agreement between drawn and expected classes over sampled pixels.
 *
 * Pixels whose `layer` is neither `"terrain"` nor `"buildings"`, or whose `expected` is `null`, are excluded from
 * the score and counted in `excluded`. Passes when `scored > 0` and agreement is at least `99.0%`.
 *
 * @param {readonly WalkabilitySample[]} samples - Walkability pixel probe results.
 * @returns {AgreementResult} Counts, agreement rate/percentage, and pass boolean.
 * @throws {TypeError} When `samples` is not an array.
 */
export function agreement(samples) {
  if (!Array.isArray(samples)) {
    throw new TypeError("samples must be an array");
  }
  let scored = 0;
  let matched = 0;
  let excluded = 0;

  for (const sample of samples) {
    const isSurface =
      sample !== null && typeof sample === "object" && (sample.layer === "terrain" || sample.layer === "buildings");
    const hasExpected = isSurface && sample.expected !== null && sample.expected !== undefined;
    if (!hasExpected) {
      excluded += 1;
      continue;
    }
    scored += 1;
    if (sample.drawn === sample.expected) {
      matched += 1;
    }
  }

  const mismatched = scored - matched;
  const rate = scored === 0 ? 0 : matched / scored;
  const pct = scored === 0 ? 0 : roundTo((matched / scored) * 100, 3);
  const passed = scored > 0 && matched * MIN_AGREEMENT_DENOMINATOR >= scored * MIN_AGREEMENT_NUMERATOR;

  return {
    total: samples.length,
    scored,
    matched,
    mismatched,
    excluded,
    rate,
    pct,
    passed,
  };
}

/**
 * Checks whether a `RouteFlushSample` belongs to the `detail` row (`doodad` or undrawn `m2` samples, matching
 * `summarizeFlush` in `apps/web/src/lib/route/route-flush.ts`).
 *
 * @param {unknown} sample - Sample record from `RouteFlushReport.samples`.
 * @returns {boolean} `true` when the sample is a detail-row sample with a finite gap.
 */
function isDetailSample(sample) {
  if (!isRecord(sample)) {
    return false;
  }
  if (sample.kind !== "structure") {
    return false;
  }
  if (typeof sample.gapYd !== "number" || !Number.isFinite(sample.gapYd)) {
    return false;
  }
  const isDoodad = sample.sourceKind === "doodad";
  const isUndrawnM2 = sample.sourceKind === "m2" && sample.pickedLayer !== "buildings";
  return isDoodad || isUndrawnM2;
}

/**
 * Extracts contiguous stretches of `detail`-row samples (`doodad` or undrawn `m2`) from `RouteFlushReport.samples`
 * (L112).
 *
 * @param {readonly Record<string, unknown>[]} samples - `RouteFlushReport.samples` array in input order.
 * @returns {DetailStretch[]} Contiguous stretches with leg, index range, count, gap p95 and gap max.
 * @throws {TypeError} When `samples` is not an array.
 */
export function detailStretches(samples) {
  if (!Array.isArray(samples)) {
    throw new TypeError("samples must be an array");
  }

  const stretches = [];
  let current = null;

  /**
   * Finalizes the active stretch accumulator and pushes its summary to `stretches`.
   */
  const flushCurrent = () => {
    if (current === null) {
      return;
    }
    const gaps = current.gaps;
    stretches.push({
      leg: current.leg,
      startIndex: current.startIndex,
      endIndex: current.endIndex,
      count: gaps.length,
      gapP95Yd: roundTo(percentile(gaps, 95), 4),
      gapMaxYd: roundTo(Math.max(...gaps), 4),
    });
    current = null;
  };

  for (const sample of samples) {
    if (!isDetailSample(sample)) {
      flushCurrent();
      continue;
    }
    const leg = Number(sample.leg);
    const index = Number(sample.index);
    const gap = Number(sample.gapYd);
    const continuesCurrent = current !== null && current.leg === leg && index === current.endIndex + 1;
    if (continuesCurrent) {
      current.endIndex = index;
      current.gaps.push(gap);
    } else {
      flushCurrent();
      current = { leg, startIndex: index, endIndex: index, gaps: [gap] };
    }
  }
  flushCurrent();

  return stretches;
}

/**
 * Tests whether one corridor run satisfies a required sample check (`elevator`, `zeppelinBlend`, `bridge`, `tunnel`).
 *
 * @param {string} check - Required sample check name.
 * @param {Record<string, unknown>} corridorRun - Measured corridor run payload.
 * @returns {boolean} `true` when the required sample is present in the corridor run.
 */
function corridorHasRequiredSample(check, corridorRun) {
  const legModes = Array.isArray(corridorRun?.legModes) ? corridorRun.legModes : [];
  const samples = Array.isArray(corridorRun?.flushReport?.samples) ? corridorRun.flushReport.samples : [];

  if (check === "elevator") {
    return legModes.includes("elevator");
  }
  if (check === "zeppelinBlend") {
    // Zeppelin legs are air-only (`geometryKind: "air"`), so their own samples are always `kind: "air"`.
    // Verify the corridor includes a zeppelin leg alongside ground terrain and structure flush samples.
    const hasZeppelinLeg = legModes.includes("zeppelin");
    if (!hasZeppelinLeg) {
      return false;
    }
    let hasTerrain = false;
    let hasStructure = false;
    for (const sample of samples) {
      if (!isRecord(sample)) {
        continue;
      }
      if (sample.kind === "terrain") {
        hasTerrain = true;
      } else if (sample.kind === "structure") {
        hasStructure = true;
      }
      if (hasTerrain && hasStructure) {
        return true;
      }
    }
    return false;
  }
  if (check === "bridge") {
    return samples.some(
      (sample) =>
        isRecord(sample) &&
        sample.kind === "structure" &&
        sample.sourceKind === "wmo" &&
        typeof sample.gapYd === "number" &&
        Number.isFinite(sample.gapYd),
    );
  }
  if (check === "tunnel") {
    return samples.some(
      (sample) =>
        isRecord(sample) &&
        sample.kind === "structure" &&
        typeof sample.gapYd === "number" &&
        Number.isFinite(sample.gapYd) &&
        sample.gapYd < 0,
    );
  }
  return false;
}

/**
 * Evaluates all nine live-pass gates (part 00 Table 12.1 LC34) over a collected run and its corridor definitions.
 *
 * @param {Record<string, unknown>} run - Collected live run measurements (`corridors`, `idle`, `consoleErrors`,
 *   `uncapturedGpuErrors`, `lazyClearWarnings`).
 * @param {readonly Corridor[]} corridors - Validated corridor specifications.
 * @returns {{ passed: boolean; checks: GateCheck[] }} Overall pass boolean and one check record per gate row.
 */
export function evaluateLiveGates(run, corridors) {
  const checks = [];

  /**
   * Appends one gate check record.
   *
   * @param {string} name - Gate identifier.
   * @param {boolean} passed - Whether the gate passed.
   * @param {string | number} actual - Measured value summary.
   * @param {string} expected - Threshold description.
   */
  const record = (name, passed, actual, expected) => {
    checks.push({ name, passed, actual, expected });
  };

  const corridorRuns = Array.isArray(run?.corridors) ? run.corridors : [];
  const runsById = new Map();
  for (const entry of corridorRuns) {
    if (isRecord(entry) && typeof entry.id === "string") {
      runsById.set(entry.id, entry);
    }
  }
  const hasCorridors = Array.isArray(corridors) && corridors.length > 0 && corridorRuns.length === corridors.length;

  // 1. terrain excess p95 <= 0.05 displayed yards
  let maxTerrainExcess = null;
  let terrainValid = hasCorridors;
  for (const entry of corridorRuns) {
    const value = entry?.flushReport?.terrain?.excessP95Yd;
    if (typeof value !== "number" || !Number.isFinite(value)) {
      terrainValid = false;
    } else if (maxTerrainExcess === null || value > maxTerrainExcess) {
      maxTerrainExcess = value;
    }
  }
  record(
    "live.terrainExcessP95",
    terrainValid && maxTerrainExcess !== null && maxTerrainExcess <= MAX_TERRAIN_EXCESS_P95_YD,
    maxTerrainExcess === null ? "missing" : `${String(roundTo(maxTerrainExcess, 4))} yd`,
    `<= ${String(MAX_TERRAIN_EXCESS_P95_YD)} displayed yd`,
  );

  // 2. structure excess p95 <= 0.25 displayed yards
  let maxStructureExcess = null;
  let structureValid = hasCorridors;
  for (const entry of corridorRuns) {
    const value = entry?.flushReport?.structure?.excessP95Yd;
    if (typeof value !== "number" || !Number.isFinite(value)) {
      structureValid = false;
    } else if (maxStructureExcess === null || value > maxStructureExcess) {
      maxStructureExcess = value;
    }
  }
  record(
    "live.structureExcessP95",
    structureValid && maxStructureExcess !== null && maxStructureExcess <= MAX_STRUCTURE_EXCESS_P95_YD,
    maxStructureExcess === null ? "missing" : `${String(roundTo(maxStructureExcess, 4))} yd`,
    `<= ${String(MAX_STRUCTURE_EXCESS_P95_YD)} displayed yd`,
  );

  // 3. route.structureWithoutPlacement === 0
  let totalWithoutPlacement = 0;
  let placementValid = hasCorridors;
  for (const entry of corridorRuns) {
    const value = entry?.counters?.["route.structureWithoutPlacement"];
    if (typeof value !== "number" || !Number.isFinite(value)) {
      placementValid = false;
    } else {
      totalWithoutPlacement += value;
    }
  }
  record(
    "live.structureWithoutPlacement",
    placementValid && totalWithoutPlacement === 0,
    placementValid ? totalWithoutPlacement : "missing",
    "route.structureWithoutPlacement === 0",
  );

  // 4. walkability agreement >= 99% of sampled pixels
  let minAgreementPct = null;
  let agreementValid = hasCorridors;
  for (const entry of corridorRuns) {
    const ag = entry?.agreement;
    if (!isRecord(ag) || typeof ag.pct !== "number" || typeof ag.passed !== "boolean") {
      agreementValid = false;
    } else {
      if (!ag.passed) {
        agreementValid = false;
      }
      if (minAgreementPct === null || ag.pct < minAgreementPct) {
        minAgreementPct = ag.pct;
      }
    }
  }
  record(
    "live.walkabilityAgreement",
    agreementValid && minAgreementPct !== null,
    minAgreementPct === null ? "missing" : `${String(minAgreementPct)}%`,
    ">= 99.0% of scored pixels",
  );

  // 5. walkability.thrash === 0 && walkability.evictedWhileDesired === 0
  let totalThrash = 0;
  let totalEvicted = 0;
  let residencyValid = hasCorridors;
  for (const entry of corridorRuns) {
    const thrash = entry?.counters?.["walkability.thrash"];
    const evicted = entry?.counters?.["walkability.evictedWhileDesired"];
    if (
      typeof thrash !== "number" ||
      !Number.isFinite(thrash) ||
      typeof evicted !== "number" ||
      !Number.isFinite(evicted)
    ) {
      residencyValid = false;
    } else {
      totalThrash += thrash;
      totalEvicted += evicted;
    }
  }
  record(
    "live.walkabilityResidency",
    residencyValid && totalThrash === 0 && totalEvicted === 0,
    residencyValid ? `thrash=${String(totalThrash)}, evictedWhileDesired=${String(totalEvicted)}` : "missing",
    "walkability.thrash === 0 and walkability.evictedWhileDesired === 0",
  );

  // 6. idle: 0 rAF, 0 submits over 5 s
  const idle = run?.idle;
  const idleValid =
    isRecord(idle) &&
    typeof idle.seconds === "number" &&
    idle.seconds >= MIN_IDLE_SECONDS &&
    idle.rafFrames === 0 &&
    idle.gpuSubmits === 0;
  record(
    "live.idle",
    idleValid,
    isRecord(idle)
      ? `raf=${String(idle.rafFrames)}, submits=${String(idle.gpuSubmits)}, seconds=${String(idle.seconds)}`
      : "missing",
    `0 rAF and 0 GPU submits over >= ${String(MIN_IDLE_SECONDS)} s`,
  );

  // 7. errors: 0 console errors, 0 uncaptured GPU errors, 0 lazy-clear warnings
  const consoleErrs = Array.isArray(run?.consoleErrors) ? run.consoleErrors.length : null;
  const gpuErrs = Array.isArray(run?.uncapturedGpuErrors) ? run.uncapturedGpuErrors.length : null;
  const lazyWarnings = Array.isArray(run?.lazyClearWarnings) ? run.lazyClearWarnings.length : null;
  const errorsValid = consoleErrs === 0 && gpuErrs === 0 && lazyWarnings === 0;
  record(
    "live.errors",
    errorsValid,
    `console=${String(consoleErrs)}, gpu=${String(gpuErrs)}, lazyClear=${String(lazyWarnings)}`,
    "0 console errors, 0 uncaptured GPU errors, 0 lazy-clear warnings",
  );

  // 8. required samples: elevator, zeppelinBlend, bridge, tunnel
  const missingDetails = [];
  const satisfiedGlobal = new Set();
  if (Array.isArray(corridors)) {
    for (const corridor of corridors) {
      const corridorRun = runsById.get(corridor.id);
      for (const reqCheck of corridor.checks ?? []) {
        if (corridorRun !== undefined && corridorHasRequiredSample(reqCheck, corridorRun)) {
          satisfiedGlobal.add(reqCheck);
        } else {
          missingDetails.push(`${corridor.id}:${reqCheck}`);
        }
      }
    }
  }
  for (const required of REQUIRED_SAMPLE_CHECKS) {
    if (!satisfiedGlobal.has(required)) {
      const alreadyNoted = missingDetails.some((item) => item.endsWith(`:${required}`));
      if (!alreadyNoted) {
        missingDetails.push(`run:${required}`);
      }
    }
  }
  record(
    "live.requiredSamples",
    hasCorridors && missingDetails.length === 0,
    missingDetails.length === 0 ? REQUIRED_SAMPLE_CHECKS.join(", ") : `missing: ${missingDetails.join(", ")}`,
    "elevator, zeppelinBlend, bridge, tunnel present in corridors listing them",
  );

  // 9. reload: the panel reopens with the same stops
  const reloadFailures = [];
  for (const corridor of Array.isArray(corridors) ? corridors : []) {
    const corridorRun = runsById.get(corridor.id);
    const ok = corridorRun?.reload?.panelOpen === true && corridorRun?.reload?.stopsMatch === true;
    if (!ok) {
      reloadFailures.push(corridor.id);
    }
  }
  record(
    "live.reload",
    hasCorridors && reloadFailures.length === 0,
    reloadFailures.length === 0 ? "all reopened with matching stops" : `failed: ${reloadFailures.join(", ")}`,
    "panel reopens with the same stops on reload",
  );

  const passed = checks.every((check) => check.passed);
  return { passed, checks };
}

/**
 * Formats a concise plain-text summary of a live route check run, including gate statuses and the L112 detail
 * stretches list.
 *
 * @param {Record<string, unknown>} result - Result object returned inside {@link runLiveRouteCheck}.
 * @returns {string} Multi-line human-readable summary.
 */
export function formatSummary(result) {
  const lines = [];
  const status = result?.status;
  if (status === 2) {
    lines.push(`LIVE ROUTE CHECK: CANNOT RUN (status 2)`);
    if (typeof result?.reason === "string" && result.reason.length > 0) {
      lines.push(`Reason: ${result.reason}`);
    }
    return lines.join("\n");
  }

  const label = status === 0 ? "PASS" : "FAIL";
  lines.push(`LIVE ROUTE CHECK: ${label} (status ${String(status)})`);
  lines.push("");
  lines.push("Gates:");
  const checks = Array.isArray(result?.gates?.checks) ? result.gates.checks : [];
  for (const check of checks) {
    const mark = check.passed ? "PASS" : "FAIL";
    lines.push(`- [${mark}] ${check.name}: actual=${String(check.actual)} (expected ${check.expected})`);
  }

  const corridors = Array.isArray(result?.corridors) ? result.corridors : [];
  if (corridors.length > 0) {
    lines.push("");
    lines.push("Corridors:");
    for (const corridor of corridors) {
      const tP95 = corridor?.flushReport?.terrain?.excessP95Yd;
      const sP95 = corridor?.flushReport?.structure?.excessP95Yd;
      const agPct = corridor?.agreement?.pct;
      const stretches = Array.isArray(corridor?.detailStretches) ? corridor.detailStretches : [];
      lines.push(
        `- ${corridor.id} (${corridor.name}): terrainExcessP95=${String(tP95)} yd, structureExcessP95=${String(sP95)} yd, walkability=${String(agPct)}%, detailStretches=${String(stretches.length)}`,
      );
    }

    const allStretches = [];
    for (const corridor of corridors) {
      for (const stretch of corridor?.detailStretches ?? []) {
        allStretches.push({ corridorId: corridor.id, ...stretch });
      }
    }
    lines.push("");
    lines.push(`Detail stretches (L112): ${String(allStretches.length)}`);
    for (const st of allStretches) {
      lines.push(
        `- ${st.corridorId} leg ${String(st.leg)} samples ${String(st.startIndex)}..${String(st.endIndex)} (count=${String(st.count)}, gapP95=${String(st.gapP95Yd)} yd, gapMax=${String(st.gapMaxYd)} yd)`,
      );
    }
  }

  return lines.join("\n");
}

/**
 * Builds the `localStorage["wowmap.route"]` JSON payload (`RouteStateV1`) for one corridor.
 *
 * @param {Corridor} corridor - Validated corridor.
 * @returns {string} Serialized `RouteStateV1` JSON string.
 */
function buildCorridorRouteStorage(corridor) {
  return JSON.stringify({
    version: 1,
    open: true,
    stops: corridor.stops.map((stop, idx) => ({
      mapId: stop.mapId,
      x: stop.x,
      y: stop.y,
      z: stop.z,
      label: stop.label ?? `Stop ${String(idx + 1)}`,
    })),
    profileId: null,
    options: { avoidSteep: false, useHearthstone: true },
    variant: "fastest",
  });
}

/**
 * Orbits the camera by a vertical right-drag delta to reach an approximate target pitch.
 *
 * @param {PlaywrightPageLike} page - Active Playwright page.
 * @param {{ left: number; top: number; width: number; height: number }} rect - Canvas bounding box.
 * @param {number} dyPx - Vertical drag delta in CSS pixels (negative pitches up into 2.5D).
 * @param {number} [steps=16] - Interpolation step count.
 * @returns {Promise<void>} Resolves when the orbit drag completes.
 */
async function orbitPitch(page, rect, dyPx, steps = 16) {
  if (!page.mouse) {
    return;
  }
  const cx = rect.left + rect.width * 0.5;
  const cy = rect.top + rect.height * 0.5;
  await page.mouse.move(cx, cy);
  await page.mouse.down({ button: "right" });
  for (let i = 1; i <= steps; i += 1) {
    await page.mouse.move(cx, cy + (dyPx * i) / steps);
  }
  await page.mouse.up({ button: "right" });
}

/**
 * Captures a screenshot when `screenshotDir` is configured and records its path.
 *
 * @param {PlaywrightPageLike} page - Active Playwright page.
 * @param {string | null} screenshotDir - Target directory, or `null` to skip.
 * @param {string} filename - Output PNG filename.
 * @param {string[]} captured - List collecting written paths.
 * @returns {Promise<void>} Resolves when capture completes.
 */
async function captureShot(page, screenshotDir, filename, captured) {
  if (!screenshotDir) {
    return;
  }
  const fullPath = join(screenshotDir, filename);
  await page.screenshot({ path: fullPath });
  captured.push(fullPath);
}

/**
 * Runs the live Playwright verification pass across all corridors using the caller's Playwright `page` (part 00
 * section 10.5, part 05 section 9).
 *
 * Returns status `0` when every gate passes, `1` when any gate fails, and `2` when the pass cannot run (invalid
 * corridors, page load failure, no WebGPU adapter, or missing `window.__wowmapDebug`).
 *
 * @param {PlaywrightPageLike} page - Playwright page instance supplied by the lead's MCP session.
 * @param {string | unknown} corridors - Raw corridors JSON or parsed `{ version: 1, corridors: [...] }` object.
 * @param {LiveRunOptions} options - Run options (`baseUrl`, `screenshotDir`, `samplePixels`, `seed`).
 * @returns {Promise<{ summary: string; result: Record<string, unknown>; status: 0 | 1 | 2 }>} Summary, full result, and status.
 */
export async function runLiveRouteCheck(page, corridors, options) {
  const baseUrl = typeof options?.baseUrl === "string" ? options.baseUrl.replace(/\/+$/, "") : "";
  const screenshotDir =
    typeof options?.screenshotDir === "string" && options.screenshotDir.length > 0 ? options.screenshotDir : null;
  const pixelCount = options?.samplePixels ?? DEFAULT_SAMPLE_PIXELS;
  const seed = options?.seed ?? DEFAULT_SEED;
  const idleSeconds = options?.idleSeconds ?? MIN_IDLE_SECONDS;
  const timeoutMs = options?.timeoutMs ?? DEFAULT_ROUTE_TIMEOUT_MS;

  /**
   * Builds a status-2 cannot-run return payload.
   *
   * @param {string} reason - Why the pass could not run.
   * @returns {{ summary: string; result: Record<string, unknown>; status: 2 }} Status-2 response.
   */
  const cannotRun = (reason) => {
    const result = {
      status: 2,
      reason,
      corridors: [],
      idle: null,
      consoleErrors: [],
      uncapturedGpuErrors: [],
      lazyClearWarnings: [],
      screenshots: [],
      gates: { passed: false, checks: [] },
    };
    return { summary: formatSummary(result), result, status: 2 };
  };

  if (baseUrl.length === 0) {
    return cannotRun("options.baseUrl is required");
  }

  let parsedCorridors;
  try {
    parsedCorridors = parseCorridors(corridors);
  } catch (err) {
    return cannotRun(err instanceof Error ? err.message : String(err));
  }

  const consoleErrors = [];
  const uncapturedGpuErrors = [];
  const lazyClearWarnings = [];
  const screenshots = [];
  let cdp = null;

  /**
   * Drains any recorded `uncapturederror` messages from the current document's live probe before navigation.
   *
   * @returns {Promise<void>} Resolves after appending drained errors to `uncapturedGpuErrors`.
   */
  const collectUncapturedGpuErrors = async () => {
    const errs = await page.evaluate(() => {
      const probe = globalThis.window?.__wowmapLiveProbe;
      if (!probe || !Array.isArray(probe.uncapturedGpuErrors)) {
        return [];
      }
      return probe.uncapturedGpuErrors.splice(0, probe.uncapturedGpuErrors.length);
    });
    if (Array.isArray(errs)) {
      for (const item of errs) {
        uncapturedGpuErrors.push(String(item));
      }
    }
  };

  const onConsoleMessage = (msg) => {
    const text = typeof msg?.text === "function" ? String(msg.text()) : String(msg?.text ?? "");
    const type = typeof msg?.type === "function" ? String(msg.type()) : String(msg?.type ?? "");
    if (type === "error") {
      consoleErrors.push(text);
    }
    if (LAZY_CLEAR_RE.test(text)) {
      lazyClearWarnings.push(text);
    }
  };

  if (typeof page.on === "function") {
    page.on("console", onConsoleMessage);
  }

  try {
    if (typeof page.context === "function") {
      const ctx = page.context();
      if (ctx && typeof ctx.newCDPSession === "function") {
        cdp = await ctx.newCDPSession(page);
        await cdp.send("Page.enable");
        await cdp.send("Runtime.enable");
        await cdp.send("Log.enable");
        await cdp.send("Page.addScriptToEvaluateOnNewDocument", { source: LIVE_INSTRUMENTATION_SCRIPT });
      }
    }

    try {
      await page.goto(`${baseUrl}/`);
    } catch (err) {
      return cannotRun(`Page load failed: ${err instanceof Error ? err.message : String(err)}`);
    }

    const gpuCheck = await page.evaluate(async () => {
      const nav = globalThis.navigator;
      if (!nav || !nav.gpu) {
        return { available: false };
      }
      const adapter = await nav.gpu.requestAdapter({ powerPreference: "high-performance" });
      return { available: Boolean(adapter) };
    });

    if (!gpuCheck || gpuCheck.available !== true) {
      return cannotRun("WebGPU is not available (navigator.gpu or adapter missing)");
    }

    const corridorRuns = [];

    for (const corridor of parsedCorridors) {
      const storageJson = buildCorridorRouteStorage(corridor);
      await page.evaluate(
        ({ routeJson }) => {
          globalThis.localStorage.setItem("wowmap.route", routeJson);
          globalThis.localStorage.setItem(
            "wowmap.options",
            JSON.stringify({
              buildings: true,
              trees: true,
              grid: true,
              fps: true,
              walkability: false,
              reducedMotion: null,
            }),
          );
        },
        { routeJson: storageJson },
      );

      // Drain GPU errors from the previous document before navigating to this corridor.
      await collectUncapturedGpuErrors();
      // `readDebugFlags` parses all `debug` query params, so both probes are active in one load.
      await page.goto(`${baseUrl}/?debug=route&debug=walkability`);

      const hasDebugGlobal = await page.evaluate(() => {
        const api = globalThis.window?.__wowmapDebug;
        return Boolean(
          api &&
          typeof api.probeRouteFlush === "function" &&
          typeof api.walkabilityAt === "function" &&
          typeof api.counters === "function",
        );
      });

      if (!hasDebugGlobal) {
        return cannotRun("window.__wowmapDebug is missing (expected probeRouteFlush, walkabilityAt, counters)");
      }

      await page.waitForFunction(
        () => {
          const api = globalThis.window?.__wowmapDebug;
          const counters = api ? api.counters() : {};
          return typeof counters["route.legs"] === "number" && counters["route.legs"] > 0;
        },
        undefined,
        { timeout: timeoutMs },
      );

      const canvasRect = await page.evaluate(() => {
        const c = globalThis.document.querySelector("canvas");
        const r = c ? c.getBoundingClientRect() : null;
        return r
          ? { left: r.left, top: r.top, width: r.width, height: r.height, pxW: c.width, pxH: c.height }
          : { left: 0, top: 48, width: 1600, height: 852, pxW: 1600, pxH: 852 };
      });

      await captureShot(page, screenshotDir, `${corridor.id}-2d-walk-off.png`, screenshots);

      // Hover and select each leg in the route panel.
      const legModes = await page.evaluate(() => {
        const steps = Array.from(globalThis.document.querySelectorAll("[data-route-step]"));
        const modes = [];
        for (const el of steps) {
          el.dispatchEvent(new globalThis.MouseEvent("mouseenter", { bubbles: true }));
          const button = el.querySelector("button");
          if (button instanceof globalThis.HTMLElement) {
            button.click();
          } else if (el instanceof globalThis.HTMLElement) {
            el.click();
          }
          const mode = el.getAttribute("data-route-mode");
          if (mode) {
            modes.push(mode);
          }
        }
        return modes;
      });

      // Pitch 30 deg (~ -120 px at -0.25 deg/px) then pitch 55 deg (~ -100 px more).
      await orbitPitch(page, canvasRect, -120, 12);
      await captureShot(page, screenshotDir, `${corridor.id}-25d-p30-walk-off.png`, screenshots);

      await orbitPitch(page, canvasRect, -100, 12);
      await captureShot(page, screenshotDir, `${corridor.id}-25d-p55-walk-off.png`, screenshots);

      const flushReport = await page.evaluate(async () => globalThis.window.__wowmapDebug.probeRouteFlush(512));

      // Toggle walkability on and capture 2D, pitch 30, pitch 55.
      await page.evaluate(() => {
        globalThis.localStorage.setItem(
          "wowmap.options",
          JSON.stringify({
            buildings: true,
            trees: true,
            grid: true,
            fps: true,
            walkability: true,
            reducedMotion: null,
          }),
        );
      });
      await collectUncapturedGpuErrors();
      await page.goto(`${baseUrl}/?debug=route&debug=walkability`);
      await page.waitForFunction(
        () => {
          const api = globalThis.window?.__wowmapDebug;
          const counters = api ? api.counters() : {};
          return typeof counters["route.legs"] === "number" && counters["route.legs"] > 0;
        },
        undefined,
        { timeout: timeoutMs },
      );

      await captureShot(page, screenshotDir, `${corridor.id}-2d-walk-on.png`, screenshots);
      await orbitPitch(page, canvasRect, -120, 12);
      await captureShot(page, screenshotDir, `${corridor.id}-25d-p30-walk-on.png`, screenshots);
      await orbitPitch(page, canvasRect, -100, 12);
      await captureShot(page, screenshotDir, `${corridor.id}-25d-p55-walk-on.png`, screenshots);

      const points = samplePixels(canvasRect.pxW, canvasRect.pxH, pixelCount, seed);
      const walkSamples = await page.evaluate(
        async ({ pts }) => {
          const out = [];
          for (const pt of pts) {
            out.push(await globalThis.window.__wowmapDebug.walkabilityAt(pt.x, pt.y));
          }
          return out;
        },
        { pts: points },
      );

      const counters = await page.evaluate(() => globalThis.window.__wowmapDebug.counters());

      // Reload check: panel reopens with the same stops.
      await collectUncapturedGpuErrors();
      await page.reload();
      await page.waitForFunction(
        () => globalThis.document.querySelectorAll("[data-route-stop]").length > 0,
        undefined,
        { timeout: timeoutMs },
      );
      const reloadStopCount = await page.evaluate(
        () => globalThis.document.querySelectorAll("[data-route-stop]").length,
      );

      corridorRuns.push({
        id: corridor.id,
        name: corridor.name,
        legModes,
        flushReport,
        detailStretches: detailStretches(flushReport?.samples ?? []),
        agreement: agreement(walkSamples),
        counters,
        reload: {
          panelOpen: reloadStopCount > 0,
          stopsMatch: reloadStopCount === corridor.stops.length,
          stopCount: reloadStopCount,
        },
      });
    }

    // Idle check without ?debug= flags (L115).
    await collectUncapturedGpuErrors();
    if (cdp !== null) {
      await cdp.send("Emulation.setEmulatedMedia", {
        features: [{ name: "prefers-reduced-motion", value: "reduce" }],
      });
    }
    await page.goto(`${baseUrl}/`);
    // Allow initial frame settle before measuring the stationary idle window.
    await page.evaluate(
      async ({ settleMs }) => {
        await new Promise((resolve) => setTimeout(resolve, settleMs));
      },
      { settleMs: 1500 },
    );

    const idleBefore = await page.evaluate(() => {
      const probe = globalThis.window?.__wowmapLiveProbe;
      return {
        hasProbe: Boolean(probe),
        rafTotal: probe ? probe.rafTotal : null,
        gpuSubmits: probe ? probe.gpuSubmits : null,
      };
    });
    // Stationary idle measurement window requires an explicit wall-clock duration (part 05 section 9).
    await page.evaluate(
      async ({ waitMs }) => {
        await new Promise((resolve) => setTimeout(resolve, waitMs));
      },
      { waitMs: idleSeconds * 1000 },
    );
    const idleAfter = await page.evaluate(() => {
      const probe = globalThis.window?.__wowmapLiveProbe;
      return {
        hasProbe: Boolean(probe),
        rafTotal: probe ? probe.rafTotal : null,
        gpuSubmits: probe ? probe.gpuSubmits : null,
      };
    });
    await collectUncapturedGpuErrors();

    const probeMeasured = idleBefore?.hasProbe === true && idleAfter?.hasProbe === true;
    const idle = {
      seconds: idleSeconds,
      rafFrames: probeMeasured ? Number(idleAfter.rafTotal) - Number(idleBefore.rafTotal) : null,
      gpuSubmits: probeMeasured ? Number(idleAfter.gpuSubmits) - Number(idleBefore.gpuSubmits) : null,
    };

    const run = {
      corridors: corridorRuns,
      idle,
      consoleErrors,
      uncapturedGpuErrors,
      lazyClearWarnings,
      screenshots,
    };
    const gates = evaluateLiveGates(run, parsedCorridors);
    const status = gates.passed ? 0 : 1;
    const result = { status, ...run, gates };
    return { summary: formatSummary(result), result, status };
  } finally {
    if (typeof page.off === "function") {
      page.off("console", onConsoleMessage);
    }
    if (cdp !== null && typeof cdp.detach === "function") {
      await cdp.detach();
    }
  }
}
