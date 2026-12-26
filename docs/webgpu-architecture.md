# WebGPU Architecture

Technical architecture for the WebGPU renderer, the UI shell, the asset formats and the Rust importer. The stack and constraints are in `docs/tech-stack.md`; the performance targets and scorecard are in `docs/perf-validation.md`. This document describes how the parts fit together and where each rule is enforced.

## 1. Repository layout (target)

```
apps/web/                  Svelte 5 SPA (Vite, shadcn-svelte, Tailwind v4). UI only.
packages/engine/           @wowmap/engine. WebGPU renderer. Framework-agnostic.
packages/api-client/       @wowmap/api-client. Typed client for /api. DTO types.
api/                       Hono API (unchanged path). Search endpoint added.
db/migrations/             SQL migrations (search extensions and indexes added).
crates/wowread/            Rust: pure parsers.
crates/bakers/             Rust: pure transforms and encoders.
crates/navmesh/            Rust: pure adapter over the Recast and Detour port (frame, keys, areas, settings, hashes).
crates/router/             Rust: pure route planner (C5 types, cost model, navmesh oracle seam, search, cache).
crates/routerd/            Rust: binary routerd (router daemon I/O, threads, HTTP, logs).
crates/impostor/          Rust: headless wgpu foliage impostor baker.
crates/basis/             Rust: safe wrapper around the Basis Universal UASTC encoder.
crates/cli/                Rust: binary wowmap-import (I/O, threads, logs, Postgres writes, wgpu impostor adapter).
docs/                      Architecture, tech stack, performance baselines, travel routing, local URLs.
scripts/                   Repository scripts (bundle-size, crate graph, traces, annotations).
tools/log-viewer/          Import log viewer (unchanged).
```

## 2. Module diagram

```mermaid
graph LR
  subgraph UI["apps/web (UI, Svelte 5)"]
    Shell[shell and splash]
    Panels[lazy panels]
    Bridge[EngineBridge: typed commands and events]
    Store[runes stores]
  end

  subgraph ENG["packages/engine (@wowmap/engine)"]
    API[public API: index.ts]
    Compose[compose.ts: composition root]
    Core[core interfaces]
    Pure[pure modules: camera math, LOD, budgets, parsers]
    Adapters[GPU adapters: device, resources, passes]
    Layers[layers: terrain, imagery, water, buildings, foliage, overlay, labels, icons]
    Workers[worker pool and decode workers]
  end

  subgraph CLIENT["packages/api-client"]
    Client[typed client and DTOs]
  end

  subgraph RUST["crates/"]
    CLI[cli: wowmap-import]
    Basis[basis: UASTC encoder]
    Impostor[impostor: wgpu baker]
    Routerd[routerd: wowmap-router]
    Router[router: pure planner]
    Navmesh[navmesh: pure adapter]
    Routedata[routedata: pure formats]
    Bakers[bakers: pure transforms]
    Wowread[wowread: pure parsers]
  end

  API2[api: Hono, /api/*]
  PG[(Postgres + PostGIS)]
  CADDY[Caddy: app, /tiles/*, /api/* proxy]
  TILES[(tile volume, read-only in Caddy)]

  Shell --> Bridge
  Panels --> Bridge
  Store --> Bridge
  Bridge -->|public API only| API
  Shell -->|public API only| Client
  Client --> API2
  API2 --> PG
  API --> Compose
  Compose --> Core
  Compose --> Adapters
  Compose --> Workers
  Layers --> Core
  Layers --> Pure
  Adapters --> Core
  Workers --> Pure
  CLI --> Bakers
  CLI --> Wowread
  CLI --> Navmesh
  CLI --> Routedata
  CLI --> Impostor
  CLI --> Basis
  Basis --> Impostor
  Impostor --> Bakers
  Bakers --> Wowread
  Bakers --> Navmesh
  Router --> Navmesh
  Router --> Routedata
  Routerd --> Router
  Routerd --> Navmesh
  Routerd --> Routedata
  CLI -->|writes| TILES
  Routerd -. reads .-> TILES
  CADDY --> TILES
  Bridge -. loads .-> CADDY
```

Dependency rules, as a table (enforced in section 19):

| From                  | May import                                                   | Must not import                                                  |
| --------------------- | ------------------------------------------------------------ | ---------------------------------------------------------------- |
| `apps/web`            | `@wowmap/engine` entry, `@wowmap/api-client` entry           | engine internals, `api/`, `db/`                                  |
| `packages/engine`     | its own modules, `core` interfaces                           | `apps/web`, Svelte, Tailwind, shadcn, i18n, `@wowmap/api-client` |
| engine pure modules   | nothing from WebGPU, DOM, `self`, `navigator`, `performance` | any GPU or DOM API                                               |
| engine layers         | `core` interfaces, pure modules, their own adapter           | other layers, the device adapter, the composition root           |
| `packages/api-client` | DTO types                                                    | `apps/web`, the engine                                           |
| `crates/wowread`      | std types and pure crates                                    | `std::fs`, `std::net`, `std::env`, `std::process`, `std::thread` |
| `crates/bakers`       | `wowread`, `navmesh`, pure crates                            | I/O, threads, logging crates                                     |
| `crates/impostor`     | `bakers`, pure crates and headless `wgpu`                    | `std::fs`, `std::net`, `std::env`, `std::process`, other crates  |
| `crates/basis`        | `impostor`, `basis-universal`                                | other workspace crates (`unsafe` scoped strictly to FFI wrapper) |
| `crates/navmesh`      | std types and pure crates (the only crate naming `navmesh-rs`) | I/O, threads, logging crates, any workspace crate              |
| `crates/routedata`    | std types and pure crates                                    | I/O, threads, logging crates, any workspace crate              |
| `crates/router`       | `navmesh`, `routedata`, pure crates                          | I/O, threads, logging crates                                   |
| `crates/routerd`      | `router`, `navmesh`, `routedata`, I/O, HTTP and logging crates | nothing (top of the router graph)                            |
| `crates/cli`          | `wowread`, `bakers`, `navmesh`, `routedata`, `impostor`, `basis`, I/O and logging crates | nothing (top of the importer graph) |

