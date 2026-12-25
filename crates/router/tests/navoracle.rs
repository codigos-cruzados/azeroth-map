//! Integration tests for `NavOracles` and `NavMeshOracle` over synthetic worlds baked with
//! `tests/support/world.rs` (part 04 sections 5.2, 5.4, 5.5 and 5.7).

mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, OnceLock};

use navmesh::{AdtKey, Generation, NavWorld, PreparedAdt, WorldPoint};
use router::api::Residency;
use router::budget::RESIDENT_BYTES_PER_FILE_BYTE;
use router::clock::Deadline;
use router::cost::CostModel;
use router::navoracle::NavOracles;
use router::oracle::{
    OracleError, OracleSet, SnapInput, SnapResult, SnapRule, SnappedPoint, UnknownReason,
    WalkOutcome,
};
use router::tilecache::{AdtFile, AdtLoader, LoadError, RouterConfig, TileCache};

use support::world::{
    BuiltWorld, SyntheticScene, build_world, coarse_settings, flat_floor_2x2, pillar_corridor_3x1,
    two_floors_world, two_islands_world,
};
use support::{ManualClock, default_constants};

fn shared_flat_2x2() -> &'static BuiltWorld {
    static WORLD: OnceLock<BuiltWorld> = OnceLock::new();
    WORLD.get_or_init(|| flat_floor_2x2(0, Generation(10)))
}

fn shared_corridor_3x1() -> &'static BuiltWorld {
    static WORLD: OnceLock<BuiltWorld> = OnceLock::new();
    WORLD.get_or_init(|| pillar_corridor_3x1(0, Generation(11)))
}

fn shared_two_floors() -> &'static BuiltWorld {
    static WORLD: OnceLock<BuiltWorld> = OnceLock::new();
    WORLD.get_or_init(|| two_floors_world(0, Generation(12)))
}

fn shared_two_islands() -> &'static BuiltWorld {
    static WORLD: OnceLock<BuiltWorld> = OnceLock::new();
    WORLD.get_or_init(|| two_islands_world(0, Generation(13)))
}

fn cost_model() -> CostModel {
    CostModel::for_terminals(&default_constants(), &[]).expect("cost model")
}

fn stage_all_resident(world: &BuiltWorld) -> TileCache {
    let cache = TileCache::new(
        RouterConfig {
            tile_budget_bytes: 128 * 1024 * 1024,
        },
        Arc::new(world.loader()),
    );
    assert_eq!(
        cache.set_residency(world.total_file_bytes()),
        Residency::AllResident
    );
    let (slot, report) = cache.build_slot(world.to_generation()).expect("build_slot");
    assert!(report.load_failures.is_empty());
    cache.swap(slot);
    cache
}

fn snap_must(
    oracles: &mut NavOracles<'_>,
    model: &CostModel,
    x: f64,
    y: f64,
    z: Option<f32>,
    rule: SnapRule,
) -> SnappedPoint {
    let res = oracles
        .oracle(0)
        .expect("map 0")
        .snap(
            SnapInput {
                map_id: 0,
                x,
                y,
                z,
                radius_yd: 40.0,
                rule,
            },
            model.cost_profile(),
        )
        .expect("snap call");
    match res {
        SnapResult::Snapped { at, .. } => at,
        SnapResult::TooFar { nearest_yd, .. } => {
            panic!("expected Snapped at ({x}, {y}), got TooFar({nearest_yd:?})")
        }
    }
}

#[test]
fn world_builder_coarse_settings_validate() {
    let settings = coarse_settings();
    assert!(!settings.indoor_bits);
    assert!(
        settings.validate().is_ok(),
        "coarse synthetic settings must pass NavSettings::validate"
    );
}

#[test]
fn snap_on_flat_floor() {
    let world = shared_flat_2x2();
    let cache = stage_all_resident(world);
    let clock = ManualClock::new(0);
    let model = cost_model();
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));

    let res = oracles
        .oracle(0)
        .expect("map 0")
        .snap(
            SnapInput {
                map_id: 0,
                x: -250.0,
                y: -250.0,
                z: None,
                radius_yd: 40.0,
                rule: SnapRule::UserStop,
            },
            model.cost_profile(),
        )
        .expect("snap");

    match res {
        SnapResult::Snapped {
            at,
            moved_yd,
            level_guessed,
            alternatives,
            tiles_missing,
        } => {
            assert_eq!(at.map_id, 0);
            assert!(moved_yd < 0.5, "moved_yd={moved_yd}");
            assert!(at.point.z.abs() < 1.0, "z={}", at.point.z);
            assert!(!level_guessed);
            assert!(alternatives.is_empty());
            assert!(!tiles_missing);
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped on flat floor"),
    }
}

