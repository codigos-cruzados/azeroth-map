//! ADT chunk parsers for the HD terrain bake: the texture layers of `_tex0.adt`, and the per-chunk shading, heights and
//! holes of the root `.adt`.
//!
//! A `_tex0.adt` holds the `MDID` table of diffuse `FileDataIDs` and, per `MCNK` chunk, the `MCLY` texture layers with
//! their `MCAL` alpha maps. A root `.adt` holds, per `MCNK` chunk, the `MCNR` normals and `MCCV` vertex colours used
//! for the directional shading and the tint, the `MCVT` heights, and the hole bits in the `MCNK` header. Each chunk
//! covers 16 x 16 units, which become 64 x 64 pixels, so one ADT is 1024 x 1024 pixels.
//!
//! The chunk walk is lazy, as the Python reader is: a malformed chunk is reported only when the walk reaches it, so a
//! parser that stops early (for example after the first `MCVT`) never reads past its last needed chunk.

use crate::error::{Result, format_error};

/// Chunks per side of an ADT (`16 x 16` `MCNK` chunks).
pub const CHUNKS_PER_SIDE: usize = 16;
/// Number of `MCNK` chunks in one ADT.
pub const CHUNK_COUNT: usize = CHUNKS_PER_SIDE * CHUNKS_PER_SIDE;
/// Side of one chunk's map, in pixels: each chunk is 64 x 64 in the bake.
pub const CHUNK_PX: usize = 64;
/// Number of bytes in one 64 x 64 8-bit alpha map.
pub const ALPHA_BYTES: usize = CHUNK_PX * CHUNK_PX;
/// Side of one ADT map, in pixels (`16 x 64`).
pub const HD_ADT_SIZE: usize = CHUNKS_PER_SIDE * CHUNK_PX;

/// Bytes of an `MCNK` header before its sub-chunks.
const MCNK_HEADER_LEN: usize = 128;
/// Offset of the `MCNK` flags word.
const MCNK_FLAGS_OFFSET: usize = 0x00;
/// `MCNK` flag: the hole mask is 8 x 8 (high resolution) instead of 4 x 4.
const MCNK_FLAG_HIGH_RES_HOLES: u32 = 0x10000;
/// Offset of the 8 x 8 hole bits (`u64`).
const MCNK_HOLES_HIGH_RES_OFFSET: usize = 0x14;
/// Offset of the 4 x 4 hole bits (`u16`).
const MCNK_HOLES_LOW_RES_OFFSET: usize = 0x3C;
/// Offset of the chunk base altitude (`f32`, yards).
const MCNK_POS_Z_OFFSET: usize = 0x70;
/// Size of one `MCLY` layer entry: four `u32` values.
const MCLY_ENTRY_LEN: usize = 16;
/// `MCLY` flag: the layer has an alpha map in `MCAL`.
const MCLY_USE_ALPHA: u32 = 0x100;
/// `MCLY` flag: the alpha map is RLE-compressed.
const MCLY_COMPRESSED_ALPHA: u32 = 0x200;

/// Vertices of one chunk: a 9 x 9 outer grid interleaved with an 8 x 8 inner grid.
const VERTEX_COUNT: usize = 145;
/// Bytes of an `MCVT` height table (145 `f32`).
const MCVT_LEN: usize = VERTEX_COUNT * 4;
/// Bytes of an `MCNR` normal table (145 signed triples).
const MCNR_LEN: usize = VERTEX_COUNT * 3;
/// Bytes of an `MCCV` colour table (145 BGRA quadruples).
const MCCV_LEN: usize = VERTEX_COUNT * 4;

/// One texture layer of an `MCNK` chunk in `_tex0.adt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tex0Layer {
    /// Index into [`Tex0Adt::mdid`] of the layer's diffuse texture.
    pub texture_index: u32,
    /// The 64 x 64 raw alpha weights in row-major order, `0` to `255`. `None` for the base layer of a chunk, which is
    /// opaque and carries no alpha map.
    pub alpha: Option<Vec<u8>>,
}

/// The texture layers of one `_tex0.adt` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tex0Adt {
    /// Diffuse texture `FileDataIDs` from `MDID`. A zero entry is an empty slot.
    pub mdid: Vec<u32>,
    /// The 256 chunks' layer lists in row-major order (`chunk_y * 16 + chunk_x`). A chunk may have no layers.
    pub chunks: Vec<Vec<Tex0Layer>>,
}

/// The per-chunk shading of a root `.adt`: directional light from `MCNR` and the tint from `MCCV`.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkShading {
    /// 64 x 64 directional factor in row-major order, from the normals (or the flat factor when `MCNR` is absent).
    pub directional: Vec<f32>,
    /// 64 x 64 RGB tint multiplier in row-major order, from `MCCV` divided by 127 (or `1.0` when `MCCV` is absent).
    pub vertex_color: Vec<[f32; 3]>,
}

/// A chunk header read by [`ChunkWalk`]: the readable four-byte ID and the payload.
type ChunkItem<'a> = ([u8; 4], &'a [u8]);

