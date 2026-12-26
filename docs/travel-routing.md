# 3D Travel Routing Design

Design for A-to-B and multi-stop 3D routing across WoW Forever (`_forever_`).

## 1. Prerequisites and build sequence

1. **Water & Buildings** (WebGPU Phase B) and **GPU Picking, Map Markers, Labels & Search** (Phase D essentials) are shipped on `main` (Milestone 1: `#13`, `#14`; PRs `#30`, `#31`, `#32`). Phase C Foliage remains deferred.
2. Layer **3D Travel Routing** on top: navmesh baker (`#15`, the `wowmap-import navmesh` stage), Rust router service + transport graph (`#16`), and Route UI + Walkability debug overlay (`#17`).
3. Milestone 2 Rust work starts from `main`; it does not wait for PR #28, and whoever merges #28 later resolves the overlap.

## 2. Two-layer extensible routing model

- **Layer 1 — Per-continent 3D Recast/Detour navmesh:** Tiled 3D navmesh baked by the `navmesh` stage through `navmesh-rs` (crate `crates/navmesh`, the only crate that declares it). Each ADT (533.33 yards square) is split into a 4 x 4 grid of sub-tiles (`--subtiles-per-adt 4`, or 8 for an 8 x 8 grid; the value is part of the settings hash) and stored as one `WNAV` file per ADT under `TILES_DIR/nav/v1/{mapId}/`, with a `WISL` islands file, a `WHPA` v1 hierarchical pathfinding graph (`hpa-{h}.whpa`, one cluster per baked ADT, contiguous border-edge runs grouped into portal nodes, intra-ADT Detour edges storing per-surface distance breakdowns `ground_yd`, `steep_yd`, `swim_yd`, `indoor_yd`, `elevator_link_ids` and `crossed_area_ids` for O(1) runtime re-weighting across `walk`/`mount60`/`mount100`/`avoidSteep`/`safer`), and `index.json`. A walkability overlay (`WWLK`, one file per world cell) goes to `TILES_DIR/walk/v1/{mapId}/`. Both live as plain files in the `wowmap-tiles` volume (never in Postgres) and load lazily on demand. Polygons store a surface area id; the table of ids, flags, names and producers is `navmesh::area` (`crates/navmesh/src/area.rs`), and this document does not copy it. Changing character movement speed (`walk`, `60%`, `100%`, class travel bonuses) swaps query-time speed multipliers without rebuilding navmesh tiles.
- **Layer 2 — World transport hypergraph:** Directed edges for flight paths, boats, zeppelins, the Deeprun Tram, elevators, and custom WoW Forever crossings, each snapped to its 3D terminal on the navmesh with faction, fare, estimated wait, and discovery rules.
- **Unified output:** Every query returns `legs[]` (`mode`, `segment`, `from`, `to`, `geometry` as `path | straight | points`, `polyline3d` as per-map `{ mapId, coords }` pieces, `durationSec`, `distanceYd`, `fareCopper`, `isEstimated`, `transport`, `warnings[]`) across the eleven leg modes (`walk`, `swim`, `steep`, `flight`, `boat`, `zeppelin`, `tram`, `elevator`, `portal`, `crossing`, `hearthstone`) using raw unscaled world coordinates (`worldXYZ` yards) so new transport modes or multi-stop tours stack cleanly. Full request, response, error, and health schemas live in `docs/route-api.md`.

## 3. 3D collision geometry inputs

All geometry comes strictly from the local read-only `_forever_` client:

