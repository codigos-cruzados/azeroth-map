//! Lazy goal-directed multi-criteria A* search over the augmented routing graph with edge-evaluation budget.

use std::cell::RefCell;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};

use navmesh::{Generation, RegionRule, WorldPoint};
use routedata::data::RouteData;
use serde_json::json;

use crate::api::{ErrorCode, PlanError};
use crate::budget::MAX_EDGE_EVALS;
use crate::clock::{Clock, Deadline};
use crate::cost::{CostModel, DangerKey, RegionKey};
use crate::edgecache::{
    EdgeCache, EdgeCacheKey, RequestEdgeKey, RequestEdges, RequestNodeKey,
    SHORT_TERMINAL_WALK_MAX_YD,
};
use crate::model::{MapPoint, PlanStats, ResolvedProfile, TerminalId, VariantKind};
use crate::oracle::{
    NavOracle, OracleError, OracleSet, SnappedPoint, UnknownReason, WalkEdge, WalkOutcome,
};
use crate::terminals::TerminalTable;

/// Danger exposure model injected by `router-danger-legs` (or faked in unit tests).
pub trait Exposure {
    /// Seconds of a walk edge spent in known danger.
    fn walk_danger_s(&self, map_id: u32, edge: &WalkEdge) -> f64;

    /// Returns 1 when a transport end point or hearthstone arrival lies in known danger, else 0.
    fn point_danger(&self, map_id: u32, point: [f64; 3]) -> u32;
}

/// Region rules per map for the `safer` variant; returns `None` for maps without a danger mask.
pub trait SaferRegions {
    /// Region rule that blocks danger cells on `map_id`.
    fn blocked(&self, map_id: u32) -> Option<&dyn RegionRule>;

    /// Region rule that penalizes danger cells on `map_id`.
    fn penalty(&self, map_id: u32) -> Option<&dyn RegionRule>;

    /// Hashable danger key identifying the active danger profile.
    fn key(&self) -> DangerKey;
}

/// Request-wide counter tracking walk-edge evaluations against the cap (`MAX_EDGE_EVALS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvalBudget {
    used: u32,
    max: u32,
}

impl Default for EvalBudget {
    fn default() -> Self {
        Self::new(MAX_EDGE_EVALS)
    }
}

impl EvalBudget {
    /// Creates a budget capped at `max` walk-edge evaluations.
    #[must_use]
    pub fn new(max: u32) -> Self {
        Self { used: 0, max }
    }

    /// Number of walk-edge evaluations performed so far.
    #[must_use]
    pub fn used(&self) -> u32 {
        self.used
    }

    /// Configured evaluation cap before deferring.
    #[must_use]
    pub fn max(&self) -> u32 {
        self.max
    }

    /// Remaining evaluations before the cap is reached.
    #[must_use]
    pub fn remaining(&self) -> u32 {
        self.max.saturating_sub(self.used)
    }

    /// True when the evaluation cap has been reached or exceeded.
    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.used >= self.max
    }

    /// Records one walk-edge evaluation in both this budget and `stats`.
    fn charge(&mut self, stats: &mut PlanStats) {
        self.used = self.used.saturating_add(1);
        stats.edge_evals = stats.edge_evals.saturating_add(1);
    }
}

/// One edge in a planned [`SegmentRoute`].
#[derive(Clone, Debug, PartialEq)]
pub enum RouteEdge {
    /// A navmesh walk edge on `map_id`.
    Walk {
        /// Map id of the walk edge.
        map_id: u32,
        /// Evaluated walk edge.
        edge: WalkEdge,
    },
    /// A taxi flight path.
    Flight {
        /// Taxi path id.
        path_id: u32,
    },
    /// One hop of a curated transport route.
    Ride {
        /// Key of the transport route.
        route_key: String,
        /// Index of the hop inside `route.hops`.
        hop: usize,
    },
    /// Hearthstone cast from the segment's start stop to the bind point.
    Hearth,
}

/// Planned route for one segment (`stops[k]` to `stops[k + 1]`).
#[derive(Clone, Debug, PartialEq)]
pub struct SegmentRoute {
    /// Ordered edges from start to end.
    pub edges: Vec<RouteEdge>,
    /// Total duration in seconds, including transfer times.
    pub duration_s: f64,
    /// Total fare in copper.
    pub fare_copper: u64,
    /// Total seconds spent in known danger.
    pub danger_s: f64,
    /// Number of transport or hearthstone arrivals in known danger.
    pub danger_stops: u32,
    /// True when a deferred walk edge had a lower key than the settled end cost (`search_capped`).
    pub capped: bool,
}

/// Reason a segment search failed to settle its destination.
#[derive(Clone, Debug, PartialEq)]
pub enum SegmentFailure {
    /// Proven unreachable for this profile (E9).
    Unreachable {
        /// Point on the destination map horizontally closest to the segment's end, if any.
        closest: Option<MapPoint>,
        /// Horizontal distance in yards from `closest` to the segment's end, if any.
        gap_yd: Option<f64>,
    },
    /// Planning deadline passed or node pool was exhausted without deciding reachability (E15).
    Timeout,
    /// Required navmesh tiles on `map_id` were unloadable or missing (E12).
    TilesUnavailable {
        /// Map whose tiles were unavailable.
        map_id: u32,
    },
    /// Query exceeded the ADT pin cap (E11).
    TooLarge,
    /// Unexpected internal or navmesh adapter error (E17).
    Internal(String),
}

impl SegmentFailure {
    /// Converts this failure into the C5 [`PlanError`] for `request_id` and `segment`.
    #[must_use]
    pub fn into_plan_error(self, request_id: Option<String>, segment: u32) -> PlanError {
        match self {
            SegmentFailure::Unreachable { closest, gap_yd } => {
                let detail = json!({
                    "segment": segment,
                    "closestApproach": closest,
                    "gapYd": gap_yd,
                });
                PlanError::new(ErrorCode::Unreachable, request_id, vec![detail])
            }
            SegmentFailure::Timeout => PlanError::new(ErrorCode::RouteTimeout, request_id, vec![]),
            SegmentFailure::TilesUnavailable { map_id } => {
                let detail = json!({ "mapId": map_id });
                PlanError::new(ErrorCode::NavmeshUnavailable, request_id, vec![detail])
            }
            SegmentFailure::TooLarge => {
                PlanError::new(ErrorCode::RouteTooLarge, request_id, vec![])
            }
            SegmentFailure::Internal(_) => {
                PlanError::new(ErrorCode::InternalError, request_id, vec![])
            }
        }
    }
}

/// One segment to plan.
#[derive(Clone, Copy, Debug)]
pub struct SegmentRequest<'a> {
    /// Zero-based index of the segment.
    pub index: u32,
    /// Snapped start stop.
    pub from: &'a SnappedPoint,
    /// Snapped end stop.
    pub to: &'a SnappedPoint,
    /// Optional snapped hearthstone bind point applicable to this segment.
    pub hearth: Option<&'a SnappedPoint>,
    /// Variant objective to optimize.
    pub objective: VariantKind,
}

/// Shared immutable and request-scoped inputs for [`search_segment`].
pub struct SearchContext<'a> {
    /// Loaded route-data generation.
    pub data: &'a RouteData,
    /// Per-map terminal tables.
    pub terminals: &'a BTreeMap<u32, TerminalTable>,
    /// Per-map navmesh generations for edge-cache keying.
    pub nav_generations: &'a BTreeMap<u32, Generation>,
    /// Validated request profile.
    pub profile: &'a ResolvedProfile,
    /// Cost model for this request.
    pub cost: &'a CostModel,
    /// Optional per-map danger region rules for `VariantKind::Safer`.
    pub safer_regions: Option<&'a dyn SaferRegions>,
    /// Danger exposure evaluator.
    pub exposure: &'a dyn Exposure,
    /// Cross-request LRU cache for terminal-to-terminal walk edges.
    pub edge_cache: &'a EdgeCache,
    /// Request-scoped cache for walk edges touching a stop or bind point.
    pub request_edges: &'a RefCell<RequestEdges>,
    /// Injected monotonic clock.
    pub clock: &'a dyn Clock,
    /// Request planning deadline.
    pub deadline: Deadline,
}

/// Arrival mode tracked in the search state `(node, arrived_by)` so transfer costs are exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum ArrivedBy {
    Walk,
    Flight,
    Ride,
    Hearth,
}

/// Search state in the augmented graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct State {
    node: usize,
    arrived: ArrivedBy,
}

/// Full multi-criteria cost accumulated along a path.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SearchCost {
    duration_s: f64,
    fare_copper: u64,
    danger_s: f64,
    danger_stops: u32,
}

impl SearchCost {
    const ZERO: Self = Self {
        duration_s: 0.0,
        fare_copper: 0,
        danger_s: 0.0,
        danger_stops: 0,
    };

    fn add_walk(self, duration_s: f64, danger_s: f64) -> Self {
        Self {
            duration_s: self.duration_s + duration_s,
            fare_copper: self.fare_copper,
            danger_s: self.danger_s + danger_s,
            danger_stops: self.danger_stops,
        }
    }

    fn add_transport(self, duration_s: f64, fare_copper: u64, danger_stops: u32) -> Self {
        Self {
            duration_s: self.duration_s + duration_s,
            fare_copper: self.fare_copper.saturating_add(fare_copper),
            danger_s: self.danger_s,
            danger_stops: self.danger_stops.saturating_add(danger_stops),
        }
    }
}

