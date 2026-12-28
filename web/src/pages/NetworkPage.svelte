<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '../lib/api/client';
  import type { NetworkStatusResponse } from '../lib/api/types';
  import { appStore, formatBytes } from '../lib/stores/app.svelte';
  import Card from '../lib/components/ui/Card.svelte';
  import Badge from '../lib/components/ui/Badge.svelte';
  import Button from '../lib/components/ui/Button.svelte';
  import ConfirmDialog from '../lib/components/ui/ConfirmDialog.svelte';
  import { RefreshCw, ShieldCheck, ExternalLink, AlertTriangle } from 'lucide-svelte';

  let data = $state<NetworkStatusResponse | null>(null);
  let loading = $state(true);
  let busyAction = $state<string | null>(null);
  let stopConfirmOpen = $state(false);
  let authUrl = $state<string | null>(null);

  async function load() {
    try {
      data = await api.networkStatus();
      authUrl = data.overlay.auth_url;
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    } finally {
      loading = false;
    }
  }

  async function runTailscale(
    action: 'start' | 'stop' | 'reconnect' | 'login',
    forceConfirm = false
  ) {
    busyAction = action;
    try {
      const res = await api.tailscaleAction(action, forceConfirm);
      authUrl = res.auth_url;
      stopConfirmOpen = false;
      appStore.toast(res.message, res.ok ? 'success' : 'warn');
      await load();
    } catch (e) {
      if (e instanceof ApiError && e.code === 'remote_lockout_risk') {
        stopConfirmOpen = true;
      } else {
        appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
      }
    } finally {
      busyAction = null;
    }
  }

  onMount(() => {
    void load();
  });
</script>

