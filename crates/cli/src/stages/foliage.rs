//! The `foliage` stage: species census, `WTI1` instance tiles, near-camera meshes and impostor atlas pages.
//!
//! Port of `run_foliage_maps` in `importer/src/wowmap_import/foliage_import.py`. The pure planning lives in
//! [`bakers::foliage::import_plan`], the `WTI1`/`WMSH` encoders in [`bakers::foliage`], and the headless GPU bake in
//! [`impostor`]. This stage owns the install reads, the species cache file, the tile volume writes, the `index.json`
//! document and the `maps.imported_at` touch.
//!
//! The Python process pool becomes rayon inside [`impostor::ImpostorBaker`]; the CASC handle is shared behind a mutex
//! because the storage is not thread-safe.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use bakers::buildings::mesh::referenced_extent;
use bakers::foliage::import_plan::{
    CachedSpecies, DEFAULT_TILE_SIZE, DEFAULT_VIEWS_PER_SIDE, FoliageSpecies, M2Asset,
    PlacedInstance, SPECIES_CACHE_VERSION, SpeciesCache, SpeciesCandidate, SpeciesSource,
    assign_species_pages, build_instance_tiles, collect_species, resolve_fdid,
};
use bakers::foliage::lod0::DEFAULT_MAX_TREES;
use bakers::foliage::mesh::{
    SpeciesBounds, WMSH_MAX_ATLAS_SIZE, encode_species_atlas_webp, pack_wmesh,
};
use bakers::foliage::wti::{FoliageTile, build_wti_tile};
use bakers::world::{LAYOUT, Placement, validate_layout};
use basis::UastcEncoder;
use image::RgbaImage;
use impostor::{BakeSettings, ImpostorBaker, PageInfo, PageSpecies};
use rayon::prelude::*;
use serde_json::{Map, Value};
use wowread::blp::decode_blp;
use wowread::listfile::Listfile;
use wowread::m2::{M2Header, M2SkinMesh, MddfEntry, mddf_to_world_coords, parse_m2, parse_skin};

use crate::error::CliError;
use crate::fs_io::write_atomic;
use crate::install::{InstallStorage, open_install};
use crate::settings::Settings;
use crate::stages::buildings::{
    BuildingsStats, load_listfile, placement_for, scan_map_objects, skip_reason,
};

/// Name of the foliage index inside `foliage/`.
const INDEX_NAME: &str = "index.json";

/// Version written in the foliage index.
const INDEX_VERSION: u32 = 1;

/// Folder, under `foliage/`, that holds the near-camera species meshes.
const SPECIES_DIR: &str = "species";

/// Bytes of an M2 model cache entry beyond which the census stops caching.
const CENSUS_CACHE_MAX_BYTES: usize = 512 * 1024 * 1024;

/// Species rendered in one validation log line.
const VALIDATE_LOG_EVERY: usize = 10;

/// Default upper bound on parallel foliage worker threads.
const MAX_DEFAULT_WORKERS: usize = 8;

/// Options of a `foliage` run, from the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FoliageOptions {
    /// Maximum number of bakeable species, for spikes and tests.
    pub limit: Option<usize>,
    /// Octahedral views per side.
    pub views: u8,
    /// Atlas tile size in pixels.
    pub tile_size: u32,
    /// Maximum layers per atlas page; `None` means one species per page.
    pub max_layers: Option<u32>,
    /// Bake and write the KTX2 atlas pages.
    pub atlas: bool,
    /// Export the near-camera `WMSH` meshes and their WebP atlas.
    pub meshes: bool,
    /// Export only near meshes onto an existing atlas bake.
    pub meshes_only: bool,
    /// Also write the raw RGBA8 fallback pages.
    pub write_bin: bool,
    /// Worker threads for parallel validation and mesh export; `None` picks CPU count capped at 8.
    pub workers: Option<usize>,
}

impl Default for FoliageOptions {
    fn default() -> Self {
        Self {
            limit: None,
            views: DEFAULT_VIEWS_PER_SIDE,
            tile_size: DEFAULT_TILE_SIZE,
            max_layers: None,
            atlas: false,
            meshes: false,
            meshes_only: false,
            write_bin: true,
            workers: None,
        }
    }
}

/// Resolves the parallel worker count for foliage validation and mesh export.
///
/// # Arguments
///
/// * `requested` - Optional `--workers` override.
///
/// # Returns
///
/// Positive worker thread count (`min(available_parallelism, 8)` when omitted).
#[must_use]
pub(crate) fn resolved_workers(requested: Option<usize>) -> usize {
    requested
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map_or(1, std::num::NonZeroUsize::get)
                .min(MAX_DEFAULT_WORKERS)
        })
        .max(1)
}

impl FoliageOptions {
    /// Atlas pages to bake: `--atlas` unless `--meshes-only` overrides it.
    ///
    /// # Returns
    ///
    /// `true` when the run bakes the KTX2 pages.
    #[must_use]
    fn bakes_atlas(&self) -> bool {
        self.atlas && !self.meshes_only
    }

    /// Near meshes to export: `--meshes` or `--meshes-only`.
    ///
    /// # Returns
    ///
    /// `true` when the run exports the `WMSH` meshes.
    #[must_use]
    fn exports_meshes(&self) -> bool {
        self.meshes || self.meshes_only
    }

    /// Layers per atlas page.
    ///
    /// # Returns
    ///
    /// `--max-layers` when given, otherwise one species per page (`views` squared).
    #[must_use]
    fn layers_per_page(&self) -> u32 {
        self.max_layers
            .unwrap_or(u32::from(self.views) * u32::from(self.views))
    }
}

/// Counters of one `foliage` run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FoliageStats {
    /// Maps scanned.
    pub maps: usize,
    /// Raw `MDDF` placements seen across the scanned maps.
    pub placements: usize,
    /// Bakeable species after the atlas assignment.
    pub species: usize,
    /// `WTI1` tiles written.
    pub tiles: usize,
    /// Instances written.
    pub instances: usize,
    /// Bytes written (tiles, meshes and atlases).
    pub bytes: u64,
    /// Wall-clock duration in seconds.
    pub seconds: f64,
}

/// One map's placements, with the map placement that anchors it on the world grid.
struct MapPlacements {
    /// Placement of the map.
    placement: Placement,
    /// Filtered listfile of the map, for the name fallback of the placements.
    listfile: Listfile,
    /// Deduplicated `MDDF` placements, in first-seen order.
    entries: Vec<MddfEntry>,
}

