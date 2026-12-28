<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import { appStore } from '../stores/app.svelte';
  import Card from './ui/Card.svelte';
  import Badge from './ui/Badge.svelte';
  import Button from './ui/Button.svelte';
  import {
    Gamepad2,
    Keyboard,
    Home,
    Camera,
    ChevronUp,
    ChevronDown,
    ChevronLeft,
    ChevronRight,
    Unlock,
    Lock,
  } from 'lucide-svelte';

  export type SwitchButton =
    | 'a'
    | 'b'
    | 'x'
    | 'y'
    | 'up'
    | 'down'
    | 'left'
    | 'right'
    | 'l'
    | 'r'
    | 'zl'
    | 'zr'
    | 'minus'
    | 'plus'
    | 'home'
    | 'capture';

  interface Props {
    disabled?: boolean;
    wsConnected?: boolean;
    keyboardEnabled?: boolean;
    onStateChange: (buttons: SwitchButton[]) => void;
    onTap: (button: SwitchButton | 'unlock') => void;
    onToggleKeyboard: () => void;
  }

  let {
    disabled = false,
    wsConnected = false,
    keyboardEnabled = false,
    onStateChange,
    onTap,
    onToggleKeyboard,
  }: Props = $props();

  const KEY_MAP: Record<string, SwitchButton> = {
    ArrowUp: 'up',
    KeyW: 'up',
    ArrowDown: 'down',
    KeyS: 'down',
    ArrowLeft: 'left',
    KeyA: 'left',
    ArrowRight: 'right',
    KeyD: 'right',
    Enter: 'a',
    Space: 'a',
    KeyZ: 'a',
    KeyK: 'a',
    Backspace: 'b',
    KeyX: 'b',
    KeyJ: 'b',
    KeyI: 'x',
    KeyC: 'x',
    KeyU: 'y',
    KeyV: 'y',
    KeyQ: 'l',
    KeyE: 'r',
    Digit1: 'zl',
    Digit3: 'zr',
    Minus: 'minus',
    Equal: 'plus',
    KeyH: 'home',
    KeyP: 'capture',
  };

  const pointerButtons = new Map<number, SwitchButton>();
  const keyboardButtons = new Set<SwitchButton>();
  let tapFlash = $state<SwitchButton | null>(null);
  let activeButtons = $state<Set<SwitchButton>>(new Set());
  let flashTimer: number | null = null;
  let lastEmittedKey = '';

  function recomputeAndEmit(forceNeutral = false) {
    const combined = new Set<SwitchButton>();
    if (!forceNeutral && !disabled) {
      for (const b of pointerButtons.values()) combined.add(b);
      for (const b of keyboardButtons.values()) combined.add(b);
    }
    activeButtons = combined;

    if (!wsConnected) return;
    const list = Array.from(combined).sort();
    const key = list.join(',');
    if (key !== lastEmittedKey || forceNeutral) {
      lastEmittedKey = key;
      onStateChange(list);
    }
  }

  function releaseAll() {
    const hadAny = pointerButtons.size > 0 || keyboardButtons.size > 0 || lastEmittedKey !== '';
    pointerButtons.clear();
    keyboardButtons.clear();
    activeButtons = new Set();
    if (hadAny && wsConnected) {
      lastEmittedKey = '';
      onStateChange([]);
    }
  }

  function isPressed(btn: SwitchButton): boolean {
    return activeButtons.has(btn) || tapFlash === btn;
  }

  function handlePointerDown(btn: SwitchButton, e: PointerEvent) {
    if (disabled) return;
    e.preventDefault();
    if (!wsConnected) {
      tapFlash = btn;
      if (flashTimer !== null) window.clearTimeout(flashTimer);
      flashTimer = window.setTimeout(() => {
        tapFlash = null;
      }, 140);
      onTap(btn);
      return;
    }
    const target = e.currentTarget as HTMLElement | null;
    try {
      target?.setPointerCapture(e.pointerId);
    } catch {
      // ignore if capture unsupported
    }
    pointerButtons.set(e.pointerId, btn);
    recomputeAndEmit();
  }

  function handlePointerUp(e: PointerEvent) {
    if (!pointerButtons.has(e.pointerId)) return;
    e.preventDefault();
    pointerButtons.delete(e.pointerId);
    recomputeAndEmit();
  }

  function isTypingTarget(target: EventTarget | null): boolean {
    if (!(target instanceof HTMLElement)) return false;
    const tag = target.tagName;
    return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || target.isContentEditable;
  }

  function handleKeyDown(e: KeyboardEvent) {
    if (!keyboardEnabled || disabled || e.ctrlKey || e.metaKey || e.altKey) return;
    if (isTypingTarget(e.target)) return;
    const btn = KEY_MAP[e.code];
    if (!btn) return;
    e.preventDefault();
    if (e.repeat) return;
    if (!wsConnected) {
      tapFlash = btn;
      if (flashTimer !== null) window.clearTimeout(flashTimer);
      flashTimer = window.setTimeout(() => {
        tapFlash = null;
      }, 140);
      onTap(btn);
      return;
    }
    keyboardButtons.add(btn);
    recomputeAndEmit();
  }

  function handleKeyUp(e: KeyboardEvent) {
    if (!keyboardButtons.size) return;
    const btn = KEY_MAP[e.code];
    if (!btn || !keyboardButtons.has(btn)) return;
    e.preventDefault();
    keyboardButtons.delete(btn);
    recomputeAndEmit();
  }

  function handleVisibilityChange() {
    if (document.hidden) releaseAll();
  }

  $effect(() => {
    if (disabled || !keyboardEnabled) {
      if (keyboardButtons.size > 0) {
        keyboardButtons.clear();
        recomputeAndEmit();
      }
    }
    if (disabled) {
      releaseAll();
    }
  });

  onMount(() => {
    window.addEventListener('keydown', handleKeyDown);
    window.addEventListener('keyup', handleKeyUp);
    window.addEventListener('pointerup', handlePointerUp);
    window.addEventListener('pointercancel', handlePointerUp);
    window.addEventListener('blur', releaseAll);
    document.addEventListener('visibilitychange', handleVisibilityChange);
  });

  onDestroy(() => {
    window.removeEventListener('keydown', handleKeyDown);
    window.removeEventListener('keyup', handleKeyUp);
    window.removeEventListener('pointerup', handlePointerUp);
    window.removeEventListener('pointercancel', handlePointerUp);
    window.removeEventListener('blur', releaseAll);
    document.removeEventListener('visibilitychange', handleVisibilityChange);
    if (flashTimer !== null) window.clearTimeout(flashTimer);
    releaseAll();
  });

  const padBtnBase =
    'touch-none select-none flex items-center justify-center rounded-xl border font-semibold transition-transform active:scale-95 disabled:opacity-40 disabled:pointer-events-none cursor-pointer';
  const padIdle =
    'border-[var(--border)] bg-[var(--bg-elevated)] text-[var(--fg)] hover:border-[var(--accent)]/60 shadow-xs';
  const padActive =
    'border-[var(--accent)] bg-[var(--accent)] text-white shadow-sm scale-95';