/// Lazily walks the IFF-style chunks of one buffer, in file order.
///
/// Each item is `(readable id, payload)`. A malformed header or a payload past the end yields one error, after which the
/// walk ends. Chunk IDs are stored reversed on disk and are returned in readable order.
#[derive(Debug, Clone)]
pub(crate) struct ChunkWalk<'a> {
    /// The buffer being walked.
    data: &'a [u8],
    /// Offset of the next chunk header.
    position: usize,
    /// Set after an error or at the end, so the walk stops.
    finished: bool,
}

impl<'a> ChunkWalk<'a> {
    /// Starts a walk at the beginning of `data`.
    ///
    /// # Arguments
    ///
    /// * `data` - The buffer to walk: a whole file, or the payload of a chunk.
    ///
    /// # Returns
    ///
    /// A walk that has not yet read any chunk.
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            position: 0,
            finished: false,
        }
    }
}

impl<'a> Iterator for ChunkWalk<'a> {
    type Item = Result<ChunkItem<'a>>;

    /// Reads the next chunk.
    ///
    /// # Returns
    ///
    /// `None` at the end of the buffer, `Some(Ok((id, payload)))` for a chunk, or `Some(Err(..))` once for a malformed
    /// chunk, after which every call returns `None`.
    ///
    /// # Errors
    ///
    /// Yields [`WowReadError::Format`] when a header is truncated or a payload runs past the end of the buffer.
    fn next(&mut self) -> Option<Self::Item> {
        if self.finished || self.position >= self.data.len() {
            return None;
        }
        let position = self.position;
        let Some(header) = self.data.get(position..position + 8) else {
            self.finished = true;
            return Some(Err(format_error("chunk header is truncated")));
        };
        let size = usize::try_from(u32::from_le_bytes([
            header[4], header[5], header[6], header[7],
        ]))
        .unwrap_or(usize::MAX);
        let start = position + 8;
        let Some(end) = start
            .checked_add(size)
            .filter(|end| *end <= self.data.len())
        else {
            self.finished = true;
            return Some(Err(format_error("chunk runs past the end of the buffer")));
        };
        self.position = end;
        Some(Ok((
            [header[3], header[2], header[1], header[0]],
            &self.data[start..end],
        )))
    }
}

/// Reads `N` bytes at `at`, failing with a format error when the buffer is too short.
///
/// # Arguments
///
/// * `data` - The buffer to read from.
/// * `at` - Offset of the first byte.
///
/// # Returns
///
/// The `N` bytes.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when fewer than `N` bytes are available at `at`.
fn read_bytes<const N: usize>(data: &[u8], at: usize) -> Result<[u8; N]> {
    data.get(at..at + N)
        .and_then(|bytes| <[u8; N]>::try_from(bytes).ok())
        .ok_or_else(|| {
            format_error(format!(
                "need {N} bytes at offset {at}, have {}",
                data.len()
            ))
        })
}

/// Reads a little-endian `u32` at `at`.
///
/// # Arguments
///
/// * `data` - The buffer to read from.
/// * `at` - Offset of the first byte.
///
/// # Returns
///
/// The value.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when fewer than four bytes are available at `at`.
fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(read_bytes::<4>(data, at)?))
}

/// Reads a little-endian `f32` at `at`.
///
/// # Arguments
///
/// * `data` - The buffer to read from.
/// * `at` - Offset of the first byte.
///
/// # Returns
///
/// The value.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when fewer than four bytes are available at `at`.
fn f32_at(data: &[u8], at: usize) -> Result<f32> {
    Ok(f32::from_le_bytes(read_bytes::<4>(data, at)?))
}

/// Checks that an `MCNK` payload holds its full 128-byte header.
///
/// # Arguments
///
/// * `payload` - The `MCNK` payload.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the payload is shorter than the header.
fn check_mcnk_header(payload: &[u8]) -> Result<()> {
    if payload.len() < MCNK_HEADER_LEN {
        return Err(format_error(format!(
            "root MCNK payload is {} bytes, expected at least {MCNK_HEADER_LEN}",
            payload.len()
        )));
    }
    Ok(())
}

/// Reads the `MDID` table of a `_tex0.adt`.
///
/// # Arguments
///
/// * `payload` - The `MDID` payload.
///
/// # Returns
///
/// The `FileDataIDs` in file order.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the payload length is not a multiple of four.
fn parse_mdid(payload: &[u8]) -> Result<Vec<u32>> {
    if payload.len() % 4 != 0 {
        return Err(format_error(format!(
            "MDID chunk length {} is not a multiple of 4",
            payload.len()
        )));
    }
    Ok(payload
        .chunks_exact(4)
        .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        .collect())
}

/// Returns the diffuse `FileDataIDs` of a `_tex0.adt`, without parsing the layers.
///
/// Only the first `MDID` chunk is read, as the Python reader does.
///
/// # Arguments
///
/// * `data` - The complete `_tex0.adt` file.
///
/// # Returns
///
/// The `MDID` table, or an empty list when the file has no `MDID` chunk.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the chunk framing is malformed before the first `MDID`, or when that `MDID`
/// length is not a multiple of four.
pub fn extract_mdid(data: &[u8]) -> Result<Vec<u32>> {
    for chunk in ChunkWalk::new(data) {
        let (id, payload) = chunk?;
        if &id == b"MDID" {
            return parse_mdid(payload);
        }
    }
    Ok(Vec::new())
}

