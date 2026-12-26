// Maelstrom: lazy alpha-blended 3D funnel overlay pass using the baked client whirlpool textures.
//
// Drawn after the ocean backdrop only when `/tiles/world/maelstrom.png` is resident and the Maelstrom bounds intersect
// the view frustum. Reuses the 128-byte WaterUniform block, reading centre from `maelstrom.xy` and active radius from
// `outline.z` (while `maelstrom.z` stays `0` to suppress the flat procedural fallback in `water.wgsl`).

struct WaterUniform {
  inverse_view_projection: mat4x4<f32>,
  // xy: camera origin in yards, z: world extent in yards, w: world cells per axis (128).
  origin_world: vec4<f32>,
  // x: shader time in seconds (0 when frozen), y: detail (0 calm, 1 full), z: camera zoom, w: has_coast (0 or 1).
  time_params: vec4<f32>,
  // xy: Maelstrom centre in ADTs, z: procedural fallback radius (0 when overlay active), w: liquids texture width.
  maelstrom: vec4<f32>,
  // x: continent outline strength, y: outline max zoom, z: overlay Maelstrom radius in ADTs (0 when off), w: unused.
  outline: vec4<f32>,
};

struct VertexOutput {
  @builtin(position) position: vec4<f32>,
  @location(0) near_clip: vec4<f32>,
  @location(1) mid_clip: vec4<f32>,
};

@group(0) @binding(0) var<uniform> water: WaterUniform;
@group(0) @binding(1) var maelstrom_sampler: sampler;
@group(0) @binding(2) var maelstrom_tex: texture_2d<f32>;

const MAELSTROM_FUNNEL_DEPTH_YD: f32 = 550.0;
const TWO_PI: f32 = 6.2831853;

