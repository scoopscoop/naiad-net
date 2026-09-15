import { addTagBatch } from './api';
import { activity } from './activity.svelte';
import { tagData } from './tag-data.svelte';

/** Session-owned state survives tab switches; requests use a fixed file set. */
export function createManualTags(hashes: string[], canStart: () => boolean) {
  const targets = [...new Set(hashes)];
  let tag = $state('');
  let busy = $state(false);
  let done = $state(0);
  let message = $state('');
  let error = $state('');
  let detail = $state('');

  return {
    get tag() { return tag; },
    set tag(value: string) { tag = value; },
    get busy() { return busy; },
    get done() { return done; },
    get total() { return targets.length; },
    get message() { return message; },
    get error() { return error; },
    get detail() { return detail; },
    async add(): Promise<void> {
      const submitted = tag;
      const value = submitted.trim();
      if (busy || !canStart() || !value || targets.length === 0) return;
      busy = true;
      done = 0;
      message = '';
      error = '';
      detail = '';
      let added = 0;
      let normalized = value;
      const job = activity.begin({ label: 'Add manual tag', kind: 'manual-tags', announce: true });
      job.progress({ done: 0, total: targets.length, detail: `Adding tag · 0/${targets.length} files` });
      try {
        // Matches the daemon's bounded transaction limit. Yield the writer
        // between requests so a large selection doesn't block browsing.
        for (let start = 0; start < targets.length; start += 256) {
          const batch = targets.slice(start, start + 256);
          const result = await addTagBatch(batch, value);
          done += batch.length;
          added += result.added;
          normalized = result.tag;
          job.progress({ done, total: targets.length, detail: `Adding ${normalized} · ${done}/${targets.length} files` });
        }
        const existing = targets.length - added;
        message = `Added ${normalized} to ${added} file${added === 1 ? '' : 's'}` +
          (existing > 0 ? ` · ${existing} already tagged` : '');
        job.succeed({ detail: message });
        if (tag === submitted) tag = '';
      } catch (e) {
        error = `Couldn't finish adding the tag · ${done}/${targets.length} files confirmed. You can retry safely.`;
        detail = e instanceof Error ? e.message : String(e);
        job.fail(error);
      } finally {
        // A lost response may still have committed. Refetch even on failure
        // so both confirmed and uncertain writes become visible.
        tagData.invalidate();
        busy = false;
      }
    },
  };
}

export type ManualTags = ReturnType<typeof createManualTags>;
