//! The public [`Router`] facade: shared state over route data and per-map navmesh slots,
//! elevator join, terminal staging, map status transitions, request planning and health reporting
//! (part 04 sections 2.9, 3.2, 3.3, 4.7 and 6.8).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use navmesh::{AdtKey, CostProfile, Generation, RegionRule, WorldPoint};
use routedata::data::RouteData;
use routedata::snapshot::ElevatorRecord;
use serde_json::json;

use crate::api::{
    ErrorCode, HealthStatus, MapHealth, MapStatus, PlanError, Residency, RouteDataHealth,
    RouteDataStatus, RouteResponseV1, RouterHealthV1, RouterRouteRequestV1,
};
use crate::budget::PLAN_DEADLINE_MS;
use crate::clock::{Clock, Deadline};
use crate::cost::{CostModel, UsableLink};
use crate::danger::MaskCache;
use crate::edgecache::EdgeCache;
use crate::model::{PlanStats, ResolvedOptions, ResolvedProfile, TerminalId};
use crate::navoracle::NavOracles;
use crate::oracle::{
    NavOracle, OracleError, OracleSet, SnapInput, SnapResult, SnappedPoint, WalkEdge, WalkOutcome,
};
use crate::plan::{PlanInputs, plan_request_with_stats};
use crate::terminals::TerminalTable;
use crate::tilecache::{AdtLoader, MapGeneration, MapSlot, RouterConfig, StageError, TileCache};

/// What staging a generation produced, for `routerd` to log (the crate does not log).
#[derive(Clone, Debug)]
pub struct StageReport {
    /// Map id staged.
    pub map_id: u32,
    /// Navmesh generation staged.
    pub generation: Generation,
    /// Global residency mode active after staging.
    pub residency: Residency,
    /// Number of ADTs loaded during staging.
    pub adts_loaded: u32,
    /// Resident bytes of the staged world after loading.
    pub resident_bytes: u64,
    /// ADTs that failed to load during staging, each with its error text.
    pub load_failures: Vec<(AdtKey, String)>,
    /// True when staging crossed `budget / 2` and switched the process to `lazy`.
    pub residency_fallback: bool,
    /// Terminals on this map that failed to snap within their radius.
    pub terminals_unusable: Vec<TerminalId>,
    /// Elevator link ids on this map that are stale.
    pub elevators_stale: Vec<u32>,
    /// Elevator link ids on this map that are unbaked.
    pub elevators_unbaked: Vec<u32>,
}

/// What installing a route-data generation produced.
#[derive(Clone, Debug)]
pub struct RouteDataReport {
    /// Route-data generation string installed.
    pub generation: String,
    /// Terminals across all staged maps that failed to snap within their radius.
    pub terminals_unusable: Vec<TerminalId>,
    /// Stale elevators across all staged maps as `(map_id, link_id)`.
    pub elevators_stale: Vec<(u32, u32)>,
    /// Unbaked elevators across all staged maps as `(map_id, link_id)`.
    pub elevators_unbaked: Vec<(u32, u32)>,
}

/// Result of joining one map's navmesh off-mesh links with the route snapshot's elevator records.
#[derive(Clone, Debug)]
struct MapElevatorJoin {
    usable_links: Vec<UsableLink>,
    stale: Vec<u32>,
    unbaked: Vec<u32>,
}

/// Computes the elevator join for a single map (part 00 section 5.3, part 04 section 3.3).
///
/// Only records in `snapshot_elevators` with `record.map_id == map_id` are considered.
fn compute_map_elevator_join(
    map_id: u32,
    nav_links: &[(u32, String)],
    snapshot_elevators: &[ElevatorRecord],
) -> MapElevatorJoin {
    let mut snap_by_id: BTreeMap<u32, &ElevatorRecord> = BTreeMap::new();
    for rec in snapshot_elevators {
        if rec.map_id == map_id {
            snap_by_id.insert(rec.link_id, rec);
        }
    }

    let mut nav_by_id: BTreeMap<u32, &str> = BTreeMap::new();
    for (link_id, hash) in nav_links {
        nav_by_id.insert(*link_id, hash.as_str());
    }

    let mut usable_links = Vec::new();
    let mut stale = Vec::new();
    let mut unbaked = Vec::new();

    for (&link_id, &nav_hash) in &nav_by_id {
        match snap_by_id.get(&link_id) {
            Some(rec) if rec.geometry_hash == nav_hash => {
                usable_links.push(UsableLink {
                    link_id,
                    time_s: rec.wait_s + rec.ride_s,
                    is_estimated: rec.wait_is_estimated || rec.ride_is_estimated,
                });
            }
            _ => {
                stale.push(link_id);
            }
        }
    }

    for &link_id in snap_by_id.keys() {
        if !nav_by_id.contains_key(&link_id) {
            unbaked.push(link_id);
        }
    }

    MapElevatorJoin {
        usable_links,
        stale,
        unbaked,
    }
}

