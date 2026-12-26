//! Postgres loader for migration 006 route-data tables and M1 innkeepers.
//!
//! Port of the database half of `importer/src/wowmap_import/route_data_db.py`. Every table delete (children before
//! parents), insert (parents before children), `route_imports` upsert, and `maps.display_baseline_z` sync runs in one
//! Postgres transaction.

use std::collections::{BTreeMap, BTreeSet};

use bakers::coords::lng_lat_to_client_xy;
use postgres::Transaction;
use postgres::types::{ToSql, Type};
use routedata::curated::{HubFaction, RouteFaction, RouteKind};
use routedata::index::RouteIndex;
use routedata::settings::LevelSource;
use routedata::snapshot::{FactionSource, HubSource, ImportSummary, Snapshot};
use tracing::info_span;
use wowread::addon_questiedb::NpcFlag;

use super::maps::{require_display_baseline_column, sync_display_baselines};
use super::{DbError, connect, ensure_tables, to_i32, to_i64};

/// Table check for migration 006 (`public.route_imports`).
const ROUTE_IMPORTS_CHECK: &str = "SELECT to_regclass('public.route_imports') IS NOT NULL";

/// Error message matching `route_data_db.py` when migration 006 is missing.
const ROUTE_IMPORTS_MISSING_MESSAGE: &str =
    "table public.route_imports does not exist: apply migration 006 before running route-data-db";

/// Child-before-parent delete order for replacing one generation cleanly.
const DELETE_STATEMENTS: &[&str] = &[
    "DELETE FROM taxi_path_points",
    "DELETE FROM taxi_paths",
    "DELETE FROM taxi_nodes",
    "DELETE FROM transport_hops",
    "DELETE FROM transport_stops",
    "DELETE FROM transport_routes",
    "DELETE FROM areas",
    "DELETE FROM elevators",
    "DELETE FROM route_constants",
    "DELETE FROM route_innkeepers",
];

