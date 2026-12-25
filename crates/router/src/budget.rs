//! Time, search and cache budget constants of the route planner.
//!
//! Every constant here is a single source of truth for the planner and its callers; each doc comment names
//! the lead check that may adjust it.

/// Default per-request planning deadline in milliseconds. Restored to the final SLO after H5.1-H5.4.
pub const PLAN_DEADLINE_MS: u64 = 8_000;

/// Maximum walk-edge evaluations per request across all variants and segments before deferring.
/// Lead check LC28 may change it.
pub const MAX_EDGE_EVALS: u32 = 96;

/// Maximum number of chained fallback links for a long walk edge. Lead check LC29 may change it.
pub const CHAIN_MAX_LINKS: usize = 32;

/// Minimum horizontal progress in yards required per link of a chained fallback.
/// Lead check LC29 may change it.
pub const CHAIN_MIN_PROGRESS_YD: f64 = 100.0;

/// Maximum number of terminal-to-terminal walk edges held by the cross-request edge cache.
/// Lead check LC28 may change it.
pub const EDGE_CACHE_MAX_ENTRIES: usize = 4_096;

/// Maximum approximate memory in bytes held by the cross-request edge cache (32 MiB).
/// Lead check LC28 may change it.
pub const EDGE_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Resident bytes estimated per file byte; re-exported from `navmesh::budget` so LC29 changes one value.
pub use navmesh::budget::RESIDENT_BYTES_PER_FILE_BYTE;

/// Estimated memory in bytes of one navmesh query at 65,535 nodes (3.5 MiB).
/// Lead check LC29 may change it.
pub const QUERY_BYTES_LARGE: u64 = 7 * 512 * 1024;

/// Estimated memory in bytes of one navmesh query at 4,096 nodes (0.25 MiB).
/// Lead check LC29 may change it.
pub const QUERY_BYTES_SMALL: u64 = 256 * 1024;

/// Estimated memory in bytes of one keyed slot page of 1,024 slots (64 KiB).
/// Lead check LC29 may change it.
pub const SLOT_PAGE_BYTES: u64 = 64 * 1024;

/// Estimated memory in bytes of parsed route data (snapshot, grids and terminal tables; 32 MiB).
/// Lead check LC29 may change it.
pub const ROUTE_DATA_BYTES: u64 = 32 * 1024 * 1024;

/// Estimated memory in bytes of the runtime, HTTP buffers and logs (32 MiB).
/// Lead check LC29 may change it.
pub const RUNTIME_BYTES: u64 = 32 * 1024 * 1024;

/// Computes the upper memory bound in bytes reported in `router.ready`:
/// `2 * B + W * 2 * (QUERY_BYTES_LARGE + QUERY_BYTES_SMALL) + I + S + 2 * ROUTE_DATA_BYTES + EDGE_CACHE_MAX_BYTES + RUNTIME_BYTES`.
///
/// Uses saturating arithmetic so extreme inputs never overflow.
#[must_use]
pub fn memory_bound_bytes(
    tile_budget_bytes: u64,
    workers: u32,
    island_bytes: u64,
    slot_page_bytes: u64,
) -> u64 {
    let tile_term = tile_budget_bytes.saturating_mul(2);
    let per_worker = QUERY_BYTES_LARGE
        .saturating_add(QUERY_BYTES_SMALL)
        .saturating_mul(2);
    let query_term = u64::from(workers).saturating_mul(per_worker);
    let route_data_term = ROUTE_DATA_BYTES.saturating_mul(2);
    let edge_cache_bytes = u64::try_from(EDGE_CACHE_MAX_BYTES).unwrap_or(u64::MAX);
    tile_term
        .saturating_add(query_term)
        .saturating_add(island_bytes)
        .saturating_add(slot_page_bytes)
        .saturating_add(route_data_term)
        .saturating_add(edge_cache_bytes)
        .saturating_add(RUNTIME_BYTES)
}
