/**
 * Walkability GPU adapter: owns the class texture array (`TexturePool.allocate`), the 128 x 128 `r16uint` lookup
 * texture, the 56 MiB surface arena buffer, the frame/style uniform buffer, the cell-origin and link instance
 * buffers, the shared terrain LOD grid buffers, the drape/surface/link pipelines, and (only when `debugClassTarget`
 * is enabled) the viewport-size `r8uint` debug class target and 256-byte staging buffer.
 */

import screenLineSource from "../../camera/screen-line.wgsl?raw";
import type { LayerContext, LayerPassContext } from "../../core/layer.js";
import type { OpaqueDepthSource } from "../../core/opaque-depth.js";
import type { BufferDescriptor, ResourceDescriptor, TextureDescriptor } from "../../core/resources.js";
import type { TerrainSurfaceSource } from "../../core/terrain-surface.js";
import { type DrapeDepthMode, drapeDepthState } from "../../tiles/overlay-variants.js";
import {
  TERRAIN_LOD_QUADS,
  type TerrainLodPack,
  type TerrainLodSlice,
  buildTerrainLodPack,
} from "../../tiles/terrain-grid.js";
import surfaceSource from "../../tiles/terrain-surface.wgsl?raw";
import {
  WALK_CLASS_SLOT_BYTES,
  WALK_CLASS_TILE_TEXELS,
  WALK_LINK_INSTANCE_BYTES,
  WALK_LOOKUP_NOT_RESIDENT,
  WALK_LOOKUP_SIZE,
  WALK_SURFACE_ARENA_BYTES,
  WALK_SURFACE_VERTEX_BYTES,
  buildClassStyleTable,
} from "./planner.js";
import walkabilitySource from "./walkability.wgsl?raw";

/** Combined WGSL source: shared terrain surface functions, screen-space line helpers, and walkability passes. */
export const WALKABILITY_SHADER_SOURCE = `${surfaceSource}\n${screenLineSource}\n${walkabilitySource}`;

/** Resource id of the `512 x 512 x slotCount` `r8uint` class texture array. */
export const WALK_CLASS_TEXTURE_ID = "walkability/class-array";

/** Resource id of the `128 x 128` `r16uint` world-cell lookup texture. */
export const WALK_LOOKUP_TEXTURE_ID = "walkability/lookup";

/** Resource id of the 56 MiB surface vertex/index arena buffer. */
export const WALK_ARENA_BUFFER_ID = "walkability/surface-arena";

/** Resource id of the frame and class-style uniform buffer. */
export const WALK_FRAME_UNIFORM_ID = "walkability/frame-uniform";

/** Resource id of the per-slot RTC cell-origin storage buffer. */
export const WALK_CELL_ORIGINS_ID = "walkability/cell-origins";

/** Resource id of the off-mesh link instance storage buffer. */
export const WALK_LINKS_BUFFER_ID = "walkability/links";

/** Resource id of the drape grid vertex buffer. */
export const WALK_GRID_VERTEX_ID = "walkability/grid-vertices";

/** Resource id of the drape grid index buffer. */
export const WALK_GRID_INDEX_ID = "walkability/grid-indices";

/** Resource id of the optional `r8uint` debug class target texture (`debugClassTarget: true` only). */
export const WALK_DEBUG_CLASS_TEXTURE_ID = "walkability/debug-class";

/** Resource id of the optional `depth32float` debug pass depth texture (`debugClassTarget: true` only). */
export const WALK_DEBUG_DEPTH_TEXTURE_ID = "walkability/debug-depth";

/** Resource id of the optional 256-byte debug readback staging buffer (`debugClassTarget: true` only). */
export const WALK_DEBUG_STAGING_BUFFER_ID = "walkability/debug-staging";

/** Floats in the header of `WalkFrameUniform` before the 32-entry style table (16 + 4 + 4 + 4 = 28 floats). */
export const WALK_FRAME_HEADER_FLOATS = 28;

/** Total floats in `WalkFrameUniform` (`28 + 32 * 8 = 284` floats = 1136 bytes). */
export const WALK_FRAME_UNIFORM_FLOATS = WALK_FRAME_HEADER_FLOATS + 32 * 8;

/** Byte size of `WalkFrameUniform` (`1136` bytes, 16-byte aligned). */
export const WALK_FRAME_UNIFORM_BYTES = WALK_FRAME_UNIFORM_FLOATS * 4;

/** Maximum off-mesh links stored in the link instance buffer (4096 * 32 B = 128 KiB). */
export const MAX_WALK_LINKS = 4096;

/** Vertices drawn per link instance (8 arc segments * 6 + 2 end discs * 6 = 60). */
export const WALK_LINK_VERTICES_PER_INSTANCE = 60;

/** Byte stride of one terrain tile record in `TerrainSurfaceSource.frameBuffer`. */
const TERRAIN_RECORD_BYTES = 48;

/** Byte stride of one drape grid vertex (`vec3<f32>`). */
const GRID_VERTEX_BYTES = 12;

/** Byte size of the debug readback staging buffer (WebGPU `bytesPerRow` minimum is 256). */
const DEBUG_STAGING_BYTES = 256;

/** Standard alpha blending state used by drape, surface triangles, and links. */
const ALPHA_BLEND: GPUBlendState = {
  color: { srcFactor: "src-alpha", dstFactor: "one-minus-src-alpha", operation: "add" },
  alpha: { srcFactor: "one", dstFactor: "one-minus-src-alpha", operation: "add" },
};

/** One cell's surface draw geometry inside the 56 MiB arena. */
export interface SurfaceDrawEntry {
  /** Index into the `cell_origins` storage buffer (the cell's class slot). */
  readonly slotIndex: number;
  /** Byte offset of the vertex data in the arena. */
  readonly vertexOffsetBytes: number;
  /** Byte length of the vertex data. */
  readonly vertexBytes: number;
  /** Byte offset of the `u32` index data in the arena. */
  readonly indexOffsetBytes: number;
  /** Number of `u32` indices to draw. */
  readonly indexCount: number;
}

/**
 * GPU adapter for the walkability overlay layer.
 */