## 3. Engine subsystems and interfaces

Each subsystem is an interface in `core/`, with one implementation created in `compose.ts`. Pure logic and adapters are
separate files; only adapters touch the GPU.

| Subsystem  | Interface (core)            | Pure part (unit-tested)                                   | Adapter part (GPU or I/O)                             |
| ---------- | --------------------------- | --------------------------------------------------------- | ----------------------------------------------------- |
| Device     | `DeviceAdapter`             | feature set to request, capability report                 | `GPUAdapter`, `GPUDevice`, device-lost handling       |
| Clock      | `Clock`                     | time arithmetic, scale, pause, reduced motion             | none (time source is injected)                        |
| Frame loop | `FrameLoop`                 | activity decision: should a frame run (pure)              | `requestAnimationFrame` scheduling                    |
| Camera     | `Camera`                    | state, limits, RTC matrices, tilt projection, transitions | none                                                  |
| Scheduler  | `Scheduler`                 | priority queue, cancellation bookkeeping                  | none                                                  |
| Budgets    | `UploadBudget`, `CpuBudget` | byte and time accounting per frame                        | none                                                  |
| Workers    | `WorkerPool`                | job model, stale marking, result routing                  | `Worker` objects, transfers                           |
| Registry   | `ResourceRegistry`          | descriptors, dependency order, LRU classes                | none                                                  |
| Textures   | `TexturePool`               | LRU decisions, mip selection                              | `GPUTexture`, `writeTexture`                          |
| Buffers    | `BufferPool`                | range allocation, dirty ranges                            | `GPUBuffer`                                           |
| Tiles      | `TilePlanner`               | quadtree selection, screen-space error, culling           | none                                                  |
| Layers     | `Layer`                     | per-layer selection and state machine                     | pipelines, bind groups, passes                        |
| Picking    | `PickService`               | id-to-feature mapping                                     | id buffer, staging read-back                          |
| Stats      | `StatsSink`                 | window aggregation, percentiles                           | GPU timestamp queries                                 |
| Logger     | `Logger`                    | record shape, redaction                                   | OpenTelemetry exporter; console mirror in development |

Composition root (`compose.ts`), in outline:

```ts
export async function createEngine(options: EngineOptions, device: GpuDeviceHandle): Promise<Engine> {
  const logger = createLogger(options.logSink ?? consoleSink);
  const clock = createClock(options.clock);
  const stats = createStats(); // pure aggregation
  const resources = createRegistry();
  const textures = createTexturePool(device.gpu, resources, logger);
  const buffers = createBufferPool(device.gpu, resources, logger);
  const budgets = createBudgets(options.budgets);
  const workers = createWorkerPool({ size: hardwareWorkers(), logger });
  const camera = createCamera(options.camera);
  const planner = createTilePlanner();
  const frame = createFrameLoop({ clock, budgets, scheduler, device });
  // layers are created by the caller and added through engine.addLayer
  return assemble({ ... }); // returns the Engine facade
}
```

Rules that keep this testable:

- Constructors take interfaces. A test passes a fake `DeviceAdapter`, a fake `Clock` and a fake `WorkerPool`.
- No module reads a global. `hardwareWorkers()` is called once in `compose.ts`, and the value is passed down.
- The facade `Engine` is the only object the app holds. It delegates to subsystems and exposes no internal field.

## 4. Frame loop and budgets

One frame (`FrameLoop.tick`), in order:

1. **Time:** `now = clock.advance(rafTimestamp)`. Pure: the clock turns the raw timestamp into scaled time.
2. **Input:** apply queued camera intents (pan, zoom, rotate, tilt) to the float64 camera state.
3. **Transitions and animations:** tick camera transitions and registered animations on the clock. Collect `needsFrame`
   flags from every layer that reported activity in the previous frame.
4. **Planning (CPU, per layer):** `layer.update(frame, budgetView)`. The layer asks the `TilePlanner` for visible tiles,
   queues requests in the `Scheduler` with priority (distance or screen-space error), and cancels requests that left the view.
5. **Completions:** drain worker results. For each completed job, the `ResourceRegistry` records the descriptor, and the
   upload is queued. A completed upload waits for budget.
6. **Uploads under budget:** take bytes from the shared `UploadBudget` (2 MiB per frame, default) and time from the
   `CpuBudget` (4 ms, default). The first item of the frame always runs. Items over budget stay queued and request the next frame.
7. **Encode:** one command encoder. Compute passes (foliage culling), then the opaque pass, shadows, transparent and
   surface pass, and the picking pass when a pick is pending.
8. **Submit and stats:** submit once. Record frame time, CPU phase times, upload bytes and draw counts.
9. **Schedule the next frame:** a frame is requested only when one of the activity conditions holds (section 9).

Budget defaults and their reasons:

| Budget                                     | Default                      | Reason                                                          |
| ------------------------------------------ | ---------------------------- | --------------------------------------------------------------- |
| Upload bytes per frame                     | 2 MiB (shared by all layers) | Byte budget prevents GPU-process saturation from upload volume. |
| CPU time for uploads and decodes per frame | 4 ms                         | Leaves room in the 6.94 ms frame at 144 FPS.                    |
| Single write size                          | at most 1 MiB per call       | No single call stalls the GPU process.                          |
| Fade duration                              | 250 ms                       | Dithered fade for LOD and pages.                                |
| Hover and highlight tween                  | 150 ms                       | Responsive, no pop.                                             |

## 5. Workers and data flow

