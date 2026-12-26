//! The `foliage-lod0` stage: builds world-scale `foliage/lod0.bin` (`FLT0`) from `WTI1` v1 tiles.
//!
//! Port of `importer/src/wowmap_import/foliage_lod0.py`, decoding real 64-byte header / 28-byte stride `WTI1` v1
//! tiles via [`bakers::foliage::lod0`].

use std::fs;
use std::path::{Path, PathBuf};

use bakers::foliage::lod0::{DEFAULT_MAX_TREES, build_lod0_from_wti_tiles, encode_flt0};
use clap::Args;
use serde_json::{Map, Value};

use crate::cli::parse_positive_usize;
use crate::error::CliError;
use crate::fs_io::write_atomic;

/// Name of the foliage index inside `foliage/`.
const INDEX_NAME: &str = "index.json";

/// Output filename of the encoded LOD 0 canopy buffer inside `foliage/`.
const LOD0_FILE_NAME: &str = "lod0.bin";

/// Maximum directory recursion depth when searching for `*.wti` files under `foliage/`.
const MAX_SCAN_DEPTH: usize = 4;

/// Backup folder written by `foliage-repack` that must never be included in `lod0.bin`.
const PRE_REPACK_BACKUP_DIR: &str = "pre-repack-tiles";

/// Flags of the `foliage-lod0` subcommand.
#[derive(Debug, Args)]
pub struct FoliageLod0Args {
    /// Maximum number of tree instances kept in `lod0.bin`.
    #[arg(long, default_value_t = DEFAULT_MAX_TREES, value_parser = parse_positive_usize)]
    pub max_trees: usize,
    /// Foliage directory to scan and update instead of `TILES_DIR/foliage`.
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// Also append the JSON log lines to this file.
    #[arg(long, env = "IMPORT_LOG_FILE", value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// Summary counters returned by [`run_foliage_lod0`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FoliageLod0Stats {
    /// Number of `WTI1` tile files read.
    pub tiles_read: usize,
    /// Total tree instances across all read tiles before subsampling.
    pub total_instances: usize,
    /// Tree instances written to `lod0.bin`.
    pub kept_trees: usize,
    /// Encoded `lod0.bin` byte size.
    pub bytes: u64,
}

/// Builds `lod0.bin` from every `*.wti` tile under `foliage_dir` and updates `index.json["lod0"]` atomically.
///
/// Returns `Ok(None)` when `index.json` is absent or when no tree instances exist. All unrelated keys in `index.json`
/// are preserved untouched.
///
/// # Arguments
///
/// * `foliage_dir` - Directory containing `index.json` and `*.wti` tiles.
/// * `max_trees` - Upper bound on tree instances kept in `lod0.bin`.
///
/// # Returns
///
/// Summary counters when `lod0.bin` was written, or `None` when nothing was generated.
///
/// # Errors
///
/// Returns [`CliError::Import`] when `index.json` is malformed or not a JSON object, [`CliError::Encode`] when a
/// `WTI1` tile or `FLT0` output fails validation, and [`CliError::Io`] on filesystem failures.
pub fn run_foliage_lod0(
    foliage_dir: &Path,
    max_trees: usize,
) -> Result<Option<FoliageLod0Stats>, CliError> {
    let index_path = foliage_dir.join(INDEX_NAME);
    if !index_path.is_file() {
        return Ok(None);
    }
    let index_bytes = fs::read(&index_path).map_err(|source| io_error(&index_path, source))?;
    let mut index: Value = serde_json::from_slice(&index_bytes).map_err(|error| {
        CliError::Import(format!("foliage/index.json is not valid JSON: {error}"))
    })?;
    if !index.is_object() {
        return Err(CliError::Import(
            "foliage/index.json must be a JSON object".to_owned(),
        ));
    }

    let mut wti_paths = resolve_wti_paths(foliage_dir, &index)?;
    wti_paths.sort_by(|a, b| a.0.cmp(&b.0));
    if wti_paths.is_empty() {
        return Ok(None);
    }

    let mut raw_tiles = Vec::with_capacity(wti_paths.len());
    for (rel_name, path) in wti_paths {
        let bytes = fs::read(&path).map_err(|source| io_error(&path, source))?;
        raw_tiles.push((rel_name, bytes));
    }
    let refs: Vec<(&str, &[u8])> = raw_tiles
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    let built = build_lod0_from_wti_tiles(&refs, max_trees)?;
    if built.trees.is_empty() {
        return Ok(None);
    }

    let encoded = encode_flt0(&built.trees)?;
    let out_path = foliage_dir.join(LOD0_FILE_NAME);
    write_atomic(&out_path, &encoded)?;

    let mut meta = Map::new();
    meta.insert("file".to_owned(), Value::from(LOD0_FILE_NAME));
    meta.insert("count".to_owned(), Value::from(built.trees.len() as u64));
    meta.insert("bytes".to_owned(), Value::from(encoded.len() as u64));
    meta.insert(
        "totalInstances".to_owned(),
        Value::from(built.total_instances as u64),
    );
    if let Some(root) = index.as_object_mut() {
        root.insert("lod0".to_owned(), Value::Object(meta));
    }
    let updated = serde_json::to_vec(&index)
        .map_err(|error| CliError::Import(format!("cannot encode foliage/index.json: {error}")))?;
    write_atomic(&index_path, &updated)?;

    let stats = FoliageLod0Stats {
        tiles_read: built.tiles_read,
        total_instances: built.total_instances,
        kept_trees: built.trees.len(),
        bytes: encoded.len() as u64,
    };
    tracing::info!(
        event = "foliage.lod0_written",
        tiles_read = stats.tiles_read as u64,
        total_instances = stats.total_instances as u64,
        kept_trees = stats.kept_trees as u64,
        bytes = stats.bytes,
    );
    Ok(Some(stats))
}

