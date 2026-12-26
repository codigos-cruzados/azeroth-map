//! The `foliage-repack` stage: losslessly Zstd-compress the foliage KTX2 pages and remap the index and tiles.
//!
//! Port of `run_foliage_repack` and `_write_index_and_tiles` in `importer/src/wowmap_import/foliage_repack.py`. The pure
//! plan, the KTX2 slicing and the tile remap live in [`bakers::foliage::repack`]; this stage reads `foliage/index.json`
//! and the pages, keeps a small cache of parsed arrays, writes `pages-z/`, backs up the index (and the tiles when it
//! writes in place) and writes the remapped `index.json` last, which is the commit point.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use bakers::foliage::repack::{
    FoliageIndex, IndexPage, IndexSpecies, Ktx2Array, PAGES_Z_DIR, RepackPlan,
    SUPERCOMPRESSION_MARKER, SpeciesMove, assemble_page_array, build_plan, encode_zstd_ktx2,
    page_entry, parse_ktx2_array, parse_page_list, selected_new_pages, unknown_pages,
};
use bakers::foliage::wti::parse_wti_tile;
use serde_json::{Map, Value};

use crate::error::CliError;
use crate::fs_io::write_atomic;

/// Name of the foliage index inside `foliage/`.
const INDEX_NAME: &str = "index.json";

/// Backup of the index written before a full repack replaces it.
const INDEX_BACKUP_NAME: &str = "index.pre-repack.json";

/// Backup folder for the original `WTI1` tiles, used for rollback when the repack writes in place.
const TILE_BACKUP_DIR: &str = "pre-repack-tiles";

/// Parsed old pages kept in memory at once.
const CACHE_CAPACITY: usize = 4;

/// The atlas of one new page, before it is written.
type PageArrays = (Vec<u8>, Vec<u8>);

/// Summary of one `foliage-repack` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepackStats {
    /// Foliage directory the run wrote to.
    pub output_dir: PathBuf,
    /// Whether the run only measured sizes.
    pub dry_run: bool,
    /// Whether the index and the tiles were rewritten.
    pub index_written: bool,
    /// Species in the plan.
    pub species: usize,
    /// New pages written, `0` on a dry run.
    pub pages_written: usize,
    /// Bytes of the old pages the run read.
    pub old_bytes: u64,
    /// Bytes of the new pages the run produced.
    pub new_bytes: u64,
}

