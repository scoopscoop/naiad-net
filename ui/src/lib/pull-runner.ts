/** Shared tag-pull runner: every pull entry point (grid bulk, Inspector,
 *  DetailView) goes through here so a pull always drives ONE announcing
 *  activity job. On success or advisory (sha256 skips, floor clamp) the toast
 *  runs as before; on failure, the toast is suppressed and a blocking modal
 *  notice is raised instead (#228) — see pull-failure.svelte.ts. */

import { activity } from './activity.svelte';
import { pullFailure } from './pull-failure.svelte';
import type { PullPartial } from './pull-failure.svelte';
import { pullFileTagsStream } from './api';
import type { PullRepoOutcome, PullResumeToken, PullStage } from './types';

export interface PullRunOptions {
  /** Files to pull tags for. */
  hashes: string[];
  /** A short result line ('pulled 3 files, 8 mappings' / 'no new tags'). */
  onResult?: (line: string) => void;
  /** Fires once the pull settles; `ok` is false only on a fatal failure. */
  onSettled?: (ok: boolean) => void;
  /** Resume tokens from a prior failed pull (#270/#274). When present the daemon
   *  skips already-applied buckets; absent = fresh pull. Omit key entirely when
   *  undefined so old daemons never see an unexpected field. */
  resume?: PullResumeToken[];
}

/** Files the daemon never asked any repo about, for want of a SHA-256 interop
 *  hash. Every SHA-256 repo reports the *same* un-resolvable files, so the
 *  maximum is the count of distinct affected files; summing would multiply one
 *  problem by the number of repos. */
function maxMissingSha256(results: PullRepoOutcome[]): number {
  // Coalesce missing_sha256 with ?? 0: the field is optional on the wire
  // (older daemon builds omit it), and Math.max(0, undefined) is NaN.
  return results.reduce((most, r) => Math.max(most, r.missing_sha256 ?? 0), 0);
}

/** Format the terminal result line from a summary. Skipped files are named
 *  explicitly: without that, "no new tags" is indistinguishable from "we never
 *  asked upstream about this file" (#144). */
function resultLine(matchedFiles: number, mappings: number, missingSha256: number): string {
  const files = `${matchedFiles} file${matchedFiles === 1 ? '' : 's'}`;
  const maps = `${mappings} mapping${mappings === 1 ? '' : 's'}`;
  const head = mappings <= 0 ? 'no new tags' : `pulled ${files}, ${maps}`;
  if (missingSha256 <= 0) return head;
  const skipped = `${missingSha256} file${missingSha256 === 1 ? '' : 's'}`;
  // "couldn't be matched to a file" covers all three root causes (NULL,
  // unparseable stored value, hash not in library). "rescan to fix" was only
  // true for the NULL case; a corrupt or absent sha256 is never repaired by a
  // library rescan.
  return `${head} · ${skipped} skipped (couldn't be matched to a file)`;
}

/** Decimal (1000-based) byte formatting for the live pull label. Pinned here so
 *  the runner test can assert exact strings ("842 KB", "1.2 MB"). */
function humanBytes(n: number): string {
  if (n < 1000) return `${n} B`;
  const units = ['KB', 'MB', 'GB', 'TB'];
  let v = n / 1000;
  let i = 0;
  while (v >= 1000 && i < units.length - 1) {
    v /= 1000;
    i++;
  }
  return `${v < 10 ? v.toFixed(1) : Math.round(v)} ${units[i]}`;
}

