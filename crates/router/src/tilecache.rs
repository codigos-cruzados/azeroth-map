//! Per-map navmesh worlds, residency policy, byte-bounded LRU ledger, request pins and generation swap
//! (part 04 sections 2.9 and 3.2).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};

use navmesh::{AdtKey, Generation, NavError, NavWorld, PreparedAdt, WhpaGraph, WorldSpec};

use crate::api::Residency;
use crate::budget::RESIDENT_BYTES_PER_FILE_BYTE;
use crate::oracle::OracleError;

/// Reads and prepares `WNAV` files for a world; implemented by `routerd::loader` with its prepare threads.
pub trait AdtLoader: Send + Sync {
    /// Reads every file of `adts` (relative to the map's nav directory) and calls `world.prepare` on each, in
    /// parallel. Never fails as a whole: each entry carries its own result.
    fn load(
        &self,
        world: &NavWorld,
        adts: &[AdtFile],
    ) -> Vec<(AdtKey, Result<PreparedAdt, LoadError>)>;
}

/// One `baked` ADT of an index: key, file name and byte count (part 02 section 6.5).
#[derive(Clone, Debug)]
pub struct AdtFile {
    /// Grid key of the ADT.
    pub adt: AdtKey,
    /// File name relative to the map's nav directory.
    pub file: String,
    /// File size in bytes as recorded in the nav index.
    pub bytes: u64,
}

/// Why one ADT did not load.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    /// The file is missing or unreadable (`io::ErrorKind` as text, no path).
    #[error("read failed: {0}")]
    Read(String),
    /// `NavWorld::prepare` refused the bytes (`HashMismatch` and the header errors of part 02 section 2.5).
    #[error("prepare failed: {0}")]
    Prepare(navmesh::NavError),
}

/// Boot values of the planner.
#[derive(Clone, Debug)]
pub struct RouterConfig {
    /// Byte budget for resident navmesh tiles across all maps.
    pub tile_budget_bytes: u64,
}

/// One map's navmesh generation, ready to stage.
pub struct MapGeneration {
    /// World specification built from the nav index and islands table.
    pub spec: WorldSpec,
    /// Baked ADT files of this generation.
    pub files: Vec<AdtFile>,
    /// `adts[]` entries with status `failed` or `pending` (they hold no file).
    pub unbaked: Vec<AdtKey>,
    /// `links[]` of the index as `(linkId, geometryHash)`.
    pub links: Vec<(u32, String)>,
    /// Optional baked `WHPA` v1 hierarchical pathfinding graph for long ground routes.
    pub whpa: Option<Arc<WhpaGraph>>,
}

/// Staging failure.
#[derive(Debug, thiserror::Error)]
pub enum StageError {
    /// `NavWorld::new` rejected the world specification.
    #[error("world: {0}")]
    World(navmesh::NavError),
}

/// What `build_slot` measured while loading one generation; `router-golden-routes` copies it into `StageReport`.
#[derive(Clone, Debug)]
pub struct SlotReport {
    /// ADTs loaded into the new world.
    pub adts_loaded: u32,
    /// `NavWorld::resident_bytes()` of the new world after loading.
    pub resident_bytes: u64,
    /// ADTs that failed to load, each with the failure text.
    pub load_failures: Vec<(AdtKey, String)>,
    /// True when loading stopped because the measured bytes crossed `budget / 2` and the process went `lazy`.
    pub residency_fallback: bool,
}

/// Computes the expected resident bytes of one or more `WNAV` files from their file size using
/// [`RESIDENT_BYTES_PER_FILE_BYTE`].
#[must_use]
pub(crate) fn expected_resident_bytes(file_bytes: u64) -> u64 {
    #[allow(
        clippy::cast_precision_loss,
        reason = "byte sizes below 2^52 are exact in f64; larger values saturate to u64::MAX"
    )]
    let raw = (file_bytes as f64) * RESIDENT_BYTES_PER_FILE_BYTE;
    if !raw.is_finite() || raw <= 0.0 {
        return 0;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "upper bound check against u64::MAX before narrowing cast"
    )]
    if raw >= u64::MAX as f64 {
        return u64::MAX;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "raw is finite, positive and strictly below u64::MAX"
    )]
    let rounded = raw.ceil() as u64;
    rounded
}

/// Decides the global residency mode from the total baked file bytes across all maps and the tile budget.
///
/// Returns [`Residency::AllResident`] when `RESIDENT_BYTES_PER_FILE_BYTE * total_file_bytes <= tile_budget_bytes / 2`,
/// and [`Residency::Lazy`] otherwise.
#[must_use]
pub fn decide_residency(total_file_bytes: u64, tile_budget_bytes: u64) -> Residency {
    let half_budget = tile_budget_bytes / 2;
    let expected = expected_resident_bytes(total_file_bytes);
    if expected <= half_budget {
        Residency::AllResident
    } else {
        Residency::Lazy
    }
}

