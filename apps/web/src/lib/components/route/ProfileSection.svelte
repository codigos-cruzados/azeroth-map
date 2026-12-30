<script lang="ts">
  import Ellipsis from "@lucide/svelte/icons/ellipsis";
  import Pencil from "@lucide/svelte/icons/pencil";
  import { Button } from "$lib/components/ui/button/index.js";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import type { ProfileController } from "$lib/route/profile-controller.svelte";
  import { emptyForm, formFromProfile, type ProfileFormValues } from "$lib/route/profile-form";
  import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
  import type { UiMode } from "$lib/state/map-state.svelte";

  let {
    controller,
    selectedProfileId,
    noDefaultError = false,
    uiMode = "power",
    tr,
    mapName,
    onSelectProfile,
  }: {
    /** Profile controller (or plain-object fake in server-render tests). */
    controller: ProfileController;
    /** Currently selected profile id from the route store, or `null` for the server default. */
    selectedProfileId: number | null;
    /** `true` when the latest route request failed with `route.profile.none` (`no_default_profile`). */
    noDefaultError?: boolean;
    /** Active interface mode; Power appends bound hearthstone inn to the summary line. */
    uiMode?: UiMode;
    /** Route catalogue translation function. */
    tr: (key: RouteMessageKey, params?: Readonly<Record<string, string | number>>) => string;
    /** Resolver turning a map id into its localized display name. */
    mapName: (mapId: number) => string;
    /** Called when the user picks a profile in the selector. */
    onSelectProfile: (id: number | null) => void;
  } = $props();

  let editorOpen = $state(false);
  let editingId = $state<number | null>(null);
  let formValues = $state<ProfileFormValues>(emptyForm(false));
  let confirmingDelete = $state(false);

  const activeProfile = $derived(
    (selectedProfileId !== null
      ? controller.profiles.find((profile) => profile.id === selectedProfileId)
      : undefined) ??
      controller.profiles.find((profile) => profile.isDefault) ??
      null,
  );
  const showEmptyState = $derived(
    noDefaultError || (controller.listStatus === "ready" && controller.profiles.length === 0),
  );

  const summaryLine = $derived.by(() => {
    if (activeProfile === null) {
      return "";
    }
    const factionText = tr(activeProfile.faction === "alliance" ? "route.faction.alliance" : "route.faction.horde");
    const moveKey: RouteMessageKey =
      activeProfile.movementMode === "mount100"
        ? "route.profile.movement.mount100"
        : activeProfile.movementMode === "mount60"
          ? "route.profile.movement.mount60"
          : "route.profile.movement.walk";
    const parts = [`${factionText} Lv ${String(activeProfile.level)}`, tr(moveKey)];
    if (uiMode === "power" && activeProfile.hearthstone.enabled && activeProfile.hearthstone.npcId !== null) {
      const innName = controller.innkeeperName(activeProfile.hearthstone.npcId);
      if (innName) {
        parts.push(`HS: ${innName}`);
      }
    }
    return parts.join(" · ");
  });

  /**
   * Format a profile `<option>` label, omitting the redundant `(default)` suffix when the profile is already named
   * `Default` / `Predeterminado`.
   *
   * @param profile - Profile record from the controller.
   * @returns Clean display label for the selector option.
   */
  function profileOptionLabel(profile: { readonly name: string; readonly isDefault: boolean }): string {
    if (!profile.isDefault) {
      return profile.name;
    }
    const lower = profile.name.trim().toLowerCase();
    if (lower === "default" || lower === "predeterminado") {
      return profile.name;
    }
    return `${profile.name} ${tr("route.profile.default")}`;
  }

  /**
   * Open the editor dialog for creating a new profile. Defaults `isDefault` to `true` when no profile exists yet.
   */
  function openCreate(): void {
    const isFirst = controller.profiles.length === 0;
    const initial = emptyForm(isFirst);
    editingId = null;
    formValues = initial;
    confirmingDelete = false;
    controller.clearProblems();
    editorOpen = true;
    void controller.loadCatalog(initial.faction);
  }

  /**
   * Open the editor dialog for editing the currently active profile.
   */
  function openEdit(): void {
    if (activeProfile === null) {
      return;
    }
    const initial = formFromProfile(activeProfile);
    editingId = activeProfile.id;
    formValues = initial;
    confirmingDelete = false;
    controller.clearProblems();
    editorOpen = true;
    void controller.loadCatalog(initial.faction);
  }

  /**
   * Submit the current form values and close the dialog when the save succeeds.
   */
  async function handleSave(): Promise<void> {
    const saved = await controller.save(formValues, editingId);
    if (saved !== null) {
      editorOpen = false;
    }
  }

  /**
   * Delete the currently active profile after confirmation.
   */
  async function handleConfirmDelete(): Promise<void> {
    if (activeProfile === null) {
      return;
    }
    const deleted = await controller.remove(activeProfile.id);
    if (deleted) {
      confirmingDelete = false;
    }
  }

  /**
   * Handle a `<select>` change, updating the route store selection and warming that faction's catalog.
   *
   * @param rawValue - Option value string (profile id).
   */
  function handleSelectChange(rawValue: string): void {
    confirmingDelete = false;
    const parsed = Number(rawValue);
    if (!Number.isInteger(parsed)) {
      onSelectProfile(null);
      return;
    }
    onSelectProfile(parsed);
    const chosen = controller.profiles.find((profile) => profile.id === parsed);
    if (chosen !== undefined) {
      void controller.ensureCatalog(chosen.faction);
    }
  }
