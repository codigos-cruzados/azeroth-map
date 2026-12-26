//! Liquid classification, transparency masks, downhill flow, and the RGB world liquid map (`world/liquids.png`).
//!
//! Verified liquid types from `LiquidType.db2` (ocean, lake, river, swamp, magma, slime, and tar) become transparent
//! in minimap tiles so the WebGPU water shader can animate them according to their category and flow vector in
//! `world/liquids.png`. Unknown liquid type ids and `NO_LIQUID` remain opaque.

use std::collections::BTreeMap;

use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::imageops::{FilterType, resize};
use image::{ColorType, ExtendedColorType, GrayImage, ImageEncoder, Rgb, RgbImage};
use wowread::mh2o::{
    CELLS_PER_SIDE, CHUNKS_PER_SIDE, ChunkLiquid, NO_LIQUID, TILES_PER_CHUNK_SIDE,
};

use crate::error::EncodeError;
use crate::terrain_hd::gaussian_blur_l8;
use crate::world::{Placement, world_cell};

/// Liquid type id for open ocean water used when filling artificial border gaps.
pub const OCEAN_LIQUID_TYPE: u16 = 1250;

/// Category code for ocean water in `world/liquids.png` R channel.
pub const LIQUID_CODE_OCEAN: u8 = 0;
/// Category code for lakes/springs in `world/liquids.png` R channel.
pub const LIQUID_CODE_LAKE: u8 = 42;
/// Category code for rivers in `world/liquids.png` R channel.
pub const LIQUID_CODE_RIVER: u8 = 85;
/// Category code for swamps in `world/liquids.png` R channel.
pub const LIQUID_CODE_SWAMP: u8 = 128;
/// Category code for magma in `world/liquids.png` R channel.
pub const LIQUID_CODE_MAGMA: u8 = 170;
/// Category code for slime in `world/liquids.png` R channel.
pub const LIQUID_CODE_SLIME: u8 = 212;
/// Category code for tar in `world/liquids.png` R channel.
pub const LIQUID_CODE_TAR: u8 = 255;

/// Side length in pixels of one ADT patch in `world/liquids.png` (one pixel per `MCNK` chunk).
pub const LIQUID_MAP_CELL_PX: usize = 16;

/// Neutral encoded flow byte representing `0.0` (still water / non-river).
pub const FLOW_NEUTRAL_BYTE: u8 = 128;
/// Minimum height difference or combined flow magnitude (yards/chunk) to classify freshwater as flowing river.
pub const FLOW_SLOPE_THRESHOLD: f64 = 0.03;
/// Minimum local vertex-plane gradient magnitude (yards/tile) to classify freshwater as flowing river.
pub const FLOW_LOCAL_GRAD_EPS: f64 = 1e-4;
/// Number of Jacobi passes propagating downhill river flow across flat river segments.
pub const FLOW_SMOOTH_PASSES: usize = 8;

/// Gaussian blur radius applied to shoreline water masks at 512 px tile scale.
pub const FEATHER_RADIUS: f32 = 2.0;
/// Minimum water mask value (`~47%`) at depth 0 so shallow shorelines show seabed beneath animated water.
pub const SHALLOW_WATER_MIN_MASK: u8 = 120;
/// Depth byte (`0..=255`) at which the water mask reaches full opacity (`255`).
pub const DEEP_WATER_DEPTH: u8 = 140;

const GAUSSIAN_PASSES: u16 = 3;
const EXPECTED_CELLS: usize = CELLS_PER_SIDE * CELLS_PER_SIDE;
const EXPECTED_CHUNKS: usize = CHUNKS_PER_SIDE * CHUNKS_PER_SIDE;
const BORDER_WIDTH: usize = TILES_PER_CHUNK_SIDE;
const INTERIOR_END: usize = CELLS_PER_SIDE - BORDER_WIDTH;

const OCEAN_LIQUID_TYPES: &[u16] = &[1250, 1251];
const LAKE_LIQUID_TYPES: &[u16] = &[5, 1240, 1279, 1306, 1319, 1320, 1324, 1325, 1337, 1343];
const RIVER_LIQUID_TYPES: &[u16] = &[1288];
const SWAMP_LIQUID_TYPES: &[u16] = &[1297, 1313, 1338, 1339, 1340];
const MAGMA_LIQUID_TYPES: &[u16] = &[7, 1267];
const SLIME_LIQUID_TYPES: &[u16] = &[1268, 1269, 1345, 1347, 1348, 1349];
const TAR_LIQUID_TYPES: &[u16] = &[1284];

/// Returns the liquid category byte code for one `MH2O` cell, or `None` if empty or unknown.
///
/// # Arguments
///
/// * `cell` - Liquid type id, or [`NO_LIQUID`] for an empty cell.
///
/// # Returns
///
/// The category code (`0`, `42`, `85`, `128`, `170`, `212`, or `255`), or `None` for empty/unknown cells.
#[must_use]
pub fn liquid_category_code(cell: u16) -> Option<u8> {
    if OCEAN_LIQUID_TYPES.contains(&cell) {
        Some(LIQUID_CODE_OCEAN)
    } else if LAKE_LIQUID_TYPES.contains(&cell) {
        Some(LIQUID_CODE_LAKE)
    } else if RIVER_LIQUID_TYPES.contains(&cell) {
        Some(LIQUID_CODE_RIVER)
    } else if SWAMP_LIQUID_TYPES.contains(&cell) {
        Some(LIQUID_CODE_SWAMP)
    } else if MAGMA_LIQUID_TYPES.contains(&cell) {
        Some(LIQUID_CODE_MAGMA)
    } else if SLIME_LIQUID_TYPES.contains(&cell) {
        Some(LIQUID_CODE_SLIME)
    } else if TAR_LIQUID_TYPES.contains(&cell) {
        Some(LIQUID_CODE_TAR)
    } else {
        None
    }
}

