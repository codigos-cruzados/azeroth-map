//! Compile-time check that the public items are usable without naming the navigation library.

use navmesh::area::AREAS;
use navmesh::audit::{BorderReport, border, link_ends};
use navmesh::{
    ADT_BAKE_MAX_MS, ADT_BAKE_MEDIAN_MS, AdtBake, AdtKey, AdtStats, AreaRow, AreaSet,
    BAKE_CODE_VERSION, BakeBox, BakedLink, DefaultCost, HALF_MAP_YD, ISLANDS_RESERVE_MIB,
    InputHashParts, JOB_PEAK_BYTES, LinkRecord, MERGED_AREAS, NavError, NavSettings, PAINT_ORDER,
    PRODUCT_AGENT, RESIDENT_BYTES_PER_FILE_BYTE, SUBTILE_LIBRARY_BYTES, SettingsRule, SubtileBlob,
    SubtileKey, SubtileStats, SurfaceArea, TILE_YD, WNAV_MAX_BYTES, WNAV_P95_BYTES, WNAV_VERSION,
    WWLK_P95_BYTES, WnavHeader, WorldPoint, encode_wnav, fnv1a64, hex, hex16, input_hash,
    read_wnav_header, sha256, south_east,
};
use navmesh::{
    AdtBakeOutcome, BakeLimits, CollisionSource, IndoorSource, OffMeshLink, PaintOut, TriangleOut,
    bake_adt, classify_slope,
};
use navmesh::{AdtBytes, AdtProbe, ProbeHit, SurfaceTriangle, label_islands};
use navmesh::{
    BakedAdtSpec, CostProblem, CostProfile, Generation, IslandTable, NavWorld, PenaltyFactor,
    PreparedAdt, QUERY_NODES_LARGE, QUERY_NODES_SMALL, RegionCost, RegionRule, WorldSpec,
};
use navmesh::{
    Corridor, EscapeOutcome, HeightSample, NavQuery, PathCorner, PathOutcome, PolyHandle,
    SNAP_MAX_POLYS, Snap, SnapColumn,
};

#[allow(
    clippy::too_many_lines,
    reason = "one walk over every public item of the crate"
)]
#[test]
fn every_public_item_is_usable_from_outside() {
    let adt = AdtKey::new(1, 2).unwrap();
    let raw = AdtKey { ax: 1, ay: 2 };
    assert_eq!((raw.ax, raw.ay), (1, 2));
    let set = AreaSet(1);
    assert_eq!(set.0, 1);
    let key = SubtileKey { adt, sc: 0, sr: 0 };
    let _: BakeBox = key.bounds(4).unwrap();
    let _: (i32, i32) = key.detour_tile(4).unwrap();
    let _ = SubtileKey::from_detour_tile(0, 0, 4).unwrap();
    let _: (f64, f64) = south_east(adt, 0.0, 0.0);
    let _: (f64, f64) = adt.corner();
    let _: BakeBox = adt.bounds();
    let _ = AdtKey::containing(0.0, 0.0).unwrap();
    let _ = WorldPoint {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    };
    let extents = [TILE_YD, HALF_MAP_YD];
    assert!(extents.iter().all(|e| *e > 0.0));

    let _: &[AreaRow; 8] = &AREAS;
    let _ = DefaultCost::Fixed(1.0);
    let _ = (PAINT_ORDER, MERGED_AREAS);
    let area = SurfaceArea::from_id(8).unwrap();
    assert!(AreaSet::default().with(area).contains(area));

    let settings = NavSettings::product(4).unwrap();
    let _: Result<(), NavError> = settings.validate();
    let _ = SettingsRule::Border;
    let _: f64 = settings.cell_size_yd();
    let _: f32 = settings.surface_bias_yd();
    let _: Vec<u8> = settings.canonical_bytes();
    let _: u16 = area.flag();
    let errors = [
        NavError::InvalidArgument("x"),
        NavError::UnknownArea(0),
        NavError::InvalidSettings(vec![SettingsRule::Border]),
        NavError::BadMagic,
        NavError::UnsupportedVersion(2),
        NavError::Truncated,
        NavError::BadLayout("x"),
        NavError::Input("x".to_string()),
        NavError::TileCap {
            sub: key,
            what: "polys",
            count: 2,
            limit: 1,
        },
        NavError::VerticalSpan {
            sub: key,
            span_yd: 1.0,
        },
        NavError::MemoryCap { sub: key },
        NavError::LinkOutOfReach { link_id: 1 },
        NavError::Library {
            op: "bake",
            detail: "x".to_string(),
        },
        NavError::NotKnown(adt),
        NavError::HashMismatch { adt },
        NavError::SettingsMismatch,
        NavError::WrongMap,
        NavError::WrongAdt,
        NavError::AlreadyResident(adt),
        NavError::ForeignPrepared,
        NavError::ForeignHandle,
        NavError::NotResident(adt),
        NavError::InvalidCost(vec![CostProblem::HazardIncluded]),
        NavError::UnknownLink(1),
    ];
    for error in &errors {
        match error {
            NavError::InvalidArgument(_)
            | NavError::UnknownArea(_)
            | NavError::InvalidSettings(_)
            | NavError::BadMagic
            | NavError::UnsupportedVersion(_)
            | NavError::Truncated
            | NavError::BadLayout(_)
            | NavError::Input(_)
            | NavError::TileCap { .. }
            | NavError::VerticalSpan { .. }
            | NavError::MemoryCap { .. }
            | NavError::LinkOutOfReach { .. }
            | NavError::Library { .. }
            | NavError::NotKnown(_)
            | NavError::HashMismatch { .. }
            | NavError::SettingsMismatch
            | NavError::WrongMap
            | NavError::WrongAdt
            | NavError::AlreadyResident(_)
            | NavError::ForeignPrepared
            | NavError::ForeignHandle
            | NavError::NotResident(_)
            | NavError::InvalidCost(_)
            | NavError::UnknownLink(_) => {}
        }
    }
    let _ = PRODUCT_AGENT;
    let _ = NavSettings::product_with_hash(settings.settings_hash());

    let _ = hex16(&sha256(b""));
    let _ = (hex(&[]), fnv1a64(b""));
    let links = [LinkRecord {
        link_id: 0,
        geometry_hash: String::new(),
    }];
    let parts = InputHashParts {
        wnav_version: 1,
        wwlk_version: 1,
        settings_hash: 0,
        bake_code_version: BAKE_CODE_VERSION,
        collision_rules_version: 1,
        input_files: &[],
        links: &links,
    };
    let _ = input_hash(&parts);

    let sizes = [
        WNAV_P95_BYTES,
        WNAV_MAX_BYTES,
        WWLK_P95_BYTES,
        JOB_PEAK_BYTES,
        SUBTILE_LIBRARY_BYTES,
    ];
    assert!(sizes.iter().all(|s| *s > 0));
    let times = [ADT_BAKE_MEDIAN_MS, ADT_BAKE_MAX_MS, ISLANDS_RESERVE_MIB];
    assert!(times.iter().all(|t| *t > 0));
    let factor = RESIDENT_BYTES_PER_FILE_BYTE;
    assert!(factor > 0.0 && factor.is_finite());
}

