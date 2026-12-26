//! Per-vertex ambient occlusion of the impostor baker: port of `_vertex_ao` in `importer/src/wowmap_import/impostor.py`.
//!
//! The Python function draws its hemisphere rays from `np.random.default_rng(20261206)` and traces them with trimesh's
//! embreex intersector. This module provides both pieces in Rust:
//! - [`NumpyRng`] reproduces numpy's `SeedSequence` (entropy mixing and `generate_state`), the `PCG64` bit generator
//!   (XSL-RR 128/64 output) and the `random()` conversion to 53-bit doubles;
//! - [`TriangleBvh`] is a median-split BVH over `f32` triangles, with the Möller–Trumbore test in `f32`, double-sided and
//!   inclusive on the edges. It answers the same `intersects_first` question as embree for the occlusion test.
//!
//! The random numbers are drawn sequentially, all `u` values first and then all `v` values, as in Python. The ray tests
//! run one vertex at a time (the crate stays thread-free); each vertex writes only its own count, so the output is
//! deterministic.

use std::cmp::Ordering;

use crate::error::EncodeError;

/// Hemisphere rays per vertex for the baked ambient occlusion (`AO_RAYS` in the Python baker).
pub const AO_RAYS: usize = 12;

/// Seed of the random stream of the occlusion rays (`np.random.default_rng(20261206)`).
pub const AO_SEED: u32 = 20_261_206;

/// Number of 32-bit words in the `SeedSequence` entropy pool (numpy `DEFAULT_POOL_SIZE`).
const POOL_SIZE: usize = 4;

/// numpy `SeedSequence` `INIT_A`, the starting hash constant of the entropy mix.
const INIT_A: u32 = 0x43b0_d7e5;

/// numpy `SeedSequence` `MULT_A`, the multiplier of the entropy hash constant.
const MULT_A: u32 = 0x931e_8875;

/// numpy `SeedSequence` `INIT_B`, the starting hash constant of `generate_state`.
const INIT_B: u32 = 0x8b51_f9dd;

/// numpy `SeedSequence` `MULT_B`, the multiplier of the `generate_state` hash constant.
const MULT_B: u32 = 0x58f3_8ded;

/// numpy `SeedSequence` `MIX_MULT_L`.
const MIX_MULT_L: u32 = 0xca01_f9dd;

/// numpy `SeedSequence` `MIX_MULT_R`.
const MIX_MULT_R: u32 = 0x4973_f715;

/// Right shift of the `SeedSequence` xor-shift steps (half of the 32-bit width).
const XSHIFT: u32 = 16;

/// PCG64 128-bit LCG multiplier (`PCG_DEFAULT_MULTIPLIER_128`).
const PCG_MULTIPLIER: u128 = 0x2360_ED05_1FC6_5DA4_4385_DF64_9FCC_F645;

/// Divisor that maps a 64-bit draw to `[0, 1)` with 53 random bits (numpy `next_double`).
const DOUBLE_DIVISOR: f64 = 9_007_199_254_740_992.0;

/// Largest number of triangles stored in one BVH leaf.
const LEAF_TRIANGLES: usize = 4;

/// Relative padding added to every BVH box so that grazing rays are never culled by rounding.
const BOX_PADDING: f32 = 1e-5;

/// One hashing step of the numpy `SeedSequence` (`hashmix`).
///
/// # Arguments
///
/// * `value` - The 32-bit word to hash.
/// * `hash_const` - The running hash constant, advanced in place.
///
/// # Returns
///
/// The hashed word.
fn hashmix(value: u32, hash_const: &mut u32) -> u32 {
    let mut mixed = value ^ *hash_const;
    *hash_const = hash_const.wrapping_mul(MULT_A);
    mixed = mixed.wrapping_mul(*hash_const);
    mixed ^ (mixed >> XSHIFT)
}

