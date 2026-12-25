//! The navmesh seam as the planner sees it: traits and value types decoupled from `navmesh` query internals.
//!
//! `router-navmesh` implements [`NavOracle`] and [`OracleSet`] over `navmesh`; unit tests supply a fake
//! implementation over a synthetic graph.

use navmesh::{CostProfile, NavError, RegionRule, SurfaceArea, WorldPoint};

/// The navmesh as the planner sees it, for one map and one request.
pub trait NavOracle {
    /// Snaps a point with the level-selection rules of [`SnapInput::rule`].
    ///
    /// # Errors
    /// [`OracleError`] on deadline expiry, ADT pin-cap overflow or a navmesh adapter error.
    fn snap(&mut self, input: SnapInput, cost: &CostProfile) -> Result<SnapResult, OracleError>;

    /// Evaluates one walk edge between two snapped points under `cost` and an optional `region` rule.
    ///
    /// # Errors
    /// [`OracleError`] on deadline expiry, ADT pin-cap overflow or a navmesh adapter error.
    fn walk(
        &mut self,
        from: &SnappedPoint,
        to: &SnappedPoint,
        cost: &CostProfile,
        region: Option<&dyn RegionRule>,
    ) -> Result<WalkOutcome, OracleError>;

    /// Samples bias-corrected heights along a walk edge's corners every `step_yd` yards.
    ///
    /// # Errors
    /// [`OracleError`] on deadline expiry, ADT pin-cap overflow or a navmesh adapter error.
    fn densify(&mut self, edge: &WalkEdge, step_yd: f32) -> Result<Vec<WorldPoint>, OracleError>;

    /// Returns true when `edge` is a coarse hierarchical (`WHPA`) walk edge awaiting corridor refinement.
    fn is_unrefined(&self, _edge: &WalkEdge) -> bool {
        false
    }

    /// Refines a coarse hierarchical (`WHPA`) walk edge across its corridor ADTs into an exact navmesh path.
    ///
    /// Implementations without deferred refinement return `edge.clone()`.
    ///
    /// # Errors
    /// [`OracleError`] on deadline expiry, ADT pin-cap overflow or a navmesh adapter error.
    fn refine_walk(
        &mut self,
        edge: &WalkEdge,
        cost: &CostProfile,
        blocked: Option<&dyn RegionRule>,
        penalty: Option<&dyn RegionRule>,
    ) -> Result<WalkEdge, OracleError> {
        let _ = (cost, blocked, penalty);
        Ok(edge.clone())
    }
}

/// Result of one walk-edge evaluation.
#[derive(Clone, Debug, PartialEq)]
pub enum WalkOutcome {
    /// A walkable path was found.
    Found(WalkEdge),
    /// Proven absent for this profile and region rule.
    Absent {
        /// Last reachable point closest to the target, if any.
        closest: Option<WorldPoint>,
    },
    /// Not decided because of resource limits or missing tiles.
    Unknown {
        /// Why the edge could not be decided.
        reason: UnknownReason,
        /// Last reachable point closest to the target, if any.
        closest: Option<WorldPoint>,
    },
}

/// Why a walk-edge evaluation could not decide reachability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnknownReason {
    /// Node pools were exhausted and any chained fallback failed.
    NodePool,
    /// One or more required terrain tiles could not be read.
    Tiles,
}

/// Hard error returned by a [`NavOracle`] call.
#[derive(Debug, thiserror::Error)]
pub enum OracleError {
    /// The request planning deadline elapsed before the call finished.
    #[error("route planning deadline passed")]
    DeadlinePassed,
    /// The query required pinning more ADTs than the cache allows.
    #[error("route exceeded the ADT pin cap")]
    PinCapExceeded,
    /// An underlying navmesh adapter error.
    #[error("navmesh adapter error: {0}")]
    Adapter(#[from] NavError),
}

/// Which level-selection rule a snap applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SnapRule {
    /// A stop supplied by the user.
    UserStop,
    /// A taxi node or curated transport stop.
    Terminal,
    /// A hearthstone bind point.
    Bind,
}

/// Input of one snap operation. `z` is bias-corrected when given.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SnapInput {
    /// Map of the point.
    pub map_id: u32,
    /// X in yards (frame F).
    pub x: f64,
    /// Y in yards (frame F).
    pub y: f64,
    /// Optional height in yards (frame F).
    pub z: Option<f32>,
    /// Maximum snap radius in yards.
    pub radius_yd: f32,
    /// Which level-selection rule applies.
    pub rule: SnapRule,
}

/// A point on the navmesh of one map.
///
/// `handle` is opaque to the planner: the oracle that produced the point maps it to its own navmesh snap,
/// and an oracle that did not issue it re-snaps `point`.
#[derive(Clone, Debug, PartialEq)]
pub struct SnappedPoint {
    /// Map the point lies on.
    pub map_id: u32,
    /// Position in frame F.
    pub point: WorldPoint,
    /// Opaque oracle-owned handle.
    pub handle: u64,
}

/// Outcome of a snap operation.
#[derive(Clone, Debug, PartialEq)]
pub enum SnapResult {
    /// The input snapped to walkable ground within `radius_yd`.
    Snapped {
        /// The snapped point on the navmesh.
        at: SnappedPoint,
        /// Distance moved from the input in yards.
        moved_yd: f32,
        /// True when the input had no height and multiple levels qualified.
        level_guessed: bool,
        /// Other qualifying levels at the same `(x, y)`.
        alternatives: Vec<WorldPoint>,
        /// True when an unloadable ADT was skipped while snapping.
        tiles_missing: bool,
    },
    /// No walkable level was found within `radius_yd`.
    TooFar {
        /// Nearest walkable distance from the wider search, if any.
        nearest_yd: Option<f32>,
        /// True when an unloadable ADT was skipped while snapping.
        tiles_missing: bool,
    },
}

/// One corner of a walk edge: the router's copy of a navmesh path corner.
#[derive(Clone, Debug, PartialEq)]
pub struct Corner {
    /// Position of the corner in frame F.
    pub point: WorldPoint,
    /// Surface area of the polygon entered at this corner.
    pub area: SurfaceArea,
    /// Whether the polygon entered at this corner is indoors.
    pub indoor: bool,
    /// Off-mesh link id when the segment leaving this corner crosses a link.
    pub link_id: Option<u32>,
}

/// One evaluated walk edge between two snapped points.
#[derive(Clone, Debug, PartialEq)]
pub struct WalkEdge {
    /// Corners of the path in order, with area, indoor flag and link id.
    pub corners: Vec<Corner>,
    /// Travel time in seconds under the request's cost model.
    pub duration_s: f64,
    /// 3D length along the corners in yards.
    pub length_yd: f64,
    /// `Some(gap_ratio)` for a chained fallback (`approximate_long_route`), else `None`.
    pub approximate: Option<f32>,
    /// True when an unloadable ADT was skipped while finding the path.
    pub tiles_missing: bool,
}

/// The oracles of one request, one per map, created on first need.
pub trait OracleSet {
    /// Returns the oracle for `map_id`, or `None` when the map has no usable nav world.
    fn oracle(&mut self, map_id: u32) -> Option<&mut dyn NavOracle>;
}