/// Identifies one resident ADT inside [`ResidencyLedger`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LedgerKey {
    /// Map id.
    pub map_id: u32,
    /// Generation id of the map slot.
    pub generation: Generation,
    /// Grid key of the ADT.
    pub adt: AdtKey,
}

impl Ord for LedgerKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.map_id, self.generation.0, self.adt).cmp(&(
            other.map_id,
            other.generation.0,
            other.adt,
        ))
    }
}

impl PartialOrd for LedgerKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// One resident ADT tracked by [`ResidencyLedger`].
#[derive(Clone, Copy, Debug)]
struct LedgerEntry {
    bytes: u64,
    last_use: u64,
    pins: u32,
    active: bool,
}

/// Pure byte-bounded LRU residency ledger tracking resident ADTs, last-use ticks, request pins and
/// retired generations.
#[derive(Clone, Debug)]
pub struct ResidencyLedger {
    entries: BTreeMap<LedgerKey, LedgerEntry>,
    budget_bytes: u64,
    pin_cap_bytes: u64,
    tick: u64,
    resident_total: u64,
    active_resident_total: u64,
}

impl ResidencyLedger {
    /// Creates an empty ledger with `budget_bytes` total tile budget and `budget_bytes / 2` per-request pin cap.
    #[must_use]
    pub fn new(budget_bytes: u64) -> Self {
        Self {
            entries: BTreeMap::new(),
            budget_bytes,
            pin_cap_bytes: budget_bytes / 2,
            tick: 0,
            resident_total: 0,
            active_resident_total: 0,
        }
    }

    /// Returns the total tile budget in bytes.
    #[must_use]
    pub fn budget_bytes(&self) -> u64 {
        self.budget_bytes
    }

    /// Returns the per-request pin cap in bytes (`budget / 2`).
    #[must_use]
    pub fn pin_cap_bytes(&self) -> u64 {
        self.pin_cap_bytes
    }

    /// Returns total resident bytes across all live worlds (active and retired).
    #[must_use]
    pub fn resident_bytes(&self) -> u64 {
        self.resident_total
    }

    /// Returns resident bytes across active (non-retired) generations only.
    #[must_use]
    pub fn active_resident_bytes(&self) -> u64 {
        self.active_resident_total
    }

    /// Returns resident bytes across all live worlds excluding entries belonging to `map_id`.
    #[must_use]
    pub fn resident_bytes_excluding_map(&self, map_id: u32) -> u64 {
        self.entries
            .iter()
            .filter(|(key, _)| key.map_id != map_id)
            .map(|(_, entry)| entry.bytes)
            .fold(0_u64, u64::saturating_add)
    }

    /// Returns true when `key` is currently tracked as resident.
    #[must_use]
    pub fn contains(&self, key: LedgerKey) -> bool {
        self.entries.contains_key(&key)
    }

    /// Returns the resident byte count of `key`, or `None` when not resident.
    #[must_use]
    pub fn entry_bytes(&self, key: LedgerKey) -> Option<u64> {
        self.entries.get(&key).map(|entry| entry.bytes)
    }

    /// Returns true when `key` is resident and currently pinned by at least one request.
    #[must_use]
    pub fn is_pinned(&self, key: LedgerKey) -> bool {
        self.entries.get(&key).is_some_and(|entry| entry.pins > 0)
    }