/// Combines two pool words (numpy `SeedSequence` `mix`).
///
/// # Arguments
///
/// * `x` - The pool word being updated.
/// * `y` - The hashed word that is mixed in.
///
/// # Returns
///
/// The new pool word.
fn mix(x: u32, y: u32) -> u32 {
    let mut result = MIX_MULT_L
        .wrapping_mul(x)
        .wrapping_sub(MIX_MULT_R.wrapping_mul(y));
    result ^= result >> XSHIFT;
    result
}

/// Generates 32-bit state words from one 32-bit entropy word, as numpy `SeedSequence(entropy).generate_state(words)`.
///
/// # Arguments
///
/// * `entropy` - The integer seed, below `2^32` (one entropy word).
/// * `words` - Number of 32-bit words to produce.
///
/// # Returns
///
/// The `words` state words, in order.
fn generate_state_u32(entropy: u32, words: usize) -> Vec<u32> {
    let mut pool = [0u32; POOL_SIZE];
    let mut hash_const = INIT_A;
    for (position, slot) in pool.iter_mut().enumerate() {
        let value = if position == 0 { entropy } else { 0 };
        *slot = hashmix(value, &mut hash_const);
    }
    for source in 0..POOL_SIZE {
        for destination in 0..POOL_SIZE {
            if source != destination {
                let hashed = hashmix(pool[source], &mut hash_const);
                pool[destination] = mix(pool[destination], hashed);
            }
        }
    }
    let mut out = Vec::with_capacity(words);
    let mut hash_const = INIT_B;
    for position in 0..words {
        let mut value = pool[position % POOL_SIZE];
        value ^= hash_const;
        hash_const = hash_const.wrapping_mul(MULT_B);
        value = value.wrapping_mul(hash_const);
        value ^= value >> XSHIFT;
        out.push(value);
    }
    out
}

/// numpy `default_rng(seed)`: a PCG64 bit generator seeded through a `SeedSequence`, with the `random()` conversion.
#[derive(Debug, Clone)]
pub struct NumpyRng {
    /// 128-bit LCG state.
    state: u128,
    /// 128-bit LCG increment (always odd).
    inc: u128,
}

impl NumpyRng {
    /// Creates the generator the Python baker gets from `np.random.default_rng(seed)`.
    ///
    /// The `SeedSequence` produces eight 32-bit words, which are paired little-endian into four 64-bit words. The first two
    /// seed the 128-bit state (high word first) and the last two give the stream increment, as numpy's `pcg64_set_seed`
    /// does.
    ///
    /// # Arguments
    ///
    /// * `seed` - The integer seed. Values are used as one 32-bit entropy word.
    ///
    /// # Returns
    ///
    /// The generator, ready to draw.
    #[must_use]
    pub fn default_rng(seed: u32) -> Self {
        let words32 = generate_state_u32(seed, 8);
        let mut words64 = [0u64; 4];
        for (position, word) in words64.iter_mut().enumerate() {
            let low = u64::from(words32[2 * position]);
            let high = u64::from(words32[2 * position + 1]);
            *word = low | (high << 32);
        }
        let seed_value = (u128::from(words64[0]) << 64) | u128::from(words64[1]);
        let init_seq = (u128::from(words64[2]) << 64) | u128::from(words64[3]);
        let mut rng = NumpyRng {
            state: 0,
            inc: (init_seq << 1) | 1,
        };
        rng.step();
        rng.state = rng.state.wrapping_add(seed_value);
        rng.step();
        rng
    }

    /// Advances the 128-bit LCG by one step.
    fn step(&mut self) {
        self.state = self
            .state
            .wrapping_mul(PCG_MULTIPLIER)
            .wrapping_add(self.inc);
    }

