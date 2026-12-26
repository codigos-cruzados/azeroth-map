import pino from "pino";
import type { Pool } from "pg";
import { describe, expect, it, vi } from "vitest";
import {
  createSearchRepo,
  SEARCH_SQL_EN,
  SEARCH_SQL_ES,
  type SearchLang,
  type SearchRepository,
  type SearchResultRow,
} from "../src/repositories/search.repo.js";
import {
  createSearchService,
  DEFAULT_SEARCH_LANG,
  DEFAULT_SEARCH_LIMIT,
  InvalidSearchQueryError,
  MAX_SEARCH_QUERY_LENGTH,
} from "../src/services/search.service.js";

/**
 * Strip combining diacritics and lowercase a string to mirror PostgreSQL `lower(immutable_unaccent(...))` in unit tests.
 *
 * @param value - Input text.
 * @returns Accent-stripped lowercase string.
 */
function foldAccents(value: string): string {
  return value
    .normalize("NFD")
    .replace(/[\u0300-\u036f]/g, "")
    .toLowerCase();
}

/**
 * Create a fixture search row with optional overrides.
 *
 * @param overrides - Partial row fields to override defaults.
 * @returns Complete {@link SearchResultRow}.
 */
function makeRow(overrides: Partial<SearchResultRow> = {}): SearchResultRow {
  return {
    id: 1,
    layer: "services",
    kind: "vendor",
    icon: "vendor",
    map_id: 0,
    npc_id: 101,
    label: "Brother Danil",
    sublabel: "General Goods",
    category: "service",
    service_kind: "vendor",
    faction: "alliance",
    rank: 0,
    lng: 12.5,
    lat: -4.25,
    score: 3.5,
    ...overrides,
  };
}

describe("search.repo", () => {
  it("uses Spanish tsvector, unaccent, and pg_trgm SQL for lang=es", async () => {
    const query = vi.fn(() => Promise.resolve({ rows: [makeRow()] }));
    const pool = { query } as unknown as Pool;
    const repo = createSearchRepo(pool);

    const rows = await repo.search("Cañón", "es", 15);
    expect(rows).toHaveLength(1);
    expect(query).toHaveBeenCalledTimes(1);
    expect(query).toHaveBeenCalledWith(SEARCH_SQL_ES, ["Cañón", 15]);
    expect(SEARCH_SQL_ES).toContain("websearch_to_tsquery('spanish'");
    expect(SEARCH_SQL_ES).toContain("plainto_tsquery('spanish'");
    expect(SEARCH_SQL_ES).toContain("search_tsv_es");
    expect(SEARCH_SQL_ES).toContain("public.immutable_unaccent");
    expect(SEARCH_SQL_ES).toContain("similarity(");
    expect(SEARCH_SQL_ES).toContain("ts_rank_cd(");
    expect(SEARCH_SQL_ES).toContain("FROM taxi_nodes tn");
    expect(SEARCH_SQL_ES).toContain("FROM transport_stops ts");
    expect(SEARCH_SQL_ES).toContain("tr.name_es");
    expect(SEARCH_SQL_ES).toContain("ts.name_es");
  });

  it("uses English tsvector, unaccent, and pg_trgm SQL for lang=en", async () => {
    const query = vi.fn(() => Promise.resolve({ rows: [] }));
    const pool = { query } as unknown as Pool;
    const repo = createSearchRepo(pool);

    await repo.search("Stormwind", "en", 10);
    expect(query).toHaveBeenCalledWith(SEARCH_SQL_EN, ["Stormwind", 10]);
    expect(SEARCH_SQL_EN).toContain("websearch_to_tsquery('english'");
    expect(SEARCH_SQL_EN).toContain("plainto_tsquery('english'");
    expect(SEARCH_SQL_EN).toContain("search_tsv_en");
    expect(SEARCH_SQL_EN).not.toContain("taxi_nodes");
    expect(SEARCH_SQL_EN).not.toContain("transport_stops");
  });
});

