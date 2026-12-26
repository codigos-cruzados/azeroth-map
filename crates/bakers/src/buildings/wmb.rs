//! Pure `WMB2` v2 and v3 tile encoders for building meshes.
//!
//! Holds the `CellChunk` container and both `WMB2` encoders with zero dependency on `wowread` so the pure `bakers`
//! crate can compile and test them independently of CASC/WMO/M2 readers.

use std::collections::HashMap;

use super::{
    WMB_BATCH_LEN, WMB_HEADER_LEN, WMB_MAGIC, WMB_V3_EXT_HEADER_LEN, WMB_V3_FLAG_KTX2, WMB_VERSION,
    WMB_VERSION_V3, WMB_VERTEX_STRIDE,
};
use crate::error::EncodeError;
use crate::meshopt::{
    decode_index_buffer, decode_vertex_buffer, encode_index_buffer, encode_vertex_buffer,
};

/// The unit-triangle normal used for zero-area and non-finite faces.
const UP_NORMAL: [f64; 3] = [0.0, 0.0, 1.0];

/// Triangles of one world ADT, ready to be encoded in its `WMB2` tile.
#[derive(Debug, Clone, PartialEq)]
pub struct CellChunk {
    /// World column of the ADT.
    pub wx: i32,
    /// World row of the ADT.
    pub wy: i32,
    /// Corner positions `[x_norm, y_norm, z_yards]`, three per triangle.
    pub positions: Vec<[f32; 3]>,
    /// Corner texture coordinates, three per triangle.
    pub uvs: Vec<[f32; 2]>,
    /// Corner normals, three per triangle (the flat face normal repeated).
    pub normals: Vec<[f32; 3]>,
    /// Corner colours, three per triangle.
    pub colors: Vec<[u8; 3]>,
    /// Texture `FileDataID` of each triangle.
    pub fdids: Vec<u32>,
}

impl CellChunk {
    /// Number of triangles in the chunk.
    ///
    /// # Returns
    ///
    /// The count of per-triangle entries.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.fdids.len()
    }
}

/// Normalizes a normal in `f64`, or returns `(0, 0, 1)` when its length is not usable.
///
/// # Arguments
///
/// * `normal` - The stored normal.
///
/// # Returns
///
/// The unit normal.
fn unit_normal(normal: [f32; 3]) -> [f64; 3] {
    let n = [
        f64::from(normal[0]),
        f64::from(normal[1]),
        f64::from(normal[2]),
    ];
    let length = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
    if length > 1e-8 && length.is_finite() {
        [n[0] / length, n[1] / length, n[2] / length]
    } else {
        UP_NORMAL
    }
}

/// Packs one unit component as `round(value * 127)` clipped to `[-127, 127]`.
///
/// # Arguments
///
/// * `value` - The unit component.
///
/// # Returns
///
/// The signed byte.
#[allow(
    clippy::cast_possible_truncation,
    reason = "value is clamped to -127.0..=127.0 before casting to i8"
)]
fn packed_component(value: f64) -> i8 {
    (value * 127.0).round_ties_even().clamp(-127.0, 127.0) as i8
}

/// Packs one vertex corner into its canonical 28-byte `WMB2` vertex record.
///
/// # Arguments
///
/// * `position` - `[x_norm, y_norm, z_yards]`.
/// * `uv` - `[u, v]` texture coordinates.
/// * `normal` - Surface normal (normalized to `i8` components).
/// * `color` - Fallback `[r, g, b]` colour.
///
/// # Returns
///
/// The 28-byte little-endian vertex record.
#[allow(
    clippy::cast_sign_loss,
    reason = "two's-complement bit reinterpretation of packed i8 normal component"
)]
fn pack_vertex_record(
    position: [f32; 3],
    uv: [f32; 2],
    normal: [f32; 3],
    color: [u8; 3],
) -> [u8; WMB_VERTEX_STRIDE] {
    let unit = unit_normal(normal);
    let mut record = [0_u8; WMB_VERTEX_STRIDE];
    record[0..4].copy_from_slice(&position[0].to_le_bytes());
    record[4..8].copy_from_slice(&position[1].to_le_bytes());
    record[8..12].copy_from_slice(&position[2].to_le_bytes());
    record[12..16].copy_from_slice(&uv[0].to_le_bytes());
    record[16..20].copy_from_slice(&uv[1].to_le_bytes());
    record[20] = packed_component(unit[0]) as u8;
    record[21] = packed_component(unit[1]) as u8;
    record[22] = packed_component(unit[2]) as u8;
    record[23] = 0;
    record[24] = color[0];
    record[25] = color[1];
    record[26] = color[2];
    record[27] = 0;
    record
}

