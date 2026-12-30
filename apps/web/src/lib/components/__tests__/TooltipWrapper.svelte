<script lang="ts">
  import type { ComponentProps } from "svelte";
  import * as Tooltip from "$lib/components/ui/tooltip/index.js";
  import MapControls from "../MapControls.svelte";
  import TopBar from "../TopBar.svelte";

  let {
    topBarProps,
    mapControlsProps,
  }: {
    /** Props forwarded to {@link TopBar} when rendering the top chrome inside a tooltip provider. */
    topBarProps?: ComponentProps<typeof TopBar>;
    /** Props forwarded to {@link MapControls} when rendering camera controls inside a tooltip provider. */
    mapControlsProps?: ComponentProps<typeof MapControls>;
  } = $props();
</script>

<Tooltip.Provider>
  {#if topBarProps}
    <TopBar {...topBarProps} />
  {:else if mapControlsProps}
    <MapControls {...mapControlsProps} />
  {/if}
</Tooltip.Provider>
