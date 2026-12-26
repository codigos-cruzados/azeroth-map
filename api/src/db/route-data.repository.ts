import type pg from "pg";
import type {
  CatalogInnkeeperDto,
  CatalogTaxiNodeDto,
  Faction,
  RouteImportInfo,
} from "../services/route-data.types.js";

/** Supported display language for localized catalog names. */
export type CatalogLang = "en" | "es";

/** SQL of the route-data tables the API reads. */
export interface RouteDataRepository {
  /**
   * Read the `route_imports` row with the largest `imported_at`.
   *
   * @returns The row, or null when the table is empty.
   * @throws Error when the query fails.
   */
  latestImport(): Promise<RouteImportInfo | null>;

  /**
   * Find which of the given flight node ids exist.
   *
   * @param ids - Candidate `taxi_nodes` ids.
   * @returns The subset present in `taxi_nodes`; empty without a query when `ids` is empty.
   * @throws Error when the query fails.
   */
  existingTaxiNodeIds(ids: readonly number[]): Promise<Set<number>>;

  /**
   * Read the innkeeper row of an NPC id.
   *
   * @param npcId - NPC id.
   * @returns The innkeeper, or null when absent.
   * @throws Error when the query fails.
   */
  innkeeper(npcId: number): Promise<CatalogInnkeeperDto | null>;

  /**
   * Read the flight nodes usable by a faction, ordered by id.
   *
   * When `lang` is `"en"`, enriches names from matching `map_points` rows (`layer = 'flights'`) via exact
   * `taxi_node_id` or world-yard spatial match, falling back to `taxi_nodes.name`.
   *
   * @param factionBit - `1` for Alliance, `2` for Horde.
   * @param lang - Optional display language (`"en"` or `"es"`).
   * @returns The nodes whose `faction_mask` holds the bit.
   * @throws Error when the query fails.
   */
  catalogTaxiNodes(factionBit: 1 | 2, lang?: CatalogLang): Promise<CatalogTaxiNodeDto[]>;

  /**
   * Read the innkeepers of a faction plus the neutral ones, ordered by NPC id.
   *
   * @param faction - Requested faction.
   * @returns The innkeepers.
   * @throws Error when the query fails.
   */
  catalogInnkeepers(faction: Faction): Promise<CatalogInnkeeperDto[]>;
}

interface RouteImportRow {
  generation: string;
  build: string;
  curated_version: number;
  curated_revision: number;
  imported_at: Date;
}

interface TaxiNodeRow {
  id: number;
  name: string;
  map_id: number;
  x_yd: number;
  y_yd: number;
  z_yd: number;
  faction_mask: number;
  on_grid: boolean;
}

interface InnkeeperRow {
  npc_id: number;
  name: string;
  faction: Faction | "neutral";
  map_id: number;
  x_yd: number;
  y_yd: number;
  area_name?: string | null;
}

/**
 * Map an innkeeper row to its DTO.
 *
 * @param row - Database row.
 * @returns The DTO.
 */
function toInnkeeper(row: InnkeeperRow): CatalogInnkeeperDto {
  const dto: CatalogInnkeeperDto = {
    npcId: row.npc_id,
    name: row.name,
    faction: row.faction,
    mapId: row.map_id,
    x: row.x_yd,
    y: row.y_yd,
  };
  if (typeof row.area_name === "string" && row.area_name.length > 0) {
    dto.areaName = row.area_name;
  }
  return dto;
}

/**
 * Create the repository of the route-data tables.
 *
 * @param pool - The shared connection pool.
 * @returns The repository.
 */
