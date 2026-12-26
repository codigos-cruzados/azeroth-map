//! Terrain-RGB elevation encoding.
//!
//! A height in yards is stored as a 24-bit integer in the RGB channels of a lossless PNG:
//! `height = -10000.0 + (R * 65536 + G * 256 + B) * 0.1`. Heights are clamped to
//! `[-10000.0, 1667721.5]` and quantised to 0.1 yard. The DEM levels use 2 x 2 averages in height space.

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};

use crate::constants::{TERRAIN_RGB_MAX_HEIGHT, TERRAIN_RGB_OFFSET, TERRAIN_RGB_STEP};
use crate::error::EncodeError;

/// Largest 24-bit Terrain-RGB value.
const MAX_VALUE: u32 = 0x00FF_FFFF;

/// Encodes one height as its 24-bit Terrain-RGB value.
///
/// # Arguments
///
/// * `height` - Height in yards. Clamped to the representable range first.
///
/// # Returns
///
/// The value in `0..=0xFFFFFF`, quantised to 0.1 yard.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn encode_value(height: f32) -> u32 {
    let clamped = f64::from(height).clamp(TERRAIN_RGB_OFFSET, TERRAIN_RGB_MAX_HEIGHT);
    let steps = ((clamped - TERRAIN_RGB_OFFSET) / TERRAIN_RGB_STEP).round();
    // `steps` is within 0..=16777215 by construction of the clamp, so the conversion is exact.
    (steps as u32).min(MAX_VALUE)
}

/// Decodes a 24-bit Terrain-RGB value back to a height in yards.
///
/// # Arguments
///
/// * `value` - The packed value, `R * 65536 + G * 256 + B`.
///
/// # Returns
///
/// The height in yards.
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn decode_value(value: u32) -> f32 {
    (TERRAIN_RGB_OFFSET + f64::from(value) * TERRAIN_RGB_STEP) as f32
}

/// Encodes a height grid as interleaved RGB bytes.
///
/// # Arguments
///
/// * `heights` - Row-major heights in yards; its length must be `width * height`.
///
/// # Returns
///
/// `3 * heights.len()` bytes, `R, G, B` per pixel.
#[must_use]
pub fn encode_rgb(heights: &[f32]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(heights.len() * 3);
    for height in heights {
        let value = encode_value(*height);
        rgb.push(((value >> 16) & 0xFF) as u8);
        rgb.push(((value >> 8) & 0xFF) as u8);
        rgb.push((value & 0xFF) as u8);
    }
    rgb
}

/// Encodes a height grid as a lossless 8-bit RGB PNG.
///
/// # Arguments
///
/// * `heights` - Row-major heights in yards.
/// * `width` - Grid width in pixels.
/// * `height` - Grid height in pixels.
///
/// # Returns
///
/// The PNG file bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the grid size does not match the slice length, and
/// [`EncodeError::Image`] when the PNG encoder fails.
pub fn encode_png(heights: &[f32], width: u32, height: u32) -> Result<Vec<u8>, EncodeError> {
    let expected = width as usize * height as usize;
    if heights.len() != expected {
        return Err(EncodeError::InvalidInput(format!(
            "height grid has {} values, expected {expected} for {width}x{height}",
            heights.len()
        )));
    }
    let rgb = encode_rgb(heights);
    let mut out = Vec::new();
    PngEncoder::new(&mut out).write_image(&rgb, width, height, ExtendedColorType::Rgb8)?;
    Ok(out)
}

/// Averages each 2 x 2 block of a height grid, in height space.
///
/// # Arguments
///
/// * `heights` - Row-major heights; `width` and `height` must both be even.
/// * `width` - Grid width in pixels.
/// * `height` - Grid height in pixels.
///
/// # Returns
///
/// A grid of `width / 2` by `height / 2` averages.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the sizes are odd or do not match the slice length.
pub fn downsample_2x2(
    heights: &[f32],
    width: usize,
    height: usize,
) -> Result<Vec<f32>, EncodeError> {
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) || heights.len() != width * height {
        return Err(EncodeError::InvalidInput(format!(
            "cannot halve a {width}x{height} grid of {} values",
            heights.len()
        )));
    }
    let out_w = width / 2;
    let out_h = height / 2;
    let mut out = Vec::with_capacity(out_w * out_h);
    for y in 0..out_h {
        for x in 0..out_w {
            let top = (y * 2) * width + x * 2;
            let bottom = top + width;
            let sum = heights[top] + heights[top + 1] + heights[bottom] + heights[bottom + 1];
            out.push(sum / 4.0);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terrain_rgb_encode_decode_clamps_and_roundtrips() {
        let zero = encode_value(0.0);
        assert!((decode_value(zero) - 0.0).abs() < 0.05);
        assert_eq!(encode_value(-99_999.0), 0);
        assert_eq!(encode_value(99_999_999.0), MAX_VALUE);

        let rgb = encode_rgb(&[0.0, 100.0]);
        assert_eq!(rgb.len(), 6);
        let png = encode_png(&[0.0, 10.0, 20.0, 30.0], 2, 2).expect("png");
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
        assert!(encode_png(&[0.0], 2, 2).is_err());

        let down = downsample_2x2(&[1.0, 3.0, 5.0, 7.0], 2, 2).expect("down");
        assert_eq!(down, vec![4.0]);
        assert!(downsample_2x2(&[1.0; 9], 3, 3).is_err());
    }
}
