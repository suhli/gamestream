<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '../lib/api/client';
  import type { OverviewResponse } from '../lib/api/types';
  import { appStore, formatBytes, formatRateKbps, formatUptime } from '../lib/stores/app.svelte';
  import Card from '../lib/components/ui/Card.svelte';
  import Badge from '../lib/components/ui/Badge.svelte';
  import Button from '../lib/components/ui/Button.svelte';
  import Skeleton from '../lib/components/ui/Skeleton.svelte';
  import ConfirmDialog from '../lib/components/ui/ConfirmDialog.svelte';
  import {
    Power,
    MonitorPlay,
    KeyRound,
    ScrollText,
    RotateCw,
    RefreshCw,
    AlertTriangle,
  } from 'lucide-svelte';

  let data = $state<OverviewResponse | null>(null);
  let loading = $state(true);
  let errMsg = $state<string | null>(null);
  let waking = $state(false);
  let restartOpen = $state(false);
  let restarting = $state(false);

  const metrics = $derived(appStore.liveState?.metrics ?? data?.metrics ?? null);
  const hdmi = $derived(appStore.liveState?.hdmi ?? data?.hdmi ?? null);
  const esp32 = $derived(appStore.liveState?.esp32 ?? data?.esp32 ?? null);
  const session = $derived(
    appStore.liveState !== null ? appStore.liveState.active_session : (data?.active_session ?? null)
  );
  const pendingPin = $derived(
    appStore.liveState !== null
      ? appStore.liveState.pending_pin_request
      : (data?.pending_pin_request ?? null)
  );

  async function load() {
    errMsg = null;
    try {
      data = await api.overview();
      appStore.overviewCache = data;
    } catch (e) {
      errMsg = e instanceof ApiError ? e.message : String(e);
    } finally {
      loading = false;
    }
  }

  async function handleWake() {
    waking = true;
    try {
      const res = await api.esp32Wake();
      appStore.toast(res.message, 'success');
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    } finally {
      waking = false;
    }
  }

  async function handleRestart() {
    restarting = true;
    try {
      const res = await api.systemAction('restart_gamestream');
      restartOpen = false;
      appStore.toast(res.message, 'info');
      appStore.waitForRestart(appStore.t.common.reconnecting);
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    } finally {
      restarting = false;
    }
  }

  onMount(() => {
    void load();
  });
</script>

