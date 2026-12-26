/**
 * Read-only depth-only draw hook published by opaque geometry layers (for example buildings).
 * Debug overlay readbacks use this to seed their isolated depth buffer with the same occluders as the main frame
 * without cross-layer imports.
 */
export interface OpaqueDepthSource {
  /**
   * Records depth-only draws for this frame's opaque geometry into an open render pass targeting `depthFormat`
   * with colour attachment format `colorFormat` (colour writes disabled).
   *
   * @param renderPass - Open render pass encoder.
   * @param colorFormat - Format of the render pass colour attachment (for example `"r8uint"`).
   * @param depthFormat - Format of the render pass depth attachment (for example `"depth32float"`).
   */
  encodeDebugDepth(
    renderPass: GPURenderPassEncoder,
    colorFormat: GPUTextureFormat,
    depthFormat: GPUTextureFormat,
  ): void;
}