```mermaid
sequenceDiagram
  participant L as Layer (main)
  participant S as Scheduler (main)
  participant W as Worker pool
  participant R as ResourceRegistry (main)
  participant U as Upload queue (main)
  L->>S: request(tile, priority, abort token)
  S->>W: job {kind, url, version} (fetch and decode in worker)
  W-->>S: result {bytes or ImageBitmap, transferred}
  S->>R: register descriptor
  R->>U: enqueue upload
  U->>U: take budget, write subresources
  U-->>L: resource ready (next frame samples it)
```

- Job kinds: `ktx2` (fetch, Basis transcode to the chosen format), `webp` (fetch, `createImageBitmap`, fallback only),
  `wmb2` (fetch, meshopt decode of vertex and index streams, parse), `wti1` (fetch, parse), `wmsh` (fetch, parse),
  `png-terrain` (fetch, Terrain-RGB as RGBA8 for the DEM texture), `json` (fetch, validate against the format version).
- Each job carries the asset version (`importedAtMs`) in its URL. A stale job (tile left the view) is marked and its result discarded on arrival.
- Transfer: `ArrayBuffer` and `ImageBitmap` are transferred. `SharedArrayBuffer` is used only for measured paths
  and requires COOP and COEP.
- Worker code imports the same pure decoders that unit tests call. There is no second implementation.

## 6. GPU resources and allocation rule

- `ResourceRegistry` stores descriptors (size, format, mip levels, class, source URL and version). It does not own GPU
  objects. The adapters (`TexturePool`, `BufferPool`) own the GPU objects and are rebuilt from the registry after device loss.
- Resource classes: `imagery`, `dem`, `building-texture`, `foliage-page`, `instance-buffer`, `near-mesh`, `glyph-atlas`,
  `icon-atlas`, `id-buffer`. Each class has a VRAM budget and an LRU list.
- **Allocation rule:** a texture is created with only the mip levels it will hold. Every layer and level is written
  in full (`queue.writeTexture` per subresource) before the first sample. A texture that is not fully written is not
  bound. This prevents lazy zero-initialisation by the GPU driver.
- Eviction never removes a resource referenced by the current frame. The LRU is updated when a layer uses a resource in `encode`.
- Device loss: all adapters are discarded; the registry replays creation in dependency order (buffers, then textures,
  then bind groups and pipelines), using cached bytes where present.

## 7. Layers

Every layer implements `Layer` (`packages/engine/src/core/layer.ts`). Lifecycle:

```mermaid
stateDiagram-v2
  [*] --> Created
  Created --> Initialising: init(ctx)
  Initialising --> Ready: pipelines created
  Initialising --> Failed: error (logged, layer hidden)
  Ready --> Ready: update / encode
  Ready --> Hidden: setLayerVisible(false)
  Hidden --> Ready: setLayerVisible(true)
  Ready --> Disposed: dispose()
  Hidden --> Disposed: dispose()
  Failed --> Disposed: dispose()
```

- `update` is CPU only. It returns `LayerActivity { needsFrame, activeAnimation }`.
- `encode` records only. A hidden layer is not updated or encoded.
- Every layer ships: its pure planner (unit-tested), its adapter (headless WebGPU-tested), and a contract test against a
  fake device. Contract tests check the lifecycle, the hidden-layer rule, and that `needsFrame` is reported only when work is pending.

Layer summary:

| Layer     | Pure part                                                      | Adapter part                                                      | Phase |
| --------- | -------------------------------------------------------------- | ----------------------------------------------------------------- | ----- |
| Imagery   | quadtree, mip selection, overzoom                              | KTX2/WebP texture array of tiles, quad draw                       | A     |
| Terrain   | DEM grid LOD, skirts, culling                                  | shared grid, vertex-shader heightfield                            | A     |
| Water     | category and flow decode, `WCST` coast field / Chamfer fallback| per-category procedural shader, draped RTC ground plane           | B     |
| Buildings | tile order, LOD tier choice (`silhouette`/`chunk`/`detail`), texture residency | `WMB2` v2/v3 buffers, texture array pool, lit shader, pick pass | B     |
| Foliage   | LOD decision (pixel height, hysteresis), page need, fade state | compute culling, indirect draws, impostor and near-mesh pipelines | C     |
| Shadows   | contact disc placement                                         | blended disc pipeline                                             | C     |
| Overlay   | polyline and polygon triangulation, line width in pixels       | instanced quads, depth-tested against terrain                     | D     |
| Labels    | UTF-8 glyph shaping, priority 2D AABB collision culling        | MSDF pipeline, single-batch instanced quads, fallback atlas       | D     |
| Icons       | pin state, 150 ms hover/selection tweens, dirty-range packing                 | KTX2 v2 icon atlas, instanced screen-space sprites, pick pass                                          | D     |
| Route       | `layers/route/{planner,classify,styles}.ts`: frame F to plane, sample packing, `WWLK` structure classification | `layers/route/{layer,adapter}.ts`, `PRIORITY_BAND_ROUTE`: 2D/2.5D ribbons, x-ray pass, leg picking, optional `?debug=route` readback | M2    |
| Walkability | `layers/walkability/planner.ts`, `tiles/walk-classes.ts`: desired cells, bounded residency LRU, arena packing | `layers/walkability/{layer,adapter}.ts`, `PRIORITY_BAND_WALKABILITY`, `walkability` VRAM class (128 MiB default): terrain drape, surface triangles, off-mesh links, optional `?debug=walkability` `r8uint` class target | M2    |

## 8. Tiles, terrain and LOD

- **World grid:** 128 x 128 ADT cells, one cell = 1600/3 yards, world extent 68,266.67 yards. The imagery quadtree maps
  zoom z to 512 px tiles over the whole grid (z0 = one tile over the grid; z8 = 256 x 256 tiles). The DEM stops at z7.
- **Selection:** `TilePlanner` walks the quadtree from the root. A node is refined while its projected error is above
  a threshold (pixels) and its children are needed. Overzoom beyond z8 reuses z8 data with a 2-level limit.
