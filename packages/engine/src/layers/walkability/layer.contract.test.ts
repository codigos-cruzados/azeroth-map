import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { CpuBudget } from "../../budget/cpu-budget.js";
import { resolveFrameBudgets } from "../../budget/frame-budgets.js";
import { UploadByteBudget } from "../../budget/upload-budget.js";
import { createCamera } from "../../camera/index.js";
import { tiltFactorFromPitch } from "../../camera/projection.js";
import { AnimationRegistry } from "../../clock/animation-registry.js";
import { EngineClock } from "../../clock/engine-clock.js";
import type { FrameBudgetView } from "../../core/budgets.js";
import { IDLE_LAYER_ACTIVITY, type FrameInfo, type LayerContext, type LayerPassContext } from "../../core/layer.js";
import type { Logger } from "../../core/logger.js";
import type { BufferDescriptor, BufferPool, TextureDescriptor, TexturePool } from "../../core/resources.js";
import {
  PRIORITY_BAND_CRITICAL,
  PRIORITY_BAND_DEM,
  PRIORITY_BAND_WALKABILITY,
  type ScheduleRequest,
  type Scheduler,
} from "../../core/scheduler.js";
import type { TerrainSurfaceSource } from "../../core/terrain-surface.js";
import { createRegistry } from "../../resources/registry.js";
import { createUploadQueue } from "../../resources/upload-queue.js";
import { DEFAULT_VRAM_BUDGET_MB } from "../../resources/vram-lru.js";
import { MapFrameTable, TILE_YD } from "../../tiles/client-frame.js";
import { createTilePlanner } from "../../tiles/index.js";
import { drapeDepthState } from "../../tiles/overlay-variants.js";
import { TERRAIN_EXAGGERATION } from "../../tiles/terrain-grid.js";
import type { WwlkCellPayload } from "../../tiles/walk-cell.js";
import type { WalkIndex } from "../../tiles/walk-index.js";
import { WALK_DEBUG_CLASS_TEXTURE_ID, WALK_DEBUG_DEPTH_TEXTURE_ID, WALK_DEBUG_STAGING_BUFFER_ID } from "./adapter.js";
import { createWalkabilityLayer } from "./layer.js";
import { WALK_CLASS_SLOT_BYTES, WALK_LOOKUP_SIZE, surfaceClassAt } from "./planner.js";
import walkabilityWgsl from "./walkability.wgsl?raw";

/** Minimal WebGPU flag constants installed on `globalThis` for Node contract tests. */
const WEBGPU_CONSTANTS = {
  GPUBufferUsage: {
    MAP_READ: 0x0001,
    MAP_WRITE: 0x0002,
    COPY_SRC: 0x0004,
    COPY_DST: 0x0008,
    INDEX: 0x0010,
    VERTEX: 0x0020,
    UNIFORM: 0x0040,
    STORAGE: 0x0080,
    INDIRECT: 0x0100,
    QUERY_RESOLVE: 0x0200,
  },
  GPUTextureUsage: {
    COPY_SRC: 0x01,
    COPY_DST: 0x02,
    TEXTURE_BINDING: 0x04,
    STORAGE_BINDING: 0x08,
    RENDER_ATTACHMENT: 0x10,
  },
  GPUShaderStage: { VERTEX: 0x1, FRAGMENT: 0x2, COMPUTE: 0x4 },
  GPUMapMode: { READ: 0x0001, WRITE: 0x0002 },
} as const;

const savedGlobals = new Map<string, unknown>();

beforeAll(() => {
  for (const [key, value] of Object.entries(WEBGPU_CONSTANTS)) {
    savedGlobals.set(key, (globalThis as Record<string, unknown>)[key]);
    (globalThis as Record<string, unknown>)[key] = value;
  }
});

afterAll(() => {
  for (const [key, value] of savedGlobals) {
    if (value === undefined) {
      Reflect.deleteProperty(globalThis, key);
    } else {
      (globalThis as Record<string, unknown>)[key] = value;
    }
  }
});

interface LoggedEvent {
  readonly level: "debug" | "info" | "warn" | "error";
  readonly event: string;
  readonly fields?: Record<string, unknown> | undefined;
}

/**
 * Creates a fake WebGPU harness with real `createRegistry(DEFAULT_VRAM_BUDGET_MB)` and `createUploadQueue`.
 *
 * @param syntheticDebugClassByte - Byte returned by `debugStagingBuffer.getMappedRange()` during `debugClassAt`.
 * @returns Harness context, spies, logs, and helpers.
 */
