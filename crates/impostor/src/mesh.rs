//! Species mesh assembly: the texture atlas, the centred positions, the face-normal orientation, the ambient occlusion
//! and the bake bounds (port of `_combine_textures` and the CPU part of `load_species_mesh` in `impostor.py`).
//!
//! The CLI reads the M2 skin, resolves the effective texture `FileDataIDs` and decodes the BLP textures. This module
//! receives the resulting triangles and decoded textures, so it stays free of I/O.

use std::collections::BTreeMap;

use image::RgbaImage;
use image::imageops::{self, FilterType};

use crate::ao::vertex_ao;
use crate::error::{ImpostorError, Result};

/// Largest sub-texture grid the atlas supports (`4 x 4`, so up to 16 textures per species).
pub const MAX_ATLAS_GRID: u32 = 4;

/// One triangle of a species after skin selection and texture resolution.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpeciesTriangle {
    /// Corner positions in M2 space, in yards.
    pub positions: [[f32; 3]; 3],
    /// Corner texture coordinates, unclipped (`GL_REPEAT` and the in-cell `fract` wrap them).
    pub uvs: [[f32; 2]; 3],
    /// Effective texture `FileDataID` of the triangle; `0` or an id without a decoded texture drops the triangle.
    pub texture_fdid: u32,
}

/// The bake bounds of a species, in yards, plus the atlas size in texels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeshBounds {
    /// Height of the mesh (`max z - min z`).
    pub height: f64,
    /// Largest horizontal distance from the centre axis.
    pub radius: f64,
    /// Half the height, the vertical centre of the bake camera.
    pub center_z: f64,
    /// Half extent of the orthographic bake box (`max(height, 2 radius) * 0.55 * 1.06`).
    pub half_extent: f64,
    /// Atlas width in texels.
    pub texture_width: u32,
    /// Atlas height in texels.
    pub texture_height: u32,
}

/// One species converted to a centred, textured bake mesh.
#[derive(Debug, Clone)]
pub struct SpeciesMesh {
    /// Per-corner centred positions in yards, feet at `z = 0`.
    pub positions: Vec<[f32; 3]>,
    /// Per-corner unclipped texture coordinates.
    pub uvs: Vec<[f32; 2]>,
    /// Per-corner face normals, oriented outward.
    pub normals: Vec<[f32; 3]>,
    /// Per-corner neutral vertex tint.
    pub colors: Vec<[f32; 3]>,
    /// Per-corner ambient visibility in `[0, 1]`.
    pub ao: Vec<f32>,
    /// Packed RGBA8 texture atlas.
    pub atlas: RgbaImage,
    /// Bake bounds.
    pub bounds: MeshBounds,
    /// Number of kept triangles.
    pub triangles: usize,
    /// Sub-textures per atlas side (`1..=4`).
    pub atlas_grid: u32,
    /// Per-corner sub-texture cell index (`row * grid + col`), zero when the grid is one.
    pub uv_cells: Vec<u8>,
}

/// Packs the decoded species textures into a square `grid x grid` atlas and assigns each texture a cell.
///
/// The grid is `ceil(sqrt(n))` for the `n` distinct textures used by the kept triangles, so up to 16 fit. Every
/// texture is resized to the largest decoded texture size with Lanczos resampling when needed.
///
/// # Arguments
///
/// * `kept_fdids` - Texture `FileDataID` of every kept triangle (one entry per triangle).
/// * `textures` - Decoded RGBA textures keyed by `FileDataID`.
///
/// # Returns
///
/// `(atlas, grid, cells)` where `cells` maps each `FileDataID` to its cell index (only filled when `grid >= 2`).
///
/// # Errors
///
/// Returns [`ImpostorError::Atlas`] when no kept texture is decoded or more than 16 textures are needed.
pub fn combine_textures(
    kept_fdids: &[u32],
    textures: &BTreeMap<u32, RgbaImage>,
) -> Result<(RgbaImage, u32, BTreeMap<u32, u8>)> {
    let mut fdids: Vec<u32> = kept_fdids
        .iter()
        .copied()
        .filter(|fdid| textures.contains_key(fdid))
        .collect();
    fdids.sort_unstable();
    fdids.dedup();
    if fdids.is_empty() {
        return Err(ImpostorError::Atlas(
            "species has no available textures".to_owned(),
        ));
    }
    let grid = ceil_sqrt(fdids.len());
    if grid > MAX_ATLAS_GRID {
        return Err(ImpostorError::Atlas(format!(
            "species has {} available textures; the baker supports up to 16",
            fdids.len()
        )));
    }
    let size = textures
        .values()
        .map(|image| image.width().max(image.height()))
        .max()
        .unwrap_or(1);
    let side = size * grid;
    let mut atlas = RgbaImage::new(side, side);
    let mut cells = BTreeMap::new();
    for (index, fdid) in fdids.iter().enumerate() {
        let column = (index as u32) % grid;
        let row = (index as u32) / grid;
        cells.insert(*fdid, (row * grid + column) as u8);
        let Some(image) = textures.get(fdid) else {
            return Err(ImpostorError::Atlas(format!(
                "texture {fdid} disappeared from the decoded set"
            )));
        };
        let tile = if image.dimensions() == (size, size) {
            image.clone()
        } else {
            imageops::resize(image, size, size, FilterType::Lanczos3)
        };
        imageops::replace(
            &mut atlas,
            &tile,
            i64::from(column * size),
            i64::from(row * size),
        );
    }
    Ok((atlas, grid, if grid >= 2 { cells } else { BTreeMap::new() }))
}

