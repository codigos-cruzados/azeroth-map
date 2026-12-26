//! The queries of the router over a [`NavWorld`]: column and 3D snaps, paths with corners at area, link and indoor
//! changes, the escape test, height lookups and the heights along a corridor.
//!
//! A [`NavQuery`] borrows the world, so it cannot outlive a [`NavWorld::commit`] or [`NavWorld::unload`]: those take
//! `&mut self`. Every search runs through a private filter that applies a [`CostProfile`] and an optional
//! [`RegionRule`]. Heights that leave this module are bias-corrected: the navmesh height minus
//! [`crate::NavSettings::surface_bias_yd`].

use std::collections::HashSet;

use navmesh_rs::detour::{
    MeshTile, NavMeshQuery, POLYTYPE_OFFMESH_CONNECTION, Poly, PolyRef, QueryFilter,
    STRAIGHTPATH_ALL_CROSSINGS, STRAIGHTPATH_AREA_CROSSINGS, Status, StraightPathPoint, TileKey,
};

use crate::area::SurfaceArea;
use crate::cost::{CostProfile, RegionCost, RegionRule};
use crate::error::NavError;
use crate::frame::{AdtKey, BakeBox, SubtileKey, WorldPoint, from_recast, to_recast};
use crate::world::{NavWorld, library_error};

/// Most polygons a column snap keeps; a column over more sets [`SnapColumn::truncated`].
pub const SNAP_MAX_POLYS: usize = 256;

/// Largest node pool of a query, the limit of the library.
const MAX_QUERY_NODES: usize = 65_535;
/// Largest half extent of a column snap in yards.
const COLUMN_MAX_HALF_EXTENT_YD: f32 = 200.0;
/// Largest radius of an escape test in yards.
const ESCAPE_MAX_RADIUS_YD: f32 = 500.0;
/// Smallest sampling step along a corridor in yards.
const SAMPLE_STEP_MIN_YD: f32 = 0.25;
/// Largest sampling step along a corridor in yards.
const SAMPLE_STEP_MAX_YD: f32 = 100.0;
/// Most samples one call of `sample_heights` may produce.
const SAMPLE_MAX_COUNT: usize = 1_000_000;
/// Extra height on both ends of the height range of a column snap, in yards.
const COLUMN_HEIGHT_MARGIN_YD: f32 = 1.0;
/// How far a corridor polygon's surface may be from the straight line between two corners and still be taken for the
/// floor the path walks on when a sample height is read; a floor above or below is farther than this.
const STACKED_FLOOR_TOLERANCE_YD: f32 = 2.0;

/// An opaque polygon reference, valid only in the world that produced it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PolyHandle {
    /// Id of the world that produced the handle.
    pub(crate) world_id: u64,
    /// The polygon reference of the library.
    pub(crate) poly: PolyRef,
}

/// A point snapped onto the navmesh. `point.z` is bias-corrected (navmesh height minus `surface_bias_yd`).
#[derive(Clone, Debug)]
pub struct Snap {
    /// The snapped point in frame F.
    pub point: WorldPoint,
    /// Distance the point moved: the 3D distance for [`NavQuery::snap`], the horizontal distance for
    /// [`NavQuery::snap_xy`].
    pub moved_yd: f32,
    /// Area of the polygon.
    pub area: SurfaceArea,
    /// Whether the polygon is indoor; always false when the world bakes no indoor bits.
    pub indoor: bool,
    /// Island of the polygon in the world's islands table.
    pub island: u32,
    /// The polygon.
    pub poly: PolyHandle,
    /// The snapped point on the navmesh in the library frame, without the bias correction.
    pub(crate) on_mesh: [f32; 3],
}

/// The polygons found over one `(x, y)` column.
#[derive(Clone, Debug)]
pub struct SnapColumn {
    /// One entry per polygon found (the closest point of each), sorted by `moved_yd` ascending, then `z` descending.
    pub candidates: Vec<Snap>,
    /// True when the scan stopped at [`SNAP_MAX_POLYS`] polygons.
    pub truncated: bool,
    /// Known ADTs meeting the query box that are not resident; the router loads them and asks again.
    pub missing: Vec<AdtKey>,
}

impl SnapColumn {
    /// Groups the candidates into levels and keeps one snap per level.
    ///
    /// Candidates whose `z` lie within `band_yd` of a level's highest member join that level; each level keeps its
    /// member with the smallest `moved_yd`. Levels are returned highest first. A band that is negative or not a
    /// number counts as 0.
    #[must_use]
    pub fn levels(&self, band_yd: f32) -> Vec<Snap> {
        let band = band_yd.max(0.0);
        let mut ordered: Vec<&Snap> = self.candidates.iter().collect();
        ordered.sort_by(|a, b| b.point.z.total_cmp(&a.point.z));
        let mut levels: Vec<Snap> = Vec::new();
        let mut level_top = f32::NEG_INFINITY;
        for candidate in ordered {
            let joins_level = !levels.is_empty() && candidate.point.z >= level_top - band;
            if !joins_level {
                level_top = candidate.point.z;
                levels.push(candidate.clone());
                continue;
            }
            let is_closer = levels
                .last()
                .is_some_and(|kept| candidate.moved_yd < kept.moved_yd);
            if is_closer {
                let last = levels.len() - 1;
                levels[last] = candidate.clone();
            }
        }
        levels
    }
}

/// One straight-path corner: the area and indoor bit of the polygon entered here (for the last corner, those of the
/// last polygon), and the link entered, if any. `point.z` is bias-corrected.
#[derive(Clone, Debug, PartialEq)]
pub struct PathCorner {
    /// The corner in frame F.
    pub point: WorldPoint,
    /// Area of the polygon entered here.
    pub area: SurfaceArea,
    /// Whether the polygon entered here is indoor.
    pub indoor: bool,
    /// The id of the link entered here, `None` for a ground polygon.
    pub link_id: Option<u32>,
}

/// The polygon corridor of a path, for height sampling; valid only in its world.
#[derive(Clone, Debug)]
pub struct Corridor {
    /// Id of the world that produced the corridor.
    world_id: u64,
    /// The polygons from the start to the end of the path.
    polys: Vec<PolyRef>,
}

