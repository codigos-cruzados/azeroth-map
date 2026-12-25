//! Cross-request LRU cache for terminal-to-terminal walk edges and per-request cache for stop/bind edges.

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::Mutex;

use navmesh::{Generation, WorldPoint};

use crate::budget::{EDGE_CACHE_MAX_BYTES, EDGE_CACHE_MAX_ENTRIES};
use crate::clock::{Clock, Deadline};
use crate::cost::{CostKey, CostModel, RegionKey};
use crate::model::TerminalId;
use crate::oracle::{Corner, NavOracle, OracleError, WalkEdge, WalkOutcome};
use crate::terminals::TerminalTable;

/// Maximum horizontal distance in yards for persisting and warming terminal-to-terminal walk edges
/// in [`EdgeCache`]. Longer terminal-to-terminal edges stay request-scoped in [`RequestEdges`].
pub const SHORT_TERMINAL_WALK_MAX_YD: f64 = 1_500.0;

/// Cache key of a terminal-to-terminal walk edge across requests.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EdgeCacheKey {
    /// Map id of both terminals.
    pub map_id: u32,
    /// Navmesh generation of `map_id`.
    pub nav_generation: Generation,
    /// Route-data generation string.
    pub route_data_generation: String,
    /// Origin terminal.
    pub from: TerminalId,
    /// Destination terminal.
    pub to: TerminalId,
    /// Cost model and region key.
    pub cost_key: CostKey,
}

/// Estimates the heap + stack memory footprint in bytes of one cache entry.
fn estimate_entry_bytes(key: &EdgeCacheKey, edge: &WalkEdge) -> usize {
    let terminal_bytes = |id: &TerminalId| match id {
        TerminalId::TaxiNode(_) => 0,
        TerminalId::RouteStop {
            route_key,
            stop_key,
        } => route_key.len() + stop_key.len(),
    };
    size_of::<EdgeCacheKey>()
        + key.route_data_generation.len()
        + terminal_bytes(&key.from)
        + terminal_bytes(&key.to)
        + size_of::<WalkEdge>()
        + edge.corners.len() * size_of::<Corner>()
}

/// One node in the intrusive doubly-linked LRU list.
struct LruNode {
    key: EdgeCacheKey,
    edge: WalkEdge,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Internal LRU state protected by [`EdgeCache`]'s mutex.
struct LruState {
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    head: Option<usize>,
    tail: Option<usize>,
    nodes: Vec<Option<LruNode>>,
    free_slots: Vec<usize>,
    index: HashMap<EdgeCacheKey, usize>,
}

impl LruState {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            total_bytes: 0,
            head: None,
            tail: None,
            nodes: Vec::new(),
            free_slots: Vec::new(),
            index: HashMap::new(),
        }
    }

    fn unlink(&mut self, slot: usize) {
        let (prev, next) = {
            let Some(node) = self.nodes[slot].as_ref() else {
                return;
            };
            (node.prev, node.next)
        };
        if let Some(p) = prev {
            if let Some(p_node) = self.nodes[p].as_mut() {
                p_node.next = next;
            }
        } else {
            self.head = next;
        }
        if let Some(n) = next {
            if let Some(n_node) = self.nodes[n].as_mut() {
                n_node.prev = prev;
            }
        } else {
            self.tail = prev;
        }
        if let Some(node) = self.nodes[slot].as_mut() {
            node.prev = None;
            node.next = None;
        }
    }

    fn push_front(&mut self, slot: usize) {
        let old_head = self.head;
        if let Some(node) = self.nodes[slot].as_mut() {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head {
            if let Some(h_node) = self.nodes[h].as_mut() {
                h_node.prev = Some(slot);
            }
        } else {
            self.tail = Some(slot);
        }
        self.head = Some(slot);
    }

    fn remove_slot(&mut self, slot: usize) {
        self.unlink(slot);
        if let Some(node) = self.nodes[slot].take() {
            self.index.remove(&node.key);
            self.total_bytes = self.total_bytes.saturating_sub(node.bytes);
            self.free_slots.push(slot);
        }
    }

    fn evict_until_within_bounds(&mut self) {
        while self.index.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let Some(oldest) = self.tail else {
                break;
            };
            self.remove_slot(oldest);
        }
    }

    fn get(&mut self, key: &EdgeCacheKey) -> Option<WalkEdge> {
        let &slot = self.index.get(key)?;
        self.unlink(slot);
        self.push_front(slot);
        self.nodes[slot].as_ref().map(|node| node.edge.clone())
    }

    fn insert(&mut self, key: EdgeCacheKey, edge: WalkEdge) {
        let bytes = estimate_entry_bytes(&key, &edge);
        if self.max_entries == 0 || bytes > self.max_bytes {
            return;
        }
        if let Some(&slot) = self.index.get(&key) {
            if let Some(node) = self.nodes[slot].as_mut() {
                self.total_bytes = self.total_bytes.saturating_sub(node.bytes);
                node.edge = edge;
                node.bytes = bytes;
                self.total_bytes = self.total_bytes.saturating_add(bytes);
            }
            self.unlink(slot);
            self.push_front(slot);
            self.evict_until_within_bounds();
            return;
        }

        let node = LruNode {
            key: key.clone(),
            edge,
            bytes,
            prev: None,
            next: None,
        };
        let slot = if let Some(free) = self.free_slots.pop() {
            self.nodes[free] = Some(node);
            free
        } else {
            let idx = self.nodes.len();
            self.nodes.push(Some(node));
            idx
        };
        self.index.insert(key, slot);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.push_front(slot);
        self.evict_until_within_bounds();
    }

    fn retain(&mut self, mut keep: impl FnMut(&EdgeCacheKey) -> bool) {
        let to_remove: Vec<usize> = self
            .index
            .iter()
            .filter_map(|(key, &slot)| (!keep(key)).then_some(slot))
            .collect();
        for slot in to_remove {
            self.remove_slot(slot);
        }
    }
}

