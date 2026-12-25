import { describe, expect, it, vi } from "vitest";
import type { CameraState } from "@wowmap/engine";
import { CAMERA_BEARING_EPSILON_DEG, CAMERA_EMIT_INTERVAL_MS, CameraEventThrottler } from "./engine-bridge";
import { MapUiState, defaultOptions } from "./state/map-state.svelte";

/**
 * Creates a camera pose helper with sensible defaults for throttling tests.
 *
 * @param overrides - Fields overriding the default pose.
 * @returns A complete {@link CameraState}.
 */
function makePose(overrides: Partial<CameraState> = {}): CameraState {
  return {
    centerX: overrides.centerX ?? 34000,
    centerY: overrides.centerY ?? 34000,
    zoom: overrides.zoom ?? 4,
    bearingDeg: overrides.bearingDeg ?? 0,
    pitchDeg: overrides.pitchDeg ?? 0,
  };
}

/** Deterministic fake timer harness for {@link CameraEventThrottler} tests. */
interface FakeClock {
  /** Current simulated monotonic time in milliseconds. */
  timeMs: number;
  /** Advances simulated time and executes every scheduled timer due by the new timestamp. */
  advance(ms: number): void;
  /** Number of currently armed timers. */
  activeTimerCount(): number;
  /** Options object ready to pass into {@link CameraEventThrottler}. */
  readonly options: {
    readonly now: () => number;
    readonly setTimer: (callback: () => void, delayMs: number) => ReturnType<typeof setTimeout>;
    readonly clearTimer: (handle: ReturnType<typeof setTimeout>) => void;
  };
}

/**
 * Builds a deterministic fake clock and timer queue so tests never sleep.
 *
 * @returns Controllable {@link FakeClock}.
 */
function createFakeClock(): FakeClock {
  let nextHandle = 1;
  const timers = new Map<number, { readonly dueAt: number; readonly callback: () => void }>();

  const clock: FakeClock = {
    timeMs: 0,
    advance(ms: number): void {
      const target = clock.timeMs + ms;
      let keepRunning = true;
      while (keepRunning) {
        let earliestId: number | undefined;
        let earliestDue = Number.POSITIVE_INFINITY;
        for (const [id, entry] of timers) {
          if (entry.dueAt <= target && entry.dueAt < earliestDue) {
            earliestDue = entry.dueAt;
            earliestId = id;
          }
        }
        if (earliestId === undefined) {
          keepRunning = false;
          continue;
        }
        const entry = timers.get(earliestId);
        timers.delete(earliestId);
        if (entry !== undefined) {
          clock.timeMs = entry.dueAt;
          entry.callback();
        }
      }
      clock.timeMs = target;
    },
    activeTimerCount(): number {
      return timers.size;
    },
    options: {
      now: () => clock.timeMs,
      setTimer: (callback: () => void, delayMs: number) => {
        const id = nextHandle;
        nextHandle += 1;
        timers.set(id, { dueAt: clock.timeMs + Math.max(0, delayMs), callback });
        return id as unknown as ReturnType<typeof setTimeout>;
      },
      clearTimer: (handle: ReturnType<typeof setTimeout>) => {
        timers.delete(handle as unknown as number);
      },
    },
  };
  return clock;
}