/// Decodes one `MCAL` alpha map into 64 x 64 raw weights.
///
/// Three layouts are read: an RLE-compressed map (flag `0x200`), an uncompressed 8-bit map (4096 bytes, read up to the
/// next alpha layer's offset), and a 4-bit packed map (2048 bytes, expanded to `0`, `17`, ..., `255` with the low nibble
/// first). A short uncompressed map is padded with zeros.
///
/// # Arguments
///
/// * `payload` - The payload of the chunk's `MCAL` sub-chunk.
/// * `offset` - Byte offset of this layer's map inside `payload`.
/// * `flags` - The layer's `MCLY` flags.
/// * `next_offset` - Offset where the next alpha layer starts, or `None` to read to the end of `payload`. Used only by
///   the uncompressed layouts.
///
/// # Returns
///
/// The 4096 raw alpha weights in row-major order.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when `offset` is past the end of `payload`.
pub fn decode_mcal_layer(
    payload: &[u8],
    offset: usize,
    flags: u32,
    next_offset: Option<usize>,
) -> Result<Vec<u8>> {
    if offset > payload.len() {
        return Err(format_error(format!(
            "MCAL offset {offset} is out of range for {} bytes",
            payload.len()
        )));
    }

    if flags & MCLY_COMPRESSED_ALPHA != 0 {
        let mut out: Vec<u8> = Vec::with_capacity(ALPHA_BYTES);
        let mut pos = offset;
        let limit = payload.len();
        while out.len() < ALPHA_BYTES && pos < limit {
            let control = payload[pos];
            pos += 1;
            let count = usize::from(control & 0x7F);
            if count == 0 {
                break;
            }
            if control & 0x80 != 0 {
                if pos >= limit {
                    break;
                }
                let value = payload[pos];
                pos += 1;
                let take = count.min(ALPHA_BYTES - out.len());
                out.extend(std::iter::repeat_n(value, take));
            } else {
                let take = count.min(limit - pos).min(ALPHA_BYTES - out.len());
                out.extend_from_slice(&payload[pos..pos + take]);
                pos += take;
            }
        }
        out.resize(ALPHA_BYTES, 0);
        return Ok(out);
    }

    let end = match next_offset {
        None => payload.len(),
        Some(next) => payload.len().min(offset.max(next)),
    };
    let available = &payload[offset..end];
    if available.len() >= ALPHA_BYTES {
        Ok(available[..ALPHA_BYTES].to_vec())
    } else if available.len() == ALPHA_BYTES / 2 {
        let mut unpacked = vec![0u8; ALPHA_BYTES];
        for (index, packed) in available.iter().enumerate() {
            unpacked[index * 2] = (packed & 0x0F) * 17;
            unpacked[index * 2 + 1] = ((packed >> 4) & 0x0F) * 17;
        }
        Ok(unpacked)
    } else {
        let mut padded = available.to_vec();
        padded.resize(ALPHA_BYTES, 0);
        Ok(padded)
    }
}

/// Reads the layers of one `_tex0.adt` `MCNK` chunk.
///
/// The first `MCLY` entry is always the base layer. A later layer is kept only when its flags carry `0x100` and the
/// chunk has an `MCAL`; the others are skipped, as the Python reader does.
///
/// # Arguments
///
/// * `payload` - The `MCNK` payload.
///
/// # Returns
///
/// The chunk's layers in `MCLY` order.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the sub-chunk framing is malformed or an alpha offset is out of range.
fn parse_tex0_chunk(payload: &[u8]) -> Result<Vec<Tex0Layer>> {
    let mut raw: Vec<(u32, u32, u32)> = Vec::new();
    let mut mcal: Option<&[u8]> = None;
    for sub in ChunkWalk::new(payload) {
        let (id, sub_payload) = sub?;
        if &id == b"MCLY" {
            for entry in sub_payload.chunks_exact(MCLY_ENTRY_LEN) {
                let texture_index = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
                let flags = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
                let mcal_offset = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
                raw.push((texture_index, flags, mcal_offset));
            }
        } else if &id == b"MCAL" {
            mcal = Some(sub_payload);
        }
    }

    let mut layers = Vec::with_capacity(raw.len());
    for (index, (texture_index, flags, mcal_offset)) in raw.iter().copied().enumerate() {
        if index == 0 {
            layers.push(Tex0Layer {
                texture_index,
                alpha: None,
            });
            continue;
        }
        if flags & MCLY_USE_ALPHA == 0 {
            continue;
        }
        let Some(buffer) = mcal else {
            continue;
        };
        let next_offset = raw[index + 1..]
            .iter()
            .find(|(_, next_flags, _)| next_flags & MCLY_USE_ALPHA != 0)
            .map_or(buffer.len(), |(_, _, next_mcal)| {
                usize::try_from(*next_mcal).unwrap_or(usize::MAX)
            });
        let alpha = decode_mcal_layer(
            buffer,
            usize::try_from(mcal_offset).unwrap_or(usize::MAX),
            flags,
            Some(next_offset),
        )?;
        layers.push(Tex0Layer {
            texture_index,
            alpha: Some(alpha),
        });
    }
    Ok(layers)
}

