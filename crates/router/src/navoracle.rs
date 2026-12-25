//! [`NavOracle`] and [`OracleSet`] over a real `navmesh::NavWorld` and [`TileCache`]
//! (part 04 sections 3.2, 5.1, 5.2, 5.4, 5.5 and 5.7).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use navmesh::{
    AdtKey, BakeBox, Corridor, CostProfile, EscapeOutcome, NavError, NavQuery, PathCorner,
    PathOutcome, QUERY_NODES_LARGE, QUERY_NODES_SMALL, RegionRule, Snap, TILE_YD, WorldPoint,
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
use crate::tilecache::{MapSlot, RequestPins, TileCache};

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

/// Fingerprint of a [`WalkEdge`]'s corner list used to look up its cached [`Corridor`]s for `densify`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct EdgeKey {
    first: [u32; 3],
    last: [u32; 3],
    len: usize,
}

impl EdgeKey {
    /// Computes the fingerprint of `corners`, or `None` when empty.
    fn from_corners(corners: &[Corner]) -> Option<Self> {
        let first = corners.first()?.point;
        let last = corners.last()?.point;
        Some(Self {
            first: [first.x.to_bits(), first.y.to_bits(), first.z.to_bits()],
            last: [last.x.to_bits(), last.y.to_bits(), last.z.to_bits()],
            len: corners.len(),
        })
    }
}

/// Stored corridor segments of a found walk edge (one entry for normal paths, multiple for chained
/// fallback paths) so [`NavMeshOracle::densify`] can sample heights via `NavQuery::sample_heights`.
struct StoredCorridor {
    links: Vec<(Corridor, Vec<PathCorner>)>,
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
                .insert(key, StoredCorridor { links: corridors });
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
        let Some(stored) = self.corridors.get(&key) else {
            return Ok(linear_densify(&edge.corners, step_yd));
        };

        let world = self.slot.read_world();
        let query = world.query(self.small_pool)?;
        {
            let mut scope = self.scope.borrow_mut();
            scope.stats.queries_created = scope.stats.queries_created.saturating_add(1);
        }

        let mut points: Vec<WorldPoint> = Vec::new();
        for (corridor, link_corners) in &stored.links {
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
}
