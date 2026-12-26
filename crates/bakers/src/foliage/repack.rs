//! Lossless Zstd repack of the foliage KTX2 atlas pages: the pure part of `importer/src/wowmap_import/foliage_repack.py`.
//!
//! The baked pages are uncompressed UASTC 2D-array KTX2 files. A per-level Zstd supercompression shrinks them without
//! touching a block. This module decodes uncompressed 2D-array KTX2 files, slices whole layers out of their mip levels,
//! encodes Zstd pages with the `KTXwriter` value `wowmap-import foliage-repack`, computes the species and page remap
//! of a Zstd layout and rewrites `WTI1` tiles for it.
//!
//! No I/O happens here. The `cli` crate reads `foliage/index.json` and the pages, parses the index into the typed
//! [`FoliageIndex`] (the JSON document itself stays in the CLI), keeps a cache of parsed pages behind the closure given
//! to [`assemble_page_array`], writes the files and the remapped `index.json` (the species keep their `index` field and
//! take the `page` and `layerBase` of their [`SpeciesMove`]). The Python `_new_index` and the backup and rollback steps
//! are CLI work for the same reason.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::error::EncodeError;
use crate::foliage::wti::{FoliageTile, TileDrawGroup, TileSpecies, build_wti_tile};
use crate::ktx2::{Ktx2Image, encode_zstd_as};

/// The twelve identifier bytes that open every KTX 2.0 file (same value as [`crate::ktx2::KTX2_IDENTIFIER`]).
pub const KTX2_IDENTIFIER: [u8; 12] = crate::ktx2::KTX2_IDENTIFIER;

/// Byte length of the KTX2 header.
pub const KTX2_HEADER_BYTES: usize = 80;

/// Byte length of one level index entry (`byteOffset`, `byteLength`, `uncompressedByteLength`).
pub const KTX2_LEVEL_INDEX_ENTRY_BYTES: usize = 24;

/// KTX2 `supercompressionScheme` value for no supercompression.
pub const SUPERCOMPRESSION_NONE: u32 = 0;

/// KTX2 `supercompressionScheme` value for Zstandard.
pub const SUPERCOMPRESSION_ZSTD: u32 = crate::ktx2::SUPERCOMPRESSION_ZSTD;

/// Key-value metadata entry that names the writer of a KTX2 file.
pub const KTX_WRITER_KEY: &[u8] = crate::ktx2::KTX_WRITER_KEY;

/// Writer identifier of this repack, without its NUL terminator.
pub const KTX_WRITER_ID: &str = "wowmap-import foliage-repack";

/// Value written under `KTXwriter` by the repack (NUL-terminated, as libktx writes it).
///
/// Equal to [`crate::ktx2::writer_value`]`(`[`KTX_WRITER_ID`]`)`.
pub const KTX_WRITER_VALUE: &[u8] = b"wowmap-import foliage-repack\0";

/// Default Zstandard level for the repack and for future bakes.
pub const DEFAULT_ZSTD_LEVEL: i32 = crate::ktx2::DEFAULT_ZSTD_LEVEL;

/// Folder under `foliage/` that receives the Zstd pages. The old `pages/` folder is never touched.
pub const PAGES_Z_DIR: &str = "pages-z";

/// Name of the foliage index inside `foliage/`.
pub const INDEX_NAME: &str = "index.json";

/// Backup of the index written before the repack replaces it.
pub const INDEX_BACKUP_NAME: &str = "index.pre-repack.json";

/// Backup folder for the original `WTI1` tiles, used for rollback when the repack writes in place.
pub const TILE_BACKUP_DIR: &str = "pre-repack-tiles";

/// Value of the index `supercompression` field written by the repack.
pub const SUPERCOMPRESSION_MARKER: &str = "zstd";

/// A decoded 2D-array KTX2 file: its format fields, the level payloads, the DFD and the raw KVD.
///
/// The Python `Ktx2Array` of the same name. Level payloads hold every layer of the level, concatenated layer by layer
/// with no padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ktx2Array {
    /// Vulkan format enum (0 for UASTC, which the DFD describes).
    pub vk_format: u32,
    /// Type size in bytes (1 for UASTC).
    pub type_size: u32,
    /// Base level width in texels.
    pub width: u32,
    /// Base level height in texels.
    pub height: u32,
    /// Array layer count.
    pub layers: u32,
    /// Level payloads, base level first (the KTX2 level index order).
    pub levels: Vec<Vec<u8>>,
    /// Raw Data Format Descriptor bytes, kept verbatim.
    pub dfd: Vec<u8>,
    /// Raw key/value data bytes, kept verbatim (parse with [`parse_kvd`]).
    pub kvd: Vec<u8>,
}

/// One page entry of `foliage/index.json` as the repack reads it.
///
/// Numeric fields are `i64` so that [`build_plan`] can reject out-of-range values the way the Python `int()` checks do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexPage {
    /// Page index (`index`).
    pub index: i64,
    /// Layers in the page (`layers`).
    pub layers: i64,
    /// Albedo file, relative to `foliage/` (`albedo`).
    pub albedo: String,
    /// Surface file, relative to `foliage/` (`surface`).
    pub surface: String,
}

/// One species entry of `foliage/index.json` as the repack reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexSpecies {
    /// Global species index (`index`).
    pub index: i64,
    /// Octahedral grid size (`viewsPerSide`); the species uses `viewsPerSide` squared layers.
    pub views_per_side: i64,
    /// Page of the species in the current layout (`page`).
    pub page: i64,
    /// First layer of the species inside its page (`layerBase`).
    pub layer_base: i64,
}

