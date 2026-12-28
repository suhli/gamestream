<script lang="ts">
  import type { Snippet } from 'svelte';

  export type BadgeTone = 'neutral' | 'success' | 'warn' | 'danger' | 'info';

  let {
    tone = 'neutral',
    dot = false,
    title = '',
    children,
  }: {
    tone?: BadgeTone;
    dot?: boolean;
    title?: string;
    children: Snippet;
  } = $props();

  const styles: Record<BadgeTone, string> = {
    neutral: 'bg-slate-500/12 text-slate-600 dark:text-slate-300 border-slate-500/20',
    success: 'bg-emerald-500/12 text-emerald-700 dark:text-emerald-300 border-emerald-500/25',
    warn: 'bg-amber-500/12 text-amber-700 dark:text-amber-300 border-amber-500/25',
    danger: 'bg-rose-500/12 text-rose-700 dark:text-rose-300 border-rose-500/25',
    info: 'bg-sky-500/12 text-sky-700 dark:text-sky-300 border-sky-500/25',
  };

  const dotColors: Record<BadgeTone, string> = {
    neutral: 'bg-slate-400',
    success: 'bg-emerald-500',
    warn: 'bg-amber-500',
    danger: 'bg-rose-500',
    info: 'bg-sky-500',
  };
</script>

<span
  {title}
  class="inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-xs font-medium whitespace-nowrap {styles[tone]}"
>
  {#if dot}
    <span class="h-1.5 w-1.5 rounded-full {dotColors[tone]}"></span>
  {/if}
  {@render children()}
</span>
