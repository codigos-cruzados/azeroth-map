/**
 * Buildings GPU adapter: texture array pool, 1x1 white stand-in texture, per-tile mesh vertex/index buffers,
 * dynamic-offset draw uniform buffer, and lit opaque render pipeline.
 *
 * Imports only `core/` interfaces, pure modules, and `./`. Never imports other layers or device adapters.
 */

import type { LayerContext, LayerPassContext } from "../../core/layer.js";
import type { BufferDescriptor, ResourceDescriptor, TextureDescriptor } from "../../core/resources.js";
import { WMB2_VERSION_V3, type Wmb2Mesh } from "../../formats/wmb2.js";
import { pickColorTargets, pickFragmentEntryPoint } from "../../tiles/overlay-variants.js";
import { WORLD_EXTENT_YARDS } from "../../tiles/world-grid.js";
import shaderSource from "./buildings.wgsl?raw";

/** Resource id of the building texture array (`building-texture` class). */
export const BUILDING_TEX_ARRAY_ID = "buildings/textures";

/** Resource id of the 1x1 white stand-in texture written immediately in `init()`. */
export const BUILDING_WHITE_STANDIN_ID = "buildings/white-standin";

/** VRAM bytes occupied by the 1x1 RGBA8 white stand-in texture. */
export const BUILDING_WHITE_STANDIN_BYTES = 4;

/** Resource id of the per-frame uniform buffer. */
export const BUILDING_FRAME_BUFFER_ID = "buildings/frame-uniform";

/** Resource id of the per-batch dynamic uniform buffer. */
export const BUILDING_DRAW_BUFFER_ID = "buildings/draw-uniforms";

/** Bytes of one interleaved GPU building vertex (`pos3f + uv2f + norm3f + rgba8`). */
export const BUILDING_VERTEX_BYTES = 36;

/** Bytes of the frame uniform block (`mat4x4 + vec4 + vec4`). */
export const BUILDING_FRAME_UNIFORM_BYTES = 96;

/** Dynamic uniform stride in bytes (WebGPU `minUniformBufferOffsetAlignment`). */
export const BUILDING_DRAW_UNIFORM_STRIDE = 256;

/** Maximum non-foliage building batches drawn in one frame. */
export const MAX_BUILDING_BATCH_DRAWS = 2048;

/** Side length in texels of each building texture-array layer. */
export const BUILDING_TEXTURE_SIZE = 512;

/** Sampler descriptor for building albedo textures: linear filtering with repeat wrapping. */
export const BUILDING_SAMPLER_DESCRIPTOR: GPUSamplerDescriptor = {
  label: "buildings-texture-sampler",
  magFilter: "linear",
  minFilter: "linear",
  mipmapFilter: "nearest",
  addressModeU: "repeat",
  addressModeV: "repeat",
};

/** GPU buffers and batch metadata for one uploaded `WMB2` tile or chunk. */
export interface UploadedBuildingMesh {
  /** Residency key (`tile:wx_wy` or `chunk:cx_cy`). */
  readonly key: string;
  /** Registry id of the vertex buffer. */
  readonly vertexBufferId: string;
  /** Registry id of the `uint32` index buffer, or `null` for non-indexed v2 tiles. */
  readonly indexBufferId: string | null;
  /** Total VRAM bytes registered in `"near-mesh"`. */
  readonly bytes: number;
  /** World X origin of the tile/chunk in yards (float64). */
  readonly originX: number;
  /** World Y origin of the tile/chunk in yards (float64). */
  readonly originY: number;
  /** Non-foliage draw batches in file order. */
  readonly batches: readonly UploadedBuildingBatch[];
  /** `true` when this mesh is a WMB2 v3 tile flagged for KTX2 textures; `false` for WebP/v2 tiles. */
  readonly usesKtx2Textures: boolean;
}

/** One non-foliage batch ready to draw from an {@link UploadedBuildingMesh}. */
export interface UploadedBuildingBatch {
  /** Texture FileDataID (`0` for untextured vertex-colour fallback). */
  readonly textureFdid: number;
  /** First vertex (v2) or first index (v3). */
  readonly first: number;
  /** Vertex count (v2) or index count (v3). */
  readonly count: number;
  /** `true` when drawn with `drawIndexed` (v3); `false` for `draw` (v2). */
  readonly indexed: boolean;
}

/** One scheduled batch draw recorded during `update()` and encoded in `encode()`. */
export interface CommittedBuildingDraw {
  /** Uploaded mesh owning the vertex/index buffers. */
  readonly mesh: UploadedBuildingMesh;
  /** Batch within `mesh`. */
  readonly batch: UploadedBuildingBatch;
  /** Dynamic uniform slot index (`0..MAX_BUILDING_BATCH_DRAWS - 1`). */
  readonly uniformSlot: number;
}

/**
 * Packs a decoded {@link Wmb2Mesh} into interleaved 36-byte GPU vertices relative to `(originX, originY)`.
 *
 * @param mesh - Decoded WMB2 v2 or v3 mesh.
 * @param originX - Tile world X origin in yards (float64).
 * @param originY - Tile world Y origin in yards (float64).
 * @returns Interleaved vertex bytes (`mesh.vertexCount * 36`).
 */