#[test]
fn found_across_two_adts_in_lazy_mode() {
    let world = shared_flat_2x2();
    let max_adt_file = world
        .files
        .iter()
        .map(|f| f.bytes)
        .max()
        .expect("at least one ADT");
    // Size the budget so pin_cap (budget / 2) fits 2 ADTs (each expected <= 3.5 * file_bytes),
    // then supply a total file footprint above budget / (2 * RESIDENT_BYTES_PER_FILE_BYTE) -> Lazy.
    let budget = max_adt_file.saturating_mul(16).saturating_add(4096);
    let cache = TileCache::new(
        RouterConfig {
            tile_budget_bytes: budget,
        },
        Arc::new(world.loader()),
    );
    assert_eq!(
        cache.set_residency(budget.saturating_mul(4)),
        Residency::Lazy
    );
    let (slot, report) = cache.build_slot(world.to_generation()).expect("build lazy");
    assert_eq!(report.adts_loaded, 0);
    cache.swap(slot);

    let clock = ManualClock::new(0);
    let model = cost_model();
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));

    // Snap inside ADT (32, 32) and ADT (33, 32), less than TILE_YD apart so band preload does not
    // pre-load and NeedAdts loads the neighbour ADT during walk (or snap loads both).
    let a = snap_must(
        &mut oracles,
        &model,
        -250.0,
        -400.0,
        None,
        SnapRule::UserStop,
    );
    let b = snap_must(
        &mut oracles,
        &model,
        -250.0,
        -650.0,
        None,
        SnapRule::UserStop,
    );

    let outcome = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("walk");

    let edge = match outcome {
        WalkOutcome::Found(edge) => edge,
        other => panic!("expected Found across two ADTs, got {other:?}"),
    };
    assert!(edge.corners.len() >= 2);
    assert!(edge.length_yd >= 240.0);
    assert!(edge.duration_s > 0.0);
    assert!(edge.approximate.is_none());
    assert!(oracles.stats().adts_loaded >= 2);

    // Densify must include every corner bit for bit, in order.
    let dense = oracles
        .oracle(0)
        .expect("map 0")
        .densify(&edge, 20.0)
        .expect("densify");
    assert!(dense.len() > edge.corners.len());
    let mut cursor = 0_usize;
    for corner in &edge.corners {
        let pos = dense[cursor..]
            .iter()
            .position(|pt| {
                pt.x.to_bits() == corner.point.x.to_bits()
                    && pt.y.to_bits() == corner.point.y.to_bits()
                    && pt.z.to_bits() == corner.point.z.to_bits()
            })
            .expect("densified polyline must contain every corner bit-for-bit in order");
        cursor += pos + 1;
    }
}

#[test]
fn absent_between_two_islands() {
    let world = shared_two_islands();
    let cache = stage_all_resident(world);
    let clock = ManualClock::new(0);
    let model = cost_model();
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));

    let island_a = snap_must(
        &mut oracles,
        &model,
        -125.0,
        -250.0,
        None,
        SnapRule::UserStop,
    );
    let island_b = snap_must(
        &mut oracles,
        &model,
        -375.0,
        -250.0,
        None,
        SnapRule::UserStop,
    );

    let outcome = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&island_a, &island_b, model.cost_profile(), None)
        .expect("walk between islands");

    assert!(
        matches!(outcome, WalkOutcome::Absent { .. }),
        "expected Absent between disconnected islands, got {outcome:?}"
    );
}

#[test]
fn too_far_with_nearest_yd() {
    let world = shared_two_islands();
    let cache = stage_all_resident(world);
    let clock = ManualClock::new(0);
    let model = cost_model();
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));

    // Island A ends at x = -50 and Island B ends at x = -450; x = -250 is in the 100 yd gap
    // (50 yd from both islands: outside 40 yd snap radius, inside 200 yd nearest search).
    let res = oracles
        .oracle(0)
        .expect("map 0")
        .snap(
            SnapInput {
                map_id: 0,
                x: -250.0,
                y: -250.0,
                z: None,
                radius_yd: 40.0,
                rule: SnapRule::UserStop,
            },
            model.cost_profile(),
        )
        .expect("snap in gap");

    match res {
        SnapResult::TooFar {
            nearest_yd,
            tiles_missing,
        } => {
            let d = nearest_yd.expect("nearest_yd should be present within 200 yd");
            assert!(
                (45.0..=60.0).contains(&d),
                "expected nearest_yd ~50 yd, got {d}"
            );
            assert!(!tiles_missing);
        }
        SnapResult::Snapped { .. } => panic!("expected TooFar in gap"),
    }
}

