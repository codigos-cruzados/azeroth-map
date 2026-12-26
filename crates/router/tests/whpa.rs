//! Integration tests for `WHPA` v1 hierarchical pathfinding inside `router` (`NavMeshOracle`,
//! `build_legs`, `DangerRegion`, `CostModel`, and tight-budget windowed corridor refinement).

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use navmesh::{
    AdtBytes, AdtKey, AreaLookup, Generation, HALF_MAP_YD, NavError, OffMeshLink, RegionCost,
    RegionRule, SurfaceArea, TILE_YD, WhpaGraph, WorldPoint, build_whpa, sha256,
};
use routedata::curated::HubFaction;
use routedata::data::RouteData;
use routedata::grid::AreaGrid;
use routedata::settings::MovementMode;
use router::api::{Residency, RouteStop, WarningCode};
use router::clock::Deadline;
use router::cost::CostModel;
use router::danger::{DangerRegion, MaskCache, danger_profile};
use router::legs::{LegContext, build_legs};
use router::model::{MapPoint, ResolvedOptions, ResolvedProfile};
use router::navoracle::{NavOracles, WHPA_DISTANCE_YD};
use router::oracle::{OracleSet, SnapInput, SnapResult, SnapRule, SnappedPoint, WalkOutcome};
use router::search::{RouteEdge, SegmentRoute};
use router::tilecache::{RouterConfig, TileCache};

use support::world::{BuiltWorld, SyntheticScene, build_world, coarse_settings};
use support::{ManualClock, RouteDataBuilder, default_constants};

/// In-memory [`AdtBytes`] reader backed by a `BuiltWorld`'s `wnav_bytes` map.
struct MapAdtBytes<'a>(&'a BTreeMap<AdtKey, Vec<u8>>);

impl AdtBytes for MapAdtBytes<'_> {
    fn read(&self, adt: AdtKey) -> Result<Vec<u8>, NavError> {
        self.0.get(&adt).cloned().ok_or(NavError::NotKnown(adt))
    }
}

/// Synthetic `AreaLookup` returning `area_id = 99002` inside ADT `(33, 32)` and `99001` elsewhere.
struct DangerStripAreas;

impl AreaLookup for DangerStripAreas {
    fn area_at(&self, x: f32, y: f32) -> Option<u32> {
        let adt = AdtKey::containing(f64::from(x), f64::from(y)).ok()?;
        if adt == (AdtKey { ax: 33, ay: 32 }) {
            Some(99_002)
        } else {
            Some(99_001)
        }
    }
}

/// Synthetic `AreaLookup` returning `area_id = 99002` everywhere (for total-block test).
struct AllDangerAreas;

impl AreaLookup for AllDangerAreas {
    fn area_at(&self, _x: f32, _y: f32) -> Option<u32> {
        Some(99_002)
    }
}

/// Builds a 4x2 ADT (`ax in 32..=35, ay in 32..=33`) synthetic world with a flat floor across all
/// 8 ADTs and a steep strip covering row `ay = 32` inside ADT `(33, 32)` so `avoidSteep` must
/// detour through `(33, 33)`.
struct Grid4x2Fixture {
    world: BuiltWorld,
    whpa: Arc<WhpaGraph>,
    whpa_all_danger: Arc<WhpaGraph>,
}

fn shared_grid_4x2() -> &'static Grid4x2Fixture {
    static FIXTURE: OnceLock<Grid4x2Fixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let mut adts = Vec::with_capacity(8);
        for ay in 32..=33 {
            for ax in 32..=35 {
                adts.push(AdtKey { ax, ay });
            }
        }
        let mut scene = SyntheticScene::new();
        // Flat floor covering all 8 ADTs with generous margin so borders stitch seamlessly.
        #[allow(
            clippy::cast_possible_truncation,
            reason = "test world bounds fit cleanly in f32"
        )]
        {
            let north_x = (HALF_MAP_YD - 32.0 * TILE_YD + 10.0) as f32;
            let south_x = (HALF_MAP_YD - 34.0 * TILE_YD - 10.0) as f32;
            let west_y = (HALF_MAP_YD - 32.0 * TILE_YD + 10.0) as f32;
            let east_y = (HALF_MAP_YD - 36.0 * TILE_YD - 10.0) as f32;
            scene.floor(south_x, east_y, north_x, west_y, 0.0);

            // Paint a full north-south Steep band across ADT (33, 32) so direct crossing along
            // row 32 touches Steep, while row 33 remains pure Ground.
            let b33_32 = (AdtKey { ax: 33, ay: 32 }).bounds();
            scene.paint_rect(
                (b33_32.min_x + 5.0) as f32,
                (b33_32.min_y + 200.0) as f32,
                (b33_32.max_x - 5.0) as f32,
                (b33_32.max_y - 200.0) as f32,
                -2.0,
                2.0,
                SurfaceArea::Steep,
            );
        }

        let settings = coarse_settings();
        let world = build_world(0, Generation(116), &adts, &scene);
        let adt_shas: Vec<(AdtKey, [u8; 32])> = world
            .wnav_bytes
            .iter()
            .map(|(&adt, bytes)| (adt, sha256(bytes)))
            .collect();
        let reader = MapAdtBytes(&world.wnav_bytes);
        let whpa = Arc::new(
            build_whpa(
                0,
                &settings,
                &world.spec.islands,
                &adt_shas,
                &[],
                &[],
                &reader,
                &DangerStripAreas,
            )
            .expect("build_whpa"),
        );
        let whpa_all_danger = Arc::new(
            build_whpa(
                0,
                &settings,
                &world.spec.islands,
                &adt_shas,
                &[],
                &[],
                &reader,
                &AllDangerAreas,
            )
            .expect("build_whpa all danger"),
        );
        Grid4x2Fixture {
            world,
            whpa,
            whpa_all_danger,
        }
    })
}

