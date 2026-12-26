//! The `terrain` stage for one map: the HD bake of every ADT, cut into 512 px zoom-8 tiles, then the world pyramid above them.
//!
//! Each ADT is baked from its `_tex0.adt` texture layers and its root `.adt` shading at 1024 x 1024 px. When the layers or
//! the shading cannot be read, or the bake fails, the minimap texture is used instead, upscaled to 1024 px. Liquid
//! transparency (`MH2O`), terrain holes, minimum altitude and dark `MCCV` rims are then masked, as the Python importer
//! does. Each batch of ADTs is read from CASC on this thread, its textures are decoded into a shared cache with a byte cap,
//! and the batch is baked and written in parallel. Tiles and `world/liquids.png` are written atomically, and every run
//! rebuilds the pyramid from the tiles on disk, so other maps' tiles are kept.
//!
//! When `write_db` is set, the `maps` row of the map is upserted after its liquid map is written, as the Python importer
//! does. The connection string is required before any work starts.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use bakers::liquid::{
    LIQUID_MAP_CELL_PX, build_map_liquid_rgb_patches, liquid_cell_count, water_cell_count,
};
use bakers::terrain_hd::{AdtInputs, HdNotice, TextureCache, compose_adt};
use bakers::tiles::{
    MAX_ZOOM, MIN_ZOOM, TILE_SIZE, children_of, compose_parent, parent_of, tile_relative_path,
};
use bakers::webp::{WEBP_QUALITY, decode_rgba, encode_lossy};
use bakers::world::{LAYOUT, Placement, WORLD_SIZE_ADT, placement_of, validate_layout, world_cell};
use rayon::prelude::*;
use wowread::Key;
use wowread::WowReadError;
use wowread::adt::{CHUNK_COUNT, extract_mdid};
use wowread::chunk::find_chunk;
use wowread::listfile::Listfile;
use wowread::mh2o::{
    ChunkLiquid, NO_LIQUID, parse_liquid_cells, parse_liquid_depths, parse_mh2o_chunks,
};
use wowread::wdt::{GRID_SIZE, MapFileDataIds, maid_index, parse_maid};

use crate::db::maps::{MapRow, adt_bounds, upsert_map};
use crate::db::{DbError, required_url, to_i32};
use crate::error::CliError;
use crate::fs_io::{LISTFILE_NAME, ensure_listfile, write_atomic};
use crate::install::{InstallStorage, open_install};
use crate::progress::Progress;
use crate::settings::Settings;
use crate::stages::liquids::{world_liquid_map_file, write_world_liquid_map};
use crate::telemetry::{maps_step, outgoing_headers, step};

/// Stage name used in logs and progress events.
const STAGE: &str = "terrain";

/// ADTs read from CASC before their tiles are baked in parallel. Bounds the memory of one batch.
const CHUNK_ADTS: usize = 64;

/// Cap on the decoded diffuse textures kept between batches, in bytes. Each texture is 64 x 64 RGB, 12 KiB.
const TEXTURE_CACHE_BYTES: usize = 256 * 1024 * 1024;

/// WDT `FileDataIDs` for maps that may be missing from the community listfile.
const KNOWN_WDT_FDIDS: &[(u32, u32)] = &[(2991, 7_198_644)];

/// One ADT to import: its position in the map's own numbering, its `FileDataIDs` and the minimap's encoding key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AdtPlan {
    x: i32,
    y: i32,
    minimap_fdid: u32,
    root_fdid: u32,
    tex0_fdid: u32,
    ekey: Key,
}

/// Outcome of baking and encoding one planned ADT: the plan and either its world cell or the error.
type AdtOutcome = (AdtPlan, Result<(i32, i32), CliError>);

/// The inputs read from CASC for one ADT, ready to bake.
#[derive(Debug)]
struct AdtJob {
    /// The planned ADT.
    plan: AdtPlan,
    /// The root `.adt` bytes, or `None` when absent or unreadable.
    root: Option<Vec<u8>>,
    /// The `_tex0.adt` bytes, or `None` when absent, unreadable or with an invalid `MDID`.
    tex0: Option<Vec<u8>>,
    /// The minimap BLP bytes, or `None` when they could not be read.
    minimap: Option<Vec<u8>>,
    /// The diffuse `FileDataIDs` of the `MDID` table, which the cache must keep for this batch.
    textures: Vec<u32>,
    /// The `128 x 128` liquid cells from `MH2O`, or `None` when absent or unreadable.
    liquid_cells: Option<Vec<u16>>,
    /// The `128 x 128` liquid depths (`0..=255`) from `MH2O`, or `None` when absent or unreadable.
    liquid_depths: Option<Vec<u8>>,
    /// The 256 per-chunk `MH2O` summaries for `world/liquids.png`, or `None` when absent or unreadable.
    chunk_liquids: Option<Vec<Option<ChunkLiquid>>>,
}

/// Counters of one map run, logged in `terrain.summary`.
#[derive(Debug, Default)]
struct Counts {
    adt_entries: u64,
    excluded: u64,
    without_minimap: u64,
    adts_with_liquid: u64,
    adts_without_liquid: u64,
    liquid_cells: u64,
    transparent_cells: u64,
    liquid_types: BTreeMap<u16, u64>,
    liquid_errors: u64,
    tiles_read: u64,
    tiles_written: u64,
    skipped: u64,
    errors: u64,
}