/// Runs the `foliage` stage for one or several maps.
///
/// When `meshes` is set without `atlas` and the tile volume already holds a baked `foliage/index.json`
/// (`atlasBaked` true), only the near meshes are exported and the index is updated in place, leaving the existing
/// `WTI1` tiles and KTX2 pages untouched.
///
/// # Arguments
///
/// * `settings` - Environment settings: install root, product, tile volume, cache folder and database URL.
/// * `map_ids` - Client map ids to scan, all maps of [`LAYOUT`].
/// * `write_db` - When true, `maps.imported_at` is refreshed for every scanned map.
/// * `options` - The flags of the subcommand.
///
/// # Returns
///
/// The counters of the run.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for an unknown map id, [`CliError::Import`] when `write_db` is set without a database
/// URL or the index is malformed, [`CliError::Read`] for a client read failure, [`CliError::Encode`] for an encoder
/// failure and [`CliError::Io`] for a failed write.
pub fn run_foliage(
    settings: &Settings,
    map_ids: &[u32],
    write_db: bool,
    options: &FoliageOptions,
) -> Result<FoliageStats, CliError> {
    let started = Instant::now();
    validate_layout(LAYOUT)?;
    if write_db && settings.database_url.is_none() {
        return Err(CliError::Import("DATABASE_URL is not set".to_owned()));
    }
    let max_layers = options.layers_per_page();

    if options.exports_meshes() && !options.bakes_atlas() {
        if let Some(stats) = run_meshes_only(settings, map_ids, options)? {
            return Ok(FoliageStats {
                seconds: round1(started.elapsed().as_secs_f64()),
                ..stats
            });
        }
    }

    let (mut storage, build) = open_install(&settings.wow_root, &settings.wow_product)?;
    tracing::info!(
        event = "casc.ready",
        build = build.as_str(),
        product = settings.wow_product.as_str()
    );
    let species_listfile = load_listfile(settings, "azeroth")?;
    let mut maps: Vec<MapPlacements> = Vec::with_capacity(map_ids.len());
    let mut placements = 0_usize;
    for map_id in map_ids {
        let placement = placement_for(*map_id)?;
        let listfile = load_listfile(settings, placement.internal_name)?;
        let mut stats = BuildingsStats::default();
        let (_, m2) = scan_map_objects(
            &mut storage,
            &listfile,
            *map_id,
            placement.internal_name,
            &placement,
            &mut stats,
        )?;
        let entries: Vec<MddfEntry> = m2.into_values();
        placements += entries.len();
        tracing::info!(
            event = "foliage.map_scanned",
            map_id = *map_id,
            placements = entries.len(),
        );
        maps.push(MapPlacements {
            placement,
            listfile,
            entries,
        });
    }

    let cache_path = settings
        .cache_dir
        .join("foliage")
        .join(format!("species-{build}.json"));
    let species_cache = load_species_cache(&cache_path, &build);
    let mut cache_out: SpeciesCache = BTreeMap::new();
    let flat_entries: Vec<MddfEntry> = maps
        .iter()
        .flat_map(|map| map.entries.iter().cloned())
        .collect();
    let candidates = {
        let mut source = CensusSource {
            storage: &mut storage,
            listfile: &species_listfile,
            by_fdid: HashMap::new(),
            cache_bytes: 0,
        };
        collect_species(
            &mut source,
            &flat_entries,
            Some(&species_cache),
            Some(&mut cache_out),
            options.limit,
        )
    };
    if !cache_out.is_empty() {
        let merged = merge_caches(&species_cache, &cache_out);
        save_species_cache(&cache_path, &build, &merged)?;
    }
    tracing::info!(
        event = "foliage.census_done",
        placements,
        species = candidates.len(),
    );

    let mut candidates = candidates;
    for candidate in &mut candidates {
        candidate.views_per_side = options.views;
        candidate.tile_size_log2 = options.tile_size.trailing_zeros() as u8;
    }
    let mut species = assign_species_pages(&candidates, max_layers)?;
    let placed = build_placed_instances(&maps);
    let mut tiles = sorted_tiles(build_instance_tiles(&placed, &by_fdid(&species))?);

    let workers = resolved_workers(options.workers);
    let shared_storage = Arc::new(Mutex::new(storage));
    let mut page_infos: Vec<PageInfo> = Vec::new();
    let mut mesh_bytes = 0_u64;
    if options.bakes_atlas() {
        let (survived, valid) = validate_species(&shared_storage, &species, workers)?;
        if valid < species.len() {
            tracing::warn!(
                event = "foliage.species_skipped",
                dropped = species.len() - valid
            );
        }
        species = assign_species_pages(&candidates_from_species(&survived), max_layers)?;
        tiles = sorted_tiles(build_instance_tiles(&placed, &by_fdid(&species))?);
        page_infos = bake_pages(settings, &shared_storage, &species, options, max_layers)?;
        if options.exports_meshes() {
            let (kept, bytes) =
                export_species_meshes(&shared_storage, &species, &settings.tiles_dir, workers)?;
            // The pages are already written with this layout, so the surviving species keep their page and layer.
            species = kept;
            tiles = sorted_tiles(build_instance_tiles(&placed, &by_fdid(&species))?);
            mesh_bytes = bytes;
        }
    } else if options.exports_meshes() {
        let (survived, valid) = validate_species(&shared_storage, &species, workers)?;
        if valid < species.len() {
            tracing::warn!(
                event = "foliage.species_skipped",
                dropped = species.len() - valid
            );
        }
        // Renumber before writing index-named mesh files so surviving species match index.json and WTI1 tiles.
        species = assign_species_pages(&candidates_from_species(&survived), max_layers)?;
        let (kept, bytes) =
            export_species_meshes(&shared_storage, &species, &settings.tiles_dir, workers)?;
        species = kept;
        tiles = sorted_tiles(build_instance_tiles(&placed, &by_fdid(&species))?);
        mesh_bytes = bytes;
    }

    let pages: Vec<Value> = if page_infos.is_empty() {
        (0..species
            .iter()
            .map(|item| item.page)
            .max()
            .map_or(0, |page| page + 1))
            .map(|page| {
                let mut object = Map::new();
                object.insert("index".to_owned(), Value::from(page));
                object.insert("layers".to_owned(), Value::from(max_layers));
                object.insert(
                    "albedo".to_owned(),
                    Value::from(format!("pages/{page:04}_albedo.ktx2")),
                );
                object.insert(
                    "surface".to_owned(),
                    Value::from(format!("pages/{page:04}_surface.ktx2")),
                );
                Value::Object(object)
            })
            .collect()
    } else {
        page_infos.iter().map(PageInfo::to_json).collect()
    };
    let (tile_bytes, tile_count, instance_count) =
        write_foliage_tiles(settings, &tiles, &species, options, max_layers, pages)?;
    if tile_count > 0 {
        let _ = crate::stages::foliage_lod0::run_foliage_lod0(
            &settings.tiles_dir.join("foliage"),
            DEFAULT_MAX_TREES,
        )?;
    }

    if write_db {
        if let Some(url) = settings.database_url.as_deref() {
            for map_id in map_ids {
                crate::db::maps::touch_map_imported_at(url, *map_id as i32)
                    .map_err(|error| CliError::Import(error.to_string()))?;
            }
        }
    }

    let total_bytes = tile_bytes + mesh_bytes;
    tracing::info!(
        event = "foliage.summary",
        map_ids = ?map_ids,
        placements,
        species = species.len(),
        pages = species.iter().map(|item| item.page).max().map_or(0, |page| page + 1),
        tiles = tile_count,
        instances = instance_count,
        bytes = total_bytes,
        partial = options.limit.is_some(),
    );
    Ok(FoliageStats {
        maps: map_ids.len(),
        placements,
        species: species.len(),
        tiles: tile_count,
        instances: instance_count,
        bytes: total_bytes,
        seconds: round1(started.elapsed().as_secs_f64()),
    })
}

