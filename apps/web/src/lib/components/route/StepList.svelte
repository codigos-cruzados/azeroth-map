<script lang="ts">
  import ChevronDown from "@lucide/svelte/icons/chevron-down";
  import ChevronRight from "@lucide/svelte/icons/chevron-right";
  import type { RouteMode, RouteStyle } from "$lib/engine-bridge";
  import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
  import type { StepSegmentGroup, StepView } from "$lib/route/route-view";
  import type { UiMode } from "$lib/state/map-state.svelte";
  import WarningBadges from "./WarningBadges.svelte";

  let {
    groups,
    styles,
    hoveredLeg,
    selectedLeg,
    uiMode = "power",
    tr,
    innkeeperName: _innkeeperName = () => null,
    onHoverLeg,
    onSelectLeg,
  }: {
    /** Segment-grouped steps built by `buildSteps`. */
    groups: readonly StepSegmentGroup[];
    /** Per-mode visual styles from `bridge.routeStyles()`, or `null` before engine ready. */
    styles: Readonly<Record<RouteMode, RouteStyle>> | null;
    /** Active hovered leg index (`store.hoveredLeg ?? ui.hoveredRouteLeg`), or `null`. */
    hoveredLeg: number | null;
    /** Active selected leg index (`store.selectedLeg`), or `null`. */
    selectedLeg: number | null;
    /** Active interface mode (`"simple"` hides snap offsets and estimated markers). */
    uiMode?: UiMode;
    /** Route catalogue translation function. */
    tr: (key: RouteMessageKey, params?: Readonly<Record<string, string | number>>) => string;
    /** Optional innkeeper display name resolver for hearthstone steps. */
    innkeeperName?: (npcId: number) => string | null;
    /** Highlight a leg on hover, or clear hover with `null`. */
    onHoverLeg: (index: number | null) => void;
    /** Select a leg on click. */
    onSelectLeg: (index: number | null) => void;
  } = $props();

  let expandedSteps = $state<ReadonlySet<number>>(new Set());
  const isPower = $derived(uiMode === "power");

  /**
   * Look up the swatch colour for a leg mode, falling back to neutral slate for unknown modes or before engine ready.
   *
   * @param mode - Leg travel mode string.
   * @returns CSS colour string.
   */
  function modeColour(mode: string): string {
    if (styles !== null && Object.hasOwn(styles, mode)) {
      const style = styles[mode as RouteMode];
      if (style !== undefined) {
        return style.colour;
      }
    }
    return "#64748b";
  }

  /**
   * Determine whether a step has expandable detail rows (warnings or multi-hop flight stops).
   *
   * @param step - Step view model.
   * @returns `true` when expanding reveals additional details.
   */
  function hasExpandableDetails(step: StepView): boolean {
    return step.warnings.length > 0 || step.flightNodes.length > 2;
  }

  /**
   * Build the quiet dot-separated metadata string for a step row (distance, fare, optional Power markers).
   *
   * @param step - Step view model.
   * @returns Metadata line text (empty string when none).
   */
  function stepMetaLine(step: StepView): string {
    const parts: string[] = [];
    if (step.distanceText !== null) {
      parts.push(step.distanceText);
    }
    if (step.fareText !== null) {
      parts.push(step.fareText);
    }
    if (isPower) {
      if (step.movedBadge !== null) {
        parts.push(tr(step.movedBadge.key, step.movedBadge.params));
      }
      if (step.isEstimated) {
        parts.push(tr("route.badge.estimated"));
      }
      if (step.hearthstoneGuessed) {
        parts.push(tr("route.hearthstone.levelGuessed"));
        if (step.hearthstoneAlternativesCount > 0) {
          parts.push(
            tr(
              step.hearthstoneAlternativesCount === 1
                ? "route.hearthstone.alternatives.one"
                : "route.hearthstone.alternatives",
              { count: step.hearthstoneAlternativesCount },
            ),
          );
        }
      }
    }
    return parts.join(" · ");
  }

  /**
   * Toggle the expanded state of one step row.
   *
   * @param legIndex - Zero-based leg index.
   */
  function toggleExpanded(legIndex: number): void {
    const next = new Set(expandedSteps);
    if (next.has(legIndex)) {
      next.delete(legIndex);
    } else {
      next.add(legIndex);
    }
    expandedSteps = next;
  }
