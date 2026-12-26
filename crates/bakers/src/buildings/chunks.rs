//! 4x4 ADT chunk packing for `WMB2` v3 building meshes.
//!
//! The `buildings` stage writes one `WMB2` v3 tile per world ADT. At mid zoom the engine draws one mesh per 4x4 group of
//! ADTs instead, listed in `3d/index.json` as `chunks`. This module holds the pure part: group the ADTs into chunks, merge
//! the batches of several tiles by texture `FileDataID`, and encode the result as one v3 tile. The directory walk and the
//! `index.json` update stay in the CLI.
//!
//! Merging is lossless: vertex records already hold world-normalised horizontal positions, so concatenating the tiles of
//! one chunk keeps their world position, and the engine subtracts the chunk origin only when it uploads the mesh.

use std::collections::BTreeMap;

use super::wmb::{WmbTileBatches, encode_wmb_v3_records};
use super::{WMB_V3_FLAG_KTX2, WMB_VERTEX_STRIDE};
use crate::error::EncodeError;

/// Number of ADTs per chunk side.
pub const CHUNK_ADTS: i32 = 4;

/// Computes the chunk column and row that hold one world ADT.
///
/// The division rounds towards negative infinity, so an ADT keeps the same chunk on both sides of the world origin.
///
/// # Arguments
///
/// * `wx` - World ADT column.
/// * `wy` - World ADT row.
///
/// # Returns
///
/// The `(cx, cy)` chunk coordinates.
#[must_use]
pub fn chunk_key(wx: i32, wy: i32) -> (i32, i32) {
    (wx.div_euclid(CHUNK_ADTS), wy.div_euclid(CHUNK_ADTS))
}

/// Merges the batches of several tiles into one `WMB2` v3 chunk.
///
/// Batches that share a texture `FileDataID` are concatenated in tile order and the result is sorted by `FileDataID`, so
/// one texture is one batch. The chunk is flagged for KTX2 textures when any source tile is, because a chunk shares one
/// texture format across all of its batches.
///
/// # Arguments
///
/// * `tiles` - The decoded tiles of the chunk, in any order.
///
/// # Returns
///
/// The complete v3 chunk bytes; the empty 16-byte v3 header when there are no batches.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when a batch payload is not a whole number of corners or a count overflows `u32`
/// (see [`encode_wmb_v3_records`]).
pub fn merge_wmb_tiles(tiles: &[WmbTileBatches]) -> Result<Vec<u8>, EncodeError> {
    let use_ktx2 = tiles.iter().any(|tile| tile.flags & WMB_V3_FLAG_KTX2 != 0);
    let mut by_fdid: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    for tile in tiles {
        for batch in &tile.batches {
            by_fdid
                .entry(batch.texture_fdid)
                .or_default()
                .extend_from_slice(&batch.records);
        }
    }

    let mut records: Vec<u8> = Vec::new();
    let mut triangle_fdids: Vec<u32> = Vec::new();
    for (fdid, payload) in &by_fdid {
        triangle_fdids.extend(std::iter::repeat_n(
            *fdid,
            payload.len() / WMB_VERTEX_STRIDE / 3,
        ));
        records.extend_from_slice(payload);
    }
    encode_wmb_v3_records(&records, &triangle_fdids, use_ktx2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buildings::wmb::{decode_wmb_v3, encode_wmb_v3};

    /// Encodes a synthetic tile whose triangle `i` uses `fdids[i]` and sits `x_offset + i` along world X.
    fn tile(fdids: &[u32], x_offset: f32, ktx2: bool) -> Vec<u8> {
        let mut positions = Vec::new();
        let mut uvs = Vec::new();
        for (index, _) in fdids.iter().enumerate() {
            let x = x_offset + index as f32;
            positions.extend_from_slice(&[[x, 0.0, 5.0], [x + 0.01, 0.0, 5.0], [x, 0.01, 5.0]]);
            uvs.extend_from_slice(&[[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]);
        }
        let normals = vec![[0.0, 0.0, 1.0]; fdids.len() * 3];
        let colors = vec![[200_u8, 150, 100]; fdids.len() * 3];
        encode_wmb_v3(&positions, &uvs, &normals, &colors, fdids, ktx2).expect("encode tile")
    }

    /// Reads the X of one corner record.
    fn record_x(records: &[u8], corner: usize) -> f32 {
        let start = corner * WMB_VERTEX_STRIDE;
        f32::from_le_bytes(
            records[start..start + 4]
                .try_into()
                .expect("corner X is four bytes"),
        )
    }

    /// Chunk coordinates round towards negative infinity.
    #[test]
    fn chunk_key_rounds_towards_negative_infinity() {
        assert_eq!(chunk_key(0, 0), (0, 0));
        assert_eq!(chunk_key(3, 15), (0, 3));
        assert_eq!(chunk_key(4, 16), (1, 4));
        assert_eq!(chunk_key(-1, -4), (-1, -1));
        assert_eq!(chunk_key(-5, -8), (-2, -2));
    }

    /// Merging concatenates one batch per texture in tile order and keeps the KTX2 flag.
    #[test]
    fn merge_groups_by_texture_in_tile_order() {
        let first = decode_wmb_v3(&tile(&[9, 7], 0.0, true)).expect("decode first");
        let second = decode_wmb_v3(&tile(&[7], 10.0, false)).expect("decode second");
        let merged = merge_wmb_tiles(&[first, second]).expect("merge");
        let decoded = decode_wmb_v3(&merged).expect("decode chunk");

        assert_eq!(decoded.flags & WMB_V3_FLAG_KTX2, WMB_V3_FLAG_KTX2);
        assert_eq!(decoded.batches.len(), 2);
        assert_eq!(decoded.batches[0].texture_fdid, 7);
        assert_eq!(decoded.batches[0].triangle_count(), 2);
        assert_eq!(decoded.batches[1].texture_fdid, 9);
        assert_eq!(decoded.batches[1].triangle_count(), 1);
        assert_eq!(decoded.triangle_count(), 3);

        // Tile `first` contributes triangle 1 of its list (x = 1.0); tile `second` follows (x = 10.0).
        let texture_seven = &decoded.batches[0].records;
        assert!((record_x(texture_seven, 0) - 1.0).abs() < 1e-6);
        assert!((record_x(texture_seven, 3) - 10.0).abs() < 1e-6);
    }

    /// Merging tiles without batches yields the empty v3 header.
    #[test]
    fn merge_of_empty_tiles_is_an_empty_header() {
        let empty = decode_wmb_v3(&tile(&[], 0.0, false)).expect("decode empty");
        let merged = merge_wmb_tiles(&[empty]).expect("merge");
        assert_eq!(merged.len(), 16);
        assert_eq!(&merged[0..4], b"WMB2");
        assert_eq!(u32::from_le_bytes(merged[4..8].try_into().expect("u32")), 3);
        assert_eq!(
            u32::from_le_bytes(merged[8..12].try_into().expect("u32")),
            0
        );
    }
}
