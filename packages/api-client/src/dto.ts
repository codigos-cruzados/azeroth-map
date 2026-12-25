/**
 * DTO types of the wow-map HTTP API.
 *
 * These are copies of the API's response and request shapes (`api/src/services`, `api/src/db`). The client does not import
 * from `api/`: when an endpoint changes, update both sides in the same commit.
 */

/** Map layers served by `GET /api/layers/:layer`. */
export type LayerName = "services" | "flights" | "mobs" | "transport" | "gather" | "user";

/** Annotation drawing tools. */
export type AnnotationToolType = "pin" | "rect" | "polygon" | "arrow";

/** Annotation categories. */
export type AnnotationKind = "bug" | "visual" | "idea" | "question";

/** Annotation workflow states. */
export type AnnotationStatus = "open" | "resolved";

/** Status filter accepted by `GET /api/annotations`. */
export type AnnotationStatusFilter = AnnotationStatus | "all";

/** Axis-aligned bounding box `[minX, minY, maxX, maxY]`. */
export type BboxTuple = [number, number, number, number];

/** GeoJSON Point. Coordinates are `[x, y]`. */
export interface GeoJsonPoint {
  readonly type: "Point";
  readonly coordinates: [number, number];
}

/** GeoJSON LineString. Coordinates are `[x, y]` pairs, at least two. */
export interface GeoJsonLineString {
  readonly type: "LineString";
  readonly coordinates: [number, number][];
}

/** GeoJSON Polygon. Each ring holds at least four positions. */
export interface GeoJsonPolygon {
  readonly type: "Polygon";
  readonly coordinates: [number, number][][];
}

/** Any GeoJSON geometry an annotation may carry. */
export type AnnotationGeoJsonGeometry = GeoJsonPoint | GeoJsonLineString | GeoJsonPolygon;

/** A geometry in lng/lat degrees and in world ADT coordinates. */
export interface AnnotationGeometryDto {
  readonly lngLat: AnnotationGeoJsonGeometry;
  readonly world: AnnotationGeoJsonGeometry;
}

/** A bounding box in lng/lat degrees and in world ADT coordinates. */
export interface AnnotationBboxDto {
  readonly lngLat: BboxTuple;
  readonly world: BboxTuple;
}

/** A map whose footprint intersects the annotation. */
export interface AnnotationUnderneathMapDto {
  readonly id: number;
  readonly internalName: string;
  readonly adts: string[];
}

/** An ADT chunk under a pin or a small selection. */
export interface AnnotationUnderneathChunkDto {
  readonly mapId: number;
  readonly adt: string;
  readonly cx: number;
  readonly cy: number;
}

/** Spatial context of an annotation. */
export interface AnnotationUnderneathDto {
  readonly maps: AnnotationUnderneathMapDto[];
  readonly chunks: AnnotationUnderneathChunkDto[];
  readonly z8Tiles: string[];
}

/** Camera state at capture time. */
export interface AnnotationCameraDto {
  readonly center: [number, number];
  readonly zoom: number;
  readonly bearing: number;
  readonly pitch: number;
  readonly mode: "2d" | "3d";
}

/** Layer toggles and language at capture time. */
export interface AnnotationLayersDto {
  readonly waterAnimation: boolean;
  readonly gridOverlay: boolean;
  readonly buildings?: boolean;
  readonly language: "es" | "en";
}

/** Build metadata of one map at capture time. */
export interface AnnotationBuildMapDto {
  readonly id: number;
  readonly internalName: string;
  readonly build: string;
  readonly importedAtMs: number;
}

/** Build metadata at capture time. */
export interface AnnotationBuildDto {
  readonly gitCommit: string;
  readonly gitBranch: string;
  readonly worldImportedAtMs: number | null;
  readonly maps: AnnotationBuildMapDto[];
}

/** Client environment at capture time. */
export interface AnnotationClientDto {
  readonly userAgent: string;
  readonly viewport: { readonly width: number; readonly height: number };
  readonly devicePixelRatio: number;
}

/** A reply in a review thread. */
export interface AnnotationReplyDto {
  readonly id: string;
  readonly annotationId: string;
  readonly author: string;
  readonly body: string;
  readonly createdAt: string;
}

