//! Tests of `bake_adt` and `classify_slope` over the synthetic scenes of the test kit.
//!
//! Every scene stays inside one to four sub-tiles. Heights are chosen so that no span edge falls on a cell boundary of
//! the library height grid (cells of 0.2 yd, climb of 4 cells).

#![allow(
    clippy::float_cmp,
    reason = "the tests compare bytes the library and the parse copied, and exact zero areas"
)]

use navmesh_rs::detour::MeshTile;

use crate::area::SurfaceArea;
use crate::bake::{
    AdtBakeOutcome, BakeLimits, BakedLink, bake_adt, classify_slope, polygon_centre,
};
use crate::dnav::{DnavDetailMesh, DnavHeader, DnavPoly, DnavTile, parse_dnav};
use crate::error::NavError;
use crate::frame::WorldPoint;
use crate::settings::NavSettings;
use crate::testkit::{self, Counting, HalfIndoor, Scene, Scripted, point};
use crate::wnav::parse_wnav;

/// A short text for a bake result, so a failed assertion does not print every blob.
fn brief(result: &Result<AdtBakeOutcome, NavError>) -> String {
    match result {
        Ok(AdtBakeOutcome::Baked(bake)) => format!("baked {} sub-tiles", bake.subtiles.len()),
        Ok(AdtBakeOutcome::Empty) => "empty".to_string(),
        Err(error) => format!("{error:?}"),
    }
}

/// A scene with a flat floor at `z` that covers exactly the bordered box of sub-tile `(0, 0)`.
fn flat_scene(settings: &NavSettings, z: f32) -> Scene {
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, z);
    scene
}

/// The centre of sub-tile `(0, 0)` as `(x, y)`.
fn centre() -> (f32, f32) {
    let core = testkit::core_box(0, 0);
    (
        testkit::narrow(f64::midpoint(core.min_x, core.max_x)),
        testkit::narrow(f64::midpoint(core.min_y, core.max_y)),
    )
}

/// The polygons of a tile by area id with the horizontal area they cover, index 0 unused.
fn area_by_id(tile: &DnavTile) -> [f64; 9] {
    let mut totals = [0.0; 9];
    for index in testkit::ground_polygons(tile) {
        let area = usize::from(tile.polys[index].area);
        totals[area] += testkit::polygon_area(tile, index);
    }
    totals
}

#[test]
fn g1_a_flat_sub_tile_becomes_few_polygons_that_cover_it() {
    let settings = testkit::settings(1);
    let bake = testkit::bake_ok(&flat_scene(&settings, 0.0), &settings);
    let tile = testkit::tile_of(&bake, 0, 0);
    let core = testkit::core_box(0, 0);
    let expected = (core.max_x - core.min_x) * (core.max_y - core.min_y);
    let covered: f64 = testkit::ground_polygons(&tile)
        .iter()
        .map(|&index| testkit::polygon_area(&tile, index))
        .sum();
    let error = (covered - expected).abs() / expected;
    assert!(error < 0.001, "covered {covered} of {expected}");
    assert!(tile.polys.iter().all(|poly| poly.vert_count <= 6));
    assert!(tile.polys.iter().all(|poly| poly.area == 8));
}

/// Whether the polygons at the two sides of the line `y = split` of a scene with two floors are linked.
fn lip_is_crossable(lip: f32) -> bool {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let split = f32::midpoint(y0, y1);
    let base = 0.15;
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, split, base);
    scene.floor(x0, split, x1, y1, base + lip);
    scene.wall((x0, split), (x1, split), base, base + lip);
    let baked = testkit::bake_ok(&scene, &settings);
    let tile = testkit::tile_of(&baked, 0, 0);
    let x = f32::midpoint(x0, x1);
    let (low, high) = ((x, split - 5.0), (x, split + 5.0));
    assert!(testkit::polygon_at(&tile, low.0, low.1).is_some());
    assert!(testkit::polygon_at(&tile, high.0, high.1).is_some());
    testkit::is_linked(&tile, low, high)
}

#[test]
fn g2_only_a_lip_within_the_climb_joins_the_two_floors() {
    assert!(lip_is_crossable(0.7));
    assert!(!lip_is_crossable(0.9));
    assert!(!lip_is_crossable(1.5));
}

/// The area totals of sub-tile `(0, 0)` for a ramp, or `None` when nothing was baked.
fn ramp_areas(angle: f64, heading: f64) -> Option<[f64; 9]> {
    let settings = testkit::settings(1);
    let mut scene = Scene::new();
    scene.ramp(testkit::bordered(0, 0, &settings), 0.0, angle, heading);
    match testkit::bake(&scene, &settings).unwrap() {
        AdtBakeOutcome::Empty => None,
        AdtBakeOutcome::Baked(bake) => Some(area_by_id(&testkit::tile_of(&bake, 0, 0))),
    }
}

#[test]
fn g3_ramps_get_the_area_of_their_slope_and_the_steepest_none() {
    for heading in [0.0, 45.0] {
        let ground = ramp_areas(40.0, heading).unwrap();
        assert!(ground[8] > 1000.0 && ground[7] == 0.0, "{ground:?}");
        for angle in [46.5, 48.0, 49.5] {
            let steep = ramp_areas(angle, heading).unwrap();
            assert!(steep[7] > 1000.0 && steep[8] == 0.0, "{angle}: {steep:?}");
        }
        assert!(ramp_areas(52.0, heading).is_none());
    }
}