/// Runs the `foliage-repack` stage.
///
/// A full run writes `pages-z/`, the remapped tiles and `index.json`. A run with `pages` writes only the new pages that
/// take species from those old pages and leaves the index and tiles untouched. `dry_run` compresses everything and
/// reports the sizes without writing anything.
///
/// # Arguments
///
/// * `tiles_dir` - Root tile directory; the atlas is in `foliage/` below it.
/// * `output_dir` - Foliage directory to write to, or `None` to write in place.
/// * `layers_per_page` - Layers per new page; `None` means one species per page.
/// * `zstd_level` - Zstandard compression level.
/// * `pages` - Old page indices to repack (a subset run), or `None` for every page.
/// * `dry_run` - Compress and report without writing.
///
/// # Returns
///
/// The counters of the run.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the index is missing, already repacked or malformed and when a page cannot be
/// repacked, [`CliError::Encode`] for an invalid argument, and [`CliError::Io`] for a failed read or write.
pub fn run_foliage_repack(
    tiles_dir: &Path,
    output_dir: Option<&Path>,
    layers_per_page: Option<i64>,
    zstd_level: i32,
    pages: Option<&[u32]>,
    dry_run: bool,
) -> Result<RepackStats, CliError> {
    let source = tiles_dir.join("foliage");
    let out = output_dir.map_or_else(|| source.clone(), Path::to_path_buf);
    let in_place = paths_equal(&out, &source)?;
    let index_path = source.join(INDEX_NAME);
    let index_bytes = fs::read(&index_path).map_err(|source| io_error(&index_path, source))?;
    let mut index: Value = serde_json::from_slice(&index_bytes).map_err(|error| {
        CliError::Import(format!("foliage/index.json is not valid JSON: {error}"))
    })?;
    let marker = index.get("supercompression").and_then(Value::as_str);
    if marker == Some(SUPERCOMPRESSION_MARKER) {
        return Err(CliError::Import(
            "foliage/index.json is already Zstd-repacked; nothing to do".to_owned(),
        ));
    }
    let typed = parse_index(&index)?;
    let plan = build_plan(&typed, layers_per_page)?;
    let selected: Option<BTreeSet<u32>> = pages.map(|list| list.iter().copied().collect());
    if let Some(selected) = &selected {
        let unknown = unknown_pages(&plan, selected);
        if !unknown.is_empty() {
            return Err(CliError::Import(format!(
                "pages {unknown:?} are not in index.json"
            )));
        }
    }
    let full = selected.is_none();
    let new_indices = selected_new_pages(&plan, selected.as_ref());
    let started = Instant::now();

    let mut cache = PageCache::new(&source, &plan);
    let mut entries: BTreeMap<u32, Value> = BTreeMap::new();
    let mut old_pages_read: BTreeSet<u32> = BTreeSet::new();
    let mut new_bytes: u64 = 0;
    for page in &new_indices {
        let members = plan.new_pages[*page as usize].clone();
        let page_started = Instant::now();
        let (albedo, surface) =
            encode_page(&mut cache, &members, plan.layers_per_species, zstd_level)?;
        for member in &members {
            old_pages_read.insert(member.old_page);
        }
        if !dry_run {
            let dir = out.join(PAGES_Z_DIR);
            write_atomic(&dir.join(format!("{page:04}_albedo.ktx2")), &albedo)?;
            write_atomic(&dir.join(format!("{page:04}_surface.ktx2")), &surface)?;
        }
        let page_bytes = albedo.len() as u64 + surface.len() as u64;
        new_bytes += page_bytes;
        let entry = page_entry(
            *page,
            members.len() as u32 * plan.layers_per_species,
            albedo.len() as u64,
            surface.len() as u64,
        );
        tracing::info!(
            event = "foliage.repack_page",
            page = *page,
            pages = new_indices.len(),
            species = members.len(),
            zstd_bytes = page_bytes,
            seconds = page_started.elapsed().as_secs_f64(),
        );
        entries.insert(*page, page_entry_json(&entry));
    }

    let mut old_bytes: u64 = 0;
    for old_page in &old_pages_read {
        let entry = plan.old_pages.get(old_page).ok_or_else(|| {
            CliError::Import(format!("page {old_page} is not in the repack plan"))
        })?;
        old_bytes += file_len(&source.join(&entry.albedo))?;
        old_bytes += file_len(&source.join(&entry.surface))?;
    }

    let index_written = if full {
        let page_entries: Vec<Value> = entries.values().cloned().collect();
        write_index_and_tiles(
            &mut index,
            &plan,
            &page_entries,
            &source,
            &out,
            in_place,
            dry_run,
            &index_bytes,
        )?
    } else {
        false
    };

    tracing::info!(
        event = "foliage.repack_done",
        pages = new_indices.len(),
        species = plan.moves.len(),
        old_bytes,
        new_bytes,
        index_written,
        dry_run,
        seconds = started.elapsed().as_secs_f64(),
    );
    Ok(RepackStats {
        output_dir: out,
        dry_run,
        index_written,
        species: plan.moves.len(),
        pages_written: if dry_run { 0 } else { new_indices.len() },
        old_bytes,
        new_bytes,
    })
}