/// Rounds a duration to one decimal, as the Python summaries do.
///
/// # Arguments
///
/// * `value` - Seconds.
///
/// # Returns
///
/// The value rounded to one decimal.
fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// Source of the census facts: the shared install, the species listfile and a byte-bounded M2 cache.
struct CensusSource<'a> {
    /// Open CASC storage.
    storage: &'a mut InstallStorage,
    /// Listfile with every `.m2` path.
    listfile: &'a Listfile,
    /// Parsed M2 facts by `FileDataID`.
    by_fdid: HashMap<u32, Option<M2Asset>>,
    /// Approximate bytes held by the cache.
    cache_bytes: usize,
}

impl SpeciesSource for CensusSource<'_> {
    type Entry = MddfEntry;

    /// Resolves the placement to an M2 `FileDataID`, falling back to the listfile.
    ///
    /// # Arguments
    ///
    /// * `entry` - The placement.
    ///
    /// # Returns
    ///
    /// The positive `FileDataID`, or `None`.
    fn resolve_fdid(&self, entry: &Self::Entry) -> Option<u32> {
        resolve_fdid(
            entry.file_data_id.map(i64::from),
            entry.name_path.as_deref(),
            |name| self.listfile.fdid_of(name).map(i64::from),
        )
    }

    /// Returns the client path of a model, falling back to the placement's own name.
    ///
    /// # Arguments
    ///
    /// * `entry` - The placement.
    /// * `fdid` - The resolved `FileDataID`.
    ///
    /// # Returns
    ///
    /// The path, possibly empty.
    fn path_of(&self, entry: &Self::Entry, fdid: u32) -> String {
        let wanted = HashSet::from([fdid]);
        self.listfile
            .paths_of(&wanted)
            .remove(&fdid)
            .or_else(|| entry.name_path.clone())
            .unwrap_or_default()
    }

    /// Reads the M2 facts of a placement's model, through a byte-bounded cache.
    ///
    /// # Arguments
    ///
    /// * `entry` - The placement.
    ///
    /// # Returns
    ///
    /// The facts, or `None` when the model cannot be read.
    fn load_asset(&mut self, entry: &Self::Entry) -> Option<M2Asset> {
        let fdid = self.resolve_fdid(entry)?;
        if let Some(cached) = self.by_fdid.get(&fdid) {
            return cached.clone();
        }
        let asset = read_m2_facts(self.storage, self.listfile, entry, fdid);
        let bytes = asset
            .as_ref()
            .map_or(8, |asset| 16 + asset.alpha_texture_fdids.len() * 4);
        if self.cache_bytes + bytes <= CENSUS_CACHE_MAX_BYTES {
            self.by_fdid.insert(fdid, asset.clone());
            self.cache_bytes += bytes;
        }
        asset
    }

    /// Lists the alpha textures of a model that are locally readable.
    ///
    /// # Arguments
    ///
    /// * `_entry` - The placement (unused).
    /// * `asset` - The facts of the model.
    ///
    /// # Returns
    ///
    /// The readable texture `FileDataIDs`, ascending.
    fn alpha_textures(&mut self, _entry: &Self::Entry, asset: &M2Asset) -> Vec<u32> {
        let candidates: BTreeSet<u32> = asset.alpha_texture_fdids.iter().copied().collect();
        if candidates.is_empty() {
            return Vec::new();
        }
        let wanted: HashSet<u32> = candidates.iter().copied().collect();
        match self.storage.locate_local_fdids(&wanted) {
            Ok(local) => candidates
                .into_iter()
                .filter(|fdid| local.contains_key(fdid))
                .collect(),
            Err(error) => {
                tracing::warn!(
                    event = "foliage.alpha_textures_failed",
                    reason = skip_reason(&error).unwrap_or("read"),
                    message = %error,
                );
                Vec::new()
            }
        }
    }
}

/// Reads the M2 facts of one placement, selecting the skin the buildings stage selects.
///
/// # Arguments
///
/// * `storage` - Open CASC storage.
/// * `listfile` - Filtered listfile, for the legacy `<stem>00.skin` fallback.
/// * `entry` - The placement.
/// * `fdid` - The resolved M2 `FileDataID`.
///
/// # Returns
///
/// The extent, triangle count and alpha textures, or `None` when the model or every candidate skin is unreadable.
fn read_m2_facts(
    storage: &mut InstallStorage,
    listfile: &Listfile,
    entry: &MddfEntry,
    fdid: u32,
) -> Option<M2Asset> {
    let m2 = match storage.read_fdid(fdid).and_then(|bytes| parse_m2(&bytes)) {
        Ok(m2) => m2,
        Err(error) => {
            tracing::warn!(
                event = "foliage.m2_unreadable",
                file_data_id = fdid,
                reason = skip_reason(&error).unwrap_or("read"),
                message = %error,
            );
            return None;
        }
    };
    if m2.vertices.is_empty() {
        return None;
    }
    let skin = select_skin(storage, listfile, entry, &m2)?;
    if skin.triangles.len() < 4 {
        return None;
    }
    let extent = referenced_extent(&m2.vertices, &skin.triangles).ok()?;
    Some(M2Asset {
        alpha_texture_fdids: skin.alpha_texture_fdids.iter().copied().collect(),
        raw_extent: extent,
        raw_triangles: u32::try_from(skin.triangles.len()).ok()?,
    })
}

/// Selects the skin of an M2 model: the lowest-poly LOD first, then the first skin.
///
/// # Arguments
///
/// * `storage` - Open CASC storage.
/// * `listfile` - Filtered listfile, for the legacy `<stem>00.skin` fallback.
/// * `entry` - The placement.
/// * `m2` - The parsed model.
///
/// # Returns
///
/// The first readable non-empty skin, or `None`.
fn select_skin(
    storage: &mut InstallStorage,
    listfile: &Listfile,
    entry: &MddfEntry,
    m2: &M2Header,
) -> Option<M2SkinMesh> {
    let mut candidates: Vec<(u32, bool)> = Vec::new();
    if m2.skin_fdids.len() > 1 {
        if let Some(fdid) = m2.skin_fdids.iter().rev().find(|fdid| **fdid != 0) {
            candidates.push((*fdid, true));
        }
    }
    if let Some(first) = m2.skin_fdids.first().filter(|fdid| **fdid != 0) {
        candidates.push((*first, false));
    } else if m2.skin_fdids.is_empty() {
        if let Some(path) = &entry.name_path {
            let stem = strip_suffix_ci(path, ".m2");
            if let Some(fdid) = listfile
                .fdid_of(&format!("{stem}00.skin"))
                .filter(|fdid| *fdid != 0)
            {
                candidates.push((fdid, false));
            }
        }
    }
    for (skin_fdid, is_lod) in candidates {
        let parsed = storage
            .read_fdid(skin_fdid)
            .and_then(|bytes| parse_skin(&bytes, m2, is_lod));
        match parsed {
            Ok(skin) if !skin.triangles.is_empty() => return Some(skin),
            Ok(_) => {}
            Err(error) => tracing::warn!(
                event = "foliage.m2_skin_unreadable",
                skin_fdid,
                is_lod_skin = is_lod,
                reason = skip_reason(&error).unwrap_or("read"),
                message = %error,
            ),
        }
    }
    None
}

