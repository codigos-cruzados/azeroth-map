# azeroth-atlas

A standalone local map app (`wow-map`) for **WoW Forever**. It reads the local client (read-only), builds the map tiles and stores the metadata in Postgres. Everything runs on your machine.

The WebGPU renderer and its UI are in progress (`docs/webgpu-architecture.md`, `docs/travel-routing.md`). Earlier snapshots are tagged at `archive/webgl-renderer` (MapLibre/WebGL2 frontend) and `archive/sdd-specs` (superseded SDD specs).

## Requirements
- [mise](https://mise.jdx.dev) (installs Node, pnpm and Rust)
- Docker with Compose
- The WoW Forever install (`_forever_`, for the importer only)

## Game assets & contributing (WoW Forever only)
- Contributors must extract their own local assets **exclusively** from a **WoW Forever (`_forever_`)** installation (mounted/read-only).
- **Never** use, mix, or submit assets, coordinates, or data from any other WoW client version (Retail, Era, TBC, WotLK, Cataclysm, etc.).
- Imported Blizzard and addon data stays local on your machine and is **never** committed or published to the repository.

## Quick start
```sh
mise install          # tool versions from mise.toml
mise run install      # JavaScript workspace dependencies (apps, packages, api)
mise run up           # db, api, web (Caddy), otel-collector and logs in Docker (waits for the healthchecks)
mise run import       # one-shot: builds the terrain tiles of the known maps
mise run dev          # Vite dev server on the host (http://127.0.0.1:5173)
```

The API answers on http://127.0.0.1:3102 (`/api/health`). The production-like web app is on https://127.0.0.1:3100
after the one-time certificate step in `docs/urls.md`. Other local URLs are listed there too.

## Other tasks
| Task | What it does |
|---|---|
| `mise run down` | Stops the stack, keeps the volumes |
| `mise run logs` | Follows the logs of the services |
| `mise run build` | Builds the web app (`apps/web/dist`) and the Rust importer |
| `mise run check` | Typecheck, lint and boundary checks of the TypeScript packages and the Rust crates |
| `mise run test` | Unit tests: API, packages and crates |
| `mise run bundle-size` | Checks the shell JavaScript against the 150 KB gzip budget (`--json` for machine output) |
| `mise run annotations` | Prints the open review annotations from the API |
| `mise run traces` | Queries the telemetry JSON lines in `.me/traces/` (`-- --trace <id>`, `--service`, `--level`, `--text`, `--since`) |
| `mise run logs:viewer` | Serves the import log viewer at http://127.0.0.1:5175 |
| `mise run logs:search` | Searches the import logs from the command line |

Ports on 127.0.0.1: web app `3100` (HTTPS, HTTP/2 and HTTP/3), Vite dev server `5173`, API `3102`, Postgres `5433`,
OpenTelemetry Collector `4317` (gRPC) and `4318` (HTTP), log viewer `5175`. Configuration lives in `.env` (optional, see
`.env.example`).

## Layout
- `apps/web/`: the Svelte 5 single-page app (Vite, Tailwind v4, shadcn-svelte). UI only; the renderer is an engine package.
- `packages/engine/`: `@wowmap/engine`, the WebGPU renderer. Framework-agnostic.
- `packages/api-client/`: `@wowmap/api-client`, the typed client for `/api` with `traceparent` propagation.
- `api/`: Node, Hono and TypeScript. Applies `db/migrations` at startup and serves `/api/health`, `/api/maps`, `/api/layers` and `/api/annotations`.
- `db/migrations/`: SQL migrations, applied in order by the API.
- `crates/`: the Rust importer and router workspace. `wowread` (parsers), `bakers` (transforms and encoders), `navmesh`, `routedata`, `router`, `routerd`, `impostor`, `basis` and `cli` (`wowmap-import`).
- `docker/web/` (Caddy image for the web app) and `docker/otel-collector/` (collector configuration).
- `docs/`: architecture, tech stack, performance baselines, travel routing design, and local URLs.
- `scripts/`: repository scripts (annotations, bundle size, crate graph, traces).
- `tools/log-viewer/`: the import log viewer (Node, no dependencies).