function createContractHarness(syntheticDebugClassByte = 3): {
  readonly ctx: LayerContext;
  readonly requests: ScheduleRequest[];
  readonly logs: LoggedEvent[];
  readonly counters: Map<string, number>;
  readonly pipelines: GPURenderPipelineDescriptor[];
  readonly writeBuffer: ReturnType<typeof vi.fn>;
  readonly writeTexture: ReturnType<typeof vi.fn>;
  readonly submit: ReturnType<typeof vi.fn>;
  readonly copyTextureToBuffer: ReturnType<typeof vi.fn>;
  readonly debugPassEvents: string[];
  readonly debugPipelinesUsed: string[];
  readonly terrain: TerrainSurfaceSource;
  readonly drainUploads: () => void;
} {
  const requests: ScheduleRequest[] = [];
  const logs: LoggedEvent[] = [];
  const counters = new Map<string, number>();
  const pipelines: GPURenderPipelineDescriptor[] = [];

  const logger: Logger = {
    debug: (event, fields) => {
      logs.push({ level: "debug", event, fields });
    },
    info: (event, fields) => {
      logs.push({ level: "info", event, fields });
    },
    warn: (event, fields) => {
      logs.push({ level: "warn", event, fields });
    },
    error: (event, _cause, fields) => {
      logs.push({ level: "error", event, fields });
    },
    child: () => logger,
    span: <T>(_name: string, _fields: Record<string, unknown>, fn: () => T): T => fn(),
    traceparent: () => undefined,
  };

  const writeBuffer = vi.fn();
  const writeTexture = vi.fn();
  const submit = vi.fn();
  const debugPassEvents: string[] = [];
  const debugPipelinesUsed: string[] = [];
  const copyTextureToBuffer = vi.fn(() => {
    debugPassEvents.push("copyTextureToBuffer");
  });
  const mappedBytes = new Uint8Array(256);
  mappedBytes[0] = syntheticDebugClassByte;

  const device = {
    createTexture: vi.fn((desc: GPUTextureDescriptor) => ({
      label: desc.label,
      destroy: vi.fn(),
      createView: vi.fn(() => ({ label: desc.label })),
    })) as unknown as GPUDevice["createTexture"],
    createBuffer: vi.fn((desc: GPUBufferDescriptor) => ({
      label: desc.label,
      destroy: vi.fn(),
      mapAsync: vi.fn(() => Promise.resolve()),
      getMappedRange: vi.fn((offset?: number, size?: number) => {
        const start = offset ?? 0;
        if (start % 8 !== 0) {
          throw new Error(`getMappedRange offset ${String(start)} must be a multiple of 8`);
        }
        if (size !== undefined && size % 4 !== 0) {
          throw new Error(`getMappedRange size ${String(size)} must be a multiple of 4`);
        }
        return size === undefined ? mappedBytes.buffer.slice(start) : mappedBytes.buffer.slice(start, start + size);
      }),
      unmap: vi.fn(),
    })) as unknown as GPUDevice["createBuffer"],
    createSampler: vi.fn(() => ({})) as unknown as GPUDevice["createSampler"],
    createBindGroupLayout: vi.fn(() => ({})) as unknown as GPUDevice["createBindGroupLayout"],
    createPipelineLayout: vi.fn(() => ({})) as unknown as GPUDevice["createPipelineLayout"],
    createShaderModule: vi.fn(() => ({})) as unknown as GPUDevice["createShaderModule"],
    createRenderPipeline: vi.fn((desc: GPURenderPipelineDescriptor) => {
      pipelines.push(desc);
      return { label: desc.label } as unknown as GPURenderPipeline;
    }) as unknown as GPUDevice["createRenderPipeline"],
    createBindGroup: vi.fn(() => ({})) as unknown as GPUDevice["createBindGroup"],
    createCommandEncoder: vi.fn(() => ({
      beginRenderPass: vi.fn((desc: GPURenderPassDescriptor) => {
        debugPassEvents.push(`beginRenderPass:${desc.label ?? ""}`);
        return {
          setPipeline: vi.fn((pipeline: { readonly label?: string }) => {
            if (pipeline.label !== undefined) {
              debugPipelinesUsed.push(pipeline.label);
            }
          }),
          setBindGroup: vi.fn(),
          setVertexBuffer: vi.fn(),
          setIndexBuffer: vi.fn(),
          drawIndexed: vi.fn(() => {
            debugPassEvents.push("drawIndexed");
          }),
          draw: vi.fn(),
          end: vi.fn(() => {
            debugPassEvents.push("endRenderPass");
          }),
        } as unknown as GPURenderPassEncoder;
      }),
      copyTextureToBuffer,
      finish: vi.fn(() => ({}) as unknown as GPUCommandBuffer),
    })) as unknown as GPUDevice["createCommandEncoder"],
    pushErrorScope: vi.fn(),
    popErrorScope: vi.fn(() => Promise.resolve(null)),
    queue: { writeBuffer, writeTexture, submit },
  } as unknown as GPUDevice;

  const textureMap = new Map<string, GPUTexture>();
  const textures: TexturePool = {
    allocate(desc: TextureDescriptor): GPUTexture {
      const existing = textureMap.get(desc.id);
      if (existing !== undefined) {
        return existing;
      }
      const tex = device.createTexture({
        label: desc.id,
        size: { width: desc.width, height: desc.height, depthOrArrayLayers: desc.layers },
        mipLevelCount: desc.mipLevelCount,
        format: desc.format,
        usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
      });
      textureMap.set(desc.id, tex);
      return tex;
    },
    writeSubresource: () => undefined,
    isReady: (id: string) => textureMap.has(id),
    get: (id: string) => textureMap.get(id),
    release(id: string): void {
      textureMap.get(id)?.destroy();
      textureMap.delete(id);
    },
    discardAll: () => {
      textureMap.clear();
    },
  };

  const bufferMap = new Map<string, GPUBuffer>();
  const buffers: BufferPool = {
    allocate(desc: BufferDescriptor): GPUBuffer {
      const existing = bufferMap.get(desc.id);
      if (existing !== undefined) {
        return existing;
      }
      const buf = device.createBuffer({ label: desc.id, size: desc.size, usage: desc.usage });
      bufferMap.set(desc.id, buf);
      return buf;
    },
    write: () => undefined,
    get: (id: string) => bufferMap.get(id),
    release(id: string): void {
      bufferMap.get(id)?.destroy();
      bufferMap.delete(id);
    },
    discardAll: () => {
      bufferMap.clear();
    },
  };

  const registry = createRegistry({
    logger,
    onEvict: () => undefined,
    budgetsMb: DEFAULT_VRAM_BUDGET_MB,
  });
  const uploads = createUploadQueue((_job, error) => {
    throw error;
  });
  const scheduler: Scheduler = {
    request: (req: ScheduleRequest) => {
      requests.push(req);
    },
    drainCompletions: () => 0,
    hasCompletions: false,
    queued: 0,
    inFlight: 0,
    dispose: () => undefined,
  };

  const ctx: LayerContext = {
    gpu: device,
    capabilities: {
      adapter: { vendor: "test", architecture: "test", device: "test", description: "test" },
      enabledFeatures: [],
      compressedFamily: "none",
      textureFormat: "rgba8unorm",
      timestampQuery: false,
      indirectFirstInstance: false,
      warnings: [],
      limits: {
        maxTextureDimension2D: 8192,
        maxTextureArrayLayers: 256,
        maxBufferSize: 256 * 1024 * 1024,
        maxStorageBufferBindingSize: 128 * 1024 * 1024,
      },
    },
    canvasFormat: "bgra8unorm",
    depthFormat: "depth32float",
    clock: new EngineClock(),
    animations: new AnimationRegistry(),
    scheduler,
    registry,
    textures,
    buffers,
    uploads,
    tiles: createTilePlanner(),
    budgets: resolveFrameBudgets(),
    logger,
    stats: {
      markMilestone: () => undefined,
      addWarning: () => undefined,
      setCounter: (name: string, value: number) => {
        counters.set(name, value);
      },
    },
    assetUrl: (path: string, version: number) => `/${path}?v=${String(version)}`,
    requestFrame: () => undefined,
  };

  const terrain: TerrainSurfaceSource = {
    frameBuffer: { destroy: vi.fn() } as unknown as GPUBuffer,
    recordOffsetBytes: 256,
    batches: [{ firstRecord: 0, count: 1, quads: 32 }],
    dem: { view: {} as unknown as GPUTextureView, sampler: {} as unknown as GPUSampler },
    originX: 10.5 * TILE_YD,
    originY: 10.5 * TILE_YD,
    generation: 1,
  };

  const drainUploads = (): void => {
    const uploadBudget = new UploadByteBudget({ uploadBytesPerFrame: 8 * 1024 * 1024 });
    const cpuBudget = new CpuBudget({ budgets: { cpuMsPerFrame: 100 }, now: () => 0 });
    uploads.drain({ upload: uploadBudget, cpu: cpuBudget });
  };

  return {
    ctx,
    requests,
    logs,
    counters,
    pipelines,
    writeBuffer,
    writeTexture,
    submit,
    copyTextureToBuffer,
    debugPassEvents,
    debugPipelinesUsed,
    terrain,
    drainUploads,
  };
}

