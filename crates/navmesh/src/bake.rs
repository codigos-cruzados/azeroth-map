//! The bake of one ADT and its result types: sub-tile blobs, baked links and statistics.
//!
//! [`bake_adt`] bakes the `k` by `k` sub-tiles of one ADT, each as one library bake job over the sub-tile's bordered
//! box, and reads its own output back through the Detour tile parse. The library stays behind this module: no public
//! item holds a library type.

use std::time::Instant;

use navmesh_rs::bake::{
    BakeConfig, BakeError, BakeJob, GeometrySource, GridLayout, JobOptions, OffMeshSink, TileKey,
    TileOutput, TriangleSink, VolumeSink,
};
use navmesh_rs::{Budget, Error as LibraryError, Progress};

use crate::area::SurfaceArea;
use crate::budget::SUBTILE_LIBRARY_BYTES;
use crate::dnav::{DnavHeader, DnavTile, parse_dnav};
use crate::error::NavError;
use crate::frame::{AdtKey, BakeBox, HALF_MAP_YD, SubtileKey, WorldPoint, from_recast, to_recast};
use crate::settings::NavSettings;
use crate::source::{CollisionSource, IndoorSource, OffMeshLink, PaintOut, TriangleOut};

/// The bake result of one ADT, the input of [`crate::encode_wnav`].
#[derive(Clone, Debug, PartialEq)]
pub struct AdtBake {
    /// Map id of the ADT.
    pub map_id: u32,
    /// The ADT that was baked.
    pub adt: AdtKey,
    /// Sub-tiles per ADT edge (4 or 8).
    pub k: u8,
    /// The non-empty sub-tiles, in any order.
    pub subtiles: Vec<SubtileBlob>,
    /// The off-mesh links baked into this ADT.
    pub links: Vec<BakedLink>,
    /// Statistics of the whole ADT.
    pub stats: AdtStats,
}

/// One baked sub-tile: navmesh height range (not bias-corrected), polygon count, DNAV bytes and the indoor bits (one
/// per polygon in library order, LSB first) when `indoor_bits` is set.
#[derive(Clone, Debug, PartialEq)]
pub struct SubtileBlob {
    /// Sub-tile column inside the ADT.
    pub sc: u8,
    /// Sub-tile row inside the ADT.
    pub sr: u8,
    /// Lowest polygon and detail vertex height in yards, not bias-corrected.
    pub z_min: f32,
    /// Highest polygon and detail vertex height in yards, not bias-corrected.
    pub z_max: f32,
    /// Number of polygons of the sub-tile.
    pub polys: u32,
    /// The Detour tile bytes exactly as the library wrote them.
    pub dnav: Vec<u8>,
    /// One bit per polygon, LSB first, when indoor bits are baked.
    pub indoor: Option<Vec<u8>>,
    /// Statistics of the sub-tile.
    pub stats: SubtileStats,
}

/// An off-mesh link baked into an ADT and the sub-tile that holds its polygon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BakedLink {
    /// Link id.
    pub link_id: u32,
    /// Sub-tile column of the link polygon.
    pub sc: u8,
    /// Sub-tile row of the link polygon.
    pub sr: u8,
}

/// Statistics of one sub-tile bake.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SubtileStats {
    /// Vertices of the navmesh.
    pub verts: u32,
    /// Triangles of the detail mesh.
    pub detail_tris: u32,
    /// Polygons per area id; index 0 is unused and indexes 1 to 8 are the surface areas.
    pub polys_by_area: [u32; 9],
    /// Polygon count over the polygon cap.
    pub cap_ratio: f32,
    /// Bake time in milliseconds.
    pub bake_ms: u32,
    /// Degenerate triangles dropped before the bake.
    pub degenerate_dropped: u64,
    /// Contours the library triangulated in part: `triangulation.failed_contours` of the library's bake output for
    /// this sub-tile.
    pub partial_contours: u32,
}

/// Statistics of one ADT bake.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AdtStats {
    /// Polygons of the ADT.
    pub polys: u32,
    /// Polygons per area id; index 0 is unused and indexes 1 to 8 are the surface areas.
    pub polys_by_area: [u32; 9],
    /// Largest polygon cap ratio over the sub-tiles.
    pub max_cap_ratio: f32,
    /// Bake time of the ADT in milliseconds.
    pub bake_ms: u32,
}

/// The caps of one sub-tile bake.
#[derive(Clone, Copy, Debug)]
pub struct BakeLimits {
    /// Most vertices of one sub-tile.
    pub max_verts: u32,
    /// Most polygons of one sub-tile.
    pub max_polys: u32,
    /// Most bytes the library may charge while it bakes one sub-tile.
    pub max_library_bytes: usize,
}

