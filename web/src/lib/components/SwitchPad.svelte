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
    | 'l3'
    | 'r3'
    | 'minus'
    | 'plus'
    | 'home'
    | 'capture';

  export interface SwitchPadState {
    buttons: SwitchButton[];
    lx: number;
    ly: number;
    rx: number;
    ry: number;
  }

  interface Props {
    disabled?: boolean;
    wsConnected?: boolean;
    keyboardEnabled?: boolean;
    onStateChange: (state: SwitchPadState) => void;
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

  // Analog stick state: visual offsets in pixels (-maxRadius..+maxRadius) and HID axes (-32767..+32767, +Y = UP)
  let leftStickEl = $state<HTMLDivElement | null>(null);
  let rightStickEl = $state<HTMLDivElement | null>(null);
  let leftStickPointerId: number | null = null;
  let rightStickPointerId: number | null = null;
  let leftStickActive = $state(false);
  let rightStickActive = $state(false);
  let leftKnobX = $state(0);
  let leftKnobY = $state(0);
  let rightKnobX = $state(0);
  let rightKnobY = $state(0);
  let lxAxis = 0;
  let lyAxis = 0;
  let rxAxis = 0;
  let ryAxis = 0;
  let stickThrottleTimer: number | null = null;
  let lastEmitTs = 0;

  const STICK_DEADZONE = 0.08;
  const STICK_THROTTLE_MS = 16; // ~60 Hz smooth analog updates

  function emitNow(forceNeutral = false) {
    if (stickThrottleTimer !== null) {
      window.clearTimeout(stickThrottleTimer);
      stickThrottleTimer = null;
    }
    const combined = new Set<SwitchButton>();
    if (!forceNeutral && !disabled) {
      for (const b of pointerButtons.values()) combined.add(b);
      for (const b of keyboardButtons.values()) combined.add(b);
    }
    activeButtons = combined;

    const lx = forceNeutral || disabled ? 0 : lxAxis;
    const ly = forceNeutral || disabled ? 0 : lyAxis;
    const rx = forceNeutral || disabled ? 0 : rxAxis;
    const ry = forceNeutral || disabled ? 0 : ryAxis;

    if (!wsConnected) return;
    const list = Array.from(combined).sort();
    const key = `${list.join(',')}|${lx},${ly},${rx},${ry}`;
    if (key !== lastEmittedKey || forceNeutral) {
      lastEmittedKey = key;
      lastEmitTs = performance.now();
      onStateChange({ buttons: list, lx, ly, rx, ry });
    }
  }

  function recomputeAndEmit(forceNeutral = false) {
    emitNow(forceNeutral);
  }

  function scheduleStickEmit() {
    if (!wsConnected || disabled) return;
    const now = performance.now();
    const elapsed = now - lastEmitTs;
    if (elapsed >= STICK_THROTTLE_MS) {
      emitNow(false);
    } else if (stickThrottleTimer === null) {
      stickThrottleTimer = window.setTimeout(() => {
        stickThrottleTimer = null;
        emitNow(false);
      }, STICK_THROTTLE_MS - elapsed);
    }
  }

  function updateStickFromPoint(side: 'left' | 'right', clientX: number, clientY: number) {
    const el = side === 'left' ? leftStickEl : rightStickEl;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    const cx = rect.left + rect.width / 2;
    const cy = rect.top + rect.height / 2;
    const maxR = Math.max(20, rect.width * 0.34);

    let dx = clientX - cx;
    let dy = clientY - cy;
    const dist = Math.hypot(dx, dy);
    if (dist > maxR) {
      const scale = maxR / dist;
      dx *= scale;
      dy *= scale;
    }

    let nx = dx / maxR;
    let ny = dy / maxR;
    const mag = Math.hypot(nx, ny);
    if (mag < STICK_DEADZONE) {
      nx = 0;
      ny = 0;
      dx = 0;
      dy = 0;
    }

    // Backend convention: +X = right, +Y = UP (invert browser screen Y)
    const ax = Math.round(nx * 32767);
    const ay = Math.round(-ny * 32767);

    if (side === 'left') {
      leftKnobX = dx;
      leftKnobY = dy;
      lxAxis = ax;
      lyAxis = ay;
    } else {
      rightKnobX = dx;
      rightKnobY = dy;
      rxAxis = ax;
      ryAxis = ay;
    }
  }

  function handleStickPointerDown(side: 'left' | 'right', e: PointerEvent) {
    if (disabled || !wsConnected) return;
    e.preventDefault();
    const target = e.currentTarget as HTMLElement | null;
    try {
      target?.setPointerCapture(e.pointerId);
    } catch {
      // ignore if capture unsupported
    }
    if (side === 'left') {
      leftStickPointerId = e.pointerId;
      leftStickActive = true;
    } else {
      rightStickPointerId = e.pointerId;
      rightStickActive = true;
    }
    updateStickFromPoint(side, e.clientX, e.clientY);
    emitNow(false);
  }

  function handleGlobalPointerMove(e: PointerEvent) {
    if (e.pointerId === leftStickPointerId) {
      e.preventDefault();
      updateStickFromPoint('left', e.clientX, e.clientY);
      scheduleStickEmit();
    } else if (e.pointerId === rightStickPointerId) {
      e.preventDefault();
      updateStickFromPoint('right', e.clientX, e.clientY);
      scheduleStickEmit();
    }
  }

  function releaseStick(side: 'left' | 'right') {
    if (side === 'left') {
      leftStickPointerId = null;
      leftStickActive = false;
      leftKnobX = 0;
      leftKnobY = 0;
      lxAxis = 0;
      lyAxis = 0;
    } else {
      rightStickPointerId = null;
      rightStickActive = false;
      rightKnobX = 0;
      rightKnobY = 0;
      rxAxis = 0;
      ryAxis = 0;
    }
    // Always flush center immediately (never throttle release-to-center)
    emitNow(false);
  }

  function releaseAll() {
    if (stickThrottleTimer !== null) {
      window.clearTimeout(stickThrottleTimer);
      stickThrottleTimer = null;
    }
    const hadAny =
      pointerButtons.size > 0 ||
      keyboardButtons.size > 0 ||
      lxAxis !== 0 ||
      lyAxis !== 0 ||
      rxAxis !== 0 ||
      ryAxis !== 0 ||
      lastEmittedKey !== '';
    pointerButtons.clear();
    keyboardButtons.clear();
    leftStickPointerId = null;
    rightStickPointerId = null;
    leftStickActive = false;
    rightStickActive = false;
    leftKnobX = 0;
    leftKnobY = 0;
    rightKnobX = 0;
    rightKnobY = 0;
    lxAxis = 0;
    lyAxis = 0;
    rxAxis = 0;
    ryAxis = 0;
    activeButtons = new Set();
    if (hadAny && wsConnected) {
      lastEmittedKey = '';
      onStateChange({ buttons: [], lx: 0, ly: 0, rx: 0, ry: 0 });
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
    if (e.pointerId === leftStickPointerId) {
      e.preventDefault();
      releaseStick('left');
      return;
    }
    if (e.pointerId === rightStickPointerId) {
      e.preventDefault();
      releaseStick('right');
      return;
    }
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
    window.addEventListener('pointermove', handleGlobalPointerMove);
    window.addEventListener('pointerup', handlePointerUp);
    window.addEventListener('pointercancel', handlePointerUp);
    window.addEventListener('blur', releaseAll);
    document.addEventListener('visibilitychange', handleVisibilityChange);
  });

  onDestroy(() => {
    window.removeEventListener('keydown', handleKeyDown);
    window.removeEventListener('keyup', handleKeyUp);
    window.removeEventListener('pointermove', handleGlobalPointerMove);
    window.removeEventListener('pointerup', handlePointerUp);
    window.removeEventListener('pointercancel', handlePointerUp);
    window.removeEventListener('blur', releaseAll);
    document.removeEventListener('visibilitychange', handleVisibilityChange);
    if (flashTimer !== null) window.clearTimeout(flashTimer);
    if (stickThrottleTimer !== null) window.clearTimeout(stickThrottleTimer);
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

  <!-- Analog Dual Sticks Row (L-Stick + L3 | R-Stick + R3) -->
  <div class="mt-4 grid grid-cols-2 items-center gap-3 border-t border-[var(--border)]/60 pt-3.5">
    <!-- Left Analog Stick -->
    <div class="flex flex-col items-center gap-2">
      <div
        bind:this={leftStickEl}
        role="slider"
        tabindex="-1"
        aria-label="Left Analog Stick"
        aria-valuemin={-32767}
        aria-valuemax={32767}
        aria-valuenow={0}
        onpointerdown={(e) => handleStickPointerDown('left', e)}
        onpointerup={handlePointerUp}
        onpointercancel={handlePointerUp}
        onlostpointercapture={handlePointerUp}
        oncontextmenu={(e) => e.preventDefault()}
        class="relative flex h-[112px] w-[112px] sm:h-[124px] sm:w-[124px] touch-none select-none items-center justify-center rounded-full border-2 transition-colors {disabled || !wsConnected
          ? 'border-[var(--border)] bg-[var(--bg)] opacity-45 cursor-not-allowed'
          : leftStickActive
            ? 'border-[var(--accent)] bg-[var(--accent)]/10 cursor-grabbing'
            : 'border-[var(--border)] bg-[var(--bg)] hover:border-[var(--accent)]/60 cursor-grab'}"
      >
        <div class="pointer-events-none absolute inset-3 rounded-full border border-dashed border-[var(--border)]/60"></div>
        <div
          class="pointer-events-none flex h-11 w-11 items-center justify-center rounded-full border text-xs font-bold shadow-sm transition-colors {leftStickActive
            ? 'border-[var(--accent)] bg-[var(--accent)] text-white'
            : 'border-[var(--border)] bg-[var(--bg-elevated)] text-[var(--fg)]'}"
          style="transform: translate3d({leftKnobX}px, {leftKnobY}px, 0);"
        >
          L
        </div>
      </div>
      <button
        type="button"
        {disabled}
        onpointerdown={(e) => handlePointerDown('l3', e)}
        onpointerup={handlePointerUp}
        onpointercancel={handlePointerUp}
        onlostpointercapture={handlePointerUp}
        oncontextmenu={(e) => e.preventDefault()}
        class="{padBtnBase} h-7 w-14 text-[11px] {isPressed('l3') ? padActive : padIdle}"
      >
        L3
      </button>
    </div>

    <!-- Right Analog Stick -->
    <div class="flex flex-col items-center gap-2">
      <div
        bind:this={rightStickEl}
        role="slider"
        tabindex="-1"
        aria-label="Right Analog Stick"
        aria-valuemin={-32767}
        aria-valuemax={32767}
        aria-valuenow={0}
        onpointerdown={(e) => handleStickPointerDown('right', e)}
        onpointerup={handlePointerUp}
        onpointercancel={handlePointerUp}
        onlostpointercapture={handlePointerUp}
        oncontextmenu={(e) => e.preventDefault()}
        class="relative flex h-[112px] w-[112px] sm:h-[124px] sm:w-[124px] touch-none select-none items-center justify-center rounded-full border-2 transition-colors {disabled || !wsConnected
          ? 'border-[var(--border)] bg-[var(--bg)] opacity-45 cursor-not-allowed'
          : rightStickActive
            ? 'border-[var(--accent)] bg-[var(--accent)]/10 cursor-grabbing'
            : 'border-[var(--border)] bg-[var(--bg)] hover:border-[var(--accent)]/60 cursor-grab'}"
      >
        <div class="pointer-events-none absolute inset-3 rounded-full border border-dashed border-[var(--border)]/60"></div>
        <div
          class="pointer-events-none flex h-11 w-11 items-center justify-center rounded-full border text-xs font-bold shadow-sm transition-colors {rightStickActive
            ? 'border-[var(--accent)] bg-[var(--accent)] text-white'
            : 'border-[var(--border)] bg-[var(--bg-elevated)] text-[var(--fg)]'}"
          style="transform: translate3d({rightKnobX}px, {rightKnobY}px, 0);"
        >
          R
        </div>
      </div>
      <button
        type="button"
        {disabled}
        onpointerdown={(e) => handlePointerDown('r3', e)}
        onpointerup={handlePointerUp}
        onpointercancel={handlePointerUp}
        onlostpointercapture={handlePointerUp}
        oncontextmenu={(e) => e.preventDefault()}
        class="{padBtnBase} h-7 w-14 text-[11px] {isPressed('r3') ? padActive : padIdle}"
      >
        R3
      </button>
    </div>
  </div>

  {#if keyboardEnabled && !disabled}
    <p class="mt-3 rounded-lg bg-[var(--bg)] px-3 py-1.5 font-mono text-[11px] text-[var(--fg-muted)]">
      {appStore.t.hdmi.keyboardHint}
    </p>
  {/if}
</Card>
