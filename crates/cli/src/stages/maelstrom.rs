//! The `maelstrom` stage: bakes `world/maelstrom.png` from the local client's five Maelstrom whirlpool BLP textures.
//!
//! Opens the WoW install read-only, reads the five fixed `FileDataID`s (`396576`..=`396580`), packs them into one
//! opaque lossless RGB8 PNG via [`bakers::maelstrom::bake_maelstrom_texture_png`], and writes the output atomically
//! through a `.part` file.

use std::path::{Path, PathBuf};

use bakers::maelstrom::{
    MAELSTROM_HIGHLIGHT01_FDID, MAELSTROM_MASK01_FDID, MAELSTROM_TEXTURE_SIZE,
    MAELSTROM_WATER01_FDID, MAELSTROM_WATER02_FDID, MAELSTROM_WATER03_FDID, MaelstromBlpInputs,
    bake_maelstrom_texture_png,
};

use crate::error::CliError;
use crate::fs_io::write_atomic;
use crate::install::open_install;
use crate::settings::Settings;
use crate::telemetry::step;

/// Counts and output path of one `maelstrom` stage run, logged in `maelstrom.summary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaelstromStats {
    /// Width of the baked PNG in pixels.
    pub width: u32,
    /// Height of the baked PNG in pixels.
    pub height: u32,
    /// Byte length of the encoded PNG written to disk.
    pub bytes: u64,
    /// Path to the updated `world/maelstrom.png` file.
    pub path: PathBuf,
}

/// Returns the path of the shared world Maelstrom texture: `TILES_DIR/world/maelstrom.png`.
pub(crate) fn world_maelstrom_file(tiles_dir: &Path) -> PathBuf {
    tiles_dir.join("world").join("maelstrom.png")
}

/// Reads the five Maelstrom whirlpool BLPs from the local client and writes `world/maelstrom.png` atomically.
///
/// # Arguments
///
/// * `settings` - Environment settings (read-only client and tile volume directories).
///
/// # Returns
///
/// Dimensions, byte size, and output path of the baked PNG.
///
/// # Errors
///
/// Returns [`CliError::Read`] when the install or any of the five BLP textures cannot be read,
/// [`CliError::Encode`] when decoding or packing fails, and [`CliError::Io`] when writing fails.
pub fn run_maelstrom(settings: &Settings) -> Result<MaelstromStats, CliError> {
    step("import.maelstrom", || {
        let (mut storage, build) = step("casc.open", || {
            open_install(&settings.wow_root, &settings.wow_product)
        })?;
        tracing::info!(
            event = "casc.ready",
            build = build.as_str(),
            product = settings.wow_product.as_str()
        );

        let (water01, mask01, water02, water03, highlight01) = step("maelstrom.read_blps", || {
            Ok((
                storage.read_fdid(MAELSTROM_WATER01_FDID)?,
                storage.read_fdid(MAELSTROM_MASK01_FDID)?,
                storage.read_fdid(MAELSTROM_WATER02_FDID)?,
                storage.read_fdid(MAELSTROM_WATER03_FDID)?,
                storage.read_fdid(MAELSTROM_HIGHLIGHT01_FDID)?,
            ))
        })?;

        let png = step("maelstrom.bake", || {
            let inputs = MaelstromBlpInputs {
                water01: &water01,
                mask01: &mask01,
                water02: &water02,
                water03: &water03,
                highlight01: &highlight01,
            };
            Ok(bake_maelstrom_texture_png(&inputs, MAELSTROM_TEXTURE_SIZE)?)
        })?;

        let dest = world_maelstrom_file(&settings.tiles_dir);
        step("maelstrom.write", || write_atomic(&dest, &png))?;

        let stats = MaelstromStats {
            width: MAELSTROM_TEXTURE_SIZE,
            height: MAELSTROM_TEXTURE_SIZE,
            bytes: png.len() as u64,
            path: dest.clone(),
        };
        tracing::info!(
            event = "maelstrom.summary",
            width = stats.width,
            height = stats.height,
            bytes = stats.bytes,
            path = %dest.display(),
            fdids = ?[
                MAELSTROM_WATER01_FDID,
                MAELSTROM_MASK01_FDID,
                MAELSTROM_WATER02_FDID,
                MAELSTROM_WATER03_FDID,
                MAELSTROM_HIGHLIGHT01_FDID,
            ],
        );
        Ok(stats)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_maelstrom_file_joins_under_world_dir() {
        assert_eq!(
            world_maelstrom_file(Path::new("tiles")),
            PathBuf::from("tiles").join("world").join("maelstrom.png")
        );
    }

    #[test]
    fn run_maelstrom_errors_cleanly_when_install_missing() {
        let settings = Settings {
            wow_root: PathBuf::from("nonexistent"),
            wow_product: "wowf".to_owned(),
            tiles_dir: PathBuf::from("nonexistent"),
            cache_dir: PathBuf::from("nonexistent"),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: 512,
            route_curated_file: None,
            nav_bake_memory_mb: 6144,
            nav_bake_threads: None,
        };
        let err = run_maelstrom(&settings).expect_err("missing install must fail");
        assert!(matches!(err, CliError::Io { .. }));
    }
}
