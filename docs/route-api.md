# Route API (contract C5)

The route API has two bodies of one shape. P1 is the public request `POST /api/route` that the web app sends to the
API. I1 is the internal request `POST /v1/route` that the API sends to the router (`routerd`). Both answer with the same
200 response or the same error body. Coordinates are in yards, times in seconds, fares in copper (see Units). The
folder `api/test/fixtures/route/` holds hand-written golden JSON files; they are the byte-exact contract that every
consumer parses (the Rust router tests with `include_str!`, the API and client tests, the web routing layer).

## Units

- Coordinates are `(mapId, x, y, z)` in client world yards per map: `x` north, `y` west, `z` up, unscaled, no
  baseline. Heights are bias-corrected.
- Times are seconds rounded to 0.1. Fares are integer copper. Distances are yards rounded to 0.1. Polyline coordinates
  are rounded to 0.01.
- `Faction` is `"alliance" | "horde"`. `ProfileInput` is the profile body of `POST /api/profiles`. Both live in
  `packages/api-client/src/dto.ts`.

## Modes

The `LegMode` union is exactly the eleven strings of M1 to M11. A `mode` outside them reaching the web draws with a
generic style and never fails the draw. The C6 style column is the engine's `ROUTE_STYLES`.

| Row | C4 edge kind (source) | C5 `mode` | C6 style | Geometry kind (the web draws) |
|---|---|---|---|---|
| M1 | navmesh walk edge, areas `Ground`, `ShallowWater` (and `Impassable` when included) | `walk` | walk | ground ribbon |
| M2 | navmesh walk edge, area `DeepWater` (`Fatigue` if ever included) | `swim` | swim | ground ribbon draped on the displayed surface |
| M3 | navmesh walk edge, area `Steep` | `steep` | steep (dashed warning) | ground ribbon |
| M4 | flight path, TaxiPath and TaxiPathNode rows; chained flights merge into one leg | `flight` | flight | air polyline |
| M5 | curated transport route, `kind: "boat"` | `boat` | boat | ground ribbon (sea surface) |
| M6 | curated transport route, `kind: "zeppelin"` | `zeppelin` | zeppelin | air polyline |
| M7 | curated transport route, `kind: "tram"` | `tram` | tram | ground ribbon with the x-ray pass underground |
| M8 | curated elevator record, crossed as an off-mesh link | `elevator` | elevator | vertical lift |
| M9 | curated transport route, `kind: "portal"` | `portal` | portal | ring at both ends, no connecting line |
| M10 | curated transport route, `kind: "crossing"` | `crossing` | custom crossing | ground ribbon |
| M11 | hearthstone (curated cast time; bind point from the profile) | `hearthstone` | hearthstone | ring at both ends, no connecting line |
| M12 | not an edge: a stop's snap stub (`stops[].stub`) | none | snap stub (dashed, grey) | dashed segment from the requested point to the snapped point |

## Public request

`POST /api/route` (P1):

```json
{
  "version": 1,
  "stops": [
    { "mapId": 9001, "x": 100.0, "y": 200.0, "z": null },
    { "mapId": 9001, "x": -500.0, "y": 150.0, "z": -50.0 }
  ],
  "profileId": 3,
  "overrides": { "level": 12 },
  "options": { "variants": ["fastest", "safer", "cheapest", "groundOnly"], "avoidSteep": false,
               "useHearthstone": true, "densifyYd": 4 }
}
```

| Field | Rule (problem code on failure) |
|---|---|
| `version` | required (`required`); a number other than 1 answers E2 `unsupported_version`, checked before anything else |
| `stops` | required array of 2 to 8 items (`length`); each `mapId` integer 0 to 2^31 - 1 (`type`, `range`); `x`, `y` finite, absolute value at most 20,000 (`type`, `range`); `z` finite number or `null` (`type`; absent counts as `null`) |
| `profileId` | optional positive integer (`type`, `range`); absent uses the default profile |
| `overrides` | optional object, a partial `ProfileInput` applied for this request only; problems come back with paths prefixed `overrides.` and the profile problem codes, under `invalid_request` |
| `options` | optional object (`type`) |
| `options.variants` | optional array, items from `fastest`, `safer`, `cheapest`, `groundOnly` (`enum`), at least one (`length`); duplicates are ignored; default all four |
| `options.avoidSteep` | optional boolean, default `false` |
| `options.useHearthstone` | optional boolean, default `true` |
| `options.densifyYd` | optional number: 0, or 2 to 50 (`range`); default 4 |

