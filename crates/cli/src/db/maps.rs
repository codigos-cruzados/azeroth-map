//! The `maps` table: the row a terrain run writes, and the `imported_at` touch that buildings, foliage, liquids and DEM
//! runs make. Port of `importer/src/wowmap_import/maps_db.py`.

use postgres::types::{ToSql, Type};
use tracing::info_span;

use super::{DbError, connect, ensure_tables};

/// Table check of the `maps` write. The message is the Python importer's `MigrationMissingError` text.
const MAPS_TABLE_CHECK: &str = "SELECT to_regclass('public.maps') IS NOT NULL";

/// Message raised when the `maps` table is missing.
const MAPS_MISSING_MESSAGE: &str =
    "table public.maps does not exist: run `mise run up` first so the API applies db/migrations";

/// Column check for migration 008 (`maps.display_baseline_z`).
const DISPLAY_BASELINE_COLUMN_CHECK: &str = "SELECT EXISTS (
    SELECT 1
    FROM information_schema.columns
    WHERE table_schema = 'public'
      AND table_name = 'maps'
      AND column_name = 'display_baseline_z'
)";

/// Message raised when migration 008 (`maps.display_baseline_z`) is missing.
const DISPLAY_BASELINE_MISSING_MESSAGE: &str = "column maps.display_baseline_z does not exist: run `mise run up` first so the API applies db/migrations";

/// Insert-or-update of one `maps` row. Column order matches the Python `UPSERT_SQL`; `imported_at` is `now()` on every
/// write.
const UPSERT_MAP_SQL: &str = "INSERT INTO maps (
    id, internal_name, build, min_zoom, max_zoom, tile_size,
    adt_min_x, adt_max_x, adt_min_y, adt_max_y, world_x, world_y, display_baseline_z, imported_at
) VALUES (
    $1, $2, $3, $4, $5, $6,
    $7, $8, $9, $10, $11, $12, $13, now()
)
ON CONFLICT (id) DO UPDATE SET
    internal_name = EXCLUDED.internal_name,
    build = EXCLUDED.build,
    min_zoom = EXCLUDED.min_zoom,
    max_zoom = EXCLUDED.max_zoom,
    tile_size = EXCLUDED.tile_size,
    adt_min_x = EXCLUDED.adt_min_x,
    adt_max_x = EXCLUDED.adt_max_x,
    adt_min_y = EXCLUDED.adt_min_y,
    adt_max_y = EXCLUDED.adt_max_y,
    world_x = EXCLUDED.world_x,
    world_y = EXCLUDED.world_y,
    display_baseline_z = EXCLUDED.display_baseline_z,
    imported_at = now()";

/// Updates `display_baseline_z` on an existing `maps` row only when the value differs.
const UPDATE_DISPLAY_BASELINE_SQL: &str = "UPDATE maps SET display_baseline_z = $1 WHERE id = $2 AND display_baseline_z IS DISTINCT FROM $3";

/// Refreshes `imported_at` of an existing `maps` row. A missing row is not inserted.
const TOUCH_MAP_SQL: &str = "UPDATE maps SET imported_at = now() WHERE id = $1";

/// One row of the `maps` table, as the importer writes it.
#[derive(Debug, Clone, PartialEq)]
pub struct MapRow {
    /// Map id, the primary key.
    pub id: i32,
    /// Internal name, for example `azeroth`.
    pub internal_name: String,
    /// Client build the row was read from.
    pub build: String,
    /// Lowest tile zoom of the world pyramid.
    pub min_zoom: i32,
    /// Highest tile zoom of the world pyramid.
    pub max_zoom: i32,
    /// Tile side in pixels.
    pub tile_size: i32,
    /// Smallest ADT column of the map.
    pub adt_min_x: i32,
    /// Largest ADT column of the map.
    pub adt_max_x: i32,
    /// Smallest ADT row of the map.
    pub adt_min_y: i32,
    /// Largest ADT row of the map.
    pub adt_max_y: i32,
    /// Offset of the map's ADT (0, 0) on the world grid, in ADTs, column.
    pub world_x: i32,
    /// Offset of the map's ADT (0, 0) on the world grid, in ADTs, row.
    pub world_y: i32,
    /// Display altitude baseline in yards subtracted when baking terrain and overlays.
    pub display_baseline_z: f64,
}