#[test]
fn two_floors_higher_for_user_stop_lower_for_bind() {
    let world = shared_two_floors();
    let cache = stage_all_resident(world);
    let clock = ManualClock::new(0);
    let model = cost_model();
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));

    let user_res = oracles
        .oracle(0)
        .expect("map 0")
        .snap(
            SnapInput {
                map_id: 0,
                x: -250.0,
                y: -250.0,
                z: None,
                radius_yd: 40.0,
                rule: SnapRule::UserStop,
            },
            model.cost_profile(),
        )
        .expect("user stop snap");

    let bind_res = oracles
        .oracle(0)
        .expect("map 0")
        .snap(
            SnapInput {
                map_id: 0,
                x: -250.0,
                y: -250.0,
                z: None,
                radius_yd: 40.0,
                rule: SnapRule::Bind,
            },
            model.cost_profile(),
        )
        .expect("bind snap");

    let (user_z, user_alts) = match user_res {
        SnapResult::Snapped {
            at,
            level_guessed,
            alternatives,
            ..
        } => {
            assert!(level_guessed);
            (at.point.z, alternatives)
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped for user stop"),
    };
    let (bind_z, bind_alts) = match bind_res {
        SnapResult::Snapped {
            at,
            level_guessed,
            alternatives,
            ..
        } => {
            assert!(level_guessed);
            (at.point.z, alternatives)
        }
        SnapResult::TooFar { .. } => panic!("expected Snapped for bind"),
    };

    assert_eq!(user_alts.len(), 1);
    assert_eq!(bind_alts.len(), 1);
    assert!(
        user_z > bind_z + 4.0,
        "expected user_z ({user_z}) ~6 yd above bind_z ({bind_z})"
    );
    assert!((user_z - 6.0).abs() < 1.0, "user_z={user_z}");
    assert!(bind_z.abs() < 1.0, "bind_z={bind_z}");
}

#[test]
fn escalation_small_to_large() {
    let world = shared_corridor_3x1();
    let cache = stage_all_resident(world);
    let clock = ManualClock::new(0);
    let model = cost_model();
    let mut oracles =
        NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000)).with_pools(8, 4096);

    // Keep distance <= 800 yd so walk starts on small_pool (8) and escalates to large_pool (4096).
    let a = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -40.0,
        None,
        SnapRule::UserStop,
    );
    let b = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -740.0,
        None,
        SnapRule::UserStop,
    );

    let outcome = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("escalated walk");

    match outcome {
        WalkOutcome::Found(edge) => {
            assert!(edge.approximate.is_none());
            assert!(edge.length_yd >= 650.0);
        }
        other => panic!("expected Found after escalation, got {other:?}"),
    }
    let stats = oracles.stats();
    assert!(
        stats.searches_escalated >= 1,
        "expected escalation from small=8 to large=4096, stats={stats:?}"
    );
    assert_eq!(stats.chained_fallbacks, 0);
}

#[test]
fn long_walk_over_800_yd_starts_directly_on_large_pool() {
    let world = shared_corridor_3x1();
    let cache = stage_all_resident(world);
    let clock = ManualClock::new(0);
    let model = cost_model();
    let mut oracles =
        NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000)).with_pools(8, 4096);

    let a = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -40.0,
        None,
        SnapRule::UserStop,
    );
    let b = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -1540.0,
        None,
        SnapRule::UserStop,
    );

    let before_queries = oracles.stats().queries_created;
    let outcome = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("long walk directly on large pool");

    match outcome {
        WalkOutcome::Found(edge) => {
            assert!(edge.approximate.is_none());
            assert!(edge.length_yd >= 1450.0);
        }
        other => panic!("expected Found directly on large pool, got {other:?}"),
    }
    let stats = oracles.stats();
    assert_eq!(
        stats.searches_escalated, 0,
        "walk > 800 yd must start directly on large_pool, stats={stats:?}"
    );
    assert_eq!(stats.queries_created - before_queries, 1);
    assert_eq!(stats.chained_fallbacks, 0);
}

