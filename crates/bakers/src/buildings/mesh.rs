//! Mesh transforms and the `WMB2` encoder of the buildings stage.
//!
//! The arithmetic follows the Python importer step by step, including the precision of each step: `f64` where NumPy
//! keeps `float64`, `f32` where it keeps `float32`. Rounding is round-half-to-even, as NumPy's `rint` and `round`.

use std::collections::HashMap;

use wowread::m2::{M2Header, M2SkinMesh, MddfEntry, mddf_to_world_coords};
use wowread::wmo::{ADT_SIZE_YARDS, ModfEntry, modf_to_world_coords};

pub use super::wmb::{CellChunk, encode_tile, encode_tile_v3, encode_wmb, encode_wmb_v3};
use super::{
    BUILDING_TEX_MAX_SIZE, CLUSTERING_MIN_TRIANGLES, DEFAULT_CLUSTER_CELL_YARDS,
    MEGA_WMO_EXTENT_YARDS, MIN_BUILDING_Z_YARDS, TERRAIN_EXAGGERATION_COMPENSATION,
};
use crate::error::EncodeError;
use crate::world::WORLD_SIZE_ADT;

/// The unit-triangle normal used for zero-area and non-finite faces.
const UP_NORMAL: [f64; 3] = [0.0, 0.0, 1.0];

/// Result of a clustering simplification: one entry per surviving triangle.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Simplified {
    /// Corner positions of each triangle, in yards.
    pub positions: Vec<[[f32; 3]; 3]>,
    /// Corner texture coordinates of each triangle.
    pub uvs: Vec<[[f32; 2]; 3]>,
    /// Material index of each triangle.
    pub materials: Vec<u8>,
}

/// Mesh of one group or model after simplification, with its per-triangle corner data.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GroupTriangles {
    /// Corner positions of each triangle, in local yards.
    pub positions: Vec<[[f32; 3]; 3]>,
    /// Corner texture coordinates of each triangle.
    pub uvs: Vec<[[f32; 2]; 3]>,
    /// Material index of each triangle.
    pub materials: Vec<u8>,
}

/// Triangles of one placed object in local space, with their colour and texture.
#[derive(Debug, Clone, Copy)]
pub struct LocalTriangles<'a> {
    /// Corner positions of each triangle, in local yards.
    pub positions: &'a [[[f32; 3]; 3]],
    /// Corner texture coordinates of each triangle.
    pub uvs: &'a [[[f32; 2]; 3]],
    /// Fallback RGB colour of each triangle.
    pub colors: &'a [[u8; 3]],
    /// Diffuse texture FileDataID of each triangle, `0` when untextured.
    pub fdids: &'a [u32],
}

/// The placement record that gives a triangle batch its position in the world.
#[derive(Debug, Clone, Copy)]
pub enum Anchor<'a> {
    /// A WMO placement from `MODF`.
    Wmo(&'a ModfEntry),
    /// An M2 placement from `MDDF`.
    Doodad(&'a MddfEntry),
}

/// Map-wide constants of the placement transform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    /// Map world column offset, in ADTs.
    pub world_x_off: f64,
    /// Map world row offset, in ADTs.
    pub world_y_off: f64,
    /// Side of the shared world grid, in ADTs (`128`).
    pub world_extent: f64,
    /// Lowest terrain altitude of the map, in yards. Subtracted from every elevation.
    pub z_offset: f64,
}

