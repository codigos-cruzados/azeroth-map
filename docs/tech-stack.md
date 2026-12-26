# Goal, Constraints and Tech Stack

## Goal

A local map app for **WoW Forever** (`_forever_`) showing the whole game world in one view: terrain, buildings, water, foliage, points of interest (services, gathering nodes, mob spawns, objects, transports), and 3D multi-modal travel routes. All content comes from a local import; at runtime the app works offline.

## Users

One user: the owner, on their own machine, to:
- find herbs, ore, fishing pools, mob spawns and drops;
- place custom points;
- compute and inspect 3D A-to-B and multi-stop routes.

## Product feel

- Fluid zoom, pan and tilt (2D to 3D) with animated camera transitions.
- Living map: animated water, reactive pins, color-coded 3D routes.
- Searchable layers and filters.
- Animations respect `prefers-reduced-motion`.
- Estimated or unknown data is labelled "estimated" or "no data", never shown as exact.
- Bilingual UI: neutral Spanish (no voseo) and English.

## Non-goals

- No export or write-back to the WoW client. No addon or FlowUp string output.
- No public hosting or distribution.
- No first-person walking and no animated creatures in current scope.
- No drop percentages without a source.
- No use of FlowUp walk-grid or route data. Routing comes from our own 3D navmesh (`docs/travel-routing.md`).

## Hard constraints

- **Game data source:** only the local WoW Forever (`_forever_`) install. Assets, coordinates or versions from any other client are forbidden.
- **Read-only install:** the install is read once by the importer and never written.
- **Local data stays local:** imported Blizzard and addon data is never committed or published. The public repository holds source code and documentation only.
- **Research location:** notes live in `.me/research/{topic}/`. Downloaded or game-derived files stay in a temp folder.
- **Agent context:** `.me/sessions/` is never read or searched.
- **Platform:** the renderer runs on WebGPU only. Browsers without WebGPU receive a translated message, no fallback path.

## Live system

| Area | Choice | Constraint |
|---|---|---|
| Language and runtime | TypeScript (strict) on Node for the API | `tsc --noEmit` passes |
| API | Hono | Listens on `127.0.0.1:3102` |
| Router | Rust binary `routerd` (crates `router` and `routerd`, HTTP server `tiny_http` 0.12.0) in Docker (`router`) | Listens on `127.0.0.1:3103`; reads the tiles volume read-only; called only by the API |
| Database | PostgreSQL 17 with PostGIS (`postgis/postgis:17-3.5`) | Single source for content and user data; loopback `127.0.0.1:5433` |
| Tile files | Plain files in the volume `wowmap-tiles` | Not stored in the database |
| Importer | Rust Cargo workspace (`crates/`): `wowread`, `bakers`, `navmesh`, `routedata`, `impostor`, `basis`, `cli` (`wowmap-import`) | Read-only install access; replaces the retired Python importer |
| Logging | OpenTelemetry, W3C trace context, JSON lines | Every request and step logs start, end and duration; no secrets in logs |
| Log viewer | Node built-ins, vanilla HTML and ES modules | Reads `.me/logs`, never writes |
| Container runtime | Docker Compose: `db`, `api`, `router`, `logs`, `importer` and `wowmap-import` (profile `import`, both running `crates/cli/Dockerfile`) | Ports on loopback only |
| Tool versions | mise: Node 26.6.0, pnpm 11.20.0, Rust 1.96.0 | Commands run as `mise run {task}` |
| Packages | pnpm workspace (`api`, `apps/web`, `packages/*`) | Lockfile committed |
| Tests | vitest (API, packages, web), `cargo test`, `node --test` (log viewer) | `mise run test` runs all |
| Assets | WoW Forever `_forever_` only (install, QuestieDB Forever, GatherMate2 forever, owner SavedVariables) | Other clients forbidden |

## Target stack

