//! Mapbox Terrain-RGB elevation tiles (`z0..z7`) of the DEM pyramid.
//!
//! Port of the pure half of the Python `dem` module. Each root ADT gives a 1024 x 1024 height grid in yards. It is
//! clamped to sea level, has its holes flattened to sea level and is averaged 2 x 2 in height space to a 512 x 512 tile
//! at zoom 7. Zoom levels 6 to 0 merge four child tiles in height space and re-encode them, so the 24-bit fixed-point
//! values never mix across the R, G and B channels.
//!
//! The encoders follow numpy: values are rounded half to even (`np.rint`), NaN becomes 0 yards and infinities clamp to
//! the representable range (`np.nan_to_num`). `terrain_rgb::encode_value` does not do either, so it is not used here.
//! The PNG container is written by the `image` crate. Pixels match the Python importer; the compressed bytes may differ
//! from Pillow's zlib output.

use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder};

use crate::constants::{TERRAIN_RGB_MAX_HEIGHT, TERRAIN_RGB_OFFSET, TERRAIN_RGB_STEP};
use crate::error::EncodeError;
use crate::terrain_rgb::{decode_value, downsample_2x2};

/// Coarsest DEM zoom level, the whole world in one tile.
pub const DEM_MIN_ZOOM: u32 = 0;

/// Finest DEM zoom level: one 512 x 512 tile per ADT cell on the 128 x 128 world grid.
pub const DEM_MAX_ZOOM: u32 = 7;

/// Side of a DEM tile in pixels.
pub const DEM_TILE_SIZE: usize = 512;

/// Side of the height grid of one root ADT in samples, twice the tile side.
pub const DEM_ADT_SIZE: usize = 2 * DEM_TILE_SIZE;

/// Largest 24-bit Terrain-RGB value.
const MAX_VALUE: u32 = 0x00FF_FFFF;

/// One child tile of a parent DEM tile, with its quadrant inside the parent and its PNG bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DemChild<'a> {
    /// Quadrant column of the child inside the parent, `0` or `1`.
    pub quadrant_x: u8,
    /// Quadrant row of the child inside the parent, `0` or `1`.
    pub quadrant_y: u8,
    /// The child's lossless RGB PNG, 512 x 512 pixels.
    pub png: &'a [u8],
}

/// Converts a pixel count to the `u32` the PNG encoder takes.
///
/// # Arguments
///
/// * `value` - The pixel count. The DEM sizes are small constants, so the value always fits.
///
/// # Returns
///
/// The count as `u32`, saturated at `u32::MAX` on overflow.
fn pixels(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Replaces NaN with 0 yards and infinities with the representable range, as `np.nan_to_num` does.
///
/// # Arguments
///
/// * `height` - A height in yards.
///
/// # Returns
///
/// The finite height in yards, widened to `f64`.
fn nan_to_num(height: f32) -> f64 {
    let value = f64::from(height);
    if value.is_nan() {
        0.0
    } else if value == f64::INFINITY {
        TERRAIN_RGB_MAX_HEIGHT
    } else if value == f64::NEG_INFINITY {
        TERRAIN_RGB_OFFSET
    } else {
        value
    }
}

/// Encodes one height as its 24-bit Terrain-RGB value, as `encode_terrain_rgb` does in the Python importer.
///
/// # Arguments
///
/// * `height` - Height in yards.
///
/// # Returns
///
/// `round_half_even((height + 10000) / 0.1)`, clamped to `0..=0xFFFFFF`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the clamp keeps the value in 24 bits"
)]
fn encode_height(height: f32) -> u32 {
    let encoded = ((nan_to_num(height) - TERRAIN_RGB_OFFSET) / TERRAIN_RGB_STEP).round_ties_even();
    // The clamp keeps the value in `0..=16777215`, so the conversion is exact.
    encoded.clamp(0.0, f64::from(MAX_VALUE)) as u32
}

/// Encodes a height grid as interleaved 8-bit RGB Terrain-RGB pixels.
///
/// Each height becomes `R * 65536 + G * 256 + B` with `v = round((height + 10000) / 0.1)`. Heights are first made finite
/// as numpy does: NaN is 0 yards, and infinities clamp to the representable range.
///
/// # Arguments
///
/// * `heights` - Row-major heights in yards.
///
/// # Returns
///
/// Three bytes per height, `R, G, B`.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "each channel is masked to eight bits before the cast"
)]
pub fn encode_terrain_rgb(heights: &[f32]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(heights.len() * 3);
    for &height in heights {
        let value = encode_height(height);
        rgb.push(((value >> 16) & 0xFF) as u8);
        rgb.push(((value >> 8) & 0xFF) as u8);
        rgb.push((value & 0xFF) as u8);
    }
    rgb
}