/// Per-map terminal table and elevator join owned by a [`RouteState`].
#[derive(Clone, Debug)]
struct MapRouteJoin {
    terminals: TerminalTable,
    terminals_unusable: Vec<TerminalId>,
    usable_links: Vec<UsableLink>,
    elevators_stale: Vec<u32>,
    elevators_unbaked: Vec<u32>,
}

/// Immutable route-data generation together with its mask cache, per-map terminal tables and
/// elevator joins. Swapped atomically via `Arc` so in-flight requests finish on the state they
/// started with.
struct RouteState {
    data: Arc<RouteData>,
    masks: Arc<MaskCache>,
    per_map: BTreeMap<u32, MapRouteJoin>,
    terminals: BTreeMap<u32, TerminalTable>,
    usable_links: Vec<UsableLink>,
    maps_with_excluded_elevators: BTreeSet<u32>,
    elevators_stale_count: u32,
    elevators_unbaked_count: u32,
    terminals_unusable_count: u32,
}

impl RouteState {
    /// Builds a [`RouteState`] from `data`, `masks` and the per-map join entries.
    fn from_parts(
        data: Arc<RouteData>,
        masks: Arc<MaskCache>,
        per_map: BTreeMap<u32, MapRouteJoin>,
    ) -> Self {
        let mut terminals = BTreeMap::new();
        let mut usable_by_id: BTreeMap<u32, UsableLink> = BTreeMap::new();
        let mut maps_with_excluded_elevators = BTreeSet::new();
        let mut elevators_stale_count: u32 = 0;
        let mut elevators_unbaked_count: u32 = 0;
        let mut terminals_unusable_count: u32 = 0;

        for (&map_id, entry) in &per_map {
            terminals.insert(map_id, entry.terminals.clone());
            for link in &entry.usable_links {
                usable_by_id.insert(link.link_id, *link);
            }
            if !entry.elevators_stale.is_empty() || !entry.elevators_unbaked.is_empty() {
                maps_with_excluded_elevators.insert(map_id);
            }
            let stale_n = u32::try_from(entry.elevators_stale.len()).unwrap_or(u32::MAX);
            let unbaked_n = u32::try_from(entry.elevators_unbaked.len()).unwrap_or(u32::MAX);
            let unusable_n = u32::try_from(entry.terminals_unusable.len()).unwrap_or(u32::MAX);
            elevators_stale_count = elevators_stale_count.saturating_add(stale_n);
            elevators_unbaked_count = elevators_unbaked_count.saturating_add(unbaked_n);
            terminals_unusable_count = terminals_unusable_count.saturating_add(unusable_n);
        }

        let usable_links = usable_by_id.into_values().collect();
        Self {
            data,
            masks,
            per_map,
            terminals,
            usable_links,
            maps_with_excluded_elevators,
            elevators_stale_count,
            elevators_unbaked_count,
            terminals_unusable_count,
        }
    }

    /// Returns a new [`RouteState`] with `map_id` updated to `join`.
    fn with_map(&self, map_id: u32, join: MapRouteJoin) -> Self {
        let mut per_map = self.per_map.clone();
        per_map.insert(map_id, join);
        Self::from_parts(Arc::clone(&self.data), Arc::clone(&self.masks), per_map)
    }

    /// Returns a new [`RouteState`] with `map_id` removed.
    fn without_map(&self, map_id: u32) -> Self {
        let mut per_map = self.per_map.clone();
        per_map.remove(&map_id);
        Self::from_parts(Arc::clone(&self.data), Arc::clone(&self.masks), per_map)
    }
}

/// Per-map entry held in [`RouterState`].
#[derive(Clone)]
struct MapEntry {
    status: MapStatus,
    slot: Option<Arc<MapSlot>>,
}