<div class="flex flex-col gap-4 md:h-full md:min-h-0">
  <div class="flex shrink-0 flex-wrap items-start justify-between gap-3">
    <div>
      <h1 class="text-xl font-bold tracking-tight">{appStore.t.overview.title}</h1>
      <p class="mt-0.5 text-xs text-[var(--fg-muted)]">{appStore.t.overview.subtitle}</p>
    </div>
    <Button variant="outline" size="sm" onclick={load}>
      <RefreshCw class="h-3.5 w-3.5" />
      {appStore.t.common.refresh}
    </Button>
  </div>

  {#if pendingPin}
    <div class="flex shrink-0 flex-wrap items-center justify-between gap-3 rounded-xl border border-amber-500/40 bg-amber-500/12 px-4 py-2.5">
      <div class="flex items-center gap-2.5 text-sm">
        <KeyRound class="h-4 w-4 text-amber-500" />
        <span class="font-medium">
          {appStore.t.clients.pendingPinTitle}: {pendingPin.device_name} ({pendingPin.client_ip ?? pendingPin.unique_id}) · {pendingPin.remaining_secs}s
        </span>
      </div>
      <Button variant="primary" size="sm" onclick={() => appStore.navigate('clients')}>
        {appStore.t.overview.handlePairing}
      </Button>
    </div>
  {/if}

  {#if errMsg}
    <div class="rounded-xl border border-rose-500/30 bg-rose-500/10 p-4 text-sm text-rose-500">
      {errMsg}
    </div>
  {/if}

  <!-- Quick Actions -->
  <Card title={appStore.t.overview.quickActions} subtitle={appStore.t.overview.previewNotAuto} className="shrink-0" bodyClass="px-4 py-3">
    <div class="flex flex-wrap gap-2">
      <Button variant="primary" size="sm" loading={waking} onclick={handleWake}>
        <Power class="h-3.5 w-3.5" />
        {appStore.t.overview.wakeNs2}
      </Button>
      <Button variant="secondary" size="sm" onclick={() => appStore.navigate('hdmi')}>
        <MonitorPlay class="h-3.5 w-3.5" />
        {appStore.t.overview.openPreview}
      </Button>
      <Button variant="secondary" size="sm" onclick={() => appStore.navigate('clients')}>
        <KeyRound class="h-3.5 w-3.5" />
        {appStore.t.overview.handlePairing}
      </Button>
      <Button variant="secondary" size="sm" onclick={() => appStore.navigate('logs')}>
        <ScrollText class="h-3.5 w-3.5" />
        {appStore.t.overview.viewLogs}
      </Button>
      <Button variant="outline" size="sm" onclick={() => (restartOpen = true)}>
        <RotateCw class="h-3.5 w-3.5" />
        {appStore.t.overview.restartService}
      </Button>
    </div>
  </Card>

  {#if loading && !data}
    <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
      <Skeleton className="h-32" />
      <Skeleton className="h-32" />
      <Skeleton className="h-32" />
      <Skeleton className="h-32" />
    </div>
  {:else if data}
    <!-- Primary Status Grid -->
    <div class="grid shrink-0 gap-3.5 sm:grid-cols-2 lg:grid-cols-4">
      <!-- GameStream Service -->
      <Card title={appStore.t.overview.serviceStatus}>
        <div class="flex items-center justify-between">
          <Badge tone={data.service.status === 'running' ? 'success' : 'warn'} dot>
            {data.service.status}
          </Badge>
          <span class="font-mono text-xs text-[var(--fg-muted)]">v{data.service.version}</span>
        </div>
        <dl class="mt-3 space-y-1.5 text-xs">
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">Host</dt>
            <dd class="font-mono">{data.service.hostname}</dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">Uptime</dt>
            <dd class="font-mono">{formatUptime(data.service.uptime_secs)}</dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">IP / Offset</dt>
            <dd class="font-mono">{data.service.advertise_ip} (+{data.service.port_offset})</dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">Paired</dt>
            <dd class="font-mono">{data.paired_clients_count}</dd>
          </div>
        </dl>
      </Card>

      <!-- HDMI Signal -->
      <Card title={appStore.t.overview.hdmiSignal}>
        <div class="flex items-center justify-between">
          <Badge
            tone={hdmi?.signal_state === 'active'
              ? 'success'
              : hdmi?.signal_state === 'capture_error'
                ? 'danger'
                : 'neutral'}
            dot
          >
            {hdmi?.signal_state === 'active'
              ? appStore.t.common.active
              : hdmi?.signal_state === 'no_signal'
                ? appStore.t.common.noSignal
                : appStore.t.common.unknown}
          </Badge>
          <span class="font-mono text-xs text-[var(--fg-muted)]">
            {hdmi?.width && hdmi?.height ? `${hdmi.width}x${hdmi.height}` : '—'}
          </span>
        </div>
        <dl class="mt-3 space-y-1.5 text-xs">
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">FPS / Codec</dt>
            <dd class="font-mono">
              {hdmi?.fps ?? '—'} fps · {hdmi?.active_codec?.toUpperCase() ?? '—'}
            </dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">Mode</dt>
            <dd class="font-mono">{hdmi?.source_mode ?? 'idle'}</dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">Audio</dt>
            <dd class="font-mono">{hdmi?.audio_signal ?? 'unknown'}</dd>
          </div>
        </dl>
      </Card>

      <!-- ESP32 BLE Wake -->
      <Card title={appStore.t.overview.esp32Module}>
        <div class="flex items-center justify-between">
          <Badge
            tone={esp32?.state === 'online'
              ? 'success'
              : esp32?.state === 'offline'
                ? 'danger'
                : 'neutral'}
            dot
          >
            {esp32?.state ?? 'unavailable'}
          </Badge>
          {#if esp32?.rssi_dbm !== null && esp32?.rssi_dbm !== undefined}
            <span class="font-mono text-xs text-[var(--fg-muted)]">{esp32.rssi_dbm} dBm</span>
          {/if}
        </div>
        <dl class="mt-3 space-y-1.5 text-xs">
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">IP</dt>
            <dd class="font-mono">{esp32?.ip ?? '—'}</dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">BLE</dt>
            <dd class="font-mono">{esp32?.ble_state ?? '—'}</dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">Last Wake</dt>
            <dd class="truncate font-mono">{esp32?.wake_status.state ?? 'idle'}</dd>
          </div>
        </dl>
      </Card>

      <!-- Tailscale -->
      <Card title={appStore.t.overview.tailscaleCard}>
        <div class="flex items-center justify-between">
          <Badge
            tone={data.tailscale?.backend_state === 'Running'
              ? 'success'
              : data.tailscale?.installed
                ? 'warn'
                : 'neutral'}
            dot
          >
            {data.tailscale?.backend_state ?? 'Unknown'}
          </Badge>
          <span class="font-mono text-xs text-[var(--fg-muted)]">
            {data.tailscale?.peers.length ?? 0} peers
          </span>
        </div>
        <dl class="mt-3 space-y-1.5 text-xs">
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">Virtual IP</dt>
            <dd class="font-mono">{data.tailscale?.virtual_ips[0] ?? '—'}</dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">MagicDNS</dt>
            <dd class="truncate font-mono">{data.tailscale?.magic_dns_name ?? '—'}</dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">UPnP</dt>
            <dd class="font-mono">{data.upnp.state}</dd>
          </div>
        </dl>
      </Card>
    </div>

    <!-- Hardware, Active Session, Telemetry -->
    <div class="grid shrink-0 gap-3.5 lg:grid-cols-3">
      <Card title={appStore.t.overview.hardwareHealth}>
        <div class="space-y-3 text-xs">
          <div class="flex items-center justify-between">
            <span class="text-[var(--fg-muted)]">CPU</span>
            <span class="font-mono font-semibold">
              {metrics?.system.cpu_usage_pct.value !== null && metrics?.system.cpu_usage_pct.value !== undefined
                ? `${metrics.system.cpu_usage_pct.value.toFixed(1)}%`
                : appStore.t.common.unavailable}
            </span>
          </div>
          <div class="flex items-center justify-between">
            <span class="text-[var(--fg-muted)]">RAM</span>
            <span class="font-mono font-semibold">
              {#if metrics?.system.mem_used_kib.value !== null && metrics?.system.mem_used_kib.value !== undefined && metrics?.system.mem_total_kib.value}
                {(metrics.system.mem_used_kib.value / 1024).toFixed(1)} / {(metrics.system.mem_total_kib.value / 1024).toFixed(0)} MiB
              {:else}
                {appStore.t.common.unavailable}
              {/if}
            </span>
          </div>
          <div class="flex items-center justify-between">
            <span class="text-[var(--fg-muted)]">SoC Temp</span>
            <span class="font-mono font-semibold">
              {metrics?.hardware.soc_temp_c.value !== null && metrics?.hardware.soc_temp_c.value !== undefined
                ? `${metrics.hardware.soc_temp_c.value.toFixed(1)} °C`
                : appStore.t.common.unavailable}
            </span>
          </div>
          {#if metrics?.system.storage.length}
            <div class="space-y-2 border-t border-[var(--border)] pt-2">
              {#each metrics.system.storage as st (st.mount)}
                <div>
                  <div class="mb-1 flex justify-between font-mono text-[11px]">
                    <span>{st.mount}</span>
                    <span>{formatBytes(st.used_bytes)} / {formatBytes(st.total_bytes)} ({st.used_pct.toFixed(0)}%)</span>
                  </div>
                  <div class="h-1.5 overflow-hidden rounded-full bg-[var(--bg-subtle)]">
                    <div
                      class="h-full rounded-full bg-sky-500"
                      style="width: {Math.min(100, st.used_pct)}%"
                    ></div>
                  </div>
                </div>
              {/each}
            </div>
          {/if}
        </div>
      </Card>

      <Card title={appStore.t.overview.activeSession}>
        {#if session}
          <div class="space-y-2 text-xs">
            <div class="flex items-center justify-between">
              <Badge tone={session.phase === 'Streaming' ? 'info' : 'warn'} dot>
                {session.phase}
              </Badge>
              <span class="font-mono text-[var(--fg-muted)]">{formatUptime(session.elapsed_secs)}</span>
            </div>
            <dl class="space-y-1.5 pt-1">
              <div class="flex justify-between">
                <dt class="text-[var(--fg-muted)]">Client</dt>
                <dd class="truncate font-mono">{session.client_unique_id}</dd>
              </div>
              <div class="flex justify-between">
                <dt class="text-[var(--fg-muted)]">IP</dt>
                <dd class="font-mono">{session.client_ip ?? '—'}</dd>
              </div>
              <div class="flex justify-between">
                <dt class="text-[var(--fg-muted)]">Stream</dt>
                <dd class="font-mono">
                  {session.negotiated
                    ? `${session.negotiated.width}x${session.negotiated.height}@${session.negotiated.fps} ${session.negotiated.codec.toUpperCase()}`
                    : `${session.requested_width}x${session.requested_height}@${session.requested_fps}`}
                </dd>
              </div>
              <div class="flex justify-between">
                <dt class="text-[var(--fg-muted)]">Bitrate</dt>
                <dd class="font-mono">
                  {session.negotiated ? `${(session.negotiated.bitrate_kbps / 1000).toFixed(1)} Mbps` : '—'}
                </dd>
              </div>
            </dl>
          </div>
        {:else}
          <p class="text-xs text-[var(--fg-muted)]">{appStore.t.overview.noActiveSession}</p>
        {/if}
      </Card>

      <Card title={appStore.t.overview.liveTelemetry}>
        <div class="grid grid-cols-2 gap-3 text-xs">
          <div class="rounded-lg bg-[var(--bg-subtle)] p-2.5">
            <div class="text-[var(--fg-muted)]">Encode FPS</div>
            <div class="mt-1 font-mono text-base font-bold">
              {(metrics?.pipeline.encode_fps ?? 0).toFixed(1)}
            </div>
          </div>
          <div class="rounded-lg bg-[var(--bg-subtle)] p-2.5">
            <div class="text-[var(--fg-muted)]">Bitrate</div>
            <div class="mt-1 font-mono text-base font-bold">
              {formatRateKbps(metrics?.pipeline.bitrate_kbps ?? 0)}
            </div>
          </div>
          <div class="rounded-lg bg-[var(--bg-subtle)] p-2.5">
            <div class="text-[var(--fg-muted)]">Stage Cap+Enc</div>
            <div class="mt-1 font-mono text-base font-bold">
              {((metrics?.pipeline.capture_latency_ms ?? 0) + (metrics?.pipeline.encode_latency_ms ?? 0)).toFixed(2)} ms
            </div>
          </div>
          <div class="rounded-lg bg-[var(--bg-subtle)] p-2.5">
            <div class="text-[var(--fg-muted)]">Net TX / RX</div>
            <div class="mt-1 font-mono text-xs font-semibold">
              ↑ {formatRateKbps(metrics?.total_tx_kbps ?? 0)}<br />
              ↓ {formatRateKbps(metrics?.total_rx_kbps ?? 0)}
            </div>
          </div>
        </div>
      </Card>
    </div>

    <!-- Recent Alerts (independent scrollable list on desktop) -->
    <Card
      title={appStore.t.overview.recentAlerts}
      className="md:flex md:min-h-0 md:flex-1 md:flex-col"
      bodyClass="p-4 md:min-h-0 md:flex-1 md:overflow-y-auto"
    >
      {#if data.alerts.length === 0}
        <p class="text-xs text-[var(--fg-muted)]">{appStore.t.overview.noAlerts}</p>
      {:else}
        <ul class="divide-y divide-[var(--border)] text-xs">
          {#each data.alerts as alert (alert.id)}
            <li class="flex items-start gap-2.5 py-2">
              <AlertTriangle
                class="mt-0.5 h-3.5 w-3.5 shrink-0 {alert.level === 'error'
                  ? 'text-rose-500'
                  : 'text-amber-500'}"
              />
              <div class="min-w-0 flex-1">
                <div class="flex flex-wrap items-center gap-2">
                  <Badge tone={alert.level === 'error' ? 'danger' : 'warn'}>{alert.level}</Badge>
                  <span class="font-mono text-[11px] text-[var(--fg-muted)]">{alert.source}</span>
                  <span class="font-mono text-[11px] text-[var(--fg-muted)]">
                    {new Date(alert.ts_ms).toLocaleTimeString()}
                  </span>
                </div>
                <p class="mt-1 break-all font-mono text-[11px] text-[var(--fg)]">{alert.message}</p>
              </div>
            </li>
          {/each}
        </ul>
      {/if}
    </Card>
  {/if}
</div>

<ConfirmDialog
  open={restartOpen}
  title={appStore.t.overview.restartService}
  description={appStore.t.system.restartConfirm}
  loading={restarting}
  onconfirm={handleRestart}
  oncancel={() => (restartOpen = false)}
/>
