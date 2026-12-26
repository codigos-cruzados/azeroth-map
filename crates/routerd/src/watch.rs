//! Polling watcher for `NAV_DIR` and `ROUTE_DATA_DIR` indexes with atomic generation swaps.
//!
//! `Watcher` reads only the files named by each parsed `index.json`, checks SHA-256 digests once per generation for
//! route data and islands files, re-reads an index once immediately on a missing file or hash mismatch, and never
//! writes under `NAV_DIR` or `ROUTE_DATA_DIR`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use navmesh::index::{AdtStatus, NavIndex, WhpaRef};
use navmesh::{AdtKey, Generation, NavError, WhpaGraph, sha256};
use routedata::data::RouteData;
use routedata::grid::AreaGrid;
use routedata::index::{RouteIndex, generation_input, hex16, hex64};
use routedata::snapshot::Snapshot;
use router::api::{MapStatus, Residency, RouteDataStatus};
use router::{
    AdtFile, MapGeneration, RouteDataReport, Router, SLOT_PAGE_BYTES, StageError, StageReport,
    TerminalId, memory_bound_bytes,
};

use crate::telemetry::elapsed_ms;

/// Interval in milliseconds between index polls on the watcher thread.
pub const INDEX_POLL_MS: u64 = 2000;

/// Maximum number of JSON pointers included in `nav.index_invalid` or `route_data.load_failed`.
const MAX_LOGGED_POINTERS: usize = 10;

/// File metadata snapshot used to detect index changes without re-parsing unchanged files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStat {
    modified: Option<SystemTime>,
    len: u64,
}