/// Builds a synthetic `RouteData` for map 0 with an `AreaGrid` matching `DangerStripAreas` (or
/// `AllDangerAreas` when `all_danger` is true): area 99001 is safe (`min_level` = 1) and area 99002
/// is dangerous (`min_level` = 55).
fn synthetic_route_data(all_danger: bool) -> RouteData {
    let mut grid = AreaGrid::new(0, 32, 32, 4, 2).expect("area grid");
    for ay in 32..=33 {
        for ax in 32..=35 {
            let area = if all_danger || (ax == 33 && ay == 32) {
                99_002
            } else {
                99_001
            };
            grid.set_adt(ax, ay, &[area; 256]).expect("set_adt");
        }
    }
    RouteDataBuilder::new()
        .area(99_001, 0, "Safe Plains", Some(1), false, None, false)
        .area(
            99_002,
            0,
            "Danger Ridge",
            Some(55),
            false,
            Some(HubFaction::Horde),
            false,
        )
        .custom_grid(grid)
        .build()
}

fn stage_lazy(world: &BuiltWorld, whpa: Option<Arc<WhpaGraph>>, budget: u64) -> TileCache {
    let cache = TileCache::new(
        RouterConfig {
            tile_budget_bytes: budget,
        },
        Arc::new(world.loader()),
    );
    // Force Lazy residency regardless of budget size.
    assert_eq!(
        cache.set_residency(budget.saturating_mul(16)),
        Residency::Lazy
    );
    let (slot, report) = cache
        .build_slot(world.to_generation_with_whpa(Vec::new(), whpa))
        .expect("build_slot");
    assert_eq!(report.adts_loaded, 0);
    cache.swap(slot);
    cache
}

fn snap_must(oracles: &mut NavOracles<'_>, model: &CostModel, x: f64, y: f64) -> SnappedPoint {
    let res = oracles
        .oracle(0)
        .expect("map 0")
        .snap(
            SnapInput {
                map_id: 0,
                x,
                y,
                z: None,
                radius_yd: 40.0,
                rule: SnapRule::UserStop,
            },
            model.cost_profile(),
        )
        .expect("snap");
    match res {
        SnapResult::Snapped { at, .. } => at,
        SnapResult::TooFar { .. } => panic!("expected Snapped at ({x}, {y})"),
    }
}

fn profile_with(mode: MovementMode, level: u8) -> ResolvedProfile {
    ResolvedProfile {
        faction: routedata::danger::Faction::Alliance,
        level,
        movement_mode: mode,
        speed_bonus_pct: 0,
        locked_taxi_node_ids: BTreeSet::new(),
        hearthstone: None,
        enemy_hub_warnings: true,
    }
}

fn options_with(avoid_steep: bool) -> ResolvedOptions {
    ResolvedOptions {
        variants: vec![router::model::VariantKind::GroundOnly],
        avoid_steep,
        use_hearthstone: false,
        densify_yd: 20.0,
    }
}

fn model_for(mode: MovementMode, avoid_steep: bool) -> CostModel {
    let prof = profile_with(mode, 60);
    let opts = options_with(avoid_steep);
    CostModel::new(&prof, &opts, &default_constants(), &[]).expect("cost model")
}

