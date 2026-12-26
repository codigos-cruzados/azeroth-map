//! The `buildings` stage for one map: low-poly `WMB2` meshes per world ADT, the exported building textures and `3d/index.json`.
//!
//! Runs the same stages as the Python importer's `run_buildings`, in the same order:
//! 1. open the install and load the listfile of the map (only the paths the stage uses);
//! 2. read the WDT `MAID` records and collect the `_obj0.adt` files of the non-excluded ADTs;
//! 3. read the `MODF` (WMO) and `MDDF` (M2) placements, deduplicated by `unique_id` in first-seen order;
//! 4. bake each WMO (root, materials, groups, liquid) and each M2 (skin, textures) into world-ADT buckets;
//! 5. encode one `WMB2` per bucket, write `3d/index.json` (merged with the other maps), and refresh the map row unless
//!    `--no-db`.
//!
//! Parsing and encoding run in parallel (rayon). Reads from the install stay on this thread, because the storage is not
//! shared between threads. Results are merged in the Python order, so the outputs are the same bytes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bakers::buildings::cache::ByteCache;
use bakers::buildings::mesh::{
    Anchor, CellChunk, Frame, LocalTriangles, encode_tile_v3, export_target_max, gather_corners,
    group_triangles, is_mega_wmo, m2_triangle_geometry, palette_for_materials, place_triangles,
    referenced_extent,
};
use bakers::buildings::path::is_foliage_path;
use bakers::buildings::texture::{
    TextureMode, average_rgb, encode_export, encode_ktx2_export, is_up_to_date, probe_ktx2,
    probe_webp,
};
use bakers::buildings::{
    BUILDINGS_INDEX_VERSION, FALLBACK_MATERIAL_RGB, MIN_M2_EXTENT_YARDS, wmo_liquid_rgb,
};
use bakers::world::{LAYOUT, Placement, validate_layout, world_cell};
use rayon::prelude::*;
use wowread::adt_objects::{parse_obj0_mddf, parse_obj0_modf};
use wowread::blp::{RgbaBuffer, decode_blp};
use wowread::listfile::Listfile;
use wowread::m2::{M2SkinMesh, MddfEntry, parse_m2, parse_skin};
use wowread::wdt::{GRID_SIZE, maid_index, parse_maid};
use wowread::wmo::{ModfEntry, WmoGroupMesh, WmoRoot, parse_wmo_group, parse_wmo_root};
use wowread::{Key, WowReadError};

use crate::error::CliError;
use crate::fs_io::{LISTFILE_NAME, ensure_listfile, write_atomic};
use crate::install::{InstallStorage, open_install};
use crate::settings::Settings;
use crate::telemetry::{maps_step, outgoing_headers, step};

/// Byte budget of each parsed-asset cache (WMO roots and M2 models). Values beyond it are parsed again when needed.
const ASSET_CACHE_MAX_BYTES: usize = 512 * 1024 * 1024;

/// Placement records read per batch from the `_obj0.adt` files. Bounds the memory of one batch.
const OBJ0_BATCH: usize = 64;

/// WMO groups read and parsed per batch. The groups of a batch are parsed in parallel.
const GROUP_BATCH: usize = 8;

/// WDT FileDataIDs for maps that may be missing from the community listfile.
const KNOWN_WDT_FDIDS: &[(u32, u32)] = &[(2991, 7_198_644)];

/// Buckets of encoded triangles, keyed by world ADT `(wx, wy)`, in the order the chunks were produced.
type Buckets = BTreeMap<(i32, i32), Vec<CellChunk>>;

/// Counts and byte totals of one map run, logged in `buildings.summary`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BuildingsStats {
    /// Non-empty `MAID` records in the map's WDT.
    pub adt_entries: u64,
    /// ADTs skipped because they are excluded from the map.
    pub excluded: u64,
    /// Non-excluded ADTs whose `MAID` entry has no `_obj0.adt`.
    pub without_obj0: u64,
    /// `_obj0.adt` files read and parsed.
    pub obj0_read: u64,
    /// Raw `MODF` records seen in all `_obj0.adt` files.
    pub modf_entries: u64,
    /// Distinct WMO placements, by `unique_id`.
    pub unique_wmos: u64,
    /// Raw `MDDF` records seen in all `_obj0.adt` files.
    pub mddf_entries: u64,
    /// Distinct M2 placements, by `unique_id`.
    pub unique_m2s: u64,
    /// M2 placements skipped for an empty mesh or an extent under the minimum.
    pub m2_skipped_small: u64,
    /// WMO groups baked, counted per placement.
    pub wmo_groups: u64,
    /// Triangles read from the WMO groups and M2 skins, before simplification.
    pub triangles_in: u64,
    /// Triangles written to the tiles.
    pub triangles_out: u64,
    /// `.wmb` files written.
    pub wmb_tiles_written: u64,
    /// Sum of the `.wmb` byte sizes written.
    pub total_bytes: u64,
    /// Building textures exported to `3d/tex/`.
    pub textures_written: u64,
    /// Unreadable `_obj0.adt` files and unresolved or unreadable WMO roots, skipped with a warning.
    pub skipped: u64,
    /// Unreadable WMO roots and groups, skipped with a warning.
    pub wmo_errors: u64,
    /// Unreadable M2 models and skins, skipped with a warning.
    pub m2_errors: u64,
    /// Textures that are missing or unreadable, replaced by the fallback colour.
    pub texture_errors: u64,
}

/// One entry of `3d/index.json`, for a `.wmb` tile written in this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildingsTileEntry {
    /// World ADT column.
    pub wx: i32,
    /// World ADT row.
    pub wy: i32,
    /// Relative `.wmb` file name, `{wx}_{wy}.wmb`.
    pub file: String,
    /// Triangles stored in the tile.
    pub triangles: u64,
    /// Size of the `.wmb` file in bytes.
    pub bytes: u64,
}

impl BuildingsTileEntry {
    /// Serializes the entry in the compact shape the engine reads.
    ///
    /// # Returns
    ///
    /// The entry as a JSON object.
    fn to_json(&self) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        object.insert("wx".to_owned(), serde_json::Value::from(self.wx));
        object.insert("wy".to_owned(), serde_json::Value::from(self.wy));
        object.insert(
            "file".to_owned(),
            serde_json::Value::from(self.file.clone()),
        );
        object.insert(
            "triangles".to_owned(),
            serde_json::Value::from(self.triangles),
        );
        object.insert("bytes".to_owned(), serde_json::Value::from(self.bytes));
        serde_json::Value::Object(object)
    }
}

/// A parsed WMO root: its groups, simplified and coloured, ready to place.
#[derive(Debug)]
struct WmoAsset {
    /// The groups that have triangles or liquid, in group order.
    groups: Vec<CachedGroup>,
}

impl WmoAsset {
    /// Approximate size of the asset in memory, in bytes.
    ///
    /// # Returns
    ///
    /// The sum of the vertex and triangle buffers.
    fn bytes(&self) -> usize {
        self.groups
            .iter()
            .map(|group| {
                group.positions.len() * 36
                    + group.uvs.len() * 24
                    + group.colors.len() * 3
                    + group.fdids.len() * 4
                    + group
                        .liquid
                        .as_ref()
                        .map_or(0, |(positions, _)| positions.len() * 36)
            })
            .sum()
    }
}

/// One simplified WMO group with its per-triangle colour and texture.
#[derive(Debug)]
struct CachedGroup {
    /// Corner positions of each triangle, in local yards.
    positions: Vec<[[f32; 3]; 3]>,
    /// Corner texture coordinates.
    uvs: Vec<[[f32; 2]; 3]>,
    /// Fallback colour of each triangle.
    colors: Vec<[u8; 3]>,
    /// Effective texture FileDataID of each triangle.
    fdids: Vec<u32>,
    /// Triangles read for the group, including the liquid triangles.
    raw_triangles: u64,
    /// Liquid triangles and their colour, when the group has liquid.
    liquid: Option<(Vec<[[f32; 3]; 3]>, [u8; 3])>,
}

/// Parsed M2 model geometry, before texture resolution.
#[derive(Debug)]
struct M2Geometry {
    /// Corner positions of each triangle, in local yards.
    positions: Vec<[[f32; 3]; 3]>,
    /// Corner texture coordinates.
    uvs: Vec<[[f32; 2]; 3]>,
    /// Raw diffuse FileDataID of each triangle, `0` when untextured.
    raw_fdids: Vec<u32>,
    /// Triangles read from the selected skin.
    raw_triangles: u64,
    /// Largest axis extent of the referenced vertices, in yards.
    raw_extent: f64,
    /// Diffuse FileDataIDs that use an alpha-blended material.
    alpha: HashSet<u32>,
}