#[test]
fn public_fields_are_readable_from_outside() {
    let bounds = AdtKey::new(1, 2).unwrap().bounds();
    let _ = (bounds.min_x, bounds.min_y, bounds.max_x, bounds.max_y);

    let row = &AREAS[0];
    let _ = (
        row.area,
        row.name,
        row.flag,
        row.default_cost,
        row.default_excluded,
        row.producer,
    );

    let settings = NavSettings::product(4).unwrap();
    let _ = (
        settings.cells_per_adt,
        settings.subtiles_per_adt,
        settings.cell_height_yd,
        settings.agent_radius_cells,
        settings.agent_height_cells,
        settings.climb_cells,
        settings.max_slope_deg,
        settings.steep_from_deg,
        settings.max_edge_len_cells,
        settings.max_simplification_error,
        settings.min_region_area_cells,
        settings.merge_region_area_cells,
        settings.max_verts_per_poly,
        settings.detail_sample_dist_cells,
        settings.detail_sample_max_error_yd,
        settings.surface_min_depth_yd,
        settings.deep_from_depth_yd,
        settings.indoor_bits,
    );
}

/// The 100 bytes of a Detour tile header with no polygons at tile `(x, y)`.
fn empty_tile(x: i32, y: i32) -> Vec<u8> {
    let mut out = Vec::new();
    for value in [0x444e_4156, 7, x, y] {
        out.extend_from_slice(&i32::to_le_bytes(value));
    }
    out.resize(100, 0);
    out
}