#[test]
fn g4_ground_beats_steep_where_spans_merge() {
    let settings = testkit::settings(1);
    let area = testkit::bordered(0, 0, &settings);
    let (x0, y0, x1, y1) = area;
    let mut scene = Scene::new();
    scene.ramp(area, 0.0, 48.0, 0.0);
    let steep_only = testkit::bake_ok(&scene, &settings);
    let steep_totals = area_by_id(&testkit::tile_of(&steep_only, 0, 0));
    assert!(steep_totals[7] > 1000.0);
    assert_eq!(steep_totals[8], 0.0);

    let (xc, yc) = (f32::midpoint(x0, x1), f32::midpoint(y0, y1));
    let ramp_height = (xc - x0) * testkit::narrow(48.0f64.to_radians().tan());
    scene.floor(xc - 4.0, yc - 4.0, xc + 4.0, yc + 4.0, ramp_height + 0.3);
    let merged = testkit::bake_ok(&scene, &settings);
    let merged_totals = area_by_id(&testkit::tile_of(&merged, 0, 0));
    assert!(merged_totals[8] > 0.0, "{merged_totals:?}");
}

/// Whether the polygons on both sides of a wall with a door of `width` yards are linked, for an agent of `radius`
/// cells.
fn door_is_passable(radius: u16, width: f32) -> bool {
    let settings = testkit::settings(radius);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let (xm, ym) = (f32::midpoint(x0, x1), f32::midpoint(y0, y1));
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    scene.wall((xm, y0), (xm, ym - width / 2.0), 0.0, 4.0);
    scene.wall((xm, ym + width / 2.0), (xm, y1), 0.0, 4.0);
    let bake = testkit::bake_ok(&scene, &settings);
    let tile = testkit::tile_of(&bake, 0, 0);
    assert!(testkit::polygon_at(&tile, xm - 5.0, ym).is_some());
    assert!(testkit::polygon_at(&tile, xm + 5.0, ym).is_some());
    testkit::is_linked(&tile, (xm - 5.0, ym), (xm + 5.0, ym))
}

#[test]
fn g9_a_door_is_passable_when_it_is_wider_than_the_eroded_agent() {
    // Cells are 0.267 yd: a door needs about 1.2 yd for a radius of 1 cell and 1.6 yd for 2 cells.
    let passable_at_radius_1 = [(0.8, false), (1.2, true), (1.6, true), (2.4, true)];
    for (width, expected) in passable_at_radius_1 {
        assert_eq!(
            door_is_passable(1, width),
            expected,
            "radius 1, width {width}"
        );
    }
    let passable_at_radius_2 = [(0.8, false), (1.2, false), (1.6, true), (2.4, true)];
    for (width, expected) in passable_at_radius_2 {
        assert_eq!(
            door_is_passable(2, width),
            expected,
            "radius 2, width {width}"
        );
    }
}

/// A scene of a floor with a grid of pillars inside sub-tile `(0, 0)`.
fn pillar_scene(settings: &NavSettings) -> Scene {
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, settings);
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

#[test]
fn g16_a_tile_over_the_polygon_cap_fails_with_the_sub_tile_and_the_counts() {
    let settings = testkit::settings(1);
    let scene = pillar_scene(&settings);
    let bake = testkit::bake_ok(&scene, &settings);
    let polys = bake.subtiles[0].polys;
    assert!(polys > 50, "the scene has only {polys} polygons");

    let limits = BakeLimits {
        max_polys: 50,
        ..BakeLimits::default()
    };
    let result = bake_adt(&scene, None, 1, testkit::adt(), &settings, &limits);
    match result {
        Err(NavError::TileCap {
            sub,
            what,
            count,
            limit,
        }) => {
            assert_eq!(sub, testkit::sub(0, 0));
            assert_eq!((what, count, limit), ("polys", polys, 50));
        }
        other => panic!("expected a TileCap, got {}", brief(&other)),
    }

    let limits = BakeLimits {
        max_verts: 10,
        ..BakeLimits::default()
    };
    let result = bake_adt(&scene, None, 1, testkit::adt(), &settings, &limits);
    assert!(
        matches!(
            result,
            Err(NavError::TileCap {
                what: "verts",
                limit: 10,
                ..
            })
        ),
        "{}",
        brief(&result)
    );
}

/// A scene with a floor and one vertical triangle that rises to `top` in the middle of sub-tile `(0, 0)`.
fn tall_scene(settings: &NavSettings, top: f32) -> Scene {
    let mut scene = flat_scene(settings, 0.0);
    let (x, y) = centre();
    scene.triangle(
        [point(x, y, 0.0), point(x + 1.0, y, 0.0), point(x, y, top)],
        None,
    );
    scene
}

#[test]
fn g17_a_column_over_the_height_grid_fails_before_any_triangle_is_fetched() {
    let settings = testkit::settings(1);
    let huge = tall_scene(&settings, 3500.0);
    let source = Counting::new(&huge);
    let result = bake_adt(
        &source,
        None,
        1,
        testkit::adt(),
        &settings,
        &BakeLimits::default(),
    );
    match result {
        Err(NavError::VerticalSpan { sub, span_yd }) => {
            assert_eq!(sub, testkit::sub(0, 0));
            assert!(span_yd > 3500.0, "{span_yd}");
        }
        other => panic!("expected a VerticalSpan, got {}", brief(&other)),
    }
    assert_eq!(source.calls(), 0);

    let allowed = tall_scene(&settings, 1000.0);
    let outcome = testkit::bake(&allowed, &settings).unwrap();
    assert!(matches!(outcome, AdtBakeOutcome::Baked(_)));
}

#[test]
fn adaptive_ch_bakes_tall_subtile_without_changing_settings_hash() {
    let settings = testkit::settings(1);
    let hash_before = settings.settings_hash();
    for top in [1700.0_f32, 2030.0_f32] {
        let tall = tall_scene(&settings, top);
        let outcome = testkit::bake(&tall, &settings).unwrap();
        let AdtBakeOutcome::Baked(bake) = outcome else {
            panic!("expected baked outcome for height {top}");
        };
        let tile = testkit::tile_of(&bake, 0, 0);
        assert!(
            (tile.header.walkable_climb - 0.75).abs() < 1e-4,
            "walkable_climb={}",
            tile.header.walkable_climb
        );
        assert!(
            (tile.header.walkable_height - 2.0).abs() < 1e-4,
            "walkable_height={}",
            tile.header.walkable_height
        );
    }
    assert_eq!(settings.settings_hash(), hash_before);
}

