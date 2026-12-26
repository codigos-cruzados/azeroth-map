//! `MH2O` reader: the per-chunk water layers of a root `.adt` file (liquid type, extents, heights and render masks).
//!
//! A root ADT is split into 16 x 16 map chunks and each chunk into 8 x 8 liquid cells. The `MH2O` chunk starts with
//! 256 headers of 12 bytes (instances offset, layer count, attributes offset), indexed by `IndexY * 16 + IndexX`.
//! Each header points at a table of 24-byte liquid instances. An instance covers a rectangle of cells and points at
//! an optional exists bitmap and an optional vertex block. Every offset counts from the first byte of the `MH2O`
//! payload, after the chunk header.
//!
//! The exists bitmap is relative to the instance rectangle: bit `row * w + col`, least significant bit first. The
//! reader normalizes it to chunk cells, bit `row * 8 + col`. The vertex format is read from the instance when the
//! value is below 42 and inferred from the length of the vertex block otherwise. The reader returns raw values: it
//! never decides fatigue or hazards and never clamps a height.

use std::collections::BTreeSet;

use crate::bytes::{bytes_at, le_f32_at, le_u16_at, le_u64_at};
use crate::chunk::find_chunk;
use crate::error::{Result, format_error, le_u32_at};

/// Map chunks per side of one ADT.
pub const CHUNKS_PER_SIDE: usize = 16;

/// Number of map chunks in one ADT.
const CHUNK_COUNT: usize = CHUNKS_PER_SIDE * CHUNKS_PER_SIDE;

/// Liquid tiles per side of one map chunk.
pub const TILES_PER_CHUNK_SIDE: usize = 8;

/// Liquid cells per side of one ADT (`16 * 8 = 128`).
pub const CELLS_PER_SIDE: usize = CHUNKS_PER_SIDE * TILES_PER_CHUNK_SIDE;

/// Liquid cells per side of one map chunk as `u16`, used for bounds checks.
const CELLS_PER_SIDE_U16: u16 = 8;

/// Size in bytes of one chunk header: instances offset, layer count and attributes offset, three `u32`.
const HEADER_SIZE: usize = 12;

/// Size in bytes of one liquid instance record.
const INSTANCE_SIZE: usize = 24;

/// Size in bytes of the attribute block: the fishable and the deep mask, two `u64`.
const ATTRIBUTES_SIZE: usize = 16;

/// Size in bytes of one 64-bit exists bitmap.
const EXISTS_BITMAP_SIZE: usize = 8;

/// Minimum determinant magnitude for a non-degenerate least-squares plane fit.
const MIN_PLANE_DET: f64 = 1e-9;

/// Minimum height span (in yards) required before computing a surface gradient.
const MIN_GRADIENT_SPAN: f64 = 0.01;

/// Liquid type ids classified as rivers for chunk summary priority.
const RIVER_LIQUID_TYPES: &[u16] = &[1288];

/// Liquid type ids classified as lakes and springs for chunk summary priority.
const LAKE_LIQUID_TYPES: &[u16] = &[5, 1240, 1306, 1319, 1320, 1324, 1325, 1337, 1343];

/// Liquid type ids classified as ocean for chunk summary priority.
const OCEAN_LIQUID_TYPES: &[u16] = &[1250];

/// Liquid type ids classified as special liquids (highest priority in chunk summaries).
const SPECIAL_LIQUID_TYPES: &[u16] = &[
    7, 1267, 1268, 1269, 1284, 1297, 1313, 1338, 1339, 1340, 1345, 1347, 1348, 1349,
];

/// First value of the second instance field that is a `LiquidObject` id instead of a vertex format.
const FIRST_LIQUID_OBJECT_ID: u16 = 42;

/// Liquid type value that marks "no liquid" and is rejected.
pub const NO_LIQUID: u16 = 0xFFFF;

/// Predominant `MH2O` liquid summary for one `MCNK` map chunk.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChunkLiquid {
    /// Predominant liquid type id (`u16`) in the chunk.
    pub liquid_type: u16,
    /// Mean surface height in yards from active vertices or instance header bounds.
    pub mean_height: f64,
    /// Downhill gradient X component (`-dh/dx`, positive = East) in yards per liquid tile.
    pub grad_x: f64,
    /// Downhill gradient Y component (`-dh/dy`, positive = South) in yards per liquid tile.
    pub grad_y: f64,
}

/// Rectangle of a full chunk: `x, y, w, h`.
const FULL_RECT: [u8; 4] = [0, 0, 8, 8];

/// Layout of the per-vertex data of a liquid instance.
///
/// Every layout that carries heights stores all heights first (`f32` each), then the other columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VertexFormat {
    /// Format 0: heights, then one `u8` depth per vertex (5 bytes per vertex).
    HeightDepth,
    /// Format 1: heights, then a `(u16, u16)` texture coordinate per vertex (8 bytes per vertex).
    HeightUv,
    /// Format 2: one `u8` depth per vertex and no heights (1 byte per vertex).
    DepthOnly,
    /// Format 3: heights, texture coordinates, then depths (9 bytes per vertex).
    HeightUvDepth,
}

impl VertexFormat {
    /// Maps the format number stored in an instance to a layout.
    ///
    /// # Arguments
    ///
    /// * `value` - The format number, 0 to 3.
    ///
    /// # Returns
    ///
    /// The layout, or `None` for any other number.
    fn from_number(value: u16) -> Option<Self> {
        match value {
            0 => Some(Self::HeightDepth),
            1 => Some(Self::HeightUv),
            2 => Some(Self::DepthOnly),
            3 => Some(Self::HeightUvDepth),
            _ => None,
        }
    }

    /// Maps a per-vertex size in bytes to the layout that has it.
    ///
    /// # Arguments
    ///
    /// * `bytes` - Bytes per vertex.
    ///
    /// # Returns
    ///
    /// The layout, or `None` when no layout has that size.
    fn from_vertex_size(bytes: usize) -> Option<Self> {
        match bytes {
            5 => Some(Self::HeightDepth),
            8 => Some(Self::HeightUv),
            1 => Some(Self::DepthOnly),
            9 => Some(Self::HeightUvDepth),
            _ => None,
        }
    }

    /// Returns the size of one vertex in this layout.
    ///
    /// # Returns
    ///
    /// Bytes per vertex.
    fn vertex_size(self) -> usize {
        match self {
            Self::HeightDepth => 5,
            Self::HeightUv => 8,
            Self::DepthOnly => 1,
            Self::HeightUvDepth => 9,
        }
    }

    /// Tells whether the layout stores heights.
    ///
    /// # Returns
    ///
    /// `false` for the depth-only layout, `true` otherwise.
    fn has_heights(self) -> bool {
        self != Self::DepthOnly
    }
}

/// Raw attribute masks of one chunk, one bit per liquid cell (bit `row * 8 + col`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiquidAttributes {
    /// Cells where fishing is allowed.
    pub fishable: u64,
    /// Cells with deep water.
    pub deep: u64,
}

/// One liquid layer of one map chunk.
#[derive(Debug, Clone, PartialEq)]
pub struct LiquidInstance {
    /// Chunk index, `index_y * 16 + index_x`.
    pub chunk: u8,
    /// Index of the instance inside its chunk's instance list.
    pub layer: u8,
    /// Liquid type id (a `LiquidType` row).
    pub liquid_type: u16,
    /// `LiquidObject` id when the instance stores one (a value of 42 or more), otherwise `None`.
    pub liquid_object: Option<u16>,
    /// Lowest surface height of the instance.
    pub min_height: f32,
    /// Highest surface height of the instance; the surface height when `heights` is `None`.
    pub max_height: f32,
    /// Rectangle `x, y, w, h` in chunk cells.
    pub rect: [u8; 4],
    /// Existing cells, bit `row * 8 + col` in chunk cells.
    pub exists: u64,
    /// Vertex layout, or `None` when it is unknown or there is no vertex block to infer it from.
    pub format: Option<VertexFormat>,
    /// `(w + 1) * (h + 1)` heights, row-major over the rectangle; `None` when absent or depth-only.
    pub heights: Option<Vec<f32>>,
    /// Attribute masks of the chunk, or `None` when the chunk has no attribute block.
    pub attributes: Option<LiquidAttributes>,
}

impl LiquidInstance {
    /// Returns the surface height at a corner of the rectangle.
    ///
    /// # Arguments
    ///
    /// * `r` - Corner row relative to the rectangle, `0` to `h`.
    /// * `c` - Corner column relative to the rectangle, `0` to `w`.
    ///
    /// # Returns
    ///
    /// The stored height, or `max_height` when the instance has no heights (and, in release builds, when the corner
    /// is outside the rectangle).
    ///
    /// # Panics
    ///
    /// Debug builds assert that `r <= h` and `c <= w`.
    #[must_use]
    pub fn surface_at(&self, r: u8, c: u8) -> f32 {
        let [_, _, width, height] = self.rect;
        debug_assert!(
            r <= height && c <= width,
            "corner ({r}, {c}) is outside a {width} x {height} rectangle"
        );
        self.corner_height(r, c).unwrap_or(self.max_height)
    }

    /// Returns the surface height at a corner, or `None` when the corner is outside the rectangle.
    ///
    /// # Arguments
    ///
    /// * `r` - Corner row relative to the rectangle.
    /// * `c` - Corner column relative to the rectangle.
    ///
    /// # Returns
    ///
    /// The stored height, `max_height` when the instance has no heights, or `None` outside the rectangle.
    #[must_use]
    pub fn corner_height(&self, r: u8, c: u8) -> Option<f32> {
        let [_, _, width, height] = self.rect;
        let is_inside = r <= height && c <= width;
        if !is_inside {
            return None;
        }
        let index = usize::from(r) * (usize::from(width) + 1) + usize::from(c);
        let stored = self.heights.as_ref().and_then(|heights| heights.get(index));
        let height_at_corner = stored.copied().unwrap_or(self.max_height);
        Some(height_at_corner)
    }
}

