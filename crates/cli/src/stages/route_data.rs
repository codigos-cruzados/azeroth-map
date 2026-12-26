//! The `route-data` stage: builds the route data files under `TILES_DIR/route/v1/` from the client tables, the area
//! of every ADT and the curated transport file.
//!
//! The run takes a lock, reads and builds everything in memory, then publishes: data files first (each through a
//! `.part` file and a rename), the previous `index.json` rotated to `index.prev.json`, and the new `index.json` last.
//! Files named by neither index are collected. The stage connects to no database and never writes to the install.
//! [`publish_route_files`] is the publish half on its own, driven by the tests with synthetic bytes.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use bakers::world::{LAYOUT, validate_layout};
use rayon::prelude::*;
use routedata::curated::{self, CuratedFile};
use routedata::grid::AreaGrid;
use routedata::import::{
    AreaIn, ClientTables, ContentTuningIn, ImportWarning, TaxiNodeIn, TaxiPathIn, TaxiPathNodeIn,
    UiMapAssignmentIn, UiMapIn, build_snapshot,
};
use routedata::index::{AreaFileRef, FileRef, RouteIndex, generation_input, hex16, hex64};
use routedata::settings::{LEVEL_SOURCE_ORDER, LevelSource};
use routedata::snapshot::ImportSummary;
use wowread::adt_terrain::parse_adt_terrain;
use wowread::archive::ArchiveOpener;
use wowread::casc::CascStorage;
use wowread::db2_tables::{
    AREA_TABLE, AreaTableRow, CONTENT_TUNING, ContentTuningRow, Decoded, TAXI_NODES, TAXI_PATH,
    TAXI_PATH_NODE, TaxiNodeRow, TaxiPathNodeRow, TaxiPathRow, UI_MAP, UI_MAP_ASSIGNMENT,
    UiMapAssignmentRow, UiMapRow, decode_area_table, decode_content_tuning, decode_taxi_nodes,
    decode_taxi_path_nodes, decode_taxi_paths, decode_ui_map_assignments, decode_ui_maps,
};
use wowread::wdc5::{TableSchema, Wdc5Errors};
use wowread::wdt::{GRID_SIZE, parse_maid};

use crate::cli::RouteDataArgs;
use crate::error::CliError;
use crate::fs_io::write_atomic;
use crate::install::{InstallStorage, open_install};
use crate::settings::Settings;
use crate::stages::terrain::{load_listfile, resolve_wdt};
use crate::telemetry::{current_trace_id, elapsed_ms, step};

/// Name of the lock file inside the route folder.
const LOCK_NAME: &str = ".lock";

/// Name of the published index.
const INDEX_NAME: &str = "index.json";

/// Name of the previous index.
const INDEX_PREV_NAME: &str = "index.prev.json";

/// Name of the sub-folder that holds the area grids.
const AREAS_DIR: &str = "areas";

/// Most JSON Pointers a `route_data.curated_invalid` log line carries.
const MAX_LOGGED_POINTERS: usize = 50;

/// ADT files read before the parse of one batch starts.
const ADT_BATCH: usize = 64;

/// The encoded outputs of one run, before hashing and naming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteFiles {
    /// Client build of the tables.
    pub build: String,
    /// Version of the curated file.
    pub curated_version: u32,
    /// Revision of the curated file.
    pub curated_revision: u32,
    /// Canonical snapshot bytes.
    pub snapshot: Vec<u8>,
    /// One `(map id, cell count, WARG bytes)` per area grid.
    pub grids: Vec<(u32, u32, Vec<u8>)>,
}

/// What one publish did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOutcome {
    /// The generation id of the published index.
    pub generation: String,
    /// Data files written.
    pub files_written: u32,
    /// Data files that already existed and were kept.
    pub files_reused: u32,
    /// Files removed because neither index names them.
    pub files_collected: u32,
    /// True when the current index already had this generation and nothing was rewritten.
    pub unchanged: bool,
}

/// What one run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDataOutcome {
    /// The generation id of the published index.
    pub generation: String,
    /// Data files written.
    pub files_written: u32,
    /// Data files that already existed and were kept.
    pub files_reused: u32,
    /// Files removed because neither index names them.
    pub files_collected: u32,
    /// Counts of the snapshot.
    pub summary: ImportSummary,
}

/// The lock of a stage folder; dropping it removes the file.
#[derive(Debug)]
pub(crate) struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    /// Removes the lock file. A failure is ignored: the next run reports the stale lock.
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Names the holder of the lock.
///
/// # Arguments
///
/// * `trace_id` - The trace id of the active span, when there is one.
///
/// # Returns
///
/// The trace id, or `unknown` outside a span.
fn lock_text(trace_id: Option<String>) -> String {
    trace_id.unwrap_or_else(|| "unknown".to_owned())
}

/// Wraps an I/O error with the path it concerns.
///
/// # Arguments
///
/// * `path` - The path of the operation.
/// * `source` - The underlying error.
///
/// # Returns
///
/// The [`CliError::Io`] value.
fn io_error(path: &Path, source: std::io::Error) -> CliError {
    CliError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// Takes the lock of a stage folder with create-new semantics; the file holds the text the caller gives (the run's
/// trace id for `route-data`, a small JSON object for `navmesh`).
///
/// # Arguments
///
/// * `route_dir` - The folder that holds the `.lock` file, for example `route/v1`; created when missing.
/// * `trace_id` - Text written into the lock, naming the holder.
/// * `break_lock` - When true, an existing lock is removed first.
///
/// # Returns
///
/// The guard that removes the lock when dropped.
///
/// # Errors
///
/// Returns [`CliError::Import`] naming the holder when the lock exists, and [`CliError::Io`] when the folder or the
/// lock cannot be created.
pub(crate) fn acquire_lock(
    route_dir: &Path,
    trace_id: &str,
    break_lock: bool,
) -> Result<LockGuard, CliError> {
    fs::create_dir_all(route_dir).map_err(|source| io_error(route_dir, source))?;
    let path = route_dir.join(LOCK_NAME);
    if break_lock {
        match fs::remove_file(&path) {
            Ok(()) => tracing::warn!(event = "route_data.lock_broken"),
            Err(source) if source.kind() == ErrorKind::NotFound => {}
            Err(source) => return Err(io_error(&path, source)),
        }
    }
    let created = OpenOptions::new().write(true).create_new(true).open(&path);
    let mut file = match created {
        Ok(file) => file,
        Err(source) if source.kind() == ErrorKind::AlreadyExists => {
            let holder = fs::read_to_string(&path).unwrap_or_default();
            return Err(CliError::Import(format!(
                "the route data lock is held by {}; rerun with --break-lock when that run crashed",
                holder.trim()
            )));
        }
        Err(source) => return Err(io_error(&path, source)),
    };
    let guard = LockGuard { path: path.clone() };
    file.write_all(trace_id.as_bytes())
        .map_err(|source| io_error(&path, source))?;
    Ok(guard)
}

/// Reads a file that may not exist.
///
/// # Arguments
///
/// * `path` - The file.
///
/// # Returns
///
/// The bytes, or `None` when the file does not exist.
///
/// # Errors
///
/// Returns [`CliError::Io`] for any other read failure.
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, CliError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(source) if source.kind() == ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_error(path, source)),
    }
}

/// The file names (relative to the route folder, `/` separated) an index names.
///
/// # Arguments
///
/// * `index` - The index.
///
/// # Returns
///
/// The snapshot file and every area file.
fn names_of(index: &RouteIndex) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    names.insert(index.snapshot.file.clone());
    for area in &index.areas {
        names.insert(area.file.clone());
    }
    names
}

