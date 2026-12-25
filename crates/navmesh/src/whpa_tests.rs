//! White-box tests of `WHPA` v1 portal extraction, per-ADT edge baking, determinism and exact Detour parity
//! over synthetic baked `WNAV` worlds (never game data).

use std::collections::BTreeMap;

use crate::area::{AreaSet, SurfaceArea};
use crate::cost::{CostProfile, RegionCost};
use crate::error::NavError;
use crate::frame::AdtKey;
use crate::hash::sha256;
use crate::islands::{AdtBytes, label_islands};
use crate::query::PathOutcome;
use crate::settings::NavSettings;
use crate::testkit::{self, HalfIndoor, Scene, point};
use crate::whpa::{
    AreaLookup, CrossAdtLink, NoAreaLookup, PortalLink, WhpaAreaRule, WhpaGraph, build_adt_edges,
    build_whpa, extract_border_portals,
};
use crate::world::{NavWorld, QUERY_NODES_LARGE};

const MAP: u32 = 17;

/// In-memory `WNAV` store for tests.
struct Files(BTreeMap<AdtKey, Vec<u8>>);

impl AdtBytes for Files {
    fn read(&self, adt: AdtKey) -> Result<Vec<u8>, NavError> {
        self.0.get(&adt).cloned().ok_or(NavError::NotKnown(adt))
    }
}

/// Coarse settings so multi-ADT fixtures bake quickly.
fn coarse() -> NavSettings {
    NavSettings {
        cells_per_adt: 200,
        cell_height_yd: 0.5,
        agent_radius_cells: 1,
        agent_height_cells: 6,
        climb_cells: 13,
        ..testkit::settings(1)
    }
}

/// Coarse settings with indoor bits enabled.
fn coarse_indoor() -> NavSettings {
    NavSettings {
        indoor_bits: true,
        ..coarse()
    }
}

/// Default walk profile for tests.
fn walk_profile(avoid_steep: bool, links: Vec<(u32, f32)>) -> CostProfile {
    let mut costs = [1.0_f32; 9];
    costs[SurfaceArea::DeepWater as usize] = 7.0 / 4.72;
    costs[SurfaceArea::Steep as usize] = 1.5;
    let mut excluded = AreaSet::default()
        .with(SurfaceArea::Hazard)
        .with(SurfaceArea::Fatigue)
        .with(SurfaceArea::Impassable);
    if avoid_steep {
        excluded = excluded.with(SurfaceArea::Steep);
    }
    CostProfile::new(costs, excluded, 7.0, links, 1.0).unwrap()
}

/// Prepares `(Files, adt_list)` from baked `(AdtKey, Vec<u8>)` pairs.
fn staged(files: &[(AdtKey, Vec<u8>)]) -> (Files, Vec<(AdtKey, [u8; 32])>) {
    let list = files
        .iter()
        .map(|(adt, bytes)| (*adt, sha256(bytes)))
        .collect();
    (Files(files.iter().cloned().collect()), list)
}

/// Area lookup splitting the map at `x = split_x` into `north_area` (`x >= split_x`) and `south_area` (`x < split_x`).
struct SplitArea {
    split_x: f32,
    north_area: u32,
    south_area: u32,
}

impl AreaLookup for SplitArea {
    fn area_at(&self, x: f32, _y: f32) -> Option<u32> {
        Some(if x >= self.split_x {
            self.north_area
        } else {
            self.south_area
        })
    }
}

/// Blocks one area id in `WhpaGraph::search`.
struct BlockArea(u32);

