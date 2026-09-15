import type { FileDto } from './types';

export type SortKey = 'imported_at' | 'created_at' | 'modified_at' | 'name' | 'size' | 'type';
export type SortDirection = 'asc' | 'desc';

export interface GallerySort {
  key: SortKey;
  direction: SortDirection;
}

export const DEFAULT_SORT: GallerySort = { key: 'imported_at', direction: 'desc' };

export const SORT_KEY = 'naiad.gallery.sort';

export const SORT_KEYS: readonly SortKey[] = [
  'imported_at',
  'created_at',
  'modified_at',
  'name',
  'size',
  'type',
];

function isGallerySort(value: unknown): value is GallerySort {
  const sort = value as GallerySort;
  return (
    typeof value === 'object' &&
    value !== null &&
    SORT_KEYS.includes(sort.key) &&
    (sort.direction === 'asc' || sort.direction === 'desc')
  );
}

/** The persisted sort, or DEFAULT_SORT when absent or unparseable. Returns a
 *  fresh object each call so tabs never share (and mutate) one instance.
 */
export function loadSort(): GallerySort {
  try {
    const raw = localStorage.getItem(SORT_KEY);
    if (raw !== null) {
      const parsed: unknown = JSON.parse(raw);
      if (isGallerySort(parsed)) return { key: parsed.key, direction: parsed.direction };
    }
  } catch {
    // Storage unavailable (missing, or access throws) or corrupt entry —
    // fall through to the default. Tab creation must never fail on storage.
  }
  return { ...DEFAULT_SORT };
}

export function saveSort(sort: GallerySort): void {
  try {
    localStorage.setItem(SORT_KEY, JSON.stringify(sort));
  } catch {
    // Private-mode / quota failures are non-fatal — keep the in-memory value.
  }
}

export function defaultDirection(key: SortKey): SortDirection {
  return key === 'name' || key === 'type' ? 'asc' : 'desc';
}

export function nextSort(current: GallerySort, key: SortKey): GallerySort {
  if (current.key === key) {
    return { key, direction: current.direction === 'asc' ? 'desc' : 'asc' };
  }
  return { key, direction: defaultDirection(key) };
}

/** One decorated row: just the primary sort key, read out of the (possibly
 *  reactivity-proxied) FileDto once, into a plain value — see sortFiles.
 *  The tie-break fields (name/path/hash) stay on `file` and are read
 *  lazily, same as the original comparator: they only matter when two rows
 *  tie on the primary key, which is the uncommon case. */
interface DecoratedFile {
  file: FileDto;
  primary: string | number | null;
}

function primaryValue(file: FileDto, key: SortKey): string | number | null {
  if (key === 'name') return file.name;
  if (key === 'size') return file.size;
  if (key === 'type') return typeOf(file);
  return file[key];
}

/** Decorate-sort-undecorate (Schwartzian transform). `files` is a tab's
 *  `$state` array, so every property read on a row goes through Svelte's
 *  deep-reactivity proxy. A plain `[...files].sort(compareFiles)` re-reads
 *  each row's primary field on every comparison it takes part in — O(n log n)
 *  proxy reads total. This instead reads each row's primary field through
 *  the proxy exactly once (one O(n) pass into plain `DecoratedFile` records),
 *  sorts those plain records (no proxy reads for the common no-tie case),
 *  then maps back to the original FileDto references — callers (App.svelte's
 *  sortedFilesMap, Grid) depend on getting back the same object identities,
 *  not clones. */
export function sortFiles(files: FileDto[], sort: GallerySort): FileDto[] {
  const decorated: DecoratedFile[] = new Array(files.length);
  for (let i = 0; i < files.length; i++) {
    const file = files[i];
    decorated[i] = { file, primary: primaryValue(file, sort.key) };
  }
  decorated.sort((a, b) => compareDecorated(a, b, sort));
  return decorated.map((d) => d.file);
}

/** Memoized sortFiles keyed on the files array's identity plus the sort
 *  fields (#55). Tabs replace `files` wholesale on every search, so identity
 *  is a safe change signal; in-place mutation of a tab's files would go
 *  unnoticed. The cache makes re-activating a gallery tab O(1): even with
 *  the decorate-sort-undecorate pass in sortFiles (each row's proxy read
 *  down to one, not O(log n)), a fresh search's rows have never been read
 *  before, so a re-sort of the same query/sort pair should stay a cache hit
 *  rather than re-paying that O(n) pass.
 */