export function packBuildingVertices(mesh: Wmb2Mesh, originX: number, originY: number): Uint8Array {
  const out = new Uint8Array(mesh.vertexCount * BUILDING_VERTEX_BYTES);
  const view = new DataView(out.buffer);
  for (let i = 0; i < mesh.vertexCount; i += 1) {
    const base = i * BUILDING_VERTEX_BYTES;
    const wx = (mesh.positions[i * 3] ?? 0) * WORLD_EXTENT_YARDS - originX;
    const wy = (mesh.positions[i * 3 + 1] ?? 0) * WORLD_EXTENT_YARDS - originY;
    const wz = mesh.positions[i * 3 + 2] ?? 0;
    view.setFloat32(base, wx, true);
    view.setFloat32(base + 4, wy, true);
    view.setFloat32(base + 8, wz, true);
    view.setFloat32(base + 12, mesh.uvs[i * 2] ?? 0, true);
    view.setFloat32(base + 16, mesh.uvs[i * 2 + 1] ?? 0, true);
    view.setFloat32(base + 20, mesh.normals[i * 3] ?? 0, true);
    view.setFloat32(base + 24, mesh.normals[i * 3 + 1] ?? 0, true);
    view.setFloat32(base + 28, mesh.normals[i * 3 + 2] ?? 1, true);
    out[base + 32] = mesh.colors[i * 3] ?? 255;
    out[base + 33] = mesh.colors[i * 3 + 1] ?? 255;
    out[base + 34] = mesh.colors[i * 3 + 2] ?? 255;
    out[base + 35] = 255;
  }
  return out;
}

/**
 * Computes the VRAM byte size of one `512 x 512` building texture-array layer for the given GPU texture format.
 *
 * @param format - Target `GPUTextureFormat`.
 * @returns Bytes per array layer.
 */
export function buildingTextureSlotBytes(format: GPUTextureFormat): number {
  if (format === "bc7-rgba-unorm" || format === "astc-4x4-unorm" || format === "etc2-rgba8unorm") {
    const blocksPerSide = BUILDING_TEXTURE_SIZE / 4;
    return blocksPerSide * blocksPerSide * 16;
  }
  return BUILDING_TEXTURE_SIZE * BUILDING_TEXTURE_SIZE * 4;
}

/**
 * GPU adapter for the buildings layer.
 */
export class BuildingsGpu {
  /** Lit opaque render pipeline. */
  private pipeline: GPURenderPipeline | undefined;
  /** Lazily created picking render pipeline (`r32uint` target). */
  private pickPipeline: GPURenderPipeline | undefined;
  /** Lazily created depth-only debug pipeline for overlay readback occlusion. */
  private debugDepthPipeline: GPURenderPipeline | undefined;
  /** Format key of {@link debugDepthPipeline} (`"{colorFormat}:{depthFormat}"`). */
  private debugDepthPipelineKey: string | undefined;
  /** Cached shader module reused for the picking pipeline. */
  private shaderModule: GPUShaderModule | undefined;
  /** Shared bind group layout. */
  private layout: GPUBindGroupLayout | undefined;
  /** Linear repeat sampler for building textures. */
  private sampler: GPUSampler | undefined;
  /** Cached bind group rebuilt only if bound texture changes. */
  private bindGroup: GPUBindGroup | undefined;
  /** Texture object currently bound in `bindGroup`. */
  private boundTexture: GPUTexture | undefined;
  /** Active uploaded meshes keyed by residency key. */
  private readonly meshes = new Map<string, UploadedBuildingMesh>();
  /** Lazily created `512 x 512` scratch canvas used to rescale non-512 WebP bitmaps to full slot size. */
  private scratchCanvas: OffscreenCanvas | undefined;
  /** Cached 2D rendering context for {@link scratchCanvas}. */
  private scratchCtx: OffscreenCanvasRenderingContext2D | null | undefined;

  /**
   * Creates the adapter. Call {@link BuildingsGpu.build} during `Layer.init()`.
   *
   * @param ctx - Layer render context.
   * @param textureFormat - Format of the building texture array.
   * @param textureSlots - Number of array layers in the building texture pool.
   * @param textureSlotBytes - VRAM bytes per array layer.
   */
  constructor(
    private readonly ctx: LayerContext,
    private readonly textureFormat: GPUTextureFormat,
    private readonly textureSlots: number,
    private readonly textureSlotBytes: number,
  ) {}

