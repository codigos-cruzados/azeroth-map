//! Reader of the QuestieDB Forever addon: finds `QuestieDB_Forever.toc` under the install and decodes its NPC entries.
//!
//! The install is read-only. Only the TOC file is opened, and nothing is written.

use std::fs;
use std::path::{Path, PathBuf};

use wowread::addon_questiedb::{NpcRecord, SpawnsByNpc, parse_toc_with_spawns};

use crate::error::CliError;

/// Resolves a file under `Interface/AddOns`, preferring the `_forever_` flavor.
///
/// # Arguments
///
/// * `wow_root` - The install folder (`WOW_ROOT`).
/// * `parts` - Path components inside `Interface/AddOns`.
///
/// # Returns
///
/// The `_forever_` path when it exists, else the root path (which may not exist).
pub fn resolve_addon_path(wow_root: &Path, parts: &[&str]) -> PathBuf {
    let mut forever = wow_root.join("_forever_").join("Interface").join("AddOns");
    let mut root = wow_root.join("Interface").join("AddOns");
    for part in parts {
        forever = forever.join(part);
        root = root.join(part);
    }
    if forever.exists() { forever } else { root }
}

/// Path of the QuestieDB Forever table of contents under a WoW install root.
///
/// Checks `<wow_root>/_forever_/Interface/AddOns/QuestieDB/QuestieDB_Forever.toc` first, falling back to
/// `<wow_root>/Interface/AddOns/QuestieDB/QuestieDB_Forever.toc` when the `_forever_` flavor directory does not
/// contain the file.
///
/// # Arguments
///
/// * `wow_root` - The install folder (`WOW_ROOT`).
///
/// # Returns
///
/// Resolved path to `QuestieDB_Forever.toc`.
pub fn toc_path(wow_root: &Path) -> PathBuf {
    resolve_addon_path(wow_root, &["QuestieDB", "QuestieDB_Forever.toc"])
}

/// Reads `QuestieDB_Forever.toc` and decodes every NPC entry in it.
///
/// The file is read as UTF-8 text, the way the Python importer opens it.
///
/// # Arguments
///
/// * `wow_root` - The install folder (`WOW_ROOT`).
///
/// # Returns
///
/// The decoded NPCs, in the order of the TOC entries.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the TOC file does not exist (the Python importer raises `FileNotFoundError`) or is
/// not valid UTF-8, [`CliError::Io`] when it cannot be read, and [`CliError::Read`] when an entry fails to decode.
/// Reads `QuestieDB_Forever.toc` and decodes its NPCs together with their spawn tables.
///
/// # Arguments
///
/// * `wow_root` - The install folder (`WOW_ROOT`).
///
/// # Returns
///
/// The decoded NPCs and the spawn tables keyed by NPC id.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the TOC file does not exist or is not valid UTF-8, [`CliError::Io`] when it cannot
/// be read, and [`CliError::Read`] when an entry fails to decode.
pub fn load_npcs_with_spawns(wow_root: &Path) -> Result<(Vec<NpcRecord>, SpawnsByNpc), CliError> {
    let path = toc_path(wow_root);
    if !path.is_file() {
        return Err(CliError::Import(format!(
            "QuestieDB_Forever.toc not found at {}",
            path.display()
        )));
    }
    let text = read_text(&path)?;
    parse_toc_with_spawns(&text).map_err(CliError::Read)
}

/// Reads a UTF-8 text file.
///
/// # Arguments
///
/// * `path` - The file.
///
/// # Returns
///
/// Its contents.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the file cannot be read, and [`CliError::Import`] when it is not valid UTF-8.
pub fn read_text(path: &Path) -> Result<String, CliError> {
    let bytes = fs::read(path).map_err(|source| CliError::Io {
        path: path.display().to_string(),
        source,
    })?;
    String::from_utf8(bytes).map_err(|error| {
        CliError::Import(format!("{} is not valid UTF-8: {error}", path.display()))
    })
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::fs;
    use std::process;

    use super::toc_path;

    #[test]
    fn toc_path_prefers_forever_flavor_over_root_fallback() {
        let base = env::temp_dir().join(format!("wowmap-questiedb-toc-test-{}", process::id()));
        let _ = fs::remove_dir_all(&base);
        let forever_toc = base
            .join("_forever_")
            .join("Interface")
            .join("AddOns")
            .join("QuestieDB")
            .join("QuestieDB_Forever.toc");
        let root_toc = base
            .join("Interface")
            .join("AddOns")
            .join("QuestieDB")
            .join("QuestieDB_Forever.toc");

        fs::create_dir_all(root_toc.parent().expect("root parent")).expect("create root dir");
        fs::write(&root_toc, "").expect("write root toc");
        assert_eq!(toc_path(&base), root_toc);

        fs::create_dir_all(forever_toc.parent().expect("forever parent"))
            .expect("create forever dir");
        fs::write(&forever_toc, "").expect("write forever toc");
        assert_eq!(toc_path(&base), forever_toc);

        let _ = fs::remove_dir_all(&base);
    }
}
