//! The `npcs` and `map_points` tables: NPC metadata and the typed map points. Port of the database part of
//! `importer/src/wowmap_import/npcs.py` (`upsert_npcs_and_points`).

use postgres::types::{ToSql, Type};
use tracing::info_span;

use super::{DbError, connect, ensure_tables, to_i32, to_i64};
use wowread::addon_questiedb::NpcRecord;

/// Table check of the `npcs` write. Python raises `MigrationMissingError` with this text when either table is missing.
const NPCS_TABLES_CHECK: &str = "SELECT to_regclass('public.npcs') IS NOT NULL AND to_regclass('public.map_points') IS NOT NULL";

/// Message raised when `npcs` or `map_points` is missing.
const NPCS_MISSING_MESSAGE: &str = "npcs/map_points tables missing; run DB migrations first.";

/// Insert-or-update of one `npcs` row, keyed by the creature entry id.
const UPSERT_NPC_SQL: &str = "
                    INSERT INTO npcs (id, name, subname, faction, category, service_kind, rank, npc_flags, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now())
                    ON CONFLICT (id) DO UPDATE SET
                        name = EXCLUDED.name,
                        subname = EXCLUDED.subname,
                        faction = EXCLUDED.faction,
                        category = EXCLUDED.category,
                        service_kind = EXCLUDED.service_kind,
                        rank = EXCLUDED.rank,
                        npc_flags = EXCLUDED.npc_flags,
                        updated_at = now()
                    ";

/// Insert of one `map_points` row. The point is stored as a WGS 84 point (`x` is the longitude, `y` the latitude).
const INSERT_POINT_SQL: &str = "
                    INSERT INTO map_points (layer, kind, icon, map_id, npc_id, label, sublabel, meta, geom, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8::jsonb, ST_SetSRID(ST_MakePoint($9, $10), 4326), now())
                    ";

/// A spatial point of the `map_points` table, ready to insert.
///
/// The Python importer's `MapPointRecord`. Its `meta` is a JSON object stored as `jsonb`.
#[derive(Debug, Clone, PartialEq)]
pub struct MapPointRecord {
    /// Layer key, for example `services` or `flights`.
    pub layer: String,
    /// Point kind.
    pub kind: String,
    /// Icon key.
    pub icon: String,
    /// Map the point is on.
    pub map_id: i32,
    /// The NPC the point belongs to, if any.
    pub npc_id: Option<i32>,
    /// Label shown on the map.
    pub label: String,
    /// Optional second line of the label.
    pub sublabel: Option<String>,
    /// Extra properties, stored as `jsonb`.
    pub meta: serde_json::Map<String, serde_json::Value>,
    /// Longitude (x) in the map's WGS 84 frame.
    pub lng: f64,
    /// Latitude (y) in the map's WGS 84 frame.
    pub lat: f64,
}

impl From<&bakers::points::MapPoint> for MapPointRecord {
    /// Converts a decoded point into its database row.
    ///
    /// # Arguments
    ///
    /// * `point` - The decoded point.
    ///
    /// # Returns
    ///
    /// The row, with the map id narrowed to `i32` (row ids are well inside that range).
    fn from(point: &bakers::points::MapPoint) -> Self {
        Self {
            layer: point.layer.clone(),
            kind: point.kind.clone(),
            icon: point.icon.clone(),
            map_id: i32::try_from(point.map_id).unwrap_or(i32::MAX),
            npc_id: point.npc_id,
            label: point.label.clone(),
            sublabel: point.sublabel.clone(),
            meta: point.meta.clone(),
            lng: point.lng,
            lat: point.lat,
        }
    }
}

/// Upserts NPC rows and replaces the imported map points in one transaction.
///
/// NPCs are upserted by id. Before the points are inserted, every row of each imported layer is deleted, as the Python
/// importer does, so a repeated run does not duplicate them; the `user` layer is never touched. The connection string is never logged.
///
/// # Arguments
///
/// * `database_url` - The Postgres connection string (`DATABASE_URL`).
/// * `npcs` - The NPCs to upsert.
/// * `points` - The map points to insert.
///
/// # Returns
///
/// The number of NPCs and the number of points written.
///
/// # Errors
///
/// Returns [`DbError::MigrationMissing`] when `npcs` or `map_points` does not exist, [`DbError::Value`] when an id, rank or
/// flag does not fit its column, [`DbError::Connect`] when the connection fails, and [`DbError::Statement`] when a
/// statement fails. Nothing is written on error.
pub fn upsert_npcs_and_points(
    database_url: &str,
    npcs: &[NpcRecord],
    points: &[MapPointRecord],
) -> Result<(usize, usize), DbError> {
    let _span = info_span!(
        "db",
        operation = "upsert_npcs_and_points",
        table = "npcs,map_points"
    )
    .entered();
    let mut client = connect(database_url)?;
    let mut transaction = client.transaction().map_err(DbError::Statement)?;
    ensure_tables(&mut transaction, NPCS_TABLES_CHECK, NPCS_MISSING_MESSAGE)?;

    if !npcs.is_empty() {
        let statement = transaction
            .prepare_typed(
                UPSERT_NPC_SQL,
                &[
                    Type::INT4,
                    Type::TEXT,
                    Type::TEXT,
                    Type::TEXT,
                    Type::TEXT,
                    Type::TEXT,
                    Type::INT4,
                    Type::INT8,
                ],
            )
            .map_err(DbError::Statement)?;
        for npc in npcs {
            let id = to_i32("npcs.id", npc.id)?;
            let rank = to_i32("npcs.rank", npc.rank)?;
            let npc_flags = to_i64("npcs.npc_flags", npc.npc_flags)?;
            let subname: Option<&str> = npc.subname.as_deref();
            let service_kind: Option<&str> = npc.service_kind;
            let params: [&(dyn ToSql + Sync); 8] = [
                &id,
                &npc.name,
                &subname,
                &npc.faction,
                &npc.category,
                &service_kind,
                &rank,
                &npc_flags,
            ];
            transaction
                .execute(&statement, &params)
                .map_err(DbError::Statement)?;
        }
    }

    if !points.is_empty() {
        let mut layers: Vec<String> = points
            .iter()
            .filter(|point| point.layer != "user")
            .map(|point| point.layer.clone())
            .collect();
        layers.sort();
        layers.dedup();
        if !layers.is_empty() {
            transaction
                .execute("DELETE FROM map_points WHERE layer = ANY($1)", &[&layers])
                .map_err(DbError::Statement)?;
        }
        let statement = transaction
            .prepare_typed(
                INSERT_POINT_SQL,
                &[
                    Type::TEXT,
                    Type::TEXT,
                    Type::TEXT,
                    Type::INT4,
                    Type::INT4,
                    Type::TEXT,
                    Type::TEXT,
                    Type::TEXT,
                    Type::FLOAT8,
                    Type::FLOAT8,
                ],
            )
            .map_err(DbError::Statement)?;
        for point in points {
            let meta = serde_json::to_string(&point.meta).map_err(|error| DbError::Value {
                field: "map_points.meta",
                value: error.to_string(),
            })?;
            let sublabel: Option<&str> = point.sublabel.as_deref();
            let params: [&(dyn ToSql + Sync); 10] = [
                &point.layer,
                &point.kind,
                &point.icon,
                &point.map_id,
                &point.npc_id,
                &point.label,
                &sublabel,
                &meta,
                &point.lng,
                &point.lat,
            ];
            transaction
                .execute(&statement, &params)
                .map_err(DbError::Statement)?;
        }
    }

    transaction.commit().map_err(DbError::Statement)?;
    Ok((npcs.len(), points.len()))
}