/// A cached M2 model: its geometry, its path, and its resolved colours once textures are known.
#[derive(Debug, Clone)]
struct M2Entry {
    /// FileDataID the entry is cached under.
    key: u32,
    /// Geometry, shared between placements.
    geometry: Arc<M2Geometry>,
    /// Client path of the model, used for the foliage filter. Empty when unknown.
    path: String,
    /// Colour and effective texture of each triangle, set on the first placement that passes the filters.
    resolved: Option<Arc<(Vec<[u8; 3]>, Vec<u32>)>>,
}

impl M2Entry {
    /// Approximate size of the entry in memory, in bytes.
    ///
    /// # Returns
    ///
    /// The geometry buffers, the path and the resolved colours.
    fn bytes(&self) -> usize {
        let geometry = &self.geometry;
        geometry.positions.len() * 36
            + geometry.uvs.len() * 24
            + geometry.raw_fdids.len() * 4
            + self.path.len()
            + self
                .resolved
                .as_ref()
                .map_or(0, |resolved| resolved.0.len() * 3 + resolved.1.len() * 4)
    }

    /// The entry of a model with no triangles: it is counted as a small placement.
    ///
    /// # Arguments
    ///
    /// * `key` - FileDataID the entry is cached under.
    ///
    /// # Returns
    ///
    /// An entry with empty geometry and an extent of `0`.
    fn empty(key: u32) -> Self {
        Self {
            key,
            geometry: Arc::new(M2Geometry {
                positions: Vec::new(),
                uvs: Vec::new(),
                raw_fdids: Vec::new(),
                raw_triangles: 0,
                raw_extent: 0.0,
                alpha: HashSet::new(),
            }),
            path: String::new(),
            resolved: None,
        }
    }
}

/// Map of the placements of one kind, in first-seen order, deduplicated by `unique_id`.
pub(crate) struct Ordered<T> {
    /// The `unique_id` values, in first-seen order.
    order: Vec<u32>,
    /// The first placement seen for each `unique_id`.
    by_uid: HashMap<u32, T>,
}

impl<T> Ordered<T> {
    /// An empty map.
    ///
    /// # Returns
    ///
    /// The empty map.
    fn new() -> Self {
        Self {
            order: Vec::new(),
            by_uid: HashMap::new(),
        }
    }

    /// Stores a placement unless its `unique_id` is already known.
    ///
    /// # Arguments
    ///
    /// * `uid` - The `unique_id` of the placement.
    /// * `value` - The placement.
    fn insert_first(&mut self, uid: u32, value: T) {
        if !self.by_uid.contains_key(&uid) {
            self.order.push(uid);
            self.by_uid.insert(uid, value);
        }
    }

    /// Number of distinct placements.
    ///
    /// # Returns
    ///
    /// The count.
    fn len(&self) -> usize {
        self.order.len()
    }

    /// The placements in first-seen order.
    ///
    /// # Returns
    ///
    /// The values, in order.
    fn values(&self) -> Vec<&T> {
        self.order
            .iter()
            .filter_map(|uid| self.by_uid.get(uid))
            .collect()
    }

    /// Gives the placements back in first-seen order, owned.
    ///
    /// # Returns
    ///
    /// The values, in order.
    pub(crate) fn into_values(self) -> Vec<T>
    where
        T: Clone,
    {
        self.order
            .into_iter()
            .filter_map(|uid| self.by_uid.get(&uid).cloned())
            .collect()
    }
}

/// Runs the `buildings` stage for one map.
///
/// # Arguments
///
/// * `settings` - Environment settings: install root, product, tile volume, cache folder and database URL.
/// * `map_id` - Client map id, a map of [`LAYOUT`].
/// * `write_db` - When true, `maps.imported_at` is refreshed after the tiles are written.
///
/// # Returns
///
/// The counts of the run.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for an unknown map id, [`CliError::Import`] when `write_db` is set without a database URL,
/// [`CliError::Read`] for a WDT or listfile that cannot be read, [`CliError::Encode`] for a layout error,
/// [`CliError::Io`] for a failed write, and [`CliError::Import`] when the existing index is malformed.
pub fn run_buildings(
    settings: &Settings,
    map_id: u32,
    write_db: bool,
) -> Result<BuildingsStats, CliError> {
    let placement = placement_for(map_id)?;
    validate_layout(LAYOUT)?;
    if write_db && settings.database_url.is_none() {
        return Err(CliError::Import("DATABASE_URL is not set".to_owned()));
    }
    let name = placement.internal_name;

    let (mut storage, build) = step("casc.open", || {
        open_install(&settings.wow_root, &settings.wow_product)
    })?;
    let listfile = load_listfile(settings, name)?;
    tracing::info!(
        event = "casc.ready",
        build = build.as_str(),
        product = settings.wow_product.as_str()
    );

    let mut stats = BuildingsStats::default();
    let (wmo, m2) = scan_map_objects(
        &mut storage,
        &listfile,
        map_id,
        name,
        &placement,
        &mut stats,
    )?;

    let tex_dir = settings.tiles_dir.join("3d").join("tex");
    let frame = Frame {
        world_x_off: f64::from(placement.world_x),
        world_y_off: f64::from(placement.world_y),
        world_extent: f64::from(bakers::world::WORLD_SIZE_ADT),
        z_offset: placement.min_terrain_z.unwrap_or(0.0),
    };
    let (buckets, baked) = step("buildings.bake", || {
        let mut stage = Stage::new(&mut storage, &listfile, tex_dir, stats);
        let mut buckets = Buckets::new();
        let wmo_entries = wmo.values();
        stage.bake_wmo(&wmo_entries, &frame, &mut buckets)?;

        let m2_entries = m2.values();
        let needed: HashSet<u32> = m2_entries
            .iter()
            .filter_map(|entry| entry.file_data_id)
            .filter(|fdid| *fdid > 0)
            .collect();
        let m2_paths = if needed.is_empty() {
            HashMap::new()
        } else {
            listfile.paths_of(&needed)
        };
        stage.bake_m2(&m2_entries, &m2_paths, &frame, &mut buckets)?;
        Ok((buckets, stage.into_stats()))
    })?;
    stats = baked;

    write_tiles(settings, &buckets, &placement, &mut stats)?;

    let mut db_touched = false;
    if write_db {
        let url = settings
            .database_url
            .as_deref()
            .ok_or_else(|| CliError::Import("DATABASE_URL is not set".to_owned()))?;
        db_touched = maps_step("db.touch_imported_at", map_id as i32, || {
            crate::db::maps::touch_map_imported_at(url, map_id as i32)
                .map_err(|error| CliError::Import(error.to_string()))
        })?;
    }

    tracing::info!(
        event = "buildings.summary",
        map_id,
        adt_entries = stats.adt_entries,
        excluded = stats.excluded,
        without_obj0 = stats.without_obj0,
        obj0_read = stats.obj0_read,
        modf_entries = stats.modf_entries,
        unique_wmos = stats.unique_wmos,
        mddf_entries = stats.mddf_entries,
        unique_m2s = stats.unique_m2s,
        m2_skipped_small = stats.m2_skipped_small,
        wmo_groups = stats.wmo_groups,
        triangles_in = stats.triangles_in,
        triangles_out = stats.triangles_out,
        wmb_tiles_written = stats.wmb_tiles_written,
        total_bytes = stats.total_bytes,
        textures_written = stats.textures_written,
        skipped = stats.skipped,
        wmo_errors = stats.wmo_errors,
        m2_errors = stats.m2_errors,
        texture_errors = stats.texture_errors,
        db_written = write_db,
        db_row_updated = db_touched,
    );
    Ok(stats)
}

/// Rejects the map ids that the layout does not know, before anything is read or written.
///
/// # Arguments
///
/// * `map_ids` - The map ids of the command.
///
/// # Returns
///
/// `Ok(())` when every id is a map of the layout.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for the first unknown id.
pub fn validate_map_ids(map_ids: &[u32]) -> Result<(), CliError> {
    for map_id in map_ids {
        placement_for(*map_id)?;
    }
    Ok(())
}

/// Looks up the placement of a map of the layout.
///
/// # Arguments
///
/// * `map_id` - The client map id.
///
/// # Returns
///
/// The placement.
///
/// # Errors
///
/// Returns [`CliError::Usage`] when the layout has no entry for the id.
pub(crate) fn placement_for(map_id: u32) -> Result<Placement, CliError> {
    LAYOUT
        .iter()
        .find(|placement| placement.map_id == map_id)
        .copied()
        .ok_or_else(|| CliError::Usage(format!("map id {map_id} is not known")))
}

