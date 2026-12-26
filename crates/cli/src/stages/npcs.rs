//! The `npcs` stage: decodes the QuestieDB Forever NPCs, their service spawns, the OpenMap flight nodes and the boat and
//! zeppelin terminals, and upserts the NPCs and the map points into Postgres.
//!
//! Port of `run_npcs_import` in `importer/src/wowmap_import/npcs.py` and the pure point builders in `points.py`. The
//! Lua parsers and the coordinate projection live in [`bakers::points`]; the DB2 table in `wowread::db2_tables`.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use bakers::points::{
    MapPoint, ZoneResolver, build_service_points, load_zone_resolver, parse_flight_data_lua,
    parse_places_transports_lua,
};
use clap::Args;
use wowread::addon_questiedb::NpcRecord;
use wowread::db2_tables::{decode_ui_map_assignments, index_zone_assignments};
use wowread::listfile::Listfile;

use crate::addons::questiedb::{load_npcs_with_spawns, read_text, resolve_addon_path};
use crate::db::npcs::{MapPointRecord, upsert_npcs_and_points};
use crate::error::CliError;
use crate::fs_io::{LISTFILE_NAME, ensure_listfile};
use crate::install::open_install;
use crate::settings::Settings;
use crate::telemetry::outgoing_headers;

/// Client path of the DB2 table the service points need.
const UIMAP_ASSIGNMENT_PATH: &str = "dbfilesclient/uimapassignment.db2";

/// Categories kept when enemies are not included: services and flight masters.
const SERVICE_CATEGORIES: [&str; 2] = ["service", "flight_master"];

/// Flags of the `npcs` subcommand.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct NpcsArgs {
    /// Skip writing NPC rows to Postgres.
    #[arg(long)]
    pub no_db: bool,
    /// Include normal, elite, rare and boss NPCs in addition to services and flight masters.
    #[arg(long)]
    pub include_enemies: bool,
    /// Also append the JSON log lines to this file. Unlike the other subcommands, this flag has no environment default.
    #[arg(long, value_name = "PATH")]
    pub log_file: Option<PathBuf>,
}

/// Counters of one `npcs` run, the Python importer's summary dictionary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NpcsSummary {
    /// NPCs decoded from the TOC, before any filter.
    pub decoded: usize,
    /// NPCs kept by the category filter (all of them with `include_enemies`).
    pub selected: usize,
    /// NPCs written to the database; 0 when `--no-db` is set.
    pub upserted: usize,
    /// Flight master points decoded.
    pub flights: usize,
    /// Boat and zeppelin terminals decoded.
    pub transports: usize,
    /// Service NPC spawn points decoded.
    pub services: usize,
    /// Map points written to the database.
    pub points_inserted: usize,
}

