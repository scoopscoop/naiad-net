<script lang="ts">
  import type { Snippet } from 'svelte';

  interface Props {
    label: string;
    collapsed: boolean;
    ontoggle: () => void;
    /** Optional right-side content (e.g. the "+ pin" button in SAVED). */
    right?: Snippet;
  }
  let { label, collapsed, ontoggle, right }: Props = $props();
</script>

<div class="section-header" class:has-right={!!right}>
  <button class="section-toggle" aria-expanded={!collapsed} onclick={ontoggle}>
    <span class="chevron" class:open={!collapsed}>▸</span>
    {label}
  </button>
  {#if right}
    {@render right()}
  {/if}
</div>

<style>
  .section-header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    margin: 14px 6px 8px;
  }
  .section-toggle {
    display: flex;
    align-items: center;
    gap: 4px;
    border: 0;
    background: transparent;
    font: 600 10px/1 var(--mono);
    letter-spacing: 0.1em;
    color: var(--text-mute);
    cursor: pointer;
    padding: 0;
    text-align: left;
  }
  .section-toggle:hover {
    color: var(--text-dim);
  }
  .section-toggle:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .chevron {
    display: inline-block;
    font-style: normal;
    transition: transform 0.15s ease;
    transform: rotate(0deg);
  }
  .chevron.open {
    transform: rotate(90deg);
  }
</style>
