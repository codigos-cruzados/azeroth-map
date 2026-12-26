import { afterEach, describe, expect, it, vi } from "vitest";
import type { CameraState, Engine, EngineEvent, EngineStats, GpuDeviceHandle } from "@wowmap/engine";
import {
  CAMERA_BEARING_EPSILON_DEG,
  CAMERA_EMIT_INTERVAL_MS,
  CameraEventThrottler,
  EngineBridge,
} from "./engine-bridge";
import { MapUiState } from "./state/map-state.svelte";

/** Captured engine event sink injected by the mocked `@wowmap/engine` module. */
let capturedEngineEventSink: ((event: EngineEvent) => void) | null = null;
/** Spy tracking `engine.dispose()` invocations from the mocked `@wowmap/engine` module. */
const mockEngineDispose = vi.fn();

vi.mock("@wowmap/engine", () => {
  const noopLayer = (id: string) => ({
    id,
    init: () => Promise.resolve(),
    update: () => ({ needsFrame: false, activeAnimation: false }),
    encode: () => undefined,
    dispose: () => undefined,
  });

  return {
    requestGpuDevice: vi.fn(() => Promise.resolve({} as GpuDeviceHandle)),
    createEngine: vi.fn((options: { readonly events?: (event: EngineEvent) => void }) => {
      capturedEngineEventSink = options.events ?? null;
      const stats: EngineStats = {
        frameTime: { avgMs: 0.4, p5Ms: 0.3, maxMs: 0.8, fps: 60 },
        cpuPhasesMs: {},
        gpuPassMs: null,
        uploadBytesPerFrame: 0,
        visibleTiles: 16,
        drawnTiles: 16,
        visibleInstances: 0,
        drawnInstances: 0,
        drawCalls: 2,
        framesRendered: 60,
        firstImageryFrameMs: 120,
        longestTaskMs: 0.8,
        warnings: [],
        vramBytes: {
          imagery: 64 * 1024 * 1024,
          dem: 32 * 1024 * 1024,
          "building-texture": 0,
          "foliage-page": 0,
          "instance-buffer": 1024 * 1024,
          "near-mesh": 0,
          "glyph-atlas": 0,
          "icon-atlas": 0,
          "id-buffer": 0,
          walkability: 0,
        },
        vramTotalBytes: 97 * 1024 * 1024,
        counters: {
          "route.legs": 9,
          "walkability.thrash": 0,
          "walkability.evictedWhileDesired": 0,
          "walkability.arenaWaits": 0,
        },
        uploadQueueLength: {
          imagery: 0,
          dem: 0,
          "building-texture": 0,
          "foliage-page": 0,
          "instance-buffer": 0,
          "near-mesh": 0,
          "glyph-atlas": 0,
          "icon-atlas": 0,
          "id-buffer": 0,
          walkability: 0,
        },
      };
      const engine: Partial<Engine> = {
        addLayer: vi.fn(),
        setLayerVisible: vi.fn(),
        stats: () => stats,
        dispose: mockEngineDispose,
        camera: {
          state: { centerX: 34000, centerY: 34000, zoom: 4, bearingDeg: 0, pitchDeg: 0 },
          setState: vi.fn(),
          flyTo: vi.fn(() => Promise.resolve()),
          tiltTo: vi.fn(),
          intent: vi.fn(),
        } as unknown as Engine["camera"],
      };
      return Promise.resolve(engine as Engine);
    }),
    createImageryLayer: vi.fn(() => ({
      ...noopLayer("imagery"),
      atlas: { textureId: "imagery/atlas", resolve: () => null },
      chunks: { revision: 0, snapshot: () => [] },
    })),
    createTerrainLayer: vi.fn(() => ({
      ...noopLayer("terrain"),
      chunks: { revision: 0, snapshot: () => [] },
      surface: { revision: 0, batch: () => null },
    })),
    createWaterLayer: vi.fn(() => ({
      ...noopLayer("water"),
      setAnimated: vi.fn(),
    })),
    createBuildingsLayer: vi.fn(() => ({
      ...noopLayer("buildings"),
      indexLoaded: false,
      depthSource: { encodeDebugDepth: vi.fn() },
    })),
    createWalkabilityLayer: vi.fn(() => ({
      ...noopLayer("walkability"),
      setMapFrames: vi.fn(),
      legend: [],
      classAt: vi.fn(() => null),
      debugClassAt: vi.fn(() => Promise.resolve(null)),
    })),
    createRouteLayer: vi.fn(() => ({
      ...noopLayer("route"),
      setMapFrames: vi.fn(),
      setRoute: vi.fn(() => ({ samples: 0, spacingYd: 0, skippedLegs: [] })),
      setHoveredLeg: vi.fn(),
      setSelectedLeg: vi.fn(),
      legForFeature: vi.fn(() => null),
      legBounds: vi.fn(() => null),
      styles: {},
      probeSamples: vi.fn(() => []),
    })),
    createIconsLayer: vi.fn(() => ({
      ...noopLayer("icons"),
      setPins: vi.fn(),
      setHoveredPin: vi.fn(),
      setSelectedPin: vi.fn(),
      pinIdForFeature: vi.fn(() => null),
    })),
    createLabelsLayer: vi.fn(() => ({
      ...noopLayer("labels"),
      setLabels: vi.fn(),
    })),
    createGridLayer: vi.fn(() => noopLayer("grid")),
    createLoadingChunksLayer: vi.fn(() => noopLayer("loading-chunks")),
  };
});

