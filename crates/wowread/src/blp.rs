//! BLP2 texture decoding into RGBA8.
//!
//! Header (148 bytes, little-endian): magic `BLP2` at 0, version `u32` at 4, colour encoding `u8` at 8 (0 JPEG,
//! 1 palette, 2 DXT, 3 ARGB8888), alpha depth `u8` at 9, alpha encoding `u8` at 10 (for DXT: 0 DXT1, 1 DXT3, 7 DXT5),
//! has-mips `u8` at 11, width `u32` at 12, height `u32` at 16, mip offsets (16 x `u32`) at 20 and mip sizes at 84.
//! Palette encoding stores 256 BGRA entries at 148; the mip data follows the palette at the mip offset.
//!
//! Supported: ARGB8888, palette with 8-bit or no alpha, and DXT1/DXT3/DXT5. JPEG-compressed textures are rejected.

use crate::error::{Result, format_error, le_u32_at};

const HEADER_LEN: usize = 148;
const MAGIC: &[u8; 4] = b"BLP2";
const PALETTE_LEN: usize = 256 * 4;
const ENCODING_JPEG: u8 = 0;
const ENCODING_PALETTE: u8 = 1;
const ENCODING_DXT: u8 = 2;
const ENCODING_ARGB: u8 = 3;
const DXT_ALPHA_DXT1: u8 = 0;
const DXT_ALPHA_DXT3: u8 = 1;
const DXT_ALPHA_DXT5: u8 = 7;

/// A decoded image: top-down rows of RGBA8 pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaBuffer {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes, RGBA order.
    pub pixels: Vec<u8>,
}

/// Decodes the largest mip level of a BLP2 texture.
///
/// # Arguments
///
/// * `data` - The complete BLP file.
///
/// # Returns
///
/// The decoded image as RGBA8.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] for a missing magic, zero dimensions, or a truncated payload. Returns
/// [`crate::WowReadError::Format`] with a clear message for JPEG-compressed textures and for alpha layouts this decoder does
/// not implement.
pub fn decode_blp(data: &[u8]) -> Result<RgbaBuffer> {
    if data.len() < HEADER_LEN || &data[..4] != MAGIC {
        return Err(format_error("texture does not start with the BLP2 magic"));
    }
    let encoding = data[8];
    let alpha_depth = data[9];
    let alpha_encoding = data[10];
    let width = le_u32_at(data, 12)? as usize;
    let height = le_u32_at(data, 16)? as usize;
    let mip0 = le_u32_at(data, 20)? as usize;
    if width == 0 || height == 0 {
        return Err(format_error(format!(
            "BLP2 dimensions must be positive, got {width}x{height}"
        )));
    }
    let pixels = match encoding {
        ENCODING_ARGB => decode_argb(data, mip0, width, height)?,
        ENCODING_PALETTE => decode_palette(data, mip0, alpha_depth, width, height)?,
        ENCODING_DXT => decode_dxt(data, mip0, alpha_encoding, width, height)?,
        ENCODING_JPEG => {
            return Err(format_error(
                "JPEG-compressed BLP textures are not supported by wowread",
            ));
        }
        other => {
            return Err(format_error(format!(
                "unknown BLP2 colour encoding {other}"
            )));
        }
    };
    Ok(RgbaBuffer {
        width: u32::try_from(width).map_err(|_| format_error("BLP2 width does not fit in u32"))?,
        height: u32::try_from(height)
            .map_err(|_| format_error("BLP2 height does not fit in u32"))?,
        pixels,
    })
}

/// Returns `len` bytes at `start`, or a format error when the texture is truncated.
///
/// # Arguments
///
/// * `data` - The complete BLP file.
/// * `start` - Offset of the first byte.
/// * `len` - Number of bytes needed.
///
/// # Returns
///
/// The requested slice.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the range runs past the end of the file.
fn slice_at(data: &[u8], start: usize, len: usize) -> Result<&[u8]> {
    data.get(start..start.saturating_add(len)).ok_or_else(|| {
        format_error(format!(
            "BLP2 payload truncated: need {} bytes",
            start + len
        ))
    })
}

