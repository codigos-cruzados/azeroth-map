# Local URLs

Everything binds to `127.0.0.1`. Ports are fixed. A URL answers only while the command that starts it is running.

| Service | URL | Where it runs | Start it with |
|---|---|---|---|
| Web app (Caddy: built app, tiles, `/api` proxy) | https://127.0.0.1:3100 | Docker (`web`) | `mise run up` |
| Web app dev server (Vite, COOP and COEP headers) | http://127.0.0.1:5173 | host | `mise run dev` |
| API (Hono) | http://127.0.0.1:3102 | Docker (`api`) | `mise run up` |
| API health | http://127.0.0.1:3102/api/health | Docker (`api`) | `mise run up` |
| Router (internal, called by the API) | http://127.0.0.1:3103 | Docker (`router`) | `mise run up` |
| Router health | http://127.0.0.1:3103/health | Docker (`router`) | `mise run up` |
| Open annotations | http://127.0.0.1:3102/api/annotations?status=open | Docker (`api`) | `mise run up` |
| Tiles (through Caddy) | https://127.0.0.1:3100/tiles/ | Docker (`web`) | `mise run up` |
| Postgres / PostGIS | `127.0.0.1:5433` | Docker (`db`) | `mise run up` |
| OpenTelemetry Collector, OTLP/HTTP | http://127.0.0.1:4318 | Docker (`otel-collector`) | `mise run up` |
| OpenTelemetry Collector, OTLP/gRPC | `127.0.0.1:4317` | Docker (`otel-collector`) | `mise run up` |
| Importer (one-shot) | none | Docker (`importer`, profile `import`, `wowmap-import`) | `mise run import` |
| Rust importer (one-shot) | none | Docker (`wowmap-import`, profile `import`) | `mise run import:rust` |
| Log viewer | http://127.0.0.1:5175 | Docker (`logs`) | `mise run logs:viewer` |

## The web app on 3100 uses HTTPS

HTTP/2 and HTTP/3 need TLS, so Caddy serves `https://127.0.0.1:3100` with its local CA. The browser trusts that CA only
after a one-time step (PowerShell, with the stack up):

```powershell
docker compose cp web:/data/caddy/pki/authorities/local/root.crt "$env:TEMP\wowmap-caddy-root.crt"
Import-Certificate -FilePath "$env:TEMP\wowmap-caddy-root.crt" -CertStoreLocation Cert:\CurrentUser\Root
```

The CA is kept in the `wowmap-caddy` volume, so the step is needed once, not after each rebuild. Restart the browser
after importing.

## Tiles

- The importer writes the tile volume `wowmap_wowmap-tiles`. Caddy mounts it read-only at `/srv/tiles`.
- `https://127.0.0.1:3100/tiles/<path>` serves a tile. A missing tile answers `204`. Versioned tiles are immutable
  (`max-age=31536000`); `index.json` files are `no-cache`.

## Development telemetry

- The API, the importer and the browser send OpenTelemetry data to the collector (OTLP/HTTP on 4318, OTLP/gRPC on 4317).
- The collector writes JSON lines to `.me/traces/`: `traces.jsonl` for spans and `logs.jsonl` for log records. The folder
  is gitignored. Query it with `mise run traces`.
- Production runs no collector: logs go to the console.

## Archived frontend

The MapLibre GL JS / WebGL2 frontend is archived at tag `archive/webgl-renderer`.

## Useful local paths

- Import logs: `.me/logs/*.log` (gitignored). The viewer lists them; `node tools/log-viewer/cli.mjs files`.
- Telemetry: `.me/traces/*.jsonl` (gitignored), queried with `mise run traces`.
- App data (read-only from the client): `G:\BattleNet\World of Warcraft\_forever_`.

## Notes

- Nothing is exposed outside the loopback interface. The web app and the collector publish their ports on `127.0.0.1`
  only.
- The log viewer polls every 700 ms and the file list every 5 s; no F5 needed. `Pausar` freezes it and `Limpiar`
  returns to the live tail.
