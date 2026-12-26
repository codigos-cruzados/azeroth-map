//! U6 to U9 tests: lazy Dijkstra optimality over 500 seeded graphs, lexicographic orders and transfers,
//! edge-evaluation cap and resumption, and E9 proof table.

mod support;

use std::cell::RefCell;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, HashMap};

use navmesh::{Generation, WorldPoint};
use routedata::curated::{RouteFaction, RouteKind};
use router::api::ErrorCode;
use router::clock::Deadline;
use router::cost::{CostModel, DangerKey};
use router::edgecache::{EdgeCache, RequestEdges};
use router::model::{PlanStats, TerminalId, VariantKind};
use router::oracle::{UnknownReason, WalkOutcome};
use router::search::{
    EvalBudget, RouteEdge, SearchContext, SegmentFailure, SegmentRequest, search_segment,
};
use router::terminals::TerminalTable;

use support::{
    FakeOracle, FakeOracleSet, FakeSaferRegions, ManualClock, RegionTag, RouteDataBuilder,
    ScriptedExposure, SplitMix64, WalkScript, ZeroExposure, default_constants, default_options,
    default_profile, make_hop, make_stop, simple_walk_edge, snapped,
};

/// Reference Dijkstra over a fully-evaluated graph (used only by U6 as an independent oracle).
/// States are `(node_idx, arrived_by)` where `0 = Walk`, `1 = Flight`, `2 = Ride`.
fn reference_dijkstra(
    node_count: usize,
    walk_times: &HashMap<(usize, usize), f64>,
    flights: &[(usize, usize, f64)],
    board_s: f64,
    alight_s: f64,
    flight_connect_s: f64,
) -> Option<f64> {
    #[derive(Clone, Copy, PartialEq)]
    struct Entry(f64, usize, u8);
    impl Eq for Entry {}
    impl PartialOrd for Entry {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for Entry {
        fn cmp(&self, other: &Self) -> Ordering {
            self.0
                .total_cmp(&other.0)
                .then_with(|| self.1.cmp(&other.1))
                .then_with(|| self.2.cmp(&other.2))
        }
    }

    let mut heap: BinaryHeap<Reverse<Entry>> = BinaryHeap::new();
    let mut best: HashMap<(usize, u8), f64> = HashMap::new();
    heap.push(Reverse(Entry(0.0, 0, 0)));

    while let Some(Reverse(Entry(cost, u, mode))) = heap.pop() {
        if best.contains_key(&(u, mode)) {
            continue;
        }
        best.insert((u, mode), cost);
        if u == 1 {
            return Some(cost);
        }

        // Walk transitions (skip Walk -> terminal -> Walk, matching Fastest/Cheapest/Safer).
        let skip_terminal_walk = mode == 0 && u >= 2;
        if !skip_terminal_walk {
            let walk_transfer = if mode == 0 { 0.0 } else { alight_s };
            for v in 0..node_count {
                if v == u {
                    continue;
                }
                if let Some(&dur) = walk_times.get(&(u, v)) {
                    let next_cost = cost + walk_transfer + dur;
                    if !best.contains_key(&(v, 0)) {
                        heap.push(Reverse(Entry(next_cost, v, 0)));
                    }
                }
            }
        }

        // Flight transitions
        let flight_transfer = if mode == 1 { flight_connect_s } else { board_s };
        for &(from, to, dur) in flights {
            if from == u && !best.contains_key(&(to, 1)) {
                heap.push(Reverse(Entry(cost + flight_transfer + dur, to, 1)));
            }
        }
    }
    None
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "U6 seeded 500-graph equivalence test against reference Dijkstra"
)]
fn u6_lazy_search_equals_reference_dijkstra_on_500_seeded_random_graphs() {
    let constants = default_constants();
    let profile = default_profile();
    let options = default_options();
    let model = CostModel::new(&profile, &options, &constants, &[]).unwrap();

    for seed in 1_u64..=500 {
        let mut rng = SplitMix64::new(seed.wrapping_mul(0x517c_c1b7_2722_0a95));
        let num_terminals = 2 + rng.next_usize(5); // 2..=6 terminals

        let mut builder = RouteDataBuilder::new();
        let mut positions: Vec<WorldPoint> = Vec::with_capacity(2 + num_terminals);
        for _ in 0..(2 + num_terminals) {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "bounded test coordinates fit in f32"
            )]
            let pt = WorldPoint {
                x: (rng.next_f64() * 500.0) as f32,
                y: (rng.next_f64() * 500.0) as f32,
                z: 0.0,
            };
            positions.push(pt);
        }

        for i in 0..num_terminals {
            let pt = positions[2 + i];
            let id = u32::try_from(i + 1).unwrap();
            builder = builder.taxi_node(id, 0, f64::from(pt.x), f64::from(pt.y), 0.0, 0x1);
        }

        let mut ref_flights = Vec::new();
        let mut path_id = 1_u32;
        for i in 0..num_terminals {
            for j in 0..num_terminals {
                if i == j {
                    continue;
                }
                if rng.next_f64() < 0.35 {
                    let from_id = u32::try_from(i + 1).unwrap();
                    let to_id = u32::try_from(j + 1).unwrap();
                    let length_yd = 50.0 + rng.next_f64() * 300.0;
                    let delay_s = rng.next_f64() * 5.0;
                    builder = builder.taxi_path(path_id, from_id, to_id, 100, length_yd, delay_s);
                    let dur = length_yd / constants.flight_speed_yd_s.value + delay_s;
                    ref_flights.push((2 + i, 2 + j, dur));
                    path_id += 1;
                }
            }
        }

        let data = builder.build();
        let mut oracle = FakeOracle::new(0);
        let (table, _) = TerminalTable::build(&data, 0, &mut oracle, &model).unwrap();

        let start = snapped(0, positions[0].x, positions[0].y, 0.0, 1);
        let end = snapped(0, positions[1].x, positions[1].y, 0.0, 2);
        let mut handles: Vec<u64> = vec![start.handle, end.handle];
        for i in 0..num_terminals {
            let id = TerminalId::TaxiNode(u32::try_from(i + 1).unwrap());
            handles.push(table.get(&id).unwrap().at.handle);
        }

        let node_count = positions.len();
        let mut ref_walks = HashMap::new();
        for u in 0..node_count {
            for v in 0..node_count {
                if u == v {
                    continue;
                }
                if rng.next_f64() < 0.65 {
                    let lb = model.lower_bound_s(positions[u], positions[v]);
                    let factor = 1.0 + rng.next_f64() * 2.5;
                    let dur = lb * factor;
                    oracle.set_walk(
                        handles[u],
                        handles[v],
                        WalkOutcome::Found(simple_walk_edge(positions[u], positions[v], dur)),
                    );
                    ref_walks.insert((u, v), dur);
                }
            }
        }

        let expected = reference_dijkstra(
            node_count,
            &ref_walks,
            &ref_flights,
            constants.board_s.value,
            constants.alight_s.value,
            constants.flight_connect_s.value,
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
        let mut budget = EvalBudget::new(10_000);
        let mut stats = PlanStats::default();
        let result = search_segment(&ctx, &mut oracles, &mut budget, &mut stats, &req);

        match (expected, result) {
            (Some(ref_cost), Ok(route)) => {
                assert!(
                    (route.duration_s - ref_cost).abs() < 1e-6,
                    "seed {seed}: lazy={} ref={}",
                    route.duration_s,
                    ref_cost
                );
                assert!(!route.capped);
            }
            (None, Err(SegmentFailure::Unreachable { .. })) => {}
            (exp, got) => panic!("seed {seed}: mismatch expected={exp:?} got={got:?}"),
        }
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "U7 multi-variant lexicographic and transfer-cost integration test"
)]
fn u7_cheapest_safer_and_flight_connect_board_alight_transfers() {
    let constants = default_constants();
    // Map 0: start(0,0) -> taxi1(10,0) -> taxi2(100,0) -> taxi3(200,0) -> end(210,0)
    // Plus a free boat route from stop-a(15,0) to stop-b(195,0) (slower than flight, 0 fare).
    let data = RouteDataBuilder::new()
        .constants(constants.clone())
        .taxi_node(1, 0, 10.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 100.0, 0.0, 0.0, 0x1)
        .taxi_node(3, 0, 200.0, 0.0, 0.0, 0x1)
        .taxi_path(10, 1, 2, 50, 90.0, 0.0) // 90/30 = 3s, 50c
        .taxi_path(11, 2, 3, 50, 90.0, 0.0) // 90/30 = 3s, 50c
        .transport_route(
            "free-boat",
            RouteKind::Boat,
            RouteFaction::Neutral,
            0,
            None,
            vec![
                make_stop("a", 0, 15.0, 0.0, 0.0, 15.0),
                make_stop("b", 0, 195.0, 0.0, 0.0, 15.0),
            ],
            vec![make_hop("a", "b", 10.0, 20.0)], // 30s, 0c
        )
        .build();

    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();
    let mut oracle = FakeOracle::new(0);
    let (table, _) = TerminalTable::build(&data, 0, &mut oracle, &model).unwrap();

    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(0, 210.0, 0.0, 0.0, 2);
    let t1 = table.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
    let t3 = table.get(&TerminalId::TaxiNode(3)).unwrap().at.clone();
    let sa = table
        .get(&TerminalId::RouteStop {
            route_key: "free-boat".to_owned(),
            stop_key: "a".to_owned(),
        })
        .unwrap()
        .at
        .clone();
    let sb = table
        .get(&TerminalId::RouteStop {
            route_key: "free-boat".to_owned(),
            stop_key: "b".to_owned(),
        })
        .unwrap()
        .at
        .clone();

    // Direct walk is slow (50s) and dangerous (20s danger).
    oracle.set_walk(
        start.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, end.point, 50.0)),
    );
    // Walk to/from taxi nodes (2s each).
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
    // Walk to/from boat stops (3s each).
    oracle.set_walk(
        start.handle,
        sa.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, sa.point, 3.0)),
    );
    oracle.set_walk(
        sb.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(sb.point, end.point, 3.0)),
    );

    let mut exposure = ScriptedExposure::default();
    // Direct walk has 20s danger; boat arrival stop-b has 1 danger stop; flights have 0 danger.
    exposure.walk_danger.insert((0, 0, 210), 20.0);
    exposure.point_danger.insert((0, 195, 0), 1);

    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);
    let mut terminals = BTreeMap::new();
    terminals.insert(0, table);
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(0, Generation(1));
    let edge_cache = EdgeCache::new();
    let request_edges = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);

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

    // Fastest: start -> t1 (2s) + board(3) + flight10(3) + flight_connect(1.5) + flight11(3) + alight(2) + t3->end(2) = 16.5s, 100c
    let mut budget = EvalBudget::default();
    let mut stats = PlanStats::default();
    let fastest = search_segment(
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
    .unwrap();
    let expected_flight_time = 2.0
        + constants.board_s.value
        + 3.0
        + constants.flight_connect_s.value
        + 3.0
        + constants.alight_s.value
        + 2.0;
    assert!((fastest.duration_s - expected_flight_time).abs() < 1e-6);
    assert_eq!(fastest.fare_copper, 100);
    assert_eq!(fastest.edges.len(), 4);
    assert!(matches!(
        fastest.edges[1],
        RouteEdge::Flight { path_id: 10 }
    ));
    assert!(matches!(
        fastest.edges[2],
        RouteEdge::Flight { path_id: 11 }
    ));

    // Cheapest: 0 fare (boat = 3 + 3 + 30 + 2 + 3 = 41s < direct walk 50s -> prefers faster among equal 0 fares).
    let cheapest = search_segment(
        &ctx,
        &mut oracles,
        &mut budget,
        &mut stats,
        &SegmentRequest {
            index: 0,
            from: &start,
            to: &end,
            hearth: None,
            objective: VariantKind::Cheapest,
        },
    )
    .unwrap();
    let expected_boat_time = 3.0 + constants.board_s.value + 30.0 + constants.alight_s.value + 3.0;
    assert_eq!(cheapest.fare_copper, 0);
    assert!((cheapest.duration_s - expected_boat_time).abs() < 1e-6);
    assert!(matches!(
        cheapest.edges[1],
        RouteEdge::Ride {
            ref route_key,
            hop: 0
        } if route_key == "free-boat"
    ));

    // Safer: (0.0 danger_s, 0 danger_stops) via flight beats boat (0.0, 1) and direct walk (20.0, 0).
    let safer = search_segment(
        &ctx,
        &mut oracles,
        &mut budget,
        &mut stats,
        &SegmentRequest {
            index: 0,
            from: &start,
            to: &end,
            hearth: None,
            objective: VariantKind::Safer,
        },
    )
    .unwrap();
    assert!((safer.danger_s - 0.0).abs() < f64::EPSILON);
    assert_eq!(safer.danger_stops, 0);
    assert!((safer.duration_s - expected_flight_time).abs() < 1e-6);
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "U8 edge-cap, deferred-resumption and deadline-timeout integration test"
)]
fn u8_edge_cap_labels_capped_only_when_deferred_lower_and_resumes_past_cap_without_e9() {
    let constants = default_constants();
    // 3 taxi nodes on map 0; route via taxi 1->2->end exists, plus a cheaper direct walk that gets deferred.
    let data = RouteDataBuilder::new()
        .constants(constants.clone())
        .taxi_node(1, 0, 10.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 20.0, 0.0, 0.0, 0x1)
        .taxi_path(1, 1, 2, 10, 300.0, 0.0) // 10s flight
        .build();
    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();

    // Case A: cap = 2, deferred edge has lower LB than settled end -> capped = true.
    {
        let mut oracle = FakeOracle::new(0);
        let (table, _) = TerminalTable::build(&data, 0, &mut oracle, &model).unwrap();
        let start = snapped(0, 0.0, 0.0, 0.0, 1);
        let end = snapped(0, 100.0, 0.0, 0.0, 2);
        let t1 = table.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
        let t2 = table.get(&TerminalId::TaxiNode(2)).unwrap().at.clone();

        // start->t1 (LB ~1.43s) evaluated first (eval #1), t2->end evaluated second (eval #2).
        // start->end (LB ~14.28s) is deferred because cap=2 is hit before it, while settled flight route is > 25s!
        oracle.set_walk(
            start.handle,
            t1.handle,
            WalkOutcome::Found(simple_walk_edge(start.point, t1.point, 2.0)),
        );
        oracle.set_walk(
            t2.handle,
            end.handle,
            WalkOutcome::Found(simple_walk_edge(t2.point, end.point, 12.0)),
        );
        oracle.set_walk(
            start.handle,
            end.handle,
            WalkOutcome::Found(simple_walk_edge(start.point, end.point, 15.0)),
        );
        // Make t1->t2 and start->t2 absent so they don't interfere, or set cap=2.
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
        // With budget = 0, every walk edge is deferred, then queue empties and deferred edges resume past cap!
        let mut budget = EvalBudget::new(0);
        let mut stats = PlanStats::default();
        let route = search_segment(&ctx, &mut oracles, &mut budget, &mut stats, &req).unwrap();
        // Resumed past cap: found the optimal direct walk (15s), never returned E9!
        assert!((route.duration_s - 15.0).abs() < 1e-6);
        assert!(stats.edges_deferred > 0);
        assert!(stats.edge_evals > 0);
        assert_eq!(budget.used(), stats.edge_evals);
    }

    // Case B: budget = 2 where flight route settles at ~29s while deferred start->end has LB ~14.3s < 29s -> capped = true.
    {
        let data2 = RouteDataBuilder::new()
            .constants(constants.clone())
            .taxi_node(1, 0, 5.0, 0.0, 0.0, 0x1)
            .taxi_node(2, 0, 195.0, 0.0, 0.0, 0x1)
            .taxi_path(1, 1, 2, 10, 150.0, 0.0) // 5s flight
            .build();
        let mut oracle = FakeOracle::new(0);
        let (table, _) = TerminalTable::build(&data2, 0, &mut oracle, &model).unwrap();
        let start = snapped(0, 0.0, 0.0, 0.0, 1);
        let end = snapped(0, 200.0, 0.0, 0.0, 2);
        let t1 = table.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
        let t2 = table.get(&TerminalId::TaxiNode(2)).unwrap().at.clone();

        // start->t1 (LB=5/7=0.71s) -> eval #1 (1s)
        // t1->t2 via flight: 1 + 3 + 5 = 9s
        // t2->end (LB=5/7=0.71s, arrival LB=9+2+0.71=11.71s) -> eval #2 (20s -> arrival 31s)
        // start->end (LB=200/7=28.57s < 31s!) -> deferred at cap=2!
        // End settles at 31s while deferred start->end has LB 28.57s < 31s -> capped MUST be true!
        oracle.set_walk(
            start.handle,
            t1.handle,
            WalkOutcome::Found(simple_walk_edge(start.point, t1.point, 1.0)),
        );
        oracle.set_walk(
            t2.handle,
            end.handle,
            WalkOutcome::Found(simple_walk_edge(t2.point, end.point, 20.0)),
        );
        oracle.set_walk(
            start.handle,
            end.handle,
            WalkOutcome::Found(simple_walk_edge(start.point, end.point, 29.0)),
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

        let ctx = SearchContext {
            data: &data2,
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
        let mut budget = EvalBudget::new(2);
        let mut stats = PlanStats::default();
        let route = search_segment(&ctx, &mut oracles, &mut budget, &mut stats, &req).unwrap();
        assert!(route.capped, "deferred start->end had LB < settled end");
    }

    // Case C: deadline passes while resuming deferred edges -> E15 Timeout, never E9.
    {
        let mut oracle = FakeOracle::new(0);
        let (table, _) = TerminalTable::build(&data, 0, &mut oracle, &model).unwrap();
        let start = snapped(0, 0.0, 0.0, 0.0, 1);
        let end = snapped(0, 100.0, 0.0, 0.0, 2);
        let clock = ManualClock::new(0);
        // Advance clock past deadline on first walk evaluation.
        oracle.set_clock_step_ms(clock.clone(), 200);

        let mut oracles = FakeOracleSet::default();
        oracles.insert(oracle);
        let mut terminals = BTreeMap::new();
        terminals.insert(0, table);
        let mut nav_gens = BTreeMap::new();
        nav_gens.insert(0, Generation(1));
        let edge_cache = EdgeCache::new();
        let request_edges = RefCell::new(RequestEdges::new());
        let exposure = ZeroExposure;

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
            deadline: Deadline::after(&clock, 100),
        };
        let req = SegmentRequest {
            index: 0,
            from: &start,
            to: &end,
            hearth: None,
            objective: VariantKind::Fastest,
        };
        let mut budget = EvalBudget::new(0);
        let mut stats = PlanStats::default();
        let err = search_segment(&ctx, &mut oracles, &mut budget, &mut stats, &req).unwrap_err();
        assert_eq!(err, SegmentFailure::Timeout);
        let plan_err = err.into_plan_error(Some("req-1".to_owned()), 0);
        assert_eq!(plan_err.body.error, ErrorCode::RouteTimeout.as_str());
    }

    // Case D: cap reached with deferred edges still queued, all having lb_cost >= settled end cost -> capped = false.
    {
        let data3 = RouteDataBuilder::new()
            .constants(constants)
            .taxi_node(1, 0, 14.0, 0.0, 0.0, 0x1) // LB from start = 14/7 = 2.0s (equal to settled end)
            .taxi_node(2, 0, 100.0, 0.0, 0.0, 0x1) // LB from start = 100/7 ~ 14.29s (strictly greater)
            .build();
        let mut oracle = FakeOracle::new(0);
        let (table, _) = TerminalTable::build(&data3, 0, &mut oracle, &model).unwrap();
        let start = snapped(0, 0.0, 0.0, 0.0, 1);
        let end = snapped(0, 10.0, 0.0, 0.0, 2);

        // start->end (LB = 10/7 ~ 1.43s) is resumed first and settles end at 2.0s.
        // start->t1 (LB = 2.0s) and start->t2 (LB ~ 14.29s) remain deferred with lb_cost >= 2.0s.
        oracle.set_walk(
            start.handle,
            end.handle,
            WalkOutcome::Found(simple_walk_edge(start.point, end.point, 2.0)),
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

        let ctx = SearchContext {
            data: &data3,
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
        let mut budget = EvalBudget::new(0);
        let mut stats = PlanStats::default();
        let route = search_segment(&ctx, &mut oracles, &mut budget, &mut stats, &req).unwrap();
        assert!((route.duration_s - 2.0).abs() < 1e-6);
        assert!(stats.edges_deferred >= 2);
        assert!(
            !route.capped,
            "deferred edges all had lb_cost >= settled end cost"
        );
    }
}

#[test]
fn u9_proof_table_maps_outcomes_to_e9_e11_e12_e15_and_e17() {
    let constants = default_constants();
    let data = RouteDataBuilder::new().constants(constants.clone()).build();
    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();
    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(0, 100.0, 0.0, 0.0, 2);

    let run_with_script = |script: WalkScript| -> SegmentFailure {
        let mut oracle = FakeOracle::new(0);
        oracle.set_walk_script(start.handle, end.handle, RegionTag::None, script);
        let mut oracles = FakeOracleSet::default();
        oracles.insert(oracle);
        let terminals = BTreeMap::new();
        let mut nav_gens = BTreeMap::new();
        nav_gens.insert(0, Generation(1));
        let edge_cache = EdgeCache::new();
        let request_edges = RefCell::new(RequestEdges::new());
        let clock = ManualClock::new(0);
        let exposure = ZeroExposure;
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
        let mut stats = PlanStats::default();
        search_segment(&ctx, &mut oracles, &mut budget, &mut stats, &req).unwrap_err()
    };

    // All Absent -> E9 Unreachable with closestApproach and gapYd.
    let f_absent = run_with_script(WalkScript::Outcome(WalkOutcome::Absent {
        closest: Some(WorldPoint {
            x: 70.0,
            y: 0.0,
            z: 5.0,
        }),
    }));
    match &f_absent {
        SegmentFailure::Unreachable {
            closest: Some(pt),
            gap_yd: Some(gap),
        } => {
            assert!((pt.x - 70.0).abs() < 1e-6);
            assert!((gap - 30.0).abs() < 1e-6);
        }
        other => panic!("expected Unreachable with closestApproach, got {other:?}"),
    }
    let e9 = f_absent.into_plan_error(Some("r1".to_owned()), 0);
    assert_eq!(e9.status, 422);
    assert_eq!(e9.body.error, ErrorCode::Unreachable.as_str());

    // Unknown { NodePool } -> E15 RouteTimeout.
    let f_np = run_with_script(WalkScript::Outcome(WalkOutcome::Unknown {
        reason: UnknownReason::NodePool,
        closest: None,
    }));
    assert_eq!(f_np, SegmentFailure::Timeout);
    assert_eq!(
        f_np.into_plan_error(None, 0).body.error,
        ErrorCode::RouteTimeout.as_str()
    );

    // Unknown { Tiles } -> E12 NavmeshUnavailable.
    let f_tiles = run_with_script(WalkScript::Outcome(WalkOutcome::Unknown {
        reason: UnknownReason::Tiles,
        closest: None,
    }));
    assert_eq!(f_tiles, SegmentFailure::TilesUnavailable { map_id: 0 });
    assert_eq!(
        f_tiles.into_plan_error(None, 0).body.error,
        ErrorCode::NavmeshUnavailable.as_str()
    );

    // PinCapExceeded -> E11 RouteTooLarge.
    let f_pin = run_with_script(WalkScript::PinCapExceeded);
    assert_eq!(f_pin, SegmentFailure::TooLarge);
    assert_eq!(
        f_pin.into_plan_error(None, 0).body.error,
        ErrorCode::RouteTooLarge.as_str()
    );

    // Adapter error -> E17 InternalError.
    let f_adapter = run_with_script(WalkScript::AdapterError);
    assert!(matches!(f_adapter, SegmentFailure::Internal(_)));
    assert_eq!(
        f_adapter.into_plan_error(None, 0).body.error,
        ErrorCode::InternalError.as_str()
    );
}

#[test]
fn safer_falls_back_from_blocked_to_penalty_region_rule() {
    let constants = default_constants();
    let data = RouteDataBuilder::new().constants(constants.clone()).build();
    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();
    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(0, 70.0, 0.0, 0.0, 2);

    let mut oracle = FakeOracle::new(0);
    oracle.set_walk_script(
        start.handle,
        end.handle,
        RegionTag::Blocked,
        WalkScript::Outcome(WalkOutcome::Absent { closest: None }),
    );
    oracle.set_walk_script(
        start.handle,
        end.handle,
        RegionTag::Penalty,
        WalkScript::Outcome(WalkOutcome::Found(simple_walk_edge(
            start.point,
            end.point,
            18.0,
        ))),
    );

    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);
    let terminals = BTreeMap::new();
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(0, Generation(1));
    let edge_cache = EdgeCache::new();
    let request_edges = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;
    let regions = FakeSaferRegions::on_maps(
        DangerKey {
            faction_mask: 0x1,
            level: 20,
            enemy_hub_warnings: true,
        },
        &[0],
    );

    let ctx = SearchContext {
        data: &data,
        terminals: &terminals,
        nav_generations: &nav_gens,
        profile: &profile,
        cost: &model,
        safer_regions: Some(&regions),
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
        objective: VariantKind::Safer,
    };
    let mut budget = EvalBudget::default();
    let mut stats = PlanStats::default();
    let route = search_segment(&ctx, &mut oracles, &mut budget, &mut stats, &req).unwrap();
    assert!((route.duration_s - 18.0).abs() < 1e-6);
    assert_eq!(stats.edge_evals, 2); // blocked (Absent) then penalty (Found)
}

#[test]
fn hearthstone_crosses_maps_and_ground_only_forbids_hearthstone() {
    let constants = default_constants();
    let data = RouteDataBuilder::new().constants(constants.clone()).build();
    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();

    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let bind = snapped(1, 0.0, 0.0, 0.0, 2);
    let end = snapped(1, 70.0, 0.0, 0.0, 3);

    let map0_oracle = FakeOracle::new(0);
    let mut map1_oracle = FakeOracle::new(1);
    map1_oracle.set_walk(
        bind.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(bind.point, end.point, 10.0)),
    );

    let mut oracles = FakeOracleSet::default();
    oracles.insert(map0_oracle);
    oracles.insert(map1_oracle);
    let terminals = BTreeMap::new();
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(0, Generation(1));
    nav_gens.insert(1, Generation(1));
    let edge_cache = EdgeCache::new();
    let request_edges = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;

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

    let fastest = search_segment(
        &ctx,
        &mut oracles,
        &mut budget,
        &mut stats,
        &SegmentRequest {
            index: 0,
            from: &start,
            to: &end,
            hearth: Some(&bind),
            objective: VariantKind::Fastest,
        },
    )
    .unwrap();
    assert_eq!(fastest.edges.len(), 2);
    assert!(matches!(fastest.edges[0], RouteEdge::Hearth));
    assert!((fastest.duration_s - (constants.hearthstone_cast_s.value + 10.0)).abs() < 1e-6);

    let ground_err = search_segment(
        &ctx,
        &mut oracles,
        &mut budget,
        &mut stats,
        &SegmentRequest {
            index: 0,
            from: &start,
            to: &end,
            hearth: Some(&bind),
            objective: VariantKind::GroundOnly,
        },
    )
    .unwrap_err();
    assert!(matches!(ground_err, SegmentFailure::Unreachable { .. }));
}

#[test]
fn cheapest_skips_paid_taxi_walks_when_direct_walk_is_free_and_uses_paid_when_needed() {
    let constants = default_constants();
    let data = RouteDataBuilder::new()
        .constants(constants.clone())
        .taxi_node(1, 0, 10.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 990.0, 0.0, 0.0, 0x1)
        .taxi_path(10, 1, 2, 100, 980.0, 0.0)
        .build();
    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();
    let mut term_oracle = FakeOracle::new(0);
    let (table, _) = TerminalTable::build(&data, 0, &mut term_oracle, &model).unwrap();
    let mut terminals = BTreeMap::new();
    terminals.insert(0, table.clone());

    let t1 = table.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
    let t2 = table.get(&TerminalId::TaxiNode(2)).unwrap().at.clone();
    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(0, 1000.0, 0.0, 0.0, 2);
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(0, Generation(1));
    let edge_cache = EdgeCache::new();
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;

    let run_cheapest = |oracle: FakeOracle| {
        let mut oracles = FakeOracleSet::default();
        oracles.insert(oracle);
        let request_edges = RefCell::new(RequestEdges::new());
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
                objective: VariantKind::Cheapest,
            },
        )
        .expect("cheapest route");
        (route, stats)
    };

    // Case 1: Start -> End is walkable (0 fare) and Start -> t1 (10 yd) is much closer than
    // Start -> End (1000 yd). Cheapest must walk directly with 1 eval (never evaluating Start -> t1).
    let mut oracle_walkable = FakeOracle::new(0);
    oracle_walkable.set_walk(
        start.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, end.point, 200.0)),
    );
    oracle_walkable.set_walk(
        start.handle,
        t1.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, t1.point, 2.0)),
    );
    let (direct, direct_stats) = run_cheapest(oracle_walkable);
    assert_eq!(direct.fare_copper, 0);
    assert_eq!(direct_stats.edge_evals, 1);

    // Case 2: Start -> End is Absent, so Cheapest falls back to paid taxi node t1 -> t2 -> End.
    let mut oracle_flight_only = FakeOracle::new(0);
    oracle_flight_only.set_walk(
        start.handle,
        end.handle,
        WalkOutcome::Absent { closest: None },
    );
    oracle_flight_only.set_walk(
        start.handle,
        t1.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, t1.point, 2.0)),
    );
    oracle_flight_only.set_walk(
        t2.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(t2.point, end.point, 2.0)),
    );
    let (via_flight, _) = run_cheapest(oracle_flight_only);
    assert_eq!(via_flight.fare_copper, 100);
    assert_eq!(via_flight.edges.len(), 3);
}

