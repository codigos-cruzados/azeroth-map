//! Pure planning of the foliage import: port of the pure parts of `importer/src/wowmap_import/foliage_import.py`.
//!
//! Holds the classifier constants and [`is_foliage_path`], the species collection rules ([`collect_species`]) over
//! placements the CLI has already read, the atlas page assignment ([`assign_species_pages`]) and the per-ADT `WTI1` tile
//! planning ([`build_instance_tiles`]). The CASC and listfile reads, the M2 parsing, the species cache file and the tile
//! writes stay in the `cli` crate, which implements [`SpeciesSource`] and fills [`PlacedInstance`].

use std::collections::{BTreeMap, BTreeSet};

use wowread::wmo::ADT_SIZE_YARDS;

use crate::error::EncodeError;
use crate::foliage::wti::{
    BAKE_VERSION, FoliageTile, TileDrawGroup, TileSpecies, TreeInstance, radians_to_yaw,
    species_hash,
};

/// Octahedral views per side for the base impostor atlas (`DEFAULT_VIEWS_PER_SIDE`).
pub const DEFAULT_VIEWS_PER_SIDE: u8 = 8;

/// Tile size in pixels for the base impostor atlas (`DEFAULT_TILE_SIZE`).
pub const DEFAULT_TILE_SIZE: u32 = 128;

/// `log2` of [`DEFAULT_TILE_SIZE`] (`int(math.log2(DEFAULT_TILE_SIZE))` in the Python importer).
pub const DEFAULT_TILE_SIZE_LOG2: u8 = DEFAULT_TILE_SIZE.trailing_zeros() as u8;

/// Bump when the classifier or the sanity thresholds change; it invalidates the species cache (`SPECIES_CACHE_VERSION`).
pub const SPECIES_CACHE_VERSION: u32 = 1;

/// Maximum layers in one `TEXTURE_2D_ARRAY` page (`DEFAULT_MAX_LAYERS`).
pub const DEFAULT_MAX_LAYERS: u32 = 2048;

/// Minimum M2 extent in yards for a bakeable foliage species (`MIN_EXTENT_YARDS`).
pub const MIN_EXTENT_YARDS: f64 = 4.0;

/// Minimum triangle count for a bakeable foliage species (`MIN_TRIANGLES`).
pub const MIN_TRIANGLES: u32 = 40;

/// Maximum triangle count for a bakeable foliage species (`MAX_TRIANGLES`).
pub const MAX_TRIANGLES: u32 = 12_000;

/// Path fragments that identify vegetation (`FOLIAGE_PATH_KEYWORDS`), in the Python order.
pub const FOLIAGE_PATH_KEYWORDS: &[&str] = &[
    "tree", "bush", "shrub", "fern", "leaves", "leaf", "canopy", "pine", "oak", "palm", "willow",
    "vine", "hedge", "topiary", "cactus", "bamboo",
];

/// Path fragments that identify props even when their textures use alpha (`NON_FOLIAGE_PATH_KEYWORDS`), in the Python
/// order. A match here wins over [`FOLIAGE_PATH_KEYWORDS`].
pub const NON_FOLIAGE_PATH_KEYWORDS: &[&str] = &[
    "lamp",
    "light",
    "banner",
    "flag",
    "sign",
    "crate",
    "barrel",
    "fence",
    "post",
    "chain",
    "rope",
    "wheel",
    "cart",
    "tent",
    "rug",
    "curtain",
    "torch",
    "brazier",
    "candle",
    "window",
    "door",
    "gate",
    "bridge",
    "stump",
    "fallenlog",
    "reed",
    "cattail",
    "grass",
    "flower",
    "mushroom",
];

/// Cached per-model metadata of an accepted species (the `dict` of the Python species cache).
#[derive(Debug, Clone, PartialEq)]
pub struct CachedSpecies {
    /// Normalised client path of the M2.
    pub path: String,
    /// Triangle count of the selected LOD.
    pub triangles: u32,
    /// Maximum M2 extent in yards.
    pub extent: f64,
    /// Alpha texture `FileDataIDs` that were readable.
    pub textures: Vec<u32>,
}

