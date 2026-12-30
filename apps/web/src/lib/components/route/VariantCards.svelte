<script lang="ts">
  import type { VariantKind } from "@wowmap/api-client";
  import type { Locale } from "$lib/i18n/i18n.svelte";
  import { formatDuration } from "$lib/route/format";
  import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
  import type { AvailableVariantCard, VariantCardView } from "$lib/route/route-view";
  import type { UiMode } from "$lib/state/map-state.svelte";
  import WarningBadges from "./WarningBadges.svelte";

  /** Compact single-word button label keys for the 4-column variant strip. */
  const SHORT_TITLE_KEYS: Readonly<Record<VariantKind, RouteMessageKey>> = {
    fastest: "route.variant.short.fastest",
    safer: "route.variant.short.safer",
    cheapest: "route.variant.short.cheapest",
    groundOnly: "route.variant.short.groundOnly",
  };

  let {
    cards,
    selectedVariant,
    uiMode = "power",
    locale = "en",
    tr,
    onSwitchToPower,
    onSelectVariant,
  }: {
    /** Ordered variant cards built by `buildVariantCards`. */
    cards: readonly VariantCardView[];
    /** Currently selected variant kind. */
    selectedVariant: VariantKind;
    /** Active interface mode (`"simple"` shows a single Best route summary; `"power"` shows the compact variant strip). */
    uiMode?: UiMode;
    /** Active locale for formatting danger durations. */
    locale?: Locale;
    /** Route catalogue translation function. */
    tr: (key: RouteMessageKey, params?: Readonly<Record<string, string | number>>) => string;
    /** Optional callback for Simple mode users to switch to Power mode to compare all variants. */
    onSwitchToPower?: (() => void) | undefined;
    /** Select a variant kind. */
    onSelectVariant: (kind: VariantKind) => void;
  } = $props();

  const isPower = $derived(uiMode === "power");
  const activeCard = $derived<AvailableVariantCard | null>(
    cards.find((card): card is AvailableVariantCard => card.status === "available" && card.kind === selectedVariant) ??
      cards.find((card): card is AvailableVariantCard => card.status === "available") ??
      null,
  );
  const firstUnavailable = $derived(cards.find((card) => card.status === "unavailable") ?? null);

  /**
   * Build the dot-separated summary text for an available variant (distance, fare, sameAs, estimated).
   *
   * @param card - Available variant view model.
   * @returns Quiet tabular metadata string.
   */
  function summaryLine(card: AvailableVariantCard): string {
    const parts: string[] = [];
    if (card.summary.distanceYd > 0) {
      parts.push(card.distanceText);
    }
    parts.push(card.fareText);
    if (card.sameAsMessage !== null) {
      parts.push(tr(card.sameAsMessage.key, card.sameAsMessage.params));
    }
    if (isPower && card.isEstimated) {
      parts.push(tr("route.badge.estimated"));
    }
    return parts.join(" · ");
  }

  /**
   * Format a variant's danger line with human-readable duration (`min s` / `h min`) matching route totals.
   *
   * @param card - Available variant view model.
   * @returns Localized danger exposure summary, or `null` when no danger applies.
   */
  function dangerText(card: AvailableVariantCard): string | null {
    if (card.dangerMessage === null) {
      return null;
    }
    const key: RouteMessageKey =
      card.summary.dangerStops === 1 ? "route.variant.dangerFormatted.one" : "route.variant.dangerFormatted";
    return tr(key, {
      duration: formatDuration(card.summary.dangerSec, locale),
      stops: card.summary.dangerStops,
    });
  }
</script>

