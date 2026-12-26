//! UASTC encoding of the atlas arrays and KTX2 writing (port of `write_ktx2_array` in `impostor.py`).
//!
//! The Python baker let libktx encode UASTC (`compress_basis(uastc=True, quality_level=2)`) and then rewrote the file
//! with Zstd. Here the encode is split in two steps:
//! 1. [`BasisCompressor`] encodes the layers and mips into a `.basis` file with the Basis Universal encoder
//!    (UASTC, quality/effort level 2, no RDO, explicit mip levels, no mip generation). The encoder call is `unsafe`
//!    in the `basis-universal` 0.3 bindings, and this crate forbids `unsafe`, so the implementation lives in a crate
//!    that allows it (see the report). This module only depends on the trait.
//! 2. [`transcode_uastc`] reads every `(layer, level)` slice payload of the `.basis` file through the safe
//!    `basis_universal::transcoding::Transcoder` slice descriptors. UASTC data is stored verbatim in the `.basis` file,
//!    so those payloads are the same UASTC blocks libktx would write.
//!
//! The blocks are then wrapped by `bakers::ktx2::encode_zstd`, which writes the KTX2 header, the index, the data
//! format descriptor and the Zstd-compressed levels in the layout the foliage repack produces.

use std::path::Path;

use bakers::ktx2::{DEFAULT_ZSTD_LEVEL, Ktx2Image, encode_zstd};
use basis_universal::transcoding::Transcoder;

use crate::error::{ImpostorError, Result};
use crate::page::write_atomic;
use crate::types::LevelStack;

/// UASTC encoder effort level of the Python baker (`quality_level=2`, the libktx and Basis default).
pub const UASTC_LEVEL: u32 = 2;

/// Bytes per UASTC 4x4 block.
pub const UASTC_BLOCK_BYTES: usize = 16;

/// Khronos colour model value of UASTC in the data format descriptor.
const KHR_DF_MODEL_UASTC: u8 = 166;

/// Khronos primaries value for BT.709.
const KHR_DF_PRIMARIES_BT709: u8 = 1;

/// Khronos transfer value for linear data.
const KHR_DF_TRANSFER_LINEAR: u8 = 1;

/// Khronos transfer value for sRGB data.
const KHR_DF_TRANSFER_SRGB: u8 = 2;

/// Khronos channel type value for the alpha channel.
const KHR_DF_CHANNEL_ALPHA: u8 = 15;

/// One encode request for a single `.basis` file: every layer, every mip level.
#[derive(Debug, Clone, Copy)]
pub struct BasisRequest<'a> {
    /// Number of array layers (images in the `.basis` file).
    pub layers: u32,
    /// Mip levels, base first. Each `LevelStack` holds every layer of that level.
    pub levels: &'a [LevelStack],
    /// `true` for sRGB albedo, `false` for linear surface data.
    pub srgb: bool,
    /// UASTC encoder effort level (0 to 4). The baker passes [`UASTC_LEVEL`].
    pub uastc_level: u32,
    /// UASTC RDO lambda, or `None` to disable RDO (the libktx default the Python baker relied on).
    pub rdo_scalar: Option<f32>,
    /// Encoder threads.
    pub thread_count: u32,
}