/// The answer of [`NavQuery::path`].
#[derive(Clone, Debug)]
pub enum PathOutcome {
    /// A path to the end. `cost` is in cost units (yards at the reference speed) and `length_yd` is the 3D length
    /// of the corner polyline.
    Complete {
        /// The corners from the start to the end.
        corners: Vec<PathCorner>,
        /// The polygons the corners lie in.
        corridor: Corridor,
        /// The cost of the polyline: every part of it inside one polygon is charged at the factors of that polygon,
        /// and a link at the link rule.
        cost: f32,
        /// The 3D length of the corner polyline in yards.
        length_yd: f32,
    },
    /// Known, non-resident ADTs faced the search frontier; sorted.
    NeedAdts(Vec<AdtKey>),
    /// No path: the pool ran out (`out_of_nodes`), or the ends are not connected for this profile. `corners` is the
    /// best partial path, for diagnostics.
    Incomplete {
        /// The corners of the best partial path.
        corners: Vec<PathCorner>,
        /// The polygons of the best partial path.
        corridor: Corridor,
        /// Whether the node pool ran out during the search.
        out_of_nodes: bool,
    },
}

/// The answer of [`NavQuery::component_escapes`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EscapeOutcome {
    /// The component around the point is larger than the circle, or holds a link.
    Escapes,
    /// The component around the point lies inside the circle and holds no link.
    Closed,
    /// Known, non-resident ADTs meet the circle; the router loads them and asks again.
    NeedAdts(Vec<AdtKey>),
}

/// One height along a path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeightSample {
    /// The sample in frame F, with a bias-corrected height.
    pub point: WorldPoint,
    /// True when no corridor polygon held the sample and the height is the straight-line interpolation of the two
    /// corners around it.
    pub interpolated: bool,
}

/// A query over one [`NavWorld`] (owns the library node pools; one thread).
pub struct NavQuery<'w> {
    /// The world the query reads.
    world: &'w NavWorld,
    /// The library query with its node pools.
    query: NavMeshQuery<'w>,
    /// The size of the node pool, which is also the corridor cap.
    max_nodes: usize,
}

impl NavWorld {
    /// A query bound to this world with a node pool of `max_nodes` (1 to 65,535).
    ///
    /// A query lives for one oracle call and never across a tile change; the borrow enforces it, because
    /// [`NavWorld::commit`] and [`NavWorld::unload`] take `&mut self`. Create one per call and again after a load
    /// round.
    ///
    /// # Errors
    /// `NavError::InvalidArgument` for `max_nodes` outside 1 to 65,535; `NavError::Library` when the library cannot
    /// allocate the pools.
    pub fn query(&self, max_nodes: usize) -> Result<NavQuery<'_>, NavError> {
        let is_in_range = (1..=MAX_QUERY_NODES).contains(&max_nodes);
        if !is_in_range {
            return Err(NavError::InvalidArgument("max_nodes must be in 1 to 65535"));
        }
        let query = NavMeshQuery::new(self.navmesh(), max_nodes)
            .map_err(|error| library_error("query", &error))?;
        Ok(NavQuery {
            world: self,
            query,
            max_nodes,
        })
    }
}

/// The polygon a reference names, with the sub-tile and polygon index that identify it in the world's tables.
struct Located<'a> {
    /// The tile of the polygon.
    tile: &'a MeshTile,
    /// The polygon.
    poly: &'a Poly,
    /// The sub-tile of the tile.
    sub: SubtileKey,
    /// Index of the polygon inside its tile.
    index: usize,
}

/// What a polygon says about the corner or snap that enters it.
struct PolyFacts {
    /// Area of the polygon.
    area: SurfaceArea,
    /// Whether the polygon is indoor.
    indoor: bool,
    /// The link of an off-mesh polygon.
    link_id: Option<u32>,
}

/// One vertex of a straight path with the corridor polygon it enters.
#[derive(Clone, Copy, Debug)]
struct Vertex {
    /// Position in the library frame, without the bias correction.
    pos: [f32; 3],
    /// Index in the corridor of the polygon entered (the last polygon for the end vertex).
    corridor_index: usize,
    /// Whether this is the end vertex of the path.
    is_end: bool,
}

/// The vertices of one path.
struct PathVertices {
    /// The corners: area changes, links, indoor changes, apexes, the start and the end.
    corners: Vec<Vertex>,
    /// The vertices at every portal crossing; empty when the cost is not wanted and no indoor change needs them.
    crossings: Vec<Vertex>,
}

impl Vertex {
    /// The key that orders vertices along the path: the corridor index, with the end vertex after every other.
    fn order(&self) -> usize {
        if self.is_end {
            usize::MAX
        } else {
            self.corridor_index
        }
    }
}

/// The sub-tile a tile of the world holds.
///
/// # Errors
/// `NavError::InvalidArgument` when the tile coordinates are outside the grid of the world.
fn subtile_of(world: &NavWorld, tile: &MeshTile) -> Result<SubtileKey, NavError> {
    let k = world.settings().subtiles_per_adt;
    SubtileKey::from_detour_tile(tile.header.x, tile.header.y, k)
}

/// Whether polygon `index` of `tile` is indoor; false when the world carries no indoor bits for the tile.
fn polygon_is_indoor(world: &NavWorld, tile: &MeshTile, index: usize) -> bool {
    if !world.settings().indoor_bits {
        return false;
    }
    let Ok(sub) = subtile_of(world, tile) else {
        return false;
    };
    let Some(bits) = world.indoor_bits(sub) else {
        return false;
    };
    bits.get(index / 8)
        .is_some_and(|byte| (byte >> (index % 8)) & 1 == 1)
}