/// Tells whether a liquid cell becomes transparent in the minimap tile.
///
/// # Arguments
///
/// * `cell` - A liquid type id, or [`NO_LIQUID`] for an empty cell.
///
/// # Returns
///
/// `true` for any verified liquid type in `LiquidType.db2`.
#[must_use]
pub fn is_transparent_liquid(cell: u16) -> bool {
    liquid_category_code(cell).is_some()
}

/// Counts the cells in a `128 x 128` liquid grid that become transparent.
///
/// # Arguments
///
/// * `cells` - The `128 x 128` liquid cells of one ADT.
///
/// # Returns
///
/// Number of cells whose type is a verified transparent liquid.
#[must_use]
pub fn water_cell_count(cells: &[u16]) -> usize {
    cells
        .iter()
        .filter(|&&cell| is_transparent_liquid(cell))
        .count()
}

/// Counts the cells in a `128 x 128` liquid grid that hold any liquid.
///
/// # Arguments
///
/// * `cells` - The `128 x 128` liquid cells of one ADT.
///
/// # Returns
///
/// Number of cells that are not [`NO_LIQUID`].
#[must_use]
pub fn liquid_cell_count(cells: &[u16]) -> usize {
    cells.iter().filter(|&&cell| cell != NO_LIQUID).count()
}

/// Fills artificial straight-line [`NO_LIQUID`] border strips on pure-ocean ADTs.
///
/// When the interior (`8 <= row < 120` and `8 <= col < 120`) is 100% transparent water, each of the four 1-chunk
/// (8-cell) border strips with at least 75% [`NO_LIQUID`] cells has its [`NO_LIQUID`] cells replaced by
/// [`OCEAN_LIQUID_TYPE`].
///
/// # Arguments
///
/// * `cells` - The `128 x 128` liquid cells of one ADT.
///
/// # Returns
///
/// A `128 x 128` liquid cell vector with qualifying ocean border strips filled, or an unmodified copy if the interior
/// contains any non-transparent cell.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] if `cells` does not hold `128 * 128` values.
pub fn clean_ocean_border_strips(cells: &[u16]) -> Result<Vec<u16>, EncodeError> {
    if cells.len() != EXPECTED_CELLS {
        return Err(EncodeError::InvalidInput(format!(
            "a liquid map has {EXPECTED_CELLS} cells, got {}",
            cells.len()
        )));
    }

    for row in BORDER_WIDTH..INTERIOR_END {
        let row_offset = row * CELLS_PER_SIDE;
        for col in BORDER_WIDTH..INTERIOR_END {
            if !is_transparent_liquid(cells[row_offset + col]) {
                return Ok(cells.to_vec());
            }
        }
    }

    let mut cleaned = cells.to_vec();
    let strips = [
        (0..BORDER_WIDTH, 0..CELLS_PER_SIDE),
        (INTERIOR_END..CELLS_PER_SIDE, 0..CELLS_PER_SIDE),
        (0..CELLS_PER_SIDE, 0..BORDER_WIDTH),
        (0..CELLS_PER_SIDE, INTERIOR_END..CELLS_PER_SIDE),
    ];
    for (rows, cols) in strips {
        let strip_len = rows.len() * cols.len();
        let mut no_liquid_count = 0usize;
        for row in rows.clone() {
            let row_offset = row * CELLS_PER_SIDE;
            for col in cols.clone() {
                if cells[row_offset + col] == NO_LIQUID {
                    no_liquid_count += 1;
                }
            }
        }
        if no_liquid_count * 4 >= strip_len * 3 {
            for row in rows {
                let row_offset = row * CELLS_PER_SIDE;
                for col in cols.clone() {
                    if cleaned[row_offset + col] == NO_LIQUID {
                        cleaned[row_offset + col] = OCEAN_LIQUID_TYPE;
                    }
                }
            }
        }
    }
    Ok(cleaned)
}

/// Builds the soft mask of transparent water at `size x size` pixel resolution.
///
/// Ocean border strip artifacts are cleaned via [`clean_ocean_border_strips`] first. When `depths` is `None`, the
/// `128 x 128` binary mask (`255` on transparent liquid, `0` elsewhere) is upscaled with nearest neighbour and blurred.
/// When `depths` is provided, water and swamp cells interpolate linearly from [`SHALLOW_WATER_MIN_MASK`] (`depth == 0`)
/// to `255` (`depth >= DEEP_WATER_DEPTH`), while magma/slime/tar and filled ocean border strips stay `255`; the grid is
/// upscaled bilinearly before blurring.
///
/// # Arguments
///
/// * `cells` - The `128 x 128` liquid cells of one ADT.
/// * `size` - Side of the output mask in pixels (must be positive).
/// * `depths` - Optional `128 x 128` liquid depth values (`0..=255`).
///
/// # Returns
///
/// Row-major `u8` mask of `size * size` pixels.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] if `size` is zero or `cells`/`depths` do not hold `128 * 128` values.
pub fn water_mask(cells: &[u16], size: u32, depths: Option<&[u8]>) -> Result<Vec<u8>, EncodeError> {
    if size == 0 {
        return Err(EncodeError::InvalidInput(
            "water_mask size must be positive".to_owned(),
        ));
    }
    let cleaned = clean_ocean_border_strips(cells)?;
    let (mask_values, filter) = match depths {
        None => (
            cleaned
                .iter()
                .map(|&cell| if is_transparent_liquid(cell) { 255 } else { 0 })
                .collect::<Vec<u8>>(),
            FilterType::Nearest,
        ),
        Some(depth_slice) => {
            if depth_slice.len() != EXPECTED_CELLS {
                return Err(EncodeError::InvalidInput(format!(
                    "a depth map has {EXPECTED_CELLS} cells, got {}",
                    depth_slice.len()
                )));
            }
            let depth_span = f64::from(255_u8 - SHALLOW_WATER_MIN_MASK);
            let deep_f64 = f64::from(DEEP_WATER_DEPTH);
            let mut values = Vec::with_capacity(EXPECTED_CELLS);
            for (idx, &cell) in cleaned.iter().enumerate() {
                if !is_transparent_liquid(cell) {
                    values.push(0);
                    continue;
                }
                if cells[idx] == NO_LIQUID || is_opaque_mask_liquid(cell) {
                    values.push(255);
                    continue;
                }
                let clamped = f64::from(depth_slice[idx].min(DEEP_WATER_DEPTH));
                let val = (f64::from(SHALLOW_WATER_MIN_MASK) + depth_span * (clamped / deep_f64))
                    .round_ties_even();
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "interpolated value is bounded within SHALLOW_WATER_MIN_MASK..=255"
                )]
                values.push(val.clamp(0.0, 255.0) as u8);
            }
            (values, FilterType::Triangle)
        }
    };

    let side_u32 = u32::try_from(CELLS_PER_SIDE).unwrap_or(128);
    let cell_image = GrayImage::from_raw(side_u32, side_u32, mask_values)
        .ok_or_else(|| EncodeError::InvalidInput("liquid mask grid size mismatch".to_owned()))?;
    let upscaled = resize(&cell_image, size, size, filter);
    #[allow(
        clippy::cast_precision_loss,
        reason = "tile pixel size is small (e.g. 512 or 1024)"
    )]
    let radius = FEATHER_RADIUS * (size as f32) / 512.0;
    let size_usize = usize::try_from(size)
        .map_err(|_| EncodeError::InvalidInput("water_mask size overflows usize".to_owned()))?;
    Ok(gaussian_blur_l8(
        upscaled.as_raw(),
        size_usize,
        size_usize,
        radius,
        GAUSSIAN_PASSES,
    ))
}

