<script lang="ts">
  import ChevronDown from "@lucide/svelte/icons/chevron-down";
  import ChevronRight from "@lucide/svelte/icons/chevron-right";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import type { RouteMode, RouteStyle } from "$lib/engine-bridge";
  import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
  import type { StepSegmentGroup, StepView } from "$lib/route/route-view";
  import WarningBadges from "./WarningBadges.svelte";

  let {
    groups,
    styles,
    hoveredLeg,
    selectedLeg,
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
  <section class="flex flex-col gap-3">
    {#each groups as group (group.segment)}
      <div class="flex flex-col gap-1.5">
        <h3 class="text-[11px] font-semibold tracking-wider text-muted-foreground uppercase">
          {tr(group.header.key, group.header.params)}
        </h3>
        <ol class="flex flex-col gap-1">
          {#each group.steps as step (step.legIndex)}
            {@const isHovered = hoveredLeg === step.legIndex}
            {@const isSelected = selectedLeg === step.legIndex}
            {@const isExpanded = expandedSteps.has(step.legIndex)}
            {@const expandable = hasExpandableDetails(step)}
            <li
              data-route-step={step.legIndex}
              data-route-mode={step.mode}
              data-hovered={isHovered ? "true" : undefined}
              data-selected={isSelected ? "true" : undefined}
              class="flex flex-col gap-1 rounded-md border px-2 py-1.5 text-xs transition-colors {isSelected
                ? 'border-primary bg-primary/10'
                : isHovered
                  ? 'border-border bg-accent/60'
                  : 'border-border/70 bg-background/60'}"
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
                    <span class="font-medium text-foreground">{tr(step.modeKey)}</span>
                    <span class="shrink-0 font-mono text-[11px] text-muted-foreground">{step.durationText}</span>
                  </div>
                  <p class="text-[11px] text-muted-foreground">
                    {tr(step.stepText.key, step.stepText.params)}
                  </p>
                  {#if step.distanceText !== null || step.fareText !== null}
                    <div class="mt-0.5 flex flex-wrap items-center gap-2 text-[11px] text-muted-foreground">
                      {#if step.distanceText !== null}
                        <span>{step.distanceText}</span>
                      {/if}
                      {#if step.fareText !== null}
                        <span>{step.fareText}</span>
                      {/if}
                    </div>
                  {/if}
                </div>
              </button>

              {#if step.movedBadge !== null || step.isEstimated || step.hearthstoneGuessed || step.warnings.length > 0 || expandable}
                <div class="flex flex-wrap items-center gap-1 pl-4">
                  {#if step.movedBadge !== null}
                    <Badge variant="outline" class="px-1.5 py-0 text-[10px]">
                      {tr(step.movedBadge.key, step.movedBadge.params)}
                    </Badge>
                  {/if}
                  {#if step.isEstimated}
                    <Badge variant="outline" class="px-1.5 py-0 text-[10px]">
                      {tr("route.badge.estimated")}
                    </Badge>
                  {/if}
                  {#if step.hearthstoneGuessed}
                    <Badge variant="secondary" class="px-1.5 py-0 text-[10px]">
                      {tr("route.hearthstone.levelGuessed")}
                    </Badge>
                    {#if step.hearthstoneAlternativesCount > 0}
                      <span class="text-[10px] text-muted-foreground">
                        {tr(
                          step.hearthstoneAlternativesCount === 1
                            ? "route.hearthstone.alternatives.one"
                            : "route.hearthstone.alternatives",
                          { count: step.hearthstoneAlternativesCount },
                        )}
                      </span>
                    {/if}
                  {/if}
                  {#if step.warnings.length > 0}
                    <WarningBadges messages={step.warnings} {tr} />
                  {/if}
                  {#if expandable}
                    <button
                      type="button"
                      class="ml-auto inline-flex items-center gap-0.5 text-[11px] text-muted-foreground hover:text-foreground"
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
                </div>
              {/if}

              {#if isExpanded && expandable}
                <div class="flex flex-col gap-1 border-t border-border/50 pt-1.5 pl-4">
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