/// Per-FileDataID census cache. `None` marks a model that was rejected.
pub type SpeciesCache = BTreeMap<u32, Option<CachedSpecies>>;

/// The facts about one M2 model that the collection rules need, as read from the client.
#[derive(Debug, Clone, PartialEq)]
pub struct M2Asset {
    /// Alpha texture `FileDataIDs` the model declares.
    pub alpha_texture_fdids: Vec<u32>,
    /// Maximum extent of the raw model in yards.
    pub raw_extent: f64,
    /// Triangle count of the raw model.
    pub raw_triangles: u32,
}

/// A deduplicated bakeable species before its atlas page is assigned (the Python `FoliageSpecies` with `index`, `page`
/// and `layer_base` still unset).
#[derive(Debug, Clone, PartialEq)]
pub struct SpeciesCandidate {
    /// M2 `FileDataID`.
    pub fdid: u32,
    /// Normalised client path, or an empty string when the listfile has no path.
    pub path: String,
    /// Stable 32-bit species hash, see [`species_hash`].
    pub hash: u32,
    /// Octahedral views per side.
    pub views_per_side: u8,
    /// `log2` of the tile size in pixels.
    pub tile_size_log2: u8,
    /// Triangle count of the selected M2 LOD.
    pub triangles: u32,
    /// Maximum M2 extent in yards.
    pub extent: f64,
    /// Alpha texture `FileDataIDs` that are locally readable.
    pub texture_fdids: Vec<u32>,
    /// `(height, radius, center_z, half_extent)` in yards once the species is baked, otherwise `None`.
    pub bounds: Option<(f64, f64, f64, f64)>,
}

/// A species with its global index and atlas page (the Python `FoliageSpecies` after [`assign_species_pages`]).
#[derive(Debug, Clone, PartialEq)]
pub struct FoliageSpecies {
    /// M2 `FileDataID`.
    pub fdid: u32,
    /// Normalised client path, or an empty string when the listfile has no path.
    pub path: String,
    /// Global species index stored in instances.
    pub index: u32,
    /// Stable 32-bit species hash.
    pub hash: u32,
    /// Atlas page index.
    pub page: u32,
    /// First layer of this species inside the page.
    pub layer_base: u32,
    /// Octahedral views per side.
    pub views_per_side: u8,
    /// `log2` of the tile size in pixels.
    pub tile_size_log2: u8,
    /// Triangle count of the selected M2 LOD.
    pub triangles: u32,
    /// Maximum M2 extent in yards.
    pub extent: f64,
    /// Alpha texture `FileDataIDs` that are locally readable.
    pub texture_fdids: Vec<u32>,
    /// `(height, radius, center_z, half_extent)` in yards once the species is baked, otherwise `None`.
    pub bounds: Option<(f64, f64, f64, f64)>,
}

/// One M2 placement after the CLI has read it and resolved its `FileDataID`.
///
/// `adt_x`, `adt_y` and `z_yards` are the output of `mddf_to_world_coords` for the entry's own origin, as `f32`.
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedInstance {
    /// Resolved M2 `FileDataID`, or `None` when it cannot be resolved.
    pub fdid: Option<u32>,
    /// World column of the placement's map ADT `(0, 0)` (`Placement.world_x`).
    pub world_x: i64,
    /// World row of the placement's map ADT `(0, 0)` (`Placement.world_y`).
    pub world_y: i64,
    /// Minimum terrain altitude in yards (`Placement.min_terrain_z`), when set.
    pub min_terrain_z: Option<f64>,
    /// Fractional map-local ADT x of the instance, `float32` as the importer computes it.
    pub adt_x: f32,
    /// Fractional map-local ADT y of the instance, `float32`.
    pub adt_y: f32,
    /// Terrain elevation of the instance in yards, `float32`.
    pub z_yards: f32,
    /// Rotation around the Y axis in degrees (`MddfEntry.rotation_deg[1]`).
    pub rotation_y_deg: f64,
    /// Uniform scale (`MddfEntry.scale`).
    pub scale: f64,
    /// Globally unique placement identifier (`MddfEntry.unique_id`).
    pub unique_id: u32,
}

