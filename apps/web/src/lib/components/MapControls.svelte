<script lang="ts">
  import Compass from "@lucide/svelte/icons/compass";
  import Minus from "@lucide/svelte/icons/minus";
  import Plus from "@lucide/svelte/icons/plus";
  import { Button } from "$lib/components/ui/button/index.js";
  import * as Tooltip from "$lib/components/ui/tooltip/index.js";
  import { t } from "$lib/i18n/i18n.svelte";
  import { cn } from "$lib/utils.js";

  let {
    bearingDeg,
    tilted = $bindable(false),
    onZoomIn,
    onZoomOut,
    onResetNorth,
  }: {
    /** Camera bearing in degrees. The compass needle turns with it. */
    bearingDeg: number;
    /** `true` for the 2.5D view (pitch 52 degrees), `false` for 2D. */
    tilted?: boolean;
    /** Zoom one level in. */
    onZoomIn: () => void;
    /** Zoom one level out. */
    onZoomOut: () => void;
    /** Turn the camera back to north. */
    onResetNorth: () => void;
  } = $props();
</script>

<div
  data-testid="map-controls"
  class="absolute right-3 bottom-3 z-20 flex flex-col items-center gap-1 rounded-[10px] border border-border bg-surface-hud p-1 shadow-[var(--shadow-hud)]"
>
  <Tooltip.Root>
    <Tooltip.Trigger>
      {#snippet child({ props })}
        <Button
          {...props}
          variant="ghost"
          size="icon-sm"
          aria-label={t("map.control.resetNorth")}
          onclick={onResetNorth}
        >
          <!-- The needle turns with the bearing (transform only). -->
          <Compass class="size-4" style={`transform: rotate(${-bearingDeg}deg)`} aria-hidden="true" />
        </Button>
      {/snippet}
    </Tooltip.Trigger>
    <Tooltip.Content side="left">{t("map.control.resetNorth")}</Tooltip.Content>
  </Tooltip.Root>

  <span class="h-px w-5 bg-border" aria-hidden="true"></span>

  <Tooltip.Root>
    <Tooltip.Trigger>
      {#snippet child({ props })}
        <Button
          {...props}
          variant="ghost"
          size="sm"
          data-testid="toggle-25d-btn"
          aria-label={t("viewMode.aria")}
          aria-pressed={tilted}
          class={cn(
            "h-7 w-8 px-0 text-[11px] font-semibold",
            tilted ? "border border-primary/45 bg-accent text-primary" : "text-muted-foreground hover:text-foreground",
          )}
          onclick={() => {
            tilted = !tilted;
          }}
        >
          {t("viewMode.toggle")}
        </Button>
      {/snippet}
    </Tooltip.Trigger>
    <Tooltip.Content side="left">{t("viewMode.aria")}</Tooltip.Content>
  </Tooltip.Root>

  <span class="h-px w-5 bg-border" aria-hidden="true"></span>

  <Tooltip.Root>
    <Tooltip.Trigger>
      {#snippet child({ props })}
        <Button {...props} variant="ghost" size="icon-sm" aria-label={t("map.control.zoomIn")} onclick={onZoomIn}>
          <Plus class="size-4" aria-hidden="true" />
        </Button>
      {/snippet}
    </Tooltip.Trigger>
    <Tooltip.Content side="left">{t("map.control.zoomIn")}</Tooltip.Content>
  </Tooltip.Root>

  <Tooltip.Root>
    <Tooltip.Trigger>
      {#snippet child({ props })}
        <Button {...props} variant="ghost" size="icon-sm" aria-label={t("map.control.zoomOut")} onclick={onZoomOut}>
          <Minus class="size-4" aria-hidden="true" />
        </Button>
      {/snippet}
    </Tooltip.Trigger>
    <Tooltip.Content side="left">{t("map.control.zoomOut")}</Tooltip.Content>
  </Tooltip.Root>
</div>
