//! Baked `WHPA` v1 hierarchical pathfinding (HPA*) graph over ADT clusters.
//!
//! Each baked ADT is one cluster. Contiguous walkable `BorderEdge` runs along cardinal ADT borders are grouped into
//! portal nodes, and intra-ADT Detour paths between portals of the same cluster become weighted edges carrying
//! per-surface distance breakdowns (`ground_yd`, `steep_yd`, `swim_yd`, `indoor_yd`), `elevator_link_ids`, and
//! `crossed_area_ids` so runtime profiles (`walk`, `mount60`, `mount100`, `avoidSteep`, `safer`) re-weight edges in
//! `O(1)` without re-baking.
//!
//! This module is pure: no I/O, no threads, no logging and no direct reference to the navigation library.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::mem::size_of;

use crate::area::{AreaSet, SurfaceArea};
use crate::cost::{CostProfile, RegionCost};
use crate::error::NavError;
use crate::frame::{AdtKey, SubtileKey, WorldPoint};
use crate::hash::sha256;
use crate::islands::{AdtBytes, IslandTable};
use crate::query::{PathCorner, PathOutcome};
use crate::settings::NavSettings;
use crate::wnav::parse_wnav;
use crate::world::{BakedAdtSpec, BorderEdge, Generation, NavWorld, QUERY_NODES_LARGE, WorldSpec};

/// The version of the `WHPA` format this crate writes and reads.
pub const WHPA_VERSION: u16 = 1;

/// Maximum span width of a single portal along an open ADT border, in yards (just above one 4x4 sub-tile width so
/// an open 533.33 yd border splits into 4 evenly spaced portals).
pub const MAX_PORTAL_SPAN_YD: f32 = 133.34;

/// Edge flag bit 0: the edge may be traversed in both directions (`from_portal <-> to_portal`).
pub const EDGE_FLAG_BIDIRECTIONAL: u8 = 1;

/// Magic of a `WHPA` file.
const WHPA_MAGIC: &[u8; 4] = b"WHPA";

/// Size of the fixed `WHPA` v1 header in bytes.
const WHPA_HEADER_BYTES: usize = 48;

/// Size of one ADT record in bytes (`ax, ay, reserved u16, sha256 [u8; 32]`).
const WHPA_ADT_RECORD_BYTES: usize = 36;

/// Size of one portal record in bytes.
const WHPA_PORTAL_RECORD_BYTES: usize = 28;

/// Size of one edge record in bytes.
const WHPA_EDGE_RECORD_BYTES: usize = 44;

/// Minimum border overlap in yards between two linked border edges to contribute to a portal run.
const MIN_BORDER_OVERLAP_YD: f32 = 0.05;

/// Maximum gap in yards along a border between two segments that merge into one portal run.
const PORTAL_MERGE_GAP_YD: f32 = 1.5;

/// Minimum merged run width in yards required to emit a portal node.
const MIN_PORTAL_WIDTH_YD: f32 = 0.5;

/// Horizontal inset in yards nudging a border portal point into its owning ADT for single-ADT snaps.
const PORTAL_SNAP_INSET_YD: f32 = 0.1;

/// Sampling spacing in yards along intra-ADT polylines when collecting `crossed_area_ids` (half a terrain chunk).
const AREA_SAMPLE_STEP_YD: f32 = 16.0;

/// Nominal walk speed in yards per second used when baking intra-ADT edges.
const BAKE_WALK_SPEED_YD_S: f32 = 7.0;

/// Nominal swim speed in yards per second used when baking intra-ADT edges.
const BAKE_SWIM_SPEED_YD_S: f32 = 4.72;

/// Nominal mounted ground speed in yards per second used when baking alternate land-preferring edges.
const BAKE_MOUNT_SPEED_YD_S: f32 = 14.0;

/// Nominal steep slope cost factor used when baking intra-ADT edges.
const BAKE_STEEP_COST: f32 = 1.5;

/// Nominal elevator time in seconds used when baking intra-ADT edges so elevators are traversable without overriding
/// short adjacent stairs.
const BAKE_ELEVATOR_TIME_S: f32 = 10.0;

/// Minimum breakdown difference in yards to keep a secondary alternate edge between the same portal pair.
const ALT_EDGE_EPS_YD: f32 = 0.05;

/// Looks up the `MCNK` area id at a horizontal world position `(x, y)` in frame F.
///
/// Implemented by `cli` over each ADT's terrain chunks during `WHPA` baking so `navmesh` stays independent of
/// `wowread` and `routedata`.
pub trait AreaLookup: Sync {
    /// Returns the `MCNK` area id at `(x, y)` in frame F, or `None` when unknown or outside the map.
    fn area_at(&self, x: f32, y: f32) -> Option<u32>;
}

/// An [`AreaLookup`] that reports no area ids (for synthetic scenes and callers without area grids).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoAreaLookup;

impl AreaLookup for NoAreaLookup {
    fn area_at(&self, _x: f32, _y: f32) -> Option<u32> {
        None
    }
}

/// Classifies an edge's `crossed_area_ids` during [`WhpaGraph::search`] (used by `safer` danger rules).
pub trait WhpaAreaRule {
    /// Returns the region cost for an `MCNK` area id crossed by an edge.
    fn area_cost(&self, area_id: u32) -> RegionCost;
}

/// One baked ADT recorded in a `WHPA` graph with the SHA-256 of its `WNAV` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WhpaAdt {
    /// The ADT.
    pub adt: AdtKey,
    /// SHA-256 of the ADT's `WNAV` file.
    pub sha256: [u8; 32],
}

/// One portal node in a `WHPA` graph.
///
/// For a normal ADT-border portal, `adt_a` and `adt_b` are the two cardinally adjacent ADTs sharing the border
/// (`adt_a < adt_b` in `(ay, ax)` order). For an endpoint of a cross-ADT elevator link, `adt_a == adt_b` names the
/// ADT holding that endpoint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WhpaPortal {
    /// First incident ADT (north or west ADT for border portals).
    pub adt_a: AdtKey,
    /// Second incident ADT (south or east ADT for border portals; equal to `adt_a` for cross-ADT link endpoints).
    pub adt_b: AdtKey,
    /// Portal position in frame F (bias-corrected).
    pub pos: WorldPoint,
    /// Span width of the border run represented by this portal, in yards.
    pub width_yd: f32,
    /// Map-wide island id of the portal.
    pub island: u32,
    /// Representative walkable surface area at the portal.
    pub area: SurfaceArea,
}

/// One extracted portal on a shared cardinal ADT border before global portal ids are assigned.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExtractedPortal {
    /// Portal position on the shared border in frame F (bias-corrected).
    pub pos: WorldPoint,
    /// Span width of the border run represented by this portal, in yards.
    pub width_yd: f32,
    /// Map-wide island id of the portal.
    pub island: u32,
    /// Representative walkable surface area at the portal.
    pub area: SurfaceArea,
}

/// Portals extracted across the shared cardinal border of two adjacent baked ADTs.
#[derive(Clone, Debug, PartialEq)]
pub struct BorderPortals {
    /// North or west ADT of the pair.
    pub adt_a: AdtKey,
    /// South or east ADT of the pair.
    pub adt_b: AdtKey,
    /// Portals along the shared border in deterministic order.
    pub portals: Vec<ExtractedPortal>,
}

/// A curated off-mesh link whose two ends lie in different baked ADTs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CrossAdtLink {
    /// Curated link id.
    pub link_id: u32,
    /// ADT holding end `a`.
    pub adt_a: AdtKey,
    /// End `a` in frame F.
    pub a: WorldPoint,
    /// ADT holding end `b`.
    pub adt_b: AdtKey,
    /// End `b` in frame F.
    pub b: WorldPoint,
    /// Whether the link can be traversed from `b` to `a`.
    pub bidirectional: bool,
}

/// One hierarchical edge between two portals with per-surface distance breakdowns for `O(1)` runtime re-weighting.
#[derive(Clone, Debug, PartialEq)]
pub struct WhpaEdge {
    /// Source portal id.
    pub from_portal: u32,
    /// Target portal id.
    pub to_portal: u32,
    /// Owning ADT cluster traversed by this edge.
    pub adt: AdtKey,
    /// Whether the edge may be traversed in both directions.
    pub bidirectional: bool,
    /// Distance over ground / shallow water polygons, in yards.
    pub ground_yd: f32,
    /// Distance over steep (46-50 deg) polygons, in yards.
    pub steep_yd: f32,
    /// Distance over deep water (swim) polygons, in yards.
    pub swim_yd: f32,
    /// Subset of non-link distance over indoor polygons, in yards.
    pub indoor_yd: f32,
    /// Curated elevator link ids traversed along this edge, sorted and unique.
    pub elevator_link_ids: Vec<u32>,
    /// Non-zero `MCNK` area ids crossed along this edge, sorted and unique.
    pub crossed_area_ids: Vec<u32>,
}

/// An entry or exit connection between a start/goal point and one portal of its ADT.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PortalLink {
    /// Global portal id in the [`WhpaGraph`].
    pub portal_id: u32,
    /// Traversal cost in cost units (yards at `ref_speed_yd_s`).
    pub cost: f32,
}

/// One step along a hierarchical path found by [`WhpaGraph::search`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WhpaStep {
    /// Portal reached at this step.
    pub portal_id: u32,
    /// Edge index traversed to reach this portal (`None` for the entry portal).
    pub via_edge: Option<u32>,
    /// Owning ADT cluster crossed by `via_edge` (`None` for the entry portal).
    pub via_adt: Option<AdtKey>,
}

/// Optimal portal path returned by [`WhpaGraph::search`].
#[derive(Clone, Debug, PartialEq)]
pub struct WhpaPath {
    /// Ordered portals from the chosen entry portal to the chosen exit portal (non-empty).
    pub steps: Vec<WhpaStep>,
    /// Distinct intermediate ADTs crossed by the edges in traversal order (consecutive duplicates removed).
    pub corridor_adts: Vec<AdtKey>,
    /// Total hierarchical cost (entry + intra-ADT edges + exit) in cost units.
    pub total_cost: f32,
}

/// Packed edge stored flat inside [`WhpaGraph`] referencing slices in `link_pool` and `area_pool`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PackedEdge {
    from_portal: u32,
    to_portal: u32,
    adt: AdtKey,
    bidirectional: bool,
    ground_yd: f32,
    steep_yd: f32,
    swim_yd: f32,
    indoor_yd: f32,
    link_offset: u32,
    link_len: u16,
    area_offset: u32,
    area_len: u16,
}

/// In-memory hierarchical pathfinding graph (`WHPA` v1) for one map.
#[derive(Clone, Debug, PartialEq)]
pub struct WhpaGraph {
    map_id: u32,
    settings_hash: u64,
    adts: Vec<WhpaAdt>,
    portals: Vec<WhpaPortal>,
    edges: Vec<PackedEdge>,
    link_pool: Vec<u32>,
    area_pool: Vec<u32>,
    /// CSR offsets into `adj_targets`, length `portals.len() + 1`.
    adj_offsets: Vec<u32>,
    /// Directed outgoing adjacency entries `(target_portal, edge_idx)` per portal.
    adj_targets: Vec<(u32, u32)>,
    /// CSR offsets into `adt_portal_ids`, length `adts.len() + 1`.
    adt_portal_offsets: Vec<u32>,
    /// Portal ids incident to each ADT (sorted ascending per ADT).
    adt_portal_ids: Vec<u32>,
}

