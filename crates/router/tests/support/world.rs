//! Synthetic navmesh world builder for router integration tests (part 04 section 9.2).
//!
//! Builds coarse, in-memory `WNAV` worlds using `navmesh::bake_adt`, `navmesh::encode_wnav` and
//! `navmesh::label_islands` with zero binary fixtures and zero game data.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use navmesh::{
    AdtBakeOutcome, AdtBytes, AdtKey, BakeBox, BakeLimits, BakedAdtSpec, CollisionSource,
    Generation, IndoorSource, NavError, NavSettings, OffMeshLink, PaintOut, SubtileKey,
    SurfaceArea, TILE_YD, TriangleOut, WorldPoint, WorldSpec, bake_adt, encode_wnav, label_islands,
    sha256,
};
use routedata::curated::{
    Elevator, EndsSource, Estimated, HubFaction as CuratedHubFaction, Names, RouteFaction,
    RouteKind, elevator_geometry_hash,
};
use routedata::data::RouteData;
use routedata::grid::{AreaGrid, CHUNK_YD, HALF_MAP_YD};
use routedata::snapshot::{ElevatorRecord, SnapshotHop, TaxiPoint};
use router::tilecache::{AdtFile, MapGeneration};

use super::{MemLoader, RouteDataBuilder, make_stop};

/// Maximum ADTs allowed in a synthetic test world.
const MAX_SYNTHETIC_ADTS: usize = 16;

/// Coarse navmesh settings of part 04 section 9.2 (`indoor_bits: false` named explicitly).
#[must_use]
pub fn coarse_settings() -> NavSettings {
    let base = NavSettings::product(4).expect("product(4) settings must succeed");
    NavSettings {
        cells_per_adt: 400,
        subtiles_per_adt: 4,
        cell_height_yd: 0.4,
        climb_cells: 9,
        agent_radius_cells: 1,
        agent_height_cells: 5,
        indoor_bits: false,
        ..base
    }
}

/// Narrow `f64` to `f32` for synthetic test geometry coordinates.
#[allow(
    clippy::cast_possible_truncation,
    reason = "synthetic test coordinates are small finite values"
)]
fn f32_coord(value: f64) -> f32 {
    value as f32
}

/// One area paint prism pushed by [`SyntheticScene`].
#[derive(Clone, Debug)]
struct PaintSpec {
    outline: Vec<(f32, f32)>,
    z_min: f32,
    z_max: f32,
    area: SurfaceArea,
}

/// In-memory [`CollisionSource`] built from flat quads, ramps, obstacle boxes, area paints and off-mesh links.
#[derive(Clone, Debug, Default)]
pub struct SyntheticScene {
    triangles: Vec<([WorldPoint; 3], Option<SurfaceArea>)>,
    paints: Vec<PaintSpec>,
    links: Vec<OffMeshLink>,
}

impl SyntheticScene {
    /// Creates an empty scene.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a single triangle with an optional forced surface area.
    pub fn triangle(&mut self, corners: [WorldPoint; 3], forced: Option<SurfaceArea>) {
        self.triangles.push((corners, forced));
    }

    /// Adds a quad (CCW seen from `+z`) as two triangles.
    pub fn quad(&mut self, corners: [WorldPoint; 4], forced: Option<SurfaceArea>) {
        self.triangle([corners[0], corners[1], corners[2]], forced);
        self.triangle([corners[0], corners[2], corners[3]], forced);
    }

    /// Adds a horizontal walkable floor over `[x0, x1] x [y0, y1]` at height `z`.
    pub fn floor(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, z: f32) {
        self.floor_area(x0, y0, x1, y1, z, None);
    }

    /// Adds a horizontal floor over `[x0, x1] x [y0, y1]` at height `z` with an optional forced area.
    pub fn floor_area(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        z: f32,
        forced: Option<SurfaceArea>,
    ) {
        self.quad(
            [
                WorldPoint { x: x0, y: y0, z },
                WorldPoint { x: x1, y: y0, z },
                WorldPoint { x: x1, y: y1, z },
                WorldPoint { x: x0, y: y1, z },
            ],
            forced,
        );
    }

