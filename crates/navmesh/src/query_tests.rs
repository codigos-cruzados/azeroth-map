//! Tests of the queries over synthetic scenes baked in the test, never from game data. Every world is built from
//! files the test bakes itself, with its own settings and an islands table the test builds.

use crate::area::{AreaSet, SurfaceArea};
use crate::cost::{CostProfile, PenaltyFactor, RegionCost, RegionRule};
use crate::error::NavError;
use crate::frame::{AdtKey, WorldPoint};
use crate::hash::sha256;
use crate::islands::IslandTable;
use crate::query::EscapeOutcome;
use crate::query::{Corridor, NavQuery, PathCorner, PathOutcome, PolyHandle, Snap, SnapColumn};
use crate::settings::NavSettings;
use crate::testkit::{self, Scene, point};
use crate::world::{NavWorld, WorldSpec};

/// The map of the fixtures.
const MAP: u32 = 5;

/// The first ADT of the fixtures.
fn adt_a() -> AdtKey {
    testkit::adt()
}

/// The ADT east of the first.
fn adt_b() -> AdtKey {
    AdtKey { ax: 33, ay: 32 }
}

/// A traveller that excludes only `Hazard`, with every cost 1 and a link list.
fn profile(links: Vec<(u32, f32)>, indoor_factor: f32) -> CostProfile {
    let excluded = AreaSet::default().with(SurfaceArea::Hazard);
    CostProfile::new([1.0; 9], excluded, 7.0, links, indoor_factor).unwrap()
}

/// The profile of most tests: no links, no indoor factor.
fn walker() -> CostProfile {
    profile(Vec::new(), 1.0)
}

/// A world of `files` with the islands table `islands`, with the ADTs of `resident` committed.
fn world_with(
    settings: &NavSettings,
    files: &[(AdtKey, Vec<u8>)],
    resident: &[AdtKey],
    islands: Option<IslandTable>,
) -> NavWorld {
    let table = islands.unwrap_or_else(|| testkit::islands_by(files, &|_, _| 0));
    let spec = testkit::world_spec_with(settings, MAP, files, table);
    let mut world = NavWorld::new(spec).unwrap();
    for (adt, bytes) in files {
        if resident.contains(adt) {
            let prepared = world.prepare(*adt, bytes.clone()).unwrap();
            world.commit(prepared).unwrap();
        }
    }
    world
}

/// A world of `scene` baked for `adts`, all resident, on one island.
fn world_of(scene: &Scene, settings: &NavSettings, adts: &[AdtKey]) -> NavWorld {
    let files = testkit::scene_files(MAP, scene, adts, settings, None);
    world_with(settings, &files, adts, None)
}

/// A snap of `p` with generous half extents.
fn snap_at(query: &mut NavQuery<'_>, p: WorldPoint) -> Snap {
    query
        .snap(p, 6.0, 6.0, &walker(), None)
        .unwrap()
        .unwrap_or_else(|| panic!("no polygon near {p:?}"))
}

/// The parts of a complete path; fails the test for any other outcome.
fn complete(outcome: PathOutcome) -> (Vec<PathCorner>, Corridor, f32, f32) {
    match outcome {
        PathOutcome::Complete {
            corners,
            corridor,
            cost,
            length_yd,
        } => (corners, corridor, cost, length_yd),
        other => panic!("not complete: {other:?}"),
    }
}

/// Whether a path from `from` to `to` over the polygons of `world` is complete.
fn is_complete(world: &NavWorld, from: WorldPoint, to: WorldPoint, cost: &CostProfile) -> bool {
    let mut query = world.query(4_096).unwrap();
    let start = snap_at(&mut query, from);
    let end = snap_at(&mut query, to);
    match query.path(&start, &end, cost, None).unwrap() {
        PathOutcome::Complete { .. } => true,
        PathOutcome::Incomplete { .. } => false,
        PathOutcome::NeedAdts(adts) => panic!("needs {adts:?}"),
    }
}

/// The 3D distance of two corners.
fn gap(a: &PathCorner, b: &PathCorner) -> f32 {
    let (dx, dy, dz) = (
        a.point.x - b.point.x,
        a.point.y - b.point.y,
        a.point.z - b.point.z,
    );
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// Whether two values are within `tolerance` of each other.
fn near(a: f32, b: f32, tolerance: f32) -> bool {
    (a - b).abs() <= tolerance
}

/// A scene of two floors split at the middle of sub-tile `(0, 0)` with a lip of `lip` yards, and the two points to
/// walk between.
fn lip_world(lip: f32) -> (NavWorld, WorldPoint, WorldPoint) {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let split = f32::midpoint(y0, y1);
    let base = 0.15;
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, split, base);
    scene.floor(x0, split, x1, y1, base + lip);
    scene.wall((x0, split), (x1, split), base, base + lip);
    let x = f32::midpoint(x0, x1);
    let low = point(x, split - 5.0, base);
    let high = point(x, split + 5.0, base + lip);
    (world_of(&scene, &settings, &[adt_a()]), low, high)
}

#[test]
fn g2_a_lip_within_the_climb_is_crossed_and_a_higher_one_is_not() {
    for (lip, expected) in [(0.7, true), (0.9, false), (1.5, false)] {
        let (world, low, high) = lip_world(lip);
        assert_eq!(is_complete(&world, low, high, &walker()), expected, "{lip}");
        assert_eq!(is_complete(&world, high, low, &walker()), expected, "{lip}");
    }
}

/// A world of a low floor, a ramp of `angle` degrees and a high floor along `+x`, and the points 15 yd from its two
/// ends.
fn ramp_world(angle: f64) -> (NavWorld, WorldPoint, WorldPoint) {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let rise = 50.0 * testkit::narrow(angle.to_radians().tan());
    let mut scene = Scene::new();
    scene.floor(x0, y0, x0 + 40.0, y1, 0.0);
    scene.ramp((x0 + 40.0, y0, x0 + 90.0, y1), 0.0, angle, 0.0);
    scene.floor(x0 + 90.0, y0, x1, y1, rise);
    let y = f32::midpoint(y0, y1);
    let low = point(x0 + 15.0, y, 0.0);
    let high = point(x1 - 15.0, y, rise);
    (world_of(&scene, &settings, &[adt_a()]), low, high)
}

/// A traveller that excludes `Hazard` and `Steep`.
fn no_steep() -> CostProfile {
    let excluded = AreaSet::default()
        .with(SurfaceArea::Hazard)
        .with(SurfaceArea::Steep);
    CostProfile::new([1.0; 9], excluded, 7.0, Vec::new(), 1.0).unwrap()
}

#[test]
fn g3_a_path_up_a_steep_ramp_has_steep_corners_and_needs_steep_allowed() {
    for angle in [46.5, 48.0, 49.5] {
        let (world, low, high) = ramp_world(angle);
        let mut query = world.query(4_096).unwrap();
        let from = snap_at(&mut query, low);
        let to = snap_at(&mut query, high);
        assert_eq!(
            (from.area, to.area),
            (SurfaceArea::Ground, SurfaceArea::Ground)
        );
        let outcome = query.path(&from, &to, &walker(), None).unwrap();
        let (corners, _, _, _) = complete(outcome);
        let steep_corners = corners
            .iter()
            .filter(|c| c.area == SurfaceArea::Steep)
            .count();
        assert!(steep_corners >= 1, "{angle}: {corners:?}");

        let refused = query.path(&from, &to, &no_steep(), None).unwrap();
        assert!(matches!(refused, PathOutcome::Incomplete { .. }), "{angle}");
    }
    let (world, low, high) = ramp_world(40.0);
    let mut query = world.query(4_096).unwrap();
    let from = snap_at(&mut query, low);
    let to = snap_at(&mut query, high);
    let outcome = query.path(&from, &to, &no_steep(), None).unwrap();
    let (corners, _, _, _) = complete(outcome);
    assert!(corners.iter().all(|c| c.area == SurfaceArea::Ground));
}

/// Whether a path crosses the door of `width` yards in a wall, for an agent of `radius` cells.
fn door_is_crossed(radius: u16, width: f32) -> bool {
    let settings = testkit::settings(radius);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let (xm, ym) = (f32::midpoint(x0, x1), f32::midpoint(y0, y1));
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    scene.wall((xm, y0), (xm, ym - width / 2.0), 0.0, 4.0);
    scene.wall((xm, ym + width / 2.0), (xm, y1), 0.0, 4.0);
    let world = world_of(&scene, &settings, &[adt_a()]);
    is_complete(
        &world,
        point(xm - 5.0, ym, 0.0),
        point(xm + 5.0, ym, 0.0),
        &walker(),
    )
}

/// The narrowest of `widths` whose door is crossed.
fn narrowest_door(radius: u16, widths: &[f32]) -> Option<f32> {
    widths
        .iter()
        .copied()
        .find(|width| door_is_crossed(radius, *width))
}

#[test]
fn g9_the_narrowest_door_a_path_crosses_depends_on_the_agent_radius() {
    let widths = [0.8, 1.2, 1.6, 2.4];
    assert_eq!(narrowest_door(1, &widths), Some(1.2));
    assert_eq!(narrowest_door(2, &widths), Some(1.6));
}

