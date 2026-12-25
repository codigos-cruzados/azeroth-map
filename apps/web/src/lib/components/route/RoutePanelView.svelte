<script lang="ts">
  import ChevronDown from "@lucide/svelte/icons/chevron-down";
  import RotateCw from "@lucide/svelte/icons/rotate-cw";
  import X from "@lucide/svelte/icons/x";
  import { Button } from "$lib/components/ui/button/index.js";
  import * as Collapsible from "$lib/components/ui/collapsible/index.js";
  import { Separator } from "$lib/components/ui/separator/index.js";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import type { RouteMode, RouteStyle } from "$lib/engine-bridge";
  import type { Locale } from "$lib/i18n/i18n.svelte";
  import type { ProfileController } from "$lib/route/profile-controller.svelte";
  import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
  import { modeMessageKey, warningMessage, type MessageContext } from "$lib/route/route-messages";
  import type { RouteStore } from "$lib/route/route-store.svelte";
  import { buildSteps, buildStopRows, buildVariantCards } from "$lib/route/route-view";
  import ProfileSection from "./ProfileSection.svelte";
  import StepList from "./StepList.svelte";
  import StopList from "./StopList.svelte";
  import VariantCards from "./VariantCards.svelte";
  import WarningBadges from "./WarningBadges.svelte";

  let {
    store,
    profiles = null,
    styles,
    tr,
    ctx,
    locale = "en",
    hoveredRouteLeg = null,
    innkeeperName,
    onClose,
  }: {
    /** Reactive route store (or plain-object fake in server-render tests). */
    store: RouteStore;
    /** Optional character profile controller (or plain-object fake in server-render tests). */
    profiles?: ProfileController | null;
    /** Per-mode route styles from `bridge.routeStyles()`, or `null` before engine ready. */
    styles: Readonly<Record<RouteMode, RouteStyle>> | null;
    /** Route catalogue translation function. */
    tr: (key: RouteMessageKey, params?: Readonly<Record<string, string | number>>) => string;
    /** Translation and map-name lookup context for warnings and cards. */
    ctx: MessageContext;
    /** Active UI locale for number formatting and transport names. */
    locale?: Locale;
    /** Hovered route leg from the map canvas (`ui.hoveredRouteLeg`), or `null`. */
    hoveredRouteLeg?: number | null;
    /** Optional innkeeper name resolver for hearthstone steps; defaults to `profiles.innkeeperName`. */
    innkeeperName?: (npcId: number) => string | null;
    /** Called when the user closes the panel. */
    onClose: () => void;
  } = $props();

  let legendOpen = $state(false);

  const activeProfile = $derived(
    profiles !== null
      ? ((store.profileId !== null ? profiles.profiles.find((profile) => profile.id === store.profileId) : undefined) ??
          profiles.profiles.find((profile) => profile.isDefault) ??
          null)
      : null,
  );
  const showHearthstoneHint = $derived(
    store.options.useHearthstone &&
      activeProfile !== null &&
      (!activeProfile.hearthstone.enabled || activeProfile.hearthstone.npcId === null),
  );
  const resolveInnkeeperName = $derived(
    innkeeperName ?? (profiles !== null ? (npcId: number) => profiles.innkeeperName(npcId) : () => null),
  );
  const noDefaultProfileError = $derived(store.status === "error" && store.error?.key === "route.profile.none");

  const stopRows = $derived(buildStopRows(store.stops, store.response, store.errorStops));
  const stopLabels = $derived(store.stops.map((stop) => stop.label));
  const responseWarnings = $derived(
    store.response !== null ? store.response.warnings.map((warning) => warningMessage(warning, ctx)) : [],
  );
  const variantCards = $derived(store.response !== null ? buildVariantCards(store.response, ctx, locale) : []);
  const stepGroups = $derived(
    store.response !== null
      ? buildSteps(store.response, store.selectedVariant, ctx, {
          locale,
          stopLabels,
          innkeeperName: resolveInnkeeperName,
          skippedLegs: store.skippedLegs,
        })
      : [],
  );
  const activeHoverLeg = $derived(store.hoveredLeg ?? hoveredRouteLeg);
  const legendEntries = $derived(styles !== null ? (Object.entries(styles) as readonly [RouteMode, RouteStyle][]) : []);
</script>

<aside
  class="pointer-events-auto absolute top-3 bottom-3 left-3 z-20 flex w-96 max-w-[calc(100vw-1.5rem)] flex-col overflow-hidden rounded-lg border border-border bg-card/95 shadow-lg backdrop-blur-sm"
  aria-label={tr("route.panel.title")}
