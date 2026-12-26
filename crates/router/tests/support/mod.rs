//! Shared helpers of the integration tests of the `router` crate.
#![allow(
    dead_code,
    reason = "shared test support; each test binary uses a subset"
)]

pub mod json;
pub mod world;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use navmesh::{
    AdtKey, CostProfile, NavWorld, PenaltyFactor, PreparedAdt, RegionCost, RegionRule, SurfaceArea,
    WorldPoint,
};
use routedata::curated::{
    CuratedConstants, Estimated, HubFaction as CuratedHubFaction, Names, RouteFaction, RouteKind,
};
use routedata::danger::Faction;
use routedata::data::RouteData;
use routedata::grid::AreaGrid;
use routedata::index::{AreaFileRef, FileRef, RouteIndex};
use routedata::settings::{LevelSource, MovementMode};
use routedata::snapshot::{
    Area, ElevatorRecord, FactionSource, HubSource, ImportSummary, Snapshot, SnapshotHop,
    SnapshotRoute, SnapshotStop, TaxiNode, TaxiPath, TaxiPoint, Units,
};
use router::clock::Clock;
use router::cost::DangerKey;
use router::model::{ResolvedOptions, ResolvedProfile, VariantKind};
use router::oracle::{
    Corner, NavOracle, OracleError, OracleSet, SnapInput, SnapResult, SnappedPoint, WalkEdge,
    WalkOutcome,
};
use router::search::{Exposure, SaferRegions};

/// Deterministic `SplitMix64` PRNG for seeded graph tests without external crates.
#[derive(Clone, Debug)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Creates a generator from `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Returns the next pseudorandom `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Returns a uniform float in `[0.0, 1.0)`.
    #[allow(
        clippy::cast_precision_loss,
        reason = "53-bit mantissa division is standard for uniform f64 in [0, 1)"
    )]
    pub fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) / ((1_u64 << 53) as f64)
    }

    /// Returns a uniform integer in `0..bound`.
    pub fn next_usize(&mut self, bound: usize) -> usize {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "modulo bound fits in usize"
        )]
        let value = (self.next_u64() % (bound as u64)) as usize;
        value
    }
}

/// Controllable monotonic clock for tests.
#[derive(Clone, Debug)]
pub struct ManualClock {
    now_us: Arc<AtomicU64>,
}

impl ManualClock {
    /// Creates a clock starting at `start_us` microseconds.
    #[must_use]
    pub fn new(start_us: u64) -> Self {
        Self {
            now_us: Arc::new(AtomicU64::new(start_us)),
        }
    }

    /// Advances the clock by `delta_us` microseconds.
    pub fn advance_us(&self, delta_us: u64) {
        self.now_us.fetch_add(delta_us, Ordering::SeqCst);
    }

    /// Advances the clock by `delta_ms` milliseconds.
    pub fn advance_ms(&self, delta_ms: u64) {
        self.advance_us(delta_ms.saturating_mul(1_000));
    }
}

impl Clock for ManualClock {
    fn now_us(&self) -> u64 {
        self.now_us.load(Ordering::SeqCst)
    }
}

/// Default curated constants for tests.
#[must_use]
pub fn default_constants() -> CuratedConstants {
    CuratedConstants {
        flight_speed_yd_s: Estimated {
            value: 30.0,
            is_estimated: false,
        },
        hearthstone_cast_s: Estimated {
            value: 10.0,
            is_estimated: false,
        },
        board_s: Estimated {
            value: 3.0,
            is_estimated: false,
        },
        alight_s: Estimated {
            value: 2.0,
            is_estimated: false,
        },
        flight_connect_s: Estimated {
            value: 1.5,
            is_estimated: false,
        },
        remount_s: Estimated {
            value: 1.5,
            is_estimated: true,
        },
    }
}

/// Default Alliance walk profile with no locked taxi nodes.
#[must_use]
pub fn default_profile() -> ResolvedProfile {
    ResolvedProfile {
        faction: Faction::Alliance,
        level: 60,
        movement_mode: MovementMode::Walk,
        speed_bonus_pct: 0,
        locked_taxi_node_ids: BTreeSet::new(),
        hearthstone: None,
        enemy_hub_warnings: false,
    }
}