/// Imports one map into the world pyramid under `TILES_DIR/world`.
///
/// Runs the stages in order: open the install, load the listfile of the map, plan the ADTs from the WDT, bake and write the
/// base tiles, then rebuild the pyramid above them. Nothing is written to the install.
///
/// # Arguments
///
/// * `settings` - Environment settings: install root, product, tile volume, cache folder and `DATABASE_URL`.
/// * `map_id` - Client map id, a key of [`LAYOUT`].
/// * `write_db` - When true, the `maps` row of the map is upserted through [`crate::db::maps::upsert_map`] once the
///   liquid map is written. `DATABASE_URL` must then be set.
///
/// # Returns
///
/// `Ok(())` when every planned tile was written.
///
/// # Errors
///
/// Returns [`CliError::Encode`] for a layout error, [`CliError::Read`] when the install or the WDT cannot be read,
/// [`CliError::Io`] for a failed write, [`CliError::Import`] when no tile was written, some tile failed or
/// `DATABASE_URL` is not set while `write_db` is true, and [`CliError::Import`] wrapping a database failure when the
/// `maps` row cannot be written.
pub fn run_map(settings: &Settings, map_id: u32, write_db: bool) -> Result<(), CliError> {
    if write_db {
        required_url(settings)?;
    }
    validate_layout(LAYOUT)?;
    let placement = placement_of(map_id, LAYOUT)?;
    let name = placement.internal_name;
    let mut counts = Counts::default();

    let (mut storage, build) = step("casc.open", || {
        open_install(&settings.wow_root, &settings.wow_product)
    })?;
    tracing::info!(
        event = "casc.ready",
        build = build.as_str(),
        product = settings.wow_product.as_str()
    );

    let listfile = load_listfile(settings, name)?;
    let plans = plan_adts(&mut storage, &listfile, &placement, &mut counts)?;
    let mut adt_chunks: BTreeMap<(i32, i32), Vec<Option<ChunkLiquid>>> = BTreeMap::new();
    let base = write_base_tiles(
        &mut storage,
        &plans,
        settings,
        &placement,
        &mut counts,
        &mut adt_chunks,
    );
    if base.is_empty() {
        return Err(CliError::Import(format!(
            "no minimap tile was written for map {name}"
        )));
    }

    let touched = touched_tiles(&base);
    step("pyramid.build", || {
        build_pyramid(&settings.tiles_dir, touched, &mut counts);
        Ok(())
    })?;
    if counts.errors > 0 {
        return Err(CliError::Import(format!(
            "{} tile(s) failed",
            counts.errors
        )));
    }

    let patches = step("liquid_map.build", || {
        Ok(build_map_liquid_rgb_patches(&adt_chunks, &placement)?)
    })?;
    let liquid_map_path = world_liquid_map_file(&settings.tiles_dir);
    step("liquid_map.write", || {
        write_world_liquid_map(
            &liquid_map_path,
            WORLD_SIZE_ADT,
            &patches,
            LIQUID_MAP_CELL_PX,
        )
    })?;
    tracing::info!(
        event = "liquid_map.written",
        path = %liquid_map_path.display(),
        patches = patches.len() as u64,
    );

    if write_db {
        let url = required_url(settings)?;
        let row = maps_row(map_id, &build, &placement, &base)?;
        let map_id_db = row.id;
        maps_step("db.upsert", map_id_db, || {
            upsert_map(url, &row).map_err(CliError::from)
        })?;
    }

    let liquid_types = liquid_types_json(&counts.liquid_types);
    tracing::info!(
        event = "terrain.summary",
        map_id,
        adt_entries = counts.adt_entries,
        excluded = counts.excluded,
        without_minimap = counts.without_minimap,
        tiles_read = counts.tiles_read,
        tiles_written = counts.tiles_written,
        skipped = counts.skipped,
        errors = counts.errors,
        adts_written = base.len() as u64,
        adts_with_liquid = counts.adts_with_liquid,
        adts_without_liquid = counts.adts_without_liquid,
        liquid_cells = counts.liquid_cells,
        transparent_cells = counts.transparent_cells,
        liquid_types = %liquid_types,
        liquid_errors = counts.liquid_errors,
        db_written = write_db,
    );
    Ok(())
}

/// Builds the `maps` row of a terrain run, as the Python importer's `MapRow(...)` call does.
///
/// The ADT bounds are the bounding box of the base tiles written in this run, in the map's own ADT numbering (the world
/// cell minus the placement offset), or `0` everywhere when none was written, as the Python importer uses `(0, 0, 0, 0)`.
///
/// # Arguments
///
/// * `map_id` - Client map id, written to `maps.id`.
/// * `build` - Client build the run read from, written to `maps.build`.
/// * `placement` - Placement of the map: its internal name and world offset.
/// * `base` - World cells of the base tiles written in this run.
///
/// # Returns
///
/// The row, ready for [`upsert_map`].
///
/// # Errors
///
/// Returns [`DbError::Value`] when `map_id` does not fit the `integer` column `maps.id`.
fn maps_row(
    map_id: u32,
    build: &str,
    placement: &Placement,
    base: &BTreeSet<(i32, i32)>,
) -> Result<MapRow, DbError> {
    // `base` holds world cells; `maps.adt_*` stores the map's own ADT numbering, as the Python importer does.
    let bounds = adt_bounds(
        base.iter()
            .map(|&(x, y)| (x - placement.world_x, y - placement.world_y)),
    )
    .unwrap_or_default();
    Ok(MapRow {
        id: to_i32("maps.id", i128::from(map_id))?,
        internal_name: placement.internal_name.to_owned(),
        build: build.to_owned(),
        min_zoom: to_i32("maps.min_zoom", i128::from(MIN_ZOOM))?,
        max_zoom: to_i32("maps.max_zoom", i128::from(MAX_ZOOM))?,
        tile_size: to_i32("maps.tile_size", i128::from(TILE_SIZE))?,
        adt_min_x: bounds.min_x,
        adt_max_x: bounds.max_x,
        adt_min_y: bounds.min_y,
        adt_max_y: bounds.max_y,
        world_x: placement.world_x,
        world_y: placement.world_y,
        display_baseline_z: placement.min_terrain_z.unwrap_or(0.0),
    })
}