const BUDGET_VIEW: FrameBudgetView = {
  uploadBytesRemaining: 2 * 1024 * 1024,
  cpuMsRemaining: 16,
  pendingUploads: 0,
};

const SHA_A = "a".repeat(64);

describe("layers/walkability/layer.contract", () => {
  it("keeps drape vertex output @invariant in walkability.wgsl", () => {
    expect(walkabilityWgsl).toMatch(/@builtin\(position\)\s+@invariant\s+position:\s*vec4<f32>/);
  });

  it("builds both DRAPE_DEPTH_MODE variants with the depth state of drapeDepthState", async () => {
    for (const mode of ["equal", "lift"] as const) {
      const harness = createContractHarness();
      const layer = createWalkabilityLayer({
        terrain: harness.terrain,
        tilesBaseUrl: "/tiles",
        drapeDepthMode: mode,
      });
      await layer.init(harness.ctx);
      const drapePipeline = harness.pipelines.find((p) => p.label === `walkability-drape-${mode}`);
      expect(drapePipeline).toBeDefined();
      const expected = drapeDepthState(mode);
      expect(drapePipeline?.depthStencil?.depthCompare).toBe(expected.depthCompare);
      expect(drapePipeline?.depthStencil?.depthWriteEnabled).toBe(expected.depthWriteEnabled);
      layer.dispose();
    }
  });

  it("assigns index requests to PRIORITY_BAND_CRITICAL and cell requests to PRIORITY_BAND_WALKABILITY (> DEM band)", async () => {
    const harness = createContractHarness();
    const layer = createWalkabilityLayer({
      terrain: harness.terrain,
      tilesBaseUrl: "/tiles",
    });
    layer.setMapFrames(
      new MapFrameTable([
        {
          mapId: 0,
          worldX: 10,
          worldY: 10,
          footprint: { minX: 0, maxX: 2, minY: 0, maxY: 2 },
          displayBaselineZ: 0,
        },
      ]),
    );
    await layer.init(harness.ctx);

    const camera = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: { centerX: 11 * TILE_YD, centerY: 11 * TILE_YD, zoom: 7 },
      wake: () => undefined,
      now: () => 0,
      durationSec: (ms: number) => ms / 1000,
    });
    const frame: FrameInfo = {
      index: 0,
      timeSeconds: 0,
      deltaSeconds: 0.016,
      viewportWidth: 1280,
      viewportHeight: 720,
      camera,
      reducedMotion: false,
    };

    layer.update(frame, BUDGET_VIEW);
    expect(harness.requests).toHaveLength(1);
    const indexReq = harness.requests.shift();
    expect(indexReq).toBeDefined();
    if (indexReq === undefined) {
      return;
    }
    expect(indexReq.job.kind).toBe("walk-index");
    expect(indexReq.priority).toBeGreaterThanOrEqual(PRIORITY_BAND_CRITICAL);
    expect(indexReq.priority).toBeLessThan(1_000_000);

    const index: WalkIndex = {
      mapId: 0,
      navGeneration: "0123456789abcdef",
      settingsHash: "fedcba9876543210",
      cells: [
        {
          wx: 11,
          wy: 11,
          ax: 1,
          ay: 1,
          status: "baked",
          file: `11_11-${SHA_A.slice(0, 16)}.wwlk`,
          bytes: 512,
          sha256: SHA_A,
        },
      ],
    };
    indexReq.onResult({ ok: true, payload: index, durationMs: 1 });

    layer.update(frame, BUDGET_VIEW);
    expect(harness.requests).toHaveLength(1);
    const cellReq = harness.requests.shift();
    expect(cellReq).toBeDefined();
    if (cellReq === undefined) {
      return;
    }
    expect(cellReq.job.kind).toBe("wwlk");
    expect(cellReq.priority).toBeGreaterThanOrEqual(PRIORITY_BAND_WALKABILITY);
    expect(cellReq.priority).toBeGreaterThan(PRIORITY_BAND_DEM + 999_999);
    layer.dispose();
  });

  it("returns IDLE_LAYER_ACTIVITY with no wantsCompute and zero dirty writes across 10 idle frames after settle", async () => {
    const harness = createContractHarness();
    const layer = createWalkabilityLayer({
      terrain: harness.terrain,
      tilesBaseUrl: "/tiles",
    });
    layer.setMapFrames(
      new MapFrameTable([
        {
          mapId: 0,
          worldX: 10,
          worldY: 10,
          footprint: { minX: 0, maxX: 1, minY: 0, maxY: 1 },
          displayBaselineZ: 0,
        },
      ]),
    );
    await layer.init(harness.ctx);

    const camera = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: { centerX: 10.5 * TILE_YD, centerY: 10.5 * TILE_YD, zoom: 7 },
      wake: () => undefined,
      now: () => 0,
      durationSec: (ms: number) => ms / 1000,
    });
    const makeFrame = (index: number): FrameInfo => ({
      index,
      timeSeconds: index * 0.016,
      deltaSeconds: 0.016,
      viewportWidth: 1280,
      viewportHeight: 720,
      camera,
      reducedMotion: false,
    });

    // Load index + single empty cell and settle.
    layer.update(makeFrame(0), BUDGET_VIEW);
    harness.requests.shift()?.onResult({
      ok: true,
      payload: {
        mapId: 0,
        navGeneration: "0123456789abcdef",
        settingsHash: "fedcba9876543210",
        cells: [
          {
            wx: 10,
            wy: 10,
            ax: 0,
            ay: 0,
            status: "baked",
            file: `10_10-${SHA_A.slice(0, 16)}.wwlk`,
            bytes: 256,
            sha256: SHA_A,
          },
        ],
      } satisfies WalkIndex,
      durationMs: 1,
    });
    layer.update(makeFrame(1), BUDGET_VIEW);
    const raster = new Uint8Array(WALK_CLASS_SLOT_BYTES);
    raster.fill(3);
    harness.requests.shift()?.onResult({
      ok: true,
      payload: {
        mapId: 0,
        wx: 10,
        wy: 10,
        raster,
        surface: {
          positions: new Float32Array(0),
          indices: new Uint32Array(0),
          classes: new Uint8Array(0),
          sourceKinds: new Uint8Array(0),
        },
        links: new Float32Array(0),
        linkIds: new Uint32Array(0),
        linkBidirectional: new Uint8Array(0),
        bMin: 0,
        bMax: 0,
        withoutPlacement: 2,
      } satisfies WwlkCellPayload,
      durationMs: 2,
    });
    harness.drainUploads();

    // Flush the single dirty lookup row (height 1, not full 128) on frame 2.
    harness.writeTexture.mockClear();
    layer.update(makeFrame(2), BUDGET_VIEW);
    expect(harness.writeTexture).toHaveBeenCalledTimes(1);
    const writeCall = harness.writeTexture.mock.calls[0];
    expect(writeCall).toBeDefined();
    const writeExtent = writeCall?.[3] as GPUExtent3DDict;
    expect(writeExtent.height).toBe(1);
    expect(writeExtent.width).toBe(WALK_LOOKUP_SIZE);
    expect(harness.counters.get("walkability.surfaceWithoutPlacement")).toBe(2);

    // 10 idle frames: must return IDLE_LAYER_ACTIVITY, no wantsCompute, and zero GPU writes or submits.
    harness.writeBuffer.mockClear();
    harness.writeTexture.mockClear();
    harness.submit.mockClear();
    for (let i = 3; i < 13; i += 1) {
      const activity = layer.update(makeFrame(i), BUDGET_VIEW);
      expect(activity).toEqual(IDLE_LAYER_ACTIVITY);
      expect(activity.wantsCompute).toBeUndefined();
    }
    expect(harness.writeBuffer).not.toHaveBeenCalled();
    expect(harness.writeTexture).not.toHaveBeenCalled();
    expect(harness.submit).not.toHaveBeenCalled();
    layer.dispose();
  });

  it("allocates no debug target and keeps idle submits at 0 when debugClassTarget is false", async () => {
    const harness = createContractHarness();
    const layer = createWalkabilityLayer({
      terrain: harness.terrain,
      tilesBaseUrl: "/tiles",
    });
    await layer.init(harness.ctx);

    const camera = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: { centerX: 10.5 * TILE_YD, centerY: 10.5 * TILE_YD, zoom: 7 },
      wake: () => undefined,
      now: () => 0,
      durationSec: (ms: number) => ms / 1000,
    });
    layer.update(
      {
        index: 0,
        timeSeconds: 0,
        deltaSeconds: 0.016,
        viewportWidth: 1280,
        viewportHeight: 720,
        camera,
        reducedMotion: false,
      },
      BUDGET_VIEW,
    );

    expect(harness.ctx.registry.get(WALK_DEBUG_CLASS_TEXTURE_ID)).toBeUndefined();
    expect(harness.ctx.registry.get(WALK_DEBUG_DEPTH_TEXTURE_ID)).toBeUndefined();
    expect(harness.ctx.registry.get(WALK_DEBUG_STAGING_BUFFER_ID)).toBeUndefined();
    expect(await layer.debugClassAt(10, 10)).toBeNull();
    expect(harness.submit).not.toHaveBeenCalled();
    layer.dispose();
  });

  it("registers the debug class target and resolves debugClassAt when debugClassTarget is true", async () => {
    const harness = createContractHarness(7);
    const layer = createWalkabilityLayer({
      terrain: harness.terrain,
      tilesBaseUrl: "/tiles",
      debugClassTarget: true,
    });
    await layer.init(harness.ctx);

    const camera = createCamera({
      viewport: { widthPx: 640, heightPx: 480 },
      initial: { centerX: 10.5 * TILE_YD, centerY: 10.5 * TILE_YD, zoom: 7 },
      wake: () => undefined,
      now: () => 0,
      durationSec: (ms: number) => ms / 1000,
    });
    layer.update(
      {
        index: 0,
        timeSeconds: 0,
        deltaSeconds: 0.016,
        viewportWidth: 640,
        viewportHeight: 480,
        camera,
        reducedMotion: false,
      },
      BUDGET_VIEW,
    );

    expect(harness.ctx.registry.get(WALK_DEBUG_CLASS_TEXTURE_ID)).toBeDefined();
    expect(harness.ctx.registry.get(WALK_DEBUG_DEPTH_TEXTURE_ID)).toBeDefined();
    expect(harness.ctx.registry.get(WALK_DEBUG_STAGING_BUFFER_ID)).toBeDefined();
    expect(harness.submit).not.toHaveBeenCalled();

    const code = await layer.debugClassAt(100, 120);
    expect(code).toBe(7);
    expect(harness.debugPipelinesUsed).toContain("walkability-drape-debug-equal");
    expect(harness.debugPassEvents).toEqual([
      "beginRenderPass:walkability-debug-class",
      "drawIndexed",
      "endRenderPass",
      "copyTextureToBuffer",
    ]);
    expect(harness.copyTextureToBuffer).toHaveBeenCalledTimes(1);
    expect(harness.submit).toHaveBeenCalledTimes(1);

    // Out-of-bounds and non-finite coordinates return null without submitting.
    expect(await layer.debugClassAt(-1, 10)).toBeNull();
    expect(await layer.debugClassAt(640, 10)).toBeNull();
    expect(await layer.debugClassAt(Number.NaN, 10)).toBeNull();
    layer.dispose();
  });

  it("returns resident class, noData for failed cell, null for non-resident, and draws nothing on 204 map", async () => {
    const harness = createContractHarness();
    const layer = createWalkabilityLayer({
      terrain: harness.terrain,
      tilesBaseUrl: "/tiles",
    });
    layer.setMapFrames(
      new MapFrameTable([
        {
          mapId: 0,
          worldX: 10,
          worldY: 10,
          footprint: { minX: 0, maxX: 2, minY: 0, maxY: 2 },
          displayBaselineZ: 0,
        },
        {
          mapId: 1,
          worldX: 20,
          worldY: 10,
          footprint: { minX: 0, maxX: 1, minY: 0, maxY: 1 },
          displayBaselineZ: 0,
        },
      ]),
    );
    await layer.init(harness.ctx);

    const camera = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: { centerX: 10.5 * TILE_YD, centerY: 10.5 * TILE_YD, zoom: 7 },
      wake: () => undefined,
      now: () => 0,
      durationSec: (ms: number) => ms / 1000,
    });
    const frame0: FrameInfo = {
      index: 0,
      timeSeconds: 0,
      deltaSeconds: 0.016,
      viewportWidth: 1280,
      viewportHeight: 720,
      camera,
      reducedMotion: false,
    };

    layer.update(frame0, BUDGET_VIEW);
    harness.requests.shift()?.onResult({
      ok: true,
      payload: {
        mapId: 0,
        navGeneration: "0123456789abcdef",
        settingsHash: "fedcba9876543210",
        cells: [
          {
            wx: 10,
            wy: 10,
            ax: 0,
            ay: 0,
            status: "baked",
            file: `10_10-${SHA_A.slice(0, 16)}.wwlk`,
            bytes: 256,
            sha256: SHA_A,
          },
          {
            wx: 11,
            wy: 10,
            ax: 1,
            ay: 0,
            status: "failed",
            file: null,
            bytes: null,
            sha256: null,
          },
        ],
      } satisfies WalkIndex,
      durationMs: 1,
    });

    layer.update(frame0, BUDGET_VIEW);
    const raster = new Uint8Array(WALK_CLASS_SLOT_BYTES);
    // Texel (10, 20) -> class 2 ("swim"), rest -> class 3 ("walkable").
    raster.fill(3);
    raster[20 * 512 + 10] = 2;
    harness.requests.shift()?.onResult({
      ok: true,
      payload: {
        mapId: 0,
        wx: 10,
        wy: 10,
        raster,
        surface: {
          positions: new Float32Array(0),
          indices: new Uint32Array(0),
          classes: new Uint8Array(0),
          sourceKinds: new Uint8Array(0),
        },
        links: new Float32Array(0),
        linkIds: new Uint32Array(0),
        linkBidirectional: new Uint8Array(0),
        bMin: 0,
        bMax: 0,
        withoutPlacement: 0,
      } satisfies WwlkCellPayload,
      durationMs: 1,
    });
    harness.drainUploads();
    layer.update(frame0, BUDGET_VIEW);

    // Known texel (10, 20) inside cell (10, 10) -> "swim".
    const px = 10 * TILE_YD + ((10 + 0.5) / 512) * TILE_YD;
    const py = 10 * TILE_YD + ((20 + 0.5) / 512) * TILE_YD;
    expect(layer.classAt(px, py)).toBe("swim");
    // Failed cell (11, 10) -> "noData".
    expect(layer.classAt(11.5 * TILE_YD, 10.5 * TILE_YD)).toBe("noData");
    // Non-resident cell (12, 12) -> null.
    expect(layer.classAt(12.5 * TILE_YD, 12.5 * TILE_YD)).toBeNull();
    // Invalid coordinates -> null.
    expect(layer.classAt(Number.NaN, 10)).toBeNull();

    // Pan to map 1 which responds 204 (null payload): draws nothing and requests no cells.
    camera.setState({ centerX: 20.5 * TILE_YD, centerY: 10.5 * TILE_YD, zoom: 7 });
    layer.update(frame0, BUDGET_VIEW);
    expect(harness.requests).toHaveLength(1);
    const map1Req = harness.requests.shift();
    expect(map1Req?.job.kind).toBe("walk-index");
    map1Req?.onResult({ ok: true, payload: null, durationMs: 1 });

    layer.update(frame0, BUDGET_VIEW);
    expect(harness.requests).toHaveLength(0);
    expect(layer.classAt(20.5 * TILE_YD, 10.5 * TILE_YD)).toBeNull();
    layer.dispose();
  });

  it("re-reads index once on hash_mismatch, then logs walkability.cell.unreadable once and draws noData", async () => {
    const harness = createContractHarness();
    const layer = createWalkabilityLayer({
      terrain: harness.terrain,
      tilesBaseUrl: "/tiles",
    });
    layer.setMapFrames(
      new MapFrameTable([
        {
          mapId: 0,
          worldX: 10,
          worldY: 10,
          footprint: { minX: 0, maxX: 1, minY: 0, maxY: 1 },
          displayBaselineZ: 0,
        },
      ]),
    );
    await layer.init(harness.ctx);

    const camera = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: { centerX: 10.5 * TILE_YD, centerY: 10.5 * TILE_YD, zoom: 7 },
      wake: () => undefined,
      now: () => 0,
      durationSec: (ms: number) => ms / 1000,
    });
    const frame: FrameInfo = {
      index: 0,
      timeSeconds: 0,
      deltaSeconds: 0.016,
      viewportWidth: 1280,
      viewportHeight: 720,
      camera,
      reducedMotion: false,
    };

    const index: WalkIndex = {
      mapId: 0,
      navGeneration: "0123456789abcdef",
      settingsHash: "fedcba9876543210",
      cells: [
        {
          wx: 10,
          wy: 10,
          ax: 0,
          ay: 0,
          status: "baked",
          file: `10_10-${SHA_A.slice(0, 16)}.wwlk`,
          bytes: 256,
          sha256: SHA_A,
        },
      ],
    };

    // Initial index fetch -> cell fetch -> hash_mismatch #1 triggers index re-read.
    layer.update(frame, BUDGET_VIEW);
    harness.requests.shift()?.onResult({ ok: true, payload: index, durationMs: 1 });
    layer.update(frame, BUDGET_VIEW);
    const firstCellReq = harness.requests.shift();
    expect(firstCellReq?.job.kind).toBe("wwlk");
    firstCellReq?.onResult({ ok: true, payload: { error: "hash_mismatch" }, durationMs: 1 });

    // Must have re-requested the index once.
    expect(harness.requests).toHaveLength(1);
    const rereadReq = harness.requests.shift();
    expect(rereadReq?.job.kind).toBe("walk-index");
    rereadReq?.onResult({ ok: true, payload: index, durationMs: 1 });

    // Second cell fetch -> hash_mismatch #2 gives up, logs walkability.cell.unreadable once, marks noData.
    layer.update(frame, BUDGET_VIEW);
    expect(harness.requests).toHaveLength(1);
    const secondCellReq = harness.requests.shift();
    expect(secondCellReq?.job.kind).toBe("wwlk");
    secondCellReq?.onResult({ ok: true, payload: { error: "hash_mismatch" }, durationMs: 1 });

    // No further index or cell requests on subsequent updates.
    layer.update(frame, BUDGET_VIEW);
    expect(harness.requests).toHaveLength(0);
    const unreadableLogs = harness.logs.filter((l) => l.event === "walkability.cell.unreadable");
    expect(unreadableLogs).toHaveLength(1);
    expect(layer.classAt(10.5 * TILE_YD, 10.5 * TILE_YD)).toBe("noData");
    layer.dispose();
  });

  it("skips encoding on non-transparent phases and records nothing when hidden (not updated/encoded)", async () => {
    const harness = createContractHarness();
    const layer = createWalkabilityLayer({
      terrain: harness.terrain,
      tilesBaseUrl: "/tiles",
    });
    await layer.init(harness.ctx);

    const drawIndexed = vi.fn();
    const renderPass = {
      setPipeline: vi.fn(),
      setBindGroup: vi.fn(),
      setVertexBuffer: vi.fn(),
      setIndexBuffer: vi.fn(),
      drawIndexed,
      draw: vi.fn(),
    } as unknown as GPURenderPassEncoder;

    const camera = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: { centerX: 10.5 * TILE_YD, centerY: 10.5 * TILE_YD, zoom: 7 },
      wake: () => undefined,
      now: () => 0,
      durationSec: (ms: number) => ms / 1000,
    });
    const frame: FrameInfo = {
      index: 0,
      timeSeconds: 0,
      deltaSeconds: 0.016,
      viewportWidth: 1280,
      viewportHeight: 720,
      camera,
      reducedMotion: false,
    };

    const opaquePass: LayerPassContext = {
      phase: "opaque",
      encoder: {} as unknown as GPUCommandEncoder,
      renderPass,
      computePass: null,
      colorFormat: "bgra8unorm",
      depthFormat: "depth32float",
    };
    layer.encode(opaquePass, frame);
    expect(drawIndexed).not.toHaveBeenCalled();

    const transparentPass: LayerPassContext = { ...opaquePass, phase: "transparent" };
    layer.encode(transparentPass, frame);
    expect(drawIndexed).toHaveBeenCalledTimes(1);
    layer.dispose();
  });

  it("frees the previous surface arena range when replacing a resident cell on sha256 change", async () => {
    const harness = createContractHarness();
    const layer = createWalkabilityLayer({
      terrain: harness.terrain,
      tilesBaseUrl: "/tiles",
    });
    layer.setMapFrames(
      new MapFrameTable([
        {
          mapId: 0,
          worldX: 10,
          worldY: 10,
          footprint: { minX: 0, maxX: 1, minY: 0, maxY: 1 },
          displayBaselineZ: 0,
        },
      ]),
    );
    await layer.init(harness.ctx);

    const camera = createCamera({
      viewport: { widthPx: 1280, heightPx: 720 },
      initial: { centerX: 11 * TILE_YD, centerY: 11 * TILE_YD, zoom: 7 },
      wake: () => undefined,
      now: () => 0,
      durationSec: (ms: number) => ms / 1000,
    });
    const makeFrame = (index: number): FrameInfo => ({
      index,
      timeSeconds: index * 0.016,
      deltaSeconds: 0.016,
      viewportWidth: 1280,
      viewportHeight: 720,
      camera,
      reducedMotion: false,
    });

    // ~15 MiB surface per replacement; 4 loads = ~60 MiB > 56 MiB arena, so leaking old ranges triggers arena_full.
    const triCount = 260_000;
    const positions = new Float32Array(triCount * 3 * 4);
    const indices = new Uint32Array(triCount * 3);
    const classes = new Uint8Array(triCount);
    const sourceKinds = new Uint8Array(triCount);
    for (let i = 0; i < triCount * 3; i += 1) {
      indices[i] = i;
    }
    classes.fill(2);

    const raster = new Uint8Array(WALK_CLASS_SLOT_BYTES);
    raster.fill(1);

    const makeSurfacePayload = (): WwlkCellPayload => ({
      mapId: 0,
      wx: 10,
      wy: 10,
      raster,
      surface: { positions, indices, classes, sourceKinds },
      links: new Float32Array(0),
      linkIds: new Uint32Array(0),
      linkBidirectional: new Uint8Array(0),
      bMin: 0,
      bMax: 10,
      withoutPlacement: 0,
    });

    const drainAll = (): void => {
      for (let step = 0; step < 32; step += 1) {
        harness.drainUploads();
      }
    };

    const triggerCoords = [
      { wx: 11, wy: 10 },
      { wx: 10, wy: 11 },
      { wx: 11, wy: 11 },
    ] as const;
    const hashes = ["a".repeat(64), "b".repeat(64), "c".repeat(64), "d".repeat(64)];
    const buildIndex = (gen: number): WalkIndex => {
      const trigger = triggerCoords[gen];
      return {
        mapId: 0,
        navGeneration: "gen-0",
        settingsHash: "settings-0",
        cells: [
          {
            wx: 10,
            wy: 10,
            ax: 0,
            ay: 0,
            status: "baked",
            file: `10_10-gen${String(gen)}.wwlk`,
            bytes: 1024,
            sha256: hashes[gen] as string,
          },
          ...(trigger !== undefined
            ? [
                {
                  wx: trigger.wx,
                  wy: trigger.wy,
                  ax: trigger.wx - 10,
                  ay: trigger.wy - 10,
                  status: "baked" as const,
                  file: `trigger-${String(gen)}.wwlk`,
                  bytes: 256,
                  sha256: "f".repeat(64),
                },
              ]
            : []),
        ],
      };
    };

    let frameIdx = 0;
    layer.update(makeFrame(frameIdx++), BUDGET_VIEW);
    const initialIndexReq = harness.requests.shift();
    expect(initialIndexReq?.job.kind).toBe("walk-index");
    initialIndexReq?.onResult({ ok: true, payload: buildIndex(0), durationMs: 1 });

    for (let gen = 0; gen < hashes.length; gen += 1) {
      layer.update(makeFrame(frameIdx++), BUDGET_VIEW);
      const batch = harness.requests.splice(0, harness.requests.length);
      const primaryReq = batch.find((r) => r.job.kind === "wwlk" && r.job.cell.wx === 10 && r.job.cell.wy === 10);
      expect(primaryReq).toBeDefined();
      primaryReq?.onResult({ ok: true, payload: makeSurfacePayload(), durationMs: 1 });
      drainAll();

      if (gen < triggerCoords.length) {
        const triggerReq = batch.find((r) => r.job.kind === "wwlk" && !(r.job.cell.wx === 10 && r.job.cell.wy === 10));
        expect(triggerReq).toBeDefined();
        triggerReq?.onResult({ ok: true, payload: { error: "hash_mismatch" }, durationMs: 1 });
        const reloadReq = harness.requests.shift();
        expect(reloadReq?.job.kind).toBe("walk-index");
        reloadReq?.onResult({ ok: true, payload: buildIndex(gen + 1), durationMs: 1 });
      }
    }

    layer.update(makeFrame(frameIdx++), BUDGET_VIEW);
    expect(harness.counters.get("walkability.arenaWaits")).toBe(0);
    expect(harness.logs.filter((l) => l.event === "walkability.arena_full")).toHaveLength(0);
    layer.dispose();
  });

  it("seeds debugDepthSource before drape/surfaces in debugClassAt and resolves 3D classAt(x, y, z)", async () => {
    const harness = createContractHarness(3);
    const encodeDebugDepth = vi.fn(() => {
      harness.debugPassEvents.push("encodeDebugDepth");
    });
    const layer = createWalkabilityLayer({
      terrain: harness.terrain,
      tilesBaseUrl: "/tiles",
      debugClassTarget: true,
      debugDepthSource: { encodeDebugDepth },
    });
    layer.setMapFrames(
      new MapFrameTable([
        {
          mapId: 0,
          worldX: 10,
          worldY: 10,
          footprint: { minX: 0, maxX: 1, minY: 0, maxY: 1 },
          displayBaselineZ: 0,
        },
      ]),
    );
    await layer.init(harness.ctx);

    const camera = createCamera({
      viewport: { widthPx: 640, heightPx: 480 },
      initial: { centerX: 10.5 * TILE_YD, centerY: 10.5 * TILE_YD, zoom: 7, pitchDeg: 55 },
      wake: () => undefined,
      now: () => 0,
      durationSec: (ms: number) => ms / 1000,
    });
    const frame: FrameInfo = {
      index: 0,
      timeSeconds: 0,
      deltaSeconds: 0.016,
      viewportWidth: 640,
      viewportHeight: 480,
      camera,
      reducedMotion: false,
    };

    layer.update(frame, BUDGET_VIEW);
    harness.requests.shift()?.onResult({
      ok: true,
      payload: {
        mapId: 0,
        navGeneration: "0123456789abcdef",
        settingsHash: "fedcba9876543210",
        cells: [
          {
            wx: 10,
            wy: 10,
            ax: 0,
            ay: 0,
            status: "baked",
            file: `10_10-${SHA_A.slice(0, 16)}.wwlk`,
            bytes: 256,
            sha256: SHA_A,
          },
        ],
      } satisfies WalkIndex,
      durationMs: 1,
    });
    layer.update(frame, BUDGET_VIEW);

    // Terrain raster is swim (2), lower floor at B=10 is blocked (5), upper floor at B=30 is walkable (3).
    const raster = new Uint8Array(WALK_CLASS_SLOT_BYTES);
    raster.fill(2);
    harness.requests.shift()?.onResult({
      ok: true,
      payload: {
        mapId: 0,
        wx: 10,
        wy: 10,
        raster,
        surface: {
          positions: new Float32Array([
            // Lower floor triangle (z=B=10)
            10, 10, 10, 10, 40, 10, 10, 10, 10, 40, 10, 10,
            // Upper floor triangle (z=B=30)
            10, 10, 30, 30, 40, 10, 30, 30, 10, 40, 30, 30,
          ]),
          indices: new Uint32Array([0, 1, 2, 3, 4, 5]),
          classes: new Uint8Array([5, 3]),
          sourceKinds: new Uint8Array([1, 1]),
        },
        links: new Float32Array(0),
        linkIds: new Uint32Array(0),
        linkBidirectional: new Uint8Array(0),
        bMin: 10,
        bMax: 30,
        withoutPlacement: 0,
      } satisfies WwlkCellPayload,
      durationMs: 1,
    });
    harness.drainUploads();
    harness.drainUploads();
    layer.update(frame, BUDGET_VIEW);

    // Compute exact displayed Z scale used by the layer at pitch 55 deg.
    const scale = TERRAIN_EXAGGERATION * tiltFactorFromPitch(55);
    const x = 10 * TILE_YD + 15;
    const y = 10 * TILE_YD + 15;

    // 2D fallback when z is omitted reads the terrain raster ("swim").
    expect(layer.classAt(x, y)).toBe("swim");
    // 3D queries pick the matching floor triangle instead of the raster underneath.
    expect(layer.classAt(x, y, 10 * scale)).toBe("blocked");
    expect(layer.classAt(x, y, 30 * scale)).toBe("walkable");
    // A height with no matching surface triangle (e.g. vertical wall) returns null, not terrain raster.
    expect(layer.classAt(x, y, 20 * scale)).toBeNull();
    // Outside XY bounds returns null even when z matches.
    expect(layer.classAt(10 * TILE_YD + 100, 10 * TILE_YD + 100, 30 * scale)).toBeNull();

    // Pure surfaceClassAt in flat 2D mode picks the highest-B covering triangle.
    expect(
      surfaceClassAt(
        {
          positions: new Float32Array([
            0, 0, 10, 10, 50, 0, 10, 10, 0, 50, 10, 10, 0, 0, 30, 30, 50, 0, 30, 30, 0, 50, 30, 30,
          ]),
          indices: new Uint32Array([0, 1, 2, 3, 4, 5]),
          classes: new Uint8Array([5, 3]),
          sourceKinds: new Uint8Array([1, 1]),
        },
        10,
        10,
        0,
        0,
        true,
      ),
    ).toBe("walkable");

    // debugClassAt invokes opaqueDepth.encodeDebugDepth before drape/surface draws.
    const code = await layer.debugClassAt(50, 60);
    expect(code).toBe(3);
    expect(encodeDebugDepth).toHaveBeenCalledTimes(1);
    expect(encodeDebugDepth).toHaveBeenCalledWith(expect.anything(), "r8uint", "depth32float");
    const depthIdx = harness.debugPassEvents.indexOf("encodeDebugDepth");
    const firstDrawIdx = harness.debugPassEvents.indexOf("drawIndexed");
    expect(depthIdx).toBeGreaterThan(-1);
    expect(firstDrawIdx).toBeGreaterThan(depthIdx);

    layer.dispose();
  });
});
