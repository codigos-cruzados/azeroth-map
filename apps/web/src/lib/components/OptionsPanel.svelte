<script lang="ts">
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Separator } from "$lib/components/ui/separator/index.js";
  import * as Sheet from "$lib/components/ui/sheet/index.js";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import { devLinks } from "$lib/dev-links";
  import { t, type MessageKey } from "$lib/i18n/i18n.svelte";
  import type { MapOptions, PersistedBooleanOptionKey } from "$lib/state/map-state.svelte";
  import type { OptionsPanelProps } from "./options-panel-props";

  let { ui, bridge, open, onOpenChange }: OptionsPanelProps = $props();

  /** Mapping from walkability legend entry keys to their i18n catalog keys. */
  const WALKABILITY_LEGEND_KEYS: Readonly<Record<string, MessageKey>> = {
    walkable: "options.walkability.legend.walkable",
    swim: "options.walkability.legend.swim",
    fatigue: "options.walkability.legend.fatigue",
    steep: "options.walkability.legend.steep",
    hazard: "options.walkability.legend.hazard",
    impassable: "options.walkability.legend.impassable",
    tooSteep: "options.walkability.legend.tooSteep",
    obstructed: "options.walkability.legend.obstructed",
    hole: "options.walkability.legend.hole",
    link: "options.walkability.legend.link",
    noData: "options.walkability.legend.noData",
  };

  const isPower = $derived(ui.options.uiMode === "power");
  const waterOff = $derived(!ui.options.water);

  /** Legend entries exposed by the walkability overlay, re-read once the engine becomes ready. */
  const walkabilityLegend = $derived(
    ui.enginePhase === "ready" ? bridge.walkabilityLegend() : bridge.walkabilityLegend(),
  );

  /** Whether the walkability overlay is currently zoomed out and showing only the nearest cells. */
  const walkabilityPartial = $derived((ui.stats?.counters["walkability.partial"] ?? 0) === 1);

  /** Development endpoints for this host, in menu order. */
  const links = devLinks(typeof window === "undefined" ? "127.0.0.1" : window.location.hostname);

  /** Point and label toggle definitions. */
  const pointRows: {
    key: keyof MapOptions & PersistedBooleanOptionKey;
    label: MessageKey;
    aria: MessageKey;
  }[] = [
    { key: "flights", label: "options.flights.toggle", aria: "options.flights.aria" },
    { key: "transport", label: "options.transport.toggle", aria: "options.transport.aria" },
    { key: "services", label: "options.services.toggle", aria: "options.services.aria" },
    { key: "labels", label: "options.labels.toggle", aria: "options.labels.aria" },
  ];

  /**
   * Build CSS background declarations mirroring a walkability overlay pattern so legend swatches are distinct at a
   * glance.
   *
   * @param colour - Base hex colour from `WALK_LEGEND`.
   * @param pattern - Pattern name from `WALK_LEGEND`.
   * @returns Inline CSS style string for the swatch element.
   */
  function walkSwatchStyle(colour: string, pattern: string): string {
    switch (pattern) {
      case "diagonalHatch":
        return `background: repeating-linear-gradient(-45deg, ${colour} 0 2px, transparent 2px 5px), color-mix(in srgb, ${colour} 25%, transparent)`;
      case "hatch45":
        return `background: repeating-linear-gradient(45deg, ${colour} 0 2px, transparent 2px 5px), color-mix(in srgb, ${colour} 25%, transparent)`;
      case "crossHatch":
        return `background: repeating-linear-gradient(45deg, ${colour} 0 1.5px, transparent 1.5px 5px), repeating-linear-gradient(-45deg, ${colour} 0 1.5px, transparent 1.5px 5px), color-mix(in srgb, ${colour} 22%, transparent)`;
      case "dots":
        return `background: radial-gradient(circle, ${colour} 1.5px, transparent 1.6px) 0 0 / 5px 5px, color-mix(in srgb, ${colour} 22%, transparent)`;
      case "waveHatch":
        return `background: repeating-linear-gradient(0deg, ${colour} 0 2px, transparent 2px 4px), color-mix(in srgb, ${colour} 25%, transparent)`;
      case "outlineHatch":
        return `background: linear-gradient(90deg, ${colour} 1.5px, transparent 1.5px) 0 0 / 6px 6px, linear-gradient(0deg, ${colour} 1.5px, transparent 1.5px) 0 0 / 6px 6px, color-mix(in srgb, ${colour} 22%, transparent)`;
      case "arcDiscs":
        return `background: radial-gradient(circle at 25% 50%, ${colour} 2px, transparent 2.2px), radial-gradient(circle at 75% 50%, ${colour} 2px, transparent 2.2px), linear-gradient(0deg, transparent calc(50% - 1px), ${colour} calc(50% - 1px) calc(50% + 1px), transparent calc(50% + 1px))`;
      case "noDataHatch":
        return `background: repeating-linear-gradient(45deg, ${colour} 0 2px, transparent 2px 6px)`;
      default:
        return `background-color: ${colour}`;
    }
  }

  /**
   * Set a boolean option. The engine follows through the App's effects.
   *
   * @param key - The option to set.
   * @param value - The new value.
   */
  function setFlag(key: PersistedBooleanOptionKey | "loadingChunks", value: boolean): void {
    ui.setOption(key, value);
  }
