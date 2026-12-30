<script lang="ts">
  import Layers from "@lucide/svelte/icons/layers";
  import Route from "@lucide/svelte/icons/route";
  import Search from "@lucide/svelte/icons/search";
  import { Button } from "$lib/components/ui/button/index.js";
  import { SegmentedControl, type SegmentedOption } from "$lib/components/ui/segmented-control/index.js";
  import * as Tooltip from "$lib/components/ui/tooltip/index.js";
  import { t } from "$lib/i18n/i18n.svelte";
  import type { UiMode } from "$lib/state/map-state.svelte";
  import type { ViewKey } from "$lib/world-view";
  import ContinentPicker from "./ContinentPicker.svelte";
  import LanguageSwitch from "./LanguageSwitch.svelte";

  let {
    views,
    selected,
    loading,
    routeOpen = false,
    uiMode = "simple",
    onSelect,
    onToggleRoute,
    onOpenSearch,
    onOpenOptions,
    onUiModeChange,
  }: {
    /** Picker keys in display order. */
    views: readonly ViewKey[];
    /** The selected view. */
    selected: ViewKey;
    /** `true` while the maps load. */
    loading: boolean;
    /** Whether the left route planner panel is currently open. */
    routeOpen?: boolean;
    /** Active interface mode (`"simple"` or `"power"`). */
    uiMode?: UiMode;
    /** Called when the person picks a view. */
    onSelect: (key: ViewKey) => void;
    /** Called when the person toggles the route planner panel. */
    onToggleRoute: () => void;
    /** Called when the person opens the search palette. */
    onOpenSearch: () => void;
    /** Called when the person opens the options drawer. */
    onOpenOptions: () => void;
    /** Called when the person switches between Simple and Power modes. */
    onUiModeChange: (mode: UiMode) => void;
  } = $props();

  const modeOptions = $derived<readonly SegmentedOption<UiMode>[]>([
    {
      value: "simple",
      label: t("ui.mode.simple"),
      testId: "ui-mode-simple",
    },
    {
      value: "power",
      label: t("ui.mode.power"),
      testId: "ui-mode-power",
      activeClass: "bg-power-accent font-semibold text-power-foreground",
    },
  ]);
</script>

<header
  data-testid="top-bar"
  class="pointer-events-none absolute top-3 right-3 left-3 z-30 flex flex-wrap items-center justify-between gap-2.5"
>
  <div
    class="pointer-events-auto inline-flex h-[38px] items-center gap-1 rounded-[10px] border border-border bg-surface-hud p-1 shadow-[var(--shadow-hud)]"
  >
    <span class="truncate px-2 text-[13px] font-semibold tracking-wide text-gold">{t("app.title")}</span>

    <span class="h-[18px] w-px shrink-0 bg-border" aria-hidden="true"></span>

    <Tooltip.Root>
      <Tooltip.Trigger>
        {#snippet child({ props })}
          <Button
            {...props}
            variant="ghost"
            size="sm"
            data-testid="open-search-btn"
            class="h-7 min-w-[138px] justify-between px-2 text-muted-foreground hover:text-foreground"
            aria-label={t("search.aria")}
            onclick={onOpenSearch}
          >
            <span class="inline-flex items-center gap-1.5">
              <Search class="size-3.5" aria-hidden="true" />
              <span>{t("search.toggle")}</span>
            </span>
            <kbd
              class="rounded border border-border bg-background px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground"
            >
              Ctrl+K
            </kbd>
          </Button>
        {/snippet}
      </Tooltip.Trigger>
      <Tooltip.Content>{t("search.aria")}</Tooltip.Content>
    </Tooltip.Root>

    <span class="h-[18px] w-px shrink-0 bg-border" aria-hidden="true"></span>

    <Tooltip.Root>
      <Tooltip.Trigger>
        {#snippet child({ props })}
          <Button
            {...props}
            variant="ghost"
            size="sm"
            data-testid="open-route-btn"
            aria-label={t("route.open.aria")}
            aria-pressed={routeOpen}
            class={routeOpen
              ? "h-7 border border-primary/45 bg-accent px-2.5 text-foreground"
              : "h-7 px-2.5 text-foreground"}
            onclick={onToggleRoute}
          >
            <Route class="size-3.5" aria-hidden="true" />
            <span>{t("route.open")}</span>
          </Button>
        {/snippet}
      </Tooltip.Trigger>
      <Tooltip.Content>{t("route.open.aria")}</Tooltip.Content>
    </Tooltip.Root>
  </div>

  <div class="pointer-events-auto flex min-w-0 justify-center">
    <ContinentPicker {views} {selected} {loading} {onSelect} />
  </div>

  <div
    class="pointer-events-auto inline-flex h-[38px] items-center gap-1 rounded-[10px] border border-border bg-surface-hud p-1 shadow-[var(--shadow-hud)]"
  >
    <SegmentedControl
      options={modeOptions}
      value={uiMode}
      onValueChange={onUiModeChange}
      ariaLabel={t("ui.mode.aria")}
      title={t("ui.mode.aria")}
      testId="ui-mode-switch"
      size="sm"
    />

    <span class="h-[18px] w-px shrink-0 bg-border" aria-hidden="true"></span>

    <Tooltip.Root>
      <Tooltip.Trigger>
        {#snippet child({ props })}
          <Button
            {...props}
            variant="ghost"
            size="sm"
            data-testid="open-options-btn"
            class="h-7 px-2.5"
            aria-label={t("options.aria")}
            onclick={onOpenOptions}
          >
            <Layers class="size-3.5" aria-hidden="true" />
            <span>{t("options.toggle")}</span>
          </Button>
        {/snippet}
      </Tooltip.Trigger>
      <Tooltip.Content>{t("options.aria")}</Tooltip.Content>
    </Tooltip.Root>

    <span class="h-[18px] w-px shrink-0 bg-border" aria-hidden="true"></span>

    <LanguageSwitch />
  </div>
</header>