Unknown keys are ignored. A body that is not a JSON object gives one detail `{ "path": "", "problem": "type" }`. Every
problem is reported at once. Paths are dotted (`stops.1.x`, `options.variants.0`). Without `profileId` the default
profile is used; with no default the answer is 404 `profile_not_found` with
`details: [{ "path": "profileId", "problem": "no_default_profile" }]`.

## Internal request

`POST /v1/route` (I1), `RouterRouteRequestV1`: the P1 body with `profileId` and `overrides` replaced by
`profile: RouterProfile` and with `requestId` added:

```json
{ "version": 1, "requestId": "6f1c2d3e-0000-4000-8000-000000000001",
  "stops": [ { "mapId": 9001, "x": 100.0, "y": 200.0, "z": null }, { "mapId": 9001, "x": -500.0, "y": 150.0, "z": -50.0 } ],
  "options": { "variants": ["fastest", "safer", "cheapest", "groundOnly"], "avoidSteep": false, "useHearthstone": true, "densifyYd": 4 },
  "profile": { "faction": "horde", "level": 12, "movementMode": "mount60", "speedBonusPct": 0, "lockedTaxiNodeIds": [],
               "hearthstone": { "enabled": true, "npcId": 4242, "bind": { "mapId": 9001, "x": 110.0, "y": 190.0 } },
               "enemyHubWarnings": true } }
```

Header `traceparent` (the API always sends it; the router starts a new trace and logs a warning when it is missing).
The router validates the whole body again with the rules of the public request plus: `requestId` string of 1 to 64
printable ASCII characters (`required`, `type`, `length`); `profile` required with every field of `RouterProfile`
(`required`, `type`, `enum`, `range`: `level` 1 to 255, `speedBonusPct` 0 to 100, each locked id a positive integer,
`bind.mapId` integer, `bind.x`, `bind.y` finite). Errors are the public ones except `profile_not_found` and
`router_unavailable`. The router answers 200 with the response or an error body; the API passes both through
unchanged. `bind` is null when the hearthstone is off or the `npcId` has no innkeeper row; the router then plans no
hearthstone leg and adds `hearthstone_bind_missing` when `enabled` is true; a bind that does not snap within 40 yd
gives `hearthstone_bind_unreachable`.

```ts
/** Profile as the router consumes it (inside `POST /v1/route`). */
interface RouterProfile {
  faction: "alliance" | "horde";
  level: number;
  movementMode: "walk" | "mount60" | "mount100";
  speedBonusPct: number;
  lockedTaxiNodeIds: number[];
  hearthstone: { enabled: boolean; npcId: number | null; bind: { mapId: number; x: number; y: number } | null };
  enemyHubWarnings: boolean;
}
```

## Request types

They land in `packages/api-client/src/dto.ts` with the `route-api` track.

```ts
/** A requested stop in frame F; `z` is null when the pick had no height. */
export interface StopInputDto { mapId: number; x: number; y: number; z: number | null }
/** The four route variants. */
export type VariantKind = "fastest" | "safer" | "cheapest" | "groundOnly";
/** Options of a route request; every field is optional. */
export interface RouteOptionsDto { variants?: VariantKind[]; avoidSteep?: boolean; useHearthstone?: boolean; densifyYd?: number }
/** Body of `POST /api/route`. */
export interface RouteRequestDto {
  version: 1;
  stops: StopInputDto[];
  profileId?: number;
  overrides?: Partial<ProfileInput>;
  options?: RouteOptionsDto;
}
```

## Response

200 body of `POST /api/route` and of `POST /v1/route`. The example is `two-stops-walk-elevator.json`; `safer` and
`groundOnly` are not shown, so they sit in `unavailable`.