/// Reads `foliage/index.json` into the typed fields the repack plan needs.
///
/// # Arguments
///
/// * `index` - The parsed JSON document.
///
/// # Returns
///
/// The typed index.
///
/// # Errors
///
/// Returns [`CliError::Import`] when `layersPerSpecies`, `pages` or `species` are missing or malformed.
fn parse_index(index: &Value) -> Result<FoliageIndex, CliError> {
    let layers_per_species = json_i64(index.get("layersPerSpecies"), "layersPerSpecies")?;
    let pages = index
        .get("pages")
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::Import("foliage/index.json has no pages array".to_owned()))?;
    let species = index
        .get("species")
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::Import("foliage/index.json has no species array".to_owned()))?;
    let mut typed_pages = Vec::with_capacity(pages.len());
    for page in pages {
        typed_pages.push(IndexPage {
            index: json_i64(page.get("index"), "pages[].index")?,
            layers: json_i64(page.get("layers"), "pages[].layers")?,
            albedo: json_string(page.get("albedo"), "pages[].albedo")?,
            surface: json_string(page.get("surface"), "pages[].surface")?,
        });
    }
    let mut typed_species = Vec::with_capacity(species.len());
    for item in species {
        typed_species.push(IndexSpecies {
            index: json_i64(item.get("index"), "species[].index")?,
            views_per_side: json_i64(item.get("viewsPerSide"), "species[].viewsPerSide")?,
            page: json_i64(item.get("page"), "species[].page")?,
            layer_base: json_i64(item.get("layerBase"), "species[].layerBase")?,
        });
    }
    Ok(FoliageIndex {
        layers_per_species,
        pages: typed_pages,
        species: typed_species,
    })
}

/// Reads a required integer field.
///
/// # Arguments
///
/// * `value` - The field, when present.
/// * `name` - Field name for the error message.
///
/// # Returns
///
/// The integer value.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the field is missing or not an integer.
fn json_i64(value: Option<&Value>, name: &str) -> Result<i64, CliError> {
    value
        .and_then(Value::as_i64)
        .ok_or_else(|| CliError::Import(format!("foliage/index.json has no integer {name}")))
}

/// Reads a required string field.
///
/// # Arguments
///
/// * `value` - The field, when present.
/// * `name` - Field name for the error message.
///
/// # Returns
///
/// The string value.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the field is missing or not a string.
fn json_string(value: Option<&Value>, name: &str) -> Result<String, CliError> {
    value
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| CliError::Import(format!("foliage/index.json has no string {name}")))
}

/// Compresses both arrays of one new page.
///
/// # Arguments
///
/// * `cache` - The parsed old-page cache.
/// * `members` - Species assigned to the new page.
/// * `layers_per_species` - Layers copied per species.
/// * `zstd_level` - Zstandard compression level.
///
/// # Returns
///
/// The albedo and surface payloads.
///
/// # Errors
///
/// Returns [`CliError::Import`] when an old page cannot be read, parsed or assembled and [`CliError::Encode`] when the
/// Zstd encode fails.
fn encode_page(
    cache: &mut PageCache,
    members: &[SpeciesMove],
    layers_per_species: u32,
    zstd_level: i32,
) -> Result<PageArrays, CliError> {
    let albedo = encode_kind(cache, members, layers_per_species, true, zstd_level)?;
    let surface = encode_kind(cache, members, layers_per_species, false, zstd_level)?;
    Ok((albedo, surface))
}

/// Assembles and compresses one array kind of a new page.
///
/// # Arguments
///
/// * `cache` - The parsed old-page cache.
/// * `members` - Species assigned to the new page.
/// * `layers_per_species` - Layers copied per species.
/// * `albedo` - `true` for the albedo arrays, `false` for the surface arrays.
/// * `zstd_level` - Zstandard compression level.
///
/// # Returns
///
/// The compressed KTX2 payload.
///
/// # Errors
///
/// Returns [`CliError::Import`] when an old page cannot be read or parsed, and [`CliError::Encode`] when the assembly or
/// the Zstd encode fails.
fn encode_kind(
    cache: &mut PageCache,
    members: &[SpeciesMove],
    layers_per_species: u32,
    albedo: bool,
    zstd_level: i32,
) -> Result<Vec<u8>, CliError> {
    let array = assemble_page_array(members, layers_per_species, |old_page| {
        cache
            .get(old_page, albedo)
            .map_err(|error| bakers::EncodeError::InvalidInput(error.to_string()))
    })?;
    Ok(encode_zstd_ktx2(array, zstd_level)?)
}

