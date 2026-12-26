// Buildings: lit opaque WMB2 building geometry in both 2D and 2.5D.
//
// Vertex positions are stored in tile-local yards (x east, y south, z_yards raw height).
// The vertex shader shifts XY by the tile's camera-relative origin offset (computed in float64 on CPU)
// and scales Z by `tiltFactor * TERRAIN_EXAGGERATION` (0 in 2D, full height at max tilt).
// Lambert shading uses the same sun azimuth (315 deg) and elevation (45 deg) as the terrain layer.

struct FrameUniforms {
  view_projection: mat4x4<f32>,
  // x: vertical exaggeration, y: tilt factor (0 in 2D, 1 at max tilt), z: unused, w: unused.
  params: vec4<f32>,
  // Unit vector from the ground towards the sun, z up.
  sun: vec4<f32>,
};

struct DrawUniforms {
  // xy: tile origin minus camera origin (yards), z: texture array layer (< 0 = untextured vertex colour fallback), w: pick id bits (u32).
  offset_tex: vec4<f32>,
};

struct BuildingVertex {
  @location(0) position: vec3<f32>,
  @location(1) uv: vec2<f32>,
  @location(2) normal: vec3<f32>,
  @location(3) color: vec4<f32>,
};

struct VertexOutput {
  @builtin(position) position: vec4<f32>,
  @location(0) uv: vec2<f32>,
  @location(1) normal: vec3<f32>,
  @location(2) color: vec3<f32>,
  @location(3) @interpolate(flat) tex_layer: i32,
  @location(4) @interpolate(flat) pick_id: u32,
};

@group(0) @binding(0) var<uniform> frame: FrameUniforms;
@group(0) @binding(1) var<uniform> draw: DrawUniforms;
@group(0) @binding(2) var tex_sampler: sampler;
@group(0) @binding(3) var tex_array: texture_2d_array<f32>;

@vertex
fn vs_main(input: BuildingVertex) -> VertexOutput {
  let height_scale = frame.params.x * frame.params.y;
  let world_xy = draw.offset_tex.xy + input.position.xy;
  let world_z = input.position.z * height_scale;

  var out: VertexOutput;
  out.position = frame.view_projection * vec4<f32>(world_xy, world_z, 1.0);
  out.uv = input.uv;
  out.normal = input.normal;
  out.color = input.color.rgb;
  out.tex_layer = i32(round(draw.offset_tex.z));
  out.pick_id = bitcast<u32>(draw.offset_tex.w);
  return out;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
  let texel = textureSample(tex_array, tex_sampler, input.uv, u32(max(input.tex_layer, 0)));
  var base = input.color;
  if (input.tex_layer >= 0) {
    if (texel.a < 0.5) {
      discard;
    }
    base = texel.rgb;
  }
  let n_len = length(input.normal);
  var n = vec3<f32>(0.0, 0.0, 1.0);
  if (n_len > 1e-4) {
    n = input.normal / n_len;
  }
  let lambert = max(dot(n, frame.sun.xyz), 0.0);
  let shade = 0.42 + 0.58 * lambert;
  return vec4<f32>(base * shade, 1.0);
}

@fragment
fn fs_pick(input: VertexOutput) -> @location(0) vec4<u32> {
  let texel = textureSample(tex_array, tex_sampler, input.uv, u32(max(input.tex_layer, 0)));
  if (input.tex_layer >= 0) {
    if (texel.a < 0.5) {
      discard;
    }
  }
  return vec4<u32>(input.pick_id, 0u, 0u, 0u);
}

struct PickDepthOutput {
  @location(0) id: vec4<u32>,
  @location(1) depth: f32,
}

@fragment
fn fs_pick_depth(input: VertexOutput) -> PickDepthOutput {
  let texel = textureSample(tex_array, tex_sampler, input.uv, u32(max(input.tex_layer, 0)));
  if (input.tex_layer >= 0) {
    if (texel.a < 0.5) {
      discard;
    }
  }
  var out: PickDepthOutput;
  out.id = vec4<u32>(input.pick_id, 0u, 0u, 0u);
  out.depth = input.position.z;
  return out;
}

@fragment
fn fs_depth_only(input: VertexOutput) -> @location(0) u32 {
  let texel = textureSample(tex_array, tex_sampler, input.uv, u32(max(input.tex_layer, 0)));
  if (input.tex_layer >= 0) {
    if (texel.a < 0.5) {
      discard;
    }
  }
  return 0u;
}
