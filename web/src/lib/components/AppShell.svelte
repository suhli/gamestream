<script lang="ts">
  import type { Snippet } from 'svelte';
  import { appStore, type PageId } from '../stores/app.svelte';
  import Badge from './ui/Badge.svelte';
  import {
    LayoutDashboard,
    Gamepad2,
    Cpu,
    MonitorPlay,
    Activity,
    Network,
    ScrollText,
    Settings,
    PanelLeftClose,
    PanelLeftOpen,
    Sun,
    Moon,
    Monitor,
    Globe,
    LogOut,
    Menu,
    X,
    WifiOff,
  } from 'lucide-svelte';

  let { children }: { children: Snippet } = $props();

  const navItems: Array<{ id: PageId; icon: typeof LayoutDashboard }> = [
    { id: 'overview', icon: LayoutDashboard },
    { id: 'clients', icon: Gamepad2 },
    { id: 'devices', icon: Cpu },
    { id: 'hdmi', icon: MonitorPlay },
    { id: 'metrics', icon: Activity },
    { id: 'network', icon: Network },
    { id: 'logs', icon: ScrollText },
    { id: 'system', icon: Settings },
  ];

  const mobileQuickItems: PageId[] = ['overview', 'clients', 'hdmi', 'metrics', 'system'];

  const hasPendingPin = $derived(Boolean(appStore.liveState?.pending_pin_request));
  const isStreaming = $derived(appStore.liveState?.active_session?.phase === 'Streaming');

  function cycleTheme() {
    const order = ['light', 'dark', 'system'] as const;
    appStore.setTheme(order[(order.indexOf(appStore.theme) + 1) % 3]);
  }
</script>