/// Validates parallel vertex and per-triangle input slices and returns `(vertex_count, tri_count)`.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when lengths disagree or `positions.len()` is not a multiple of 3.
fn validate_wmb_inputs(
    positions: &[[f32; 3]],
    uvs: &[[f32; 2]],
    normals: &[[f32; 3]],
    colors: &[[u8; 3]],
    triangle_fdids: &[u32],
) -> Result<(usize, usize), EncodeError> {
    let vertex_count = positions.len();
    if !vertex_count.is_multiple_of(3) {
        return Err(EncodeError::InvalidInput(format!(
            "expected a vertex count divisible by 3, got {vertex_count}"
        )));
    }
    if uvs.len() != vertex_count || normals.len() != vertex_count || colors.len() != vertex_count {
        return Err(EncodeError::InvalidInput(format!(
            "expected {vertex_count} uvs, normals and colours, got {}, {}, {}",
            uvs.len(),
            normals.len(),
            colors.len()
        )));
    }
    let tri_count = vertex_count / 3;
    if triangle_fdids.len() != tri_count {
        return Err(EncodeError::InvalidInput(format!(
            "expected {tri_count} triangle FileDataIDs, got {}",
            triangle_fdids.len()
        )));
    }
    Ok((vertex_count, tri_count))
}

/// Computes the stable triangle sort order by `triangle_fdids` and groups equal runs into batches.
///
/// # Returns
///
/// `(order, batches)` where each batch is `(fdid, first_tri, end_tri)`.
fn sort_and_batch_triangles(triangle_fdids: &[u32]) -> (Vec<usize>, Vec<(u32, usize, usize)>) {
    let tri_count = triangle_fdids.len();
    let mut order: Vec<usize> = (0..tri_count).collect();
    order.sort_by_key(|&triangle| triangle_fdids[triangle]);

    let mut batches: Vec<(u32, usize, usize)> = Vec::new();
    let mut start = 0_usize;
    for position in 1..=tri_count {
        if position == tri_count || triangle_fdids[order[position]] != triangle_fdids[order[start]]
        {
            batches.push((triangle_fdids[order[start]], start, position));
            start = position;
        }
    }
    (order, batches)
}

/// Converts a `usize` count or byte length to `u32` for the `WMB2` binary header.
fn to_u32(value: usize, label: &str) -> Result<u32, EncodeError> {
    u32::try_from(value)
        .map_err(|_| EncodeError::InvalidInput(format!("{label} ({value}) exceeds u32::MAX")))
}

/// Packs unindexed triangle corners into one `WMB2` v2 tile.
///
/// Triangles are stably sorted by texture `FileDataID`, which makes one batch per run of equal `FileDataID`s. The layout
/// is the header, the batch table and the vertex records. Each record is 28 bytes: five `f32` (`x`, `y`, `z`, `u`,
/// `v`), three `i8` normal components and a pad byte, three `u8` colour components and a pad byte. Normals are
/// normalized in `f64` and stored as `round(n * 127)`, clipped to `[-127, 127]`.
///
/// # Arguments
///
/// * `positions` - Corner positions `[x_norm, y_norm, z_yards]`, three per triangle.
/// * `uvs` - Corner texture coordinates.
/// * `normals` - Corner normals.
/// * `colors` - Corner colours.
/// * `triangle_fdids` - Texture `FileDataID` of each triangle.
///
/// # Returns
///
/// The complete `WMB2` v2 file bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the lengths disagree or the corner count is not a multiple of three.
pub fn encode_wmb(
    positions: &[[f32; 3]],
    uvs: &[[f32; 2]],
    normals: &[[f32; 3]],
    colors: &[[u8; 3]],
    triangle_fdids: &[u32],
) -> Result<Vec<u8>, EncodeError> {
    let (vertex_count, _) = validate_wmb_inputs(positions, uvs, normals, colors, triangle_fdids)?;
    if vertex_count == 0 {
        let mut header = Vec::with_capacity(WMB_HEADER_LEN);
        header.extend_from_slice(&WMB_MAGIC);
        header.extend_from_slice(&WMB_VERSION.to_le_bytes());
        header.extend_from_slice(&0_u32.to_le_bytes());
        header.extend_from_slice(&0_u32.to_le_bytes());
        return Ok(header);
    }

    let (order, batches) = sort_and_batch_triangles(triangle_fdids);
    let batch_count = batches.len();
    let mut out = Vec::with_capacity(
        WMB_HEADER_LEN + batch_count * WMB_BATCH_LEN + vertex_count * WMB_VERTEX_STRIDE,
    );
    out.extend_from_slice(&WMB_MAGIC);
    out.extend_from_slice(&WMB_VERSION.to_le_bytes());
    out.extend_from_slice(&to_u32(vertex_count, "vertexCount")?.to_le_bytes());
    out.extend_from_slice(&to_u32(batch_count, "batchCount")?.to_le_bytes());
    for (fdid, first_tri, end_tri) in &batches {
        out.extend_from_slice(&fdid.to_le_bytes());
        out.extend_from_slice(&to_u32(*first_tri * 3, "firstVertex")?.to_le_bytes());
        out.extend_from_slice(&to_u32((*end_tri - *first_tri) * 3, "vertexCount")?.to_le_bytes());
    }

    for &triangle in &order {
        for corner in 0..3 {
            let index = triangle * 3 + corner;
            let record =
                pack_vertex_record(positions[index], uvs[index], normals[index], colors[index]);
            out.extend_from_slice(&record);
        }
    }
    Ok(out)
}