#[test]
fn polygon_centre_falls_back_to_own_verts_when_detail_tris_empty() {
    let make_tile = |vert_count: u8, tri_base: u32| DnavTile {
        header: DnavHeader {
            x: 0,
            y: 0,
            layer: 0,
            user_id: 0,
            poly_count: 1,
            vert_count: 3,
            max_link_count: 0,
            detail_mesh_count: 1,
            detail_vert_count: 0,
            detail_tri_count: 0,
            bv_node_count: 0,
            off_mesh_con_count: 0,
            off_mesh_base: 1,
            walkable_height: 2.0,
            walkable_radius: 0.3,
            walkable_climb: 0.8,
            bmin: [0.0; 3],
            bmax: [10.0; 3],
            bv_quant_factor: 1.0,
        },
        verts: vec![[3.0, 10.2, 6.0], [6.0, 10.2, 6.0], [3.0, 10.2, 9.0]],
        polys: vec![DnavPoly {
            first_link: 0,
            verts: [0, 1, 2, 0, 0, 0],
            neis: [0; 6],
            flags: 0x0101,
            vert_count,
            area: 8,
            kind: 0,
        }],
        detail_meshes: vec![DnavDetailMesh {
            vert_base: 0,
            tri_base,
            vert_count: 0,
            tri_count: 0,
        }],
        detail_verts: Vec::new(),
        detail_tris: Vec::new(),
        off_mesh_cons: Vec::new(),
    };

    // Valid ground polygon with zero detail triangles uses the mean of its own vertices, minus bias.
    let tile = make_tile(3, 0);
    let centre = polygon_centre(&tile, 0, 0.2).unwrap();
    // Recast [x, y, z] = [4.0, 10.2 - 0.2, 7.0] -> frame F [z, x, y] = [7.0, 4.0, 10.0].
    assert!((centre.x - 7.0).abs() < 1e-5, "{centre:?}");
    assert!((centre.y - 4.0).abs() < 1e-5, "{centre:?}");
    assert!((centre.z - 10.0).abs() < 1e-5, "{centre:?}");

    // Zero own vertices still fails as an inconsistent detail mesh.
    assert!(matches!(
        polygon_centre(&make_tile(0, 0), 0, 0.2),
        Err(NavError::Library { op: "dnav", .. })
    ));

    // Out-of-bounds tri_base still fails as an inconsistent detail mesh.
    assert!(matches!(
        polygon_centre(&make_tile(3, 1), 0, 0.2),
        Err(NavError::Library { op: "dnav", .. })
    ));
}

#[test]
fn g17_a_tiny_library_budget_is_a_memory_cap_of_the_sub_tile() {
    let settings = testkit::settings(1);
    let scene = flat_scene(&settings, 0.0);
    // Too small for the sink: the source sees the cap while it pushes.
    let tiny = BakeLimits {
        max_library_bytes: 20,
        ..BakeLimits::default()
    };
    let result = bake_adt(&scene, None, 1, testkit::adt(), &settings, &tiny);
    assert!(
        matches!(result, Err(NavError::MemoryCap { sub }) if sub == testkit::sub(0, 0)),
        "{}",
        brief(&result)
    );
    // Large enough for the sink but too small for the library stages.
    let small = BakeLimits {
        max_library_bytes: 200_000,
        ..BakeLimits::default()
    };
    let result = bake_adt(&scene, None, 1, testkit::adt(), &settings, &small);
    assert!(
        matches!(result, Err(NavError::MemoryCap { sub }) if sub == testkit::sub(0, 0)),
        "{}",
        brief(&result)
    );
}

#[test]
fn g19_a_triangle_is_walkable_with_its_top_facing_up_and_not_when_reversed() {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let corners = [
        point(x0, y0, 0.0),
        point(x1, y0, 0.0),
        point(x1, y1, 0.0),
        point(x0, y1, 0.0),
    ];
    let mut up = Scene::new();
    up.triangle([corners[0], corners[1], corners[2]], None);
    up.triangle([corners[0], corners[2], corners[3]], None);
    let bake = testkit::bake_ok(&up, &settings);
    assert!(bake.subtiles[0].stats.polys_by_area[8] > 0);

    let mut down = Scene::new();
    down.triangle([corners[2], corners[1], corners[0]], None);
    down.triangle([corners[3], corners[2], corners[0]], None);
    assert!(matches!(
        testkit::bake(&down, &settings).unwrap(),
        AdtBakeOutcome::Empty
    ));
}

#[test]
fn g20_two_bakes_of_one_input_encode_to_the_same_bytes() {
    let settings = testkit::settings(1);
    let scene = pillar_scene(&settings);
    let first = testkit::bake_ok(&scene, &settings);
    let second = testkit::bake_ok(&scene, &settings);
    let first_bytes = crate::encode_wnav(&first, &settings, [9; 16]).unwrap();
    let second_bytes = crate::encode_wnav(&second, &settings, [9; 16]).unwrap();
    assert!(first_bytes.len() > 1000);
    assert_eq!(first_bytes, second_bytes);
}

