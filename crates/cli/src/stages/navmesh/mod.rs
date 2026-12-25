//! The `navmesh` stage: bakes the navmesh tiles (`WNAV`, `WISL`, the index) and the walkability overlays (`WWLK`) of one
//! map or every map of the world layout, incrementally by the `inputHash` of each ADT.
//!
//! Modules:
//! - `plan`: the manifest and `inputHash` of each ADT, the skip or bake decision, the `--dry-run` output;
//! - `explain`: the `--explain` manifest diff and lock-free stdout output;
//! - `dump`: the `--debug-dump` Wavefront OBJ writers for bake inputs, area paints and navmesh detail triangles;
//! - `job`: the bake of one ADT up to its files;
//! - `verify`: the read-back of every ADT baked in the run;
//! - `publish`: the new index, the islands file, the write rule and the collection of unnamed files;
//! - `report`: `report.json`.
//!
//! # Write rule
//!
//! 1. The run takes `nav/v1/{mapId}/.lock` with create-new and its trace id; a second run exits 1 naming the holder.
//! 2. Each data file is written as `<name>.part` and renamed; a name that exists is not rewritten.
//! 3. The verify pass runs; a failing ADT is `failed` and its new files are not named.
//! 4. The current `index.json` becomes `index.prev.json`.
//! 5. The new `index.json` is written after every file it names exists; the nav index goes before the walk index.
//! 6. The files no index names, and stale `.part` files, are collected.
//! 7. The lock is removed.

mod dump;
mod explain;
mod job;
mod plan;
mod publish;
mod report;
#[cfg(test)]
pub(crate) mod testkit;
#[cfg(test)]
mod tests;
mod verify;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use bakers::collision::{
    CollisionInputs, CollisionLimits, GatherSettings, ObjectTile, PlacementIndex, PlacementReport,
    build_placement_index,
};
use bakers::world::{LAYOUT, Placement, placement_of, validate_layout};
use navmesh::index::{AdtEntry, AdtStatus, NavIndex, WalkIndex};
use navmesh::{
    AdtKey, ISLANDS_RESERVE_MIB, JOB_PEAK_BYTES, NavSettings, OffMeshLink,
    RESIDENT_BYTES_PER_FILE_BYTE, WorldPoint,
};
use rayon::prelude::*;
use routedata::curated::{self, Elevator, elevator_geometry_hash};
use serde_json::Value;
use wowread::WowReadError;
use wowread::db2_tables::{LIQUID_TYPE, decode_liquid_types};
use wowread::world_frame::AdtCoord;

use self::job::{JobOutcome, JobResult, WalkCellFile, run_job};
use self::plan::{
    Manifest, ManifestDiff, PlanEntry, diff_manifests, dry_run_json, key_of, manifest_json,
    parse_manifest, plan_adts,
};
use self::publish::{
    AdtResult, INDEX_NAME, build_entries, build_links, build_nav_index, build_walk_index,
    build_whpa_file, collect, current_of, label, read_optional, write_islands, write_nav_index,
    write_whpa,
};
use self::report::{
    AdtReport, AdtRow, IslandsReport, RunInfo, WhpaReport, peak_rss_bytes, report_json,
};
use self::verify::{VerifyEvent, VerifyOutcome, verify_adt};
use crate::cli::{MapScope, NavmeshArgs};
use crate::collision_inputs::{
    CacheStats, CascCollisionInputs, CollisionCacheSettings, liquid_type_facts,
    load_model_listfile, prefetch_models,
};
use crate::error::CliError;
use crate::fs_io::write_atomic;
use crate::install::open_install;
use crate::settings::Settings;
use crate::stages::route_data::{LockGuard, acquire_lock};
use crate::stages::terrain::{load_listfile, resolve_wdt};
use crate::telemetry::{current_trace_id, elapsed_ms, now_rfc3339};

/// Name of the lock file inside the map folder.
const LOCK_NAME: &str = ".lock";

/// Name of the report inside the map folder.
const REPORT_NAME: &str = "report.json";

/// Most curated-file pointers one log line carries.
const MAX_LOGGED_POINTERS: usize = 50;

/// Interval of the progress line and the memory sample.
const PROGRESS_EVERY: Duration = Duration::from_secs(1);

/// Pause of the coordinator between two checks of the jobs.
const COORDINATOR_POLL: Duration = Duration::from_millis(20);

/// Bytes in one MiB.
const MIB: u64 = 1024 * 1024;

/// An off-mesh link of the map with the geometry hash of its curated elevator.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MapLink {
    /// The link as the bake takes it.
    pub link: OffMeshLink,
    /// The geometry hash of the elevator, 16 lowercase hexadecimal characters.
    pub geometry_hash: String,
}

/// The flags of a run that the stage reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RunFlags {
    /// Ignore stored hashes.
    pub force: bool,
    /// Print the plan and write nothing.
    pub dry_run: bool,
    /// Remove a stale lock first.
    pub break_lock: bool,
    /// The ADTs to bake; empty means every ADT of the WDT.
    pub adts: Vec<AdtCoord>,
    /// Print the input manifest and diff of this ADT without baking or taking a lock.
    pub explain: Option<AdtCoord>,
    /// Write per-sub-tile OBJ files of baked ADTs into this folder.
    pub debug_dump: Option<PathBuf>,
}

/// Everything the stage needs for one map, once the install has been read. [`run`] builds it from CASC and the tests
/// build it from synthetic inputs.
pub(crate) struct MapContext<'a> {
    /// The map.
    pub map_id: u32,
    /// The parsed files the gather reads.
    pub inputs: &'a dyn CollisionInputs,
    /// The placement index of the map.
    pub index: &'a PlacementIndex,
    /// The limits and the known liquid types.
    pub gather: &'a GatherSettings,
    /// Listing misses of the index build; above zero every selected ADT is baked.
    pub listing_misses: u32,
    /// Every ADT of the WDT.
    pub wdt_adts: Vec<AdtCoord>,
    /// The curated links of the map.
    pub links: Vec<MapLink>,
    /// The place of the map in the world layout; `None` for a map with no walk overlay.
    pub placement: Option<Placement>,
    /// The `nav/v1/{mapId}` folder.
    pub nav_dir: PathBuf,
    /// The `walk/v1/{mapId}` folder.
    pub walk_dir: PathBuf,
    /// The bake settings.
    pub nav: NavSettings,
    /// The flags.
    pub flags: RunFlags,
    /// The trace id of the run.
    pub trace_id: String,
    /// Bake threads.
    pub threads: usize,
    /// Memory budget in MiB.
    pub memory_budget_mib: u64,
    /// Reads the counters of the collision caches.
    pub cache_stats: &'a (dyn Fn() -> CacheStats + Sync),
    /// Receives the `--dry-run` JSON of the map; the command writes it to stdout.
    pub dry_run_out: &'a (dyn Fn(&[u8]) -> std::io::Result<()> + Sync),
}

/// What a run did with one map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapOutcome {
    /// The map.
    pub map_id: u32,
    /// The generation of the index of the map after the run; `None` for a dry run.
    pub generation: Option<String>,
    /// ADTs baked in this run.
    pub baked: u32,
    /// ADTs skipped because their inputs are unchanged.
    pub skipped: u32,
    /// ADTs found empty in this run.
    pub empty: u32,
    /// ADTs that failed, in this run or kept from an earlier one.
    pub failed: u32,
    /// ADTs never baked.
    pub pending: u32,
}

/// What a run did, map by map in ascending map id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavmeshOutcome {
    /// The maps of the run.
    pub maps: Vec<MapOutcome>,
}

/// Writes a data file through a `.part` file unless its name exists: files are named by content, so an existing name
/// holds the same bytes.
///
/// # Arguments
///
/// * `path` - The final path.
/// * `bytes` - The content.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the folder, the temporary file or the rename fails.
pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> Result<(), CliError> {
    if path.exists() {
        return Ok(());
    }
    write_atomic(path, bytes)
}