/// Row-major ADT sort key `(ay, ax)`.
fn adt_order(adt: AdtKey) -> (u8, u8) {
    (adt.ay, adt.ax)
}

/// Bounds-checked little-endian reader over a byte slice.
struct ByteReader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> ByteReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], NavError> {
        let end = self.at.checked_add(len).ok_or(NavError::Truncated)?;
        let slice = self.bytes.get(self.at..end).ok_or(NavError::Truncated)?;
        self.at = end;
        Ok(slice)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], NavError> {
        let slice = self.take(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, NavError> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, NavError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, NavError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, NavError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn f32(&mut self) -> Result<f32, NavError> {
        Ok(f32::from_le_bytes(self.array()?))
    }
}

/// Checks whether a float is finite and non-negative.
fn is_non_neg_finite(value: f32) -> bool {
    value.is_finite() && value >= 0.0
}

/// Checks whether a `WorldPoint` has all finite coordinates.
fn is_point_finite(p: WorldPoint) -> bool {
    p.x.is_finite() && p.y.is_finite() && p.z.is_finite()
}

/// Checks whether `slice` is strictly ascending.
fn is_strictly_ascending(slice: &[u32]) -> bool {
    slice.windows(2).all(|pair| pair[0] < pair[1])
}

/// Canonical edge ordering key used to sort edges before packing.
fn edge_sort_key(edge: &WhpaEdge) -> (u8, u8, u32, u32, u8, u32, u32, u32, u32) {
    (
        edge.adt.ay,
        edge.adt.ax,
        edge.from_portal,
        edge.to_portal,
        u8::from(edge.bidirectional),
        edge.ground_yd.to_bits(),
        edge.steep_yd.to_bits(),
        edge.swim_yd.to_bits(),
        edge.indoor_yd.to_bits(),
    )
}

/// Normalizes `value` so `-0.0` becomes `+0.0`.
fn clean_zero(value: f32) -> f32 {
    if value == 0.0 { 0.0 } else { value }
}

/// Pre-built CSR adjacency and per-ADT portal indices for [`WhpaGraph`].
struct GraphIndices {
    adj_offsets: Vec<u32>,
    adj_targets: Vec<(u32, u32)>,
    adt_portal_offsets: Vec<u32>,
    adt_portal_ids: Vec<u32>,
}

/// Packed flat edge records and their shared link and area pools.
struct PackedEdges {
    edges: Vec<PackedEdge>,
    link_pool: Vec<u32>,
    area_pool: Vec<u32>,
}

/// Builds the CSR outgoing adjacency index and per-ADT portal index for `WhpaGraph`.
fn build_indices(
    adts: &[WhpaAdt],
    portals: &[WhpaPortal],
    edges: &[PackedEdge],
) -> Result<GraphIndices, NavError> {
    let portal_count = portals.len();
    let mut adj: Vec<Vec<(u32, u32)>> = vec![Vec::new(); portal_count];
    for (idx, edge) in edges.iter().enumerate() {
        let edge_idx = u32::try_from(idx).map_err(|_| NavError::BadLayout("whpa edge count"))?;
        adj[edge.from_portal as usize].push((edge.to_portal, edge_idx));
        if edge.bidirectional {
            adj[edge.to_portal as usize].push((edge.from_portal, edge_idx));
        }
    }
    let mut adj_offsets = Vec::with_capacity(portal_count + 1);
    let mut adj_targets = Vec::new();
    for mut list in adj {
        adj_offsets.push(
            u32::try_from(adj_targets.len()).map_err(|_| NavError::BadLayout("whpa adjacency"))?,
        );
        list.sort_unstable();
        adj_targets.extend(list);
    }
    adj_offsets
        .push(u32::try_from(adj_targets.len()).map_err(|_| NavError::BadLayout("whpa adjacency"))?);

    let mut by_adt: Vec<Vec<u32>> = vec![Vec::new(); adts.len()];
    for (idx, portal) in portals.iter().enumerate() {
        let pid = u32::try_from(idx).map_err(|_| NavError::BadLayout("whpa portal count"))?;
        let slot_a = adts
            .binary_search_by_key(&adt_order(portal.adt_a), |entry| adt_order(entry.adt))
            .map_err(|_| NavError::BadLayout("whpa portal ADT not in table"))?;
        by_adt[slot_a].push(pid);
        if portal.adt_b != portal.adt_a {
            let slot_b = adts
                .binary_search_by_key(&adt_order(portal.adt_b), |entry| adt_order(entry.adt))
                .map_err(|_| NavError::BadLayout("whpa portal ADT not in table"))?;
            by_adt[slot_b].push(pid);
        }
    }
    let mut adt_portal_offsets = Vec::with_capacity(adts.len() + 1);
    let mut adt_portal_ids = Vec::new();
    for list in by_adt {
        adt_portal_offsets.push(
            u32::try_from(adt_portal_ids.len())
                .map_err(|_| NavError::BadLayout("whpa ADT portal index"))?,
        );
        adt_portal_ids.extend(list);
    }
    adt_portal_offsets.push(
        u32::try_from(adt_portal_ids.len())
            .map_err(|_| NavError::BadLayout("whpa ADT portal index"))?,
    );
    Ok(GraphIndices {
        adj_offsets,
        adj_targets,
        adt_portal_offsets,
        adt_portal_ids,
    })
}

/// Validates and packs owned edges into flat `PackedEdge`, `link_pool`, and `area_pool` arrays.
fn pack_edges(
    adts: &[WhpaAdt],
    portal_count: usize,
    mut edges: Vec<WhpaEdge>,
) -> Result<PackedEdges, NavError> {
    for edge in &mut edges {
        edge.ground_yd = clean_zero(edge.ground_yd);
        edge.steep_yd = clean_zero(edge.steep_yd);
        edge.swim_yd = clean_zero(edge.swim_yd);
        edge.indoor_yd = clean_zero(edge.indoor_yd);
        edge.elevator_link_ids.sort_unstable();
        edge.elevator_link_ids.dedup();
        edge.crossed_area_ids.sort_unstable();
        edge.crossed_area_ids.dedup();
    }
    edges.sort_by(|a, b| {
        edge_sort_key(a)
            .cmp(&edge_sort_key(b))
            .then_with(|| a.elevator_link_ids.cmp(&b.elevator_link_ids))
            .then_with(|| a.crossed_area_ids.cmp(&b.crossed_area_ids))
    });

    let mut packed = Vec::with_capacity(edges.len());
    let mut link_pool = Vec::new();
    let mut area_pool = Vec::new();
    for edge in edges {
        let valid_portals = (edge.from_portal as usize) < portal_count
            && (edge.to_portal as usize) < portal_count
            && edge.from_portal != edge.to_portal;
        if !valid_portals {
            return Err(NavError::BadLayout("whpa edge portal index"));
        }
        let known_adt = adts
            .binary_search_by_key(&adt_order(edge.adt), |entry| adt_order(entry.adt))
            .is_ok();
        if !known_adt {
            return Err(NavError::BadLayout("whpa edge ADT not in table"));
        }
        let valid_dists = is_non_neg_finite(edge.ground_yd)
            && is_non_neg_finite(edge.steep_yd)
            && is_non_neg_finite(edge.swim_yd)
            && is_non_neg_finite(edge.indoor_yd);
        if !valid_dists {
            return Err(NavError::BadLayout("whpa edge distance"));
        }
        let link_offset =
            u32::try_from(link_pool.len()).map_err(|_| NavError::BadLayout("whpa link pool"))?;
        let link_len = u16::try_from(edge.elevator_link_ids.len())
            .map_err(|_| NavError::BadLayout("whpa edge link count"))?;
        link_pool.extend_from_slice(&edge.elevator_link_ids);

        let area_offset =
            u32::try_from(area_pool.len()).map_err(|_| NavError::BadLayout("whpa area pool"))?;
        let area_len = u16::try_from(edge.crossed_area_ids.len())
            .map_err(|_| NavError::BadLayout("whpa edge area count"))?;
        area_pool.extend_from_slice(&edge.crossed_area_ids);

        packed.push(PackedEdge {
            from_portal: edge.from_portal,
            to_portal: edge.to_portal,
            adt: edge.adt,
            bidirectional: edge.bidirectional,
            ground_yd: edge.ground_yd,
            steep_yd: edge.steep_yd,
            swim_yd: edge.swim_yd,
            indoor_yd: edge.indoor_yd,
            link_offset,
            link_len,
            area_offset,
            area_len,
        });
    }
    Ok(PackedEdges {
        edges: packed,
        link_pool,
        area_pool,
    })
}

impl WhpaGraph {
    /// Builds a validated [`WhpaGraph`] from its parts.
    ///
    /// `adts` are sorted by `(ay, ax)` and must contain no duplicates. Every portal's incident ADTs and every edge's
    /// owning ADT must appear in `adts`. Edges are sorted canonically and their link/area lists are deduplicated.
    ///
    /// # Arguments
    /// - `map_id`: map id.
    /// - `settings_hash`: hash of the bake settings.
    /// - `adts`: baked ADTs and their `WNAV` SHA-256 digests.
    /// - `portals`: portal nodes in global id order (`0..portals.len()`).
    /// - `edges`: intra-ADT and cross-ADT edges.
    ///
    /// # Errors
    /// `NavError::BadLayout` when ADTs are duplicated, a portal or edge names an ADT outside `adts`, a portal has
    /// non-finite coordinates or negative width, or an edge has invalid portal ids or distances.
    pub fn from_parts(
        map_id: u32,
        settings_hash: u64,
        mut adts: Vec<WhpaAdt>,
        mut portals: Vec<WhpaPortal>,
        edges: Vec<WhpaEdge>,
    ) -> Result<Self, NavError> {
        adts.sort_by_key(|entry| adt_order(entry.adt));
        if adts.windows(2).any(|pair| pair[0].adt == pair[1].adt) {
            return Err(NavError::BadLayout("whpa duplicate ADT"));
        }
        for entry in &adts {
            AdtKey::new(entry.adt.ax, entry.adt.ay)
                .map_err(|_| NavError::BadLayout("whpa ADT index"))?;
        }
        for portal in &mut portals {
            portal.pos.x = clean_zero(portal.pos.x);
            portal.pos.y = clean_zero(portal.pos.y);
            portal.pos.z = clean_zero(portal.pos.z);
            portal.width_yd = clean_zero(portal.width_yd);
            if !is_point_finite(portal.pos) || !is_non_neg_finite(portal.width_yd) {
                return Err(NavError::BadLayout("whpa portal geometry"));
            }
        }
        let packed = pack_edges(&adts, portals.len(), edges)?;
        let indices = build_indices(&adts, &portals, &packed.edges)?;
        Ok(Self {
            map_id,
            settings_hash,
            adts,
            portals,
            edges: packed.edges,
            link_pool: packed.link_pool,
            area_pool: packed.area_pool,
            adj_offsets: indices.adj_offsets,
            adj_targets: indices.adj_targets,
            adt_portal_offsets: indices.adt_portal_offsets,
            adt_portal_ids: indices.adt_portal_ids,
        })
    }

    /// Encodes the graph as a deterministic `WHPA` v1 file (little-endian).
    ///
    /// Two calls on equal graphs produce identical bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let total_len = WHPA_HEADER_BYTES
            + self.adts.len() * WHPA_ADT_RECORD_BYTES
            + self.portals.len() * WHPA_PORTAL_RECORD_BYTES
            + self.edges.len() * WHPA_EDGE_RECORD_BYTES
            + self.link_pool.len() * 4
            + self.area_pool.len() * 4;
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(WHPA_MAGIC);
        out.extend_from_slice(&WHPA_VERSION.to_le_bytes());
        out.extend_from_slice(
            &u16::try_from(WHPA_HEADER_BYTES)
                .unwrap_or(u16::MAX)
                .to_le_bytes(),
        );
        out.extend_from_slice(&self.map_id.to_le_bytes());
        out.extend_from_slice(
            &u32::try_from(self.adts.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        out.extend_from_slice(
            &u32::try_from(self.portals.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        out.extend_from_slice(
            &u32::try_from(self.edges.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        out.extend_from_slice(&self.settings_hash.to_le_bytes());
        out.extend_from_slice(
            &u32::try_from(self.link_pool.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        out.extend_from_slice(
            &u32::try_from(self.area_pool.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        out.extend_from_slice(&0u64.to_le_bytes());

        for entry in &self.adts {
            out.push(entry.adt.ax);
            out.push(entry.adt.ay);
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&entry.sha256);
        }
        for portal in &self.portals {
            out.push(portal.adt_a.ax);
            out.push(portal.adt_a.ay);
            out.push(portal.adt_b.ax);
            out.push(portal.adt_b.ay);
            out.extend_from_slice(&portal.pos.x.to_le_bytes());
            out.extend_from_slice(&portal.pos.y.to_le_bytes());
            out.extend_from_slice(&portal.pos.z.to_le_bytes());
            out.extend_from_slice(&portal.width_yd.to_le_bytes());
            out.extend_from_slice(&portal.island.to_le_bytes());
            out.push(portal.area as u8);
            out.extend_from_slice(&[0u8; 3]);
        }
        for edge in &self.edges {
            out.extend_from_slice(&edge.from_portal.to_le_bytes());
            out.extend_from_slice(&edge.to_portal.to_le_bytes());
            out.push(edge.adt.ax);
            out.push(edge.adt.ay);
            let flags = if edge.bidirectional {
                EDGE_FLAG_BIDIRECTIONAL
            } else {
                0
            };
            out.push(flags);
            out.push(0u8);
            out.extend_from_slice(&edge.ground_yd.to_le_bytes());
            out.extend_from_slice(&edge.steep_yd.to_le_bytes());
            out.extend_from_slice(&edge.swim_yd.to_le_bytes());
            out.extend_from_slice(&edge.indoor_yd.to_le_bytes());
            out.extend_from_slice(&edge.link_offset.to_le_bytes());
            out.extend_from_slice(&edge.link_len.to_le_bytes());
            out.extend_from_slice(&edge.area_len.to_le_bytes());
            out.extend_from_slice(&edge.area_offset.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        for &link_id in &self.link_pool {
            out.extend_from_slice(&link_id.to_le_bytes());
        }
        for &area_id in &self.area_pool {
            out.extend_from_slice(&area_id.to_le_bytes());
        }
        debug_assert_eq!(out.len(), total_len);
        out
    }

    /// Reads and strictly validates a `WHPA` v1 file.
    ///
    /// # Arguments
    /// - `bytes`: raw file bytes.
    /// - `map_id`: expected map id.
    /// - `settings_hash`: expected bake settings hash.
    ///
    /// # Errors
    /// `NavError::BadMagic` for another magic; `NavError::UnsupportedVersion` for a version other than 1;
    /// `NavError::WrongMap` and `NavError::SettingsMismatch` when header context disagrees; `NavError::Truncated`
    /// when the file ends early; `NavError::BadLayout` for header size, reserved fields, trailing bytes, unsorted or
    /// invalid records, unknown flags or out-of-range indices; `NavError::UnknownArea` for an invalid portal area id.
    pub fn decode(bytes: &[u8], map_id: u32, settings_hash: u64) -> Result<Self, NavError> {
        if bytes.get(..WHPA_MAGIC.len()) != Some(WHPA_MAGIC.as_slice()) {
            return Err(NavError::BadMagic);
        }
        let mut reader = ByteReader::new(bytes);
        reader.take(WHPA_MAGIC.len())?;
        let version = reader.u16()?;
        if version != WHPA_VERSION {
            return Err(NavError::UnsupportedVersion(version));
        }
        let header_bytes = reader.u16()?;
        if usize::from(header_bytes) != WHPA_HEADER_BYTES {
            return Err(NavError::BadLayout("whpa header size"));
        }
        if reader.u32()? != map_id {
            return Err(NavError::WrongMap);
        }
        let adt_count = usize::try_from(reader.u32()?).map_err(|_| NavError::Truncated)?;
        let portal_count = usize::try_from(reader.u32()?).map_err(|_| NavError::Truncated)?;
        let edge_count = usize::try_from(reader.u32()?).map_err(|_| NavError::Truncated)?;
        if reader.u64()? != settings_hash {
            return Err(NavError::SettingsMismatch);
        }
        let link_pool_count = usize::try_from(reader.u32()?).map_err(|_| NavError::Truncated)?;
        let area_pool_count = usize::try_from(reader.u32()?).map_err(|_| NavError::Truncated)?;
        if reader.u64()? != 0 {
            return Err(NavError::BadLayout("whpa reserved field"));
        }

        let expected_len = WHPA_HEADER_BYTES
            .checked_add(
                adt_count
                    .checked_mul(WHPA_ADT_RECORD_BYTES)
                    .ok_or(NavError::Truncated)?,
            )
            .and_then(|n| n.checked_add(portal_count.checked_mul(WHPA_PORTAL_RECORD_BYTES)?))
            .and_then(|n| n.checked_add(edge_count.checked_mul(WHPA_EDGE_RECORD_BYTES)?))
            .and_then(|n| n.checked_add(link_pool_count.checked_mul(4)?))
            .and_then(|n| n.checked_add(area_pool_count.checked_mul(4)?))
            .ok_or(NavError::Truncated)?;
        if bytes.len() < expected_len {
            return Err(NavError::Truncated);
        }
        if bytes.len() > expected_len {
            return Err(NavError::BadLayout("whpa trailing bytes"));
        }

        let adts = read_whpa_adts(&mut reader, adt_count)?;
        let portals = read_whpa_portals(&mut reader, portal_count)?;
        let edges = read_whpa_edges(
            &mut reader,
            edge_count,
            &adts,
            portal_count,
            link_pool_count,
            area_pool_count,
        )?;
        let mut link_pool = Vec::with_capacity(link_pool_count);
        for _ in 0..link_pool_count {
            link_pool.push(reader.u32()?);
        }
        let mut area_pool = Vec::with_capacity(area_pool_count);
        for _ in 0..area_pool_count {
            area_pool.push(reader.u32()?);
        }
        for edge in &edges {
            let l_start = edge.link_offset as usize;
            let l_end = l_start + usize::from(edge.link_len);
            if !is_strictly_ascending(&link_pool[l_start..l_end]) {
                return Err(NavError::BadLayout("whpa edge links unsorted or repeated"));
            }
            let a_start = edge.area_offset as usize;
            let a_end = a_start + usize::from(edge.area_len);
            if !is_strictly_ascending(&area_pool[a_start..a_end]) {
                return Err(NavError::BadLayout("whpa edge areas unsorted or repeated"));
            }
        }
        let indices = build_indices(&adts, &portals, &edges)?;
        Ok(Self {
            map_id,
            settings_hash,
            adts,
            portals,
            edges,
            link_pool,
            area_pool,
            adj_offsets: indices.adj_offsets,
            adj_targets: indices.adj_targets,
            adt_portal_offsets: indices.adt_portal_offsets,
            adt_portal_ids: indices.adt_portal_ids,
        })
    }

    /// Checks that the baked ADTs recorded in this graph match `baked` one-to-one with equal `WNAV` SHA-256 digests.
    ///
    /// # Errors
    /// `NavError::BadLayout("whpa ADTs mismatch")` when the set of ADTs or any `WNAV` SHA-256 differs.
    pub fn verify_adts(&self, baked: &[(AdtKey, [u8; 32])]) -> Result<(), NavError> {
        if self.adts.len() != baked.len() {
            return Err(NavError::BadLayout("whpa ADTs mismatch"));
        }
        for &(adt, sha) in baked {
            if self.adt_sha256(adt) != Some(sha) {
                return Err(NavError::BadLayout("whpa ADTs mismatch"));
            }
        }
        Ok(())
    }

    /// Map id.
    #[must_use]
    pub fn map_id(&self) -> u32 {
        self.map_id
    }

    /// Hash of the bake settings.
    #[must_use]
    pub fn settings_hash(&self) -> u64 {
        self.settings_hash
    }

    /// Number of baked ADTs recorded in the graph.
    #[must_use]
    pub fn adt_count(&self) -> usize {
        self.adts.len()
    }

    /// Number of portal nodes.
    #[must_use]
    pub fn portal_count(&self) -> usize {
        self.portals.len()
    }

    /// Number of hierarchical edges.
    #[must_use]
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// The baked ADT records sorted by `(ay, ax)`.
    #[must_use]
    pub fn adts(&self) -> &[WhpaAdt] {
        &self.adts
    }

    /// The recorded `WNAV` SHA-256 of `adt`, or `None` when absent.
    #[must_use]
    pub fn adt_sha256(&self, adt: AdtKey) -> Option<[u8; 32]> {
        let slot = self
            .adts
            .binary_search_by_key(&adt_order(adt), |entry| adt_order(entry.adt))
            .ok()?;
        Some(self.adts[slot].sha256)
    }

    /// All portal nodes indexed by `portal_id`.
    #[must_use]
    pub fn portals(&self) -> &[WhpaPortal] {
        &self.portals
    }

    /// Portal node `portal_id`, or `None` when out of range.
    #[must_use]
    pub fn portal(&self, portal_id: u32) -> Option<&WhpaPortal> {
        self.portals.get(portal_id as usize)
    }

    /// Global portal ids incident to `adt` (empty when `adt` is unknown or has no portals).
    #[must_use]
    pub fn adt_portals(&self, adt: AdtKey) -> &[u32] {
        let Ok(slot) = self
            .adts
            .binary_search_by_key(&adt_order(adt), |entry| adt_order(entry.adt))
        else {
            return &[];
        };
        let start = self.adt_portal_offsets[slot] as usize;
        let end = self.adt_portal_offsets[slot + 1] as usize;
        &self.adt_portal_ids[start..end]
    }

    /// Elevator link ids traversed by edge `edge_idx`.
    #[must_use]
    pub fn edge_links(&self, edge_idx: u32) -> &[u32] {
        let Some(edge) = self.edges.get(edge_idx as usize) else {
            return &[];
        };
        let start = edge.link_offset as usize;
        let end = start + usize::from(edge.link_len);
        &self.link_pool[start..end]
    }

    /// Non-zero `MCNK` area ids crossed by edge `edge_idx`.
    #[must_use]
    pub fn edge_areas(&self, edge_idx: u32) -> &[u32] {
        let Some(edge) = self.edges.get(edge_idx as usize) else {
            return &[];
        };
        let start = edge.area_offset as usize;
        let end = start + usize::from(edge.area_len);
        &self.area_pool[start..end]
    }

    /// Materializes an owned [`WhpaEdge`] for `edge_idx`, or `None` when out of range.
    #[must_use]
    pub fn edge(&self, edge_idx: u32) -> Option<WhpaEdge> {
        let packed = self.edges.get(edge_idx as usize)?;
        Some(WhpaEdge {
            from_portal: packed.from_portal,
            to_portal: packed.to_portal,
            adt: packed.adt,
            bidirectional: packed.bidirectional,
            ground_yd: packed.ground_yd,
            steep_yd: packed.steep_yd,
            swim_yd: packed.swim_yd,
            indoor_yd: packed.indoor_yd,
            elevator_link_ids: self.edge_links(edge_idx).to_vec(),
            crossed_area_ids: self.edge_areas(edge_idx).to_vec(),
        })
    }

    /// Evaluates the traversal cost of edge `edge_idx` in `O(1)` under `cost` and optional `area_rule`.
    ///
    /// Returns `None` when the edge is out of range, uses an excluded surface area (`Steep`, `DeepWater`, `Ground`),
    /// traverses an elevator link absent from `cost`, or crosses an area blocked by `area_rule`.
    #[must_use]
    pub fn edge_cost(
        &self,
        edge_idx: u32,
        cost: &CostProfile,
        area_rule: Option<&dyn WhpaAreaRule>,
    ) -> Option<f32> {
        let edge = self.edges.get(edge_idx as usize)?;
        if edge.steep_yd > 0.0 && cost.is_excluded(SurfaceArea::Steep) {
            return None;
        }
        if edge.swim_yd > 0.0 && cost.is_excluded(SurfaceArea::DeepWater) {
            return None;
        }
        if edge.ground_yd > 0.0 && cost.is_excluded(SurfaceArea::Ground) {
            return None;
        }
        let mut link_cost_total = 0.0_f32;
        for &link_id in self.edge_links(edge_idx) {
            let seconds = cost.link_time_s(link_id)?;
            link_cost_total += seconds * cost.ref_speed_yd_s();
        }
        let mut area_penalty = 1.0_f32;
        if let Some(rule) = area_rule {
            for &area_id in self.edge_areas(edge_idx) {
                match rule.area_cost(area_id) {
                    RegionCost::Free => {}
                    RegionCost::Penalty(factor) => {
                        area_penalty = area_penalty.max(factor.get());
                    }
                    RegionCost::Blocked => return None,
                }
            }
        }
        let c_ground = cost.area_cost(SurfaceArea::Ground).unwrap_or(1.0);
        let c_steep = cost.area_cost(SurfaceArea::Steep).unwrap_or(1.0);
        let c_swim = cost.area_cost(SurfaceArea::DeepWater).unwrap_or(1.0);
        let indoor_extra = (cost.indoor_factor() - 1.0).max(0.0);
        let surface_cost = edge.ground_yd * c_ground
            + edge.steep_yd * c_steep
            + edge.swim_yd * c_swim
            + edge.indoor_yd * indoor_extra;
        Some(surface_cost * area_penalty + link_cost_total)
    }

    /// Runs admissible A* over the portal graph from `entries` to `exits` with goal position `goal`.
    ///
    /// All valid `entries` are seeded into the open set with their entry costs, and reaching any portal in `exits`
    /// relaxes a virtual goal node with its exit cost. Returns `None` when `entries` or `exits` is empty or no
    /// valid path exists under `cost` and `area_rule`.
    #[must_use]
    pub fn search(
        &self,
        entries: &[PortalLink],
        exits: &[PortalLink],
        goal: WorldPoint,
        cost: &CostProfile,
        area_rule: Option<&dyn WhpaAreaRule>,
    ) -> Option<WhpaPath> {
        let portal_count = self.portals.len();
        if portal_count == 0 || entries.is_empty() || exits.is_empty() || !is_point_finite(goal) {
            return None;
        }
        let mut exit_costs: BTreeMap<u32, f32> = BTreeMap::new();
        for exit in exits {
            if (exit.portal_id as usize) >= portal_count || !is_non_neg_finite(exit.cost) {
                continue;
            }
            exit_costs
                .entry(exit.portal_id)
                .and_modify(|best| *best = best.min(exit.cost))
                .or_insert(exit.cost);
        }
        if exit_costs.is_empty() {
            return None;
        }

        let goal_node = u32::try_from(portal_count).ok()?;
        let weights = PrecomputedWeights::from_profile(cost);
        let mut dist = vec![f32::INFINITY; portal_count + 1];
        let mut parent: Vec<Option<(u32, Option<u32>)>> = vec![None; portal_count + 1];
        let mut open: BinaryHeap<AStarNode> = BinaryHeap::new();

        for entry in entries {
            let pid = entry.portal_id as usize;
            if pid >= portal_count || !is_non_neg_finite(entry.cost) {
                continue;
            }
            if entry.cost < dist[pid] {
                dist[pid] = entry.cost;
                parent[pid] = None;
                let heuristic = dist_2d(self.portals[pid].pos, goal);
                open.push(AStarNode {
                    f: entry.cost + heuristic,
                    g: entry.cost,
                    node: entry.portal_id,
                });
            }
        }

        while let Some(top) = open.pop() {
            let cur_idx = top.node as usize;
            if top.g > dist[cur_idx] {
                continue;
            }
            if top.node == goal_node {
                return Some(self.reconstruct_path(goal_node, &parent, top.g));
            }
            if let Some(&exit_cost) = exit_costs.get(&top.node) {
                let candidate = top.g + exit_cost;
                if candidate < dist[portal_count] {
                    dist[portal_count] = candidate;
                    parent[portal_count] = Some((top.node, None));
                    open.push(AStarNode {
                        f: candidate,
                        g: candidate,
                        node: goal_node,
                    });
                }
            }
            let start = self.adj_offsets[cur_idx] as usize;
            let end = self.adj_offsets[cur_idx + 1] as usize;
            for &(next_id, edge_idx) in &self.adj_targets[start..end] {
                let Some(weight) = self.edge_cost_fast(edge_idx, &weights, cost, area_rule) else {
                    continue;
                };
                let candidate = top.g + weight;
                let next_idx = next_id as usize;
                if candidate < dist[next_idx] {
                    dist[next_idx] = candidate;
                    parent[next_idx] = Some((top.node, Some(edge_idx)));
                    let heuristic = dist_2d(self.portals[next_idx].pos, goal);
                    open.push(AStarNode {
                        f: candidate + heuristic,
                        g: candidate,
                        node: next_id,
                    });
                }
            }
        }
        None
    }

    /// Fast inner-loop `edge_cost` using precomputed profile weights.
    #[inline]
    fn edge_cost_fast(
        &self,
        edge_idx: u32,
        weights: &PrecomputedWeights,
        cost: &CostProfile,
        area_rule: Option<&dyn WhpaAreaRule>,
    ) -> Option<f32> {
        let edge = &self.edges[edge_idx as usize];
        if (edge.steep_yd > 0.0 && weights.excl_steep)
            || (edge.swim_yd > 0.0 && weights.excl_swim)
            || (edge.ground_yd > 0.0 && weights.excl_ground)
        {
            return None;
        }
        let mut link_cost_total = 0.0_f32;
        if edge.link_len > 0 {
            let start = edge.link_offset as usize;
            let end = start + usize::from(edge.link_len);
            for &link_id in &self.link_pool[start..end] {
                let seconds = cost.link_time_s(link_id)?;
                link_cost_total += seconds * weights.ref_speed;
            }
        }
        let mut area_penalty = 1.0_f32;
        if let Some(rule) = area_rule {
            if edge.area_len > 0 {
                let start = edge.area_offset as usize;
                let end = start + usize::from(edge.area_len);
                for &area_id in &self.area_pool[start..end] {
                    match rule.area_cost(area_id) {
                        RegionCost::Free => {}
                        RegionCost::Penalty(factor) => {
                            area_penalty = area_penalty.max(factor.get());
                        }
                        RegionCost::Blocked => return None,
                    }
                }
            }
        }
        let surface_cost = edge.ground_yd * weights.c_ground
            + edge.steep_yd * weights.c_steep
            + edge.swim_yd * weights.c_swim
            + edge.indoor_yd * weights.indoor_extra;
        Some(surface_cost * area_penalty + link_cost_total)
    }

    /// Reconstructs the portal sequence and intermediate ADTs from the A* parent table.
    fn reconstruct_path(
        &self,
        goal_node: u32,
        parent: &[Option<(u32, Option<u32>)>],
        total_cost: f32,
    ) -> WhpaPath {
        let mut steps = Vec::new();
        let Some((mut cur, _)) = parent[goal_node as usize] else {
            return WhpaPath {
                steps,
                corridor_adts: Vec::new(),
                total_cost,
            };
        };
        loop {
            if let Some((prev, Some(edge_idx))) = parent[cur as usize] {
                let via_adt = self.edges[edge_idx as usize].adt;
                steps.push(WhpaStep {
                    portal_id: cur,
                    via_edge: Some(edge_idx),
                    via_adt: Some(via_adt),
                });
                cur = prev;
            } else {
                steps.push(WhpaStep {
                    portal_id: cur,
                    via_edge: None,
                    via_adt: None,
                });
                break;
            }
        }
        steps.reverse();
        let mut corridor_adts = Vec::new();
        for step in &steps {
            if let Some(adt) = step.via_adt {
                if corridor_adts.last() != Some(&adt) {
                    corridor_adts.push(adt);
                }
            }
        }
        WhpaPath {
            steps,
            corridor_adts,
            total_cost,
        }
    }

    /// Heap bytes held by the graph.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.adts.capacity() * size_of::<WhpaAdt>()
            + self.portals.capacity() * size_of::<WhpaPortal>()
            + self.edges.capacity() * size_of::<PackedEdge>()
            + self.link_pool.capacity() * size_of::<u32>()
            + self.area_pool.capacity() * size_of::<u32>()
            + self.adj_offsets.capacity() * size_of::<u32>()
            + self.adj_targets.capacity() * size_of::<(u32, u32)>()
            + self.adt_portal_offsets.capacity() * size_of::<u32>()
            + self.adt_portal_ids.capacity() * size_of::<u32>()
    }
}

/// Profile weights hoisted once before [`WhpaGraph::search`] for `O(1)` inner-loop edge pricing.
#[derive(Clone, Copy, Debug)]
struct PrecomputedWeights {
    excl_steep: bool,
    excl_swim: bool,
    excl_ground: bool,
    c_ground: f32,
    c_steep: f32,
    c_swim: f32,
    indoor_extra: f32,
    ref_speed: f32,
}

impl PrecomputedWeights {
    fn from_profile(cost: &CostProfile) -> Self {
        Self {
            excl_steep: cost.is_excluded(SurfaceArea::Steep),
            excl_swim: cost.is_excluded(SurfaceArea::DeepWater),
            excl_ground: cost.is_excluded(SurfaceArea::Ground),
            c_ground: cost.area_cost(SurfaceArea::Ground).unwrap_or(1.0),
            c_steep: cost.area_cost(SurfaceArea::Steep).unwrap_or(1.0),
            c_swim: cost.area_cost(SurfaceArea::DeepWater).unwrap_or(1.0),
            indoor_extra: (cost.indoor_factor() - 1.0).max(0.0),
            ref_speed: cost.ref_speed_yd_s(),
        }
    }
}

/// Min-heap state for deterministic A* search.
#[derive(Clone, Copy, Debug)]
struct AStarNode {
    f: f32,
    g: f32,
    node: u32,
}

impl PartialEq for AStarNode {
    fn eq(&self, other: &Self) -> bool {
        self.f.to_bits() == other.f.to_bits()
            && self.g.to_bits() == other.g.to_bits()
            && self.node == other.node
    }
}

impl Eq for AStarNode {}

impl Ord for AStarNode {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .f
            .total_cmp(&self.f)
            .then_with(|| other.g.total_cmp(&self.g))
            .then_with(|| other.node.cmp(&self.node))
    }
}

impl PartialOrd for AStarNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Reads the ADT record section of a `WHPA` v1 file.
fn read_whpa_adts(reader: &mut ByteReader<'_>, count: usize) -> Result<Vec<WhpaAdt>, NavError> {
    let mut adts = Vec::with_capacity(count);
    let mut prev: Option<(u8, u8)> = None;
    for _ in 0..count {
        let ax = reader.u8()?;
        let ay = reader.u8()?;
        if reader.u16()? != 0 {
            return Err(NavError::BadLayout("whpa ADT reserved field"));
        }
        let adt = AdtKey::new(ax, ay).map_err(|_| NavError::BadLayout("whpa ADT index"))?;
        let key = adt_order(adt);
        if prev.is_some_and(|before| before >= key) {
            return Err(NavError::BadLayout("whpa ADTs unsorted or repeated"));
        }
        prev = Some(key);
        let sha256 = reader.array()?;
        adts.push(WhpaAdt { adt, sha256 });
    }
    Ok(adts)
}

/// Reads the portal record section of a `WHPA` v1 file.
fn read_whpa_portals(
    reader: &mut ByteReader<'_>,
    count: usize,
) -> Result<Vec<WhpaPortal>, NavError> {
    let mut portals = Vec::with_capacity(count);
    for _ in 0..count {
        let first_col = reader.u8()?;
        let first_row = reader.u8()?;
        let second_col = reader.u8()?;
        let second_row = reader.u8()?;
        let adt_a =
            AdtKey::new(first_col, first_row).map_err(|_| NavError::BadLayout("whpa ADT index"))?;
        let adt_b = AdtKey::new(second_col, second_row)
            .map_err(|_| NavError::BadLayout("whpa ADT index"))?;
        let pos = WorldPoint {
            x: reader.f32()?,
            y: reader.f32()?,
            z: reader.f32()?,
        };
        let width_yd = reader.f32()?;
        let island = reader.u32()?;
        let area = SurfaceArea::from_id(reader.u8()?)?;
        if reader.array::<3>()? != [0u8; 3] {
            return Err(NavError::BadLayout("whpa portal reserved field"));
        }
        if !is_point_finite(pos) || !is_non_neg_finite(width_yd) {
            return Err(NavError::BadLayout("whpa portal geometry"));
        }
        portals.push(WhpaPortal {
            adt_a,
            adt_b,
            pos,
            width_yd,
            island,
            area,
        });
    }
    Ok(portals)
}

/// Reads the edge record section of a `WHPA` v1 file.
fn read_whpa_edges(
    reader: &mut ByteReader<'_>,
    count: usize,
    adts: &[WhpaAdt],
    portal_count: usize,
    link_pool_count: usize,
    area_pool_count: usize,
) -> Result<Vec<PackedEdge>, NavError> {
    let mut edges = Vec::with_capacity(count);
    let mut expected_link_off: usize = 0;
    let mut expected_area_off: usize = 0;
    for _ in 0..count {
        let from_portal = reader.u32()?;
        let to_portal = reader.u32()?;
        let ax = reader.u8()?;
        let ay = reader.u8()?;
        let flags = reader.u8()?;
        let reserved = reader.u8()?;
        let ground_yd = reader.f32()?;
        let steep_yd = reader.f32()?;
        let swim_yd = reader.f32()?;
        let indoor_yd = reader.f32()?;
        let link_offset = reader.u32()?;
        let link_len = reader.u16()?;
        let area_len = reader.u16()?;
        let area_offset = reader.u32()?;
        let reserved2 = reader.u32()?;

        if reserved != 0 || reserved2 != 0 {
            return Err(NavError::BadLayout("whpa edge reserved field"));
        }
        if flags & !EDGE_FLAG_BIDIRECTIONAL != 0 {
            return Err(NavError::BadLayout("whpa edge unknown flags"));
        }
        let adt = AdtKey::new(ax, ay).map_err(|_| NavError::BadLayout("whpa ADT index"))?;
        if adts
            .binary_search_by_key(&adt_order(adt), |entry| adt_order(entry.adt))
            .is_err()
        {
            return Err(NavError::BadLayout("whpa edge ADT not in table"));
        }
        let valid_portals = (from_portal as usize) < portal_count
            && (to_portal as usize) < portal_count
            && from_portal != to_portal;
        if !valid_portals {
            return Err(NavError::BadLayout("whpa edge portal index"));
        }
        let valid_dists = is_non_neg_finite(ground_yd)
            && is_non_neg_finite(steep_yd)
            && is_non_neg_finite(swim_yd)
            && is_non_neg_finite(indoor_yd);
        if !valid_dists {
            return Err(NavError::BadLayout("whpa edge distance"));
        }
        if link_offset as usize != expected_link_off
            || expected_link_off + usize::from(link_len) > link_pool_count
        {
            return Err(NavError::BadLayout("whpa link pool range"));
        }
        expected_link_off += usize::from(link_len);
        if area_offset as usize != expected_area_off
            || expected_area_off + usize::from(area_len) > area_pool_count
        {
            return Err(NavError::BadLayout("whpa area pool range"));
        }
        expected_area_off += usize::from(area_len);

        edges.push(PackedEdge {
            from_portal,
            to_portal,
            adt,
            bidirectional: flags & EDGE_FLAG_BIDIRECTIONAL != 0,
            ground_yd,
            steep_yd,
            swim_yd,
            indoor_yd,
            link_offset,
            link_len,
            area_offset,
            area_len,
        });
    }
    if expected_link_off != link_pool_count || expected_area_off != area_pool_count {
        return Err(NavError::BadLayout("whpa pool unused tail"));
    }
    Ok(edges)
}

// ---------------------------------------------------------------------------------------------------------------
// Baking: border portal extraction and intra-ADT edge computation

/// Coarse surface class used to split border runs at shoreline / steep transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PortalCategory {
    Land,
    Steep,
    Swim,
}

/// Whether `area` is walkable for hierarchical portals.
fn is_portal_walkable(area: SurfaceArea) -> bool {
    !matches!(
        area,
        SurfaceArea::Hazard | SurfaceArea::Impassable | SurfaceArea::Fatigue
    )
}

/// Classifies a pair of linked border areas into a [`PortalCategory`] and representative [`SurfaceArea`].
fn classify_border_areas(a: SurfaceArea, b: SurfaceArea) -> (PortalCategory, SurfaceArea) {
    if a == SurfaceArea::DeepWater || b == SurfaceArea::DeepWater {
        (PortalCategory::Swim, SurfaceArea::DeepWater)
    } else if a == SurfaceArea::Steep || b == SurfaceArea::Steep {
        (PortalCategory::Steep, SurfaceArea::Steep)
    } else if a == SurfaceArea::ShallowWater || b == SurfaceArea::ShallowWater {
        (PortalCategory::Land, SurfaceArea::ShallowWater)
    } else {
        (PortalCategory::Land, SurfaceArea::Ground)
    }
}

/// Linear height interpolation along a [`BorderEdge`] at border-axis position `pos`.
fn edge_height_at(edge: &BorderEdge, pos: f32) -> f32 {
    let span = edge.high[0] - edge.low[0];
    if span <= 0.0 {
        edge.low[1]
    } else {
        edge.low[1] + (edge.high[1] - edge.low[1]) * ((pos - edge.low[0]) / span).clamp(0.0, 1.0)
    }
}

/// One linked border segment along a shared cardinal ADT border.
#[derive(Clone, Copy, Debug)]
struct BorderSegment {
    island: u32,
    category: PortalCategory,
    area: SurfaceArea,
    coord: f32,
    along_lo: f32,
    along_hi: f32,
    z_lo: f32,
    z_hi: f32,
}

impl BorderSegment {
    /// Interpolated height at border-axis position `pos`.
    fn z_at(&self, pos: f32) -> f32 {
        let span = self.along_hi - self.along_lo;
        if span <= 0.0 {
            self.z_lo
        } else {
            self.z_lo + (self.z_hi - self.z_lo) * ((pos - self.along_lo) / span).clamp(0.0, 1.0)
        }
    }
}

/// A contiguous run of [`BorderSegment`]s grouped into one or more portals.
struct PortalRun {
    island: u32,
    category: PortalCategory,
    area: SurfaceArea,
    min_along: f32,
    max_along: f32,
    end_z: f32,
    segments: Vec<BorderSegment>,
}

/// Builds a small [`NavWorld`] holding exactly `files` resident.
fn build_local_world(
    map_id: u32,
    settings: &NavSettings,
    files: &[(AdtKey, &[u8])],
) -> Result<NavWorld, NavError> {
    let islands = IslandTable::single_island(map_id, files)?;
    let mut baked = Vec::with_capacity(files.len());
    let mut heights: Option<(f32, f32)> = None;
    for &(adt, bytes) in files {
        let parsed = parse_wnav(bytes)?;
        if parsed.header.map_id != map_id {
            return Err(NavError::WrongMap);
        }
        if parsed.header.adt != adt {
            return Err(NavError::WrongAdt);
        }
        let matches_settings = parsed.header.k == settings.subtiles_per_adt
            && parsed.header.settings_hash == settings.settings_hash();
        if !matches_settings {
            return Err(NavError::SettingsMismatch);
        }
        let mut subtiles = Vec::with_capacity(parsed.records.len());
        for record in &parsed.records {
            subtiles.push((record.sc, record.sr));
            heights = Some(match heights {
                Some((low, high)) => (low.min(record.z_min), high.max(record.z_max)),
                None => (record.z_min, record.z_max),
            });
        }
        baked.push(BakedAdtSpec {
            adt,
            sha256: sha256(bytes),
            subtiles,
        });
    }
    let (z_min, z_max) = heights.unwrap_or((0.0, 0.0));
    let spec = WorldSpec {
        map_id,
        settings: *settings,
        generation: Generation(0),
        z_min,
        z_max,
        baked,
        islands,
    };
    let mut world = NavWorld::new(spec)?;
    for &(adt, bytes) in files {
        let prepared = world.prepare(adt, bytes.to_vec())?;
        world.commit(prepared)?;
    }
    Ok(world)
}

/// Extracts all walkable portals across the shared cardinal border of `adt_a` and `adt_b`.
///
/// `adt_b` must be either the east neighbour `(adt_a.ax + 1, adt_a.ay)` or the south neighbour
/// `(adt_a.ax, adt_a.ay + 1)`. Pure and stateless so `cli` can run it in parallel per border pair with `rayon`.
///
/// # Errors
/// `NavError::InvalidArgument` when `adt_a` and `adt_b` are not an east or south cardinal pair;
/// `NavError::InvalidSettings`, `NavError::WrongMap`, `NavError::WrongAdt`, `NavError::SettingsMismatch`,
/// `NavError::BadLayout` or `NavError::Library` for invalid `WNAV` inputs or missing island records.
pub fn extract_border_portals(
    map_id: u32,
    settings: &NavSettings,
    islands: &IslandTable,
    adt_a: AdtKey,
    wnav_a: &[u8],
    adt_b: AdtKey,
    wnav_b: &[u8],
) -> Result<BorderPortals, NavError> {
    settings.validate()?;
    let is_east = adt_b.ax == adt_a.ax.saturating_add(1) && adt_b.ay == adt_a.ay && adt_a.ax < 63;
    let is_south = adt_b.ay == adt_a.ay.saturating_add(1) && adt_b.ax == adt_a.ax && adt_a.ay < 63;
    if !(is_east || is_south) {
        return Err(NavError::InvalidArgument(
            "adt_b must be the east or south neighbour of adt_a",
        ));
    }
    let world = build_local_world(map_id, settings, &[(adt_a, wnav_a), (adt_b, wnav_b)])?;
    let k = settings.subtiles_per_adt;
    let bias = settings.surface_bias_yd();
    let climb = f32::from(settings.climb_cells) * settings.cell_height_yd;
    let (side_a, side_b) = if is_east { (4u8, 0u8) } else { (6u8, 2u8) };

    let mut segments = Vec::new();
    for slot in 0..k {
        let (sub_a, sub_b) = if is_east {
            (
                SubtileKey {
                    adt: adt_a,
                    sc: k - 1,
                    sr: slot,
                },
                SubtileKey {
                    adt: adt_b,
                    sc: 0,
                    sr: slot,
                },
            )
        } else {
            (
                SubtileKey {
                    adt: adt_a,
                    sc: slot,
                    sr: k - 1,
                },
                SubtileKey {
                    adt: adt_b,
                    sc: slot,
                    sr: 0,
                },
            )
        };
        let (Ok(tile_a), Ok(tile_b)) = (
            world.border_tile(sub_a, side_a),
            world.border_tile(sub_b, side_b),
        ) else {
            continue;
        };
        collect_subtile_border_segments(
            &world,
            islands,
            sub_a,
            &tile_a,
            sub_b,
            &tile_b,
            bias,
            &mut segments,
        )?;
    }

    let portals = group_segments_into_portals(segments, is_east, climb);
    Ok(BorderPortals {
        adt_a,
        adt_b,
        portals,
    })
}

/// Collects linked walkable border segments across one adjacent sub-tile pair.
#[allow(
    clippy::too_many_arguments,
    reason = "border segment extraction pairs two resident sub-tiles with shared world and island context"
)]
fn collect_subtile_border_segments(
    world: &NavWorld,
    islands: &IslandTable,
    sub_a: SubtileKey,
    tile_a: &crate::world::BorderTile,
    sub_b: SubtileKey,
    tile_b: &crate::world::BorderTile,
    bias: f32,
    out: &mut Vec<BorderSegment>,
) -> Result<(), NavError> {
    for edge_a in &tile_a.edges {
        let area_a = world.poly_area(sub_a, edge_a.poly)?;
        if !is_portal_walkable(area_a) {
            continue;
        }
        let island = islands
            .island(sub_a, edge_a.poly)
            .ok_or(NavError::BadLayout("islands"))?;
        for &(target_slot, target_poly) in &edge_a.linked_to {
            if target_slot != tile_b.slot {
                continue;
            }
            let area_b = world.poly_area(sub_b, target_poly)?;
            if !is_portal_walkable(area_b) {
                continue;
            }
            let (category, area) = classify_border_areas(area_a, area_b);
            for edge_b in tile_b
                .edges
                .iter()
                .filter(|candidate| candidate.poly == target_poly)
            {
                let start = edge_a.low[0].max(edge_b.low[0]);
                let end = edge_a.high[0].min(edge_b.high[0]);
                if end - start < MIN_BORDER_OVERLAP_YD {
                    continue;
                }
                let z_lo =
                    f32::midpoint(edge_height_at(edge_a, start), edge_height_at(edge_b, start))
                        - bias;
                let z_hi =
                    f32::midpoint(edge_height_at(edge_a, end), edge_height_at(edge_b, end)) - bias;
                out.push(BorderSegment {
                    island,
                    category,
                    area,
                    coord: f32::midpoint(edge_a.coord, edge_b.coord),
                    along_lo: start,
                    along_hi: end,
                    z_lo,
                    z_hi,
                });
            }
        }
    }
    Ok(())
}

/// Groups border segments into contiguous runs and splits wide runs into evenly spaced portals.
fn group_segments_into_portals(
    mut segments: Vec<BorderSegment>,
    is_east: bool,
    climb: f32,
) -> Vec<ExtractedPortal> {
    segments.sort_by(|a, b| {
        a.along_lo
            .total_cmp(&b.along_lo)
            .then_with(|| a.z_lo.total_cmp(&b.z_lo))
            .then_with(|| a.along_hi.total_cmp(&b.along_hi))
            .then_with(|| a.island.cmp(&b.island))
            .then_with(|| a.category.cmp(&b.category))
    });

    let z_tol = (climb * 2.0).max(0.5);
    let mut runs: Vec<PortalRun> = Vec::new();
    for seg in segments {
        let best = runs
            .iter()
            .enumerate()
            .filter(|(_, run)| {
                run.island == seg.island
                    && run.category == seg.category
                    && seg.along_lo <= run.max_along + PORTAL_MERGE_GAP_YD
                    && (seg.z_lo - run.end_z).abs() <= z_tol
            })
            .min_by(|(_, left), (_, right)| {
                (seg.z_lo - left.end_z)
                    .abs()
                    .total_cmp(&(seg.z_lo - right.end_z).abs())
            })
            .map(|(idx, _)| idx);

        if let Some(idx) = best {
            let run = &mut runs[idx];
            if seg.along_hi >= run.max_along {
                run.max_along = seg.along_hi;
                run.end_z = seg.z_hi;
            }
            run.segments.push(seg);
        } else {
            runs.push(PortalRun {
                island: seg.island,
                category: seg.category,
                area: seg.area,
                min_along: seg.along_lo,
                max_along: seg.along_hi,
                end_z: seg.z_hi,
                segments: vec![seg],
            });
        }
    }

    let mut portals = Vec::new();
    for run in runs {
        let width = run.max_along - run.min_along;
        if width < MIN_PORTAL_WIDTH_YD {
            continue;
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "width is at most TILE_YD (533.33 yd), so parts is at most 5"
        )]
        let parts = ((width / MAX_PORTAL_SPAN_YD).ceil() as usize).max(1);
        #[allow(clippy::cast_precision_loss, reason = "parts is at most 5")]
        let step = width / (parts as f32);
        for part in 0..parts {
            #[allow(clippy::cast_precision_loss, reason = "part is at most 4")]
            let sub_lo = run.min_along + (part as f32) * step;
            let mid = sub_lo + 0.5 * step;
            let sample = sample_run_at(&run.segments, mid);
            let pos = if is_east {
                WorldPoint {
                    x: clean_zero(mid),
                    y: clean_zero(sample.0),
                    z: clean_zero(sample.1),
                }
            } else {
                WorldPoint {
                    x: clean_zero(sample.0),
                    y: clean_zero(mid),
                    z: clean_zero(sample.1),
                }
            };
            portals.push(ExtractedPortal {
                pos,
                width_yd: clean_zero(step),
                island: run.island,
                area: run.area,
            });
        }
    }

    portals.sort_by(|a, b| {
        a.pos
            .x
            .total_cmp(&b.pos.x)
            .then_with(|| a.pos.y.total_cmp(&b.pos.y))
            .then_with(|| a.pos.z.total_cmp(&b.pos.z))
            .then_with(|| a.island.cmp(&b.island))
            .then_with(|| (a.area as u8).cmp(&(b.area as u8)))
    });
    portals
}

/// Samples `(coord, z)` of the segment in `segments` containing `mid` (or closest to `mid`).
fn sample_run_at(segments: &[BorderSegment], mid: f32) -> (f32, f32) {
    let best = segments
        .iter()
        .min_by(|a, b| {
            let da = if mid < a.along_lo {
                a.along_lo - mid
            } else if mid > a.along_hi {
                mid - a.along_hi
            } else {
                0.0
            };
            let db = if mid < b.along_lo {
                b.along_lo - mid
            } else if mid > b.along_hi {
                mid - b.along_hi
            } else {
                0.0
            };
            da.total_cmp(&db)
        })
        .copied();
    match best {
        Some(seg) => (seg.coord, seg.z_at(mid)),
        None => (0.0, 0.0),
    }
}

/// 2D horizontal Euclidean distance between two frame F points.
fn dist_2d(a: WorldPoint, b: WorldPoint) -> f32 {
    (b.x - a.x).hypot(b.y - a.y)
}

/// 3D Euclidean distance between two frame F points.
fn dist_3d(a: WorldPoint, b: WorldPoint) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let dz = b.z - a.z;
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// Nudges a border portal position slightly inside `adt` so single-ADT snaps land reliably inside `adt`.
fn inset_into_adt(pos: WorldPoint, adt: AdtKey) -> WorldPoint {
    let bounds = adt.bounds();
    #[allow(
        clippy::cast_possible_truncation,
        reason = "ADT bounds are well within f32 range"
    )]
    let (min_x, max_x, min_y, max_y) = (
        bounds.min_x as f32,
        bounds.max_x as f32,
        bounds.min_y as f32,
        bounds.max_y as f32,
    );
    let x = if (pos.x - min_x).abs() <= PORTAL_SNAP_INSET_YD {
        min_x + PORTAL_SNAP_INSET_YD
    } else if (pos.x - max_x).abs() <= PORTAL_SNAP_INSET_YD {
        max_x - PORTAL_SNAP_INSET_YD
    } else {
        pos.x
    };
    let y = if (pos.y - min_y).abs() <= PORTAL_SNAP_INSET_YD {
        min_y + PORTAL_SNAP_INSET_YD
    } else if (pos.y - max_y).abs() <= PORTAL_SNAP_INSET_YD {
        max_y - PORTAL_SNAP_INSET_YD
    } else {
        pos.y
    };
    WorldPoint { x, y, z: pos.z }
}

/// Builds a baking [`CostProfile`] for intra-ADT edge extraction.
fn bake_profile(
    avoid_steep: bool,
    ground_speed: f32,
    indoor_factor: f32,
    adt_links: &[u32],
) -> Result<CostProfile, NavError> {
    let mut costs = [1.0_f32; 9];
    costs[SurfaceArea::DeepWater as usize] = (ground_speed / BAKE_SWIM_SPEED_YD_S).max(1.0);
    costs[SurfaceArea::Steep as usize] = BAKE_STEEP_COST;
    let mut excluded = AreaSet::default()
        .with(SurfaceArea::Hazard)
        .with(SurfaceArea::Fatigue)
        .with(SurfaceArea::Impassable);
    if avoid_steep {
        excluded = excluded.with(SurfaceArea::Steep);
    }
    let mut links: Vec<(u32, f32)> = adt_links
        .iter()
        .copied()
        .map(|id| (id, BAKE_ELEVATOR_TIME_S))
        .collect();
    links.sort_unstable_by_key(|entry| entry.0);
    links.dedup_by_key(|entry| entry.0);
    CostProfile::new(costs, excluded, ground_speed, links, indoor_factor)
}

/// Summarized breakdown of a single intra-ADT Detour path.
#[derive(Clone, Debug)]
struct EdgeBreakdown {
    ground_yd: f32,
    steep_yd: f32,
    swim_yd: f32,
    indoor_yd: f32,
    elevator_link_ids: Vec<u32>,
    crossed_area_ids: Vec<u32>,
}

impl EdgeBreakdown {
    /// Extracts surface distances, elevator link ids and crossed `MCNK` area ids from `corners`.
    fn from_corners(corners: &[PathCorner], areas: &dyn AreaLookup) -> Self {
        let mut ground_yd = 0.0_f32;
        let mut steep_yd = 0.0_f32;
        let mut swim_yd = 0.0_f32;
        let mut indoor_yd = 0.0_f32;
        let mut link_set = BTreeSet::new();
        let mut area_set = BTreeSet::new();

        for pair in corners.windows(2) {
            let from = &pair[0];
            let to = &pair[1];
            if let Some(link_id) = from.link_id {
                link_set.insert(link_id);
                continue;
            }
            let len = dist_3d(from.point, to.point);
            match from.area {
                SurfaceArea::Steep => steep_yd += len,
                SurfaceArea::DeepWater | SurfaceArea::Fatigue => swim_yd += len,
                SurfaceArea::Ground
                | SurfaceArea::ShallowWater
                | SurfaceArea::Elevator
                | SurfaceArea::Impassable
                | SurfaceArea::Hazard => ground_yd += len,
            }
            if from.indoor {
                indoor_yd += len;
            }
            sample_areas_along(from.point, to.point, areas, &mut area_set);
        }

        Self {
            ground_yd: clean_zero(ground_yd),
            steep_yd: clean_zero(steep_yd),
            swim_yd: clean_zero(swim_yd),
            indoor_yd: clean_zero(indoor_yd),
            elevator_link_ids: link_set.into_iter().collect(),
            crossed_area_ids: area_set.into_iter().collect(),
        }
    }

    /// Whether two breakdowns are close enough to deduplicate as the same edge.
    fn approx_eq(&self, other: &Self) -> bool {
        (self.ground_yd - other.ground_yd).abs() <= ALT_EDGE_EPS_YD
            && (self.steep_yd - other.steep_yd).abs() <= ALT_EDGE_EPS_YD
            && (self.swim_yd - other.swim_yd).abs() <= ALT_EDGE_EPS_YD
            && (self.indoor_yd - other.indoor_yd).abs() <= ALT_EDGE_EPS_YD
            && self.elevator_link_ids == other.elevator_link_ids
            && self.crossed_area_ids == other.crossed_area_ids
    }

    /// Converts the breakdown into a [`WhpaEdge`].
    fn into_edge(
        self,
        from_portal: u32,
        to_portal: u32,
        adt: AdtKey,
        bidirectional: bool,
    ) -> WhpaEdge {
        WhpaEdge {
            from_portal,
            to_portal,
            adt,
            bidirectional,
            ground_yd: self.ground_yd,
            steep_yd: self.steep_yd,
            swim_yd: self.swim_yd,
            indoor_yd: self.indoor_yd,
            elevator_link_ids: self.elevator_link_ids,
            crossed_area_ids: self.crossed_area_ids,
        }
    }
}

/// Samples non-zero `MCNK` area ids along segment `a -> b` every [`AREA_SAMPLE_STEP_YD`] yards.
fn sample_areas_along(
    a: WorldPoint,
    b: WorldPoint,
    areas: &dyn AreaLookup,
    out: &mut BTreeSet<u32>,
) {
    let horiz = dist_2d(a, b);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "segment inside a single 533 yd ADT has at most ~50 samples"
    )]
    let steps = ((horiz / AREA_SAMPLE_STEP_YD).ceil() as usize).max(1);
    #[allow(clippy::cast_precision_loss, reason = "steps is small")]
    let denom = steps as f32;
    for step in 0..=steps {
        #[allow(clippy::cast_precision_loss, reason = "step is small")]
        let frac = (step as f32) / denom;
        let x = a.x + (b.x - a.x) * frac;
        let y = a.y + (b.y - a.y) * frac;
        if let Some(area_id) = areas.area_at(x, y) {
            if area_id != 0 && area_id != u32::MAX {
                out.insert(area_id);
            }
        }
    }
}

/// Runs one intra-ADT Detour path query and returns its [`EdgeBreakdown`] when complete.
fn query_breakdown(
    query: &mut crate::query::NavQuery<'_>,
    from: &crate::query::Snap,
    to: &crate::query::Snap,
    profile: &CostProfile,
    areas: &dyn AreaLookup,
) -> Result<Option<EdgeBreakdown>, NavError> {
    match query.path(from, to, profile, None)? {
        PathOutcome::Complete { corners, .. } => {
            Ok(Some(EdgeBreakdown::from_corners(&corners, areas)))
        }
        PathOutcome::NeedAdts(_) | PathOutcome::Incomplete { .. } => Ok(None),
    }
}

/// Computes all intra-ADT hierarchical edges between `portals` of one baked ADT.
///
/// Pure and stateless: `cli` calls this in parallel across all baked ADTs using `rayon`. For every portal pair on the
/// same island:
/// - Computes the primary walk path (`base` profile).
/// - If the primary path uses steep polygons, also computes an `avoidSteep` alternate so `avoidSteep` queries never
///   lose connectivity when a flat detour exists inside the ADT.
/// - If the primary path swims or crosses indoor polygons, also computes a mounted (`mount100`) alternate so mounted
///   profiles can avoid lakes or buildings when a land/outdoor detour exists inside the ADT.
/// - When the ADT holds curated elevator links, checks both directions so one-way lifts remain directed.
///
/// # Arguments
/// - `map_id`: map id.
/// - `settings`: bake settings of `wnav`.
/// - `adt`: the ADT cluster.
/// - `wnav`: bytes of the ADT's `WNAV` file.
/// - `adt_links`: curated elevator link ids present in `adt`.
/// - `portals`: `(portal_id, pos, island)` of every portal incident to `adt`.
/// - `areas`: chunk area lookup for `crossed_area_ids`.
///
/// # Errors
/// `NavError::InvalidSettings`, `NavError::WrongMap`, `NavError::WrongAdt`, `NavError::SettingsMismatch`,
/// `NavError::BadLayout` or `NavError::Library` for invalid `WNAV` inputs.
#[allow(
    clippy::too_many_lines,
    reason = "single cohesive per-ADT edge extraction pipeline snapping portals and querying base plus alternates"
)]
pub fn build_adt_edges(
    map_id: u32,
    settings: &NavSettings,
    adt: AdtKey,
    wnav: &[u8],
    adt_links: &[u32],
    portals: &[(u32, WorldPoint, u32)],
    areas: &dyn AreaLookup,
) -> Result<Vec<WhpaEdge>, NavError> {
    settings.validate()?;
    if portals.len() < 2 {
        return Ok(Vec::new());
    }
    let world = build_local_world(map_id, settings, &[(adt, wnav)])?;
    let mut query = world.query(QUERY_NODES_LARGE)?;

    let base_profile = bake_profile(false, BAKE_WALK_SPEED_YD_S, 1.0, adt_links)?;
    let no_steep_profile = bake_profile(true, BAKE_WALK_SPEED_YD_S, 1.0, adt_links)?;
    let mount_profile = bake_profile(false, BAKE_MOUNT_SPEED_YD_S, 2.0, adt_links)?;

    let climb = f32::from(settings.climb_cells) * settings.cell_height_yd;
    let snap_z = (climb * 2.0).max(2.0);

    let mut ordered = portals.to_vec();
    ordered.sort_by_key(|entry| entry.0);

    let mut base_snaps = Vec::with_capacity(ordered.len());
    let mut no_steep_snaps = Vec::with_capacity(ordered.len());
    for &(_, pos, _) in &ordered {
        let inset = inset_into_adt(pos, adt);
        let base_snap = match query.snap(inset, 2.0, snap_z, &base_profile, None)? {
            Some(found) => Some(found),
            None => query.snap(inset, 4.0, snap_z * 2.0, &base_profile, None)?,
        };
        let flat_snap = query.snap(inset, 2.0, snap_z, &no_steep_profile, None)?;
        base_snaps.push(base_snap);
        no_steep_snaps.push(flat_snap);
    }

    let check_reverse = !adt_links.is_empty();
    let mut edges = Vec::new();
    for i in 0..ordered.len() {
        let (id_i, _, island_i) = ordered[i];
        let Some(ref snap_i) = base_snaps[i] else {
            continue;
        };
        for j in (i + 1)..ordered.len() {
            let (id_j, _, island_j) = ordered[j];
            if island_i != island_j {
                continue;
            }
            let Some(ref snap_j) = base_snaps[j] else {
                continue;
            };
            let forward = query_breakdown(&mut query, snap_i, snap_j, &base_profile, areas)?;
            let reverse = if check_reverse {
                query_breakdown(&mut query, snap_j, snap_i, &base_profile, areas)?
            } else {
                None
            };

            let mut emitted_primary: Vec<EdgeBreakdown> = Vec::new();
            match (forward, reverse) {
                (Some(fwd), Some(rev)) if fwd.approx_eq(&rev) => {
                    emitted_primary.push(fwd.clone());
                    edges.push(fwd.into_edge(id_i, id_j, adt, true));
                }
                (Some(fwd), Some(rev)) => {
                    emitted_primary.push(fwd.clone());
                    edges.push(fwd.into_edge(id_i, id_j, adt, false));
                    edges.push(rev.into_edge(id_j, id_i, adt, false));
                }
                (Some(fwd), None) => {
                    let is_bidir = !check_reverse;
                    emitted_primary.push(fwd.clone());
                    edges.push(fwd.into_edge(id_i, id_j, adt, is_bidir));
                }
                (None, Some(rev)) => {
                    edges.push(rev.into_edge(id_j, id_i, adt, false));
                }
                (None, None) => continue,
            }

            let needs_no_steep = emitted_primary.iter().any(|b| b.steep_yd > 0.0);
            if needs_no_steep {
                if let (Some(flat_i), Some(flat_j)) = (&no_steep_snaps[i], &no_steep_snaps[j]) {
                    if let Some(alt) =
                        query_breakdown(&mut query, flat_i, flat_j, &no_steep_profile, areas)?
                    {
                        if !emitted_primary.iter().any(|seen| seen.approx_eq(&alt)) {
                            let bidir = alt.elevator_link_ids.is_empty();
                            emitted_primary.push(alt.clone());
                            edges.push(alt.into_edge(id_i, id_j, adt, bidir));
                        }
                    }
                }
            }

            let needs_mount = emitted_primary
                .iter()
                .any(|b| b.swim_yd > 0.0 || b.indoor_yd > 0.0);
            if needs_mount {
                if let Some(alt) =
                    query_breakdown(&mut query, snap_i, snap_j, &mount_profile, areas)?
                {
                    if !emitted_primary.iter().any(|seen| seen.approx_eq(&alt)) {
                        let bidir = alt.elevator_link_ids.is_empty();
                        edges.push(alt.into_edge(id_i, id_j, adt, bidir));
                    }
                }
            }
        }
    }
    Ok(edges)
}

