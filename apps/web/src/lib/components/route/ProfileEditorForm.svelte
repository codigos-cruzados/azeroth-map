<script lang="ts">
  import type { Faction, MovementMode } from "@wowmap/api-client";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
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

  let taxiFilter = $state("");
  let innFilter = $state("");

  const validationProblems = $derived(clientProblems(values));
  const saveDisabled = $derived(controller.saving || validationProblems.length > 0);
  const taxiGroups = $derived(
    controller.catalog !== null ? groupTaxiNodes(controller.catalog.taxiNodes, taxiFilter, mapName) : [],
  );
  const filteredInnkeepers = $derived(
    controller.catalog !== null ? filterInnkeepers(controller.catalog.innkeepers, innFilter, mapName) : [],
  );
  const lockedProblems = $derived(lockedTaxiNodeProblems(controller.problems.byPath, controller.sentLockedTaxiNodeIds));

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
   * Handle a faction radio change: clear locked flight points and innkeeper choice, then reload the faction catalog.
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
  <div class="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto px-6 pr-5 pb-3">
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

    <div class="flex flex-col gap-1" data-profile-field="name">
      <label class="font-medium text-foreground" for="profile-name">{tr("route.profile.name")}</label>
      <Input
        id="profile-name"
        type="text"
        maxlength={PROFILE_NAME_MAX}
        value={values.name}
        oninput={(event) => onChange({ ...values, name: event.currentTarget.value })}
      />
      {#each fieldErrors("name") as code, index (index)}
        <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
      {/each}
    </div>

    <fieldset class="flex flex-col gap-1" data-profile-field="faction">
      <legend class="font-medium text-foreground">{tr("route.profile.faction")}</legend>
      <div class="flex items-center gap-4 pt-0.5">
        <label class="inline-flex items-center gap-1.5">
          <input
            type="radio"
            name="profile-faction"
            value="alliance"
            checked={values.faction === "alliance"}
            onchange={() => handleFactionChange("alliance")}
          />
          <span>{tr("route.faction.alliance")}</span>
        </label>
        <label class="inline-flex items-center gap-1.5">
          <input
            type="radio"
            name="profile-faction"
            value="horde"
            checked={values.faction === "horde"}
            onchange={() => handleFactionChange("horde")}
          />
          <span>{tr("route.faction.horde")}</span>
        </label>
      </div>
      {#each fieldErrors("faction") as code, index (index)}
        <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
      {/each}
    </fieldset>

    <div class="grid grid-cols-2 gap-3">
      <div class="flex flex-col gap-1" data-profile-field="level">
        <label class="font-medium text-foreground" for="profile-level">{tr("route.profile.level")}</label>
        <Input
          id="profile-level"
          type="number"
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
        <label class="font-medium text-foreground" for="profile-movement">{tr("route.profile.movement")}</label>
        <select
          id="profile-movement"
          class="h-8 rounded-md border border-input bg-background px-2 text-xs text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring"
          value={values.movementMode}
          onchange={(event) => onChange(withMovementMode(values, event.currentTarget.value as MovementMode))}
        >
          <option value="walk">{tr("route.profile.movement.walk")}</option>
          <option value="mount60">{tr("route.profile.movement.mount60")}</option>
          <option value="mount100">{tr("route.profile.movement.mount100")}</option>
        </select>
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
          type="number"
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

    <section class="flex flex-col gap-2" data-profile-field="lockedTaxiNodeIds">
      <span class="font-medium text-foreground">{tr("route.profile.flightPoints")}</span>
      {#if controller.catalogStatus === "missing"}
        <p class="text-[11px] text-muted-foreground" data-profile-flight-catalog-missing="true">
          {tr("route.profile.catalogMissing")}
        </p>
      {:else}
        <Input
          type="search"
          aria-label={tr("route.profile.filter")}
          placeholder={tr("route.profile.filter")}
          value={taxiFilter}
          oninput={(event) => {
            taxiFilter = event.currentTarget.value;
          }}
        />
        <div class="flex max-h-44 flex-col gap-2 overflow-y-auto rounded-md border border-border p-2">
          {#each taxiGroups as group (group.mapId)}
            <div class="flex flex-col gap-1">
              <div class="flex items-center justify-between gap-2 border-b border-border/60 pb-1">
                <span class="text-[11px] font-semibold text-muted-foreground">{group.mapName}</span>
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
              {#each group.nodes as node (node.id)}
                {@const nodeErrors = lockedProblems.byNodeId.get(node.id) ?? []}
                <div class="flex flex-col gap-0.5" data-taxi-node={node.id}>
                  <label class="flex items-center justify-between gap-2 py-0.5">
                    <span class="truncate text-foreground">
                      {node.name}
                      {#if !node.onGrid}
                        <span class="ml-1 text-[10px] text-muted-foreground">({tr("route.profile.offGrid")})</span>
                      {/if}
                    </span>
                    <Switch
                      aria-label={node.name}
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
          {/each}
        </div>
      {/if}
      {#each lockedProblems.sectionLevel as code, index (index)}
        <p class="text-[11px] text-destructive" role="alert">{problemText(code)}</p>
      {/each}
    </section>

    <section class="flex flex-col gap-2" data-profile-field="hearthstone.npcId">
      <label class="flex items-center justify-between gap-2">
        <span class="font-medium text-foreground">{tr("route.profile.hearthstone")}</span>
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

      <div class="flex flex-col gap-1">
        <label class="text-[11px] text-muted-foreground" for="profile-inn">{tr("route.profile.inn")}</label>
        {#if controller.catalogStatus === "missing"}
          <p class="text-[11px] text-muted-foreground" data-profile-inn-catalog-missing="true">
            {tr("route.profile.catalogMissing")}
          </p>
        {:else}
          <Input
            type="search"
            aria-label={tr("route.profile.filter")}
            placeholder={tr("route.profile.filter")}
            value={innFilter}
            oninput={(event) => {
              innFilter = event.currentTarget.value;
            }}
          />
          <select
            id="profile-inn"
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
    </section>

    <div class="flex flex-col gap-1" data-profile-field="enemyHubWarnings">
      <label class="flex items-center justify-between gap-2">
        <span class="text-foreground">{tr("route.profile.enemyHubs")}</span>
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

    <div class="flex flex-col gap-1" data-profile-field="isDefault">
      <label class="flex items-center justify-between gap-2">
        <span class="text-foreground">{tr("route.profile.isDefaultSwitch")}</span>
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

  <div class="flex shrink-0 flex-col-reverse gap-2 border-t border-border bg-card px-6 py-3 sm:flex-row sm:justify-end">
    <Button type="button" variant="outline" size="sm" onclick={onCancel}>
      {tr("route.profile.cancel")}
    </Button>
    <Button type="submit" size="sm" disabled={saveDisabled}>
      {tr("route.profile.save")}
    </Button>
  </div>
</form>
