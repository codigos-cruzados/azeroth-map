//! Near-camera `WMSH` v1 meshes and species atlas WebP (port of `importer/src/wowmap_import/foliage_mesh.py`).
//!
//! The packer deduplicates corners exactly like `np.unique` on the structured vertex array: the unique vertices are
//! sorted lexicographically by their fields, and every corner keeps the index of its unique vertex. The atlas is
//! resized with a Lanczos filter when it exceeds the maximum size and encoded as lossy WebP.

use image::RgbaImage;
use image::imageops::FilterType;

use crate::error::EncodeError;
use crate::webp::encode_lossy;

/// Four-byte magic identifying a near-camera foliage mesh.
pub const WMSH_MAGIC: [u8; 4] = *b"WMSH";

/// Current `WMSH` binary format version.
pub const WMSH_VERSION: u16 = 1;

/// Header flag: 32-bit unsigned indices instead of 16-bit.
pub const WMSH_FLAG_INDEX_U32: u16 = 1;

/// Header flag: multi-cell atlas wrapping (`atlas_grid >= 2`) with the cell index in the vertex alpha byte.
pub const WMSH_FLAG_ATLAS_CELL_UV: u16 = 2;

/// Byte length of the `WMSH` header.
pub const WMSH_HEADER_SIZE: usize = 32;

/// Byte length of one packed `WMSH` vertex.
pub const WMSH_VERTEX_SIZE: usize = 28;

/// Maximum width or height in pixels of an exported species WebP atlas.
pub const WMSH_MAX_ATLAS_SIZE: u32 = 512;

/// WebP quality of the species atlas (the Python `quality=88`).
pub const SPECIES_ATLAS_WEBP_QUALITY: f32 = 88.0;

/// Bounds of one species in yards, as stored in `foliage/index.json` and used to frame the impostor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpeciesBounds {
    /// Total model height in yards (`max z - min z`).
    pub height: f64,
    /// Largest horizontal distance of a vertex from the centre, in yards.
    pub radius: f64,
    /// Vertical centre of the impostor box in yards (`height / 2`).
    pub center_z: f64,
    /// Impostor framing half-extent in yards.
    pub half_extent: f64,
    /// Width of the combined atlas in pixels.
    pub texture_width: f64,
    /// Height of the combined atlas in pixels.
    pub texture_height: f64,
}

/// One species converted to a centred, textured mesh (`SpeciesMesh` in the Python baker).
#[derive(Debug, Clone)]
pub struct SpeciesMesh {
    /// Centred corner positions in yards, feet at z = 0.
    pub positions: Vec<[f32; 3]>,
    /// Unclipped M2 texture coordinates, one per corner.
    pub uvs: Vec<[f32; 2]>,
    /// Face normals repeated per corner.
    pub normals: Vec<[f32; 3]>,
    /// Neutral vertex tint; the first `color_channels` components are used.
    pub colors: Vec<[f32; 4]>,
    /// Number of colour channels stored per corner, 3 or 4.
    pub color_channels: u8,
    /// Per-corner ambient visibility in `[0, 1]`.
    pub ao: Vec<f32>,
    /// Combined RGBA texture atlas.
    pub atlas: RgbaImage,
    /// Height, radius, centre, half-extent and atlas size.
    pub bounds: SpeciesBounds,
    /// Number of kept triangles.
    pub triangles: usize,
    /// Sub-textures per atlas side, `1..=4`.
    pub atlas_grid: u8,
    /// Optional sub-texture cell index (`row * atlas_grid + col`) per corner.
    pub uv_cells: Option<Vec<u8>>,
}

/// One packed `WMSH` vertex before deduplication, with the field order of the Python structured dtype.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Vertex {
    /// Position `x`, `y`, `z` in yards.
    pos: [f32; 3],
    /// Texture coordinates `u`, `v`.
    uv: [f32; 2],
    /// Quantized normal, `i8` per axis.
    normal: [i8; 3],
    /// Quantized ambient visibility.
    ao: u8,
    /// Quantized colour `r`, `g`, `b` and alpha (or atlas cell).
    rgba: [u8; 4],
}

/// Rounds a float to the nearest integer, ties to even, as `np.rint` does.
///
/// # Arguments
///
/// * `value` - The value to round.
///
/// # Returns
///
/// The rounded value.
fn rint(value: f32) -> f32 {
    value.round_ties_even()
}