/// Packs triangle corners into one `WMB2` v3 tile with deduplicated meshopt v0 vertex and v1 index streams.
///
/// Layout:
/// - `0..16`: `"WMB2"`, `u32` version `3`, `u32` deduplicated `vertexCount` (`0` = 16-byte empty tile), `u32` `batchCount`.
/// - `16..32`: `u32` `indexCount` (multiple of 3), `u32` `vertexStreamBytes`, `u32` `indexStreamBytes`, `u32` `flags`
///   (bit 0 = `1` for KTX2 / `0` for WebP, bits 1..31 = `0`).
/// - `32..(32 + batchCount * 12)`: batch table (`u32 textureFdid`, `u32 firstIndex`, `u32 indexCount`).
/// - Followed by the meshopt v0 vertex stream (`28`-byte stride) and meshopt v1 index stream.
///
/// # Arguments
///
/// * `positions` - Corner positions `[x_norm, y_norm, z_yards]`, three per triangle.
/// * `uvs` - Corner texture coordinates.
/// * `normals` - Corner normals.
/// * `colors` - Corner colours.
/// * `triangle_fdids` - Texture `FileDataID` of each triangle (bit 31 = foliage flag).
/// * `use_ktx2` - Sets bit 0 of `flags` (`1` for KTX2 textures, `0` for WebP).
///
/// # Returns
///
/// The complete `WMB2` v3 file bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when slice lengths disagree, corner count is not divisible by 3, or counts
/// overflow `u32`.
pub fn encode_wmb_v3(
    positions: &[[f32; 3]],
    uvs: &[[f32; 2]],
    normals: &[[f32; 3]],
    colors: &[[u8; 3]],
    triangle_fdids: &[u32],
    use_ktx2: bool,
) -> Result<Vec<u8>, EncodeError> {
    let (index_count, _) = validate_wmb_inputs(positions, uvs, normals, colors, triangle_fdids)?;
    let mut records = Vec::with_capacity(index_count * WMB_VERTEX_STRIDE);
    for corner in 0..index_count {
        let record = pack_vertex_record(
            positions[corner],
            uvs[corner],
            normals[corner],
            colors[corner],
        );
        records.extend_from_slice(&record);
    }
    encode_wmb_v3_records(&records, triangle_fdids, use_ktx2)
}