    /// Draws the next 64-bit value (PCG64 XSL-RR 128/64 output, as numpy's `next_uint64`).
    ///
    /// # Returns
    ///
    /// The next pseudo-random `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.step();
        let state = self.state;
        let folded = ((state >> 64) as u64) ^ (state as u64);
        let rotation = (state >> 122) as u32;
        folded.rotate_right(rotation)
    }

    /// Draws the next double in `[0, 1)` (numpy `Generator.random()`).
    ///
    /// # Returns
    ///
    /// `(next_u64() >> 11) / 2^53`.
    pub fn next_double(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / DOUBLE_DIVISOR
    }
}

/// Axis-aligned box and triangle ranges of one BVH node.
#[derive(Debug, Clone, Copy)]
struct Node {
    /// Lower corner of the padded box.
    min: [f32; 3],
    /// Upper corner of the padded box.
    max: [f32; 3],
    /// Leaf: first triangle in the sorted order. Inner node: left child index.
    first_or_left: u32,
    /// Leaf: number of triangles (greater than zero). Inner node: zero.
    count: u32,
    /// Inner node: right child index. Unused by leaves.
    right: u32,
}

/// A triangle prepared for the median-split build, with its original index.
#[derive(Debug, Clone, Copy)]
struct Primitive {
    /// Index of the triangle in the caller's array.
    index: u32,
    /// Lower corner of the triangle box.
    min: [f32; 3],
    /// Upper corner of the triangle box.
    max: [f32; 3],
    /// Centre of the triangle box.
    centre: [f32; 3],
}

/// A median-split bounding volume hierarchy over triangles, with an embree-style occlusion query.
#[derive(Debug, Clone)]
pub struct TriangleBvh {
    /// Nodes; node 0 is the root when the hierarchy is not empty.
    nodes: Vec<Node>,
    /// Triangle vertices in leaf order.
    triangles: Vec<[[f32; 3]; 3]>,
    /// Original triangle index of every entry of `triangles`.
    indices: Vec<u32>,
}

impl TriangleBvh {
    /// Builds the hierarchy over the given triangles.
    ///
    /// Triangles are split at the median of their box centres along the axis of largest spread; ties are resolved by the
    /// original index, so the hierarchy is the same on every run.
    ///
    /// # Arguments
    ///
    /// * `triangles` - Triangle vertices in `f32`, the precision embree uses.
    ///
    /// # Returns
    ///
    /// The hierarchy. It is empty when `triangles` is empty.
    #[must_use]
    pub fn new(triangles: &[[[f32; 3]; 3]]) -> Self {
        let mut primitives: Vec<Primitive> = triangles
            .iter()
            .enumerate()
            .map(|(position, corners)| {
                let (min, max) = bounds_of(corners);
                let centre = [
                    (min[0] + max[0]) * 0.5,
                    (min[1] + max[1]) * 0.5,
                    (min[2] + max[2]) * 0.5,
                ];
                Primitive {
                    index: position as u32,
                    min,
                    max,
                    centre,
                }
            })
            .collect();
        let mut nodes = Vec::new();
        let mut order = Vec::with_capacity(primitives.len());
        if !primitives.is_empty() {
            build_node(&mut primitives, &mut nodes, &mut order);
        }
        let triangles_sorted = order
            .iter()
            .map(|index| triangles.get(*index as usize).copied().unwrap_or_default())
            .collect();
        TriangleBvh {
            nodes,
            triangles: triangles_sorted,
            indices: order,
        }
    }

    /// Finds the nearest triangle hit by a ray.
    ///
    /// The test is double-sided, and a hit must lie at a distance greater than zero, as embree's default ray does.
    ///
    /// # Arguments
    ///
    /// * `origin` - Ray origin in yards.
    /// * `direction` - Ray direction; need not be normalised.
    ///
    /// # Returns
    ///
    /// The original index of the nearest triangle and its distance along the ray, or `None` when nothing is hit.
    #[must_use]
    pub fn first_hit(&self, origin: [f32; 3], direction: [f32; 3]) -> Option<(u32, f32)> {
        let mut best: Option<(u32, f32)> = None;
        let mut best_distance = f32::INFINITY;
        self.traverse(
            origin,
            direction,
            |sorted, distance| {
                if distance < best_distance {
                    best_distance = distance;
                    best = self.indices.get(sorted).map(|index| (*index, distance));
                }
                false
            },
            true,
        );
        best
    }

