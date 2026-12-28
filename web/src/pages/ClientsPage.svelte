<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '../lib/api/client';
  import type { ClientsResponse, PairedClientItem } from '../lib/api/types';
  import { appStore, formatTimestamp, formatUptime } from '../lib/stores/app.svelte';
  import Card from '../lib/components/ui/Card.svelte';
  import Badge from '../lib/components/ui/Badge.svelte';
  import Button from '../lib/components/ui/Button.svelte';
  import ConfirmDialog from '../lib/components/ui/ConfirmDialog.svelte';
  import { Copy, KeyRound, RefreshCw, Shield, Trash2, XCircle, Zap } from 'lucide-svelte';

  let data = $state<ClientsResponse | null>(null);
  let loading = $state(true);
  let pinInput = $state('');
  let submittingPin = $state(false);
  let bitrateInput = $state(15000);
  let confirmClearOpen = $state(false);
  let confirmTermOpen = $state(false);
  let revokeTarget = $state<PairedClientItem | null>(null);
  let actionBusy = $state(false);

  const pendingPin = $derived(
    appStore.liveState !== null
      ? appStore.liveState.pending_pin_request
      : (data?.pending_pin_request ?? null)
  );
  const activeSession = $derived(
    appStore.liveState !== null
      ? appStore.liveState.active_session
      : (data?.active_session ?? null)
  );
  const conn = $derived(data?.connection ?? null);
  const pairingTargets = $derived.by(() => {
    if (!conn) return [];
    const list: { label: 'LAN' | 'Tailscale' | 'UPnP WAN'; hostPort: string }[] = [
      { label: 'LAN', hostPort: `${conn.lan_ip}:${conn.ports.http}` },
    ];
    if (conn.tailscale_ip) {
      list.push({ label: 'Tailscale', hostPort: `${conn.tailscale_ip}:${conn.ports.http}` });
    }
    if (conn.wan_ip) {
      list.push({ label: 'UPnP WAN', hostPort: `${conn.wan_ip}:${conn.ports.http}` });
    }
    return list;
  });

  async function load() {
    try {
      data = await api.clients();
      if (data.active_session?.negotiated?.bitrate_kbps) {
        bitrateInput = data.active_session.negotiated.bitrate_kbps;
      }
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    } finally {
      loading = false;
    }
  }

  async function submitPin(ev: SubmitEvent) {
    ev.preventDefault();
    const clean = pinInput.trim();
    if (!/^\d{4}$/.test(clean)) {
      appStore.toast('PIN must be 4 numeric digits', 'warn');
      return;
    }
    submittingPin = true;
    try {
      await api.submitPin(clean);
      pinInput = '';
      appStore.toast('PIN submitted to GameStream pairing engine', 'success');
      window.setTimeout(load, 1000);
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    } finally {
      submittingPin = false;
    }
  }

  async function cancelPin() {
    try {
      await api.cancelPin();
      appStore.toast('Pending pairing request cancelled', 'info');
      await load();
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    }
  }

  async function confirmRevoke() {
    if (!revokeTarget) return;
    actionBusy = true;
    try {
      await api.revokeClient(revokeTarget.cert_fingerprint);
      appStore.toast(`Revoked ${revokeTarget.name}`, 'success');
      revokeTarget = null;
      await load();
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    } finally {
      actionBusy = false;
    }
  }

  async function confirmClearAll() {
    actionBusy = true;
    try {
      await api.clearClients();
      confirmClearOpen = false;
      appStore.toast('All paired clients cleared', 'success');
      await load();
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    } finally {
      actionBusy = false;
    }
  }

  async function confirmTerminate() {
    actionBusy = true;
    try {
      await api.terminateSession();
      confirmTermOpen = false;
      appStore.toast('Active streaming session terminated', 'info');
      await load();
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    } finally {
      actionBusy = false;
    }
  }

  async function requestIdr() {
    try {
      const res = await api.requestIdr();
      appStore.toast(res.queued ? 'IDR keyframe requested' : 'No active pipeline', 'info');
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    }
  }

  async function updateBitrate() {
    try {
      const res = await api.setSessionBitrate(Number(bitrateInput));
      appStore.toast(
        res.queued ? `Updated live bitrate to ${res.bitrate_kbps} kbps` : 'No active pipeline',
        'success'
      );
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    }
  }

  async function copyText(val: string) {
    try {
      await navigator.clipboard.writeText(val);
      appStore.toast(`${appStore.t.common.copied}: ${val}`, 'success');
    } catch {
      appStore.toast(val, 'info');
    }
  }

  onMount(() => {
    void load();
  });