/// Applies the inverted water mask to the alpha channel of a square RGBA tile buffer in place.
///
/// # Arguments
///
/// * `rgba` - Interleaved `size * size * 4` RGBA bytes modified in place.
/// * `size` - Side of the square tile in pixels.
/// * `cells` - The `128 x 128` liquid cells of the ADT.
/// * `depths` - Optional `128 x 128` liquid depth values (`0..=255`).
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] if `rgba` length does not match `size * size * 4` or `cells`/`depths` are
/// invalid.
pub fn apply_water_transparency(
    rgba: &mut [u8],
    size: u32,
    cells: &[u16],
    depths: Option<&[u8]>,
) -> Result<(), EncodeError> {
    let size_usize = usize::try_from(size)
        .map_err(|_| EncodeError::InvalidInput("tile size overflows usize".to_owned()))?;
    let expected_bytes = size_usize
        .checked_mul(size_usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| EncodeError::InvalidInput("tile byte count overflows usize".to_owned()))?;
    if rgba.len() != expected_bytes {
        return Err(EncodeError::InvalidInput(format!(
            "RGBA buffer has {} bytes, expected {expected_bytes}",
            rgba.len()
        )));
    }
    let mask = water_mask(cells, size, depths)?;
    for (pixel, &m) in rgba.chunks_exact_mut(4).zip(&mask) {
        pixel[3] = 255 - m;
    }
    Ok(())
}

/// Downsamples an ADT's `128 x 128` liquid cells into a `patch_px x patch_px` grayscale category patch.
///
/// Ocean border strip artifacts are cleaned first. In each block, if any non-ocean category (`LAKE`, `RIVER`, `SWAMP`,
/// `MAGMA`, `SLIME`, `TAR`) appears, the most frequent non-ocean category wins (ties broken by highest code); otherwise
/// the pixel is [`LIQUID_CODE_OCEAN`].
///
/// # Arguments
///
/// * `cells` - The `128 x 128` liquid cells of one ADT.
/// * `patch_px` - Side length of the square patch; must be a positive divisor of `128`.
///
/// # Returns
///
/// Row-major `u8` category codes (`patch_px * patch_px` bytes).
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] if `patch_px` is zero or does not divide `128`, or `cells` is not `128 * 128`.
pub fn liquid_category_patch(cells: &[u16], patch_px: usize) -> Result<Vec<u8>, EncodeError> {
    if patch_px == 0 || !CELLS_PER_SIDE.is_multiple_of(patch_px) {
        return Err(EncodeError::InvalidInput(format!(
            "patch_px must be a positive divisor of {CELLS_PER_SIDE}, got {patch_px}"
        )));
    }
    let cleaned = clean_ocean_border_strips(cells)?;
    let step = CELLS_PER_SIDE / patch_px;
    let mut pixels = Vec::with_capacity(patch_px * patch_px);
    for by in 0..patch_px {
        let row_start = by * step;
        for bx in 0..patch_px {
            let col_start = bx * step;
            let mut counts = [0_usize; 256];
            for row in row_start..(row_start + step) {
                let row_offset = row * CELLS_PER_SIDE;
                for col in col_start..(col_start + step) {
                    if let Some(code) = liquid_category_code(cleaned[row_offset + col]) {
                        counts[usize::from(code)] += 1;
                    }
                }
            }
            let mut best_code = LIQUID_CODE_OCEAN;
            let mut best_count = 0usize;
            for &code in &[
                LIQUID_CODE_LAKE,
                LIQUID_CODE_RIVER,
                LIQUID_CODE_SWAMP,
                LIQUID_CODE_MAGMA,
                LIQUID_CODE_SLIME,
                LIQUID_CODE_TAR,
            ] {
                let count = counts[usize::from(code)];
                if count > 0 && (count > best_count || (count == best_count && code > best_code)) {
                    best_count = count;
                    best_code = code;
                }
            }
            pixels.push(best_code);
        }
    }
    Ok(pixels)
}

struct LiquidGrid {
    grid_w: usize,
    grid_h: usize,
    codes: Vec<u8>,
    is_water: Vec<bool>,
    heights: Vec<f64>,
    grad_x: Vec<f64>,
    grad_y: Vec<f64>,
    world_coords: BTreeMap<(i32, i32), (i32, i32)>,
}