    /// Tells whether a ray hits any triangle at a distance greater than zero.
    ///
    /// This is the question the ambient occlusion asks, and it stops at the first hit.
    ///
    /// # Arguments
    ///
    /// * `origin` - Ray origin in yards.
    /// * `direction` - Ray direction; need not be normalised.
    ///
    /// # Returns
    ///
    /// `true` when some triangle is hit.
    #[must_use]
    pub fn is_occluded(&self, origin: [f32; 3], direction: [f32; 3]) -> bool {
        let mut hit = false;
        self.traverse(
            origin,
            direction,
            |_, _| {
                hit = true;
                true
            },
            false,
        );
        hit
    }

    /// Visits the triangles a ray hits, pruning boxes the ray misses.
    ///
    /// # Arguments
    ///
    /// * `origin` - Ray origin.
    /// * `direction` - Ray direction.
    /// * `visit` - Called with the sorted index and the distance of each hit. Returning `true` stops the traversal.
    /// * `nearest` - When true, a box is only entered if it starts before the nearest hit found so far.
    fn traverse(
        &self,
        origin: [f32; 3],
        direction: [f32; 3],
        mut visit: impl FnMut(usize, f32) -> bool,
        nearest: bool,
    ) {
        if self.nodes.is_empty() {
            return;
        }
        let mut stack: Vec<u32> = Vec::with_capacity(64);
        stack.push(0);
        let mut limit = f32::INFINITY;
        while let Some(node_index) = stack.pop() {
            let Some(node) = self.nodes.get(node_index as usize) else {
                continue;
            };
            let Some(entry) = box_entry(node, origin, direction) else {
                continue;
            };
            if nearest && entry > limit {
                continue;
            }
            if node.count > 0 {
                let first = node.first_or_left as usize;
                for sorted in first..first + node.count as usize {
                    let Some(corners) = self.triangles.get(sorted) else {
                        continue;
                    };
                    if let Some(distance) = intersect_triangle(origin, direction, corners) {
                        if nearest {
                            limit = limit.min(distance);
                        }
                        if visit(sorted, distance) {
                            return;
                        }
                    }
                }
            } else {
                stack.push(node.right);
                stack.push(node.first_or_left);
            }
        }
    }
}

/// Computes the axis-aligned box of one triangle, padded by [`BOX_PADDING`].
///
/// # Arguments
///
/// * `corners` - The three vertices.
///
/// # Returns
///
/// `(min, max)` corners of the padded box.
fn bounds_of(corners: &[[f32; 3]; 3]) -> ([f32; 3], [f32; 3]) {
    let mut min = corners[0];
    let mut max = corners[0];
    for corner in &corners[1..] {
        for axis in 0..3 {
            min[axis] = min[axis].min(corner[axis]);
            max[axis] = max[axis].max(corner[axis]);
        }
    }
    pad_box(min, max)
}

/// Grows a box by [`BOX_PADDING`] of its size on every side, plus a small absolute margin.
///
/// # Arguments
///
/// * `min` - Lower corner.
/// * `max` - Upper corner.
///
/// # Returns
///
/// The padded `(min, max)` corners.
fn pad_box(min: [f32; 3], max: [f32; 3]) -> ([f32; 3], [f32; 3]) {
    let mut padded_min = min;
    let mut padded_max = max;
    for axis in 0..3 {
        let margin = (max[axis] - min[axis]) * BOX_PADDING + 1e-6;
        padded_min[axis] = min[axis] - margin;
        padded_max[axis] = max[axis] + margin;
    }
    (padded_min, padded_max)
}