#[test]
fn bake_result_types_and_the_wnav_surface_are_usable_from_outside() {
    let adt = AdtKey::new(10, 20).unwrap();
    let (tx, tz) = SubtileKey { adt, sc: 0, sr: 0 }.detour_tile(4).unwrap();
    let stats = SubtileStats {
        verts: 1,
        detail_tris: 2,
        polys_by_area: [0; 9],
        cap_ratio: 0.5,
        bake_ms: 3,
        degenerate_dropped: 4,
        partial_contours: 5,
    };
    // Built only to prove every field of `SubtileBlob` is public.
    let _blob = SubtileBlob {
        sc: 0,
        sr: 0,
        z_min: 0.0,
        z_max: 1.0,
        polys: 0,
        dnav: empty_tile(tx, tz),
        indoor: None,
        stats,
    };
    let link = BakedLink {
        link_id: 1,
        sc: 0,
        sr: 0,
    };
    let adt_stats = AdtStats {
        polys: 0,
        polys_by_area: [0; 9],
        max_cap_ratio: 0.5,
        bake_ms: 6,
    };
    let bake = AdtBake {
        map_id: 0,
        adt,
        k: 4,
        subtiles: Vec::new(),
        links: vec![link],
        stats: adt_stats,
    };

    let bytes = encode_wnav(&bake, &NavSettings::product(4).unwrap(), [3; 16]).unwrap();
    let header: WnavHeader = read_wnav_header(&bytes).unwrap();
    assert_eq!(WNAV_VERSION, 1);
    assert_eq!(
        (header.map_id, header.adt, header.k, header.subtiles),
        (0, adt, 4, 0)
    );
    assert_eq!(
        (header.links, header.polys, header.has_indoor),
        (1, 0, true)
    );
    assert_eq!(header.input_hash, [3; 16]);
    assert_eq!(
        header.settings_hash,
        NavSettings::product(4).unwrap().settings_hash()
    );
}

/// A source with one flat floor over a box, one paint, one link and a degenerate triangle.
struct Floor {
    /// The floor as `(x0, y0, x1, y1)`.
    area: (f32, f32, f32, f32),
}

impl CollisionSource for Floor {
    fn triangles(&self, _bounds: &BakeBox, out: &mut TriangleOut) -> Result<(), NavError> {
        let (x0, y0, x1, y1) = self.area;
        let at = |x: f32, y: f32| WorldPoint { x, y, z: 0.0 };
        out.push(1, [at(x0, y0), at(x1, y0), at(x1, y1)], None)?;
        out.push(2, [at(x0, y0), at(x1, y1), at(x0, y1)], None)?;
        out.push(3, [at(x0, y0), at(x0, y0), at(x0, y0)], None)?;
        assert_eq!(out.degenerate_dropped(), 1);
        Ok(())
    }

    fn paints(&self, _bounds: &BakeBox, out: &mut PaintOut) -> Result<(), NavError> {
        let (x0, y0, ..) = self.area;
        let outline = [
            (x0 + 20.0, y0 + 20.0),
            (x0 + 30.0, y0 + 20.0),
            (x0 + 30.0, y0 + 30.0),
        ];
        out.push(1, &outline, -1.0, 1.0, SurfaceArea::Hazard)
    }

    fn links(&self, core: &BakeBox, out: &mut Vec<OffMeshLink>) -> Result<(), NavError> {
        let (x0, y0, ..) = self.area;
        let a = WorldPoint {
            x: x0 + 40.0,
            y: y0 + 40.0,
            z: 0.0,
        };
        let is_inside = f64::from(a.x) >= core.min_x
            && f64::from(a.x) < core.max_x
            && f64::from(a.y) >= core.min_y
            && f64::from(a.y) < core.max_y;
        if is_inside {
            let b = WorldPoint { x: a.x + 5.0, ..a };
            out.push(OffMeshLink {
                link_id: 9,
                a,
                b,
                radius_yd: 0.6,
                bidirectional: true,
            });
        }
        Ok(())
    }

    fn z_range(&self, bounds: &BakeBox) -> Result<Option<(f32, f32)>, NavError> {
        let (x0, y0, x1, y1) = self.area;
        let touches = f64::from(x0) <= bounds.max_x
            && f64::from(x1) >= bounds.min_x
            && f64::from(y0) <= bounds.max_y
            && f64::from(y1) >= bounds.min_y;
        Ok(touches.then_some((0.0, 0.0)))
    }
}

/// An indoor source that calls every point indoor.
struct AllIndoor;

impl IndoorSource for AllIndoor {
    fn is_indoor(&self, _p: WorldPoint, _max_dz: f32) -> Result<bool, NavError> {
        Ok(true)
    }
}