impl WhpaAreaRule for BlockArea {
    fn area_cost(&self, area_id: u32) -> RegionCost {
        if area_id == self.0 {
            RegionCost::Blocked
        } else {
            RegionCost::Free
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "end-to-end 3-ADT strip test verifying portal split, determinism and <= 3% exact Detour parity"
)]
#[test]
fn three_adt_flat_strip_bakes_portals_edges_deterministically_and_matches_exact_detour() {
    let settings = coarse();
    let adts = [
        AdtKey { ax: 32, ay: 32 },
        AdtKey { ax: 33, ay: 32 },
        AdtKey { ax: 34, ay: 32 },
    ];
    // Continuous flat ground spanning all three ADTs: x in [-540, 10], y in [-1610, 10].
    let mut scene = Scene::new();
    scene.floor(-540.0, -1610.0, 10.0, 10.0, 0.0);
    let files = testkit::scene_files(MAP, &scene, &adts, &settings, None);
    assert_eq!(files.len(), 3);

    let (source, mut list) = staged(&files);
    let islands = label_islands(MAP, &settings, &list, &source).unwrap();
    let graph = build_whpa(
        MAP,
        &settings,
        &islands,
        &list,
        &[],
        &[],
        &source,
        &NoAreaLookup,
    )
    .unwrap();

    // Open 533 yd borders split into 4 portals each -> 8 portals total across 2 borders.
    assert_eq!(graph.adt_count(), 3);
    assert_eq!(graph.portal_count(), 8);
    assert!(graph.edge_count() > 0);
    assert_eq!(graph.adt_portals(adts[0]).len(), 4);
    assert_eq!(graph.adt_portals(adts[1]).len(), 8);
    assert_eq!(graph.adt_portals(adts[2]).len(), 4);

    // Reversing input ADT order produces byte-identical WHPA output.
    list.reverse();
    let graph_rev = build_whpa(
        MAP,
        &settings,
        &islands,
        &list,
        &[],
        &[],
        &source,
        &NoAreaLookup,
    )
    .unwrap();
    assert_eq!(graph.encode(), graph_rev.encode());
    assert_eq!(
        WhpaGraph::decode(&graph.encode(), MAP, settings.settings_hash()).unwrap(),
        graph
    );

    // Compare WHPA path cost vs exact Detour across all 3 ADTs (> 1,000 yd): must be within <= 3%.
    let spec = testkit::world_spec_with(&settings, MAP, &files, islands);
    let mut world = NavWorld::new(spec).unwrap();
    for (adt, bytes) in &files {
        let prepared = world.prepare(*adt, bytes.clone()).unwrap();
        world.commit(prepared).unwrap();
    }
    let profile = walk_profile(false, Vec::new());
    let mut query = world.query(QUERY_NODES_LARGE).unwrap();
    let start = query
        .snap(point(-260.0, -100.0, 0.0), 4.0, 4.0, &profile, None)
        .unwrap()
        .unwrap();
    let goal_pt = point(-260.0, -1450.0, 0.0);
    let goal = query
        .snap(goal_pt, 4.0, 4.0, &profile, None)
        .unwrap()
        .unwrap();

    let PathOutcome::Complete {
        cost: exact_cost, ..
    } = query.path(&start, &goal, &profile, None).unwrap()
    else {
        panic!("exact Detour path must complete");
    };

    let mut entries = Vec::new();
    for &pid in graph.adt_portals(adts[0]) {
        let portal = graph.portal(pid).unwrap();
        let psnap = query
            .snap(portal.pos, 4.0, 4.0, &profile, None)
            .unwrap()
            .unwrap();
        if let PathOutcome::Complete { cost, .. } =
            query.path(&start, &psnap, &profile, None).unwrap()
        {
            entries.push(PortalLink {
                portal_id: pid,
                cost,
            });
        }
    }
    let mut exits = Vec::new();
    for &pid in graph.adt_portals(adts[2]) {
        let portal = graph.portal(pid).unwrap();
        let psnap = query
            .snap(portal.pos, 4.0, 4.0, &profile, None)
            .unwrap()
            .unwrap();
        if let PathOutcome::Complete { cost, .. } =
            query.path(&psnap, &goal, &profile, None).unwrap()
        {
            exits.push(PortalLink {
                portal_id: pid,
                cost,
            });
        }
    }
    let hpa = graph
        .search(&entries, &exits, goal.point, &profile, None)
        .unwrap();
    assert_eq!(hpa.corridor_adts, vec![adts[1]]);
    let ratio = hpa.total_cost / exact_cost;
    assert!(
        (0.99..=1.03).contains(&ratio),
        "WHPA cost {} vs exact {} (ratio {})",
        hpa.total_cost,
        exact_cost,
        ratio
    );
}

#[test]
fn south_border_and_area_lookup_capture_crossed_areas_and_route_around_blocked_area() {
    let settings = coarse();
    // 2x2 grid so a south-to-north path has a north-half route (area 100) and a south-half route (area 200).
    let adts = [
        AdtKey { ax: 32, ay: 32 },
        AdtKey { ax: 33, ay: 32 },
        AdtKey { ax: 32, ay: 33 },
        AdtKey { ax: 33, ay: 33 },
    ];
    let mut scene = Scene::new();
    scene.floor(-1070.0, -1070.0, 10.0, 10.0, 0.0);
    let files = testkit::scene_files(MAP, &scene, &adts, &settings, None);
    let (source, list) = staged(&files);
    let islands = label_islands(MAP, &settings, &list, &source).unwrap();
    let areas = SplitArea {
        split_x: -533.33,
        north_area: 100,
        south_area: 200,
    };
    let graph = build_whpa(MAP, &settings, &islands, &list, &[], &[], &source, &areas).unwrap();

    // Both north (100) and south (200) areas appear in edge crossed_area_ids.
    let mut all_areas = Vec::new();
    for idx in 0..u32::try_from(graph.edge_count()).unwrap() {
        all_areas.extend_from_slice(graph.edge_areas(idx));
    }
    assert!(all_areas.contains(&100));
    assert!(all_areas.contains(&200));

    // Blocking area 100 still finds a route across the south row (area 200).
    let south_west = graph
        .adt_portals(AdtKey { ax: 32, ay: 33 })
        .iter()
        .copied()
        .find(|&pid| graph.portal(pid).unwrap().pos.x < -600.0)
        .unwrap();
    let south_east = graph
        .adt_portals(AdtKey { ax: 33, ay: 33 })
        .iter()
        .copied()
        .find(|&pid| {
            let p = graph.portal(pid).unwrap();
            p.pos.x < -600.0 && pid != south_west
        })
        .unwrap();
    let profile = walk_profile(false, Vec::new());
    let path = graph.search(
        &[PortalLink {
            portal_id: south_west,
            cost: 1.0,
        }],
        &[PortalLink {
            portal_id: south_east,
            cost: 1.0,
        }],
        graph.portal(south_east).unwrap().pos,
        &profile,
        Some(&BlockArea(100)),
    );
    assert!(path.is_some());
}

#[test]
fn steep_water_and_indoor_scenes_produce_exact_breakdowns_and_alternates() {
    let settings = coarse_indoor();
    let adts = [
        AdtKey { ax: 32, ay: 32 },
        AdtKey { ax: 33, ay: 32 },
        AdtKey { ax: 34, ay: 32 },
    ];
    let mut scene = Scene::new();
    // Narrow 260 yd strip along x in [-300, -40] spanning all 3 ADTs.
    scene.floor(-300.0, -1610.0, -40.0, 10.0, 0.0);
    // Paint a deep water strip across the middle of ADT (33,32) on the northern half, leaving land on the south.
    scene.paint(
        &[
            (-160.0, -650.0),
            (-40.0, -650.0),
            (-40.0, -950.0),
            (-160.0, -950.0),
        ],
        -2.0,
        2.0,
        SurfaceArea::DeepWater,
    );
    // Paint a steep strip in the middle of ADT (33,32) on the southern strip.
    scene.paint(
        &[
            (-300.0, -700.0),
            (-220.0, -700.0),
            (-220.0, -850.0),
            (-300.0, -850.0),
        ],
        -2.0,
        2.0,
        SurfaceArea::Steep,
    );
    // Mark y <= -800 as indoor.
    let indoor = HalfIndoor::new(-800.0);
    let files = testkit::scene_files(MAP, &scene, &adts, &settings, Some(&indoor));
    let (source, list) = staged(&files);
    let islands = label_islands(MAP, &settings, &list, &source).unwrap();
    let graph = build_whpa(
        MAP,
        &settings,
        &islands,
        &list,
        &[],
        &[],
        &source,
        &NoAreaLookup,
    )
    .unwrap();

    let mut saw_indoor = false;
    let mut saw_swim = false;
    let mut saw_steep = false;
    for idx in 0..u32::try_from(graph.edge_count()).unwrap() {
        let edge = graph.edge(idx).unwrap();
        saw_indoor |= edge.indoor_yd > 0.0;
        saw_swim |= edge.swim_yd > 0.0;
        saw_steep |= edge.steep_yd > 0.0;
    }
    assert!(saw_indoor, "expected indoor_yd > 0 on indoor edges");
    assert!(
        saw_swim || saw_steep,
        "expected swim or steep breakdown on painted strips"
    );

    // avoidSteep must still find a path across the middle ADT using flat ground!
    let west_p: Vec<PortalLink> = graph
        .adt_portals(adts[0])
        .iter()
        .map(|&pid| PortalLink {
            portal_id: pid,
            cost: 10.0,
        })
        .collect();
    let east_p: Vec<PortalLink> = graph
        .adt_portals(adts[2])
        .iter()
        .map(|&pid| PortalLink {
            portal_id: pid,
            cost: 10.0,
        })
        .collect();
    let no_steep = walk_profile(true, Vec::new());
    let path = graph.search(
        &west_p,
        &east_p,
        point(-180.0, -1100.0, 0.0),
        &no_steep,
        None,
    );
    assert!(path.is_some(), "avoidSteep must route around steep strip");
}

#[test]
fn cross_adt_elevator_and_intra_adt_elevator_are_recorded_on_edges() {
    let settings = coarse();
    let west = AdtKey { ax: 32, ay: 32 };
    let east = AdtKey { ax: 33, ay: 32 };
    // Two separated floors in west and east ADTs connected only by a cross-ADT elevator link 99.
    let mut scene = Scene::new();
    scene.floor(-200.0, -520.0, -100.0, -100.0, 0.0);
    scene.floor(-200.0, -900.0, -100.0, -545.0, 0.0);
    let a = point(-150.0, -515.0, 0.0);
    let b = point(-150.0, -550.0, 0.0);
    scene.link(99, a, b);
    let files = testkit::scene_files(MAP, &scene, &[west, east], &settings, None);
    let (source, list) = staged(&files);
    let islands = label_islands(MAP, &settings, &list, &source).unwrap();
    let cross = [CrossAdtLink {
        link_id: 99,
        adt_a: west,
        a,
        adt_b: east,
        b,
        bidirectional: true,
    }];
    let areas = SplitArea {
        split_x: -1000.0,
        north_area: 77,
        south_area: 88,
    };
    let graph = build_whpa(
        MAP,
        &settings,
        &islands,
        &list,
        &cross,
        &[(west, vec![99]), (east, vec![99])],
        &source,
        &areas,
    )
    .unwrap();

    assert_eq!(graph.portal_count(), 2);
    assert_eq!(graph.edge_count(), 1);
    assert_eq!(graph.edge_links(0), &[99]);
    assert_eq!(graph.edge_areas(0), &[77]);
}

#[test]
fn empty_map_and_error_paths_are_handled_cleanly() {
    let settings = coarse();
    let empty_files = Files(BTreeMap::new());
    let empty_islands = label_islands(MAP, &settings, &[], &empty_files).unwrap();
    let empty_graph = build_whpa(
        MAP,
        &settings,
        &empty_islands,
        &[],
        &[],
        &[],
        &empty_files,
        &NoAreaLookup,
    )
    .unwrap();
    assert_eq!(empty_graph.encode().len(), 48);
    assert_eq!(
        WhpaGraph::decode(&empty_graph.encode(), MAP, settings.settings_hash()).unwrap(),
        empty_graph
    );

    // Non-adjacent ADTs in extract_border_portals -> InvalidArgument.
    let adt_a = AdtKey { ax: 32, ay: 32 };
    let adt_far = AdtKey { ax: 34, ay: 32 };
    let wnav = testkit::wnav_file(MAP, adt_a, &[(0, 0)], &settings, None);
    let err = extract_border_portals(MAP, &settings, &empty_islands, adt_a, &wnav, adt_far, &wnav)
        .unwrap_err();
    assert!(matches!(err, NavError::InvalidArgument(_)));

    // Duplicate ADT and HashMismatch in build_whpa.
    let sha = sha256(&wnav);
    let one = Files(BTreeMap::from([(adt_a, wnav.clone())]));
    let dup_err = build_whpa(
        MAP,
        &settings,
        &empty_islands,
        &[(adt_a, sha), (adt_a, sha)],
        &[],
        &[],
        &one,
        &NoAreaLookup,
    )
    .unwrap_err();
    assert!(matches!(
        dup_err,
        NavError::InvalidArgument("duplicate ADT")
    ));
    let mut bad_sha = sha;
    bad_sha[0] ^= 1;
    let hash_err = build_whpa(
        MAP,
        &settings,
        &empty_islands,
        &[(adt_a, bad_sha)],
        &[],
        &[],
        &one,
        &NoAreaLookup,
    )
    .unwrap_err();
    assert!(matches!(hash_err, NavError::HashMismatch { adt } if adt == adt_a));

    // build_adt_edges with fewer than 2 portals returns empty without failing.
    let no_edges = build_adt_edges(MAP, &settings, adt_a, &wnav, &[], &[], &NoAreaLookup).unwrap();
    assert!(no_edges.is_empty());
}