/// Compares two [`SearchCost`] values under the lexicographic order of `objective`.
fn compare_cost(objective: VariantKind, a: &SearchCost, b: &SearchCost) -> Ordering {
    match objective {
        VariantKind::Fastest | VariantKind::GroundOnly => a.duration_s.total_cmp(&b.duration_s),
        VariantKind::Cheapest => a
            .fare_copper
            .cmp(&b.fare_copper)
            .then_with(|| a.duration_s.total_cmp(&b.duration_s)),
        VariantKind::Safer => a
            .danger_s
            .total_cmp(&b.danger_s)
            .then_with(|| a.danger_stops.cmp(&b.danger_stops))
            .then_with(|| a.duration_s.total_cmp(&b.duration_s)),
    }
}

/// Node in the per-segment augmented graph.
struct GraphNode {
    point: SnappedPoint,
    terminal_id: Option<TerminalId>,
}

impl GraphNode {
    fn request_key(&self) -> RequestNodeKey {
        if let Some(id) = &self.terminal_id {
            RequestNodeKey::Terminal(id.clone())
        } else {
            RequestNodeKey::Point {
                map_id: self.point.map_id,
                x_bits: self.point.point.x.to_bits(),
                y_bits: self.point.point.y.to_bits(),
                z_bits: self.point.point.z.to_bits(),
                handle: self.point.handle,
            }
        }
    }
}

/// Precomputed exact-cost transport edge out of a graph node.
#[derive(Clone)]
struct TransportEdge {
    to: usize,
    arrived_by: ArrivedBy,
    edge: RouteEdge,
    duration_s: f64,
    fare_copper: u64,
    danger_stops: u32,
}

/// Priority-queue entry: either an exact-cost arrival or an unevaluated walk edge with a lower bound.
///
/// Ordered by `f_cost = g_cost + h`, then exact candidates before lazy walks, then smaller
/// heuristic estimate `h_s` (so goal nodes settle first on ties), then FIFO sequence number.
struct QueueItem {
    objective: VariantKind,
    f_cost: SearchCost,
    g_cost: SearchCost,
    h_s: f64,
    kind: QueueKind,
    seq: u64,
}

enum QueueKind {
    Candidate {
        state: State,
        parent: Option<(State, RouteEdge)>,
    },
    LazyWalk {
        from_state: State,
        to_node: usize,
        transfer_s: f64,
    },
}

impl QueueItem {
    fn is_lazy(&self) -> bool {
        matches!(self.kind, QueueKind::LazyWalk { .. })
    }
}

impl PartialEq for QueueItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for QueueItem {}

impl PartialOrd for QueueItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueItem {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_cost(self.objective, &self.f_cost, &other.f_cost)
            .then_with(|| self.is_lazy().cmp(&other.is_lazy()))
            .then_with(|| self.h_s.total_cmp(&other.h_s))
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

/// Deferred walk edge waiting past `MAX_EDGE_EVALS`.
struct DeferredWalk {
    objective: VariantKind,
    lb_f: SearchCost,
    lb_g: SearchCost,
    from_state: State,
    to_node: usize,
    transfer_s: f64,
    seq: u64,
}

impl PartialEq for DeferredWalk {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for DeferredWalk {}

impl PartialOrd for DeferredWalk {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DeferredWalk {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_cost(self.objective, &self.lb_f, &other.lb_f).then_with(|| self.seq.cmp(&other.seq))
    }
}

/// Slight downward factor applied to computed heuristic lower bounds so IEEE 754 triangle-inequality
/// rounding never violates admissibility or consistency.
const HEURISTIC_SAFETY_FACTOR: f64 = 1.0 - 1e-9;

/// Maximum horizontal distance in yards for the single-nearest-taxi fallback of a cross-map port
/// that has no same-map taxi node within [`SHORT_TERMINAL_WALK_MAX_YD`].
const PORT_FALLBACK_TAXI_RADIUS_YD: f64 = 2_500.0;

/// Returns true when a lazy walk edge between `from_idx` and `to_idx` is permitted under the
/// terminal-walk pruning rule: non-terminals (`start`, `end`, `bind`) are always preserved, and
/// terminal-to-terminal walks require distance `<= SHORT_TERMINAL_WALK_MAX_YD` or inclusion in the
/// single-nearest-taxi fallback set for remote cross-map ports.
fn terminal_walk_allowed(
    nodes: &[GraphNode],
    fallback_pairs: &HashSet<(usize, usize)>,
    from_idx: usize,
    to_idx: usize,
) -> bool {
    if nodes[from_idx].terminal_id.is_none() || nodes[to_idx].terminal_id.is_none() {
        return true;
    }
    let dist = horizontal_distance(nodes[from_idx].point.point, nodes[to_idx].point.point);
    dist <= SHORT_TERMINAL_WALK_MAX_YD || fallback_pairs.contains(&(from_idx, to_idx))
}

/// Computes bidirectional `(port, nearest_taxi)` fallback edges for cross-map ports that have zero
/// same-map taxi nodes within [`SHORT_TERMINAL_WALK_MAX_YD`], bounded by [`PORT_FALLBACK_TAXI_RADIUS_YD`].
fn build_port_fallback_pairs(
    nodes: &[GraphNode],
    by_map: &BTreeMap<u32, Vec<usize>>,
    is_cross_map_port: &[bool],
) -> HashSet<(usize, usize)> {
    let mut pairs = HashSet::new();
    for (port_idx, &is_port) in is_cross_map_port.iter().enumerate() {
        if !is_port {
            continue;
        }
        let map_id = nodes[port_idx].point.map_id;
        let Some(same_map) = by_map.get(&map_id) else {
            continue;
        };
        let port_pt = nodes[port_idx].point.point;
        let mut has_near_taxi = false;
        let mut nearest: Option<(f64, usize)> = None;
        for &cand in same_map {
            if cand == port_idx {
                continue;
            }
            if !matches!(nodes[cand].terminal_id, Some(TerminalId::TaxiNode(_))) {
                continue;
            }
            let dist = horizontal_distance(port_pt, nodes[cand].point.point);
            if dist <= SHORT_TERMINAL_WALK_MAX_YD {
                has_near_taxi = true;
                break;
            }
            if dist <= PORT_FALLBACK_TAXI_RADIUS_YD {
                let is_closer = nearest.is_none_or(|(best_d, best_idx)| {
                    dist.total_cmp(&best_d).then_with(|| cand.cmp(&best_idx)) == Ordering::Less
                });
                if is_closer {
                    nearest = Some((dist, cand));
                }
            }
        }
        if !has_near_taxi {
            if let Some((_, taxi_idx)) = nearest {
                pairs.insert((port_idx, taxi_idx));
                pairs.insert((taxi_idx, port_idx));
            }
        }
    }
    pairs
}

/// Entry in the reverse Dijkstra priority queue used by [`MacroHeuristic`] for duration bounds.
#[derive(Clone, Copy, PartialEq)]
struct RevEntry {
    dist_s: f64,
    port_idx: usize,
}

impl Eq for RevEntry {}

impl PartialOrd for RevEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RevEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist_s
            .total_cmp(&other.dist_s)
            .then_with(|| self.port_idx.cmp(&other.port_idx))
    }
}

/// Entry in the reverse Dijkstra priority queue used by [`MacroHeuristic`] for copper fare bounds.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RevFareEntry {
    fare: u64,
    port_idx: usize,
}

impl PartialOrd for RevFareEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RevFareEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.fare
            .cmp(&other.fare)
            .then_with(|| self.port_idx.cmp(&other.port_idx))
    }
}

/// Admissible and consistent heuristic tables for goal-directed macro A*.
///
/// Computed by reverse Dijkstra over port nodes (the goal, every node with an outgoing transport
/// edge, and every destination of a transport edge) respecting the same terminal-walk pruning rule
/// as [`search_segment`]. Walk lower bounds use horizontal distance divided by `ground_speed`
/// (matching [`CostModel::lower_bound_s`], so vertical elevator links and synthetic edges never
/// overestimate), while transport edges enter directly with their sanitized duration or fare.
/// For `VariantKind::Cheapest`, `port_fare_h` bounds minimum remaining copper fare and
/// `port_free_h` bounds duration over 0-copper edges whenever `g.fare + h_fare == 0`.
struct MacroHeuristic {
    end_node: usize,
    end_map: u32,
    ground_speed_yd_s: f64,
    port_nodes: Vec<usize>,
    port_slot: Vec<Option<usize>>,
    port_h: Vec<f64>,
    port_free_h: Option<Vec<f64>>,
    port_fare_h: Option<Vec<Option<u64>>>,
    ports_by_map: BTreeMap<u32, Vec<usize>>,
    cache: RefCell<Vec<f64>>,
    free_cache: RefCell<Vec<f64>>,
}

/// Port-node subset extracted from the augmented graph for [`MacroHeuristic`].
struct PortIndex {
    port_nodes: Vec<usize>,
    port_slot: Vec<Option<usize>>,
    ports_by_map: BTreeMap<u32, Vec<usize>>,
    rev_transports: Vec<Vec<(usize, f64, u64)>>,
}