/// Lists the regular files of a folder; a missing folder lists nothing.
///
/// # Arguments
///
/// * `dir` - The folder.
///
/// # Returns
///
/// `(file name, path)` pairs.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the folder cannot be read.
fn list_files(dir: &Path) -> Result<Vec<(String, PathBuf)>, CliError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(io_error(dir, source)),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| io_error(dir, source))?;
        let is_file = entry.file_type().is_ok_and(|kind| kind.is_file());
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_file {
            files.push((name, entry.path()));
        }
    }
    Ok(files)
}

/// Returns whether a file name has the given extension.
///
/// # Arguments
///
/// * `name` - The file name.
/// * `extension` - The extension without the dot.
///
/// # Returns
///
/// True when the extension matches.
fn has_extension(name: &str, extension: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|found| found == extension)
}

/// Removes the data files that neither index names and every stale `.part` file.
///
/// # Arguments
///
/// * `route_dir` - The `route/v1` folder.
/// * `keep` - The names (relative to the folder) the indexes name.
///
/// # Returns
///
/// How many files were removed.
///
/// # Errors
///
/// Returns [`CliError::Io`] when a folder cannot be read or a file cannot be removed.
fn collect_files(route_dir: &Path, keep: &BTreeSet<String>) -> Result<u32, CliError> {
    let mut removed = 0_u32;
    for (name, path) in list_files(route_dir)? {
        let is_stale_part = has_extension(&name, "part");
        let is_orphan_snapshot =
            name.starts_with("snapshot-") && has_extension(&name, "json") && !keep.contains(&name);
        if is_stale_part || is_orphan_snapshot {
            fs::remove_file(&path).map_err(|source| io_error(&path, source))?;
            removed += 1;
        }
    }
    for (name, path) in list_files(&route_dir.join(AREAS_DIR))? {
        let relative = format!("{AREAS_DIR}/{name}");
        let is_stale_part = has_extension(&name, "part");
        let is_orphan_grid = has_extension(&name, "warg") && !keep.contains(&relative);
        if is_stale_part || is_orphan_grid {
            fs::remove_file(&path).map_err(|source| io_error(&path, source))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Tells whether a published data file holds exactly the expected bytes, so a truncated file left by a crash is
/// rewritten instead of reused.
///
/// # Arguments
///
/// * `path` - The data file.
/// * `expected` - The bytes the file must hold.
///
/// # Returns
///
/// `true` when the file exists and its content equals `expected`; `false` for a missing, unreadable or different file.
fn holds_bytes(path: &Path, expected: &[u8]) -> bool {
    let found = fs::read(path);
    found.is_ok_and(|bytes| bytes == expected)
}

/// Steps 6 to 10 of the stage on a folder whose lock the caller holds: name, write, rotate, publish and collect.
///
/// # Arguments
///
/// * `route_dir` - The `route/v1` folder.
/// * `files` - The encoded outputs.
///
/// # Returns
///
/// What the publish did.
///
/// # Errors
///
/// Returns [`CliError::Import`] for a generation input error and [`CliError::Io`] for a failed read, write or removal.
fn publish_locked(route_dir: &Path, files: &RouteFiles) -> Result<PublishOutcome, CliError> {
    let snapshot_digest = navmesh::sha256(&files.snapshot);
    let snapshot_name = format!("snapshot-{}.json", hex16(&snapshot_digest));
    let mut data: Vec<(String, &[u8])> = vec![(snapshot_name.clone(), files.snapshot.as_slice())];
    let mut area_refs = Vec::with_capacity(files.grids.len());
    for (map_id, cells, bytes) in &files.grids {
        let digest = navmesh::sha256(bytes);
        let name = format!("{AREAS_DIR}/{map_id}-{}.warg", hex16(&digest));
        area_refs.push(AreaFileRef {
            map_id: *map_id,
            file: name.clone(),
            bytes: bytes.len() as u64,
            sha256: hex64(&digest),
            cells: *cells,
        });
        data.push((name, bytes.as_slice()));
    }
    let snapshot_sha = hex64(&snapshot_digest);
    let area_inputs: Vec<(u32, &str)> = area_refs
        .iter()
        .map(|area| (area.map_id, area.sha256.as_str()))
        .collect();
    let input = generation_input(
        &snapshot_sha,
        &area_inputs,
        files.curated_version,
        files.curated_revision,
    )
    .map_err(|errors| CliError::Import(format!("{errors}: {:?}", errors.errors)))?;
    let generation = hex16(&navmesh::sha256(&input));
    let index = RouteIndex {
        generation: generation.clone(),
        build: files.build.clone(),
        curated_version: files.curated_version,
        curated_revision: files.curated_revision,
        snapshot: FileRef {
            file: snapshot_name,
            bytes: files.snapshot.len() as u64,
            sha256: snapshot_sha,
        },
        areas: area_refs,
    };

    let index_path = route_dir.join(INDEX_NAME);
    let current_bytes = read_optional(&index_path)?;
    let current = current_bytes
        .as_deref()
        .and_then(|bytes| RouteIndex::parse(bytes).ok());
    let total = u32::try_from(data.len()).unwrap_or(u32::MAX);
    let all_present = data
        .iter()
        .all(|(name, bytes)| holds_bytes(&route_dir.join(name), bytes));
    let is_same_generation = current
        .as_ref()
        .is_some_and(|existing| existing.generation == generation);
    if is_same_generation && all_present {
        return Ok(PublishOutcome {
            generation,
            files_written: 0,
            files_reused: total,
            files_collected: 0,
            unchanged: true,
        });
    }

    let mut files_written = 0_u32;
    let mut files_reused = 0_u32;
    for (name, bytes) in &data {
        let path = route_dir.join(name);
        if holds_bytes(&path, bytes) {
            files_reused += 1;
        } else {
            write_atomic(&path, bytes)?;
            files_written += 1;
        }
    }

    // A repair of the same generation keeps `index.prev.json` as the previous generation's index.
    if let (Some(bytes), false) = (&current_bytes, is_same_generation) {
        write_atomic(&route_dir.join(INDEX_PREV_NAME), bytes)?;
    }
    write_atomic(&index_path, &index.to_canonical_bytes())?;

    let mut keep = names_of(&index);
    if let Some(existing) = &current {
        keep.extend(names_of(existing));
    }
    // A repair leaves `index.prev.json` untouched, so the files it names stay readable.
    if is_same_generation
        && let Some(prev_bytes) = read_optional(&route_dir.join(INDEX_PREV_NAME))?
        && let Ok(previous) = RouteIndex::parse(&prev_bytes)
    {
        keep.extend(names_of(&previous));
    }
    let files_collected = collect_files(route_dir, &keep)?;
    Ok(PublishOutcome {
        generation,
        files_written,
        files_reused,
        files_collected,
        unchanged: false,
    })
}

/// Steps 1 and 6 to 10 of the stage on `route_dir` (`TILES_DIR/route/v1`): lock, name, write, rotate, publish,
/// collect, unlock. A second publish of the same generation rewrites nothing.
///
/// # Arguments
///
/// * `route_dir` - The route folder; created when missing.
/// * `files` - The encoded outputs of the run.
/// * `trace_id` - Text of the lock, naming the holder.
/// * `break_lock` - When true, a stale lock is removed first.
///
/// # Returns
///
/// What the publish did.
///
/// # Errors
///
/// Returns [`CliError::Import`] when the lock is held (naming the holder) or the generation input is invalid, and
/// [`CliError::Io`] for a failed read, write or removal.
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "the test seam of the publish step")
)]
pub fn publish_route_files(
    route_dir: &Path,
    files: &RouteFiles,
    trace_id: &str,
    break_lock: bool,
) -> Result<PublishOutcome, CliError> {
    let _lock = acquire_lock(route_dir, trace_id, break_lock)?;
    publish_locked(route_dir, files)
}

