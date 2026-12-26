//! Integration tests for `router::plan` (U12): hearthstone at-most-once largest gain, missing and
//! unreachable bind warnings, multi-stop concatenation, E8 `stop_unwalkable`, stub threshold,
//! `sameAs` summary copy, `fromIndex`/`toIndex` over a synthetic grid, `transport_data_missing`,
//! `tiles_missing`, `safer` avoidance, and U1 JSON round-trip compatibility.

mod support;

use std::collections::{BTreeMap, BTreeSet};

use navmesh::{Generation, SurfaceArea, WorldPoint};
use routedata::curated::HubFaction as CuratedHubFaction;
use routedata::data::RouteData;
use routedata::grid::{AreaGrid, CHUNK_YD};
use router::api::{
    BindPoint, HearthstoneInput, HubFaction, MovementModeInput, RouteOptions, RouteResponseV1,
    RouterProfile, RouterRouteRequestV1, StopInput, UnavailableCode, WarningCode,
};
use router::clock::Deadline;
use router::cost::{CostModel, UsableLink};
use router::danger::MaskCache;
use router::edgecache::EdgeCache;
use router::model::{LegMode, ResolvedOptions, ResolvedProfile, VariantKind};
use router::oracle::{Corner, SnapResult, WalkEdge, WalkOutcome};
use router::plan::{
    PlanInputs, SNAP_RADIUS_YD, STUB_MIN_YD, plan_request, plan_request_with_stats,
};
use router::terminals::TerminalTable;
use serde_json::Value;
use support::json::json_eq_f64;
use support::{
    FakeOracle, FakeOracleSet, ManualClock, RegionTag, RouteDataBuilder, WalkScript, snapped,
};

const MAP_A: u32 = 9001;
const MAP_B: u32 = 9002;
const AREA_SAFE: u32 = 100;
const AREA_HIGH: u32 = 101;
const AREA_HUB: u32 = 102;

fn cell_center(col: u32, row: u32) -> (f64, f64) {
    let x = -(f64::from(row) + 0.5) * CHUNK_YD;
    let y = -(f64::from(col) + 0.5) * CHUNK_YD;
    (x, y)
}

fn base_request(stops: Vec<StopInput>) -> RouterRouteRequestV1 {
    RouterRouteRequestV1 {
        version: 1,
        request_id: "test-req-0001".to_owned(),
        stops,
        options: Some(RouteOptions {
            variants: None,
            avoid_steep: Some(false),
            use_hearthstone: Some(true),
            densify_yd: Some(0.0),
        }),
        profile: RouterProfile {
            faction: HubFaction::Alliance,
            level: 12,
            movement_mode: MovementModeInput::Walk,
            speed_bonus_pct: 0,
            locked_taxi_node_ids: Vec::new(),
            hearthstone: HearthstoneInput {
                enabled: false,
                npc_id: None,
                bind: None,
            },
            enemy_hub_warnings: true,
        },
    }
}

fn walk_edge_exact(pts: &[WorldPoint], cost: &CostModel) -> WalkEdge {
    let corners: Vec<Corner> = pts
        .iter()
        .map(|&point| Corner {
            point,
            area: SurfaceArea::Ground,
            indoor: false,
            link_id: None,
        })
        .collect();
    let mut length_yd = 0.0_f64;
    for pair in corners.windows(2) {
        let dx = f64::from(pair[1].point.x) - f64::from(pair[0].point.x);
        let dy = f64::from(pair[1].point.y) - f64::from(pair[0].point.y);
        let dz = f64::from(pair[1].point.z) - f64::from(pair[0].point.z);
        length_yd += (dx * dx + dy * dy + dz * dz).sqrt();
    }
    let (duration_s, _) = cost.walk_duration(&corners);
    WalkEdge {
        corners,
        duration_s,
        length_yd,
        approximate: None,
        tiles_missing: false,
    }
}

fn default_nav_gens() -> BTreeMap<u32, Generation> {
    let mut map = BTreeMap::new();
    map.insert(MAP_A, Generation(0x0123_4567_89ab_cdef));
    map.insert(MAP_B, Generation(0xfedc_ba98_7654_3210));
    map
}

fn synthetic_grid_data() -> RouteData {
    let mut cells = [AREA_SAFE; 256];
    for row in 4..8_usize {
        for col in 0..16_usize {
            cells[row * 16 + col] = AREA_HIGH;
        }
    }
    for row in 8..12_usize {
        for col in 0..16_usize {
            cells[row * 16 + col] = AREA_HUB;
        }
    }
    let mut grid = AreaGrid::new(MAP_A, 32, 32, 32, 32).expect("grid");
    grid.set_adt(32, 32, &cells).expect("adt");

    RouteDataBuilder::new()
        .area(
            AREA_SAFE,
            MAP_A,
            "Example Vale",
            Some(1),
            false,
            None,
            false,
        )
        .area(
            AREA_HIGH,
            MAP_A,
            "Example Crag",
            Some(40),
            false,
            None,
            false,
        )
        .area(
            AREA_HUB,
            MAP_A,
            "Example Fort",
            Some(10),
            false,
            Some(CuratedHubFaction::Horde),
            false,
        )
        .custom_grid(grid)
        .build()
}