/// Collects the goal, every transport departure node, and every transport arrival node with
/// reversed transport edges `(from_slot, duration_s, fare_copper)` for [`MacroHeuristic`].
fn build_port_index(
    nodes: &[GraphNode],
    transports: &[Vec<TransportEdge>],
    end_node: usize,
) -> PortIndex {
    let n = nodes.len();
    let mut is_port = vec![false; n];
    is_port[end_node] = true;
    for (from_idx, edges) in transports.iter().enumerate() {
        if !edges.is_empty() {
            is_port[from_idx] = true;
            for edge in edges {
                is_port[edge.to] = true;
            }
        }
    }

    let mut port_nodes = Vec::new();
    let mut port_slot = vec![None; n];
    let mut ports_by_map: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (node_idx, &flagged) in is_port.iter().enumerate() {
        if !flagged {
            continue;
        }
        let slot = port_nodes.len();
        port_nodes.push(node_idx);
        port_slot[node_idx] = Some(slot);
        ports_by_map
            .entry(nodes[node_idx].point.map_id)
            .or_default()
            .push(slot);
    }

    let mut rev_transports: Vec<Vec<(usize, f64, u64)>> = vec![Vec::new(); port_nodes.len()];
    for (from_idx, edges) in transports.iter().enumerate() {
        let Some(from_slot) = port_slot[from_idx] else {
            continue;
        };
        for edge in edges {
            let Some(to_slot) = port_slot[edge.to] else {
                continue;
            };
            let dur = if edge.duration_s.is_finite() && edge.duration_s > 0.0 {
                edge.duration_s
            } else {
                0.0
            };
            rev_transports[to_slot].push((from_slot, dur, edge.fare_copper));
        }
    }

    PortIndex {
        port_nodes,
        port_slot,
        ports_by_map,
        rev_transports,
    }
}

/// Runs reverse Dijkstra over port nodes to compute duration lower bounds (either over all
/// transport edges or over 0-copper transport edges only).
fn run_rev_duration_dijkstra(
    nodes: &[GraphNode],
    index: &PortIndex,
    fallback_pairs: &HashSet<(usize, usize)>,
    speed: f64,
    end_node: usize,
    free_only: bool,
) -> Vec<f64> {
    let p_count = index.port_nodes.len();
    let mut port_h = vec![f64::INFINITY; p_count];
    let mut settled = vec![false; p_count];
    let mut heap: BinaryHeap<Reverse<RevEntry>> = BinaryHeap::new();
    if let Some(end_slot) = index.port_slot[end_node] {
        port_h[end_slot] = 0.0;
        heap.push(Reverse(RevEntry {
            dist_s: 0.0,
            port_idx: end_slot,
        }));
    }

    while let Some(Reverse(entry)) = heap.pop() {
        let v_slot = entry.port_idx;
        if settled[v_slot] {
            continue;
        }
        settled[v_slot] = true;
        let v_dist = entry.dist_s;
        let v_node = index.port_nodes[v_slot];
        let v_map = nodes[v_node].point.map_id;
        let v_pt = nodes[v_node].point.point;

        for &(u_slot, dur, fare) in &index.rev_transports[v_slot] {
            if settled[u_slot] || (free_only && fare > 0) {
                continue;
            }
            let cand = v_dist + dur;
            if cand < port_h[u_slot] {
                port_h[u_slot] = cand;
                heap.push(Reverse(RevEntry {
                    dist_s: cand,
                    port_idx: u_slot,
                }));
            }
        }

        if let Some(same_map_ports) = index.ports_by_map.get(&v_map) {
            for &u_slot in same_map_ports {
                if settled[u_slot] {
                    continue;
                }
                let u_node = index.port_nodes[u_slot];
                if !terminal_walk_allowed(nodes, fallback_pairs, u_node, v_node) {
                    continue;
                }
                let u_pt = nodes[u_node].point.point;
                let cand = v_dist + horizontal_distance(u_pt, v_pt) / speed;
                if cand < port_h[u_slot] {
                    port_h[u_slot] = cand;
                    heap.push(Reverse(RevEntry {
                        dist_s: cand,
                        port_idx: u_slot,
                    }));
                }
            }
        }
    }

    for val in &mut port_h {
        if val.is_finite() {
            *val *= HEURISTIC_SAFETY_FACTOR;
        }
    }
    port_h
}

/// Runs reverse Dijkstra over port nodes to compute minimum remaining copper fare (`None` when
/// unreachable under the pruned graph).
fn run_rev_fare_dijkstra(
    nodes: &[GraphNode],
    index: &PortIndex,
    fallback_pairs: &HashSet<(usize, usize)>,
    end_node: usize,
) -> Vec<Option<u64>> {
    let p_count = index.port_nodes.len();
    let mut port_fare: Vec<Option<u64>> = vec![None; p_count];
    let mut settled = vec![false; p_count];
    let mut heap: BinaryHeap<Reverse<RevFareEntry>> = BinaryHeap::new();
    if let Some(end_slot) = index.port_slot[end_node] {
        port_fare[end_slot] = Some(0);
        heap.push(Reverse(RevFareEntry {
            fare: 0,
            port_idx: end_slot,
        }));
    }

    while let Some(Reverse(entry)) = heap.pop() {
        let v_slot = entry.port_idx;
        if settled[v_slot] {
            continue;
        }
        settled[v_slot] = true;
        let v_fare = entry.fare;
        let v_node = index.port_nodes[v_slot];
        let v_map = nodes[v_node].point.map_id;

        for &(u_slot, _dur, fare) in &index.rev_transports[v_slot] {
            if settled[u_slot] {
                continue;
            }
            let cand = v_fare.saturating_add(fare);
            let improves = port_fare[u_slot].is_none_or(|cur| cand < cur);
            if improves {
                port_fare[u_slot] = Some(cand);
                heap.push(Reverse(RevFareEntry {
                    fare: cand,
                    port_idx: u_slot,
                }));
            }
        }

        if let Some(same_map_ports) = index.ports_by_map.get(&v_map) {
            for &u_slot in same_map_ports {
                if settled[u_slot] {
                    continue;
                }
                let u_node = index.port_nodes[u_slot];
                if !terminal_walk_allowed(nodes, fallback_pairs, u_node, v_node) {
                    continue;
                }
                let improves = port_fare[u_slot].is_none_or(|cur| v_fare < cur);
                if improves {
                    port_fare[u_slot] = Some(v_fare);
                    heap.push(Reverse(RevFareEntry {
                        fare: v_fare,
                        port_idx: u_slot,
                    }));
                }
            }
        }
    }
    port_fare
}

impl MacroHeuristic {
    /// Builds heuristic tables targeting `end_node` over the assembled augmented graph.
    fn build(
        nodes: &[GraphNode],
        transports: &[Vec<TransportEdge>],
        fallback_pairs: &HashSet<(usize, usize)>,
        ground_speed_yd_s: f64,
        end_node: usize,
        objective: VariantKind,
    ) -> Self {
        let n = nodes.len();
        let end_map = nodes[end_node].point.map_id;
        let speed = if ground_speed_yd_s.is_finite() && ground_speed_yd_s > 0.0 {
            ground_speed_yd_s
        } else {
            f64::INFINITY
        };
        let index = build_port_index(nodes, transports, end_node);
        let port_h =
            run_rev_duration_dijkstra(nodes, &index, fallback_pairs, speed, end_node, false);
        let (port_free_h, port_fare_h) = if objective == VariantKind::Cheapest {
            let free =
                run_rev_duration_dijkstra(nodes, &index, fallback_pairs, speed, end_node, true);
            let fare = run_rev_fare_dijkstra(nodes, &index, fallback_pairs, end_node);
            (Some(free), Some(fare))
        } else {
            (None, None)
        };

        Self {
            end_node,
            end_map,
            ground_speed_yd_s: speed,
            port_nodes: index.port_nodes,
            port_slot: index.port_slot,
            port_h,
            port_free_h,
            port_fare_h,
            ports_by_map: index.ports_by_map,
            cache: RefCell::new(vec![f64::NAN; n]),
            free_cache: RefCell::new(vec![f64::NAN; n]),
        }
    }

    /// Computes duration lower bound from `node_idx` using `port_table` and memo `cache`.
    fn lookup_duration_s(
        &self,
        nodes: &[GraphNode],
        node_idx: usize,
        port_table: &[f64],
        cache: &RefCell<Vec<f64>>,
    ) -> f64 {
        if node_idx == self.end_node {
            return 0.0;
        }
        if let Some(slot) = self.port_slot[node_idx] {
            return port_table[slot];
        }
        {
            let cached = cache.borrow()[node_idx];
            if !cached.is_nan() {
                return cached;
            }
        }
        let u_map = nodes[node_idx].point.map_id;
        let u_pt = nodes[node_idx].point.point;
        let mut best = if u_map == self.end_map {
            horizontal_distance(u_pt, nodes[self.end_node].point.point) / self.ground_speed_yd_s
        } else {
            f64::INFINITY
        };
        if let Some(same_map_ports) = self.ports_by_map.get(&u_map) {
            for &p_slot in same_map_ports {
                let p_h = port_table[p_slot];
                if !p_h.is_finite() {
                    continue;
                }
                let p_pt = nodes[self.port_nodes[p_slot]].point.point;
                let cand = horizontal_distance(u_pt, p_pt) / self.ground_speed_yd_s + p_h;
                if cand < best {
                    best = cand;
                }
            }
        }
        let scaled = if best.is_finite() {
            best * HEURISTIC_SAFETY_FACTOR
        } else {
            f64::INFINITY
        };
        cache.borrow_mut()[node_idx] = scaled;
        scaled
    }