/// Parses the curated file bytes, logging every problem once.
///
/// # Arguments
///
/// * `bytes` - The file content.
///
/// # Returns
///
/// The curated file.
///
/// # Errors
///
/// Returns [`CliError::Usage`] (exit 2) when the file has any problem; one `route_data.curated_invalid` line carries
/// the count and the first pointers.
fn parse_curated(bytes: &[u8]) -> Result<CuratedFile, CliError> {
    match curated::parse(bytes) {
        Ok(file) => Ok(file),
        Err(errors) => {
            let count = errors.errors.len() as u64;
            let pointers: Vec<&str> = errors
                .errors
                .iter()
                .take(MAX_LOGGED_POINTERS)
                .map(|error| error.pointer.as_str())
                .collect();
            tracing::error!(
                event = "route_data.curated_invalid",
                count,
                pointers = pointers.join(" ")
            );
            Err(CliError::Usage(format!(
                "the curated transport file has {count} problem(s)"
            )))
        }
    }
}

/// Converts a `TaxiNodes` row into the import input.
///
/// # Arguments
///
/// * `row` - The decoded row.
///
/// # Returns
///
/// The input, with the position widened to `f64`.
fn taxi_node_in(row: &TaxiNodeRow) -> TaxiNodeIn {
    TaxiNodeIn {
        id: row.id,
        name: row.name.clone(),
        map_id: row.map_id,
        pos: row.pos.map(f64::from),
        flags: row.flags,
    }
}

/// Converts a `TaxiPath` row into the import input.
///
/// # Arguments
///
/// * `row` - The decoded row.
///
/// # Returns
///
/// The input.
fn taxi_path_in(row: &TaxiPathRow) -> TaxiPathIn {
    TaxiPathIn {
        id: row.id,
        from_node: row.from_node,
        to_node: row.to_node,
        cost: row.cost,
    }
}

/// Converts a `TaxiPathNode` row into the import input.
///
/// # Arguments
///
/// * `row` - The decoded row.
///
/// # Returns
///
/// The input, with the location widened to `f64`.
fn taxi_path_node_in(row: &TaxiPathNodeRow) -> TaxiPathNodeIn {
    TaxiPathNodeIn {
        id: row.id,
        path_id: row.path_id,
        node_index: row.node_index,
        map_id: row.map_id,
        loc: row.loc.map(f64::from),
        flags: row.flags,
        delay: row.delay,
    }
}

/// Converts an `AreaTable` row into the import input.
///
/// # Arguments
///
/// * `row` - The decoded row.
///
/// # Returns
///
/// The input.
fn area_in(row: &AreaTableRow) -> AreaIn {
    AreaIn {
        id: row.id,
        name: row.name.clone(),
        map_id: row.map_id,
        parent_id: row.parent_id,
        exploration_level: row.exploration_level,
        faction_group_mask: row.faction_group_mask,
        content_tuning_id: row.content_tuning_id,
        flags: row.flags,
    }
}

/// Converts a `ContentTuning` row into the import input.
///
/// # Arguments
///
/// * `row` - The decoded row.
///
/// # Returns
///
/// The input.
fn content_tuning_in(row: &ContentTuningRow) -> ContentTuningIn {
    ContentTuningIn {
        id: row.id,
        flags: row.flags,
        min_level_squish: row.min_level_squish,
        max_level_squish: row.max_level_squish,
        min_level_scaling_offset: row.min_level_scaling_offset,
        max_level_scaling_offset: row.max_level_scaling_offset,
    }
}

/// Converts a `UiMap` row into the import input.
///
/// # Arguments
///
/// * `row` - The decoded row.
///
/// # Returns
///
/// The input.
fn ui_map_in(row: &UiMapRow) -> UiMapIn {
    UiMapIn {
        id: row.id,
        content_tuning_id: row.content_tuning_id,
    }
}

/// Converts a `UiMapAssignment` row into the import input.
///
/// # Arguments
///
/// * `row` - The decoded row.
///
/// # Returns
///
/// The input.
fn ui_map_assignment_in(row: &UiMapAssignmentRow) -> UiMapAssignmentIn {
    UiMapAssignmentIn {
        id: row.id,
        ui_map_id: row.ui_map_id,
        order_index: row.order_index,
        map_id: row.map_id,
        area_id: row.area_id,
    }
}

/// The client tables of one run, in the shapes the import takes.
#[derive(Debug, Default)]
struct TableInputs {
    taxi_nodes: Vec<TaxiNodeIn>,
    taxi_paths: Vec<TaxiPathIn>,
    taxi_path_nodes: Vec<TaxiPathNodeIn>,
    areas: Vec<AreaIn>,
    encrypted_area_ids: Vec<u32>,
    content_tuning: Vec<ContentTuningIn>,
    ui_maps: Vec<UiMapIn>,
    ui_map_assignments: Vec<UiMapAssignmentIn>,
}

/// Reads and decodes one table, logging one `route_data.table` line.
///
/// Uses [`CascStorage::read_fdid_zero_encrypted`], so an encrypted BLTE block inside a chunk table is zero-filled and
/// does not fail the table; keyed WDC5 sections are skipped by the decoder and reported by `skipped_encrypted_rows` on
/// the `route_data.table` log line.
///
/// # Arguments
///
/// * `storage` - The open install storage.
/// * `schema` - The table schema.
/// * `decode` - The decode function of the schema.
/// * `problems` - Receives one text per decode error of the table.
///
/// # Returns
///
/// The decoded table, or `None` when it did not decode.
///
/// # Errors
///
/// Returns [`CliError::Read`] when the file cannot be read from the install.
fn read_table<O: ArchiveOpener, T>(
    storage: &mut CascStorage<O>,
    schema: &TableSchema,
    decode: fn(&[u8]) -> Result<Decoded<T>, Wdc5Errors>,
    problems: &mut Vec<String>,
) -> Result<Option<Decoded<T>>, CliError> {
    let bytes = storage.read_fdid_zero_encrypted(schema.file_data_id)?;
    match decode(&bytes) {
        Ok(decoded) => {
            tracing::info!(
                event = "route_data.table",
                table = schema.name,
                layout_hash = u64::from(decoded.report.layout_hash),
                decoded_rows = u64::from(decoded.report.decoded_rows),
                copied_rows = u64::from(decoded.report.copied_rows),
                skipped_encrypted_rows = u64::from(decoded.report.skipped_encrypted_rows)
            );
            Ok(Some(decoded))
        }
        Err(errors) => {
            problems.push(format!("{}: {:?}", errors.table, errors.errors));
            Ok(None)
        }
    }
}

