<script lang="ts">
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import type { ProfileController } from "$lib/route/profile-controller.svelte";
  import type { ProfileFormValues } from "$lib/route/profile-form";
  import type { RouteMessageKey } from "$lib/route/route-i18n.svelte";
  import ProfileEditorForm from "./ProfileEditorForm.svelte";

  let {
    open,
    editingId,
    values,
    controller,
    tr,
    mapName,
    onChange,
    onSave,
    onCancel,
  }: {
    /** Whether the editor dialog is open. */
    open: boolean;
    /** Profile id being edited, or `null` when creating a new profile. */
    editingId: number | null;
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
    /** Called when the user cancels or closes the dialog. */
    onCancel: () => void;
  } = $props();
</script>

<Dialog.Root
  {open}
  onOpenChange={(nextOpen) => {
    if (!nextOpen) {
      onCancel();
    }
  }}
>
  <Dialog.Content class="flex max-h-[85vh] max-w-lg flex-col gap-0 overflow-hidden p-0">
    <Dialog.Header class="shrink-0 px-6 pt-6 pb-3">
      <Dialog.Title>
        {editingId === null ? tr("route.profile.create") : tr("route.profile.edit")}
      </Dialog.Title>
    </Dialog.Header>

    <ProfileEditorForm {values} {controller} {tr} {mapName} {onChange} {onSave} {onCancel} />
  </Dialog.Content>
</Dialog.Root>