/// Asserts that the crate's parse of `bytes` equals the library's decode of the same bytes.
fn assert_parse_matches_library(bytes: &[u8]) {
    let ours = parse_dnav(bytes).unwrap();
    let library = MeshTile::parse(bytes.to_vec()).unwrap();
    let h = &library.header;
    assert_eq!(
        (
            ours.header.x,
            ours.header.y,
            ours.header.layer,
            ours.header.user_id
        ),
        (h.x, h.y, h.layer, h.user_id)
    );
    let counts = |a: u32, b: i32| i32::try_from(a).unwrap() == b;
    assert!(counts(ours.header.poly_count, h.poly_count));
    assert!(counts(ours.header.vert_count, h.vert_count));
    assert!(counts(ours.header.max_link_count, h.max_link_count));
    assert!(counts(ours.header.detail_mesh_count, h.detail_mesh_count));
    assert!(counts(ours.header.detail_vert_count, h.detail_vert_count));
    assert!(counts(ours.header.detail_tri_count, h.detail_tri_count));
    assert!(counts(ours.header.bv_node_count, h.bv_node_count));
    assert!(counts(ours.header.off_mesh_con_count, h.off_mesh_con_count));
    assert!(counts(ours.header.off_mesh_base, h.off_mesh_base));
    assert_eq!(ours.header.bmin, h.bmin);
    assert_eq!(ours.header.bmax, h.bmax);
    assert_eq!(ours.header.walkable_height, h.walkable_height);
    assert_eq!(ours.header.walkable_radius, h.walkable_radius);
    assert_eq!(ours.header.walkable_climb, h.walkable_climb);
    assert_eq!(ours.header.bv_quant_factor, h.bv_quant_factor);

    let flat = |values: &[[f32; 3]]| -> Vec<f32> { values.iter().flatten().copied().collect() };
    assert_eq!(flat(&ours.verts), library.verts);
    assert_eq!(flat(&ours.detail_verts), library.detail_verts);
    let tris: Vec<u8> = ours.detail_tris.iter().flatten().copied().collect();
    assert_eq!(tris, library.detail_tris);

    assert_eq!(ours.polys.len(), library.polys.len());
    for (mine, theirs) in ours.polys.iter().zip(&library.polys) {
        assert_eq!(mine.first_link, theirs.first_link);
        assert_eq!(mine.verts, theirs.verts);
        assert_eq!(mine.neis, theirs.neis);
        assert_eq!(mine.flags, theirs.flags);
        assert_eq!(mine.vert_count, theirs.vert_count);
        assert_eq!(mine.area, theirs.area());
        assert_eq!(mine.kind, theirs.poly_type());
    }
    assert_eq!(ours.detail_meshes.len(), library.detail_meshes.len());
    for (mine, theirs) in ours.detail_meshes.iter().zip(&library.detail_meshes) {
        assert_eq!(
            (
                mine.vert_base,
                mine.tri_base,
                mine.vert_count,
                mine.tri_count
            ),
            (
                theirs.vert_base,
                theirs.tri_base,
                theirs.vert_count,
                theirs.tri_count
            )
        );
    }
    assert_eq!(ours.off_mesh_cons.len(), library.off_mesh_cons.len());
    for (mine, theirs) in ours.off_mesh_cons.iter().zip(&library.off_mesh_cons) {
        assert_eq!(mine.pos, theirs.pos);
        assert_eq!(mine.rad, theirs.rad);
        assert_eq!(
            (mine.poly, mine.flags, mine.side, mine.user_id),
            (theirs.poly, theirs.flags, theirs.side, theirs.user_id)
        );
    }
}

#[test]
fn g33_the_dnav_parse_equals_the_library_decode_of_a_baked_tile() {
    let settings = testkit::settings(1);
    let mut scene = pillar_scene(&settings);
    let (x, y) = centre();
    scene.link(5, point(x, y + 30.0, 0.0), point(x + 20.0, y + 30.0, 0.0));
    scene.paint(
        &[
            (x - 30.0, y - 30.0),
            (x - 20.0, y - 30.0),
            (x - 20.0, y - 20.0),
        ],
        -1.0,
        1.0,
        SurfaceArea::Hazard,
    );
    let bake = testkit::bake_ok(&scene, &settings);
    let blob = &bake.subtiles[0];
    let tile = parse_dnav(&blob.dnav).unwrap();
    assert!(!tile.off_mesh_cons.is_empty());
    assert!(!tile.detail_tris.is_empty());
    assert_parse_matches_library(&blob.dnav);
}

#[test]
fn a_link_into_the_neighbour_adt_is_baked_into_the_sub_tile_of_its_first_end() {
    let settings = testkit::settings(1);
    let mut scene = flat_scene(&settings, 0.0);
    let (_, y) = centre();
    // End a is 5 yd south of the ADT border, end b 5 yd north of it, in the ADT above.
    scene.link(77, point(-5.0, y, 0.0), point(5.0, y, 0.0));
    let bake = testkit::bake_ok(&scene, &settings);
    assert_eq!(
        bake.links,
        [BakedLink {
            link_id: 77,
            sc: 0,
            sr: 0
        }]
    );
    let tile = testkit::tile_of(&bake, 0, 0);
    let link_polys: Vec<_> = tile.polys.iter().filter(|poly| poly.kind == 1).collect();
    assert_eq!(link_polys.len(), 1);
    assert_eq!((link_polys[0].area, link_polys[0].flags), (6, 0x0041));
    assert_eq!(tile.off_mesh_cons[0].user_id, 77);
    let blob = &bake.subtiles[0];
    assert_eq!(blob.stats.polys_by_area[6], 1);
    assert_eq!(blob.polys, tile.header.poly_count);
}

#[test]
fn a_link_to_a_diagonal_neighbour_sub_tile_is_in_reach() {
    let settings = testkit::settings(1);
    let mut scene = flat_scene(&settings, 0.0);
    let (x, y) = centre();
    // The centre of sub-tile (0, 0) is 66 yd from both its edges; 100 yd takes end b into sub-tile (1, 1).
    scene.link(8, point(x, y, 0.0), point(x - 100.0, y - 100.0, 0.0));
    let bake = testkit::bake_ok(&scene, &settings);
    assert_eq!(bake.links.len(), 1);
}