/// Encodes an array of RGBA8 images with explicit mip levels into one Basis Universal `.basis` file.
///
/// Implementations must be deterministic for a given request and encoder version, so the baked pages stay stable.
/// They must not generate mip levels (the request carries them) and must encode UASTC.
pub trait BasisCompressor: Send + Sync {
    /// Encodes the request.
    ///
    /// # Arguments
    ///
    /// * `request` - The layers, mips and encoder settings.
    ///
    /// # Returns
    ///
    /// The complete `.basis` file bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ImpostorError::Basis`] when the encoder rejects the input or fails.
    fn compress(&self, request: &BasisRequest<'_>) -> Result<Vec<u8>>;
}

/// Returns the raw UASTC 4x4 blocks of every mip level of every layer of a `.basis` file.
///
/// The `.basis` file stores UASTC data verbatim: each slice descriptor carries the file offset and length of its block
/// payload. `transcode_uastc` reads those payloads; it does not run the transcoder, because the pages are published as
/// UASTC and the browser transcodes them to BC7 or ASTC at load time.
///
/// # Arguments
///
/// * `basis` - The `.basis` file bytes.
/// * `layers` - Number of layers to read (the image indices `0..layers`).
/// * `level_sizes` - `(width, height)` of each level, base first. Level `l` is read for every layer.
///
/// # Returns
///
/// One payload per level, base first. Each payload holds the blocks of all layers in layer order.
///
/// # Errors
///
/// Returns [`ImpostorError::Basis`] when the file cannot be prepared or a slice is missing, or when a slice does not
/// contain the expected `ceil(w / 4) * ceil(h / 4) * 16` bytes per layer.
pub fn transcode_uastc(
    basis: &[u8],
    layers: u32,
    level_sizes: &[(u32, u32)],
) -> Result<Vec<Vec<u8>>> {
    let mut transcoder = Transcoder::new();
    transcoder.prepare_transcoding(basis).map_err(|()| {
        ImpostorError::Basis("the .basis file cannot be prepared for transcoding".to_owned())
    })?;
    let mut payloads = Vec::with_capacity(level_sizes.len());
    for (level, &(width, height)) in level_sizes.iter().enumerate() {
        let expected =
            (width.div_ceil(4) as usize) * (height.div_ceil(4) as usize) * UASTC_BLOCK_BYTES;
        let mut payload = Vec::with_capacity(expected * layers as usize);
        for layer in 0..layers {
            let info = transcoder
                .image_level_info(basis, layer, level as u32)
                .ok_or_else(|| {
                    ImpostorError::Basis(format!(
                        "layer {layer} level {level} has no slice descriptor"
                    ))
                })?;
            let offset = info.m_rgb_file_ofs as usize;
            let length = info.m_rgb_file_len as usize;
            let slice = basis.get(offset..offset + length).ok_or_else(|| {
                ImpostorError::Basis(format!(
                    "layer {layer} level {level} slice {offset}..{} is outside the .basis file",
                    offset + length
                ))
            })?;
            if slice.len() != expected {
                return Err(ImpostorError::Basis(format!(
                    "layer {layer} level {level} holds {} bytes, expected {expected}",
                    slice.len()
                )));
            }
            payload.extend_from_slice(slice);
        }
        payloads.push(payload);
    }
    transcoder.end_transcoding();
    Ok(payloads)
}

/// Builds the data format descriptor of a UASTC 4x4 RGBA image (Khronos basic descriptor, one block, four samples).
///
/// The descriptor is `dfdTotalSize` (92 bytes) followed by one basic descriptor block: model UASTC, BT.709 primaries,
/// sRGB or linear transfer, straight alpha, a 4x4 texel block of 16 bytes, and R, G, B and A samples of 8 bits each.
///
/// # Arguments
///
/// * `srgb` - `true` for the sRGB transfer function, `false` for linear.
///
/// # Returns
///
/// The descriptor bytes, little-endian, stored verbatim in the KTX2 file.
#[must_use]
pub fn uastc_dfd(srgb: bool) -> Vec<u8> {
    const SAMPLES: u32 = 4;
    let block_size: u32 = 24 + 16 * SAMPLES;
    let transfer = if srgb {
        KHR_DF_TRANSFER_SRGB
    } else {
        KHR_DF_TRANSFER_LINEAR
    };
    let mut out = Vec::with_capacity(4 + block_size as usize);
    out.extend_from_slice(&(4 + block_size).to_le_bytes());
    // Vendor 0 (Khronos) in the low 17 bits, descriptor type 0 (basic), version 2 (KHR_DF 1.3), block size.
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&(block_size as u16).to_le_bytes());
    out.extend_from_slice(&[KHR_DF_MODEL_UASTC, KHR_DF_PRIMARIES_BT709, transfer, 0]);
    out.extend_from_slice(&[3, 3, 0, 0]);
    out.extend_from_slice(&[16, 0, 0, 0, 0, 0, 0, 0]);
    let channels = [(0u16, 0u8), (8, 1), (16, 2), (24, KHR_DF_CHANNEL_ALPHA)];
    for (bit_offset, channel) in channels {
        out.extend_from_slice(&bit_offset.to_le_bytes());
        out.push(7);
        out.push(channel);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&255u32.to_le_bytes());
    }
    out
}

/// Encodes one KTX2 UASTC array page, Zstd-supercompressed per mip level, and writes it atomically.
///
/// # Arguments
///
/// * `levels` - Mip levels, base first, each `(layers, height, width, 4)`.
/// * `path` - Destination `.ktx2` file (its parent directory is created).
/// * `srgb` - `true` for the albedo page (sRGB transfer), `false` for the surface page (linear).
/// * `compressor` - The Basis Universal encoder.
/// * `thread_count` - Encoder threads.
///
/// # Returns
///
/// The written file size in bytes (after Zstd).
///
/// # Errors
///
/// Returns [`ImpostorError::InvalidInput`] for an empty or inconsistent level list, [`ImpostorError::Basis`] when
/// encoding or transcoding fails, [`ImpostorError::Encode`] when the KTX2 container cannot be built and
/// [`ImpostorError::Io`] when the file cannot be written.
pub fn write_ktx2_array(
    levels: &[LevelStack],
    path: &Path,
    srgb: bool,
    compressor: &dyn BasisCompressor,
    thread_count: u32,
) -> Result<u64> {
    let Some(base) = levels.first() else {
        return Err(ImpostorError::InvalidInput(
            "a KTX2 array needs at least one level".to_owned(),
        ));
    };
    let layers = base.layers;
    if layers == 0 {
        return Err(ImpostorError::InvalidInput(
            "a KTX2 array needs at least one layer".to_owned(),
        ));
    }
    for level in levels {
        if level.layers != layers || level.data.len() != level.layer_bytes() * layers as usize {
            return Err(ImpostorError::InvalidInput(format!(
                "level {}x{} does not hold {layers} layers of RGBA8",
                level.width, level.height
            )));
        }
    }

    let basis = compressor.compress(&BasisRequest {
        layers,
        levels,
        srgb,
        uastc_level: UASTC_LEVEL,
        rdo_scalar: None,
        thread_count,
    })?;
    let level_sizes: Vec<(u32, u32)> = levels
        .iter()
        .map(|level| (level.width, level.height))
        .collect();
    let payloads = transcode_uastc(&basis, layers, &level_sizes)?;

    let image = Ktx2Image {
        vk_format: 0,
        type_size: 1,
        width: base.width,
        height: base.height,
        layers,
        levels: payloads,
        data_format_descriptor: uastc_dfd(srgb),
        key_values: Vec::new(),
    };
    let bytes = encode_zstd(&image, DEFAULT_ZSTD_LEVEL)?;
    write_atomic(path, &bytes)?;
    Ok(bytes.len() as u64)
}