```json
{
  "version": 1,
  "requestId": "6f1c2d3e-0000-4000-8000-000000000001",
  "generations": { "routeData": "0123456789abcdef", "nav": [ { "mapId": 9001, "generation": "3f1c0a9e5b7d2c41" } ] },
  "stops": [
    { "index": 0, "input": { "mapId": 9001, "x": 100.0, "y": 200.0, "z": null },
      "snapped": { "mapId": 9001, "x": 101.4, "y": 201.0, "z": 25.6 }, "movedYd": 1.7,
      "stub": { "from": { "mapId": 9001, "x": 100.0, "y": 200.0, "z": null }, "movedYd": 1.7 },
      "levelGuessed": false, "alternatives": [] },
    { "index": 1, "input": { "mapId": 9001, "x": -500.0, "y": 150.0, "z": -50.0 },
      "snapped": { "mapId": 9001, "x": -500.2, "y": 150.3, "z": -43.0 }, "movedYd": 0.4, "stub": null,
      "levelGuessed": false, "alternatives": [] }
  ],
  "hearthstone": null,
  "variants": [
    {
      "kind": "fastest", "sameAs": null, "fullyAvoidsDanger": null,
      "summary": { "durationSec": 114.3, "fareCopper": 0, "distanceYd": 616.7, "dangerSec": 0.0, "dangerStops": 0,
                   "isEstimated": true, "warningCodes": [] },
      "legs": [
        { "mode": "walk", "segment": 0,
          "from": { "mapId": 9001, "x": 101.4, "y": 201.0, "z": 25.6 }, "to": { "mapId": 9001, "x": -480.2, "y": 160.3, "z": -10.4 },
          "geometry": "path", "polyline3d": [ { "mapId": 9001, "coords": [101.4, 201.0, 25.6, -480.2, 160.3, -10.4] } ],
          "durationSec": 92.3, "distanceYd": 584.1, "fareCopper": 0, "isEstimated": false, "transport": null, "warnings": [] },
        { "mode": "elevator", "segment": 0,
          "from": { "mapId": 9001, "x": -480.2, "y": 160.3, "z": -10.4 }, "to": { "mapId": 9001, "x": -480.2, "y": 160.3, "z": -43.0 },
          "geometry": "path", "polyline3d": [ { "mapId": 9001, "coords": [-480.2, 160.3, -10.4, -480.2, 160.3, -43.0] } ],
          "durationSec": 22.0, "distanceYd": 32.6, "fareCopper": 0, "isEstimated": true,
          "transport": { "kind": "elevator", "linkId": 1, "names": { "en": "Example Lift", "es": "Ascensor de ejemplo" } },
          "warnings": [] }
      ]
    },
    {
      "kind": "cheapest", "sameAs": "fastest", "fullyAvoidsDanger": null,
      "summary": { "durationSec": 114.3, "fareCopper": 0, "distanceYd": 616.7, "dangerSec": 0.0, "dangerStops": 0,
                   "isEstimated": true, "warningCodes": [] },
      "legs": []
    }
  ],
  "unavailable": [ { "kind": "safer", "code": "no_danger_on_fastest" }, { "kind": "groundOnly", "code": "not_requested" } ],
  "warnings": [],
  "timing": { "totalMs": 12.4, "snapMs": 0.6, "searchMs": 9.8, "legsMs": 1.1, "adtsLoaded": 0, "edgeEvals": 3 }
}
```

The summary is the sum of its legs: 92.3 + 22.0 s, 584.1 + 32.6 yd.

