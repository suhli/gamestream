<script lang="ts">
  import type { Snippet } from 'svelte';

  let {
    title = '',
    subtitle = '',
    className = '',
    bodyClass = 'p-4',
    actions,
    children,
  }: {
    title?: string;
    subtitle?: string;
    className?: string;
    bodyClass?: string;
    actions?: Snippet;
    children: Snippet;
  } = $props();
</script>

<section
  class="rounded-xl border border-[var(--border)] bg-[var(--card)] shadow-xs transition-colors {className}"
>
  {#if title || actions}
    <header class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--border)] px-4 py-3">
      <div class="min-w-0">
        {#if title}
          <h2 class="truncate text-sm font-semibold tracking-tight text-[var(--fg)]">{title}</h2>
        {/if}
        {#if subtitle}
          <p class="mt-0.5 text-xs text-[var(--fg-muted)]">{subtitle}</p>
        {/if}
      </div>
      {#if actions}
        <div class="flex items-center gap-2">
          {@render actions()}
        </div>
      {/if}
    </header>
  {/if}
  <div class={bodyClass}>
    {@render children()}
  </div>
</section>