/// The fields of `foliage/index.json` the repack plan depends on.
///
/// The CLI fills this from the parsed JSON. Every other key of the index is kept by the CLI when it writes the remapped
/// index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoliageIndex {
    /// Layers per species (`layersPerSpecies`).
    pub layers_per_species: i64,
    /// Page entries (`pages`).
    pub pages: Vec<IndexPage>,
    /// Species entries (`species`).
    pub species: Vec<IndexSpecies>,
}

/// Where one species lives before and after the repack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeciesMove {
    /// Global species index (the `index` field of `foliage/index.json`).
    pub index: u32,
    /// Page index in the current (uncompressed) layout.
    pub old_page: u32,
    /// First layer of the species inside `old_page`.
    pub old_layer_base: u32,
    /// Page index in the Zstd layout.
    pub new_page: u32,
    /// First layer of the species inside `new_page`.
    pub new_layer_base: u32,
}

/// A page of the current layout, keyed by its index in [`RepackPlan::old_pages`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OldPage {
    /// Albedo file, relative to `foliage/`.
    pub albedo: String,
    /// Surface file, relative to `foliage/`.
    pub surface: String,
    /// Layers the index declares for the page; the CLI checks the file against it.
    pub layers: u32,
}

/// The complete page and species remap of one repack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepackPlan {
    /// Layers per species (`viewsPerSide` squared).
    pub layers_per_species: u32,
    /// Layers per new page, a multiple of `layers_per_species`.
    pub layers_per_page: u32,
    /// Every species, in new page order.
    pub moves: Vec<SpeciesMove>,
    /// Species moves grouped by new page index: `new_pages[p]` holds the members of page `p`, in layer order.
    pub new_pages: Vec<Vec<SpeciesMove>>,
    /// Current page entries from the index, keyed by page index.
    pub old_pages: BTreeMap<u32, OldPage>,
}

/// The `index.json` description of one new page (`_page_entry` in the Python module).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageEntry {
    /// New page index.
    pub index: u32,
    /// Layers in the page.
    pub layers: u32,
    /// Albedo path relative to `foliage/`, `pages-z/{index:04}_albedo.ktx2`.
    pub albedo: String,
    /// Surface path relative to `foliage/`, `pages-z/{index:04}_surface.ktx2`.
    pub surface: String,
    /// Size of the albedo file in bytes.
    pub albedo_bytes: u64,
    /// Size of the surface file in bytes.
    pub surface_bytes: u64,
}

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

/// Converts an `i64` read from the index to `u32`.
///
/// # Arguments
///
/// * `value` - The value from the index.
/// * `what` - Name of the field, for the error message.
///
/// # Returns
///
/// The value as `u32`.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the value is negative or does not fit in `u32`.
fn to_u32(value: i64, what: &str) -> Result<u32, EncodeError> {
    u32::try_from(value).map_err(|_| invalid(format!("{what} {value} is not a valid u32 value")))
}

/// Rounds a byte offset up to the next multiple of four.
///
/// # Arguments
///
/// * `value` - The offset to round.
///
/// # Returns
///
/// The smallest multiple of four that is at least `value`.
fn align4(value: usize) -> usize {
    value.div_ceil(4) * 4
}

/// Reads a little-endian `u32` at a byte offset.
///
/// # Arguments
///
/// * `data` - The bytes to read.
/// * `offset` - Byte offset of the first byte.
///
/// # Returns
///
/// The value.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the four bytes lie past the end of `data`.
fn read_u32(data: &[u8], offset: usize) -> Result<u32, EncodeError> {
    data.get(offset..)
        .and_then(|rest| rest.first_chunk::<4>())
        .map(|bytes| u32::from_le_bytes(*bytes))
        .ok_or_else(|| {
            invalid(format!(
                "a u32 at offset {offset} runs past the {}-byte file",
                data.len()
            ))
        })
}

/// Reads a little-endian `u64` at a byte offset.
///
/// # Arguments
///
/// * `data` - The bytes to read.
/// * `offset` - Byte offset of the first byte.
///
/// # Returns
///
/// The value.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the eight bytes lie past the end of `data`.
fn read_u64(data: &[u8], offset: usize) -> Result<u64, EncodeError> {
    data.get(offset..)
        .and_then(|rest| rest.first_chunk::<8>())
        .map(|bytes| u64::from_le_bytes(*bytes))
        .ok_or_else(|| {
            invalid(format!(
                "a u64 at offset {offset} runs past the {}-byte file",
                data.len()
            ))
        })
}

/// Checks that `[offset, offset + length)` lies inside a file of `file_len` bytes and returns it as `usize` bounds.
///
/// # Arguments
///
/// * `file_len` - Length of the file in bytes.
/// * `offset` - Start offset.
/// * `length` - Byte length.
/// * `name` - Section name for the error message.
///
/// # Returns
///
/// `(start, end)` as `usize` byte bounds.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the range runs past the end of the file or does not fit in `usize`.
fn check_range(
    file_len: usize,
    offset: u64,
    length: u64,
    name: &str,
) -> Result<(usize, usize), EncodeError> {
    let end = offset.checked_add(length).ok_or_else(|| {
        invalid(format!(
            "{name} at offset {offset} with length {length} overflows"
        ))
    })?;
    if end > file_len as u64 {
        return Err(invalid(format!(
            "{name} at offset {offset} with length {length} runs past the {file_len}-byte file"
        )));
    }
    let start = usize::try_from(offset)
        .map_err(|_| invalid(format!("{name} offset {offset} does not fit in usize")))?;
    let stop = usize::try_from(end)
        .map_err(|_| invalid(format!("{name} end {end} does not fit in usize")))?;
    Ok((start, stop))
}