/// Default options requesting all four variants.
#[must_use]
pub fn default_options() -> ResolvedOptions {
    ResolvedOptions {
        variants: VariantKind::ALL.to_vec(),
        avoid_steep: false,
        use_hearthstone: true,
        densify_yd: 4.0,
    }
}

/// Builds a synthetic [`RouteData`] with configurable taxi nodes, taxi paths, transport routes and constants.
pub struct RouteDataBuilder {
    generation: String,
    constants: CuratedConstants,
    taxi_nodes: Vec<TaxiNode>,
    taxi_paths: Vec<TaxiPath>,
    areas: Vec<Area>,
    transport_routes: Vec<SnapshotRoute>,
    elevators: Vec<ElevatorRecord>,
    grid_maps: Vec<u32>,
    custom_grids: Vec<AreaGrid>,
}

impl Default for RouteDataBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl RouteDataBuilder {
    /// Creates an empty builder with generation `"0000000000000001"`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            generation: "0000000000000001".to_owned(),
            constants: default_constants(),
            taxi_nodes: Vec::new(),
            taxi_paths: Vec::new(),
            areas: Vec::new(),
            transport_routes: Vec::new(),
            elevators: Vec::new(),
            grid_maps: Vec::new(),
            custom_grids: Vec::new(),
        }
    }

    /// Sets the 16-hex-char route-data generation string.
    #[must_use]
    pub fn generation(mut self, generation: &str) -> Self {
        generation.clone_into(&mut self.generation);
        self
    }

    /// Replaces the curated constants.
    #[must_use]
    pub fn constants(mut self, constants: CuratedConstants) -> Self {
        self.constants = constants;
        self
    }

    /// Adds a taxi node.
    #[must_use]
    pub fn taxi_node(
        mut self,
        id: u32,
        map_id: u32,
        x: f64,
        y: f64,
        z: f64,
        faction_mask: u8,
    ) -> Self {
        self.taxi_nodes.push(TaxiNode {
            id,
            map_id,
            name: format!("Node {id}"),
            x,
            y,
            z,
            raw_flags: 0,
            faction_mask,
            faction_source: FactionSource::Client,
            on_grid: true,
        });
        self
    }

    /// Adds a directed taxi path.
    #[must_use]
    pub fn taxi_path(
        mut self,
        id: u32,
        from: u32,
        to: u32,
        cost_copper: u64,
        length_yd: f64,
        stop_delay_s: f64,
    ) -> Self {
        self.taxi_paths.push(TaxiPath {
            id,
            from,
            to,
            cost_copper,
            fare_is_estimated: false,
            length_yd,
            stop_delay_s,
            delay_is_estimated: false,
            points: vec![
                TaxiPoint {
                    map_id: 0,
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    flags: 0,
                    delay_s: 0.0,
                },
                TaxiPoint {
                    map_id: 0,
                    x: 10.0,
                    y: 0.0,
                    z: 0.0,
                    flags: 0,
                    delay_s: 0.0,
                },
            ],
        });
        self
    }

    /// Adds a curated transport route.
    #[allow(
        clippy::too_many_arguments,
        reason = "test builder helper mirroring SnapshotRoute fields"
    )]
    #[must_use]
    pub fn transport_route(
        mut self,
        key: &str,
        kind: RouteKind,
        faction: RouteFaction,
        fare_copper: u64,
        min_level: Option<u8>,
        stops: Vec<SnapshotStop>,
        hops: Vec<SnapshotHop>,
    ) -> Self {
        self.transport_routes.push(SnapshotRoute {
            key: key.to_owned(),
            kind,
            names: Names {
                en: key.to_owned(),
                es: key.to_owned(),
            },
            faction,
            fare_copper,
            fare_is_estimated: false,
            min_level,
            taxi_path_id: None,
            stops,
            hops,
        });
        self
    }

    /// Adds a directed taxi path with custom [`TaxiPoint`]s.
    #[allow(
        clippy::too_many_arguments,
        reason = "test builder helper mirroring TaxiPath fields"
    )]
    #[must_use]
    pub fn taxi_path_with_points(
        mut self,
        id: u32,
        from: u32,
        to: u32,
        cost_copper: u64,
        length_yd: f64,
        stop_delay_s: f64,
        points: Vec<TaxiPoint>,
    ) -> Self {
        self.taxi_paths.push(TaxiPath {
            id,
            from,
            to,
            cost_copper,
            fare_is_estimated: false,
            length_yd,
            stop_delay_s,
            delay_is_estimated: false,
            points,
        });
        self
    }

    /// Adds a synthetic [`Area`].
    #[allow(
        clippy::too_many_arguments,
        reason = "test builder helper mirroring Area fields"
    )]
    #[must_use]
    pub fn area(
        mut self,
        id: u32,
        map_id: u32,
        name: &str,
        min_level: Option<u8>,
        level_is_estimated: bool,
        hub_faction: Option<CuratedHubFaction>,
        is_sanctuary: bool,
    ) -> Self {
        self.areas.push(Area {
            id,
            map_id,
            parent_id: 0,
            name: name.to_owned(),
            faction_group_mask: 0,
            flags: [0, 0],
            min_level,
            max_level: min_level.map(|lvl| lvl.saturating_add(5)),
            level_source: min_level.map(|_| LevelSource::Curated),
            level_is_estimated,
            level_from_area_id: None,
            hub_faction,
            hub_source: if hub_faction.is_some() {
                HubSource::Curated
            } else {
                HubSource::None
            },
            hub_from_area_id: None,
            is_sanctuary,
        });
        self
    }

    /// Adds a synthetic [`ElevatorRecord`].
    #[must_use]
    pub fn elevator(
        mut self,
        link_id: u32,
        map_id: u32,
        name_en: &str,
        wait_s: f64,
        ride_s: f64,
        is_estimated: bool,
    ) -> Self {
        self.elevators.push(ElevatorRecord {
            link_id,
            key: format!("elevator-{link_id}"),
            geometry_hash: format!("{link_id:016x}"),
            names: Names {
                en: name_en.to_owned(),
                es: name_en.to_owned(),
            },
            map_id,
            bottom: [0.0, 0.0, 0.0],
            top: [0.0, 0.0, 20.0],
            radius_yd: 5.0,
            bidirectional: true,
            ride_s,
            ride_is_estimated: is_estimated,
            wait_s,
            wait_is_estimated: is_estimated,
        });
        self
    }

    /// Adds an explicit [`ElevatorRecord`].
    #[must_use]
    pub fn elevator_record(mut self, record: ElevatorRecord) -> Self {
        self.elevators.push(record);
        self
    }

    /// Adds a custom [`AreaGrid`] for a map.
    #[must_use]
    pub fn custom_grid(mut self, grid: AreaGrid) -> Self {
        self.custom_grids.push(grid);
        self
    }

    /// Includes a minimal 1-ADT [`AreaGrid`] for `map_id`.
    #[must_use]
    pub fn with_grid(mut self, map_id: u32) -> Self {
        self.grid_maps.push(map_id);
        self
    }

    /// Assembles the [`RouteData`].
    #[must_use]
    pub fn build(self) -> RouteData {
        let mut grids = Vec::new();
        let mut area_refs = Vec::new();
        for grid in self.custom_grids {
            let map_id = grid.map_id();
            let cells = grid.cell_count();
            area_refs.push(AreaFileRef {
                map_id,
                file: format!("area-{map_id}.warg"),
                bytes: 1024,
                sha256: "0".repeat(64),
                cells,
            });
            grids.push(grid);
        }
        for map_id in self.grid_maps {
            let mut grid = AreaGrid::new(map_id, 32, 32, 32, 32).expect("valid grid");
            grid.set_adt(32, 32, &[1_u32; 256]).expect("valid adt");
            let cells = grid.cell_count();
            area_refs.push(AreaFileRef {
                map_id,
                file: format!("area-{map_id}.warg"),
                bytes: 1024,
                sha256: "0".repeat(64),
                cells,
            });
            grids.push(grid);
        }
        let summary = ImportSummary {
            taxi_nodes: u32::try_from(self.taxi_nodes.len()).unwrap_or(0),
            taxi_nodes_without_faction: 0,
            taxi_paths: u32::try_from(self.taxi_paths.len()).unwrap_or(0),
            taxi_paths_dropped: 0,
            areas: u32::try_from(self.areas.len()).unwrap_or(0),
            areas_encrypted: 0,
            areas_by_level_source: BTreeMap::new(),
            hubs_alliance: 0,
            hubs_horde: 0,
            transport_routes: u32::try_from(self.transport_routes.len()).unwrap_or(0),
            elevators: u32::try_from(self.elevators.len()).unwrap_or(0),
            adts_gridded: u32::try_from(grids.len()).unwrap_or(0),
            adts_unreadable: 0,
        };
        let snapshot = Snapshot {
            build: "1.14.0".to_owned(),
            curated_version: 1,
            curated_revision: 1,
            units: Units {
                cost_copper_per_unit: 1,
                delay_seconds_per_unit: 1.0,
                units_verified: true,
            },
            constants: self.constants,
            taxi_nodes: self.taxi_nodes,
            taxi_paths: self.taxi_paths,
            dropped_taxi_path_ids: Vec::new(),
            areas: self.areas,
            encrypted_area_ids: Vec::new(),
            transport_routes: self.transport_routes,
            elevators: self.elevators,
            summary,
        };
        let index = RouteIndex {
            generation: self.generation,
            build: "1.14.0".to_owned(),
            curated_version: 1,
            curated_revision: 1,
            snapshot: FileRef {
                file: "snapshot.json".to_owned(),
                bytes: 1024,
                sha256: "0".repeat(64),
            },
            areas: area_refs,
        };
        RouteData::assemble(index, snapshot, grids).expect("synthetic RouteData must assemble")
    }
}