/// Makes sure the listfile is cached and loads the entries that the buildings stage uses.
///
/// Keeps the map's own paths, and every `.wmo`, `.m2`, `.skin` and `.blp` path.
///
/// # Arguments
///
/// * `settings` - Environment settings; `cache_dir` holds the listfile.
/// * `name` - Internal map name, for example `azeroth`.
///
/// # Returns
///
/// The filtered listfile.
///
/// # Errors
///
/// Returns [`CliError::Http`] when the download fails and [`CliError::Io`] when the cache cannot be read or written.
pub(crate) fn load_listfile(settings: &Settings, name: &str) -> Result<Listfile, CliError> {
    let cache_file = settings.cache_dir.join("listfile").join(LISTFILE_NAME);
    let was_cached = fs::metadata(&cache_file).is_ok_and(|meta| meta.is_file() && meta.len() > 0);
    let path = step("listfile.ensure", || {
        let path = ensure_listfile(&cache_file, &outgoing_headers())?;
        tracing::info!(event = "listfile.ready", from_cache = was_cached);
        Ok(path)
    })?;
    let prefix = format!("world/maps/{name}/");
    step("listfile.load", || {
        let bytes = fs::read(&path).map_err(|source| io_error(&path, source))?;
        let listfile = Listfile::parse(&bytes, |lowered| {
            lowered.starts_with(&prefix)
                || lowered.ends_with(".wmo")
                || lowered.ends_with(".m2")
                || lowered.ends_with(".skin")
                || lowered.ends_with(".blp")
        });
        tracing::info!(event = "listfile.loaded", entries = listfile.len() as u64);
        Ok(listfile)
    })
}

/// Wraps an I/O error with the path it concerns.
///
/// # Arguments
///
/// * `path` - The path of the operation.
/// * `source` - The underlying error.
///
/// # Returns
///
/// The [`CliError::Io`] value.
fn io_error(path: &Path, source: io::Error) -> CliError {
    CliError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// Maps a reader error that the Python importer skips to the exception class name it logs.
///
/// # Arguments
///
/// * `error` - The reader error.
///
/// # Returns
///
/// The Python class name for the four skippable errors, or `None` for an I/O error that must stop the run.
pub(crate) fn skip_reason(error: &WowReadError) -> Option<&'static str> {
    match error {
        WowReadError::EncryptedBlock { .. } => Some("EncryptedBlockError"),
        WowReadError::Format(_) => Some("FormatError"),
        WowReadError::MissingFile(_) => Some("MissingFileError"),
        WowReadError::UnsupportedBlock { .. } => Some("UnsupportedBlockError"),
        WowReadError::LimitExceeded { .. } => Some("LimitExceeded"),
        WowReadError::Table(_) => Some("Table"),
        WowReadError::Source(_) => None,
    }
}

/// Splits a stage error into a skippable reader error and its class name, or returns the error when it must stop the run.
///
/// # Arguments
///
/// * `error` - The error of a read or parse step.
///
/// # Returns
///
/// The reader error with its class name, or the error unchanged.
///
/// # Errors
///
/// Returns the error unchanged when it is not a skippable reader error.
fn split_skippable(error: CliError) -> Result<(WowReadError, &'static str), CliError> {
    match error {
        CliError::Read(read) => match skip_reason(&read) {
            Some(reason) => Ok((read, reason)),
            None => Err(CliError::Read(read)),
        },
        other => Err(other),
    }
}

/// Resolves the WDT FileDataID of a map: from the listfile, or from the known table.
///
/// # Arguments
///
/// * `map_id` - Client map id.
/// * `name` - Internal map name.
/// * `listfile` - The filtered listfile.
///
/// # Returns
///
/// The FileDataID.
///
/// # Errors
///
/// Returns [`CliError::Read`] with a missing-file error when the WDT is in neither the listfile nor the known table.
fn resolve_wdt_fdid(map_id: u32, name: &str, listfile: &Listfile) -> Result<u32, CliError> {
    let wdt_path = format!("world/maps/{name}/{name}.wdt");
    listfile
        .fdid_of(&wdt_path)
        .or_else(|| {
            KNOWN_WDT_FDIDS
                .iter()
                .find(|(known, _)| *known == map_id)
                .map(|(_, fdid)| *fdid)
        })
        .ok_or_else(|| {
            CliError::Read(WowReadError::MissingFile(format!(
                "{wdt_path} is not in the community listfile"
            )))
        })
}

/// Returns the ADT `(x, y)` of a `MAID` slot: from the root file's listfile name when it matches, else from the slot.
///
/// # Arguments
///
/// * `index` - Slot index `y * 64 + x` in the `MAID` list.
/// * `root_fdid` - FileDataID of the root ADT (may be 0).
/// * `root_names` - Listfile paths of the root files, keyed by FileDataID.
/// * `name` - Internal map name.
///
/// # Returns
///
/// The ADT `(x, y)` in the map's own numbering.
///
/// # Errors
///
/// Returns [`CliError::Read`] when the name gives a column or row outside the 64 x 64 grid.
fn resolve_adt_coords(
    index: usize,
    root_fdid: u32,
    root_names: &HashMap<u32, String>,
    name: &str,
) -> Result<(i32, i32), CliError> {
    let parsed = if root_fdid != 0 {
        root_names
            .get(&root_fdid)
            .and_then(|path| parse_adt_name(path, name))
    } else {
        None
    };
    match parsed {
        Some((x, y)) => {
            let slot = maid_index(x, y)?;
            if slot != index {
                tracing::warn!(
                    event = "adt.maid_order_mismatch",
                    maid_index = index as u64,
                    x = x as u64,
                    y = y as u64
                );
            }
            Ok((x as i32, y as i32))
        }
        None => Ok(((index % GRID_SIZE) as i32, (index / GRID_SIZE) as i32)),
    }
}

/// Parses `world/maps/<name>/<name>_<x>_<y>.adt` into its two numbers.
///
/// # Arguments
///
/// * `path` - The lowercase listfile path.
/// * `name` - Internal map name.
///
/// # Returns
///
/// `(x, y)`, or `None` when the path does not have that shape.
fn parse_adt_name(path: &str, name: &str) -> Option<(usize, usize)> {
    let stem = path
        .strip_prefix(&format!("world/maps/{name}/{name}_"))?
        .strip_suffix(".adt")?;
    let (x, y) = stem.split_once('_')?;
    if x.is_empty()
        || y.is_empty()
        || !x.bytes().all(|byte| byte.is_ascii_digit())
        || !y.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some((x.parse().ok()?, y.parse().ok()?))
}

/// Removes a case-insensitive suffix from a path, when present.
///
/// # Arguments
///
/// * `path` - The path.
/// * `suffix` - The suffix to remove, lowercase, for example `.wmo`.
///
/// # Returns
///
/// The path without the suffix, or the path unchanged.
fn strip_suffix_ci<'a>(path: &'a str, suffix: &str) -> &'a str {
    if path.to_lowercase().ends_with(suffix) {
        path.get(..path.len() - suffix.len()).unwrap_or(path)
    } else {
        path
    }
}

