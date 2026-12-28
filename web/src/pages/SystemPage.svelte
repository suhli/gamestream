<script lang="ts">
  import { onMount } from 'svelte';
  import { api, ApiError } from '../lib/api/client';
  import type { EditableConfigDto, SystemStatusResponse } from '../lib/api/types';
  import { appStore, formatUptime } from '../lib/stores/app.svelte';
  import Card from '../lib/components/ui/Card.svelte';
  import Badge from '../lib/components/ui/Badge.svelte';
  import Button from '../lib/components/ui/Button.svelte';
  import ConfirmDialog from '../lib/components/ui/ConfirmDialog.svelte';
  import { RotateCw, Power, RefreshCw, Save, Lock } from 'lucide-svelte';

  let sys = $state<SystemStatusResponse | null>(null);
  let cfg = $state<EditableConfigDto | null>(null);
  let cfgWritable = $state(false);
  let cidrsText = $state('');
  let savingCfg = $state(false);
  let savedNeedRestart = $state(false);

  let confirmAction = $state<'restart_gamestream' | 'reinit_hdmi' | 'reboot_device' | null>(null);
  let actionBusy = $state(false);

  let curPw = $state('');
  let newPw = $state('');
  let pwBusy = $state(false);

  async function load() {
    try {
      const [s, c] = await Promise.all([api.systemStatus(), api.systemConfig()]);
      sys = s;
      cfg = c.config;
      cfgWritable = c.writable;
      cidrsText = c.config.web_console_allowed_cidrs.join(', ');
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    }
  }

  async function executeAction() {
    if (!confirmAction) return;
    const act = confirmAction;
    actionBusy = true;
    try {
      const res = await api.systemAction(act);
      confirmAction = null;
      appStore.toast(res.message, 'info');
      if (act === 'restart_gamestream' || act === 'reboot_device') {
        appStore.waitForRestart(res.message);
      } else {
        await load();
      }
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    } finally {
      actionBusy = false;
    }
  }

  async function saveConfig(ev: SubmitEvent) {
    ev.preventDefault();
    if (!cfg) return;
    savingCfg = true;
    try {
      const next: EditableConfigDto = {
        ...cfg,
        web_console_allowed_cidrs: cidrsText
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean),
      };
      const res = await api.saveSystemConfig(next);
      cfg = res.config;
      cidrsText = res.config.web_console_allowed_cidrs.join(', ');
      savedNeedRestart = res.restart_required;
      appStore.toast(res.message, 'success');
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    } finally {
      savingCfg = false;
    }
  }

  async function changePassword(ev: SubmitEvent) {
    ev.preventDefault();
    if (newPw.length < 8) {
      appStore.toast(appStore.t.auth.passwordTooShort, 'warn');
      return;
    }
    pwBusy = true;
    try {
      await api.authChangePassword(curPw, newPw);
      curPw = '';
      newPw = '';
      appStore.toast('Admin password updated; other sessions signed out', 'success');
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    } finally {
      pwBusy = false;
    }
  }

  onMount(() => {
    void load();
  });
</script>