/// The number of bake threads: `min(CPUs, requested, floor((budget - model cache - islands reserve) / 512))`, at
/// least 1.
///
/// # Arguments
///
/// * `cpus` - Logical CPUs.
/// * `requested` - `--threads` or `NAV_BAKE_THREADS`; `None` means every CPU.
/// * `memory_budget_mib` - `NAV_BAKE_MEMORY_MB`.
/// * `model_cache_mib` - `COLLISION_MODEL_CACHE_MIB`.
///
/// # Returns
///
/// The thread count.
pub(crate) fn bake_threads(
    cpus: usize,
    requested: Option<usize>,
    memory_budget_mib: u64,
    model_cache_mib: usize,
) -> usize {
    let reserved = u64::try_from(model_cache_mib)
        .unwrap_or(u64::MAX)
        .saturating_add(ISLANDS_RESERVE_MIB);
    let per_job = (JOB_PEAK_BYTES / MIB).max(1);
    let by_memory = memory_budget_mib.saturating_sub(reserved) / per_job;
    let by_memory = usize::try_from(by_memory).unwrap_or(usize::MAX);
    cpus.min(requested.unwrap_or(cpus)).min(by_memory).max(1)
}

/// Parses one `AX_AY` token with two ASCII digits per coordinate in `00..=63`.
///
/// # Arguments
///
/// * `token` - The token to parse.
///
/// # Returns
///
/// The coordinate, or `None` when the shape or range is invalid.
pub(crate) fn parse_adt_token(token: &str) -> Option<AdtCoord> {
    let parts: Vec<&str> = token.split('_').collect();
    let is_shape = parts.len() == 2
        && parts
            .iter()
            .all(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_digit()));
    if !is_shape {
        return None;
    }
    let ax = parts[0].parse::<u8>().ok()?;
    let ay = parts[1].parse::<u8>().ok()?;
    if ax < 64 && ay < 64 {
        Some(AdtCoord { x: ax, y: ay })
    } else {
        None
    }
}

/// Parses the `--adts` tokens.
///
/// # Arguments
///
/// * `tokens` - The tokens, each `AX_AY` with two digits each.
///
/// # Returns
///
/// The ADTs in the order given, without repeats, and one problem text for each token that is malformed.
pub(crate) fn parse_adt_tokens(tokens: &[String]) -> (Vec<AdtCoord>, Vec<String>) {
    let mut adts: Vec<AdtCoord> = Vec::new();
    let mut problems = Vec::new();
    for token in tokens {
        match parse_adt_token(token) {
            Some(adt) => {
                if !adts.contains(&adt) {
                    adts.push(adt);
                }
            }
            None => problems.push(format!(
                "--adts entry {token:?} is not AX_AY with two digits each, 00 to 63"
            )),
        }
    }
    (adts, problems)
}

/// Lists every usage problem at once.
///
/// # Arguments
///
/// * `args` - The parsed `navmesh` command-line flags.
/// * `wdt_adts` - The ADTs of the WDT, when known: an `--adts` or `--explain` entry outside it is a problem.
/// * `curated_errors` - The number of problems of the curated file, 0 when it is valid or not read yet.
///
/// # Returns
///
/// One text per problem, empty when the arguments are valid.
pub(crate) fn usage_problems(
    args: &NavmeshArgs,
    wdt_adts: Option<&[AdtCoord]>,
    curated_errors: usize,
) -> Vec<String> {
    let mut problems = Vec::new();
    if args.explain.is_some() {
        if args.scope.all {
            problems.push("--explain cannot be combined with --all".to_owned());
        } else if args.scope.map_id.is_none() {
            problems.push("--explain requires --map-id <ID>".to_owned());
        }
    } else if args.scope.map_id.is_none() && !args.scope.all {
        problems.push("pass --map-id <ID> or --all".to_owned());
    } else if args.scope.map_id.is_some() && args.scope.all {
        problems.push("--map-id and --all cannot be combined".to_owned());
    }
    if args.dry_run && args.debug_dump.is_some() {
        problems.push("--dry-run cannot be combined with --debug-dump".to_owned());
    }
    if args.subtiles_per_adt != 4 && args.subtiles_per_adt != 8 {
        problems.push(format!(
            "--subtiles-per-adt must be 4 or 8, got {}",
            args.subtiles_per_adt
        ));
    }
    let (adts, token_problems) = parse_adt_tokens(&args.adts);
    problems.extend(token_problems);
    if let Some(wdt) = wdt_adts {
        for adt in adts.iter().filter(|adt| !wdt.contains(adt)) {
            problems.push(format!(
                "--adts entry {:02}_{:02} is not in the WDT of the map",
                adt.x, adt.y
            ));
        }
    }
    if let Some(token) = &args.explain {
        match parse_adt_token(token) {
            None => problems.push(format!(
                "--explain entry {token:?} is not AX_AY with two digits each, 00 to 63"
            )),
            Some(adt) => {
                if let Some(wdt) = wdt_adts {
                    if !wdt.contains(&adt) {
                        problems.push(format!(
                            "--explain entry {:02}_{:02} is not in the WDT of the map",
                            adt.x, adt.y
                        ));
                    }
                }
            }
        }
    }
    if curated_errors > 0 {
        problems.push(format!(
            "the curated transport file has {curated_errors} problem(s)"
        ));
    }
    problems
}

/// Names the settings fields that differ between two sets of bake settings.
///
/// # Arguments
///
/// * `old` - The settings of the previous index.
/// * `new` - The settings of this run.
///
/// # Returns
///
/// The index names of the fields that differ, in declaration order.
pub(crate) fn settings_diff(old: &NavSettings, new: &NavSettings) -> Vec<&'static str> {
    let checks: [(&'static str, bool); 18] = [
        ("cellsPerAdt", old.cells_per_adt != new.cells_per_adt),
        (
            "subtilesPerAdt",
            old.subtiles_per_adt != new.subtiles_per_adt,
        ),
        (
            "cellHeightYd",
            old.cell_height_yd.to_bits() != new.cell_height_yd.to_bits(),
        ),
        (
            "agentRadiusCells",
            old.agent_radius_cells != new.agent_radius_cells,
        ),
        (
            "agentHeightCells",
            old.agent_height_cells != new.agent_height_cells,
        ),
        ("climbCells", old.climb_cells != new.climb_cells),
        (
            "maxSlopeDeg",
            old.max_slope_deg.to_bits() != new.max_slope_deg.to_bits(),
        ),
        (
            "steepFromDeg",
            old.steep_from_deg.to_bits() != new.steep_from_deg.to_bits(),
        ),
        (
            "maxEdgeLenCells",
            old.max_edge_len_cells != new.max_edge_len_cells,
        ),
        (
            "maxSimplificationError",
            old.max_simplification_error.to_bits() != new.max_simplification_error.to_bits(),
        ),
        (
            "minRegionAreaCells",
            old.min_region_area_cells != new.min_region_area_cells,
        ),
        (
            "mergeRegionAreaCells",
            old.merge_region_area_cells != new.merge_region_area_cells,
        ),
        (
            "maxVertsPerPoly",
            old.max_verts_per_poly != new.max_verts_per_poly,
        ),
        (
            "detailSampleDistCells",
            old.detail_sample_dist_cells.to_bits() != new.detail_sample_dist_cells.to_bits(),
        ),
        (
            "detailSampleMaxErrorYd",
            old.detail_sample_max_error_yd.to_bits() != new.detail_sample_max_error_yd.to_bits(),
        ),
        (
            "surfaceMinDepthYd",
            old.surface_min_depth_yd.to_bits() != new.surface_min_depth_yd.to_bits(),
        ),
        (
            "deepFromDepthYd",
            old.deep_from_depth_yd.to_bits() != new.deep_from_depth_yd.to_bits(),
        ),
        ("indoorBits", old.indoor_bits != new.indoor_bits),
    ];
    checks
        .into_iter()
        .filter(|(_, differs)| *differs)
        .map(|(name, _)| name)
        .collect()
}