/// Mutable state of [`Router`] guarded by a `RwLock`.
struct RouterState {
    nav_scan_done: bool,
    route_data_scan_done: bool,
    route_data_status: RouteDataStatus,
    route_state: Option<Arc<RouteState>>,
    maps: BTreeMap<u32, MapEntry>,
}

/// Short-lived [`NavOracle`] adapter that opens a fresh [`NavOracles::for_slot`] scope for each
/// terminal snap so staging releases ADT pins after every terminal and never trips the per-scope
/// pin cap (`budget / 2`) in lazy mode.
struct StagingOracle<'a> {
    cache: &'a TileCache,
    slot: Arc<MapSlot>,
    model: &'a CostModel,
    clock: &'a dyn Clock,
    deadline: Deadline,
}

impl NavOracle for StagingOracle<'_> {
    fn snap(&mut self, input: SnapInput, cost: &CostProfile) -> Result<SnapResult, OracleError> {
        let mut scope = NavOracles::for_slot(
            self.cache,
            Arc::clone(&self.slot),
            self.model,
            self.clock,
            self.deadline,
        );
        let Some(oracle) = scope.oracle(self.slot.map_id()) else {
            return Ok(SnapResult::TooFar {
                nearest_yd: None,
                tiles_missing: false,
            });
        };
        oracle.snap(input, cost)
    }

    fn walk(
        &mut self,
        _from: &SnappedPoint,
        _to: &SnappedPoint,
        _cost: &CostProfile,
        _region: Option<&dyn RegionRule>,
    ) -> Result<WalkOutcome, OracleError> {
        Ok(WalkOutcome::Absent { closest: None })
    }

    fn densify(&mut self, _edge: &WalkEdge, _step_yd: f32) -> Result<Vec<WorldPoint>, OracleError> {
        Ok(Vec::new())
    }
}

/// Builds a map's [`MapRouteJoin`] (elevator join + snapped terminal table) off every lock.
fn build_map_route_join(
    cache: &TileCache,
    clock: &dyn Clock,
    data: &RouteData,
    slot: &Arc<MapSlot>,
) -> MapRouteJoin {
    let map_id = slot.map_id();
    let elevator_join = compute_map_elevator_join(map_id, slot.links(), &data.snapshot().elevators);
    let deadline = Deadline::after(clock, u64::MAX);
    let term_model =
        CostModel::for_terminals(&data.snapshot().constants, &elevator_join.usable_links)
            .or_else(|_| CostModel::for_terminals(&data.snapshot().constants, &[]))
            .expect("default walk cost model must construct");
    let mut staging_oracle = StagingOracle {
        cache,
        slot: Arc::clone(slot),
        model: &term_model,
        clock,
        deadline,
    };
    let (terminals, terminals_unusable) =
        TerminalTable::build(data, map_id, &mut staging_oracle, &term_model).unwrap_or_else(|_| {
            // If an unexpected oracle error occurred during staging, treat every terminal on this
            // map as unusable rather than panicking.
            let empty_data = data;
            let mut unusable = Vec::new();
            for node in &empty_data.snapshot().taxi_nodes {
                if node.map_id == map_id {
                    unusable.push(TerminalId::TaxiNode(node.id));
                }
            }
            for route in &empty_data.snapshot().transport_routes {
                for stop in &route.stops {
                    if stop.map_id == map_id {
                        unusable.push(TerminalId::RouteStop {
                            route_key: route.key.clone(),
                            stop_key: stop.key.clone(),
                        });
                    }
                }
            }
            let empty_table =
                TerminalTable::build(data, u32::MAX, &mut staging_oracle, &term_model)
                    .map(|(t, _)| t)
                    .expect("empty terminal table build");
            (empty_table, unusable)
        });

    MapRouteJoin {
        terminals,
        terminals_unusable,
        usable_links: elevator_join.usable_links,
        elevators_stale: elevator_join.stale,
        elevators_unbaked: elevator_join.unbaked,
    }
}

