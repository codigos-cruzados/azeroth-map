//! `EdgeCache` unit tests: LRU entry and byte bounds, corner retrieval, generation drop and stop/bind exclusion.

mod support;

use std::cell::RefCell;
use std::collections::BTreeMap;

use navmesh::{Generation, WorldPoint};
use router::clock::Deadline;
use router::cost::{CostModel, RegionKey};
use router::edgecache::{
    EdgeCache, EdgeCacheKey, RequestEdges, SHORT_TERMINAL_WALK_MAX_YD, warm_short_terminal_edges,
};
use router::model::{PlanStats, TerminalId, VariantKind};
use router::oracle::WalkOutcome;
use router::search::{EvalBudget, SearchContext, SegmentRequest, search_segment};
use router::terminals::TerminalTable;

use support::{
    FakeOracle, FakeOracleSet, ManualClock, RouteDataBuilder, ZeroExposure, default_constants,
    default_options, default_profile, simple_walk_edge, snapped,
};

fn cache_key(
    map_id: u32,
    nav_gen: u64,
    route_gen: &str,
    from: u32,
    to: u32,
    cost_key: router::cost::CostKey,
) -> EdgeCacheKey {
    EdgeCacheKey {
        map_id,
        nav_generation: Generation(nav_gen),
        route_data_generation: route_gen.to_owned(),
        from: TerminalId::TaxiNode(from),
        to: TerminalId::TaxiNode(to),
        cost_key,
    }
}

#[test]
fn lru_enforces_entry_limit_and_refreshes_on_hit() {
    let constants = default_constants();
    let model = CostModel::for_terminals(&constants, &[]).unwrap();
    let ck = model.key(RegionKey::None);
    let cache = EdgeCache::with_limits(2, 1024 * 1024);

    let k1 = cache_key(0, 1, "gen1", 1, 2, ck);
    let k2 = cache_key(0, 1, "gen1", 2, 3, ck);
    let k3 = cache_key(0, 1, "gen1", 3, 4, ck);

    let e1 = simple_walk_edge(
        WorldPoint {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 10.0,
            y: 0.0,
            z: 0.0,
        },
        2.0,
    );
    let e2 = simple_walk_edge(
        WorldPoint {
            x: 10.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 20.0,
            y: 0.0,
            z: 0.0,
        },
        3.0,
    );
    let e3 = simple_walk_edge(
        WorldPoint {
            x: 20.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 30.0,
            y: 0.0,
            z: 0.0,
        },
        4.0,
    );

    cache.insert(k1.clone(), e1.clone());
    cache.insert(k2.clone(), e2.clone());
    assert_eq!(cache.len(), 2);

    // Hit k1 so k2 becomes the least recently used.
    let hit = cache.get(&k1).expect("k1 present");
    assert_eq!(hit.corners, e1.corners);
    assert!((hit.duration_s - 2.0).abs() < f64::EPSILON);

    // Inserting k3 evicts k2, keeping k1 and k3.
    cache.insert(k3.clone(), e3);
    assert_eq!(cache.len(), 2);
    assert!(cache.get(&k1).is_some());
    assert!(cache.get(&k2).is_none());
    assert!(cache.get(&k3).is_some());
}

#[test]
fn lru_enforces_byte_limit() {
    let constants = default_constants();
    let model = CostModel::for_terminals(&constants, &[]).unwrap();
    let ck = model.key(RegionKey::None);
    let probe_cache = EdgeCache::with_limits(10, 1024 * 1024);
    let k1 = cache_key(0, 1, "gen1", 1, 2, ck);
    let e1 = simple_walk_edge(
        WorldPoint {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 10.0,
            y: 0.0,
            z: 0.0,
        },
        2.0,
    );
    probe_cache.insert(k1.clone(), e1.clone());
    let one_entry_bytes = probe_cache.bytes();
    assert!(one_entry_bytes > 0);

    // Cap bytes to hold at most 1 entry even though max_entries is 10.
    let tight = EdgeCache::with_limits(10, one_entry_bytes + 1);
    let k2 = cache_key(0, 1, "gen1", 2, 3, ck);
    tight.insert(k1.clone(), e1.clone());
    tight.insert(k2.clone(), e1);
    assert_eq!(tight.len(), 1);
    assert!(tight.bytes() <= one_entry_bytes + 1);
    assert!(tight.get(&k1).is_none());
    assert!(tight.get(&k2).is_some());
}

