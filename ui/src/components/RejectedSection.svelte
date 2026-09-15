<script lang="ts">
  import { untrack } from 'svelte';
  import { listRejections } from '../lib/api';
  import type { Rejection } from '../lib/types';
  import { createPending } from '../lib/pending.svelte';
  import Spinner from './Spinner.svelte';

  interface Props {
    hash: string;
    /** Increment to trigger a re-fetch without changing the hash. */
    refreshTick?: number;
    onrestore: (tag: string, service: string) => void;
  }
  let { hash, refreshTick = 0, onrestore }: Props = $props();

  let open = $state(false);
  let rejections = $state<Rejection[]>([]);
  let loadVersion = 0;
  const loadPending = createPending();

  $effect(() => {
    // Track both hash and refreshTick to re-fetch on either change.
    const h = hash;
    void refreshTick;
    const v = ++loadVersion;
    // untrack: start() reads `shown` ($state); without this the effect would
    // pick up a dependency on it and the 150ms delay-timer flip would re-run
    // the effect, firing a second identical fetch.
    untrack(() => loadPending.start());
    void listRejections(h)
      .then((rej) => {
        if (v === loadVersion) {
          rejections = rej;
        }
      })
      .finally(() => loadPending.end());
  });

  // Timers armed against destroyed $state if a load is in flight at unmount.
  $effect(() => () => loadPending.reset());
</script>

{#if rejections.length > 0}
  <div class="rejected-section">
    <button
      class="head"
      onclick={() => (open = !open)}
      aria-expanded={open}
      aria-label="Rejected tags"
    >
      <span class="chev" class:open>›</span>
      <span class="head-label">REJECTED · {rejections.length}</span>
    </button>

    {#if open}
      <ul class="rows">
        {#each rejections as r (`${r.service}:${r.tag}`)}
          <li class="row">
            <span class="rtag">{r.tag}</span>
            <span class="rsvc">{r.service}</span>
            <button
              class="restore"
              aria-label={`Restore ${r.tag} from ${r.service}`}
              onclick={() => onrestore(r.tag, r.service)}
            >Restore</button>
          </li>
        {/each}
      </ul>
    {/if}
  </div>
{:else if loadPending.busy}
  <div class="rejected-section loading-line" role="status">
    <Spinner size={12} />
    <span class="head-label">REJECTED</span>
    <span class="sr">loading rejected tags</span>
  </div>
{/if}

<style>
  .rejected-section {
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
    height: 24px;
    padding: 0 8px;
    background: var(--ink-900);
    border: 1px solid var(--line);
    border-radius: 6px;
  }
  .rtag {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font: 500 11.5px/1 var(--mono);
    color: var(--text);
  }
  .rsvc {
    font: 500 10px/1 var(--mono);
    color: var(--text-faint);
    flex: none;
  }
  /* Restore: ghost / micro button per DESIGN §5 */
  .restore {
    flex: none;
    background: transparent;
    border: 0;
    padding: 0;
    color: var(--text-faint);
    font: 500 10px/1 var(--mono);
    cursor: pointer;
    transition: color 0.15s;
  }
  .restore:hover {
    color: var(--accent);
  }

  @media (prefers-reduced-motion: reduce) {
    .chev {
      transition: none;
    }
    .restore {
      transition: none;
    }
  }
</style>
