//! CASC-backed [`CollisionInputs`] for the `collision-check` command, with bounded caches.
//!
//! Handles come from [`open_install`], each behind a `Mutex`, and are used round-robin. The ADT cache is bounded by
//! entry count and the model cache by bytes; both evict the least recently used entry. No cache lock is held while a
//! file is read or parsed.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::Hash;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bakers::collision::liquid::LiquidTypeFacts;
use bakers::collision::{
    AdtCollision, CollisionError, CollisionInputs, CollisionLimits, M2Input, ObjectTile,
    WmoRootInput,
};
use rayon::prelude::*;
use wowread::WowReadError;
use wowread::adt_objects::{parse_obj0_mddf, parse_obj0_modf};
use wowread::adt_terrain::parse_adt_terrain;
use wowread::casc::KeyedFile;
use wowread::db2_tables::LiquidTypeRow;
use wowread::limits::ParseLimits;
use wowread::listfile::Listfile;
use wowread::m2_collision::parse_m2_collision;
use wowread::mh2o::parse_mh2o;
use wowread::wdt::{GRID_SIZE, MapFileDataIds, parse_maid};
use wowread::wmo_collision::{
    WmoGroupCollision, parse_wmo_collision_root, parse_wmo_group_collision,
};
use wowread::world_frame::{AdtCoord, FileKey, ModelRef};

use crate::error::CliError;
use crate::fs_io::{LISTFILE_NAME, ensure_listfile};
use crate::install::{InstallStorage, open_install};
use crate::settings::Settings;
use crate::telemetry::{outgoing_headers, step};

/// Most parsed ADTs the ADT cache keeps.
pub const ADT_CACHE_MAX_ENTRIES: usize = 192;

/// Default size of the model cache in bytes.
#[allow(
    dead_code,
    reason = "documents the default of COLLISION_MODEL_CACHE_MIB"
)]
pub const MODEL_CACHE_BYTES_DEFAULT: usize = 512 * 1024 * 1024;

/// Peak heap bytes of one tile gather, used to size the thread count.
pub const TILE_COLLISION_PEAK_BYTES: usize = 64 * 1024 * 1024;

/// Bytes the cache sizing charges for each vertex and each triangle.
const BYTES_PER_VERTEX_OR_TRIANGLE: usize = 12;

/// Sizes of the caches and the number of CASC handles of one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollisionCacheSettings {
    /// Most parsed ADTs kept.
    pub adt_cache_max_entries: usize,
    /// Byte bound of the model cache.
    pub model_cache_bytes: usize,
    /// Number of CASC handles to open.
    pub storages: usize,
}

impl CollisionCacheSettings {
    /// Builds the settings of a run.
    ///
    /// # Arguments
    ///
    /// * `settings` - The environment settings; `collision_model_cache_mib` gives the model cache size.
    /// * `threads` - The thread count of the run, which is also the number of handles (at least one).
    ///
    /// # Returns
    ///
    /// The cache settings.
    #[must_use]
    pub fn from_settings(settings: &Settings, threads: usize) -> Self {
        Self {
            adt_cache_max_entries: ADT_CACHE_MAX_ENTRIES,
            model_cache_bytes: settings
                .collision_model_cache_mib
                .saturating_mul(1024 * 1024),
            storages: threads.max(1),
        }
    }
}

/// Hit, miss and size counters of both caches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheStats {
    /// ADT cache hits.
    pub adt_hits: u64,
    /// ADT cache misses.
    pub adt_misses: u64,
    /// Model cache hits.
    pub model_hits: u64,
    /// Model cache misses.
    pub model_misses: u64,
    /// Entries the model cache evicted.
    pub model_evictions: u64,
    /// Bytes the model cache holds now.
    pub model_resident_bytes: u64,
}

/// One cached value with its size and recency.
struct Slot<V> {
    value: Arc<V>,
    bytes: usize,
    last_used: u64,
}

/// A map bounded by entry count and by bytes that evicts the least recently used entry.
pub struct BoundedLru<K, V> {
    max_entries: usize,
    max_bytes: usize,
    slots: HashMap<K, Slot<V>>,
    resident_bytes: usize,
    clock: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl<K: Hash + Eq + Clone, V> BoundedLru<K, V> {
    /// Creates an empty cache.
    ///
    /// # Arguments
    ///
    /// * `max_entries` - Most entries kept.
    /// * `max_bytes` - Most bytes kept.
    ///
    /// # Returns
    ///
    /// The cache.
    #[must_use]
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            slots: HashMap::new(),
            resident_bytes: 0,
            clock: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// Looks a key up and marks it as the most recently used.
    ///
    /// # Arguments
    ///
    /// * `key` - The key.
    ///
    /// # Returns
    ///
    /// The value, or `None` on a miss. Both outcomes are counted.
    pub fn get(&mut self, key: &K) -> Option<Arc<V>> {
        self.clock += 1;
        let clock = self.clock;
        if let Some(slot) = self.slots.get_mut(key) {
            slot.last_used = clock;
            self.hits += 1;
            return Some(Arc::clone(&slot.value));
        }
        self.misses += 1;
        None
    }

    /// Stores a value, evicting the least recently used entries until both bounds hold.
    ///
    /// A value larger than the whole byte bound is not stored.
    ///
    /// # Arguments
    ///
    /// * `key` - The key.
    /// * `value` - The value.
    /// * `bytes` - The approximate size of the value.
    ///
    /// # Returns
    ///
    /// True when the value is now cached.
    pub fn insert(&mut self, key: K, value: Arc<V>, bytes: usize) -> bool {
        if let Some(old) = self.slots.remove(&key) {
            self.resident_bytes -= old.bytes;
        }
        let is_storable = bytes <= self.max_bytes && self.max_entries > 0;
        if !is_storable {
            return false;
        }
        while self.slots.len() >= self.max_entries || self.resident_bytes + bytes > self.max_bytes {
            if !self.evict_oldest() {
                break;
            }
        }
        self.clock += 1;
        self.resident_bytes += bytes;
        let slot = Slot {
            value,
            bytes,
            last_used: self.clock,
        };
        self.slots.insert(key, slot);
        true
    }

    /// Removes the least recently used entry.
    ///
    /// # Returns
    ///
    /// False when the cache is empty.
    fn evict_oldest(&mut self) -> bool {
        let oldest = self
            .slots
            .iter()
            .min_by_key(|(_, slot)| slot.last_used)
            .map(|(key, _)| key.clone());
        let Some(key) = oldest else {
            return false;
        };
        if let Some(slot) = self.slots.remove(&key) {
            self.resident_bytes -= slot.bytes;
            self.evictions += 1;
        }
        true
    }

    /// Gives the number of entries held.
    #[allow(dead_code, reason = "read by the cache tests")]
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Tells whether the cache holds no entry.
    #[allow(dead_code, reason = "pairs with len")]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Gives the bytes held.
    #[must_use]
    pub fn resident_bytes(&self) -> usize {
        self.resident_bytes
    }

    /// Gives the hit, miss and eviction counters.
    ///
    /// # Returns
    ///
    /// `(hits, misses, evictions)`.
    #[must_use]
    pub fn counters(&self) -> (u64, u64, u64) {
        (self.hits, self.misses, self.evictions)
    }
}

/// Key of the model cache.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ModelKey {
    WmoRoot(u32),
    WmoGroup(u32, u16),
    M2(u32),
}