#[test]
fn a_link_that_ends_two_sub_tiles_away_fails_with_its_id() {
    let settings = testkit::settings(1);
    let mut scene = flat_scene(&settings, 0.0);
    let (x, y) = centre();
    scene.link(78, point(x, y, 0.0), point(x, y - 240.0, 0.0));
    let result = testkit::bake(&scene, &settings);
    assert!(
        matches!(result, Err(NavError::LinkOutOfReach { link_id: 78 })),
        "{}",
        brief(&result)
    );

    let mut off_map = flat_scene(&settings, 0.0);
    off_map.link(79, point(x, y, 0.0), point(x, 40_000.0, 0.0));
    let result = testkit::bake(&off_map, &settings);
    assert!(matches!(
        result,
        Err(NavError::LinkOutOfReach { link_id: 79 })
    ));
}

#[test]
fn links_that_break_a_rule_are_input_errors() {
    let settings = testkit::settings(1);
    let (x, y) = centre();
    let good = crate::OffMeshLink {
        link_id: 1,
        a: point(x, y, 0.0),
        b: point(x + 5.0, y, 0.0),
        radius_yd: 0.6,
        bidirectional: false,
    };
    let broken = [
        crate::OffMeshLink {
            radius_yd: -1.0,
            ..good.clone()
        },
        crate::OffMeshLink {
            b: point(f32::NAN, y, 0.0),
            ..good.clone()
        },
        crate::OffMeshLink {
            a: point(x + 500.0, y, 0.0),
            ..good.clone()
        },
    ];
    for link in broken {
        let mut source = Scripted::silent();
        source.links = vec![link];
        let result = bake_adt(
            &source,
            None,
            1,
            testkit::adt(),
            &settings,
            &BakeLimits::default(),
        );
        assert!(
            matches!(result, Err(NavError::Input(_))),
            "{}",
            brief(&result)
        );
    }
}

/// The scene of the indoor tests: two floors with a gap, and a link that starts on the indoor floor.
fn indoor_scene(settings: &NavSettings) -> (Scene, f32) {
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, settings);
    let split = f32::midpoint(y0, y1);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, split - 1.0, 0.0);
    scene.floor(x0, split + 1.0, x1, y1, 0.0);
    scene.link(
        3,
        point(-60.0, split - 20.0, 0.0),
        point(-50.0, split - 20.0, 0.0),
    );
    (scene, split)
}

#[test]
fn indoor_bits_mark_exactly_the_polygons_of_the_indoor_half_and_round_trip() {
    let settings = NavSettings {
        indoor_bits: true,
        ..testkit::settings(1)
    };
    let (scene, split) = indoor_scene(&settings);
    let source = HalfIndoor::new(split);
    let outcome = bake_adt(
        &scene,
        Some(&source),
        1,
        testkit::adt(),
        &settings,
        &BakeLimits::default(),
    );
    let AdtBakeOutcome::Baked(bake) = outcome.unwrap() else {
        panic!("the bake is empty");
    };
    let blob = bake
        .subtiles
        .iter()
        .find(|b| (b.sc, b.sr) == (0, 0))
        .unwrap();
    let bits = blob.indoor.as_ref().unwrap();
    assert_eq!(bits.len(), usize::try_from(blob.polys).unwrap().div_ceil(8));

    let tile = parse_dnav(&blob.dnav).unwrap();
    let mut indoor_count = 0;
    let mut outdoor_count = 0;
    for (index, poly) in tile.polys.iter().enumerate() {
        let bit = bits[index / 8] & (1 << (index % 8)) != 0;
        if poly.kind == 1 {
            assert!(!bit, "the link polygon has a bit");
            continue;
        }
        let expected = testkit::polygon_mean(&tile, index).1 <= split;
        assert_eq!(bit, expected, "polygon {index}");
        if bit {
            indoor_count += 1;
        } else {
            outdoor_count += 1;
        }
    }
    assert!(indoor_count > 0 && outdoor_count > 0);

    let climb = 4.0 * 0.2;
    let seen = source.seen_max_dz.lock().unwrap();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|dz| (dz - climb).abs() < 1e-6));

    // The floor is at z = 0: the point handed to the source has the bias of one cell taken off the library height,
    // and lies inside the bordered box of the sub-tile.
    let points = source.seen_points.lock().unwrap();
    let core = testkit::core_box(0, 0);
    for p in points
        .iter()
        .filter(|p| f64::from(p.x) > core.min_x - 2.0 && f64::from(p.x) < core.max_x + 2.0)
    {
        assert!(p.z.abs() < 0.01, "{p:?}");
    }
    assert!(points.iter().all(|p| p.x.is_finite() && p.y.is_finite()));

    let encoded = crate::encode_wnav(&bake, &settings, [1; 16]).unwrap();
    let parsed = parse_wnav(&encoded).unwrap();
    let record = parsed
        .records
        .iter()
        .find(|r| (r.sc, r.sr) == (0, 0))
        .unwrap();
    assert_eq!(record.indoor, Some(bits.as_slice()));
}

#[test]
fn an_indoor_source_must_be_given_exactly_when_indoor_bits_are_set() {
    let off = testkit::settings(1);
    let scene = flat_scene(&off, 0.0);
    let source = HalfIndoor::new(0.0);
    let given = bake_adt(
        &scene,
        Some(&source),
        1,
        testkit::adt(),
        &off,
        &BakeLimits::default(),
    );
    assert!(
        matches!(given, Err(NavError::InvalidArgument(_))),
        "{}",
        brief(&given)
    );

    let on = NavSettings {
        indoor_bits: true,
        ..off
    };
    let missing = bake_adt(&scene, None, 1, testkit::adt(), &on, &BakeLimits::default());
    assert!(
        matches!(missing, Err(NavError::InvalidArgument(_))),
        "{}",
        brief(&missing)
    );
    assert!(source.seen_max_dz.lock().unwrap().is_empty());
}