@vertex
fn vs_main(@builtin(vertex_index) vertex: u32) -> VertexOutput {
  var corners = array<vec2<f32>, 3>(
    vec2<f32>(-1.0, -1.0),
    vec2<f32>(3.0, -1.0),
    vec2<f32>(-1.0, 3.0),
  );
  let corner = corners[vertex];
  var out: VertexOutput;
  out.position = vec4<f32>(corner, 0.0, 1.0);
  out.near_clip = water.inverse_view_projection * vec4<f32>(corner, 1.0, 1.0);
  out.mid_clip = water.inverse_view_projection * vec4<f32>(corner, 0.5, 1.0);
  return out;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
  let radius = water.outline.z;
  if (radius <= 0.0) {
    discard;
  }

  let near = input.near_clip.xyz / input.near_clip.w;
  let mid = input.mid_clip.xyz / input.mid_clip.w;
  let direction = mid - near;

  let parallel = abs(direction.z) < 1e-9;
  let t = -near.z / select(direction.z, 1.0, parallel);
  if (parallel || t < 0.0) {
    discard;
  }

  let ground = near + direction * t;
  let world_yards = ground.xy + water.origin_world.xy;
  let world_uv = world_yards / water.origin_world.z;
  if (world_uv.x < 0.0 || world_uv.y < 0.0 || world_uv.x > 1.0 || world_uv.y > 1.0) {
    discard;
  }

  let v_world = world_uv * water.origin_world.w;
  let rel = v_world - water.maelstrom.xy;
  let inv_r = 1.0 / radius;
  let u_vec = rel * inv_r;
  let u_dot = dot(u_vec, u_vec);
  if (u_dot >= 1.0) {
    discard;
  }

  // Closed-form ray-paraboloid intersection: z(r) = -depth * (1 - (r / R)^2).
  var hit_rel = rel;
  let adt_per_yd = water.origin_world.w / water.origin_world.z;
  if (direction.z < -1e-6) {
    let step_xy_yd = direction.xy / (-direction.z);
    if (dot(step_xy_yd, step_xy_yd) > 1e-4) {
      let v_vec = step_xy_yd * (adt_per_yd * inv_r);
      let depth = MAELSTROM_FUNNEL_DEPTH_YD;
      let qa = depth * dot(v_vec, v_vec);
      let qb = 1.0 + 2.0 * depth * dot(u_vec, v_vec);
      let qc = -depth * max(0.0, 1.0 - u_dot);
      let disc = max(0.0, qb * qb - 4.0 * qa * qc);
      let sqrt_disc = sqrt(disc);
      var hit_d = 0.0;
      if (qb > 0.0) {
        hit_d = (-2.0 * qc) / max(qb + sqrt_disc, 1e-6);
      } else if (qa > 1e-9) {
        hit_d = (-qb + sqrt_disc) / (2.0 * qa);
      }
      hit_rel = rel + step_xy_yd * (adt_per_yd * hit_d);
    }
  }

  let hit_dist = length(hit_rel);
  let hit_nr = clamp(hit_dist * inv_r, 0.0, 1.0);

  // Analytical inward bowl normal lit by the NW sun direction.
  let radius_yd = max(radius * (water.origin_world.z / water.origin_world.w), 1.0);
  let dz_dr = (2.0 * MAELSTROM_FUNNEL_DEPTH_YD * hit_nr) / radius_yd;
  let radial_dir = hit_rel / max(hit_dist, 1e-5);
  let normal = normalize(vec3<f32>(-radial_dir.x * dz_dr, -radial_dir.y * dz_dr, 1.0));
  let sun_dir = normalize(vec3<f32>(-0.45, -0.45, 0.77));
  let raw_ndotl = clamp(dot(normal, sun_dir), 0.0, 1.0);
  let lit = clamp(1.0 + (raw_ndotl - 0.77) * 1.8, 0.62, 1.26);
  let throat = mix(0.72, 1.0, smoothstep(0.08, 0.70, hit_nr));

  let u_time = water.time_params.x;
  let u_detail = water.time_params.y;
  var angle = 0.0;
  if (hit_dist > 1e-5) {
    angle = atan2(hit_rel.y, hit_rel.x);
  }
  let twist = 5.4 * pow(max(0.0, 1.0 - hit_nr), 1.35);
  let spin = u_time * 0.14;

  // Sample seamless polar-wrapped client whirlpool textures (zero atan2 seam via integer angular repeats).
  let u_ang = angle / TWO_PI + 0.5;
  let uv1 = vec2<f32>(hit_nr * 2.4 + u_time * 0.075, u_ang * 3.0 + twist * 0.34 - spin * 0.95);
  let uv2 = vec2<f32>(hit_nr * 3.8 + u_time * 0.115 + 0.37, u_ang * 5.0 + twist * 0.52 - spin * 1.45);
  let uv_hl1 = vec2<f32>(hit_nr, u_ang * 3.0 + twist * 0.42 - spin * 1.15);
  let uv_hl2 = vec2<f32>(clamp(hit_nr * 1.08 - 0.04, 0.0, 1.0), u_ang * 4.0 + twist * 0.28 - spin * 0.72 + 0.31);

  let w1 = textureSampleLevel(maelstrom_tex, maelstrom_sampler, uv1, 0.0).r;
  let w2 = textureSampleLevel(maelstrom_tex, maelstrom_sampler, uv2, 0.0).g;
  let hl1 = textureSampleLevel(maelstrom_tex, maelstrom_sampler, uv_hl1, 0.0).b;
  let hl2 = textureSampleLevel(maelstrom_tex, maelstrom_sampler, uv_hl2, 0.0).b;
  let wave = w1 * 0.62 + w2 * 0.38;
  let hl = clamp(hl1 + hl2 * 0.55, 0.0, 1.0);

  let wall_deep = vec3<f32>(0.025, 0.14, 0.21);
  let wall_mid = vec3<f32>(0.12, 0.42, 0.50);
  let wall_crest = vec3<f32>(0.32, 0.72, 0.76);
  var vortex_col = mix(wall_deep, wall_mid, smoothstep(0.18, 0.62, wave));
  vortex_col = mix(vortex_col, wall_crest, smoothstep(0.60, 0.96, wave));
  vortex_col = vortex_col * lit * throat;

  let foam_blend = smoothstep(0.08, 0.78, hl)
    * smoothstep(0.05, 0.18, hit_nr)
    * 0.78
    * mix(0.35, 1.0, u_detail);
  vortex_col = mix(vortex_col, vec3<f32>(0.76, 0.92, 0.94), foam_blend);

  let mask = smoothstep(1.0, 0.18, hit_nr);
  let eye = smoothstep(0.24, 0.03, hit_nr);
  vortex_col = mix(vortex_col, vec3<f32>(0.015, 0.065, 0.11), eye);

  let alpha = clamp(max(mask, eye), 0.0, 1.0);
  return vec4<f32>(vortex_col, alpha);
}