/// Validates that every stop's map is ready in `maps`, returning E10, E12 or E13 for the first
/// failing stop in index order.
fn check_stop_statuses(
    maps: &BTreeMap<u32, MapEntry>,
    stops: &[crate::api::StopInput],
    req_id: &str,
) -> Result<(), PlanError> {
    for (idx, stop) in stops.iter().enumerate() {
        match maps.get(&stop.map_id) {
            None
            | Some(MapEntry {
                status: MapStatus::IndexMissing,
                ..
            }) => {
                return Err(PlanError::new(
                    ErrorCode::MapNotBaked,
                    Some(req_id.to_owned()),
                    vec![json!({ "stopIndex": idx, "mapId": stop.map_id })],
                ));
            }
            Some(
                MapEntry {
                    status: MapStatus::IndexInvalid | MapStatus::Starting,
                    ..
                }
                | MapEntry {
                    status: MapStatus::Ok,
                    slot: None,
                },
            ) => {
                return Err(PlanError::new(
                    ErrorCode::NavmeshUnavailable,
                    Some(req_id.to_owned()),
                    vec![json!({ "mapId": stop.map_id })],
                ));
            }
            Some(MapEntry {
                status: MapStatus::SettingsMismatch,
                ..
            }) => {
                return Err(PlanError::new(
                    ErrorCode::NavmeshIncompatible,
                    Some(req_id.to_owned()),
                    vec![json!({ "mapId": stop.map_id })],
                ));
            }
            Some(MapEntry {
                status: MapStatus::Ok,
                slot: Some(_),
            }) => {}
        }
    }
    Ok(())
}

/// Converts a microsecond delta into `f64` milliseconds.
#[allow(
    clippy::cast_precision_loss,
    reason = "request elapsed microseconds fit within exact f64 mantissa"
)]
fn elapsed_ms(start_us: u64, end_us: u64) -> f64 {
    (end_us.saturating_sub(start_us) as f64) / 1_000.0
}

/// The planner's shared state; `Send + Sync`, held in one `Arc` by `routerd`.
pub struct Router {
    config: RouterConfig,
    tile_cache: TileCache,
    clock: Arc<dyn Clock>,
    edge_cache: EdgeCache,
    /// Serializes `stage_map` and `install_route_data` so off-lock joins never race each other;
    /// `plan`, `health` and `set_map_status` never acquire this lock.
    mutation_lock: Mutex<()>,
    state: RwLock<RouterState>,
}

impl Router {
    /// Empty router: no route data, no maps. Errors: none.
    #[must_use]
    pub fn new(config: RouterConfig, loader: Arc<dyn AdtLoader>, clock: Arc<dyn Clock>) -> Self {
        let tile_cache = TileCache::new(config.clone(), loader);
        Self {
            config,
            tile_cache,
            clock,
            edge_cache: EdgeCache::new(),
            mutation_lock: Mutex::new(()),
            state: RwLock::new(RouterState {
                nav_scan_done: false,
                route_data_scan_done: false,
                route_data_status: RouteDataStatus::Missing,
                route_state: None,
                maps: BTreeMap::new(),
            }),
        }
    }

    /// Marks the first complete scan of `NAV_DIR` as finished, decides the global residency mode
    /// through [`TileCache::set_residency`] and ends the nav part of `starting`.
    pub fn scan_complete(&self, total_file_bytes: u64) -> Residency {
        let residency = self.tile_cache.set_residency(total_file_bytes);
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.nav_scan_done = true;
        residency
    }

    /// Records the route-data status (`Missing` or `Invalid`) and ends the route-data part of
    /// `starting`. Ignored while a route-data generation is already loaded.
    pub fn set_route_data_status(&self, status: RouteDataStatus) {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.route_data_scan_done = true;
        if state.route_state.is_some() {
            return;
        }
        if matches!(status, RouteDataStatus::Missing | RouteDataStatus::Invalid) {
            state.route_data_status = status;
        }
    }

    /// Installs a verified route-data generation (section 3.3) and recomputes every map's elevator
    /// join and terminal table. The previous generation stays alive for requests that hold it.
    /// Errors: none (the data is already assembled by `RouteData::assemble`).
    pub fn install_route_data(&self, data: RouteData) -> RouteDataReport {
        let _mutation = self
            .mutation_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let generation = data.generation().to_owned();
        let data_arc = Arc::new(data);
        let masks_arc = Arc::new(MaskCache::new());

        // Snapshot all currently active map slots so terminal snapping runs off the state lock.
        let active_slots: Vec<(u32, Arc<MapSlot>)> = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            state
                .maps
                .iter()
                .filter_map(|(&map_id, entry)| {
                    entry.slot.as_ref().map(|slot| (map_id, Arc::clone(slot)))
                })
                .collect()
        };

        let mut per_map = BTreeMap::new();
        for (map_id, slot) in &active_slots {
            let join = build_map_route_join(&self.tile_cache, self.clock.as_ref(), &data_arc, slot);
            per_map.insert(*map_id, join);
        }