/// Bounding box of ADT coordinates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdtBounds {
    /// Smallest ADT column.
    pub min_x: i32,
    /// Largest ADT column.
    pub max_x: i32,
    /// Smallest ADT row.
    pub min_y: i32,
    /// Largest ADT row.
    pub max_y: i32,
}

/// Bounding box of a set of ADT coordinates, as the Python importer's `_bounds`.
///
/// The terrain run passes the ADT `(x, y)` of every base tile it wrote. The importer then uses `(0, 0, 0, 0)` when the set
/// is empty, which is [`AdtBounds::default`].
///
/// # Arguments
///
/// * `tiles` - ADT coordinates as `(column, row)`.
///
/// # Returns
///
/// The bounds, or `None` when `tiles` is empty.
pub fn adt_bounds(tiles: impl IntoIterator<Item = (i32, i32)>) -> Option<AdtBounds> {
    let mut iter = tiles.into_iter();
    let (first_x, first_y) = iter.next()?;
    let mut bounds = AdtBounds {
        min_x: first_x,
        max_x: first_x,
        min_y: first_y,
        max_y: first_y,
    };
    for (x, y) in iter {
        bounds.min_x = bounds.min_x.min(x);
        bounds.max_x = bounds.max_x.max(x);
        bounds.min_y = bounds.min_y.min(y);
        bounds.max_y = bounds.max_y.max(y);
    }
    Some(bounds)
}

/// Verifies that migration 008 (`maps.display_baseline_z`) is applied before writing.
///
/// # Arguments
///
/// * `transaction` - Open Postgres transaction.
///
/// # Errors
///
/// Returns [`DbError::MigrationMissing`] when the column is absent, and [`DbError::Statement`] on query failure.
pub(crate) fn require_display_baseline_column(
    transaction: &mut postgres::Transaction<'_>,
) -> Result<(), DbError> {
    ensure_tables(
        transaction,
        DISPLAY_BASELINE_COLUMN_CHECK,
        DISPLAY_BASELINE_MISSING_MESSAGE,
    )
}

/// Sets `maps.display_baseline_z` from [`bakers::world::LAYOUT`] on every existing row whose value differs.
///
/// Absent rows are never inserted. Uses `IS DISTINCT FROM` so repeating the call updates 0 rows.
///
/// # Arguments
///
/// * `transaction` - Open Postgres transaction (caller checks migration 008).
///
/// # Returns
///
/// Number of `maps` rows updated.
///
/// # Errors
///
/// Returns [`DbError::Value`] when a map id does not fit `i32` and [`DbError::Statement`] on SQL failure.
pub(crate) fn sync_display_baselines(
    transaction: &mut postgres::Transaction<'_>,
) -> Result<usize, DbError> {
    let mut updated = 0_usize;
    for placement in bakers::world::LAYOUT {
        let baseline = placement.min_terrain_z.unwrap_or(0.0);
        let map_id = super::to_i32("maps.id", i128::from(placement.map_id))?;
        let count = transaction
            .execute(
                UPDATE_DISPLAY_BASELINE_SQL,
                &[&baseline, &map_id, &baseline],
            )
            .map_err(DbError::Statement)?;
        updated += usize::try_from(count).unwrap_or(0);
    }
    Ok(updated)
}

