//! World-scale LOD 0 foliage canopy (`FLT0`) built from `WTI1` v1 instance tiles.
//!
//! Pure port of `importer/src/wowmap_import/foliage_lod0.py`, reading real 64-byte header / 28-byte stride `WTI1` v1
//! tiles via [`crate::foliage::wti::parse_wti_tile`] instead of the legacy 16-byte header reader.

use crate::error::EncodeError;
use crate::foliage::wti::parse_wti_tile;

/// Four-byte magic that opens every `lod0.bin` buffer.
pub const FLT0_MAGIC: [u8; 4] = *b"FLT0";

/// Default maximum number of tree instances kept in `lod0.bin`.
pub const DEFAULT_MAX_TREES: usize = 40_000;

/// Byte length of the `FLT0` header (`magic` + little-endian `u32` count).
pub const FLT0_HEADER_BYTES: usize = 8;

/// Byte length of one `FLT0` tree record (`x, y, z, scale` as little-endian `f32`).
pub const FLT0_TREE_BYTES: usize = 16;

/// One world-space tree instance stored in `lod0.bin`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lod0Tree {
    /// World X coordinate (east) in yards.
    pub x: f32,
    /// World Y coordinate (south) in yards.
    pub y: f32,
    /// World Z coordinate (up) in yards.
    pub z: f32,
    /// Uniform instance scale.
    pub scale: f32,
}

/// Output of building LOD 0 samples from a collection of `WTI1` tiles.
#[derive(Debug, Clone, PartialEq)]
pub struct Lod0BuildResult {
    /// Subsampled tree instances in deterministic order.
    pub trees: Vec<Lod0Tree>,
    /// Total number of tree instances seen before subsampling.
    pub total_instances: usize,
    /// Number of `WTI1` tiles decoded.
    pub tiles_read: usize,
}

/// Decodes one `WTI1` v1 tile and converts each RTC instance to world-space coordinates.
///
/// # Arguments
///
/// * `bytes` - Raw bytes of a `WTI1` v1 tile.
///
/// # Returns
///
/// World-space `(x, y, z, scale)` samples in tile instance order.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `bytes` is not a valid `WTI1` v1 tile.
pub fn extract_wti_world_trees(bytes: &[u8]) -> Result<Vec<Lod0Tree>, EncodeError> {
    let tile = parse_wti_tile(bytes)?;
    let (cx, cy, cz) = tile.center;
    let mut out = Vec::with_capacity(tile.instances.len());
    for inst in &tile.instances {
        out.push(Lod0Tree {
            x: (cx + inst.rtc_x) as f32,
            y: (cy + inst.rtc_y) as f32,
            z: (cz + inst.rtc_z) as f32,
            scale: inst.scale as f32,
        });
    }
    Ok(out)
}

/// Deterministically subsamples `trees` to at most `max_trees` entries with uniform integer stride.
///
/// Matches the Python selection `samples[int(i * total / max_trees)]` without floating-point rounding drift.
///
/// # Arguments
///
/// * `trees` - Full list of world-space tree instances.
/// * `max_trees` - Upper bound on returned instances (`0` returns an empty vector).
///
/// # Returns
///
/// At most `max_trees` trees preserving source order.
pub fn subsample_uniform(trees: Vec<Lod0Tree>, max_trees: usize) -> Vec<Lod0Tree> {
    if max_trees == 0 || trees.is_empty() {
        return Vec::new();
    }
    let total = trees.len();
    if total <= max_trees {
        return trees;
    }
    let mut out = Vec::with_capacity(max_trees);
    let total_u128 = total as u128;
    let max_u128 = max_trees as u128;
    for i in 0..max_trees {
        let index = ((i as u128) * total_u128 / max_u128) as usize;
        out.push(trees[index]);
    }
    out
}