/// Makes sure the listfile is cached and loads the entries of one map.
///
/// # Arguments
///
/// * `settings` - Environment settings; `cache_dir` holds the listfile.
/// * `name` - Internal map name, for example `azeroth`.
///
/// # Returns
///
/// The listfile restricted to the map's paths.
///
/// # Errors
///
/// Returns [`CliError::Http`] when the download fails, and [`CliError::Io`] when the cache cannot be read or written.
pub(crate) fn load_listfile(settings: &Settings, name: &str) -> Result<Listfile, CliError> {
    let cache_file = settings.cache_dir.join("listfile").join(LISTFILE_NAME);
    let path = step("listfile.ensure", || {
        ensure_listfile(&cache_file, &outgoing_headers())
    })?;
    let prefix = format!("world/maps/{name}/");
    step("listfile.load", || {
        let bytes = fs::read(&path).map_err(|source| CliError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let listfile = Listfile::parse(&bytes, |lowered| lowered.starts_with(&prefix));
        tracing::info!(event = "listfile.loaded", entries = listfile.len() as u64);
        Ok(listfile)
    })
}

/// Reads the WDT and plans one tile per ADT that has a resolvable minimap texture.
///
/// The ADT `(x, y)` comes from the listfile name when it is known, and from the `MAID` slot otherwise.
///
/// # Arguments
///
/// * `storage` - Open CASC storage of the install.
/// * `listfile` - The listfile restricted to the map.
/// * `placement` - Placement of the map.
/// * `counts` - Counters of the run; updated in place.
///
/// # Returns
///
/// The planned ADTs whose minimap encoding key resolved.
///
/// # Errors
///
/// Returns [`CliError::Read`] when the WDT is not known or cannot be read or parsed.
fn plan_adts(
    storage: &mut InstallStorage,
    listfile: &Listfile,
    placement: &Placement,
    counts: &mut Counts,
) -> Result<Vec<AdtPlan>, CliError> {
    let name = placement.internal_name;
    let wdt_path = format!("world/maps/{name}/{name}.wdt");
    let wdt_fdid = resolve_wdt(placement, listfile, &wdt_path)?;
    let records = step("wdt.read", || {
        Ok(parse_maid(&storage.read_fdid(wdt_fdid)?)?)
    })?;

    let root_ids: HashSet<u32> = records
        .iter()
        .flatten()
        .map(|record| record.root_adt)
        .filter(|id| *id != 0)
        .collect();
    let root_names = listfile.paths_of(&root_ids);
    let mut planned = Vec::new();
    step("adt.plan", || {
        for (index, record) in records.iter().enumerate() {
            let Some(record) = record else {
                continue;
            };
            counts.adt_entries += 1;
            let (x, y) = resolve_adt_coords(index, record.root_adt, &root_names, name);
            if placement.exclusion.excludes(x, y) {
                counts.excluded += 1;
                continue;
            }
            if record.minimap_texture == 0 {
                counts.without_minimap += 1;
                continue;
            }
            planned.push(planned_adt(record, x, y));
        }
        Ok(())
    })?;
    if counts.excluded > 0 {
        tracing::info!(
            event = "adt.excluded",
            map_id = placement.map_id,
            count = counts.excluded
        );
    }

    let wanted: HashSet<u32> = planned.iter().map(|plan| plan.minimap_fdid).collect();
    let resolved: HashMap<u32, Key> =
        step("minimap.locate", || Ok(storage.locate_fdids(&wanted)?))?;
    let mut resolvable = Vec::with_capacity(planned.len());
    for plan in planned {
        if let Some(ekey) = resolved.get(&plan.minimap_fdid) {
            resolvable.push(AdtPlan {
                ekey: *ekey,
                ..plan
            });
        } else {
            counts.skipped += 1;
            tracing::warn!(
                event = "minimap.unresolved",
                x = plan.x,
                y = plan.y,
                file_data_id = plan.minimap_fdid
            );
        }
    }
    Ok(resolvable)
}

/// Builds an unresolved plan from one `MAID` record. The encoding key is filled in after the lookup.
///
/// # Arguments
///
/// * `record` - The `MAID` record of the ADT.
/// * `x` - ADT column in the map's own numbering.
/// * `y` - ADT row in the map's own numbering.
///
/// # Returns
///
/// The plan, with an all-zero encoding key.
fn planned_adt(record: &MapFileDataIds, x: i32, y: i32) -> AdtPlan {
    AdtPlan {
        x,
        y,
        minimap_fdid: record.minimap_texture,
        root_fdid: record.root_adt,
        tex0_fdid: record.tex0_adt,
        ekey: [0; 16],
    }
}

/// Returns the WDT `FileDataID` of a map: from the listfile, or from the known table.
///
/// # Arguments
///
/// * `placement` - Placement of the map, which gives its id.
/// * `listfile` - The listfile restricted to the map.
/// * `wdt_path` - The WDT path, for example `world/maps/azeroth/azeroth.wdt`.
///
/// # Returns
///
/// The `FileDataID`.
///
/// # Errors
///
/// Returns [`CliError::Read`] when the WDT is neither in the listfile nor in the known table.
pub(crate) fn resolve_wdt(
    placement: &Placement,
    listfile: &Listfile,
    wdt_path: &str,
) -> Result<u32, CliError> {
    listfile
        .fdid_of(wdt_path)
        .or_else(|| {
            KNOWN_WDT_FDIDS
                .iter()
                .find(|(map_id, _)| *map_id == placement.map_id)
                .map(|(_, fdid)| *fdid)
        })
        .ok_or_else(|| {
            CliError::Read(WowReadError::MissingFile(format!(
                "{wdt_path} is not in the community listfile"
            )))
        })
}

/// Returns the ADT `(x, y)` of a `MAID` slot: from the root file's listfile name, or from the slot itself.
///
/// # Arguments
///
/// * `index` - Slot index `y * 64 + x` in the `MAID` list.
/// * `root_fdid` - `FileDataID` of the root ADT (may be 0).
/// * `root_names` - Listfile paths of the root files, keyed by `FileDataID`.
/// * `name` - Internal map name.
///
/// # Returns
///
/// The ADT `(x, y)` in the map's own numbering.
fn resolve_adt_coords(
    index: usize,
    root_fdid: u32,
    root_names: &HashMap<u32, String>,
    name: &str,
) -> (i32, i32) {
    let parsed = root_names
        .get(&root_fdid)
        .and_then(|path| parse_adt_path(path, name));
    let fallback = (
        i32::try_from(index % GRID_SIZE).unwrap_or(0),
        i32::try_from(index / GRID_SIZE).unwrap_or(0),
    );
    match parsed {
        Some((x, y)) => {
            let matches_slot = usize::try_from(x)
                .ok()
                .zip(usize::try_from(y).ok())
                .and_then(|(column, row)| maid_index(column, row).ok())
                == Some(index);
            if !matches_slot {
                tracing::warn!(
                    event = "adt.maid_order_mismatch",
                    maid_index = index as u64,
                    x,
                    y
                );
            }
            (x, y)
        }
        None => fallback,
    }
}

/// Parses `world/maps/<name>/<name>_<x>_<y>.adt` into its coordinates.
///
/// # Arguments
///
/// * `path` - The lowercase listfile path.
/// * `name` - Internal map name.
///
/// # Returns
///
/// The coordinates, or `None` when the path does not have that shape.
fn parse_adt_path(path: &str, name: &str) -> Option<(i32, i32)> {
    let stem = path
        .strip_prefix(&format!("world/maps/{name}/{name}_"))?
        .strip_suffix(".adt")?;
    let (x, y) = stem.split_once('_')?;
    Some((x.parse().ok()?, y.parse().ok()?))
}

/// Maps a read error to the name of the Python exception it corresponds to, for the `reason` field of the logs.
///
/// # Arguments
///
/// * `error` - The read error.
///
/// # Returns
///
/// The Python class name: `EncryptedBlockError`, `MissingFileError`, `FormatError`, `UnsupportedBlockError`, `LimitExceeded`, `Table`, or `OSError`.
fn reason_of(error: &WowReadError) -> &'static str {
    match error {
        WowReadError::EncryptedBlock { .. } => "EncryptedBlockError",
        WowReadError::MissingFile(_) => "MissingFileError",
        WowReadError::Format(_) => "FormatError",
        WowReadError::UnsupportedBlock { .. } => "UnsupportedBlockError",
        WowReadError::LimitExceeded { .. } => "LimitExceeded",
        WowReadError::Table(_) => "Table",
        WowReadError::Source(_) => "OSError",
    }
}