#[allow(
    clippy::too_many_lines,
    reason = "end-to-end test covering exact baseline, WHPA lazy walk, portal cache reuse, refinement and densify"
)]
#[test]
fn whpa_walk_loads_zero_intermediate_tiles_and_refines_within_3pct_of_exact_detour() {
    let fixture = shared_grid_4x2();
    let model = model_for(MovementMode::Walk, false);
    let clock = ManualClock::new(0);

    // Endpoints in ADT (32, 32) and ADT (35, 32): ~1,600 yd apart (> WHPA_DISTANCE_YD = 1,000 yd).
    let start_x = -260.0;
    let start_y = -260.0;
    let end_x = -260.0;
    let end_y = -(3.0 * TILE_YD + 260.0);
    assert!((end_y - start_y).abs() > WHPA_DISTANCE_YD);

    // 1. Reference exact Detour length (no WHPA attached).
    let exact_cache = stage_lazy(&fixture.world, None, 128 * 1024 * 1024);
    let mut exact_oracles = NavOracles::new(
        &exact_cache,
        &model,
        &clock,
        Deadline::after(&clock, 10_000),
    );
    let exact_a = snap_must(&mut exact_oracles, &model, start_x, start_y);
    let exact_b = snap_must(&mut exact_oracles, &model, end_x, end_y);
    let WalkOutcome::Found(exact_edge) = exact_oracles
        .oracle(0)
        .expect("map 0")
        .walk(&exact_a, &exact_b, model.cost_profile(), None)
        .expect("exact walk")
    else {
        panic!("expected Found for exact walk");
    };

    // 2. WHPA-enabled lazy cache: walk() must load ONLY the 2 endpoint ADTs.
    let whpa_cache = stage_lazy(
        &fixture.world,
        Some(Arc::clone(&fixture.whpa)),
        128 * 1024 * 1024,
    );
    let mut oracles = NavOracles::new(&whpa_cache, &model, &clock, Deadline::after(&clock, 10_000));
    let a = snap_must(&mut oracles, &model, start_x, start_y);
    let b = snap_must(&mut oracles, &model, end_x, end_y);
    assert_eq!(
        oracles.stats().adts_loaded,
        2,
        "snap loads only 2 endpoint ADTs"
    );

    let WalkOutcome::Found(coarse) = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("whpa walk")
    else {
        panic!("expected Found from WHPA walk");
    };
    assert_eq!(oracles.stats().whpa_searches, 1);
    assert_eq!(
        oracles.stats().adts_loaded,
        2,
        "WHPA walk must NOT load intermediate corridor ADTs"
    );
    assert_eq!(oracles.stats().chained_fallbacks, 0);
    assert!(coarse.approximate.is_none());
    assert!(oracles.oracle(0).expect("map 0").is_unrefined(&coarse));

    // Second walk from the same origin `a` to a second distant point reuses `a`'s entry portal cache.
    let c = snap_must(
        &mut oracles,
        &model,
        -(TILE_YD + 260.0),
        -(3.0 * TILE_YD + 260.0),
    );
    let queries_before_second = oracles.stats().queries_created;
    let WalkOutcome::Found(_) = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &c, model.cost_profile(), None)
        .expect("second whpa walk")
    else {
        panic!("expected Found from second WHPA walk");
    };
    assert_eq!(oracles.stats().whpa_searches, 2);
    // Only `resolve_endpoint_snaps` (1 query) + `c`'s exit ADT query (1 query) should run;
    // `a`'s entry portals were served from cache (0 queries).
    assert_eq!(
        oracles.stats().queries_created,
        queries_before_second + 2,
        "origin `a` entry portals must be reused from per-scope cache"
    );

    // 3. Corridor-only refinement + densify on the winning walk.
    let refined = oracles
        .oracle(0)
        .expect("map 0")
        .refine_walk(&coarse, model.cost_profile(), None, None)
        .expect("refine_walk");
    assert_eq!(oracles.stats().whpa_refinements, 1);
    assert_eq!(oracles.stats().chained_fallbacks, 0);
    assert!(refined.approximate.is_none());
    assert!(!oracles.oracle(0).expect("map 0").is_unrefined(&refined));
    let ratio = refined.length_yd / exact_edge.length_yd;
    assert!(
        ratio <= 1.03,
        "refined WHPA path ({:.1} yd) must be within <= 3% of exact Detour ({:.1} yd), ratio={ratio:.4}",
        refined.length_yd,
        exact_edge.length_yd
    );

    let dense = oracles
        .oracle(0)
        .expect("map 0")
        .densify(&refined, 25.0)
        .expect("densify");
    assert!(dense.len() > refined.corners.len());
    let mut cursor = 0_usize;
    for corner in &refined.corners {
        let pos = dense[cursor..]
            .iter()
            .position(|pt| {
                pt.x.to_bits() == corner.point.x.to_bits()
                    && pt.y.to_bits() == corner.point.y.to_bits()
                    && pt.z.to_bits() == corner.point.z.to_bits()
            })
            .expect("densified polyline must contain every refined corner bit-for-bit in order");
        cursor += pos + 1;
    }
}