/// Resolves tile files from `index["tiles"]` when present, or scans `foliage_dir` skipping `pre-repack-tiles`.
fn resolve_wti_paths(
    foliage_dir: &Path,
    index: &Value,
) -> Result<Vec<(String, PathBuf)>, CliError> {
    if let Some(tiles_value) = index.get("tiles") {
        let tiles = tiles_value.as_array().ok_or_else(|| {
            CliError::Import("foliage/index.json field 'tiles' must be an array".to_owned())
        })?;
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::with_capacity(tiles.len());
        let root_canon =
            fs::canonicalize(foliage_dir).map_err(|source| io_error(foliage_dir, source))?;
        for (idx, item) in tiles.iter().enumerate() {
            let file = item.get("file").and_then(Value::as_str).ok_or_else(|| {
                CliError::Import(format!(
                    "foliage/index.json tiles[{idx}] is missing string field 'file'"
                ))
            })?;
            if file.is_empty()
                || file.contains('\\')
                || file.contains('\0')
                || Path::new(file).is_absolute()
                || Path::new(file)
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                return Err(CliError::Import(format!(
                    "foliage/index.json tiles[{idx}].file escapes foliage directory: {file}"
                )));
            }
            if !seen.insert(file.to_owned()) {
                continue;
            }
            let path = foliage_dir.join(file);
            if !path.is_file() {
                return Err(CliError::Import(format!(
                    "foliage/index.json references missing tile: {file}"
                )));
            }
            let path_canon = fs::canonicalize(&path).map_err(|source| io_error(&path, source))?;
            if !path_canon.starts_with(&root_canon) {
                return Err(CliError::Import(format!(
                    "foliage/index.json tiles[{idx}].file resolves outside foliage directory: {file}"
                )));
            }
            out.push((file.to_owned(), path));
        }
        return Ok(out);
    }

    let mut out = Vec::new();
    collect_wti_files(foliage_dir, foliage_dir, 0, &mut out)?;
    Ok(out)
}

/// Collects regular `*.wti` files up to [`MAX_SCAN_DEPTH`], skipping symlinks, `.part` files, and backup folders.
fn collect_wti_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), CliError> {
    if depth > MAX_SCAN_DEPTH {
        return Ok(());
    }
    let entries = fs::read_dir(dir).map_err(|source| io_error(dir, source))?;
    for entry in entries {
        let entry = entry.map_err(|source| io_error(dir, source))?;
        let file_type = entry.file_type().map_err(|source| io_error(dir, source))?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            if entry.file_name().to_string_lossy() == PRE_REPACK_BACKUP_DIR {
                continue;
            }
            collect_wti_files(root, &path, depth + 1, out)?;
        } else if file_type.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".wti") {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, path));
            }
        }
    }
    Ok(())
}