impl Default for BakeLimits {
    /// 65,535 vertices, 65,535 polygons and `budget::SUBTILE_LIBRARY_BYTES` (384 MiB).
    fn default() -> Self {
        Self {
            max_verts: CAP_LIMIT,
            max_polys: CAP_LIMIT,
            max_library_bytes: usize::try_from(SUBTILE_LIBRARY_BYTES).unwrap_or(usize::MAX),
        }
    }
}

/// The result of [`bake_adt`].
#[derive(Clone, Debug, PartialEq)]
pub enum AdtBakeOutcome {
    /// At least one sub-tile has polygons.
    Baked(AdtBake),
    /// No sub-tile has a polygon; the ADT has no file.
    Empty,
}

/// Largest vertex or polygon count of a Detour tile: the 16-bit index limit.
const CAP_LIMIT: u32 = 65_535;
/// Cells of the library height grid.
const HEIGHT_GRID_CELLS: u32 = 8191;
/// Largest multiplicative step applied to `cell_height_yd` when a single sub-tile exceeds the height grid.
const MAX_ADAPTIVE_CH_STEPS: u32 = 4;
/// Fractional increment per adaptive `cell_height_yd` step (25% per step, up to 2.0x base).
const ADAPTIVE_CH_STEP_FRAC: f64 = 0.25;
/// Polygon flags of an off-mesh link: `1 | (1 << Elevator)`.
const LINK_AREA: SurfaceArea = SurfaceArea::Elevator;

/// Recast's own slope test (`normal.z > cos(angle)` in frame F): `Ground` up to `steep_from_deg`, `Steep` up to
/// `max_slope_deg`, `None` above or for a degenerate triangle.
///
/// The arithmetic repeats the library's in `f32`, so a triangle is cleared by the library exactly when this returns
/// `None`.
#[must_use]
pub fn classify_slope(tri: &[WorldPoint; 3], settings: &NavSettings) -> Option<SurfaceArea> {
    let [a, b, c] = tri.map(to_recast);
    let e0 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let e1 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
    let normal_up = e0[2] * e1[0] - e0[0] * e1[2];
    let normal = [
        e0[1] * e1[2] - e0[2] * e1[1],
        normal_up,
        e0[0] * e1[1] - e0[1] * e1[0],
    ];
    let length_squared = normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2];
    let up = normal[1] * (1.0 / length_squared.sqrt());
    if !up.is_finite() {
        return None;
    }
    let ground_limit = (settings.steep_from_deg / 180.0 * std::f32::consts::PI).cos();
    let steep_limit = (settings.max_slope_deg / 180.0 * std::f32::consts::PI).cos();
    if up > ground_limit {
        Some(SurfaceArea::Ground)
    } else if up > steep_limit {
        Some(SurfaceArea::Steep)
    } else {
        None
    }
}

/// Bakes the `k x k` sub-tiles of one ADT in sequence (sr, then sc), each as one library `BakeJob` over a
/// `GridLayout` of the map grid with the sub-tile's own vertical range. `indoor` must be `Some` exactly when
/// `settings.indoor_bits`.
///
/// A sub-tile whose box holds no triangle or paint, or whose bake leaves no polygon, is absent from the result. The
/// links of a sub-tile are the ones the library kept as off-mesh connections.
///
/// # Errors
/// `NavError::InvalidSettings` for settings that break a rule; `NavError::InvalidArgument` when `indoor` and
/// `settings.indoor_bits` disagree; and, naming the sub-tile where one applies, `NavError::TileCap`,
/// `NavError::VerticalSpan`, `NavError::MemoryCap`, `NavError::LinkOutOfReach`, `NavError::Library` and
/// `NavError::Input` (also for a link that breaks a rule).
pub fn bake_adt(
    src: &dyn CollisionSource,
    indoor: Option<&dyn IndoorSource>,
    map_id: u32,
    adt: AdtKey,
    settings: &NavSettings,
    limits: &BakeLimits,
) -> Result<AdtBakeOutcome, NavError> {
    settings.validate()?;
    if indoor.is_some() != settings.indoor_bits {
        return Err(NavError::InvalidArgument(
            "indoor source must be given exactly when indoor_bits is set",
        ));
    }
    let started = Instant::now();
    let config = library_config(settings, limits)?;
    let flat_layout = column_layout(settings, &config, 0.0, 0.0)?;
    let context = BakeContext {
        src,
        indoor,
        settings,
        limits,
        config,
        flat_layout,
    };

    let k = settings.subtiles_per_adt;
    let mut subtiles = Vec::new();
    let mut links = Vec::new();
    for sr in 0..k {
        for sc in 0..k {
            let key = SubtileKey { adt, sc, sr };
            if let Some(baked) = bake_subtile(&context, key)? {
                subtiles.push(baked.blob);
                links.extend(baked.links);
            }
        }
    }
    if subtiles.is_empty() {
        return Ok(AdtBakeOutcome::Empty);
    }
    let stats = adt_stats(&subtiles, started);
    Ok(AdtBakeOutcome::Baked(AdtBake {
        map_id,
        adt,
        k,
        subtiles,
        links,
        stats,
    }))
}

