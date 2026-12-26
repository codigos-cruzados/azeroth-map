# AGENTS.md (crates)

Rust Cargo workspace of the importer and route planner: `wowread` (pure parsers), `bakers` (pure transforms and encoders), `navmesh` (pure Recast and Detour adapter), `routedata` (pure route-data formats), `router` (pure route planner), `impostor` (headless wgpu impostor baker), `basis` (safe Basis Universal UASTC encoder), `cli`
(binary `wowmap-import`, importer I/O) and `routerd` (binary `routerd`, router daemon I/O, threads, HTTP, logs). The root `AGENTS.md` rules apply here too.

Docs: `docs/webgpu-architecture.md` (sections 2 and 14), `docs/tech-stack.md`.

## Commands (run from the repository root)
- `mise run rust:check`: rustfmt check and clippy pedantic, warnings as errors.
- `mise run crates:check`: crate graph. `wowread`, `navmesh` and `routedata` depend on no workspace crate, `bakers` on `wowread` and `navmesh`, `impostor` on `bakers`, `basis` on `impostor`, `router` on `navmesh` and `routedata`, `routerd` on `router`, `navmesh` and `routedata`, `cli` on `wowread`, `bakers`, `navmesh`, `routedata`, `impostor` and `basis`; only `navmesh` declares `navmesh-rs`.
- `mise run coverage`: line coverage of `wowread`, `bakers`, `navmesh`, `routedata` and `router`, 90% minimum each (`mise run test` runs it).
- `mise run deny`: cargo-deny (licences, advisories, banned crates, sources).
- `mise run test`: cargo tests, workspace vitest suites, and Rust coverage.
- `mise run build`: `cargo build --workspace`.

## Hard constraints
- `wowread`, `bakers`, `navmesh`, `routedata` and `router` perform no I/O: no `std::fs`, `std::net`, `std::env`, `std::process`, `std::thread`, no logging crate.
- Every crate has `#![deny(missing_docs)]`; every public item has a doc comment.
- Golden tests use synthetic fixtures only. Tests never read the WoW install; game data is never committed.
- The WoW install is read-only. Never write to `$WOW_INSTALL/_forever_` (configured in gitignored `.env`; see `.env.example`).
- Outputs are written to a `.part` file and renamed on success.
- Collision output is frame F, never baseline-subtracted, compensated or clamped; `bakers::collision` gathers only through `GatherSettings`.
- Parallel stages use rayon.
- Logs use `tracing` JSON lines matching `.claude/references/logging.md`.
- A new crate needs a rule in `scripts/check-crate-graph.mjs` before it lands.

## Navmesh stage

`wowmap-import navmesh [--map-id ID | --all] [--adts AX_AY,...] [--force] [--subtiles-per-adt 4|8] [--threads N] [--dry-run] [--break-lock]` bakes `TILES_DIR/nav/v1/{mapId}/` (`WNAV`, `WISL`, `WHPA`, `index.json`, `index.prev.json`, `inputs/`, `report.json`, `.lock`) and `TILES_DIR/walk/v1/{mapId}/` (`WWLK`, `index.json`). It needs `ROUTE_CURATED_FILE`. Exit codes: 0 done, 1 a run stopped before it published (lock held, invalid index, I/O, hazard sets), 2 usage (every problem listed at once), 3 published with failed ADTs; with `--all` the worst code wins (1 over 3 over 0). Write rule, in this order:

1. Lock `nav/v1/{mapId}/.lock` with create-new and the trace id of the run; a second run exits 1 naming the holder, and `--break-lock` clears a stale lock. `--dry-run` takes no lock and writes nothing.
2. Write each data file as `.part` and rename it; a name that exists is not rewritten.
3. Verify pass: a failing ADT is `failed` and its new files are not named by the index.
4. Rotate `index.json` to `index.prev.json`.
5. Publish the new index after every file it names exists, the nav index before the walk index.
6. Collect the files that neither index names and stale `.part` files.
7. Unlock.

`wowmap-import navmesh-check --probes <FILE> [--overlay-sample N]` replays path, door and snap probes against the live nav files (`TILES_DIR/nav/v1/{mapId}/`) and raw collision, optionally samples `WWLK` overlay texels against the navmesh, and prints one JSON report on stdout without writing to the install or tiles dir. Exit codes: 0 checks ran (probe failures are reported in `pass`), 1 run error (unreadable or inconsistent index/file), 2 usage error (bad probes file, aggregated).

## Router daemon (`routerd`)

- `cargo run -p routerd -- serve`: reads `NAV_DIR` and `ROUTE_DATA_DIR`, watches for generation updates, and serves C5 (`POST /v1/route`, `GET /health`) on `ROUTER_BIND:ROUTER_PORT` (`0.0.0.0:3103` default).
- `cargo run -p routerd -- health`: probes `http://127.0.0.1:${ROUTER_PORT}/health` (container healthcheck; validates only `ROUTER_PORT`; exit 0 healthy, 1 unhealthy, 2 invalid port).
- `cargo run -p routerd -- bench [--requests <FILE>] [--churn N] [--memory] [--workers N] [--pid PID]`: runs HTTP timing/churn or in-process memory measurements and prints JSON to stdout. Numbers measured on Windows are never reported; performance and RSS baselines are lead-run on Linux only.

## Overview

<!-- AGENTIC-SETUP:AUTOGEN:overview START -->
**Purpose**: Cargo workspace of the Rust importer; the `wowmap-import` binary lives in `crates/cli`.

- **Stack**: Rust (Cargo workspace, rayon, tracing)
- **Entry point**: `crates/cli/src/main.rs`
- **Cross-cutting rules**: see root `AGENTS.md`
<!-- AGENTIC-SETUP:AUTOGEN:overview END -->

## Command table

<!-- AGENTIC-SETUP:AUTOGEN:commands START -->
| Action | Command |
|---|---|
| Lint | `mise run rust:check` |
| Build | `cargo build --workspace` |
<!-- AGENTIC-SETUP:AUTOGEN:commands END -->

## Verification

Targeted run: `cargo test -p <crate> <test_name>` (crates: `wowread`, `bakers`, `navmesh`, `routedata`, `router`, `routerd`, `cli`).

<!-- AGENTIC-SETUP:AUTOGEN:test-mode START -->
Test runner: **cargo test** (`mise run test`); no dedicated stub.

Before declaring a change complete:

- **Tests**: `mise run test`
- **Lint**: `mise run rust:check`
- **Build**: `cargo build --workspace`
- **Read the full modified file**, not just the diff.
- **Manual smoke**: `cargo run -p cli -- --help` starts the `wowmap-import` binary and exits. Describe the manual scenario in the PR description.
- **Review the diff**: run `/pl-review-working-tree` before pushing - it reviews the uncommitted diff for correctness AND for violations of this AGENTS.md cookbook.

The **Healthy Baseline Rule** (root `AGENTS.md`) applies to lint / build / type-check too: a failure after your changes is yours unless evidence proves it pre-existing. If proven pre-existing, STOP and ASK - do not silently fix.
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
