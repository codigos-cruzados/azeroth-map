//! [`NavOracle`] and [`OracleSet`] over a real `navmesh::NavWorld` and [`TileCache`]
//! (part 04 sections 3.2, 5.1, 5.2, 5.4, 5.5 and 5.7).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use navmesh::{
    AdtKey, BakeBox, Corridor, CostProfile, EscapeOutcome, NavError, NavQuery, PathCorner,
    PathOutcome, PortalLink, QUERY_NODES_LARGE, QUERY_NODES_SMALL, RegionCost, RegionRule, Snap,
    SurfaceArea, TILE_YD, WhpaAreaRule, WhpaGraph, WorldPoint,
};

use crate::api::Residency;
use crate::budget::{CHAIN_MAX_LINKS, CHAIN_MIN_PROGRESS_YD};
use crate::clock::{Clock, Deadline};
use crate::cost::CostModel;
use crate::oracle::{
    Corner, NavOracle, OracleError, OracleSet, SnapInput, SnapResult, SnappedPoint, UnknownReason,
    WalkEdge, WalkOutcome,
};
use crate::snap::{
    BackendColumn, ESCAPE_MAX_VISITED, ESCAPE_RADIUS_YD, SNAP_LEVEL_BAND_YD, SnapBackend,
    snap_point,
};
use crate::tilecache::{MapSlot, RequestPins, SlotPortalCacheKey, SlotPortalLink, TileCache};

/// Process-wide handle base allocator so two [`NavOracles`] scopes never issue the same handle.
static NEXT_SCOPE_HANDLE_BASE: AtomicU64 = AtomicU64::new(1);

/// Number of unique handles reserved per [`NavOracles`] scope.
const HANDLES_PER_SCOPE: u64 = 1 << 20;

/// Maximum absolute coordinate accepted by I1, in yards.
const MAX_COORDINATE_YD: f64 = 20_000.0;

/// Horizontal half extent in yards used when re-snapping a foreign handle (terminal snapped at staging).
const RESNAP_XY_YD: f32 = 0.5;

/// Vertical half extent in yards used when re-snapping a foreign handle.
const RESNAP_Z_YD: f32 = 1.0;

/// Horizontal half extent in yards used when snapping the last corner of a chained fallback link.
const CHAIN_SNAP_XY_YD: f32 = 1.0;

/// Vertical half extent in yards used when snapping the last corner of a chained fallback link.
const CHAIN_SNAP_Z_YD: f32 = 2.0;

/// Horizontal distance in yards above which `walk` starts directly on `large_pool`
/// (`QUERY_NODES_LARGE` = 65,535 nodes) instead of failing `small_pool` first.
const LARGE_POOL_DISTANCE_YD: f64 = 800.0;

/// Horizontal distance in yards above which `walk` uses the baked `WHPA` v1 hierarchical graph
/// (single-ADT entry/exit Detour queries + in-memory HPA* A*, deferring corridor-only Detour
/// refinement to [`NavOracle::refine_walk`]).
pub const WHPA_DISTANCE_YD: f64 = 1_000.0;

/// Horizontal inset in yards nudging a border portal position into its owning ADT for single-ADT snaps.
const WHPA_PORTAL_INSET_YD: f32 = 0.1;

/// Primary horizontal snap half-extent in yards for `WHPA` border portals.
const WHPA_PORTAL_SNAP_XY_YD: f32 = 2.0;

/// Primary vertical snap half-extent in yards for `WHPA` border portals.
const WHPA_PORTAL_SNAP_Z_YD: f32 = 4.0;

/// Fallback horizontal snap half-extent in yards for `WHPA` border portals.
const WHPA_PORTAL_SNAP_WIDE_XY_YD: f32 = 4.0;

/// Fallback vertical snap half-extent in yards for `WHPA` border portals.
const WHPA_PORTAL_SNAP_WIDE_Z_YD: f32 = 8.0;

/// Maximum portal lookahead stride during corridor-only Detour refinement (skips intermediate portal
/// midpoints so Detour string-pulls smoothly across 3 ADTs at a time, halving on fallback).
const WHPA_REFINE_LOOKAHEAD: usize = 3;

/// Maximum number of extra adjacent border ADT loads permitted during one corridor refinement when
/// terrain curves slightly across a corridor seam.
const WHPA_MAX_EXTRA_BORDER_LOADS: usize = 4;

/// Counters collected across one [`NavOracles`] request scope for metrics and lead checks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OracleStats {
    /// Total `NavQuery` instances created during the scope.
    pub queries_created: u32,
    /// Number of walk searches escalated from the small node pool to the large node pool.
    pub searches_escalated: u32,
    /// Number of walk searches that entered the chained fallback.
    pub chained_fallbacks: u32,
    /// Total ADTs committed during lazy loads in this scope.
    pub adts_loaded: u32,
    /// Total ADTs evicted by the LRU during lazy loads in this scope.
    pub adts_evicted: u32,
    /// Total truncated columns observed during XY snaps (`route.snap_truncated` count for `routerd`).
    pub snap_truncations: u32,
    /// Number of long walk searches evaluated via the baked `WHPA` v1 hierarchical graph.
    pub whpa_searches: u32,
    /// Number of coarse `WHPA` walk edges refined into exact navmesh corridors.
    pub whpa_refinements: u32,
}

/// Shared mutable state of one request scope across all maps.
struct ScopeState {
    pins: RequestPins,
    stats: OracleStats,
    next_handle: u64,
}

/// Releases transient request pins when dropped at the end of a `walk` call.
struct TransientPinGuard(Rc<RefCell<ScopeState>>);

impl Drop for TransientPinGuard {
    fn drop(&mut self) {
        self.0.borrow_mut().pins.release_transient();
    }
}

impl ScopeState {
    /// Allocates the next unique opaque handle for this scope.
    fn alloc_handle(&mut self) -> u64 {
        let handle = self.next_handle;
        self.next_handle = self.next_handle.saturating_add(1);
        handle
    }
}

/// Fingerprint of a [`WalkEdge`]'s corner list used to look up its cached [`Corridor`]s or deferred
/// `WHPA` corridor plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct EdgeKey {
    first: [u32; 3],
    last: [u32; 3],
    len: usize,
    hash: u64,
}

impl EdgeKey {
    /// Computes the fingerprint of `corners`, or `None` when empty.
    fn from_corners(corners: &[Corner]) -> Option<Self> {
        let first = corners.first()?.point;
        let last = corners.last()?.point;
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for corner in corners {
            for bits in [
                corner.point.x.to_bits(),
                corner.point.y.to_bits(),
                corner.point.z.to_bits(),
            ] {
                for byte in bits.to_le_bytes() {
                    hash ^= u64::from(byte);
                    hash = hash.wrapping_mul(0x0100_0000_01b3);
                }
            }
        }
        Some(Self {
            first: [first.x.to_bits(), first.y.to_bits(), first.z.to_bits()],
            last: [last.x.to_bits(), last.y.to_bits(), last.z.to_bits()],
            len: corners.len(),
            hash,
        })
    }
}

/// Region rule mode recorded on a `WHPA` walk evaluation for portal caching and deferred refinement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum WhpaRegionKind {
    /// No region restriction (`fastest`, `cheapest`, `groundOnly`).
    None,
    /// Dangerous areas blocked (`safer` first pass).
    Blocked,
    /// Dangerous areas penalized by the given factor bits (`safer` fallback pass).
    Penalty(u32),
}

impl WhpaRegionKind {
    /// Classifies an optional [`RegionRule`] for `WHPA` eligibility; returns `None` for purely spatial
    /// rules that cannot classify `MCNK` area ids.
    fn classify(region: Option<&dyn RegionRule>) -> Option<Self> {
        let Some(rule) = region else {
            return Some(Self::None);
        };
        match rule.area_mode()? {
            RegionCost::Free => Some(Self::None),
            RegionCost::Blocked => Some(Self::Blocked),
            RegionCost::Penalty(factor) => Some(Self::Penalty(factor.get().to_bits())),
        }
    }
}

/// Horizontal margin in yards added around an ADT box when confining single-ADT `WHPA` portal
/// queries so polygons straddling the border seam remain walkable while neighbor ADTs are blocked.
const WHPA_ADT_BOUND_MARGIN_YD: f32 = 1.5;

/// Restricts a Detour query strictly to a single ADT's bounds (plus [`WHPA_ADT_BOUND_MARGIN_YD`])
/// while forwarding any inner [`RegionRule`], preventing warm-cache single-ADT portal queries from
/// spilling across neighboring resident ADTs.
struct AdtBoundedRegion<'a> {
    min_x: f32,
    max_x: f32,
    min_y: f32,
    max_y: f32,
    inner: Option<&'a dyn RegionRule>,
}

impl<'a> AdtBoundedRegion<'a> {
    fn new(adt: AdtKey, inner: Option<&'a dyn RegionRule>) -> Self {
        let bounds = adt.bounds();
        #[allow(
            clippy::cast_possible_truncation,
            reason = "ADT bounds in frame F fit cleanly in f32"
        )]
        Self {
            min_x: bounds.min_x as f32 - WHPA_ADT_BOUND_MARGIN_YD,
            max_x: bounds.max_x as f32 + WHPA_ADT_BOUND_MARGIN_YD,
            min_y: bounds.min_y as f32 - WHPA_ADT_BOUND_MARGIN_YD,
            max_y: bounds.max_y as f32 + WHPA_ADT_BOUND_MARGIN_YD,
            inner,
        }
    }
}

impl RegionRule for AdtBoundedRegion<'_> {
    fn rule(&self, centroid: WorldPoint) -> RegionCost {
        if centroid.x < self.min_x
            || centroid.x > self.max_x
            || centroid.y < self.min_y
            || centroid.y > self.max_y
        {
            return RegionCost::Blocked;
        }
        self.inner.map_or(RegionCost::Free, |r| r.rule(centroid))
    }
}

/// Restricts corridor Detour refinement strictly to the 64x64 bitset of allowed corridor ADTs in
/// `O(1)` time (512 bytes on the stack), preventing warm-cache refinement from wandering into
/// unrelated resident tiles.
struct CorridorAdtRegion<'a> {
    allowed: [u64; 64],
    inner: Option<&'a dyn RegionRule>,
}

impl<'a> CorridorAdtRegion<'a> {
    fn new(adts: &[AdtKey], inner: Option<&'a dyn RegionRule>) -> Self {
        let mut allowed = [0u64; 64];
        for &adt in adts {
            allowed[usize::from(adt.ay)] |= 1u64 << adt.ax;
        }
        Self { allowed, inner }
    }
}

impl RegionRule for CorridorAdtRegion<'_> {
    fn rule(&self, centroid: WorldPoint) -> RegionCost {
        let Ok(adt) = AdtKey::containing(f64::from(centroid.x), f64::from(centroid.y)) else {
            return RegionCost::Blocked;
        };
        if (self.allowed[usize::from(adt.ay)] & (1u64 << adt.ax)) == 0 {
            return RegionCost::Blocked;
        }
        self.inner.map_or(RegionCost::Free, |r| r.rule(centroid))
    }
}

/// Bridges an area-capable [`RegionRule`] (such as `DangerRegion`) to [`WhpaAreaRule`].
struct RegionAreaAdapter<'a>(&'a dyn RegionRule);

impl WhpaAreaRule for RegionAreaAdapter<'_> {
    fn area_cost(&self, area_id: u32) -> RegionCost {
        self.0.area_cost(area_id).unwrap_or(RegionCost::Free)
    }
}

/// Cached single-ADT connection between a start/end point and one portal of its ADT.
#[derive(Clone, Copy, Debug)]
struct EndpointPortalLink {
    portal_id: u32,
    cost: f32,
    duration_s: f64,
    length_yd: f64,
}

/// Cache key for single-ADT entry/exit portal links inside one request scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct EndpointCacheKey {
    handle: u64,
    point_bits: [u32; 3],
    adt: AdtKey,
    cost_fp: u64,
    region: WhpaRegionKind,
}

/// Result of a bounded Detour portal query pass over one ADT or a 3x3 ADT neighborhood.
struct PortalQueryResult {
    links: Vec<EndpointPortalLink>,
    saw_need_adts: bool,
    saw_out_of_nodes: bool,
    had_targets: bool,
}

/// Single-ADT portal lookup result plus cache keys and whether the lookup hit a cached empty entry.
struct EndpointLinksResult {
    links: Vec<EndpointPortalLink>,
    cache_key: EndpointCacheKey,
    slot_key: Option<SlotPortalCacheKey>,
    cache_hit_empty: bool,
}

/// Outcome of expanding endpoint ADT(s) to their local 3x3 ADT neighborhood.
struct NeighborhoodExpandOutcome {
    overlapped: bool,
    from_proven_empty: bool,
    to_proven_empty: bool,
}

/// One waypoint along a deferred `WHPA` corridor plan awaiting Detour refinement.
#[derive(Clone, Copy, Debug)]
struct RefineWaypoint {
    pos: WorldPoint,
    enter_adt: AdtKey,
    portal_adt: AdtKey,
    area: SurfaceArea,
    is_endpoint: bool,
}

/// Deferred `WHPA` corridor plan stored by [`NavMeshOracle::walk`] and refined on demand by
/// [`NavMeshOracle::refine_walk`] for the winning route only.
#[derive(Clone, Debug)]
struct WhpaCorridorPlan {
    waypoints: Vec<RefineWaypoint>,
    corridor_adts: Vec<AdtKey>,
    region_kind: WhpaRegionKind,
    tiles_missing: bool,
}

