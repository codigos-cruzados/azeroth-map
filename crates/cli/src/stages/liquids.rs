//! The `liquids` stage for one map: rebuilds `world/liquids.png` from root ADT `MH2O` chunks.
//!
//! Port of the Python `run_liquids`. Reads the WDT `MAID` and each root `.adt` `MH2O` chunk without decoding BLP
//! textures, baking terrain tiles, or rebuilding the tile pyramid. Every output is written through a `.part` file and
//! renamed into place.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use bakers::liquid::{
    LIQUID_MAP_CELL_PX, build_map_liquid_rgb_patches, compose_world_liquid_map_png,
};
use bakers::world::{LAYOUT, Placement, WORLD_SIZE_ADT, placement_of, validate_layout, world_cell};
use wowread::WowReadError;
use wowread::adt::CHUNK_COUNT;
use wowread::listfile::Listfile;
use wowread::mh2o::{ChunkLiquid, read_mh2o_chunks};
use wowread::wdt::MapFileDataIds;

use crate::db::maps::touch_map_imported_at;
use crate::db::{required_url, to_i32};
use crate::error::CliError;
use crate::fs_io::write_atomic;
use crate::install::open_install;
use crate::settings::Settings;
use crate::stages::dem::{
    RootAdt, load_listfile, read_error_type, read_wdt, resolve_adt_coords, root_names_of,
};
use crate::telemetry::{maps_step, step};

/// Counts and output path of one `liquids` stage run, logged in `liquids.summary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiquidStats {
    /// Total readable ADTs included in the flow grid.
    pub adts_total: u64,
    /// ADTs whose root `.adt` contained an `MH2O` chunk.
    pub adts_with_mh2o: u64,
    /// ADTs whose root `.adt` or `MH2O` chunk could not be read.
    pub liquid_errors: u64,
    /// Number of `16 x 16` RGB patches stamped into `world/liquids.png`.
    pub patches: u64,
    /// Path to the updated `world/liquids.png` file.
    pub path: PathBuf,
}