- **Terrain mesh:** one shared grid per LOD (for example 64 x 64 quads per DEM tile), an index buffer per LOD, skirts
  on the edges. The vertex shader samples the DEM texture and decodes Terrain-RGB (`height_yards = -10000.0 + (R*65536 + G*256 + B) * 0.1`). The exaggeration
  constant comes from the shared constants file (`TERRAIN_EXAGGERATION`).
- **Precision:** world positions are float64 on the CPU. Each tile has an origin (float64). Its vertices are float32 offsets
  from the origin, and the origin is subtracted from the camera position in float64 before the cast (RTC).
- **Depth:** reversed-Z, `depth32float`, so precision is kept at the 68,000-yard scale.
- **Displayed terrain surface (`TerrainSurfaceSource`):** `packages/engine/src/core/terrain-surface.ts` defines the read-only view of the terrain as drawn this frame (`frameBuffer`, `recordOffsetBytes`, LOD `batches` in 32/16/8-quad order, `dem` texture view/sampler, RTC origin, `generation`). The terrain layer publishes it and overlay layers (`walkability`, `route`) sample it with `packages/engine/src/tiles/terrain-surface.wgsl` instead of duplicating the terrain height function.

## 9. Animation system

- **Clock:** `EngineClock` holds `scaledTime`, `paused`, `timeScale`, `reducedMotion`. It is advanced once per frame from
  the raw timestamp. All animated values are functions of `clock.now()` or are tweens owned by the clock.
- **Tweens:** `Tween { from, to, duration, easing, onUpdate, onDone }`. Easings come from the same token set as the UI
  (`standard`, `emphasized`), implemented as pure functions.
- **Animation registry:** an animation registers itself with an active flag. The frame loop schedules the next frame when at
  least one registered animation is active.
- **Idle rule:** when no camera transition, no inertia, no active animation, no pending upload and no `needsFrame` exists,
  no frame is scheduled. The stats `framesSkipped` counter records each skipped frame.
- **GPU-side animation:** water flow, wind sway, pin pulse and transport positions are evaluated in shaders from the clock
  uniform. Transports use a route buffer (arc-length samples) and a vehicle record buffer; the CPU updates a record only
  when a schedule changes.
- **Reduced motion:** the clock reports `reducedMotion`. Each animated shader reads a flag: the water is frozen at its
  first frame, wind and pulse amplitudes are zero, and transports are placed at their current position without motion.
  Tweens complete immediately.
- **Future skeletal animation:** an instance-group bone buffer slot is reserved in the instance layout. Not built yet.

## 10. Foliage pipeline

1. `WTI1` instance tiles are parsed (pure) and their instance buffers stay resident inside the instance-buffer budget.
2. A compute pass per visible tile computes, per instance: frustum visibility, distance band, pixel height (with
   hysteresis from the previous frame), and the species LOD bucket. It appends visible instances into per-bucket lists and
   writes the instance count of each bucket into an indirect argument buffer.
3. The render pass issues one `drawIndexedIndirect` per species and LOD bucket. Impostor draws read the page atlas
   (`texture_2d_array`, KTX2 page). Near-mesh draws read the mesh and its atlas for instances above the near threshold.
4. Without `indirect-first-instance`, each draw uses `firstInstance` 0 and reads its base from a per-draw uniform.
5. Fades (LOD and page-in) are dithered with the 64 x 64 blue-noise texture and advance on the clock.

## 11. Labels and icons

- **MSDF:** the build step generates an MSDF atlas and a metrics JSON for the es and en character sets. The
  shader samples the three channels, takes the median, and uses screen-space derivatives for an anti-aliased edge of
  constant width. The result stays crisp at any zoom and tilt.
- **Batches:** labels are grouped by atlas. One draw per batch. The label planner (pure) decides visibility and collisions
  from projected positions each frame; positions only change when the camera moves.
- **Icons:** one KTX2 atlas (Basis UASTC + Zstd). Instances carry sprite index and state (hover, highlight, pulse phase).

## 12. Picking

- An `r32uint` id texture is rendered only when a pick is pending: each pickable instance writes its id.
- The read-back copies one pixel into a staging buffer; `mapAsync` resolves on a later frame (one frame of latency).
- The pick service maps ids to features through a pure table built when the layer encodes.
- **Depth pick (`PickResult.surface`):** `packages/engine/src/picking/pick-service.ts` copies the picked pixel's depth alongside its id in a 512-byte staging buffer (id at offset 0, depth at offset 256) and unprojects `(x, y, depth)` into `PickResult.surface` (`{ x, y, displayedZ }` in engine-plane yards and displayed yards, or `null` on background depth). `PICK_DEPTH_SOURCE` in `packages/engine/src/tiles/overlay-variants.ts` selects `"r32float"` (second colour attachment, default after LC32 proved WebGPU rejects partial 1x1 `CopyTextureToBuffer` on `depth32float`) or `"depth-copy"` (alternative copy from `depth32float`). Each readback logs `pick.depth_copy_probe` at debug level with `{ source, depth }`.

## 13. Asset formats

Each versioned format documents its magic, version, header layout, record layout, endianness and golden test under `docs/`. Summary:

| Format            | Version                                                                                                                | Container and encoding                                           | Used by       |
| ----------------- | ---------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------- | ------------- |
| World imagery     | KTX2 v2 container, Basis UASTC + Zstd supercompression, version field in key-value data                                | per tile, `/tiles/world/{z}/{x}/{y}.ktx2`; WebP kept as fallback | imagery layer |
| DEM               | Terrain-RGB PNG (kept)                                                                                                 | `/tiles/dem/{z}/{x}/{y}.png`                                     | terrain       |
| Liquids           | RGB PNG (kept)                                                                                                         | `/tiles/world/liquids.png`, R category, G/B flow                 | water         |
| Maelstrom texture | Lossless `512 x 512` RGB8 PNG (optional; baked by `wowmap-import maelstrom` from client whirlpool BLPs; R primary swirl, G secondary swirl, B masked highlight crests; rendered by the lazily compiled `maelstrom.wgsl` alpha-blended overlay pass when present and in view, with procedural fallback in `water.wgsl` when absent) | `/tiles/world/maelstrom.png`                                     | water         |
| Coast field       | `WCST` v1 (little-endian): 20-byte header (`magic="WCST"`, `u32 version=1`, `u32 width`, `u32 height`, `f32 maxDistCells`) + `width * height` `u8` distances (`0`=land, `255`=deep ocean) | `/tiles/world/coast.bin`                                         | water         |
| Buildings         | `WMB2` v3 (little-endian): 16-byte header (`magic="WMB2"`, `u32 version=3`, `u32 vertexCount`, `u32 batchCount`), 16-byte v3 extension (`u32 indexCount`, `u32 vertexStreamBytes`, `u32 indexStreamBytes`, `u32 flags` bit 0=KTX2), `batchCount * 12`-byte batch table (`textureFdid`, `firstIndex`, `indexCount`; bit 31=foliage), meshopt v0 vertex stream (28 B stride) + meshopt v1 `u32` index stream | `/tiles/3d/{wx}_{wy}.wmb`                                        | buildings     |
| Building textures | KTX2 Basis UASTC + Zstd (WebP fallback)                                                                                | `/tiles/3d/tex/{fdid}.ktx2`                                      | buildings     |
| Foliage instances | `WTI1` (kept)                                                                                                          | `/tiles/foliage/{wx}_{wy}.wti`                                   | foliage       |
| Foliage pages     | KTX2 array, one species per page (256 layers), per-level Zstd                                                          | `/tiles/foliage/pages-z/*.ktx2`                                  | foliage       |
| Near meshes       | `WMSH` v1 (kept)                                                                                                       | `/tiles/foliage/species/*.wmesh`                                 | foliage       |
| Glyph atlas       | 3-channel MSDF PNG (`glyphs.png`) + `metrics.json` v1 (`version=1`, `fontFamily`, `atlas{width,height,distanceRange,size}`, `metrics{lineHeight,ascender,descender}`, `glyphs[]` covering ES/EN charset) | `/tiles/ui/glyphs/*`                                             | labels        |
| Icon atlas        | KTX2 v2 (`icons.ktx2`, RGBA8 ZLIB or Basis UASTC + Zstd) + `index.json` v1 (`version=1`, `atlas{width,height,file}`, `sprites{name:{x,y,w,h,anchorX?,anchorY?}}`) | `/tiles/ui/icons/*`                                              | icons         |
| Area grid         | `WARG` v1 (little-endian): 28-byte header (`magic="WARG"`, `u32 version=1`, `u32 map_id`, `u16 adt_min_x`, `u16 adt_min_y`, `u16 adt_cols`, `u16 adt_rows`, `u32 cell_count`, `u32 reserved=0`) + `cell_count` `u32` `MCNK` area ids; owner part 03 / `routedata`, see `docs/route-data.md` | `route/v1/areas/{mapId}-{h}.warg` (local)                        | route router  |
| Route snapshot    | JSON, `format` `wowmap-route-snapshot`, `version` 1; owner part 03 / `routedata`, see `docs/route-data.md`            | `route/v1/snapshot-{h}.json` (local)                             | route router  |
| Route index       | JSON, `format` `wowmap-route-data`, `version` 1; owner part 03 / `routedata`, see `docs/route-data.md`                | `route/v1/index.json` (local)                                    | route router  |
| Curated transports | JSON, `format` `wowmap-transports`, `version` 1; owner part 03 / `routedata`, see `docs/route-data.md`               | `data/routing/transports.json` (local)                           | route importer |
| Navmesh tiles     | `WNAV` v1 (little-endian, `magic="WNAV"`, `u16 version=1`); indoor side table present in product tiles (`indoor_bits = true`); readers reject another version with a typed error; owner part 02 / `navmesh` | under `/tiles/nav/v1` (local)                                    | route router  |
| Island table      | `WISL` v1 (little-endian, `magic="WISL"`, `u16 version=1`, 32-byte header); readers reject another version with a typed error; owner part 02 / `navmesh` | under `/tiles/nav/v1` (local)                                    | route router  |
| Hierarchical nav  | `WHPA` v1 (little-endian, `magic="WHPA"`, `u16 version=1`, 48-byte header, ADT table with `WNAV` SHA-256, portal table, edge table with `ground_yd`/`steep_yd`/`swim_yd`/`indoor_yd` breakdowns and flat `link_pool`/`area_pool`); readers reject another version with a typed error; owner `navmesh::whpa` | `nav/v1/{mapId}/hpa-{h}.whpa` (local)                            | route router  |
| Navmesh index     | JSON, `format` `wnav`, `version` 1; owner part 02 / `navmesh`                                                          | `/tiles/nav/v1/index.json` (local)                               | route router  |
| Walk overlay      | `WWLK` v1 (little-endian, `magic="WWLK"`, `u16 version=1`, 64-byte header, 512 by 512 run-length raster of area classes, surfaces mesh, links, source rows); readers reject another version with a typed error; owner part 02 / `bakers::walk`, engine reader `packages/engine/src/formats/wwlk.ts`, golden fixture `crates/bakers/tests/fixtures/wwlk/synthetic-v1.{wwlk,json}` | under `/tiles/walk/v1` (local)                                   | route overlay |
| Walk index        | JSON, `format` `wwlk`, `version` 1; owner part 02 / `navmesh`, engine reader `packages/engine/src/tiles/walk-index.ts` | `/tiles/walk/v1/index.json` (local)                              | route overlay |
| Index files       | JSON with `version`                                                                                                    | `/tiles/**/index.json`                                           | all           |

