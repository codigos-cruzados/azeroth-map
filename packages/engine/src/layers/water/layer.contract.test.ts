import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { resolveFrameBudgets } from "../../budget/frame-budgets.js";
import { createCamera } from "../../camera/index.js";
import { AnimationRegistry } from "../../clock/animation-registry.js";
import { EngineClock } from "../../clock/engine-clock.js";
import type { FrameBudgetView } from "../../core/budgets.js";
import { EngineError } from "../../core/errors.js";
import type { FrameInfo, LayerContext, LayerPassContext, PassPhase } from "../../core/layer.js";
import type { Logger } from "../../core/logger.js";
import type { BufferDescriptor, BufferPool, TextureDescriptor, TexturePool } from "../../core/resources.js";
import {
  PRIORITY_BAND_BUILDINGS_TEX,
  schedulerPriority,
  type ScheduleRequest,
  type Scheduler,
} from "../../core/scheduler.js";
import { WCST_HEADER_BYTES, WCST_MAGIC, WCST_VERSION } from "../../formats/coast.js";
import { createRegistry } from "../../resources/registry.js";
import { createUploadQueue } from "../../resources/upload-queue.js";
import { DEFAULT_VRAM_BUDGET_MB } from "../../resources/vram-lru.js";
import { createTilePlanner } from "../../tiles/index.js";
import {
  COAST_SAMPLER_DESCRIPTOR,
  LIQUIDS_SAMPLER_DESCRIPTOR,
  MAELSTROM_SAMPLER_DESCRIPTOR,
  WATER_COAST_TEXTURE_ID,
  WATER_LIQUIDS_TEXTURE_ID,
  WATER_MAELSTROM_TEXTURE_ID,
  WATER_UNIFORM_BUFFER_ID,
} from "./adapter.js";
import { createWaterLayer } from "./layer.js";

/** Standard WebGPU bitflag constants installed on `globalThis` for Node contract tests. */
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
  GPUShaderStage: {
    VERTEX: 0x1,
    FRAGMENT: 0x2,
    COMPUTE: 0x4,
  },
} as const;

/** Saved global values restored after the suite completes. */
const savedGlobals = new Map<string, unknown>();

/**
 * Creates a silent no-op logger satisfying {@link Logger}.
 *
 * @returns Silent logger.
 */
function createSilentLogger(): Logger {
  const logger: Logger = {
    debug: () => undefined,
    info: () => undefined,
    warn: () => undefined,
    error: () => undefined,
    child: () => logger,
    span: <T>(_name: string, _fields: Record<string, unknown>, fn: () => T): T => fn(),
    traceparent: () => undefined,
  };
  return logger;
}

/**
 * Creates a fake WebGPU device capturing textures, samplers, bind group layouts, and queue writes.
 *
 * @returns The fake device and inspection spies.
 */
function createFakeGpu() {
  const textures: { readonly descriptor: GPUTextureDescriptor; readonly destroy: ReturnType<typeof vi.fn> }[] = [];
  const samplers: GPUSamplerDescriptor[] = [];
  const bindGroupLayouts: GPUBindGroupLayoutDescriptor[] = [];
  const pipelines: GPURenderPipelineDescriptor[] = [];
  const writeBuffer = vi.fn();
  const writeTexture = vi.fn();

  const device = {
    createTexture: vi.fn((descriptor: GPUTextureDescriptor) => {
      const destroy = vi.fn();
      textures.push({ descriptor, destroy });
      return {
        destroy,
        createView: vi.fn(() => ({})),
      } as unknown as GPUTexture;
    }),
    createBuffer: vi.fn(() => ({ destroy: vi.fn() }) as unknown as GPUBuffer),
    createSampler: vi.fn((descriptor: GPUSamplerDescriptor) => {
      samplers.push(descriptor);
      return {} as unknown as GPUSampler;
    }),
    createBindGroupLayout: vi.fn((descriptor: GPUBindGroupLayoutDescriptor) => {
      bindGroupLayouts.push(descriptor);
      return {} as unknown as GPUBindGroupLayout;
    }),
    createPipelineLayout: vi.fn(() => ({}) as unknown as GPUPipelineLayout),
    createShaderModule: vi.fn(() => ({}) as unknown as GPUShaderModule),
    createRenderPipeline: vi.fn((descriptor: GPURenderPipelineDescriptor) => {
      pipelines.push(descriptor);
      return {} as unknown as GPURenderPipeline;
    }),
    createBindGroup: vi.fn(() => ({}) as unknown as GPUBindGroup),
    pushErrorScope: vi.fn(),
    popErrorScope: vi.fn(() => Promise.resolve(null)),
    queue: {
      writeBuffer,
      writeTexture,
    },
  } as unknown as GPUDevice;

  return { device, textures, samplers, bindGroupLayouts, pipelines, writeBuffer, writeTexture };
}