    /// Returns the admissible duration lower bound over all edges from `node_idx` to `end_node`.
    fn lower_bound_s(&self, nodes: &[GraphNode], node_idx: usize) -> f64 {
        self.lookup_duration_s(nodes, node_idx, &self.port_h, &self.cache)
    }

    /// Returns the admissible duration lower bound over 0-copper edges from `node_idx` to `end_node`.
    fn free_lower_bound_s(&self, nodes: &[GraphNode], node_idx: usize) -> f64 {
        let Some(ref free_table) = self.port_free_h else {
            return self.lower_bound_s(nodes, node_idx);
        };
        self.lookup_duration_s(nodes, node_idx, free_table, &self.free_cache)
    }

    /// Returns the minimum remaining copper fare from `node_idx` to `end_node` (`None` if unreachable).
    fn min_fare(&self, nodes: &[GraphNode], node_idx: usize) -> Option<u64> {
        let Some(ref fare_table) = self.port_fare_h else {
            return Some(0);
        };
        if node_idx == self.end_node {
            return Some(0);
        }
        if let Some(slot) = self.port_slot[node_idx] {
            return fare_table[slot];
        }
        let u_map = nodes[node_idx].point.map_id;
        if u_map == self.end_map {
            return Some(0);
        }
        let mut best: Option<u64> = None;
        if let Some(same_map_ports) = self.ports_by_map.get(&u_map) {
            for &p_slot in same_map_ports {
                if let Some(pf) = fare_table[p_slot] {
                    if best.is_none_or(|cur| pf < cur) {
                        best = Some(pf);
                    }
                }
            }
        }
        best
    }

    /// Computes `(f_cost, h_s)` for `node_idx` given base `g_cost` and optional `min_exit_fare`
    /// (for lazy walks to terminals in `Cheapest`). Returns `None` when `end_node` is unreachable.
    fn priority(
        &self,
        nodes: &[GraphNode],
        objective: VariantKind,
        g_cost: SearchCost,
        node_idx: usize,
        min_exit_fare: u64,
    ) -> Option<(SearchCost, f64)> {
        if objective == VariantKind::Cheapest {
            let h_fare = self.min_fare(nodes, node_idx)?;
            let f_fare = g_cost.fare_copper.saturating_add(h_fare.max(min_exit_fare));
            let h_s = if f_fare == 0 {
                self.free_lower_bound_s(nodes, node_idx)
            } else {
                self.lower_bound_s(nodes, node_idx)
            };
            if !h_s.is_finite() {
                return None;
            }
            return Some((
                SearchCost {
                    fare_copper: f_fare,
                    duration_s: g_cost.duration_s + h_s,
                    ..g_cost
                },
                h_s,
            ));
        }
        let h_s = self.lower_bound_s(nodes, node_idx);
        if !h_s.is_finite() {
            return None;
        }
        Some((with_heuristic(g_cost, h_s), h_s))
    }
}

/// Computes `g_cost + h_s` by adding `h_s` to the duration component (strictly admissible across
/// all four objectives because fare and danger heuristics are zero).
fn with_heuristic(g_cost: SearchCost, h_s: f64) -> SearchCost {
    SearchCost {
        duration_s: g_cost.duration_s + h_s,
        ..g_cost
    }
}

/// Computes the horizontal Euclidean distance in yards between two world points.
fn horizontal_distance(a: WorldPoint, b: WorldPoint) -> f64 {
    let dx = f64::from(b.x) - f64::from(a.x);
    let dy = f64::from(b.y) - f64::from(a.y);
    dx.hypot(dy)
}

/// Settled state record for path reconstruction.
struct SettledRecord {
    cost: SearchCost,
    parent: Option<(State, RouteEdge)>,
}

/// Failure evidence accumulated during a search for the E9 proof table.
#[derive(Default)]
struct FailureTracker {
    unknown_tiles_map: Option<u32>,
    unknown_node_pool: bool,
    closest_candidates: Vec<WorldPoint>,
}

impl FailureTracker {
    fn record_outcome(&mut self, map_id: u32, end_map_id: u32, outcome: &WalkOutcome) {
        match outcome {
            WalkOutcome::Found(_) => {}
            WalkOutcome::Absent { closest } => {
                if map_id == end_map_id {
                    if let Some(pt) = closest {
                        self.closest_candidates.push(*pt);
                    }
                }
            }
            WalkOutcome::Unknown { reason, closest } => {
                if map_id == end_map_id {
                    if let Some(pt) = closest {
                        self.closest_candidates.push(*pt);
                    }
                }
                match reason {
                    UnknownReason::Tiles => {
                        if self.unknown_tiles_map.is_none() {
                            self.unknown_tiles_map = Some(map_id);
                        }
                    }
                    UnknownReason::NodePool => {
                        self.unknown_node_pool = true;
                    }
                }
            }
        }
    }
}

/// Computes transfer time in seconds when transitioning from `from` to `next`.
fn transfer_time_s(ctx: &SearchContext<'_>, from: ArrivedBy, next: ArrivedBy) -> f64 {
    let constants = &ctx.data.snapshot().constants;
    match (from, next) {
        (ArrivedBy::Walk | ArrivedBy::Hearth, ArrivedBy::Walk | ArrivedBy::Hearth) => 0.0,
        (ArrivedBy::Walk | ArrivedBy::Hearth, ArrivedBy::Flight | ArrivedBy::Ride) => {
            constants.board_s.value
        }
        (ArrivedBy::Flight, ArrivedBy::Flight) => constants.flight_connect_s.value,
        (ArrivedBy::Flight, ArrivedBy::Ride)
        | (ArrivedBy::Ride, ArrivedBy::Flight | ArrivedBy::Ride) => {
            constants.alight_s.value + constants.board_s.value
        }
        (ArrivedBy::Flight | ArrivedBy::Ride, ArrivedBy::Walk | ArrivedBy::Hearth) => {
            constants.alight_s.value
        }
    }
}

/// Assembled per-segment augmented graph.
struct SearchGraph {
    nodes: Vec<GraphNode>,
    by_map: BTreeMap<u32, Vec<usize>>,
    transports: Vec<Vec<TransportEdge>>,
}

/// Populates exact-cost hearthstone, flight and curated-ride adjacency lists on `transports`.
fn populate_transports(
    ctx: &SearchContext<'_>,
    nodes: &[GraphNode],
    hearth_node: Option<usize>,
    terminal_index: &HashMap<TerminalId, usize>,
    transports: &mut [Vec<TransportEdge>],
) {
    let snapshot = ctx.data.snapshot();
    let constants = &snapshot.constants;

    if let Some(bind_idx) = hearth_node {
        let bind_pt = &nodes[bind_idx].point;
        let danger_stops = ctx.exposure.point_danger(
            bind_pt.map_id,
            [
                f64::from(bind_pt.point.x),
                f64::from(bind_pt.point.y),
                f64::from(bind_pt.point.z),
            ],
        );
        transports[0].push(TransportEdge {
            to: bind_idx,
            arrived_by: ArrivedBy::Hearth,
            edge: RouteEdge::Hearth,
            duration_s: constants.hearthstone_cast_s.value,
            fare_copper: 0,
            danger_stops,
        });
    }

    for path in &snapshot.taxi_paths {
        let from_id = TerminalId::TaxiNode(path.from);
        let to_id = TerminalId::TaxiNode(path.to);
        let (Some(&from_idx), Some(&to_idx)) =
            (terminal_index.get(&from_id), terminal_index.get(&to_id))
        else {
            continue;
        };
        let to_pt = &nodes[to_idx].point;
        let duration_s = path.length_yd / constants.flight_speed_yd_s.value + path.stop_delay_s;
        let danger_stops = ctx.exposure.point_danger(
            to_pt.map_id,
            [
                f64::from(to_pt.point.x),
                f64::from(to_pt.point.y),
                f64::from(to_pt.point.z),
            ],
        );
        transports[from_idx].push(TransportEdge {
            to: to_idx,
            arrived_by: ArrivedBy::Flight,
            edge: RouteEdge::Flight { path_id: path.id },
            duration_s,
            fare_copper: path.cost_copper,
            danger_stops,
        });
    }

    for route in &snapshot.transport_routes {
        for (hop_idx, hop) in route.hops.iter().enumerate() {
            let from_id = TerminalId::RouteStop {
                route_key: route.key.clone(),
                stop_key: hop.from.clone(),
            };
            let to_id = TerminalId::RouteStop {
                route_key: route.key.clone(),
                stop_key: hop.to.clone(),
            };
            let (Some(&from_idx), Some(&to_idx)) =
                (terminal_index.get(&from_id), terminal_index.get(&to_id))
            else {
                continue;
            };
            let to_pt = &nodes[to_idx].point;
            let danger_stops = ctx.exposure.point_danger(
                to_pt.map_id,
                [
                    f64::from(to_pt.point.x),
                    f64::from(to_pt.point.y),
                    f64::from(to_pt.point.z),
                ],
            );
            transports[from_idx].push(TransportEdge {
                to: to_idx,
                arrived_by: ArrivedBy::Ride,
                edge: RouteEdge::Ride {
                    route_key: route.key.clone(),
                    hop: hop_idx,
                },
                duration_s: hop.wait_s + hop.ride_s,
                fare_copper: route.fare_copper,
                danger_stops,
            });
        }
    }
}

