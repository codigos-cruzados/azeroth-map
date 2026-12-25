/** Mirror types of the route-data DTOs; kept apart from the service so the repository and the service do not import each other. */

/** Player faction. Twin of `Faction` in `packages/api-client/src/dto.ts`. */
export type Faction = "alliance" | "horde";

/** One flight node. Twin of `CatalogTaxiNodeDto` in `packages/api-client/src/dto.ts`. */
export interface CatalogTaxiNodeDto {
  id: number;
  name: string;
  mapId: number;
  x: number;
  y: number;
  z: number;
  factionMask: number;
  onGrid: boolean;
}

/** One innkeeper. Twin of `CatalogInnkeeperDto` in `packages/api-client/src/dto.ts`. */
export interface CatalogInnkeeperDto {
  npcId: number;
  name: string;
  faction: Faction | "neutral";
  mapId: number;
  x: number;
  y: number;
  areaName?: string | null;
}

/** Catalog for one faction. Twin of `RouteCatalogDto` in `packages/api-client/src/dto.ts`. */
export interface RouteCatalogDto {
  generation: string;
  build: string;
  importedAt: string;
  faction: Faction;
  taxiNodes: CatalogTaxiNodeDto[];
  innkeepers: CatalogInnkeeperDto[];
}

/** Latest database generation of the route data. */
export interface RouteImportInfo {
  generation: string;
  build: string;
  curatedVersion: number;
  curatedRevision: number;
  importedAt: string;
}