/// A world of two floors 40 yd apart in two ADTs, joined by link 1 between sub-tiles on both sides of the border.
fn link_world() -> (NavWorld, WorldPoint, WorldPoint) {
    let settings = testkit::settings(1);
    let mut scene = Scene::new();
    scene.floor(-130.0, -530.0, -10.0, -440.0, 0.0);
    scene.floor(-130.0, -640.0, -10.0, -537.0, 40.0);
    scene.link(1, point(-70.0, -520.0, 0.0), point(-70.0, -545.0, 40.0));
    let world = world_of(&scene, &settings, &[adt_a(), adt_b()]);
    (world, point(-70.0, -450.0, 0.0), point(-70.0, -600.0, 40.0))
}

/// The corners of the path from `from` to `to` and its cost, for a traveller with the time of link 1.
fn link_path(
    world: &NavWorld,
    from: WorldPoint,
    to: WorldPoint,
    link_time_s: f32,
) -> (Vec<PathCorner>, f32) {
    let traveller = profile(vec![(1, link_time_s)], 1.0);
    let mut query = world.query(4_096).unwrap();
    let start = snap_at(&mut query, from);
    let end = snap_at(&mut query, to);
    let (corners, _, cost, _) = complete(query.path(&start, &end, &traveller, None).unwrap());
    (corners, cost)
}

#[test]
fn g10_a_path_takes_the_link_between_two_floors_in_both_directions() {
    let (world, low, high) = link_world();
    for (from, to) in [(low, high), (high, low)] {
        let (corners, _) = link_path(&world, from, to, 0.0);
        let entered: Vec<usize> = corners
            .iter()
            .enumerate()
            .filter(|(_, corner)| corner.link_id == Some(1))
            .map(|(at, _)| at)
            .collect();
        assert_eq!(entered.len(), 1, "{corners:?}");
        assert_eq!(corners[entered[0]].area, SurfaceArea::Elevator);
    }
}

#[test]
fn g10_the_time_of_a_link_raises_the_cost_when_it_beats_the_distance() {
    let (world, low, high) = link_world();
    let (corners, free) = link_path(&world, low, high, 0.0);
    let at = corners
        .iter()
        .position(|corner| corner.link_id == Some(1))
        .unwrap();
    let length = gap(&corners[at], &corners[at + 1]);
    let (_, waited) = link_path(&world, low, high, 30.0);
    let expected = (210.0 - length).max(0.0);
    assert!(
        near(waited - free, expected, 0.05),
        "{free} {waited} {expected}"
    );
    assert!(expected > 50.0);
}

#[test]
fn g10_a_link_the_profile_does_not_list_is_refused() {
    let (world, low, high) = link_world();
    let mut query = world.query(4_096).unwrap();
    let start = snap_at(&mut query, low);
    let end = snap_at(&mut query, high);
    let other = profile(vec![(2, 0.0)], 1.0);
    let outcome = query.path(&start, &end, &other, None).unwrap();
    assert!(matches!(
        outcome,
        PathOutcome::Incomplete {
            out_of_nodes: false,
            ..
        }
    ));
    let none = query.path(&start, &end, &walker(), None).unwrap();
    assert!(matches!(
        none,
        PathOutcome::Incomplete {
            out_of_nodes: false,
            ..
        }
    ));
}

/// A floor at height 0 over `y < -80` and a plateau 30 yd high over `y > -80`, with a ramp up to it when `ramp`.
fn cliff_world(ramp: bool) -> (NavWorld, WorldPoint, WorldPoint) {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, -80.0, 0.0);
    scene.floor(x0, -80.0, x1, y1, 30.0);
    if ramp {
        // 30 yd of rise over 45 yd of run.
        let angle = (30.0f64 / 45.0).atan().to_degrees();
        scene.ramp((-60.0, -125.0, -20.0, -80.0), 0.0, angle, 90.0);
    }
    let world = world_of(&scene, &settings, &[adt_a()]);
    (
        world,
        point(-100.0, -130.0, 0.0),
        point(-100.0, -20.0, 30.0),
    )
}

#[test]
fn g13_there_is_no_path_down_a_cliff_and_there_is_one_up_a_ramp_beside_it() {
    let (cliff, low, high) = cliff_world(false);
    assert!(!is_complete(&cliff, high, low, &walker()));
    assert!(!is_complete(&cliff, low, high, &walker()));

    let (ramped, low, high) = cliff_world(true);
    assert!(is_complete(&ramped, low, high, &walker()));
    assert!(is_complete(&ramped, high, low, &walker()));
}

/// Coarse settings: 400 cells per ADT, 0.4 yd cell height, no indoor bits.
fn coarse() -> NavSettings {
    NavSettings {
        cells_per_adt: 400,
        subtiles_per_adt: 4,
        cell_height_yd: 0.4,
        agent_radius_cells: 1,
        agent_height_cells: 5,
        climb_cells: 9,
        max_slope_deg: 50.0,
        steep_from_deg: 46.0,
        max_edge_len_cells: 48,
        max_simplification_error: 1.3,
        min_region_area_cells: 64,
        merge_region_area_cells: 400,
        max_verts_per_poly: 6,
        detail_sample_dist_cells: 6.0,
        detail_sample_max_error_yd: 0.2,
        surface_min_depth_yd: 0.6,
        deep_from_depth_yd: 1.5,
        indoor_bits: false,
    }
}

/// The 3D distance of two points of frame F given as `(x, y)`.
fn flat_distance(a: (f32, f32), b: (f32, f32)) -> f32 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

#[test]
fn g14_a_corridor_of_500_yd_around_walls_is_within_two_percent_of_the_geodesic() {
    let settings = coarse();
    let mut scene = Scene::new();
    scene.floor(-525.0, -90.0, -8.0, -30.0, 0.0);
    scene.wall((-200.0, -90.0), (-200.0, -45.0), 0.0, 6.0);
    scene.wall((-350.0, -75.0), (-350.0, -30.0), 0.0, 6.0);
    let world = world_of(&scene, &settings, &[adt_a()]);
    let (start, tip_a, tip_b, end) = (
        (-20.0, -60.0),
        (-200.0, -45.0),
        (-350.0, -75.0),
        (-515.0, -60.0),
    );
    let geodesic =
        flat_distance(start, tip_a) + flat_distance(tip_a, tip_b) + flat_distance(tip_b, end);
    assert!(geodesic > 495.0);

    let mut query = world.query(crate::QUERY_NODES_LARGE).unwrap();
    let from = snap_at(&mut query, point(start.0, start.1, 0.0));
    let to = snap_at(&mut query, point(end.0, end.1, 0.0));
    let (corners, _, _, length) = complete(query.path(&from, &to, &walker(), None).unwrap());
    assert!(corners.len() >= 4, "{corners:?}");
    assert!(
        (length - geodesic).abs() / geodesic < 0.02,
        "length {length}, geodesic {geodesic}"
    );
}

#[test]
fn a_long_flat_route_over_twelve_adts_needs_the_large_pool() {
    let settings = coarse();
    let adts: Vec<AdtKey> = (32..35u8)
        .flat_map(|ax| (32..36u8).map(move |ay| AdtKey { ax, ay }))
        .collect();
    let mut scene = Scene::new();
    scene.floor(-2_130.0, -1_597.0, -3.0, -3.0, 0.0);
    let world = world_of(&scene, &settings, &adts);
    assert_eq!(world.resident_adts().len(), 12);

    let mut query = world.query(crate::QUERY_NODES_LARGE).unwrap();
    let from = snap_at(&mut query, point(-100.0, -100.0, 0.0));
    let to = snap_at(&mut query, point(-2_000.0, -1_500.0, 0.0));
    let (corners, _, _, length) = complete(query.path(&from, &to, &walker(), None).unwrap());
    // The polygon corridor of a search over a flat floor bends a little, so the path is a few percent longer.
    let straight = flat_distance((-100.0, -100.0), (-2_000.0, -1_500.0));
    assert!(corners.len() >= 2);
    assert!(
        length >= straight - 0.5 && length < straight * 1.05,
        "{length} {straight}"
    );

    let mut tiny = world.query(16).unwrap();
    let outcome = tiny.path(&from, &to, &walker(), None).unwrap();
    assert!(
        matches!(
            outcome,
            PathOutcome::Incomplete {
                out_of_nodes: true,
                ..
            }
        ),
        "{outcome:?}"
    );
}

#[test]
fn g23_snaps_on_different_islands_answer_without_a_search() {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, -80.0, 0.0);
    scene.floor(x0, -60.0, x1, y1, 0.0);
    let files = testkit::scene_files(MAP, &scene, &[adt_a()], &settings, None);
    let islands = testkit::islands_by(&files, &|_, mean| u32::from(mean.1 > -70.0));
    let world = world_with(&settings, &files, &[adt_a()], Some(islands));

    let mut query = world.query(1).unwrap();
    let from = snap_at(&mut query, point(-70.0, -110.0, 0.0));
    let to = snap_at(&mut query, point(-70.0, -30.0, 0.0));
    assert_ne!(from.island, to.island);
    let outcome = query.path(&from, &to, &walker(), None).unwrap();
    let PathOutcome::Incomplete {
        corners,
        out_of_nodes,
        ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert!(!out_of_nodes);
    assert_eq!(corners.len(), 1);
    assert_eq!(corners[0].point, from.point);
    assert_eq!(corners[0].area, SurfaceArea::Ground);
}