/// Populates the per-chunk liquid grid across the map's footprint and resolves world coordinates per ADT.
fn populate_liquid_grid(
    adt_chunks: &BTreeMap<(i32, i32), Vec<Option<ChunkLiquid>>>,
    placement: &Placement,
) -> Result<LiquidGrid, EncodeError> {
    let fp = placement.footprint;
    let grid_w = usize::try_from(fp.max_x - fp.min_x + 1)
        .map_err(|_| EncodeError::Layout("invalid footprint width".to_owned()))?
        * CHUNKS_PER_SIDE;
    let grid_h = usize::try_from(fp.max_y - fp.min_y + 1)
        .map_err(|_| EncodeError::Layout("invalid footprint height".to_owned()))?
        * CHUNKS_PER_SIDE;
    let total_chunks = grid_w * grid_h;

    let mut grid = LiquidGrid {
        grid_w,
        grid_h,
        codes: vec![LIQUID_CODE_OCEAN; total_chunks],
        is_water: vec![false; total_chunks],
        heights: vec![0.0_f64; total_chunks],
        grad_x: vec![0.0_f64; total_chunks],
        grad_y: vec![0.0_f64; total_chunks],
        world_coords: BTreeMap::new(),
    };
    let mut has_liquid = vec![false; total_chunks];

    for (&(adt_x, adt_y), chunks) in adt_chunks {
        let world_xy = world_cell(placement, adt_x, adt_y)?;
        grid.world_coords.insert((adt_x, adt_y), world_xy);
        if chunks.len() != EXPECTED_CHUNKS {
            return Err(EncodeError::InvalidInput(format!(
                "ADT ({adt_x}, {adt_y}) must have {EXPECTED_CHUNKS} chunks, got {}",
                chunks.len()
            )));
        }
        let base_x = usize::try_from(adt_x - fp.min_x)
            .map_err(|_| EncodeError::Layout("ADT x before footprint min_x".to_owned()))?
            * CHUNKS_PER_SIDE;
        let base_y = usize::try_from(adt_y - fp.min_y)
            .map_err(|_| EncodeError::Layout("ADT y before footprint min_y".to_owned()))?
            * CHUNKS_PER_SIDE;

        for (idx, chunk_opt) in chunks.iter().enumerate() {
            let Some(chunk) = chunk_opt else {
                continue;
            };
            let Some(code) = liquid_category_code(chunk.liquid_type) else {
                continue;
            };
            let gx = base_x + (idx % CHUNKS_PER_SIDE);
            let gy = base_y + (idx / CHUNKS_PER_SIDE);
            let cell = gy * grid_w + gx;
            grid.codes[cell] = code;
            has_liquid[cell] = true;
            grid.is_water[cell] = matches!(
                code,
                LIQUID_CODE_OCEAN | LIQUID_CODE_LAKE | LIQUID_CODE_RIVER
            );
            grid.heights[cell] = chunk.mean_height;
            grid.grad_x[cell] = chunk.grad_x;
            grid.grad_y[cell] = chunk.grad_y;
        }
    }

    // Dilate special liquids (magma/slime/tar) into adjacent dry chunks (covered by opaque
    // terrain) so 2.5D parallax rays through elevated terrain holes/edges do not hit default
    // OCEAN (cyan) texels.
    for _pass in 0..3 {
        let prev_codes = grid.codes.clone();
        let prev_has = has_liquid.clone();
        for gy in 0..grid_h {
            for gx in 0..grid_w {
                let cell = gy * grid_w + gx;
                if prev_has[cell] {
                    continue;
                }
                let mut best_code: Option<u8> = None;
                for oy in -1_isize..=1 {
                    for ox in -1_isize..=1 {
                        if ox == 0 && oy == 0 {
                            continue;
                        }
                        let Some(nx) = gx.checked_add_signed(ox).filter(|&x| x < grid_w) else {
                            continue;
                        };
                        let Some(ny) = gy.checked_add_signed(oy).filter(|&y| y < grid_h) else {
                            continue;
                        };
                        let nbr = ny * grid_w + nx;
                        if !prev_has[nbr] || prev_codes[nbr] < LIQUID_CODE_MAGMA {
                            continue;
                        }
                        best_code = Some(prev_codes[nbr]);
                    }
                }
                if let Some(code) = best_code {
                    grid.codes[cell] = code;
                    has_liquid[cell] = true;
                }
            }
        }
    }

    Ok(grid)
}

/// Evaluates neighbor height descent and internal chunk gradient for freshwater chunks.
fn compute_initial_river_flow(grid: &mut LiquidGrid) -> (Vec<f64>, Vec<f64>) {
    let total_chunks = grid.grid_w * grid.grid_h;
    let mut flow_x = vec![0.0_f64; total_chunks];
    let mut flow_y = vec![0.0_f64; total_chunks];
    let tiles_per_chunk = f64::from(u8::try_from(TILES_PER_CHUNK_SIDE).unwrap_or(8));

    for gy in 0..grid.grid_h {
        for gx in 0..grid.grid_w {
            let cell = gy * grid.grid_w + gx;
            let code = grid.codes[cell];
            if code != LIQUID_CODE_LAKE && code != LIQUID_CODE_RIVER {
                continue;
            }
            let h_here = grid.heights[cell];
            let mut dx = 0.0;
            let mut dy = 0.0;
            for oy in -2_isize..=2 {
                for ox in -2_isize..=2 {
                    if ox == 0 && oy == 0 {
                        continue;
                    }
                    let Some(nx) = gx.checked_add_signed(ox).filter(|&x| x < grid.grid_w) else {
                        continue;
                    };
                    let Some(ny) = gy.checked_add_signed(oy).filter(|&y| y < grid.grid_h) else {
                        continue;
                    };
                    let nbr = ny * grid.grid_w + nx;
                    if !grid.is_water[nbr] {
                        continue;
                    }
                    let diff = h_here - grid.heights[nbr];
                    if diff > FLOW_SLOPE_THRESHOLD {
                        #[allow(
                            clippy::cast_precision_loss,
                            reason = "offsets are in -2..=2 so exact in f64"
                        )]
                        let offset_x = ox as f64;
                        #[allow(
                            clippy::cast_precision_loss,
                            reason = "offsets are in -2..=2 so exact in f64"
                        )]
                        let offset_y = oy as f64;
                        let dist_sq = offset_x * offset_x + offset_y * offset_y;
                        dx += (offset_x * diff) / dist_sq;
                        dy += (offset_y * diff) / dist_sq;
                    }
                }
            }

            let lgx = grid.grad_x[cell];
            let lgy = grid.grad_y[cell];
            let lg_mag = py_hypot(lgx, lgy);
            dx += lgx * tiles_per_chunk;
            dy += lgy * tiles_per_chunk;
            let flow_len = py_hypot(dx, dy);

            if code == LIQUID_CODE_RIVER
                || flow_len > FLOW_SLOPE_THRESHOLD
                || lg_mag > FLOW_LOCAL_GRAD_EPS
            {
                grid.codes[cell] = LIQUID_CODE_RIVER;
                flow_x[cell] = dx;
                flow_y[cell] = dy;
            } else {
                grid.codes[cell] = LIQUID_CODE_LAKE;
            }
        }
    }

    (flow_x, flow_y)
}