/// Stored corridor data of a found walk edge: either refined Detour [`Corridor`]s for `densify` or a
/// deferred `WHPA` corridor plan awaiting [`NavOracle::refine_walk`].
enum StoredCorridor {
    Detailed {
        links: Vec<(Corridor, Vec<PathCorner>)>,
    },
    Whpa(WhpaCorridorPlan),
}

/// Converts a `navmesh::PathCorner` to a `router::oracle::Corner` field by field.
fn to_router_corner(corner: &PathCorner) -> Corner {
    Corner {
        point: corner.point,
        area: corner.area,
        indoor: corner.indoor,
        link_id: corner.link_id,
    }
}

/// 3D Euclidean distance in yards between two [`WorldPoint`]s.
fn distance_3d(a: WorldPoint, b: WorldPoint) -> f64 {
    let dx = f64::from(b.x) - f64::from(a.x);
    let dy = f64::from(b.y) - f64::from(a.y);
    let dz = f64::from(b.z) - f64::from(a.z);
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// Horizontal Euclidean distance in yards between two [`WorldPoint`]s.
fn distance_2d(a: WorldPoint, b: WorldPoint) -> f64 {
    let dx = f64::from(b.x) - f64::from(a.x);
    let dy = f64::from(b.y) - f64::from(a.y);
    dx.hypot(dy)
}

/// Converts a finite, I1-bounded `f64` coordinate to `f32` for `navmesh::NavQuery::snap_xy`.
///
/// # Errors
/// [`OracleError::Adapter`] with [`NavError::InvalidArgument`] when non-finite or above 20,000 yd.
fn coord_to_f32(value: f64) -> Result<f32, OracleError> {
    if !value.is_finite() || value.abs() > MAX_COORDINATE_YD {
        return Err(OracleError::Adapter(NavError::InvalidArgument(
            "coordinate must be finite and within 20000 yd",
        )));
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "coordinate is finite and bounded by 20,000 yd (I1)"
    )]
    let narrowed = value as f32;
    Ok(narrowed)
}

/// Returns whether two [`WorldPoint`]s have identical bit patterns.
fn points_bit_eq(a: WorldPoint, b: WorldPoint) -> bool {
    a.x.to_bits() == b.x.to_bits()
        && a.y.to_bits() == b.y.to_bits()
        && a.z.to_bits() == b.z.to_bits()
}

/// Linearly densifies `corners` every `step_yd` horizontal yards, preserving every corner bit for bit
/// in order. Used when no cached corridor is available for `densify`.
fn linear_densify(corners: &[Corner], step_yd: f32) -> Vec<WorldPoint> {
    let mut out = Vec::new();
    let Some(first) = corners.first() else {
        return out;
    };
    out.push(first.point);
    for pair in corners.windows(2) {
        let a = pair[0].point;
        let b = pair[1].point;
        let horiz = (b.x - a.x).hypot(b.y - a.y);
        if horiz > step_yd {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "inner step count along a route segment is non-negative and bounded"
            )]
            let inner = ((horiz / step_yd).ceil() as usize).saturating_sub(1);
            for k in 1..=inner {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "small step index fits cleanly in f32"
                )]
                let frac = (k as f32 * step_yd) / horiz;
                if frac < 1.0 {
                    out.push(WorldPoint {
                        x: a.x + (b.x - a.x) * frac,
                        y: a.y + (b.y - a.y) * frac,
                        z: a.z + (b.z - a.z) * frac,
                    });
                }
            }
        }
        out.push(b);
    }
    out
}

/// Request-scoped [`OracleSet`] over [`TileCache`].
///
/// Holds per-map [`NavMeshOracle`]s, pins every ADT used during the request and releases all pins
/// automatically when dropped.
pub struct NavOracles<'a> {
    cache: &'a TileCache,
    model: &'a CostModel,
    clock: &'a dyn Clock,
    deadline: Deadline,
    small_pool: usize,
    large_pool: usize,
    single_slot: bool,
    scope: Rc<RefCell<ScopeState>>,
    oracles: BTreeMap<u32, NavMeshOracle<'a>>,
}

impl<'a> NavOracles<'a> {
    /// Creates a request scope over the currently active slots of `cache`.
    #[must_use]
    pub fn new(
        cache: &'a TileCache,
        model: &'a CostModel,
        clock: &'a dyn Clock,
        deadline: Deadline,
    ) -> Self {
        let base = NEXT_SCOPE_HANDLE_BASE.fetch_add(HANDLES_PER_SCOPE, Ordering::Relaxed);
        let scope = Rc::new(RefCell::new(ScopeState {
            pins: cache.new_request_pins(),
            stats: OracleStats::default(),
            next_handle: base,
        }));
        Self {
            cache,
            model,
            clock,
            deadline,
            small_pool: QUERY_NODES_SMALL,
            large_pool: QUERY_NODES_LARGE,
            single_slot: false,
            scope,
            oracles: BTreeMap::new(),
        }
    }

    /// Creates a staging scope over one `slot` that has not yet been swapped into `cache`
    /// (for terminal snaps during `stage_map`; pass `Deadline::after(clock, u64::MAX)` when no
    /// deadline applies).
    #[must_use]
    pub fn for_slot(
        cache: &'a TileCache,
        slot: Arc<MapSlot>,
        model: &'a CostModel,
        clock: &'a dyn Clock,
        deadline: Deadline,
    ) -> Self {
        let mut set = Self::new(cache, model, clock, deadline);
        set.single_slot = true;
        let map_id = slot.map_id();
        let oracle = NavMeshOracle::new(
            cache,
            slot,
            model,
            clock,
            deadline,
            set.small_pool,
            set.large_pool,
            Rc::clone(&set.scope),
        );
        set.oracles.insert(map_id, oracle);
        set
    }

    /// Overrides the small and large query node-pool sizes (for tests exercising escalation and
    /// chained fallback; `routerd` never calls this).
    #[must_use]
    pub fn with_pools(mut self, small: usize, large: usize) -> Self {
        self.small_pool = small;
        self.large_pool = large;
        for oracle in self.oracles.values_mut() {
            oracle.small_pool = small;
            oracle.large_pool = large;
        }
        self
    }

    /// Returns a snapshot of the counters collected during this scope.
    #[must_use]
    pub fn stats(&self) -> OracleStats {
        self.scope.borrow().stats
    }
}

impl OracleSet for NavOracles<'_> {
    fn oracle(&mut self, map_id: u32) -> Option<&mut dyn NavOracle> {
        if !self.oracles.contains_key(&map_id) {
            if self.single_slot {
                return None;
            }
            let slot = self.cache.slot(map_id)?;
            let oracle = NavMeshOracle::new(
                self.cache,
                slot,
                self.model,
                self.clock,
                self.deadline,
                self.small_pool,
                self.large_pool,
                Rc::clone(&self.scope),
            );
            self.oracles.insert(map_id, oracle);
        }
        self.oracles
            .get_mut(&map_id)
            .map(|oracle| oracle as &mut dyn NavOracle)
    }
}

/// Per-map [`NavOracle`] backed by a single [`MapSlot`] and [`TileCache`].
pub struct NavMeshOracle<'a> {
    cache: &'a TileCache,
    slot: Arc<MapSlot>,
    model: &'a CostModel,
    clock: &'a dyn Clock,
    deadline: Deadline,
    small_pool: usize,
    large_pool: usize,
    scope: Rc<RefCell<ScopeState>>,
    handles: HashMap<u64, Snap>,
    corridors: HashMap<EdgeKey, StoredCorridor>,
    whpa_entries: HashMap<EndpointCacheKey, Vec<EndpointPortalLink>>,
    whpa_exits: HashMap<EndpointCacheKey, Vec<EndpointPortalLink>>,
}