/// A scene of two ADTs with a U of floors: two strips in the first ADT joined only by a strip in the second.
fn u_scene() -> Scene {
    let mut scene = Scene::new();
    scene.floor(-125.0, -560.0, -95.0, -480.0, 0.0);
    scene.floor(-45.0, -560.0, -15.0, -480.0, 0.0);
    scene.floor(-125.0, -560.0, -15.0, -545.0, 0.0);
    scene
}

#[test]
fn a_route_that_leaves_the_resident_adts_asks_for_the_other_and_completes_once_it_is_resident() {
    let settings = testkit::settings(1);
    let files = testkit::scene_files(MAP, &u_scene(), &[adt_a(), adt_b()], &settings, None);
    assert_eq!(files.len(), 2);
    let mut world = world_with(&settings, &files, &[adt_a()], None);

    let mut query = world.query(4_096).unwrap();
    let from = snap_at(&mut query, point(-110.0, -490.0, 0.0));
    let to = snap_at(&mut query, point(-30.0, -490.0, 0.0));
    let outcome = query.path(&from, &to, &walker(), None).unwrap();
    assert!(
        matches!(&outcome, PathOutcome::NeedAdts(adts) if *adts == [adt_b()]),
        "{outcome:?}"
    );

    let prepared = world.prepare(adt_b(), files[1].1.clone()).unwrap();
    world.commit(prepared).unwrap();
    let mut again = world.query(4_096).unwrap();
    let (corners, corridor, _, _) = complete(again.path(&from, &to, &walker(), None).unwrap());
    assert!(corners.len() >= 4, "{corners:?}");
    assert!(corners.iter().any(|corner| corner.point.y < -545.0));
    drop(corridor);
}

#[test]
fn g22_a_polygon_keeps_its_handle_after_its_adt_is_unloaded_and_loaded_again() {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    let files = testkit::scene_files(MAP, &scene, &[adt_a()], &settings, None);
    let mut world = world_with(&settings, &files, &[adt_a()], None);
    let p = point(-60.0, -60.0, 0.0);

    let before = snap_at(&mut world.query(4_096).unwrap(), p);
    world.unload(adt_a()).unwrap();
    let gone = world
        .query(4_096)
        .unwrap()
        .snap(p, 6.0, 6.0, &walker(), None);
    assert!(gone.unwrap().is_none());

    let prepared = world.prepare(adt_a(), files[0].1.clone()).unwrap();
    world.commit(prepared).unwrap();
    let mut query = world.query(4_096).unwrap();
    let after = snap_at(&mut query, p);
    assert_eq!(after.poly, before.poly);
    assert!(query.height_at(before.poly, p.x, p.y).unwrap().is_some());
}

/// A river floor with a deck 10 yd above it along `x` in `[-80, -60]`, in the first ADT, with the second ADT known
/// and, when `second_resident`, loaded with a floor.
fn bridge_world(second_resident: bool) -> NavWorld {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    scene.floor(-80.0, y0, -60.0, y1, 10.0);
    scene.floor(-100.0, -600.0, -40.0, -540.0, 0.0);
    let adts = [adt_a(), adt_b()];
    let files = testkit::scene_files(MAP, &scene, &adts, &settings, None);
    let resident: &[AdtKey] = if second_resident { &adts } else { &[adt_a()] };
    world_with(&settings, &files, resident, None)
}

#[test]
fn g24_a_column_over_a_bridge_returns_the_deck_and_the_river() {
    let world = bridge_world(true);
    let mut query = world.query(4_096).unwrap();
    let column = query.snap_xy(-70.0, -60.0, 3.0, &walker(), None).unwrap();
    assert!(!column.truncated);
    assert!(column.missing.is_empty());
    let first = &column.candidates[0];
    assert!(near(first.point.z, 10.0, 0.05), "{first:?}");
    assert!(near(first.moved_yd, 0.0, 1e-3));
    assert!(
        column
            .candidates
            .windows(2)
            .all(|pair| pair[0].moved_yd <= pair[1].moved_yd)
    );
    let heights: Vec<f32> = column.candidates.iter().map(|snap| snap.point.z).collect();
    assert!(heights.iter().any(|z| near(*z, 0.0, 0.05)), "{heights:?}");

    let levels = column.levels(3.0);
    assert_eq!(levels.len(), 2, "{heights:?}");
    assert!(near(levels[0].point.z, 10.0, 0.05));
    assert!(near(levels[1].point.z, 0.0, 0.05));
    assert_eq!(levels[0].poly, first.poly);
    assert_eq!(column.levels(30.0).len(), 1);
}

#[test]
fn g24_a_column_names_the_known_adts_that_are_not_resident() {
    let world = bridge_world(false);
    let mut query = world.query(4_096).unwrap();
    let near_border = query.snap_xy(-70.0, -525.0, 20.0, &walker(), None).unwrap();
    assert_eq!(near_border.missing, [adt_b()]);
    let inside = query.snap_xy(-70.0, -60.0, 20.0, &walker(), None).unwrap();
    assert!(inside.missing.is_empty());

    let full = bridge_world(true);
    let mut query = full.query(4_096).unwrap();
    let both = query.snap_xy(-70.0, -525.0, 20.0, &walker(), None).unwrap();
    assert!(both.missing.is_empty());
}

#[test]
fn g24_a_column_far_from_every_polygon_returns_nothing() {
    let world = bridge_world(true);
    let mut query = world.query(4_096).unwrap();
    let column = query
        .snap_xy(-400.0, -300.0, 10.0, &walker(), None)
        .unwrap();
    assert!(column.candidates.is_empty());
    assert!(!column.truncated);
    assert!(column.missing.is_empty());
}

#[test]
fn g24_a_column_over_more_than_the_polygon_cap_is_truncated() {
    let settings = NavSettings {
        max_verts_per_poly: 3,
        max_edge_len_cells: 12,
        ..testkit::settings(1)
    };
    let mut scene = Scene::new();
    scene.floor(-266.0, -266.0, 0.0, 0.0, 0.0);
    let world = world_of(&scene, &settings, &[adt_a()]);
    let mut query = world.query(4_096).unwrap();
    let wide = query
        .snap_xy(-130.0, -130.0, 200.0, &walker(), None)
        .unwrap();
    assert!(wide.truncated);
    assert_eq!(wide.candidates.len(), crate::SNAP_MAX_POLYS);
    let narrow = query.snap_xy(-130.0, -130.0, 2.0, &walker(), None).unwrap();
    assert!(!narrow.truncated);
    assert!(!narrow.candidates.is_empty());
}

/// A region rule that answers `cost` inside a square of frame F and `Free` outside it.
struct Square {
    /// Smallest `x`.
    min_x: f32,
    /// Largest `x`.
    max_x: f32,
    /// Smallest `y`.
    min_y: f32,
    /// Largest `y`.
    max_y: f32,
    /// The answer inside the square.
    inside: RegionCost,
}

impl Square {
    /// Whether the point is inside the square.
    fn holds(&self, x: f32, y: f32) -> bool {
        x > self.min_x && x < self.max_x && y > self.min_y && y < self.max_y
    }
}

impl RegionRule for Square {
    fn rule(&self, centroid: WorldPoint) -> RegionCost {
        if self.holds(centroid.x, centroid.y) {
            self.inside
        } else {
            RegionCost::Free
        }
    }
}

/// A penalty of `factor` for the square.
fn penalty(factor: f32, square: (f32, f32, f32, f32)) -> Square {
    Square {
        min_x: square.0,
        max_x: square.1,
        min_y: square.2,
        max_y: square.3,
        inside: RegionCost::Penalty(PenaltyFactor::new(factor).unwrap()),
    }
}

/// A world of a floor over sub-tile `(0, 0)` painted as a checkerboard of 20 yd squares between `-140` and `0`, so
/// that a region rule sees polygons no larger than a square.
fn checker_world() -> NavWorld {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    for column in 0..7u8 {
        for row in 0..7u8 {
            if (column + row) % 2 == 0 {
                continue;
            }
            let (west, north) = (
                -140.0 + 20.0 * f32::from(column),
                -140.0 + 20.0 * f32::from(row),
            );
            let outline = [
                (west, north),
                (west + 20.0, north),
                (west + 20.0, north + 20.0),
                (west, north + 20.0),
            ];
            scene.paint(&outline, -1.0, 1.0, SurfaceArea::ShallowWater);
        }
    }
    world_of(&scene, &settings, &[adt_a()])
}

#[test]
fn g25_a_penalty_makes_the_path_detour_only_when_the_detour_is_cheaper() {
    let world = checker_world();
    let mut query = world.query(4_096).unwrap();
    let from = snap_at(&mut query, point(-80.0, -130.0, 0.0));
    let to = snap_at(&mut query, point(-80.0, -10.0, 0.0));

    // Crossing 60 yd of the narrow square costs 180; going around it costs about 135.
    let narrow = penalty(2.0, (-100.0, -60.0, -100.0, -40.0));
    let outcome = query.path(&from, &to, &walker(), Some(&narrow)).unwrap();
    let (corners, _, cost, length) = complete(outcome);
    assert!(length > 125.0 && cost < 150.0, "{cost} {length}");
    let core = penalty(2.0, (-99.9, -60.1, -99.9, -40.1));
    assert!(
        corners
            .iter()
            .all(|corner| !core.holds(corner.point.x, corner.point.y))
    );

    // The wide square costs 180 across and about 198 around, so the path stays straight.
    let wide = penalty(2.0, (-140.0, -20.0, -100.0, -40.0));
    let outcome = query.path(&from, &to, &walker(), Some(&wide)).unwrap();
    let (_, _, cost, length) = complete(outcome);
    assert!(near(length, 120.0, 1.0), "{length}");
    assert!(near(cost, 180.0, 8.0), "{cost}");
}