/// Narrows an `f64` of the curated file to the `f32` of the bake.
///
/// # Arguments
///
/// * `value` - The value.
///
/// # Returns
///
/// The nearest `f32`.
#[allow(
    clippy::cast_possible_truncation,
    reason = "the curated coordinates are narrowed once, as the design says"
)]
fn narrow(value: f64) -> f32 {
    value as f32
}

/// Turns the curated elevators of a map into bake links.
///
/// # Arguments
///
/// * `map_id` - The map.
/// * `elevators` - Every elevator of the curated file.
///
/// # Returns
///
/// One link per elevator of the map, sorted by id: end `a` is the bottom, end `b` the top.
pub(crate) fn links_of(map_id: u32, elevators: &[Elevator]) -> Vec<MapLink> {
    let point = |at: [f64; 3]| WorldPoint {
        x: narrow(at[0]),
        y: narrow(at[1]),
        z: narrow(at[2]),
    };
    let mut links: Vec<MapLink> = elevators
        .iter()
        .filter(|elevator| elevator.map_id == map_id)
        .map(|elevator| MapLink {
            link: OffMeshLink {
                link_id: elevator.link_id,
                a: point(elevator.bottom),
                b: point(elevator.top),
                radius_yd: narrow(elevator.radius_yd),
                bidirectional: elevator.bidirectional,
            },
            geometry_hash: elevator_geometry_hash(elevator),
        })
        .collect();
    links.sort_by_key(|link| link.link.link_id);
    links
}

/// Combines the results of the maps of a run: the worst code wins (1 over 3 over 0).
///
/// # Arguments
///
/// * `results` - The result of each map, in ascending map id.
///
/// # Returns
///
/// The outcome when every map finished with no failed ADT.
///
/// # Errors
///
/// Returns the first error of a map that stopped before it published (exit 1 or 2), else
/// [`CliError::NavmeshAdtFailures`] with the failed ADTs of every map (exit 3).
pub(crate) fn combine(
    results: Vec<Result<MapOutcome, CliError>>,
) -> Result<NavmeshOutcome, CliError> {
    let mut maps = Vec::new();
    let mut first_error: Option<CliError> = None;
    for result in results {
        match result {
            Ok(outcome) => maps.push(outcome),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    let failed: u32 = maps.iter().map(|map| map.failed).sum();
    if failed > 0 {
        return Err(CliError::NavmeshAdtFailures { failed });
    }
    Ok(NavmeshOutcome { maps })
}

/// The content of the lock file: who holds it and since when.
///
/// # Arguments
///
/// * `trace_id` - The trace id of the run.
///
/// # Returns
///
/// `{"startedAt":...,"traceId":...}`.
fn lock_content(trace_id: &str) -> String {
    let mut map = serde_json::Map::new();
    map.insert("startedAt".to_owned(), Value::from(now_rfc3339()));
    map.insert("traceId".to_owned(), Value::from(trace_id));
    Value::Object(map).to_string()
}

/// Reads the trace id of the holder of a lock.
///
/// # Arguments
///
/// * `path` - The lock file.
///
/// # Returns
///
/// The `traceId` of the lock content, the whole text when it is not JSON, or `unknown` when the file is gone.
fn holder_trace_id(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let parsed: Option<Value> = serde_json::from_str(&text).ok();
    let from_json = parsed
        .as_ref()
        .and_then(|value| value.get("traceId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    from_json.unwrap_or_else(|| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            "unknown".to_owned()
        } else {
            trimmed.to_owned()
        }
    })
}

/// Takes the lock of the map folder.
///
/// # Arguments
///
/// * `ctx` - The run context.
///
/// # Returns
///
/// The guard, which removes the lock when dropped.
///
/// # Errors
///
/// Returns [`CliError::Navmesh`] naming the holder when the lock exists, and [`CliError::Io`] when the lock cannot be
/// created or removed.
fn take_lock(ctx: &MapContext<'_>) -> Result<LockGuard, CliError> {
    let path = ctx.nav_dir.join(LOCK_NAME);
    if ctx.flags.break_lock {
        match fs::remove_file(&path) {
            Ok(()) => tracing::warn!(event = "navmesh.lock.broken", map_id = ctx.map_id),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(CliError::Io {
                    path: path.display().to_string(),
                    source,
                });
            }
        }
    }
    match acquire_lock(&ctx.nav_dir, &lock_content(&ctx.trace_id), false) {
        Ok(guard) => Ok(guard),
        Err(CliError::Import(_)) => {
            let holder = holder_trace_id(&path);
            tracing::error!(
                event = "navmesh.lock.held",
                map_id = ctx.map_id,
                holder_trace_id = holder.as_str()
            );
            Err(CliError::Navmesh(format!(
                "the navmesh lock of map {} is held by trace {holder}; rerun with --break-lock when that run crashed",
                ctx.map_id
            )))
        }
        Err(other) => Err(other),
    }
}

/// The indexes of the previous run.
struct Previous {
    /// The nav index, `None` when absent or ignored.
    nav: Option<NavIndex>,
    /// The bytes of the current `index.json`, rotated to `index.prev.json` when a new index is published.
    nav_bytes: Option<Vec<u8>>,
    /// The walk index, `None` when absent or invalid.
    walk: Option<WalkIndex>,
}

/// Reads the nav and walk indexes of the previous run.
///
/// # Arguments
///
/// * `ctx` - The run context.
///
/// # Returns
///
/// The previous indexes.
///
/// # Errors
///
/// Returns [`CliError::Navmesh`] when `index.json` is invalid and `--force` is not given, and [`CliError::Io`] when a
/// file cannot be read. An invalid index with `--force` is treated as absent and logged as `navmesh.index.invalid`.
fn read_previous(ctx: &MapContext<'_>) -> Result<Previous, CliError> {
    let nav_bytes = read_optional(&ctx.nav_dir.join(INDEX_NAME))?;
    let nav = match &nav_bytes {
        None => None,
        Some(bytes) => {
            let parsed = NavIndex::parse(bytes);
            let problem = match &parsed {
                Ok(index) if index.map_id != ctx.map_id => {
                    Some("mapId does not match the folder".to_owned())
                }
                Ok(_) => None,
                Err(problems) => Some(format!(
                    "{} problem(s), first at {:?}: {}",
                    problems.len(),
                    problems.first().map(|found| found.path.as_str()),
                    problems.first().map_or("", |found| found.problem)
                )),
            };
            match (problem, parsed) {
                (None, Ok(index)) => Some(index),
                (problem, _) => {
                    let text = problem.unwrap_or_default();
                    tracing::warn!(
                        event = "navmesh.index.invalid",
                        map_id = ctx.map_id,
                        problem = text.as_str(),
                        force = ctx.flags.force
                    );
                    if !ctx.flags.force {
                        return Err(CliError::Navmesh(format!(
                            "the index of map {} is invalid ({text}); rerun with --force to bake from scratch",
                            ctx.map_id
                        )));
                    }
                    None
                }
            }
        }
    };
    // A walk index built from another nav generation (the walk write failed after the nav publish) is stale: its
    // files are ignored, so every ADT of the map re-bakes its walk file.
    let walk = read_optional(&ctx.walk_dir.join(INDEX_NAME))?
        .and_then(|bytes| WalkIndex::parse(&bytes).ok())
        .filter(|walk| {
            nav.as_ref()
                .is_none_or(|index| index.generation == walk.nav_generation)
        });
    Ok(Previous {
        nav,
        nav_bytes,
        walk,
    })
}