#[test]
fn whpa_reweights_profiles_and_avoid_steep_detours_around_steep_band() {
    let fixture = shared_grid_4x2();
    let cache = stage_lazy(
        &fixture.world,
        Some(Arc::clone(&fixture.whpa)),
        128 * 1024 * 1024,
    );
    let clock = ManualClock::new(0);

    let start_x = -260.0;
    let start_y = -260.0;
    let end_x = -260.0;
    let end_y = -(3.0 * TILE_YD + 260.0);

    // Walk vs Mount100: mount100 duration must be roughly half of walk duration.
    let walk_model = model_for(MovementMode::Walk, false);
    let mut walk_oracles =
        NavOracles::new(&cache, &walk_model, &clock, Deadline::after(&clock, 10_000));
    let wa = snap_must(&mut walk_oracles, &walk_model, start_x, start_y);
    let wb = snap_must(&mut walk_oracles, &walk_model, end_x, end_y);
    let WalkOutcome::Found(walk_edge) = walk_oracles
        .oracle(0)
        .expect("map 0")
        .walk(&wa, &wb, walk_model.cost_profile(), None)
        .expect("walk")
    else {
        panic!("expected walk Found");
    };

    let mount_model = model_for(MovementMode::Mount100, false);
    let mut mount_oracles = NavOracles::new(
        &cache,
        &mount_model,
        &clock,
        Deadline::after(&clock, 10_000),
    );
    let ma = snap_must(&mut mount_oracles, &mount_model, start_x, start_y);
    let mb = snap_must(&mut mount_oracles, &mount_model, end_x, end_y);
    let WalkOutcome::Found(mount_edge) = mount_oracles
        .oracle(0)
        .expect("map 0")
        .walk(&ma, &mb, mount_model.cost_profile(), None)
        .expect("mount walk")
    else {
        panic!("expected mount Found");
    };
    assert!(
        mount_edge.duration_s < walk_edge.duration_s * 0.6,
        "mount100 ({:.1}s) must be much faster than walk ({:.1}s)",
        mount_edge.duration_s,
        walk_edge.duration_s
    );

    // avoidSteep must detour through row ay=33 (longer than direct row ay=32) and produce zero Steep corners.
    let flat_model = model_for(MovementMode::Walk, true);
    let mut flat_oracles =
        NavOracles::new(&cache, &flat_model, &clock, Deadline::after(&clock, 10_000));
    let fa = snap_must(&mut flat_oracles, &flat_model, start_x, start_y);
    let fb = snap_must(&mut flat_oracles, &flat_model, end_x, end_y);
    let WalkOutcome::Found(flat_coarse) = flat_oracles
        .oracle(0)
        .expect("map 0")
        .walk(&fa, &fb, flat_model.cost_profile(), None)
        .expect("avoidSteep walk")
    else {
        panic!("expected avoidSteep Found");
    };
    let flat_refined = flat_oracles
        .oracle(0)
        .expect("map 0")
        .refine_walk(&flat_coarse, flat_model.cost_profile(), None, None)
        .expect("refine avoidSteep");
    assert!(
        flat_refined
            .corners
            .iter()
            .all(|c| c.area != SurfaceArea::Steep),
        "avoidSteep refined path must not contain Steep corners"
    );
    assert!(
        flat_refined.length_yd > walk_edge.length_yd + 50.0,
        "avoidSteep detour ({:.1} yd) must detour south around the steep band ({:.1} yd)",
        flat_refined.length_yd,
        walk_edge.length_yd
    );
}

