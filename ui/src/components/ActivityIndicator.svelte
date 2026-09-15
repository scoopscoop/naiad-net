<script lang="ts">
  import { onDestroy } from 'svelte';
  import { fade } from 'svelte/transition';
  import { activity, type JobHandle } from '../lib/activity.svelte';
  import { createTaskbarSink, sendTaskbarProgress, taskbarProgress } from '../lib/taskbar';
  import {
    health,
    listTagSessions,
    getTagSession,
    deleteTagSession,
    type WatchStatus,
    type CatchupStatus,
    type WarmupStatus,
    type WarmupPhase,
    type RelationRebuildStatus,
  } from '../lib/api';
  import { catchup } from '../lib/catchup.svelte';
  import { tabs } from '../lib/tabs.svelte';
  import type { TagSessionSummary } from '../lib/types';
  import { elapsedLabel } from '../lib/elapsed';
  import Icon from './Icon.svelte';

  /** How long a finished *warning* keeps the dot lit before decaying to idle.
   *  Errors do not use this — they stay red until the entry leaves the store
   *  (dismissed, or replaced by a re-run of the same kind), matching the OS
   *  taskbar button (#281 §4.2, #291). The activity store is a pure state
   *  container, so this decay is presentation and lives here (#34). */
  const LINGER_MS = 6000;
  const POLL_MS = 5000;
  /** Cadence while the daemon is still warming its caches. The 5s steady-state
   *  poll means the first "something is happening" paint can land up to 5s after
   *  launch — squarely in the window where a cold start otherwise looks dead
   *  (#130). Reverts to `POLL_MS` the moment the warmup reports complete.
   *
   *  2s rather than 1s: startup is exactly the window where WebView2's ~6-socket
   *  cap is scarce (#115), shared with the first search and the thumbnail
   *  stream. Health does no DB work so it cannot be disk-starved, but there is
   *  no reason to take a socket five times as often to shave one second off a
   *  paint. */
  const STARTUP_POLL_MS = 2000;
  /** Only announce a startup that the user actually waited on. A warm start
   *  finishes in well under this and stays silent; a cold 95k-file start takes
   *  minutes and earns a toast. Failures announce regardless. */
  const STARTUP_ANNOUNCE_MS = 10_000;

  /** How long the toast lingers after a job reaches a terminal state, for a job
   *  that was announcing while it ran (pulls). Its toast has been on screen for
   *  the whole run, so this is only a fade-out tail. */
  const ANNOUNCE_GRACE_MS = 2000;
  /** How long the toast lingers for a job that only becomes announced at its
   *  terminal patch — the startup scan. This is the toast's *entire* lifetime,
   *  not a tail: it appears for the first time at that moment. Two seconds
   *  defeated the point, since we announce precisely because the user waited
   *  long enough (>10s) to have looked away (#130 review). */
  const TERMINAL_ANNOUNCE_GRACE_MS = 9000;
  /** Opacity-only fade duration; 0 under reduced motion (no fade, just hide). */
  const reduceMotion =
    typeof window !== 'undefined' &&
    !!window.matchMedia?.('(prefers-reduced-motion: reduce)').matches;
  const fadeMs = reduceMotion ? 0 : 200;

  /** The dot's color channel: daemon reachability + worst lingering outcome.
   *  "Busy" is no longer a dot state — it is the ring, an independent channel
   *  (#133), so a warning stays visible while other work is still running. */
  type DotState = 'offline' | 'error' | 'warning' | 'idle';
  type Health = Exclude<DotState, 'offline'>;

  let online = $state(true);
  let open = $state(false);
  let wrap = $state<HTMLElement | null>(null);
  let trigger = $state<HTMLButtonElement | null>(null);
  /** Keys (`id:status`) of *warning* entries whose linger has run out. Errors
   *  never enter this set (see `lingers` below), so they never drop out of
   *  `visible`. Keyed per entry, not on the aggregate: a warning that later
   *  reappears under the same id (unlikely, but not ruled out) must still be
   *  able to re-arm its own timer independent of any other entry. */
  let expired = $state<string[]>([]);
  const timers = new Map<string, ReturnType<typeof setTimeout>>();

  const key = (a: { id: number; status: string }) => `${a.id}:${a.status}`;
  const isTerminal = (s: string) => s === 'error' || s === 'warning';
  /** Which terminal statuses decay to idle after `LINGER_MS`. Errors are
   *  deliberately excluded — they latch until dismissed or replaced (#291). */
  const lingers = (s: string) => s === 'warning';

  // Background watch-registration surfaced as a normal activity job (issue
  // #110 part 2). Driven by the health poll — per-root, seconds-scale work
  // fits the 5s cadence, so no separate stream. Panel-only (never announces).
  let watchJob: JobHandle | null = null;
  let watchJobSettled = false;

  function watchBasename(p: string): string {
    const parts = p.split(/[\\/]/).filter(Boolean);
    return parts[parts.length - 1] ?? p;
  }
  function watchDetail(w: WatchStatus): string {
    const where = w.current ? ` (${watchBasename(w.current)})` : '';
    return `folder ${w.done}/${w.total}${where}`;
  }
  function applyWatchStatus(w: WatchStatus | null) {
    if (!w || w.total === 0 || watchJobSettled) return;
    if (!watchJob) {
      // Already finished before the first poll landed. A clean run is nothing to
      // show; a failed one is the opposite. An unreachable root fails in well
      // under one poll interval, so the failure case is *more* likely to land
      // pre-first-poll than to be caught running — returning here swallowed it
      // permanently, latch and all (#313). Open the job anyway so the block
      // below can warn on it.
      if (w.complete && w.failed.length === 0) {
        watchJobSettled = true;
        return;
      }
      watchJob = activity.begin({
        label: 'Watching folders',
        kind: 'watch-register',
        detail: watchDetail(w),
      });
    }
    if (w.complete) {
      if (w.failed.length > 0) {
        const names = w.failed.map((f) => watchBasename(f.path)).join(', ');
        watchJob.warn(
          `${w.failed.length} folder${w.failed.length === 1 ? '' : 's'} could not be watched: ${names}. Check that the folder still exists and is reachable.`,
          { detail: `${w.done}/${w.total} registered` },
        );
      } else {
        watchJob.succeed({ detail: `${w.total} folder${w.total === 1 ? '' : 's'} watched` });
      }
      watchJob = null;
      watchJobSettled = true;
    } else {
      watchJob.progress({ detail: watchDetail(w), done: w.done, total: w.total });
    }
  }

  // Startup cache warmup surfaced as a normal activity job (#130). Before this
  // the ~96s warmup on a cold 95k-file library was invisible: the catch-up scan
  // defers behind it (#126) so its counters stay at zero, and the panel read
  // "Nothing running." for the whole window. Panel-only; the scan below owns the
  // completion announcement for the startup as a whole.
  let warmupJob: JobHandle | null = null;
  let warmupJobSettled = false;
  /** When the first incomplete warmup poll landed — the start of "startup" for
   *  the announce threshold. 0 until a warming daemon is observed. */
  let startupBeganAt = 0;

  const WARMUP_DETAIL: Record<WarmupPhase, string> = {
    idle: '',
    queued: '',
    graph: 'building tag relations',
    completion: 'preparing tag suggestions',
    done: '',
  };

  function applyWarmupStatus(w: WarmupStatus | null) {
    // `idle` means no warmup was ever spawned (a daemon with no read pool), and
    // a pre-#130 daemon sends no warmup block at all. `queued` means the warmup
    // is parked on the startup gate with nothing read yet — incomplete, but not
    // yet work to show, and deliberately not latching `settled` so the job still
    // appears when it starts. None of the three is work to show.
    if (!w || w.phase === 'idle' || w.phase === 'queued' || warmupJobSettled) return;
    if (!warmupJob) {
      // Already warm before the first poll landed — the common warm-launch case.
      // Returning here is also what keeps a sub-second warmup from flickering a
      // row into the panel: the job only exists if a poll caught it incomplete,
      // and at the startup cadence that means it ran for at least ~1s.
      if (w.complete) {
        warmupJobSettled = true;
        return;
      }
      startupBeganAt = Date.now();
      warmupJob = activity.begin({
        label: 'Preparing library',
        kind: 'warmup',
        detail: WARMUP_DETAIL[w.phase],
      });
    }
    if (w.complete) {
      warmupJob.succeed({ detail: 'ready' });
      warmupJob = null;
      warmupJobSettled = true;
    } else {
      warmupJob.progress({ detail: WARMUP_DETAIL[w.phase] });
    }
  }

  // Mid-session relation-graph rebuild surfaced as an announced activity job
  // (toast + panel row). Every tag write bumps the relation-graph version, and
  // the next search rebuilds the merged graph inline — tens of seconds cold on
  // a 95k-file library — so a search that "hung" for a minute after tagging was
  // really this. Announced, unlike the warmup: the user is mid-task and waiting
  // on it right now, not watching a cold start.
  let relationJob: JobHandle | null = null;

  function relationDetail(r: RelationRebuildStatus): string {
    const step = WARMUP_DETAIL[r.phase] || WARMUP_DETAIL.graph;
    return `${step} · ${elapsedLabel(r.elapsed_ms)}`;
  }

  /** Only announce a rebuild that has already run this long: a poll that lands
   *  on a sub-second rebuild (small library) would otherwise pop a toast for
   *  work that is over by the next poll — the same guard the warmup and the
   *  catch-up scan apply. A job that begins under the threshold is panel-only
   *  and promoted on a later poll. */
  const REBUILD_ANNOUNCE_MS = 1500;

  function applyRelationStatus(r: RelationRebuildStatus | null) {
    if (r?.rebuilding) {
      const announce = r.elapsed_ms >= REBUILD_ANNOUNCE_MS;
      if (relationJob) {
        relationJob.progress({ detail: relationDetail(r), announce });
        return;
      }
      // The startup warmup's own graph build raises the same flag; while its
      // "Preparing library" row is on screen a second row would be a duplicate.
      // Keyed on the row, not on `warmup.complete`: a rebuild during a parked
      // (`queued`) warmup has no row covering it and must still show. A job
      // already begun is never settled by that row appearing — the build is
      // still running, and "ready" would be a lie followed by a duplicate.
      if (warmupJob) return;
      relationJob = activity.begin({
        label: 'Rebuilding tag relations',
        kind: 'relation-rebuild',
        detail: relationDetail(r),
        announce,
      });
    } else if (relationJob) {
      relationJob.succeed({ detail: 'ready' });
      relationJob = null;
    }
  }

  // Background catch-up rescan surfaced as a normal activity job (issue #119),
  // exactly like watch-registration above. Driven by the same health poll.
  let catchupJob: JobHandle | null = null;
  let catchupJobSettled = false;
  /** Previous (imported, timestamp) sample, for the files/s readout. */
  let lastImported = 0;
  let lastImportedAt = 0;
  /** Smoothed indexing rate in files/s; 0 until two samples have advanced. */
  let importRate = 0;

  /** Fold one poll into the smoothed rate. Exponential smoothing keeps the
   *  readout steady when poll intervals jitter or a tick lands mid-batch. */
  function sampleRate(s: CatchupStatus): void {
    const now = Date.now();
    if (lastImportedAt > 0 && s.imported > lastImported) {
      const dt = (now - lastImportedAt) / 1000;
      if (dt > 0) {
        const instant = (s.imported - lastImported) / dt;
        importRate = importRate > 0 ? importRate * 0.6 + instant * 0.4 : instant;
      }
    }
    lastImportedAt = now;
    lastImported = s.imported;
  }

  function catchupDetail(s: CatchupStatus, deferred: boolean): string {
    // Nothing indexed yet: say why rather than showing a meaningless "0 files".
    if (s.imported === 0 && !s.complete) {
      return deferred ? 'waiting for the library to finish loading' : 'starting…';
    }
    const where = s.current ? ` · ${watchBasename(s.current)}` : '';
    const speed = importRate >= 1 ? ` · ${Math.round(importRate).toLocaleString()}/s` : '';
    return `${s.imported.toLocaleString()} files${speed}${where}`;
  }

  /** Whether the scan is pending rather than active: the daemon marks it running
   *  before deferring it behind the warmup, so counters stay at zero until the
   *  scan thread is actually spawned (`daemon/src/lib.rs`, #126).
   *
   *  `roots_total` is the discriminator, not `imported`: the first progress tick
   *  from `rescan_roots` sets it, so a scan that has started but not yet indexed
   *  anything reads as active. Keying on `imported` alone claimed "waiting" while
   *  the scan was genuinely running — visible whenever the warmup outlives
   *  `CATCHUP_SCAN_DEFER_TIMEOUT` and the two overlap. */
  function isDeferred(s: CatchupStatus, w: WarmupStatus | null): boolean {
    return (
      !!w && !w.complete && s.running && !s.complete && s.roots_total === 0 && s.imported === 0
    );
  }

  function applyCatchupStatus(s: CatchupStatus | null, w: WarmupStatus | null) {
    // No scan ran (default all-zero status, `running` false) → nothing to show.
    // A *deferred* scan also reports all-zero counters but sets `running`, and
    // that is precisely the case this used to drop on the floor (#130).
    if (!s || (!s.running && s.roots_total === 0 && s.imported === 0) || catchupJobSettled) return;
    const deferred = isDeferred(s, w);
    if (!catchupJob) {
      // Already finished before the first poll landed — quiet for a clean scan,
      // but a scan that could not index everything still warns. That count is
      // the user's only notice those files are missing, and it must not be lost
      // just because a small library beat the first poll (#313).
      if (s.complete && s.errors === 0) {
        catchupJobSettled = true;
        return;
      }
      if (startupBeganAt === 0) startupBeganAt = Date.now();
      catchupJob = activity.begin({
        label: 'Library scan',
        kind: 'catchup-scan',
        detail: catchupDetail(s, deferred),
        queued: deferred,
      });
    }
    if (s.complete) {
      // Announce only a startup the user actually waited on; always announce a
      // scan that could not index everything.
      const waited = startupBeganAt > 0 && Date.now() - startupBeganAt >= STARTUP_ANNOUNCE_MS;
      const detail = `${s.imported.toLocaleString()} files`;
      if (s.errors > 0) {
        catchupJob.warn(
          `${s.errors.toLocaleString()} file${s.errors === 1 ? '' : 's'} could not be indexed. Check naiad.log for details.`,
          { detail, announce: true },
        );
      } else {
        catchupJob.succeed({ detail, announce: waited });
      }
      catchupJob = null;
      catchupJobSettled = true;
    } else {
      sampleRate(s);
      // Background scans report total=0 → leave done/total unset (indeterminate).
      catchupJob.progress({ detail: catchupDetail(s, deferred), queued: deferred });
    }
  }

  // Poll daemon liveness + watch-registration. Lifted out of TitleBar, which
  // had no business owning it.
  $effect(() => {
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const tick = async () => {
      const res = await health();
      if (cancelled) return;
      online = res.ok;
      if (!res.ok) {
        // Daemon offline: clear resume sessions and settle any in-flight jobs.
        resumeSessions = [];
        // Daemon offline: settle any in-flight jobs so they do not remain
        // 'running' forever, then reset the latches so a fresh run on reconnect
        // is detected and surfaced as a new job.
        if (watchJob) {
          watchJob.fail("lost contact with Naiad's background service. Check it's running.");
          watchJob = null;
        }
        watchJobSettled = false;
        if (warmupJob) {
          // Announce, like the scan below: a daemon that dies mid-warmup is the
          // more alarming of the two, and staying silent about it because the
          // panel happens to be shut would be the #130 bug all over again.
          warmupJob.fail("lost contact with Naiad's background service. Check it's running.", { announce: true });
          warmupJob = null;
        }
        warmupJobSettled = false;
        if (relationJob) {
          relationJob.fail("lost contact with Naiad's background service. Check it's running.", { announce: true });
          relationJob = null;
        }
        if (catchupJob) {
          catchupJob.fail("lost contact with Naiad's background service. Check it's running.", { announce: true });
          catchupJob = null;
        }
        catchupJobSettled = false;
        startupBeganAt = 0;
        lastImportedAt = 0;
        lastImported = 0;
        importRate = 0;
        catchup.set(null);
      } else {
        applyWatchStatus(res.watch);
        // Warmup first: the scan reads it to tell "deferred" from "starting".
        applyWarmupStatus(res.warmup);
        applyRelationStatus(res.relations);
        applyCatchupStatus(res.scan, res.warmup);
        catchup.set(res.scan);
        // Fetch unfinished durable sessions on every poll (§9.3). Fire-and-forget:
        // the effect has its own cancel guard so stale results are ignored.
        fetchResumeSessions();
      }
      if (cancelled) return;
      // Poll fast only while the daemon says it is still warming. A pre-#130
      // daemon sends no warmup block, so it stays on the steady cadence.
      // Same fast cadence while a relation rebuild is in flight: its detail
      // carries a live elapsed readout, and the job should settle promptly
      // once the search it was blocking returns.
      const warming = res.ok && !!res.warmup && !res.warmup.complete;
      const rebuilding = res.ok && !!res.relations && res.relations.rebuilding;
      timer = setTimeout(tick, warming || rebuilding ? STARTUP_POLL_MS : POLL_MS);
    };
    tick();
    return () => {
      cancelled = true;
      if (timer !== undefined) clearTimeout(timer);
    };
  });

  // Arm one linger per warning entry, once. Entries that leave the store (or
  // transition to another status) drop their timer and their expiry, so the
  // same id lights the dot again the next time it warns. Errors are excluded
  // (`lingers`) — they never get a timer, so they never expire (#291).
  $effect(() => {
    const live = new Set(activity.activities.filter((a) => lingers(a.status)).map(key));

    for (const [k, t] of timers) {
      if (!live.has(k)) {
        clearTimeout(t);
        timers.delete(k);
      }
    }
    if (expired.some((k) => !live.has(k))) expired = expired.filter((k) => live.has(k));

    for (const k of live) {
      if (timers.has(k) || expired.includes(k)) continue;
      timers.set(
        k,
        setTimeout(() => {
          timers.delete(k);
          expired = [...expired, k];
        }, LINGER_MS),
      );
    }
  });

  // #281: the fourth presentation channel — the OS taskbar button, the only
  // one that survives minimizing. Pure derivation and rate-limiting live in
  // lib/taskbar.ts; this is just the reactive hook-up. Outside Tauri
  // `sendTaskbarProgress` is a no-op, so the browser build is untouched.
  const taskbarSink = createTaskbarSink(sendTaskbarProgress);
  $effect(() => {
    taskbarSink.push(taskbarProgress(activity.activities));
  });

  // The entry to announce: the most-recently-started flagged one. A newer
  // announced pull replaces an older one (they share kind 'pull-tags', so the
  // store already collapses terminal ones).
  const announceCandidate = $derived.by(() => {
    for (let i = activity.activities.length - 1; i >= 0; i--) {
      if (activity.activities[i].announce) return activity.activities[i];
    }
    return null;
  });

  // Keys (`id:status`) of terminal announced entries whose grace has run out —
  // after which the toast fades. Keyed like the linger set so a re-run (new id)
  // re-announces.
  let announceExpired = $state<string[]>([]);
  const announceTimers = new Map<string, ReturnType<typeof setTimeout>>();

  // Ids seen announcing while still running. Their toast has already been on
  // screen for the whole job, so the short fade-out tail is right; anything else
  // is appearing for the first time at its terminal moment and needs long enough
  // to actually be read.
  const announcedWhileRunning = new Set<number>();
  $effect(() => {
    const liveIds = new Set(activity.activities.map((a) => a.id));
    for (const a of activity.activities) {
      if (a.announce && a.status === 'running') announcedWhileRunning.add(a.id);
    }
    // Entries leave the store on dismiss or terminal-replacement; drop their ids
    // so the set cannot grow without bound across a long session.
    for (const id of announcedWhileRunning) {
      if (!liveIds.has(id)) announcedWhileRunning.delete(id);
    }
  });

  $effect(() => {
    const c = announceCandidate;
    const liveKey = c && c.status !== 'running' ? key(c) : null;
    // Ids still present in the store — only prune timers/expiries for entries
    // that have left entirely. An entry that expired once must stay expired so
    // announce:false on a newer job cannot resurrect an older toast (#228 F1).
    const liveActivityIds = new Set(activity.activities.map((a) => a.id));

    // Drop timers/expiries only for entries whose activity is gone from the store.
    for (const [k, t] of announceTimers) {
      if (!liveActivityIds.has(parseInt(k))) {
        clearTimeout(t);
        announceTimers.delete(k);
      }
    }
    if (announceExpired.some((k) => !liveActivityIds.has(parseInt(k)))) {
      announceExpired = announceExpired.filter((k) => liveActivityIds.has(parseInt(k)));
    }

    // Arm the grace timer once for a terminal announced entry. A job that never
    // announced while running is showing its toast for the first time here, so
    // it gets the long grace rather than a 2s fade-out tail.
    if (liveKey && c && !announceTimers.has(liveKey) && !announceExpired.includes(liveKey)) {
      const graceMs = announcedWhileRunning.has(c.id)
        ? ANNOUNCE_GRACE_MS
        : TERMINAL_ANNOUNCE_GRACE_MS;
      announceTimers.set(
        liveKey,
        setTimeout(() => {
          announceTimers.delete(liveKey);
          announceExpired = [...announceExpired, liveKey];
        }, graceMs),
      );
    }
  });

  // What the toast shows: the candidate, unless the panel is open (it takes
  // over) or a terminal candidate has passed its grace (faded out).
  const toast = $derived.by(() => {
    const c = announceCandidate;
    if (!c || open) return null;
    if (c.status !== 'running' && announceExpired.includes(key(c))) return null;
    return c;
  });

  // A press on a non-focusable region of the panel blurs the trigger to <body>,
  // which gives `focusout` a null relatedTarget. That case is ignored below, so
  // dismissal by pointer is handled here instead of by suppressing mousedown —
  // the panel's error text stays selectable.
  $effect(() => {
    const el = wrap;
    if (!open || !el) return;
    const outside = (e: PointerEvent) => {
      if (e.target instanceof Node && !el.contains(e.target)) open = false;
    };
    window.addEventListener('pointerdown', outside, true);
    return () => window.removeEventListener('pointerdown', outside, true);
  });

  onDestroy(() => {
    for (const t of timers.values()) clearTimeout(t);
    timers.clear();
    for (const t of announceTimers.values()) clearTimeout(t);
    announceTimers.clear();
    taskbarSink.dispose();
  });

  // Two channels instead of one aggregate (#133): the dot's color is *health*
  // (worst not-yet-lingered outcome), the ring is *activity* (anything
  // running). The old single channel forced them to fight — a warning raised
  // mid-scan was invisible until the scan finished.
  const visible = $derived(
    activity.activities.filter((a) => !(isTerminal(a.status) && expired.includes(key(a)))),
  );
  const busy = $derived(visible.some((a) => a.status === 'running'));
  const worst = $derived.by((): Health => {
    if (visible.some((a) => a.status === 'error')) return 'error';
    if (visible.some((a) => a.status === 'warning')) return 'warning';
    return 'idle';
  });

  const dotState = $derived.by((): DotState => (online ? worst : 'offline'));
  const ringing = $derived(online && busy);

  const labels: Record<DotState, string> = {
    offline: 'daemon offline',
    error: 'background service ok, something failed. Open the panel for details.',
    warning: 'background service ok, something needs attention. Open the panel for details.',
    idle: 'daemon ok, idle',
  };

  const dotLabel = $derived.by(() => {
    if (!ringing) return labels[dotState];
    return dotState === 'idle' ? 'daemon ok, working' : `${labels[dotState]} Still working.`;
  });

  // Newest first: the store appends, and the thing that just started is the
  // thing the user came to look at.
  const entries = $derived(activity.activities.toReversed());

  // Resume list: unfinished durable sessions (§9.3). Fetched when the daemon is
  // online; replaced with [] on daemon offline. The activity pip does NOT change
  // color for these (it signals health, not backlog).
  let resumeSessions = $state<TagSessionSummary[]>([]);
  /** Id of the session currently being resumed, or null when none is in
   *  flight. A single global boolean here made every row's button disable
   *  together but never told the clicked row apart from the rest — the user
   *  saw no feedback that their click landed (#291). */
  let resumingId = $state<number | null>(null);

  /** Relative time label for the resume list (e.g. "2d ago", "3h ago"). */
  function relTime(unixSec: number): string {
    const diffSec = Math.floor(Date.now() / 1000) - unixSec;
    if (diffSec < 60) return 'just now';
    if (diffSec < 3600) return `${Math.floor(diffSec / 60)}m ago`;
    if (diffSec < 86400) return `${Math.floor(diffSec / 3600)}h ago`;
    return `${Math.floor(diffSec / 86400)}d ago`;
  }

  async function fetchResumeSessions() {
    try {
      const resp = await listTagSessions();
      resumeSessions = resp.sessions;
    } catch {
      // Daemon may not support durable sessions (old daemon) — stay empty.
      resumeSessions = [];
    }
  }

  async function handleResume(s: TagSessionSummary) {
    if (resumingId !== null) return;
    if (s.status === 'stalled') return;
    resumingId = s.session_id;
    try {
      const resp = await getTagSession(s.session_id);
      // Build minimal FileDto stubs from the hash list — hash is all the session needs.
      const files = resp.file_hashes.map((h) => ({
        hash: h, name: h, size: 0, path: '', imported_at: 0,
        created_at: null, modified_at: null, mime: null,
      }));
      tabs.openTagSessionRehydrate(resp, files);
      // Remove from the resume list so it doesn't re-appear on the next poll.
      resumeSessions = resumeSessions.filter((x) => x.session_id !== s.session_id);
      open = false;
    } catch {
      // Silently ignore — the row stays in the list.
    } finally {
      resumingId = null;
    }
  }

  async function handleDiscard(s: TagSessionSummary) {
    try {
      await deleteTagSession(s.session_id);
      resumeSessions = resumeSessions.filter((x) => x.session_id !== s.session_id);
    } catch {
      // Silently ignore.
    }
  }

  // Dismissing unmounts the button that holds focus, which would drop focus to
  // <body> — outside the wrapper that owns the Escape handler, and past the
  // focusout guard that ignores a null relatedTarget. Hand focus back first.
  function dismiss(id: number) {
    trigger?.focus();
    activity.dismiss(id);
  }

  function percent(done?: number, total?: number): number | null {
    if (!total || total <= 0 || done === undefined) return null;
    return Math.max(0, Math.min(100, Math.round((done / total) * 100)));
  }
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<!-- Escape must close the panel even when focus is on a dismiss button inside
     it — that is precisely where keyboard users land after tabbing in. The
     handler belongs on the wrapper so bubbled keydown events from panel
     children are caught. The wrapper itself is not interactive; all reachable
     targets (trigger button, dismiss buttons) are. -->