  /**
   * Registers and allocates the stand-in white texture (written immediately), the building texture array,
   * frame and dynamic draw uniform buffers, and the opaque lit render pipeline with back-face culling.
   *
   * @throws {Error} When a VRAM class budget cannot hold the layer's resources.
   */
  build(): void {
    const { ctx } = this;
    const gpu = ctx.gpu;

    const standInDesc: TextureDescriptor = {
      kind: "texture",
      id: BUILDING_WHITE_STANDIN_ID,
      class: "building-texture",
      sourceUrl: "buildings/white-standin",
      version: 0,
      bytes: BUILDING_WHITE_STANDIN_BYTES,
      width: 1,
      height: 1,
      layers: 1,
      mipLevelCount: 1,
      format: "rgba8unorm",
    };
    this.register(standInDesc);
    const standInTex = ctx.textures.allocate(standInDesc);
    const whitePixel = new Uint8Array([255, 255, 255, 255]);
    gpu.queue.writeTexture(
      { texture: standInTex, mipLevel: 0, origin: { x: 0, y: 0, z: 0 } },
      whitePixel.buffer,
      { offset: whitePixel.byteOffset, bytesPerRow: 4, rowsPerImage: 1 },
      { width: 1, height: 1, depthOrArrayLayers: 1 },
    );

    const texArrayDesc: TextureDescriptor = {
      kind: "texture",
      id: BUILDING_TEX_ARRAY_ID,
      class: "building-texture",
      sourceUrl: "tiles/3d/tex",
      version: 0,
      bytes: this.textureSlots * this.textureSlotBytes,
      width: BUILDING_TEXTURE_SIZE,
      height: BUILDING_TEXTURE_SIZE,
      layers: this.textureSlots,
      mipLevelCount: 1,
      format: this.textureFormat,
    };
    this.register(texArrayDesc);
    ctx.textures.allocate(texArrayDesc);

    const frameDesc: BufferDescriptor = {
      kind: "buffer",
      id: BUILDING_FRAME_BUFFER_ID,
      class: "instance-buffer",
      sourceUrl: "buildings/frame",
      version: 0,
      bytes: BUILDING_FRAME_UNIFORM_BYTES,
      size: BUILDING_FRAME_UNIFORM_BYTES,
      usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
    };
    this.register(frameDesc);
    ctx.buffers.allocate(frameDesc);

    const drawBytes = MAX_BUILDING_BATCH_DRAWS * BUILDING_DRAW_UNIFORM_STRIDE;
    const drawDesc: BufferDescriptor = {
      kind: "buffer",
      id: BUILDING_DRAW_BUFFER_ID,
      class: "instance-buffer",
      sourceUrl: "buildings/draws",
      version: 0,
      bytes: drawBytes,
      size: drawBytes,
      usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
    };
    this.register(drawDesc);
    ctx.buffers.allocate(drawDesc);

    this.sampler = gpu.createSampler(BUILDING_SAMPLER_DESCRIPTOR);
    this.layout = gpu.createBindGroupLayout({
      label: "buildings-layout",
      entries: [
        { binding: 0, visibility: GPUShaderStage.VERTEX | GPUShaderStage.FRAGMENT, buffer: { type: "uniform" } },
        {
          binding: 1,
          visibility: GPUShaderStage.VERTEX,
          buffer: { type: "uniform", hasDynamicOffset: true, minBindingSize: 16 },
        },
        { binding: 2, visibility: GPUShaderStage.FRAGMENT, sampler: { type: "filtering" } },
        {
          binding: 3,
          visibility: GPUShaderStage.FRAGMENT,
          texture: { sampleType: "float", viewDimension: "2d-array" },
        },
      ],
    });

    const module = gpu.createShaderModule({ label: "buildings-shader", code: shaderSource });
    this.shaderModule = module;
    gpu.pushErrorScope("validation");
    this.pipeline = gpu.createRenderPipeline({
      label: "buildings-pipeline",
      layout: gpu.createPipelineLayout({ bindGroupLayouts: [this.layout] }),
      vertex: {
        module,
        entryPoint: "vs_main",
        buffers: [
          {
            arrayStride: BUILDING_VERTEX_BYTES,
            stepMode: "vertex",
            attributes: [
              { shaderLocation: 0, offset: 0, format: "float32x3" },
              { shaderLocation: 1, offset: 12, format: "float32x2" },
              { shaderLocation: 2, offset: 20, format: "float32x3" },
              { shaderLocation: 3, offset: 32, format: "unorm8x4" },
            ],
          },
        ],
      },
      fragment: { module, entryPoint: "fs_main", targets: [{ format: ctx.canvasFormat }] },
      primitive: { topology: "triangle-list", frontFace: "ccw", cullMode: "back" },
      depthStencil: { format: ctx.depthFormat, depthWriteEnabled: true, depthCompare: "greater-equal" },
    });
    this.reportValidation();
  }

  /**
   * Returns the building texture array object if allocated.
   *
   * @returns The texture or `undefined`.
   */
  textureArray(): GPUTexture | undefined {
    return this.ctx.textures.get(BUILDING_TEX_ARRAY_ID);
  }