/// Reads the WDT, the ADT records and the `_obj0.adt` placements of a map.
///
/// The `_obj0.adt` files are read on this thread, `OBJ0_BATCH` at a time, and parsed in parallel. The first placement of
/// each `unique_id` wins, in file order.
///
/// # Arguments
///
/// * `storage` - Open CASC storage of the install.
/// * `listfile` - The filtered listfile.
/// * `map_id` - Client map id.
/// * `name` - Internal map name.
/// * `placement` - Placement of the map.
/// * `stats` - Counters of the run; updated in place.
///
/// # Returns
///
/// The WMO placements and the M2 placements, each deduplicated by `unique_id`.
///
/// # Errors
///
/// Returns [`CliError::Read`] for a WDT that is missing or unreadable, [`CliError::Encode`] for an ADT outside its
/// footprint, and [`CliError::Read`] for an I/O failure of the storage.
pub(crate) fn scan_map_objects(
    storage: &mut InstallStorage,
    listfile: &Listfile,
    map_id: u32,
    name: &str,
    placement: &Placement,
    stats: &mut BuildingsStats,
) -> Result<(Ordered<ModfEntry>, Ordered<MddfEntry>), CliError> {
    let wdt_fdid = resolve_wdt_fdid(map_id, name, listfile)?;
    let records = step("wdt.read", || {
        let bytes = storage.read_fdid(wdt_fdid)?;
        Ok(parse_maid(&bytes)?)
    })?;

    let root_ids: HashSet<u32> = records
        .iter()
        .flatten()
        .map(|record| record.root_adt)
        .filter(|id| *id != 0)
        .collect();
    let root_names = listfile.paths_of(&root_ids);

    let mut obj0_adts: Vec<(i32, i32, u32)> = Vec::new();
    for (index, record) in records.iter().enumerate() {
        let Some(record) = record else {
            continue;
        };
        stats.adt_entries += 1;
        let (x, y) = resolve_adt_coords(index, record.root_adt, &root_names, name)?;
        if placement.exclusion.excludes(x, y) {
            stats.excluded += 1;
            continue;
        }
        if record.obj0_adt == 0 {
            stats.without_obj0 += 1;
            continue;
        }
        world_cell(placement, x, y)?;
        obj0_adts.push((x, y, record.obj0_adt));
    }
    if stats.excluded > 0 {
        tracing::info!(event = "adt.excluded", map_id, count = stats.excluded);
    }

    let mut wmo = Ordered::new();
    let mut m2 = Ordered::new();
    step("buildings.scan_objects", || {
        for batch in obj0_adts.chunks(OBJ0_BATCH) {
            let reads: Vec<(i32, i32, u32, Result<Vec<u8>, WowReadError>)> = batch
                .iter()
                .map(|(x, y, fdid)| (*x, *y, *fdid, storage.read_fdid(*fdid)))
                .collect();
            let parsed: Vec<(
                i32,
                i32,
                u32,
                Result<(Vec<ModfEntry>, Vec<MddfEntry>), WowReadError>,
            )> = reads
                .into_par_iter()
                .map(|(x, y, fdid, read)| {
                    let outcome = read
                        .and_then(|bytes| Ok((parse_obj0_modf(&bytes)?, parse_obj0_mddf(&bytes)?)));
                    (x, y, fdid, outcome)
                })
                .collect();
            for (x, y, fdid, outcome) in parsed {
                match outcome {
                    Ok((modf_entries, mddf_entries)) => {
                        stats.obj0_read += 1;
                        stats.modf_entries += modf_entries.len() as u64;
                        for entry in modf_entries {
                            wmo.insert_first(entry.unique_id, entry);
                        }
                        stats.mddf_entries += mddf_entries.len() as u64;
                        for entry in mddf_entries {
                            m2.insert_first(entry.unique_id, entry);
                        }
                    }
                    Err(error) => {
                        let Some(reason) = skip_reason(&error) else {
                            return Err(CliError::Read(error));
                        };
                        stats.skipped += 1;
                        tracing::warn!(
                            event = "buildings.obj0_unreadable",
                            x,
                            y,
                            file_data_id = fdid,
                            reason,
                            message = %error,
                        );
                    }
                }
            }
        }
        stats.unique_wmos = wmo.len() as u64;
        stats.unique_m2s = m2.len() as u64;
        Ok(())
    })?;

    Ok((wmo, m2))
}

/// Reads the `(rgb, effective fdid)` palette of a WMO root, and resolves the textures it names.
///
/// Each material names its texture by the `MOTX` path (through the listfile) or by its direct FileDataID.
///
/// # Arguments
///
/// * `root` - The parsed WMO root.
/// * `listfile` - The filtered listfile.
///
/// # Returns
///
/// One `(rgb, effective_fdid)` per material; the fallback when the texture is unknown.
fn material_fdids(root: &WmoRoot, listfile: &Listfile) -> Vec<Option<u32>> {
    root.materials
        .iter()
        .map(|material| match &material.texture_1_name {
            Some(name) => listfile.fdid_of(name),
            None if material.texture_1 != 0 => Some(material.texture_1),
            None => None,
        })
        .collect()
}

/// Selects the FileDataID of a WMO group: the first non-zero LOD1 or LOD2 entry, else LOD0.
///
/// Without `GFID`, the group is named from the WMO path (`<stem>_<NNN>.wmo`).
///
/// # Arguments
///
/// * `root` - The parsed WMO root.
/// * `group_index` - Zero-based group index.
/// * `name_path` - Client path of the WMO, when the placement names it.
/// * `listfile` - The filtered listfile.
///
/// # Returns
///
/// The FileDataID (`None` when none is known) and whether it is the full-detail LOD0.
///
/// # Errors
///
/// Returns [`CliError::Read`] when a `GFID` index is outside the table or `group_index` is outside the root.
fn select_group_fdid(
    root: &WmoRoot,
    group_index: usize,
    name_path: Option<&str>,
    listfile: &Listfile,
) -> Result<(Option<u32>, bool), CliError> {
    let num_groups = root.num_groups as usize;
    if num_groups > 0 && !root.group_fdids.is_empty() {
        let lod_count = root.group_fdids.len() / num_groups;
        for lod in 1..=2 {
            if lod < lod_count {
                let slot = lod * num_groups + group_index;
                let candidate = root.group_fdids.get(slot).copied().ok_or_else(|| {
                    CliError::Read(WowReadError::Format(format!(
                        "group FileDataID index {slot} out of range ({})",
                        root.group_fdids.len()
                    )))
                })?;
                if candidate != 0 {
                    return Ok((Some(candidate), false));
                }
            }
        }
        return Ok((root.group_fdid(group_index, 0)?, true));
    }
    if let Some(path) = name_path {
        let stem = strip_suffix_ci(path, ".wmo");
        return Ok((
            listfile.fdid_of(&format!("{stem}_{group_index:03}.wmo")),
            true,
        ));
    }
    Ok((None, true))
}

/// Parses and simplifies one WMO group file, and resolves its triangles.
///
/// # Arguments
///
/// * `bytes` - The group file, or the read error.
/// * `is_lod0` - True when the group is the full-detail LOD0.
///
/// # Returns
///
/// The parsed group and its triangles to bake.
///
/// # Errors
///
/// Returns [`CliError::Read`] for a read or parse error and [`CliError::Encode`] for an invalid index.
fn prepare_group(
    bytes: Result<Vec<u8>, WowReadError>,
    is_lod0: bool,
) -> Result<(WmoGroupMesh, bakers::buildings::mesh::GroupTriangles), CliError> {
    let bytes = bytes?;
    let mesh = parse_wmo_group(&bytes)?;
    let geometry = group_triangles(
        &mesh.vertices,
        &mesh.uvs,
        &mesh.triangles,
        &mesh.material_ids,
        is_lod0,
    )?;
    Ok((mesh, geometry))
}

/// Writes a finished WMO asset or M2 entry into the state of the run and the bucket map.
///
/// # Arguments
///
/// * `buckets` - The buckets; the chunks are appended.
/// * `stats` - Counters of the run; `triangles_out` is updated.
/// * `anchor` - The placement record.
/// * `local` - The triangles in local space.
/// * `frame` - Map offsets and the terrain offset.
/// * `is_mega` - True for a mega-city WMO.
///
/// # Errors
///
/// Returns [`CliError::Encode`] when the triangle arrays are inconsistent.
fn place_into(
    buckets: &mut Buckets,
    stats: &mut BuildingsStats,
    anchor: Anchor<'_>,
    local: &LocalTriangles<'_>,
    frame: &Frame,
    is_mega: bool,
) -> Result<(), CliError> {
    for chunk in place_triangles(anchor, local, frame, is_mega)? {
        stats.triangles_out += chunk.triangle_count() as u64;
        buckets.entry((chunk.wx, chunk.wy)).or_default().push(chunk);
    }
    Ok(())
}

/// The state of the bake: the install reader, the caches, the texture bookkeeping and the counters.
struct Stage<'a> {
    /// Open CASC storage. Reads stay on this thread.
    storage: &'a mut InstallStorage,
    /// Filtered listfile of the map.
    listfile: &'a Listfile,
    /// `3d/tex` folder of the tile volume.
    tex_dir: PathBuf,
    /// Counters of the run.
    stats: BuildingsStats,
    /// Parsed WMO roots by FileDataID. `None` marks a root that could not be read.
    wmo_cache: ByteCache<u32, Option<Arc<WmoAsset>>>,
    /// Parsed M2 models by FileDataID. `None` marks a model that could not be read.
    m2_cache: ByteCache<u32, Option<M2Entry>>,
    /// Colour and effective FileDataID of each texture, by FileDataID.
    material_cache: HashMap<u32, ([u8; 3], u32)>,
    /// Textures exported (or already on disk) in this run.
    exported_textures: HashSet<u32>,
    /// Textures exported as RGBA in this run.
    exported_alpha: HashSet<u32>,
}

impl<'a> Stage<'a> {
    /// Creates the state of the bake.
    ///
    /// # Arguments
    ///
    /// * `storage` - Open CASC storage.
    /// * `listfile` - Filtered listfile.
    /// * `tex_dir` - The `3d/tex` folder.
    /// * `stats` - Counters so far.
    ///
    /// # Returns
    ///
    /// The state, with empty caches.
    fn new(
        storage: &'a mut InstallStorage,
        listfile: &'a Listfile,
        tex_dir: PathBuf,
        stats: BuildingsStats,
    ) -> Self {
        Self {
            storage,
            listfile,
            tex_dir,
            stats,
            wmo_cache: ByteCache::new(ASSET_CACHE_MAX_BYTES),
            m2_cache: ByteCache::new(ASSET_CACHE_MAX_BYTES),
            material_cache: HashMap::new(),
            exported_textures: HashSet::new(),
            exported_alpha: HashSet::new(),
        }
    }

