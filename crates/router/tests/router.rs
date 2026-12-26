//! Unit and integration tests for the [`Router`] facade: U17 (elevator join), U18 (health states
//! and HTTP status codes), U19 (oracle counter and timing parity), pre-plan error codes (E10, E12,
//! E13, E16), `Send + Sync` check, and concurrent generation swap during an in-flight request.

mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;

use navmesh::{AdtKey, Generation, NavWorld, OffMeshLink, PreparedAdt, WorldPoint};
use routedata::curated::{Elevator, Names, elevator_geometry_hash};
use routedata::snapshot::ElevatorRecord;
use router::api::{
    ErrorCode, HealthStatus, HearthstoneInput, HubFaction, MapStatus, MovementModeInput, Residency,
    RouteDataStatus, RouteOptions, RouterProfile, RouterRouteRequestV1, StopInput, WarningCode,
};
use router::clock::Deadline;
use router::cost::CostModel;
use router::model::{LegMode, ResolvedOptions, ResolvedProfile, VariantKind};
use router::navoracle::NavOracles;
use router::plan::{PlanInputs, plan_request};
use router::router::Router;
use router::tilecache::{AdtFile, AdtLoader, LoadError, RouterConfig, TileCache};
use serde_json::json;

use support::world::{BuiltWorld, SyntheticScene, build_world, flat_floor_2x2};
use support::{ManualClock, RouteDataBuilder};

/// Map-aware in-memory [`AdtLoader`] for tests that stage multiple maps sharing ADT keys.
struct MultiMapLoader {
    maps: BTreeMap<u32, BTreeMap<AdtKey, Vec<u8>>>,
}

impl AdtLoader for MultiMapLoader {
    fn load(
        &self,
        world: &NavWorld,
        adts: &[AdtFile],
    ) -> Vec<(AdtKey, Result<PreparedAdt, LoadError>)> {
        let map_id = world.map_id();
        adts.iter()
            .map(|f| {
                let Some(bytes) = self.maps.get(&map_id).and_then(|m| m.get(&f.adt)) else {
                    return (f.adt, Err(LoadError::Read("NotFound".to_owned())));
                };
                let res = world
                    .prepare(f.adt, bytes.clone())
                    .map_err(LoadError::Prepare);
                (f.adt, res)
            })
            .collect()
    }
}

/// Builds a small 1-ADT world with two disconnected floors (z = 0 and z = 8) joined only by
/// elevator link 42.
fn elevator_only_world() -> &'static BuiltWorld {
    static WORLD: OnceLock<BuiltWorld> = OnceLock::new();
    WORLD.get_or_init(|| {
        let mut scene = SyntheticScene::new();
        scene.floor(-300.0, -300.0, -100.0, -100.0, 0.0);
        scene.floor(-300.0, -300.0, -100.0, -100.0, 8.0);
        scene.link(OffMeshLink {
            link_id: 42,
            a: WorldPoint {
                x: -200.0,
                y: -200.0,
                z: 0.0,
            },
            b: WorldPoint {
                x: -200.0,
                y: -200.0,
                z: 8.0,
            },
            radius_yd: 3.0,
            bidirectional: true,
        });
        build_world(1, Generation(1), &[AdtKey { ax: 32, ay: 32 }], &scene)
    })
}

/// Builds a cached 2x2 flat world for map 1, generation 1.
fn flat_world_gen1() -> &'static BuiltWorld {
    static WORLD: OnceLock<BuiltWorld> = OnceLock::new();
    WORLD.get_or_init(|| flat_floor_2x2(1, Generation(1)))
}

/// Builds a cached 2x2 flat world for map 1, generation 2.
fn flat_world_gen2() -> &'static BuiltWorld {
    static WORLD: OnceLock<BuiltWorld> = OnceLock::new();
    WORLD.get_or_init(|| flat_floor_2x2(1, Generation(2)))
}

/// Builds a cached 2x2 flat world for map 2, generation 1.
fn flat_world_map2() -> &'static BuiltWorld {
    static WORLD: OnceLock<BuiltWorld> = OnceLock::new();
    WORLD.get_or_init(|| flat_floor_2x2(2, Generation(1)))
}