  /**
   * Uploads one decoded `WMB2` mesh into `"near-mesh"` GPU buffers, filtering out foliage-flagged batches.
   *
   * @param key - Residency key (`tile:wx_wy` or `chunk:cx_cy`).
   * @param mesh - Decoded WMB2 mesh.
   * @param originX - Tile world X origin in yards.
   * @param originY - Tile world Y origin in yards.
   * @param version - Asset version.
   * @returns The uploaded mesh descriptor, or `null` if the mesh has no non-foliage batches or does not fit in VRAM.
   */
  uploadMesh(
    key: string,
    mesh: Wmb2Mesh,
    originX: number,
    originY: number,
    version: number,
  ): UploadedBuildingMesh | null {
    const batches: UploadedBuildingBatch[] = [];
    const isIndexed = mesh.indices !== undefined;
    for (const b of mesh.batches) {
      if (b.foliage) {
        continue;
      }
      batches.push({
        textureFdid: b.textureFdid,
        first: isIndexed ? (b.firstIndex ?? b.firstVertex) : b.firstVertex,
        count: isIndexed ? (b.indexCount ?? b.vertexCount) : b.vertexCount,
        indexed: isIndexed,
      });
    }
    if (batches.length === 0 || mesh.vertexCount === 0) {
      return null;
    }

    const vertexBytes = packBuildingVertices(mesh, originX, originY);
    const vertexBufferId = `buildings/vb/${key}`;
    const vertexDesc: BufferDescriptor = {
      kind: "buffer",
      id: vertexBufferId,
      class: "near-mesh",
      sourceUrl: `tiles/3d/${key}`,
      version,
      bytes: vertexBytes.byteLength,
      size: vertexBytes.byteLength,
      usage: GPUBufferUsage.VERTEX | GPUBufferUsage.COPY_DST,
    };

    if (!this.ctx.registry.register(vertexDesc)) {
      return null;
    }
    const vb = this.ctx.buffers.allocate(vertexDesc);
    this.ctx.gpu.queue.writeBuffer(vb, 0, vertexBytes.buffer, vertexBytes.byteOffset, vertexBytes.byteLength);

    let indexBufferId: string | null = null;
    let totalBytes = vertexBytes.byteLength;
    if (mesh.indices !== undefined && mesh.indices.byteLength > 0) {
      indexBufferId = `buildings/ib/${key}`;
      const indexDesc: BufferDescriptor = {
        kind: "buffer",
        id: indexBufferId,
        class: "near-mesh",
        sourceUrl: `tiles/3d/${key}`,
        version,
        bytes: mesh.indices.byteLength,
        size: mesh.indices.byteLength,
        usage: GPUBufferUsage.INDEX | GPUBufferUsage.COPY_DST,
      };
      if (!this.ctx.registry.register(indexDesc)) {
        this.ctx.buffers.release(vertexBufferId);
        this.ctx.registry.remove(vertexBufferId);
        return null;
      }
      const ib = this.ctx.buffers.allocate(indexDesc);
      this.ctx.gpu.queue.writeBuffer(ib, 0, mesh.indices.buffer, mesh.indices.byteOffset, mesh.indices.byteLength);
      totalBytes += mesh.indices.byteLength;
    }

    const usesKtx2Textures = mesh.version === WMB2_VERSION_V3 && mesh.usesKtx2Textures === true;
    const uploaded: UploadedBuildingMesh = {
      key,
      vertexBufferId,
      indexBufferId,
      bytes: totalBytes,
      originX,
      originY,
      batches,
      usesKtx2Textures,
    };
    this.meshes.set(key, uploaded);
    return uploaded;
  }

  /**
   * Releases an uploaded mesh's GPU buffers and registry entries.
   *
   * @param key - Residency key to release.
   */
  releaseMesh(key: string): void {
    const existing = this.meshes.get(key);
    if (existing === undefined) {
      return;
    }
    this.ctx.buffers.release(existing.vertexBufferId);
    this.ctx.registry.remove(existing.vertexBufferId);
    if (existing.indexBufferId !== null) {
      this.ctx.buffers.release(existing.indexBufferId);
      this.ctx.registry.remove(existing.indexBufferId);
    }
    this.meshes.delete(key);
  }

  /**
   * Returns an uploaded mesh and marks its buffers as touched in the registry LRU.
   *
   * @param key - Residency key.
   * @returns The uploaded mesh if still resident in the registry, or `undefined`.
   */
  touchMesh(key: string): UploadedBuildingMesh | undefined {
    const mesh = this.meshes.get(key);
    if (mesh === undefined) {
      return undefined;
    }
    const vbOk = this.ctx.registry.touch(mesh.vertexBufferId) !== undefined;
    const ibOk = mesh.indexBufferId === null || this.ctx.registry.touch(mesh.indexBufferId) !== undefined;
    if (!vbOk || !ibOk) {
      this.releaseMesh(key);
      return undefined;
    }
    return mesh;
  }

  /**
   * Writes one compressed or RGBA8 texture slot into the building texture array.
   *
   * @param texture - Target texture array captured when the upload was queued.
   * @param slot - Array layer index.
   * @param bytes - Texel or block bytes.
   * @param bytesPerRow - Bytes per row of blocks or texels.
   * @param blockRows - Number of block or texel rows.
   * @param width - Width in texels.
   * @param height - Height in texels.
   * @returns `true` when the texture object is still active.
   */
  writeTextureBytes(
    texture: GPUTexture,
    slot: number,
    bytes: Uint8Array,
    bytesPerRow: number,
    blockRows: number,
    width: number,
    height: number,
  ): boolean {
    if (this.ctx.textures.get(BUILDING_TEX_ARRAY_ID) !== texture) {
      return false;
    }
    const isUncompressedRgba8 =
      this.textureFormat === "rgba8unorm" && bytesPerRow === width * 4 && blockRows === height;
    if (isUncompressedRgba8 && (width !== BUILDING_TEXTURE_SIZE || height !== BUILDING_TEXTURE_SIZE)) {
      const scaled = resizeRgba8Nearest(bytes, width, height, BUILDING_TEXTURE_SIZE, BUILDING_TEXTURE_SIZE);
      this.ctx.gpu.queue.writeTexture(
        { texture, mipLevel: 0, origin: { x: 0, y: 0, z: slot } },
        scaled.buffer,
        { offset: scaled.byteOffset, bytesPerRow: BUILDING_TEXTURE_SIZE * 4, rowsPerImage: BUILDING_TEXTURE_SIZE },
        { width: BUILDING_TEXTURE_SIZE, height: BUILDING_TEXTURE_SIZE, depthOrArrayLayers: 1 },
      );
      return true;
    }
    this.ctx.gpu.queue.writeTexture(
      { texture, mipLevel: 0, origin: { x: 0, y: 0, z: slot } },
      bytes.buffer,
      { offset: bytes.byteOffset, bytesPerRow, rowsPerImage: blockRows },
      { width, height, depthOrArrayLayers: 1 },
    );
    return true;
  }