/// Picks the ADTs the run considers.
///
/// # Arguments
///
/// * `ctx` - The run context.
///
/// # Returns
///
/// The selected ADTs ascending by `(y, x)`: every ADT of the WDT, or the ones `--adts` names.
///
/// # Errors
///
/// Returns [`CliError::Usage`] listing every `--adts` entry that the WDT does not hold.
fn select_adts(ctx: &MapContext<'_>) -> Result<Vec<AdtCoord>, CliError> {
    let mut wdt = ctx.wdt_adts.clone();
    wdt.sort_by_key(|coord| (coord.y, coord.x));
    wdt.dedup();
    if ctx.flags.adts.is_empty() {
        return Ok(wdt);
    }
    let missing: Vec<String> = ctx
        .flags
        .adts
        .iter()
        .filter(|adt| !wdt.contains(adt))
        .map(|adt| {
            format!(
                "--adts entry {:02}_{:02} is not in the WDT of map {}",
                adt.x, adt.y, ctx.map_id
            )
        })
        .collect();
    if !missing.is_empty() {
        return Err(CliError::Usage(missing.join("; ")));
    }
    Ok(wdt
        .into_iter()
        .filter(|coord| ctx.flags.adts.contains(coord))
        .collect())
}

/// Runs the bake jobs in the thread pool while the calling thread logs the progress and samples the process memory.
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `entries` - The planned ADTs that bake.
/// * `peak_rss` - Receives the highest memory sample.
///
/// # Returns
///
/// One result per entry, in the order of `entries`.
///
/// # Errors
///
/// Returns [`CliError::Navmesh`] when the pool cannot be built or a job panicked.
fn run_jobs(
    ctx: &MapContext<'_>,
    entries: &[&PlanEntry],
    peak_rss: &mut Option<u64>,
) -> Result<Vec<JobResult>, CliError> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(ctx.threads.max(1))
        .thread_name(|index| format!("navmesh-bake-{index}"))
        .build()
        .map_err(|error| CliError::Navmesh(format!("thread pool failed: {error}")))?;
    let done = AtomicUsize::new(0);
    let total = entries.len();
    let outcome = thread::scope(|scope| {
        let worker = scope.spawn(|| {
            pool.install(|| {
                entries
                    .par_iter()
                    .map(|entry| {
                        let result = run_job(ctx, entry);
                        done.fetch_add(1, Ordering::Relaxed);
                        result
                    })
                    .collect::<Vec<JobResult>>()
            })
        });
        let mut last_tick = Instant::now();
        while !worker.is_finished() {
            thread::sleep(COORDINATOR_POLL);
            if last_tick.elapsed() >= PROGRESS_EVERY {
                last_tick = Instant::now();
                let finished = done.load(Ordering::Relaxed);
                tracing::info!(
                    event = "navmesh.progress",
                    done = u64::try_from(finished).unwrap_or(u64::MAX),
                    total = u64::try_from(total).unwrap_or(u64::MAX)
                );
                *peak_rss = (*peak_rss).max(peak_rss_bytes());
            }
        }
        worker.join()
    });
    *peak_rss = (*peak_rss).max(peak_rss_bytes());
    outcome.map_err(|_| CliError::Navmesh("a bake job panicked".to_owned()))
}

/// Logs the result of one job.
///
/// # Arguments
///
/// * `map_id` - The map.
/// * `result` - The finished job.
fn log_job(map_id: u32, result: &JobResult) {
    let (ax, ay) = (result.plan.coord.x, result.plan.coord.y);
    let duration_ms = result.report.gather_ms + result.report.bake_ms;
    match &result.outcome {
        JobOutcome::Baked(output) => tracing::info!(
            event = "navmesh.adt.baked",
            map_id,
            ax,
            ay,
            polys = output.polys,
            bytes = output.bytes,
            walk_bytes = result.report.walk_bytes,
            duration_ms
        ),
        JobOutcome::Empty => {
            tracing::info!(event = "navmesh.adt.empty", map_id, ax, ay, duration_ms);
        }
        JobOutcome::Failed(failure) => tracing::warn!(
            event = "navmesh.adt.failed",
            map_id,
            ax,
            ay,
            kind = failure.kind.as_str(),
            sc = failure.sc.map_or(-1, i32::from),
            sr = failure.sr.map_or(-1, i32::from),
            err = failure.detail.as_str()
        ),
    }
    if let Some(files) = result.dump_files {
        tracing::debug!(event = "navmesh.dump.written", map_id, ax, ay, files);
    }
}

/// Logs the findings of the verify pass.
///
/// # Arguments
///
/// * `map_id` - The map.
/// * `outcome` - The verdict on one ADT.
fn log_verify(map_id: u32, outcome: &VerifyOutcome) {
    for event in &outcome.events {
        match event {
            VerifyEvent::LinkUnattached { link_id, end } => tracing::warn!(
                event = "navmesh.link.unattached",
                map_id,
                link_id = *link_id,
                end = *end
            ),
            VerifyEvent::BorderUnlinked { sc, sr, edges } => tracing::warn!(
                event = "navmesh.border.unlinked",
                map_id,
                sc = *sc,
                sr = *sr,
                edges = *edges
            ),
        }
    }
}

/// Reads the manifests of the previous run for the ADTs about to bake.
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `entries` - The planned ADTs that bake.
///
/// # Returns
///
/// The manifest of each ADT that has a readable one, by `(ax, ay)`.
fn previous_manifests(
    ctx: &MapContext<'_>,
    entries: &[&PlanEntry],
) -> BTreeMap<(u8, u8), Manifest> {
    let mut found = BTreeMap::new();
    for entry in entries {
        let path = manifest_path(&ctx.nav_dir, entry.coord);
        let parsed = fs::read(&path)
            .ok()
            .and_then(|bytes| parse_manifest(&bytes).ok());
        if let Some(manifest) = parsed {
            found.insert((entry.coord.x, entry.coord.y), manifest);
        }
    }
    found
}

/// The path of the manifest of an ADT.
///
/// # Arguments
///
/// * `nav_dir` - The map folder.
/// * `coord` - The ADT.
///
/// # Returns
///
/// `inputs/{ax}_{ay}.json` with two digits each.
fn manifest_path(nav_dir: &Path, coord: AdtCoord) -> PathBuf {
    nav_dir
        .join("inputs")
        .join(format!("{:02}_{:02}.json", coord.x, coord.y))
}

/// The state of a run between the jobs and the publish step.
struct Tally {
    /// What each planned ADT ended with.
    results: BTreeMap<AdtKey, AdtResult>,
    /// The numbers of each job, by ADT.
    reports: BTreeMap<AdtKey, AdtReport>,
    /// The walk files written, by ADT.
    walk: BTreeMap<AdtKey, WalkCellFile>,
}

/// Folds the finished jobs and the skipped plan entries into a [`Tally`].
///
/// # Arguments
///
/// * `plan` - The whole plan.
/// * `jobs` - The finished jobs.
///
/// # Returns
///
/// The tally.
fn tally_of(plan: &[PlanEntry], jobs: Vec<JobResult>) -> Tally {
    let mut results = BTreeMap::new();
    let mut reports = BTreeMap::new();
    let mut walk = BTreeMap::new();
    for entry in plan.iter().filter(|entry| !entry.reason.bakes()) {
        results.insert(key_of(entry.coord), AdtResult::Skipped);
    }
    for job in jobs {
        let key = key_of(job.plan.coord);
        let hash = job.plan.manifest.input_hash;
        let result = match job.outcome {
            JobOutcome::Baked(output) => AdtResult::Baked { hash, output },
            JobOutcome::Empty => AdtResult::Empty { hash },
            JobOutcome::Failed(failure) => AdtResult::Failed(failure),
        };
        results.insert(key, result);
        reports.insert(key, job.report);
        if let Some(file) = job.walk {
            walk.insert(key, file);
        }
    }
    Tally {
        results,
        reports,
        walk,
    }
}

/// Estimated peak bytes of the islands labelling: 8 bytes per polygon plus nine resident ADTs.
///
/// # Arguments
///
/// * `polys` - Polygons of the map.
/// * `largest_file` - Bytes of the largest `WNAV` file.
///
/// # Returns
///
/// The estimate.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "single ADT byte count fits cleanly in f64 and product is non-negative"
)]
fn islands_peak_estimate(polys: u64, largest_file: u64) -> u64 {
    let raw = (largest_file as f64) * RESIDENT_BYTES_PER_FILE_BYTE;
    let resident = if raw.is_finite() && raw > 0.0 {
        raw.ceil() as u64
    } else {
        0
    };
    polys
        .saturating_mul(8)
        .saturating_add(resident.saturating_mul(9))
}