/// Builds the graph nodes, per-map index and exact-cost transport adjacency lists for one segment.
fn build_graph(ctx: &SearchContext<'_>, segment: &SegmentRequest<'_>) -> SearchGraph {
    let mut nodes = vec![
        GraphNode {
            point: segment.from.clone(),
            terminal_id: None,
        },
        GraphNode {
            point: segment.to.clone(),
            terminal_id: None,
        },
    ];
    let allow_transport = segment.objective != VariantKind::GroundOnly;
    let hearth_node = if allow_transport {
        segment.hearth.map(|bind| {
            let idx = nodes.len();
            nodes.push(GraphNode {
                point: bind.clone(),
                terminal_id: None,
            });
            idx
        })
    } else {
        None
    };

    let mut terminal_index: HashMap<TerminalId, usize> = HashMap::new();
    if allow_transport {
        for table in ctx.terminals.values() {
            for terminal in table.usable(ctx.profile) {
                let idx = nodes.len();
                terminal_index.insert(terminal.id.clone(), idx);
                nodes.push(GraphNode {
                    point: terminal.at.clone(),
                    terminal_id: Some(terminal.id.clone()),
                });
            }
        }
    }

    let mut by_map: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (idx, node) in nodes.iter().enumerate() {
        by_map.entry(node.point.map_id).or_default().push(idx);
    }

    let mut transports: Vec<Vec<TransportEdge>> = vec![Vec::new(); nodes.len()];
    if allow_transport {
        populate_transports(ctx, &nodes, hearth_node, &terminal_index, &mut transports);
    }

    SearchGraph {
        nodes,
        by_map,
        transports,
    }
}

/// Returns true when both nodes are terminals within [`SHORT_TERMINAL_WALK_MAX_YD`] horizontally.
fn is_persisted_terminal_pair(from: &GraphNode, to: &GraphNode) -> bool {
    from.terminal_id.is_some()
        && to.terminal_id.is_some()
        && horizontal_distance(from.point.point, to.point.point) <= SHORT_TERMINAL_WALK_MAX_YD
}

/// Checks the cross-request or per-request cache for a single `(from, to, region)` walk edge.
fn lookup_cached_walk(
    ctx: &SearchContext<'_>,
    from: &GraphNode,
    to: &GraphNode,
    region: RegionKey,
) -> Option<WalkOutcome> {
    let map_id = from.point.map_id;
    let cost_key = ctx.cost.key(region);
    if is_persisted_terminal_pair(from, to) {
        if let (Some(from_id), Some(to_id), Some(&nav_gen)) = (
            &from.terminal_id,
            &to.terminal_id,
            ctx.nav_generations.get(&map_id),
        ) {
            let cache_key = EdgeCacheKey {
                map_id,
                nav_generation: nav_gen,
                route_data_generation: ctx.data.generation().to_owned(),
                from: from_id.clone(),
                to: to_id.clone(),
                cost_key,
            };
            if let Some(found) = ctx.edge_cache.get(&cache_key) {
                return Some(WalkOutcome::Found(found));
            }
        }
    }
    let req_key = RequestEdgeKey {
        map_id,
        from: from.request_key(),
        to: to.request_key(),
        cost_key,
    };
    ctx.request_edges.borrow().get(&req_key).cloned()
}

/// Stores a walk-edge evaluation into `EdgeCache` (short terminal-to-terminal refined `Found`,
/// `<= SHORT_TERMINAL_WALK_MAX_YD`) or `RequestEdges` (stop/bind, long/unrefined pairs, or non-`Found`).
fn store_cached_walk(
    ctx: &SearchContext<'_>,
    from: &GraphNode,
    to: &GraphNode,
    region: RegionKey,
    outcome: &WalkOutcome,
    is_unrefined: bool,
) {
    let map_id = from.point.map_id;
    let cost_key = ctx.cost.key(region);
    if !is_unrefined && is_persisted_terminal_pair(from, to) {
        if let (Some(from_id), Some(to_id), WalkOutcome::Found(edge), Some(&nav_gen)) = (
            &from.terminal_id,
            &to.terminal_id,
            outcome,
            ctx.nav_generations.get(&map_id),
        ) {
            let cache_key = EdgeCacheKey {
                map_id,
                nav_generation: nav_gen,
                route_data_generation: ctx.data.generation().to_owned(),
                from: from_id.clone(),
                to: to_id.clone(),
                cost_key,
            };
            ctx.edge_cache.insert(cache_key, edge.clone());
            return;
        }
    }
    let req_key = RequestEdgeKey {
        map_id,
        from: from.request_key(),
        to: to.request_key(),
        cost_key,
    };
    ctx.request_edges
        .borrow_mut()
        .insert(req_key, outcome.clone());
}

/// Region key paired with the optional [`RegionRule`] passed to [`NavOracle::walk`].
#[derive(Clone, Copy)]
struct RegionEval<'a> {
    key: RegionKey,
    rule: Option<&'a dyn RegionRule>,
}

/// Evaluates one walk edge with a single region rule, checking caches first.
fn eval_single_walk(
    ctx: &SearchContext<'_>,
    oracle: &mut dyn NavOracle,
    from: &GraphNode,
    to: &GraphNode,
    region: RegionEval<'_>,
    budget: &mut EvalBudget,
    stats: &mut PlanStats,
) -> Result<WalkOutcome, SegmentFailure> {
    if let Some(cached) = lookup_cached_walk(ctx, from, to, region.key) {
        stats.cache_hits = stats.cache_hits.saturating_add(1);
        return Ok(cached);
    }
    if ctx.deadline.passed(ctx.clock) {
        return Err(SegmentFailure::Timeout);
    }
    budget.charge(stats);
    let outcome = oracle
        .walk(&from.point, &to.point, ctx.cost.cost_profile(), region.rule)
        .map_err(|err| match err {
            OracleError::DeadlinePassed => SegmentFailure::Timeout,
            OracleError::PinCapExceeded => SegmentFailure::TooLarge,
            OracleError::Adapter(nav_err) => SegmentFailure::Internal(nav_err.to_string()),
        })?;
    let is_unrefined = match &outcome {
        WalkOutcome::Found(edge) => oracle.is_unrefined(edge),
        WalkOutcome::Absent { .. } | WalkOutcome::Unknown { .. } => false,
    };
    store_cached_walk(ctx, from, to, region.key, &outcome, is_unrefined);
    Ok(outcome)
}

/// Evaluates a walk edge according to the variant objective (handling `safer`'s blocked -> penalty fallback).
#[allow(
    clippy::too_many_arguments,
    reason = "evaluation threads context, oracle set, budget, stats, failure tracker and endpoints"
)]
fn evaluate_walk_edge(
    ctx: &SearchContext<'_>,
    oracles: &mut dyn OracleSet,
    nodes: &[GraphNode],
    from_idx: usize,
    to_idx: usize,
    objective: VariantKind,
    end_map_id: u32,
    budget: &mut EvalBudget,
    stats: &mut PlanStats,
    failures: &mut FailureTracker,
) -> Result<WalkOutcome, SegmentFailure> {
    let from = &nodes[from_idx];
    let to = &nodes[to_idx];
    let map_id = from.point.map_id;
    let Some(oracle) = oracles.oracle(map_id) else {
        let outcome = WalkOutcome::Unknown {
            reason: UnknownReason::Tiles,
            closest: None,
        };
        failures.record_outcome(map_id, end_map_id, &outcome);
        return Ok(outcome);
    };

    if objective == VariantKind::Safer {
        if let Some(regions) = ctx.safer_regions {
            let danger_key = regions.key();
            if let Some(blocked_rule) = regions.blocked(map_id) {
                let first = eval_single_walk(
                    ctx,
                    oracle,
                    from,
                    to,
                    RegionEval {
                        key: RegionKey::Blocked(danger_key),
                        rule: Some(blocked_rule),
                    },
                    budget,
                    stats,
                )?;
                if let WalkOutcome::Absent { .. } = &first {
                    failures.record_outcome(map_id, end_map_id, &first);
                    if let Some(penalty_rule) = regions.penalty(map_id) {
                        let second = eval_single_walk(
                            ctx,
                            oracle,
                            from,
                            to,
                            RegionEval {
                                key: RegionKey::Penalty(danger_key),
                                rule: Some(penalty_rule),
                            },
                            budget,
                            stats,
                        )?;
                        failures.record_outcome(map_id, end_map_id, &second);
                        return Ok(second);
                    }
                    return Ok(first);
                }
                failures.record_outcome(map_id, end_map_id, &first);
                return Ok(first);
            }
            if let Some(penalty_rule) = regions.penalty(map_id) {
                let outcome = eval_single_walk(
                    ctx,
                    oracle,
                    from,
                    to,
                    RegionEval {
                        key: RegionKey::Penalty(danger_key),
                        rule: Some(penalty_rule),
                    },
                    budget,
                    stats,
                )?;
                failures.record_outcome(map_id, end_map_id, &outcome);
                return Ok(outcome);
            }
        }
    }

    let outcome = eval_single_walk(
        ctx,
        oracle,
        from,
        to,
        RegionEval {
            key: RegionKey::None,
            rule: None,
        },
        budget,
        stats,
    )?;
    failures.record_outcome(map_id, end_map_id, &outcome);
    Ok(outcome)
}

