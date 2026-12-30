# DESIGN.md (`apps/web`)

Design system and UX contract for **Azeroth Atlas** (`apps/web`, Svelte 5 + Tailwind CSS v4 + Bits UI).
The app is dark-only and map-first: the WebGPU 3D world canvas fills 100% of the viewport, and floating chrome stays calm, translucent, and non-overlapping.

## 1. Visual Posture & Tokens (`apps/web/src/app.css`)

- **Palette**: Deep slate dark surfaces (`--background: #0b0f14`, `--card: #101721`, `--popover: #151e2a`, `--secondary: #16202d`), crisp hairline borders (`--border: #243344`), high-opacity HUD surfaces (`--surface-hud: rgb(14 20 29 / 0.92)`, `--surface-panel: rgb(15 22 31 / 0.94)`, `--surface-inset: rgb(10 15 22 / 0.72)`) avoiding heavy `backdrop-filter` blur over the live WebGPU canvas.
- **Accents**: Primary blue (`--primary: #5fa8ff`), brand gold (`--gold: #f5c542`), power-mode violet (`--power-accent: rgb(183 140 255 / 0.22)` / `#e6d6ff`), semantic faction dots (`--faction-horde: #e5534b`, `--faction-alliance: #4b94ff`, `--faction-neutral: #dfb042`), and status tones (`--good`, `--warn`, `--destructive`).
- **Typography**: System sans with `.tabular` (`font-variant-numeric: tabular-nums`) on all durations, distances, fares, coordinates, FPS, and counts; monospace for coordinates, ADT cells, feature IDs, and build/port identifiers.
- **Motion**: Respects `data-motion="reduce"` and `prefers-reduced-motion`; only `transform` and `opacity` animate on overlays.
- **No visual AI tells**: Never use thick single-side accent borders (`>= 2px`) on rounded elements, never nest bordered cards inside another bordered card, never add decorative dashed borders (reserve dashed strictly for unavailable variants), and never stack multiple colored pills per row.

## 2. User Journeys & `Simple` / `Power` Mode Contract

Both modes render from the **same component tree**, gated by `ui.options.uiMode` (`"simple" | "power"`, default `"simple"`, persisted in `localStorage` under `wowmap.options`, switchable via the top-right segmented toggle or `Shift+P`):

- **`Simple` (default)** — tailored to quick lookups and A-to-B travel:
  - Floating HUD shows Brand, Search (`Ctrl+K`), Route toggle, centered Continent picker, `Simple | Power` switch, Options, and Language (`EN`/`ES`).
  - `InspectCard` shows name, sublabel, faction dot, single layer pill, and primary `Route here` / `Add to route` CTA (hides `World yards`, `ADT cell`, and `Feature ID`; non-pin clicks offer a 1-click jump to `Power`).
  - `RoutePanel` shows the compact 1-row Character bar, clean stops with route spine (hides up/down arrows when `< 3` stops, hides `Moved yd` and `Floor` Z-override unless `Power`), a single calm `Best route` summary card with a 1-click `"Compare all 4 variants in Power"` link, and clean turn-by-turn steps (hides `Avoid steep`, `Hearthstone`, 4-variant strip, and `Leg colours`).
  - `OptionsPanel` shows grouped **World & terrain** (parent-gated `Animated water`) + **Points & labels** + `Reduce motion`, with a quiet 1-click callout to switch to `Power` for `Grid`, `Walkability`, `FPS`, and `Development tools`.
  - `FpsBadge` is hidden in `Simple` mode.
- **`Power`** — full multi-stop routing, GIS coordinates, and engine/navmesh diagnostics:
  - Unlocks all 4 route variants in a compact single-row strip (`Fastest | Safer | Eco | Ground`) + 1-line summary bar, inline `Avoid steep` / `Hearthstone` toggles, stop `Moved yd` + `Floor` Z-selector, step `Moved` / `Estimated` metadata, and pinned collapsible `Leg colours` footer.
  - Shows `World yards`, `ADT cell`, and `Pin ID` / `Feature ID` in `InspectCard`.
  - Shows `FpsBadge` (when `options.fps` is enabled), shifted dynamically to clear the open left `RoutePanel`.
  - Unlocks `Show FPS`, **Analysis overlays** (`Grid`, `Walkability` with compact 2-column 11-class legend), and collapsed **Development tools** (`Show loading chunks`, build commit/branch, 6 local dev links).

## 3. Spatial Layout & Zero-Collision Guarantees

- **Top floating HUD** (`top: 12px; left: 12px; right: 12px; z-index: 30`): 3 detached capsules (`left`, `center`, `right`) over full-bleed canvas (`pointer-events-none` container, `pointer-events-auto` capsules).
- **Left `RoutePanel`** (`top: 60px; bottom: 12px; left: 12px; width: 376px; z-index: 22`).
- **Right-docked `InspectCard`** (`top: 60px; right: 12px; width: 304px; z-index: 25`) — never collides with `RoutePanel` or bottom-right `MapControls`.
- **Bottom-right `MapControls`** (`right: 12px; bottom: 12px; z-index: 20`): single vertical glass capsule grouping Compass (Reset North), `2.5D` tilt toggle, and Zoom `+` / `-`.
- **Bottom-left `FpsBadge`** (`bottom: 12px; z-index: 18`): `left: 12px` when Route is closed, `left: 400px` when Route is open.
- **Top-anchored `SearchPanel`** (`top: 10vh`, `max-width: 540px`, light `bg-black/35` backdrop) so map context remains visible.

## 4. Control Selection Matrix, Badge Budget & Primitives

- **Control selection**:
  - `1-3` binary toggles -> `Switch` rows (indented and disabled when gated by a parent like `Water -> Animated water`).
  - `2-4` mutually exclusive choices (`Simple/Power`, `Faction`, `Movement`, `Search` layer filter) -> `SegmentedControl` (`src/lib/components/ui/segmented-control/`).
  - Multi-section config dialogs (`ProfileEditor`) -> fixed-height `TabList` (`Identity`, `Flight points`, `Hearthstone & Alerts`) with zero `(N)` count badges on tabs and pinned footer.
  - Large boolean sets (`Flight points`) -> searchable continent groups with `N of M unlocked` summary in the group header + `All on` / `All off` bulk buttons.
- **Strict badge budget**: max **1** status pill per row or card (`Layer`, `N warnings`, or `Soon`). Secondary metadata (distance, fare, faction, estimated, snap offset) renders as quiet dot-separated tabular text.
- **Single primary CTA per visible section**: at most 1 filled primary button per card/dialog (`Add to route` / `Save`).
- **Icon buttons**: minimum `24px`/`28px`/`32px` hit targets with explicit `<svg>` sizing (`>= 12px`/`14px`, `flex-shrink: 0`) and zero cascade collisions.

## 5. Shared UI Kit Inventory (`apps/web/src/lib/components/ui/`)

- Existing primitives: `badge`, `button`, `card`, `collapsible`, `dialog`, `dropdown-menu`, `input`, `separator`, `sheet`, `skeleton`, `slider`, `sonner`, `switch`, `toggle`, `tooltip`.
- Wave 0.5 additions (zero new npm dependencies, Tailwind v4 + Svelte 5 runes):
  - `segmented-control/` (`SegmentedControl.svelte`): accessible `role="group"` segmented toggle with keyboard arrow support, distinct active state, optional dot swatch, and full/compact widths.
- **Hard budgets**: shell JS `<= 150 KB` gzip, lazy route chunk `<= 30 KB` gzip (`scripts/bundle-size.mjs`), 100% `en`/`es` i18n parity with neutral Spanish (zero voseo), TSDoc on every function/class/method.