const INSERT_TAXI_NODES_SQL: &str = "
INSERT INTO taxi_nodes (
    id, map_id, name, x_yd, y_yd, z_yd, raw_flags, faction_mask, faction_source, on_grid
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
";

const INSERT_TAXI_PATHS_SQL: &str = "
INSERT INTO taxi_paths (
    id, from_node_id, to_node_id, cost_copper, fare_is_estimated, length_yd, stop_delay_s, delay_is_estimated
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
";

const INSERT_TAXI_PATH_POINTS_SQL: &str = "
INSERT INTO taxi_path_points (
    path_id, node_index, map_id, x_yd, y_yd, z_yd, flags, delay_s
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
";

const INSERT_AREAS_SQL: &str = "
INSERT INTO areas (
    id, map_id, parent_id, name, faction_group_mask, flags0, flags1,
    min_level, max_level, level_source, level_is_estimated, level_from_area_id,
    hub_faction, hub_source, hub_from_area_id, is_sanctuary
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
";

const INSERT_TRANSPORT_ROUTES_SQL: &str = "
INSERT INTO transport_routes (
    key, kind, name_en, name_es, faction, fare_copper, fare_is_estimated, min_level, taxi_path_id
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
";

const INSERT_TRANSPORT_STOPS_SQL: &str = "
INSERT INTO transport_stops (
    route_key, stop_key, stop_index, map_id, x_yd, y_yd, z_yd, board_radius_yd, name_en, name_es, on_grid
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
";

const INSERT_TRANSPORT_HOPS_SQL: &str = "
INSERT INTO transport_hops (
    route_key, from_stop, to_stop, ride_s, ride_is_estimated, wait_s, wait_is_estimated
) VALUES ($1, $2, $3, $4, $5, $6, $7)
";

const INSERT_ELEVATORS_SQL: &str = "
INSERT INTO elevators (
    link_id, key, geometry_hash, name_en, name_es, map_id,
    bottom_x_yd, bottom_y_yd, bottom_z_yd, top_x_yd, top_y_yd, top_z_yd,
    radius_yd, bidirectional, ride_s, ride_is_estimated, wait_s, wait_is_estimated
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)
";

const INSERT_ROUTE_CONSTANTS_SQL: &str = "
INSERT INTO route_constants (name, value, is_estimated)
VALUES ($1, $2, $3)
";

const INSERT_ROUTE_INNKEEPERS_SQL: &str = "
INSERT INTO route_innkeepers (npc_id, name, faction, map_id, x_yd, y_yd, spawn_count)
VALUES ($1, $2, $3, $4, $5, $6, $7)
";

const UPSERT_ROUTE_IMPORTS_SQL: &str = "
INSERT INTO route_imports (
    generation, build, curated_version, curated_revision, snapshot_sha256, summary, imported_at
) VALUES ($1, $2, $3, $4, $5, $6::text::jsonb, now())
ON CONFLICT (generation) DO UPDATE SET
    build = EXCLUDED.build,
    curated_version = EXCLUDED.curated_version,
    curated_revision = EXCLUDED.curated_revision,
    snapshot_sha256 = EXCLUDED.snapshot_sha256,
    summary = EXCLUDED.summary,
    imported_at = now()
";

const SELECT_INNKEEPERS_SQL: &str = "
SELECT n.id, n.name, n.faction, mp.map_id, ST_X(mp.geom), ST_Y(mp.geom)
FROM npcs n
JOIN map_points mp ON mp.npc_id = n.id
WHERE n.category = 'service'
  AND (n.npc_flags & $1) <> 0
  AND mp.layer = 'services'
";

/// One raw service spawn row read from `npcs` joined with `map_points`.
#[derive(Debug, Clone, PartialEq)]
pub struct RawInnkeeperSpawn {
    /// Creature entry id.
    pub npc_id: i32,
    /// Display name.
    pub name: String,
    /// Normalized faction string.
    pub faction: String,
    /// Numeric map id of this spawn.
    pub map_id: i32,
    /// Longitude in degrees (`EPSG:4326`).
    pub lng: f64,
    /// Latitude in degrees (`EPSG:4326`).
    pub lat: f64,
}

/// One innkeeper bind point ready to insert into `route_innkeepers`.
#[derive(Debug, Clone, PartialEq)]
pub struct InnkeeperRow {
    /// Creature entry id.
    pub npc_id: i32,
    /// Display name.
    pub name: String,
    /// Normalized faction (`alliance`, `horde`, or `neutral`).
    pub faction: String,
    /// Map id of the chosen spawn.
    pub map_id: i32,
    /// Client world north/south coordinate in yards.
    pub x_yd: f64,
    /// Client world west/east coordinate in yards.
    pub y_yd: f64,
    /// Total placed spawns for this NPC (`>= 1`).
    pub spawn_count: i32,
}

/// Outcome returned by [`load_generation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDataDbStats {
    /// Row counts written per table name.
    pub rows: BTreeMap<String, usize>,
    /// Number of innkeepers inserted.
    pub innkeepers: usize,
    /// Number of innkeepers skipped because none of their spawns sit on a placed map.
    pub innkeepers_unplaced: usize,
    /// Number of existing `maps` rows whose `display_baseline_z` changed.
    pub display_baselines: usize,
}

/// Deterministically selects one innkeeper row per NPC from joined `npcs` / `map_points` spawns.
///
/// Picks the spawn with the smallest `(map_id, x_yd, y_yd)` after converting `(lng, lat)` to client yards, and counts
/// NPCs with zero placed spawns in the returned `unplaced` count.
///
/// # Arguments
///
/// * `raw_spawns` - Joined rows from `SELECT_INNKEEPERS_SQL`.
///
/// # Returns
///
/// `(selected_rows_sorted_by_npc_id, unplaced_npc_count)`.
#[must_use]
pub fn select_innkeepers_from_rows(raw_spawns: &[RawInnkeeperSpawn]) -> (Vec<InnkeeperRow>, usize) {
    let mut all_ids = BTreeSet::new();
    let mut meta: BTreeMap<i32, (String, String)> = BTreeMap::new();
    let mut placed: BTreeMap<i32, Vec<(i32, f64, f64)>> = BTreeMap::new();

    for spawn in raw_spawns {
        all_ids.insert(spawn.npc_id);
        meta.entry(spawn.npc_id)
            .or_insert_with(|| (spawn.name.clone(), spawn.faction.clone()));
        let Ok(map_id_u32) = u32::try_from(spawn.map_id) else {
            continue;
        };
        let Ok((x_yd, y_yd)) = lng_lat_to_client_xy(map_id_u32, spawn.lng, spawn.lat) else {
            continue;
        };
        placed
            .entry(spawn.npc_id)
            .or_default()
            .push((spawn.map_id, x_yd, y_yd));
    }

    let mut selected = Vec::new();
    let mut unplaced = 0_usize;
    for npc_id in all_ids {
        let Some(spawns) = placed.get(&npc_id).filter(|list| !list.is_empty()) else {
            unplaced += 1;
            continue;
        };
        let Some(&(best_map_id, best_x, best_y)) = spawns.iter().min_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| a.2.total_cmp(&b.2))
        }) else {
            unplaced += 1;
            continue;
        };
        let (name, faction) = meta.remove(&npc_id).unwrap_or_default();
        let spawn_count = i32::try_from(spawns.len()).unwrap_or(i32::MAX);
        selected.push(InnkeeperRow {
            npc_id,
            name,
            faction,
            map_id: best_map_id,
            x_yd: best_x,
            y_yd: best_y,
            spawn_count,
        });
    }
    (selected, unplaced)
}

/// Replaces all migration 006 route-data tables, upserts `route_imports`, and syncs `maps.display_baseline_z` in one
/// Postgres transaction.
///
/// # Arguments
///
/// * `database_url` - Postgres connection string (`DATABASE_URL`, never logged).
/// * `index` - Validated route index.
/// * `snapshot` - Validated route snapshot matching `index`.
///
/// # Returns
///
/// Inserted row counts, innkeeper counts, and updated baseline count.
///
/// # Errors
///
/// Returns [`DbError::MigrationMissing`] when migration 006 or 008 is absent, [`DbError::Value`] on integer overflow,
/// [`DbError::Connect`] on connection failure, and [`DbError::Statement`] on SQL error.
pub fn load_generation(
    database_url: &str,
    index: &RouteIndex,
    snapshot: &Snapshot,
) -> Result<RouteDataDbStats, DbError> {
    let _span = info_span!("db", operation = "load_route_data", table = "route_imports").entered();
    let mut client = connect(database_url)?;
    let mut tx = client.transaction().map_err(DbError::Statement)?;
    ensure_tables(&mut tx, ROUTE_IMPORTS_CHECK, ROUTE_IMPORTS_MISSING_MESSAGE)?;
    require_display_baseline_column(&mut tx)?;

    let raw_spawns = query_innkeeper_spawns(&mut tx)?;
    let (innkeepers, innkeepers_unplaced) = select_innkeepers_from_rows(&raw_spawns);

    for delete_sql in DELETE_STATEMENTS {
        tx.execute(*delete_sql, &[]).map_err(DbError::Statement)?;
    }

    let mut rows = BTreeMap::new();
    rows.insert(
        "taxi_nodes".to_owned(),
        insert_taxi_nodes(&mut tx, snapshot)?,
    );
    rows.insert(
        "taxi_paths".to_owned(),
        insert_taxi_paths(&mut tx, snapshot)?,
    );
    rows.insert(
        "taxi_path_points".to_owned(),
        insert_taxi_path_points(&mut tx, snapshot)?,
    );
    rows.insert("areas".to_owned(), insert_areas(&mut tx, snapshot)?);
    rows.insert(
        "transport_routes".to_owned(),
        insert_transport_routes(&mut tx, snapshot)?,
    );
    rows.insert(
        "transport_stops".to_owned(),
        insert_transport_stops(&mut tx, snapshot)?,
    );
    rows.insert(
        "transport_hops".to_owned(),
        insert_transport_hops(&mut tx, snapshot)?,
    );
    rows.insert("elevators".to_owned(), insert_elevators(&mut tx, snapshot)?);
    rows.insert(
        "route_constants".to_owned(),
        insert_route_constants(&mut tx, snapshot)?,
    );
    let innkeeper_count = insert_innkeepers(&mut tx, &innkeepers)?;
    rows.insert("route_innkeepers".to_owned(), innkeeper_count);
    upsert_route_import(&mut tx, index, &snapshot.summary)?;
    rows.insert("route_imports".to_owned(), 1);

    let display_baselines = sync_display_baselines(&mut tx)?;
    tx.commit().map_err(DbError::Statement)?;

    Ok(RouteDataDbStats {
        rows,
        innkeepers: innkeeper_count,
        innkeepers_unplaced,
        display_baselines,
    })
}

/// Reads joined innkeeper spawn candidates inside the active transaction.
fn query_innkeeper_spawns(tx: &mut Transaction<'_>) -> Result<Vec<RawInnkeeperSpawn>, DbError> {
    let flag = to_i64("npcs.npc_flags", NpcFlag::INNKEEPER)?;
    let result_rows = tx
        .query(SELECT_INNKEEPERS_SQL, &[&flag])
        .map_err(DbError::Statement)?;
    let mut spawns = Vec::with_capacity(result_rows.len());
    for row in result_rows {
        spawns.push(RawInnkeeperSpawn {
            npc_id: row.try_get(0).map_err(DbError::Statement)?,
            name: row.try_get(1).map_err(DbError::Statement)?,
            faction: row.try_get(2).map_err(DbError::Statement)?,
            map_id: row.try_get(3).map_err(DbError::Statement)?,
            lng: row.try_get(4).map_err(DbError::Statement)?,
            lat: row.try_get(5).map_err(DbError::Statement)?,
        });
    }
    Ok(spawns)
}

/// Inserts `taxi_nodes`.
fn insert_taxi_nodes(tx: &mut Transaction<'_>, snapshot: &Snapshot) -> Result<usize, DbError> {
    if snapshot.taxi_nodes.is_empty() {
        return Ok(0);
    }
    let stmt = tx
        .prepare_typed(
            INSERT_TAXI_NODES_SQL,
            &[
                Type::INT4,
                Type::INT4,
                Type::TEXT,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::INT8,
                Type::INT2,
                Type::TEXT,
                Type::BOOL,
            ],
        )
        .map_err(DbError::Statement)?;
    for node in &snapshot.taxi_nodes {
        let id = to_i32("taxi_nodes.id", i128::from(node.id))?;
        let map_id = to_i32("taxi_nodes.map_id", i128::from(node.map_id))?;
        let raw_flags = i64::from(node.raw_flags);
        let faction_mask = i16::from(node.faction_mask);
        let faction_source = faction_source_name(node.faction_source);
        let params: [&(dyn ToSql + Sync); 10] = [
            &id,
            &map_id,
            &node.name,
            &node.x,
            &node.y,
            &node.z,
            &raw_flags,
            &faction_mask,
            &faction_source,
            &node.on_grid,
        ];
        tx.execute(&stmt, &params).map_err(DbError::Statement)?;
    }
    Ok(snapshot.taxi_nodes.len())
}

/// Inserts `taxi_paths`.
fn insert_taxi_paths(tx: &mut Transaction<'_>, snapshot: &Snapshot) -> Result<usize, DbError> {
    if snapshot.taxi_paths.is_empty() {
        return Ok(0);
    }
    let stmt = tx
        .prepare_typed(
            INSERT_TAXI_PATHS_SQL,
            &[
                Type::INT4,
                Type::INT4,
                Type::INT4,
                Type::INT8,
                Type::BOOL,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::BOOL,
            ],
        )
        .map_err(DbError::Statement)?;
    for path in &snapshot.taxi_paths {
        let id = to_i32("taxi_paths.id", i128::from(path.id))?;
        let from_id = to_i32("taxi_paths.from_node_id", i128::from(path.from))?;
        let to_id = to_i32("taxi_paths.to_node_id", i128::from(path.to))?;
        let cost = to_i64("taxi_paths.cost_copper", i128::from(path.cost_copper))?;
        let params: [&(dyn ToSql + Sync); 8] = [
            &id,
            &from_id,
            &to_id,
            &cost,
            &path.fare_is_estimated,
            &path.length_yd,
            &path.stop_delay_s,
            &path.delay_is_estimated,
        ];
        tx.execute(&stmt, &params).map_err(DbError::Statement)?;
    }
    Ok(snapshot.taxi_paths.len())
}

/// Inserts `taxi_path_points`.
fn insert_taxi_path_points(
    tx: &mut Transaction<'_>,
    snapshot: &Snapshot,
) -> Result<usize, DbError> {
    let total: usize = snapshot.taxi_paths.iter().map(|p| p.points.len()).sum();
    if total == 0 {
        return Ok(0);
    }
    let stmt = tx
        .prepare_typed(
            INSERT_TAXI_PATH_POINTS_SQL,
            &[
                Type::INT4,
                Type::INT4,
                Type::INT4,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::INT8,
                Type::FLOAT8,
            ],
        )
        .map_err(DbError::Statement)?;
    for path in &snapshot.taxi_paths {
        let path_id = to_i32("taxi_path_points.path_id", i128::from(path.id))?;
        for (idx, pt) in path.points.iter().enumerate() {
            let node_index = to_i32("taxi_path_points.node_index", idx as i128)?;
            let map_id = to_i32("taxi_path_points.map_id", i128::from(pt.map_id))?;
            let flags = i64::from(pt.flags);
            let params: [&(dyn ToSql + Sync); 8] = [
                &path_id,
                &node_index,
                &map_id,
                &pt.x,
                &pt.y,
                &pt.z,
                &flags,
                &pt.delay_s,
            ];
            tx.execute(&stmt, &params).map_err(DbError::Statement)?;
        }
    }
    Ok(total)
}

/// Inserts `areas`.
fn insert_areas(tx: &mut Transaction<'_>, snapshot: &Snapshot) -> Result<usize, DbError> {
    if snapshot.areas.is_empty() {
        return Ok(0);
    }
    let stmt = tx
        .prepare_typed(
            INSERT_AREAS_SQL,
            &[
                Type::INT4,
                Type::INT4,
                Type::INT4,
                Type::TEXT,
                Type::INT2,
                Type::INT8,
                Type::INT8,
                Type::INT2,
                Type::INT2,
                Type::TEXT,
                Type::BOOL,
                Type::INT4,
                Type::TEXT,
                Type::TEXT,
                Type::INT4,
                Type::BOOL,
            ],
        )
        .map_err(DbError::Statement)?;
    for area in &snapshot.areas {
        let id = to_i32("areas.id", i128::from(area.id))?;
        let map_id = to_i32("areas.map_id", i128::from(area.map_id))?;
        let parent_id = to_i32("areas.parent_id", i128::from(area.parent_id))?;
        let faction_mask = i16::try_from(area.faction_group_mask).map_err(|_| DbError::Value {
            field: "areas.faction_group_mask",
            value: area.faction_group_mask.to_string(),
        })?;
        let flags0 = i64::from(area.flags[0]);
        let flags1 = i64::from(area.flags[1]);
        let min_level = area.min_level.map(i16::from);
        let max_level = area.max_level.map(i16::from);
        let level_source = level_source_name(area.level_source);
        let level_from = area
            .level_from_area_id
            .map(|v| to_i32("areas.level_from_area_id", i128::from(v)))
            .transpose()?;
        let hub_faction = area.hub_faction.map(hub_faction_name);
        let hub_source = hub_source_name(area.hub_source);
        let hub_from = area
            .hub_from_area_id
            .map(|v| to_i32("areas.hub_from_area_id", i128::from(v)))
            .transpose()?;
        let params: [&(dyn ToSql + Sync); 16] = [
            &id,
            &map_id,
            &parent_id,
            &area.name,
            &faction_mask,
            &flags0,
            &flags1,
            &min_level,
            &max_level,
            &level_source,
            &area.level_is_estimated,
            &level_from,
            &hub_faction,
            &hub_source,
            &hub_from,
            &area.is_sanctuary,
        ];
        tx.execute(&stmt, &params).map_err(DbError::Statement)?;
    }
    Ok(snapshot.areas.len())
}

/// Inserts `transport_routes`.
fn insert_transport_routes(
    tx: &mut Transaction<'_>,
    snapshot: &Snapshot,
) -> Result<usize, DbError> {
    if snapshot.transport_routes.is_empty() {
        return Ok(0);
    }
    let stmt = tx
        .prepare_typed(
            INSERT_TRANSPORT_ROUTES_SQL,
            &[
                Type::TEXT,
                Type::TEXT,
                Type::TEXT,
                Type::TEXT,
                Type::TEXT,
                Type::INT8,
                Type::BOOL,
                Type::INT2,
                Type::INT4,
            ],
        )
        .map_err(DbError::Statement)?;
    for route in &snapshot.transport_routes {
        let kind = route_kind_name(route.kind);
        let faction = route_faction_name(route.faction);
        let fare = to_i64(
            "transport_routes.fare_copper",
            i128::from(route.fare_copper),
        )?;
        let min_level = route.min_level.map(i16::from);
        let taxi_path_id = route
            .taxi_path_id
            .map(|v| to_i32("transport_routes.taxi_path_id", i128::from(v)))
            .transpose()?;
        let params: [&(dyn ToSql + Sync); 9] = [
            &route.key,
            &kind,
            &route.names.en,
            &route.names.es,
            &faction,
            &fare,
            &route.fare_is_estimated,
            &min_level,
            &taxi_path_id,
        ];
        tx.execute(&stmt, &params).map_err(DbError::Statement)?;
    }
    Ok(snapshot.transport_routes.len())
}

/// Inserts `transport_stops`.
fn insert_transport_stops(tx: &mut Transaction<'_>, snapshot: &Snapshot) -> Result<usize, DbError> {
    let total: usize = snapshot
        .transport_routes
        .iter()
        .map(|r| r.stops.len())
        .sum();
    if total == 0 {
        return Ok(0);
    }
    let stmt = tx
        .prepare_typed(
            INSERT_TRANSPORT_STOPS_SQL,
            &[
                Type::TEXT,
                Type::TEXT,
                Type::INT4,
                Type::INT4,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::TEXT,
                Type::TEXT,
                Type::BOOL,
            ],
        )
        .map_err(DbError::Statement)?;
    for route in &snapshot.transport_routes {
        for (idx, stop) in route.stops.iter().enumerate() {
            let stop_index = to_i32("transport_stops.stop_index", idx as i128)?;
            let map_id = to_i32("transport_stops.map_id", i128::from(stop.map_id))?;
            let params: [&(dyn ToSql + Sync); 11] = [
                &route.key,
                &stop.key,
                &stop_index,
                &map_id,
                &stop.x,
                &stop.y,
                &stop.z,
                &stop.board_radius_yd,
                &stop.names.en,
                &stop.names.es,
                &stop.on_grid,
            ];
            tx.execute(&stmt, &params).map_err(DbError::Statement)?;
        }
    }
    Ok(total)
}

/// Inserts `transport_hops`.
fn insert_transport_hops(tx: &mut Transaction<'_>, snapshot: &Snapshot) -> Result<usize, DbError> {
    let total: usize = snapshot.transport_routes.iter().map(|r| r.hops.len()).sum();
    if total == 0 {
        return Ok(0);
    }
    let stmt = tx
        .prepare_typed(
            INSERT_TRANSPORT_HOPS_SQL,
            &[
                Type::TEXT,
                Type::TEXT,
                Type::TEXT,
                Type::FLOAT8,
                Type::BOOL,
                Type::FLOAT8,
                Type::BOOL,
            ],
        )
        .map_err(DbError::Statement)?;
    for route in &snapshot.transport_routes {
        for hop in &route.hops {
            let params: [&(dyn ToSql + Sync); 7] = [
                &route.key,
                &hop.from,
                &hop.to,
                &hop.ride_s,
                &hop.ride_is_estimated,
                &hop.wait_s,
                &hop.wait_is_estimated,
            ];
            tx.execute(&stmt, &params).map_err(DbError::Statement)?;
        }
    }
    Ok(total)
}

/// Inserts `elevators`.
fn insert_elevators(tx: &mut Transaction<'_>, snapshot: &Snapshot) -> Result<usize, DbError> {
    if snapshot.elevators.is_empty() {
        return Ok(0);
    }
    let stmt = tx
        .prepare_typed(
            INSERT_ELEVATORS_SQL,
            &[
                Type::INT4,
                Type::TEXT,
                Type::TEXT,
                Type::TEXT,
                Type::TEXT,
                Type::INT4,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::BOOL,
                Type::FLOAT8,
                Type::BOOL,
                Type::FLOAT8,
                Type::BOOL,
            ],
        )
        .map_err(DbError::Statement)?;
    for elev in &snapshot.elevators {
        let link_id = to_i32("elevators.link_id", i128::from(elev.link_id))?;
        let map_id = to_i32("elevators.map_id", i128::from(elev.map_id))?;
        let params: [&(dyn ToSql + Sync); 18] = [
            &link_id,
            &elev.key,
            &elev.geometry_hash,
            &elev.names.en,
            &elev.names.es,
            &map_id,
            &elev.bottom[0],
            &elev.bottom[1],
            &elev.bottom[2],
            &elev.top[0],
            &elev.top[1],
            &elev.top[2],
            &elev.radius_yd,
            &elev.bidirectional,
            &elev.ride_s,
            &elev.ride_is_estimated,
            &elev.wait_s,
            &elev.wait_is_estimated,
        ];
        tx.execute(&stmt, &params).map_err(DbError::Statement)?;
    }
    Ok(snapshot.elevators.len())
}

/// Inserts `route_constants`.
fn insert_route_constants(tx: &mut Transaction<'_>, snapshot: &Snapshot) -> Result<usize, DbError> {
    let constants = &snapshot.constants;
    let entries: [(&str, f64, bool); 6] = [
        (
            "flight_speed_yd_s",
            constants.flight_speed_yd_s.value,
            constants.flight_speed_yd_s.is_estimated,
        ),
        (
            "hearthstone_cast_s",
            constants.hearthstone_cast_s.value,
            constants.hearthstone_cast_s.is_estimated,
        ),
        (
            "board_s",
            constants.board_s.value,
            constants.board_s.is_estimated,
        ),
        (
            "alight_s",
            constants.alight_s.value,
            constants.alight_s.is_estimated,
        ),
        (
            "flight_connect_s",
            constants.flight_connect_s.value,
            constants.flight_connect_s.is_estimated,
        ),
        (
            "remount_s",
            constants.remount_s.value,
            constants.remount_s.is_estimated,
        ),
    ];
    let stmt = tx
        .prepare_typed(
            INSERT_ROUTE_CONSTANTS_SQL,
            &[Type::TEXT, Type::FLOAT8, Type::BOOL],
        )
        .map_err(DbError::Statement)?;
    for (name, value, is_estimated) in entries {
        tx.execute(&stmt, &[&name, &value, &is_estimated])
            .map_err(DbError::Statement)?;
    }
    Ok(entries.len())
}

/// Inserts `route_innkeepers`.
fn insert_innkeepers(
    tx: &mut Transaction<'_>,
    innkeepers: &[InnkeeperRow],
) -> Result<usize, DbError> {
    if innkeepers.is_empty() {
        return Ok(0);
    }
    let stmt = tx
        .prepare_typed(
            INSERT_ROUTE_INNKEEPERS_SQL,
            &[
                Type::INT4,
                Type::TEXT,
                Type::TEXT,
                Type::INT4,
                Type::FLOAT8,
                Type::FLOAT8,
                Type::INT4,
            ],
        )
        .map_err(DbError::Statement)?;
    for row in innkeepers {
        let params: [&(dyn ToSql + Sync); 7] = [
            &row.npc_id,
            &row.name,
            &row.faction,
            &row.map_id,
            &row.x_yd,
            &row.y_yd,
            &row.spawn_count,
        ];
        tx.execute(&stmt, &params).map_err(DbError::Statement)?;
    }
    Ok(innkeepers.len())
}

/// Upserts `route_imports` with the canonical summary JSON.
fn upsert_route_import(
    tx: &mut Transaction<'_>,
    index: &RouteIndex,
    summary: &ImportSummary,
) -> Result<(), DbError> {
    let curated_version = to_i32(
        "route_imports.curated_version",
        i128::from(index.curated_version),
    )?;
    let curated_revision = to_i32(
        "route_imports.curated_revision",
        i128::from(index.curated_revision),
    )?;
    let summary_json = serde_json::json!({
        "adtsGridded": summary.adts_gridded,
        "adtsUnreadable": summary.adts_unreadable,
        "areas": summary.areas,
        "areasByLevelSource": summary.areas_by_level_source,
        "areasEncrypted": summary.areas_encrypted,
        "elevators": summary.elevators,
        "hubsAlliance": summary.hubs_alliance,
        "hubsHorde": summary.hubs_horde,
        "taxiNodes": summary.taxi_nodes,
        "taxiNodesWithoutFaction": summary.taxi_nodes_without_faction,
        "taxiPaths": summary.taxi_paths,
        "taxiPathsDropped": summary.taxi_paths_dropped,
        "transportRoutes": summary.transport_routes,
    });
    let summary_text = serde_json::to_string(&summary_json).map_err(|error| DbError::Value {
        field: "route_imports.summary",
        value: error.to_string(),
    })?;
    let stmt = tx
        .prepare_typed(
            UPSERT_ROUTE_IMPORTS_SQL,
            &[
                Type::TEXT,
                Type::TEXT,
                Type::INT4,
                Type::INT4,
                Type::TEXT,
                Type::TEXT,
            ],
        )
        .map_err(DbError::Statement)?;
    tx.execute(
        &stmt,
        &[
            &index.generation,
            &index.build,
            &curated_version,
            &curated_revision,
            &index.snapshot.sha256,
            &summary_text,
        ],
    )
    .map_err(DbError::Statement)?;
    Ok(())
}

fn faction_source_name(value: FactionSource) -> &'static str {
    match value {
        FactionSource::Client => "client",
        FactionSource::Curated => "curated",
        FactionSource::None => "none",
    }
}

fn hub_source_name(value: HubSource) -> &'static str {
    match value {
        HubSource::FactionMask => "faction_mask",
        HubSource::Curated => "curated",
        HubSource::None => "none",
    }
}

