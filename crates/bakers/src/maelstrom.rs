//! Pure baker for `world/maelstrom.png`, packing the client's seamless Maelstrom whirlpool BLP textures into one
//! opaque lossless RGB8 texture (`R` primary swell, `G` secondary swell, `B` masked highlight crests).
//!
//! Because the output is opaque RGB8, browser Canvas2D `png-terrain` decoding never premultiplies any channel.

use image::codecs::png::PngEncoder;
use image::imageops::{FilterType, resize};
use image::{ExtendedColorType, ImageEncoder, RgbImage, RgbaImage};
use wowread::blp::decode_blp;

use crate::error::EncodeError;

/// `FileDataID` of `world/expansion03/doodads/generic/maelstrom/maelstromwater01.blp`.
pub const MAELSTROM_WATER01_FDID: u32 = 396_576;

/// `FileDataID` of `world/expansion03/doodads/generic/maelstrom/maelstrom_mask01.blp`.
pub const MAELSTROM_MASK01_FDID: u32 = 396_577;

/// `FileDataID` of `world/expansion03/doodads/generic/maelstrom/maelstromwater02.blp`.
pub const MAELSTROM_WATER02_FDID: u32 = 396_578;

/// `FileDataID` of `world/expansion03/doodads/generic/maelstrom/maelstromwater03.blp`.
pub const MAELSTROM_WATER03_FDID: u32 = 396_579;

/// `FileDataID` of `world/expansion03/doodads/generic/maelstrom/maelstromwater_highlight01.blp`.
pub const MAELSTROM_HIGHLIGHT01_FDID: u32 = 396_580;

/// Default square side length in pixels of the baked `world/maelstrom.png` texture.
pub const MAELSTROM_TEXTURE_SIZE: u32 = 512;

/// Raw BLP2 bytes of the five client whirlpool textures packed by [`bake_maelstrom_texture_png`].
#[derive(Debug, Clone, Copy)]
pub struct MaelstromBlpInputs<'a> {
    /// Primary swirling water texture (`maelstromwater01.blp`, packed into `R`).
    pub water01: &'a [u8],
    /// Alpha mask texture (`maelstrom_mask01.blp`, multiplies `highlight01` into `B`).
    pub mask01: &'a [u8],
    /// Secondary swirling water texture (`maelstromwater02.blp`, averaged into `G`).
    pub water02: &'a [u8],
    /// Tertiary swirling water texture (`maelstromwater03.blp`, averaged into `G`).
    pub water03: &'a [u8],
    /// Foam/crest highlight texture (`maelstromwater_highlight01.blp`, masked into `B`).
    pub highlight01: &'a [u8],
}

/// Decodes one BLP2 texture into an RGBA8 image resized to `size x size` when dimensions differ.
///
/// # Arguments
///
/// * `raw` - Raw BLP2 file bytes.
/// * `label` - Input name included in error messages.
/// * `size` - Target square side length in pixels.
///
/// # Returns
///
/// The decoded (and resized, if needed) RGBA8 image.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when BLP decoding fails or decoded buffer length mismatches dimensions.
fn decode_and_resize_blp(raw: &[u8], label: &str, size: u32) -> Result<RgbaImage, EncodeError> {
    let decoded = decode_blp(raw)
        .map_err(|error| EncodeError::InvalidInput(format!("maelstrom {label}: {error}")))?;
    let image =
        RgbaImage::from_raw(decoded.width, decoded.height, decoded.pixels).ok_or_else(|| {
            EncodeError::InvalidInput(format!("maelstrom {label}: decoded size mismatch"))
        })?;
    if image.width() == size && image.height() == size {
        return Ok(image);
    }
    Ok(resize(&image, size, size, FilterType::Lanczos3))
}