#[test]
fn g25_a_blocked_square_is_never_entered() {
    let world = checker_world();
    let mut query = world.query(4_096).unwrap();
    let from = snap_at(&mut query, point(-80.0, -130.0, 0.0));
    let to = snap_at(&mut query, point(-80.0, -10.0, 0.0));
    let blocked = Square {
        inside: RegionCost::Blocked,
        ..penalty(2.0, (-100.0, -60.0, -100.0, -40.0))
    };
    let outcome = query.path(&from, &to, &walker(), Some(&blocked)).unwrap();
    let (corners, _, _, length) = complete(outcome);
    // The path hugs the edge of the square, so the check keeps a margin of 0.1 yd.
    let core = penalty(2.0, (-99.9, -60.1, -99.9, -40.1));
    assert!(length > 125.0);
    assert!(
        corners
            .iter()
            .all(|corner| !core.holds(corner.point.x, corner.point.y))
    );

    let wall = Square {
        inside: RegionCost::Blocked,
        ..penalty(2.0, (-200.0, 100.0, -100.0, -40.0))
    };
    let outcome = query.path(&from, &to, &walker(), Some(&wall)).unwrap();
    assert!(matches!(
        outcome,
        PathOutcome::Incomplete {
            out_of_nodes: false,
            ..
        }
    ));
}

/// A ground floor over sub-tile `(0, 0)` with a walled room around a pillar, a platform 30 yd up, and two small
/// platforms joined by link 4.
fn escape_world() -> NavWorld {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    scene.wall((-120.0, -120.0), (-90.0, -120.0), 0.0, 4.0);
    scene.wall((-90.0, -120.0), (-90.0, -90.0), 0.0, 4.0);
    scene.wall((-90.0, -90.0), (-120.0, -90.0), 0.0, 4.0);
    scene.wall((-120.0, -90.0), (-120.0, -120.0), 0.0, 4.0);
    scene.solid_box(-106.0, -106.0, -102.0, -102.0, 0.0, 4.0);
    scene.floor(-50.0, -50.0, -20.0, -20.0, 30.0);
    scene.floor(-50.0, -100.0, -20.0, -70.0, 30.0);
    scene.link(4, point(-35.0, -45.0, 30.0), point(-35.0, -75.0, 30.0));
    world_of(&scene, &settings, &[adt_a()])
}

#[test]
fn g28_a_sealed_room_and_a_roof_are_closed_and_open_ground_escapes() {
    let world = escape_world();
    let mut query = world.query(crate::QUERY_NODES_SMALL).unwrap();
    let roof = snap_at(&mut query, point(-35.0, -30.0, 30.0));
    let sealed = snap_at(&mut query, point(-110.0, -95.0, 0.0));
    let ground = snap_at(&mut query, point(-40.0, -130.0, 0.0));
    let closed = crate::EscapeOutcome::Closed;
    let travel = walker();
    let roof_answer = query
        .component_escapes(&roof, 100.0, 4_096, &travel, None)
        .unwrap();
    assert_eq!(roof_answer, closed);
    let sealed_answer = query
        .component_escapes(&sealed, 100.0, 4_096, &travel, None)
        .unwrap();
    assert_eq!(sealed_answer, closed);
    let ground_answer = query
        .component_escapes(&ground, 30.0, 4_096, &travel, None)
        .unwrap();
    assert_eq!(ground_answer, crate::EscapeOutcome::Escapes);
}

#[test]
fn g28_the_visit_cap_and_a_link_make_a_closed_component_escape() {
    let world = escape_world();
    let mut query = world.query(crate::QUERY_NODES_SMALL).unwrap();
    let sealed = snap_at(&mut query, point(-110.0, -95.0, 0.0));
    let travel = walker();
    let capped = query
        .component_escapes(&sealed, 100.0, 1, &travel, None)
        .unwrap();
    assert_eq!(capped, crate::EscapeOutcome::Escapes);
    let uncapped = query
        .component_escapes(&sealed, 100.0, 4_096, &travel, None)
        .unwrap();
    assert_eq!(uncapped, crate::EscapeOutcome::Closed);

    let roof = snap_at(&mut query, point(-35.0, -30.0, 30.0));
    let with_link = profile(vec![(4, 0.0)], 1.0);
    let linked = query
        .component_escapes(&roof, 100.0, 4_096, &with_link, None)
        .unwrap();
    assert_eq!(linked, crate::EscapeOutcome::Escapes);
    let without = query
        .component_escapes(&roof, 100.0, 4_096, &travel, None)
        .unwrap();
    assert_eq!(without, crate::EscapeOutcome::Closed);
}

#[test]
fn g28_a_circle_that_reaches_a_non_resident_adt_asks_for_it() {
    let settings = testkit::settings(1);
    let mut scene = Scene::new();
    scene.floor(-130.0, -600.0, -10.0, -450.0, 0.0);
    let files = testkit::scene_files(MAP, &scene, &[adt_a(), adt_b()], &settings, None);
    let mut world = world_with(&settings, &files, &[adt_a()], None);
    let mut query = world.query(4_096).unwrap();
    let from = snap_at(&mut query, point(-70.0, -500.0, 0.0));
    let travel = walker();
    let near_border = query
        .component_escapes(&from, 100.0, 4_096, &travel, None)
        .unwrap();
    assert_eq!(near_border, crate::EscapeOutcome::NeedAdts(vec![adt_b()]));
    let short = query
        .component_escapes(&from, 20.0, 4_096, &travel, None)
        .unwrap();
    assert_eq!(short, crate::EscapeOutcome::Escapes);

    let prepared = world.prepare(adt_b(), files[1].1.clone()).unwrap();
    world.commit(prepared).unwrap();
    let mut loaded = world.query(4_096).unwrap();
    let both = loaded
        .component_escapes(&from, 100.0, 4_096, &travel, None)
        .unwrap();
    assert_eq!(both, crate::EscapeOutcome::Escapes);
}

/// A ground ramp of 20 degrees rising along `+x` over sub-tile `(0, 0)`, and the height of its plane at `x`.
fn slope_world() -> (NavWorld, impl Fn(f32) -> f32, (f32, f32, f32, f32)) {
    let settings = testkit::settings(1);
    let area = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.ramp(area, 0.0, 20.0, 0.0);
    let rise = testkit::narrow(20.0f64.to_radians().tan());
    let x0 = area.0;
    let plane = move |x: f32| (x - x0) * rise;
    (world_of(&scene, &settings, &[adt_a()]), plane, area)
}

#[test]
fn g29_the_height_of_a_polygon_follows_the_input_plane_within_the_detail_error() {
    let (world, plane, (x0, y0, x1, y1)) = slope_world();
    let mut query = world.query(4_096).unwrap();
    let mut checked = 0;
    let mut at_x = x0 + 10.0;
    while at_x < x1 - 10.0 {
        let mut at_y = y0 + 10.0;
        while at_y < y1 - 10.0 {
            let on_plane = point(at_x, at_y, plane(at_x));
            let snap = snap_at(&mut query, on_plane);
            let height = query.height_at(snap.poly, at_x, at_y).unwrap().unwrap();
            let offset = height - plane(at_x);
            assert!((-0.2..=0.63).contains(&offset), "{at_x} {at_y}: {offset}");
            checked += 1;
            at_y += 17.0;
        }
        at_x += 13.0;
    }
    assert!(checked > 50);

    let corner = snap_at(&mut query, point(x0 + 10.0, y0 + 10.0, plane(x0 + 10.0)));
    let outside = query.height_at(corner.poly, x1, y1).unwrap();
    assert_eq!(outside, None);
}

#[test]
fn g29_the_samples_along_a_corridor_are_on_it_and_a_sample_off_it_is_interpolated() {
    let (world, plane, (x0, y0, x1, y1)) = slope_world();
    let mut query = world.query(4_096).unwrap();
    let y = f32::midpoint(y0, y1);
    let from = snap_at(&mut query, point(x0 + 10.0, y, plane(x0 + 10.0)));
    let to = snap_at(&mut query, point(x1 - 10.0, y, plane(x1 - 10.0)));
    let (corners, corridor, _, length) = complete(query.path(&from, &to, &walker(), None).unwrap());

    let samples = query.sample_heights(&corridor, &corners, 5.0).unwrap();
    assert!(samples.len() > 20, "{} samples", samples.len());
    assert!(samples.iter().all(|sample| !sample.interpolated));
    for sample in &samples {
        let offset = sample.point.z - plane(sample.point.x);
        assert!((-0.2..=0.63).contains(&offset), "{offset}");
    }
    assert_eq!(
        samples.first().unwrap().point,
        corners.first().unwrap().point
    );
    assert_eq!(samples.last().unwrap().point, corners.last().unwrap().point);
    let count = u16::try_from(samples.len()).unwrap();
    assert!(near(f32::from(count), length / 5.0, 2.0));

    // A line that leaves the ramp has samples on no corridor polygon.
    let start = corners[0].clone();
    let off_ramp = PathCorner {
        point: WorldPoint {
            x: start.point.x,
            y: y1 + 40.0,
            z: start.point.z + 8.0,
        },
        ..start.clone()
    };
    let line = [start.clone(), off_ramp];
    let samples = query.sample_heights(&corridor, &line, 10.0).unwrap();
    let flagged: Vec<_> = samples
        .iter()
        .filter(|sample| sample.interpolated)
        .collect();
    assert!(!flagged.is_empty());
    let last = flagged.last().unwrap();
    let along = (last.point.y - start.point.y) / (y1 + 40.0 - start.point.y);
    assert!(near(last.point.z, start.point.z + 8.0 * along, 1e-3));
}