/// Converts raw BGRA pixels to RGBA.
///
/// # Arguments
///
/// * `data` - The complete BLP file.
/// * `mip0` - Offset of the base mip.
/// * `width` - Width in pixels.
/// * `height` - Height in pixels.
///
/// # Returns
///
/// `width * height * 4` RGBA bytes.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the payload is truncated.
fn decode_argb(data: &[u8], mip0: usize, width: usize, height: usize) -> Result<Vec<u8>> {
    let source = slice_at(data, mip0, width * height * 4)?;
    let mut pixels = Vec::with_capacity(source.len());
    for bgra in source.chunks_exact(4) {
        pixels.extend_from_slice(&[bgra[2], bgra[1], bgra[0], bgra[3]]);
    }
    Ok(pixels)
}

/// Decodes a palettized texture with either no alpha or 8-bit alpha.
///
/// # Arguments
///
/// * `data` - The complete BLP file.
/// * `mip0` - Offset of the base mip (indices come first, then alpha).
/// * `alpha_depth` - Alpha bits per pixel from the header: 0 or 8 are supported.
/// * `width` - Width in pixels.
/// * `height` - Height in pixels.
///
/// # Returns
///
/// `width * height * 4` RGBA bytes.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] for a truncated palette or payload, or an alpha depth other than 0 or 8.
fn decode_palette(
    data: &[u8],
    mip0: usize,
    alpha_depth: u8,
    width: usize,
    height: usize,
) -> Result<Vec<u8>> {
    let palette = slice_at(data, HEADER_LEN, PALETTE_LEN)?;
    let count = width * height;
    let indices = slice_at(data, mip0, count)?;
    let alpha: Option<&[u8]> = match alpha_depth {
        0 => None,
        8 => Some(slice_at(data, mip0 + count, count)?),
        other => {
            return Err(format_error(format!(
                "palettized BLP2 with alpha depth {other} is not supported"
            )));
        }
    };
    let mut pixels = Vec::with_capacity(count * 4);
    for (position, index) in indices.iter().enumerate() {
        let entry = usize::from(*index) * 4;
        let bgra = &palette[entry..entry + 4];
        let a = alpha.map_or(255, |values| values[position]);
        pixels.extend_from_slice(&[bgra[2], bgra[1], bgra[0], a]);
    }
    Ok(pixels)
}

/// Decodes a DXT-compressed base mip (BC1, BC2 or BC3 blocks).
///
/// # Arguments
///
/// * `data` - The complete BLP file.
/// * `mip0` - Offset of the base mip.
/// * `alpha_encoding` - 0 for DXT1, 1 for DXT3, 7 for DXT5.
/// * `width` - Width in pixels.
/// * `height` - Height in pixels.
///
/// # Returns
///
/// `width * height * 4` RGBA bytes.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] for an unknown alpha encoding or a truncated payload.
fn decode_dxt(
    data: &[u8],
    mip0: usize,
    alpha_encoding: u8,
    width: usize,
    height: usize,
) -> Result<Vec<u8>> {
    let (mode, block_len) = match alpha_encoding {
        DXT_ALPHA_DXT1 => (DxtMode::Dxt1, 8),
        DXT_ALPHA_DXT3 => (DxtMode::Dxt3, 16),
        DXT_ALPHA_DXT5 => (DxtMode::Dxt5, 16),
        other => {
            return Err(format_error(format!(
                "unknown BLP2 DXT alpha encoding {other}"
            )));
        }
    };
    let blocks_w = width.div_ceil(4);
    let blocks_h = height.div_ceil(4);
    let source = slice_at(data, mip0, blocks_w * blocks_h * block_len)?;
    let mut pixels = vec![0u8; width * height * 4];
    for by in 0..blocks_h {
        for bx in 0..blocks_w {
            let offset = (by * blocks_w + bx) * block_len;
            let block = &source[offset..offset + block_len];
            let (alpha_bytes, colour_bytes) = match mode {
                DxtMode::Dxt1 => (None, block),
                DxtMode::Dxt3 => (Some(dxt3_alpha(&block[..8])), &block[8..]),
                DxtMode::Dxt5 => (Some(dxt5_alpha(&block[..8])), &block[8..]),
            };
            let colour0 = u16::from_le_bytes([colour_bytes[0], colour_bytes[1]]);
            let colour1 = u16::from_le_bytes([colour_bytes[2], colour_bytes[3]]);
            let palette = bc1_palette(colour0, colour1, matches!(mode, DxtMode::Dxt1));
            let indices = u32::from_le_bytes([
                colour_bytes[4],
                colour_bytes[5],
                colour_bytes[6],
                colour_bytes[7],
            ]);
            for py in 0..4 {
                for px in 0..4 {
                    let x = bx * 4 + px;
                    let y = by * 4 + py;
                    if x >= width || y >= height {
                        continue;
                    }
                    let i = py * 4 + px;
                    let colour = palette[((indices >> (2 * i)) & 3) as usize];
                    let alpha = alpha_bytes.map_or(colour[3], |values| values[i]);
                    let at = (y * width + x) * 4;
                    pixels[at..at + 4].copy_from_slice(&[colour[0], colour[1], colour[2], alpha]);
                }
            }
        }
    }
    Ok(pixels)
}