  /**
   * Copies a decoded WebP `ImageBitmap` into one RGBA8 array slot, rescaling non-512x512 bitmaps via a
   * reusable `OffscreenCanvas` so smaller textures fill 100% of the array layer without stale pixels.
   *
   * @param texture - Target texture array captured when the upload was queued.
   * @param slot - Array layer index.
   * @param bitmap - Decoded bitmap (closed by caller).
   * @returns `true` when the texture object is still active.
   */
  writeTextureBitmap(texture: GPUTexture, slot: number, bitmap: ImageBitmap): boolean {
    if (this.ctx.textures.get(BUILDING_TEX_ARRAY_ID) !== texture) {
      return false;
    }
    const needsScale = bitmap.width !== BUILDING_TEXTURE_SIZE || bitmap.height !== BUILDING_TEXTURE_SIZE;
    if (needsScale && typeof OffscreenCanvas !== "undefined") {
      const ctx2d = this.ensureScratchCanvas();
      if (ctx2d !== null && this.scratchCanvas !== undefined) {
        ctx2d.clearRect(0, 0, BUILDING_TEXTURE_SIZE, BUILDING_TEXTURE_SIZE);
        ctx2d.drawImage(bitmap, 0, 0, BUILDING_TEXTURE_SIZE, BUILDING_TEXTURE_SIZE);
        this.ctx.gpu.queue.copyExternalImageToTexture(
          { source: this.scratchCanvas },
          { texture, mipLevel: 0, origin: { x: 0, y: 0, z: slot } },
          { width: BUILDING_TEXTURE_SIZE, height: BUILDING_TEXTURE_SIZE },
        );
        return true;
      }
    }
    this.ctx.gpu.queue.copyExternalImageToTexture(
      { source: bitmap },
      { texture, mipLevel: 0, origin: { x: 0, y: 0, z: slot } },
      {
        width: Math.min(bitmap.width, BUILDING_TEXTURE_SIZE),
        height: Math.min(bitmap.height, BUILDING_TEXTURE_SIZE),
      },
    );
    return true;
  }

  /**
   * Lazily creates the reusable `512 x 512` offscreen canvas and its 2D context for rescaling WebP bitmaps.
   *
   * @returns The 2D rendering context, or `null` when unavailable.
   */
  private ensureScratchCanvas(): OffscreenCanvasRenderingContext2D | null {
    if (this.scratchCtx !== undefined) {
      return this.scratchCtx;
    }
    this.scratchCanvas = new OffscreenCanvas(BUILDING_TEXTURE_SIZE, BUILDING_TEXTURE_SIZE);
    this.scratchCtx = this.scratchCanvas.getContext("2d");
    return this.scratchCtx;
  }

  /**
   * Writes per-frame and per-batch uniforms directly to `queue.writeBuffer`, bypassing the FIFO `UploadQueue`.
   *
   * @param frameData - Reusable 24-float frame uniform scratch array.
   * @param drawData - Reusable dynamic draw uniform scratch array (`float32`).
   * @param drawCount - Number of committed batch draws.
   * @returns `true` when both writes ran.
   */
  writeFrameUniforms(frameData: Float32Array, drawData: Float32Array, drawCount: number): boolean {
    const frameBuf = this.ctx.buffers.get(BUILDING_FRAME_BUFFER_ID);
    const drawBuf = this.ctx.buffers.get(BUILDING_DRAW_BUFFER_ID);
    if (frameBuf === undefined || drawBuf === undefined) {
      return false;
    }
    this.ctx.gpu.queue.writeBuffer(frameBuf, 0, frameData.buffer, frameData.byteOffset, BUILDING_FRAME_UNIFORM_BYTES);
    if (drawCount > 0) {
      this.ctx.gpu.queue.writeBuffer(
        drawBuf,
        0,
        drawData.buffer,
        drawData.byteOffset,
        drawCount * BUILDING_DRAW_UNIFORM_STRIDE,
      );
    }
    return true;
  }

  /**
   * Encodes all committed building batch draws into the opaque render pass.
   *
   * @param pass - Active phase pass context.
   * @param draws - Committed non-foliage batch draws for this frame.
   */
  encode(pass: LayerPassContext, draws: readonly CommittedBuildingDraw[]): void {
    const renderPass = pass.renderPass;
    const frameBuf = this.ctx.buffers.get(BUILDING_FRAME_BUFFER_ID);
    const drawBuf = this.ctx.buffers.get(BUILDING_DRAW_BUFFER_ID);
    const texArray = this.ctx.textures.get(BUILDING_TEX_ARRAY_ID) ?? this.ctx.textures.get(BUILDING_WHITE_STANDIN_ID);
    if (
      renderPass === null ||
      draws.length === 0 ||
      frameBuf === undefined ||
      drawBuf === undefined ||
      texArray === undefined ||
      this.pipeline === undefined
    ) {
      return;
    }

    const bg = this.bindGroupFor(frameBuf, drawBuf, texArray);
    renderPass.setPipeline(this.pipeline);

    let lastVbId: string | undefined;
    let lastIbId: string | null | undefined;
    for (const item of draws) {
      const vb = this.ctx.buffers.get(item.mesh.vertexBufferId);
      if (vb === undefined) {
        continue;
      }
      if (lastVbId !== item.mesh.vertexBufferId) {
        renderPass.setVertexBuffer(0, vb);
        lastVbId = item.mesh.vertexBufferId;
      }
      const dynamicOffset = item.uniformSlot * BUILDING_DRAW_UNIFORM_STRIDE;
      renderPass.setBindGroup(0, bg, [dynamicOffset]);

      if (item.batch.indexed && item.mesh.indexBufferId !== null) {
        const ib = this.ctx.buffers.get(item.mesh.indexBufferId);
        if (ib === undefined) {
          continue;
        }
        if (lastIbId !== item.mesh.indexBufferId) {
          renderPass.setIndexBuffer(ib, "uint32");
          lastIbId = item.mesh.indexBufferId;
        }
        renderPass.drawIndexed(item.batch.count, 1, item.batch.first, 0, 0);
      } else {
        renderPass.draw(item.batch.count, 1, item.batch.first, 0);
      }
    }
  }