/// Tells whether a read error is one that the Python reader catches and turns into a skip or a fallback.
///
/// # Arguments
///
/// * `error` - The read error.
///
/// # Returns
///
/// True for encrypted, missing, malformed and unsupported files; false for failures of the byte source.
fn is_file_error(error: &WowReadError) -> bool {
    matches!(
        error,
        WowReadError::EncryptedBlock { .. }
            | WowReadError::MissingFile(_)
            | WowReadError::Format(_)
            | WowReadError::UnsupportedBlock { .. }
    )
}

/// Root `.adt` bytes together with the parsed `MH2O` liquid outputs of one ADT.
type ParsedMh2o = (Vec<u16>, Vec<u8>, Vec<Option<ChunkLiquid>>);

/// Result of reading one ADT's root `.adt` and its `MH2O` liquid data.
struct RootAndLiquid {
    root: Option<Vec<u8>>,
    liquid_cells: Option<Vec<u16>>,
    liquid_depths: Option<Vec<u8>>,
    chunk_liquids: Option<Vec<Option<ChunkLiquid>>>,
}

/// Parses the `MH2O` chunk of a root `.adt` into cells, depths, and per-chunk summaries.
///
/// # Arguments
///
/// * `root_bytes` - Complete bytes of the root `.adt` file.
///
/// # Returns
///
/// `Some((cells, depths, chunk_liquids))` when an `MH2O` chunk is present, or `None` when absent.
///
/// # Errors
///
/// Returns [`WowReadError::Format`] when the chunk table or `MH2O` payload is malformed.
fn parse_root_mh2o(root_bytes: &[u8]) -> Result<Option<ParsedMh2o>, WowReadError> {
    let Some(mh2o_payload) = find_chunk(root_bytes, b"MH2O")? else {
        return Ok(None);
    };
    let cells = parse_liquid_cells(mh2o_payload)?;
    let depths = parse_liquid_depths(mh2o_payload)?;
    let chunks = parse_mh2o_chunks(mh2o_payload)?;
    Ok(Some((cells, depths, chunks)))
}

/// Reads the root `.adt` of one planned ADT and extracts its `MH2O` liquid cells, depths, and chunk summaries.
///
/// An ADT without a root `FileDataID`, or whose root or `MH2O` chunk cannot be read, logs `liquid.unreadable` (on read
/// or parse failures) and increments the corresponding liquid counter, while preserving the root bytes if they were read.
///
/// # Arguments
///
/// * `storage` - Open CASC storage of the install.
/// * `plan` - The planned ADT.
/// * `counts` - Counters of the run; updated in place.
///
/// # Returns
///
/// The root bytes and optional liquid data.
///
/// # Errors
///
/// Returns [`CliError::Read`] when reading from CASC fails with a non-file I/O error.
fn read_root_and_liquid(
    storage: &mut InstallStorage,
    plan: &AdtPlan,
    counts: &mut Counts,
) -> Result<RootAndLiquid, CliError> {
    if plan.root_fdid == 0 {
        counts.adts_without_liquid += 1;
        return Ok(RootAndLiquid {
            root: None,
            liquid_cells: None,
            liquid_depths: None,
            chunk_liquids: None,
        });
    }
    let root_bytes = match storage.read_fdid(plan.root_fdid) {
        Ok(bytes) => bytes,
        Err(error) if is_file_error(&error) => {
            counts.liquid_errors += 1;
            tracing::warn!(
                event = "liquid.unreadable",
                x = plan.x,
                y = plan.y,
                file_data_id = plan.root_fdid,
                reason = reason_of(&error),
                message = %error,
            );
            return Ok(RootAndLiquid {
                root: None,
                liquid_cells: None,
                liquid_depths: None,
                chunk_liquids: None,
            });
        }
        Err(error) => return Err(CliError::Read(error)),
    };

    match parse_root_mh2o(&root_bytes) {
        Ok(Some((cells, depths, chunks))) => {
            counts.adts_with_liquid += 1;
            counts.liquid_cells += liquid_cell_count(&cells) as u64;
            counts.transparent_cells += water_cell_count(&cells) as u64;
            for &cell in &cells {
                if cell != NO_LIQUID {
                    *counts.liquid_types.entry(cell).or_insert(0) += 1;
                }
            }
            Ok(RootAndLiquid {
                root: Some(root_bytes),
                liquid_cells: Some(cells),
                liquid_depths: Some(depths),
                chunk_liquids: Some(chunks),
            })
        }
        Ok(None) => {
            counts.adts_without_liquid += 1;
            Ok(RootAndLiquid {
                root: Some(root_bytes),
                liquid_cells: None,
                liquid_depths: None,
                chunk_liquids: None,
            })
        }
        Err(error) => {
            counts.liquid_errors += 1;
            tracing::warn!(
                event = "liquid.unreadable",
                x = plan.x,
                y = plan.y,
                file_data_id = plan.root_fdid,
                reason = reason_of(&error),
                message = %error,
            );
            Ok(RootAndLiquid {
                root: Some(root_bytes),
                liquid_cells: None,
                liquid_depths: None,
                chunk_liquids: None,
            })
        }
    }
}