/**
 * Creates a fake scheduler that records decode requests for manual delivery.
 *
 * @returns Scheduler and captured requests.
 */
function createFakeScheduler() {
  const requests: ScheduleRequest[] = [];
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
  return { scheduler, requests };
}

/**
 * Builds a complete {@link LayerContext} backed by a real `createRegistry` with {@link DEFAULT_VRAM_BUDGET_MB}.
 *
 * @param rig - Fake GPU rig.
 * @param scheduler - Fake scheduler.
 * @param requestFrame - Frame request spy.
 * @returns Context and helper to drain queued uploads.
 */
function createTestContext(rig: ReturnType<typeof createFakeGpu>, scheduler: Scheduler, requestFrame: () => void) {
  const logger = createSilentLogger();
  const budgets = resolveFrameBudgets();
  const uploads = createUploadQueue(() => undefined);
  const texturesMap = new Map<string, GPUTexture>();
  const textures: TexturePool = {
    allocate: (descriptor: TextureDescriptor): GPUTexture => {
      texturesMap.get(descriptor.id)?.destroy();
      const created = rig.device.createTexture({
        label: descriptor.id,
        size: { width: descriptor.width, height: descriptor.height, depthOrArrayLayers: descriptor.layers },
        format: descriptor.format,
        mipLevelCount: descriptor.mipLevelCount,
        dimension: "2d",
        usage: WEBGPU_CONSTANTS.GPUTextureUsage.TEXTURE_BINDING | WEBGPU_CONSTANTS.GPUTextureUsage.COPY_DST,
      });
      texturesMap.set(descriptor.id, created);
      return created;
    },
    writeSubresource: () => undefined,
    isReady: (id: string) => texturesMap.has(id),
    get: (id: string) => texturesMap.get(id),
    release: (id: string) => {
      texturesMap.get(id)?.destroy();
      texturesMap.delete(id);
    },
    discardAll: () => {
      for (const tex of texturesMap.values()) {
        tex.destroy();
      }
      texturesMap.clear();
    },
  };
  const buffersMap = new Map<string, GPUBuffer>();
  const buffers: BufferPool = {
    allocate: (descriptor: BufferDescriptor): GPUBuffer => {
      buffersMap.get(descriptor.id)?.destroy();
      const created = rig.device.createBuffer({
        label: descriptor.id,
        size: descriptor.size,
        usage: descriptor.usage,
      });
      buffersMap.set(descriptor.id, created);
      return created;
    },
    write: () => undefined,
    get: (id: string) => buffersMap.get(id),
    release: (id: string) => {
      buffersMap.get(id)?.destroy();
      buffersMap.delete(id);
    },
    discardAll: () => {
      for (const buf of buffersMap.values()) {
        buf.destroy();
      }
      buffersMap.clear();
    },
  };
  const registry = createRegistry({
    logger,
    budgetsMb: DEFAULT_VRAM_BUDGET_MB,
    onEvict: (descriptor) => {
      if (descriptor.kind === "buffer") {
        buffers.release(descriptor.id);
      } else {
        textures.release(descriptor.id);
      }
    },
  });

  const ctx: LayerContext = {
    gpu: rig.device,
    capabilities: {
      adapter: { vendor: "test", architecture: "test", device: "test", description: "test" },
      enabledFeatures: [],
      compressedFamily: "none",
      textureFormat: "rgba8unorm",
      limits: {
        maxTextureDimension2D: 8192,
        maxTextureArrayLayers: 256,
        maxBufferSize: 256 * 1024 * 1024,
        maxStorageBufferBindingSize: 128 * 1024 * 1024,
      },
      timestampQuery: false,
      indirectFirstInstance: false,
      warnings: [],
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
    budgets,
    logger,
    stats: {
      markMilestone: () => undefined,
      addWarning: () => undefined,
      setCounter: () => undefined,
    },
    assetUrl: (path: string, version: number) => `/${path}?v=${String(version)}`,
    requestFrame,
  };

  const drainAllUploads = (): void => {
    const unlimitedBudgets = {
      upload: {
        beginFrame: () => undefined,
        canTake: () => true,
        take: () => true,
        remainingBytes: Number.POSITIVE_INFINITY,
      },
      cpu: {
        beginFrame: () => undefined,
        canStartItem: () => true,
        measure: <T>(work: () => T): T => work(),
        remainingMs: Number.POSITIVE_INFINITY,
      },
    };
    for (let guard = 0; guard < 100 && uploads.pending > 0; guard += 1) {
      uploads.drain(unlimitedBudgets);
    }
  };

  return { ctx, registry, uploads, drainAllUploads };
}

/** Options for building a synthetic {@link FrameInfo} in tests. */
interface TestFrameOptions {
  /** Scaled engine time in seconds. */
  readonly timeSeconds?: number;
  /** Camera centre X in yards. */
  readonly centerX?: number;
  /** Camera centre Y in yards. */
  readonly centerY?: number;
  /** Camera zoom level. */
  readonly zoom?: number;
  /** Camera pitch in degrees. */
  readonly pitchDeg?: number;
  /** Whether reduced motion is active. */
  readonly reducedMotion?: boolean;
}

/**
 * Builds a minimal {@link FrameInfo} for contract tests.
 *
 * @param options - Optional time, position, zoom, pitch, and reducedMotion overrides.
 * @returns FrameInfo and FrameBudgetView.
 */
function createTestFrame(options: TestFrameOptions = {}): {
  readonly frame: FrameInfo;
  readonly budget: FrameBudgetView;
} {
  const timeSeconds = options.timeSeconds ?? 3.5;
  const camera = createCamera({
    viewport: { widthPx: 1280, heightPx: 720 },
    initial: {
      centerX: options.centerX ?? 34133,
      centerY: options.centerY ?? 34133,
      zoom: options.zoom ?? 4,
      bearingDeg: 0,
      pitchDeg: options.pitchDeg ?? 0,
    },
    now: () => timeSeconds,
    durationSec: (ms) => ms / 1000,
    wake: () => undefined,
  });
  const frame: FrameInfo = {
    index: 1,
    timeSeconds,
    deltaSeconds: 1 / 60,
    viewportWidth: 1280,
    viewportHeight: 720,
    camera,
    reducedMotion: options.reducedMotion ?? false,
  };
  const budget: FrameBudgetView = {
    uploadBytesRemaining: 2 * 1024 * 1024,
    cpuMsRemaining: 4,
    pendingUploads: 0,
  };
  return { frame, budget };
}

/**
 * Creates a fake {@link LayerPassContext} with draw spies.
 *
 * @param phase - Render phase name.
 * @returns Pass context and draw spy.
 */
function createPassContext(phase: PassPhase) {
  const draw = vi.fn();
  const setPipeline = vi.fn();
  const setBindGroup = vi.fn();
  const renderPass =
    phase === "compute"
      ? null
      : ({
          setPipeline,
          setBindGroup,
          draw,
        } as unknown as GPURenderPassEncoder);
  const pass: LayerPassContext = {
    phase,
    encoder: {} as unknown as GPUCommandEncoder,
    renderPass,
    computePass: null,
    colorFormat: "bgra8unorm",
    depthFormat: "depth32float",
  };
  return { pass, draw, setPipeline, setBindGroup };
}

/**
 * Builds a valid `WCST` v1 binary buffer for coast loading tests.
 *
 * @param width - Width in texels.
 * @param height - Height in texels.
 * @param fill - Byte value to fill the distance array with.
 * @returns Encoded `ArrayBuffer`.
 */
function makeWcstBinary(width: number, height: number, fill: number): ArrayBuffer {
  const buf = new ArrayBuffer(WCST_HEADER_BYTES + width * height);
  const view = new DataView(buf);
  for (let i = 0; i < 4; i += 1) {
    view.setUint8(i, WCST_MAGIC.charCodeAt(i));
  }
  view.setUint32(4, WCST_VERSION, true);
  view.setUint32(8, width, true);
  view.setUint32(12, height, true);
  view.setFloat32(16, 14.0, true);
  new Uint8Array(buf, WCST_HEADER_BYTES).fill(fill);
  return buf;
}

describe("WaterLayer contract", () => {
  beforeAll(() => {
    const target = globalThis as Record<string, unknown>;
    for (const [key, value] of Object.entries(WEBGPU_CONSTANTS)) {
      savedGlobals.set(key, target[key]);
      target[key] = value;
    }
  });

  afterAll(() => {
    const target = globalThis as Record<string, unknown>;
    for (const [key, value] of savedGlobals) {
      if (value === undefined) {
        Reflect.deleteProperty(target, key);
      } else {
        target[key] = value;
      }
    }
    savedGlobals.clear();
  });

  it("initializes against real DEFAULT_VRAM_BUDGET_MB registry, writes 1x1 stand-ins immediately, and binds nearest+linear samplers", async () => {
    const rig = createFakeGpu();
    const { scheduler, requests } = createFakeScheduler();
    const requestFrame = vi.fn();
    const { ctx, registry } = createTestContext(rig, scheduler, requestFrame);

    const layer = createWaterLayer({
      assetVersion: 42,
      coastLoader: () => Promise.resolve(null),
    });

    await layer.init(ctx);

    // Registry holds uniform buffer and only liquids + coast 1x1 stand-ins (maelstrom allocates lazily).
    expect(registry.get(WATER_UNIFORM_BUFFER_ID)?.bytes).toBe(128);
    expect(registry.get(WATER_LIQUIDS_TEXTURE_ID)?.bytes).toBe(4);
    expect(registry.get(WATER_COAST_TEXTURE_ID)?.bytes).toBe(1);
    expect(registry.get(WATER_MAELSTROM_TEXTURE_ID)).toBeUndefined();

    // Only liquids and coast stand-ins initialized immediately via writeTexture (0 lazy-clear warnings).
    expect(rig.writeTexture).toHaveBeenCalledTimes(2);
    const coastStandInBuffer = rig.writeTexture.mock.calls[1]?.[1] as ArrayBuffer;
    expect(new Uint8Array(coastStandInBuffer)[0]).toBe(255);

    // Only the opaque backdrop pipeline is created on init (no blend state, 5-entry layout, 2 samplers).
    expect(rig.pipelines).toHaveLength(1);
    const waterTargets = Array.from(rig.pipelines[0]?.fragment?.targets ?? []);
    expect(waterTargets[0]?.blend).toBeUndefined();

    // Dedicated nearest (non-filtering) sampler for liquids, linear (filtering) sampler for coast.
    expect(rig.samplers).toEqual([LIQUIDS_SAMPLER_DESCRIPTOR, COAST_SAMPLER_DESCRIPTOR]);
    const layoutEntries = rig.bindGroupLayouts[0]?.entries ?? [];
    const entriesArray = Array.from(layoutEntries);
    expect(entriesArray).toHaveLength(5);
    expect(entriesArray[1]?.sampler?.type).toBe("non-filtering");
    expect(entriesArray[3]?.sampler?.type).toBe("filtering");

    // liquids.png and maelstrom.png requested through scheduler, followed by 0/0/0.webp coast fallback.
    expect(requests).toHaveLength(3);
    expect(requests[0]?.job).toEqual({
      kind: "png-terrain",
      url: "/tiles/world/liquids.png",
      version: 42,
    });
    expect(requests[1]?.job).toEqual({
      kind: "png-terrain",
      url: "/tiles/world/maelstrom.png",
      version: 42,
    });
    expect(requests[1]?.priority).toBe(schedulerPriority(PRIORITY_BAND_BUILDINGS_TEX, 0));
    expect(requests[2]?.job).toEqual({
      kind: "webp",
      output: "rgba8",
      url: "/tiles/world/0/0/0.webp",
      version: 42,
    });

    layer.dispose();
    expect(registry.get(WATER_UNIFORM_BUFFER_ID)).toBeUndefined();
    expect(registry.get(WATER_LIQUIDS_TEXTURE_ID)).toBeUndefined();
    expect(registry.get(WATER_COAST_TEXTURE_ID)).toBeUndefined();
    expect(registry.get(WATER_MAELSTROM_TEXTURE_ID)).toBeUndefined();
  });

  it("writes uniforms directly via queue.writeBuffer (never uploads) and enforces strict idle & reducedMotion rules", async () => {
    const rig = createFakeGpu();
    const { scheduler } = createFakeScheduler();
    const requestFrame = vi.fn();
    const { ctx, uploads } = createTestContext(rig, scheduler, requestFrame);

    const layer = createWaterLayer({
      assetVersion: 1,
      animated: true,
      coastLoader: () => Promise.resolve(null),
    });
    await layer.init(ctx);

    // Animated & normal motion -> activeAnimation: true, needsFrame: false, direct writeBuffer.
    const activeFrame = createTestFrame({ timeSeconds: 7.5, reducedMotion: false });
    const activeResult = layer.update(activeFrame.frame, activeFrame.budget);
    expect(activeResult).toEqual({ needsFrame: false, activeAnimation: true });
    expect(uploads.pending).toBe(0);
    expect(rig.writeBuffer).toHaveBeenCalledTimes(1);
    const activeBytes = rig.writeBuffer.mock.calls[0]?.[2] as ArrayBuffer;
    expect(new Float32Array(activeBytes)[20]).toBeCloseTo(7.5, 5);

    // Reduced motion -> freezes time at 0 and reports strict idle (0 rAF frames).
    const reducedFrame = createTestFrame({ timeSeconds: 12.0, reducedMotion: true });
    const reducedResult = layer.update(reducedFrame.frame, reducedFrame.budget);
    expect(reducedResult).toEqual({ needsFrame: false, activeAnimation: false });
    const reducedBytes = rig.writeBuffer.mock.calls[1]?.[2] as ArrayBuffer;
    expect(new Float32Array(reducedBytes)[20]).toBe(0);

    // setAnimated(false) -> requests redraw, freezes time at 0, reports strict idle.
    layer.setAnimated(false);
    expect(requestFrame).toHaveBeenCalledTimes(1);
    const frozenFrame = createTestFrame({ timeSeconds: 20.0, reducedMotion: false });
    expect(layer.update(frozenFrame.frame, frozenFrame.budget)).toEqual({
      needsFrame: false,
      activeAnimation: false,
    });
    const frozenBytes = rig.writeBuffer.mock.calls[2]?.[2] as ArrayBuffer;
    expect(new Float32Array(frozenBytes)[20]).toBe(0);

    // Redundant setAnimated(false) is a no-op.
    layer.setAnimated(false);
    expect(requestFrame).toHaveBeenCalledTimes(1);

    // Encodes only in opaque phase as the backdrop under imagery and terrain.
    const transparentPass = createPassContext("transparent");
    layer.encode(transparentPass.pass, frozenFrame.frame);
    expect(transparentPass.draw).not.toHaveBeenCalled();

    const opaquePass = createPassContext("opaque");
    layer.encode(opaquePass.pass, frozenFrame.frame);
    expect(opaquePass.draw).toHaveBeenCalledWith(3);

    layer.dispose();
  });

  it("loads WCST coast.bin and liquids.png when both are present", async () => {
    const rig = createFakeGpu();
    const { scheduler, requests } = createFakeScheduler();
    const requestFrame = vi.fn();
    const { ctx, registry, drainAllUploads } = createTestContext(rig, scheduler, requestFrame);

    const wcst = makeWcstBinary(8, 8, 200);
    const layer = createWaterLayer({
      assetVersion: 7,
      coastLoader: () => Promise.resolve(wcst),
    });
    await layer.init(ctx);
    // Flush coastLoader microtask.
    await Promise.resolve();

    const liquidsData = new Uint8Array(4 * 4 * 4);
    requests[0]?.onResult({ ok: true, payload: { width: 4, height: 4, data: liquidsData }, durationMs: 1 });

    drainAllUploads();
    expect(registry.get(WATER_COAST_TEXTURE_ID)?.bytes).toBe(64);
    expect(registry.get(WATER_LIQUIDS_TEXTURE_ID)?.bytes).toBe(64);
    expect(requestFrame).toHaveBeenCalled();

    layer.dispose();
  });

  it("requests tiles/world/0/0/0.webp as rgba8 and derives coast field from alpha when coast.bin is missing", async () => {
    const rig = createFakeGpu();
    const { scheduler, requests } = createFakeScheduler();
    const requestFrame = vi.fn();
    const { ctx, registry, drainAllUploads } = createTestContext(rig, scheduler, requestFrame);

    const layer = createWaterLayer({
      assetVersion: 9,
      coastLoader: () => Promise.resolve(null),
    });
    await layer.init(ctx);
    // Flush coastLoader microtask -> triggers fallback request for 0/0/0.webp.
    await Promise.resolve();

    expect(requests).toHaveLength(3);
    expect(requests[2]?.job).toEqual({
      kind: "webp",
      output: "rgba8",
      url: "/tiles/world/0/0/0.webp",
      version: 9,
    });

    const maskData = new Uint8Array(4 * 4 * 4);
    // Mark top-left pixel as opaque land (alpha = 255 >= 96); rest are transparent ocean.
    maskData[3] = 255;
    requests[2]?.onResult({ ok: true, payload: { width: 4, height: 4, data: maskData }, durationMs: 1 });

    drainAllUploads();
    expect(registry.get(WATER_COAST_TEXTURE_ID)?.bytes).toBe(16);
    const uploadedCoastBuffer = rig.writeTexture.mock.calls[2]?.[1] as ArrayBuffer;
    const uploadedCoast = new Uint8Array(uploadedCoastBuffer);
    expect(uploadedCoast[0]).toBe(0);
    expect(uploadedCoast[15]).toBeGreaterThan(0);

    layer.dispose();
  });

  it("stays on the 255 deep-ocean stand-in when both coast.bin and coastMaskPath are missing", async () => {
    const rig = createFakeGpu();
    const { scheduler, requests } = createFakeScheduler();
    const requestFrame = vi.fn();
    const { ctx, registry, drainAllUploads } = createTestContext(rig, scheduler, requestFrame);

    const layer = createWaterLayer({
      assetVersion: 11,
      coastLoader: () => Promise.resolve(null),
    });
    await layer.init(ctx);
    await Promise.resolve();

    expect(requests).toHaveLength(3);
    requests[2]?.onResult({ ok: true, payload: null, durationMs: 1 });
    drainAllUploads();
    expect(registry.get(WATER_COAST_TEXTURE_ID)?.bytes).toBe(1);

    layer.dispose();
  });

  it("lazily creates the alpha-blended Maelstrom pipeline on upload and culls draws when off-screen", async () => {
    const rig = createFakeGpu();
    const { scheduler, requests } = createFakeScheduler();
    const requestFrame = vi.fn();
    const { ctx, registry, drainAllUploads } = createTestContext(rig, scheduler, requestFrame);

    const layer = createWaterLayer({
      assetVersion: 15,
      coastLoader: () => Promise.resolve(null),
    });
    await layer.init(ctx);
    await Promise.resolve();
    expect(rig.pipelines).toHaveLength(1);

    const maelstromPixels = new Uint8Array(4 * 4 * 4);
    requests[1]?.onResult({ ok: true, payload: { width: 4, height: 4, data: maelstromPixels }, durationMs: 1 });
    drainAllUploads();

    expect(registry.get(WATER_MAELSTROM_TEXTURE_ID)?.bytes).toBe(64);
    expect(rig.pipelines).toHaveLength(2);
    expect(rig.samplers).toEqual([LIQUIDS_SAMPLER_DESCRIPTOR, COAST_SAMPLER_DESCRIPTOR, MAELSTROM_SAMPLER_DESCRIPTOR]);
    const overlayTargets = Array.from(rig.pipelines[1]?.fragment?.targets ?? []);
    expect(overlayTargets[0]?.blend).toEqual({
      color: { srcFactor: "src-alpha", dstFactor: "one-minus-src-alpha", operation: "add" },
      alpha: { srcFactor: "zero", dstFactor: "one", operation: "add" },
    });
    expect(requestFrame).toHaveBeenCalled();

    // Camera over Maelstrom: uniform disables procedural fallback (slot 26 = 0), sets overlay radius (slot 30 = 8.5),
    // and encodes both backdrop and Maelstrom overlay draws.
    const nearMaelstrom = createTestFrame({
      timeSeconds: 2.0,
      centerX: 65.5 * (1600 / 3),
      centerY: 63.0 * (1600 / 3),
      zoom: 4,
    });
    layer.update(nearMaelstrom.frame, nearMaelstrom.budget);
    const uniformBytes = rig.writeBuffer.mock.calls[0]?.[2] as ArrayBuffer;
    const uniformFloats = new Float32Array(uniformBytes);
    expect(uniformFloats[26]).toBe(0);
    expect(uniformFloats[30]).toBe(8.5);

    const visiblePass = createPassContext("opaque");
    layer.encode(visiblePass.pass, nearMaelstrom.frame);
    expect(visiblePass.draw).toHaveBeenCalledTimes(2);

    // Camera zoomed into Elwynn Forest: overlay draw is frustum-culled (1 draw only).
    const elwynn = createTestFrame({
      timeSeconds: 2.5,
      centerX: 89 * (1600 / 3),
      centerY: 69.5 * (1600 / 3),
      zoom: 8,
      pitchDeg: 50,
    });
    layer.update(elwynn.frame, elwynn.budget);
    const culledPass = createPassContext("opaque");
    layer.encode(culledPass.pass, elwynn.frame);
    expect(culledPass.draw).toHaveBeenCalledTimes(1);

    layer.dispose();
    expect(registry.get(WATER_MAELSTROM_TEXTURE_ID)).toBeUndefined();
  });

  it("never creates the Maelstrom pipeline or texture when maelstrom.png is missing", async () => {
    const rig = createFakeGpu();
    const { scheduler, requests } = createFakeScheduler();
    const requestFrame = vi.fn();
    const { ctx, registry, drainAllUploads } = createTestContext(rig, scheduler, requestFrame);

    const layer = createWaterLayer({
      assetVersion: 17,
      coastLoader: () => Promise.resolve(null),
    });
    await layer.init(ctx);
    await Promise.resolve();

    requests[1]?.onResult({ ok: true, payload: null, durationMs: 1 });
    drainAllUploads();
    expect(registry.get(WATER_MAELSTROM_TEXTURE_ID)).toBeUndefined();
    expect(rig.pipelines).toHaveLength(1);

    const { frame, budget } = createTestFrame({ timeSeconds: 2.0 });
    layer.update(frame, budget);
    const uniformBytes = rig.writeBuffer.mock.calls[0]?.[2] as ArrayBuffer;
    const uniformFloats = new Float32Array(uniformBytes);
    expect(uniformFloats[26]).toBe(8.5);
    expect(uniformFloats[30]).toBe(0);

    const opaquePass = createPassContext("opaque");
    layer.encode(opaquePass.pass, frame);
    expect(opaquePass.draw).toHaveBeenCalledTimes(1);

    layer.dispose();
  });

  it("falls back to procedural vortex when water/maelstrom is evicted or rejected by VRAM budget", async () => {
    const rig = createFakeGpu();
    const { scheduler, requests } = createFakeScheduler();
    const requestFrame = vi.fn();
    const { ctx, registry, drainAllUploads } = createTestContext(rig, scheduler, requestFrame);

    const layer = createWaterLayer({
      assetVersion: 19,
      coastLoader: () => Promise.resolve(null),
    });
    await layer.init(ctx);
    await Promise.resolve();

    // First verify VRAM budget rejection leaves the overlay unallocated and uncompiled.
    const registerSpy = vi.spyOn(registry, "register").mockReturnValueOnce(false);
    const maelstromPixels = new Uint8Array(4 * 4 * 4);
    requests[1]?.onResult({ ok: true, payload: { width: 4, height: 4, data: maelstromPixels }, durationMs: 1 });
    drainAllUploads();
    registerSpy.mockRestore();

    expect(registry.get(WATER_MAELSTROM_TEXTURE_ID)).toBeUndefined();
    expect(rig.pipelines).toHaveLength(1);

    const nearMaelstrom = createTestFrame({
      timeSeconds: 2.0,
      centerX: 65.5 * (1600 / 3),
      centerY: 63.0 * (1600 / 3),
      zoom: 4,
    });
    layer.update(nearMaelstrom.frame, nearMaelstrom.budget);
    const rejectedFloats = new Float32Array(rig.writeBuffer.mock.calls[0]?.[2] as ArrayBuffer);
    expect(rejectedFloats[26]).toBe(8.5);
    expect(rejectedFloats[30]).toBe(0);

    // Upload succeeds, enabling the overlay; then simulate VRAM eviction of water/maelstrom.
    requests[1]?.onResult({ ok: true, payload: { width: 4, height: 4, data: maelstromPixels }, durationMs: 1 });
    drainAllUploads();
    expect(registry.get(WATER_MAELSTROM_TEXTURE_ID)?.bytes).toBe(64);
    expect(rig.pipelines).toHaveLength(2);

    layer.update(nearMaelstrom.frame, nearMaelstrom.budget);
    const activePass = createPassContext("opaque");
    layer.encode(activePass.pass, nearMaelstrom.frame);
    expect(activePass.draw).toHaveBeenCalledTimes(2);

    ctx.textures.release(WATER_MAELSTROM_TEXTURE_ID);
    registry.remove(WATER_MAELSTROM_TEXTURE_ID);

    layer.update(nearMaelstrom.frame, nearMaelstrom.budget);
    const evictedFloats = new Float32Array(rig.writeBuffer.mock.calls[2]?.[2] as ArrayBuffer);
    expect(evictedFloats[26]).toBe(8.5);
    expect(evictedFloats[30]).toBe(0);

    const fallbackPass = createPassContext("opaque");
    layer.encode(fallbackPass.pass, nearMaelstrom.frame);
    expect(fallbackPass.draw).toHaveBeenCalledTimes(1);

    layer.dispose();
  });

  it("keeps procedural fallback when maelstrom.png decode fails or returns an invalid payload shape", async () => {
    const rig = createFakeGpu();
    const { scheduler, requests } = createFakeScheduler();
    const requestFrame = vi.fn();
    const { ctx, registry, drainAllUploads } = createTestContext(rig, scheduler, requestFrame);

    const layer = createWaterLayer({
      assetVersion: 21,
      coastLoader: () => Promise.resolve(null),
    });
    await layer.init(ctx);
    await Promise.resolve();

    requests[1]?.onResult({ ok: false, error: new EngineError("worker-failed", "decode failed") });
    requests[1]?.onResult({
      ok: true,
      payload: { width: 4, height: 4, data: new Uint8Array(12) },
      durationMs: 1,
    });
    requests[1]?.onResult({ ok: true, payload: "invalid-shape", durationMs: 1 });
    drainAllUploads();

    expect(registry.get(WATER_MAELSTROM_TEXTURE_ID)).toBeUndefined();
    expect(rig.pipelines).toHaveLength(1);

    const { frame, budget } = createTestFrame({
      timeSeconds: 2.0,
      centerX: 65.5 * (1600 / 3),
      centerY: 63.0 * (1600 / 3),
      zoom: 4,
    });
    layer.update(frame, budget);
    const uniformFloats = new Float32Array(rig.writeBuffer.mock.calls[0]?.[2] as ArrayBuffer);
    expect(uniformFloats[26]).toBe(8.5);
    expect(uniformFloats[30]).toBe(0);

    const opaquePass = createPassContext("opaque");
    layer.encode(opaquePass.pass, frame);
    expect(opaquePass.draw).toHaveBeenCalledTimes(1);

    layer.dispose();
  });
});