/// Recursively builds the hierarchy below one set of primitives.
///
/// # Arguments
///
/// * `primitives` - The primitives of this subtree; reordered in place.
/// * `nodes` - The node list; the new node is appended.
/// * `order` - The leaf order of original indices; leaf triangles are appended.
///
/// # Returns
///
/// The index of the node created for this subtree.
fn build_node(primitives: &mut [Primitive], nodes: &mut Vec<Node>, order: &mut Vec<u32>) -> u32 {
    let node_index = nodes.len() as u32;
    let mut min = primitives[0].min;
    let mut max = primitives[0].max;
    let mut centre_min = primitives[0].centre;
    let mut centre_max = primitives[0].centre;
    for primitive in &primitives[1..] {
        for axis in 0..3 {
            min[axis] = min[axis].min(primitive.min[axis]);
            max[axis] = max[axis].max(primitive.max[axis]);
            centre_min[axis] = centre_min[axis].min(primitive.centre[axis]);
            centre_max[axis] = centre_max[axis].max(primitive.centre[axis]);
        }
    }
    let (min, max) = pad_box(min, max);
    nodes.push(Node {
        min,
        max,
        first_or_left: 0,
        count: 0,
        right: 0,
    });
    if primitives.len() <= LEAF_TRIANGLES {
        let first = order.len() as u32;
        order.extend(primitives.iter().map(|primitive| primitive.index));
        nodes[node_index as usize] = Node {
            min,
            max,
            first_or_left: first,
            count: primitives.len() as u32,
            right: 0,
        };
        return node_index;
    }
    let spread = [
        centre_max[0] - centre_min[0],
        centre_max[1] - centre_min[1],
        centre_max[2] - centre_min[2],
    ];
    let axis = if spread[0] >= spread[1] && spread[0] >= spread[2] {
        0
    } else if spread[1] >= spread[2] {
        1
    } else {
        2
    };
    let middle = primitives.len() / 2;
    primitives.select_nth_unstable_by(middle, |left, right| {
        left.centre[axis]
            .partial_cmp(&right.centre[axis])
            .unwrap_or(Ordering::Equal)
            .then(left.index.cmp(&right.index))
    });
    let (left_half, right_half) = primitives.split_at_mut(middle);
    let left = build_node(left_half, nodes, order);
    let right = build_node(right_half, nodes, order);
    nodes[node_index as usize] = Node {
        min,
        max,
        first_or_left: left,
        count: 0,
        right,
    };
    node_index
}

/// Returns the distance at which a ray enters a node's box, when the ray meets the box at a distance of zero or more.
///
/// # Arguments
///
/// * `node` - The node whose box is tested.
/// * `origin` - Ray origin.
/// * `direction` - Ray direction.
///
/// # Returns
///
/// The entry distance clamped to zero, or `None` when the ray misses the box.
fn box_entry(node: &Node, origin: [f32; 3], direction: [f32; 3]) -> Option<f32> {
    let mut near = 0.0_f32;
    let mut far = f32::INFINITY;
    for axis in 0..3 {
        if direction[axis] == 0.0 {
            if origin[axis] < node.min[axis] || origin[axis] > node.max[axis] {
                return None;
            }
            continue;
        }
        let inverse = 1.0 / direction[axis];
        let first = (node.min[axis] - origin[axis]) * inverse;
        let second = (node.max[axis] - origin[axis]) * inverse;
        near = near.max(first.min(second));
        far = far.min(first.max(second));
    }
    (near <= far).then_some(near)
}