/// Source of the facts [`collect_species`] needs. The CLI implements it over the listfile and the CASC storage.
pub trait SpeciesSource {
    /// One placement as the scan holds it.
    type Entry;

    /// Resolves the M2 `FileDataID` of a placement, falling back to the species listfile for name-only entries.
    ///
    /// Implementations use [`resolve_fdid`] with the placement's `MDDF` fields.
    ///
    /// # Arguments
    ///
    /// * `entry` - The placement.
    ///
    /// # Returns
    ///
    /// The positive `FileDataID`, or `None` when it cannot be resolved.
    fn resolve_fdid(&self, entry: &Self::Entry) -> Option<u32>;

    /// Returns the client path of a model: the listfile path of `fdid`, else the placement's own name, else an empty
    /// string. The Python form is `paths.get(fdid) or entry.name_path or ""`.
    ///
    /// # Arguments
    ///
    /// * `entry` - The placement.
    /// * `fdid` - The resolved `FileDataID`.
    ///
    /// # Returns
    ///
    /// The path, possibly empty.
    fn path_of(&self, entry: &Self::Entry, fdid: u32) -> String;

    /// Reads the M2 facts of a placement's model.
    ///
    /// # Arguments
    ///
    /// * `entry` - The placement.
    ///
    /// # Returns
    ///
    /// The facts, or `None` when the model cannot be read.
    fn load_asset(&mut self, entry: &Self::Entry) -> Option<M2Asset>;

    /// Lists the alpha textures of a model that are locally readable.
    ///
    /// # Arguments
    ///
    /// * `entry` - The placement.
    /// * `asset` - The facts returned by [`SpeciesSource::load_asset`].
    ///
    /// # Returns
    ///
    /// The readable texture `FileDataIDs`, possibly empty.
    fn alpha_textures(&mut self, entry: &Self::Entry, asset: &M2Asset) -> Vec<u32>;
}

/// Resolves a placement to a positive M2 `FileDataID` (the pure part of `_resolve_fdid`).
///
/// The `MDDF` `FileDataID` is used when present. Otherwise the placement's name is looked up through `fdid_of_name`, which
/// is the listfile in the CLI.
///
/// # Arguments
///
/// * `file_data_id` - The `MDDF` `FileDataID`, when the entry stores one.
/// * `name_path` - The placement's own model name, when it stores one.
/// * `fdid_of_name` - Looks a name up in the listfile.
///
/// # Returns
///
/// The positive `FileDataID` that fits in `u32`, or `None`.
pub fn resolve_fdid(
    file_data_id: Option<i64>,
    name_path: Option<&str>,
    fdid_of_name: impl FnOnce(&str) -> Option<i64>,
) -> Option<u32> {
    let fdid = match file_data_id {
        Some(value) => Some(value),
        None => name_path.and_then(fdid_of_name),
    };
    fdid.filter(|value| *value > 0)
        .and_then(|value| u32::try_from(value).ok())
}

/// Tells whether a model path looks like vegetation rather than a prop (`is_foliage_path`).
///
/// Alpha textures are common on lamps, banners and fences, so a path keyword filter runs before the M2 is parsed. The
/// negative list wins over the positive list. Backslashes are read as forward slashes.
///
/// # Arguments
///
/// * `path` - Normalised client path.
///
/// # Returns
///
/// `true` for trees, bushes, ferns, leaves, palms and similar vegetation.
#[must_use]
pub fn is_foliage_path(path: &str) -> bool {
    let lowered = path.to_lowercase().replace('\\', "/");
    if lowered.is_empty() {
        return false;
    }
    if NON_FOLIAGE_PATH_KEYWORDS
        .iter()
        .any(|keyword| lowered.contains(*keyword))
    {
        return false;
    }
    FOLIAGE_PATH_KEYWORDS
        .iter()
        .any(|keyword| lowered.contains(*keyword))
}