#[test]
fn chained_fallback_found_sets_approximate_gap_ratio() {
    let world = shared_corridor_3x1();
    let cache = stage_all_resident(world);
    let clock = ManualClock::new(0);
    let model = cost_model();
    let mut oracles =
        NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000)).with_pools(8, 64);

    let a = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -40.0,
        None,
        SnapRule::UserStop,
    );
    let b = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -1540.0,
        None,
        SnapRule::UserStop,
    );

    let outcome = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("chained walk");

    let edge = match outcome {
        WalkOutcome::Found(edge) => edge,
        other => panic!("expected Found via chained fallback, got {other:?}"),
    };
    let gap_ratio = edge
        .approximate
        .expect("chained fallback must set approximate gapRatio");
    assert!(gap_ratio >= 1.0, "gap_ratio={gap_ratio}");
    let stats = oracles.stats();
    // Distance is 1500 yd (> 800 yd), so walk started directly on large_pool (64) without escalating.
    assert_eq!(stats.searches_escalated, 0);
    assert!(stats.chained_fallbacks >= 1);

    // Densifying a chained fallback edge must still preserve every corner bit-for-bit in order.
    let dense = oracles
        .oracle(0)
        .expect("map 0")
        .densify(&edge, 25.0)
        .expect("densify chained edge");
    let mut cursor = 0_usize;
    for corner in &edge.corners {
        let pos = dense[cursor..]
            .iter()
            .position(|pt| {
                pt.x.to_bits() == corner.point.x.to_bits()
                    && pt.y.to_bits() == corner.point.y.to_bits()
                    && pt.z.to_bits() == corner.point.z.to_bits()
            })
            .expect("chained densify must preserve every corner bit-for-bit");
        cursor += pos + 1;
    }
}

#[test]
fn chained_fallback_failed_when_progress_below_min_progress() {
    let world = shared_corridor_3x1();
    let cache = stage_all_resident(world);
    let clock = ManualClock::new(0);
    let model = cost_model();
    // Tiny large pool (4 nodes) advances far less than CHAIN_MIN_PROGRESS_YD (100 yd) per link,
    // ending the chain with Unknown { NodePool }.
    let mut oracles =
        NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000)).with_pools(4, 4);

    let a = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -40.0,
        None,
        SnapRule::UserStop,
    );
    let b = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -1540.0,
        None,
        SnapRule::UserStop,
    );

    let outcome = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("failed chain walk");

    assert!(
        matches!(
            outcome,
            WalkOutcome::Unknown {
                reason: UnknownReason::NodePool,
                ..
            }
        ),
        "expected Unknown {{ NodePool }}, got {outcome:?}"
    );
    assert!(oracles.stats().chained_fallbacks >= 1);
}

#[test]
fn unknown_tiles_when_middle_adt_fails() {
    let world = shared_corridor_3x1();
    let middle_adt = AdtKey { ax: 33, ay: 32 };
    let loader = Arc::new(world.loader().with_failure(middle_adt));

    // Lazy mode so ADTs load on demand; middle ADT (33, 32) fails when requested.
    let cache = TileCache::new(
        RouterConfig {
            tile_budget_bytes: 128 * 1024 * 1024,
        },
        loader,
    );
    let (slot, _) = cache.build_slot(world.to_generation()).expect("build lazy");
    cache.swap(slot);

    let clock = ManualClock::new(0);
    let model = cost_model();
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));

    // Snap in (32, 32) and (34, 32); walking between them requires the failing middle ADT (33, 32).
    let a = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -100.0,
        None,
        SnapRule::UserStop,
    );
    let b = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -1200.0,
        None,
        SnapRule::UserStop,
    );

    let outcome = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("walk with failing middle ADT");

    assert!(
        matches!(
            outcome,
            WalkOutcome::Unknown {
                reason: UnknownReason::Tiles,
                ..
            }
        ),
        "expected Unknown {{ Tiles }}, got {outcome:?}"
    );
}

#[test]
fn pin_cap_exceeded_with_budget_smaller_than_two_adts() {
    let world = shared_flat_2x2();
    let min_adt_file = world
        .files
        .iter()
        .map(|f| f.bytes)
        .min()
        .expect("at least one ADT");
    // pin_cap = tiny_budget / 2 is smaller than 1 ADT -> PinCapExceeded.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "small synthetic ADT file size fits cleanly in f64 and u64"
    )]
    let min_adt_expected = ((min_adt_file as f64) * RESIDENT_BYTES_PER_FILE_BYTE).ceil() as u64;
    let tiny_budget = min_adt_expected.max(2);
    let cache = TileCache::new(
        RouterConfig {
            tile_budget_bytes: tiny_budget,
        },
        Arc::new(world.loader()),
    );
    assert_eq!(
        cache.set_residency(world.total_file_bytes()),
        Residency::Lazy
    );
    let (slot, _) = cache.build_slot(world.to_generation()).expect("build lazy");
    cache.swap(slot);

    let clock = ManualClock::new(0);
    let model = cost_model();
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));

    let err = oracles
        .oracle(0)
        .expect("map 0")
        .snap(
            SnapInput {
                map_id: 0,
                x: -250.0,
                y: -250.0,
                z: None,
                radius_yd: 40.0,
                rule: SnapRule::UserStop,
            },
            model.cost_profile(),
        )
        .expect_err("tiny budget must trigger PinCapExceeded");

    assert!(matches!(err, OracleError::PinCapExceeded));
}

