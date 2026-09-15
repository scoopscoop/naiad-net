/** A monotonic tick bumped whenever the tag rows underneath the UI changed for
 *  files that are *already on screen* (#314).
 *
 *  Most tag surfaces re-read on their own: the Inspector refetches when the
 *  focused file changes, the rail loads namespaces once, galleries re-run on
 *  `onrescope`. None of those fire when a repo purge deletes hundreds of
 *  thousands of mappings out from under an unchanged selection — the file is
 *  the same file, so nothing the components watch has moved. This tick is that
 *  missing signal.
 *
 *  A module-level rune store, not a prop: the purge is triggered deep inside
 *  SettingsPanel (App → SearchBar → SettingsPanel) and has to reach siblings
 *  (Inspector, NavRail) that share no path with it. Same shape as `catchup`
 *  and `pullFailure`.
 *
 *  Bump it only after a mutation the daemon has *confirmed*: a subscriber's
 *  reaction is a refetch, and a refetch against un-purged data would present a
 *  failed purge as a successful one. */
let tick = $state(0);

export const tagData = {
  get tick(): number {
    return tick;
  },
  /** Tag rows changed for files already displayed; every tag view should re-read. */
  invalidate(): void {
    tick += 1;
  },
};