/// Builds deterministic LOD 0 tree samples across named `WTI1` tile buffers.
///
/// Tiles are processed in ascending byte order of their name so output never depends on filesystem iteration order.
///
/// # Arguments
///
/// * `tiles` - `(name, raw_wti_bytes)` pairs.
/// * `max_trees` - Maximum number of tree instances to retain after aggregation.
///
/// # Returns
///
/// Subsampled trees, total instance count before subsampling, and tiles read.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when any tile fails `WTI1` validation.
pub fn build_lod0_from_wti_tiles(
    tiles: &[(&str, &[u8])],
    max_trees: usize,
) -> Result<Lod0BuildResult, EncodeError> {
    let mut order: Vec<usize> = (0..tiles.len()).collect();
    order.sort_by_key(|&idx| tiles[idx].0);

    let mut samples = Vec::new();
    for idx in order {
        let trees = extract_wti_world_trees(tiles[idx].1)?;
        samples.extend(trees);
    }
    let total_instances = samples.len();
    let kept = subsample_uniform(samples, max_trees);
    Ok(Lod0BuildResult {
        trees: kept,
        total_instances,
        tiles_read: tiles.len(),
    })
}

/// Encodes `trees` into the `FLT0` binary format (`<4sI` header + `N * <4f` records).
///
/// # Arguments
///
/// * `trees` - World-space tree instances to serialize.
///
/// # Returns
///
/// Encoded `FLT0` bytes.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the tree count exceeds `u32::MAX`.
pub fn encode_flt0(trees: &[Lod0Tree]) -> Result<Vec<u8>, EncodeError> {
    let count = u32::try_from(trees.len())
        .map_err(|_| EncodeError::InvalidInput("FLT0 tree count must fit in uint32".to_owned()))?;
    let mut out = Vec::with_capacity(FLT0_HEADER_BYTES + trees.len() * FLT0_TREE_BYTES);
    out.extend_from_slice(&FLT0_MAGIC);
    out.extend_from_slice(&count.to_le_bytes());
    for tree in trees {
        out.extend_from_slice(&tree.x.to_le_bytes());
        out.extend_from_slice(&tree.y.to_le_bytes());
        out.extend_from_slice(&tree.z.to_le_bytes());
        out.extend_from_slice(&tree.scale.to_le_bytes());
    }
    Ok(out)
}

