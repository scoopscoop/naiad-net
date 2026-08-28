<script lang="ts">
  import type { Snippet } from 'svelte';
  import { listPlugins, reloadPlugins } from '../lib/api';
  import type { PluginDto } from '../lib/types';
  import PluginSettingsForm from './PluginSettingsForm.svelte';

  let {
    hydrusBody,
  }: {
    hydrusBody: Snippet;
  } = $props();

  let plugins = $state<PluginDto[]>([]);
  let listError = $state<string | null>(null);
  let loaded = $state(false);
  let reloading = $state(false);
  let reloadedTick = $state(0);
  let reloadMessage = $state('');
  let expanded = $state<Set<string>>(new Set());

  $effect(() => {
    void fetchPlugins();
  });

  async function fetchPlugins() {
    try {
      plugins = await listPlugins();
      listError = null;
    } catch (e) {
      listError = (e as Error).message;
    } finally {
      loaded = true;
    }
  }

  function isBroken(p: PluginDto): boolean {
    return p.state === 'failed' || p.state === 'quarantined';
  }

  async function doReload() {
    if (reloading) return;
    reloading = true;
    try {
      const before = plugins.length;
      await reloadPlugins();
      plugins = await listPlugins();
      listError = null;
      reloadMessage = reloadOutcome(before, plugins);
      reloadedTick++;
    } catch (e) {
      listError = (e as Error).message;
    } finally {
      reloading = false;
    }
  }

  function reloadOutcome(before: number, after: PluginDto[]): string {
    const added = after.length - before;
    const broken = after.filter(isBroken).length;
    const parts: string[] = [`${after.length} plugin${after.length === 1 ? '' : 's'}`];
    if (added > 0) parts.push(`${added} new`);
    else if (added < 0) parts.push(`${-added} removed`);
    if (broken > 0) parts.push(`${broken} failed`);
    return `Reloaded · ${parts.join(' · ')}`;
  }

  function toggle(id: string) {
    const next = new Set(expanded);
    if (next.has(id)) {
      next.delete(id);
    } else {
      next.add(id);
    }
    expanded = next;
  }

  function refreshList() {
    void fetchPlugins();
  }

  function stateClass(state: string): string {
    if (state === 'live') return 'state-ok';
    if (state === 'unspawned') return 'state-mute';
    return 'state-danger';
  }

  const hasExternal = $derived(plugins.some((p) => p.kind === 'external'));
</script>