```ts
/** A point in frame F of one map, bias-corrected height. */
export interface MapPointDto { mapId: number; x: number; y: number; z: number }
/** The eleven leg modes (M1 to M11). */
export type LegMode =
  | "walk" | "swim" | "steep" | "flight" | "boat" | "zeppelin" | "tram" | "elevator" | "portal" | "crossing" | "hearthstone";
/** The warning codes. */
export type WarningCode =
  | "high_level_zone" | "enemy_hub" | "zone_level_unknown" | "approximate_long_route" | "transport_data_missing"
  | "tiles_missing" | "search_capped" | "hearthstone_bind_missing" | "hearthstone_bind_unreachable";
/** Absence codes of a variant. */
export type UnavailableCode = "unreachable_by_ground" | "no_danger_on_fastest" | "no_safer_route" | "not_requested";
/** A name in the two UI languages. */
export interface NamesDto { en: string; es: string }
/** One piece of a leg's line on one map: flat `[x, y, z, x, y, z, ...]`. */
export interface PolylinePieceDto { mapId: number; coords: number[] }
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
  | { kind: "route"; key: string; routeKind: "boat" | "zeppelin" | "tram" | "portal" | "crossing"; names: NamesDto;
      from: { key: string; names: NamesDto }; to: { key: string; names: NamesDto } }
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
  durationSec: number; fareCopper: number; distanceYd: number; dangerSec: number; dangerStops: number;
  isEstimated: boolean; warningCodes: WarningCode[];
}
/** One route variant. When `sameAs` names an earlier identical variant, `legs` is empty and `summary` equals that variant's. */
export interface RouteVariantDto {
  kind: VariantKind; sameAs: VariantKind | null; fullyAvoidsDanger: boolean | null; summary: RouteSummaryDto; legs: LegDto[];
}
/** A snapped stop. `stub` is set when the stop moved more than 0.5 yd (row M12). */
export interface RouteStopDto {
  index: number; input: StopInputDto; snapped: MapPointDto; movedYd: number;
  stub: { from: StopInputDto; movedYd: number } | null;
  /** True when the input had no height and several walkable levels qualified, or the column scan was cut. */
  levelGuessed: boolean;
  alternatives: MapPointDto[];
}
/** The hearthstone bind as the router used it. Null when the hearthstone does not apply. */
export interface RouteHearthstoneDto { npcId: number; bind: MapPointDto; levelGuessed: boolean; alternatives: MapPointDto[] }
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
```

Rules on the response:

- `variants` lists the shown variants in the order `fastest`, `safer`, `cheapest`, `groundOnly`; every requested
  variant is either in `variants` or in `unavailable`, never both.
- **Geometry per mode:** walk, swim, steep runs -> `path`; `flight` -> `path` (the taxi points of every path in
  order, split into pieces where `mapId` changes or after a point with flag `0x1`); `boat`, `zeppelin`, `tram`,
  `crossing` -> `straight` (the two stops) when both stops are on one map, else `points` (one one-point piece per
  map); `portal`, `hearthstone` -> `points`; `elevator` -> `path` (the two link corners). `distanceYd` is the 3D
  length of the drawn line for `path` and `straight`, 0 for `points`.
- **Modes:** M1 to M3 and M8 from walk edges; M4 from flight edges (chained flights merged into one leg with `nodes`
  listing every node in order); M5, M6, M7, M9, M10 from ride edges by route kind; M11 from the hearthstone edge;
  M12 as `stops[].stub`.