/// Computes the display-adjusted elevation of structure vertices relative to the map baseline.
///
/// Applies the basin rebase when a placement sits below sea level, clamps vertices to [`MIN_BUILDING_Z_YARDS`], and
/// applies vertical exaggeration compensation above the anchor for non-mega placements.
///
/// # Arguments
///
/// * `z_rel` - Vertex elevations in yards after subtracting the map display baseline.
/// * `pos_z` - Placement anchor elevation in yards after subtracting the map display baseline.
/// * `bounds_max_rel` - Upper vertical bound of a WMO placement relative to the baseline, or `None` for doodads.
/// * `is_mega` - `true` when the placement is a mega-WMO whose heights stay uncompensated.
///
/// # Returns
///
/// The display-adjusted vertex elevations in yards.
#[must_use]
pub fn baked_structure_height(
    z_rel: &[f32],
    pos_z: f64,
    bounds_max_rel: Option<f64>,
    is_mega: bool,
) -> Vec<f32> {
    let mut adjusted = z_rel.to_vec();
    if is_mega {
        let lift_wmo = pos_z < 0.0 && bounds_max_rel.is_some_and(|max_z| max_z < 0.0);
        if lift_wmo {
            for value in &mut adjusted {
                *value += (-pos_z) as f32;
            }
        }
        adjusted
            .iter()
            .map(|value| np_maximum(*value, MIN_BUILDING_Z_YARDS))
            .collect()
    } else {
        let anchor_z = if pos_z < 0.0 {
            for value in &mut adjusted {
                *value += (-pos_z) as f32;
            }
            0.0
        } else {
            pos_z
        };
        let clamped: Vec<f32> = adjusted
            .iter()
            .map(|value| np_maximum(*value, MIN_BUILDING_Z_YARDS))
            .collect();
        compensate_vertical_height(&clamped, anchor_z)
    }
}

/// Compresses the heights above an anchor so that structures render at 1:1 height.
///
/// Heights above `anchor_z` are scaled by `1 / exaggeration`. Heights at or below it are unchanged.
///
/// # Arguments
///
/// * `z` - Elevations in yards.
/// * `anchor_z` - Anchor elevation in yards, after the terrain offset.
///
/// # Returns
///
/// The compensated elevations.
pub fn compensate_vertical_height(z: &[f32], anchor_z: f64) -> Vec<f32> {
    let anchor = anchor_z as f32;
    let inverse = (1.0 / TERRAIN_EXAGGERATION_COMPENSATION) as f32;
    z.iter()
        .map(|value| {
            if *value > anchor {
                anchor + (*value - anchor) * inverse
            } else {
                *value
            }
        })
        .collect()
}

/// `np.maximum` for two `f32` values: propagates NaN, and keeps the first argument when both are equal.
///
/// # Arguments
///
/// * `a` - First value.
/// * `b` - Second value.
///
/// # Returns
///
/// The larger value, or NaN when either is NaN.
pub fn np_maximum(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else if a >= b {
        a
    } else {
        b
    }
}

/// Looks up the value of a table at a vertex index.
///
/// # Arguments
///
/// * `table` - The per-vertex table.
/// * `index` - The vertex index.
///
/// # Returns
///
/// A copy of the value.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the index is outside the table.
fn fetch<T: Copy>(table: &[T], index: u32) -> Result<T, EncodeError> {
    table.get(index as usize).copied().ok_or_else(|| {
        EncodeError::InvalidInput(format!("index {index} is outside {} vertices", table.len()))
    })
}

/// Expands indexed triangles into their three corner values.
///
/// # Arguments
///
/// * `table` - The per-vertex values (positions, UVs).
/// * `triangles` - Triangle vertex indices.
///
/// # Returns
///
/// One `[corner0, corner1, corner2]` per triangle.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when an index is outside the table.
pub fn gather_corners<T: Copy>(
    table: &[T],
    triangles: &[[u32; 3]],
) -> Result<Vec<[T; 3]>, EncodeError> {
    triangles
        .iter()
        .map(|triangle| {
            Ok([
                fetch(table, triangle[0])?,
                fetch(table, triangle[1])?,
                fetch(table, triangle[2])?,
            ])
        })
        .collect()
}