<div class="plugin-list">
  <div class="list-header">
    <span class="list-label">PLUGINS</span>
    <button
      class="action-btn"
      onclick={doReload}
      disabled={reloading}
      aria-label="reload plugins"
      aria-busy={reloading}
    >
      {reloading ? 'Reloading…' : 'Reload'}
    </button>
  </div>

  {#if listError}
    <p class="import-error">{listError}</p>
  {/if}

  {#if !loaded && !listError}
    <p class="loading-line" role="status">Loading plugins…</p>
  {/if}

  {#key reloadedTick}
    {#if reloadedTick > 0}
      <p class="reloaded-flash" role="status">{reloadMessage}</p>
    {/if}
  {/key}

  <div class="cards">
    {#each plugins as p (p.id)}
      {@const isExpanded = expanded.has(p.id)}
      {@const bodyId = `plugin-body-${p.id}`}
      <div class="plugin-card">
        <button
          class="card-header"
          aria-expanded={isExpanded}
          aria-controls={bodyId}
          onclick={() => toggle(p.id)}
        >
          <span class="chevron" aria-hidden="true">{isExpanded ? '▾' : '▸'}</span>
          <span class="plugin-name">{p.name}</span>
          <span class="plugin-meta">
            <span class="kind-text">{p.kind}</span>
            <span class="sep"> · </span>
            <span class={stateClass(p.state)} data-state={p.state}>{p.state}</span>
          </span>
        </button>

        {#if isExpanded}
          <div class="card-body" id={bodyId}>
            {#if isBroken(p) && p.reason}
              <p class="fail-reason" role="status">
                <span class="fail-label">{p.state === 'quarantined' ? 'Quarantined' : 'Failed'}:</span>
                {p.reason}
              </p>
            {/if}
            {#if p.id === 'hydrus'}
              {@render hydrusBody()}
            {:else if p.kind === 'builtin'}
              <p class="sync-caption">Configured from the Sync tab — nothing to set here.</p>
            {:else}
              <PluginSettingsForm
                pluginId={p.id}
                pluginState={p.state}
                onsaved={refreshList}
                onreload={doReload}
              />
            {/if}
          </div>
        {/if}
      </div>
    {/each}
  </div>

  {#if plugins.length > 0 && !hasExternal}
    <p class="import-note">
      No external plugins found. Naiad looks for a <code>plugins/</code> directory beside your
      database, or a directory set by <code>[plugins].dir</code> in <code>naiad.toml</code>, the
      <code>NAIAD_PLUGINS_DIR</code> environment variable, or <code>--plugins-dir</code>. Drop a
      plugin folder there and press Reload.
    </p>
  {/if}
</div>

<style>
  .plugin-list {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .list-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    margin-bottom: 4px;
  }

  .list-label {
    font: 600 10px/1 var(--mono);
    letter-spacing: 0.1em;
    text-transform: uppercase;
    color: var(--text-mute);
  }

  .action-btn {
    height: 30px;
    padding: 0 12px;
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    background: var(--ink-900);
    color: var(--accent);
    font: 600 11px/1 var(--mono);
    cursor: pointer;
    flex-shrink: 0;
  }

  .action-btn:hover:not(:disabled) {
    border-color: var(--accent);
  }

  .action-btn:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .import-error {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--err);
  }

  .loading-line {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-mute);
  }

  .reloaded-flash {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-mute);
    animation: saved-fade 2.5s forwards;
  }

  @keyframes saved-fade {
    0%   { opacity: 1; }
    60%  { opacity: 1; }
    100% { opacity: 0; }
  }

  .cards {
    display: flex;
    flex-direction: column;
    gap: 0;
  }

  .plugin-card {
    background: var(--ink-900);
    border: 1px solid var(--line);
    border-radius: 9px;
    overflow: hidden;
    margin-bottom: 6px;
  }

  .plugin-card:last-child {
    margin-bottom: 0;
  }

  .card-header {
    display: flex;
    align-items: center;
    gap: 8px;
    width: 100%;
    padding: 9px 12px;
    background: transparent;
    border: none;
    cursor: pointer;
    text-align: left;
    color: var(--text);
  }

  .card-header:hover .chevron,
  .card-header:focus-visible .chevron {
    color: var(--accent);
  }

  .card-header:focus-visible {
    outline: 1px solid var(--accent);
    outline-offset: -2px;
  }

  .chevron {
    color: var(--text-mute);
    font-size: 16px;
    line-height: 1;
    flex-shrink: 0;
    user-select: none;
  }

  .plugin-name {
    font: 500 12px/1 var(--mono);
    color: var(--text);
    flex-shrink: 0;
  }

  .plugin-meta {
    font: 500 11.5px/1 var(--mono);
    color: var(--text-mute);
    margin-left: auto;
  }

  .kind-text {
    color: var(--text-mute);
  }

  .sep {
    color: var(--text-mute);
  }

  .state-ok {
    color: var(--ok);
  }

  .state-mute {
    color: var(--text-mute);
  }

  .state-danger {
    color: var(--err);
  }

  .card-body {
    padding: 12px;
    border-top: 1px solid var(--line);
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  .sync-caption {
    margin: 0;
    font: 500 11.5px/1.4 var(--mono);
    color: var(--text-faint);
  }

  .fail-reason {
    margin: 0;
    padding: 8px 10px;
    border: 1px solid var(--line);
    border-left: 2px solid var(--err);
    border-radius: 6px;
    background: var(--ink-900);
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-dim);
    word-break: break-word;
  }

  .fail-label {
    color: var(--err);
    font-weight: 600;
  }

  .import-note {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-mute);
    padding: 8px 0;
  }

  .import-note code {
    font: inherit;
    color: var(--text-dim);
  }
</style>