/// Möller–Trumbore ray and triangle test in `f32`, double-sided and inclusive on the edges.
///
/// # Arguments
///
/// * `origin` - Ray origin.
/// * `direction` - Ray direction.
/// * `corners` - The triangle vertices.
///
/// # Returns
///
/// The distance along the ray when the triangle is hit at a distance greater than zero, otherwise `None`.
fn intersect_triangle(
    origin: [f32; 3],
    direction: [f32; 3],
    corners: &[[f32; 3]; 3],
) -> Option<f32> {
    let edge1 = sub3(corners[1], corners[0]);
    let edge2 = sub3(corners[2], corners[0]);
    let p = cross3_f32(direction, edge2);
    let determinant = dot3_f32(edge1, p);
    if determinant == 0.0 || !determinant.is_finite() {
        return None;
    }
    let inverse = 1.0 / determinant;
    let offset = sub3(origin, corners[0]);
    let u = dot3_f32(offset, p) * inverse;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = cross3_f32(offset, edge1);
    let v = dot3_f32(direction, q) * inverse;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let distance = dot3_f32(edge2, q) * inverse;
    (distance > 0.0).then_some(distance)
}

/// Subtracts two `f32` vectors.
///
/// # Arguments
///
/// * `a` - Minuend.
/// * `b` - Subtrahend.
///
/// # Returns
///
/// `a - b`.
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