- **Frame:** the gather (`bakers::collision`, pinned by `COLLISION_RULES_VERSION` 2) writes frame F: x north, y west, z up, in yards. The output is raw: never baseline-subtracted, compensated or clamped. Frame F, the file-to-world conversions and the importer crate layout are in `docs/webgpu-architecture.md` section 14.
- **Terrain:** `MCNK` / `MCVT` outer and inner heights (4.17-yard vertex spacing). Each cell is a four-triangle fan around its inner vertex, in the fixed order of `chunk_triangles`, wound so the geometric normal points up (`z > 0`). `MCNK.holes` remove whole cells (the high-resolution mask when `MCNK.flags & 0x10000` is set, the 4 x 4 mask otherwise). A chunk with `MCNK.flags & 0x2` (`FLAG_IMPASS`, invisible mountain walls) keeps its triangles, tagged with origin `TerrainImpassable`, and is also listed as an impassable chunk with its bounds and height range.
- **Liquids:** ADT `MH2O` cells (existing-cell bit `row * 8 + col`, deep and fishable attribute bits) and WMO `MLIQ` grids. A WMO group has a liquid only when the group flag `0x1000` is set; a group liquid id with no `MLIQ` grid is a whole-group liquid. The WMO liquid type is resolved from the root flag `0x4`, the group flags, the group liquid id and the first tile's legacy nibble (`resolve_wmo_liquid_type`); a group that does not resolve is counted, never guessed. Each liquid cell carries a floor height per corner: the terrain height of the same chunk, the faces of the group or placement under the cell, or a fallback depth of 2.0 yd; a floor above the surface by more than 0.05 yd is kept and counted.
- **WMOs (buildings, bridges, tunnels, city walls, dams):** `MOVT` with `MOVI` (or `MOVX` when `MOVI` is absent) plus `MOPY`/`MPY2`. A face collides when its flag `0x08` is set, or when `0x20` is set and the detail flag `0x04` is not. Groups with flag `0x80`, flag `0x4000000` or the name "antiportal" are skipped. Doodads of the placement's doodad set (the base set and the selected set, clipped to the doodad list) are placed with the doodad quaternion read as `(x, y, z, w)`, active; a doodad with a bad quaternion or scale uses the documented fallback transform and is counted.
- **M2 collision hulls:** `MD20` physics `bounding_triangles` for rocks, fences, docks, and small wooden bridges, with winding fixed against the stored face normals. Never use visual M2 skins so grass, bushes, and banners never block movement.

## 4. Walkability, slopes, water, hazards, and elevators

- **WoW player slope physics:** **50 deg hard slip ceiling** (`cos(50°) ≈ 0.6428`).
  - `0–46°`: normal walkable ground.
  - `46–50°`: tagged `steep` (higher travel cost, rendered with a dashed warning style on the map, toggleable at query time).
  - `> 50°`: hard blocked.
- **No cliff jumps:** Bidirectional navmesh connections with standard player step height (~0.8 yd) prevent lethal drop-offs and one-way valley traps.
- **Water and hazards:**
  - Shallow water (`< 1.5 yd` depth): normal walk/mount movement.
  - Deep water (`>= 1.5 yd`): forces swim speed (`4.72 yd/s` vs `7.0 yd/s` base run, accounting for dismount) with a coastal cap against fatigue ocean.
  - Hazardous liquids (lava, magma, fel/slime, tar): hard blocked. Two sets decide which liquid cells are hazards, `ADT_HAZARD_LIQUID_TYPES` for `MH2O` and `WMO_HAZARD_LIQUID_TYPES` for `MLIQ`. Both hold the 20 ids 3, 4, 7, 8, 11, 12, 15, 19, 20, 21, 1174, 1177, 1267, 1268, 1269, 1284, 1295, 1347, 1348 and 1349, and `GatherSettings::new` refuses to build when either set disagrees with the client `LiquidType` table.
- **Liquid rule:** a liquid cell makes a swim surface only when its depth over the floor is at least 0.6 yd (`surface_min_depth_yd`); from 1.5 yd (`deep_from_depth_yd`) the area is deep water, below that shallow water. Hazard liquids (the two sets above) become the `Hazard` area at any depth.
- **Elevators and off-mesh links:** Moving vertical lifts (Undercity, Thunder Bluff, Thousand Needles Great Lift, custom lifts) are Recast/Detour `OffMeshConnection` links between the bottom and top floors, read from the curated file (`ROUTE_CURATED_FILE`, elevators of the map). The wait and ride times stay out of the bake: they are not part of a link's geometry hash, so changing them re-bakes nothing. The verify pass of the stage fails an ADT whose link end finds no ground (`link_unattached`).
- **Indoor polygon bit:** Stored in a `WNAV` side table (one bit per polygon per sub-tile in library polygon order; header indoor offset 0 means absent) rather than as a surface area or flag bit, so it never alters the area table or paint/merge orders. For each ground polygon, the area-weighted centroid `p` of its detail triangles (at bias-corrected height) is tested against every C1 collision face whose XY projection contains `p` (edges inclusive within `1e-4` yd) and whose plane height lies within `climb` below or above `p.z`; the nearest face in `z` decides (ties go to the lower C1 triangle id), and the bit is 1 only when that face is a `Wmo` or `WmoDoodad` face of an interior group (`WMO_GROUP_FLAG_INTERIOR`, `0x2000`). Off-mesh polygons always get 0. Product settings enable `indoor_bits = true`; real-data baking is gated on the LC04 check against named buildings.