/// The DXT variants that a BLP2 texture can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DxtMode {
    /// BC1 colours; alpha comes from the colour mode (punch-through).
    Dxt1,
    /// BC2 explicit 4-bit alpha, then BC1 colours.
    Dxt3,
    /// BC3 interpolated alpha, then BC1 colours.
    Dxt5,
}

/// Decodes the 16 explicit alpha values of a DXT3 alpha block.
///
/// # Arguments
///
/// * `block` - The eight alpha bytes.
///
/// # Returns
///
/// One alpha value per pixel, in block row-major order.
fn dxt3_alpha(block: &[u8]) -> [u8; 16] {
    let mut bits = 0u64;
    for (position, byte) in block.iter().enumerate() {
        bits |= u64::from(*byte) << (8 * position);
    }
    let mut alpha = [0u8; 16];
    for (i, value) in alpha.iter_mut().enumerate() {
        let nibble = ((bits >> (4 * i)) & 0xF) as u8;
        *value = nibble * 17;
    }
    alpha
}

/// Decodes the 16 interpolated alpha values of a DXT5 alpha block.
///
/// # Arguments
///
/// * `block` - The eight alpha bytes: two endpoints, then 48 bits of 3-bit indices.
///
/// # Returns
///
/// One alpha value per pixel, in block row-major order.
fn dxt5_alpha(block: &[u8]) -> [u8; 16] {
    let a0 = u16::from(block[0]);
    let a1 = u16::from(block[1]);
    let table: [u8; 8] = if a0 > a1 {
        [
            block[0],
            block[1],
            blend(a0, a1, 6, 1, 7),
            blend(a0, a1, 5, 2, 7),
            blend(a0, a1, 4, 3, 7),
            blend(a0, a1, 3, 4, 7),
            blend(a0, a1, 2, 5, 7),
            blend(a0, a1, 1, 6, 7),
        ]
    } else {
        [
            block[0],
            block[1],
            blend(a0, a1, 4, 1, 5),
            blend(a0, a1, 3, 2, 5),
            blend(a0, a1, 2, 3, 5),
            blend(a0, a1, 1, 4, 5),
            0,
            255,
        ]
    };
    let mut bits = 0u64;
    for (position, byte) in block[2..8].iter().enumerate() {
        bits |= u64::from(*byte) << (8 * position);
    }
    let mut alpha = [0u8; 16];
    for (i, value) in alpha.iter_mut().enumerate() {
        *value = table[((bits >> (3 * i)) & 7) as usize];
    }
    alpha
}

