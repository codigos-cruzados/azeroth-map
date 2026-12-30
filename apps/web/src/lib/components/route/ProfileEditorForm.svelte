<script lang="ts">
  import type { Faction, MovementMode } from "@wowmap/api-client";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { SegmentedControl, type SegmentedOption } from "$lib/components/ui/segmented-control/index.js";
  import { Separator } from "$lib/components/ui/separator/index.js";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import type { ProfileController } from "$lib/route/profile-controller.svelte";
  import {
    PROFILE_LEVEL_MAX,
    PROFILE_LEVEL_MIN,
    PROFILE_NAME_MAX,
    PROFILE_SPEED_BONUS_MAX,
    PROFILE_SPEED_BONUS_MIN,
    clientProblems,
    filterInnkeepers,
    formatInnkeeperLabel,
    groupTaxiNodes,
    lockedTaxiNodeProblems,
    withMovementMode,
    type ProfileFormValues,
  } from "$lib/route/profile-form";
  import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
  import { profileProblemMessage } from "$lib/route/route-messages";

  /** Tab identifiers inside the 3-tab Profile Editor dialog. */
  type EditorTab = "identity" | "flights" | "hearthstone";

  let {
    values,
    controller,
    tr,
    mapName,
    onChange,
    onSave,
    onCancel,
  }: {
    /** Current editable form values. */
    values: ProfileFormValues;
    /** Profile controller providing catalog data, saving status, and E6 problems. */
    controller: ProfileController;
    /** Route catalogue translation function. */
    tr: (key: RouteMessageKey, params?: Readonly<Record<string, string | number>>) => string;
    /** Resolver turning a map id into its localized display name. */
    mapName: (mapId: number) => string;
    /** Called whenever a form field changes. */
    onChange: (next: ProfileFormValues) => void;
    /** Called when the user submits the form. */
    onSave: () => void;
    /** Called when the user cancels the editor. */
    onCancel: () => void;
  } = $props();

  let activeTab = $state<EditorTab>("identity");
  let taxiFilter = $state("");
  let innFilter = $state("");

  const validationProblems = $derived(clientProblems(values));
  const saveDisabled = $derived(controller.saving || validationProblems.length > 0);
  const allTaxiGroups = $derived(
    controller.catalog !== null ? groupTaxiNodes(controller.catalog.taxiNodes, "", mapName) : [],
  );
  const taxiGroups = $derived(
    controller.catalog !== null ? groupTaxiNodes(controller.catalog.taxiNodes, taxiFilter, mapName) : [],
  );
  const totalByMap = $derived(new Map(allTaxiGroups.map((group) => [group.mapId, group.nodes])));
  const filteredInnkeepers = $derived(
    controller.catalog !== null ? filterInnkeepers(controller.catalog.innkeepers, innFilter, mapName) : [],
  );
  const lockedProblems = $derived(lockedTaxiNodeProblems(controller.problems.byPath, controller.sentLockedTaxiNodeIds));

  const factionOptions = $derived<readonly SegmentedOption<Faction>[]>([
    { value: "alliance", label: tr("route.faction.alliance"), dotClass: "bg-faction-alliance" },
    { value: "horde", label: tr("route.faction.horde"), dotClass: "bg-faction-horde" },
  ]);

  const movementOptions = $derived<readonly SegmentedOption<MovementMode>[]>([
    { value: "walk", label: tr("route.profile.movement.shortWalk") },
    { value: "mount60", label: tr("route.profile.movement.short60") },
    { value: "mount100", label: tr("route.profile.movement.short100") },
  ]);

  const showInnSection = $derived(
    values.hearthstone.enabled ||
      controller.catalogStatus === "missing" ||
      (controller.problems.byPath.get("hearthstone.npcId")?.length ?? 0) > 0,
  );

  /**
   * Translate a server `E6` problem code using `profileProblemMessage`.
   *
   * @param code - Problem code from `ApiError.details`.
   * @returns Localized problem text.
   */
  function problemText(code: string): string {
    const msg = profileProblemMessage(code);
    return tr(msg.key, msg.params);
  }

  /**
   * Return server `E6` problems mapped to one field path.
   *
   * @param path - Dot-separated field path.
   * @returns Problem code list (empty when none).
   */
  function fieldErrors(path: string): readonly string[] {
    return controller.problems.byPath.get(path) ?? [];
  }

  /**
   * Count unlocked flight points for one map group against the full faction catalog.
   *
   * @param mapId - Map identifier of the group.
   * @param fallbackCount - Fallback node count when the full map group is absent.
   * @returns Unlocked and total node counts.
   */
  function unlockedSummary(
    mapId: number,
    fallbackCount: number,
  ): { readonly unlocked: number; readonly total: number } {
    const nodes = totalByMap.get(mapId);
    if (!nodes) {
      return { unlocked: fallbackCount, total: fallbackCount };
    }
    const unlocked = nodes.filter((node) => !values.lockedTaxiNodeIds.has(node.id)).length;
    return { unlocked, total: nodes.length };
  }

  /**
   * Count how many times each flight-point name appears within a continent group so duplicate names get a quiet `#id`
   * disambiguator.
   *
   * @param nodes - Taxi nodes inside one map group.
   * @returns Map from display name to occurrence count.
   */
  function nameCounts(nodes: readonly { readonly name: string }[]): ReadonlyMap<string, number> {
    const counts = new Map<string, number>();
    for (const node of nodes) {
      counts.set(node.name, (counts.get(node.name) ?? 0) + 1);
    }
    return counts;
  }

  /**
   * Handle a faction change: clear locked flight points and innkeeper choice, then reload the faction catalog.
   *
   * @param faction - Newly selected faction.
   */
  function handleFactionChange(faction: Faction): void {
    if (faction === values.faction) {
      return;
    }
    onChange({
      ...values,
      faction,
      lockedTaxiNodeIds: new Set<number>(),
      hearthstone: { ...values.hearthstone, npcId: null },
    });
    void controller.loadCatalog(faction);
  }

  /**
   * Parse a numeric input field value into a number (producing `NaN` for empty or non-numeric input so validation
   * disables Save).
   *
   * @param raw - Input element value string.
   * @returns Parsed number or `NaN`.
   */
  function parseNumberInput(raw: string): number {
    if (raw.trim().length === 0) {
      return Number.NaN;
    }
    return Number(raw);
  }

  /**
   * Toggle one flight point switch (`checked = true` unlocks the node; `checked = false` locks it).
   *
   * @param nodeId - Taxi node id.
   * @param unlocked - Desired unlocked state.
   */
  function setTaxiNodeUnlocked(nodeId: number, unlocked: boolean): void {
    const next = new Set(values.lockedTaxiNodeIds);
    if (unlocked) {
      next.delete(nodeId);
    } else {
      next.add(nodeId);
    }
    onChange({ ...values, lockedTaxiNodeIds: next });
  }

  /**
   * Unlock or lock every flight point in a map group at once.
   *
   * @param nodeIds - Taxi node ids belonging to the map group.
   * @param unlocked - `true` for "All on", `false` for "All off".
   */
  function setGroupUnlocked(nodeIds: readonly number[], unlocked: boolean): void {
    const next = new Set(values.lockedTaxiNodeIds);
    for (const id of nodeIds) {
      if (unlocked) {
        next.delete(id);
      } else {
        next.add(id);
      }
    }
    onChange({ ...values, lockedTaxiNodeIds: next });
  }

  /**
   * Handle form submission without native page reload.
   *
   * @param event - Form submit event.
   */
  function handleSubmit(event: SubmitEvent): void {
    event.preventDefault();
    if (!saveDisabled) {
      onSave();
    }
  }
