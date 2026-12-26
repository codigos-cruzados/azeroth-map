//! Local `.idx` indices of a CASC store (`Data/data/*.idx`).
//!
//! Each file covers one bucket: the first two hex characters of its name, which match header byte `0x0A`. The caller
//! picks the highest version per bucket and passes the bytes in. Header (little-endian): version (`u16`, must be 7) at
//! `0x08`, bucket at `0x0A`, entry spec bytes at `0x0C` (size 4, offset 5, key 9, offset bits 30) and the entries size
//! (`u32`) at `0x20`. Entries start at `0x28`. Each 18-byte entry is a 9-byte key prefix, a 5-byte big-endian offset
//! (the top bits are the archive number, the low 30 bits the byte offset) and a 4-byte little-endian size. Entries are
//! sorted by key, so lookups are binary searches.

use crate::Key;
use crate::error::{Result, format_error, le_u32_at};

const HEADER_LEN: usize = 0x28;
const ENTRY_LEN: usize = 18;
const KEY_PREFIX_LEN: usize = 9;
const OFFSET_LEN: usize = 5;
const OFFSET_BITS: u32 = 30;
const INDEX_VERSION: u16 = 7;
const ENTRY_SPEC: [u8; 4] = [4, 5, 9, 30];

/// Where an encoded file sits: `data.<archive>` at `offset`, `size` bytes including any 30-byte entry header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLocation {
    /// Archive number (`NNN` of `data.NNN`).
    pub archive: u32,
    /// Byte offset inside the archive.
    pub offset: u64,
    /// Size in bytes of the stored range.
    pub size: u32,
}

/// Parses a file name of the form `<bucket:2 hex><version:8 hex>.idx`.
///
/// # Arguments
///
/// * `name` - The file name, without its directory.
///
/// # Returns
///
/// The bucket and the version, or `None` when the name does not match the pattern.
#[must_use]
pub fn parse_index_file_name(name: &str) -> Option<(u8, u32)> {
    let stem = name.strip_suffix(".idx")?;
    if stem.len() != 10 || !stem.is_ascii() {
        return None;
    }
    let bucket = u8::from_str_radix(&stem[..2], 16).ok()?;
    let version = u32::from_str_radix(&stem[2..], 16).ok()?;
    Some((bucket, version))
}

/// Validates one `.idx` file and returns its sorted entry bytes.
///
/// # Arguments
///
/// * `raw` - Complete contents of the `.idx` file.
/// * `expected_bucket` - Bucket taken from the file name; must equal header byte `0x0A`.
///
/// # Returns
///
/// The entries section, `18 * n` bytes, sorted by key.
///
/// # Errors
///
/// Returns [`crate::WowReadError::Format`] for a short file, an unsupported version, a bucket mismatch, an unexpected
/// entry spec, or an entries size that is not a multiple of 18 or runs past the end of the file.
pub fn parse_index_file(raw: &[u8], expected_bucket: u8) -> Result<Vec<u8>> {
    if raw.len() < HEADER_LEN {
        return Err(format_error("index file is shorter than its header"));
    }
    let version = u16::from_le_bytes([raw[8], raw[9]]);
    if version != INDEX_VERSION {
        return Err(format_error(format!(
            "index file has unsupported version {version}"
        )));
    }
    if raw[10] != expected_bucket {
        return Err(format_error(format!(
            "index header bucket {} does not match its file name bucket {expected_bucket}",
            raw[10]
        )));
    }
    if raw[12..16] != ENTRY_SPEC {
        return Err(format_error(format!(
            "index file has an unexpected entry spec {:?}",
            &raw[12..16]
        )));
    }
    let entries_size = le_u32_at(raw, 0x20)? as usize;
    if entries_size % ENTRY_LEN != 0 || HEADER_LEN + entries_size > raw.len() {
        return Err(format_error(format!(
            "index file has an invalid entries size {entries_size}"
        )));
    }
    Ok(raw[HEADER_LEN..HEADER_LEN + entries_size].to_vec())
}

/// The sorted entries of every bucket of a local store, ready for lookups.
#[derive(Debug, Default, Clone)]
pub struct LocalIndex {
    buckets: Vec<Vec<u8>>,
}

impl LocalIndex {
    /// Creates an index from the entry sections of each bucket, as returned by [`parse_index_file`].
    ///
    /// # Arguments
    ///
    /// * `buckets` - One entries section per bucket.
    ///
    /// # Returns
    ///
    /// The index.
    #[must_use]
    pub fn new(buckets: Vec<Vec<u8>>) -> Self {
        Self { buckets }
    }

    /// Returns how many buckets the index holds.
    ///
    /// # Returns
    ///
    /// The number of buckets.
    #[must_use]
    pub fn bucket_count(&self) -> usize {
        self.buckets.len()
    }

    /// Finds the archive location of an encoding key.
    ///
    /// # Arguments
    ///
    /// * `ekey` - The encoding key; only its first nine bytes are used.
    ///
    /// # Returns
    ///
    /// The location, or `None` when no bucket holds the key.
    #[must_use]
    pub fn find(&self, ekey: &[u8]) -> Option<ArchiveLocation> {
        let prefix = ekey.get(..KEY_PREFIX_LEN)?;
        self.buckets
            .iter()
            .find_map(|entries| search_bucket(entries, prefix))
    }
}