/// Reads the `_tex0.adt` of one planned ADT and loads its diffuse textures into the cache.
///
/// The textures that the cache does not hold yet are looked up as local files. A missing or unreadable texture is recorded
/// as unavailable, so it is looked up only once per run. The `MDID` table is returned even when the textures are missing.
///
/// # Arguments
///
/// * `storage` - Open CASC storage of the install.
/// * `plan` - The planned ADT.
/// * `cache` - Decoded textures of the run; updated in place.
///
/// # Returns
///
/// The `_tex0.adt` bytes, or `None`, and the `MDID` `FileDataIDs` (empty when the file is absent or invalid).
///
/// # Errors
///
/// Returns [`CliError::Read`] when the local lookup of the textures fails.
fn read_tex0_and_textures(
    storage: &mut InstallStorage,
    plan: &AdtPlan,
    cache: &mut TextureCache,
) -> Result<(Option<Vec<u8>>, Vec<u32>), CliError> {
    if plan.tex0_fdid == 0 {
        return Ok((None, Vec::new()));
    }
    let tex0 = match storage.read_fdid(plan.tex0_fdid) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(
                event = "tex0.unreadable",
                x = plan.x,
                y = plan.y,
                file_data_id = plan.tex0_fdid,
                reason = reason_of(&error),
                message = %error,
            );
            return Ok((None, Vec::new()));
        }
    };
    let mdid = match extract_mdid(&tex0) {
        Ok(mdid) => mdid,
        Err(error) => {
            tracing::warn!(
                event = "tex0.invalid_mdid",
                x = plan.x,
                y = plan.y,
                file_data_id = plan.tex0_fdid,
                reason = reason_of(&error),
                message = %error,
            );
            return Ok((None, Vec::new()));
        }
    };

    let mut seen = HashSet::new();
    let missing: Vec<u32> = mdid
        .iter()
        .copied()
        .filter(|fdid| *fdid != 0 && !cache.contains(*fdid) && seen.insert(*fdid))
        .collect();
    if !missing.is_empty() {
        let wanted: HashSet<u32> = missing.iter().copied().collect();
        let local = storage.locate_local_fdids(&wanted)?;
        for fdid in missing {
            let Some(ekey) = local.get(&fdid) else {
                cache.mark_unavailable(fdid);
                tracing::warn!(event = "hd_texture.missing_local", file_data_id = fdid);
                continue;
            };
            match storage.read_ekey(ekey) {
                Ok(blp) => cache.insert_blp(fdid, &blp),
                Err(error) => {
                    cache.mark_unavailable(fdid);
                    tracing::warn!(
                        event = "hd_texture.unreadable",
                        file_data_id = fdid,
                        reason = reason_of(&error),
                        message = %error,
                    );
                }
            }
        }
    }
    Ok((Some(tex0), mdid))
}

/// Reads the inputs of one ADT: its root, its `_tex0.adt` with the textures, and its minimap.
///
/// The order and the fallback rules follow the Python importer. A minimap that cannot be read is skipped with
/// `tile.skipped` when the HD inputs are missing too, and logged as `tile.minimap_fallback_skipped` otherwise. A malformed
/// minimap is `tile.read_failed` or `tile.minimap_fallback_failed` on the same two conditions.
///
/// # Arguments
///
/// * `storage` - Open CASC storage of the install.
/// * `plan` - The planned ADT.
/// * `cache` - Decoded textures of the run; updated in place.
/// * `counts` - Counters of the run; updated in place.
///
/// # Returns
///
/// The job to bake, or `None` when the ADT is skipped or failed.
///
/// # Errors
///
/// Returns [`CliError::Read`] when the local lookup of the textures fails.
fn read_adt(
    storage: &mut InstallStorage,
    plan: &AdtPlan,
    cache: &mut TextureCache,
    counts: &mut Counts,
) -> Result<Option<AdtJob>, CliError> {
    let root_and_liquid = read_root_and_liquid(storage, plan, counts)?;
    let (tex0, textures) = read_tex0_and_textures(storage, plan, cache)?;
    let hd_available = tex0.is_some() && root_and_liquid.root.is_some();

    let minimap = match storage.read_ekey(&plan.ekey) {
        Ok(bytes) => {
            counts.tiles_read += 1;
            Some(bytes)
        }
        Err(error)
            if matches!(
                error,
                WowReadError::EncryptedBlock { .. } | WowReadError::MissingFile(_)
            ) =>
        {
            if !hd_available {
                counts.skipped += 1;
                tracing::warn!(
                    event = "tile.skipped",
                    x = plan.x,
                    y = plan.y,
                    file_data_id = plan.minimap_fdid,
                    reason = reason_of(&error),
                    message = %error,
                );
                return Ok(None);
            }
            tracing::warn!(
                event = "tile.minimap_fallback_skipped",
                x = plan.x,
                y = plan.y,
                file_data_id = plan.minimap_fdid,
                reason = reason_of(&error),
                message = %error,
            );
            None
        }
        Err(error) if is_file_error(&error) => {
            if !hd_available {
                counts.errors += 1;
                tracing::error!(
                    event = "tile.read_failed",
                    x = plan.x,
                    y = plan.y,
                    file_data_id = plan.minimap_fdid,
                    error_type = reason_of(&error),
                    error_message = %error,
                );
                return Ok(None);
            }
            tracing::warn!(
                event = "tile.minimap_fallback_failed",
                x = plan.x,
                y = plan.y,
                file_data_id = plan.minimap_fdid,
                reason = reason_of(&error),
                message = %error,
            );
            None
        }
        Err(error) => {
            counts.errors += 1;
            tracing::error!(
                event = "tile.read_failed",
                x = plan.x,
                y = plan.y,
                file_data_id = plan.minimap_fdid,
                error_type = reason_of(&error),
                error_message = %error,
            );
            return Ok(None);
        }
    };

    Ok(Some(AdtJob {
        plan: *plan,
        root: root_and_liquid.root,
        tex0,
        minimap,
        textures,
        liquid_cells: root_and_liquid.liquid_cells,
        liquid_depths: root_and_liquid.liquid_depths,
        chunk_liquids: root_and_liquid.chunk_liquids,
    }))
}