/// Checks whether a walk edge is already cached (without invoking the oracle) for `objective`.
fn try_cached_walk_for_objective(
    ctx: &SearchContext<'_>,
    from: &GraphNode,
    to: &GraphNode,
    objective: VariantKind,
) -> Option<WalkOutcome> {
    let map_id = from.point.map_id;
    if objective == VariantKind::Safer {
        if let Some(regions) = ctx.safer_regions {
            let danger_key = regions.key();
            if regions.blocked(map_id).is_some() {
                let first = lookup_cached_walk(ctx, from, to, RegionKey::Blocked(danger_key))?;
                if matches!(first, WalkOutcome::Absent { .. }) && regions.penalty(map_id).is_some()
                {
                    return lookup_cached_walk(ctx, from, to, RegionKey::Penalty(danger_key));
                }
                return Some(first);
            }
            if regions.penalty(map_id).is_some() {
                return lookup_cached_walk(ctx, from, to, RegionKey::Penalty(danger_key));
            }
        }
    }
    lookup_cached_walk(ctx, from, to, RegionKey::None)
}

/// Computes the exact search cost of traversing an evaluated `WalkEdge` from `from_cost`.
fn walk_arrival_cost(
    ctx: &SearchContext<'_>,
    from_cost: SearchCost,
    from_pt: WorldPoint,
    to_pt: WorldPoint,
    map_id: u32,
    transfer_s: f64,
    edge: &WalkEdge,
) -> SearchCost {
    let lb = ctx.cost.lower_bound_s(from_pt, to_pt);
    let edge_time = edge.duration_s.max(lb);
    let danger_s = ctx.exposure.walk_danger_s(map_id, edge);
    from_cost.add_walk(transfer_s + edge_time, danger_s)
}

/// Reconstructs the ordered [`RouteEdge`] sequence from settled parent links.
fn reconstruct_edges(settled: &HashMap<State, SettledRecord>, end_state: State) -> Vec<RouteEdge> {
    let mut rev = Vec::new();
    let mut current = end_state;
    while let Some(record) = settled.get(&current) {
        let Some((prev_state, edge)) = &record.parent else {
            break;
        };
        rev.push(edge.clone());
        current = *prev_state;
    }
    rev.reverse();
    rev
}

/// Computes the closest horizontal approach to `end` among all `candidates` on `end.map_id`.
fn compute_closest_approach(
    end: &SnappedPoint,
    candidates: &[WorldPoint],
) -> (Option<MapPoint>, Option<f64>) {
    let mut best: Option<(WorldPoint, f64)> = None;
    for &pt in candidates {
        let dx = f64::from(pt.x) - f64::from(end.point.x);
        let dy = f64::from(pt.y) - f64::from(end.point.y);
        let dist = dx.hypot(dy);
        let is_better = best.is_none_or(|(_, best_dist)| dist < best_dist);
        if is_better {
            best = Some((pt, dist));
        }
    }
    match best {
        Some((pt, dist)) => (
            Some(MapPoint {
                map_id: end.map_id,
                x: f64::from(pt.x),
                y: f64::from(pt.y),
                z: f64::from(pt.z),
            }),
            Some(dist),
        ),
        None => (None, None),
    }
}

/// Checks whether `end_map` is reachable from `start_map` using the graph's transport edges.
///
/// Nodes on the same map are treated as mutually reachable by walking so disconnected cross-map segments
/// fail fast without burning navmesh evaluations.
fn target_map_reachable(
    nodes: &[GraphNode],
    by_map: &BTreeMap<u32, Vec<usize>>,
    transports: &[Vec<TransportEdge>],
    start_map: u32,
    end_map: u32,
) -> bool {
    if start_map == end_map {
        return true;
    }
    let mut visited: HashSet<u32> = HashSet::new();
    let mut queue: VecDeque<u32> = VecDeque::new();
    visited.insert(start_map);
    queue.push_back(start_map);
    while let Some(map_id) = queue.pop_front() {
        let Some(map_nodes) = by_map.get(&map_id) else {
            continue;
        };
        for &node_idx in map_nodes {
            for edge in &transports[node_idx] {
                let next_map = nodes[edge.to].point.map_id;
                if next_map == end_map {
                    return true;
                }
                if visited.insert(next_map) {
                    queue.push_back(next_map);
                }
            }
        }
    }
    false
}