    /// Adds a sloped ramp along X from `(x0, z0)` to `(x1, z1)` across `y in [y0, y1]`.
    #[allow(
        clippy::too_many_arguments,
        reason = "ramp geometry takes two endpoints (x, z), y span and optional forced area"
    )]
    pub fn ramp_x(
        &mut self,
        x0: f32,
        z0: f32,
        x1: f32,
        z1: f32,
        y0: f32,
        y1: f32,
        forced: Option<SurfaceArea>,
    ) {
        self.quad(
            [
                WorldPoint {
                    x: x0,
                    y: y0,
                    z: z0,
                },
                WorldPoint {
                    x: x1,
                    y: y0,
                    z: z1,
                },
                WorldPoint {
                    x: x1,
                    y: y1,
                    z: z1,
                },
                WorldPoint {
                    x: x0,
                    y: y1,
                    z: z0,
                },
            ],
            forced,
        );
    }

    /// Adds a sloped ramp along Y from `(y0, z0)` to `(y1, z1)` across `x in [x0, x1]`.
    #[allow(
        clippy::too_many_arguments,
        reason = "ramp geometry takes x span, two endpoints (y, z) and optional forced area"
    )]
    pub fn ramp_y(
        &mut self,
        x0: f32,
        x1: f32,
        y0: f32,
        z0: f32,
        y1: f32,
        z1: f32,
        forced: Option<SurfaceArea>,
    ) {
        self.quad(
            [
                WorldPoint {
                    x: x0,
                    y: y0,
                    z: z0,
                },
                WorldPoint {
                    x: x1,
                    y: y0,
                    z: z0,
                },
                WorldPoint {
                    x: x1,
                    y: y1,
                    z: z1,
                },
                WorldPoint {
                    x: x0,
                    y: y1,
                    z: z1,
                },
            ],
            forced,
        );
    }

    /// Paints a rectangular region `[x0, x1] x [y0, y1]` over height band `[z_min, z_max]` with `area`.
    #[allow(
        clippy::too_many_arguments,
        reason = "axis-aligned paint box takes x/y/z bounds and target surface area"
    )]
    pub fn paint_rect(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        z_min: f32,
        z_max: f32,
        area: SurfaceArea,
    ) {
        self.paints.push(PaintSpec {
            outline: vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)],
            z_min,
            z_max,
            area,
        });
    }

    /// Adds an off-mesh link (such as an elevator).
    pub fn link(&mut self, link: OffMeshLink) {
        self.links.push(link);
    }

    /// Adds an axis-aligned vertical obstacle box over `[x0, x1] x [y0, y1]` from `z0` to `z1`.
    pub fn obstacle_box(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, z0: f32, z1: f32) {
        // Four vertical walls (too steep to walk, carving a hole in the navmesh).
        self.quad(
            [
                WorldPoint {
                    x: x0,
                    y: y0,
                    z: z0,
                },
                WorldPoint {
                    x: x1,
                    y: y0,
                    z: z0,
                },
                WorldPoint {
                    x: x1,
                    y: y0,
                    z: z1,
                },
                WorldPoint {
                    x: x0,
                    y: y0,
                    z: z1,
                },
            ],
            None,
        );
        self.quad(
            [
                WorldPoint {
                    x: x1,
                    y: y0,
                    z: z0,
                },
                WorldPoint {
                    x: x1,
                    y: y1,
                    z: z0,
                },
                WorldPoint {
                    x: x1,
                    y: y1,
                    z: z1,
                },
                WorldPoint {
                    x: x1,
                    y: y0,
                    z: z1,
                },
            ],
            None,
        );
        self.quad(
            [
                WorldPoint {
                    x: x1,
                    y: y1,
                    z: z0,
                },
                WorldPoint {
                    x: x0,
                    y: y1,
                    z: z0,
                },
                WorldPoint {
                    x: x0,
                    y: y1,
                    z: z1,
                },
                WorldPoint {
                    x: x1,
                    y: y1,
                    z: z1,
                },
            ],
            None,
        );
        self.quad(
            [
                WorldPoint {
                    x: x0,
                    y: y1,
                    z: z0,
                },
                WorldPoint {
                    x: x0,
                    y: y0,
                    z: z0,
                },
                WorldPoint {
                    x: x0,
                    y: y0,
                    z: z1,
                },
                WorldPoint {
                    x: x0,
                    y: y1,
                    z: z1,
                },
            ],
            None,
        );
    }
}

impl CollisionSource for SyntheticScene {
    fn triangles(&self, _bounds: &BakeBox, out: &mut TriangleOut) -> Result<(), NavError> {
        for (idx, &(corners, forced)) in self.triangles.iter().enumerate() {
            let id = u64::try_from(idx).unwrap_or(u64::MAX);
            out.push(id, corners, forced)?;
        }
        Ok(())
    }

    fn paints(&self, _bounds: &BakeBox, out: &mut PaintOut) -> Result<(), NavError> {
        for (idx, paint) in self.paints.iter().enumerate() {
            let id = u64::try_from(idx).unwrap_or(u64::MAX);
            out.push(id, &paint.outline, paint.z_min, paint.z_max, paint.area)?;
        }
        Ok(())
    }

    fn links(&self, core: &BakeBox, out: &mut Vec<OffMeshLink>) -> Result<(), NavError> {
        for link in &self.links {
            let ax = f64::from(link.a.x);
            let ay = f64::from(link.a.y);
            if ax >= core.min_x && ax < core.max_x && ay >= core.min_y && ay < core.max_y {
                out.push(link.clone());
            }
        }
        Ok(())
    }