    /// Gives back the counters of the run.
    ///
    /// # Returns
    ///
    /// The counters.
    fn into_stats(self) -> BuildingsStats {
        self.stats
    }

    /// Ensures the colour and texture of each FileDataID is known, and exports its WebP when needed.
    ///
    /// A FileDataID is resolved when it is not cached yet, or when it is an alpha texture not exported as RGBA yet. The
    /// fallback is cached for a texture that is missing or unreadable.
    ///
    /// # Arguments
    ///
    /// * `fdids` - Texture FileDataIDs, in the order they are needed.
    /// * `alpha` - FileDataIDs whose material is alpha-blended (exported as RGBA).
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Read`] for an I/O failure of the storage and [`CliError::Io`] or [`CliError::Encode`] for a failed
    /// export.
    fn resolve_texture_fdids(
        &mut self,
        fdids: &[u32],
        alpha: &HashSet<u32>,
    ) -> Result<(), CliError> {
        let mut seen: HashSet<u32> = HashSet::new();
        let mut missing: Vec<u32> = Vec::new();
        for &fdid in fdids {
            if fdid == 0 || !seen.insert(fdid) {
                continue;
            }
            let needs_alpha_export = alpha.contains(&fdid) && !self.exported_alpha.contains(&fdid);
            if !self.material_cache.contains_key(&fdid) || needs_alpha_export {
                missing.push(fdid);
            }
        }
        if missing.is_empty() {
            return Ok(());
        }

        let wanted: HashSet<u32> = missing.iter().copied().collect();
        let local = self.storage.locate_local_fdids(&wanted)?;
        for fdid in missing {
            let Some(ekey) = local.get(&fdid).copied() else {
                if !self.material_cache.contains_key(&fdid) {
                    self.stats.texture_errors += 1;
                    self.material_cache.insert(fdid, (FALLBACK_MATERIAL_RGB, 0));
                    tracing::warn!(event = "buildings.texture_missing", file_data_id = fdid);
                }
                continue;
            };
            let decoded: Result<RgbaBuffer, WowReadError> = read_texture(self.storage, &ekey);
            match decoded {
                Ok(image) => {
                    if !self.material_cache.contains_key(&fdid) {
                        self.material_cache
                            .insert(fdid, (average_rgb(&image.pixels), fdid));
                    }
                    let preserve_alpha = alpha.contains(&fdid);
                    if preserve_alpha {
                        self.exported_textures.remove(&fdid);
                    }
                    if self.export_building_texture(fdid, &image, preserve_alpha)? {
                        self.stats.textures_written += 1;
                    }
                    if preserve_alpha {
                        self.exported_alpha.insert(fdid);
                    }
                }
                Err(error) => {
                    let (error, reason) = match skip_reason(&error) {
                        Some(reason) => (error, reason),
                        None => return Err(CliError::Read(error)),
                    };
                    if !self.material_cache.contains_key(&fdid) {
                        self.stats.texture_errors += 1;
                        self.material_cache.insert(fdid, (FALLBACK_MATERIAL_RGB, 0));
                    }
                    tracing::warn!(
                        event = "buildings.texture_unreadable",
                        file_data_id = fdid,
                        reason,
                        message = %error,
                    );
                }
            }
        }
        Ok(())
    }

    /// Writes the WebP and KTX2 exports of a texture unless up-to-date ones are already on disk.
    ///
    /// The exports are `3d/tex/{fdid}.webp` and `3d/tex/{fdid}.ktx2`. Each is skipped when the file
    /// has the wanted mode and reaches the target size.
    ///
    /// # Arguments
    ///
    /// * `fdid` - The texture FileDataID.
    /// * `image` - The decoded texture.
    /// * `preserve_alpha` - True for an RGBA export, false for RGB.
    ///
    /// # Returns
    ///
    /// True when a file was written.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Io`] when the file cannot be written and [`CliError::Encode`] when it cannot be encoded.
    fn export_building_texture(
        &mut self,
        fdid: u32,
        image: &RgbaBuffer,
        preserve_alpha: bool,
    ) -> Result<bool, CliError> {
        if self.exported_textures.contains(&fdid) {
            return Ok(false);
        }
        let dest_webp = self.tex_dir.join(format!("{fdid}.webp"));
        let dest_ktx2 = self.tex_dir.join(format!("{fdid}.ktx2"));
        let target_max = export_target_max(image.width, image.height);
        let desired = if preserve_alpha {
            TextureMode::Rgba
        } else {
            TextureMode::Rgb
        };
        let webp_current = if dest_webp.is_file() {
            let probe = fs::read(&dest_webp)
                .map_err(|error| ("OSError", error.to_string()))
                .and_then(|bytes| {
                    probe_webp(&bytes)
                        .map_err(|reason| ("UnidentifiedImageError", reason.to_owned()))
                });
            let existing = match probe {
                Ok(found) => Some(found),
                Err((reason, message)) => {
                    tracing::warn!(
                        event = "buildings.texture_existing_unreadable",
                        file_data_id = fdid,
                        path = %dest_webp.display(),
                        reason,
                        message,
                    );
                    None
                }
            };
            is_up_to_date(existing, desired, target_max)
        } else {
            false
        };
        let ktx2_current = if (!preserve_alpha || webp_current) && dest_ktx2.is_file() {
            fs::read(&dest_ktx2)
                .ok()
                .and_then(|bytes| probe_ktx2(&bytes).ok())
                .is_some_and(|found| found.max_side >= target_max)
        } else {
            false
        };
        if webp_current && ktx2_current {
            self.exported_textures.insert(fdid);
            return Ok(false);
        }

        if !webp_current {
            let encoded = encode_export(&image.pixels, image.width, image.height, desired)?;
            write_atomic(&dest_webp, &encoded)?;
        }
        if !ktx2_current {
            let encoded_ktx2 =
                encode_ktx2_export(&image.pixels, image.width, image.height, desired)?;
            write_atomic(&dest_ktx2, &encoded_ktx2)?;
        }
        self.exported_textures.insert(fdid);
        Ok(true)
    }

    /// Resolves the palette of a WMO root: one `(rgb, effective fdid)` per material.
    ///
    /// # Arguments
    ///
    /// * `root` - The parsed WMO root.
    ///
    /// # Returns
    ///
    /// The palette, in material order.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Stage::resolve_texture_fdids`].
    fn resolve_materials(&mut self, root: &WmoRoot) -> Result<Vec<([u8; 3], u32)>, CliError> {
        let resolved = material_fdids(root, self.listfile);
        let wanted: Vec<u32> = resolved
            .iter()
            .flatten()
            .copied()
            .filter(|fdid| *fdid > 0)
            .collect();
        self.resolve_texture_fdids(&wanted, &HashSet::new())?;
        Ok(resolved
            .iter()
            .map(|fdid| match fdid {
                Some(fdid) if *fdid > 0 => self
                    .material_cache
                    .get(fdid)
                    .copied()
                    .unwrap_or((FALLBACK_MATERIAL_RGB, 0)),
                _ => (FALLBACK_MATERIAL_RGB, 0),
            })
            .collect())
    }

    /// Resolves the colour and effective texture of each triangle of an M2 model.
    ///
    /// # Arguments
    ///
    /// * `raw` - Raw diffuse FileDataID of each triangle.
    /// * `alpha` - Alpha-blended diffuse FileDataIDs of the model.
    ///
    /// # Returns
    ///
    /// `(colours, effective_fdids)`, one entry per triangle.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Stage::resolve_texture_fdids`].
    fn resolve_m2_textures(
        &mut self,
        raw: &[u32],
        alpha: &HashSet<u32>,
    ) -> Result<(Vec<[u8; 3]>, Vec<u32>), CliError> {
        let mut nonzero: Vec<u32> = raw.iter().copied().filter(|fdid| *fdid > 0).collect();
        nonzero.sort_unstable();
        nonzero.dedup();
        self.resolve_texture_fdids(&nonzero, alpha)?;

        let mut lookup: HashMap<u32, ([u8; 3], u32)> = HashMap::new();
        for fdid in &nonzero {
            lookup.insert(
                *fdid,
                self.material_cache
                    .get(fdid)
                    .copied()
                    .unwrap_or((FALLBACK_MATERIAL_RGB, 0)),
            );
        }
        let mut colors = Vec::with_capacity(raw.len());
        let mut fdids = Vec::with_capacity(raw.len());
        for fdid in raw {
            match lookup.get(fdid) {
                Some((rgb, effective)) if *fdid > 0 => {
                    colors.push(*rgb);
                    fdids.push(*effective);
                }
                _ => {
                    colors.push(FALLBACK_MATERIAL_RGB);
                    fdids.push(0);
                }
            }
        }
        Ok((colors, fdids))
    }

    /// Loads, parses and simplifies a WMO root and its groups, and caches the result.
    ///
    /// The groups of each batch are read in order and parsed in parallel. A group whose LOD0 mesh supplies its liquid is
    /// completed from that LOD0 file.
    ///
    /// # Arguments
    ///
    /// * `entry` - The `MODF` placement.
    ///
    /// # Returns
    ///
    /// The asset, or `None` when the root is unresolved or unreadable.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Read`] for a storage failure other than a skippable reader error, and [`CliError::Encode`] or
    /// [`CliError::Io`] from the texture export.
    fn load_wmo_asset(&mut self, entry: &ModfEntry) -> Result<Option<Arc<WmoAsset>>, CliError> {
        let mut root_fdid = entry.file_data_id;
        if root_fdid.is_none() {
            if let Some(path) = &entry.name_path {
                root_fdid = self.listfile.fdid_of(path);
            }
        }
        let root_fdid = match root_fdid {
            Some(fdid) if fdid != 0 => fdid,
            _ => {
                self.stats.skipped += 1;
                tracing::warn!(
                    event = "buildings.wmo_unresolved",
                    unique_id = entry.unique_id,
                    name_path = entry.name_path.as_deref()
                );
                return Ok(None);
            }
        };
        if let Some(cached) = self.wmo_cache.get_mut(&root_fdid) {
            return Ok(cached.clone());
        }

        let root = match self
            .storage
            .read_fdid(root_fdid)
            .and_then(|bytes| parse_wmo_root(&bytes))
        {
            Ok(root) => root,
            Err(error) => {
                let Some(reason) = skip_reason(&error) else {
                    return Err(CliError::Read(error));
                };
                self.stats.wmo_errors += 1;
                tracing::warn!(event = "buildings.wmo_root_unreadable", file_data_id = root_fdid, reason, message = %error);
                self.wmo_cache.insert(root_fdid, None, 0);
                return Ok(None);
            }
        };

        let palette = self.resolve_materials(&root)?;
        let group_indices: Vec<usize> = if root.groups.is_empty() {
            (0..root.num_groups as usize).collect()
        } else {
            (0..root.groups.len()).collect()
        };

        let mut groups: Vec<CachedGroup> = Vec::new();
        for batch in group_indices.chunks(GROUP_BATCH) {
            let mut jobs: Vec<(usize, u32, bool, Result<Vec<u8>, WowReadError>)> = Vec::new();
            for &group_index in batch {
                let (group_fdid, is_lod0) = select_group_fdid(
                    &root,
                    group_index,
                    entry.name_path.as_deref(),
                    self.listfile,
                )?;
                let Some(group_fdid) = group_fdid.filter(|fdid| *fdid != 0) else {
                    continue;
                };
                let bytes = self.storage.read_fdid(group_fdid);
                jobs.push((group_index, group_fdid, is_lod0, bytes));
            }

            let prepared: Vec<(
                usize,
                u32,
                bool,
                Result<(WmoGroupMesh, bakers::buildings::mesh::GroupTriangles), CliError>,
            )> = jobs
                .into_par_iter()
                .map(|(group_index, group_fdid, is_lod0, bytes)| {
                    (
                        group_index,
                        group_fdid,
                        is_lod0,
                        prepare_group(bytes, is_lod0),
                    )
                })
                .collect();

            for (group_index, group_fdid, is_lod0, outcome) in prepared {
                let (mesh, geometry) = match outcome {
                    Ok(pair) => pair,
                    Err(error) => {
                        let (error, reason) = split_skippable(error)?;
                        self.stats.wmo_errors += 1;
                        tracing::warn!(
                            event = "buildings.wmo_group_unreadable",
                            root_fdid,
                            group_index,
                            group_fdid,
                            reason,
                            message = %error,
                        );
                        continue;
                    }
                };
                let raw_tris = mesh.triangles.len() as u64;
                let mut liquid = mesh.liquid;
                if !is_lod0 && liquid.is_none() {
                    let lod0_fdid = root.group_fdid(group_index, 0)?;
                    if let Some(lod0) = lod0_fdid.filter(|fdid| *fdid != 0 && *fdid != group_fdid) {
                        match self
                            .storage
                            .read_fdid(lod0)
                            .and_then(|bytes| parse_wmo_group(&bytes))
                        {
                            Ok(lod_mesh) => liquid = lod_mesh.liquid,
                            Err(error) => {
                                let Some(reason) = skip_reason(&error) else {
                                    return Err(CliError::Read(error));
                                };
                                self.stats.wmo_errors += 1;
                                tracing::warn!(
                                    event = "buildings.wmo_group_liquid_unreadable",
                                    root_fdid,
                                    group_index,
                                    group_fdid = lod0,
                                    reason,
                                    message = %error,
                                );
                            }
                        }
                    }
                }

                let liquid_part: Option<(Vec<[[f32; 3]; 3]>, [u8; 3])> = match &liquid {
                    Some(mesh) if !mesh.triangles.is_empty() && !mesh.vertices.is_empty() => {
                        Some((
                            gather_corners(&mesh.vertices, &mesh.triangles)?,
                            wmo_liquid_rgb(mesh.liquid_type),
                        ))
                    }
                    _ => None,
                };
                let liquid_tri_count = liquid_part
                    .as_ref()
                    .map_or(0, |(positions, _)| positions.len() as u64);
                if geometry.positions.is_empty() && liquid_part.is_none() {
                    continue;
                }
                let (colors, fdids) = palette_for_materials(&geometry.materials, &palette);
                groups.push(CachedGroup {
                    positions: geometry.positions,
                    uvs: geometry.uvs,
                    colors,
                    fdids,
                    raw_triangles: raw_tris + liquid_tri_count,
                    liquid: liquid_part,
                });
            }
        }

        let asset = Arc::new(WmoAsset { groups });
        self.wmo_cache
            .insert(root_fdid, Some(Arc::clone(&asset)), asset.bytes());
        Ok(Some(asset))
    }

    /// Bakes the WMO placements into the buckets, in placement order.
    ///
    /// # Arguments
    ///
    /// * `entries` - The WMO placements, in first-seen order.
    /// * `frame` - Map offsets and the terrain offset.
    /// * `buckets` - The buckets; the chunks are appended.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Stage::load_wmo_asset`] and [`place_into`].
    fn bake_wmo(
        &mut self,
        entries: &[&ModfEntry],
        frame: &Frame,
        buckets: &mut Buckets,
    ) -> Result<(), CliError> {
        for &entry in entries {
            let Some(asset) = self.load_wmo_asset(entry)? else {
                continue;
            };
            if asset.groups.is_empty() {
                continue;
            }
            let is_mega = is_mega_wmo(entry);
            for group in &asset.groups {
                self.stats.wmo_groups += 1;
                self.stats.triangles_in += group.raw_triangles;
                let local = LocalTriangles {
                    positions: &group.positions,
                    uvs: &group.uvs,
                    colors: &group.colors,
                    fdids: &group.fdids,
                };
                place_into(
                    buckets,
                    &mut self.stats,
                    Anchor::Wmo(entry),
                    &local,
                    frame,
                    is_mega,
                )?;

                if let Some((liquid_positions, rgb)) = &group.liquid {
                    let count = liquid_positions.len();
                    let liquid_uvs = vec![[[0.0_f32; 2]; 3]; count];
                    let liquid_colors = vec![*rgb; count];
                    let liquid_fdids = vec![0_u32; count];
                    let liquid_local = LocalTriangles {
                        positions: liquid_positions,
                        uvs: &liquid_uvs,
                        colors: &liquid_colors,
                        fdids: &liquid_fdids,
                    };
                    place_into(
                        buckets,
                        &mut self.stats,
                        Anchor::Wmo(entry),
                        &liquid_local,
                        frame,
                        is_mega,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Loads, parses and simplifies an M2 model, and caches it.
    ///
    /// Prefers the lowest-detail LOD skin, then the first skin. A skin that cannot be read or is empty falls back to the next
    /// candidate.
    ///
    /// # Arguments
    ///
    /// * `entry` - The `MDDF` placement.
    ///
    /// # Returns
    ///
    /// The entry, or `None` when the model is unresolved or unreadable.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Read`] for a storage failure other than a skippable reader error, and [`CliError::Encode`] for an
    /// invalid index.
    fn load_m2_asset(&mut self, entry: &MddfEntry) -> Result<Option<M2Entry>, CliError> {
        let mut m2_fdid = entry.file_data_id;
        if m2_fdid.is_none() {
            if let Some(path) = &entry.name_path {
                m2_fdid = self.listfile.fdid_of(path);
            }
        }
        let fdid = match m2_fdid {
            Some(fdid) if fdid != 0 => fdid,
            _ => {
                self.stats.m2_errors += 1;
                tracing::warn!(
                    event = "buildings.m2_unresolved",
                    unique_id = entry.unique_id,
                    name_path = entry.name_path.as_deref()
                );
                return Ok(None);
            }
        };
        if let Some(cached) = self.m2_cache.get_mut(&fdid) {
            return Ok(cached.clone());
        }

        let m2 = match self
            .storage
            .read_fdid(fdid)
            .and_then(|bytes| parse_m2(&bytes))
        {
            Ok(m2) => m2,
            Err(error) => {
                let Some(reason) = skip_reason(&error) else {
                    return Err(CliError::Read(error));
                };
                self.stats.m2_errors += 1;
                tracing::warn!(event = "buildings.m2_unreadable", file_data_id = fdid, reason, message = %error);
                self.m2_cache.insert(fdid, None, 0);
                return Ok(None);
            }
        };
        if m2.vertices.is_empty() {
            return Ok(self.cache_empty_m2(fdid));
        }

        let mut candidates: Vec<(u32, bool)> = Vec::new();
        if m2.skin_fdids.len() > 1 {
            for index in (1..m2.skin_fdids.len()).rev() {
                if m2.skin_fdids[index] != 0 {
                    candidates.push((m2.skin_fdids[index], true));
                    break;
                }
            }
        }
        if m2.skin_fdids.first().is_some_and(|fdid| *fdid != 0) {
            candidates.push((m2.skin_fdids[0], false));
        } else if m2.skin_fdids.is_empty() {
            if let Some(path) = &entry.name_path {
                let stem = strip_suffix_ci(path, ".m2");
                if let Some(legacy) = self.listfile.fdid_of(&format!("{stem}00.skin")) {
                    if legacy != 0 {
                        candidates.push((legacy, false));
                    }
                }
            }
        }
        if candidates.is_empty() {
            return Ok(self.cache_empty_m2(fdid));
        }

        let mut selected: Option<M2SkinMesh> = None;
        let mut had_read_error = false;
        for (skin_fdid, is_lod_skin) in candidates {
            match self
                .storage
                .read_fdid(skin_fdid)
                .and_then(|bytes| parse_skin(&bytes, &m2, is_lod_skin))
            {
                Err(error) => {
                    let Some(reason) = skip_reason(&error) else {
                        return Err(CliError::Read(error));
                    };
                    had_read_error = true;
                    tracing::warn!(
                        event = "buildings.m2_skin_unreadable",
                        m2_fdid = fdid,
                        skin_fdid,
                        is_lod_skin,
                        reason,
                        message = %error,
                    );
                }
                Ok(skin) => {
                    if skin.triangles.is_empty() {
                        continue;
                    }
                    selected = Some(skin);
                    break;
                }
            }
        }

        let Some(skin) = selected else {
            if had_read_error {
                self.stats.m2_errors += 1;
                self.m2_cache.insert(fdid, None, 0);
                return Ok(None);
            }
            return Ok(self.cache_empty_m2(fdid));
        };
        if skin.triangles.len() < 4 {
            return Ok(self.cache_empty_m2(fdid));
        }

        let raw_triangles = skin.triangles.len() as u64;
        let raw_extent = referenced_extent(&m2.vertices, &skin.triangles)?;
        let (positions, uvs, raw_fdids) = m2_triangle_geometry(&m2, &skin)?;
        let geometry = M2Geometry {
            positions,
            uvs,
            raw_fdids,
            raw_triangles,
            raw_extent,
            alpha: skin.alpha_texture_fdids,
        };
        let asset = M2Entry {
            key: fdid,
            geometry: Arc::new(geometry),
            path: entry.name_path.clone().unwrap_or_default(),
            resolved: None,
        };
        self.m2_cache
            .insert(fdid, Some(asset.clone()), asset.bytes());
        Ok(Some(asset))
    }

    /// Caches and returns the empty entry of a model with no usable triangles.
    ///
    /// # Arguments
    ///
    /// * `fdid` - The model FileDataID.
    ///
    /// # Returns
    ///
    /// The empty entry.
    fn cache_empty_m2(&mut self, fdid: u32) -> Option<M2Entry> {
        let entry = M2Entry::empty(fdid);
        self.m2_cache
            .insert(fdid, Some(entry.clone()), entry.bytes());
        Some(entry)
    }

    /// Writes an M2 entry back to the cache, with its current size.
    ///
    /// # Arguments
    ///
    /// * `entry` - The entry to store under its key.
    fn store_m2(&mut self, entry: &M2Entry) {
        self.m2_cache
            .insert(entry.key, Some(entry.clone()), entry.bytes());
    }

    /// Bakes the M2 placements into the buckets, in placement order.
    ///
    /// Placements whose model has an extent under [`MIN_M2_EXTENT_YARDS`] or no triangles are counted as small. A model with
    /// alpha textures and a vegetation path is skipped.
    ///
    /// # Arguments
    ///
    /// * `entries` - The M2 placements, in first-seen order.
    /// * `m2_paths` - Listfile path of each FileDataID that a placement names directly.
    /// * `frame` - Map offsets and the terrain offset.
    /// * `buckets` - The buckets; the chunks are appended.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Stage::load_m2_asset`], [`Stage::resolve_m2_textures`] and [`place_into`].
    fn bake_m2(
        &mut self,
        entries: &[&MddfEntry],
        m2_paths: &HashMap<u32, String>,
        frame: &Frame,
        buckets: &mut Buckets,
    ) -> Result<(), CliError> {
        for &entry in entries {
            let Some(mut state) = self.load_m2_asset(entry)? else {
                continue;
            };
            if state.path.is_empty() {
                let resolved_fdid = match entry.file_data_id {
                    Some(fdid) if fdid != 0 => Some(fdid),
                    _ => entry
                        .name_path
                        .as_deref()
                        .and_then(|path| self.listfile.fdid_of(path)),
                };
                if let Some(fdid) = resolved_fdid {
                    state.path = m2_paths
                        .get(&fdid)
                        .filter(|path| !path.is_empty())
                        .cloned()
                        .unwrap_or_else(|| entry.name_path.clone().unwrap_or_default());
                    self.store_m2(&state);
                }
            }

            let geometry = Arc::clone(&state.geometry);
            if geometry.raw_extent * entry.scale < MIN_M2_EXTENT_YARDS
                || geometry.positions.is_empty()
            {
                self.stats.m2_skipped_small += 1;
                continue;
            }
            if !geometry.alpha.is_empty() && is_foliage_path(&state.path) {
                continue;
            }

            let resolved = match state.resolved.clone() {
                Some(resolved) => resolved,
                None => {
                    let (colors, fdids) =
                        self.resolve_m2_textures(&geometry.raw_fdids, &geometry.alpha)?;
                    let resolved = Arc::new((colors, fdids));
                    state.resolved = Some(Arc::clone(&resolved));
                    self.store_m2(&state);
                    resolved
                }
            };

            self.stats.triangles_in += geometry.raw_triangles;
            let local = LocalTriangles {
                positions: &geometry.positions,
                uvs: &geometry.uvs,
                colors: &resolved.0,
                fdids: &resolved.1,
            };
            place_into(
                buckets,
                &mut self.stats,
                Anchor::Doodad(entry),
                &local,
                frame,
                false,
            )?;
        }
        Ok(())
    }
}

/// Reads and decodes one BLP texture from its encoding key.
///
/// # Arguments
///
/// * `storage` - Open CASC storage.
/// * `ekey` - The encoding key of the texture.
///
/// # Returns
///
/// The decoded RGBA image.
///
/// # Errors
///
/// Returns the reader error of the read or the decode.
fn read_texture(storage: &mut InstallStorage, ekey: &Key) -> Result<RgbaBuffer, WowReadError> {
    let bytes = storage.read_ekey(ekey)?;
    decode_blp(&bytes)
}

/// Encodes every bucket into a `WMB2` tile in parallel and writes the tiles, then merges `3d/index.json`.
///
/// # Arguments
///
/// * `settings` - Environment settings; `tiles_dir` receives the tiles.
/// * `buckets` - The buckets, in ascending `(wx, wy)` order.
/// * `placement` - Placement of the map; its footprint scopes the index replacement.
/// * `stats` - Counters of the run; updated in place.
///
/// # Errors
///
/// Returns [`CliError::Io`] for a failed write, [`CliError::Encode`] for an inconsistent chunk, and [`CliError::Import`] for
/// a malformed existing index.
fn write_tiles(
    settings: &Settings,
    buckets: &Buckets,
    placement: &Placement,
    stats: &mut BuildingsStats,
) -> Result<(), CliError> {
    let out_dir = settings.tiles_dir.join("3d");
    fs::create_dir_all(&out_dir).map_err(|source| io_error(&out_dir, source))?;
    step("buildings.write", || {
        let entries: Vec<(&(i32, i32), &Vec<CellChunk>)> = buckets.iter().collect();
        let encoded: Vec<(i32, i32, u64, Vec<u8>)> = entries
            .par_iter()
            .map(
                |((wx, wy), chunks)| -> Result<(i32, i32, u64, Vec<u8>), CliError> {
                    let triangles: u64 = chunks
                        .iter()
                        .map(|chunk| chunk.triangle_count() as u64)
                        .sum();
                    let payload = encode_tile_v3(chunks, true)?;
                    Ok((*wx, *wy, triangles, payload))
                },
            )
            .collect::<Result<Vec<_>, CliError>>()?;

        let mut written: Vec<BuildingsTileEntry> = Vec::new();
        for (wx, wy, triangles, payload) in encoded {
            if triangles == 0 {
                continue;
            }
            let file = format!("{wx}_{wy}.wmb");
            write_atomic(&out_dir.join(&file), &payload)?;
            stats.wmb_tiles_written += 1;
            stats.total_bytes += payload.len() as u64;
            written.push(BuildingsTileEntry {
                wx,
                wy,
                file,
                triangles,
                bytes: payload.len() as u64,
            });
        }

        update_buildings_index(
            &out_dir.join("index.json"),
            &written,
            placement.world_rect(),
        )?;
        Ok(())
    })
}

/// Reads a JSON value as the Python `int()` would: an integer, or a float truncated toward zero.
///
/// # Arguments
///
/// * `value` - The JSON value.
///
/// # Returns
///
/// The integer, or `None` when the value is not a number.
fn json_int(value: &serde_json::Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|number| number.trunc() as i64))
}

/// Merges the tiles of this run into `3d/index.json` and writes it atomically.
///
/// Existing entries inside `rect` (inclusive world ADT bounds) are dropped, entries outside it are kept verbatim, and the
/// new tiles replace entries with the same coordinates. The result is sorted by `(wx, wy)`. Every other key of the index
/// survives except the ones derived from the tiles (`chunks`, `lod0`): those are removed because they describe the previous
/// geometry, and the stage that bakes each one republishes it. The schema version is set to [`BUILDINGS_INDEX_VERSION`].
///
/// # Arguments
///
/// * `index_path` - Path of `index.json`.
/// * `new_tiles` - The tiles written in this run.
/// * `rect` - Inclusive world ADT bounds `(min_x, max_x, min_y, max_y)` of the map.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the existing file is not a JSON object with a `tiles` array or an entry lacks a field,
/// [`CliError::Io`] for a failed read or write.
fn update_buildings_index(
    index_path: &Path,
    new_tiles: &[BuildingsTileEntry],
    rect: (i32, i32, i32, i32),
) -> Result<(), CliError> {
    let (min_x, max_x, min_y, max_y) = (
        i64::from(rect.0),
        i64::from(rect.1),
        i64::from(rect.2),
        i64::from(rect.3),
    );
    let malformed = || {
        CliError::Import(format!(
            "Malformed existing buildings index at {}",
            index_path.display()
        ))
    };
    let mut root: serde_json::Map<String, serde_json::Value> = if index_path.is_file() {
        let text = fs::read_to_string(index_path).map_err(|source| io_error(index_path, source))?;
        match serde_json::from_str(&text).map_err(|_| malformed())? {
            serde_json::Value::Object(root) => root,
            _ => return Err(malformed()),
        }
    } else {
        serde_json::Map::new()
    };

    let mut by_coord: BTreeMap<(i64, i64), serde_json::Value> = BTreeMap::new();
    match root.get("tiles") {
        Some(serde_json::Value::Array(tiles)) => {
            for entry in tiles {
                let Some(object) = entry.as_object() else {
                    continue;
                };
                let (Some(wx), Some(wy)) = (
                    object.get("wx").and_then(json_int),
                    object.get("wy").and_then(json_int),
                ) else {
                    continue;
                };
                if wx >= min_x && wx <= max_x && wy >= min_y && wy <= max_y {
                    continue;
                }
                for key in ["file", "triangles", "bytes"] {
                    if !object.contains_key(key) {
                        return Err(CliError::Import(format!(
                            "buildings index entry lacks {key}"
                        )));
                    }
                }
                by_coord.insert((wx, wy), entry.clone());
            }
        }
        Some(_) => return Err(malformed()),
        None if index_path.is_file() => return Err(malformed()),
        None => {}
    }
    for tile in new_tiles {
        by_coord.insert((i64::from(tile.wx), i64::from(tile.wy)), tile.to_json());
    }

    root.insert(
        "version".to_owned(),
        serde_json::Value::from(BUILDINGS_INDEX_VERSION),
    );
    // `chunks` and legacy `lod0` entries are derived from the tiles: the tiles of this run changed, so keep the index
    // from advertising meshes baked from the previous geometry. `buildings-chunks` republishes `chunks`; legacy `lod0`
    // is simply dropped.
    let dropped: Vec<&str> = ["chunks", "lod0"]
        .into_iter()
        .filter(|key| root.remove(*key).is_some())
        .collect();
    if !dropped.is_empty() {
        tracing::info!(event = "buildings.index_derived_dropped", keys = ?dropped);
    }
    root.insert(
        "tiles".to_owned(),
        serde_json::Value::Array(by_coord.into_values().collect()),
    );
    let text = serde_json::to_string(&serde_json::Value::Object(root))
        .map_err(|error| CliError::Import(error.to_string()))?;
    write_atomic(index_path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Creates an empty scratch folder under the system temporary directory.
    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("wowmap_buildings_test_{label}_{nanos}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// Merging a map rewrites its own tiles, keeps the other maps and drops the entries derived from the old tiles.
    #[test]
    fn index_merge_drops_derived_entries_and_updates_the_schema_version() {
        let dir = temp_dir("index");
        let path = dir.join("index.json");
        fs::write(
            &path,
            concat!(
                "{\"version\":2,\"tiles\":[",
                "{\"wx\":0,\"wy\":0,\"file\":\"0_0.wmb\",\"triangles\":1,\"bytes\":2},",
                "{\"wx\":9,\"wy\":9,\"file\":\"9_9.wmb\",\"triangles\":3,\"bytes\":4,\"extra\":\"kept\"}",
                "],\"chunks\":[{\"cx\":0,\"cy\":0}],\"lod0\":[]}"
            ),
        )
        .expect("write index");
        let new_tiles = [BuildingsTileEntry {
            wx: 1,
            wy: 1,
            file: "1_1.wmb".to_owned(),
            triangles: 5,
            bytes: 6,
        }];

        update_buildings_index(&path, &new_tiles, (0, 1, 0, 1)).expect("merge");

        let text = fs::read_to_string(&path).expect("read index");
        let index: serde_json::Value = serde_json::from_str(&text).expect("parse index");
        assert_eq!(
            index["version"],
            serde_json::Value::from(BUILDINGS_INDEX_VERSION)
        );
        assert!(
            index.get("chunks").is_none(),
            "chunks baked from the previous tiles are not advertised"
        );
        assert!(
            index.get("lod0").is_none(),
            "lod0 of the previous tiles is dropped"
        );
        let tiles = index["tiles"].as_array().expect("tiles");
        assert_eq!(
            tiles.len(),
            2,
            "the tile inside the map rectangle is replaced"
        );
        assert_eq!(tiles[0]["file"], serde_json::Value::from("1_1.wmb"));
        assert_eq!(tiles[1]["file"], serde_json::Value::from("9_9.wmb"));
        assert_eq!(tiles[1]["extra"], serde_json::Value::from("kept"));
        assert!(!crate::fs_io::part_path(&path).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// An existing index without a `tiles` array is an error, never an empty rewrite that drops the other maps.
    #[test]
    fn index_merge_rejects_an_existing_index_without_tiles() {
        let dir = temp_dir("no-tiles");
        let path = dir.join("index.json");
        fs::write(&path, "{\"version\":3,\"chunks\":[]}").expect("write index");

        let error = update_buildings_index(&path, &[], (0, 1, 0, 1)).expect_err("no tiles array");

        assert!(matches!(error, CliError::Import(_)));
        assert_eq!(
            fs::read_to_string(&path).expect("read index"),
            "{\"version\":3,\"chunks\":[]}",
            "the index is left untouched"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