/// Thread-safe bounded LRU cache of evaluated terminal-to-terminal walk edges across requests.
pub struct EdgeCache {
    state: Mutex<LruState>,
}

impl Default for EdgeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl EdgeCache {
    /// Creates an empty cache with the default budget (`EDGE_CACHE_MAX_ENTRIES`, `EDGE_CACHE_MAX_BYTES`).
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(EDGE_CACHE_MAX_ENTRIES, EDGE_CACHE_MAX_BYTES)
    }

    /// Creates an empty cache with explicit entry and byte limits.
    #[must_use]
    pub fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(LruState::new(max_entries, max_bytes)),
        }
    }

    /// Looks up a cached walk edge and promotes it to most-recently-used on hit.
    #[must_use]
    pub fn get(&self, key: &EdgeCacheKey) -> Option<WalkEdge> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(key)
    }

    /// Inserts or updates a terminal-to-terminal walk edge, evicting least-recently-used entries as needed.
    pub fn insert(&self, key: EdgeCacheKey, edge: WalkEdge) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(key, edge);
    }

    /// Drops every entry belonging to `(map_id, nav_generation)`.
    pub fn drop_nav_generation(&self, map_id: u32, nav_generation: Generation) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|key| !(key.map_id == map_id && key.nav_generation == nav_generation));
    }

    /// Drops every entry on `map_id` whose nav generation differs from `keep`.
    pub fn drop_other_nav_generations(&self, map_id: u32, keep: Generation) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|key| key.map_id != map_id || key.nav_generation == keep);
    }

    /// Drops every entry belonging to `route_data_generation`.
    pub fn drop_route_data_generation(&self, route_data_generation: &str) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|key| key.route_data_generation != route_data_generation);
    }

    /// Drops every entry whose route-data generation differs from `keep`.
    pub fn drop_other_route_data_generations(&self, keep: &str) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|key| key.route_data_generation == keep);
    }

    /// Returns true when `key` is present in the cache without promoting or cloning it.
    #[must_use]
    pub fn contains(&self, key: &EdgeCacheKey) -> bool {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.index.contains_key(key)
    }

    /// Returns the number of cached entries.
    #[must_use]
    pub fn len(&self) -> usize {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.index.len()
    }

    /// Returns true when the cache holds no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the approximate byte footprint of all cached entries.
    #[must_use]
    pub fn bytes(&self) -> usize {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.total_bytes
    }
}

/// Endpoint key for the per-request edge cache (stops, bind point and terminals).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RequestNodeKey {
    /// A snapped stop or bind point, keyed by its coordinates and opaque handle.
    Point {
        /// Map id of the point.
        map_id: u32,
        /// `x.to_bits()`.
        x_bits: u32,
        /// `y.to_bits()`.
        y_bits: u32,
        /// `z.to_bits()`.
        z_bits: u32,
        /// Opaque snap handle.
        handle: u64,
    },
    /// A transport terminal.
    Terminal(TerminalId),
}