export class WalkabilityGpu {
  /** Render pipeline for the terrain raster drape. */
  private drapePipeline: GPURenderPipeline | undefined;
  /** Render pipeline for 2.5D surface triangles (`greater-equal`). */
  private surface25dPipeline: GPURenderPipeline | undefined;
  /** Render pipeline for 2D surface triangles (`always`). */
  private surface2dPipeline: GPURenderPipeline | undefined;
  /** Render pipeline for off-mesh link arcs and end discs. */
  private linkPipeline: GPURenderPipeline | undefined;
  /** Optional debug drape pipeline (`r8uint` class code target). */
  private drapeDebugPipeline: GPURenderPipeline | undefined;
  /** Optional debug 2.5D surface pipeline (`r8uint` class code target). */
  private surface25dDebugPipeline: GPURenderPipeline | undefined;
  /** Optional debug 2D surface pipeline (`r8uint` class code target). */
  private surface2dDebugPipeline: GPURenderPipeline | undefined;
  /** Group 0 bind group layout (uniform, DEM, lookup, class array). */
  private group0Layout: GPUBindGroupLayout | undefined;
  /** Group 1 bind group layout (cell origins, links). */
  private group1Layout: GPUBindGroupLayout | undefined;
  /** Cached group 0 bind group tied to the current DEM view + sampler. */
  private group0: GPUBindGroup | undefined;
  /** DEM objects that `group0` was created for. */
  private boundDem: { readonly view: GPUTextureView; readonly sampler: GPUSampler } | undefined;
  /** Cached group 1 bind group. */
  private group1: GPUBindGroup | undefined;
  /** LOD slices of the drape grid pack. */
  private lodSlices: readonly [TerrainLodSlice, TerrainLodSlice, TerrainLodSlice] | undefined;
  /** Scratch array holding the 1136-byte uniform (header + 32-entry style table). */
  private readonly frameScratch = new Float32Array(WALK_FRAME_UNIFORM_FLOATS);
  /** Whether the initial uniform (including style table) has been written. */
  private uniformWritten = false;
  /** Scratch array for the 128 x 128 `r16uint` lookup table. */
  private readonly lookupScratch = new Uint16Array(WALK_LOOKUP_SIZE * WALK_LOOKUP_SIZE);
  /** Whether the full lookup texture has been written at least once before binding. */
  private lookupInitialized = false;
  /** Optional viewport-size `r8uint` debug class texture. */
  private debugClassTexture: GPUTexture | undefined;
  /** Optional viewport-size `depth32float` debug depth texture paired with {@link debugClassTexture}. */
  private debugDepthTexture: GPUTexture | undefined;
  /** Dimensions of `debugClassTexture`. */
  private debugWidth = 0;
  private debugHeight = 0;
  /** Optional 256-byte `COPY_DST | MAP_READ` staging buffer for `debugClassAt`. */
  private debugStagingBuffer: GPUBuffer | undefined;
  /** Owned resource IDs registered in `ctx.registry`. */
  private readonly ownedIds: string[] = [];
  /** Drape depth mode for this adapter. */
  readonly drapeDepthMode: DrapeDepthMode;
  /** Lift in yards from `drapeDepthState(drapeDepthMode)`. */
  readonly drapeLiftYd: number;
  /** Whether the debug class target is enabled. */
  readonly debugClassTarget: boolean;

  /**
   * Creates the GPU adapter. Call {@link WalkabilityGpu.build} before use.
   *
   * @param ctx - Layer context.
   * @param slotCount - Number of layers in the `512 x 512` `r8uint` class texture array.
   * @param drapeDepthMode - Depth comparison variant (`"equal"` or `"lift"`).
   * @param debugClassTarget - Whether to allocate the debug `r8uint` target and readback staging buffer.
   */
  constructor(
    private readonly ctx: LayerContext,
    readonly slotCount: number,
    drapeDepthMode: DrapeDepthMode,
    debugClassTarget: boolean,
  ) {
    this.drapeDepthMode = drapeDepthMode;
    this.drapeLiftYd = drapeDepthState(drapeDepthMode).liftYd;
    this.debugClassTarget = debugClassTarget;
    this.lookupScratch.fill(WALK_LOOKUP_NOT_RESIDENT);
    this.frameScratch.set(buildClassStyleTable(), WALK_FRAME_HEADER_FLOATS);
  }