/// Builds an [`ElevatorRecord`] and its canonical `geometry_hash` from `elevator_geometry_hash`.
fn make_elevator_record(
    link_id: u32,
    map_id: u32,
    bottom: [f64; 3],
    top: [f64; 3],
    wait_s: f64,
    ride_s: f64,
    is_estimated: bool,
) -> (ElevatorRecord, String) {
    let curated = Elevator {
        link_id,
        key: format!("lift-{link_id}"),
        names: Names {
            en: format!("Lift {link_id}"),
            es: format!("Ascensor {link_id}"),
        },
        map_id,
        bottom,
        top,
        radius_yd: 3.0,
        bidirectional: true,
        ride_s: routedata::curated::Estimated {
            value: ride_s,
            is_estimated,
        },
        wait_s: routedata::curated::Estimated {
            value: wait_s,
            is_estimated,
        },
        ends_source: routedata::curated::EndsSource::Estimate,
    };
    let hash = elevator_geometry_hash(&curated);
    let record = ElevatorRecord {
        link_id,
        key: curated.key,
        geometry_hash: hash.clone(),
        names: curated.names,
        map_id,
        bottom,
        top,
        radius_yd: 3.0,
        bidirectional: true,
        ride_s,
        ride_is_estimated: is_estimated,
        wait_s,
        wait_is_estimated: is_estimated,
    };
    (record, hash)
}

/// Builds a minimal valid route request between `stops`.
fn make_request(stops: Vec<StopInput>, variants: Option<Vec<VariantKind>>) -> RouterRouteRequestV1 {
    RouterRouteRequestV1 {
        version: 1,
        request_id: "req-test-1".to_owned(),
        stops,
        options: Some(RouteOptions {
            variants,
            avoid_steep: Some(false),
            use_hearthstone: Some(false),
            densify_yd: Some(0.0),
        }),
        profile: RouterProfile {
            faction: HubFaction::Alliance,
            level: 60,
            movement_mode: MovementModeInput::Walk,
            speed_bonus_pct: 0,
            locked_taxi_node_ids: Vec::new(),
            hearthstone: HearthstoneInput {
                enabled: false,
                npc_id: None,
                bind: None,
            },
            enemy_hub_warnings: false,
        },
    }
}