    /// Advances the internal LRU clock and returns the new tick.
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    /// Updates `key`'s last-use tick when present.
    pub fn touch(&mut self, key: LedgerKey) {
        let now = self.next_tick();
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_use = now;
        }
    }

    /// Increments the pin count of `key` and refreshes its last-use tick. Returns `true` when present.
    pub fn pin(&mut self, key: LedgerKey) -> bool {
        let now = self.next_tick();
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.pins = entry.pins.saturating_add(1);
            entry.last_use = now;
            return true;
        }
        false
    }

    /// Decrements the pin count of `key` when present.
    pub fn unpin(&mut self, key: LedgerKey) {
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.pins = entry.pins.saturating_sub(1);
        }
    }

    /// Checks whether adding `additional_bytes` to `current_pinned_bytes` stays within [`Self::pin_cap_bytes`].
    ///
    /// # Errors
    /// [`OracleError::PinCapExceeded`] when the new total exceeds `budget / 2`.
    pub fn check_pin_cap(
        &self,
        current_pinned_bytes: u64,
        additional_bytes: u64,
    ) -> Result<u64, OracleError> {
        let next = current_pinned_bytes.saturating_add(additional_bytes);
        if next > self.pin_cap_bytes {
            return Err(OracleError::PinCapExceeded);
        }
        Ok(next)
    }

    /// Records an ADT loaded during staging (`active = false` until swapped in).
    pub fn record_staged(&mut self, key: LedgerKey, bytes: u64) {
        let now = self.next_tick();
        if let Some(old) = self.entries.insert(
            key,
            LedgerEntry {
                bytes,
                last_use: now,
                pins: 0,
                active: false,
            },
        ) {
            self.resident_total = self.resident_total.saturating_sub(old.bytes);
            if old.active {
                self.active_resident_total = self.active_resident_total.saturating_sub(old.bytes);
            }
        }
        self.resident_total = self.resident_total.saturating_add(bytes);
    }

    /// Admits `key` of `bytes` into the active set, evicting least-recently-used unpinned active entries
    /// before admitting so that active resident bytes never exceed `budget_bytes`.
    ///
    /// When `pinned` is true, the entry starts with pin count 1 (or increments its pin count if already
    /// resident). Returns the evicted keys in eviction order.
    ///
    /// # Errors
    /// [`OracleError::PinCapExceeded`] when even after evicting every unpinned active entry, admitting
    /// `bytes` would push active resident bytes above `budget_bytes`.
    pub fn admit(
        &mut self,
        key: LedgerKey,
        bytes: u64,
        pinned: bool,
    ) -> Result<Vec<LedgerKey>, OracleError> {
        self.admit_with_active(key, bytes, pinned, true)
    }

    /// Admits `key` with explicit `active` status (false for a staging slot not yet swapped in).
    ///
    /// # Errors
    /// [`OracleError::PinCapExceeded`] when active resident bytes cannot accommodate `bytes`.
    fn admit_with_active(
        &mut self,
        key: LedgerKey,
        bytes: u64,
        pinned: bool,
        active: bool,
    ) -> Result<Vec<LedgerKey>, OracleError> {
        let now = self.next_tick();
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_use = now;
            if pinned {
                entry.pins = entry.pins.saturating_add(1);
            }
            return Ok(Vec::new());
        }

        // Collect eviction candidates: active, unpinned entries ordered by oldest last_use first.
        let mut candidates: Vec<(u64, LedgerKey, u64)> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.active && entry.pins == 0)
            .map(|(k, entry)| (entry.last_use, *k, entry.bytes))
            .collect();
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut projected_total = self.resident_total.saturating_add(bytes);
        let mut projected_active = if active {
            self.active_resident_total.saturating_add(bytes)
        } else {
            self.active_resident_total
        };
        let mut evicted = Vec::new();

        for (_, cand_key, cand_bytes) in candidates {
            if projected_total <= self.budget_bytes && projected_active <= self.budget_bytes {
                break;
            }
            projected_total = projected_total.saturating_sub(cand_bytes);
            projected_active = projected_active.saturating_sub(cand_bytes);
            evicted.push(cand_key);
        }

        // Active resident bytes (old worlds aside) must never exceed the budget after a commit.
        if projected_active > self.budget_bytes {
            return Err(OracleError::PinCapExceeded);
        }

        for evict_key in &evicted {
            if let Some(removed) = self.entries.remove(evict_key) {
                self.resident_total = self.resident_total.saturating_sub(removed.bytes);
                if removed.active {
                    self.active_resident_total =
                        self.active_resident_total.saturating_sub(removed.bytes);
                }
            }
        }

        self.entries.insert(
            key,
            LedgerEntry {
                bytes,
                last_use: now,
                pins: u32::from(pinned),
                active,
            },
        );
        self.resident_total = self.resident_total.saturating_add(bytes);
        if active {
            self.active_resident_total = self.active_resident_total.saturating_add(bytes);
        }

        Ok(evicted)
    }

    /// Removes `key` from the ledger and returns its byte count if it was present.
    pub fn remove(&mut self, key: LedgerKey) -> Option<u64> {
        let removed = self.entries.remove(&key)?;
        self.resident_total = self.resident_total.saturating_sub(removed.bytes);
        if removed.active {
            self.active_resident_total = self.active_resident_total.saturating_sub(removed.bytes);
        }
        Some(removed.bytes)
    }

    /// Marks every entry of `(map_id, generation)` as active (called when a slot is swapped in).
    pub fn activate_generation(&mut self, map_id: u32, generation: Generation) {
        for (key, entry) in &mut self.entries {
            if key.map_id == map_id && key.generation == generation && !entry.active {
                entry.active = true;
                self.active_resident_total = self.active_resident_total.saturating_add(entry.bytes);
            }
        }
    }

    /// Marks every entry of `(map_id, generation)` as retired (no longer evicted by LRU; bytes remain
    /// counted until the old world drops).
    pub fn retire_generation(&mut self, map_id: u32, generation: Generation) {
        for (key, entry) in &mut self.entries {
            if key.map_id == map_id && key.generation == generation && entry.active {
                entry.active = false;
                self.active_resident_total = self.active_resident_total.saturating_sub(entry.bytes);
            }
        }
    }

    /// Removes every entry of `(map_id, generation)` once its world drops.
    pub fn drop_generation(&mut self, map_id: u32, generation: Generation) {
        let mut removed_total = 0_u64;
        let mut removed_active = 0_u64;
        self.entries.retain(|key, entry| {
            let matches = key.map_id == map_id && key.generation == generation;
            if matches {
                removed_total = removed_total.saturating_add(entry.bytes);
                if entry.active {
                    removed_active = removed_active.saturating_add(entry.bytes);
                }
            }
            !matches
        });
        self.resident_total = self.resident_total.saturating_sub(removed_total);
        self.active_resident_total = self.active_resident_total.saturating_sub(removed_active);
    }
}