/// Builds the four-entry colour palette of a BC1 block.
///
/// # Arguments
///
/// * `colour0` - First RGB565 endpoint.
/// * `colour1` - Second RGB565 endpoint.
/// * `punch_through` - When true and `colour0 <= colour1`, index 3 is transparent black (BC1 mode).
///
/// # Returns
///
/// The four RGBA colours indexed by the 2-bit pixel index.
fn bc1_palette(colour0: u16, colour1: u16, punch_through: bool) -> [[u8; 4]; 4] {
    let a = expand_565(colour0);
    let b = expand_565(colour1);
    let mix = |wa: u16, wb: u16, div: u16| -> [u8; 4] {
        let channel = |index: usize| blend(u16::from(a[index]), u16::from(b[index]), wa, wb, div);
        [channel(0), channel(1), channel(2), 255]
    };
    let opaque_a = [a[0], a[1], a[2], 255];
    let opaque_b = [b[0], b[1], b[2], 255];
    if colour0 > colour1 || !punch_through {
        [opaque_a, opaque_b, mix(2, 1, 3), mix(1, 2, 3)]
    } else {
        [opaque_a, opaque_b, mix(1, 1, 2), [0, 0, 0, 0]]
    }
}

/// Expands an RGB565 colour to 8-bit channels, in `[r, g, b]` order, each in `0..=255`.
///
/// # Arguments
///
/// * `colour` - The packed colour.
///
/// # Returns
///
/// The three channels, each widened to the 0 to 255 range.
fn expand_565(colour: u16) -> [u8; 3] {
    [
        u8::try_from(((colour >> 11) & 0x1F) * 255 / 31).unwrap_or(u8::MAX),
        u8::try_from(((colour >> 5) & 0x3F) * 255 / 63).unwrap_or(u8::MAX),
        u8::try_from((colour & 0x1F) * 255 / 31).unwrap_or(u8::MAX),
    ]
}

