/** One-time localStorage → daemon import for saved searches (#286 §2.1).
 *
 * Rules:
 * - If the daemon list is already non-empty → remove the localStorage key
 *   (the user has a server-side list; ignore local).
 * - If local is non-empty AND daemon list is empty → POST each pin in order;
 *   only if every POST succeeded remove the key.
 * - If local is empty/absent → no-op.
 * - On partial failure → leave the key; it will retry on next mount.
 *
 * Pure-ish: API functions are injected so the module is unit-testable.
 */

import { RAIL_SAVED_KEY } from './rail-saved';
import type { SavedSearchRow } from './types';

export interface LocalPin {
  name: string;
  query: string;
}

export interface ImportDeps {
  loadLocal: () => LocalPin[];
  listRemote: () => Promise<SavedSearchRow[]>;
  createRemote: (name: string, query: string) => Promise<SavedSearchRow>;
  removeLocalKey: () => void;
}

export async function runImport(deps: ImportDeps): Promise<void> {
  const local = deps.loadLocal();
  const remote = await deps.listRemote();

  if (remote.length > 0) {
    // Server already has data — discard local key without posting.
    deps.removeLocalKey();
    return;
  }

  if (local.length === 0) {
    // Nothing to import.
    return;
  }

  // Daemon list is empty and local is non-empty: POST each in order.
  for (const pin of local) {
    // May throw — caller catches; we leave the key on any failure.
    await deps.createRemote(pin.name, pin.query);
  }

  // All succeeded — remove the key.
  deps.removeLocalKey();
}

/** Real implementation using the live API and localStorage. */
export function makeDefaultDeps(
  loadLocal: () => LocalPin[],
  listRemote: () => Promise<SavedSearchRow[]>,
  createRemote: (name: string, query: string) => Promise<SavedSearchRow>,
): ImportDeps {
  return {
    loadLocal,
    listRemote,
    createRemote,
    removeLocalKey: () => {
      try {
        localStorage.removeItem(RAIL_SAVED_KEY);
      } catch {
        // Non-fatal — private mode / quota failures.
      }
    },
  };
}