#[test]
fn deadline_passed_with_manual_clock() {
    let world = shared_flat_2x2();
    let cache = stage_all_resident(world);
    let clock = ManualClock::new(1_000);
    let deadline = Deadline::after(&clock, 500);
    let model = cost_model();
    let mut oracles = NavOracles::new(&cache, &model, &clock, deadline);

    let a = snap_must(
        &mut oracles,
        &model,
        -100.0,
        -100.0,
        None,
        SnapRule::UserStop,
    );
    let b = snap_must(
        &mut oracles,
        &model,
        -200.0,
        -200.0,
        None,
        SnapRule::UserStop,
    );

    // Move clock past the deadline (1_000 + 500_000 us).
    clock.advance_ms(600);

    let snap_err = oracles
        .oracle(0)
        .expect("map 0")
        .snap(
            SnapInput {
                map_id: 0,
                x: -150.0,
                y: -150.0,
                z: None,
                radius_yd: 40.0,
                rule: SnapRule::UserStop,
            },
            model.cost_profile(),
        )
        .expect_err("expired deadline must fail snap");
    assert!(matches!(snap_err, OracleError::DeadlinePassed));

    let walk_err = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect_err("expired deadline must fail walk");
    assert!(matches!(walk_err, OracleError::DeadlinePassed));
}

#[test]
fn foreign_handle_is_resnapped_across_scopes() {
    let world = shared_flat_2x2();
    let cache = TileCache::new(
        RouterConfig {
            tile_budget_bytes: 128 * 1024 * 1024,
        },
        Arc::new(world.loader()),
    );
    assert_eq!(
        cache.set_residency(world.total_file_bytes()),
        Residency::AllResident
    );
    let (slot, _) = cache.build_slot(world.to_generation()).expect("build_slot");

    let clock = ManualClock::new(0);
    let model = cost_model();

    // Snap a terminal in a staging scope (`for_slot`) before the slot is swapped into `cache`.
    let terminal_pt = {
        let mut staging = NavOracles::for_slot(
            &cache,
            Arc::clone(&slot),
            &model,
            &clock,
            Deadline::after(&clock, u64::MAX),
        );
        assert!(staging.oracle(99).is_none());
        snap_must(
            &mut staging,
            &model,
            -150.0,
            -150.0,
            None,
            SnapRule::Terminal,
        )
    };
    cache.swap(slot);

    // A separate request scope did not issue `terminal_pt.handle`, so it must re-snap `terminal_pt`.
    let mut req = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));
    let user_pt = snap_must(&mut req, &model, -250.0, -250.0, None, SnapRule::UserStop);
    assert_ne!(user_pt.handle, terminal_pt.handle);

    let outcome = req
        .oracle(0)
        .expect("map 0")
        .walk(&user_pt, &terminal_pt, model.cost_profile(), None)
        .expect("walk to foreign handle");
    assert!(matches!(outcome, WalkOutcome::Found(_)));

    // A foreign handle pointing to unwalkable space must return Absent.
    let bogus_terminal = SnappedPoint {
        map_id: 0,
        point: WorldPoint {
            x: 500.0,
            y: 500.0,
            z: 0.0,
        },
        handle: 999_999_999,
    };
    let absent = req
        .oracle(0)
        .expect("map 0")
        .walk(&user_pt, &bogus_terminal, model.cost_profile(), None)
        .expect("walk to bogus foreign handle");
    assert!(matches!(absent, WalkOutcome::Absent { .. }));
}