export function createRouteDataRepository(pool: pg.Pool): RouteDataRepository {
  return {
    async latestImport() {
      const result = await pool.query<RouteImportRow>(
        `SELECT generation, build, curated_version, curated_revision, imported_at
           FROM route_imports
          ORDER BY imported_at DESC
          LIMIT 1`,
      );
      const row = result.rows[0];
      if (row === undefined) {
        return null;
      }
      return {
        generation: row.generation,
        build: row.build,
        curatedVersion: row.curated_version,
        curatedRevision: row.curated_revision,
        importedAt: row.imported_at.toISOString(),
      };
    },

    async existingTaxiNodeIds(ids) {
      if (ids.length === 0) {
        return new Set<number>();
      }
      const result = await pool.query<{ id: number }>(`SELECT id FROM taxi_nodes WHERE id = ANY($1::int[])`, [
        [...ids],
      ]);
      return new Set(result.rows.map((row) => row.id));
    },

    async innkeeper(npcId) {
      const result = await pool.query<InnkeeperRow>(
        `SELECT ri.npc_id, ri.name, ri.faction, ri.map_id, ri.x_yd, ri.y_yd, a.name AS area_name
           FROM route_innkeepers ri
           LEFT JOIN LATERAL (
             SELECT mp.meta->>'zone_id' AS zone_id_text
               FROM map_points mp
              WHERE mp.layer = 'services'
                AND mp.npc_id = ri.npc_id
                AND mp.map_id = ri.map_id
                AND mp.meta ? 'zone_id'
              ORDER BY mp.id
              LIMIT 1
           ) mp_zone ON true
           LEFT JOIN areas a
             ON a.id = CASE
                         WHEN mp_zone.zone_id_text ~ '^[0-9]+$' THEN mp_zone.zone_id_text::int
                         ELSE NULL
                       END
          WHERE ri.npc_id = $1`,
        [npcId],
      );
      const row = result.rows[0];
      return row === undefined ? null : toInnkeeper(row);
    },

    async catalogTaxiNodes(factionBit, lang) {
      const sql =
        lang === "en"
          ? `SELECT tn.id,
                    COALESCE(NULLIF(mp_en.label, ''), tn.name) AS name,
                    tn.map_id, tn.x_yd, tn.y_yd, tn.z_yd, tn.faction_mask, tn.on_grid
               FROM taxi_nodes tn
               LEFT JOIN maps m ON m.id = tn.map_id
               LEFT JOIN LATERAL (
                 SELECT mp.label
                   FROM map_points mp
                  WHERE mp.layer = 'flights'
                    AND mp.map_id = tn.map_id
                    AND (
                      mp.meta->>'taxi_node_id' = tn.id::text
                      OR (
                        m.world_x IS NOT NULL
                        AND m.world_y IS NOT NULL
                        AND (
                          power(((ST_X(mp.geom) + 180.0) / 360.0) * 68266.66666666667 - ((32.0 + m.world_x) * 533.3333333333334 - tn.y_yd), 2)
                          + power(((1.0 - ln(tan(radians(GREATEST(-85.0511287798066, LEAST(85.0511287798066, ST_Y(mp.geom))))) + 1.0 / cos(radians(GREATEST(-85.0511287798066, LEAST(85.0511287798066, ST_Y(mp.geom)))))) / pi()) / 2.0) * 68266.66666666667 - ((32.0 + m.world_y) * 533.3333333333334 - tn.x_yd), 2)
                        ) <= 62500.0
                      )
                    )
                  ORDER BY
                    CASE WHEN mp.meta->>'taxi_node_id' = tn.id::text THEN 0 ELSE 1 END,
                    CASE
                      WHEN m.world_x IS NOT NULL AND m.world_y IS NOT NULL THEN
                        power(((ST_X(mp.geom) + 180.0) / 360.0) * 68266.66666666667 - ((32.0 + m.world_x) * 533.3333333333334 - tn.y_yd), 2)
                        + power(((1.0 - ln(tan(radians(GREATEST(-85.0511287798066, LEAST(85.0511287798066, ST_Y(mp.geom))))) + 1.0 / cos(radians(GREATEST(-85.0511287798066, LEAST(85.0511287798066, ST_Y(mp.geom)))))) / pi()) / 2.0) * 68266.66666666667 - ((32.0 + m.world_y) * 533.3333333333334 - tn.x_yd), 2)
                      ELSE 1e18
                    END,
                    mp.id
                  LIMIT 1
               ) mp_en ON true
              WHERE (tn.faction_mask & $1) <> 0
              ORDER BY tn.id`
          : `SELECT id, name, map_id, x_yd, y_yd, z_yd, faction_mask, on_grid
               FROM taxi_nodes
              WHERE (faction_mask & $1) <> 0
              ORDER BY id`;
      const result = await pool.query<TaxiNodeRow>(sql, [factionBit]);
      return result.rows.map((row) => ({
        id: row.id,
        name: row.name,
        mapId: row.map_id,
        x: row.x_yd,
        y: row.y_yd,
        z: row.z_yd,
        factionMask: row.faction_mask,
        onGrid: row.on_grid,
      }));
    },

    async catalogInnkeepers(faction) {
      const result = await pool.query<InnkeeperRow>(
        `SELECT ri.npc_id, ri.name, ri.faction, ri.map_id, ri.x_yd, ri.y_yd, a.name AS area_name
           FROM route_innkeepers ri
           LEFT JOIN LATERAL (
             SELECT mp.meta->>'zone_id' AS zone_id_text
               FROM map_points mp
              WHERE mp.layer = 'services'
                AND mp.npc_id = ri.npc_id
                AND mp.map_id = ri.map_id
                AND mp.meta ? 'zone_id'
              ORDER BY mp.id
              LIMIT 1
           ) mp_zone ON true
           LEFT JOIN areas a
             ON a.id = CASE
                         WHEN mp_zone.zone_id_text ~ '^[0-9]+$' THEN mp_zone.zone_id_text::int
                         ELSE NULL
                       END
          WHERE ri.faction IN ($1, 'neutral')
          ORDER BY ri.npc_id`,
        [faction],
      );
      return result.rows.map(toInnkeeper);
    },
  };
}