Rules:

- A version bump updates the schema documentation and golden tests in the same change.
- Readers reject unknown versions with a typed error. A reader never guesses a layout.
- Encoders are deterministic for a given input and encoder version, so golden tests are stable.

## 14. Importer architecture (Rust)

- **Crates and dependencies:** `cli` depends on `bakers`, `navmesh`, `routedata` and `wowread`; `bakers` depends on `wowread` and `navmesh`.
  `wowread`, `navmesh` and `bakers` are pure (section 2 rules). Only `navmesh` declares `navmesh-rs`.
- **Reader (`wowread`):** BLTE, archive and index parsing, root and DB2 tables, ADT, WMO, M2, BLP, WDT. The input is a
  `Read + Seek` trait object or a byte slice. The CASC storage adapter (file system, listfile cache) is in `cli`.
- **Collision readers (`wowread`):** `world_frame` (ADT coordinates, frame F, file-to-world conversions, model transforms),
  `limits`, `adt_terrain`, `mh2o`, `adt_objects`, `wmo_collision`, `m2_collision`, `wdc5` and `db2_tables` (the
  `LiquidType` table). `CascStorage::read_fdid_keyed` and `content_keys` give the content key of the variant read.
- **Collision gather (`bakers::collision`):** pure. `gather_tile` reads parsed inputs through the `CollisionInputs` trait
  and returns a `TileCollision` in frame F (x north, y west, z up, yards), raw: never baseline-subtracted, compensated or
  clamped. `cli` implements the trait over CASC (`collision_inputs.rs`) with an ADT cache bounded by entry count and a
  model cache bounded by bytes (`COLLISION_MODEL_CACHE_MIB`, default 512).
- **Collision check:** `wowmap-import collision-check --map-id <id> [--tiles AX_AY,...] [--ground-points <csv>]
[--export-obj <unique_id>] --out <dir> [--log-file <path>]` writes `<dir>/collision-check.json` (checks R1 to R25, T1
  and `mh2oDeep`, each with `counts`, `pass` and `worst`) and, with `--export-obj`, `<dir>/collision-<unique_id>.obj`.
  `worst` lists every sorted id for `R4`, `R7`, `R8`, `R13`, `R15`, `R22` and `R23` (other checks cap at 10). `R8` lists
  conflicts as `unique_id` and listing misses as `{m2|wmo}:{unique_id}:{file_id}:{ax}_{ay}`. `R13` records `groups`,
  `off_diagonal`, `default_id_without_liquid`, `resolved_type_<id>`, `unresolved`, `mliq_padding_vertices`,
  `mliq_vertices`, `mliq_inside_bbox` and `mliq_inside_one_cell`; `R17` splits failures into `fail_base_below_terrain`,
  `fail_base_above_terrain`, `fail_origin_within_2yd` and `fail_inside_wmo_box`; `R23` records `floor_fallbacks`,
  `fallback_face_above_surface`, `fallback_no_face`, `placements_with_fallback` and `corners_floor_above_surface`. `T1`
  runs a second warm gather on up to 40 evenly spaced tiles (`WARM_TILES = 40`), and `T1.index_ms` includes the parallel
  model prefetch before index build. Exit codes: 0 once the report is written (a failed check does not change it), 1
  when no report can be written, 2 on a usage error.
- **Bakers (`bakers`):** stage transforms as pure functions over in-memory data: terrain heights, HD bake, DEM and
  pyramid, liquids, buildings (simplification, WMB2 v3 encoding), foliage (census, validation, `WTI1` and `WMSH`
  encoding, foliage-repack), impostor atlas layout, KTX2 and meshopt encoding, MSDF metrics.
- **CLI (`cli`):** reads the install (read-only handle), runs stages with rayon (`par_iter` per tile or per ADT, a bounded
  channel to the writer), writes outputs through `.part` files and `rename`, and emits progress and logs. The impostor
  render is a wgpu adapter in `cli` (offscreen, headless), with the atlas layout from `bakers`.
- **Logs:** `tracing` spans per stage and per run; `tracing-subscriber` JSON output; `tracing-opentelemetry` for trace and
  span ids. Field names follow `.claude/references/logging.md` so `tools/log-viewer` works.
- **Parallelism:** every stage uses all cores. Progress is reported from the coordinator thread once per second at most.
- **Read-only:** the install path is opened read-only; a test (tempdir mirror plus a read-only handle) asserts no writes.
- **Tests:** golden tests per parser and baker with synthetic fixtures, byte-for-byte or checksum comparison; coverage
  thresholds for `wowread` and `bakers` (90%); real-data parity runs locally with summaries only in `docs/perf-validation.md`.

## 15. UI architecture (`apps/web`)

- **Shell:** Svelte 5 SPA. The shell chunk holds the splash-to-shell transition, the top bar, the map host element and the
  bridge. Panels (options, annotations, search, debug, stats) are dynamic imports on first open.
- **Bridge:** `EngineBridge` is the only module that imports `@wowmap/engine`. It exposes typed commands (`flyTo`,
  `setLayerVisible`, `setTilt`, `pick`) and typed events (`ready`, `stats`, `device-lost`, `error`, `camera-changed`).
  Components never import the engine directly.
- **State:** Svelte 5 runes (`$state`, `$derived`) hold UI state. Engine state arrives as events and is copied into UI
  state; the UI never mutates engine objects.
- **URL state:** `hash.ts` serialises camera, layers and map into the hash (throttled writes, `replaceState`).
- **Boot:** `main.ts` starts `requestGpuDevice()` (dynamic import of the engine) before mounting the shell's canvas. The
  shell renders while the device request is pending. The engine chunk is a separate file.
- **Motion:** motion tokens in the Tailwind v4 theme; one helper (`motion.ts`) returns durations (zero under reduced motion).
- **i18n:** catalogs `es.json` and `en.json` with a parity test. Engine error codes map to keys.
- **Styling:** shadcn-svelte components are copied into `apps/web/src/lib/components/ui` (copied source, not a runtime dependency).