/// Everything the bake of every sub-tile of one ADT shares.
struct BakeContext<'a> {
    /// The collision source.
    src: &'a dyn CollisionSource,
    /// The indoor source, present exactly when indoor bits are baked.
    indoor: Option<&'a dyn IndoorSource>,
    /// The bake settings.
    settings: &'a NavSettings,
    /// The caps.
    limits: &'a BakeLimits,
    /// The library configuration.
    config: BakeConfig,
    /// A layout with a flat vertical range, used to get the bordered box of a tile.
    flat_layout: GridLayout,
}

/// One baked sub-tile with the links it holds.
struct BakedSubtile {
    /// The sub-tile blob.
    blob: SubtileBlob,
    /// The links the library kept in the sub-tile.
    links: Vec<BakedLink>,
}

/// `value` as `f32`, rounded to the nearest.
fn narrow(value: f64) -> f32 {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "values are small frame coordinates"
    )]
    let narrowed = value as f32;
    narrowed
}

/// The library configuration for `settings`: cell units for the Recast part, yards for the agent and detail values.
///
/// # Errors
/// `NavError::Library` when a count of the settings does not fit the library.
fn library_config(settings: &NavSettings, limits: &BakeLimits) -> Result<BakeConfig, NavError> {
    let cell_size = narrow(settings.cell_size_yd());
    let cell_height = settings.cell_height_yd;
    let cells_per_subtile = settings.cells_per_adt / u16::from(settings.subtiles_per_adt);
    let mut config = BakeConfig::default();
    config.recast.tile_size = i32::from(cells_per_subtile);
    config.recast.cs = cell_size;
    config.recast.ch = cell_height;
    config.recast.walkable_slope_angle = settings.max_slope_deg;
    config.recast.walkable_height = i32::from(settings.agent_height_cells);
    config.recast.walkable_climb = i32::from(settings.climb_cells);
    config.recast.walkable_radius = i32::from(settings.agent_radius_cells);
    config.recast.max_edge_len = i32::from(settings.max_edge_len_cells);
    config.recast.max_simplification_error = settings.max_simplification_error;
    config.recast.min_region_area = i32::try_from(settings.min_region_area_cells)
        .map_err(|_| library_error("config", "min_region_area_cells above i32"))?;
    config.recast.merge_region_area = i32::try_from(settings.merge_region_area_cells)
        .map_err(|_| library_error("config", "merge_region_area_cells above i32"))?;
    config.recast.max_verts_per_poly = i32::from(settings.max_verts_per_poly);
    config.recast.detail_sample_dist = settings.detail_sample_dist_cells * cell_size;
    config.recast.detail_sample_max_error = settings.detail_sample_max_error_yd;
    config.walkable_height = f32::from(settings.agent_height_cells) * cell_height;
    config.walkable_radius = f32::from(settings.agent_radius_cells) * cell_size;
    config.walkable_climb = f32::from(settings.climb_cells) * cell_height;
    config.tile_limits.max_bytes = limits.max_library_bytes;
    Ok(config)
}

/// A `NavError::Library` for `op` with a fixed message.
fn library_error(op: &'static str, detail: &str) -> NavError {
    NavError::Library {
        op,
        detail: detail.to_string(),
    }
}

/// The layout of the whole map grid, `64 * k` tiles per axis, with the heightfield range `[bottom, top]`.
///
/// # Errors
/// `NavError::Library` when the library rejects the layout or its border is not `agent_radius_cells + 3`.
fn column_layout(
    settings: &NavSettings,
    config: &BakeConfig,
    bottom: f32,
    top: f32,
) -> Result<GridLayout, NavError> {
    let origin_xz = narrow(-HALF_MAP_YD);
    let tiles = 64 * i32::from(settings.subtiles_per_adt);
    let layout = GridLayout::new([origin_xz, bottom, origin_xz], top, tiles, tiles, config)
        .map_err(|error| library_error_from("layout", &error))?;
    let expected_border = i32::from(settings.agent_radius_cells) + 3;
    if layout.halo_cells != expected_border {
        return Err(library_error(
            "layout",
            "border differs from agent_radius_cells + 3",
        ));
    }
    Ok(layout)
}