/// Maximum number of single-ADT `WHPA` endpoint portal link lists cached per [`MapSlot`].
const MAX_SLOT_PORTAL_CACHE_ENTRIES: usize = 2_048;

/// Cache key for generation-scoped single-ADT `WHPA` endpoint portal links.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SlotPortalCacheKey {
    /// Endpoint position bits `(x, y, z)`.
    pub(crate) point_bits: [u32; 3],
    /// Endpoint ADT.
    pub(crate) adt: AdtKey,
    /// `true` for entry (`endpoint -> portal`), `false` for exit (`portal -> endpoint`).
    pub(crate) is_entry: bool,
    /// `CostProfile::fingerprint()` of the traveller profile.
    pub(crate) cost_fp: u64,
    /// Mounted `remount_s` fingerprint (`0` when on foot) so hot-reloaded curated constants
    /// invalidate cached swim-exit durations without a navmesh rebuild.
    pub(crate) remount_fp: u64,
    /// Region rule fingerprint (`0` when no region rule is active).
    pub(crate) region_fp: u64,
}

/// One cached single-ADT portal connection stored in [`MapSlot`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct SlotPortalLink {
    /// Global portal id in [`WhpaGraph`].
    pub(crate) portal_id: u32,
    /// Detour traversal cost in cost units.
    pub(crate) cost: f32,
    /// Travel duration in seconds under the request cost model.
    pub(crate) duration_s: f64,
    /// 3D path length in yards.
    pub(crate) length_yd: f64,
}

/// One map's navmesh world for a single generation, together with its file table, unloadable ADT set
/// and off-mesh link metadata.
pub struct MapSlot {
    map_id: u32,
    generation: Generation,
    world: RwLock<NavWorld>,
    files: BTreeMap<AdtKey, AdtFile>,
    unloadable: RwLock<BTreeSet<AdtKey>>,
    links: Vec<(u32, String)>,
    whpa: Option<Arc<WhpaGraph>>,
    portal_cache: Mutex<HashMap<SlotPortalCacheKey, Vec<SlotPortalLink>>>,
    ledger: Weak<Mutex<ResidencyLedger>>,
}

impl MapSlot {
    /// Returns the map id of this slot.
    #[must_use]
    pub fn map_id(&self) -> u32 {
        self.map_id
    }

    /// Returns the nav generation of this slot.
    #[must_use]
    pub fn generation(&self) -> Generation {
        self.generation
    }

    /// Returns the index links `(linkId, geometryHash)` of this generation.
    #[must_use]
    pub fn links(&self) -> &[(u32, String)] {
        &self.links
    }

    /// Returns the baked `WHPA` v1 hierarchical pathfinding graph of this generation, if present.
    #[must_use]
    pub fn whpa(&self) -> Option<&WhpaGraph> {
        self.whpa.as_deref()
    }

    /// Looks up cached single-ADT `WHPA` portal links for `key`.
    pub(crate) fn cached_portal_links(
        &self,
        key: &SlotPortalCacheKey,
    ) -> Option<Vec<SlotPortalLink>> {
        let guard = self
            .portal_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.get(key).cloned()
    }

    /// Inserts single-ADT `WHPA` portal links into this generation's bounded cache.
    pub(crate) fn store_portal_links(&self, key: SlotPortalCacheKey, links: Vec<SlotPortalLink>) {
        let mut guard = self
            .portal_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.len() >= MAX_SLOT_PORTAL_CACHE_ENTRIES && !guard.contains_key(&key) {
            guard.clear();
        }
        guard.insert(key, links);
    }

    /// Returns the current `NavWorld::resident_bytes()` of this slot.
    #[must_use]
    pub fn resident_bytes(&self) -> u64 {
        let world = self.world.read().unwrap_or_else(PoisonError::into_inner);
        u64::try_from(world.resident_bytes()).unwrap_or(u64::MAX)
    }

    /// Returns true when `adt` is marked unloadable for the rest of this generation.
    #[must_use]
    pub fn is_unloadable(&self, adt: AdtKey) -> bool {
        let set = self
            .unloadable
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        set.contains(&adt)
    }

    /// Returns the [`AdtFile`] entry for `adt`, if baked in this generation.
    #[must_use]
    pub fn adt_file(&self, adt: AdtKey) -> Option<&AdtFile> {
        self.files.get(&adt)
    }

    /// Acquires a read guard on the underlying [`NavWorld`].
    pub(crate) fn read_world(&self) -> std::sync::RwLockReadGuard<'_, NavWorld> {
        self.world.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Acquires a write guard on the underlying [`NavWorld`].
    pub(crate) fn write_world(&self) -> std::sync::RwLockWriteGuard<'_, NavWorld> {
        self.world.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Marks `adt` as unloadable for the rest of this generation.
    pub(crate) fn mark_unloadable(&self, adt: AdtKey) {
        let mut set = self
            .unloadable
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        set.insert(adt);
    }
}