    fn z_range(&self, bounds: &BakeBox) -> Result<Option<(f32, f32)>, NavError> {
        let mut lo = f32::INFINITY;
        let mut hi = f32::NEG_INFINITY;
        for &(corners, _) in &self.triangles {
            let min_x = corners
                .iter()
                .map(|p| f64::from(p.x))
                .fold(f64::INFINITY, f64::min);
            let max_x = corners
                .iter()
                .map(|p| f64::from(p.x))
                .fold(f64::NEG_INFINITY, f64::max);
            let min_y = corners
                .iter()
                .map(|p| f64::from(p.y))
                .fold(f64::INFINITY, f64::min);
            let max_y = corners
                .iter()
                .map(|p| f64::from(p.y))
                .fold(f64::NEG_INFINITY, f64::max);
            let touches = max_x >= bounds.min_x
                && min_x <= bounds.max_x
                && max_y >= bounds.min_y
                && min_y <= bounds.max_y;
            if touches {
                for pt in corners {
                    lo = lo.min(pt.z);
                    hi = hi.max(pt.z);
                }
            }
        }
        if lo.is_finite() && hi.is_finite() {
            Ok(Some((lo, hi)))
        } else {
            Ok(None)
        }
    }
}

/// In-memory [`AdtBytes`] reader used by [`label_islands`].
struct MemAdtBytes<'a> {
    bytes: &'a BTreeMap<AdtKey, Vec<u8>>,
}

impl AdtBytes for MemAdtBytes<'_> {
    fn read(&self, adt: AdtKey) -> Result<Vec<u8>, NavError> {
        self.bytes.get(&adt).cloned().ok_or(NavError::NotKnown(adt))
    }
}

/// A baked synthetic world ready to stage into [`router::tilecache::TileCache`].
#[derive(Clone, Debug)]
pub struct BuiltWorld {
    /// Map id.
    pub map_id: u32,
    /// Generation id.
    pub generation: Generation,
    /// World spec with baked ADTs and labelled islands.
    pub spec: WorldSpec,
    /// Index file entries for every baked ADT.
    pub files: Vec<AdtFile>,
    /// Raw encoded `WNAV` bytes per ADT.
    pub wnav_bytes: BTreeMap<AdtKey, Vec<u8>>,
}

impl BuiltWorld {
    /// Builds a fresh [`MapGeneration`] for staging into a [`router::tilecache::TileCache`].
    #[must_use]
    pub fn to_generation(&self) -> MapGeneration {
        self.to_generation_with_links(Vec::new())
    }

    /// Builds a fresh [`MapGeneration`] carrying `links` as the index's off-mesh link hashes.
    #[must_use]
    pub fn to_generation_with_links(&self, links: Vec<(u32, String)>) -> MapGeneration {
        MapGeneration {
            spec: self.spec.clone(),
            files: self.files.clone(),
            unbaked: Vec::new(),
            links,
            whpa: None,
        }
    }

    /// Builds a fresh [`MapGeneration`] carrying `links` and an optional baked `WHPA` graph.
    #[must_use]
    pub fn to_generation_with_whpa(
        &self,
        links: Vec<(u32, String)>,
        whpa: Option<std::sync::Arc<navmesh::WhpaGraph>>,
    ) -> MapGeneration {
        MapGeneration {
            spec: self.spec.clone(),
            files: self.files.clone(),
            unbaked: Vec::new(),
            links,
            whpa,
        }
    }

    /// Builds a [`MemLoader`] populated with all baked `WNAV` files of this world.
    #[must_use]
    pub fn loader(&self) -> MemLoader {
        MemLoader::from_map(&self.wnav_bytes)
    }

    /// Returns the sum of file bytes across all baked ADTs of this world.
    #[must_use]
    pub fn total_file_bytes(&self) -> u64 {
        self.files
            .iter()
            .map(|f| f.bytes)
            .fold(0_u64, u64::saturating_add)
    }
}

/// Synthetic [`IndoorSource`] marking points inside a horizontal [`BakeBox`] as indoor.
#[derive(Clone, Copy, Debug)]
pub struct BoxIndoorSource {
    /// Horizontal bounds of the indoor region in frame F.
    pub bounds: BakeBox,
}

impl IndoorSource for BoxIndoorSource {
    fn is_indoor(&self, p: WorldPoint, _max_dz: f32) -> Result<bool, NavError> {
        let x = f64::from(p.x);
        let y = f64::from(p.y);
        let inside = x >= self.bounds.min_x
            && x <= self.bounds.max_x
            && y >= self.bounds.min_y
            && y <= self.bounds.max_y;
        Ok(inside)
    }
}

