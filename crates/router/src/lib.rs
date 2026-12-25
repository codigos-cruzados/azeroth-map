//! The pure route planner crate: C5 request/response types, cost model, navmesh oracle seam,
//! terminal tables, lazy multi-criteria search, variant selection and walk-edge cache.
//!
//! The crate does no I/O, starts no thread and reads no clock of its own: time comes from an injected
//! [`Clock`]. Every coordinate is in frame F (the world frame of the map tiles).

pub mod api;
pub mod budget;
pub mod clock;
pub mod cost;
pub mod danger;
pub mod edgecache;
pub mod legs;
pub mod model;
pub mod navoracle;
pub mod oracle;
pub mod plan;
pub mod router;
pub mod search;
pub mod snap;
pub mod terminals;
pub mod tilecache;
pub mod variants;

pub use api::{MapStatus, PlanError, Residency, parse_request};
pub use budget::{
    QUERY_BYTES_LARGE, QUERY_BYTES_SMALL, RESIDENT_BYTES_PER_FILE_BYTE, ROUTE_DATA_BYTES,
    RUNTIME_BYTES, SLOT_PAGE_BYTES, memory_bound_bytes,
};
pub use clock::{Clock, Deadline};
pub use cost::{
    CostError, CostKey, CostModel, DangerKey, INCLUDE_IMPASSABLE, RegionKey, UsableLink,
};
pub use danger::{
    DANGER_MASK_CACHE_ENTRIES, DANGER_SAMPLE_YD, DangerRegion, MaskCache, MaskExposure,
    MaskRegions, SAFER_PENALTY_FACTOR, danger_key, danger_profile,
};
pub use edgecache::{
    EdgeCache, EdgeCacheKey, RequestEdgeKey, RequestEdges, RequestNodeKey,
    SHORT_TERMINAL_WALK_MAX_YD, warm_short_terminal_edges,
};
pub use legs::{LEG_MERGE_MIN_YD, LegContext, LegsOutcome, build_legs};
pub use model::{PlanStats, Terminal, TerminalId, TerminalKind};
pub use navoracle::{NavMeshOracle, NavOracles, OracleStats, WHPA_DISTANCE_YD};
pub use oracle::{
    Corner, NavOracle, OracleError, OracleSet, SnapInput, SnapResult, SnapRule, SnappedPoint,
    UnknownReason, WalkEdge, WalkOutcome,
};
pub use plan::{PlanInputs, SNAP_RADIUS_YD, STUB_MIN_YD, plan_request};
pub use router::{RouteDataReport, Router, StageReport};
pub use search::{
    EvalBudget, Exposure, RouteEdge, SaferRegions, SearchContext, SegmentFailure, SegmentRequest,
    SegmentRoute, search_segment,
};
pub use snap::{
    BackendColumn, ESCAPE_MAX_VISITED, ESCAPE_RADIUS_YD, SNAP_LEVEL_BAND_YD, SNAP_MAX_LEVELS,
    SNAP_MIN_HALF_YD, SNAP_NARROW_HALF_YD, SNAP_NEAREST_SEARCH_YD, SnapBackend, snap_point,
};
pub use terminals::{TERMINAL_SNAP_RADIUS_YD, TerminalTable};
pub use tilecache::{
    AdtFile, AdtLoader, LedgerKey, LoadError, MapGeneration, MapSlot, ResidencyLedger,
    RouterConfig, SlotReport, StageError, TileCache, decide_residency,
};
pub use variants::{
    ShownVariant, VariantOutcome, VariantOutcomes, VariantSelection, select_variants,
};
