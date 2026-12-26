import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { CpuBudget } from "../../budget/cpu-budget.js";
import { resolveFrameBudgets } from "../../budget/frame-budgets.js";
import { UploadByteBudget } from "../../budget/upload-budget.js";
import { createCamera } from "../../camera/index.js";
import { AnimationRegistry } from "../../clock/animation-registry.js";
import { EngineClock } from "../../clock/engine-clock.js";
import type { FrameBudgetView } from "../../core/budgets.js";
import type { FrameInfo, LayerContext, LayerPassContext, PassPhase } from "../../core/layer.js";
import type { Logger } from "../../core/logger.js";
import type { BufferDescriptor, BufferPool, TextureDescriptor, TexturePool } from "../../core/resources.js";
import type { ScheduleRequest, Scheduler } from "../../core/scheduler.js";
import type { BuildingsIndex } from "../../formats/index-json.js";
import type { Wmb2Mesh } from "../../formats/wmb2.js";
import { createRegistry } from "../../resources/registry.js";
import { createUploadQueue } from "../../resources/upload-queue.js";
import { DEFAULT_VRAM_BUDGET_MB } from "../../resources/vram-lru.js";
import { createTilePlanner } from "../../tiles/index.js";
import { CELL_SIZE_YARDS, WORLD_EXTENT_YARDS } from "../../tiles/world-grid.js";
import { BUILDING_WHITE_STANDIN_ID } from "./adapter.js";
import { createBuildingsLayer } from "./layer.js";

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
  GPUShaderStage: {
    VERTEX: 0x1,
    FRAGMENT: 0x2,
    COMPUTE: 0x4,
  },
} as const;

const savedGlobals = new Map<string, unknown>();

/**
 * Creates a silent logger satisfying {@link Logger}.
 *
 * @returns Silent logger instance.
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
 * Creates a fake WebGPU device and real {@link createRegistry}(DEFAULT_VRAM_BUDGET_MB) test harness.
 *
 * @param compressedFormat - Simulated device compressed texture format, or `null` for RGBA8 fallback.
 * @returns Context, spies, and helpers.
 */
