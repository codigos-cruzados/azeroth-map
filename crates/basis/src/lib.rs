//! Safe wrapper of the Basis Universal UASTC encoder (`impostor.py` used libktx; this is the replacement seam).
//!
//! [`impostor::uastc::BasisCompressor`] describes what the impostor baker needs: encode every layer and every explicit
//! mip level of a page into one `.basis` file, as UASTC 4x4 blocks, without generating mip levels. The `basis-universal`
//! 0.3 bindings mark `Compressor::init` and `Compressor::process` as `unsafe` because the C++ library does not validate
//! its parameters. The workspace forbids `unsafe` everywhere else, so this crate is the single place that calls them,
//! after checking the request shape (non-empty layers, matching level sizes, RGBA8 payloads).

#![deny(missing_docs)]
// One narrowing cast: the layer byte length is validated against the request before it is passed to the encoder.
#![allow(clippy::cast_possible_truncation)]

use basis_universal::{BasisTextureFormat, ColorSpace, Compressor, CompressorParams};
use impostor::error::{ImpostorError, Result};
use impostor::types::LevelStack;

/// One Basis Universal encoder at a time: the bindings share a global encoder state and job pool, so two pages that
/// encode in parallel trip an assertion inside the C++ library.
static ENCODER: std::sync::Mutex<()> = std::sync::Mutex::new(());
use impostor::uastc::{BasisCompressor, BasisRequest};

/// UASTC 4x4 encoder that the impostor baker shares between pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UastcEncoder {
    /// Threads the Basis Universal job pool uses, including the calling thread.
    thread_count: u32,
}

impl UastcEncoder {
    /// Creates an encoder with the given job-pool size.
    ///
    /// # Arguments
    ///
    /// * `thread_count` - Threads for the Basis Universal job pool, at least one.
    ///
    /// # Returns
    ///
    /// The encoder.
    #[must_use]
    pub fn new(thread_count: u32) -> Self {
        Self {
            thread_count: thread_count.max(1),
        }
    }
}

impl Default for UastcEncoder {
    fn default() -> Self {
        Self::new(1)
    }
}

impl BasisCompressor for UastcEncoder {
    /// Encodes one page as a UASTC `.basis` file.
    ///
    /// # Arguments
    ///
    /// * `request` - The layers, their explicit mip levels, the colour space and the encoder effort.
    ///
    /// # Returns
    ///
    /// The complete `.basis` file bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ImpostorError::Basis`] when the request is inconsistent, a level payload does not hold four bytes per
    /// texel, or the encoder rejects the images.
    fn compress(&self, request: &BasisRequest<'_>) -> Result<Vec<u8>> {
        let _guard = ENCODER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        validate(request)?;
        let mut params = CompressorParams::new();
        params.set_basis_format(BasisTextureFormat::UASTC4x4);
        params.set_color_space(if request.srgb {
            ColorSpace::Srgb
        } else {
            ColorSpace::Linear
        });
        params.set_uastc_quality_level(request.uastc_level.min(4));
        params.set_rdo_uastc(request.rdo_scalar);
        params.set_generate_mipmaps(false);
        params.resize_source_image_list(request.layers);
        if request.levels.len() > 1 {
            params.resize_source_mipmap_image_list(request.layers);
        }

        let mut base_offset = 0usize;
        if let Some(base) = request.levels.first() {
            let layer_bytes = layer_bytes(base)?;
            for layer in 0..request.layers {
                let slice = &base.data[base_offset..base_offset + layer_bytes];
                params
                    .source_image_mut(layer)
                    .init(slice, base.width, base.height, 4);
                base_offset += layer_bytes;
            }
        }
        for (level, stack) in request.levels.iter().enumerate().skip(1) {
            let layer_bytes = layer_bytes(stack)?;
            let mut offset = 0usize;
            for layer in 0..request.layers {
                let slice = &stack.data[offset..offset + layer_bytes];
                // The encoder keeps the base level in the source image; this list holds levels 1..N only.
                params
                    .source_mipmap_image_mut(layer, (level - 1) as u32)
                    .init(slice, stack.width, stack.height, 4);
                offset += layer_bytes;
            }
        }

        let mut compressor = Compressor::new(self.thread_count);
        // SAFETY: the parameters were built from validated request stacks, every image holds exactly
        // `width * height * 4` bytes, and the compressor is used serially before it is dropped.
        let initialised = unsafe { compressor.init(&params) };
        if !initialised {
            return Err(ImpostorError::Basis(
                "the Basis Universal encoder rejected the page images".to_owned(),
            ));
        }
        // SAFETY: `init` succeeded, so the compressor holds valid images and parameters.
        unsafe { compressor.process() }.map_err(|error| {
            ImpostorError::Basis(format!("the Basis Universal encoder failed: {error:?}"))
        })?;
        Ok(compressor.basis_file().to_vec())
    }
}