/// Value of the model cache.
enum ModelEntry {
    Root(Arc<WmoRootInput>),
    Group(Arc<WmoGroupCollision>),
    M2(Arc<M2Input>),
}

/// Approximate size of a WMO root input.
fn approx_root_bytes(root: &WmoRootInput) -> usize {
    size_of::<WmoRootInput>()
        + root.root.groups.len() * size_of::<wowread::wmo_collision::WmoGroupSlot>()
        + root.root.doodads.len() * size_of::<wowread::wmo_collision::WmoDoodadDef>()
        + root.group_files.len() * size_of::<Option<FileKey>>()
}

/// Approximate size of a WMO group: the struct plus 12 bytes per vertex and per triangle.
fn approx_group_bytes(group: &WmoGroupCollision) -> usize {
    size_of::<WmoGroupCollision>()
        + (group.vertices.len() + group.triangles.len()) * BYTES_PER_VERTEX_OR_TRIANGLE
}

/// Approximate size of an M2 input: the struct plus 12 bytes per vertex and per triangle.
fn approx_m2_bytes(input: &M2Input) -> usize {
    let geometry = input.collision.as_ref().map_or(0, |collision| {
        (collision.positions.len() + collision.triangles.len()) * BYTES_PER_VERTEX_OR_TRIANGLE
    });
    size_of::<M2Input>() + geometry
}

/// Locks a mutex and ignores poisoning, since every guarded value stays consistent after a panic elsewhere.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Turns a model path of a placement into a `FileDataID`.
///
/// Backslashes become `/`; the path is tried as given, then with `.mdx` or `.mdl` replaced by `.m2`.
///
/// # Arguments
///
/// * `listfile` - The model listfile.
/// * `path` - The path stored in the placement.
///
/// # Returns
///
/// The `FileDataID`, or `None` when the listfile does not know the path.
#[must_use]
pub fn resolve_model_path(listfile: &Listfile, path: &str) -> Option<u32> {
    let normalised = path.replace('\\', "/");
    let found = listfile.fdid_of(&normalised);
    if found.is_some() {
        return found;
    }
    let lowered = normalised.to_lowercase();
    let stem = lowered
        .strip_suffix(".mdx")
        .or_else(|| lowered.strip_suffix(".mdl"))?;
    listfile.fdid_of(&format!("{stem}.m2"))
}

/// Loads the model part of the community listfile: paths ending in `.wmo`, `.m2`, `.mdx` or `.mdl`.
///
/// # Arguments
///
/// * `settings` - Environment settings; `cache_dir` holds the listfile.
///
/// # Returns
///
/// The model listfile.
///
/// # Errors
///
/// Returns [`CliError::Http`] when the download fails and [`CliError::Io`] when the cache cannot be read or written.
pub fn load_model_listfile(settings: &Settings) -> Result<Listfile, CliError> {
    let cache_file = settings.cache_dir.join("listfile").join(LISTFILE_NAME);
    let path = step("listfile.ensure", || {
        ensure_listfile(&cache_file, &outgoing_headers())
    })?;
    step("listfile.load", || {
        let bytes = fs::read(&path).map_err(|source| CliError::Io {
            path: path.display().to_string(),
            source,
        })?;
        let listfile = Listfile::parse(&bytes, is_model_listfile_path);
        tracing::info!(event = "listfile.loaded", entries = listfile.len() as u64);
        Ok(listfile)
    })
}

/// Tells whether a lowercased listfile path names a model the collision gather can read.
///
/// # Arguments
///
/// * `lowered` - The lowercased listfile path.
///
/// # Returns
///
/// True for `.wmo`, `.m2`, `.mdx` and `.mdl` paths.
#[must_use]
pub fn is_model_listfile_path(lowered: &str) -> bool {
    [".wmo", ".m2", ".mdx", ".mdl"]
        .iter()
        .any(|suffix| lowered.ends_with(suffix))
}

/// Maps the decoded `LiquidType` rows to the input of the hazard-set verifier.
///
/// # Arguments
///
/// * `rows` - The decoded rows.
///
/// # Returns
///
/// One fact record per row, in row order.
///
/// # Errors
///
/// Returns [`CliError::Import`] when two rows share an id.
pub fn liquid_type_facts(rows: &[LiquidTypeRow]) -> Result<Vec<LiquidTypeFacts>, CliError> {
    let mut seen = HashSet::new();
    let mut facts = Vec::with_capacity(rows.len());
    for row in rows {
        if !seen.insert(row.id) {
            return Err(CliError::Import(format!(
                "LiquidType id {} appears twice",
                row.id
            )));
        }
        facts.push(LiquidTypeFacts {
            id: row.id,
            sound_bank: row.sound_bank,
            material_id: row.material_id,
            flags: row.flags,
            spell_id: row.spell_id,
        });
    }
    Ok(facts)
}

/// The file reads the collision inputs need from a storage.
///
/// The install storage implements it; tests implement it over in-memory files.
pub trait FileSource: Send {
    /// Reads one file by `FileDataID`.
    ///
    /// # Errors
    ///
    /// Returns the reader error when the file is missing or cannot be decoded.
    fn read_fdid(&mut self, fdid: u32) -> Result<Vec<u8>, WowReadError>;

    /// Reads one file and the content key of the variant read.
    ///
    /// # Errors
    ///
    /// Returns the reader error when the file is missing or cannot be decoded.
    fn read_fdid_keyed(&mut self, fdid: u32) -> Result<KeyedFile, WowReadError>;

    /// Resolves the content keys of the installed files among `fdids`.
    ///
    /// # Errors
    ///
    /// Returns the reader error when the lookup fails.
    fn content_keys(
        &mut self,
        fdids: &HashSet<u32>,
    ) -> Result<HashMap<u32, wowread::Key>, WowReadError>;
}