#[test]
fn g29_a_step_outside_the_range_is_refused() {
    let (world, plane, (x0, y0, ..)) = slope_world();
    let mut query = world.query(4_096).unwrap();
    let start = snap_at(&mut query, point(x0 + 10.0, y0 + 10.0, plane(x0 + 10.0)));
    let end = snap_at(&mut query, point(x0 + 40.0, y0 + 10.0, plane(x0 + 40.0)));
    let (corners, corridor, _, _) = complete(query.path(&start, &end, &walker(), None).unwrap());
    for step in [0.2, 101.0, f32::NAN, f32::INFINITY, 0.0, -1.0] {
        let refused = query.sample_heights(&corridor, &corners, step);
        assert!(
            matches!(refused, Err(NavError::InvalidArgument(_))),
            "{step}"
        );
    }
    for step in [0.25, 100.0] {
        assert!(
            query.sample_heights(&corridor, &corners, step).is_ok(),
            "{step}"
        );
    }
    assert!(
        query
            .sample_heights(&corridor, &[], 1.0)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn sample_heights_refuses_corners_that_are_not_finite_or_too_far_apart() {
    let (world, plane, (x0, y0, ..)) = slope_world();
    let mut query = world.query(4_096).unwrap();
    let start = snap_at(&mut query, point(x0 + 10.0, y0 + 10.0, plane(x0 + 10.0)));
    let end = snap_at(&mut query, point(x0 + 40.0, y0 + 10.0, plane(x0 + 40.0)));
    let (corners, corridor, _, _) = complete(query.path(&start, &end, &walker(), None).unwrap());
    let corner_at = |x: f32, y: f32| PathCorner {
        point: WorldPoint { x, y, z: 0.0 },
        ..corners[0].clone()
    };
    let broken = [corner_at(0.0, 0.0), corner_at(f32::NAN, 0.0)];
    assert!(matches!(
        query.sample_heights(&corridor, &broken, 1.0),
        Err(NavError::InvalidArgument(_))
    ));
    let far = [corner_at(0.0, 0.0), corner_at(1.0e9, 0.0)];
    assert!(matches!(
        query.sample_heights(&corridor, &far, 0.25),
        Err(NavError::InvalidArgument(_))
    ));
    // 1.2 million samples are just above the bound of 1,000,000.
    let over = [corner_at(0.0, 0.0), corner_at(3.0e5, 0.0)];
    assert!(matches!(
        query.sample_heights(&corridor, &over, 0.25),
        Err(NavError::InvalidArgument(_))
    ));
}

/// A floor over sub-tile `(0, 0)` with a grid of pillars, so that polygons are small and their indoor bit varies
/// along `y`.
fn pillar_floor() -> Scene {
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &testkit::settings(1));
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    for column in 0..6u8 {
        for row in 0..6u8 {
            let x = x0 + 20.0 + f32::from(row) * 18.0;
            let y = y0 + 20.0 + f32::from(column) * 18.0;
            scene.solid_box(x, y, x + 4.0, y + 4.0, 0.0, 4.0);
        }
    }
    scene
}

/// The pillar floor baked with indoor bits for `y <= -75`, or without any, and the path along `x = -74` from the
/// outdoor side to the indoor side for a traveller with `indoor_factor`.
fn indoor_path(with_bits: bool, indoor_factor: f32) -> Vec<PathCorner> {
    let settings = NavSettings {
        indoor_bits: with_bits,
        ..testkit::settings(1)
    };
    let source = testkit::HalfIndoor::new(-75.0);
    let indoor: Option<&dyn crate::source::IndoorSource> = with_bits.then_some(&source);
    let files = testkit::scene_files(MAP, &pillar_floor(), &[adt_a()], &settings, indoor);
    let world = world_with(&settings, &files, &[adt_a()], None);
    let traveller = profile(Vec::new(), indoor_factor);
    let mut query = world.query(4_096).unwrap();
    let from = query
        .snap(point(-74.0, -10.0, 0.0), 6.0, 6.0, &traveller, None)
        .unwrap()
        .unwrap();
    let to = query
        .snap(point(-74.0, -130.0, 0.0), 6.0, 6.0, &traveller, None)
        .unwrap()
        .unwrap();
    let (corners, _, _, _) = complete(query.path(&from, &to, &traveller, None).unwrap());
    corners
}

#[test]
fn indoor_a_path_is_split_where_the_indoor_bit_changes_and_keeps_its_geometry() {
    let plain = indoor_path(false, 1.0);
    let split = indoor_path(true, 1.0);
    assert!(plain.iter().all(|corner| !corner.indoor));
    assert!(split.len() > plain.len(), "{split:?}");
    assert!(!split.first().unwrap().indoor);
    assert!(split.last().unwrap().indoor);
    // Along the path the bit changes once, outdoor to indoor.
    let changes = split
        .windows(2)
        .filter(|pair| pair[0].indoor != pair[1].indoor)
        .count();
    assert_eq!(changes, 1, "{split:?}");
    // The split corners lie on the polyline of the plain path.
    let plain_length: f32 = plain.windows(2).map(|pair| gap(&pair[0], &pair[1])).sum();
    let split_length: f32 = split.windows(2).map(|pair| gap(&pair[0], &pair[1])).sum();
    assert!(
        near(plain_length, split_length, 0.01),
        "{plain_length} {split_length}"
    );
}

#[test]
fn indoor_the_factor_multiplies_the_cost_of_the_indoor_part_only() {
    let settings = NavSettings {
        indoor_bits: true,
        ..testkit::settings(1)
    };
    let source = testkit::HalfIndoor::new(-75.0);
    let files = testkit::scene_files(MAP, &pillar_floor(), &[adt_a()], &settings, Some(&source));
    let world = world_with(&settings, &files, &[adt_a()], None);
    let mut costs = Vec::new();
    let mut corners_of_run = Vec::new();
    for factor in [1.0, 2.0] {
        let traveller = profile(Vec::new(), factor);
        let mut query = world.query(4_096).unwrap();
        let from = query
            .snap(point(-74.0, -10.0, 0.0), 6.0, 6.0, &traveller, None)
            .unwrap()
            .unwrap();
        let to = query
            .snap(point(-74.0, -130.0, 0.0), 6.0, 6.0, &traveller, None)
            .unwrap()
            .unwrap();
        let (corners, _, cost, _) = complete(query.path(&from, &to, &traveller, None).unwrap());
        costs.push(cost);
        corners_of_run.push(corners);
    }
    let corners = &corners_of_run[0];
    let indoor_length: f32 = corners
        .windows(2)
        .filter(|pair| pair[0].indoor)
        .map(|pair| gap(&pair[0], &pair[1]))
        .sum();
    assert!(indoor_length > 20.0, "{indoor_length}");
    assert!(
        near(costs[1] - costs[0], indoor_length, 0.05),
        "{costs:?} {indoor_length}"
    );
}

/// A floor over sub-tile `(0, 0)` with a hazard band across `y` in `[-75, -65]` from `x = x_from` to the far edge.
fn hazard_world(x_from: f32) -> NavWorld {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    let outline = [(x_from, -75.0), (x1, -75.0), (x1, -65.0), (x_from, -65.0)];
    scene.paint(&outline, -1.0, 1.0, SurfaceArea::Hazard);
    let baked = testkit::bake_ok(&scene, &settings);
    let tile = testkit::tile_of(&baked, 0, 0);
    assert!(
        tile.polys.iter().any(|poly| poly.area == 4),
        "no hazard polygon"
    );
    world_of(&scene, &settings, &[adt_a()])
}

#[test]
fn a_hazard_floor_is_never_entered() {
    let blocked = hazard_world(-141.0);
    assert!(!is_complete(
        &blocked,
        point(-70.0, -120.0, 0.0),
        point(-70.0, -20.0, 0.0),
        &walker()
    ));

    let open = hazard_world(-60.0);
    let mut query = open.query(4_096).unwrap();
    let from = snap_at(&mut query, point(-30.0, -120.0, 0.0));
    let to = snap_at(&mut query, point(-30.0, -20.0, 0.0));
    let (corners, _, _, length) = complete(query.path(&from, &to, &walker(), None).unwrap());
    assert!(
        corners
            .iter()
            .all(|corner| corner.area != SurfaceArea::Hazard)
    );
    // The path keeps to the free side of the band, a yard from the hazard edge at most.
    assert!(
        corners
            .iter()
            .all(|corner| !(-75.0..=-65.0).contains(&corner.point.y) || corner.point.x < -59.0)
    );
    assert!(length > 100.0);

    let inside = query
        .snap(point(-30.0, -70.0, 0.0), 1.0, 6.0, &walker(), None)
        .unwrap();
    assert!(inside.is_none());
}

#[test]
fn a_handle_of_another_world_is_refused_by_every_query() {
    let (first, plane, (x0, y0, ..)) = slope_world();
    let (second, _, _) = slope_world();
    let mut owner = first.query(4_096).unwrap();
    let start = snap_at(&mut owner, point(x0 + 10.0, y0 + 10.0, plane(x0 + 10.0)));
    let end = snap_at(&mut owner, point(x0 + 40.0, y0 + 10.0, plane(x0 + 40.0)));
    let (corners, corridor, _, _) = complete(owner.path(&start, &end, &walker(), None).unwrap());

    let mut stranger = second.query(4_096).unwrap();
    let travel = walker();
    assert!(matches!(
        stranger.path(&start, &end, &travel, None),
        Err(NavError::ForeignHandle)
    ));
    let own = snap_at(&mut stranger, point(x0 + 10.0, y0 + 10.0, plane(x0 + 10.0)));
    assert!(matches!(
        stranger.path(&own, &end, &travel, None),
        Err(NavError::ForeignHandle)
    ));
    assert!(matches!(
        stranger.component_escapes(&start, 10.0, 10, &travel, None),
        Err(NavError::ForeignHandle)
    ));
    assert!(matches!(
        stranger.height_at(start.poly, start.point.x, start.point.y),
        Err(NavError::ForeignHandle)
    ));
    assert!(matches!(
        stranger.sample_heights(&corridor, &corners, 1.0),
        Err(NavError::ForeignHandle)
    ));
}

#[test]
fn a_query_needs_a_pool_of_one_to_65535_nodes() {
    let (world, _, _) = slope_world();
    for nodes in [0usize, 65_536, usize::MAX] {
        assert!(
            matches!(world.query(nodes), Err(NavError::InvalidArgument(_))),
            "{nodes}"
        );
    }
    for nodes in [1usize, 65_535] {
        assert!(world.query(nodes).is_ok(), "{nodes}");
    }
}

#[test]
fn queries_refuse_arguments_that_are_not_finite_or_out_of_range() {
    let (world, plane, (x0, y0, ..)) = slope_world();
    let mut query = world.query(4_096).unwrap();
    let travel = walker();
    let on_plane = point(x0 + 10.0, y0 + 10.0, plane(x0 + 10.0));
    let snap = snap_at(&mut query, on_plane);
    let is_refused =
        |result: Result<(), NavError>| matches!(result, Err(NavError::InvalidArgument(_)));

    for (x, y, half) in [
        (f32::NAN, 0.0, 10.0),
        (0.0, f32::INFINITY, 10.0),
        (0.0, 0.0, 0.0),
        (0.0, 0.0, -1.0),
        (0.0, 0.0, 200.5),
        (0.0, 0.0, f32::NAN),
    ] {
        assert!(
            is_refused(query.snap_xy(x, y, half, &travel, None).map(drop)),
            "{x} {y} {half}"
        );
    }
    assert!(query.snap_xy(0.0, 0.0, 200.0, &travel, None).is_ok());

    let bad_points = [
        (point(f32::NAN, 0.0, 0.0), 1.0, 1.0),
        (point(0.0, f32::NEG_INFINITY, 0.0), 1.0, 1.0),
        (point(0.0, 0.0, f32::NAN), 1.0, 1.0),
        (on_plane, 0.0, 1.0),
        (on_plane, 1.0, -2.0),
        (on_plane, f32::NAN, 1.0),
    ];
    for (p, xy, z) in bad_points {
        assert!(
            is_refused(query.snap(p, xy, z, &travel, None).map(drop)),
            "{p:?} {xy} {z}"
        );
    }

    for (radius, visited) in [(0.0, 10), (500.5, 10), (f32::NAN, 10), (10.0, 0)] {
        let result = query
            .component_escapes(&snap, radius, visited, &travel, None)
            .map(drop);
        assert!(is_refused(result), "{radius} {visited}");
    }
    for (x, y) in [(f32::NAN, 0.0), (0.0, f32::INFINITY)] {
        assert!(is_refused(query.height_at(snap.poly, x, y).map(drop)));
    }
}

/// Checks that a query answered or refused its argument with `InvalidArgument`; any other error means the argument
/// reached the library unchecked.
fn refused_or_ok(result: Result<(), NavError>) {
    match result {
        Ok(()) | Err(NavError::InvalidArgument(_)) => {}
        Err(other) => panic!("{other:?}"),
    }
}

#[test]
fn queries_never_panic_on_extreme_numbers() {
    let (world, plane, (x0, y0, ..)) = slope_world();
    let mut query = world.query(256).unwrap();
    let travel = walker();
    let snap = snap_at(&mut query, point(x0 + 10.0, y0 + 10.0, plane(x0 + 10.0)));
    let values = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        0.25,
        100.0,
        1.0e-30,
        1.0e30,
        -1.0e30,
        f32::MAX,
        f32::MIN,
        f32::MIN_POSITIVE,
        f32::EPSILON,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];
    for &a in &values {
        for &b in &values {
            refused_or_ok(query.snap_xy(a, b, 5.0, &travel, None).map(drop));
            refused_or_ok(query.snap_xy(0.0, 0.0, a, &travel, None).map(drop));
            refused_or_ok(
                query
                    .snap(point(a, b, a), 5.0, 5.0, &travel, None)
                    .map(drop),
            );
            refused_or_ok(
                query
                    .snap(point(0.0, 0.0, 0.0), a, b, &travel, None)
                    .map(drop),
            );
            refused_or_ok(
                query
                    .component_escapes(&snap, a, 4, &travel, None)
                    .map(drop),
            );
            refused_or_ok(query.height_at(snap.poly, a, b).map(drop));
        }
    }
}