/// A `NavError::Library` for `op` with the text of a library error.
fn library_error_from(op: &'static str, error: &LibraryError) -> NavError {
    NavError::Library {
        op,
        detail: error.to_string(),
    }
}

/// The bordered box of a tile in frame F.
fn bordered_box(layout: &GridLayout, key: TileKey) -> BakeBox {
    let (bmin, bmax) = layout.tile_bounds(key);
    let low = from_recast(bmin);
    let high = from_recast(bmax);
    BakeBox {
        min_x: f64::from(low.x),
        min_y: f64::from(low.y),
        max_x: f64::from(high.x),
        max_y: f64::from(high.y),
    }
}

/// Bakes one sub-tile; `None` when it is empty.
///
/// # Errors
/// See [`bake_adt`].
fn bake_subtile(
    context: &BakeContext<'_>,
    key: SubtileKey,
) -> Result<Option<BakedSubtile>, NavError> {
    let started = Instant::now();
    let k = context.settings.subtiles_per_adt;
    let (tx, tz) = key.detour_tile(k)?;
    let tile_key = TileKey { x: tx, z: tz };
    let bordered = bordered_box(&context.flat_layout, tile_key);
    let core = key.bounds(k)?;
    let mut links = Vec::new();
    context.src.links(&core, &mut links)?;
    check_links(&links, &core, (tx, tz), k)?;
    let Some((low, high)) = context.src.z_range(&bordered)? else {
        return Ok(None);
    };
    let (layout, sub_config, cell_height_yd, climb_cells) =
        sub_tile_layout(context, key, low, high)?;

    let cap = context.limits.max_library_bytes;
    let mut triangles = TriangleOut::new(*context.settings, key, bordered, cap);
    context.src.triangles(&bordered, &mut triangles)?;
    let mut paints = PaintOut::new(key, bordered, cap);
    context.src.paints(&bordered, &mut paints)?;

    let replay = Replay {
        triangles: &triangles,
        paints: &paints,
        links: &links,
    };
    let Some(bytes) = run_job(key, tile_key, &layout, &sub_config, &replay)? else {
        return Ok(None);
    };
    let mut baked = read_tile(
        context,
        key,
        bytes.data,
        bytes.triangulation,
        cell_height_yd,
        climb_cells,
    )?;
    baked.blob.stats.degenerate_dropped = triangles.degenerate_dropped();
    baked.blob.stats.bake_ms = elapsed_ms(started);
    Ok(Some(baked))
}

/// Milliseconds since `started`, saturating.
fn elapsed_ms(started: Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}

/// Vertical bounds and cell count check for one sub-tile column at height step `cell_height`.
fn column_bounds(
    low: f32,
    high: f32,
    cell_height: f64,
    climb_cells: u16,
    agent_height_cells: u16,
) -> (f64, f64, bool) {
    let climb = f64::from(climb_cells) * cell_height;
    let agent_height = f64::from(agent_height_cells) * cell_height;
    let bottom = (f64::from(low) / cell_height).floor() * cell_height - climb;
    let top = f64::from(high) + agent_height + cell_height;
    let span_yd = top - bottom;
    let allowed_cells = f64::from(HEIGHT_GRID_CELLS - u32::from(agent_height_cells) - 1);
    let fits = span_yd / cell_height <= allowed_cells;
    (bottom, top, fits)
}