/// Dot product of two `f32` vectors.
///
/// # Arguments
///
/// * `a` - First vector.
/// * `b` - Second vector.
///
/// # Returns
///
/// `a · b`.
fn dot3_f32(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Cross product of two `f32` vectors.
///
/// # Arguments
///
/// * `a` - First vector.
/// * `b` - Second vector.
///
/// # Returns
///
/// `a × b`.
fn cross3_f32(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Cross product of two `f64` vectors.
///
/// # Arguments
///
/// * `a` - First vector.
/// * `b` - Second vector.
///
/// # Returns
///
/// `a × b`.
fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Length of an `f64` vector, `sqrt(x² + y² + z²)`.
///
/// # Arguments
///
/// * `v` - The vector.
///
/// # Returns
///
/// The Euclidean length.
fn length3(v: [f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

/// Compares two points lexicographically, as `np.unique(axis=0)` sorts rows.
///
/// # Arguments
///
/// * `a` - First point.
/// * `b` - Second point.
///
/// # Returns
///
/// The ordering of the first differing component. NaN components compare equal.
fn compare_points(a: [f64; 3], b: [f64; 3]) -> Ordering {
    for axis in 0..3 {
        let ordering = a[axis].partial_cmp(&b[axis]).unwrap_or(Ordering::Equal);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

/// Computes the per-corner ambient visibility of a triangle mesh.
///
/// Every unique vertex casts `rays` cosine-weighted rays around its averaged outward normal. The visibility is the
/// fraction of rays that escape: `1 - occluded / rays`. Each corner gets the visibility of its vertex.
///
/// # Arguments
///
/// * `positions` - Per-corner positions in yards, three corners per face (corner `3k + c` belongs to face `k`).
/// * `face_normals` - Outward unit normal of each face, `f32` as the baker stores them.
/// * `rays` - Rays per vertex, at least one.
///
/// # Returns
///
/// The visibility of every corner in `[0, 1]`, in corner order. Empty when there are no corners.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `rays` is zero or the corner count is not three times the face count.
pub fn vertex_ao(
    positions: &[[f32; 3]],
    face_normals: &[[f32; 3]],
    rays: usize,
) -> Result<Vec<f32>, EncodeError> {
    if rays == 0 {
        return Err(EncodeError::InvalidInput(
            "ambient occlusion needs at least one ray per vertex".to_owned(),
        ));
    }
    if positions.is_empty() {
        return Ok(Vec::new());
    }
    if positions.len() != 3 * face_normals.len() {
        return Err(EncodeError::InvalidInput(format!(
            "ambient occlusion needs three corners per face: {} corners for {} faces",
            positions.len(),
            face_normals.len()
        )));
    }

    let corners: Vec<[f64; 3]> = positions
        .iter()
        .map(|p| [f64::from(p[0]), f64::from(p[1]), f64::from(p[2])])
        .collect();
    let mut order: Vec<usize> = (0..corners.len()).collect();
    order.sort_by(|a, b| compare_points(corners[*a], corners[*b]).then(a.cmp(b)));
    let mut unique: Vec<[f64; 3]> = Vec::new();
    let mut inverse = vec![0_usize; corners.len()];
    for corner in order {
        let point = corners[corner];
        let duplicate = unique.last().is_some_and(|last| *last == point);
        if !duplicate {
            unique.push(point);
        }
        inverse[corner] = unique.len().saturating_sub(1);
    }
    let count = unique.len();
    let faces: Vec<[usize; 3]> = inverse
        .chunks_exact(3)
        .map(|chunk| [chunk[0], chunk[1], chunk[2]])
        .collect();

    let mut vertex_normals = vec![[0.0_f64; 3]; count];
    for corner in 0..3 {
        for (face, normal) in faces.iter().zip(face_normals) {
            let target = &mut vertex_normals[face[corner]];
            for axis in 0..3 {
                target[axis] += f64::from(normal[axis]);
            }
        }
    }
    let mut degenerate = vec![false; count];
    for (vertex, normal) in vertex_normals.iter_mut().enumerate() {
        let length = length3(*normal);
        degenerate[vertex] = length <= 1e-9;
        let divisor = if length > 1e-9 { length } else { 1.0 };
        for axis in 0..3 {
            normal[axis] /= divisor;
        }
        if degenerate[vertex] {
            *normal = [0.0, 0.0, 1.0];
        }
    }

    let draws = count * rays;
    let mut rng = NumpyRng::default_rng(AO_SEED);
    let u_values: Vec<f64> = (0..draws).map(|_| rng.next_double()).collect();
    let v_values: Vec<f64> = (0..draws).map(|_| rng.next_double()).collect();

    let extent = if count == 0 {
        1.0
    } else {
        let mut low = [f64::INFINITY; 3];
        let mut high = [f64::NEG_INFINITY; 3];
        for point in &unique {
            for axis in 0..3 {
                low[axis] = low[axis].min(point[axis]);
                high[axis] = high[axis].max(point[axis]);
            }
        }
        (0..3)
            .map(|axis| high[axis] - low[axis])
            .fold(f64::NEG_INFINITY, f64::max)
    };
    let epsilon = 1e-3_f64.max(extent * 0.002);

    let triangles: Vec<[[f32; 3]; 3]> = faces
        .iter()
        .map(|face| {
            [face[0], face[1], face[2]].map(|vertex| {
                let point = unique[vertex];
                [point[0] as f32, point[1] as f32, point[2] as f32]
            })
        })
        .collect();
    let bvh = TriangleBvh::new(&triangles);

    let occluded_counts: Vec<usize> = (0..count)
        .map(|vertex| {
            let normal = vertex_normals[vertex];
            let helper = if normal[2].abs() < 0.9 { 0.0 } else { 1.0 };
            let helper_vector = [helper, 0.0, 1.0 - helper];
            let mut tangent = cross3(helper_vector, normal);
            let tangent_length = length3(tangent).max(1e-9);
            for axis in 0..3 {
                tangent[axis] /= tangent_length;
            }
            let bitangent = cross3(normal, tangent);
            let base = unique[vertex];
            let origin_f64 = [
                base[0] + normal[0] * epsilon,
                base[1] + normal[1] * epsilon,
                base[2] + normal[2] * epsilon,
            ];
            let origin = [
                origin_f64[0] as f32,
                origin_f64[1] as f32,
                origin_f64[2] as f32,
            ];
            let mut occluded = 0_usize;
            for ray in 0..rays {
                let draw = vertex * rays + ray;
                let (Some(u), Some(v)) = (u_values.get(draw), v_values.get(draw)) else {
                    continue;
                };
                let radius = u.sqrt();
                let phi = 2.0 * std::f64::consts::PI * v;
                let local = [
                    radius * phi.cos(),
                    radius * phi.sin(),
                    (1.0 - u).max(0.0).sqrt(),
                ];
                let direction_f64 = [
                    tangent[0] * local[0] + bitangent[0] * local[1] + normal[0] * local[2],
                    tangent[1] * local[0] + bitangent[1] * local[1] + normal[1] * local[2],
                    tangent[2] * local[0] + bitangent[2] * local[1] + normal[2] * local[2],
                ];
                let direction = [
                    direction_f64[0] as f32,
                    direction_f64[1] as f32,
                    direction_f64[2] as f32,
                ];
                if bvh.is_occluded(origin, direction) {
                    occluded += 1;
                }
            }
            occluded
        })
        .collect();

    let visibility: Vec<f64> = occluded_counts
        .iter()
        .map(|occluded| 1.0 - *occluded as f64 / rays as f64)
        .collect();
    Ok(inverse
        .iter()
        .map(|vertex| visibility[*vertex] as f32)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numpy_rng_is_deterministic_and_stays_in_unit_interval() {
        let mut a = NumpyRng::default_rng(AO_SEED);
        let mut b = NumpyRng::default_rng(AO_SEED);
        for _ in 0..8 {
            let va = a.next_double();
            let vb = b.next_double();
            assert_eq!(va.to_bits(), vb.to_bits());
            assert!((0.0..1.0).contains(&va));
        }
    }

    #[test]
    fn triangle_bvh_finds_nearest_hit_handles_empty_and_deep_splits() {
        let empty = TriangleBvh::new(&[]);
        assert_eq!(empty.first_hit([0.0, 0.0, 0.0], [0.0, 0.0, 1.0]), None);
        assert!(!empty.is_occluded([0.0, 0.0, 0.0], [0.0, 0.0, 1.0]));

        // Six stacked quads force recursive median splitting across LEAF_TRIANGLES=4.
        let mut tris = Vec::new();
        for i in 0..6 {
            let z = (i + 1) as f32 * 2.0;
            tris.push([[-1.0, -1.0, z], [1.0, -1.0, z], [0.0, 1.0, z]]);
        }
        let bvh = TriangleBvh::new(&tris);
        let hit = bvh
            .first_hit([0.0, 0.0, 0.0], [0.0, 0.0, 1.0])
            .expect("hit");
        assert_eq!(hit.0, 0);
        assert!((hit.1 - 2.0).abs() < 1e-4);
        assert!(bvh.is_occluded([0.0, 0.0, 0.0], [0.0, 0.0, 1.0]));
        assert!(!bvh.is_occluded([10.0, 10.0, 0.0], [0.0, 0.0, 1.0]));
    }

    #[test]
    fn vertex_ao_validates_inputs_and_darkens_occluded_surface() {
        assert!(vertex_ao(&[], &[], 0).is_err());
        assert!(vertex_ao(&[], &[], AO_RAYS).expect("empty").is_empty());
        assert!(vertex_ao(&[[0.0; 3]], &[[0.0, 0.0, 1.0]], AO_RAYS).is_err());

        // Single open triangle has full visibility (1.0).
        let open_pos = [[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [1.0, 2.0, 0.0]];
        let open_n = [[0.0, 0.0, 1.0]];
        let open_ao = vertex_ao(&open_pos, &open_n, AO_RAYS).expect("open");
        assert!(open_ao.iter().all(|v| (*v - 1.0).abs() < 1e-6));

        // Adding a wide roof directly above lowers visibility below 1.0.
        let mut occ_pos = open_pos.to_vec();
        occ_pos.extend_from_slice(&[[-5.0, -5.0, 0.5], [10.0, -5.0, 0.5], [1.0, 10.0, 0.5]]);
        let occ_n = [[0.0, 0.0, 1.0], [0.0, 0.0, -1.0]];
        let occ_ao = vertex_ao(&occ_pos, &occ_n, AO_RAYS).expect("occluded");
        assert!(occ_ao[0] < 1.0);
    }
}