#[test]
fn disconnected_cross_map_segment_fails_fast_without_walk_evals() {
    let constants = default_constants();
    let data = RouteDataBuilder::new()
        .constants(constants.clone())
        .taxi_node(1, 0, 50.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 200.0, 0.0, 0.0, 0x1)
        .taxi_node(3, 1, 50.0, 0.0, 0.0, 0x1)
        .taxi_path(10, 1, 2, 10, 150.0, 0.0)
        .build();
    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();

    let mut term_oracle0 = FakeOracle::new(0);
    let (table0, _) = TerminalTable::build(&data, 0, &mut term_oracle0, &model).unwrap();
    let mut term_oracle1 = FakeOracle::new(1);
    let (table1, _) = TerminalTable::build(&data, 1, &mut term_oracle1, &model).unwrap();
    let mut terminals = BTreeMap::new();
    terminals.insert(0, table0);
    terminals.insert(1, table1);

    let mut oracles = FakeOracleSet::default();
    oracles.insert(FakeOracle::new(0));
    oracles.insert(FakeOracle::new(1));
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(0, Generation(1));
    nav_gens.insert(1, Generation(1));
    let edge_cache = EdgeCache::new();
    let request_edges = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;

    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(1, 100.0, 0.0, 0.0, 2);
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
        deadline: Deadline::after(&clock, 30_000),
    };
    let mut budget = EvalBudget::default();
    let mut stats = PlanStats::default();
    let err = search_segment(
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
    .unwrap_err();
    assert_eq!(
        err,
        SegmentFailure::Unreachable {
            closest: None,
            gap_yd: None
        }
    );
    assert_eq!(stats.edge_evals, 0);
}