/// Keeps the larger of a height and sea level, propagating NaN as `np.maximum` does.
///
/// # Arguments
///
/// * `height` - A height in yards.
///
/// # Returns
///
/// `height` when it is NaN or not below zero, otherwise `0.0`.
fn maximum_with_sea_level(height: f32) -> f32 {
    if height.is_nan() || height >= 0.0 {
        height
    } else {
        0.0
    }
}

/// Encodes an RGB pixel grid as a lossless PNG.
///
/// # Arguments
///
/// * `rgb` - Interleaved RGB bytes, `width * height * 3` long.
/// * `width` - Width in pixels.
/// * `height` - Height in pixels.
/// * `compression` - The zlib effort of the PNG encoder.
///
/// # Returns
///
/// The PNG file bytes.
///
/// # Errors
///
/// Returns [`EncodeError::Image`] when the PNG encoder fails.
fn encode_rgb8_png(
    rgb: &[u8],
    width: u32,
    height: u32,
    compression: CompressionType,
) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, compression, FilterType::Adaptive).write_image(
        rgb,
        width,
        height,
        ExtendedColorType::Rgb8,
    )?;
    Ok(out)
}

/// Bakes the zoom-7 Terrain-RGB tile of one ADT from its height grid and hole mask.
///
/// The heights are lowered by `min_terrain_z` (for islands whose baseline is above sea level), clamped to sea level,
/// and set to 0 where the hole mask is set. The result is averaged 2 x 2 to 512 x 512 and encoded as PNG.
///
/// # Arguments
///
/// * `heights` - The 1024 x 1024 height grid of the ADT in yards, row-major. Consumed and modified in place.
/// * `holes` - The 1024 x 1024 hole mask, row-major, `true` where a hole is cut.
/// * `min_terrain_z` - Sea-level baseline in yards, subtracted from every height before clamping, or `None`.
///
/// # Returns
///
/// The lossless RGB PNG of the tile.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when either grid does not hold 1024 x 1024 values, and
/// [`EncodeError::Image`] when the PNG encoder fails.
pub fn bake_adt_png(
    mut heights: Vec<f32>,
    holes: &[bool],
    min_terrain_z: Option<f32>,
) -> Result<Vec<u8>, EncodeError> {
    let expected = DEM_ADT_SIZE * DEM_ADT_SIZE;
    if heights.len() != expected || holes.len() != expected {
        return Err(EncodeError::InvalidInput(format!(
            "a root height grid has {expected} values, got {} heights and {} holes",
            heights.len(),
            holes.len()
        )));
    }
    if let Some(base) = min_terrain_z {
        for height in &mut heights {
            *height -= base;
        }
    }
    for height in &mut heights {
        *height = maximum_with_sea_level(*height);
    }
    for (height, hole) in heights.iter_mut().zip(holes) {
        if *hole {
            *height = 0.0;
        }
    }
    let tile = downsample_2x2(&heights, DEM_ADT_SIZE, DEM_ADT_SIZE)?;
    encode_rgb8_png(
        &encode_terrain_rgb(&tile),
        pixels(DEM_TILE_SIZE),
        pixels(DEM_TILE_SIZE),
        CompressionType::Default,
    )
}

/// Decodes a child tile's PNG into RGB pixels.
///
/// # Arguments
///
/// * `png` - The PNG file bytes. Any colour type is converted to RGB, dropping any alpha channel.
///
/// # Returns
///
/// The width, the height and the interleaved RGB bytes.
///
/// # Errors
///
/// Returns [`EncodeError::Image`] when the bytes are not a readable image.
fn decode_rgb(png: &[u8]) -> Result<(u32, u32, Vec<u8>), EncodeError> {
    let rgb = image::load_from_memory(png)?.to_rgb8();
    let (width, height) = rgb.dimensions();
    Ok((width, height, rgb.into_raw()))
}