</script>

<form class="flex min-h-0 flex-1 flex-col overflow-hidden text-xs" onsubmit={handleSubmit}>
  <div class="flex shrink-0 items-center gap-1 border-b border-border px-5" role="tablist">
    <button
      type="button"
      role="tab"
      data-testid="profile-tab-identity"
      aria-selected={activeTab === "identity"}
      class="tab relative px-2.5 py-2 text-[12.5px] font-medium transition-colors outline-none focus-visible:ring-2 focus-visible:ring-ring {activeTab ===
      'identity'
        ? 'font-semibold text-foreground after:absolute after:right-2 after:bottom-[-1px] after:left-2 after:h-0.5 after:bg-primary'
        : 'text-muted-foreground hover:text-foreground'}"
      onclick={() => {
        activeTab = "identity";
      }}
    >
      {tr("route.profile.tab.identity")}
    </button>
    <button
      type="button"
      role="tab"
      data-testid="profile-tab-flights"
      aria-selected={activeTab === "flights"}
      class="tab relative px-2.5 py-2 text-[12.5px] font-medium transition-colors outline-none focus-visible:ring-2 focus-visible:ring-ring {activeTab ===
      'flights'
        ? 'font-semibold text-foreground after:absolute after:right-2 after:bottom-[-1px] after:left-2 after:h-0.5 after:bg-primary'
        : 'text-muted-foreground hover:text-foreground'}"
      onclick={() => {
        activeTab = "flights";
      }}
    >
      {tr("route.profile.tab.flights")}
    </button>
    <button
      type="button"
      role="tab"
      data-testid="profile-tab-hearthstone"
      aria-selected={activeTab === "hearthstone"}
      class="tab relative px-2.5 py-2 text-[12.5px] font-medium transition-colors outline-none focus-visible:ring-2 focus-visible:ring-ring {activeTab ===
      'hearthstone'
        ? 'font-semibold text-foreground after:absolute after:right-2 after:bottom-[-1px] after:left-2 after:h-0.5 after:bg-primary'
        : 'text-muted-foreground hover:text-foreground'}"
      onclick={() => {
        activeTab = "hearthstone";
      }}
    >
      {tr("route.profile.tab.hearthstone")}
    </button>
  </div>

  <div class="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto px-5 py-3.5">
    {#if controller.problems.formLevel.length > 0}
      <ul
        class="flex flex-col gap-1 rounded-md border border-destructive/50 bg-destructive/10 p-2 text-destructive"
        role="alert"
        data-profile-form-errors="true"
      >
        {#each controller.problems.formLevel as code, index (index)}
          <li>{problemText(code)}</li>
        {/each}
      </ul>
    {/if}

    <!-- Tab 1: Identity & Movement -->
    <div role="tabpanel" class="flex flex-col gap-3" hidden={activeTab !== "identity"}>
      <div class="flex flex-col gap-1" data-profile-field="name">
        <label class="font-medium text-foreground" for="profile-name">{tr("route.profile.name")}</label>
        <Input
          id="profile-name"
          name="profile-name"
          type="text"
          maxlength={PROFILE_NAME_MAX}
          value={values.name}
          oninput={(event) => onChange({ ...values, name: event.currentTarget.value })}
        />
        {#each fieldErrors("name") as code, index (index)}
          <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
        {/each}
      </div>

      <div class="flex flex-col gap-1" data-profile-field="faction">
        <span class="font-medium text-foreground">{tr("route.profile.faction")}</span>
        <SegmentedControl
          options={factionOptions}
          value={values.faction}
          onValueChange={handleFactionChange}
          ariaLabel={tr("route.profile.faction")}
          fullWidth
          size="md"
        />
        {#each fieldErrors("faction") as code, index (index)}
          <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
        {/each}
      </div>

      <div class="grid grid-cols-[120px_1fr] gap-3">
        <div class="flex flex-col gap-1" data-profile-field="level">
          <label class="font-medium text-foreground" for="profile-level">{tr("route.profile.level")}</label>
          <Input
            id="profile-level"
            name="profile-level"
            type="number"
            class="tabular"
            min={PROFILE_LEVEL_MIN}
            max={PROFILE_LEVEL_MAX}
            step={1}
            value={Number.isFinite(values.level) ? String(values.level) : ""}
            oninput={(event) => onChange({ ...values, level: parseNumberInput(event.currentTarget.value) })}
          />
          {#each fieldErrors("level") as code, index (index)}
            <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
          {/each}
        </div>

        <div class="flex flex-col gap-1" data-profile-field="movementMode">
          <span class="font-medium text-foreground">{tr("route.profile.movement")}</span>
          <SegmentedControl
            options={movementOptions}
            value={values.movementMode}
            onValueChange={(mode) => onChange(withMovementMode(values, mode))}
            ariaLabel={tr("route.profile.movement")}
            fullWidth
            size="md"
          />
          {#each fieldErrors("movementMode") as code, index (index)}
            <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
          {/each}
        </div>
      </div>

      {#if values.movementMode === "walk"}
        <div class="flex flex-col gap-1" data-profile-field="speedBonusPct">
          <label class="font-medium text-foreground" for="profile-speed-bonus">{tr("route.profile.speedBonus")}</label>
          <Input
            id="profile-speed-bonus"
            name="profile-speed-bonus"
            type="number"
            class="tabular w-[120px]"
            min={PROFILE_SPEED_BONUS_MIN}
            max={PROFILE_SPEED_BONUS_MAX}
            step={1}
            value={Number.isFinite(values.speedBonusPct) ? String(values.speedBonusPct) : ""}
            oninput={(event) => onChange({ ...values, speedBonusPct: parseNumberInput(event.currentTarget.value) })}
          />
          {#each fieldErrors("speedBonusPct") as code, index (index)}
            <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
          {/each}
        </div>
      {/if}

      <Separator />

      <div class="flex flex-col gap-1" data-profile-field="isDefault">
        <label class="flex items-center justify-between gap-3">
          <span>
            <span class="block font-medium text-foreground">{tr("route.profile.isDefaultSwitch")}</span>
            <span class="block text-[11px] text-muted-foreground">{tr("route.profile.isDefaultDesc")}</span>
          </span>
          <Switch
            aria-label={tr("route.profile.isDefaultSwitch")}
            checked={values.isDefault}
            onCheckedChange={(isDefault) => onChange({ ...values, isDefault })}
          />
        </label>
        {#each fieldErrors("isDefault") as code, index (index)}
          <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
        {/each}
      </div>
    </div>

    <!-- Tab 2: Flight Points by Continent -->
    <section
      role="tabpanel"
      class="flex flex-col gap-2.5"
      data-profile-field="lockedTaxiNodeIds"
      hidden={activeTab !== "flights"}
    >
      {#if controller.catalogStatus === "missing"}
        <p class="text-[11.5px] text-muted-foreground" data-profile-flight-catalog-missing="true">
          {tr("route.profile.catalogMissing")}
        </p>
      {:else}
        <Input
          id="profile-taxi-filter"
          name="profile-taxi-filter"
          type="search"
          aria-label={tr("route.profile.filter")}
          placeholder={tr("route.profile.filterPlaceholder")}
          value={taxiFilter}
          oninput={(event) => {
            taxiFilter = event.currentTarget.value;
          }}
        />

        <div class="flex flex-col gap-2.5">
          {#each taxiGroups as group (group.mapId)}
            {@const summary = unlockedSummary(group.mapId, group.nodes.length)}
            {@const counts = nameCounts(group.nodes)}
            <div class="flex flex-col gap-1.5 rounded-md border border-border/70 bg-surface-inset p-2.5">
              <div class="flex items-center justify-between gap-2 border-b border-border/60 pb-1.5">
                <div class="flex items-baseline gap-2">
                  <span class="text-xs font-semibold text-foreground">{group.mapName}</span>
                  <span class="tabular text-[11px] text-muted-foreground">
                    {tr("route.profile.unlockedCount", { unlocked: summary.unlocked, total: summary.total })}
                  </span>
                </div>
                <div class="flex items-center gap-1">
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    class="h-6 px-1.5 text-[11px]"
                    onclick={() =>
                      setGroupUnlocked(
                        group.nodes.map((node) => node.id),
                        true,
                      )}
                  >
                    {tr("route.profile.allOn")}
                  </Button>
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    class="h-6 px-1.5 text-[11px]"
                    onclick={() =>
                      setGroupUnlocked(
                        group.nodes.map((node) => node.id),
                        false,
                      )}
                  >
                    {tr("route.profile.allOff")}
                  </Button>
                </div>
              </div>

              <div class="flex flex-col divide-y divide-border/35">
                {#each group.nodes as node (node.id)}
                  {@const nodeErrors = lockedProblems.byNodeId.get(node.id) ?? []}
                  {@const isDuplicate = (counts.get(node.name) ?? 0) > 1}
                  <div class="flex flex-col gap-0.5 py-1 first:pt-0 last:pb-0" data-taxi-node={node.id}>
                    <label class="flex items-center justify-between gap-3 text-[12px]">
                      <span class="min-w-0 text-foreground">
                        {node.name}
                        {#if isDuplicate}
                          <span class="tabular ml-1 font-mono text-[10.5px] text-muted-foreground">#{node.id}</span>
                        {/if}
                        {#if !node.onGrid}
                          <span class="ml-1 text-[10.5px] text-muted-foreground">({tr("route.profile.offGrid")})</span>
                        {/if}
                      </span>
                      <Switch
                        aria-label={isDuplicate ? `${node.name} #${String(node.id)}` : node.name}
                        checked={!values.lockedTaxiNodeIds.has(node.id)}
                        onCheckedChange={(checked) => setTaxiNodeUnlocked(node.id, checked)}
                      />
                    </label>
                    {#each nodeErrors as code, index (index)}
                      <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
                    {/each}
                  </div>
                {/each}
              </div>
            </div>
          {/each}
        </div>
      {/if}
      {#each lockedProblems.sectionLevel as code, index (index)}
        <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
      {/each}
    </section>

    <!-- Tab 3: Hearthstone & Safety Alerts -->
    <div role="tabpanel" class="flex flex-col gap-3" hidden={activeTab !== "hearthstone"}>
      <section class="flex flex-col gap-2" data-profile-field="hearthstone.npcId">
        <label class="flex items-center justify-between gap-3">
          <span>
            <span class="block font-medium text-foreground">{tr("route.profile.hearthstone")}</span>
            <span class="block text-[11px] text-muted-foreground">{tr("route.profile.hearthstoneDesc")}</span>
          </span>
          <Switch
            aria-label={tr("route.profile.hearthstone")}
            checked={values.hearthstone.enabled}
            onCheckedChange={(enabled) =>
              onChange({
                ...values,
                hearthstone: { ...values.hearthstone, enabled },
              })}
          />
        </label>
        {#each fieldErrors("hearthstone") as code, index (index)}
          <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
        {/each}
        {#each fieldErrors("hearthstone.enabled") as code, index (index)}
          <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
        {/each}

        {#if showInnSection}
          <div class="flex flex-col gap-2 rounded-md border border-border/70 bg-surface-inset p-2.5">
            <label class="text-[11.5px] font-medium text-foreground" for="profile-inn">
              {tr("route.profile.inn")}
            </label>
            {#if controller.catalogStatus === "missing"}
              <p class="text-[11px] text-muted-foreground" data-profile-inn-catalog-missing="true">
                {tr("route.profile.catalogMissing")}
              </p>
            {:else}
              <Input
                id="profile-inn-filter"
                name="profile-inn-filter"
                type="search"
                aria-label={tr("route.profile.innFilter")}
                placeholder={tr("route.profile.innFilter")}
                value={innFilter}
                oninput={(event) => {
                  innFilter = event.currentTarget.value;
                }}
              />
              <select
                id="profile-inn"
                name="profile-inn"
                class="h-8 rounded-md border border-input bg-background px-2 text-xs text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring"
                value={values.hearthstone.npcId === null ? "" : String(values.hearthstone.npcId)}
                onchange={(event) => {
                  const raw = event.currentTarget.value;
                  const npcId = raw === "" ? null : Number(raw);
                  onChange({
                    ...values,
                    hearthstone: { ...values.hearthstone, npcId },
                  });
                }}
              >
                <option value="">--</option>
                {#each filteredInnkeepers as inn (inn.npcId)}
                  <option value={String(inn.npcId)}>{formatInnkeeperLabel(inn, mapName)}</option>
                {/each}
              </select>
            {/if}
            {#each fieldErrors("hearthstone.npcId") as code, index (index)}
              <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
            {/each}
          </div>
        {:else}
          <p class="rounded-md bg-surface-inset px-2.5 py-2 text-[11.5px] text-muted-foreground">
            {tr("route.profile.hearthstoneOffNote")}
          </p>
        {/if}
      </section>

      <Separator />

      <div class="flex flex-col gap-1" data-profile-field="enemyHubWarnings">
        <label class="flex items-center justify-between gap-3">
          <span>
            <span class="block font-medium text-foreground">{tr("route.profile.enemyHubs")}</span>
            <span class="block text-[11px] text-muted-foreground">{tr("route.profile.enemyHubsDesc")}</span>
          </span>
          <Switch
            aria-label={tr("route.profile.enemyHubs")}
            checked={values.enemyHubWarnings}
            onCheckedChange={(enemyHubWarnings) => onChange({ ...values, enemyHubWarnings })}
          />
        </label>
        {#each fieldErrors("enemyHubWarnings") as code, index (index)}
          <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
        {/each}
      </div>
    </div>
  </div>

  <div class="flex shrink-0 items-center justify-between gap-2 border-t border-border bg-background/60 px-5 py-3">
    <span class="text-[11px] text-warn">
      {!values.name.trim() ? tr("route.profile.nameHint") : ""}
    </span>
    <div class="flex items-center gap-2">
      <Button type="button" variant="outline" size="sm" onclick={onCancel}>
        {tr("route.profile.cancel")}
      </Button>
      <Button type="submit" size="sm" disabled={saveDisabled}>
        {tr("route.profile.save")}
      </Button>
    </div>
  </div>
</form>