/// Bakes one map: steps 1, 2 and 4 to 9 of the stage, over the inputs of the context.
///
/// # Arguments
///
/// * `ctx` - The run context.
///
/// # Returns
///
/// The counts of the run and the generation of the index. A run with failed ADTs still returns `Ok`: the failures are
/// in the index and the report, and [`combine`] turns them into exit code 3.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for an `--adts` entry outside the WDT, and [`CliError::Navmesh`] or [`CliError::Io`]
/// for a failure before the index is published: a held lock, an invalid index, a plan or islands error, a failed
/// write. A failure after the publish is logged as `navmesh.post_publish_error` and does not change the result.
pub(crate) fn bake_map(ctx: &MapContext<'_>) -> Result<MapOutcome, CliError> {
    let started = Instant::now();
    let result = bake_map_inner(ctx, started);
    let exit_code = match &result {
        Ok(outcome) if outcome.failed > 0 => 3,
        Ok(_) => 0,
        Err(CliError::Usage(_) | CliError::MissingEnv(_)) => 2,
        Err(_) => 1,
    };
    tracing::info!(
        event = "navmesh.run.end",
        map_id = ctx.map_id,
        duration_ms = elapsed_ms(started),
        exit_code
    );
    result
}

/// Everything a run keeps between the jobs and the end of the publish.
struct RunState<'a> {
    /// The indexes of the previous run.
    previous: Previous,
    /// The plan.
    plan: Vec<PlanEntry>,
    /// What the jobs produced.
    tally: Tally,
    /// The manifests of the previous run for the ADTs that baked.
    old_manifests: BTreeMap<(u8, u8), Manifest>,
    /// When the run began.
    started: Instant,
    /// The start of the run, RFC 3339.
    started_at: String,
    /// The highest memory sample so far.
    peak_rss: Option<u64>,
    /// The run context.
    ctx: &'a MapContext<'a>,
}

/// What the publish step produced.
struct Published {
    /// The new nav index.
    index: NavIndex,
    /// The new walk index, `None` for a map with no walk overlay.
    walk_index: Option<WalkIndex>,
    /// The islands pass.
    islands: IslandsReport,
    /// The `WHPA` v1 pass.
    whpa: WhpaReport,
    /// The counts of the run.
    outcome: MapOutcome,
}

/// Logs the warnings of the start of a run: listing misses and a map with no walk overlay.
///
/// # Arguments
///
/// * `ctx` - The run context.
fn log_start_warnings(ctx: &MapContext<'_>) {
    if ctx.listing_misses > 0 {
        tracing::warn!(
            event = "navmesh.listing_misses",
            map_id = ctx.map_id,
            listing_misses = ctx.listing_misses
        );
    }
    if ctx.placement.is_none() {
        tracing::info!(
            event = "navmesh.walk.skipped",
            map_id = ctx.map_id,
            reason = "no_world_placement"
        );
    }
}

/// Prints the plan of a `--dry-run` and counts it.
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `plan` - The plan.
///
/// # Returns
///
/// The counts: the ADTs that would bake and the ones that would skip; no generation.
///
/// # Errors
///
/// Returns [`CliError::Io`] when stdout cannot be written.
fn print_dry_run(ctx: &MapContext<'_>, plan: &[PlanEntry]) -> Result<MapOutcome, CliError> {
    let bytes = dry_run_json(ctx, plan);
    (ctx.dry_run_out)(&bytes).map_err(|source| CliError::Io {
        path: "stdout".to_owned(),
        source,
    })?;
    let planned = plan.iter().filter(|entry| entry.reason.bakes()).count();
    let planned_count = u32::try_from(planned).unwrap_or(u32::MAX);
    let skipped = u32::try_from(plan.len() - planned).unwrap_or(u32::MAX);
    Ok(MapOutcome {
        map_id: ctx.map_id,
        generation: None,
        baked: planned_count,
        skipped,
        empty: 0,
        failed: 0,
        pending: 0,
    })
}

/// The body of [`bake_map`].
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `started` - When the run began.
///
/// # Returns
///
/// See [`bake_map`].
///
/// # Errors
///
/// See [`bake_map`].
fn bake_map_inner(ctx: &MapContext<'_>, started: Instant) -> Result<MapOutcome, CliError> {
    if let Some(coord) = ctx.flags.explain {
        return explain::run_explain(ctx, coord);
    }
    let started_at = now_rfc3339();
    let selected = select_adts(ctx)?;
    let settings_hash = ctx.nav.settings_hash();
    tracing::info!(
        event = "navmesh.run.start",
        map_id = ctx.map_id,
        adts_selected = u64::try_from(selected.len()).unwrap_or(u64::MAX),
        threads = u64::try_from(ctx.threads).unwrap_or(u64::MAX),
        settings_hash = format!("{settings_hash:016x}").as_str(),
        force = ctx.flags.force,
        subtiles_per_adt = ctx.nav.subtiles_per_adt
    );
    let _lock = if ctx.flags.dry_run {
        None
    } else {
        Some(take_lock(ctx)?)
    };
    let previous = read_previous(ctx)?;
    log_start_warnings(ctx);
    let plan = plan_adts(
        ctx,
        &selected,
        previous.nav.as_ref(),
        previous.walk.as_ref(),
    )?;
    for entry in plan.iter().filter(|entry| !entry.reason.bakes()) {
        tracing::debug!(
            event = "navmesh.adt.skip",
            map_id = ctx.map_id,
            ax = entry.coord.x,
            ay = entry.coord.y
        );
    }
    if ctx.flags.dry_run {
        return print_dry_run(ctx, &plan);
    }
    let to_bake: Vec<&PlanEntry> = plan.iter().filter(|entry| entry.reason.bakes()).collect();
    let old_manifests = previous_manifests(ctx, &to_bake);
    let mut peak_rss = peak_rss_bytes();
    let jobs = run_jobs(ctx, &to_bake, &mut peak_rss)?;
    for job in &jobs {
        log_job(ctx.map_id, job);
    }
    let tally = tally_of(&plan, jobs);
    let mut state = RunState {
        previous,
        plan,
        tally,
        old_manifests,
        started,
        started_at,
        peak_rss,
        ctx,
    };
    let entries = verify_stage(&mut state)?;
    let published = publish_stage(&state, entries)?;
    // Everything after the publish: an error is logged and the exit code stays.
    if let Err(error) = finish_stage(&state, &published) {
        tracing::warn!(
            event = "navmesh.post_publish_error",
            map_id = ctx.map_id,
            err = %error
        );
    }
    Ok(published.outcome)
}

/// Folds the verdict of one ADT into the report numbers of the run and logs it.
///
/// # Arguments
///
/// * `map_id` - The map.
/// * `tally` - The tally; a failing ADT becomes a failed result.
/// * `verdict` - The verdict.
///
/// # Returns
///
/// True when the ADT failed.
fn apply_verdict(map_id: u32, tally: &mut Tally, verdict: &VerifyOutcome) -> bool {
    log_verify(map_id, verdict);
    if let Some(report) = tally.reports.get_mut(&verdict.adt) {
        for subtile in &mut report.subtiles {
            if let Some((matched, unlinked)) = verdict.borders.get(&(subtile.sc, subtile.sr)) {
                subtile.border_edges = *matched;
                subtile.border_unlinked = *unlinked;
            }
        }
        for link in &mut report.links {
            link.attached = verdict
                .link_ends
                .iter()
                .find(|(id, _)| *id == link.link_id)
                .map(|(_, ends)| *ends);
        }
    }
    let Some(failure) = &verdict.failure else {
        return false;
    };
    tracing::warn!(
        event = "navmesh.adt.failed",
        map_id,
        ax = verdict.adt.ax,
        ay = verdict.adt.ay,
        kind = failure.kind.as_str(),
        sc = failure.sc.map_or(-1, i32::from),
        sr = failure.sr.map_or(-1, i32::from),
        err = failure.detail.as_str()
    );
    tally
        .results
        .insert(verdict.adt, AdtResult::Failed(failure.clone()));
    true
}