#[test]
fn queries_created_at_most_two_per_call_without_load_rounds() {
    let world = shared_corridor_3x1();
    let cache = stage_all_resident(world);
    let clock = ManualClock::new(0);
    let model = cost_model();
    let mut oracles =
        NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000)).with_pools(8, 4096);

    // Call 1: snap -> at most 2 queries (1 expected).
    let before_first_snap = oracles.stats().queries_created;
    let a = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -40.0,
        None,
        SnapRule::UserStop,
    );
    let first_snap_queries = oracles.stats().queries_created - before_first_snap;
    assert!(
        first_snap_queries <= 2,
        "first snap created {first_snap_queries} queries"
    );

    // Call 2: second snap -> at most 2 queries.
    let before_second_snap = oracles.stats().queries_created;
    let b = snap_must(
        &mut oracles,
        &model,
        -225.0,
        -1540.0,
        None,
        SnapRule::UserStop,
    );
    let second_snap_queries = oracles.stats().queries_created - before_second_snap;
    assert!(
        second_snap_queries <= 2,
        "second snap created {second_snap_queries} queries"
    );

    // Call 3: escalated walk (small -> large, no load rounds) -> at most 2 queries.
    let before_walk = oracles.stats().queries_created;
    let outcome = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("walk");
    let walk_delta = oracles.stats().queries_created - before_walk;
    assert!(
        walk_delta <= 2,
        "escalated walk created {walk_delta} queries"
    );

    // Call 4: densify -> at most 2 queries (1 expected).
    let WalkOutcome::Found(edge) = outcome else {
        panic!("expected Found");
    };
    let before_densify = oracles.stats().queries_created;
    let _dense = oracles
        .oracle(0)
        .expect("map 0")
        .densify(&edge, 20.0)
        .expect("densify");
    let densify_delta = oracles.stats().queries_created - before_densify;
    assert!(
        densify_delta <= 2,
        "densify created {densify_delta} queries"
    );

    // Densifying with step_yd = 0 returns exact corners without creating a query.
    let zero_dense = oracles
        .oracle(0)
        .expect("map 0")
        .densify(&edge, 0.0)
        .expect("densify step 0");
    assert_eq!(zero_dense.len(), edge.corners.len());

    // Densifying an edge from another scope (cache hit without stored corridor) uses linear fallback
    // and still preserves every corner bit-for-bit in order.
    let mut fresh = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));
    let fallback_dense = fresh
        .oracle(0)
        .expect("map 0")
        .densify(&edge, 50.0)
        .expect("fallback densify");
    assert!(fallback_dense.len() > edge.corners.len());
    let mut cursor = 0_usize;
    for corner in &edge.corners {
        let pos = fallback_dense[cursor..]
            .iter()
            .position(|pt| {
                pt.x.to_bits() == corner.point.x.to_bits()
                    && pt.y.to_bits() == corner.point.y.to_bits()
                    && pt.z.to_bits() == corner.point.z.to_bits()
            })
            .expect("fallback densify must preserve every corner bit-for-bit");
        cursor += pos + 1;
    }
}

struct BarrierLoader {
    inner: Box<dyn AdtLoader>,
    sync_adts: Vec<AdtKey>,
    armed: Arc<AtomicBool>,
    arrived: Arc<AtomicUsize>,
    barrier: Barrier,
}

impl AdtLoader for BarrierLoader {
    fn load(
        &self,
        world: &NavWorld,
        adts: &[AdtFile],
    ) -> Vec<(AdtKey, Result<PreparedAdt, LoadError>)> {
        let prepared = self.inner.load(world, adts);
        let hits_sync = adts.iter().any(|f| self.sync_adts.contains(&f.adt));
        if self.armed.load(Ordering::Acquire)
            && hits_sync
            && self.arrived.fetch_add(1, Ordering::AcqRel) < 3
        {
            self.barrier.wait();
        }
        prepared
    }
}

#[test]
fn concurrent_lazy_walk_does_not_abort_when_peer_commits_adt() {
    let world = shared_flat_2x2();
    let armed = Arc::new(AtomicBool::new(false));
    let arrived = Arc::new(AtomicUsize::new(0));
    let loader = Arc::new(BarrierLoader {
        inner: Box::new(world.loader()),
        sync_adts: vec![AdtKey { ax: 33, ay: 32 }, AdtKey { ax: 32, ay: 33 }],
        armed: Arc::clone(&armed),
        arrived: Arc::clone(&arrived),
        barrier: Barrier::new(3),
    });
    // Large enough budget to hold all 4 ADTs while staying in Lazy mode (set_residency not called).
    let cache = Arc::new(TileCache::new(
        RouterConfig {
            tile_budget_bytes: 128 * 1024 * 1024,
        },
        loader,
    ));
    let (slot, report) = cache.build_slot(world.to_generation()).expect("build lazy");
    assert_eq!(report.adts_loaded, 0);
    cache.swap(slot);

    let clock = ManualClock::new(0);
    let model = cost_model();

    // Pre-snap endpoints deep inside (32, 32) and (33, 33) (> 115 yd from tile borders so snap's
    // escape check does not load off-diagonal ADTs), with distance (~472 yd) <= TILE_YD so
    // band_preload does not preload them.
    let mut seed = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));
    let a = snap_must(&mut seed, &model, -250.0, -400.0, None, SnapRule::UserStop);
    let b = snap_must(&mut seed, &model, -650.0, -650.0, None, SnapRule::UserStop);
    drop(seed);
    armed.store(true, Ordering::Release);

    let start_barrier = Arc::new(Barrier::new(3));
    let results: Vec<WalkOutcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..3)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let start_barrier = Arc::clone(&start_barrier);
                let a = a.clone();
                let b = b.clone();
                let model = &model;
                let clock = &clock;
                scope.spawn(move || {
                    let mut oracles =
                        NavOracles::new(&cache, model, clock, Deadline::after(clock, 5_000));
                    start_barrier.wait();
                    oracles
                        .oracle(0)
                        .expect("map 0")
                        .walk(&a, &b, model.cost_profile(), None)
                        .expect("concurrent lazy walk")
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("worker thread"))
            .collect()
    });

    assert!(
        arrived.load(Ordering::Acquire) >= 3,
        "all three workers must race on loading the missing ADTs"
    );
    for outcome in results {
        assert!(
            matches!(outcome, WalkOutcome::Found(_)),
            "concurrent lazy walk must succeed when peer commits ADT, got {outcome:?}"
        );
    }
}