/// Simplifies a triangle mesh by grid vertex clustering, keeping each corner's own UV.
///
/// Vertices are quantized onto a cubic grid of side `cell_yards` (round-half-to-even). The vertices of one cell are
/// averaged in `f64`, the averages are narrowed to `f32`, and the triangle indices are remapped. Triangles that collapse
/// to two equal corners are dropped. The surviving triangles keep their original order.
///
/// # Arguments
///
/// * `vertices` - Vertex positions in local yards.
/// * `uvs` - One texture coordinate per vertex.
/// * `triangles` - Triangle vertex indices.
/// * `materials` - One material index per triangle.
/// * `cell_yards` - Grid cell side in yards, greater than zero.
///
/// # Returns
///
/// The surviving triangles.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `cell_yards` is not positive, the UV or material counts disagree with the
/// vertex or triangle counts, or an index is outside the vertices.
pub fn simplify_mesh_clustering(
    vertices: &[[f32; 3]],
    uvs: &[[f32; 2]],
    triangles: &[[u32; 3]],
    materials: &[u8],
    cell_yards: f64,
) -> Result<Simplified, EncodeError> {
    if cell_yards <= 0.0 {
        return Err(EncodeError::InvalidInput(format!(
            "cell_yards must be positive, got {cell_yards}"
        )));
    }
    if uvs.len() != vertices.len() {
        return Err(EncodeError::InvalidInput(format!(
            "expected uvs for {} vertices, got {}",
            vertices.len(),
            uvs.len()
        )));
    }
    if materials.len() != triangles.len() {
        return Err(EncodeError::InvalidInput(format!(
            "expected {} material ids, got {}",
            triangles.len(),
            materials.len()
        )));
    }
    if vertices.is_empty() || triangles.is_empty() {
        return Ok(Simplified::default());
    }

    let mut cell_of: HashMap<[i64; 3], usize> = HashMap::new();
    let mut sums: Vec<[f64; 3]> = Vec::new();
    let mut counts: Vec<f64> = Vec::new();
    let mut inverse: Vec<usize> = Vec::with_capacity(vertices.len());
    for vertex in vertices {
        let key =
            [0, 1, 2].map(|axis| (f64::from(vertex[axis]) / cell_yards).round_ties_even() as i64);
        let cell = match cell_of.get(&key) {
            Some(cell) => *cell,
            None => {
                sums.push([0.0; 3]);
                counts.push(0.0);
                cell_of.insert(key, sums.len() - 1);
                sums.len() - 1
            }
        };
        for (axis, total) in sums[cell].iter_mut().enumerate() {
            *total += f64::from(vertex[axis]);
        }
        counts[cell] += 1.0;
        inverse.push(cell);
    }
    let simplified: Vec<[f32; 3]> = sums
        .iter()
        .zip(&counts)
        .map(|(total, count)| [0, 1, 2].map(|axis| (total[axis] / count) as f32))
        .collect();

    let mut out = Simplified::default();
    for (triangle, material) in triangles.iter().zip(materials) {
        let corner_cells = [
            *inverse.get(triangle[0] as usize).ok_or_else(|| {
                EncodeError::InvalidInput(format!(
                    "index {} is outside {} vertices",
                    triangle[0],
                    vertices.len()
                ))
            })?,
            *inverse.get(triangle[1] as usize).ok_or_else(|| {
                EncodeError::InvalidInput(format!(
                    "index {} is outside {} vertices",
                    triangle[1],
                    vertices.len()
                ))
            })?,
            *inverse.get(triangle[2] as usize).ok_or_else(|| {
                EncodeError::InvalidInput(format!(
                    "index {} is outside {} vertices",
                    triangle[2],
                    vertices.len()
                ))
            })?,
        ];
        let [c0, c1, c2] = corner_cells;
        if c0 == c1 || c1 == c2 || c0 == c2 {
            continue;
        }
        out.positions
            .push([simplified[c0], simplified[c1], simplified[c2]]);
        out.uvs.push([
            fetch(uvs, triangle[0])?,
            fetch(uvs, triangle[1])?,
            fetch(uvs, triangle[2])?,
        ]);
        out.materials.push(*material);
    }
    Ok(out)
}