#[test]
fn fastest_skips_walk_terminal_walk_even_when_triangle_inequality_fails() {
    let constants = default_constants();
    let data = RouteDataBuilder::new()
        .constants(constants.clone())
        .taxi_node(1, 0, 50.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 200.0, 0.0, 0.0, 0x1)
        .taxi_path(1, 1, 2, 10, 1500.0, 0.0) // slow flight
        .build();
    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();
    let mut term_oracle = FakeOracle::new(0);
    let (table, _) = TerminalTable::build(&data, 0, &mut term_oracle, &model).unwrap();
    let mut terminals = BTreeMap::new();
    terminals.insert(0, table.clone());
    let t1 = table.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(0, 100.0, 0.0, 0.0, 2);

    // Non-metric synthetic durations: start->t1 (8s) + t1->end (8s) = 16s < direct start->end (30s).
    let mut oracle = FakeOracle::new(0);
    oracle.set_walk(
        start.handle,
        t1.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, t1.point, 8.0)),
    );
    oracle.set_walk(
        t1.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(t1.point, end.point, 8.0)),
    );
    oracle.set_walk(
        start.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, end.point, 30.0)),
    );

    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(0, Generation(1));
    let edge_cache = EdgeCache::new();
    let request_edges = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;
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
    .expect("fastest route");

    assert!((route.duration_s - 30.0).abs() < 1e-6);
    assert_eq!(route.edges.len(), 1);
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "verifies 1500 yd terminal walk cap, cross-map port preservation and direct end preservation"
)]
fn terminal_walk_pruning_enforces_radius_and_preserves_end_and_cross_map_ports() {
    let constants = default_constants();
    // Map 0:
    //   start (0, 0) -> flight t1(10, 0) -> t2(1000, 0) (arrived by Flight)
    //   t_far_non_port (2800, 0): 1800 yd from t2 (> 1500 yd), has same-map flight to end-ish t_dest (3000, 0)
    //   t_port (3200, 0): 2200 yd from t2 (> 1500 yd), HAS cross-map boat to map 1 -> MUST be preserved!
    //   t_near (1900, 0): 900 yd from t2 (<= 1500 yd), has same-map flight -> MUST be allowed!
    let data = RouteDataBuilder::new()
        .constants(constants.clone())
        .taxi_node(1, 0, 10.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 1000.0, 0.0, 0.0, 0x1)
        .taxi_node(3, 0, 1900.0, 0.0, 0.0, 0x1)
        .taxi_node(4, 0, 2800.0, 0.0, 0.0, 0x1)
        .taxi_node(5, 0, 3000.0, 0.0, 0.0, 0x1)
        .taxi_path(10, 1, 2, 0, 300.0, 0.0) // 10s
        .taxi_path(11, 3, 5, 0, 100.0, 0.0) // 3.3s
        .taxi_path(12, 4, 5, 0, 30.0, 0.0) // 1s
        .transport_route(
            "ferry",
            RouteKind::Boat,
            RouteFaction::Neutral,
            0,
            None,
            vec![
                make_stop("m0", 0, 3200.0, 0.0, 0.0, 20.0),
                make_stop("m1", 1, 10.0, 0.0, 0.0, 20.0),
            ],
            vec![make_hop("m0", "m1", 0.0, 5.0)],
        )
        .build();

    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();
    let mut term_o0 = FakeOracle::new(0);
    let (table0, _) = TerminalTable::build(&data, 0, &mut term_o0, &model).unwrap();
    let mut term_o1 = FakeOracle::new(1);
    let (table1, _) = TerminalTable::build(&data, 1, &mut term_o1, &model).unwrap();
    let mut terminals = BTreeMap::new();
    terminals.insert(0, table0.clone());
    terminals.insert(1, table1.clone());

    let t1 = table0.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
    let t2 = table0.get(&TerminalId::TaxiNode(2)).unwrap().at.clone();
    let t3 = table0.get(&TerminalId::TaxiNode(3)).unwrap().at.clone();
    let t4 = table0.get(&TerminalId::TaxiNode(4)).unwrap().at.clone();
    let t5 = table0.get(&TerminalId::TaxiNode(5)).unwrap().at.clone();
    let pm0 = table0
        .get(&TerminalId::RouteStop {
            route_key: "ferry".to_owned(),
            stop_key: "m0".to_owned(),
        })
        .unwrap()
        .at
        .clone();
    let pm1 = table1
        .get(&TerminalId::RouteStop {
            route_key: "ferry".to_owned(),
            stop_key: "m1".to_owned(),
        })
        .unwrap()
        .at
        .clone();

    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end_same_map = snapped(0, 3010.0, 0.0, 0.0, 2);
    let end_cross_map = snapped(1, 20.0, 0.0, 0.0, 3);

    // Case 1: t2 -> t4 (1800 yd, non-port) is pruned even though it is the only route via t4.
    {
        let mut o0 = FakeOracle::new(0);
        o0.set_walk(
            start.handle,
            t1.handle,
            WalkOutcome::Found(simple_walk_edge(start.point, t1.point, 2.0)),
        );
        o0.set_walk(
            t2.handle,
            t4.handle,
            WalkOutcome::Found(simple_walk_edge(t2.point, t4.point, 260.0)),
        );
        o0.set_walk(
            t5.handle,
            end_same_map.handle,
            WalkOutcome::Found(simple_walk_edge(t5.point, end_same_map.point, 2.0)),
        );
        let mut oracles = FakeOracleSet::default();
        oracles.insert(o0);
        oracles.insert(FakeOracle::new(1));
        let mut nav_gens = BTreeMap::new();
        nav_gens.insert(0, Generation(1));
        nav_gens.insert(1, Generation(1));
        let edge_cache = EdgeCache::new();
        let request_edges = RefCell::new(RequestEdges::new());
        let clock = ManualClock::new(0);
        let exposure = ZeroExposure;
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
        let err = search_segment(
            &ctx,
            &mut oracles,
            &mut budget,
            &mut stats,
            &SegmentRequest {
                index: 0,
                from: &start,
                to: &end_same_map,
                hearth: None,
                objective: VariantKind::Fastest,
            },
        )
        .unwrap_err();
        assert!(matches!(err, SegmentFailure::Unreachable { .. }));
    }

    // Case 2: t2 -> t3 (900 yd <= 1500) IS allowed and reaches end_same_map via t3->t5.
    {
        let mut o0 = FakeOracle::new(0);
        o0.set_walk(
            start.handle,
            t1.handle,
            WalkOutcome::Found(simple_walk_edge(start.point, t1.point, 2.0)),
        );
        o0.set_walk(
            t2.handle,
            t3.handle,
            WalkOutcome::Found(simple_walk_edge(t2.point, t3.point, 130.0)),
        );
        o0.set_walk(
            t5.handle,
            end_same_map.handle,
            WalkOutcome::Found(simple_walk_edge(t5.point, end_same_map.point, 2.0)),
        );
        let mut oracles = FakeOracleSet::default();
        oracles.insert(o0);
        oracles.insert(FakeOracle::new(1));
        let mut nav_gens = BTreeMap::new();
        nav_gens.insert(0, Generation(1));
        nav_gens.insert(1, Generation(1));
        let edge_cache = EdgeCache::new();
        let request_edges = RefCell::new(RequestEdges::new());
        let clock = ManualClock::new(0);
        let exposure = ZeroExposure;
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
                to: &end_same_map,
                hearth: None,
                objective: VariantKind::Fastest,
            },
        )
        .expect("route via nearby terminal t3");
        assert_eq!(route.edges.len(), 5);
    }

    // Case 3: t2 -> end_same_map (2010 yd > 1500) direct edge to `end` IS preserved.
    {
        let mut o0 = FakeOracle::new(0);
        o0.set_walk(
            start.handle,
            t1.handle,
            WalkOutcome::Found(simple_walk_edge(start.point, t1.point, 2.0)),
        );
        o0.set_walk(
            t2.handle,
            end_same_map.handle,
            WalkOutcome::Found(simple_walk_edge(t2.point, end_same_map.point, 290.0)),
        );
        let mut oracles = FakeOracleSet::default();
        oracles.insert(o0);
        oracles.insert(FakeOracle::new(1));
        let mut nav_gens = BTreeMap::new();
        nav_gens.insert(0, Generation(1));
        nav_gens.insert(1, Generation(1));
        let edge_cache = EdgeCache::new();
        let request_edges = RefCell::new(RequestEdges::new());
        let clock = ManualClock::new(0);
        let exposure = ZeroExposure;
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
                to: &end_same_map,
                hearth: None,
                objective: VariantKind::Fastest,
            },
        )
        .expect("direct walk from terminal t2 to end must be preserved");
        assert_eq!(route.edges.len(), 3);
    }

    // Case 4: t2 -> ferry m0 (2200 yd > 1500, cross-map port that already has t5 within 200 yd)
    // IS pruned on terminal-to-terminal walks, while start -> ferry m0 and ferry m0 -> end stay preserved.
    {
        let mut o0 = FakeOracle::new(0);
        o0.set_walk(
            start.handle,
            t1.handle,
            WalkOutcome::Found(simple_walk_edge(start.point, t1.point, 2.0)),
        );
        o0.set_walk(
            t2.handle,
            pm0.handle,
            WalkOutcome::Found(simple_walk_edge(t2.point, pm0.point, 320.0)),
        );
        let mut o1 = FakeOracle::new(1);
        o1.set_walk(
            pm1.handle,
            end_cross_map.handle,
            WalkOutcome::Found(simple_walk_edge(pm1.point, end_cross_map.point, 2.0)),
        );
        let mut oracles = FakeOracleSet::default();
        oracles.insert(o0);
        oracles.insert(o1);
        let mut nav_gens = BTreeMap::new();
        nav_gens.insert(0, Generation(1));
        nav_gens.insert(1, Generation(1));
        let edge_cache = EdgeCache::new();
        let request_edges = RefCell::new(RequestEdges::new());
        let clock = ManualClock::new(0);
        let exposure = ZeroExposure;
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
        let err = search_segment(
            &ctx,
            &mut oracles,
            &mut budget,
            &mut stats,
            &SegmentRequest {
                index: 0,
                from: &start,
                to: &end_cross_map,
                hearth: None,
                objective: VariantKind::Fastest,
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, SegmentFailure::Unreachable { .. }),
            "long terminal->cross_map_port (> 1500 yd) must be pruned when port has a near taxi"
        );
        assert_eq!(edge_cache.len(), 0);
    }

    // Case 5: direct start -> ferry m0 (3200 yd > 1500) and ferry m1 -> end stay preserved,
    // and t5 -> ferry m0 (200 yd <= 1500) stays preserved and persists in EdgeCache.
    {
        let mut o0 = FakeOracle::new(0);
        o0.set_walk(
            start.handle,
            pm0.handle,
            WalkOutcome::Found(simple_walk_edge(start.point, pm0.point, 460.0)),
        );
        let mut o1 = FakeOracle::new(1);
        o1.set_walk(
            pm1.handle,
            end_cross_map.handle,
            WalkOutcome::Found(simple_walk_edge(pm1.point, end_cross_map.point, 2.0)),
        );
        let mut oracles = FakeOracleSet::default();
        oracles.insert(o0);
        oracles.insert(o1);
        let mut nav_gens = BTreeMap::new();
        nav_gens.insert(0, Generation(1));
        nav_gens.insert(1, Generation(1));
        let edge_cache = EdgeCache::new();
        let request_edges = RefCell::new(RequestEdges::new());
        let clock = ManualClock::new(0);
        let exposure = ZeroExposure;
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
                to: &end_cross_map,
                hearth: None,
                objective: VariantKind::Fastest,
            },
        )
        .expect("direct start -> cross_map_port and port -> end must stay preserved");
        assert_eq!(route.edges.len(), 3);
    }

    // Case 6: remote cross-map port with zero taxis within 1500 yd preserves its single nearest
    // taxi within 2500 yd (2000 yd), while pruning a farther taxi (2400 yd).
    {
        let remote_data = RouteDataBuilder::new()
            .constants(constants.clone())
            .taxi_node(1, 0, 0.0, 0.0, 0.0, 0x1)
            .taxi_node(2, 0, 2_000.0, 0.0, 0.0, 0x1)
            .taxi_node(3, 0, 1_600.0, 0.0, 0.0, 0x1)
            .taxi_path(1, 1, 2, 0, 200.0, 0.0)
            .taxi_path(2, 1, 3, 0, 200.0, 0.0)
            .transport_route(
                "remote-ferry",
                RouteKind::Boat,
                RouteFaction::Neutral,
                0,
                None,
                vec![
                    make_stop("m0", 0, 4_000.0, 0.0, 0.0, 20.0),
                    make_stop("m1", 1, 0.0, 0.0, 0.0, 20.0),
                ],
                vec![make_hop("m0", "m1", 0.0, 5.0)],
            )
            .build();
        let mut o0_t = FakeOracle::new(0);
        let (rt0, _) = TerminalTable::build(&remote_data, 0, &mut o0_t, &model).unwrap();
        let mut o1_t = FakeOracle::new(1);
        let (rt1, _) = TerminalTable::build(&remote_data, 1, &mut o1_t, &model).unwrap();
        let mut r_terms = BTreeMap::new();
        r_terms.insert(0, rt0.clone());
        r_terms.insert(1, rt1.clone());
        let rt_n1 = rt0.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
        let rt_n2 = rt0.get(&TerminalId::TaxiNode(2)).unwrap().at.clone();
        let rt_n3 = rt0.get(&TerminalId::TaxiNode(3)).unwrap().at.clone();
        let rm0 = rt0
            .get(&TerminalId::RouteStop {
                route_key: "remote-ferry".to_owned(),
                stop_key: "m0".to_owned(),
            })
            .unwrap()
            .at
            .clone();
        let rm1 = rt1
            .get(&TerminalId::RouteStop {
                route_key: "remote-ferry".to_owned(),
                stop_key: "m1".to_owned(),
            })
            .unwrap()
            .at
            .clone();
        let r_start = snapped(0, -10.0, 0.0, 0.0, 10);
        let r_end = snapped(1, 10.0, 0.0, 0.0, 11);

        let mut o0 = FakeOracle::new(0);
        o0.set_walk(
            r_start.handle,
            rt_n1.handle,
            WalkOutcome::Found(simple_walk_edge(r_start.point, rt_n1.point, 2.0)),
        );
        // Nearest taxi (t2, 2000 yd from port) is preserved; farther taxi (t3, 2400 yd) is pruned.
        o0.set_walk(
            rt_n2.handle,
            rm0.handle,
            WalkOutcome::Found(simple_walk_edge(rt_n2.point, rm0.point, 290.0)),
        );
        o0.set_walk(
            rt_n3.handle,
            rm0.handle,
            WalkOutcome::Found(simple_walk_edge(rt_n3.point, rm0.point, 1.0)),
        );
        let mut o1 = FakeOracle::new(1);
        o1.set_walk(
            rm1.handle,
            r_end.handle,
            WalkOutcome::Found(simple_walk_edge(rm1.point, r_end.point, 2.0)),
        );
        let mut oracles = FakeOracleSet::default();
        oracles.insert(o0);
        oracles.insert(o1);
        let mut nav_gens = BTreeMap::new();
        nav_gens.insert(0, Generation(1));
        nav_gens.insert(1, Generation(1));
        let edge_cache = EdgeCache::new();
        let request_edges = RefCell::new(RequestEdges::new());
        let clock = ManualClock::new(0);
        let exposure = ZeroExposure;
        let ctx = SearchContext {
            data: &remote_data,
            terminals: &r_terms,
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
                from: &r_start,
                to: &r_end,
                hearth: None,
                objective: VariantKind::Fastest,
            },
        )
        .expect("single nearest taxi fallback within 2500 yd must connect remote port");
        assert!(matches!(route.edges[1], RouteEdge::Flight { path_id: 1 }));
        assert_eq!(route.edges.len(), 5);
    }
    let _ = pm1;
}