## 16. Search

- **API:** `GET /api/search?q=&lang=es|en&limit=` in the Hono API. The handler builds one query: `tsvector` match on the
  localised text (es or en configuration), `pg_trgm` similarity for fuzzy matches, and `unaccent` applied to both the
  stored text and the query, then ranks by a weighted score.
- **Database:** migration adds `CREATE EXTENSION pg_trgm; CREATE EXTENSION unaccent;`, generated `tsvector` columns for
  names, GIN indexes on the `tsvector` columns, and GIN trigram indexes on the unaccented names.
- **Client:** `@wowmap/api-client` exposes `search(query, lang, limit)` with typed results. The UI caches results per
  normalised query for the session.

## 17. Serving and isolation

- **Development:** Vite dev server on the host (`mise run dev`) with the same COOP and COEP headers, so `SharedArrayBuffer`
  behaves as in production. The API and the database run in Docker.
- **Production:** Caddy in Docker serves `apps/web/dist` (hashed assets, immutable caching), `/tiles/*` (immutable,
  cache-busted by version; `index.json` as `no-cache`), and proxies `/api/*`. HTTP/2 and HTTP/3, Brotli and Zstd for text.
  Every response has `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp`.
- **Isolation check:** a Playwright test verifies the headers and that no request leaves the app origin.

## 18. Testing architecture

| Level             | Tool                                                     | Scope                                                                                              | Gate                                                       |
| ----------------- | -------------------------------------------------------- | -------------------------------------------------------------------------------------------------- | ---------------------------------------------------------- |
| Unit (pure TS)    | vitest                                                   | camera, projection, quadtree, LOD, budgets, LRU, parsers, decoders, clock, planners                | coverage >= 90% lines (`mise run test`)                    |
| Unit (Rust)       | `cargo test`                                             | `wowread`, `bakers`, `navmesh`, `routedata`, `router` (U1 to U18 and RG1 to RG14 in `cargo test -p router`) | coverage >= 90% lines (`cargo llvm-cov`, `mise run test`)  |
| Router churn (Rust) | `cargo test -p router --test perf`                     | deterministic LRU and edge-cache churn in `crates/router/tests/perf.rs`                            | passes without timeout or budget breach                    |
| Contract (layers) | vitest with a fake device                                | each layer's lifecycle, hidden rule, activity reporting                                            | every layer has one                                        |
| Headless GPU      | vitest with the Dawn-based `webgpu` package (Node)       | shader compile, pipelines, small compute and render results, allocation rule, device loss, picking | skipped with a logged reason when no adapter; never silent |
| Golden (Rust)     | `cargo test` with synthetic fixtures                     | every parser and baker, byte-for-byte or checksum                                                  | every new or changed stage                                 |
| Shader validation | build step (naga or Dawn)                                | every WGSL file                                                                                    | build fails on error                                       |
| Visual regression | Playwright, reference GPU                                | map screenshots, UI panels, labels                                                                 | diff threshold per screenshot                              |
| Performance       | `mise run bench` (Playwright, Elwynn scenario)           | FPS, main-thread task, transferred bytes, lazy-clear warnings                                      | targets in `docs/perf-validation.md` section P; fails on regression |
| Parity (local)    | Rust against the retired Python importer on real data, outside the repository | stage outputs (counts, checksums, error bounds) | summary in `docs/perf-validation.md` section D |

Fixtures are synthetic and committed. Game data is never committed.

## 19. Boundary and quality enforcement

- **TypeScript:** one ESLint flat config for the whole repository. typescript-eslint for strict rules,
  `eslint-plugin-jsdoc` for TSDoc on every function, class and method, and `eslint-plugin-boundaries` with element types:
  `web-ui`, `engine-public`, `engine-core`, `engine-pure`, `engine-adapter`, `engine-layer`, `api-client`. Element rules
  encode the table in section 2 (for example `engine-pure` may not import anything outside `engine-pure` and `engine-core`).
  Layer modules may not import other layer modules. The check runs in `mise run check`.
- **Strict types:** `tsc --noEmit` with `strict: true` for every package.
- **WGSL:** every `.wgsl` file is validated at build. A broken shader fails `mise run build` and `mise run check`.
- **Rust:** `clippy.toml` disallows I/O in `wowread`, `bakers`, `navmesh`, `routedata` and `router` (`disallowed-methods` and `disallowed-types` for
  `std::fs`, `std::net`, `std::env`, `std::process`, `std::thread`). `#![deny(missing_docs)]` in every crate. Clippy pedantic
  with warnings as errors. rustfmt check. `scripts/check-crate-graph.mjs` reads `cargo metadata` and enforces the workspace dependency allow-list for every crate (`wowread`, `navmesh`, `routedata`, `bakers`, `router`, `routerd`, `cli`).
- **Coverage:** thresholds in `mise run test` (vitest config and `mise run coverage`, which runs
  `cargo llvm-cov --fail-under-lines 90` on `navmesh`, `routedata` and `router`).
- **Module graph (CI):** dependency-cruiser rejects cycles and layer violations; eslint-plugin-boundaries reports the same rules in the editor (section 20.6).
- **Bundle budget:** `scripts/bundle-size.mjs` (`mise run bundle-size`, part of `check`) reports gzip sizes and fails
  over 150 KB for the shell.

## 20. Agentic setup

### 20.1 Instructions

- Root `AGENTS.md` is canonical.
- `CLAUDE.md` contains one line: `@AGENTS.md`.
- Nested `AGENTS.md` files exist in `apps/web`, `packages/engine`, `packages/api-client`, `api`, `crates`.
- A nested file lists that package's commands and constraints only. It links to docs by path and never copies doc text.
- `.gemini/settings.json` contains `{ "context": { "fileName": ["AGENTS.md"] } }`. No `GEMINI.md` file exists.

