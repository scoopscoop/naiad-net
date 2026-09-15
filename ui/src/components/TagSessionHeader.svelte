<script lang="ts">
  import type { TaggerMethod } from '../lib/types';
  import Spinner from './Spinner.svelte';
  import { busyWriteLabel } from '../lib/tag-write-progress';

  interface Props {
    methods: TaggerMethod[];
    /** The currently-selected plugin ids (checklist). A single selected id
     *  matches today's single-method behaviour; zero disables Run. */
    selected: string[];
    /** Full caption text for where the selected method reads from, rendered
     *  verbatim (e.g. "reads Hydrus DB · hydrusdb"), or null when the method
     *  has no known source or multiple methods are selected. */
    sourceLabel: string | null;
    /** Optional tooltip elaborating on the source (e.g. the full DB path). */
    sourceTitle: string | null;
    running: boolean;
    /** True while the SSE stream is reconnecting after an unexpected drop (§9.4).
     *  Shows an indeterminate bar with "reconnecting…" label instead of the normal
     *  progress readout so the UI never looks idle during backoff. */
    reconnecting?: boolean;
    /** When true the selected method's source is known-unconfigured (no Hydrus
     *  DB / no subscribed repos), so a run could only error every row — Run is
     *  blocked rather than letting the user launch a doomed run. (review B7) */
    runBlocked: boolean;
    canApply: boolean;
    /** True while an apply write is in flight — flips the CTA to "Applying…" so
     *  the write never looks idle (CLAUDE.md progress mandate). */
    applying: boolean;
    /** True once a successful apply has latched the session behind its
     *  confirmation banner. Run is disabled while applied so a restart can't
     *  reset the reviewed rows out from under the banner (which would leave a
     *  stale "Applied N tags" bar and a dead Undo). Undo/Close reopen the
     *  session and re-enable Run. (review B13) */
    applied: boolean;
    acceptedCount: number;
    /** True while the run is in its known-tags prep phase (before any stream
     *  opens). Switches the progress label to "known tags" so a long prep over
     *  a huge file set reads as work, not a hang. The parent passes the prep
     *  counters through unitsDone/unitsTotal while this is set. */
    preparing?: boolean;
    /** True while a durable session is rehydrating (§9.6). Like `preparing` it
     *  labels the progress count "files", but it also keeps Run and the method
     *  menu disabled — the session is not yet reviewable. */
    hydrating?: boolean;
    /** Aggregate progress done units (files × methods processed so far). */
    unitsDone: number;
    /** Aggregate progress total units (files × selected methods at run start). */
    unitsTotal: number;
    /** Live run tally, maintained incrementally by the store. Surfaced next to
     *  the progress readout *during* a run (not prep/hydrate) so a long 90k-file
     *  run states how it is turning out as it goes — a tagger flooding errors, or
     *  producing zero new tags, is visible immediately instead of only in the
     *  end-of-run summary (CLAUDE.md "never look idle mid-work"). Both default 0
     *  so callers/tests that don't pass them render exactly as before. */
    runWithTags?: number;
    runErrored?: number;
    /** Optional time-remaining estimate string (e.g. "~4 min left"), computed by
     *  the parent from observed throughput (§9.11). Rendered after the count/tally
     *  during a live run so a long 90k-file run tells the user how long is left,
     *  not just how far along it is. Null until the estimate is meaningful. */
    eta?: string | null;
    showProgress: boolean;
    /** Files in the in-flight apply write, and how many have settled so far —
     *  renders "Applying… N/M files" instead of a bare "Applying…" while the
     *  write is in flight, so a long apply never looks idle (CLAUDE.md
     *  progress mandate). Both default 0, which renders the bare label
     *  (0 total = not yet known, e.g. during the pre-request curated-map walk). */
    applyingDone?: number;
    applyingTotal?: number;
    /** Called when the user toggles a method in the checklist. Menu stays open. */
    ontoggle: (id: string) => void;
    onrun: () => void;
    oncancel: () => void;
    onapply: () => void;
  }
  let {
    methods, selected, sourceLabel, sourceTitle, running, reconnecting = false, preparing = false, hydrating = false, runBlocked, canApply,
    applying, applied, acceptedCount, unitsDone, unitsTotal, runWithTags = 0, runErrored = 0, eta = null, showProgress,
    applyingDone = 0, applyingTotal = 0,
    ontoggle, onrun, oncancel, onapply,
  }: Props = $props();

  /** Interactions that must be locked while a run is live *or* the session is
   *  still rehydrating (rows not yet built). Run stays visible-but-disabled
   *  during hydration (no Cancel — there is no stream to abort). */
  const locked = $derived(running || hydrating);

  let menuOpen = $state(false);
  /** Trigger label: shows method name for single selection, "N methods" for
   *  multi, "Select methods" for none. */
  const currentName = $derived(
    selected.length === 0
      ? 'Select methods'
      : selected.length === 1
        ? (methods.find((m) => m.id === selected[0])?.name ?? 'Select method')
        : `${selected.length} methods`,
  );
  const frac = $derived(unitsTotal > 0 ? Math.min(1, unitsDone / unitsTotal) : 0);
  /** "known tags" during the prep phase; else "files" when single method
   *  selected (one lookup per file = a file unit); "lookups" when multiple
   *  (the unit is a file × method lookup pair). */
  const progressUnit = $derived(
    hydrating ? 'files' : preparing ? 'known tags' : selected.length <= 1 ? 'files' : 'lookups',
  );
  /** Show the live run tally only while streams are actually running — not
   *  during the known-tags prep phase (unitsDone counts known tags then) nor a
   *  rehydrate (no run tally yet). */
  const liveTally = $derived(running && !preparing && !hydrating);

  // Real keyboard menu (review B9): a live DOM focus cursor over the items so
  // the popover behaves like an ARIA menu (arrow/Home/End to move, Enter/Space
  // to toggle, Escape to close) rather than relying on Tab + onfocusout alone.
  let triggerEl = $state<HTMLButtonElement | null>(null);
  let itemEls = $state<HTMLButtonElement[]>([]);
  let focusedIndex = $state(-1);

  function openMenu(startAt: 'selected' | 'first' | 'last') {
    if (locked) return;
    const firstSelIdx = methods.findIndex((m) => selected.includes(m.id));
    focusedIndex =
      startAt === 'last' ? methods.length - 1
      : startAt === 'first' ? 0
      : firstSelIdx >= 0 ? firstSelIdx : 0;
    menuOpen = true;
  }

  function closeMenu(returnFocus: boolean) {
    menuOpen = false;
    focusedIndex = -1;
    if (returnFocus) triggerEl?.focus();
  }

  // Move real DOM focus onto the active item whenever it changes while open.
  $effect(() => {
    if (menuOpen && focusedIndex >= 0) itemEls[focusedIndex]?.focus();
  });

  function onTriggerKey(e: KeyboardEvent) {
    if (locked) return;
    if (e.key === 'ArrowDown' || e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      openMenu(menuOpen ? 'selected' : 'first');
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      openMenu('last');
    } else if (e.key === 'Escape' && menuOpen) {
      e.preventDefault();
      closeMenu(true);
    }
  }

  function onMenuKey(e: KeyboardEvent) {
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      focusedIndex = (focusedIndex + 1) % methods.length;
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      focusedIndex = (focusedIndex - 1 + methods.length) % methods.length;
    } else if (e.key === 'Home') {
      e.preventDefault();
      focusedIndex = 0;
    } else if (e.key === 'End') {
      e.preventDefault();
      focusedIndex = methods.length - 1;
    } else if ((e.key === 'Enter' || e.key === ' ') && focusedIndex >= 0) {
      e.preventDefault();
      // Toggle the focused item; menu stays open (checklist idiom).
      ontoggle(methods[focusedIndex].id);
    } else if (e.key === 'Escape' || e.key === 'Tab') {
      // Escape returns focus to the trigger; Tab lets focus leave and the menu closes.
      closeMenu(e.key === 'Escape');
    }
  }