/// Helper to build a [`SnapshotStop`].
#[must_use]
pub fn make_stop(
    key: &str,
    map_id: u32,
    x: f64,
    y: f64,
    z: f64,
    board_radius_yd: f64,
) -> SnapshotStop {
    SnapshotStop {
        key: key.to_owned(),
        names: Names {
            en: key.to_owned(),
            es: key.to_owned(),
        },
        map_id,
        x,
        y,
        z,
        board_radius_yd,
        on_grid: true,
    }
}

/// Helper to build a [`SnapshotHop`].
#[must_use]
pub fn make_hop(from: &str, to: &str, wait_s: f64, ride_s: f64) -> SnapshotHop {
    SnapshotHop {
        from: from.to_owned(),
        to: to.to_owned(),
        ride_s,
        ride_is_estimated: false,
        wait_s,
        wait_is_estimated: false,
    }
}

/// Helper to build a [`SnappedPoint`].
#[must_use]
pub fn snapped(map_id: u32, x: f32, y: f32, z: f32, handle: u64) -> SnappedPoint {
    SnappedPoint {
        map_id,
        point: WorldPoint { x, y, z },
        handle,
    }
}

/// Helper to build a two-corner [`WalkEdge`] on ground.
#[must_use]
pub fn simple_walk_edge(from: WorldPoint, to: WorldPoint, duration_s: f64) -> WalkEdge {
    let dx = f64::from(to.x) - f64::from(from.x);
    let dy = f64::from(to.y) - f64::from(from.y);
    let dz = f64::from(to.z) - f64::from(from.z);
    WalkEdge {
        corners: vec![
            Corner {
                point: from,
                area: SurfaceArea::Ground,
                indoor: false,
                link_id: None,
            },
            Corner {
                point: to,
                area: SurfaceArea::Ground,
                indoor: false,
                link_id: None,
            },
        ],
        duration_s,
        length_yd: (dx * dx + dy * dy + dz * dz).sqrt(),
        approximate: None,
        tiles_missing: false,
    }
}