impl Drop for MapSlot {
    fn drop(&mut self) {
        if let Some(ledger) = self.ledger.upgrade() {
            let mut guard = ledger.lock().unwrap_or_else(PoisonError::into_inner);
            guard.drop_generation(self.map_id, self.generation);
        }
    }
}

/// Request-scoped ADT pins released automatically when the request's `NavOracles` drops.
pub(crate) struct RequestPins {
    ledger: Arc<Mutex<ResidencyLedger>>,
    pinned: BTreeMap<LedgerKey, u64>,
    permanent: BTreeSet<LedgerKey>,
    pinned_expected_bytes: u64,
}

impl RequestPins {
    /// Creates an empty pin set bound to `ledger`.
    pub(crate) fn new(ledger: Arc<Mutex<ResidencyLedger>>) -> Self {
        Self {
            ledger,
            pinned: BTreeMap::new(),
            permanent: BTreeSet::new(),
            pinned_expected_bytes: 0,
        }
    }

    /// Returns true when `key` is already pinned by this request.
    pub(crate) fn contains(&self, key: LedgerKey) -> bool {
        self.pinned.contains_key(&key)
    }

    /// Records `key` as pinned by this request with `expected_bytes`.
    pub(crate) fn insert(&mut self, key: LedgerKey, expected_bytes: u64) {
        if self.pinned.insert(key, expected_bytes).is_none() {
            self.pinned_expected_bytes = self.pinned_expected_bytes.saturating_add(expected_bytes);
        }
    }

    /// Marks every currently pinned key as permanent for the remainder of the request.
    pub(crate) fn mark_permanent(&mut self) {
        self.permanent.extend(self.pinned.keys().copied());
    }

    /// Releases every transient pin (not in `permanent`) so sequential walks do not accumulate
    /// pins past `budget / 2`.
    pub(crate) fn release_transient(&mut self) {
        let transient: Vec<LedgerKey> = self
            .pinned
            .keys()
            .copied()
            .filter(|key| !self.permanent.contains(key))
            .collect();
        if transient.is_empty() {
            return;
        }
        {
            let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
            for key in &transient {
                ledger.unpin(*key);
            }
        }
        for key in &transient {
            self.pinned.remove(key);
        }
        self.pinned_expected_bytes = self
            .pinned
            .values()
            .copied()
            .fold(0_u64, u64::saturating_add);
    }

    /// Returns total expected resident bytes pinned by this request.
    pub(crate) fn pinned_expected_bytes(&self) -> u64 {
        self.pinned_expected_bytes
    }
}

impl Drop for RequestPins {
    fn drop(&mut self) {
        if self.pinned.is_empty() {
            return;
        }
        let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
        for &key in self.pinned.keys() {
            ledger.unpin(key);
        }
    }
}

/// Outcome of one [`TileCache::load_adts`] call.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LoadBatch {
    /// Number of ADTs newly committed to the world.
    pub(crate) loaded: u32,
    /// Number of requested ADTs already resident (or admitted concurrently) and pinned for this request.
    pub(crate) pinned_resident: u32,
    /// Number of ADTs evicted from live worlds before committing.
    pub(crate) evicted: u32,
    /// True when at least one requested ADT was unloadable or failed to load.
    pub(crate) tiles_missing: bool,
}

/// Maximum number of ADTs prepared per disk batch in [`TileCache::load_adts`] to cap transient heap.
const LOAD_BATCH_ADTS: usize = 8;

/// Per-map navmesh slot cache, residency state, byte-bounded LRU ledger and ADT loader.
pub struct TileCache {
    config: RouterConfig,
    slots: RwLock<BTreeMap<u32, Arc<MapSlot>>>,
    residency: RwLock<Option<Residency>>,
    ledger: Arc<Mutex<ResidencyLedger>>,
    commit_lock: Mutex<()>,
    loader: Arc<dyn AdtLoader>,
}

impl TileCache {
    /// Creates an empty tile cache with `config` and `loader`.
    #[must_use]
    pub fn new(config: RouterConfig, loader: Arc<dyn AdtLoader>) -> Self {
        let ledger = Arc::new(Mutex::new(ResidencyLedger::new(config.tile_budget_bytes)));
        Self {
            config,
            slots: RwLock::new(BTreeMap::new()),
            residency: RwLock::new(None),
            ledger,
            commit_lock: Mutex::new(()),
            loader,
        }
    }

    /// Sets the global residency mode once from `total_file_bytes`; later calls keep the first answer
    /// (or [`Residency::Lazy`] if staging already fell back).
    pub fn set_residency(&self, total_file_bytes: u64) -> Residency {
        let mut guard = self
            .residency
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(current) = *guard {
            return current;
        }
        let decided = decide_residency(total_file_bytes, self.config.tile_budget_bytes);
        *guard = Some(decided);
        decided
    }