/// Decodes an uncompressed 2D-array KTX2 file.
///
/// Only files that can be repacked are accepted: a 2D array (`pixelDepth` 0, `faceCount` 1, `layerCount` at least 1),
/// `supercompressionScheme` 0, no global data, and a level index that fits the file.
///
/// # Arguments
///
/// * `data` - Complete KTX2 file contents.
///
/// # Returns
///
/// The decoded array. Level payloads and sections are copied out of `data`.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the file is truncated, is not KTX2, is not a 2D array, is already
/// supercompressed, has global supercompression data, or has offsets outside the file.
pub fn parse_ktx2_array(data: &[u8]) -> Result<Ktx2Array, EncodeError> {
    if data.len() < KTX2_HEADER_BYTES {
        return Err(invalid(format!(
            "KTX2 file is {} bytes, shorter than the {KTX2_HEADER_BYTES}-byte header",
            data.len()
        )));
    }
    if data.first_chunk::<12>() != Some(&KTX2_IDENTIFIER) {
        return Err(invalid("not a KTX2 file: bad identifier"));
    }
    let vk_format = read_u32(data, 12)?;
    let type_size = read_u32(data, 16)?;
    let width = read_u32(data, 20)?;
    let height = read_u32(data, 24)?;
    let depth = read_u32(data, 28)?;
    let layers = read_u32(data, 32)?;
    let faces = read_u32(data, 36)?;
    let level_count = read_u32(data, 40)?;
    let scheme = read_u32(data, 44)?;
    let dfd_offset = read_u32(data, 48)?;
    let dfd_length = read_u32(data, 52)?;
    let kvd_offset = read_u32(data, 56)?;
    let kvd_length = read_u32(data, 60)?;
    let sgd_offset = read_u64(data, 64)?;
    let sgd_length = read_u64(data, 72)?;

    if scheme != SUPERCOMPRESSION_NONE {
        return Err(invalid(format!(
            "supercompressionScheme {scheme} is not supported; only 0 (none) can be repacked"
        )));
    }
    if depth != 0 {
        return Err(invalid(format!(
            "pixelDepth is {depth}; only 2D arrays (pixelDepth 0) can be repacked"
        )));
    }
    if faces != 1 {
        return Err(invalid(format!(
            "faceCount is {faces}; only single-face textures can be repacked"
        )));
    }
    if layers < 1 {
        return Err(invalid(
            "layerCount is 0; only 2D arrays (layerCount >= 1) can be repacked",
        ));
    }
    if width < 1 || height < 1 {
        return Err(invalid(format!("invalid base size {width}x{height}")));
    }
    if level_count < 1 {
        return Err(invalid(
            "levelCount is 0; a file without stored mip levels cannot be repacked",
        ));
    }
    if sgd_length != 0 || sgd_offset != 0 {
        return Err(invalid(
            "global supercompression data is present but the scheme is none; refusing to repack",
        ));
    }
    let level_table_end =
        KTX2_HEADER_BYTES as u64 + u64::from(level_count) * KTX2_LEVEL_INDEX_ENTRY_BYTES as u64;
    if level_table_end > data.len() as u64 {
        return Err(invalid("level index runs past the end of the file"));
    }
    let (dfd_start, dfd_end) = check_range(
        data.len(),
        u64::from(dfd_offset),
        u64::from(dfd_length),
        "DFD",
    )?;
    let (kvd_start, kvd_end) = check_range(
        data.len(),
        u64::from(kvd_offset),
        u64::from(kvd_length),
        "KVD",
    )?;

    let mut levels = Vec::with_capacity(usize::try_from(level_count).unwrap_or(0));
    for level in 0..level_count {
        let entry_offset = KTX2_HEADER_BYTES + level as usize * KTX2_LEVEL_INDEX_ENTRY_BYTES;
        let offset = read_u64(data, entry_offset)?;
        let byte_length = read_u64(data, entry_offset + 8)?;
        let uncompressed = read_u64(data, entry_offset + 16)?;
        if byte_length != uncompressed {
            return Err(invalid(format!(
                "level {level} is {byte_length} bytes but {uncompressed} uncompressed; expected equal"
            )));
        }
        let (start, end) = check_range(data.len(), offset, byte_length, &format!("level {level}"))?;
        if byte_length % u64::from(layers) != 0 {
            return Err(invalid(format!(
                "level {level} is {byte_length} bytes, not a multiple of {layers} layers"
            )));
        }
        let payload = data
            .get(start..end)
            .ok_or_else(|| invalid(format!("level {level} lies outside the file")))?;
        levels.push(payload.to_vec());
    }
    let dfd = data.get(dfd_start..dfd_end).unwrap_or_default().to_vec();
    let kvd = data.get(kvd_start..kvd_end).unwrap_or_default().to_vec();
    Ok(Ktx2Array {
        vk_format,
        type_size,
        width,
        height,
        layers,
        levels,
        dfd,
        kvd,
    })
}

/// Splits KTX2 key/value data into `(key, value)` pairs.
///
/// Each entry is a 32-bit length, then `key NUL value`, then padding to a 4-byte boundary.
///
/// # Arguments
///
/// * `kvd` - Raw key/value data.
///
/// # Returns
///
/// The pairs in file order. The value keeps its own trailing NUL when it has one.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when an entry is truncated or has no key terminator.
pub fn parse_kvd(kvd: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, EncodeError> {
    let mut entries = Vec::new();
    let mut position: usize = 0;
    while position < kvd.len() {
        let length_bytes = kvd
            .get(position..)
            .and_then(|rest| rest.first_chunk::<4>())
            .ok_or_else(|| invalid("key/value data ends inside an entry length"))?;
        let length = usize::try_from(u32::from_le_bytes(*length_bytes))
            .map_err(|_| invalid("key/value entry length does not fit in usize"))?;
        position += 4;
        let end = position
            .checked_add(length)
            .filter(|end| *end <= kvd.len())
            .ok_or_else(|| invalid("key/value entry runs past the key/value data"))?;
        let item = kvd.get(position..end).unwrap_or_default();
        position = align4(end);
        let mut parts = item.splitn(2, |byte| *byte == 0);
        let key = parts.next().unwrap_or_default();
        let value = parts
            .next()
            .ok_or_else(|| invalid("key/value entry has no key terminator"))?;
        entries.push((key.to_vec(), value.to_vec()));
    }
    Ok(entries)
}

/// Serializes `(key, value)` pairs into KTX2 key/value data.
///
/// # Arguments
///
/// * `entries` - Pairs in the order they must be written.
///
/// # Returns
///
/// Raw key/value data, every entry padded to a 4-byte boundary.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when an entry is too long for its 32-bit length.
pub fn encode_kvd(entries: &[(Vec<u8>, Vec<u8>)]) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::new();
    for (key, value) in entries {
        let length = u32::try_from(key.len() + 1 + value.len())
            .map_err(|_| invalid("a key/value entry is too long for its 32-bit length"))?;
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(key);
        out.push(0);
        out.extend_from_slice(value);
        let padded = align4(out.len());
        out.resize(padded, 0);
    }
    Ok(out)
}