/// Bakes `adts` from `scene` with explicit `settings` and optional `indoor` source, encodes `WNAV`
/// files, labels islands and returns a [`BuiltWorld`].
#[must_use]
pub fn build_world_with_settings(
    map_id: u32,
    generation: Generation,
    adts: &[AdtKey],
    scene: &SyntheticScene,
    settings: NavSettings,
    indoor: Option<&dyn IndoorSource>,
) -> BuiltWorld {
    assert!(
        adts.len() <= MAX_SYNTHETIC_ADTS,
        "synthetic world must have at most {MAX_SYNTHETIC_ADTS} ADTs"
    );
    let limits = BakeLimits::default();
    let mut wnav_bytes = BTreeMap::new();
    let mut baked_specs = Vec::new();
    let mut files = Vec::new();
    let mut adt_hashes = Vec::new();
    let mut z_min = f32::INFINITY;
    let mut z_max = f32::NEG_INFINITY;

    for &adt in adts {
        let outcome =
            bake_adt(scene, indoor, map_id, adt, &settings, &limits).expect("synthetic bake_adt");
        let AdtBakeOutcome::Baked(bake) = outcome else {
            continue;
        };
        for sub in &bake.subtiles {
            z_min = z_min.min(sub.z_min);
            z_max = z_max.max(sub.z_max);
        }
        let subtiles: Vec<(u8, u8)> = bake.subtiles.iter().map(|s| (s.sc, s.sr)).collect();
        let bytes = encode_wnav(&bake, &settings, [0_u8; 16]).expect("synthetic encode_wnav");
        let digest = sha256(&bytes);
        let file_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        files.push(AdtFile {
            adt,
            file: format!("{}_{}.wnav", adt.ax, adt.ay),
            bytes: file_len,
        });
        baked_specs.push(BakedAdtSpec {
            adt,
            sha256: digest,
            subtiles,
        });
        adt_hashes.push((adt, digest));
        wnav_bytes.insert(adt, bytes);
    }

    let reader = MemAdtBytes { bytes: &wnav_bytes };
    let islands =
        label_islands(map_id, &settings, &adt_hashes, &reader).expect("synthetic label_islands");

    if !z_min.is_finite() {
        z_min = -10.0;
        z_max = 10.0;
    }

    let spec = WorldSpec {
        map_id,
        settings,
        generation,
        z_min,
        z_max,
        baked: baked_specs,
        islands,
    };

    BuiltWorld {
        map_id,
        generation,
        spec,
        files,
        wnav_bytes,
    }
}

/// Bakes `adts` from `scene` with [`coarse_settings`], encodes `WNAV` files, labels islands and
/// returns a [`BuiltWorld`].
#[must_use]
pub fn build_world(
    map_id: u32,
    generation: Generation,
    adts: &[AdtKey],
    scene: &SyntheticScene,
) -> BuiltWorld {
    build_world_with_settings(map_id, generation, adts, scene, coarse_settings(), None)
}

/// Builds a flat floor over the 2 x 2 ADT grid `(32, 32), (33, 32), (32, 33), (33, 33)` at `z = 0`.
#[must_use]
pub fn flat_floor_2x2(map_id: u32, generation: Generation) -> BuiltWorld {
    let adts = [
        AdtKey { ax: 32, ay: 32 },
        AdtKey { ax: 33, ay: 32 },
        AdtKey { ax: 32, ay: 33 },
        AdtKey { ax: 33, ay: 33 },
    ];
    let extent = f32_coord(2.0 * TILE_YD);
    let mut scene = SyntheticScene::new();
    scene.floor(-extent - 10.0, -extent - 10.0, 10.0, 10.0, 0.0);
    build_world(map_id, generation, &adts, &scene)
}

/// Builds a 3-ADT horizontal corridor `(32, 32), (33, 32), (34, 32)` with staggered small pillars
/// so a long path across it visits ~80-150 polygons (used to trigger small->large escalation and
/// chained fallback with small injected pools).
#[must_use]
pub fn pillar_corridor_3x1(map_id: u32, generation: Generation) -> BuiltWorld {
    let adts = [
        AdtKey { ax: 32, ay: 32 },
        AdtKey { ax: 33, ay: 32 },
        AdtKey { ax: 34, ay: 32 },
    ];
    let y_min = -f32_coord(3.0 * TILE_YD) - 10.0;
    let x_min = -f32_coord(TILE_YD) - 10.0;
    let mut scene = SyntheticScene::new();
    scene.floor(x_min, y_min, 10.0, 10.0, 0.0);

    // Place rows of small 4x4 yd pillars along the y axis (from y = -60 down to y = -1500) so the
    // navmesh tessellates into many polygons along the corridor while remaining easily walkable.
    let mut y = -60.0_f32;
    let mut row = 0_u32;
    while y > -1520.0 {
        let x_offset = if row % 2 == 0 { 0.0 } else { 15.0 };
        for col in 0..4 {
            #[allow(
                clippy::cast_precision_loss,
                reason = "small column index fits cleanly in f32"
            )]
            let cx = -180.0 - (col as f32) * 30.0 - x_offset;
            scene.obstacle_box(cx - 2.0, y - 2.0, cx + 2.0, y + 2.0, -1.0, 6.0);
        }
        y -= 30.0;
        row += 1;
    }

    build_world(map_id, generation, &adts, &scene)
}