/// Counters of the cases the reader meets, for validation against real data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mh2oStats {
    /// Liquid instances returned.
    pub instances: u32,
    /// Chunks with two or more layers.
    pub multi_layer_chunks: u32,
    /// Instances whose rectangle is not `(0, 0, 8, 8)`.
    pub partial_rectangles: u32,
    /// Instances with a `LiquidObject` id and a rectangle other than `(0, 0, 8, 8)`.
    pub object_id_non_full_rect: u32,
    /// Instances whose vertex format was inferred from the block length.
    pub inferred_formats: u32,
    /// Instances whose vertex format could not be determined.
    pub inference_failures: u32,
    /// Instances without heights whose `min_height` differs from `max_height`.
    pub no_vertex_data_min_ne_max: u32,
    /// Chunks that have instances and no attribute block.
    pub absent_attributes: u32,
}

/// Every liquid instance of one root ADT, with the counters of the read.
#[derive(Debug, Clone, PartialEq)]
pub struct AdtLiquids {
    /// Instances in chunk order, then layer order.
    pub instances: Vec<LiquidInstance>,
    /// Counters of the read.
    pub stats: Mh2oStats,
}

/// One instance record as stored, before its blocks are read.
#[derive(Debug, Clone, Copy)]
struct RawInstance {
    liquid_type: u16,
    format_or_object: u16,
    min_height: f32,
    max_height: f32,
    rect: [u8; 4],
    exists_at: usize,
    vertices_at: usize,
}

/// One chunk header and its instance records.
struct RawChunk {
    attributes_at: usize,
    instances: Vec<RawInstance>,
}

/// Reads a `u32` offset or count as a `usize`.
///
/// # Arguments
///
/// * `data` - Bytes to read from.
/// * `at` - Byte offset of the `u32`.
///
/// # Returns
///
/// The value.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when four bytes are not available at `at`, or the value does not fit.
fn le_usize_at(data: &[u8], at: usize) -> Result<usize> {
    let value = le_u32_at(data, at)?;
    usize::try_from(value).map_err(|_| format_error("MH2O value does not fit in memory"))
}

/// Reads one 24-byte instance record.
///
/// # Arguments
///
/// * `payload` - The `MH2O` payload.
/// * `at` - Byte offset of the record.
///
/// # Returns
///
/// The raw record.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the record runs past the payload.
fn read_raw_instance(payload: &[u8], at: usize) -> Result<RawInstance> {
    let record = bytes_at(payload, at, INSTANCE_SIZE)?;
    Ok(RawInstance {
        liquid_type: le_u16_at(record, 0)?,
        format_or_object: le_u16_at(record, 2)?,
        min_height: le_f32_at(record, 4)?,
        max_height: le_f32_at(record, 8)?,
        rect: [record[12], record[13], record[14], record[15]],
        exists_at: le_usize_at(record, 16)?,
        vertices_at: le_usize_at(record, 20)?,
    })
}

/// Reads and checks the 256 chunk headers and every instance record, and collects the start of every block.
///
/// # Arguments
///
/// * `payload` - The `MH2O` payload.
///
/// # Returns
///
/// The raw chunks in index order and the sorted set of block starts: every instance table, exists, vertex and
/// attribute offset of all chunks, plus the payload end.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the headers are truncated, an instance table runs past the payload,
/// a rectangle leaves its chunk or a liquid type is `0xFFFF`.
fn read_chunks(payload: &[u8]) -> Result<(Vec<RawChunk>, BTreeSet<usize>)> {
    let headers_size = CHUNK_COUNT * HEADER_SIZE;
    if payload.len() < headers_size {
        return Err(format_error(format!(
            "MH2O payload is {} bytes, the 256 chunk headers need {headers_size}",
            payload.len()
        )));
    }
    let mut block_starts = BTreeSet::from([payload.len()]);
    let mut chunks = Vec::with_capacity(CHUNK_COUNT);
    for chunk_index in 0..CHUNK_COUNT {
        let header_at = chunk_index * HEADER_SIZE;
        let instances_at = le_usize_at(payload, header_at)?;
        let layer_count = le_usize_at(payload, header_at + 4)?;
        let attributes_at = le_usize_at(payload, header_at + 8)?;
        if layer_count > 0 && instances_at == 0 {
            return Err(format_error(format!(
                "MH2O chunk {chunk_index} has layers and no instance table"
            )));
        }
        if instances_at != 0 {
            block_starts.insert(instances_at);
        }
        if attributes_at != 0 {
            block_starts.insert(attributes_at);
        }
        let mut instances = Vec::new();
        for layer in 0..layer_count {
            let record_at = layer
                .checked_mul(INSTANCE_SIZE)
                .and_then(|offset| offset.checked_add(instances_at))
                .ok_or_else(|| format_error("MH2O instance offset overflows"))?;
            let instance = read_raw_instance(payload, record_at)?;
            check_instance(chunk_index, &instance)?;
            if instance.exists_at != 0 {
                block_starts.insert(instance.exists_at);
            }
            if instance.vertices_at != 0 {
                block_starts.insert(instance.vertices_at);
            }
            instances.push(instance);
        }
        chunks.push(RawChunk {
            attributes_at,
            instances,
        });
    }
    Ok((chunks, block_starts))
}

/// Checks the rectangle and the liquid type of one instance.
///
/// # Arguments
///
/// * `chunk_index` - Index of the chunk, for the message.
/// * `instance` - The raw record.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the rectangle leaves its 8 x 8 chunk or the liquid type is `0xFFFF`.
fn check_instance(chunk_index: usize, instance: &RawInstance) -> Result<()> {
    let [x, y, width, height] = instance.rect.map(u16::from);
    let leaves_chunk = x + width > CELLS_PER_SIDE_U16 || y + height > CELLS_PER_SIDE_U16;
    if leaves_chunk {
        return Err(format_error(format!(
            "MH2O instance of chunk {chunk_index} leaves its 8 x 8 cells"
        )));
    }
    if instance.liquid_type == NO_LIQUID {
        return Err(format_error(format!(
            "MH2O instance of chunk {chunk_index} has liquid type 0xFFFF"
        )));
    }
    Ok(())
}

/// Builds the chunk-cell exists mask of an instance.
///
/// # Arguments
///
/// * `payload` - The `MH2O` payload.
/// * `instance` - The raw record, already checked.
///
/// # Returns
///
/// Bit `row * 8 + col` of every existing cell. An exists offset of 0 sets every cell of the rectangle.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the bitmap runs past the payload.
fn read_exists(payload: &[u8], instance: &RawInstance) -> Result<u64> {
    let [x, y, width, height] = instance.rect.map(usize::from);
    let cell_count = width * height;
    let bitmap = if instance.exists_at == 0 || cell_count == 0 {
        None
    } else {
        Some(bytes_at(
            payload,
            instance.exists_at,
            cell_count.div_ceil(8),
        )?)
    };
    let mut exists = 0u64;
    for row in 0..height {
        for col in 0..width {
            let relative = row * width + col;
            let is_set = match bitmap {
                None => true,
                Some(bits) => (bits[relative / 8] >> (relative % 8)) & 1 == 1,
            };
            if is_set {
                exists |= 1u64 << ((y + row) * 8 + x + col);
            }
        }
    }
    Ok(exists)
}

/// Result of resolving the vertex format and the heights of one instance.
struct Vertices {
    format: Option<VertexFormat>,
    heights: Option<Vec<f32>>,
    was_inferred: bool,
    is_failure: bool,
}

/// Resolves the vertex format of an instance and reads its heights.
///
/// # Arguments
///
/// * `payload` - The `MH2O` payload.
/// * `instance` - The raw record, already checked.
/// * `block_starts` - Every block start of the payload, plus the payload end.
///
/// # Returns
///
/// The format, the heights and what happened while resolving them.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the vertex block starts past the payload or is shorter than the
/// layout needs.
fn read_vertices(
    payload: &[u8],
    instance: &RawInstance,
    block_starts: &BTreeSet<usize>,
) -> Result<Vertices> {
    let [_, _, width, height] = instance.rect.map(usize::from);
    let vertex_count = (width + 1) * (height + 1);
    let at = instance.vertices_at;
    if at > payload.len() {
        return Err(format_error("MH2O vertex block starts past the payload"));
    }
    let value = instance.format_or_object;
    let is_explicit = value < FIRST_LIQUID_OBJECT_ID;
    let no_format = Vertices {
        format: None,
        heights: None,
        was_inferred: false,
        is_failure: true,
    };
    let format = if is_explicit {
        match VertexFormat::from_number(value) {
            Some(format) => format,
            None => return Ok(no_format),
        }
    } else if at == 0 {
        return Ok(no_format);
    } else {
        let next_start = block_starts.range(at + 1..).next().copied();
        let block_len = next_start.map_or(0, |next| next - at);
        let inferred = if block_len % vertex_count == 0 {
            VertexFormat::from_vertex_size(block_len / vertex_count)
        } else {
            None
        };
        match inferred {
            Some(format) => format,
            None => return Ok(no_format),
        }
    };
    let heights = if at == 0 {
        None
    } else {
        let block = bytes_at(payload, at, vertex_count * format.vertex_size())?;
        read_heights(block, vertex_count, format)?
    };
    Ok(Vertices {
        format: Some(format),
        heights,
        was_inferred: !is_explicit,
        is_failure: false,
    })
}

/// Reads the height column of a vertex block.
///
/// # Arguments
///
/// * `block` - The vertex block, at least `vertex_count * vertex size` bytes.
/// * `vertex_count` - Vertices in the block.
/// * `format` - The layout of the block.
///
/// # Returns
///
/// The heights, or `None` for the depth-only layout.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the block is shorter than the heights.
fn read_heights(
    block: &[u8],
    vertex_count: usize,
    format: VertexFormat,
) -> Result<Option<Vec<f32>>> {
    if !format.has_heights() {
        return Ok(None);
    }
    let mut heights = Vec::with_capacity(vertex_count);
    for index in 0..vertex_count {
        heights.push(le_f32_at(block, index * 4)?);
    }
    Ok(Some(heights))
}