#[test]
fn cheapest_does_not_thrash_distant_cross_map_ports() {
    let constants = default_constants();
    // Map 0: start (0,0) -> paid flight t1(10,0)->t2(200,0) (100c) -> end(210,0)
    //        plus distant free cross-map port p0_a(5000,0) -> map 1 p1_a(0,0)
    //        and distant free cross-map port p0_b(10000,0) -> map 1 p1_b(5000,0)
    let data = RouteDataBuilder::new()
        .constants(constants.clone())
        .taxi_node(1, 0, 10.0, 0.0, 0.0, 0x1)
        .taxi_node(2, 0, 200.0, 0.0, 0.0, 0x1)
        .taxi_path(1, 1, 2, 100, 190.0, 0.0)
        .transport_route(
            "zep-a",
            RouteKind::Zeppelin,
            RouteFaction::Neutral,
            0,
            None,
            vec![
                make_stop("m0", 0, 5_000.0, 0.0, 0.0, 20.0),
                make_stop("m1", 1, 0.0, 0.0, 0.0, 20.0),
            ],
            vec![make_hop("m0", "m1", 0.0, 5.0)],
        )
        .transport_route(
            "zep-b",
            RouteKind::Zeppelin,
            RouteFaction::Neutral,
            0,
            None,
            vec![
                make_stop("m1", 1, 5_000.0, 0.0, 0.0, 20.0),
                make_stop("m0", 0, 10_000.0, 0.0, 0.0, 20.0),
            ],
            vec![make_hop("m1", "m0", 0.0, 5.0)],
        )
        .build();
    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();
    let mut o0_t = FakeOracle::new(0);
    let (t0, _) = TerminalTable::build(&data, 0, &mut o0_t, &model).unwrap();
    let mut o1_t = FakeOracle::new(1);
    let (t1_tbl, _) = TerminalTable::build(&data, 1, &mut o1_t, &model).unwrap();
    let mut terminals = BTreeMap::new();
    terminals.insert(0, t0.clone());
    terminals.insert(1, t1_tbl.clone());
    let n1 = t0.get(&TerminalId::TaxiNode(1)).unwrap().at.clone();
    let n2 = t0.get(&TerminalId::TaxiNode(2)).unwrap().at.clone();
    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(0, 210.0, 0.0, 0.0, 2);

    let mut o0 = FakeOracle::new(0);
    o0.set_walk(
        start.handle,
        n1.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, n1.point, 2.0)),
    );
    o0.set_walk(
        n2.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(n2.point, end.point, 2.0)),
    );
    // start->end is Absent so cheapest must fall back to the paid flight without walking to zep-a/zep-b.
    let mut oracles = FakeOracleSet::default();
    oracles.insert(o0);
    oracles.insert(FakeOracle::new(1));
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(0, Generation(1));
    nav_gens.insert(1, Generation(1));
    let edge_cache = EdgeCache::new();
    let request_edges = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;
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
            objective: VariantKind::Cheapest,
        },
    )
    .expect("cheapest must settle via paid flight");
    assert_eq!(route.fare_copper, 100);
    assert!(
        stats.edge_evals <= 4,
        "cheapest must not thrash distant cross-map ports, evals={}",
        stats.edge_evals
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "seeded 100-graph metric optimality equivalence test against reference Dijkstra"
)]
fn astar_matches_unconstrained_dijkstra_on_metric_graphs() {
    let constants = default_constants();
    let profile = default_profile();
    let options = default_options();
    let model = CostModel::new(&profile, &options, &constants, &[]).unwrap();

    for seed in 1_u64..=100 {
        let mut rng = SplitMix64::new(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let num_terminals = 3 + rng.next_usize(4);
        let mut builder = RouteDataBuilder::new();
        let mut positions: Vec<WorldPoint> = Vec::with_capacity(2 + num_terminals);
        for _ in 0..(2 + num_terminals) {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "bounded synthetic coordinates fit in f32"
            )]
            positions.push(WorldPoint {
                x: (rng.next_f64() * 800.0) as f32,
                y: (rng.next_f64() * 800.0) as f32,
                z: 0.0,
            });
        }
        for i in 0..num_terminals {
            let pt = positions[2 + i];
            let id = u32::try_from(i + 1).unwrap();
            builder = builder.taxi_node(id, 0, f64::from(pt.x), f64::from(pt.y), 0.0, 0x1);
        }
        let mut ref_flights = Vec::new();
        let mut path_id = 1_u32;
        for i in 0..num_terminals {
            for j in 0..num_terminals {
                if i != j && rng.next_f64() < 0.3 {
                    let dx = f64::from(positions[2 + j].x) - f64::from(positions[2 + i].x);
                    let dy = f64::from(positions[2 + j].y) - f64::from(positions[2 + i].y);
                    let length_yd = dx.hypot(dy);
                    builder = builder.taxi_path(
                        path_id,
                        u32::try_from(i + 1).unwrap(),
                        u32::try_from(j + 1).unwrap(),
                        0,
                        length_yd,
                        1.0,
                    );
                    ref_flights.push((
                        2 + i,
                        2 + j,
                        length_yd / constants.flight_speed_yd_s.value + 1.0,
                    ));
                    path_id += 1;
                }
            }
        }
        let data = builder.build();
        let mut oracle = FakeOracle::new(0);
        let (table, _) = TerminalTable::build(&data, 0, &mut oracle, &model).unwrap();
        let start = snapped(0, positions[0].x, positions[0].y, 0.0, 1);
        let end = snapped(0, positions[1].x, positions[1].y, 0.0, 2);
        let mut handles = vec![start.handle, end.handle];
        for i in 0..num_terminals {
            handles.push(
                table
                    .get(&TerminalId::TaxiNode(u32::try_from(i + 1).unwrap()))
                    .unwrap()
                    .at
                    .handle,
            );
        }
        // Complete metric walk graph (constant factor >= 1.0 obeys triangle inequality).
        let mut ref_walks = HashMap::new();
        for u in 0..positions.len() {
            for v in 0..positions.len() {
                if u == v {
                    continue;
                }
                let dur = model.lower_bound_s(positions[u], positions[v]) * 1.25;
                oracle.set_walk(
                    handles[u],
                    handles[v],
                    WalkOutcome::Found(simple_walk_edge(positions[u], positions[v], dur)),
                );
                ref_walks.insert((u, v), dur);
            }
        }

        let expected = reference_dijkstra(
            positions.len(),
            &ref_walks,
            &ref_flights,
            constants.board_s.value,
            constants.alight_s.value,
            constants.flight_connect_s.value,
        )
        .expect("complete metric graph is always reachable");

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
        let mut budget = EvalBudget::new(10_000);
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
        .expect("optimal metric route");
        assert!(
            (route.duration_s - expected).abs() < 1e-6,
            "seed {seed}: astar={} ref={expected}",
            route.duration_s
        );
    }
}