<div class="space-y-5">
  <div class="flex flex-wrap items-start justify-between gap-3">
    <div>
      <h1 class="text-xl font-bold tracking-tight">{appStore.t.network.title}</h1>
      <p class="mt-0.5 text-xs text-[var(--fg-muted)]">{appStore.t.network.subtitle}</p>
    </div>
    <Button variant="outline" size="sm" onclick={load}>
      <RefreshCw class="h-3.5 w-3.5" />
      {appStore.t.common.refresh}
    </Button>
  </div>

  {#if loading && !data}
    <p class="text-xs text-[var(--fg-muted)]">{appStore.t.common.loading}</p>
  {:else if data}
    <!-- Tailscale Provider Card -->
    <Card title={appStore.t.network.tailscaleTitle}>
      {#snippet actions()}
        <div class="flex flex-wrap gap-1.5">
          {#each data?.supported_providers ?? [] as p (p.id)}
            <Badge tone={p.implemented ? 'info' : 'neutral'}>
              {p.name}{p.implemented ? '' : ' (planned)'}
            </Badge>
          {/each}
        </div>
      {/snippet}

      <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-4 text-xs">
        <div>
          <div class="text-[var(--fg-muted)]">Status / Version</div>
          <div class="mt-1 flex items-center gap-2">
            <Badge
              tone={data.overlay.backend_state === 'Running'
                ? 'success'
                : data.overlay.installed
                  ? 'warn'
                  : 'neutral'}
              dot
            >
              {data.overlay.backend_state}
            </Badge>
            <span class="font-mono">{data.overlay.version ?? '—'}</span>
          </div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">Virtual IP(s)</div>
          <div class="mt-1 font-mono font-semibold">
            {data.overlay.virtual_ips.length ? data.overlay.virtual_ips.join(', ') : '—'}
          </div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">MagicDNS / Tailnet</div>
          <div class="mt-1 truncate font-mono">{data.overlay.magic_dns_name ?? '—'}</div>
          <div class="truncate font-mono text-[11px] text-[var(--fg-muted)]">
            {data.overlay.tailnet_name ?? '—'}
          </div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">Self Node / DERP Home</div>
          <div class="mt-1 font-mono">
            {data.overlay.self_hostname ?? '—'} · {data.overlay.self_relay ?? '—'}
          </div>
        </div>
      </div>

      {#if data.overlay.last_error}
        <div class="mt-3 rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-xs text-amber-700 dark:text-amber-300">
          {data.overlay.last_error}
        </div>
      {/if}

      {#if authUrl}
        <div class="mt-3 flex flex-wrap items-center justify-between gap-2 rounded-lg border border-sky-500/30 bg-sky-500/10 px-3 py-2 text-xs">
          <span class="font-mono break-all">{authUrl}</span>
          <a
            href={authUrl}
            target="_blank"
            rel="noopener noreferrer"
            class="inline-flex items-center gap-1 font-medium text-sky-600 hover:underline dark:text-sky-300"
          >
            Authorize <ExternalLink class="h-3.5 w-3.5" />
          </a>
        </div>
      {/if}

      {#if data.overlay.installed}
        <div class="mt-4 flex flex-wrap gap-2">
          <Button
            variant="primary"
            size="sm"
            loading={busyAction === 'start'}
            onclick={() => runTailscale('start')}
          >
            {appStore.t.network.start}
          </Button>
          <Button
            variant="secondary"
            size="sm"
            loading={busyAction === 'reconnect'}
            onclick={() => runTailscale('reconnect')}
          >
            {appStore.t.network.reconnect}
          </Button>
          <Button
            variant="outline"
            size="sm"
            loading={busyAction === 'login'}
            onclick={() => runTailscale('login')}
          >
            {appStore.t.network.login}
          </Button>
          <Button
            variant="danger"
            size="sm"
            loading={busyAction === 'stop'}
            onclick={() => (stopConfirmOpen = true)}
          >
            {appStore.t.network.stop}
          </Button>
        </div>
      {/if}

      {#if data.overlay.peers.length > 0}
        <div class="mt-5 border-t border-[var(--border)] pt-4">
          <div class="mb-2 text-xs font-semibold">{appStore.t.network.peersTitle}</div>
          <div class="overflow-x-auto">
            <table class="w-full text-left text-xs">
              <thead class="border-b border-[var(--border)] text-[var(--fg-muted)]">
                <tr>
                  <th class="pb-2 pr-4 font-medium">Peer</th>
                  <th class="pb-2 pr-4 font-medium">Virtual IP</th>
                  <th class="pb-2 pr-4 font-medium">Link Mode</th>
                  <th class="pb-2 pr-4 font-medium">Endpoint / DERP</th>
                  <th class="pb-2 font-medium">RX / TX</th>
                </tr>
              </thead>
              <tbody class="divide-y divide-[var(--border)]">
                {#each data.overlay.peers as peer (peer.id)}
                  <tr>
                    <td class="py-2 pr-4">
                      <span class="font-medium">{peer.hostname}</span>
                      {#if peer.online}
                        <span class="ml-1.5 inline-block h-1.5 w-1.5 rounded-full bg-emerald-500"></span>
                      {/if}
                    </td>
                    <td class="py-2 pr-4 font-mono">{peer.ips[0] ?? '—'}</td>
                    <td class="py-2 pr-4">
                      <Badge
                        tone={peer.connection_mode === 'direct'
                          ? 'success'
                          : peer.connection_mode === 'relay'
                            ? 'warn'
                            : 'neutral'}
                      >
                        {peer.connection_mode}
                      </Badge>
                    </td>
                    <td class="py-2 pr-4 font-mono text-[11px] text-[var(--fg-muted)]">
                      {peer.cur_addr ?? (peer.relay ? `DERP:${peer.relay}` : '—')}
                    </td>
                    <td class="py-2 font-mono text-[11px]">
                      {formatBytes(peer.rx_bytes)} / {formatBytes(peer.tx_bytes)}
                    </td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        </div>
      {/if}
    </Card>

    <!-- LAN / UPnP / Management Access Boundary -->
    <div class="grid gap-4 lg:grid-cols-2">
      <Card title={appStore.t.network.lanTitle}>
        <dl class="space-y-2 text-xs">
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">Advertise IP / Offset</dt>
            <dd class="font-mono">{data.lan.advertise_ip} (+{data.lan.port_offset})</dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">mDNS Discovery</dt>
            <dd class="font-mono">{data.lan.mdns_enabled ? 'enabled' : 'disabled'}</dd>
          </div>
          <div class="rounded-lg border border-[var(--border)] bg-[var(--bg-subtle)] p-2.5">
            <div class="mb-1.5 text-[11px] font-medium text-[var(--fg-muted)]">
              Effective Listening Ports
            </div>
            <div class="grid grid-cols-2 gap-x-4 gap-y-1 font-mono text-[11px]">
              <div class="flex justify-between">
                <span class="text-[var(--fg-muted)]">HTTP (Pairing)</span>
                <span class="font-semibold text-sky-600 dark:text-sky-400">TCP {data.lan.ports.http}</span>
              </div>
              <div class="flex justify-between">
                <span class="text-[var(--fg-muted)]">HTTPS (mTLS)</span>
                <span>TCP {data.lan.ports.https}</span>
              </div>
              <div class="flex justify-between">
                <span class="text-[var(--fg-muted)]">RTSP</span>
                <span>{data.lan.ports.rtsp_udp ? 'TCP/UDP' : 'TCP'} {data.lan.ports.rtsp}</span>
              </div>
              <div class="flex justify-between">
                <span class="text-[var(--fg-muted)]">Video</span>
                <span>UDP {data.lan.ports.video}</span>
              </div>
              <div class="flex justify-between">
                <span class="text-[var(--fg-muted)]">Control</span>
                <span>UDP {data.lan.ports.control}</span>
              </div>
              <div class="flex justify-between">
                <span class="text-[var(--fg-muted)]">Audio</span>
                <span>UDP {data.lan.ports.audio}</span>
              </div>
            </div>
          </div>
          <div class="flex justify-between border-t border-[var(--border)] pt-2">
            <dt class="text-[var(--fg-muted)]">UPnP IGD State</dt>
            <dd><Badge tone={data.upnp.state === 'mapped' ? 'success' : 'neutral'}>{data.upnp.state}</Badge></dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">WAN IP / Classification</dt>
            <dd class="font-mono">
              {data.upnp.wan_ip ?? '—'} {data.upnp.wan_ip_kind ? `(${data.upnp.wan_ip_kind})` : ''}
            </dd>
          </div>
        </dl>
      </Card>

      <Card title={appStore.t.network.mgmtPolicyTitle}>
        <div class="mb-3 flex flex-wrap gap-2">
          <Badge tone="success">
            <ShieldCheck class="h-3 w-3" /> {appStore.t.network.noUpnpBadge}
          </Badge>
          {#if data.management_access.caller_via_tailscale}
            <Badge tone="info">Connected via Tailscale</Badge>
          {/if}
        </div>
        <dl class="space-y-2 text-xs">
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">Listen Address</dt>
            <dd class="font-mono">
              {data.management_access.bind_addr}:{data.management_access.port} ({data.management_access.tls_enabled
                ? 'HTTPS'
                : 'HTTP'})
            </dd>
          </div>
          <div class="flex justify-between">
            <dt class="text-[var(--fg-muted)]">Your Client IP</dt>
            <dd class="font-mono">{data.management_access.caller_ip}</dd>
          </div>
          <div>
            <dt class="text-[var(--fg-muted)]">Allowed CIDRs</dt>
            <dd class="mt-1 flex flex-wrap gap-1">
              {#each data.management_access.allowed_cidrs as cidr (cidr)}
                <span class="rounded bg-[var(--bg-subtle)] px-1.5 py-0.5 font-mono text-[11px]">{cidr}</span>
              {/each}
            </dd>
          </div>
        </dl>
        {#if !data.management_access.tls_enabled}
          <div class="mt-3 flex items-start gap-2 rounded-lg bg-[var(--bg-subtle)] p-2.5 text-[11px] text-[var(--fg-muted)]">
            <AlertTriangle class="mt-0.5 h-3.5 w-3.5 shrink-0 text-amber-500" />
            <span>
              LAN HTTP works with MSE preview. For Tailscale HTTPS / secure context, enable
              <code class="font-mono">web_console.tls_enabled = true</code> or use
              <code class="font-mono">tailscale serve</code>.
            </span>
          </div>
        {/if}
      </Card>
    </div>
  {/if}
</div>

<ConfirmDialog
  open={stopConfirmOpen}
  title={data?.management_access.caller_via_tailscale
    ? appStore.t.network.remoteLockoutTitle
    : appStore.t.network.stop}
  description={data?.management_access.caller_via_tailscale
    ? appStore.t.network.remoteLockoutDesc
    : 'Stop Tailscale tunnel on this device?'}
  loading={busyAction === 'stop'}
  onconfirm={() => runTailscale('stop', true)}
  oncancel={() => (stopConfirmOpen = false)}
/>