#[test]
fn invalid_settings_are_reported_before_the_source_is_asked() {
    let settings = NavSettings {
        subtiles_per_adt: 3,
        ..testkit::settings(1)
    };
    let scene = flat_scene(&testkit::settings(1), 0.0);
    let source = Counting::new(&scene);
    let result = bake_adt(
        &source,
        None,
        1,
        testkit::adt(),
        &settings,
        &BakeLimits::default(),
    );
    assert!(
        matches!(result, Err(NavError::InvalidSettings(_))),
        "{}",
        brief(&result)
    );
    assert_eq!(source.total_calls(), 0);
}

#[test]
fn sinks_report_the_rules_a_source_breaks_through_bake_adt() {
    let settings = testkit::settings(1);
    let bake_with = |source: &Scripted| {
        bake_adt(
            source,
            None,
            1,
            testkit::adt(),
            &settings,
            &BakeLimits::default(),
        )
    };
    let tri = |x: f32| {
        [
            point(x, -50.0, 0.0),
            point(x + 1.0, -50.0, 0.0),
            point(x, -49.0, 0.0),
        ]
    };

    let mut source = Scripted::silent();
    source.on_triangles = Box::new(move |out| {
        out.push(2, tri(-60.0), None)?;
        out.push(2, tri(-61.0), None)
    });
    assert!(matches!(bake_with(&source), Err(NavError::Input(_))));

    let mut source = Scripted::silent();
    source.on_triangles = Box::new(|out| {
        out.push(
            1,
            [
                point(f32::NAN, 0.0, 0.0),
                point(1.0, 0.0, 0.0),
                point(0.0, 1.0, 0.0),
            ],
            None,
        )
    });
    assert!(matches!(bake_with(&source), Err(NavError::Input(_))));

    let outline = [
        (-60.0, -60.0),
        (-50.0, -60.0),
        (-50.0, -50.0),
        (-60.0, -50.0),
    ];
    let mut source = Scripted::silent();
    source.on_paints = Box::new(move |out| out.push(1, &outline, 2.0, 1.0, SurfaceArea::Hazard));
    assert!(matches!(bake_with(&source), Err(NavError::Input(_))));

    let mut source = Scripted::silent();
    source.on_paints = Box::new(move |out| out.push(1, &outline, 0.0, 1.0, SurfaceArea::Elevator));
    assert!(matches!(bake_with(&source), Err(NavError::Input(_))));

    let bow_tie = [
        (-60.0, -60.0),
        (-50.0, -50.0),
        (-50.0, -60.0),
        (-60.0, -50.0),
    ];
    let mut source = Scripted::silent();
    source.on_paints = Box::new(move |out| out.push(1, &bow_tie, 0.0, 1.0, SurfaceArea::Hazard));
    assert!(matches!(bake_with(&source), Err(NavError::Input(_))));

    // A source error passes through untouched.
    let mut source = Scripted::silent();
    source.on_triangles = Box::new(|_| Err(NavError::BadLayout("source failed")));
    assert!(matches!(
        bake_with(&source),
        Err(NavError::BadLayout("source failed"))
    ));
}

#[test]
fn degenerate_triangles_are_counted_in_the_sub_tile_stats() {
    let settings = testkit::settings(1);
    let mut scene = flat_scene(&settings, 0.0);
    let (x, y) = centre();
    scene.triangle(
        [
            point(x, y, 0.0),
            point(x + 1.0, y, 0.0),
            point(x + 2.0, y, 0.0),
        ],
        None,
    );
    let bake = testkit::bake_ok(&scene, &settings);
    let blob = bake
        .subtiles
        .iter()
        .find(|b| (b.sc, b.sr) == (0, 0))
        .unwrap();
    assert_eq!(blob.stats.degenerate_dropped, 1);
}

#[test]
fn painted_bands_change_the_area_of_the_spans_they_cover() {
    let settings = testkit::settings(1);
    let (x, y) = centre();
    let square = [
        (x - 10.0, y - 10.0),
        (x + 10.0, y - 10.0),
        (x + 10.0, y + 10.0),
        (x - 10.0, y + 10.0),
    ];
    let inner = [
        (x - 4.0, y - 4.0),
        (x + 4.0, y - 4.0),
        (x + 4.0, y + 4.0),
        (x - 4.0, y + 4.0),
    ];

    let mut scene = flat_scene(&settings, 0.0);
    scene.paint(&square, -1.0, 1.0, SurfaceArea::ShallowWater);
    scene.paint(&inner, -1.0, 1.0, SurfaceArea::Hazard);
    let bake = testkit::bake_ok(&scene, &settings);
    let totals = area_by_id(&testkit::tile_of(&bake, 0, 0));
    // The later paint overwrites the earlier one: 20 x 20 yd of water around 8 x 8 yd of hazard.
    assert!((totals[4] - 64.0).abs() < 16.0, "hazard {}", totals[4]);
    assert!((totals[3] - 336.0).abs() < 60.0, "water {}", totals[3]);

    let mut above = flat_scene(&settings, 0.0);
    above.paint(&square, 5.0, 6.0, SurfaceArea::Hazard);
    let bake = testkit::bake_ok(&above, &settings);
    let totals = area_by_id(&testkit::tile_of(&bake, 0, 0));
    assert_eq!(totals[4], 0.0);
}