impl<'a> NavMeshOracle<'a> {
    /// Creates a per-map oracle bound to `slot` and `scope`.
    #[allow(
        clippy::too_many_arguments,
        reason = "internal constructor forwarding the request scope fields from NavOracles"
    )]
    fn new(
        cache: &'a TileCache,
        slot: Arc<MapSlot>,
        model: &'a CostModel,
        clock: &'a dyn Clock,
        deadline: Deadline,
        small_pool: usize,
        large_pool: usize,
        scope: Rc<RefCell<ScopeState>>,
    ) -> Self {
        Self {
            cache,
            slot,
            model,
            clock,
            deadline,
            small_pool,
            large_pool,
            scope,
            handles: HashMap::new(),
            corridors: HashMap::new(),
            whpa_entries: HashMap::new(),
            whpa_exits: HashMap::new(),
        }
    }

    /// Returns `Err(OracleError::DeadlinePassed)` if the request deadline has elapsed.
    fn check_deadline(&self) -> Result<(), OracleError> {
        if self.deadline.passed(self.clock) {
            return Err(OracleError::DeadlinePassed);
        }
        Ok(())
    }

    /// Loads and pins `adts` through the tile cache, updating scope counters.
    ///
    /// # Errors
    /// Propagates [`OracleError::PinCapExceeded`] (unless `is_preload`) and adapter errors.
    fn load_adts(
        &self,
        adts: &[AdtKey],
        is_preload: bool,
    ) -> Result<crate::tilecache::LoadBatch, OracleError> {
        let mut scope = self.scope.borrow_mut();
        let batch = self
            .cache
            .load_adts(&self.slot, adts, &mut scope.pins, is_preload)?;
        scope.stats.adts_loaded = scope.stats.adts_loaded.saturating_add(batch.loaded);
        scope.stats.adts_evicted = scope.stats.adts_evicted.saturating_add(batch.evicted);
        Ok(batch)
    }

    /// Pins already-resident ADTs touched by a read-only query.
    fn pin_resident(&self, adts: &[AdtKey]) -> Result<(), OracleError> {
        if adts.is_empty() {
            return Ok(());
        }
        let mut scope = self.scope.borrow_mut();
        self.cache.pin_resident(&self.slot, adts, &mut scope.pins)
    }

    /// Filters `missing` into `(loadable, saw_unloadable)` against `self.slot`'s unloadable set.
    fn partition_missing(&self, missing: &[AdtKey]) -> (Vec<AdtKey>, bool) {
        let mut loadable = Vec::new();
        let mut saw_unloadable = false;
        for &adt in missing {
            if self.slot.is_unloadable(adt) {
                saw_unloadable = true;
            } else {
                loadable.push(adt);
            }
        }
        (loadable, saw_unloadable)
    }

    /// Collects non-resident, loadable ADTs along the band between `from` and `to` when they are
    /// more than one ADT apart in lazy mode.
    fn collect_band_preload_adts(
        &self,
        world: &navmesh::NavWorld,
        from: WorldPoint,
        to: WorldPoint,
    ) -> Vec<AdtKey> {
        if self.cache.residency() != Residency::Lazy {
            return Vec::new();
        }
        let dist = distance_2d(from, to);
        if dist <= TILE_YD {
            return Vec::new();
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "dist / TILE_YD is at most ~90 on a 64x64 ADT map"
        )]
        let steps = (dist / TILE_YD).ceil().max(1.0) as usize;
        let mut seen = BTreeSet::new();
        let mut to_preload = Vec::new();
        for i in 0..=steps {
            #[allow(
                clippy::cast_precision_loss,
                reason = "steps is at most ~90 on a 64x64 ADT map"
            )]
            let t = (i as f64) / (steps as f64);
            let cx = f64::from(from.x) + (f64::from(to.x) - f64::from(from.x)) * t;
            let cy = f64::from(from.y) + (f64::from(to.y) - f64::from(from.y)) * t;
            let box_band = BakeBox {
                min_x: cx - TILE_YD,
                min_y: cy - TILE_YD,
                max_x: cx + TILE_YD,
                max_y: cy + TILE_YD,
            };
            for adt in world.adts_in_box(&box_band) {
                if !world.is_resident(adt) && !self.slot.is_unloadable(adt) && seen.insert(adt) {
                    to_preload.push(adt);
                }
            }
        }
        to_preload
    }

    /// Builds a [`WalkEdge`] from `corners`, stores its corridor(s) for `densify`, and returns
    /// `WalkOutcome::Found`.
    fn build_found_edge(
        &mut self,
        all_corners: &[PathCorner],
        corridors: Vec<(Corridor, Vec<PathCorner>)>,
        length_yd: f64,
        approximate: Option<f32>,
        tiles_missing: bool,
    ) -> WalkOutcome {
        let router_corners: Vec<Corner> = all_corners.iter().map(to_router_corner).collect();
        let (duration_s, _) = self.model.walk_duration(&router_corners);
        if let Some(key) = EdgeKey::from_corners(&router_corners) {
            self.corridors
                .insert(key, StoredCorridor::Detailed { links: corridors });
        }
        WalkOutcome::Found(WalkEdge {
            corners: router_corners,
            duration_s,
            length_yd,
            approximate,
            tiles_missing,
        })
    }

    /// Runs the chained fallback (section 5.4 step 5) starting from the partial path of a large query.
    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "cohesive chained-fallback state machine reusing one large query across links until load or completion"
    )]
    fn run_chained_fallback(
        &mut self,
        from_snap: &Snap,
        to_snap: &Snap,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
        initial_corners: Vec<PathCorner>,
        initial_corridor: Corridor,
        mut tiles_missing: bool,
    ) -> Result<WalkOutcome, OracleError> {
        {
            let mut scope = self.scope.borrow_mut();
            scope.stats.chained_fallbacks = scope.stats.chained_fallbacks.saturating_add(1);
        }

        let Some(first_last) = initial_corners.last().cloned() else {
            return Ok(WalkOutcome::Unknown {
                reason: UnknownReason::NodePool,
                closest: None,
            });
        };

        let start_dist = distance_3d(from_snap.point, to_snap.point);
        let first_rem = distance_3d(first_last.point, to_snap.point);
        if start_dist - first_rem < CHAIN_MIN_PROGRESS_YD {
            return Ok(WalkOutcome::Unknown {
                reason: UnknownReason::NodePool,
                closest: Some(first_last.point),
            });
        }

        let mut acc_corners: Vec<PathCorner> = initial_corners.clone();
        let mut acc_corridors: Vec<(Corridor, Vec<PathCorner>)> =
            vec![(initial_corridor, initial_corners)];
        let mut current_point = first_last.point;
        let mut prev_remaining = first_rem;
        let mut links_used: usize = 0;
        let mut to_snap = to_snap.clone();
        let mut resnap_to = false;

        loop {
            self.check_deadline()?;
            if links_used >= CHAIN_MAX_LINKS {
                return Ok(WalkOutcome::Unknown {
                    reason: UnknownReason::NodePool,
                    closest: acc_corners.last().map(|c| c.point),
                });
            }

            let step = {
                let world = self.slot.read_world();
                let mut query = world.query(self.large_pool)?;
                {
                    let mut scope = self.scope.borrow_mut();
                    scope.stats.queries_created = scope.stats.queries_created.saturating_add(1);
                }

                // Advance through links while no load round is needed, reusing this single large query.
                let mut step_out = ChainStep::Exhausted;
                while links_used < CHAIN_MAX_LINKS {
                    self.check_deadline()?;
                    let to_loadable =
                        missing_loadable_adts_near(&self.slot, &world, to_snap.point, RESNAP_XY_YD);
                    if !to_loadable.is_empty() {
                        step_out = ChainStep::NeedAdts(to_loadable);
                        break;
                    }
                    let start_loadable = missing_loadable_adts_near(
                        &self.slot,
                        &world,
                        current_point,
                        CHAIN_SNAP_XY_YD,
                    );
                    if !start_loadable.is_empty() {
                        step_out = ChainStep::NeedAdts(start_loadable);
                        break;
                    }
                    if resnap_to {
                        let Some(refreshed) =
                            query.snap(to_snap.point, RESNAP_XY_YD, RESNAP_Z_YD, cost, None)?
                        else {
                            step_out = ChainStep::Failed;
                            break;
                        };
                        to_snap = refreshed;
                        resnap_to = false;
                    }
                    let Some(next_start) =
                        query.snap(current_point, CHAIN_SNAP_XY_YD, CHAIN_SNAP_Z_YD, cost, None)?
                    else {
                        step_out = ChainStep::Failed;
                        break;
                    };
                    match query.path(&next_start, &to_snap, cost, region)? {
                        PathOutcome::Complete {
                            corners, corridor, ..
                        } => {
                            step_out = ChainStep::Complete(corners, corridor);
                            break;
                        }
                        PathOutcome::NeedAdts(missing) => {
                            let (loadable, saw_unloadable) = self.partition_missing(&missing);
                            tiles_missing |= saw_unloadable;
                            if loadable.is_empty() {
                                step_out = ChainStep::TilesMissing;
                            } else {
                                step_out = ChainStep::NeedAdts(loadable);
                            }
                            break;
                        }
                        PathOutcome::Incomplete {
                            corners,
                            corridor,
                            out_of_nodes: true,
                        } => {
                            let Some(last_corner) = corners.last().cloned() else {
                                step_out = ChainStep::Failed;
                                break;
                            };
                            let new_rem = distance_3d(last_corner.point, to_snap.point);
                            if prev_remaining - new_rem < CHAIN_MIN_PROGRESS_YD {
                                step_out = ChainStep::Failed;
                                break;
                            }
                            append_path_corners(&mut acc_corners, &corners);
                            acc_corridors.push((corridor, corners));
                            current_point = last_corner.point;
                            prev_remaining = new_rem;
                            links_used += 1;
                        }
                        PathOutcome::Incomplete {
                            out_of_nodes: false,
                            ..
                        } => {
                            step_out = ChainStep::Failed;
                            break;
                        }
                    }
                }
                step_out
            };

            match step {
                ChainStep::Complete(corners, corridor) => {
                    append_path_corners(&mut acc_corners, &corners);
                    acc_corridors.push((corridor, corners));
                    let length_3d: f64 = acc_corners
                        .windows(2)
                        .map(|pair| distance_3d(pair[0].point, pair[1].point))
                        .sum();
                    let straight_3d = distance_3d(from_snap.point, to_snap.point);
                    #[allow(
                        clippy::cast_possible_truncation,
                        reason = "gap ratio fits cleanly in f32"
                    )]
                    let gap_ratio = if straight_3d > 0.0 {
                        (length_3d / straight_3d).max(1.0) as f32
                    } else {
                        1.0_f32
                    };
                    return Ok(self.build_found_edge(
                        &acc_corners,
                        acc_corridors,
                        length_3d,
                        Some(gap_ratio),
                        tiles_missing,
                    ));
                }
                ChainStep::NeedAdts(loadable) => {
                    let batch = match self.load_adts(&loadable, false) {
                        Ok(batch) => batch,
                        Err(OracleError::PinCapExceeded) => {
                            self.scope.borrow_mut().pins.release_transient();
                            resnap_to = true;
                            self.load_adts(&loadable, false)?
                        }
                        Err(err) => return Err(err),
                    };
                    tiles_missing |= batch.tiles_missing;
                    if batch.loaded == 0 && batch.pinned_resident == 0 {
                        return Ok(WalkOutcome::Unknown {
                            reason: UnknownReason::Tiles,
                            closest: acc_corners.last().map(|c| c.point),
                        });
                    }
                }
                ChainStep::TilesMissing => {
                    return Ok(WalkOutcome::Unknown {
                        reason: UnknownReason::Tiles,
                        closest: acc_corners.last().map(|c| c.point),
                    });
                }
                ChainStep::Failed | ChainStep::Exhausted => {
                    return Ok(WalkOutcome::Unknown {
                        reason: UnknownReason::NodePool,
                        closest: acc_corners.last().map(|c| c.point),
                    });
                }
            }
        }
    }

    /// Resolves `from` and `to` handles, loading only their endpoint ADTs (never intermediate tiles).
    fn resolve_endpoint_snaps(
        &mut self,
        from: &SnappedPoint,
        to: &SnappedPoint,
        cost: &CostProfile,
        tiles_missing: &mut bool,
    ) -> Result<Option<(Snap, Snap)>, OracleError> {
        loop {
            self.check_deadline()?;
            let step = {
                let world = self.slot.read_world();
                let mut query = world.query(self.small_pool)?;
                {
                    let mut scope = self.scope.borrow_mut();
                    scope.stats.queries_created = scope.stats.queries_created.saturating_add(1);
                }
                let from_res = resolve_snap_in_query(
                    &self.slot,
                    &mut self.handles,
                    from,
                    cost,
                    &world,
                    &mut query,
                )?;
                let from_snap = match from_res {
                    ResolveSnap::Ready(s) => s,
                    ResolveSnap::NeedAdts(adts) => {
                        drop(query);
                        drop(world);
                        let batch = self.load_adts(&adts, false)?;
                        *tiles_missing |= batch.tiles_missing;
                        continue;
                    }
                    ResolveSnap::Absent => return Ok(None),
                };
                match resolve_snap_in_query(
                    &self.slot,
                    &mut self.handles,
                    to,
                    cost,
                    &world,
                    &mut query,
                )? {
                    ResolveSnap::Ready(to_snap) => Ok((from_snap, to_snap)),
                    ResolveSnap::NeedAdts(adts) => Err(adts),
                    ResolveSnap::Absent => return Ok(None),
                }
            };
            match step {
                Ok(pair) => return Ok(Some(pair)),
                Err(adts) => {
                    let batch = self.load_adts(&adts, false)?;
                    *tiles_missing |= batch.tiles_missing;
                }
            }
        }
    }

    /// Stores portal links into both the per-scope and (when allowed) generation-scoped caches.
    fn store_cached_links(
        &mut self,
        cache_key: EndpointCacheKey,
        slot_key: Option<SlotPortalCacheKey>,
        is_entry: bool,
        links: &[EndpointPortalLink],
        write_slot: bool,
    ) {
        if write_slot {
            if let Some(sk) = slot_key {
                let to_store: Vec<SlotPortalLink> = links
                    .iter()
                    .map(|l| SlotPortalLink {
                        portal_id: l.portal_id,
                        cost: l.cost,
                        duration_s: l.duration_s,
                        length_yd: l.length_yd,
                    })
                    .collect();
                self.slot.store_portal_links(sk, to_store);
            }
        }
        let cache_mut = if is_entry {
            &mut self.whpa_entries
        } else {
            &mut self.whpa_exits
        };
        cache_mut.insert(cache_key, links.to_vec());
    }

    /// Looks up cached single-ADT portal links from the per-scope or generation-scoped cache.
    fn lookup_cached_links(
        &mut self,
        cache_key: EndpointCacheKey,
        slot_key: Option<SlotPortalCacheKey>,
        is_entry: bool,
    ) -> Option<EndpointLinksResult> {
        let cache = if is_entry {
            &self.whpa_entries
        } else {
            &self.whpa_exits
        };
        if let Some(cached) = cache.get(&cache_key) {
            return Some(EndpointLinksResult {
                cache_hit_empty: cached.is_empty(),
                links: cached.clone(),
                cache_key,
                slot_key,
            });
        }
        let sk = slot_key?;
        let slot_cached = self.slot.cached_portal_links(&sk)?;
        let links: Vec<EndpointPortalLink> = slot_cached
            .into_iter()
            .map(|l| EndpointPortalLink {
                portal_id: l.portal_id,
                cost: l.cost,
                duration_s: l.duration_s,
                length_yd: l.length_yd,
            })
            .collect();
        self.store_cached_links(cache_key, slot_key, is_entry, &links, false);
        Some(EndpointLinksResult {
            cache_hit_empty: links.is_empty(),
            links,
            cache_key,
            slot_key,
        })
    }

    /// Persists an exhaustively proven empty portal link list into both the per-scope and
    /// generation-scoped caches so repeated long queries against a sealed pocket fail fast.
    fn store_empty_endpoint(&mut self, res: &EndpointLinksResult, is_entry: bool) {
        self.store_cached_links(res.cache_key, res.slot_key, is_entry, &[], true);
    }

    /// Computes the per-scope and generation-scoped cache keys for one endpoint portal lookup.
    #[allow(
        clippy::too_many_arguments,
        reason = "cache key builder taking endpoint snap, ADT, direction, profile and region"
    )]
    fn endpoint_cache_keys(
        &self,
        sp: &SnappedPoint,
        snap: &Snap,
        adt: AdtKey,
        is_entry: bool,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
        region_kind: WhpaRegionKind,
    ) -> (EndpointCacheKey, Option<SlotPortalCacheKey>) {
        let cache_key = EndpointCacheKey {
            handle: sp.handle,
            point_bits: [
                snap.point.x.to_bits(),
                snap.point.y.to_bits(),
                snap.point.z.to_bits(),
            ],
            adt,
            cost_fp: cost.fingerprint(),
            region: region_kind,
        };
        let slot_region_fp = match region {
            None => Some(0_u64),
            Some(rule) => rule.region_fingerprint(),
        };
        let slot_key = slot_region_fp.map(|region_fp| SlotPortalCacheKey {
            point_bits: cache_key.point_bits,
            adt,
            is_entry,
            cost_fp: cache_key.cost_fp,
            remount_fp: self.model.remount_fingerprint(),
            region_fp,
        });
        (cache_key, slot_key)
    }

    /// Computes (or retrieves from the per-scope cache) single-ADT portal links between `endpoint`
    /// and every portal of `adt` sharing `endpoint.island`. Never loads neighboring ADTs.
    #[allow(
        clippy::too_many_arguments,
        reason = "single-ADT endpoint portal builder taking endpoint, ADT, direction, profile and region"
    )]
    fn endpoint_portal_links(
        &mut self,
        sp: &SnappedPoint,
        snap: &Snap,
        adt: AdtKey,
        is_entry: bool,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
        region_kind: WhpaRegionKind,
    ) -> Result<EndpointLinksResult, OracleError> {
        let (cache_key, slot_key) =
            self.endpoint_cache_keys(sp, snap, adt, is_entry, cost, region, region_kind);
        if let Some(hit) = self.lookup_cached_links(cache_key, slot_key, is_entry) {
            return Ok(hit);
        }

        let Some(whpa) = self.slot.whpa() else {
            return Ok(EndpointLinksResult {
                links: Vec::new(),
                cache_key,
                slot_key,
                cache_hit_empty: false,
            });
        };
        let portal_ids: Vec<u32> = whpa
            .adt_portals(adt)
            .iter()
            .copied()
            .filter(|&pid| whpa.portal(pid).is_some_and(|p| p.island == snap.island))
            .collect();
        if portal_ids.is_empty() {
            return Ok(EndpointLinksResult {
                links: Vec::new(),
                cache_key,
                slot_key,
                cache_hit_empty: false,
            });
        }

        let res = self.query_endpoint_portals(
            snap,
            adt,
            &portal_ids,
            is_entry,
            cost,
            region,
            self.small_pool,
        )?;
        // Avoid caching empty or border-incomplete single-ADT results here; callers persist empty
        // entries only after a 3x3 neighborhood check exhaustively proves the endpoint is sealed.
        if !res.links.is_empty() && !res.saw_need_adts {
            self.store_cached_links(cache_key, slot_key, is_entry, &res.links, true);
        }
        Ok(EndpointLinksResult {
            links: res.links,
            cache_key,
            slot_key,
            cache_hit_empty: false,
        })
    }

    /// Executes one bounded Detour pass from `endpoint` to (or from) each `(portal_id, owner_adt)`.
    /// When `allowed_outside_filter` is `Some(allowed)`, `NeedAdts` naming only ADTs outside
    /// `allowed` is treated as exhaustive (retried on `large_pool` first in case `OUT_OF_NODES` was
    /// masked by `UNLOADED_BORDER`).
    #[allow(
        clippy::too_many_arguments,
        reason = "shared bounded Detour portal query loop for single-ADT and 3x3 lookups"
    )]
    fn run_portal_query_pass(
        &self,
        whpa: &WhpaGraph,
        endpoint: &Snap,
        targets: &[(u32, AdtKey)],
        is_entry: bool,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
        bounded_ref: &dyn RegionRule,
        allowed_outside_filter: Option<&[AdtKey]>,
        pool_size: usize,
    ) -> Result<(PortalQueryResult, Vec<(u32, AdtKey)>), OracleError> {
        let world = self.slot.read_world();
        let mut query = world.query(pool_size)?;
        {
            let mut scope = self.scope.borrow_mut();
            scope.stats.queries_created = scope.stats.queries_created.saturating_add(1);
        }

        let mut links = Vec::with_capacity(targets.len());
        let mut retry_large: Vec<(u32, AdtKey)> = Vec::new();
        let mut saw_need_adts = false;
        let mut saw_out_of_nodes = false;
        for &(portal_id, owner_adt) in targets {
            let Some(portal) = whpa.portal(portal_id) else {
                continue;
            };
            let Some(portal_snap) =
                snap_portal_in_adt(&mut query, portal.pos, owner_adt, cost, region)?
            else {
                continue;
            };
            if portal_snap.island != endpoint.island {
                continue;
            }
            let (start_s, end_s) = if is_entry {
                (endpoint, &portal_snap)
            } else {
                (&portal_snap, endpoint)
            };
            let (outcome, hit_node_limit) =
                query.path_with_exhaustion(start_s, end_s, cost, Some(bounded_ref))?;
            match outcome {
                PathOutcome::Complete {
                    corners,
                    cost: path_cost,
                    length_yd,
                    ..
                } => {
                    let router_corners: Vec<Corner> =
                        corners.iter().map(to_router_corner).collect();
                    let (duration_s, _) = self.model.walk_duration(&router_corners);
                    links.push(EndpointPortalLink {
                        portal_id,
                        cost: path_cost,
                        duration_s,
                        length_yd: f64::from(length_yd),
                    });
                }
                PathOutcome::Incomplete {
                    out_of_nodes: true, ..
                } if pool_size < self.large_pool => {
                    retry_large.push((portal_id, owner_adt));
                }
                PathOutcome::Incomplete {
                    out_of_nodes: true, ..
                } => {
                    saw_out_of_nodes = true;
                }
                PathOutcome::NeedAdts(missing) => {
                    let only_outside = allowed_outside_filter
                        .is_some_and(|allowed| missing.iter().all(|a| !allowed.contains(a)));
                    if hit_node_limit {
                        if pool_size < self.large_pool {
                            retry_large.push((portal_id, owner_adt));
                        } else {
                            saw_out_of_nodes = true;
                        }
                    } else if !only_outside {
                        saw_need_adts = true;
                    }
                }
                PathOutcome::Incomplete { .. } => {}
            }
        }
        Ok((
            PortalQueryResult {
                links,
                saw_need_adts,
                saw_out_of_nodes,
                had_targets: !targets.is_empty(),
            },
            retry_large,
        ))
    }

    /// Runs single-ADT Detour path queries between `endpoint` and each portal in `portal_ids`,
    /// bounded strictly to `adt` via [`AdtBoundedRegion`] so warm-cache queries never spill into
    /// neighboring ADTs. Escalates to `large_pool` when `small_pool` hits `out_of_nodes`.
    #[allow(
        clippy::too_many_arguments,
        reason = "internal single-ADT Detour portal query runner"
    )]
    fn query_endpoint_portals(
        &self,
        endpoint: &Snap,
        adt: AdtKey,
        portal_ids: &[u32],
        is_entry: bool,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
        pool_size: usize,
    ) -> Result<PortalQueryResult, OracleError> {
        self.check_deadline()?;
        let Some(whpa) = self.slot.whpa() else {
            return Ok(PortalQueryResult {
                links: Vec::new(),
                saw_need_adts: false,
                saw_out_of_nodes: false,
                had_targets: false,
            });
        };
        let targets: Vec<(u32, AdtKey)> = portal_ids.iter().map(|&pid| (pid, adt)).collect();
        let bounded = AdtBoundedRegion::new(adt, region);
        let (mut res, retry_large) = self.run_portal_query_pass(
            whpa, endpoint, &targets, is_entry, cost, region, &bounded, None, pool_size,
        )?;
        // Retry portals that exhausted small_pool inside this single ADT (still bounded to `adt` by
        // `AdtBoundedRegion` so warm-cache queries never spill across neighbors).
        if !retry_large.is_empty() && pool_size < self.large_pool {
            let (more, _) = self.run_portal_query_pass(
                whpa,
                endpoint,
                &retry_large,
                is_entry,
                cost,
                region,
                &bounded,
                None,
                self.large_pool,
            )?;
            res.saw_need_adts |= more.saw_need_adts;
            res.saw_out_of_nodes |= more.saw_out_of_nodes;
            res.links.extend(more.links);
        }
        Ok(res)
    }

    /// Collects the baked 3x3 ADT neighborhood around `center` and returns `(neighborhood, missing)`.
    fn collect_endpoint_neighborhood(&self, center: AdtKey) -> (Vec<AdtKey>, Vec<AdtKey>) {
        let bounds = center.bounds();
        let expanded = BakeBox {
            min_x: bounds.min_x - 10.0,
            min_y: bounds.min_y - 10.0,
            max_x: bounds.max_x + 10.0,
            max_y: bounds.max_y + 10.0,
        };
        let world = self.slot.read_world();
        let nb = world.adts_in_box(&expanded);
        let missing: Vec<AdtKey> = nb
            .iter()
            .copied()
            .filter(|&adt| !world.is_resident(adt) && !self.slot.is_unloadable(adt))
            .collect();
        (nb, missing)
    }

    /// Queries outer boundary portals of a 3x3 ADT neighborhood bounded by [`CorridorAdtRegion`].
    /// Used only when single-ADT portal lookup yields zero links or fails to connect in `WHPA`.
    #[allow(
        clippy::too_many_arguments,
        reason = "bounded 3x3 neighborhood portal query runner mirroring query_endpoint_portals"
    )]
    fn query_neighborhood_portals(
        &self,
        endpoint: &Snap,
        neighborhood: &[AdtKey],
        is_entry: bool,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
        pool_size: usize,
        portal_filter: Option<&[(u32, AdtKey)]>,
    ) -> Result<PortalQueryResult, OracleError> {
        self.check_deadline()?;
        let Some(whpa) = self.slot.whpa() else {
            return Ok(PortalQueryResult {
                links: Vec::new(),
                saw_need_adts: false,
                saw_out_of_nodes: false,
                had_targets: false,
            });
        };
        let owned_portals: Vec<(u32, AdtKey)>;
        let targets: &[(u32, AdtKey)] = if let Some(filter) = portal_filter {
            filter
        } else {
            owned_portals = neighborhood_outer_portals(whpa, neighborhood, endpoint.island);
            &owned_portals
        };
        if targets.is_empty() {
            return Ok(PortalQueryResult {
                links: Vec::new(),
                saw_need_adts: false,
                saw_out_of_nodes: false,
                had_targets: false,
            });
        }
        let bounded = CorridorAdtRegion::new(neighborhood, region);
        let (mut res, retry_large) = self.run_portal_query_pass(
            whpa,
            endpoint,
            targets,
            is_entry,
            cost,
            region,
            &bounded,
            Some(neighborhood),
            pool_size,
        )?;
        if !retry_large.is_empty() && pool_size < self.large_pool {
            let (more, _) = self.run_portal_query_pass(
                whpa,
                endpoint,
                &retry_large,
                is_entry,
                cost,
                region,
                &bounded,
                Some(neighborhood),
                self.large_pool,
            )?;
            res.saw_need_adts |= more.saw_need_adts;
            res.saw_out_of_nodes |= more.saw_out_of_nodes;
            res.links.extend(more.links);
        }
        Ok(res)
    }

    /// Expands whichever of `from_adts`/`to_adts` still needs 3x3 neighborhood portal lookup.
    /// Reports whether the expanded neighborhoods overlap and whether either endpoint is now
    /// exhaustively proven sealed inside its 3x3 box.
    #[allow(
        clippy::too_many_arguments,
        reason = "expands both endpoint ADT neighborhoods together while tracking overlap, sealed status and tiles_missing"
    )]
    fn expand_endpoints_neighborhood(
        &self,
        from_adt: AdtKey,
        to_adt: AdtKey,
        from_snap: &Snap,
        to_snap: &Snap,
        expand_from: bool,
        expand_to: bool,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
        from_adts: &mut Vec<AdtKey>,
        to_adts: &mut Vec<AdtKey>,
        entries: &mut Vec<EndpointPortalLink>,
        exits: &mut Vec<EndpointPortalLink>,
        tiles_missing: &mut bool,
    ) -> Result<NeighborhoodExpandOutcome, OracleError> {
        let (cand_from, miss_from) = if expand_from {
            self.collect_endpoint_neighborhood(from_adt)
        } else {
            (from_adts.clone(), Vec::new())
        };
        let (cand_to, miss_to) = if expand_to {
            self.collect_endpoint_neighborhood(to_adt)
        } else {
            (to_adts.clone(), Vec::new())
        };
        if cand_from.iter().any(|a| cand_to.contains(a)) {
            return Ok(NeighborhoodExpandOutcome {
                overlapped: true,
                from_proven_empty: false,
                to_proven_empty: false,
            });
        }
        let mut missing = miss_from;
        for adt in miss_to {
            if !missing.contains(&adt) {
                missing.push(adt);
            }
        }
        let mut nb_tiles_missing = false;
        if !missing.is_empty() {
            match self.load_adts(&missing, false) {
                Ok(batch) => {
                    nb_tiles_missing = batch.tiles_missing;
                    *tiles_missing |= batch.tiles_missing;
                }
                Err(OracleError::DeadlinePassed) => return Err(OracleError::DeadlinePassed),
                Err(_) => {
                    nb_tiles_missing = true;
                    *tiles_missing = true;
                }
            }
        }
        let mut from_proven_empty = false;
        let mut to_proven_empty = false;
        if expand_from {
            let _ = self.pin_resident(&cand_from);
            let res = self.query_neighborhood_portals(
                from_snap,
                &cand_from,
                true,
                cost,
                region,
                self.small_pool,
                None,
            )?;
            from_proven_empty = res.links.is_empty()
                && res.had_targets
                && !res.saw_need_adts
                && !res.saw_out_of_nodes
                && !nb_tiles_missing;
            *entries = res.links;
            *from_adts = cand_from;
        }
        if expand_to {
            let _ = self.pin_resident(&cand_to);
            let res = self.query_neighborhood_portals(
                to_snap,
                &cand_to,
                false,
                cost,
                region,
                self.small_pool,
                None,
            )?;
            to_proven_empty = res.links.is_empty()
                && res.had_targets
                && !res.saw_need_adts
                && !res.saw_out_of_nodes
                && !nb_tiles_missing;
            *exits = res.links;
            *to_adts = cand_to;
        }
        Ok(NeighborhoodExpandOutcome {
            overlapped: false,
            from_proven_empty,
            to_proven_empty,
        })
    }

    /// Runs one `WhpaGraph::search` pass over `entries` and `exits`, incrementing `whpa_searches`.
    fn run_whpa_search(
        &self,
        entries: &[EndpointPortalLink],
        exits: &[EndpointPortalLink],
        goal: WorldPoint,
        cost: &CostProfile,
        area_rule: Option<&dyn WhpaAreaRule>,
    ) -> Option<navmesh::WhpaPath> {
        let whpa = self.slot.whpa()?;
        let entry_links: Vec<PortalLink> = entries
            .iter()
            .map(|e| PortalLink {
                portal_id: e.portal_id,
                cost: e.cost,
            })
            .collect();
        let exit_links: Vec<PortalLink> = exits
            .iter()
            .map(|e| PortalLink {
                portal_id: e.portal_id,
                cost: e.cost,
            })
            .collect();
        {
            let mut scope = self.scope.borrow_mut();
            scope.stats.whpa_searches = scope.stats.whpa_searches.saturating_add(1);
        }
        whpa.search(&entry_links, &exit_links, goal, cost, area_rule)
    }

    /// Attempts to answer a long walk (`distance_2d > WHPA_DISTANCE_YD`) via the baked `WHPA` v1
    /// graph without loading any intermediate corridor tiles. When single-ADT portal lookup yields
    /// no links (or `whpa.search` finds no path), expands the endpoint lookup to the local 3x3 ADT
    /// neighborhood before falling back to flat Detour. Returns `Ok(None)` when the caller should
    /// fall back to flat Detour.
    #[allow(
        clippy::too_many_lines,
        reason = "cohesive WHPA macro walk pipeline: endpoint snaps, single-ADT/3x3 portals, HPA* search and coarse edge assembly"
    )]
    fn try_walk_whpa(
        &mut self,
        from: &SnappedPoint,
        to: &SnappedPoint,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
        region_kind: WhpaRegionKind,
    ) -> Result<Option<WalkOutcome>, OracleError> {
        let mut tiles_missing = false;
        let Some((from_snap, to_snap)) =
            self.resolve_endpoint_snaps(from, to, cost, &mut tiles_missing)?
        else {
            return Ok(Some(WalkOutcome::Absent { closest: None }));
        };
        if from_snap.island != to_snap.island {
            return Ok(Some(WalkOutcome::Absent {
                closest: Some(from_snap.point),
            }));
        }

        let (from_adt, to_adt, missing_endpoints) = {
            let Some(whpa) = self.slot.whpa() else {
                return Ok(None);
            };
            let world = self.slot.read_world();
            let f_adt =
                pick_portal_adt(whpa, &world, from_snap.point, from_snap.island).or_else(|| {
                    AdtKey::containing(f64::from(from_snap.point.x), f64::from(from_snap.point.y))
                        .ok()
                });
            let t_adt =
                pick_portal_adt(whpa, &world, to_snap.point, to_snap.island).or_else(|| {
                    AdtKey::containing(f64::from(to_snap.point.x), f64::from(to_snap.point.y)).ok()
                });
            let (Some(f_adt), Some(t_adt)) = (f_adt, t_adt) else {
                return Ok(None);
            };
            let mut missing = Vec::new();
            for adt in [f_adt, t_adt] {
                if !world.is_resident(adt)
                    && !self.slot.is_unloadable(adt)
                    && !missing.contains(&adt)
                {
                    missing.push(adt);
                }
            }
            (f_adt, t_adt, missing)
        };
        if !missing_endpoints.is_empty() {
            let batch = self.load_adts(&missing_endpoints, false)?;
            tiles_missing |= batch.tiles_missing;
        }
        // Pin endpoint ADTs transiently during portal queries so neither evicts the other.
        let _ = self.pin_resident(&[from_adt, to_adt]);

        let mut from_adts = vec![from_adt];
        let mut to_adts = vec![to_adt];
        // Probe both endpoint caches before executing any fresh Detour portal query so a known
        // sealed destination/origin short-circuits without scanning the opposite endpoint's ADT.
        let (from_scope_key, from_slot_key) =
            self.endpoint_cache_keys(from, &from_snap, from_adt, true, cost, region, region_kind);
        let (to_scope_key, to_slot_key) =
            self.endpoint_cache_keys(to, &to_snap, to_adt, false, cost, region, region_kind);
        let from_hit = self.lookup_cached_links(from_scope_key, from_slot_key, true);
        let to_hit = self.lookup_cached_links(to_scope_key, to_slot_key, false);
        if from_hit.as_ref().is_some_and(|h| h.cache_hit_empty)
            || to_hit.as_ref().is_some_and(|h| h.cache_hit_empty)
        {
            let disjoint_3x3 =
                from_adt.ax.abs_diff(to_adt.ax) > 2 || from_adt.ay.abs_diff(to_adt.ay) > 2;
            return if disjoint_3x3 {
                Ok(Some(WalkOutcome::Absent {
                    closest: Some(from_snap.point),
                }))
            } else {
                Ok(None)
            };
        }
        let from_res = match from_hit {
            Some(hit) => hit,
            None => self.endpoint_portal_links(
                from,
                &from_snap,
                from_adt,
                true,
                cost,
                region,
                region_kind,
            )?,
        };
        let to_res = match to_hit {
            Some(hit) => hit,
            None => {
                self.endpoint_portal_links(to, &to_snap, to_adt, false, cost, region, region_kind)?
            }
        };

        let mut entries = from_res.links.clone();
        let mut exits = to_res.links.clone();

        // In Blocked mode, empty single-ADT portal links (when the endpoint ADT is in WHPA) mean
        // danger seals the endpoint; return Absent without loading neighborhood ADTs.
        if region_kind == WhpaRegionKind::Blocked && (entries.is_empty() || exits.is_empty()) {
            return Ok(Some(WalkOutcome::Absent {
                closest: Some(from_snap.point),
            }));
        }

        // Expand any endpoint with zero single-ADT links to its local 3x3 ADT neighborhood.
        let mut expanded_from = false;
        let mut expanded_to = false;
        if entries.is_empty() || exits.is_empty() {
            let need_from = entries.is_empty();
            let need_to = exits.is_empty();
            let expand = self.expand_endpoints_neighborhood(
                from_adt,
                to_adt,
                &from_snap,
                &to_snap,
                need_from,
                need_to,
                cost,
                region,
                &mut from_adts,
                &mut to_adts,
                &mut entries,
                &mut exits,
                &mut tiles_missing,
            )?;
            if expand.overlapped {
                return Ok(None);
            }
            if expand.from_proven_empty {
                self.store_empty_endpoint(&from_res, true);
            }
            if expand.to_proven_empty {
                self.store_empty_endpoint(&to_res, false);
            }
            if expand.from_proven_empty || expand.to_proven_empty {
                return Ok(Some(WalkOutcome::Absent {
                    closest: Some(from_snap.point),
                }));
            }
            expanded_from = need_from;
            expanded_to = need_to;
        }

        if entries.is_empty() || exits.is_empty() {
            return Ok(None);
        }

        let adapter = region.map(RegionAreaAdapter);
        let area_rule: Option<&dyn WhpaAreaRule> = adapter.as_ref().map(|a| a as &dyn WhpaAreaRule);
        let mut whpa_path = self.run_whpa_search(&entries, &exits, to_snap.point, cost, area_rule);

        // In Blocked mode, WHPA already covers every unblocked portal corridor; return Absent
        // immediately rather than loading 3x3 neighborhood ADTs.
        if whpa_path.is_none() && region_kind == WhpaRegionKind::Blocked {
            return Ok(Some(WalkOutcome::Absent {
                closest: Some(from_snap.point),
            }));
        }

        // If single-ADT portals were disconnected inside WHPA, expand unexpanded endpoint(s) once
        // to the local 3x3 ADT neighborhood and retry WHPA before falling back to flat Detour.
        if whpa_path.is_none() && (!expanded_from || !expanded_to) {
            let expand = self.expand_endpoints_neighborhood(
                from_adt,
                to_adt,
                &from_snap,
                &to_snap,
                !expanded_from,
                !expanded_to,
                cost,
                region,
                &mut from_adts,
                &mut to_adts,
                &mut entries,
                &mut exits,
                &mut tiles_missing,
            )?;
            if expand.overlapped {
                return Ok(None);
            }
            if expand.from_proven_empty {
                self.store_empty_endpoint(&from_res, true);
            }
            if expand.to_proven_empty {
                self.store_empty_endpoint(&to_res, false);
            }
            if expand.from_proven_empty || expand.to_proven_empty {
                return Ok(Some(WalkOutcome::Absent {
                    closest: Some(from_snap.point),
                }));
            }
            if !entries.is_empty() && !exits.is_empty() {
                whpa_path = self.run_whpa_search(&entries, &exits, to_snap.point, cost, area_rule);
            }
        }

        let Some(whpa_path) = whpa_path else {
            return if region_kind == WhpaRegionKind::Blocked {
                Ok(Some(WalkOutcome::Absent {
                    closest: Some(from_snap.point),
                }))
            } else {
                Ok(None)
            };
        };

        let search_result = {
            let Some(whpa) = self.slot.whpa() else {
                return Ok(None);
            };
            build_coarse_whpa_result(
                whpa,
                &whpa_path,
                &from_snap,
                &to_snap,
                &from_adts,
                &to_adts,
                &entries,
                &exits,
                cost,
                self.model.ground_speed(),
                region_kind,
                tiles_missing,
            )
        };

        let Some((coarse_edge, plan)) = search_result else {
            return Ok(None);
        };
        if let Some(key) = EdgeKey::from_corners(&coarse_edge.corners) {
            self.corridors.insert(key, StoredCorridor::Whpa(plan));
        }
        Ok(Some(WalkOutcome::Found(coarse_edge)))
    }

    /// Refines a [`WhpaCorridorPlan`] across its corridor ADTs into exact Detour corners and
    /// [`Corridor`]s, returning the refined [`WalkEdge`].
    #[allow(
        clippy::too_many_lines,
        reason = "cohesive corridor-only Detour refinement reusing one large query across chunks"
    )]
    fn refine_whpa_plan(
        &mut self,
        plan: &WhpaCorridorPlan,
        cost: &CostProfile,
        blocked: Option<&dyn RegionRule>,
        penalty: Option<&dyn RegionRule>,
    ) -> Result<WalkEdge, OracleError> {
        self.check_deadline()?;
        self.scope.borrow_mut().pins.release_transient();

        let active_region = match plan.region_kind {
            WhpaRegionKind::None => None,
            WhpaRegionKind::Blocked => blocked,
            WhpaRegionKind::Penalty(_) => penalty,
        };
        let blocked_fallback_penalty = if plan.region_kind == WhpaRegionKind::Blocked {
            penalty
        } else {
            None
        };

        let mut tiles_missing = plan.tiles_missing;
        let (missing_corridor, resident_corridor) = {
            let world = self.slot.read_world();
            let mut missing = Vec::new();
            let mut resident = Vec::new();
            for &adt in &plan.corridor_adts {
                if world.is_resident(adt) {
                    resident.push(adt);
                } else if self.slot.is_unloadable(adt) {
                    tiles_missing = true;
                } else {
                    missing.push(adt);
                }
            }
            (missing, resident)
        };

        let mut windowed = false;
        if !missing_corridor.is_empty() {
            match self.load_adts(&missing_corridor, false) {
                Ok(batch) => {
                    tiles_missing |= batch.tiles_missing;
                }
                Err(OracleError::PinCapExceeded) => {
                    self.scope.borrow_mut().pins.release_transient();
                    windowed = true;
                }
                Err(err) => return Err(err),
            }
        }
        if !windowed
            && !resident_corridor.is_empty()
            && self.pin_resident(&resident_corridor).is_err()
        {
            self.scope.borrow_mut().pins.release_transient();
            windowed = true;
        }

        let mut acc_corners: Vec<PathCorner> = Vec::new();
        let mut acc_corridors: Vec<(Corridor, Vec<PathCorner>)> = Vec::new();
        let mut idx: usize = 0;
        let last_wp = plan.waypoints.len().saturating_sub(1);
        let mut extra_border_loads: usize = 0;
        let mut allowed_adts = plan.corridor_adts.clone();

        while idx < last_wp {
            self.check_deadline()?;
            if windowed {
                let step_adts = windowed_step_adts(&plan.waypoints[idx + 1]);
                self.scope.borrow_mut().pins.release_transient();
                match self.load_adts(&step_adts, false) {
                    Ok(batch) => {
                        tiles_missing |= batch.tiles_missing;
                    }
                    Err(OracleError::PinCapExceeded) => {
                        tiles_missing = true;
                        append_straight_waypoint(
                            &mut acc_corners,
                            &plan.waypoints[idx],
                            &plan.waypoints[idx + 1],
                        );
                        idx += 1;
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            }

            let pending_border = {
                let corridor_region = CorridorAdtRegion::new(&allowed_adts, active_region);
                let corridor_region_ref: &dyn RegionRule = &corridor_region;
                let penalty_corridor = blocked_fallback_penalty
                    .map(|pen| CorridorAdtRegion::new(&allowed_adts, Some(pen)));
                let penalty_corridor_ref = penalty_corridor.as_ref().map(|r| r as &dyn RegionRule);
                let world = self.slot.read_world();
                let mut query = world.query(self.large_pool)?;
                {
                    let mut scope = self.scope.borrow_mut();
                    scope.stats.queries_created = scope.stats.queries_created.saturating_add(1);
                }
                let mut cur_snap: Option<Snap> = None;
                let mut need_load: Option<Vec<AdtKey>> = None;

                while idx < last_wp {
                    self.check_deadline()?;
                    let max_stride = if windowed {
                        1
                    } else {
                        WHPA_REFINE_LOOKAHEAD.min(last_wp - idx)
                    };
                    match refine_step_in_query(
                        &self.slot,
                        &mut query,
                        &plan.waypoints,
                        idx,
                        max_stride,
                        &mut cur_snap,
                        cost,
                        Some(corridor_region_ref),
                        penalty_corridor_ref,
                    )? {
                        RefineStepOutcome::Advanced {
                            next_idx,
                            corners,
                            corridor,
                        } => {
                            append_path_corners(&mut acc_corners, &corners);
                            acc_corridors.push((corridor, corners));
                            idx = next_idx;
                            if windowed {
                                break;
                            }
                        }
                        RefineStepOutcome::NeedBorderAdts(adts)
                            if !windowed
                                && extra_border_loads < WHPA_MAX_EXTRA_BORDER_LOADS
                                && adts.len() <= 2 =>
                        {
                            need_load = Some(adts);
                            break;
                        }
                        RefineStepOutcome::NeedBorderAdts(_)
                        | RefineStepOutcome::StraightFallback => {
                            tiles_missing = true;
                            append_straight_waypoint(
                                &mut acc_corners,
                                &plan.waypoints[idx],
                                &plan.waypoints[idx + 1],
                            );
                            cur_snap = None;
                            idx += 1;
                            if windowed {
                                break;
                            }
                        }
                    }
                }
                need_load
            };

            if let Some(adts) = pending_border {
                extra_border_loads += 1;
                for &adt in &adts {
                    if !allowed_adts.contains(&adt) {
                        allowed_adts.push(adt);
                    }
                }
                match self.load_adts(&adts, false) {
                    Ok(batch) => {
                        tiles_missing |= batch.tiles_missing;
                    }
                    Err(OracleError::PinCapExceeded) => {
                        tiles_missing = true;
                        append_straight_waypoint(
                            &mut acc_corners,
                            &plan.waypoints[idx],
                            &plan.waypoints[idx + 1],
                        );
                        idx += 1;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        let length_yd: f64 = acc_corners
            .windows(2)
            .map(|pair| distance_3d(pair[0].point, pair[1].point))
            .sum();
        let router_corners: Vec<Corner> = acc_corners.iter().map(to_router_corner).collect();
        let (duration_s, _) = self.model.walk_duration(&router_corners);
        if let Some(key) = EdgeKey::from_corners(&router_corners) {
            self.corridors.insert(
                key,
                StoredCorridor::Detailed {
                    links: acc_corridors,
                },
            );
        }
        {
            let mut scope = self.scope.borrow_mut();
            scope.stats.whpa_refinements = scope.stats.whpa_refinements.saturating_add(1);
        }
        Ok(WalkEdge {
            corners: router_corners,
            duration_s,
            length_yd,
            approximate: None,
            tiles_missing,
        })
    }
}

/// Outcome of one lookahead refinement step inside a read-locked `NavQuery`.
enum RefineStepOutcome {
    Advanced {
        next_idx: usize,
        corners: Vec<PathCorner>,
        corridor: Corridor,
    },
    NeedBorderAdts(Vec<AdtKey>),
    StraightFallback,
}

/// Nudges a border portal position slightly inside `adt` so single-ADT snaps land reliably inside `adt`.
fn inset_portal_into_adt(pos: WorldPoint, adt: AdtKey) -> WorldPoint {
    let bounds = adt.bounds();
    #[allow(
        clippy::cast_possible_truncation,
        reason = "ADT bounds in frame F fit cleanly in f32"
    )]
    let (min_x, max_x, min_y, max_y) = (
        bounds.min_x as f32,
        bounds.max_x as f32,
        bounds.min_y as f32,
        bounds.max_y as f32,
    );
    let x = if (pos.x - min_x).abs() <= WHPA_PORTAL_INSET_YD {
        min_x + WHPA_PORTAL_INSET_YD
    } else if (pos.x - max_x).abs() <= WHPA_PORTAL_INSET_YD {
        max_x - WHPA_PORTAL_INSET_YD
    } else {
        pos.x
    };
    let y = if (pos.y - min_y).abs() <= WHPA_PORTAL_INSET_YD {
        min_y + WHPA_PORTAL_INSET_YD
    } else if (pos.y - max_y).abs() <= WHPA_PORTAL_INSET_YD {
        max_y - WHPA_PORTAL_INSET_YD
    } else {
        pos.y
    };
    WorldPoint { x, y, z: pos.z }
}

/// Snaps a border portal inside `adt` using the same inset and tolerance as `WHPA` edge baking.
fn snap_portal_in_adt(
    query: &mut NavQuery<'_>,
    pos: WorldPoint,
    adt: AdtKey,
    cost: &CostProfile,
    region: Option<&dyn RegionRule>,
) -> Result<Option<Snap>, OracleError> {
    let inset = inset_portal_into_adt(pos, adt);
    if let Some(snap) = query.snap(
        inset,
        WHPA_PORTAL_SNAP_XY_YD,
        WHPA_PORTAL_SNAP_Z_YD,
        cost,
        region,
    )? {
        return Ok(Some(snap));
    }
    Ok(query.snap(
        inset,
        WHPA_PORTAL_SNAP_WIDE_XY_YD,
        WHPA_PORTAL_SNAP_WIDE_Z_YD,
        cost,
        region,
    )?)
}

/// Picks the ADT owning `point` that has at least one `WHPA` portal on `island`.
fn pick_portal_adt(
    whpa: &WhpaGraph,
    world: &navmesh::NavWorld,
    point: WorldPoint,
    island: u32,
) -> Option<AdtKey> {
    let has_island_portal = |adt: AdtKey| -> bool {
        whpa.adt_portals(adt)
            .iter()
            .any(|&pid| whpa.portal(pid).is_some_and(|p| p.island == island))
    };
    if let Ok(primary) = AdtKey::containing(f64::from(point.x), f64::from(point.y)) {
        if has_island_portal(primary) {
            return Some(primary);
        }
    }
    let box_near = BakeBox {
        min_x: f64::from(point.x) - f64::from(WHPA_PORTAL_SNAP_XY_YD),
        min_y: f64::from(point.y) - f64::from(WHPA_PORTAL_SNAP_XY_YD),
        max_x: f64::from(point.x) + f64::from(WHPA_PORTAL_SNAP_XY_YD),
        max_y: f64::from(point.y) + f64::from(WHPA_PORTAL_SNAP_XY_YD),
    };
    world
        .adts_in_box(&box_near)
        .into_iter()
        .find(|&adt| has_island_portal(adt))
}

/// Returns the ADT owning `portal` for single-ADT snaps and windowed refinement: `enter_adt`
/// for border portals shared with `enter_adt`, or `portal.adt_a` for cross-ADT links whose
/// destination portal resides in a different ADT than `edge.adt`.
fn portal_owner_adt(enter_adt: AdtKey, portal: &navmesh::WhpaPortal) -> AdtKey {
    if enter_adt == portal.adt_a || enter_adt == portal.adt_b {
        enter_adt
    } else {
        portal.adt_a
    }
}

/// Returns the distinct ADTs required to refine one windowed step entering `next_wp` (one ADT for
/// intra-ADT steps; both `[enter_adt, portal_adt]` for cross-ADT elevator link steps).
fn windowed_step_adts(next_wp: &RefineWaypoint) -> Vec<AdtKey> {
    if next_wp.portal_adt == next_wp.enter_adt {
        vec![next_wp.enter_adt]
    } else {
        vec![next_wp.enter_adt, next_wp.portal_adt]
    }
}

/// Pushes `adt` into `list` only when not already present.
fn push_unique_adt(list: &mut Vec<AdtKey>, adt: AdtKey) {
    if !list.contains(&adt) {
        list.push(adt);
    }
}

/// Collects outer boundary portals (and cross-ADT links) of `neighborhood` on `island`, paired
/// with an owning ADT inside `neighborhood`.
fn neighborhood_outer_portals(
    whpa: &WhpaGraph,
    neighborhood: &[AdtKey],
    island: u32,
) -> Vec<(u32, AdtKey)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for &adt in neighborhood {
        for &pid in whpa.adt_portals(adt) {
            let Some(portal) = whpa.portal(pid) else {
                continue;
            };
            if portal.island != island {
                continue;
            }
            let is_cross_link = portal.adt_a == portal.adt_b;
            let leaves_neighborhood =
                !neighborhood.contains(&portal.adt_a) || !neighborhood.contains(&portal.adt_b);
            if (is_cross_link || leaves_neighborhood) && seen.insert(pid) {
                out.push((pid, adt));
            }
        }
    }
    out
}

/// Builds the coarse [`WalkEdge`] and deferred [`WhpaCorridorPlan`] from a [`navmesh::WhpaPath`].
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "pure builder assembling coarse walk edge and corridor plan from a WHPA path"
)]
fn build_coarse_whpa_result(
    whpa: &WhpaGraph,
    whpa_path: &navmesh::WhpaPath,
    from_snap: &Snap,
    to_snap: &Snap,
    from_adts: &[AdtKey],
    to_adts: &[AdtKey],
    entries: &[EndpointPortalLink],
    exits: &[EndpointPortalLink],
    cost: &CostProfile,
    ground_speed: f64,
    region_kind: WhpaRegionKind,
    tiles_missing: bool,
) -> Option<(WalkEdge, WhpaCorridorPlan)> {
    let from_adt = *from_adts.first()?;
    let to_adt = *to_adts.first()?;
    let first_step = whpa_path.steps.first()?;
    let last_step = whpa_path.steps.last()?;
    let chosen_entry = entries
        .iter()
        .find(|e| e.portal_id == first_step.portal_id)?;
    let chosen_exit = exits.iter().find(|e| e.portal_id == last_step.portal_id)?;

    let mut duration_s = chosen_entry.duration_s + chosen_exit.duration_s;
    let mut length_yd = chosen_entry.length_yd + chosen_exit.length_yd;
    for step in &whpa_path.steps {
        if let Some(edge_idx) = step.via_edge {
            let unpenalized = whpa.edge_cost(edge_idx, cost, None)?;
            duration_s += f64::from(unpenalized) / ground_speed;
            if let Some(edge) = whpa.edge(edge_idx) {
                length_yd +=
                    f64::from(edge.ground_yd) + f64::from(edge.steep_yd) + f64::from(edge.swim_yd);
            }
        }
    }

    let mut corners = Vec::with_capacity(whpa_path.steps.len() + 2);
    corners.push(Corner {
        point: from_snap.point,
        area: from_snap.area,
        indoor: from_snap.indoor,
        link_id: None,
    });
    let mut waypoints = Vec::with_capacity(whpa_path.steps.len() + 2);
    waypoints.push(RefineWaypoint {
        pos: from_snap.point,
        enter_adt: from_adt,
        portal_adt: from_adt,
        area: from_snap.area,
        is_endpoint: true,
    });

    let mut corridor_adts =
        Vec::with_capacity(whpa_path.corridor_adts.len() + from_adts.len() + to_adts.len());
    for &adt in from_adts {
        push_unique_adt(&mut corridor_adts, adt);
    }
    for &adt in &whpa_path.corridor_adts {
        push_unique_adt(&mut corridor_adts, adt);
    }
    for &adt in to_adts {
        push_unique_adt(&mut corridor_adts, adt);
    }

    for step in &whpa_path.steps {
        let portal = whpa.portal(step.portal_id)?;
        let enter_adt = step.via_adt.unwrap_or_else(|| {
            from_adts
                .iter()
                .copied()
                .find(|&a| a == portal.adt_a || a == portal.adt_b)
                .unwrap_or(from_adt)
        });
        let portal_adt = portal_owner_adt(enter_adt, portal);
        push_unique_adt(&mut corridor_adts, portal_adt);
        if corners
            .last()
            .is_none_or(|prev| !points_bit_eq(prev.point, portal.pos))
        {
            corners.push(Corner {
                point: portal.pos,
                area: portal.area,
                indoor: false,
                link_id: None,
            });
        }
        waypoints.push(RefineWaypoint {
            pos: portal.pos,
            enter_adt,
            portal_adt,
            area: portal.area,
            is_endpoint: false,
        });
    }

    if corners
        .last()
        .is_none_or(|prev| !points_bit_eq(prev.point, to_snap.point))
    {
        corners.push(Corner {
            point: to_snap.point,
            area: to_snap.area,
            indoor: to_snap.indoor,
            link_id: None,
        });
    }
    waypoints.push(RefineWaypoint {
        pos: to_snap.point,
        enter_adt: to_adt,
        portal_adt: to_adt,
        area: to_snap.area,
        is_endpoint: true,
    });

    let coarse_edge = WalkEdge {
        corners,
        duration_s,
        length_yd,
        approximate: None,
        tiles_missing,
    };
    let plan = WhpaCorridorPlan {
        waypoints,
        corridor_adts,
        region_kind,
        tiles_missing,
    };
    Some((coarse_edge, plan))
}