/// Binary-searches one bucket for a key prefix.
///
/// # Arguments
///
/// * `entries` - The sorted entries section of one bucket.
/// * `prefix` - The nine-byte key prefix to find.
///
/// # Returns
///
/// The decoded location of the matching entry, or `None` when absent.
fn search_bucket(entries: &[u8], prefix: &[u8]) -> Option<ArchiveLocation> {
    let mut low = 0usize;
    let mut high = entries.len() / ENTRY_LEN;
    while low < high {
        let middle = low + (high - low) / 2;
        let start = middle * ENTRY_LEN;
        let record = &entries[start..start + ENTRY_LEN];
        match record[..KEY_PREFIX_LEN].cmp(prefix) {
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => high = middle,
            std::cmp::Ordering::Equal => return decode_entry(record),
        }
    }
    None
}

/// Decodes one 18-byte entry.
///
/// # Arguments
///
/// * `record` - The 18 bytes of one entry.
///
/// # Returns
///
/// The archive location, or `None` when the archive number does not fit in a `u32`.
fn decode_entry(record: &[u8]) -> Option<ArchiveLocation> {
    let mut combined = 0u64;
    for byte in &record[KEY_PREFIX_LEN..KEY_PREFIX_LEN + OFFSET_LEN] {
        combined = (combined << 8) | u64::from(*byte);
    }
    let size = u32::from_le_bytes([record[14], record[15], record[16], record[17]]);
    let archive = u32::try_from(combined >> OFFSET_BITS).ok()?;
    Some(ArchiveLocation {
        archive,
        offset: combined & ((1 << OFFSET_BITS) - 1),
        size,
    })
}

/// Converts a 16-byte slice into a [`Key`].
///
/// # Arguments
///
/// * `key` - The bytes of one key.
///
/// # Returns
///
/// The key as a fixed array, or `None` when the slice is not exactly sixteen bytes long.
#[must_use]
pub fn key_from_slice(key: &[u8]) -> Option<Key> {
    key.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KEY_LEN;

    #[test]
    fn parse_index_file_name_and_header_validation_cover_errors() {
        assert_eq!(parse_index_file_name("0a00000001.idx"), Some((0x0A, 1)));
        assert_eq!(parse_index_file_name("short.idx"), None);
        assert_eq!(parse_index_file_name("0000000001.bin"), None);
        assert_eq!(parse_index_file_name("zz00000001.idx"), None);

        assert!(parse_index_file(&[0u8; 4], 0).is_err());

        let mut bad_ver = vec![0u8; HEADER_LEN];
        bad_ver[8..10].copy_from_slice(&6u16.to_le_bytes());
        assert!(parse_index_file(&bad_ver, 0).is_err());

        let mut bad_bucket = vec![0u8; HEADER_LEN];
        bad_bucket[8..10].copy_from_slice(&INDEX_VERSION.to_le_bytes());
        bad_bucket[10] = 2;
        assert!(parse_index_file(&bad_bucket, 1).is_err());

        let mut bad_spec = vec![0u8; HEADER_LEN];
        bad_spec[8..10].copy_from_slice(&INDEX_VERSION.to_le_bytes());
        bad_spec[12..16].copy_from_slice(&[1, 2, 3, 4]);
        assert!(parse_index_file(&bad_spec, 0).is_err());

        let mut bad_size = vec![0u8; HEADER_LEN];
        bad_size[8..10].copy_from_slice(&INDEX_VERSION.to_le_bytes());
        bad_size[12..16].copy_from_slice(&ENTRY_SPEC);
        bad_size[0x20..0x24].copy_from_slice(&5u32.to_le_bytes());
        assert!(parse_index_file(&bad_size, 0).is_err());

        let mut file = vec![0u8; HEADER_LEN + ENTRY_LEN];
        file[8..10].copy_from_slice(&INDEX_VERSION.to_le_bytes());
        file[10] = 0x05;
        file[12..16].copy_from_slice(&ENTRY_SPEC);
        file[0x20..0x24].copy_from_slice(&u32::try_from(ENTRY_LEN).expect("u32").to_le_bytes());
        file[HEADER_LEN..HEADER_LEN + KEY_PREFIX_LEN].copy_from_slice(&[0x05; KEY_PREFIX_LEN]);
        let combined = (2u64 << OFFSET_BITS) | 0x007b_u64;
        for i in 0..OFFSET_LEN {
            file[HEADER_LEN + KEY_PREFIX_LEN + i] =
                ((combined >> ((OFFSET_LEN - 1 - i) * 8)) & 0xFF) as u8;
        }
        file[HEADER_LEN + 14..HEADER_LEN + 18].copy_from_slice(&42u32.to_le_bytes());

        let entries = parse_index_file(&file, 0x05).expect("valid index");
        let idx = LocalIndex::new(vec![entries]);
        assert_eq!(idx.bucket_count(), 1);
        assert_eq!(
            idx.find(&[0x05; KEY_LEN]),
            Some(ArchiveLocation {
                archive: 2,
                offset: 123,
                size: 42,
            })
        );
        assert_eq!(idx.find(&[0x01; KEY_LEN]), None);
        assert_eq!(idx.find(&[0x05; 4]), None);
        assert!(key_from_slice(&[0u8; KEY_LEN]).is_some());
        assert!(key_from_slice(&[0u8; 4]).is_none());
    }
}
