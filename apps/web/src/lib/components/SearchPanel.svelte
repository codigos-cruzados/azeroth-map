<script lang="ts">
  import Search from "@lucide/svelte/icons/search";
  import X from "@lucide/svelte/icons/x";
  import { isAbortError, type LayerName, type SearchResultDto } from "@wowmap/api-client";
  import { searchWorld } from "$lib/api";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import { i18n, mapNameKey, t, type MessageKey } from "$lib/i18n/i18n.svelte";
  import { log } from "$lib/log";
  import type { SearchPanelProps } from "./search-panel-props";

  /** Debounce delay in milliseconds before dispatching a search query. */
  const SEARCH_DEBOUNCE_MS = 180;

  /** Layer scope filter choices rendered in the command palette filter bar. */
  type LayerFilter = "all" | "flights" | "transport" | "services";

  let {
    open,
    onOpenChange,
    onSelectResult,
    onAddToRoute,
    routeStopsFull = false,
    initialResults = [],
  }: SearchPanelProps = $props();

  let query = $state("");
  let layerFilter = $state<LayerFilter>("all");
  let fetchedResults = $state.raw<readonly SearchResultDto[] | null>(null);
  const rawResults = $derived(fetchedResults ?? initialResults);
  const results = $derived(
    layerFilter === "all" ? rawResults : rawResults.filter((item) => item.layer === layerFilter),
  );
  let loading = $state(false);
  let errorText = $state<string | null>(null);
  let activeIndex = $state(0);
  let inputEl = $state<HTMLInputElement | undefined>(undefined);

  const filterChips = $derived<{ readonly id: LayerFilter; readonly label: string }[]>([
    { id: "all", label: t("search.filter.all") },
    { id: "flights", label: t("layer.flights") },
    { id: "transport", label: t("layer.transport") },
    { id: "services", label: t("layer.services") },
  ]);

  /**
   * Map a layer name to its translated label key.
   *
   * @param layer - Layer identifier from the API.
   * @returns Translation key for the layer.
   */
  function layerLabelKey(layer: LayerName): MessageKey {
    return `layer.${layer}`;
  }

  const duplicateKeys = $derived.by(() => {
    const counts = new Map<string, number>();
    for (const item of results) {
      const k = `${item.layer}|${item.label}|${item.sublabel ?? ""}`;
      counts.set(k, (counts.get(k) ?? 0) + 1);
    }
    return counts;
  });

  const duplicateMapKeys = $derived.by(() => {
    const counts = new Map<string, number>();
    for (const item of results) {
      const k = `${item.layer}|${item.label}|${item.sublabel ?? ""}|${String(item.mapId)}`;
      counts.set(k, (counts.get(k) ?? 0) + 1);
    }
    return counts;
  });

  /**
   * Resolve a faction dot colour class for a search result row, falling back to `item.icon` (e.g. `flight_alliance`)
   * when `item.faction` is null on flight-master records.
   *
   * @param item - Search result record.
   * @returns Tailwind background class for the indicator dot.
   */
  function factionDotClass(item: SearchResultDto): string {
    const normalized = item.faction?.toLowerCase() ?? "";
    const icon = typeof item.icon === "string" ? item.icon.toLowerCase() : "";
    if (normalized === "horde" || icon.includes("horde")) {
      return "bg-faction-horde";
    }
    if (normalized === "alliance" || icon.includes("alliance")) {
      return "bg-faction-alliance";
    }
    return "bg-faction-neutral";
  }

  /**
   * Build the secondary line for a search result, appending the continent/map name on transport endpoints or duplicate
   * rows so bidirectional docks are immediately distinguishable.
   *
   * @param item - Search result record.
   * @returns Sublabel string, or `null` when none applies.
   */
  function resultSublabel(item: SearchResultDto): string | null {
    const base = item.sublabel?.trim() || null;
    const dupKey = `${item.layer}|${item.label}|${item.sublabel ?? ""}`;
    const needsMap = item.layer === "transport" || (duplicateKeys.get(dupKey) ?? 0) > 1;
    const parts: string[] = [];
    if (base) {
      parts.push(base);
    }
    if (needsMap) {
      const mKey = mapNameKey(item.mapId);
      parts.push(mKey ? t(mKey) : t("map.unnamed", { id: item.mapId }));
    }
    const mapDupKey = `${dupKey}|${String(item.mapId)}`;
    if ((duplicateMapKeys.get(mapDupKey) ?? 0) > 1) {
      parts.push(`#${String(item.id)}`);
    }
    return parts.length > 0 ? parts.join(" · ") : null;
  }

  /**
   * Select a result, close the palette, and notify the parent to fly and inspect it.
   *
   * @param item - Selected search result.
   */
  function choose(item: SearchResultDto): void {
    onOpenChange(false);
    onSelectResult(item);
  }

  /**
   * Handle keyboard navigation inside the search input (`ArrowDown`, `ArrowUp`, `Enter`, `Shift+Enter`).
   *
   * @param event - Keyboard event from the input element.
   */
  function onInputKeyDown(event: KeyboardEvent): void {
    if (results.length === 0) {
      return;
    }
    if (event.key === "ArrowDown") {
      event.preventDefault();
      activeIndex = (activeIndex + 1) % results.length;
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      activeIndex = (activeIndex - 1 + results.length) % results.length;
    } else if (event.key === "Enter") {
      const selected = results[activeIndex];
      if (!selected) {
        return;
      }
      event.preventDefault();
      if (event.shiftKey && onAddToRoute && !routeStopsFull) {
        onOpenChange(false);
        onAddToRoute(selected);
        return;
      }
      choose(selected);
    }
  }

  // Focus the search input whenever the palette opens.
  $effect(() => {
    if (!open) {
      return;
    }
    queueMicrotask(() => {
      inputEl?.focus();
      inputEl?.select();
    });
  });

  // Debounced, abortable search backed by the session-scoped normalized cache.
  $effect(() => {
    const rawQuery = query.trim();
    const lang = i18n.locale;
    if (!open) {
      return;
    }
    if (rawQuery.length === 0) {
      fetchedResults = [];
      loading = false;
      errorText = null;
      activeIndex = 0;
      return;
    }

    const controller = new AbortController();
    loading = true;
    errorText = null;
    const timer = window.setTimeout(() => {
      searchWorld(rawQuery, lang, 20, controller.signal)
        .then((response) => {
          if (controller.signal.aborted) {
            return;
          }
          fetchedResults = response.results;
          activeIndex = 0;
          loading = false;
        })
        .catch((error: unknown) => {
          if (controller.signal.aborted || isAbortError(error)) {
            return;
          }
          log.warn("search request failed", { err: error });
          fetchedResults = [];
          loading = false;
          errorText = t("search.error");
        });
    }, SEARCH_DEBOUNCE_MS);

    return () => {
      window.clearTimeout(timer);
      controller.abort();
    };
  });