/// The settings of the bake tests: the values of this file, not the product agent.
fn bake_settings() -> NavSettings {
    NavSettings {
        cells_per_adt: 2000,
        subtiles_per_adt: 4,
        cell_height_yd: 0.2,
        agent_radius_cells: 1,
        agent_height_cells: 10,
        climb_cells: 4,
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

/// The ADT of the bake tests and a floor that covers the bordered box of its first sub-tile.
fn floor_over_first_subtile(settings: &NavSettings) -> (AdtKey, Floor) {
    let adt = AdtKey::new(32, 32).unwrap();
    let core = SubtileKey { adt, sc: 0, sr: 0 }.bounds(4).unwrap();
    let margin = 4.0 * settings.cell_size_yd();
    #[allow(clippy::cast_possible_truncation, reason = "test geometry is small")]
    let area = (
        (core.min_x - margin) as f32,
        (core.min_y - margin) as f32,
        (core.max_x + margin) as f32,
        (core.max_y + margin) as f32,
    );
    (adt, Floor { area })
}

#[test]
fn a_floor_bakes_into_an_adt_that_encodes_to_wnav() {
    let settings = bake_settings();
    let (adt, source) = floor_over_first_subtile(&settings);
    let outcome = bake_adt(&source, None, 7, adt, &settings, &BakeLimits::default()).unwrap();
    let AdtBakeOutcome::Baked(bake) = outcome else {
        panic!("the bake is empty");
    };
    assert_eq!((bake.map_id, bake.adt, bake.k), (7, adt, 4));
    assert_eq!(bake.links.len(), 1);
    assert!(encode_wnav(&bake, &settings, [0; 16]).is_ok());
}

#[test]
fn an_indoor_bake_gives_every_sub_tile_its_indoor_bits() {
    let settings = NavSettings {
        indoor_bits: true,
        ..bake_settings()
    };
    let (adt, source) = floor_over_first_subtile(&settings);
    let outcome = bake_adt(
        &source,
        Some(&AllIndoor),
        7,
        adt,
        &settings,
        &BakeLimits::default(),
    )
    .unwrap();
    let AdtBakeOutcome::Baked(bake) = outcome else {
        panic!("the bake is empty");
    };
    assert!(!bake.subtiles.is_empty());
    assert!(bake.subtiles.iter().all(|blob| blob.indoor.is_some()));

    let missing = bake_adt(&source, None, 7, adt, &settings, &BakeLimits::default());
    assert!(matches!(missing, Err(NavError::InvalidArgument(_))));
}

#[test]
fn a_bake_over_a_polygon_limit_fails_with_a_tile_cap() {
    let settings = bake_settings();
    let (adt, source) = floor_over_first_subtile(&settings);
    let tight = BakeLimits {
        max_polys: 1,
        ..BakeLimits::default()
    };
    let capped = bake_adt(&source, None, 7, adt, &settings, &tight);
    assert!(matches!(capped, Err(NavError::TileCap { .. })));
}

#[test]
fn a_flat_triangle_is_ground() {
    let settings = bake_settings();
    let flat = [
        WorldPoint {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 1.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 0.0,
            y: 1.0,
            z: 0.0,
        },
    ];
    assert_eq!(classify_slope(&flat, &settings), Some(SurfaceArea::Ground));
}

#[test]
fn the_bake_surface_is_usable_from_outside() {
    let settings = bake_settings();
    let limits = BakeLimits {
        max_verts: 1_000,
        max_polys: 2_000,
        max_library_bytes: 400_000_000,
    };

    let (adt, source) = floor_over_first_subtile(&settings);
    let baked = bake_adt(&source, None, 7, adt, &settings, &limits).unwrap();
    assert!(matches!(baked, AdtBakeOutcome::Baked(_)));

    // A floor far from every sub-tile leaves the ADT without polygons.
    let far = Floor {
        area: (0.0, 0.0, 1.0, 1.0),
    };
    let empty = bake_adt(&far, None, 7, adt, &settings, &limits).unwrap();
    match empty {
        AdtBakeOutcome::Empty => {}
        AdtBakeOutcome::Baked(_) => panic!("the far floor must bake to nothing"),
    }

    let up = [
        WorldPoint {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 1.0,
            y: 0.0,
            z: 0.0,
        },
        WorldPoint {
            x: 0.0,
            y: 1.0,
            z: 0.0,
        },
    ];
    assert_eq!(classify_slope(&up, &settings), Some(SurfaceArea::Ground));
}

/// A world is shared between threads; a prepared ADT moves to the thread that commits it.
#[test]
fn the_world_types_have_the_thread_bounds_the_router_needs() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    assert_send::<NavWorld>();
    assert_sync::<NavWorld>();
    assert_send::<PreparedAdt>();
}

/// The `WNAV` file of the floor of the bake tests.
fn floor_file(map_id: u32, settings: &NavSettings) -> (AdtKey, Vec<u8>) {
    let (adt, source) = floor_over_first_subtile(settings);
    let outcome = bake_adt(&source, None, map_id, adt, settings, &BakeLimits::default()).unwrap();
    let AdtBakeOutcome::Baked(bake) = outcome else {
        panic!("the bake is empty");
    };
    (adt, encode_wnav(&bake, settings, [5; 16]).unwrap())
}

#[test]
fn a_world_loads_and_unloads_an_adt_through_the_public_surface() {
    let settings = bake_settings();
    let (adt, bytes) = floor_file(7, &settings);
    let islands = IslandTable::single_island(7, &[(adt, bytes.as_slice())]).unwrap();
    assert_eq!(islands.count(), 1);
    assert!(islands.heap_bytes() > 0);
    let header = read_wnav_header(&bytes).unwrap();
    let subtile = SubtileKey { adt, sc: 0, sr: 0 };
    assert_eq!(islands.island(subtile, 0), Some(0));
    let spec = WorldSpec {
        map_id: 7,
        settings,
        generation: Generation::parse_hex("00000000000000ff").unwrap(),
        z_min: -10.0,
        z_max: 10.0,
        baked: vec![BakedAdtSpec {
            adt,
            sha256: sha256(&bytes),
            subtiles: vec![(0, 0)],
        }],
        islands,
    };
    let mut world = NavWorld::new(spec).unwrap();
    assert_eq!(
        (world.map_id(), world.generation().to_hex()),
        (7, "00000000000000ff".to_string())
    );
    assert_eq!(world.settings().subtiles_per_adt, 4);
    assert_eq!(world.known_adts(), [adt]);
    assert_eq!(world.adts_in_box(&adt.bounds()), [adt]);
    assert!(world.island_bytes() > 0);

    let prepared = world.prepare(adt, bytes.clone()).unwrap();
    assert_eq!(prepared.adt(), adt);
    assert_eq!(prepared.file_bytes(), bytes.len());
    let resident = prepared.resident_bytes();
    assert!(resident > 0);
    assert!(header.subtiles > 0);
    world.commit(prepared).unwrap();
    assert!(world.is_resident(adt));
    assert_eq!(world.resident_adts(), [adt]);
    assert_eq!(world.resident_bytes(), resident);
    assert_eq!(world.unload(adt).unwrap(), resident);
    assert!(!world.is_resident(adt));
    assert_eq!((QUERY_NODES_SMALL, QUERY_NODES_LARGE), (4_096, 65_535));
}

/// A rule that slows everything down by a fixed factor.
struct Slow;

impl RegionRule for Slow {
    fn rule(&self, _centroid: WorldPoint) -> RegionCost {
        PenaltyFactor::new(1.5).map_or(RegionCost::Blocked, RegionCost::Penalty)
    }
}

/// A rule that leaves every region alone.
struct Open;

impl RegionRule for Open {
    fn rule(&self, _centroid: WorldPoint) -> RegionCost {
        RegionCost::Free
    }
}

#[test]
fn the_cost_inputs_are_usable_from_outside() {
    let hazard = AreaSet::default().with(SurfaceArea::Hazard);
    let profile = CostProfile::new([1.0; 9], hazard, 7.0, vec![(1, 2.0)], 1.0);
    assert!(profile.is_ok());
    let refused = CostProfile::new([1.0; 9], AreaSet::default(), 7.0, Vec::new(), 1.0);
    assert!(matches!(
        refused,
        Err(NavError::InvalidCost(problems)) if problems == [CostProblem::HazardIncluded]
    ));
    let penalty = Slow.rule(WorldPoint {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    });
    let RegionCost::Penalty(factor) = penalty else {
        panic!("expected a penalty");
    };
    assert!((factor.get() - 1.5).abs() < f32::EPSILON);
    let free = Open.rule(WorldPoint {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    });
    assert_eq!(free, RegionCost::Free);

    // Every broken rule is listed at once, each as its public variant.
    let mut costs = [1.0; 9];
    costs[1] = 0.5;
    let broken = CostProfile::new(costs, hazard, 0.0, vec![(1, -1.0), (2, 1.0), (2, 2.0)], 0.5);
    let Err(NavError::InvalidCost(problems)) = broken else {
        panic!("expected invalid cost");
    };
    assert!(problems.contains(&CostProblem::RefSpeedInvalid));
    assert!(problems.contains(&CostProblem::LinkTimeInvalid(1)));
    assert!(problems.contains(&CostProblem::DuplicateLink(2)));
    assert!(problems.contains(&CostProblem::IndoorFactorInvalid));
    assert!(
        problems
            .iter()
            .any(|problem| matches!(problem, CostProblem::AreaCostBelowOne(_)))
    );
}

/// A world holding the floor of the bake tests, with its ADT resident on one island.
fn floor_world() -> NavWorld {
    let settings = bake_settings();
    let (adt, bytes) = floor_file(7, &settings);
    let islands = IslandTable::single_island(7, &[(adt, bytes.as_slice())]).unwrap();
    let spec = WorldSpec {
        map_id: 7,
        settings,
        generation: Generation::parse_hex("00000000000000ff").unwrap(),
        z_min: -10.0,
        z_max: 10.0,
        baked: vec![BakedAdtSpec {
            adt,
            sha256: sha256(&bytes),
            subtiles: vec![(0, 0)],
        }],
        islands,
    };
    let mut world = NavWorld::new(spec).unwrap();
    let prepared = world.prepare(adt, bytes).unwrap();
    world.commit(prepared).unwrap();
    world
}

/// A point of frame F on the floor of the bake tests.
fn on_floor(x: f32, y: f32) -> WorldPoint {
    WorldPoint { x, y, z: 0.0 }
}

/// The traveller of the query tests: hazards excluded, every cost 1.
fn query_profile() -> CostProfile {
    CostProfile::new(
        [1.0; 9],
        AreaSet::default().with(SurfaceArea::Hazard),
        7.0,
        Vec::new(),
        1.0,
    )
    .unwrap()
}

/// The snap of `p` on the floor of the bake tests.
fn snap_on_floor(query: &mut NavQuery<'_>, p: WorldPoint) -> Snap {
    query
        .snap(p, 4.0, 4.0, &query_profile(), None)
        .unwrap()
        .unwrap()
}

#[test]
fn the_snap_surface_is_usable_from_outside() {
    let world = floor_world();
    let profile = query_profile();
    let mut query: NavQuery<'_> = world.query(QUERY_NODES_SMALL).unwrap();

    let column: SnapColumn = query.snap_xy(-60.0, -60.0, 5.0, &profile, None).unwrap();
    assert!(column.candidates.len() <= SNAP_MAX_POLYS);
    assert!(!column.truncated);
    assert!(column.missing.is_empty());
    let levels: Vec<Snap> = column.levels(3.0);
    assert_eq!(levels.len(), 1);

    let from: Snap = snap_on_floor(&mut query, on_floor(-60.0, -60.0));
    let to = snap_on_floor(&mut query, on_floor(-20.0, -90.0));
    assert!(from.point.z.abs() < 0.5);
    assert!(from.moved_yd < 1.0);
    assert_eq!(from.area, SurfaceArea::Ground);
    assert!(!from.indoor);
    assert_eq!(from.island, to.island);
    assert_eq!(from.poly, to.poly);

    assert!(matches!(world.query(0), Err(NavError::InvalidArgument(_))));
}

#[test]
fn the_path_surface_is_usable_from_outside() {
    let world = floor_world();
    let profile = query_profile();
    let mut query: NavQuery<'_> = world.query(QUERY_NODES_SMALL).unwrap();
    let from = snap_on_floor(&mut query, on_floor(-60.0, -60.0));
    let to = snap_on_floor(&mut query, on_floor(-20.0, -90.0));

    let outcome = query.path(&from, &to, &profile, Some(&Open)).unwrap();
    let PathOutcome::Complete {
        corners,
        corridor,
        cost,
        length_yd,
    } = outcome
    else {
        panic!("the path over one floor is complete");
    };
    let first: &PathCorner = corners.first().unwrap();
    assert!(first.link_id.is_none());
    // Every area costs 1.0 in this profile, so the cost of the path is its length.
    assert!(length_yd > 0.0);
    assert!(
        (cost - length_yd).abs() <= 0.05 * length_yd,
        "{cost} {length_yd}"
    );
    // Naming the type is the check: the corridor of a path must be nameable from outside the crate.
    let corridor: Corridor = corridor;

    let samples: Vec<HeightSample> = query.sample_heights(&corridor, &corners, 5.0).unwrap();
    assert!(!samples.is_empty());
    assert!(samples.iter().all(|sample| !sample.interpolated));
}

#[test]
fn the_height_surface_is_usable_from_outside() {
    let world = floor_world();
    let mut query: NavQuery<'_> = world.query(QUERY_NODES_SMALL).unwrap();
    let from = snap_on_floor(&mut query, on_floor(-60.0, -60.0));

    let handle: PolyHandle = from.poly;
    let height = query.height_at(handle, -60.0, -60.0).unwrap();
    assert!(height.is_some_and(|z| z.abs() < 0.5));
}

#[test]
fn the_escape_surface_is_usable_from_outside() {
    let world = floor_world();
    let profile = query_profile();
    let mut query: NavQuery<'_> = world.query(QUERY_NODES_SMALL).unwrap();
    let from = snap_on_floor(&mut query, on_floor(-60.0, -60.0));

    let escape = query
        .component_escapes(&from, 5.0, 4_096, &profile, None)
        .unwrap();
    assert_eq!(escape, EscapeOutcome::Escapes);
}

#[allow(
    clippy::too_many_lines,
    reason = "one walk over every public item of the index module"
)]
#[test]
fn the_index_surface_is_usable_from_outside() {
    use navmesh::index::{
        AdtEntry, AdtFailure, AdtStatus, BakedAdt, CellStatus, FailureKind, IndexLink,
        IndexProblem, IndexSubtile, IslandsRef, NavIndex, WalkCell, WalkFile, WalkIndex, WhpaRef,
    };

    let settings = NavSettings::product(4).unwrap();
    let islands_sha = sha256(b"islands");
    let whpa_sha = sha256(b"whpa");
    let file_sha = sha256(b"tile");
    let baked = BakedAdt {
        file: format!("t/01_02-{}.wnav", hex16(&file_sha)),
        bytes: 10,
        sha256: file_sha,
        polys: 1,
        subtiles: vec![IndexSubtile {
            sc: 0,
            sr: 0,
            z_min: 1.0,
            z_max: 2.0,
            polys: 1,
        }],
        links: vec![5],
    };
    let failure = AdtFailure {
        kind: FailureKind::Gather,
        sc: None,
        sr: None,
        detail: String::new(),
    };
    assert_eq!(failure.kind.as_str(), "gather");
    let entry = |ax: u8, status: AdtStatus| AdtEntry {
        ax,
        ay: 2,
        input_hash: Some([1; 16]),
        status,
    };
    let mut index = NavIndex {
        map_id: 1,
        generation: Generation(0),
        settings_hash: settings.settings_hash(),
        settings,
        z_min: 1.0,
        z_max: 2.0,
        islands: IslandsRef {
            file: format!("islands-{}.wisl", hex16(&islands_sha)),
            bytes: 1,
            sha256: islands_sha,
            count: 1,
        },
        whpa: Some(WhpaRef {
            file: format!("hpa-{}.whpa", hex16(&whpa_sha)),
            bytes: 48,
            sha256: whpa_sha,
            portals: 0,
            edges: 0,
        }),
        adts: vec![
            entry(1, AdtStatus::Baked(baked)),
            entry(2, AdtStatus::Empty),
            entry(3, AdtStatus::Failed(failure)),
            entry(4, AdtStatus::Pending),
        ],
        links: vec![IndexLink {
            link_id: 5,
            geometry_hash: "0123456789abcdef".to_string(),
            a: WorldPoint {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            },
            b: WorldPoint {
                x: 0.0,
                y: 0.0,
                z: 1.0,
            },
            radius_yd: 1.0,
            bidirectional: false,
            length_yd: 1.0,
            adts: vec![AdtKey { ax: 1, ay: 2 }],
        }],
        bake_trace_id: "ab".repeat(16),
    };
    index.generation = index.compute_generation();
    let parsed = NavIndex::parse(&index.to_json_bytes()).unwrap();
    assert_eq!(parsed, index);
    let broken: Vec<IndexProblem> = NavIndex::parse(b"{}").unwrap_err();
    assert!(!broken.is_empty());
    assert!(!broken[0].path.is_empty() && !broken[0].problem.is_empty());
    assert!(matches!(
        index.world_spec(b"WISL"),
        Err(NavError::Truncated)
    ));
    assert!(matches!(
        IslandTable::decode(b"", 1, 0),
        Err(NavError::BadMagic)
    ));

    let walk_sha = sha256(b"walk");
    let walk = WalkIndex {
        map_id: 1,
        nav_generation: index.generation,
        settings_hash: index.settings_hash,
        cells: vec![WalkCell {
            wx: 1,
            wy: 1,
            ax: 1,
            ay: 2,
            status: CellStatus::Baked,
            file: Some(WalkFile {
                name: format!("1_1-{}.wwlk", hex16(&walk_sha)),
                bytes: 3,
                sha256: walk_sha,
            }),
        }],
    };
    assert_eq!(WalkIndex::parse(&walk.to_json_bytes()).unwrap(), walk);
}