  /**
   * Registers and allocates all walkability GPU resources and builds the drape, surface, and link pipelines.
   * The class texture array is allocated via `TexturePool.allocate` (single-encoder GPU zero-clear, no CPU zero-fill).
   * The lookup texture is written in full before its first bind.
   *
   * @throws {Error} When the VRAM registry rejects a descriptor.
   */
  build(): void {
    const { ctx } = this;
    const gpu = ctx.gpu;
    const pack: TerrainLodPack = buildTerrainLodPack();
    this.lodSlices = pack.lods;

    const classDesc: TextureDescriptor = {
      kind: "texture",
      id: WALK_CLASS_TEXTURE_ID,
      class: "walkability",
      sourceUrl: "walkability/class-array",
      version: 0,
      bytes: this.slotCount * WALK_CLASS_SLOT_BYTES,
      width: WALK_CLASS_TILE_TEXELS,
      height: WALK_CLASS_TILE_TEXELS,
      layers: this.slotCount,
      mipLevelCount: 1,
      format: "r8uint",
    };
    this.register(classDesc);
    ctx.textures.allocate(classDesc);

    const lookupBytes = WALK_LOOKUP_SIZE * WALK_LOOKUP_SIZE * 2;
    const lookupDesc: TextureDescriptor = {
      kind: "texture",
      id: WALK_LOOKUP_TEXTURE_ID,
      class: "walkability",
      sourceUrl: "walkability/lookup",
      version: 0,
      bytes: lookupBytes,
      width: WALK_LOOKUP_SIZE,
      height: WALK_LOOKUP_SIZE,
      layers: 1,
      mipLevelCount: 1,
      format: "r16uint",
    };
    this.register(lookupDesc);
    const lookupTex = ctx.textures.allocate(lookupDesc);
    gpu.queue.writeTexture(
      { texture: lookupTex, mipLevel: 0, origin: { x: 0, y: 0, z: 0 } },
      this.lookupScratch.buffer,
      { offset: this.lookupScratch.byteOffset, bytesPerRow: WALK_LOOKUP_SIZE * 2, rowsPerImage: WALK_LOOKUP_SIZE },
      { width: WALK_LOOKUP_SIZE, height: WALK_LOOKUP_SIZE, depthOrArrayLayers: 1 },
    );
    this.lookupInitialized = true;

    const arenaDesc: BufferDescriptor = {
      kind: "buffer",
      id: WALK_ARENA_BUFFER_ID,
      class: "walkability",
      sourceUrl: "walkability/surface-arena",
      version: 0,
      bytes: WALK_SURFACE_ARENA_BYTES,
      size: WALK_SURFACE_ARENA_BYTES,
      usage: GPUBufferUsage.VERTEX | GPUBufferUsage.INDEX | GPUBufferUsage.COPY_DST,
    };
    this.register(arenaDesc);
    ctx.buffers.allocate(arenaDesc);

    const uniformDesc: BufferDescriptor = {
      kind: "buffer",
      id: WALK_FRAME_UNIFORM_ID,
      class: "walkability",
      sourceUrl: "walkability/frame-uniform",
      version: 0,
      bytes: WALK_FRAME_UNIFORM_BYTES,
      size: WALK_FRAME_UNIFORM_BYTES,
      usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
    };
    this.register(uniformDesc);
    const uniformBuf = ctx.buffers.allocate(uniformDesc);
    gpu.queue.writeBuffer(
      uniformBuf,
      0,
      this.frameScratch.buffer,
      this.frameScratch.byteOffset,
      WALK_FRAME_UNIFORM_BYTES,
    );
    this.uniformWritten = true;

    const originsBytes = Math.max(16, this.slotCount * 16);
    const originsDesc: BufferDescriptor = {
      kind: "buffer",
      id: WALK_CELL_ORIGINS_ID,
      class: "walkability",
      sourceUrl: "walkability/cell-origins",
      version: 0,
      bytes: originsBytes,
      size: originsBytes,
      usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST,
    };
    this.register(originsDesc);
    const originsBuf = ctx.buffers.allocate(originsDesc);

    const linksBytes = MAX_WALK_LINKS * WALK_LINK_INSTANCE_BYTES;
    const linksDesc: BufferDescriptor = {
      kind: "buffer",
      id: WALK_LINKS_BUFFER_ID,
      class: "walkability",
      sourceUrl: "walkability/links",
      version: 0,
      bytes: linksBytes,
      size: linksBytes,
      usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST,
    };
    this.register(linksDesc);
    const linksBuf = ctx.buffers.allocate(linksDesc);

    const gridVtxDesc: BufferDescriptor = {
      kind: "buffer",
      id: WALK_GRID_VERTEX_ID,
      class: "walkability",
      sourceUrl: "walkability/grid-vertices",
      version: 0,
      bytes: pack.vertices.byteLength,
      size: pack.vertices.byteLength,
      usage: GPUBufferUsage.VERTEX | GPUBufferUsage.COPY_DST,
    };
    this.register(gridVtxDesc);
    const gridVtxBuf = ctx.buffers.allocate(gridVtxDesc);
    gpu.queue.writeBuffer(gridVtxBuf, 0, pack.vertices.buffer, pack.vertices.byteOffset, pack.vertices.byteLength);

    const gridIdxDesc: BufferDescriptor = {
      kind: "buffer",
      id: WALK_GRID_INDEX_ID,
      class: "walkability",
      sourceUrl: "walkability/grid-indices",
      version: 0,
      bytes: pack.indices.byteLength,
      size: pack.indices.byteLength,
      usage: GPUBufferUsage.INDEX | GPUBufferUsage.COPY_DST,
    };
    this.register(gridIdxDesc);
    const gridIdxBuf = ctx.buffers.allocate(gridIdxDesc);
    gpu.queue.writeBuffer(gridIdxBuf, 0, pack.indices.buffer, pack.indices.byteOffset, pack.indices.byteLength);

    this.group0Layout = gpu.createBindGroupLayout({
      label: "walkability-group0-layout",
      entries: [
        { binding: 0, visibility: GPUShaderStage.VERTEX | GPUShaderStage.FRAGMENT, buffer: { type: "uniform" } },
        { binding: 1, visibility: GPUShaderStage.VERTEX, sampler: { type: "non-filtering" } },
        {
          binding: 2,
          visibility: GPUShaderStage.VERTEX,
          texture: { sampleType: "float", viewDimension: "2d-array" },
        },
        {
          binding: 3,
          visibility: GPUShaderStage.FRAGMENT,
          texture: { sampleType: "uint", viewDimension: "2d" },
        },
        {
          binding: 4,
          visibility: GPUShaderStage.FRAGMENT,
          texture: { sampleType: "uint", viewDimension: "2d-array" },
        },
      ],
    });

    this.group1Layout = gpu.createBindGroupLayout({
      label: "walkability-group1-layout",
      entries: [
        { binding: 0, visibility: GPUShaderStage.VERTEX, buffer: { type: "read-only-storage" } },
        { binding: 1, visibility: GPUShaderStage.VERTEX, buffer: { type: "read-only-storage" } },
      ],
    });

    this.group1 = gpu.createBindGroup({
      label: "walkability-group1",
      layout: this.group1Layout,
      entries: [
        { binding: 0, resource: { buffer: originsBuf } },
        { binding: 1, resource: { buffer: linksBuf } },
      ],
    });

    const pipelineLayout = gpu.createPipelineLayout({
      label: "walkability-pipeline-layout",
      bindGroupLayouts: [this.group0Layout, this.group1Layout],
    });

    const module = gpu.createShaderModule({ label: "walkability-shader", code: WALKABILITY_SHADER_SOURCE });
    const depth = drapeDepthState(this.drapeDepthMode);

    gpu.pushErrorScope("validation");
    this.drapePipeline = gpu.createRenderPipeline({
      label: `walkability-drape-${this.drapeDepthMode}`,
      layout: pipelineLayout,
      vertex: {
        module,
        entryPoint: "vs_drape",
        buffers: [
          {
            arrayStride: GRID_VERTEX_BYTES,
            stepMode: "vertex",
            attributes: [{ shaderLocation: 0, offset: 0, format: "float32x3" }],
          },
          {
            arrayStride: TERRAIN_RECORD_BYTES,
            stepMode: "instance",
            attributes: [
              { shaderLocation: 1, offset: 0, format: "float32x4" },
              { shaderLocation: 2, offset: 16, format: "float32x4" },
              { shaderLocation: 3, offset: 32, format: "float32x4" },
            ],
          },
        ],
      },
      fragment: {
        module,
        entryPoint: "fs_drape",
        targets: [{ format: ctx.canvasFormat, blend: ALPHA_BLEND }],
      },
      primitive: { topology: "triangle-list", frontFace: "ccw", cullMode: "back" },
      depthStencil: {
        format: ctx.depthFormat,
        depthWriteEnabled: depth.depthWriteEnabled,
        depthCompare: depth.depthCompare,
      },
    });

    const surfaceVertexBuffers: GPUVertexBufferLayout[] = [
      {
        arrayStride: WALK_SURFACE_VERTEX_BYTES,
        stepMode: "vertex",
        attributes: [{ shaderLocation: 0, offset: 0, format: "float32x4" }],
      },
    ];

    this.surface25dPipeline = gpu.createRenderPipeline({
      label: "walkability-surface-25d",
      layout: pipelineLayout,
      vertex: { module, entryPoint: "vs_surface", buffers: surfaceVertexBuffers },
      fragment: {
        module,
        entryPoint: "fs_surface",
        targets: [{ format: ctx.canvasFormat, blend: ALPHA_BLEND }],
      },
      primitive: { topology: "triangle-list", frontFace: "ccw", cullMode: "none" },
      depthStencil: { format: ctx.depthFormat, depthWriteEnabled: false, depthCompare: "greater-equal" },
    });

    this.surface2dPipeline = gpu.createRenderPipeline({
      label: "walkability-surface-2d",
      layout: pipelineLayout,
      vertex: { module, entryPoint: "vs_surface", buffers: surfaceVertexBuffers },
      fragment: {
        module,
        entryPoint: "fs_surface",
        targets: [{ format: ctx.canvasFormat, blend: ALPHA_BLEND }],
      },
      primitive: { topology: "triangle-list", frontFace: "ccw", cullMode: "none" },
      depthStencil: { format: ctx.depthFormat, depthWriteEnabled: false, depthCompare: "always" },
    });

    this.linkPipeline = gpu.createRenderPipeline({
      label: "walkability-links",
      layout: pipelineLayout,
      vertex: { module, entryPoint: "vs_link" },
      fragment: {
        module,
        entryPoint: "fs_link",
        targets: [{ format: ctx.canvasFormat, blend: ALPHA_BLEND }],
      },
      primitive: { topology: "triangle-list", frontFace: "ccw", cullMode: "none" },
      depthStencil: { format: ctx.depthFormat, depthWriteEnabled: false, depthCompare: "greater-equal" },
    });

    if (this.debugClassTarget) {
      const debugTargets: GPUColorTargetState[] = [{ format: "r8uint" }];
      this.drapeDebugPipeline = gpu.createRenderPipeline({
        label: `walkability-drape-debug-${this.drapeDepthMode}`,
        layout: pipelineLayout,
        vertex: {
          module,
          entryPoint: "vs_drape",
          buffers: [
            {
              arrayStride: GRID_VERTEX_BYTES,
              stepMode: "vertex",
              attributes: [{ shaderLocation: 0, offset: 0, format: "float32x3" }],
            },
            {
              arrayStride: TERRAIN_RECORD_BYTES,
              stepMode: "instance",
              attributes: [
                { shaderLocation: 1, offset: 0, format: "float32x4" },
                { shaderLocation: 2, offset: 16, format: "float32x4" },
                { shaderLocation: 3, offset: 32, format: "float32x4" },
              ],
            },
          ],
        },
        fragment: { module, entryPoint: "fs_drape_debug", targets: debugTargets },
        primitive: { topology: "triangle-list", frontFace: "ccw", cullMode: "back" },
        depthStencil: {
          format: ctx.depthFormat,
          depthWriteEnabled: true,
          depthCompare: "greater-equal",
        },
      });
      this.surface25dDebugPipeline = gpu.createRenderPipeline({
        label: "walkability-surface-25d-debug",
        layout: pipelineLayout,
        vertex: { module, entryPoint: "vs_surface", buffers: surfaceVertexBuffers },
        fragment: { module, entryPoint: "fs_surface_debug", targets: debugTargets },
        primitive: { topology: "triangle-list", frontFace: "ccw", cullMode: "none" },
        depthStencil: { format: ctx.depthFormat, depthWriteEnabled: true, depthCompare: "greater-equal" },
      });
      this.surface2dDebugPipeline = gpu.createRenderPipeline({
        label: "walkability-surface-2d-debug",
        layout: pipelineLayout,
        vertex: { module, entryPoint: "vs_surface", buffers: surfaceVertexBuffers },
        fragment: { module, entryPoint: "fs_surface_debug", targets: debugTargets },
        primitive: { topology: "triangle-list", frontFace: "ccw", cullMode: "none" },
        depthStencil: { format: ctx.depthFormat, depthWriteEnabled: false, depthCompare: "always" },
      });

      const stagingDesc: BufferDescriptor = {
        kind: "buffer",
        id: WALK_DEBUG_STAGING_BUFFER_ID,
        class: "walkability",
        sourceUrl: "walkability/debug-staging",
        version: 0,
        bytes: DEBUG_STAGING_BYTES,
        size: DEBUG_STAGING_BYTES,
        usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
      };
      this.register(stagingDesc);
      this.debugStagingBuffer = ctx.buffers.allocate(stagingDesc);
    }

    this.reportValidation();
  }