    /// Returns the current residency mode (`Lazy` until [`Self::set_residency`] decides otherwise).
    #[must_use]
    pub fn residency(&self) -> Residency {
        let guard = self
            .residency
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        guard.unwrap_or(Residency::Lazy)
    }

    /// Builds a [`MapSlot`] for `generation`, eagerly loading all baked ADTs when the cache is in
    /// [`Residency::AllResident`] mode.
    ///
    /// If measured resident bytes cross `budget / 2` while loading, loading stops, the cache switches
    /// permanently to [`Residency::Lazy`], and [`SlotReport::residency_fallback`] is set to `true`.
    ///
    /// # Errors
    /// [`StageError::World`] when `NavWorld::new` rejects `generation.spec`.
    pub fn build_slot(
        &self,
        generation: MapGeneration,
    ) -> Result<(Arc<MapSlot>, SlotReport), StageError> {
        let map_id = generation.spec.map_id;
        let nav_gen = generation.spec.generation;
        let mut world = NavWorld::new(generation.spec).map_err(StageError::World)?;
        let mut files = BTreeMap::new();
        for file in &generation.files {
            files.insert(file.adt, file.clone());
        }
        let mut unloadable: BTreeSet<AdtKey> = generation.unbaked.into_iter().collect();

        let mut adts_loaded: u32 = 0;
        let mut load_failures: Vec<(AdtKey, String)> = Vec::new();
        let mut residency_fallback = false;

        if self.residency() == Residency::AllResident && !generation.files.is_empty() {
            let half_budget = self.config.tile_budget_bytes / 2;
            let other_maps_bytes = {
                let ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
                ledger.resident_bytes_excluding_map(map_id)
            };
            let results = self.loader.load(&world, &generation.files);
            for (adt, outcome) in results {
                match outcome {
                    Err(err) => {
                        unloadable.insert(adt);
                        load_failures.push((adt, err.to_string()));
                    }
                    Ok(prepared) => {
                        let prepared_bytes =
                            u64::try_from(prepared.resident_bytes()).unwrap_or(u64::MAX);
                        let world_bytes = u64::try_from(world.resident_bytes()).unwrap_or(u64::MAX);
                        let projected = other_maps_bytes
                            .saturating_add(world_bytes)
                            .saturating_add(prepared_bytes);
                        if projected > half_budget {
                            let mut mode = self
                                .residency
                                .write()
                                .unwrap_or_else(PoisonError::into_inner);
                            *mode = Some(Residency::Lazy);
                            residency_fallback = true;
                            break;
                        }
                        if let Err(err) = world.commit(prepared) {
                            unloadable.insert(adt);
                            load_failures.push((adt, err.to_string()));
                        } else {
                            let key = LedgerKey {
                                map_id,
                                generation: nav_gen,
                                adt,
                            };
                            let mut ledger =
                                self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
                            ledger.record_staged(key, prepared_bytes);
                            adts_loaded = adts_loaded.saturating_add(1);
                        }
                    }
                }
            }
        }

        let resident_bytes = u64::try_from(world.resident_bytes()).unwrap_or(u64::MAX);
        let slot = Arc::new(MapSlot {
            map_id,
            generation: nav_gen,
            world: RwLock::new(world),
            files,
            unloadable: RwLock::new(unloadable),
            links: generation.links,
            whpa: generation.whpa,
            portal_cache: Mutex::new(HashMap::new()),
            ledger: Arc::downgrade(&self.ledger),
        });
        let report = SlotReport {
            adts_loaded,
            resident_bytes,
            load_failures,
            residency_fallback,
        };
        Ok((slot, report))
    }

    /// Atomically installs `slot` as the active generation for its map and returns the previous slot,
    /// if any.
    ///
    /// The previous slot's resident bytes remain counted in [`Self::resident_bytes`] until the last
    /// `Arc<MapSlot>` holding it drops.
    pub fn swap(&self, slot: Arc<MapSlot>) -> Option<Arc<MapSlot>> {
        let new_map_id = slot.map_id;
        let new_gen = slot.generation;
        let old = {
            let mut slots = self.slots.write().unwrap_or_else(PoisonError::into_inner);
            slots.insert(new_map_id, slot)
        };
        let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
        ledger.activate_generation(new_map_id, new_gen);
        if let Some(ref old_slot) = old {
            ledger.retire_generation(old_slot.map_id, old_slot.generation);
        }
        old
    }

    /// Removes the active slot of `map_id` (if present); in-flight requests holding an `Arc<MapSlot>`
    /// continue on it until they drop.
    pub fn remove(&self, map_id: u32) {
        let old = {
            let mut slots = self.slots.write().unwrap_or_else(PoisonError::into_inner);
            slots.remove(&map_id)
        };
        if let Some(old_slot) = old {
            let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
            ledger.retire_generation(old_slot.map_id, old_slot.generation);
        }
    }

