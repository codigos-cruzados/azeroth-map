//! Synthetic test helpers for `routerd` unit tests.
//!
//! Builds temporary directories under `std::env::temp_dir()`, flat-quad synthetic `WNAV` worlds using coarse test
//! settings (with `indoor_bits: false` named explicitly), and synthetic `NavIndex` / `RouteIndex` fixtures.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use navmesh::index::{AdtEntry, AdtStatus, IslandsRef, NavIndex};
use navmesh::{
    AdtBakeOutcome, AdtKey, BakeBox, BakeLimits, BakedAdtSpec, CollisionSource, Generation,
    HALF_MAP_YD, IslandTable, NavError, NavSettings, OffMeshLink, PaintOut, TILE_YD, TriangleOut,
    WorldPoint, WorldSpec, bake_adt, encode_wnav, hex16, sha256,
};
use router::Clock;

/// Counter ensuring unique temp directory names across parallel tests.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Owned temporary directory under `std::env::temp_dir()`, removed on drop.
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Creates a new empty temporary directory with a unique name under `std::env::temp_dir()`.
    pub(crate) fn new(prefix: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("wowmap-routerd-{prefix}-{pid}-{id}"));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    /// Returns the path of the temporary directory.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Simple deterministic clock for tests.
pub(crate) struct TestClock {
    now: AtomicU64,
}

impl TestClock {
    /// Creates a clock starting at 0 microseconds.
    pub(crate) fn new() -> Self {
        Self {
            now: AtomicU64::new(0),
        }
    }
}

impl Clock for TestClock {
    fn now_us(&self) -> u64 {
        self.now.fetch_add(100, Ordering::Relaxed)
    }
}

/// Coarse test bake settings (part 04 section 9.2), explicitly naming `indoor_bits: false`.
pub(crate) fn coarse_settings() -> NavSettings {
    let base = NavSettings::product(4).expect("product(4) settings");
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

/// Flat horizontal quad covering one ADT at `z = 0.0`.
struct FlatAdtQuad {
    min_x: f32,
    max_x: f32,
    min_y: f32,
    max_y: f32,
    z: f32,
}

impl FlatAdtQuad {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "ADT bounds in frame F fit cleanly in f32"
    )]
    fn for_adt(adt: AdtKey) -> Self {
        let north_x = HALF_MAP_YD - f64::from(adt.ay) * TILE_YD;
        let south_x = north_x - TILE_YD;
        let west_y = HALF_MAP_YD - f64::from(adt.ax) * TILE_YD;
        let east_y = west_y - TILE_YD;
        let pad = 20.0;
        Self {
            min_x: (south_x + pad) as f32,
            max_x: (north_x - pad) as f32,
            min_y: (east_y + pad) as f32,
            max_y: (west_y - pad) as f32,
            z: 0.0,
        }
    }
}

impl CollisionSource for FlatAdtQuad {
    fn triangles(&self, _bounds: &BakeBox, out: &mut TriangleOut) -> Result<(), NavError> {
        let p0 = WorldPoint {
            x: self.min_x,
            y: self.min_y,
            z: self.z,
        };
        let p1 = WorldPoint {
            x: self.max_x,
            y: self.min_y,
            z: self.z,
        };
        let p2 = WorldPoint {
            x: self.max_x,
            y: self.max_y,
            z: self.z,
        };
        let p3 = WorldPoint {
            x: self.min_x,
            y: self.max_y,
            z: self.z,
        };
        out.push(0, [p0, p1, p2], None)?;
        out.push(1, [p0, p2, p3], None)?;
        Ok(())
    }

    fn paints(&self, _bounds: &BakeBox, _out: &mut PaintOut) -> Result<(), NavError> {
        Ok(())
    }

    fn links(&self, _core: &BakeBox, _out: &mut Vec<OffMeshLink>) -> Result<(), NavError> {
        Ok(())
    }

    fn z_range(&self, _bounds: &BakeBox) -> Result<Option<(f32, f32)>, NavError> {
        Ok(Some((self.z, self.z)))
    }
}