impl FileSource for InstallStorage {
    fn read_fdid(&mut self, fdid: u32) -> Result<Vec<u8>, WowReadError> {
        InstallStorage::read_fdid(self, fdid)
    }

    fn read_fdid_keyed(&mut self, fdid: u32) -> Result<KeyedFile, WowReadError> {
        InstallStorage::read_fdid_keyed(self, fdid)
    }

    fn content_keys(
        &mut self,
        fdids: &HashSet<u32>,
    ) -> Result<HashMap<u32, wowread::Key>, WowReadError> {
        InstallStorage::content_keys(self, fdids)
    }
}

/// Collision inputs read from a local CASC install.
pub struct CascCollisionInputs<S: FileSource = InstallStorage> {
    storages: Vec<Mutex<S>>,
    next_storage: AtomicUsize,
    listfile: Arc<Listfile>,
    maid: Vec<Option<MapFileDataIds>>,
    map_id: u32,
    limits: ParseLimits,
    adt_cache: Mutex<BoundedLru<AdtCoord, AdtCollision>>,
    model_cache: Mutex<BoundedLru<ModelKey, ModelEntry>>,
}

impl CascCollisionInputs<InstallStorage> {
    /// Opens the CASC handles and reads the map's WDT.
    ///
    /// # Arguments
    ///
    /// * `wow_root` - The install folder, opened read-only.
    /// * `product` - The TACT product name.
    /// * `listfile` - The model listfile.
    /// * `map_id` - The map the inputs serve.
    /// * `wdt_fdid` - `FileDataID` of the map's WDT.
    /// * `cache` - Cache sizes and handle count.
    ///
    /// # Returns
    ///
    /// The inputs.
    ///
    /// # Errors
    ///
    /// Returns the [`CliError`] of [`open_install`], a read or parse error of the WDT, and [`CliError::Import`] with
    /// "map has no ADTs" when the WDT lists none.
    pub fn open(
        wow_root: &Path,
        product: &str,
        listfile: Arc<Listfile>,
        map_id: u32,
        wdt_fdid: u32,
        cache: CollisionCacheSettings,
    ) -> Result<Self, CliError> {
        let mut storages = Vec::with_capacity(cache.storages.max(1));
        for _ in 0..cache.storages.max(1) {
            let (storage, _) = open_install(wow_root, product)?;
            storages.push(storage);
        }
        let wdt = storages[0].read_fdid(wdt_fdid)?;
        let maid = parse_maid(&wdt)?;
        let has_adt = maid.iter().flatten().any(|record| record.root_adt != 0);
        if !has_adt {
            return Err(CliError::Import(format!("map {map_id} has no ADTs")));
        }
        Ok(Self::from_parts(storages, listfile, maid, map_id, &cache))
    }
}

impl<S: FileSource> CascCollisionInputs<S> {
    /// Builds the inputs from opened handles and a parsed MAID table.
    ///
    /// # Arguments
    ///
    /// * `storages` - The file handles, at least one.
    /// * `listfile` - The model listfile.
    /// * `maid` - The map's `MAID` records, one slot per ADT of the grid.
    /// * `map_id` - The map the inputs serve.
    /// * `cache` - Cache sizes.
    ///
    /// # Returns
    ///
    /// The inputs.
    pub(crate) fn from_parts(
        storages: Vec<S>,
        listfile: Arc<Listfile>,
        maid: Vec<Option<MapFileDataIds>>,
        map_id: u32,
        cache: &CollisionCacheSettings,
    ) -> Self {
        assert!(!storages.is_empty(), "at least one storage handle");
        Self {
            storages: storages.into_iter().map(Mutex::new).collect(),
            next_storage: AtomicUsize::new(0),
            listfile,
            maid,
            map_id,
            limits: CollisionLimits::default().parse,
            adt_cache: Mutex::new(BoundedLru::new(cache.adt_cache_max_entries, usize::MAX)),
            model_cache: Mutex::new(BoundedLru::new(usize::MAX, cache.model_cache_bytes)),
        }
    }

    /// Runs an action on the next handle, round-robin.
    fn with_storage<T>(
        &self,
        action: impl FnOnce(&mut S) -> Result<T, WowReadError>,
    ) -> Result<T, WowReadError> {
        let slot = self.next_storage.fetch_add(1, Ordering::Relaxed) % self.storages.len();
        let mut storage = lock(&self.storages[slot]);
        action(&mut storage)
    }

    /// Reads one file and the content key of the variant read.
    fn read_keyed(&self, fdid: u32) -> Result<KeyedFile, WowReadError> {
        self.with_storage(|storage| storage.read_fdid_keyed(fdid))
    }

    /// Reads the bytes of one file again, for the raw probes of the report.
    ///
    /// # Arguments
    ///
    /// * `fdid` - The `FileDataID`.
    ///
    /// # Returns
    ///
    /// The decoded bytes.
    ///
    /// # Errors
    ///
    /// Returns the read errors of [`wowread::casc::CascStorage::read_fdid`].
    pub(crate) fn read_bytes(&self, fdid: u32) -> Result<Vec<u8>, WowReadError> {
        self.with_storage(|storage| storage.read_fdid(fdid))
    }

    /// Gives the MAID record of an ADT.
    fn record_of(&self, tile: AdtCoord) -> Option<MapFileDataIds> {
        let index = usize::from(tile.y) * GRID_SIZE + usize::from(tile.x);
        self.maid.get(index).copied().flatten()
    }

    /// ADT keys present in the WDT, ascending by `(y, x)`.
    ///
    /// # Returns
    ///
    /// The ADTs whose WDT record names a root file.
    #[must_use]
    pub fn adts(&self) -> Vec<AdtCoord> {
        let mut adts = Vec::new();
        for (index, record) in self.maid.iter().enumerate() {
            let has_root = record.is_some_and(|record| record.root_adt != 0);
            let x = u8::try_from(index % GRID_SIZE);
            let y = u8::try_from(index / GRID_SIZE);
            if let (true, Ok(x), Ok(y)) = (has_root, x, y) {
                adts.push(AdtCoord { x, y });
            }
        }
        adts
    }