#[test]
fn lazy_sequential_walks_release_transient_pins_and_preload_is_unpinned() {
    let world = shared_flat_2x2();
    let max_adt_file = world
        .files
        .iter()
        .map(|f| f.bytes)
        .max()
        .expect("at least one ADT");

    let probe_cache = stage_all_resident(world);
    let one_adt_resident = probe_cache.slot(0).expect("probe slot").resident_bytes() / 4;
    drop(probe_cache);

    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "small synthetic ADT file size fits cleanly in f64 and u64"
    )]
    let expected_one = ((max_adt_file as f64) * RESIDENT_BYTES_PER_FILE_BYTE).ceil() as u64;
    // Budget fits ~6 ADTs total -> pin_cap = budget / 2 fits 3 ADTs (< all 4 ADTs in the world).
    let unit = one_adt_resident.max(expected_one);
    let budget = unit.saturating_mul(6).saturating_add(1024);
    let cache = TileCache::new(
        RouterConfig {
            tile_budget_bytes: budget,
        },
        Arc::new(world.loader()),
    );
    assert_eq!(
        cache.set_residency(budget.saturating_mul(4)),
        Residency::Lazy
    );
    let (slot, _) = cache.build_slot(world.to_generation()).expect("build lazy");
    cache.swap(slot);

    let clock = ManualClock::new(0);
    let model = cost_model();

    // Snap endpoints in separate scopes so their handles are resolved transiently in `req`,
    // matching cached-terminal walks across all 4 ADTs without accumulating 4 permanent pins.
    let snap_isolated = |x: f64, y: f64| {
        let mut s = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));
        snap_must(&mut s, &model, x, y, None, SnapRule::UserStop)
    };
    let north_west = snap_isolated(-100.0, -100.0);
    let north_east = snap_isolated(-100.0, -650.0);
    let south_west = snap_isolated(-650.0, -100.0);
    let south_east = snap_isolated(-650.0, -650.0);

    let mut req = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));
    // Anchor one permanent snap in (32, 32), then run sequential walks covering all 4 ADTs.
    let anchor = snap_must(&mut req, &model, -250.0, -250.0, None, SnapRule::UserStop);

    for (from, to) in [
        (&anchor, &north_east),
        (&south_west, &south_east),
        (&north_west, &south_east),
        (&south_west, &north_east),
    ] {
        let outcome = req
            .oracle(0)
            .expect("map 0")
            .walk(from, to, model.cost_profile(), None)
            .expect("sequential lazy walk must release transient pins instead of returning PinCapExceeded");
        assert!(
            matches!(outcome, WalkOutcome::Found(_)),
            "expected Found, got {outcome:?}"
        );
    }
}

#[test]
fn lazy_chained_fallback_releases_prior_link_pins_under_tight_cap() {
    let world = shared_corridor_3x1();
    let max_adt_file = world
        .files
        .iter()
        .map(|f| f.bytes)
        .max()
        .expect("at least one ADT");

    let probe_cache = stage_all_resident(world);
    let one_adt_resident = probe_cache.slot(0).expect("probe slot").resident_bytes() / 3;
    drop(probe_cache);

    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "small synthetic ADT file size fits cleanly in f64 and u64"
    )]
    let expected_one = ((max_adt_file as f64) * RESIDENT_BYTES_PER_FILE_BYTE).ceil() as u64;
    // Budget fits ~4 ADTs total -> pin_cap = budget / 2 fits 2 ADTs (< all 3 ADTs along the corridor).
    let unit = one_adt_resident.max(expected_one);
    let budget = unit.saturating_mul(4).saturating_add(4096);
    let cache = TileCache::new(
        RouterConfig {
            tile_budget_bytes: budget,
        },
        Arc::new(world.loader()),
    );
    assert_eq!(
        cache.set_residency(budget.saturating_mul(4)),
        Residency::Lazy
    );
    let (slot, _) = cache.build_slot(world.to_generation()).expect("build lazy");
    cache.swap(slot);

    let clock = ManualClock::new(0);
    let model = cost_model();

    let mut seed = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));
    let a = snap_must(&mut seed, &model, -225.0, -40.0, None, SnapRule::UserStop);
    let b = snap_must(&mut seed, &model, -225.0, -1540.0, None, SnapRule::UserStop);
    drop(seed);

    let mut req =
        NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000)).with_pools(8, 64);
    let outcome = req
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect(
            "chained fallback must release prior link pins instead of failing with PinCapExceeded",
        );

    let WalkOutcome::Found(edge) = outcome else {
        panic!("expected Found via chained fallback under tight pin cap, got {outcome:?}");
    };
    assert!(edge.approximate.is_some());
    assert!(req.stats().chained_fallbacks >= 1);
}