#[test]
fn router_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Router>();
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "U17 exercises all five elevator-join states and cross-map isolation in one scenario"
)]
fn u17_elevator_join_and_per_map_isolation() {
    let world = elevator_only_world();
    let clock = Arc::new(ManualClock::new(1_000));
    let (rec, hash) = make_elevator_record(
        42,
        1,
        [-200.0, -200.0, 0.0],
        [-200.0, -200.0, 8.0],
        6.0,
        4.0,
        true,
    );

    // 1. Equal hash: usable, 0 stale, 0 unbaked; route uses the elevator leg.
    let router = Router::new(
        RouterConfig {
            tile_budget_bytes: 64 * 1024 * 1024,
        },
        Arc::new(world.loader()),
        clock.clone(),
    );
    router.scan_complete(world.total_file_bytes());
    let stage = router
        .stage_map(world.to_generation_with_links(vec![(42, hash.clone())]))
        .expect("stage map");
    assert!(stage.elevators_stale.is_empty());
    assert!(stage.elevators_unbaked.is_empty());

    let rd = RouteDataBuilder::new()
        .generation("0000000000000001")
        .elevator_record(rec.clone())
        .with_grid(1)
        .build();
    let rd_report = router.install_route_data(rd);
    assert!(rd_report.elevators_stale.is_empty());
    assert!(rd_report.elevators_unbaked.is_empty());

    let (code, health) = router.health();
    assert_eq!(code, 200);
    assert_eq!(health.elevators_stale, 0);
    assert_eq!(health.elevators_unbaked, 0);

    let req = make_request(
        vec![
            StopInput {
                map_id: 1,
                x: -220.0,
                y: -200.0,
                z: Some(0.0),
            },
            StopInput {
                map_id: 1,
                x: -180.0,
                y: -200.0,
                z: Some(8.0),
            },
        ],
        Some(vec![VariantKind::Fastest]),
    );
    let (resp, _stats) = router.plan(&req).expect("route via usable elevator");
    let fastest = resp
        .variants
        .iter()
        .find(|v| v.kind == VariantKind::Fastest)
        .expect("fastest variant");
    let elev_leg = fastest
        .legs
        .iter()
        .find(|l| l.mode == LegMode::Elevator)
        .expect("elevator leg");
    assert!((elev_leg.duration_sec - 10.0).abs() < 0.15);
    assert!(elev_leg.is_estimated);
    assert!(
        !resp
            .warnings
            .iter()
            .any(|w| w.code == WarningCode::TransportDataMissing)
    );

    // 2. Different hash in snapshot -> stale, excluded from link_time_s, route unreachable.
    let mut bad_rec = rec.clone();
    bad_rec.geometry_hash = "ffffffffffffffff".to_owned();
    let rd_bad = RouteDataBuilder::new()
        .generation("0000000000000002")
        .elevator_record(bad_rec)
        .with_grid(1)
        .build();
    let report_bad = router.install_route_data(rd_bad);
    assert_eq!(report_bad.elevators_stale, vec![(1, 42)]);
    assert!(report_bad.elevators_unbaked.is_empty());
    let (_, h_bad) = router.health();
    assert_eq!(h_bad.elevators_stale, 1);
    assert_eq!(h_bad.elevators_unbaked, 0);
    let err = router
        .plan(&req)
        .expect_err("stale link must not be traversed");
    assert_eq!(err.body.error, ErrorCode::Unreachable.as_str());

    // 3. Absent from snapshot -> stale, excluded.
    let rd_empty = RouteDataBuilder::new()
        .generation("0000000000000003")
        .with_grid(1)
        .build();
    let report_empty = router.install_route_data(rd_empty);
    assert_eq!(report_empty.elevators_stale, vec![(1, 42)]);
    assert!(report_empty.elevators_unbaked.is_empty());
    let err_absent = router
        .plan(&req)
        .expect_err("absent link must not be traversed");
    assert_eq!(err_absent.body.error, ErrorCode::Unreachable.as_str());

    // 4. In snapshot only (nav index lists no links) -> unbaked, transport_data_missing warning on
    //    same-floor route.
    let stage_unbaked = router
        .stage_map(world.to_generation_with_links(Vec::new()))
        .expect("re-stage without links");
    assert!(stage_unbaked.elevators_stale.is_empty());
    let report_unbaked = router.install_route_data(
        RouteDataBuilder::new()
            .generation("0000000000000004")
            .elevator_record(rec.clone())
            .with_grid(1)
            .build(),
    );
    assert!(report_unbaked.elevators_stale.is_empty());
    assert_eq!(report_unbaked.elevators_unbaked, vec![(1, 42)]);
    let (_, h_unbaked) = router.health();
    assert_eq!(h_unbaked.elevators_stale, 0);
    assert_eq!(h_unbaked.elevators_unbaked, 1);

    let flat_req = make_request(
        vec![
            StopInput {
                map_id: 1,
                x: -220.0,
                y: -200.0,
                z: Some(0.0),
            },
            StopInput {
                map_id: 1,
                x: -180.0,
                y: -200.0,
                z: Some(0.0),
            },
        ],
        Some(vec![VariantKind::Fastest]),
    );
    let (flat_resp, _) = router.plan(&flat_req).expect("same-floor route");
    assert!(
        flat_resp
            .warnings
            .iter()
            .any(|w| w.code == WarningCode::TransportDataMissing && w.map_id == Some(1))
    );

    // 5. Per-map isolation: nav link 42 on map 1, snapshot record 42 on map 2 -> never matched!
    let map2 = flat_world_map2();
    let multi_loader = Arc::new(MultiMapLoader {
        maps: BTreeMap::from([(1, world.wnav_bytes.clone()), (2, map2.wnav_bytes.clone())]),
    });
    let router_iso = Router::new(
        RouterConfig {
            tile_budget_bytes: 64 * 1024 * 1024,
        },
        multi_loader,
        clock,
    );
    router_iso.scan_complete(world.total_file_bytes() + map2.total_file_bytes());
    router_iso
        .stage_map(world.to_generation_with_links(vec![(42, hash.clone())]))
        .expect("stage map 1");
    router_iso
        .stage_map(map2.to_generation_with_links(Vec::new()))
        .expect("stage map 2");
    let (rec_map2, _) = make_elevator_record(
        42,
        2,
        [-200.0, -200.0, 0.0],
        [-200.0, -200.0, 8.0],
        6.0,
        4.0,
        false,
    );
    // Keep same hash string as map 1's nav link to prove map_id prevents cross-map join.
    let mut rec_map2_same_hash = rec_map2;
    rec_map2_same_hash.geometry_hash = hash;
    let rep_iso = router_iso.install_route_data(
        RouteDataBuilder::new()
            .generation("0000000000000005")
            .elevator_record(rec_map2_same_hash)
            .with_grid(1)
            .with_grid(2)
            .build(),
    );
    assert_eq!(rep_iso.elevators_stale, vec![(1, 42)]);
    assert_eq!(rep_iso.elevators_unbaked, vec![(2, 42)]);
    let (_, h_iso) = router_iso.health();
    assert_eq!(h_iso.elevators_stale, 1);
    assert_eq!(h_iso.elevators_unbaked, 1);
    assert_eq!(
        router_iso
            .plan(&req)
            .expect_err("cross-map record must not unlock map 1 link")
            .body
            .error,
        ErrorCode::Unreachable.as_str()
    );
}