/// Parses the `MDID` table and the 256 `MCNK` texture layers of a `_tex0.adt`.
///
/// Every `MDID` chunk is checked; the last one read sets the table, as the Python reader does.
///
/// # Arguments
///
/// * `data` - The complete `_tex0.adt` file.
///
/// # Returns
///
/// The parsed file, with one layer list per chunk.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the framing is malformed, an `MDID` length is not a multiple of four, an alpha
/// offset is out of range, or the file does not hold exactly 256 `MCNK` chunks.
pub fn parse_tex0_adt(data: &[u8]) -> Result<Tex0Adt> {
    let mut mdid = Vec::new();
    let mut chunks: Vec<Vec<Tex0Layer>> = Vec::new();
    for chunk in ChunkWalk::new(data) {
        let (id, payload) = chunk?;
        if &id == b"MDID" {
            mdid = parse_mdid(payload)?;
        } else if &id == b"MCNK" {
            chunks.push(parse_tex0_chunk(payload)?);
        }
    }
    if chunks.len() != CHUNK_COUNT {
        return Err(format_error(format!(
            "_tex0.adt has {} MCNK chunks, expected {CHUNK_COUNT}",
            chunks.len()
        )));
    }
    Ok(Tex0Adt { mdid, chunks })
}

/// Returns the sun direction in `WoW` `MCNR` space (north, west, up), normalised.
///
/// The sun comes from the north-west and above: the raw vector `(0.45, 0.45, 0.77)` normalised in `f32`.
///
/// # Returns
///
/// The unit direction as `[north, west, up]`.
fn sun_direction() -> [f32; 3] {
    let raw = [0.45_f32, 0.45_f32, 0.77_f32];
    let norm = (raw[0] * raw[0] + raw[1] * raw[1] + raw[2] * raw[2]).sqrt();
    [raw[0] / norm, raw[1] / norm, raw[2] / norm]
}

/// Returns the directional factor of a chunk whose normals are missing: the factor of a flat surface facing up.
///
/// # Returns
///
/// `0.58 + 0.42 * sun_up`, computed in `f32`.
fn flat_directional() -> f32 {
    0.58_f32 + 0.42_f32 * sun_direction()[2]
}

/// Computes the directional factor of one chunk from its 145 `MCNR` normals.
///
/// Each normal is normalised (a zero normal becomes straight up), dotted with the sun direction, clamped to `0..=1`, and
/// mapped to `0.58 + 0.42 * dot`. The 145 vertex values are then interpolated to 64 x 64.
///
/// # Arguments
///
/// * `normals` - The 435 bytes of the `MCNR` table: 145 signed triples.
///
/// # Returns
///
/// The 64 x 64 directional factors in row-major order.
fn directional_from_normals(normals: &[u8]) -> Vec<f32> {
    let sun = sun_direction();
    let mut vertex = [0f32; VERTEX_COUNT];
    for (index, value) in vertex.iter_mut().enumerate() {
        let at = index * 3;
        let n = [
            f32::from(i8::from_le_bytes([normals[at]])),
            f32::from(i8::from_le_bytes([normals[at + 1]])),
            f32::from(i8::from_le_bytes([normals[at + 2]])),
        ];
        let norm = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        let safe = norm.max(1e-6_f32);
        let unit = if norm > 1e-6_f32 {
            [n[0] / safe, n[1] / safe, n[2] / safe]
        } else {
            [0.0, 0.0, 1.0]
        };
        let dot = (unit[0] * sun[0] + unit[1] * sun[1] + unit[2] * sun[2]).clamp(0.0, 1.0);
        *value = 0.58_f32 + 0.42_f32 * dot;
    }
    interpolate_145_to_64(&vertex)
}

/// Computes the tint of one chunk from its 145 `MCCV` colours.
///
/// Each BGRA colour is read as RGB and divided by `127`. The three channels are interpolated to 64 x 64.
///
/// # Arguments
///
/// * `colours` - The 580 bytes of the `MCCV` table: 145 BGRA quadruples.
///
/// # Returns
///
/// The 64 x 64 RGB tints in row-major order.
fn vertex_colour_from_bgra(colours: &[u8]) -> Vec<[f32; 3]> {
    let mut channels = [[0f32; VERTEX_COUNT]; 3];
    for (index, pixel) in colours.chunks_exact(4).take(VERTEX_COUNT).enumerate() {
        channels[0][index] = f32::from(pixel[2]) / 127.0_f32;
        channels[1][index] = f32::from(pixel[1]) / 127.0_f32;
        channels[2][index] = f32::from(pixel[0]) / 127.0_f32;
    }
    let red = interpolate_145_to_64(&channels[0]);
    let green = interpolate_145_to_64(&channels[1]);
    let blue = interpolate_145_to_64(&channels[2]);
    red.iter()
        .zip(&green)
        .zip(&blue)
        .map(|((r, g), b)| [*r, *g, *b])
        .collect()
}