const sortCache = new WeakMap<FileDto[], { sort: GallerySort; result: FileDto[] }>();

export function sortFilesCached(files: FileDto[], sort: GallerySort): FileDto[] {
  const hit = sortCache.get(files);
  if (hit && hit.sort.key === sort.key && hit.sort.direction === sort.direction) {
    return hit.result;
  }
  const result = sortFiles(files, sort);
  sortCache.set(files, { sort: { ...sort }, result });
  return result;
}

/** Below this many rows a re-sort finishes inside one frame, so dimming the
 *  grid would be a two-frame blink rather than feedback (#UI-visibility item 1).
 *  Since the decorate-sort-undecorate + cached-collator rewrite the sort is
 *  ~10-20ms at 2000 rows (it was ~170ms), so the threshold is now conservative:
 *  the dim exists for the tens-of-thousands case, where the one O(n) pass
 *  through the deep-reactivity proxy still costs hundreds of ms. Raise it if
 *  the dim starts to read as a blink on mid-sized libraries. */
export const SORT_DIM_MIN_FILES = 2000;

export function shouldDimForSort(count: number): boolean {
  return count >= SORT_DIM_MIN_FILES;
}

function compareDecorated(a: DecoratedFile, b: DecoratedFile, sort: GallerySort): number {
  let primary = 0;
  if (sort.key === 'name') primary = compareText(a.primary as string, b.primary as string, sort.direction);
  else if (sort.key === 'size') primary = compareNumber(a.primary as number, b.primary as number, sort.direction);
  else if (sort.key === 'type')
    primary = compareOptionalText(a.primary as string | null, b.primary as string | null, sort.direction);
  else primary = compareOptionalNumber(a.primary as number | null, b.primary as number | null, sort.direction);

  return (
    primary ||
    compareText(a.file.name, b.file.name, 'asc') ||
    compareText(a.file.path, b.file.path, 'asc') ||
    a.file.hash.localeCompare(b.file.hash)
  );
}

function compareNumber(a: number, b: number, direction: SortDirection): number {
  return direction === 'asc' ? a - b : b - a;
}

function compareOptionalNumber(
  a: number | null,
  b: number | null,
  direction: SortDirection,
): number {
  if (a == null && b == null) return 0;
  if (a == null) return 1;
  if (b == null) return -1;
  return compareNumber(a, b, direction);
}

/** `String.prototype.localeCompare(b, locale, options)` builds a fresh
 *  `Intl.Collator` internally on every call — options-object calls don't
 *  get V8's bare-localeCompare fast path — which made this ~150x slower
 *  than necessary (13.6s vs 0.1s sorting 100k shuffled strings, measured
 *  in isolation). One module-level collator, reused via `.compare()`, has
 *  identical locale/options and therefore identical ordering. */
let nameCollator: Intl.Collator | undefined;

/** Built on first use, not at module evaluation: this module deliberately
 *  never fails at load (see `loadSort`), and a throwing constructor here would
 *  take App.svelte's whole import graph down with it. */
function nameCollatorCompare(a: string, b: string): number {
  nameCollator ??= new Intl.Collator(undefined, { sensitivity: 'base', numeric: true });
  return nameCollator.compare(a, b);
}

function compareText(a: string, b: string, direction: SortDirection): number {
  const cmp = nameCollatorCompare(a, b);
  return direction === 'asc' ? cmp : -cmp;
}

function compareOptionalText(
  a: string | null,
  b: string | null,
  direction: SortDirection,
): number {
  if (a == null && b == null) return 0;
  if (a == null) return 1;
  if (b == null) return -1;
  return compareText(a, b, direction);
}

function typeOf(file: FileDto): string | null {
  if (file.mime) return file.mime.toLocaleLowerCase();
  const name = file.name || file.path;
  const dot = name.lastIndexOf('.');
  if (dot < 0 || dot === name.length - 1) return null;
  return name.slice(dot + 1).toLocaleLowerCase();
}
