import type { Pool } from "pg";
import type { LayerName } from "./layers.repo.js";

/** Supported search text-configuration languages. */
export type SearchLang = "es" | "en";

/** Database row returned by the search repository. */
export interface SearchResultRow {
  readonly id: number;
  readonly layer: LayerName;
  readonly kind: string;
  readonly icon: string;
  readonly map_id: number;
  readonly npc_id: number | null;
  readonly label: string;
  readonly sublabel: string | null;
  readonly category: string | null;
  readonly service_kind: string | null;
  readonly faction: string | null;
  readonly rank: number | null;
  readonly lng: number;
  readonly lat: number;
  readonly score: number;
}

/** Read-only repository for full-text and fuzzy search across map points and NPCs. */
export interface SearchRepository {
  /**
   * Search map points and linked NPCs using localised full-text search and trigram similarity.
   *
   * @param query - Trimmed non-empty search query.
   * @param lang - Text search configuration language (`es` or `en`).
   * @param limit - Maximum number of rows to return (`1..100`).
   * @returns Ranked matching rows ordered by descending score.
   */
  search(query: string, lang: SearchLang, limit: number): Promise<SearchResultRow[]>;
}

/**
 * Build the static Postgres search SQL for a fixed text search configuration and generated tsvector column.
 *
 * @param regconfig - PostgreSQL text search configuration name (`spanish` or `english`).
 * @param tsvColumn - Generated tsvector column name (`search_tsv_es` or `search_tsv_en`).
 * @returns Parameterised SQL query expecting `[$1 = query, $2 = limit]`.
 */