/// Reads the attribute masks of a chunk.
///
/// # Arguments
///
/// * `payload` - The `MH2O` payload.
/// * `attributes_at` - Payload offset of the block, or 0 when the chunk has none.
///
/// # Returns
///
/// The masks, or `None` when the offset is 0.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the block runs past the payload.
fn read_attributes(payload: &[u8], attributes_at: usize) -> Result<Option<LiquidAttributes>> {
    if attributes_at == 0 {
        return Ok(None);
    }
    let block = bytes_at(payload, attributes_at, ATTRIBUTES_SIZE)?;
    Ok(Some(LiquidAttributes {
        fishable: le_u64_at(block, 0)?,
        deep: le_u64_at(block, 8)?,
    }))
}

/// Reads every liquid instance of every chunk and every layer of a root `.adt` file.
///
/// # Arguments
///
/// * `root_adt` - The complete bytes of the root `.adt` file.
///
/// # Returns
///
/// `Ok(None)` when the file has no `MH2O` chunk, otherwise every instance in chunk order then layer order, with the
/// counters of the read. Rectangle-relative exists bitmaps are normalized to chunk-cell bits. Attribute masks and
/// heights are returned raw.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] for a framing error, headers or blocks past the payload, a rectangle that
/// leaves its chunk, or liquid type `0xFFFF`.
pub fn parse_mh2o(root_adt: &[u8]) -> Result<Option<AdtLiquids>> {
    let Some(payload) = find_chunk(root_adt, b"MH2O")? else {
        return Ok(None);
    };
    let (chunks, block_starts) = read_chunks(payload)?;
    let mut stats = Mh2oStats::default();
    let mut instances = Vec::new();
    for (chunk_index, raw_chunk) in chunks.iter().enumerate() {
        if raw_chunk.instances.is_empty() {
            continue;
        }
        let chunk = u8::try_from(chunk_index).map_err(|_| format_error("MH2O chunk index"))?;
        let attributes = read_attributes(payload, raw_chunk.attributes_at)?;
        if attributes.is_none() {
            stats.absent_attributes += 1;
        }
        if raw_chunk.instances.len() >= 2 {
            stats.multi_layer_chunks += 1;
        }
        for (layer_index, raw) in raw_chunk.instances.iter().enumerate() {
            let layer = u8::try_from(layer_index)
                .map_err(|_| format_error("MH2O chunk has more than 255 layers"))?;
            let instance = build_instance(
                payload,
                raw,
                (chunk, layer),
                attributes,
                &block_starts,
                &mut stats,
            )?;
            instances.push(instance);
        }
    }
    Ok(Some(AdtLiquids { instances, stats }))
}

/// Builds one instance and updates the counters.
///
/// # Arguments
///
/// * `payload` - The `MH2O` payload.
/// * `raw` - The raw record, already checked.
/// * `position` - Chunk index and layer index.
/// * `attributes` - Attribute masks of the chunk.
/// * `block_starts` - Every block start of the payload, plus the payload end.
/// * `stats` - Counters to update.
///
/// # Returns
///
/// The instance.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the exists bitmap or the vertex block runs past the payload.
fn build_instance(
    payload: &[u8],
    raw: &RawInstance,
    position: (u8, u8),
    attributes: Option<LiquidAttributes>,
    block_starts: &BTreeSet<usize>,
    stats: &mut Mh2oStats,
) -> Result<LiquidInstance> {
    let exists = read_exists(payload, raw)?;
    let vertices = read_vertices(payload, raw, block_starts)?;
    let liquid_object =
        (raw.format_or_object >= FIRST_LIQUID_OBJECT_ID).then_some(raw.format_or_object);
    let is_full_rect = raw.rect == FULL_RECT;
    stats.instances += 1;
    if !is_full_rect {
        stats.partial_rectangles += 1;
        if liquid_object.is_some() {
            stats.object_id_non_full_rect += 1;
        }
    }
    if vertices.was_inferred {
        stats.inferred_formats += 1;
    }
    if vertices.is_failure {
        stats.inference_failures += 1;
    }
    #[allow(
        clippy::float_cmp,
        reason = "raw stored heights are compared bit for bit"
    )]
    let has_height_gap = raw.min_height != raw.max_height;
    if vertices.heights.is_none() && has_height_gap {
        stats.no_vertex_data_min_ne_max += 1;
    }
    Ok(LiquidInstance {
        chunk: position.0,
        layer: position.1,
        liquid_type: raw.liquid_type,
        liquid_object,
        min_height: raw.min_height,
        max_height: raw.max_height,
        rect: raw.rect,
        exists,
        format: vertices.format,
        heights: vertices.heights,
        attributes,
    })
}

/// Reads an optional 64-bit exists bitmap using chunk-relative bit indexing (`row * 8 + col`), matching the Python
/// terrain/liquid bake reader (`wowread/adt.py`).
///
/// The collision reader [`parse_mh2o`] uses rect-relative bit indexing in `read_exists`; these terrain-bake summary
/// helpers keep chunk-relative indexing until real-data parity confirms whether any partial rectangle differs.
///
/// # Arguments
///
/// * `payload` - The `MH2O` chunk payload.
/// * `exists_at` - Payload offset of the 64-bit bitmap, or `0` when absent.
///
/// # Returns
///
/// The raw 64-bit bitmap, or `None` when absent.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the bitmap runs past the payload.
fn read_raw_exists_mask(payload: &[u8], exists_at: usize) -> Result<Option<u64>> {
    if exists_at == 0 {
        return Ok(None);
    }
    if exists_at.saturating_add(EXISTS_BITMAP_SIZE) > payload.len() {
        return Err(format_error("MH2O exists bitmap runs past the payload"));
    }
    Ok(Some(le_u64_at(payload, exists_at)?))
}

/// Checks whether a chunk-local tile is active under a chunk-relative exists mask.
fn tile_exists_chunk_relative(exists: Option<u64>, tile_x: usize, tile_y: usize) -> bool {
    match exists {
        None => true,
        Some(mask) => ((mask >> (tile_y * TILES_PER_CHUNK_SIDE + tile_x)) & 1) != 0,
    }
}

/// Returns the layer priority tier of a liquid type: special > river > lake/spring > ocean > unknown.
fn liquid_priority(liquid_type: u16) -> u8 {
    if SPECIAL_LIQUID_TYPES.contains(&liquid_type) {
        4
    } else if RIVER_LIQUID_TYPES.contains(&liquid_type) {
        3
    } else if LAKE_LIQUID_TYPES.contains(&liquid_type) {
        2
    } else {
        u8::from(OCEAN_LIQUID_TYPES.contains(&liquid_type))
    }
}

/// Resolves the vertex format of an instance for the terrain-bake helpers using block-start distances.
fn infer_summary_format(
    raw: &RawInstance,
    vertex_count: usize,
    block_starts: &BTreeSet<usize>,
) -> Option<VertexFormat> {
    if raw.format_or_object < FIRST_LIQUID_OBJECT_ID {
        return VertexFormat::from_number(raw.format_or_object);
    }
    if raw.vertices_at == 0 || vertex_count == 0 {
        return None;
    }
    let next = block_starts.range(raw.vertices_at + 1..).next().copied()?;
    let block_bytes = next - raw.vertices_at;
    if block_bytes % vertex_count != 0 {
        return None;
    }
    VertexFormat::from_vertex_size(block_bytes / vertex_count)
}

/// Returns the `(width + 1) * (height + 1)` depth byte slice of one instance, or `None` when absent or truncated.
fn instance_depth_map<'a>(
    payload: &'a [u8],
    raw: &RawInstance,
    block_starts: &BTreeSet<usize>,
) -> Option<&'a [u8]> {
    if raw.vertices_at == 0 {
        return None;
    }
    let [_, _, width, height] = raw.rect.map(usize::from);
    let nv = (width + 1) * (height + 1);
    if nv == 0 {
        return None;
    }
    let format = infer_summary_format(raw, nv, block_starts)?;
    let multiplier: usize = match format {
        VertexFormat::HeightDepth => 4,
        VertexFormat::DepthOnly => 0,
        VertexFormat::HeightUvDepth => 8,
        VertexFormat::HeightUv => return None,
    };
    let depth_at = raw.vertices_at.checked_add(multiplier.checked_mul(nv)?)?;
    let block_end = block_starts
        .range(raw.vertices_at + 1..)
        .next()
        .copied()
        .unwrap_or(payload.len())
        .min(payload.len());
    let depth_end = depth_at.checked_add(nv)?;
    if depth_end > block_end {
        return None;
    }
    payload.get(depth_at..depth_end)
}

/// Sums floats with Neumaier compensated summation, matching `CPython` 3.12's `sum`.
fn neumaier_sum(values: impl IntoIterator<Item = f64>) -> f64 {
    let mut total = 0.0_f64;
    let mut compensation = 0.0_f64;
    for value in values {
        let next = total + value;
        if total.abs() >= value.abs() {
            compensation += (total - next) + value;
        } else {
            compensation += (value - next) + total;
        }
        total = next;
    }
    if compensation != 0.0 && compensation.is_finite() {
        total += compensation;
    }
    total
}

/// Fits the plane `h(x, y) = a*x + b*y + c` by least squares on active vertex heights.
fn fit_plane_gradient(points: &[(f64, f64, f64)]) -> Option<(f64, f64)> {
    let count = points.len();
    if count < 3 {
        return None;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "an MH2O chunk has at most 81 vertices"
    )]
    let n = count as f64;
    let mx = neumaier_sum(points.iter().map(|p| p.0)) / n;
    let my = neumaier_sum(points.iter().map(|p| p.1)) / n;
    let mh = neumaier_sum(points.iter().map(|p| p.2)) / n;
    let sxx = neumaier_sum(points.iter().map(|p| (p.0 - mx) * (p.0 - mx)));
    let syy = neumaier_sum(points.iter().map(|p| (p.1 - my) * (p.1 - my)));
    let sxy = neumaier_sum(points.iter().map(|p| (p.0 - mx) * (p.1 - my)));
    let sxh = neumaier_sum(points.iter().map(|p| (p.0 - mx) * (p.2 - mh)));
    let syh = neumaier_sum(points.iter().map(|p| (p.1 - my) * (p.2 - mh)));
    let det = sxx * syy - sxy * sxy;
    if det.abs() < MIN_PLANE_DET {
        return None;
    }
    Some(((sxh * syy - syh * sxy) / det, (syh * sxx - sxh * sxy) / det))
}