fn hub_faction_name(value: HubFaction) -> &'static str {
    match value {
        HubFaction::Alliance => "alliance",
        HubFaction::Horde => "horde",
    }
}

fn level_source_name(value: Option<LevelSource>) -> &'static str {
    match value {
        None => "none",
        Some(LevelSource::Curated) => "curated",
        Some(LevelSource::ContentTuningArea) => "content_tuning_area",
        Some(LevelSource::ContentTuningUiMap) => "content_tuning_uimap",
        Some(LevelSource::ExplorationLevel) => "exploration_level",
        Some(LevelSource::QuestieNpcs) => "questie_npcs",
    }
}

fn route_kind_name(value: RouteKind) -> &'static str {
    match value {
        RouteKind::Boat => "boat",
        RouteKind::Zeppelin => "zeppelin",
        RouteKind::Tram => "tram",
        RouteKind::Portal => "portal",
        RouteKind::Crossing => "crossing",
    }
}

fn route_faction_name(value: RouteFaction) -> &'static str {
    match value {
        RouteFaction::Alliance => "alliance",
        RouteFaction::Horde => "horde",
        RouteFaction::Neutral => "neutral",
    }
}

#[cfg(test)]
mod tests {
    use bakers::coords::wow_to_lng_lat;

    use super::*;