/** Start one streamed pull. Returns a function that aborts it. */
export function runPullTags(opts: PullRunOptions): () => void {
  const job = activity.begin({ label: 'Pull tags', kind: 'pull-tags', announce: true });
  // Fatal retry: re-run with the same opts (no tokens — fatal fires before
  // the summary, so we have no checkpoint). Used for kind:'fatal' only.
  const retryFresh = () => { runPullTags(opts); };
  const SUB = 1000;
  let lastFrac = 0;
  // §7.2: retain the last stage-derived label so a failure in onSummary does
  // not clobber the detail that was showing the last progress line.
  let lastStageLine: string | null = null;
  const close = pullFileTagsStream(opts.hashes, {
    onConnecting: (c) => {
      lastFrac = 0; // new repo slice
      job.progress({
        detail: `pulling ${c.repo} (${c.index}/${c.total})`,
        done: (c.index - 1) * SUB,
        total: c.total * SUB,
      });
    },
    onStage: (s) => {
      // Two weighted sub-segments (#270): fetch = [0, FETCH_FRAC), apply =
      // [FETCH_FRAC, 1). `merging` holds the bar at FETCH_FRAC (fetch is done;
      // apply hasn't started). `done` always fills to 1. FETCH_FRAC = 0.4
      // because apply typically dominates wall-time.
      const FETCH_FRAC = 0.4;
      if (s.phase === 'applying') {
        // Apply segment: [FETCH_FRAC, 1). Prefer the bar-only work_done/
        // work_total fraction (#284): it is monotonic across the leg
        // boundary and lands on work_total at the final tick, instead of
        // pinning at the distinct-file union early on a dual-domain pull
        // (the label keeps using chunk/chunk_total — see the detail branch
        // below — so the label stays byte-identical). Like chunk, it can
        // rewind at an interning->writing sub-pass boundary within a leg
        // (pre-existing #270 behaviour, unchanged by #284).
        // Fall back to chunk/chunk_total when an old daemon omits the new
        // fields (work_total defaults to 0/undefined) — this fallback path
        // is what the existing #270 weighted-bar tests exercise.
        const wt = s.work_total ?? 0;
        if (wt > 0) lastFrac = FETCH_FRAC + (1 - FETCH_FRAC) * ((s.work_done ?? 0) / wt);
        else if (s.chunk_total > 0)
          lastFrac = FETCH_FRAC + (1 - FETCH_FRAC) * (s.chunk / s.chunk_total);
      } else if (s.phase !== 'done') {
        // Fetch / retry / request / merging segment: [0, FETCH_FRAC).
        // `merging` comes with chunk_total == 0 so lastFrac holds at FETCH_FRAC.
        // A dual-domain leg reset rewinds lastFrac within the fetch segment
        // (accepted: §4.6) but the byte figure is monotonic.
        if (s.chunk_total > 0) lastFrac = FETCH_FRAC * (s.chunk / s.chunk_total);
      }
      const frac = s.phase === 'done' ? 1 : lastFrac;

      let detail: string;
      if (s.phase === 'applying' && s.chunk_total > 0) {
        // `tags` carries the running mapping count during apply (#270). Use
        // locale formatting for readability; omit "applying" label on
        // chunk_total == 0 to avoid division-by-zero noise (fallback below).
        detail = `applying tags — ${s.chunk.toLocaleString('en-US')}/${s.chunk_total.toLocaleString('en-US')} files · ${(s.tags ?? 0).toLocaleString('en-US')} mappings`;
      } else {
        // Fetch / retry / merging / done: keep the existing "pulling R · bytes"
        // label. `hashes` is additive (#174): omit when zero to avoid "· 0 files" noise.
        const filesLabel = (s.hashes ?? 0) > 0
          ? ` · ${s.hashes!.toLocaleString('en-US')} files`
          : '';
        detail = `pulling ${s.repo} (${s.index}/${s.total}) · ${humanBytes(s.bytes)}${filesLabel}`;
      }
      // §7.2: keep the most recent stage line for failure-notice preservation.
      lastStageLine = detail;
      job.progress({
        detail,
        done: (s.index - 1) * SUB + Math.round(frac * SUB),
        total: s.total * SUB,
      });
    },
    onProgress: (p) => {
      // Fires once a repo has finished; snap the slice full and report totals.
      job.progress({
        detail: `pulled ${p.mappings} mappings (${p.repos_done}/${p.repos_total} repos)`,
        done: p.repos_done * SUB,
        total: p.repos_total * SUB,
      });
    },
    onSummary: (s) => {
      const missing = maxMissingSha256(s.results);
      const line = resultLine(s.matched_files, s.mappings, missing);
      const failed = s.results.filter((r) => r.error);
      // Track whether a failure/missing warn already settled the job so the
      // §179 notice loop does not clobber it — job.warn() REPLACES the message.
      let warnSettled = false;
      if (failed.length > 0) {
        const names = failed.map((r) => r.repo).join(', ');
        // §7.2 (#274): preserve the last stage line in `detail` so the panel
        // row keeps "applying tags — N/M files" rather than showing the raw error
        // (which goes to the modal instead). Fall back to `line` when no stage
        // frame was ever received (e.g. old daemon or instant failure).
        job.warn(`${names} didn't finish pulling. See the pull details.`, { detail: lastStageLine ?? line, announce: false });
        warnSettled = true;
        // Single-repo failure: the modal body already names the repo in its
        // header, so the error block only shows the bare daemon string.
        // Multi-repo: prefix each error with its repo name for legibility.
        const failureMessage =
          failed.length === 1
            ? (failed[0].error ?? 'unknown error')
            : failed.map((r) => `${r.repo}: ${r.error ?? 'unknown error'}`).join('\n');

        // §7.4 (#270/#274): build resume tokens from failed outcomes. Only
        // include repos whose outcome carries a token (new-daemon path);
        // repos without a token retry from zero (old-daemon compat, stale token).
        const resumeTokens = failed
          .filter((f) => f.resume != null)
          .map((f) => f.resume as PullResumeToken);
        const retryWithToken = () => runPullTags({ ...opts, resume: resumeTokens.length ? resumeTokens : undefined });

        // §7.3 (#274): build partial-apply payload from failed outcome fields.
        // Only set `partial` when the daemon actually supplied the new fields
        // (windows_total > 0 or applied_mappings > 0) so old daemons show
        // today's copy without a confusing "applied 0 mappings" message.
        const firstFailed = failed[0];
        const hasPartialData = (firstFailed.windows_total ?? 0) > 0 || (firstFailed.applied_mappings ?? 0) > 0;
        let partial: PullPartial | undefined;
        if (hasPartialData) {
          // Aggregate across all failed repos for multi-repo case.
          const totalAppliedFiles = failed.reduce((sum, f) => sum + (f.applied_files ?? 0), 0);
          const totalAppliedMappings = failed.reduce((sum, f) => sum + (f.applied_mappings ?? 0), 0);
          const totalWindowsDone = failed.reduce((sum, f) => sum + (f.windows_done ?? 0), 0);
          const totalWindowsTotal = failed.reduce((sum, f) => sum + (f.windows_total ?? 0), 0);
          partial = {
            appliedFiles: totalAppliedFiles,
            appliedMappings: totalAppliedMappings,
            windowsDone: totalWindowsDone,
            windowsTotal: totalWindowsTotal,
            resumable: resumeTokens.length > 0,
          };
        }

        pullFailure.raise({ kind: 'repo', repos: failed.map((r) => r.repo), message: failureMessage, partial }, retryWithToken);
      } else if (missing > 0) {
        // Not an error — everything that could be pulled was pulled — but a
        // plain success would let the skipped files pass for "upstream has no
        // tags". Settle as a warning so the real cause is visible in the
        // activity panel. The warning does not promise a rescan will help:
        // there are three root causes and only one of them is rescan-fixable.
        job.warn(`${missing} file${missing === 1 ? '' : 's'} skipped (couldn't be matched to a file)`, { detail: line });
        warnSettled = true;
      } else {
        job.succeed({ detail: line });
      }
      // §7.3 / #179 (#300): surface any floor advisory as a non-fatal toast,
      // but only when no failure/missing warn already settled the job. The
      // warn-once dedup happens server-side, so a notice appears at most once
      // per repo+domain per session. The pull succeeded; this is advisory only.
      if (!warnSettled) {
        for (const r of s.results) {
          if (r.notice) {
            job.warn(r.notice, { detail: line });
            break; // server-side dedup guarantees at most one notice per session
          }
        }
      }
      // #228: on a per-repo failure the modal already names the cause; calling
      // onResult would flash "no new tags" in Inspector/DetailView beside a modal
      // that says the pull failed. Keep onSettled — partial results were applied.
      if (failed.length === 0) opts.onResult?.(line);
      opts.onSettled?.(true); // partial (warn) still applied its mappings
    },
    onError: (message) => {
      // #228: fatal stream failure is announced as a modal notice; `announce: false`
      // suppresses the transient toast while the panel row retains the error as history.
      // Fatal fires before the summary arrives, so no resume token is available —
      // the retry is from-zero (retryFresh). §7.3: no partial payload on fatal
      // (the summary never arrived; §7.3 note: retry is idempotent).
      job.fail(message, { announce: false });
      pullFailure.raise({ kind: 'fatal', message }, retryFresh);
      opts.onSettled?.(false);
    },
  // Forward resume tokens when present, omit the arg entirely when absent so
  // callers that spy on the call see the same 2-arg shape as today.
  }, ...(opts.resume?.length ? ([opts.resume] as [PullResumeToken[]]) : []));
  // The stream's close sets `settled = true` before aborting, so the stream's
  // error path early-returns and onError (→ job.fail) never fires. An aborted
  // job would therefore remain 'running' forever. Dismiss instead — an
  // intentional abort is not an error from the user's perspective.
  return () => {
    close();
    if (activity.byId(job.id)?.status === 'running') {
      activity.dismiss(job.id);
    }
  };
}