#[test]
fn a_forced_area_keeps_its_triangles_in_that_area() {
    let settings = testkit::settings(1);
    let (x0, y0, x1, y1) = testkit::bordered(0, 0, &settings);
    let mut scene = Scene::new();
    scene.quad(
        [
            point(x0, y0, 0.0),
            point(x1, y0, 0.0),
            point(x1, y1, 0.0),
            point(x0, y1, 0.0),
        ],
        Some(SurfaceArea::ShallowWater),
    );
    let bake = testkit::bake_ok(&scene, &settings);
    let blob = bake
        .subtiles
        .iter()
        .find(|b| (b.sc, b.sr) == (0, 0))
        .unwrap();
    assert!(blob.stats.polys_by_area[3] > 0);
    assert_eq!(blob.stats.polys_by_area[8], 0);
}

#[test]
fn the_statistics_of_a_bake_agree_with_its_sub_tiles() {
    let settings = testkit::settings(1);
    let bake = testkit::bake_ok(&pillar_scene(&settings), &settings);
    let polys: u32 = bake.subtiles.iter().map(|b| b.polys).sum();
    assert_eq!(bake.stats.polys, polys);
    let by_area: u32 = bake.stats.polys_by_area.iter().sum();
    assert_eq!(by_area, polys);
    for blob in &bake.subtiles {
        let tile = parse_dnav(&blob.dnav).unwrap();
        assert_eq!(blob.stats.verts, tile.header.vert_count);
        assert_eq!(blob.stats.detail_tris, tile.header.detail_tri_count);
        assert_eq!(blob.stats.polys_by_area.iter().sum::<u32>(), blob.polys);
        assert!(blob.z_min <= blob.z_max);
        let ratio = f64::from(blob.polys.max(blob.stats.verts)) / 65_535.0;
        assert!((f64::from(blob.stats.cap_ratio) - ratio).abs() < 1e-6);
    }
    let max_ratio = bake
        .subtiles
        .iter()
        .map(|b| b.stats.cap_ratio)
        .fold(0.0, f32::max);
    assert_eq!(bake.stats.max_cap_ratio, max_ratio);
    assert_eq!(bake.k, 4);
    assert_eq!(bake.adt, testkit::adt());
    assert_eq!(bake.map_id, 1);
}

#[test]
fn eight_sub_tiles_per_edge_bake_with_the_matching_tile_coordinates() {
    let settings = NavSettings {
        subtiles_per_adt: 8,
        ..testkit::settings(1)
    };
    let (x0, y0, x1, y1) = testkit::bordered(3, 5, &settings);
    let mut scene = Scene::new();
    scene.floor(x0, y0, x1, y1, 0.0);
    let bake = testkit::bake_ok(&scene, &settings);
    assert_eq!(bake.k, 8);
    let blob = bake
        .subtiles
        .iter()
        .find(|b| (b.sc, b.sr) == (3, 5))
        .unwrap();
    let tile = parse_dnav(&blob.dnav).unwrap();
    let expected = testkit::sub(3, 5).detour_tile(8).unwrap();
    assert_eq!((tile.header.x, tile.header.y), expected);
    assert!(crate::encode_wnav(&bake, &settings, [0; 16]).is_ok());
}

#[test]
fn an_adt_at_the_far_corner_of_the_map_bakes_with_eight_sub_tiles_per_edge() {
    let settings = NavSettings {
        subtiles_per_adt: 8,
        ..testkit::settings(1)
    };
    let adt = crate::AdtKey { ax: 0, ay: 0 };
    let key = crate::SubtileKey { adt, sc: 0, sr: 0 };
    let core = key.bounds(8).unwrap();
    let margin = f64::from(settings.agent_radius_cells + 3) * settings.cell_size_yd();
    let mut scene = Scene::new();
    scene.floor(
        testkit::narrow(core.min_x - margin),
        testkit::narrow(core.min_y - margin),
        testkit::narrow(core.max_x + margin),
        testkit::narrow(core.max_y + margin),
        0.0,
    );
    let outcome = bake_adt(&scene, None, 1, adt, &settings, &BakeLimits::default()).unwrap();
    let AdtBakeOutcome::Baked(bake) = outcome else {
        panic!("the bake is empty");
    };
    let blob = bake
        .subtiles
        .iter()
        .find(|b| (b.sc, b.sr) == (0, 0))
        .unwrap();
    let tile = parse_dnav(&blob.dnav).unwrap();
    assert_eq!((tile.header.x, tile.header.y), key.detour_tile(8).unwrap());
}

#[test]
fn an_adt_without_geometry_is_empty() {
    let settings = testkit::settings(1);
    let outcome = testkit::bake(&Scene::new(), &settings).unwrap();
    assert!(matches!(outcome, AdtBakeOutcome::Empty));
}

/// A triangle in the plane that rises `angle_deg` along `+x`, seen from above counter-clockwise.
fn sloped_triangle(angle_deg: f64) -> [WorldPoint; 3] {
    let rise = testkit::narrow(angle_deg.to_radians().tan() * 10.0);
    [
        point(0.0, 0.0, 0.0),
        point(10.0, 0.0, rise),
        point(0.0, 10.0, 0.0),
    ]
}

#[test]
fn classify_slope_switches_at_the_steep_and_the_maximum_angle() {
    let settings = testkit::settings(1);
    let cases = [
        (0.0, Some(SurfaceArea::Ground)),
        (45.9, Some(SurfaceArea::Ground)),
        (46.1, Some(SurfaceArea::Steep)),
        (49.9, Some(SurfaceArea::Steep)),
        (50.1, None),
        (89.0, None),
        (-10.0, Some(SurfaceArea::Ground)),
    ];
    for (angle, expected) in cases {
        assert_eq!(
            classify_slope(&sloped_triangle(angle), &settings),
            expected,
            "{angle}"
        );
    }
}