/// The 3D distance of two points of the library frame.
fn distance(a: &[f32; 3], b: &[f32; 3]) -> f32 {
    let (dx, dy, dz) = (a[0] - b[0], a[1] - b[1], a[2] - b[2]);
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// The horizontal distance of two points of the library frame.
fn horizontal_distance(a: &[f32; 3], b: &[f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

/// The filter of every search: area exclusions, link times and the region rule of a profile.
struct NavFilter<'a> {
    /// The world, for the indoor bits and the links.
    world: &'a NavWorld,
    /// The traveller.
    cost: &'a CostProfile,
    /// The region rule, if any.
    region: Option<&'a dyn RegionRule>,
    /// The height bias of the world's settings.
    bias: f32,
}

impl<'a> NavFilter<'a> {
    /// The filter of a search in `world` for the traveller `cost`, with an optional region rule.
    fn new(world: &'a NavWorld, cost: &'a CostProfile, region: Option<&'a dyn RegionRule>) -> Self {
        Self {
            world,
            cost,
            region,
            bias: world.settings().surface_bias_yd(),
        }
    }

    /// What the region rule says about `poly`, evaluated at the mean of its vertices with the bias taken off the
    /// height. The mean of the vertices of a convex polygon lies inside it and costs constant time.
    fn region_cost(&self, tile: &MeshTile, poly: &Poly) -> RegionCost {
        let Some(rule) = self.region else {
            return RegionCost::Free;
        };
        let count = usize::from(poly.vert_count);
        if count == 0 {
            return RegionCost::Free;
        }
        let mut sum = [0.0f32; 3];
        for &vertex in &poly.verts[..count] {
            let at = usize::from(vertex) * 3;
            for (axis, total) in sum.iter_mut().enumerate() {
                *total += tile.verts.get(at + axis).copied().unwrap_or(0.0);
            }
        }
        // The vertex count is at most 6, so the conversion is exact.
        let divisor = f32::from(poly.vert_count);
        let mean = [sum[0] / divisor, sum[1] / divisor, sum[2] / divisor];
        let mut centroid = from_recast(mean);
        centroid.z -= self.bias;
        rule.rule(centroid)
    }

    /// The `user_id` of the link of an off-mesh polygon.
    fn link_id(&self, r: PolyRef) -> Option<u32> {
        let connection = self.world.navmesh().off_mesh_connection_by_ref(r)?;
        Some(connection.user_id)
    }
}

impl QueryFilter for NavFilter<'_> {
    fn pass_filter(&self, r: PolyRef, tile: &MeshTile, poly: &Poly) -> bool {
        let Ok(area) = SurfaceArea::from_id(poly.area()) else {
            return false;
        };
        if self.cost.is_excluded(area) {
            return false;
        }
        let is_link = poly.poly_type() == POLYTYPE_OFFMESH_CONNECTION;
        if is_link {
            let is_listed = self
                .link_id(r)
                .is_some_and(|link_id| self.cost.link_time_s(link_id).is_some());
            if !is_listed {
                return false;
            }
        }
        let region = self.region_cost(tile, poly);
        region != RegionCost::Blocked
    }

    fn cost(
        &self,
        pa: &[f32; 3],
        pb: &[f32; 3],
        _prev: Option<(PolyRef, &MeshTile, &Poly)>,
        cur: (PolyRef, &MeshTile, &Poly),
        _next: Option<(PolyRef, &MeshTile, &Poly)>,
    ) -> f32 {
        let (r, tile, poly) = cur;
        let length = distance(pa, pb);
        let is_link = poly.poly_type() == POLYTYPE_OFFMESH_CONNECTION;
        if is_link {
            let link_cost = self.cost.area_cost(SurfaceArea::Elevator).unwrap_or(1.0);
            let seconds = self
                .link_id(r)
                .and_then(|link_id| self.cost.link_time_s(link_id))
                .unwrap_or(0.0);
            let ride_cost = seconds * self.cost.ref_speed_yd_s();
            return (length * link_cost).max(ride_cost);
        }
        let area_cost = SurfaceArea::from_id(poly.area())
            .ok()
            .and_then(|area| self.cost.area_cost(area))
            .unwrap_or(1.0);
        let index = self.world.navmesh().decode_poly_id_poly(r);
        let is_indoor =
            usize::try_from(index).is_ok_and(|index| polygon_is_indoor(self.world, tile, index));
        let indoor_factor = if is_indoor {
            self.cost.indoor_factor()
        } else {
            1.0
        };
        let penalty = match self.region_cost(tile, poly) {
            RegionCost::Penalty(factor) => factor.get(),
            RegionCost::Free | RegionCost::Blocked => 1.0,
        };
        length * area_cost * indoor_factor * penalty
    }
}

/// Checks that `value` is finite, with `rule` as the error text.
///
/// # Errors
/// `NavError::InvalidArgument(rule)` when `value` is not finite.
fn require_finite(value: f32, rule: &'static str) -> Result<(), NavError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(NavError::InvalidArgument(rule))
    }
}

/// Checks that `value` lies in `(0, max]`, with `rule` as the error text.
///
/// # Errors
/// `NavError::InvalidArgument(rule)` for a value that is not finite, not above 0 or above `max`.
fn require_extent(value: f32, max: f32, rule: &'static str) -> Result<(), NavError> {
    let is_valid = value.is_finite() && value > 0.0 && value <= max;
    if is_valid {
        Ok(())
    } else {
        Err(NavError::InvalidArgument(rule))
    }
}

/// How many samples of spacing `step` fit strictly inside a segment of `length`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the quotient is finite and at least 0, and a corridor is far shorter than usize::MAX steps"
)]
fn inner_sample_count(length: f32, step: f32) -> usize {
    let quotient = (length / step).ceil() - 1.0;
    if quotient > 0.0 { quotient as usize } else { 0 }
}