/// Wraps an I/O error with its path.
fn io_error(path: &Path, source: std::io::Error) -> CliError {
    CliError::Io {
        path: path.display().to_string(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use bakers::foliage::lod0::{FLT0_HEADER_BYTES, FLT0_TREE_BYTES, parse_flt0};
    use bakers::foliage::wti::{
        FoliageTile, TileDrawGroup, TileSpecies, TreeInstance, build_wti_tile,
    };

    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("wowmap_lod0_test_{label}_{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_synthetic_wti(path: &Path, wx: i32, wy: i32, center: (f64, f64, f64), count: usize) {
        let instances: Vec<TreeInstance> = (0..count)
            .map(|i| TreeInstance {
                rtc_x: i as f64,
                rtc_y: -(i as f64),
                rtc_z: 2.0,
                yaw: 0,
                species: 0,
                scale: 1.5,
                seed: 0,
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
        let bytes = build_wti_tile(&tile).expect("encode wti");
        fs::write(path, bytes).expect("write wti");
    }

    #[test]
    fn missing_index_and_empty_dir_return_none() {
        let dir = temp_dir("empty");
        assert_eq!(run_foliage_lod0(&dir, 10).expect("missing index"), None);
        fs::write(dir.join(INDEX_NAME), br#"{"version":1}"#).expect("write index");
        assert_eq!(run_foliage_lod0(&dir, 10).expect("no wti"), None);
        assert!(!dir.join(LOD0_FILE_NAME).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_lod0_bin_and_preserves_existing_index_fields() {
        let dir = temp_dir("roundtrip");
        write_synthetic_wti(&dir.join("0_0.wti"), 0, 0, (100.0, 200.0, 5.0), 4);
        write_synthetic_wti(&dir.join("1_0.wti"), 1, 0, (300.0, 400.0, 8.0), 2);
        // Temp .part file, stale unlisted tile, and pre-repack-tiles backup must be ignored.
        fs::write(dir.join("bad.wti.part"), b"partial").expect("write part");
        write_synthetic_wti(&dir.join("99_99.wti"), 99, 99, (999.0, 999.0, 9.0), 5);
        fs::create_dir_all(dir.join(PRE_REPACK_BACKUP_DIR)).expect("create backup dir");
        write_synthetic_wti(
            &dir.join(PRE_REPACK_BACKUP_DIR).join("0_0.wti"),
            0,
            0,
            (100.0, 200.0, 5.0),
            4,
        );
        fs::write(
            dir.join(INDEX_NAME),
            br#"{"version":1,"customKey":"keep","tiles":[{"file":"0_0.wti"},{"file":"1_0.wti"}]}"#,
        )
        .expect("write index");

        let stats = run_foliage_lod0(&dir, 4).expect("run lod0").expect("stats");
        assert_eq!(stats.tiles_read, 2);
        assert_eq!(stats.total_instances, 6);
        assert_eq!(stats.kept_trees, 4);
        assert_eq!(
            stats.bytes,
            (FLT0_HEADER_BYTES + 4 * FLT0_TREE_BYTES) as u64
        );

        let bin = fs::read(dir.join(LOD0_FILE_NAME)).expect("read lod0.bin");
        let trees = parse_flt0(&bin).expect("parse FLT0");
        assert_eq!(trees.len(), 4);
        assert_eq!(trees[0].x.to_bits(), 100.0_f32.to_bits());
        assert_eq!(trees[0].y.to_bits(), 200.0_f32.to_bits());
        assert_eq!(trees[0].z.to_bits(), 7.0_f32.to_bits());
        assert_eq!(trees[0].scale.to_bits(), 1.5_f32.to_bits());

        let updated: Value =
            serde_json::from_slice(&fs::read(dir.join(INDEX_NAME)).expect("read index"))
                .expect("parse index");
        assert_eq!(updated["customKey"], Value::from("keep"));
        assert_eq!(updated["lod0"]["file"], Value::from("lod0.bin"));
        assert_eq!(updated["lod0"]["count"], Value::from(4));
        assert_eq!(updated["lod0"]["totalInstances"], Value::from(6));
        assert_eq!(updated["lod0"]["bytes"], Value::from(stats.bytes));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_scan_skips_pre_repack_backup_and_rejects_tile_path_escape() {
        let dir = temp_dir("fallback");
        write_synthetic_wti(&dir.join("0_0.wti"), 0, 0, (10.0, 20.0, 3.0), 2);
        fs::create_dir_all(dir.join(PRE_REPACK_BACKUP_DIR)).expect("create backup dir");
        write_synthetic_wti(
            &dir.join(PRE_REPACK_BACKUP_DIR).join("0_0.wti"),
            0,
            0,
            (10.0, 20.0, 3.0),
            2,
        );
        fs::write(dir.join(INDEX_NAME), br#"{"version":1}"#).expect("write index");
        let stats = run_foliage_lod0(&dir, 10)
            .expect("fallback lod0")
            .expect("stats");
        assert_eq!(stats.tiles_read, 1);
        assert_eq!(stats.total_instances, 2);

        fs::write(
            dir.join(INDEX_NAME),
            br#"{"version":1,"tiles":[{"file":"../escape.wti"}]}"#,
        )
        .expect("write escape index");
        let err = run_foliage_lod0(&dir, 10).expect_err("escape rejected");
        assert!(err.to_string().contains("escapes foliage directory"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_wti_returns_error_without_writing_lod0_bin() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join(INDEX_NAME), br#"{"version":1}"#).expect("write index");
        fs::write(dir.join("0_0.wti"), b"corrupt").expect("write corrupt wti");
        assert!(run_foliage_lod0(&dir, 10).is_err());
        assert!(!dir.join(LOD0_FILE_NAME).exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