  /**
   * Ensures the viewport-size `r8uint` debug class target texture exists when `debugClassTarget` is enabled.
   * No-op when `debugClassTarget` is `false`.
   *
   * @param width - Viewport width in pixels.
   * @param height - Viewport height in pixels.
   */
  ensureDebugTarget(width: number, height: number): void {
    if (!this.debugClassTarget) {
      return;
    }
    const w = Math.max(1, Math.floor(width));
    const h = Math.max(1, Math.floor(height));
    if (
      this.debugClassTexture !== undefined &&
      this.debugDepthTexture !== undefined &&
      this.debugWidth === w &&
      this.debugHeight === h
    ) {
      return;
    }
    if (this.debugClassTexture !== undefined) {
      this.debugClassTexture.destroy();
      this.ctx.registry.remove(WALK_DEBUG_CLASS_TEXTURE_ID);
    }
    if (this.debugDepthTexture !== undefined) {
      this.debugDepthTexture.destroy();
      this.ctx.registry.remove(WALK_DEBUG_DEPTH_TEXTURE_ID);
    }
    const desc: TextureDescriptor = {
      kind: "texture",
      id: WALK_DEBUG_CLASS_TEXTURE_ID,
      class: "walkability",
      sourceUrl: "walkability/debug-class",
      version: 0,
      bytes: w * h,
      width: w,
      height: h,
      layers: 1,
      mipLevelCount: 1,
      format: "r8uint",
    };
    this.register(desc);
    this.debugClassTexture = this.ctx.gpu.createTexture({
      label: WALK_DEBUG_CLASS_TEXTURE_ID,
      size: { width: w, height: h, depthOrArrayLayers: 1 },
      mipLevelCount: 1,
      format: "r8uint",
      usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC,
    });
    const depthDesc: TextureDescriptor = {
      kind: "texture",
      id: WALK_DEBUG_DEPTH_TEXTURE_ID,
      class: "walkability",
      sourceUrl: "walkability/debug-depth",
      version: 0,
      bytes: w * h * 4,
      width: w,
      height: h,
      layers: 1,
      mipLevelCount: 1,
      format: this.ctx.depthFormat,
    };
    this.register(depthDesc);
    this.debugDepthTexture = this.ctx.gpu.createTexture({
      label: WALK_DEBUG_DEPTH_TEXTURE_ID,
      size: { width: w, height: h, depthOrArrayLayers: 1 },
      mipLevelCount: 1,
      format: this.ctx.depthFormat,
      usage: GPUTextureUsage.RENDER_ATTACHMENT,
    });
    this.debugWidth = w;
    this.debugHeight = h;
  }

