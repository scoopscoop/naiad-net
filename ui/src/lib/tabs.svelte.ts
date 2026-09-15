/** In-memory tab model. A uniform ordered list of gallery and detail tabs.
 *  Invariant: at least one gallery tab always exists. Closing the last one is
 *  refused, so `list` is never empty and `activeId` never dangles.
 */

import type { FileDto } from './types';
import { loadSort, type GallerySort } from './gallery-sort';
import { createTagSession, type TagSession } from './tag-session.svelte';
import { createTagSessionDurable } from './api';
import type { TagSessionGetResp } from './types';

export interface GalleryTab {
  kind: 'gallery';
  id: number;
  query: string;
  files: FileDto[];
  /** The query `files` actually came from. Diverges from `query` only when a
   *  search failed and the previous result set was left on screen (#311), so
   *  anything describing the rows — the empty state, the stale strip — must
   *  read this and never `query`. */
  resultsQuery: string;
  /** Message of the last failed search on this tab, or null when the last one
   *  succeeded. Per-tab (unlike the app-level error toast) so a failure on a
   *  background tab stays with that tab. */
  failure: string | null;
  sort: GallerySort;
  scrollTop: number;
  /** A search is in flight for this tab and has been slow enough to admit it
   *  (see `createPending`). Drives the grid dim and the SearchBar spinner. */
  loading: boolean;
  /** Multi-select (#23): selected file hashes + the shift-range anchor.
   *  Replaced wholesale on change — $state does not deep-proxy Sets, so
   *  reactivity rides on reassignment. */
  selected: ReadonlySet<string>;
  anchor: string | null;
  focused: string | null;
}

export interface DetailTab {
  kind: 'detail';
  id: number;
  files: FileDto[];
  index: number;
  /** The currently shown file, derived from files[index]. */
  readonly file: FileDto;
}

export interface TagSessionTab {
  kind: 'tag-session';
  id: number;
  files: FileDto[];
  session: TagSession;
  /** Durable session id. null = in-memory mode (daemon doesn't support durable
   *  sessions or POST create failed for a non-404 reason). The field starts null
   *  and is updated once the async POST create resolves (§9.1). */
  sessionId: number | null;
}

export type Tab = GalleryTab | DetailTab | TagSessionTab;

/** Create an isolated tab store. The app uses the shared `tabs` singleton; tests
 *  call this directly for a fresh instance.
 */
/** Returns true when a tag-session tab has un-applied curation that would be
 *  lost on close. A running session is also considered dirty because cancelling
 *  a run mid-flight discards all still-pending rows without warning.
 *
 *  A session with a durable id is never "dirty" in the lose-work sense: the
 *  daemon holds its state and it resumes from the activity panel (§9.1). The
 *  close-confirm guard is downgraded to a plain close for durable sessions. */
function isSessionDirty(tab: TagSessionTab): boolean {
  // Durable sessions are always safe to close — data lives in the daemon.
  if (tab.sessionId !== null) return false;
  const s = tab.session;
  return s.running || s.failedBatches.length > 0 || (s.rows.some((r) => r.proposals.length > 0) && !s.applied);
}

/** Module-level feature-detect flag: set to true on first 404 from the session
 *  create endpoint so subsequent openTagSession() calls skip the POST entirely
 *  (§11 in-memory fallback). Survives across createTabs() calls (the singleton
 *  tabs object doesn't recreate). */
let durableSessionsSupported: boolean | null = null; // null = not yet probed