/** Deterministic fake timer harness for stress tests without wall-clock sleeps. */
interface DeterministicClock {
  /** Current simulated monotonic time in milliseconds. */
  timeMs: number;
  /**
   * Advances simulated time by `ms` milliseconds and executes every timer due by the target time.
   *
   * @param ms - Delta milliseconds to advance.
   */
  advance(ms: number): void;
  /**
   * Returns the number of currently armed timers.
   *
   * @returns Active timer count.
   */
  activeTimerCount(): number;
  /** Timing options accepted by {@link CameraEventThrottler}. */
  readonly options: {
    readonly now: () => number;
    readonly setTimer: (callback: () => void, delayMs: number) => ReturnType<typeof setTimeout>;
    readonly clearTimer: (handle: ReturnType<typeof setTimeout>) => void;
  };
}

/**
 * Builds a deterministic fake clock and timer queue for high-rate event storm testing.
 *
 * @returns A controllable {@link DeterministicClock}.
 */
function createDeterministicClock(): DeterministicClock {
  let nextHandle = 1;
  const timers = new Map<number, { readonly dueAt: number; readonly callback: () => void }>();

  const clock: DeterministicClock = {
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

/**
 * Constructs a {@link CameraState} with defaults suitable for storm tests.
 *
 * @param overrides - Fields overriding the default pose.
 * @returns Complete camera state.
 */
function pose(overrides: Partial<CameraState> = {}): CameraState {
  return {
    centerX: overrides.centerX ?? 34000,
    centerY: overrides.centerY ?? 34000,
    zoom: overrides.zoom ?? 5,
    bearingDeg: overrides.bearingDeg ?? 0,
    pitchDeg: overrides.pitchDeg ?? 45,
  };
}

describe("UI reactivity storm stress suite", () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    capturedEngineEventSink = null;
    mockEngineDispose.mockClear();
  });

  it("throttles 600 rapid 120 Hz camera-changed events into <= 90 MapUiState updates, suppresses micro-bearing jitter, and flushes exact final pose", () => {
    const clock = createDeterministicClock();
    const ui = new MapUiState();
    let stateMutationCount = 0;

    const throttler = new CameraEventThrottler((camera: CameraState) => {
      const prev = ui.camera;
      ui.apply({ type: "camera-changed", camera });
      if (ui.camera !== prev) {
        stateMutationCount += 1;
      }
    }, clock.options);

    const stepMs = 1000 / 120;
    const baseBearing = 24.0;
    let lastPushedPose = pose({ bearingDeg: baseBearing });

    // 600 rapid camera-changed events at 120 Hz (5 simulated seconds of continuous pan/rotate/zoom).
    for (let i = 0; i < 600; i += 1) {
      const progress = i / 599;
      lastPushedPose = pose({
        centerX: 34000 + Math.cos(progress * Math.PI * 4) * 2000 + i * 5,
        centerY: 32000 + Math.sin(progress * Math.PI * 4) * 1500,
        zoom: 4 + progress * 7,
        bearingDeg: baseBearing + progress * 360 + 0.037,
        pitchDeg: 10 + progress * 45,
      });
      throttler.push(lastPushedPose);
      if (i < 599) {
        clock.advance(stepMs);
      }
    }

    // Settle motion: trailing flush delivers the exact unquantized final pose.
    clock.advance(CAMERA_EMIT_INTERVAL_MS);

    expect(stateMutationCount).toBeGreaterThanOrEqual(50);
    expect(stateMutationCount).toBeLessThanOrEqual(90);
    expect(ui.camera).toEqual(lastPushedPose);
    expect(clock.activeTimerCount()).toBe(0);

    // Micro-bearing jitter (<= 0.1 deg) mid-motion is suppressed on intermediate updates, then flushed exactly on settle.
    const jitterClock = createDeterministicClock();
    const jitterUi = new MapUiState();
    const jitterBearings: number[] = [];
    const jitterThrottler = new CameraEventThrottler((camera: CameraState) => {
      const prev = jitterUi.camera;
      jitterUi.apply({ type: "camera-changed", camera });
      if (jitterUi.camera !== prev) {
        jitterBearings.push(camera.bearingDeg);
      }
    }, jitterClock.options);

    jitterThrottler.push(pose({ centerX: 1000, bearingDeg: baseBearing }));
    expect(jitterBearings).toEqual([baseBearing]);

    // Push 20 pan steps with sub-0.1 deg bearing jitter right at interval boundaries (no trailing timer firing between).
    let lastJitterPose = pose({ centerX: 1000, bearingDeg: baseBearing });
    for (let step = 1; step <= 20; step += 1) {
      // Advance just enough for elapsed >= interval while staying before any pending settle timer fires.
      if (step === 1) {
        jitterClock.advance(CAMERA_EMIT_INTERVAL_MS);
      } else {
        // Re-arming on each interval-aligned pan cancels the previous timer before it fires.
        jitterClock.advance(CAMERA_EMIT_INTERVAL_MS - 1);
        jitterClock.timeMs += 1;
      }
      const jitter = (step % 2 === 0 ? 1 : -1) * (0.02 + (step % 4) * 0.015);
      expect(Math.abs(jitter)).toBeLessThanOrEqual(CAMERA_BEARING_EPSILON_DEG);
      lastJitterPose = pose({
        centerX: 1000 + step * 50,
        bearingDeg: baseBearing + jitter,
      });
      jitterThrottler.push(lastJitterPose);
    }

    // All 21 intermediate emissions held bearing steady at baseBearing (micro-jitter completely suppressed).
    expect(jitterBearings).toHaveLength(21);
    for (const b of jitterBearings) {
      expect(b).toBe(baseBearing);
    }

    // Once motion stops, the trailing flush delivers the exact unquantized final bearing.
    jitterClock.advance(CAMERA_EMIT_INTERVAL_MS);
    expect(jitterUi.camera).toEqual(lastJitterPose);
    expect(jitterClock.activeTimerCount()).toBe(0);

    // Trigger another in-flight timer and verify dispose() leaks zero timers and drops future pushes.
    throttler.push(pose({ centerX: 42000, bearingDeg: 210 }));
    clock.advance(10);
    throttler.push(pose({ centerX: 42500, bearingDeg: 215 }));
    expect(clock.activeTimerCount()).toBe(1);

    const countBeforeDispose = stateMutationCount;
    throttler.dispose();
    jitterThrottler.dispose();
    expect(clock.activeTimerCount()).toBe(0);
    expect(jitterClock.activeTimerCount()).toBe(0);

    clock.advance(CAMERA_EMIT_INTERVAL_MS * 3);
    throttler.push(pose({ centerX: 45000, bearingDeg: 240 }));
    expect(stateMutationCount).toBe(countBeforeDispose);
    expect(clock.activeTimerCount()).toBe(0);
  });

  it("drives a 600-event 120 Hz storm end-to-end through EngineBridge into MapUiState and leaks zero timers after dispose()", async () => {
    vi.useFakeTimers();

    // Provide minimal browser globals required by EngineBridge in Vitest Node environment.
    vi.stubGlobal("navigator", { gpu: {} });
    vi.stubGlobal("window", {
      setInterval: globalThis.setInterval.bind(globalThis),
      clearInterval: globalThis.clearInterval.bind(globalThis),
    });
    vi.stubGlobal("document", { visibilityState: "visible" });

    const bridge = EngineBridge.prepare();
    const ui = new MapUiState();
    let cameraUpdates = 0;

    bridge.on((event) => {
      const prevCamera = ui.camera;
      ui.apply(event);
      if (event.type === "camera-changed" && ui.camera !== prevCamera) {
        cameraUpdates += 1;
      }
    });

    const fakeCanvas = {} as unknown as HTMLCanvasElement;
    await bridge.attach(fakeCanvas, { baseUrl: "", version: 1 }, false);
    expect(ui.enginePhase).toBe("ready");
    expect(capturedEngineEventSink).not.toBeNull();

    // Emit 600 camera-changed events at 120 Hz (5 simulated seconds).
    const stepMs = 1000 / 120;
    let finalPose = pose();
    for (let i = 0; i < 600; i += 1) {
      finalPose = pose({
        centerX: 30000 + i * 15,
        centerY: 28000 + i * 8,
        zoom: 4 + (i / 599) * 6,
        bearingDeg: (i * 0.6) % 360,
        pitchDeg: 50,
      });
      capturedEngineEventSink?.({ type: "camera-changed", camera: finalPose });
      if (i < 599) {
        vi.advanceTimersByTime(stepMs);
      }
    }

    // Flush the trailing settle timer.
    vi.advanceTimersByTime(CAMERA_EMIT_INTERVAL_MS);

    expect(cameraUpdates).toBeGreaterThanOrEqual(50);
    expect(cameraUpdates).toBeLessThanOrEqual(90);
    expect(ui.camera).toEqual(finalPose);

    // Emit one more mid-interval change so a trailing camera timer is armed alongside the stats interval.
    vi.advanceTimersByTime(10);
    capturedEngineEventSink?.({
      type: "camera-changed",
      camera: pose({ centerX: 50000, bearingDeg: 180 }),
    });
    expect(vi.getTimerCount()).toBeGreaterThanOrEqual(2);

    const updatesAtDispose = cameraUpdates;
    bridge.dispose();

    // Both the stats interval and any pending camera throttler timer must be cleared with zero leaks.
    expect(vi.getTimerCount()).toBe(0);
    expect(mockEngineDispose).toHaveBeenCalledTimes(1);

    vi.advanceTimersByTime(5000);
    expect(cameraUpdates).toBe(updatesAtDispose);
  });

  it("handles a 2D and 2.5D camera storm with both walkability and route overlays enabled, zero thrash counters, and exact idle convergence", async () => {
    vi.useFakeTimers();

    vi.stubGlobal("navigator", { gpu: {} });
    vi.stubGlobal("window", {
      setInterval: globalThis.setInterval.bind(globalThis),
      clearInterval: globalThis.clearInterval.bind(globalThis),
    });
    vi.stubGlobal("document", { visibilityState: "visible" });

    const bridge = EngineBridge.prepare();
    const ui = new MapUiState();
    let cameraUpdates = 0;

    bridge.on((event) => {
      const prevCamera = ui.camera;
      ui.apply(event);
      if (event.type === "camera-changed" && ui.camera !== prevCamera) {
        cameraUpdates += 1;
      }
    });

    const fakeCanvas = {} as unknown as HTMLCanvasElement;
    await bridge.attach(fakeCanvas, { baseUrl: "", version: 1 }, false, { walkability: true, route: true });
    bridge.setLayerVisible("walkability", true);
    bridge.setRoute({
      legs: [{ mode: "walk", geometry: "path", pieces: [], highlightRanges: [] }],
      stops: [
        { mapId: 0, requested: { x: -4828, y: -4850, z: null }, snapped: { x: -4828, y: -4850, z: 2 }, stub: false },
        { mapId: 0, requested: { x: -4810, y: -4815, z: null }, snapped: { x: -4810, y: -4815, z: 4 }, stub: false },
      ],
    });

    // Sweep 2D (pitch 0) then 2.5D (pitch 0 -> 55 deg) at 120 Hz while both overlays are enabled.
    const stepMs = 1000 / 120;
    let finalPose = pose({ pitchDeg: 0 });
    for (let i = 0; i < 360; i += 1) {
      const pitchDeg = i < 120 ? 0 : Math.min(55, ((i - 120) / 239) * 55);
      finalPose = pose({
        centerX: 52000 + i * 10,
        centerY: 39000 + i * 6,
        zoom: 5 + (i / 359) * 3,
        bearingDeg: (i * 0.8) % 360,
        pitchDeg,
      });
      capturedEngineEventSink?.({ type: "camera-changed", camera: finalPose });
      if (i < 359) {
        vi.advanceTimersByTime(stepMs);
      }
    }

    vi.advanceTimersByTime(CAMERA_EMIT_INTERVAL_MS);
    expect(ui.camera).toEqual(finalPose);
    expect(cameraUpdates).toBeGreaterThanOrEqual(25);
    expect(cameraUpdates).toBeLessThanOrEqual(60);

    // Counters report 0 walkability thrash and 0 undesired evictions; stationary window emits 0 extra camera updates.
    const counters = bridge.counters();
    expect(counters["walkability.thrash"]).toBe(0);
    expect(counters["walkability.evictedWhileDesired"]).toBe(0);

    const updatesAtSettle = cameraUpdates;
    vi.advanceTimersByTime(5000);
    expect(cameraUpdates).toBe(updatesAtSettle);

    bridge.dispose();
    expect(vi.getTimerCount()).toBe(0);
  });
});