/// A candidate of a column at height `z` that moved `moved_yd`, with the polygon number `id`.
fn candidate(id: u64, z: f32, moved_yd: f32) -> Snap {
    Snap {
        point: WorldPoint { x: 0.0, y: 0.0, z },
        moved_yd,
        area: SurfaceArea::Ground,
        indoor: false,
        island: 0,
        poly: PolyHandle {
            world_id: 1,
            poly: id,
        },
        on_mesh: [0.0, z, 0.0],
    }
}

/// The ids of the polygons the levels of `candidates` keep for `band`.
fn level_ids(candidates: Vec<Snap>, band: f32) -> Vec<u64> {
    let column = SnapColumn {
        candidates,
        truncated: false,
        missing: Vec::new(),
    };
    column
        .levels(band)
        .iter()
        .map(|snap| snap.poly.poly)
        .collect()
}

#[test]
fn levels_group_candidates_within_the_band_of_the_highest_member_and_keep_the_closest() {
    let candidates = vec![
        candidate(1, 10.0, 2.0),
        candidate(2, 8.5, 0.1),
        candidate(3, 7.0, 0.0),
        candidate(4, 6.9, 0.0),
        candidate(5, 0.0, 1.0),
        candidate(6, -0.5, 3.0),
    ];
    // 7.0 is exactly 3 below the top of its level and joins it; 6.9 starts the next level; 0.0 is too far below
    // it and starts the last one, which -0.5 joins.
    assert_eq!(level_ids(candidates.clone(), 3.0), [3, 4, 5]);
    assert_eq!(level_ids(candidates.clone(), 0.0), [1, 2, 3, 4, 5, 6]);
    assert_eq!(level_ids(candidates.clone(), 100.0), [3]);
    assert_eq!(level_ids(Vec::new(), 3.0), Vec::<u64>::new());
    assert_eq!(level_ids(candidates.clone(), -5.0), [1, 2, 3, 4, 5, 6]);
    assert_eq!(level_ids(candidates, f32::NAN), [1, 2, 3, 4, 5, 6]);
}

#[test]
fn levels_prefer_the_higher_member_when_two_moved_the_same() {
    let tied = vec![candidate(1, 5.0, 1.0), candidate(2, 5.5, 1.0)];
    assert_eq!(level_ids(tied, 3.0), [2]);
}

#[test]
fn heights_and_snaps_report_the_floor_height_without_the_surface_bias() {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 3.0);
    let world = world_of(&scene, &settings, &[adt_a()]);
    let mut query = world.query(4_096).unwrap();
    let snap = snap_at(&mut query, point(-60.0, -60.0, 3.0));
    assert!(near(snap.point.z, 3.0, 0.05), "{}", snap.point.z);
    let height = query.height_at(snap.poly, -50.0, -70.0).unwrap().unwrap();
    assert!(near(height, 3.0, 0.05), "{height}");
    let column = query.snap_xy(-60.0, -60.0, 3.0, &walker(), None).unwrap();
    assert!(!column.candidates.is_empty());
    assert!(
        column
            .candidates
            .iter()
            .all(|candidate| near(candidate.point.z, 3.0, 0.05)),
        "{:?}",
        column.candidates
    );
}