/// Encodes one unindexed triangle soup of 28-byte vertex records into a `WMB2` v3 tile.
///
/// The records are the canonical `WMB2` corners, three consecutive records per triangle. They are deduplicated across
/// the whole soup and the index stream points into the deduplicated table, then both streams go through meshopt. This is
/// the encoder the 4x4 chunk packer uses to merge whole tiles without unpacking them into typed vertices.
///
/// # Arguments
///
/// * `records` - `WMB_VERTEX_STRIDE`-byte vertex records, three per triangle, in triangle order.
/// * `triangle_fdids` - Texture `FileDataID` of each triangle (bit 31 = foliage flag).
/// * `use_ktx2` - Sets bit 0 of `flags` (`1` for KTX2 textures, `0` for WebP).
///
/// # Returns
///
/// The complete `WMB2` v3 file bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `records` is not a whole number of 28-byte corners, the corner count is not
/// divisible by three, `triangle_fdids` does not hold one entry per triangle, or a count overflows `u32`.
pub fn encode_wmb_v3_records(
    records: &[u8],
    triangle_fdids: &[u32],
    use_ktx2: bool,
) -> Result<Vec<u8>, EncodeError> {
    if !records.len().is_multiple_of(WMB_VERTEX_STRIDE) {
        return Err(EncodeError::InvalidInput(format!(
            "vertex payload of {} bytes is not a multiple of {WMB_VERTEX_STRIDE}",
            records.len()
        )));
    }
    let corner_count = records.len() / WMB_VERTEX_STRIDE;
    if !corner_count.is_multiple_of(3) {
        return Err(EncodeError::InvalidInput(format!(
            "expected a corner count divisible by 3, got {corner_count}"
        )));
    }
    let tri_count = corner_count / 3;
    if triangle_fdids.len() != tri_count {
        return Err(EncodeError::InvalidInput(format!(
            "expected {tri_count} triangle FileDataIDs, got {}",
            triangle_fdids.len()
        )));
    }
    if tri_count == 0 {
        let mut header = Vec::with_capacity(WMB_HEADER_LEN);
        header.extend_from_slice(&WMB_MAGIC);
        header.extend_from_slice(&WMB_VERSION_V3.to_le_bytes());
        header.extend_from_slice(&0_u32.to_le_bytes());
        header.extend_from_slice(&0_u32.to_le_bytes());
        return Ok(header);
    }

    let (order, batches) = sort_and_batch_triangles(triangle_fdids);
    let mut vertex_map: HashMap<[u8; WMB_VERTEX_STRIDE], u32> = HashMap::new();
    let mut dedup_vertices: Vec<u8> = Vec::new();
    let mut indices: Vec<u32> = Vec::with_capacity(corner_count);

    for &triangle in &order {
        for corner in 0..3 {
            let start = (triangle * 3 + corner) * WMB_VERTEX_STRIDE;
            let record = records
                .get(start..start + WMB_VERTEX_STRIDE)
                .and_then(|bytes| bytes.first_chunk::<WMB_VERTEX_STRIDE>().copied())
                .ok_or_else(|| {
                    EncodeError::InvalidInput("vertex record out of range".to_owned())
                })?;
            let vertex_idx = if let Some(&existing) = vertex_map.get(&record) {
                existing
            } else {
                let next_idx = to_u32(vertex_map.len(), "vertexCount")?;
                vertex_map.insert(record, next_idx);
                dedup_vertices.extend_from_slice(&record);
                next_idx
            };
            indices.push(vertex_idx);
        }
    }

    let dedup_vertex_count = vertex_map.len();
    let vertex_stream =
        encode_vertex_buffer(&dedup_vertices, dedup_vertex_count, WMB_VERTEX_STRIDE)?;
    let index_stream = encode_index_buffer(&indices)?;
    let flags = if use_ktx2 { WMB_V3_FLAG_KTX2 } else { 0_u32 };

    let batch_count = batches.len();
    let total_len = WMB_HEADER_LEN
        + WMB_V3_EXT_HEADER_LEN
        + batch_count * WMB_BATCH_LEN
        + vertex_stream.len()
        + index_stream.len();
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&WMB_MAGIC);
    out.extend_from_slice(&WMB_VERSION_V3.to_le_bytes());
    out.extend_from_slice(&to_u32(dedup_vertex_count, "vertexCount")?.to_le_bytes());
    out.extend_from_slice(&to_u32(batch_count, "batchCount")?.to_le_bytes());
    out.extend_from_slice(&to_u32(corner_count, "indexCount")?.to_le_bytes());
    out.extend_from_slice(&to_u32(vertex_stream.len(), "vertexStreamBytes")?.to_le_bytes());
    out.extend_from_slice(&to_u32(index_stream.len(), "indexStreamBytes")?.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());

    for (fdid, first_tri, end_tri) in &batches {
        out.extend_from_slice(&fdid.to_le_bytes());
        out.extend_from_slice(&to_u32(*first_tri * 3, "firstIndex")?.to_le_bytes());
        out.extend_from_slice(&to_u32((*end_tri - *first_tri) * 3, "indexCount")?.to_le_bytes());
    }
    out.extend_from_slice(&vertex_stream);
    out.extend_from_slice(&index_stream);
    Ok(out)
}

/// One batch of a decoded `WMB2` tile: its texture and its unindexed triangle-soup corners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WmbVertexBatch {
    /// Texture `FileDataID` of the batch.
    pub texture_fdid: u32,
    /// `WMB_VERTEX_STRIDE`-byte vertex records, three per triangle.
    pub records: Vec<u8>,
}

impl WmbVertexBatch {
    /// Number of triangles in the batch.
    ///
    /// # Returns
    ///
    /// The corner count divided by three.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.records.len() / WMB_VERTEX_STRIDE / 3
    }
}

/// The batches of one decoded `WMB2` tile, with the tile's header flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WmbTileBatches {
    /// `WMB2` v3 header flags of the tile (bit 0 is [`WMB_V3_FLAG_KTX2`]).
    pub flags: u32,
    /// Batches with a non-zero triangle count, in table order.
    pub batches: Vec<WmbVertexBatch>,
}

impl WmbTileBatches {
    /// Number of triangles in the tile.
    ///
    /// # Returns
    ///
    /// The sum of the batch triangle counts.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.batches
            .iter()
            .map(WmbVertexBatch::triangle_count)
            .sum()
    }
}