/// Cache key of a per-request walk edge touching a stop or bind point.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RequestEdgeKey {
    /// Map id of both endpoints.
    pub map_id: u32,
    /// Origin endpoint.
    pub from: RequestNodeKey,
    /// Destination endpoint.
    pub to: RequestNodeKey,
    /// Cost model and region key.
    pub cost_key: CostKey,
}

/// Request-scoped cache for walk edges that touch a stop or hearthstone bind point, as well as
/// long (`> SHORT_TERMINAL_WALK_MAX_YD`) or non-`Found` terminal-to-terminal walk outcomes.
///
/// These edges are never inserted into the cross-request [`EdgeCache`]; they live only for one request so
/// variants that share a [`CostKey`] (`fastest`, `cheapest`, `groundOnly`) reuse them without re-evaluating.
#[derive(Clone, Debug, Default)]
pub struct RequestEdges {
    entries: HashMap<RequestEdgeKey, WalkOutcome>,
}

impl RequestEdges {
    /// Creates an empty per-request edge cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Looks up a previously evaluated walk-edge outcome for this request.
    #[must_use]
    pub fn get(&self, key: &RequestEdgeKey) -> Option<&WalkOutcome> {
        self.entries.get(key)
    }

    /// Stores a walk-edge outcome for the remainder of the request.
    pub fn insert(&mut self, key: RequestEdgeKey, outcome: WalkOutcome) {
        self.entries.insert(key, outcome);
    }

    /// Returns the number of cached entries in this request.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns true when no per-request edges have been cached yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Computes the horizontal Euclidean distance in yards between two world points.
fn horizontal_distance(a: WorldPoint, b: WorldPoint) -> f64 {
    let dx = f64::from(b.x) - f64::from(a.x);
    let dy = f64::from(b.y) - f64::from(a.y);
    dx.hypot(dy)
}

/// Pre-warms short (`<= SHORT_TERMINAL_WALK_MAX_YD`) terminal-to-terminal walk edges on one map
/// into `edge_cache`, keyed by `(map_id, nav_generation, route_data_generation, from, to, cost_key)`.
///
/// Candidate pairs are evaluated in ascending horizontal-distance order, skipping pairs already
/// present in `edge_cache`. Stops cleanly when `max_pairs` evaluations have been run or `deadline`
/// has elapsed. Only `WalkOutcome::Found` edges are inserted. Pure (no I/O, no threads, no logging).
///
/// # Errors
/// [`OracleError`] if an underlying [`NavOracle::walk`] call fails with a hard error (note that
/// deadline expiration before a pair stops warming cleanly and returns the count warmed so far).
#[allow(
    clippy::too_many_arguments,
    reason = "pure warming helper explicitly takes cache, generation keys, oracle, cost model, cap and clock"
)]
pub fn warm_short_terminal_edges(
    edge_cache: &EdgeCache,
    map_id: u32,
    nav_generation: Generation,
    route_data_generation: &str,
    terminals: &TerminalTable,
    oracle: &mut dyn NavOracle,
    cost: &CostModel,
    max_pairs: usize,
    clock: &dyn Clock,
    deadline: Deadline,
) -> Result<usize, OracleError> {
    if max_pairs == 0 {
        return Ok(0);
    }
    let cost_key = cost.key(RegionKey::None);
    let all = terminals.all();
    let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
    for (i, from) in all.iter().enumerate() {
        for (j, to) in all.iter().enumerate() {
            if i == j {
                continue;
            }
            let dist = horizontal_distance(from.at.point, to.at.point);
            if dist <= SHORT_TERMINAL_WALK_MAX_YD {
                pairs.push((dist, i, j));
            }
        }
    }
    pairs.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| all[a.1].id.cmp(&all[b.1].id))
            .then_with(|| all[a.2].id.cmp(&all[b.2].id))
    });

    let mut warmed = 0_usize;
    let mut attempted = 0_usize;
    for (_, i, j) in pairs {
        if attempted >= max_pairs || deadline.passed(clock) {
            break;
        }
        let from = &all[i];
        let to = &all[j];
        let key = EdgeCacheKey {
            map_id,
            nav_generation,
            route_data_generation: route_data_generation.to_owned(),
            from: from.id.clone(),
            to: to.id.clone(),
            cost_key,
        };
        if edge_cache.contains(&key) {
            continue;
        }
        attempted += 1;
        if let WalkOutcome::Found(edge) =
            oracle.walk(&from.at, &to.at, cost.cost_profile(), None)?
        {
            edge_cache.insert(key, edge);
            warmed += 1;
        }
    }
    Ok(warmed)
}
