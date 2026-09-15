<script lang="ts">
  import { onMount, tick } from 'svelte';
  import type { BackupSummary, ImportProgress, RelationsImportSummary, RelationsProgress, RepoDto, ScanSummary, SourceImportSummary } from '../lib/types';
  import { view, LEVEL_MIN, LEVEL_MAX } from '../lib/settings.svelte';
  import { addRepo, backup, displayConfig, hydrusConfig, hydrusConfigure, hydrusRelationsStream, listRepos, purgeThumbs, reattachRepo, removeRepo, setRepoQueryBits, setThumbSize, sourceImportStream, type ThumbPurgeResult } from '../lib/api';
  import { crowdForBits, crowdStops, effectiveBits, pullBlockedByFloor, bytesPerLookup, formatBytes,
           CROWD_FLOOR, SERVER_FLOOR_BITS, MAX_BITS } from '../lib/crowd';
  import { activity } from '../lib/activity.svelte';
  import { tagData } from '../lib/tag-data.svelte';
  import FoldersSection from './FoldersSection.svelte';
  import TagCategoriesSection from './TagCategoriesSection.svelte';
  import Icon from './Icon.svelte';
  import PluginList from './PluginList.svelte';
  import PushDialog from './PushDialog.svelte';
  import { trapFocus, focusOnMount } from '../lib/focus-trap';
  import { modals, modalLayer } from '../lib/modal-stack.svelte';

  interface Props {
    onimported: (summary: ScanSummary) => void;
    onremoved: () => void;
    onrescope: () => void;
    /** The set of attached repos changed (#298). App keeps its own copy for
     *  the push menus and dialog; without this it only ever fetched at
     *  startup, so a repo subscribed or detached mid-session was invisible —
     *  or lingered as a target — until the next launch. */
    onreposchanged: () => void;
  }
  let { onimported, onremoved, onrescope, onreposchanged }: Props = $props();

  // Only the Tauri webview exposes the IPC bridge; in a plain browser the
  // native dialog is unavailable, so the picker button stays hidden.
  const isTauri = typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

  type Tab = 'display' | 'tags' | 'library' | 'pull' | 'plugins';

  let open = $state(false);
  let tab = $state<Tab>('display');
  // Bumped on every autosave; the {#key} below remounts the indicator so its
  // flash animation restarts.
  let savedTick = $state(0);

  // DOM refs for focus management.
  let triggerEl = $state<HTMLElement | null>(null);
  let modalEl = $state<HTMLElement | null>(null);

  // Plugins tab state
  let hydrusDir = $state('');
  let hydrusServices = $state('');
  let importBusy = $state(false);
  let importResult = $state<SourceImportSummary | null>(null);
  let importProgress = $state<ImportProgress | null>(null);
  let importError = $state<string | null>(null);
  let configError = $state<string | null>(null);
  let hydrusSaving = $state(false);
  let relationsResult = $state<RelationsImportSummary | null>(null);
  let relationsProgress = $state<RelationsProgress | null>(null);

  // Library tab — backup state
  let backupBusy = $state(false);
  let backupResult = $state<BackupSummary | null>(null);
  let backupError = $state<string | null>(null);

  // Display tab — thumbnail generation size (daemon-side, #277). The preset the
  // daemon is currently generating at; fetched on mount, not localStorage'd.
  const THUMB_SIZE_PRESETS = [240, 360, 480, 720] as const;
  let thumbGenSize = $state(360);
  let thumbSizeError = $state<string | null>(null);
  let purgeBusy = $state(false);
  let thumbSizeBusy = $state(false);
  let purgeResult = $state<ThumbPurgeResult | null>(null);
  let purgeError = $state<string | null>(null);

  onMount(async () => {
    try {
      const cfg = await hydrusConfig();
      hydrusDir = cfg.dir ?? '';
      hydrusServices = cfg.tag_services.join(', ');
    } catch {
      // Non-fatal: leave the fields empty if the read fails (e.g. no daemon).
    }
    try {
      const dcfg = await displayConfig();
      thumbGenSize = dcfg.thumb_size;
    } catch {
      // Non-fatal: keep the 360 default display value if the read fails.
    }
  });

  function markSaved() {
    savedTick += 1;
  }

  async function openPanel() {
    tab = 'display'; // always land on Display
    open = true;
    await tick();
    modalEl?.focus();
  }

  function close() {
    // Restore focus to the trigger before collapsing the modal so screen
    // readers announce the return to the triggering context.
    triggerEl?.focus();
    open = false;
  }

  function onThumb(e: Event) {
    view.zoomLevel = Number((e.currentTarget as HTMLInputElement).value); // store clamps + persists
    markSaved();
  }

  function onLocalOnly(e: Event) {
    view.localOnly = (e.currentTarget as HTMLInputElement).checked;
    markSaved();
    onrescope(); // re-run the current search so the grid reflects the new scope
  }

  function onCompletionMatch(e: Event) {
    const val = (e.currentTarget as HTMLSelectElement).value;
    view.completionMatch = val === 'substring' ? 'substring' : 'prefix';
    markSaved();
  }

  function onAliasSource(e: Event) {
    view.showAliasSource = (e.currentTarget as HTMLInputElement).checked;
    markSaved();
  }

  function onThumbFit(e: Event) {
    const val = (e.currentTarget as HTMLSelectElement).value;
    view.thumbFit = val === 'fill' ? 'fill' : 'frame';
    markSaved();
  }

  // Thumbnail generation size is daemon-side: POST it, apply the returned value.
  // On failure, re-read the daemon so the select never lies about what the
  // daemon is actually generating at.
  async function onThumbGenSize(e: Event) {
    const size = Number((e.currentTarget as HTMLSelectElement).value);
    thumbSizeError = null;
    thumbSizeBusy = true;
    try {
      const cfg = await setThumbSize(size);
      thumbGenSize = cfg.thumb_size;
      markSaved();
    } catch (err) {
      console.warn('setThumbSize failed', err);
      thumbSizeError = "Couldn't change the thumbnail size.";
      try {
        thumbGenSize = (await displayConfig()).thumb_size;
      } catch {
        // Leave the last-known value if the re-read also fails.
      }
    } finally {
      thumbSizeBusy = false;
    }
  }

  // Purge deletes stale-size cache rows and incremental-vacuums; it can take a beat on a big
  // thumbs.db, so flag busy so the button never looks idle mid-delete
  // (CLAUDE.md "Progress & logging for long / bulk work"). Reclaimed rows lazily
  // regenerate at the current size on next view.
  async function runPurge() {
    purgeBusy = true;
    purgeResult = null;
    purgeError = null;
    const job = activity.begin({ label: 'Purge thumbnails', kind: 'backup' });
    try {
      const result = await purgeThumbs();
      purgeResult = result;
      job.succeed({
        detail: `${result.rows.toLocaleString()} rows · ${(result.bytes / 1_048_576).toFixed(1)} MB`,
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      purgeError = "Couldn't purge old thumbnails. Try again in a moment.";
      job.fail(msg);
    } finally {
      purgeBusy = false;
    }
  }

  function parsedServices(): number[] {
    return hydrusServices
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean)
      .map(Number)
      .filter((n) => Number.isFinite(n));
  }

  async function saveHydrusConfig() {
    configError = null;
    hydrusSaving = true;
    try {
      await hydrusConfigure(hydrusDir, parsedServices());
      markSaved();
    } catch (e) {
      console.warn('hydrusConfigure failed', e);
      configError = "Couldn't save the Hydrus settings. Check the folder path, then try again.";
    } finally {
      hydrusSaving = false;
    }
  }

  async function chooseHydrusDir() {
    configError = null;
    try {
      const { open: openDialog } = await import('@tauri-apps/plugin-dialog');
      const dir = await openDialog({ directory: true });
      if (typeof dir === 'string') hydrusDir = dir;
    } catch (e) {
      // A denied capability or missing bridge rejects here; surface it (the text
      // field still works as a fallback).
      console.warn('Hydrus DB picker failed', e);
      configError = "Couldn't open the folder picker. Type the path instead.";
    }
  }

  // Human-readable text for one progress tick, both for the activity job
  // detail line and the in-panel status paragraph. The library import has a
  // file count to show; the full import doesn't (it streams by phase, not by
  // file), so each phase gets its own line — the point is that *something*
  // visibly moves instead of one static spinner.
  function importPhaseDetail(p: ImportProgress): string {
    switch (p.phase) {
      case 'library':
        return `${p.files.toLocaleString('en-US')}/${p.total.toLocaleString('en-US')} files · ${p.mappings.toLocaleString('en-US')} tags`;
      case 'backfill':
        return 'Backfilling file hashes…';
      case 'mappings':
        return `${p.mappings.toLocaleString('en-US')} tags staged so far…`;
      case 'resolve':
        return `Resolving ${p.mappings.toLocaleString('en-US')} staged tags…`;
      default:
        return `${p.mappings.toLocaleString('en-US')} tags`;
    }
  }

  // Both the library and full import stream now: tags land — and report —
  // incrementally either way (visibility fix: the full import used to be one
  // blocking request with no progress at all). Both also report into the
  // activity store (the seam for the future central indicator, #34).
  async function runImport(libraryOnly: boolean) {
    importBusy = true;
    importResult = null;
    importProgress = null;
    importError = null;
    const job = activity.begin({ label: 'Hydrus import', kind: 'import' });
    sourceImportStream(
      'hydrus',
      {
        onProgress: (p) => {
          importProgress = p;
          job.progress({
            detail: importPhaseDetail(p),
            done: libraryOnly ? p.files : undefined,
            total: libraryOnly ? p.total : undefined,
          });
        },
        onSummary: (s) => {
          importResult = s;
          importProgress = null;
          importBusy = false;
          job.succeed({ detail: `${s.mappings_resolved} resolved` });
          onrescope(); // re-run the current search so newly-tagged files reflect it
        },
        onError: (m) => {
          importError = "Couldn't import from Hydrus. Try again.";
          importProgress = null;
          importBusy = false;
          job.fail(m);
        },
      },
      libraryOnly,
    );
  }

  async function runBackup() {
    backupBusy = true;
    backupResult = null;
    backupError = null;
    const job = activity.begin({ label: 'DB backup', kind: 'backup' });
    try {
      const result = await backup();
      backupResult = result;
      job.succeed({ detail: `${(result.bytes / 1_048_576).toFixed(1)} MB` });
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      backupError = "Couldn't back up the database. Try again.";
      job.fail(msg);
    } finally {
      backupBusy = false;
    }
  }

  // Pull tab — repos state
  let repos = $state<RepoDto[]>([]);
  let newRepoUrl = $state('');
  let repoError = $state<string | null>(null);
  // The daemon's own reason (handshake refusal, bad scheme, already subscribed):
  // kept under a Details label, same pattern as PullFailureModal (#228 decision 4).
  let repoErrorDetail = $state<string | null>(null);
  let repoBusy = $state(false);
  let confirmRemove = $state<string | null>(null);
  /** Repo the user asked to push the whole library to (#295); non-null shows
   *  the push dialog. The dialog carries the service picker and the preview
   *  counts, so this row needs no confirmation of its own. */
  let pushAllTo = $state<string | null>(null);
  let purgeOnRemove = $state(false);
  let reposLoading = $state(false);
  /** Repos whose privacy width is being written. Per-repo so one save never
   *  freezes another repo's control; `Record`, not `Set` — plain Sets are not
   *  deeply reactive under runes (Inspector.svelte:70 uses the same shape). */
  let savingBits = $state<Record<string, boolean>>({});

  /** The attached repo names as of the last time this component reported them,
   *  so a refresh that changed nothing does not make App re-fetch. NUL-joined
   *  because a repo name cannot contain one. */
  let reportedAttached = '';

  async function refreshRepos() {
    reposLoading = true;
    try {
      repos = await listRepos();
      // Signalled from here rather than from each mutation, so add, remove,
      // purge-remove and re-attach are all covered and a future fifth route
      // cannot forget to (#298). Detached rows are excluded because App's
      // push menus exclude them: detaching or re-attaching changes the
      // attached set without changing the row count.
      const attached = repos
        .filter((r) => !r.detached)
        .map((r) => r.name)
        .sort()
        // NUL separator: a repo name cannot contain one, so the join is
        // unambiguous. Written via fromCharCode to keep a control character
        // out of the source file itself.
        .join(String.fromCharCode(0));
      if (attached !== reportedAttached) {
        reportedAttached = attached;
        onreposchanged();
      }
    } catch (e) {
      console.warn('listRepos failed', e);
      repoError = "Couldn't load your repos. Try again in a moment.";
      repoErrorDetail = null;
    } finally {
      reposLoading = false;
    }
  }

  async function doAddRepo() {
    const url = newRepoUrl.trim();
    if (!url) {
      repoError = 'Enter a repo URL first.';
      repoErrorDetail = null;
      return;
    }
    repoBusy = true;
    repoError = null;
    repoErrorDetail = null;
    try {
      await addRepo(url);
      newRepoUrl = '';
      markSaved();
      await refreshRepos();
    } catch (e) {
      console.warn('addRepo failed', e);
      repoError = "Couldn't add that repo. Check the URL and try again.";
      repoErrorDetail = e instanceof Error ? e.message : String(e);
    } finally {
      repoBusy = false;
    }
  }

  async function doRemoveRepo(name: string) {
    // A remove with "also delete its pulled tags" checked can purge hundreds
    // of thousands of rows and take seconds; flag busy so the confirm button
    // reads "purging…"/"removing…" and never looks idle mid-delete — same
    // shape as doPurgeDetached (CLAUDE.md "Progress & logging for long / bulk
    // work").
    repoBusy = true;
    repoError = null;
    repoErrorDetail = null;
    try {
      await removeRepo(name, purgeOnRemove);
      confirmRemove = null;
      markSaved();
      await refreshRepos();
      // #314: a purge deletes this repo's mappings library-wide, so every view
      // reading tags is now stale — a gallery filtered on a purged tag keeps
      // showing its old tiles and count until something re-runs it. Only after
      // the await, and only when tags were actually deleted: detaching keeps
      // every mapping (the service row survives with a NULL url), so nothing a
      // tag view shows can have changed.
      if (purgeOnRemove) {
        tagData.invalidate();
        onrescope();
      }
    } catch (e) {
      console.warn('removeRepo failed', e);
      repoError = "Couldn't remove that repo. Try again.";
    } finally {
      repoBusy = false;
    }
  }

  // Detached services (#240): unsubscribed rows whose kept tags still show in
  // every read. Purge is the only removal that means anything for them; the
  // confirm state is separate from confirmRemove so the copy can be explicit
  // about deleting kept tags.
  let confirmPurge = $state<string | null>(null);
  let reattachFor = $state<string | null>(null);
  let reattachUrl = $state('');

  async function doPurgeDetached(name: string) {
    // Purging a large repo deletes hundreds of thousands of rows and can take
    // seconds; flag busy so the confirm button reads "purging…" and never
    // looks idle mid-delete (CLAUDE.md "Progress & logging for long / bulk work").
    repoBusy = true;
    repoError = null;
    repoErrorDetail = null;
    try {
      await removeRepo(name, true);
      confirmPurge = null;
      markSaved();
      await refreshRepos();
      // #314: same staleness as doRemoveRepo's purge branch — this path is
      // always a purge, so the refresh is unconditional.
      tagData.invalidate();
      onrescope();
    } catch (e) {
      console.warn('purge detached repo failed', e);
      repoError = "Couldn't purge that repo. Try again.";
    } finally {
      repoBusy = false;
    }
  }

  async function doReattach(name: string) {
    const url = reattachUrl.trim();
    if (!url) {
      repoError = 'Enter a URL to re-attach to.';
      repoErrorDetail = null;
      return;
    }
    repoBusy = true;
    repoError = null;
    repoErrorDetail = null;
    try {
      await reattachRepo(name, url);
      reattachFor = null;
      reattachUrl = '';
      markSaved();
      await refreshRepos();
    } catch (e) {
      console.warn('reattachRepo failed', e);
      repoError = "Couldn't re-attach that repo. Check the URL and try again.";
      repoErrorDetail = e instanceof Error ? e.message : String(e);
    } finally {
      repoBusy = false;
    }
  }

  $effect(() => {
    if (tab === 'pull') void refreshRepos();
  });

  let nakedByRepo = $state<Record<string, boolean>>({});

  // The app's default per-repo privacy ceiling (mirrors the daemon's global
  // default). When a repo does not report its size (count == null) we cannot
  // compute a crowd, so this same value is the safe cap for the bits-only
  // fallback control — anything above it counts as a "naked" width.
  const DEFAULT_CEILING = 24;
  const FALLBACK_CAP = DEFAULT_CEILING;
  function currentBits(repo: RepoDto): number { return repo.max_query_bits ?? DEFAULT_CEILING; }
  function nakedFor(repo: RepoDto): boolean {
    if (repo.name in nakedByRepo) return nakedByRepo[repo.name];
    if (repo.count != null) {
      return crowdForBits(repo.count, effectiveBits(repo.advertised_bits, currentBits(repo))) < CROWD_FLOOR;
    }
    return currentBits(repo) > FALLBACK_CAP;
  }
  async function saveBits(repo: RepoDto, bits: number) {
    // The width control uses aria-disabled (not disabled) so it keeps
    // keyboard focus through the save — see the range input below. Guard
    // here instead so a second change event while saving is a no-op rather
    // than a duplicate request.
    if (savingBits[repo.name]) return;
    savingBits[repo.name] = true;
    try {
      await setRepoQueryBits(repo.name, bits);
      await refreshRepos();
    } catch (e) {
      console.warn(`setRepoQueryBits failed for ${repo.name}`, e);
      repoError = `Couldn't change the privacy setting for ${repo.name}. Try again.`;
      repoErrorDetail = null;
    } finally {
      delete savingBits[repo.name];
    }
  }

  // Relations pull: same SSE + activity treatment as the library import, but
  // determinate — the Hydrus relation tables give the total up front.
  function runRelationsPull() {
    importBusy = true;
    relationsResult = null;
    relationsProgress = null;
    importError = null;
    const job = activity.begin({ label: 'Pull tag relations', kind: 'import' });
    hydrusRelationsStream({
      onProgress: (p) => {
        relationsProgress = p;
        job.progress({
          detail: `${p.edges_done}/${p.edges_total} edges · ${p.siblings} siblings, ${p.parents} parents`,
          done: p.edges_done,
          total: p.edges_total,
        });
      },
      onSummary: (s) => {
        relationsResult = s;
        relationsProgress = null;
        importBusy = false;
        job.succeed({ detail: `${s.siblings} siblings, ${s.parents} parents` });
        onrescope(); // aliases change how existing tags display/search
      },
      onError: (m) => {
        importError = 'Pulling tag relations stopped. Try again.';
        importBusy = false;
        job.fail(m);
      },
    });
  }
</script>

<!-- Escape is claimed on `window` rather than on the dialog element so it still
     closes the panel when focus has drifted outside it. `isTop` is what keeps
     that from over-reaching (#307): a nested confirmation owns Escape while it
     is up. App's global handler is also on `window`, so it cannot be stopped
     from here — it stands down on its own because `modals.blocked` is true for
     as long as this panel is open. -->
<svelte:window
  onkeydown={(e) => {
    if (!open || e.key !== 'Escape' || !modals.isTop('settings')) return;
    e.preventDefault();
    close();
  }}
/>

<button class="settings-trigger" aria-label="settings" bind:this={triggerEl} onclick={openPanel}>
  <Icon name="settings" size={16} />
</button>

{#if open}
  <!-- Inert dim layer: clicking out must not discard mid-edit settings state;
       closing is the × button or Escape only. -->
  <div class="backdrop"></div>
  <div class="modal" role="dialog" aria-modal="true" aria-label="settings" tabindex="-1" bind:this={modalEl} use:trapFocus use:modalLayer={'settings'}>
    <header>
      <h2>Settings</h2>
      <button class="close" aria-label="close settings" onclick={close}><Icon name="close" size={16} /></button>
    </header>

    <div class="body">
      <div class="tabs" role="tablist" aria-label="settings sections">
        <button
          role="tab"
          class:active={tab === 'display'}
          aria-selected={tab === 'display'}
          onclick={() => (tab = 'display')}>Display</button>
        <button
          role="tab"
          class:active={tab === 'tags'}
          aria-selected={tab === 'tags'}
          onclick={() => (tab = 'tags')}>Tags</button>
        <button
          role="tab"
          class:active={tab === 'library'}
          aria-selected={tab === 'library'}
          onclick={() => (tab = 'library')}>Library</button>
        <button
          role="tab"
          class:active={tab === 'pull'}
          aria-selected={tab === 'pull'}
          onclick={() => (tab = 'pull')}>Pull</button>
        <button
          role="tab"
          class:active={tab === 'plugins'}
          aria-selected={tab === 'plugins'}
          onclick={() => (tab = 'plugins')}>Plugins</button>
      </div>

      <div class="content" role="tabpanel">
        {#if tab === 'display'}
          <section>
            <h3>Thumbnails</h3>
            <label
              class="row"
              title={`Fewer per row means larger tiles; at 2–3 per row thumbnails upscale past the daemon's ${thumbGenSize}px source and go soft.`}>
              <span>thumbs per row</span>
              <input
                type="number"
                min={LEVEL_MIN}
                max={LEVEL_MAX}
                step="1"
                aria-label="thumbs per row"
                value={view.zoomLevel}
                onchange={onThumb} />
            </label>
            <div class="row">
              <span>thumbnail fit</span>
              <select aria-label="thumbnail fit" value={view.thumbFit} onchange={onThumbFit}>
                <option value="frame">frame</option>
                <option value="fill">fill</option>
              </select>
            </div>
            <label
              class="row"
              title="The pixel size the daemon renders and caches thumbnails at. Larger is sharper when zoomed in but uses more cache space. Applies to newly generated thumbnails.">
              <span>generation size</span>
              <select
                aria-label="thumbnail generation size"
                value={thumbGenSize}
                onchange={onThumbGenSize}
                disabled={thumbSizeBusy}
                aria-busy={thumbSizeBusy}>
                {#each THUMB_SIZE_PRESETS as size (size)}
                  <option value={size}>{size}px</option>
                {/each}
              </select>
            </label>
            {#if thumbSizeError}
              <p class="import-error">{thumbSizeError}</p>
            {/if}
            <div class="row">
              <span>drop cached thumbnails not at the current size, then reclaim the space</span>
              <button class="action-btn" onclick={runPurge} disabled={purgeBusy}>
                {purgeBusy ? 'Purging…' : 'Purge old thumbnails'}
              </button>
            </div>
            {#if purgeResult}
              <p class="import-result">
                purged {purgeResult.rows.toLocaleString()} thumbnail(s), reclaimed {(
                  purgeResult.bytes / 1_048_576
                ).toFixed(1)} MB
              </p>
            {/if}
            {#if purgeError}
              <p class="import-error">{purgeError}</p>
            {/if}
          </section>
          <section>
            <h3>Search</h3>
            <label class="row">
              <span>local tags only</span>
              <input
                type="checkbox"
                class="toggle"
                aria-label="local tags only"
                checked={view.localOnly}
                onchange={onLocalOnly} />
            </label>
            <div class="row">
              <span>tag completion match</span>
              <select
                aria-label="tag completion match"
                value={view.completionMatch}
                onchange={onCompletionMatch}>
                <option value="prefix">prefix</option>
                <option value="substring">substring</option>
              </select>
            </div>
            <label class="row">
              <span>show alias source in completions</span>
              <input
                type="checkbox"
                class="toggle"
                aria-label="show alias source in completions"
                checked={view.showAliasSource}
                onchange={onAliasSource} />
            </label>
          </section>
        {:else if tab === 'tags'}
          <TagCategoriesSection onsaved={markSaved} />
        {:else if tab === 'library'}
          <section>
            <h3>Folders</h3>
            <FoldersSection {onimported} {onremoved} onsaved={markSaved} />
          </section>
          <section>
            <h3>Backup</h3>
            <div class="row">
              <span>writes a consistent snapshot next to the database while the app keeps running</span>
              <button
                class="action-btn"
                onclick={runBackup}
                disabled={backupBusy}>
                {backupBusy ? 'Backing up…' : 'Back up database'}
              </button>
            </div>
            {#if backupResult}
              <p class="import-result">
                backed up to {backupResult.dest} ({(backupResult.bytes / 1_048_576).toFixed(1)} MB)
              </p>
            {/if}
            {#if backupError}
              <p class="import-error">{backupError}</p>
            {/if}
          </section>
        {:else if tab === 'pull'}
          <section class="placeholder">
            <h3>Blocked tags</h3>
            <p class="soon">Coming soon — block individual tags, patterns, or authors.</p>
          </section>
          <section>
            <h3>Repos</h3>
            {#if reposLoading && repos.length === 0}
              <p class="loading-line" role="status">Loading repos…</p>
            {:else if repos.length === 0}
              <p class="soon">No repos added yet.</p>
            {/if}
            {#each repos as repo (repo.name)}
              <div class="row repo-row">
                {#if repo.detached}
                  <!-- Detached service (#240): unsubscribed, but its kept tags
                       still show in every read. Surface it so the tags are
                       addressable: purge deletes them, re-attach re-subscribes
                       under the kept name (same URL rules as add). -->
                  <span class="repo-id"><span class="repo-name">{repo.name}</span> <span class="repo-detached">detached</span></span>
                  <span class="repo-width">{(repo.kept_mappings ?? 0).toLocaleString()} tags kept and still shown</span>
                  {#if confirmPurge === repo.name}
                    <span class="repo-confirm">
                      <span class="purge-opt">delete its {(repo.kept_mappings ?? 0).toLocaleString()} kept tags?</span>
                      <button
                        class="action-btn"
                        aria-label={`confirm purge ${repo.name}`}
                        use:focusOnMount
                        disabled={repoBusy}
                        onclick={() => doPurgeDetached(repo.name)}>{repoBusy ? 'purging…' : 'confirm'}</button>
                      <button
                        class="ghost-btn"
                        aria-label={`cancel purge ${repo.name}`}
                        disabled={repoBusy}
                        onclick={() => (confirmPurge = null)}>cancel</button>
                    </span>
                  {:else if reattachFor === repo.name}
                    <span class="repo-confirm">
                      <input type="text" class="text-input" aria-label={`re-attach url for ${repo.name}`}
                        placeholder="http://host:port" bind:value={reattachUrl} use:focusOnMount />
                      <button
                        class="action-btn"
                        aria-label={`confirm re-attach ${repo.name}`}
                        disabled={repoBusy}
                        onclick={() => doReattach(repo.name)}>re-attach</button>
                      <button
                        class="ghost-btn"
                        aria-label={`cancel re-attach ${repo.name}`}
                        onclick={() => { reattachFor = null; reattachUrl = ''; }}>cancel</button>
                    </span>
                  {:else}
                    <span class="repo-confirm">
                      <button
                        class="ghost-btn"
                        aria-label={`re-attach repo ${repo.name}`}
                        onclick={() => { reattachFor = repo.name; reattachUrl = ''; confirmPurge = null; }}>re-attach</button>
                      <button
                        class="ghost-btn danger"
                        aria-label={`purge repo ${repo.name}`}
                        onclick={() => { confirmPurge = repo.name; reattachFor = null; }}>purge tags</button>
                    </span>
                  {/if}
                {:else}
                <span class="repo-id"><span class="repo-name">{repo.name}</span> <span class="repo-url">{repo.url}</span></span>
                <!-- The ceiling is absolute (ADR 0001 §8): a repo whose floor is
                     finer than the ceiling permits gets no query at all, so say
                     what it wants and what allowing it costs (#300). One copy —
                     both the known-size and bits-only rows render it. -->
                {#snippet floorRefused(floorBits: number | undefined)}
                  <span class="floor-warning">This repo won't answer queries coarser than {floorBits} bits. Your current width is coarser, so pulls from it are refused until you choose {floorBits} bits or finer — which reveals more of each hash to this repo. If that width isn't offered above, tick "allow naked pulls" to show it.</span>
                {/snippet}
                {#if repo.advertised_bits == null}
                  <span class="repo-width">no bucketing yet — pulled whole, or awaiting first handshake</span>
                {:else if repo.count == null}
                  {@const blocked = pullBlockedByFloor(repo.advertised_bits, currentBits(repo), repo.min_query_bits)}
                  <div class="repo-crowd" class:saving={savingBits[repo.name]} aria-busy={savingBits[repo.name] === true}>
                    <label class="repo-width">query width ≤
                      <input type="range" min={SERVER_FLOOR_BITS} max={nakedFor(repo) ? MAX_BITS : FALLBACK_CAP}
                        value={currentBits(repo)}
                        onchange={(e) => {
                          if (savingBits[repo.name]) {
                            // A drag that lands mid-save would otherwise be silently
                            // swallowed by the guard in saveBits, leaving the thumb
                            // showing an unsaved value the readout never agreed to.
                            // Snap it back to the value actually being saved.
                            e.currentTarget.value = String(currentBits(repo));
                            return;
                          }
                          saveBits(repo, +e.currentTarget.value);
                        }}
                        aria-disabled={savingBits[repo.name] === true} />
                      {currentBits(repo)} bits
                    </label>
                    <label class="naked-opt">
                      <input type="checkbox" checked={nakedFor(repo)}
                        disabled={savingBits[repo.name] === true}
                        onchange={(e) => {
                          const on = e.currentTarget.checked;
                          nakedByRepo[repo.name] = on;
                          if (!on && currentBits(repo) > FALLBACK_CAP) { saveBits(repo, FALLBACK_CAP); }
                        }} />
                      allow naked pulls (near-exact hashes; VPN/trusted only)
                    </label>
                    {#if blocked}
                      {@render floorRefused(repo.min_query_bits)}
                    {/if}
                  </div>
                {:else}
                  {@const N = repo.count}
                  {@const eff = effectiveBits(repo.advertised_bits, currentBits(repo))}
                  {@const naked = nakedFor(repo)}
                  <!-- Bit widths quantize the crowd by powers of two, so the real
                       choice set is a handful of discrete stops (#241), coarsest
                       (biggest crowd) first: bounded by the server floor (it refuses
                       coarser — that's the crowd cap) and the advertised width, and
                       truncated after the first "≈1 file" stop so there is no dead
                       zone. Saving stores the chosen width as the ceiling. -->
                  {@const floorBits = Math.max(SERVER_FLOOR_BITS, repo.min_query_bits ?? SERVER_FLOOR_BITS)}
                  {@const stops = crowdStops(N, floorBits, repo.advertised_bits)}
                  {@const nonNaked = stops.filter((s) => !s.naked)}
                  {@const hiNonNaked = nonNaked.length > 0 ? nonNaked[nonNaked.length - 1].bits : floorBits}
                  {@const visible = naked ? stops : nonNaked}
                  {@const selBits = Math.min(Math.max(eff, (visible[0]?.bits ?? floorBits)), visible[visible.length - 1]?.bits ?? floorBits)}
                  {@const blocked = pullBlockedByFloor(repo.advertised_bits, currentBits(repo), repo.min_query_bits)}
                  <div class="repo-crowd" class:saving={savingBits[repo.name]} aria-busy={savingBits[repo.name] === true}>
                    <span class="crowd-label">Cover crowd</span>
                    <div class="crowd-stops" role="radiogroup" aria-label="cover crowd for {repo.name}">
                      {#each visible as s (s.bits)}
                        <label class="crowd-stop" class:naked={s.naked} class:on={s.bits === selBits}
                          title="{s.bits}-bit buckets · ~{formatBytes(bytesPerLookup(N, s.bits))} per file looked up">
                          <input type="radio" name="crowd-{repo.name}" value={s.bits}
                            checked={s.bits === selBits}
                            disabled={savingBits[repo.name] === true}
                            onchange={() => saveBits(repo, s.bits)} />
                          {s.crowd.toLocaleString()}
                        </label>
                      {/each}
                    </div>
                    <span class="crowd-readout">
                      ≈ {crowdForBits(N, selBits).toLocaleString()} cover files hide each hash · ~{formatBytes(bytesPerLookup(N, selBits))} per file looked up
                      {#if selBits === floorBits}
                        <span class="soon">(server floor — the repo refuses coarser buckets)</span>
                      {/if}
                    </span>
                    {#if blocked}
                      {@render floorRefused(repo.min_query_bits)}
                    {/if}
                    <label class="naked-opt">
                      <input type="checkbox" checked={naked}
                        disabled={savingBits[repo.name] === true}
                        onchange={(e) => {
                          const on = e.currentTarget.checked;
                          nakedByRepo[repo.name] = on;
                          if (!on && currentBits(repo) > hiNonNaked) { saveBits(repo, hiNonNaked); }
                        }} />
                      allow naked pulls (crowd below {CROWD_FLOOR.toLocaleString()} — reveals near-exact hashes; VPN/trusted only)
                    </label>
                  </div>
                {/if}
                {#if confirmRemove === repo.name}
                  <span class="repo-confirm">
                    <label class="purge-opt">
                      <input type="checkbox" bind:checked={purgeOnRemove} />
                      also delete its pulled tags
                    </label>
                    <button
                      class="action-btn"
                      aria-label={`confirm remove ${repo.name}`}
                      use:focusOnMount
                      disabled={repoBusy}
                      onclick={() => doRemoveRepo(repo.name)}>{repoBusy ? (purgeOnRemove ? 'purging…' : 'removing…') : 'confirm'}</button>
                    <button
                      class="ghost-btn"
                      aria-label={`cancel remove ${repo.name}`}
                      disabled={repoBusy}
                      onclick={() => (confirmRemove = null)}>cancel</button>
                  </span>
                {:else}
                  <!-- #295: the whole-library push lives on the repo row, next
                       to remove, because it is a repo-scoped action rather than
                       a selection one. Detached repos have no URL to push to,
                       so this sits inside the attached branch. -->
                  <button
                    class="ghost-btn"
                    aria-label={`push all tags to ${repo.name}`}
                    disabled={repoBusy}
                    onclick={() => (pushAllTo = repo.name)}>push all</button>
                  <button
                    class="ghost-btn"
                    aria-label={`remove repo ${repo.name}`}
                    onclick={() => { confirmRemove = repo.name; purgeOnRemove = false; }}>remove</button>
                {/if}
                {/if}
              </div>
            {/each}
            <div class="row repo-add">
              <input type="text" class="text-input" aria-label="repo url" placeholder="http://host:port" bind:value={newRepoUrl} />
              <button class="action-btn" onclick={doAddRepo} disabled={repoBusy}>add</button>
            </div>
            {#if repoError}
              <p class="import-error">{repoError}</p>
              {#if repoErrorDetail}
                <p class="details-label">Details</p>
                <p class="import-error-detail">{repoErrorDetail}</p>
              {/if}
            {/if}
          </section>
        {:else if tab === 'plugins'}
          {#snippet hydrusBody()}
            <section>
              <h3>Hydrus import</h3>
              <div class="row">
                <span>Hydrus DB directory</span>
                <span class="dir-pick">
                  {#if isTauri}
                    <button
                      type="button"
                      class="action-btn"
                      aria-label="choose Hydrus DB folder"
                      onclick={chooseHydrusDir}>Choose folder</button>
                  {/if}
                  <input
                    type="text"
                    class="text-input"
                    aria-label="Hydrus DB directory"
                    bind:value={hydrusDir}
                    placeholder="/path/to/hydrus/db" />
                </span>
              </div>
              <label class="row">
                <span>Tag service IDs (comma-separated, empty = all)</span>
                <input
                  type="text"
                  class="text-input"
                  aria-label="tag service IDs"
                  bind:value={hydrusServices}
                  placeholder="1, 2, 3" />
              </label>
              <div class="row">
                <span></span>
                <button class="action-btn" onclick={saveHydrusConfig} disabled={hydrusSaving} aria-busy={hydrusSaving}>
                  {hydrusSaving ? 'Saving…' : 'Save'}
                </button>
              </div>
              {#if configError}
                <p class="import-error">{configError}</p>
              {/if}
            </section>
            <section>
              <h3>Import tags</h3>
              <div class="row">
                <span>Pull Hydrus tags for files already in my library</span>
                <button
                  class="action-btn"
                  onclick={() => runImport(true)}
                  disabled={importBusy}>
                  {importBusy ? 'Importing…' : 'Import for my library'}
                </button>
              </div>
              <div class="row">
                <span>Import every Hydrus-owned file plus the tag-relation graph</span>
                <button
                  class="action-btn"
                  onclick={() => runImport(false)}
                  disabled={importBusy}>
                  {importBusy ? 'Importing…' : 'Import all files'}
                </button>
              </div>
              <div class="row">
                <span>Pull the tag alias/hierarchy graph (typo→canonical merges for all your tags)</span>
                <button
                  class="action-btn"
                  onclick={runRelationsPull}
                  disabled={importBusy}>
                  {importBusy ? 'Importing…' : 'Pull tag relations'}
                </button>
              </div>
              <p class="import-note">
                The library import is bounded by your collection and applies tags file-by-file; the
                full import can be very large on big sources like the PTR. The UI stays responsive
                either way. Relations are independent of the tag imports and canonicalize tags
                pulled before or after; safe to re-run.
              </p>
              {#if importProgress}
                <p class="import-result" role="status">
                  Importing… {importPhaseDetail(importProgress)}
                </p>
              {/if}
              {#if importResult}
                <p class="import-result">
                  Imported: {importResult.siblings} siblings, {importResult.parents} parents,
                  {importResult.mappings_staged} mappings ({importResult.mappings_resolved} resolved),
                  {importResult.sha256_backfilled} files hashed.
                </p>
              {/if}
              {#if relationsProgress}
                <p class="import-result" role="status">
                  Pulling relations… {relationsProgress.edges_done}/{relationsProgress.edges_total} edges,
                  {relationsProgress.siblings} siblings, {relationsProgress.parents} parents.
                </p>
              {/if}
              {#if relationsResult}
                <p class="import-result">
                  Imported {relationsResult.siblings} siblings, {relationsResult.parents} parents.
                </p>
              {/if}
              {#if importError}
                <p class="import-error">{importError}</p>
              {/if}
            </section>
          {/snippet}
          <PluginList {hydrusBody} />
        {/if}
      </div>
    </div>

    {#key savedTick}
      {#if savedTick > 0}
        <p class="saved" role="status">Saved.</p>
      {/if}
    {/key}
  </div>
{/if}

<!-- #295: reuses the selection push dialog — same service picker, same preview
     counts, same activity job — with the file set resolved daemon-side. -->
{#if pushAllTo}
  <PushDialog
    hashes={[]}
    wholeLibrary
    repos={[pushAllTo]}
    onclose={() => (pushAllTo = null)}
  />
{/if}

<style>
  .settings-trigger {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 32px;
    height: 32px;
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    background: var(--ink-900);
    color: var(--text);
    cursor: pointer;
  }
  .settings-trigger:hover {
    border-color: var(--accent);
    color: var(--accent);
  }
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: 9;
    background: var(--overlay-backdrop);
  }
  .modal {
    position: fixed;
    z-index: 10;
    top: 50%;
    left: 50%;
    transform: translate(-50%, -50%);
    width: min(520px, 94vw);
    max-height: 86vh;
    overflow-y: auto;
    padding: 16px;
    background: var(--ink-800);
    border: 1px solid var(--line);
    border-radius: 11px;
    box-shadow: var(--shadow-modal);
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .modal header {
    display: flex;
    align-items: center;
    justify-content: space-between;
  }
  .modal h2 {
    margin: 0;
    font: 600 14px/1 var(--mono);
    color: var(--text);
  }
  .modal h3 {
    margin: 0 0 8px;
    font: 600 11px/1 var(--mono);
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--text-faint);
  }
  .close {
    width: 26px;
    height: 26px;
    border: 1px solid var(--line-soft);
    border-radius: 6px;
    background: var(--ink-900);
    color: var(--text);
    font: 600 15px/1 var(--mono);
    cursor: pointer;
    display: flex;
    align-items: center;
    justify-content: center;
  }
  .close:hover {
    border-color: var(--accent);
  }
  .body {
    display: flex;
    gap: 14px;
    align-items: flex-start;
  }
  .tabs {
    flex: none;
    width: 104px;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .tabs button {
    text-align: left;
    height: 30px;
    padding: 0 10px;
    border: 1px solid transparent;
    border-radius: 7px;
    background: transparent;
    color: var(--text-mute);
    font: 500 12px/1 var(--mono);
    cursor: pointer;
  }
  .tabs button:hover {
    color: var(--text);
  }
  .tabs button.active {
    background: var(--ink-900);
    border-color: var(--line-soft);
    color: var(--accent);
  }
  .content {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    font: 500 12px/1.3 var(--mono);
    color: var(--text-mute);
  }
  .row input[type='number'] {
    width: 88px;
    height: 30px;
    padding: 0 10px;
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    background: var(--ink-900);
    color: var(--text);
    font: 12px/1 var(--mono);
    outline: none;
  }
  .row input[type='number']:focus {
    border-color: var(--accent);
  }
  .row select {
    height: 30px;
    padding: 0 10px;
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    background: var(--ink-900);
    color: var(--text);
    font: 12px/1 var(--mono);
    outline: none;
    cursor: pointer;
  }
  .row select:focus {
    border-color: var(--accent);
  }
  .row input.toggle {
    width: 16px;
    height: 16px;
    accent-color: var(--accent);
    cursor: pointer;
  }
  .placeholder {
    opacity: 0.5;
  }
  .placeholder .soon {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-faint);
  }
  .saved {
    margin: 0;
    text-align: right;
    font: 500 11.5px/1 var(--mono);
    /* Starts saturated, eases to muted over 300ms, then fades out by ~2.5s. */
    animation: saved-flash 2.5s forwards;
  }
  @keyframes saved-flash {
    0% {
      color: var(--accent);
      opacity: 1;
    }
    12% {
      color: var(--text-mute);
      opacity: 1;
    }
    85% {
      color: var(--text-mute);
      opacity: 1;
    }
    100% {
      color: var(--text-mute);
      opacity: 0;
    }
  }
  .text-input {
    flex: 1;
    min-width: 0;
    max-width: 200px;
    height: 30px;
    padding: 0 10px;
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    background: var(--ink-900);
    color: var(--text);
    font: 12px/1 var(--mono);
    outline: none;
  }
  .text-input:focus {
    border-color: var(--accent);
  }
  .text-input::placeholder {
    color: var(--text-mute);
  }
  .dir-pick {
    display: flex;
    gap: 7px;
    align-items: center;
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
  }
  .action-btn:hover:not(:disabled) {
    border-color: var(--accent);
  }
  .action-btn:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .import-note {
    margin: 8px 0 0;
    font: 500 11px/1.5 var(--mono);
    color: var(--text-faint);
  }
  .import-result {
    margin: 6px 0 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--ok);
  }
  .import-error {
    margin: 6px 0 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--err);
  }
  .details-label {
    margin: 6px 0 0;
    font: 600 10px/1 var(--mono);
    letter-spacing: 0.1em;
    text-transform: uppercase;
    color: var(--text-faint);
  }
  .import-error-detail {
    margin: 2px 0 0;
    font: 400 11px/1.5 var(--mono);
    color: var(--text-faint);
    overflow-wrap: anywhere;
  }
  .soon {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-faint);
  }
  .repo-row {
    flex-wrap: wrap;
    gap: 6px 10px;
    margin-bottom: 4px;
  }
  .repo-id {
    display: inline-flex;
    font: 12px/1 var(--mono);
    gap: 6px;
    align-items: baseline;
    flex: 1;
    min-width: 0;
  }
  .repo-url {
    color: var(--text-mute);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .repo-width {
    font: 11px/1 var(--mono);
    color: var(--text-mute);
    flex-basis: 100%;
    margin-top: 2px;
  }
  .repo-confirm {
    display: inline-flex;
    gap: 8px;
    align-items: center;
  }
  .repo-add {
    margin-top: 6px;
  }
  .repo-add .text-input {
    max-width: none;
  }
  .ghost-btn {
    background: none;
    border: 0;
    color: var(--text-mute);
    font: 12px/1 var(--mono);
    cursor: pointer;
    padding: 0;
  }
  .ghost-btn:hover {
    color: var(--accent);
  }
  .ghost-btn:focus-visible {
    outline: 1px solid var(--accent);
    outline-offset: 2px;
  }
  .ghost-btn.danger:hover {
    color: var(--err);
  }
  /* Detached badge (#240): a muted dashed tag marking an unsubscribed row. */
  .repo-detached {
    font: 600 10px/1 var(--mono);
    letter-spacing: 0.06em;
    color: var(--warn);
    border: 1px dashed var(--warn);
    border-radius: 4px; /* badge */
    padding: 2px 5px;
  }
  .purge-opt {
    display: inline-flex;
    gap: 6px;
    font: 12px/1 var(--mono);
    color: var(--text-mute);
    align-items: center;
    cursor: pointer;
  }
  .repo-crowd {
    flex-basis: 100%;
    display: flex;
    flex-direction: column;
    gap: 4px;
    margin-top: 2px;
  }
  /* Disabled tone from DESIGN.md while a width write is in flight. */
  .repo-crowd.saving {
    opacity: 0.5;
  }
  .loading-line {
    margin: 0;
    font: 500 11.5px/1.5 var(--mono);
    color: var(--text-mute);
  }
  .repo-crowd label {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    font: 11px/1 var(--mono);
    color: var(--text-mute);
    cursor: pointer;
  }
  .repo-crowd input[type='range'] {
    accent-color: var(--accent);
    cursor: pointer;
  }
  /* Privacy explanations, not ghost controls. Faint read 3.01:1 on the panel
     at 11px and buried the only description of what a width costs (#315). */
  .crowd-readout {
    font: 11px/1.4 var(--mono);
    color: var(--text-mute);
  }
  /* The server-floor parenthetical is part of that explanation, so it follows
     the readout. `.soon` keeps its faint tone everywhere it marks a genuine
     not-yet-built placeholder. */
  .crowd-readout .soon {
    color: inherit;
  }
  /* The ceiling is absolute (ADR 0001 §8, #300): when a repo's floor refuses
     every width the ceiling permits, the pull is refused rather than
     silently widened, and this line says so. */
  .floor-warning {
    font: 11px/1.4 var(--mono);
    color: var(--warn);
  }
  .crowd-label {
    font: 11px/1 var(--mono);
    color: var(--text-mute);
  }
  .crowd-stops {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
  }
  /* Chip-style radio stop; the input stays for keyboard/AT, visually hidden. */
  .crowd-stop {
    display: inline-flex;
    align-items: center;
    height: 22px;
    padding: 0 8px;
    border: 1px solid var(--line-soft);
    border-radius: 6px;
    font: 500 11px/1 var(--mono);
    color: var(--text-mute);
    cursor: pointer;
  }
  .crowd-stop input[type='radio'] {
    position: absolute;
    opacity: 0;
    width: 1px;
    height: 1px;
  }
  .crowd-stop:hover {
    color: var(--text);
    border-color: var(--chip-line);
  }
  .crowd-stop.on {
    color: var(--accent);
    border-color: var(--accent);
  }
  .crowd-stop.naked {
    border-style: dashed;
    color: var(--warn);
  }
  .crowd-stop.naked.on {
    color: var(--accent);
    border-color: var(--accent);
  }
  .crowd-stop:focus-within {
    outline: 1px solid var(--accent);
    outline-offset: 2px;
  }
  .naked-opt {
    display: inline-flex;
    gap: 6px;
    font: 11px/1.4 var(--mono);
    color: var(--text-mute);
    align-items: flex-start;
    cursor: pointer;
  }
  .naked-opt input[type='checkbox'] {
    accent-color: var(--accent);
    cursor: pointer;
    flex-shrink: 0;
    margin-top: 1px;
  }
</style>