/// Builds a single-ADT world `(32, 32)` with two walkable floors 6 yd apart (`z = 0` and `z = 6`)
/// under the same horizontal footprint.
#[must_use]
pub fn two_floors_world(map_id: u32, generation: Generation) -> BuiltWorld {
    let adts = [AdtKey { ax: 32, ay: 32 }];
    let mut scene = SyntheticScene::new();
    // Large enough (> 120 yd wide) that both floors easily escape the 60 yd escape radius.
    scene.floor(-450.0, -450.0, -50.0, -50.0, 0.0);
    scene.floor(-450.0, -450.0, -50.0, -50.0, 6.0);
    build_world(map_id, generation, &adts, &scene)
}

/// Builds a single-ADT world `(32, 32)` with two disconnected walkable islands separated by a gap.
#[must_use]
pub fn two_islands_world(map_id: u32, generation: Generation) -> BuiltWorld {
    let adts = [AdtKey { ax: 32, ay: 32 }];
    let mut scene = SyntheticScene::new();
    // Island A: x in [-200, -50], y in [-400, -100]
    scene.floor(-200.0, -400.0, -50.0, -100.0, 0.0);
    // Island B: x in [-450, -300], y in [-400, -100] (100 yd gap between -200 and -300)
    scene.floor(-450.0, -400.0, -300.0, -100.0, 0.0);
    build_world(map_id, generation, &adts, &scene)
}

/// Map id of the golden world.
pub const GOLDEN_MAP_ID: u32 = 1;
/// Elevator off-mesh link id in the golden world's two-floor building.
pub const GOLDEN_ELEVATOR_LINK_ID: u32 = 1001;
/// Elevator wait time in seconds in the golden world.
pub const GOLDEN_ELEVATOR_WAIT_S: f64 = 5.0;
/// Elevator ride time in seconds in the golden world.
pub const GOLDEN_ELEVATOR_RIDE_S: f64 = 4.0;
/// Boat wait time in seconds in the golden world.
pub const GOLDEN_BOAT_WAIT_S: f64 = 15.0;
/// Boat ride time in seconds in the golden world.
pub const GOLDEN_BOAT_RIDE_S: f64 = 25.0;

/// The cached golden world of part 04 section 9.2 (12 ADTs: `ax in 32..=35`, `ay in 32..=34`),
/// together with its canonical elevator geometry hash.
#[derive(Clone, Debug)]
pub struct GoldenWorld {
    /// Baked 12-ADT navmesh world for generation 1.
    pub world: BuiltWorld,
    /// Canonical `geometry_hash` of the building's elevator link (`GOLDEN_ELEVATOR_LINK_ID`).
    pub elevator_hash: String,
    /// Elevator record matching `elevator_hash`.
    pub elevator_record: ElevatorRecord,
}

impl GoldenWorld {
    /// Returns a [`MapGeneration`] with `generation` and `elevator_hash` as link `GOLDEN_ELEVATOR_LINK_ID`.
    #[must_use]
    pub fn generation_with_hash(&self, generation: Generation, hash: &str) -> MapGeneration {
        let mut spec = self.world.spec.clone();
        spec.generation = generation;
        MapGeneration {
            spec,
            files: self.world.files.clone(),
            unbaked: Vec::new(),
            links: vec![(GOLDEN_ELEVATOR_LINK_ID, hash.to_owned())],
            whpa: None,
        }
    }

    /// Returns the default [`MapGeneration`] (generation 1, matching elevator hash).
    #[must_use]
    pub fn to_generation(&self) -> MapGeneration {
        self.generation_with_hash(self.world.generation, &self.elevator_hash)
    }
}