/// Strips a suffix from a path, ignoring case.
///
/// # Arguments
///
/// * `path` - The path.
/// * `suffix` - The suffix to remove, lowercase.
///
/// # Returns
///
/// The path without the suffix.
fn strip_suffix_ci<'a>(path: &'a str, suffix: &str) -> &'a str {
    if path.to_lowercase().ends_with(suffix) {
        &path[..path.len() - suffix.len()]
    } else {
        path
    }
}

/// Merges two species caches, the new entries winning.
///
/// # Arguments
///
/// * `current` - The cache loaded at the start of the run.
/// * `fresh` - The entries read this run.
///
/// # Returns
///
/// The merged cache.
fn merge_caches(current: &SpeciesCache, fresh: &SpeciesCache) -> SpeciesCache {
    let mut merged = current.clone();
    merged.extend(fresh.clone());
    merged
}

/// Loads the species cache of one client build.
///
/// # Arguments
///
/// * `path` - The JSON cache file.
/// * `build` - The current client build string.
///
/// # Returns
///
/// The cache, empty when the file is missing, malformed or of another build.
fn load_species_cache(path: &Path, build: &str) -> SpeciesCache {
    let Ok(bytes) = fs::read(path) else {
        return SpeciesCache::new();
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&bytes) else {
        return SpeciesCache::new();
    };
    if payload.get("version").and_then(Value::as_u64) != Some(u64::from(SPECIES_CACHE_VERSION))
        || payload.get("build").and_then(Value::as_str) != Some(build)
    {
        return SpeciesCache::new();
    }
    let Some(raw) = payload.get("species").and_then(Value::as_object) else {
        return SpeciesCache::new();
    };
    let mut cache = SpeciesCache::new();
    for (key, value) in raw {
        let Ok(fdid) = key.parse::<u32>() else {
            continue;
        };
        if value.is_null() {
            cache.insert(fdid, None);
            continue;
        }
        let Some(object) = value.as_object() else {
            continue;
        };
        let path = object
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let triangles = object.get("triangles").and_then(Value::as_u64).unwrap_or(0);
        let extent = object.get("extent").and_then(Value::as_f64).unwrap_or(0.0);
        let textures = object
            .get("textures")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_u64)
                    .filter_map(|value| u32::try_from(value).ok())
                    .collect()
            })
            .unwrap_or_default();
        cache.insert(
            fdid,
            Some(CachedSpecies {
                path: path.to_owned(),
                triangles: u32::try_from(triangles).unwrap_or(0),
                extent,
                textures,
            }),
        );
    }
    cache
}

/// Writes the species cache of one client build atomically.
///
/// # Arguments
///
/// * `path` - The JSON cache file.
/// * `build` - The current client build string.
/// * `entries` - The merged cache.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the file cannot be written.
fn save_species_cache(path: &Path, build: &str, entries: &SpeciesCache) -> Result<(), CliError> {
    let mut species = Map::new();
    for (fdid, value) in entries {
        let rendered = value.as_ref().map_or(Value::Null, |item| {
            let mut object = Map::new();
            object.insert("path".to_owned(), Value::from(item.path.clone()));
            object.insert("triangles".to_owned(), Value::from(item.triangles));
            object.insert("extent".to_owned(), Value::from(item.extent));
            object.insert(
                "textures".to_owned(),
                Value::Array(
                    item.textures
                        .iter()
                        .map(|value| Value::from(*value))
                        .collect(),
                ),
            );
            Value::Object(object)
        });
        species.insert(fdid.to_string(), rendered);
    }
    let mut payload = Map::new();
    payload.insert("version".to_owned(), Value::from(SPECIES_CACHE_VERSION));
    payload.insert("build".to_owned(), Value::from(build.to_owned()));
    payload.insert("species".to_owned(), Value::Object(species));
    let bytes = serde_json::to_vec(&Value::Object(payload))
        .map_err(|error| CliError::Import(format!("cannot encode the species cache: {error}")))?;
    write_atomic(path, &bytes)
}

/// Builds the `PlacedInstance` records the tile planner consumes.
///
/// # Arguments
///
/// * `maps` - The scanned maps with their placements.
///
/// # Returns
///
/// One instance per placement, in scan order, with its `FileDataID` resolved through the map listfile.
fn build_placed_instances(maps: &[MapPlacements]) -> Vec<PlacedInstance> {
    let mut placed = Vec::new();
    for map in maps {
        for entry in &map.entries {
            let fdid = resolve_fdid(
                entry.file_data_id.map(i64::from),
                entry.name_path.as_deref(),
                |name| map.listfile.fdid_of(name).map(i64::from),
            );
            let coords = mddf_to_world_coords(entry, &[[0.0, 0.0, 0.0]]);
            let Some((&adt_x, (&adt_y, &z_yards))) = coords
                .adt_x
                .first()
                .zip(coords.adt_y.first().zip(coords.z_yards.first()))
            else {
                continue;
            };
            placed.push(PlacedInstance {
                fdid,
                world_x: i64::from(map.placement.world_x),
                world_y: i64::from(map.placement.world_y),
                min_terrain_z: map.placement.min_terrain_z,
                adt_x,
                adt_y,
                z_yards,
                rotation_y_deg: entry.rotation_deg[1],
                scale: entry.scale,
                unique_id: entry.unique_id,
            });
        }
    }
    placed
}

/// Indexes assigned species by `FileDataID`.
///
/// # Arguments
///
/// * `species` - The assigned species.
///
/// # Returns
///
/// The map keyed by `FileDataID`.
fn by_fdid(species: &[FoliageSpecies]) -> BTreeMap<u32, FoliageSpecies> {
    species
        .iter()
        .map(|item| (item.fdid, item.clone()))
        .collect()
}

/// Turns assigned species back into page-assignment candidates.
///
/// # Arguments
///
/// * `species` - The assigned species, with their bounds.
///
/// # Returns
///
/// The candidates, with `index`, `page` and `layer_base` unset.
fn candidates_from_species(species: &[FoliageSpecies]) -> Vec<SpeciesCandidate> {
    species
        .iter()
        .map(|item| SpeciesCandidate {
            fdid: item.fdid,
            path: item.path.clone(),
            hash: item.hash,
            views_per_side: item.views_per_side,
            tile_size_log2: item.tile_size_log2,
            triangles: item.triangles,
            extent: item.extent,
            texture_fdids: item.texture_fdids.clone(),
            bounds: item.bounds,
        })
        .collect()
}