  /**
   * Encodes all committed building batch draws into the `"picking"` render pass, writing each batch's allocated
   * `uint32` pick ID into the `r32uint` ID buffer.
   *
   * @param pass - Active picking pass context.
   * @param draws - Committed non-foliage batch draws for this frame.
   * @param drawData - Draw uniform scratch buffer with `pick_id` bits packed into slot `w`.
   */
  encodePick(pass: LayerPassContext, draws: readonly CommittedBuildingDraw[], drawData: Float32Array): void {
    const renderPass = pass.renderPass;
    const frameBuf = this.ctx.buffers.get(BUILDING_FRAME_BUFFER_ID);
    const drawBuf = this.ctx.buffers.get(BUILDING_DRAW_BUFFER_ID);
    const texArray = this.ctx.textures.get(BUILDING_TEX_ARRAY_ID) ?? this.ctx.textures.get(BUILDING_WHITE_STANDIN_ID);
    if (
      renderPass === null ||
      draws.length === 0 ||
      frameBuf === undefined ||
      drawBuf === undefined ||
      texArray === undefined
    ) {
      return;
    }
    const pickPipeline = this.ensurePickPipeline();
    if (pickPipeline === undefined) {
      return;
    }

    this.ctx.gpu.queue.writeBuffer(
      drawBuf,
      0,
      drawData.buffer,
      drawData.byteOffset,
      draws.length * BUILDING_DRAW_UNIFORM_STRIDE,
    );

    const bg = this.bindGroupFor(frameBuf, drawBuf, texArray);
    renderPass.setPipeline(pickPipeline);

    let lastVbId: string | undefined;
    let lastIbId: string | null | undefined;
    for (const item of draws) {
      const vb = this.ctx.buffers.get(item.mesh.vertexBufferId);
      if (vb === undefined) {
        continue;
      }
      if (lastVbId !== item.mesh.vertexBufferId) {
        renderPass.setVertexBuffer(0, vb);
        lastVbId = item.mesh.vertexBufferId;
      }
      const dynamicOffset = item.uniformSlot * BUILDING_DRAW_UNIFORM_STRIDE;
      renderPass.setBindGroup(0, bg, [dynamicOffset]);

      if (item.batch.indexed && item.mesh.indexBufferId !== null) {
        const ib = this.ctx.buffers.get(item.mesh.indexBufferId);
        if (ib === undefined) {
          continue;
        }
        if (lastIbId !== item.mesh.indexBufferId) {
          renderPass.setIndexBuffer(ib, "uint32");
          lastIbId = item.mesh.indexBufferId;
        }
        renderPass.drawIndexed(item.batch.count, 1, item.batch.first, 0, 0);
      } else {
        renderPass.draw(item.batch.count, 1, item.batch.first, 0);
      }
    }
  }

  /**
   * Encodes depth-only draws for all committed building batches into an open debug render pass with colour writes
   * disabled so transparent overlays can depth-test against opaque buildings without cross-layer imports.
   *
   * Lazily creates the depth-only pipeline on first call (zero cost when debug overlays are disabled).
   *
   * @param renderPass - Open render pass encoder.
   * @param draws - Committed non-foliage batch draws for the current frame.
   * @param colorFormat - Format of the render pass colour attachment (for example `"r8uint"`).
   * @param depthFormat - Format of the render pass depth attachment (for example `"depth32float"`).
   */
  encodeDebugDepth(
    renderPass: GPURenderPassEncoder,
    draws: readonly CommittedBuildingDraw[],
    colorFormat: GPUTextureFormat,
    depthFormat: GPUTextureFormat,
  ): void {
    const frameBuf = this.ctx.buffers.get(BUILDING_FRAME_BUFFER_ID);
    const drawBuf = this.ctx.buffers.get(BUILDING_DRAW_BUFFER_ID);
    const texArray = this.ctx.textures.get(BUILDING_TEX_ARRAY_ID) ?? this.ctx.textures.get(BUILDING_WHITE_STANDIN_ID);
    if (draws.length === 0 || frameBuf === undefined || drawBuf === undefined || texArray === undefined) {
      return;
    }
    const pipeline = this.ensureDebugDepthPipeline(colorFormat, depthFormat);
    if (pipeline === undefined) {
      return;
    }

    const bg = this.bindGroupFor(frameBuf, drawBuf, texArray);
    renderPass.setPipeline(pipeline);

    let lastVbId: string | undefined;
    let lastIbId: string | null | undefined;
    for (const item of draws) {
      const vb = this.ctx.buffers.get(item.mesh.vertexBufferId);
      if (vb === undefined) {
        continue;
      }
      if (lastVbId !== item.mesh.vertexBufferId) {
        renderPass.setVertexBuffer(0, vb);
        lastVbId = item.mesh.vertexBufferId;
      }
      const dynamicOffset = item.uniformSlot * BUILDING_DRAW_UNIFORM_STRIDE;
      renderPass.setBindGroup(0, bg, [dynamicOffset]);

      if (item.batch.indexed && item.mesh.indexBufferId !== null) {
        const ib = this.ctx.buffers.get(item.mesh.indexBufferId);
        if (ib === undefined) {
          continue;
        }
        if (lastIbId !== item.mesh.indexBufferId) {
          renderPass.setIndexBuffer(ib, "uint32");
          lastIbId = item.mesh.indexBufferId;
        }
        renderPass.drawIndexed(item.batch.count, 1, item.batch.first, 0, 0);
      } else {
        renderPass.draw(item.batch.count, 1, item.batch.first, 0);
      }
    }
  }