/// Quantizes a `[0, 1]` float to a byte as `np.rint(np.clip(v, 0, 1) * 255).astype(uint8)` does.
///
/// # Arguments
///
/// * `value` - The value in `[0, 1]` (clipped first).
///
/// # Returns
///
/// The byte.
fn unit_to_u8(value: f32) -> u8 {
    rint(value.clamp(0.0, 1.0) * 255.0) as u8
}

/// Compares two vertices by their fields in the Python structured dtype order.
///
/// # Arguments
///
/// * `left` - The first vertex.
/// * `right` - The second vertex.
///
/// # Returns
///
/// The ordering, using float comparison for positions and UVs.
fn compare_vertices(left: &Vertex, right: &Vertex) -> std::cmp::Ordering {
    let floats = left
        .pos
        .iter()
        .chain(left.uv.iter())
        .zip(right.pos.iter().chain(right.uv.iter()))
        .map(|(a, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        .find(|ordering| !ordering.is_eq());
    if let Some(ordering) = floats {
        return ordering;
    }
    left.normal
        .cmp(&right.normal)
        .then(left.ao.cmp(&right.ao))
        .then(left.rgba.cmp(&right.rgba))
}

/// Deduplicates vertices like `np.unique(..., return_inverse=True)`.
///
/// # Arguments
///
/// * `vertices` - The vertex of every corner, in corner order.
///
/// # Returns
///
/// `(unique_vertices, inverse)` where `inverse[corner]` is the index of the corner's unique vertex.
fn unique_with_inverse(vertices: &[Vertex]) -> (Vec<Vertex>, Vec<u32>) {
    let mut order: Vec<usize> = (0..vertices.len()).collect();
    order.sort_by(|a, b| compare_vertices(&vertices[*a], &vertices[*b]));
    let mut unique: Vec<Vertex> = Vec::new();
    let mut inverse = vec![0u32; vertices.len()];
    for corner in order {
        let vertex = vertices[corner];
        let same = unique
            .last()
            .is_some_and(|last| compare_vertices(last, &vertex).is_eq());
        if !same {
            unique.push(vertex);
        }
        inverse[corner] = (unique.len() - 1) as u32;
    }
    (unique, inverse)
}

/// Encodes a `WMSH` v1 payload from a species mesh.
///
/// The header is followed by the deduplicated vertices and the index buffer. When there are no corners, only the header
/// is written, with a zero vertex and index count.
///
/// # Arguments
///
/// * `mesh` - The centred species mesh.
/// * `half_extent_yards` - Impostor framing half-extent in yards.
/// * `center_z_yards` - Vertical centre of the impostor box in yards.
/// * `height_yards` - Total model height in yards.
///
/// # Returns
///
/// The serialized `WMSH` payload.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `atlas_grid` is outside `1..=4`, the colour channel count is not 3 or 4,
/// `uv_cells` is missing for a multi-cell atlas or has a wrong length or an out-of-range value.
pub fn pack_wmesh(
    mesh: &SpeciesMesh,
    half_extent_yards: f32,
    center_z_yards: f32,
    height_yards: f32,
) -> Result<Vec<u8>, EncodeError> {
    let atlas_grid = mesh.atlas_grid;
    if !(1..=4).contains(&atlas_grid) {
        return Err(EncodeError::InvalidInput(format!(
            "atlas_grid must be in 1..4, got {atlas_grid}"
        )));
    }
    let corner_count = mesh.positions.len();
    if mesh.uvs.len() != corner_count {
        return Err(EncodeError::InvalidInput(format!(
            "uvs must have shape ({corner_count}, 2)"
        )));
    }
    if mesh.normals.len() != corner_count {
        return Err(EncodeError::InvalidInput(format!(
            "normals must have shape ({corner_count}, 3)"
        )));
    }
    if mesh.colors.len() != corner_count || !(mesh.color_channels == 3 || mesh.color_channels == 4)
    {
        return Err(EncodeError::InvalidInput(format!(
            "colors must have shape ({corner_count}, 3|4)"
        )));
    }
    if mesh.ao.len() != corner_count {
        return Err(EncodeError::InvalidInput(format!(
            "ao must have shape ({corner_count},)"
        )));
    }
    let grid_cells = u32::from(atlas_grid) * u32::from(atlas_grid);
    let mut uv_cells: Option<&[u8]> = None;
    if atlas_grid >= 2 {
        let cells = mesh.uv_cells.as_deref().ok_or_else(|| {
            EncodeError::InvalidInput(format!("uv_cells is required when atlas_grid={atlas_grid}"))
        })?;
        if cells.len() != corner_count {
            return Err(EncodeError::InvalidInput(format!(
                "uv_cells must have shape ({corner_count},)"
            )));
        }
        if corner_count > 0 && cells.iter().any(|cell| u32::from(*cell) >= grid_cells) {
            return Err(EncodeError::InvalidInput(format!(
                "uv_cells values must be in 0..{}",
                grid_cells - 1
            )));
        }
        uv_cells = Some(cells);
    }

    let grid_field = if atlas_grid >= 2 {
        u32::from(atlas_grid)
    } else {
        0
    };
    let base_flags = if atlas_grid >= 2 {
        WMSH_FLAG_ATLAS_CELL_UV
    } else {
        0
    };
    if corner_count == 0 {
        return Ok(encode_header(
            base_flags,
            0,
            0,
            half_extent_yards,
            center_z_yards,
            height_yards,
            grid_field,
        ));
    }

    let vertices: Vec<Vertex> = (0..corner_count)
        .map(|corner| {
            let position = mesh.positions[corner];
            let normal = mesh.normals[corner];
            let color = mesh.colors[corner];
            let alpha = match uv_cells {
                Some(cells) => cells[corner],
                None if mesh.color_channels == 4 => unit_to_u8(color[3]),
                None => 255,
            };
            Vertex {
                pos: position,
                uv: mesh.uvs[corner],
                normal: [
                    rint(normal[0].clamp(-1.0, 1.0) * 127.0) as i8,
                    rint(normal[1].clamp(-1.0, 1.0) * 127.0) as i8,
                    rint(normal[2].clamp(-1.0, 1.0) * 127.0) as i8,
                ],
                ao: unit_to_u8(mesh.ao[corner]),
                rgba: [
                    unit_to_u8(color[0]),
                    unit_to_u8(color[1]),
                    unit_to_u8(color[2]),
                    alpha,
                ],
            }
        })
        .collect();

    let (unique, inverse) = unique_with_inverse(&vertices);
    let vertex_count = unique.len();
    let index_count = inverse.len();
    let use_u32 = vertex_count > 0xFFFF;
    let mut flags = if use_u32 { WMSH_FLAG_INDEX_U32 } else { 0 };
    flags |= base_flags;

    let mut out = encode_header(
        flags,
        vertex_count as u32,
        index_count as u32,
        half_extent_yards,
        center_z_yards,
        height_yards,
        grid_field,
    );
    for vertex in &unique {
        out.extend_from_slice(&vertex.pos[0].to_le_bytes());
        out.extend_from_slice(&vertex.pos[1].to_le_bytes());
        out.extend_from_slice(&vertex.pos[2].to_le_bytes());
        out.extend_from_slice(&vertex.uv[0].to_le_bytes());
        out.extend_from_slice(&vertex.uv[1].to_le_bytes());
        out.push(vertex.normal[0] as u8);
        out.push(vertex.normal[1] as u8);
        out.push(vertex.normal[2] as u8);
        out.push(vertex.ao);
        out.extend_from_slice(&vertex.rgba);
    }
    for index in inverse {
        if use_u32 {
            out.extend_from_slice(&index.to_le_bytes());
        } else {
            out.extend_from_slice(&(index as u16).to_le_bytes());
        }
    }
    Ok(out)
}

/// Writes the 32-byte `WMSH` header.
///
/// Layout: `<4sHHIIfffI` (magic, version, flags, vertex count, index count, half-extent, centre z, height, grid).
///
/// # Arguments
///
/// * `flags` - The header flags.
/// * `vertex_count` - Number of unique vertices.
/// * `index_count` - Number of indices.
/// * `half_extent_yards` - Impostor half-extent.
/// * `center_z_yards` - Vertical centre.
/// * `height_yards` - Model height.
/// * `grid_field` - Atlas grid, or 0 for a single texture.
///
/// # Returns
///
/// The 32 header bytes.
fn encode_header(
    flags: u16,
    vertex_count: u32,
    index_count: u32,
    half_extent_yards: f32,
    center_z_yards: f32,
    height_yards: f32,
    grid_field: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(WMSH_HEADER_SIZE);
    out.extend_from_slice(&WMSH_MAGIC);
    out.extend_from_slice(&WMSH_VERSION.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&vertex_count.to_le_bytes());
    out.extend_from_slice(&index_count.to_le_bytes());
    out.extend_from_slice(&half_extent_yards.to_le_bytes());
    out.extend_from_slice(&center_z_yards.to_le_bytes());
    out.extend_from_slice(&height_yards.to_le_bytes());
    out.extend_from_slice(&grid_field.to_le_bytes());
    out
}

/// Resizes an atlas when it is larger than `max_size` and encodes it as lossy WebP.
///
/// The aspect ratio is kept: the scale is `min(max / width, max / height)`, and each new side is `round(side * scale)`,
/// at least 1 pixel, rounded half to even as Python's `round` does. Images that already fit are encoded unchanged.
///
/// # Arguments
///
/// * `atlas` - The RGBA species atlas.
/// * `max_size` - Maximum width or height in pixels; must be positive.
///
/// # Returns
///
/// The WebP bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `max_size` is zero, and [`EncodeError::Webp`] when encoding fails.
pub fn encode_species_atlas_webp(atlas: &RgbaImage, max_size: u32) -> Result<Vec<u8>, EncodeError> {
    if max_size == 0 {
        return Err(EncodeError::InvalidInput(format!(
            "max_size must be positive, got {max_size}"
        )));
    }
    let (width, height) = atlas.dimensions();
    let resized;
    let image: &RgbaImage = if width > max_size || height > max_size {
        let scale =
            (f64::from(max_size) / f64::from(width)).min(f64::from(max_size) / f64::from(height));
        let new_width = ((f64::from(width) * scale).round_ties_even()).max(1.0) as u32;
        let new_height = ((f64::from(height) * scale).round_ties_even()).max(1.0) as u32;
        resized = image::imageops::resize(atlas, new_width, new_height, FilterType::Lanczos3);
        &resized
    } else {
        atlas
    };
    encode_lossy(
        image.as_raw(),
        image.width(),
        image.height(),
        SPECIES_ATLAS_WEBP_QUALITY,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn triangle_mesh(atlas_grid: u8, uv_cells: Option<Vec<u8>>) -> SpeciesMesh {
        SpeciesMesh {
            positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            colors: vec![[1.0, 0.5, 0.25, 1.0]; 3],
            color_channels: 4,
            ao: vec![1.0, 0.5, 0.0],
            atlas: RgbaImage::from_pixel(4, 4, Rgba([60, 120, 40, 255])),
            bounds: SpeciesBounds {
                height: 1.0,
                radius: 1.0,
                center_z: 0.5,
                half_extent: 2.0,
                texture_width: 4.0,
                texture_height: 4.0,
            },
            triangles: 1,
            atlas_grid,
            uv_cells,
        }
    }

    #[test]
    fn pack_wmesh_writes_valid_header_and_rejects_bad_inputs() {
        let bytes = pack_wmesh(&triangle_mesh(1, None), 2.5, 1.0, 3.0).expect("valid wmesh");
        assert_eq!(&bytes[0..4], &WMSH_MAGIC);
        assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), WMSH_VERSION);
        assert_eq!(
            u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            3
        );
        assert_eq!(
            u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            3
        );
        assert_eq!(bytes.len(), WMSH_HEADER_SIZE + 3 * 28 + 3 * 2);

        let multi = pack_wmesh(&triangle_mesh(2, Some(vec![0, 1, 3])), 2.5, 1.0, 3.0)
            .expect("multi-cell wmesh");
        let flags = u16::from_le_bytes([multi[6], multi[7]]);
        assert_ne!(flags & WMSH_FLAG_ATLAS_CELL_UV, 0);

        assert!(pack_wmesh(&triangle_mesh(0, None), 1.0, 1.0, 1.0).is_err());
        assert!(pack_wmesh(&triangle_mesh(2, None), 1.0, 1.0, 1.0).is_err());
        assert!(pack_wmesh(&triangle_mesh(2, Some(vec![0, 1, 4])), 1.0, 1.0, 1.0).is_err());
    }

    #[test]
    fn encode_species_atlas_webp_resizes_and_rejects_zero_max_size() {
        let atlas = RgbaImage::from_pixel(64, 32, Rgba([40, 160, 40, 255]));
        let webp = encode_species_atlas_webp(&atlas, 16).expect("encode webp");
        assert_eq!(&webp[0..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
        let decoded = image::load_from_memory(&webp).expect("decode webp");
        assert_eq!((decoded.width(), decoded.height()), (16, 8));
        assert!(encode_species_atlas_webp(&atlas, 0).is_err());
    }
}