#[test]
fn u18_health_states_and_http_codes() {
    let world = flat_world_gen1();
    let clock = Arc::new(ManualClock::new(0));
    let router = Router::new(
        RouterConfig {
            tile_budget_bytes: 64 * 1024 * 1024,
        },
        Arc::new(world.loader()),
        clock,
    );

    // Initial state: starting, HTTP 503.
    let (http, h) = router.health();
    assert_eq!(http, 503);
    assert_eq!(h.version, 1);
    assert_eq!(h.status, HealthStatus::Starting);
    assert_eq!(h.route_data.status, RouteDataStatus::Missing);
    assert_eq!(h.route_data.generation, None);
    assert_eq!(h.route_data.build, None);

    // Nav scan complete only -> still starting, 503.
    let res = router.scan_complete(world.total_file_bytes());
    assert_eq!(res, Residency::AllResident);
    let (http, h) = router.health();
    assert_eq!(http, 503);
    assert_eq!(h.status, HealthStatus::Starting);

    // Route data missing -> degraded, 503.
    router.set_route_data_status(RouteDataStatus::Missing);
    let (http, h) = router.health();
    assert_eq!(http, 503);
    assert_eq!(h.status, HealthStatus::Degraded);
    assert_eq!(h.route_data.status, RouteDataStatus::Missing);

    // Route data invalid -> degraded, 503.
    router.set_route_data_status(RouteDataStatus::Invalid);
    let (http, h) = router.health();
    assert_eq!(http, 503);
    assert_eq!(h.status, HealthStatus::Degraded);
    assert_eq!(h.route_data.status, RouteDataStatus::Invalid);

    // Install route data -> routeData ok; set_route_data_status(Invalid) is ignored while loaded.
    let rd = RouteDataBuilder::new()
        .generation("0123456789abcdef")
        .with_grid(1)
        .build();
    router.install_route_data(rd);
    router.set_route_data_status(RouteDataStatus::Invalid);
    let (http, h) = router.health();
    assert_eq!(http, 200);
    assert_eq!(h.status, HealthStatus::Degraded); // maps empty
    assert_eq!(h.route_data.status, RouteDataStatus::Ok);
    assert_eq!(h.route_data.generation.as_deref(), Some("0123456789abcdef"));
    assert_eq!(h.route_data.build.as_deref(), Some("1.14.0"));

    // Map starting -> top-level starting, 503.
    router.set_map_status(1, MapStatus::Starting);
    let (http, h) = router.health();
    assert_eq!(http, 503);
    assert_eq!(h.status, HealthStatus::Starting);
    assert_eq!(h.maps[0].status, MapStatus::Starting);
    assert_eq!(h.maps[0].generation, None);

    // Map index_invalid (no older world) -> degraded, 503.
    router.set_map_status(1, MapStatus::IndexInvalid);
    let (http, h) = router.health();
    assert_eq!(http, 503);
    assert_eq!(h.status, HealthStatus::Degraded);
    assert_eq!(h.maps[0].status, MapStatus::IndexInvalid);

    // Stage map 1 -> ok, 200.
    router
        .stage_map(world.to_generation())
        .expect("stage map 1");
    let (http, h) = router.health();
    assert_eq!(http, 200);
    assert_eq!(h.status, HealthStatus::Ok);
    assert_eq!(h.maps.len(), 1);
    assert_eq!(h.maps[0].map_id, 1);
    assert_eq!(h.maps[0].status, MapStatus::Ok);
    assert_eq!(h.maps[0].generation, Some(Generation(1).to_hex()));
    assert_eq!(h.maps[0].adts_known, 4);
    assert_eq!(h.maps[0].adts_resident, 4);
    assert!(h.maps[0].resident_bytes > 0);
    assert_eq!(h.maps[0].residency, Residency::AllResident);

    // IndexInvalid on a map with an existing world keeps it Ok on the old world (200).
    router.set_map_status(1, MapStatus::IndexInvalid);
    let (http, h) = router.health();
    assert_eq!(http, 200);
    assert_eq!(h.status, HealthStatus::Ok);
    assert_eq!(h.maps[0].status, MapStatus::Ok);

    // Add map 2 as index_missing -> degraded, 200 (index_missing has no index.json).
    router.set_map_status(2, MapStatus::IndexMissing);
    let (http, h) = router.health();
    assert_eq!(http, 200);
    assert_eq!(h.status, HealthStatus::Degraded);
    assert_eq!(h.maps.len(), 2);
    assert_eq!(h.maps[1].map_id, 2);
    assert_eq!(h.maps[1].status, MapStatus::IndexMissing);
    assert_eq!(h.maps[1].generation, None);

    // SettingsMismatch on map 1 drops its old world -> degraded, 200.
    router.set_map_status(1, MapStatus::SettingsMismatch);
    let (http, h) = router.health();
    assert_eq!(http, 200);
    assert_eq!(h.status, HealthStatus::Degraded);
    assert_eq!(h.maps[0].status, MapStatus::SettingsMismatch);
    assert_eq!(h.maps[0].generation, None);
    assert_eq!(h.maps[0].adts_resident, 0);
}

