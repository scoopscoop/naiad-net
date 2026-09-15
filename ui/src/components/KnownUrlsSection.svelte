<script lang="ts">
  import { untrack } from 'svelte';
  import { fileUrls } from '../lib/api';
  import type { FileUrlItem } from '../lib/types';
  import { createPending } from '../lib/pending.svelte';
  import Spinner from './Spinner.svelte';

  interface Props {
    hash: string;
    /** Increment to trigger a re-fetch without changing the hash. */
    refreshTick?: number;
  }
  let { hash, refreshTick = 0 }: Props = $props();

  let open = $state(false);
  let urls = $state<FileUrlItem[]>([]);
  let loadVersion = 0;
  const loadPending = createPending();

  $effect(() => {
    const h = hash;
    void refreshTick;
    const v = ++loadVersion;
    // untrack: start() reads `shown` ($state); without this the effect would
    // pick up a dependency on it and the 150ms delay-timer flip would re-run
    // the effect, firing a second identical fetch.
    untrack(() => loadPending.start());
    void fileUrls(h)
      .then((result) => {
        if (v === loadVersion) {
          urls = result;
        }
      })
      .finally(() => loadPending.end());
  });

  // Timers armed against destroyed $state if a load is in flight at unmount.
  $effect(() => () => loadPending.reset());

  /**
   * A URL is only safe to open if it parses as absolute http(s). The daemon's
   * M2 normalization already rejects non-http(s) on the plugin apply path, but
   * manual sources and pre-existing rows are not guaranteed clean — guard the
   * scheme here so a stored `javascript:`/`data:`/`file:` URL can never be
   * launched from the UI.
   */
  function isOpenableUrl(url: string): boolean {
    try {
      const scheme = new URL(url).protocol;
      return scheme === 'http:' || scheme === 'https:';
    } catch {
      return false;
    }
  }

  function openInBrowser(url: string) {
    if (!isOpenableUrl(url)) return;
    window.open(url, '_blank', 'noopener,noreferrer');
  }

  async function copyUrl(url: string) {
    try {
      await navigator.clipboard.writeText(url);
    } catch {
      // Non-fatal: clipboard permission denial is not actionable from here.
    }
  }
</script>

{#if urls.length > 0}
  <div class="urls-section">
    <button
      class="head"
      onclick={() => (open = !open)}
      aria-expanded={open}
      aria-label="Known URLs"
    >
      <span class="chev" class:open>›</span>
      <span class="head-label">KNOWN URLS · {urls.length}</span>
    </button>

    {#if open}
      <ul class="rows">
        {#each urls as item (item.url)}
          <li class="row">
            <span class="url-text">{item.url}</span>
            {#if item.origin}
              <span class="chip origin">{item.origin}</span>
            {/if}
            {#if isOpenableUrl(item.url)}
              <button
                class="action"
                title="Open in browser"
                aria-label="Open {item.url} in browser"
                onclick={() => openInBrowser(item.url)}
              >open</button>
            {/if}
            <button
              class="action"
              title="Copy URL"
              aria-label="Copy {item.url}"
              onclick={() => copyUrl(item.url)}
            >copy</button>
          </li>
        {/each}
      </ul>
    {/if}
  </div>
{:else if loadPending.busy}
  <div class="urls-section loading-line" role="status">
    <Spinner size={12} />
    <span class="head-label">KNOWN URLS</span>
    <span class="sr">loading known urls</span>
  </div>
{/if}

<style>
  .urls-section {
    margin-top: 10px;
  }
  .loading-line {
    display: flex;
    align-items: center;
    gap: 5px;
  }
  .sr {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
  .head {
    display: flex;
    align-items: center;
    gap: 5px;
    background: transparent;
    border: 0;
    padding: 0;
    cursor: pointer;
    width: 100%;
    text-align: left;
  }
  .chev {
    display: inline-block;
    color: var(--text-mute);
    font: 500 14px/1 var(--mono);
    transition: transform 0.15s;
  }
  .chev.open {
    transform: rotate(90deg);
  }
  .head-label {
    font: 600 10px/1 var(--mono);
    letter-spacing: 0.1em;
    text-transform: uppercase;
    color: var(--text-faint);
  }
  .head:hover .chev {
    color: var(--accent);
  }
  .head:hover .head-label {
    color: var(--text-dim);
  }
  .rows {
    list-style: none;
    margin: 6px 0 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .row {
    display: flex;
    align-items: center;
    gap: 6px;
    min-height: 26px;
    padding: 4px 8px;
    background: var(--ink-900);
    border: 1px solid var(--line);
    border-radius: 6px;
  }
  .url-text {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font: 500 11.5px/1 var(--mono);
    color: var(--text-dim);
  }
  .chip {
    flex: none;
    font: 600 10px/1 var(--mono);
    letter-spacing: 0.05em;
    padding: 2px 5px;
    border-radius: 4px;
    background: var(--raise);
    color: var(--text-mute);
  }
  .action {
    flex: none;
    background: transparent;
    border: 0;
    padding: 0;
    color: var(--text-faint);
    font: 500 10px/1 var(--mono);
    cursor: pointer;
    transition: color 0.15s;
  }
  .action:hover {
    color: var(--accent);
  }
  .action:focus-visible {
    outline: 1px solid var(--accent);
    outline-offset: 2px;
  }

  @media (prefers-reduced-motion: reduce) {
    .chev {
      transition: none;
    }
    .action {
      transition: none;
    }
  }
</style>