/// Computes the flat outward normal of each triangle in `wow:world` axes.
///
/// The Y axis is mirrored (`x, -y, z`) before the cross product, and the sign of the result's Y is mirrored back. Zero-area
/// or non-finite faces get `(0, 0, 1)`.
///
/// # Arguments
///
/// * `positions` - Vertex positions in yards, `(east, south, up)`.
/// * `triangles` - Triangle vertex indices.
///
/// # Returns
///
/// One unit normal per triangle.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when an index is outside `positions`.
pub fn compute_flat_face_normals(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
) -> Result<Vec<[f32; 3]>, EncodeError> {
    let mirrored: Vec<[f64; 3]> = positions
        .iter()
        .map(|p| [f64::from(p[0]), -f64::from(p[1]), f64::from(p[2])])
        .collect();
    let mut normals = Vec::with_capacity(triangles.len());
    for triangle in triangles {
        let v0 = fetch(&mirrored, triangle[0])?;
        let v1 = fetch(&mirrored, triangle[1])?;
        let v2 = fetch(&mirrored, triangle[2])?;
        let a = [v1[0] - v0[0], v1[1] - v0[1], v1[2] - v0[2]];
        let b = [v2[0] - v0[0], v2[1] - v0[1], v2[2] - v0[2]];
        let mut cross = [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ];
        cross[1] = -cross[1];
        let length = (cross[0] * cross[0] + cross[1] * cross[1] + cross[2] * cross[2]).sqrt();
        let unit = if length > 1e-8 && length.is_finite() {
            [cross[0] / length, cross[1] / length, cross[2] / length]
        } else {
            UP_NORMAL
        };
        normals.push([unit[0] as f32, unit[1] as f32, unit[2] as f32]);
    }
    Ok(normals)
}

/// Computes the mean of three `f32` values in `f32`, as NumPy's `mean(axis=1)` does for a three-element row.
///
/// # Arguments
///
/// * `values` - The three values.
///
/// # Returns
///
/// `((a + b) + c) / 3`.
fn mean3(values: [f32; 3]) -> f32 {
    ((values[0] + values[1]) + values[2]) / 3.0
}

/// Clips a floored `f32` coordinate to the world grid and converts it to an ADT index.
///
/// # Arguments
///
/// * `value` - The mean coordinate.
///
/// # Returns
///
/// `floor(value)` clipped to `[0, WORLD_SIZE_ADT - 1]`.
fn world_index(value: f32) -> i32 {
    value.floor().clamp(0.0, (WORLD_SIZE_ADT - 1) as f32) as i32
}