#[test]
fn dropping_generation_removes_only_matching_entries() {
    let constants = default_constants();
    let model = CostModel::for_terminals(&constants, &[]).unwrap();
    let ck = model.key(RegionKey::None);
    let cache = EdgeCache::new();
    let edge = simple_walk_edge(
        WorldPoint {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 7.0,
            y: 0.0,
            z: 0.0,
        },
        1.0,
    );

    let k_m0_g1_r1 = cache_key(0, 1, "r1", 1, 2, ck);
    let k_m0_g2_r1 = cache_key(0, 2, "r1", 1, 2, ck);
    let k_m1_g1_r2 = cache_key(1, 1, "r2", 1, 2, ck);

    cache.insert(k_m0_g1_r1.clone(), edge.clone());
    cache.insert(k_m0_g2_r1.clone(), edge.clone());
    cache.insert(k_m1_g1_r2.clone(), edge);
    assert_eq!(cache.len(), 3);

    cache.drop_nav_generation(0, Generation(1));
    assert_eq!(cache.len(), 2);
    assert!(cache.get(&k_m0_g1_r1).is_none());
    assert!(cache.get(&k_m0_g2_r1).is_some());
    assert!(cache.get(&k_m1_g1_r2).is_some());

    cache.drop_route_data_generation("r1");
    assert_eq!(cache.len(), 1);
    assert!(cache.get(&k_m0_g2_r1).is_none());
    assert!(cache.get(&k_m1_g1_r2).is_some());

    // Also test drop_other_* and updating an existing RouteStop key in place.
    let rs_key = EdgeCacheKey {
        map_id: 1,
        nav_generation: Generation(2),
        route_data_generation: "r3".to_owned(),
        from: TerminalId::RouteStop {
            route_key: "boat".to_owned(),
            stop_key: "a".to_owned(),
        },
        to: TerminalId::RouteStop {
            route_key: "boat".to_owned(),
            stop_key: "b".to_owned(),
        },
        cost_key: ck,
    };
    let e_a = simple_walk_edge(
        WorldPoint {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 7.0,
            y: 0.0,
            z: 0.0,
        },
        1.0,
    );
    let e_b = simple_walk_edge(
        WorldPoint {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 14.0,
            y: 0.0,
            z: 0.0,
        },
        2.0,
    );
    cache.insert(rs_key.clone(), e_a);
    cache.insert(rs_key.clone(), e_b);
    assert!((cache.get(&rs_key).unwrap().duration_s - 2.0).abs() < f64::EPSILON);

    cache.drop_other_nav_generations(1, Generation(2));
    assert!(cache.get(&k_m1_g1_r2).is_none());
    assert!(cache.get(&rs_key).is_some());

    cache.drop_other_route_data_generations("r99");
    assert!(cache.is_empty());
}

