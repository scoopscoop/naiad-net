<script lang="ts">
  import type { TagSession as Session } from '../lib/tag-session.svelte';
  import type { FileDto, TaggerMethod, TagSessionApplySummary } from '../lib/types';
  import { taggerMethods, hydrusConfig, listRepos } from '../lib/api';
  import { tabs } from '../lib/tabs.svelte';
  import { activity } from '../lib/activity.svelte';
  import TagSessionHeader from './TagSessionHeader.svelte';
  import ManualTags from './ManualTags.svelte';
  import TagSessionSheet from './TagSessionSheet.svelte';
  import TagSessionFilter, { type RowFilter } from './TagSessionFilter.svelte';
  import TagSessionSearch from './TagSessionSearch.svelte';
  import type { Row } from '../lib/tag-session.svelte';
  import { tagSessionKey } from '../lib/tag-session-keys';
  import { etaText } from '../lib/tag-eta';
  import { busyWriteLabel } from '../lib/tag-write-progress';
  import { summarizeErrors, normalizeErrorMessage, errorReportText } from '../lib/tag-error-summary';
  import { displayCause } from '../lib/tag-session.svelte';

  interface Props {
    session: Session;
    files: FileDto[];
    onclose: () => void;
    onerror: (message: string) => void;
  }
  let { session, files, onclose, onerror }: Props = $props();

  // Dismiss the tab-strip completion badge (§9.24) whenever this pane is
  // mounted-and-settled. This pane renders only when its tab is active, so a
  // settled session shown here has been "seen" by the reviewer — mark it so the
  // "done / N⚠ / failed" badge never appears on the tab the user is looking at,
  // and clears the instant they navigate to a session that finished in the
  // background. During a live run (running/preparing/hydrating) the badge is
  // owned by the live progress indicator, so we leave outcomeSeen alone.
  $effect(() => {
    if (!session.running && !session.preparing && !session.hydrating) {
      session.markOutcomeSeen();
    }
  });

  let methods = $state<TaggerMethod[]>([]);
  let methodsLoaded = $state(false);
  // A failed methods fetch is NOT the same as "zero taggers installed": the
  // daemon may be down or the request errored. Track the failure separately so
  // we render a retryable error panel instead of the "No tagger plugins
  // installed — go install one" empty state, which would be an outright lie on
  // a load error (and send the user off to fix a non-problem). (review B14)
  let methodsError = $state<string | null>(null);
  let methodsLoading = $state(false);
  function loadMethods() {
    methodsLoading = true;
    taggerMethods()
      .then((m) => {
        methods = m;
        methodsError = null;
        methodsLoaded = true;
        // Default to the single v1 method if none picked yet (selected is empty).
        // Using selected.length === 0 (not method === null) so a user who has
        // pre-selected multiple methods before load doesn't get reset to one.
        if (session.selected.length === 0 && m.length > 0) session.setMethod(m[0].id);
      })
      .catch((e) => {
        console.warn('TagSession: taggerMethods fetch failed —', e instanceof Error ? e.message : String(e));
        const msg = "Couldn't reach the daemon to list taggers. Check it's running, then retry.";
        methodsLoaded = true;
        methodsError = msg;
        onerror(msg);
      })
      .finally(() => { methodsLoading = false; });
  }
  $effect(() => {
    loadMethods();
  });

  // When no tagger plugins expose the `tagger` capability the whole flow is a
  // dead end: the header shows "Select method", Run is disabled, and nothing
  // explains why. Surface an explicit empty state instead of a blank sheet —
  // but only when the fetch actually succeeded and returned zero, never when it
  // errored (that path shows the retry panel below). (review B2 / B14)
  const noTaggers = $derived(methodsLoaded && !methodsError && methods.length === 0);

  // Per-method source caption. The Hydrus importer reads the LOCAL Hydrus
  // client database — never a sync repo — so its caption names the DB
  // directory. The repo tagger pulls from the subscribed sync repos, so its
  // caption names them. Null until the relevant config has loaded.
  let hydrusDir = $state<string | null>(null);
  let hydrusLoaded = $state(false);
  $effect(() => {
    hydrusConfig()
      .then((c) => { hydrusDir = c.dir; hydrusLoaded = true; })
      .catch(() => { hydrusLoaded = true; });
  });
  let repos = $state<{ name: string; url: string }[]>([]);
  let reposLoaded = $state(false);
  $effect(() => {
    listRepos()
      .then((r) => { repos = r; reposLoaded = true; })
      .catch(() => { reposLoaded = true; });
  });
  // The selected method's descriptor, used to caption external taggers whose
  // ids are not the built-in `hydrus`/`repo` (review B8).
  const currentMethod = $derived(methods.find((m) => m.id === session.method) ?? null);
  const sourceLabel = $derived.by(() => {
    if (session.method === 'hydrus') {
      if (!hydrusLoaded) return null;
      return hydrusDir
        ? `reads local Hydrus DB · ${hydrusDir.split(/[\\/]/).filter(Boolean).pop() ?? hydrusDir}`
        : 'no Hydrus DB configured';
    }
    if (session.method === 'repo') {
      if (!reposLoaded) return null;
      return repos.length > 0
        ? `pulls from ${repos.map((r) => r.name).join(', ')}`
        : 'no repos subscribed';
    }
    // External tagger plugins carry no built-in source mapping, so before B8
    // the "where do these tags come from" caption vanished entirely for exactly
    // the newly-shipped external-tagger feature. Without a per-method source
    // string in the manifest DTO, the honest UI-only affordance is that the
    // tags come from the external plugin itself.
    if (currentMethod?.kind === 'external') return 'external tagger plugin';
    return null;
  });
  const sourceTitle = $derived.by(() => {
    if (session.method === 'hydrus' && hydrusDir) {
      return `Reads tags from the local Hydrus database at ${hydrusDir}, not from a repo`;
    }
    if (session.method === 'repo' && repos.length > 0) {
      return `Pulls tags over the network from ${repos.map((r) => `${r.name} (${r.url})`).join(', ')}`;
    }
    if (currentMethod?.kind === 'external') {
      return `Tags come from the external "${currentMethod.name}" plugin`;
    }
    return null;
  });

  // Block Run only when ALL selected methods are known-unconfigured (review B7
  // generalised for multi-select per spec §6.3). A mixed selection where some
  // methods are configured does not block — the unconfigured method's rows will
  // error and be visible in the sheet. For a single-method selection this
  // reduces to today's exact behaviour.
  //
  // "Known-unconfigured" applies only to built-in hydrus/repo methods — their
  // config has loaded and resolved empty. External taggers carry no config
  // signal and never count as known-unconfigured.
  const runBlockedReason = $derived.by(() => {
    const sel = session.selected;
    if (sel.length === 0) return null; // run is already disabled by selected.length === 0
    // Check each selected method. A method is "known-unconfigured" when the
    // relevant config has loaded and resolved empty. External/unknown methods
    // are never known-unconfigured (daemon is authoritative for them).
    let allBlocked = true;
    for (const id of sel) {
      if (id === 'hydrus') {
        if (hydrusLoaded && !hydrusDir) continue; // this one is blocked
        allBlocked = false; break; // configured or not yet loaded → not blocked
      } else if (id === 'repo') {
        if (reposLoaded && repos.length === 0) continue; // this one is blocked
        allBlocked = false; break; // configured or not yet loaded → not blocked
      } else {
        // External or unknown: never known-unconfigured.
        allBlocked = false; break;
      }
    }
    if (!allBlocked) return null;
    // All selected methods are known-unconfigured. Build a compound reason.
    const parts: string[] = [];
    for (const id of sel) {
      if (id === 'hydrus') parts.push('No Hydrus DB configured — set the Hydrus database directory in Settings before running.');
      else if (id === 'repo') parts.push('No repos subscribed — subscribe to a repo in Settings before running.');
    }
    return parts.join(' ');
  });

  let sectionEl = $state<HTMLElement | null>(null);

  // Autofocus the pane on mount so keyboard nav is immediately usable
  // without requiring a click first.
  $effect(() => {
    sectionEl?.focus();
  });

  let focusedRow = $state(0);
  let focusedChip = $state(0);
  // Rows the cursor moves per PageUp/PageDown — a fixed screenful. The sheet
  // sizes its viewport dynamically (TagSessionSheet ROW_H 81px), but a constant
  // step keeps this DOM-free/testable and the scroll-into-view effect centers
  // the landing row regardless, so an exact viewport match isn't needed.
  const PAGE_ROWS = 10;
  // True once the user has moved the cursor by keyboard. Gates the roving DOM
  // focus in TagSessionRow so that rows resolving mid-run never steal real focus
  // (or scroll) away from the pane before the user has engaged. (review B6)
  let navEngaged = $state(false);

  // ── Status filter (large-session review) ───────────────────────────────────
  // At 90k files a few errored/newly-tagged rows are unreachable by scrolling.
  // `rowFilter` narrows the sheet to one status category; the counts driving the
  // control come from the store's O(1) runTally so the filter bar doubles as a
  // persistent post-run tally. The filter is a review-time affordance — it is
  // hidden (and reset) whenever a run/prep/hydrate is in flight, so `visibleRows`
  // recomputes only when the user has actively narrowed a settled session, never
  // once per SSE event during streaming (which would reintroduce an O(files²)
  // per-run cost — see the store's counter block).
  let rowFilter = $state<RowFilter>('all');

  // ── Error-cause sub-filter (large-session review) ──────────────────────────
  // The Errors bucket's breakdown banner ranks failure causes; on a 90k run one
  // cause can account for thousands of rows while another is a handful. This
  // holds the normalized message of the cause the reviewer clicked so the sheet
  // narrows to just that failure mode (within the Errors filter), letting them
  // isolate one cause at a time instead of scrolling a mixed error list. Null =
  // all causes. Only meaningful under rowFilter === 'errors'; reset whenever the
  // status filter changes or a run starts.
  let errorCause = $state<string | null>(null);

  // ── Filename search (large-session review) ─────────────────────────────────
  // Even narrowed to one status bucket, a 90k-file session can leave thousands of
  // matching rows — locating one specific file by scrolling is hopeless. This
  // query filters the sheet to rows whose filename contains it, combined with the
  // status filter. Like `rowFilter` it is a review-time affordance: reset on Run
  // and only rendered for a settled session, so the empty-query fast path below
  // keeps `visibleRows` identity-equal to `session.rows` during a live run (no
  // per-SSE-event O(files) filtering).
  let searchQuery = $state('');
  // Instance ref to the search box so the pane's `/` shortcut can focus it.
  // Null whenever the search box isn't rendered (unsettled session / no results).
  let searchEl = $state<TagSessionSearch | null>(null);
  const normalizedQuery = $derived(searchQuery.trim().toLowerCase());
  // hash → file, so the filename lookup per candidate row is O(1). Built once from
  // `files` (rebuilds only if the prop array identity changes, which it doesn't
  // mid-session).
  const fileByHash = $derived(new Map(files.map((f) => [f.hash, f])));

  /** Classify a row into the same buckets the store's runTally uses, so the
   *  filter counts and the filtered view stay in lockstep with catOf(). */
  function rowMatches(r: Row, f: RowFilter): boolean {
    switch (f) {
      case 'tagged': return r.status === 'done' && r.proposals.length > 0;
      case 'noNew': return r.status === 'no-results' || (r.status === 'done' && r.proposals.length === 0);
      case 'errors': return r.status === 'error';
      default: return true;
    }
  }

  const visibleRows = $derived.by(() => {
    const q = normalizedQuery;
    // Fast path: no status narrowing and no search → identity. This is also the
    // invariant the sheet relies on during a live run (both controls are hidden
    // and reset then, so this branch always holds mid-run — no O(files) walk).
    if (rowFilter === 'all' && q === '') return session.rows;
    let rows = rowFilter === 'all' ? session.rows : session.rows.filter((r) => rowMatches(r, rowFilter));
    // Within the Errors bucket, a picked cause narrows further to rows carrying
    // that exact (normalized) message — keyed identically to the breakdown so
    // the count on the banner and the rows in the sheet stay in lockstep.
    if (rowFilter === 'errors' && errorCause !== null) {
      rows = rows.filter((r) => normalizeErrorMessage(r.error) === errorCause);
    }
    if (q !== '') {
      rows = rows.filter((r) => {
        const f = fileByHash.get(r.hash);
        return f ? f.name.toLowerCase().includes(q) : false;
      });
    }
    return rows;
  });

  // Show the filter bar only for a settled session that has produced resolved
  // rows (also true for a rehydrated/applied session, whose tallies are seeded).
  const showFilter = $derived(
    !session.running && !session.preparing && !session.hydrating && session.runTally.resolved > 0,
  );

  // Cause breakdown for the Errors bucket. Computed only while that bucket is
  // active (the O(errored-rows) walk is off the streaming hot path — showFilter
  // gates it to settled sessions and this gate to the errors view). On a 90k run
  // the scattered per-row messages collapse to a handful of causes, so this
  // answers "why did these fail?" without scrolling the filtered sheet.
  const errorSummary = $derived.by(() =>
    showFilter && rowFilter === 'errors' ? summarizeErrors(session.rows) : null,
  );

  function clampFocus() {
    const n = visibleRows.length;
    focusedRow = Math.min(Math.max(focusedRow, 0), Math.max(0, n - 1));
    const chips = visibleRows[focusedRow]?.proposals.length ?? 0;
    focusedChip = Math.min(Math.max(focusedChip, 0), Math.max(0, chips - 1));
  }

  // The chip grid is sparse — only `done` rows with proposals render focusable
  // chips. When the cursor lands on a row with no chips (pending/error/idle/no-
  // results), there is nothing for TagSessionRow to focus, so pull real focus
  // back to the pane; otherwise it would dangle on the previously-focused chip
  // while the visual cursor moved on. `done`-with-chips rows are left alone so
  // the row's own effect can take focus. (review B6)
  function ensureFocusTarget() {
    const cur = visibleRows[focusedRow];
    const hasChips = cur?.status === 'done' && cur.proposals.length > 0;
    if (!hasChips) sectionEl?.focus();
  }

  // When the filter changes the visible list is a different length/order, so the
  // old cursor index is meaningless — return to the top of the new view and pull
  // real focus back to the pane.
  function setFilter(f: RowFilter) {
    if (f === rowFilter) return;
    rowFilter = f;
    // Leaving (or re-entering) the Errors bucket voids any picked cause — the
    // sub-filter is only meaningful inside the errors view.
    errorCause = null;
    focusedRow = 0;
    focusedChip = 0;
    clampFocus();
    sectionEl?.focus();
  }

  // Toggle the active error-cause sub-filter. Clicking the currently-active
  // cause clears it (back to all causes); clicking another switches to it. Only
  // wired to the real ranked causes, never the "N other causes" fold (which has
  // no single message to key on). Resets the cursor to the top of the newly
  // narrowed view and pulls focus back to the pane, matching setFilter.
  function selectCause(message: string) {
    errorCause = errorCause === message ? null : message;
    focusedRow = 0;
    focusedChip = 0;
    clampFocus();
    sectionEl?.focus();
  }

  // Copy the full (un-truncated) error-cause breakdown to the clipboard so a
  // mass-failure 90k run can be handed off whole — into a bug report or a retry
  // decision — instead of transcribing the scattered per-row messages by hand.
  // Reports the complete ranked list, not the banner's topN+fold view. A brief
  // "Copied" label confirms; a clipboard failure surfaces via onerror, matching
  // App's copyText. Reads session.rows (not visibleRows) so the report always
  // covers every error regardless of any active cause sub-filter.
  let reportCopied = $state(false);
  let reportCopiedTimer: ReturnType<typeof setTimeout> | null = null;
  async function copyErrorReport() {
    const text = errorReportText(session.rows);
    if (text === '') return;
    try {
      await navigator.clipboard.writeText(text);
      reportCopied = true;
      if (reportCopiedTimer) clearTimeout(reportCopiedTimer);
      reportCopiedTimer = setTimeout(() => { reportCopied = false; }, 1500);
    } catch (e) {
      console.warn('TagSession: clipboard write failed —', e instanceof Error ? e.message : String(e));
      onerror("Couldn't copy to clipboard. Select and copy the report manually.");
    }
  }

  // Re-run streaming for only the errored files. On a 90k-file run that failed
  // en masse under a transient cause, re-running the whole selection is wasteful
  // (and re-streams every already-tagged file); this recovers just the failures.
  // Reset the review controls to 'all' first — exactly like a fresh run (onrun)
  // — so the sheet shows the full set as the reset errored rows re-resolve,
  // rather than the errors filter narrowing to the now-pending rows and showing
  // the empty view mid-retry.
  function retryErrored() {
    rowFilter = 'all';
    errorCause = null;
    searchQuery = '';
    focusedRow = 0;
    focusedChip = 0;
    void session.retryErrored();
  }

  // Retry only the files that failed under the currently-picked cause. When a
  // reviewer has isolated one failure mode via the banner (§9.20) — say a
  // transient rate-limit — retrying just those files avoids re-streaming errors
  // that failed for an unfixable reason (unsupported type, file gone). Capture
  // the matching hashes up front because resetting the review controls (below)
  // clears errorCause. Then reset to 'all' exactly like retryErrored() so the
  // full sheet stays visible as the reset rows re-resolve.
  function retryCause() {
    if (errorCause === null) return;
    const cause = errorCause;
    const hashes = session.rows
      .filter((r) => r.status === 'error' && normalizeErrorMessage(r.error) === cause)
      .map((r) => r.hash);
    if (hashes.length === 0) return;
    rowFilter = 'all';
    errorCause = null;
    searchQuery = '';
    focusedRow = 0;
    focusedChip = 0;
    void session.retryErrored(hashes);
  }

  // Count of errored rows under the active cause, for the "Retry these N" label.
  const activeCauseCount = $derived(
    errorCause === null
      ? 0
      : errorSummary?.groups.find((g) => g.message === errorCause)?.count ?? 0,
  );

  function clearCause() {
    if (errorCause === null) return;
    errorCause = null;
    focusedRow = 0;
    focusedChip = 0;
    clampFocus();
    sectionEl?.focus();
  }

  // Cycle the status filter to the next selectable bucket (order: All → New tags
  // → No new → Errors, wrapping), skipping empty categories exactly as the filter
  // bar's own roving does. Driven by the `f` shortcut so a keyboard-first reviewer
  // can flip buckets without tabbing into the radiogroup. No-op when the filter
  // bar isn't shown. Reuses setFilter so the cursor reset + focus pull-back stay
  // identical to a mouse click on a segment.
  function cycleFilter() {
    if (!showFilter) return;
    const order: RowFilter[] = ['all', 'tagged', 'noNew', 'errors'];
    const counts: Record<RowFilter, number> = {
      all: session.rows.length,
      tagged: runTally.withTags,
      noNew: runTally.noNew,
      errors: runTally.errored,
    };
    const start = order.indexOf(rowFilter);
    for (let step = 1; step <= order.length; step++) {
      const next = order[(start + step) % order.length];
      if (next === 'all' || counts[next] > 0) {
        setFilter(next);
        return;
      }
    }
  }

  // Hop the row cursor to the next/previous errored row in the current (filtered)
  // view, find-next style with wrap-around. Errors are the exceptions worth
  // reviewing in a 90k-file run, scattered among tens of thousands of fine rows;
  // this jumps between them without hiding the surrounding context the way the
  // errors-only filter does. Scans visibleRows from the cursor outward in `dir`,
  // wrapping once, so pressing `n` repeatedly cycles through every error. No-op
  // when the view holds no errored rows (nothing to land on).
  function seekError(dir: 1 | -1) {
    const rows = visibleRows;
    const n = rows.length;
    if (n === 0) return;
    for (let step = 1; step <= n; step++) {
      const idx = (focusedRow + dir * step + n * step) % n;
      if (rows[idx]?.status === 'error') {
        focusedRow = idx;
        focusedChip = 0;
        clampFocus();
        navEngaged = true;
        ensureFocusTarget();
        return;
      }
    }
  }

  // The search query shrinks/reorders the visible list, so the old cursor index no
  // longer points at the same row — reset to the top of the new view. Unlike
  // setFilter this does NOT pull focus back to the pane: the user is typing in the
  // search input and yanking focus away would swallow every subsequent keystroke.
  function setSearch(q: string) {
    if (q === searchQuery) return;
    searchQuery = q;
    focusedRow = 0;
    focusedChip = 0;
    clampFocus();
  }

  function onKey(e: KeyboardEvent) {
    const tag = (e.target as HTMLElement | null)?.tagName;
    const editable = tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT';
    const action = tagSessionKey(e, editable);
    if (!action) return;
    e.preventDefault();
    e.stopPropagation();
    clampFocus();
    const row = visibleRows[focusedRow];
    switch (action.kind) {
      case 'row':
        focusedRow += action.dir; focusedChip = 0; clampFocus();
        navEngaged = true; ensureFocusTarget(); break;
      // PageUp/PageDown move the cursor a screenful (PAGE_ROWS) at a time —
      // clampFocus pins it inside the (filtered) view at either extreme and the
      // sheet's scroll-into-view effect re-windows to follow.
      case 'page':
        focusedRow += action.dir * PAGE_ROWS; focusedChip = 0; clampFocus();
        navEngaged = true; ensureFocusTarget(); break;
      // Home/End (and vim g/G) jump the cursor to the first/last row of the
      // current (filtered) view — clampFocus pins `last` to the real end even
      // though visibleRows.length-1 may exceed the mounted window, and the
      // sheet scrolls it into view.
      case 'jump':
        focusedRow = action.to === 'first' ? 0 : visibleRows.length - 1;
        focusedChip = 0; clampFocus();
        navEngaged = true; ensureFocusTarget(); break;
      // `n`/`N` hop to the next/previous errored row (find-next, wrapping) so a
      // reviewer can triage the scattered failures of a large run in place,
      // without switching to the errors-only filter. No-op when the view has no
      // errors. seekError sets navEngaged/ensureFocusTarget itself.
      case 'seek-error':
        seekError(action.dir); break;
      case 'chip':
        focusedChip += action.dir; clampFocus();
        navEngaged = true; ensureFocusTarget(); break;
      case 'veto-chip': {
        navEngaged = true;
        const p = row?.proposals[focusedChip];
        if (p) session.toggleChip(row.hash, p.tag);
        break;
      }
      case 'veto-row': {
        navEngaged = true;
        if (!row) break;
        const anyLive = row.proposals.some((p) => !p.vetoed);
        if (anyLive) session.vetoRow(row.hash); else session.restoreRow(row.hash);
        break;
      }
      case 'apply': void apply(); break;
      // `/` jumps into the filename search. No-op when the search box isn't
      // rendered (unsettled session): searchEl is null then, so focus() is
      // never reached and the key is simply swallowed. Kept out of navEngaged
      // (it doesn't move the row cursor).
      case 'focus-search': searchEl?.focus(); break;
      // `f` cycles the status filter to the next non-empty bucket. No-op when
      // the filter bar isn't shown (cycleFilter guards on showFilter). Kept out
      // of navEngaged — it resets the cursor via setFilter, not moves it.
      case 'cycle-filter': cycleFilter(); break;
      // Escape is contextual, mirroring App's global Escape: while a run is in
      // flight it aborts the run (keeping the reviewable results in the tab); a
      // second Escape (or Escape on a not-yet-run / finished session) closes the
      // tab. Without the not-running branch the key was swallowed into a dead end
      // — stopPropagation() below blocks it from ever reaching App's handler, so
      // a keyboard-first user had no way to leave the pane. (review B1)
      case 'cancel': if (session.running) session.cancel(); else onclose(); break;
    }
  }

  // Double-/middle-click a row thumbnail opens the file in a detail tab. Always
  // in the background so the tagging pane keeps focus — the user is mid-review
  // and shouldn't be yanked away from the session.
  function openThumb(hash: string) {
    const index = files.findIndex((f) => f.hash === hash);
    if (index < 0) return;
    tabs.openDetail(files, index, { background: true });
  }

  // Only show the header progress bar while a run is actually live. The old
  // `|| (filesDone > 0 && filesDone < filesTotal)` clause never fired during a
  // real run (running is already true, and a normal completion leaves
  // filesDone === filesTotal) — it only lit up *after* a cancel or a mid-run
  // stream error left rows partially resolved, freezing the bar at e.g. "3/10
  // files" as if the run were still going. Gating on `running` alone drops that
  // stale frozen bar. (review B16)
  // Also show the progress bar while a durable session is rehydrating (§9.6):
  // resuming a 90k-file session fills rows in a chunked pass, and the bar's
  // "N/M files" readout is the only signal the resume is working, not hung.
  const showProgress = $derived(session.running || session.hydrating);

  // Stall detection (review B4). While a run is in flight and not yet complete,
  // arm a timer that flips `stalled` on if no unit advances for STALL_MS.
  // Repointed at the aggregate unitsDone/unitsTotal so a multi-stream run that
  // has any live stream never trips (§4.3). Reading unitsDone/running inside
  // the effect re-arms the timer on every progress tick, so a merely-slow run
  // never trips it — only a genuine stall (all streams hung) does.
  // The header's Cancel is the escape; this just tells the user the run is
  // stuck rather than leaving every later row spinning silently, honouring the
  // CLAUDE.md "never look idle mid-work" mandate.
  const STALL_MS = 15000;
  let stalled = $state(false);
  $effect(() => {
    // During the known-tags prep phase watch the prep counters instead, so a
    // chunked prep re-arms the timer per chunk and a hung prep still trips it.
    const done = session.preparing ? session.prepDone : session.unitsDone;
    const total = session.preparing ? session.prepTotal : session.unitsTotal;
    if (!session.running || done >= total) {
      stalled = false;
      return;
    }
    stalled = false;
    const timer = setTimeout(() => { stalled = true; }, STALL_MS);
    return () => clearTimeout(timer);
  });

  // ── Time-remaining estimate (§9.11) ────────────────────────────────────────
  // A 90k-file run runs for minutes; the "N/M files" readout says how far along
  // but not how long is left, so a slow run is indistinguishable from a hung one.
  // Measure elapsed from the moment streaming actually begins (after the known-
  // tags prep phase, when unitsDone starts moving) and extrapolate the remaining
  // time from observed throughput. A 1s wall-clock tick keeps the countdown live
  // between SSE events; the estimate stays null until it is meaningful (see
  // tag-eta.ts). The interval only runs while streaming, and is torn down the
  // instant the run ends/cancels/errors.
  let streamStartMs = $state<number | null>(null);
  let nowMs = $state(0);
  $effect(() => {
    const streaming = session.running && !session.preparing && !session.hydrating;
    if (!streaming) {
      streamStartMs = null;
      return;
    }
    streamStartMs = Date.now();
    nowMs = Date.now();
    const iv = setInterval(() => { nowMs = Date.now(); }, 1000);
    return () => clearInterval(iv);
  });
  const eta = $derived.by(() => {
    if (streamStartMs === null) return null;
    if (!(session.running && !session.preparing && !session.hydrating)) return null;
    return etaText(session.unitsDone, session.unitsTotal, nowMs - streamStartMs);
  });

  // Undo button label: "Undoing… N/M files" while the unapply write is in
  // flight (busyTotal/busyDone track it), else "Undo" (audit: this button was
  // a static "Undoing…" label for the whole write).
  const undoLabel = $derived(
    session.busy ? busyWriteLabel('Undoing', session.busyDone, session.busyTotal) : 'Undo',
  );

  // Set once apply succeeds. Instead of instantly closing the tab (which
  // destroyed the review context and left only a transient toast), the session
  // stays open showing an explicit applied-confirmation banner so the user can
  // still see what was written and closes deliberately. The store's `applied`
  // latch keeps Run/Apply disabled meanwhile so nothing re-writes. (review B3)
  let appliedSummary = $state<TagSessionApplySummary | null>(null);

  async function apply() {
    const summary = await session.apply();
    if (!summary) return; // store already set session.error; inline banner shows it
    const job = activity.begin({ label: 'Tag files', kind: 'tag-session', announce: true });
    job.succeed({ detail: `applied ${summary.mappings_applied} tags across ${summary.files} files` });
    appliedSummary = summary;
  }

  async function undo() {
    const summary = await session.undoApply();
    if (!summary) return; // store set session.error; inline banner shows it
    const job = activity.begin({ label: 'Undo tag apply', kind: 'tag-session', announce: true });
    job.succeed({ detail: `removed ${summary.mappings_removed} tags across ${summary.files} files` });
    appliedSummary = null; // banner clears; session is editable again
  }

  async function retryApply() {
    const summary = await session.retryFailedApply();
    if (!summary) return; // store set session.error; error-bar shows it
    const job = activity.begin({ label: 'Retry tag apply', kind: 'tag-session', announce: true });
    job.succeed({ detail: `applied ${summary.mappings_applied} tags across ${summary.files} files` });
    // Merge the retry's counts into the applied-summary banner so the totals
    // reflect the full write (original partial + this retry), not just the original.
    if (appliedSummary) {
      appliedSummary = {
        ...appliedSummary,
        mappings_applied: appliedSummary.mappings_applied + summary.mappings_applied,
        files: appliedSummary.files + summary.files,
      };
    } else {
      appliedSummary = summary;
    }
  }

  // End-of-run summary (review B10). The header progress bar vanishes the moment
  // a run completes, leaving no aggregate account of what happened — a run that
  // errored several files just went quiet. Surface a one-line tally once a run
  // has produced any resolved rows, so the pane always states how the run turned
  // out. (CLAUDE.md "never look idle" applied to the finished state.) The tally
  // comes from the store's incremental counters — a full-row scan here re-ran on
  // every SSE event, O(files²) over a 90k-file run. The per-row idle hint half
  // of B10 is left out deliberately: `idle` is both the pre-run state and where
  // a hard stream error reverts still-pending rows, and the row component can't
  // tell them apart without fabricating state — the existing "idle renders
  // quietly" contract stays, and the aggregate summary + error bar carry the
  // run-failed signal.
  const runTally = $derived(session.runTally);
  // Only claim "Run complete" when the run actually *completed* (the stream's
  // onSummary fired). A cancelled run, or one that died mid-stream, also leaves
  // `!running` with some rows already resolved — before B16 that showed a
  // "Run complete · N with new tags" bar for a run the user aborted (and, on a
  // stream error, sat contradictorily above the error bar). Gating on
  // `session.completed` scopes the summary to a genuine end-of-run. (review B16)
  const showSummary = $derived(
    session.completed && !appliedSummary && runTally.resolved > 0,
  );
  const summaryText = $derived.by(() => {
    const parts = [`${runTally.withTags} with new tags`];
    if (runTally.noNew > 0) parts.push(`${runTally.noNew} no new`);
    if (runTally.errored > 0) {
      parts.push(`${runTally.errored} ${runTally.errored === 1 ? 'error' : 'errors'}`);
    }
    return parts.join(' · ');
  });

  // The error bar leads with a plain summary (session.error can be raw daemon/
  // plugin text from any of run/apply/undo — "stream died", a Rust panic
  // message, etc). The raw text stays reachable, just demoted behind this
  // toggle instead of being the primary sentence (copy audit, 2026-09).
  // Reset whenever the error clears so a later, different failure doesn't
  // inherit a stale "expanded" state.
  let showRunErrorDetail = $state(false);
  $effect(() => {
    if (!session.error) showRunErrorDetail = false;
  });
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<section class="pane" tabindex="-1" onkeydown={onKey} bind:this={sectionEl}>
  <ManualTags state={session.manual} disabled={session.running || session.hydrating || session.busy} />
  <TagSessionHeader
    {methods}
    selected={session.selected}
    {sourceLabel}
    {sourceTitle}
    running={session.running}
    reconnecting={session.reconnecting}
    runBlocked={runBlockedReason !== null || session.manual.busy}
    canApply={session.canApply}
    applying={session.busy && !session.applied}
    applied={session.applied}
    acceptedCount={session.acceptedCount}
    preparing={session.preparing}
    hydrating={session.hydrating}
    unitsDone={session.preparing || session.hydrating ? session.prepDone : session.unitsDone}
    unitsTotal={session.preparing || session.hydrating ? session.prepTotal : session.unitsTotal}
    applyingDone={session.busyDone}
    applyingTotal={session.busyTotal}
    runWithTags={runTally.withTags}
    runErrored={runTally.errored}
    {eta}
    {showProgress}
    ontoggle={(id) => session.toggleMethod(id)}
    onrun={() => { rowFilter = 'all'; errorCause = null; searchQuery = ''; focusedRow = 0; focusedChip = 0; void session.run(); }}
    oncancel={() => session.cancel()}
    onapply={() => { void apply(); }}
  />
  {#if session.error}
    <div class="error-bar" role="status">
      <span class="error-bar-text">The tagger run failed. Retry, or check the plugin/repo in Settings.</span>
      <button
        class="error-detail-toggle"
        type="button"
        aria-expanded={showRunErrorDetail}
        onclick={() => { showRunErrorDetail = !showRunErrorDetail; }}
      >{showRunErrorDetail ? 'Hide details' : 'Details'}</button>
      {#if session.failedBatches.length > 0}
        <button
          class="retry-apply"
          type="button"
          disabled={session.busy || session.manual.busy}
          onclick={() => { void retryApply(); }}
        >{session.busy ? 'Retrying…' : 'Retry'}</button>
      {/if}
    </div>
    {#if showRunErrorDetail}
      <div class="error-detail">{session.error}</div>
    {/if}
  {/if}
  {#if runBlockedReason && !session.running}
    <div class="blocked-bar" role="status">{runBlockedReason}</div>
  {/if}
  {#if stalled}
    <div class="stall-bar" role="status">
      <span class="stall-text">
        No progress for {Math.round(STALL_MS / 1000)}s — the tagger may be
        stalled. Cancel to stop the run.
      </span>
      <button
        class="stall-cancel"
        type="button"
        aria-label="Cancel stalled run"
        onclick={() => session.cancel()}
      >
        Cancel
      </button>
    </div>
  {/if}
  {#if appliedSummary}
    <div class="applied-bar" role="status">
      <span class="applied-text">
        Applied {appliedSummary.mappings_applied} tags across {appliedSummary.files}
        {appliedSummary.files === 1 ? 'file' : 'files'}{appliedSummary.skipped > 0
          ? ` · ${appliedSummary.skipped} skipped`
          : ''}
      </span>
      <button
        class="applied-undo"
        type="button"
        onclick={() => { void undo(); }}
        disabled={session.busy || session.manual.busy}
      >{undoLabel}</button>
      <button
        class="applied-close"
        type="button"
        onclick={() => onclose()}
        disabled={session.busy}
      >Close</button>
    </div>
  {/if}
  {#if showSummary}
    <div class="summary-bar" role="status">
      Run complete · {summaryText}
    </div>
  {/if}
  {#if methodsError}
    <div class="empty" role="status">
      <p class="empty-title">Couldn't load taggers</p>
      <p class="empty-hint">{methodsError}</p>
      <button
        class="retry"
        type="button"
        onclick={loadMethods}
        disabled={methodsLoading}
      >{methodsLoading ? 'Retrying…' : 'Retry'}</button>
    </div>
  {:else if noTaggers}
    <div class="empty" role="status">
      <p class="empty-title">No tagger plugins installed</p>
      <p class="empty-hint">
        You can add manual tags above, or install and enable a tagger plugin from the <strong>Plugins</strong> tab,
        then reopen this session.
      </p>
    </div>
  {:else}
    {#if showFilter}
      <TagSessionFilter
        counts={{
          all: session.rows.length,
          tagged: runTally.withTags,
          noNew: runTally.noNew,
          errors: runTally.errored,
        }}
        value={rowFilter}
        onchange={setFilter}
      />
      <TagSessionSearch
        bind:this={searchEl}
        value={searchQuery}
        matchCount={visibleRows.length}
        total={session.rows.length}
        onchange={setSearch}
      />
    {/if}
    {#if errorSummary && errorSummary.groups.length > 0}
      <div class="err-summary" role="group" aria-label="Error causes">
        <div class="err-summary-head">
          <span class="err-summary-title"
            >{errorSummary.total} errored · {errorSummary.truncated ? 'top causes' : 'causes'}</span
          >
          <span class="err-summary-actions">
            {#if session.canRetryErrored}
              <button
                class="err-clear err-retry"
                type="button"
                title="Re-run only the {runTally.errored} errored files"
                onclick={retryErrored}
                >Retry {runTally.errored} errored</button
              >
            {/if}
            {#if errorCause !== null}
              {#if session.canRetryErrored && activeCauseCount > 0}
                <button
                  class="err-clear err-retry"
                  type="button"
                  title="Re-run only the {activeCauseCount} files that failed with this cause"
                  onclick={retryCause}
                  >Retry these {activeCauseCount}</button
                >
              {/if}
              <button class="err-clear" type="button" onclick={clearCause}
                >Show all causes</button
              >
            {/if}
            <button
              class="err-clear"
              type="button"
              title="Copy the full error-cause breakdown to the clipboard"
              onclick={() => { void copyErrorReport(); }}
              >{reportCopied ? 'Copied ✓' : 'Copy report'}</button
            >
          </span>
        </div>
        <ul class="err-causes">
          {#each errorSummary.groups as g, i (g.message)}
            {@const fold = errorSummary.truncated && i === errorSummary.groups.length - 1}
            <li>
              {#if fold}
                <!-- The "N other causes" fold has no single message to key on,
                     so it stays a static, non-clickable row. -->
                <div class="err-cause err-cause-fold">
                  <span class="err-count">{g.count}</span>
                  <span class="err-msg" title={displayCause(g.message)}>{displayCause(g.message)}</span>
                </div>
              {:else}
                <!-- The click/active-state key is always the raw message (it
                     has to match row.error via normalizeErrorMessage) — only
                     the shown text and title go through displayCause. -->
                <button
                  class="err-cause err-cause-btn"
                  class:active={errorCause === g.message}
                  type="button"
                  aria-pressed={errorCause === g.message}
                  title="Show only rows that failed with: {displayCause(g.message)}"
                  onclick={() => selectCause(g.message)}
                >
                  <span class="err-count">{g.count}</span>
                  <span class="err-msg">{displayCause(g.message)}</span>
                </button>
              {/if}
            </li>
          {/each}
        </ul>
      </div>
    {/if}
    {#if showFilter && visibleRows.length === 0}
      <div class="empty" role="status">
        {#if normalizedQuery !== ''}
          <p class="empty-title">No filenames match “{searchQuery.trim()}”</p>
          <p class="empty-hint">Clear the search or widen the status filter above.</p>
        {:else}
          <p class="empty-title">No files match this filter</p>
          <p class="empty-hint">Pick a different status above to review those rows.</p>
        {/if}
      </div>
    {:else}
      <TagSessionSheet
        rows={visibleRows}
        {files}
        ontogglechip={(h, t) => session.toggleChip(h, t)}
        onopen={openThumb}
        {focusedRow}
        {focusedChip}
        focusActive={navEngaged}
      />
    {/if}
    <!-- Shortcut legend (review B5). The pane is keyboard-first — a rich keymap
         (row/chip nav, veto, apply, cancel) exists in `tag-session-keys.ts` but
         nothing in the UI surfaced it, so users veto/apply by mouse and never
         learn the fast path. A compact always-visible footer strip makes the
         model discoverable without a modal. Kept in sync with `tagSessionKey`. -->
    <footer class="legend" aria-label="Keyboard shortcuts">
      <span class="legend-item"><kbd>j</kbd><kbd>k</kbd> row</span>
      <span class="legend-item"><kbd>PgUp</kbd><kbd>PgDn</kbd> page</span>
      <span class="legend-item"><kbd>Home</kbd><kbd>End</kbd> ends</span>
      <span class="legend-item"><kbd>←</kbd><kbd>→</kbd> chip</span>
      <span class="legend-item"><kbd>Space</kbd> veto chip</span>
      <span class="legend-item"><kbd>x</kbd> veto row</span>
      {#if showFilter}
        <span class="legend-item"><kbd>f</kbd> filter</span>
        <span class="legend-item"><kbd>/</kbd> search</span>
      {/if}
      {#if showFilter && runTally.errored > 0}
        <span class="legend-item"><kbd>n</kbd><kbd>N</kbd> error</span>
      {/if}
      <span class="legend-item"><kbd>Ctrl</kbd>+<kbd>Enter</kbd> apply</span>
      <span class="legend-item"><kbd>Esc</kbd> {session.running ? 'cancel' : 'close'}</span>
    </footer>
  {/if}
</section>

<style>
  .pane {
    height: 100%;
    display: flex;
    flex-direction: column;
    background: var(--ink-850);
  }
  .error-bar {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 6px 14px;
    background: var(--err-bg);
    border-bottom: 1px solid var(--err-line);
    font: 500 11.5px/1.4 var(--mono);
    color: var(--warn);
  }
  .error-bar-text { flex: 1; min-width: 0; }
  .error-detail-toggle {
    flex: none;
    height: 22px;
    padding: 0 8px;
    background: var(--ink-900);
    color: var(--warn);
    border: 1px solid var(--err-line);
    border-radius: 6px;
    font: 500 10.5px/1 var(--mono);
    cursor: pointer;
  }
  .error-detail-toggle:hover { filter: brightness(1.15); }
  .error-detail-toggle:focus-visible { outline: 2px solid var(--warn); outline-offset: 2px; }
  .error-detail {
    padding: 6px 14px;
    background: var(--ink-900);
    border-bottom: 1px solid var(--err-line);
    font: 500 11px/1.5 var(--mono);
    color: var(--text-mute);
    user-select: text;
  }
  .retry-apply {
    flex: none;
    height: 26px;
    padding: 0 12px;
    background: var(--ink-900);
    color: var(--warn);
    border: 1px solid var(--err-line);
    border-radius: 8px;
    font: 500 11.5px/1 var(--mono);
    cursor: pointer;
  }
  .retry-apply:hover:not(:disabled) { filter: brightness(1.15); }
  .retry-apply:disabled { opacity: 0.5; cursor: default; }
  .retry-apply:focus-visible { outline: 2px solid var(--warn); outline-offset: 2px; }
  .applied-bar {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 6px 14px;
    background: var(--ink-800);
    border-bottom: 1px solid var(--line);
    font: 500 11.5px/1.4 var(--mono);
    color: var(--text-dim);
  }
  .applied-text { flex: 1; min-width: 0; }
  .applied-undo,
  .applied-close {
    flex: none;
    height: 26px;
    padding: 0 12px;
    background: var(--ink-900);
    color: var(--accent);
    border: 1px solid var(--accent-deep);
    border-radius: 8px;
    font: 500 11.5px/1 var(--mono);
    cursor: pointer;
  }
  .applied-undo:hover:not(:disabled),
  .applied-close:hover:not(:disabled) { border-color: var(--accent); }
  .applied-undo:disabled,
  .applied-close:disabled { opacity: 0.5; cursor: default; }
  .applied-undo:focus-visible,
  .applied-close:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .stall-bar {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 6px 14px;
    background: var(--ink-800);
    border-bottom: 1px solid var(--err-line);
    font: 500 11.5px/1.4 var(--mono);
    color: var(--warn);
  }
  .summary-bar {
    padding: 6px 14px;
    background: var(--ink-800);
    border-bottom: 1px solid var(--line);
    font: 500 11.5px/1.4 var(--mono);
    color: var(--text-dim);
  }
  .blocked-bar {
    padding: 6px 14px;
    background: var(--err-bg);
    border-bottom: 1px solid var(--err-line);
    font: 500 11.5px/1.4 var(--mono);
    color: var(--warn);
  }
  .stall-text { flex: 1; min-width: 0; }
  .stall-cancel {
    flex: none;
    height: 26px;
    padding: 0 12px;
    background: var(--ink-900);
    color: var(--warn);
    border: 1px solid var(--err-line);
    border-radius: 8px;
    font: 500 11.5px/1 var(--mono);
    cursor: pointer;
  }
  .stall-cancel:focus-visible { outline: 2px solid var(--warn); outline-offset: 2px; }
  .empty {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 8px;
    padding: 24px;
    text-align: center;
  }
  .empty-title {
    margin: 0;
    font: 600 13px/1.4 var(--mono);
    color: var(--text);
  }
  .empty-hint {
    margin: 0;
    max-width: 360px;
    font: 500 11.5px/1.6 var(--mono);
    color: var(--text-mute);
  }
  .empty-hint strong {
    font-weight: 600;
    color: var(--text-dim);
  }
  .retry {
    margin-top: 4px;
    height: 28px;
    padding: 0 14px;
    background: var(--ink-900);
    color: var(--accent);
    border: 1px solid var(--accent-deep);
    border-radius: 8px;
    font: 500 11.5px/1 var(--mono);
    cursor: pointer;
  }
  .retry:hover:not(:disabled) { border-color: var(--accent); }
  .retry:disabled { opacity: 0.5; cursor: default; }
  .retry:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .err-summary {
    flex: none;
    padding: 6px 14px 8px;
    border-bottom: 1px solid var(--line);
    background: var(--ink-900);
  }
  .err-summary-head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
    margin-bottom: 4px;
  }
  .err-summary-title {
    font: 600 10.5px/1.4 var(--mono);
    letter-spacing: 0.02em;
    text-transform: uppercase;
    color: var(--warn);
  }
  .err-summary-actions {
    flex: none;
    display: inline-flex;
    align-items: baseline;
    gap: 6px;
  }
  .err-clear {
    flex: none;
    padding: 1px 6px;
    background: var(--ink-800);
    color: var(--text-dim);
    border: 1px solid var(--line);
    border-radius: 6px;
    font: 500 10px/1.4 var(--mono);
    cursor: pointer;
  }
  .err-clear:hover { border-color: var(--warn); color: var(--warn); }
  .err-clear:focus-visible { outline: 2px solid var(--warn); outline-offset: 2px; }
  /* The retry action is the primary hand-off from the breakdown — tint it with
     the accent so it reads as an action, not just a view toggle. */
  .err-retry { color: var(--accent); border-color: var(--accent-deep); }
  .err-retry:hover { border-color: var(--accent); color: var(--accent); }
  .err-retry:focus-visible { outline-color: var(--accent); }
  .err-causes {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .err-causes li { display: block; }
  .err-cause {
    display: flex;
    align-items: baseline;
    gap: 8px;
    width: 100%;
    font: 500 11.5px/1.4 var(--mono);
    color: var(--text-dim);
  }
  /* The clickable causes are buttons — strip the native chrome and let the row
     read like the static fold row until hovered/selected. */
  .err-cause-btn {
    padding: 2px 6px;
    margin: 0 -6px;
    background: none;
    border: 1px solid transparent;
    border-radius: 6px;
    text-align: left;
    cursor: pointer;
  }
  .err-cause-btn:hover { background: var(--ink-800); }
  .err-cause-btn.active {
    background: var(--ink-800);
    border-color: var(--warn);
  }
  .err-cause-btn:focus-visible { outline: 2px solid var(--warn); outline-offset: 1px; }
  .err-count {
    flex: none;
    min-width: 3ch;
    text-align: right;
    color: var(--warn);
    font-weight: 600;
  }
  .err-msg {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .legend {
    flex: none;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px 14px;
    padding: 5px 14px;
    background: var(--ink-900);
    border-top: 1px solid var(--line);
    font: 500 10.5px/1.4 var(--mono);
    color: var(--text-mute);
  }
  .legend-item {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    white-space: nowrap;
  }
  .legend kbd {
    display: inline-block;
    min-width: 1em;
    padding: 1px 4px;
    background: var(--ink-800);
    border: 1px solid var(--line);
    border-radius: 4px;
    font: inherit;
    color: var(--text-dim);
    text-align: center;
  }
</style>