/// Writes the base tiles of every planned ADT: reads from CASC on this thread, bakes and encodes in parallel.
///
/// # Arguments
///
/// * `storage` - Open CASC storage; reads run sequentially because the storage is not shared between threads.
/// * `plans` - The planned ADTs with their encoding keys.
/// * `settings` - Environment settings; `tiles_dir` receives the tiles.
/// * `placement` - Placement of the map, which gives the world cells and the masks.
/// * `counts` - Counters of the run; updated in place.
/// * `adt_chunks` - Per-ADT `MH2O` chunk summaries populated in place, keyed by map-local `(x, y)`.
///
/// # Returns
///
/// The world cells of the ADTs whose tiles were written.
fn write_base_tiles(
    storage: &mut InstallStorage,
    plans: &[AdtPlan],
    settings: &Settings,
    placement: &Placement,
    counts: &mut Counts,
    adt_chunks: &mut BTreeMap<(i32, i32), Vec<Option<ChunkLiquid>>>,
) -> BTreeSet<(i32, i32)> {
    let mut base = BTreeSet::new();
    let mut cache = TextureCache::new(TEXTURE_CACHE_BYTES);
    let mut progress = Progress::new("terrain.progress", STAGE, plans.len());
    let span = tracing::Span::current();
    let empty_chunks = vec![None; CHUNK_COUNT];
    let mut done = 0usize;
    for chunk in plans.chunks(CHUNK_ADTS) {
        let mut jobs: Vec<AdtJob> = Vec::with_capacity(chunk.len());
        for plan in chunk {
            match read_adt(storage, plan, &mut cache, counts) {
                Ok(Some(job)) => jobs.push(job),
                Ok(None) => {}
                Err(error) => {
                    counts.errors += 1;
                    tracing::error!(
                        event = "tile.read_failed",
                        x = plan.x,
                        y = plan.y,
                        file_data_id = plan.minimap_fdid,
                        error_type = "CliError",
                        error_message = %error,
                    );
                }
            }
        }

        let outcomes: Vec<AdtOutcome> = jobs
            .par_iter()
            .map(|job| {
                let outcome =
                    span.in_scope(|| encode_adt(job, &cache, &settings.tiles_dir, placement));
                (job.plan, outcome)
            })
            .collect();

        let keep: HashSet<u32> = jobs
            .iter()
            .flat_map(|job| job.textures.iter().copied())
            .collect();
        for (job, (plan, outcome)) in jobs.into_iter().zip(outcomes) {
            match outcome {
                Ok(cell) => {
                    base.insert(cell);
                    counts.tiles_written += 4;
                    adt_chunks.insert(
                        (plan.x, plan.y),
                        job.chunk_liquids.unwrap_or_else(|| empty_chunks.clone()),
                    );
                }
                Err(error) => {
                    counts.errors += 1;
                    tracing::error!(
                        event = "tile.encode_failed",
                        x = plan.x,
                        y = plan.y,
                        file_data_id = plan.minimap_fdid,
                        error_type = "CliError",
                        error_message = %error,
                    );
                }
            }
        }
        cache.trim(&keep);
        done += chunk.len();
        progress.tick(done);
    }
    base
}

/// Bakes the four zoom-8 tiles of one ADT, logs the fallbacks it used, and writes the tiles.
///
/// # Arguments
///
/// * `job` - The inputs read for the ADT.
/// * `cache` - The decoded textures of the batch.
/// * `tiles_dir` - Root of the tile volume.
/// * `placement` - Placement of the map, which gives the world cell and the masks.
///
/// # Returns
///
/// The world cell of the ADT.
///
/// # Errors
///
/// Returns [`CliError::Encode`] for a layout error or a failed WebP encode, [`CliError::Read`] when neither the HD bake nor
/// the minimap can be produced, and [`CliError::Io`] when a tile cannot be written.
fn encode_adt(
    job: &AdtJob,
    cache: &TextureCache,
    tiles_dir: &Path,
    placement: &Placement,
) -> Result<(i32, i32), CliError> {
    let plan = &job.plan;
    let cell = world_cell(placement, plan.x, plan.y)?;
    let composed = compose_adt(&AdtInputs {
        tex0: job.tex0.as_deref(),
        root: job.root.as_deref(),
        cache,
        fallback_minimap: job.minimap.as_deref(),
        min_terrain_z: placement.min_terrain_z,
        mccv_void_fade: placement.mccv_void_fade,
        liquid_cells: job.liquid_cells.as_deref(),
        liquid_depths: job.liquid_depths.as_deref(),
    })?;
    for notice in &composed.notices {
        log_notice(notice);
    }
    for (index, quadrant) in composed.quadrants.iter().enumerate() {
        let dx = i32::try_from(index % 2).unwrap_or(0);
        let dy = i32::try_from(index / 2).unwrap_or(0);
        let encoded = encode_lossy(quadrant.as_raw(), TILE_SIZE, TILE_SIZE, WEBP_QUALITY)?;
        let path = tiles_dir.join(tile_relative_path(
            MAX_ZOOM,
            cell.0 * 2 + dx,
            cell.1 * 2 + dy,
            "webp",
        ));
        write_atomic(&path, &encoded)?;
    }
    Ok(cell)
}

/// Logs one fallback or skipped mask with the event name of the Python importer.
///
/// # Arguments
///
/// * `notice` - The notice raised while composing an ADT.
fn log_notice(notice: &HdNotice) {
    match notice {
        HdNotice::BakeFallback(message) => {
            tracing::warn!(event = "hd_bake.fallback_to_minimap", error_message = %message);
        }
        HdNotice::HolesMaskSkipped(message) => {
            tracing::warn!(event = "hd_bake.holes_mask_skipped", error_message = %message);
        }
        HdNotice::HeightMaskSkipped(message) => {
            tracing::warn!(event = "hd_bake.height_mask_skipped", error_message = %message);
        }
    }
}

/// Returns the zoom-8 tiles that the base tiles of the given ADTs touch.
///
/// # Arguments
///
/// * `base` - World cells of the ADTs written in this run.
///
/// # Returns
///
/// The four zoom-8 tiles of every ADT, as `(column, row)`.
fn touched_tiles(base: &BTreeSet<(i32, i32)>) -> BTreeSet<(i32, i32)> {
    base.iter()
        .flat_map(|(world_x, world_y)| {
            (0..2).flat_map(move |dy| (0..2).map(move |dx| (world_x * 2 + dx, world_y * 2 + dy)))
        })
        .collect()
}

/// Rebuilds the ancestors of the touched tiles, from zoom 7 down to zoom 0.
///
/// Each level is composed in parallel and logged as `pyramid.level` with the number of tiles written. A failed parent is
/// counted and logged as `tile.compose_failed`; it does not stop the other parents.
///
/// # Arguments
///
/// * `tiles_dir` - Root of the tile volume.
/// * `touched` - The zoom-8 tiles written in this run.
/// * `counts` - Counters of the run; updated in place.
fn build_pyramid(tiles_dir: &Path, touched: BTreeSet<(i32, i32)>, counts: &mut Counts) {
    let span = tracing::Span::current();
    let mut current = touched;
    for zoom in (MIN_ZOOM..MAX_ZOOM).rev() {
        let parents: Vec<(i32, i32)> = current
            .iter()
            .map(|(x, y)| parent_of(*x, *y))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let outcomes: Vec<((i32, i32), Result<bool, CliError>)> = parents
            .par_iter()
            .map(|&(x, y)| {
                let outcome = span.in_scope(|| compose_tile(tiles_dir, zoom, x, y));
                ((x, y), outcome)
            })
            .collect();
        let mut written = BTreeSet::new();
        for ((x, y), outcome) in outcomes {
            match outcome {
                Ok(true) => {
                    written.insert((x, y));
                }
                Ok(false) => {}
                Err(error) => {
                    counts.errors += 1;
                    tracing::error!(event = "tile.compose_failed", zoom, x, y, error_message = %error);
                }
            }
        }
        tracing::info!(
            event = "pyramid.level",
            zoom,
            written = written.len() as u64
        );
        current = written;
    }
}