/// Finds and deduplicates the bakeable foliage species across the scanned placements (`collect_species`).
///
/// A species is bakeable when it passes the path classifier, has alpha textures, has sane geometry (extent and triangle
/// count within [`MIN_EXTENT_YARDS`] and [`MIN_TRIANGLES`]..=[`MAX_TRIANGLES`]), and has at least one locally readable
/// alpha texture. Each `FileDataID` is visited once; the first placement that names it decides. Accepted and rejected models
/// are written to `cache_out` when given. A cached entry skips the M2 read.
///
/// # Arguments
///
/// * `source` - Reads the placements, the listfile and the M2 models.
/// * `entries` - Every placement of the scanned maps, in scan order.
/// * `cache` - Metadata from a previous census; `None` disables the cache.
/// * `cache_out` - Receives the metadata (or `None`) of every model read this run.
/// * `limit` - Stop after this many bakeable species, for spikes and tests.
///
/// # Returns
///
/// The deduplicated candidates sorted by `FileDataID`, without page assignment.
pub fn collect_species<S: SpeciesSource>(
    source: &mut S,
    entries: &[S::Entry],
    cache: Option<&SpeciesCache>,
    mut cache_out: Option<&mut SpeciesCache>,
    limit: Option<usize>,
) -> Vec<SpeciesCandidate> {
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    let mut rejected: BTreeSet<u32> = BTreeSet::new();
    let mut found: Vec<SpeciesCandidate> = Vec::new();
    'entries: for entry in entries {
        let Some(fdid) = source.resolve_fdid(entry) else {
            continue;
        };
        if seen.contains(&fdid) || rejected.contains(&fdid) {
            continue;
        }
        seen.insert(fdid);
        let path = source.path_of(entry, fdid);
        if !is_foliage_path(&path) {
            rejected.insert(fdid);
            record_rejection(cache_out.as_deref_mut(), fdid);
            continue;
        }
        match cache.and_then(|known| known.get(&fdid)) {
            Some(None) => {
                rejected.insert(fdid);
                continue;
            }
            Some(Some(data)) => {
                found.push(candidate(
                    fdid,
                    data.path.clone(),
                    data.triangles,
                    data.extent,
                    data.textures.clone(),
                ));
                if limit.is_some_and(|max| found.len() >= max) {
                    break 'entries;
                }
                continue;
            }
            None => {}
        }
        let Some(asset) = source.load_asset(entry) else {
            rejected.insert(fdid);
            record_rejection(cache_out.as_deref_mut(), fdid);
            continue;
        };
        if asset.alpha_texture_fdids.is_empty() {
            rejected.insert(fdid);
            record_rejection(cache_out.as_deref_mut(), fdid);
            continue;
        }
        if asset.raw_extent < MIN_EXTENT_YARDS
            || !(MIN_TRIANGLES..=MAX_TRIANGLES).contains(&asset.raw_triangles)
        {
            rejected.insert(fdid);
            record_rejection(cache_out.as_deref_mut(), fdid);
            continue;
        }
        let textures = source.alpha_textures(entry, &asset);
        if textures.is_empty() {
            rejected.insert(fdid);
            record_rejection(cache_out.as_deref_mut(), fdid);
            continue;
        }
        if let Some(out) = cache_out.as_deref_mut() {
            out.insert(
                fdid,
                Some(CachedSpecies {
                    path: path.clone(),
                    triangles: asset.raw_triangles,
                    extent: asset.raw_extent,
                    textures: textures.clone(),
                }),
            );
        }
        found.push(candidate(
            fdid,
            path,
            asset.raw_triangles,
            asset.raw_extent,
            textures,
        ));
        if limit.is_some_and(|max| found.len() >= max) {
            break 'entries;
        }
    }
    found.sort_by_key(|species| species.fdid);
    found
}

/// Records a rejected model in the cache output, when one is requested.
///
/// # Arguments
///
/// * `cache_out` - The cache output, if any.
/// * `fdid` - The rejected `FileDataID`.
fn record_rejection(cache_out: Option<&mut SpeciesCache>, fdid: u32) {
    if let Some(out) = cache_out {
        out.insert(fdid, None);
    }
}