/// Runs the lazy goal-directed multi-criteria A* search for one segment and variant objective.
///
/// Every walk-edge evaluation charged to `budget` is also added to `stats.edge_evals`, so `PlanStats.edge_evals`
/// tracks the request-wide evaluation count. Cache hits do not consume `budget`.
///
/// # Errors
/// [`SegmentFailure`] according to the E9 proof table (unreachable, timeout, tiles unavailable, route too
/// large or internal adapter error).
#[allow(
    clippy::too_many_lines,
    reason = "single cohesive A* loop with deferred-edge resumption and E9 proof resolution"
)]
pub fn search_segment(
    ctx: &SearchContext<'_>,
    oracles: &mut dyn OracleSet,
    budget: &mut EvalBudget,
    stats: &mut PlanStats,
    segment: &SegmentRequest<'_>,
) -> Result<SegmentRoute, SegmentFailure> {
    let objective = segment.objective;
    let end_map_id = segment.to.map_id;
    // Cross-map ground-only routes can never connect without a transport edge; fail immediately
    // before constructing the graph or heuristic.
    if objective == VariantKind::GroundOnly && segment.from.map_id != end_map_id {
        return Err(SegmentFailure::Unreachable {
            closest: None,
            gap_yd: None,
        });
    }
    let SearchGraph {
        nodes,
        by_map,
        transports,
    } = build_graph(ctx, segment);

    if !target_map_reachable(
        &nodes,
        &by_map,
        &transports,
        segment.from.map_id,
        end_map_id,
    ) {
        return Err(SegmentFailure::Unreachable {
            closest: None,
            gap_yd: None,
        });
    }

    let is_cross_map_port: Vec<bool> = transports
        .iter()
        .enumerate()
        .map(|(idx, edges)| {
            let from_map = nodes[idx].point.map_id;
            edges.iter().any(|e| nodes[e.to].point.map_id != from_map)
        })
        .collect();
    let fallback_pairs = build_port_fallback_pairs(&nodes, &by_map, &is_cross_map_port);
    let heuristic = MacroHeuristic::build(
        &nodes,
        &transports,
        &fallback_pairs,
        ctx.cost.ground_speed(),
        1,
        objective,
    );
    let Some((start_f, start_h)) = heuristic.priority(&nodes, objective, SearchCost::ZERO, 0, 0)
    else {
        return Err(SegmentFailure::Unreachable {
            closest: None,
            gap_yd: None,
        });
    };

    let mut heap: BinaryHeap<Reverse<QueueItem>> = BinaryHeap::new();
    let mut deferred: BinaryHeap<Reverse<DeferredWalk>> = BinaryHeap::new();
    let mut settled: HashMap<State, SettledRecord> = HashMap::new();
    let mut local_evals: HashMap<(usize, usize), WalkOutcome> = HashMap::new();
    let mut failures = FailureTracker::default();
    let mut seq: u64 = 0;

    let start_state = State {
        node: 0,
        arrived: ArrivedBy::Walk,
    };
    heap.push(Reverse(QueueItem {
        objective,
        f_cost: start_f,
        g_cost: SearchCost::ZERO,
        h_s: start_h,
        kind: QueueKind::Candidate {
            state: start_state,
            parent: None,
        },
        seq,
    }));
    seq += 1;

    loop {
        while let Some(Reverse(item)) = heap.pop() {
            match item.kind {
                QueueKind::Candidate { state, parent } => {
                    if settled.contains_key(&state) {
                        continue;
                    }
                    let current_cost = item.g_cost;
                    settled.insert(
                        state,
                        SettledRecord {
                            cost: current_cost,
                            parent,
                        },
                    );
                    if nodes[state.node].point.map_id == end_map_id {
                        failures
                            .closest_candidates
                            .push(nodes[state.node].point.point);
                    }

                    if state.node == 1 {
                        let edges = reconstruct_edges(&settled, state);
                        let capped = deferred.iter().any(|Reverse(def)| {
                            let target_settled = settled
                                .get(&State {
                                    node: def.to_node,
                                    arrived: ArrivedBy::Walk,
                                })
                                .is_some_and(|rec| {
                                    compare_cost(objective, &rec.cost, &def.lb_g)
                                        != Ordering::Greater
                                });
                            !target_settled
                                && compare_cost(objective, &def.lb_f, &current_cost)
                                    == Ordering::Less
                        });
                        return Ok(SegmentRoute {
                            edges,
                            duration_s: current_cost.duration_s,
                            fare_copper: current_cost.fare_copper,
                            danger_s: current_cost.danger_s,
                            danger_stops: current_cost.danger_stops,
                            capped,
                        });
                    }

                    for t_edge in &transports[state.node] {
                        let next_state = State {
                            node: t_edge.to,
                            arrived: t_edge.arrived_by,
                        };
                        if settled.contains_key(&next_state) {
                            continue;
                        }
                        let transfer_s = transfer_time_s(ctx, state.arrived, t_edge.arrived_by);
                        let next_cost = current_cost.add_transport(
                            transfer_s + t_edge.duration_s,
                            t_edge.fare_copper,
                            t_edge.danger_stops,
                        );
                        let Some((f_cost, next_h)) =
                            heuristic.priority(&nodes, objective, next_cost, t_edge.to, 0)
                        else {
                            continue;
                        };
                        heap.push(Reverse(QueueItem {
                            objective,
                            f_cost,
                            g_cost: next_cost,
                            h_s: next_h,
                            kind: QueueKind::Candidate {
                                state: next_state,
                                parent: Some((state, t_edge.edge.clone())),
                            },
                            seq,
                        }));
                        seq += 1;
                    }

                    let map_id = nodes[state.node].point.map_id;
                    let transfer_s = transfer_time_s(ctx, state.arrived, ArrivedBy::Walk);
                    let from_is_terminal = nodes[state.node].terminal_id.is_some();
                    // Walking out of a walk-reached terminal cannot beat a direct walk on a
                    // metric navmesh and would otherwise trigger O(N^2) terminal walks.
                    let skip_terminal_walk = from_is_terminal && state.arrived == ArrivedBy::Walk;
                    if !skip_terminal_walk {
                        if let Some(same_map_nodes) = by_map.get(&map_id) {
                            for &to_node in same_map_nodes {
                                if to_node == state.node {
                                    continue;
                                }
                                let next_state = State {
                                    node: to_node,
                                    arrived: ArrivedBy::Walk,
                                };
                                if settled.contains_key(&next_state) {
                                    continue;
                                }
                                // Apply SHORT_TERMINAL_WALK_MAX_YD to all terminal-to-terminal
                                // lazy walks (including cross-map ports, with a single-nearest-taxi
                                // fallback within 2,500 yd), while always preserving start->port
                                // and terminal->end edges.
                                if !terminal_walk_allowed(
                                    &nodes,
                                    &fallback_pairs,
                                    state.node,
                                    to_node,
                                ) {
                                    continue;
                                }
                                let to_is_terminal = nodes[to_node].terminal_id.is_some();
                                let min_exit_fare = if matches!(
                                    objective,
                                    VariantKind::Cheapest | VariantKind::Safer
                                ) && to_is_terminal
                                {
                                    let Some(min_fare) =
                                        transports[to_node].iter().map(|t| t.fare_copper).min()
                                    else {
                                        continue;
                                    };
                                    if objective == VariantKind::Cheapest {
                                        min_fare
                                    } else {
                                        0
                                    }
                                } else {
                                    0
                                };
                                if let Some(outcome) = local_evals.get(&(state.node, to_node)) {
                                    if let WalkOutcome::Found(edge) = outcome {
                                        let next_cost = walk_arrival_cost(
                                            ctx,
                                            current_cost,
                                            nodes[state.node].point.point,
                                            nodes[to_node].point.point,
                                            map_id,
                                            transfer_s,
                                            edge,
                                        );
                                        let Some((f_cost, next_h)) = heuristic
                                            .priority(&nodes, objective, next_cost, to_node, 0)
                                        else {
                                            continue;
                                        };
                                        heap.push(Reverse(QueueItem {
                                            objective,
                                            f_cost,
                                            g_cost: next_cost,
                                            h_s: next_h,
                                            kind: QueueKind::Candidate {
                                                state: next_state,
                                                parent: Some((
                                                    state,
                                                    RouteEdge::Walk {
                                                        map_id,
                                                        edge: edge.clone(),
                                                    },
                                                )),
                                            },
                                            seq,
                                        }));
                                        seq += 1;
                                    }
                                    continue;
                                }
                                if let Some(cached) = try_cached_walk_for_objective(
                                    ctx,
                                    &nodes[state.node],
                                    &nodes[to_node],
                                    objective,
                                ) {
                                    stats.cache_hits = stats.cache_hits.saturating_add(1);
                                    failures.record_outcome(map_id, end_map_id, &cached);
                                    if let WalkOutcome::Found(edge) = &cached {
                                        let next_cost = walk_arrival_cost(
                                            ctx,
                                            current_cost,
                                            nodes[state.node].point.point,
                                            nodes[to_node].point.point,
                                            map_id,
                                            transfer_s,
                                            edge,
                                        );
                                        let Some((f_cost, next_h)) = heuristic
                                            .priority(&nodes, objective, next_cost, to_node, 0)
                                        else {
                                            continue;
                                        };
                                        heap.push(Reverse(QueueItem {
                                            objective,
                                            f_cost,
                                            g_cost: next_cost,
                                            h_s: next_h,
                                            kind: QueueKind::Candidate {
                                                state: next_state,
                                                parent: Some((
                                                    state,
                                                    RouteEdge::Walk {
                                                        map_id,
                                                        edge: edge.clone(),
                                                    },
                                                )),
                                            },
                                            seq,
                                        }));
                                        seq += 1;
                                    }
                                    local_evals.insert((state.node, to_node), cached);
                                    continue;
                                }

                                let lb = ctx.cost.lower_bound_s(
                                    nodes[state.node].point.point,
                                    nodes[to_node].point.point,
                                );
                                let base_lb_g = current_cost.add_walk(transfer_s + lb, 0.0);
                                let Some((f_cost, next_h)) = heuristic.priority(
                                    &nodes,
                                    objective,
                                    base_lb_g,
                                    to_node,
                                    min_exit_fare,
                                ) else {
                                    continue;
                                };
                                let mut lb_g = base_lb_g;
                                lb_g.fare_copper = lb_g.fare_copper.saturating_add(min_exit_fare);
                                heap.push(Reverse(QueueItem {
                                    objective,
                                    f_cost,
                                    g_cost: lb_g,
                                    h_s: next_h,
                                    kind: QueueKind::LazyWalk {
                                        from_state: state,
                                        to_node,
                                        transfer_s,
                                    },
                                    seq,
                                }));
                                seq += 1;
                            }
                        }
                    }
                }
                QueueKind::LazyWalk {
                    from_state,
                    to_node,
                    transfer_s,
                } => {
                    let next_state = State {
                        node: to_node,
                        arrived: ArrivedBy::Walk,
                    };
                    if settled.contains_key(&next_state) {
                        continue;
                    }
                    let Some(from_rec) = settled.get(&from_state) else {
                        continue;
                    };
                    let from_cost = from_rec.cost;
                    let map_id = nodes[from_state.node].point.map_id;

                    if let Some(outcome) = local_evals.get(&(from_state.node, to_node)) {
                        if let WalkOutcome::Found(edge) = outcome {
                            let next_cost = walk_arrival_cost(
                                ctx,
                                from_cost,
                                nodes[from_state.node].point.point,
                                nodes[to_node].point.point,
                                map_id,
                                transfer_s,
                                edge,
                            );
                            if let Some((f_cost, next_h)) =
                                heuristic.priority(&nodes, objective, next_cost, to_node, 0)
                            {
                                heap.push(Reverse(QueueItem {
                                    objective,
                                    f_cost,
                                    g_cost: next_cost,
                                    h_s: next_h,
                                    kind: QueueKind::Candidate {
                                        state: next_state,
                                        parent: Some((
                                            from_state,
                                            RouteEdge::Walk {
                                                map_id,
                                                edge: edge.clone(),
                                            },
                                        )),
                                    },
                                    seq,
                                }));
                                seq += 1;
                            }
                        }
                        continue;
                    }

                    if budget.is_exhausted() {
                        stats.edges_deferred = stats.edges_deferred.saturating_add(1);
                        deferred.push(Reverse(DeferredWalk {
                            objective,
                            lb_f: item.f_cost,
                            lb_g: item.g_cost,
                            from_state,
                            to_node,
                            transfer_s,
                            seq,
                        }));
                        seq += 1;
                        continue;
                    }

                    let outcome = evaluate_walk_edge(
                        ctx,
                        oracles,
                        &nodes,
                        from_state.node,
                        to_node,
                        objective,
                        end_map_id,
                        budget,
                        stats,
                        &mut failures,
                    )?;
                    if let WalkOutcome::Found(edge) = &outcome {
                        let next_cost = walk_arrival_cost(
                            ctx,
                            from_cost,
                            nodes[from_state.node].point.point,
                            nodes[to_node].point.point,
                            map_id,
                            transfer_s,
                            edge,
                        );
                        if let Some((f_cost, next_h)) =
                            heuristic.priority(&nodes, objective, next_cost, to_node, 0)
                        {
                            heap.push(Reverse(QueueItem {
                                objective,
                                f_cost,
                                g_cost: next_cost,
                                h_s: next_h,
                                kind: QueueKind::Candidate {
                                    state: next_state,
                                    parent: Some((
                                        from_state,
                                        RouteEdge::Walk {
                                            map_id,
                                            edge: edge.clone(),
                                        },
                                    )),
                                },
                                seq,
                            }));
                            seq += 1;
                        }
                    }
                    local_evals.insert((from_state.node, to_node), outcome);
                }
            }
        }

        // Queue emptied without settling End: resume deferred edges in key order past the cap.
        let mut resumed = false;
        while let Some(Reverse(def)) = deferred.pop() {
            let next_state = State {
                node: def.to_node,
                arrived: ArrivedBy::Walk,
            };
            if settled.contains_key(&next_state) {
                continue;
            }
            if ctx.deadline.passed(ctx.clock) {
                return Err(SegmentFailure::Timeout);
            }
            let Some(from_rec) = settled.get(&def.from_state) else {
                continue;
            };
            let from_cost = from_rec.cost;
            let map_id = nodes[def.from_state.node].point.map_id;

            let outcome =
                if let Some(existing) = local_evals.get(&(def.from_state.node, def.to_node)) {
                    existing.clone()
                } else {
                    let eval = evaluate_walk_edge(
                        ctx,
                        oracles,
                        &nodes,
                        def.from_state.node,
                        def.to_node,
                        objective,
                        end_map_id,
                        budget,
                        stats,
                        &mut failures,
                    )?;
                    local_evals.insert((def.from_state.node, def.to_node), eval.clone());
                    eval
                };
            if let WalkOutcome::Found(edge) = outcome {
                let next_cost = walk_arrival_cost(
                    ctx,
                    from_cost,
                    nodes[def.from_state.node].point.point,
                    nodes[def.to_node].point.point,
                    map_id,
                    def.transfer_s,
                    &edge,
                );
                if let Some((f_cost, next_h)) =
                    heuristic.priority(&nodes, objective, next_cost, def.to_node, 0)
                {
                    heap.push(Reverse(QueueItem {
                        objective,
                        f_cost,
                        g_cost: next_cost,
                        h_s: next_h,
                        kind: QueueKind::Candidate {
                            state: next_state,
                            parent: Some((def.from_state, RouteEdge::Walk { map_id, edge })),
                        },
                        seq,
                    }));
                    seq += 1;
                    resumed = true;
                    break;
                }
            }
        }
        if !resumed {
            break;
        }
    }

    if let Some(map_id) = failures.unknown_tiles_map {
        return Err(SegmentFailure::TilesUnavailable { map_id });
    }
    if failures.unknown_node_pool {
        return Err(SegmentFailure::Timeout);
    }
    let (closest, gap_yd) = compute_closest_approach(segment.to, &failures.closest_candidates);
    Err(SegmentFailure::Unreachable { closest, gap_yd })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(map_id: u32, x: f32, y: f32, z: f32, terminal: Option<TerminalId>) -> GraphNode {
        GraphNode {
            point: SnappedPoint {
                map_id,
                point: WorldPoint { x, y, z },
                handle: 0,
            },
            terminal_id: terminal,
        }
    }

    #[test]
    fn heuristic_is_admissible_and_consistent_across_portals_vertical_links_and_maps() {
        // Nodes:
        // 0: start (map 0, 0,0,0)
        // 1: end (map 1, 500,0,0)
        // 2: fast same-map portal src on map 0 (100,0,0) -> node 3 (2000,0,0) in 1s
        // 3: boat dock on map 0 (2000,0,0) -> node 4 on map 1 (0,0,0) in 10s
        // 4: boat arrival on map 1 (0,0,0)
        // 5: vertical lift top on map 1 (0,0,200) (short vertical walk duration)
        let nodes = vec![
            node(0, 0.0, 0.0, 0.0, None),
            node(1, 500.0, 0.0, 0.0, None),
            node(0, 100.0, 0.0, 0.0, Some(TerminalId::TaxiNode(1))),
            node(0, 2000.0, 0.0, 0.0, Some(TerminalId::TaxiNode(2))),
            node(1, 0.0, 0.0, 0.0, Some(TerminalId::TaxiNode(3))),
            node(1, 0.0, 0.0, 200.0, None),
        ];
        let mut transports = vec![Vec::new(); nodes.len()];
        transports[2].push(TransportEdge {
            to: 3,
            arrived_by: ArrivedBy::Ride,
            edge: RouteEdge::Ride {
                route_key: "portal".to_owned(),
                hop: 0,
            },
            duration_s: 1.0,
            fare_copper: 0,
            danger_stops: 0,
        });
        transports[3].push(TransportEdge {
            to: 4,
            arrived_by: ArrivedBy::Ride,
            edge: RouteEdge::Ride {
                route_key: "boat".to_owned(),
                hop: 0,
            },
            duration_s: 10.0,
            fare_copper: 0,
            danger_stops: 0,
        });

        let speed = 7.0;
        let empty_fallbacks = HashSet::new();
        let h = MacroHeuristic::build(
            &nodes,
            &transports,
            &empty_fallbacks,
            speed,
            1,
            VariantKind::Fastest,
        );

        // Exact relaxed lower bounds:
        // node 4 -> end (500 / 7)
        let h4 = h.lower_bound_s(&nodes, 4);
        assert!(h4 <= 500.0 / speed && h4 > (500.0 / speed) * 0.999);
        // node 5 is directly above node 4: vertical diff 200 yd does not overestimate 1s lift.
        let h5 = h.lower_bound_s(&nodes, 5);
        assert!(h5 <= 1.0 + h4, "h5={h5} must be <= 1.0 + h4={}", 1.0 + h4);
        // node 3 -> boat(10) -> node 4 -> end
        let h3 = h.lower_bound_s(&nodes, 3);
        assert!(h3 <= 10.0 + 500.0 / speed && h3 > (10.0 + 500.0 / speed) * 0.999);
        // node 2 -> portal(1) -> node 3 -> boat(10) -> node 4 -> end (much smaller than 1900/7)
        let h2 = h.lower_bound_s(&nodes, 2);
        assert!(h2 <= 1.0 + 10.0 + 500.0 / speed);
        // node 0 -> walk(100/7) -> node 2 -> portal(1) -> boat(10) -> walk(500/7)
        let h0 = h.lower_bound_s(&nodes, 0);
        let expected_0 = 100.0 / speed + 1.0 + 10.0 + 500.0 / speed;
        assert!(h0 <= expected_0 && h0 > expected_0 * 0.999);
        // Consistency on every transport edge.
        for (u, edges) in transports.iter().enumerate() {
            let hu = h.lower_bound_s(&nodes, u);
            for edge in edges {
                let hv = h.lower_bound_s(&nodes, edge.to);
                assert!(hu <= edge.duration_s + hv, "u={u} v={}", edge.to);
            }
        }
        // Goal heuristic is exactly 0.
        assert!((h.lower_bound_s(&nodes, 1) - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn heuristic_handles_zero_speed_and_unreachable_nodes() {
        let nodes = vec![node(0, 0.0, 0.0, 0.0, None), node(1, 100.0, 0.0, 0.0, None)];
        let transports = vec![Vec::new(); 2];
        let empty_fallbacks = HashSet::new();
        let h = MacroHeuristic::build(
            &nodes,
            &transports,
            &empty_fallbacks,
            0.0,
            1,
            VariantKind::Fastest,
        );
        assert!(!h.lower_bound_s(&nodes, 0).is_finite());
        assert!((h.lower_bound_s(&nodes, 1) - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn cheapest_heuristic_separates_free_and_paid_bounds() {
        // 0: start (map 0, 0,0,0), 1: end (map 0, 1000,0,0)
        // 2: taxi_a (map 0, 50,0,0) -> paid flight (100c, 10s) -> 3: taxi_b (map 0, 950,0,0)
        let nodes = vec![
            node(0, 0.0, 0.0, 0.0, None),
            node(0, 1000.0, 0.0, 0.0, None),
            node(0, 50.0, 0.0, 0.0, Some(TerminalId::TaxiNode(1))),
            node(0, 950.0, 0.0, 0.0, Some(TerminalId::TaxiNode(2))),
        ];
        let mut transports = vec![Vec::new(); 4];
        transports[2].push(TransportEdge {
            to: 3,
            arrived_by: ArrivedBy::Flight,
            edge: RouteEdge::Flight { path_id: 1 },
            duration_s: 10.0,
            fare_copper: 100,
            danger_stops: 0,
        });
        let fallbacks = HashSet::new();
        let h = MacroHeuristic::build(
            &nodes,
            &transports,
            &fallbacks,
            7.0,
            1,
            VariantKind::Cheapest,
        );
        let (f_free, h_free) = h
            .priority(&nodes, VariantKind::Cheapest, SearchCost::ZERO, 0, 0)
            .expect("free start bound");
        assert_eq!(f_free.fare_copper, 0);
        // Over 0-copper edges, start(0)->end(1000) takes 1000/7 s (~142.85 s), not the paid flight.
        assert!(h_free > 140.0 && h_free <= 1000.0 / 7.0);
        // On a paid path (g.fare = 100), duration bound uses the fast flight edge (~10 + 100/7 s).
        let paid_g = SearchCost {
            duration_s: 0.0,
            fare_copper: 100,
            danger_s: 0.0,
            danger_stops: 0,
        };
        let (f_paid, h_paid) = h
            .priority(&nodes, VariantKind::Cheapest, paid_g, 0, 0)
            .expect("paid start bound");
        assert_eq!(f_paid.fare_copper, 100);
        assert!(h_paid < 40.0);
        // Cross-map node with no connection has None fare bound.
        let nodes_disc = vec![
            node(0, 0.0, 0.0, 0.0, None),
            node(0, 1000.0, 0.0, 0.0, None),
            node(0, 50.0, 0.0, 0.0, Some(TerminalId::TaxiNode(1))),
            node(0, 950.0, 0.0, 0.0, Some(TerminalId::TaxiNode(2))),
            node(2, 0.0, 0.0, 0.0, None),
        ];
        let mut t_disc = transports;
        t_disc.push(Vec::new());
        let h_disc = MacroHeuristic::build(
            &nodes_disc,
            &t_disc,
            &fallbacks,
            7.0,
            1,
            VariantKind::Cheapest,
        );
        assert!(h_disc.min_fare(&nodes_disc, 4).is_none());
    }
}