#[test]
fn whpa_safer_blocked_detours_and_total_block_returns_absent_without_loading_intermediate_adts() {
    let fixture = shared_grid_4x2();
    let route_data = synthetic_route_data(false);
    let masks = MaskCache::new();
    let low_profile = profile_with(MovementMode::Walk, 10);
    let dp = danger_profile(&low_profile);
    let mask = masks.mask(&route_data, 0, &dp).expect("danger mask");
    let blocked = DangerRegion::blocked(Arc::clone(&mask));
    let penalty = DangerRegion::penalty(mask);

    let model = model_for(MovementMode::Walk, false);
    let clock = ManualClock::new(0);
    let start_x = -260.0;
    let start_y = -260.0;
    let end_x = -260.0;
    let end_y = -(3.0 * TILE_YD + 260.0);

    // 1. Blocked pass detours south through safe row ay=33 and never touches dangerous ADT (33, 32).
    let cache = stage_lazy(
        &fixture.world,
        Some(Arc::clone(&fixture.whpa)),
        128 * 1024 * 1024,
    );
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 10_000));
    let a = snap_must(&mut oracles, &model, start_x, start_y);
    let b = snap_must(&mut oracles, &model, end_x, end_y);
    let WalkOutcome::Found(safer_coarse) = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), Some(&blocked))
        .expect("safer blocked walk")
    else {
        panic!("expected safer Blocked Found via safe southern row");
    };
    assert_eq!(oracles.stats().adts_loaded, 2);
    let safer_refined = oracles
        .oracle(0)
        .expect("map 0")
        .refine_walk(
            &safer_coarse,
            model.cost_profile(),
            Some(&blocked),
            Some(&penalty),
        )
        .expect("refine safer");
    let b33_32 = (AdtKey { ax: 33, ay: 32 }).bounds();
    for corner in &safer_refined.corners {
        let in_danger = f64::from(corner.point.x) >= b33_32.min_x + 5.0
            && f64::from(corner.point.x) <= b33_32.max_x - 5.0
            && f64::from(corner.point.y) >= b33_32.min_y + 5.0
            && f64::from(corner.point.y) <= b33_32.max_y - 5.0;
        assert!(
            !in_danger,
            "safer Blocked refined path entered danger ADT (33,32): {:?}",
            corner.point
        );
    }

    // 2. When ALL areas are dangerous: Blocked returns Absent immediately with 0 intermediate ADT loads,
    //    and Penalty succeeds with unpenalized duration_s (not multiplied by 20x).
    let all_danger_data = synthetic_route_data(true);
    let all_danger_masks = MaskCache::new();
    let ad_mask = all_danger_masks
        .mask(&all_danger_data, 0, &dp)
        .expect("all-danger mask");
    let ad_blocked = DangerRegion::blocked(Arc::clone(&ad_mask));
    let ad_penalty = DangerRegion::penalty(ad_mask);

    let ad_cache = stage_lazy(
        &fixture.world,
        Some(Arc::clone(&fixture.whpa_all_danger)),
        128 * 1024 * 1024,
    );
    let mut ad_oracles =
        NavOracles::new(&ad_cache, &model, &clock, Deadline::after(&clock, 10_000));
    let da = snap_must(&mut ad_oracles, &model, start_x, start_y);
    let db = snap_must(&mut ad_oracles, &model, end_x, end_y);
    let blocked_res = ad_oracles
        .oracle(0)
        .expect("map 0")
        .walk(&da, &db, model.cost_profile(), Some(&ad_blocked))
        .expect("total blocked walk");
    assert!(matches!(blocked_res, WalkOutcome::Absent { .. }));
    assert_eq!(
        ad_oracles.stats().adts_loaded,
        2,
        "Blocked WHPA Absent must NOT fall back to flat Detour and load intermediate ADTs"
    );

    let WalkOutcome::Found(pen_coarse) = ad_oracles
        .oracle(0)
        .expect("map 0")
        .walk(&da, &db, model.cost_profile(), Some(&ad_penalty))
        .expect("penalty walk")
    else {
        panic!("expected Penalty Found");
    };
    // ~1,600 yd at 7 yd/s is ~228s; if 20x penalty leaked into duration_s it would be > 4,000s.
    assert!(
        pen_coarse.duration_s < 500.0,
        "Penalty duration_s ({:.1}s) must reflect actual travel time, not penalized cost",
        pen_coarse.duration_s
    );
}

#[test]
fn build_legs_refines_coarse_whpa_edge_and_windowed_tight_budget_succeeds() {
    let fixture = shared_grid_4x2();
    let route_data = synthetic_route_data(false);
    let masks = MaskCache::new();
    let profile = profile_with(MovementMode::Walk, 60);
    let options = options_with(false);
    let model = CostModel::new(&profile, &options, &default_constants(), &[]).expect("cost model");
    let clock = ManualClock::new(0);

    // Pick a tight tile budget where pin_cap (budget / 2) fits 3 ADTs (the 2 permanent endpoint
    // ADTs plus 1 transient intermediate ADT) but NOT all 4 corridor ADTs at once, forcing
    // PinCapExceeded -> windowed refinement.
    let max_file = fixture
        .world
        .files
        .iter()
        .map(|f| f.bytes)
        .max()
        .expect("file");
    let tight_budget = max_file.saturating_mul(24).saturating_add(4096);
    let cache = stage_lazy(
        &fixture.world,
        Some(Arc::clone(&fixture.whpa)),
        tight_budget,
    );
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 10_000));

    let a = snap_must(&mut oracles, &model, -260.0, -260.0);
    let b = snap_must(&mut oracles, &model, -260.0, -(3.0 * TILE_YD + 260.0));
    let WalkOutcome::Found(coarse) = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("walk")
    else {
        panic!("expected Found");
    };
    assert!(oracles.oracle(0).expect("map 0").is_unrefined(&coarse));

    let seg = SegmentRoute {
        edges: vec![RouteEdge::Walk {
            map_id: 0,
            edge: coarse.clone(),
        }],
        duration_s: coarse.duration_s,
        fare_copper: 0,
        danger_s: 0.0,
        danger_stops: 0,
        capped: false,
    };
    let dummy_stop = |idx: u32, pt: WorldPoint| RouteStop {
        index: idx,
        input: router::api::StopInput {
            map_id: 0,
            x: f64::from(pt.x),
            y: f64::from(pt.y),
            z: None,
        },
        snapped: MapPoint {
            map_id: 0,
            x: f64::from(pt.x),
            y: f64::from(pt.y),
            z: f64::from(pt.z),
        },
        moved_yd: 0.0,
        stub: None,
        level_guessed: false,
        alternatives: Vec::new(),
    };
    let stops = [dummy_stop(0, a.point), dummy_stop(1, b.point)];
    let leg_ctx = LegContext {
        data: &route_data,
        profile: &profile,
        cost: &model,
        options: &options,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 10_000),
        stops: &stops,
        hearthstone: None,
    };

    let outcome = build_legs(0, &seg, &leg_ctx, &mut oracles).expect("build_legs");
    assert_eq!(oracles.stats().whpa_refinements, 1);
    assert_eq!(oracles.stats().chained_fallbacks, 0);
    assert!(!outcome.legs.is_empty());
    for leg in &outcome.legs {
        assert!(
            leg.warnings
                .iter()
                .all(|w| w.code != WarningCode::ApproximateLongRoute),
            "WHPA route must not emit approximate_long_route"
        );
    }
}

