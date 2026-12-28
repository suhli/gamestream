<script lang="ts">
  import { appStore } from '../../stores/app.svelte';
  import { X } from 'lucide-svelte';

  const toneClass = {
    info: 'border-sky-500/30 bg-[var(--card)] text-[var(--fg)]',
    success: 'border-emerald-500/40 bg-emerald-950/90 text-emerald-50 dark:bg-emerald-950',
    warn: 'border-amber-500/40 bg-amber-950/90 text-amber-50',
    error: 'border-rose-500/40 bg-rose-950/90 text-rose-50',
  };
</script>

<div class="pointer-events-none fixed right-4 bottom-18 z-50 flex w-full max-w-sm flex-col gap-2 md:bottom-4">
  {#each appStore.toasts as toast (toast.id)}
    <div
      class="pointer-events-auto flex items-start justify-between gap-2 rounded-lg border px-3.5 py-2.5 text-sm shadow-lg {toneClass[toast.kind]}"
    >
      <span class="leading-snug">{toast.message}</span>
      <button
        type="button"
        class="shrink-0 opacity-70 hover:opacity-100"
        onclick={() => appStore.dismissToast(toast.id)}
        aria-label="Close"
      >
        <X class="h-4 w-4" />
      </button>
    </div>
  {/each}
</div>
