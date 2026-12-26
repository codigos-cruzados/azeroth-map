import type { Logger } from "pino";
import type { CatalogLang, RouteDataRepository } from "../db/route-data.repository.js";
import type {
  CatalogInnkeeperDto,
  CatalogTaxiNodeDto,
  Faction,
  RouteCatalogDto,
  RouteImportInfo,
} from "./route-data.types.js";

export type { CatalogInnkeeperDto, CatalogLang, CatalogTaxiNodeDto, Faction, RouteCatalogDto, RouteImportInfo };

/** Raised when Postgres has no `route_imports` row (error E16). */
export class RouteDataUnavailableError extends Error {
  /** Create the error with its fixed message. */
  constructor() {
    super("Route data is not loaded.");
    this.name = "RouteDataUnavailableError";
  }
}

/** Route-data use cases. */
export interface RouteDataService {
  /**
   * The `route_imports` row with the largest `imported_at`, or null.
   *
   * @returns The latest import, or null when none exists.
   * @throws Error when the repository fails.
   */
  latestImport(): Promise<RouteImportInfo | null>;

  /**
   * The route catalog of one faction.
   *
   * @param faction - Requested faction.
   * @param lang - Optional display language (`"en"` or `"es"`).
   * @returns The catalog.
   * @throws RouteDataUnavailableError when there is no import.
   * @throws Error when the repository fails.
   */
  catalog(faction: Faction, lang?: CatalogLang): Promise<RouteCatalogDto>;
}

/** Dependencies of {@link createRouteDataService}. */
export interface RouteDataServiceDeps {
  routeData: RouteDataRepository;
  logger: Logger;
}

/**
 * Create the route-data service.
 *
 * @param deps - Repository and logger.
 * @returns The service.
 */
export function createRouteDataService(deps: RouteDataServiceDeps): RouteDataService {
  const { routeData, logger } = deps;

  return {
    async latestImport() {
      return routeData.latestImport();
    },

    async catalog(faction, lang) {
      const started = Date.now();
      const latest = await routeData.latestImport();
      if (latest === null) {
        throw new RouteDataUnavailableError();
      }
      const factionBit = faction === "alliance" ? 1 : 2;
      const [taxiNodes, innkeepers] = await Promise.all([
        lang === undefined ? routeData.catalogTaxiNodes(factionBit) : routeData.catalogTaxiNodes(factionBit, lang),
        routeData.catalogInnkeepers(faction),
      ]);
      logger.info(
        {
          faction,
          ...(lang === undefined ? {} : { lang }),
          generation: latest.generation,
          taxi_nodes: taxiNodes.length,
          innkeepers: innkeepers.length,
          duration_ms: Date.now() - started,
        },
        "route catalog built",
      );
      return {
        generation: latest.generation,
        build: latest.build,
        importedAt: latest.importedAt,
        faction,
        taxiNodes,
        innkeepers,
      };
    },
  };
}
