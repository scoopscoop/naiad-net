<script lang="ts">
  import { onDestroy } from 'svelte';
  import type { ManualTags } from '../lib/manual-tags.svelte';
  import { createPending } from '../lib/pending.svelte';
  import Spinner from './Spinner.svelte';

  let { state, disabled = false }: { state: ManualTags; disabled?: boolean } = $props();
  const pending = createPending();
  $effect(() => {
    if (state.busy) {
      pending.start();
      return () => pending.end();
    }
  });
  onDestroy(() => pending.reset());
</script>

<div class="manual-tags">
  <form onsubmit={(event) => { event.preventDefault(); if (!disabled) void state.add(); }}>
    <label>
      <span class="label">Manual tags</span>
      <input
        aria-label="Manual tag"
        placeholder="namespace:tag"
        bind:value={state.tag}
        disabled={disabled || state.busy}
        autocomplete="off"
      />
    </label>
    <button type="submit" disabled={disabled || state.busy || !state.tag.trim() || state.total === 0}>
      Add to all {state.total} {state.total === 1 ? 'file' : 'files'}
    </button>
  </form>
  <div class="status" role="status">
    {#if pending.busy}<Spinner />{/if}
    {#if state.busy}
      Adding tag · {state.done}/{state.total} files
    {:else if state.error}
      <span class="error">{state.error}</span>
    {:else if state.message}
      {state.message}
    {:else}
      Saves locally for every file in this session.
    {/if}
  </div>
  {#if state.error && state.detail}
    <details><summary>Details</summary><p>{state.detail}</p></details>
  {/if}
</div>

<style>
  .manual-tags {
    flex: none;
    padding: 10px 14px;
    background: var(--ink-800);
    border-bottom: 1px solid var(--line);
  }
  form, label { display: flex; align-items: center; gap: 10px; }
  form { flex-wrap: wrap; }
  label { flex: 1; min-width: 180px; }
  .label { color: var(--text-dim); font-size: 11px; text-transform: uppercase; letter-spacing: .06em; }
  input {
    flex: 1;
    min-width: 80px;
    height: 32px;
    padding: 0 10px;
    background: var(--ink-900);
    color: var(--text);
    border: 1px dashed var(--line-soft);
    border-radius: 8px;
    font: inherit;
    font-size: 12px;
  }
  input::placeholder { color: var(--text-faint); }
  input:focus { outline: none; border-color: var(--accent); }
  button {
    min-height: 32px;
    padding: 0 10px;
    background: var(--raise);
    color: var(--accent);
    border: 1px solid var(--line-soft);
    border-radius: 6px;
    font: inherit;
    font-size: 12px;
    cursor: pointer;
  }
  button:focus-visible { outline: 1px solid var(--accent); outline-offset: 2px; }
  button:disabled, input:disabled { opacity: .5; cursor: default; }
  .status { display: flex; align-items: center; gap: 6px; margin-top: 6px; color: var(--text-mute); font-size: 11px; }
  .error { color: var(--err); }
  details { margin-top: 6px; color: var(--text-dim); font-size: 11px; }
  summary { cursor: pointer; }
  p { overflow-wrap: anywhere; }
</style>