/// Checks that the request describes a rectangular RGBA8 page.
///
/// # Arguments
///
/// * `request` - The encode request.
///
/// # Returns
///
/// `Ok(())` when every level holds `layers * width * height * 4` bytes.
///
/// # Errors
///
/// Returns [`ImpostorError::Basis`] when the layer count is zero, a level is empty, or a payload has the wrong length.
fn validate(request: &BasisRequest<'_>) -> Result<()> {
    if request.layers == 0 {
        return Err(ImpostorError::Basis(
            "a page needs at least one layer".to_owned(),
        ));
    }
    if request.levels.is_empty() {
        return Err(ImpostorError::Basis(
            "a page needs at least one mip level".to_owned(),
        ));
    }
    for (index, stack) in request.levels.iter().enumerate() {
        if stack.width == 0 || stack.height == 0 {
            return Err(ImpostorError::Basis(format!(
                "level {index} has zero dimension ({}x{})",
                stack.width, stack.height
            )));
        }
        let layer_bytes = layer_bytes(stack)?;
        let expected = layer_bytes
            .checked_mul(request.layers as usize)
            .ok_or_else(|| ImpostorError::Basis("the page size overflows".to_owned()))?;
        if stack.data.len() != expected {
            return Err(ImpostorError::Basis(format!(
                "level {index} holds {} bytes, expected {expected} for {} layers of {}x{} RGBA8",
                stack.data.len(),
                request.layers,
                stack.width,
                stack.height
            )));
        }
    }
    Ok(())
}

/// Returns the byte length of one layer of a level stack.
///
/// # Arguments
///
/// * `stack` - One mip level, layer-major.
///
/// # Returns
///
/// `width * height * 4` bytes.
///
/// # Errors
///
/// Returns [`ImpostorError::Basis`] when the size overflows.
fn layer_bytes(stack: &LevelStack) -> Result<usize> {
    let width = stack.width as usize;
    let height = stack.height as usize;
    width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| ImpostorError::Basis("the page size overflows".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_zero_dimension_level() {
        let level = LevelStack {
            layers: 1,
            width: 0,
            height: 4,
            data: Vec::new(),
        };
        let request = BasisRequest {
            layers: 1,
            levels: std::slice::from_ref(&level),
            srgb: true,
            uastc_level: 2,
            rdo_scalar: None,
            thread_count: 1,
        };
        let err = validate(&request).expect_err("zero width must fail");
        assert!(err.to_string().contains("zero dimension"));

        let level_h = LevelStack {
            layers: 1,
            width: 4,
            height: 0,
            data: Vec::new(),
        };
        let request_h = BasisRequest {
            layers: 1,
            levels: std::slice::from_ref(&level_h),
            srgb: true,
            uastc_level: 2,
            rdo_scalar: None,
            thread_count: 1,
        };
        let err_h = validate(&request_h).expect_err("zero height must fail");
        assert!(err_h.to_string().contains("zero dimension"));
    }
}
