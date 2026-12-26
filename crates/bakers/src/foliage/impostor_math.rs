//! Pure math of the impostor baker: port of `importer/src/wowmap_import/impostor.py`.
//!
//! Covers the view math (`_unit`, `_look_at`, `_ortho`, `hemi_decode`, `card_basis`), the edge dilation (`_dilate`), the
//! alpha-weighted mip chain (`alpha_weighted_mips`), the texture atlas (`_combine_textures`) and the centred species mesh
//! (`load_species_mesh`, here taking the data already read). The ambient occlusion lives in [`crate::foliage::vertex_ao`].
//! The moderngl render, the KTX2 writes and the CASC reads stay in the `cli` crate.
//!
//! Precision follows numpy: the mesh arrays are `float32` and the view, dilation and mip maths are `float64`. Where numpy
//! uses a BLAS or a SIMD path (dot products, transcendental functions) the Rust result can differ in the last bit.

use std::collections::{BTreeMap, BTreeSet};

use image::RgbaImage;
use image::imageops::{FilterType, replace, resize};

use crate::error::EncodeError;
use crate::foliage::mesh::{SpeciesBounds, SpeciesMesh};
use crate::foliage::vertex_ao::vertex_ao;

pub use crate::foliage::vertex_ao::AO_RAYS;

/// Alpha cutoff used by the bake and the viewer (`ALPHA_CLAMP` in the Python baker).
pub const ALPHA_CLAMP: f64 = 0.5;

/// Zstandard level applied to every baked KTX2 page (`KTX2_ZSTD_LEVEL` in the Python baker, the repack default).
pub const KTX2_ZSTD_LEVEL: i32 = crate::foliage::repack::DEFAULT_ZSTD_LEVEL;

/// Neighbour offsets `(dy, dx)` of the dilation, in the order the Python loop visits them.
const DILATE_OFFSETS: [(isize, isize); 8] = [
    (-1, -1),
    (-1, 0),
    (-1, 1),
    (0, -1),
    (0, 1),
    (1, -1),
    (1, 0),
    (1, 1),
];

/// Builds an [`EncodeError::InvalidInput`] from a message.
///
/// # Arguments
///
/// * `message` - The reason the input was rejected.
///
/// # Returns
///
/// The error value.
fn invalid(message: impl Into<String>) -> EncodeError {
    EncodeError::InvalidInput(message.into())
}

/// Dot product of two `f64` vectors.
///
/// # Arguments
///
/// * `a` - First vector.
/// * `b` - Second vector.
///
/// # Returns
///
/// `a · b`, summed left to right.
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// Cross product of two `f64` vectors, in numpy's component order.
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