  /**
   * Lazily creates the depth-only debug render pipeline for `(colorFormat, depthFormat)`.
   *
   * @param colorFormat - Target colour attachment format (`"r8uint"`).
   * @param depthFormat - Target depth attachment format (`"depth32float"`).
   * @returns The depth-only pipeline, or `undefined` before `build()`.
   */
  private ensureDebugDepthPipeline(
    colorFormat: GPUTextureFormat,
    depthFormat: GPUTextureFormat,
  ): GPURenderPipeline | undefined {
    const key = `${colorFormat}:${depthFormat}`;
    if (this.debugDepthPipeline !== undefined && this.debugDepthPipelineKey === key) {
      return this.debugDepthPipeline;
    }
    if (this.shaderModule === undefined || this.layout === undefined) {
      return undefined;
    }
    const gpu = this.ctx.gpu;
    gpu.pushErrorScope("validation");
    this.debugDepthPipeline = gpu.createRenderPipeline({
      label: "buildings-debug-depth-pipeline",
      layout: gpu.createPipelineLayout({ bindGroupLayouts: [this.layout] }),
      vertex: {
        module: this.shaderModule,
        entryPoint: "vs_main",
        buffers: [
          {
            arrayStride: BUILDING_VERTEX_BYTES,
            stepMode: "vertex",
            attributes: [
              { shaderLocation: 0, offset: 0, format: "float32x3" },
              { shaderLocation: 1, offset: 12, format: "float32x2" },
              { shaderLocation: 2, offset: 20, format: "float32x3" },
              { shaderLocation: 3, offset: 32, format: "unorm8x4" },
            ],
          },
        ],
      },
      fragment: {
        module: this.shaderModule,
        entryPoint: "fs_depth_only",
        targets: [{ format: colorFormat, writeMask: 0 }],
      },
      primitive: { topology: "triangle-list", frontFace: "ccw", cullMode: "back" },
      depthStencil: { format: depthFormat, depthWriteEnabled: true, depthCompare: "greater-equal" },
    });
    this.debugDepthPipelineKey = key;
    this.reportValidation();
    return this.debugDepthPipeline;
  }

  /**
   * Lazily creates the `r32uint` picking render pipeline on first picking pass.
   *
   * @returns The picking pipeline, or `undefined` before `build()`.
   */
  private ensurePickPipeline(): GPURenderPipeline | undefined {
    if (this.pickPipeline !== undefined) {
      return this.pickPipeline;
    }
    if (this.shaderModule === undefined || this.layout === undefined) {
      return undefined;
    }
    const gpu = this.ctx.gpu;
    gpu.pushErrorScope("validation");
    this.pickPipeline = gpu.createRenderPipeline({
      label: "buildings-pick-pipeline",
      layout: gpu.createPipelineLayout({ bindGroupLayouts: [this.layout] }),
      vertex: {
        module: this.shaderModule,
        entryPoint: "vs_main",
        buffers: [
          {
            arrayStride: BUILDING_VERTEX_BYTES,
            stepMode: "vertex",
            attributes: [
              { shaderLocation: 0, offset: 0, format: "float32x3" },
              { shaderLocation: 1, offset: 12, format: "float32x2" },
              { shaderLocation: 2, offset: 20, format: "float32x3" },
              { shaderLocation: 3, offset: 32, format: "unorm8x4" },
            ],
          },
        ],
      },
      fragment: {
        module: this.shaderModule,
        entryPoint: pickFragmentEntryPoint(),
        targets: pickColorTargets(),
      },
      primitive: { topology: "triangle-list", frontFace: "ccw", cullMode: "back" },
      depthStencil: { format: this.ctx.depthFormat, depthWriteEnabled: true, depthCompare: "greater-equal" },
    });
    this.reportValidation();
    return this.pickPipeline;
  }