/// Euclidean norm computed as CPython 3.12's `math.hypot`, keeping river flow rounding identical to Python.
fn py_hypot(x: f64, y: f64) -> f64 {
    let (x, y) = (x.abs(), y.abs());
    if x.is_infinite() || y.is_infinite() {
        return f64::INFINITY;
    }
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    let max = x.max(y);
    if max == 0.0 {
        return max;
    }
    vector_norm([x, y], max)
}

/// Scaled norm helper matching CPython's `vector_norm`.
fn vector_norm(values: [f64; 2], max: f64) -> f64 {
    let max_e = frexp_exponent(max);
    if max_e < -1023 {
        let scaled = [values[0] / f64::MIN_POSITIVE, values[1] / f64::MIN_POSITIVE];
        return f64::MIN_POSITIVE * vector_norm(scaled, max / f64::MIN_POSITIVE);
    }
    let scale = 2.0_f64.powi(-max_e);
    let mut csum = 1.0_f64;
    let mut frac1 = 0.0_f64;
    let mut frac2 = 0.0_f64;
    for value in values {
        let x = value * scale;
        let (pr_hi, pr_lo) = double_length_mul(x, x);
        let (sm_hi, sm_lo) = double_length_fast_sum(csum, pr_hi);
        csum = sm_hi;
        frac1 += pr_lo;
        frac2 += sm_lo;
    }
    let mut h = (csum - 1.0 + (frac1 + frac2)).sqrt();
    let (pr_hi, pr_lo) = double_length_mul(-h, h);
    let (sm_hi, sm_lo) = double_length_fast_sum(csum, pr_hi);
    csum = sm_hi;
    frac1 += pr_lo;
    frac2 += sm_lo;
    let correction = csum - 1.0 + (frac1 + frac2);
    h += correction / (2.0 * h);
    h / scale
}

/// Returns the binary exponent of a finite positive `f64`, matching `frexp`.
#[allow(
    clippy::cast_possible_truncation,
    reason = "IEEE-754 exponent field is 11 bits"
)]
fn frexp_exponent(value: f64) -> i32 {
    let biased = ((value.to_bits() >> 52) & 0x7FF) as i32;
    if biased == 0 {
        return frexp_exponent(value * 2.0_f64.powi(64)) - 64;
    }
    biased - 1022
}

/// Exact product `(hi, lo)` such that `hi + lo == x * y`.
fn double_length_mul(x: f64, y: f64) -> (f64, f64) {
    let hi = x * y;
    (hi, x.mul_add(y, -hi))
}

/// Error-free sum `(hi, lo)` assuming `|a| >= |b|`.
fn double_length_fast_sum(a: f64, b: f64) -> (f64, f64) {
    let hi = a + b;
    (hi, b - (hi - a))
}

/// Encodes per-ADT `16 x 16` RGB category-and-flow patches keyed by world `(x, y)` coordinates.
fn encode_rgb_patches(
    grid: &LiquidGrid,
    flow_x: &[f64],
    flow_y: &[f64],
    placement: &Placement,
) -> Result<BTreeMap<(i32, i32), Vec<u8>>, EncodeError> {
    let fp = placement.footprint;
    let mut patches = BTreeMap::new();
    for (&(adt_x, adt_y), &world_xy) in &grid.world_coords {
        let base_x = usize::try_from(adt_x - fp.min_x)
            .map_err(|_| EncodeError::Layout("ADT x before footprint min_x".to_owned()))?
            * CHUNKS_PER_SIDE;
        let base_y = usize::try_from(adt_y - fp.min_y)
            .map_err(|_| EncodeError::Layout("ADT y before footprint min_y".to_owned()))?
            * CHUNKS_PER_SIDE;

        let mut rgb = Vec::with_capacity(CHUNKS_PER_SIDE * CHUNKS_PER_SIDE * 3);
        for cy in 0..CHUNKS_PER_SIDE {
            let gy = base_y + cy;
            for cx in 0..CHUNKS_PER_SIDE {
                let gx = base_x + cx;
                let cell = gy * grid.grid_w + gx;
                let code = grid.codes[cell];
                if code == LIQUID_CODE_RIVER {
                    let fx = flow_x[cell];
                    let fy = flow_y[cell];
                    let mag = py_hypot(fx, fy);
                    if mag > 1e-6 {
                        rgb.push(code);
                        rgb.push(encode_flow_byte(fx / mag));
                        rgb.push(encode_flow_byte(fy / mag));
                    } else {
                        rgb.push(code);
                        rgb.push(FLOW_NEUTRAL_BYTE);
                        rgb.push(FLOW_NEUTRAL_BYTE);
                    }
                } else {
                    rgb.push(code);
                    rgb.push(FLOW_NEUTRAL_BYTE);
                    rgb.push(FLOW_NEUTRAL_BYTE);
                }
            }
        }
        patches.insert(world_xy, rgb);
    }
    Ok(patches)
}