</script>

<section
  class="flex flex-col gap-1.5 rounded-md border border-border/70 bg-surface-inset px-2 py-1.5"
  data-profile-section="true"
>
  {#if showEmptyState}
    <div class="flex items-center justify-between gap-2 text-xs" data-profile-empty="true">
      <p class="text-muted-foreground">{tr("route.profile.none")}</p>
      <Button type="button" size="sm" data-testid="profile-create-btn" onclick={openCreate}>
        {tr("route.profile.create")}
      </Button>
    </div>
  {:else}
    <div class="flex items-center gap-1.5">
      {#if activeProfile !== null}
        <span
          class="size-2 shrink-0 rounded-full {activeProfile.faction === 'horde'
            ? 'bg-faction-horde'
            : 'bg-faction-alliance'}"
          aria-hidden="true"
        ></span>
      {/if}
      <label class="sr-only" for="route-profile-select">{tr("route.profile.select")}</label>
      <select
        id="route-profile-select"
        name="route-profile"
        data-testid="profile-select"
        aria-label={tr("route.profile.select")}
        class="h-7 min-w-0 flex-1 rounded-sm border border-transparent bg-transparent px-1.5 text-[12.5px] font-semibold text-foreground outline-none hover:border-border hover:bg-secondary focus-visible:ring-2 focus-visible:ring-ring"
        value={activeProfile === null ? "" : String(activeProfile.id)}
        onchange={(event) => handleSelectChange(event.currentTarget.value)}
      >
        {#each controller.profiles as profile (profile.id)}
          <option class="bg-card text-foreground" value={String(profile.id)}>
            {profileOptionLabel(profile)}
          </option>
        {/each}
      </select>

      <Button
        type="button"
        variant="ghost"
        size="icon-sm"
        class="size-7"
        data-testid="profile-edit-btn"
        aria-label={tr("route.profile.edit")}
        title={tr("route.profile.edit")}
        disabled={activeProfile === null}
        onclick={openEdit}
      >
        <Pencil class="size-3.5" aria-hidden="true" />
      </Button>

      <DropdownMenu.Root>
        <DropdownMenu.Trigger>
          {#snippet child({ props })}
            <Button
              {...props}
              type="button"
              variant="ghost"
              size="icon-sm"
              class="size-7"
              aria-label={tr("route.panel.moreProfileActions")}
              title={tr("route.panel.moreProfileActions")}
            >
              <Ellipsis class="size-3.5" aria-hidden="true" />
            </Button>
          {/snippet}
        </DropdownMenu.Trigger>
        <DropdownMenu.Content align="end">
          <DropdownMenu.Item data-testid="profile-create-btn" onSelect={openCreate}>
            {tr("route.profile.create")}
          </DropdownMenu.Item>
          <DropdownMenu.Item
            data-testid="profile-delete-btn"
            class="text-destructive"
            disabled={activeProfile === null || controller.saving}
            onSelect={() => {
              confirmingDelete = true;
            }}
          >
            {tr("route.profile.delete")}
          </DropdownMenu.Item>
        </DropdownMenu.Content>
      </DropdownMenu.Root>
    </div>

    {#if summaryLine}
      <p class="truncate pl-3.5 text-[11px] text-muted-foreground">{summaryLine}</p>
    {/if}

    {#if confirmingDelete && activeProfile !== null}
      <div
        class="mt-1 flex flex-col gap-2 rounded-md border border-destructive/50 bg-destructive/10 p-2 text-xs"
        role="alertdialog"
        aria-label={tr("route.profile.delete")}
      >
        <p class="text-foreground">{tr("route.profile.deleteConfirm", { name: activeProfile.name })}</p>
        <div class="flex items-center gap-1.5">
          <Button
            type="button"
            variant="destructive"
            size="sm"
            disabled={controller.saving}
            onclick={handleConfirmDelete}
          >
            {tr("route.profile.delete")}
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onclick={() => {
              confirmingDelete = false;
            }}
          >
            {tr("route.profile.cancel")}
          </Button>
        </div>
      </div>
    {/if}
  {/if}

  {#if editorOpen}
    {#await import("./ProfileEditor.svelte") then { default: ProfileEditor }}
      <ProfileEditor
        open={editorOpen}
        {editingId}
        values={formValues}
        {controller}
        {tr}
        {mapName}
        onChange={(next) => {
          formValues = next;
        }}
        onSave={handleSave}
        onCancel={() => {
          editorOpen = false;
        }}
      />
    {/await}
  {/if}
</section>