/// Region tag observed by [`FakeOracle`] when a [`RegionRule`] is passed to `walk`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegionTag {
    /// No region rule was passed.
    None,
    /// The region rule returned `RegionCost::Blocked` at the midpoint.
    Blocked,
    /// The region rule returned `RegionCost::Penalty(_)` at the midpoint.
    Penalty,
}

/// Scripted action for a [`FakeOracle::walk`] call.
#[derive(Clone, Debug)]
pub enum WalkScript {
    /// Return a `WalkOutcome`.
    Outcome(WalkOutcome),
    /// Return `OracleError::PinCapExceeded`.
    PinCapExceeded,
    /// Return `OracleError::DeadlinePassed`.
    DeadlinePassed,
    /// Return `OracleError::Adapter(NavError::InvalidArgument(...))`.
    AdapterError,
}

/// Scripted fake [`NavOracle`] for one map.
pub struct FakeOracle {
    pub map_id: u32,
    pub next_handle: u64,
    pub snap_overrides: Vec<((i64, i64), SnapResult)>,
    pub snap_z_overrides: Vec<((i64, i64, i64), SnapResult)>,
    pub walks: HashMap<(u64, u64, RegionTag), WalkScript>,
    pub default_walk: WalkScript,
    pub walk_calls: u32,
    pub densify_calls: u32,
    pub densify_interpolate: bool,
    pub densify_drop_corners: bool,
    pub clock_step: Option<(ManualClock, u64)>,
}

