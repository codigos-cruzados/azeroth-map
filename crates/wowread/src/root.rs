//! Root file (`MFST`, stored on disk as `TSFM`): maps `FileDataIDs` to content keys.
//!
//! Header: magic (4 bytes), header size (`u32` LE), format version (`u32` LE), total file count and named file count
//! (`u32` LE each), then padding up to the header size. Blocks follow. Each block starts with a record count and its
//! flags, then `FileDataID` deltas (`i32` LE: the ID is previous + 1 + delta), one 16-byte content key per record, and
//! one `u64` name hash per record unless the block has the no-name-hash flag and names are optional.
//!
//! Version 2 block header (17 bytes): count, locale flags, `unk1`, `unk2` (`u32` LE each), `unk3` (`u8`). The content
//! flags are `unk1 | unk2 | (unk3 << 17)`. Version 1 block header (12 bytes): count, content flags, locale flags.

use std::collections::{HashMap, HashSet};

use crate::error::{Result, format_error, le_u32_at};
use crate::{KEY_LEN, Key};

const MAGIC_ON_DISK: &[u8; 4] = b"TSFM";
const MAGIC_ALT: &[u8; 4] = b"MFST";
const HEADER_LEN: usize = 20;
const NO_NAME_HASH_FLAG: u32 = 0x1000_0000;
const NAME_HASH_LEN: usize = 8;
/// Locale bit for enUS.
pub const LOCALE_ENUS: u32 = 0x0000_0002;
/// Locale bit for esMX.
pub const LOCALE_ESMX: u32 = 0x0000_1000;
/// Locale mask meaning every locale.
pub const LOCALE_ALL: u32 = 0xFFFF_FFFF;

/// One block of root records, located inside the file.
#[derive(Debug, Clone, Copy)]
struct Block {
    count: usize,
    deltas_start: usize,
    keys_start: usize,
    rank: u8,
}

/// A parsed root file that owns its bytes.
#[derive(Debug, Clone)]
pub struct RootFile {
    data: Vec<u8>,
    blocks: Vec<Block>,
}

impl RootFile {
    /// Parses the header and every block header of a root file.
    ///
    /// # Arguments
    ///
    /// * `data` - The decoded root file.
    ///
    /// # Returns
    ///
    /// The parsed file, ready for lookups.
    ///
    /// # Errors
    ///
    /// Returns [`crate::WowReadError::Format`] for a wrong magic, a header size out of range, a truncated block header
    /// or a block that runs past the end of the file.
    pub fn parse(data: Vec<u8>) -> Result<Self> {
        if data.len() < HEADER_LEN || (&data[..4] != MAGIC_ON_DISK && &data[..4] != MAGIC_ALT) {
            return Err(format_error(
                "root file does not start with the MFST/TSFM magic",
            ));
        }
        let header_size = le_u32_at(&data, 4)? as usize;
        let version = le_u32_at(&data, 8)?;
        let total_count = le_u32_at(&data, 12)?;
        let named_count = le_u32_at(&data, 16)?;
        if header_size < HEADER_LEN || header_size > data.len() {
            return Err(format_error(format!(
                "root header size {header_size} is out of range"
            )));
        }
        let allow_unnamed = total_count != named_count;
        let blocks = parse_blocks(&data, header_size, version, allow_unnamed)?;
        Ok(Self { data, blocks })
    }

    /// Returns the content key of each wanted `FileDataID`, preferring the most specific locale.
    ///
    /// Generic records (all locales, or a mask covering both enUS and esMX) rank first, then enUS, then esMX, then any
    /// other locale.
    ///
    /// # Arguments
    ///
    /// * `wanted` - `FileDataIDs` to resolve.
    ///
    /// # Returns
    ///
    /// The best content key of each `FileDataID` that the file knows. Unknown IDs are left out.
    #[must_use]
    pub fn resolve(&self, wanted: &HashSet<u32>) -> HashMap<u32, Key> {
        let mut best: HashMap<u32, (u8, Key)> = HashMap::new();
        self.for_each_record(wanted, |fdid, ckey, rank| {
            let replace = best.get(&fdid).is_none_or(|(current, _)| rank < *current);
            if replace {
                best.insert(fdid, (rank, ckey));
            }
        });
        best.into_iter()
            .map(|(fdid, (_, ckey))| (fdid, ckey))
            .collect()
    }

