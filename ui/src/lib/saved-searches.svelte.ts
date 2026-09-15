/** Shared rune store for DB-backed saved searches (#286).
 *  Both SavedSection and SearchBar read this; mutations go through the store
 *  so both components stay in sync without prop-drilling.
 */

import {
  listSavedSearches,
  createSavedSearch,
  deleteSavedSearch,
  reorderSavedSearches,
} from './api';
import type { SavedSearchRow } from './types';

let list = $state<SavedSearchRow[]>([]);
let loaded = false;

/**
 * Tracks trimmed queries with an in-flight create or delete.
 * toggle/create bail out immediately if the same query is already pending,
 * preventing duplicate POSTs from double-click or back-to-back Ctrl+D.
 */
const pending = new Set<string>();

/** Reload the list from the daemon. Callers catch errors themselves. */
async function refresh(): Promise<void> {
  list = await listSavedSearches();
  loaded = true;
}

/** Idempotent: runs refresh() once on first call; subsequent calls are no-ops.
 *  Use from components that read the list but don't own the import lifecycle. */
async function ensureLoaded(): Promise<void> {
  if (loaded) return;
  await refresh();
}

/** Toggle a query: create if absent, delete if present (matched by trimmed query).
 *  No-op when the query is empty or the same query is already in-flight. */
async function toggle(query: string): Promise<void> {
  const q = query.trim();
  if (!q) return;
  if (pending.has(q)) return;
  pending.add(q);
  try {
    const existing = list.find((s) => s.query === q);
    if (existing) {
      await deleteSavedSearch(existing.id);
    } else {
      await createSavedSearch(q, q);
    }
    await refresh();
  } finally {
    pending.delete(q);
  }
}

/** Delete a saved search by id. */
async function remove(id: number): Promise<void> {
  await deleteSavedSearch(id);
  await refresh();
}

/** Reorder: persist full id order and reload. */
async function reorder(ids: number[]): Promise<void> {
  await reorderSavedSearches(ids);
  await refresh();
}

/** Create, deduping by trimmed query first. Returns the created row, or the
 *  existing one if a match is already present. No-op (returns null) if the
 *  same query is already in-flight. */
async function create(name: string, query: string): Promise<SavedSearchRow | null> {
  const q = query.trim();
  if (!q) return null;
  const existing = list.find((s) => s.query === q);
  if (existing) return existing;
  if (pending.has(q)) return null;
  pending.add(q);
  try {
    const created = await createSavedSearch(name, q);
    await refresh();
    return created;
  } finally {
    pending.delete(q);
  }
}

export const savedSearches = {
  get list(): SavedSearchRow[] {
    return list;
  },
  refresh,
  ensureLoaded,
  toggle,
  remove,
  reorder,
  create,
};