impl FakeOracle {
    /// Creates a fake oracle for `map_id` whose default walk outcome is `Absent { closest: None }`.
    #[must_use]
    pub fn new(map_id: u32) -> Self {
        Self {
            map_id,
            next_handle: 100,
            snap_overrides: Vec::new(),
            snap_z_overrides: Vec::new(),
            walks: HashMap::new(),
            default_walk: WalkScript::Outcome(WalkOutcome::Absent { closest: None }),
            walk_calls: 0,
            densify_calls: 0,
            densify_interpolate: false,
            densify_drop_corners: false,
            clock_step: None,
        }
    }

    /// Scripts a walk outcome between `from_handle` and `to_handle` for `RegionTag::None`.
    pub fn set_walk(&mut self, from_handle: u64, to_handle: u64, outcome: WalkOutcome) {
        self.walks.insert(
            (from_handle, to_handle, RegionTag::None),
            WalkScript::Outcome(outcome),
        );
    }

    /// Scripts a walk action for a specific region tag.
    pub fn set_walk_script(
        &mut self,
        from_handle: u64,
        to_handle: u64,
        tag: RegionTag,
        script: WalkScript,
    ) {
        self.walks.insert((from_handle, to_handle, tag), script);
    }

    /// Overrides snap outcome for coordinates matching `(x.round() as i64, y.round() as i64)`.
    pub fn set_snap_override(&mut self, x: f64, y: f64, result: SnapResult) {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "test coordinates are small finite integers"
        )]
        let key = (x.round() as i64, y.round() as i64);
        self.snap_overrides.push((key, result));
    }

    /// Overrides the snap result returned near `(x, y)` when `input.z` rounds to `z`.
    pub fn set_snap_z_override(&mut self, x: f64, y: f64, z: f32, result: SnapResult) {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "test coordinates are small finite integers"
        )]
        let key = (x.round() as i64, y.round() as i64, z.round() as i64);
        self.snap_z_overrides.push((key, result));
    }

    /// Advances `clock` by `step_ms` on every `walk` call.
    pub fn set_clock_step_ms(&mut self, clock: ManualClock, step_ms: u64) {
        self.clock_step = Some((clock, step_ms));
    }
}

