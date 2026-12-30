<script lang="ts">
  import Languages from "@lucide/svelte/icons/languages";
  import { Button } from "$lib/components/ui/button/index.js";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import { i18n, setLocale, t, type Locale, type MessageKey } from "$lib/i18n/i18n.svelte";

  const options: { locale: Locale; labelKey: MessageKey }[] = [
    { locale: "es", labelKey: "language.es" },
    { locale: "en", labelKey: "language.en" },
  ];
</script>

<DropdownMenu.Root>
  <DropdownMenu.Trigger>
    {#snippet child({ props })}
      <Button
        {...props}
        variant="ghost"
        size="sm"
        data-testid="lang-switch-btn"
        class="h-7 px-2"
        aria-label={t("language.label")}
        title={t("language.label")}
      >
        <Languages class="size-3.5" aria-hidden="true" />
        <span lang={i18n.locale} class="text-xs font-medium">{i18n.locale.toUpperCase()}</span>
      </Button>
    {/snippet}
  </DropdownMenu.Trigger>
  <DropdownMenu.Content align="end">
    {#each options as option (option.locale)}
      <DropdownMenu.Item
        lang={option.locale}
        aria-current={i18n.locale === option.locale ? "true" : undefined}
        onSelect={() => setLocale(option.locale)}
      >
        {t(option.labelKey)}
      </DropdownMenu.Item>
    {/each}
  </DropdownMenu.Content>
</DropdownMenu.Root>