/// Sorts the planned tiles by world ADT, the order the Python writer uses.
///
/// # Arguments
///
/// * `tiles` - The planned tiles.
///
/// # Returns
///
/// The tiles sorted by `(wx, wy)`.
fn sorted_tiles(tiles: Vec<((i32, i32), FoliageTile)>) -> Vec<((i32, i32), FoliageTile)> {
    let mut tiles = tiles;
    tiles.sort_by_key(|(key, _)| *key);
    tiles
}

/// Runs `work` across `items` on a bounded rayon thread pool and returns results sorted by `key`.
///
/// Used so parallel validation and mesh export stay strictly deterministic across worker counts.
fn run_parallel_sorted<T, K, R, KF, WF>(
    items: &[T],
    workers: usize,
    key: KF,
    work: WF,
) -> Result<Vec<R>, CliError>
where
    T: Sync,
    K: Ord + Send,
    R: Send,
    KF: Fn(&T) -> K + Sync,
    WF: Fn(&T) -> R + Sync,
{
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers.max(1))
        .build()
        .map_err(|error| CliError::Import(format!("foliage worker pool: {error}")))?;
    let mut keyed: Vec<(K, R)> = pool.install(|| {
        items
            .par_iter()
            .map(|item| (key(item), work(item)))
            .collect()
    });
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(keyed.into_iter().map(|(_, value)| value).collect())
}

/// Loads every species mesh in parallel, dropping the ones that cannot be built, and records their bounds.
///
/// CASC reads serialize behind `shared`; parsing, BLP decoding, and mesh building execute in parallel outside the lock.
///
/// # Arguments
///
/// * `shared` - Open CASC storage behind a mutex.
/// * `species` - The assigned species.
/// * `workers` - Maximum parallel worker threads.
///
/// # Returns
///
/// The surviving species sorted by `index` with `bounds` set, and how many survived.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the worker pool cannot be constructed.
fn validate_species(
    shared: &Mutex<InstallStorage>,
    species: &[FoliageSpecies],
    workers: usize,
) -> Result<(Vec<FoliageSpecies>, usize), CliError> {
    let started = Instant::now();
    let total = species.len();
    let done = AtomicUsize::new(0);
    let results = run_parallel_sorted(
        species,
        workers,
        |item| item.index,
        |item| {
            let outcome = match load_species_mesh_locked(shared, item) {
                Ok(mesh) => {
                    let mut kept = item.clone();
                    kept.bounds = Some(bounds_tuple(&mesh));
                    Some(kept)
                }
                Err(error) => {
                    tracing::warn!(
                        event = "foliage.species_unbakeable",
                        file_data_id = item.fdid,
                        index = item.index,
                        reason = "mesh",
                        message = %error,
                    );
                    None
                }
            };
            let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
            if finished % VALIDATE_LOG_EVERY == 0 || finished == total {
                tracing::info!(
                    event = "foliage.validate_progress",
                    done = finished,
                    total,
                    workers,
                );
            }
            outcome
        },
    )?;
    let survived: Vec<FoliageSpecies> = results.into_iter().flatten().collect();
    let count = survived.len();
    tracing::info!(
        event = "foliage.validate_done",
        workers,
        kept = count,
        skipped = total - count,
        elapsed_ms = crate::telemetry::elapsed_ms(started),
    );
    Ok((survived, count))
}

/// Loads the highest-detail skin and decoded textures of one species while holding `shared` only for CASC reads.
///
/// # Arguments
///
/// * `shared` - Open CASC storage behind a mutex.
/// * `species` - The species metadata.
///
/// # Returns
///
/// The centred, textured bake mesh.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the lock is poisoned or no skin/texture can be read, [`CliError::Read`] for a
/// client read failure, and [`CliError::Encode`] when the mesh cannot be assembled.
fn load_species_mesh_locked(
    shared: &Mutex<InstallStorage>,
    species: &FoliageSpecies,
) -> Result<impostor::SpeciesMesh, CliError> {
    let m2_bytes = {
        let mut storage = shared
            .lock()
            .map_err(|_| CliError::Import("the storage lock is poisoned".to_owned()))?;
        storage.read_fdid(species.fdid)?
    };
    let m2 = parse_m2(&m2_bytes)?;

    let raw_skins: Vec<(bool, Vec<u8>)> = {
        let mut storage = shared
            .lock()
            .map_err(|_| CliError::Import("the storage lock is poisoned".to_owned()))?;
        m2.skin_fdids
            .iter()
            .enumerate()
            .filter_map(|(idx, skin_fdid)| {
                if *skin_fdid == 0 {
                    return None;
                }
                let bytes = storage.read_fdid(*skin_fdid).ok()?;
                Some((idx > 0, bytes))
            })
            .collect()
    };
    let mut skins = Vec::new();
    for (is_lod_skin, bytes) in raw_skins {
        if let Ok(skin) = parse_skin(&bytes, &m2, is_lod_skin) {
            if !skin.triangles.is_empty() {
                skins.push(skin);
            }
        }
    }
    let skin = skins
        .into_iter()
        .max_by_key(|skin| skin.triangles.len())
        .ok_or_else(|| CliError::Import(format!("M2 {} has no readable skin", species.fdid)))?;

    let raw_fdids: Vec<u32> = skin.triangle_texture_fdids.clone();
    let wanted: HashSet<u32> = raw_fdids.iter().copied().filter(|fdid| *fdid > 0).collect();
    let raw_textures: Vec<(u32, Vec<u8>)> = if wanted.is_empty() {
        Vec::new()
    } else {
        let mut storage = shared
            .lock()
            .map_err(|_| CliError::Import("the storage lock is poisoned".to_owned()))?;
        let local = storage.locate_local_fdids(&wanted)?;
        wanted
            .iter()
            .filter_map(|fdid| {
                let ekey = local.get(fdid).copied()?;
                let bytes = storage.read_ekey(&ekey).ok()?;
                Some((*fdid, bytes))
            })
            .collect()
    };

    let mut textures: BTreeMap<u32, RgbaImage> = BTreeMap::new();
    for (fdid, bytes) in raw_textures {
        let Ok(buffer) = decode_blp(&bytes) else {
            continue;
        };
        let Some(image) = RgbaImage::from_raw(buffer.width, buffer.height, buffer.pixels) else {
            continue;
        };
        textures.insert(fdid, image);
    }
    if textures.is_empty() {
        return Err(CliError::Import(format!(
            "M2 {} has no locally readable textures",
            species.fdid
        )));
    }

    let mut triangles = Vec::new();
    for (index, triangle) in skin.triangles.iter().enumerate() {
        let texture_fdid = raw_fdids.get(index).copied().unwrap_or(0);
        if !textures.contains_key(&texture_fdid) {
            continue;
        }
        let mut positions = [[0.0_f32; 3]; 3];
        let mut uvs = [[0.0_f32; 2]; 3];
        for (corner, vertex) in triangle.iter().enumerate() {
            positions[corner] = m2.vertices[*vertex as usize];
            uvs[corner] = m2.uvs[*vertex as usize];
        }
        triangles.push(impostor::SpeciesTriangle {
            positions,
            uvs,
            texture_fdid,
        });
    }
    impostor::build_species_mesh(&triangles, &textures)
        .map_err(|error| CliError::Import(error.to_string()))
}