/// Reads `(modified, len)` for `path`, returning `None` when the file does not exist or is not a file.
fn stat_file(path: &Path) -> Option<FileStat> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(FileStat {
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

/// Cloneable handle that requests a full navmesh rebuild on the next watcher poll.
#[derive(Clone, Debug)]
pub struct WatcherHandle {
    rebuild: Arc<AtomicBool>,
}

impl WatcherHandle {
    /// Requests the watcher to re-stage every map from its last parsed index on the next poll.
    pub fn request_rebuild(&self) {
        self.rebuild.store(true, Ordering::Release);
    }

    /// Returns whether a rebuild has been requested through this handle or any clone of it.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_rebuild_requested(&self) -> bool {
        self.rebuild.load(Ordering::Acquire)
    }
}

/// Per-map tracking state held by [`Watcher`].
#[derive(Default)]
struct MapWatchState {
    last_stat: Option<FileStat>,
    last_logged_invalid: Option<FileStat>,
    last_logged_mismatch: Option<FileStat>,
    last_failed_generation: Option<Generation>,
    staged_generation: Option<Generation>,
    last_index: Option<NavIndex>,
    island_bytes: Option<u64>,
    whpa_bytes: Option<u64>,
}

/// Route-data tracking state held by [`Watcher`].
#[derive(Default)]
struct RouteWatchState {
    last_stat: Option<FileStat>,
    last_logged_failure_stat: Option<FileStat>,
    last_failed_generation: Option<String>,
    loaded_generation: Option<String>,
}

/// Parsed nav index candidate collected during the first scan before `Router::scan_complete`.
struct PendingNavMap {
    map_id: u32,
    stat: FileStat,
    index: NavIndex,
}

/// Error while loading or validating the files named by a parsed [`RouteIndex`].
enum RouteLoadError {
    /// A referenced file was missing, had the wrong size, or failed SHA-256 verification.
    FileOrHash(String),
    /// Parsing the snapshot, decoding a grid, or assembling [`RouteData`] failed.
    Assemble(String),
}

/// Error while loading and verifying the islands or `WHPA` files of a parsed [`NavIndex`].
enum NavAuxLoadError {
    /// The islands file was missing, had the wrong size, or failed SHA-256 verification.
    Islands,
    /// The `WHPA` file was missing, had the wrong size, or failed SHA-256 verification.
    Whpa,
}

/// Polls `NAV_DIR` and `ROUTE_DATA_DIR`, staging navmesh and route-data generations into [`Router`].
pub struct Watcher {
    router: Arc<Router>,
    nav_dir: PathBuf,
    route_data_dir: PathBuf,
    http_workers: u32,
    tile_budget_bytes: u64,
    rebuild: Arc<AtomicBool>,
    initial_scan_done: bool,
    maps: BTreeMap<u32, MapWatchState>,
    route: RouteWatchState,
    logged_stale_elevators: HashSet<(Option<String>, u32, Option<Generation>, u32)>,
    logged_unbaked_elevators: HashSet<(Option<String>, u32, Option<Generation>, u32)>,
}

impl Watcher {
    /// Creates a new watcher targeting `nav_dir` and `route_data_dir`.
    ///
    /// # Arguments
    ///
    /// * `router` - Shared [`Router`] facade receiving staged maps and route data.
    /// * `nav_dir` - Root directory holding `{mapId}/` navmesh directories.
    /// * `route_data_dir` - Directory holding route-data `index.json`, snapshot and area grids.
    /// * `http_workers` - Configured HTTP worker count (used for `memory_bound_bytes` in `router.ready`).
    /// * `tile_budget_bytes` - Configured resident tile budget in bytes.
    #[must_use]
    pub fn new(
        router: Arc<Router>,
        nav_dir: PathBuf,
        route_data_dir: PathBuf,
        http_workers: u32,
        tile_budget_bytes: u64,
    ) -> Self {
        Self {
            router,
            nav_dir,
            route_data_dir,
            http_workers,
            tile_budget_bytes,
            rebuild: Arc::new(AtomicBool::new(false)),
            initial_scan_done: false,
            maps: BTreeMap::new(),
            route: RouteWatchState::default(),
            logged_stale_elevators: HashSet::new(),
            logged_unbaked_elevators: HashSet::new(),
        }
    }

    /// Returns a cloneable [`WatcherHandle`] sharing this watcher's rebuild flag.
    #[must_use]
    pub fn handle(&self) -> WatcherHandle {
        WatcherHandle {
            rebuild: Arc::clone(&self.rebuild),
        }
    }

    /// Requests a rebuild of every map from its last parsed index on the next poll.
    #[cfg(test)]
    pub fn request_rebuild(&self) {
        self.rebuild.store(true, Ordering::Release);
    }

    /// Performs one synchronous poll of `ROUTE_DATA_DIR` and `NAV_DIR`.
    ///
    /// On the first call, executes the boot scan order:
    /// 1. Route-data scan (`install_route_data` or `set_route_data_status`).
    /// 2. Parse every nav index and call [`Router::scan_complete`] with the total baked ADT bytes before staging any
    ///    map.
    /// 3. Stage each valid map in ascending `map_id` order.
    /// 4. Emit `router.ready`.
    ///
    /// Subsequent calls handle pending rebuild requests, then poll route data and nav indexes incrementally.
    pub fn poll_once(&mut self) {
        if !self.initial_scan_done {
            self.run_initial_scan();
            self.initial_scan_done = true;
            return;
        }

        if self.rebuild.swap(false, Ordering::AcqRel) {
            self.rebuild_all_maps();
        }
        self.poll_route_data();
        self.poll_nav_incremental();
    }

    /// Loops forever, sleeping [`INDEX_POLL_MS`] between calls to [`Self::poll_once`].
    pub fn run_loop(mut self) {
        loop {
            std::thread::sleep(Duration::from_millis(INDEX_POLL_MS));
            self.poll_once();
        }
    }

    /// Runs the boot scan order and logs `router.ready`.
    fn run_initial_scan(&mut self) {
        let started = Instant::now();

        // Step 1: route data scan.
        self.poll_route_data();

        // Step 2: discover and parse every nav index before scan_complete.
        let map_ids = discover_map_dirs(&self.nav_dir);
        let mut pending = Vec::new();
        let mut total_baked_bytes: u64 = 0;

        for map_id in map_ids {
            let entry = self.maps.entry(map_id).or_default();
            let index_path = self.nav_dir.join(map_id.to_string()).join("index.json");
            let Some(stat) = stat_file(&index_path) else {
                self.router.set_map_status(map_id, MapStatus::IndexMissing);
                continue;
            };
            entry.last_stat = Some(stat);
            match parse_nav_index_file(&index_path, map_id) {
                Ok(index) => {
                    total_baked_bytes = total_baked_bytes.saturating_add(sum_baked_bytes(&index));
                    pending.push(PendingNavMap {
                        map_id,
                        stat,
                        index,
                    });
                }
                Err(problems) => {
                    self.router.set_map_status(map_id, MapStatus::IndexInvalid);
                    if entry.last_logged_invalid != Some(stat) {
                        entry.last_logged_invalid = Some(stat);
                        tracing::error!(
                            event = "nav.index_invalid",
                            map_id,
                            problems = %format_pointer_summary(&problems),
                        );
                    }
                }
            }
        }

        let residency = self.router.scan_complete(total_baked_bytes);

        // Step 3: stage each parsed map in ascending map_id order.
        for candidate in pending {
            self.stage_parsed_nav(candidate.map_id, candidate.stat, candidate.index);
        }

        // Step 4: emit router.ready.
        let (_http_status, health) = self.router.health();
        let resident_bytes: u64 = health
            .maps
            .iter()
            .fold(0_u64, |acc, m| acc.saturating_add(m.resident_bytes));
        let mut island_bytes: u64 = 0;
        let mut whpa_bytes: u64 = 0;
        let mut slot_pages: u64 = 0;
        for state in self.maps.values() {
            if let Some(bytes) = state.island_bytes {
                island_bytes = island_bytes.saturating_add(bytes);
                slot_pages = slot_pages.saturating_add(1);
            }
            if let Some(bytes) = state.whpa_bytes {
                whpa_bytes = whpa_bytes.saturating_add(bytes);
            }
        }
        let memory_bound = memory_bound_bytes(
            self.tile_budget_bytes,
            self.http_workers,
            island_bytes.saturating_add(whpa_bytes),
            slot_pages.saturating_mul(SLOT_PAGE_BYTES),
        );
        let route_data_generation = health.route_data.generation.as_deref().unwrap_or("none");
        let maps_count = u64::try_from(health.maps.len()).unwrap_or(u64::MAX);
        tracing::info!(
            event = "router.ready",
            residency = residency_str(residency),
            maps = maps_count,
            resident_bytes,
            memory_bound_bytes = memory_bound,
            island_bytes,
            whpa_bytes,
            slot_pages,
            route_data_generation,
            duration_ms = elapsed_ms(started),
        );
    }

    /// Re-stages every map that holds a previously parsed index and emits `nav.rebuild` per map.
    fn rebuild_all_maps(&mut self) {
        let map_ids: Vec<u32> = self.maps.keys().copied().collect();
        for map_id in map_ids {
            let Some((stat, index)) = self.maps.get(&map_id).and_then(|entry| {
                let idx = entry.last_index.clone()?;
                let st = entry.last_stat?;
                Some((st, idx))
            }) else {
                continue;
            };
            tracing::info!(event = "nav.rebuild", map_id);
            self.stage_parsed_nav_inner(map_id, stat, index, true);
        }
    }

    /// Polls `NAV_DIR` incrementally for new, changed, or removed map directories.
    fn poll_nav_incremental(&mut self) {
        let present_ids = discover_map_dirs(&self.nav_dir);
        let present_set: BTreeSet<u32> = present_ids.iter().copied().collect();

        // Any previously known directory that disappeared becomes IndexMissing.
        let known_ids: Vec<u32> = self.maps.keys().copied().collect();
        for map_id in known_ids {
            if !present_set.contains(&map_id) {
                self.mark_map_missing(map_id);
            }
        }

        for map_id in present_ids {
            let index_path = self.nav_dir.join(map_id.to_string()).join("index.json");
            let Some(stat) = stat_file(&index_path) else {
                self.mark_map_missing(map_id);
                continue;
            };

            let unchanged = self
                .maps
                .get(&map_id)
                .is_some_and(|entry| entry.last_stat == Some(stat));
            if unchanged {
                continue;
            }

            let entry = self.maps.entry(map_id).or_default();
            entry.last_stat = Some(stat);

            match parse_nav_index_file(&index_path, map_id) {
                Ok(index) => {
                    self.stage_parsed_nav(map_id, stat, index);
                }
                Err(problems) => {
                    self.router.set_map_status(map_id, MapStatus::IndexInvalid);
                    if entry.last_logged_invalid != Some(stat) {
                        entry.last_logged_invalid = Some(stat);
                        tracing::error!(
                            event = "nav.index_invalid",
                            map_id,
                            problems = %format_pointer_summary(&problems),
                        );
                    }
                }
            }
        }
    }

    /// Transitions a map to `IndexMissing` and clears its cached stat and staged metadata.
    fn mark_map_missing(&mut self, map_id: u32) {
        let entry = self.maps.entry(map_id).or_default();
        entry.last_stat = None;
        entry.last_logged_invalid = None;
        entry.last_logged_mismatch = None;
        entry.last_failed_generation = None;
        entry.staged_generation = None;
        entry.last_index = None;
        entry.island_bytes = None;
        entry.whpa_bytes = None;
        self.router.set_map_status(map_id, MapStatus::IndexMissing);
    }

    /// Stages a parsed nav index if its generation changed.
    fn stage_parsed_nav(&mut self, map_id: u32, stat: FileStat, index: NavIndex) {
        self.stage_parsed_nav_inner(map_id, stat, index, false);
    }

    /// Loads and verifies the islands file (and optional `WHPA` file) for `index`, re-reading `index.json` once
    /// immediately on a missing file or hash mismatch.
    fn load_nav_aux_with_reread(
        &mut self,
        map_id: u32,
        stat: FileStat,
        mut index: NavIndex,
    ) -> Option<(NavIndex, Vec<u8>, Option<Vec<u8>>)> {
        let map_dir = self.nav_dir.join(map_id.to_string());
        if let Ok((islands, whpa)) = read_verified_nav_aux(&map_dir, &index) {
            return Some((index, islands, whpa));
        }

        let index_path = map_dir.join("index.json");
        match parse_nav_index_file(&index_path, map_id) {
            Ok(reread_index) => {
                index = reread_index;
                if let Some(new_stat) = stat_file(&index_path) {
                    if let Some(entry) = self.maps.get_mut(&map_id) {
                        entry.last_stat = Some(new_stat);
                    }
                }
                match read_verified_nav_aux(&map_dir, &index) {
                    Ok((islands, whpa)) => Some((index, islands, whpa)),
                    Err(NavAuxLoadError::Islands) => {
                        self.log_nav_generation_failure(map_id, index.generation, "1 [/islands]");
                        None
                    }
                    Err(NavAuxLoadError::Whpa) => {
                        self.log_nav_generation_failure(map_id, index.generation, "1 [/whpa]");
                        None
                    }
                }
            }
            Err(problems) => {
                self.router.set_map_status(map_id, MapStatus::IndexInvalid);
                let entry = self.maps.entry(map_id).or_default();
                if entry.last_logged_invalid != Some(stat) {
                    entry.last_logged_invalid = Some(stat);
                    tracing::error!(
                        event = "nav.index_invalid",
                        map_id,
                        problems = %format_pointer_summary(&problems),
                    );
                }
                None
            }
        }
    }

    /// Logs a per-generation nav load failure once.
    fn log_nav_generation_failure(&mut self, map_id: u32, generation: Generation, problems: &str) {
        let entry = self.maps.entry(map_id).or_default();
        if entry.last_failed_generation != Some(generation) {
            entry.last_failed_generation = Some(generation);
            tracing::error!(event = "nav.index_invalid", map_id, problems);
        }
    }

    /// Marks `map_id` as `SettingsMismatch` and logs `nav.settings_mismatch` once per file stat.
    fn record_settings_mismatch(&mut self, map_id: u32, stat: FileStat, settings_hash: u64) {
        self.router
            .set_map_status(map_id, MapStatus::SettingsMismatch);
        let entry = self.maps.entry(map_id).or_default();
        entry.staged_generation = None;
        entry.island_bytes = None;
        entry.whpa_bytes = None;
        if entry.last_logged_mismatch != Some(stat) {
            entry.last_logged_mismatch = Some(stat);
            tracing::error!(
                event = "nav.settings_mismatch",
                map_id,
                settings_hash = %format!("{settings_hash:016x}"),
            );
        }
    }

    /// Stages a parsed nav index, optionally forcing re-stage even if the generation matches (`rebuild`).
    fn stage_parsed_nav_inner(
        &mut self,
        map_id: u32,
        stat: FileStat,
        index: NavIndex,
        force: bool,
    ) {
        if !force
            && self
                .maps
                .get(&map_id)
                .is_some_and(|e| e.staged_generation == Some(index.generation))
        {
            return;
        }

        let started = Instant::now();
        let Some((index, islands_bytes, whpa_bytes)) =
            self.load_nav_aux_with_reread(map_id, stat, index)
        else {
            return;
        };

        let spec = match index.world_spec(&islands_bytes) {
            Ok(spec) => spec,
            Err(NavError::SettingsMismatch) => {
                self.record_settings_mismatch(map_id, stat, index.settings_hash);
                return;
            }
            Err(_) => {
                self.log_nav_generation_failure(map_id, index.generation, "1 [/islands]");
                return;
            }
        };

        let (whpa, whpa_heap_bytes) = if let Some(raw_whpa) = whpa_bytes {
            let graph = match WhpaGraph::decode(&raw_whpa, map_id, index.settings_hash) {
                Ok(graph) => graph,
                Err(NavError::SettingsMismatch) => {
                    self.record_settings_mismatch(map_id, stat, index.settings_hash);
                    return;
                }
                Err(_) => {
                    self.log_nav_generation_failure(map_id, index.generation, "1 [/whpa]");
                    return;
                }
            };
            let baked_pairs: Vec<(AdtKey, [u8; 32])> = spec
                .baked
                .iter()
                .map(|entry| (entry.adt, entry.sha256))
                .collect();
            if graph.verify_adts(&baked_pairs).is_err() {
                self.log_nav_generation_failure(map_id, index.generation, "1 [/whpa]");
                return;
            }
            let heap = u64::try_from(graph.heap_bytes()).unwrap_or(u64::MAX);
            (Some(Arc::new(graph)), heap)
        } else {
            (None, 0)
        };

        let island_heap_bytes = u64::try_from(spec.islands.heap_bytes()).unwrap_or(u64::MAX);
        let adts_known = u32::try_from(spec.baked.len()).unwrap_or(u32::MAX);
        let generation_input = build_map_generation(&index, spec, whpa);

        match self.router.stage_map(generation_input) {
            Ok(report) => {
                let entry = self.maps.entry(map_id).or_default();
                entry.staged_generation = Some(report.generation);
                entry.last_index = Some(index);
                entry.island_bytes = Some(island_heap_bytes);
                entry.whpa_bytes = Some(whpa_heap_bytes);
                entry.last_failed_generation = None;
                self.log_stage_report(&report, adts_known, elapsed_ms(started));
            }
            Err(StageError::World(NavError::SettingsMismatch)) => {
                self.record_settings_mismatch(map_id, stat, index.settings_hash);
            }
            Err(StageError::World(_)) => {
                self.log_nav_generation_failure(map_id, index.generation, "1 [/world]");
            }
        }
    }

    /// Emits `nav.generation` and any warnings reported by [`Router::stage_map`].
    fn log_stage_report(&mut self, report: &StageReport, adts_known: u32, duration_ms: f64) {
        tracing::info!(
            event = "nav.generation",
            map_id = report.map_id,
            generation = %report.generation.to_hex(),
            residency = residency_str(report.residency),
            adts_known,
            adts_loaded = report.adts_loaded,
            duration_ms,
        );
        if report.residency_fallback {
            tracing::warn!(
                event = "router.residency_fallback",
                resident_bytes = report.resident_bytes,
                tile_budget_bytes = self.tile_budget_bytes,
            );
        }
        for term in &report.terminals_unusable {
            let (kind, id) = terminal_kind_and_id(term);
            tracing::warn!(
                event = "router.terminal_unusable",
                kind,
                id = %id,
                map_id = report.map_id,
            );
        }
        let route_gen = self.route.loaded_generation.clone();
        for &link_id in &report.elevators_stale {
            let key = (
                route_gen.clone(),
                report.map_id,
                Some(report.generation),
                link_id,
            );
            if self.logged_stale_elevators.insert(key) {
                tracing::warn!(
                    event = "route_data.elevator_stale",
                    link_id,
                    map_id = report.map_id,
                );
            }
        }
        for &link_id in &report.elevators_unbaked {
            let key = (
                route_gen.clone(),
                report.map_id,
                Some(report.generation),
                link_id,
            );
            if self.logged_unbaked_elevators.insert(key) {
                tracing::warn!(
                    event = "route_data.elevator_unbaked",
                    link_id,
                    map_id = report.map_id,
                );
            }
        }
    }

    /// Polls `ROUTE_DATA_DIR/index.json` and installs any new verified route-data generation.
    fn poll_route_data(&mut self) {
        let index_path = self.route_data_dir.join("index.json");
        let Some(stat) = stat_file(&index_path) else {
            self.route.last_stat = None;
            if self.route.loaded_generation.is_none() {
                self.router.set_route_data_status(RouteDataStatus::Missing);
            }
            return;
        };

        if self.route.last_stat == Some(stat) {
            return;
        }
        self.route.last_stat = Some(stat);

        let started = Instant::now();
        let mut index = match parse_and_verify_route_index(&index_path) {
            Ok(idx) => idx,
            Err(err_text) => {
                self.record_route_failure(stat, None, &err_text);
                return;
            }
        };

        if self.route.loaded_generation.as_deref() == Some(index.generation.as_str()) {
            return;
        }

        // Load and verify snapshot and area grids; on missing file or hash mismatch, re-read index.json once at once.
        let assembled = match load_and_assemble_route_data(&self.route_data_dir, &index) {
            Ok(data) => data,
            Err(RouteLoadError::FileOrHash(first_err)) => {
                match parse_and_verify_route_index(&index_path) {
                    Ok(reread_index) => {
                        index = reread_index;
                        if let Some(new_stat) = stat_file(&index_path) {
                            self.route.last_stat = Some(new_stat);
                        }
                        if self.route.loaded_generation.as_deref()
                            == Some(index.generation.as_str())
                        {
                            return;
                        }
                        match load_and_assemble_route_data(&self.route_data_dir, &index) {
                            Ok(data) => data,
                            Err(
                                RouteLoadError::FileOrHash(err) | RouteLoadError::Assemble(err),
                            ) => {
                                self.record_route_failure(stat, Some(index.generation), &err);
                                return;
                            }
                        }
                    }
                    Err(reread_err) => {
                        let msg = if reread_err.is_empty() {
                            first_err
                        } else {
                            reread_err
                        };
                        self.record_route_failure(stat, None, &msg);
                        return;
                    }
                }
            }
            Err(RouteLoadError::Assemble(err)) => {
                self.record_route_failure(stat, Some(index.generation), &err);
                return;
            }
        };

        let build = index.build.clone();
        let report = self.router.install_route_data(assembled);
        self.route.loaded_generation = Some(report.generation.clone());
        self.route.last_failed_generation = None;
        self.log_route_data_report(&report, &build, elapsed_ms(started));
    }

    /// Records a route-data failure, updating status to `Invalid` if nothing was ever loaded and logging once per
    /// file state / generation.
    fn record_route_failure(&mut self, stat: FileStat, generation: Option<String>, err_text: &str) {
        if self.route.loaded_generation.is_none() {
            self.router.set_route_data_status(RouteDataStatus::Invalid);
        }
        let already_logged = match &generation {
            Some(gen_id) => self.route.last_failed_generation.as_deref() == Some(gen_id.as_str()),
            None => self.route.last_logged_failure_stat == Some(stat),
        };
        if already_logged {
            return;
        }
        self.route.last_logged_failure_stat = Some(stat);
        if let Some(gen_id) = generation {
            self.route.last_failed_generation = Some(gen_id);
        }
        tracing::error!(
            event = "route_data.load_failed",
            err = %err_text,
        );
    }

    /// Emits `route_data.loaded` and any warnings reported by [`Router::install_route_data`].
    fn log_route_data_report(&mut self, report: &RouteDataReport, build: &str, duration_ms: f64) {
        tracing::info!(
            event = "route_data.loaded",
            generation = %report.generation,
            build,
            duration_ms,
        );
        for term in &report.terminals_unusable {
            let (kind, id) = terminal_kind_and_id(term);
            tracing::warn!(
                event = "router.terminal_unusable",
                kind,
                id = %id,
            );
        }
        let route_gen = Some(report.generation.clone());
        for &(map_id, link_id) in &report.elevators_stale {
            let nav_gen = self.maps.get(&map_id).and_then(|m| m.staged_generation);
            let key = (route_gen.clone(), map_id, nav_gen, link_id);
            if self.logged_stale_elevators.insert(key) {
                tracing::warn!(event = "route_data.elevator_stale", link_id, map_id,);
            }
        }
        for &(map_id, link_id) in &report.elevators_unbaked {
            let nav_gen = self.maps.get(&map_id).and_then(|m| m.staged_generation);
            let key = (route_gen.clone(), map_id, nav_gen, link_id);
            if self.logged_unbaked_elevators.insert(key) {
                tracing::warn!(event = "route_data.elevator_unbaked", link_id, map_id,);
            }
        }
    }
}

/// Discovers every child directory of `nav_dir` whose name is a decimal `u32`, sorted ascending.
fn discover_map_dirs(nav_dir: &Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(nav_dir) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(map_id) = name.parse::<u32>() {
            ids.push(map_id);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Parses a nav `index.json` and checks that its `mapId` matches `expected_map_id`.
fn parse_nav_index_file(path: &Path, expected_map_id: u32) -> Result<NavIndex, Vec<String>> {
    let bytes = std::fs::read(path).map_err(|_| vec!["/".to_owned()])?;
    let index = NavIndex::parse(&bytes).map_err(|problems| {
        problems
            .into_iter()
            .map(|p| {
                if p.path.is_empty() {
                    "/".to_owned()
                } else {
                    p.path
                }
            })
            .collect::<Vec<_>>()
    })?;
    if index.map_id != expected_map_id {
        return Err(vec!["/mapId".to_owned()]);
    }
    Ok(index)
}

/// Reads and verifies the islands file (and optional `WHPA` file) named by `index`.
fn read_verified_nav_aux(
    map_dir: &Path,
    index: &NavIndex,
) -> Result<(Vec<u8>, Option<Vec<u8>>), NavAuxLoadError> {
    let islands = read_verified_islands(map_dir, index)?;
    let whpa = match &index.whpa {
        Some(whpa_ref) => Some(read_verified_whpa(map_dir, whpa_ref)?),
        None => None,
    };
    Ok((islands, whpa))
}

/// Reads and verifies the islands file named by `index` against `index.islands.bytes` and `index.islands.sha256`.
fn read_verified_islands(map_dir: &Path, index: &NavIndex) -> Result<Vec<u8>, NavAuxLoadError> {
    let path = map_dir.join(&index.islands.file);
    let bytes = std::fs::read(&path).map_err(|_| NavAuxLoadError::Islands)?;
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if len != index.islands.bytes {
        return Err(NavAuxLoadError::Islands);
    }
    if sha256(&bytes) != index.islands.sha256 {
        return Err(NavAuxLoadError::Islands);
    }
    Ok(bytes)
}

/// Reads and verifies the `WHPA` file named by `whpa_ref` against its byte length and SHA-256 digest.
fn read_verified_whpa(map_dir: &Path, whpa_ref: &WhpaRef) -> Result<Vec<u8>, NavAuxLoadError> {
    let path = map_dir.join(&whpa_ref.file);
    let bytes = std::fs::read(&path).map_err(|_| NavAuxLoadError::Whpa)?;
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if len != whpa_ref.bytes {
        return Err(NavAuxLoadError::Whpa);
    }
    if sha256(&bytes) != whpa_ref.sha256 {
        return Err(NavAuxLoadError::Whpa);
    }
    Ok(bytes)
}

/// Sums `bytes` of every `Baked` ADT in `index`.
fn sum_baked_bytes(index: &NavIndex) -> u64 {
    let mut total: u64 = 0;
    for entry in &index.adts {
        if let AdtStatus::Baked(baked) = &entry.status {
            total = total.saturating_add(baked.bytes);
        }
    }
    total
}

/// Builds a [`MapGeneration`] from a parsed [`NavIndex`], its [`navmesh::WorldSpec`] and optional [`WhpaGraph`].
fn build_map_generation(
    index: &NavIndex,
    spec: navmesh::WorldSpec,
    whpa: Option<Arc<WhpaGraph>>,
) -> MapGeneration {
    let mut files = Vec::new();
    let mut unbaked = Vec::new();
    for entry in &index.adts {
        let adt = AdtKey {
            ax: entry.ax,
            ay: entry.ay,
        };
        match &entry.status {
            AdtStatus::Baked(baked) => {
                files.push(AdtFile {
                    adt,
                    file: baked.file.clone(),
                    bytes: baked.bytes,
                });
            }
            AdtStatus::Failed(_) | AdtStatus::Pending => {
                unbaked.push(adt);
            }
            AdtStatus::Empty => {}
        }
    }
    let links = index
        .links
        .iter()
        .map(|link| (link.link_id, link.geometry_hash.clone()))
        .collect();
    MapGeneration {
        spec,
        files,
        unbaked,
        links,
        whpa,
    }
}

/// Parses `ROUTE_DATA_DIR/index.json` and verifies its `generation` digest against [`generation_input`].
fn parse_and_verify_route_index(path: &Path) -> Result<RouteIndex, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read error: {}", e.kind()))?;
    let index = RouteIndex::parse(&bytes).map_err(|errs| {
        let count = errs.errors.len();
        let shown: Vec<String> = errs
            .errors
            .iter()
            .take(MAX_LOGGED_POINTERS)
            .map(ToString::to_string)
            .collect();
        format!("{count} [{}]", shown.join(", "))
    })?;

    let area_pairs: Vec<(u32, &str)> = index
        .areas
        .iter()
        .map(|a| (a.map_id, a.sha256.as_str()))
        .collect();
    let gen_bytes = generation_input(
        &index.snapshot.sha256,
        &area_pairs,
        index.curated_version,
        index.curated_revision,
    )
    .map_err(|errs| errs.to_string())?;
    let expected_gen = hex16(&sha256(&gen_bytes));
    if expected_gen != index.generation {
        return Err("generation digest mismatch".to_owned());
    }
    Ok(index)
}

/// Reads and verifies the snapshot and every area grid named by `index`, then assembles [`RouteData`].
fn load_and_assemble_route_data(
    route_data_dir: &Path,
    index: &RouteIndex,
) -> Result<RouteData, RouteLoadError> {
    let snap_bytes = read_verified_route_file(
        route_data_dir,
        &index.snapshot.file,
        index.snapshot.bytes,
        &index.snapshot.sha256,
    )?;

    let mut grid_blobs = Vec::with_capacity(index.areas.len());
    for area_ref in &index.areas {
        let bytes = read_verified_route_file(
            route_data_dir,
            &area_ref.file,
            area_ref.bytes,
            &area_ref.sha256,
        )?;
        grid_blobs.push(bytes);
    }

    let snapshot =
        Snapshot::parse(&snap_bytes).map_err(|e| RouteLoadError::Assemble(e.to_string()))?;
    let mut grids = Vec::with_capacity(grid_blobs.len());
    for blob in &grid_blobs {
        let grid = AreaGrid::decode(blob).map_err(|e| RouteLoadError::Assemble(e.to_string()))?;
        grids.push(grid);
    }

    RouteData::assemble(index.clone(), snapshot, grids)
        .map_err(|e| RouteLoadError::Assemble(e.to_string()))
}

/// Reads one file under `route_data_dir` and checks both its byte length and its full SHA-256 hex digest.
fn read_verified_route_file(
    route_data_dir: &Path,
    file: &str,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<Vec<u8>, RouteLoadError> {
    let path = route_data_dir.join(file);
    let bytes = std::fs::read(&path)
        .map_err(|e| RouteLoadError::FileOrHash(format!("read error: {}", e.kind())))?;
    let actual_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if actual_len != expected_bytes {
        return Err(RouteLoadError::FileOrHash("file size mismatch".to_owned()));
    }
    let actual_sha = hex64(&sha256(&bytes));
    if actual_sha != expected_sha256 {
        return Err(RouteLoadError::FileOrHash("sha256 mismatch".to_owned()));
    }
    Ok(bytes)
}

/// Formats a list of JSON pointers as `<count> [<first 10 pointers>]`.
fn format_pointer_summary(pointers: &[String]) -> String {
    let shown: Vec<&str> = pointers
        .iter()
        .take(MAX_LOGGED_POINTERS)
        .map(String::as_str)
        .collect();
    format!("{} [{}]", pointers.len(), shown.join(", "))
}

/// Maps [`Residency`] to its `snake_case` log string.
fn residency_str(residency: Residency) -> &'static str {
    match residency {
        Residency::AllResident => "all_resident",
        Residency::Lazy => "lazy",
    }
}

/// Formats a [`TerminalId`] into `(kind, id)` strings for `router.terminal_unusable`.
fn terminal_kind_and_id(term: &TerminalId) -> (&'static str, String) {
    match term {
        TerminalId::TaxiNode(id) => ("taxi_node", id.to_string()),
        TerminalId::RouteStop {
            route_key,
            stop_key,
        } => ("route_stop", format!("{route_key}:{stop_key}")),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, PoisonError};

    use navmesh::{NavSettings, sha256};
    use routedata::grid::AreaGrid;
    use routedata::index::{AreaFileRef, FileRef, RouteIndex, generation_input, hex16, hex64};
    use router::api::{HealthStatus, MapStatus, RouteDataStatus};
    use router::{Router, RouterConfig};
    use serde_json::Value;

    use super::Watcher;
    use crate::loader::FsLoader;
    use crate::settings::{LogFormat, LogLevel};
    use crate::telemetry::with_test_subscriber;
    use crate::testkit::{TempDir, TestClock, coarse_settings, write_empty_nav_generation};

    const SNAPSHOT_FIXTURE: &str =
        include_str!("../../routedata/tests/fixtures/snapshot.example.json");

    fn new_router_and_watcher(nav_dir: &Path, route_dir: &Path) -> (Arc<Router>, Watcher) {
        let loader = Arc::new(FsLoader::new(nav_dir.to_path_buf(), 2));
        let clock = Arc::new(TestClock::new());
        let budget = 384 * 1024 * 1024;
        let router = Arc::new(Router::new(
            RouterConfig {
                tile_budget_bytes: budget,
            },
            loader,
            clock,
        ));
        let watcher = Watcher::new(
            Arc::clone(&router),
            nav_dir.to_path_buf(),
            route_dir.to_path_buf(),
            2,
            budget,
        );
        (router, watcher)
    }

    fn captured_json(buf: &std::sync::Mutex<Vec<u8>>) -> Vec<Value> {
        let guard = buf.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(guard.clone())
            .expect("utf8 logs")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("json line"))
            .collect()
    }

    /// Writes a valid route-data generation into `route_dir` using the snapshot fixture and one synthetic `AreaGrid`.
    /// Returns the written `RouteIndex`.
    fn write_route_generation(route_dir: &Path, area_fill: u32) -> RouteIndex {
        let snap_bytes = SNAPSHOT_FIXTURE.as_bytes();
        let snap_sha = sha256(snap_bytes);
        let snap_sha_hex = hex64(&snap_sha);
        let snap_file = format!("snapshot-{}.json", hex16(&snap_sha));
        std::fs::write(route_dir.join(&snap_file), snap_bytes).expect("write snapshot");

        let mut grid = AreaGrid::new(9001, 32, 32, 1, 1).expect("new area grid");
        grid.set_adt(32, 32, &[area_fill; 256]).expect("set adt");
        let grid_bytes = grid.encode();
        let grid_sha = sha256(&grid_bytes);
        let grid_sha_hex = hex64(&grid_sha);
        let grid_file = format!("areas/9001-{}.warg", hex16(&grid_sha));
        std::fs::create_dir_all(route_dir.join("areas")).expect("create areas dir");
        std::fs::write(route_dir.join(&grid_file), &grid_bytes).expect("write grid");

        let gen_input = generation_input(&snap_sha_hex, &[(9001, grid_sha_hex.as_str())], 1, 1)
            .expect("generation_input");
        let generation = hex16(&sha256(&gen_input));

        let index = RouteIndex {
            generation,
            build: "0.0.0.00000".to_owned(),
            curated_version: 1,
            curated_revision: 1,
            snapshot: FileRef {
                file: snap_file,
                bytes: u64::try_from(snap_bytes.len()).expect("len"),
                sha256: snap_sha_hex,
            },
            areas: vec![AreaFileRef {
                map_id: 9001,
                file: grid_file,
                bytes: u64::try_from(grid_bytes.len()).expect("len"),
                sha256: grid_sha_hex,
                cells: 256,
            }],
        };
        std::fs::write(route_dir.join("index.json"), index.to_canonical_bytes())
            .expect("write route index");
        index
    }

    #[test]
    fn nav_stages_swaps_and_preserves_old_world_on_invalid_index() {
        let nav = TempDir::new("watch-nav-swap");
        let route = TempDir::new("watch-nav-swap-route");
        let product = NavSettings::product(4).expect("product(4)");

        let (idx1, _) = write_empty_nav_generation(nav.path(), 0, 0, product, &[(32, 32)]);
        let (router, mut watcher) = new_router_and_watcher(nav.path(), route.path());

        let ((), buf) =
            with_test_subscriber(LogLevel::Info, LogFormat::Json, "wowmap-router", || {
                watcher.poll_once();

                let (_, h1) = router.health();
                assert_ne!(
                    h1.status,
                    HealthStatus::Starting,
                    "scan_complete must have run"
                );
                assert_eq!(h1.maps.len(), 1);
                assert_eq!(h1.maps[0].map_id, 0);
                assert_eq!(h1.maps[0].status, MapStatus::Ok);
                assert_eq!(
                    h1.maps[0].generation.as_deref(),
                    Some(idx1.generation.to_hex().as_str())
                );

                // Write a second generation (different ADT set -> different generation hash and file size).
                let (idx2, _) =
                    write_empty_nav_generation(nav.path(), 0, 0, product, &[(32, 32), (33, 32)]);
                assert_ne!(idx1.generation, idx2.generation);
                watcher.poll_once();

                let (_, h2) = router.health();
                assert_eq!(h2.maps[0].status, MapStatus::Ok);
                assert_eq!(
                    h2.maps[0].generation.as_deref(),
                    Some(idx2.generation.to_hex().as_str())
                );

                // Overwrite index.json with invalid JSON -> world stays Ok on idx2.
                std::fs::write(nav.path().join("0").join("index.json"), b"{not valid json")
                    .expect("write bad index");
                watcher.poll_once();

                let (_, h3) = router.health();
                assert_eq!(h3.maps[0].status, MapStatus::Ok);
                assert_eq!(
                    h3.maps[0].generation.as_deref(),
                    Some(idx2.generation.to_hex().as_str())
                );
            });

        let events = captured_json(&buf);
        assert!(events.iter().any(|e| e["event"] == "router.ready"));
        assert!(events.iter().any(|e| e["event"] == "nav.index_invalid"));
    }

    #[test]
    fn nav_rejects_folder_map_id_mismatch_and_coarse_settings_and_missing_islands() {
        let nav = TempDir::new("watch-nav-errors");
        let route = TempDir::new("watch-nav-errors-route");
        let product = NavSettings::product(4).expect("product(4)");

        // Folder 10 holds index with mapId 11 -> invalid.
        write_empty_nav_generation(nav.path(), 10, 11, product, &[(32, 32)]);
        // Folder 20 holds coarse settings -> settings_mismatch.
        write_empty_nav_generation(nav.path(), 20, 20, coarse_settings(), &[(32, 32)]);
        // Folder 30 holds valid product index, then its islands file is removed -> re-read once, stays failing.
        let (_idx30, islands30) =
            write_empty_nav_generation(nav.path(), 30, 30, product, &[(32, 32)]);
        std::fs::remove_file(nav.path().join("30").join(&islands30)).expect("remove islands");

        let (router, mut watcher) = new_router_and_watcher(nav.path(), route.path());
        let ((), buf) =
            with_test_subscriber(LogLevel::Info, LogFormat::Json, "wowmap-router", || {
                watcher.poll_once();
            });

        let (_, health) = router.health();
        let status_of = |id: u32| {
            health
                .maps
                .iter()
                .find(|m| m.map_id == id)
                .map(|m| m.status)
        };
        assert_eq!(status_of(10), Some(MapStatus::IndexInvalid));
        assert_eq!(status_of(20), Some(MapStatus::SettingsMismatch));
        assert_eq!(status_of(30), None);

        let events = captured_json(&buf);
        assert!(
            events
                .iter()
                .any(|e| e["event"] == "nav.index_invalid" && e["map_id"] == 10)
        );
        assert!(
            events
                .iter()
                .any(|e| e["event"] == "nav.settings_mismatch" && e["map_id"] == 20)
        );
        assert!(
            events
                .iter()
                .any(|e| e["event"] == "nav.index_invalid" && e["map_id"] == 30)
        );
    }

    #[test]
    fn route_data_installs_keeps_previous_on_bad_hash_and_rejects_bad_generation() {
        let nav = TempDir::new("watch-route-nav");
        let route = TempDir::new("watch-route-data");
        let (router, mut watcher) = new_router_and_watcher(nav.path(), route.path());

        let ((), buf) =
            with_test_subscriber(LogLevel::Info, LogFormat::Json, "wowmap-router", || {
                // Step 1: no index -> missing.
                watcher.poll_once();
                let (_, h0) = router.health();
                assert_eq!(h0.route_data.status, RouteDataStatus::Missing);

                // Step 2: valid route generation installs.
                let idx1 = write_route_generation(route.path(), 99001);
                watcher.poll_once();
                let (_, h1) = router.health();
                assert_eq!(h1.route_data.status, RouteDataStatus::Ok);
                assert_eq!(
                    h1.route_data.generation.as_deref(),
                    Some(idx1.generation.as_str())
                );

                // Step 3: new generation with corrupted grid bytes -> sha256 mismatch keeps idx1 and logs once.
                let idx2 = write_route_generation(route.path(), 99002);
                assert_ne!(idx1.generation, idx2.generation);
                let grid_path = route.path().join(&idx2.areas[0].file);
                let mut bad_bytes = std::fs::read(&grid_path).expect("read grid");
                let last = bad_bytes.len() - 1;
                bad_bytes[last] ^= 0xFF;
                std::fs::write(&grid_path, &bad_bytes).expect("corrupt grid");
                watcher.poll_once();
                watcher.poll_once();

                let (_, h2) = router.health();
                assert_eq!(h2.route_data.status, RouteDataStatus::Ok);
                assert_eq!(
                    h2.route_data.generation.as_deref(),
                    Some(idx1.generation.as_str())
                );

                // Step 4: index with wrong generation digest -> refused, keeps idx1.
                let mut bad_gen_idx = idx2.clone();
                bad_gen_idx.generation = "0000000000000000".to_owned();
                let mut raw = bad_gen_idx.to_canonical_bytes();
                raw.push(b' ');
                std::fs::write(route.path().join("index.json"), &raw).expect("write bad gen index");
                watcher.poll_once();

                let (_, h3) = router.health();
                assert_eq!(h3.route_data.status, RouteDataStatus::Ok);
                assert_eq!(
                    h3.route_data.generation.as_deref(),
                    Some(idx1.generation.as_str())
                );
            });

        let events = captured_json(&buf);
        let load_failed_count = events
            .iter()
            .filter(|e| e["event"] == "route_data.load_failed")
            .count();
        assert_eq!(
            load_failed_count, 2,
            "one failure for bad sha256 (logged once across two polls) + one for bad generation"
        );
    }

    #[test]
    fn route_data_bad_first_index_sets_invalid_status() {
        let nav = TempDir::new("watch-route-bad-first-nav");
        let route = TempDir::new("watch-route-bad-first");
        std::fs::write(route.path().join("index.json"), b"{bad json").expect("write bad index");

        let (router, mut watcher) = new_router_and_watcher(nav.path(), route.path());
        watcher.poll_once();

        let (_, health) = router.health();
        assert_eq!(health.route_data.status, RouteDataStatus::Invalid);
    }

    #[test]
    fn rebuild_via_watcher_and_handle_restages_maps_with_nav_rebuild() {
        let nav = TempDir::new("watch-rebuild-nav");
        let route = TempDir::new("watch-rebuild-route");
        let product = NavSettings::product(4).expect("product(4)");
        write_empty_nav_generation(nav.path(), 0, 0, product, &[(32, 32)]);

        let (_router, mut watcher) = new_router_and_watcher(nav.path(), route.path());
        let handle = watcher.handle();

        let ((), buf) =
            with_test_subscriber(LogLevel::Info, LogFormat::Json, "wowmap-router", || {
                watcher.poll_once();

                // Direct request_rebuild re-stages once.
                watcher.request_rebuild();
                watcher.poll_once();
                // Next poll without request does not emit nav.rebuild.
                watcher.poll_once();

                // Request through WatcherHandle taken before moving watcher is seen by next poll_once.
                handle.request_rebuild();
                watcher.poll_once();
            });

        let events = captured_json(&buf);
        let rebuilds: Vec<&Value> = events
            .iter()
            .filter(|e| e["event"] == "nav.rebuild")
            .collect();
        assert_eq!(rebuilds.len(), 2);
        assert_eq!(rebuilds[0]["map_id"], 0);
        assert_eq!(rebuilds[1]["map_id"], 0);
    }

    #[test]
    fn nav_missing_index_sets_index_missing_and_non_map_entries_ignored() {
        let nav = TempDir::new("watch-nav-remove");
        let route = TempDir::new("watch-nav-remove-route");
        let product = NavSettings::product(4).expect("product(4)");
        write_empty_nav_generation(nav.path(), 5, 5, product, &[(32, 32)]);
        // Empty map folder with no index.json -> IndexMissing.
        std::fs::create_dir_all(nav.path().join("7")).expect("create empty map dir");
        // Non-u32 entries that the watcher must ignore.
        std::fs::create_dir_all(nav.path().join("inputs")).expect("create inputs dir");
        std::fs::write(nav.path().join("report.json"), b"{}").expect("write report.json");
        std::fs::write(nav.path().join(".lock"), b"x").expect("write .lock");

        let (router, mut watcher) = new_router_and_watcher(nav.path(), route.path());
        watcher.poll_once();
        let (_, h1) = router.health();
        assert_eq!(h1.maps.len(), 2);
        assert_eq!(h1.maps[0].map_id, 5);
        assert_eq!(h1.maps[0].status, MapStatus::Ok);
        assert_eq!(h1.maps[1].map_id, 7);
        assert_eq!(h1.maps[1].status, MapStatus::IndexMissing);

        // Removing folder 5 clears the watcher's cached stat so a later re-appearance stages again.
        std::fs::remove_dir_all(nav.path().join("5")).expect("remove map dir");
        watcher.poll_once();
        let (idx2, _) =
            write_empty_nav_generation(nav.path(), 5, 5, product, &[(32, 32), (33, 32)]);
        watcher.poll_once();
        let (_, h2) = router.health();
        assert_eq!(
            h2.maps[0].generation.as_deref(),
            Some(idx2.generation.to_hex().as_str())
        );
    }

    #[test]
    fn nav_loads_verified_whpa_and_rejects_corrupt_whpa_keeping_previous() {
        use navmesh::index::WhpaRef;
        use navmesh::{AdtKey, WhpaAdt, WhpaGraph, hex16};

        let nav = TempDir::new("watch-nav-whpa");
        let route = TempDir::new("watch-nav-whpa-route");
        let product = NavSettings::product(4).expect("product(4)");

        // Stage a valid generation without WHPA first.
        let (mut idx1, _) = write_empty_nav_generation(nav.path(), 0, 0, product, &[(32, 32)]);
        // Attach a valid empty WHPA file matching the map's baked ADTs (none) and settings_hash.
        let graph = WhpaGraph::from_parts(
            0,
            product.settings_hash(),
            Vec::<WhpaAdt>::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("empty whpa");
        let whpa_bytes = graph.encode();
        let whpa_sha = sha256(&whpa_bytes);
        let whpa_file = format!("hpa-{}.whpa", hex16(&whpa_sha));
        std::fs::write(nav.path().join("0").join(&whpa_file), &whpa_bytes).expect("write whpa");
        idx1.whpa = Some(WhpaRef {
            file: whpa_file.clone(),
            bytes: u64::try_from(whpa_bytes.len()).expect("len"),
            sha256: whpa_sha,
            portals: 0,
            edges: 0,
        });
        idx1.generation = idx1.compute_generation();
        std::fs::write(
            nav.path().join("0").join("index.json"),
            idx1.to_json_bytes(),
        )
        .expect("write index with whpa");

        let (router, mut watcher) = new_router_and_watcher(nav.path(), route.path());
        let ((), buf) =
            with_test_subscriber(LogLevel::Info, LogFormat::Json, "wowmap-router", || {
                watcher.poll_once();
                let (_, h1) = router.health();
                assert_eq!(h1.maps[0].status, MapStatus::Ok);
                assert_eq!(
                    h1.maps[0].generation.as_deref(),
                    Some(idx1.generation.to_hex().as_str())
                );

                // Second generation with a corrupted WHPA file (wrong bytes) keeps idx1 active and logs [/whpa].
                let (mut idx2, _) =
                    write_empty_nav_generation(nav.path(), 0, 0, product, &[(32, 32), (33, 32)]);
                let bad_graph = WhpaGraph::from_parts(
                    0,
                    product.settings_hash(),
                    vec![WhpaAdt {
                        adt: AdtKey { ax: 32, ay: 32 },
                        sha256: [1u8; 32],
                    }],
                    Vec::new(),
                    Vec::new(),
                )
                .expect("mismatched whpa");
                let bad_bytes = bad_graph.encode();
                let bad_sha = sha256(&bad_bytes);
                let bad_file = format!("hpa-{}.whpa", hex16(&bad_sha));
                std::fs::write(nav.path().join("0").join(&bad_file), &bad_bytes)
                    .expect("write bad whpa");
                idx2.whpa = Some(WhpaRef {
                    file: bad_file,
                    bytes: u64::try_from(bad_bytes.len()).expect("len"),
                    sha256: bad_sha,
                    portals: 0,
                    edges: 0,
                });
                idx2.generation = idx2.compute_generation();
                std::fs::write(
                    nav.path().join("0").join("index.json"),
                    idx2.to_json_bytes(),
                )
                .expect("write index2");
                watcher.poll_once();

                let (_, h2) = router.health();
                assert_eq!(h2.maps[0].status, MapStatus::Ok);
                assert_eq!(
                    h2.maps[0].generation.as_deref(),
                    Some(idx1.generation.to_hex().as_str())
                );
            });

        let events = captured_json(&buf);
        assert!(
            events
                .iter()
                .any(|e| e["event"] == "router.ready" && e["whpa_bytes"].is_u64())
        );
        assert!(events.iter().any(|e| {
            e["event"] == "nav.index_invalid"
                && e["problems"].as_str().is_some_and(|p| p.contains("/whpa"))
        }));
    }
}