/// Computes the weighted mean `(a * wa + b * wb) / div` as a byte, clamped to 255.
///
/// # Arguments
///
/// * `a` - First value.
/// * `b` - Second value.
/// * `wa` - Weight of `a`.
/// * `wb` - Weight of `b`.
/// * `div` - Divisor, the sum of the weights.
///
/// # Returns
///
/// The blended value.
fn blend(a: u16, b: u16, wa: u16, wb: u16, div: u16) -> u8 {
    u8::try_from((a * wa + b * wb) / div).unwrap_or(u8::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blp_header(encoding: u8, alpha_depth: u8, width: u32, height: u32, mip0: u32) -> Vec<u8> {
        let mut out = vec![0u8; HEADER_LEN];
        out[0..4].copy_from_slice(MAGIC);
        out[4..8].copy_from_slice(&1u32.to_le_bytes());
        out[8] = encoding;
        out[9] = alpha_depth;
        out[12..16].copy_from_slice(&width.to_le_bytes());
        out[16..20].copy_from_slice(&height.to_le_bytes());
        out[20..24].copy_from_slice(&mip0.to_le_bytes());
        out
    }

    #[test]
    fn decode_blp_decodes_argb_and_palette_images() {
        let header_len_u32 = u32::try_from(HEADER_LEN).expect("header fits u32");
        let mut argb = blp_header(ENCODING_ARGB, 8, 2, 1, header_len_u32);
        argb.extend_from_slice(&[10, 20, 30, 200, 40, 50, 60, 255]);
        let img = decode_blp(&argb).expect("decode argb");
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(img.pixels, vec![30, 20, 10, 200, 60, 50, 40, 255]);

        let mip0 = u32::try_from(HEADER_LEN + PALETTE_LEN).expect("u32");
        let mut pal = blp_header(ENCODING_PALETTE, 8, 2, 1, mip0);
        let mut palette = vec![0u8; PALETTE_LEN];
        palette[0..4].copy_from_slice(&[5, 10, 15, 255]);
        palette[4..8].copy_from_slice(&[25, 30, 35, 255]);
        pal.extend_from_slice(&palette);
        pal.extend_from_slice(&[0, 1, 100, 250]);
        let pal_img = decode_blp(&pal).expect("decode palette");
        assert_eq!(pal_img.pixels, vec![15, 10, 5, 100, 35, 30, 25, 250]);
    }

    #[test]
    fn decode_blp_rejects_bad_magic_truncated_and_jpeg() {
        let header_len_u32 = u32::try_from(HEADER_LEN).expect("header fits u32");
        assert!(decode_blp(b"NOPE").is_err());
        let short = blp_header(ENCODING_ARGB, 8, 4, 4, header_len_u32);
        assert!(decode_blp(&short).is_err());
        let jpeg = blp_header(ENCODING_JPEG, 0, 2, 2, header_len_u32);
        assert!(decode_blp(&jpeg).is_err());
        let mut bad_enc = blp_header(99, 0, 1, 1, header_len_u32);
        bad_enc.extend_from_slice(&[0; 16]);
        assert!(decode_blp(&bad_enc).is_err());
    }

    #[test]
    fn decode_blp_decodes_dxt1_dxt3_and_dxt5_blocks() {
        let header_len_u32 = u32::try_from(HEADER_LEN).expect("header fits u32");
        let mut dxt1_hdr = blp_header(ENCODING_DXT, 1, 2, 2, header_len_u32);
        dxt1_hdr[10] = DXT_ALPHA_DXT1;
        // color0 (0x0000) <= color1 (0xF800 red) enables punch-through index 3 = transparent black.
        dxt1_hdr.extend_from_slice(&[0x00, 0x00, 0x00, 0xF8, 0x0D, 0x00, 0x00, 0x00]);
        let dxt1 = decode_blp(&dxt1_hdr).expect("dxt1");
        assert_eq!((dxt1.width, dxt1.height), (2, 2));
        assert_eq!(&dxt1.pixels[0..4], &[255, 0, 0, 255]);
        assert_eq!(&dxt1.pixels[4..8], &[0, 0, 0, 0]);

        let mut dxt3_hdr = blp_header(ENCODING_DXT, 4, 4, 4, header_len_u32);
        dxt3_hdr[10] = DXT_ALPHA_DXT3;
        dxt3_hdr.extend_from_slice(&[0xF0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        dxt3_hdr.extend_from_slice(&[0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let dxt3 = decode_blp(&dxt3_hdr).expect("dxt3");
        assert_eq!(dxt3.pixels[3], 0);
        assert_eq!(dxt3.pixels[7], 255);

        let mut dxt5_hdr = blp_header(ENCODING_DXT, 8, 4, 4, header_len_u32);
        dxt5_hdr[10] = DXT_ALPHA_DXT5;
        // a0 = 200 > a1 = 60 -> 8-entry ramp; indices 0, 1, 2...
        dxt5_hdr.extend_from_slice(&[200, 60, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00]);
        dxt5_hdr.extend_from_slice(&[0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let dxt5 = decode_blp(&dxt5_hdr).expect("dxt5");
        assert_eq!(dxt5.pixels[3], 200);
        assert_eq!(dxt5.pixels[7], 60);

        let mut dxt5_alt = blp_header(ENCODING_DXT, 8, 4, 4, header_len_u32);
        dxt5_alt[10] = DXT_ALPHA_DXT5;
        // a0 = 40 <= a1 = 200 -> 6-entry ramp plus 0 (index 6) and 255 (index 7).
        dxt5_alt.extend_from_slice(&[40, 200, 0x3E, 0x00, 0x00, 0x00, 0x00, 0x00]);
        dxt5_alt.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00]);
        let dxt5_b = decode_blp(&dxt5_alt).expect("dxt5 alt");
        assert_eq!(dxt5_b.pixels[3], 0);
        assert_eq!(dxt5_b.pixels[7], 255);

        let mut bad_dxt = blp_header(ENCODING_DXT, 8, 4, 4, header_len_u32);
        bad_dxt[10] = 99;
        assert!(decode_blp(&bad_dxt).is_err());

        let mip0 = u32::try_from(HEADER_LEN + PALETTE_LEN).expect("u32");
        let mut bad_pal = blp_header(ENCODING_PALETTE, 4, 1, 1, mip0);
        bad_pal.extend_from_slice(&vec![0u8; PALETTE_LEN + 2]);
        assert!(decode_blp(&bad_pal).is_err());
    }
}
