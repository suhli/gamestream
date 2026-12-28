<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import { api, ApiError } from '../lib/api/client';
  import type { LogEntry } from '../lib/api/types';
  import { appStore } from '../lib/stores/app.svelte';
  import Card from '../lib/components/ui/Card.svelte';
  import Badge from '../lib/components/ui/Badge.svelte';
  import Button from '../lib/components/ui/Button.svelte';
  import {
    Play,
    Pause,
    ArrowDownToLine,
    Download,
    FileJson,
    Copy,
    Search,
  } from 'lucide-svelte';

  const ROW_HEIGHT = 28;
  const VIEWPORT_HEIGHT = 480;
  const MAX_CLIENT_ENTRIES = 2000;

  let entries = $state<LogEntry[]>([]);
  let sources = $state<string[]>([
    'all',
    'streamd',
    'stream-capture',
    'usb-gadget',
    'pairing-session',
    'esp32',
    'tailscale',
    'web-console',
    'system',
  ]);
  let sourceFilter = $state('all');
  let levelFilter = $state('all');
  let rangeMins = $state(0); // 0 = all
  let searchQuery = $state('');
  let following = $state(true);
  let scrollTop = $state(0);

  let viewportEl = $state<HTMLDivElement | null>(null);
  let sse: EventSource | null = null;

  const filtered = $derived.by(() => {
    const q = searchQuery.trim().toLowerCase();
    const cutoff = rangeMins > 0 ? Date.now() - rangeMins * 60_000 : 0;
    const rankMap: Record<string, number> = { trace: 0, debug: 1, info: 2, warn: 3, error: 4 };
    const minRank = levelFilter === 'all' ? 0 : (rankMap[levelFilter] ?? 0);

    return entries.filter((e) => {
      if (sourceFilter !== 'all' && e.source !== sourceFilter) return false;
      if ((rankMap[e.level] ?? 2) < minRank) return false;
      if (cutoff > 0 && e.ts_ms < cutoff) return false;
      if (
        q &&
        !e.message.toLowerCase().includes(q) &&
        !e.source.toLowerCase().includes(q) &&
        !e.target.toLowerCase().includes(q)
      ) {
        return false;
      }
      return true;
    });
  });

  // Virtualized window indices (minimal DOM nodes!)
  const startIdx = $derived(Math.max(0, Math.floor(scrollTop / ROW_HEIGHT) - 6));
  const visibleCount = Math.ceil(VIEWPORT_HEIGHT / ROW_HEIGHT) + 12;
  const endIdx = $derived(Math.min(filtered.length, startIdx + visibleCount));
  const visibleRows = $derived(filtered.slice(startIdx, endIdx));
  const totalHeight = $derived(filtered.length * ROW_HEIGHT);

  function jumpToBottom() {
    if (!viewportEl) return;
    viewportEl.scrollTop = viewportEl.scrollHeight;
    scrollTop = viewportEl.scrollTop;
  }

  async function loadInitial() {
    try {
      const res = await api.logs({
        source: sourceFilter,
        limit: 1000,
      });
      entries = res.entries;
      if (res.sources.length) sources = res.sources;
      if (following) {
        queueMicrotask(jumpToBottom);
      }
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    }
  }

  function startLogStream() {
    stopLogStream();
    const es = new EventSource('/api/v1/events/logs', { withCredentials: true });
    sse = es;
    es.addEventListener('log', (ev) => {
      try {
        const entry = JSON.parse((ev as MessageEvent).data) as LogEntry;
        const next = entries.length >= MAX_CLIENT_ENTRIES ? entries.slice(-MAX_CLIENT_ENTRIES + 1) : entries;
        entries = [...next, entry];
        if (following) {
          queueMicrotask(jumpToBottom);
        }
      } catch {
        // ignore
      }
    });
  }

  function stopLogStream() {
    if (sse) {
      sse.close();
      sse = null;
    }
  }

  function onScroll() {
    if (!viewportEl) return;
    scrollTop = viewportEl.scrollTop;
    const nearBottom = viewportEl.scrollHeight - viewportEl.scrollTop - viewportEl.clientHeight < 48;
    if (!nearBottom && following) {
      following = false;
    }
  }

  async function copyVisible() {
    const text = filtered
      .slice(-300)
      .map(
        (e) =>
          `${new Date(e.ts_ms).toISOString()} [${e.level.toUpperCase()}] [${e.source}] ${e.message}`
      )
      .join('\n');
    try {
      await navigator.clipboard.writeText(text);
      appStore.toast(appStore.t.common.copied, 'success');
    } catch {
      appStore.toast('Clipboard copy unavailable in this context', 'warn');
    }
  }

  function levelColor(level: string): string {
    if (level === 'error') return 'text-rose-400';
    if (level === 'warn') return 'text-amber-400';
    if (level === 'debug' || level === 'trace') return 'text-slate-400';
    return 'text-sky-400';
  }

  onMount(() => {
    void loadInitial();
    startLogStream();
  });

  // Always close log SSE subscription when leaving page!
  onDestroy(() => {
    stopLogStream();
  });