/// Builds an unassigned species candidate with the default atlas settings.
///
/// # Arguments
///
/// * `fdid` - M2 `FileDataID`.
/// * `path` - Client path, used to derive the species hash.
/// * `triangles` - Triangle count of the selected LOD.
/// * `extent` - Maximum extent in yards.
/// * `texture_fdids` - Readable alpha texture `FileDataIDs`.
///
/// # Returns
///
/// The candidate with `hash = species_hash(fdid, path, 0, BAKE_VERSION)`.
fn candidate(
    fdid: u32,
    path: String,
    triangles: u32,
    extent: f64,
    texture_fdids: Vec<u32>,
) -> SpeciesCandidate {
    SpeciesCandidate {
        fdid,
        hash: species_hash(fdid, &path, 0, BAKE_VERSION),
        path,
        views_per_side: DEFAULT_VIEWS_PER_SIDE,
        tile_size_log2: DEFAULT_TILE_SIZE_LOG2,
        triangles,
        extent,
        texture_fdids,
        bounds: None,
    }
}

/// Assigns global indices, atlas pages and layer bases to species (`assign_species_pages`).
///
/// Species fill a page in order until the next one would exceed `max_layers`, then the next page starts.
///
/// # Arguments
///
/// * `species` - Deduplicated candidates in `FileDataID` order.
/// * `max_layers` - Maximum layers per atlas page.
///
/// # Returns
///
/// The species with `index`, `page` and `layer_base` set, in input order.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when a species needs more layers than a page holds, or the species count does not
/// fit in `u32`.
pub fn assign_species_pages(
    species: &[SpeciesCandidate],
    max_layers: u32,
) -> Result<Vec<FoliageSpecies>, EncodeError> {
    let mut assigned = Vec::with_capacity(species.len());
    let mut page: u32 = 0;
    let mut page_layers: u32 = 0;
    for (index, item) in species.iter().enumerate() {
        let views = u32::from(item.views_per_side);
        let layers = views * views;
        if layers > max_layers {
            return Err(EncodeError::InvalidInput(format!(
                "species {} needs {layers} layers, page max is {max_layers}",
                item.fdid
            )));
        }
        if page_layers + layers > max_layers {
            page += 1;
            page_layers = 0;
        }
        assigned.push(FoliageSpecies {
            fdid: item.fdid,
            path: item.path.clone(),
            index: u32::try_from(index).map_err(|_| {
                EncodeError::InvalidInput("too many species for a global index".to_owned())
            })?,
            hash: item.hash,
            page,
            layer_base: page_layers,
            views_per_side: item.views_per_side,
            tile_size_log2: item.tile_size_log2,
            triangles: item.triangles,
            extent: item.extent,
            texture_fdids: item.texture_fdids.clone(),
            bounds: item.bounds,
        });
        page_layers += layers;
    }
    Ok(assigned)
}

