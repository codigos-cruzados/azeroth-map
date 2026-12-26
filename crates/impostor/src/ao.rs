//! Per-vertex hemisphere ambient occlusion (port of `_vertex_ao` in `impostor.py`).
//!
//! Every unique vertex casts [`AO_RAYS`] cosine-weighted rays around its averaged outward normal. The visibility is
//! the fraction of rays that escape the mesh. The Python code used trimesh with embreex; this module replaces that
//! with a median-split bounding volume hierarchy and any-hit Möller–Trumbore tests, which report the same occlusion
//! for the same geometry. The ray jitter is drawn from [`NumpyRng`] with the same seed and draw order.

use rayon::prelude::*;

use crate::error::{ImpostorError, Result};
use crate::rng::NumpyRng;

/// Hemisphere rays per vertex for the baked ambient occlusion.
pub const AO_RAYS: usize = 12;

/// Seed of the ray jitter generator (`numpy.random.default_rng(20261206)` in the Python baker).
pub const AO_SEED: u64 = 20_261_206;

/// Maximum number of triangles in a BVH leaf.
const LEAF_SIZE: usize = 4;

/// Axis-aligned bounding box.
#[derive(Debug, Clone, Copy)]
struct Aabb {
    /// Component-wise minimum corner.
    min: [f64; 3],
    /// Component-wise maximum corner.
    max: [f64; 3],
}

impl Aabb {
    /// An empty box that any point expands.
    fn empty() -> Self {
        Self {
            min: [f64::INFINITY; 3],
            max: [f64::NEG_INFINITY; 3],
        }
    }

    /// Grows the box to contain a point.
    ///
    /// # Arguments
    ///
    /// * `point` - The point to include.
    fn include(&mut self, point: [f64; 3]) {
        for axis in 0..3 {
            self.min[axis] = self.min[axis].min(point[axis]);
            self.max[axis] = self.max[axis].max(point[axis]);
        }
    }

    /// Slab test of a ray against the box.
    ///
    /// # Arguments
    ///
    /// * `origin` - Ray origin.
    /// * `inverse_direction` - Component-wise reciprocal of the ray direction.
    /// * `far` - Largest distance along the ray that can still hit.
    ///
    /// # Returns
    ///
    /// `true` when the ray overlaps the box within `[0, far]`.
    fn hit(&self, origin: [f64; 3], inverse_direction: [f64; 3], far: f64) -> bool {
        let mut t_min = 0.0f64;
        let mut t_max = far;
        for axis in 0..3 {
            let t1 = (self.min[axis] - origin[axis]) * inverse_direction[axis];
            let t2 = (self.max[axis] - origin[axis]) * inverse_direction[axis];
            t_min = t_min.max(t1.min(t2));
            t_max = t_max.min(t1.max(t2));
        }
        t_min <= t_max
    }
}

/// One BVH node: a bounding box and either two children or a triangle range.
#[derive(Debug, Clone)]
enum Node {
    /// Inner node with the indices of its two children.
    Inner {
        /// Bounding box of the subtree.
        bounds: Aabb,
        /// Index of the left child in the node list.
        left: usize,
        /// Index of the right child in the node list.
        right: usize,
    },
    /// Leaf node referencing a range of the triangle index list.
    Leaf {
        /// Bounding box of the triangles.
        bounds: Aabb,
        /// First index into the triangle index list.
        first: usize,
        /// Number of triangles in the leaf.
        count: usize,
    },
}

/// A triangle mesh with a bounding volume hierarchy for any-hit ray queries.
struct Bvh {
    /// Triangle vertices, three points per triangle.
    triangles: Vec<[[f64; 3]; 3]>,
    /// Triangle indices, permuted so every leaf owns a contiguous range.
    order: Vec<usize>,
    /// Flat node list; the root is node 0.
    nodes: Vec<Node>,
}

impl Bvh {
    /// Builds the hierarchy by median splits on the longest centroid axis.
    ///
    /// # Arguments
    ///
    /// * `triangles` - Triangle vertices.
    ///
    /// # Returns
    ///
    /// The hierarchy over all triangles.
    fn build(triangles: Vec<[[f64; 3]; 3]>) -> Self {
        let mut bvh = Self {
            order: (0..triangles.len()).collect(),
            triangles,
            nodes: Vec::new(),
        };
        if !bvh.triangles.is_empty() {
            let count = bvh.triangles.len();
            bvh.build_range(0, count);
        }
        bvh
    }