</script>

<div class="space-y-5">
  <div class="flex flex-wrap items-start justify-between gap-3">
    <div>
      <h1 class="text-xl font-bold tracking-tight">{appStore.t.clients.title}</h1>
      <p class="mt-0.5 text-xs text-[var(--fg-muted)]">{appStore.t.clients.subtitle}</p>
    </div>
    <Button variant="outline" size="sm" onclick={load}>
      <RefreshCw class="h-3.5 w-3.5" />
      {appStore.t.common.refresh}
    </Button>
  </div>

  <!-- PIN Pairing Card -->
  <Card
    title={pendingPin ? appStore.t.clients.pendingPinTitle : 'Moonlight / VoidLink PIN'}
    subtitle={pendingPin
      ? `${pendingPin.device_name} (${pendingPin.client_ip ?? pendingPin.unique_id}) · ${pendingPin.remaining_secs}s`
      : 'Initiate pairing in Moonlight / VoidLink and enter the 4-digit PIN here.'}
    className={pendingPin ? 'border-amber-500/50 ring-1 ring-amber-500/30' : ''}
  >
    <form class="flex flex-wrap items-center gap-2.5" onsubmit={submitPin}>
      <div class="relative flex-1 min-w-[200px] max-w-xs">
        <KeyRound class="pointer-events-none absolute top-2.5 left-3 h-4 w-4 text-[var(--fg-muted)]" />
        <input
          type="text"
          inputmode="numeric"
          maxlength="4"
          bind:value={pinInput}
          placeholder={appStore.t.clients.pinPlaceholder}
          class="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] py-2 pr-3 pl-9 font-mono text-sm tracking-widest focus:border-sky-500 focus:outline-none focus:ring-2 focus:ring-[var(--ring)]"
        />
      </div>
      <Button type="submit" variant="primary" loading={submittingPin}>
        {appStore.t.clients.submitPin}
      </Button>
      {#if pendingPin}
        <Button variant="outline" onclick={cancelPin}>
          {appStore.t.clients.cancelPin}
        </Button>
      {/if}
    </form>
  </Card>

  <!-- Pairing Addresses & Effective Listening Port List -->
  {#if conn}
    <Card
      title={appStore.t.clients.portsTitle}
      subtitle={`${appStore.t.clients.portsSubtitle} · ${conn.hostname}${conn.port_offset > 0 ? ` (port_offset +${conn.port_offset})` : ''}`}
    >
      <!-- Ready-to-copy Moonlight host addresses -->
      <div class="mb-4">
        <div class="mb-2 text-xs font-medium text-[var(--fg-muted)]">
          {appStore.t.clients.pairingAddrLabel}
        </div>
        <div class="flex flex-wrap gap-2">
          {#each pairingTargets as target (`${target.label}-${target.hostPort}`)}
            <button
              type="button"
              onclick={() => copyText(target.hostPort)}
              class="inline-flex cursor-pointer items-center gap-2 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-subtle)] px-3 py-1.5 text-xs transition-colors hover:border-sky-500/60"
            >
              <Badge tone={target.label === 'LAN' ? 'success' : target.label === 'Tailscale' ? 'info' : 'warn'}>
                {target.label}
              </Badge>
              <span class="font-mono font-semibold">{target.hostPort}</span>
              <Copy class="h-3.5 w-3.5 text-[var(--fg-muted)]" />
            </button>
          {/each}
        </div>
      </div>

      <!-- Full effective port list -->
      <div class="overflow-x-auto">
        <table class="w-full text-left text-xs">
          <thead class="border-b border-[var(--border)] text-[var(--fg-muted)]">
            <tr>
              <th class="pb-2 pr-4 font-medium">Service</th>
              <th class="pb-2 pr-4 font-medium">Protocol</th>
              <th class="pb-2 pr-4 font-medium">Port</th>
              <th class="pb-2 font-medium">Purpose</th>
            </tr>
          </thead>
          <tbody class="divide-y divide-[var(--border)]">
            <tr>
              <td class="py-2 pr-4 font-medium">GameStream HTTP</td>
              <td class="py-2 pr-4 font-mono">TCP</td>
              <td class="py-2 pr-4 font-mono font-semibold text-sky-600 dark:text-sky-400">{conn.ports.http}</td>
              <td class="py-2">
                <Badge tone="info">{appStore.t.clients.pairingPortBadge}</Badge>
              </td>
            </tr>
            <tr>
              <td class="py-2 pr-4 font-medium">GameStream HTTPS (mTLS)</td>
              <td class="py-2 pr-4 font-mono">TCP</td>
              <td class="py-2 pr-4 font-mono font-semibold">{conn.ports.https}</td>
              <td class="py-2 text-[var(--fg-muted)]">Paired client control &amp; app launch</td>
            </tr>
            <tr>
              <td class="py-2 pr-4 font-medium">RTSP Negotiation</td>
              <td class="py-2 pr-4 font-mono">{conn.ports.rtsp_udp ? 'TCP / UDP' : 'TCP'}</td>
              <td class="py-2 pr-4 font-mono font-semibold">{conn.ports.rtsp}</td>
              <td class="py-2 text-[var(--fg-muted)]">Session DESCRIBE / SETUP / ANNOUNCE / PLAY</td>
            </tr>
            <tr>
              <td class="py-2 pr-4 font-medium">Video Stream</td>
              <td class="py-2 pr-4 font-mono">UDP</td>
              <td class="py-2 pr-4 font-mono font-semibold">{conn.ports.video}</td>
              <td class="py-2 text-[var(--fg-muted)]">H.264 / H.265 RTP + FEC video packets</td>
            </tr>
            <tr>
              <td class="py-2 pr-4 font-medium">Control &amp; Gamepad</td>
              <td class="py-2 pr-4 font-mono">UDP</td>
              <td class="py-2 pr-4 font-mono font-semibold">{conn.ports.control}</td>
              <td class="py-2 text-[var(--fg-muted)]">ENet controller input &amp; IDR / keepalive</td>
            </tr>
            <tr>
              <td class="py-2 pr-4 font-medium">Audio Stream</td>
              <td class="py-2 pr-4 font-mono">UDP</td>
              <td class="py-2 pr-4 font-mono font-semibold">{conn.ports.audio}</td>
              <td class="py-2 text-[var(--fg-muted)]">Opus RTP + FEC audio packets</td>
            </tr>
            <tr>
              <td class="py-2 pr-4 font-medium">Web Console</td>
              <td class="py-2 pr-4 font-mono">TCP</td>
              <td class="py-2 pr-4 font-mono font-semibold">{conn.ports.web_console}</td>
              <td class="py-2 text-[var(--fg-muted)]">Management UI (LAN / Tailscale only, never UPnP)</td>
            </tr>
          </tbody>
        </table>
      </div>
    </Card>
  {/if}

  <!-- Active Session -->
  <Card title={appStore.t.clients.activeSessionTitle}>
    {#snippet actions()}
      {#if activeSession}
        <Button variant="outline" size="sm" onclick={requestIdr}>
          <Zap class="h-3.5 w-3.5" />
          {appStore.t.clients.requestIdr}
        </Button>
        <Button variant="danger" size="sm" onclick={() => (confirmTermOpen = true)}>
          <XCircle class="h-3.5 w-3.5" />
          {appStore.t.clients.terminateSession}
        </Button>
      {/if}
    {/snippet}

    {#if activeSession}
      <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-4 text-xs">
        <div>
          <div class="text-[var(--fg-muted)]">Client / IP</div>
          <div class="mt-1 font-mono font-semibold">{activeSession.client_unique_id}</div>
          <div class="font-mono text-[var(--fg-muted)]">{activeSession.client_ip ?? '—'}</div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">Video Stream</div>
          <div class="mt-1 font-mono font-semibold">
            {#if activeSession.negotiated}
              {activeSession.negotiated.width}x{activeSession.negotiated.height} @ {activeSession.negotiated.fps}fps
            {:else}
              {activeSession.requested_width}x{activeSession.requested_height} @ {activeSession.requested_fps}fps
            {/if}
          </div>
          <div class="font-mono text-[var(--fg-muted)]">
            {activeSession.negotiated?.codec.toUpperCase() ?? '—'} ·
            {activeSession.negotiated ? `${(activeSession.negotiated.bitrate_kbps / 1000).toFixed(1)} Mbps` : '—'}
          </div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">Encryption</div>
          <div class="mt-1 flex flex-wrap gap-1">
            {#if activeSession.negotiated}
              <Badge tone={activeSession.negotiated.video_encrypted ? 'success' : 'warn'}>
                <Shield class="h-3 w-3" /> {appStore.t.clients.encVideo}
              </Badge>
              <Badge tone={activeSession.negotiated.audio_encrypted ? 'success' : 'neutral'}>
                {appStore.t.clients.encAudio}
              </Badge>
              <Badge tone={activeSession.negotiated.control_encrypted ? 'success' : 'neutral'}>
                {appStore.t.clients.encControl}
              </Badge>
            {:else}
              <Badge tone="neutral">—</Badge>
            {/if}
          </div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">Duration / Phase</div>
          <div class="mt-1 flex items-center gap-2">
            <Badge tone="info" dot>{activeSession.phase}</Badge>
            <span class="font-mono">{formatUptime(activeSession.elapsed_secs)}</span>
          </div>
          <div class="mt-2 flex items-center gap-1.5">
            <input
              type="number"
              min="1000"
              max="50000"
              step="500"
              bind:value={bitrateInput}
              class="w-24 rounded border border-[var(--border-strong)] bg-[var(--bg)] px-2 py-1 font-mono text-xs"
            />
            <Button variant="secondary" size="sm" onclick={updateBitrate}>kbps</Button>
          </div>
        </div>
      </div>
    {:else}
      <p class="text-xs text-[var(--fg-muted)]">{appStore.t.overview.noActiveSession}</p>
    {/if}
  </Card>

  <!-- Paired Clients List -->
  <Card title={appStore.t.clients.pairedListTitle}>
    {#snippet actions()}
      {#if data && data.clients.length > 0}
        <Button variant="outline" size="sm" onclick={() => (confirmClearOpen = true)}>
          <Trash2 class="h-3.5 w-3.5 text-rose-500" />
          {appStore.t.clients.clearAll}
        </Button>
      {/if}
    {/snippet}

    {#if loading && !data}
      <p class="text-xs text-[var(--fg-muted)]">{appStore.t.common.loading}</p>
    {:else if !data || data.clients.length === 0}
      <p class="text-xs text-[var(--fg-muted)]">{appStore.t.clients.noPaired}</p>
    {:else}
      <div class="overflow-x-auto">
        <table class="w-full text-left text-xs">
          <thead class="border-b border-[var(--border)] text-[var(--fg-muted)]">
            <tr>
              <th class="pb-2 pr-4 font-medium">Name / Unique ID</th>
              <th class="pb-2 pr-4 font-medium">Status</th>
              <th class="pb-2 pr-4 font-medium">Cert Fingerprint</th>
              <th class="pb-2 pr-4 font-medium">Paired At</th>
              <th class="pb-2 pr-4 font-medium">Last Connected</th>
              <th class="pb-2 text-right font-medium">Action</th>
            </tr>
          </thead>
          <tbody class="divide-y divide-[var(--border)]">
            {#each data.clients as c (c.cert_fingerprint)}
              <tr>
                <td class="py-2.5 pr-4">
                  <div class="font-medium text-[var(--fg)]">{c.name}</div>
                  <div class="font-mono text-[11px] text-[var(--fg-muted)]">{c.unique_id}</div>
                </td>
                <td class="py-2.5 pr-4">
                  <Badge
                    tone={c.status === 'streaming'
                      ? 'info'
                      : c.status === 'connected'
                        ? 'success'
                        : 'neutral'}
                    dot
                  >
                    {c.status}
                  </Badge>
                </td>
                <td class="py-2.5 pr-4 font-mono text-[11px] text-[var(--fg-muted)]">
                  {c.cert_fingerprint.slice(0, 16)}…
                </td>
                <td class="py-2.5 pr-4 font-mono text-[11px]">{formatTimestamp(c.paired_at_unix)}</td>
                <td class="py-2.5 pr-4 font-mono text-[11px]">
                  {formatTimestamp(c.last_connected_at_unix)}
                </td>
                <td class="py-2.5 text-right">
                  <Button variant="ghost" size="sm" onclick={() => (revokeTarget = c)}>
                    {appStore.t.clients.revoke}
                  </Button>
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </Card>
</div>

<ConfirmDialog
  open={Boolean(revokeTarget)}
  title={appStore.t.clients.revoke}
  description={`Revoke paired client "${revokeTarget?.name ?? ''}"? Any active stream for this client will also be stopped.`}
  loading={actionBusy}
  onconfirm={confirmRevoke}
  oncancel={() => (revokeTarget = null)}
/>

<ConfirmDialog
  open={confirmClearOpen}
  title={appStore.t.clients.clearAll}
  description={appStore.t.clients.clearAllConfirm}
  loading={actionBusy}
  onconfirm={confirmClearAll}
  oncancel={() => (confirmClearOpen = false)}
/>

<ConfirmDialog
  open={confirmTermOpen}
  title={appStore.t.clients.terminateSession}
  description={appStore.t.clients.terminateConfirm}
  loading={actionBusy}
  onconfirm={confirmTerminate}
  oncancel={() => (confirmTermOpen = false)}
/>