/// Reads one `WMB2` v3 tile into per-texture unindexed vertex records.
///
/// The meshopt streams are decoded and the index stream is expanded back into a triangle soup, so every batch comes back
/// in the same unindexed form the encoders take. A tile with no vertices or no batches reads as empty.
///
/// # Arguments
///
/// * `data` - The complete tile bytes.
///
/// # Returns
///
/// The header flags and the batches, in table order.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the buffer is too short, is not a `WMB2` v3 tile, a stream length or a batch
/// range is inconsistent, or the streams do not decode.
pub fn decode_wmb_v3(data: &[u8]) -> Result<WmbTileBatches, EncodeError> {
    if data.len() < WMB_HEADER_LEN || data.get(..4) != Some(&WMB_MAGIC) {
        return Err(EncodeError::InvalidInput(
            "not a WMB2 tile: the header is truncated or the magic is wrong".to_owned(),
        ));
    }
    let short = || EncodeError::InvalidInput("WMB2 v3 header is truncated".to_owned());
    let field = |at: usize| -> Result<u32, EncodeError> {
        data.get(at..at + 4)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            .ok_or_else(short)
    };
    let version = field(4)?;
    if version != WMB_VERSION_V3 {
        return Err(EncodeError::InvalidInput(format!(
            "WMB2 version {version} is not the v3 tile format; reimport the tiles with this binary"
        )));
    }
    let vertex_count = field(8)? as usize;
    let batch_count = field(12)? as usize;
    if vertex_count == 0 || batch_count == 0 {
        return Ok(WmbTileBatches {
            flags: 0,
            batches: Vec::new(),
        });
    }
    let index_count = field(16)? as usize;
    let vertex_stream_bytes = field(20)? as usize;
    let index_stream_bytes = field(24)? as usize;
    let flags = field(28)?;
    if !index_count.is_multiple_of(3) {
        return Err(EncodeError::InvalidInput(format!(
            "WMB2 v3 index count {index_count} is not a multiple of 3"
        )));
    }
    let table_start = WMB_HEADER_LEN + WMB_V3_EXT_HEADER_LEN;
    let table_end = table_start + batch_count * WMB_BATCH_LEN;
    let vertex_start = table_end;
    let index_start = vertex_start + vertex_stream_bytes;
    let end = index_start + index_stream_bytes;
    if data.len() < end {
        return Err(EncodeError::InvalidInput(format!(
            "WMB2 v3 payload ends at {end} bytes but the buffer holds {}",
            data.len()
        )));
    }
    let vertices = decode_vertex_buffer(
        &data[vertex_start..index_start],
        vertex_count,
        WMB_VERTEX_STRIDE,
    )?;
    let indices = decode_index_buffer(&data[index_start..end], index_count)?;

    let mut batches = Vec::with_capacity(batch_count);
    for slot in 0..batch_count {
        let base = table_start + slot * WMB_BATCH_LEN;
        let table = data
            .get(base..base + WMB_BATCH_LEN)
            .ok_or_else(|| EncodeError::InvalidInput("WMB2 batch table is truncated".to_owned()))?;
        let texture_fdid = u32::from_le_bytes([table[0], table[1], table[2], table[3]]);
        let first = u32::from_le_bytes([table[4], table[5], table[6], table[7]]) as usize;
        let count = u32::from_le_bytes([table[8], table[9], table[10], table[11]]) as usize;
        if count == 0 {
            continue;
        }
        let last = first
            .checked_add(count)
            .ok_or_else(|| EncodeError::InvalidInput("WMB2 batch range overflows".to_owned()))?;
        let run = indices.get(first..last).ok_or_else(|| {
            EncodeError::InvalidInput("WMB2 batch range is out of bounds".to_owned())
        })?;
        let mut records = Vec::with_capacity(count * WMB_VERTEX_STRIDE);
        for &index in run {
            let start = (index as usize)
                .checked_mul(WMB_VERTEX_STRIDE)
                .ok_or_else(|| EncodeError::InvalidInput("WMB2 index overflows".to_owned()))?;
            let record = vertices
                .get(start..start + WMB_VERTEX_STRIDE)
                .ok_or_else(|| {
                    EncodeError::InvalidInput("WMB2 index is out of range".to_owned())
                })?;
            records.extend_from_slice(record);
        }
        batches.push(WmbVertexBatch {
            texture_fdid,
            records,
        });
    }
    Ok(WmbTileBatches { flags, batches })
}

/// Flattened per-corner and per-triangle slices gathered from a list of [`CellChunk`]s.
struct FlattenedChunks {
    /// Corner positions.
    positions: Vec<[f32; 3]>,
    /// Corner UVs.
    uvs: Vec<[f32; 2]>,
    /// Corner normals.
    normals: Vec<[f32; 3]>,
    /// Corner colours.
    colors: Vec<[u8; 3]>,
    /// Per-triangle texture `FileDataID`s.
    fdids: Vec<u32>,
}

