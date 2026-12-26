//! Low-poly building and world-object meshes: the `buildings` stage's transforms and encoders.
//!
//! The stage reads each map's WMO and M2 placements, simplifies their meshes, transforms them into the shared world
//! frame and writes one `WMB2` tile per world ADT plus `3d/index.json`. This module holds the pure part:
//! - [`mesh`]: height compensation, clustering simplification, face normals, the `WMB2` encoder, the placement transform
//!   that buckets triangles per world ADT, and the M2 geometry rules;
//! - [`texture`]: average colour, the export decision for `3d/tex/{fdid}.webp`, and the WebP encoding of an export;
//! - [`resample`]: the 8-bit Lanczos resize that Pillow applies to the exported textures;
//! - [`cache`]: an LRU cache bounded by a byte budget, for the parsed WMO and M2 assets;
//! - [`path`]: the path keyword filter that tells vegetation from props.
//!
//! Every constant keeps the value of the Python importer (`importer/src/wowmap_import/buildings.py`).

pub mod cache;
pub mod chunks;
pub mod mesh;
pub mod path;
pub mod resample;
pub mod texture;
pub mod wmb;

/// Magic of the `WMB2` tile format.
pub const WMB_MAGIC: [u8; 4] = *b"WMB2";

/// Version written in the `WMB2` v2 header. The engine decoder reads versions 2 and 3.
pub const WMB_VERSION: u32 = 2;

/// Version written in the `WMB2` v3 header (meshopt-compressed vertex and index streams).
pub const WMB_VERSION_V3: u32 = 3;

/// Version of the `3d/index.json` schema the importer writes and the engine reads.
///
/// The index describes its own schema, not the binary tile format: tiles declare their version in their own header.
pub const BUILDINGS_INDEX_VERSION: u32 = 3;

/// Size in bytes of the base `WMB2` header: magic, version, vertex count and batch count.
pub const WMB_HEADER_LEN: usize = 16;

/// Size in bytes of the `WMB2` v3 extension header: index count, stream byte lengths and flags.
pub const WMB_V3_EXT_HEADER_LEN: usize = 16;

/// `WMB2` v3 header flag bit 0: textures are exported as KTX2 (`1`) rather than WebP (`0`).
pub const WMB_V3_FLAG_KTX2: u32 = 1;

/// Size in bytes of one `WMB2` batch record: texture `FileDataID`, first vertex and vertex count.
pub const WMB_BATCH_LEN: usize = 12;

/// Size in bytes of one `WMB2` vertex record.
pub const WMB_VERTEX_STRIDE: usize = 28;

/// Batch flag reserved for foliage. Not set by the buildings stage.
pub const WMB_BATCH_FLAG_FOLIAGE: u32 = 0x8000_0000;

/// Longest side, in pixels, of an exported building texture.
pub const BUILDING_TEX_MAX_SIZE: u32 = 512;

/// WebP quality of an opaque texture export (RGB), on the 0 to 100 scale.
pub const BUILDING_TEX_WEBP_QUALITY: f32 = 80.0;

/// WebP quality of an alpha texture export (RGBA), on the 0 to 100 scale.
pub const BUILDING_TEX_ALPHA_WEBP_QUALITY: f32 = 85.0;

/// Voxel side, in yards, of the clustering simplification.
pub const DEFAULT_CLUSTER_CELL_YARDS: f64 = 1.0;

/// Colour of a material whose texture is missing or unreadable.
pub const FALLBACK_MATERIAL_RGB: [u8; 3] = [152, 148, 140];

/// Colour of lava liquid.
pub const WMO_LIQUID_COLOR_LAVA: [u8; 3] = [232, 92, 24];

/// Colour of slime liquid.
pub const WMO_LIQUID_COLOR_SLIME: [u8; 3] = [76, 148, 52];

/// Colour of water liquid, and of any liquid type that is not lava or slime.
pub const WMO_LIQUID_COLOR_WATER: [u8; 3] = [44, 124, 158];

/// `LiquidType.db2` ids that render as lava.
pub const WMO_LAVA_LIQUID_TYPES: &[u32] = &[3, 7, 11, 19, 1174, 1177, 1267, 1295];

/// `LiquidType.db2` ids that render as slime.
pub const WMO_SLIME_LIQUID_TYPES: &[u32] = &[
    4, 8, 12, 15, 20, 21, 1268, 1269, 1341, 1345, 1347, 1348, 1349,
];

/// Triangle count above which a LOD0 group or an M2 skin is simplified.
pub const CLUSTERING_MIN_TRIANGLES: usize = 200;

/// Lowest vertex height kept, in yards, after the terrain offset.
pub const MIN_BUILDING_Z_YARDS: f32 = -10.0;

/// Smallest M2 extent, in yards, that is baked.
pub const MIN_M2_EXTENT_YARDS: f64 = 4.5;

/// Terrain exaggeration that the engine applies. Heights above the anchor are scaled by its inverse.
pub const TERRAIN_EXAGGERATION_COMPENSATION: f64 = 0.55;

/// Horizontal extent, in yards, from which a WMO is a mega-city and keeps its heights unboosted.
pub const MEGA_WMO_EXTENT_YARDS: f64 = 250.0;

/// Liquid colour for a `LiquidType.db2` id.
///
/// Lava and slime ids have their own colours. Every other id, including unknown ones, is water.
///
/// # Arguments
///
/// * `liquid_type` - The `LiquidType.db2` id from the `MOGP` header.
///
/// # Returns
///
/// The `[r, g, b]` colour.
#[must_use]
pub fn wmo_liquid_rgb(liquid_type: u32) -> [u8; 3] {
    if WMO_LAVA_LIQUID_TYPES.contains(&liquid_type) {
        WMO_LIQUID_COLOR_LAVA
    } else if WMO_SLIME_LIQUID_TYPES.contains(&liquid_type) {
        WMO_LIQUID_COLOR_SLIME
    } else {
        WMO_LIQUID_COLOR_WATER
    }
}