  /**
   * Writes the 28-float uniform header (`112` bytes) via `queue.writeBuffer` from the preallocated scratch array
   * only when any header value changed.
   *
   * @param vp - 16-float column-major RTC view-projection matrix.
   * @param exaggeration - Terrain vertical exaggeration (`0.55`).
   * @param tilt - Camera tilt factor (`0..1`).
   * @param skirtDepth - Terrain skirt depth in yards.
   * @param originCellX - RTC origin X divided by `TILE_YD` (f64 on CPU).
   * @param originCellY - RTC origin Y divided by `TILE_YD` (f64 on CPU).
   * @param viewportW - Viewport width in pixels.
   * @param viewportH - Viewport height in pixels.
   * @param eyeRtcX - Camera eye X relative to RTC origin.
   * @param eyeRtcY - Camera eye Y relative to RTC origin.
   * @param eyeRtcZ - Camera eye Z in yards.
   * @param is2d - `1` in flat 2D, `0` in 2.5D.
   * @returns `true` when a GPU write was issued.
   */
  writeFrameUniformIfDirty(
    vp: Float32Array,
    exaggeration: number,
    tilt: number,
    skirtDepth: number,
    originCellX: number,
    originCellY: number,
    viewportW: number,
    viewportH: number,
    eyeRtcX: number,
    eyeRtcY: number,
    eyeRtcZ: number,
    is2d: number,
  ): boolean {
    const s = this.frameScratch;
    let dirty = !this.uniformWritten;
    for (let i = 0; i < 16; i += 1) {
      const next = vp[i] ?? 0;
      if (s[i] !== next) {
        s[i] = next;
        dirty = true;
      }
    }
    const nextVals = [
      exaggeration,
      tilt,
      skirtDepth,
      this.drapeLiftYd,
      originCellX,
      originCellY,
      viewportW,
      viewportH,
      eyeRtcX,
      eyeRtcY,
      eyeRtcZ,
      is2d,
    ];
    for (let i = 0; i < nextVals.length; i += 1) {
      const next = Math.fround(nextVals[i] as number);
      if (s[16 + i] !== next) {
        s[16 + i] = next;
        dirty = true;
      }
    }
    if (!dirty) {
      return false;
    }
    const buffer = this.ctx.buffers.get(WALK_FRAME_UNIFORM_ID);
    if (buffer === undefined) {
      return false;
    }
    this.ctx.gpu.queue.writeBuffer(buffer, 0, s.buffer, s.byteOffset, WALK_FRAME_HEADER_FLOATS * 4);
    this.uniformWritten = true;
    return true;
  }

  /**
   * Updates one entry in the CPU lookup scratch array and returns whether the value changed.
   *
   * @param wx - World column (`0..127`).
   * @param wy - World row (`0..127`).
   * @param value - Slot index, {@link WALK_LOOKUP_NOT_RESIDENT}, or {@link WALK_LOOKUP_NO_DATA}.
   * @returns `true` when the cell's lookup value changed.
   */
  setLookupEntry(wx: number, wy: number, value: number): boolean {
    const idx = wy * WALK_LOOKUP_SIZE + wx;
    if (this.lookupScratch[idx] === value) {
      return false;
    }
    this.lookupScratch[idx] = value;
    return true;
  }