/// The layout and effective cell height of one sub-tile: the vertical range of the sources, in whole cells from
/// `z = 0`.
///
/// Uses `settings.cell_height_yd` whenever the column fits the 13-bit height grid. When a sub-tile exceeds that
/// limit, increases only this sub-tile's `ch` in 25% steps (up to `min(2 * base_ch, climb_yd / 2)`) while keeping
/// `settings_hash` and all normal sub-tiles unchanged.
///
/// # Errors
/// `NavError::Input` for a non-finite range, `NavError::VerticalSpan` when the column does not fit even at the
/// largest allowed adaptive cell height.
fn sub_tile_layout(
    context: &BakeContext<'_>,
    key: SubtileKey,
    low: f32,
    high: f32,
) -> Result<(GridLayout, BakeConfig, f32, u16), NavError> {
    let heights_ok = low.is_finite() && high.is_finite() && low <= high;
    if !heights_ok {
        return Err(NavError::Input(
            "z_range must be finite with low <= high".to_string(),
        ));
    }
    let settings = context.settings;
    let base_ch = f64::from(settings.cell_height_yd);
    let (base_bottom, base_top, base_fits) = column_bounds(
        low,
        high,
        base_ch,
        settings.climb_cells,
        settings.agent_height_cells,
    );
    if base_fits {
        let layout = column_layout(
            settings,
            &context.config,
            narrow(base_bottom),
            narrow(base_top),
        )?;
        return Ok((
            layout,
            context.config,
            settings.cell_height_yd,
            settings.climb_cells,
        ));
    }

    let target_climb = f64::from(settings.climb_cells) * base_ch;
    let target_agent_h = f64::from(settings.agent_height_cells) * base_ch;
    let has_band = settings.steep_from_deg < settings.max_slope_deg;
    let min_slope_climb =
        2.0 * settings.cell_size_yd() * f64::from(settings.max_slope_deg).to_radians().tan();
    let max_ch = (target_climb / 2.0).max(base_ch).min(base_ch * 2.0);
    for step in 1..=MAX_ADAPTIVE_CH_STEPS {
        let candidate_ch = base_ch * (1.0 + ADAPTIVE_CH_STEP_FRAC * f64::from(step));
        if candidate_ch > max_ch + 1e-9 {
            break;
        }
        let ch_f32 = narrow(candidate_ch);
        let ch_exact = f64::from(ch_f32);
        let rounded_climb = (target_climb / ch_exact).round().max(1.0);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "target_climb / ch is bounded above by settings.climb_cells"
        )]
        let mut climb_cells = rounded_climb as u16;
        if has_band && f64::from(climb_cells) * ch_exact < min_slope_climb {
            climb_cells = climb_cells.saturating_add(1);
        }
        let rounded_agent_h = (target_agent_h / ch_exact).round().max(1.0);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "target_agent_h / ch is bounded above by settings.agent_height_cells"
        )]
        let agent_height_cells = rounded_agent_h as u16;
        let (bottom, top, fits) =
            column_bounds(low, high, ch_exact, climb_cells, agent_height_cells);
        if fits {
            let mut sub_config = context.config;
            sub_config.recast.ch = ch_f32;
            sub_config.recast.walkable_height = i32::from(agent_height_cells);
            sub_config.recast.walkable_climb = i32::from(climb_cells);
            sub_config.walkable_height = f32::from(agent_height_cells) * ch_f32;
            sub_config.walkable_climb = f32::from(climb_cells) * ch_f32;
            let layout = column_layout(settings, &sub_config, narrow(bottom), narrow(top))?;
            return Ok((layout, sub_config, ch_f32, climb_cells));
        }
    }

    Err(NavError::VerticalSpan {
        sub: key,
        span_yd: narrow(base_top - base_bottom),
    })
}

/// Checks the links a source returned for the sub-tile at Detour tile `tile`.
///
/// # Errors
/// `NavError::Input` for a link with a non-finite value, a negative radius or an end `a` outside `core`;
/// `NavError::LinkOutOfReach` when end `b` is not in the same or an 8-adjacent sub-tile.
fn check_links(
    links: &[OffMeshLink],
    core: &BakeBox,
    tile: (i32, i32),
    k: u8,
) -> Result<(), NavError> {
    let width = crate::frame::TILE_YD / f64::from(k);
    let tiles = 64 * i32::from(k);
    for link in links {
        let values = [
            link.a.x,
            link.a.y,
            link.a.z,
            link.b.x,
            link.b.y,
            link.b.z,
            link.radius_yd,
        ];
        let is_valid = values.iter().all(|v| v.is_finite()) && link.radius_yd >= 0.0;
        if !is_valid {
            return Err(NavError::Input(
                "link values must be finite with a radius of 0 or more".to_string(),
            ));
        }
        let (ax, ay) = (f64::from(link.a.x), f64::from(link.a.y));
        let is_inside = ax >= core.min_x && ax < core.max_x && ay >= core.min_y && ay < core.max_y;
        if !is_inside {
            return Err(NavError::Input(
                "link end a lies outside the core box".to_string(),
            ));
        }
        let end_column = tile_index(f64::from(link.b.y), width, tiles);
        let end_row = tile_index(f64::from(link.b.x), width, tiles);
        let is_adjacent = match (end_column, end_row) {
            (Some(column), Some(row)) => (column - tile.0).abs() <= 1 && (row - tile.1).abs() <= 1,
            _ => false,
        };
        if !is_adjacent {
            return Err(NavError::LinkOutOfReach {
                link_id: link.link_id,
            });
        }
    }
    Ok(())
}