/// Reads the per-chunk shading of a root `.adt`.
///
/// Each `MCNK` chunk yields its directional factor (from `MCNR`, with the flat factor when the table is missing or
/// shorter than 435 bytes) and its tint (from `MCCV`, with `1.0` when the table is missing or shorter than 580 bytes).
/// When a chunk repeats a table, the last valid one wins.
///
/// # Arguments
///
/// * `data` - The complete root `.adt` file.
///
/// # Returns
///
/// The 256 chunks' shading in row-major order.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the framing is malformed, an `MCNK` header is shorter than 128 bytes, or the file
/// does not hold exactly 256 `MCNK` chunks.
pub fn parse_root_shading(data: &[u8]) -> Result<Vec<ChunkShading>> {
    let mut shadings = Vec::with_capacity(CHUNK_COUNT);
    for chunk in ChunkWalk::new(data) {
        let (id, payload) = chunk?;
        if &id != b"MCNK" {
            continue;
        }
        check_mcnk_header(payload)?;
        let mut directional: Option<Vec<f32>> = None;
        let mut vertex_color: Option<Vec<[f32; 3]>> = None;
        for sub in ChunkWalk::new(&payload[MCNK_HEADER_LEN..]) {
            let (sub_id, sub_payload) = sub?;
            if &sub_id == b"MCNR" && sub_payload.len() >= MCNR_LEN {
                directional = Some(directional_from_normals(&sub_payload[..MCNR_LEN]));
            } else if &sub_id == b"MCCV" && sub_payload.len() >= MCCV_LEN {
                vertex_color = Some(vertex_colour_from_bgra(&sub_payload[..MCCV_LEN]));
            }
        }
        shadings.push(ChunkShading {
            directional: directional
                .unwrap_or_else(|| vec![flat_directional(); CHUNK_PX * CHUNK_PX]),
            vertex_color: vertex_color.unwrap_or_else(|| vec![[1.0; 3]; CHUNK_PX * CHUNK_PX]),
        });
    }
    if shadings.len() != CHUNK_COUNT {
        return Err(format_error(format!(
            "root .adt has {} MCNK chunks, expected {CHUNK_COUNT}",
            shadings.len()
        )));
    }
    Ok(shadings)
}

/// Interpolates the 145 vertices of a chunk onto its 64 x 64 grid.
///
/// The vertices form a 17 x 17 lattice: outer vertices sit on even rows and columns, inner vertices on odd ones. The
/// lattice gaps are filled with the mean of their two neighbours, then each of the 64 x 64 samples is bilinearly
/// interpolated from the four nearest lattice points.
///
/// # Arguments
///
/// * `values` - The 145 vertex values: rows of 9 outer and 8 inner vertices, alternating.
///
/// # Returns
///
/// The 4096 sampled values in row-major order.
#[must_use]
pub fn interpolate_145_to_64(values: &[f32; VERTEX_COUNT]) -> Vec<f32> {
    let mut grid = [[0f32; 17]; 17];
    for row in 0..9 {
        for col in 0..9 {
            grid[row * 2][col * 2] = values[row * 17 + col];
        }
    }
    for row in 0..8 {
        for col in 0..8 {
            grid[row * 2 + 1][col * 2 + 1] = values[row * 17 + 9 + col];
        }
    }
    for row in (0..17).step_by(2) {
        for col in 0..8 {
            grid[row][col * 2 + 1] = 0.5_f32 * (grid[row][col * 2] + grid[row][col * 2 + 2]);
        }
    }
    for row in 0..8 {
        for col in 0..9 {
            grid[row * 2 + 1][col * 2] =
                0.5_f32 * (grid[row * 2][col * 2] + grid[row * 2 + 2][col * 2]);
        }
    }

    let mut out = vec![0f32; CHUNK_PX * CHUNK_PX];
    let step = CHUNK_PX / 16;
    let scale = 16.0_f32 / f32::from(u16::try_from(CHUNK_PX).unwrap_or(64));
    for y in 0..CHUNK_PX {
        let iy0 = y / step;
        let iy1 = iy0 + 1;
        let fy = (f32::from(u16::try_from(y % step).unwrap_or(0)) + 0.5_f32) * scale;
        for x in 0..CHUNK_PX {
            let ix0 = x / step;
            let ix1 = ix0 + 1;
            let fx = (f32::from(u16::try_from(x % step).unwrap_or(0)) + 0.5_f32) * scale;
            let top = grid[iy0][ix0] * (1.0 - fx) + grid[iy0][ix1] * fx;
            let bottom = grid[iy1][ix0] * (1.0 - fx) + grid[iy1][ix1] * fx;
            out[y * CHUNK_PX + x] = top * (1.0 - fy) + bottom * fy;
        }
    }
    out
}