/// Output of [`build_single_adt_world`].
pub(crate) struct BuiltAdtWorld {
    /// World specification ready for [`navmesh::NavWorld::new`].
    pub(crate) spec: WorldSpec,
    /// Relative file name `t/{ax:02}_{ay:02}-{hex16}.wnav`.
    pub(crate) file_name: String,
    /// Encoded `WNAV` bytes.
    pub(crate) wnav_bytes: Vec<u8>,
}

/// Bakes one synthetic flat-quad ADT with coarse settings and returns a ready [`WorldSpec`] and `WNAV` bytes.
pub(crate) fn build_single_adt_world(
    map_id: u32,
    generation: Generation,
    adt: AdtKey,
) -> BuiltAdtWorld {
    let settings = coarse_settings();
    let quad = FlatAdtQuad::for_adt(adt);
    let outcome = bake_adt(&quad, None, map_id, adt, &settings, &BakeLimits::default())
        .expect("bake synthetic adt");
    let AdtBakeOutcome::Baked(bake) = outcome else {
        panic!("synthetic flat quad must produce a baked ADT");
    };
    let mut z_min = f32::INFINITY;
    let mut z_max = f32::NEG_INFINITY;
    for sub in &bake.subtiles {
        z_min = z_min.min(sub.z_min);
        z_max = z_max.max(sub.z_max);
    }
    let subtiles: Vec<(u8, u8)> = bake.subtiles.iter().map(|s| (s.sc, s.sr)).collect();
    let wnav_bytes = encode_wnav(&bake, &settings, [0_u8; 16]).expect("encode synthetic wnav");
    let digest = sha256(&wnav_bytes);
    let file_name = format!("t/{:02}_{:02}-{}.wnav", adt.ax, adt.ay, hex16(&digest));
    let islands = IslandTable::single_island(map_id, &[(adt, wnav_bytes.as_slice())])
        .expect("single_island for synthetic adt");

    let spec = WorldSpec {
        map_id,
        settings,
        generation,
        z_min,
        z_max,
        baked: vec![BakedAdtSpec {
            adt,
            sha256: digest,
            subtiles,
        }],
        islands,
    };

    BuiltAdtWorld {
        spec,
        file_name,
        wnav_bytes,
    }
}

/// Writes a valid empty-ADTs nav generation (`index.json` + `islands-{h}.wisl`) into `nav_dir/{folder_id}/`.
///
/// Returns `(index, islands_file_name)`.
pub(crate) fn write_empty_nav_generation(
    nav_dir: &Path,
    folder_id: u32,
    index_map_id: u32,
    settings: NavSettings,
    empty_adts: &[(u8, u8)],
) -> (NavIndex, String) {
    let map_dir = nav_dir.join(folder_id.to_string());
    std::fs::create_dir_all(&map_dir).expect("create nav map dir");

    let settings_hash = settings.settings_hash();
    let islands = IslandTable::single_island(index_map_id, &[]).expect("empty single_island");
    let islands_bytes = islands.encode(index_map_id, settings_hash);
    let islands_sha = sha256(&islands_bytes);
    let islands_file = format!("islands-{}.wisl", hex16(&islands_sha));
    std::fs::write(map_dir.join(&islands_file), &islands_bytes).expect("write islands file");

    let mut adts: Vec<AdtEntry> = empty_adts
        .iter()
        .map(|&(ax, ay)| AdtEntry {
            ax,
            ay,
            input_hash: Some([0xAB; 16]),
            status: AdtStatus::Empty,
        })
        .collect();
    adts.sort_by_key(|e| (e.ay, e.ax));

    let mut index = NavIndex {
        map_id: index_map_id,
        generation: Generation(0),
        settings_hash,
        settings,
        z_min: 0.0,
        z_max: 0.0,
        islands: IslandsRef {
            file: islands_file.clone(),
            bytes: u64::try_from(islands_bytes.len()).expect("len"),
            sha256: islands_sha,
            count: islands.count(),
        },
        whpa: None,
        adts,
        links: Vec::new(),
        bake_trace_id: "0123456789abcdef0123456789abcdef".to_owned(),
    };
    index.generation = index.compute_generation();

    let index_bytes = index.to_json_bytes();
    std::fs::write(map_dir.join("index.json"), &index_bytes).expect("write nav index");
    (index, islands_file)
}