## 5. Character profile and danger handling

- **Profile (Postgres):** Faction-agnostic schema, validated first on **Horde / Undead**:
  - `name`
  - `faction` (`alliance` | `horde`)
  - `level` (integer 1 to 255)
  - `movementMode` (`walk` | `mount60` | `mount100`)
  - `speedBonusPct` (0 to 100, on foot only)
  - `lockedTaxiNodeIds` (every flight point is unlocked unless listed)
  - `hearthstone { enabled, npcId }`: the innkeeper bind and its optional leg toggle
  - `enemyHubWarnings` (default true)
  - `isDefault`
- **Speeds:** run 7.0 yd/s, swim 4.72 yd/s. The mount factors 1.6 (`mount60`) and 2.0 (`mount100`) are estimated. Steep ground costs a factor of 1.5, and the danger margin is 3 levels.
- **Danger policy:** Never silently block or hide routes through danger. Always compute and return the route with explicit warning badges on legs crossing high-level zones (`zoneMinLevel > playerLevel + 3`) or enemy faction hubs, and automatically surface a **Safer** comparison card whenever a safer alternative exists.

## 6. Transport and zone data sources (Hybrid)

- **Automatic client extraction:** the `_forever_` client tables `TaxiNodes`, `TaxiPath`, `TaxiPathNode`, `AreaTable`, `ContentTuning`, `UiMap` and `UiMapAssignment` give flight networks, fares, flight durations, zone boundaries and zone levels. `wowmap-import route-data` reads them and writes the route files under `TILES_DIR/route/v1/`.
- **Curated local file:** `data/routing/transports.json` (schema `docs/schemas/transports.v1.schema.json`, format in `docs/route-data.md`), read through `ROUTE_CURATED_FILE`.
- **QuestieDB:** a zone-level fallback only (conditional); it is not a source of guards or hubs.
- **Guards:** no data marks guards, so enemy hubs stand in for them (part 03 section 6.6).
- **Curated local config:** Versioned seed/config for server-driven boats, zeppelins, Deeprun Tram, elevators, and custom WoW Forever crossings (such as Zephras Isle). Non-DB2 schedules and waits are flagged `isEstimated: true` until measured in-game.

## 7. Runtime architecture

