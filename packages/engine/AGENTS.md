# AGENTS.md (packages/engine)

`@wowmap/engine`: the WebGPU renderer. Framework-agnostic: no Svelte, no UI code, and no DOM global in pure modules.
The root `AGENTS.md` rules apply here too.

Docs: `docs/webgpu-architecture.md` (sections 3 to 12, 18 and 19), `docs/perf-validation.md`.

## Commands (run from the repository root)

- `mise run typecheck`, `mise run lint`, `mise run boundaries`: static checks.
- `mise run test`: vitest (pure modules, layer contract tests, headless WebGPU tests).
- `mise run test:mutation`: Stryker on the pure modules.
- `mise run bench`: performance scenario, GPU machine only. Engine changes need a bench result on the pull request.

## Layout

- `src/index.ts`: the only public entry. `src/core/compose.ts`: the composition root, the only place that wires adapters.
- `src/core/`: interfaces.
- Pure: `src/{tiles,camera,budget,formats,stats}/`, `src/clock/{engine-clock,easing,animation-registry,frame-demand,tween}.ts`, `src/resources/{registry,vram-lru,chunking,upload-queue}.ts`, `src/picking/pick-table.ts`.
  - Pure overlay/routing files under `src/tiles/` (`client-frame.ts`, `display-height.ts`, `terrain-grid.ts`, `terrain-surface.ts`, `overlay-variants.ts`, `walk-index.ts`, `walk-classes.ts`) and `src/formats/` (`wwlk.ts`): pure, no GPU, no fetch.
- Adapters: `src/{device,workers,log}/`, `src/clock/frame-loop.ts`, `src/resources/{texture-pool,buffer-pool}.ts`.
- Layers: `src/layers/<name>/`. `planner.ts` is pure; `adapter.ts` and `layer.ts` use the GPU.
- Use the `pl-add-engine-layer` skill to add a layer.

## Hard constraints

- Pure modules and every `planner.ts` use no WebGPU, DOM, `self`, `navigator` or `performance` global.
- A layer imports `core/`, pure modules and its own folder. Never another layer, `device/`, or `compose.ts`.
- No singletons and no global reads: constructors take interfaces; `compose.ts` passes the values down.
- Never import `apps/web` or `@wowmap/api-client`.
- Every function, class and method has TSDoc with parameters, return value and errors.
- Shaders are `.wgsl` files; the build validates them.
- Overlay layers read the displayed terrain only through `TerrainSurfaceSource`; never duplicate the terrain height function.
- Logs go through the logger in `src/log/`: JSON lines with trace context; no secrets.
- Write per-frame uniform and instance buffers directly via `device.queue.writeBuffer` from pre-allocated reusable scratch typed arrays; never route per-frame camera or instance writes through the FIFO tile `UploadQueue` (`ctx.uploads`).
- Never CPU zero-fill multi-layer `2d-array` textures on startup; rely on `TexturePool.allocate()` single-encoder GPU zero-clear and keep Dawn lazy-clear warnings at 0.
- Never set `needsFrame: true` from per-frame uniform writes that drain in the same frame; preserve 0 rAF frames and 0 GPU submits during stationary idle.
- Skip empty compute passes when no active layer uses compute.
- Keep `camera/` and `tiles/` hot paths cached and allocation-free per frame.
- **WebGPU layer resource discipline:** bound slot residency to pool capacity, protect active `uploading` slots in `VramLru`, cancel off-screen `UploadQueue` jobs with `ImageBitmap` cleanup, schedule secondary layers/overlays below `imagery`/`dem` via `PRIORITY_BAND_*`, align 2.5D `heightRangeYards` and error thresholds with terrain (`0.55 * tiltFactorFromPitch`), and keep idle GPU submits at `0`.
- Reuse a persistent `OffscreenCanvas` per decode worker and omit per-tile debug `postMessage` logs on hot paths.

## Overview

<!-- AGENTIC-SETUP:AUTOGEN:overview START -->
**Purpose**: `@wowmap/engine`, the framework-agnostic WebGPU renderer of the map.

- **Stack**: TypeScript library (WebGPU, WGSL shaders, OpenTelemetry)
- **Entry point**: `packages/engine/src/index.ts`
- **Cross-cutting rules**: see root `AGENTS.md`
<!-- AGENTIC-SETUP:AUTOGEN:overview END -->

## Command table

<!-- AGENTIC-SETUP:AUTOGEN:commands START -->
| Action | Command |
|---|---|
| Lint | `mise run lint` |
<!-- AGENTIC-SETUP:AUTOGEN:commands END -->

## Verification

<!-- AGENTIC-SETUP:AUTOGEN:test-mode START -->
Test runner: **Vitest**. Discipline rules: `.claude/references/test-rules.md`.

### Commands

| Action | Command |
|---|---|
| All tests | `pnpm -C packages/engine exec vitest run` |
| Single file | `pnpm -C packages/engine exec vitest run src/<module>/<name>.test.ts` |
| Pattern match | `pnpm -C packages/engine exec vitest run -t '<name>'` |
| Type check | `mise run typecheck` |

The full suite runs in CI, or before pushing where no CI runs it (root `AGENTS.md` "Verification before push"). Locally, run only the tests relevant to your change.

### Which tests to run when you change what

| If you changed... | Run these tests |
|---|---|
| `packages/engine/src/<module>/<x>.ts` | `packages/engine/src/<module>/<x>.test.ts`, when it exists |
| `packages/engine/src/layers/<name>/*` | the `*.test.ts` files in that layer folder (planner and layer contract tests) |

### Verification before push

1. Run the targeted tests above
2. `mise run lint`
3. `/pl-review-working-tree` on the uncommitted diff (correctness + cookbook compliance)

Test philosophy: `.claude/references/test-rules.md`.

Baseline capture (Healthy Baseline Rule, root `AGENTS.md`): when a test fails after your change, run `pnpm -C packages/engine exec vitest run` on a `git stash -u` baseline and on your change, and diff both outputs under `.me/<slug>/logs/` (recipe: `.claude/references/test-rules.md` rule 7). If proven pre-existing, STOP and ASK.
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