/// Reads the 1024 x 1024 height map of a root `.adt`, in yards, row-major.
///
/// Each chunk's heights are its base altitude plus the first valid `MCVT` table, interpolated to 64 x 64. A chunk without
/// a valid `MCVT` is flat at its base altitude.
///
/// # Arguments
///
/// * `data` - The complete root `.adt` file.
///
/// # Returns
///
/// The 1024 * 1024 heights, row-major.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the framing is malformed, an `MCNK` header is shorter than 128 bytes, or the file
/// does not hold exactly 256 `MCNK` chunks.
pub fn parse_root_heights(data: &[u8]) -> Result<Vec<f32>> {
    let mut heights = vec![0f32; HD_ADT_SIZE * HD_ADT_SIZE];
    let mut chunk_index = 0usize;
    for chunk in ChunkWalk::new(data) {
        let (id, payload) = chunk?;
        if &id != b"MCNK" {
            continue;
        }
        check_mcnk_header(payload)?;
        if chunk_index >= CHUNK_COUNT {
            chunk_index += 1;
            continue;
        }
        let base_z = f32_at(payload, MCNK_POS_Z_OFFSET)?;
        let mut chunk_heights: Option<Vec<f32>> = None;
        for sub in ChunkWalk::new(&payload[MCNK_HEADER_LEN..]) {
            let (sub_id, sub_payload) = sub?;
            if &sub_id == b"MCVT" && sub_payload.len() >= MCVT_LEN {
                let mut absolute = [0f32; VERTEX_COUNT];
                for (index, value) in absolute.iter_mut().enumerate() {
                    *value = base_z + f32_at(sub_payload, index * 4)?;
                }
                chunk_heights = Some(interpolate_145_to_64(&absolute));
                break;
            }
        }
        let chunk_heights = chunk_heights.unwrap_or_else(|| vec![base_z; CHUNK_PX * CHUNK_PX]);
        place_chunk(
            heights.as_mut_slice(),
            chunk_index,
            chunk_heights.as_slice(),
        );
        chunk_index += 1;
    }
    if chunk_index != CHUNK_COUNT {
        return Err(format_error(format!(
            "root .adt has {chunk_index} MCNK chunks, expected {CHUNK_COUNT}"
        )));
    }
    Ok(heights)
}

/// Copies one chunk's 64 x 64 values into its place in a 1024 x 1024 map.
///
/// # Arguments
///
/// * `map` - The 1024 x 1024 row-major map to write into.
/// * `chunk_index` - Row-major chunk index (`chunk_y * 16 + chunk_x`).
/// * `values` - The chunk's 4096 values, row-major.
fn place_chunk<T: Copy>(map: &mut [T], chunk_index: usize, values: &[T]) {
    let chunk_y = chunk_index / CHUNKS_PER_SIDE;
    let chunk_x = chunk_index % CHUNKS_PER_SIDE;
    let (y0, x0) = (chunk_y * CHUNK_PX, chunk_x * CHUNK_PX);
    for y in 0..CHUNK_PX {
        let row = (y0 + y) * HD_ADT_SIZE + x0;
        map[row..row + CHUNK_PX].copy_from_slice(&values[y * CHUNK_PX..(y + 1) * CHUNK_PX]);
    }
}