/// Decodes the QuestieDB NPCs and the OpenMap points, and writes them when `write_db` is set.
///
/// The selection keeps the `service` and `flight_master` categories unless `include_enemies` is set. The
/// `npcs.summary` event carries every counter.
///
/// # Arguments
///
/// * `settings` - The run settings: the install root and the connection string when writing.
/// * `write_db` - Whether to write the NPC and point rows (`!--no-db`).
/// * `include_enemies` - Whether to keep the non-service categories as well.
///
/// # Returns
///
/// The counters of the run.
///
/// # Errors
///
/// Returns [`CliError::Import`] when `QuestieDB_Forever.toc` is missing or is not UTF-8, [`CliError::Io`] when a file
/// cannot be read, [`CliError::Read`] when an entry or the DB2 table fails to decode, and [`CliError::Import`] carrying
/// the database message when the write fails.
pub fn run_npcs_import(
    settings: &Settings,
    write_db: bool,
    include_enemies: bool,
) -> Result<NpcsSummary, CliError> {
    let (all, spawns_by_npc) = load_npcs_with_spawns(&settings.wow_root)?;
    let decoded = all.len();
    let selected: Vec<NpcRecord> = if include_enemies {
        all
    } else {
        all.into_iter()
            .filter(|npc| SERVICE_CATEGORIES.contains(&npc.category))
            .collect()
    };
    let selected_count = selected.len();

    let flight_path = resolve_addon_path(
        &settings.wow_root,
        &["OpenMap", "Data", "Forever", "FlightData.lua"],
    );
    let flight_points = if flight_path.is_file() {
        parse_flight_data_lua(&read_text(&flight_path)?)
    } else {
        tracing::warn!(event = "npcs.flights_missing", path = %flight_path.display());
        Vec::new()
    };
    let places_path = resolve_addon_path(
        &settings.wow_root,
        &["OpenMap", "Data", "Forever", "Places.lua"],
    );
    let transport_points = if places_path.is_file() {
        parse_places_transports_lua(&read_text(&places_path)?)
    } else {
        tracing::warn!(event = "npcs.places_missing", path = %places_path.display());
        Vec::new()
    };

    let area_path = resolve_addon_path(
        &settings.wow_root,
        &[
            "QuestieDB",
            "support",
            "Forever",
            "Zones",
            "areaIdToUiMapId.lua",
        ],
    );
    let subzone_path = resolve_addon_path(
        &settings.wow_root,
        &[
            "QuestieDB",
            "support",
            "Forever",
            "Zones",
            "subZoneToParentZone.lua",
        ],
    );
    let has_casc = settings.wow_root.join(".build.info").is_file();
    let mut service_points = Vec::new();
    if area_path.is_file() && subzone_path.is_file() && has_casc {
        let resolver: ZoneResolver =
            load_zone_resolver(&read_text(&area_path)?, &read_text(&subzone_path)?);
        let allowed: BTreeSet<i64> = bakers::world::LAYOUT
            .iter()
            .map(|placement| i64::from(placement.map_id))
            .collect();
        let (mut storage, _build) = open_install(&settings.wow_root, &settings.wow_product)?;
        let fdid = resolve_uimap_db2_fdid(settings)?;
        let raw = storage.read_fdid(fdid)?;
        let decoded = decode_ui_map_assignments(&raw)
            .map_err(|error| CliError::Read(wowread::WowReadError::Table(error)))?;
        let assignments = index_zone_assignments(&decoded.rows, Some(&allowed));
        service_points = build_service_points(&selected, &spawns_by_npc, &resolver, &assignments);
    } else {
        tracing::warn!(
            event = "npcs.services_skipped",
            area_map = area_path.is_file(),
            subzone = subzone_path.is_file(),
            casc = has_casc,
        );
    }

    let mut all_points: Vec<MapPoint> = Vec::new();
    all_points.extend(flight_points);
    all_points.extend(transport_points);
    all_points.extend(service_points);
    let flights = all_points
        .iter()
        .filter(|point| point.layer == "flights")
        .count();
    let transports = all_points
        .iter()
        .filter(|point| point.layer == "transport")
        .count();
    let services = all_points
        .iter()
        .filter(|point| point.layer == "services")
        .count();

    let mut upserted = 0usize;
    let mut points_inserted = 0usize;
    if write_db {
        if let Some(database_url) = settings.database_url.as_deref() {
            let records: Vec<MapPointRecord> =
                all_points.iter().map(MapPointRecord::from).collect();
            let (npcs_written, points_written) =
                upsert_npcs_and_points(database_url, &selected, &records)?;
            upserted = npcs_written;
            points_inserted = points_written;
        }
    }

    tracing::info!(
        event = "npcs.summary",
        decoded = decoded as u64,
        selected = selected_count as u64,
        upserted = upserted as u64,
        flights = flights as u64,
        transports = transports as u64,
        services = services as u64,
        points_inserted = points_inserted as u64,
    );
    Ok(NpcsSummary {
        decoded,
        selected: selected_count,
        upserted,
        flights,
        transports,
        services,
        points_inserted,
    })
}

/// Resolves the `UiMapAssignment.db2` `FileDataID` from the community listfile.
///
/// The client build moves FileDataIDs between patches, so the path is the source of truth; a missing entry is a hard
/// error instead of a silent fallback.
///
/// # Arguments
///
/// * `settings` - Environment settings; the listfile lives in `cache_dir`.
///
/// # Returns
///
/// The `FileDataID` of `dbfilesclient/uimapassignment.db2`.
///
/// # Errors
///
/// Returns [`CliError::Http`] when the listfile download fails, [`CliError::Io`] when the cache cannot be read, and
/// [`CliError::Import`] when the listfile has no entry for the table.
fn resolve_uimap_db2_fdid(settings: &Settings) -> Result<u32, CliError> {
    let cache_file = settings.cache_dir.join("listfile").join(LISTFILE_NAME);
    let path = ensure_listfile(&cache_file, &outgoing_headers())?;
    let bytes = fs::read(&path).map_err(|source| CliError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let listfile = Listfile::parse(&bytes, |lowered| lowered.ends_with("uimapassignment.db2"));
    listfile.fdid_of(UIMAP_ASSIGNMENT_PATH).ok_or_else(|| {
        CliError::Import(format!(
            "the community listfile has no {UIMAP_ASSIGNMENT_PATH} entry"
        ))
    })
}
