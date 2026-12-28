<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '../lib/api/client';
  import type { DiscoveredBeacon, Esp32StatusSnapshot, UsbGadgetStatus } from '../lib/api/types';
  import { appStore, formatTimestamp, formatUptime } from '../lib/stores/app.svelte';
  import Card from '../lib/components/ui/Card.svelte';
  import Badge from '../lib/components/ui/Badge.svelte';
  import Button from '../lib/components/ui/Button.svelte';
  import ConfirmDialog from '../lib/components/ui/ConfirmDialog.svelte';
  import { Power, Search, Radio, RefreshCw, Unlink, RotateCw, AlertTriangle } from 'lucide-svelte';

  let esp32 = $state<Esp32StatusSnapshot | null>(null);
  let usb = $state<UsbGadgetStatus | null>(null);
  let beacons = $state<DiscoveredBeacon[]>([]);
  let manualHost = $state('');
  let manualPort = $state(80);
  let busyDiscover = $state(false);
  let busyWake = $state(false);
  let busyLearn = $state(false);
  let busyPair = $state(false);
  let busyTapCfg = $state(false);
  let busyHid = $state<string | null>(null);
  let unpairOpen = $state(false);
  let rebootOpen = $state(false);

  const liveEsp32 = $derived(appStore.liveState?.esp32 ?? esp32);

  async function load(refresh = true) {
    try {
      const [e, sys] = await Promise.all([api.esp32Status(refresh), api.systemStatus()]);
      esp32 = e;
      usb = sys.usb_gadget;
    } catch (err) {
      appStore.toast(err instanceof ApiError ? err.message : String(err), 'error');
    }
  }

  async function discover() {
    busyDiscover = true;
    try {
      const res = await api.esp32Discover();
      beacons = res.beacons;
      esp32 = res.status;
      appStore.toast(
        res.beacons.length > 0
          ? `Discovered ${res.beacons.length} ESP32 beacon(s)`
          : 'No ESP32 beacons replied within timeout',
        res.beacons.length > 0 ? 'success' : 'warn'
      );
    } catch (err) {
      appStore.toast(err instanceof ApiError ? err.message : String(err), 'error');
    } finally {
      busyDiscover = false;
    }
  }

  async function pairTarget(host: string, port = 80) {
    if (!host.trim()) return;
    busyPair = true;
    try {
      esp32 = await api.esp32Pair(host.trim(), port);
      manualHost = '';
      appStore.toast('Paired with ESP32 BLE waker', 'success');
    } catch (err) {
      appStore.toast(err instanceof ApiError ? err.message : String(err), 'error');
    } finally {
      busyPair = false;
    }
  }

  async function triggerWake() {
    busyWake = true;
    try {
      const res = await api.esp32Wake();
      appStore.toast(res.message, 'info');
      window.setTimeout(() => void load(true), 2500);
    } catch (err) {
      appStore.toast(err instanceof ApiError ? err.message : String(err), 'error');
    } finally {
      busyWake = false;
    }
  }

  async function startLearn() {
    busyLearn = true;
    try {
      const res = await api.esp32Learn(30);
      appStore.toast(res.message, 'info');
    } catch (err) {
      appStore.toast(err instanceof ApiError ? err.message : String(err), 'error');
    } finally {
      busyLearn = false;
    }
  }

  async function setWakePostTap(mode: 'none' | 'once' | 'triple') {
    busyTapCfg = true;
    try {
      const res = await api.esp32SetWakeConfig({ wake_post_tap: mode });
      if (esp32) {
        esp32 = {
          ...esp32,
          wake_post_tap: res.wake_post_tap,
          wake_claim_extra_tap: res.wake_claim_extra_tap,
        };
      }
      appStore.toast(
        `Post-wake A tap set to "${res.wake_post_tap}"${res.persisted ? ' (saved)' : ''}`,
        'success'
      );
    } catch (err) {
      appStore.toast(err instanceof ApiError ? err.message : String(err), 'error');
    } finally {
      busyTapCfg = false;
    }
  }

  async function setWakeClaimExtraTap(enabled: boolean) {
    busyTapCfg = true;
    try {
      const res = await api.esp32SetWakeConfig({ wake_claim_extra_tap: enabled });
      if (esp32) {
        esp32 = {
          ...esp32,
          wake_post_tap: res.wake_post_tap,
          wake_claim_extra_tap: res.wake_claim_extra_tap,
        };
      }
      appStore.toast(
        `Fresh-connect +1 claim tap ${res.wake_claim_extra_tap ? 'enabled' : 'disabled'}${res.persisted ? ' (saved)' : ''}`,
        'success'
      );
    } catch (err) {
      appStore.toast(err instanceof ApiError ? err.message : String(err), 'error');
    } finally {
      busyTapCfg = false;
    }
  }

  async function sendHidAction(action: 'a' | 'unlock' | 'home') {
    busyHid = action;
    try {
      const res = await api.esp32HidAction(action);
      appStore.toast(res.message, 'success');
    } catch (err) {
      appStore.toast(err instanceof ApiError ? err.message : String(err), 'error');
    } finally {
      busyHid = null;
    }
  }

  async function confirmUnpair() {
    try {
      esp32 = await api.esp32Unpair();
      unpairOpen = false;
      appStore.toast('ESP32 unpaired', 'info');
    } catch (err) {
      appStore.toast(err instanceof ApiError ? err.message : String(err), 'error');
    }
  }

  async function confirmRebootEsp32() {
    try {
      const res = await api.esp32Reboot();
      rebootOpen = false;
      appStore.toast(res.message, 'success');
    } catch (err) {
      rebootOpen = false;
      appStore.toast(err instanceof ApiError ? err.message : String(err), 'warn');
    }
  }

  onMount(() => {
    void load(true);
  });