#[test]
#[allow(
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "multi-stop hearthstone and sameAs integration test"
)]
fn u12_hearthstone_used_at_most_once_in_largest_gain_segment_and_multistop_concatenation() {
    assert!((SNAP_RADIUS_YD - 40.0).abs() < f64::EPSILON);
    assert!((STUB_MIN_YD - 0.5).abs() < f64::EPSILON);

    let data = RouteDataBuilder::new().with_grid(MAP_A).build();
    let mut req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: 0.0,
            y: 0.0,
            z: Some(0.0),
        },
        StopInput {
            map_id: MAP_A,
            x: 100.0,
            y: 0.0,
            z: Some(0.0),
        },
        StopInput {
            map_id: MAP_A,
            x: 400.0,
            y: 0.0,
            z: Some(0.0),
        },
    ]);
    req.profile.hearthstone = HearthstoneInput {
        enabled: true,
        npc_id: Some(4242),
        bind: Some(BindPoint {
            map_id: MAP_A,
            x: 390.0,
            y: 0.0,
        }),
    };

    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost =
        CostModel::new(&profile, &options, &data.snapshot().constants, &[]).expect("cost model");

    // Handles assigned by FakeOracle::snap in order:
    // stop0=100 (0,0), stop1=101 (100,0), stop2=102 (400,0), bind=103 (390,0)
    let p0 = WorldPoint {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    };
    let p1 = WorldPoint {
        x: 100.0,
        y: 0.0,
        z: 0.0,
    };
    let p2 = WorldPoint {
        x: 400.0,
        y: 0.0,
        z: 0.0,
    };
    let pb = WorldPoint {
        x: 390.0,
        y: 0.0,
        z: 0.0,
    };

    let mut oracle = FakeOracle::new(MAP_A);
    // Seg 0 direct: 100 yd -> ~14.3 s. Via hearth (cast 10s + walk 290yd) -> slower, no gain.
    // Wait: let's make seg 0 also have a small gain (e.g. direct 200s, bind->p1 180s => gain -10s),
    // and seg 1 have a huge gain (direct 300s, bind->p2 10s => gain -280s).
    let mut e_0_1 = walk_edge_exact(&[p0, p1], &cost);
    e_0_1.duration_s = 200.0;
    let mut e_b_1 = walk_edge_exact(&[pb, p1], &cost);
    e_b_1.duration_s = 180.0;
    let mut e_1_2 = walk_edge_exact(&[p1, p2], &cost);
    e_1_2.duration_s = 300.0;
    let mut e_b_2 = walk_edge_exact(&[pb, p2], &cost);
    e_b_2.duration_s = 10.0;

    oracle.set_walk(100, 101, WalkOutcome::Found(e_0_1));
    oracle.set_walk(103, 101, WalkOutcome::Found(e_b_1));
    oracle.set_walk(101, 102, WalkOutcome::Found(e_1_2));
    oracle.set_walk(103, 102, WalkOutcome::Found(e_b_2));

    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);

    let clock = ManualClock::new(1_000);
    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let terminals = BTreeMap::new();
    let nav_gens = default_nav_gens();
    let excluded_elevators = BTreeSet::new();

    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };

    let (response, stats) = plan_request(&inputs, &req, &mut oracles).expect("plan_request");
    assert!(response.hearthstone.is_some());
    assert_eq!(stats.variants_returned as usize, response.variants.len());

    let fastest = response
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Fastest)
        .expect("fastest variant");
    let hs_legs: Vec<_> = fastest
        .legs
        .iter()
        .filter(|l| l.mode == LegMode::Hearthstone)
        .collect();
    assert_eq!(hs_legs.len(), 1, "hearthstone used at most once");
    assert_eq!(
        hs_legs[0].segment, 1,
        "hearthstone chosen in segment 1 (largest gain)"
    );

    // Multi-stop concatenation: segment 0 walk + segment 1 hearthstone + segment 1 walk.
    let segments: Vec<u32> = fastest.legs.iter().map(|l| l.segment).collect();
    assert_eq!(segments, vec![0, 1, 1]);

    // GroundOnly never uses hearthstone.
    let ground = response
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::GroundOnly)
        .expect("groundOnly variant");
    assert!(ground.same_as.is_none());
    assert!(ground.legs.iter().all(|l| l.mode != LegMode::Hearthstone));

    // Cheapest equals fastest (both fare 0, same edges) -> sameAs = fastest, empty legs, copied summary!
    let cheapest = response
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Cheapest)
        .expect("cheapest variant");
    assert_eq!(cheapest.same_as, Some(VariantKind::Fastest));
    assert!(cheapest.legs.is_empty());
    assert_eq!(cheapest.summary, fastest.summary);

    // U1 JSON round-trip check using support::json::json_eq_f64.
    let serialized: Value = serde_json::to_value(&response).expect("serialize RouteResponseV1");
    let reparsed: RouteResponseV1 =
        serde_json::from_value(serialized.clone()).expect("deserialize RouteResponseV1");
    let reserialized: Value = serde_json::to_value(&reparsed).expect("re-serialize");
    assert!(json_eq_f64(&serialized, &reserialized));
}