>
  <div class="flex items-center justify-between gap-2 border-b border-border px-3 py-2">
    <h2 class="text-sm font-semibold text-foreground">{tr("route.panel.title")}</h2>
    <Button variant="ghost" size="icon-sm" aria-label={tr("route.panel.close")} onclick={onClose}>
      <X class="size-4" aria-hidden="true" />
    </Button>
  </div>

  <div class="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto p-3">
    {#if profiles !== null}
      <ProfileSection
        controller={profiles}
        selectedProfileId={store.profileId}
        noDefaultError={noDefaultProfileError}
        {tr}
        mapName={ctx.mapName}
        onSelectProfile={(id) => store.selectProfile(id)}
      />

      <Separator />
    {/if}

    <StopList
      rows={stopRows}
      pickMode={store.pickMode}
      {tr}
      onTogglePickMode={(on) => store.setPickMode(on)}
      onRemove={(id) => store.removeStop(id)}
      onMove={(id, to) => store.moveStop(id, to)}
      onReverse={() => store.reverse()}
      onClear={() => store.clear()}
      onChooseFloor={(id, z) => store.chooseFloor(id, z)}
    />

    <Separator />

    <section class="flex flex-col gap-2">
      <label class="flex items-center justify-between gap-3 text-xs">
        <span class="text-foreground">{tr("route.options.avoidSteep")}</span>
        <Switch
          aria-label={tr("route.options.avoidSteep")}
          checked={store.options.avoidSteep}
          onCheckedChange={(value) => store.setOption("avoidSteep", value)}
        />
      </label>
      <label class="flex items-center justify-between gap-3 text-xs">
        <span class="text-foreground">{tr("route.options.useHearthstone")}</span>
        <Switch
          aria-label={tr("route.options.useHearthstone")}
          checked={store.options.useHearthstone}
          onCheckedChange={(value) => store.setOption("useHearthstone", value)}
        />
      </label>
      {#if showHearthstoneHint}
        <p class="text-[11px] text-amber-700 dark:text-amber-300" data-hearthstone-hint="true" role="status">
          {tr("route.options.hearthstoneHint")}
        </p>
      {/if}
    </section>

    <Separator />

    {#if store.status === "requesting"}
      <p class="py-4 text-center text-xs text-muted-foreground" role="status">
        {tr("route.panel.requesting")}
      </p>
    {:else if store.status === "error" && store.error !== null && !(profiles !== null && noDefaultProfileError)}
      <div
        class="flex flex-col gap-2 rounded-md border border-destructive/50 bg-destructive/10 p-2.5 text-xs text-destructive"
        role="alert"
      >
        <p>{tr(store.error.key, store.error.params)}</p>
        {#if store.retryable}
          <div>
            <Button variant="outline" size="sm" onclick={() => store.retry()}>
              <RotateCw class="size-3.5" aria-hidden="true" />
              <span>{tr("route.error.retry")}</span>
            </Button>
          </div>
        {/if}
      </div>
    {:else if store.stops.length < 2}
      <div class="flex flex-col gap-1 py-4 text-center text-xs text-muted-foreground">
        <p class="font-medium text-foreground">{tr("route.panel.empty")}</p>
        <p>{tr("route.panel.hint")}</p>
      </div>
    {:else if store.response !== null}
      {#if responseWarnings.length > 0}
        <WarningBadges messages={responseWarnings} banner {tr} />
      {/if}

      <VariantCards
        cards={variantCards}
        selectedVariant={store.selectedVariant}
        {tr}
        onSelectVariant={(kind) => store.selectVariant(kind)}
      />

      <StepList
        groups={stepGroups}
        {styles}
        hoveredLeg={activeHoverLeg}
        selectedLeg={store.selectedLeg}
        {tr}
        innkeeperName={resolveInnkeeperName}
        onHoverLeg={(index) => store.hoverLeg(index)}
        onSelectLeg={(index) => store.selectLeg(index)}
      />
    {/if}

    {#if legendEntries.length > 0}
      <Separator />
      <Collapsible.Root bind:open={legendOpen}>
        <Collapsible.Trigger
          class="flex w-full items-center justify-between text-xs font-medium text-muted-foreground hover:text-foreground"
        >
          <span>{tr("route.legend.title")}</span>
          <ChevronDown class="size-3.5 transition-transform {legendOpen ? 'rotate-180' : ''}" aria-hidden="true" />
        </Collapsible.Trigger>
        <Collapsible.Content class="pt-2">
          <ul class="grid grid-cols-2 gap-1 text-[11px] text-muted-foreground">
            {#each legendEntries as [mode, style] (mode)}
              <li class="flex items-center gap-1.5">
                <span
                  class="inline-block size-2.5 shrink-0 rounded-full"
                  style="background-color: {style.colour}"
                  aria-hidden="true"
                ></span>
                <span class="truncate">{tr(modeMessageKey(mode))}</span>
              </li>
            {/each}
          </ul>
        </Collapsible.Content>
      </Collapsible.Root>
    {/if}
  </div>
</aside>