    #[test]
    fn select_innkeepers_picks_min_coord_and_counts_unplaced() {
        let (empty_selected, empty_unplaced) = select_innkeepers_from_rows(&[]);
        assert!(empty_selected.is_empty());
        assert_eq!(empty_unplaced, 0);

        let (lng_m0_a, lat_m0_a) = wow_to_lng_lat(0, 100.0, 200.0).expect("map 0");
        let (lng_m0_b, lat_m0_b) = wow_to_lng_lat(0, 50.0, 300.0).expect("map 0");
        let (lng_m0_c, lat_m0_c) = wow_to_lng_lat(0, 50.0, 150.0).expect("map 0");
        let (lng_m1, lat_m1) = wow_to_lng_lat(1, 10.0, 10.0).expect("map 1");
        let raw = vec![
            RawInnkeeperSpawn {
                npc_id: 20,
                name: "B".to_owned(),
                faction: "alliance".to_owned(),
                map_id: 1,
                lng: lng_m1,
                lat: lat_m1,
            },
            RawInnkeeperSpawn {
                npc_id: 20,
                name: "B".to_owned(),
                faction: "alliance".to_owned(),
                map_id: 0,
                lng: lng_m0_a,
                lat: lat_m0_a,
            },
            RawInnkeeperSpawn {
                npc_id: 20,
                name: "B".to_owned(),
                faction: "alliance".to_owned(),
                map_id: 0,
                lng: lng_m0_b,
                lat: lat_m0_b,
            },
            // Same map_id and x_yd as B, smaller y_yd -> wins tie-break.
            RawInnkeeperSpawn {
                npc_id: 20,
                name: "B".to_owned(),
                faction: "alliance".to_owned(),
                map_id: 0,
                lng: lng_m0_c,
                lat: lat_m0_c,
            },
            // Mixed unplaced spawn on same NPC must be ignored without counting NPC as unplaced.
            RawInnkeeperSpawn {
                npc_id: 20,
                name: "B".to_owned(),
                faction: "alliance".to_owned(),
                map_id: -1,
                lng: 0.0,
                lat: 0.0,
            },
            RawInnkeeperSpawn {
                npc_id: 30,
                name: "Unplaced".to_owned(),
                faction: "neutral".to_owned(),
                map_id: 9999,
                lng: 0.0,
                lat: 0.0,
            },
            RawInnkeeperSpawn {
                npc_id: 40,
                name: "NegativeMap".to_owned(),
                faction: "horde".to_owned(),
                map_id: -5,
                lng: 0.0,
                lat: 0.0,
            },
        ];

        let (selected, unplaced) = select_innkeepers_from_rows(&raw);
        assert_eq!(unplaced, 2);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].npc_id, 20);
        assert_eq!(selected[0].map_id, 0);
        assert_eq!(selected[0].spawn_count, 4);
        assert!((selected[0].x_yd - 50.0).abs() < 0.001);
        assert!((selected[0].y_yd - 150.0).abs() < 0.001);
    }
}