/// Summarizes one raw `MH2O` instance into its active tile count, mean surface height, and downhill gradient.
fn summarize_raw_instance(
    payload: &[u8],
    raw: &RawInstance,
    block_starts: &BTreeSet<usize>,
) -> Result<Option<(usize, ChunkLiquid)>> {
    let exists = read_raw_exists_mask(payload, raw.exists_at)?;
    let [x_off, y_off, width, height] = raw.rect.map(usize::from);
    let mut active_verts = BTreeSet::new();
    let mut active_count = 0usize;
    for ty in y_off..y_off + height {
        for tx in x_off..x_off + width {
            if !tile_exists_chunk_relative(exists, tx, ty) {
                continue;
            }
            active_count += 1;
            let lx = tx - x_off;
            let ly = ty - y_off;
            active_verts.insert((lx, ly));
            active_verts.insert((lx + 1, ly));
            active_verts.insert((lx, ly + 1));
            active_verts.insert((lx + 1, ly + 1));
        }
    }
    if active_count == 0 {
        return Ok(None);
    }

    let min_h = f64::from(raw.min_height);
    let max_h = f64::from(raw.max_height);
    let safe_min = if min_h.is_finite() { min_h } else { 0.0 };
    let safe_max = if max_h.is_finite() { max_h } else { safe_min };
    let mut mean_height = (safe_min + safe_max) * 0.5;
    let mut grad_x = 0.0_f64;
    let mut grad_y = 0.0_f64;

    let nv = (width + 1) * (height + 1);
    let format = infer_summary_format(raw, nv, block_starts);
    if raw.vertices_at != 0
        && nv > 0
        && format.is_some_and(VertexFormat::has_heights)
        && raw.vertices_at.saturating_add(nv * 4) <= payload.len()
    {
        let mut points = Vec::with_capacity(active_verts.len());
        let mut h_min = f64::INFINITY;
        let mut h_max = f64::NEG_INFINITY;
        for &(vx, vy) in &active_verts {
            let index = vy * (width + 1) + vx;
            let height_val = f64::from(le_f32_at(payload, raw.vertices_at + index * 4)?);
            if height_val.is_finite() {
                h_min = h_min.min(height_val);
                h_max = h_max.max(height_val);
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "chunk vertex coordinates are in 0..=8"
                )]
                points.push((vx as f64, vy as f64, height_val));
            }
        }
        if !points.is_empty() {
            #[allow(
                clippy::cast_precision_loss,
                reason = "an MH2O chunk has at most 81 vertices"
            )]
            let count_f = points.len() as f64;
            mean_height = neumaier_sum(points.iter().map(|p| p.2)) / count_f;
            if (safe_max - safe_min) > MIN_GRADIENT_SPAN || (h_max - h_min) > MIN_GRADIENT_SPAN {
                if let Some((dh_dx, dh_dy)) = fit_plane_gradient(&points) {
                    grad_x = -dh_dx;
                    grad_y = -dh_dy;
                }
            }
        }
    }

    Ok(Some((
        active_count,
        ChunkLiquid {
            liquid_type: raw.liquid_type,
            mean_height,
            grad_x,
            grad_y,
        },
    )))
}

/// Parses an `MH2O` chunk payload into the `128 x 128` liquid type grid of one ADT.
///
/// Each cell holds [`NO_LIQUID`] or the liquid type id of the instance covering it. Later layers overwrite earlier
/// layers when they overlap.
///
/// # Arguments
///
/// * `payload` - Raw `MH2O` chunk payload (bytes after its 8-byte header).
///
/// # Returns
///
/// `128 * 128` `u16` entries in row-major order (`y * 128 + x`).
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when headers, instances, or bitmaps are truncated or invalid.
pub fn parse_liquid_cells(payload: &[u8]) -> Result<Vec<u16>> {
    let (chunks, _) = read_chunks(payload)?;
    let mut cells = vec![NO_LIQUID; CELLS_PER_SIDE * CELLS_PER_SIDE];
    for (chunk_index, raw_chunk) in chunks.iter().enumerate() {
        let chunk_x = chunk_index % CHUNKS_PER_SIDE;
        let chunk_y = chunk_index / CHUNKS_PER_SIDE;
        for raw in &raw_chunk.instances {
            let exists = read_raw_exists_mask(payload, raw.exists_at)?;
            let [x_off, y_off, width, height] = raw.rect.map(usize::from);
            for ty in y_off..y_off + height {
                for tx in x_off..x_off + width {
                    if !tile_exists_chunk_relative(exists, tx, ty) {
                        continue;
                    }
                    let x = chunk_x * TILES_PER_CHUNK_SIDE + tx;
                    let y = chunk_y * TILES_PER_CHUNK_SIDE + ty;
                    cells[y * CELLS_PER_SIDE + x] = raw.liquid_type;
                }
            }
        }
    }
    Ok(cells)
}

/// Reads the `128 x 128` liquid type grid of a root `.adt` file.
///
/// # Arguments
///
/// * `root_adt` - Complete bytes of the root `.adt` file.
///
/// # Returns
///
/// `Ok(None)` when the file has no `MH2O` chunk, otherwise `128 * 128` liquid type ids.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when chunk framing or `MH2O` payload data is malformed.
pub fn read_liquid_cells(root_adt: &[u8]) -> Result<Option<Vec<u16>>> {
    match find_chunk(root_adt, b"MH2O")? {
        Some(payload) => Ok(Some(parse_liquid_cells(payload)?)),
        None => Ok(None),
    }
}

/// Parses an `MH2O` chunk payload into the `128 x 128` averaged vertex depth map (`0..=255`).
///
/// Active cells without depth data (`HeightUv`, missing vertices, or unknown format) receive `255`. Empty cells stay
/// `0`. Later layers overwrite earlier layers when they overlap.
///
/// # Arguments
///
/// * `payload` - Raw `MH2O` chunk payload (bytes after its 8-byte header).
///
/// # Returns
///
/// `128 * 128` depth bytes in row-major order (`y * 128 + x`).
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when headers, instances, or bitmaps are truncated or invalid.
pub fn parse_liquid_depths(payload: &[u8]) -> Result<Vec<u8>> {
    let (chunks, block_starts) = read_chunks(payload)?;
    let mut depths = vec![0_u8; CELLS_PER_SIDE * CELLS_PER_SIDE];
    for (chunk_index, raw_chunk) in chunks.iter().enumerate() {
        let chunk_x = chunk_index % CHUNKS_PER_SIDE;
        let chunk_y = chunk_index / CHUNKS_PER_SIDE;
        for raw in &raw_chunk.instances {
            let exists = read_raw_exists_mask(payload, raw.exists_at)?;
            let depth_map = instance_depth_map(payload, raw, &block_starts);
            let [x_off, y_off, width, height] = raw.rect.map(usize::from);
            let stride = width + 1;
            for ty in y_off..y_off + height {
                for tx in x_off..x_off + width {
                    if !tile_exists_chunk_relative(exists, tx, ty) {
                        continue;
                    }
                    let cell_depth = match depth_map {
                        None => 255_u8,
                        Some(map) => {
                            let lx = tx - x_off;
                            let ly = ty - y_off;
                            let row0 = ly * stride + lx;
                            let row1 = row0 + stride;
                            let avg = (f64::from(map[row0])
                                + f64::from(map[row0 + 1])
                                + f64::from(map[row1])
                                + f64::from(map[row1 + 1]))
                                / 4.0;
                            #[allow(
                                clippy::cast_possible_truncation,
                                clippy::cast_sign_loss,
                                reason = "average of four u8 values is in 0.0..=255.0"
                            )]
                            {
                                avg.round_ties_even() as u8
                            }
                        }
                    };
                    let x = chunk_x * TILES_PER_CHUNK_SIDE + tx;
                    let y = chunk_y * TILES_PER_CHUNK_SIDE + ty;
                    depths[y * CELLS_PER_SIDE + x] = cell_depth;
                }
            }
        }
    }
    Ok(depths)
}

/// Reads the `128 x 128` liquid depth map of a root `.adt` file.
///
/// # Arguments
///
/// * `root_adt` - Complete bytes of the root `.adt` file.
///
/// # Returns
///
/// `Ok(None)` when the file has no `MH2O` chunk, otherwise `128 * 128` depth bytes.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when chunk framing or `MH2O` payload data is malformed.
pub fn read_liquid_depths(root_adt: &[u8]) -> Result<Option<Vec<u8>>> {
    match find_chunk(root_adt, b"MH2O")? {
        Some(payload) => Ok(Some(parse_liquid_depths(payload)?)),
        None => Ok(None),
    }
}

/// Parses an `MH2O` chunk payload into one predominant liquid summary per `MCNK` map chunk.
///
/// Priority tier order is special > river > lake/spring > ocean > unknown; ties break by active cell count, then by
/// later layer index.
///
/// # Arguments
///
/// * `payload` - Raw `MH2O` chunk payload (bytes after its 8-byte header).
///
/// # Returns
///
/// 256 entries in row-major order (`chunk_y * 16 + chunk_x`).
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when headers, instances, or bitmaps are truncated or invalid.
pub fn parse_mh2o_chunks(payload: &[u8]) -> Result<Vec<Option<ChunkLiquid>>> {
    let (chunks, block_starts) = read_chunks(payload)?;
    let mut out = vec![None; CHUNK_COUNT];
    for (chunk_index, raw_chunk) in chunks.iter().enumerate() {
        let mut best: Option<((u8, usize, usize), ChunkLiquid)> = None;
        for (layer_idx, raw) in raw_chunk.instances.iter().enumerate() {
            let Some((active_count, summary)) =
                summarize_raw_instance(payload, raw, &block_starts)?
            else {
                continue;
            };
            let rank = (liquid_priority(raw.liquid_type), active_count, layer_idx);
            if best.as_ref().is_none_or(|(best_rank, _)| rank > *best_rank) {
                best = Some((rank, summary));
            }
        }
        out[chunk_index] = best.map(|(_, summary)| summary);
    }
    Ok(out)
}