/// The verify pass: reads back every ADT baked in this run through a world of itself and its baked neighbours.
///
/// # Arguments
///
/// * `state` - The run state; a failing ADT becomes a failed result of its tally.
///
/// # Returns
///
/// The entries of the new index, with the failed ADTs as failed entries.
///
/// # Errors
///
/// Returns [`CliError::Navmesh`] when the thread pool cannot be built.
fn verify_stage(state: &mut RunState<'_>) -> Result<Vec<AdtEntry>, CliError> {
    let ctx = state.ctx;
    let started = Instant::now();
    let mut entries = build_entries(
        ctx,
        state.previous.nav.as_ref(),
        state.previous.walk.as_ref(),
        &state.tally.results,
    );
    let current = current_of(&entries);
    let to_verify: Vec<AdtKey> = state
        .tally
        .results
        .iter()
        .filter(|(key, result)| {
            matches!(result, AdtResult::Baked { .. }) && current.contains_key(*key)
        })
        .map(|(key, _)| *key)
        .collect();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(ctx.threads.max(1))
        .build()
        .map_err(|error| CliError::Navmesh(format!("thread pool failed: {error}")))?;
    let verdicts: Vec<VerifyOutcome> = pool.install(|| {
        to_verify
            .par_iter()
            .map(|key| verify_adt(ctx, *key, &current))
            .collect()
    });
    let mut failed = 0u32;
    for verdict in &verdicts {
        if apply_verdict(ctx.map_id, &mut state.tally, verdict) {
            failed += 1;
        }
    }
    tracing::info!(
        event = "navmesh.verify.end",
        map_id = ctx.map_id,
        checked = u64::try_from(verdicts.len()).unwrap_or(u64::MAX),
        failed,
        duration_ms = elapsed_ms(started)
    );
    if failed > 0 {
        entries = build_entries(
            ctx,
            state.previous.nav.as_ref(),
            state.previous.walk.as_ref(),
            &state.tally.results,
        );
    }
    Ok(entries)
}