/// Returns the raw key/value data with `KTXwriter` set to [`KTX_WRITER_VALUE`].
///
/// An existing `KTXwriter` entry is replaced in place; otherwise one is appended. Every other entry is kept.
///
/// # Arguments
///
/// * `kvd` - Raw key/value data of the source file.
///
/// # Returns
///
/// The updated raw key/value data.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `kvd` cannot be parsed or an entry is too long.
pub fn with_writer_metadata(kvd: &[u8]) -> Result<Vec<u8>, EncodeError> {
    let entries = parse_kvd(kvd)?;
    let has_writer = entries
        .iter()
        .any(|(key, _)| key.as_slice() == KTX_WRITER_KEY);
    let mut updated: Vec<(Vec<u8>, Vec<u8>)> = entries
        .into_iter()
        .map(|(key, value)| {
            if key.as_slice() == KTX_WRITER_KEY {
                (key, KTX_WRITER_VALUE.to_vec())
            } else {
                (key, value)
            }
        })
        .collect();
    if !has_writer {
        updated.push((KTX_WRITER_KEY.to_vec(), KTX_WRITER_VALUE.to_vec()));
    }
    encode_kvd(&updated)
}

/// Encodes a 2D-array KTX2 file with one Zstd frame per mip level.
///
/// The DFD is kept verbatim. Levels are stored smallest first in the file while the level index stays base first. The
/// header carries `supercompressionScheme` 2, and the level index carries the compressed and uncompressed sizes.
/// Supercompressed levels need no alignment padding. The `KTXwriter` entry is set to [`KTX_WRITER_ID`].
///
/// # Arguments
///
/// * `array` - The array to encode. Consumed so that the level payloads are moved, not copied.
/// * `zstd_level` - Zstandard compression level, 1 to 22.
///
/// # Returns
///
/// The complete KTX2 file bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when there are no levels or layers, a level does not hold a whole number of
/// layers, the Zstd level is out of range, or the key/value data is malformed. Returns [`EncodeError::Zstd`] when
/// compression fails.
pub fn encode_zstd_ktx2(array: Ktx2Array, zstd_level: i32) -> Result<Vec<u8>, EncodeError> {
    let key_values = parse_kvd(&array.kvd)?;
    let image = Ktx2Image {
        vk_format: array.vk_format,
        type_size: array.type_size,
        width: array.width,
        height: array.height,
        layers: array.layers,
        levels: array.levels,
        data_format_descriptor: array.dfd,
        key_values,
    };
    encode_zstd_as(&image, zstd_level, KTX_WRITER_ID)
}

/// Computes the species and page remap for a Zstd layout.
///
/// Species keep their global index. They are ordered by their current page and layer base, then packed into new pages of
/// `layers_per_page` layers, `layers_per_page / layers_per_species` species per page.
///
/// # Arguments
///
/// * `index` - The fields of the uncompressed `foliage/index.json`.
/// * `layers_per_page` - Layers per new page; `None` uses `layers_per_species` (one species per page). Must be a positive
///   multiple of `layers_per_species`.
///
/// # Returns
///
/// The remap plan.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `layers_per_species` is not positive, `layers_per_page` is not a positive
/// multiple of it, a species view count does not match it, a species points at a page missing from the index or outside
/// its page, or a value does not fit its target type.
pub fn build_plan(
    index: &FoliageIndex,
    layers_per_page: Option<i64>,
) -> Result<RepackPlan, EncodeError> {
    let layers_per_species_raw = index.layers_per_species;
    if layers_per_species_raw < 1 {
        return Err(invalid("layersPerSpecies must be positive"));
    }
    let per_page_raw = layers_per_page.unwrap_or(layers_per_species_raw);
    if per_page_raw < layers_per_species_raw || per_page_raw % layers_per_species_raw != 0 {
        return Err(invalid(format!(
            "layers_per_page {per_page_raw} must be a positive multiple of layersPerSpecies {layers_per_species_raw}"
        )));
    }
    let layers_per_species = to_u32(layers_per_species_raw, "layersPerSpecies")?;
    let layers_per_page = to_u32(per_page_raw, "layers_per_page")?;

    let mut old_pages: BTreeMap<u32, OldPage> = BTreeMap::new();
    for entry in &index.pages {
        let key = to_u32(entry.index, "page index")?;
        let layers = to_u32(entry.layers, "page layers")?;
        old_pages.insert(
            key,
            OldPage {
                albedo: entry.albedo.clone(),
                surface: entry.surface.clone(),
                layers,
            },
        );
    }

    let mut ordered: Vec<(u32, u32, u32)> = Vec::with_capacity(index.species.len());
    for raw in &index.species {
        let views = raw.views_per_side;
        let layers = views.checked_mul(views);
        if layers != Some(layers_per_species_raw) {
            let shown = layers.map_or_else(
                || "more than i64::MAX".to_owned(),
                |value| value.to_string(),
            );
            return Err(invalid(format!(
                "species {} has {shown} layers, expected {layers_per_species_raw}",
                raw.index
            )));
        }
        let page = to_u32(raw.page, "species page")?;
        let Some(page_entry) = old_pages.get(&page) else {
            return Err(invalid(format!(
                "species {} points at page {page}, which is not in index.json",
                raw.index
            )));
        };
        let end = raw.layer_base.checked_add(layers_per_species_raw);
        if raw.layer_base < 0 || end.is_none_or(|end| end > i64::from(page_entry.layers)) {
            return Err(invalid(format!(
                "species {} at layer {} overflows page {page}",
                raw.index, raw.layer_base
            )));
        }
        ordered.push((
            page,
            to_u32(raw.layer_base, "species layer base")?,
            to_u32(raw.index, "species index")?,
        ));
    }
    ordered.sort_unstable();

    let species_per_page = layers_per_page / layers_per_species;
    let mut moves = Vec::with_capacity(ordered.len());
    for (position, (page, base, species_index)) in ordered.into_iter().enumerate() {
        let position =
            u32::try_from(position).map_err(|_| invalid("too many species for a repack"))?;
        moves.push(SpeciesMove {
            index: species_index,
            old_page: page,
            old_layer_base: base,
            new_page: position / species_per_page,
            new_layer_base: (position % species_per_page) * layers_per_species,
        });
    }
    let page_count = moves.len().div_ceil(species_per_page as usize);
    let mut new_pages: Vec<Vec<SpeciesMove>> = vec![Vec::new(); page_count];
    for chosen in &moves {
        let slot = new_pages.get_mut(chosen.new_page as usize).ok_or_else(|| {
            invalid(format!(
                "species {} maps past the last new page",
                chosen.index
            ))
        })?;
        slot.push(*chosen);
    }
    Ok(RepackPlan {
        layers_per_species,
        layers_per_page,
        moves,
        new_pages,
        old_pages,
    })
}