/// Builds a complete [`WhpaGraph`] sequentially from staged `WNAV` bytes and an [`IslandTable`].
///
/// Uses the exact same portal extraction and per-ADT edge building functions that `cli` runs in parallel with
/// `rayon`, guaranteeing byte-for-byte identical output.
///
/// # Arguments
/// - `map_id`: map id.
/// - `settings`: bake settings.
/// - `islands`: map-wide island table.
/// - `adts`: baked ADTs and their `WNAV` SHA-256 digests (any order).
/// - `cross_links`: curated off-mesh links whose ends sit in different baked ADTs.
/// - `adt_links`: per-ADT curated link id lists.
/// - `bytes`: reader for staged `WNAV` files.
/// - `areas`: chunk area lookup for `crossed_area_ids`.
///
/// # Errors
/// `NavError::InvalidSettings`, `NavError::InvalidArgument`, `NavError::HashMismatch`, and the errors of
/// [`extract_border_portals`], [`build_adt_edges`] and [`WhpaGraph::from_parts`].
#[allow(
    clippy::too_many_arguments,
    reason = "sequential builder mirroring the parallel CLI stage inputs for determinism tests"
)]
pub fn build_whpa(
    map_id: u32,
    settings: &NavSettings,
    islands: &IslandTable,
    adts: &[(AdtKey, [u8; 32])],
    cross_links: &[CrossAdtLink],
    adt_links: &[(AdtKey, Vec<u32>)],
    bytes: &dyn AdtBytes,
    areas: &dyn AreaLookup,
) -> Result<WhpaGraph, NavError> {
    settings.validate()?;
    let mut ordered: Vec<(AdtKey, [u8; 32])> = adts.to_vec();
    ordered.sort_by_key(|entry| adt_order(entry.0));
    if ordered.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(NavError::InvalidArgument("duplicate ADT"));
    }

    let mut file_map: BTreeMap<AdtKey, Vec<u8>> = BTreeMap::new();
    for &(adt, expected) in &ordered {
        let raw = bytes.read(adt)?;
        if sha256(&raw) != expected {
            return Err(NavError::HashMismatch { adt });
        }
        file_map.insert(adt, raw);
    }

    let mut border_results = Vec::new();
    for &(adt, _) in &ordered {
        for next in [
            (adt.ax < 63).then_some(AdtKey {
                ax: adt.ax + 1,
                ay: adt.ay,
            }),
            (adt.ay < 63).then_some(AdtKey {
                ax: adt.ax,
                ay: adt.ay + 1,
            }),
        ]
        .into_iter()
        .flatten()
        {
            if let (Some(raw_a), Some(raw_b)) = (file_map.get(&adt), file_map.get(&next)) {
                border_results.push(extract_border_portals(
                    map_id, settings, islands, adt, raw_a, next, raw_b,
                )?);
            }
        }
    }

    let mut portals = Vec::new();
    let mut edges = Vec::new();
    for bp in border_results {
        for ep in bp.portals {
            portals.push(WhpaPortal {
                adt_a: bp.adt_a,
                adt_b: bp.adt_b,
                pos: ep.pos,
                width_yd: ep.width_yd,
                island: ep.island,
                area: ep.area,
            });
        }
    }

    append_cross_adt_links(
        map_id,
        settings,
        islands,
        cross_links,
        &file_map,
        areas,
        &mut portals,
        &mut edges,
    )?;

    let mut portals_by_adt: BTreeMap<AdtKey, Vec<(u32, WorldPoint, u32)>> = BTreeMap::new();
    for (idx, portal) in portals.iter().enumerate() {
        let pid = u32::try_from(idx).map_err(|_| NavError::BadLayout("whpa portal count"))?;
        portals_by_adt
            .entry(portal.adt_a)
            .or_default()
            .push((pid, portal.pos, portal.island));
        if portal.adt_b != portal.adt_a {
            portals_by_adt
                .entry(portal.adt_b)
                .or_default()
                .push((pid, portal.pos, portal.island));
        }
    }

    let links_map: BTreeMap<AdtKey, &[u32]> = adt_links
        .iter()
        .map(|(adt, ids)| (*adt, ids.as_slice()))
        .collect();

    for &(adt, _) in &ordered {
        let Some(adt_portals) = portals_by_adt.get(&adt) else {
            continue;
        };
        let raw = &file_map[&adt];
        let local_links = links_map.get(&adt).copied().unwrap_or(&[]);
        let adt_edges =
            build_adt_edges(map_id, settings, adt, raw, local_links, adt_portals, areas)?;
        edges.extend(adt_edges);
    }

    let whpa_adts: Vec<WhpaAdt> = ordered
        .into_iter()
        .map(|(adt, sha256)| WhpaAdt { adt, sha256 })
        .collect();
    WhpaGraph::from_parts(map_id, settings.settings_hash(), whpa_adts, portals, edges)
}

