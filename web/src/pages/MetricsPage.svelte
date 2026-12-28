<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import type uPlot from 'uplot';
  import { api, ApiError } from '../lib/api/client';
  import type { HistoryPoint, MetricsSample } from '../lib/api/types';
  import { appStore, formatBytes, formatRateKbps, formatUptime } from '../lib/stores/app.svelte';
  import Card from '../lib/components/ui/Card.svelte';
  import Badge from '../lib/components/ui/Badge.svelte';
  import MetricValue from '../lib/components/ui/MetricValue.svelte';
  import UPlotChart from '../lib/components/UPlotChart.svelte';

  type RangeOpt = '1m' | '5m' | '15m' | '1h';

  let range = $state<RangeOpt>('1m');
  let history = $state<HistoryPoint[]>([]);
  let initialSample = $state<MetricsSample | null>(null);
  let pollTimer: number | null = null;

  const sample = $derived(appStore.liveState?.metrics ?? initialSample);

  async function fetchHistory(r: RangeOpt) {
    try {
      const [h, cur] = await Promise.all([api.metricsHistory(r), api.metricsCurrent()]);
      history = h.points;
      initialSample = cur;
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    }
  }

  function changeRange(r: RangeOpt) {
    range = r;
    void fetchHistory(r);
  }

  // Append live 1Hz SSE points smoothly in 1m mode without full re-fetch
  $effect(() => {
    const live = appStore.liveState?.metrics;
    if (!live || range !== '1m' || document.hidden) return;
    const ts_s = Math.floor(live.ts_ms / 1000);
    const last = history[history.length - 1];
    if (last && last.ts_s >= ts_s) return;
    const pt: HistoryPoint = {
      ts_s,
      cpu_pct: live.system.cpu_usage_pct.value,
      mem_used_mb:
        live.system.mem_used_kib.value !== null ? live.system.mem_used_kib.value / 1024 : null,
      soc_temp_c: live.hardware.soc_temp_c.value,
      capture_fps: live.pipeline.capture_fps,
      encode_fps: live.pipeline.encode_fps,
      bitrate_kbps: live.pipeline.bitrate_kbps,
      capture_ms: live.pipeline.capture_latency_ms,
      encode_ms: live.pipeline.encode_latency_ms,
      send_ms: live.pipeline.send_latency_ms,
      dropped_delta: 0,
      rx_kbps: live.total_rx_kbps,
      tx_kbps: live.total_tx_kbps,
    };
    const cutoff = ts_s - 65;
    history = [...history.filter((p) => p.ts_s >= cutoff), pt];
  });

  const cpuTempData = $derived.by<uPlot.AlignedData>(() => [
    history.map((p) => p.ts_s),
    history.map((p) => p.cpu_pct),
    history.map((p) => p.soc_temp_c),
  ]);

  const memData = $derived.by<uPlot.AlignedData>(() => [
    history.map((p) => p.ts_s),
    history.map((p) => p.mem_used_mb),
  ]);

  const videoData = $derived.by<uPlot.AlignedData>(() => [
    history.map((p) => p.ts_s),
    history.map((p) => p.encode_fps),
    history.map((p) => p.bitrate_kbps / 1000),
  ]);

  const latencyNetData = $derived.by<uPlot.AlignedData>(() => [
    history.map((p) => p.ts_s),
    history.map((p) => p.capture_ms + p.encode_ms),
    history.map((p) => p.send_ms),
    history.map((p) => p.tx_kbps / 1000),
  ]);

  onMount(() => {
    void fetchHistory(range);
    pollTimer = window.setInterval(() => {
      if (!document.hidden && range !== '1m') {
        void fetchHistory(range);
      }
    }, 5000);
  });

  onDestroy(() => {
    if (pollTimer !== null) window.clearInterval(pollTimer);
  });
</script>