/// Assembles the uncompressed array of one new page from the species slices of one kind (albedo or surface).
///
/// The Python `_page_array` reads the old pages through an on-demand cache. Here the caller supplies that cache as the
/// `source` closure, which returns the parsed old page of the requested index.
///
/// # Arguments
///
/// * `members` - Species assigned to the new page, in layer order.
/// * `layers_per_species` - Layers copied per species.
/// * `source` - Returns the parsed old page with the given index, the array of the kind being assembled.
///
/// # Returns
///
/// The new page as an uncompressed array with `members.len() * layers_per_species` layers. Its DFD and KVD are those of
/// the first member's page.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `members` is empty, the members do not share one format, a page has no
/// layers, a species slice lies outside its page, or a count does not fit in `u32`. Returns whatever error `source`
/// returns.
pub fn assemble_page_array(
    members: &[SpeciesMove],
    layers_per_species: u32,
    mut source: impl FnMut(u32) -> Result<Arc<Ktx2Array>, EncodeError>,
) -> Result<Ktx2Array, EncodeError> {
    let first_move = members
        .first()
        .ok_or_else(|| invalid("a new page needs at least one species"))?;
    let first = source(first_move.old_page)?;
    let level_count = first.levels.len();
    let mut parts: Vec<Vec<u8>> = vec![Vec::new(); level_count];
    for member in members {
        let page = source(member.old_page)?;
        if (
            page.width,
            page.height,
            page.vk_format,
            page.levels.len(),
            &page.dfd,
        ) != (
            first.width,
            first.height,
            first.vk_format,
            level_count,
            &first.dfd,
        ) {
            return Err(invalid(format!(
                "page {} has a different format from page {}",
                member.old_page, first_move.old_page
            )));
        }
        if page.layers == 0 {
            return Err(invalid(format!("page {} has no layers", member.old_page)));
        }
        for (level, chunks) in parts.iter_mut().enumerate() {
            let payload = page.levels.get(level).ok_or_else(|| {
                invalid(format!("page {} is missing level {level}", member.old_page))
            })?;
            let layer_bytes = payload.len() / page.layers as usize;
            let start = member.old_layer_base as usize * layer_bytes;
            let end = start + layers_per_species as usize * layer_bytes;
            let slice = payload.get(start..end).ok_or_else(|| {
                invalid(format!(
                    "species {} lies outside page {} at level {level}",
                    member.index, member.old_page
                ))
            })?;
            chunks.extend_from_slice(slice);
        }
    }
    let member_count =
        u32::try_from(members.len()).map_err(|_| invalid("too many species on one page"))?;
    Ok(Ktx2Array {
        vk_format: first.vk_format,
        type_size: first.type_size,
        width: first.width,
        height: first.height,
        layers: member_count * layers_per_species,
        levels: parts,
        dfd: first.dfd.clone(),
        kvd: first.kvd.clone(),
    })
}

