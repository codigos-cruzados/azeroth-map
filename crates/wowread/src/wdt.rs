//! WDT map descriptor: a chunked file whose `MAID` chunk lists, for each 64 x 64 ADT slot, the `FileDataIDs` of its files.
//!
//! `MAID` (8.1.0 and later) holds 64 * 64 records of eight `u32` `FileDataIDs` in this order: root ADT, obj0, obj1,
//! tex0, lod, map texture, map texture N, minimap texture. The record of ADT column `x` and row `y` is at index
//! `y * 64 + x`.

use crate::chunk::find_chunk;
use crate::error::{Result, format_error, le_u32_at};

/// Side of the ADT grid of one map, in ADTs.
pub const GRID_SIZE: usize = 64;
const RECORD_LEN: usize = 32;

/// The eight `FileDataIDs` of one `MAID` record. Zero means the file is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapFileDataIds {
    /// Root ADT file (`<map>_X_Y.adt`).
    pub root_adt: u32,
    /// Object file 0 (`_obj0.adt`).
    pub obj0_adt: u32,
    /// Object file 1 (`_obj1.adt`).
    pub obj1_adt: u32,
    /// Texture file (`_tex0.adt`).
    pub tex0_adt: u32,
    /// Level-of-detail file (`_lod.adt`).
    pub lod_adt: u32,
    /// Map texture.
    pub map_texture: u32,
    /// Map texture N.
    pub map_texture_n: u32,
    /// Minimap texture (BLP).
    pub minimap_texture: u32,
}

/// Parses the `MAID` chunk of a WDT file.
///
/// # Arguments
///
/// * `data` - The complete WDT file.
///
/// # Returns
///
/// The 4096 records in file order. An empty slot (all eight IDs zero) is `None`.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the file has no `MAID` chunk or the chunk is shorter than 4096 records.
pub fn parse_maid(data: &[u8]) -> Result<Vec<Option<MapFileDataIds>>> {
    let payload =
        find_chunk(data, b"MAID")?.ok_or_else(|| format_error("WDT file has no MAID chunk"))?;
    let expected = GRID_SIZE * GRID_SIZE * RECORD_LEN;
    if payload.len() < expected {
        return Err(format_error(format!(
            "MAID chunk is {} bytes, expected at least {expected}",
            payload.len()
        )));
    }
    let mut records = Vec::with_capacity(GRID_SIZE * GRID_SIZE);
    for index in 0..GRID_SIZE * GRID_SIZE {
        let at = index * RECORD_LEN;
        let mut values = [0u32; 8];
        for (slot, value) in values.iter_mut().enumerate() {
            *value = le_u32_at(payload, at + slot * 4)?;
        }
        records.push(if values.iter().all(|value| *value == 0) {
            None
        } else {
            Some(MapFileDataIds {
                root_adt: values[0],
                obj0_adt: values[1],
                obj1_adt: values[2],
                tex0_adt: values[3],
                lod_adt: values[4],
                map_texture: values[5],
                map_texture_n: values[6],
                minimap_texture: values[7],
            })
        });
    }
    Ok(records)
}

/// Returns the index of ADT column `x` and row `y` in the `MAID` record list.
///
/// The record at index `y * 64 + x` holds ADT `x, y`; this was verified on map 0 against the listfile names.
///
/// # Arguments
///
/// * `x` - ADT column, in `0..64`.
/// * `y` - ADT row, in `0..64`.
///
/// # Returns
///
/// The record index.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when either coordinate is outside `0..64`.
pub fn maid_index(x: usize, y: usize) -> Result<usize> {
    if x >= GRID_SIZE || y >= GRID_SIZE {
        return Err(format_error(format!(
            "ADT coordinates out of range: {x}, {y}"
        )));
    }
    Ok(y * GRID_SIZE + x)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::chunk;

    #[test]
    fn maid_index_validates_bounds() {
        assert_eq!(maid_index(0, 0).expect("origin"), 0);
        assert_eq!(maid_index(5, 2).expect("slot"), 2 * GRID_SIZE + 5);
        assert!(maid_index(GRID_SIZE, 0).is_err());
        assert!(maid_index(0, GRID_SIZE).is_err());
    }

    #[test]
    fn parse_maid_reads_entries_and_rejects_missing_or_short_chunk() {
        let mut payload = vec![0u8; GRID_SIZE * GRID_SIZE * RECORD_LEN];
        let idx = maid_index(3, 4).expect("index") * RECORD_LEN;
        payload[idx..idx + 4].copy_from_slice(&1001u32.to_le_bytes());
        payload[idx + 28..idx + 32].copy_from_slice(&2002u32.to_le_bytes());
        let wdt = chunk("MAID", &payload);

        let records = parse_maid(&wdt).expect("parse maid");
        assert_eq!(records.len(), GRID_SIZE * GRID_SIZE);
        assert!(records[0].is_none());
        let slot = records[maid_index(3, 4).expect("index")].expect("populated");
        assert_eq!(slot.root_adt, 1001);
        assert_eq!(slot.minimap_texture, 2002);

        assert!(parse_maid(&chunk("MVER", &[18, 0, 0, 0])).is_err());
        assert!(parse_maid(&chunk("MAID", &[0u8; 32])).is_err());
    }
}
