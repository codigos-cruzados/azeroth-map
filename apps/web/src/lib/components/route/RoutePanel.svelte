<script lang="ts">
  import { onMount } from "svelte";
  import { createApiClient } from "@wowmap/api-client";
  import type { RoutePanelProps } from "$lib/components/route-panel-props";
  import { toast } from "$lib/components/ui/sonner/index.js";
  import { i18n, mapNameKey, t } from "$lib/i18n/i18n.svelte";
  import { tr } from "$lib/route/route-i18n.svelte";
  import { createProfileController, type ProfileController } from "$lib/route/profile-controller.svelte";
  import { createRouteShellPort } from "$lib/route/route-inbox";
  import type { MessageContext } from "$lib/route/route-messages";
  import { createRouteStore, type RouteStore } from "$lib/route/route-store.svelte";
  import RoutePanelView from "./RoutePanelView.svelte";

  let { ui, bridge, maps, open, onOpenChange }: RoutePanelProps = $props();

  let store = $state.raw<RouteStore | null>(null);
  let profiles = $state.raw<ProfileController | null>(null);

  const ctx: MessageContext = {
    tr,
    mapName(mapId: number): string {
      const key = mapNameKey(mapId);
      if (key !== null) {
        return t(key);
      }
      const found = maps.find((map) => map.id === mapId);
      return found?.internalName ?? `#${String(mapId)}`;
    },
  };

  const styles = $derived(ui.enginePhase === "ready" ? bridge.routeStyles() : bridge.routeStyles());

  $effect(() => {
    const locale = i18n.locale;
    profiles?.setLocale(locale);
  });

  onMount(() => {
    const client = createApiClient({ baseUrl: "" });
    const created = createRouteStore({
      client,
      bridge,
      storage: localStorage,
      shell: createRouteShellPort(ui),
      notify(message) {
        toast(tr(message.key, message.params));
      },
      onOutsideMap() {
        toast.error(t("route.error.outsideMap"));
      },
    });
    const createdProfiles = createProfileController({
      client,
      store: created,
      getLocale: () => i18n.locale,
      notify(message) {
        toast(tr(message.key, message.params));
      },
    });
    store = created;
    profiles = createdProfiles;
    void createdProfiles.load();
    ui.routeSelectLeg = (leg: number) => {
      created.selectLeg(leg);
    };

    /**
     * Cancel map pick mode when Escape is pressed.
     *
     * @param event - Window keydown event.
     */
    function onKeyDown(event: KeyboardEvent): void {
      if (event.key === "Escape" && created.pickMode) {
        event.preventDefault();
        created.setPickMode(false);
      }
    }

    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      ui.routeSelectLeg = null;
      createdProfiles.dispose();
      created.dispose();
      profiles = null;
      store = null;
    };
  });
</script>

{#if open && store !== null && profiles !== null}
  <RoutePanelView
    {store}
    {profiles}
    {styles}
    {tr}
    {ctx}
    locale={i18n.locale}
    uiMode={ui.options.uiMode}
    hoveredRouteLeg={ui.hoveredRouteLeg}
    innkeeperName={(npcId) => profiles?.innkeeperName(npcId) ?? null}
    onSwitchToPower={() => ui.setOption("uiMode", "power")}
    onClose={() => onOpenChange(false)}
  />
{/if}