/// The staged files of the labelling test: one ADT.
struct OneFile {
    /// The ADT.
    adt: AdtKey,
    /// Its `WNAV` file.
    bytes: Vec<u8>,
}

impl AdtBytes for OneFile {
    fn read(&self, adt: AdtKey) -> Result<Vec<u8>, NavError> {
        if adt == self.adt {
            Ok(self.bytes.clone())
        } else {
            Err(NavError::NotKnown(adt))
        }
    }
}

#[test]
fn the_labelling_and_wisl_surface_is_usable_from_outside() {
    let settings = bake_settings();
    let (adt, bytes) = floor_file(7, &settings);
    let list = [(adt, sha256(&bytes))];
    let source = OneFile {
        adt,
        bytes: bytes.clone(),
    };
    let table = label_islands(7, &settings, &list, &source).unwrap();
    assert_eq!(table.count(), 1);
    let wisl = table.encode(7, settings.settings_hash());
    assert_eq!(&wisl[..4], b"WISL");
    let decoded = IslandTable::decode(&wisl, 7, settings.settings_hash()).unwrap();
    assert_eq!(decoded.count(), 1);
    let missing = OneFile {
        adt: AdtKey::new(1, 1).unwrap(),
        bytes,
    };
    assert!(matches!(
        label_islands(7, &settings, &list, &missing),
        Err(NavError::NotKnown(_))
    ));
}