/// Reads the 1024 x 1024 hole mask of a root `.adt`, row-major: `true` marks a pixel inside a terrain hole.
///
/// A chunk with the high-resolution flag (`0x10000`) has an 8 x 8 mask in the `u64` at `0x14`, each bit covering 8 x 8
/// pixels. Otherwise the chunk has a 4 x 4 mask in the `u16` at `0x3C`, each bit covering 16 x 16 pixels. Bits are read
/// least significant first, row by row.
///
/// # Arguments
///
/// * `data` - The complete root `.adt` file.
///
/// # Returns
///
/// The 1024 * 1024 mask, row-major.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the framing is malformed, an `MCNK` header is shorter than 128 bytes, or the file
/// does not hold exactly 256 `MCNK` chunks.
pub fn parse_root_holes(data: &[u8]) -> Result<Vec<bool>> {
    let mut holes = vec![false; HD_ADT_SIZE * HD_ADT_SIZE];
    let mut chunk_index = 0usize;
    for chunk in ChunkWalk::new(data) {
        let (id, payload) = chunk?;
        if &id != b"MCNK" {
            continue;
        }
        check_mcnk_header(payload)?;
        if chunk_index >= CHUNK_COUNT {
            chunk_index += 1;
            continue;
        }
        let flags = u32_at(payload, MCNK_FLAGS_OFFSET)?;
        let (offset, byte_count, grid_side, scale) = if flags & MCNK_FLAG_HIGH_RES_HOLES != 0 {
            (MCNK_HOLES_HIGH_RES_OFFSET, 8usize, 8usize, 8usize)
        } else {
            (MCNK_HOLES_LOW_RES_OFFSET, 2usize, 4usize, 16usize)
        };
        let raw = payload.get(offset..offset + byte_count).ok_or_else(|| {
            format_error(format!("MCNK hole bits are truncated at offset {offset}"))
        })?;
        if raw.iter().any(|byte| *byte != 0) {
            let mut chunk_mask = vec![false; CHUNK_PX * CHUNK_PX];
            for y in 0..CHUNK_PX {
                for x in 0..CHUNK_PX {
                    let bit = (y / scale) * grid_side + x / scale;
                    chunk_mask[y * CHUNK_PX + x] = (raw[bit / 8] >> (bit % 8)) & 1 == 1;
                }
            }
            place_chunk(holes.as_mut_slice(), chunk_index, chunk_mask.as_slice());
        }
        chunk_index += 1;
    }
    if chunk_index != CHUNK_COUNT {
        return Err(format_error(format!(
            "root .adt has {chunk_index} MCNK chunks, expected {CHUNK_COUNT}"
        )));
    }
    Ok(holes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(id: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&[id[3], id[2], id[1], id[0]]);
        out.extend_from_slice(&u32::try_from(payload.len()).expect("u32").to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn root_mcnk(flags: u32, holes_low: u16, holes_high: u64, pos_z: f32, subs: &[u8]) -> Vec<u8> {
        let mut header = vec![0u8; MCNK_HEADER_LEN];
        header[MCNK_FLAGS_OFFSET..MCNK_FLAGS_OFFSET + 4].copy_from_slice(&flags.to_le_bytes());
        header[MCNK_HOLES_HIGH_RES_OFFSET..MCNK_HOLES_HIGH_RES_OFFSET + 8]
            .copy_from_slice(&holes_high.to_le_bytes());
        header[MCNK_HOLES_LOW_RES_OFFSET..MCNK_HOLES_LOW_RES_OFFSET + 2]
            .copy_from_slice(&holes_low.to_le_bytes());
        header[MCNK_POS_Z_OFFSET..MCNK_POS_Z_OFFSET + 4].copy_from_slice(&pos_z.to_le_bytes());
        header.extend_from_slice(subs);
        chunk(*b"MCNK", &header)
    }

    fn mcly_entry(tex_idx: u32, flags: u32, mcal_off: u32) -> [u8; MCLY_ENTRY_LEN] {
        let mut out = [0u8; MCLY_ENTRY_LEN];
        out[0..4].copy_from_slice(&tex_idx.to_le_bytes());
        out[4..8].copy_from_slice(&flags.to_le_bytes());
        out[8..12].copy_from_slice(&mcal_off.to_le_bytes());
        out
    }

    #[test]
    fn extract_mdid_reads_first_table_and_rejects_bad_lengths() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&100u32.to_le_bytes());
        payload.extend_from_slice(&200u32.to_le_bytes());
        let mut file = chunk(*b"MDID", &payload);
        file.extend_from_slice(&chunk(*b"MDID", &999u32.to_le_bytes()));
        assert_eq!(extract_mdid(&file).expect("mdid"), vec![100, 200]);
        assert!(
            extract_mdid(&chunk(*b"MVER", &[1, 0, 0, 0]))
                .expect("empty")
                .is_empty()
        );
        assert!(extract_mdid(&chunk(*b"MDID", &[1, 2, 3])).is_err());
        assert!(extract_mdid(&[1, 2, 3]).is_err());
        assert!(extract_mdid(&chunk(*b"MDID", &[1])[..9]).is_err());
    }

    #[test]
    fn decode_mcal_layer_covers_rle_8bit_4bit_short_and_bounds() {
        assert!(decode_mcal_layer(&[0; 4], 5, 0, None).is_err());

        // RLE: 2 filled with 0xAA, 2 literal [0x11, 0x22], stop marker 0x00.
        let rle = [0x82, 0xAA, 0x02, 0x11, 0x22, 0x00];
        let decoded = decode_mcal_layer(&rle, 0, MCLY_COMPRESSED_ALPHA, None).expect("rle");
        assert_eq!(decoded.len(), ALPHA_BYTES);
        assert_eq!(&decoded[..6], &[0xAA, 0xAA, 0x11, 0x22, 0, 0]);

        // Uncompressed RLE with truncated fill value stops cleanly and pads zeros.
        let rle_trunc = [0x83];
        assert_eq!(
            decode_mcal_layer(&rle_trunc, 0, MCLY_COMPRESSED_ALPHA, None).expect("trunc"),
            vec![0u8; ALPHA_BYTES]
        );

        // 8-bit uncompressed (4096 bytes).
        let raw8 = vec![0x55u8; ALPHA_BYTES + 10];
        let dec8 = decode_mcal_layer(&raw8, 0, MCLY_USE_ALPHA, Some(ALPHA_BYTES)).expect("raw8");
        assert!(dec8.iter().all(|b| *b == 0x55));

        // 4-bit packed (2048 bytes): low nibble 0x2 -> 34, high nibble 0xF -> 255.
        let raw4 = vec![0xF2u8; ALPHA_BYTES / 2];
        let dec4 = decode_mcal_layer(&raw4, 0, MCLY_USE_ALPHA, None).expect("raw4");
        assert_eq!(&dec4[..4], &[34, 255, 34, 255]);

        // Short uncompressed map pads with zeros.
        let short = decode_mcal_layer(&[9, 8, 7], 0, MCLY_USE_ALPHA, None).expect("short");
        assert_eq!(&short[..5], &[9, 8, 7, 0, 0]);
    }

    #[test]
    fn parse_tex0_adt_handles_layers_and_rejects_wrong_chunk_count() {
        let mut mcly = Vec::new();
        mcly.extend_from_slice(&mcly_entry(10, 0, 0));
        mcly.extend_from_slice(&mcly_entry(11, 0, 0));
        mcly.extend_from_slice(&mcly_entry(12, MCLY_USE_ALPHA | MCLY_COMPRESSED_ALPHA, 0));
        mcly.extend_from_slice(&mcly_entry(13, MCLY_USE_ALPHA, 4));
        let mut mcal = vec![0x82, 0xCC, 0x00, 0x00];
        mcal.extend_from_slice(&vec![0x77u8; ALPHA_BYTES]);
        let mut first_mcnk = chunk(*b"MCLY", &mcly);
        first_mcnk.extend_from_slice(&chunk(*b"MCAL", &mcal));

        let mut file = chunk(*b"MDID", &[1, 0, 0, 0, 2, 0, 0, 0]);
        file.extend_from_slice(&chunk(*b"MCNK", &first_mcnk));
        let no_mcal = chunk(
            *b"MCLY",
            &[mcly_entry(1, 0, 0), mcly_entry(2, MCLY_USE_ALPHA, 0)].concat(),
        );
        file.extend_from_slice(&chunk(*b"MCNK", &no_mcal));
        for _ in 2..CHUNK_COUNT {
            file.extend_from_slice(&chunk(*b"MCNK", &[]));
        }
        let parsed = parse_tex0_adt(&file).expect("tex0");
        assert_eq!(parsed.mdid, vec![1, 2]);
        assert_eq!(parsed.chunks.len(), CHUNK_COUNT);
        assert_eq!(parsed.chunks[0].len(), 3);
        assert!(parsed.chunks[0][0].alpha.is_none());
        assert_eq!(parsed.chunks[0][1].alpha.as_ref().expect("a1")[0], 0xCC);
        assert_eq!(parsed.chunks[0][2].alpha.as_ref().expect("a2")[0], 0x77);
        assert_eq!(parsed.chunks[1].len(), 1);

        assert!(parse_tex0_adt(&chunk(*b"MCNK", &[])).is_err());
    }

    #[test]
    fn parse_root_shading_heights_and_holes_match_contracts() {
        // Chunk 0 carries MCNR (zero + upward normals), MCCV, MCVT, and high-res hole bit 0.
        let mut mcnr = vec![0u8; MCNR_LEN];
        mcnr[3] = 0;
        mcnr[4] = 0;
        mcnr[5] = 127;
        let mut mccv = Vec::with_capacity(MCCV_LEN);
        for _ in 0..VERTEX_COUNT {
            mccv.extend_from_slice(&[127, 63, 254, 255]);
        }
        let mut mcvt = Vec::with_capacity(MCVT_LEN);
        for i in 0..VERTEX_COUNT {
            mcvt.extend_from_slice(&(f32::from(u8::try_from(i).expect("u8")) * 0.1).to_le_bytes());
        }
        let mut subs0 = chunk(*b"MCNR", &mcnr);
        subs0.extend_from_slice(&chunk(*b"MCCV", &mccv));
        subs0.extend_from_slice(&chunk(*b"MCVT", &mcvt));

        let mut file = chunk(*b"MVER", &18u32.to_le_bytes());
        file.extend_from_slice(&root_mcnk(MCNK_FLAG_HIGH_RES_HOLES, 0, 1, 10.0, &subs0));
        file.extend_from_slice(&root_mcnk(0, 1, 0, -5.0, &[]));
        for _ in 2..CHUNK_COUNT {
            file.extend_from_slice(&root_mcnk(0, 0, 0, 0.0, &[]));
        }

        let shading = parse_root_shading(&file).expect("shading");
        assert_eq!(shading.len(), CHUNK_COUNT);
        assert!(shading[0].directional[0] > 0.58);
        assert!((shading[0].vertex_color[0][0] - 2.0).abs() < 1e-4);
        assert!((shading[1].vertex_color[0][0] - 1.0).abs() < 1e-6);

        let heights = parse_root_heights(&file).expect("heights");
        assert_eq!(heights.len(), HD_ADT_SIZE * HD_ADT_SIZE);
        assert!(heights[0] >= 10.0);
        assert!((heights[CHUNK_PX] - (-5.0)).abs() < 1e-5);

        let holes = parse_root_holes(&file).expect("holes");
        assert!(holes[0]);
        assert!(!holes[8]);
        assert!(holes[CHUNK_PX]);
        assert!(!holes[CHUNK_PX + 16]);

        assert!(parse_root_shading(&root_mcnk(0, 0, 0, 0.0, &[])).is_err());
        assert!(parse_root_heights(&root_mcnk(0, 0, 0, 0.0, &[])).is_err());
        assert!(parse_root_holes(&root_mcnk(0, 0, 0, 0.0, &[])).is_err());
        assert!(parse_root_shading(&chunk(*b"MCNK", &[0u8; 4])).is_err());

        // Extra MCNK past CHUNK_COUNT fails count check across all three parsers.
        let mut too_many = file;
        too_many.extend_from_slice(&root_mcnk(0, 0, 0, 0.0, &[]));
        assert!(parse_root_heights(&too_many).is_err());
        assert!(parse_root_holes(&too_many).is_err());
    }
}