/// Custom purely spatial `RegionRule` (`area_mode() == None`) exercising the clean flat-Detour fallback.
struct SpatialOnlyFree;

impl RegionRule for SpatialOnlyFree {
    fn rule(&self, _centroid: WorldPoint) -> RegionCost {
        RegionCost::Free
    }
}

#[test]
fn spatial_only_region_rule_falls_back_cleanly_to_exact_detour() {
    let fixture = shared_grid_4x2();
    let cache = stage_lazy(
        &fixture.world,
        Some(Arc::clone(&fixture.whpa)),
        128 * 1024 * 1024,
    );
    let model = model_for(MovementMode::Walk, false);
    let clock = ManualClock::new(0);
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 10_000));

    let a = snap_must(&mut oracles, &model, -260.0, -260.0);
    let b = snap_must(&mut oracles, &model, -260.0, -(3.0 * TILE_YD + 260.0));
    let WalkOutcome::Found(edge) = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), Some(&SpatialOnlyFree))
        .expect("spatial fallback walk")
    else {
        panic!("expected Found from spatial-only fallback");
    };
    assert_eq!(oracles.stats().whpa_searches, 0);
    assert!(!oracles.oracle(0).expect("map 0").is_unrefined(&edge));
}

#[test]
fn whpa_expands_to_3x3_neighborhood_when_start_adt_is_missing_from_whpa() {
    let fixture = shared_grid_4x2();
    let settings = coarse_settings();
    // Build a WHPA graph that omits the start ADT (32, 32) so single-ADT portal lookup yields 0
    // links and try_walk_whpa must expand to the 3x3 neighborhood around (32, 32) to reach (35, 32).
    let adt_shas: Vec<(AdtKey, [u8; 32])> = fixture
        .world
        .wnav_bytes
        .iter()
        .filter(|(adt, _)| **adt != (AdtKey { ax: 32, ay: 32 }))
        .map(|(&adt, bytes)| (adt, sha256(bytes)))
        .collect();
    let reader = MapAdtBytes(&fixture.world.wnav_bytes);
    let partial_whpa = Arc::new(
        build_whpa(
            0,
            &settings,
            &fixture.world.spec.islands,
            &adt_shas,
            &[],
            &[],
            &reader,
            &DangerStripAreas,
        )
        .expect("build partial whpa"),
    );

    let cache = stage_lazy(&fixture.world, Some(partial_whpa), 128 * 1024 * 1024);
    let model = model_for(MovementMode::Walk, false);
    let clock = ManualClock::new(0);
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 10_000));

    let a = snap_must(&mut oracles, &model, -260.0, -260.0);
    let b = snap_must(&mut oracles, &model, -260.0, -(3.0 * TILE_YD + 260.0));
    let WalkOutcome::Found(edge) = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("neighborhood whpa walk")
    else {
        panic!("expected Found from 3x3 neighborhood WHPA expansion");
    };
    assert!(
        oracles.stats().whpa_searches >= 1,
        "expected WHPA search to succeed via 3x3 neighborhood expansion"
    );
    assert_eq!(oracles.stats().chained_fallbacks, 0);
    assert!(oracles.oracle(0).expect("map 0").is_unrefined(&edge));
}

#[test]
fn whpa_expands_to_3x3_neighborhood_when_end_adt_is_missing_from_whpa() {
    let fixture = shared_grid_4x2();
    let settings = coarse_settings();
    let adt_shas: Vec<(AdtKey, [u8; 32])> = fixture
        .world
        .wnav_bytes
        .iter()
        .filter(|(adt, _)| **adt != (AdtKey { ax: 35, ay: 32 }))
        .map(|(&adt, bytes)| (adt, sha256(bytes)))
        .collect();
    let reader = MapAdtBytes(&fixture.world.wnav_bytes);
    let partial_whpa = Arc::new(
        build_whpa(
            0,
            &settings,
            &fixture.world.spec.islands,
            &adt_shas,
            &[],
            &[],
            &reader,
            &DangerStripAreas,
        )
        .expect("build partial whpa end"),
    );

    let cache = stage_lazy(&fixture.world, Some(partial_whpa), 128 * 1024 * 1024);
    let model = model_for(MovementMode::Walk, false);
    let clock = ManualClock::new(0);
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 10_000));

    let a = snap_must(&mut oracles, &model, -260.0, -260.0);
    let b = snap_must(&mut oracles, &model, -260.0, -(3.0 * TILE_YD + 260.0));
    let WalkOutcome::Found(edge) = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("neighborhood whpa walk end")
    else {
        panic!("expected Found from end 3x3 neighborhood WHPA expansion");
    };
    assert!(oracles.stats().whpa_searches >= 1);
    assert_eq!(oracles.stats().chained_fallbacks, 0);
    assert!(oracles.oracle(0).expect("map 0").is_unrefined(&edge));
}