</script>

{#if groups.length > 0}
  <section class="flex flex-col gap-3" data-testid="step-list">
    {#each groups as group (group.segment)}
      <div class="flex flex-col gap-1.5">
        <h3 class="text-[10.5px] font-semibold tracking-wider text-muted-foreground uppercase">
          {tr(group.header.key, group.header.params)}
        </h3>
        <ol class="flex flex-col gap-1.5">
          {#each group.steps as step (step.legIndex)}
            {@const isHovered = hoveredLeg === step.legIndex}
            {@const isSelected = selectedLeg === step.legIndex}
            {@const isExpanded = expandedSteps.has(step.legIndex)}
            {@const expandable = hasExpandableDetails(step)}
            {@const metaLine = stepMetaLine(step)}
            <li
              data-route-step={step.legIndex}
              data-route-mode={step.mode}
              data-hovered={isHovered ? "true" : undefined}
              data-selected={isSelected ? "true" : undefined}
              class="flex flex-col gap-1 rounded-md border px-2.5 py-2 text-xs transition-colors {isSelected
                ? 'border-primary bg-primary/14'
                : isHovered
                  ? 'border-primary/45 bg-accent/60'
                  : 'border-border/70 bg-surface-inset'}"
              onmouseenter={() => onHoverLeg(step.legIndex)}
              onmouseleave={() => onHoverLeg(null)}
            >
              <button
                type="button"
                class="flex w-full items-start gap-2 text-left outline-none focus-visible:ring-2 focus-visible:ring-ring"
                onclick={() => onSelectLeg(step.legIndex)}
              >
                <span
                  class="mt-1 inline-block size-2.5 shrink-0 rounded-full"
                  style="background-color: {modeColour(step.mode)}"
                  aria-hidden="true"
                ></span>

                <div class="min-w-0 flex-1">
                  <div class="flex items-baseline justify-between gap-2">
                    <span class="font-semibold text-foreground">{tr(step.modeKey)}</span>
                    <span class="tabular shrink-0 font-mono text-[11px] text-muted-foreground">
                      {step.durationText}
                    </span>
                  </div>
                  <p class="mt-0.5 text-[11.5px] text-muted-foreground">
                    {tr(step.stepText.key, step.stepText.params)}
                  </p>
                </div>
              </button>

              {#if metaLine || step.warnings.length > 0 || expandable}
                <div class="flex items-center justify-between gap-2 pl-[18px] text-[11px] text-muted-foreground">
                  <span class="tabular min-w-0 truncate">{metaLine}</span>
                  <span class="flex shrink-0 items-center gap-1.5">
                    {#if step.warnings.length > 0}
                      <WarningBadges messages={step.warnings} {tr} />
                    {/if}
                    {#if expandable}
                      <button
                        type="button"
                        class="inline-flex items-center gap-0.5 text-[11px] text-muted-foreground hover:text-foreground"
                        aria-expanded={isExpanded}
                        onclick={() => toggleExpanded(step.legIndex)}
                      >
                        {#if isExpanded}
                          <ChevronDown class="size-3" aria-hidden="true" />
                          <span>{tr("route.step.collapse")}</span>
                        {:else}
                          <ChevronRight class="size-3" aria-hidden="true" />
                          <span>{tr("route.step.expand")}</span>
                        {/if}
                      </button>
                    {/if}
                  </span>
                </div>
              {/if}

              {#if isExpanded && expandable}
                <div class="flex flex-col gap-1 border-t border-border/50 pt-1.5 pl-[18px]">
                  {#if step.flightNodes.length > 2}
                    <p class="text-[11px] text-muted-foreground">{step.flightNodes.join(" -> ")}</p>
                  {/if}
                  {#if step.warnings.length > 0}
                    <WarningBadges messages={step.warnings} expanded {tr} />
                  {/if}
                </div>
              {/if}
            </li>
          {/each}
        </ol>
      </div>
    {/each}
  </section>
{/if}