    /// Returns the active [`MapSlot`] for `map_id`, if any.
    #[must_use]
    pub fn slot(&self, map_id: u32) -> Option<Arc<MapSlot>> {
        let slots = self.slots.read().unwrap_or_else(PoisonError::into_inner);
        slots.get(&map_id).cloned()
    }

    /// Returns total resident bytes across all live worlds (including retired worlds still held by
    /// running requests).
    #[must_use]
    pub fn resident_bytes(&self) -> u64 {
        let ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
        ledger.resident_bytes()
    }

    /// Creates a new [`RequestPins`] handle bound to this cache's ledger.
    pub(crate) fn new_request_pins(&self) -> RequestPins {
        RequestPins::new(Arc::clone(&self.ledger))
    }

    /// Returns true when `slot` is currently the active slot for its map.
    fn is_slot_active(&self, slot: &Arc<MapSlot>) -> bool {
        let slots = self.slots.read().unwrap_or_else(PoisonError::into_inner);
        slots
            .get(&slot.map_id)
            .is_some_and(|active| Arc::ptr_eq(active, slot))
    }

    /// Unloads a list of evicted keys from their corresponding active slots.
    fn unload_evicted(&self, current_slot: &Arc<MapSlot>, evicted: &[LedgerKey]) -> u32 {
        let mut count: u32 = 0;
        for key in evicted {
            let target =
                if key.map_id == current_slot.map_id && key.generation == current_slot.generation {
                    Some(Arc::clone(current_slot))
                } else {
                    let slots = self.slots.read().unwrap_or_else(PoisonError::into_inner);
                    slots
                        .get(&key.map_id)
                        .filter(|s| s.generation == key.generation)
                        .cloned()
                };
            if let Some(slot) = target {
                let mut world = slot.write_world();
                if world.unload(key.adt).is_ok() {
                    count = count.saturating_add(1);
                }
            }
        }
        count
    }

    /// Filters `to_load` against the per-request pin cap (or `pin_cap / 2` for unpinned preloads).
    fn filter_load_batch(
        &self,
        to_load: Vec<AdtFile>,
        pins: &RequestPins,
        is_preload: bool,
    ) -> Result<Vec<AdtFile>, OracleError> {
        let mut filtered = Vec::with_capacity(to_load.len());
        let pin_cap = {
            let ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
            ledger.pin_cap_bytes()
        };
        if is_preload {
            let preload_cap = pin_cap / 2;
            let mut preload_expected: u64 = 0;
            for file in to_load {
                let next = preload_expected.saturating_add(expected_resident_bytes(file.bytes));
                if next > preload_cap {
                    break;
                }
                preload_expected = next;
                filtered.push(file);
            }
            return Ok(filtered);
        }
        let mut projected_pinned = pins.pinned_expected_bytes();
        for file in to_load {
            let next = projected_pinned.saturating_add(expected_resident_bytes(file.bytes));
            if next > pin_cap {
                return Err(OracleError::PinCapExceeded);
            }
            projected_pinned = next;
            filtered.push(file);
        }
        Ok(filtered)
    }

    /// Ensures `adts` are resident and pinned for the calling request in `slot`.
    ///
    /// When `is_preload` is true, ADTs stay unpinned and hitting `pin_cap / 2` stops early without
    /// returning an error; otherwise exceeding `pin_cap` (`budget / 2`) returns
    /// [`OracleError::PinCapExceeded`].
    ///
    /// Never holds a map's read lock while acquiring a write lock.
    ///
    /// # Errors
    /// [`OracleError::PinCapExceeded`] when pinning would exceed `budget / 2` (and `!is_preload`) or
    /// the cache budget cannot accommodate the ADT; [`OracleError::Adapter`] on unexpected commit error.
    pub(crate) fn load_adts(
        &self,
        slot: &Arc<MapSlot>,
        adts: &[AdtKey],
        pins: &mut RequestPins,
        is_preload: bool,
    ) -> Result<LoadBatch, OracleError> {
        let mut batch = LoadBatch::default();
        if adts.is_empty() {
            return Ok(batch);
        }

        let mut already_resident: Vec<(AdtKey, u64)> = Vec::new();
        let mut to_load: Vec<AdtFile> = Vec::new();
        {
            let world = slot.read_world();
            for &adt in adts {
                if slot.is_unloadable(adt) {
                    batch.tiles_missing = true;
                    continue;
                }
                let Some(file) = slot.adt_file(adt) else {
                    batch.tiles_missing = true;
                    continue;
                };
                if world.is_resident(adt) {
                    already_resident.push((adt, expected_resident_bytes(file.bytes)));
                } else {
                    to_load.push(file.clone());
                }
            }
        }

        // Pin already-resident ADTs first (preloads only refresh LRU recency without pinning).
        if is_preload {
            let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
            for (adt, _) in already_resident {
                let key = LedgerKey {
                    map_id: slot.map_id,
                    generation: slot.generation,
                    adt,
                };
                ledger.touch(key);
            }
        } else {
            for (adt, expected) in already_resident {
                let key = LedgerKey {
                    map_id: slot.map_id,
                    generation: slot.generation,
                    adt,
                };
                if pins.contains(key) {
                    let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
                    ledger.touch(key);
                    continue;
                }
                let actual = {
                    let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
                    let actual = ledger.entry_bytes(key).unwrap_or(expected);
                    ledger.check_pin_cap(pins.pinned_expected_bytes(), actual)?;
                    if !ledger.pin(key) {
                        continue;
                    }
                    actual
                };
                pins.insert(key, actual);
                batch.pinned_resident = batch.pinned_resident.saturating_add(1);
            }
        }

        if to_load.is_empty() {
            return Ok(batch);
        }

        let filtered_to_load = self.filter_load_batch(to_load, pins, is_preload)?;

        if filtered_to_load.is_empty() {
            return Ok(batch);
        }

        // Prepare bounded chunks under read lock, then drop the read lock before committing.
        for chunk in filtered_to_load.chunks(LOAD_BATCH_ADTS) {
            let prepared_results = {
                let world = slot.read_world();
                self.loader.load(&world, chunk)
            };
            self.commit_prepared_batch(slot, prepared_results, pins, is_preload, &mut batch)?;
        }
        Ok(batch)
    }