impl NavOracle for FakeOracle {
    fn snap(&mut self, input: SnapInput, _cost: &CostProfile) -> Result<SnapResult, OracleError> {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "test coordinates are small finite integers"
        )]
        let key = (input.x.round() as i64, input.y.round() as i64);
        if let Some(z) = input.z {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "test coordinates are small finite integers"
            )]
            let z_key = (key.0, key.1, z.round() as i64);
            for (override_key, result) in &self.snap_z_overrides {
                if *override_key == z_key {
                    return Ok(result.clone());
                }
            }
        }
        for (override_key, result) in &self.snap_overrides {
            if *override_key == key {
                return Ok(result.clone());
            }
        }
        let handle = self.next_handle;
        self.next_handle += 1;
        #[allow(
            clippy::cast_possible_truncation,
            reason = "test coordinates fit in f32"
        )]
        let pt = WorldPoint {
            x: input.x as f32,
            y: input.y as f32,
            z: input.z.unwrap_or(0.0),
        };
        Ok(SnapResult::Snapped {
            at: SnappedPoint {
                map_id: input.map_id,
                point: pt,
                handle,
            },
            moved_yd: 0.0,
            level_guessed: false,
            alternatives: Vec::new(),
            tiles_missing: false,
        })
    }

    fn walk(
        &mut self,
        from: &SnappedPoint,
        to: &SnappedPoint,
        _cost: &CostProfile,
        region: Option<&dyn RegionRule>,
    ) -> Result<WalkOutcome, OracleError> {
        self.walk_calls += 1;
        if let Some((clock, step_ms)) = &self.clock_step {
            clock.advance_ms(*step_ms);
        }
        let mid = WorldPoint {
            x: (from.point.x + to.point.x) * 0.5,
            y: (from.point.y + to.point.y) * 0.5,
            z: (from.point.z + to.point.z) * 0.5,
        };
        let tag = match region.map(|r| r.rule(mid)) {
            None | Some(RegionCost::Free) => RegionTag::None,
            Some(RegionCost::Blocked) => RegionTag::Blocked,
            Some(RegionCost::Penalty(_)) => RegionTag::Penalty,
        };
        let script = self
            .walks
            .get(&(from.handle, to.handle, tag))
            .or_else(|| self.walks.get(&(from.handle, to.handle, RegionTag::None)))
            .unwrap_or(&self.default_walk);
        match script {
            WalkScript::Outcome(outcome) => Ok(outcome.clone()),
            WalkScript::PinCapExceeded => Err(OracleError::PinCapExceeded),
            WalkScript::DeadlinePassed => Err(OracleError::DeadlinePassed),
            WalkScript::AdapterError => Err(OracleError::Adapter(
                navmesh::NavError::InvalidArgument("synthetic adapter error"),
            )),
        }
    }

    fn densify(&mut self, edge: &WalkEdge, step_yd: f32) -> Result<Vec<WorldPoint>, OracleError> {
        self.densify_calls += 1;
        if self.densify_drop_corners {
            return Ok(Vec::new());
        }
        if !self.densify_interpolate || edge.corners.len() < 2 || step_yd <= 0.0 {
            return Ok(edge.corners.iter().map(|c| c.point).collect());
        }
        let mut out = Vec::new();
        for (seg_idx, pair) in edge.corners.windows(2).enumerate() {
            let a = pair[0].point;
            let b = pair[1].point;
            if seg_idx == 0 {
                out.push(a);
            }
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let dz = b.z - a.z;
            let len = (dx * dx + dy * dy + dz * dz).sqrt();
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "synthetic test segment step count is small"
            )]
            let steps = (len / step_yd).ceil().max(1.0) as usize;
            #[allow(
                clippy::cast_precision_loss,
                reason = "small step count fits cleanly in f32"
            )]
            let steps_f32 = steps as f32;
            for k in 1..steps {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "small step index fits cleanly in f32"
                )]
                let t = (k as f32) / steps_f32;
                out.push(WorldPoint {
                    x: a.x + dx * t,
                    y: a.y + dy * t,
                    z: a.z + dz * t,
                });
            }
            out.push(b);
        }
        Ok(out)
    }
}

/// Multi-map [`OracleSet`] backed by [`FakeOracle`] instances.
#[derive(Default)]
pub struct FakeOracleSet {
    pub oracles: BTreeMap<u32, FakeOracle>,
}

impl FakeOracleSet {
    /// Inserts an oracle for `oracle.map_id`.
    pub fn insert(&mut self, oracle: FakeOracle) {
        self.oracles.insert(oracle.map_id, oracle);
    }
}

impl OracleSet for FakeOracleSet {
    fn oracle(&mut self, map_id: u32) -> Option<&mut dyn NavOracle> {
        self.oracles
            .get_mut(&map_id)
            .map(|o| o as &mut dyn NavOracle)
    }
}

/// Zero-danger [`Exposure`] implementation.
#[derive(Default)]
pub struct ZeroExposure;

impl Exposure for ZeroExposure {
    fn walk_danger_s(&self, _map_id: u32, _edge: &WalkEdge) -> f64 {
        0.0
    }

    fn point_danger(&self, _map_id: u32, _point: [f64; 3]) -> u32 {
        0
    }
}

/// Scriptable [`Exposure`] implementation keyed by `(map_id, start_x_round, end_x_round)` and point coords.
#[derive(Default)]
pub struct ScriptedExposure {
    pub walk_danger: HashMap<(u32, i32, i32), f64>,
    pub point_danger: HashMap<(u32, i32, i32), u32>,
}

impl Exposure for ScriptedExposure {
    fn walk_danger_s(&self, map_id: u32, edge: &WalkEdge) -> f64 {
        let (Some(first), Some(last)) = (edge.corners.first(), edge.corners.last()) else {
            return 0.0;
        };
        #[allow(
            clippy::cast_possible_truncation,
            reason = "test coordinates are small finite values"
        )]
        let key = (
            map_id,
            first.point.x.round() as i32,
            last.point.x.round() as i32,
        );
        self.walk_danger.get(&key).copied().unwrap_or(0.0)
    }

    fn point_danger(&self, map_id: u32, point: [f64; 3]) -> u32 {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "test coordinates are small finite values"
        )]
        let key = (map_id, point[0].round() as i32, point[1].round() as i32);
        self.point_danger.get(&key).copied().unwrap_or(0)
    }
}