/// Transforms a placed object's triangles into the world frame and splits them by world ADT.
///
/// The local vertices are transformed into ADT coordinates, offset by the map's world position and encoded as normalized
/// horizontal coordinates with the world elevation. The elevation rules depend on the anchor:
/// - below-basin placements (`position[1] - z_offset < 0`) are lifted by their negative offset, and anchored at `0`;
/// - a WMO whose horizontal extent reaches [`MEGA_WMO_EXTENT_YARDS`] keeps its heights unboosted (no compensation);
/// - all other placements are clamped to [`MIN_BUILDING_Z_YARDS`] and compensated above their anchor.
///
/// Triangles are bucketed by the floor of the mean of their corners' ADT coordinates. The chunks come back in ascending
/// `(wx, wy)` order, and each keeps the triangles' original order.
///
/// # Arguments
///
/// * `anchor` - The placement record.
/// * `local` - The triangles in local space.
/// * `frame` - Map offsets, world extent and terrain offset.
/// * `is_mega` - True for a mega-city WMO (see [`is_mega_wmo`]).
///
/// # Returns
///
/// One chunk per world ADT that the triangles touch.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the triangle arrays disagree in length.
pub fn place_triangles(
    anchor: Anchor<'_>,
    local: &LocalTriangles<'_>,
    frame: &Frame,
    is_mega: bool,
) -> Result<Vec<CellChunk>, EncodeError> {
    let tri_count = local.positions.len();
    if tri_count == 0 {
        return Ok(Vec::new());
    }
    if local.uvs.len() != tri_count
        || local.colors.len() != tri_count
        || local.fdids.len() != tri_count
    {
        return Err(EncodeError::InvalidInput(format!(
            "expected {tri_count} uvs, colours and FileDataIDs, got {}, {}, {}",
            local.uvs.len(),
            local.colors.len(),
            local.fdids.len()
        )));
    }

    let flat: Vec<[f32; 3]> = local.positions.iter().flatten().copied().collect();
    let (position, coords) = match anchor {
        Anchor::Wmo(entry) => (entry.position, modf_to_world_coords(entry, &flat)),
        Anchor::Doodad(entry) => (entry.position, mddf_to_world_coords(entry, &flat)),
    };
    let vertex_count = flat.len();

    let world_x_off = frame.world_x_off as f32;
    let world_y_off = frame.world_y_off as f32;
    let wx: Vec<f32> = coords
        .adt_x
        .iter()
        .map(|value| value + world_x_off)
        .collect();
    let wy: Vec<f32> = coords
        .adt_y
        .iter()
        .map(|value| value + world_y_off)
        .collect();

    let pos_z = position[1] - frame.z_offset;
    let z_offset = frame.z_offset as f32;
    let z_rel: Vec<f32> = coords
        .z_yards
        .iter()
        .map(|value| value - z_offset)
        .collect();
    let bounds_max_rel = match anchor {
        Anchor::Wmo(entry) => Some(entry.bounds_max[1] - frame.z_offset),
        Anchor::Doodad(_) => None,
    };
    let z_adj = baked_structure_height(&z_rel, pos_z, bounds_max_rel, is_mega);

    let adt_scale = ADT_SIZE_YARDS as f32;
    let positions_yards: Vec<[f32; 3]> = (0..vertex_count)
        .map(|index| [wx[index] * adt_scale, wy[index] * adt_scale, z_adj[index]])
        .collect();
    let seq_triangles: Vec<[u32; 3]> = (0..tri_count)
        .map(|triangle| {
            let base = (triangle * 3) as u32;
            [base, base + 1, base + 2]
        })
        .collect();
    let face_normals = compute_flat_face_normals(&positions_yards, &seq_triangles)?;

    let world_extent = frame.world_extent as f32;
    let pos_norm_z: Vec<[f32; 3]> = (0..vertex_count)
        .map(|index| {
            [
                wx[index] / world_extent,
                wy[index] / world_extent,
                z_adj[index],
            ]
        })
        .collect();

    let mut tile_of: Vec<(i32, i32)> = Vec::with_capacity(tri_count);
    for triangle in 0..tri_count {
        let base = triangle * 3;
        let cx = mean3([wx[base], wx[base + 1], wx[base + 2]]);
        let cy = mean3([wy[base], wy[base + 1], wy[base + 2]]);
        tile_of.push((world_index(cx), world_index(cy)));
    }
    let mut order: Vec<usize> = (0..tri_count).collect();
    order.sort_by_key(|triangle| {
        let (tx, ty) = tile_of[*triangle];
        tx * WORLD_SIZE_ADT + ty
    });

    let mut chunks: Vec<CellChunk> = Vec::new();
    let mut run_start = 0_usize;
    for position_in_order in 1..=tri_count {
        let key_of = |index: usize| {
            let (tx, ty) = tile_of[order[index]];
            tx * WORLD_SIZE_ADT + ty
        };
        if position_in_order == tri_count || key_of(position_in_order) != key_of(run_start) {
            let (wx_cell, wy_cell) = tile_of[order[run_start]];
            let mut chunk = CellChunk {
                wx: wx_cell,
                wy: wy_cell,
                positions: Vec::new(),
                uvs: Vec::new(),
                normals: Vec::new(),
                colors: Vec::new(),
                fdids: Vec::new(),
            };
            for &triangle in &order[run_start..position_in_order] {
                let base = triangle * 3;
                chunk
                    .positions
                    .extend_from_slice(&pos_norm_z[base..base + 3]);
                chunk.uvs.extend_from_slice(&local.uvs[triangle]);
                let normal = face_normals[triangle];
                chunk.normals.extend_from_slice(&[normal, normal, normal]);
                let color = local.colors[triangle];
                chunk.colors.extend_from_slice(&[color, color, color]);
                chunk.fdids.push(local.fdids[triangle]);
            }
            chunks.push(chunk);
            run_start = position_in_order;
        }
    }
    Ok(chunks)
}

/// Tells whether a WMO placement is a mega-city: its horizontal extent reaches [`MEGA_WMO_EXTENT_YARDS`].
///
/// The extent is the larger of the X and Z spans of the placement's bounds.
///
/// # Arguments
///
/// * `entry` - The `MODF` placement.
///
/// # Returns
///
/// True when `max(dx, dz) >= MEGA_WMO_EXTENT_YARDS`.
pub fn is_mega_wmo(entry: &ModfEntry) -> bool {
    let dx = entry.bounds_max[0] - entry.bounds_min[0];
    let dz = entry.bounds_max[2] - entry.bounds_min[2];
    dx.max(dz) >= MEGA_WMO_EXTENT_YARDS
}