impl NavQuery<'_> {
    /// Checks that a handle was made by this query's world.
    ///
    /// # Errors
    /// `NavError::ForeignHandle` for a handle of another world.
    fn check_world(&self, world_id: u64) -> Result<(), NavError> {
        if world_id == self.world.world_id() {
            Ok(())
        } else {
            Err(NavError::ForeignHandle)
        }
    }

    /// The polygon `r` names, with its sub-tile and index.
    ///
    /// # Errors
    /// `NavError::Library` when the polygon is not resident; `NavError::InvalidArgument` for a tile outside the grid.
    fn locate(&self, r: PolyRef) -> Result<Located<'_>, NavError> {
        let navmesh = self.world.navmesh();
        let (tile, poly) = navmesh
            .tile_and_poly_by_ref(r)
            .map_err(|error| library_error("tile_and_poly_by_ref", &error))?;
        let sub = subtile_of(self.world, tile)?;
        let index = usize::try_from(navmesh.decode_poly_id_poly(r))
            .map_err(|_| NavError::BadLayout("polygon index"))?;
        Ok(Located {
            tile,
            poly,
            sub,
            index,
        })
    }

    /// The area, indoor bit and link of polygon `r`.
    ///
    /// # Errors
    /// The errors of `locate`; `NavError::UnknownArea` for a polygon outside the area table.
    fn facts(&self, r: PolyRef) -> Result<PolyFacts, NavError> {
        let located = self.locate(r)?;
        let area = SurfaceArea::from_id(located.poly.area())?;
        let indoor = polygon_is_indoor(self.world, located.tile, located.index);
        let link_id = self
            .world
            .navmesh()
            .off_mesh_connection_by_ref(r)
            .map(|connection| connection.user_id);
        Ok(PolyFacts {
            area,
            indoor,
            link_id,
        })
    }

    /// The island of polygon `r` in the world's table.
    ///
    /// # Errors
    /// The errors of `locate`; `NavError::BadLayout("islands")` when the table does not cover the polygon.
    fn island_of(&self, r: PolyRef) -> Result<u32, NavError> {
        let located = self.locate(r)?;
        let index =
            u32::try_from(located.index).map_err(|_| NavError::BadLayout("polygon index"))?;
        self.world
            .islands()
            .island(located.sub, index)
            .ok_or(NavError::BadLayout("islands"))
    }

    /// Builds the snap of polygon `r` whose closest point to the query is `closest` (library frame).
    ///
    /// # Errors
    /// The errors of `facts` and `island_of`.
    fn make_snap(&self, r: PolyRef, closest: [f32; 3], moved_yd: f32) -> Result<Snap, NavError> {
        let facts = self.facts(r)?;
        let island = self.island_of(r)?;
        let mut point = from_recast(closest);
        point.z -= self.world.settings().surface_bias_yd();
        Ok(Snap {
            point,
            moved_yd,
            area: facts.area,
            indoor: facts.indoor,
            island,
            poly: PolyHandle {
                world_id: self.world.world_id(),
                poly: r,
            },
            on_mesh: closest,
        })
    }

    /// Every allowed polygon whose bounds meet the column over `(x, y)`.
    ///
    /// The box is centred on `(x, y)` with half extent `half_extent_yd` and spans the map's full height range plus
    /// 1 yd on both ends. Each polygon gives one candidate: the closest point of the polygon to the column, with the
    /// horizontal distance to it as `moved_yd`. At most [`SNAP_MAX_POLYS`] polygons are kept.
    ///
    /// # Arguments
    /// `x` and `y` are the column in frame F, `half_extent_yd` the half width of the box, `cost` the traveller and
    /// `region` an optional region rule.
    ///
    /// # Errors
    /// `NavError::InvalidArgument` for a non-finite input or a `half_extent_yd` outside `(0, 200]`;
    /// `NavError::Library` for a library failure; `NavError::BadLayout` when the islands table misses a polygon.
    pub fn snap_xy(
        &mut self,
        x: f32,
        y: f32,
        half_extent_yd: f32,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
    ) -> Result<SnapColumn, NavError> {
        require_finite(x, "x must be finite")?;
        require_finite(y, "y must be finite")?;
        require_extent(
            half_extent_yd,
            COLUMN_MAX_HALF_EXTENT_YD,
            "half_extent_yd must be in (0, 200]",
        )?;
        let (z_low, z_high) = self.world.height_range();
        let bias = self.world.settings().surface_bias_yd();
        let middle = f32::midpoint(z_low, z_high) + bias;
        let half_height = (z_high - z_low) / 2.0 + COLUMN_HEIGHT_MARGIN_YD;
        let centre = [y, middle, x];
        let half = [half_extent_yd, half_height, half_extent_yd];

        let filter = NavFilter::new(self.world, cost, region);
        let mut found: Vec<PolyRef> = Vec::new();
        let mut total = 0usize;
        self.query
            .query_polygons_with(&centre, &half, &filter, &mut |_, _, r| {
                total += 1;
                if found.len() < SNAP_MAX_POLYS {
                    found.push(r);
                }
            })
            .map_err(|error| library_error("query_polygons_with", &error))?;

        let mut candidates = Vec::with_capacity(found.len());
        for r in found {
            let (closest, _) = self
                .query
                .closest_point_on_poly(r, &centre)
                .map_err(|error| library_error("closest_point_on_poly", &error))?;
            let moved_yd = horizontal_distance(&closest, &centre);
            candidates.push(self.make_snap(r, closest, moved_yd)?);
        }
        candidates.sort_by(|a, b| {
            a.moved_yd
                .total_cmp(&b.moved_yd)
                .then_with(|| b.point.z.total_cmp(&a.point.z))
                .then_with(|| a.poly.poly.cmp(&b.poly.poly))
        });
        let bounds = BakeBox {
            min_x: f64::from(x - half_extent_yd),
            min_y: f64::from(y - half_extent_yd),
            max_x: f64::from(x + half_extent_yd),
            max_y: f64::from(y + half_extent_yd),
        };
        Ok(SnapColumn {
            candidates,
            truncated: total > SNAP_MAX_POLYS,
            missing: self.missing_in(&bounds),
        })
    }

    /// The known ADTs that meet `bounds` and are not resident, sorted.
    fn missing_in(&self, bounds: &BakeBox) -> Vec<AdtKey> {
        self.world
            .adts_in_box(bounds)
            .into_iter()
            .filter(|adt| !self.world.is_resident(*adt))
            .collect()
    }

    /// The nearest allowed polygon to a 3D point; `Ok(None)` when there is none in the box.
    ///
    /// # Arguments
    /// `p` is the point in frame F with a bias-corrected height, `half_extent_xy_yd` and `half_extent_z_yd` the half
    /// extents of the search box, `cost` the traveller and `region` an optional region rule.
    ///
    /// # Errors
    /// `NavError::InvalidArgument` for a non-finite input or a half extent that is not above 0;
    /// `NavError::Library` for a library failure; `NavError::BadLayout` when the islands table misses the polygon.
    pub fn snap(
        &mut self,
        p: WorldPoint,
        half_extent_xy_yd: f32,
        half_extent_z_yd: f32,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
    ) -> Result<Option<Snap>, NavError> {
        for value in [p.x, p.y, p.z] {
            require_finite(value, "point must be finite")?;
        }
        for extent in [half_extent_xy_yd, half_extent_z_yd] {
            require_extent(extent, f32::MAX, "half extents must be above 0")?;
        }
        let bias = self.world.settings().surface_bias_yd();
        let centre = to_recast(WorldPoint { z: p.z + bias, ..p });
        let half = [half_extent_xy_yd, half_extent_z_yd, half_extent_xy_yd];
        let filter = NavFilter::new(self.world, cost, region);
        let (r, closest, _) = self
            .query
            .find_nearest_poly(&centre, &half, &filter)
            .map_err(|error| library_error("find_nearest_poly", &error))?;
        if r == 0 {
            return Ok(None);
        }
        let moved_yd = distance(&closest, &centre);
        let snap = self.make_snap(r, closest, moved_yd)?;
        Ok(Some(snap))
    }

    /// The path from `from` to `to`.
    ///
    /// Snaps on different islands answer `Incomplete { out_of_nodes: false }` with the corner of `from` only,
    /// without a search. Otherwise the search runs with this query's pool and the straight path is cut at every area
    /// change, at every link and at every indoor change.
    ///
    /// # Arguments
    /// `from` and `to` are snaps of this world, `cost` the traveller and `region` an optional region rule.
    ///
    /// # Errors
    /// `NavError::ForeignHandle` for a snap of another world; `NavError::Library` for a library failure, including
    /// a snap whose tile is no longer resident.
    pub fn path(
        &mut self,
        from: &Snap,
        to: &Snap,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
    ) -> Result<PathOutcome, NavError> {
        Ok(self.path_with_exhaustion(from, to, cost, region)?.0)
    }

    /// Runs [`Self::path`] and also reports whether Detour set `Status::OUT_OF_NODES` — even when
    /// `PathOutcome::NeedAdts` is returned because `Status::UNLOADED_BORDER` was also set.
    ///
    /// # Errors
    /// Same errors as [`Self::path`].
    pub fn path_with_exhaustion(
        &mut self,
        from: &Snap,
        to: &Snap,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
    ) -> Result<(PathOutcome, bool), NavError> {
        self.check_world(from.poly.world_id)?;
        self.check_world(to.poly.world_id)?;
        if from.island != to.island {
            let corner = PathCorner {
                point: from.point,
                area: from.area,
                indoor: from.indoor,
                link_id: None,
            };
            return Ok((
                PathOutcome::Incomplete {
                    corners: vec![corner],
                    corridor: Corridor {
                        world_id: from.poly.world_id,
                        polys: vec![from.poly.poly],
                    },
                    out_of_nodes: false,
                },
                false,
            ));
        }

        let world = self.world;
        let filter = NavFilter::new(world, cost, region);
        let mut polys: Vec<PolyRef> = Vec::new();
        let (status, frontier) = self
            .query
            .find_path_report(
                from.poly.poly,
                to.poly.poly,
                &from.on_mesh,
                &to.on_mesh,
                &filter,
                &mut polys,
                self.max_nodes,
            )
            .map_err(|error| library_error("find_path_report", &error))?;
        let is_partial = status.has_detail(Status::PARTIAL_RESULT);
        let out_of_nodes = status.has_detail(Status::OUT_OF_NODES);
        // A path that reached its end is answered as found even when the frontier touches an unloaded ADT: only a
        // partial search can still improve once the ADT is loaded.
        let faces_unloaded = status.has_detail(Status::UNLOADED_BORDER) && !frontier.is_empty();
        if is_partial && faces_unloaded {
            return Ok((
                PathOutcome::NeedAdts(self.frontier_adts(&frontier)?),
                out_of_nodes,
            ));
        }

        let vertices = self.vertices(&from.on_mesh, &to.on_mesh, &polys, !is_partial)?;
        let corners = self.corners(&vertices.corners, &polys)?;
        let corridor = Corridor {
            world_id: from.poly.world_id,
            polys,
        };
        if is_partial {
            return Ok((
                PathOutcome::Incomplete {
                    corners,
                    corridor,
                    out_of_nodes,
                },
                out_of_nodes,
            ));
        }
        let cost = self.polyline_cost(&filter, &vertices.crossings, &corridor.polys)?;
        let length_yd = vertices
            .corners
            .windows(2)
            .map(|pair| distance(&pair[0].pos, &pair[1].pos))
            .sum();
        Ok((
            PathOutcome::Complete {
                corners,
                corridor,
                cost,
                length_yd,
            },
            false,
        ))
    }

    /// The ADTs of the tile columns on a search frontier, sorted and without repeats.
    ///
    /// # Errors
    /// `NavError::InvalidArgument` for a column outside the grid of the world.
    fn frontier_adts(&self, frontier: &[TileKey]) -> Result<Vec<AdtKey>, NavError> {
        let k = self.world.settings().subtiles_per_adt;
        let mut adts = Vec::with_capacity(frontier.len());
        for key in frontier {
            adts.push(SubtileKey::from_detour_tile(key.x, key.y, k)?.adt);
        }
        adts.sort_unstable();
        adts.dedup();
        Ok(adts)
    }

    /// The straight path through `corridor` with the library option `options`.
    ///
    /// # Errors
    /// `NavError::Library` for a library failure or a buffer that is too small.
    fn straight_path(
        &self,
        start: &[f32; 3],
        end: &[f32; 3],
        corridor: &[PolyRef],
        options: i32,
    ) -> Result<Vec<StraightPathPoint>, NavError> {
        let cap = 4 * corridor.len() + 2;
        let mut points = Vec::new();
        let status = self
            .query
            .find_straight_path(start, end, corridor, &mut points, cap, options)
            .map_err(|error| library_error("find_straight_path", &error))?;
        if status.has_detail(Status::BUFFER_TOO_SMALL) {
            return Err(NavError::Library {
                op: "find_straight_path",
                detail: "corner buffer too small".to_string(),
            });
        }
        Ok(points)
    }

    /// The corner vertices of the path through `corridor` (the area crossings of the library, plus the indoor
    /// changes when the corridor holds one) and, when asked for, the vertices at every portal crossing, which lie on
    /// the same polyline and charge each polygon its own factors.
    ///
    /// # Errors
    /// The errors of `straight_path`, `locate_vertices` and `corridor_indoor`.
    fn vertices(
        &self,
        start: &[f32; 3],
        end: &[f32; 3],
        corridor: &[PolyRef],
        wants_crossings: bool,
    ) -> Result<PathVertices, NavError> {
        // A complete path always takes the second pass: its cost is summed over the portal crossings.
        let by_area = self.straight_path(start, end, corridor, STRAIGHTPATH_AREA_CROSSINGS)?;
        let corners = self.ensure_offmesh_vertices(
            locate_vertices(&by_area, corridor)?,
            corridor,
            start,
            end,
        );
        let indoor = self.corridor_indoor(corridor)?;
        let has_change = indoor.windows(2).any(|pair| pair[0] != pair[1]);
        if !(wants_crossings || has_change) {
            return Ok(PathVertices {
                corners,
                crossings: Vec::new(),
            });
        }
        let every = self.straight_path(start, end, corridor, STRAIGHTPATH_ALL_CROSSINGS)?;
        let crossings =
            self.ensure_offmesh_vertices(locate_vertices(&every, corridor)?, corridor, start, end);
        let corners = if has_change {
            insert_indoor_changes(corners, &crossings, &indoor)
        } else {
            corners
        };
        Ok(PathVertices { corners, crossings })
    }

    /// Ensures every off-mesh connection polygon in `corridor` appears in `vertices` with both its
    /// entry vertex (referencing the link polygon so `link_id` and link cost are preserved) and, when
    /// another polygon follows, an exit vertex entering that polygon.
    ///
    /// Detour's `find_straight_path` skips the first portal when `start` sits within `0.001` yd of
    /// the link endpoint and overwrites coincident vertices in `append_vertex`, which otherwise drops
    /// `link_id` and treats vertical lifts as ground/steep walks.
    fn ensure_offmesh_vertices(
        &self,
        mut vertices: Vec<Vertex>,
        corridor: &[PolyRef],
        start: &[f32; 3],
        end: &[f32; 3],
    ) -> Vec<Vertex> {
        const EXIT_MATCH_YD: f32 = 0.05;
        const START_COLLAPSE_YD: f32 = 0.002;
        let navmesh = self.world.navmesh();

        for (k, &r) in corridor.iter().enumerate() {
            let Some(connection) = navmesh.off_mesh_connection_by_ref(r) else {
                continue;
            };
            let end_a = [connection.pos[0], connection.pos[1], connection.pos[2]];
            let end_b = [connection.pos[3], connection.pos[4], connection.pos[5]];
            let prev_pos = vertices
                .iter()
                .rev()
                .find(|v| v.order() < k)
                .map_or(*start, |v| v.pos);
            let next_pos = vertices
                .iter()
                .find(|v| v.order() > k)
                .map_or(*end, |v| v.pos);
            let a_then_b = distance(&prev_pos, &end_a) + distance(&end_b, &next_pos);
            let b_then_a = distance(&prev_pos, &end_b) + distance(&end_a, &next_pos);
            let (entry_pos, exit_pos) = if a_then_b <= b_then_a {
                (end_a, end_b)
            } else {
                (end_b, end_a)
            };

            let (was_entry_missing, entry_idx) = if let Some(idx) = vertices
                .iter()
                .position(|v| v.corridor_index == k && !v.is_end)
            {
                (false, idx)
            } else {
                let ins = vertices
                    .iter()
                    .position(|v| v.order() > k)
                    .unwrap_or(vertices.len());
                let replaces_start = ins == 1
                    && k > 0
                    && vertices[0].corridor_index == k - 1
                    && !vertices[0].is_end
                    && distance(&vertices[0].pos, &entry_pos) <= START_COLLAPSE_YD;
                let idx = if replaces_start {
                    vertices[0].corridor_index = k;
                    0
                } else {
                    vertices.insert(
                        ins,
                        Vertex {
                            pos: entry_pos,
                            corridor_index: k,
                            is_end: false,
                        },
                    );
                    ins
                };
                (true, idx)
            };

            if k + 1 < corridor.len() {
                let next_v = vertices.get(entry_idx + 1);
                let skipped_exit = next_v.is_some_and(|v| !v.is_end && v.corridor_index > k + 1);
                let exit_present =
                    next_v.is_some_and(|v| distance(&v.pos, &exit_pos) <= EXIT_MATCH_YD);
                if (was_entry_missing || skipped_exit) && !exit_present {
                    vertices.insert(
                        entry_idx + 1,
                        Vertex {
                            pos: exit_pos,
                            corridor_index: k + 1,
                            is_end: false,
                        },
                    );
                }
            }
        }
        vertices
    }

    /// The indoor bit of every polygon of `corridor`; empty when the world bakes no indoor bits.
    ///
    /// # Errors
    /// The errors of `locate`.
    fn corridor_indoor(&self, corridor: &[PolyRef]) -> Result<Vec<bool>, NavError> {
        if !self.world.settings().indoor_bits {
            return Ok(Vec::new());
        }
        let mut flags = Vec::with_capacity(corridor.len());
        for &r in corridor {
            let located = self.locate(r)?;
            flags.push(polygon_is_indoor(self.world, located.tile, located.index));
        }
        Ok(flags)
    }

    /// The corners of `vertices`, each with the facts of the polygon it enters.
    ///
    /// # Errors
    /// The errors of `facts`.
    fn corners(
        &self,
        vertices: &[Vertex],
        corridor: &[PolyRef],
    ) -> Result<Vec<PathCorner>, NavError> {
        let bias = self.world.settings().surface_bias_yd();
        let mut corners = Vec::with_capacity(vertices.len());
        for vertex in vertices {
            let facts = self.facts(corridor[vertex.corridor_index])?;
            let mut point = from_recast(vertex.pos);
            point.z -= bias;
            corners.push(PathCorner {
                point,
                area: facts.area,
                indoor: facts.indoor,
                link_id: facts.link_id,
            });
        }
        Ok(corners)
    }

    /// The cost of the polyline through `vertices`, the vertices of every portal crossing: each segment lies in one
    /// polygon, the one entered at its start vertex, and the filter charges it.
    ///
    /// # Errors
    /// `NavError::Library` when a polygon of the corridor is no longer resident.
    fn polyline_cost(
        &self,
        filter: &NavFilter<'_>,
        vertices: &[Vertex],
        corridor: &[PolyRef],
    ) -> Result<f32, NavError> {
        let mut total = 0.0f32;
        for pair in vertices.windows(2) {
            let r = corridor[pair[0].corridor_index];
            let (tile, poly) = self
                .world
                .navmesh()
                .tile_and_poly_by_ref(r)
                .map_err(|error| library_error("tile_and_poly_by_ref", &error))?;
            total += filter.cost(&pair[0].pos, &pair[1].pos, None, (r, tile, poly), None);
        }
        Ok(total)
    }

    /// Whether the connected set of polygons around `from` leaves the circle of radius `radius_yd`.
    ///
    /// The search is `findPolysAroundCircle` with the filter and at most `max_visited` polygons. `Escapes` when the
    /// cap is reached, when the node pool runs out, when a reached polygon has a vertex at a horizontal distance of
    /// `radius_yd` or more from `from`, or when a reached polygon is an off-mesh link. `NeedAdts` when a known
    /// non-resident ADT meets the box of the circle; that check runs first. `Closed` otherwise.
    ///
    /// # Errors
    /// `NavError::InvalidArgument` for a `radius_yd` outside `(0, 500]` or a `max_visited` of 0;
    /// `NavError::ForeignHandle` for a snap of another world; `NavError::Library` for a library failure.
    pub fn component_escapes(
        &mut self,
        from: &Snap,
        radius_yd: f32,
        max_visited: usize,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
    ) -> Result<EscapeOutcome, NavError> {
        require_extent(
            radius_yd,
            ESCAPE_MAX_RADIUS_YD,
            "radius_yd must be in (0, 500]",
        )?;
        if max_visited == 0 {
            return Err(NavError::InvalidArgument("max_visited must be above 0"));
        }
        self.check_world(from.poly.world_id)?;
        let bounds = BakeBox {
            min_x: f64::from(from.point.x - radius_yd),
            min_y: f64::from(from.point.y - radius_yd),
            max_x: f64::from(from.point.x + radius_yd),
            max_y: f64::from(from.point.y + radius_yd),
        };
        let missing = self.missing_in(&bounds);
        if !missing.is_empty() {
            return Ok(EscapeOutcome::NeedAdts(missing));
        }

        let filter = NavFilter::new(self.world, cost, region);
        let mut visited: Vec<(PolyRef, PolyRef, f32)> = Vec::new();
        let status = self
            .query
            .find_polys_around_circle(
                from.poly.poly,
                &from.on_mesh,
                radius_yd,
                &filter,
                &mut visited,
                max_visited,
            )
            .map_err(|error| library_error("find_polys_around_circle", &error))?;
        let is_cut_short =
            status.has_detail(Status::BUFFER_TOO_SMALL) || status.has_detail(Status::OUT_OF_NODES);
        if is_cut_short {
            return Ok(EscapeOutcome::Escapes);
        }
        for &(r, _, _) in &visited {
            let located = self.locate(r)?;
            let is_link = located.poly.poly_type() == POLYTYPE_OFFMESH_CONNECTION;
            let leaves_circle =
                polygon_reaches(located.tile, located.poly, &from.on_mesh, radius_yd);
            if is_link || leaves_circle {
                return Ok(EscapeOutcome::Escapes);
            }
        }
        Ok(EscapeOutcome::Closed)
    }

    /// The bias-corrected height of the detail surface of polygon `poly` at `(x, y)`; `Ok(None)` outside the
    /// polygon.
    ///
    /// # Errors
    /// `NavError::ForeignHandle` for a handle of another world; `NavError::InvalidArgument` for a non-finite `x` or
    /// `y`; `NavError::Library` when the polygon is no longer resident.
    pub fn height_at(&self, poly: PolyHandle, x: f32, y: f32) -> Result<Option<f32>, NavError> {
        self.check_world(poly.world_id)?;
        require_finite(x, "x must be finite")?;
        require_finite(y, "y must be finite")?;
        self.surface_height(poly.poly, x, y)
    }

    /// The bias-corrected height of polygon `r` at `(x, y)`, `None` outside the polygon.
    ///
    /// The library's `closest_point_on_poly` computes the same detail-surface height as `poly_height` and reports
    /// "outside the polygon" as a flag; `poly_height` reports it as an error that cannot be told apart from a stale
    /// reference, so this method uses the flag.
    ///
    /// # Errors
    /// `NavError::Library` when the polygon is not resident.
    fn surface_height(&self, r: PolyRef, x: f32, y: f32) -> Result<Option<f32>, NavError> {
        let (closest, is_over) = self
            .query
            .closest_point_on_poly(r, &[y, 0.0, x])
            .map_err(|error| library_error("closest_point_on_poly", &error))?;
        let bias = self.world.settings().surface_bias_yd();
        Ok(is_over.then_some(closest[1] - bias))
    }

    /// Bias-corrected heights every `step_yd` along `corners` (corners included).
    ///
    /// Each sample takes its height from the corridor polygon that contains it and lies closest to the straight line
    /// between its two corners, scanning forward from the previous sample's polygon. A sample on no corridor polygon takes the straight-line interpolation of the two corners and
    /// is flagged. Steps are measured on the horizontal projection, so a link between two floors adds no samples.
    ///
    /// # Errors
    /// `NavError::InvalidArgument` for a `step_yd` outside `[0.25, 100]`, a corner that is not finite or more than
    /// 1,000,000 samples; `NavError::ForeignHandle` for a corridor of another world; `NavError::Library` when a
    /// corridor polygon is no longer resident.
    pub fn sample_heights(
        &self,
        corridor: &Corridor,
        corners: &[PathCorner],
        step_yd: f32,
    ) -> Result<Vec<HeightSample>, NavError> {
        self.check_world(corridor.world_id)?;
        let is_step_valid =
            step_yd.is_finite() && (SAMPLE_STEP_MIN_YD..=SAMPLE_STEP_MAX_YD).contains(&step_yd);
        if !is_step_valid {
            return Err(NavError::InvalidArgument("step_yd must be in [0.25, 100]"));
        }
        let mut samples: Vec<HeightSample> = Vec::new();
        let Some(first) = corners.first() else {
            return Ok(samples);
        };
        let is_finite = corners.iter().all(|corner| {
            corner.point.x.is_finite() && corner.point.y.is_finite() && corner.point.z.is_finite()
        });
        if !is_finite {
            return Err(NavError::InvalidArgument("corners must be finite"));
        }
        let wanted: usize = corners
            .windows(2)
            .map(|pair| {
                let length =
                    (pair[1].point.x - pair[0].point.x).hypot(pair[1].point.y - pair[0].point.y);
                inner_sample_count(length, step_yd).saturating_add(1)
            })
            .fold(1usize, usize::saturating_add);
        if wanted > SAMPLE_MAX_COUNT {
            return Err(NavError::InvalidArgument("too many samples"));
        }
        samples.push(HeightSample {
            point: first.point,
            interpolated: false,
        });
        let mut cursor = 0usize;
        for pair in corners.windows(2) {
            let (start, end) = (pair[0].point, pair[1].point);
            let length = (end.x - start.x).hypot(end.y - start.y);
            for at in 1..=inner_sample_count(length, step_yd) {
                // The count is below 2^24 for any corridor, so the conversion is exact.
                #[allow(clippy::cast_precision_loss, reason = "the sample count is small")]
                let fraction = (at as f32 * step_yd) / length;
                let x = start.x + (end.x - start.x) * fraction;
                let y = start.y + (end.y - start.y) * fraction;
                let line_z = start.z + (end.z - start.z) * fraction;
                let sample = match self.corridor_height(corridor, &mut cursor, x, y, line_z)? {
                    Some(z) => HeightSample {
                        point: WorldPoint { x, y, z },
                        interpolated: false,
                    },
                    None => HeightSample {
                        point: WorldPoint { x, y, z: line_z },
                        interpolated: true,
                    },
                };
                samples.push(sample);
            }
            samples.push(HeightSample {
                point: end,
                interpolated: false,
            });
        }
        Ok(samples)
    }

    /// The height at `(x, y)` from the corridor polygon at or after `cursor` that contains it and whose surface is
    /// closest to `expected_z`; the cursor moves to that polygon. The scan stops at the first polygon within
    /// `STACKED_FLOOR_TOLERANCE_YD` of `expected_z`, so a polygon of another floor above or below the path is
    /// passed over.
    ///
    /// # Errors
    /// `NavError::Library` when a corridor polygon is no longer resident.
    fn corridor_height(
        &self,
        corridor: &Corridor,
        cursor: &mut usize,
        x: f32,
        y: f32,
        expected_z: f32,
    ) -> Result<Option<f32>, NavError> {
        let mut best: Option<(usize, f32)> = None;
        for (offset, &r) in corridor.polys[*cursor..].iter().enumerate() {
            let Some(z) = self.surface_height(r, x, y)? else {
                continue;
            };
            let miss = (z - expected_z).abs();
            let is_closer = best.is_none_or(|(_, best_z)| miss < (best_z - expected_z).abs());
            if is_closer {
                best = Some((offset, z));
            }
            if miss <= STACKED_FLOOR_TOLERANCE_YD {
                break;
            }
        }
        let Some((offset, z)) = best else {
            return Ok(None);
        };
        *cursor += offset;
        Ok(Some(z))
    }
}