#[test]
fn u19_oracle_counters_and_timing_parity() {
    let world = flat_world_gen1();
    let clock = Arc::new(ManualClock::new(10_000));
    // Force lazy residency (scan_complete reports total bytes above budget / 2) while leaving
    // plenty of budget for all 4 ADTs to pin during the diagonal route.
    let lazy_budget = 8 * 1024 * 1024;
    let router = Router::new(
        RouterConfig {
            tile_budget_bytes: lazy_budget,
        },
        Arc::new(world.loader()),
        clock.clone(),
    );
    let res = router.scan_complete(lazy_budget.saturating_mul(4));
    assert_eq!(res, Residency::Lazy);
    router.stage_map(world.to_generation()).expect("stage");
    let rd = RouteDataBuilder::new()
        .generation("0000000000000019")
        .with_grid(1)
        .build();
    router.install_route_data(rd);

    // Cross from ADT (32, 32) to ADT (33, 33) so multiple ADTs load lazily.
    let req = make_request(
        vec![
            StopInput {
                map_id: 1,
                x: -100.0,
                y: -100.0,
                z: Some(0.0),
            },
            StopInput {
                map_id: 1,
                x: -800.0,
                y: -800.0,
                z: Some(0.0),
            },
        ],
        Some(vec![VariantKind::Fastest]),
    );
    let (resp, stats) = router.plan(&req).expect("plan");

    // Run the exact same plan directly against a fresh TileCache + NavOracles to verify parity.
    let direct_cache = TileCache::new(
        RouterConfig {
            tile_budget_bytes: lazy_budget,
        },
        Arc::new(world.loader()),
    );
    direct_cache.set_residency(lazy_budget.saturating_mul(4));
    let (slot, _) = direct_cache
        .build_slot(world.to_generation())
        .expect("build slot");
    direct_cache.swap(slot);
    let rd2 = RouteDataBuilder::new()
        .generation("0000000000000019")
        .with_grid(1)
        .build();
    let profile = ResolvedProfile::from_request(&req);
    let options = ResolvedOptions::from_request(&req);
    let cost = CostModel::new(&profile, &options, &rd2.snapshot().constants, &[]).expect("cost");
    let deadline = Deadline::after(clock.as_ref(), 1_500);
    let mut direct_oracles = NavOracles::new(&direct_cache, &cost, clock.as_ref(), deadline);
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(1, Generation(1));
    let edge_cache = router::edgecache::EdgeCache::new();
    let masks = router::danger::MaskCache::new();
    let terminals = BTreeMap::new();
    let excluded = std::collections::BTreeSet::new();
    let inputs = PlanInputs {
        route: &rd2,
        terminals: &terminals,
        usable_links: &[],
        nav_generations: &nav_gens,
        maps_with_excluded_elevators: &excluded,
        edge_cache: &edge_cache,
        masks: &masks,
        clock: clock.as_ref(),
        deadline,
    };
    let (_direct_resp, direct_stats) =
        plan_request(&inputs, &req, &mut direct_oracles).expect("direct plan");
    let oracle_stats = direct_oracles.stats();

    assert!(stats.adts_loaded > 0);
    assert!(stats.edge_evals > 0);
    assert!(stats.queries_created > 0);
    assert_eq!(stats.searches_escalated, oracle_stats.searches_escalated);
    assert_eq!(stats.chained_fallbacks, oracle_stats.chained_fallbacks);
    assert_eq!(stats.adts_loaded, oracle_stats.adts_loaded);
    assert_eq!(stats.adts_evicted, oracle_stats.adts_evicted);
    assert_eq!(stats.snap_truncations, oracle_stats.snap_truncations);
    assert_eq!(stats.queries_created, oracle_stats.queries_created);
    assert_eq!(resp.timing.adts_loaded, stats.adts_loaded);
    assert_eq!(resp.timing.edge_evals, stats.edge_evals);
    assert_eq!(stats.edge_evals, direct_stats.edge_evals);
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "verifies E16, E10, E12 and E13 in stop-index order sequentially"
)]
fn plan_errors_e16_e10_e12_e13_in_stop_order() {
    let world = flat_world_gen1();
    let clock = Arc::new(ManualClock::new(0));
    let router = Router::new(
        RouterConfig {
            tile_budget_bytes: 64 * 1024 * 1024,
        },
        Arc::new(world.loader()),
        clock,
    );
    router.scan_complete(world.total_file_bytes());
    router.stage_map(world.to_generation()).expect("stage");

    // E16 before any route data, ground-only included.
    let ground_req = make_request(
        vec![
            StopInput {
                map_id: 1,
                x: -100.0,
                y: -100.0,
                z: Some(0.0),
            },
            StopInput {
                map_id: 1,
                x: -200.0,
                y: -200.0,
                z: Some(0.0),
            },
        ],
        Some(vec![VariantKind::GroundOnly]),
    );
    let e16 = router.plan(&ground_req).expect_err("E16 expected");
    assert_eq!(e16.status, 503);
    assert_eq!(e16.body.error, ErrorCode::RouteDataUnavailable.as_str());

    // Install route data; configure map statuses for E10, E12, E13.
    router.install_route_data(RouteDataBuilder::new().with_grid(1).build());
    router.set_map_status(10, MapStatus::IndexMissing);
    router.set_map_status(12, MapStatus::IndexInvalid);
    router.set_map_status(13, MapStatus::SettingsMismatch);

    // Stop 0 ok (map 1), stop 1 E10 (unlisted map 99) -> E10 with stopIndex 1.
    let req_unlisted = make_request(
        vec![
            StopInput {
                map_id: 1,
                x: -100.0,
                y: -100.0,
                z: Some(0.0),
            },
            StopInput {
                map_id: 99,
                x: 0.0,
                y: 0.0,
                z: Some(0.0),
            },
        ],
        None,
    );
    let e10 = router.plan(&req_unlisted).expect_err("E10 expected");
    assert_eq!(e10.status, 422);
    assert_eq!(e10.body.error, ErrorCode::MapNotBaked.as_str());
    assert_eq!(
        e10.body.details,
        vec![json!({ "stopIndex": 1, "mapId": 99 })]
    );

    // Stop 0 ok, stop 1 E12 (map 12), stop 2 E13 (map 13) -> first failing stop (index 1, E12) wins.
    let req_e12_first = make_request(
        vec![
            StopInput {
                map_id: 1,
                x: -100.0,
                y: -100.0,
                z: Some(0.0),
            },
            StopInput {
                map_id: 12,
                x: 0.0,
                y: 0.0,
                z: Some(0.0),
            },
            StopInput {
                map_id: 13,
                x: 0.0,
                y: 0.0,
                z: Some(0.0),
            },
        ],
        None,
    );
    let e12 = router.plan(&req_e12_first).expect_err("E12 expected");
    assert_eq!(e12.status, 503);
    assert_eq!(e12.body.error, ErrorCode::NavmeshUnavailable.as_str());
    assert_eq!(e12.body.details, vec![json!({ "mapId": 12 })]);

    // Stop 0 E13 (map 13), stop 1 E10 (map 10) -> first failing stop (index 0, E13) wins.
    let req_e13_first = make_request(
        vec![
            StopInput {
                map_id: 13,
                x: 0.0,
                y: 0.0,
                z: Some(0.0),
            },
            StopInput {
                map_id: 10,
                x: 0.0,
                y: 0.0,
                z: Some(0.0),
            },
        ],
        None,
    );
    let e13 = router.plan(&req_e13_first).expect_err("E13 expected");
    assert_eq!(e13.status, 503);
    assert_eq!(e13.body.error, ErrorCode::NavmeshIncompatible.as_str());
    assert_eq!(e13.body.details, vec![json!({ "mapId": 13 })]);
}

