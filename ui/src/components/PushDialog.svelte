<script lang="ts">
  import { onMount, untrack } from 'svelte';
  import { trapFocus } from '../lib/focus-trap';
  import { modalLayer } from '../lib/modal-stack.svelte';
  import { pushPreview } from '../lib/api';
  import { runPushTags } from '../lib/push-runner';
  import type { PushPreviewDto } from '../lib/types';

  interface Props {
    /** BLAKE3 hex hashes of the files to push tags for. Empty when
     *  `wholeLibrary` is set — the daemon resolves that file set itself. */
    hashes: string[];
    /** Push every file in the library (#295), from the Settings repo row. */
    wholeLibrary?: boolean;
    /** Attached subscribed repo names, in listRepos() order. Non-empty — the
     *  menu rows that open this dialog are absent at zero repos (§8.2). */
    repos: string[];
    /** Called on cancel AND immediately after a confirm — the progress lives
     *  in the activity indicator, not in a modal the user sits and watches. */
    onclose: () => void;
    /** Fires when the started push settles, so the caller can refresh tags. */
    onsettled?: (ok: boolean) => void;
  }
  let { hashes, wholeLibrary = false, repos, onclose, onsettled }: Props = $props();

  // untrack: `repos` is reactive (a prop) but only its value at mount matters
  // here — the picker's own `repo` state, not a live mirror of `repos[0]`.
  let repo = $state(untrack(() => repos[0] ?? ''));
  let preview = $state<PushPreviewDto | null>(null);
  let failed = $state(false);
  let ticked = $state<Set<number>>(new Set());
  // One ref per service checkbox, in render order. An array (not a
  // `bind:this` on "the first one") because which row is first-and-enabled is
  // only known after the preview lands, and `bind:this` takes a plain
  // reference, never a conditional expression.
  let rowEls: HTMLInputElement[] = [];
  let repoEls: HTMLButtonElement[] = [];
  let cancelEl = $state<HTMLButtonElement | undefined>();
  let seq = 0;

  /** Rows that could still contribute something. */
  const pending = (s: { mappings: number; pushed: number }) => s.mappings - s.pushed;
  const services = $derived(preview?.services ?? []);
  const total = $derived(
    services.filter((s) => ticked.has(s.id)).reduce((n, s) => n + pending(s), 0),
  );
  // Collapses the row list into one friendly sentence only once there is more
  // than one row that would otherwise all read "all pushed" — a single
  // already-done row is still worth seeing (and its CTA disabled) rather than
  // being replaced by a page-level banner.
  const everythingPushed = $derived(
    services.length > 0 && services.every((s) => pending(s) === 0),
  );

  async function load() {
    const mine = ++seq;
    failed = false;
    preview = null;
    try {
      const p = await pushPreview(repo, hashes, wholeLibrary);
      if (mine !== seq) return; // a later repo change won the race
      preview = p;
      // The preview's own defaults, and nothing else. An earlier draft of
      // §8.2 also force-ticked "the tag's supplying service" when the dialog
      // was opened from a tag menu; that is dropped (spec amendment
      // 2026-09-03) because no tag→local-service-id path exists.
      ticked = new Set(p.services.filter((s) => s.selected).map((s) => s.id));
    } catch {
      if (mine !== seq) return;
      failed = true;
    }
  }

  onMount(() => {
    void load().then(() => {
      // Focus the first row that can actually be toggled, else Cancel.
      (rowEls.find((el) => el && !el.disabled) ?? cancelEl)?.focus();
    });
  });

  function toggle(id: number) {
    const next = new Set(ticked);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    ticked = next;
  }

  function confirm() {
    if (total <= 0) return;
    const chosen = services.filter((s) => ticked.has(s.id)).map((s) => s.id);
    // Capture the request before closing: onclose clears the parent's
    // selection, which immediately invalidates reactive props like hashes.
    const request = { repo, hashes: [...hashes], services: chosen, wholeLibrary, onSettled: onsettled };
    // Close before starting the job; progress lives in the activity indicator.
    onclose();
    runPushTags(request);
  }

  /** Move focus within a list of elements, clamped at both ends. */
  function step(list: HTMLElement[], from: HTMLElement, delta: number) {
    const live = list.filter((el) => el && !(el as HTMLInputElement).disabled);
    const at = live.indexOf(from);
    const to = Math.max(0, Math.min(live.length - 1, at + delta));
    live[to]?.focus();
  }

  /** ↑/↓ move between service rows. Space is the checkbox's own behaviour.
   *  Enter is deliberately NOT handled here: §8.3 says Enter confirms from
   *  anywhere **except** a toggle, so the dialog-level handler owns it and
   *  this one swallows Enter so it cannot bubble up to confirm. */
  function rowKey(e: KeyboardEvent) {
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      step(rowEls, e.currentTarget as HTMLElement, e.key === 'ArrowDown' ? 1 : -1);
    } else if (e.key === 'Enter') {
      // Focused on a toggle: Enter does nothing at all.
      e.preventDefault();
      e.stopPropagation();
    }
  }

  /** ↑/↓ move between repo rows AND select, the standard radiogroup contract. */
  function repoKey(e: KeyboardEvent, index: number) {
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
    e.preventDefault();
    const to = (index + (e.key === 'ArrowDown' ? 1 : -1) + repos.length) % repos.length;
    repo = repos[to];
    repoEls[to]?.focus();
    void load();
  }