export function createTabs() {
  let nextId = 1;

  function makeGallery(): GalleryTab {
    return {
      kind: 'gallery',
      id: nextId++,
      query: '',
      files: [],
      resultsQuery: '',
      failure: null,
      // New gallery tabs start from the persisted sort preference.
      sort: loadSort(),
      scrollTop: 0,
      loading: false,
      selected: new Set<string>(),
      anchor: null,
      focused: null,
    };
  }

  const initialGallery = makeGallery();
  let list = $state<Tab[]>([initialGallery]);
  let activeId = $state<number>(initialGallery.id);
  // The most recently active gallery tab. While a detail tab is active this is
  // the gallery the grid keeps showing underneath (#55).
  let lastGalleryId = $state<number>(initialGallery.id);
  /** Tab id that is pending a close confirmation, or null when no confirmation
   *  is in flight. Set by requestClose() when the tab has unsaved session data;
   *  cleared by confirmClose() or cancelClose(). */
  let pendingClose = $state<number | null>(null);

  function byId(id: number): Tab | undefined {
    return list.find((t) => t.id === id);
  }

  function setActive(id: number): void {
    activeId = id;
    if (byId(id)?.kind === 'gallery') lastGalleryId = id;
  }

  /** Internal unconditional close used by close(), confirmClose(), and requestClose()
   *  (non-dirty path). Mutates the list and activates a neighbour if needed. */
  function doClose(id: number): void {
    const idx = list.findIndex((t) => t.id === id);
    if (idx === -1) return;
    const tab = list[idx];
    if (
      tab.kind === 'gallery' &&
      list.filter((t) => t.kind === 'gallery').length === 1
    ) {
      return;
    }
    if (tab.kind === 'tag-session') tab.session.cancel();
    const wasActive = activeId === id;
    list = list.filter((t) => t.id !== id);
    if (wasActive) {
      const neighbour = list[idx] ?? list[idx - 1];
      setActive(neighbour.id);
    }
  }

  return {
    get list(): Tab[] {
      return list;
    },
    get activeId(): number {
      return activeId;
    },
    get galleryCount(): number {
      return list.filter((t) => t.kind === 'gallery').length;
    },
    get activeGallery(): GalleryTab | null {
      const t = byId(activeId);
      return t?.kind === 'gallery' ? t : null;
    },
    get activeDetail(): DetailTab | null {
      const t = byId(activeId);
      return t?.kind === 'detail' ? t : null;
    },
    get activeTagSession(): TagSessionTab | null {
      const t = byId(activeId);
      return t?.kind === 'tag-session' ? t : null;
    },
    /** The gallery tab the grid should render: the active one, else the most
     *  recently active gallery (kept mounted behind a detail tab), else any
     *  remaining gallery. Non-null by the store invariant.
     */
    get displayGallery(): GalleryTab | null {
      const active = byId(activeId);
      if (active?.kind === 'gallery') return active;
      const last = byId(lastGalleryId);
      if (last?.kind === 'gallery') return last;
      const first = list.find((t) => t.kind === 'gallery');
      return first?.kind === 'gallery' ? first : null;
    },
    findByHash(hash: string): DetailTab | undefined {
      return list.find(
        (t): t is DetailTab => t.kind === 'detail' && t.file.hash === hash,
      );
    },
    /** Append a fresh gallery tab and return the instance from `list`, so caller
     *  mutations update the reactive state object.
     */
    openGallery(): GalleryTab {
      list = [...list, makeGallery()];
      const tab = list[list.length - 1] as GalleryTab;
      setActive(tab.id);
      return tab;
    },
    /** Open a tag-session tab. Creates the tab synchronously (so the UI
     *  activates immediately), then fires POST /api/tagger/session in the
     *  background and updates the tab's sessionId when it resolves. A 404
     *  response means the daemon does not support durable sessions; all
     *  subsequent calls skip the POST (§11 feature-detect). */
    openTagSession(files: FileDto[]): void {
      const tab: TagSessionTab = {
        kind: 'tag-session',
        id: nextId++,
        files,
        session: createTagSession(files),
        sessionId: null,
      };
      list = [...list, tab];
      setActive(tab.id);

      // Async: POST create and update the tab's sessionId once it resolves.
      if (durableSessionsSupported !== false) {
        createTagSessionDurable(
          files.map((f) => f.hash),
          [], // plugin_ids not known yet; the stream requests carry the actual ids
          `tag: ${files.length} file${files.length === 1 ? '' : 's'}`,
        ).then((resp) => {
          tab.sessionId = resp.session_id;
          tab.session.setSessionId(resp.session_id);
          if (durableSessionsSupported === null) durableSessionsSupported = true;
        }).catch((err: unknown) => {
          const msg = err instanceof Error ? err.message : String(err);
          if (msg.includes('404') || msg.includes('not found')) {
            // 404 = daemon does not support durable sessions; disable for this session.
            durableSessionsSupported = false;
            return;
          }
          // Any other failure falls back to in-memory mode, but must be visible:
          // a silently-null sessionId means no resume and no durable progress,
          // which on large libraries previously masked the real fault entirely.
          tab.session.setError(
            `durable session unavailable (running in-memory, no resume): ${msg}`,
          );
        });
      }
    },
    /** Resume a durable session: rehydrate its state from the daemon response
     *  and open a new tab bound to its session id (§9.3). The `files` array
     *  should be constructed from `resp.file_hashes` (minimal FileDto stubs are
     *  sufficient — hash is the only field the session needs). */
    openTagSessionRehydrate(resp: TagSessionGetResp, files: FileDto[]): void {
      // Two-phase resume (§9.6): create an empty (idle-rowed) session and open
      // the tab synchronously so it paints instantly, then fill rows in a
      // chunked, yielding `hydrate()` pass. Building all 90k rows up front (the
      // old synchronous `rehydrateTagSession`) froze the main thread with no
      // progress — the symmetric hole to the run() prologue fix.
      const session = createTagSession(files, undefined, { sessionId: resp.session_id });
      const tab: TagSessionTab = {
        kind: 'tag-session',
        id: nextId++,
        files,
        session,
        sessionId: resp.session_id,
      };
      list = [...list, tab];
      setActive(tab.id);
      // Fire-and-forget: the header's `hydrating` progress covers the fill, and
      // hydrate() never rejects (pure over the response). Errors would surface
      // only as unfilled rows, which the user can re-resume.
      void session.hydrate(resp);
    },

    /** Open a detail tab. `background: true` appends it without switching to
     *  it (browser-style middle-click). (#63)
     */
    openDetail(files: FileDto[], index: number, opts?: { background?: boolean }): void {
      const start = Math.min(Math.max(index, 0), files.length - 1);
      const tab: DetailTab = {
        kind: 'detail',
        id: nextId++,
        files,
        index: start,
        get file() {
          return this.files[this.index];
        },
      };
      list = [...list, tab];
      if (!opts?.background) setActive(tab.id);
    },
    next(): void {
      const t = byId(activeId);
      if (t?.kind === 'detail' && t.index < t.files.length - 1) t.index += 1;
    },
    prev(): void {
      const t = byId(activeId);
      if (t?.kind === 'detail' && t.index > 0) t.index -= 1;
    },
    activate(id: number): void {
      if (byId(id)) setActive(id);
    },
    /** Activate the tab at 0-based position n, clamped to the list bounds. */
    activateAt(n: number): void {
      const i = Math.min(Math.max(n, 0), list.length - 1);
      setActive(list[i].id);
    },
    activateLast(): void {
      setActive(list[list.length - 1].id);
    },
    /** Next/previous tab with wraparound. */
    cycle(dir: 1 | -1): void {
      const idx = list.findIndex((t) => t.id === activeId);
      const n = list.length;
      setActive(list[(idx + dir + n) % n].id);
    },
    close: doClose,

    /** Like close(), but guards tag-session tabs that have un-applied curation.
     *  If the tab is a dirty session, sets pendingClose and returns without
     *  closing — the UI should render a confirm modal and call confirmClose() or
     *  cancelClose(). All other tab kinds close immediately. */
    requestClose(id: number): void {
      // Don't repoint the modal while a close is already pending — a second
      // Ctrl+W must not silently retarget the confirmation to a different tab.
      if (pendingClose !== null) return;
      const tab = list.find((t) => t.id === id);
      if (!tab) return;
      if (tab.kind === 'tag-session' && isSessionDirty(tab)) {
        pendingClose = id;
        return;
      }
      doClose(id);
    },

    /** Confirm the pending close: close the tab and clear pendingClose. */
    confirmClose(): void {
      if (pendingClose !== null) {
        doClose(pendingClose);
        pendingClose = null;
      }
    },

    /** Cancel the pending close: keep the tab open. */
    cancelClose(): void {
      pendingClose = null;
    },

    /** The id of the tab awaiting close confirmation, or null. */
    get pendingClose(): number | null { return pendingClose; },
  };
}

/** App-wide singleton. */
export const tabs = createTabs();