/// Composes one parent tile from the children on disk and writes it.
///
/// # Arguments
///
/// * `tiles_dir` - Root of the tile volume.
/// * `zoom` - Zoom level of the parent.
/// * `x` - Parent column.
/// * `y` - Parent row.
///
/// # Returns
///
/// `true` when the parent was written, `false` when none of its children exist.
///
/// # Errors
///
/// Returns [`CliError::Io`] or [`CliError::Read`] when a child cannot be read or decoded, and [`CliError::Io`] or
/// [`CliError::Encode`] when the parent cannot be encoded or written.
fn compose_tile(tiles_dir: &Path, zoom: u32, x: i32, y: i32) -> Result<bool, CliError> {
    let mut children: [Option<image::RgbaImage>; 4] = Default::default();
    for (index, (_, _, child_x, child_y)) in children_of(x, y).into_iter().enumerate() {
        children[index] = load_tile(tiles_dir, zoom + 1, child_x, child_y)?;
    }
    if children.iter().all(Option::is_none) {
        return Ok(false);
    }
    let parent = compose_parent(&children);
    let encoded = encode_lossy(parent.as_raw(), TILE_SIZE, TILE_SIZE, WEBP_QUALITY)?;
    write_atomic(
        &tiles_dir.join(tile_relative_path(zoom, x, y, "webp")),
        &encoded,
    )?;
    Ok(true)
}

/// Reads and decodes one tile from the tile volume.
///
/// # Arguments
///
/// * `tiles_dir` - Root of the tile volume.
/// * `zoom` - Zoom level of the tile.
/// * `x` - Tile column.
/// * `y` - Tile row.
///
/// # Returns
///
/// The decoded tile, or `None` when no file exists at that address.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the file cannot be read, and [`CliError::Encode`] when it is not a readable WebP.
fn load_tile(
    tiles_dir: &Path,
    zoom: u32,
    x: i32,
    y: i32,
) -> Result<Option<image::RgbaImage>, CliError> {
    let path = tiles_dir.join(tile_relative_path(zoom, x, y, "webp"));
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(&path).map_err(|source| CliError::Io {
        path: path.display().to_string(),
        source,
    })?;
    Ok(Some(decode_rgba(&bytes)?))
}

