<script lang="ts">
  import Button from './Button.svelte';
  import { appStore } from '../../stores/app.svelte';

  let {
    open = false,
    title = '',
    description = '',
    confirmLabel = '',
    danger = true,
    loading = false,
    onconfirm,
    oncancel,
  }: {
    open: boolean;
    title: string;
    description: string;
    confirmLabel?: string;
    danger?: boolean;
    loading?: boolean;
    onconfirm: () => void;
    oncancel: () => void;
  } = $props();
</script>

{#if open}
  <div
    class="fixed inset-0 z-50 flex items-center justify-center bg-black/55 p-4 backdrop-blur-xs"
    role="dialog"
    aria-modal="true"
  >
    <div class="w-full max-w-md rounded-xl border border-[var(--border)] bg-[var(--card)] p-5 shadow-xl">
      <h3 class="text-base font-semibold text-[var(--fg)]">{title}</h3>
      <p class="mt-2 text-sm leading-relaxed text-[var(--fg-muted)]">{description}</p>
      <div class="mt-5 flex justify-end gap-2">
        <Button variant="outline" disabled={loading} onclick={oncancel}>
          {appStore.t.common.cancel}
        </Button>
        <Button variant={danger ? 'danger' : 'primary'} {loading} onclick={onconfirm}>
          {confirmLabel || appStore.t.common.confirm}
        </Button>
      </div>
    </div>
  </div>
{/if}