  /**
   * Writes only the dirty row range `[minRow..maxRow]` of the `128 x 128 r16uint` lookup texture via
   * `queue.writeTexture`.
   *
   * @param minRow - First dirty row (`0..127`).
   * @param maxRow - Last dirty row inclusive (`minRow..127`).
   * @returns `true` when the write ran.
   */
  flushLookupRows(minRow: number, maxRow: number): boolean {
    if (minRow > maxRow) {
      return false;
    }
    const texture = this.ctx.textures.get(WALK_LOOKUP_TEXTURE_ID);
    if (texture === undefined) {
      return false;
    }
    const rows = maxRow - minRow + 1;
    const byteOffset = this.lookupScratch.byteOffset + minRow * WALK_LOOKUP_SIZE * 2;
    this.ctx.gpu.queue.writeTexture(
      { texture, mipLevel: 0, origin: { x: 0, y: minRow, z: 0 } },
      this.lookupScratch.buffer,
      { offset: byteOffset, bytesPerRow: WALK_LOOKUP_SIZE * 2, rowsPerImage: rows },
      { width: WALK_LOOKUP_SIZE, height: rows, depthOrArrayLayers: 1 },
    );
    this.lookupInitialized = true;
    return true;
  }

  /**
   * Writes one 512 x 512 `r8uint` class layer into the class texture array. Called from `ctx.uploads`.
   *
   * @param slot - Target array layer (`0..slotCount - 1`).
   * @param raster - 262,144-byte raster class array.
   * @returns `true` when the write ran.
   */
  writeClassSlot(slot: number, raster: Uint8Array): boolean {
    const texture = this.ctx.textures.get(WALK_CLASS_TEXTURE_ID);
    if (texture === undefined) {
      return false;
    }
    this.ctx.gpu.queue.writeTexture(
      { texture, mipLevel: 0, origin: { x: 0, y: 0, z: slot } },
      raster.buffer,
      { offset: raster.byteOffset, bytesPerRow: WALK_CLASS_TILE_TEXELS, rowsPerImage: WALK_CLASS_TILE_TEXELS },
      { width: WALK_CLASS_TILE_TEXELS, height: WALK_CLASS_TILE_TEXELS, depthOrArrayLayers: 1 },
    );
    return true;
  }

  /**
   * Writes a slice of surface vertex or index bytes into the 56 MiB surface arena. Called from `ctx.uploads`.
   *
   * @param arenaOffsetBytes - Destination byte offset in the arena buffer.
   * @param data - Source byte slice.
   * @returns `true` when the write ran.
   */
  writeArenaSlice(arenaOffsetBytes: number, data: Uint8Array): boolean {
    const buffer = this.ctx.buffers.get(WALK_ARENA_BUFFER_ID);
    if (buffer === undefined) {
      return false;
    }
    this.ctx.gpu.queue.writeBuffer(buffer, arenaOffsetBytes, data.buffer, data.byteOffset, data.byteLength);
    return true;
  }

  /**
   * Writes the RTC cell origins array directly via `queue.writeBuffer` from a preallocated scratch array.
   *
   * @param data - Scratch `Float32Array` (`4 * count` floats).
   * @param floatCount - Number of floats to write.
   * @returns `true` when the write ran.
   */
  writeCellOrigins(data: Float32Array, floatCount: number): boolean {
    if (floatCount <= 0) {
      return false;
    }
    const buffer = this.ctx.buffers.get(WALK_CELL_ORIGINS_ID);
    if (buffer === undefined) {
      return false;
    }
    this.ctx.gpu.queue.writeBuffer(buffer, 0, data.buffer, data.byteOffset, floatCount * 4);
    return true;
  }

  /**
   * Writes the off-mesh link instances directly via `queue.writeBuffer` from a preallocated scratch array.
   *
   * @param data - Scratch `Float32Array` (`8 * count` floats).
   * @param floatCount - Number of floats to write.
   * @returns `true` when the write ran.
   */
  writeLinks(data: Float32Array, floatCount: number): boolean {
    if (floatCount <= 0) {
      return false;
    }
    const buffer = this.ctx.buffers.get(WALK_LINKS_BUFFER_ID);
    if (buffer === undefined) {
      return false;
    }
    this.ctx.gpu.queue.writeBuffer(buffer, 0, data.buffer, data.byteOffset, floatCount * 4);
    return true;
  }

  /**
   * Records the drape, surface triangle, and link draws into the `"transparent"` render pass.
   *
   * @param pass - Active phase context.
   * @param terrain - Displayed terrain surface source.
   * @param surfaces - Resident cell surface draws to record.
   * @param linkCount - Number of off-mesh link instances to draw.
   * @param is2d - `true` when the camera is in flat 2D (`pitchDeg <= FLAT_PITCH_EPSILON_DEG`).
   */
  encode(
    pass: LayerPassContext,
    terrain: TerrainSurfaceSource,
    surfaces: readonly SurfaceDrawEntry[],
    linkCount: number,
    is2d: boolean,
  ): void {
    const renderPass = pass.renderPass;
    if (renderPass === null || !this.lookupInitialized || this.group1 === undefined || this.lodSlices === undefined) {
      return;
    }
    const dem = terrain.dem;
    if (dem === null) {
      return;
    }
    const group0 = this.group0For(dem);

    this.encodeDrapeAndSurfaces(
      renderPass,
      terrain,
      surfaces,
      group0,
      this.drapePipeline,
      is2d ? this.surface2dPipeline : this.surface25dPipeline,
    );

    // 3. Off-mesh links.
    if (this.linkPipeline !== undefined && linkCount > 0) {
      renderPass.setPipeline(this.linkPipeline);
      renderPass.setBindGroup(0, group0);
      renderPass.setBindGroup(1, this.group1);
      renderPass.draw(WALK_LINK_VERTICES_PER_INSTANCE, linkCount, 0, 0);
    }
  }