/// Concatenates chunk arrays into flat slices ready for [`encode_wmb`] or [`encode_wmb_v3`].
fn flatten_chunks(chunks: &[CellChunk]) -> FlattenedChunks {
    let mut positions = Vec::new();
    let mut uvs = Vec::new();
    let mut normals = Vec::new();
    let mut colors = Vec::new();
    let mut fdids = Vec::new();
    for chunk in chunks {
        positions.extend_from_slice(&chunk.positions);
        uvs.extend_from_slice(&chunk.uvs);
        normals.extend_from_slice(&chunk.normals);
        colors.extend_from_slice(&chunk.colors);
        fdids.extend_from_slice(&chunk.fdids);
    }
    FlattenedChunks {
        positions,
        uvs,
        normals,
        colors,
        fdids,
    }
}

/// Encodes the triangles of one world ADT into a `WMB2` v2 tile, concatenating its chunks in order.
///
/// # Arguments
///
/// * `chunks` - The chunks of the tile, in the order they were produced.
///
/// # Returns
///
/// The `WMB2` v2 file bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when a chunk is inconsistent (see [`encode_wmb`]).
pub fn encode_tile(chunks: &[CellChunk]) -> Result<Vec<u8>, EncodeError> {
    let flat = flatten_chunks(chunks);
    encode_wmb(
        &flat.positions,
        &flat.uvs,
        &flat.normals,
        &flat.colors,
        &flat.fdids,
    )
}

