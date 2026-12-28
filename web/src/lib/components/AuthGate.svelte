<script lang="ts">
  import { api, ApiError } from '../api/client';
  import { appStore } from '../stores/app.svelte';
  import Button from './ui/Button.svelte';
  import { ShieldCheck, Lock, Globe, Sun, Moon, Monitor } from 'lucide-svelte';

  let username = $state('admin');
  let password = $state('');
  let confirmPassword = $state('');
  let busy = $state(false);
  let errorMsg = $state<string | null>(null);

  const isSetup = $derived(appStore.auth ? !appStore.auth.initialized : false);

  async function handleSubmit(ev: SubmitEvent) {
    ev.preventDefault();
    errorMsg = null;
    if (isSetup) {
      if (password.length < 8) {
        errorMsg = appStore.t.auth.passwordTooShort;
        return;
      }
      if (password !== confirmPassword) {
        errorMsg = appStore.t.auth.passwordMismatch;
        return;
      }
    }
    busy = true;
    try {
      const st = isSetup
        ? await api.authSetup(username.trim(), password)
        : await api.authLogin(username.trim(), password);
      password = '';
      confirmPassword = '';
      appStore.onAuthenticated(st);
    } catch (err) {
      errorMsg = err instanceof ApiError ? err.message : String(err);
    } finally {
      busy = false;
    }
  }
</script>

<div class="flex min-h-screen flex-col items-center justify-center bg-[var(--bg)] px-4 py-8">
  <div class="mb-6 flex items-center gap-3">
    <div class="flex h-10 w-10 items-center justify-center rounded-xl bg-sky-600 text-white shadow-sm">
      {#if isSetup}
        <ShieldCheck class="h-5 w-5" />
      {:else}
        <Lock class="h-5 w-5" />
      {/if}
    </div>
    <div>
      <h1 class="text-lg font-bold tracking-tight text-[var(--fg)]">{appStore.t.appName}</h1>
      <p class="text-xs text-[var(--fg-muted)]">{appStore.t.appSub}</p>
    </div>
  </div>

  <div class="w-full max-w-md rounded-2xl border border-[var(--border)] bg-[var(--card)] p-6 shadow-lg">
    <h2 class="text-base font-semibold text-[var(--fg)]">
      {isSetup ? appStore.t.auth.setupTitle : appStore.t.auth.loginTitle}
    </h2>
    <p class="mt-1.5 text-xs leading-relaxed text-[var(--fg-muted)]">
      {isSetup ? appStore.t.auth.setupDesc : appStore.t.auth.loginDesc}
    </p>

    {#if errorMsg}
      <div class="mt-4 rounded-lg border border-rose-500/30 bg-rose-500/10 px-3 py-2 text-xs text-rose-600 dark:text-rose-300">
        {errorMsg}
      </div>
    {/if}

    <form class="mt-5 space-y-4" onsubmit={handleSubmit}>
      <div>
        <label class="mb-1 block text-xs font-medium text-[var(--fg)]" for="auth-user">
          {appStore.t.auth.username}
        </label>
        <input
          id="auth-user"
          type="text"
          bind:value={username}
          autocomplete="username"
          required
          class="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-3 py-2 text-sm text-[var(--fg)] focus:border-sky-500 focus:outline-none focus:ring-2 focus:ring-[var(--ring)]"
        />
      </div>

      <div>
        <label class="mb-1 block text-xs font-medium text-[var(--fg)]" for="auth-pass">
          {appStore.t.auth.password}
        </label>
        <input
          id="auth-pass"
          type="password"
          bind:value={password}
          autocomplete={isSetup ? 'new-password' : 'current-password'}
          required
          minlength={isSetup ? 8 : 1}
          class="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-3 py-2 text-sm text-[var(--fg)] focus:border-sky-500 focus:outline-none focus:ring-2 focus:ring-[var(--ring)]"
        />
      </div>

      {#if isSetup}
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--fg)]" for="auth-pass-confirm">
            {appStore.t.auth.confirmPassword}
          </label>
          <input
            id="auth-pass-confirm"
            type="password"
            bind:value={confirmPassword}
            autocomplete="new-password"
            required
            minlength={8}
            class="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg)] px-3 py-2 text-sm text-[var(--fg)] focus:border-sky-500 focus:outline-none focus:ring-2 focus:ring-[var(--ring)]"
          />
        </div>
      {/if}

      <Button type="submit" variant="primary" loading={busy} className="w-full">
        {isSetup ? appStore.t.auth.setupBtn : appStore.t.auth.loginBtn}
      </Button>
    </form>
  </div>

  <div class="mt-6 flex items-center gap-2 text-xs text-[var(--fg-muted)]">
    <button
      type="button"
      class="inline-flex cursor-pointer items-center gap-1 rounded-md border border-[var(--border)] px-2.5 py-1 hover:bg-[var(--card)]"
      onclick={() => appStore.setLocale(appStore.locale === 'zh-CN' ? 'en' : 'zh-CN')}
    >
      <Globe class="h-3.5 w-3.5" />
      {appStore.locale === 'zh-CN' ? 'English' : '简体中文'}
    </button>
    <button
      type="button"
      class="inline-flex cursor-pointer items-center gap-1 rounded-md border border-[var(--border)] px-2.5 py-1 hover:bg-[var(--card)]"
      onclick={() => {
        const order = ['light', 'dark', 'system'] as const;
        const next = order[(order.indexOf(appStore.theme) + 1) % 3];
        appStore.setTheme(next);
      }}
    >
      {#if appStore.theme === 'light'}
        <Sun class="h-3.5 w-3.5" />
      {:else if appStore.theme === 'dark'}
        <Moon class="h-3.5 w-3.5" />
      {:else}
        <Monitor class="h-3.5 w-3.5" />
      {/if}
      {appStore.t.theme[appStore.theme]}
    </button>
  </div>
</div>
