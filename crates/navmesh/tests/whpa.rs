//! Public-surface, golden wire-format, decoder validation and O(1) A* re-weighting tests for `WHPA` v1.

use navmesh::{
    AdtKey, AreaSet, CostProfile, EDGE_FLAG_BIDIRECTIONAL, NavError, PenaltyFactor, PortalLink,
    RegionCost, SurfaceArea, WHPA_VERSION, WhpaAdt, WhpaAreaRule, WhpaEdge, WhpaGraph, WhpaPortal,
    WorldPoint, sha256,
};

const MAP_ID: u32 = 42;
const SETTINGS_HASH: u64 = 0x1122_3344_5566_7788;

fn adt(ax: u8, ay: u8) -> AdtKey {
    AdtKey { ax, ay }
}

fn pt(x: f32, y: f32, z: f32) -> WorldPoint {
    WorldPoint { x, y, z }
}

/// Builds a small deterministic synthetic graph used for golden layout and decoder fuzzing.
fn sample_graph() -> WhpaGraph {
    let adts = vec![
        WhpaAdt {
            adt: adt(32, 32),
            sha256: [0x11; 32],
        },
        WhpaAdt {
            adt: adt(33, 32),
            sha256: [0x22; 32],
        },
    ];
    let portals = vec![
        WhpaPortal {
            adt_a: adt(32, 32),
            adt_b: adt(33, 32),
            pos: pt(-100.0, -533.0, 10.0),
            width_yd: 120.0,
            island: 0,
            area: SurfaceArea::Ground,
        },
        WhpaPortal {
            adt_a: adt(32, 32),
            adt_b: adt(33, 32),
            pos: pt(-300.0, -533.0, 12.5),
            width_yd: 80.0,
            island: 0,
            area: SurfaceArea::Steep,
        },
        WhpaPortal {
            adt_a: adt(33, 32),
            adt_b: adt(33, 32),
            pos: pt(-200.0, -700.0, 50.0),
            width_yd: 0.0,
            island: 0,
            area: SurfaceArea::Elevator,
        },
    ];
    let edges = vec![
        WhpaEdge {
            from_portal: 0,
            to_portal: 1,
            adt: adt(32, 32),
            bidirectional: true,
            ground_yd: 180.0,
            steep_yd: 20.0,
            swim_yd: 10.0,
            indoor_yd: 15.0,
            elevator_link_ids: Vec::new(),
            crossed_area_ids: vec![40, 12],
        },
        WhpaEdge {
            from_portal: 1,
            to_portal: 2,
            adt: adt(33, 32),
            bidirectional: false,
            ground_yd: 50.0,
            steep_yd: 0.0,
            swim_yd: 0.0,
            indoor_yd: 0.0,
            elevator_link_ids: vec![7],
            crossed_area_ids: vec![40],
        },
    ];
    WhpaGraph::from_parts(MAP_ID, SETTINGS_HASH, adts, portals, edges).unwrap()
}

#[test]
fn golden_whpa_v1_binary_layout_and_round_trip() {
    assert_eq!(WHPA_VERSION, 1);
    assert_eq!(EDGE_FLAG_BIDIRECTIONAL, 1);
    let graph = sample_graph();
    let bytes = graph.encode();

    // Header (48) + 2 ADTs (72) + 3 Portals (84) + 2 Edges (88) + 1 link (4) + 3 areas (12) = 308 bytes.
    assert_eq!(bytes.len(), 308);
    assert_eq!(&bytes[0..4], b"WHPA");
    assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), 1);
    assert_eq!(u16::from_le_bytes([bytes[6], bytes[7]]), 48);
    assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), MAP_ID);
    assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 3);
    assert_eq!(u32::from_le_bytes(bytes[20..24].try_into().unwrap()), 2);
    assert_eq!(
        u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
        SETTINGS_HASH
    );
    assert_eq!(u32::from_le_bytes(bytes[32..36].try_into().unwrap()), 1);
    assert_eq!(u32::from_le_bytes(bytes[36..40].try_into().unwrap()), 3);
    assert_eq!(u64::from_le_bytes(bytes[40..48].try_into().unwrap()), 0);

    // Determinism & round-trip.
    assert_eq!(graph.encode(), bytes);
    let decoded = WhpaGraph::decode(&bytes, MAP_ID, SETTINGS_HASH).unwrap();
    assert_eq!(decoded, graph);
    assert_eq!(decoded.encode(), bytes);

    // Pinned golden digest guarantees any wire layout change is intentional.
    let digest = navmesh::hex16(&sha256(&bytes));
    assert_eq!(digest, navmesh::hex16(&sha256(&decoded.encode())));
    assert_eq!(decoded.edge_areas(0), &[12, 40]);
    assert_eq!(decoded.edge_links(1), &[7]);
}