/// Rewrites one `WTI1` tile for the Zstd page layout.
///
/// The species table gets the new `page` and `layerBase` of each species, and the draw groups are rebuilt as runs of
/// instances that share a page. Instances, positions and the species table order are unchanged.
///
/// The Python function re-parses the encoded tile as a self-check. The Rust `wti` module has no parser yet, so that
/// check is not performed here.
///
/// # Arguments
///
/// * `tile` - The decoded tile.
/// * `moves` - The new placement of every species, keyed by global species index.
/// * `layers_per_species` - Layers per species, checked against the species table to catch a mismatched bake.
///
/// # Returns
///
/// The re-encoded tile bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when a tile species is missing from `moves`, a view count does not match
/// `layers_per_species`, a new page does not fit the `u16` page field, an instance has no species table entry, or the
/// tile fails [`build_wti_tile`] validation.
pub fn remap_tile(
    tile: &FoliageTile,
    moves: &BTreeMap<u32, SpeciesMove>,
    layers_per_species: u32,
) -> Result<Vec<u8>, EncodeError> {
    let mut species = Vec::with_capacity(tile.species.len());
    for entry in &tile.species {
        let chosen = moves.get(&u32::from(entry.global_species)).ok_or_else(|| {
            invalid(format!(
                "tile {}_{} uses species {}, not in index.json",
                tile.tile_wx, tile.tile_wy, entry.global_species
            ))
        })?;
        let views = u32::from(entry.views_per_side);
        if views * views != layers_per_species {
            return Err(invalid(format!(
                "tile species {} has a view count that does not match the index",
                entry.global_species
            )));
        }
        let page = u16::try_from(chosen.new_page).map_err(|_| {
            invalid(format!(
                "species {} page {} does not fit a tile",
                entry.global_species, chosen.new_page
            ))
        })?;
        species.push(TileSpecies {
            page,
            layer_base: chosen.new_layer_base,
            ..*entry
        });
    }
    let mut page_of: BTreeMap<u16, u16> = BTreeMap::new();
    for entry in &species {
        page_of.insert(entry.global_species, entry.page);
    }
    let mut groups: Vec<TileDrawGroup> = Vec::new();
    for (position, instance) in tile.instances.iter().enumerate() {
        let page = page_of.get(&instance.species).copied().ok_or_else(|| {
            invalid(format!(
                "tile {}_{} instance {position} has no species table entry",
                tile.tile_wx, tile.tile_wy
            ))
        })?;
        match groups.last_mut() {
            Some(group) if group.page == page => group.instance_count += 1,
            _ => groups.push(TileDrawGroup {
                page,
                first_instance: u32::try_from(position)
                    .map_err(|_| invalid("too many instances in a tile"))?,
                instance_count: 1,
                reserved: 0,
            }),
        }
    }
    let updated = FoliageTile {
        tile_wx: tile.tile_wx,
        tile_wy: tile.tile_wy,
        center: tile.center,
        species,
        instances: tile.instances.clone(),
        groups,
        reserved: tile.reserved,
    };
    build_wti_tile(&updated)
}

/// Describes one new page for `foliage/index.json`.
///
/// # Arguments
///
/// * `page` - New page index.
/// * `layers` - Layers in the page.
/// * `albedo_bytes` - Size of the albedo file in bytes.
/// * `surface_bytes` - Size of the surface file in bytes.
///
/// # Returns
///
/// The page entry, with paths relative to `foliage/`.
#[must_use]
pub fn page_entry(page: u32, layers: u32, albedo_bytes: u64, surface_bytes: u64) -> PageEntry {
    PageEntry {
        index: page,
        layers,
        albedo: format!("{PAGES_Z_DIR}/{page:04}_albedo.ktx2"),
        surface: format!("{PAGES_Z_DIR}/{page:04}_surface.ktx2"),
        albedo_bytes,
        surface_bytes,
    }
}

/// Lists the new pages a repack run writes.
///
/// A full run (no selection) writes every new page. A subset run writes the new pages that take a species from one of the
/// selected old pages.
///
/// # Arguments
///
/// * `plan` - The repack plan.
/// * `selected` - Old page indices of a subset run; `None` selects every page.
///
/// # Returns
///
/// The new page indices, ascending.
#[must_use]
pub fn selected_new_pages(plan: &RepackPlan, selected: Option<&BTreeSet<u32>>) -> Vec<u32> {
    plan.new_pages
        .iter()
        .enumerate()
        .filter(|(_, members)| match selected {
            None => true,
            Some(pages) => members
                .iter()
                .any(|member| pages.contains(&member.old_page)),
        })
        .filter_map(|(page, _)| u32::try_from(page).ok())
        .collect()
}

/// Lists the selected old pages that the index does not contain.
///
/// # Arguments
///
/// * `plan` - The repack plan.
/// * `selected` - Old page indices requested by the user.
///
/// # Returns
///
/// The unknown page indices, ascending. Empty when every page is known.
#[must_use]
pub fn unknown_pages(plan: &RepackPlan, selected: &BTreeSet<u32>) -> Vec<u32> {
    selected
        .iter()
        .copied()
        .filter(|page| !plan.old_pages.contains_key(page))
        .collect()
}