/** A review annotation as returned by the API. */
export interface AnnotationDto {
  readonly id: string;
  readonly toolType: AnnotationToolType;
  readonly kind: AnnotationKind | null;
  readonly status: AnnotationStatus;
  readonly body: string;
  readonly geometry: AnnotationGeometryDto;
  readonly bbox: AnnotationBboxDto;
  readonly underneath: AnnotationUnderneathDto;
  readonly camera: AnnotationCameraDto;
  readonly layers: AnnotationLayersDto;
  readonly build: AnnotationBuildDto;
  readonly client: AnnotationClientDto;
  readonly snapshotUrl: string | null;
  readonly replies: AnnotationReplyDto[];
  readonly createdAt: string;
  readonly updatedAt: string;
}

/** Body of `GET /api/annotations`. */
export interface AnnotationsListResponse {
  readonly annotations: AnnotationDto[];
}

/** Body of `POST /api/annotations` (the `data` part when a snapshot is sent as multipart). */
export interface CreateAnnotationInput {
  readonly toolType: AnnotationToolType;
  readonly kind?: AnnotationKind | null;
  readonly status?: AnnotationStatus;
  readonly body: string;
  readonly geometry: AnnotationGeometryDto;
  readonly bbox: AnnotationBboxDto;
  readonly underneath: AnnotationUnderneathDto;
  readonly camera: AnnotationCameraDto;
  readonly layers: AnnotationLayersDto;
  readonly build: AnnotationBuildDto;
  readonly client: AnnotationClientDto;
}

/** Body of `PATCH /api/annotations/:id`. Any subset of the fields; geometry and bbox are sent together. */
export interface UpdateAnnotationInput {
  readonly body?: string;
  readonly kind?: AnnotationKind | null;
  readonly status?: AnnotationStatus;
  readonly geometry?: AnnotationGeometryDto;
  readonly bbox?: AnnotationBboxDto;
}

/** Body of `POST /api/annotations/:id/replies`. */
export interface CreateAnnotationReplyInput {
  readonly author: string;
  readonly body: string;
}

/** Query of `GET /api/annotations`. */
export interface ListAnnotationsQuery {
  readonly status?: AnnotationStatusFilter;
  readonly kind?: AnnotationKind;
  readonly mapId?: number;
}

/** Route-data part of `GET /api/health`: the generation Postgres holds and the one the router loaded. */
export interface RouteDataHealthDto {
  readonly status: "ok" | "stale" | "missing";
  readonly dbGeneration: string | null;
  readonly routerGeneration: string | null;
}

/** Health report of `GET /api/health` (database, router and route data). */
export interface HealthDto {
  readonly status: "ok" | "degraded";
  readonly db: "ok" | "down";
  readonly router: "ok" | "degraded" | "down";
  readonly routeData: RouteDataHealthDto;
}

/** World description inside `GET /api/maps`. */
export interface WorldDto {
  readonly sizeAdt: number;
  readonly minZoom: number;
  readonly maxZoom: number;
  readonly tileSize: number;
  readonly importedAt: string | null;
}

/** One imported map inside `GET /api/maps`. */
export interface MapDto {
  readonly id: number;
  readonly internalName: string;
  readonly build: string;
  readonly minZoom: number | null;
  readonly maxZoom: number | null;
  readonly tileSize: number | null;
  readonly adtMinX: number | null;
  readonly adtMaxX: number | null;
  readonly adtMinY: number | null;
  readonly adtMaxY: number | null;
  readonly worldX: number | null;
  readonly worldY: number | null;
  /** Display altitude baseline in yards subtracted from DEM and overlays, or `null` when the map is not drawable. */
  readonly displayBaselineZYards: number | null;
  readonly importedAt: string;
}

/** Body of `GET /api/maps`. */
export interface MapsResponse {
  readonly world: WorldDto;
  readonly maps: MapDto[];
}

/** GeoJSON properties of one map point. */
export interface LayerFeatureProperties {
  readonly id: number;
  readonly layer: LayerName;
  readonly kind: string;
  readonly icon: string;
  readonly label: string;
  readonly sublabel: string | null;
  readonly category: string | null;
  readonly serviceKind: string | null;
  readonly faction: string | null;
  readonly rank: number | null;
}

/** One map point as a GeoJSON feature. */
export interface LayerFeature {
  readonly type: "Feature";
  readonly geometry: { readonly type: "Point"; readonly coordinates: readonly [number, number] };
  readonly properties: LayerFeatureProperties;
}

/** Body of `GET /api/layers/:layer?map=:mapId`. */
export interface LayerFeatureCollection {
  readonly type: "FeatureCollection";
  readonly features: readonly LayerFeature[];
}

/** Supported search languages for `GET /api/search`. */
export type SearchLang = "es" | "en";