/// Snaps a refinement waypoint inside `query`, falling back to relaxed radii when needed.
fn snap_refine_waypoint(
    query: &mut NavQuery<'_>,
    wp: &RefineWaypoint,
    inset_for_single_adt: bool,
    cost: &CostProfile,
    region: Option<&dyn RegionRule>,
) -> Result<Option<Snap>, OracleError> {
    if wp.is_endpoint {
        if let Some(snap) = query.snap(wp.pos, RESNAP_XY_YD, RESNAP_Z_YD, cost, region)? {
            return Ok(Some(snap));
        }
        return Ok(query.snap(
            wp.pos,
            WHPA_PORTAL_SNAP_XY_YD,
            WHPA_PORTAL_SNAP_Z_YD,
            cost,
            None,
        )?);
    }
    if inset_for_single_adt {
        return snap_portal_in_adt(query, wp.pos, wp.portal_adt, cost, region);
    }
    if let Some(snap) = query.snap(
        wp.pos,
        WHPA_PORTAL_SNAP_XY_YD,
        WHPA_PORTAL_SNAP_Z_YD,
        cost,
        region,
    )? {
        return Ok(Some(snap));
    }
    snap_portal_in_adt(query, wp.pos, wp.portal_adt, cost, region)
}

/// Executes one lookahead corridor refinement step from `waypoints[idx]`, shrinking stride from
/// `max_stride` down to `1` if a multi-ADT jump hits an unloaded tile or incomplete search.
#[allow(
    clippy::too_many_arguments,
    reason = "single lookahead corridor step over a read-locked query"
)]
fn refine_step_in_query(
    slot: &MapSlot,
    query: &mut NavQuery<'_>,
    waypoints: &[RefineWaypoint],
    idx: usize,
    max_stride: usize,
    cur_snap: &mut Option<Snap>,
    cost: &CostProfile,
    region: Option<&dyn RegionRule>,
    blocked_fallback_penalty: Option<&dyn RegionRule>,
) -> Result<RefineStepOutcome, OracleError> {
    if cur_snap.is_none() {
        let start_wp = &waypoints[idx];
        let inset_adt = waypoints[idx + 1].enter_adt;
        let start_with_adt = RefineWaypoint {
            enter_adt: inset_adt,
            portal_adt: inset_adt,
            ..*start_wp
        };
        let single_adt = max_stride <= 1;
        *cur_snap = snap_refine_waypoint(query, &start_with_adt, single_adt, cost, region)?;
        if cur_snap.is_none() {
            *cur_snap = snap_refine_waypoint(query, &start_with_adt, true, cost, None)?;
        }
    }
    let Some(start) = cur_snap.clone() else {
        return Ok(RefineStepOutcome::StraightFallback);
    };

    let mut stride = max_stride.max(1);
    loop {
        let target = idx + stride;
        let single_adt = stride == 1;
        let target_snap =
            snap_refine_waypoint(query, &waypoints[target], single_adt, cost, region)?;
        if let Some(end) = target_snap {
            match query.path(&start, &end, cost, region)? {
                PathOutcome::Complete {
                    corners, corridor, ..
                } => {
                    *cur_snap = Some(end);
                    return Ok(RefineStepOutcome::Advanced {
                        next_idx: target,
                        corners,
                        corridor,
                    });
                }
                PathOutcome::NeedAdts(missing) if single_adt => {
                    let loadable: Vec<AdtKey> = missing
                        .into_iter()
                        .filter(|adt| !slot.is_unloadable(*adt))
                        .collect();
                    if !loadable.is_empty() {
                        return Ok(RefineStepOutcome::NeedBorderAdts(loadable));
                    }
                }
                PathOutcome::Incomplete { .. } if single_adt => {
                    if let Some(pen) = blocked_fallback_penalty {
                        if let PathOutcome::Complete {
                            corners, corridor, ..
                        } = query.path(&start, &end, cost, Some(pen))?
                        {
                            *cur_snap = Some(end);
                            return Ok(RefineStepOutcome::Advanced {
                                next_idx: target,
                                corners,
                                corridor,
                            });
                        }
                    }
                }
                PathOutcome::NeedAdts(_) | PathOutcome::Incomplete { .. } => {}
            }
        }
        if stride <= 1 {
            return Ok(RefineStepOutcome::StraightFallback);
        }
        stride = (stride / 2).max(1);
    }
}

