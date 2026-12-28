<script lang="ts">
  import type { Snippet } from 'svelte';

  export type ButtonVariant = 'primary' | 'secondary' | 'outline' | 'ghost' | 'danger';
  export type ButtonSize = 'sm' | 'md';

  let {
    variant = 'secondary',
    size = 'md',
    type = 'button',
    disabled = false,
    loading = false,
    className = '',
    title = '',
    onclick,
    children,
  }: {
    variant?: ButtonVariant;
    size?: ButtonSize;
    type?: 'button' | 'submit' | 'reset';
    disabled?: boolean;
    loading?: boolean;
    className?: string;
    title?: string;
    onclick?: (ev: MouseEvent) => void;
    children: Snippet;
  } = $props();

  const variants: Record<ButtonVariant, string> = {
    primary: 'bg-sky-600 text-white hover:bg-sky-500 border-transparent shadow-xs',
    secondary: 'bg-[var(--bg-subtle)] text-[var(--fg)] hover:bg-[var(--border)] border-[var(--border)]',
    outline: 'bg-transparent text-[var(--fg)] hover:bg-[var(--bg-subtle)] border-[var(--border-strong)]',
    ghost: 'bg-transparent text-[var(--fg-muted)] hover:text-[var(--fg)] hover:bg-[var(--bg-subtle)] border-transparent',
    danger: 'bg-rose-600 text-white hover:bg-rose-500 border-transparent shadow-xs',
  };

  const sizes: Record<ButtonSize, string> = {
    sm: 'h-8 px-2.5 text-xs gap-1.5',
    md: 'h-9 px-3.5 text-sm gap-2',
  };
</script>

<button
  {type}
  {title}
  disabled={disabled || loading}
  {onclick}
  class="inline-flex cursor-pointer items-center justify-center rounded-lg border font-medium transition-colors focus:outline-none focus:ring-2 focus:ring-[var(--ring)] disabled:cursor-not-allowed disabled:opacity-50 {variants[variant]} {sizes[size]} {className}"
>
  {#if loading}
    <span class="h-3.5 w-3.5 animate-spin rounded-full border-2 border-current border-t-transparent"></span>
  {/if}
  {@render children()}
</button>