/// Builds `16 x 16` RGB category-and-flow patches for one map from its per-ADT [`ChunkLiquid`] grids.
///
/// Freshwater (`LAKE` / `RIVER`) chunks evaluate height descent toward water/ocean neighbors within radius 1 and 2
/// plus their internal `MH2O` downhill gradient. Any freshwater chunk that is inherently `RIVER` (`1288`) or has a
/// measurable slope is classified as [`LIQUID_CODE_RIVER`] (`85`); flat lakes stay [`LIQUID_CODE_LAKE`] (`42`). Flow
/// vectors are propagated across connected river chunks for [`FLOW_SMOOTH_PASSES`] passes, normalized, and encoded into
/// `(R, G, B)`.
///
/// # Arguments
///
/// * `adt_chunks` - Mapping from map-local `(adt_x, adt_y)` to 256 `Option<ChunkLiquid>` entries (row-major).
/// * `placement` - World placement of the map, providing its footprint and `(world_x, world_y)` offsets.
///
/// # Returns
///
/// Mapping from `(world_x, world_y)` ADT coordinates to `16 * 16 * 3` RGB bytes (row-major).
///
/// # Errors
///
/// Returns [`EncodeError::Layout`] if any `(adt_x, adt_y)` falls outside `placement.footprint`, or
/// [`EncodeError::InvalidInput`] if any ADT does not contain exactly 256 chunk entries.
pub fn build_map_liquid_rgb_patches(
    adt_chunks: &BTreeMap<(i32, i32), Vec<Option<ChunkLiquid>>>,
    placement: &Placement,
) -> Result<BTreeMap<(i32, i32), Vec<u8>>, EncodeError> {
    let mut grid = populate_liquid_grid(adt_chunks, placement)?;
    let (mut flow_x, mut flow_y) = compute_initial_river_flow(&mut grid);
    propagate_river_flow(
        &grid.codes,
        &mut flow_x,
        &mut flow_y,
        grid.grid_w,
        grid.grid_h,
    );
    encode_rgb_patches(&grid, &flow_x, &flow_y, placement)
}

/// Stamps per-ADT RGB liquid category-and-flow patches onto `world/liquids.png` and returns the lossless PNG bytes.
///
/// If `existing_png` is `Some` and decodes as an RGB8 image with dimensions
/// `(world_size_adt * patch_px, world_size_adt * patch_px)`, its contents are preserved and only the supplied patches
/// are overwritten; otherwise (including legacy grayscale `L8` files) a new RGB8 canvas filled with
/// `(LIQUID_CODE_OCEAN, 128, 128)` is created.
///
/// # Arguments
///
/// * `existing_png` - Existing `world/liquids.png` file bytes if present on disk.
/// * `world_size_adt` - Width and height of the world grid in ADTs.
/// * `patches` - Map from `(world_x, world_y)` ADT coordinates to `patch_px * patch_px * 3` RGB bytes.
/// * `patch_px` - Side length in pixels of each ADT patch in the world map.
///
/// # Returns
///
/// The encoded lossless RGB8 PNG bytes of the updated world liquid map.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] if `world_size_adt` or `patch_px` is non-positive or any patch coordinate or
/// byte length is invalid, and [`EncodeError::Image`] if `existing_png` cannot be decoded or PNG encoding fails.
pub fn compose_world_liquid_map_png(
    existing_png: Option<&[u8]>,
    world_size_adt: i32,
    patches: &BTreeMap<(i32, i32), Vec<u8>>,
    patch_px: usize,
) -> Result<Vec<u8>, EncodeError> {
    if world_size_adt <= 0 || patch_px == 0 {
        return Err(EncodeError::InvalidInput(format!(
            "world_size_adt and patch_px must be positive, got {world_size_adt} and {patch_px}"
        )));
    }
    let world_adt_usize = usize::try_from(world_size_adt)
        .map_err(|_| EncodeError::InvalidInput("world_size_adt overflows usize".to_owned()))?;
    let target_side = world_adt_usize
        .checked_mul(patch_px)
        .and_then(|s| u32::try_from(s).ok())
        .ok_or_else(|| {
            EncodeError::InvalidInput("world liquid map size overflows u32".to_owned())
        })?;

    let mut canvas = match existing_png {
        Some(bytes) => {
            let decoded = image::load_from_memory(bytes)?;
            if decoded.width() == target_side
                && decoded.height() == target_side
                && decoded.color() == ColorType::Rgb8
            {
                decoded.into_rgb8()
            } else {
                RgbImage::from_pixel(
                    target_side,
                    target_side,
                    Rgb([LIQUID_CODE_OCEAN, FLOW_NEUTRAL_BYTE, FLOW_NEUTRAL_BYTE]),
                )
            }
        }
        None => RgbImage::from_pixel(
            target_side,
            target_side,
            Rgb([LIQUID_CODE_OCEAN, FLOW_NEUTRAL_BYTE, FLOW_NEUTRAL_BYTE]),
        ),
    };

    let expected_patch_bytes = patch_px * patch_px * 3;
    let patch_px_u32 = u32::try_from(patch_px)
        .map_err(|_| EncodeError::InvalidInput("patch_px overflows u32".to_owned()))?;
    let canvas_width = usize::try_from(target_side).unwrap_or(0);
    let raw = canvas.as_mut();

    for (&(world_x, world_y), patch_rgb) in patches {
        if world_x < 0 || world_x >= world_size_adt || world_y < 0 || world_y >= world_size_adt {
            return Err(EncodeError::InvalidInput(format!(
                "patch coordinates ({world_x}, {world_y}) outside 0..{}",
                world_size_adt - 1
            )));
        }
        if patch_rgb.len() != expected_patch_bytes {
            return Err(EncodeError::InvalidInput(format!(
                "patch at ({world_x}, {world_y}) has {} bytes, expected {expected_patch_bytes}",
                patch_rgb.len()
            )));
        }
        let dest_x =
            usize::try_from(world_x).unwrap_or(0) * usize::try_from(patch_px_u32).unwrap_or(0);
        let dest_y =
            usize::try_from(world_y).unwrap_or(0) * usize::try_from(patch_px_u32).unwrap_or(0);
        for row in 0..patch_px {
            let src_start = row * patch_px * 3;
            let dst_start = ((dest_y + row) * canvas_width + dest_x) * 3;
            raw[dst_start..dst_start + patch_px * 3]
                .copy_from_slice(&patch_rgb[src_start..src_start + patch_px * 3]);
        }
    }

    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Best, PngFilterType::Adaptive)
        .write_image(
            canvas.as_raw(),
            target_side,
            target_side,
            ExtendedColorType::Rgb8,
        )?;
    Ok(out)
}