  /**
   * Renders the drape and surface triangles into the `r8uint` debug class target and reads back the single texel at
   * device pixel `(pxX, pxY)`. Returns `null` when `debugClassTarget` is disabled, coordinates are out of range, or
   * the target has not been allocated yet.
   *
   * @param pxX - Horizontal pixel coordinate (`0..width - 1`).
   * @param pxY - Vertical pixel coordinate (`0..height - 1`).
   * @param terrain - Displayed terrain surface source.
   * @param surfaces - Resident cell surface draws to record.
   * @param is2d - `true` when the camera is in flat 2D (`pitchDeg <= FLAT_PITCH_EPSILON_DEG`).
   * @param opaqueDepth - Optional opaque occluder depth hook (for example buildings) drawn depth-only before drape/surfaces.
   * @returns The class code (`0..255`), or `null`.
   */
  async readDebugClassAt(
    pxX: number,
    pxY: number,
    terrain: TerrainSurfaceSource,
    surfaces: readonly SurfaceDrawEntry[],
    is2d: boolean,
    opaqueDepth?: OpaqueDepthSource,
  ): Promise<number | null> {
    if (
      !this.debugClassTarget ||
      this.drapeDebugPipeline === undefined ||
      this.surface25dDebugPipeline === undefined ||
      this.surface2dDebugPipeline === undefined ||
      this.debugClassTexture === undefined ||
      this.debugDepthTexture === undefined ||
      this.debugStagingBuffer === undefined ||
      !Number.isFinite(pxX) ||
      !Number.isFinite(pxY)
    ) {
      return null;
    }
    const x = Math.floor(pxX);
    const y = Math.floor(pxY);
    if (x < 0 || y < 0 || x >= this.debugWidth || y >= this.debugHeight) {
      return null;
    }
    const gpu = this.ctx.gpu;
    const encoder = gpu.createCommandEncoder({ label: "walkability-debug-readback" });
    const debugPass = encoder.beginRenderPass({
      label: "walkability-debug-class",
      colorAttachments: [
        {
          view: this.debugClassTexture.createView(),
          clearValue: { r: 0, g: 0, b: 0, a: 0 },
          loadOp: "clear",
          storeOp: "store",
        },
      ],
      depthStencilAttachment: {
        view: this.debugDepthTexture.createView(),
        depthClearValue: 0,
        depthLoadOp: "clear",
        depthStoreOp: "discard",
      },
    });
    if (this.lookupInitialized && this.group1 !== undefined && this.lodSlices !== undefined && terrain.dem !== null) {
      if (opaqueDepth !== undefined) {
        opaqueDepth.encodeDebugDepth(debugPass, "r8uint", this.ctx.depthFormat);
      }
      const group0 = this.group0For(terrain.dem);
      this.encodeDrapeAndSurfaces(
        debugPass,
        terrain,
        surfaces,
        group0,
        this.drapeDebugPipeline,
        is2d ? this.surface2dDebugPipeline : this.surface25dDebugPipeline,
      );
    }
    debugPass.end();
    encoder.copyTextureToBuffer(
      { texture: this.debugClassTexture, mipLevel: 0, origin: { x, y, z: 0 } },
      { buffer: this.debugStagingBuffer, offset: 0, bytesPerRow: DEBUG_STAGING_BYTES, rowsPerImage: 1 },
      { width: 1, height: 1, depthOrArrayLayers: 1 },
    );
    gpu.queue.submit([encoder.finish()]);
    await this.debugStagingBuffer.mapAsync(GPUMapMode.READ, 0, DEBUG_STAGING_BYTES);
    try {
      const mapped = new Uint8Array(this.debugStagingBuffer.getMappedRange(0, DEBUG_STAGING_BYTES));
      return mapped[0] ?? 0;
    } finally {
      this.debugStagingBuffer.unmap();
    }
  }

  /**
   * Records the drape and surface triangle draws into `renderPass` using the given pipelines.
   *
   * @param renderPass - Open render pass encoder.
   * @param terrain - Displayed terrain surface source.
   * @param surfaces - Resident cell surface draws to record.
   * @param group0 - Group 0 bind group for the current terrain DEM.
   * @param drapePipeline - Drape pipeline (main colour or debug `r8uint`).
   * @param surfacePipeline - Surface triangle pipeline (main colour or debug `r8uint`).
   */
  private encodeDrapeAndSurfaces(
    renderPass: GPURenderPassEncoder,
    terrain: TerrainSurfaceSource,
    surfaces: readonly SurfaceDrawEntry[],
    group0: GPUBindGroup,
    drapePipeline: GPURenderPipeline | undefined,
    surfacePipeline: GPURenderPipeline | undefined,
  ): void {
    if (this.group1 === undefined || this.lodSlices === undefined) {
      return;
    }
    const terrainBuf = terrain.frameBuffer;
    const gridVtx = this.ctx.buffers.get(WALK_GRID_VERTEX_ID);
    const gridIdx = this.ctx.buffers.get(WALK_GRID_INDEX_ID);
    const arenaBuf = this.ctx.buffers.get(WALK_ARENA_BUFFER_ID);

    // 1. Raster drape over the terrain's drawn tiles.
    if (
      drapePipeline !== undefined &&
      terrainBuf !== null &&
      terrain.batches.length > 0 &&
      gridVtx !== undefined &&
      gridIdx !== undefined
    ) {
      renderPass.setPipeline(drapePipeline);
      renderPass.setBindGroup(0, group0);
      renderPass.setBindGroup(1, this.group1);
      renderPass.setVertexBuffer(0, gridVtx);
      renderPass.setIndexBuffer(gridIdx, "uint16");
      for (const batch of terrain.batches) {
        if (batch.count <= 0) {
          continue;
        }
        const lodIndex = TERRAIN_LOD_QUADS.indexOf(batch.quads as 32 | 16 | 8);
        if (lodIndex < 0) {
          continue;
        }
        const slice = this.lodSlices[lodIndex as 0 | 1 | 2];
        const offset = terrain.recordOffsetBytes + batch.firstRecord * TERRAIN_RECORD_BYTES;
        const size = batch.count * TERRAIN_RECORD_BYTES;
        renderPass.setVertexBuffer(1, terrainBuf, offset, size);
        renderPass.drawIndexed(slice.indexCount, batch.count, slice.firstIndex, 0, 0);
      }
    }

    // 2. Surface triangles (after drape so upper levels win in 2D).
    if (surfacePipeline !== undefined && arenaBuf !== undefined && surfaces.length > 0) {
      renderPass.setPipeline(surfacePipeline);
      renderPass.setBindGroup(0, group0);
      renderPass.setBindGroup(1, this.group1);
      for (const entry of surfaces) {
        if (entry.indexCount <= 0) {
          continue;
        }
        renderPass.setVertexBuffer(0, arenaBuf, entry.vertexOffsetBytes, entry.vertexBytes);
        renderPass.setIndexBuffer(arenaBuf, "uint32", entry.indexOffsetBytes, entry.indexCount * 4);
        renderPass.drawIndexed(entry.indexCount, 1, 0, 0, entry.slotIndex);
      }
    }
  }