</script>

<div class="space-y-4">
  <div class="flex flex-wrap items-start justify-between gap-3">
    <div>
      <h1 class="text-xl font-bold tracking-tight">{appStore.t.logs.title}</h1>
      <p class="mt-0.5 text-xs text-[var(--fg-muted)]">{appStore.t.logs.subtitle}</p>
    </div>
    <div class="flex flex-wrap gap-2">
      <a
        href="/api/v1/logs/export"
        download="gamestream-logs-redacted.txt"
        class="inline-flex h-8 items-center gap-1.5 rounded-lg border border-[var(--border-strong)] px-2.5 text-xs font-medium hover:bg-[var(--bg-subtle)]"
      >
        <Download class="h-3.5 w-3.5" />
        {appStore.t.logs.downloadLogs}
      </a>
      <a
        href="/api/v1/diagnostics/export"
        download="gamestream-diagnostics-redacted.json"
        class="inline-flex h-8 items-center gap-1.5 rounded-lg border border-[var(--border-strong)] px-2.5 text-xs font-medium hover:bg-[var(--bg-subtle)]"
      >
        <FileJson class="h-3.5 w-3.5" />
        {appStore.t.logs.exportDiag}
      </a>
    </div>
  </div>

  <!-- Filters Bar -->
  <Card>
    <div class="flex flex-wrap items-center gap-2 text-xs">
      <select
        bind:value={sourceFilter}
        onchange={() => void loadInitial()}
        class="h-8 rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 text-xs"
      >
        {#each sources as s (s)}
          <option value={s}>Source: {s}</option>
        {/each}
      </select>

      <select
        bind:value={levelFilter}
        class="h-8 rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 text-xs"
      >
        <option value="all">Level: All</option>
        <option value="debug">Debug+</option>
        <option value="info">Info+</option>
        <option value="warn">Warn+</option>
        <option value="error">Error</option>
      </select>

      <select
        bind:value={rangeMins}
        class="h-8 rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 text-xs"
      >
        <option value={0}>Time: All</option>
        <option value={5}>Last 5m</option>
        <option value={15}>Last 15m</option>
        <option value={60}>Last 1h</option>
      </select>

      <div class="relative flex-1 min-w-[180px]">
        <Search class="pointer-events-none absolute top-2 left-2.5 h-3.5 w-3.5 text-[var(--fg-muted)]" />
        <input
          type="text"
          bind:value={searchQuery}
          placeholder={appStore.t.logs.searchPlaceholder}
          class="h-8 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] pr-2.5 pl-8 text-xs focus:border-sky-500 focus:outline-none"
        />
      </div>

      <Button
        variant={following ? 'primary' : 'outline'}
        size="sm"
        onclick={() => {
          following = !following;
          if (following) jumpToBottom();
        }}
      >
        {#if following}
          <Pause class="h-3.5 w-3.5" /> {appStore.t.logs.follow}
        {:else}
          <Play class="h-3.5 w-3.5" /> {appStore.t.logs.paused}
        {/if}
      </Button>

      <Button variant="outline" size="sm" onclick={jumpToBottom}>
        <ArrowDownToLine class="h-3.5 w-3.5" />
        {appStore.t.logs.jumpBottom}
      </Button>

      <Button variant="ghost" size="sm" onclick={copyVisible}>
        <Copy class="h-3.5 w-3.5" />
        {appStore.t.logs.copyVisible}
      </Button>

      <Badge tone="neutral">{filtered.length} lines</Badge>
    </div>
  </Card>

  <!-- Virtualized Log Viewport -->
  <div class="overflow-hidden rounded-xl border border-[var(--border)] bg-[#0b1020] text-slate-100">
    <div
      bind:this={viewportEl}
      onscroll={onScroll}
      style="height: {VIEWPORT_HEIGHT}px;"
      class="overflow-y-auto font-mono text-[11px] leading-[28px] select-text"
    >
      <div style="height: {totalHeight}px; position: relative;">
        <div style="transform: translateY({startIdx * ROW_HEIGHT}px);">
          {#each visibleRows as row (row.id)}
            <div
              style="height: {ROW_HEIGHT}px;"
              class="flex items-center gap-2 border-b border-slate-800/60 px-3 whitespace-nowrap hover:bg-slate-800/40"
            >
              <span class="shrink-0 text-slate-500">
                {new Date(row.ts_ms).toLocaleTimeString()}
              </span>
              <span class="w-11 shrink-0 font-semibold uppercase {levelColor(row.level)}">
                {row.level}
              </span>
              <span class="w-28 shrink-0 truncate text-emerald-400/90">[{row.source}]</span>
              <span class="truncate text-slate-200" title={row.message}>{row.message}</span>
            </div>
          {/each}
        </div>
      </div>
    </div>
  </div>
</div>