/// Appends a straight fallback segment between two waypoints when a single-ADT refinement step
/// cannot complete (for example due to an unloadable corridor tile).
fn append_straight_waypoint(
    target: &mut Vec<PathCorner>,
    from: &RefineWaypoint,
    to: &RefineWaypoint,
) {
    let seg = [
        PathCorner {
            point: from.pos,
            area: from.area,
            indoor: false,
            link_id: None,
        },
        PathCorner {
            point: to.pos,
            area: to.area,
            indoor: false,
            link_id: None,
        },
    ];
    append_path_corners(target, &seg);
}

/// Appends `more` corners onto `target`, skipping the first corner when it duplicates the last point.
fn append_path_corners(target: &mut Vec<PathCorner>, more: &[PathCorner]) {
    let skip = usize::from(
        target
            .last()
            .zip(more.first())
            .is_some_and(|(last, first)| points_bit_eq(last.point, first.point)),
    );
    target.extend_from_slice(&more[skip..]);
}

/// Result of resolving a [`SnappedPoint`] under an active query.
enum ResolveSnap {
    Ready(Snap),
    NeedAdts(Vec<AdtKey>),
    Absent,
}

/// Outcome of one read-locked search round in [`NavMeshOracle::walk`].
enum WalkRound {
    Complete {
        corners: Vec<PathCorner>,
        corridor: Corridor,
        length_yd: f64,
    },
    Done(WalkOutcome),
    NeedAdts(Vec<AdtKey>),
    Escalate,
    ChainFallback {
        from_snap: Snap,
        to_snap: Snap,
        corners: Vec<PathCorner>,
        corridor: Corridor,
    },
}