/// Reads the 256 per-chunk `MH2O` liquid summaries of a root `.adt` file.
///
/// # Arguments
///
/// * `root_adt` - Complete bytes of the root `.adt` file.
///
/// # Returns
///
/// `Ok(None)` when the file has no `MH2O` chunk, otherwise the 256 summaries of [`parse_mh2o_chunks`].
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when chunk framing or `MH2O` payload data is malformed.
pub fn read_mh2o_chunks(root_adt: &[u8]) -> Result<Option<Vec<Option<ChunkLiquid>>>> {
    match find_chunk(root_adt, b"MH2O")? {
        Some(payload) => Ok(Some(parse_mh2o_chunks(payload)?)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::{LiquidInstance, VertexFormat, parse_mh2o};
    use crate::error::WowReadError;
    use crate::test_fixtures::{LeWriter, Xorshift64, assert_never_panics, chunk};

    const HEADERS_LEN: usize = 256 * 12;

    /// Bytes of the `MH2O` chunk header that precede the payload.
    const CHUNK_HEADER: usize = 8;

    /// Bytes of the `MVER` chunk (header and `u32` version) that precede the `MH2O` chunk.
    const MVER_CHUNK_LEN: usize = 12;

    /// One instance of the synthetic builder.
    #[derive(Clone)]
    struct InstanceSpec {
        liquid_type: u16,
        format_or_object: u16,
        min_height: f32,
        max_height: f32,
        rect: [u8; 4],
        exists: Option<Vec<u8>>,
        vertices: Option<Vec<u8>>,
    }

    impl InstanceSpec {
        /// A full 8 x 8 instance of type 1 with format 0, no bitmap and no vertex block.
        fn full() -> Self {
            Self {
                liquid_type: 1,
                format_or_object: 0,
                min_height: 5.0,
                max_height: 5.0,
                rect: [0, 0, 8, 8],
                exists: None,
                vertices: None,
            }
        }

        fn with_rect(mut self, rect: [u8; 4]) -> Self {
            self.rect = rect;
            self
        }

        fn with_format(mut self, value: u16) -> Self {
            self.format_or_object = value;
            self
        }

        fn with_exists(mut self, bitmap: &[u8]) -> Self {
            self.exists = Some(bitmap.to_vec());
            self
        }

        fn with_vertices(mut self, block: Vec<u8>) -> Self {
            self.vertices = Some(block);
            self
        }

        fn with_heights(mut self, min_height: f32, max_height: f32) -> Self {
            self.min_height = min_height;
            self.max_height = max_height;
            self
        }

        fn with_liquid_type(mut self, liquid_type: u16) -> Self {
            self.liquid_type = liquid_type;
            self
        }
    }

    /// One chunk of the synthetic builder.
    struct ChunkSpec {
        chunk: usize,
        instances: Vec<InstanceSpec>,
        attributes: Option<[u64; 2]>,
    }

    /// Height `base + index` for every vertex, as little-endian `f32`.
    fn height_bytes(count: usize, base: f32) -> Vec<u8> {
        let mut out = Vec::new();
        for index in 0..count {
            let step = f32::from(u8::try_from(index).unwrap());
            out.extend_from_slice(&(base + step).to_le_bytes());
        }
        out
    }

    /// A vertex block with `extra` filler bytes per vertex after the heights.
    fn vertex_block(count: usize, base: f32, extra: usize) -> Vec<u8> {
        let mut out = height_bytes(count, base);
        out.extend(std::iter::repeat_n(0xAB, count * extra));
        out
    }

    /// Builds a root ADT with an `MVER` and an `MH2O` chunk; blocks are laid out chunk by chunk, in list order.
    fn mh2o_chunks(specs: &[ChunkSpec]) -> Vec<u8> {
        let mut payload = vec![0u8; HEADERS_LEN];
        for spec in specs {
            let table_at = payload.len();
            let mut table = Vec::new();
            let mut blocks = Vec::new();
            let table_len = spec.instances.len() * 24;
            for instance in &spec.instances {
                let exists_at = match &instance.exists {
                    Some(bitmap) => {
                        let at = table_at + table_len + blocks.len();
                        blocks.extend_from_slice(bitmap);
                        at
                    }
                    None => 0,
                };
                let vertices_at = match &instance.vertices {
                    Some(block) => {
                        let at = table_at + table_len + blocks.len();
                        blocks.extend_from_slice(block);
                        at
                    }
                    None => 0,
                };
                let record = LeWriter::new()
                    .u16(instance.liquid_type)
                    .u16(instance.format_or_object)
                    .f32(instance.min_height)
                    .f32(instance.max_height)
                    .u8(instance.rect[0])
                    .u8(instance.rect[1])
                    .u8(instance.rect[2])
                    .u8(instance.rect[3])
                    .u32(u32::try_from(exists_at).unwrap())
                    .u32(u32::try_from(vertices_at).unwrap())
                    .finish();
                table.extend_from_slice(&record);
            }
            payload.extend_from_slice(&table);
            payload.extend_from_slice(&blocks);
            let attributes_at = match spec.attributes {
                Some([fishable, deep]) => {
                    let at = payload.len();
                    payload.extend_from_slice(&fishable.to_le_bytes());
                    payload.extend_from_slice(&deep.to_le_bytes());
                    at
                }
                None => 0,
            };
            let header = spec.chunk * 12;
            let values = [
                if spec.instances.is_empty() {
                    0
                } else {
                    table_at
                },
                spec.instances.len(),
                attributes_at,
            ];
            for (slot, value) in values.iter().enumerate() {
                let at = header + slot * 4;
                payload[at..at + 4].copy_from_slice(&u32::try_from(*value).unwrap().to_le_bytes());
            }
        }
        let mut file = chunk("MVER", &18u32.to_le_bytes());
        file.extend_from_slice(&chunk("MH2O", &payload));
        file
    }

    /// Builds a root ADT with all instances in chunk 0 and no attributes.
    fn mh2o(instances: &[InstanceSpec]) -> Vec<u8> {
        mh2o_chunks(&[ChunkSpec {
            chunk: 0,
            instances: instances.to_vec(),
            attributes: None,
        }])
    }

    /// Overwrites a `u32` of the `MH2O` payload.
    fn patch_u32(file: &mut [u8], payload_offset: usize, value: u32) {
        let at = MVER_CHUNK_LEN + CHUNK_HEADER + payload_offset;
        file[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn only_instance(file: &[u8]) -> LiquidInstance {
        let liquids = parse_mh2o(file).unwrap().unwrap();
        assert_eq!(liquids.instances.len(), 1);
        liquids.instances[0].clone()
    }

    fn is_format_error<T>(result: &crate::error::Result<T>) -> bool {
        matches!(&result, Err(WowReadError::Format(_)))
    }

    /// Compares two heights bit for bit.
    fn assert_height(actual: f32, expected: f32) {
        assert_eq!(actual.to_bits(), expected.to_bits());
    }

    /// Chunk-cell bit of `(row, col)`.
    fn cell(row: u32, col: u32) -> u64 {
        1u64 << (row * 8 + col)
    }

    #[test]
    fn a_file_without_mh2o_returns_none() {
        let file = chunk("MVER", &18u32.to_le_bytes());
        assert_eq!(parse_mh2o(&file).unwrap(), None);
    }

    #[test]
    fn a_truncated_framing_is_a_format_error() {
        let mut file = mh2o(&[InstanceSpec::full()]);
        file.truncate(file.len() - 1);
        assert!(is_format_error(&parse_mh2o(&file)));
    }

    #[test]
    fn a_payload_shorter_than_the_headers_is_a_format_error() {
        let file = chunk("MH2O", &[0u8; 100]);
        assert!(is_format_error(&parse_mh2o(&file)));
    }

    #[test]
    fn a_partial_rectangle_bitmap_is_relative_to_the_rectangle() {
        let spec = InstanceSpec::full()
            .with_rect([2, 1, 3, 2])
            .with_exists(&[0b10_1101]);
        let instance = only_instance(&mh2o(&[spec]));
        let expected = cell(1, 2) | cell(1, 4) | cell(2, 2) | cell(2, 4);
        assert_eq!(instance.exists, expected);
        // Read as chunk-absolute bits, the same byte would be a different set.
        assert_ne!(instance.exists, 0b10_1101);
    }

    #[test]
    fn an_exists_offset_of_zero_sets_exactly_the_rectangle() {
        let spec = InstanceSpec::full().with_rect([2, 1, 3, 2]);
        let instance = only_instance(&mh2o(&[spec]));
        let expected = (1..3)
            .flat_map(|row| (2..5).map(move |col| cell(row, col)))
            .fold(0, |mask, bit| mask | bit);
        assert_eq!(instance.exists, expected);
    }

    #[test]
    fn a_full_rectangle_with_a_bitmap_keeps_the_stored_bits() {
        let bitmap = 0x8000_0000_0000_0001u64.to_le_bytes();
        let spec = InstanceSpec::full().with_exists(&bitmap);
        let instance = only_instance(&mh2o(&[spec]));
        assert_eq!(instance.exists, 0x8000_0000_0000_0001);
    }

    #[test]
    fn a_rectangle_reaching_the_last_cell_is_accepted_and_one_cell_more_is_rejected() {
        let accepted = InstanceSpec::full().with_rect([5, 6, 3, 2]);
        assert!(parse_mh2o(&mh2o(&[accepted])).is_ok());
        let past_x = InstanceSpec::full().with_rect([6, 0, 3, 1]);
        assert!(is_format_error(&parse_mh2o(&mh2o(&[past_x]))));
        let past_y = InstanceSpec::full().with_rect([0, 7, 1, 2]);
        assert!(is_format_error(&parse_mh2o(&mh2o(&[past_y]))));
    }

    #[test]
    fn a_bitmap_of_exactly_ceil_w_h_over_8_bytes_is_enough() {
        // 3 x 3 = 9 cells = 2 bytes; the bitmap is the last block of the payload.
        let spec = InstanceSpec::full()
            .with_rect([0, 0, 3, 3])
            .with_exists(&[0xFF, 0x01]);
        let instance = only_instance(&mh2o(&[spec]));
        let expected = (0..3)
            .flat_map(|row| (0..3).map(move |col| cell(row, col)))
            .fold(0, |mask, bit| mask | bit);
        assert_eq!(instance.exists, expected);
    }

    #[test]
    fn a_bitmap_one_byte_short_of_the_payload_is_a_format_error() {
        let spec = InstanceSpec::full()
            .with_rect([0, 0, 3, 3])
            .with_exists(&[0xFF, 0x01]);
        let mut file = mh2o(&[spec]);
        let payload_len = file.len() - MVER_CHUNK_LEN - CHUNK_HEADER;
        // The bitmap is the last two bytes; point it at the last byte only.
        patch_u32(
            &mut file,
            HEADERS_LEN + 16,
            u32::try_from(payload_len - 1).unwrap(),
        );
        assert!(is_format_error(&parse_mh2o(&file)));
    }

    #[test]
    fn a_zero_width_rectangle_is_valid_and_empty() {
        let spec = InstanceSpec::full().with_rect([3, 3, 0, 4]);
        let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
        assert_eq!(liquids.instances[0].exists, 0);
        assert_eq!(liquids.stats.partial_rectangles, 1);
    }

    #[test]
    fn a_zero_height_rectangle_with_vertices_keeps_its_height_grid() {
        let spec = InstanceSpec::full()
            .with_rect([0, 2, 4, 0])
            .with_vertices(vertex_block(5, 10.0, 4));
        let instance = only_instance(&mh2o(&[spec]));
        assert_eq!(instance.exists, 0);
        assert_eq!(instance.heights.as_ref().map(Vec::len), Some(5));
    }

    #[test]
    fn lvf0_is_inferred_from_five_bytes_per_vertex() {
        let spec = InstanceSpec::full()
            .with_format(100)
            .with_vertices(vertex_block(81, 1.0, 1));
        let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
        let instance = &liquids.instances[0];
        assert_eq!(instance.format, Some(VertexFormat::HeightDepth));
        assert_eq!(instance.heights.as_ref().map(Vec::len), Some(81));
        assert_eq!(liquids.stats.inferred_formats, 1);
        assert_eq!(liquids.stats.inference_failures, 0);
    }

    #[test]
    fn lvf1_is_inferred_from_eight_bytes_per_vertex() {
        let spec = InstanceSpec::full()
            .with_format(100)
            .with_vertices(vertex_block(81, 1.0, 4));
        let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
        assert_eq!(liquids.instances[0].format, Some(VertexFormat::HeightUv));
        assert_eq!(liquids.stats.inferred_formats, 1);
    }

    #[test]
    fn lvf2_is_inferred_from_one_byte_per_vertex_and_has_no_heights() {
        let spec = InstanceSpec::full()
            .with_format(100)
            .with_heights(2.0, 4.0)
            .with_vertices(vec![7u8; 81]);
        let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
        let instance = &liquids.instances[0];
        assert_eq!(instance.format, Some(VertexFormat::DepthOnly));
        assert_eq!(instance.heights, None);
        assert_height(instance.surface_at(3, 3), 4.0);
        assert_eq!(liquids.stats.inferred_formats, 1);
        assert_eq!(liquids.stats.no_vertex_data_min_ne_max, 1);
    }

    #[test]
    fn lvf3_is_inferred_from_nine_bytes_per_vertex() {
        let spec = InstanceSpec::full()
            .with_format(100)
            .with_vertices(vertex_block(81, 1.0, 5));
        let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
        assert_eq!(
            liquids.instances[0].format,
            Some(VertexFormat::HeightUvDepth)
        );
        assert_eq!(liquids.stats.inferred_formats, 1);
    }

    #[test]
    fn an_explicit_format_below_42_is_taken_as_given() {
        let spec = InstanceSpec::full()
            .with_format(1)
            .with_vertices(vertex_block(81, 1.0, 4));
        let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
        let instance = &liquids.instances[0];
        assert_eq!(instance.format, Some(VertexFormat::HeightUv));
        assert_eq!(instance.liquid_object, None);
        assert_eq!(liquids.stats.inferred_formats, 0);
    }

    #[test]
    fn an_explicit_depth_only_format_has_no_heights() {
        let spec = InstanceSpec::full()
            .with_format(2)
            .with_vertices(vec![0u8; 81]);
        let instance = only_instance(&mh2o(&[spec]));
        assert_eq!(instance.format, Some(VertexFormat::DepthOnly));
        assert_eq!(instance.heights, None);
    }

    #[test]
    fn a_format_value_from_4_to_41_is_an_inference_failure() {
        let specs = [4u16, 41].map(|value| {
            InstanceSpec::full()
                .with_format(value)
                .with_vertices(vertex_block(81, 1.0, 1))
        });
        let mut counted = 0;
        for spec in specs {
            let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
            assert_eq!(liquids.instances[0].format, None);
            assert_eq!(liquids.instances[0].heights, None);
            counted += liquids.stats.inference_failures;
        }
        assert_eq!(counted, 2);
    }

    #[test]
    fn a_block_length_that_is_not_a_multiple_of_the_vertex_count_is_an_inference_failure() {
        let mut block = vertex_block(81, 1.0, 1);
        block.push(0);
        let spec = InstanceSpec::full().with_format(100).with_vertices(block);
        let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
        assert_eq!(liquids.instances[0].format, None);
        assert_eq!(liquids.instances[0].heights, None);
        assert_eq!(liquids.stats.inference_failures, 1);
        assert_eq!(liquids.stats.inferred_formats, 0);
    }

    #[test]
    fn a_per_vertex_size_outside_the_four_layouts_is_an_inference_failure() {
        let spec = InstanceSpec::full()
            .with_format(100)
            .with_vertices(vec![0u8; 81 * 6]);
        let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
        assert_eq!(liquids.stats.inference_failures, 1);
    }

    #[test]
    fn any_other_per_vertex_size_is_an_inference_failure() {
        for size in [0usize, 2, 3, 4, 6, 7, 10, 16] {
            let spec = InstanceSpec::full()
                .with_format(100)
                .with_vertices(vec![0u8; 81 * size]);
            let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
            assert_eq!(liquids.instances[0].format, None, "size {size}");
            assert_eq!(liquids.instances[0].heights, None, "size {size}");
            assert_eq!(liquids.stats.inference_failures, 1, "size {size}");
            assert_eq!(liquids.stats.inferred_formats, 0, "size {size}");
        }
    }

    #[test]
    fn corner_height_is_none_outside_the_rectangle_in_every_build() {
        let spec = InstanceSpec::full()
            .with_rect([0, 0, 2, 2])
            .with_format(0)
            .with_heights(1.0, 9.0)
            .with_vertices(vertex_block(9, 100.0, 1));
        let instance = only_instance(&mh2o(&[spec]));
        assert_eq!(instance.corner_height(0, 3), None);
        assert_eq!(instance.corner_height(3, 0), None);
        assert_eq!(instance.corner_height(9, 9), None);
        assert_height(instance.corner_height(1, 1).unwrap(), 104.0);
        assert_height(instance.corner_height(2, 2).unwrap(), 108.0);
    }

    #[test]
    fn an_object_id_without_a_vertex_block_has_no_format_and_surface_is_max_height() {
        let spec = InstanceSpec::full().with_format(42).with_heights(1.0, 3.0);
        let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
        let instance = &liquids.instances[0];
        assert_eq!(instance.liquid_object, Some(42));
        assert_eq!(instance.format, None);
        assert_eq!(instance.heights, None);
        assert_height(instance.surface_at(4, 4), 3.0);
        assert_eq!(liquids.stats.no_vertex_data_min_ne_max, 1);
        assert_eq!(liquids.stats.inference_failures, 1);
    }

    #[test]
    fn an_explicit_format_without_a_vertex_block_counts_only_the_height_gap() {
        let spec = InstanceSpec::full().with_format(0).with_heights(1.0, 3.0);
        let liquids = parse_mh2o(&mh2o(&[spec])).unwrap().unwrap();
        assert_eq!(liquids.instances[0].format, Some(VertexFormat::HeightDepth));
        assert_height(liquids.instances[0].surface_at(0, 0), 3.0);
        assert_eq!(liquids.stats.no_vertex_data_min_ne_max, 1);
        assert_eq!(liquids.stats.inference_failures, 0);
    }

    #[test]
    fn equal_min_and_max_without_vertices_is_not_counted() {
        let liquids = parse_mh2o(&mh2o(&[InstanceSpec::full()])).unwrap().unwrap();
        assert_eq!(liquids.stats.no_vertex_data_min_ne_max, 0);
    }

    #[test]
    fn block_lengths_are_measured_to_the_next_block_of_the_whole_payload() {
        // Chunk 3 comes first in the file and chunk 1 after it: a per-chunk block set would measure the vertex block
        // of chunk 3 to the end of the payload and report a wrong size.
        let first = InstanceSpec::full()
            .with_format(100)
            .with_vertices(vertex_block(81, 1.0, 1));
        let second = InstanceSpec::full()
            .with_format(100)
            .with_vertices(vertex_block(81, 2.0, 4));
        let file = mh2o_chunks(&[
            ChunkSpec {
                chunk: 3,
                instances: vec![first],
                attributes: None,
            },
            ChunkSpec {
                chunk: 1,
                instances: vec![second],
                attributes: None,
            },
        ]);
        let liquids = parse_mh2o(&file).unwrap().unwrap();
        assert_eq!(liquids.stats.inference_failures, 0);
        assert_eq!(liquids.stats.inferred_formats, 2);
        assert_eq!(liquids.instances[0].chunk, 1);
        assert_eq!(liquids.instances[0].format, Some(VertexFormat::HeightUv));
        assert_eq!(liquids.instances[1].chunk, 3);
        assert_eq!(liquids.instances[1].format, Some(VertexFormat::HeightDepth));
    }

    #[test]
    fn two_layers_of_one_chunk_are_both_returned() {
        let file = mh2o(&[
            InstanceSpec::full(),
            InstanceSpec::full().with_rect([1, 1, 2, 2]),
        ]);
        let liquids = parse_mh2o(&file).unwrap().unwrap();
        let layers: Vec<(u8, u8)> = liquids
            .instances
            .iter()
            .map(|i| (i.chunk, i.layer))
            .collect();
        assert_eq!(layers, vec![(0, 0), (0, 1)]);
        assert_eq!(liquids.stats.multi_layer_chunks, 1);
        assert_eq!(liquids.stats.instances, 2);
        assert_eq!(liquids.stats.partial_rectangles, 1);
        // Counted once per chunk, not once per instance.
        assert_eq!(liquids.stats.absent_attributes, 1);
    }

    #[test]
    fn the_chunk_index_is_index_y_times_16_plus_index_x() {
        let file = mh2o_chunks(&[ChunkSpec {
            chunk: 2 * 16 + 5,
            instances: vec![InstanceSpec::full()],
            attributes: None,
        }]);
        assert_eq!(only_instance(&file).chunk, 37);
    }

    #[test]
    fn an_attribute_offset_of_zero_gives_none_and_is_counted() {
        let liquids = parse_mh2o(&mh2o(&[InstanceSpec::full()])).unwrap().unwrap();
        assert_eq!(liquids.instances[0].attributes, None);
        assert_eq!(liquids.stats.absent_attributes, 1);
    }

    #[test]
    fn attribute_masks_are_returned_as_stored_for_every_layer() {
        let file = mh2o_chunks(&[ChunkSpec {
            chunk: 0,
            instances: vec![InstanceSpec::full(), InstanceSpec::full()],
            attributes: Some([0x0F, 1u64 << 63 | 1 << 9]),
        }]);
        let liquids = parse_mh2o(&file).unwrap().unwrap();
        assert_eq!(liquids.stats.absent_attributes, 0);
        for instance in &liquids.instances {
            let attributes = instance.attributes.unwrap();
            assert_eq!(attributes.fishable, 0x0F);
            assert_eq!(attributes.deep, 1u64 << 63 | 1 << 9);
        }
    }

    #[test]
    fn a_chunk_without_instances_is_not_an_absent_attribute() {
        let file = mh2o_chunks(&[ChunkSpec {
            chunk: 0,
            instances: Vec::new(),
            attributes: None,
        }]);
        let liquids = parse_mh2o(&file).unwrap().unwrap();
        assert!(liquids.instances.is_empty());
        assert_eq!(liquids.stats.absent_attributes, 0);
    }

    #[test]
    fn surface_at_indexes_the_heights_of_a_partial_rectangle() {
        let spec = InstanceSpec::full()
            .with_rect([2, 1, 3, 2])
            .with_format(0)
            .with_vertices(vertex_block(12, 100.0, 1));
        let instance = only_instance(&mh2o(&[spec]));
        assert_height(instance.surface_at(0, 0), 100.0);
        assert_height(instance.surface_at(0, 3), 103.0);
        assert_height(instance.surface_at(1, 2), 106.0);
        assert_height(instance.surface_at(2, 3), 111.0);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "outside")]
    fn surface_at_outside_the_rectangle_asserts_in_debug_builds() {
        let instance = only_instance(&mh2o(&[InstanceSpec::full()]));
        let _ = instance.surface_at(9, 0);
    }

    #[cfg(not(debug_assertions))]
    #[test]
    fn surface_at_outside_the_rectangle_returns_max_height_in_release_builds() {
        let instance = only_instance(&mh2o(&[InstanceSpec::full().with_heights(1.0, 2.0)]));
        assert_height(instance.surface_at(9, 0), 2.0);
    }

    #[test]
    fn an_object_id_on_a_partial_rectangle_is_counted() {
        let partial = InstanceSpec::full().with_format(60).with_rect([0, 0, 4, 4]);
        let full = InstanceSpec::full().with_format(60);
        let liquids = parse_mh2o(&mh2o(&[partial, full])).unwrap().unwrap();
        assert_eq!(liquids.stats.object_id_non_full_rect, 1);
        assert_eq!(liquids.instances[0].liquid_object, Some(60));
    }

    #[test]
    fn liquid_type_0xffff_is_a_format_error() {
        let mut spec = InstanceSpec::full();
        spec.liquid_type = 0xFFFF;
        assert!(is_format_error(&parse_mh2o(&mh2o(&[spec]))));
    }

    #[test]
    fn an_instance_table_past_the_payload_is_a_format_error() {
        let mut file = mh2o(&[InstanceSpec::full()]);
        patch_u32(&mut file, 0, 0x00FF_0000);
        assert!(is_format_error(&parse_mh2o(&file)));
    }

    #[test]
    fn layers_without_an_instance_table_are_a_format_error() {
        let mut file = mh2o(&[InstanceSpec::full()]);
        patch_u32(&mut file, 0, 0);
        assert!(is_format_error(&parse_mh2o(&file)));
    }

    #[test]
    fn a_layer_count_larger_than_the_table_is_a_format_error() {
        let mut file = mh2o(&[InstanceSpec::full()]);
        patch_u32(&mut file, 4, u32::MAX);
        assert!(is_format_error(&parse_mh2o(&file)));
    }

    #[test]
    fn a_vertex_block_past_the_payload_is_a_format_error() {
        let spec = InstanceSpec::full()
            .with_format(0)
            .with_vertices(vertex_block(81, 1.0, 1));
        let mut file = mh2o(&[spec]);
        // Instance record 0 starts at HEADERS_LEN; its vertex offset is at +20.
        patch_u32(&mut file, HEADERS_LEN + 20, 0x00FF_0000);
        assert!(is_format_error(&parse_mh2o(&file)));
    }

    #[test]
    fn an_explicit_format_with_a_short_vertex_block_is_a_format_error() {
        let spec = InstanceSpec::full()
            .with_format(3)
            .with_vertices(vertex_block(81, 1.0, 1));
        assert!(is_format_error(&parse_mh2o(&mh2o(&[spec]))));
    }

    #[test]
    fn an_attribute_block_past_the_payload_is_a_format_error() {
        let mut file = mh2o(&[InstanceSpec::full()]);
        patch_u32(&mut file, 8, 0x00FF_0000);
        assert!(is_format_error(&parse_mh2o(&file)));
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "outside")]
    fn surface_at_past_the_last_column_asserts_in_debug_builds() {
        let instance = only_instance(&mh2o(&[InstanceSpec::full()]));
        let _ = instance.surface_at(0, 9);
    }

    #[cfg(not(debug_assertions))]
    #[test]
    fn surface_at_outside_a_rectangle_with_heights_returns_max_height_in_release_builds() {
        let spec = InstanceSpec::full()
            .with_rect([0, 0, 2, 2])
            .with_format(0)
            .with_heights(1.0, 9.0)
            .with_vertices(vertex_block(9, 100.0, 1));
        let instance = only_instance(&mh2o(&[spec]));
        assert_height(instance.surface_at(0, 3), 9.0);
        assert_height(instance.surface_at(3, 0), 9.0);
        assert_height(instance.surface_at(1, 1), 104.0);
    }

    #[test]
    fn a_single_layer_chunk_is_not_multi_layer() {
        let liquids = parse_mh2o(&mh2o(&[InstanceSpec::full()])).unwrap().unwrap();
        assert_eq!(liquids.stats.multi_layer_chunks, 0);
    }

    #[test]
    fn an_object_id_on_a_full_rectangle_or_a_format_on_a_partial_one_is_not_counted() {
        let object_on_full = InstanceSpec::full().with_format(60);
        let format_on_partial = InstanceSpec::full().with_format(0).with_rect([0, 0, 4, 4]);
        let liquids = parse_mh2o(&mh2o(&[object_on_full, format_on_partial]))
            .unwrap()
            .unwrap();
        assert_eq!(liquids.stats.partial_rectangles, 1);
        assert_eq!(liquids.stats.object_id_non_full_rect, 0);
    }

    #[test]
    fn a_vertex_block_followed_by_its_chunk_attribute_block_is_inferred() {
        let spec = InstanceSpec::full()
            .with_format(100)
            .with_vertices(vertex_block(81, 1.0, 1));
        let file = mh2o_chunks(&[ChunkSpec {
            chunk: 0,
            instances: vec![spec],
            attributes: Some([1, 2]),
        }]);
        let liquids = parse_mh2o(&file).unwrap().unwrap();
        assert_eq!(liquids.stats.inference_failures, 0);
        assert_eq!(liquids.instances[0].format, Some(VertexFormat::HeightDepth));
    }

    #[test]
    fn a_vertex_block_followed_by_the_next_layer_exists_bitmap_is_inferred() {
        let first = InstanceSpec::full()
            .with_format(100)
            .with_vertices(vertex_block(81, 1.0, 1));
        let second = InstanceSpec::full()
            .with_rect([0, 0, 2, 2])
            .with_exists(&[0b1111]);
        let liquids = parse_mh2o(&mh2o(&[first, second])).unwrap().unwrap();
        assert_eq!(liquids.stats.inference_failures, 0);
        assert_eq!(liquids.instances[0].format, Some(VertexFormat::HeightDepth));
    }

    #[test]
    fn a_vertex_block_followed_by_the_next_layer_vertex_block_is_inferred() {
        let first = InstanceSpec::full()
            .with_format(100)
            .with_vertices(vertex_block(81, 1.0, 1));
        let second = InstanceSpec::full()
            .with_format(100)
            .with_vertices(vertex_block(81, 1.0, 4));
        let liquids = parse_mh2o(&mh2o(&[first, second])).unwrap().unwrap();
        assert_eq!(liquids.stats.inference_failures, 0);
        assert_eq!(liquids.instances[0].format, Some(VertexFormat::HeightDepth));
        assert_eq!(liquids.instances[1].format, Some(VertexFormat::HeightUv));
    }

    #[test]
    fn lvf1_and_lvf3_read_their_heights_from_the_start_of_the_block() {
        for extra in [4usize, 5] {
            let spec = InstanceSpec::full()
                .with_format(100)
                .with_vertices(vertex_block(81, 10.0, extra));
            let instance = only_instance(&mh2o(&[spec]));
            assert_height(instance.surface_at(0, 0), 10.0);
            assert_height(instance.surface_at(8, 8), 90.0);
        }
    }

    #[test]
    fn a_layer_index_above_255_is_a_format_error() {
        // Layer indices 0 to 255 fit a u8; the 257th instance does not.
        let fits = vec![InstanceSpec::full(); 256];
        assert!(parse_mh2o(&mh2o(&fits)).is_ok());
        let too_many = vec![InstanceSpec::full(); 257];
        assert!(is_format_error(&parse_mh2o(&mh2o(&too_many))));
    }

    #[test]
    fn results_compare_and_clone() {
        let liquids = parse_mh2o(&mh2o(&[InstanceSpec::full()])).unwrap().unwrap();
        assert_eq!(liquids.clone(), liquids);
        assert!(!format!("{liquids:?}").is_empty());
    }

    #[test]
    fn mutated_files_never_panic() {
        let valid = mh2o_chunks(&[
            ChunkSpec {
                chunk: 0,
                instances: vec![
                    InstanceSpec::full()
                        .with_format(100)
                        .with_vertices(vertex_block(81, 1.0, 4)),
                    InstanceSpec::full()
                        .with_rect([2, 1, 3, 2])
                        .with_exists(&[0b10_1101])
                        .with_vertices(vertex_block(12, 1.0, 1)),
                ],
                attributes: Some([1, 2]),
            },
            ChunkSpec {
                chunk: 200,
                instances: vec![
                    InstanceSpec::full()
                        .with_format(2)
                        .with_vertices(vec![1u8; 81]),
                ],
                attributes: None,
            },
        ]);
        assert!(parse_mh2o(&valid).is_ok());
        assert_never_panics("parse_mh2o", 0x4D48_324F, 10_000, &valid, parse_mh2o);
    }

    #[test]
    fn random_rectangles_map_relative_bits_to_chunk_bits() {
        let seed = 0x5052_4F50u64;
        let mut rng = Xorshift64::new(seed);
        for case in 0..5_000 {
            let x = rng.below(9);
            let y = rng.below(9);
            let width = rng.below(9 - x);
            let height = rng.below(9 - y);
            let byte_count = (width * height).div_ceil(8);
            let bitmap: Vec<u8> = (0..byte_count)
                .map(|_| (rng.next_u64() & 0xFF) as u8)
                .collect();
            let rect = [x, y, width, height].map(|value| u8::try_from(value).unwrap());
            let mut spec = InstanceSpec::full().with_rect(rect);
            if byte_count > 0 {
                spec = spec.with_exists(&bitmap);
            }
            let instance = only_instance(&mh2o(&[spec]));
            let mut rectangle_mask = 0u64;
            for row in y..y + height {
                for col in x..x + width {
                    rectangle_mask |= 1u64 << (row * 8 + col);
                }
            }
            let used_bits: u32 = (0..width * height)
                .map(|bit| u32::from((bitmap[bit / 8] >> (bit % 8)) & 1))
                .sum();
            assert_eq!(
                instance.exists & !rectangle_mask,
                0,
                "a chunk bit lies outside the rectangle (seed {seed}, case {case})"
            );
            let expected_count = if byte_count == 0 { 0 } else { used_bits };
            assert_eq!(
                instance.exists.count_ones(),
                expected_count,
                "popcount differs (seed {seed}, case {case})"
            );
        }
    }

    fn mh2o_payload(file: &[u8]) -> &[u8] {
        &file[MVER_CHUNK_LEN + CHUNK_HEADER..]
    }

    #[test]
    fn liquid_cells_and_readers_handle_absent_chunk_and_layer_overwrite() {
        let no_mh2o = chunk("MVER", &18u32.to_le_bytes());
        assert_eq!(super::read_liquid_cells(&no_mh2o).unwrap(), None);
        assert_eq!(super::read_liquid_depths(&no_mh2o).unwrap(), None);
        assert_eq!(super::read_mh2o_chunks(&no_mh2o).unwrap(), None);

        // Two overlapping layers in chunk 0: layer 0 covers (0,0), layer 1 overwrites it.
        let mask = 1_u64.to_le_bytes();
        let file = mh2o(&[
            InstanceSpec::full()
                .with_liquid_type(1)
                .with_rect([0, 0, 2, 2])
                .with_exists(&mask),
            InstanceSpec::full()
                .with_liquid_type(4)
                .with_rect([0, 0, 2, 2])
                .with_exists(&mask),
        ]);
        let cells = super::parse_liquid_cells(mh2o_payload(&file)).unwrap();
        assert_eq!(cells.len(), super::CELLS_PER_SIDE * super::CELLS_PER_SIDE);
        assert_eq!(cells[0], 4);
        assert_eq!(cells[1], super::NO_LIQUID);
        assert_eq!(super::read_liquid_cells(&file).unwrap().unwrap(), cells);
    }

    #[test]
    fn liquid_depths_average_vertices_and_default_missing_depth_to_255() {
        // HeightDepth (0) on a 1x1 rect has 4 height floats (16 B) followed by 4 depth bytes.
        let mut hd_vertices = vec![0u8; 16];
        hd_vertices.extend_from_slice(&[10, 20, 30, 41]);
        // HeightUv (1) carries no depth bytes -> active cell gets 255.
        let uv_vertices = vec![0u8; 4 * 8];
        // DepthOnly (2) has 4 depth bytes directly at offset 0.
        let depth_only_vertices = vec![40u8, 40, 40, 40];

        let mask = 1_u64.to_le_bytes();
        let file = mh2o_chunks(&[
            ChunkSpec {
                chunk: 0,
                instances: vec![
                    InstanceSpec::full()
                        .with_liquid_type(1)
                        .with_format(0)
                        .with_rect([0, 0, 1, 1])
                        .with_exists(&mask)
                        .with_vertices(hd_vertices),
                ],
                attributes: None,
            },
            ChunkSpec {
                chunk: 1,
                instances: vec![
                    InstanceSpec::full()
                        .with_liquid_type(1)
                        .with_format(1)
                        .with_rect([0, 0, 1, 1])
                        .with_exists(&mask)
                        .with_vertices(uv_vertices),
                ],
                attributes: None,
            },
            ChunkSpec {
                chunk: 2,
                instances: vec![
                    InstanceSpec::full()
                        .with_liquid_type(1)
                        .with_format(2)
                        .with_rect([0, 0, 1, 1])
                        .with_exists(&mask)
                        .with_vertices(depth_only_vertices),
                ],
                attributes: None,
            },
        ]);
        let depths = super::parse_liquid_depths(mh2o_payload(&file)).unwrap();
        assert_eq!(depths.len(), super::CELLS_PER_SIDE * super::CELLS_PER_SIDE);
        // avg(10, 20, 30, 41) = 25.25 -> 25.
        assert_eq!(depths[0], 25);
        // chunk 1 starts at cell x = 8 -> HeightUv defaults to 255.
        assert_eq!(depths[8], 255);
        // chunk 2 starts at cell x = 16 -> DepthOnly averages to 40.
        assert_eq!(depths[16], 40);
        // Empty cell stays 0.
        assert_eq!(depths[1], 0);
        assert_eq!(super::read_liquid_depths(&file).unwrap().unwrap(), depths);
    }

    #[test]
    fn mh2o_chunks_rank_priority_ties_and_fit_plane_gradient() {
        // Sloped plane h(x, y) = 10.0 + 2.0 * x - 3.0 * y over a 1x1 rect (4 vertices).
        let heights: [f32; 4] = [10.0, 12.0, 7.0, 9.0];
        let mut verts = Vec::with_capacity(16 + 4);
        for h in heights {
            verts.extend_from_slice(&h.to_le_bytes());
        }
        verts.extend_from_slice(&[50u8; 4]);

        let mask_2x2 = 0x0303_u64.to_le_bytes();
        let mask_1x1 = 1_u64.to_le_bytes();
        let file = mh2o_chunks(&[
            ChunkSpec {
                chunk: 0,
                instances: vec![
                    // Ocean (type 1250, priority 1) covering 4 cells.
                    InstanceSpec::full()
                        .with_liquid_type(1250)
                        .with_rect([0, 0, 2, 2])
                        .with_exists(&mask_2x2),
                    // River (type 1288, priority 3) covering 1 cell -> wins over ocean.
                    InstanceSpec::full()
                        .with_liquid_type(1288)
                        .with_format(0)
                        .with_heights(7.0, 12.0)
                        .with_rect([0, 0, 1, 1])
                        .with_exists(&mask_1x1)
                        .with_vertices(verts),
                ],
                attributes: None,
            },
            ChunkSpec {
                chunk: 1,
                instances: vec![
                    // Same tier (type 1288), tie on active_count (1): later layer wins.
                    InstanceSpec::full()
                        .with_liquid_type(1288)
                        .with_heights(5.0, 5.0)
                        .with_rect([0, 0, 1, 1])
                        .with_exists(&mask_1x1),
                    InstanceSpec::full()
                        .with_liquid_type(1288)
                        .with_heights(9.0, 9.0)
                        .with_rect([0, 0, 1, 1])
                        .with_exists(&mask_1x1),
                ],
                attributes: None,
            },
        ]);
        let chunks = super::parse_mh2o_chunks(mh2o_payload(&file)).unwrap();
        assert_eq!(chunks.len(), 256);
        let c0 = chunks[0].expect("chunk 0 has river");
        assert_eq!(c0.liquid_type, 1288);
        assert!((c0.mean_height - 9.5).abs() < 1e-6);
        // grad_x = -dh/dx = -2.0, grad_y = -dh/dy = +3.0.
        assert!((c0.grad_x - (-2.0)).abs() < 1e-5);
        assert!((c0.grad_y - 3.0).abs() < 1e-5);

        let c1 = chunks[1].expect("chunk 1 has winning later layer");
        assert!((c1.mean_height - 9.0).abs() < 1e-6);
        assert!(chunks[2].is_none());
        assert_eq!(super::read_mh2o_chunks(&file).unwrap().unwrap(), chunks);
    }
}