#[test]
fn stop_and_bind_edges_are_never_inserted_into_edge_cache() {
    let data = RouteDataBuilder::new()
        .taxi_node(0, 0, 10.0, 0.0, 0.0, 0x1)
        .taxi_node(1, 0, 50.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 150.0, 0.0, 0.0, 0x1)
        .taxi_node(3, 0, 190.0, 0.0, 0.0, 0x1)
        .taxi_path(1, 0, 1, 0, 40.0, 0.0)
        .taxi_path(2, 2, 3, 0, 40.0, 0.0)
        .build();
    let constants = default_constants();
    let model = CostModel::new(&default_profile(), &default_options(), &constants, &[]).unwrap();

    let mut oracle = FakeOracle::new(0);
    let (table, _) = TerminalTable::build(&data, 0, &mut oracle, &model).unwrap();
    let t0 = table.get(&TerminalId::TaxiNode(0)).unwrap().at.clone();
    let t1 = table.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
    let t2 = table.get(&TerminalId::TaxiNode(2)).unwrap().at.clone();
    let t3 = table.get(&TerminalId::TaxiNode(3)).unwrap().at.clone();
    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(0, 200.0, 0.0, 0.0, 2);
    let bind = snapped(0, 100.0, 0.0, 0.0, 3);

    // Direct walk start->end is absent; route flies t0->t1, walks t1->t2 (short terminal-to-terminal
    // edge cached in EdgeCache), flies t2->t3, and walks t3->end (never Walk->terminal->Walk).
    oracle.set_walk(
        start.handle,
        t0.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, t0.point, 2.0)),
    );
    oracle.set_walk(
        t1.handle,
        t2.handle,
        WalkOutcome::Found(simple_walk_edge(t1.point, t2.point, 20.0)),
    );
    oracle.set_walk(
        t3.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(t3.point, end.point, 2.0)),
    );
    oracle.set_walk(
        bind.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(bind.point, end.point, 200.0)),
    );

    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);
    let mut terminals = BTreeMap::new();
    terminals.insert(0, table);
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(0, Generation(1));
    let edge_cache = EdgeCache::new();
    let request_edges = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;
    let profile = default_profile();

    let ctx = SearchContext {
        data: &data,
        terminals: &terminals,
        nav_generations: &nav_gens,
        profile: &profile,
        cost: &model,
        safer_regions: None,
        exposure: &exposure,
        edge_cache: &edge_cache,
        request_edges: &request_edges,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };
    let req = SegmentRequest {
        index: 0,
        from: &start,
        to: &end,
        hearth: Some(&bind),
        objective: VariantKind::Fastest,
    };
    let mut budget = EvalBudget::default();
    let mut stats = PlanStats::default();
    let route = search_segment(&ctx, &mut oracles, &mut budget, &mut stats, &req).unwrap();
    assert_eq!(route.edges.len(), 5);

    // Only the terminal-to-terminal edge (t1 -> t2) is in EdgeCache; stop/bind edges live in RequestEdges.
    assert_eq!(edge_cache.len(), 1);
    let t1_t2_key = EdgeCacheKey {
        map_id: 0,
        nav_generation: Generation(1),
        route_data_generation: data.generation().to_owned(),
        from: TerminalId::TaxiNode(1),
        to: TerminalId::TaxiNode(2),
        cost_key: model.key(RegionKey::None),
    };
    assert!(edge_cache.get(&t1_t2_key).is_some());
    assert!(!request_edges.borrow().is_empty());
}