#[test]
fn the_probe_surface_is_usable_from_outside() {
    let settings = bake_settings();
    let (adt, source) = floor_over_first_subtile(&settings);
    let outcome = bake_adt(&source, None, 7, adt, &settings, &BakeLimits::default()).unwrap();
    let AdtBakeOutcome::Baked(bake) = outcome else {
        panic!("the bake is empty");
    };
    let probe = AdtProbe::new(&bake, &settings).unwrap();
    let wnav_bytes = encode_wnav(&bake, &settings, [0; 16]).unwrap();
    let probe_from_bytes = AdtProbe::from_wnav(7, adt, &wnav_bytes, &settings).unwrap();
    let core = SubtileKey { adt, sc: 0, sr: 0 }.bounds(4).unwrap();
    #[allow(clippy::cast_possible_truncation, reason = "test geometry is small")]
    let (x, y) = (
        f64::midpoint(core.min_x, core.max_x) as f32,
        f64::midpoint(core.min_y, core.max_y) as f32,
    );
    let hit: ProbeHit = probe.surface_at(x, y, 0.0, 1.0, 1.0).unwrap();
    assert_eq!(probe_from_bytes.surface_at(x, y, 0.0, 1.0, 1.0), Some(hit));
    assert_eq!(hit.area, SurfaceArea::Ground);
    assert!(!hit.indoor && hit.z.abs() < 0.5);
    assert!(probe.surface_at(x, y, 10.0, 1.0, 1.0).is_none());
    let triangles: Vec<SurfaceTriangle> = probe.detail_triangles();
    assert!(!triangles.is_empty());
    assert!(triangles.iter().all(|t| !t.indoor));
    assert!(triangles.iter().any(|t| t.area == SurfaceArea::Ground));
    assert!(triangles.iter().all(|t| {
        t.v.iter()
            .all(|corner| corner.z.is_finite() && corner.z.abs() < 0.5)
    }));
}