describe("search.service", () => {
  const logger = pino({ level: "silent" });

  it("returns empty results without querying DB for empty or whitespace queries", async () => {
    const searchFn = vi.fn<SearchRepository["search"]>(() => Promise.resolve([]));
    const service = createSearchService({ search: searchFn }, logger);

    const emptyRes = await service.search({ query: "   ", lang: "es" });
    expect(emptyRes).toEqual({ query: "", lang: "es", results: [] });
    expect(searchFn).not.toHaveBeenCalled();

    const omittedRes = await service.search({});
    expect(omittedRes).toEqual({ query: "", lang: DEFAULT_SEARCH_LANG, results: [] });
    expect(searchFn).not.toHaveBeenCalled();
  });

  it("maps rows to camelCase DTOs and preserves descending rank order", async () => {
    const rows: SearchResultRow[] = [
      makeRow({ id: 10, label: "Goldshire", sublabel: "Elwynn Forest", score: 4.8 }),
      makeRow({ id: 20, label: "Goldshire Inn", sublabel: "Innkeeper", score: 2.9 }),
      makeRow({ id: 30, label: "Goldtooth", sublabel: "Rare", category: "rare", service_kind: null, score: 1.4 }),
    ];
    const searchFn = vi.fn<SearchRepository["search"]>(() => Promise.resolve(rows));
    const service = createSearchService({ search: searchFn }, logger);

    const response = await service.search({ query: "  Goldshire  ", lang: "en", limit: 5 });
    expect(searchFn).toHaveBeenCalledWith("Goldshire", "en", 5);
    expect(response.query).toBe("Goldshire");
    expect(response.lang).toBe("en");
    expect(response.results.map((r) => r.id)).toEqual([10, 20, 30]);
    expect(response.results[0]).toEqual({
      id: 10,
      layer: "services",
      kind: "vendor",
      icon: "vendor",
      mapId: 0,
      npcId: 101,
      label: "Goldshire",
      sublabel: "Elwynn Forest",
      category: "service",
      serviceKind: "vendor",
      faction: "alliance",
      rank: 0,
      lng: 12.5,
      lat: -4.25,
      score: 4.8,
    });
  });

  it("supports Spanish accent-insensitive matching including ñ and diacritics", async () => {
    const dataset: SearchResultRow[] = [
      makeRow({ id: 1, label: "Montaña Roca Negra", sublabel: "Cañón", score: 0 }),
      makeRow({ id: 2, label: "Páramos de Poniente", sublabel: "Posada", score: 0 }),
      makeRow({ id: 3, label: "Bosque de Elwynn", sublabel: "Zona", score: 0 }),
    ];

    const repo: SearchRepository = {
      search(query: string, _lang: SearchLang, limit: number): Promise<SearchResultRow[]> {
        const needle = foldAccents(query);
        const matched = dataset
          .map((row) => {
            const haystack = foldAccents(`${row.label} ${row.sublabel ?? ""}`);
            if (!haystack.includes(needle)) {
              return null;
            }
            const score = foldAccents(row.label).startsWith(needle) ? 3.5 : 1.5;
            return { ...row, score };
          })
          .filter((row): row is SearchResultRow => row !== null)
          .sort((a, b) => b.score - a.score)
          .slice(0, limit);
        return Promise.resolve(matched);
      },
    };

    const service = createSearchService(repo, logger);

    const resTilde = await service.search({ query: "montana", lang: "es" });
    expect(resTilde.results.map((r) => r.id)).toEqual([1]);

    const resAccent = await service.search({ query: "paramos", lang: "es" });
    expect(resAccent.results.map((r) => r.id)).toEqual([2]);

    const resCanyon = await service.search({ query: "canon", lang: "es" });
    expect(resCanyon.results.map((r) => r.id)).toEqual([1]);
  });

  it("truncates queries longer than 120 characters and applies default limit", async () => {
    const searchFn = vi.fn<SearchRepository["search"]>(() => Promise.resolve([]));
    const service = createSearchService({ search: searchFn }, logger);
    const overlong = "a".repeat(MAX_SEARCH_QUERY_LENGTH + 30);

    const response = await service.search({ query: overlong });
    expect(response.query).toHaveLength(MAX_SEARCH_QUERY_LENGTH);
    expect(searchFn).toHaveBeenCalledWith(
      "a".repeat(MAX_SEARCH_QUERY_LENGTH),
      DEFAULT_SEARCH_LANG,
      DEFAULT_SEARCH_LIMIT,
    );
  });

  it("rejects invalid lang and invalid limit with typed errors", async () => {
    const searchFn = vi.fn<SearchRepository["search"]>(() => Promise.resolve([]));
    const service = createSearchService({ search: searchFn }, logger);

    await expect(service.search({ query: "test", lang: "fr" })).rejects.toMatchObject({
      code: "invalid_lang",
    });
    await expect(service.search({ query: "test", lang: "ES" })).rejects.toThrow(InvalidSearchQueryError);
    await expect(service.search({ query: "test", limit: 0 })).rejects.toMatchObject({
      code: "invalid_limit",
    });
    await expect(service.search({ query: "test", limit: 101 })).rejects.toMatchObject({
      code: "invalid_limit",
    });
    await expect(service.search({ query: "test", limit: 2.5 })).rejects.toMatchObject({
      code: "invalid_limit",
    });
    expect(searchFn).not.toHaveBeenCalled();
  });
});