#[test]
fn edge_cache_contains_checks_without_promoting_lru() {
    let constants = default_constants();
    let model = CostModel::for_terminals(&constants, &[]).unwrap();
    let ck = model.key(RegionKey::None);
    let cache = EdgeCache::with_limits(2, 1024 * 1024);
    let k1 = cache_key(0, 1, "g1", 1, 2, ck);
    let k2 = cache_key(0, 1, "g1", 2, 3, ck);
    let k3 = cache_key(0, 1, "g1", 3, 4, ck);
    let edge = simple_walk_edge(
        WorldPoint {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 10.0,
            y: 0.0,
            z: 0.0,
        },
        1.5,
    );
    cache.insert(k1.clone(), edge.clone());
    cache.insert(k2.clone(), edge.clone());
    // contains(k1) must not refresh k1, so inserting k3 still evicts k1.
    assert!(cache.contains(&k1));
    assert!(!cache.contains(&k3));
    cache.insert(k3.clone(), edge);
    assert!(!cache.contains(&k1));
    assert!(cache.contains(&k2));
    assert!(cache.contains(&k3));
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "verifies warming radius, pair cap, skipping existing entries and deadline stop together"
)]
fn warm_short_terminal_edges_respects_radius_cap_deadline_and_existing_entries() {
    assert!((SHORT_TERMINAL_WALK_MAX_YD - 1_500.0).abs() < f64::EPSILON);
    let data = RouteDataBuilder::new()
        .taxi_node(1, 0, 0.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 200.0, 0.0, 0.0, 0x1)
        .taxi_node(3, 0, 1_000.0, 0.0, 0.0, 0x1)
        .taxi_node(4, 0, 2_000.0, 0.0, 0.0, 0x1) // > 1500 yd from 1 and 2
        .build();
    let constants = default_constants();
    let model = CostModel::new(&default_profile(), &default_options(), &constants, &[]).unwrap();
    let mut oracle = FakeOracle::new(0);
    let (table, _) = TerminalTable::build(&data, 0, &mut oracle, &model).unwrap();
    let t1 = table.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
    let t2 = table.get(&TerminalId::TaxiNode(2)).unwrap().at.clone();
    let t3 = table.get(&TerminalId::TaxiNode(3)).unwrap().at.clone();
    let t4 = table.get(&TerminalId::TaxiNode(4)).unwrap().at.clone();

    oracle.set_walk(
        t1.handle,
        t2.handle,
        WalkOutcome::Found(simple_walk_edge(t1.point, t2.point, 30.0)),
    );
    oracle.set_walk(
        t2.handle,
        t1.handle,
        WalkOutcome::Found(simple_walk_edge(t2.point, t1.point, 30.0)),
    );
    oracle.set_walk(
        t2.handle,
        t3.handle,
        WalkOutcome::Found(simple_walk_edge(t2.point, t3.point, 120.0)),
    );
    oracle.set_walk(
        t3.handle,
        t4.handle,
        WalkOutcome::Found(simple_walk_edge(t3.point, t4.point, 150.0)),
    );

    let cache = EdgeCache::new();
    let clock = ManualClock::new(0);
    let deadline = Deadline::after(&clock, 5_000);

    // max_pairs == 0 performs no calls.
    assert_eq!(
        warm_short_terminal_edges(
            &cache,
            0,
            Generation(7),
            data.generation(),
            &table,
            &mut oracle,
            &model,
            0,
            &clock,
            deadline,
        )
        .unwrap(),
        0
    );

    // Nearest 2 pairs are (1, 2) and (2, 1) (200 yd each).
    let warmed = warm_short_terminal_edges(
        &cache,
        0,
        Generation(7),
        data.generation(),
        &table,
        &mut oracle,
        &model,
        2,
        &clock,
        deadline,
    )
    .unwrap();
    assert_eq!(warmed, 2);
    assert_eq!(cache.len(), 2);
    let calls_after_first = oracle.walk_calls;
    assert_eq!(calls_after_first, 2);

    // Second call skips the already-cached (1, 2) and (2, 1) and warms (2, 3) and (3, 4) (Absent pairs skipped).
    let warmed_more = warm_short_terminal_edges(
        &cache,
        0,
        Generation(7),
        data.generation(),
        &table,
        &mut oracle,
        &model,
        10,
        &clock,
        deadline,
    )
    .unwrap();
    assert_eq!(warmed_more, 2);
    assert_eq!(cache.len(), 4);

    // Expired deadline stops immediately with 0 warmed.
    let expired = Deadline::after(&clock, 10);
    clock.advance_ms(20);
    let warmed_expired = warm_short_terminal_edges(
        &cache,
        0,
        Generation(8),
        data.generation(),
        &table,
        &mut oracle,
        &model,
        10,
        &clock,
        expired,
    )
    .unwrap();
    assert_eq!(warmed_expired, 0);
}