/// Simplifies the triangles of one WMO group, or keeps them as they are.
///
/// A LOD0 group with more than [`CLUSTERING_MIN_TRIANGLES`] triangles is clustered with
/// [`DEFAULT_CLUSTER_CELL_YARDS`]. Any other group keeps its triangles.
///
/// # Arguments
///
/// * `vertices` - Group vertices in local yards.
/// * `uvs` - Group texture coordinates.
/// * `triangles` - Group triangles (after the collision filter).
/// * `material_ids` - Material index of each triangle.
/// * `is_lod0` - True when the group is the full-detail LOD0 mesh.
///
/// # Returns
///
/// The triangles to bake.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when an index is outside the vertices.
pub fn group_triangles(
    vertices: &[[f32; 3]],
    uvs: &[[f32; 2]],
    triangles: &[[u32; 3]],
    material_ids: &[u8],
    is_lod0: bool,
) -> Result<GroupTriangles, EncodeError> {
    if triangles.is_empty() || vertices.is_empty() {
        return Ok(GroupTriangles::default());
    }
    if is_lod0 && triangles.len() > CLUSTERING_MIN_TRIANGLES {
        let simplified = simplify_mesh_clustering(
            vertices,
            uvs,
            triangles,
            material_ids,
            DEFAULT_CLUSTER_CELL_YARDS,
        )?;
        return Ok(GroupTriangles {
            positions: simplified.positions,
            uvs: simplified.uvs,
            materials: simplified.materials,
        });
    }
    Ok(GroupTriangles {
        positions: gather_corners(vertices, triangles)?,
        uvs: gather_corners(uvs, triangles)?,
        materials: material_ids.to_vec(),
    })
}

/// Maps each triangle's material index to its palette colour and texture.
///
/// A material index outside the palette gets the fallback colour and texture `0`. An empty palette gives the fallback colour
/// to every triangle.
///
/// # Arguments
///
/// * `materials` - Material index of each triangle.
/// * `palette` - `(rgb, effective_fdid)` of each material of the WMO root.
///
/// # Returns
///
/// `(colours, fdids)`, one entry per triangle.
pub fn palette_for_materials(
    materials: &[u8],
    palette: &[([u8; 3], u32)],
) -> (Vec<[u8; 3]>, Vec<u32>) {
    let mut colors = Vec::with_capacity(materials.len());
    let mut fdids = vec![0_u32; materials.len()];
    if materials.is_empty() {
        return (colors, fdids);
    }
    if palette.is_empty() {
        colors.resize(materials.len(), super::FALLBACK_MATERIAL_RGB);
        return (colors, fdids);
    }
    for (index, material) in materials.iter().enumerate() {
        match palette.get(*material as usize) {
            Some((rgb, fdid)) => {
                colors.push(*rgb);
                fdids[index] = *fdid;
            }
            None => colors.push(super::FALLBACK_MATERIAL_RGB),
        }
    }
    (colors, fdids)
}

/// Builds the triangles of a M2 model's skin: the clustering simplification for a dense skin with at most 256 textures,
/// and the plain corners otherwise.
///
/// # Arguments
///
/// * `m2` - The parsed model with its vertices and UVs.
/// * `skin` - The resolved skin of the model.
///
/// # Returns
///
/// `(positions, uvs, fdids)`, one entry per triangle.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when an index is outside the model's vertices.
pub fn m2_triangle_geometry(
    m2: &M2Header,
    skin: &M2SkinMesh,
) -> Result<(Vec<[[f32; 3]; 3]>, Vec<[[f32; 2]; 3]>, Vec<u32>), EncodeError> {
    if skin.triangles.len() > CLUSTERING_MIN_TRIANGLES {
        let mut unique: Vec<u32> = skin.triangle_texture_fdids.clone();
        unique.sort_unstable();
        unique.dedup();
        if unique.len() <= 256 {
            let inverse: Vec<u8> = skin
                .triangle_texture_fdids
                .iter()
                .map(|fdid| unique.binary_search(fdid).unwrap_or(0) as u8)
                .collect();
            let simplified = simplify_mesh_clustering(
                &m2.vertices,
                &m2.uvs,
                &skin.triangles,
                &inverse,
                DEFAULT_CLUSTER_CELL_YARDS,
            )?;
            let fdids: Vec<u32> = simplified
                .materials
                .iter()
                .map(|material| unique.get(*material as usize).copied().unwrap_or(0))
                .collect();
            return Ok((simplified.positions, simplified.uvs, fdids));
        }
    }
    Ok((
        gather_corners(&m2.vertices, &skin.triangles)?,
        gather_corners(&m2.uvs, &skin.triangles)?,
        skin.triangle_texture_fdids.clone(),
    ))
}