/// Formats `liquid_types` counts as a sorted JSON object string, matching the Python importer.
///
/// # Arguments
///
/// * `liquid_types` - Cell counts keyed by liquid type id.
///
/// # Returns
///
/// JSON text such as `{"1250": 16384}`.
fn liquid_types_json(liquid_types: &BTreeMap<u16, u64>) -> String {
    let pairs: Vec<String> = liquid_types
        .iter()
        .map(|(id, count)| format!("\"{id}\": {count}"))
        .collect();
    format!("{{{}}}", pairs.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use bakers::liquid::{FLOW_NEUTRAL_BYTE, LIQUID_CODE_OCEAN, LIQUID_CODE_RIVER};
    use wowread::adt::CHUNKS_PER_SIDE;

    #[test]
    fn maps_row_uses_zero_bounds_when_no_base_tile_was_written() {
        let placement = placement_of(0, LAYOUT).expect("azeroth placement");
        let row = maps_row(0, "10.2.5.52000", &placement, &BTreeSet::new()).expect("maps row");
        assert_eq!(row.id, 0);
        assert_eq!(row.internal_name, placement.internal_name);
        assert_eq!(row.build, "10.2.5.52000");
        assert_eq!(
            (row.adt_min_x, row.adt_max_x, row.adt_min_y, row.adt_max_y),
            (0, 0, 0, 0)
        );
        assert_eq!(row.min_zoom, 0);
        assert_eq!(row.max_zoom, 8);
        assert_eq!(row.tile_size, 512);
        assert_eq!(
            (row.world_x, row.world_y),
            (placement.world_x, placement.world_y)
        );
    }

    #[test]
    fn maps_row_takes_the_bounding_box_of_the_base_tiles() {
        let placement = placement_of(0, LAYOUT).expect("azeroth placement");
        let (ox, oy) = (placement.world_x, placement.world_y);
        let base = BTreeSet::from([(ox + 10, oy + 20), (ox + 12, oy + 18), (ox + 11, oy + 25)]);
        let row = maps_row(0, "build", &placement, &base).expect("maps row");
        assert_eq!(
            (row.adt_min_x, row.adt_max_x, row.adt_min_y, row.adt_max_y),
            (10, 12, 18, 25),
            "bounds are in the map's ADT numbering, not world cells"
        );
    }

    #[test]
    fn maps_row_rejects_a_map_id_outside_the_integer_column() {
        let placement = placement_of(0, LAYOUT).expect("azeroth placement");
        let err = maps_row(u32::MAX, "build", &placement, &BTreeSet::new())
            .expect_err("u32::MAX does not fit maps.id");
        assert!(matches!(
            err,
            DbError::Value {
                field: "maps.id",
                ..
            }
        ));
    }

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("wowmap_terrain_test_{label}_{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn wrap_chunk(id_le: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&id_le);
        out.extend_from_slice(&u32::try_from(payload.len()).expect("len").to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn build_single_chunk_mh2o(liquid_type: u16, depths: Option<[u8; 4]>) -> Vec<u8> {
        // 256 chunk headers (12 bytes each = 3072 bytes). Chunk 0 points to one 1x1 instance at (0, 0).
        let headers_len = CHUNK_COUNT * 12;
        let mut payload = vec![0_u8; headers_len];
        let instance_offset = u32::try_from(payload.len()).expect("offset");
        payload[0..4].copy_from_slice(&instance_offset.to_le_bytes());
        payload[4..8].copy_from_slice(&1_u32.to_le_bytes());

        // SMLiquidInstance (24 bytes): type, lvf, min_h, max_h, x_off, y_off, w, h, exists_at, vertices_at
        let inst_start = payload.len();
        payload.resize(inst_start + 24, 0);
        let vertices_at = if depths.is_some() {
            u32::try_from(payload.len()).expect("vertices offset")
        } else {
            0
        };
        if let Some(d) = depths {
            for _ in 0..4 {
                payload.extend_from_slice(&0.0_f32.to_le_bytes());
            }
            payload.extend_from_slice(&d);
        }

        payload[inst_start..inst_start + 2].copy_from_slice(&liquid_type.to_le_bytes());
        payload[inst_start + 2..inst_start + 4]
            .copy_from_slice(&u16::from(depths.is_none()).to_le_bytes());
        // Cover the full 8x8 chunk when testing transparency without depths, or 1x1 with depths.
        let (width, height) = if depths.is_some() { (1, 1) } else { (8, 8) };
        payload[inst_start + 14] = width;
        payload[inst_start + 15] = height;
        payload[inst_start + 20..inst_start + 24].copy_from_slice(&vertices_at.to_le_bytes());
        payload
    }

    fn synthetic_argb_blp(width: u32, height: u32, bgra: [u8; 4]) -> Vec<u8> {
        let mut blp = vec![0_u8; 148 + (width * height * 4) as usize];
        blp[0..4].copy_from_slice(b"BLP2");
        blp[4..8].copy_from_slice(&1_u32.to_le_bytes());
        blp[8] = 3; // ARGB8888
        blp[9] = 8;
        blp[12..16].copy_from_slice(&width.to_le_bytes());
        blp[16..20].copy_from_slice(&height.to_le_bytes());
        blp[20..24].copy_from_slice(&148_u32.to_le_bytes());
        blp[84..88].copy_from_slice(&(width * height * 4).to_le_bytes());
        for px in blp[148..].chunks_exact_mut(4) {
            px.copy_from_slice(&bgra);
        }
        blp
    }

    #[test]
    fn parse_root_mh2o_handles_missing_valid_and_malformed_chunks() {
        let no_mh2o = wrap_chunk(*b"KNCM", &[0_u8; 32]);
        assert!(parse_root_mh2o(&no_mh2o).expect("valid").is_none());

        let mh2o = build_single_chunk_mh2o(1288, Some([20, 20, 20, 20]));
        let with_mh2o = wrap_chunk(*b"O2HM", &mh2o);
        let (cells, depths, chunks) = parse_root_mh2o(&with_mh2o)
            .expect("valid")
            .expect("has mh2o");
        assert_eq!(cells[0], 1288);
        assert_eq!(cells[1], NO_LIQUID);
        assert_eq!(depths[0], 20);
        assert_eq!(chunks[0].expect("chunk 0").liquid_type, 1288);

        let malformed = wrap_chunk(*b"O2HM", &[0_u8; 16]);
        assert!(matches!(
            parse_root_mh2o(&malformed),
            Err(WowReadError::Format(_))
        ));
    }

    #[test]
    fn encode_adt_applies_mh2o_transparency_and_builds_world_liquids_png() {
        let dir = temp_dir("encode_and_liquids");
        let placement = placement_of(0, LAYOUT).expect("azeroth placement");
        let mh2o = build_single_chunk_mh2o(1288, None);
        let root_adt = wrap_chunk(*b"O2HM", &mh2o);
        let (cells, depths, chunk_liquids) = parse_root_mh2o(&root_adt)
            .expect("valid")
            .expect("has mh2o");
        let minimap = synthetic_argb_blp(16, 16, [200, 150, 100, 255]);

        let job = AdtJob {
            plan: AdtPlan {
                x: 31,
                y: 30,
                minimap_fdid: 1,
                root_fdid: 2,
                tex0_fdid: 0,
                ekey: [0; 16],
            },
            root: Some(root_adt),
            tex0: None,
            minimap: Some(minimap),
            textures: Vec::new(),
            liquid_cells: Some(cells),
            liquid_depths: Some(depths),
            chunk_liquids: Some(chunk_liquids),
        };
        let cache = TextureCache::new(0);
        let cell = encode_adt(&job, &cache, &dir, &placement).expect("encode adt");

        let q0_path = dir.join(tile_relative_path(MAX_ZOOM, cell.0 * 2, cell.1 * 2, "webp"));
        let q0_bytes = fs::read(&q0_path).expect("read q0 webp");
        let q0_img = decode_rgba(&q0_bytes).expect("decode q0 webp");
        // Chunk 0 (top-left 64x64 px of 1024x1024) is covered by river 1288, so top-left pixel is transparent.
        assert!(q0_img.get_pixel(0, 0).0[3] < 10);
        // Bottom-right of quadrant (0,0) has no liquid, so it remains opaque.
        assert_eq!(q0_img.get_pixel(500, 500).0[3], 255);

        let mut adt_chunks = BTreeMap::new();
        adt_chunks.insert(
            (job.plan.x, job.plan.y),
            job.chunk_liquids.expect("chunk liquids"),
        );
        let patches = build_map_liquid_rgb_patches(&adt_chunks, &placement).expect("build patches");
        let dest = world_liquid_map_file(&dir);
        write_world_liquid_map(&dest, WORLD_SIZE_ADT, &patches, LIQUID_MAP_CELL_PX)
            .expect("write world/liquids.png");
        let decoded = image::open(&dest).expect("open png").into_rgb8();
        let chunks_side = u32::try_from(CHUNKS_PER_SIDE).expect("chunks per side");
        let px_x = u32::try_from(cell.0).expect("px_x") * chunks_side;
        let px_y = u32::try_from(cell.1).expect("px_y") * chunks_side;
        assert_eq!(
            decoded.get_pixel(px_x, px_y).0,
            [LIQUID_CODE_RIVER, FLOW_NEUTRAL_BYTE, FLOW_NEUTRAL_BYTE]
        );
        assert_eq!(
            decoded.get_pixel(px_x + 1, px_y).0,
            [LIQUID_CODE_OCEAN, FLOW_NEUTRAL_BYTE, FLOW_NEUTRAL_BYTE]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn liquid_types_json_formats_sorted_map() {
        let mut map = BTreeMap::new();
        map.insert(1288, 64);
        map.insert(1250, 128);
        assert_eq!(liquid_types_json(&map), "{\"1250\": 128, \"1288\": 64}");
    }
}