#[test]
#[allow(
    clippy::similar_names,
    reason = "two oracle setups for missing vs unreachable bind"
)]
fn u12_hearthstone_bind_missing_and_unreachable_warnings() {
    let data = RouteDataBuilder::new().with_grid(MAP_A).build();
    let p0 = WorldPoint {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    };
    let p1 = WorldPoint {
        x: 50.0,
        y: 0.0,
        z: 0.0,
    };

    let mut req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: 0.0,
            y: 0.0,
            z: Some(0.0),
        },
        StopInput {
            map_id: MAP_A,
            x: 50.0,
            y: 0.0,
            z: Some(0.0),
        },
    ]);
    req.profile.hearthstone = HearthstoneInput {
        enabled: true,
        npc_id: None,
        bind: None,
    };

    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost =
        CostModel::new(&profile, &options, &data.snapshot().constants, &[]).expect("cost model");

    let mut oracle = FakeOracle::new(MAP_A);
    oracle.set_walk(
        100,
        101,
        WalkOutcome::Found(walk_edge_exact(&[p0, p1], &cost)),
    );
    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);

    let clock = ManualClock::new(0);
    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let terminals = BTreeMap::new();
    let nav_gens = default_nav_gens();
    let excluded_elevators = BTreeSet::new();
    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };

    let (resp_missing, _) = plan_request(&inputs, &req, &mut oracles).expect("plan_request");
    assert!(resp_missing.hearthstone.is_none());
    assert!(
        resp_missing
            .warnings
            .iter()
            .any(|w| w.code == WarningCode::HearthstoneBindMissing)
    );

    // Now set bind to a point that fails to snap (TooFar).
    req.profile.hearthstone.bind = Some(BindPoint {
        map_id: MAP_A,
        x: 500.0,
        y: 500.0,
    });
    let mut oracle2 = FakeOracle::new(MAP_A);
    oracle2.set_walk(
        100,
        101,
        WalkOutcome::Found(walk_edge_exact(&[p0, p1], &cost)),
    );
    oracle2.set_snap_override(
        500.0,
        500.0,
        SnapResult::TooFar {
            nearest_yd: Some(75.0),
            tiles_missing: false,
        },
    );
    let mut oracles2 = FakeOracleSet::default();
    oracles2.insert(oracle2);

    let (resp_unreach, _) = plan_request(&inputs, &req, &mut oracles2).expect("plan_request");
    assert!(resp_unreach.hearthstone.is_none());
    assert!(
        resp_unreach
            .warnings
            .iter()
            .any(|w| w.code == WarningCode::HearthstoneBindUnreachable)
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "integration test covering E8, stubs, warnings and safer detour"
)]
fn u12_e8_stop_unwalkable_and_stub_threshold_and_response_warnings() {
    let data = synthetic_grid_data();
    let s0 = cell_center(2, 1);
    let s1 = cell_center(2, 6);
    let req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: s0.0,
            y: s0.1,
            z: None,
        },
        StopInput {
            map_id: MAP_A,
            x: s1.0,
            y: s1.1,
            z: None,
        },
    ]);

    // First test E8 on stop 1 (second stop).
    let mut oracle_e8 = FakeOracle::new(MAP_A);
    oracle_e8.set_snap_override(
        s1.0,
        s1.1,
        SnapResult::TooFar {
            nearest_yd: Some(57.34),
            tiles_missing: false,
        },
    );
    let mut oracles_e8 = FakeOracleSet::default();
    oracles_e8.insert(oracle_e8);

    let clock = ManualClock::new(0);
    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let terminals = BTreeMap::new();
    let nav_gens = default_nav_gens();
    let mut excluded_elevators = BTreeSet::new();
    excluded_elevators.insert(MAP_A);
    excluded_elevators.insert(MAP_B); // untouched map must NOT produce warning

    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };

    let err = plan_request(&inputs, &req, &mut oracles_e8).expect_err("must fail with E8");
    assert_eq!(err.status, 422);
    assert_eq!(err.body.error, "stop_unwalkable");
    assert_eq!(err.body.details.len(), 1);
    assert_eq!(err.body.details[0]["stopIndex"], 1);
    assert_eq!(err.body.details[0]["nearestYd"], 57.3);

    // Now test stub (> 0.5 yd on stop 0, <= 0.5 yd on stop 1), ground warning fromIndex/toIndex,
    // transport_data_missing once for MAP_A only, tiles_missing from stop 0 snap, and safer detour!
    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost =
        CostModel::new(&profile, &options, &data.snapshot().constants, &[]).expect("cost model");

    #[allow(
        clippy::cast_possible_truncation,
        reason = "synthetic coords fit in f32"
    )]
    let pt0 = WorldPoint {
        x: s0.0 as f32,
        y: s0.1 as f32,
        z: 0.0,
    };
    let mid_high = cell_center(5, 5);
    #[allow(
        clippy::cast_possible_truncation,
        reason = "synthetic coords fit in f32"
    )]
    let pt_mid = WorldPoint {
        x: mid_high.0 as f32,
        y: mid_high.1 as f32,
        z: 0.0,
    };
    #[allow(
        clippy::cast_possible_truncation,
        reason = "synthetic coords fit in f32"
    )]
    let pt1 = WorldPoint {
        x: s1.0 as f32,
        y: s1.1 as f32,
        z: 0.0,
    };

    let mut oracle_ok = FakeOracle::new(MAP_A);
    oracle_ok.set_snap_override(
        s0.0,
        s0.1,
        SnapResult::Snapped {
            at: snapped(MAP_A, pt0.x, pt0.y, pt0.z, 100),
            moved_yd: 1.74,
            level_guessed: false,
            alternatives: Vec::new(),
            tiles_missing: true,
        },
    );
    oracle_ok.set_snap_override(
        s1.0,
        s1.1,
        SnapResult::Snapped {
            at: snapped(MAP_A, pt1.x, pt1.y, pt1.z, 101),
            moved_yd: 0.4,
            level_guessed: false,
            alternatives: Vec::new(),
            tiles_missing: false,
        },
    );
    // Direct walk passes through high-level cells (pt_mid, pt1).
    oracle_ok.set_walk(
        100,
        101,
        WalkOutcome::Found(walk_edge_exact(&[pt0, pt_mid, pt1], &cost)),
    );
    // Safer blocked -> absent, penalty -> safe-ish shorter-danger detour.
    oracle_ok.set_walk_script(
        100,
        101,
        RegionTag::Blocked,
        WalkScript::Outcome(WalkOutcome::Absent { closest: None }),
    );
    let safe_detour = cell_center(2, 3);
    #[allow(
        clippy::cast_possible_truncation,
        reason = "synthetic coords fit in f32"
    )]
    let pt_safe = WorldPoint {
        x: safe_detour.0 as f32,
        y: safe_detour.1 as f32,
        z: 0.0,
    };
    oracle_ok.set_walk_script(
        100,
        101,
        RegionTag::Penalty,
        WalkScript::Outcome(WalkOutcome::Found(walk_edge_exact(
            &[pt0, pt_safe, pt1],
            &cost,
        ))),
    );
    oracle_ok.set_clock_step_ms(clock.clone(), 2);

    let mut oracles_ok = FakeOracleSet::default();
    oracles_ok.insert(oracle_ok);

    let (resp, _) = plan_request(&inputs, &req, &mut oracles_ok).expect("plan_request");
    // Stub present on stop 0 (1.7 yd > 0.5), absent on stop 1 (0.4 yd <= 0.5).
    assert!(resp.stops[0].stub.is_some());
    assert!((resp.stops[0].moved_yd - 1.7).abs() < 1e-9);
    assert!(resp.stops[1].stub.is_none());

    // transport_data_missing once for MAP_A only (MAP_B untouched).
    let tdm: Vec<_> = resp
        .warnings
        .iter()
        .filter(|w| w.code == WarningCode::TransportDataMissing)
        .collect();
    assert_eq!(tdm.len(), 1);
    assert_eq!(tdm[0].map_id, Some(MAP_A));

    // tiles_missing once for MAP_A from stop 0 snap.
    let tm: Vec<_> = resp
        .warnings
        .iter()
        .filter(|w| w.code == WarningCode::TilesMissing)
        .collect();
    assert_eq!(tm.len(), 1);
    assert_eq!(tm[0].map_id, Some(MAP_A));

    // Ground-leg warning carries fromIndex=1, toIndex=2 over the synthetic grid.
    let fastest = resp
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Fastest)
        .expect("fastest");
    let hl_warn = fastest.legs[0]
        .warnings
        .iter()
        .find(|w| w.code == WarningCode::HighLevelZone)
        .expect("high_level_zone warning");
    assert_eq!(hl_warn.from_index, Some(1));
    assert_eq!(hl_warn.to_index, Some(2));
    assert_eq!(hl_warn.area_name.as_deref(), Some("Example Crag"));

    // Safer variant takes the penalty detour and reduces danger exposure relative to fastest.
    let safer = resp
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Safer)
        .expect("safer variant");
    assert!(safer.same_as.is_none());
    assert!(!safer.legs.is_empty());
    assert!(
        safer.summary.danger_sec < fastest.summary.danger_sec,
        "expected safer danger_sec ({}) < fastest danger_sec ({})",
        safer.summary.danger_sec,
        fastest.summary.danger_sec
    );

    // Timing stage values reflect microsecond clock steps.
    assert!(resp.timing.search_ms > 0.0);
}