</script>

<header class="hdr">
  <!-- Method checklist dropdown — converted from single-select to multi-select
       checklist, modelled on OriginVisibilityMenu. Items toggle on click and the
       menu stays open. Trigger label summarises the selection. -->
  <div
    class="method"
    onfocusout={(e) => {
      if (
        !(e.currentTarget instanceof HTMLElement) ||
        !(e.relatedTarget instanceof Node) ||
        !e.currentTarget.contains(e.relatedTarget)
      )
        menuOpen = false;
    }}
  >
    <span class="lbl">METHOD</span>
    <button
      class="trigger"
      type="button"
      bind:this={triggerEl}
      disabled={locked}
      aria-haspopup="menu"
      aria-expanded={menuOpen}
      aria-label={`Method: ${currentName}`}
      onclick={() => { if (!locked) (menuOpen ? closeMenu(false) : openMenu('selected')); }}
      onkeydown={onTriggerKey}
    >
      <span class="trigger-name">{currentName}</span>
      <span class="trigger-arrow" aria-hidden="true">{menuOpen ? '^' : 'v'}</span>
    </button>

    {#if menuOpen}
      <div class="menu" role="menu" tabindex="-1" onkeydown={onMenuKey}>
        {#each methods as m, i (m.id)}
          <button
            type="button"
            role="menuitemcheckbox"
            aria-checked={selected.includes(m.id)}
            bind:this={itemEls[i]}
            tabindex={i === focusedIndex ? 0 : -1}
            class:checked={selected.includes(m.id)}
            onmousedown={(e) => e.preventDefault()}
            onclick={() => ontoggle(m.id)}
          >
            <span class="m-name">{m.name}</span>
            {#if selected.length === 1 && m.id === selected[0] && sourceLabel}
              <span class="m-src">{sourceLabel}</span>
            {/if}
          </button>
        {/each}
      </div>
    {/if}
  </div>

  {#if selected.length === 1 && sourceLabel}
    <span class="source" title={sourceTitle ?? 'The configured source this method reads from'}>
      {sourceLabel}
    </span>
  {/if}

  {#if running}
    <button class="btn" type="button" onclick={oncancel}>Cancel</button>
  {:else}
    <button
      class="btn"
      type="button"
      onclick={onrun}
      disabled={selected.length === 0 || runBlocked || applied || hydrating}
    >Run</button>
  {/if}

  <div class="progress" aria-hidden={!showProgress && !reconnecting}>
    {#if reconnecting}
      <div class="bar indeterminate" role="progressbar" aria-label="reconnecting"></div>
      <span class="count reconnecting">reconnecting…</span>
    {:else if showProgress}
      <div class="bar"><div class="fill" style="width: {frac * 100}%"></div></div>
      <span class="count">{unitsDone}/{unitsTotal} {progressUnit}</span>
      {#if liveTally && runWithTags > 0}
        <span class="count tally-tagged">· {runWithTags} tagged</span>
      {/if}
      {#if liveTally && runErrored > 0}
        <span class="count tally-errored">· {runErrored} {runErrored === 1 ? 'error' : 'errors'}</span>
      {/if}
      {#if liveTally && eta}
        <span class="count eta">· {eta}</span>
      {/if}
    {/if}
  </div>

  <button class="cta" type="button" onclick={onapply} disabled={!canApply}>
    {#if applying}
      <Spinner size={12} />
      <span>{busyWriteLabel('Applying', applyingDone, applyingTotal)}</span>
    {:else}
      Apply {acceptedCount} tags
    {/if}
  </button>
</header>

<style>
  .hdr {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 8px 14px;
    background: var(--ink-800);
    border-bottom: 1px solid var(--line);
  }
  .method {
    position: relative;
    display: inline-flex;
    align-items: center;
    gap: 8px;
  }
  .lbl {
    font: 600 10px/1 var(--mono);
    letter-spacing: 0.1em;
    color: var(--text-faint);
  }
  .trigger {
    height: 30px;
    display: inline-flex;
    align-items: center;
    gap: 7px;
    padding: 0 10px;
    background: var(--ink-900);
    color: var(--accent);
    border: 1px solid var(--accent-deep);
    border-radius: 8px;
    font: 500 12px/1 var(--mono);
    cursor: pointer;
  }
  .trigger:disabled { opacity: 0.5; cursor: default; }
  .trigger:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .trigger-name {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 140px;
  }
  .trigger-arrow { color: var(--accent); flex: none; }
  .menu {
    position: absolute;
    top: calc(100% + 4px);
    left: 0;
    z-index: 25;
    min-width: 180px;
    padding: 4px;
    background: var(--ink-900);
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    box-shadow: var(--shadow-popover);
  }
  .menu button {
    width: 100%;
    min-height: 30px;
    display: flex;
    flex-direction: column;
    justify-content: center;
    align-items: flex-start;
    gap: 2px;
    border: 0;
    border-radius: 6px;
    padding: 5px 8px;
    background: transparent;
    color: var(--text);
    font: 500 12px/1 var(--mono);
    text-align: left;
    cursor: pointer;
  }
  .menu button:hover,
  .menu button.checked {
    background: var(--ink-750);
  }
  .m-src {
    font: 500 10.5px/1 var(--mono);
    color: var(--text-mute);
  }
  .source {
    font: 500 11px/1.4 var(--mono);
    color: var(--text-mute);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    max-width: 220px;
  }
  .btn {
    height: 30px;
    padding: 0 12px;
    background: var(--ink-900);
    color: var(--accent);
    border: 1px solid var(--accent-deep);
    border-radius: 8px;
    font: 500 12px/1 var(--mono);
    cursor: pointer;
  }
  .btn:hover:not(:disabled) { border-color: var(--accent); }
  .btn:disabled { opacity: 0.5; cursor: default; }
  .progress { flex: 1; display: flex; align-items: center; gap: 8px; min-width: 0; }
  .bar { flex: 1; height: 3px; background: var(--raise); border-radius: 2px; overflow: hidden; }
  .fill { height: 100%; background: var(--accent); }
  .count { font: 500 11.5px/1.4 var(--mono); color: var(--text-dim); flex: none; }
  .count.reconnecting { color: var(--text-faint); }
  .count.tally-tagged { color: var(--accent); }
  .count.tally-errored { color: var(--warn); }
  .count.eta { color: var(--text-faint); }
  /* Indeterminate 3px bar — mirrors ActivityIndicator.svelte (§9.4 reconnect). */
  .bar.indeterminate {
    position: relative;
    overflow: hidden;
  }
  .bar.indeterminate::after {
    content: '';
    position: absolute;
    inset: 0 auto 0 0;
    width: 40%;
    background: var(--accent);
    animation: hdr-slide 1.2s ease-in-out infinite;
  }
  @keyframes hdr-slide {
    from { transform: translateX(-100%); }
    to   { transform: translateX(250%); }
  }
  @media (prefers-reduced-motion: reduce) {
    .bar.indeterminate::after {
      animation: none;
      width: 100%;
      opacity: 0.35;
    }
  }
  .cta {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    height: 32px;
    padding: 0 14px;
    border: 0;
    border-radius: 8px;
    background: var(--accent-grad);
    color: var(--on-accent);
    font: 600 12px/1 var(--mono);
    cursor: pointer;
  }
  .cta:disabled { opacity: 0.5; cursor: default; }
</style>