- **Rust `router` and `routerd` crates + Docker service:** Split into `crates/router` (pure route planner, no I/O) and `crates/routerd` (binary daemon serving C5 over `tiny_http` on port `3103` by default, behind Hono `POST /api/route`), keeping `api/` pure TypeScript and `apps/web` under its 150 KB shell bundle budget.
- **Tile residency, budget, and churn tests:** Residency is `all_resident` when `2.0 * total_file_bytes <= budget / 2`, else `lazy` with a bounded LRU cache under `ROUTER_TILE_BUDGET_MIB` (`2048` MiB default in `docker-compose.yml` with `mem_limit: 4g`; `384` MiB binary fallback) for sub-50 ms typical continent/cross-continent queries (`p95 < 50 ms`). Macro search uses goal-directed A* with a reverse-Dijkstra port heuristic (including separate 0-copper duration and copper-fare bounds for `cheapest`), skips `Walk -> terminal -> Walk` across `fastest`/`cheapest`/`safer`, limits terminal-to-terminal lazy walks (including cross-map ports) to `1,500` yd (preserving `start -> port`, `terminal -> end`, and a single-nearest-taxi fallback within `2,500` yd for remote cross-map ports with no taxi within `1,500` yd), persists short (`<= 1,500` yd) terminal-to-terminal walk edges in `EdgeCache`, checks `WISL` island compatibility before `band_preload`, and starts directly on `large_pool` (`65,535` nodes) when `distance_2d > 800` yd. Include LRU eviction/churn stress tests (`perf.rs` and `routerd bench --churn`) to prevent unbounded memory growth.
- **2.5D vertical alignment:** The router emits raw `worldXYZ` yards; `packages/engine` scales Z by `TERRAIN_EXAGGERATION * tiltFactorFromPitch(pitchDeg)` (`0.55` max exaggeration) so route ribbons and walkability overlays sit flush on displaced terrain, bridges, and elevators.
- **Port allocation:** `routerd` defaults to port `3103` (`ROUTER_PORT`); reserve the `router` service port in `docs/urls.md` before adding the service to Compose.
- **Recast/Detour binding:** `navmesh-rs 0.2.6` (pure Rust) behind the adapter crate `crates/navmesh`, which performs no I/O. The `navmesh` stage in `crates/cli` is the only part with I/O: it gathers collision, bakes, verifies, writes the files and the indexes.
- **Incremental re-bake:** each ADT has an `inputHash` over the settings hash, the bake and collision rule versions, the input files of its bordered box (file id and content key) and the link records with an end in that box. `wowmap-import navmesh` reads `index.json` and bakes only the ADTs whose hash, settings or files changed; `--force` ignores the stored hashes and `--adts AX_AY,...` limits the run to the listed ADTs and leaves the other index entries unchanged. A run with no change publishes nothing. The write rule (lock, `.part` and rename, verify, rotate to `index.prev.json`, nav index before walk index, collect, unlock) is in `crates/AGENTS.md`.
- **Tracing a wrong tile:** (1) inspect `nav/v1/{mapId}/report.json` for the ADT's status, failure kind, height bias, steep samples, border counts and C1 gather stats; (2) run `wowmap-import navmesh --map-id M --explain AX_AY` to print the ADT's request box, settings hash, sorted input file keys, link records, computed `inputHash` and diff against `inputs/{ax}_{ay}.json` as JSON on stdout without taking a lock or writing files; (3) run `wowmap-import collision-check --map-id M --tiles AX_AY --out .me/<task>/check` (with `--export-obj` for one placement) to isolate C1 collision geometry; (4) run `wowmap-import navmesh --map-id M --adts AX_AY --force --debug-dump .me/<task>/dump` to write per-sub-tile `{ax}_{ay}_{sc}_{sr}.input.obj`, `.paints.obj` and `.navmesh.obj` files in frame F (game-derived: keep under `.me/<task>/`) and compare bake inputs, area paints and baked detail triangles; (5) re-bake the ADT (`--adts AX_AY --force`) after fixing the rule and confirm `report.json` and the walkability overlay agree.
- **Live navmesh verification (`navmesh-check`):** `wowmap-import navmesh-check --probes <FILE> [--overlay-sample N]` is read-only on the install and the tiles volume. The local probes JSON (`version: 1`, never committed when holding real coordinates) lists `probes[]` (`name`, `mapId`, `from`/`to` `[x, y, z|null]`, `profile` `"default"` or `"avoidSteep"`, `expectLinkIds`), `doorProbes[]` (4 yd doorway checks) and `snapPoints[]` (`name`, `mapId`, `x`, `y`). For each probe it loads the live hash-checked `WNAV` tiles, paths with `QUERY_NODES_LARGE` (loading `NeedAdts` up to 8 rounds), samples heights every 0.5 yd, and checks wall hits, cliff drops, > 50 deg segments, expected links and nearby destructible WMOs (`MODF` flag `0x1`); with `--overlay-sample N`, it samples seeded texels across baked ADTs and verifies `WWLK` classes against `AdtProbe::from_wnav` (>= 99.5% pass, `wnav_sha8` mismatch exits 1). It prints one JSON report on stdout (`probes`, `doorProbes`, `snapPoints`, `overlay`, `links.mismatched`, `pass`), exiting 0 when checks ran, 1 on a run error, and 2 on aggregated usage problems.
- **Portability note:** Core outputs plain `(mapId, worldXYZ)` waypoint legs; WoW client export/addon remains out of scope per `docs/tech-stack.md`.
- **C6 overlay and UI contract (`apps/web`, `packages/engine`, `packages/api-client`):**
  - Request and response flow (`packages/api-client/src/dto.ts`, `apps/web/src/lib/route/`):

    | Surface | Request / Input | Response / Output | Overlay (`packages/engine/src/layers/route/`) | Panel (`apps/web/src/lib/components/route/`) |
    | --- | --- | --- | --- | --- |
    | Route query | `POST /api/route` (`RouteRequestDto`: `version: 1`, 2 to 8 `stops` in frame F, `profileId`, `options`) | `RouteResponseDto` (`stops[]`, `variants[]`, `unavailable[]`, `warnings[]`, `timing`) | `RouteLayer.setRoute(RouteOverlayInput)` draws per-mode ribbons, snap stubs, transfer arcs, stop markers, x-ray pass | `RoutePanel` renders stop list (`data-route-stop`), variant cards (`data-route-variant`), step list (`data-route-step`), warning badges |
    | Profiles | `GET/POST/PATCH/DELETE /api/profiles` (`ProfileInput`) | `ProfileDto` (`faction`, `level`, `movementMode`, `lockedTaxiNodeIds`, `hearthstone`) | None (speed and danger live in router) | `ProfileSection` and `ProfileEditor` manage default profile and hearthstone bind |
    | Route catalog | `GET /api/route-data/catalog?faction=` | `RouteCatalogDto` (`taxiNodes[]`, `innkeepers[]`) | None | Feeds locked-flight and innkeeper pickers in `ProfileEditor` |
    | Overlay debug | `?debug=route` / `?debug=walkability` (`readDebugFlags` in `apps/web/src/lib/engine-bridge.ts`) | `window.__wowmapDebug` (`probeRouteFlush`, `walkabilityAt`, `counters`) | Allocates flush readback buffer / `r8uint` class target only when flagged; 0 idle submits otherwise | `FpsBadge` exposes `data-<dotted name>` engine counters |

  - Route persistence (`apps/web/src/lib/route/route-persistence.ts`):

    | Key | Schema | Fields | Validation |
    | --- | --- | --- | --- |
    | `wowmap.route` | `RouteStateV1` (`version: 1`) | `open`, `stops` (0 to 8 `RouteStopV1` in frame F, label `<= 200` chars), `profileId`, `options` (`avoidSteep`, `useHearthstone`), `variant` (`fastest \| safer \| cheapest \| groundOnly`) | Aggregated fail-fast: invalid JSON, unknown version, or out-of-range fields log one `route.storage.ignored` warning with all reasons and return `null` |

