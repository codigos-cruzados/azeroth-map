<script lang="ts">
  import * as Sheet from "$lib/components/ui/sheet/index.js";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import { Separator } from "$lib/components/ui/separator/index.js";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { t, type MessageKey } from "$lib/i18n/i18n.svelte";
  import { devLinks } from "$lib/dev-links";
  import type { OptionsPanelProps } from "./options-panel-props";
  import type { MapOptions, PersistedBooleanOptionKey } from "$lib/state/map-state.svelte";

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

  /** Legend entries exposed by the walkability overlay, re-read once the engine becomes ready. */
  const walkabilityLegend = $derived(
    ui.enginePhase === "ready" ? bridge.walkabilityLegend() : bridge.walkabilityLegend(),
  );

  /** Whether the walkability overlay is currently zoomed out and showing only the nearest cells. */
  const walkabilityPartial = $derived((ui.stats?.counters["walkability.partial"] ?? 0) === 1);

  /** Development endpoints for this host, in menu order. */
  const links = devLinks(typeof window === "undefined" ? "127.0.0.1" : window.location.hostname);

  /** Boolean layer options shown as switches, with their labels. */
  const layerRows: {
    key: keyof MapOptions & PersistedBooleanOptionKey;
    label: MessageKey;
    aria: MessageKey;
    deferred?: boolean;
  }[] = [
    { key: "water", label: "options.water.toggle", aria: "options.water.aria" },
    { key: "waterAnimation", label: "options.waterAnimation.toggle", aria: "options.waterAnimation.aria" },
    { key: "buildings", label: "options.buildings.toggle", aria: "options.buildings.aria" },
    { key: "trees", label: "options.trees.toggle", aria: "options.trees.aria", deferred: true },
    { key: "services", label: "options.services.toggle", aria: "options.services.aria" },
    { key: "flights", label: "options.flights.toggle", aria: "options.flights.aria" },
    { key: "transport", label: "options.transport.toggle", aria: "options.transport.aria" },
    { key: "labels", label: "options.labels.toggle", aria: "options.labels.aria" },
    { key: "grid", label: "options.grid.toggle", aria: "options.grid.aria" },
    { key: "walkability", label: "options.walkability.toggle", aria: "options.walkability.aria" },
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
  <Sheet.Content side="right" aria-describedby="options-description">
    <Sheet.Header>
      <Sheet.Title>{t("options.title")}</Sheet.Title>
      <Sheet.Description id="options-description">{t("options.description")}</Sheet.Description>
    </Sheet.Header>

    <section class="flex flex-col gap-3">
      <h3 class="text-xs font-semibold tracking-wider text-muted-foreground uppercase">
        {t("options.section.layers")}
      </h3>
      {#each layerRows as row (row.key)}
        <label class="flex items-center justify-between gap-4">
          <span class="flex items-center gap-2 text-sm" title={t(row.aria)}>
            <span>{t(row.label)}</span>
            {#if row.deferred}
              <Badge variant="secondary" class="px-1.5 py-0 text-[10px] font-normal">
                {t("options.deferred")}
              </Badge>
            {/if}
          </span>
          <Switch
            aria-label={t(row.aria)}
            disabled={row.deferred === true}
            checked={row.deferred ? false : ui.options[row.key]}
            onCheckedChange={(value) => setFlag(row.key, value)}
          />
        </label>
      {/each}
      {#if ui.options.walkability}
        <div class="flex flex-col gap-2 rounded-md border border-border/60 bg-muted/30 p-2.5">
          {#if walkabilityPartial}
            <p class="text-xs text-amber-600 dark:text-amber-400" role="status">
              {t("options.walkability.partial")}
            </p>
          {/if}
          {#if walkabilityLegend.length > 0}
            <ul class="grid grid-cols-1 gap-1 text-xs text-muted-foreground">
              {#each walkabilityLegend as entry (entry.key)}
                {@const labelKey = WALKABILITY_LEGEND_KEYS[entry.key]}
                {#if labelKey}
                  <li class="flex items-center gap-2">
                    <span
                      class="inline-block h-3 w-4 shrink-0 rounded-xs border border-border/80"
                      style={walkSwatchStyle(entry.colour, entry.pattern)}
                      data-walk-pattern={entry.pattern}
                      aria-hidden="true"
                    ></span>
                    <span>{t(labelKey)}</span>
                  </li>
                {/if}
              {/each}
            </ul>
          {/if}
        </div>
      {/if}
    </section>

    <Separator />

    <section class="flex flex-col gap-3">
      <h3 class="text-xs font-semibold tracking-wider text-muted-foreground uppercase">
        {t("options.section.display")}
      </h3>
      <label class="flex items-center justify-between gap-4">
        <span class="text-sm" title={t("options.fps.aria")}>{t("options.fps.toggle")}</span>
        <Switch
          aria-label={t("options.fps.aria")}
          checked={ui.options.fps}
          onCheckedChange={(value) => setFlag("fps", value)}
        />
      </label>
      <label class="flex items-center justify-between gap-4">
        <span class="text-sm" title={t("options.reducedMotion.aria")}>{t("options.reducedMotion.toggle")}</span>
        <Switch
          aria-label={t("options.reducedMotion.aria")}
          checked={ui.reducedMotion}
          onCheckedChange={(value) => ui.setOption("reducedMotion", value)}
        />
      </label>
    </section>

    <Separator />

    <section class="flex flex-col gap-3">
      <h3 class="text-xs font-semibold tracking-wider text-muted-foreground uppercase">
        {t("options.section.development")}
      </h3>
      <label class="flex items-center justify-between gap-4">
        <span class="text-sm" title={t("dev.loadingChunks.aria")}>{t("dev.loadingChunks.toggle")}</span>
        <Switch
          aria-label={t("dev.loadingChunks.aria")}
          checked={ui.options.loadingChunks}
          onCheckedChange={(value) => setFlag("loadingChunks", value)}
        />
      </label>
      <div class="flex items-center justify-between gap-2 text-sm">
        <span class="text-muted-foreground">{t("options.build")}</span>
        <Badge variant="outline" class="tabular font-mono">
          {t("options.build.value", { commit: __APP_GIT_COMMIT__, branch: __APP_GIT_BRANCH__ })}
        </Badge>
      </div>
      <h4 class="text-xs text-muted-foreground">{t("dev.links.title")}</h4>
      <ul class="flex flex-col gap-1">
        {#each links as link (link.id)}
          <li>
            <a
              class="flex items-center justify-between rounded-md px-2 py-1.5 text-sm outline-none hover:bg-accent focus-visible:ring-2 focus-visible:ring-ring"
              href={link.url}
              target="_blank"
              rel="noreferrer"
            >
              <span>{t(link.labelKey)}</span>
              <span class="font-mono text-xs text-muted-foreground">{new URL(link.url).port}</span>
            </a>
          </li>
        {/each}
      </ul>
    </section>

    <div class="mt-auto pt-2">
      <Button variant="outline" class="w-full" aria-label={t("options.reset.aria")} onclick={() => ui.resetOptions()}>
        {t("options.reset")}
      </Button>
    </div>
  </Sheet.Content>
</Sheet.Root>