/// Builds the golden world once per test binary (`OnceLock`) with all section 9.2 features:
/// flat ground, river with deep band, 48-degree ramp with gentle detour, two-floor building with
/// ramp + elevator link, cave under a hill, lava pool (hazard), fatigue sea strip, offshore island,
/// and 12 ADTs (`ax in 32..=35, ay in 32..=34`).
#[allow(
    clippy::too_many_lines,
    reason = "declarative golden world builder assembling all section 9.2 features in one scene"
)]
#[must_use]
pub fn golden_world() -> &'static GoldenWorld {
    static GOLDEN: OnceLock<GoldenWorld> = OnceLock::new();
    GOLDEN.get_or_init(|| {
        let mut adts = Vec::with_capacity(12);
        for ay in 32..=34 {
            for ax in 32..=35 {
                adts.push(AdtKey { ax, ay });
            }
        }

        let mut scene = SyntheticScene::new();

        // 1. Mainland flat ground: x in [-1550, -50], y in [-1450, -50], z = 0.0.
        //    (50 yd margin at x > -50 gives RG6 a clean 45 yd unwalkable void.)
        scene.floor(-1550.0, -1450.0, -50.0, -50.0, 0.0);

        // 2. River with deep band (RG2): deep water across x in [-430, -370], y in [-450, -100].
        scene.paint_rect(
            -430.0,
            -450.0,
            -370.0,
            -100.0,
            -2.0,
            2.0,
            SurfaceArea::DeepWater,
        );

        // 3. Raised plateau with a 48-degree ramp (RG3) and a longer gentle detour ramp:
        //    Plateau at z = 10 over x in [-740, -660], y in [-300, -200].
        scene.floor(-740.0, -300.0, -660.0, -200.0, 10.0);
        //    Short 48-degree ramp on east side: x from -660.0 (z=10) to -651.0 (z=0), y in [-270, -230].
        //    dx = 9.0, dz = 10.0 -> atan2(10, 9) = 48.01 deg (SurfaceArea::Steep); x0 < x1 for +z normal.
        scene.ramp_x(-660.0, 10.0, -651.0, 0.0, -270.0, -230.0, None);
        //    Longer gentle detour ramp on west side: x from -780.0 (z=0) to -740.0 (z=10), y in [-270, -230].
        //    dx = 40.0, dz = 10.0 -> atan2(10, 40) = 14.04 deg (SurfaceArea::Ground).
        scene.ramp_x(-780.0, 0.0, -740.0, 10.0, -270.0, -230.0, None);

        // 4. Two-floor building joined by a ramp and an elevator link (RG4, RG13, RG14):
        //    Upper floor at z = 12 over x in [-330, -170], y in [-920, -680] (160x240 yd -> escapes 60 yd).
        scene.floor(-330.0, -920.0, -170.0, -680.0, 12.0);
        //    Gentle ramp at south end: y from -960 (z=0) to -920 (z=12), x in [-270, -230].
        scene.ramp_y(-270.0, -230.0, -960.0, 0.0, -920.0, 12.0, None);
        //    Elevator off-mesh link at (-250, -720): z = 0 <-> z = 12.
        let elev_bottom = [-250.0_f64, -720.0, 0.0];
        let elev_top = [-250.0_f64, -720.0, 12.0];
        scene.link(OffMeshLink {
            link_id: GOLDEN_ELEVATOR_LINK_ID,
            a: WorldPoint {
                x: -250.0,
                y: -720.0,
                z: 0.0,
            },
            b: WorldPoint {
                x: -250.0,
                y: -720.0,
                z: 12.0,
            },
            radius_yd: 3.0,
            bidirectional: true,
        });

        // 5. Cave under a hill (RG5):
        //    Ground floor at z = 0 is the cave; hill surface at z = 10 over x in [-930, -770], y in [-930, -770].
        scene.floor(-930.0, -930.0, -770.0, -770.0, 10.0);

        // 6. Lava pool (RG7, hazard liquid): x in [-620, -580], y in [-720, -680].
        scene.paint_rect(
            -620.0,
            -720.0,
            -580.0,
            -680.0,
            -2.0,
            2.0,
            SurfaceArea::Hazard,
        );

        // 7. Fatigue sea strip (RG8): x in [-1550, -50], y in [-1650, -1450], z = 0.0, painted Fatigue.
        scene.floor(-1550.0, -1650.0, -50.0, -1450.0, 0.0);
        scene.paint_rect(
            -1550.0,
            -1650.0,
            -50.0,
            -1450.0,
            -2.0,
            2.0,
            SurfaceArea::Fatigue,
        );

        // 8. Offshore island (RG8, RG9): x in [-1550, -50], y in [-2050, -1650], z = 0.0.
        scene.floor(-1550.0, -2050.0, -50.0, -1650.0, 0.0);

        let world = build_world(GOLDEN_MAP_ID, Generation(1), &adts, &scene);

        let curated_elev = Elevator {
            link_id: GOLDEN_ELEVATOR_LINK_ID,
            key: "golden-lift".to_owned(),
            names: Names {
                en: "Golden Lift".to_owned(),
                es: "Ascensor Dorado".to_owned(),
            },
            map_id: GOLDEN_MAP_ID,
            bottom: elev_bottom,
            top: elev_top,
            radius_yd: 3.0,
            bidirectional: true,
            ride_s: Estimated {
                value: GOLDEN_ELEVATOR_RIDE_S,
                is_estimated: true,
            },
            wait_s: Estimated {
                value: GOLDEN_ELEVATOR_WAIT_S,
                is_estimated: true,
            },
            ends_source: EndsSource::Estimate,
        };
        let elevator_hash = elevator_geometry_hash(&curated_elev);
        let elevator_record = ElevatorRecord {
            link_id: GOLDEN_ELEVATOR_LINK_ID,
            key: curated_elev.key,
            geometry_hash: elevator_hash.clone(),
            names: curated_elev.names,
            map_id: GOLDEN_MAP_ID,
            bottom: elev_bottom,
            top: elev_top,
            radius_yd: 3.0,
            bidirectional: true,
            ride_s: GOLDEN_ELEVATOR_RIDE_S,
            ride_is_estimated: true,
            wait_s: GOLDEN_ELEVATOR_WAIT_S,
            wait_is_estimated: true,
        };

        GoldenWorld {
            world,
            elevator_hash,
            elevator_record,
        }
    })
}