/// Reads the seven tables the route data needs.
///
/// Encrypted BLTE blocks inside a chunk table do not fail a table; their skipped rows are reported by
/// `skipped_encrypted_rows` in the `route_data.table` log line.
///
/// # Arguments
///
/// * `storage` - The open install.
///
/// # Returns
///
/// The tables mapped to import inputs.
///
/// # Errors
///
/// Returns [`CliError::Read`] for an unreadable table and [`CliError::Import`] listing every decode error.
fn read_tables(storage: &mut InstallStorage) -> Result<TableInputs, CliError> {
    let mut problems = Vec::new();
    let mut tables = TableInputs::default();
    if let Some(table) = read_table(storage, &TAXI_NODES, decode_taxi_nodes, &mut problems)? {
        tables.taxi_nodes = table.rows.iter().map(taxi_node_in).collect();
    }
    if let Some(table) = read_table(storage, &TAXI_PATH, decode_taxi_paths, &mut problems)? {
        tables.taxi_paths = table.rows.iter().map(taxi_path_in).collect();
    }
    if let Some(table) = read_table(
        storage,
        &TAXI_PATH_NODE,
        decode_taxi_path_nodes,
        &mut problems,
    )? {
        tables.taxi_path_nodes = table.rows.iter().map(taxi_path_node_in).collect();
    }
    if let Some(table) = read_table(storage, &AREA_TABLE, decode_area_table, &mut problems)? {
        tables.areas = table.rows.iter().map(area_in).collect();
        tables.encrypted_area_ids = table.report.skipped_encrypted_ids;
    }
    if let Some(table) = read_table(
        storage,
        &CONTENT_TUNING,
        decode_content_tuning,
        &mut problems,
    )? {
        tables.content_tuning = table.rows.iter().map(content_tuning_in).collect();
    }
    if LEVEL_SOURCE_ORDER.contains(&LevelSource::ContentTuningUiMap) {
        if let Some(table) = read_table(storage, &UI_MAP, decode_ui_maps, &mut problems)? {
            tables.ui_maps = table.rows.iter().map(ui_map_in).collect();
        }
        if let Some(table) = read_table(
            storage,
            &UI_MAP_ASSIGNMENT,
            decode_ui_map_assignments,
            &mut problems,
        )? {
            tables.ui_map_assignments = table.rows.iter().map(ui_map_assignment_in).collect();
        }
    }
    if problems.is_empty() {
        Ok(tables)
    } else {
        Err(CliError::Import(format!(
            "client table decode failed: {}",
            problems.join("; ")
        )))
    }
}

/// Returns the ADT `(x, y)` key of a `MAID` slot.
///
/// # Arguments
///
/// * `slot` - Slot index `y * 64 + x`, below 4096.
///
/// # Returns
///
/// `(x, y)`.
fn adt_key(slot: usize) -> (u8, u8) {
    let x = u8::try_from(slot % GRID_SIZE).unwrap_or(0);
    let y = u8::try_from(slot / GRID_SIZE).unwrap_or(0);
    (x, y)
}

/// Builds the area grid of every map of the layout that has ADTs.
///
/// # Arguments
///
/// * `settings` - The environment settings.
/// * `storage` - The open install.
///
/// # Returns
///
/// The grids and the count of ADTs that could not be read.
///
/// # Errors
///
/// Returns [`CliError::Read`] when a WDT cannot be resolved or read, [`CliError::Http`] or [`CliError::Io`] for the
/// listfile, and [`CliError::Import`] for a grid that cannot be created.
fn build_grids(
    settings: &Settings,
    storage: &mut InstallStorage,
) -> Result<(Vec<AreaGrid>, u32), CliError> {
    validate_layout(LAYOUT)?;
    let mut grids = Vec::new();
    let mut unreadable = 0_u32;
    for placement in LAYOUT {
        let name = placement.internal_name;
        let listfile = load_listfile(settings, name)?;
        let wdt_path = format!("world/maps/{name}/{name}.wdt");
        let wdt_fdid = resolve_wdt(placement, &listfile, &wdt_path)?;
        let records = parse_maid(&storage.read_fdid(wdt_fdid)?)?;
        let slots: Vec<usize> = records
            .iter()
            .enumerate()
            .filter_map(|(slot, record)| record.map(|_| slot))
            .collect();
        if slots.is_empty() {
            continue;
        }
        let keys: Vec<(u8, u8)> = slots.iter().map(|slot| adt_key(*slot)).collect();
        let min_x = keys.iter().map(|key| key.0).min().unwrap_or(0);
        let max_x = keys.iter().map(|key| key.0).max().unwrap_or(0);
        let min_y = keys.iter().map(|key| key.1).min().unwrap_or(0);
        let max_y = keys.iter().map(|key| key.1).max().unwrap_or(0);
        let mut grid = AreaGrid::new(
            placement.map_id,
            min_x,
            min_y,
            max_x - min_x + 1,
            max_y - min_y + 1,
        )
        .map_err(|error| CliError::Import(error.to_string()))?;
        for batch in slots.chunks(ADT_BATCH) {
            let mut read = Vec::with_capacity(batch.len());
            for slot in batch {
                let root = records[*slot].map_or(0, |record| record.root_adt);
                read.push((*slot, storage.read_fdid(root)));
            }
            let parsed: Vec<(usize, Result<[u32; 256], String>)> = read
                .into_par_iter()
                .map(|(slot, bytes)| {
                    let area_ids = bytes
                        .map_err(|error| error.to_string())
                        .and_then(|data| {
                            parse_adt_terrain(&data).map_err(|error| error.to_string())
                        })
                        .map(|terrain| terrain.area_ids());
                    (slot, area_ids)
                })
                .collect();
            for (slot, result) in parsed {
                let (ax, ay) = adt_key(slot);
                match result {
                    Ok(area_ids) => grid
                        .set_adt(ax, ay, &area_ids)
                        .map_err(|error| CliError::Import(error.to_string()))?,
                    Err(err) => {
                        unreadable += 1;
                        tracing::warn!(
                            event = "route_data.adt_unreadable",
                            map_id = placement.map_id,
                            ax = u64::from(ax),
                            ay = u64::from(ay),
                            err = err.as_str()
                        );
                    }
                }
            }
        }
        grids.push(grid);
    }
    Ok((grids, unreadable))
}

/// Logs one import warning as `route_data.import_warning`.
///
/// # Arguments
///
/// * `warning` - The warning of the snapshot build.
fn log_warning(warning: &ImportWarning) {
    let kind = warning.kind();
    match warning {
        ImportWarning::CuratedBuildMismatch { curated, client } => tracing::warn!(
            event = "route_data.import_warning",
            kind,
            curated = curated.as_str(),
            client = client.as_str()
        ),
        ImportWarning::StopOffPath {
            route,
            stop,
            distance_yd,
        } => tracing::warn!(
            event = "route_data.import_warning",
            kind,
            route = route.as_str(),
            stop = stop.as_str(),
            distance_yd = *distance_yd
        ),
        ImportWarning::StopOffGrid { route, stop } => tracing::warn!(
            event = "route_data.import_warning",
            kind,
            route = route.as_str(),
            stop = stop.as_str()
        ),
    }
}