#[test]
fn a_hazard_floor_is_left_out_of_the_column() {
    let hazard = hazard_world(-141.0);
    let mut query = hazard.query(4_096).unwrap();
    let over_band = query.snap_xy(-30.0, -70.0, 3.0, &walker(), None).unwrap();
    assert!(
        over_band.candidates.is_empty(),
        "{:?}",
        over_band.candidates
    );
    // A box reaching past the band finds the ground beside it and never the hazard.
    let beside = query.snap_xy(-30.0, -70.0, 12.0, &walker(), None).unwrap();
    assert!(!beside.candidates.is_empty());
    assert!(
        beside
            .candidates
            .iter()
            .all(|candidate| candidate.area != SurfaceArea::Hazard)
    );
}

/// A floor with, when `ringed`, a hazard ring 4 yd wide around a ground island of 32 yd centred at `(-60, -80)`.
fn island_world(ringed: bool) -> NavWorld {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    let (west, east, south, north) = (-80.0, -40.0, -100.0, -60.0);
    let band = 4.0;
    if ringed {
        let rings = [
            [
                (west, south),
                (east, south),
                (east, south + band),
                (west, south + band),
            ],
            [
                (west, north - band),
                (east, north - band),
                (east, north),
                (west, north),
            ],
            [
                (west, south),
                (west + band, south),
                (west + band, north),
                (west, north),
            ],
            [
                (east - band, south),
                (east, south),
                (east, north),
                (east - band, north),
            ],
        ];
        for outline in &rings {
            scene.paint(outline, -1.0, 1.0, SurfaceArea::Hazard);
        }
    }
    world_of(&scene, &settings, &[adt_a()])
}

#[test]
fn a_hazard_ring_seals_the_escape_circle() {
    let center = point(-60.0, -80.0, 0.0);
    let free = island_world(false);
    let mut query = free.query(4_096).unwrap();
    let from = snap_at(&mut query, center);
    let outcome = query
        .component_escapes(&from, 30.0, 4_096, &walker(), None)
        .unwrap();
    assert_eq!(outcome, EscapeOutcome::Escapes);

    let ringed = island_world(true);
    let mut query = ringed.query(4_096).unwrap();
    let from = snap_at(&mut query, center);
    let outcome = query
        .component_escapes(&from, 30.0, 4_096, &walker(), None)
        .unwrap();
    assert_eq!(outcome, EscapeOutcome::Closed);
}

/// The profile of `walker` with the ground cost `ground`.
fn ground_costing(ground: f32) -> CostProfile {
    let mut costs = [1.0; 9];
    costs[SurfaceArea::Ground as usize] = ground;
    let excluded = AreaSet::default().with(SurfaceArea::Hazard);
    CostProfile::new(costs, excluded, 7.0, Vec::new(), 1.0).unwrap()
}

/// A flat floor at height 3 over sub-tile `(0, 0)`.
fn raised_floor() -> NavWorld {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 3.0);
    world_of(&scene, &settings, &[adt_a()])
}

#[test]
fn the_corners_of_a_path_are_on_the_floor_without_the_surface_bias() {
    let world = raised_floor();
    let mut query = world.query(4_096).unwrap();
    let from = snap_at(&mut query, point(-100.0, -100.0, 3.0));
    let to = snap_at(&mut query, point(-30.0, -60.0, 3.0));
    let (corners, ..) = complete(query.path(&from, &to, &walker(), None).unwrap());
    assert!(corners.len() >= 2);
    for corner in &corners {
        assert!(near(corner.point.z, 3.0, 0.05), "{corner:?}");
    }
}

#[test]
fn the_cost_of_a_path_over_ground_is_its_length_times_the_ground_cost() {
    let world = raised_floor();
    let mut query = world.query(4_096).unwrap();
    let from = snap_at(&mut query, point(-100.0, -100.0, 3.0));
    let to = snap_at(&mut query, point(-30.0, -60.0, 3.0));

    let (_, _, plain_cost, plain_length) =
        complete(query.path(&from, &to, &ground_costing(1.0), None).unwrap());
    assert!(near(plain_cost, plain_length, plain_length * 0.01));
    let (_, _, double_cost, double_length) =
        complete(query.path(&from, &to, &ground_costing(2.0), None).unwrap());
    assert!(near(double_length, plain_length, 0.5));
    assert!(near(double_cost, 2.0 * double_length, double_length * 0.02));
}

/// A rule that blocks every polygon.
struct BlockEverything;

impl RegionRule for BlockEverything {
    fn rule(&self, _centroid: WorldPoint) -> RegionCost {
        RegionCost::Blocked
    }
}

#[test]
fn a_region_rule_applies_to_the_column_snap_and_escape_queries() {
    let world = checker_world();
    let mut query = world.query(4_096).unwrap();
    let travel = walker();
    let square = point(-110.0, -130.0, 0.0);

    let free = query
        .snap_xy(square.x, square.y, 3.0, &travel, None)
        .unwrap();
    assert!(!free.candidates.is_empty());
    let blocked = query
        .snap_xy(square.x, square.y, 3.0, &travel, Some(&BlockEverything))
        .unwrap();
    assert!(blocked.candidates.is_empty());

    let found = query.snap(square, 3.0, 3.0, &travel, None).unwrap();
    assert!(found.is_some());
    let refused = query
        .snap(square, 3.0, 3.0, &travel, Some(&BlockEverything))
        .unwrap();
    assert!(refused.is_none());

    // The painted square is smaller than the circle, so the circle escapes through its neighbours only when they
    // may be entered.
    let from = found.unwrap();
    let open = query
        .component_escapes(&from, 30.0, 4_096, &travel, None)
        .unwrap();
    assert_eq!(open, EscapeOutcome::Escapes);
    let sealed = query
        .component_escapes(&from, 30.0, 4_096, &travel, Some(&BlockEverything))
        .unwrap();
    assert_eq!(sealed, EscapeOutcome::Closed);
}

#[test]
fn a_polygon_the_islands_table_does_not_cover_is_a_bad_layout_never_island_zero() {
    let settings = testkit::settings(1);
    let scene = pillar_floor();
    let files = testkit::scene_files(MAP, &scene, &[adt_a()], &settings, None);
    let (adt, bytes) = &files[0];
    let mut record = testkit::island_adt(*adt, bytes, sha256(bytes));
    for subtile in &mut record.subtiles {
        subtile.poly_count = 1;
        subtile.runs = vec![(0, 1)];
    }
    let table = IslandTable::from_runs(1, vec![record]).unwrap();
    let world = world_with(&settings, &files, &[adt_a()], Some(table));
    let mut query = world.query(4_096).unwrap();

    let mut refused = 0;
    for step in 0..12u8 {
        let p = point(-120.0 + 8.0 * f32::from(step), -60.0, 0.0);
        match query.snap(p, 6.0, 6.0, &walker(), None) {
            Err(NavError::BadLayout("islands")) => refused += 1,
            Ok(Some(_)) => {}
            other => panic!("{other:?}"),
        }
    }
    assert!(refused > 0, "no polygon beyond the table was reached");
}

#[test]
fn a_route_that_needs_two_adts_lists_each_once_in_order() {
    let settings = testkit::settings(1);
    let adt_c = AdtKey { ax: 32, ay: 33 };
    let mut scene = Scene::new();
    scene.floor(-545.0, -545.0, -490.0, -490.0, 0.0);
    scene.floor(-470.0, -515.0, -455.0, -500.0, 0.0);
    scene.floor(-470.0, -545.0, -455.0, -515.0, 0.0);
    scene.floor(-490.0, -545.0, -470.0, -536.0, 0.0);
    let files = testkit::scene_files(MAP, &scene, &[adt_a(), adt_b(), adt_c], &settings, None);
    assert_eq!(files.len(), 3);
    let world = world_with(&settings, &files, &[adt_a()], None);
    let mut query = world.query(4_096).unwrap();
    let from = snap_at(&mut query, point(-500.0, -500.0, 0.0));
    let to = snap_at(&mut query, point(-462.0, -507.0, 0.0));

    let outcome = query.path(&from, &to, &walker(), None).unwrap();
    let mut expected = vec![adt_b(), adt_c];
    expected.sort();
    assert!(
        matches!(&outcome, PathOutcome::NeedAdts(adts) if *adts == expected),
        "{outcome:?}"
    );
}

#[test]
fn a_column_ignores_polygons_outside_the_height_range_of_the_map() {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    scene.floor(-80.0, y0, -60.0, y1, 10.0);
    let files = testkit::scene_files(MAP, &scene, &[adt_a()], &settings, None);
    let table = testkit::islands_by(&files, &|_, _| 0);
    let deck_height = |z_min: f32, z_max: f32| {
        let spec = WorldSpec {
            z_min,
            z_max,
            ..testkit::world_spec_with(&settings, MAP, &files, table.clone())
        };
        let mut world = NavWorld::new(spec).unwrap();
        let prepared = world.prepare(adt_a(), files[0].1.clone()).unwrap();
        world.commit(prepared).unwrap();
        let mut query = world.query(4_096).unwrap();
        let column = query.snap_xy(-70.0, -60.0, 3.0, &walker(), None).unwrap();
        column
            .candidates
            .iter()
            .any(|snap| near(snap.point.z, 10.0, 0.3))
    };
    assert!(deck_height(-50.0, 200.0));
    assert!(!deck_height(-5.0, 5.0));
}