/// Labels the islands of the baked ADTs and writes the `WISL` file.
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `entries` - The entries of the new index.
///
/// # Returns
///
/// The file and the numbers of the pass.
///
/// # Errors
///
/// Returns the errors of the labelling and of the write.
fn island_stage(
    ctx: &MapContext<'_>,
    entries: &[AdtEntry],
) -> Result<(publish::IslandsOutput, IslandsReport), CliError> {
    let current = current_of(entries);
    let started = Instant::now();
    let islands = label(ctx, &current)?;
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let polys: u64 = current
        .values()
        .flat_map(|adt| adt.subtiles.iter())
        .map(|subtile| u64::from(subtile.polys))
        .sum();
    let largest = entries
        .iter()
        .filter_map(|entry| match &entry.status {
            AdtStatus::Baked(baked) => Some(baked.bytes),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let peak_bytes = islands_peak_estimate(polys, largest);
    tracing::info!(
        event = "navmesh.islands.end",
        map_id = ctx.map_id,
        islands = islands.reference.count,
        peak_bytes,
        duration_ms = ms
    );
    let report = IslandsReport {
        count: islands.reference.count,
        ms,
        peak_bytes,
        wisl_bytes: islands.reference.bytes,
    };
    write_islands(&ctx.nav_dir, &islands)?;
    Ok((islands, report))
}

/// Builds the `WHPA` v1 hierarchical graph for the baked ADTs and writes the `WHPA` file.
///
/// # Arguments
///
/// * `ctx` - The run context.
/// * `entries` - The entries of the new index.
/// * `links` - The curated links of the new index.
/// * `islands` - The labelled islands table of the new index.
///
/// # Returns
///
/// The encoded file and the numbers of the pass.
///
/// # Errors
///
/// Returns the errors of the graph build and of the write.
fn whpa_stage(
    ctx: &MapContext<'_>,
    entries: &[AdtEntry],
    links: &[navmesh::index::IndexLink],
    islands: &navmesh::IslandTable,
) -> Result<(publish::WhpaOutput, WhpaReport), CliError> {
    let current = current_of(entries);
    let started = Instant::now();
    let whpa = build_whpa_file(ctx, &current, links, islands)?;
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    tracing::info!(
        event = "navmesh.whpa.end",
        map_id = ctx.map_id,
        portals = whpa.reference.portals,
        edges = whpa.reference.edges,
        bytes = whpa.reference.bytes,
        duration_ms = ms
    );
    let report = WhpaReport {
        portals: whpa.reference.portals,
        edges: whpa.reference.edges,
        ms,
        whpa_bytes: whpa.reference.bytes,
    };
    write_whpa(&ctx.nav_dir, &whpa)?;
    Ok((whpa, report))
}

/// Writes the manifests of the ADTs baked or found empty in this run.
///
/// # Arguments
///
/// * `state` - The run state.
///
/// # Errors
///
/// Returns [`CliError::Io`] when a write fails.
fn write_manifests(state: &RunState<'_>) -> Result<(), CliError> {
    for (key, result) in &state.tally.results {
        let wrote = matches!(result, AdtResult::Baked { .. } | AdtResult::Empty { .. });
        let plan_entry = state.plan.iter().find(|entry| key_of(entry.coord) == *key);
        if let (true, Some(entry)) = (wrote, plan_entry) {
            write_atomic(
                &manifest_path(&state.ctx.nav_dir, entry.coord),
                &manifest_json(&entry.manifest),
            )?;
        }
    }
    Ok(())
}

/// Builds the index of the run, writes the islands file and the manifests and publishes the nav index, unless nothing
/// changed.
///
/// # Arguments
///
/// * `state` - The run state.
/// * `entries` - The entries of the new index from the verify pass.
///
/// # Returns
///
/// The new indexes and the counts.
///
/// # Errors
///
/// Returns the errors of the labelling and of the writes; the run stops before the nav index is published.
fn publish_stage(state: &RunState<'_>, mut entries: Vec<AdtEntry>) -> Result<Published, CliError> {
    let ctx = state.ctx;
    let links = build_links(&ctx.links, &mut entries);
    let (islands, islands_report) = island_stage(ctx, &entries)?;
    let (whpa, whpa_report) = whpa_stage(ctx, &entries, &links, &islands.table)?;
    write_manifests(state)?;
    let index = build_nav_index(
        ctx,
        entries,
        links,
        islands.reference.clone(),
        Some(whpa.reference.clone()),
    );
    let walk_index = build_walk_index(ctx, &index, state.previous.walk.as_ref(), &state.tally.walk);
    let is_unchanged = state.previous.nav.as_ref().is_some_and(|old| {
        old.generation == index.generation
            && old.adts == index.adts
            && old.links == index.links
            && old.islands == index.islands
            && old.whpa == index.whpa
    });
    let count = |wanted: fn(&AdtStatus) -> bool| {
        u32::try_from(
            index
                .adts
                .iter()
                .filter(|entry| wanted(&entry.status))
                .count(),
        )
        .unwrap_or(u32::MAX)
    };
    let results = &state.tally.results;
    let outcome = MapOutcome {
        map_id: ctx.map_id,
        generation: Some(index.generation.to_hex()),
        baked: count_results(results, |result| matches!(result, AdtResult::Baked { .. })),
        skipped: count_results(results, |result| matches!(result, AdtResult::Skipped)),
        empty: count_results(results, |result| matches!(result, AdtResult::Empty { .. })),
        failed: count(|status| matches!(status, AdtStatus::Failed(_))),
        pending: count(|status| matches!(status, AdtStatus::Pending)),
    };
    if is_unchanged {
        tracing::info!(event = "navmesh.index.unchanged", map_id = ctx.map_id);
    } else {
        write_nav_index(
            &ctx.nav_dir,
            state.previous.nav_bytes.as_deref(),
            &index.to_json_bytes(),
        )?;
        tracing::info!(
            event = "navmesh.index.published",
            map_id = ctx.map_id,
            generation = index.generation.to_hex().as_str(),
            baked = outcome.baked,
            empty = outcome.empty,
            failed = outcome.failed,
            pending = outcome.pending
        );
    }
    Ok(Published {
        index,
        walk_index,
        islands: islands_report,
        whpa: whpa_report,
        outcome,
    })
}

/// Builds the run-level values of the report.
///
/// # Arguments
///
/// * `state` - The run state.
/// * `published` - The published indexes.
///
/// # Returns
///
/// The values.
fn run_info(state: &RunState<'_>, published: &Published) -> RunInfo {
    let ctx = state.ctx;
    RunInfo {
        trace_id: ctx.trace_id.clone(),
        generation: published.index.generation.to_hex(),
        started_at: state.started_at.clone(),
        wall_ms: u64::try_from(state.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        threads: ctx.threads,
        memory_budget_mib: ctx.memory_budget_mib,
        peak_rss_bytes: state.peak_rss.max(peak_rss_bytes()),
        settings_hash: ctx.nav.settings_hash(),
        settings_changed: state
            .previous
            .nav
            .as_ref()
            .map(|old| settings_diff(&old.settings, &ctx.nav))
            .unwrap_or_default(),
        force: ctx.flags.force,
        adts: ctx
            .flags
            .adts
            .iter()
            .map(|adt| format!("{:02}_{:02}", adt.x, adt.y))
            .collect(),
        subtiles_per_adt: ctx.nav.subtiles_per_adt,
        listing_misses: ctx.listing_misses,
        cache: (ctx.cache_stats)(),
        islands: published.islands,
        whpa: published.whpa,
        cell_height_yd: ctx.nav.cell_height_yd,
        column_margin_yd: (f32::from(ctx.nav.climb_cells)
            + f32::from(ctx.nav.agent_height_cells)
            + 1.0)
            * ctx.nav.cell_height_yd,
    }
}

/// The steps after the nav index: the walk index, the collection of unnamed files and the report.
///
/// # Arguments
///
/// * `state` - The run state.
/// * `published` - The published indexes.
///
/// # Errors
///
/// Returns the first I/O error; the caller logs it and keeps the exit code.
fn finish_stage(state: &RunState<'_>, published: &Published) -> Result<(), CliError> {
    let ctx = state.ctx;
    if let Some(walk) = &published.walk_index {
        let walk_bytes = walk.to_json_bytes();
        let walk_path = ctx.walk_dir.join(INDEX_NAME);
        let current = read_optional(&walk_path)?;
        if current.as_deref() != Some(walk_bytes.as_slice()) {
            write_atomic(&walk_path, &walk_bytes)?;
            tracing::info!(
                event = "navmesh.walk.published",
                map_id = ctx.map_id,
                cells = u64::try_from(walk.cells.len()).unwrap_or(u64::MAX)
            );
        }
    }
    let removed = collect(ctx, &published.index, published.walk_index.as_ref())?;
    tracing::info!(event = "navmesh.collect.end", map_id = ctx.map_id, removed);
    let rows = report_rows(
        &published.index,
        &state.tally,
        &state.plan,
        &state.old_manifests,
    );
    let info = run_info(state, published);
    write_atomic(&ctx.nav_dir.join(REPORT_NAME), &report_json(&info, &rows))
}

/// Counts the results that match a predicate.
///
/// # Arguments
///
/// * `results` - The results.
/// * `wanted` - The predicate.
///
/// # Returns
///
/// The count.
fn count_results(results: &BTreeMap<AdtKey, AdtResult>, wanted: fn(&AdtResult) -> bool) -> u32 {
    u32::try_from(results.values().filter(|result| wanted(result)).count()).unwrap_or(u32::MAX)
}

/// Builds the per-ADT rows of the report.
///
/// # Arguments
///
/// * `index` - The new index.
/// * `tally` - What the jobs produced.
/// * `plan` - The plan.
/// * `old_manifests` - The manifests of the previous run, for the diff of the inputs.
///
/// # Returns
///
/// One row per ADT of the index.
fn report_rows(
    index: &NavIndex,
    tally: &Tally,
    plan: &[PlanEntry],
    old_manifests: &BTreeMap<(u8, u8), Manifest>,
) -> Vec<AdtRow> {
    index
        .adts
        .iter()
        .map(|entry| {
            let key = AdtKey {
                ax: entry.ax,
                ay: entry.ay,
            };
            let planned = plan.iter().find(|candidate| key_of(candidate.coord) == key);
            let ran = tally.reports.contains_key(&key);
            let status = match (&entry.status, tally.results.get(&key)) {
                (AdtStatus::Pending, _) => "pending",
                (AdtStatus::Failed(_), _) => "failed",
                (AdtStatus::Empty, Some(AdtResult::Empty { .. })) => "empty",
                (AdtStatus::Baked(_), Some(AdtResult::Baked { .. })) => "baked",
                _ => "skipped",
            };
            let changed_inputs: Option<ManifestDiff> = planned.and_then(|planned| {
                old_manifests
                    .get(&(entry.ax, entry.ay))
                    .map(|old| diff_manifests(old, &planned.manifest))
            });
            AdtRow {
                ax: entry.ax,
                ay: entry.ay,
                status,
                input_hash: planned.map(|planned| planned.manifest.input_hash),
                changed_inputs,
                error: match &entry.status {
                    AdtStatus::Failed(failure) => Some(failure.clone()),
                    _ => None,
                },
                report: if ran {
                    tally.reports.get(&key).cloned().unwrap_or_default()
                } else {
                    AdtReport::default()
                },
            }
        })
        .collect()
}

/// Builds the placement index of a map after the models were read in parallel.
///
/// The index build reads each model on first use in one serial loop, so the models are read first inside the pool of
/// the run; the build then finds them in the model cache.
///
/// # Arguments
///
/// * `pool` - The thread pool of the run.
/// * `inputs` - The parsed files.
/// * `tiles` - The object tiles of the map.
/// * `map_id` - The map.
///
/// # Returns
///
/// The index and the counters of the build.
///
/// # Errors
///
/// Returns [`CliError::Navmesh`] when the placement index cannot be built.
pub(crate) fn build_map_index(
    pool: &rayon::ThreadPool,
    inputs: &dyn CollisionInputs,
    tiles: Vec<ObjectTile>,
    map_id: u32,
) -> Result<(PlacementIndex, PlacementReport), CliError> {
    prefetch_models(pool, inputs, &tiles);
    build_placement_index(map_id, tiles, inputs, &CollisionLimits::default())
        .map_err(|error| CliError::Navmesh(format!("the placement index failed: {error}")))
}

/// Selects the maps of the run, ascending by id.
///
/// # Arguments
///
/// * `scope` - `--map-id` and `--all`.
///
/// # Returns
///
/// The map ids.
///
/// # Errors
///
/// Returns [`CliError::Usage`] when neither or both of `--map-id` and `--all` are given.
fn select_maps(scope: &MapScope) -> Result<Vec<u32>, CliError> {
    let mut ids: Vec<u32> = match (scope.map_id, scope.all) {
        (Some(map_id), false) => vec![map_id],
        (None, true) => LAYOUT.iter().map(|placement| placement.map_id).collect(),
        (None, false) => return Err(CliError::Usage("pass --map-id <ID> or --all".to_owned())),
        (Some(_), true) => {
            return Err(CliError::Usage(
                "--map-id and --all cannot be combined".to_owned(),
            ));
        }
    };
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// Reads and checks the curated file.
///
/// # Arguments
///
/// * `settings` - The environment settings.
///
/// # Returns
///
/// The elevators of the file, or the number of problems the file has.
///
/// # Errors
///
/// Returns [`CliError::MissingEnv`] without `ROUTE_CURATED_FILE`.
fn read_curated(settings: &Settings) -> Result<Result<Vec<Elevator>, usize>, CliError> {
    let path = settings
        .route_curated_file
        .as_deref()
        .ok_or(CliError::MissingEnv("ROUTE_CURATED_FILE"))?;
    let Ok(bytes) = fs::read(path) else {
        tracing::error!(
            event = "navmesh.curated_invalid",
            count = 1u64,
            pointers = ""
        );
        return Ok(Err(1));
    };
    match curated::parse(&bytes) {
        Ok(file) => Ok(Ok(file.elevators)),
        Err(errors) => {
            let count = u64::try_from(errors.errors.len()).unwrap_or(u64::MAX);
            let pointers: Vec<&str> = errors
                .errors
                .iter()
                .take(MAX_LOGGED_POINTERS)
                .map(|error| error.pointer.as_str())
                .collect();
            tracing::error!(
                event = "navmesh.curated_invalid",
                count,
                pointers = pointers.join(" ")
            );
            Ok(Err(errors.errors.len().max(1)))
        }
    }
}

/// Reads the `LiquidType` table and builds the gather settings.
///
/// # Arguments
///
/// * `settings` - The environment settings.
///
/// # Returns
///
/// The settings of the gather.
///
/// # Errors
///
/// Returns the install and table errors, and [`CliError::Navmesh`] when the hazard sets disagree with the table; each
/// disagreement is logged as `collision.hazard_sets.mismatch`.
fn read_gather_settings(settings: &Settings) -> Result<GatherSettings, CliError> {
    let (mut storage, _) = open_install(&settings.wow_root, &settings.wow_product)?;
    let bytes = storage.read_fdid(LIQUID_TYPE.file_data_id)?;
    let decoded = decode_liquid_types(&bytes)
        .map_err(|errors| CliError::Read(WowReadError::Table(errors)))?;
    let facts = liquid_type_facts(&decoded.rows)?;
    GatherSettings::new(CollisionLimits::default(), &facts).map_err(|mismatches| {
        for mismatch in &mismatches {
            tracing::error!(
                event = "collision.hazard_sets.mismatch",
                set = ?mismatch.set,
                id = mismatch.id,
                problem = ?mismatch.problem
            );
        }
        CliError::Navmesh(format!(
            "{} hazard-set mismatch(es) against the LiquidType table",
            mismatches.len()
        ))
    })
}

/// Writes bytes to stdout and flushes.
///
/// # Arguments
///
/// * `bytes` - The bytes.
///
/// # Errors
///
/// Returns the I/O error of the write.
fn write_stdout(bytes: &[u8]) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(bytes)?;
    stdout.flush()
}

/// Bakes one map from the install: steps 1 to 3 of the stage, then [`bake_map`].
///
/// # Arguments
///
/// * `settings` - The environment settings.
/// * `args` - The command line.
/// * `map_id` - The map.
/// * `adts` - The parsed `--adts` selection.
/// * `explain` - The parsed `--explain` ADT, when explaining instead of baking.
/// * `elevators` - Every elevator of the curated file.
///
/// # Returns
///
/// The outcome of the map.
///
/// # Errors
///
/// See [`run`].
fn run_map(
    settings: &Settings,
    args: &NavmeshArgs,
    map_id: u32,
    adts: &[AdtCoord],
    explain: Option<AdtCoord>,
    elevators: &[Elevator],
) -> Result<MapOutcome, CliError> {
    let placement = placement_of(map_id, LAYOUT).map_err(|_| {
        CliError::Usage(format!(
            "map {map_id} has no entry in the world layout, so its WDT cannot be found"
        ))
    })?;
    let nav = NavSettings::product(args.subtiles_per_adt)
        .map_err(|error| CliError::Usage(error.to_string()))?;
    let cpus = thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let threads = bake_threads(
        cpus,
        args.threads.or(settings.nav_bake_threads),
        settings.nav_bake_memory_mb,
        settings.collision_model_cache_mib,
    );
    let name = placement.internal_name;
    let map_listfile = load_listfile(settings, name)?;
    let wdt_path = format!("world/maps/{name}/{name}.wdt");
    let wdt_fdid = resolve_wdt(&placement, &map_listfile, &wdt_path)?;
    let model_listfile = std::sync::Arc::new(load_model_listfile(settings)?);
    let gather = read_gather_settings(settings)?;
    let cache = CollisionCacheSettings::from_settings(settings, threads);
    let inputs = CascCollisionInputs::open(
        &settings.wow_root,
        &settings.wow_product,
        model_listfile,
        map_id,
        wdt_fdid,
        cache,
    )?;
    let wdt_adts = inputs.adts();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|index| format!("navmesh-bake-{index}"))
        .build()
        .map_err(|error| CliError::Navmesh(format!("thread pool failed: {error}")))?;
    let tiles = pool
        .install(|| inputs.object_tiles(None))
        .map_err(|error| CliError::Navmesh(error.to_string()))?;
    let (index, report) = build_map_index(&pool, &inputs, tiles, map_id)?;
    drop(pool);
    let stats = || inputs.cache_stats();
    let ctx = MapContext {
        map_id,
        inputs: &inputs,
        index: &index,
        gather: &gather,
        listing_misses: report.listing_misses,
        wdt_adts,
        links: links_of(map_id, elevators),
        placement: Some(placement),
        nav_dir: settings
            .tiles_dir
            .join("nav")
            .join("v1")
            .join(map_id.to_string()),
        walk_dir: settings
            .tiles_dir
            .join("walk")
            .join("v1")
            .join(map_id.to_string()),
        nav,
        flags: RunFlags {
            force: args.force,
            dry_run: args.dry_run,
            break_lock: args.break_lock,
            adts: adts.to_vec(),
            explain,
            debug_dump: args.debug_dump.clone(),
        },
        trace_id: current_trace_id().unwrap_or_else(|| "unknown".to_owned()),
        threads,
        memory_budget_mib: settings.nav_bake_memory_mb,
        cache_stats: &stats,
        dry_run_out: &write_stdout,
    };
    bake_map(&ctx)
}

/// Runs the navmesh stage for each selected map, in ascending map id, each under its own lock.
///
/// # Arguments
///
/// * `settings` - The environment settings; `ROUTE_CURATED_FILE` is required.
/// * `args` - The command line.
///
/// # Returns
///
/// The outcome of every map.
///
/// # Errors
///
/// Returns [`CliError::MissingEnv`] without `ROUTE_CURATED_FILE` and [`CliError::Usage`] listing every problem of the
/// arguments and the curated file (exit 2); [`CliError::Navmesh`] for a failure before the publish of a map (exit 1:
/// lock held, gather setup, hazard verification, I/O); [`CliError::NavmeshAdtFailures`] when the maps published but
/// ADTs failed (exit 3). With several maps the worst code wins (1 over 3 over 0) and a map that fails with 1 does not
/// stop the next map.
pub fn run(settings: &Settings, args: &NavmeshArgs) -> Result<NavmeshOutcome, CliError> {
    let curated_result = read_curated(settings);
    let curated_errors = match &curated_result {
        Ok(Err(count)) => *count,
        _ => 0,
    };
    let problems = usage_problems(args, None, curated_errors);
    if !problems.is_empty() {
        return Err(CliError::Usage(problems.join("; ")));
    }
    let map_ids = select_maps(&args.scope)?;
    validate_layout(LAYOUT)?;
    let elevators = curated_result?.unwrap_or_default();
    let (adts, _) = parse_adt_tokens(&args.adts);
    let explain = args.explain.as_deref().and_then(parse_adt_token);
    let mut results = Vec::with_capacity(map_ids.len());
    for map_id in map_ids {
        let result = run_map(settings, args, map_id, &adts, explain, &elevators);
        if let Err(error @ (CliError::Usage(_) | CliError::MissingEnv(_))) = result {
            return Err(error);
        }
        results.push(result);
    }
    combine(results)
}