| Area | Choice | Constraint |
|---|---|---|
| Renderer | Own WebGPU engine, `packages/engine` (`@wowmap/engine`) | No MapLibre, three.js or deck.gl. No WebGL. |
| Browser support | WebGPU only: Chrome/Edge, Firefox (Win/macOS), Safari 26 | Without WebGPU: translated message, no fallback |
| GPU texture formats | Per device: BC (`texture-compression-bc`), else ASTC, else ETC2 | No compressed format: RGBA8 within VRAM budget, with warning |
| Engine architecture | Interfaces, dependency injection in `createEngine`, pure modules, GPU adapters | No singletons; pure modules import no GPU or DOM API |
| Engine tests | vitest; Dawn `webgpu` for headless GPU tests; Playwright for visual regression and bench | Coverage >= 90% for pure TypeScript modules |
| UI | Svelte 5 SPA on Vite; shadcn-svelte (Bits UI); Tailwind CSS v4 tokens | Dark theme default; no SSR, no SvelteKit; Svelte 5 runes |
| UI boundary | `apps/web` imports `@wowmap/engine` and `@wowmap/api-client` through entry points only | Enforced by ESLint boundary rules in `mise run check` |
| Text and labels | MSDF glyph atlases generated at build time, rendered in WGSL; icon atlas in KTX2 | Covers `es` and `en`, accents and `ñ` |
| Textures | KTX2 (Basis UASTC + Zstd) for imagery, building textures and foliage pages | WebP only as fallback and export |
| Meshes | `WMB2` version 3, vertex and index streams compressed with meshoptimizer | Decoded in workers |
| Versioned formats | Every binary and JSON format carries a version field and schema in `docs/` | Readers reject unknown versions |
| Search | Postgres full-text search, `pg_trgm`, `unaccent`; typed endpoint in `@wowmap/api-client` | `es` and `en` configurations |
| Workers | Worker pool for fetch, decode, transcode and parse | `SharedArrayBuffer` only where measured; requires COOP and COEP |
| Importer | Rust Cargo workspace: `wowread` (pure parsers), `bakers` (pure transforms), `navmesh` (pure Recast/Detour adapter), `routedata` (pure route formats), `cli` (`wowmap-import`, I/O) | `wowread`, `bakers`, `navmesh` and `routedata` perform no I/O; rayon for every stage. The `navmesh` stage bakes `nav/v1` and `walk/v1` into `TILES_DIR` |
| Importer impostor bake | wgpu (native), offscreen | Replaces moderngl |
| Importer logs | `tracing` with `tracing-opentelemetry`, JSON lines | Structured event names and trace context per `.claude/references/logging.md` |
| Rust quality | clippy pedantic (warnings as errors), rustfmt, `#![deny(missing_docs)]` | Part of `mise run check` |
| TypeScript quality | ESLint flat config (`typescript-eslint`, `eslint-plugin-jsdoc`, boundaries); `tsc` strict; WGSL validated at build | Part of `mise run check` |
| Serving | Caddy in Docker: HTTP/2 and HTTP/3, Brotli and Zstd, immutable caching, COOP and COEP | Address `127.0.0.1:3100` |
| Development serving | Vite dev server on the host, same COOP and COEP headers | Docker keeps `db`, `api`, `logs`, `importer`, `otel-collector` |
| Monorepo tooling | pnpm workspaces and a Cargo workspace, both driven by mise tasks | No Turborepo or Nx |
| Routing | Tiled 3D Recast/Detour navmesh baked by the importer (`wowmap-import navmesh`); adapter crate `crates/navmesh` over `navmesh-rs`, the stage in `crates/cli` is the only part with I/O; Rust `router` service behind Hono API (`docs/travel-routing.md`) | Ground, water, buildings, and multi-modal transports |

## Development rules

- Every function, method and class has TSDoc (TypeScript) or a doc comment (Rust).
- Every UI string is an i18n key with `es` and `en` in the same change. Spanish is neutral, without voseo.
- Every code identifier, file name, log message, comment, commit and task name is in English.
- Commits follow Conventional Commits.
- Branch in place or use an Orca-managed child worktree by default; manual worktrees live under `.me/<task>/worktrees/<slug>` (never `.worktrees/`) or outside the repository.
- Hosted CI (`mise run check`, `mise run test`, boundaries, `build`, `bundle-size`) runs on GitHub Actions; `mise run bench` runs locally on the owner's GPU machine before merging engine changes.
- End-to-end OpenTelemetry (`traceparent`) logs/traces go to `.me/traces/` via `otel-collector` (`mise run traces`, `mise run logs:search`).