/// Encodes the triangles of one world ADT into a `WMB2` v3 tile, concatenating its chunks in order.
///
/// # Arguments
///
/// * `chunks` - The chunks of the tile, in the order they were produced.
/// * `use_ktx2` - Sets bit 0 of the v3 header flags (`1` for KTX2 textures, `0` for WebP).
///
/// # Returns
///
/// The `WMB2` v3 file bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when a chunk is inconsistent (see [`encode_wmb_v3`]).
pub fn encode_tile_v3(chunks: &[CellChunk], use_ktx2: bool) -> Result<Vec<u8>, EncodeError> {
    let flat = flatten_chunks(chunks);
    encode_wmb_v3(
        &flat.positions,
        &flat.uvs,
        &flat.normals,
        &flat.colors,
        &flat.fdids,
        use_ktx2,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meshopt::{decode_index_buffer, decode_vertex_buffer};

    #[test]
    fn empty_wmb_v2_and_v3_are_16_byte_headers() {
        let v2 = encode_tile(&[]).expect("empty v2");
        assert_eq!(v2.len(), WMB_HEADER_LEN);
        assert_eq!(&v2[0..4], b"WMB2");
        assert_eq!(
            u32::from_le_bytes(v2[4..8].try_into().expect("u32")),
            WMB_VERSION
        );
        assert_eq!(u32::from_le_bytes(v2[8..12].try_into().expect("u32")), 0);
        assert_eq!(u32::from_le_bytes(v2[12..16].try_into().expect("u32")), 0);

        let v3 = encode_tile_v3(&[], true).expect("empty v3");
        assert_eq!(v3.len(), WMB_HEADER_LEN);
        assert_eq!(&v3[0..4], b"WMB2");
        assert_eq!(
            u32::from_le_bytes(v3[4..8].try_into().expect("u32")),
            WMB_VERSION_V3
        );
        assert_eq!(u32::from_le_bytes(v3[8..12].try_into().expect("u32")), 0);
        assert_eq!(u32::from_le_bytes(v3[12..16].try_into().expect("u32")), 0);
    }

    #[test]
    fn golden_one_triangle_wmb_v3_roundtrip() {
        let chunk = CellChunk {
            wx: 64,
            wy: 64,
            positions: vec![
                [0.5, 0.5, 10.0],
                [0.507_812_5, 0.5, 10.0],
                [0.5, 0.507_812_5, 22.0],
            ],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            colors: vec![[200, 150, 100]; 3],
            fdids: vec![123_456],
        };

        let bytes_a = encode_tile_v3(std::slice::from_ref(&chunk), true).expect("encode v3");
        let bytes_b = encode_tile_v3(&[chunk], true).expect("encode v3 deterministic");
        assert_eq!(bytes_a, bytes_b);
        let hex: String =
            bytes_a
                .iter()
                .fold(String::with_capacity(bytes_a.len() * 2), |mut acc, b| {
                    use std::fmt::Write;
                    let _ = write!(acc, "{b:02x}");
                    acc
                });
        assert_eq!(
            hex,
            concat!(
                "574d423203000000030000000100000003000000990000001200000001000000",
                "40e201000000000003000000a000000204300000000000000000000200400000",
                "00000000000000030000df000000000000000000000000000000000300ffff00",
                "00000000000000000000000003007e7d00000000000000000000000000000003",
                "0000ff000000000000000000000000000300007e000000000000000000000000",
                "0000000000000000000000003f0000003f00002041000000000000000000007f",
                "00c8966400e1f0007687566778a9866589689801690000",
            )
        );

        assert_eq!(&bytes_a[0..4], b"WMB2");
        assert_eq!(
            u32::from_le_bytes(bytes_a[4..8].try_into().expect("u32")),
            3
        );
        assert_eq!(
            u32::from_le_bytes(bytes_a[8..12].try_into().expect("u32")),
            3
        );
        assert_eq!(
            u32::from_le_bytes(bytes_a[12..16].try_into().expect("u32")),
            1
        );
        assert_eq!(
            u32::from_le_bytes(bytes_a[16..20].try_into().expect("u32")),
            3
        );
        let v_stream_len =
            usize::try_from(u32::from_le_bytes(bytes_a[20..24].try_into().expect("u32")))
                .expect("usize");
        let i_stream_len =
            usize::try_from(u32::from_le_bytes(bytes_a[24..28].try_into().expect("u32")))
                .expect("usize");
        assert_eq!(
            u32::from_le_bytes(bytes_a[28..32].try_into().expect("u32")),
            WMB_V3_FLAG_KTX2
        );

        // Batch 0 at offset 32..44
        assert_eq!(
            u32::from_le_bytes(bytes_a[32..36].try_into().expect("u32")),
            123_456
        );
        assert_eq!(
            u32::from_le_bytes(bytes_a[36..40].try_into().expect("u32")),
            0
        );
        assert_eq!(
            u32::from_le_bytes(bytes_a[40..44].try_into().expect("u32")),
            3
        );

        let v_start = 44;
        let i_start = v_start + v_stream_len;
        assert_eq!(i_start + i_stream_len, bytes_a.len());

        let vertices = decode_vertex_buffer(&bytes_a[v_start..i_start], 3, WMB_VERTEX_STRIDE)
            .expect("decode v");
        let indices = decode_index_buffer(&bytes_a[i_start..], 3).expect("decode i");
        assert_eq!(indices, vec![0, 1, 2]);
        assert_eq!(vertices.len(), 3 * WMB_VERTEX_STRIDE);

        // Verify vertex 0 fields
        assert_eq!(
            f32::from_le_bytes(vertices[0..4].try_into().expect("f32")).to_bits(),
            0.5_f32.to_bits()
        );
        assert_eq!(
            f32::from_le_bytes(vertices[4..8].try_into().expect("f32")).to_bits(),
            0.5_f32.to_bits()
        );
        assert_eq!(
            f32::from_le_bytes(vertices[8..12].try_into().expect("f32")).to_bits(),
            10.0_f32.to_bits()
        );
        assert_eq!(vertices[20..24], [0, 0, 127, 0]);
        assert_eq!(vertices[24..28], [200, 150, 100, 0]);
    }

    #[test]
    fn wmb_v3_deduplicates_shared_quad_vertices_and_sorts_batches() {
        // Two triangles forming a quad (4 unique vertices, 6 indices) in fdid 200,
        // plus one triangle in fdid 100 (sorted first).
        let positions = vec![
            [0.1, 0.1, 5.0],
            [0.2, 0.1, 5.0],
            [0.2, 0.2, 5.0],
            [0.1, 0.1, 5.0],
            [0.2, 0.2, 5.0],
            [0.1, 0.2, 5.0],
            [0.3, 0.3, 8.0],
            [0.4, 0.3, 8.0],
            [0.3, 0.4, 8.0],
        ];
        let uvs = vec![
            [0.0, 0.0],
            [1.0, 0.0],
            [1.0, 1.0],
            [0.0, 0.0],
            [1.0, 1.0],
            [0.0, 1.0],
            [0.0, 0.0],
            [1.0, 0.0],
            [0.0, 1.0],
        ];
        let normals = vec![[0.0, 0.0, 1.0]; 9];
        let colors = vec![[128, 128, 128]; 9];
        let fdids = vec![200, 200, 100];

        let encoded =
            encode_wmb_v3(&positions, &uvs, &normals, &colors, &fdids, false).expect("encode");
        let v_count = u32::from_le_bytes(encoded[8..12].try_into().expect("u32"));
        let b_count = u32::from_le_bytes(encoded[12..16].try_into().expect("u32"));
        let i_count = u32::from_le_bytes(encoded[16..20].try_into().expect("u32"));
        let flags = u32::from_le_bytes(encoded[28..32].try_into().expect("u32"));
        assert_eq!(v_count, 7); // 3 from fdid 100 + 4 deduplicated from fdid 200
        assert_eq!(b_count, 2);
        assert_eq!(i_count, 9);
        assert_eq!(flags, 0);

        // Batch 0: fdid 100, firstIndex 0, indexCount 3
        assert_eq!(
            u32::from_le_bytes(encoded[32..36].try_into().expect("u32")),
            100
        );
        assert_eq!(
            u32::from_le_bytes(encoded[36..40].try_into().expect("u32")),
            0
        );
        assert_eq!(
            u32::from_le_bytes(encoded[40..44].try_into().expect("u32")),
            3
        );
        // Batch 1: fdid 200, firstIndex 3, indexCount 6
        assert_eq!(
            u32::from_le_bytes(encoded[44..48].try_into().expect("u32")),
            200
        );
        assert_eq!(
            u32::from_le_bytes(encoded[48..52].try_into().expect("u32")),
            3
        );
        assert_eq!(
            u32::from_le_bytes(encoded[52..56].try_into().expect("u32")),
            6
        );
    }

    /// A v3 tile decodes back into the unindexed triangle soup it was encoded from.
    #[test]
    fn decode_v3_expands_the_indices_back_into_triangle_soup() {
        let positions = vec![
            [0.1, 0.1, 5.0],
            [0.2, 0.1, 5.0],
            [0.2, 0.2, 5.0],
            [0.1, 0.1, 5.0],
            [0.2, 0.2, 5.0],
            [0.1, 0.2, 5.0],
            [0.3, 0.3, 8.0],
            [0.4, 0.3, 8.0],
            [0.3, 0.4, 8.0],
        ];
        let uvs = vec![
            [0.0, 0.0],
            [1.0, 0.0],
            [1.0, 1.0],
            [0.0, 0.0],
            [1.0, 1.0],
            [0.0, 1.0],
            [0.0, 0.0],
            [1.0, 0.0],
            [0.0, 1.0],
        ];
        let normals = vec![[0.0, 0.0, 1.0]; 9];
        let colors = vec![[128, 128, 128]; 9];
        let fdids = vec![200, 200, 100];
        let encoded =
            encode_wmb_v3(&positions, &uvs, &normals, &colors, &fdids, true).expect("encode");

        let decoded = decode_wmb_v3(&encoded).expect("decode");
        assert_eq!(decoded.flags, WMB_V3_FLAG_KTX2);
        assert_eq!(decoded.triangle_count(), 3);
        assert_eq!(decoded.batches.len(), 2);
        // Sorted by FileDataID: 100 first, then the two 200 triangles.
        assert_eq!(decoded.batches[0].texture_fdid, 100);
        assert_eq!(decoded.batches[0].triangle_count(), 1);
        assert_eq!(decoded.batches[1].texture_fdid, 200);
        assert_eq!(decoded.batches[1].triangle_count(), 2);

        // Re-encoding the decoded soup reproduces the same tile bytes.
        let mut records = Vec::new();
        let mut reencoded_fdids = Vec::new();
        for batch in &decoded.batches {
            records.extend_from_slice(&batch.records);
            reencoded_fdids.extend(std::iter::repeat_n(
                batch.texture_fdid,
                batch.triangle_count(),
            ));
        }
        let reencoded = encode_wmb_v3_records(&records, &reencoded_fdids, true).expect("re-encode");
        assert_eq!(reencoded, encoded);
    }

    /// A v2 tile is rejected with a message that names the format.
    #[test]
    fn decode_v3_rejects_a_v2_tile() {
        let v2 = encode_tile(&[]).expect("empty v2");
        let error = decode_wmb_v3(&v2).expect_err("v2 is not readable");
        assert!(error.to_string().contains("version 2"));
    }

    /// The records encoder rejects a payload that is not a whole number of corners.
    #[test]
    fn records_encoder_rejects_a_partial_corner() {
        let error = encode_wmb_v3_records(&[0_u8; WMB_VERTEX_STRIDE - 1], &[7], false)
            .expect_err("partial corner");
        assert!(matches!(error, EncodeError::InvalidInput(_)));
    }

    /// A tile cut inside its vertex stream is rejected instead of panicking.
    #[test]
    fn decode_v3_rejects_a_truncated_payload() {
        let tile =
            encode_wmb_v3_records(&[7_u8; WMB_VERTEX_STRIDE * 3], &[7], false).expect("encode");
        let truncated = &tile[..tile.len() - 1];
        let error = decode_wmb_v3(truncated).expect_err("truncated payload");
        assert!(matches!(error, EncodeError::InvalidInput(_)));
    }

    /// A batch that claims more indices than the stream holds is rejected.
    #[test]
    fn decode_v3_rejects_a_batch_outside_the_index_stream() {
        let mut tile =
            encode_wmb_v3_records(&[7_u8; WMB_VERTEX_STRIDE * 3], &[7], false).expect("encode");
        // One batch: the table starts after the 32-byte header and its indexCount is the last field.
        let count = u32::from_le_bytes(tile[40..44].try_into().expect("u32"));
        tile[40..44].copy_from_slice(&(count + 3).to_le_bytes());

        let error = decode_wmb_v3(&tile).expect_err("batch range outside the stream");
        assert!(matches!(error, EncodeError::InvalidInput(_)));
    }
}