#[test]
fn u12_deadline_passed_returns_e15() {
    let data = RouteDataBuilder::new().with_grid(MAP_A).build();
    let req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: 0.0,
            y: 0.0,
            z: Some(0.0),
        },
        StopInput {
            map_id: MAP_A,
            x: 50.0,
            y: 0.0,
            z: Some(0.0),
        },
    ]);
    let clock = ManualClock::new(10_000);
    let deadline = Deadline::after(&clock, 10);
    clock.advance_ms(20); // already expired

    let mut oracles = FakeOracleSet::default();
    oracles.insert(FakeOracle::new(MAP_A));

    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let terminals = BTreeMap::new();
    let nav_gens = default_nav_gens();
    let excluded_elevators = BTreeSet::new();
    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline,
    };

    let err = plan_request(&inputs, &req, &mut oracles).expect_err("expired deadline must E15");
    assert_eq!(err.status, 504);
    assert_eq!(err.body.error, "route_timeout");
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "integration test building terminal table and planning flight"
)]
fn u12_used_terminal_tiles_missing_emits_response_warning() {
    let data = RouteDataBuilder::new()
        .with_grid(MAP_A)
        .taxi_node(1, MAP_A, 20.0, 0.0, 0.0, 0x3)
        .taxi_node(2, MAP_A, 300.0, 0.0, 0.0, 0x3)
        .taxi_path(10, 1, 2, 100, 280.0, 0.0)
        .build();

    let mut term_oracle = FakeOracle::new(MAP_A);
    term_oracle.set_snap_override(
        20.0,
        0.0,
        SnapResult::Snapped {
            at: snapped(MAP_A, 20.0, 0.0, 0.0, 201),
            moved_yd: 0.0,
            level_guessed: false,
            alternatives: Vec::new(),
            tiles_missing: true,
        },
    );
    term_oracle.set_snap_override(
        300.0,
        0.0,
        SnapResult::Snapped {
            at: snapped(MAP_A, 300.0, 0.0, 0.0, 202),
            moved_yd: 0.0,
            level_guessed: false,
            alternatives: Vec::new(),
            tiles_missing: false,
        },
    );
    let term_cost = CostModel::for_terminals(&data.snapshot().constants, &[]).expect("term cost");
    let (table, _) =
        TerminalTable::build(&data, MAP_A, &mut term_oracle, &term_cost).expect("terminal table");
    let mut terminals = BTreeMap::new();
    terminals.insert(MAP_A, table);

    let req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: 0.0,
            y: 0.0,
            z: Some(0.0),
        },
        StopInput {
            map_id: MAP_A,
            x: 320.0,
            y: 0.0,
            z: Some(0.0),
        },
    ]);
    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost =
        CostModel::new(&profile, &options, &data.snapshot().constants, &[]).expect("cost model");

    let p0 = WorldPoint {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    };
    let t1 = WorldPoint {
        x: 20.0,
        y: 0.0,
        z: 0.0,
    };
    let t2 = WorldPoint {
        x: 300.0,
        y: 0.0,
        z: 0.0,
    };
    let p1 = WorldPoint {
        x: 320.0,
        y: 0.0,
        z: 0.0,
    };

    let mut oracle = FakeOracle::new(MAP_A);
    // Walk to taxi node 1 (100 -> 201), walk from taxi node 2 to stop 1 (202 -> 101).
    // Direct walk (100 -> 101) is much slower so fastest uses the flight!
    let mut slow_direct = walk_edge_exact(&[p0, p1], &cost);
    slow_direct.duration_s = 500.0;
    oracle.set_walk(100, 101, WalkOutcome::Found(slow_direct));
    oracle.set_walk(
        100,
        201,
        WalkOutcome::Found(walk_edge_exact(&[p0, t1], &cost)),
    );
    oracle.set_walk(
        202,
        101,
        WalkOutcome::Found(walk_edge_exact(&[t2, p1], &cost)),
    );

    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);

    let clock = ManualClock::new(0);
    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let nav_gens = default_nav_gens();
    let excluded_elevators = BTreeSet::new();
    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };

    let (resp, _) = plan_request(&inputs, &req, &mut oracles).expect("plan_request");
    assert!(
        resp.warnings
            .iter()
            .any(|w| w.code == WarningCode::TilesMissing && w.map_id == Some(MAP_A))
    );
}

#[test]
fn secondary_variant_timeout_preserves_fastest_and_leaves_legs_headroom() {
    let data = synthetic_grid_data();
    let s0 = cell_center(2, 1);
    let s1 = cell_center(2, 6);
    let mut req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: s0.0,
            y: s0.1,
            z: None,
        },
        StopInput {
            map_id: MAP_A,
            x: s1.0,
            y: s1.1,
            z: None,
        },
    ]);
    req.options.as_mut().expect("options").variants =
        Some(vec![VariantKind::Fastest, VariantKind::Safer]);

    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost =
        CostModel::new(&profile, &options, &data.snapshot().constants, &[]).expect("cost model");

    #[allow(
        clippy::cast_possible_truncation,
        reason = "synthetic coords fit in f32"
    )]
    let pt0 = WorldPoint {
        x: s0.0 as f32,
        y: s0.1 as f32,
        z: 0.0,
    };
    let mid_high = cell_center(5, 5);
    #[allow(
        clippy::cast_possible_truncation,
        reason = "synthetic coords fit in f32"
    )]
    let pt_mid = WorldPoint {
        x: mid_high.0 as f32,
        y: mid_high.1 as f32,
        z: 0.0,
    };
    #[allow(
        clippy::cast_possible_truncation,
        reason = "synthetic coords fit in f32"
    )]
    let pt1 = WorldPoint {
        x: s1.0 as f32,
        y: s1.1 as f32,
        z: 0.0,
    };

    let clock = ManualClock::new(0);
    let mut oracle = FakeOracle::new(MAP_A);
    // Fastest passes through high-level danger; safer's blocked walk advances past SAFER_MAX_MS
    // (1500 ms) while remaining well under the 8000 ms request deadline for build_legs.
    oracle.set_walk(
        100,
        101,
        WalkOutcome::Found(walk_edge_exact(&[pt0, pt_mid, pt1], &cost)),
    );
    oracle.set_walk_script(
        100,
        101,
        RegionTag::Blocked,
        WalkScript::Outcome(WalkOutcome::Absent { closest: None }),
    );
    oracle.set_clock_step_ms(clock.clone(), 1_600);

    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);

    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let terminals = BTreeMap::new();
    let nav_gens = default_nav_gens();
    let excluded_elevators = BTreeSet::new();
    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 8_000),
    };

    let (resp, _) = plan_request(&inputs, &req, &mut oracles)
        .expect("fastest must succeed when safer times out");
    assert_eq!(resp.variants.len(), 1);
    assert_eq!(resp.variants[0].kind, VariantKind::Fastest);
    assert!(!resp.variants[0].legs.is_empty());
    assert!(
        resp.unavailable
            .iter()
            .any(|u| u.kind == VariantKind::Safer && u.code == UnavailableCode::NoSaferRoute)
    );
}

