<script lang="ts">
  import { Button } from "$lib/components/ui/button/index.js";
  import { Skeleton } from "$lib/components/ui/skeleton/index.js";
  import { mapNameKey, t } from "$lib/i18n/i18n.svelte";
  import { cn } from "$lib/utils.js";
  import type { ViewKey } from "$lib/world-view";

  let {
    views,
    selected,
    loading,
    onSelect,
  }: {
    /** Keys in display order: continents from west to east with `"world"` in the middle. */
    views: readonly ViewKey[];
    /** The selected view. */
    selected: ViewKey;
    /** `true` while the maps load. A skeleton is shown instead of the picker. */
    loading: boolean;
    /** Called with the key the person picked. */
    onSelect: (key: ViewKey) => void;
  } = $props();

  /**
   * Translated label of a view.
   *
   * @param key - `"world"` or a map id.
   * @returns The name to show.
   */
  function labelOf(key: ViewKey): string {
    if (key === "world") {
      return t("view.world");
    }
    const nameKey = mapNameKey(key);
    return nameKey ? t(nameKey) : t("map.unnamed", { id: key });
  }
</script>

{#if loading}
  <Skeleton class="h-[38px] w-72 rounded-[10px]" />
{:else}
  <div
    role="group"
    data-testid="continent-picker"
    aria-label={t("view.picker")}
    class="inline-flex h-[38px] flex-wrap items-center justify-center gap-0.5 rounded-[10px] border border-border bg-surface-hud p-1 shadow-[var(--shadow-hud)]"
  >
    {#each views as key (key)}
      <Button
        variant="ghost"
        size="sm"
        aria-pressed={selected === key}
        data-state={selected === key ? "on" : "off"}
        class={cn(
          "h-7 px-2.5 text-[12.5px] text-muted-foreground",
          selected === key && "bg-accent font-semibold text-foreground",
        )}
        onclick={() => onSelect(key)}
      >
        {labelOf(key)}
      </Button>
    {/each}
  </div>
{/if}