/// Builds the golden [`RouteData`] (generation `gen_hex`, elevator hash `elevator_hash_override` if
/// provided) with 3 flight nodes, 2 chained taxi paths, 1 boat route, the building elevator, and an
/// [`AreaGrid`] containing a high-level zone (area 2) and an enemy hub (area 3).
#[allow(
    clippy::too_many_lines,
    reason = "declarative golden RouteData builder assembling areas, grid, flights, boat and elevator"
)]
#[must_use]
pub fn golden_route_data(gen_hex: &str, elevator_hash_override: Option<&str>) -> RouteData {
    let gw = golden_world();
    let mut elev = gw.elevator_record.clone();
    if let Some(override_hash) = elevator_hash_override {
        override_hash.clone_into(&mut elev.geometry_hash);
    }

    // Build custom 4x3 AreaGrid covering ax in 32..=35, ay in 32..=34.
    let mut grid = AreaGrid::new(GOLDEN_MAP_ID, 32, 32, 4, 3).expect("valid golden grid");
    for ay in 32_u8..=34 {
        for ax in 32_u8..=35 {
            let mut chunk_areas = [1_u32; 256];
            for iy in 0_u32..16 {
                for ix in 0_u32..16 {
                    let cx =
                        HALF_MAP_YD - f64::from(ay) * TILE_YD - (f64::from(iy) + 0.5) * CHUNK_YD;
                    let cy =
                        HALF_MAP_YD - f64::from(ax) * TILE_YD - (f64::from(ix) + 0.5) * CHUNK_YD;
                    let area_id = if (-1300.0..=-1100.0).contains(&cx)
                        && (-550.0..=-250.0).contains(&cy)
                    {
                        2
                    } else if (-1300.0..=-1100.0).contains(&cx) && (-1050.0..=-900.0).contains(&cy)
                    {
                        3
                    } else {
                        1
                    };
                    let idx = usize::try_from(iy * 16 + ix).expect("chunk idx");
                    chunk_areas[idx] = area_id;
                }
            }
            grid.set_adt(ax, ay, &chunk_areas).expect("set golden adt");
        }
    }

    let boat_stops = vec![
        make_stop("mainland-dock", GOLDEN_MAP_ID, -300.0, -1420.0, 0.0, 20.0),
        make_stop("island-dock", GOLDEN_MAP_ID, -300.0, -1680.0, 0.0, 20.0),
    ];
    let boat_hops = vec![
        SnapshotHop {
            from: "mainland-dock".to_owned(),
            to: "island-dock".to_owned(),
            ride_s: GOLDEN_BOAT_RIDE_S,
            ride_is_estimated: false,
            wait_s: GOLDEN_BOAT_WAIT_S,
            wait_is_estimated: true,
        },
        SnapshotHop {
            from: "island-dock".to_owned(),
            to: "mainland-dock".to_owned(),
            ride_s: GOLDEN_BOAT_RIDE_S,
            ride_is_estimated: false,
            wait_s: GOLDEN_BOAT_WAIT_S,
            wait_is_estimated: true,
        },
    ];

    RouteDataBuilder::new()
        .generation(gen_hex)
        .area(1, GOLDEN_MAP_ID, "Safe Plains", Some(1), false, None, false)
        .area(
            2,
            GOLDEN_MAP_ID,
            "Highland Wastes",
            Some(50),
            false,
            None,
            false,
        )
        .area(
            3,
            GOLDEN_MAP_ID,
            "Enemy Outpost",
            Some(1),
            false,
            Some(CuratedHubFaction::Horde),
            false,
        )
        .taxi_node(101, GOLDEN_MAP_ID, -150.0, -1200.0, 0.0, 0x3)
        .taxi_node(102, GOLDEN_MAP_ID, -750.0, -1200.0, 0.0, 0x3)
        .taxi_node(103, GOLDEN_MAP_ID, -1450.0, -1200.0, 0.0, 0x3)
        .taxi_path_with_points(
            201,
            101,
            102,
            500,
            600.0,
            0.0,
            vec![
                TaxiPoint {
                    map_id: GOLDEN_MAP_ID,
                    x: -150.0,
                    y: -1200.0,
                    z: 20.0,
                    flags: 0,
                    delay_s: 0.0,
                },
                TaxiPoint {
                    map_id: GOLDEN_MAP_ID,
                    x: -750.0,
                    y: -1200.0,
                    z: 20.0,
                    flags: 0,
                    delay_s: 0.0,
                },
            ],
        )
        .taxi_path_with_points(
            202,
            102,
            103,
            500,
            700.0,
            0.0,
            vec![
                TaxiPoint {
                    map_id: GOLDEN_MAP_ID,
                    x: -750.0,
                    y: -1200.0,
                    z: 20.0,
                    flags: 0,
                    delay_s: 0.0,
                },
                TaxiPoint {
                    map_id: GOLDEN_MAP_ID,
                    x: -1450.0,
                    y: -1200.0,
                    z: 20.0,
                    flags: 0,
                    delay_s: 0.0,
                },
            ],
        )
        .transport_route(
            "golden-ferry",
            RouteKind::Boat,
            RouteFaction::Neutral,
            0,
            None,
            boat_stops,
            boat_hops,
        )
        .elevator_record(elev)
        .custom_grid(grid)
        .build()
}