/// Whether a vertex of polygon `poly` lies at a horizontal distance of `radius_yd` or more from `centre`.
fn polygon_reaches(tile: &MeshTile, poly: &Poly, centre: &[f32; 3], radius_yd: f32) -> bool {
    let count = usize::from(poly.vert_count);
    poly.verts[..count].iter().any(|&vertex| {
        let at = usize::from(vertex) * 3;
        match tile.verts.get(at..at + 3) {
            Some(v) => horizontal_distance(&[v[0], v[1], v[2]], centre) >= radius_yd,
            None => true,
        }
    })
}

/// The vertices of a library straight path, each with the corridor index of the polygon it enters.
///
/// # Errors
/// `NavError::BadLayout("corner outside corridor")` when a vertex enters a polygon the corridor does not hold after
/// the previous vertex's polygon.
fn locate_vertices(
    points: &[StraightPathPoint],
    corridor: &[PolyRef],
) -> Result<Vec<Vertex>, NavError> {
    let mut vertices = Vec::with_capacity(points.len());
    let mut at = 0usize;
    for point in points {
        if point.r#ref == 0 {
            vertices.push(Vertex {
                pos: point.pos,
                corridor_index: corridor.len().saturating_sub(1),
                is_end: true,
            });
            continue;
        }
        let offset = corridor[at..]
            .iter()
            .position(|&r| r == point.r#ref)
            .ok_or(NavError::BadLayout("corner outside corridor"))?;
        at += offset;
        vertices.push(Vertex {
            pos: point.pos,
            corridor_index: at,
            is_end: false,
        });
    }
    Ok(vertices)
}