#[test]
fn astar_heuristic_guides_search_away_from_decoy_terminals() {
    let constants = default_constants();
    // start (0,0), end (600,0), 5 decoy terminals in negative X (-100..-500) that Dijkstra
    // would evaluate before start->end because they are closer to start than end is!
    let mut builder = RouteDataBuilder::new().constants(constants.clone());
    for i in 1_u32..=5 {
        builder = builder.taxi_node(i, 0, -f64::from(i) * 100.0, 0.0, 0.0, 0x1);
    }
    let data = builder.build();
    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();
    let mut term_oracle = FakeOracle::new(0);
    let (table, _) = TerminalTable::build(&data, 0, &mut term_oracle, &model).unwrap();
    let mut terminals = BTreeMap::new();
    terminals.insert(0, table);

    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(0, 600.0, 0.0, 0.0, 2);
    let mut oracle = FakeOracle::new(0);
    oracle.set_walk(
        start.handle,
        end.handle,
        WalkOutcome::Found(simple_walk_edge(start.point, end.point, 600.0 / 7.0)),
    );
    let mut oracles = FakeOracleSet::default();
    oracles.insert(oracle);
    let mut nav_gens = BTreeMap::new();
    nav_gens.insert(0, Generation(1));
    let edge_cache = EdgeCache::new();
    let request_edges = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;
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
    .expect("direct route");
    assert!((route.duration_s - 600.0 / 7.0).abs() < 1e-6);
    assert_eq!(
        stats.edge_evals, 1,
        "goal-directed A* must evaluate only start->end without probing behind-start decoys"
    );
}

