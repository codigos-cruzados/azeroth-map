<script lang="ts">
  import { Toaster as Sonner, type ToasterProps } from "svelte-sonner";

  let { ...restProps }: ToasterProps = $props();
</script>

<!-- Toasts animate transform and opacity only (spec U20). Reduced motion is handled by app.css. -->
<Sonner
  theme="dark"
  position="top-right"
  offset={{ top: 56, right: 12 }}
  richColors
  class="toaster group"
  toastOptions={{
    classes: {
      toast: "group toast bg-popover text-popover-foreground border-border shadow-panel rounded-lg animate-toast-in",
      description: "text-muted-foreground",
    },
  }}
  {...restProps}
/>