/// Rebuilds `world/liquids.png` RGB category-and-flow patches for one map using only root ADT `MH2O` chunks.
///
/// # Arguments
///
/// * `settings` - Environment settings (client, tiles, and cache folders).
/// * `map_id` - Client map id, a key of [`LAYOUT`].
/// * `write_db` - When true, `imported_at` of the `maps` row is refreshed through
///   [`crate::db::maps::touch_map_imported_at`] if the row exists. `DATABASE_URL` must then be set.
///
/// # Returns
///
/// Counts and output path of the run.
///
/// # Errors
///
/// Returns [`CliError::Import`] when `write_db` is true and `DATABASE_URL` is not set, or when no root ADT is found,
/// [`CliError::Encode`] for a layout error, [`CliError::Read`] when the install or WDT cannot be read, [`CliError::Io`]
/// when `world/liquids.png` cannot be read or written, and [`CliError::Import`] wrapping a database failure when the
/// `maps` row cannot be touched.
pub fn run_liquids(
    settings: &Settings,
    map_id: u32,
    write_db: bool,
) -> Result<LiquidStats, CliError> {
    if write_db {
        required_url(settings)?;
    }
    validate_layout(LAYOUT)?;
    let placement = placement_of(map_id, LAYOUT)?;
    let name = placement.internal_name;

    step("import.liquids", || {
        let (mut storage, build) = step("casc.open", || {
            open_install(&settings.wow_root, &settings.wow_product)
        })?;
        let listfile = load_listfile(settings, name)?;
        tracing::info!(
            event = "casc.ready",
            build = build.as_str(),
            product = settings.wow_product.as_str()
        );
        let records = read_wdt(&mut storage, &listfile, &placement)?;
        let root_adts = plan_liquid_roots(&records, &listfile, &placement)?;
        if root_adts.is_empty() {
            return Err(CliError::Import(format!(
                "no root ADT found in WDT for map {name}"
            )));
        }

        let mut adt_chunks: BTreeMap<(i32, i32), Vec<Option<ChunkLiquid>>> = BTreeMap::new();
        let mut adts_with_mh2o = 0_u64;
        let mut adts_errors = 0_u64;
        let empty_chunks = vec![None; CHUNK_COUNT];

        step("liquids.read_mh2o", || {
            for root in &root_adts {
                let read_result = storage
                    .read_fdid(root.root_fdid)
                    .and_then(|bytes| read_mh2o_chunks(&bytes));
                match read_result {
                    Ok(Some(chunks)) => {
                        adts_with_mh2o += 1;
                        adt_chunks.insert((root.x, root.y), chunks);
                    }
                    Ok(None) => {
                        adt_chunks.insert((root.x, root.y), empty_chunks.clone());
                    }
                    Err(
                        error @ (WowReadError::EncryptedBlock { .. }
                        | WowReadError::Format(_)
                        | WowReadError::MissingFile(_)
                        | WowReadError::UnsupportedBlock { .. }),
                    ) => {
                        adts_errors += 1;
                        tracing::warn!(
                            event = "liquid.unreadable",
                            x = root.x,
                            y = root.y,
                            file_data_id = root.root_fdid,
                            reason = read_error_type(&error),
                            message = %error,
                        );
                    }
                    Err(error) => return Err(CliError::Read(error)),
                }
            }
            Ok(())
        })?;

        let patches = step("liquid_map.build", || {
            Ok(build_map_liquid_rgb_patches(&adt_chunks, &placement)?)
        })?;

        let dest = world_liquid_map_file(&settings.tiles_dir);
        step("liquid_map.write", || {
            write_world_liquid_map(&dest, WORLD_SIZE_ADT, &patches, LIQUID_MAP_CELL_PX)
        })?;

        let db_touched = if write_db {
            let url = required_url(settings)?;
            let map_id_db = to_i32("maps.id", i128::from(map_id))?;
            maps_step("db.touch_imported_at", map_id_db, || {
                touch_map_imported_at(url, map_id_db).map_err(CliError::from)
            })?
        } else {
            false
        };

        let stats = LiquidStats {
            adts_total: adt_chunks.len() as u64,
            adts_with_mh2o,
            liquid_errors: adts_errors,
            patches: patches.len() as u64,
            path: dest.clone(),
        };
        tracing::info!(
            event = "liquids.summary",
            map_id,
            adts_total = stats.adts_total,
            adts_with_mh2o = stats.adts_with_mh2o,
            liquid_errors = stats.liquid_errors,
            patches = stats.patches,
            path = %dest.display(),
            db_written = write_db,
            db_row_updated = db_touched,
        );
        Ok(stats)
    })
}

/// Plans all non-excluded root ADTs of a map from its WDT `MAID` table.
fn plan_liquid_roots(
    records: &[Option<MapFileDataIds>],
    listfile: &Listfile,
    placement: &Placement,
) -> Result<Vec<RootAdt>, CliError> {
    let name = placement.internal_name;
    let root_names = root_names_of(records, listfile);
    let mut roots = Vec::new();
    let mut excluded_count = 0_u64;

    for (index, record) in records.iter().enumerate() {
        let Some(record) = record else {
            continue;
        };
        if record.root_adt == 0 {
            continue;
        }
        let (x, y) = resolve_adt_coords(index, record.root_adt, &root_names, name)?;
        if placement.exclusion.excludes(x, y) {
            excluded_count += 1;
            continue;
        }
        world_cell(placement, x, y)?;
        roots.push(RootAdt {
            x,
            y,
            root_fdid: record.root_adt,
        });
    }
    if excluded_count > 0 {
        tracing::info!(
            event = "adt.excluded",
            map_id = placement.map_id,
            count = excluded_count
        );
    }
    Ok(roots)
}

/// Returns the path of the shared world liquid map: `TILES_DIR/world/liquids.png`.
pub(crate) fn world_liquid_map_file(tiles_dir: &Path) -> PathBuf {
    tiles_dir.join("world").join("liquids.png")
}