/// Index of the tile of width `width` that holds `v`, counted from the south-east corner of the map; `None` outside
/// the `tiles` tiles of the grid.
fn tile_index(v: f64, width: f64, tiles: i32) -> Option<i32> {
    let index = ((v + HALF_MAP_YD) / width).floor();
    let is_inside = index >= 0.0 && index < f64::from(tiles);
    if !is_inside {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "index is within 0..tiles, checked above"
    )]
    let narrowed = index as i32;
    Some(narrowed)
}

/// Replays the buffered items of one sub-tile into the library sinks.
struct Replay<'a> {
    /// The triangles of the bordered box.
    triangles: &'a TriangleOut,
    /// The paints of the bordered box.
    paints: &'a PaintOut,
    /// The links of the core box.
    links: &'a [OffMeshLink],
}

impl GeometrySource for Replay<'_> {
    fn triangles(
        &self,
        _bmin: [f32; 3],
        _bmax: [f32; 3],
        out: &mut TriangleSink,
    ) -> Result<(), LibraryError> {
        for kept in self.triangles.kept() {
            let [a, b, c] = kept.corners.map(to_recast);
            out.push(kept.id, [a, b, c], Some(kept.area as u8))?;
        }
        Ok(())
    }

    fn volumes(
        &self,
        _bmin: [f32; 3],
        _bmax: [f32; 3],
        out: &mut VolumeSink,
    ) -> Result<(), LibraryError> {
        for kept in self.paints.kept() {
            let mut verts = Vec::with_capacity(kept.outline.len() * 3);
            for point in &kept.outline {
                verts.extend_from_slice(&[point.1, kept.z_min, point.0]);
            }
            out.push(kept.id, &verts, kept.z_min, kept.z_max, kept.area as u8)?;
        }
        Ok(())
    }

    fn off_mesh(
        &self,
        _bmin: [f32; 3],
        _bmax: [f32; 3],
        out: &mut OffMeshSink,
    ) -> Result<(), LibraryError> {
        for (index, link) in (0u64..).zip(self.links) {
            out.push(
                index,
                to_recast(link.a),
                to_recast(link.b),
                link.radius_yd,
                LINK_AREA.flag(),
                LINK_AREA as u8,
                link.bidirectional,
                link.link_id,
            )?;
        }
        Ok(())
    }
}

/// Runs the library bake job of one tile; `None` when the tile has no polygon.
///
/// # Errors
/// `NavError::MemoryCap`, `NavError::TileCap` or `NavError::Library`, see [`map_bake_error`].
fn run_job(
    sub: SubtileKey,
    tile_key: TileKey,
    layout: &GridLayout,
    config: &BakeConfig,
    replay: &Replay<'_>,
) -> Result<Option<TileData>, NavError> {
    let mut job = BakeJob::new(
        replay,
        config,
        layout,
        vec![tile_key],
        JobOptions::default(),
    )
    .map_err(|error| map_bake_error(sub, &error))?;
    let progress = job
        .step(&mut Budget::unlimited())
        .map_err(|error| map_bake_error(sub, &error))?;
    if progress != Progress::Done {
        return Err(library_error("bake", "the job did not finish"));
    }
    let Some(output) = job.next_ready() else {
        return Err(library_error("bake", "the job returned no tile"));
    };
    let TileOutput {
        data,
        triangulation,
        ..
    } = output;
    let Some(data) = data else {
        return Ok(None);
    };
    Ok(Some(TileData {
        data,
        triangulation: triangulation.failed_contours,
    }))
}

/// The DNAV bytes of a baked tile and the partial contours of its triangulation.
struct TileData {
    /// The Detour tile bytes.
    data: Vec<u8>,
    /// Contours the library triangulated in part.
    triangulation: usize,
}

/// Maps a library bake error: a charge over the byte limit is `MemoryCap`, a format limit is `TileCap`, anything else
/// is `Library`.
///
/// The library names no count for a format limit, so `count` is the first count over `limit`, the 16-bit index limit.
fn map_bake_error(sub: SubtileKey, error: &BakeError) -> NavError {
    match &error.error {
        LibraryError::LimitExceeded => NavError::MemoryCap { sub },
        LibraryError::FormatLimit(what) => NavError::TileCap {
            sub,
            what,
            count: CAP_LIMIT + 1,
            limit: CAP_LIMIT,
        },
        other => library_error_from("bake", other),
    }
}