/// Appends portal pairs and connecting edges for cross-ADT curated elevator links.
///
/// # Errors
/// `NavError::InvalidSettings`, `NavError::WrongMap`, `NavError::WrongAdt`, `NavError::SettingsMismatch`,
/// `NavError::BadLayout` or `NavError::Library` when snapping a link endpoint against its staged `WNAV` fails.
#[allow(
    clippy::too_many_arguments,
    reason = "helper linking cross-ADT elevators against staged WNAV bytes and island ids"
)]
pub fn append_cross_adt_links(
    map_id: u32,
    settings: &NavSettings,
    islands: &IslandTable,
    cross_links: &[CrossAdtLink],
    wnavs: &BTreeMap<AdtKey, Vec<u8>>,
    areas: &dyn AreaLookup,
    portals: &mut Vec<WhpaPortal>,
    edges: &mut Vec<WhpaEdge>,
) -> Result<(), NavError> {
    let mut sorted = cross_links.to_vec();
    sorted.sort_by_key(|link| link.link_id);
    let profile = bake_profile(false, BAKE_WALK_SPEED_YD_S, 1.0, &[])?;
    for link in sorted {
        if link.adt_a == link.adt_b {
            continue;
        }
        let (Some(raw_a), Some(raw_b)) = (wnavs.get(&link.adt_a), wnavs.get(&link.adt_b)) else {
            continue;
        };
        let island_a = snap_island(
            map_id, settings, islands, link.adt_a, raw_a, link.a, &profile,
        )?;
        let island_b = snap_island(
            map_id, settings, islands, link.adt_b, raw_b, link.b, &profile,
        )?;
        let (Some(island_a), Some(island_b)) = (island_a, island_b) else {
            continue;
        };
        let pa =
            u32::try_from(portals.len()).map_err(|_| NavError::BadLayout("whpa portal count"))?;
        portals.push(WhpaPortal {
            adt_a: link.adt_a,
            adt_b: link.adt_a,
            pos: link.a,
            width_yd: 0.0,
            island: island_a,
            area: SurfaceArea::Elevator,
        });
        let pb =
            u32::try_from(portals.len()).map_err(|_| NavError::BadLayout("whpa portal count"))?;
        portals.push(WhpaPortal {
            adt_a: link.adt_b,
            adt_b: link.adt_b,
            pos: link.b,
            width_yd: 0.0,
            island: island_b,
            area: SurfaceArea::Elevator,
        });
        let mut crossed = BTreeSet::new();
        for pt in [link.a, link.b] {
            if let Some(area_id) = areas.area_at(pt.x, pt.y) {
                if area_id != 0 && area_id != u32::MAX {
                    crossed.insert(area_id);
                }
            }
        }
        edges.push(WhpaEdge {
            from_portal: pa,
            to_portal: pb,
            adt: link.adt_a,
            bidirectional: link.bidirectional,
            ground_yd: 0.0,
            steep_yd: 0.0,
            swim_yd: 0.0,
            indoor_yd: 0.0,
            elevator_link_ids: vec![link.link_id],
            crossed_area_ids: crossed.into_iter().collect(),
        });
    }
    Ok(())
}

/// Finds the real map-wide island id of a point snapped onto a single ADT.
fn snap_island(
    map_id: u32,
    settings: &NavSettings,
    islands: &IslandTable,
    adt: AdtKey,
    wnav: &[u8],
    point: WorldPoint,
    profile: &CostProfile,
) -> Result<Option<u32>, NavError> {
    let world = build_local_world(map_id, settings, &[(adt, wnav)])?;
    let mut query = world.query(QUERY_NODES_LARGE)?;
    let Some(snap) = query.snap(point, 4.0, 4.0, profile, None)? else {
        return Ok(None);
    };
    let hits = world.surfaces_at(
        snap.point.x,
        snap.point.y,
        snap.point.z - 2.0,
        snap.point.z + 2.0,
    )?;
    let closest = hits.into_iter().min_by(|a, b| {
        (a.z - snap.point.z)
            .abs()
            .total_cmp(&(b.z - snap.point.z).abs())
    });
    Ok(closest.and_then(|hit| islands.island(hit.poly.sub, hit.poly.index)))
}