/// Computes the world cell, the float64 centre and the RTC instance of one placement (`_world_cell`).
///
/// The instance species and seed flags are set by the caller, except the seed, which comes from the unique id.
///
/// # Arguments
///
/// * `placement` - The placement.
///
/// # Returns
///
/// `(wx, wy, centre, instance)`: the world ADT cell, the cell centre in yards and the instance with `species` 0.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when the world position is not finite or the cell does not fit in `i32`, or the
/// yaw cannot be encoded.
fn world_cell(
    placement: &PlacedInstance,
) -> Result<(i32, i32, (f64, f64, f64), TreeInstance), EncodeError> {
    let world_x = f64::from(placement.adt_x) + placement.world_x as f64;
    let world_y = f64::from(placement.adt_y) + placement.world_y as f64;
    if !world_x.is_finite() || !world_y.is_finite() {
        return Err(EncodeError::InvalidInput(
            "a placement has a non-finite world position".to_owned(),
        ));
    }
    let wx = i32::try_from(world_x.floor() as i64).map_err(|_| {
        EncodeError::InvalidInput("a placement falls outside the world grid".to_owned())
    })?;
    let wy = i32::try_from(world_y.floor() as i64).map_err(|_| {
        EncodeError::InvalidInput("a placement falls outside the world grid".to_owned())
    })?;
    let centre = (
        (f64::from(wx) + 0.5) * ADT_SIZE_YARDS,
        (f64::from(wy) + 0.5) * ADT_SIZE_YARDS,
        0.0,
    );
    let z_offset = placement.min_terrain_z.unwrap_or(0.0);
    let mut pos_z = f64::from(placement.z_yards) - z_offset;
    if pos_z < 0.0 {
        pos_z = 0.0;
    }
    let yaw = radians_to_yaw(placement.rotation_y_deg.rem_euclid(360.0).to_radians())?;
    let instance = TreeInstance {
        rtc_x: world_x * ADT_SIZE_YARDS - centre.0,
        rtc_y: world_y * ADT_SIZE_YARDS - centre.1,
        rtc_z: pos_z,
        yaw,
        species: 0,
        scale: placement.scale,
        seed: (placement.unique_id & 0xFFFF) as u16,
        flags: 1,
        lod_bias: 0,
        reserved: 0,
    };
    Ok((wx, wy, centre, instance))
}

/// Builds one draw group, checking that its fields fit the `WTI1` record.
///
/// # Arguments
///
/// * `page` - Atlas page of the run.
/// * `first` - Index of the first instance of the run.
/// * `count` - Number of instances in the run.
///
/// # Returns
///
/// The draw group.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when a field does not fit its width.
fn draw_group(page: u32, first: usize, count: usize) -> Result<TileDrawGroup, EncodeError> {
    Ok(TileDrawGroup {
        page: u16::try_from(page)
            .map_err(|_| EncodeError::InvalidInput(format!("page {page} does not fit a tile")))?,
        first_instance: u32::try_from(first)
            .map_err(|_| EncodeError::InvalidInput("too many instances in a tile".to_owned()))?,
        instance_count: u32::try_from(count)
            .map_err(|_| EncodeError::InvalidInput("too many instances in a tile".to_owned()))?,
        reserved: 0,
    })
}