#[test]
fn a_column_reaches_one_yard_beyond_the_height_range_of_the_map() {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    // The range tops out at 5 yd: the first floor lies a little under the 1 yd margin, the second a little over it.
    scene.floor(-80.0, y0, -60.0, y1, 5.8);
    scene.floor(-50.0, y0, -30.0, y1, 6.6);
    let files = testkit::scene_files(MAP, &scene, &[adt_a()], &settings, None);
    let table = testkit::islands_by(&files, &|_, _| 0);
    let spec = WorldSpec {
        z_min: -5.0,
        z_max: 5.0,
        ..testkit::world_spec_with(&settings, MAP, &files, table)
    };
    let mut world = NavWorld::new(spec).unwrap();
    let prepared = world.prepare(adt_a(), files[0].1.clone()).unwrap();
    world.commit(prepared).unwrap();
    let mut query = world.query(4_096).unwrap();
    let mut finds = |x: f32, z: f32| {
        let column = query.snap_xy(x, -60.0, 3.0, &walker(), None).unwrap();
        column
            .candidates
            .iter()
            .any(|snap| near(snap.point.z, z, 0.3))
    };
    assert!(finds(-70.0, 5.8));
    assert!(!finds(-40.0, 6.6));
}

#[test]
fn a_column_reaches_one_yard_below_the_height_range_of_the_map() {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    // The range bottoms out at -5 yd. A polygon is found while its surface is within about 1 yd of the box floor plus
    // the climb height its bounds are padded with: the first floor lies inside that reach, the second just past it.
    scene.floor(-80.0, y0, -60.0, y1, -6.2);
    scene.floor(-50.0, y0, -30.0, y1, -6.8);
    let files = testkit::scene_files(MAP, &scene, &[adt_a()], &settings, None);
    let table = testkit::islands_by(&files, &|_, _| 0);
    let spec = WorldSpec {
        z_min: -5.0,
        z_max: 5.0,
        ..testkit::world_spec_with(&settings, MAP, &files, table)
    };
    let mut world = NavWorld::new(spec).unwrap();
    let prepared = world.prepare(adt_a(), files[0].1.clone()).unwrap();
    world.commit(prepared).unwrap();
    let mut query = world.query(4_096).unwrap();
    let mut finds = |x: f32, z: f32| {
        let column = query.snap_xy(x, -60.0, 3.0, &walker(), None).unwrap();
        column
            .candidates
            .iter()
            .any(|snap| near(snap.point.z, z, 0.3))
    };
    assert!(finds(-70.0, -6.2));
    assert!(!finds(-40.0, -6.8));
}

#[test]
fn a_column_stays_inside_its_half_extent() {
    let world = bridge_world(true);
    let mut query = world.query(4_096).unwrap();
    // The deck ends at x = -60; the probe box spans x in [-59.5, -57.5] with a 1 yd half extent, 0.5 yd clear of it.
    let beside = query.snap_xy(-58.5, -60.0, 1.0, &walker(), None).unwrap();
    assert!(
        beside
            .candidates
            .iter()
            .all(|snap| !near(snap.point.z, 10.0, 0.3)),
        "{:?}",
        beside.candidates
    );
    let under = query.snap_xy(-70.0, -60.0, 1.0, &walker(), None).unwrap();
    assert!(
        under
            .candidates
            .iter()
            .any(|snap| near(snap.point.z, 10.0, 0.3))
    );
}

/// Two floors 40 yd apart over the same ground, joined by link 1 at `x = -70`, with the point to walk from on the
/// lower floor and the point to walk to on the upper one.
fn stacked_world() -> (NavWorld, WorldPoint, WorldPoint) {
    let settings = testkit::settings(1);
    let mut scene = Scene::new();
    scene.floor(-130.0, -100.0, -10.0, -40.0, 0.0);
    scene.floor(-130.0, -100.0, -10.0, -40.0, 40.0);
    scene.link(1, point(-70.0, -70.0, 0.0), point(-70.0, -70.0, 40.0));
    let from = point(-120.0, -70.0, 0.0);
    let to = point(-20.0, -70.0, 40.0);
    (world_of(&scene, &settings, &[adt_a()]), from, to)
}

#[test]
fn heights_along_a_path_to_a_floor_above_another_follow_the_upper_floor() {
    let (world, from, to) = stacked_world();
    let mut query = world.query(4_096).unwrap();
    let start = snap_at(&mut query, from);
    let end = snap_at(&mut query, to);
    let traveller = profile(vec![(1, 0.0)], 1.0);
    let (corners, corridor, ..) = complete(query.path(&start, &end, &traveller, None).unwrap());
    let samples = query.sample_heights(&corridor, &corners, 2.0).unwrap();
    let after_link: Vec<_> = samples
        .iter()
        .filter(|sample| sample.point.x > -68.0)
        .collect();
    assert!(after_link.len() > 10, "{} samples", after_link.len());
    for sample in after_link {
        assert!(near(sample.point.z, 40.0, 0.7), "{sample:?}");
    }
}

#[test]
fn g22_handles_do_not_depend_on_the_order_tiles_are_loaded() {
    let settings = testkit::settings(1);
    let files = testkit::scene_files(MAP, &u_scene(), &[adt_a(), adt_b()], &settings, None);
    let in_a = point(-110.0, -490.0, 0.0);
    let in_b = point(-70.0, -555.0, 0.0);
    let handles_after_loading = |order: [usize; 2]| {
        let mut world = world_with(&settings, &files, &[], None);
        for index in order {
            let prepared = world
                .prepare(files[index].0, files[index].1.clone())
                .unwrap();
            world.commit(prepared).unwrap();
        }
        let mut query = world.query(4_096).unwrap();
        (
            snap_at(&mut query, in_a).poly.poly,
            snap_at(&mut query, in_b).poly.poly,
        )
    };
    assert_eq!(handles_after_loading([0, 1]), handles_after_loading([1, 0]));
}

#[test]
fn link_id_is_preserved_when_start_or_end_sits_on_offmesh_endpoint() {
    let settings = testkit::settings(1);
    let mut scene = Scene::new();
    let bottom = point(-70.0, -520.0, 0.0);
    let top = point(-70.0, -521.0, 40.0);
    scene.floor(-130.0, -530.0, -10.0, -440.0, 0.0);
    scene.floor(-130.0, -640.0, -10.0, -515.0, 40.0);
    scene.link(1, bottom, top);
    let world = world_of(&scene, &settings, &[adt_a(), adt_b()]);

    let away_low = point(-70.0, -480.0, 0.0);
    let away_high = point(-70.0, -560.0, 40.0);
    let cases = [
        ("both-ends-off0", bottom, top),
        ("start-off0", bottom, away_high),
        ("end-off0", away_low, top),
        ("reversed-both-off0", top, bottom),
    ];

    for (label, from, to) in cases {
        let traveller = profile(vec![(1, 30.0)], 1.0);
        let mut query = world.query(4_096).unwrap();
        let start = snap_at(&mut query, from);
        let end = snap_at(&mut query, to);
        let (corners, _, cost, _) = complete(query.path(&start, &end, &traveller, None).unwrap());
        let link_corners: Vec<&PathCorner> = corners
            .iter()
            .filter(|corner| corner.link_id == Some(1))
            .collect();
        assert_eq!(
            link_corners.len(),
            1,
            "{label}: expected exactly one corner with link_id=1, got {corners:?}"
        );
        assert_eq!(link_corners[0].area, SurfaceArea::Elevator, "{label}");
        assert!(
            cost >= 30.0 * 7.0 - 0.1,
            "{label}: expected link ride+wait cost (>= 210), got {cost} for {corners:?}"
        );
    }
}

#[test]
fn path_with_exhaustion_reports_out_of_nodes_flag_separately_from_need_adts() {
    let settings = testkit::settings(1);
    let files = testkit::scene_files(MAP, &u_scene(), &[adt_a(), adt_b()], &settings, None);
    let world = world_with(&settings, &files, &[adt_a()], None);
    let from_pt = point(-110.0, -490.0, 0.0);
    let to_pt = point(-30.0, -490.0, 0.0);

    let mut roomy = world.query(4_096).unwrap();
    let from = snap_at(&mut roomy, from_pt);
    let to = snap_at(&mut roomy, to_pt);
    let (outcome, exhausted) = roomy
        .path_with_exhaustion(&from, &to, &walker(), None)
        .unwrap();
    assert!(matches!(&outcome, PathOutcome::NeedAdts(adts) if *adts == [adt_b()]));
    assert!(!exhausted, "roomy pool must not report out_of_nodes");

    // Pick a tiny node pool so the frontier touches the unloaded border and hits OUT_OF_NODES.
    let mut saw_exhausted = false;
    for pool in [1_usize, 2, 3, 4] {
        let mut tiny = world.query(pool).unwrap();
        let (o, e) = tiny
            .path_with_exhaustion(&from, &to, &walker(), None)
            .unwrap();
        if e {
            assert!(
                matches!(o, PathOutcome::NeedAdts(_) | PathOutcome::Incomplete { .. }),
                "{o:?}"
            );
            saw_exhausted = true;
            break;
        }
    }
    assert!(saw_exhausted, "expected OUT_OF_NODES with tiny node pool");
}