/// Map id of the RG15 indoor-strip synthetic world.
pub const INDOOR_STRIP_MAP_ID: u32 = 2;

/// Cached RG15 indoor-strip worlds: identical 1-ADT flat strip baked once with `indoor_bits: true`
/// and once with `indoor_bits: false`.
#[derive(Clone, Debug)]
pub struct IndoorStripWorlds {
    /// Strip baked with `indoor_bits: true` and [`BoxIndoorSource`] covering the middle sub-tile.
    pub with_indoor: BuiltWorld,
    /// Same strip baked with `indoor_bits: false` and `indoor: None`.
    pub without_indoor: BuiltWorld,
    /// Exact bounds of the indoor middle sub-tile `(sc = 1, sr = 1)` of ADT `(32, 32)`.
    pub indoor_box: BakeBox,
}

/// Builds the RG15 indoor-strip worlds once per test binary (`OnceLock`).
///
/// The strip spans three sub-tiles (`sr in 0..=2`, `x in [-400, 0]`) inside sub-tile column `sc = 1`
/// (`y in [-220, -180]`, narrower than the 133.33 yd sub-tile width) of ADT `(32, 32)` so every path
/// between `sr = 0` and `sr = 2` must cross the indoor middle sub-tile `sr = 1`.
#[must_use]
pub fn indoor_strip_worlds() -> &'static IndoorStripWorlds {
    static INDOOR: OnceLock<IndoorStripWorlds> = OnceLock::new();
    INDOOR.get_or_init(|| {
        let adt = AdtKey { ax: 32, ay: 32 };
        let indoor_box = SubtileKey { adt, sc: 1, sr: 1 }
            .bounds(4)
            .expect("valid subtile bounds");

        let mut scene = SyntheticScene::new();
        // Three sub-tiles long along X ([-400, 0]), 40 yd wide along Y ([-220, -180]) inside sc = 1.
        scene.floor(-400.0, -220.0, 0.0, -180.0, 0.0);

        let indoor_source = BoxIndoorSource { bounds: indoor_box };
        let indoor_settings = NavSettings {
            indoor_bits: true,
            ..coarse_settings()
        };
        let outdoor_settings = NavSettings {
            indoor_bits: false,
            ..coarse_settings()
        };

        let with_indoor = build_world_with_settings(
            INDOOR_STRIP_MAP_ID,
            Generation(1),
            &[adt],
            &scene,
            indoor_settings,
            Some(&indoor_source),
        );
        let without_indoor = build_world_with_settings(
            INDOOR_STRIP_MAP_ID,
            Generation(1),
            &[adt],
            &scene,
            outdoor_settings,
            None,
        );

        IndoorStripWorlds {
            with_indoor,
            without_indoor,
            indoor_box,
        }
    })
}

/// Builds minimal safe [`RouteData`] for [`INDOOR_STRIP_MAP_ID`].
#[must_use]
pub fn indoor_strip_route_data() -> RouteData {
    RouteDataBuilder::new()
        .generation("0000000000000015")
        .area(
            1,
            INDOOR_STRIP_MAP_ID,
            "Indoor Strip",
            Some(1),
            false,
            None,
            false,
        )
        .build()
}
