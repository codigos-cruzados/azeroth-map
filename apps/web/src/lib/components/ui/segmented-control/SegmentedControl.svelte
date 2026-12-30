<script lang="ts" module>
  /** One mutually exclusive choice inside {@link SegmentedControl}. */
  export interface SegmentedOption<V extends string = string> {
    /** Stable option value emitted on selection. */
    readonly value: V;
    /** Visible localized label. */
    readonly label: string;
    /** Optional Tailwind colour utility for a small status/faction dot ahead of the label. */
    readonly dotClass?: string;
    /** Optional active styling override (for example the violet accent on Power mode). */
    readonly activeClass?: string;
    /** Optional `data-testid` for deterministic DOM targeting. */
    readonly testId?: string;
    /** Optional tooltip title. */
    readonly title?: string;
  }
</script>

<script lang="ts" generics="T extends string">
  import { cn } from "$lib/utils.js";

  let {
    options,
    value,
    onValueChange,
    ariaLabel,
    size = "sm",
    fullWidth = false,
    class: className,
    testId,
    title,
  }: {
    /** Ordered options rendered as mutually exclusive toggle buttons. */
    options: readonly SegmentedOption<T>[];
    /** Currently active option value. */
    value: T;
    /** Called when the person activates a different option. */
    onValueChange: (next: T) => void;
    /** Accessible group label read by screen readers. */
    ariaLabel: string;
    /** Control height preset (`"sm"` for HUD pills, `"md"` for form fields). */
    size?: "sm" | "md";
    /** Stretch options evenly across the container width. */
    fullWidth?: boolean;
    /** Extra container classes. */
    class?: string;
    /** Optional container `data-testid`. */
    testId?: string;
    /** Optional group tooltip title. */
    title?: string;
  } = $props();

  let buttonEls = $state<(HTMLButtonElement | undefined)[]>([]);

  /**
   * Handle horizontal arrow, Home, and End navigation across options.
   *
   * @param index - Zero-based index of the focused option.
   * @param event - Keyboard event from the option button.
   */
  function onKeyDown(index: number, event: KeyboardEvent): void {
    const count = options.length;
    if (count === 0) {
      return;
    }
    let nextIndex = -1;
    if (event.key === "ArrowRight") {
      nextIndex = (index + 1) % count;
    } else if (event.key === "ArrowLeft") {
      nextIndex = (index - 1 + count) % count;
    } else if (event.key === "Home") {
      nextIndex = 0;
    } else if (event.key === "End") {
      nextIndex = count - 1;
    }
    if (nextIndex < 0) {
      return;
    }
    const target = options[nextIndex];
    if (!target) {
      return;
    }
    event.preventDefault();
    if (target.value !== value) {
      onValueChange(target.value);
    }
    buttonEls[nextIndex]?.focus();
  }
</script>

<div
  role="group"
  aria-label={ariaLabel}
  data-testid={testId}
  {title}
  class={cn(
    "ui-seg items-center gap-0.5 rounded-md border border-border bg-background p-0.5",
    fullWidth ? "grid w-full" : "inline-flex",
    className,
  )}
  style={fullWidth ? `grid-template-columns: repeat(${String(options.length)}, minmax(0, 1fr))` : undefined}
>
  {#each options as option, index (option.value)}
    {@const isActive = value === option.value}
    <button
      bind:this={buttonEls[index]}
      type="button"
      data-testid={option.testId}
      aria-pressed={isActive}
      title={option.title}
      class={cn(
        "ui-seg-item inline-flex items-center justify-center gap-1.5 rounded-sm font-medium whitespace-nowrap transition-[background-color,color,border-color] duration-[var(--motion-duration-fast)] outline-none focus-visible:ring-2 focus-visible:ring-ring",
        size === "sm" ? "h-6 px-2.5 text-[11.5px]" : "h-8 px-3 text-xs",
        isActive
          ? (option.activeClass ?? "bg-accent font-semibold text-foreground")
          : "bg-transparent text-muted-foreground hover:text-foreground",
      )}
      onclick={() => {
        if (option.value !== value) {
          onValueChange(option.value);
        }
      }}
      onkeydown={(event) => onKeyDown(index, event)}
    >
      {#if option.dotClass}
        <span class={cn("size-2 shrink-0 rounded-full", option.dotClass)} aria-hidden="true"></span>
      {/if}
      <span>{option.label}</span>
    </button>
  {/each}
</div>