describe("CameraEventThrottler (~15 Hz UI camera throttle + bearing quantization + trailing flush)", () => {
  it("throttles a 60 Hz pan burst to ~15 Hz and flushes the exact final pose on settle", () => {
    const clock = createFakeClock();
    const emitted: CameraState[] = [];
    const throttler = new CameraEventThrottler((pose) => emitted.push(pose), clock.options);

    // 30 frames at 60 Hz (~480 ms total): expect immediate first emit + throttled ticks (~15 Hz), far below 30.
    for (let frame = 0; frame < 30; frame++) {
      throttler.push(makePose({ centerX: 34000 + frame * 10 }));
      if (frame < 29) {
        clock.advance(16);
      }
    }

    expect(CAMERA_EMIT_INTERVAL_MS).toBe(66);
    expect(emitted.length).toBeGreaterThanOrEqual(5);
    expect(emitted.length).toBeLessThanOrEqual(9);
    expect(emitted[0]?.centerX).toBe(34000);

    // Once motion stops, the trailing timer flushes the exact final frame pose.
    clock.advance(CAMERA_EMIT_INTERVAL_MS);
    expect(emitted[emitted.length - 1]).toEqual(makePose({ centerX: 34000 + 29 * 10 }));
    expect(clock.activeTimerCount()).toBe(0);
  });

  it("quantizes sub-0.1 deg bearing updates during motion and flushes the exact final bearing on settle", () => {
    const clock = createFakeClock();
    const emitted: CameraState[] = [];
    const throttler = new CameraEventThrottler((pose) => emitted.push(pose), clock.options);

    expect(CAMERA_BEARING_EPSILON_DEG).toBe(0.1);
    throttler.push(makePose({ bearingDeg: 10.0 }));
    expect(emitted).toHaveLength(1);

    // Sub-threshold bearing-only micro-changes at 66 ms intervals are suppressed while moving.
    clock.advance(CAMERA_EMIT_INTERVAL_MS);
    throttler.push(makePose({ bearingDeg: 10.04 }));
    expect(emitted).toHaveLength(1);

    clock.advance(CAMERA_EMIT_INTERVAL_MS - 10);
    throttler.push(makePose({ bearingDeg: 10.09 }));
    expect(emitted).toHaveLength(1);

    // Crossing the > 0.1 deg threshold emits immediately once interval has elapsed.
    clock.advance(CAMERA_EMIT_INTERVAL_MS);
    // Note: advancing by full interval above already flushed 10.09 on settle; verify fresh jump > 0.1 deg.
    expect(emitted[emitted.length - 1]?.bearingDeg).toBe(10.09);

    clock.advance(CAMERA_EMIT_INTERVAL_MS);
    throttler.push(makePose({ bearingDeg: 10.25 }));
    expect(emitted[emitted.length - 1]?.bearingDeg).toBe(10.25);
  });

  it("holds bearing steady on sub-threshold drift during pan, then flushes exact bearing once settled", () => {
    const clock = createFakeClock();
    const emitted: CameraState[] = [];
    const throttler = new CameraEventThrottler((pose) => emitted.push(pose), clock.options);

    throttler.push(makePose({ centerX: 1000, bearingDeg: 0 }));
    clock.advance(CAMERA_EMIT_INTERVAL_MS);
    throttler.push(makePose({ centerX: 1200, bearingDeg: 0.05 }));

    // Intermediate pan update keeps bearing at 0 so the compass DOM is not invalidated for 0.05 deg noise.
    expect(emitted).toHaveLength(2);
    expect(emitted[1]).toEqual(makePose({ centerX: 1200, bearingDeg: 0 }));

    // Trailing flush delivers the exact unquantized bearing once motion stops.
    clock.advance(CAMERA_EMIT_INTERVAL_MS);
    expect(emitted).toHaveLength(3);
    expect(emitted[2]).toEqual(makePose({ centerX: 1200, bearingDeg: 0.05 }));
  });

  it("supports explicit flush and cancels pending timers on dispose", () => {
    const clock = createFakeClock();
    const emit = vi.fn();
    const throttler = new CameraEventThrottler(emit, clock.options);

    throttler.push(makePose({ centerX: 100 }));
    clock.advance(16);
    throttler.push(makePose({ centerX: 200 }));
    expect(emit).toHaveBeenCalledTimes(1);

    throttler.flush();
    expect(emit).toHaveBeenCalledTimes(2);
    expect(emit).toHaveBeenLastCalledWith(makePose({ centerX: 200 }));
    expect(clock.activeTimerCount()).toBe(0);

    clock.advance(16);
    throttler.push(makePose({ centerX: 300 }));
    expect(clock.activeTimerCount()).toBe(1);

    throttler.dispose();
    expect(clock.activeTimerCount()).toBe(0);
    clock.advance(CAMERA_EMIT_INTERVAL_MS * 2);
    throttler.push(makePose({ centerX: 400 }));
    expect(emit).toHaveBeenCalledTimes(2);
  });

  it("preserves default loading-chunks visibility and deduplicates identical camera/stats updates in MapUiState", () => {
    expect(defaultOptions().loadingChunks).toBe(false);

    const ui = new MapUiState();
    const firstPose = makePose({ centerX: 500, bearingDeg: 12 });
    ui.apply({ type: "camera-changed", camera: firstPose });
    expect(ui.camera).toBe(firstPose);

    // Distinct object with identical scalar values does not replace `$state.raw` reference.
    ui.apply({ type: "camera-changed", camera: makePose({ centerX: 500, bearingDeg: 12 }) });
    expect(ui.camera).toBe(firstPose);

    const secondPose = makePose({ centerX: 520, bearingDeg: 12.5 });
    ui.apply({ type: "camera-changed", camera: secondPose });
    expect(ui.camera).toBe(secondPose);

    const firstStats = { fps: 60, pendingUploads: 0, counters: {} };
    ui.apply({ type: "stats", stats: firstStats });
    expect(ui.stats).toBe(firstStats);
    ui.apply({ type: "stats", stats: { fps: 60, pendingUploads: 0, counters: {} } });
    expect(ui.stats).toBe(firstStats);
  });

  it("replaces stats only when a counter name or value changes (sameUiStats)", () => {
    const ui = new MapUiState();
    const first = { fps: 60, pendingUploads: 0, counters: { "route.legs": 9 } };
    ui.apply({ type: "stats", stats: first });
    expect(ui.stats).toBe(first);

    ui.apply({ type: "stats", stats: { fps: 60, pendingUploads: 0, counters: { "route.legs": 9 } } });
    expect(ui.stats).toBe(first);

    const changedValue = { fps: 60, pendingUploads: 0, counters: { "route.legs": 10 } };
    ui.apply({ type: "stats", stats: changedValue });
    expect(ui.stats).toBe(changedValue);

    const renamed = { fps: 60, pendingUploads: 0, counters: { "route.hops": 10 } };
    ui.apply({ type: "stats", stats: renamed });
    expect(ui.stats).toBe(renamed);

    const extra = { fps: 60, pendingUploads: 0, counters: { "route.hops": 10, "route.legs": 1 } };
    ui.apply({ type: "stats", stats: extra });
    expect(ui.stats).toBe(extra);
  });
});
