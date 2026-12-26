//! Reader for the `data.NNN` archives of a local CASC store.
//!
//! An index entry points at one of two layouts, detected from the bytes:
//! - a 30-byte entry header followed by the BLTE stream (BLTE at offset 30; the index size covers the header);
//! - the BLTE stream directly at the offset (the index size is the BLTE size).
//!
//! The archive bytes come from a caller-supplied [`ArchiveOpener`], which yields a `Read + Seek` handle per archive
//! number. Only the requested range is read; no archive is loaded whole. Handles are opened lazily and kept until the
//! reader is dropped.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Seek, SeekFrom};

use crate::blte::BLTE_MAGIC;
use crate::error::{Result, WowReadError, format_error};
use crate::index::ArchiveLocation;

/// Size in bytes of the entry header that some archive layouts put before the BLTE stream.
pub const ENTRY_HEADER_LEN: usize = 30;

/// Supplies a `Read + Seek` handle for each archive number.
///
/// The `cli` crate implements this with read-only files under `Data/data`. Tests implement it with in-memory cursors.
pub trait ArchiveOpener {
    /// Handle type returned for one archive.
    type Reader: Read + Seek;

    /// Opens archive number `archive` (the `NNN` of `data.NNN`).
    ///
    /// # Arguments
    ///
    /// * `archive` - Archive number taken from the index entry.
    ///
    /// # Returns
    ///
    /// A handle positioned at the start of the archive.
    ///
    /// # Errors
    ///
    /// Returns [`WowReadError::Source`] when the archive cannot be opened, or [`WowReadError::MissingFile`] when the
    /// opener knows no such archive.
    fn open(&mut self, archive: u32) -> Result<Self::Reader>;
}

/// Reads BLTE streams from archives through an [`ArchiveOpener`], caching one handle per archive.
pub struct ArchiveReader<O: ArchiveOpener> {
    opener: O,
    readers: HashMap<u32, O::Reader>,
}

impl<O: ArchiveOpener> ArchiveReader<O> {
    /// Creates a reader with no archive opened yet.
    ///
    /// # Arguments
    ///
    /// * `opener` - Source of the archive handles.
    ///
    /// # Returns
    ///
    /// A reader that opens archives on first use.
    pub fn new(opener: O) -> Self {
        Self {
            opener,
            readers: HashMap::new(),
        }
    }

    /// Returns the BLTE stream stored at `location`, in whichever of the two layouts the entry uses.
    ///
    /// # Arguments
    ///
    /// * `location` - Archive number, byte offset and size from the index.
    ///
    /// # Returns
    ///
    /// The bytes of the BLTE stream, starting with the `BLTE` magic.
    ///
    /// # Errors
    ///
    /// Returns [`WowReadError::Format`] when the range is truncated or holds no BLTE stream in either layout,
    /// [`WowReadError::Source`] when the handle fails, and whatever [`ArchiveOpener::open`] returns.
    pub fn read(&mut self, location: ArchiveLocation) -> Result<Vec<u8>> {
        let reader = match self.readers.entry(location.archive) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(self.opener.open(location.archive)?)
            }
        };
        reader.seek(SeekFrom::Start(location.offset))?;
        let size = location.size as usize;
        let mut raw = vec![0u8; size];
        reader.read_exact(&mut raw).map_err(|error| {
            if error.kind() == ErrorKind::UnexpectedEof {
                format_error(format!(
                    "data.{:03} is truncated at offset {} (size {size})",
                    location.archive, location.offset
                ))
            } else {
                WowReadError::Source(error)
            }
        })?;

        if raw.starts_with(BLTE_MAGIC) {
            return Ok(raw);
        }
        if raw.get(ENTRY_HEADER_LEN..ENTRY_HEADER_LEN + 4) == Some(BLTE_MAGIC.as_slice()) {
            raw.drain(..ENTRY_HEADER_LEN);
            return Ok(raw);
        }
        Err(format_error(format!(
            "no BLTE stream at data.{:03} offset {} (size {size})",
            location.archive, location.offset
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    struct MemOpener(Vec<u8>);

    impl ArchiveOpener for MemOpener {
        type Reader = Cursor<Vec<u8>>;

        fn open(&mut self, archive: u32) -> Result<Self::Reader> {
            if archive == 0 {
                Ok(Cursor::new(self.0.clone()))
            } else {
                Err(format_error("missing archive"))
            }
        }
    }

    #[test]
    fn archive_reader_handles_raw_prefixed_truncated_and_invalid_streams() {
        let mut data = vec![0u8; ENTRY_HEADER_LEN];
        data.extend_from_slice(b"BLTEraw!");
        let mut reader = ArchiveReader::new(MemOpener(data));

        let direct = reader
            .read(ArchiveLocation {
                archive: 0,
                offset: u64::try_from(ENTRY_HEADER_LEN).expect("u64"),
                size: 8,
            })
            .expect("direct");
        assert_eq!(direct, b"BLTEraw!");

        let prefixed = reader
            .read(ArchiveLocation {
                archive: 0,
                offset: 0,
                size: u32::try_from(ENTRY_HEADER_LEN + 8).expect("u32"),
            })
            .expect("prefixed");
        assert_eq!(prefixed, b"BLTEraw!");

        assert!(
            reader
                .read(ArchiveLocation {
                    archive: 0,
                    offset: 0,
                    size: 100,
                })
                .is_err()
        );
        assert!(
            reader
                .read(ArchiveLocation {
                    archive: 0,
                    offset: 2,
                    size: 8,
                })
                .is_err()
        );
        assert!(
            reader
                .read(ArchiveLocation {
                    archive: 1,
                    offset: 0,
                    size: 4,
                })
                .is_err()
        );
    }
}