/// Returns the `(height, radius, center_z, half_extent)` bounds of a bake mesh.
///
/// # Arguments
///
/// * `mesh` - The bake mesh.
///
/// # Returns
///
/// The bounds in yards.
fn bounds_tuple(mesh: &impostor::SpeciesMesh) -> (f64, f64, f64, f64) {
    (
        mesh.bounds.height,
        mesh.bounds.radius,
        mesh.bounds.center_z,
        mesh.bounds.half_extent,
    )
}

/// Bakes and writes the KTX2 atlas pages.
///
/// # Arguments
///
/// * `settings` - Environment settings; the pages go under `<tiles_dir>/foliage/pages`.
/// * `storage` - Open CASC storage, shared behind a mutex by the page loaders.
/// * `species` - The surviving assigned species.
/// * `options` - The flags of the run.
/// * `max_layers` - Layers per page.
///
/// # Returns
///
/// The written page metadata.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the headless device or the encoder cannot start, and the error of the first page
/// that fails to bake or write.
fn bake_pages(
    settings: &Settings,
    shared: &Arc<Mutex<InstallStorage>>,
    species: &[FoliageSpecies],
    options: &FoliageOptions,
    max_layers: u32,
) -> Result<Vec<PageInfo>, CliError> {
    let threads = resolved_workers(options.workers);
    let compressor: Arc<dyn impostor::BasisCompressor> =
        Arc::new(UastcEncoder::new(u32::try_from(threads).unwrap_or(1)));
    let baker = ImpostorBaker::new(compressor)
        .map_err(|error| CliError::Import(format!("impostor baker: {error}")))?;
    let settings_bake = BakeSettings {
        size: options.tile_size,
        views: u32::from(options.views),
        max_layers,
        write_bin: options.write_bin,
        thread_count: u32::try_from(threads).unwrap_or(1),
    };
    let loader = |item: &PageSpecies| -> Result<impostor::SpeciesMesh, impostor::ImpostorError> {
        let Some(species) = species.iter().find(|candidate| candidate.fdid == item.fdid) else {
            return Err(impostor::ImpostorError::InvalidInput(format!(
                "species {} is not in the assignment",
                item.fdid
            )));
        };
        load_species_mesh_locked(shared, species).map_err(|error| {
            impostor::ImpostorError::InvalidInput(format!("species {}: {error}", item.fdid))
        })
    };
    let page_species: Vec<PageSpecies> = species
        .iter()
        .map(|item| PageSpecies {
            fdid: item.fdid,
            index: item.index,
            page: item.page,
            layer_base: item.layer_base,
        })
        .collect();
    baker
        .bake_foliage_pages(
            &page_species,
            &settings.tiles_dir,
            &settings_bake,
            &loader,
            None,
        )
        .map_err(|error| CliError::Import(format!("impostor pages: {error}")))
}

/// Exports the near-camera `WMSH` meshes and their WebP atlas in parallel for every surviving species.
///
/// CASC reads serialize behind `shared`; parsing, BLP decoding, mesh packing, WebP encoding, and atomic writes run in
/// parallel outside the lock. Results are sorted deterministically by `item.index`.
///
/// # Arguments
///
/// * `shared` - Open CASC storage behind a mutex.
/// * `species` - The assigned species.
/// * `tiles_dir` - Root tile directory.
/// * `workers` - Maximum parallel worker threads.
///
/// # Returns
///
/// The surviving species sorted by `index` with `bounds` set, and the total bytes written.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the worker pool cannot be built and [`CliError::Io`] when `foliage/species`
/// cannot be created.
fn export_species_meshes(
    shared: &Mutex<InstallStorage>,
    species: &[FoliageSpecies],
    tiles_dir: &Path,
    workers: usize,
) -> Result<(Vec<FoliageSpecies>, u64), CliError> {
    let started = Instant::now();
    let species_dir = tiles_dir.join("foliage").join(SPECIES_DIR);
    fs::create_dir_all(&species_dir).map_err(|source| io_error(&species_dir, source))?;
    let total = species.len();
    let done = AtomicUsize::new(0);
    let results = run_parallel_sorted(
        species,
        workers,
        |item| item.index,
        |item| {
            let outcome = match export_one_mesh(shared, &species_dir, item) {
                Ok((bounds, written)) => {
                    let mut kept = item.clone();
                    if kept.bounds.is_none() {
                        kept.bounds = Some(bounds);
                    }
                    Some((kept, written))
                }
                Err(error) => {
                    tracing::warn!(
                        event = "foliage.species_unbakeable",
                        file_data_id = item.fdid,
                        index = item.index,
                        reason = "mesh_worker",
                        message = %error,
                    );
                    None
                }
            };
            let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
            if finished % 20 == 0 || finished == total {
                tracing::info!(
                    event = "foliage.mesh_progress",
                    done = finished,
                    total,
                    workers,
                );
            }
            outcome
        },
    )?;

    let mut survived = Vec::with_capacity(results.len());
    let mut total_bytes = 0_u64;
    for (kept, written) in results.into_iter().flatten() {
        total_bytes += written;
        survived.push(kept);
    }
    tracing::info!(
        event = "foliage.meshes_done",
        workers,
        exported = survived.len(),
        skipped = total - survived.len(),
        elapsed_ms = crate::telemetry::elapsed_ms(started),
    );
    Ok((survived, total_bytes))
}

/// Loads, packs and writes the near mesh and the atlas WebP of one species.
///
/// # Arguments
///
/// * `shared` - Open CASC storage behind a mutex.
/// * `species_dir` - The `foliage/species` directory.
/// * `item` - The species metadata.
///
/// # Returns
///
/// The bounds and the bytes written.
///
/// # Errors
///
/// Returns the error of [`load_species_mesh_locked`], [`CliError::Encode`] when the mesh or the WebP cannot be encoded,
/// and [`CliError::Io`] when a file cannot be written.
fn export_one_mesh(
    shared: &Mutex<InstallStorage>,
    species_dir: &Path,
    item: &FoliageSpecies,
) -> Result<((f64, f64, f64, f64), u64), CliError> {
    let mesh = load_species_mesh_locked(shared, item)?;
    let (height, radius, center_z, half_extent) = bounds_tuple(&mesh);
    let packable = near_mesh(&mesh);
    let wmesh = pack_wmesh(
        &packable,
        half_extent as f32,
        center_z as f32,
        height as f32,
    )?;
    let webp = encode_species_atlas_webp(&mesh.atlas, WMSH_MAX_ATLAS_SIZE)?;
    write_atomic(&species_dir.join(format!("{}.wmesh", item.index)), &wmesh)?;
    write_atomic(&species_dir.join(format!("{}.webp", item.index)), &webp)?;
    Ok((
        (height, radius, center_z, half_extent),
        (wmesh.len() + webp.len()) as u64,
    ))
}