{#if cards.length > 0}
  {#if isPower}
    <section class="flex flex-col gap-1" data-testid="variant-cards">
      <div
        role="group"
        aria-label={tr("route.panel.title")}
        class="grid gap-1 rounded-md border border-border bg-surface-inset p-1"
        style="grid-template-columns: repeat({cards.length}, minmax(0, 1fr))"
      >
        {#each cards as card (card.kind)}
          {#if card.status === "available"}
            {@const isSelected = selectedVariant === card.kind}
            <button
              type="button"
              data-route-variant={card.kind}
              aria-pressed={isSelected}
              aria-label={card.title}
              title={card.sameAsMessage !== null
                ? `${card.title} — ${tr(card.sameAsMessage.key, card.sameAsMessage.params)}`
                : card.title}
              onclick={() => onSelectVariant(card.kind)}
              class="ui-seg-item flex flex-col gap-0.5 rounded-sm border px-1 py-1 text-center transition-colors outline-none focus-visible:ring-2 focus-visible:ring-ring {isSelected
                ? 'border-primary/55 bg-accent text-foreground'
                : 'border-transparent bg-transparent text-muted-foreground hover:bg-accent/50 hover:text-foreground'}"
            >
              <span class="truncate text-[11px] leading-tight font-semibold text-foreground">
                {tr(SHORT_TITLE_KEYS[card.kind])}
              </span>
              <span
                class="tabular font-mono text-[10.5px] leading-tight whitespace-nowrap {isSelected
                  ? 'text-foreground'
                  : 'text-muted-foreground'}"
              >
                {card.durationText}
              </span>
            </button>
          {:else}
            <div
              data-route-variant={card.kind}
              data-route-variant-unavailable={card.code}
              aria-disabled="true"
              aria-label={card.title}
              title={`${card.title}: ${tr(card.reason.key, card.reason.params)}`}
              class="flex flex-col gap-0.5 rounded-sm border border-dashed border-border/60 bg-muted/30 px-1 py-1 text-center text-muted-foreground opacity-55"
            >
              <span class="truncate text-[11px] leading-tight font-semibold">{tr(SHORT_TITLE_KEYS[card.kind])}</span>
              <span class="truncate text-[10px] leading-tight">{tr(card.reason.key, card.reason.params)}</span>
            </div>
          {/if}
        {/each}
      </div>

      {#if activeCard !== null}
        {@const activeDanger = dangerText(activeCard)}
        <div
          class="flex items-center justify-between gap-2 rounded-md bg-secondary/55 px-2 py-1 text-[11.5px] text-muted-foreground"
        >
          <span class="tabular min-w-0 truncate">{summaryLine(activeCard)}</span>
          {#if activeCard.warningCodes.length > 0}
            <WarningBadges count={activeCard.warningCodes.length} codes={activeCard.warningCodes} {tr} />
          {/if}
        </div>

        {#if activeCard.saferNote !== null}
          <p class="px-0.5 text-[11px] text-emerald-400">
            {tr(activeCard.saferNote.key, activeCard.saferNote.params)}
          </p>
        {/if}

        {#if activeDanger !== null}
          <p class="px-0.5 text-[11px] text-amber-300">{activeDanger}</p>
        {/if}
      {/if}

      {#if cards.some((card) => card.status === "available" && card.sameAsMessage !== null && card.kind !== activeCard?.kind)}
        <div class="sr-only">
          {#each cards as card (card.kind)}
            {#if card.status === "available" && card.sameAsMessage !== null && card.kind !== activeCard?.kind}
              <span>{tr(card.sameAsMessage.key, card.sameAsMessage.params)}</span>
            {/if}
          {/each}
        </div>
      {/if}
      {#if firstUnavailable !== null && activeCard === null}
        <p class="text-[11px] text-muted-foreground">
          {tr(firstUnavailable.reason.key, firstUnavailable.reason.params)}
        </p>
      {/if}
    </section>
  {:else if activeCard !== null}
    {@const simpleDanger = dangerText(activeCard)}
    <section
      data-testid="variant-cards"
      class="flex flex-col gap-1 rounded-md border border-primary/35 bg-primary/10 px-2.5 py-2"
    >
      <div class="flex items-baseline justify-between gap-2">
        <strong class="text-[13px] font-semibold text-foreground">
          {tr("route.panel.bestRoute")} · <span class="tabular font-mono">{activeCard.durationText}</span>
        </strong>
        <span class="tabular shrink-0 text-[11.5px] whitespace-nowrap text-muted-foreground">
          {activeCard.summary.distanceYd > 0
            ? `${activeCard.distanceText} · ${activeCard.fareText}`
            : activeCard.fareText}
        </span>
      </div>
      <div class="flex items-center justify-between gap-2 text-[11px]">
        <span class="text-muted-foreground">{activeCard.title}</span>
        {#if onSwitchToPower}
          <button type="button" class="font-medium text-primary hover:underline" onclick={onSwitchToPower}>
            {tr("route.panel.compareVariants")}
          </button>
        {/if}
      </div>
      {#if simpleDanger !== null}
        <p class="mt-0.5 text-[11px] text-amber-300">{simpleDanger}</p>
      {/if}
    </section>
  {/if}
{/if}