    /// Returns every content key of each wanted `FileDataID`, best locale first and without duplicates.
    ///
    /// # Arguments
    ///
    /// * `wanted` - `FileDataIDs` to resolve.
    ///
    /// # Returns
    ///
    /// For each known `FileDataID`, its candidate content keys ordered by locale rank, keeping file order within a rank.
    #[must_use]
    pub fn resolve_candidates(&self, wanted: &HashSet<u32>) -> HashMap<u32, Vec<Key>> {
        let mut candidates: HashMap<u32, Vec<(u8, Key)>> = HashMap::new();
        self.for_each_record(wanted, |fdid, ckey, rank| {
            candidates.entry(fdid).or_default().push((rank, ckey));
        });
        candidates
            .into_iter()
            .map(|(fdid, mut items)| {
                items.sort_by_key(|(rank, _)| *rank);
                let mut seen = HashSet::new();
                let keys = items
                    .into_iter()
                    .filter_map(|(_, ckey)| seen.insert(ckey).then_some(ckey))
                    .collect();
                (fdid, keys)
            })
            .collect()
    }

    /// Calls `visit` for every record whose `FileDataID` is in `wanted`, with its content key and locale rank.
    ///
    /// # Arguments
    ///
    /// * `wanted` - `FileDataIDs` of interest.
    /// * `visit` - Callback receiving the `FileDataID`, the content key and the locale rank (0 is best).
    fn for_each_record(&self, wanted: &HashSet<u32>, mut visit: impl FnMut(u32, Key, u8)) {
        let data = &self.data;
        for block in &self.blocks {
            let mut file_data_id = -1i64;
            for index in 0..block.count {
                let delta_start = block.deltas_start + index * 4;
                let delta = i64::from(i32::from_le_bytes([
                    data[delta_start],
                    data[delta_start + 1],
                    data[delta_start + 2],
                    data[delta_start + 3],
                ]));
                file_data_id += 1 + delta;
                let Ok(fdid) = u32::try_from(file_data_id) else {
                    continue;
                };
                if !wanted.contains(&fdid) {
                    continue;
                }
                let key_start = block.keys_start + index * KEY_LEN;
                let mut ckey = [0u8; KEY_LEN];
                ckey.copy_from_slice(&data[key_start..key_start + KEY_LEN]);
                visit(fdid, ckey, block.rank);
            }
        }
    }
}

/// Reads every block header and checks that each block fits in the file.
///
/// # Arguments
///
/// * `data` - The complete root file.
/// * `start` - Offset of the first block, the header size.
/// * `version` - Format version from the header.
/// * `allow_unnamed` - Whether name hashes may be absent (total and named counts differ).
///
/// # Returns
///
/// The blocks in file order.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when a block header is truncated or a block runs past the end of the file.
fn parse_blocks(
    data: &[u8],
    start: usize,
    version: u32,
    allow_unnamed: bool,
) -> Result<Vec<Block>> {
    let mut blocks = Vec::new();
    let mut position = start;
    while position < data.len() {
        let (count, locale_flags, content_flags, after_header) =
            read_block_header(data, position, version)?;
        let deltas_start = after_header;
        let keys_start = deltas_start + 4 * count;
        let names_start = keys_start + KEY_LEN * count;
        let has_names = !(allow_unnamed && content_flags & NO_NAME_HASH_FLAG != 0);
        let end = names_start + if has_names { NAME_HASH_LEN * count } else { 0 };
        if end > data.len() {
            return Err(format_error("root block runs past the end of the file"));
        }
        blocks.push(Block {
            count,
            deltas_start,
            keys_start,
            rank: locale_rank(locale_flags),
        });
        position = end;
    }
    Ok(blocks)
}