  /**
   * Touches core layer-owned resources in the registry LRU each frame.
   *
   * @returns `true` when all owned core resources remain registered.
   */
  touchOwned(): boolean {
    let ok = true;
    for (const id of [
      BUILDING_WHITE_STANDIN_ID,
      BUILDING_TEX_ARRAY_ID,
      BUILDING_FRAME_BUFFER_ID,
      BUILDING_DRAW_BUFFER_ID,
    ]) {
      if (this.ctx.registry.touch(id) === undefined) {
        ok = false;
      }
    }
    return ok;
  }

  /**
   * Releases all GPU buffers, textures, and registry entries owned by this adapter.
   */
  dispose(): void {
    for (const key of [...this.meshes.keys()]) {
      this.releaseMesh(key);
    }
    for (const id of [BUILDING_WHITE_STANDIN_ID, BUILDING_TEX_ARRAY_ID]) {
      this.ctx.textures.release(id);
      this.ctx.registry.remove(id);
    }
    for (const id of [BUILDING_FRAME_BUFFER_ID, BUILDING_DRAW_BUFFER_ID]) {
      this.ctx.buffers.release(id);
      this.ctx.registry.remove(id);
    }
    this.pipeline = undefined;
    this.pickPipeline = undefined;
    this.debugDepthPipeline = undefined;
    this.debugDepthPipelineKey = undefined;
    this.shaderModule = undefined;
    this.layout = undefined;
    this.sampler = undefined;
    this.bindGroup = undefined;
    this.boundTexture = undefined;
    this.scratchCanvas = undefined;
    this.scratchCtx = undefined;
  }

  /**
   * Returns the cached bind group, rebuilding it only when the bound texture object changes.
   *
   * @param frameBuf - Frame uniform buffer.
   * @param drawBuf - Dynamic draw uniform buffer.
   * @param texArray - Building texture array (or 1x1 white stand-in).
   * @returns Ready bind group.
   * @throws {Error} When called before {@link BuildingsGpu.build}.
   */
  private bindGroupFor(frameBuf: GPUBuffer, drawBuf: GPUBuffer, texArray: GPUTexture): GPUBindGroup {
    if (this.bindGroup !== undefined && this.boundTexture === texArray) {
      return this.bindGroup;
    }
    if (this.layout === undefined || this.sampler === undefined) {
      throw new Error("buildings bind group requested before build");
    }
    this.bindGroup = this.ctx.gpu.createBindGroup({
      label: "buildings-bind-group",
      layout: this.layout,
      entries: [
        { binding: 0, resource: { buffer: frameBuf, offset: 0, size: BUILDING_FRAME_UNIFORM_BYTES } },
        { binding: 1, resource: { buffer: drawBuf, offset: 0, size: 16 } },
        { binding: 2, resource: this.sampler },
        { binding: 3, resource: texArray.createView({ dimension: "2d-array" }) },
      ],
    });
    this.boundTexture = texArray;
    return this.bindGroup;
  }

  /**
   * Registers a descriptor in the registry or throws if the VRAM class budget cannot hold it.
   *
   * @param descriptor - Resource descriptor.
   * @throws {Error} When registration is rejected by the class VRAM budget.
   */
  private register(descriptor: ResourceDescriptor): void {
    if (!this.ctx.registry.register(descriptor)) {
      throw new Error(
        `GPU budget of class ${descriptor.class} cannot hold ${descriptor.id} (${String(descriptor.bytes)} bytes)`,
      );
    }
  }

  /**
   * Logs any pipeline validation error captured by the error scope.
   */
  private reportValidation(): void {
    this.ctx.gpu.popErrorScope().then(
      (error: GPUError | null) => {
        if (error !== null) {
          this.ctx.logger.error("buildings.gpu-validation", new Error(error.message), {
            resource: "buildings-pipeline",
          });
        }
      },
      (cause: unknown) => {
        this.ctx.logger.error("buildings.gpu-scope-failed", cause, { resource: "buildings-pipeline" });
      },
    );
  }
}

/**
 * Nearest-neighbour resizes an RGBA8 image into `(dstWidth, dstHeight)` so smaller building textures fill the full
 * `[0, 1]` UV space of a `512 x 512` texture-array slot without black padding.
 *
 * @param src - Source RGBA8 bytes.
 * @param srcWidth - Source width in texels.
 * @param srcHeight - Source height in texels.
 * @param dstWidth - Destination width in texels.
 * @param dstHeight - Destination height in texels.
 * @returns Resized RGBA8 buffer (`dstWidth * dstHeight * 4` bytes).
 */
function resizeRgba8Nearest(
  src: Uint8Array,
  srcWidth: number,
  srcHeight: number,
  dstWidth: number,
  dstHeight: number,
): Uint8Array {
  const out = new Uint8Array(dstWidth * dstHeight * 4);
  for (let dy = 0; dy < dstHeight; dy += 1) {
    const sy = Math.min(srcHeight - 1, Math.floor((dy * srcHeight) / dstHeight));
    const srcRow = sy * srcWidth * 4;
    const dstRow = dy * dstWidth * 4;
    for (let dx = 0; dx < dstWidth; dx += 1) {
      const sx = Math.min(srcWidth - 1, Math.floor((dx * srcWidth) / dstWidth));
      const sOff = srcRow + sx * 4;
      const dOff = dstRow + dx * 4;
      out[dOff] = src[sOff] ?? 0;
      out[dOff + 1] = src[sOff + 1] ?? 0;
      out[dOff + 2] = src[sOff + 2] ?? 0;
      out[dOff + 3] = src[sOff + 3] ?? 255;
    }
  }
  return out;
}
