# AGENTS.md (api)

Hono API on Node, listening on `127.0.0.1:3102`, backed by PostgreSQL with PostGIS. The root `AGENTS.md` rules apply
here too.

Docs: `docs/tech-stack.md` (live system rows) and `api/src/http/routes/` for the endpoints.

## Commands (run from the repository root)
- `mise run check`: typecheck of the whole repository, including `api`.
- `mise run test`: vitest for `api` (and the other suites).
- `mise run up` and `mise run down`: start and stop the Docker stack (`db`, `api`, `logs`).
- `mise run logs:viewer`: import log viewer at `http://127.0.0.1:5175`.

## Hard constraints
- Schema changes are new migration files in `db/migrations/`. Never edit an applied migration.
- Tile files are never stored in the database; the API returns their paths or metadata only.
- Search (`GET /api/search`) uses the `es` or `en` text configuration, `pg_trgm` and `unaccent`.
- Every function, class and method has TSDoc with parameters, return value and errors.
- Every request and step logs its start, end and duration, with `traceparent` context.
- No secrets, tokens or personal data in logs or responses beyond what the route returns.
- Listen on loopback only; ports are not exposed beyond `127.0.0.1`.

## Route endpoint
- `POST /api/route` (`src/http/routes/route.route.ts`): validates the body (`src/services/route-validation.ts`), resolves the
  profile, calls `routerd` through `src/clients/router.client.ts` and passes the router's status and body through.
  Contract: `docs/route-api.md`.
- `ROUTER_URL` (default `http://127.0.0.1:3103`): an `http:` origin with no path, query, fragment or credentials;
  `loadConfig` throws otherwise.
- The router client sends `traceparent` on every call, with a 10000 ms timeout for a route and 500 ms for `/health`.
- Route tests use fakes for `fetch`, the router client and the profiles service, and read the fixtures in
  `api/test/fixtures/route/`: `test/route-validation.test.ts`, `test/route.service.test.ts`,
  `test/route.route.test.ts`, `test/router.client.test.ts`, `test/env.test.ts`, `test/route-fixtures.test.ts`.

## Health endpoint
- `GET /api/health` (`src/http/routes/health.route.ts`, `src/services/health.service.ts`) returns `status`
  (`ok` | `degraded`), `db` (`ok` | `down`), `router` (`ok` | `degraded` | `down`, from the router's `GET /health`) and
  `routeData` (`status` `ok` | `stale` | `missing`, `dbGeneration`, `routerGeneration`).
- `routeData.status` is `missing` when either generation is `null`, `stale` when they differ, else `ok`. `status` is
  `degraded` when any other field is not `ok`.
- The status code is 503 only when `db` is `down`; a router outage or missing route data answers 200 (L100). With the
  database down `dbGeneration` is `null`. Health adds no log line.
- Tests: `test/health.service.test.ts`, `test/health.route.test.ts`.

## Overview

<!-- AGENTIC-SETUP:AUTOGEN:overview START -->
**Purpose**: Hono API on Node that serves maps, layers, search and annotations from PostgreSQL with PostGIS.

- **Stack**: Node.js / Hono (TypeScript, pino, pg)
- **Entry point**: `api/src/main.ts`
- **Cross-cutting rules**: see root `AGENTS.md`
<!-- AGENTIC-SETUP:AUTOGEN:overview END -->

## Command table

<!-- AGENTIC-SETUP:AUTOGEN:commands START -->
| Action | Command |
|---|---|
| Develop | `mise run up` |
| Lint | `mise run lint` |
| Build | `pnpm -C api run build` |
<!-- AGENTIC-SETUP:AUTOGEN:commands END -->

## Verification

<!-- AGENTIC-SETUP:AUTOGEN:test-mode START -->
Test runner: **Vitest**. Discipline rules: `.claude/references/test-rules.md`.

### Commands

| Action | Command |
|---|---|
| All tests | `pnpm -C api exec vitest run` |
| Single file | `pnpm -C api exec vitest run test/<name>.test.ts` |
| Pattern match | `pnpm -C api exec vitest run -t '<name>'` |
| Type check | `mise run typecheck` |

The full suite runs in CI, or before pushing where no CI runs it (root `AGENTS.md` "Verification before push"). Locally, run only the tests relevant to your change.

### Which tests to run when you change what

| If you changed... | Run these tests |
|---|---|
| `api/src/services/<x>.service.ts` | `api/test/<x>.service.test.ts` |
| `api/src/http/routes/<x>.route.ts` | `api/test/<x>.route.test.ts`, when it exists |
| `api/src/db/migrate.ts` or `db/migrations/*.sql` | `api/test/migrate.test.ts` |

### Verification before push

1. Run the targeted tests above
2. `mise run lint`
3. `pnpm -C api run build`
4. `/pl-review-working-tree` on the uncommitted diff (correctness + cookbook compliance)

Test philosophy: `.claude/references/test-rules.md`.

Baseline capture (Healthy Baseline Rule, root `AGENTS.md`): when a test fails after your change, run `pnpm -C api exec vitest run` on a `git stash -u` baseline and on your change, and diff both outputs under `.me/<slug>/logs/` (recipe: `.claude/references/test-rules.md` rule 7). If proven pre-existing, STOP and ASK.
<!-- AGENTIC-SETUP:AUTOGEN:test-mode END -->

## Lessons Learned

<!-- AGENTIC-SETUP:AUTOGEN:lessons-learned-header START -->
Subproject-specific incidents. Format: see `.claude/references/lessons-learned-format.md`.
<!-- AGENTIC-SETUP:AUTOGEN:lessons-learned-header END -->

<!-- Add entries below this line. -->

## Code Path Parity

<!-- AGENTIC-SETUP:AUTOGEN:code-path-parity-header START -->
Files inside this subproject that must stay in sync. Format: see `.claude/references/code-path-parity-format.md`.
<!-- AGENTIC-SETUP:AUTOGEN:code-path-parity-header END -->

<!-- Add parity rows below this line. -->