/// Reads one block header for the given format version.
///
/// # Arguments
///
/// * `data` - The complete root file.
/// * `position` - Offset of the block header.
/// * `version` - Format version from the file header.
///
/// # Returns
///
/// `(record count, locale flags, content flags, offset after the header)`.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] when the header runs past the end of the file.
fn read_block_header(
    data: &[u8],
    position: usize,
    version: u32,
) -> Result<(usize, u32, u32, usize)> {
    if version >= 2 {
        if position + 17 > data.len() {
            return Err(format_error("root block header is truncated"));
        }
        let count = le_u32_at(data, position)? as usize;
        let locale_flags = le_u32_at(data, position + 4)?;
        let unk1 = le_u32_at(data, position + 8)?;
        let unk2 = le_u32_at(data, position + 12)?;
        let unk3 = u32::from(data[position + 16]);
        return Ok((
            count,
            locale_flags,
            unk1 | unk2 | (unk3 << 17),
            position + 17,
        ));
    }
    if position + 12 > data.len() {
        return Err(format_error("root block header is truncated"));
    }
    let count = le_u32_at(data, position)? as usize;
    let content_flags = le_u32_at(data, position + 4)?;
    let locale_flags = le_u32_at(data, position + 8)?;
    Ok((count, locale_flags, content_flags, position + 12))
}

/// Ranks a locale mask: 0 generic (all locales, or both enUS and esMX), 1 enUS, 2 esMX, 3 any other.
///
/// # Arguments
///
/// * `locale_flags` - The locale mask of a block.
///
/// # Returns
///
/// The rank; lower is preferred.
#[must_use]
pub fn locale_rank(locale_flags: u32) -> u8 {
    if locale_flags == LOCALE_ALL
        || (locale_flags & LOCALE_ENUS != 0 && locale_flags & LOCALE_ESMX != 0)
    {
        0
    } else if locale_flags & LOCALE_ENUS != 0 {
        1
    } else if locale_flags & LOCALE_ESMX != 0 {
        2
    } else {
        3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_parse_validates_headers_and_ranks_locales() {
        assert_eq!(locale_rank(LOCALE_ALL), 0);
        assert_eq!(locale_rank(LOCALE_ENUS | LOCALE_ESMX), 0);
        assert_eq!(locale_rank(LOCALE_ENUS), 1);
        assert_eq!(locale_rank(LOCALE_ESMX), 2);
        assert_eq!(locale_rank(0x40), 3);

        assert!(RootFile::parse(b"NOPE".to_vec()).is_err());

        let mut bad_hdr = vec![0u8; HEADER_LEN];
        bad_hdr[..4].copy_from_slice(MAGIC_ON_DISK);
        bad_hdr[4..8].copy_from_slice(&4u32.to_le_bytes());
        assert!(RootFile::parse(bad_hdr).is_err());

        // Version 1 block header truncated and block running past EOF.
        let mut v1_trunc = vec![0u8; HEADER_LEN + 4];
        v1_trunc[..4].copy_from_slice(MAGIC_ALT);
        v1_trunc[4..8].copy_from_slice(&20u32.to_le_bytes());
        v1_trunc[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert!(RootFile::parse(v1_trunc).is_err());

        let mut v1_short = vec![0u8; HEADER_LEN + 12];
        v1_short[..4].copy_from_slice(MAGIC_ON_DISK);
        v1_short[4..8].copy_from_slice(&20u32.to_le_bytes());
        v1_short[8..12].copy_from_slice(&1u32.to_le_bytes());
        v1_short[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&1u32.to_le_bytes());
        assert!(RootFile::parse(v1_short).is_err());
    }
}