/// Reads the baked bytes of a sub-tile back through the Detour parse: counts, caps, height range, statistics, links
/// and the indoor bits.
///
/// # Errors
/// `NavError::TileCap` when the polygons or vertices pass the limits; `NavError::Library` when the bytes do not
/// parse; the error of the indoor source.
fn read_tile(
    context: &BakeContext<'_>,
    key: SubtileKey,
    bytes: Vec<u8>,
    partial_contours: usize,
    cell_height_yd: f32,
    climb_cells: u16,
) -> Result<BakedSubtile, NavError> {
    let tile = parse_dnav(&bytes).map_err(|error| NavError::Library {
        op: "dnav",
        detail: error.to_string(),
    })?;
    check_caps(key, &tile.header, context.limits)?;
    let (z_min, z_max) = height_range(&tile);
    let mut polys_by_area = [0u32; 9];
    for poly in &tile.polys {
        let slot = polys_by_area
            .get_mut(usize::from(poly.area))
            .ok_or_else(|| library_error("dnav", "polygon area above 8"))?;
        *slot += 1;
    }
    let indoor = match context.indoor {
        Some(source) => Some(indoor_bits(&tile, source, cell_height_yd, climb_cells)?),
        None => None,
    };
    let polys = tile.header.poly_count;
    let verts = tile.header.vert_count;
    let stats = SubtileStats {
        verts,
        detail_tris: tile.header.detail_tri_count,
        polys_by_area,
        cap_ratio: cap_ratio(polys, verts),
        bake_ms: 0,
        degenerate_dropped: 0,
        partial_contours: u32::try_from(partial_contours).unwrap_or(u32::MAX),
    };
    let links = tile
        .off_mesh_cons
        .iter()
        .map(|connection| BakedLink {
            link_id: connection.user_id,
            sc: key.sc,
            sr: key.sr,
        })
        .collect();
    let blob = SubtileBlob {
        sc: key.sc,
        sr: key.sr,
        z_min,
        z_max,
        polys,
        dnav: bytes,
        indoor,
        stats,
    };
    Ok(BakedSubtile { blob, links })
}

/// `max(polys, verts)` over the 16-bit index limit.
fn cap_ratio(polys: u32, verts: u32) -> f32 {
    let largest = f64::from(polys.max(verts));
    narrow(largest / f64::from(CAP_LIMIT))
}

/// Checks the polygons and then the vertices of a tile against `limits`; nothing is cut.
///
/// # Errors
/// `NavError::TileCap` naming the sub-tile, what broke the cap, its count and the limit.
fn check_caps(sub: SubtileKey, header: &DnavHeader, limits: &BakeLimits) -> Result<(), NavError> {
    if header.poly_count > limits.max_polys {
        return Err(NavError::TileCap {
            sub,
            what: "polys",
            count: header.poly_count,
            limit: limits.max_polys,
        });
    }
    if header.vert_count > limits.max_verts {
        return Err(NavError::TileCap {
            sub,
            what: "verts",
            count: header.vert_count,
            limit: limits.max_verts,
        });
    }
    Ok(())
}

/// Lowest and highest height of the polygon and detail vertices of a tile, not bias-corrected.
fn height_range(tile: &DnavTile) -> (f32, f32) {
    let mut low = f32::INFINITY;
    let mut high = f32::NEG_INFINITY;
    for vertex in tile.verts.iter().chain(&tile.detail_verts) {
        low = low.min(vertex[1]);
        high = high.max(vertex[1]);
    }
    (low, high)
}

/// One indoor bit per polygon in library order, LSB first; an off-mesh polygon gets 0.
///
/// # Errors
/// `NavError::Library` for a ground polygon with an inconsistent detail mesh and no vertices; the error of the indoor
/// source.
fn indoor_bits(
    tile: &DnavTile,
    indoor: &dyn IndoorSource,
    cell_height_yd: f32,
    climb_cells: u16,
) -> Result<Vec<u8>, NavError> {
    let mut bits = vec![0u8; tile.polys.len().div_ceil(8)];
    let climb_yd = f32::from(climb_cells) * cell_height_yd;
    for (index, poly) in tile.polys.iter().enumerate() {
        let is_ground = poly.kind == 0;
        if !is_ground {
            continue;
        }
        let point = polygon_centre(tile, index, cell_height_yd)?;
        if indoor.is_indoor(point, climb_yd)? {
            bits[index / 8] |= 1 << (index % 8);
        }
    }
    Ok(bits)
}