<div
  class="wrap"
  bind:this={wrap}
  onkeydown={(e) => {
    if (e.key === 'Escape' && open) {
      open = false;
      // Closing unmounts whatever panel button held focus; hand it back to
      // the dot so keyboard users are not dropped on <body> (quickstart §2).
      trigger?.focus();
      e.stopPropagation();
    }
  }}
  onfocusout={(e) => {
    // A null relatedTarget means focus went nowhere focusable (a press on the
    // panel's own text). Only a move to a real target outside closes.
    if (!(e.relatedTarget instanceof Node)) return;
    if (e.currentTarget instanceof HTMLElement && !e.currentTarget.contains(e.relatedTarget))
      open = false;
  }}
>
  <button
    class="trigger"
    type="button"
    bind:this={trigger}
    data-state={dotState}
    data-busy={ringing || undefined}
    aria-controls="activity-panel"
    aria-expanded={open}
    aria-label={dotLabel}
    onclick={() => (open = !open)}
  >
    <span class="text">daemon</span>
    <span class="mark" aria-hidden="true">
      {#if ringing}<span class="ring"></span>{/if}
      <span class="dot"></span>
    </span>
    <span class="caret" aria-hidden="true"><Icon name="chevron-down" size={12} /></span>
  </button>

  {#if toast}
    {@const pct = percent(toast.done, toast.total)}
    <div
      class="toast"
      role="status"
      aria-live="polite"
      data-status={toast.status}
      transition:fade={{ duration: fadeMs }}
    >
      <div class="toast-row">
        <span class="toast-label">{toast.label}</span>
        {#if toast.detail}<span class="toast-detail">{toast.detail}</span>{/if}
      </div>
      {#if toast.status === 'running' && pct !== null}
        <div
          class="toast-bar"
          role="progressbar"
          aria-label={toast.label}
          aria-valuemin="0"
          aria-valuemax={toast.total}
          aria-valuenow={toast.done}
        >
          <span style="width: {pct}%"></span>
        </div>
      {/if}
    </div>
  {/if}

  {#if open}
    <div id="activity-panel" class="panel" role="region" aria-label="activity">
      {#if entries.length === 0 && resumeSessions.length === 0}
        <p class="empty">Nothing running.</p>
      {:else}
        <ul>
          {#each entries as a (a.id)}
            {@const pct = percent(a.done, a.total)}
            <li>
              <div class="row">
                <span class="label">{a.label}</span>
                <button
                  class="x"
                  type="button"
                  aria-label={`dismiss ${a.label}`}
                  onclick={() => dismiss(a.id)}>×</button>
              </div>
              {#if a.detail}<p class="detail">{a.detail}</p>{/if}
              {#if a.message}<p class="detail msg" data-status={a.status}>{a.message}</p>{/if}
              {#if a.status === 'running' && !a.queued}
                {#if pct === null}
                  <div class="bar indeterminate" role="progressbar" aria-label={a.label}></div>
                {:else}
                  <div
                    class="bar"
                    role="progressbar"
                    aria-label={a.label}
                    aria-valuemin="0"
                    aria-valuemax={a.total}
                    aria-valuenow={a.done}
                  >
                    <span style="width: {pct}%"></span>
                  </div>
                {/if}
              {/if}
            </li>
          {/each}
          {#each resumeSessions as s (s.session_id)}
            <li class="resume-li" data-stalled={s.status === 'stalled' || undefined}>
              <div class="row">
                <span class="label resume-label">{s.label}</span>
              </div>
              <p class="detail">
                {s.proposals_streamed_pairs}/{s.files_total_pairs} streamed · {relTime(s.updated_at)}
                {#if s.status === 'stalled'} · stalled{/if}
              </p>
              <div class="resume-actions">
                <button
                  class="ghost-btn"
                  type="button"
                  aria-disabled={resumingId !== null || s.status === 'stalled'
                    ? 'true'
                    : undefined}
                  aria-busy={resumingId === s.session_id || undefined}
                  onclick={() => handleResume(s)}
                >{resumingId === s.session_id ? 'resuming…' : 'resume'}</button>
                <button
                  class="ghost-btn ghost-discard"
                  type="button"
                  disabled={resumingId === s.session_id}
                  onclick={() => handleDiscard(s)}
                >discard</button>
              </div>
            </li>
          {/each}
        </ul>
      {/if}
    </div>
  {/if}
</div>

<style>
  .wrap {
    position: relative;
    flex: none;
  }
  .trigger {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 26px;
    padding: 0 8px;
    border: 0;
    border-radius: 6px;
    background: transparent;
    color: var(--text-faint);
    font: 500 11px/1 var(--mono);
    white-space: nowrap;
    cursor: pointer;
  }
  .trigger:hover {
    background: var(--raise);
  }
  .trigger:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .mark {
    position: relative;
    display: inline-grid;
    place-items: center;
    width: 15px;
    height: 15px;
  }
  .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--ok);
  }
  .trigger[data-state='offline'] .dot,
  .trigger[data-state='error'] .dot {
    background: var(--err);
  }
  .trigger[data-state='warning'] .dot {
    background: var(--warn);
  }
  /* The activity ring: the canonical Spinner construction (1.5px line-soft
     border, accent top edge) slowed to an ambient 1.4s — the interactive 0.7s
     tempo nags from peripheral vision when it runs for minutes. Replaces the
     dot's opacity pulse in the DESIGN.md motion carve-out (#133). */
  .ring {
    position: absolute;
    inset: 0;
    border-radius: 50%;
    border: 1.5px solid var(--line-soft);
    border-top-color: var(--accent);
    animation: ring-spin 1.4s linear infinite;
  }
  @keyframes ring-spin {
    to {
      transform: rotate(360deg);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    /* Static, not hidden: the ring's presence is the busy cue — a shape that
       reduced-motion users still get, where the pulse gave them nothing. */
    .ring {
      animation: none;
    }
  }
  /* Clickability affordance: a caret revealed at the moment of intent. The
     titlebar's grammar is invisible-at-rest controls, so nothing shows until
     hover/focus/open; the slot keeps its width so the pip never shifts. */
  .caret {
    display: inline-flex;
    margin-left: -2px;
    opacity: 0;
    transition: opacity 0.15s;
  }
  .trigger:hover .caret,
  .trigger:focus-visible .caret,
  .trigger[aria-expanded='true'] .caret {
    opacity: 1;
  }
  @media (prefers-reduced-motion: reduce) {
    .caret {
      transition: none;
    }
  }

  /* A true floating overlay, so the popover shadow applies (Overlay-Only Rule). */
  .panel {
    position: absolute;
    top: calc(100% + 4px);
    right: 0;
    z-index: 30;
    width: 260px;
    max-height: 320px;
    overflow-y: auto;
    padding: 6px;
    background: var(--ink-900);
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    box-shadow: var(--shadow-popover);
  }
  .empty {
    margin: 6px;
    font: 500 11px/1 var(--mono);
    color: var(--text-faint);
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  li {
    padding: 6px 6px 8px;
    border-radius: 6px;
  }
  li + li {
    border-top: 1px solid var(--line);
  }
  .row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .label {
    font: 500 12px/1 var(--mono);
    color: var(--text);
  }
  .detail {
    margin: 4px 0 0;
    font: 500 11px/1.3 var(--mono);
    color: var(--text-faint);
  }
  .msg[data-status='error'] {
    color: var(--err);
  }
  .msg[data-status='warning'] {
    color: var(--warn);
  }
  .x {
    flex: none;
    width: 20px;
    height: 20px;
    border: 0;
    border-radius: 6px; /* control-sm */
    background: transparent;
    color: var(--text-mute);
    cursor: pointer;
  }
  .x:hover {
    background: var(--err-bg);
    color: var(--err);
  }
  .bar {
    position: relative;
    height: 3px;
    margin-top: 6px;
    border-radius: 4px; /* badge; pill on a 3px bar */
    background: var(--raise);
    overflow: hidden;
  }
  .bar span {
    display: block;
    height: 100%;
    background: var(--accent);
  }
  .bar.indeterminate::after {
    content: '';
    position: absolute;
    inset: 0 auto 0 0;
    width: 40%;
    background: var(--accent);
    animation: slide 1.2s ease-in-out infinite;
  }
  @keyframes slide {
    from {
      transform: translateX(-100%);
    }
    to {
      transform: translateX(250%);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .bar.indeterminate::after {
      animation: none;
      width: 100%;
      opacity: 0.35;
    }
  }

  /* Transient announce toast — a floating overlay, so the popover shadow is
     licensed by the Overlay-Only Rule. Toasts rung (50) of the z-ladder: above
     the activity panel (30). Tokens only; motion is opacity via transition:fade. */
  .toast {
    position: absolute;
    top: calc(100% + 4px);
    right: 0;
    z-index: 50;
    min-width: 200px;
    max-width: 280px;
    padding: 6px 8px;
    background: var(--ink-900);
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    box-shadow: var(--shadow-popover);
  }
  .toast-row {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
  }
  .toast-label {
    font: 500 12px/1 var(--mono);
    color: var(--text);
    white-space: nowrap;
  }
  .toast[data-status='running'] .toast-label {
    color: var(--accent);
  }
  .toast[data-status='success'] .toast-label {
    color: var(--ok);
  }
  .toast[data-status='warning'] .toast-label {
    color: var(--warn);
  }
  .toast[data-status='error'] .toast-label {
    color: var(--err);
  }
  .toast-detail {
    font: 500 11px/1.3 var(--mono);
    color: var(--text-faint);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .toast-bar {
    position: relative;
    height: 3px;
    margin-top: 6px;
    border-radius: 4px; /* badge; pill on a 3px bar */
    background: var(--raise);
    overflow: hidden;
  }
  .toast-bar span {
    display: block;
    height: 100%;
    background: var(--accent);
  }

  /* Resume session rows (§9.3) — discreet activity-panel idiom, ghost affordances. */
  .resume-li {
    opacity: 0.85;
  }
  .resume-li[data-stalled] {
    opacity: 0.5;
  }
  .resume-label {
    font: 500 11.5px/1 var(--mono);
    color: var(--text-dim);
  }
  .resume-actions {
    display: flex;
    gap: 6px;
    margin-top: 5px;
  }
  .ghost-btn {
    height: 20px;
    min-width: 84px;
    padding: 0 7px;
    border: 1px solid var(--line-soft);
    border-radius: 6px; /* control-sm */
    background: transparent;
    color: var(--text-faint);
    font: 500 11px/1 var(--mono);
    white-space: nowrap;
    cursor: pointer;
  }
  .ghost-btn:hover:not(:disabled):not([aria-disabled='true']) {
    border-color: var(--accent-deep);
    color: var(--accent);
  }
  .ghost-btn:disabled,
  .ghost-btn[aria-disabled='true'] {
    opacity: 0.4;
    cursor: default;
  }
  .ghost-discard:hover:not(:disabled) {
    border-color: var(--line-soft);
    color: var(--err);
  }
</style>