function createTestHarness(compressedFormat: GPUTextureFormat | null = "bc7-rgba-unorm"): {
  readonly ctx: LayerContext;
  readonly requests: ScheduleRequest[];
  readonly writeBuffer: ReturnType<typeof vi.fn>;
  readonly writeTexture: ReturnType<typeof vi.fn>;
  readonly createRenderPipeline: ReturnType<typeof vi.fn>;
  readonly requestFrame: ReturnType<typeof vi.fn>;
  readonly drainUploads: () => void;
} {
  const writeBuffer = vi.fn();
  const writeTexture = vi.fn();
  const copyExternalImageToTexture = vi.fn();
  const createRenderPipeline = vi.fn(() => ({}) as unknown as GPURenderPipeline);

  const device = {
    createTexture: vi.fn((desc: GPUTextureDescriptor) => {
      return {
        label: desc.label,
        destroy: vi.fn(),
        createView: vi.fn(() => ({})),
      } as unknown as GPUTexture;
    }),
    createBuffer: vi.fn(() => ({ destroy: vi.fn() }) as unknown as GPUBuffer),
    createSampler: vi.fn(() => ({}) as unknown as GPUSampler),
    createBindGroupLayout: vi.fn(() => ({}) as unknown as GPUBindGroupLayout),
    createPipelineLayout: vi.fn(() => ({}) as unknown as GPUPipelineLayout),
    createShaderModule: vi.fn(() => ({}) as unknown as GPUShaderModule),
    createRenderPipeline,
    createBindGroup: vi.fn(() => ({}) as unknown as GPUBindGroup),
    pushErrorScope: vi.fn(),
    popErrorScope: vi.fn(() => Promise.resolve(null)),
    queue: {
      writeBuffer,
      writeTexture,
      copyExternalImageToTexture,
    },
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
      const tex = textureMap.get(id);
      if (tex !== undefined) {
        tex.destroy();
        textureMap.delete(id);
      }
    },
    discardAll(): void {
      for (const tex of textureMap.values()) {
        tex.destroy();
      }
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
      const buf = bufferMap.get(id);
      if (buf !== undefined) {
        buf.destroy();
        bufferMap.delete(id);
      }
    },
    discardAll(): void {
      for (const buf of bufferMap.values()) {
        buf.destroy();
      }
      bufferMap.clear();
    },
  };

  const logger = createSilentLogger();
  const registry = createRegistry({
    budgetsMb: DEFAULT_VRAM_BUDGET_MB,
    logger,
    onEvict: (desc) => {
      if (desc.kind === "texture") {
        textures.release(desc.id);
      } else {
        buffers.release(desc.id);
      }
    },
  });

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

  const uploads = createUploadQueue(() => undefined);
  const budgets = resolveFrameBudgets();
  const requestFrame = vi.fn();
  const clock = new EngineClock();

  const ctx: LayerContext = {
    gpu: device,
    capabilities: {
      adapter: { vendor: "test", architecture: "test", device: "test", description: "test" },
      enabledFeatures: compressedFormat === "bc7-rgba-unorm" ? ["texture-compression-bc"] : [],
      compressedFamily: compressedFormat === "bc7-rgba-unorm" ? "bc" : "none",
      textureFormat: compressedFormat ?? "rgba8unorm",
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
    clock,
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

  const drainUploads = (): void => {
    while (uploads.pending > 0) {
      uploads.drain({
        upload: new UploadByteBudget({ uploadBytesPerFrame: 1024 * 1024 * 64 }),
        cpu: new CpuBudget({ budgets: { cpuMsPerFrame: 1000 }, now: () => 0 }),
      });
    }
  };

  return { ctx, requests, writeBuffer, writeTexture, createRenderPipeline, requestFrame, drainUploads };
}

/**
 * Builds a test {@link FrameInfo} centred on cell `(64, 64)`.
 *
 * @param zoom - Camera zoom level.
 * @param pitchDeg - Camera pitch in degrees.
 * @returns Constructed frame info.
 */
function makeFrame(zoom: number, pitchDeg: number): FrameInfo {
  const camera = createCamera({
    viewport: { widthPx: 1280, heightPx: 720 },
    initial: {
      centerX: 64.5 * CELL_SIZE_YARDS,
      centerY: 64.5 * CELL_SIZE_YARDS,
      zoom,
      pitchDeg,
    },
    now: () => 1,
    durationSec: (ms) => ms / 1000,
    wake: () => undefined,
  });
  return {
    index: 1,
    timeSeconds: 1,
    deltaSeconds: 0.016,
    viewportWidth: 1280,
    viewportHeight: 720,
    camera,
    reducedMotion: false,
  };
}

/**
 * Creates a fake render pass encoder capturing draw calls.
 *
 * @param phase - Render phase.
 * @returns Pass context and draw spies.
 */
function makePass(phase: PassPhase): {
  readonly pass: LayerPassContext;
  readonly draw: ReturnType<typeof vi.fn>;
  readonly drawIndexed: ReturnType<typeof vi.fn>;
} {
  const draw = vi.fn();
  const drawIndexed = vi.fn();
  const renderPass =
    phase === "compute"
      ? null
      : ({
          setPipeline: vi.fn(),
          setBindGroup: vi.fn(),
          setVertexBuffer: vi.fn(),
          setIndexBuffer: vi.fn(),
          draw,
          drawIndexed,
        } as unknown as GPURenderPassEncoder);

  return {
    pass: {
      phase,
      encoder: {} as unknown as GPUCommandEncoder,
      renderPass,
      computePass: null,
      colorFormat: "bgra8unorm",
      depthFormat: "depth32float",
    },
    draw,
    drawIndexed,
  };
}

/**
 * Builds a synthetic decoded WMB2 v3 mesh with one opaque textured batch and one foliage batch.
 *
 * @returns Decoded mesh.
 */
function makeSampleMesh(): Wmb2Mesh {
  const x0 = (64.25 * CELL_SIZE_YARDS) / WORLD_EXTENT_YARDS;
  const y0 = (64.25 * CELL_SIZE_YARDS) / WORLD_EXTENT_YARDS;
  return {
    version: 3,
    vertexCount: 3,
    batches: [
      { textureFdid: 4242, foliage: false, firstVertex: 0, vertexCount: 3, firstIndex: 0, indexCount: 3 },
      { textureFdid: 9999, foliage: true, firstVertex: 0, vertexCount: 3, firstIndex: 0, indexCount: 3 },
    ],
    positions: new Float32Array([x0, y0, 10, x0 + 0.001, y0, 10, x0, y0 + 0.001, 20]),
    uvs: new Float32Array([0, 0, 1, 0, 0, 1]),
    normals: new Float32Array([0, 0, 1, 0, 0, 1, 0, 0, 1]),
    colors: new Uint8Array([200, 180, 160, 200, 180, 160, 200, 180, 160]),
    indices: new Uint32Array([0, 1, 2]),
    usesKtx2Textures: true,
  };
}

const TEST_BUDGET_VIEW: FrameBudgetView = {
  uploadBytesRemaining: 2 * 1024 * 1024,
  cpuMsRemaining: 4,
  pendingUploads: 0,
};

describe("BuildingsLayer contract", () => {
  beforeAll(() => {
    for (const [key, value] of Object.entries(WEBGPU_CONSTANTS)) {
      savedGlobals.set(key, (globalThis as Record<string, unknown>)[key]);
      (globalThis as Record<string, unknown>)[key] = value;
    }
  });

  afterAll(() => {
    for (const [key, value] of savedGlobals.entries()) {
      if (value === undefined) {
        Reflect.deleteProperty(globalThis, key);
      } else {
        (globalThis as Record<string, unknown>)[key] = value;
      }
    }
  });

  it("initialises against real createRegistry(DEFAULT_VRAM_BUDGET_MB), writes 1x1 white stand-in immediately, and enables cullMode back + reversed-Z", async () => {
    const harness = createTestHarness("bc7-rgba-unorm");
    const layer = createBuildingsLayer({ assetVersion: 100 });

    await layer.init(harness.ctx);

    // Stand-in 1x1 white texture written immediately in init() (0 Dawn lazy-clear warnings).
    expect(harness.ctx.registry.get(BUILDING_WHITE_STANDIN_ID)).toBeDefined();
    expect(harness.writeTexture).toHaveBeenCalledTimes(1);

    // Pipeline checks: cullMode back, reversed-Z depth32float greater-equal.
    expect(harness.createRenderPipeline).toHaveBeenCalledTimes(1);
    const pipelineDesc = harness.createRenderPipeline.mock.calls[0]?.[0] as GPURenderPipelineDescriptor;
    expect(pipelineDesc.primitive?.cullMode).toBe("back");
    expect(pipelineDesc.depthStencil?.depthCompare).toBe("greater-equal");
    expect(pipelineDesc.depthStencil?.depthWriteEnabled).toBe(true);

    // Requests /tiles/3d/index.json immediately.
    expect(harness.requests).toHaveLength(1);
    expect(harness.requests[0]?.job).toMatchObject({ kind: "json", index: "buildings-index" });

    layer.dispose();
  });

  it("streams WMB2 tiles and textures, skips foliage batches, renders in opaque phase in 2D and 2.5D, and reports idle when stationary", async () => {
    const harness = createTestHarness("bc7-rgba-unorm");
    const layer = createBuildingsLayer({ assetVersion: 100 });
    await layer.init(harness.ctx);

    // Deliver buildings index.
    const indexPayload: BuildingsIndex = {
      version: 2,
      tiles: [{ wx: 64, wy: 64, file: "64_64.wmb", triangles: 2, bytes: 256 }],
    };
    harness.requests[0]?.onResult({ ok: true, payload: indexPayload, durationMs: 1 });
    expect(layer.indexLoaded).toBe(true);
    expect(harness.requestFrame).toHaveBeenCalled();

    // Below zoom 5.5 -> silhouette tier skips detailed draws and stays idle.
    const lowZoom = layer.update(makeFrame(4.5, 45), TEST_BUDGET_VIEW);
    expect(lowZoom).toEqual({ needsFrame: false, activeAnimation: false });
    expect(harness.requests).toHaveLength(1);

    // At zoom 8.0 -> requests tile 64_64.wmb.
    const frame25d = makeFrame(8.0, 45);
    const act1 = layer.update(frame25d, TEST_BUDGET_VIEW);
    expect(act1).toEqual({ needsFrame: false, activeAnimation: false });
    expect(harness.requests).toHaveLength(2);
    expect(harness.requests[1]?.job).toMatchObject({ kind: "wmb2", url: "/tiles/3d/64_64.wmb" });

    // Deliver WMB2 v3 mesh (1 opaque batch + 1 foliage batch).
    harness.requests[1]?.onResult({ ok: true, payload: makeSampleMesh(), durationMs: 2 });

    // Next update commits 1 non-foliage draw (foliage batch skipped) and requests texture 4242.ktx2.
    const act2 = layer.update(frame25d, TEST_BUDGET_VIEW);
    expect(act2).toEqual({ needsFrame: false, activeAnimation: false });
    expect(harness.requests).toHaveLength(3);
    expect(harness.requests[2]?.job).toMatchObject({ kind: "ktx2", url: "/tiles/3d/tex/4242.ktx2" });

    // Direct queue.writeBuffer used for per-frame uniforms.
    expect(harness.writeBuffer).toHaveBeenCalled();

    // Encodes only in opaque phase (both 2.5D and 2D).
    const transparentPass = makePass("transparent");
    layer.encode(transparentPass.pass, frame25d);
    expect(transparentPass.drawIndexed).not.toHaveBeenCalled();

    const opaquePass25d = makePass("opaque");
    layer.encode(opaquePass25d.pass, frame25d);
    expect(opaquePass25d.drawIndexed).toHaveBeenCalledTimes(1);

    // Renders in 2D as well!
    const frame2d = makeFrame(8.0, 0);
    expect(layer.update(frame2d, TEST_BUDGET_VIEW)).toEqual({ needsFrame: false, activeAnimation: false });
    const opaquePass2d = makePass("opaque");
    layer.encode(opaquePass2d.pass, frame2d);
    expect(opaquePass2d.drawIndexed).toHaveBeenCalledTimes(1);

    // Deliver KTX2 texture and drain upload queue.
    harness.requests[2]?.onResult({
      ok: true,
      payload: {
        width: 512,
        height: 512,
        layers: 1,
        levels: 1,
        images: [
          {
            level: 0,
            layer: 0,
            width: 512,
            height: 512,
            bytesPerRow: 2048,
            blockRows: 128,
            bytes: new Uint8Array(262144),
          },
        ],
      },
      durationMs: 1,
    });
    harness.drainUploads();
    expect(harness.writeTexture).toHaveBeenCalledTimes(2);

    // Stationary idle after everything is loaded -> 0 idle rAF frames.
    expect(layer.update(frame25d, TEST_BUDGET_VIEW)).toEqual({ needsFrame: false, activeAnimation: false });

    layer.dispose();
  });

  it("falls back from ktx2 to webp when running on rgba8unorm and ktx2 is missing", async () => {
    const harness = createTestHarness(null);
    const layer = createBuildingsLayer({ assetVersion: 100 });
    await layer.init(harness.ctx);

    harness.requests[0]?.onResult({
      ok: true,
      payload: { version: 2, tiles: [{ wx: 64, wy: 64, file: "64_64.wmb", triangles: 1, bytes: 128 }] },
      durationMs: 1,
    });

    const frame = makeFrame(8.0, 30);
    layer.update(frame, TEST_BUDGET_VIEW);
    harness.requests[1]?.onResult({ ok: true, payload: makeSampleMesh(), durationMs: 1 });
    layer.update(frame, TEST_BUDGET_VIEW);

    // First texture request is KTX2.
    expect(harness.requests[2]?.job).toMatchObject({ kind: "ktx2", url: "/tiles/3d/tex/4242.ktx2" });
    // Simulate 204 missing for KTX2 -> automatic fallback to WebP.
    harness.requests[2]?.onResult({ ok: true, payload: null, durationMs: 1 });
    expect(harness.requests).toHaveLength(4);
    expect(harness.requests[3]?.job).toMatchObject({ kind: "webp", url: "/tiles/3d/tex/4242.webp" });

    layer.dispose();
  });

  it("requests WebP directly for WMB2 v2 tiles without a KTX2 204 round-trip", async () => {
    const harness = createTestHarness("bc7-rgba-unorm");
    const layer = createBuildingsLayer({ assetVersion: 100 });
    await layer.init(harness.ctx);

    harness.requests[0]?.onResult({
      ok: true,
      payload: { version: 2, tiles: [{ wx: 64, wy: 64, file: "64_64.wmb", triangles: 1, bytes: 128 }] },
      durationMs: 1,
    });

    const frame = makeFrame(8.0, 30);
    layer.update(frame, TEST_BUDGET_VIEW);

    const x0 = (64.25 * CELL_SIZE_YARDS) / WORLD_EXTENT_YARDS;
    const y0 = (64.25 * CELL_SIZE_YARDS) / WORLD_EXTENT_YARDS;
    const v2Mesh: Wmb2Mesh = {
      version: 2,
      vertexCount: 3,
      batches: [{ textureFdid: 5151, foliage: false, firstVertex: 0, vertexCount: 3 }],
      positions: new Float32Array([x0, y0, 10, x0 + 0.001, y0, 10, x0, y0 + 0.001, 20]),
      uvs: new Float32Array([0, 0, 1, 0, 0, 1]),
      normals: new Float32Array([0, 0, 1, 0, 0, 1, 0, 0, 1]),
      colors: new Uint8Array([200, 180, 160, 200, 180, 160, 200, 180, 160]),
    };

    harness.requests[1]?.onResult({ ok: true, payload: v2Mesh, durationMs: 1 });
    layer.update(frame, TEST_BUDGET_VIEW);

    expect(harness.requests).toHaveLength(3);
    expect(harness.requests[2]?.job).toMatchObject({ kind: "webp", url: "/tiles/3d/tex/5151.webp" });

    layer.dispose();
  });

  it("requests WebP directly for WMB2 v3 tiles when usesKtx2Textures is false", async () => {
    const harness = createTestHarness("bc7-rgba-unorm");
    const layer = createBuildingsLayer({ assetVersion: 100 });
    await layer.init(harness.ctx);

    harness.requests[0]?.onResult({
      ok: true,
      payload: { version: 2, tiles: [{ wx: 64, wy: 64, file: "64_64.wmb", triangles: 1, bytes: 128 }] },
      durationMs: 1,
    });

    const frame = makeFrame(8.0, 30);
    layer.update(frame, TEST_BUDGET_VIEW);

    const v3WebpMesh: Wmb2Mesh = {
      ...makeSampleMesh(),
      usesKtx2Textures: false,
    };
    harness.requests[1]?.onResult({ ok: true, payload: v3WebpMesh, durationMs: 1 });
    layer.update(frame, TEST_BUDGET_VIEW);

    expect(harness.requests).toHaveLength(3);
    expect(harness.requests[2]?.job).toMatchObject({ kind: "webp", url: "/tiles/3d/tex/4242.webp" });

    layer.dispose();
  });

  it("lazily creates the depth-only debug pipeline on demand and records depth draws with writeMask 0", async () => {
    const harness = createTestHarness("rgba8unorm");
    const layer = createBuildingsLayer({ assetVersion: 100 });
    await layer.init(harness.ctx);

    harness.requests[0]?.onResult({
      ok: true,
      payload: { version: 2, tiles: [{ wx: 64, wy: 64, file: "64_64.wmb", triangles: 1, bytes: 128 }] },
      durationMs: 1,
    });

    const frame = makeFrame(8.0, 30);
    layer.update(frame, TEST_BUDGET_VIEW);
    harness.requests[1]?.onResult({ ok: true, payload: makeSampleMesh(), durationMs: 1 });
    layer.update(frame, TEST_BUDGET_VIEW);

    const callsBefore = harness.createRenderPipeline.mock.calls.length;
    const setPipeline = vi.fn();
    const setVertexBuffer = vi.fn();
    const setIndexBuffer = vi.fn();
    const setBindGroup = vi.fn();
    const drawIndexed = vi.fn();
    const renderPass = {
      setPipeline,
      setVertexBuffer,
      setIndexBuffer,
      setBindGroup,
      drawIndexed,
      draw: vi.fn(),
    } as unknown as GPURenderPassEncoder;

    layer.depthSource.encodeDebugDepth(renderPass, "r8uint", "depth32float");
    expect(harness.createRenderPipeline.mock.calls.length).toBe(callsBefore + 1);
    const debugPipeline = harness.createRenderPipeline.mock.calls.at(-1)?.[0] as
      GPURenderPipelineDescriptor | undefined;
    expect(debugPipeline?.label).toBe("buildings-debug-depth-pipeline");
    expect(debugPipeline?.fragment?.entryPoint).toBe("fs_depth_only");
    expect(debugPipeline?.fragment?.targets).toEqual([{ format: "r8uint", writeMask: 0 }]);
    expect(debugPipeline?.depthStencil).toEqual({
      format: "depth32float",
      depthWriteEnabled: true,
      depthCompare: "greater-equal",
    });
    expect(setPipeline).toHaveBeenCalledTimes(1);
    expect(drawIndexed).toHaveBeenCalledTimes(1);

    // Second call reuses the cached debug depth pipeline.
    layer.depthSource.encodeDebugDepth(renderPass, "r8uint", "depth32float");
    expect(harness.createRenderPipeline.mock.calls.length).toBe(callsBefore + 1);

    layer.dispose();
  });

  it("disposes safely even before init", () => {
    const layer = createBuildingsLayer({ assetVersion: 1 });
    expect(() => {
      layer.dispose();
    }).not.toThrow();
    expect(() => createBuildingsLayer({ assetVersion: 1, textureVramBudgetMb: 0 })).toThrow(RangeError);
    expect(() => createBuildingsLayer({ assetVersion: 1, heightRangeYards: { min: 100, max: 50 } })).toThrow(
      RangeError,
    );
  });
});