    /// Builds the subtree over `order[first..first + count]` and returns its node index.
    ///
    /// # Arguments
    ///
    /// * `first` - First position in the triangle order.
    /// * `count` - Number of triangles in the range (at least one).
    ///
    /// # Returns
    ///
    /// The index of the subtree's root node in `nodes`.
    fn build_range(&mut self, first: usize, count: usize) -> usize {
        let mut bounds = Aabb::empty();
        let mut centroid_bounds = Aabb::empty();
        for &triangle in &self.order[first..first + count] {
            let tri = self.triangles[triangle];
            for vertex in tri {
                bounds.include(vertex);
            }
            let centroid = [
                (tri[0][0] + tri[1][0] + tri[2][0]) / 3.0,
                (tri[0][1] + tri[1][1] + tri[2][1]) / 3.0,
                (tri[0][2] + tri[1][2] + tri[2][2]) / 3.0,
            ];
            centroid_bounds.include(centroid);
        }
        if count <= LEAF_SIZE {
            self.nodes.push(Node::Leaf {
                bounds,
                first,
                count,
            });
            return self.nodes.len() - 1;
        }
        let mut axis = 0;
        let mut widest = f64::NEG_INFINITY;
        for candidate in 0..3 {
            let extent = centroid_bounds.max[candidate] - centroid_bounds.min[candidate];
            if extent > widest {
                widest = extent;
                axis = candidate;
            }
        }
        let triangles = &self.triangles;
        self.order[first..first + count].sort_by(|&a, &b| {
            let centroid_a = triangles[a][0][axis] + triangles[a][1][axis] + triangles[a][2][axis];
            let centroid_b = triangles[b][0][axis] + triangles[b][1][axis] + triangles[b][2][axis];
            centroid_a.total_cmp(&centroid_b)
        });
        let half = count / 2;
        let slot = self.nodes.len();
        self.nodes.push(Node::Leaf {
            bounds,
            first,
            count: 0,
        });
        let left = self.build_range(first, half);
        let right = self.build_range(first + half, count - half);
        self.nodes[slot] = Node::Inner {
            bounds,
            left,
            right,
        };
        slot
    }