/// Loader that pauses the first lazy `load` call until a second thread swaps the map generation,
/// proving an in-flight request finishes on the old world.
struct PausingLoader {
    gen1_bytes: BTreeMap<AdtKey, Vec<u8>>,
    gen2_bytes: BTreeMap<AdtKey, Vec<u8>>,
    state: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl AdtLoader for PausingLoader {
    fn load(
        &self,
        world: &NavWorld,
        adts: &[AdtFile],
    ) -> Vec<(AdtKey, Result<PreparedAdt, LoadError>)> {
        let is_gen1 = world.generation() == Generation(1);
        if is_gen1 {
            let mut guard = self.state.lock().expect("lock");
            if !guard.0 {
                guard.0 = true;
                self.cv.notify_all();
                while !guard.1 {
                    guard = self.cv.wait(guard).expect("wait");
                }
            }
        }
        let table = if is_gen1 {
            &self.gen1_bytes
        } else {
            &self.gen2_bytes
        };
        adts.iter()
            .map(|f| {
                let bytes = table.get(&f.adt).cloned().unwrap_or_default();
                let res = world.prepare(f.adt, bytes).map_err(LoadError::Prepare);
                (f.adt, res)
            })
            .collect()
    }
}

#[test]
fn swap_during_held_request_finishes_on_old_world() {
    let w1 = flat_world_gen1();
    let w2 = flat_world_gen2();
    let loader = Arc::new(PausingLoader {
        gen1_bytes: w1.wnav_bytes.clone(),
        gen2_bytes: w2.wnav_bytes.clone(),
        state: Mutex::new((false, false)),
        cv: Condvar::new(),
    });
    let clock = Arc::new(ManualClock::new(0));
    // Force lazy mode so plan() calls loader.load() mid-request while pin_cap fits ADTs.
    let lazy_budget = w1.total_file_bytes().saturating_mul(8);
    let router = Arc::new(Router::new(
        RouterConfig {
            tile_budget_bytes: lazy_budget,
        },
        loader.clone(),
        clock,
    ));
    assert_eq!(
        router.scan_complete(lazy_budget.saturating_mul(4)),
        Residency::Lazy
    );
    router.stage_map(w1.to_generation()).expect("stage gen 1");
    router.install_route_data(RouteDataBuilder::new().with_grid(1).build());

    let req = make_request(
        vec![
            StopInput {
                map_id: 1,
                x: -100.0,
                y: -100.0,
                z: Some(0.0),
            },
            StopInput {
                map_id: 1,
                x: -200.0,
                y: -200.0,
                z: Some(0.0),
            },
        ],
        Some(vec![VariantKind::Fastest]),
    );

    let router_t1 = Arc::clone(&router);
    let req_t1 = req.clone();
    let handle = thread::spawn(move || router_t1.plan(&req_t1));

    // Wait until t1 is inside loader.load on gen 1.
    {
        let mut guard = loader.state.lock().expect("lock");
        while !guard.0 {
            guard = loader.cv.wait(guard).expect("wait");
        }
    }

    // Swap in generation 2 while t1 is mid-request.
    router.stage_map(w2.to_generation()).expect("stage gen 2");

    // Release t1.
    {
        let mut guard = loader.state.lock().expect("lock");
        guard.1 = true;
        loader.cv.notify_all();
    }

    let (resp_old, _) = handle
        .join()
        .expect("join")
        .expect("in-flight request succeeds on old world");
    assert_eq!(resp_old.generations.nav.len(), 1);
    assert_eq!(
        resp_old.generations.nav[0].generation,
        Generation(1).to_hex()
    );

    // Subsequent request uses generation 2.
    let (resp_new, _) = router.plan(&req).expect("new request uses gen 2");
    assert_eq!(resp_new.generations.nav.len(), 1);
    assert_eq!(
        resp_new.generations.nav[0].generation,
        Generation(2).to_hex()
    );
}

#[test]
fn install_route_data_prunes_map_dropped_concurrently() {
    let w1 = flat_world_gen1();
    let loader = Arc::new(PausingLoader {
        gen1_bytes: w1.wnav_bytes.clone(),
        gen2_bytes: BTreeMap::new(),
        state: Mutex::new((false, false)),
        cv: Condvar::new(),
    });
    let clock = Arc::new(ManualClock::new(0));
    // Force lazy mode so terminal snapping inside install_route_data calls loader.load() off-lock.
    let lazy_budget = w1.total_file_bytes().saturating_mul(8);
    let router = Arc::new(Router::new(
        RouterConfig {
            tile_budget_bytes: lazy_budget,
        },
        loader.clone(),
        clock,
    ));
    assert_eq!(
        router.scan_complete(lazy_budget.saturating_mul(4)),
        Residency::Lazy
    );
    router.stage_map(w1.to_generation()).expect("stage gen 1");

    // Include one terminal on map 1 (triggers lazy load in PausingLoader) and one unbaked elevator
    // on map 1 so any leaked per-map entry shows up in both the report and health().
    let data = RouteDataBuilder::new()
        .with_grid(1)
        .taxi_node(1, 1, -100.0, -100.0, 0.0, 3)
        .elevator(99, 1, "Unbaked Lift", 5.0, 5.0, false)
        .build();

    let router_t1 = Arc::clone(&router);
    let handle = thread::spawn(move || router_t1.install_route_data(data));

    // Wait until install_route_data is paused mid-snap inside PausingLoader::load.
    {
        let mut guard = loader.state.lock().expect("lock");
        while !guard.0 {
            guard = loader.cv.wait(guard).expect("wait");
        }
    }

    // Concurrently drop map 1 due to a settings mismatch while install_route_data is off-lock.
    router.set_map_status(1, MapStatus::SettingsMismatch);

    // Release install_route_data to publish its route_state.
    {
        let mut guard = loader.state.lock().expect("lock");
        guard.1 = true;
        loader.cv.notify_all();
    }

    let report = handle.join().expect("join");
    assert!(
        report.elevators_unbaked.is_empty(),
        "dropped map must not report unbaked elevators"
    );
    assert!(
        report.terminals_unusable.is_empty(),
        "dropped map must not report unusable terminals"
    );

    let (http, body) = router.health();
    assert_eq!(http, 200);
    assert_eq!(body.status, HealthStatus::Degraded);
    assert_eq!(
        body.elevators_unbaked, 0,
        "dropped map must not leak unbaked elevator count into health()"
    );
    assert_eq!(
        body.terminals_unusable, 0,
        "dropped map must not leak unusable terminal count into health()"
    );
}

#[test]
fn plan_with_stats_preserves_oracle_and_edge_stats_on_error() {
    let w1 = flat_world_gen1();
    let clock = Arc::new(ManualClock::new(0));
    let router = Router::new(
        RouterConfig {
            tile_budget_bytes: 128 * 1024 * 1024,
        },
        Arc::new(w1.loader()),
        clock,
    );
    router.stage_map(w1.to_generation()).expect("stage gen 1");
    router.install_route_data(RouteDataBuilder::new().with_grid(1).build());

    // Stop 0 inside the flat floor, stop 1 outside walkable ground -> E8 stop_unwalkable after
    // querying stop 0 and stop 1 on the oracle.
    let req = make_request(
        vec![
            StopInput {
                map_id: 1,
                x: -100.0,
                y: -100.0,
                z: Some(0.0),
            },
            StopInput {
                map_id: 1,
                x: 5_000.0,
                y: 5_000.0,
                z: Some(0.0),
            },
        ],
        Some(vec![VariantKind::Fastest]),
    );
    let boxed = router
        .plan_with_stats(&req)
        .expect_err("expected E8 stop_unwalkable");
    let (err, stats) = *boxed;
    assert_eq!(err.status, 422);
    assert!(
        stats.queries_created > 0,
        "oracle queries_created must not be zeroed on error: {stats:?}"
    );
}