</script>

<Sheet.Root {open} {onOpenChange}>
  <Sheet.Content
    side="right"
    data-testid="options-panel"
    class="flex w-[364px] max-w-[92vw] flex-col gap-0 overflow-hidden p-0"
    aria-describedby="options-description"
  >
    <Sheet.Header class="shrink-0 border-b border-border px-4 py-3.5 pr-12">
      <Sheet.Title class="text-[15px]">{t("options.title")}</Sheet.Title>
      <Sheet.Description id="options-description" class="text-xs">{t("options.description")}</Sheet.Description>
    </Sheet.Header>

    <div class="flex min-h-0 flex-1 flex-col gap-3.5 overflow-y-auto px-4 pt-3.5 pb-5">
      <!-- Group 1: World & Terrain -->
      <section class="flex flex-col gap-2.5" data-testid="options-layers">
        <h3 class="text-[10.5px] font-semibold tracking-wider text-muted-foreground uppercase">
          {t("options.section.terrain")}
        </h3>

        <label class="flex items-center justify-between gap-3 text-[13px]">
          <span title={t("options.water.aria")}>{t("options.water.toggle")}</span>
          <Switch
            aria-label={t("options.water.aria")}
            checked={ui.options.water}
            onCheckedChange={(value) => setFlag("water", value)}
          />
        </label>

        <label
          class="flex items-center justify-between gap-3 pl-4 text-xs text-muted-foreground {waterOff
            ? 'opacity-50'
            : ''}"
        >
          <span title={t("options.waterAnimation.aria")}>{t("options.waterAnimation.toggle")}</span>
          <Switch
            aria-label={t("options.waterAnimation.aria")}
            disabled={waterOff}
            checked={!waterOff && ui.options.waterAnimation}
            onCheckedChange={(value) => setFlag("waterAnimation", value)}
          />
        </label>

        <label class="flex items-center justify-between gap-3 text-[13px]">
          <span title={t("options.buildings.aria")}>{t("options.buildings.toggle")}</span>
          <Switch
            aria-label={t("options.buildings.aria")}
            checked={ui.options.buildings}
            onCheckedChange={(value) => setFlag("buildings", value)}
          />
        </label>

        <label class="flex items-center justify-between gap-3 text-[13px] opacity-55">
          <span class="flex items-center gap-2" title={t("options.trees.aria")}>
            <span>{t("options.trees.toggle")}</span>
            <Badge variant="secondary" class="px-1.5 py-0 text-[10px] font-normal">
              {t("options.deferred")}
            </Badge>
          </span>
          <Switch aria-label={t("options.trees.aria")} disabled checked={false} />
        </label>
      </section>

      <Separator />

      <!-- Group 2: Points & Labels -->
      <section class="flex flex-col gap-2.5">
        <h3 class="text-[10.5px] font-semibold tracking-wider text-muted-foreground uppercase">
          {t("options.section.points")}
        </h3>
        {#each pointRows as row (row.key)}
          <label class="flex items-center justify-between gap-3 text-[13px]">
            <span title={t(row.aria)}>{t(row.label)}</span>
            <Switch
              aria-label={t(row.aria)}
              checked={ui.options[row.key]}
              onCheckedChange={(value) => setFlag(row.key, value)}
            />
          </label>
        {/each}
      </section>

      <Separator />

      <!-- Group 3: Display -->
      <section class="flex flex-col gap-2.5" data-testid="options-display">
        <h3 class="text-[10.5px] font-semibold tracking-wider text-muted-foreground uppercase">
          {t("options.section.display")}
        </h3>
        <label class="flex items-center justify-between gap-3 text-[13px]">
          <span title={t("options.reducedMotion.aria")}>{t("options.reducedMotion.toggle")}</span>
          <Switch
            aria-label={t("options.reducedMotion.aria")}
            checked={ui.reducedMotion}
            onCheckedChange={(value) => ui.setOption("reducedMotion", value)}
          />
        </label>
        {#if isPower}
          <label class="flex items-center justify-between gap-3 text-[13px]">
            <span title={t("options.fps.aria")}>{t("options.fps.toggle")}</span>
            <Switch
              aria-label={t("options.fps.aria")}
              checked={ui.options.fps}
              onCheckedChange={(value) => setFlag("fps", value)}
            />
          </label>
        {/if}
      </section>

      {#if isPower}
        <Separator />

        <!-- Power Group 4: Analysis Overlays -->
        <section class="flex flex-col gap-2.5">
          <h3 class="text-[10.5px] font-semibold tracking-wider text-muted-foreground uppercase">
            {t("options.section.overlays")}
          </h3>
          <label class="flex items-center justify-between gap-3 text-[13px]">
            <span title={t("options.grid.aria")}>{t("options.grid.toggle")}</span>
            <Switch
              aria-label={t("options.grid.aria")}
              checked={ui.options.grid}
              onCheckedChange={(value) => setFlag("grid", value)}
            />
          </label>
          <label class="flex items-center justify-between gap-3 text-[13px]">
            <span title={t("options.walkability.aria")}>{t("options.walkability.toggle")}</span>
            <Switch
              aria-label={t("options.walkability.aria")}
              checked={ui.options.walkability}
              onCheckedChange={(value) => setFlag("walkability", value)}
            />
          </label>

          {#if ui.options.walkability}
            <div
              class="flex flex-col gap-2 rounded-md border border-border/70 bg-surface-inset p-2.5"
              data-testid="walkability-legend"
            >
              {#if walkabilityPartial}
                <p class="text-[11px] text-amber-400" role="status">
                  {t("options.walkability.partial")}
                </p>
              {/if}
              {#if walkabilityLegend.length > 0}
                <ul class="grid grid-cols-2 gap-x-2.5 gap-y-1.5 text-[11px] text-muted-foreground">
                  {#each walkabilityLegend as entry (entry.key)}
                    {@const labelKey = WALKABILITY_LEGEND_KEYS[entry.key]}
                    {#if labelKey}
                      <li class="flex items-center gap-1.5" title={t(labelKey)}>
                        <span
                          class="inline-block h-2.5 w-3.5 shrink-0 rounded-xs border border-white/20"
                          style={walkSwatchStyle(entry.colour, entry.pattern)}
                          data-walk-pattern={entry.pattern}
                          aria-hidden="true"
                        ></span>
                        <span class="truncate">{t(labelKey)}</span>
                      </li>
                    {/if}
                  {/each}
                </ul>
              {/if}
            </div>
          {/if}
        </section>

        <!-- Power Group 5: Collapsed Development Tools -->
        <details class="overflow-hidden rounded-md border border-border/70 bg-surface-inset" data-testid="options-dev">
          <summary
            class="cursor-pointer px-2.5 py-2 text-[11px] font-semibold tracking-wider text-muted-foreground uppercase"
          >
            {t("options.section.development")}
          </summary>
          <div class="flex flex-col gap-2.5 border-t border-border/70 px-2.5 py-2.5">
            <label class="flex items-center justify-between gap-3 text-xs">
              <span title={t("dev.loadingChunks.aria")}>{t("dev.loadingChunks.toggle")}</span>
              <Switch
                aria-label={t("dev.loadingChunks.aria")}
                checked={ui.options.loadingChunks}
                onCheckedChange={(value) => setFlag("loadingChunks", value)}
              />
            </label>
            <div class="flex items-center justify-between gap-2 text-xs">
              <span class="shrink-0 text-muted-foreground">{t("options.build")}</span>
              <span
                class="tabular truncate font-mono text-[11px] text-muted-foreground"
                title={t("options.build.value", { commit: __APP_GIT_COMMIT__, branch: __APP_GIT_BRANCH__ })}
              >
                {t("options.build.value", { commit: __APP_GIT_COMMIT__, branch: __APP_GIT_BRANCH__ })}
              </span>
            </div>
            <ul class="grid grid-cols-2 gap-1.5">
              {#each links as link (link.id)}
                <li>
                  <a
                    class="flex items-center justify-between gap-1 rounded-sm border border-border/70 px-2 py-1 text-[11.5px] outline-none hover:bg-accent focus-visible:ring-2 focus-visible:ring-ring"
                    href={link.url}
                    target="_blank"
                    rel="noreferrer"
                  >
                    <span class="truncate">{t(link.labelKey)}</span>
                    <span class="shrink-0 font-mono text-[10.5px] text-muted-foreground">:{new URL(link.url).port}</span
                    >
                  </a>
                </li>
              {/each}
            </ul>
          </div>
        </details>
      {:else}
        <div
          class="flex items-center justify-between gap-2.5 rounded-md border border-border/70 bg-surface-inset px-2.5 py-2 text-[11.5px] text-muted-foreground"
        >
          <span>{t("ui.mode.powerOptionsHint")}</span>
          <button
            type="button"
            class="shrink-0 font-medium text-primary hover:underline"
            onclick={() => ui.setOption("uiMode", "power")}
          >
            {t("ui.mode.switchToPower")}
          </button>
        </div>
      {/if}
    </div>

    <div class="shrink-0 border-t border-border bg-background/60 px-4 py-2.5">
      <Button
        variant="outline"
        size="sm"
        class="w-full"
        data-testid="options-reset-btn"
        aria-label={t("options.reset.aria")}
        onclick={() => ui.resetOptions()}
      >
        {t("options.reset")}
      </Button>
    </div>
  </Sheet.Content>
</Sheet.Root>