    /// Reports whether any triangle is hit by the ray at a distance greater than zero.
    ///
    /// # Arguments
    ///
    /// * `origin` - Ray origin.
    /// * `direction` - Ray direction (need not be unit length).
    ///
    /// # Returns
    ///
    /// `true` when the ray hits at least one triangle.
    fn any_hit(&self, origin: [f64; 3], direction: [f64; 3]) -> bool {
        if self.nodes.is_empty() {
            return false;
        }
        let inverse = [1.0 / direction[0], 1.0 / direction[1], 1.0 / direction[2]];
        let mut stack = vec![0usize];
        while let Some(index) = stack.pop() {
            match &self.nodes[index] {
                Node::Inner {
                    bounds,
                    left,
                    right,
                } => {
                    if bounds.hit(origin, inverse, f64::INFINITY) {
                        stack.push(*left);
                        stack.push(*right);
                    }
                }
                Node::Leaf {
                    bounds,
                    first,
                    count,
                } => {
                    if !bounds.hit(origin, inverse, f64::INFINITY) {
                        continue;
                    }
                    for &triangle in &self.order[*first..*first + *count] {
                        if intersects(origin, direction, &self.triangles[triangle]) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
}

/// Möller–Trumbore ray–triangle test, double sided, accepting hits with `t > 0`.
///
/// # Arguments
///
/// * `origin` - Ray origin.
/// * `direction` - Ray direction.
/// * `triangle` - Triangle vertices.
///
/// # Returns
///
/// `true` when the ray crosses the triangle in front of its origin.
fn intersects(origin: [f64; 3], direction: [f64; 3], triangle: &[[f64; 3]; 3]) -> bool {
    let edge1 = sub(triangle[1], triangle[0]);
    let edge2 = sub(triangle[2], triangle[0]);
    let p = cross(direction, edge2);
    let det = dot(edge1, p);
    if det.abs() < 1e-14 {
        return false;
    }
    let inverse_det = 1.0 / det;
    let s = sub(origin, triangle[0]);
    let u = dot(s, p) * inverse_det;
    if !(0.0..=1.0).contains(&u) {
        return false;
    }
    let q = cross(s, edge1);
    let v = dot(direction, q) * inverse_det;
    if v < 0.0 || u + v > 1.0 {
        return false;
    }
    dot(edge2, q) * inverse_det > 0.0
}

/// Component-wise difference of two vectors.
///
/// # Arguments
///
/// * `a` - Minuend.
/// * `b` - Subtrahend.
///
/// # Returns
///
/// `a - b`.
fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

/// Dot product of two vectors.
///
/// # Arguments
///
/// * `a` - First vector.
/// * `b` - Second vector.
///
/// # Returns
///
/// `a · b`.
fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Cross product of two vectors.
///
/// # Arguments
///
/// * `a` - First vector.
/// * `b` - Second vector.
///
/// # Returns
///
/// `a × b`.
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Scales a vector by a scalar.
///
/// # Arguments
///
/// * `a` - The vector.
/// * `s` - The scalar.
///
/// # Returns
///
/// `a * s`.
fn scale(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

/// Adds two vectors.
///
/// # Arguments
///
/// * `a` - First vector.
/// * `b` - Second vector.
///
/// # Returns
///
/// `a + b`.
fn add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

/// Computes the per-corner ambient visibility of a triangle soup.
///
/// Corners that share a position share one vertex, so the visibility is per unique position and then repeated per
/// corner. Vertices are ordered lexicographically (as `numpy.unique(axis=0)` orders them), which fixes the order in
/// which the ray jitter is drawn.
///
/// # Arguments
///
/// * `positions` - Per-corner positions in yards, three corners per face (`3 * K` entries).
/// * `face_normals` - Outward unit face normals (`K` entries).
///
/// # Returns
///
/// Visibility in `[0, 1]` per corner (`3 * K` entries).
///
/// # Errors
///
/// Returns [`ImpostorError::InvalidInput`] when the corner count is not three times the face count.
pub fn vertex_ao(positions: &[[f32; 3]], face_normals: &[[f32; 3]]) -> Result<Vec<f32>> {
    if positions.len() != face_normals.len() * 3 {
        return Err(ImpostorError::InvalidInput(format!(
            "vertex AO needs three corners per face, got {} corners for {} faces",
            positions.len(),
            face_normals.len()
        )));
    }
    if positions.is_empty() {
        return Ok(Vec::new());
    }

    let corners: Vec<[f64; 3]> = positions
        .iter()
        .map(|p| {
            [
                f64::from(p[0]) + 0.0,
                f64::from(p[1]) + 0.0,
                f64::from(p[2]) + 0.0,
            ]
        })
        .collect();
    let mut sorted: Vec<usize> = (0..corners.len()).collect();
    sorted.sort_by(|&a, &b| {
        let (pa, pb) = (corners[a], corners[b]);
        pa[0]
            .total_cmp(&pb[0])
            .then(pa[1].total_cmp(&pb[1]))
            .then(pa[2].total_cmp(&pb[2]))
    });
    let mut unique: Vec<[f64; 3]> = Vec::new();
    let mut inverse = vec![0usize; corners.len()];
    for &corner in &sorted {
        let point = corners[corner];
        if unique.last().is_none_or(|last| *last != point) {
            unique.push(point);
        }
        inverse[corner] = unique.len() - 1;
    }
    let count = unique.len();
    let faces: Vec<[usize; 3]> = (0..face_normals.len())
        .map(|face| {
            [
                inverse[face * 3],
                inverse[face * 3 + 1],
                inverse[face * 3 + 2],
            ]
        })
        .collect();
    let normals: Vec<[f64; 3]> = face_normals
        .iter()
        .map(|n| [f64::from(n[0]), f64::from(n[1]), f64::from(n[2])])
        .collect();

    let mut vertex_normals = vec![[0.0f64; 3]; count];
    for (face, indices) in faces.iter().enumerate() {
        for &vertex in indices {
            vertex_normals[vertex] = add(vertex_normals[vertex], normals[face]);
        }
    }
    for normal in &mut vertex_normals {
        let length = dot(*normal, *normal).sqrt();
        if length > 1e-9 {
            *normal = scale(*normal, 1.0 / length);
        } else {
            *normal = [0.0, 0.0, 1.0];
        }
    }

    let triangles: Vec<[[f64; 3]; 3]> = faces
        .iter()
        .map(|indices| [unique[indices[0]], unique[indices[1]], unique[indices[2]]])
        .collect();
    let bvh = Bvh::build(triangles);

    let mut rng = NumpyRng::new(AO_SEED);
    let draws = count * AO_RAYS;
    let u: Vec<f64> = (0..draws).map(|_| rng.next_f64()).collect();
    let v: Vec<f64> = (0..draws).map(|_| rng.next_f64()).collect();

    let mut extent_min = [f64::INFINITY; 3];
    let mut extent_max = [f64::NEG_INFINITY; 3];
    for point in &unique {
        for axis in 0..3 {
            extent_min[axis] = extent_min[axis].min(point[axis]);
            extent_max[axis] = extent_max[axis].max(point[axis]);
        }
    }
    let extent = (0..3)
        .map(|axis| extent_max[axis] - extent_min[axis])
        .fold(f64::NEG_INFINITY, f64::max);
    let epsilon = 1e-3f64.max(extent * 0.002);

    let visibility: Vec<f64> = (0..count)
        .into_par_iter()
        .map(|vertex| {
            let normal = vertex_normals[vertex];
            let helper = if normal[2].abs() < 0.9 { 0.0 } else { 1.0 };
            let helper_vec = [helper, 0.0, 1.0 - helper];
            let tangent_raw = cross(helper_vec, normal);
            let tangent = scale(
                tangent_raw,
                1.0 / dot(tangent_raw, tangent_raw).sqrt().max(1e-9),
            );
            let bitangent = cross(normal, tangent);
            let origin = add(unique[vertex], scale(normal, epsilon));
            let mut occluded = 0usize;
            for ray in 0..AO_RAYS {
                let index = vertex * AO_RAYS + ray;
                let radius = u[index].sqrt();
                let phi = 2.0 * std::f64::consts::PI * v[index];
                let local = [
                    radius * phi.cos(),
                    radius * phi.sin(),
                    (1.0 - u[index]).max(0.0).sqrt(),
                ];
                let direction = add(
                    add(scale(tangent, local[0]), scale(bitangent, local[1])),
                    scale(normal, local[2]),
                );
                if bvh.any_hit(origin, direction) {
                    occluded += 1;
                }
            }
            1.0 - occluded as f64 / AO_RAYS as f64
        })
        .collect();

    Ok(inverse
        .iter()
        .map(|&vertex| visibility[vertex] as f32)
        .collect())
}