#[test]
fn the_audit_surface_is_usable_from_outside() {
    let world = floor_world();
    let adt = AdtKey::new(32, 32).unwrap();
    let settings = bake_settings();
    let (_, source) = floor_over_first_subtile(&settings);
    let outcome = bake_adt(&source, None, 7, adt, &settings, &BakeLimits::default()).unwrap();
    let AdtBakeOutcome::Baked(bake) = outcome else {
        panic!("the bake is empty");
    };
    let link_id = bake.links[0].link_id;
    let ends: [bool; 2] = link_ends(&world, link_id).unwrap();
    assert!(ends[0]);
    assert!(ends[1]);
    assert!(matches!(
        link_ends(&world, link_id + 1000),
        Err(NavError::UnknownLink(_))
    ));
    let first = SubtileKey { adt, sc: 3, sr: 0 };
    let far = SubtileKey { adt, sc: 1, sr: 0 };
    assert!(matches!(
        border(&world, first, far),
        Err(NavError::InvalidArgument(_))
    ));
    let beside = SubtileKey { adt, sc: 2, sr: 0 };
    let unresident: Result<BorderReport, NavError> = border(&world, first, beside);
    assert!(matches!(unresident, Err(NavError::NotResident(_))));
}

#[test]
fn the_border_report_fields_are_readable_from_outside() {
    let settings = bake_settings();
    let adt = AdtKey::new(32, 32).unwrap();
    let first = SubtileKey { adt, sc: 0, sr: 0 };
    let second = SubtileKey { adt, sc: 1, sr: 0 };
    let (box_a, box_b) = (first.bounds(4).unwrap(), second.bounds(4).unwrap());
    let margin = 4.0 * settings.cell_size_yd();
    #[allow(clippy::cast_possible_truncation, reason = "test geometry is small")]
    let area = (
        (box_a.min_x.min(box_b.min_x) - margin) as f32,
        (box_a.min_y.min(box_b.min_y) - margin) as f32,
        (box_a.max_x.max(box_b.max_x) + margin) as f32,
        (box_a.max_y.max(box_b.max_y) + margin) as f32,
    );
    let source = Floor { area };
    let outcome = bake_adt(&source, None, 7, adt, &settings, &BakeLimits::default()).unwrap();
    let AdtBakeOutcome::Baked(bake) = outcome else {
        panic!("the bake is empty");
    };
    let bytes = encode_wnav(&bake, &settings, [5; 16]).unwrap();
    let islands = IslandTable::single_island(7, &[(adt, bytes.as_slice())]).unwrap();
    let spec = WorldSpec {
        map_id: 7,
        settings,
        generation: Generation::parse_hex("00000000000000ff").unwrap(),
        z_min: -10.0,
        z_max: 10.0,
        baked: vec![BakedAdtSpec {
            adt,
            sha256: sha256(&bytes),
            subtiles: bake.subtiles.iter().map(|b| (b.sc, b.sr)).collect(),
        }],
        islands,
    };
    let mut world = NavWorld::new(spec).unwrap();
    let prepared = world.prepare(adt, bytes).unwrap();
    world.commit(prepared).unwrap();
    let report: BorderReport = border(&world, first, second).unwrap();
    assert!(report.matched_edges > 0);
    assert_eq!(report.unlinked_edges, 0);
}