/// Reads any existing `world/liquids.png`, stamps `patches`, and writes the updated PNG atomically via `.part`.
///
/// # Arguments
///
/// * `dest` - Destination path for `world/liquids.png`.
/// * `world_size_adt` - Width and height of the world grid in ADTs.
/// * `patches` - Per-ADT `patch_px x patch_px` RGB patches keyed by world `(x, y)` coordinates.
/// * `patch_px` - Side length in pixels of each ADT patch.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the existing file cannot be read or the output cannot be written, and
/// [`CliError::Encode`] when PNG decoding/encoding or patch dimensions fail.
pub(crate) fn write_world_liquid_map(
    dest: &Path,
    world_size_adt: i32,
    patches: &BTreeMap<(i32, i32), Vec<u8>>,
    patch_px: usize,
) -> Result<(), CliError> {
    let existing = if dest.is_file() {
        Some(fs::read(dest).map_err(|source| CliError::Io {
            path: dest.display().to_string(),
            source,
        })?)
    } else {
        None
    };
    let png = compose_world_liquid_map_png(existing.as_deref(), world_size_adt, patches, patch_px)?;
    write_atomic(dest, &png)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    use bakers::liquid::{FLOW_NEUTRAL_BYTE, LIQUID_CODE_MAGMA, LIQUID_CODE_OCEAN};
    use wowread::wdt::{GRID_SIZE, maid_index};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("wowmap_liquids_test_{label}_{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn run_liquids_with_write_db_and_no_database_url_fails_before_any_work() {
        // The paths do not exist: if the DATABASE_URL check ran after the install was opened, the error would be an I/O
        // or read error instead of the import error below.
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
        let err = run_liquids(&settings, 0, true).expect_err("write_db=true needs DATABASE_URL");
        match err {
            CliError::Import(message) => assert_eq!(message, "DATABASE_URL is not set"),
            other => panic!("expected an import error about DATABASE_URL, got {other}"),
        }
    }

    #[test]
    fn plan_liquid_roots_skips_excluded_and_missing_root_entries() {
        let placement = placement_of(0, LAYOUT).expect("azeroth placement");
        let mut records = vec![None; GRID_SIZE * GRID_SIZE];
        let excluded_idx = maid_index(25, 56).expect("index");
        records[excluded_idx] = Some(MapFileDataIds {
            root_adt: 100,
            obj0_adt: 0,
            obj1_adt: 0,
            tex0_adt: 0,
            lod_adt: 0,
            map_texture: 0,
            map_texture_n: 0,
            minimap_texture: 0,
        });
        let no_root_idx = maid_index(30, 30).expect("index");
        records[no_root_idx] = Some(MapFileDataIds {
            root_adt: 0,
            obj0_adt: 0,
            obj1_adt: 0,
            tex0_adt: 0,
            lod_adt: 0,
            map_texture: 0,
            map_texture_n: 0,
            minimap_texture: 0,
        });
        let valid_idx = maid_index(31, 30).expect("index");
        records[valid_idx] = Some(MapFileDataIds {
            root_adt: 200,
            obj0_adt: 0,
            obj1_adt: 0,
            tex0_adt: 0,
            lod_adt: 0,
            map_texture: 0,
            map_texture_n: 0,
            minimap_texture: 0,
        });

        let listfile = Listfile::parse(b"200;world/maps/azeroth/azeroth_31_30.adt\n", |_| true);
        let roots = plan_liquid_roots(&records, &listfile, &placement).expect("plan roots");
        assert_eq!(
            roots,
            vec![RootAdt {
                x: 31,
                y: 30,
                root_fdid: 200,
            }]
        );
    }

    #[test]
    fn write_world_liquid_map_writes_atomically_and_preserves_existing() {
        let dir = temp_dir("atomic");
        let dest = world_liquid_map_file(&dir);
        let mut patches = BTreeMap::new();
        patches.insert(
            (1, 1),
            vec![LIQUID_CODE_MAGMA; LIQUID_MAP_CELL_PX * LIQUID_MAP_CELL_PX * 3],
        );
        write_world_liquid_map(&dest, 4, &patches, LIQUID_MAP_CELL_PX).expect("write png");
        assert!(dest.is_file());
        assert!(!crate::fs_io::part_path(&dest).exists());

        let decoded = image::open(&dest).expect("open png").into_rgb8();
        assert_eq!(
            decoded.get_pixel(0, 0).0,
            [LIQUID_CODE_OCEAN, FLOW_NEUTRAL_BYTE, FLOW_NEUTRAL_BYTE]
        );
        assert_eq!(
            decoded.get_pixel(16, 16).0,
            [LIQUID_CODE_MAGMA, LIQUID_CODE_MAGMA, LIQUID_CODE_MAGMA]
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
