<script lang="ts">
  import type { VariantKind } from "@wowmap/api-client";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import * as Card from "$lib/components/ui/card/index.js";
  import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
  import type { VariantCardView } from "$lib/route/route-view";
  import WarningBadges from "./WarningBadges.svelte";

  let {
    cards,
    selectedVariant,
    tr,
    onSelectVariant,
  }: {
    /** Ordered variant cards built by `buildVariantCards`. */
    cards: readonly VariantCardView[];
    /** Currently selected variant kind. */
    selectedVariant: VariantKind;
    /** Route catalogue translation function. */
    tr: (key: RouteMessageKey, params?: Readonly<Record<string, string | number>>) => string;
    /** Select a variant kind. */
    onSelectVariant: (kind: VariantKind) => void;
  } = $props();
</script>

{#if cards.length > 0}
  <section class="grid grid-cols-2 gap-2">
    {#each cards as card (card.kind)}
      {#if card.status === "available"}
        {@const isSelected = selectedVariant === card.kind}
        <button
          type="button"
          data-route-variant={card.kind}
          aria-pressed={isSelected}
          onclick={() => onSelectVariant(card.kind)}
          class="flex flex-col gap-1.5 rounded-lg border p-2.5 text-left transition-colors outline-none focus-visible:ring-2 focus-visible:ring-ring {isSelected
            ? 'border-primary bg-primary/10'
            : 'border-border bg-card hover:bg-accent/50'}"
        >
          <div class="flex flex-col gap-0.5">
            <span class="text-xs leading-tight font-semibold text-foreground">{card.title}</span>
            <div class="flex flex-wrap items-baseline gap-x-2 gap-y-0.5 text-[11px] text-muted-foreground">
              <span class="whitespace-nowrap font-mono text-xs font-medium text-foreground">
                {card.durationText}
              </span>
              {#if card.summary.distanceYd > 0}
                <span class="whitespace-nowrap">{card.distanceText}</span>
              {/if}
              <span class="whitespace-nowrap">{card.fareText}</span>
            </div>
          </div>

          {#if card.sameAsMessage !== null}
            <p class="text-[11px] text-muted-foreground">
              {tr(card.sameAsMessage.key, card.sameAsMessage.params)}
            </p>
          {/if}

          {#if card.saferNote !== null}
            <p class="text-[11px] text-emerald-700 dark:text-emerald-400">
              {tr(card.saferNote.key, card.saferNote.params)}
            </p>
          {/if}

          {#if card.dangerMessage !== null}
            <p class="text-[11px] text-amber-700 dark:text-amber-300">
              {tr(card.dangerMessage.key, card.dangerMessage.params)}
            </p>
          {/if}

          {#if card.isEstimated || card.warningCodes.length > 0}
            <div class="flex flex-wrap items-center gap-1 pt-0.5">
              {#if card.isEstimated}
                <Badge variant="outline" class="px-1.5 py-0 text-[10px]">
                  {tr("route.badge.estimated")}
                </Badge>
              {/if}
              {#if card.warningCodes.length > 0}
                <WarningBadges count={card.warningCodes.length} codes={card.warningCodes} {tr} />
              {/if}
            </div>
          {/if}
        </button>
      {:else}
        <Card.Root
          data-route-variant={card.kind}
          data-route-variant-unavailable={card.code}
          aria-disabled="true"
          class="gap-1 border-dashed bg-muted/40 p-2.5 text-muted-foreground opacity-70 shadow-none"
        >
          <span class="text-xs leading-tight font-semibold">{card.title}</span>
          <p class="text-[11px]">{tr(card.reason.key, card.reason.params)}</p>
        </Card.Root>
      {/if}
    {/each}
  </section>
{/if}