/// Largest axis extent, in `f32`, of the vertices that a set of triangles references.
///
/// # Arguments
///
/// * `vertices` - The model vertices.
/// * `triangles` - The triangles whose vertices count.
///
/// # Returns
///
/// `max over axes of (max - min)` as `f64`, or `0` when there are no triangles.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when an index is outside the vertices.
pub fn referenced_extent(
    vertices: &[[f32; 3]],
    triangles: &[[u32; 3]],
) -> Result<f64, EncodeError> {
    if triangles.is_empty() {
        return Ok(0.0);
    }
    let mut low = [f32::INFINITY; 3];
    let mut high = [f32::NEG_INFINITY; 3];
    for triangle in triangles {
        for index in triangle {
            let vertex = fetch(vertices, *index)?;
            for axis in 0..3 {
                low[axis] = low[axis].min(vertex[axis]);
                high[axis] = high[axis].max(vertex[axis]);
            }
        }
    }
    let extent = (0..3)
        .map(|axis| high[axis] - low[axis])
        .fold(f32::NEG_INFINITY, f32::max);
    Ok(f64::from(extent))
}

/// Largest texture side that an export of the given image keeps: `min(512, max(width, height))`.
///
/// # Arguments
///
/// * `width` - Source width in pixels.
/// * `height` - Source height in pixels.
///
/// # Returns
///
/// The side that an existing export must reach to be reused.
pub fn export_target_max(width: u32, height: u32) -> u32 {
    BUILDING_TEX_MAX_SIZE.min(width.max(height))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn wmo_with_extent(extent: f64) -> ModfEntry {
        ModfEntry {
            file_data_id: Some(1),
            name_path: None,
            unique_id: 1,
            position: [0.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            bounds_min: [0.0, 0.0, 0.0],
            bounds_max: [extent, 1.0, extent],
            scale: 1.0,
            raw_scale: 1024,
            flags: 0,
            doodad_set: 0,
            name_set: 0,
        }
    }

    #[test]
    fn display_height_fixture_matches_baked_structure_height() {
        let raw = include_str!(
            "../../../../packages/engine/src/tiles/__fixtures__/display-height-v1.json"
        );
        let fixture: Value = serde_json::from_str(raw).expect("valid display-height fixture");
        assert_eq!(fixture["version"].as_u64(), Some(1));
        let cases = fixture["cases"].as_array().expect("cases array");
        assert!(cases.len() >= 10);

        for case in cases {
            let name = case["name"].as_str().expect("case name");
            let kind = case["kind"].as_str().expect("kind");
            let baseline = case["baseline"].as_f64().expect("baseline");
            let z = case["z"].as_f64().expect("z");
            let position_z = case["positionZ"].as_f64().expect("positionZ");
            let expected = case["expectedB"].as_f64().expect("expectedB");
            let bounds_max_rel = case["boundsMaxZ"].as_f64().map(|value| value - baseline);
            let is_mega = if kind == "m2" {
                false
            } else {
                let extent = case["extentYd"].as_f64().expect("extentYd");
                is_mega_wmo(&wmo_with_extent(extent))
            };
            let result = baked_structure_height(
                &[(z - baseline) as f32],
                position_z - baseline,
                bounds_max_rel,
                is_mega,
            );
            assert!(
                (f64::from(result[0]) - expected).abs() < 1e-5,
                "{name}: got {}, expected {expected}",
                result[0]
            );
        }
    }

    #[test]
    fn compensate_and_mega_threshold_boundaries() {
        assert!(!is_mega_wmo(&wmo_with_extent(249.984_375)));
        assert!(is_mega_wmo(&wmo_with_extent(250.0)));
        let compensated = compensate_vertical_height(&[12.0, 20.0, 25.5], 20.0);
        assert!((compensated[0] - 12.0).abs() < 1e-5);
        assert!((compensated[1] - 20.0).abs() < 1e-5);
        assert!((compensated[2] - 30.0).abs() < 1e-5);
    }

    #[test]
    fn simplify_normals_place_palette_and_extent_match_contracts() {
        assert!(np_maximum(1.0, f32::NAN).is_nan());
        assert_eq!(np_maximum(2.0, 1.0), 2.0);
        assert_eq!(np_maximum(1.0, 3.0), 3.0);
        assert_eq!(export_target_max(256, 128), 256);
        assert_eq!(export_target_max(1024, 512), BUILDING_TEX_MAX_SIZE);

        let verts = [
            [0.0, 0.0, 0.0],
            [10.0, 0.0, 0.0],
            [0.0, 10.0, 0.0],
            [0.05, 0.05, 0.0],
        ];
        let uvs = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [0.0, 0.0]];
        let tris = [[0, 1, 2], [0, 3, 1]];
        let simplified = simplify_mesh_clustering(&verts, &uvs, &tris, &[0, 1], 1.0).expect("simp");
        assert_eq!(simplified.positions.len(), 1);
        assert!(simplify_mesh_clustering(&verts, &uvs, &tris, &[0, 1], 0.0).is_err());
        assert!(simplify_mesh_clustering(&verts, &[[0.0; 2]], &tris, &[0, 1], 1.0).is_err());
        assert!(simplify_mesh_clustering(&verts, &uvs, &tris, &[0], 1.0).is_err());

        let normals = compute_flat_face_normals(&verts, &[[0, 1, 2], [0, 0, 0]]).expect("normals");
        assert_eq!(normals.len(), 2);
        assert!((normals[1][2] - 1.0).abs() < 1e-6);

        let group = group_triangles(&verts, &uvs, &[[0, 1, 2]], &[0], false).expect("group");
        assert_eq!(group.positions.len(), 1);
        assert!(
            group_triangles(&[], &[], &[], &[], false)
                .expect("empty")
                .positions
                .is_empty()
        );

        let (colors, fdids) = palette_for_materials(&[0, 5], &[([10, 20, 30], 99)]);
        assert_eq!(colors[0], [10, 20, 30]);
        assert_eq!(fdids, vec![99, 0]);
        assert_eq!(
            palette_for_materials(&[0], &[]).0[0],
            super::super::FALLBACK_MATERIAL_RGB
        );

        assert!((referenced_extent(&verts, &[[0, 1, 2]]).expect("ext") - 10.0).abs() < 1e-5);
        assert_eq!(referenced_extent(&verts, &[]).expect("ext0"), 0.0);

        let m2 = M2Header {
            vertices: verts[..3].to_vec(),
            uvs: uvs[..3].to_vec(),
            tex_lookup: Vec::new(),
            skin_fdids: Vec::new(),
            texture_fdids: Vec::new(),
            has_ldv1: false,
            bounding_box: ([0.0; 3], [10.0, 10.0, 0.0]),
            materials_blending_modes: Vec::new(),
        };
        let skin = M2SkinMesh {
            triangles: vec![[0, 1, 2]],
            triangle_texture_fdids: vec![7],
            bone_count_max: 0,
            alpha_texture_fdids: std::collections::HashSet::new(),
        };
        let (mp, _, mf) = m2_triangle_geometry(&m2, &skin).expect("m2 geom");
        assert_eq!(mp.len(), 1);
        assert_eq!(mf, vec![7]);

        let local = LocalTriangles {
            positions: &[[[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]]],
            uvs: &[[[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]],
            colors: &[[255, 255, 255]],
            fdids: &[7],
        };
        let frame = Frame {
            world_x_off: 10.0,
            world_y_off: 20.0,
            world_extent: 128.0,
            z_offset: 0.0,
        };
        let placed = place_triangles(Anchor::Wmo(&wmo_with_extent(10.0)), &local, &frame, false)
            .expect("place");
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].fdids, vec![7]);
        let bad_local = LocalTriangles { uvs: &[], ..local };
        assert!(
            place_triangles(
                Anchor::Wmo(&wmo_with_extent(10.0)),
                &bad_local,
                &frame,
                false
            )
            .is_err()
        );
    }
}