#[test]
fn disconnected_islands_skip_band_preload_in_lazy_mode() {
    let adts = [
        AdtKey { ax: 32, ay: 32 },
        AdtKey { ax: 33, ay: 32 },
        AdtKey { ax: 34, ay: 32 },
    ];
    let mut scene = SyntheticScene::new();
    // Island A inside (32, 32), Island M inside (33, 32), Island B inside (34, 32) separated by gaps.
    scene.floor(-400.0, -400.0, -100.0, -100.0, 0.0);
    scene.floor(-400.0, -900.0, -100.0, -600.0, 0.0);
    scene.floor(-400.0, -1450.0, -100.0, -1150.0, 0.0);
    let world = build_world(0, Generation(42), &adts, &scene);

    let cache = TileCache::new(
        RouterConfig {
            tile_budget_bytes: 128 * 1024 * 1024,
        },
        Arc::new(world.loader()),
    );
    // Do not call set_residency -> Lazy mode with generous budget so band_preload would load (33, 32).
    let (slot, report) = cache.build_slot(world.to_generation()).expect("build lazy");
    assert_eq!(report.adts_loaded, 0);
    cache.swap(slot);

    let clock = ManualClock::new(0);
    let model = cost_model();

    // Case 1: Cached handles in the same scope (fast-path skips locking and band_preload).
    let mut oracles = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));
    let a = snap_must(
        &mut oracles,
        &model,
        -250.0,
        -250.0,
        None,
        SnapRule::UserStop,
    );
    let b = snap_must(
        &mut oracles,
        &model,
        -250.0,
        -1300.0,
        None,
        SnapRule::UserStop,
    );
    let loaded_before_walk = oracles.stats().adts_loaded;
    let outcome = oracles
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("walk between disconnected islands");
    assert!(matches!(outcome, WalkOutcome::Absent { .. }));
    assert_eq!(
        oracles.stats().adts_loaded,
        loaded_before_walk,
        "cached-handle island mismatch must not load middle ADT"
    );

    // Case 2: Foreign handles in a fresh scope (resolves endpoints, checks WISL, skips band_preload).
    let mut fresh = NavOracles::new(&cache, &model, &clock, Deadline::after(&clock, 5_000));
    let outcome2 = fresh
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("foreign-handle walk between disconnected islands");
    assert!(matches!(outcome2, WalkOutcome::Absent { .. }));
    assert_eq!(
        fresh.stats().adts_loaded,
        0,
        "foreign-handle island mismatch must not run band_preload for middle ADT"
    );

    let slot_0 = cache.slot(0).expect("slot");
    assert!(slot_0.adt_file(AdtKey { ax: 33, ay: 32 }).is_some());
    // Also verify a fresh lazy cache with only endpoints preloaded leaves (33, 32) unloaded via Router health.
    let router_cache = TileCache::new(
        RouterConfig {
            tile_budget_bytes: 128 * 1024 * 1024,
        },
        Arc::new(world.loader()),
    );
    let (slot2, _) = router_cache
        .build_slot(world.to_generation())
        .expect("build lazy 2");
    router_cache.swap(slot2);
    let mut scope2 = NavOracles::new(
        &router_cache,
        &model,
        &clock,
        Deadline::after(&clock, 5_000),
    );
    let outcome3 = scope2
        .oracle(0)
        .expect("map 0")
        .walk(&a, &b, model.cost_profile(), None)
        .expect("fresh cache walk between disconnected islands");
    assert!(matches!(outcome3, WalkOutcome::Absent { .. }));
    assert_eq!(
        scope2.stats().adts_loaded,
        2,
        "only the 2 endpoint ADTs should load, never middle ADT (33, 32)"
    );
}