#[test]
fn free_ground_and_elevator_fastest_reused_for_cheapest_and_ground_only() {
    let data = RouteDataBuilder::new().with_grid(MAP_A).build();
    let req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: 0.0,
            y: 0.0,
            z: Some(0.0),
        },
        StopInput {
            map_id: MAP_A,
            x: 50.0,
            y: 0.0,
            z: Some(10.0),
        },
    ]);
    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost =
        CostModel::new(&profile, &options, &data.snapshot().constants, &[]).expect("cost model");

    let corner = |x: f32, z: f32, area: SurfaceArea, link_id: Option<u32>| Corner {
        point: WorldPoint { x, y: 0.0, z },
        area,
        indoor: false,
        link_id,
    };
    let corners = vec![
        corner(0.0, 0.0, SurfaceArea::Ground, None),
        corner(25.0, 0.0, SurfaceArea::Elevator, Some(7)),
        corner(50.0, 10.0, SurfaceArea::Ground, None),
    ];
    let (duration_s, _) = cost.walk_duration(&corners);
    let edge = WalkEdge {
        corners,
        duration_s,
        length_yd: 51.9,
        approximate: None,
        tiles_missing: false,
    };

    let mut oracle = FakeOracle::new(MAP_A);
    oracle.set_walk(100, 101, WalkOutcome::Found(edge));
    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);

    let clock = ManualClock::new(0);
    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let terminals = BTreeMap::new();
    let nav_gens = default_nav_gens();
    let excluded_elevators = BTreeSet::new();
    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };

    let (resp, stats) = plan_request(&inputs, &req, &mut oracles).expect("plan_request");
    assert_eq!(stats.edge_evals, 1, "only fastest should evaluate the walk");
    assert_eq!(
        stats.cache_hits, 0,
        "cheapest and groundOnly must not re-search when fastest is free ground/elevator"
    );
    let fastest = resp
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Fastest)
        .expect("fastest");
    let cheapest = resp
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Cheapest)
        .expect("cheapest");
    let ground = resp
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::GroundOnly)
        .expect("groundOnly");
    assert_eq!(cheapest.same_as, Some(VariantKind::Fastest));
    assert!(cheapest.legs.is_empty());
    assert_eq!(cheapest.summary, fastest.summary);
    assert_eq!(ground.same_as, Some(VariantKind::Fastest));
    assert!(ground.legs.is_empty());
    assert_eq!(ground.summary, fastest.summary);
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "integration test verifying paid flight fastest does not short-circuit cheapest or groundOnly"
)]
fn paid_flight_fastest_still_runs_cheapest_and_ground_only() {
    let data = RouteDataBuilder::new()
        .with_grid(MAP_A)
        .taxi_node(1, MAP_A, 10.0, 0.0, 0.0, 0x3)
        .taxi_node(2, MAP_A, 300.0, 0.0, 0.0, 0x3)
        .taxi_path(10, 1, 2, 100, 290.0, 0.0)
        .build();

    let mut term_oracle = FakeOracle::new(MAP_A);
    term_oracle.set_snap_override(
        10.0,
        0.0,
        SnapResult::Snapped {
            at: snapped(MAP_A, 10.0, 0.0, 0.0, 201),
            moved_yd: 0.0,
            level_guessed: false,
            alternatives: Vec::new(),
            tiles_missing: false,
        },
    );
    term_oracle.set_snap_override(
        300.0,
        0.0,
        SnapResult::Snapped {
            at: snapped(MAP_A, 300.0, 0.0, 0.0, 202),
            moved_yd: 0.0,
            level_guessed: false,
            alternatives: Vec::new(),
            tiles_missing: false,
        },
    );
    let term_cost = CostModel::for_terminals(&data.snapshot().constants, &[]).expect("term cost");
    let (table, _) =
        TerminalTable::build(&data, MAP_A, &mut term_oracle, &term_cost).expect("terminal table");
    let mut terminals = BTreeMap::new();
    terminals.insert(MAP_A, table);

    let req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: 0.0,
            y: 0.0,
            z: Some(0.0),
        },
        StopInput {
            map_id: MAP_A,
            x: 310.0,
            y: 0.0,
            z: Some(0.0),
        },
    ]);
    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost =
        CostModel::new(&profile, &options, &data.snapshot().constants, &[]).expect("cost model");

    let p0 = WorldPoint {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    };
    let t1 = WorldPoint {
        x: 10.0,
        y: 0.0,
        z: 0.0,
    };
    let t2 = WorldPoint {
        x: 300.0,
        y: 0.0,
        z: 0.0,
    };
    let p1 = WorldPoint {
        x: 310.0,
        y: 0.0,
        z: 0.0,
    };

    let mut oracle = FakeOracle::new(MAP_A);
    let mut slow_direct = walk_edge_exact(&[p0, p1], &cost);
    slow_direct.duration_s = 500.0;
    oracle.set_walk(100, 101, WalkOutcome::Found(slow_direct));
    oracle.set_walk(
        100,
        201,
        WalkOutcome::Found(walk_edge_exact(&[p0, t1], &cost)),
    );
    oracle.set_walk(
        202,
        101,
        WalkOutcome::Found(walk_edge_exact(&[t2, p1], &cost)),
    );
    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);

    let clock = ManualClock::new(0);
    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let nav_gens = default_nav_gens();
    let excluded_elevators = BTreeSet::new();
    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };

    let (resp, _) = plan_request(&inputs, &req, &mut oracles).expect("plan_request");
    let fastest = resp
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Fastest)
        .expect("fastest");
    let cheapest = resp
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Cheapest)
        .expect("cheapest");
    let ground = resp
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::GroundOnly)
        .expect("groundOnly");
    assert_eq!(fastest.summary.fare_copper, 100);
    assert_eq!(cheapest.summary.fare_copper, 0);
    assert!(cheapest.same_as.is_none());
    assert_eq!(ground.same_as, Some(VariantKind::Cheapest));
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "integration test covering z=None roof-snap recovery and alternative metadata"
)]
fn z_none_roof_snap_recovers_using_alternative_floor() {
    let data = RouteDataBuilder::new().with_grid(MAP_A).build();
    let mut req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: 100.0,
            y: 200.0,
            z: None,
        },
        StopInput {
            map_id: MAP_A,
            x: 200.0,
            y: 200.0,
            z: Some(0.0),
        },
    ]);
    req.options = Some(RouteOptions {
        variants: Some(vec![VariantKind::Fastest, VariantKind::GroundOnly]),
        avoid_steep: Some(false),
        use_hearthstone: Some(false),
        densify_yd: Some(0.0),
    });

    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost =
        CostModel::new(&profile, &options, &data.snapshot().constants, &[]).expect("cost model");

    let roof = WorldPoint {
        x: 101.0,
        y: 200.0,
        z: 60.0,
    };
    let floor = WorldPoint {
        x: 100.0,
        y: 200.0,
        z: -50.0,
    };
    let dest = WorldPoint {
        x: 200.0,
        y: 200.0,
        z: 0.0,
    };

    let mut oracle = FakeOracle::new(MAP_A);
    // Initial z=None snap lands on the isolated roof dome with the lower walkable floor as alternative.
    oracle.set_snap_override(
        100.0,
        200.0,
        SnapResult::Snapped {
            at: snapped(MAP_A, roof.x, roof.y, roof.z, 300),
            moved_yd: 1.0,
            level_guessed: true,
            alternatives: vec![floor],
            tiles_missing: false,
        },
    );
    // Roof handle 300 is unreachable from dest 100; floor handle 301 is reachable.
    oracle.set_snap_z_override(
        100.0,
        200.0,
        -50.0,
        SnapResult::Snapped {
            at: snapped(MAP_A, floor.x, floor.y, floor.z, 301),
            moved_yd: 0.0,
            level_guessed: false,
            alternatives: Vec::new(),
            tiles_missing: false,
        },
    );
    oracle.set_walk(
        300,
        100,
        WalkOutcome::Absent {
            closest: Some(roof),
        },
    );
    oracle.set_walk(
        301,
        100,
        WalkOutcome::Found(walk_edge_exact(&[floor, dest], &cost)),
    );

    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);

    let clock = ManualClock::new(0);
    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let terminals = BTreeMap::new();
    let nav_gens = default_nav_gens();
    let excluded_elevators = BTreeSet::new();
    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };

    let (resp, _) = plan_request(&inputs, &req, &mut oracles).expect("roof snap must recover");
    assert!((resp.stops[0].snapped.z - (-50.0)).abs() < 1e-6);
    assert!(resp.stops[0].level_guessed);
    assert!(resp.stops[0].stub.is_none());
    assert!(resp.stops[0].moved_yd.abs() < 1e-6);
    assert_eq!(resp.stops[0].alternatives.len(), 1);
    assert!((resp.stops[0].alternatives[0].z - 60.0).abs() < 1e-6);
    assert!(resp.variants.iter().any(|v| v.kind == VariantKind::Fastest));
}