    /// Reads the object files of the requested ADTs and resolves the content keys of their root and object files.
    ///
    /// # Arguments
    ///
    /// * `adts` - The ADTs to read, or `None` for every ADT of the WDT.
    ///
    /// # Returns
    ///
    /// One [`ObjectTile`] per ADT, in the order requested.
    ///
    /// # Errors
    ///
    /// Returns [`CollisionError::InvalidRequest`] for an ADT that the WDT does not list, and
    /// [`CollisionError::Adt`] for a root ADT or an `_obj0` that the WDT names but the install lacks, and for an `_obj0`
    /// that cannot be read or parsed.
    pub fn object_tiles(
        &self,
        adts: Option<&[AdtCoord]>,
    ) -> Result<Vec<ObjectTile>, CollisionError> {
        let requested = adts.map_or_else(|| self.adts(), <[AdtCoord]>::to_vec);
        let mut records = Vec::with_capacity(requested.len());
        let mut wanted = HashSet::new();
        for tile in &requested {
            let record = self
                .record_of(*tile)
                .filter(|record| record.root_adt != 0)
                .ok_or_else(|| {
                    CollisionError::InvalidRequest(format!(
                        "ADT ({}, {}) is not in the WDT",
                        tile.x, tile.y
                    ))
                })?;
            wanted.insert(record.root_adt);
            if record.obj0_adt != 0 {
                wanted.insert(record.obj0_adt);
            }
            records.push((*tile, record));
        }
        let Some(first) = requested.first().copied() else {
            return Ok(Vec::new());
        };
        let keys = self
            .with_storage(|storage| storage.content_keys(&wanted))
            .map_err(|source| CollisionError::Adt {
                tile: first,
                source,
            })?;
        records
            .par_iter()
            .map(|(tile, record)| self.object_tile(*tile, record, &keys))
            .collect()
    }

    /// Builds the [`ObjectTile`] of one ADT.
    fn object_tile(
        &self,
        tile: AdtCoord,
        record: &MapFileDataIds,
        keys: &HashMap<u32, wowread::Key>,
    ) -> Result<ObjectTile, CollisionError> {
        let adt_error = |source: WowReadError| CollisionError::Adt { tile, source };
        let root_key = keys.get(&record.root_adt).ok_or_else(|| {
            adt_error(WowReadError::MissingFile(format!(
                "root ADT FileDataID {} is not installed",
                record.root_adt
            )))
        })?;
        let root = FileKey {
            file_id: record.root_adt,
            content_key: *root_key,
        };
        if record.obj0_adt == 0 {
            return Ok(ObjectTile {
                tile,
                root,
                obj0: None,
                wmo: Vec::new(),
                m2: Vec::new(),
            });
        }
        let obj0_key = keys.get(&record.obj0_adt).ok_or_else(|| {
            adt_error(WowReadError::MissingFile(format!(
                "object ADT FileDataID {} is not installed",
                record.obj0_adt
            )))
        })?;
        let bytes = self.read_bytes(record.obj0_adt).map_err(adt_error)?;
        let wmo = parse_obj0_modf(&bytes).map_err(adt_error)?;
        let m2 = parse_obj0_mddf(&bytes).map_err(adt_error)?;
        Ok(ObjectTile {
            tile,
            root,
            obj0: Some(FileKey {
                file_id: record.obj0_adt,
                content_key: *obj0_key,
            }),
            wmo,
            m2,
        })
    }

    /// Gives the hit, miss, eviction and size counters of both caches.
    ///
    /// # Returns
    ///
    /// The counters.
    #[must_use]
    pub fn cache_stats(&self) -> CacheStats {
        let (adt_hits, adt_misses, _) = lock(&self.adt_cache).counters();
        let model = lock(&self.model_cache);
        let (model_hits, model_misses, model_evictions) = model.counters();
        CacheStats {
            adt_hits,
            adt_misses,
            model_hits,
            model_misses,
            model_evictions,
            model_resident_bytes: model.resident_bytes() as u64,
        }
    }

    /// Resolves a model reference to a `FileDataID`.
    fn model_fdid(&self, model: &ModelRef) -> Option<u32> {
        match model {
            ModelRef::FileDataId(fdid) => Some(*fdid),
            ModelRef::Path(path) => resolve_model_path(&self.listfile, path),
        }
    }

    /// Reads a cached model entry, or `None` on a miss.
    fn cached_model(&self, key: &ModelKey) -> Option<ModelEntry> {
        let found = lock(&self.model_cache).get(key)?;
        let entry = match &*found {
            ModelEntry::Root(root) => ModelEntry::Root(Arc::clone(root)),
            ModelEntry::Group(group) => ModelEntry::Group(Arc::clone(group)),
            ModelEntry::M2(input) => ModelEntry::M2(Arc::clone(input)),
        };
        Some(entry)
    }

    /// Stores a model entry in the cache.
    fn store_model(&self, key: ModelKey, entry: ModelEntry, bytes: usize) {
        lock(&self.model_cache).insert(key, Arc::new(entry), bytes);
    }

    /// Resolves the keys of the group files of a WMO root.
    fn group_keys(
        &self,
        root: &wowread::wmo_collision::WmoCollisionRoot,
    ) -> Result<Vec<Option<FileKey>>, WowReadError> {
        let wanted: HashSet<u32> = root
            .groups
            .iter()
            .filter_map(|slot| slot.lod0_fdid)
            .collect();
        let keys = self.with_storage(|storage| storage.content_keys(&wanted))?;
        let files = root
            .groups
            .iter()
            .map(|slot| {
                let fdid = slot.lod0_fdid?;
                let content_key = keys.get(&fdid)?;
                Some(FileKey {
                    file_id: fdid,
                    content_key: *content_key,
                })
            })
            .collect();
        Ok(files)
    }
}

impl<S: FileSource> CollisionInputs for CascCollisionInputs<S> {
    fn adt(
        &self,
        map_id: u32,
        tile: AdtCoord,
    ) -> Result<Option<Arc<AdtCollision>>, CollisionError> {
        if map_id != self.map_id {
            return Err(CollisionError::InvalidRequest(format!(
                "map id {map_id} differs from the inputs' map id {}",
                self.map_id
            )));
        }
        if let Some(cached) = lock(&self.adt_cache).get(&tile) {
            return Ok(Some(cached));
        }
        let Some(record) = self.record_of(tile).filter(|record| record.root_adt != 0) else {
            return Ok(None);
        };
        let adt_error = |source: WowReadError| CollisionError::Adt { tile, source };
        let keyed = self.read_keyed(record.root_adt).map_err(adt_error)?;
        let terrain = parse_adt_terrain(&keyed.bytes).map_err(adt_error)?;
        let liquids = parse_mh2o(&keyed.bytes).map_err(adt_error)?;
        let adt = Arc::new(AdtCollision {
            file: keyed.key,
            terrain,
            liquids,
        });
        lock(&self.adt_cache).insert(tile, Arc::clone(&adt), 0);
        Ok(Some(adt))
    }