/// Returns whether a liquid type id keeps a hard `255` mask instead of depth interpolation.
fn is_opaque_mask_liquid(cell: u16) -> bool {
    MAGMA_LIQUID_TYPES.contains(&cell)
        || SLIME_LIQUID_TYPES.contains(&cell)
        || TAR_LIQUID_TYPES.contains(&cell)
}

/// Encodes a unit flow vector component in `[-1.0, 1.0]` as an unsigned byte (`128` = `0.0`).
fn encode_flow_byte(component: f64) -> u8 {
    let encoded = ((component * 0.5 + 0.5) * 255.0)
        .round_ties_even()
        .clamp(0.0, 255.0);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0.0..=255.0"
    )]
    {
        encoded as u8
    }
}

/// Normalizes and propagates/smooths downhill flow vectors across connected river chunks in place.
fn propagate_river_flow(
    codes: &[u8],
    flow_x: &mut [f64],
    flow_y: &mut [f64],
    grid_w: usize,
    grid_h: usize,
) {
    for idx in 0..(grid_w * grid_h) {
        let mag = py_hypot(flow_x[idx], flow_y[idx]);
        if mag > 1e-6 {
            flow_x[idx] /= mag;
            flow_y[idx] /= mag;
        } else {
            flow_x[idx] = 0.0;
            flow_y[idx] = 0.0;
        }
    }

    for _ in 0..FLOW_SMOOTH_PASSES {
        let mut next_x = flow_x.to_vec();
        let mut next_y = flow_y.to_vec();
        for gy in 0..grid_h {
            for gx in 0..grid_w {
                let cell = gy * grid_w + gx;
                if codes[cell] != LIQUID_CODE_RIVER {
                    continue;
                }
                let mut sum_x = 0.0;
                let mut sum_y = 0.0;
                for oy in -1_isize..=1 {
                    for ox in -1_isize..=1 {
                        if ox == 0 && oy == 0 {
                            continue;
                        }
                        let Some(nx) = gx.checked_add_signed(ox).filter(|&x| x < grid_w) else {
                            continue;
                        };
                        let Some(ny) = gy.checked_add_signed(oy).filter(|&y| y < grid_h) else {
                            continue;
                        };
                        let nbr = ny * grid_w + nx;
                        if codes[nbr] != LIQUID_CODE_RIVER {
                            continue;
                        }
                        let nvx = flow_x[nbr];
                        let nvy = flow_y[nbr];
                        if nvx == 0.0 && nvy == 0.0 {
                            continue;
                        }
                        #[allow(
                            clippy::cast_precision_loss,
                            reason = "offsets are in -1..=1 so exact in f64"
                        )]
                        let weight = 1.0 / py_hypot(ox as f64, oy as f64);
                        sum_x += nvx * weight;
                        sum_y += nvy * weight;
                    }
                }
                let nbr_mag = py_hypot(sum_x, sum_y);
                if nbr_mag <= 1e-6 {
                    continue;
                }
                let unit_x = sum_x / nbr_mag;
                let unit_y = sum_y / nbr_mag;
                let cur_x = flow_x[cell];
                let cur_y = flow_y[cell];
                if cur_x == 0.0 && cur_y == 0.0 {
                    next_x[cell] = unit_x;
                    next_y[cell] = unit_y;
                    continue;
                }
                let blended_x = 0.75 * cur_x + 0.25 * unit_x;
                let blended_y = 0.75 * cur_y + 0.25 * unit_y;
                let blended_mag = py_hypot(blended_x, blended_y);
                if blended_mag > 1e-6 {
                    next_x[cell] = blended_x / blended_mag;
                    next_y[cell] = blended_y / blended_mag;
                }
            }
        }
        flow_x.copy_from_slice(&next_x);
        flow_y.copy_from_slice(&next_y);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::{Exclusion, Footprint};

    #[test]
    fn liquid_category_codes_and_transparency_match_spec() {
        assert_eq!(liquid_category_code(1250), Some(LIQUID_CODE_OCEAN));
        assert_eq!(liquid_category_code(1240), Some(LIQUID_CODE_LAKE));
        assert_eq!(liquid_category_code(1288), Some(LIQUID_CODE_RIVER));
        assert_eq!(liquid_category_code(1297), Some(LIQUID_CODE_SWAMP));
        assert_eq!(liquid_category_code(7), Some(LIQUID_CODE_MAGMA));
        assert_eq!(liquid_category_code(1268), Some(LIQUID_CODE_SLIME));
        assert_eq!(liquid_category_code(1284), Some(LIQUID_CODE_TAR));
        assert_eq!(liquid_category_code(NO_LIQUID), None);
        assert_eq!(liquid_category_code(9999), None);

        assert!(is_transparent_liquid(1288));
        assert!(!is_transparent_liquid(NO_LIQUID));
        assert!(!is_transparent_liquid(9999));
    }

    #[test]
    fn clean_ocean_border_strips_fills_empty_strips_when_interior_is_water() {
        let mut cells = vec![OCEAN_LIQUID_TYPE; EXPECTED_CELLS];
        // Clear the entire north 8-row strip to NO_LIQUID -> should be filled.
        for row in 0..BORDER_WIDTH {
            for col in 0..CELLS_PER_SIDE {
                cells[row * CELLS_PER_SIDE + col] = NO_LIQUID;
            }
        }
        let cleaned = clean_ocean_border_strips(&cells).expect("clean");
        assert!(cleaned.iter().all(|&c| c == OCEAN_LIQUID_TYPE));

        // Put one land cell in the interior -> strips are left untouched.
        cells[64 * CELLS_PER_SIDE + 64] = NO_LIQUID;
        let untouched = clean_ocean_border_strips(&cells).expect("untouched");
        assert_eq!(untouched[0], NO_LIQUID);
    }

    #[test]
    fn water_mask_and_apply_water_transparency_interpolate_depth() {
        let cells = vec![1240_u16; EXPECTED_CELLS];
        let depths = vec![0_u8; EXPECTED_CELLS];
        let mask = water_mask(&cells, 256, Some(&depths)).expect("mask");
        assert_eq!(mask.len(), 256 * 256);
        assert_eq!(mask[0], SHALLOW_WATER_MIN_MASK);

        let mut rgba = vec![255_u8; 256 * 256 * 4];
        apply_water_transparency(&mut rgba, 256, &cells, Some(&depths)).expect("alpha");
        assert_eq!(rgba[3], 255 - SHALLOW_WATER_MIN_MASK);
    }

    #[test]
    fn build_map_liquid_rgb_patches_propagates_river_flow_east() {
        let placement = Placement {
            map_id: 99,
            internal_name: "test",
            world_x: 10,
            world_y: 20,
            footprint: Footprint {
                min_x: 0,
                max_x: 0,
                min_y: 0,
                max_y: 0,
            },
            exclusion: Exclusion::None,
            min_terrain_z: None,
            mccv_void_fade: None,
        };
        let mut chunks = vec![None; EXPECTED_CHUNKS];
        // Chunk (0, 0) slopes downhill east (+grad_x = 1.0), chunk (1, 0) is flat river 1288.
        chunks[0] = Some(ChunkLiquid {
            liquid_type: 1288,
            mean_height: 10.0,
            grad_x: 1.0,
            grad_y: 0.0,
        });
        chunks[1] = Some(ChunkLiquid {
            liquid_type: 1288,
            mean_height: 10.0,
            grad_x: 0.0,
            grad_y: 0.0,
        });
        // Chunk (2, 0) is flat lake 1240 -> stays LAKE with neutral flow.
        chunks[2] = Some(ChunkLiquid {
            liquid_type: 1240,
            mean_height: 10.0,
            grad_x: 0.0,
            grad_y: 0.0,
        });

        let mut adt_chunks = BTreeMap::new();
        adt_chunks.insert((0, 0), chunks);

        let patches = build_map_liquid_rgb_patches(&adt_chunks, &placement).expect("patches");
        let patch = patches.get(&(10, 20)).expect("world cell (10,20)");
        assert_eq!(patch.len(), CHUNKS_PER_SIDE * CHUNKS_PER_SIDE * 3);
        // Chunk (0, 0): river, flow +x -> (85, 255, 128)
        assert_eq!(&patch[0..3], &[LIQUID_CODE_RIVER, 255, FLOW_NEUTRAL_BYTE]);
        // Chunk (1, 0): inherited east flow from neighbor -> (85, 255, 128)
        assert_eq!(&patch[3..6], &[LIQUID_CODE_RIVER, 255, FLOW_NEUTRAL_BYTE]);
        // Chunk (2, 0): flat lake -> (42, 128, 128)
        assert_eq!(
            &patch[6..9],
            &[LIQUID_CODE_LAKE, FLOW_NEUTRAL_BYTE, FLOW_NEUTRAL_BYTE]
        );
    }

    #[test]
    fn compose_world_liquid_map_png_preserves_existing_rgb_and_overwrites_patch() {
        let mut first_patches = BTreeMap::new();
        first_patches.insert(
            (1, 1),
            vec![LIQUID_CODE_MAGMA; LIQUID_MAP_CELL_PX * LIQUID_MAP_CELL_PX * 3],
        );
        let png1 = compose_world_liquid_map_png(None, 4, &first_patches, LIQUID_MAP_CELL_PX)
            .expect("png1");

        let mut second_patches = BTreeMap::new();
        second_patches.insert(
            (2, 2),
            vec![LIQUID_CODE_RIVER; LIQUID_MAP_CELL_PX * LIQUID_MAP_CELL_PX * 3],
        );
        let png2 =
            compose_world_liquid_map_png(Some(&png1), 4, &second_patches, LIQUID_MAP_CELL_PX)
                .expect("png2");

        let decoded = image::load_from_memory(&png2)
            .expect("decode png2")
            .into_rgb8();
        assert_eq!(decoded.dimensions(), (64, 64));
        // Default background at (0, 0)
        assert_eq!(
            decoded.get_pixel(0, 0).0,
            [LIQUID_CODE_OCEAN, FLOW_NEUTRAL_BYTE, FLOW_NEUTRAL_BYTE]
        );
        // Preserved first patch at (16, 16)
        assert_eq!(
            decoded.get_pixel(16, 16).0,
            [LIQUID_CODE_MAGMA, LIQUID_CODE_MAGMA, LIQUID_CODE_MAGMA]
        );
        // New second patch at (32, 32)
        assert_eq!(
            decoded.get_pixel(32, 32).0,
            [LIQUID_CODE_RIVER, LIQUID_CODE_RIVER, LIQUID_CODE_RIVER]
        );
    }
}