/// Inserts into `vertices` the crossing vertices of `crossings` where the indoor bit of the corridor changes.
///
/// Both lists lie on one polyline, so the geometry does not change. A change at a portal that already has a vertex
/// adds nothing.
fn insert_indoor_changes(
    vertices: Vec<Vertex>,
    crossings: &[Vertex],
    indoor: &[bool],
) -> Vec<Vertex> {
    let existing: HashSet<usize> = vertices
        .iter()
        .filter(|vertex| !vertex.is_end)
        .map(|vertex| vertex.corridor_index)
        .collect();
    let mut seen: HashSet<usize> = HashSet::new();
    let mut inserts: Vec<Vertex> = Vec::new();
    for crossing in crossings {
        let at = crossing.corridor_index;
        let is_change = at > 0 && !crossing.is_end && indoor[at] != indoor[at - 1];
        if is_change && !existing.contains(&at) && seen.insert(at) {
            inserts.push(*crossing);
        }
    }
    let mut merged = Vec::with_capacity(vertices.len() + inserts.len());
    let mut pending = inserts.into_iter().peekable();
    for vertex in vertices {
        while let Some(insert) = pending.next_if(|insert| insert.order() < vertex.order()) {
            merged.push(insert);
        }
        merged.push(vertex);
    }
    merged.extend(pending);
    merged
}