/// Converts an impostor mesh into the near-mesh packer's shape.
///
/// # Arguments
///
/// * `mesh` - The impostor bake mesh.
///
/// # Returns
///
/// The same geometry with a neutral uniform alpha and the atlas cell list.
fn near_mesh(mesh: &impostor::SpeciesMesh) -> bakers::foliage::mesh::SpeciesMesh {
    bakers::foliage::mesh::SpeciesMesh {
        positions: mesh.positions.clone(),
        uvs: mesh.uvs.clone(),
        normals: mesh.normals.clone(),
        colors: mesh
            .colors
            .iter()
            .map(|color| [color[0], color[1], color[2], 1.0])
            .collect(),
        color_channels: 3,
        ao: mesh.ao.clone(),
        atlas: mesh.atlas.clone(),
        bounds: SpeciesBounds {
            height: mesh.bounds.height,
            radius: mesh.bounds.radius,
            center_z: mesh.bounds.center_z,
            half_extent: mesh.bounds.half_extent,
            texture_width: f64::from(mesh.bounds.texture_width),
            texture_height: f64::from(mesh.bounds.texture_height),
        },
        triangles: mesh.triangles,
        atlas_grid: u8::try_from(mesh.atlas_grid).unwrap_or(1),
        uv_cells: if mesh.atlas_grid >= 2 {
            Some(mesh.uv_cells.clone())
        } else {
            None
        },
    }
}

/// Exports meshes onto an existing atlas bake, leaving the tiles and the pages untouched.
///
/// # Arguments
///
/// * `settings` - Environment settings.
/// * `map_ids` - Maps scanned, for the counters.
/// * `options` - The flags of the run.
///
/// # Returns
///
/// The counters when an existing baked index was used, or `None` when the run must scan the client.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the index is malformed and [`CliError::Io`] when a file cannot be read or written.
fn run_meshes_only(
    settings: &Settings,
    map_ids: &[u32],
    options: &FoliageOptions,
) -> Result<Option<FoliageStats>, CliError> {
    let index_path = settings.tiles_dir.join("foliage").join(INDEX_NAME);
    if !index_path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(&index_path).map_err(|source| io_error(&index_path, source))?;
    let mut index: Value = serde_json::from_slice(&bytes).map_err(|error| {
        CliError::Import(format!("foliage/index.json is not valid JSON: {error}"))
    })?;
    if index.get("atlasBaked").and_then(Value::as_bool) != Some(true) {
        return Ok(None);
    }
    let raw_species = index
        .get("species")
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::Import("foliage/index.json has no species array".to_owned()))?;
    if raw_species.is_empty() {
        return Ok(None);
    }
    let mut parsed = species_from_index(raw_species)?;
    if let Some(limit) = options.limit {
        parsed.truncate(limit);
    }
    let (storage, _build) = open_install(&settings.wow_root, &settings.wow_product)?;
    let shared_storage = Mutex::new(storage);
    let workers = resolved_workers(options.workers);
    let (survived, mesh_bytes) =
        export_species_meshes(&shared_storage, &parsed, &settings.tiles_dir, workers)?;
    if let Some(object) = index.as_object_mut() {
        object.insert("hasMeshes".to_owned(), Value::from(true));
        object.insert("importedAtMs".to_owned(), Value::from(now_ms()));
    }
    let updated = serde_json::to_vec(&index)
        .map_err(|error| CliError::Import(format!("cannot encode foliage/index.json: {error}")))?;
    write_atomic(&index_path, &updated)?;
    let tiles = index.get("tiles").and_then(Value::as_array);
    let tile_count = tiles.map_or(0, Vec::len);
    let instance_count = tiles.map_or(0, |items| {
        items
            .iter()
            .filter_map(|tile| tile.get("instances").and_then(Value::as_u64))
            .sum::<u64>() as usize
    });
    tracing::info!(
        event = "foliage.meshes_summary",
        species = survived.len(),
        bytes = mesh_bytes,
    );
    Ok(Some(FoliageStats {
        maps: map_ids.len(),
        placements: instance_count,
        species: survived.len(),
        tiles: tile_count,
        instances: instance_count,
        bytes: mesh_bytes,
        seconds: 0.0,
    }))
}

/// Reconstructs the species records of an existing `foliage/index.json`.
///
/// # Arguments
///
/// * `raw_species` - The `species` array of the index.
///
/// # Returns
///
/// The species, preserving their exact index, page and layer base.
///
/// # Errors
///
/// Returns [`CliError::Import`] when an entry is missing a field or has the wrong type.
fn species_from_index(raw_species: &[Value]) -> Result<Vec<FoliageSpecies>, CliError> {
    let mut parsed = Vec::with_capacity(raw_species.len());
    for raw in raw_species {
        let number = |name: &str| -> Result<i64, CliError> {
            raw.get(name)
                .and_then(Value::as_i64)
                .ok_or_else(|| CliError::Import(format!("foliage species has no integer {name}")))
        };
        let unsigned = |name: &str| -> Result<u32, CliError> {
            u32::try_from(number(name)?)
                .map_err(|_| CliError::Import(format!("foliage species {name} is out of range")))
        };
        let tile_size = u64::try_from(number("tileSize")?).unwrap_or(1).max(1);
        let bounds = if [
            "heightYards",
            "radiusYards",
            "centerZYards",
            "halfExtentYards",
        ]
        .iter()
        .all(|key| raw.get(*key).is_some())
        {
            Some((
                raw["heightYards"].as_f64().unwrap_or(0.0),
                raw["radiusYards"].as_f64().unwrap_or(0.0),
                raw["centerZYards"].as_f64().unwrap_or(0.0),
                raw["halfExtentYards"].as_f64().unwrap_or(0.0),
            ))
        } else {
            None
        };
        parsed.push(FoliageSpecies {
            fdid: unsigned("fdid")?,
            path: raw
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            index: unsigned("index")?,
            hash: unsigned("hash")?,
            page: unsigned("page")?,
            layer_base: unsigned("layerBase")?,
            views_per_side: u8::try_from(number("viewsPerSide")?).unwrap_or(DEFAULT_VIEWS_PER_SIDE),
            tile_size_log2: tile_size.trailing_zeros() as u8,
            triangles: unsigned("triangles")?,
            extent: raw
                .get("extentYards")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            texture_fdids: raw
                .get("textureFdids")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_u64)
                        .filter_map(|value| u32::try_from(value).ok())
                        .collect()
                })
                .unwrap_or_default(),
            bounds,
        });
    }
    Ok(parsed)
}