</script>

<button class="backdrop" onclick={onclose} aria-label="dismiss push dialog" tabindex="-1"></button>

<!-- svelte-ignore a11y_interactive_supports_focus -->
<div
  class="modal"
  role="dialog"
  aria-label={repo ? `Push tags to ${repo}` : 'Push tags'}
  aria-modal="true"
  tabindex="-1"
  use:trapFocus
  use:modalLayer={'push'}
  onkeydown={(e) => {
    if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); onclose(); }
    // §8.3: Enter confirms from anywhere in the dialog. `rowKey` stops the
    // event on a focused checkbox, so "except a toggle" holds without this
    // handler having to know what a toggle is.
    else if (e.key === 'Enter') { e.preventDefault(); confirm(); }
  }}
  onclick={(e) => e.stopPropagation()}
>
  <h2 class="title">{repo ? `Push tags to ${repo}` : 'Push tags'}</h2>

  {#if repos.length > 1}
    <div class="repos" role="radiogroup" aria-label="repository">
      {#each repos as r, ri (r)}
        <button
          type="button"
          role="radio"
          aria-checked={r === repo}
          class="repo-row"
          class:on={r === repo}
          bind:this={repoEls[ri]}
          onclick={() => { repo = r; void load(); }}
          onkeydown={(e) => repoKey(e, ri)}
        >{r}</button>
      {/each}
    </div>
  {/if}

  {#if failed}
    <p class="body-copy">Couldn't read this selection. Close and try again.</p>
  {:else if preview === null}
    <p class="body-copy">reading this selection…</p>
  {:else if services.length === 0}
    <p class="body-copy">Nothing here is tagged locally yet.</p>
  {:else if everythingPushed}
    <p class="body-copy">Everything here is already on {repo}.</p>
  {:else}
    <p class="help">each tag is pushed from the service that supplies it</p>
    <div class="rows">
      {#each services as s, i (s.id)}
        {@const done = s.mappings - s.pushed === 0}
        <label class="row" class:done>
          <input
            type="checkbox"
            aria-label={s.name}
            checked={ticked.has(s.id)}
            disabled={done}
            bind:this={rowEls[i]}
            onchange={() => toggle(s.id)}
            onkeydown={rowKey}
          />
          <span class="name">{s.name}</span>
          <span class="origin-chip">{s.origin ?? 'manual'}</span>
          <span class="count">
            {#if done}all pushed
            {:else if s.pushed > 0}{s.mappings} tags · {s.pushed} already there
            {:else}{s.mappings} tags{/if}
          </span>
        </label>
      {/each}
    </div>
    {#if preview.skipped_files > 0}
      <p class="note">
        {preview.skipped_files} file{preview.skipped_files === 1 ? '' : 's'} aren't in the
        library any more — they'll be left out.
      </p>
    {/if}
    {#if total === 0}
      <p class="note">Everything from these services is already on {repo}.</p>
    {/if}
  {/if}

  <div class="actions">
    <button class="btn-cancel" bind:this={cancelEl} onclick={onclose}>Cancel</button>
    {#if preview !== null && !failed && services.length > 0 && !everythingPushed}
      <button class="btn-cta" disabled={total === 0} onclick={confirm}>Push {total} tags</button>
    {/if}
  </div>
</div>

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: 9;
    border: 0;
    padding: 0;
    background: var(--overlay-backdrop);
    cursor: default;
  }
  .modal {
    position: fixed;
    z-index: 10;
    top: 50%;
    left: 50%;
    transform: translate(-50%, -50%);
    width: min(520px, 94vw);
    padding: 20px;
    background: var(--ink-800);
    border: 1px solid var(--line);
    border-radius: 11px;
    box-shadow: var(--shadow-modal);
    display: flex;
    flex-direction: column;
    gap: 14px;
    outline: none;
  }
  .title {
    margin: 0;
    font: 600 14px/1 var(--mono);
    color: var(--text);
  }
  .body-copy {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-mute);
  }
  .actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 2px;
  }
  /* Outline accent — the Cancel workhorse */
  .btn-cancel {
    height: 30px;
    padding: 0 12px;
    background: var(--ink-900);
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    color: var(--accent);
    font: 600 11px/1 var(--mono);
    cursor: pointer;
    transition: border-color 0.15s;
  }
  .btn-cancel:hover {
    border-color: var(--accent);
  }
  /* Single CTA — Dusk Periwinkle gradient fill */
  .btn-cta {
    height: 32px;
    padding: 0 14px;
    background: var(--accent-grad);
    border: 0;
    border-radius: 8px;
    color: var(--on-accent);
    font: 600 12px/1 var(--mono);
    cursor: pointer;
  }
  .btn-cta:hover {
    filter: brightness(1.06);
  }
  .btn-cta:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .btn-cta:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .repos {
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .repo-row {
    height: 28px;
    padding: 0 10px;
    display: flex;
    align-items: center;
    background: var(--ink-900);
    border: 1px solid var(--line-soft);
    border-radius: 7px;
    color: var(--text-mute);
    font: 500 12px/1 var(--mono);
    cursor: pointer;
    text-align: left;
  }
  .repo-row.on {
    border-color: var(--accent);
    color: var(--text);
  }
  .repo-row:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  .help {
    margin: 0;
    font: 500 11px/1.4 var(--mono);
    color: var(--text-faint);
  }

  .rows {
    display: flex;
    flex-direction: column;
    gap: 6px;
    max-height: 260px;
    overflow-y: auto;
  }
  .row {
    display: flex;
    align-items: center;
    gap: 8px;
    height: 32px;
    padding: 0 10px;
    background: var(--ink-900);
    border: 1px solid var(--line-soft);
    border-radius: 7px;
    cursor: pointer;
  }
  .row.done {
    opacity: 0.5;
    cursor: default;
  }
  .row input[type='checkbox'] {
    flex: none;
    accent-color: var(--accent);
  }
  .name {
    flex: 1;
    min-width: 0;
    font: 500 12px/1 var(--mono);
    color: var(--text);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  /* Copied verbatim from TagGroupList.svelte's .origin-chip rule. */
  .origin-chip {
    flex: none;
    font: 500 10px/1 var(--mono);
    color: var(--text-faint);
    background: var(--raise);
    padding: 1px 4px;
    border-radius: 4px;
  }
  .count {
    flex: none;
    font: 500 10.5px/1 var(--mono);
    color: var(--text-faint);
  }

  .note {
    margin: 0;
    font: 500 11px/1.4 var(--mono);
    color: var(--text-faint);
  }
</style>