  /**
   * Marks every resource owned by this adapter as used in the current frame so `ctx.registry` retains them.
   *
   * @returns `true` when every owned resource is still registered.
   */
  touchOwned(): boolean {
    let allPresent = true;
    for (const id of this.ownedIds) {
      if (this.ctx.registry.touch(id) === undefined) {
        allPresent = false;
      }
    }
    return allPresent;
  }

  /**
   * Releases all GPU objects and removes every owned descriptor from `ctx.registry`.
   */
  dispose(): void {
    for (const id of [WALK_CLASS_TEXTURE_ID, WALK_LOOKUP_TEXTURE_ID]) {
      this.ctx.textures.release(id);
      this.ctx.registry.remove(id);
    }
    for (const id of [
      WALK_ARENA_BUFFER_ID,
      WALK_FRAME_UNIFORM_ID,
      WALK_CELL_ORIGINS_ID,
      WALK_LINKS_BUFFER_ID,
      WALK_GRID_VERTEX_ID,
      WALK_GRID_INDEX_ID,
      WALK_DEBUG_STAGING_BUFFER_ID,
    ]) {
      this.ctx.buffers.release(id);
      this.ctx.registry.remove(id);
    }
    if (this.debugClassTexture !== undefined) {
      this.debugClassTexture.destroy();
      this.debugClassTexture = undefined;
      this.ctx.registry.remove(WALK_DEBUG_CLASS_TEXTURE_ID);
    }
    if (this.debugDepthTexture !== undefined) {
      this.debugDepthTexture.destroy();
      this.debugDepthTexture = undefined;
      this.ctx.registry.remove(WALK_DEBUG_DEPTH_TEXTURE_ID);
    }
    this.debugStagingBuffer = undefined;
    this.debugWidth = 0;
    this.debugHeight = 0;
    this.ownedIds.length = 0;
    this.drapePipeline = undefined;
    this.surface25dPipeline = undefined;
    this.surface2dPipeline = undefined;
    this.linkPipeline = undefined;
    this.drapeDebugPipeline = undefined;
    this.surface25dDebugPipeline = undefined;
    this.surface2dDebugPipeline = undefined;
    this.group0Layout = undefined;
    this.group1Layout = undefined;
    this.group0 = undefined;
    this.boundDem = undefined;
    this.group1 = undefined;
    this.lodSlices = undefined;
    this.uniformWritten = false;
    this.lookupInitialized = false;
  }

  /**
   * Returns the group 0 bind group for the current terrain DEM view and sampler, rebuilding only when they change.
   *
   * @param dem - Active terrain DEM view and sampler.
   * @param dem.view - DEM `2d-array` texture view.
   * @param dem.sampler - Non-filtering nearest DEM sampler.
   * @returns The bind group.
   * @throws {Error} When required GPU resources are missing.
   */
  private group0For(dem: { readonly view: GPUTextureView; readonly sampler: GPUSampler }): GPUBindGroup {
    if (
      this.group0 !== undefined &&
      this.boundDem !== undefined &&
      this.boundDem.view === dem.view &&
      this.boundDem.sampler === dem.sampler
    ) {
      return this.group0;
    }
    const uniformBuf = this.ctx.buffers.get(WALK_FRAME_UNIFORM_ID);
    const lookupTex = this.ctx.textures.get(WALK_LOOKUP_TEXTURE_ID);
    const classTex = this.ctx.textures.get(WALK_CLASS_TEXTURE_ID);
    if (
      this.group0Layout === undefined ||
      uniformBuf === undefined ||
      lookupTex === undefined ||
      classTex === undefined
    ) {
      throw new Error("walkability bind group requested before build");
    }
    this.group0 = this.ctx.gpu.createBindGroup({
      label: "walkability-group0",
      layout: this.group0Layout,
      entries: [
        { binding: 0, resource: { buffer: uniformBuf, offset: 0, size: WALK_FRAME_UNIFORM_BYTES } },
        { binding: 1, resource: dem.sampler },
        { binding: 2, resource: dem.view },
        { binding: 3, resource: lookupTex.createView({ dimension: "2d" }) },
        { binding: 4, resource: classTex.createView({ dimension: "2d-array" }) },
      ],
    });
    this.boundDem = dem;
    return this.group0;
  }

  /**
   * Registers a descriptor in `ctx.registry` under the `"walkability"` class and tracks it in {@link ownedIds}.
   *
   * @param descriptor - Descriptor to register.
   * @throws {Error} When the registry budget rejects the descriptor.
   */
  private register(descriptor: ResourceDescriptor): void {
    if (!this.ctx.registry.register(descriptor)) {
      throw new Error(
        `GPU budget of class ${descriptor.class} cannot hold ${descriptor.id} (${String(descriptor.bytes)} bytes)`,
      );
    }
    if (!this.ownedIds.includes(descriptor.id)) {
      this.ownedIds.push(descriptor.id);
    }
  }

  /**
   * Logs any GPU validation errors captured during pipeline creation.
   */
  private reportValidation(): void {
    this.ctx.gpu.popErrorScope().then(
      (error: GPUError | null) => {
        if (error !== null) {
          this.ctx.logger.error("walkability.gpu-validation", new Error(error.message), {
            resource: "walkability-pipeline",
          });
        }
      },
      (cause: unknown) => {
        this.ctx.logger.error("walkability.gpu-scope-failed", cause, { resource: "walkability-pipeline" });
      },
    );
  }
}
