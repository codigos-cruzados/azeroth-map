//! Community listfile: `FDID;path` per line.
//!
//! The file is loaded from bytes the caller read (the `cli` crate downloads and caches it). Lookups are
//! case-insensitive: paths are stored lowercase. A filter keeps memory small when only part of the list is needed.
//! Malformed lines (the community list has a few) are skipped.

use std::collections::{HashMap, HashSet};

/// Paths of the community listfile, indexed both ways.
#[derive(Debug, Clone, Default)]
pub struct Listfile {
    fdid_by_path: HashMap<String, u32>,
}

impl Listfile {
    /// Parses the listfile bytes, keeping the entries the filter accepts.
    ///
    /// # Arguments
    ///
    /// * `bytes` - The complete listfile contents (UTF-8, with `\n` or `\r\n` line endings).
    /// * `keep` - Receives each lowercase path and decides whether to keep the entry.
    ///
    /// # Returns
    ///
    /// The kept entries. When a path appears twice, the later line wins.
    pub fn parse(bytes: &[u8], keep: impl Fn(&str) -> bool) -> Self {
        let text = String::from_utf8_lossy(bytes);
        let mut fdid_by_path = HashMap::new();
        for line in text.lines() {
            let Some((fdid_text, path)) = line.split_once(';') else {
                continue;
            };
            if fdid_text.is_empty()
                || !fdid_text.bytes().all(|byte| byte.is_ascii_digit())
                || path.is_empty()
            {
                continue;
            }
            let Ok(fdid) = fdid_text.parse::<u32>() else {
                continue;
            };
            let lowered = path.to_lowercase();
            if keep(&lowered) {
                fdid_by_path.insert(lowered, fdid);
            }
        }
        Self { fdid_by_path }
    }

    /// Iterates every kept entry as `(path, FileDataID)`, in no particular order.
    ///
    /// # Returns
    ///
    /// The entries.
    pub fn entries(&self) -> impl Iterator<Item = (&str, u32)> {
        self.fdid_by_path
            .iter()
            .map(|(path, fdid)| (path.as_str(), *fdid))
    }

    /// Returns how many paths the listfile holds.
    ///
    /// # Returns
    ///
    /// The number of kept entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.fdid_by_path.len()
    }

    /// Tells whether the listfile holds no entries.
    ///
    /// # Returns
    ///
    /// True when no entry was kept.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fdid_by_path.is_empty()
    }

    /// Looks up the `FileDataID` of a path, ignoring case.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to look up.
    ///
    /// # Returns
    ///
    /// The `FileDataID`, or `None` when the path is not listed.
    #[must_use]
    pub fn fdid_of(&self, path: &str) -> Option<u32> {
        self.fdid_by_path.get(&path.to_lowercase()).copied()
    }

    /// Reverse lookup for many `FileDataIDs` at once, in one pass over the loaded entries.
    ///
    /// # Arguments
    ///
    /// * `wanted` - `FileDataIDs` to name.
    ///
    /// # Returns
    ///
    /// The lowercase path of each wanted ID that is listed.
    #[must_use]
    pub fn paths_of(&self, wanted: &HashSet<u32>) -> HashMap<u32, String> {
        self.fdid_by_path
            .iter()
            .filter(|(_, fdid)| wanted.contains(fdid))
            .map(|(path, fdid)| (*fdid, path.clone()))
            .collect()
    }
}
