<script lang="ts">
  let { className = 'h-5 w-full' }: { className?: string } = $props();
</script>

<div class="animate-pulse rounded-md bg-[var(--bg-subtle)] {className}"></div>
