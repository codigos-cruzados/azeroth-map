//! WebP encoding and decoding for the fallback imagery and the pyramid.
//!
//! WebP stays as the fallback format and the export format. KTX2 is the primary imagery format. Encoding is lossy at a
//! fixed quality, which matches the Python importer (quality 85). Decoding reads the WebP tiles written by an earlier
//! run when the pyramid is rebuilt.

use image::RgbaImage;

use crate::error::EncodeError;

/// Quality of the lossy WebP tiles, on the 0 to 100 scale.
pub const WEBP_QUALITY: f32 = 85.0;

/// Encodes RGBA pixels as lossy WebP.
///
/// # Arguments
///
/// * `rgba` - `width * height * 4` bytes, RGBA order.
/// * `width` - Width in pixels.
/// * `height` - Height in pixels.
/// * `quality` - Quality on the 0 to 100 scale.
///
/// # Returns
///
/// The WebP file bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the buffer length does not match the dimensions.
pub fn encode_lossy(
    rgba: &[u8],
    width: u32,
    height: u32,
    quality: f32,
) -> Result<Vec<u8>, EncodeError> {
    let expected = width as usize * height as usize * 4;
    if rgba.len() != expected {
        return Err(EncodeError::InvalidInput(format!(
            "RGBA buffer has {} bytes, expected {expected} for {width}x{height}",
            rgba.len()
        )));
    }
    let encoder = webp::Encoder::from_rgba(rgba, width, height);
    Ok(encoder.encode(quality).to_vec())
}

/// Decodes a WebP file into RGBA pixels.
///
/// # Arguments
///
/// * `bytes` - The WebP file contents.
///
/// # Returns
///
/// The decoded image.
///
/// # Errors
///
/// Returns [`EncodeError::Image`] when the bytes are not a readable WebP file.
pub fn decode_rgba(bytes: &[u8]) -> Result<RgbaImage, EncodeError> {
    let decoded = image::load_from_memory_with_format(bytes, image::ImageFormat::WebP)?;
    Ok(decoded.into_rgba8())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webp_roundtrips_and_validates_buffer_length() {
        let rgba = vec![
            100u8, 150, 200, 255, 50, 75, 100, 255, 0, 0, 0, 255, 255, 255, 255, 255,
        ];
        let encoded = encode_lossy(&rgba, 2, 2, WEBP_QUALITY).expect("encode");
        let decoded = decode_rgba(&encoded).expect("decode");
        assert_eq!(decoded.dimensions(), (2, 2));
        assert!(encode_lossy(&rgba, 4, 4, WEBP_QUALITY).is_err());
        assert!(decode_rgba(b"not webp").is_err());
    }
}