- **Client frame F and display height (`packages/engine/src/tiles/client-frame.ts`, `display-height.ts`):**
  - Frame F is per map (`x` north, `y` west, `z` up, raw yards, origin at NW corner of ADT `(32, 32)`). `MapFrameTable` converts between frame F and the shared 128 x 128 ADT engine plane (`x` east, `y` south, `TILE_YD = 1600 / 3`) using each map's `worldX`, `worldY`, `footprint` and `displayBaselineZ` from `GET /api/maps`.
  - Structure points use the buildings display-height rule (`bakedStructureHeight` in `packages/engine/src/tiles/display-height.ts`, matching `crates/bakers/src/buildings/mod.rs` and `mesh.rs`): subtract map `displayBaselineZ`, apply `MIN_BUILDING_Z_YARDS = -10`, compensate non-mega placements (`extentYd < 250` or `m2`) above their anchor by `1 / 0.55` (`TERRAIN_EXAGGERATION_COMPENSATION = 0.55`), and scale into displayed yards via `displayedZ(b, pitchDeg) = TERRAIN_EXAGGERATION * tiltFactorFromPitch(pitchDeg) * b` (`0` below the terrain flat threshold `1e-4`).
- **Display baseline rule:** Each drawable map stores `display_baseline_z` (`min_terrain_z` in `crates/bakers/src/world.rs`, persisted by `crates/cli/src/db/maps.rs`, returned by `GET /api/maps` as `displayBaselineZYards`). DEM, buildings, foliage and engine overlays all subtract that same per-map baseline; raw collision and router coordinates never subtract it.
- **Single-conversion rule (L67):** Every route stop, leg point and `WWLK` vertex travels in raw client frame F (`worldXYZ` yards). Only `packages/engine/src/tiles/` (`client-frame.ts`, `display-height.ts`) converts to engine plane or displayed Z; UI, API and router code never subtract baselines or apply `TERRAIN_EXAGGERATION`.

## 8. Map UX and validation corridors