/// Plans one `WTI1` tile per world ADT from the scanned placements (`build_instance_tiles`).
///
/// Placements without a species are skipped. Each tile lists its species in index order and sorts its instances by
/// `(page, species, seed)`, then groups consecutive instances that share a page.
///
/// # Arguments
///
/// * `placements` - Every placement of the scanned maps, in scan order.
/// * `species_by_fdid` - Assigned species keyed by `FileDataID`.
///
/// # Returns
///
/// The tiles keyed by world ADT `(wx, wy)`, in the order each ADT was first seen (the Python dict order).
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when a position falls outside the world grid, a value does not fit its
/// `WTI1` field, or a yaw cannot be encoded.
pub fn build_instance_tiles(
    placements: &[PlacedInstance],
    species_by_fdid: &BTreeMap<u32, FoliageSpecies>,
) -> Result<Vec<((i32, i32), FoliageTile)>, EncodeError> {
    let mut by_index: BTreeMap<u32, &FoliageSpecies> = BTreeMap::new();
    for species in species_by_fdid.values() {
        by_index.insert(species.index, species);
    }
    let mut order: Vec<(i32, i32)> = Vec::new();
    let mut raw: BTreeMap<(i32, i32), Vec<(u32, TreeInstance)>> = BTreeMap::new();
    let mut centres: BTreeMap<(i32, i32), (f64, f64, f64)> = BTreeMap::new();
    for placement in placements {
        let Some(fdid) = placement.fdid else {
            continue;
        };
        let Some(species) = species_by_fdid.get(&fdid) else {
            continue;
        };
        let (wx, wy, centre, mut instance) = world_cell(placement)?;
        instance.species = u16::try_from(species.index).map_err(|_| {
            EncodeError::InvalidInput(format!(
                "species index {} does not fit a tile",
                species.index
            ))
        })?;
        let key = (wx, wy);
        if !raw.contains_key(&key) {
            order.push(key);
        }
        raw.entry(key).or_default().push((species.page, instance));
        centres.insert(key, centre);
    }

    let mut tiles = Vec::with_capacity(order.len());
    for key in order {
        let mut entries = raw.remove(&key).unwrap_or_default();
        let table_species: BTreeSet<u16> = entries
            .iter()
            .map(|(_, instance)| instance.species)
            .collect();
        let mut table = Vec::with_capacity(table_species.len());
        for index in table_species {
            let species = by_index.get(&u32::from(index)).ok_or_else(|| {
                EncodeError::InvalidInput(format!("species index {index} is not assigned"))
            })?;
            table.push(TileSpecies {
                species_hash: species.hash,
                global_species: index,
                page: u16::try_from(species.page).map_err(|_| {
                    EncodeError::InvalidInput(format!("page {} does not fit a tile", species.page))
                })?,
                layer_base: species.layer_base,
                views_per_side: species.views_per_side,
                tile_size_log2: species.tile_size_log2,
                flags: 0,
            });
        }
        entries.sort_by_key(|(page, instance)| (*page, instance.species, instance.seed));

        let mut groups: Vec<TileDrawGroup> = Vec::new();
        let mut current_page: Option<u32> = None;
        let mut first = 0_usize;
        for (position, (page, _)) in entries.iter().enumerate() {
            match current_page {
                None => {
                    current_page = Some(*page);
                    first = position;
                }
                Some(current) if current != *page => {
                    groups.push(draw_group(current, first, position - first)?);
                    current_page = Some(*page);
                    first = position;
                }
                Some(_) => {}
            }
        }
        if let Some(page) = current_page {
            groups.push(draw_group(page, first, entries.len() - first)?);
        }

        let centre = centres.get(&key).copied().unwrap_or((0.0, 0.0, 0.0));
        tiles.push((
            key,
            FoliageTile {
                tile_wx: key.0,
                tile_wy: key.1,
                center: centre,
                species: table,
                instances: entries.into_iter().map(|(_, instance)| instance).collect(),
                groups,
                reserved: 0,
            },
        ));
    }
    Ok(tiles)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeEntry {
        fdid: Option<i64>,
        name: Option<&'static str>,
        path: &'static str,
        asset: Option<M2Asset>,
        readable: Vec<u32>,
    }

    struct FakeSource;

    impl SpeciesSource for FakeSource {
        type Entry = FakeEntry;

        fn resolve_fdid(&self, entry: &Self::Entry) -> Option<u32> {
            resolve_fdid(entry.fdid, entry.name, |name| {
                (name == "oak.m2").then_some(42)
            })
        }

        fn path_of(&self, entry: &Self::Entry, _fdid: u32) -> String {
            entry.path.to_owned()
        }

        fn load_asset(&mut self, entry: &Self::Entry) -> Option<M2Asset> {
            entry.asset.clone()
        }

        fn alpha_textures(&mut self, entry: &Self::Entry, _asset: &M2Asset) -> Vec<u32> {
            entry.readable.clone()
        }
    }

    #[test]
    fn foliage_path_classifier_and_resolve_fdid_enforce_rules() {
        assert!(is_foliage_path("world\\kalimdor\\trees\\oak.m2"));
        assert!(!is_foliage_path("world/trees/treelamp.m2"));
        assert!(!is_foliage_path(""));
        assert!(!is_foliage_path("world/props/rock.m2"));
        assert_eq!(resolve_fdid(Some(7), None, |_| None), Some(7));
        assert_eq!(resolve_fdid(Some(0), None, |_| None), None);
        assert_eq!(
            resolve_fdid(None, Some("oak.m2"), |n| (n == "oak.m2").then_some(42)),
            Some(42)
        );
    }

    #[test]
    fn collect_assign_and_build_instance_tiles_cover_cache_limits_and_groups() {
        let entries = vec![
            FakeEntry {
                fdid: None,
                name: Some("oak.m2"),
                path: "trees/oak.m2",
                asset: Some(M2Asset {
                    alpha_texture_fdids: vec![1],
                    raw_extent: 10.0,
                    raw_triangles: 100,
                }),
                readable: vec![1],
            },
            FakeEntry {
                fdid: Some(10),
                name: None,
                path: "props/banner.m2",
                asset: None,
                readable: vec![],
            },
            FakeEntry {
                fdid: Some(11),
                name: None,
                path: "trees/tiny.m2",
                asset: Some(M2Asset {
                    alpha_texture_fdids: vec![2],
                    raw_extent: 1.0,
                    raw_triangles: 100,
                }),
                readable: vec![2],
            },
            FakeEntry {
                fdid: Some(12),
                name: None,
                path: "trees/no_alpha.m2",
                asset: Some(M2Asset {
                    alpha_texture_fdids: vec![],
                    raw_extent: 10.0,
                    raw_triangles: 100,
                }),
                readable: vec![],
            },
            FakeEntry {
                fdid: Some(13),
                name: None,
                path: "trees/unreadable.m2",
                asset: Some(M2Asset {
                    alpha_texture_fdids: vec![3],
                    raw_extent: 10.0,
                    raw_triangles: 100,
                }),
                readable: vec![],
            },
            FakeEntry {
                fdid: Some(14),
                name: None,
                path: "trees/pine.m2",
                asset: Some(M2Asset {
                    alpha_texture_fdids: vec![4],
                    raw_extent: 12.0,
                    raw_triangles: 200,
                }),
                readable: vec![4],
            },
            FakeEntry {
                fdid: Some(15),
                name: None,
                path: "trees/missing_asset.m2",
                asset: None,
                readable: vec![],
            },
        ];

        let mut source = FakeSource;
        let mut cache_out = SpeciesCache::new();
        let found = collect_species(&mut source, &entries, None, Some(&mut cache_out), None);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].fdid, 14);
        assert_eq!(found[1].fdid, 42);
        assert!(cache_out.get(&10).is_some_and(Option::is_none));

        // Reuse cache and enforce limit=1.
        let cached = collect_species(&mut source, &entries, Some(&cache_out), None, Some(1));
        assert_eq!(cached.len(), 1);

        // Assign with max_layers=64 puts each 8x8 species on its own page; max_layers=10 errors.
        let assigned = assign_species_pages(&found, 64).expect("assign");
        assert_eq!(assigned[0].page, 0);
        assert_eq!(assigned[1].page, 1);
        assert!(assign_species_pages(&found, 10).is_err());

        let by_fdid: BTreeMap<u32, FoliageSpecies> =
            assigned.into_iter().map(|s| (s.fdid, s)).collect();
        let placements = vec![
            PlacedInstance {
                fdid: Some(42),
                world_x: 10,
                world_y: 20,
                min_terrain_z: Some(5.0),
                adt_x: 0.25,
                adt_y: 0.75,
                z_yards: 3.0,
                rotation_y_deg: 90.0,
                scale: 1.0,
                unique_id: 7,
            },
            PlacedInstance {
                fdid: Some(14),
                world_x: 10,
                world_y: 20,
                min_terrain_z: Some(5.0),
                adt_x: 0.5,
                adt_y: 0.5,
                z_yards: 8.0,
                rotation_y_deg: 0.0,
                scale: 1.5,
                unique_id: 9,
            },
            PlacedInstance {
                fdid: None,
                world_x: 0,
                world_y: 0,
                min_terrain_z: None,
                adt_x: 0.0,
                adt_y: 0.0,
                z_yards: 0.0,
                rotation_y_deg: 0.0,
                scale: 1.0,
                unique_id: 0,
            },
        ];
        let tiles = build_instance_tiles(&placements, &by_fdid).expect("tiles");
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].1.groups.len(), 2);
        assert_eq!(tiles[0].1.instances[0].rtc_z, 3.0);
        assert_eq!(tiles[0].1.instances[1].rtc_z, 0.0);

        let mut bad = placements[0].clone();
        bad.adt_x = f32::NAN;
        assert!(build_instance_tiles(&[bad], &by_fdid).is_err());
    }
}