#[test]
fn classify_slope_rejects_faces_that_look_down_and_degenerate_triangles() {
    let settings = testkit::settings(1);
    let mut down = sloped_triangle(0.0);
    down.swap(1, 2);
    assert_eq!(classify_slope(&down, &settings), None);
    let line = [
        point(0.0, 0.0, 0.0),
        point(1.0, 0.0, 0.0),
        point(2.0, 0.0, 0.0),
    ];
    assert_eq!(classify_slope(&line, &settings), None);
    let wall = [
        point(0.0, 0.0, 0.0),
        point(1.0, 0.0, 0.0),
        point(0.0, 0.0, 1.0),
    ];
    assert_eq!(classify_slope(&wall, &settings), None);
    let nan = [
        point(f32::NAN, 0.0, 0.0),
        point(1.0, 0.0, 0.0),
        point(0.0, 1.0, 0.0),
    ];
    assert_eq!(classify_slope(&nan, &settings), None);
}

#[test]
fn classify_slope_without_a_steep_band_has_only_ground() {
    let settings = NavSettings {
        steep_from_deg: 50.0,
        ..testkit::settings(1)
    };
    assert_eq!(
        classify_slope(&sloped_triangle(49.0), &settings),
        Some(SurfaceArea::Ground)
    );
    assert_eq!(classify_slope(&sloped_triangle(51.0), &settings), None);
}

#[test]
fn a_height_range_that_is_not_finite_or_not_ordered_is_an_input_error() {
    let settings = testkit::settings(1);
    for heights in [(f32::NAN, 1.0), (0.0, f32::INFINITY), (2.0, 1.0)] {
        let mut source = Scripted::silent();
        source.heights = heights;
        let result = bake_adt(
            &source,
            None,
            1,
            testkit::adt(),
            &settings,
            &BakeLimits::default(),
        );
        assert!(
            matches!(result, Err(NavError::Input(_))),
            "{}",
            brief(&result)
        );
    }
}

#[test]
fn a_count_the_library_cannot_take_is_a_library_error_naming_the_call() {
    let settings = NavSettings {
        min_region_area_cells: u32::MAX,
        ..testkit::settings(1)
    };
    let scene = flat_scene(&testkit::settings(1), 0.0);
    let result = testkit::bake(&scene, &settings);
    match result {
        Err(NavError::Library { op, detail }) => {
            assert!(!op.is_empty());
            assert!(!detail.is_empty());
        }
        other => panic!("expected a library error, got {}", brief(&other)),
    }
}

/// An indoor source that fails on every call.
struct FailingIndoor;

impl crate::source::IndoorSource for FailingIndoor {
    fn is_indoor(&self, _p: WorldPoint, _max_dz: f32) -> Result<bool, NavError> {
        Err(NavError::BadLayout("indoor failed"))
    }
}

#[test]
fn an_error_of_the_indoor_source_passes_through_bake_adt_unchanged() {
    let settings = NavSettings {
        indoor_bits: true,
        ..testkit::settings(1)
    };
    let (scene, _) = indoor_scene(&settings);
    let result = bake_adt(
        &scene,
        Some(&FailingIndoor),
        1,
        testkit::adt(),
        &settings,
        &BakeLimits::default(),
    );
    assert!(
        matches!(result, Err(NavError::BadLayout("indoor failed"))),
        "{}",
        brief(&result)
    );
}

/// A source that returns its one link for a core box that holds `a` with closed bounds, `min <= v <= max`.
struct ClosedEdgeLinks {
    /// The floor the bake runs over.
    scene: Scene,
    /// The link to hand out.
    link: crate::OffMeshLink,
}

impl crate::CollisionSource for ClosedEdgeLinks {
    fn triangles(
        &self,
        bounds: &crate::BakeBox,
        out: &mut crate::TriangleOut,
    ) -> Result<(), NavError> {
        self.scene.triangles(bounds, out)
    }

    fn paints(&self, bounds: &crate::BakeBox, out: &mut crate::PaintOut) -> Result<(), NavError> {
        self.scene.paints(bounds, out)
    }

    fn links(
        &self,
        core: &crate::BakeBox,
        out: &mut Vec<crate::OffMeshLink>,
    ) -> Result<(), NavError> {
        let (x, y) = (f64::from(self.link.a.x), f64::from(self.link.a.y));
        let is_inside = x >= core.min_x && x <= core.max_x && y >= core.min_y && y <= core.max_y;
        if is_inside {
            out.push(self.link.clone());
        }
        Ok(())
    }

    fn z_range(&self, bounds: &crate::BakeBox) -> Result<Option<(f32, f32)>, NavError> {
        self.scene.z_range(bounds)
    }
}

#[test]
fn a_link_end_on_the_far_edge_of_a_sub_tile_is_not_owned_by_it() {
    let settings = testkit::settings(1);
    let core = testkit::core_box(0, 0);
    // Sub-tile (0, 0) of the scene ADT ends exactly at x = 0, which the half-open box leaves to the next ADT.
    assert_eq!(core.max_x, 0.0);
    let (_, y) = centre();
    let source = ClosedEdgeLinks {
        scene: flat_scene(&settings, 0.0),
        link: crate::OffMeshLink {
            link_id: 5,
            a: point(0.0, y, 0.0),
            b: point(5.0, y, 0.0),
            radius_yd: 0.6,
            bidirectional: true,
        },
    };
    let result = bake_adt(
        &source,
        None,
        1,
        testkit::adt(),
        &settings,
        &BakeLimits::default(),
    );
    assert!(
        matches!(result, Err(NavError::Input(_))),
        "{}",
        brief(&result)
    );
}

#[test]
fn the_links_of_a_sub_tile_without_geometry_are_still_checked() {
    let settings = testkit::settings(1);
    let (x, y) = centre();
    let mut scene = Scene::new();
    scene.link(5, point(x, y, 0.0), point(x, y - 240.0, 0.0));
    let result = testkit::bake(&scene, &settings);
    assert!(
        matches!(result, Err(NavError::LinkOutOfReach { link_id: 5 })),
        "{}",
        brief(&result)
    );
}