/// The area-weighted centroid of the detail triangles of polygon `index`, with the bias taken off the height.
///
/// A polygon whose detail triangles have no area gets the mean of their corners. When the navigation library emits
/// zero detail triangles for a sliver polygon (`tri_count == 0`), falls back to the mean of the polygon's own
/// vertices so indoor classification stays well-defined.
///
/// # Errors
/// `NavError::Library` when the polygon has no detail mesh, no own vertices, or any vertex/detail index points
/// outside the tile.
pub(crate) fn polygon_centre(
    tile: &DnavTile,
    index: usize,
    bias_yd: f32,
) -> Result<WorldPoint, NavError> {
    let broken = || library_error("dnav", "detail mesh of a polygon is inconsistent");
    let poly = tile.polys.get(index).ok_or_else(broken)?;
    let detail = tile.detail_meshes.get(index).ok_or_else(broken)?;
    let first = usize::try_from(detail.tri_base).map_err(|_| broken())?;
    let count = usize::from(detail.tri_count);
    let end = first.checked_add(count).ok_or_else(broken)?;
    let triangles = tile.detail_tris.get(first..end).ok_or_else(broken)?;
    if triangles.is_empty() {
        let own = usize::from(poly.vert_count);
        if own == 0 {
            return Err(broken());
        }
        let mut sum = [0.0f64; 3];
        for slot in 0..own {
            let vertex = usize::from(*poly.verts.get(slot).ok_or_else(broken)?);
            let coords = tile.verts.get(vertex).copied().ok_or_else(broken)?;
            for axis in 0..3 {
                sum[axis] += f64::from(coords[axis]);
            }
        }
        let divisor = f64::from(poly.vert_count);
        let centre = [
            narrow(sum[0] / divisor),
            narrow(sum[1] / divisor) - bias_yd,
            narrow(sum[2] / divisor),
        ];
        return Ok(from_recast(centre));
    }
    let corner = |slot: u8| -> Result<[f32; 3], NavError> {
        let slot = usize::from(slot);
        let own = usize::from(poly.vert_count);
        if slot < own {
            let vertex = usize::from(*poly.verts.get(slot).ok_or_else(broken)?);
            return tile.verts.get(vertex).copied().ok_or_else(broken);
        }
        let base = usize::try_from(detail.vert_base).map_err(|_| broken())?;
        tile.detail_verts
            .get(base + slot - own)
            .copied()
            .ok_or_else(broken)
    };

    let mut weight_sum = 0.0f64;
    let mut weighted = [0.0f64; 3];
    let mut plain = [0.0f64; 3];
    let mut corner_count = 0.0f64;
    for triangle in triangles {
        let corners = [
            corner(triangle[0])?,
            corner(triangle[1])?,
            corner(triangle[2])?,
        ];
        let centroid: [f64; 3] = std::array::from_fn(|axis| {
            corners.iter().map(|c| f64::from(c[axis])).sum::<f64>() / 3.0
        });
        let weight = horizontal_area(&corners);
        for axis in 0..3 {
            weighted[axis] += weight * centroid[axis];
            plain[axis] += centroid[axis];
        }
        weight_sum += weight;
        corner_count += 1.0;
    }
    let sum = if weight_sum > 0.0 { weighted } else { plain };
    let divisor = if weight_sum > 0.0 {
        weight_sum
    } else {
        corner_count
    };
    if divisor <= 0.0 {
        return Err(broken());
    }
    let centre = [
        narrow(sum[0] / divisor),
        narrow(sum[1] / divisor) - bias_yd,
        narrow(sum[2] / divisor),
    ];
    Ok(from_recast(centre))
}

/// Area of the triangle in the horizontal plane of the library frame (`x`, `z`), in square yards.
fn horizontal_area(corners: &[[f32; 3]; 3]) -> f64 {
    let u = (
        f64::from(corners[1][0] - corners[0][0]),
        f64::from(corners[1][2] - corners[0][2]),
    );
    let v = (
        f64::from(corners[2][0] - corners[0][0]),
        f64::from(corners[2][2] - corners[0][2]),
    );
    0.5 * (u.0 * v.1 - u.1 * v.0).abs()
}

/// The statistics of a whole ADT from its sub-tile blobs.
fn adt_stats(subtiles: &[SubtileBlob], started: Instant) -> AdtStats {
    let mut stats = AdtStats::default();
    for blob in subtiles {
        stats.polys += blob.polys;
        for (total, count) in stats.polys_by_area.iter_mut().zip(blob.stats.polys_by_area) {
            *total += count;
        }
        stats.max_cap_ratio = stats.max_cap_ratio.max(blob.stats.cap_ratio);
    }
    stats.bake_ms = elapsed_ms(started);
    stats
}
