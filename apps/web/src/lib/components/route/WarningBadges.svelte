<script lang="ts">
  import AlertTriangle from "@lucide/svelte/icons/triangle-alert";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
  import type { RouteMessage } from "$lib/route/route-messages";

  let {
    messages = [],
    count,
    codes = [],
    tr,
    expanded = false,
    banner = false,
  }: {
    /** Translated warning message descriptors for a leg or response. */
    messages?: readonly RouteMessage[];
    /** Explicit warning count override (used on variant cards that only carry warning codes). */
    count?: number;
    /** Raw warning codes listed in the tooltip when `messages` is not provided. */
    codes?: readonly string[];
    /** Route catalogue translation function. */
    tr: (key: RouteMessageKey, params?: Readonly<Record<string, string | number>>) => string;
    /** Whether to render the expanded warning lines instead of only the compact count badge. */
    expanded?: boolean;
    /** Whether to render as a response-level warning banner above the variant cards. */
    banner?: boolean;
  } = $props();

  const totalCount = $derived(count ?? messages.length);
  const tooltipText = $derived(
    messages.length > 0 ? messages.map((message) => tr(message.key, message.params)).join("\n") : codes.join(", "),
  );
</script>

{#if banner && messages.length > 0}
  <div
    class="flex flex-col gap-1 rounded-md border border-amber-500/40 bg-amber-500/10 px-2.5 py-2 text-xs text-amber-700 dark:text-amber-300"
    role="status"
  >
    {#each messages as message, index (`${message.key}-${index}`)}
      <div class="flex items-start gap-1.5">
        <AlertTriangle class="mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
        <span>{tr(message.key, message.params)}</span>
      </div>
    {/each}
  </div>
{:else if expanded && messages.length > 0}
  <ul class="flex flex-col gap-1 text-xs text-amber-700 dark:text-amber-300">
    {#each messages as message, index (`${message.key}-${index}`)}
      <li class="flex items-start gap-1.5">
        <AlertTriangle class="mt-0.5 size-3 shrink-0" aria-hidden="true" />
        <span>{tr(message.key, message.params)}</span>
      </li>
    {/each}
  </ul>
{:else if totalCount > 0}
  <Badge
    variant="outline"
    class="border-amber-500/50 text-[11px] text-amber-700 dark:text-amber-300"
    title={tooltipText || undefined}
  >
    <AlertTriangle class="size-3" aria-hidden="true" />
    <span>
      {tr(totalCount === 1 ? "route.badge.warnings.one" : "route.badge.warnings", { count: totalCount })}
    </span>
  </Badge>
{/if}