/// Builds a 5x1 world (`ax in 32..=36, ay == 32`) whose far ADT `(36, 32)` contains an elevated
/// pocket linked to the main floor only by a one-way off-mesh drop link (`pocket -> floor`), so
/// both share an island id while `floor -> pocket` is exhaustively unreachable.
fn build_sealed_pocket_fixture() -> (BuiltWorld, Arc<WhpaGraph>, f32, f32) {
    let adts: Vec<AdtKey> = (32..=36).map(|ax| AdtKey { ax, ay: 32 }).collect();
    let mut scene = SyntheticScene::new();
    let pocket_x = -260.0_f32;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "test world bounds fit cleanly in f32"
    )]
    let pocket_y = -260.0_f32 - 4.0 * TILE_YD as f32;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "test world bounds fit cleanly in f32"
    )]
    {
        let north_x = (HALF_MAP_YD - 32.0 * TILE_YD + 10.0) as f32;
        let south_x = (HALF_MAP_YD - 33.0 * TILE_YD - 10.0) as f32;
        let west_y = (HALF_MAP_YD - 32.0 * TILE_YD + 10.0) as f32;
        let east_y = (HALF_MAP_YD - 37.0 * TILE_YD - 10.0) as f32;
        scene.floor(south_x, east_y, north_x, west_y, 0.0);
        // Elevated pocket strictly inside (36, 32) (> 120 yd wide so snap escape keeps it open).
        scene.floor(
            pocket_x - 80.0,
            pocket_y - 80.0,
            pocket_x + 80.0,
            pocket_y + 80.0,
            20.0,
        );
        scene.link(OffMeshLink {
            link_id: 77,
            a: WorldPoint {
                x: pocket_x,
                y: pocket_y + 70.0,
                z: 20.0,
            },
            b: WorldPoint {
                x: pocket_x,
                y: pocket_y + 110.0,
                z: 0.0,
            },
            radius_yd: 3.0,
            bidirectional: false,
        });
    }

    let settings = coarse_settings();
    let world = build_world(0, Generation(117), &adts, &scene);
    let adt_shas: Vec<(AdtKey, [u8; 32])> = world
        .wnav_bytes
        .iter()
        .map(|(&adt, bytes)| (adt, sha256(bytes)))
        .collect();
    let reader = MapAdtBytes(&world.wnav_bytes);
    let whpa = Arc::new(
        build_whpa(
            0,
            &settings,
            &world.spec.islands,
            &adt_shas,
            &[],
            &[],
            &reader,
            &DangerStripAreas,
        )
        .expect("build sealed pocket whpa"),
    );
    (world, whpa, pocket_x, pocket_y)
}

fn snap_at_z(
    oracles: &mut NavOracles<'_>,
    model: &CostModel,
    x: f32,
    y: f32,
    z: f32,
) -> SnappedPoint {
    match oracles
        .oracle(0)
        .expect("map 0")
        .snap(
            SnapInput {
                map_id: 0,
                x: f64::from(x),
                y: f64::from(y),
                z: Some(z),
                radius_yd: 40.0,
                rule: SnapRule::UserStop,
            },
            model.cost_profile(),
        )
        .expect("snap at z")
    {
        SnapResult::Snapped { at, .. } => at,
        SnapResult::TooFar { .. } => panic!("expected snap at ({x}, {y}, {z})"),
    }
}