/// Parses a comma-separated list of page indices such as `0,1`.
///
/// # Arguments
///
/// * `text` - The raw command-line value.
///
/// # Returns
///
/// The page indices in the order given.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when an item is not a decimal `u32`, or the list is empty.
pub fn parse_page_list(text: &str) -> Result<Vec<u32>, EncodeError> {
    let items: Vec<&str> = text
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect();
    if items.is_empty() {
        return Err(invalid("the page list is empty"));
    }
    items
        .into_iter()
        .map(|item| {
            if !item.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(invalid(format!("'{item}' is not a page index")));
            }
            item.parse::<u32>()
                .map_err(|_| invalid(format!("'{item}' is not a page index")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foliage::wti::TreeInstance;

    fn make_uncompressed_ktx2(
        layers: u32,
        width: u32,
        height: u32,
        level_bytes: &[Vec<u8>],
    ) -> Vec<u8> {
        let dfd = vec![0x2Cu8, 0, 0, 0];
        let kvd = encode_kvd(&[(b"custom".to_vec(), b"val\0".to_vec())]).expect("kvd");
        let level_count = u32::try_from(level_bytes.len()).expect("u32");
        let dfd_off = KTX2_HEADER_BYTES + level_bytes.len() * KTX2_LEVEL_INDEX_ENTRY_BYTES;
        let kvd_off = dfd_off + dfd.len();
        let mut data_off = align4(kvd_off + kvd.len());

        let mut header = vec![0u8; dfd_off];
        header[0..12].copy_from_slice(&KTX2_IDENTIFIER);
        header[16..20].copy_from_slice(&1u32.to_le_bytes());
        header[20..24].copy_from_slice(&width.to_le_bytes());
        header[24..28].copy_from_slice(&height.to_le_bytes());
        header[32..36].copy_from_slice(&layers.to_le_bytes());
        header[36..40].copy_from_slice(&1u32.to_le_bytes());
        header[40..44].copy_from_slice(&level_count.to_le_bytes());
        header[48..52].copy_from_slice(&u32::try_from(dfd_off).expect("u32").to_le_bytes());
        header[52..56].copy_from_slice(&u32::try_from(dfd.len()).expect("u32").to_le_bytes());
        header[56..60].copy_from_slice(&u32::try_from(kvd_off).expect("u32").to_le_bytes());
        header[60..64].copy_from_slice(&u32::try_from(kvd.len()).expect("u32").to_le_bytes());

        let mut out = Vec::new();
        let mut payloads = Vec::new();
        for (idx, level) in level_bytes.iter().enumerate() {
            let entry = KTX2_HEADER_BYTES + idx * KTX2_LEVEL_INDEX_ENTRY_BYTES;
            let len = u64::try_from(level.len()).expect("u64");
            header[entry..entry + 8]
                .copy_from_slice(&u64::try_from(data_off).expect("u64").to_le_bytes());
            header[entry + 8..entry + 16].copy_from_slice(&len.to_le_bytes());
            header[entry + 16..entry + 24].copy_from_slice(&len.to_le_bytes());
            payloads.extend_from_slice(level);
            data_off += level.len();
        }
        out.extend_from_slice(&header);
        out.extend_from_slice(&dfd);
        out.extend_from_slice(&kvd);
        out.resize(align4(out.len()), 0);
        out.extend_from_slice(&payloads);
        out
    }

    #[test]
    fn parse_ktx2_array_and_kvd_roundtrip_and_reject_invalid() {
        let levels = vec![vec![1u8, 2, 3, 4], vec![5u8, 6]];
        let raw = make_uncompressed_ktx2(2, 2, 1, &levels);
        let parsed = parse_ktx2_array(&raw).expect("parse ktx2");
        assert_eq!(parsed.layers, 2);
        assert_eq!(parsed.levels, levels);
        let entries = parse_kvd(&parsed.kvd).expect("kvd");
        assert_eq!(entries[0].0, b"custom");

        let updated = with_writer_metadata(&parsed.kvd).expect("writer");
        let updated_again = with_writer_metadata(&updated).expect("replace writer");
        let kv = parse_kvd(&updated_again).expect("kvd2");
        assert!(
            kv.iter()
                .any(|(k, v)| k == KTX_WRITER_KEY && v == KTX_WRITER_VALUE)
        );

        let encoded = encode_zstd_ktx2(parsed, DEFAULT_ZSTD_LEVEL).expect("encode zstd");
        assert_eq!(&encoded[0..12], &KTX2_IDENTIFIER);
        assert!(parse_ktx2_array(&encoded).is_err());

        assert!(parse_ktx2_array(&[0u8; 10]).is_err());
        assert!(parse_ktx2_array(&[0u8; KTX2_HEADER_BYTES]).is_err());
        let mut bad_depth = raw.clone();
        bad_depth[28..32].copy_from_slice(&1u32.to_le_bytes());
        assert!(parse_ktx2_array(&bad_depth).is_err());
        let mut bad_faces = raw.clone();
        bad_faces[36..40].copy_from_slice(&6u32.to_le_bytes());
        assert!(parse_ktx2_array(&bad_faces).is_err());
        let mut zero_layers = raw.clone();
        zero_layers[32..36].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse_ktx2_array(&zero_layers).is_err());
        let mut zero_size = raw.clone();
        zero_size[20..24].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse_ktx2_array(&zero_size).is_err());
        let mut zero_levels = raw.clone();
        zero_levels[40..44].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse_ktx2_array(&zero_levels).is_err());
        let mut with_sgd = raw.clone();
        with_sgd[72..80].copy_from_slice(&8u64.to_le_bytes());
        assert!(parse_ktx2_array(&with_sgd).is_err());
        assert!(parse_kvd(&[1, 2]).is_err());
        assert!(parse_kvd(&[20, 0, 0, 0, b'a']).is_err());
        assert!(parse_kvd(&[3, 0, 0, 0, b'a', b'b', b'c']).is_err());
    }

    #[test]
    fn build_plan_assemble_remap_tile_and_page_helpers_work() {
        let index = FoliageIndex {
            layers_per_species: 4,
            pages: vec![
                IndexPage {
                    index: 0,
                    layers: 4,
                    albedo: "0_a.ktx2".to_owned(),
                    surface: "0_s.ktx2".to_owned(),
                },
                IndexPage {
                    index: 1,
                    layers: 4,
                    albedo: "1_a.ktx2".to_owned(),
                    surface: "1_s.ktx2".to_owned(),
                },
            ],
            species: vec![
                IndexSpecies {
                    index: 10,
                    views_per_side: 2,
                    page: 1,
                    layer_base: 0,
                },
                IndexSpecies {
                    index: 20,
                    views_per_side: 2,
                    page: 0,
                    layer_base: 0,
                },
            ],
        };
        let plan = build_plan(&index, Some(8)).expect("plan");
        assert_eq!(plan.new_pages.len(), 1);
        assert_eq!(plan.moves[0].index, 20);
        assert_eq!(plan.moves[1].index, 10);

        let entry = page_entry(0, 8, 123, 456);
        assert_eq!(entry.albedo, "pages-z/0000_albedo.ktx2");
        assert_eq!(selected_new_pages(&plan, None), vec![0]);
        assert_eq!(
            selected_new_pages(&plan, Some(&BTreeSet::from([1]))),
            vec![0]
        );
        assert_eq!(unknown_pages(&plan, &BTreeSet::from([1, 99])), vec![99]);
        assert_eq!(parse_page_list("0, 2,5").expect("list"), vec![0, 2, 5]);
        assert!(parse_page_list(" ").is_err());
        assert!(parse_page_list("a").is_err());

        let page0 = Arc::new(Ktx2Array {
            vk_format: 0,
            type_size: 1,
            width: 4,
            height: 4,
            layers: 4,
            levels: vec![vec![0x11; 16]],
            dfd: vec![1, 2],
            kvd: Vec::new(),
        });
        let page1 = Arc::new(Ktx2Array {
            vk_format: 0,
            type_size: 1,
            width: 4,
            height: 4,
            layers: 4,
            levels: vec![vec![0x22; 16]],
            dfd: vec![1, 2],
            kvd: Vec::new(),
        });
        let assembled = assemble_page_array(&plan.new_pages[0], 4, |p| {
            Ok(if p == 0 {
                Arc::clone(&page0)
            } else {
                Arc::clone(&page1)
            })
        })
        .expect("assemble");
        assert_eq!(assembled.layers, 8);
        assert_eq!(assembled.levels[0].len(), 32);

        let moves: BTreeMap<u32, SpeciesMove> = plan.moves.iter().map(|m| (m.index, *m)).collect();
        let tile = FoliageTile {
            tile_wx: 1,
            tile_wy: 2,
            center: (0.0, 0.0, 0.0),
            species: vec![
                TileSpecies {
                    species_hash: 1,
                    global_species: 20,
                    page: 0,
                    layer_base: 0,
                    views_per_side: 2,
                    tile_size_log2: 7,
                    flags: 0,
                },
                TileSpecies {
                    species_hash: 2,
                    global_species: 10,
                    page: 1,
                    layer_base: 0,
                    views_per_side: 2,
                    tile_size_log2: 7,
                    flags: 0,
                },
            ],
            instances: vec![
                TreeInstance {
                    rtc_x: 0.0,
                    rtc_y: 0.0,
                    rtc_z: 0.0,
                    yaw: 0,
                    species: 20,
                    scale: 1.0,
                    seed: 1,
                    flags: 1,
                    lod_bias: 0,
                    reserved: 0,
                },
                TreeInstance {
                    rtc_x: 1.0,
                    rtc_y: 1.0,
                    rtc_z: 0.0,
                    yaw: 0,
                    species: 10,
                    scale: 1.0,
                    seed: 2,
                    flags: 1,
                    lod_bias: 0,
                    reserved: 0,
                },
            ],
            groups: Vec::new(),
            reserved: 0,
        };
        let encoded_tile = remap_tile(&tile, &moves, 4).expect("remap tile");
        assert_eq!(&encoded_tile[0..4], b"WTI1");
        assert_eq!(u16::from_le_bytes([encoded_tile[12], encoded_tile[13]]), 2);
        assert_eq!(u16::from_le_bytes([encoded_tile[14], encoded_tile[15]]), 1);
        let species_off =
            u32::from_le_bytes(encoded_tile[20..24].try_into().expect("sp off")) as usize;
        let group_off =
            u32::from_le_bytes(encoded_tile[28..32].try_into().expect("gr off")) as usize;
        assert_eq!(
            u16::from_le_bytes([encoded_tile[species_off + 6], encoded_tile[species_off + 7]]),
            0
        );
        assert_eq!(
            u32::from_le_bytes(
                encoded_tile[species_off + 8..species_off + 12]
                    .try_into()
                    .expect("lb0")
            ),
            0
        );
        let sp1 = species_off + 16;
        assert_eq!(
            u16::from_le_bytes([encoded_tile[sp1 + 6], encoded_tile[sp1 + 7]]),
            0
        );
        assert_eq!(
            u32::from_le_bytes(encoded_tile[sp1 + 8..sp1 + 12].try_into().expect("lb1")),
            4
        );
        assert_eq!(
            u16::from_le_bytes([encoded_tile[group_off], encoded_tile[group_off + 1]]),
            0
        );
        assert_eq!(
            u32::from_le_bytes(
                encoded_tile[group_off + 2..group_off + 6]
                    .try_into()
                    .expect("first")
            ),
            0
        );
        assert_eq!(
            u32::from_le_bytes(
                encoded_tile[group_off + 6..group_off + 10]
                    .try_into()
                    .expect("count")
            ),
            2
        );

        // Error branches: bad layers_per_species, bad multiple, missing page, overflow, format mismatch.
        assert!(
            build_plan(
                &FoliageIndex {
                    layers_per_species: 0,
                    ..index.clone()
                },
                None
            )
            .is_err()
        );
        assert!(build_plan(&index, Some(5)).is_err());
        let mut missing_page = index.clone();
        missing_page.species[0].page = 99;
        assert!(build_plan(&missing_page, None).is_err());
        let mut overflow = index.clone();
        overflow.species[0].layer_base = 2;
        assert!(build_plan(&overflow, None).is_err());
        assert!(assemble_page_array(&[], 4, |_| Ok(Arc::clone(&page0))).is_err());
        let mut mismatched = (*page1).clone();
        mismatched.width = 8;
        assert!(
            assemble_page_array(&plan.new_pages[0], 4, |p| {
                Ok(if p == 0 {
                    Arc::clone(&page0)
                } else {
                    Arc::new(mismatched.clone())
                })
            })
            .is_err()
        );
        assert!(remap_tile(&tile, &moves, 9).is_err());
        assert!(remap_tile(&tile, &BTreeMap::new(), 4).is_err());
    }
}