#[test]
fn long_terminal_walk_not_persisted_in_edge_cache() {
    let data = RouteDataBuilder::new()
        .taxi_node(1, 0, 10.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 200.0, 0.0, 0.0, 0x1)
        .taxi_node(3, 0, 2_000.0, 0.0, 0.0, 0x1)
        .taxi_path(1, 1, 2, 0, 190.0, 0.0)
        .taxi_path(2, 2, 3, 0, 1_800.0, 0.0)
        .build();
    let constants = default_constants();
    let model = CostModel::new(&default_profile(), &default_options(), &constants, &[]).unwrap();
    let mut term_oracle = FakeOracle::new(0);
    let (table, _) = TerminalTable::build(&data, 0, &mut term_oracle, &model).unwrap();
    let t1 = table.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
    let t3 = table.get(&TerminalId::TaxiNode(3)).unwrap().at.clone();
    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(0, 2_010.0, 0.0, 0.0, 2);

    let mut oracle = FakeOracle::new(0);
    oracle.set_walk(
        start.handle,
        t1.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, t1.point, 2.0)),
    );
    oracle.set_walk(
        t3.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(t3.point, end.point, 2.0)),
    );
    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);
    let mut terminals = BTreeMap::new();
    terminals.insert(0, table);
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(0, Generation(1));
    let edge_cache = EdgeCache::new();
    let request_edges = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;
    let profile = default_profile();

    let ctx = SearchContext {
        data: &data,
        terminals: &terminals,
        nav_generations: &nav_gens,
        profile: &profile,
        cost: &model,
        safer_regions: None,
        exposure: &exposure,
        edge_cache: &edge_cache,
        request_edges: &request_edges,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };
    let mut budget = EvalBudget::default();
    let mut stats = PlanStats::default();
    let route = search_segment(
        &ctx,
        &mut oracles,
        &mut budget,
        &mut stats,
        &SegmentRequest {
            index: 0,
            from: &start,
            to: &end,
            hearth: None,
            objective: VariantKind::Fastest,
        },
    )
    .expect("route via flights");
    assert_eq!(route.edges.len(), 4);
    assert_eq!(edge_cache.len(), 0);
    assert!(!request_edges.borrow().is_empty());
}

#[test]
fn short_absent_terminal_walk_stays_in_request_edges_only() {
    let constants = default_constants();
    let model = CostModel::new(&default_profile(), &default_options(), &constants, &[]).unwrap();
    let short_data = RouteDataBuilder::new()
        .taxi_node(1, 0, 10.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 200.0, 0.0, 0.0, 0x1)
        .taxi_node(3, 0, 500.0, 0.0, 0.0, 0x1)
        .taxi_path(1, 1, 2, 0, 190.0, 0.0)
        .taxi_path(2, 2, 3, 0, 3_000.0, 0.0) // slow flight so t2->t3 walk (300 yd <= 1500) is tried first
        .build();
    let mut short_term_o = FakeOracle::new(0);
    let (short_table, _) = TerminalTable::build(&short_data, 0, &mut short_term_o, &model).unwrap();
    let st1 = short_table
        .get(&TerminalId::TaxiNode(1))
        .unwrap()
        .at
        .clone();
    let st2 = short_table
        .get(&TerminalId::TaxiNode(2))
        .unwrap()
        .at
        .clone();
    let st3 = short_table
        .get(&TerminalId::TaxiNode(3))
        .unwrap()
        .at
        .clone();
    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let short_end = snapped(0, 510.0, 0.0, 0.0, 20);
    let mut o2 = FakeOracle::new(0);
    o2.set_walk(
        start.handle,
        st1.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, st1.point, 2.0)),
    );
    o2.set_walk(
        st2.handle,
        st3.handle,
        WalkOutcome::Absent { closest: None },
    );
    o2.set_walk(
        st3.handle,
        short_end.handle,
        WalkOutcome::Found(simple_walk_edge(st3.point, short_end.point, 2.0)),
    );
    let mut oracles2 = FakeOracleSet::default();
    oracles2.insert(o2);
    let mut short_terminals = BTreeMap::new();
    short_terminals.insert(0, short_table);
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(0, Generation(1));
    let edge_cache = EdgeCache::new();
    let req_edges2 = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;
    let profile = default_profile();
    let ctx2 = SearchContext {
        data: &short_data,
        terminals: &short_terminals,
        nav_generations: &nav_gens,
        profile: &profile,
        cost: &model,
        safer_regions: None,
        exposure: &exposure,
        edge_cache: &edge_cache,
        request_edges: &req_edges2,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };
    let mut budget2 = EvalBudget::default();
    let mut stats2 = PlanStats::default();
    let route = search_segment(
        &ctx2,
        &mut oracles2,
        &mut budget2,
        &mut stats2,
        &SegmentRequest {
            index: 0,
            from: &start,
            to: &short_end,
            hearth: None,
            objective: VariantKind::Fastest,
        },
    )
    .expect("route via slow flight after Absent short walk");
    assert_eq!(route.edges.len(), 4);
    assert_eq!(edge_cache.len(), 0);
    assert!(!req_edges2.borrow().is_empty());
}