- **Multi-stop Route panel (`apps/web`):** Supports `A -> B -> ...` stops picked via 3D map click, markers, or search. Lazy-load the panel on first open to stay within the `150 KB` gzip shell bundle budget (`121.3 KB` after M1, `~28.7 KB` headroom).
- **Comparison cards:** `Fastest`, `Safer` (auto-added when fastest crosses danger), `Cheapest / Eco`, and `Ground-only`, displaying total time, copper fare, warning/estimated badges, and an expandable step list.
- **3D route ribbon (`packages/engine`):** Color-coded per leg mode (`walk`, `swim`, `flight`, `boat`, `zeppelin`, `elevator`, `steep`).
- **Unwalkable click snap:** Clicking a roof, ocean, or cliff snaps within ~40 yd to the nearest walkable navmesh point with a dashed stub and notice; unreachable destinations fail cleanly without drawing fake straight lines.
- **Walkability debug overlay:** Toggleable 3D overlay coloring terrain/buildings by surface class so mountain passes, water, hazards and off-mesh links can be inspected directly. New engine layers for route/walkability must cap residency slots to pool capacity, protect active `uploading` slots in `VramLru`, cancel off-screen `UploadQueue` jobs, schedule via `PRIORITY_BAND_*` below `imagery`/`dem`, align 2.5D `heightRangeYards` with terrain, and keep idle frames at `0`.
  - Class table (`packages/engine/src/tiles/walk-classes.ts`, `WALK_CLASSES` / `WALK_LEGEND`):

    | Raster class | Overlay class | Legend key | Colour | Alpha | Pattern |
    | --- | --- | --- | --- | --- | --- |
    | `0` (void) | `null` (not drawn) | `null` | `transparent` | `0` | `solid` |
    | `1` (fatigue) | `fatigue` | `fatigue` | `#5B3FD1` | `0.45` | `waveHatch` |
    | `2` (deep water) | `swim` | `swim` | `#2F80ED` | `0.45` | `solid` |
    | `3` (shallow water) | `walkable` | `walkable` | `#34C759` | `0.45` | `solid` |
    | `4` (hazard) | `blocked` | `hazard` | `#E5484D` | `0.45` | `solid` |
    | `5` (impassable) | `blocked` | `impassable` | `#E5484D` | `0.45` | `diagonalHatch` |
    | `6` (off-mesh link) | `link` | `link` | `#22D3EE` | `0.45` | `arcDiscs` |
    | `7` (steep 46-50 deg) | `steep` | `steep` | `#F2A900` | `0.45` | `hatch45` |
    | `8` (ground) | `walkable` | `walkable` | `#34C759` | `0.45` | `solid` |
    | `16` (too steep) | `blocked` | `tooSteep` | `#E5484D` | `0.45` | `crossHatch` |
    | `17` (hole) | `hole` | `hole` | `#A855F7` | `0.45` | `outlineHatch` |
    | `18` (obstructed) | `blocked` | `obstructed` | `#E5484D` | `0.45` | `dots` |
    | missing cell (`204`/`failed`/`pending`) | `noData` | `noData` | `#808080` | `0.30` | `noDataHatch` |

- **Live Playwright pass (`apps/web/scripts/live-route-check.mjs`, LC34):** Alongside `mise run bench`, the lead runs `runLiveRouteCheck(page, corridors, options)` through the repository's Playwright MCP server (`.mcp.json`, `@playwright/mcp`; `playwright` is not an npm dependency), one browser session at a time, against the local compose stack with the `web` image rebuilt with current `GIT_COMMIT` and `GIT_BRANCH`.
  - Real corridor coordinates stay local in `.me/m2-routing/live/corridors.json` (never committed); `apps/web/scripts/live-corridors.example.json` provides a synthetic two-corridor example on invented maps `9001` and `9002`. Screenshots and JSON summaries stay under `.me/m2-routing/live/`; GitHub issue evidence carries numbers only.
  - Per corridor, the pass loads `wowmap.route` with `?debug=route&debug=walkability`, captures 2D and 2.5D (pitch 30 and 55) screenshots with walkability off and on, runs `window.__wowmapDebug.probeRouteFlush(512)`, hovers and selects each leg, samples 500 seeded pixels via `walkabilityAt`, lists `detailStretches` (`doodad` and undrawn `m2` stretches for sign-off), verifies reload persistence, and measures a 5 s no-debug idle window.
  - Pass gates (status `0` pass, `1` gate failed, `2` cannot run): terrain excess p95 `<= 0.05` displayed yd; structure excess p95 `<= 0.25` displayed yd; `route.structureWithoutPlacement === 0`; walkability agreement `>= 99%` of scored pixels; `walkability.thrash === 0` and `walkability.evictedWhileDesired === 0`; idle `0` rAF and `0` GPU submits over `>= 5` s; `0` console errors, `0` uncaptured GPU errors and `0` lazy-clear warnings; required samples (`elevator`, `zeppelinBlend`, `bridge`, `tunnel`) present in the corridors listing them; panel reopens with the same stops on reload.
- **Initial validation corridors (Horde Undead):**
  - Brill -> Undercity (tests Undercity elevator off-mesh link and WMO interior navigation).
  - Tirisfal Glades -> Silverpine Forest -> Hillsbrad Foothills (tests level-12 safe route vs Western Plaguelands level 50+ warning + `Safer` card).
  - Tirisfal Glades zeppelin tower -> Orgrimmar / Grom'gol (tests zeppelin terminal snapping and `isEstimated` wait).
  - Mountain pass / bridge / tunnel checks (e.g., Dun Morogh / Loch Modan tunnels and stone bridges).