/// Euclidean length of an `f64` vector.
///
/// # Arguments
///
/// * `v` - The vector.
///
/// # Returns
///
/// `sqrt(x² + y² + z²)`.
fn norm3(v: [f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

/// Normalises a 3D vector (`_unit`).
///
/// # Arguments
///
/// * `vector` - The vector to normalise.
///
/// # Returns
///
/// The unit vector, or the input unchanged when its length is below `1e-9`.
#[must_use]
pub fn unit(vector: [f64; 3]) -> [f64; 3] {
    let length = norm3(vector);
    if length < 1e-9 {
        vector
    } else {
        [vector[0] / length, vector[1] / length, vector[2] / length]
    }
}

/// Builds a row-major look-at view matrix (`_look_at`).
///
/// # Arguments
///
/// * `eye` - Camera position.
/// * `target` - Point the camera looks at.
/// * `up` - Up vector.
///
/// # Returns
///
/// The 4x4 view matrix, `matrix[row][column]`. When `up` is parallel to the view direction, the right vector falls back to
/// `(1, 0, 0)`.
#[must_use]
pub fn look_at(eye: [f64; 3], target: [f64; 3], up: [f64; 3]) -> [[f64; 4]; 4] {
    let forward = unit([target[0] - eye[0], target[1] - eye[1], target[2] - eye[2]]);
    let mut right = unit(cross3(forward, up));
    if norm3(right) < 1e-9 {
        right = [1.0, 0.0, 0.0];
    }
    let true_up = cross3(right, forward);
    let mut matrix = [[0.0_f64; 4]; 4];
    matrix[0][0] = right[0];
    matrix[0][1] = right[1];
    matrix[0][2] = right[2];
    matrix[1][0] = true_up[0];
    matrix[1][1] = true_up[1];
    matrix[1][2] = true_up[2];
    matrix[2][0] = -forward[0];
    matrix[2][1] = -forward[1];
    matrix[2][2] = -forward[2];
    matrix[3][3] = 1.0;
    matrix[0][3] = -dot3(right, eye);
    matrix[1][3] = -dot3(true_up, eye);
    matrix[2][3] = dot3(forward, eye);
    matrix
}

/// Builds an OpenGL orthographic projection matrix (`_ortho`).
///
/// # Arguments
///
/// * `half` - Half width and height of the view box.
/// * `near` - Near plane distance.
/// * `far` - Far plane distance.
///
/// # Returns
///
/// The 4x4 projection matrix, `matrix[row][column]`.
#[must_use]
pub fn ortho(half: f64, near: f64, far: f64) -> [[f64; 4]; 4] {
    let mut matrix = [[0.0_f64; 4]; 4];
    matrix[0][0] = 1.0 / half;
    matrix[1][1] = 1.0 / half;
    matrix[2][2] = -2.0 / (far - near);
    matrix[2][3] = -(far + near) / (far - near);
    matrix[3][3] = 1.0;
    matrix
}

/// Decodes an upper-hemisphere octahedral UV in `[0, 1]²` to a unit direction (`hemi_decode`).
///
/// The hemisphere axis is world +Z (up), so the centre of the atlas is the top view and the border is the horizon.
/// Horizontal axes are `x` (east) and `y` (south), matching the M2 and map frames.
///
/// # Arguments
///
/// * `uv` - Octahedral coordinates `[u, v]`.
///
/// # Returns
///
/// The unit direction from the tree toward the camera.
#[must_use]
pub fn hemi_decode(uv: [f64; 2]) -> [f64; 3] {
    let (u, v) = (uv[0], uv[1]);
    let x = u - v;
    let y = -1.0 + u + v;
    let z = 1.0 - x.abs() - y.abs();
    unit([x, y, z.max(0.0)])
}

/// Builds the card basis for a tree-to-camera direction (`card_basis`).
///
/// # Arguments
///
/// * `forward` - Unit direction from the tree toward the camera.
///
/// # Returns
///
/// `(right, up)` world vectors. `right` falls back to `(1, 0, 0)` when `forward` is parallel to +Z.
#[must_use]
pub fn card_basis(forward: [f64; 3]) -> ([f64; 3], [f64; 3]) {
    let mut right = cross3([0.0, 0.0, 1.0], forward);
    if norm3(right) < 1e-6 {
        right = [1.0, 0.0, 0.0];
    }
    let right = unit(right);
    let up = unit(cross3(forward, right));
    (right, up)
}

/// Clamps a value to `[0, 255]` and truncates it to a byte, as `np.clip(...).astype(np.uint8)` does.
///
/// # Arguments
///
/// * `value` - The value to convert.
///
/// # Returns
///
/// The byte value.
fn clip_to_byte(value: f64) -> u8 {
    value.clamp(0.0, 255.0) as u8
}

/// Fills transparent pixels from opaque neighbours, in place (`_dilate`).
///
/// Each ring averages the eight neighbours that are opaque in the current mask and marks the pixels it filled as opaque.
/// The Python baker calls it on RGB views (3 channels) and on the surface (4 channels), so the channel count is a
/// parameter. Pixels are laid out interleaved: pixel `p` starts at byte `p * stride`.
///
/// # Arguments
///
/// * `pixels` - Interleaved 8-bit pixels, `width * height * stride` bytes, updated in place.
/// * `width` - Width in pixels.
/// * `height` - Height in pixels.
/// * `stride` - Bytes per pixel in `pixels`.
/// * `channels` - Channels per pixel to fill, from the first byte of each pixel; at most `stride`.
/// * `mask` - `width * height` opaque flags, row-major.
/// * `iterations` - Number of rings.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the buffer or the mask lengths do not match the dimensions, or `channels`
/// exceeds `stride`.
pub fn dilate(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    channels: usize,
    mask: &[bool],
    iterations: u32,
) -> Result<(), EncodeError> {
    let pixel_count = width * height;
    if mask.len() != pixel_count || pixels.len() != pixel_count * stride || channels > stride {
        return Err(invalid(format!(
            "dilation buffers do not match {width}x{height} pixels with {stride} bytes each and {channels} channels"
        )));
    }
    let mut work: Vec<Vec<f64>> = (0..channels)
        .map(|channel| {
            (0..pixel_count)
                .map(|pixel| f64::from(pixels[pixel * stride + channel]))
                .collect()
        })
        .collect();
    let mut current = mask.to_vec();
    for _ in 0..iterations {
        let mut accumulated = vec![vec![0.0_f64; pixel_count]; channels];
        let mut counts = vec![0.0_f64; pixel_count];
        for y in 0..height {
            for x in 0..width {
                let pixel = y * width + x;
                for (dy, dx) in DILATE_OFFSETS {
                    let ny = y as isize + dy;
                    let nx = x as isize + dx;
                    if ny < 0 || nx < 0 || ny >= height as isize || nx >= width as isize {
                        continue;
                    }
                    let neighbour = ny as usize * width + nx as usize;
                    if !current[neighbour] {
                        continue;
                    }
                    counts[pixel] += 1.0;
                    for (channel, sums) in accumulated.iter_mut().enumerate() {
                        sums[pixel] += work[channel][neighbour];
                    }
                }
            }
        }
        let grow: Vec<bool> = (0..pixel_count)
            .map(|pixel| !current[pixel] && counts[pixel] > 0.0)
            .collect();
        for (channel, values) in work.iter_mut().enumerate() {
            for pixel in 0..pixel_count {
                if grow[pixel] {
                    values[pixel] = accumulated[channel][pixel] / counts[pixel];
                }
            }
        }
        for pixel in 0..pixel_count {
            if grow[pixel] {
                current[pixel] = true;
            }
        }
    }
    for (channel, values) in work.iter().enumerate() {
        for (pixel, value) in values.iter().enumerate() {
            pixels[pixel * stride + channel] = clip_to_byte(*value);
        }
    }
    Ok(())
}

/// A RGBA image held as `f64` cells for the mip chain, row-major.
#[derive(Debug, Clone)]
struct Grid {
    /// Width in cells.
    width: usize,
    /// Height in cells.
    height: usize,
    /// Cells, row-major, `width * height` of them.
    cells: Vec<[f64; 4]>,
}

impl Grid {
    /// Copies an 8-bit RGBA image into `f64` cells.
    ///
    /// # Arguments
    ///
    /// * `image` - The source image.
    ///
    /// # Returns
    ///
    /// The grid with the same dimensions.
    fn from_rgba(image: &RgbaImage) -> Self {
        Grid {
            width: image.width() as usize,
            height: image.height() as usize,
            cells: image.pixels().map(|pixel| pixel.0.map(f64::from)).collect(),
        }
    }

    /// Keeps the top-left `height x width` cells.
    ///
    /// # Arguments
    ///
    /// * `height` - Rows to keep, at most the current height.
    /// * `width` - Columns to keep, at most the current width.
    ///
    /// # Returns
    ///
    /// The cropped grid.
    fn crop(&self, height: usize, width: usize) -> Grid {
        let mut cells = Vec::with_capacity(height * width);
        for y in 0..height {
            for x in 0..width {
                cells.push(self.cells[y * self.width + x]);
            }
        }
        Grid {
            width,
            height,
            cells,
        }
    }

    /// Converts the grid back to an 8-bit RGBA image, clipping every channel to `[0, 255]`.
    ///
    /// # Returns
    ///
    /// The image.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError::InvalidInput`] when the cell count does not match the dimensions.
    fn to_rgba(&self) -> Result<RgbaImage, EncodeError> {
        let bytes: Vec<u8> = self
            .cells
            .iter()
            .flat_map(|cell| cell.map(clip_to_byte))
            .collect();
        let width =
            u32::try_from(self.width).map_err(|_| invalid("mip width does not fit in u32"))?;
        let height =
            u32::try_from(self.height).map_err(|_| invalid("mip height does not fit in u32"))?;
        RgbaImage::from_raw(width, height, bytes)
            .ok_or_else(|| invalid("mip buffer does not match its dimensions"))
    }
}

/// Returns the flat indices of the 2x2 block at `(i, j)` in the order Python sums it: `(2i, 2j)`, `(2i+1, 2j)`,
/// `(2i, 2j+1)`, `(2i+1, 2j+1)`.
///
/// # Arguments
///
/// * `width` - Width of the grid in cells (even).
/// * `i` - Block row.
/// * `j` - Block column.
///
/// # Returns
///
/// The four flat cell indices.
fn block(width: usize, i: usize, j: usize) -> [usize; 4] {
    let top = 2 * i * width + 2 * j;
    let bottom = top + width;
    [top, bottom, top + 1, bottom + 1]
}

/// Sums four values left to right, as numpy's element-wise `a + b + c + d` does.
///
/// # Arguments
///
/// * `values` - The four values in block order.
///
/// # Returns
///
/// `((a + b) + c) + d`.
fn sum4(values: [f64; 4]) -> f64 {
    values[0] + values[1] + values[2] + values[3]
}

/// Generates the alpha-weighted albedo mips and the surface mips (`alpha_weighted_mips`).
///
/// Each level halves the size (dropping an odd last row or column). Albedo colour is averaged premultiplied by alpha and
/// divided back by the pooled alpha; the normal is averaged weighted by alpha and renormalised; the other surface channels
/// are averaged with the same weights.
///
/// # Arguments
///
/// * `albedo` - Base RGBA image.
/// * `surface` - Base RGBA image of the card-space normal, depth and ambient occlusion, same size as `albedo`.
///
/// # Returns
///
/// `(albedo_levels, surface_levels)`, base level first.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the two images differ in size, or a level cannot be built.
pub fn alpha_weighted_mips(
    albedo: &RgbaImage,
    surface: &RgbaImage,
) -> Result<(Vec<RgbaImage>, Vec<RgbaImage>), EncodeError> {
    if albedo.dimensions() != surface.dimensions() {
        return Err(invalid(format!(
            "albedo is {:?} but surface is {:?}; the mip chain needs equal sizes",
            albedo.dimensions(),
            surface.dimensions()
        )));
    }
    let mut albedo_levels = vec![albedo.clone()];
    let mut surface_levels = vec![surface.clone()];
    let mut current_albedo = Grid::from_rgba(albedo);
    let mut current_surface = Grid::from_rgba(surface);
    while current_albedo.height > 1 && current_albedo.width > 1 {
        let height = current_albedo.height / 2 * 2;
        let width = current_albedo.width / 2 * 2;
        current_albedo = current_albedo.crop(height, width);
        current_surface = current_surface.crop(height, width);
        let alpha: Vec<f64> = current_albedo
            .cells
            .iter()
            .map(|cell| cell[3] / 255.0)
            .collect();
        let half_height = height / 2;
        let half_width = width / 2;
        let mut next_albedo = Vec::with_capacity(half_height * half_width);
        let mut next_surface = Vec::with_capacity(half_height * half_width);
        for i in 0..half_height {
            for j in 0..half_width {
                let cells = block(width, i, j);

                let pooled_alpha = sum4(cells.map(|cell| alpha[cell])) * 0.25;
                let safe_alpha = if pooled_alpha > 1e-5 {
                    pooled_alpha
                } else {
                    1.0
                };
                let mut albedo_cell = [0.0_f64; 4];
                for (channel, out) in albedo_cell.iter_mut().take(3).enumerate() {
                    let pooled =
                        sum4(cells.map(|cell| current_albedo.cells[cell][channel] * alpha[cell]))
                            * 0.25;
                    *out = (pooled / safe_alpha).clamp(0.0, 255.0);
                }
                albedo_cell[3] = pooled_alpha * 255.0;
                next_albedo.push(albedo_cell);

                let normal_weight = sum4(cells.map(|cell| alpha[cell])) * 0.25;
                let safe_weight = if normal_weight > 1e-5 {
                    normal_weight
                } else {
                    1.0
                };
                let average = |value: &dyn Fn(usize) -> f64| -> f64 {
                    let total = sum4(cells.map(|cell| value(cell) * alpha[cell]));
                    total * 0.25 / safe_weight
                };
                let nx = |cell: usize| current_surface.cells[cell][0] / 127.5 - 1.0;
                let ny = |cell: usize| current_surface.cells[cell][1] / 127.5 - 1.0;
                let nz = |cell: usize| {
                    let x = nx(cell);
                    let y = ny(cell);
                    (1.0 - x * x - y * y).max(0.0).sqrt()
                };
                let average_x = average(&nx);
                let average_y = average(&ny);
                let average_z = average(&nz);
                let length =
                    (average_x * average_x + average_y * average_y + average_z * average_z).sqrt();
                let length = if length > 1e-6 { length } else { 1.0 };
                let surface_cell = [
                    (average_x / length * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0,
                    (average_y / length * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0,
                    average(&|cell: usize| current_surface.cells[cell][2]),
                    average(&|cell: usize| current_surface.cells[cell][3]),
                ];
                next_surface.push(surface_cell);
            }
        }
        current_albedo = Grid {
            width: half_width,
            height: half_height,
            cells: next_albedo,
        };
        current_surface = Grid {
            width: half_width,
            height: half_height,
            cells: next_surface,
        };
        albedo_levels.push(current_albedo.to_rgba()?);
        surface_levels.push(current_surface.to_rgba()?);
    }
    Ok((albedo_levels, surface_levels))
}

/// The atlas and the per-triangle cells produced by [`combine_textures`].
#[derive(Debug, Clone)]
pub struct CombinedTextures {
    /// The square atlas, `size * grid` pixels on each side.
    pub atlas: RgbaImage,
    /// The triangle UVs, unchanged (raw M2 UVs are kept so that repeat and `fract()` wrapping work).
    pub uvs: Vec<[[f32; 2]; 3]>,
    /// Sub-textures per atlas side, `ceil(sqrt(n))` for `n` textures, in `1..=4`.
    pub grid: u8,
    /// Cell index (`row * grid + column`) of every triangle; all zero when `grid` is 1.
    pub tri_cells: Vec<u8>,
}

/// Packs the species textures into a square atlas and assigns per-triangle cell indices (`_combine_textures`).
///
/// The atlas is a `grid x grid` sheet with `grid = ceil(sqrt(n))`, where `n` is the number of distinct triangle textures that
/// are available. Each texture is scaled to the largest texture size with Lanczos resampling when needed.
///
/// # Arguments
///
/// * `tri_uvs` - Per-triangle UVs, three per triangle.
/// * `tri_fdids` - Effective texture `FileDataID` of each triangle, aligned with `tri_uvs`.
/// * `textures` - Decoded RGBA textures by `FileDataID`.
///
/// # Returns
///
/// The atlas, the UVs and the per-triangle cells.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when no triangle texture is available, more than 16 are needed, or the lengths
/// differ.
pub fn combine_textures(
    tri_uvs: &[[[f32; 2]; 3]],
    tri_fdids: &[u32],
    textures: &BTreeMap<u32, RgbaImage>,
) -> Result<CombinedTextures, EncodeError> {
    if tri_uvs.len() != tri_fdids.len() {
        return Err(invalid(
            "one UV triple and one texture id per triangle are required",
        ));
    }
    let present: BTreeSet<u32> = tri_fdids
        .iter()
        .copied()
        .filter(|fdid| textures.contains_key(fdid))
        .collect();
    if present.is_empty() {
        return Err(invalid("species has no available textures"));
    }
    let count = present.len();
    let grid = (count as f64).sqrt().ceil() as usize;
    if grid > 4 {
        return Err(invalid(format!(
            "species has {count} available textures; the baker supports up to 16"
        )));
    }
    let size = textures
        .values()
        .map(|image| image.width().max(image.height()))
        .max()
        .unwrap_or(0);
    let side = size * grid as u32;
    let mut atlas = RgbaImage::new(side, side);
    let mut cells: BTreeMap<u32, u8> = BTreeMap::new();
    for (index, fdid) in present.iter().enumerate() {
        let column = index % grid;
        let row = index / grid;
        cells.insert(*fdid, (row * grid + column) as u8);
        let Some(image) = textures.get(fdid) else {
            continue;
        };
        let resized;
        let source = if image.dimensions() == (size, size) {
            image
        } else {
            resized = resize(image, size, size, FilterType::Lanczos3);
            &resized
        };
        replace(
            &mut atlas,
            source,
            i64::from(column as u32 * size),
            i64::from(row as u32 * size),
        );
    }
    let tri_cells = if grid >= 2 {
        tri_fdids
            .iter()
            .map(|fdid| cells.get(fdid).copied().unwrap_or(0))
            .collect()
    } else {
        vec![0_u8; tri_fdids.len()]
    };
    Ok(CombinedTextures {
        atlas,
        uvs: tri_uvs.to_vec(),
        grid: grid as u8,
        tri_cells,
    })
}

/// The M2 data and textures a species mesh is built from, all already read.
#[derive(Debug, Clone, Copy)]
pub struct SpeciesMeshParts<'a> {
    /// Local vertex positions of the M2 (`m2.vertices`), in yards with +Z up.
    pub vertices: &'a [[f32; 3]],
    /// Primary texture coordinates of the M2 (`m2.uvs`), one per vertex.
    pub uvs: &'a [[f32; 2]],
    /// Triangles of the selected skin as vertex indices (`skin.triangles`).
    pub triangles: &'a [[u32; 3]],
    /// Effective texture `FileDataID` of each triangle after material resolution, `0` when there is none.
    pub effective_fdids: &'a [u32],
    /// Decoded RGBA textures by `FileDataID`; only the textures that could be read locally.
    pub textures: &'a BTreeMap<u32, RgbaImage>,
}

/// Builds a centred, textured species mesh from already-read M2 data (`load_species_mesh`, minus the reads).
///
/// Triangles whose texture is not available are dropped. Positions are centred on the xy bounding box and the base sits
/// at z = 0. Face normals point away from the mesh centre. The ambient occlusion uses [`AO_RAYS`] rays per vertex. All
/// arithmetic on positions, normals and centroids is `f32`, as in numpy.
///
/// # Arguments
///
/// * `parts` - The M2 geometry, the per-triangle texture ids and the decoded textures.
///
/// # Returns
///
/// The species mesh, with one entry per corner in the `positions`, `uvs`, `normals`, `colors`, `ao` and `uv_cells` arrays.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the lengths differ, a triangle indexes past the vertex or UV table, no
/// triangle has a locally readable texture, or the atlas cannot be built.
pub fn species_mesh_from_parts(parts: &SpeciesMeshParts<'_>) -> Result<SpeciesMesh, EncodeError> {
    if parts.effective_fdids.len() != parts.triangles.len() {
        return Err(invalid("one effective texture id per triangle is required"));
    }
    for triangle in parts.triangles {
        for vertex in triangle {
            gather(parts.vertices, *vertex, "vertex")?;
            gather(parts.uvs, *vertex, "uv")?;
        }
    }

    let mut tri_positions: Vec<[[f32; 3]; 3]> = Vec::new();
    let mut tri_uvs: Vec<[[f32; 2]; 3]> = Vec::new();
    let mut tri_fdids: Vec<u32> = Vec::new();
    for (triangle, fdid) in parts.triangles.iter().zip(parts.effective_fdids) {
        if !parts.textures.contains_key(fdid) {
            continue;
        }
        let mut positions = [[0.0_f32; 3]; 3];
        let mut uvs = [[0.0_f32; 2]; 3];
        for (corner, vertex) in triangle.iter().enumerate() {
            positions[corner] = gather(parts.vertices, *vertex, "vertex")?;
            uvs[corner] = gather(parts.uvs, *vertex, "uv")?;
        }
        tri_positions.push(positions);
        tri_uvs.push(uvs);
        tri_fdids.push(*fdid);
    }
    if tri_positions.is_empty() {
        return Err(invalid("species has no locally readable textures"));
    }

    let combined = combine_textures(&tri_uvs, &tri_fdids, parts.textures)?;
    let corner_cells: Vec<u8> = combined
        .tri_cells
        .iter()
        .flat_map(|cell| [*cell; 3])
        .collect();

    let flat: Vec<[f32; 3]> = tri_positions
        .iter()
        .flat_map(|triangle| triangle.iter().copied())
        .collect();
    let first = flat
        .first()
        .copied()
        .ok_or_else(|| invalid("species has no corners"))?;
    let mut minimum = first;
    let mut maximum = first;
    for point in &flat {
        for axis in 0..3 {
            minimum[axis] = minimum[axis].min(point[axis]);
            maximum[axis] = maximum[axis].max(point[axis]);
        }
    }
    let center_xy = [
        (minimum[0] + maximum[0]) * 0.5,
        (minimum[1] + maximum[1]) * 0.5,
    ];
    let positions: Vec<[f32; 3]> = flat
        .iter()
        .map(|point| {
            [
                point[0] - center_xy[0],
                point[1] - center_xy[1],
                point[2] - minimum[2],
            ]
        })
        .collect();

    let mut normals: Vec<[f32; 3]> = Vec::with_capacity(tri_positions.len());
    for triangle in &tri_positions {
        let edge1 = sub3_f32(triangle[1], triangle[0]);
        let edge2 = sub3_f32(triangle[2], triangle[0]);
        let cross = cross3_f32(edge1, edge2);
        let divisor = norm3_f32(cross).max(1e-9_f32);
        normals.push([cross[0] / divisor, cross[1] / divisor, cross[2] / divisor]);
    }
    let center3 = [center_xy[0], center_xy[1], (minimum[2] + maximum[2]) * 0.5];
    for (normal, triangle) in normals.iter_mut().zip(&tri_positions) {
        let centroid = centroid_f32(*triangle);
        let weighted = [
            normal[0] * (centroid[0] - center3[0]),
            normal[1] * (centroid[1] - center3[1]),
            normal[2] * (centroid[2] - center3[2]),
        ];
        let dot = weighted[0] + weighted[1] + weighted[2];
        if dot < 0.0 {
            *normal = [-normal[0], -normal[1], -normal[2]];
        }
    }
    let corner_normals: Vec<[f32; 3]> = normals.iter().flat_map(|normal| [*normal; 3]).collect();

    let ao = vertex_ao(&positions, &normals, AO_RAYS)?;

    let height = f64::from(maximum[2] - minimum[2]);
    let radius = f64::from(
        positions
            .iter()
            .map(|point| (point[0] * point[0] + point[1] * point[1]).sqrt())
            .fold(f32::NEG_INFINITY, f32::max),
    );
    let atlas_width = combined.atlas.width();
    let atlas_height = combined.atlas.height();
    let bounds = SpeciesBounds {
        height,
        radius,
        center_z: height * 0.5,
        half_extent: height.max(radius * 2.0) * 0.55 * 1.06,
        texture_width: f64::from(atlas_width),
        texture_height: f64::from(atlas_height),
    };
    let uvs: Vec<[f32; 2]> = combined
        .uvs
        .iter()
        .flat_map(|triangle| triangle.iter().copied())
        .collect();
    let colors = vec![[1.0_f32; 4]; positions.len()];
    Ok(SpeciesMesh {
        positions,
        uvs,
        normals: corner_normals,
        colors,
        color_channels: 3,
        ao,
        atlas: combined.atlas,
        bounds,
        triangles: tri_positions.len(),
        atlas_grid: combined.grid,
        uv_cells: Some(corner_cells),
    })
}

/// Reads one element of a table by index.
///
/// # Arguments
///
/// * `table` - The table to read.
/// * `index` - The index, as stored in a triangle.
/// * `what` - Name of the table, for the error message.
///
/// # Returns
///
/// The element.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the index is past the end of the table.
fn gather<T: Copy>(table: &[T], index: u32, what: &str) -> Result<T, EncodeError> {
    table.get(index as usize).copied().ok_or_else(|| {
        invalid(format!(
            "triangle index {index} is outside the M2 {what} table"
        ))
    })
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
fn sub3_f32(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

/// Cross product of two `f32` vectors, in numpy's component order.
///
/// # Arguments
///
/// * `a` - First vector.
/// * `b` - Second vector.
///
/// # Returns
///
/// `a × b`, every product and difference rounded to `f32`.
fn cross3_f32(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Euclidean length of an `f32` vector, `sqrt(x² + y² + z²)` evaluated in `f32`.
///
/// # Arguments
///
/// * `v` - The vector.
///
/// # Returns
///
/// The length.
fn norm3_f32(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

/// Centroid of a triangle, computed as numpy's `mean(axis=1)` does for `f32` data.
///
/// The three corners are summed in `f32`, then divided by three in `f64` and rounded back to `f32`, because numpy divides by
/// an `intp` count.
///
/// # Arguments
///
/// * `triangle` - The three corners.
///
/// # Returns
///
/// The centroid.
fn centroid_f32(triangle: [[f32; 3]; 3]) -> [f32; 3] {
    let mut centroid = [0.0_f32; 3];
    for (axis, out) in centroid.iter_mut().enumerate() {
        let sum = triangle[0][axis] + triangle[1][axis] + triangle[2][axis];
        *out = (f64::from(sum) / 3.0) as f32;
    }
    centroid
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn view_math_hemi_decode_and_card_basis_match_orthonormal_rules() {
        assert_eq!(unit([0.0, 0.0, 0.0]), [0.0, 0.0, 0.0]);
        let u = unit([3.0, 4.0, 0.0]);
        assert!((norm3(u) - 1.0).abs() < 1e-12);

        let view = look_at([0.0, -5.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, 1.0]);
        assert!((view[3][3] - 1.0).abs() < 1e-12);
        // Parallel up triggers right fallback (1, 0, 0).
        let view_up = look_at([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], [0.0, 0.0, 1.0]);
        assert!((view_up[0][0] - 1.0).abs() < 1e-12);

        let proj = ortho(10.0, 1.0, 21.0);
        assert!((proj[0][0] - 0.1).abs() < 1e-12);
        assert!((proj[2][2] - (-0.1)).abs() < 1e-12);

        let top = hemi_decode([0.5, 0.5]);
        assert!((top[2] - 1.0).abs() < 1e-12);
        let (r, up) = card_basis([0.0, 0.0, 1.0]);
        assert!((dot3(r, up)).abs() < 1e-9);
        let (r2, up2) = card_basis([0.0, 1.0, 0.0]);
        assert!((dot3(r2, up2)).abs() < 1e-9);
    }

    #[test]
    fn dilate_and_alpha_weighted_mips_fill_edges_and_reject_mismatches() {
        let mut pixels = vec![0u8; 3 * 3 * 4];
        // Centre pixel opaque red.
        pixels[4 * 4..4 * 4 + 4].copy_from_slice(&[200, 100, 50, 255]);
        let mut mask = vec![false; 9];
        mask[4] = true;
        dilate(&mut pixels, 3, 3, 4, 3, &mask, 1).expect("dilate");
        assert_eq!(pixels[0], 200);
        assert_eq!(pixels[1], 100);
        assert_eq!(pixels[2], 50);
        assert!(dilate(&mut pixels, 3, 3, 4, 5, &mask, 1).is_err());

        let albedo = RgbaImage::from_fn(4, 4, |x, _| {
            if x < 2 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 0, 0, 0])
            }
        });
        let surface = RgbaImage::from_pixel(4, 4, Rgba([128, 128, 128, 255]));
        let (albedo_mips, surface_mips) = alpha_weighted_mips(&albedo, &surface).expect("mips");
        assert_eq!(albedo_mips.len(), 3);
        assert_eq!(surface_mips.len(), 3);
        assert_eq!(albedo_mips[1].dimensions(), (2, 2));
        // Transparent block stays 0 alpha; opaque block stays red.
        assert_eq!(albedo_mips[1].get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(albedo_mips[1].get_pixel(1, 0).0[3], 0);
        let wrong_size = RgbaImage::new(2, 2);
        assert!(alpha_weighted_mips(&albedo, &wrong_size).is_err());
    }

    #[test]
    fn combine_textures_and_species_mesh_from_parts_center_and_validate() {
        let mut textures = BTreeMap::new();
        textures.insert(1, RgbaImage::from_pixel(4, 4, Rgba([10, 20, 30, 255])));
        textures.insert(2, RgbaImage::from_pixel(2, 2, Rgba([40, 50, 60, 255])));
        let tri_uvs = [[[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]; 2];
        let combined = combine_textures(&tri_uvs, &[1, 2], &textures).expect("combine");
        assert_eq!(combined.grid, 2);
        assert_eq!(combined.atlas.dimensions(), (8, 8));
        assert_eq!(combined.tri_cells, vec![0, 1]);
        assert!(combine_textures(&tri_uvs, &[1], &textures).is_err());
        assert!(combine_textures(&tri_uvs, &[99, 98], &textures).is_err());

        let verts = [[1.0, 2.0, 5.0], [3.0, 2.0, 5.0], [2.0, 4.0, 7.0]];
        let uvs = [[0.0, 0.0], [1.0, 0.0], [0.5, 1.0]];
        let tris = [[0, 1, 2], [0, 1, 2]];
        let parts = SpeciesMeshParts {
            vertices: &verts,
            uvs: &uvs,
            triangles: &tris,
            effective_fdids: &[1, 999],
            textures: &textures,
        };
        let mesh = species_mesh_from_parts(&parts).expect("species mesh");
        assert_eq!(mesh.triangles, 1);
        assert_eq!(mesh.positions.len(), 3);
        let min_z = mesh
            .positions
            .iter()
            .map(|p| p[2])
            .fold(f32::INFINITY, f32::min);
        assert!(min_z.abs() < 1e-6);
        assert!(
            species_mesh_from_parts(&SpeciesMeshParts {
                effective_fdids: &[1],
                ..parts
            })
            .is_err()
        );
        assert!(
            species_mesh_from_parts(&SpeciesMeshParts {
                effective_fdids: &[999, 998],
                ..parts
            })
            .is_err()
        );
        assert!(
            species_mesh_from_parts(&SpeciesMeshParts {
                triangles: &[[0, 1, 99]],
                effective_fdids: &[1],
                ..parts
            })
            .is_err()
        );
    }
}