    /// Commits a batch of prepared ADTs into `slot`, evicting LRU entries before each commit when
    /// needed and recording failures as unloadable for the rest of the generation.
    fn commit_prepared_batch(
        &self,
        slot: &Arc<MapSlot>,
        prepared_results: Vec<(AdtKey, Result<PreparedAdt, LoadError>)>,
        pins: &mut RequestPins,
        is_preload: bool,
        batch: &mut LoadBatch,
    ) -> Result<(), OracleError> {
        // Serialize eviction and commit across workers so ledger state and NavWorld never diverge.
        let _commit_guard = self
            .commit_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let slot_active = self.is_slot_active(slot);
        for (adt, outcome) in prepared_results {
            let Ok(prepared) = outcome else {
                slot.mark_unloadable(adt);
                batch.tiles_missing = true;
                continue;
            };
            let actual_bytes = u64::try_from(prepared.resident_bytes()).unwrap_or(u64::MAX);
            let key = LedgerKey {
                map_id: slot.map_id,
                generation: slot.generation,
                adt,
            };

            let evicted = {
                let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
                if ledger.contains(key) {
                    if is_preload {
                        ledger.touch(key);
                    } else {
                        if !pins.contains(key) {
                            let tracked = ledger.entry_bytes(key).unwrap_or(actual_bytes);
                            ledger.pin(key);
                            pins.insert(key, tracked);
                        }
                        batch.pinned_resident = batch.pinned_resident.saturating_add(1);
                    }
                    continue;
                }
                match ledger.admit_with_active(key, actual_bytes, !is_preload, slot_active) {
                    Ok(ev) => ev,
                    Err(err) => {
                        if is_preload {
                            return Ok(());
                        }
                        return Err(err);
                    }
                }
            };

            if !evicted.is_empty() {
                batch.evicted = batch
                    .evicted
                    .saturating_add(self.unload_evicted(slot, &evicted));
            }

            let commit_result = {
                let mut world = slot.write_world();
                world.commit(prepared)
            };
            match commit_result {
                Ok(()) => {
                    if !is_preload {
                        pins.insert(key, actual_bytes);
                    }
                    batch.loaded = batch.loaded.saturating_add(1);
                }
                Err(NavError::AlreadyResident(_)) => {
                    if !is_preload {
                        pins.insert(key, actual_bytes);
                    }
                    batch.pinned_resident = batch.pinned_resident.saturating_add(1);
                }
                Err(err) => {
                    let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
                    ledger.remove(key);
                    return Err(OracleError::Adapter(err));
                }
            }
        }
        Ok(())
    }

    /// Pins any already-resident ADTs in `adts` that are not yet pinned by this request (best-effort
    /// for snap/query residency protection without failing if the ADT is no longer resident).
    pub(crate) fn pin_resident(
        &self,
        slot: &Arc<MapSlot>,
        adts: &[AdtKey],
        pins: &mut RequestPins,
    ) -> Result<(), OracleError> {
        for &adt in adts {
            let key = LedgerKey {
                map_id: slot.map_id,
                generation: slot.generation,
                adt,
            };
            if pins.contains(key) {
                let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
                ledger.touch(key);
                continue;
            }
            let Some(file) = slot.adt_file(adt) else {
                continue;
            };
            let expected = expected_resident_bytes(file.bytes);
            let mut ledger = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
            if !ledger.contains(key) {
                continue;
            }
            let actual = ledger.entry_bytes(key).unwrap_or(expected);
            ledger.check_pin_cap(pins.pinned_expected_bytes(), actual)?;
            ledger.pin(key);
            pins.insert(key, actual);
        }
        Ok(())
    }
}