<div class="space-y-5">
  <div class="flex flex-wrap items-start justify-between gap-3">
    <div>
      <h1 class="text-xl font-bold tracking-tight">{appStore.t.system.title}</h1>
      <p class="mt-0.5 text-xs text-[var(--fg-muted)]">{appStore.t.system.subtitle}</p>
    </div>
    <Button variant="outline" size="sm" onclick={load}>
      <RefreshCw class="h-3.5 w-3.5" />
      {appStore.t.common.refresh}
    </Button>
  </div>

  <!-- Services & Controlled Actions -->
  {#if sys}
    <Card
      title={appStore.t.system.servicesTitle}
      subtitle={`Host: ${sys.hostname} · v${sys.version} · Uptime ${formatUptime(sys.uptime_secs)}`}
    >
      {#snippet actions()}
        <Button variant="secondary" size="sm" onclick={() => (confirmAction = 'reinit_hdmi')}>
          <RefreshCw class="h-3.5 w-3.5" />
          {appStore.t.system.reinitHdmi}
        </Button>
        <Button variant="outline" size="sm" onclick={() => (confirmAction = 'restart_gamestream')}>
          <RotateCw class="h-3.5 w-3.5" />
          {appStore.t.system.restartGs}
        </Button>
        <Button variant="danger" size="sm" onclick={() => (confirmAction = 'reboot_device')}>
          <Power class="h-3.5 w-3.5" />
          {appStore.t.system.rebootBoard}
        </Button>
      {/snippet}

      <div class="divide-y divide-[var(--border)] text-xs">
        {#each sys.services as svc (svc.id)}
          <div class="flex flex-wrap items-center justify-between gap-2 py-2.5">
            <div>
              <div class="font-medium text-[var(--fg)]">{svc.name}</div>
              <div class="font-mono text-[11px] text-[var(--fg-muted)]">{svc.detail}</div>
            </div>
            <Badge
              tone={svc.status === 'running' || svc.status === 'ready' || svc.status === 'online' || svc.status === 'Running'
                ? 'success'
                : svc.status === 'offline' || svc.status === 'error'
                  ? 'danger'
                  : 'neutral'}
              dot
            >
              {svc.status}
            </Badge>
          </div>
        {/each}
      </div>

      {#if sys.operation.phase !== 'idle'}
        <div class="mt-3 rounded-lg bg-[var(--bg-subtle)] p-2.5 text-xs">
          <span class="font-medium">Last operation ({sys.operation.action}):</span>
          <span class="ml-1 font-mono">{sys.operation.phase}</span> — {sys.operation.message}
        </div>
      {/if}
    </Card>
  {/if}

  <!-- Editable Stream & Web Console Config -->
  {#if cfg}
    <Card
      title={appStore.t.system.configTitle}
      subtitle={cfgWritable
        ? `File: ${sys?.config_path ?? ''}`
        : 'Read-only (start streamd with --config <path> to persist changes)'}
    >
      <form class="space-y-4 text-xs" onsubmit={saveConfig}>
        <div class="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
          <label class="block">
            <span class="text-[var(--fg-muted)]">Hostname</span>
            <input
              type="text"
              bind:value={cfg.hostname}
              disabled={!cfgWritable}
              class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
            />
          </label>
          <label class="block">
            <span class="text-[var(--fg-muted)]">Port Offset</span>
            <input
              type="number"
              min="0"
              max="15000"
              bind:value={cfg.port_offset}
              disabled={!cfgWritable}
              class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
            />
          </label>
          <label class="block">
            <span class="text-[var(--fg-muted)]">Default Video Codec</span>
            <select
              bind:value={cfg.video_codec}
              disabled={!cfgWritable}
              class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
            >
              <option value="h264">H.264 (AVC)</option>
              <option value="h265">H.265 (HEVC)</option>
            </select>
          </label>
          <label class="block">
            <span class="text-[var(--fg-muted)]">Bitrate (kbps)</span>
            <input
              type="number"
              min="1000"
              max="50000"
              step="500"
              bind:value={cfg.video_bitrate_kbps}
              disabled={!cfgWritable}
              class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
            />
          </label>
          <label class="block">
            <span class="text-[var(--fg-muted)]">Max Width / Height</span>
            <div class="mt-1 flex gap-1.5">
              <input
                type="number"
                bind:value={cfg.video_width}
                disabled={!cfgWritable}
                class="w-1/2 rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2 py-1.5 font-mono"
              />
              <input
                type="number"
                bind:value={cfg.video_height}
                disabled={!cfgWritable}
                class="w-1/2 rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2 py-1.5 font-mono"
              />
            </div>
          </label>
          <label class="block">
            <span class="text-[var(--fg-muted)]">FPS</span>
            <select
              bind:value={cfg.video_fps}
              disabled={!cfgWritable}
              class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
            >
              <option value={60}>60 fps</option>
              <option value={30}>30 fps</option>
            </select>
          </label>
          <label class="block">
            <span class="text-[var(--fg-muted)]">FEC % (0..50)</span>
            <input
              type="number"
              min="0"
              max="50"
              bind:value={cfg.video_fec_percentage}
              disabled={!cfgWritable}
              class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
            />
          </label>
          <label class="block">
            <span class="text-[var(--fg-muted)]">Log Level</span>
            <select
              bind:value={cfg.log_level}
              disabled={!cfgWritable}
              class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
            >
              <option value="error">error</option>
              <option value="warn">warn</option>
              <option value="info">info</option>
              <option value="debug">debug</option>
            </select>
          </label>
          <label class="block">
            <span class="text-[var(--fg-muted)]">Web Console Port</span>
            <input
              type="number"
              min="80"
              max="65535"
              bind:value={cfg.web_console_port}
              disabled={!cfgWritable}
              class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
            />
          </label>
          <label class="block">
            <span class="text-[var(--fg-muted)]">{appStore.t.devices.wakePostTapLabel}</span>
            <select
              bind:value={cfg.wake_post_tap}
              disabled={!cfgWritable}
              class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
            >
              <option value="none">{appStore.t.devices.wakeTapNone}</option>
              <option value="once">{appStore.t.devices.wakeTapOnce}</option>
              <option value="triple">{appStore.t.devices.wakeTapTriple}</option>
            </select>
          </label>
          <label class="block sm:col-span-2 lg:col-span-2">
            <span class="text-[var(--fg-muted)]">Web Console Allowed CIDRs (comma-separated)</span>
            <input
              type="text"
              bind:value={cidrsText}
              disabled={!cfgWritable}
              class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5 font-mono"
            />
          </label>
        </div>

        <div class="flex flex-wrap gap-4 pt-1">
          <label class="inline-flex items-center gap-2">
            <input type="checkbox" bind:checked={cfg.enable_h265} disabled={!cfgWritable} />
            <span>Enable H.265</span>
          </label>
          <label class="inline-flex items-center gap-2">
            <input type="checkbox" bind:checked={cfg.encrypt_video} disabled={!cfgWritable} />
            <span>Encrypt Video (AES-GCM)</span>
          </label>
          <label class="inline-flex items-center gap-2">
            <input type="checkbox" bind:checked={cfg.upnp} disabled={!cfgWritable} />
            <span>UPnP IGD (GameStream ports only)</span>
          </label>
          <label class="inline-flex items-center gap-2">
            <input type="checkbox" bind:checked={cfg.mdns_enabled} disabled={!cfgWritable} />
            <span>mDNS</span>
          </label>
          <label class="inline-flex items-center gap-2">
            <input type="checkbox" bind:checked={cfg.audio_enabled} disabled={!cfgWritable} />
            <span>Audio</span>
          </label>
          <label class="inline-flex items-center gap-2">
            <input type="checkbox" bind:checked={cfg.nintendo_button_layout} disabled={!cfgWritable} />
            <span>Swap A/B &amp; X/Y (Xbox client)</span>
          </label>
          <label class="inline-flex items-center gap-2">
            <input
              type="checkbox"
              bind:checked={cfg.wake_claim_extra_tap}
              disabled={!cfgWritable || cfg.wake_post_tap === 'none'}
            />
            <span>{appStore.t.devices.wakeClaimExtraLabel}</span>
          </label>
        </div>

        {#if cfg.encrypt_video}
          <div class="rounded-lg border border-amber-500/35 bg-amber-500/10 px-3 py-2 text-[11px] text-amber-700 dark:text-amber-300">
            ⚠️ 单核 RV1106 无硬件 AES-GCM 加速，开启视频加密在 1080p60 高码率下会打满 CPU 并导致掉帧/断连；局域网或 Tailscale（已有 WireGuard 隧道加密）强烈建议关闭此项（关闭保存后对下一次串流立即生效，无需重启）。
          </div>
        {/if}

        <div class="flex flex-wrap items-center gap-3">
          <Button type="submit" variant="primary" size="sm" disabled={!cfgWritable} loading={savingCfg}>
            <Save class="h-3.5 w-3.5" />
            {appStore.t.system.saveConfig}
          </Button>
          {#if savedNeedRestart}
            <span class="text-[11px] text-[var(--fg-muted)]">
              视频加密与唤醒按键已立即生效；如修改了端口或分辨率/编解码参数，请重启服务：
            </span>
            <Button
              type="button"
              variant="outline"
              size="sm"
              onclick={() => (confirmAction = 'restart_gamestream')}
            >
              <RotateCw class="h-3.5 w-3.5" />
              {appStore.t.system.restartGs}
            </Button>
          {/if}
        </div>
      </form>
    </Card>
  {/if}

  <!-- Admin Password Rotation -->
  <Card title={appStore.t.system.securityTitle}>
    <form class="flex flex-wrap items-end gap-3 text-xs" onsubmit={changePassword}>
      <label class="block min-w-[200px] flex-1 max-w-xs">
        <span class="text-[var(--fg-muted)]">{appStore.t.system.currentPw}</span>
        <input
          type="password"
          bind:value={curPw}
          required
          autocomplete="current-password"
          class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5"
        />
      </label>
      <label class="block min-w-[200px] flex-1 max-w-xs">
        <span class="text-[var(--fg-muted)]">{appStore.t.system.newPw}</span>
        <input
          type="password"
          bind:value={newPw}
          required
          minlength="8"
          autocomplete="new-password"
          class="mt-1 w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-2.5 py-1.5"
        />
      </label>
      <Button type="submit" variant="secondary" size="sm" loading={pwBusy}>
        <Lock class="h-3.5 w-3.5" />
        {appStore.t.system.changePwBtn}
      </Button>
    </form>
  </Card>
</div>

<ConfirmDialog
  open={confirmAction !== null}
  title={confirmAction === 'reboot_device'
    ? appStore.t.system.rebootBoard
    : confirmAction === 'restart_gamestream'
      ? appStore.t.system.restartGs
      : appStore.t.system.reinitHdmi}
  description={confirmAction === 'reboot_device'
    ? appStore.t.system.rebootConfirm
    : confirmAction === 'restart_gamestream'
      ? appStore.t.system.restartConfirm
      : 'Reinitialize HDMI capture pipeline?'}
  danger={confirmAction !== 'reinit_hdmi'}
  loading={actionBusy}
  onconfirm={executeAction}
  oncancel={() => (confirmAction = null)}
/>