/// Merges up to four child DEM tiles into one parent Terrain-RGB tile.
///
/// The children are decoded to heights and placed in a 1024 x 1024 canvas at sea level. Missing quadrants stay at 0
/// yards. The canvas is averaged 2 x 2 in height space and encoded again.
///
/// # Arguments
///
/// * `children` - The child tiles that exist, each with its quadrant in `0..=1` on both axes.
///
/// # Returns
///
/// The lossless RGB PNG of the parent tile.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] for a quadrant outside `0..=1` or a child that is not 512 x 512 pixels, and
/// [`EncodeError::Image`] when a child cannot be decoded or the PNG encoder fails.
pub fn compose_parent_png(children: &[DemChild<'_>]) -> Result<Vec<u8>, EncodeError> {
    let mut canvas = vec![0.0_f32; DEM_ADT_SIZE * DEM_ADT_SIZE];
    for child in children {
        if child.quadrant_x > 1 || child.quadrant_y > 1 {
            return Err(EncodeError::InvalidInput(format!(
                "invalid DEM child quadrant ({}, {})",
                child.quadrant_x, child.quadrant_y
            )));
        }
        let (width, height, rgb) = decode_rgb(child.png)?;
        if width as usize != DEM_TILE_SIZE || height as usize != DEM_TILE_SIZE {
            return Err(EncodeError::InvalidInput(format!(
                "DEM child tile has {width}x{height} pixels, expected {DEM_TILE_SIZE}x{DEM_TILE_SIZE}"
            )));
        }
        let y0 = usize::from(child.quadrant_y) * DEM_TILE_SIZE;
        let x0 = usize::from(child.quadrant_x) * DEM_TILE_SIZE;
        for y in 0..DEM_TILE_SIZE {
            for x in 0..DEM_TILE_SIZE {
                let at = (y * DEM_TILE_SIZE + x) * 3;
                let value = (u32::from(rgb[at]) << 16)
                    | (u32::from(rgb[at + 1]) << 8)
                    | u32::from(rgb[at + 2]);
                canvas[(y0 + y) * DEM_ADT_SIZE + x0 + x] = decode_value(value);
            }
        }
    }
    let tile = downsample_2x2(&canvas, DEM_ADT_SIZE, DEM_ADT_SIZE)?;
    encode_rgb8_png(
        &encode_terrain_rgb(&tile),
        pixels(DEM_TILE_SIZE),
        pixels(DEM_TILE_SIZE),
        CompressionType::Default,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_terrain_rgb_handles_sea_level_nan_and_infinities() {
        let rgb = encode_terrain_rgb(&[
            0.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            10.0,
            -10000.0,
        ]);
        assert_eq!(
            rgb,
            vec![
                1, 134, 160, // 0.0 -> 100000
                1, 134, 160, // NaN -> 0.0
                255, 255, 255, // +inf -> 0xFFFFFF
                0, 0, 0, // -inf -> 0
                1, 135, 4, // 10.0 -> 100100
                0, 0, 0, // -10000.0 -> 0
            ]
        );
    }

    #[test]
    fn bake_adt_png_and_compose_parent_png_average_in_height_space() {
        let heights = vec![10.0_f32; DEM_ADT_SIZE * DEM_ADT_SIZE];
        let mut holes = vec![false; DEM_ADT_SIZE * DEM_ADT_SIZE];
        // Four pixels of one 2x2 block are holes -> that output pixel averages to 0.0.
        holes[0] = true;
        holes[1] = true;
        holes[DEM_ADT_SIZE] = true;
        holes[DEM_ADT_SIZE + 1] = true;

        let child_png = bake_adt_png(heights, &holes, Some(2.0)).expect("bake child png");
        let (cw, ch, crgb) = decode_rgb(&child_png).expect("decode child");
        assert_eq!((cw, ch), (512, 512));
        // Top-left pixel was a hole -> 0.0 yards -> (1, 134, 160)
        assert_eq!(&crgb[0..3], &[1, 134, 160]);
        // Second pixel had height 10.0 - 2.0 = 8.0 yards -> 100080 -> (1, 134, 240)
        assert_eq!(&crgb[3..6], &[1, 134, 240]);

        let parent_png = compose_parent_png(&[DemChild {
            quadrant_x: 0,
            quadrant_y: 0,
            png: &child_png,
        }])
        .expect("compose parent");
        let (pw, ph, prgb) = decode_rgb(&parent_png).expect("decode parent");
        assert_eq!((pw, ph), (512, 512));
        // Quadrant (0,0) has 8.0 yards everywhere except (0,0) hole (0.0). Pixel (1,0) averages four 8.0 samples -> 8.0.
        let p1 = &prgb[3..6];
        let val = (u32::from(p1[0]) << 16) | (u32::from(p1[1]) << 8) | u32::from(p1[2]);
        assert!((decode_value(val) - 8.0).abs() < 0.15);
        // Quadrant (1,0) is missing ocean -> 0.0 yards -> (1, 134, 160)
        let q10 = (256 * 3)..(256 * 3 + 3);
        assert_eq!(&prgb[q10], &[1, 134, 160]);
    }
}