/// Returns loadable non-resident ADTs intersecting `point +- extent_yd`.
fn missing_loadable_adts_near(
    slot: &MapSlot,
    world: &navmesh::NavWorld,
    point: WorldPoint,
    extent_yd: f32,
) -> Vec<AdtKey> {
    let box_small = BakeBox {
        min_x: f64::from(point.x) - f64::from(extent_yd),
        min_y: f64::from(point.y) - f64::from(extent_yd),
        max_x: f64::from(point.x) + f64::from(extent_yd),
        max_y: f64::from(point.y) + f64::from(extent_yd),
    };
    world
        .adts_in_box(&box_small)
        .into_iter()
        .filter(|adt| !world.is_resident(*adt) && !slot.is_unloadable(*adt))
        .collect()
}

/// Returns resident ADTs intersecting `a +- RESNAP_XY_YD` or `b +- RESNAP_XY_YD`.
fn resident_adts_near_pair(world: &navmesh::NavWorld, a: WorldPoint, b: WorldPoint) -> Vec<AdtKey> {
    let mut set = BTreeSet::new();
    for pt in [a, b] {
        let box_small = BakeBox {
            min_x: f64::from(pt.x) - f64::from(RESNAP_XY_YD),
            min_y: f64::from(pt.y) - f64::from(RESNAP_XY_YD),
            max_x: f64::from(pt.x) + f64::from(RESNAP_XY_YD),
            max_y: f64::from(pt.y) + f64::from(RESNAP_XY_YD),
        };
        for adt in world.adts_in_box(&box_small) {
            if world.is_resident(adt) {
                set.insert(adt);
            }
        }
    }
    set.into_iter().collect()
}