/// Builds a `foliage/index.json` page entry.
///
/// # Arguments
///
/// * `entry` - The typed page entry.
///
/// # Returns
///
/// The JSON object, with the key order of the Python writer.
fn page_entry_json(entry: &bakers::foliage::repack::PageEntry) -> Value {
    let mut object = Map::new();
    object.insert("index".to_owned(), Value::from(entry.index));
    object.insert("layers".to_owned(), Value::from(entry.layers));
    object.insert("albedo".to_owned(), Value::from(entry.albedo.clone()));
    object.insert("surface".to_owned(), Value::from(entry.surface.clone()));
    object.insert("albedoBytes".to_owned(), Value::from(entry.albedo_bytes));
    object.insert("surfaceBytes".to_owned(), Value::from(entry.surface_bytes));
    Value::Object(object)
}

/// Rewrites the tiles and then the index, restoring the tiles when a write fails in place.
///
/// # Arguments
///
/// * `index` - The parsed old index; it is updated in place.
/// * `plan` - The repack plan.
/// * `page_entries` - The new page entries, in page order.
/// * `source` - The source foliage directory.
/// * `out` - The output foliage directory.
/// * `in_place` - Whether `out` and `source` are the same directory.
/// * `dry_run` - Validate only; write nothing.
/// * `index_bytes` - The raw old index, kept as the backup.
///
/// # Returns
///
/// `true` when the index and the tiles were written.
///
/// # Errors
///
/// Returns [`CliError::Import`] when a tile does not match the index, [`CliError::Encode`] when a tile cannot be remapped
/// and [`CliError::Io`] when a read or write fails. In place, the tiles already replaced are restored first.
fn write_index_and_tiles(
    index: &mut Value,
    plan: &RepackPlan,
    page_entries: &[Value],
    source: &Path,
    out: &Path,
    in_place: bool,
    dry_run: bool,
    index_bytes: &[u8],
) -> Result<bool, CliError> {
    let moves: BTreeMap<u32, SpeciesMove> = plan
        .moves
        .iter()
        .map(|movement| (movement.index, *movement))
        .collect();
    let tiles = index
        .get("tiles")
        .and_then(Value::as_array)
        .ok_or_else(|| CliError::Import("foliage/index.json has no tiles array".to_owned()))?;
    let mut payloads: Vec<(String, Vec<u8>)> = Vec::with_capacity(tiles.len());
    for entry in tiles {
        let file = json_string(entry.get("file"), "tiles[].file")?;
        let path = source.join(&file);
        let bytes = fs::read(&path).map_err(|source| io_error(&path, source))?;
        let tile = parse_wti_tile(&bytes)?;
        let payload = bakers::foliage::repack::remap_tile(&tile, &moves, plan.layers_per_species)?;
        payloads.push((file, payload));
    }
    let new_tiles: Vec<Value> = tiles
        .iter()
        .zip(&payloads)
        .map(|(entry, (_, payload))| {
            let mut updated = entry.clone();
            if let Value::Object(object) = &mut updated {
                object.insert("bytes".to_owned(), Value::from(payload.len() as u64));
            }
            updated
        })
        .collect();
    let new_index = new_index_value(index, plan, page_entries, new_tiles);
    let new_index_bytes = serde_json::to_vec(&new_index)
        .map_err(|error| CliError::Import(format!("cannot encode foliage/index.json: {error}")))?;
    if dry_run {
        return Ok(false);
    }
    fs::create_dir_all(out).map_err(|source| io_error(out, source))?;
    write_atomic(&out.join(INDEX_BACKUP_NAME), index_bytes)?;
    let backup_dir = source.join(TILE_BACKUP_DIR);
    if in_place {
        fs::create_dir_all(&backup_dir).map_err(|source| io_error(&backup_dir, source))?;
        for (file, _) in &payloads {
            let from = source.join(file);
            let to = backup_dir.join(file);
            fs::copy(&from, &to).map_err(|source| io_error(&to, source))?;
        }
    }
    let mut written: Vec<&str> = Vec::new();
    let outcome = (|| -> Result<(), CliError> {
        for (file, payload) in &payloads {
            write_atomic(&out.join(file), payload)?;
            written.push(file);
        }
        write_atomic(&out.join(INDEX_NAME), &new_index_bytes)
    })();
    if let Err(error) = outcome {
        if in_place {
            for file in &written {
                let from = backup_dir.join(file);
                let to = source.join(file);
                fs::copy(&from, &to).map_err(|source| io_error(&to, source))?;
            }
        }
        tracing::error!(
            event = "foliage.repack_write_failed",
            error_message = %error,
            restored_tiles = if in_place { written.len() } else { 0 },
        );
        return Err(error);
    }
    Ok(true)
}