#[test]
#[allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    reason = "integration test using small synthetic grid coordinates to exercise displayed-precision safer demotion"
)]
fn safer_with_equal_materialized_danger_is_demoted_to_no_safer_route() {
    let data = synthetic_grid_data();
    let (hx, hy) = cell_center(0, 4);
    let mut req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: hx,
            y: hy,
            z: Some(0.0),
        },
        StopInput {
            map_id: MAP_A,
            x: hx + 100.0,
            y: hy,
            z: Some(0.0),
        },
    ]);
    req.options = Some(RouteOptions {
        variants: Some(vec![
            VariantKind::Fastest,
            VariantKind::Safer,
            VariantKind::Cheapest,
            VariantKind::GroundOnly,
        ]),
        avoid_steep: Some(false),
        use_hearthstone: Some(false),
        densify_yd: Some(0.0),
    });

    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost =
        CostModel::new(&profile, &options, &data.snapshot().constants, &[]).expect("cost model");

    let start = WorldPoint {
        x: hx as f32,
        y: hy as f32,
        z: 0.0,
    };
    let mid_fast = WorldPoint {
        x: (hx + 50.0) as f32,
        y: hy as f32,
        z: 0.0,
    };
    let mid_safe = WorldPoint {
        x: (hx + 50.0) as f32,
        y: (hy + 0.01) as f32,
        z: 0.0,
    };
    let end = WorldPoint {
        x: (hx + 100.0) as f32,
        y: hy as f32,
        z: 0.0,
    };

    let mut oracle = FakeOracle::new(MAP_A);
    // Fastest edge has raw danger ~14.29 s (rounds to 14.3 s); safer edge has raw danger ~14.26 s
    // (passes select_variants strict check, then rounds to 14.3 s after materialization so
    // demote_equal_danger_safer removes safer with no_safer_route).
    let mut fast_edge = walk_edge_exact(&[start, mid_fast, end], &cost);
    fast_edge.duration_s = 14.29;
    let mut safe_edge = walk_edge_exact(&[start, mid_safe, end], &cost);
    safe_edge.duration_s = 14.26;
    oracle.set_walk(100, 101, WalkOutcome::Found(fast_edge));
    oracle.set_walk_script(
        100,
        101,
        RegionTag::Blocked,
        WalkScript::Outcome(WalkOutcome::Found(safe_edge)),
    );

    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);

    let clock = ManualClock::new(0);
    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let terminals = BTreeMap::new();
    let nav_gens = default_nav_gens();
    let excluded_elevators = BTreeSet::new();
    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };

    let (resp, _) = plan_request(&inputs, &req, &mut oracles).expect("plan_request");
    assert!(
        resp.variants.iter().all(|v| v.kind != VariantKind::Safer),
        "safer with equal materialized danger must be removed: {:?}",
        resp.variants
    );
    assert!(
        resp.unavailable
            .iter()
            .any(|u| u.kind == VariantKind::Safer && u.code == UnavailableCode::NoSaferRoute),
        "expected safer:no_safer_route, got {:?}",
        resp.unavailable
    );
    assert!(
        resp.variants
            .iter()
            .all(|v| v.same_as != Some(VariantKind::Safer)),
        "no remaining variant may reference removed safer: {:?}",
        resp.variants
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    reason = "integration test covering whole-second safer demotion and keep rules"
)]
fn safer_whole_second_demotion_matrix() {
    let data = synthetic_grid_data();
    let (hx, hy) = cell_center(0, 4);
    let mut req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: hx,
            y: hy,
            z: Some(0.0),
        },
        StopInput {
            map_id: MAP_A,
            x: hx,
            y: hy - 100.0,
            z: Some(0.0),
        },
    ]);
    req.options = Some(RouteOptions {
        variants: Some(vec![VariantKind::Fastest, VariantKind::Safer]),
        avoid_steep: Some(false),
        use_hearthstone: Some(false),
        densify_yd: Some(0.0),
    });

    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost =
        CostModel::new(&profile, &options, &data.snapshot().constants, &[]).expect("cost model");

    // Build a polyline staying inside AREA_HIGH (rows 4..8, cols 0..16) with exact total length
    // `target_duration_s * 7.0` yd so build_legs materializes that exact danger_sec.
    let zigzag_in_high = |target_duration_s: f64, y_shift: f32| -> Vec<WorldPoint> {
        let mut remaining = target_duration_s * 7.0;
        let span = 400.0_f64;
        let y0 = hy as f32 + y_shift;
        let mut pts = vec![WorldPoint {
            x: hx as f32,
            y: y0,
            z: 0.0,
        }];
        let mut going_west = true;
        while remaining > span {
            let next_y = if going_west { y0 - span as f32 } else { y0 };
            pts.push(WorldPoint {
                x: hx as f32,
                y: next_y,
                z: 0.0,
            });
            remaining -= span;
            going_west = !going_west;
        }
        let last_y = if going_west {
            y0 - remaining as f32
        } else {
            y0 - span as f32 + remaining as f32
        };
        pts.push(WorldPoint {
            x: hx as f32,
            y: last_y,
            z: 0.0,
        });
        pts
    };

    let run_case = |fast_pts: &[WorldPoint], safe_pts: &[WorldPoint]| {
        let mut oracle = FakeOracle::new(MAP_A);
        oracle.set_walk(
            100,
            101,
            WalkOutcome::Found(walk_edge_exact(fast_pts, &cost)),
        );
        oracle.set_walk_script(
            100,
            101,
            RegionTag::Blocked,
            WalkScript::Outcome(WalkOutcome::Found(walk_edge_exact(safe_pts, &cost))),
        );
        let mut oracles = FakeOracleSet::default();
        oracles.insert(oracle);
        let clock = ManualClock::new(0);
        let edge_cache = EdgeCache::new();
        let masks = MaskCache::new();
        let terminals = BTreeMap::new();
        let nav_gens = default_nav_gens();
        let excluded_elevators = BTreeSet::new();
        let inputs = PlanInputs {
            route: &data,
            terminals: &terminals,
            usable_links: &[],
            nav_generations: &nav_gens,
            maps_with_excluded_elevators: &excluded_elevators,
            edge_cache: &edge_cache,
            masks: &masks,
            clock: &clock,
            deadline: Deadline::after(&clock, 5_000),
        };
        plan_request(&inputs, &req, &mut oracles)
            .expect("plan_request")
            .0
    };

    // 1. 182.8 s vs 183.2 s both round to 183 s -> demoted to no_safer_route.
    let resp_jitter = run_case(&zigzag_in_high(183.2, 0.0), &zigzag_in_high(182.8, -1.0));
    assert!(
        resp_jitter
            .variants
            .iter()
            .all(|v| v.kind != VariantKind::Safer)
    );
    assert!(
        resp_jitter
            .unavailable
            .iter()
            .any(|u| u.kind == VariantKind::Safer && u.code == UnavailableCode::NoSaferRoute)
    );

    // 2. 182.0 s vs 183.0 s differs by a whole second -> kept.
    let resp_whole = run_case(&zigzag_in_high(183.0, 0.0), &zigzag_in_high(182.0, -1.0));
    let fast_whole = resp_whole
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Fastest)
        .expect("fastest");
    let safe_whole = resp_whole
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Safer)
        .unwrap_or_else(|| {
            panic!(
                "safer with 182s vs 183s must be kept; variants={:?} unavailable={:?}",
                resp_whole
                    .variants
                    .iter()
                    .map(|v| (v.kind, v.summary.danger_sec, v.summary.danger_stops))
                    .collect::<Vec<_>>(),
                resp_whole.unavailable
            )
        });
    assert!((fast_whole.summary.danger_sec - 183.0).abs() < 0.1);
    assert!((safe_whole.summary.danger_sec - 182.0).abs() < 0.1);
    assert!(
        resp_whole
            .unavailable
            .iter()
            .all(|u| u.kind != VariantKind::Safer)
    );

    // 3. 0.0 s vs 0.4 s rounds to 0 s on both, but zero danger keeps safer.
    let (sx, sy) = cell_center(0, 1);
    let mut zero_req = req.clone();
    zero_req.stops = vec![
        StopInput {
            map_id: MAP_A,
            x: hx,
            y: hy,
            z: Some(0.0),
        },
        StopInput {
            map_id: MAP_A,
            x: hx,
            y: hy - 2.8,
            z: Some(0.0),
        },
    ];
    let z_start = WorldPoint {
        x: hx as f32,
        y: hy as f32,
        z: 0.0,
    };
    let z_end_fast = WorldPoint {
        x: hx as f32,
        y: (hy - 2.8) as f32,
        z: 0.0,
    };
    let z_safe_a = WorldPoint {
        x: sx as f32,
        y: sy as f32,
        z: 0.0,
    };
    let z_safe_b = WorldPoint {
        x: (sx + 2.8) as f32,
        y: sy as f32,
        z: 0.0,
    };
    let mut z_oracle = FakeOracle::new(MAP_A);
    z_oracle.set_walk(
        100,
        101,
        WalkOutcome::Found(walk_edge_exact(&[z_start, z_end_fast], &cost)),
    );
    z_oracle.set_walk_script(
        100,
        101,
        RegionTag::Blocked,
        WalkScript::Outcome(WalkOutcome::Found(walk_edge_exact(
            &[z_safe_a, z_safe_b],
            &cost,
        ))),
    );
    let mut z_oracles = FakeOracleSet::default();
    z_oracles.insert(z_oracle);
    let z_clock = ManualClock::new(0);
    let z_cache = EdgeCache::new();
    let z_masks = MaskCache::new();
    let z_terms = BTreeMap::new();
    let z_gens = default_nav_gens();
    let z_excl = BTreeSet::new();
    let z_inputs = PlanInputs {
        route: &data,
        terminals: &z_terms,
        usable_links: &[],
        nav_generations: &z_gens,
        maps_with_excluded_elevators: &z_excl,
        edge_cache: &z_cache,
        masks: &z_masks,
        clock: &z_clock,
        deadline: Deadline::after(&z_clock, 5_000),
    };
    let (resp_zero, _) = plan_request(&z_inputs, &zero_req, &mut z_oracles).expect("zero case");
    let z_fast_d = resp_zero
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Fastest)
        .expect("fastest")
        .summary
        .danger_sec;
    let z_safe_d = resp_zero
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Safer)
        .expect("safer with 0.0s vs 0.4s must be kept")
        .summary
        .danger_sec;
    assert!((z_fast_d - 0.4).abs() < 0.05, "got {z_fast_d}");
    assert!(z_safe_d == 0.0, "got {z_safe_d}");
    assert!(
        resp_zero
            .unavailable
            .iter()
            .all(|u| u.kind != VariantKind::Safer)
    );

    // 4. Same rounded danger_sec (~183 s) with fewer danger_stops on safer -> kept.
    let usable = [UsableLink {
        link_id: 1,
        time_s: 1.0,
        is_estimated: false,
    }];
    let lift_cost = CostModel::new(&profile, &options, &data.snapshot().constants, &usable)
        .expect("lift cost model");
    let fast_walk_pts = zigzag_in_high(183.2, 0.0);
    let mut fast_corners: Vec<Corner> = fast_walk_pts
        .iter()
        .map(|&point| Corner {
            point,
            area: SurfaceArea::Ground,
            indoor: false,
            link_id: None,
        })
        .collect();
    let lift_from = *fast_walk_pts.last().expect("last");
    let lift_to = WorldPoint {
        x: lift_from.x,
        y: lift_from.y,
        z: 20.0,
    };
    fast_corners.push(Corner {
        point: lift_from,
        area: SurfaceArea::Elevator,
        indoor: false,
        link_id: Some(1),
    });
    fast_corners.push(Corner {
        point: lift_to,
        area: SurfaceArea::Ground,
        indoor: false,
        link_id: None,
    });
    let (lift_dur, _) = lift_cost.walk_duration(&fast_corners);
    let fast_len: f64 = fast_corners
        .windows(2)
        .map(|p| {
            let dx = f64::from(p[1].point.x) - f64::from(p[0].point.x);
            let dy = f64::from(p[1].point.y) - f64::from(p[0].point.y);
            let dz = f64::from(p[1].point.z) - f64::from(p[0].point.z);
            (dx * dx + dy * dy + dz * dz).sqrt()
        })
        .sum();
    let fast_with_lift = WalkEdge {
        corners: fast_corners,
        duration_s: lift_dur,
        length_yd: fast_len,
        approximate: None,
        tiles_missing: false,
    };
    let mut s_oracle = FakeOracle::new(MAP_A);
    s_oracle.set_walk(100, 101, WalkOutcome::Found(fast_with_lift));
    s_oracle.set_walk_script(
        100,
        101,
        RegionTag::Blocked,
        WalkScript::Outcome(WalkOutcome::Found(walk_edge_exact(
            &zigzag_in_high(182.8, -1.0),
            &lift_cost,
        ))),
    );
    let mut s_oracles = FakeOracleSet::default();
    s_oracles.insert(s_oracle);
    let s_clock = ManualClock::new(0);
    let s_cache = EdgeCache::new();
    let s_masks = MaskCache::new();
    let s_terms = BTreeMap::new();
    let s_gens = default_nav_gens();
    let s_excl = BTreeSet::new();
    let s_inputs = PlanInputs {
        route: &data,
        terminals: &s_terms,
        usable_links: &usable,
        nav_generations: &s_gens,
        maps_with_excluded_elevators: &s_excl,
        edge_cache: &s_cache,
        masks: &s_masks,
        clock: &s_clock,
        deadline: Deadline::after(&s_clock, 5_000),
    };
    let (resp_stops, _) = plan_request(&s_inputs, &req, &mut s_oracles).expect("stops case");
    let fastest_stops = resp_stops
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Fastest)
        .expect("fastest")
        .summary
        .danger_stops;
    let safer_stops = resp_stops
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Safer)
        .expect("safer with fewer danger_stops must be kept")
        .summary
        .danger_stops;
    assert_eq!(fastest_stops, 2);
    assert_eq!(safer_stops, 0);
}