/// Logs the `route_data.summary` line of a finished run.
///
/// # Arguments
///
/// * `summary` - Counts of the snapshot.
/// * `publish` - What the publish did.
/// * `duration_ms` - Run time in milliseconds.
fn log_summary(summary: &ImportSummary, publish: &PublishOutcome, duration_ms: f64) {
    let by_source = serde_json::json!(summary.areas_by_level_source).to_string();
    tracing::info!(
        event = "route_data.summary",
        taxi_nodes = u64::from(summary.taxi_nodes),
        taxi_nodes_without_faction = u64::from(summary.taxi_nodes_without_faction),
        taxi_paths = u64::from(summary.taxi_paths),
        taxi_paths_dropped = u64::from(summary.taxi_paths_dropped),
        areas = u64::from(summary.areas),
        areas_encrypted = u64::from(summary.areas_encrypted),
        areas_by_level_source = by_source.as_str(),
        hubs_alliance = u64::from(summary.hubs_alliance),
        hubs_horde = u64::from(summary.hubs_horde),
        transport_routes = u64::from(summary.transport_routes),
        elevators = u64::from(summary.elevators),
        adts_gridded = u64::from(summary.adts_gridded),
        adts_unreadable = u64::from(summary.adts_unreadable),
        generation = publish.generation.as_str(),
        files_written = u64::from(publish.files_written),
        files_reused = u64::from(publish.files_reused),
        files_collected = u64::from(publish.files_collected),
        unchanged = publish.unchanged,
        duration_ms
    );
}