- **Leg warnings:** `high_level_zone`, `enemy_hub`, `zone_level_unknown`, `approximate_long_route` (`gapRatio`),
  `tiles_missing` (the leg's walk edge skipped an unloadable ADT that the search asked for), and `search_capped` on
  the first leg of each segment whose search deferred an edge.
- **Response warnings:** `hearthstone_bind_missing`, `hearthstone_bind_unreachable`; `transport_data_missing` with
  `mapId` once per map the route touches on which an elevator is excluded as stale or unbaked; `tiles_missing` with
  `mapId` when a stop's or terminal's snap skipped an unloadable ADT.
- **`isEstimated`** per leg; the summary's `isEstimated` is the OR of its legs. The hearthstone leg is estimated when
  the cast time is or `hearthstone.levelGuessed` is true.
- **Generations:** `routeData` is the loaded route-data generation; `nav` the generation of every map whose world the
  request used, sorted by `mapId`.
- **`sameAs`:** a variant with a non-null `sameAs` names an earlier shown variant, has empty `legs` and a `summary`
  equal to that variant's.
- Absence of a variant is never an error (`unavailable[]`).

## Errors

Body: `{ "version": 1, "requestId": "<id or null>", "error": "<code>", "message": "<English text>", "details": [...] }`.
`requestId` is `null` only when the body could not be parsed far enough to read it. `message` is a fixed English text
per code (no coordinates, no names).

| HTTP | `error` | `details` |
|---|---|---|
| 400 | `invalid_request` | `[{ path, problem }]`, every problem |
| 400 | `unsupported_version` | `[]` |
| 404 | `profile_not_found` | `[]` or `[{ "path": "profileId", "problem": "no_default_profile" }]` |
| 413 | `payload_too_large` | `[]` |
| 422 | `stop_unwalkable` | `[{ stopIndex, nearestYd }]`; `nearestYd` is `number` or `null` (null when the 200 yd search found nothing; the router's `Option<f32>`) |
| 422 | `unreachable` | `[{ segment, closestApproach, gapYd }]` |
| 422 | `map_not_baked` | `[{ stopIndex, mapId }]` |
| 422 | `route_too_large` | `[]` |
| 503 | `navmesh_unavailable` | `[{ mapId }]` |
| 503 | `navmesh_incompatible` | `[{ mapId }]` |
| 503 | `router_unavailable` | `[]` |
| 504 | `route_timeout` | `[]` |
| 503 | `route_data_unavailable` | `[]` |
| 500 | `internal_error` | `[]` |

`closestApproach` is a `MapPointDto`. `not_found` (404) and `method_not_allowed` (405) are `routerd` path errors, not
route bodies; they get no fixture.

Error messages (the API and the router use these exact texts):

| `error` | `message` |
|---|---|
| `invalid_request` | The route request is invalid. |
| `unsupported_version` | The route request version is not supported. |
| `profile_not_found` | The profile does not exist. |
| `payload_too_large` | The request body is larger than 64 KiB. |
| `stop_unwalkable` | A stop is farther than 40 yards from walkable ground. |
| `unreachable` | No route connects the stops. |
| `map_not_baked` | A stop is on a map without navigation data. |
| `route_too_large` | The route needs more navigation tiles than the router can hold. |
| `navmesh_unavailable` | Navigation data for a map is not available yet. |
| `navmesh_incompatible` | Navigation data for a map does not match the router version. |
| `router_unavailable` | The router is not reachable. |
| `route_timeout` | Route planning took too long. |
| `route_data_unavailable` | Route data is not loaded. |
| `internal_error` | Internal error. |

`profile_not_found`, `route_data_unavailable` and `internal_error` equal the texts of the profiles and route-catalog
endpoints.

## The internal hop

- The API sends I1 with `traceparent` injected from its active span and its own `requestId`; the router echoes
  `requestId` in the response and in every error body it can parse it for.
- Status and body of the router's answer pass through the API unchanged, for 200 and for every router error. The API
  adds only `invalid_request` (public body or overrides), `unsupported_version`, `profile_not_found`,
  `payload_too_large`, `router_unavailable`, `route_timeout` (its own 10,000 ms fetch timeout) and `internal_error`.
- The router never sees `profileId`, `overrides` or a database id other than `npcId` (informational) and the taxi
  node ids.

## Health

`GET /health` on `routerd` (`RouterHealthV1`):

```json
{
  "version": 1,
  "status": "ok",
  "routeData": { "status": "ok", "generation": "0123456789abcdef", "build": "0.0.0.00000" },
  "maps": [ { "mapId": 9001, "status": "ok", "generation": "3f1c0a9e5b7d2c41", "adtsKnown": 120, "adtsResident": 18,
              "residentBytes": 2621440, "residency": "lazy" } ],
  "tileBudgetBytes": 402653184,
  "elevatorsStale": 0,
  "elevatorsUnbaked": 0,
  "terminalsUnusable": 0
}
```

- `routeData.status`: `ok` when a generation is loaded (also while a newer file fails to load), `missing` when no
  route index exists, `invalid` when an index exists and no generation could be loaded. `generation` and `build` are
  `null` unless `ok`.
- `maps[]`: one entry per map directory, sorted by `mapId`; map `status` is `ok`, `starting`, `index_missing`,
  `index_invalid` or `settings_mismatch`; `generation` `null` without a world; `residency` `lazy` or `all_resident`.
- Top-level `status`: `starting` until the first complete scan of the nav and route-data folders ends; then `ok` when
  `routeData.status` is `ok`, `maps` is not empty and every map is `ok`; else `degraded`.
- HTTP: 200 when the route data is loaded and every map with an `index.json` parsed it (no map `index_invalid` or
  `starting`), else 503 with the same body. Other `routerd` paths answer 404 `not_found` and wrong methods 405
  `method_not_allowed`.

`GET /api/health` gains `router` (`ok` when the router answers 200 with `status: "ok"`, `degraded` when it answers 200
with another status or 503, `down` when unreachable or past 500 ms) and `routeData { status: "ok" | "stale" |
"missing", dbGeneration, routerGeneration }` (`missing` when either generation is null, `stale` when they differ,
else `ok`); top-level `status` is `degraded` when any field is not `ok`; the status code stays 503 only when the
database is down, otherwise 200.

## Versioning

- Public and internal bodies carry `version: 1`. Additive changes (a new optional field, a new warning code, a new
  mode behind a new option) stay in version 1; clients ignore unknown fields, and the web shows unknown codes and
  modes generically. Removing a field or changing its meaning is version 2, served beside version 1 for one release.
- This document and the golden examples `api/test/fixtures/route/*.json` are the contract; the Rust tests
  (`include_str!`) and the TypeScript client and API tests all parse them.
- The readers of the formats the router consumes reject unknown versions with their own errors.

## Fixtures

Folder `api/test/fixtures/route/`. Naming rule, by file name:

- `request-p1-<case>.json`: a valid P1 body. `request-i1-<case>.json`: a valid I1 body.
- `error-<status>-<code>.json`: an error body; `<status>` is the HTTP status, `<code>` equals the body's `error`.
- Any other `<name>.json`: a 200 `RouteResponseDto` body.

| File | Content |
|---|---|
| `request-p1-full.json` | the public request example |
| `request-p1-minimal.json` | `version` and two stops only |
| `request-i1-full.json` | the internal request example |
| `two-stops-walk-elevator.json` | the response example: `cheapest` with `sameAs: "fastest"` and empty legs, `safer` unavailable `no_danger_on_fastest`, `groundOnly` unavailable `not_requested`; one stub, one stop without stub |
| `danger-safer.json` | Fastest with a walk leg carrying `high_level_zone` and `enemy_hub`; Safer with `fullyAvoidsDanger: true`; Cheapest `sameAs: "safer"`; Ground-only `sameAs: "fastest"` |
| `transports.json` | legs `swim`, `steep`, `flight` (path split into two pieces), `boat` across maps 9001 and 9002 (`points`), `zeppelin`, `tram`, `crossing` (`straight`), `portal` (`points`); leg warnings `zone_level_unknown`, `approximate_long_route`, `tiles_missing`, `search_capped`; Ground-only unavailable `unreachable_by_ground`, Safer unavailable `no_safer_route` |
| `hearthstone-guessed-level.json` | `hearthstone` block with `levelGuessed: true` and one alternative; a `hearthstone` leg (`points`, `isEstimated: true`); a stop with `z: null`, `levelGuessed: true`, one alternative; response warnings `transport_data_missing` and `tiles_missing` with `mapId` |
| `hearthstone-bind-missing.json` | `hearthstone: null`, response warning `hearthstone_bind_missing` |
| `hearthstone-bind-unreachable.json` | `hearthstone: null`, response warning `hearthstone_bind_unreachable` |
| `error-<status>-<code>.json` | one per row of the error table (14 files), with the message table's text; `error-400-unsupported_version.json` has `requestId: null`; `error-400-invalid_request.json` has three details including one `overrides.level` path; `error-422-stop_unwalkable.json` has two details, one with a number `nearestYd` and one with `nearestYd: null` |

Numbers follow the rounding of Units. Consumers compare parsed JSON values, never raw bytes.