/// Resolves a [`SnappedPoint`] to its `navmesh::Snap` under an active `query`, or reports missing
/// ADTs that must be loaded before re-snapping a foreign or evicted handle.
fn resolve_snap_in_query(
    slot: &MapSlot,
    handles: &mut HashMap<u64, Snap>,
    sp: &SnappedPoint,
    cost: &CostProfile,
    world: &navmesh::NavWorld,
    query: &mut NavQuery<'_>,
) -> Result<ResolveSnap, OracleError> {
    // Check ADT residency before reusing a cached handle so an evicted tile reloads and re-snaps cleanly.
    let loadable = missing_loadable_adts_near(slot, world, sp.point, RESNAP_XY_YD);
    if !loadable.is_empty() {
        handles.remove(&sp.handle);
        return Ok(ResolveSnap::NeedAdts(loadable));
    }
    if let Some(snap) = handles.get(&sp.handle) {
        return Ok(ResolveSnap::Ready(snap.clone()));
    }
    match query.snap(sp.point, RESNAP_XY_YD, RESNAP_Z_YD, cost, None)? {
        Some(snap) => {
            handles.insert(sp.handle, snap.clone());
            Ok(ResolveSnap::Ready(snap))
        }
        None => Ok(ResolveSnap::Absent),
    }
}

/// Outcome of one read-locked loop in [`NavMeshOracle::run_chained_fallback`].
enum ChainStep {
    Complete(Vec<PathCorner>, Corridor),
    NeedAdts(Vec<AdtKey>),
    TilesMissing,
    Failed,
    Exhausted,
}

/// Short-lived [`SnapBackend`] borrowing an already-locked `NavWorld` and a single `NavQuery` so an
/// entire `snap` call without load rounds creates only one query.
struct LockedSnapBackend<'w, 'c> {
    slot: &'w MapSlot,
    world: &'w navmesh::NavWorld,
    query: NavQuery<'w>,
    cost: &'c CostProfile,
    clock: &'c dyn Clock,
    deadline: Deadline,
    pending_load: Option<Vec<AdtKey>>,
    touched_resident: Vec<AdtKey>,
    truncations: u32,
}

impl LockedSnapBackend<'_, '_> {
    /// Checks the request deadline before each query operation.
    fn check_deadline(&self) -> Result<(), OracleError> {
        if self.deadline.passed(self.clock) {
            return Err(OracleError::DeadlinePassed);
        }
        Ok(())
    }

    /// Splits `missing` into loadable ADTs vs unloadable ADTs.
    fn partition_missing(&self, missing: &[AdtKey]) -> (Vec<AdtKey>, bool) {
        let mut loadable = Vec::new();
        let mut saw_unloadable = false;
        for &adt in missing {
            if self.slot.is_unloadable(adt) {
                saw_unloadable = true;
            } else {
                loadable.push(adt);
            }
        }
        (loadable, saw_unloadable)
    }

    /// Records resident ADTs intersecting `bounds` so they are pinned after the read lock drops.
    fn record_resident_in_box(&mut self, bounds: &BakeBox) {
        for adt in self.world.adts_in_box(bounds) {
            if self.world.is_resident(adt) && !self.touched_resident.contains(&adt) {
                self.touched_resident.push(adt);
            }
        }
    }
}

impl SnapBackend for LockedSnapBackend<'_, '_> {
    type Level = Snap;

    fn column(
        &mut self,
        _map_id: u32,
        x: f64,
        y: f64,
        half_extent_yd: f32,
    ) -> Result<BackendColumn<Self::Level>, OracleError> {
        self.check_deadline()?;
        let x32 = coord_to_f32(x)?;
        let y32 = coord_to_f32(y)?;
        let col = self
            .query
            .snap_xy(x32, y32, half_extent_yd, self.cost, None)?;
        let (loadable, saw_unloadable) = self.partition_missing(&col.missing);
        if !loadable.is_empty() {
            self.pending_load = Some(loadable);
            return Err(OracleError::Adapter(NavError::InvalidArgument(
                "load round required",
            )));
        }
        if col.truncated {
            self.truncations = self.truncations.saturating_add(1);
        }
        let bounds = BakeBox {
            min_x: x - f64::from(half_extent_yd),
            min_y: y - f64::from(half_extent_yd),
            max_x: x + f64::from(half_extent_yd),
            max_y: y + f64::from(half_extent_yd),
        };
        self.record_resident_in_box(&bounds);
        let levels = col.levels(SNAP_LEVEL_BAND_YD);
        let empty = col.candidates.is_empty();
        Ok(BackendColumn {
            levels,
            empty,
            truncated: col.truncated,
            tiles_missing: saw_unloadable,
        })
    }

    fn escapes(&mut self, level: &Self::Level) -> Result<bool, OracleError> {
        self.check_deadline()?;
        match self.query.component_escapes(
            level,
            ESCAPE_RADIUS_YD,
            ESCAPE_MAX_VISITED,
            self.cost,
            None,
        )? {
            EscapeOutcome::Escapes => Ok(true),
            EscapeOutcome::Closed => Ok(false),
            EscapeOutcome::NeedAdts(missing) => {
                let (loadable, _saw_unloadable) = self.partition_missing(&missing);
                if !loadable.is_empty() {
                    self.pending_load = Some(loadable);
                    return Err(OracleError::Adapter(NavError::InvalidArgument(
                        "load round required",
                    )));
                }
                // All missing ADTs around the circle are unloadable; cannot prove the pocket is closed.
                Ok(true)
            }
        }
    }

    fn point(&self, level: &Self::Level) -> WorldPoint {
        level.point
    }

    fn moved_yd(&self, level: &Self::Level) -> f32 {
        level.moved_yd
    }
}