</script>

<Card>
  <div class="flex flex-wrap items-center justify-between gap-2 pb-3 border-b border-[var(--border)]">
    <div class="flex flex-wrap items-center gap-2">
      <Gamepad2 class="h-4 w-4 text-[var(--accent)]" />
      <span class="text-sm font-semibold">{appStore.t.hdmi.controllerTitle}</span>
      {#if disabled}
        <Badge tone="warn">
          <Lock class="h-3 w-3" />
          {appStore.t.hdmi.controllerLocked}
        </Badge>
      {:else if wsConnected}
        <Badge tone="success" dot>{appStore.t.hdmi.controllerWsMode}</Badge>
      {:else}
        <Badge tone="neutral">{appStore.t.hdmi.controllerTapMode}</Badge>
      {/if}
    </div>

    <div class="flex flex-wrap items-center gap-2">
      <Button
        variant="outline"
        size="sm"
        disabled={disabled}
        onclick={() => onTap('unlock')}
      >
        <Unlock class="h-3.5 w-3.5" />
        {appStore.t.hdmi.unlock3xA}
      </Button>
      <Button
        variant={keyboardEnabled ? 'primary' : 'outline'}
        size="sm"
        disabled={disabled}
        onclick={onToggleKeyboard}
      >
        <Keyboard class="h-3.5 w-3.5" />
        {keyboardEnabled ? appStore.t.hdmi.keyboardOn : appStore.t.hdmi.keyboardOff}
      </Button>
    </div>
  </div>

  {#if disabled}
    <p class="mt-3 text-xs text-amber-600 dark:text-amber-400">
      {appStore.t.hdmi.controllerLockedHint}
    </p>
  {/if}

  <!-- Shoulder / Trigger Row -->
  <div class="mt-3 flex items-center justify-between gap-3">
    <div class="flex items-center gap-2">
      <button
        type="button"
        {disabled}
        onpointerdown={(e) => handlePointerDown('zl', e)}
        onpointerup={handlePointerUp}
        onpointercancel={handlePointerUp}
        onlostpointercapture={handlePointerUp}
        oncontextmenu={(e) => e.preventDefault()}
        class="{padBtnBase} h-9 w-14 text-xs {isPressed('zl') ? padActive : padIdle}"
      >
        ZL
      </button>
      <button
        type="button"
        {disabled}
        onpointerdown={(e) => handlePointerDown('l', e)}
        onpointerup={handlePointerUp}
        onpointercancel={handlePointerUp}
        onlostpointercapture={handlePointerUp}
        oncontextmenu={(e) => e.preventDefault()}
        class="{padBtnBase} h-9 w-14 text-xs {isPressed('l') ? padActive : padIdle}"
      >
        L
      </button>
    </div>

    <div class="flex items-center gap-2">
      <button
        type="button"
        {disabled}
        onpointerdown={(e) => handlePointerDown('r', e)}
        onpointerup={handlePointerUp}
        onpointercancel={handlePointerUp}
        onlostpointercapture={handlePointerUp}
        oncontextmenu={(e) => e.preventDefault()}
        class="{padBtnBase} h-9 w-14 text-xs {isPressed('r') ? padActive : padIdle}"
      >
        R
      </button>
      <button
        type="button"
        {disabled}
        onpointerdown={(e) => handlePointerDown('zr', e)}
        onpointerup={handlePointerUp}
        onpointercancel={handlePointerUp}
        onlostpointercapture={handlePointerUp}
        oncontextmenu={(e) => e.preventDefault()}
        class="{padBtnBase} h-9 w-14 text-xs {isPressed('zr') ? padActive : padIdle}"
      >
        ZR
      </button>
    </div>
  </div>

  <!-- Main Switch Controller Grid: D-Pad | System Buttons | ABXY -->
  <div class="mt-3 grid grid-cols-[1fr_auto_1fr] items-center gap-2 sm:gap-6">
    <!-- Left: D-Pad -->
    <div class="flex justify-center">
      <div class="grid grid-cols-3 grid-rows-3 gap-1.5 w-[132px] h-[132px] sm:w-[144px] sm:h-[144px]">
        <div></div>
        <button
          type="button"
          aria-label="D-Pad Up"
          {disabled}
          onpointerdown={(e) => handlePointerDown('up', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} {isPressed('up') ? padActive : padIdle}"
        >
          <ChevronUp class="h-5 w-5" />
        </button>
        <div></div>

        <button
          type="button"
          aria-label="D-Pad Left"
          {disabled}
          onpointerdown={(e) => handlePointerDown('left', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} {isPressed('left') ? padActive : padIdle}"
        >
          <ChevronLeft class="h-5 w-5" />
        </button>
        <div class="rounded-lg bg-[var(--border)]/35"></div>
        <button
          type="button"
          aria-label="D-Pad Right"
          {disabled}
          onpointerdown={(e) => handlePointerDown('right', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} {isPressed('right') ? padActive : padIdle}"
        >
          <ChevronRight class="h-5 w-5" />
        </button>

        <div></div>
        <button
          type="button"
          aria-label="D-Pad Down"
          {disabled}
          onpointerdown={(e) => handlePointerDown('down', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} {isPressed('down') ? padActive : padIdle}"
        >
          <ChevronDown class="h-5 w-5" />
        </button>
        <div></div>
      </div>
    </div>

    <!-- Center: System Buttons (- / + / Capture / HOME) -->
    <div class="flex flex-col items-center gap-2">
      <div class="flex items-center gap-2">
        <button
          type="button"
          aria-label="Minus"
          {disabled}
          onpointerdown={(e) => handlePointerDown('minus', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} h-9 w-10 text-base {isPressed('minus') ? padActive : padIdle}"
        >
          −
        </button>
        <button
          type="button"
          aria-label="Plus"
          {disabled}
          onpointerdown={(e) => handlePointerDown('plus', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} h-9 w-10 text-base {isPressed('plus') ? padActive : padIdle}"
        >
          +
        </button>
      </div>

      <div class="flex items-center gap-2">
        <button
          type="button"
          aria-label="Capture"
          title="Capture"
          {disabled}
          onpointerdown={(e) => handlePointerDown('capture', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} h-10 w-10 rounded-lg {isPressed('capture') ? padActive : padIdle}"
        >
          <Camera class="h-4 w-4" />
        </button>
        <button
          type="button"
          aria-label="HOME"
          title="HOME"
          {disabled}
          onpointerdown={(e) => handlePointerDown('home', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} h-10 w-10 rounded-full {isPressed('home') ? padActive : padIdle}"
        >
          <Home class="h-4 w-4" />
        </button>
      </div>
    </div>

    <!-- Right: Nintendo Switch Diamond ABXY (Top=X, Left=Y, Right=A, Bottom=B) -->
    <div class="flex justify-center">
      <div class="grid grid-cols-3 grid-rows-3 gap-1.5 w-[132px] h-[132px] sm:w-[144px] sm:h-[144px]">
        <div></div>
        <button
          type="button"
          {disabled}
          onpointerdown={(e) => handlePointerDown('x', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} rounded-full text-sm {isPressed('x') ? padActive : padIdle}"
        >
          X
        </button>
        <div></div>

        <button
          type="button"
          {disabled}
          onpointerdown={(e) => handlePointerDown('y', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} rounded-full text-sm {isPressed('y') ? padActive : padIdle}"
        >
          Y
        </button>
        <div></div>
        <button
          type="button"
          {disabled}
          onpointerdown={(e) => handlePointerDown('a', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} rounded-full text-sm {isPressed('a')
            ? padActive
            : 'border-[var(--accent)]/40 bg-[var(--bg-elevated)] text-[var(--accent)] hover:border-[var(--accent)] shadow-xs'}"
        >
          A
        </button>

        <div></div>
        <button
          type="button"
          {disabled}
          onpointerdown={(e) => handlePointerDown('b', e)}
          onpointerup={handlePointerUp}
          onpointercancel={handlePointerUp}
          onlostpointercapture={handlePointerUp}
          oncontextmenu={(e) => e.preventDefault()}
          class="{padBtnBase} rounded-full text-sm {isPressed('b') ? padActive : padIdle}"
        >
          B
        </button>
        <div></div>
      </div>
    </div>
  </div>

  {#if keyboardEnabled && !disabled}
    <p class="mt-3 rounded-lg bg-[var(--bg)] px-3 py-1.5 font-mono text-[11px] text-[var(--fg-muted)]">
      {appStore.t.hdmi.keyboardHint}
    </p>
  {/if}
</Card>