function buildSearchSql(regconfig: "spanish" | "english", tsvColumn: "search_tsv_es" | "search_tsv_en"): string {
  const isSpanish = regconfig === "spanish";
  const labelExpr = isSpanish
    ? `CASE
        WHEN mp.layer = 'flights' THEN COALESCE(NULLIF(flights_es.name, ''), mp.label)
        WHEN mp.layer = 'transport' THEN COALESCE(NULLIF(transport_es.route_name_es, ''), NULLIF(transport_es.stop_name_es, ''), mp.label)
        ELSE mp.label
      END AS label`
    : "mp.label";
  const localizedJoins = isSpanish
    ? `
    LEFT JOIN maps m ON m.id = mp.map_id AND mp.layer IN ('flights', 'transport')
    LEFT JOIN LATERAL (
      SELECT tn.name
        FROM taxi_nodes tn
       WHERE mp.layer = 'flights'
         AND tn.map_id = mp.map_id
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
         tn.id
       LIMIT 1
    ) flights_es ON true
    LEFT JOIN LATERAL (
      SELECT tr.name_es AS route_name_es, ts.name_es AS stop_name_es
        FROM transport_stops ts
        JOIN transport_routes tr ON tr.key = ts.route_key
       WHERE mp.layer = 'transport'
         AND ts.map_id = mp.map_id
         AND m.world_x IS NOT NULL
         AND m.world_y IS NOT NULL
         AND (
           power(((ST_X(mp.geom) + 180.0) / 360.0) * 68266.66666666667 - ((32.0 + m.world_x) * 533.3333333333334 - ts.y_yd), 2)
           + power(((1.0 - ln(tan(radians(GREATEST(-85.0511287798066, LEAST(85.0511287798066, ST_Y(mp.geom))))) + 1.0 / cos(radians(GREATEST(-85.0511287798066, LEAST(85.0511287798066, ST_Y(mp.geom)))))) / pi()) / 2.0) * 68266.66666666667 - ((32.0 + m.world_y) * 533.3333333333334 - ts.x_yd), 2)
         ) <= 62500.0
       ORDER BY
         power(((ST_X(mp.geom) + 180.0) / 360.0) * 68266.66666666667 - ((32.0 + m.world_x) * 533.3333333333334 - ts.y_yd), 2)
         + power(((1.0 - ln(tan(radians(GREATEST(-85.0511287798066, LEAST(85.0511287798066, ST_Y(mp.geom))))) + 1.0 / cos(radians(GREATEST(-85.0511287798066, LEAST(85.0511287798066, ST_Y(mp.geom)))))) / pi()) / 2.0) * 68266.66666666667 - ((32.0 + m.world_y) * 533.3333333333334 - ts.x_yd), 2),
         ts.route_key,
         ts.stop_index
       LIMIT 1
    ) transport_es ON true`
    : "";
  return `
    WITH params AS (
      SELECT
        lower(public.immutable_unaccent($1)) AS norm_q,
        replace(
          replace(
            replace(lower(public.immutable_unaccent($1)), '\\', '\\\\'),
            '%',
            '\\%'
          ),
          '_',
          '\\_'
        ) AS like_q,
        coalesce(
          nullif(websearch_to_tsquery('${regconfig}', public.immutable_unaccent($1)), ''::tsquery),
          plainto_tsquery('${regconfig}', public.immutable_unaccent($1))
        ) AS tsq
    )
    SELECT
      mp.id::int AS id,
      mp.layer,
      mp.kind,
      mp.icon,
      mp.map_id,
      mp.npc_id,
      ${labelExpr},
      mp.sublabel,
      n.category,
      n.service_kind,
      n.faction,
      n.rank,
      ST_X(mp.geom)::float8 AS lng,
      ST_Y(mp.geom)::float8 AS lat,
      (
        GREATEST(
          CASE WHEN params.tsq <> ''::tsquery THEN ts_rank_cd(mp.${tsvColumn}, params.tsq) ELSE 0 END,
          CASE WHEN n.id IS NOT NULL AND params.tsq <> ''::tsquery THEN ts_rank_cd(n.${tsvColumn}, params.tsq) ELSE 0 END
        ) * 2.0
        + GREATEST(
          similarity(mp.search_text_norm, params.norm_q),
          coalesce(similarity(n.search_text_norm, params.norm_q), 0)
        )
        + CASE
          WHEN lower(public.immutable_unaccent(mp.label)) = params.norm_q THEN 3.0
          WHEN n.id IS NOT NULL AND lower(public.immutable_unaccent(n.name)) = params.norm_q THEN 2.8
          WHEN mp.search_text_norm LIKE params.like_q || '%' ESCAPE '\\' THEN 1.5
          WHEN n.id IS NOT NULL AND n.search_text_norm LIKE params.like_q || '%' ESCAPE '\\' THEN 1.2
          ELSE 0.0
        END
      )::float8 AS score
    FROM map_points mp
    LEFT JOIN npcs n ON n.id = mp.npc_id${localizedJoins}
    CROSS JOIN params
    WHERE
      (params.tsq <> ''::tsquery AND (mp.${tsvColumn} @@ params.tsq OR (n.id IS NOT NULL AND n.${tsvColumn} @@ params.tsq)))
      OR mp.search_text_norm % params.norm_q
      OR (n.id IS NOT NULL AND n.search_text_norm % params.norm_q)
      OR mp.search_text_norm LIKE '%' || params.like_q || '%' ESCAPE '\\'
      OR (n.id IS NOT NULL AND n.search_text_norm LIKE '%' || params.like_q || '%' ESCAPE '\\')
    ORDER BY score DESC, mp.id ASC
    LIMIT $2
  `;
}

/** Static SQL statement for Spanish full-text + trigram search. */
export const SEARCH_SQL_ES = buildSearchSql("spanish", "search_tsv_es");

/** Static SQL statement for English full-text + trigram search. */
export const SEARCH_SQL_EN = buildSearchSql("english", "search_tsv_en");

/**
 * Create a Postgres-backed {@link SearchRepository}.
 *
 * @param pool - Active Postgres connection pool.
 * @returns Configured repository instance.
 */
export function createSearchRepo(pool: Pool): SearchRepository {
  return {
    async search(query: string, lang: SearchLang, limit: number): Promise<SearchResultRow[]> {
      const sql = lang === "es" ? SEARCH_SQL_ES : SEARCH_SQL_EN;
      const result = await pool.query<SearchResultRow>(sql, [query, limit]);
      return result.rows;
    },
  };
}