    fn wmo_root(&self, model: &ModelRef) -> Result<Option<Arc<WmoRootInput>>, CollisionError> {
        let Some(fdid) = self.model_fdid(model) else {
            return Ok(None);
        };
        let key = ModelKey::WmoRoot(fdid);
        if let Some(ModelEntry::Root(root)) = self.cached_model(&key) {
            return Ok(Some(root));
        }
        let read_error = |source: WowReadError| CollisionError::Read {
            model: model.clone(),
            source,
        };
        let keyed = self.read_keyed(fdid).map_err(read_error)?;
        let root = parse_wmo_collision_root(&keyed.bytes, &self.limits).map_err(read_error)?;
        let group_files = self.group_keys(&root).map_err(read_error)?;
        let input = Arc::new(WmoRootInput {
            file: keyed.key,
            root,
            group_files,
        });
        let bytes = approx_root_bytes(&input);
        self.store_model(key, ModelEntry::Root(Arc::clone(&input)), bytes);
        Ok(Some(input))
    }

    fn wmo_group(
        &self,
        root: &WmoRootInput,
        group: u16,
    ) -> Result<Option<Arc<WmoGroupCollision>>, CollisionError> {
        let Some(Some(file)) = root.group_files.get(usize::from(group)) else {
            return Ok(None);
        };
        let key = ModelKey::WmoGroup(root.file.file_id, group);
        if let Some(ModelEntry::Group(cached)) = self.cached_model(&key) {
            return Ok(Some(cached));
        }
        let read_error = |source: WowReadError| CollisionError::Read {
            model: ModelRef::FileDataId(file.file_id),
            source,
        };
        let bytes = self.read_bytes(file.file_id).map_err(read_error)?;
        let parsed = parse_wmo_group_collision(&bytes, &self.limits).map_err(read_error)?;
        let parsed = Arc::new(parsed);
        let size = approx_group_bytes(&parsed);
        self.store_model(key, ModelEntry::Group(Arc::clone(&parsed)), size);
        Ok(Some(parsed))
    }

    fn m2(&self, model: &ModelRef) -> Result<Option<Arc<M2Input>>, CollisionError> {
        let Some(fdid) = self.model_fdid(model) else {
            return Ok(None);
        };
        let key = ModelKey::M2(fdid);
        if let Some(ModelEntry::M2(input)) = self.cached_model(&key) {
            return Ok(Some(input));
        }
        let read_error = |source: WowReadError| CollisionError::Read {
            model: model.clone(),
            source,
        };
        let keyed = self.read_keyed(fdid).map_err(read_error)?;
        let collision = parse_m2_collision(&keyed.bytes, &self.limits).map_err(read_error)?;
        let input = Arc::new(M2Input {
            file: keyed.key,
            collision,
        });
        let size = approx_m2_bytes(&input);
        self.store_model(key, ModelEntry::M2(Arc::clone(&input)), size);
        Ok(Some(input))
    }
}

/// Names the model of a placement record, as the placement index does.
fn record_model(file_data_id: Option<u32>, name_path: Option<&str>) -> ModelRef {
    match (file_data_id, name_path) {
        (Some(id), _) => ModelRef::FileDataId(id),
        (None, Some(path)) => ModelRef::Path(path.to_owned()),
        (None, None) => ModelRef::Path(String::new()),
    }
}