        let (terminals_unusable, elevators_stale, elevators_unbaked) = {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            per_map.retain(|map_id, _| {
                state
                    .maps
                    .get(map_id)
                    .is_some_and(|entry| entry.slot.is_some())
            });
            let mut terminals_unusable = Vec::new();
            let mut elevators_stale = Vec::new();
            let mut elevators_unbaked = Vec::new();
            for (&map_id, join) in &per_map {
                terminals_unusable.extend(join.terminals_unusable.iter().cloned());
                for &link_id in &join.elevators_stale {
                    elevators_stale.push((map_id, link_id));
                }
                for &link_id in &join.elevators_unbaked {
                    elevators_unbaked.push((map_id, link_id));
                }
            }
            let new_route_state = Arc::new(RouteState::from_parts(data_arc, masks_arc, per_map));
            state.route_data_scan_done = true;
            state.route_data_status = RouteDataStatus::Ok;
            state.route_state = Some(new_route_state);
            (terminals_unusable, elevators_stale, elevators_unbaked)
        };
        self.edge_cache
            .drop_other_route_data_generations(&generation);

        RouteDataReport {
            generation,
            terminals_unusable,
            elevators_stale,
            elevators_unbaked,
        }
    }

    /// Builds a new world for `generation` off every lock: in all-resident mode loads every ADT,
    /// then snaps the map's terminals, then swaps the map slot. The old world lives until its last
    /// request ends.
    ///
    /// # Errors
    /// [`StageError::World`] from `NavWorld::new`.
    pub fn stage_map(&self, generation: MapGeneration) -> Result<StageReport, StageError> {
        let _mutation = self
            .mutation_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let map_id = generation.spec.map_id;
        let nav_gen = generation.spec.generation;

        // In all-resident mode with no older world, expose `starting` while ADTs load.
        let prev_entry_if_marked_starting = if self.tile_cache.residency() == Residency::AllResident
        {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            let has_world = state.maps.get(&map_id).is_some_and(|e| e.slot.is_some());
            if has_world {
                None
            } else {
                let prev = state.maps.insert(
                    map_id,
                    MapEntry {
                        status: MapStatus::Starting,
                        slot: None,
                    },
                );
                Some(prev)
            }
        } else {
            None
        };

        let (slot, slot_report) = match self.tile_cache.build_slot(generation) {
            Ok(built) => built,
            Err(err) => {
                if let Some(prev) = prev_entry_if_marked_starting {
                    let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
                    match prev {
                        Some(entry) => {
                            state.maps.insert(map_id, entry);
                        }
                        None => {
                            state.maps.remove(&map_id);
                        }
                    }
                }
                return Err(err);
            }
        };

        let current_route_state = {
            let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
            state.route_state.clone()
        };

        let map_join = current_route_state
            .as_ref()
            .map(|rs| build_map_route_join(&self.tile_cache, self.clock.as_ref(), &rs.data, &slot));

        let (terminals_unusable, elevators_stale, elevators_unbaked) = match &map_join {
            Some(join) => (
                join.terminals_unusable.clone(),
                join.elevators_stale.clone(),
                join.elevators_unbaked.clone(),
            ),
            None => (Vec::new(), Vec::new(), Vec::new()),
        };

        let residency = self.tile_cache.residency();
        {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            let _old_slot = self.tile_cache.swap(Arc::clone(&slot));
            state.maps.insert(
                map_id,
                MapEntry {
                    status: MapStatus::Ok,
                    slot: Some(slot),
                },
            );
            if let (Some(rs), Some(join)) = (&state.route_state, map_join) {
                state.route_state = Some(Arc::new(rs.with_map(map_id, join)));
            }
        }
        self.edge_cache.drop_other_nav_generations(map_id, nav_gen);

        Ok(StageReport {
            map_id,
            generation: nav_gen,
            residency,
            adts_loaded: slot_report.adts_loaded,
            resident_bytes: slot_report.resident_bytes,
            load_failures: slot_report.load_failures,
            residency_fallback: slot_report.residency_fallback,
            terminals_unusable,
            elevators_stale,
            elevators_unbaked,
        })
    }

    /// Marks a map's status without a world change (`IndexMissing`, `IndexInvalid`,
    /// `SettingsMismatch`); for `SettingsMismatch` the map's world is dropped (never mixed,
    /// section 3.3). `IndexInvalid` on a map with an existing world keeps it `Ok` on the old world.
    /// Errors: none.
    pub fn set_map_status(&self, map_id: u32, status: MapStatus) {
        let mut dropped_gen: Option<Generation> = None;
        {
            let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
            match status {
                MapStatus::IndexInvalid => {
                    let has_world = state.maps.get(&map_id).is_some_and(|e| e.slot.is_some());
                    if !has_world {
                        state.maps.insert(
                            map_id,
                            MapEntry {
                                status: MapStatus::IndexInvalid,
                                slot: None,
                            },
                        );
                    }
                }
                MapStatus::SettingsMismatch => {
                    if let Some(old) = state.maps.get(&map_id).and_then(|e| e.slot.as_ref()) {
                        dropped_gen = Some(old.generation());
                    }
                    self.tile_cache.remove(map_id);
                    state.maps.insert(
                        map_id,
                        MapEntry {
                            status: MapStatus::SettingsMismatch,
                            slot: None,
                        },
                    );
                    if let Some(rs) = &state.route_state {
                        state.route_state = Some(Arc::new(rs.without_map(map_id)));
                    }
                }
                MapStatus::IndexMissing | MapStatus::Starting => {
                    let has_world = state.maps.get(&map_id).is_some_and(|e| e.slot.is_some());
                    if !has_world {
                        state.maps.insert(map_id, MapEntry { status, slot: None });
                    }
                }
                MapStatus::Ok => {}
            }
        }
        if let Some(old_gen) = dropped_gen {
            self.edge_cache.drop_nav_generation(map_id, old_gen);
        }
    }

    /// Plans one request (section 4.7), returning [`PlanStats`] alongside the result or error.
    ///
    /// # Errors
    /// Same [`PlanError`] codes as [`Self::plan`], paired with the [`PlanStats`] collected before failure.
    pub fn plan_with_stats(
        &self,
        request: &RouterRouteRequestV1,
    ) -> Result<(RouteResponseV1, PlanStats), Box<(PlanError, PlanStats)>> {
        let plan_start = self.clock.now_us();
        let req_id = &request.request_id;
        let deadline = Deadline::after(self.clock.as_ref(), PLAN_DEADLINE_MS);

        let profile = ResolvedProfile::from_request(request);
        let options = ResolvedOptions::from_request(request);

        // Step 2: Under one brief read lock, clone route state, validate every stop's map status
        // in index order, capture generation ids and bind every active MapSlot into NavOracles so
        // a concurrent swap cannot mix generations inside this request.
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        let Some(route_state) = state.route_state.clone() else {
            return Err(Box::new((
                PlanError::new(
                    ErrorCode::RouteDataUnavailable,
                    Some(req_id.clone()),
                    Vec::new(),
                ),
                PlanStats::default(),
            )));
        };
        if let Err(err) = check_stop_statuses(&state.maps, &request.stops, req_id) {
            return Err(Box::new((err, PlanStats::default())));
        }

        let Ok(cost) = CostModel::new(
            &profile,
            &options,
            &route_state.data.snapshot().constants,
            &route_state.usable_links,
        ) else {
            return Err(Box::new((
                PlanError::new(ErrorCode::InternalError, Some(req_id.clone()), Vec::new()),
                PlanStats::default(),
            )));
        };

        let mut nav_generations = BTreeMap::new();
        let mut oracles = NavOracles::new(&self.tile_cache, &cost, self.clock.as_ref(), deadline);
        for (&map_id, entry) in &state.maps {
            if let Some(slot) = &entry.slot {
                nav_generations.insert(map_id, slot.generation());
                let _ = oracles.oracle(map_id);
            }
        }
        drop(state);

        let inputs = PlanInputs {
            route: &route_state.data,
            terminals: &route_state.terminals,
            usable_links: &route_state.usable_links,
            nav_generations: &nav_generations,
            maps_with_excluded_elevators: &route_state.maps_with_excluded_elevators,
            edge_cache: &self.edge_cache,
            masks: &route_state.masks,
            clock: self.clock.as_ref(),
            deadline,
        };

        let (mut response, mut plan_stats) =
            match plan_request_with_stats(&inputs, request, &mut oracles) {
                Ok(pair) => pair,
                Err(boxed) => {
                    let (err, mut err_stats) = *boxed;
                    let oracle_stats = oracles.stats();
                    err_stats.searches_escalated = oracle_stats.searches_escalated;
                    err_stats.chained_fallbacks = oracle_stats.chained_fallbacks;
                    err_stats.adts_loaded = oracle_stats.adts_loaded;
                    err_stats.adts_evicted = oracle_stats.adts_evicted;
                    err_stats.snap_truncations = oracle_stats.snap_truncations;
                    err_stats.queries_created = oracle_stats.queries_created;
                    return Err(Box::new((err, err_stats)));
                }
            };
        let oracle_stats = oracles.stats();
        plan_stats.searches_escalated = oracle_stats.searches_escalated;
        plan_stats.chained_fallbacks = oracle_stats.chained_fallbacks;
        plan_stats.adts_loaded = oracle_stats.adts_loaded;
        plan_stats.adts_evicted = oracle_stats.adts_evicted;
        plan_stats.snap_truncations = oracle_stats.snap_truncations;
        plan_stats.queries_created = oracle_stats.queries_created;

        response.timing.adts_loaded = plan_stats.adts_loaded;
        response.timing.edge_evals = plan_stats.edge_evals;
        let plan_end = self.clock.now_us();
        response.timing.total_ms = elapsed_ms(plan_start, plan_end);

        Ok((response, plan_stats))
    }

    /// Plans one validated C5 route request, discarding failure telemetry counters.
    ///
    /// # Errors
    /// Same [`PlanError`] codes as [`Self::plan_with_stats`].
    pub fn plan(
        &self,
        request: &RouterRouteRequestV1,
    ) -> Result<(RouteResponseV1, PlanStats), PlanError> {
        self.plan_with_stats(request).map_err(|boxed| boxed.0)
    }

    /// The health body (section 6.8) and its HTTP status (200 or 503).
    #[must_use]
    pub fn health(&self) -> (u16, RouterHealthV1) {
        let residency = self.tile_cache.residency();
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);

        let route_data = match &state.route_state {
            Some(rs) => RouteDataHealth {
                status: RouteDataStatus::Ok,
                generation: Some(rs.data.generation().to_owned()),
                build: Some(rs.data.snapshot().build.clone()),
            },
            None => RouteDataHealth {
                status: state.route_data_status,
                generation: None,
                build: None,
            },
        };

        let mut maps = Vec::with_capacity(state.maps.len());
        let mut any_starting = false;
        let mut any_index_invalid = false;
        let mut all_ok = true;

        for (&map_id, entry) in &state.maps {
            if entry.status == MapStatus::Starting {
                any_starting = true;
            }
            if entry.status == MapStatus::IndexInvalid {
                any_index_invalid = true;
            }
            if entry.status != MapStatus::Ok {
                all_ok = false;
            }
            let (generation, adts_known, adts_resident, resident_bytes) = match &entry.slot {
                Some(slot) => {
                    let world = slot.read_world();
                    let known = u32::try_from(world.known_adts().len()).unwrap_or(u32::MAX);
                    let resident = u32::try_from(world.resident_adts().len()).unwrap_or(u32::MAX);
                    let bytes = u64::try_from(world.resident_bytes()).unwrap_or(u64::MAX);
                    (Some(slot.generation().to_hex()), known, resident, bytes)
                }
                None => (None, 0, 0, 0),
            };
            maps.push(MapHealth {
                map_id,
                status: entry.status,
                generation,
                adts_known,
                adts_resident,
                resident_bytes,
                residency,
            });
        }

        let scans_done = state.nav_scan_done && state.route_data_scan_done;
        let route_loaded = state.route_state.is_some();

        let status = if !scans_done || any_starting {
            HealthStatus::Starting
        } else if route_loaded && !maps.is_empty() && all_ok {
            HealthStatus::Ok
        } else {
            HealthStatus::Degraded
        };

        let http_status = if scans_done && route_loaded && !any_index_invalid && !any_starting {
            200
        } else {
            503
        };

        let (elevators_stale, elevators_unbaked, terminals_unusable) = match &state.route_state {
            Some(rs) => (
                rs.elevators_stale_count,
                rs.elevators_unbaked_count,
                rs.terminals_unusable_count,
            ),
            None => (0, 0, 0),
        };

        let body = RouterHealthV1 {
            version: 1,
            status,
            route_data,
            maps,
            tile_budget_bytes: self.config.tile_budget_bytes,
            elevators_stale,
            elevators_unbaked,
            terminals_unusable,
        };
        (http_status, body)
    }
}