/// Runs the route-data stage: lock, read, build, write, publish, collect, unlock. The lock is released on every
/// exit path.
///
/// # Arguments
///
/// * `settings` - The environment settings; `route_curated_file` is required.
/// * `args` - The command line.
///
/// # Returns
///
/// The generation, the file counts and the snapshot summary.
///
/// # Errors
///
/// Returns [`CliError::MissingEnv`] without `ROUTE_CURATED_FILE` and [`CliError::Usage`] for a missing, unreadable or
/// invalid curated file (exit 2); [`CliError::Import`] for a held lock, a table decode error or an import
/// cross-check, [`CliError::Read`] and [`CliError::Io`] (exit 1).
pub fn run(settings: &Settings, args: &RouteDataArgs) -> Result<RouteDataOutcome, CliError> {
    let started = Instant::now();
    let curated_path = settings
        .route_curated_file
        .as_deref()
        .ok_or(CliError::MissingEnv("ROUTE_CURATED_FILE"))?;
    let route_dir = settings.tiles_dir.join("route").join("v1");
    let trace_id = lock_text(current_trace_id());
    let _lock = acquire_lock(&route_dir, &trace_id, args.break_lock)?;

    let curated_bytes = fs::read(curated_path).map_err(|error| {
        CliError::Usage(format!(
            "the curated transport file cannot be read: {error}"
        ))
    })?;
    let curated = parse_curated(&curated_bytes)?;

    let (mut storage, client_build) = step("casc.open", || {
        open_install(&settings.wow_root, &settings.wow_product)
    })?;
    let tables = step("route_data.tables", || read_tables(&mut storage))?;
    let (grids, adts_unreadable) =
        step("route_data.grids", || build_grids(settings, &mut storage))?;

    let client = ClientTables {
        build: &client_build,
        taxi_nodes: &tables.taxi_nodes,
        taxi_paths: &tables.taxi_paths,
        taxi_path_nodes: &tables.taxi_path_nodes,
        areas: &tables.areas,
        encrypted_area_ids: &tables.encrypted_area_ids,
        content_tuning: &tables.content_tuning,
        ui_maps: &tables.ui_maps,
        ui_map_assignments: &tables.ui_map_assignments,
    };
    let built =
        build_snapshot(&client, &curated, &grids, None, adts_unreadable).map_err(|errors| {
            let texts: Vec<String> = errors.iter().map(ToString::to_string).collect();
            CliError::Import(format!("route data import failed: {}", texts.join("; ")))
        })?;
    for warning in &built.warnings {
        log_warning(warning);
    }

    let files = RouteFiles {
        build: client_build,
        curated_version: built.snapshot.curated_version,
        curated_revision: built.snapshot.curated_revision,
        snapshot: built.snapshot.to_canonical_bytes(),
        grids: grids
            .iter()
            .map(|grid| (grid.map_id(), grid.cell_count(), grid.encode()))
            .collect(),
    };
    let publish = step("route_data.publish", || publish_locked(&route_dir, &files))?;
    log_summary(&built.snapshot.summary, &publish, elapsed_ms(started));
    Ok(RouteDataOutcome {
        generation: publish.generation,
        files_written: publish.files_written,
        files_reused: publish.files_reused,
        files_collected: publish.files_collected,
        summary: built.snapshot.summary,
    })
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::fmt;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process;
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry::Registry;

    use routedata::grid::AreaGrid;
    use routedata::import::ImportWarning;
    use routedata::index::{RouteIndex, hex16};
    use wowread::db2_tables::{
        AreaTableRow, ContentTuningRow, TaxiNodeRow, TaxiPathNodeRow, TaxiPathRow,
        UiMapAssignmentRow, UiMapRow,
    };

    use super::{
        INDEX_NAME, INDEX_PREV_NAME, LOCK_NAME, RouteFiles, acquire_lock, area_in,
        content_tuning_in, lock_text, log_warning, parse_curated, publish_route_files, run,
        taxi_node_in, taxi_path_in, taxi_path_node_in, ui_map_assignment_in, ui_map_in,
    };
    use crate::cli::RouteDataArgs;
    use crate::error::CliError;
    use crate::settings::Settings;

    /// Returns a fresh, empty temp folder for one test.
    fn temp_dir(test: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("wowmap-route-data-{test}-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// Returns the bytes of a 1 x 1 ADT grid whose chunks all hold `area`.
    fn grid_bytes(map_id: u32, area: u32) -> (u32, u32, Vec<u8>) {
        let mut grid = AreaGrid::new(map_id, 0, 0, 1, 1).unwrap();
        grid.set_adt(0, 0, &[area; 256]).unwrap();
        (map_id, grid.cell_count(), grid.encode())
    }

    /// Returns the outputs of a run with the given snapshot text and grid areas.
    fn files(snapshot: &str, areas: &[(u32, u32)]) -> RouteFiles {
        RouteFiles {
            build: "0.0.0.00000".to_owned(),
            curated_version: 1,
            curated_revision: 1,
            snapshot: snapshot.as_bytes().to_vec(),
            grids: areas
                .iter()
                .map(|(map_id, area)| grid_bytes(*map_id, *area))
                .collect(),
        }
    }

    /// Lists the names under the route folder and its `areas` folder, sorted.
    fn listing(dir: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().unwrap().is_dir() {
                for inner in fs::read_dir(entry.path()).unwrap() {
                    let inner = inner.unwrap();
                    names.push(format!("{name}/{}", inner.file_name().to_string_lossy()));
                }
            } else {
                names.push(name);
            }
        }
        names.sort();
        names
    }

    #[test]
    fn s1_first_publish_writes_hash_named_files_and_the_index_and_unlocks() {
        let dir = temp_dir("s1");
        let run = files("{\"a\":1}\n", &[(0, 99001), (1, 99002)]);
        let outcome = publish_route_files(&dir, &run, "trace-1", false).unwrap();

        assert_eq!(outcome.files_written, 3);
        assert_eq!(outcome.files_reused, 0);
        assert_eq!(outcome.files_collected, 0);
        assert!(!outcome.unchanged);
        let index = RouteIndex::parse(&fs::read(dir.join(INDEX_NAME)).unwrap()).unwrap();
        assert_eq!(index.generation, outcome.generation);
        let snapshot_hash = hex16(&navmesh::sha256(&run.snapshot));
        assert_eq!(
            index.snapshot.file,
            format!("snapshot-{snapshot_hash}.json")
        );
        assert_eq!(index.areas.len(), 2);
        for area in &index.areas {
            let bytes = fs::read(dir.join(&area.file)).unwrap();
            let expected = format!(
                "areas/{}-{}.warg",
                area.map_id,
                hex16(&navmesh::sha256(&bytes))
            );
            assert_eq!(area.file, expected);
            assert_eq!(area.bytes, bytes.len() as u64);
        }
        let names = listing(&dir);
        assert!(!names.iter().any(|name| name == INDEX_PREV_NAME));
        assert!(!names.iter().any(|name| super::has_extension(name, "part")));
        assert!(!names.iter().any(|name| name == LOCK_NAME));
        assert_eq!(names.len(), 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn s2_second_publish_reuses_unchanged_files_and_rotates_the_index() {
        let dir = temp_dir("s2");
        publish_route_files(&dir, &files("{}\n", &[(0, 1), (1, 2)]), "t", false).unwrap();
        let first_index = fs::read(dir.join(INDEX_NAME)).unwrap();

        let outcome =
            publish_route_files(&dir, &files("{}\n", &[(0, 1), (1, 3)]), "t", false).unwrap();

        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.files_reused, 2);
        assert_eq!(outcome.files_collected, 0);
        assert_eq!(fs::read(dir.join(INDEX_PREV_NAME)).unwrap(), first_index);
        assert_ne!(fs::read(dir.join(INDEX_NAME)).unwrap(), first_index);
        // Both generations stay readable: 3 shared or new grids plus the old changed grid and one snapshot.
        assert_eq!(listing(&dir).len(), 4 + 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn s3_third_publish_collects_orphans_and_an_identical_fourth_touches_nothing() {
        let dir = temp_dir("s3");
        publish_route_files(&dir, &files("{}\n", &[(0, 1)]), "t", false).unwrap();
        publish_route_files(&dir, &files("{}\n", &[(0, 2)]), "t", false).unwrap();
        fs::write(dir.join("snapshot-0000000000000000.json"), b"x").unwrap();
        fs::write(dir.join("areas").join("7-0000000000000000.warg"), b"x").unwrap();
        fs::write(dir.join("areas").join("0-abc.warg.part"), b"x").unwrap();
        fs::write(dir.join("snapshot-1111111111111111.json.part"), b"x").unwrap();
        fs::write(dir.join("notes.txt"), b"keep").unwrap();

        let third = publish_route_files(&dir, &files("{}\n", &[(0, 3)]), "t", false).unwrap();

        // Two orphans, two stale parts and the grid of the first generation.
        assert_eq!(third.files_collected, 5);
        assert!(dir.join("notes.txt").is_file());
        assert!(dir.join(INDEX_PREV_NAME).is_file());
        let before = listing(&dir);
        let index_before = fs::read(dir.join(INDEX_NAME)).unwrap();
        let prev_before = fs::read(dir.join(INDEX_PREV_NAME)).unwrap();

        let fourth = publish_route_files(&dir, &files("{}\n", &[(0, 3)]), "t", false).unwrap();

        assert!(fourth.unchanged);
        assert_eq!(fourth.files_written, 0);
        assert_eq!(fourth.files_collected, 0);
        assert_eq!(fourth.generation, third.generation);
        assert_eq!(listing(&dir), before);
        assert_eq!(fs::read(dir.join(INDEX_NAME)).unwrap(), index_before);
        assert_eq!(fs::read(dir.join(INDEX_PREV_NAME)).unwrap(), prev_before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn s4_a_held_lock_names_the_holder_and_break_lock_publishes() {
        let dir = temp_dir("s4");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(LOCK_NAME), "holder-trace-77").unwrap();
        let run = files("{}\n", &[(0, 1)]);

        let error = publish_route_files(&dir, &run, "t", false).unwrap_err();

        assert!(matches!(&error, CliError::Import(text) if text.contains("holder-trace-77")));
        assert!(dir.join(LOCK_NAME).is_file());
        assert!(!dir.join(INDEX_NAME).exists());

        let outcome = publish_route_files(&dir, &run, "t", true).unwrap();

        assert_eq!(outcome.files_written, 2);
        assert!(dir.join(INDEX_NAME).is_file());
        assert!(!dir.join(LOCK_NAME).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_duplicate_map_id_is_an_import_error_and_still_unlocks() {
        let dir = temp_dir("dup");
        let run = files("{}\n", &[(0, 1), (0, 2)]);

        let error = publish_route_files(&dir, &run, "t", false).unwrap_err();

        assert!(matches!(error, CliError::Import(_)));
        assert!(!dir.join(LOCK_NAME).exists());
        assert!(!dir.join(INDEX_NAME).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn s5_each_row_type_maps_every_field() {
        let node = taxi_node_in(&TaxiNodeRow {
            id: 1,
            name: "Node".to_owned(),
            map_id: 2,
            pos: [1.5, -2.25, 3.0],
            flags: 4,
        });
        assert_eq!(
            (
                node.id,
                node.name.as_str(),
                node.map_id,
                node.pos,
                node.flags
            ),
            (1, "Node", 2, [1.5, -2.25, 3.0], 4)
        );
        let path = taxi_path_in(&TaxiPathRow {
            id: 5,
            from_node: 6,
            to_node: 7,
            cost: 8,
        });
        assert_eq!(
            (path.id, path.from_node, path.to_node, path.cost),
            (5, 6, 7, 8)
        );
        let point = taxi_path_node_in(&TaxiPathNodeRow {
            id: 9,
            path_id: 10,
            node_index: 11,
            map_id: 12,
            loc: [0.5, 1.5, 2.5],
            flags: 13,
            delay: 14,
        });
        assert_eq!(
            (point.id, point.path_id, point.node_index, point.map_id),
            (9, 10, 11, 12)
        );
        assert_eq!(
            (point.loc, point.flags, point.delay),
            ([0.5, 1.5, 2.5], 13, 14)
        );
    }

    #[test]
    fn s5_area_and_level_rows_map_every_field() {
        let area = area_in(&AreaTableRow {
            id: 15,
            name: "Area".to_owned(),
            map_id: 16,
            parent_id: 17,
            exploration_level: 18,
            faction_group_mask: 19,
            content_tuning_id: 20,
            flags: [21, 22],
        });
        assert_eq!((area.id, area.name.as_str(), area.map_id), (15, "Area", 16));
        assert_eq!((area.parent_id, area.exploration_level), (17, 18));
        assert_eq!(
            (area.faction_group_mask, area.content_tuning_id, area.flags),
            (19, 20, [21, 22])
        );
        let tuning = content_tuning_in(&ContentTuningRow {
            id: 23,
            flags: 24,
            min_level_squish: -25,
            max_level_squish: 26,
            min_level_scaling_offset: -27,
            max_level_scaling_offset: 28,
        });
        assert_eq!((tuning.id, tuning.flags), (23, 24));
        assert_eq!(
            (tuning.min_level_squish, tuning.max_level_squish),
            (-25, 26)
        );
        assert_eq!(
            (
                tuning.min_level_scaling_offset,
                tuning.max_level_scaling_offset
            ),
            (-27, 28)
        );
        let ui_map = ui_map_in(&UiMapRow {
            id: 29,
            content_tuning_id: 30,
        });
        assert_eq!((ui_map.id, ui_map.content_tuning_id), (29, 30));
        let assignment = ui_map_assignment_in(&UiMapAssignmentRow {
            id: 31,
            ui_map_id: 32,
            order_index: -33,
            map_id: -1,
            area_id: 34,
            ui_min: [0.0, 0.0],
            ui_max: [1.0, 1.0],
            region: [0.0; 6],
        });
        assert_eq!(
            (
                assignment.id,
                assignment.ui_map_id,
                assignment.order_index,
                assignment.map_id,
                assignment.area_id
            ),
            (31, 32, -33, -1, 34)
        );
    }

    #[test]
    fn an_invalid_curated_file_is_a_usage_error_never_a_panic() {
        let inputs: [&[u8]; 6] = [
            b"",
            b"{",
            b"[]",
            b"null",
            b"{\"version\":1}",
            &[0xff, 0xfe, 0x00],
        ];
        for bytes in inputs {
            let error = parse_curated(bytes).unwrap_err();
            assert!(matches!(error, CliError::Usage(_)));
        }
        let mut seed = 0x2545_f491_u32;
        for length in 0..64_usize {
            let mut noise = Vec::with_capacity(length);
            for _ in 0..length {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                noise.push(seed.to_le_bytes()[2]);
            }
            let outcome = parse_curated(&noise);
            assert!(matches!(outcome, Err(CliError::Usage(_))));
        }
    }

    /// Collects the `event` and `kind` fields of every tracing event it sees.
    struct Capture {
        seen: Arc<Mutex<Vec<(String, String)>>>,
    }

    /// Visitor that reads the `event` and `kind` fields of one event.
    #[derive(Default)]
    struct FieldReader {
        event: String,
        kind: String,
    }

    impl Visit for FieldReader {
        fn record_str(&mut self, field: &Field, value: &str) {
            match field.name() {
                "event" => self.event = value.to_owned(),
                "kind" => self.kind = value.to_owned(),
                _ => {}
            }
        }

        fn record_debug(&mut self, _field: &Field, _value: &dyn fmt::Debug) {}
    }

    impl<S: Subscriber> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut reader = FieldReader::default();
            event.record(&mut reader);
            self.seen.lock().unwrap().push((reader.event, reader.kind));
        }
    }

    /// Returns settings that point at a temp tiles folder and the given curated file.
    fn settings_for(tiles_dir: &Path, curated: Option<PathBuf>) -> Settings {
        Settings {
            wow_root: tiles_dir.join("no-install"),
            wow_product: "wowf".to_owned(),
            tiles_dir: tiles_dir.to_path_buf(),
            cache_dir: tiles_dir.join("cache"),
            npcs3d_dir: None,
            database_url: None,
            collision_model_cache_mib: 512,
            route_curated_file: curated,
            nav_bake_memory_mb: 6144,
            nav_bake_threads: None,
        }
    }

    #[test]
    fn run_without_a_curated_file_setting_is_a_missing_env_error_with_exit_code_2() {
        let dir = temp_dir("noenv");
        fs::create_dir_all(&dir).unwrap();
        let args = RouteDataArgs {
            break_lock: false,
            log_file: None,
        };

        let error = run(&settings_for(&dir, None), &args).unwrap_err();

        assert!(matches!(error, CliError::MissingEnv("ROUTE_CURATED_FILE")));
        assert_eq!(crate::exit_code(&error), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_with_an_unreadable_curated_file_is_a_usage_error_and_releases_the_lock() {
        let dir = temp_dir("unreadable");
        fs::create_dir_all(&dir).unwrap();
        let args = RouteDataArgs {
            break_lock: false,
            log_file: None,
        };
        let settings = settings_for(&dir, Some(dir.join("missing-transports.json")));

        let error = run(&settings, &args).unwrap_err();

        assert!(matches!(error, CliError::Usage(_)));
        assert_eq!(crate::exit_code(&error), 2);
        assert!(!dir.join("route").join("v1").join(LOCK_NAME).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_import_warning_logs_the_constant_event_with_its_kind() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let subscriber = Registry::default().with(Capture {
            seen: Arc::clone(&seen),
        });
        let warnings = [
            ImportWarning::CuratedBuildMismatch {
                curated: "1.0.0.1".to_owned(),
                client: "1.0.0.2".to_owned(),
            },
            ImportWarning::StopOffPath {
                route: "r".to_owned(),
                stop: "s".to_owned(),
                distance_yd: 12.5,
            },
            ImportWarning::StopOffGrid {
                route: "r".to_owned(),
                stop: "s".to_owned(),
            },
        ];

        tracing::subscriber::with_default(subscriber, || {
            for warning in &warnings {
                log_warning(warning);
            }
        });

        let logged = seen.lock().unwrap().clone();
        assert_eq!(logged.len(), 3);
        for ((event, kind), warning) in logged.iter().zip(&warnings) {
            assert_eq!(event, "route_data.import_warning");
            assert_eq!(kind, warning.kind());
        }
    }

    #[test]
    fn publish_rewrites_a_data_file_that_is_missing_or_truncated_under_the_same_generation() {
        let dir = temp_dir("repair");
        let run = files("{}\n", &[(0, 1)]);
        let first = publish_route_files(&dir, &run, "t", false).unwrap();
        let grid = fs::read_dir(dir.join("areas"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let original = fs::read(&grid).unwrap();

        fs::remove_file(&grid).unwrap();
        let after_delete = publish_route_files(&dir, &run, "t", false).unwrap();

        assert!(!after_delete.unchanged);
        assert_eq!(after_delete.files_written, 1);
        assert_eq!(after_delete.generation, first.generation);
        assert_eq!(fs::read(&grid).unwrap(), original);

        fs::write(&grid, &original[..original.len() / 2]).unwrap();
        let after_truncate = publish_route_files(&dir, &run, "t", false).unwrap();

        assert!(!after_truncate.unchanged);
        assert_eq!(after_truncate.files_written, 1);
        assert_eq!(fs::read(&grid).unwrap(), original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repairing_the_same_generation_keeps_the_previous_index_in_index_prev() {
        let dir = temp_dir("repair-prev");
        publish_route_files(&dir, &files("{}\n", &[(0, 1)]), "t", false).unwrap();
        let old_index = fs::read(dir.join(INDEX_NAME)).unwrap();
        let next = files("{}\n", &[(0, 2)]);
        publish_route_files(&dir, &next, "t", false).unwrap();
        let grid = fs::read_dir(dir.join("areas"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.to_string_lossy()
                    .contains(&hex16(&navmesh::sha256(&next.grids[0].2)))
            })
            .unwrap();
        fs::remove_file(&grid).unwrap();

        let outcome = publish_route_files(&dir, &next, "t", false).unwrap();

        assert_eq!(outcome.files_written, 1);
        assert_eq!(fs::read(dir.join(INDEX_PREV_NAME)).unwrap(), old_index);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repairing_the_same_generation_keeps_the_files_index_prev_names() {
        let dir = temp_dir("repair-keep");
        publish_route_files(&dir, &files("{}\n", &[(0, 1)]), "t", false).unwrap();
        let next = files("{}\n", &[(0, 2)]);
        publish_route_files(&dir, &next, "t", false).unwrap();
        let before = listing(&dir);
        let new_grid = format!("areas/0-{}.warg", hex16(&navmesh::sha256(&next.grids[0].2)));
        fs::remove_file(dir.join(&new_grid)).unwrap();

        let outcome = publish_route_files(&dir, &next, "t", false).unwrap();

        assert_eq!(outcome.files_written, 1);
        assert_eq!(outcome.files_collected, 0);
        assert_eq!(listing(&dir), before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lock_file_holds_the_trace_id_and_outside_a_span_the_text_is_unknown() {
        let dir = temp_dir("lock-text");
        {
            let _guard = acquire_lock(&dir, "trace-abc", false).unwrap();
            assert_eq!(
                fs::read_to_string(dir.join(LOCK_NAME)).unwrap(),
                "trace-abc"
            );
        }
        assert!(!dir.join(LOCK_NAME).exists());
        assert_eq!(lock_text(Some("trace-abc".to_owned())), "trace-abc");
        assert_eq!(lock_text(None), "unknown");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_travel_routing_doc_names_the_client_tables_and_the_profile_fields() {
        let doc = include_str!("../../../../docs/travel-routing.md");
        for name in [
            "TaxiNodes",
            "TaxiPath",
            "TaxiPathNode",
            "AreaTable",
            "ContentTuning",
            "UiMap",
            "UiMapAssignment",
            "lockedTaxiNodeIds",
            "speedBonusPct",
            "movementMode",
            "hearthstone",
            "enemyHubWarnings",
            "isDefault",
            "4.72",
            "mount60",
            "data/routing/transports.json",
            "a zone-level fallback only",
        ] {
            assert!(doc.contains(name), "docs/travel-routing.md lacks {name}");
        }
        assert!(!doc.contains("QuestieDB Forever for NPCs"));
    }

    #[test]
    fn the_example_curated_file_parses() {
        let bytes = include_bytes!("../../../routedata/tests/fixtures/transports.example.json");
        assert!(parse_curated(bytes).is_ok());
    }

    /// Archive opener over one in-memory `data.000` for `read_table` unit tests.
    struct MemoryOpener {
        data: Vec<u8>,
    }

    impl wowread::archive::ArchiveOpener for MemoryOpener {
        type Reader = std::io::Cursor<Vec<u8>>;

        fn open(&mut self, _archive: u32) -> wowread::Result<Self::Reader> {
            Ok(std::io::Cursor::new(self.data.clone()))
        }
    }

    /// Builds an in-memory storage holding one `FileDataID` backed by the given raw BLTE stream.
    fn memory_storage_with_table(
        fdid: u32,
        table_blte: Vec<u8>,
    ) -> wowread::casc::CascStorage<MemoryOpener> {
        use std::fmt::Write as _;

        use wowread::Key;
        use wowread::archive::ArchiveReader;
        use wowread::build_info::parse_build_config;
        use wowread::casc::CascStorage;
        use wowread::index::LocalIndex;

        fn hex(key: &Key) -> String {
            key.iter().fold(String::new(), |mut text, byte| {
                let _ = write!(text, "{byte:02x}");
                text
            })
        }

        fn blte_plain(bytes: &[u8]) -> Vec<u8> {
            let mut stream = b"BLTE".to_vec();
            stream.extend_from_slice(&0u32.to_be_bytes());
            stream.push(b'N');
            stream.extend_from_slice(bytes);
            stream
        }

        let root_content = [0xA0_u8; 16];
        let root_encoded = [0xA1_u8; 16];
        let encoding_content = [0xB0_u8; 16];
        let encoding_encoded = [0xB1_u8; 16];
        let table_content = [0x10_u8; 16];
        let table_encoded = [0x11_u8; 16];

        let mut root = b"MFST".to_vec();
        root.extend_from_slice(&20u32.to_le_bytes());
        root.extend_from_slice(&1u32.to_le_bytes());
        root.extend_from_slice(&1u32.to_le_bytes());
        root.extend_from_slice(&1u32.to_le_bytes());
        root.extend_from_slice(&1u32.to_le_bytes());
        root.extend_from_slice(&0u32.to_le_bytes());
        root.extend_from_slice(&wowread::root::LOCALE_ALL.to_le_bytes());
        root.extend_from_slice(&i32::try_from(fdid).unwrap().to_le_bytes());
        root.extend_from_slice(&table_content);
        root.extend_from_slice(&[0u8; 8]);

        let mut pairs = vec![(root_content, root_encoded), (table_content, table_encoded)];
        pairs.sort_unstable();
        let mut encoding = vec![b'E', b'N', 1, 16, 16];
        encoding.extend_from_slice(&1u16.to_be_bytes());
        encoding.extend_from_slice(&[0, 0]);
        encoding.extend_from_slice(&1u32.to_be_bytes());
        encoding.extend_from_slice(&[0; 5]);
        encoding.extend_from_slice(&0u32.to_be_bytes());
        encoding.extend_from_slice(&pairs[0].0);
        encoding.extend_from_slice(&[0; 16]);
        let mut page = Vec::new();
        for (content, encoded) in &pairs {
            page.push(1);
            page.extend_from_slice(&[0; 5]);
            page.extend_from_slice(content);
            page.extend_from_slice(encoded);
        }
        page.resize(1024, 0);
        encoding.extend_from_slice(&page);

        let stored = [
            (root_encoded, blte_plain(&root)),
            (encoding_encoded, blte_plain(&encoding)),
            (table_encoded, table_blte),
        ];
        let mut archive = Vec::new();
        let mut entries = Vec::new();
        for (encoded, blte) in &stored {
            let mut entry = encoded[..9].to_vec();
            entry.extend_from_slice(&(archive.len() as u64).to_be_bytes()[3..]);
            entry.extend_from_slice(&u32::try_from(blte.len()).unwrap().to_le_bytes());
            entries.push(entry);
            archive.extend_from_slice(blte);
        }
        entries.sort();
        let index = LocalIndex::new(vec![entries.concat()]);
        let config = parse_build_config(&format!(
            "root = {}\nencoding = {} {}\n",
            hex(&root_content),
            hex(&encoding_content),
            hex(&encoding_encoded),
        ))
        .unwrap();
        CascStorage::new(
            index,
            ArchiveReader::new(MemoryOpener { data: archive }),
            config,
        )
    }

    #[test]
    fn read_table_reads_table_with_encrypted_blte_block() {
        use wowread::wdc5::Wdc5Report;

        let header_size = 8_u32 + 4 + 24 * 2;
        let mut table_blte = b"BLTE".to_vec();
        table_blte.extend_from_slice(&header_size.to_be_bytes());
        table_blte.push(0x0F);
        table_blte.extend_from_slice(&2u32.to_be_bytes()[1..4]);
        table_blte.extend_from_slice(&5u32.to_be_bytes());
        table_blte.extend_from_slice(&4u32.to_be_bytes());
        table_blte.extend_from_slice(&[0u8; 16]);
        table_blte.extend_from_slice(&5u32.to_be_bytes());
        table_blte.extend_from_slice(&4u32.to_be_bytes());
        table_blte.extend_from_slice(&[0u8; 16]);
        table_blte.extend_from_slice(b"NWDC5");
        table_blte.extend_from_slice(b"E1234");

        let mut storage = memory_storage_with_table(super::AREA_TABLE.file_data_id, table_blte);
        let decode_check = |bytes: &[u8]| -> Result<super::Decoded<Vec<u8>>, super::Wdc5Errors> {
            Ok(super::Decoded {
                rows: vec![bytes.to_vec()],
                report: Wdc5Report {
                    table: "AreaTable",
                    layout_hash: 0,
                    header_rows: 1,
                    decoded_rows: 1,
                    copied_rows: 0,
                    skipped_encrypted_rows: 0,
                    skipped_encrypted_sections: 0,
                    skipped_encrypted_ids: Vec::new(),
                },
            })
        };

        let mut problems = Vec::new();
        let decoded = super::read_table(
            &mut storage,
            &super::AREA_TABLE,
            decode_check,
            &mut problems,
        )
        .unwrap()
        .unwrap();
        assert!(problems.is_empty());
        assert_eq!(decoded.rows, vec![b"WDC5\0\0\0\0".to_vec()]);
    }
}