#[test]
fn whpa_caches_proven_sealed_pocket_without_poisoning_reverse_direction() {
    let (world, whpa, pocket_x, pocket_y) = build_sealed_pocket_fixture();
    let cache = stage_lazy(&world, Some(whpa), 128 * 1024 * 1024);
    let model = CostModel::new(
        &profile_with(MovementMode::Walk, 60),
        &options_with(false),
        &default_constants(),
        &[router::cost::UsableLink {
            link_id: 77,
            time_s: 5.0,
            is_estimated: false,
        }],
    )
    .expect("pocket cost model");
    let clock = ManualClock::new(0);

    // 1. Cold query from (32, 32) into the one-way pocket proves sealed in 3x3 and caches empty.
    let mut o1 = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 10_000));
    let start = snap_must(&mut o1, &model, -260.0, -260.0);
    let pocket = snap_at_z(&mut o1, &model, pocket_x, pocket_y, 20.0);
    let r1 = o1
        .oracle(0)
        .expect("map 0")
        .walk(&start, &pocket, model.cost_profile(), None)
        .expect("cold sealed walk");
    assert!(
        matches!(r1, WalkOutcome::Absent { .. }),
        "expected Absent, got {r1:?} (start={start:?}, pocket={pocket:?}, stats={:?})",
        o1.stats()
    );
    assert_eq!(o1.stats().chained_fallbacks, 0);
    assert_eq!(o1.stats().searches_escalated, 0);

    // 2. Warm query in a fresh scope hits the cached empty entry without running WHPA or Detour.
    let mut o2 = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 10_000));
    let start2 = snap_must(&mut o2, &model, -260.0, -260.0);
    let pocket2 = snap_at_z(&mut o2, &model, pocket_x, pocket_y, 20.0);
    let q_before = o2.stats().queries_created;
    let r2 = o2
        .oracle(0)
        .expect("map 0")
        .walk(&start2, &pocket2, model.cost_profile(), None)
        .expect("warm sealed walk");
    assert!(matches!(r2, WalkOutcome::Absent { .. }));
    assert_eq!(o2.stats().whpa_searches, 0);
    assert_eq!(o2.stats().chained_fallbacks, 0);
    assert_eq!(
        o2.stats().queries_created - q_before,
        1,
        "o1={:?} o2={:?} q_before={q_before}",
        o1.stats(),
        o2.stats()
    );

    // 3. Reverse direction (pocket -> floor) still succeeds via the one-way link.
    let q_rev = o2.stats().queries_created;
    let r_rev = o2
        .oracle(0)
        .expect("map 0")
        .walk(&pocket2, &start2, model.cost_profile(), None)
        .expect("reverse one-way walk");
    assert!(
        matches!(r_rev, WalkOutcome::Found(_)),
        "one-way exit from pocket must still succeed: {r_rev:?} (q_rev_delta={}, o2={:?})",
        o2.stats().queries_created - q_rev,
        o2.stats(),
    );
}

#[test]
fn whpa_sealed_pocket_does_not_cache_empty_when_node_limit_hits_with_unloaded_border() {
    let (world, whpa, pocket_x, pocket_y) = build_sealed_pocket_fixture();
    let cache = stage_lazy(&world, Some(whpa), 128 * 1024 * 1024);
    let model = CostModel::new(
        &profile_with(MovementMode::Walk, 60),
        &options_with(false),
        &default_constants(),
        &[router::cost::UsableLink {
            link_id: 77,
            time_s: 5.0,
            is_estimated: false,
        }],
    )
    .expect("pocket cost model");
    let clock = ManualClock::new(0);

    // 1. With tiny small+large pools, `OUT_OF_NODES` fires alongside `UNLOADED_BORDER` and must
    //    NOT cache `proven_empty` in the generation-scoped slot cache.
    let mut o_tiny =
        NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 10_000)).with_pools(1, 2);
    let start = snap_must(&mut o_tiny, &model, -260.0, -260.0);
    let pocket = snap_at_z(&mut o_tiny, &model, pocket_x, pocket_y, 20.0);
    let r_tiny = o_tiny
        .oracle(0)
        .expect("map 0")
        .walk(&start, &pocket, model.cost_profile(), None)
        .expect("tiny pool walk");
    assert!(matches!(
        r_tiny,
        WalkOutcome::Absent { .. } | WalkOutcome::Unknown { .. }
    ));

    // 2. A fresh roomy scope with `small_pool = 1` must escalate via `retry_large` (proving step 1
    //    did not poison the slot cache) and then cache `proven_empty`.
    let mut o_roomy = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 10_000))
        .with_pools(1, 65_535);
    let start2 = snap_must(&mut o_roomy, &model, -260.0, -260.0);
    let pocket2 = snap_at_z(&mut o_roomy, &model, pocket_x, pocket_y, 20.0);
    let q_roomy = o_roomy.stats().queries_created;
    let r_roomy = o_roomy
        .oracle(0)
        .expect("map 0")
        .walk(&start2, &pocket2, model.cost_profile(), None)
        .expect("roomy pool walk");
    assert!(matches!(r_roomy, WalkOutcome::Absent { .. }));
    assert!(
        o_roomy.stats().queries_created - q_roomy > 1,
        "tiny pool must not have cached proven_empty: delta={}",
        o_roomy.stats().queries_created - q_roomy
    );

    // 3. Subsequent warm scope hits the cached `proven_empty` entry in 1 query.
    let mut o_warm = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 10_000));
    let start3 = snap_must(&mut o_warm, &model, -260.0, -260.0);
    let pocket3 = snap_at_z(&mut o_warm, &model, pocket_x, pocket_y, 20.0);
    let q_warm = o_warm.stats().queries_created;
    let r_warm = o_warm
        .oracle(0)
        .expect("map 0")
        .walk(&start3, &pocket3, model.cost_profile(), None)
        .expect("warm pool walk");
    assert!(matches!(r_warm, WalkOutcome::Absent { .. }));
    assert_eq!(o_warm.stats().queries_created - q_warm, 1);
}