impl NavOracle for NavMeshOracle<'_> {
    fn snap(&mut self, input: SnapInput, cost: &CostProfile) -> Result<SnapResult, OracleError> {
        loop {
            self.check_deadline()?;
            let (outcome, pending_load, touched, truncations) = {
                let world = self.slot.read_world();
                let query = world.query(self.small_pool)?;
                {
                    let mut scope = self.scope.borrow_mut();
                    scope.stats.queries_created = scope.stats.queries_created.saturating_add(1);
                }
                let mut backend = LockedSnapBackend {
                    slot: &self.slot,
                    world: &world,
                    query,
                    cost,
                    clock: self.clock,
                    deadline: self.deadline,
                    pending_load: None,
                    touched_resident: Vec::new(),
                    truncations: 0,
                };
                let res = snap_point(&mut backend, &input);
                (
                    res,
                    backend.pending_load,
                    backend.touched_resident,
                    backend.truncations,
                )
            };

            if truncations > 0 {
                let mut scope = self.scope.borrow_mut();
                scope.stats.snap_truncations =
                    scope.stats.snap_truncations.saturating_add(truncations);
            }

            if let Some(adts) = pending_load {
                self.load_adts(&adts, false)?;
                continue;
            }

            if !touched.is_empty() {
                self.pin_resident(&touched)?;
            }

            let (mut result, chosen) = outcome?;
            if let (SnapResult::Snapped { at, .. }, Some(snap_level)) = (&mut result, chosen) {
                let mut scope = self.scope.borrow_mut();
                let handle = scope.alloc_handle();
                at.handle = handle;
                scope.pins.mark_permanent();
                self.handles.insert(handle, snap_level);
            } else {
                self.scope.borrow_mut().pins.release_transient();
            }
            return Ok(result);
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "cohesive walk-edge search loop coordinating handle re-snap, NeedAdts loads, escalation and chained fallback"
    )]
    fn walk(
        &mut self,
        from: &SnappedPoint,
        to: &SnappedPoint,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
    ) -> Result<WalkOutcome, OracleError> {
        let _pin_guard = TransientPinGuard(Rc::clone(&self.scope));
        self.check_deadline()?;

        // Check cached WISL island ids before locking or preloading any tiles.
        if let (Some(from_snap), Some(to_snap)) =
            (self.handles.get(&from.handle), self.handles.get(&to.handle))
        {
            if from_snap.island != to_snap.island {
                return Ok(WalkOutcome::Absent {
                    closest: Some(from_snap.point),
                });
            }
        }

        // Long ground walks use baked WHPA v1 (single-ADT entry/exit Detour + in-memory HPA* A*)
        // without loading intermediate tiles; corridor-only Detour refinement runs in refine_walk.
        if distance_2d(from.point, to.point) > WHPA_DISTANCE_YD && self.slot.whpa().is_some() {
            if let Some(region_kind) = WhpaRegionKind::classify(region) {
                if let Some(outcome) = self.try_walk_whpa(from, to, cost, region, region_kind)? {
                    return Ok(outcome);
                }
            }
        }

        let mut use_large = distance_2d(from.point, to.point) > LARGE_POOL_DISTANCE_YD;
        let mut tiles_missing = false;
        let mut band_preloaded = self.cache.residency() != Residency::Lazy;

        loop {
            self.check_deadline()?;
            let round = {
                let world = self.slot.read_world();
                let pool_size = if use_large {
                    self.large_pool
                } else {
                    self.small_pool
                };
                let mut query = world.query(pool_size)?;
                {
                    let mut scope = self.scope.borrow_mut();
                    scope.stats.queries_created = scope.stats.queries_created.saturating_add(1);
                }

                let from_snap = match resolve_snap_in_query(
                    &self.slot,
                    &mut self.handles,
                    from,
                    cost,
                    &world,
                    &mut query,
                )? {
                    ResolveSnap::Ready(s) => s,
                    ResolveSnap::NeedAdts(adts) => {
                        drop(query);
                        drop(world);
                        let batch = self.load_adts(&adts, false)?;
                        tiles_missing |= batch.tiles_missing;
                        continue;
                    }
                    ResolveSnap::Absent => {
                        return Ok(WalkOutcome::Absent { closest: None });
                    }
                };
                let to_snap = match resolve_snap_in_query(
                    &self.slot,
                    &mut self.handles,
                    to,
                    cost,
                    &world,
                    &mut query,
                )? {
                    ResolveSnap::Ready(s) => s,
                    ResolveSnap::NeedAdts(adts) => {
                        drop(query);
                        drop(world);
                        let batch = self.load_adts(&adts, false)?;
                        tiles_missing |= batch.tiles_missing;
                        continue;
                    }
                    ResolveSnap::Absent => {
                        return Ok(WalkOutcome::Absent { closest: None });
                    }
                };

                // Check WISL island compatibility on freshly resolved foreign handles BEFORE
                // band_preload loads intermediate tiles for disconnected endpoints.
                if from_snap.island != to_snap.island {
                    return Ok(WalkOutcome::Absent {
                        closest: Some(from_snap.point),
                    });
                }

                if !band_preloaded {
                    let to_preload =
                        self.collect_band_preload_adts(&world, from_snap.point, to_snap.point);
                    band_preloaded = true;
                    if !to_preload.is_empty() {
                        let endpoint_adts =
                            resident_adts_near_pair(&world, from_snap.point, to_snap.point);
                        drop(query);
                        drop(world);
                        // Protect endpoint ADTs from eviction during unpinned preload when within pin cap.
                        let _ = self.pin_resident(&endpoint_adts);
                        self.load_adts(&to_preload, true)?;
                        continue;
                    }
                }

                match query.path(&from_snap, &to_snap, cost, region)? {
                    PathOutcome::Complete {
                        corners,
                        corridor,
                        length_yd,
                        ..
                    } => WalkRound::Complete {
                        corners,
                        corridor,
                        length_yd: f64::from(length_yd),
                    },
                    PathOutcome::NeedAdts(missing) => {
                        let (loadable, saw_unloadable) = self.partition_missing(&missing);
                        tiles_missing |= saw_unloadable;
                        if loadable.is_empty() {
                            WalkRound::Done(WalkOutcome::Unknown {
                                reason: UnknownReason::Tiles,
                                closest: None,
                            })
                        } else {
                            WalkRound::NeedAdts(loadable)
                        }
                    }
                    PathOutcome::Incomplete {
                        corners,
                        out_of_nodes: false,
                        ..
                    } => WalkRound::Done(WalkOutcome::Absent {
                        closest: corners.last().map(|c| c.point),
                    }),
                    PathOutcome::Incomplete {
                        corners,
                        corridor,
                        out_of_nodes: true,
                    } => {
                        if use_large {
                            WalkRound::ChainFallback {
                                from_snap,
                                to_snap,
                                corners,
                                corridor,
                            }
                        } else {
                            WalkRound::Escalate
                        }
                    }
                }
            };

            match round {
                WalkRound::Complete {
                    corners,
                    corridor,
                    length_yd,
                } => {
                    let edge = self.build_found_edge(
                        &corners,
                        vec![(corridor, corners.clone())],
                        length_yd,
                        None,
                        tiles_missing,
                    );
                    return Ok(edge);
                }
                WalkRound::Done(outcome) => return Ok(outcome),
                WalkRound::NeedAdts(loadable) => {
                    let batch = self.load_adts(&loadable, false)?;
                    tiles_missing |= batch.tiles_missing;
                    if batch.loaded == 0 && batch.pinned_resident == 0 {
                        return Ok(WalkOutcome::Unknown {
                            reason: UnknownReason::Tiles,
                            closest: None,
                        });
                    }
                }
                WalkRound::Escalate => {
                    use_large = true;
                    let mut scope = self.scope.borrow_mut();
                    scope.stats.searches_escalated =
                        scope.stats.searches_escalated.saturating_add(1);
                }
                WalkRound::ChainFallback {
                    from_snap,
                    to_snap,
                    corners,
                    corridor,
                } => {
                    return self.run_chained_fallback(
                        &from_snap,
                        &to_snap,
                        cost,
                        region,
                        corners,
                        corridor,
                        tiles_missing,
                    );
                }
            }
        }
    }

    fn densify(&mut self, edge: &WalkEdge, step_yd: f32) -> Result<Vec<WorldPoint>, OracleError> {
        if edge.corners.len() < 2 || !step_yd.is_finite() || step_yd <= 0.0 {
            return Ok(edge.corners.iter().map(|c| c.point).collect());
        }
        self.check_deadline()?;

        let Some(key) = EdgeKey::from_corners(&edge.corners) else {
            return Ok(Vec::new());
        };
        let Some(StoredCorridor::Detailed { links }) = self.corridors.get(&key) else {
            return Ok(linear_densify(&edge.corners, step_yd));
        };

        let world = self.slot.read_world();
        let query = world.query(self.small_pool)?;
        {
            let mut scope = self.scope.borrow_mut();
            scope.stats.queries_created = scope.stats.queries_created.saturating_add(1);
        }

        let mut points: Vec<WorldPoint> = Vec::new();
        for (corridor, link_corners) in links {
            match query.sample_heights(corridor, link_corners, step_yd) {
                Ok(samples) => {
                    let start = usize::from(
                        points
                            .last()
                            .zip(samples.first())
                            .is_some_and(|(last, first)| points_bit_eq(*last, first.point)),
                    );
                    for sample in &samples[start..] {
                        points.push(sample.point);
                    }
                }
                Err(NavError::InvalidArgument(msg)) => {
                    return Err(OracleError::Adapter(NavError::InvalidArgument(msg)));
                }
                Err(_) => {
                    return Ok(linear_densify(&edge.corners, step_yd));
                }
            }
        }
        Ok(points)
    }

    fn is_unrefined(&self, edge: &WalkEdge) -> bool {
        let Some(key) = EdgeKey::from_corners(&edge.corners) else {
            return false;
        };
        matches!(self.corridors.get(&key), Some(StoredCorridor::Whpa(_)))
    }

    fn refine_walk(
        &mut self,
        edge: &WalkEdge,
        cost: &CostProfile,
        blocked: Option<&dyn RegionRule>,
        penalty: Option<&dyn RegionRule>,
    ) -> Result<WalkEdge, OracleError> {
        let Some(key) = EdgeKey::from_corners(&edge.corners) else {
            return Ok(edge.clone());
        };
        let plan = match self.corridors.get(&key) {
            Some(StoredCorridor::Whpa(plan)) => plan.clone(),
            _ => return Ok(edge.clone()),
        };
        self.refine_whpa_plan(&plan, cost, blocked, penalty)
    }
}

#[cfg(test)]
mod whpa_unit_tests {
    use super::*;
    use navmesh::WhpaPortal;
    use routedata::curated::{CuratedConstants, Estimated};
    use routedata::danger::Faction;
    use routedata::settings::MovementMode;
    use std::collections::BTreeSet;

    use crate::model::{ResolvedOptions, ResolvedProfile, VariantKind};

    fn make_constants(remount_s: f64) -> CuratedConstants {
        CuratedConstants {
            flight_speed_yd_s: Estimated {
                value: 30.0,
                is_estimated: false,
            },
            hearthstone_cast_s: Estimated {
                value: 10.0,
                is_estimated: false,
            },
            board_s: Estimated {
                value: 3.0,
                is_estimated: false,
            },
            alight_s: Estimated {
                value: 2.0,
                is_estimated: false,
            },
            flight_connect_s: Estimated {
                value: 1.5,
                is_estimated: false,
            },
            remount_s: Estimated {
                value: remount_s,
                is_estimated: false,
            },
        }
    }

    #[test]
    fn cross_adt_link_waypoint_carries_target_portal_adt() {
        let adt_a = AdtKey::new(32, 32).expect("adt_a");
        let adt_b = AdtKey::new(33, 32).expect("adt_b");

        let border_portal = WhpaPortal {
            adt_a,
            adt_b,
            island: 1,
            area: SurfaceArea::Ground,
            pos: WorldPoint {
                x: -10.0,
                y: -533.33,
                z: 0.0,
            },
            width_yd: 12.0,
        };
        assert_eq!(portal_owner_adt(adt_a, &border_portal), adt_a);
        assert_eq!(portal_owner_adt(adt_b, &border_portal), adt_b);
        let border_wp = RefineWaypoint {
            pos: border_portal.pos,
            enter_adt: adt_a,
            portal_adt: portal_owner_adt(adt_a, &border_portal),
            area: border_portal.area,
            is_endpoint: false,
        };
        assert_eq!(windowed_step_adts(&border_wp), vec![adt_a]);

        let link_dest_portal = WhpaPortal {
            adt_a: adt_b,
            adt_b,
            island: 1,
            area: SurfaceArea::Ground,
            pos: WorldPoint {
                x: -10.0,
                y: -600.0,
                z: 0.0,
            },
            width_yd: 2.0,
        };
        assert_eq!(portal_owner_adt(adt_a, &link_dest_portal), adt_b);
        let cross_wp = RefineWaypoint {
            pos: link_dest_portal.pos,
            enter_adt: adt_a,
            portal_adt: portal_owner_adt(adt_a, &link_dest_portal),
            area: link_dest_portal.area,
            is_endpoint: false,
        };
        assert_eq!(windowed_step_adts(&cross_wp), vec![adt_a, adt_b]);
    }

    #[test]
    fn remount_fingerprint_tracks_mounted_remount_seconds() {
        let opts = ResolvedOptions {
            variants: vec![VariantKind::GroundOnly],
            avoid_steep: false,
            use_hearthstone: false,
            densify_yd: 0.0,
        };
        let walk_prof = ResolvedProfile {
            faction: Faction::Alliance,
            level: 60,
            movement_mode: MovementMode::Walk,
            speed_bonus_pct: 0,
            locked_taxi_node_ids: BTreeSet::new(),
            hearthstone: None,
            enemy_hub_warnings: false,
        };
        let mount_prof = ResolvedProfile {
            movement_mode: MovementMode::Mount100,
            ..walk_prof.clone()
        };
        let walk_a = CostModel::new(&walk_prof, &opts, &make_constants(3.0), &[]).expect("walk a");
        let walk_b = CostModel::new(&walk_prof, &opts, &make_constants(5.0), &[]).expect("walk b");
        assert_eq!(walk_a.remount_fingerprint(), 0);
        assert_eq!(walk_b.remount_fingerprint(), 0);

        let mount_a =
            CostModel::new(&mount_prof, &opts, &make_constants(3.0), &[]).expect("mount a");
        let mount_b =
            CostModel::new(&mount_prof, &opts, &make_constants(5.0), &[]).expect("mount b");
        assert_ne!(mount_a.remount_fingerprint(), 0);
        assert_ne!(mount_a.remount_fingerprint(), mount_b.remount_fingerprint());
    }
}