</script>

<div class="space-y-5">
  <div class="flex flex-wrap items-start justify-between gap-3">
    <div>
      <h1 class="text-xl font-bold tracking-tight">{appStore.t.devices.title}</h1>
      <p class="mt-0.5 text-xs text-[var(--fg-muted)]">{appStore.t.devices.subtitle}</p>
    </div>
    <Button variant="outline" size="sm" onclick={() => load(true)}>
      <RefreshCw class="h-3.5 w-3.5" />
      {appStore.t.common.refresh}
    </Button>
  </div>

  <!-- ESP32 BLE Wake Card -->
  <Card title={appStore.t.devices.esp32Title}>
    {#snippet actions()}
      <Button variant="outline" size="sm" loading={busyDiscover} onclick={discover}>
        <Search class="h-3.5 w-3.5" />
        {appStore.t.devices.rediscover}
      </Button>
      {#if liveEsp32?.paired}
        <Button variant="primary" size="sm" loading={busyWake} onclick={triggerWake}>
          <Power class="h-3.5 w-3.5" />
          {appStore.t.devices.wakeBtn}
        </Button>
      {/if}
    {/snippet}

    {#if liveEsp32?.stale && liveEsp32.paired}
      <div class="mb-4 flex items-center gap-2 rounded-lg border border-amber-500/35 bg-amber-500/10 px-3 py-2 text-xs text-amber-700 dark:text-amber-300">
        <AlertTriangle class="h-4 w-4 shrink-0" />
        <span>{appStore.t.devices.staleWarn}</span>
      </div>
    {/if}

    {#if liveEsp32}
      <div class="grid gap-4 sm:grid-cols-2 lg:grid-cols-4 text-xs">
        <div class="space-y-1">
          <div class="text-[var(--fg-muted)]">State / IP</div>
          <div class="flex items-center gap-2">
            <Badge
              tone={liveEsp32.state === 'online'
                ? 'success'
                : liveEsp32.state === 'discovering'
                  ? 'info'
                  : liveEsp32.state === 'offline'
                    ? 'danger'
                    : 'neutral'}
              dot
            >
              {liveEsp32.state}
            </Badge>
            <span class="font-mono">{liveEsp32.ip ?? '—'}</span>
          </div>
          <div class="font-mono text-[11px] text-[var(--fg-muted)]">
            ID: {liveEsp32.device_id ?? '—'}
          </div>
        </div>

        <div class="space-y-1">
          <div class="text-[var(--fg-muted)]">Wi-Fi / Uptime / Firmware</div>
          <div class="font-mono">
            {liveEsp32.ssid ?? '—'} · {liveEsp32.rssi_dbm !== null ? `${liveEsp32.rssi_dbm} dBm` : '—'}
          </div>
          <div class="font-mono text-[11px] text-[var(--fg-muted)]">
            Up: {formatUptime(liveEsp32.uptime_secs)} · FW: {liveEsp32.firmware_version ?? appStore.t.common.unavailable}
          </div>
        </div>

        <div class="space-y-1">
          <div class="text-[var(--fg-muted)]">BLE / Learned Controller</div>
          <div class="flex items-center gap-1.5">
            <Badge tone={liveEsp32.learned ? 'success' : 'warn'}>{liveEsp32.ble_state}</Badge>
          </div>
          <div class="font-mono text-[11px] text-[var(--fg-muted)]">
            MAC: {liveEsp32.controller_mac ?? '—'}
          </div>
        </div>

        <div class="space-y-1">
          <div class="text-[var(--fg-muted)]">Heartbeat / Power Health</div>
          <div class="font-mono text-[11px]">{formatTimestamp(liveEsp32.last_heartbeat_unix)}</div>
          <div class="font-mono text-[11px] text-[var(--fg-muted)]">
            Reset: {liveEsp32.reset_reason ?? appStore.t.common.unavailable} · BOD:
            {liveEsp32.brownout_count ?? appStore.t.common.unavailable}
          </div>
        </div>
      </div>

      <!-- Post-Wake Automatic A-Button Tap Policy -->
      <div class="mt-4 rounded-lg border border-[var(--border)] bg-[var(--card)] p-3 text-xs">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div>
            <div class="font-medium text-[var(--fg)]">{appStore.t.devices.wakePostTapLabel}</div>
            <p class="mt-0.5 text-[11px] text-[var(--fg-muted)]">{appStore.t.devices.wakePostTapHint}</p>
          </div>
          <div class="inline-flex rounded-lg border border-[var(--border)] bg-[var(--bg-subtle)] p-0.5">
            {#each ([
              { id: 'none', label: appStore.t.devices.wakeTapNone },
              { id: 'once', label: appStore.t.devices.wakeTapOnce },
              { id: 'triple', label: appStore.t.devices.wakeTapTriple },
            ] as const) as opt (opt.id)}
              <button
                type="button"
                disabled={busyTapCfg}
                onclick={() => setWakePostTap(opt.id)}
                class="cursor-pointer rounded-md px-2.5 py-1 text-xs font-medium transition-colors disabled:opacity-50 {(liveEsp32.wake_post_tap ?? 'once') === opt.id
                  ? 'bg-sky-600 text-white'
                  : 'text-[var(--fg-muted)] hover:text-[var(--fg)]'}"
              >
                {opt.label}
              </button>
            {/each}
          </div>
        </div>

        <label
          class="mt-3 flex items-start gap-2.5 border-t border-[var(--border)] pt-2.5 cursor-pointer {(liveEsp32.wake_post_tap ?? 'once') === 'none'
            ? 'opacity-50'
            : ''}"
        >
          <input
            type="checkbox"
            class="mt-0.5"
            disabled={busyTapCfg || (liveEsp32.wake_post_tap ?? 'once') === 'none'}
            checked={liveEsp32.wake_claim_extra_tap ?? true}
            onchange={(e) => setWakeClaimExtraTap((e.currentTarget as HTMLInputElement).checked)}
          />
          <div>
            <div class="font-medium text-[var(--fg)]">{appStore.t.devices.wakeClaimExtraLabel}</div>
            <p class="mt-0.5 text-[11px] text-[var(--fg-muted)]">{appStore.t.devices.wakeClaimExtraHint}</p>
          </div>
        </label>
      </div>

      <!-- Wake Request State & HDMI Verification -->
      <div class="mt-4 rounded-lg border border-[var(--border)] bg-[var(--bg-subtle)] p-3 text-xs">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <span class="font-medium">Wake Status</span>
          <Badge
            tone={liveEsp32.wake_status.state === 'verified_hdmi_active'
              ? 'success'
              : liveEsp32.wake_status.state === 'failed'
                ? 'danger'
                : liveEsp32.wake_status.state === 'sent_verifying_hdmi'
                  ? 'info'
                  : 'neutral'}
          >
            {liveEsp32.wake_status.state}
          </Badge>
        </div>
        <p class="mt-1.5 text-[var(--fg)]">{liveEsp32.wake_status.message}</p>
        {#if liveEsp32.wake_status.error}
          <p class="mt-1 font-mono text-rose-500">{liveEsp32.wake_status.error}</p>
        {/if}
        <p class="mt-2 text-[11px] text-[var(--fg-muted)]">{appStore.t.devices.wakeVerifyNote}</p>
      </div>

      <!-- Secondary ESP32 actions -->
      {#if liveEsp32.paired}
        <div class="mt-4 flex flex-wrap gap-2">
          <Button variant="secondary" size="sm" loading={busyLearn} onclick={startLearn}>
            <Radio class="h-3.5 w-3.5" />
            {appStore.t.devices.learnBtn}
          </Button>
          <Button variant="outline" size="sm" onclick={() => (rebootOpen = true)}>
            <RotateCw class="h-3.5 w-3.5" />
            {appStore.t.devices.rebootEsp32}
          </Button>
          <Button variant="ghost" size="sm" onclick={() => (unpairOpen = true)}>
            <Unlink class="h-3.5 w-3.5 text-rose-500" />
            {appStore.t.devices.unpairBtn}
          </Button>
        </div>
      {:else}
        <div class="mt-4 space-y-3 border-t border-[var(--border)] pt-4">
          <div class="flex flex-wrap items-center gap-2">
            <input
              type="text"
              placeholder="ESP32 IP (e.g. 192.168.1.88)"
              bind:value={manualHost}
              class="w-56 rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-3 py-1.5 font-mono text-xs"
            />
            <input
              type="number"
              bind:value={manualPort}
              class="w-20 rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2 py-1.5 font-mono text-xs"
            />
            <Button
              variant="primary"
              size="sm"
              loading={busyPair}
              onclick={() => pairTarget(manualHost, manualPort)}
            >
              {appStore.t.devices.pairBtn}
            </Button>
          </div>
        </div>
      {/if}

      {#if beacons.length > 0}
        <div class="mt-4 border-t border-[var(--border)] pt-3">
          <div class="mb-2 text-xs font-medium">Discovered LAN Beacons</div>
          <div class="space-y-1.5">
            {#each beacons as b (`${b.id}-${b.ip}`)}
              <div class="flex items-center justify-between rounded-lg border border-[var(--border)] px-3 py-2 text-xs">
                <div class="font-mono">
                  {b.ip}:{b.port} · {b.id}
                </div>
                <Button size="sm" variant="primary" loading={busyPair} onclick={() => pairTarget(b.ip, b.port)}>
                  {appStore.t.devices.pairBtn}
                </Button>
              </div>
            {/each}
          </div>
        </div>
      {/if}
    {/if}
  </Card>

  <!-- USB HID Gadget Status -->
  <Card title={appStore.t.devices.usbGadgetTitle}>
    {#if usb}
      <div class="grid gap-3 sm:grid-cols-2 lg:grid-cols-4 text-xs">
        <div>
          <div class="text-[var(--fg-muted)]">Input Sink</div>
          <div class="mt-1 font-mono font-semibold">{usb.configured_sink}</div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">HID Device</div>
          <div class="mt-1 flex items-center gap-1.5">
            <Badge tone={usb.device_present ? 'success' : 'warn'} dot>
              {usb.device_present ? 'present' : 'missing'}
            </Badge>
            <span class="truncate font-mono text-[11px]">{usb.device_path}</span>
          </div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">USB UDC State</div>
          <div class="mt-1 font-mono">
            {usb.udc_name ?? '—'} · {usb.udc_state} {usb.udc_speed ? `(${usb.udc_speed})` : ''}
          </div>
        </div>
        <div>
          <div class="text-[var(--fg-muted)]">Nintendo Swap</div>
          <div class="mt-1 font-mono">{usb.nintendo_button_layout ? 'enabled' : 'passthrough'}</div>
        </div>
      </div>
      <div class="mt-4 border-t border-[var(--border)] pt-3">
        <div class="mb-2 text-[11px] text-[var(--fg-muted)]">{appStore.t.devices.hidQuickActions}</div>
        <div class="flex flex-wrap gap-2">
          <Button
            variant="secondary"
            size="sm"
            loading={busyHid === 'a'}
            onclick={() => sendHidAction('a')}
          >
            {appStore.t.devices.hidTapA}
          </Button>
          <Button
            variant="primary"
            size="sm"
            loading={busyHid === 'unlock'}
            onclick={() => sendHidAction('unlock')}
          >
            {appStore.t.devices.hidUnlock}
          </Button>
          <Button
            variant="outline"
            size="sm"
            loading={busyHid === 'home'}
            onclick={() => sendHidAction('home')}
          >
            {appStore.t.devices.hidHome}
          </Button>
        </div>
      </div>
    {/if}
  </Card>
</div>

<ConfirmDialog
  open={unpairOpen}
  title={appStore.t.devices.unpairBtn}
  description="Unpair the configured ESP32 BLE waker and remove local waker.conf?"
  onconfirm={confirmUnpair}
  oncancel={() => (unpairOpen = false)}
/>

<ConfirmDialog
  open={rebootOpen}
  title={appStore.t.devices.rebootEsp32}
  description="Send a controlled reboot request to the ESP32 BLE waker (if supported by its firmware)?"
  onconfirm={confirmRebootEsp32}
  oncancel={() => (rebootOpen = false)}
/>