/// Integer ceiling of the square root.
///
/// # Arguments
///
/// * `value` - The count (at least one).
///
/// # Returns
///
/// The smallest `g` with `g * g >= value`.
fn ceil_sqrt(value: usize) -> u32 {
    let mut grid = 1u32;
    while (grid as usize) * (grid as usize) < value {
        grid += 1;
    }
    grid
}

/// Builds the bake mesh of one species from its triangles and decoded textures.
///
/// Triangles whose texture is not in `textures` are dropped. Positions are centred on the horizontal bounding box
/// centre and lifted so the lowest point is at zero. Face normals are oriented away from the mesh centre. The
/// ambient occlusion is computed on the centred mesh.
///
/// # Arguments
///
/// * `triangles` - Triangles of the highest-detail skin, in M2 space.
/// * `textures` - Decoded RGBA textures keyed by effective `FileDataID`.
///
/// # Returns
///
/// The centred, textured species mesh.
///
/// # Errors
///
/// Returns [`ImpostorError::Atlas`] when no triangle has a decoded texture or the atlas needs more than 16 textures,
/// and [`ImpostorError::InvalidInput`] when the AO input is inconsistent.
pub fn build_species_mesh(
    triangles: &[SpeciesTriangle],
    textures: &BTreeMap<u32, RgbaImage>,
) -> Result<SpeciesMesh> {
    let kept: Vec<SpeciesTriangle> = triangles
        .iter()
        .copied()
        .filter(|triangle| textures.contains_key(&triangle.texture_fdid))
        .collect();
    if kept.is_empty() {
        return Err(ImpostorError::Atlas(
            "species has no locally readable textures".to_owned(),
        ));
    }
    let kept_fdids: Vec<u32> = kept.iter().map(|triangle| triangle.texture_fdid).collect();
    let (atlas, atlas_grid, cells) = combine_textures(&kept_fdids, textures)?;

    let mut minimum = [f32::INFINITY; 3];
    let mut maximum = [f32::NEG_INFINITY; 3];
    for triangle in &kept {
        for corner in triangle.positions {
            for axis in 0..3 {
                minimum[axis] = minimum[axis].min(corner[axis]);
                maximum[axis] = maximum[axis].max(corner[axis]);
            }
        }
    }
    let center_xy = [
        (minimum[0] + maximum[0]) * 0.5,
        (minimum[1] + maximum[1]) * 0.5,
    ];
    let center3 = [
        f64::from(center_xy[0]),
        f64::from(center_xy[1]),
        f64::from((minimum[2] + maximum[2]) * 0.5),
    ];

    let mut positions = Vec::with_capacity(kept.len() * 3);
    let mut uvs = Vec::with_capacity(kept.len() * 3);
    let mut normals_per_corner = Vec::with_capacity(kept.len() * 3);
    let mut face_normals = Vec::with_capacity(kept.len());
    let mut uv_cells = Vec::with_capacity(kept.len() * 3);
    for triangle in &kept {
        let [p0, p1, p2] = triangle.positions;
        let edge1 = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
        let edge2 = [p2[0] - p0[0], p2[1] - p0[1], p2[2] - p0[2]];
        let cross = [
            edge1[1] * edge2[2] - edge1[2] * edge2[1],
            edge1[2] * edge2[0] - edge1[0] * edge2[2],
            edge1[0] * edge2[1] - edge1[1] * edge2[0],
        ];
        let length = (cross[0] * cross[0] + cross[1] * cross[1] + cross[2] * cross[2])
            .sqrt()
            .max(1e-9);
        let mut normal = [cross[0] / length, cross[1] / length, cross[2] / length];
        let centroid = [
            f64::from((p0[0] + p1[0] + p2[0]) / 3.0),
            f64::from((p0[1] + p1[1] + p2[1]) / 3.0),
            f64::from((p0[2] + p1[2] + p2[2]) / 3.0),
        ];
        let side = f64::from(normal[0]) * (centroid[0] - center3[0])
            + f64::from(normal[1]) * (centroid[1] - center3[1])
            + f64::from(normal[2]) * (centroid[2] - center3[2]);
        if side < 0.0 {
            normal = [-normal[0], -normal[1], -normal[2]];
        }
        let cell = if atlas_grid >= 2 {
            cells.get(&triangle.texture_fdid).copied().unwrap_or(0)
        } else {
            0
        };
        face_normals.push(normal);
        for (corner, position) in triangle.positions.iter().enumerate() {
            positions.push([
                position[0] - center_xy[0],
                position[1] - center_xy[1],
                position[2] - minimum[2],
            ]);
            uvs.push(triangle.uvs[corner]);
            normals_per_corner.push(normal);
            uv_cells.push(cell);
        }
    }

    let ao = vertex_ao(&positions, &face_normals)?;
    let height = f64::from(maximum[2] - minimum[2]);
    let radius = positions
        .iter()
        .map(|p| f64::from(p[0] * p[0] + p[1] * p[1]).sqrt())
        .fold(0.0f64, f64::max);
    let bounds = MeshBounds {
        height,
        radius,
        center_z: height * 0.5,
        half_extent: height.max(radius * 2.0) * 0.55 * 1.06,
        texture_width: atlas.width(),
        texture_height: atlas.height(),
    };
    Ok(SpeciesMesh {
        triangles: kept.len(),
        colors: vec![[1.0, 1.0, 1.0]; positions.len()],
        positions,
        uvs,
        normals: normals_per_corner,
        ao,
        atlas,
        bounds,
        atlas_grid,
        uv_cells,
    })
}
