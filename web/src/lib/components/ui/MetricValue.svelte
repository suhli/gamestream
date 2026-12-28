<script lang="ts">
  import type { MetricDatum } from '../../api/types';
  import { appStore } from '../../stores/app.svelte';
  import Badge from './Badge.svelte';

  let {
    datum,
    decimals = 1,
    formatter,
  }: {
    datum: MetricDatum<number> | null | undefined;
    decimals?: number;
    formatter?: (v: number) => string;
  } = $props();

  const text = $derived.by(() => {
    if (!datum || datum.value === null || datum.value === undefined) {
      return appStore.t.common.unavailable;
    }
    if (formatter) return formatter(datum.value);
    const num = Number.isInteger(datum.value) ? String(datum.value) : datum.value.toFixed(decimals);
    return datum.unit ? `${num} ${datum.unit}` : num;
  });

  const badgeTone = $derived(
    !datum || datum.provenance === 'unavailable'
      ? 'neutral'
      : datum.provenance === 'estimated'
        ? 'warn'
        : 'success'
  );

  const badgeText = $derived(
    !datum || datum.provenance === 'unavailable'
      ? appStore.t.common.unavailable
      : datum.provenance === 'estimated'
        ? appStore.t.common.estimated
        : appStore.t.common.measured
  );
</script>

<div class="flex flex-wrap items-center gap-2">
  <span class="font-mono text-sm font-semibold text-[var(--fg)]">{text}</span>
  <Badge tone={badgeTone} title={datum?.note ?? ''}>{badgeText}</Badge>
</div>
