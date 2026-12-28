<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import uPlot from 'uplot';
  import 'uplot/dist/uPlot.min.css';

  export interface SeriesSpec {
    label: string;
    stroke: string;
    fill?: string;
    unit?: string;
  }

  let {
    title = '',
    data,
    series,
    height = 190,
  }: {
    title?: string;
    data: uPlot.AlignedData;
    series: SeriesSpec[];
    height?: number;
  } = $props();

  let hostEl = $state<HTMLDivElement | null>(null);
  let plot: uPlot | null = null;
  let resizeObs: ResizeObserver | null = null;

  function buildPlot() {
    if (!hostEl) return;
    if (plot) {
      plot.destroy();
      plot = null;
    }
    const width = Math.max(240, hostEl.clientWidth || 320);
    const isDark = document.documentElement.classList.contains('dark');
    const axisStroke = isDark ? '#94a3b8' : '#64748b';
    const gridStroke = isDark ? 'rgba(148,163,184,0.12)' : 'rgba(15,23,42,0.08)';

    const opts: uPlot.Options = {
      width,
      height,
      cursor: { drag: { x: false, y: false } },
      scales: { x: { time: true } },
      axes: [
        { stroke: axisStroke, grid: { stroke: gridStroke, width: 1 }, ticks: { stroke: gridStroke } },
        { stroke: axisStroke, grid: { stroke: gridStroke, width: 1 }, ticks: { stroke: gridStroke } },
      ],
      series: [
        {},
        ...series.map((s) => ({
          label: s.label,
          stroke: s.stroke,
          fill: s.fill,
          width: 2,
          points: { show: false },
          value: (_u: uPlot, v: number | null) =>
            v === null || v === undefined ? '—' : `${v.toFixed(1)}${s.unit ? ` ${s.unit}` : ''}`,
        })),
      ],
    };

    plot = new uPlot(opts, data, hostEl);
  }

  onMount(() => {
    buildPlot();
    if (hostEl) {
      resizeObs = new ResizeObserver(() => {
        if (plot && hostEl) {
          plot.setSize({ width: Math.max(240, hostEl.clientWidth), height });
        }
      });
      resizeObs.observe(hostEl);
    }
  });

  $effect(() => {
    const d = data;
    if (plot) {
      plot.setData(d);
    }
  });

  onDestroy(() => {
    resizeObs?.disconnect();
    plot?.destroy();
    plot = null;
  });
</script>

<div class="rounded-xl border border-[var(--border)] bg-[var(--card)] p-3">
  {#if title}
    <div class="mb-2 text-xs font-semibold text-[var(--fg)]">{title}</div>
  {/if}
  <div bind:this={hostEl} class="w-full overflow-hidden"></div>
</div>