### 20.2 Documentation and tracking

- Architecture, constraints and design docs live in `docs/`.
- Planned work is tracked in GitHub milestones and issues.
- Historical spec snapshot is preserved at git tag `archive/sdd-specs`.

### 20.3 Claude Code project configuration (`.claude/`, committed)

- `settings.json` holds the permission rules and the hooks. `settings.local.json` is never committed.
- Deny rules: reads, edits and writes under `.me/sessions/**`; writes to the WoW install path (`G:\BattleNet\World of Warcraft\_forever_`), which is read-only for every tool.
- Allow rules: `mise run *`; read-only git commands (`git status`, `git diff`, `git log`, `git show`, `git branch`); `pnpm *`; `cargo *`. Commit and push are not allowed by default.
- Hooks:
  - `PreToolUse` (Read, Edit, Write, Bash, Glob, Grep): `.claude/hooks/guard-paths.mjs`. Exits with code 2 when the target path or a Bash command touches a forbidden path, and logs the block.
  - `PostToolUse` (Edit, Write): `.claude/hooks/format-file.mjs`. Formats and lints the touched file by extension: TypeScript and Svelte (Prettier, ESLint) and Rust (`rustfmt`). A failure is reported to the agent.
  - `Stop`: `.claude/hooks/stop-check.mjs`. Runs `mise run check:fast`. Exits with code 2 on failure and passes the output back. Loop guard: when the hook input field `stop_hook_active` is set, the hook exits 0 without blocking.

### 20.4 Skills (`.claude/skills/{name}/SKILL.md`)

| Skill                 | Purpose                                                                                 |
| --------------------- | --------------------------------------------------------------------------------------- |
| `pl-add-engine-layer` | Scaffold a layer: interface implementation, pure planner, adapter, contract test, TSDoc |
| `pl-add-rust-stage`   | Scaffold an importer stage: module, golden test on a synthetic fixture, progress events |
| `pl-run-perf-bench`   | Run `mise run bench` and compare with the stored baseline                               |
| `i18n-key`            | Add one key with `es` and `en` in the same change, and run the parity test              |

### 20.5 Subagents (`.claude/agents/{name}.md`)

| Agent           | Access                | Purpose                                                                                                 |
| --------------- | --------------------- | ------------------------------------------------------------------------------------------------------- |
| `reviewer`      | read-only             | Bugs, module boundaries, docs sync                                                                      |
| `test-writer`   | edits test files only | Tests for a named change                                                                                |
| `perf-profiler` | read and run          | CDP CPU profile and WebGPU call tracing, per the method recorded in `.me/research/` (performance topic) |

- Each agent file sets `model` and `effort`.
- No agent spawns another agent.
- `isolation: worktree` is not used. Worktrees are created by hand at `X:\Github\Personal\worktrees\wow-map\{name}` and passed to the agent as its working directory.

### 20.6 Guardrails

- Module graph: dependency-cruiser (`.dependency-cruiser.cjs`) in CI rejects cycles and the layer rules of section 2. eslint-plugin-boundaries reports the same element rules in the editor.
- Rust: `deny.toml` for cargo-deny (licences, advisories, banned crates). A crate-graph check reads `cargo metadata` and fails when a pure crate depends outside its allow-list.
- Coverage: thresholds of section 18.
- Mutation testing: Stryker, incremental, on the pure modules of `packages/engine`. `mise run test:mutation` runs on each change to those modules. The full run is weekly and is not part of pull-request checks.
- Commits: lefthook pre-commit runs format and lint on staged files. commitlint enforces Conventional Commits. Hooks are not skipped.

### 20.7 Continuous integration

- GitHub Actions workflows use `jdx/mise-action`, which reads `mise.toml`.
- Hosted jobs: `check`, `test`, boundaries (dependency-cruiser and the crate-graph check), `build`, and the bundle-size budget. Hosted jobs check correctness only.
- Performance: `mise run bench` runs on the owner's GPU machine. Engine changes do not merge without a bench result attached to the pull request.
- Review: `anthropics/claude-code-action` runs on every pull request. Its focus is bugs, boundary violations, missing tests and docs, and doc drift.

### 20.8 Verification tools for agents

- Playwright (tests) and Playwright MCP (UI self-checks). Visual regression runs on the GPU machine.
- Chrome DevTools MCP for performance traces.
- Context7 for library documentation.
- `gh` CLI for GitHub operations. No GitHub MCP server.
- `webgpu` npm package (Dawn) for headless WebGPU tests in Node.
- Project MCP servers (Playwright, Chrome DevTools, Context7) are registered in `.mcp.json`.

### 20.9 Telemetry

- OpenTelemetry SDK in `apps/web`, `packages/engine`, `api`, `crates/cli` and `crates/routerd` (`tracing` with `tracing-opentelemetry`).
- `traceparent` travels from the UI to `/api/` requests and from the importer's run span to its stage spans. Asset requests carry no `traceparent`.
- Development: spans and logs are exported over OTLP/HTTP to the `otel-collector` service (Docker). Its file exporter writes JSON lines to `.me/traces/`, which is gitignored.
- Production: no collector is started. Logs go to the console.
- `mise run traces` queries `.me/traces/*.jsonl` by trace id, span name, level and time range. `mise run logs:search` keeps searching the import logs.
- No secrets, tokens or personal data in spans, attributes or logs. The install path is recorded only as its root.

## 21. Known gaps in this design

- Remaining technical spikes settle headless GPU runner details, draw granularity, MSDF tool/font, shader validator, small-texture KTX2 cost, meshopt decode cost, SharedArrayBuffer use, and wgpu parity.
- The design does not cover future skeletal animation, dungeons as separate map spaces, or the Map (cartographic) style preset.
- 3D travel routing and navmesh architecture live in `docs/travel-routing.md`.
