<script lang="ts">
  import X from "@lucide/svelte/icons/x";
  import type { LayerName } from "@wowmap/api-client";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { t, type MessageKey } from "$lib/i18n/i18n.svelte";
  import type { InspectedTarget, UiMode } from "$lib/state/map-state.svelte";
  import { worldYardsToAdtCell } from "$lib/world-view";

  let {
    target,
    onClose,
    onAddToRoute,
    routeStopsFull = false,
    routeStopCount = 0,
    uiMode = "power",
    onSwitchToPower,
  }: {
    /** Currently inspected pin, building, or terrain location. */
    target: InspectedTarget;
    /** Called when the user closes the inspection card. */
    onClose: () => void;
    /** Called when the user clicks "Add to route" on a pin. */
    onAddToRoute?: (target: Extract<InspectedTarget, { readonly kind: "pin" }>) => void;
    /** Whether adding more route stops is disabled because the 8-stop limit has been reached. */
    routeStopsFull?: boolean;
    /** Current number of stops in the route planner, used to label Simple mode's primary CTA. */
    routeStopCount?: number;
    /** Active interface mode (`"simple"` hides raw coordinates and feature IDs; `"power"` shows all). */
    uiMode?: UiMode;
    /** Optional callback allowing Simple mode users to jump straight to Power mode. */
    onSwitchToPower?: (() => void) | undefined;
  } = $props();

  const adtCell = $derived(worldYardsToAdtCell(target.worldX, target.worldY));
  const isPower = $derived(uiMode === "power");

  /**
   * Map a layer name to its translated label key.
   *
   * @param layer - Layer identifier.
   * @returns Translation key for the layer.
   */
  function layerLabelKey(layer: LayerName): MessageKey {
    return `layer.${layer}`;
  }

  /**
   * Resolve a Tailwind colour utility for a pin faction dot.
   *
   * @param faction - Pin faction string, or `null`.
   * @returns Colour utility class for the indicator dot.
   */
  function factionDotClass(faction: string | null): string {
    const normalized = faction?.toLowerCase();
    if (normalized === "horde") {
      return "bg-faction-horde";
    }
    if (normalized === "alliance") {
      return "bg-faction-alliance";
    }
    return "bg-faction-neutral";
  }

  /**
   * Translate a raw faction string into a readable label.
   *
   * @param faction - Raw faction value, or `null`.
   * @returns Localized faction label, or `null`.
   */
  function formatFaction(faction: string | null): string | null {
    if (!faction) {
      return null;
    }
    const normalized = faction.toLowerCase();
    if (normalized === "alliance") {
      return t("faction.alliance");
    }
    if (normalized === "horde") {
      return t("faction.horde");
    }
    if (normalized === "neutral") {
      return t("faction.neutral");
    }
    return faction.charAt(0).toUpperCase() + faction.slice(1);
  }

  const pinSecondaryMeta = $derived(
    target.kind === "pin"
      ? [formatFaction(target.faction), target.serviceKind].filter((part): part is string => Boolean(part)).join(" · ")
      : "",
  );

  const ctaLabel = $derived(
    routeStopsFull
      ? t("route.stops.limit")
      : !isPower && routeStopCount < 2
        ? t("inspect.routeHere")
        : t("inspect.addToRoute"),
  );
</script>

<aside
  data-testid="inspect-card"
  class="pointer-events-auto absolute top-[60px] right-3 z-25 flex w-[304px] max-w-[calc(100vw-1.5rem)] flex-col gap-2.5 rounded-[10px] border border-border bg-surface-panel p-3 shadow-panel"
  aria-label={target.kind === "pin"
    ? target.label
    : target.kind === "building"
      ? t("inspect.title.building")
      : t("inspect.title.terrain")}
>
  <div class="flex items-start justify-between gap-2">
    <div class="min-w-0 flex-1">
      <div class="flex items-center gap-1.5">
        {#if target.kind === "pin" && target.faction}
          <span class="size-2 shrink-0 rounded-full {factionDotClass(target.faction)}" aria-hidden="true"></span>
        {/if}
        <h2 class="truncate text-sm font-semibold text-foreground">
          {#if target.kind === "pin"}
            {target.label}
          {:else if target.kind === "building"}
            {t("inspect.title.building")}
          {:else}
            {t("inspect.title.terrain")}
          {/if}
        </h2>
      </div>
      {#if target.kind === "pin" && target.sublabel}
        <p class="mt-0.5 truncate text-xs text-muted-foreground">{target.sublabel}</p>
      {/if}
    </div>
    <Button variant="ghost" size="icon-sm" aria-label={t("inspect.close")} onclick={onClose}>
      <X class="size-4" aria-hidden="true" />
    </Button>
  </div>

  {#if target.kind === "pin"}
    <div class="flex items-center justify-between gap-2 text-xs">
      <Badge variant="secondary" class="text-[11px]">{t(layerLabelKey(target.layer))}</Badge>
      {#if pinSecondaryMeta}
        <span class="truncate text-[11.5px] text-muted-foreground">{pinSecondaryMeta}</span>
      {/if}
    </div>
  {:else if target.kind === "building" && isPower}
    <div class="flex items-center justify-between gap-2 text-xs">
      <span class="text-muted-foreground">{t("inspect.featureId")}</span>
      <span class="tabular font-mono text-foreground">{target.featureId}</span>
    </div>
  {/if}

  {#if isPower}
    <div class="grid grid-cols-2 gap-2 rounded-md border border-border/70 bg-surface-inset px-2.5 py-2 text-[11px]">
      <div>
        <span class="block text-[10px] tracking-wider text-muted-foreground uppercase">{t("inspect.coords")}</span>
        <span class="tabular font-mono text-foreground">
          {Math.round(target.worldX)}, {Math.round(target.worldY)} yd
        </span>
      </div>
      <div>
        <span class="block text-[10px] tracking-wider text-muted-foreground uppercase">{t("inspect.adt")}</span>
        <span class="tabular font-mono text-foreground">{adtCell.wx}, {adtCell.wy}</span>
      </div>
      {#if target.kind === "pin"}
        <div class="col-span-2 flex items-center justify-between gap-2 border-t border-border/60 pt-1.5">
          <span class="text-[10px] tracking-wider text-muted-foreground uppercase">{t("inspect.pinId")}</span>
          <span class="tabular truncate font-mono text-foreground">{target.pinId}</span>
        </div>
      {/if}
    </div>
  {:else if target.kind !== "pin"}
    <div
      class="flex items-center justify-between gap-2 rounded-md border border-border/70 bg-surface-inset px-2.5 py-2 text-[11.5px] text-muted-foreground"
    >
      <span>{t("ui.mode.simpleHint")}</span>
      {#if onSwitchToPower}
        <button type="button" class="shrink-0 font-medium text-primary hover:underline" onclick={onSwitchToPower}>
          {t("ui.mode.switchToPower")}
        </button>
      {/if}
    </div>
  {/if}

  {#if target.kind === "pin" && onAddToRoute}
    <Button
      variant="default"
      size="sm"
      class="w-full"
      disabled={routeStopsFull}
      title={routeStopsFull ? t("route.stops.limit") : undefined}
      onclick={() => onAddToRoute(target)}
    >
      {ctaLabel}
    </Button>
  {/if}
</aside>
