import { Hono } from "hono";
import type { Logger } from "pino";
import {
  RouteDataUnavailableError,
  type CatalogLang,
  type Faction,
  type RouteDataService,
} from "../../services/route-data.service.js";
import { errorBody } from "../error-body.js";

const INVALID_FACTION_MESSAGE = "The faction must be alliance or horde.";
const INVALID_LANG_MESSAGE = "The lang must be en or es.";
const UNAVAILABLE_MESSAGE = "Route data is not loaded.";
const INTERNAL_MESSAGE = "Internal error.";

/**
 * Parse the optional `lang` query parameter.
 *
 * @param raw - Raw query value.
 * @returns `"en"`, `"es"`, `undefined` when omitted/empty, or `null` when invalid.
 */
function parseLang(raw: string | undefined): CatalogLang | undefined | null {
  if (raw === undefined || raw === "") {
    return undefined;
  }
  if (raw === "en" || raw === "es") {
    return raw;
  }
  return null;
}

/**
 * Parse the `faction` query parameter.
 *
 * @param raw - Raw query value.
 * @returns The faction, or null when missing or not exactly `alliance` or `horde`.
 */
function parseFaction(raw: string | undefined): Faction | null {
  if (raw === "alliance" || raw === "horde") {
    return raw;
  }
  return null;
}

/**
 * Build Hono routes for `/api/route-data`.
 *
 * @param service - Route-data service.
 * @param logger - Structured Pino logger.
 * @returns Configured Hono router.
 */
export function routeDataRoute(service: RouteDataService, logger: Logger): Hono {
  const route = new Hono();

  route.get("/catalog", async (c) => {
    const faction = parseFaction(c.req.query("faction"));
    if (faction === null) {
      const body = errorBody("invalid_faction", INVALID_FACTION_MESSAGE, [{ path: "faction", problem: "enum" }]);
      return c.json(body, 400);
    }
    const lang = parseLang(c.req.query("lang"));
    if (lang === null) {
      const body = errorBody("invalid_lang", INVALID_LANG_MESSAGE, [{ path: "lang", problem: "enum" }]);
      return c.json(body, 400);
    }
    try {
      const catalog = lang === undefined ? await service.catalog(faction) : await service.catalog(faction, lang);
      return c.json(catalog, 200);
    } catch (error) {
      if (error instanceof RouteDataUnavailableError) {
        return c.json(errorBody("route_data_unavailable", UNAVAILABLE_MESSAGE), 503);
      }
      logger.error({ err: error, method: c.req.method, path: c.req.path }, "route catalog failed");
      return c.json(errorBody("internal_error", INTERNAL_MESSAGE), 500);
    }
  });

  return route;
}
