<script lang="ts">
  import type { Component } from 'svelte';
  import { onMount } from 'svelte';
  import { appStore, type PageId } from './lib/stores/app.svelte';
  import AuthGate from './lib/components/AuthGate.svelte';
  import AppShell from './lib/components/AppShell.svelte';
  import ToastHost from './lib/components/ui/ToastHost.svelte';
  import Skeleton from './lib/components/ui/Skeleton.svelte';

  // Page-level code splitting & lazy loading so initial bundle stays compact
  const pageLoaders: Record<PageId, () => Promise<{ default: Component }>> = {
    overview: () => import('./pages/OverviewPage.svelte'),
    clients: () => import('./pages/ClientsPage.svelte'),
    devices: () => import('./pages/DevicesPage.svelte'),
    hdmi: () => import('./pages/HdmiPreviewPage.svelte'),
    metrics: () => import('./pages/MetricsPage.svelte'),
    network: () => import('./pages/NetworkPage.svelte'),
    logs: () => import('./pages/LogsPage.svelte'),
    system: () => import('./pages/SystemPage.svelte'),
  };

  let ActivePage = $state<Component | null>(null);
  let activePageId = $state<PageId | null>(null);
  let pageLoading = $state(false);
  let pageError = $state<string | null>(null);

  onMount(() => {
    void appStore.initAuth();
  });

  $effect(() => {
    const current = appStore.page;
    const isAuthed = Boolean(appStore.auth?.authenticated);
    if (!isAuthed) return;

    let cancelled = false;
    pageLoading = true;
    pageError = null;
    pageLoaders[current]()
      .then((mod) => {
        if (!cancelled) {
          ActivePage = mod.default;
          activePageId = current;
          pageLoading = false;
        }
      })
      .catch((err) => {
        if (!cancelled) {
          pageError = String(err);
          pageLoading = false;
        }
      });

    return () => {
      cancelled = true;
    };
  });
</script>

{#if appStore.authLoading}
  <div class="flex min-h-screen items-center justify-center bg-[var(--bg)] p-6">
    <div class="w-full max-w-sm space-y-3">
      <Skeleton className="h-8 w-48 mx-auto" />
      <Skeleton className="h-32 w-full" />
    </div>
  </div>
{:else if !appStore.auth?.authenticated}
  <AuthGate />
{:else}
  <AppShell>
    {#if pageError}
      <div class="rounded-xl border border-rose-500/30 bg-rose-500/10 p-4 text-sm text-rose-500">
        {pageError}
      </div>
    {:else if pageLoading || !ActivePage}
      <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
        <Skeleton className="h-28" />
        <Skeleton className="h-28" />
        <Skeleton className="h-28" />
        <Skeleton className="h-28" />
      </div>
    {:else}
      {#key activePageId}
        <ActivePage />
      {/key}
    {/if}
  </AppShell>
{/if}

<ToastHost />