/** One ranked search result returned by `GET /api/search`. */
export interface SearchResultDto {
  readonly id: number;
  readonly layer: LayerName;
  readonly kind: string;
  readonly icon: string;
  readonly mapId: number;
  readonly npcId: number | null;
  readonly label: string;
  readonly sublabel: string | null;
  readonly category: string | null;
  readonly serviceKind: string | null;
  readonly faction: string | null;
  readonly rank: number | null;
  readonly lng: number;
  readonly lat: number;
  readonly score: number;
}

/** Body of `GET /api/search`. */
export interface SearchResponse {
  readonly query: string;
  readonly lang: SearchLang;
  readonly results: readonly SearchResultDto[];
}

/** Player faction. */
export type Faction = "alliance" | "horde";
/** One flight node the profile editor can lock. Coordinates in client world F (yards). */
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
/** One innkeeper the profile editor offers as a bind. Coordinates in client world F (yards), no z. */
export interface CatalogInnkeeperDto {
  npcId: number;
  name: string;
  faction: Faction | "neutral";
  mapId: number;
  x: number;
  y: number;
  areaName?: string | null;
}
/** Data the profile editor needs for one faction, from the current database generation. */
export interface RouteCatalogDto {
  generation: string;
  build: string;
  importedAt: string;
  faction: Faction;
  taxiNodes: CatalogTaxiNodeDto[];
  innkeepers: CatalogInnkeeperDto[];
}
/** One validation problem of an error body (part 00 section 7.3). */
export interface ErrorDetailDto {
  path: string;
  problem: string;
}

/** Profile movement mode (part 00 section 7.1). */
export type MovementMode = "walk" | "mount60" | "mount100";
/** Hearthstone setting of a profile; `npcId` is the QuestieDB NPC id of the innkeeper (`npcs.id`). */
export interface HearthstoneSettingDto {
  enabled: boolean;
  npcId: number | null;
}
/** Writable fields of a profile; optional fields take the defaults of part 03 section 7.1. */
export interface ProfileInput {
  name: string;
  faction: Faction;
  level: number;
  movementMode: MovementMode;
  speedBonusPct?: number;
  lockedTaxiNodeIds?: number[];
  hearthstone?: HearthstoneSettingDto;
  enemyHubWarnings?: boolean;
  isDefault?: boolean;
}
/** A stored profile. Every field is present. */
export interface ProfileDto {
  id: number;
  name: string;
  faction: Faction;
  level: number;
  movementMode: MovementMode;
  speedBonusPct: number;
  lockedTaxiNodeIds: number[];
  hearthstone: HearthstoneSettingDto;
  enemyHubWarnings: boolean;
  isDefault: boolean;
  createdAt: string;
  updatedAt: string;
}

/** A requested stop in frame F; `z` is null when the pick had no height. */
export interface StopInputDto {
  mapId: number;
  x: number;
  y: number;
  z: number | null;
}
/** The four route variants. */
export type VariantKind = "fastest" | "safer" | "cheapest" | "groundOnly";
/** Options of a route request; every field is optional. */
export interface RouteOptionsDto {
  variants?: VariantKind[];
  avoidSteep?: boolean;
  useHearthstone?: boolean;
  densifyYd?: number;
}
/** Body of `POST /api/route`. */
export interface RouteRequestDto {
  version: 1;
  stops: StopInputDto[];
  profileId?: number;
  overrides?: Partial<ProfileInput>;
  options?: RouteOptionsDto;
}
/** A point in frame F of one map, bias-corrected height. */
export interface MapPointDto {
  mapId: number;
  x: number;
  y: number;
  z: number;
}
/** The eleven leg modes (M1 to M11). */
export type LegMode =
  | "walk"
  | "swim"
  | "steep"
  | "flight"
  | "boat"
  | "zeppelin"
  | "tram"
  | "elevator"
  | "portal"
  | "crossing"
  | "hearthstone";
/** The warning codes. */
export type WarningCode =
  | "high_level_zone"
  | "enemy_hub"
  | "zone_level_unknown"
  | "approximate_long_route"
  | "transport_data_missing"
  | "tiles_missing"
  | "search_capped"
  | "hearthstone_bind_missing"
  | "hearthstone_bind_unreachable";