/// Inserts the `maps` row of a map, or updates it when it exists.
///
/// The Python importer calls this after a terrain run with no failed tiles. The connection string is never logged.
///
/// # Arguments
///
/// * `database_url` - The Postgres connection string (`DATABASE_URL`).
/// * `row` - The row to write.
///
/// # Errors
///
/// Returns [`DbError::MigrationMissing`] when the `maps` table or `display_baseline_z` column does not exist,
/// [`DbError::Connect`] when the connection fails, and [`DbError::Statement`] when a statement fails. Nothing is
/// written on error.
pub fn upsert_map(database_url: &str, row: &MapRow) -> Result<(), DbError> {
    let _span = info_span!("db", operation = "upsert_map", table = "maps").entered();
    let mut client = connect(database_url)?;
    let mut transaction = client.transaction().map_err(DbError::Statement)?;
    ensure_tables(&mut transaction, MAPS_TABLE_CHECK, MAPS_MISSING_MESSAGE)?;
    require_display_baseline_column(&mut transaction)?;
    let statement = transaction
        .prepare_typed(
            UPSERT_MAP_SQL,
            &[
                Type::INT4,
                Type::TEXT,
                Type::TEXT,
                Type::INT4,
                Type::INT4,
                Type::INT4,
                Type::INT4,
                Type::INT4,
                Type::INT4,
                Type::INT4,
                Type::INT4,
                Type::INT4,
                Type::FLOAT8,
            ],
        )
        .map_err(DbError::Statement)?;
    let params: [&(dyn ToSql + Sync); 13] = [
        &row.id,
        &row.internal_name,
        &row.build,
        &row.min_zoom,
        &row.max_zoom,
        &row.tile_size,
        &row.adt_min_x,
        &row.adt_max_x,
        &row.adt_min_y,
        &row.adt_max_y,
        &row.world_x,
        &row.world_y,
        &row.display_baseline_z,
    ];
    transaction
        .execute(&statement, &params)
        .map_err(DbError::Statement)?;
    transaction.commit().map_err(DbError::Statement)
}

/// Sets `imported_at = now()` on an existing `maps` row, so that browser cache-busted URLs (`?v=`) change.
///
/// A map with no row yet is left alone: nothing is inserted and `false` is returned.
///
/// # Arguments
///
/// * `database_url` - The Postgres connection string (`DATABASE_URL`).
/// * `map_id` - The map whose row is touched.
///
/// # Returns
///
/// `true` when an existing row was updated, `false` when no row has that id.
///
/// # Errors
///
/// Returns [`DbError::MigrationMissing`] when the `maps` table does not exist, [`DbError::Connect`] when the connection
/// fails, and [`DbError::Statement`] when a statement fails.
pub fn touch_map_imported_at(database_url: &str, map_id: i32) -> Result<bool, DbError> {
    let _span = info_span!("db", operation = "touch_map_imported_at", table = "maps").entered();
    let mut client = connect(database_url)?;
    let mut transaction = client.transaction().map_err(DbError::Statement)?;
    ensure_tables(&mut transaction, MAPS_TABLE_CHECK, MAPS_MISSING_MESSAGE)?;
    let updated = transaction
        .execute(TOUCH_MAP_SQL, &[&map_id])
        .map_err(DbError::Statement)?;
    transaction.commit().map_err(DbError::Statement)?;
    Ok(updated > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adt_bounds_of_no_tiles_is_none() {
        assert_eq!(adt_bounds(std::iter::empty()), None);
    }

    #[test]
    fn adt_bounds_of_one_tile_is_that_tile() {
        let bounds = adt_bounds([(3, 7)]).expect("one tile has bounds");
        assert_eq!(
            bounds,
            AdtBounds {
                min_x: 3,
                max_x: 3,
                min_y: 7,
                max_y: 7
            }
        );
    }

    #[test]
    fn adt_bounds_spans_all_tiles_including_negative_coordinates() {
        let bounds = adt_bounds([(2, 5), (-4, 1), (9, -3), (0, 0)]).expect("tiles have bounds");
        assert_eq!(
            bounds,
            AdtBounds {
                min_x: -4,
                max_x: 9,
                min_y: -3,
                max_y: 5
            }
        );
    }
}