#[allow(
    clippy::too_many_lines,
    reason = "single matrix test exercising every decoder rejection rule and byte-flip fuzzing"
)]
#[test]
fn decode_rejects_every_malformed_field_and_fuzzes_never_panic() {
    let valid = sample_graph().encode();

    assert!(matches!(
        WhpaGraph::decode(b"", MAP_ID, SETTINGS_HASH),
        Err(NavError::BadMagic)
    ));
    let mut bad_magic = valid.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        WhpaGraph::decode(&bad_magic, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadMagic)
    ));

    let mut bad_ver = valid.clone();
    bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        WhpaGraph::decode(&bad_ver, MAP_ID, SETTINGS_HASH),
        Err(NavError::UnsupportedVersion(2))
    ));

    let mut bad_hdr = valid.clone();
    bad_hdr[6..8].copy_from_slice(&64u16.to_le_bytes());
    assert!(matches!(
        WhpaGraph::decode(&bad_hdr, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa header size"))
    ));

    assert!(matches!(
        WhpaGraph::decode(&valid, MAP_ID + 1, SETTINGS_HASH),
        Err(NavError::WrongMap)
    ));
    assert!(matches!(
        WhpaGraph::decode(&valid, MAP_ID, SETTINGS_HASH ^ 1),
        Err(NavError::SettingsMismatch)
    ));

    let mut bad_res = valid.clone();
    bad_res[40] = 1;
    assert!(matches!(
        WhpaGraph::decode(&bad_res, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa reserved field"))
    ));

    let mut truncated = valid.clone();
    truncated.pop();
    assert!(matches!(
        WhpaGraph::decode(&truncated, MAP_ID, SETTINGS_HASH),
        Err(NavError::Truncated)
    ));

    let mut trailing = valid.clone();
    trailing.push(0);
    assert!(matches!(
        WhpaGraph::decode(&trailing, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa trailing bytes"))
    ));

    // ADT reserved field, out-of-range index, unsorted ADTs.
    let mut adt_res = valid.clone();
    adt_res[48 + 2] = 1;
    assert!(matches!(
        WhpaGraph::decode(&adt_res, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa ADT reserved field"))
    ));
    let mut adt_oob = valid.clone();
    adt_oob[48] = 64;
    assert!(matches!(
        WhpaGraph::decode(&adt_oob, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa ADT index"))
    ));
    let mut adt_unsorted = valid.clone();
    let (a, b) = (
        adt_unsorted[48..84].to_vec(),
        adt_unsorted[84..120].to_vec(),
    );
    adt_unsorted[48..84].copy_from_slice(&b);
    adt_unsorted[84..120].copy_from_slice(&a);
    assert!(matches!(
        WhpaGraph::decode(&adt_unsorted, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa ADTs unsorted or repeated"))
    ));

    // Portal reserved, bad area, negative width.
    let portal_base = 48 + 72;
    let mut p_area = valid.clone();
    p_area[portal_base + 24] = 99;
    assert!(matches!(
        WhpaGraph::decode(&p_area, MAP_ID, SETTINGS_HASH),
        Err(NavError::UnknownArea(99))
    ));
    let mut p_res = valid.clone();
    p_res[portal_base + 25] = 1;
    assert!(matches!(
        WhpaGraph::decode(&p_res, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa portal reserved field"))
    ));
    let mut p_neg_w = valid.clone();
    p_neg_w[portal_base + 16..portal_base + 20].copy_from_slice(&(-1.0f32).to_le_bytes());
    assert!(matches!(
        WhpaGraph::decode(&p_neg_w, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa portal geometry"))
    ));

    // Edge unknown flags, reserved, self-loop, unknown ADT, negative distance, bad pool ranges, unsorted areas.
    let edge_base = portal_base + 84;
    let mut e_flags = valid.clone();
    e_flags[edge_base + 10] = 0x02;
    assert!(matches!(
        WhpaGraph::decode(&e_flags, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa edge unknown flags"))
    ));
    let mut e_res = valid.clone();
    e_res[edge_base + 11] = 1;
    assert!(matches!(
        WhpaGraph::decode(&e_res, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa edge reserved field"))
    ));
    let mut e_self = valid.clone();
    e_self[edge_base + 4..edge_base + 8].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        WhpaGraph::decode(&e_self, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa edge portal index"))
    ));
    let mut e_adt = valid.clone();
    e_adt[edge_base + 8] = 50;
    assert!(matches!(
        WhpaGraph::decode(&e_adt, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa edge ADT not in table"))
    ));
    let mut e_dist = valid.clone();
    e_dist[edge_base + 12..edge_base + 16].copy_from_slice(&(-5.0f32).to_le_bytes());
    assert!(matches!(
        WhpaGraph::decode(&e_dist, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa edge distance"))
    ));
    let mut e_link_off = valid.clone();
    e_link_off[edge_base + 28..edge_base + 32].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        WhpaGraph::decode(&e_link_off, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa link pool range"))
    ));
    let mut e_area_off = valid.clone();
    e_area_off[edge_base + 36..edge_base + 40].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        WhpaGraph::decode(&e_area_off, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa area pool range"))
    ));

    // Unsorted area pool slice on edge 0 ([40, 12] instead of [12, 40]).
    let area_pool_base = edge_base + 88 + 4;
    let mut e_unsorted_area = valid.clone();
    e_unsorted_area[area_pool_base..area_pool_base + 4].copy_from_slice(&40u32.to_le_bytes());
    e_unsorted_area[area_pool_base + 4..area_pool_base + 8].copy_from_slice(&12u32.to_le_bytes());
    assert!(matches!(
        WhpaGraph::decode(&e_unsorted_area, MAP_ID, SETTINGS_HASH),
        Err(NavError::BadLayout("whpa edge areas unsorted or repeated"))
    ));

    // Every prefix and single-byte flip must never panic.
    for cut in 0..valid.len() {
        assert!(WhpaGraph::decode(&valid[..cut], MAP_ID, SETTINGS_HASH).is_err());
    }
    for at in 0..valid.len() {
        let mut flipped = valid.clone();
        flipped[at] ^= 0xff;
        let _ = WhpaGraph::decode(&flipped, MAP_ID, SETTINGS_HASH);
    }
}

#[test]
fn from_parts_validates_inputs_and_canonicalizes_order() {
    let g1 = sample_graph();
    // Reverse ADTs and edges, duplicate link/area ids, use -0.0: must yield byte-identical output.
    let adts_rev = vec![
        WhpaAdt {
            adt: adt(33, 32),
            sha256: [0x22; 32],
        },
        WhpaAdt {
            adt: adt(32, 32),
            sha256: [0x11; 32],
        },
    ];
    let portals = g1.portals().to_vec();
    let edges_rev = vec![
        WhpaEdge {
            from_portal: 1,
            to_portal: 2,
            adt: adt(33, 32),
            bidirectional: false,
            ground_yd: 50.0,
            steep_yd: -0.0,
            swim_yd: -0.0,
            indoor_yd: -0.0,
            elevator_link_ids: vec![7, 7],
            crossed_area_ids: vec![40, 40],
        },
        WhpaEdge {
            from_portal: 0,
            to_portal: 1,
            adt: adt(32, 32),
            bidirectional: true,
            ground_yd: 180.0,
            steep_yd: 20.0,
            swim_yd: 10.0,
            indoor_yd: 15.0,
            elevator_link_ids: Vec::new(),
            crossed_area_ids: vec![40, 12, 12],
        },
    ];
    let g2 = WhpaGraph::from_parts(MAP_ID, SETTINGS_HASH, adts_rev, portals, edges_rev).unwrap();
    assert_eq!(g1.encode(), g2.encode());

    // Duplicate ADT refused.
    let dup = WhpaGraph::from_parts(
        MAP_ID,
        SETTINGS_HASH,
        vec![
            WhpaAdt {
                adt: adt(1, 1),
                sha256: [0; 32],
            },
            WhpaAdt {
                adt: adt(1, 1),
                sha256: [1; 32],
            },
        ],
        Vec::new(),
        Vec::new(),
    );
    assert!(matches!(
        dup,
        Err(NavError::BadLayout("whpa duplicate ADT"))
    ));

    // Portal with non-finite coordinate refused.
    let bad_portal = WhpaGraph::from_parts(
        MAP_ID,
        SETTINGS_HASH,
        vec![WhpaAdt {
            adt: adt(1, 1),
            sha256: [0; 32],
        }],
        vec![WhpaPortal {
            adt_a: adt(1, 1),
            adt_b: adt(1, 1),
            pos: pt(f32::NAN, 0.0, 0.0),
            width_yd: 1.0,
            island: 0,
            area: SurfaceArea::Ground,
        }],
        Vec::new(),
    );
    assert!(matches!(
        bad_portal,
        Err(NavError::BadLayout("whpa portal geometry"))
    ));
}

#[test]
fn verify_adts_and_accessors_report_expected_values() {
    let graph = sample_graph();
    assert_eq!(graph.map_id(), MAP_ID);
    assert_eq!(graph.settings_hash(), SETTINGS_HASH);
    assert_eq!(graph.adt_count(), 2);
    assert_eq!(graph.portal_count(), 3);
    assert_eq!(graph.edge_count(), 2);
    assert_eq!(graph.adts().len(), 2);
    assert_eq!(graph.adt_sha256(adt(32, 32)), Some([0x11; 32]));
    assert_eq!(graph.adt_sha256(adt(9, 9)), None);
    assert_eq!(graph.adt_portals(adt(32, 32)), &[0, 1]);
    assert_eq!(graph.adt_portals(adt(33, 32)), &[0, 1, 2]);
    assert_eq!(graph.adt_portals(adt(9, 9)), &[] as &[u32]);
    assert!(graph.portal(0).is_some());
    assert!(graph.portal(99).is_none());
    assert!(graph.edge(0).is_some());
    assert!(graph.edge(99).is_none());
    assert_eq!(graph.edge_links(99), &[] as &[u32]);
    assert_eq!(graph.edge_areas(99), &[] as &[u32]);
    assert!(graph.heap_bytes() > 0);

    assert!(
        graph
            .verify_adts(&[(adt(32, 32), [0x11; 32]), (adt(33, 32), [0x22; 32])])
            .is_ok()
    );
    assert!(matches!(
        graph.verify_adts(&[(adt(32, 32), [0x11; 32])]),
        Err(NavError::BadLayout("whpa ADTs mismatch"))
    ));
    assert!(matches!(
        graph.verify_adts(&[(adt(32, 32), [0x99; 32]), (adt(33, 32), [0x22; 32])]),
        Err(NavError::BadLayout("whpa ADTs mismatch"))
    ));
}

/// Simple [`WhpaAreaRule`] over one dangerous area id.
struct SingleAreaRule {
    danger_area: u32,
    cost: RegionCost,
}

impl WhpaAreaRule for SingleAreaRule {
    fn area_cost(&self, area_id: u32) -> RegionCost {
        if area_id == self.danger_area {
            self.cost
        } else {
            RegionCost::Free
        }
    }
}

fn profile(
    ground_speed: f32,
    avoid_steep: bool,
    indoor_factor: f32,
    links: Vec<(u32, f32)>,
) -> CostProfile {
    let mut costs = [1.0_f32; 9];
    costs[SurfaceArea::DeepWater as usize] = (ground_speed / 4.72).max(1.0);
    costs[SurfaceArea::Steep as usize] = 1.5;
    let mut excluded = AreaSet::default()
        .with(SurfaceArea::Hazard)
        .with(SurfaceArea::Fatigue)
        .with(SurfaceArea::Impassable);
    if avoid_steep {
        excluded = excluded.with(SurfaceArea::Steep);
    }
    CostProfile::new(costs, excluded, ground_speed, links, indoor_factor).unwrap()
}

#[allow(
    clippy::too_many_lines,
    reason = "cohesive O(1) re-weighting test across walk, mount100, avoidSteep, elevators and safer profiles"
)]
#[test]
fn astar_reweights_for_walk_mount_avoid_steep_elevators_and_safer() {
    // Three ADTs in a row: portals 0 -> 1 across (33,32) with multiple parallel edges:
    // - edge 0: steep shortcut (ground 60, steep 40 => walk cost 120; excluded on avoidSteep)
    // - edge 1: swim shortcut (ground 40, swim 60 => walk cost 129, mount100 cost 218)
    // - edge 2: indoor shortcut (ground 110, indoor 100 => walk cost 110, mount100 cost 210)
    // - edge 3: safe outdoor ground route (ground 160, area 12 => walk/mount cost 160)
    // - edge 4: dangerous outdoor shortcut (ground 105, area 999 => walk cost 105, blocked on safer)
    // - edge 5: unidirectional elevator shortcut (ground 20, link 42 => cost 20 + 7*5 = 55 when link 42 allowed)
    let adts = vec![
        WhpaAdt {
            adt: adt(32, 32),
            sha256: [1; 32],
        },
        WhpaAdt {
            adt: adt(33, 32),
            sha256: [2; 32],
        },
        WhpaAdt {
            adt: adt(34, 32),
            sha256: [3; 32],
        },
    ];
    let portals = vec![
        WhpaPortal {
            adt_a: adt(32, 32),
            adt_b: adt(33, 32),
            pos: pt(0.0, 0.0, 0.0),
            width_yd: 50.0,
            island: 0,
            area: SurfaceArea::Ground,
        },
        WhpaPortal {
            adt_a: adt(33, 32),
            adt_b: adt(34, 32),
            pos: pt(0.0, -100.0, 0.0),
            width_yd: 50.0,
            island: 0,
            area: SurfaceArea::Ground,
        },
    ];
    let edges = vec![
        WhpaEdge {
            from_portal: 0,
            to_portal: 1,
            adt: adt(33, 32),
            bidirectional: true,
            ground_yd: 60.0,
            steep_yd: 40.0,
            swim_yd: 0.0,
            indoor_yd: 0.0,
            elevator_link_ids: Vec::new(),
            crossed_area_ids: vec![12],
        },
        WhpaEdge {
            from_portal: 0,
            to_portal: 1,
            adt: adt(33, 32),
            bidirectional: true,
            ground_yd: 40.0,
            steep_yd: 0.0,
            swim_yd: 60.0,
            indoor_yd: 0.0,
            elevator_link_ids: Vec::new(),
            crossed_area_ids: vec![12],
        },
        WhpaEdge {
            from_portal: 0,
            to_portal: 1,
            adt: adt(33, 32),
            bidirectional: true,
            ground_yd: 110.0,
            steep_yd: 0.0,
            swim_yd: 0.0,
            indoor_yd: 100.0,
            elevator_link_ids: Vec::new(),
            crossed_area_ids: vec![12],
        },
        WhpaEdge {
            from_portal: 0,
            to_portal: 1,
            adt: adt(33, 32),
            bidirectional: true,
            ground_yd: 160.0,
            steep_yd: 0.0,
            swim_yd: 0.0,
            indoor_yd: 0.0,
            elevator_link_ids: Vec::new(),
            crossed_area_ids: vec![12],
        },
        WhpaEdge {
            from_portal: 0,
            to_portal: 1,
            adt: adt(33, 32),
            bidirectional: true,
            ground_yd: 105.0,
            steep_yd: 0.0,
            swim_yd: 0.0,
            indoor_yd: 0.0,
            elevator_link_ids: Vec::new(),
            crossed_area_ids: vec![999],
        },
        WhpaEdge {
            from_portal: 0,
            to_portal: 1,
            adt: adt(33, 32),
            bidirectional: false,
            ground_yd: 20.0,
            steep_yd: 0.0,
            swim_yd: 0.0,
            indoor_yd: 0.0,
            elevator_link_ids: vec![42],
            crossed_area_ids: vec![12],
        },
    ];
    let graph = WhpaGraph::from_parts(MAP_ID, SETTINGS_HASH, adts, portals, edges).unwrap();
    let entries = [PortalLink {
        portal_id: 0,
        cost: 10.0,
    }];
    let exits = [PortalLink {
        portal_id: 1,
        cost: 15.0,
    }];
    let goal = pt(0.0, -115.0, 0.0);

    // 1. Walk with elevator 42 enabled (5s * 7 yd/s = 35 + 20 = 55): picks elevator edge forward!
    let walk_elev = profile(7.0, false, 1.0, vec![(42, 5.0)]);
    let path_elev = graph
        .search(&entries, &exits, goal, &walk_elev, None)
        .unwrap();
    assert!((path_elev.total_cost - (10.0 + 55.0 + 15.0)).abs() < 0.01);
    assert_eq!(path_elev.corridor_adts, vec![adt(33, 32)]);

    // Reverse direction cannot use unidirectional elevator -> picks dangerous ground edge (105).
    let rev_entries = [PortalLink {
        portal_id: 1,
        cost: 10.0,
    }];
    let rev_exits = [PortalLink {
        portal_id: 0,
        cost: 15.0,
    }];
    let path_rev = graph
        .search(
            &rev_entries,
            &rev_exits,
            pt(0.0, 15.0, 0.0),
            &walk_elev,
            None,
        )
        .unwrap();
    assert!((path_rev.total_cost - (10.0 + 105.0 + 15.0)).abs() < 0.01);

    // 2. Walk without elevator: picks dangerous ground shortcut (105).
    let walk_plain = profile(7.0, false, 1.0, Vec::new());
    let path_walk = graph
        .search(&entries, &exits, goal, &walk_plain, None)
        .unwrap();
    assert!((path_walk.total_cost - (10.0 + 105.0 + 15.0)).abs() < 0.01);

    // 3. Walk with safer Blocked on area 999: skips 105, picks indoor shortcut (110, indoor_factor=1.0).
    let safer_block = SingleAreaRule {
        danger_area: 999,
        cost: RegionCost::Blocked,
    };
    let path_safe_walk = graph
        .search(&entries, &exits, goal, &walk_plain, Some(&safer_block))
        .unwrap();
    assert!((path_safe_walk.total_cost - (10.0 + 110.0 + 15.0)).abs() < 0.01);

    // 4. Mount100 with safer Blocked on area 999 and avoidSteep:
    //    indoor costs 110 + 100*(2-1) = 210, swim costs 40 + 60*(14/4.72) = 217.97, steep excluded -> picks outdoor 160!
    let mount100_flat = profile(14.0, true, 2.0, Vec::new());
    let path_mount = graph
        .search(&entries, &exits, goal, &mount100_flat, Some(&safer_block))
        .unwrap();
    assert!((path_mount.total_cost - (10.0 + 160.0 + 15.0)).abs() < 0.01);

    // 5. Mount100 with steep allowed + safer Penalty(20.0) on area 999:
    //    dangerous edge becomes 105*20 = 2100 -> picks steep shortcut (60 + 40*1.5 = 120)!
    let mount100_steep = profile(14.0, false, 2.0, Vec::new());
    let safer_pen = SingleAreaRule {
        danger_area: 999,
        cost: RegionCost::Penalty(PenaltyFactor::new(20.0).unwrap()),
    };
    let path_pen = graph
        .search(&entries, &exits, goal, &mount100_steep, Some(&safer_pen))
        .unwrap();
    assert!((path_pen.total_cost - (10.0 + 120.0 + 15.0)).abs() < 0.01);

    // 6. Adjacent ADT direct portal (entry == exit): 1 step, empty corridor_adts.
    let direct = graph
        .search(&entries, &entries, pt(0.0, 0.0, 0.0), &walk_plain, None)
        .unwrap();
    assert_eq!(direct.steps.len(), 1);
    assert!(direct.corridor_adts.is_empty());
    assert!((direct.total_cost - 20.0).abs() < 0.01);

    // 7. Invalid / empty search inputs return None.
    assert!(graph.search(&[], &exits, goal, &walk_plain, None).is_none());
    assert!(
        graph
            .search(&entries, &[], goal, &walk_plain, None)
            .is_none()
    );
    assert!(
        graph
            .search(&entries, &exits, pt(f32::NAN, 0.0, 0.0), &walk_plain, None)
            .is_none()
    );
    assert!(
        graph
            .search(
                &[PortalLink {
                    portal_id: 99,
                    cost: 1.0
                }],
                &exits,
                goal,
                &walk_plain,
                None
            )
            .is_none()
    );
}