#[test]
fn missing_nav_gen_uses_request_edges_for_short_terminal_walk() {
    let data = RouteDataBuilder::new()
        .taxi_node(0, 0, 10.0, 0.0, 0.0, 0x1)
        .taxi_node(1, 0, 50.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 150.0, 0.0, 0.0, 0x1)
        .taxi_node(3, 0, 190.0, 0.0, 0.0, 0x1)
        .taxi_path(1, 0, 1, 0, 40.0, 0.0)
        .taxi_path(2, 2, 3, 0, 40.0, 0.0)
        .build();
    let constants = default_constants();
    let model = CostModel::new(&default_profile(), &default_options(), &constants, &[]).unwrap();
    let mut term_oracle = FakeOracle::new(0);
    let (table, _) = TerminalTable::build(&data, 0, &mut term_oracle, &model).unwrap();
    let t0 = table.get(&TerminalId::TaxiNode(0)).unwrap().at.clone();
    let t1 = table.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
    let t2 = table.get(&TerminalId::TaxiNode(2)).unwrap().at.clone();
    let t3 = table.get(&TerminalId::TaxiNode(3)).unwrap().at.clone();
    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(0, 200.0, 0.0, 0.0, 2);

    let mut oracle = FakeOracle::new(0);
    oracle.set_walk(
        start.handle,
        t0.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, t0.point, 2.0)),
    );
    oracle.set_walk(
        t1.handle,
        t2.handle,
        WalkOutcome::Found(simple_walk_edge(t1.point, t2.point, 20.0)),
    );
    oracle.set_walk(
        t3.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(t3.point, end.point, 2.0)),
    );
    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);
    let mut terminals = BTreeMap::new();
    terminals.insert(0, table);
    let nav_gens = BTreeMap::new(); // intentionally absent
    let edge_cache = EdgeCache::new();
    let request_edges = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;
    let profile = default_profile();
    let ctx = SearchContext {
        data: &data,
        terminals: &terminals,
        nav_generations: &nav_gens,
        profile: &profile,
        cost: &model,
        safer_regions: None,
        exposure: &exposure,
        edge_cache: &edge_cache,
        request_edges: &request_edges,
        clock: &clock,
        deadline: Deadline::after(&clock, 5_000),
    };
    let req = SegmentRequest {
        index: 0,
        from: &start,
        to: &end,
        hearth: None,
        objective: VariantKind::Fastest,
    };
    let mut budget = EvalBudget::default();
    let mut first_stats = PlanStats::default();
    let first = search_segment(&ctx, &mut oracles, &mut budget, &mut first_stats, &req).unwrap();
    assert_eq!(first.edges.len(), 5);
    assert_eq!(edge_cache.len(), 0);
    let first_evals = first_stats.edge_evals;
    assert!(first_evals > 0);

    // Second call with the same RequestEdges must hit RequestEdges instead of re-evaluating.
    let mut second_stats = PlanStats::default();
    let second = search_segment(&ctx, &mut oracles, &mut budget, &mut second_stats, &req).unwrap();
    assert_eq!(second.edges.len(), 5);
    assert_eq!(second_stats.edge_evals, 0);
    assert!(second_stats.cache_hits > 0);
}