</script>

{#snippet searchBody()}
  <div class="flex items-center gap-2 border-b border-border px-3 py-2.5">
    <Search class="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
    <input
      id="search-world-input"
      name="search"
      data-testid="search-input"
      bind:this={inputEl}
      bind:value={query}
      type="search"
      class="h-7 min-w-0 flex-1 bg-transparent text-sm text-foreground outline-none placeholder:text-muted-foreground"
      placeholder={t("search.placeholder")}
      aria-label={t("search.placeholder")}
      onkeydown={onInputKeyDown}
    />
    <Button
      variant="ghost"
      size="icon-sm"
      class="size-7"
      aria-label={t("common.close")}
      onclick={() => onOpenChange(false)}
    >
      <X class="size-4" aria-hidden="true" />
    </Button>
  </div>

  <div
    class="flex items-center gap-1 border-b border-border/70 bg-background/45 px-3 py-1.5"
    role="group"
    aria-label={t("search.title")}
  >
    {#each filterChips as chip (chip.id)}
      <button
        type="button"
        data-testid="search-filter-{chip.id}"
        aria-pressed={layerFilter === chip.id}
        class="seg-btn rounded-full border px-2.5 py-0.5 text-[11.5px] font-medium transition-colors outline-none focus-visible:ring-2 focus-visible:ring-ring {layerFilter ===
        chip.id
          ? 'border-primary/45 bg-accent font-semibold text-foreground'
          : 'border-transparent bg-transparent text-muted-foreground hover:bg-secondary hover:text-foreground'}"
        onclick={() => {
          layerFilter = chip.id;
          activeIndex = 0;
          inputEl?.focus();
        }}
      >
        {chip.label}
      </button>
    {/each}
  </div>

  <div class="max-h-80 min-h-28 overflow-y-auto p-1.5" data-testid="search-results">
    {#if query.trim().length === 0 && results.length === 0}
      <p class="px-3 py-6 text-center text-sm text-muted-foreground">{t("search.hint")}</p>
    {:else if loading}
      <p class="px-3 py-6 text-center text-sm text-muted-foreground" role="status">{t("search.loading")}</p>
    {:else if errorText !== null}
      <p class="px-3 py-6 text-center text-sm text-destructive" role="alert">{errorText}</p>
    {:else if results.length === 0}
      <p class="px-3 py-6 text-center text-sm text-muted-foreground">
        {t("search.noResults", { query: query.trim() })}
      </p>
    {:else}
      <ul class="flex flex-col gap-0.5" role="listbox" aria-label={t("search.title")}>
        {#each results as item, index (`${item.layer}:${item.id}`)}
          {@const sub = resultSublabel(item)}
          <li
            role="option"
            aria-selected={index === activeIndex}
            class="group flex items-center gap-1.5 rounded-md px-1 py-0.5 transition-colors {index === activeIndex
              ? 'bg-accent text-accent-foreground'
              : 'hover:bg-accent'}"
          >
            <button
              type="button"
              class="flex min-w-0 flex-1 items-center justify-between gap-2.5 rounded-sm px-2 py-1.5 text-left text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring"
              onclick={() => choose(item)}
              onmouseenter={() => (activeIndex = index)}
            >
              <span class="flex min-w-0 items-center gap-2">
                <span class="size-2 shrink-0 rounded-full {factionDotClass(item)}" aria-hidden="true"></span>
                <span class="flex min-w-0 flex-col">
                  <span class="truncate text-[13px] font-medium text-foreground">{item.label}</span>
                  {#if sub}
                    <span class="truncate text-[11px] text-muted-foreground">{sub}</span>
                  {/if}
                </span>
              </span>
              <Badge variant="secondary" class="shrink-0 text-[11px]">{t(layerLabelKey(item.layer))}</Badge>
            </button>
            {#if onAddToRoute}
              <div class="flex w-[92px] shrink-0 justify-end pr-0.5">
                <Button
                  variant="secondary"
                  size="sm"
                  class="h-7 px-2 text-[11.5px] transition-opacity {index === activeIndex
                    ? 'opacity-100'
                    : 'opacity-100 sm:opacity-0 sm:group-hover:opacity-100 sm:group-focus-within:opacity-100'}"
                  disabled={routeStopsFull}
                  title={routeStopsFull ? t("route.stops.limit") : undefined}
                  onclick={() => {
                    onOpenChange(false);
                    onAddToRoute(item);
                  }}
                >
                  {routeStopsFull ? t("route.stops.limit") : t("search.addToRoute")}
                </Button>
              </div>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
  </div>

  <div
    class="flex flex-wrap items-center gap-3 border-t border-border bg-background/70 px-3 py-2 text-[11px] text-muted-foreground"
  >
    <span
      ><kbd class="rounded border border-border bg-background px-1 py-0.5 font-mono text-[10px]">↑↓</kbd>
      {t("search.keys.nav")}</span
    >
    <span
      ><kbd class="rounded border border-border bg-background px-1 py-0.5 font-mono text-[10px]">↵</kbd>
      {t("search.keys.fly")}</span
    >
    <span
      ><kbd class="rounded border border-border bg-background px-1 py-0.5 font-mono text-[10px]">Shift+↵</kbd>
      {t("search.keys.route")}</span
    >
    <span class="ml-auto"
      ><kbd class="rounded border border-border bg-background px-1 py-0.5 font-mono text-[10px]">Esc</kbd>
      {t("search.keys.close")}</span
    >
  </div>
{/snippet}

{#if typeof document === "undefined"}
  {#if open}
    <div role="dialog" aria-label={t("search.title")}>
      {@render searchBody()}
    </div>
  {/if}
{:else}
  <Dialog.Root {open} {onOpenChange}>
    <Dialog.Content
      data-testid="search-panel"
      showCloseButton={false}
      class="top-[10vh] max-w-[540px] translate-y-0 gap-0 overflow-hidden p-0"
      aria-describedby="search-description"
    >
      <Dialog.Header class="sr-only">
        <Dialog.Title>{t("search.title")}</Dialog.Title>
        <Dialog.Description id="search-description">{t("search.description")}</Dialog.Description>
      </Dialog.Header>

      {@render searchBody()}
    </Dialog.Content>
  </Dialog.Root>
{/if}