/// Constant [`RegionRule`] returning a fixed [`RegionCost`].
pub struct ConstRegionRule(pub RegionCost);

impl RegionRule for ConstRegionRule {
    fn rule(&self, _centroid: WorldPoint) -> RegionCost {
        self.0
    }
}

/// Per-map [`SaferRegions`] fake returning blocked and penalty rules on configured maps.
pub struct FakeSaferRegions {
    pub key: DangerKey,
    pub blocked_maps: BTreeSet<u32>,
    pub penalty_maps: BTreeSet<u32>,
    blocked_rule: ConstRegionRule,
    penalty_rule: ConstRegionRule,
}

impl FakeSaferRegions {
    /// Creates a [`FakeSaferRegions`] with both blocked and penalty rules enabled on `maps`.
    #[must_use]
    pub fn on_maps(key: DangerKey, maps: &[u32]) -> Self {
        let set: BTreeSet<u32> = maps.iter().copied().collect();
        Self {
            key,
            blocked_maps: set.clone(),
            penalty_maps: set,
            blocked_rule: ConstRegionRule(RegionCost::Blocked),
            penalty_rule: ConstRegionRule(RegionCost::Penalty(
                PenaltyFactor::new(4.0).expect("valid factor"),
            )),
        }
    }
}

impl SaferRegions for FakeSaferRegions {
    fn blocked(&self, map_id: u32) -> Option<&dyn RegionRule> {
        self.blocked_maps
            .contains(&map_id)
            .then_some(&self.blocked_rule as &dyn RegionRule)
    }

    fn penalty(&self, map_id: u32) -> Option<&dyn RegionRule> {
        self.penalty_maps
            .contains(&map_id)
            .then_some(&self.penalty_rule as &dyn RegionRule)
    }

    fn key(&self) -> DangerKey {
        self.key
    }
}

/// In-memory [`router::tilecache::AdtLoader`] backed by a map of ADT keys to raw `WNAV` bytes,
/// with optional per-ADT injected read failures and call-count tracking for tests.
pub struct MemLoader {
    files: BTreeMap<AdtKey, Vec<u8>>,
    fail_adts: BTreeSet<AdtKey>,
    load_counts: Mutex<BTreeMap<AdtKey, u32>>,
}

impl MemLoader {
    /// Creates a loader from a map of ADT keys to `WNAV` bytes.
    #[must_use]
    pub fn from_map(files: &BTreeMap<AdtKey, Vec<u8>>) -> Self {
        Self {
            files: files.clone(),
            fail_adts: BTreeSet::new(),
            load_counts: Mutex::new(BTreeMap::new()),
        }
    }

    /// Configures `adt` to fail with [`router::tilecache::LoadError::Read`] when requested.
    #[must_use]
    pub fn with_failure(mut self, adt: AdtKey) -> Self {
        self.fail_adts.insert(adt);
        self
    }

    /// Returns how many times `load` was asked to load `adt`.
    #[must_use]
    pub fn load_count(&self, adt: AdtKey) -> u32 {
        let counts = self
            .load_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        counts.get(&adt).copied().unwrap_or(0)
    }
}

impl router::tilecache::AdtLoader for MemLoader {
    fn load(
        &self,
        world: &NavWorld,
        adts: &[router::tilecache::AdtFile],
    ) -> Vec<(AdtKey, Result<PreparedAdt, router::tilecache::LoadError>)> {
        let mut counts = self
            .load_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut out = Vec::with_capacity(adts.len());
        for file in adts {
            *counts.entry(file.adt).or_insert(0) += 1;
            if self.fail_adts.contains(&file.adt) {
                out.push((
                    file.adt,
                    Err(router::tilecache::LoadError::Read("NotFound".to_owned())),
                ));
                continue;
            }
            let Some(bytes) = self.files.get(&file.adt) else {
                out.push((
                    file.adt,
                    Err(router::tilecache::LoadError::Read("NotFound".to_owned())),
                ));
                continue;
            };
            let res = world
                .prepare(file.adt, bytes.clone())
                .map_err(router::tilecache::LoadError::Prepare);
            out.push((file.adt, res));
        }
        out
    }
}