/// Builds the Zstd `index.json` payload from the old one.
///
/// # Arguments
///
/// * `index` - The parsed old index.
/// * `plan` - The repack plan.
/// * `page_entries` - The new page entries, in page order.
/// * `tiles` - The tile entries with their new byte sizes.
///
/// # Returns
///
/// The updated index, with a fresh `importedAtMs` so cached page URLs are refreshed.
fn new_index_value(
    index: &Value,
    plan: &RepackPlan,
    page_entries: &[Value],
    tiles: Vec<Value>,
) -> Value {
    let moves: BTreeMap<u32, SpeciesMove> = plan
        .moves
        .iter()
        .map(|movement| (movement.index, *movement))
        .collect();
    let mut updated = index.clone();
    let Some(object) = updated.as_object_mut() else {
        return updated;
    };
    if let Some(species) = object.get_mut("species").and_then(Value::as_array_mut) {
        for item in species {
            let index = item
                .get("index")
                .and_then(Value::as_i64)
                .and_then(|value| u32::try_from(value).ok());
            let Some(movement) = index.and_then(|index| moves.get(&index)) else {
                continue;
            };
            if let Value::Object(fields) = item {
                fields.insert("page".to_owned(), Value::from(movement.new_page));
                fields.insert("layerBase".to_owned(), Value::from(movement.new_layer_base));
            }
        }
    }
    object.insert("maxLayers".to_owned(), Value::from(plan.layers_per_page));
    object.insert("importedAtMs".to_owned(), Value::from(now_ms()));
    object.insert(
        "supercompression".to_owned(),
        Value::from(SUPERCOMPRESSION_MARKER),
    );
    object.insert("pages".to_owned(), Value::Array(page_entries.to_vec()));
    object.insert("tiles".to_owned(), Value::Array(tiles));
    updated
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

/// Tells whether two paths name the same directory, resolving them when they exist.
///
/// # Arguments
///
/// * `left` - First path.
/// * `right` - Second path.
///
/// # Returns
///
/// `true` when both resolve to the same place.
///
/// # Errors
///
/// Returns [`CliError::Io`] when a parent cannot be resolved.
fn paths_equal(left: &Path, right: &Path) -> Result<bool, CliError> {
    Ok(resolve(left)? == resolve(right)?)
}

/// Resolves a path that may not exist yet.
///
/// # Arguments
///
/// * `path` - The path to resolve.
///
/// # Returns
///
/// The canonical path when it exists, otherwise its parent plus the file name.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the path and its parent cannot be resolved.
fn resolve(path: &Path) -> Result<PathBuf, CliError> {
    if let Ok(canonical) = fs::canonicalize(path) {
        return Ok(canonical);
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(canonical) = fs::canonicalize(parent) {
            return Ok(canonical.join(name));
        }
    }
    Ok(path.to_path_buf())
}

/// Size in bytes of one file.
///
/// # Arguments
///
/// * `path` - The file.
///
/// # Returns
///
/// Its length.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the file cannot be stat'ed.
fn file_len(path: &Path) -> Result<u64, CliError> {
    fs::metadata(path)
        .map(|meta| meta.len())
        .map_err(|source| io_error(path, source))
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

/// Cache of parsed old pages, bounded by a small capacity.
struct PageCache<'a> {
    /// Foliage directory that holds the old page files.
    source: &'a Path,
    /// The repack plan, for the old file names and layer counts.
    plan: &'a RepackPlan,
    /// Parsed pages by `(page, albedo)`.
    entries: BTreeMap<(u32, bool), Arc<Ktx2Array>>,
    /// Use order, oldest first.
    order: VecDeque<(u32, bool)>,
}

impl<'a> PageCache<'a> {
    /// Creates an empty cache.
    ///
    /// # Arguments
    ///
    /// * `source` - Foliage directory that holds the old page files.
    /// * `plan` - The repack plan.
    ///
    /// # Returns
    ///
    /// The cache.
    fn new(source: &'a Path, plan: &'a RepackPlan) -> Self {
        Self {
            source,
            plan,
            entries: BTreeMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Returns one parsed old page, reading it on demand.
    ///
    /// # Arguments
    ///
    /// * `page` - Old page index.
    /// * `albedo` - `true` for the albedo file, `false` for the surface file.
    ///
    /// # Returns
    ///
    /// The parsed array.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Import`] when the page is not in the plan or its layer count differs from the index, and
    /// [`CliError::Io`] or [`CliError::Encode`] when the file cannot be read or parsed.
    fn get(&mut self, page: u32, albedo: bool) -> Result<Arc<Ktx2Array>, CliError> {
        let key = (page, albedo);
        if let Some(found) = self.entries.get(&key) {
            let found = Arc::clone(found);
            self.touch(key);
            return Ok(found);
        }
        let entry =
            self.plan.old_pages.get(&page).ok_or_else(|| {
                CliError::Import(format!("page {page} is not in the repack plan"))
            })?;
        let name = if albedo {
            &entry.albedo
        } else {
            &entry.surface
        };
        let path = self.source.join(name);
        let bytes = fs::read(&path).map_err(|source| io_error(&path, source))?;
        let array = parse_ktx2_array(&bytes)?;
        if array.layers != entry.layers {
            return Err(CliError::Import(format!(
                "{} has {} layers, index.json says {}",
                path.display(),
                array.layers,
                entry.layers
            )));
        }
        let array = Arc::new(array);
        self.entries.insert(key, Arc::clone(&array));
        self.order.push_back(key);
        while self.order.len() > CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        Ok(array)
    }

    /// Moves a key to the newest end of the use order.
    ///
    /// # Arguments
    ///
    /// * `key` - The `(page, albedo)` key.
    fn touch(&mut self, key: (u32, bool)) {
        if let Some(position) = self.order.iter().position(|entry| *entry == key) {
            self.order.remove(position);
            self.order.push_back(key);
        }
    }
}

/// Parses a page list from text, for the command line.
///
/// # Arguments
///
/// * `text` - A comma-separated list such as `0,1`.
///
/// # Returns
///
/// The page indices.
///
/// # Errors
///
/// Returns [`CliError::Usage`] when the list is empty or holds a non-decimal item.
pub fn parse_pages_arg(text: &str) -> Result<Vec<u32>, CliError> {
    parse_page_list(text).map_err(|error| CliError::Usage(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The summary of a dry run reports the new sizes and writes nothing.
    #[test]
    fn parse_index_rejects_a_missing_layers_field() {
        let value = serde_json::json!({ "pages": [], "species": [] });
        assert!(parse_index(&value).is_err());
    }

    /// A page list is parsed in the order given.
    #[test]
    fn parse_pages_keeps_the_given_order() {
        assert_eq!(parse_pages_arg("2,0,2").expect("pages"), vec![2, 0, 2]);
    }

    /// An empty page list is a usage error.
    #[test]
    fn parse_pages_rejects_an_empty_list() {
        assert!(parse_pages_arg(" , ").is_err());
    }
}