<div class="flex min-h-screen bg-[var(--bg)] text-[var(--fg)] md:h-screen md:overflow-hidden">
  <!-- Desktop collapsible sidebar -->
  <aside
    class="sticky top-0 hidden h-screen shrink-0 flex-col border-r border-[var(--border)] bg-[var(--card)] transition-[width] duration-200 md:flex {appStore.sidebarCollapsed
      ? 'w-[68px]'
      : 'w-[236px]'}"
  >
    <div class="flex h-14 items-center justify-between border-b border-[var(--border)] px-3.5">
      {#if !appStore.sidebarCollapsed}
        <div class="min-w-0">
          <div class="truncate text-sm font-bold tracking-tight">{appStore.t.appName}</div>
          <div class="truncate text-[11px] text-[var(--fg-muted)]">{appStore.t.appSub}</div>
        </div>
      {/if}
      <button
        type="button"
        class="flex h-8 w-8 shrink-0 cursor-pointer items-center justify-center rounded-lg text-[var(--fg-muted)] hover:bg-[var(--bg-subtle)] hover:text-[var(--fg)]"
        onclick={() => (appStore.sidebarCollapsed = !appStore.sidebarCollapsed)}
        title="Toggle sidebar"
      >
        {#if appStore.sidebarCollapsed}
          <PanelLeftOpen class="h-4 w-4" />
        {:else}
          <PanelLeftClose class="h-4 w-4" />
        {/if}
      </button>
    </div>

    <nav class="flex-1 space-y-1 overflow-y-auto p-2">
      {#each navItems as item (item.id)}
        <button
          type="button"
          onclick={() => appStore.navigate(item.id)}
          title={appStore.t.nav[item.id]}
          class="flex w-full cursor-pointer items-center gap-2.5 rounded-lg px-2.5 py-2 text-sm font-medium transition-colors {appStore.page === item.id
            ? 'bg-[var(--accent-soft)] text-[var(--accent)]'
            : 'text-[var(--fg-muted)] hover:bg-[var(--bg-subtle)] hover:text-[var(--fg)]'} {appStore.sidebarCollapsed
            ? 'justify-center'
            : ''}"
        >
          <item.icon class="h-4 w-4 shrink-0" />
          {#if !appStore.sidebarCollapsed}
            <span class="truncate">{appStore.t.nav[item.id]}</span>
            {#if item.id === 'clients' && hasPendingPin}
              <span class="ml-auto h-2 w-2 rounded-full bg-amber-500"></span>
            {/if}
          {/if}
        </button>
      {/each}
    </nav>

    <div class="border-t border-[var(--border)] p-2">
      <button
        type="button"
        onclick={() => appStore.logout()}
        title={appStore.t.common.logout}
        class="flex w-full cursor-pointer items-center gap-2.5 rounded-lg px-2.5 py-2 text-sm text-[var(--fg-muted)] hover:bg-rose-500/10 hover:text-rose-500 {appStore.sidebarCollapsed
          ? 'justify-center'
          : ''}"
      >
        <LogOut class="h-4 w-4 shrink-0" />
        {#if !appStore.sidebarCollapsed}
          <span class="truncate">{appStore.t.common.logout} ({appStore.auth?.username})</span>
        {/if}
      </button>
    </div>
  </aside>

  <!-- Main viewport -->
  <div class="flex min-w-0 flex-1 flex-col md:h-screen md:min-h-0 md:overflow-hidden">
    <!-- Top bar -->
    <header class="sticky top-0 z-30 flex h-14 items-center justify-between gap-2 border-b border-[var(--border)] bg-[var(--card)]/90 px-4 backdrop-blur-md">
      <div class="flex min-w-0 items-center gap-2">
        <button
          type="button"
          class="flex h-8 w-8 items-center justify-center rounded-lg text-[var(--fg-muted)] hover:bg-[var(--bg-subtle)] md:hidden"
          onclick={() => (appStore.mobileNavOpen = !appStore.mobileNavOpen)}
          aria-label="Menu"
        >
          {#if appStore.mobileNavOpen}
            <X class="h-5 w-5" />
          {:else}
            <Menu class="h-5 w-5" />
          {/if}
        </button>
        <span class="truncate text-sm font-semibold text-[var(--fg)]">
          {appStore.t.nav[appStore.page]}
        </span>
        {#if isStreaming}
          <Badge tone="info" dot>{appStore.t.common.streaming}</Badge>
        {:else if !appStore.backendOffline}
          <Badge tone="success" dot>{appStore.t.common.online}</Badge>
        {:else}
          <Badge tone="danger" dot>{appStore.t.common.offline}</Badge>
        {/if}
      </div>

      <div class="flex items-center gap-1.5">
        {#if hasPendingPin}
          <button
            type="button"
            onclick={() => appStore.navigate('clients')}
            class="cursor-pointer rounded-full bg-amber-500/15 px-2.5 py-1 text-xs font-medium text-amber-600 hover:bg-amber-500/25 dark:text-amber-300"
          >
            PIN!
          </button>
        {/if}
        <button
          type="button"
          onclick={() => appStore.setLocale(appStore.locale === 'zh-CN' ? 'en' : 'zh-CN')}
          class="inline-flex h-8 cursor-pointer items-center gap-1 rounded-lg border border-[var(--border)] px-2 text-xs text-[var(--fg-muted)] hover:bg-[var(--bg-subtle)] hover:text-[var(--fg)]"
          title="Switch language"
        >
          <Globe class="h-3.5 w-3.5" />
          <span class="hidden sm:inline">{appStore.locale === 'zh-CN' ? 'EN' : '中文'}</span>
        </button>
        <button
          type="button"
          onclick={cycleTheme}
          class="inline-flex h-8 cursor-pointer items-center gap-1 rounded-lg border border-[var(--border)] px-2 text-xs text-[var(--fg-muted)] hover:bg-[var(--bg-subtle)] hover:text-[var(--fg)]"
          title={appStore.t.theme[appStore.theme]}
        >
          {#if appStore.theme === 'light'}
            <Sun class="h-3.5 w-3.5" />
          {:else if appStore.theme === 'dark'}
            <Moon class="h-3.5 w-3.5" />
          {:else}
            <Monitor class="h-3.5 w-3.5" />
          {/if}
        </button>
      </div>
    </header>

    <!-- Offline / Reconnecting banner -->
    {#if appStore.backendOffline}
      <div class="flex items-center gap-2 border-b border-amber-500/30 bg-amber-500/12 px-4 py-2 text-xs text-amber-700 dark:text-amber-300">
        <WifiOff class="h-4 w-4 shrink-0" />
        <span>{appStore.reconnectingNote || appStore.t.common.offlineBanner}</span>
      </div>
    {/if}

    <!-- Mobile slide-over drawer -->
    {#if appStore.mobileNavOpen}
      <div class="fixed inset-0 z-40 bg-black/50 md:hidden" onclick={() => (appStore.mobileNavOpen = false)} role="presentation">
        <div
          class="h-full w-64 border-r border-[var(--border)] bg-[var(--card)] p-3"
          onclick={(e) => e.stopPropagation()}
          role="presentation"
        >
          <div class="mb-3 border-b border-[var(--border)] pb-3">
            <div class="text-sm font-bold">{appStore.t.appName}</div>
            <div class="text-xs text-[var(--fg-muted)]">{appStore.t.appSub}</div>
          </div>
          <nav class="space-y-1">
            {#each navItems as item (item.id)}
              <button
                type="button"
                onclick={() => appStore.navigate(item.id)}
                class="flex w-full items-center gap-2.5 rounded-lg px-3 py-2.5 text-sm font-medium {appStore.page === item.id
                  ? 'bg-[var(--accent-soft)] text-[var(--accent)]'
                  : 'text-[var(--fg-muted)] hover:bg-[var(--bg-subtle)]'}"
              >
                <item.icon class="h-4 w-4" />
                <span>{appStore.t.nav[item.id]}</span>
              </button>
            {/each}
          </nav>
          <div class="mt-4 border-t border-[var(--border)] pt-3">
            <button
              type="button"
              onclick={() => appStore.logout()}
              class="flex w-full items-center gap-2.5 rounded-lg px-3 py-2 text-sm text-rose-500 hover:bg-rose-500/10"
            >
              <LogOut class="h-4 w-4" />
              <span>{appStore.t.common.logout}</span>
            </button>
          </div>
        </div>
      </div>
    {/if}

    <!-- Page content -->
    <main
      class="mx-auto w-full max-w-7xl flex-1 p-4 pb-20 md:min-h-0 md:p-5 md:pb-5 {appStore.page === 'overview'
        ? 'md:flex md:flex-col md:overflow-hidden'
        : 'md:overflow-y-auto'}"
    >
      {@render children()}
    </main>

    <!-- Mobile touch-friendly bottom navigation bar -->
    <nav class="fixed right-0 bottom-0 left-0 z-30 grid grid-cols-5 border-t border-[var(--border)] bg-[var(--card)]/95 backdrop-blur-md md:hidden">
      {#each navItems.filter((n) => mobileQuickItems.includes(n.id)) as item (item.id)}
        <button
          type="button"
          onclick={() => appStore.navigate(item.id)}
          class="flex flex-col items-center justify-center gap-0.5 py-2 text-[10px] font-medium {appStore.page === item.id
            ? 'text-[var(--accent)]'
            : 'text-[var(--fg-muted)]'}"
        >
          <item.icon class="h-4 w-4" />
          <span class="truncate">{appStore.t.nav[item.id]}</span>
        </button>
      {/each}
    </nav>
  </div>
</div>