/** Absence codes of a variant. */
export type UnavailableCode = "unreachable_by_ground" | "no_danger_on_fastest" | "no_safer_route" | "not_requested";
/** A name in the two UI languages. */
export interface NamesDto {
  en: string;
  es: string;
}
/** One piece of a leg's line on one map: flat `[x, y, z, x, y, z, ...]`. */
export interface PolylinePieceDto {
  mapId: number;
  coords: number[];
}
/** How a leg's line was made: navmesh or flight path, straight between two stops, or end points only. */
export type LegGeometry = "path" | "straight" | "points";
/** One warning on a leg or on the response. Fields that do not apply are null. */
export interface WarningDto {
  code: WarningCode;
  /** First and last index into the leg's flattened points (over all pieces); null for leg-wide or response warnings. */
  fromIndex: number | null;
  toIndex: number | null;
  areaId: number | null;
  areaName: string | null;
  zoneMinLevel: number | null;
  playerLevel: number | null;
  levelIsEstimated: boolean | null;
  hubFaction: Faction | null;
  gapRatio: number | null;
  mapId: number | null;
}
/** What carried a transport leg. */
export type TransportRefDto =
  | { kind: "flight"; taxiPathIds: number[]; nodes: { id: number; name: string }[] }
  | {
      kind: "route";
      key: string;
      routeKind: "boat" | "zeppelin" | "tram" | "portal" | "crossing";
      names: NamesDto;
      from: { key: string; names: NamesDto };
      to: { key: string; names: NamesDto };
    }
  | { kind: "elevator"; linkId: number; names: NamesDto }
  | { kind: "hearthstone"; npcId: number };
/** One leg. */
export interface LegDto {
  mode: LegMode;
  /** Index of the stop segment (0 = stops[0] to stops[1]). */
  segment: number;
  from: MapPointDto;
  to: MapPointDto;
  geometry: LegGeometry;
  polyline3d: PolylinePieceDto[];
  durationSec: number;
  distanceYd: number;
  fareCopper: number;
  isEstimated: boolean;
  transport: TransportRefDto | null;
  warnings: WarningDto[];
}
/** Totals of a variant: sums of its legs; `warningCodes` the distinct codes of its legs in first-seen order. */
export interface RouteSummaryDto {
  durationSec: number;
  fareCopper: number;
  distanceYd: number;
  dangerSec: number;
  dangerStops: number;
  isEstimated: boolean;
  warningCodes: WarningCode[];
}
/** One route variant. When `sameAs` names an earlier identical variant, `legs` is empty and `summary` equals that variant's. */
export interface RouteVariantDto {
  kind: VariantKind;
  sameAs: VariantKind | null;
  fullyAvoidsDanger: boolean | null;
  summary: RouteSummaryDto;
  legs: LegDto[];
}
/** A snapped stop. `stub` is set when the stop moved more than 0.5 yd (row M12). */
export interface RouteStopDto {
  index: number;
  input: StopInputDto;
  snapped: MapPointDto;
  movedYd: number;
  stub: { from: StopInputDto; movedYd: number } | null;
  /** True when the input had no height and several walkable levels qualified, or the column scan was cut. */
  levelGuessed: boolean;
  alternatives: MapPointDto[];
}
/** The hearthstone bind as the router used it. Null when the hearthstone does not apply. */
export interface RouteHearthstoneDto {
  npcId: number;
  bind: MapPointDto;
  levelGuessed: boolean;
  alternatives: MapPointDto[];
}
/** Response of `POST /api/route`. */
export interface RouteResponseDto {
  version: 1;
  requestId: string;
  generations: { routeData: string; nav: { mapId: number; generation: string }[] };
  stops: RouteStopDto[];
  hearthstone: RouteHearthstoneDto | null;
  variants: RouteVariantDto[];
  unavailable: { kind: VariantKind; code: UnavailableCode }[];
  warnings: WarningDto[];
  timing: { totalMs: number; snapMs: number; searchMs: number; legsMs: number; adtsLoaded: number; edgeEvals: number };
}
/** Detail of a `stop_unwalkable` error; `nearestYd` is null when the router's 200 yd search found nothing. */
export interface StopUnwalkableDetailDto {
  stopIndex: number;
  nearestYd: number | null;
}
/** Detail of an `unreachable` error: the segment and the closest point the search reached. */
export interface UnreachableDetailDto {
  segment: number;
  closestApproach: MapPointDto;
  gapYd: number;
}
/** Detail of a `map_not_baked` error. */
export interface MapNotBakedDetailDto {
  stopIndex: number;
  mapId: number;
}
/** Detail of a `navmesh_unavailable` or `navmesh_incompatible` error. */
export interface MapDetailDto {
  mapId: number;
}