/// Reads every distinct WMO root and M2 that the object tiles reference, in parallel inside `pool`, so the serial
/// placement index build finds them in the model cache.
///
/// The WMO roots of the `MODF` records are read first. The M2 models are the `MDDF` models plus the doodad models of
/// each distinct `(root, doodad set)` pair, and each is read once. A read error is ignored here: the index build asks
/// again and reports it.
///
/// # Arguments
///
/// * `pool` - The run's thread pool; every read runs inside it.
/// * `inputs` - The collision inputs to read through.
/// * `tiles` - The object tiles of the run.
pub(crate) fn prefetch_models(
    pool: &rayon::ThreadPool,
    inputs: &dyn CollisionInputs,
    tiles: &[ObjectTile],
) {
    let mut roots: HashSet<(ModelRef, u16)> = HashSet::new();
    let mut m2_models: HashSet<ModelRef> = HashSet::new();
    for tile in tiles {
        for entry in &tile.wmo {
            let model = record_model(entry.file_data_id, entry.name_path.as_deref());
            roots.insert((model, entry.doodad_set));
        }
        for entry in &tile.m2 {
            m2_models.insert(record_model(entry.file_data_id, entry.name_path.as_deref()));
        }
    }
    let root_models: HashSet<ModelRef> = roots.iter().map(|(model, _)| model.clone()).collect();
    let loaded: Vec<(ModelRef, Option<Arc<WmoRootInput>>)> = pool.install(|| {
        root_models
            .into_par_iter()
            .map(|model| {
                let root = inputs.wmo_root(&model).ok().flatten();
                (model, root)
            })
            .collect()
    });
    let by_model: HashMap<ModelRef, Arc<WmoRootInput>> = loaded
        .into_iter()
        .filter_map(|(model, root)| root.map(|root| (model, root)))
        .collect();
    for (model, doodad_set) in &roots {
        let Some(root) = by_model.get(model) else {
            continue;
        };
        for index in root.root.doodads_in_sets(*doodad_set) {
            let def = usize::try_from(index)
                .ok()
                .and_then(|slot| root.root.doodads.get(slot));
            if let Some(def) = def {
                m2_models.insert(def.model.clone());
            }
        }
    }
    pool.install(|| {
        m2_models.into_par_iter().for_each(|model| {
            let _ = inputs.m2(&model);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seeded generator for the insert sequence.
    fn next(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *state >> 33
    }

    #[test]
    fn resident_bytes_never_exceed_the_bound_over_1000_seeded_inserts() {
        let bound = 10_000;
        let mut cache: BoundedLru<u64, u64> = BoundedLru::new(usize::MAX, bound);
        let mut state = 42;
        for _ in 0..1000 {
            let key = next(&mut state) % 300;
            let bytes = usize::try_from(next(&mut state) % 2_500).unwrap();
            cache.insert(key, Arc::new(key), bytes);
            assert!(cache.resident_bytes() <= bound);
        }
        assert!(cache.counters().2 > 0);
    }

    #[test]
    fn an_entry_above_the_whole_bound_is_not_cached() {
        let mut cache: BoundedLru<u8, u8> = BoundedLru::new(usize::MAX, 100);
        assert!(cache.insert(1, Arc::new(1), 50));
        assert!(!cache.insert(2, Arc::new(2), 101));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.resident_bytes(), 50);
    }

    #[test]
    fn eviction_removes_the_least_recently_read_entry() {
        let mut cache: BoundedLru<u8, u8> = BoundedLru::new(usize::MAX, 30);
        cache.insert(1, Arc::new(1), 10);
        cache.insert(2, Arc::new(2), 10);
        cache.insert(3, Arc::new(3), 10);
        assert!(cache.get(&1).is_some());
        cache.insert(4, Arc::new(4), 10);
        assert!(cache.get(&2).is_none());
        assert!(cache.get(&1).is_some());
        assert!(cache.get(&3).is_some());
        assert!(cache.get(&4).is_some());
    }

    #[test]
    fn the_entry_count_bound_holds() {
        let mut cache: BoundedLru<u32, u32> = BoundedLru::new(ADT_CACHE_MAX_ENTRIES, usize::MAX);
        for key in 0..1000 {
            cache.insert(key, Arc::new(key), 0);
            assert!(cache.len() <= ADT_CACHE_MAX_ENTRIES);
        }
        assert_eq!(cache.len(), ADT_CACHE_MAX_ENTRIES);
    }

    #[test]
    fn counters_count_hits_misses_and_evictions() {
        let mut cache: BoundedLru<u8, u8> = BoundedLru::new(1, usize::MAX);
        assert!(cache.get(&1).is_none());
        cache.insert(1, Arc::new(1), 0);
        assert!(cache.get(&1).is_some());
        assert!(cache.get(&1).is_some());
        cache.insert(2, Arc::new(2), 0);
        assert_eq!(cache.counters(), (2, 1, 1));
    }

    #[test]
    fn inserting_an_existing_key_replaces_its_size() {
        let mut cache: BoundedLru<u8, u8> = BoundedLru::new(usize::MAX, 100);
        cache.insert(1, Arc::new(1), 60);
        cache.insert(1, Arc::new(2), 20);
        assert_eq!(cache.resident_bytes(), 20);
        assert_eq!(*cache.get(&1).unwrap(), 2);
    }

    fn listfile() -> Listfile {
        let text = "1;world/wmo/a.wmo\n2;creature/b/b.m2\n3;world/wmo/Dir/C.wmo\n";
        Listfile::parse(text.as_bytes(), |_| true)
    }

    #[test]
    fn model_paths_resolve_with_backslashes_case_and_legacy_extensions() {
        let listfile = listfile();
        assert_eq!(resolve_model_path(&listfile, "World\\wmo\\a.wmo"), Some(1));
        assert_eq!(resolve_model_path(&listfile, "Creature\\B\\B.mdx"), Some(2));
        assert_eq!(resolve_model_path(&listfile, "creature/b/b.MDL"), Some(2));
        assert_eq!(
            resolve_model_path(&listfile, "world/wmo/dir/c.wmo"),
            Some(3)
        );
    }

    #[test]
    fn unknown_model_paths_do_not_resolve() {
        let listfile = listfile();
        assert_eq!(resolve_model_path(&listfile, "world/wmo/zzz.wmo"), None);
        assert_eq!(resolve_model_path(&listfile, "creature/zzz/zzz.mdx"), None);
        assert_eq!(resolve_model_path(&listfile, ""), None);
    }

    #[test]
    fn the_model_listfile_keeps_only_model_extensions() {
        for kept in ["a/b.wmo", "a/b.m2", "a/b.mdx", "a/b.mdl"] {
            assert!(is_model_listfile_path(kept), "{kept}");
        }
        for dropped in ["a/b.blp", "a/b.txt", "a/b.wmo.bak", "a/b.m2x", ""] {
            assert!(!is_model_listfile_path(dropped), "{dropped}");
        }
        let text = "1;world/a.wmo\n2;world/a.blp\n3;world/b.mdx\n";
        let listfile = Listfile::parse(text.as_bytes(), is_model_listfile_path);
        assert_eq!(listfile.len(), 2);
    }

    fn row(id: u32) -> LiquidTypeRow {
        LiquidTypeRow {
            id,
            sound_bank: id + 1,
            material_id: id + 2,
            flags: id + 3,
            spell_id: id + 4,
        }
    }

    #[test]
    fn liquid_type_facts_map_every_column() {
        let facts = liquid_type_facts(&[row(10), row(20)]).unwrap();
        assert_eq!(
            facts[1],
            LiquidTypeFacts {
                id: 20,
                sound_bank: 21,
                material_id: 22,
                flags: 23,
                spell_id: 24
            }
        );
        assert_eq!(facts.len(), 2);
    }

    #[test]
    fn liquid_type_facts_reject_a_duplicate_id() {
        let error = liquid_type_facts(&[row(10), row(20), row(10)]).unwrap_err();
        assert!(matches!(error, CliError::Import(_)));
    }

    #[test]
    fn cache_settings_follow_the_environment_settings() {
        let settings = Settings {
            wow_root: "root".into(),
            wow_product: "wowf".to_owned(),
            tiles_dir: "tiles".into(),
            cache_dir: "cache".into(),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: 64,
            route_curated_file: None,
            nav_bake_memory_mb: 6144,
            nav_bake_threads: None,
        };
        let cache = CollisionCacheSettings::from_settings(&settings, 0);
        assert_eq!(cache.model_cache_bytes, 64 * 1024 * 1024);
        assert_eq!(cache.storages, 1);
        assert_eq!(cache.adt_cache_max_entries, ADT_CACHE_MAX_ENTRIES);
        assert_eq!(
            CollisionCacheSettings::from_settings(&settings, 6).storages,
            6
        );
    }

    /// In-memory files keyed by `FileDataID`.
    struct MemorySource {
        files: HashMap<u32, Vec<u8>>,
    }

    fn key_of(fdid: u32) -> wowread::Key {
        [u8::try_from(fdid % 251).unwrap(); 16]
    }

    impl FileSource for MemorySource {
        fn read_fdid(&mut self, fdid: u32) -> Result<Vec<u8>, WowReadError> {
            self.files
                .get(&fdid)
                .cloned()
                .ok_or_else(|| WowReadError::MissingFile(fdid.to_string()))
        }

        fn read_fdid_keyed(&mut self, fdid: u32) -> Result<KeyedFile, WowReadError> {
            let bytes = self.read_fdid(fdid)?;
            Ok(KeyedFile {
                bytes,
                key: FileKey {
                    file_id: fdid,
                    content_key: key_of(fdid),
                },
            })
        }

        fn content_keys(
            &mut self,
            fdids: &HashSet<u32>,
        ) -> Result<HashMap<u32, wowread::Key>, WowReadError> {
            let keys = fdids
                .iter()
                .filter(|fdid| self.files.contains_key(fdid))
                .map(|fdid| (*fdid, key_of(*fdid)))
                .collect();
            Ok(keys)
        }
    }

    fn cache() -> CollisionCacheSettings {
        CollisionCacheSettings {
            adt_cache_max_entries: ADT_CACHE_MAX_ENTRIES,
            model_cache_bytes: 1 << 20,
            storages: 1,
        }
    }

    /// Inputs of map 1 whose WDT lists one ADT at (2, 3) and whose install holds `files`.
    fn inputs_with(
        record: MapFileDataIds,
        files: HashMap<u32, Vec<u8>>,
    ) -> CascCollisionInputs<MemorySource> {
        let mut maid = vec![None; GRID_SIZE * GRID_SIZE];
        maid[3 * GRID_SIZE + 2] = Some(record);
        let listfile = Arc::new(Listfile::parse(b"", |_| true));
        CascCollisionInputs::from_parts(vec![MemorySource { files }], listfile, maid, 1, &cache())
    }

    fn record(root_adt: u32, obj0_adt: u32) -> MapFileDataIds {
        MapFileDataIds {
            root_adt,
            obj0_adt,
            obj1_adt: 0,
            tex0_adt: 0,
            lod_adt: 0,
            map_texture: 0,
            map_texture_n: 0,
            minimap_texture: 0,
        }
    }

    fn at(x: u8, y: u8) -> AdtCoord {
        AdtCoord::new(x, y).unwrap()
    }

    #[test]
    fn an_empty_maid_slot_has_no_adt_and_a_foreign_map_id_is_refused() {
        let inputs = inputs_with(record(10, 11), HashMap::new());
        assert!(inputs.adt(1, at(5, 5)).unwrap().is_none());
        let error = inputs.adt(2, at(2, 3)).unwrap_err();
        assert!(matches!(error, CollisionError::InvalidRequest(_)));
        assert_eq!(inputs.adts(), vec![at(2, 3)]);
    }

    #[test]
    fn a_second_group_read_is_a_cache_hit() {
        let mut group = b"PGOM".to_vec();
        group.extend_from_slice(&68u32.to_le_bytes());
        group.extend_from_slice(&[0u8; 68]);
        let inputs = inputs_with(record(10, 11), HashMap::from([(300, group)]));
        let root = WmoRootInput {
            file: FileKey {
                file_id: 77,
                content_key: key_of(77),
            },
            root: wowread::wmo_collision::WmoCollisionRoot {
                flags: 0,
                bounds: ([0.0; 3], [1.0; 3]),
                groups: Vec::new(),
                doodad_sets: Vec::new(),
                doodads: Vec::new(),
            },
            group_files: vec![Some(FileKey {
                file_id: 300,
                content_key: key_of(300),
            })],
        };
        let first = inputs.wmo_group(&root, 0).unwrap();
        assert!(first.is_some());
        assert_eq!(inputs.cache_stats().model_hits, 0);
        let second = inputs.wmo_group(&root, 0).unwrap();
        assert!(second.is_some());
        assert_eq!(inputs.cache_stats().model_hits, 1);
        assert!(inputs.wmo_group(&root, 5).unwrap().is_none());
    }

    #[test]
    fn an_adt_with_unparsable_bytes_is_an_adt_error_and_a_missing_one_too() {
        let inputs = inputs_with(record(10, 11), HashMap::from([(10, vec![1, 2, 3])]));
        let error = inputs.adt(1, at(2, 3)).unwrap_err();
        assert!(matches!(error, CollisionError::Adt { .. }));
        let absent = inputs_with(record(10, 11), HashMap::new());
        let error = absent.adt(1, at(2, 3)).unwrap_err();
        assert!(matches!(
            error,
            CollisionError::Adt {
                source: WowReadError::MissingFile(_),
                ..
            }
        ));
    }

    #[test]
    fn a_wmo_root_or_m2_that_cannot_be_read_or_parsed_is_a_read_error() {
        let inputs = inputs_with(
            record(10, 11),
            HashMap::from([(500, vec![1, 2, 3]), (600, vec![1, 2, 3])]),
        );
        let garbage_root = inputs.wmo_root(&ModelRef::FileDataId(500)).unwrap_err();
        assert!(matches!(garbage_root, CollisionError::Read { .. }));
        let missing_root = inputs.wmo_root(&ModelRef::FileDataId(501)).unwrap_err();
        assert!(matches!(
            missing_root,
            CollisionError::Read {
                source: WowReadError::MissingFile(_),
                ..
            }
        ));
        let garbage_m2 = inputs.m2(&ModelRef::FileDataId(600)).unwrap_err();
        assert!(matches!(garbage_m2, CollisionError::Read { .. }));
        let missing_m2 = inputs.m2(&ModelRef::FileDataId(601)).unwrap_err();
        assert!(matches!(
            missing_m2,
            CollisionError::Read {
                source: WowReadError::MissingFile(_),
                ..
            }
        ));
    }

    #[test]
    fn a_model_path_the_listfile_does_not_know_has_no_model() {
        let inputs = inputs_with(record(10, 11), HashMap::new());
        let unknown = ModelRef::Path("world/unknown.m2".to_owned());
        assert!(inputs.m2(&unknown).unwrap().is_none());
        assert!(inputs.wmo_root(&unknown).unwrap().is_none());
    }

    #[test]
    fn a_wdt_object_file_the_install_lacks_is_an_error_like_a_missing_root() {
        let only_root = HashMap::from([(10, Vec::new())]);
        let inputs = inputs_with(record(10, 11), only_root);
        let error = inputs.object_tiles(None).unwrap_err();
        assert!(matches!(
            error,
            CollisionError::Adt {
                source: WowReadError::MissingFile(_),
                ..
            }
        ));
        let no_root = inputs_with(record(10, 11), HashMap::from([(11, Vec::new())]));
        assert!(no_root.object_tiles(None).is_err());
    }

    #[test]
    fn a_tile_without_an_object_file_has_no_objects_and_an_unlisted_tile_is_refused() {
        let inputs = inputs_with(record(10, 0), HashMap::from([(10, Vec::new())]));
        let tiles = inputs.object_tiles(None).unwrap();
        assert_eq!(tiles.len(), 1);
        assert!(tiles[0].obj0.is_none());
        assert!(tiles[0].wmo.is_empty() && tiles[0].m2.is_empty());
        let error = inputs.object_tiles(Some(&[at(9, 9)])).unwrap_err();
        assert!(matches!(error, CollisionError::InvalidRequest(_)));
    }

    /// Counts the model reads and the threads that made them.
    #[derive(Default)]
    struct RecordingInputs {
        root: Option<Arc<WmoRootInput>>,
        root_reads: Mutex<Vec<ModelRef>>,
        m2_reads: Mutex<Vec<ModelRef>>,
        threads: Mutex<HashSet<std::thread::ThreadId>>,
    }

    impl CollisionInputs for RecordingInputs {
        fn adt(
            &self,
            _map_id: u32,
            _tile: AdtCoord,
        ) -> Result<Option<Arc<AdtCollision>>, CollisionError> {
            Ok(None)
        }

        fn wmo_root(&self, model: &ModelRef) -> Result<Option<Arc<WmoRootInput>>, CollisionError> {
            lock(&self.root_reads).push(model.clone());
            lock(&self.threads).insert(std::thread::current().id());
            std::thread::sleep(std::time::Duration::from_millis(15));
            Ok(self.root.clone())
        }

        fn wmo_group(
            &self,
            _root: &WmoRootInput,
            _group: u16,
        ) -> Result<Option<Arc<WmoGroupCollision>>, CollisionError> {
            Ok(None)
        }

        fn m2(&self, model: &ModelRef) -> Result<Option<Arc<M2Input>>, CollisionError> {
            lock(&self.m2_reads).push(model.clone());
            lock(&self.threads).insert(std::thread::current().id());
            std::thread::sleep(std::time::Duration::from_millis(15));
            let file_id = match model {
                ModelRef::FileDataId(id) => *id,
                ModelRef::Path(_) => 0,
            };
            Ok(Some(Arc::new(M2Input {
                file: FileKey {
                    file_id,
                    content_key: [0; 16],
                },
                collision: Some(wowread::m2_collision::M2Collision {
                    positions: vec![[-1.0, -1.0, 0.0], [1.0, -1.0, 0.0], [1.0, 1.0, 0.0]],
                    triangles: vec![[0, 1, 2]],
                    face_normals: vec![[0.0, 0.0, 1.0]],
                    collision_box: ([-1.0, -1.0, 0.0], [1.0, 1.0, 0.0]),
                }),
            })))
        }
    }

    fn synthetic_root() -> Arc<WmoRootInput> {
        let doodad = |fdid: u32| wowread::wmo_collision::WmoDoodadDef {
            model: ModelRef::FileDataId(fdid),
            flags: 0,
            position: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            scale: 1.0,
        };
        Arc::new(WmoRootInput {
            file: FileKey {
                file_id: 100,
                content_key: [0; 16],
            },
            root: wowread::wmo_collision::WmoCollisionRoot {
                flags: 0,
                bounds: ([-5.0; 3], [5.0; 3]),
                groups: Vec::new(),
                doodad_sets: vec![wowread::wmo_collision::WmoDoodadSet {
                    name: "set".to_owned(),
                    start: 0,
                    count: 3,
                }],
                doodads: vec![doodad(600), doodad(601), doodad(600)],
            },
            group_files: Vec::new(),
        })
    }

    /// Two tiles that list the same WMO twice (two doodad sets) and ten M2 placements of eight models.
    fn synthetic_tiles() -> Vec<ObjectTile> {
        let wmo_record = |unique_id: u32, doodad_set: u16| wowread::wmo::ModfEntry {
            file_data_id: Some(100),
            name_path: None,
            unique_id,
            position: [8000.0, 10.0, 8000.0],
            rotation_deg: [0.0; 3],
            bounds_min: [7990.0, 0.0, 7990.0],
            bounds_max: [8010.0, 20.0, 8010.0],
            scale: 1.0,
            raw_scale: 0,
            flags: 0,
            doodad_set,
            name_set: 0,
        };
        let m2_record = |unique_id: u32, model: u32| wowread::m2::MddfEntry {
            file_data_id: Some(model),
            name_path: None,
            unique_id,
            position: [8100.0 + f64::from(unique_id), 5.0, 8100.0],
            rotation_deg: [0.0; 3],
            scale: 1.0,
            raw_scale: 0,
            flags: 0,
        };
        let tile = |x: u8| ObjectTile {
            tile: AdtCoord { x, y: 20 },
            root: FileKey {
                file_id: 1,
                content_key: [0; 16],
            },
            obj0: None,
            wmo: Vec::new(),
            m2: Vec::new(),
        };
        let mut first = tile(30);
        let mut second = tile(31);
        first.wmo = vec![wmo_record(1, 0), wmo_record(2, 0)];
        second.wmo = vec![wmo_record(3, 1)];
        first.m2 = (0..6).map(|id| m2_record(10 + id, 400 + id % 4)).collect();
        second.m2 = (0..6).map(|id| m2_record(20 + id, 404 + id % 4)).collect();
        vec![first, second]
    }

    fn pool() -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap()
    }

    #[test]
    fn prefetch_reads_each_distinct_model_once_on_more_than_one_thread() {
        let inputs = RecordingInputs {
            root: Some(synthetic_root()),
            ..RecordingInputs::default()
        };
        prefetch_models(&pool(), &inputs, &synthetic_tiles());
        let roots = lock(&inputs.root_reads).clone();
        assert_eq!(roots, vec![ModelRef::FileDataId(100)]);
        let mut m2s = lock(&inputs.m2_reads).clone();
        m2s.sort();
        let expected: Vec<ModelRef> = (400..408)
            .chain([600, 601])
            .map(ModelRef::FileDataId)
            .collect();
        assert_eq!(m2s, expected);
        assert!(lock(&inputs.threads).len() > 1);
    }

    #[test]
    fn the_index_built_after_a_prefetch_equals_the_index_built_without_one() {
        let build = |prefetch: bool| {
            let inputs = RecordingInputs {
                root: Some(synthetic_root()),
                ..RecordingInputs::default()
            };
            if prefetch {
                prefetch_models(&pool(), &inputs, &synthetic_tiles());
            }
            let (index, report) = bakers::collision::build_placement_index(
                1,
                synthetic_tiles(),
                &inputs,
                &CollisionLimits::default(),
            )
            .unwrap();
            let everything = wowread::world_frame::HorizontalBox {
                min_x: -40_000.0,
                min_y: -40_000.0,
                max_x: 40_000.0,
                max_y: 40_000.0,
            };
            let rows: Vec<_> = index
                .placements_in(&everything)
                .into_iter()
                .cloned()
                .collect();
            (rows, report)
        };
        let (plain_rows, plain_report) = build(false);
        let (warm_rows, warm_report) = build(true);
        assert!(!plain_rows.is_empty());
        assert_eq!(plain_rows, warm_rows);
        assert_eq!(plain_report, warm_report);
    }

    #[test]
    fn prefetch_ignores_a_model_that_cannot_be_read() {
        let inputs = RecordingInputs::default();
        prefetch_models(&pool(), &inputs, &synthetic_tiles());
        assert!(lock(&inputs.m2_reads).len() >= 8);
    }
}