#[test]
fn plan_request_with_stats_preserves_telemetry_on_unreachable_error() {
    let data = RouteDataBuilder::new().with_grid(MAP_A).build();
    let req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: 0.0,
            y: 0.0,
            z: Some(0.0),
        },
        StopInput {
            map_id: MAP_A,
            x: 100.0,
            y: 0.0,
            z: Some(0.0),
        },
    ]);
    let clock = ManualClock::new(100);
    let mut oracle = FakeOracle::new(MAP_A);
    oracle.set_clock_step_ms(clock.clone(), 3);
    oracle.set_walk(100, 101, WalkOutcome::Absent { closest: None });
    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);
    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let terminals = BTreeMap::new();
    let nav_gens = default_nav_gens();
    let excluded_elevators = BTreeSet::new();
    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };

    let boxed = plan_request_with_stats(&inputs, &req, &mut oracles)
        .expect_err("unreachable route must return Err");
    let (err, stats) = *boxed;
    assert_eq!(err.status, 422);
    assert_eq!(stats.edge_evals, 1);
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "integration test covering dual-stop z=None recovery and unrecoverable error fallback"
)]
fn z_none_pair_recovery_tries_both_endpoints_and_keeps_error_when_all_fail() {
    let data = RouteDataBuilder::new().with_grid(MAP_A).build();
    let mut req = base_request(vec![
        StopInput {
            map_id: MAP_A,
            x: 100.0,
            y: 200.0,
            z: None,
        },
        StopInput {
            map_id: MAP_A,
            x: 200.0,
            y: 200.0,
            z: None,
        },
    ]);
    req.options = Some(RouteOptions {
        variants: Some(vec![VariantKind::Fastest]),
        avoid_steep: Some(false),
        use_hearthstone: Some(false),
        densify_yd: Some(0.0),
    });

    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost =
        CostModel::new(&profile, &options, &data.snapshot().constants, &[]).expect("cost model");

    let a_hi = WorldPoint {
        x: 100.0,
        y: 200.0,
        z: 60.0,
    };
    let a_lo = WorldPoint {
        x: 100.0,
        y: 200.0,
        z: -50.0,
    };
    let b_hi = WorldPoint {
        x: 200.0,
        y: 200.0,
        z: 60.0,
    };
    let b_lo = WorldPoint {
        x: 200.0,
        y: 200.0,
        z: -50.0,
    };

    let make_oracle = |connect_pair: bool| {
        let mut oracle = FakeOracle::new(MAP_A);
        oracle.set_snap_override(
            100.0,
            200.0,
            SnapResult::Snapped {
                at: snapped(MAP_A, a_hi.x, a_hi.y, a_hi.z, 400),
                moved_yd: 0.0,
                level_guessed: true,
                alternatives: vec![a_lo],
                tiles_missing: false,
            },
        );
        oracle.set_snap_z_override(
            100.0,
            200.0,
            -50.0,
            SnapResult::Snapped {
                at: snapped(MAP_A, a_lo.x, a_lo.y, a_lo.z, 401),
                moved_yd: 0.0,
                level_guessed: false,
                alternatives: Vec::new(),
                tiles_missing: true,
            },
        );
        oracle.set_snap_override(
            200.0,
            200.0,
            SnapResult::Snapped {
                at: snapped(MAP_A, b_hi.x, b_hi.y, b_hi.z, 410),
                moved_yd: 0.0,
                level_guessed: true,
                alternatives: vec![b_lo],
                tiles_missing: false,
            },
        );
        oracle.set_snap_z_override(
            200.0,
            200.0,
            -50.0,
            SnapResult::Snapped {
                at: snapped(MAP_A, b_lo.x, b_lo.y, b_lo.z, 411),
                moved_yd: 0.0,
                level_guessed: false,
                alternatives: Vec::new(),
                tiles_missing: false,
            },
        );
        if connect_pair {
            oracle.set_walk(
                401,
                411,
                WalkOutcome::Found(walk_edge_exact(&[a_lo, b_lo], &cost)),
            );
        }
        oracle
    };

    let clock = ManualClock::new(0);
    let edge_cache = EdgeCache::new();
    let masks = MaskCache::new();
    let terminals = BTreeMap::new();
    let nav_gens = default_nav_gens();
    let excluded_elevators = BTreeSet::new();
    let inputs = PlanInputs {
        route: &data,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded_elevators,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };

    let mut oracles_ok = FakeOracleSet::default();
    oracles_ok.insert(make_oracle(true));
    let (resp, _) = plan_request(&inputs, &req, &mut oracles_ok).expect("pair recovery succeeds");
    assert!((resp.stops[0].snapped.z - (-50.0)).abs() < 1e-6);
    assert!((resp.stops[1].snapped.z - (-50.0)).abs() < 1e-6);
    assert!(
        resp.warnings
            .iter()
            .any(|w| w.code == WarningCode::TilesMissing && w.map_id == Some(MAP_A))
    );

    let mut oracles_fail = FakeOracleSet::default();
    oracles_fail.insert(make_oracle(false));
    let boxed = plan_request_with_stats(&inputs, &req, &mut oracles_fail)
        .expect_err("all pairs unreachable must return 422");
    let (err, stats) = *boxed;
    assert_eq!(err.status, 422);
    assert!(stats.edge_evals >= 4);
}
