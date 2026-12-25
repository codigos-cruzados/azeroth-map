//! Pure adapter crate over the Recast and Detour port.
//!
//! This crate is the only one that names the navigation library. It performs no I/O, starts no threads and logs
//! nothing. No library type appears in its public interface. This first part holds the foundation: the world frame
//! and keys ([`frame`]), the area table ([`area`]), the bake settings and their hash ([`settings`]), the hashes
//! ([`hash`]), the budget constants ([`budget`]), the bake of one ADT and its result types ([`bake`]), the collision source seam ([`source`]), the `WNAV` tile file ([`wnav`]),
//! the world with its residency ([`world`]), the islands table and its labelling ([`islands`]), the single-ADT probe ([`probe`]), the audits ([`audit`]), the cost inputs ([`cost`]), the queries ([`query`])
//! and the error type ([`error`]).
#![deny(missing_docs, unreachable_pub)]

pub mod area;
pub mod audit;
pub mod bake;
#[cfg(test)]
mod bake_tests;
pub mod budget;
pub mod cost;
mod dnav;
pub mod error;
pub mod frame;
pub mod hash;
pub mod index;
pub mod islands;
#[cfg(test)]
mod islands_tests;
pub mod probe;
pub mod query;
#[cfg(test)]
mod query_tests;
pub mod settings;
pub mod source;
#[cfg(test)]
mod testkit;
pub mod whpa;
#[cfg(test)]
mod whpa_tests;
pub mod wnav;
pub mod world;
#[cfg(test)]
mod world_tests;

pub use area::{AREAS, AreaRow, AreaSet, DefaultCost, MERGED_AREAS, PAINT_ORDER, SurfaceArea};
pub use bake::{
    AdtBake, AdtBakeOutcome, AdtStats, BakeLimits, BakedLink, SubtileBlob, SubtileStats, bake_adt,
    classify_slope,
};
pub use budget::{
    ADT_BAKE_MAX_MS, ADT_BAKE_MEDIAN_MS, ISLANDS_RESERVE_MIB, JOB_PEAK_BYTES,
    RESIDENT_BYTES_PER_FILE_BYTE, SUBTILE_LIBRARY_BYTES, WNAV_MAX_BYTES, WNAV_P95_BYTES,
    WWLK_P95_BYTES,
};
pub use cost::{CostProblem, CostProfile, PenaltyFactor, RegionCost, RegionRule};
pub use error::NavError;
pub use frame::{AdtKey, BakeBox, HALF_MAP_YD, SubtileKey, TILE_YD, WorldPoint, south_east};
pub use hash::{
    BAKE_CODE_VERSION, InputHashParts, LinkRecord, fnv1a64, hex, hex16, input_hash, sha256,
};
pub use islands::{AdtBytes, IslandTable, label_islands};
pub use probe::{AdtProbe, ProbeHit, SurfaceTriangle};
pub use query::{
    Corridor, EscapeOutcome, HeightSample, NavQuery, PathCorner, PathOutcome, PolyHandle,
    SNAP_MAX_POLYS, Snap, SnapColumn,
};
pub use settings::{NavSettings, PRODUCT_AGENT, SettingsRule};
pub use source::{CollisionSource, IndoorSource, OffMeshLink, PaintOut, TriangleOut};
pub use whpa::{
    AreaLookup, BorderPortals, CrossAdtLink, EDGE_FLAG_BIDIRECTIONAL, ExtractedPortal,
    MAX_PORTAL_SPAN_YD, NoAreaLookup, PortalLink, WHPA_VERSION, WhpaAdt, WhpaAreaRule, WhpaEdge,
    WhpaGraph, WhpaPath, WhpaPortal, WhpaStep, append_cross_adt_links, build_adt_edges, build_whpa,
    extract_border_portals,
};
pub use wnav::{WNAV_VERSION, WnavHeader, encode_wnav, read_wnav_header};
pub use world::{
    BakedAdtSpec, Generation, NavWorld, PreparedAdt, QUERY_NODES_LARGE, QUERY_NODES_SMALL,
    WorldSpec,
};