<div class="space-y-5">
  <div class="flex flex-wrap items-start justify-between gap-3">
    <div>
      <h1 class="text-xl font-bold tracking-tight">{appStore.t.metrics.title}</h1>
      <p class="mt-0.5 text-xs text-[var(--fg-muted)]">{appStore.t.metrics.subtitle}</p>
    </div>
    <div class="inline-flex rounded-lg border border-[var(--border)] bg-[var(--card)] p-0.5">
      {#each (['1m', '5m', '15m', '1h'] as const) as r (r)}
        <button
          type="button"
          onclick={() => changeRange(r)}
          class="cursor-pointer rounded-md px-3 py-1 text-xs font-medium transition-colors {range === r
            ? 'bg-sky-600 text-white'
            : 'text-[var(--fg-muted)] hover:text-[var(--fg)]'}"
        >
          {r}
        </button>
      {/each}
    </div>
  </div>

  <!-- Charts Grid -->
  <div class="grid gap-4 lg:grid-cols-2">
    <UPlotChart
      title="CPU Usage (%) & SoC Temperature (°C)"
      data={cpuTempData}
      series={[
        { label: 'CPU', stroke: '#0ea5e9', fill: 'rgba(14,165,233,0.12)', unit: '%' },
        { label: 'Temp', stroke: '#f59e0b', unit: '°C' },
      ]}
    />
    <UPlotChart
      title="Memory Used (MiB)"
      data={memData}
      series={[{ label: 'RAM Used', stroke: '#10b981', fill: 'rgba(16,185,129,0.12)', unit: 'MiB' }]}
    />
    <UPlotChart
      title="Encode FPS & Video Bitrate (Mbps)"
      data={videoData}
      series={[
        { label: 'Encode FPS', stroke: '#6366f1', unit: 'fps' },
        { label: 'Bitrate', stroke: '#06b6d4', unit: 'Mbps' },
      ]}
    />
    <UPlotChart
      title="Host Stage Latency (ms) & Network TX (Mbps)"
      data={latencyNetData}
      series={[
        { label: 'Cap+Enc', stroke: '#f43f5e', unit: 'ms' },
        { label: 'Send', stroke: '#a855f7', unit: 'ms' },
        { label: 'Net TX', stroke: '#22c55e', unit: 'Mbps' },
      ]}
    />
  </div>

  {#if sample}
    <!-- System & CMA -->
    <Card title={appStore.t.metrics.systemSection}>
      <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-4 text-xs">
        <div>
          <div class="text-[var(--fg-muted)]">CPU Usage</div>
          <div class="mt-1"><MetricValue datum={sample.system.cpu_usage_pct} /></div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">CPU Frequency</div>
          <div class="mt-1"><MetricValue datum={sample.system.cpu_freq_mhz} decimals={0} /></div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">RAM Used / Available</div>
          <div class="mt-1">
            <MetricValue
              datum={sample.system.mem_used_kib}
              formatter={(v) =>
                `${(v / 1024).toFixed(1)} MiB (${
                  sample.system.mem_available_kib.value !== null
                    ? `${(sample.system.mem_available_kib.value / 1024).toFixed(1)} free`
                    : '—'
                })`}
            />
          </div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">CMA Reserved (Total / Free)</div>
          <div class="mt-1">
            <MetricValue
              datum={sample.system.cma_total_kib}
              formatter={(v) =>
                `${(v / 1024).toFixed(1)} MiB (${
                  sample.system.cma_free_kib.value !== null
                    ? `${(sample.system.cma_free_kib.value / 1024).toFixed(1)} free`
                    : '—'
                })`}
            />
          </div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">Load Average (1/5/15m)</div>
          <div class="mt-1 font-mono font-semibold">
            {sample.system.load_avg.value
              ? sample.system.load_avg.value.map((x) => x.toFixed(2)).join(' / ')
              : appStore.t.common.unavailable}
          </div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">Swap Used</div>
          <div class="mt-1">
            <MetricValue datum={sample.system.swap_used_kib} formatter={(v) => `${(v / 1024).toFixed(1)} MiB`} />
          </div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">System Uptime</div>
          <div class="mt-1 font-mono font-semibold">
            {sample.system.system_uptime_secs.value !== null
              ? formatUptime(sample.system.system_uptime_secs.value)
              : appStore.t.common.unavailable}
          </div>
        </div>
      </div>
    </Card>

    <!-- Key Processes -->
    <Card title={appStore.t.metrics.processSection}>
      <div class="overflow-x-auto">
        <table class="w-full text-left text-xs">
          <thead class="border-b border-[var(--border)] text-[var(--fg-muted)]">
            <tr>
              <th class="pb-2 pr-4 font-medium">Process</th>
              <th class="pb-2 pr-4 font-medium">Status</th>
              <th class="pb-2 pr-4 font-medium">PID</th>
              <th class="pb-2 pr-4 font-medium">CPU %</th>
              <th class="pb-2 font-medium">RSS Memory</th>
            </tr>
          </thead>
          <tbody class="divide-y divide-[var(--border)]">
            {#each sample.system.processes as proc (proc.name)}
              <tr>
                <td class="py-2 pr-4 font-mono font-medium">{proc.name}</td>
                <td class="py-2 pr-4">
                  <Badge tone={proc.running ? 'success' : 'neutral'} dot>
                    {proc.running ? 'running' : 'stopped'}
                  </Badge>
                </td>
                <td class="py-2 pr-4 font-mono">{proc.pid ?? '—'}</td>
                <td class="py-2 pr-4"><MetricValue datum={proc.cpu_pct} /></td>
                <td class="py-2">
                  <MetricValue
                    datum={proc.rss_kib}
                    formatter={(v) => `${(v / 1024).toFixed(2)} MiB`}
                  />
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    </Card>

    <!-- Pipeline & Hardware -->
    <div class="grid gap-4 lg:grid-cols-2">
      <Card
        title={appStore.t.metrics.pipelineSection}
        subtitle={appStore.t.metrics.latencyDisclaimer}
      >
        <dl class="grid grid-cols-2 gap-3 text-xs">
          <div>
            <dt class="text-[var(--fg-muted)]">Capture / Encode FPS</dt>
            <dd class="mt-0.5 font-mono font-semibold">
              {sample.pipeline.capture_fps.toFixed(1)} / {sample.pipeline.encode_fps.toFixed(1)}
            </dd>
          </div>
          <div>
            <dt class="text-[var(--fg-muted)]">Bitrate / Codec</dt>
            <dd class="mt-0.5 font-mono font-semibold">
              {formatRateKbps(sample.pipeline.bitrate_kbps)} · {sample.pipeline.codec?.toUpperCase() ?? '—'}
            </dd>
          </div>
          <div>
            <dt class="text-[var(--fg-muted)]">Capture / Encode Stage</dt>
            <dd class="mt-0.5 font-mono">
              {sample.pipeline.capture_latency_ms.toFixed(2)} ms / {sample.pipeline.encode_latency_ms.toFixed(2)} ms
            </dd>
          </div>
          <div>
            <dt class="text-[var(--fg-muted)]">Packetize+FEC / Send Stage</dt>
            <dd class="mt-0.5 font-mono">
              {sample.pipeline.packetize_fec_latency_ms.toFixed(2)} ms / {sample.pipeline.send_latency_ms.toFixed(2)} ms
            </dd>
          </div>
          <div>
            <dt class="text-[var(--fg-muted)]">Queue Depth (Vid / Aud)</dt>
            <dd class="mt-0.5 font-mono">
              {sample.pipeline.video_queue_depth} / {sample.pipeline.audio_queue_depth}
            </dd>
          </div>
          <div>
            <dt class="text-[var(--fg-muted)]">Drops (Vid / Aud) · IDR</dt>
            <dd class="mt-0.5 font-mono">
              {sample.pipeline.video_frames_dropped} / {sample.pipeline.audio_packets_dropped} · {sample.pipeline.idr_requests_total}
            </dd>
          </div>
          <div>
            <dt class="text-[var(--fg-muted)]">FEC / Client Loss</dt>
            <dd class="mt-0.5 font-mono">
              {sample.pipeline.fec_enabled ? `${sample.pipeline.fec_percentage}%` : 'off'} · {sample.pipeline.client_reported_loss_total} pkts
            </dd>
          </div>
          <div>
            <dt class="text-[var(--fg-muted)]">Client RTT</dt>
            <dd class="mt-0.5"><MetricValue datum={sample.pipeline.client_rtt_ms} /></dd>
          </div>
        </dl>
      </Card>

      <Card title={appStore.t.metrics.hardwareSection} subtitle={`Provider: ${sample.hardware.provider}`}>
        <div class="grid grid-cols-2 gap-4 text-xs">
          <div>
            <div class="text-[var(--fg-muted)]">SoC Temperature</div>
            <div class="mt-1"><MetricValue datum={sample.hardware.soc_temp_c} /></div>
          </div>
          <div>
            <div class="text-[var(--fg-muted)]">Input Voltage</div>
            <div class="mt-1"><MetricValue datum={sample.hardware.voltage_v} decimals={2} /></div>
          </div>
          <div>
            <div class="text-[var(--fg-muted)]">Input Current</div>
            <div class="mt-1"><MetricValue datum={sample.hardware.current_a} decimals={3} /></div>
          </div>
          <div>
            <div class="text-[var(--fg-muted)]">Board Power</div>
            <div class="mt-1"><MetricValue datum={sample.hardware.power_w} decimals={2} /></div>
          </div>
        </div>
      </Card>
    </div>

    <!-- Network Interfaces -->
    <Card title={appStore.t.metrics.networkSection}>
      {#if sample.network.length === 0}
        <p class="text-xs text-[var(--fg-muted)]">{appStore.t.common.unavailable}</p>
      {:else}
        <div class="overflow-x-auto">
          <table class="w-full text-left text-xs">
            <thead class="border-b border-[var(--border)] text-[var(--fg-muted)]">
              <tr>
                <th class="pb-2 pr-4 font-medium">Interface</th>
                <th class="pb-2 pr-4 font-medium">Type / State</th>
                <th class="pb-2 pr-4 font-medium">RX Rate</th>
                <th class="pb-2 pr-4 font-medium">TX Rate</th>
                <th class="pb-2 font-medium">Total RX / TX</th>
              </tr>
            </thead>
            <tbody class="divide-y divide-[var(--border)]">
              {#each sample.network as iface (iface.name)}
                <tr>
                  <td class="py-2 pr-4 font-mono font-medium">{iface.name}</td>
                  <td class="py-2 pr-4">
                    <Badge tone={iface.operstate === 'up' ? 'success' : 'neutral'}>
                      {iface.is_virtual ? 'virtual' : 'physical'} · {iface.operstate}
                    </Badge>
                  </td>
                  <td class="py-2 pr-4 font-mono">{formatRateKbps(iface.rx_kbps)}</td>
                  <td class="py-2 pr-4 font-mono">{formatRateKbps(iface.tx_kbps)}</td>
                  <td class="py-2 font-mono text-[11px] text-[var(--fg-muted)]">
                    {formatBytes(iface.rx_bytes)} / {formatBytes(iface.tx_bytes)}
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </Card>
  {/if}
</div>