#[test]
fn cross_map_ground_only_returns_unreachable_with_zero_evals() {
    let constants = default_constants();
    let data = RouteDataBuilder::new().constants(constants.clone()).build();
    let profile = default_profile();
    let model = CostModel::new(&profile, &default_options(), &constants, &[]).unwrap();
    let terminals = BTreeMap::new();
    let start = snapped(0, 0.0, 0.0, 0.0, 1);
    let end = snapped(1, 50.0, 0.0, 0.0, 2);
    let mut oracles = FakeOracleSet::default();
    oracles.insert(FakeOracle::new(0));
    oracles.insert(FakeOracle::new(1));
    let nav_gens = BTreeMap::from([(0, Generation(1)), (1, Generation(1))]);
    let edge_cache = EdgeCache::new();
    let request_edges = RefCell::new(RequestEdges::new());
    let clock = ManualClock::new(0);
    let exposure = ZeroExposure;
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
    let err = search_segment(
        &ctx,
        &mut oracles,
        &mut budget,
        &mut stats,
        &SegmentRequest {
            index: 0,
            from: &start,
            to: &end,
            hearth: None,
            objective: VariantKind::GroundOnly,
        },
    )
    .expect_err("cross-map groundOnly must fail immediately");
    assert_eq!(
        err,
        SegmentFailure::Unreachable {
            closest: None,
            gap_yd: None,
        }
    );
    assert_eq!(stats.edge_evals, 0);
    assert_eq!(stats.edges_deferred, 0);
}