/// Writes every `WTI1` tile and the `foliage/index.json` atomically.
///
/// # Arguments
///
/// * `settings` - Environment settings; the tiles go under `<tiles_dir>/foliage`.
/// * `tiles` - The planned tiles, sorted by world ADT.
/// * `species` - The assigned species.
/// * `options` - The flags of the run.
/// * `max_layers` - Layers per page.
/// * `pages` - The page entries of the index.
///
/// # Returns
///
/// `(tile bytes, tile count, instance count)`.
///
/// # Errors
///
/// Returns [`CliError::Encode`] when a tile cannot be encoded and [`CliError::Io`] when a file cannot be written.
fn write_foliage_tiles(
    settings: &Settings,
    tiles: &[((i32, i32), FoliageTile)],
    species: &[FoliageSpecies],
    options: &FoliageOptions,
    max_layers: u32,
    pages: Vec<Value>,
) -> Result<(u64, usize, usize), CliError> {
    let out_dir = settings.tiles_dir.join("foliage");
    fs::create_dir_all(&out_dir).map_err(|source| io_error(&out_dir, source))?;
    let mut entries = Vec::with_capacity(tiles.len());
    let mut total_bytes = 0_u64;
    let mut instance_count = 0_usize;
    for ((wx, wy), tile) in tiles {
        let payload = build_wti_tile(tile)?;
        let name = format!("{wx}_{wy}.wti");
        write_atomic(&out_dir.join(&name), &payload)?;
        let mut object = Map::new();
        object.insert("wx".to_owned(), Value::from(*wx));
        object.insert("wy".to_owned(), Value::from(*wy));
        object.insert("file".to_owned(), Value::from(name));
        object.insert(
            "instances".to_owned(),
            Value::from(tile.instances.len() as u64),
        );
        object.insert("bytes".to_owned(), Value::from(payload.len() as u64));
        entries.push(Value::Object(object));
        total_bytes += payload.len() as u64;
        instance_count += tile.instances.len();
    }
    let mut index = Map::new();
    index.insert("version".to_owned(), Value::from(INDEX_VERSION));
    index.insert("partial".to_owned(), Value::from(options.limit.is_some()));
    index.insert("atlasBaked".to_owned(), Value::from(options.bakes_atlas()));
    index.insert(
        "hasMeshes".to_owned(),
        Value::from(options.exports_meshes()),
    );
    index.insert("viewsPerSide".to_owned(), Value::from(options.views));
    index.insert("tileSize".to_owned(), Value::from(options.tile_size));
    index.insert(
        "layersPerSpecies".to_owned(),
        Value::from(u32::from(options.views) * u32::from(options.views)),
    );
    index.insert("maxLayers".to_owned(), Value::from(max_layers));
    index.insert("importedAtMs".to_owned(), Value::from(now_ms()));
    index.insert("pages".to_owned(), Value::Array(pages));
    index.insert(
        "species".to_owned(),
        Value::Array(species.iter().map(species_json).collect()),
    );
    index.insert("tiles".to_owned(), Value::Array(entries));
    let bytes = serde_json::to_vec(&Value::Object(index))
        .map_err(|error| CliError::Import(format!("cannot encode foliage/index.json: {error}")))?;
    write_atomic(&out_dir.join(INDEX_NAME), &bytes)?;
    Ok((total_bytes, tiles.len(), instance_count))
}

/// Renders one species for `foliage/index.json`.
///
/// # Arguments
///
/// * `item` - The species metadata.
///
/// # Returns
///
/// The JSON object.
fn species_json(item: &FoliageSpecies) -> Value {
    let mut object = Map::new();
    object.insert("index".to_owned(), Value::from(item.index));
    object.insert("hash".to_owned(), Value::from(item.hash));
    object.insert("fdid".to_owned(), Value::from(item.fdid));
    object.insert("path".to_owned(), Value::from(item.path.clone()));
    object.insert("page".to_owned(), Value::from(item.page));
    object.insert("layerBase".to_owned(), Value::from(item.layer_base));
    object.insert("viewsPerSide".to_owned(), Value::from(item.views_per_side));
    object.insert(
        "tileSize".to_owned(),
        Value::from(1_u32 << item.tile_size_log2),
    );
    object.insert("triangles".to_owned(), Value::from(item.triangles));
    object.insert("extentYards".to_owned(), Value::from(round3(item.extent)));
    object.insert(
        "textureFdids".to_owned(),
        Value::Array(
            item.texture_fdids
                .iter()
                .map(|fdid| Value::from(*fdid))
                .collect(),
        ),
    );
    if let Some((height, radius, center_z, half_extent)) = item.bounds {
        object.insert("heightYards".to_owned(), Value::from(round3(height)));
        object.insert("radiusYards".to_owned(), Value::from(round3(radius)));
        object.insert("centerZYards".to_owned(), Value::from(round3(center_z)));
        object.insert(
            "halfExtentYards".to_owned(),
            Value::from(round3(half_extent)),
        );
    }
    Value::Object(object)
}

/// Rounds a measurement to three decimals, the precision of the index.
///
/// # Arguments
///
/// * `value` - The measurement.
///
/// # Returns
///
/// The value rounded to three decimals.
fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// Current Unix time in milliseconds.
///
/// # Returns
///
/// The value the index stores in `importedAtMs`.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// One species per page is the default page size.
    #[test]
    fn default_layers_per_page_is_one_species() {
        let options = FoliageOptions::default();
        assert_eq!(options.layers_per_page(), 64);
    }

    /// `--meshes-only` turns the atlas bake off and the mesh export on.
    #[test]
    fn meshes_only_overrides_the_atlas() {
        let options = FoliageOptions {
            atlas: true,
            meshes_only: true,
            ..FoliageOptions::default()
        };
        assert!(!options.bakes_atlas());
        assert!(options.exports_meshes());
    }

    /// A species entry is rendered with the fields the engine reads.
    #[test]
    fn species_json_has_the_bounds_when_present() {
        let species = FoliageSpecies {
            fdid: 7,
            path: "world/tree.m2".to_owned(),
            index: 0,
            hash: 9,
            page: 0,
            layer_base: 0,
            views_per_side: 8,
            tile_size_log2: 7,
            triangles: 100,
            extent: 12.3456,
            texture_fdids: vec![1],
            bounds: Some((1.0, 2.0, 0.5, 3.0)),
        };
        let value = species_json(&species);
        assert_eq!(value["tileSize"], 128);
        assert_eq!(value["extentYards"], 12.346);
        assert_eq!(value["heightYards"], 1.0);
    }

    #[test]
    fn resolved_workers_honors_override_and_caps_default() {
        assert_eq!(resolved_workers(Some(3)), 3);
        assert_eq!(resolved_workers(Some(0)), 1);
        let default = resolved_workers(None);
        assert!((1..=MAX_DEFAULT_WORKERS).contains(&default));
    }

    #[test]
    fn parallel_sorted_matches_single_worker_order_and_values() {
        let input: Vec<u32> = (0..64).rev().collect();
        let single = run_parallel_sorted(&input, 1, |v| *v, |v| v * v).expect("single worker");
        let multi = run_parallel_sorted(&input, 4, |v| *v, |v| v * v).expect("four workers");
        assert_eq!(single, multi);
        let expected: Vec<u32> = (0..64).map(|v| v * v).collect();
        assert_eq!(multi, expected);
    }
}