/// Decodes and validates an `FLT0` binary buffer.
///
/// # Arguments
///
/// * `bytes` - Raw `FLT0` bytes.
///
/// # Returns
///
/// The decoded tree instances.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the header is truncated, magic differs, or byte length mismatches the
/// declared count.
pub fn parse_flt0(bytes: &[u8]) -> Result<Vec<Lod0Tree>, EncodeError> {
    if bytes.len() < FLT0_HEADER_BYTES {
        return Err(EncodeError::InvalidInput(format!(
            "FLT0 buffer needs at least {FLT0_HEADER_BYTES} bytes, got {}",
            bytes.len()
        )));
    }
    if bytes[..4] != FLT0_MAGIC {
        return Err(EncodeError::InvalidInput(format!(
            "invalid FLT0 magic: {:?}",
            &bytes[..4]
        )));
    }
    let count = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let expected = FLT0_HEADER_BYTES
        .checked_add(count.checked_mul(FLT0_TREE_BYTES).ok_or_else(|| {
            EncodeError::InvalidInput("FLT0 declared byte length overflows".to_owned())
        })?)
        .ok_or_else(|| {
            EncodeError::InvalidInput("FLT0 declared byte length overflows".to_owned())
        })?;
    if bytes.len() != expected {
        return Err(EncodeError::InvalidInput(format!(
            "FLT0 length mismatch: expected {expected} bytes for {count} trees, got {}",
            bytes.len()
        )));
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = FLT0_HEADER_BYTES + i * FLT0_TREE_BYTES;
        let read_f32 = |off: usize| -> f32 {
            f32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
        };
        out.push(Lod0Tree {
            x: read_f32(base),
            y: read_f32(base + 4),
            z: read_f32(base + 8),
            scale: read_f32(base + 12),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foliage::wti::{
        FoliageTile, TileDrawGroup, TileSpecies, TreeInstance, build_wti_tile,
    };

    fn make_wti(
        wx: i32,
        wy: i32,
        center: (f64, f64, f64),
        offsets: &[(f64, f64, f64, f64)],
    ) -> Vec<u8> {
        let instances: Vec<TreeInstance> = offsets
            .iter()
            .map(|&(rx, ry, rz, scale)| TreeInstance {
                rtc_x: rx,
                rtc_y: ry,
                rtc_z: rz,
                yaw: 0,
                species: 0,
                scale,
                seed: 1,
                flags: 1,
                lod_bias: 0,
                reserved: 0,
            })
            .collect();
        let tile = FoliageTile {
            tile_wx: wx,
            tile_wy: wy,
            center,
            species: vec![TileSpecies {
                species_hash: 1,
                global_species: 0,
                page: 0,
                layer_base: 0,
                views_per_side: 8,
                tile_size_log2: 7,
                flags: 0,
            }],
            groups: vec![TileDrawGroup {
                page: 0,
                first_instance: 0,
                instance_count: instances.len() as u32,
                reserved: 0,
            }],
            instances,
            reserved: 0,
        };
        build_wti_tile(&tile).expect("build synthetic WTI1")
    }

    #[test]
    fn empty_tiles_produce_empty_result() {
        let result = build_lod0_from_wti_tiles(&[], DEFAULT_MAX_TREES).expect("empty");
        assert!(result.trees.is_empty());
        assert_eq!(result.total_instances, 0);
        assert_eq!(result.tiles_read, 0);
    }

    #[test]
    fn reconstructs_world_coords_and_sorts_tiles_by_name() {
        let tile_a = make_wti(
            1,
            2,
            (1000.0, 2000.0, 50.0),
            &[(1.5, -2.5, 3.0, 1.25), (4.0, 5.0, 6.0, 0.75)],
        );
        let tile_b = make_wti(2, 2, (3000.0, 4000.0, 10.0), &[(-10.0, 20.0, -5.0, 2.0)]);

        let forward = build_lod0_from_wti_tiles(&[("0_0.wti", &tile_a), ("1_0.wti", &tile_b)], 10)
            .expect("forward");
        let reversed = build_lod0_from_wti_tiles(&[("1_0.wti", &tile_b), ("0_0.wti", &tile_a)], 10)
            .expect("reversed");
        assert_eq!(forward, reversed);
        assert_eq!(forward.tiles_read, 2);
        assert_eq!(forward.total_instances, 3);
        assert_eq!(
            forward.trees[0],
            Lod0Tree {
                x: 1001.5,
                y: 1997.5,
                z: 53.0,
                scale: 1.25,
            }
        );
        assert_eq!(
            forward.trees[2],
            Lod0Tree {
                x: 2990.0,
                y: 4020.0,
                z: 5.0,
                scale: 2.0,
            }
        );
    }

    #[test]
    fn subsamples_uniformly_and_roundtrips_flt0() {
        let offsets: Vec<(f64, f64, f64, f64)> = (0..6)
            .map(|i| (f64::from(i), f64::from(i), 10.0, 1.2))
            .collect();
        let tile = make_wti(0, 0, (0.0, 0.0, 0.0), &offsets);
        let built = build_lod0_from_wti_tiles(&[("0_0.wti", &tile)], 4).expect("subsampled");
        assert_eq!(built.total_instances, 6);
        assert_eq!(built.trees.len(), 4);
        // Indices: 0*6/4=0, 1*6/4=1, 2*6/4=3, 3*6/4=4.
        let xs: Vec<f32> = built.trees.iter().map(|t| t.x).collect();
        assert_eq!(xs, vec![0.0, 1.0, 3.0, 4.0]);

        let encoded = encode_flt0(&built.trees).expect("encode FLT0");
        assert_eq!(&encoded[..4], b"FLT0");
        assert_eq!(encoded.len(), FLT0_HEADER_BYTES + 4 * FLT0_TREE_BYTES);
        let decoded = parse_flt0(&encoded).expect("decode FLT0");
        assert_eq!(decoded, built.trees);

        assert!(subsample_uniform(built.trees, 0).is_empty());
    }

    #[test]
    fn rejects_corrupt_wti_and_flt0_buffers() {
        assert!(extract_wti_world_trees(b"short").is_err());
        assert!(extract_wti_world_trees(&[0u8; 64]).is_err());

        assert!(parse_flt0(b"FLT").is_err());
        assert!(parse_flt0(b"BAD!\x00\x00\x00\x00").is_err());
        assert!(parse_flt0(b"FLT0\x01\x00\x00\x00").is_err());
        assert!(parse_flt0(b"FLT0\x00\x00\x00\x00extra").is_err());
    }
}