/// Stretches the Rec.709 luminance of an RGBA8 buffer linearly from `[min..max]` onto `0..=255`.
///
/// Flat inputs (`max <= min`) return `128` for every pixel so contrast stretching never divides by zero.
///
/// # Arguments
///
/// * `rgba` - Interleaved RGBA8 pixel slice (`4 * pixel_count` bytes).
///
/// # Returns
///
/// One normalized luminance byte per pixel.
fn normalize_luma_u8(rgba: &[u8]) -> Vec<u8> {
    let pixel_count = rgba.len() / 4;
    let mut lumas = Vec::with_capacity(pixel_count);
    let mut min_luma = f32::INFINITY;
    let mut max_luma = f32::NEG_INFINITY;
    for px in rgba.chunks_exact(4) {
        let luma =
            0.2126 * f32::from(px[0]) + 0.7152 * f32::from(px[1]) + 0.0722 * f32::from(px[2]);
        min_luma = min_luma.min(luma);
        max_luma = max_luma.max(luma);
        lumas.push(luma);
    }
    if !min_luma.is_finite() || !max_luma.is_finite() || max_luma <= min_luma {
        return vec![128_u8; pixel_count];
    }
    let span = max_luma - min_luma;
    lumas
        .into_iter()
        .map(|luma| {
            (((luma - min_luma) / span) * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8
        })
        .collect()
}

/// Stretches the per-pixel peak RGB value of an RGBA8 buffer linearly from `[0..max]` onto `0..=255`.
///
/// Zero-black background pixels remain `0`. All-black inputs return `0` for every pixel.
///
/// # Arguments
///
/// * `rgba` - Interleaved RGBA8 pixel slice (`4 * pixel_count` bytes).
///
/// # Returns
///
/// One normalized peak-intensity byte per pixel.
fn normalize_peak_u8(rgba: &[u8]) -> Vec<u8> {
    let pixel_count = rgba.len() / 4;
    let mut peaks = Vec::with_capacity(pixel_count);
    let mut max_peak = 0_u8;
    for px in rgba.chunks_exact(4) {
        let peak = px[0].max(px[1]).max(px[2]);
        max_peak = max_peak.max(peak);
        peaks.push(peak);
    }
    if max_peak == 0 {
        return vec![0_u8; pixel_count];
    }
    let scale = 255.0 / f32::from(max_peak);
    peaks
        .into_iter()
        .map(|peak| (f32::from(peak) * scale).round().clamp(0.0, 255.0) as u8)
        .collect()
}

/// Decodes and packs the five Maelstrom whirlpool BLP2 textures into one lossless opaque RGB8 PNG.
///
/// Channel layout:
/// - `R`: contrast-stretched luminance of `water01`.
/// - `G`: average of contrast-stretched luminance of `water02` and `water03`.
/// - `B`: peak-normalized `highlight01` multiplied by `mask01` alpha (`0..=255`).
///
/// # Arguments
///
/// * `inputs` - Raw BLP2 bytes for the five whirlpool textures.
/// * `size` - Square output width and height in pixels (`> 0`).
///
/// # Returns
///
/// Lossless RGB8 PNG bytes ready to write to `world/maelstrom.png`.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `size` is zero or any BLP2 input fails to decode, and
/// [`EncodeError::Image`] when PNG encoding fails.
pub fn bake_maelstrom_texture_png(
    inputs: &MaelstromBlpInputs<'_>,
    size: u32,
) -> Result<Vec<u8>, EncodeError> {
    if size == 0 {
        return Err(EncodeError::InvalidInput(
            "maelstrom texture size must be > 0".to_owned(),
        ));
    }

    let water01 = decode_and_resize_blp(inputs.water01, "water01", size)?;
    let mask01 = decode_and_resize_blp(inputs.mask01, "mask01", size)?;
    let water02 = decode_and_resize_blp(inputs.water02, "water02", size)?;
    let water03 = decode_and_resize_blp(inputs.water03, "water03", size)?;
    let highlight01 = decode_and_resize_blp(inputs.highlight01, "highlight01", size)?;

    let r_channel = normalize_luma_u8(water01.as_raw());
    let w2 = normalize_luma_u8(water02.as_raw());
    let w3 = normalize_luma_u8(water03.as_raw());
    let hl = normalize_peak_u8(highlight01.as_raw());
    let mask_raw = mask01.as_raw();

    let pixel_count = (size as usize)
        .checked_mul(size as usize)
        .ok_or_else(|| EncodeError::InvalidInput("maelstrom texture size overflows".to_owned()))?;
    let mut rgb = Vec::with_capacity(pixel_count * 3);
    for i in 0..pixel_count {
        let g = (u16::from(w2[i]) + u16::from(w3[i])).div_ceil(2) as u8;
        let mask_a = mask_raw[i * 4 + 3];
        let b = ((u16::from(hl[i]) * u16::from(mask_a) + 127) / 255) as u8;
        rgb.push(r_channel[i]);
        rgb.push(g);
        rgb.push(b);
    }

    let image = RgbImage::from_raw(size, size, rgb).ok_or_else(|| {
        EncodeError::InvalidInput("maelstrom RGB buffer size mismatch".to_owned())
    })?;
    let mut out = Vec::new();
    let encoder = PngEncoder::new(&mut out);
    encoder.write_image(image.as_raw(), size, size, ExtendedColorType::Rgb8)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_argb_blp(width: u32, height: u32, rgba_pixels: &[[u8; 4]]) -> Vec<u8> {
        assert_eq!(rgba_pixels.len(), (width * height) as usize);
        let mut out = vec![0u8; 148 + rgba_pixels.len() * 4];
        out[0..4].copy_from_slice(b"BLP2");
        out[4..8].copy_from_slice(&1u32.to_le_bytes());
        out[8] = 3;
        out[9] = 8;
        out[12..16].copy_from_slice(&width.to_le_bytes());
        out[16..20].copy_from_slice(&height.to_le_bytes());
        out[20..24].copy_from_slice(&148u32.to_le_bytes());
        for (idx, rgba) in rgba_pixels.iter().enumerate() {
            let offset = 148 + idx * 4;
            // BLP2 ARGB8888 stores pixels as BGRA bytes.
            out[offset] = rgba[2];
            out[offset + 1] = rgba[1];
            out[offset + 2] = rgba[0];
            out[offset + 3] = rgba[3];
        }
        out
    }

    #[test]
    fn bake_packs_normalized_channels_and_masks_highlight() {
        let water01 = synthetic_argb_blp(2, 1, &[[10, 10, 10, 255], [110, 110, 110, 255]]);
        let water02 = synthetic_argb_blp(2, 1, &[[0, 0, 0, 255], [100, 100, 100, 255]]);
        let water03 = synthetic_argb_blp(2, 1, &[[100, 100, 100, 255], [0, 0, 0, 255]]);
        let highlight01 = synthetic_argb_blp(2, 1, &[[0, 50, 100, 255], [0, 50, 100, 255]]);
        let mask01 = synthetic_argb_blp(2, 1, &[[255, 255, 255, 0], [255, 255, 255, 255]]);

        let png = bake_maelstrom_texture_png(
            &MaelstromBlpInputs {
                water01: &water01,
                mask01: &mask01,
                water02: &water02,
                water03: &water03,
                highlight01: &highlight01,
            },
            2,
        )
        .expect("bake png");

        let decoded = image::load_from_memory(&png).expect("decode png");
        assert_eq!(decoded.color(), image::ColorType::Rgb8);
        let rgb = decoded.to_rgb8();
        assert_eq!(rgb.dimensions(), (2, 2));

        // Top row preserves exact gradient endpoints (water01 stretched 0..255, water02+water03 avg 128, mask gates B).
        let left = rgb.get_pixel(0, 0).0;
        let right = rgb.get_pixel(1, 0).0;
        assert_eq!(left[0], 0);
        assert_eq!(right[0], 255);
        assert_eq!(left[1], 128);
        assert_eq!(right[1], 128);
        assert_eq!(left[2], 0);
        assert_eq!(right[2], 255);
    }

    #[test]
    fn bake_handles_exact_size_flat_inputs_and_all_black_highlight() {
        let flat = synthetic_argb_blp(2, 2, &[[40, 60, 80, 255]; 4]);
        let black = synthetic_argb_blp(2, 2, &[[0, 0, 0, 255]; 4]);
        let mask = synthetic_argb_blp(2, 2, &[[255, 255, 255, 255]; 4]);

        let png = bake_maelstrom_texture_png(
            &MaelstromBlpInputs {
                water01: &flat,
                mask01: &mask,
                water02: &flat,
                water03: &flat,
                highlight01: &black,
            },
            2,
        )
        .expect("bake flat");

        let rgb = image::load_from_memory(&png).expect("decode").to_rgb8();
        for px in rgb.pixels() {
            assert_eq!(px.0, [128, 128, 0]);
        }
    }

    #[test]
    fn bake_rejects_zero_size_and_corrupt_blp_inputs() {
        let valid = synthetic_argb_blp(1, 1, &[[10, 20, 30, 255]]);
        let base = MaelstromBlpInputs {
            water01: &valid,
            mask01: &valid,
            water02: &valid,
            water03: &valid,
            highlight01: &valid,
        };
        assert!(matches!(
            bake_maelstrom_texture_png(&base, 0),
            Err(EncodeError::InvalidInput(_))
        ));

        let bad = b"not-a-blp";
        let cases = [
            MaelstromBlpInputs {
                water01: bad,
                ..base
            },
            MaelstromBlpInputs {
                mask01: bad,
                ..base
            },
            MaelstromBlpInputs {
                water02: bad,
                ..base
            },
            MaelstromBlpInputs {
                water03: bad,
                ..base
            },
            MaelstromBlpInputs {
                highlight01: bad,
                ..base
            },
        ];
        for case in cases {
            assert!(bake_maelstrom_texture_png(&case, 4).is_err());
        }
    }
}
