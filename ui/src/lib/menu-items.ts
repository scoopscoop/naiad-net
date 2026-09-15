/** Item model for the shared context menu (spec §4). DOM-free; builders in
 *  this module stay unit-testable exactly like selection.ts. */
import type { FileDto, RawTagRow, TagDetail } from './types';

/** A single actionable row. */
export interface MenuItem {
  /** Stable id, unique within one menu; used as the {#each} key and in tests. */
  id: string;
  /** The row text; carries live counts where relevant. */
  label: string;
  /** Optional right-aligned muted hint (e.g. 'r'); never interactive. */
  hint?: string;
  /** Danger styling (err-colored hover). At most one per menu, rendered last. */
  danger?: boolean;
  /** Inert row: opacity 0.5, skipped by keyboard nav, not activatable. */
  disabled?: boolean;
  /** Invoked on activate; the menu closes immediately after. */
  onselect: () => void;
}

/** A visual divider. Non-focusable, skipped by all navigation. */
export type MenuSeparator = 'separator';

export type MenuEntry = MenuItem | MenuSeparator;
export type MenuList = MenuEntry[];

/** Repos beyond this count collapse into a single dialog row (no submenus in
 *  ContextMenu, and a menu is not a repo list). */
export const PUSH_MENU_REPO_LIMIT = 3;

/** Callback bundle for the gallery tile menu (spec §6.1). */
export interface TileActions {
  onOpen: () => void;
  onQuickLook: () => void;
  onPullTags: () => void;
  /** Opens the selection push dialog (#292 D2b). */
  onPushTags: () => void;
  onTagFiles: () => void;
  onCopyHashes: () => void;
  onCopyPaths: () => void;
}

/** Tag menu context: file-scoped (TagGroupList) vs catalog (file-agnostic). */
export type TagMenuContext = 'file' | 'catalog';

/** Callback bundle for the tag menu (spec §6.2 / §6.3). Hide/Remove are only
 *  ever invoked from the file context. */
export interface TagActions {
  onSearch: () => void;
  onCopy: () => void;
  onHide?: () => void;
  onRemove?: () => void;
  /** Opens the relations popover (spec §6); file context only. */
  onRelations?: () => void;
  /** Push this one tag to the named repo (#292 D2a). */
  onPush?: (repo: string) => void;
  /** Open the push dialog scoped to this file, past PUSH_MENU_REPO_LIMIT. */
  onPushDialog?: () => void;
}

/** Callback bundle for the empty-background menu (spec §6.4). */
export interface BackgroundActions {
  onSelectAll: () => void;
  onRefresh: () => void;
}

/** Tile menu (spec §6.1). `targets` is the already-resolved target set
 *  (Explorer selection semantics live in the surface, §5.3). No reject item.
 *  `targets` must be non-empty (a tile menu only opens from a clicked tile). */
export function buildTileMenu(
  targets: FileDto[],
  actions: TileActions,
  repoCount = 0,
): MenuList {
  const n = targets.length;
  const items: MenuList = [
    { id: 'open', label: 'Open', onselect: actions.onOpen },
    { id: 'quick-look', label: 'Quick Look', onselect: actions.onQuickLook },
    { id: 'pull-tags', label: n === 1 ? 'Pull tags' : `Pull tags — ${n} files`, onselect: actions.onPullTags },
  ];
  // Pull then push reads as one pair. `(N)` rather than `— N files` because,
  // like `tag-files`, this opens a dialog instead of acting immediately.
  if (repoCount > 0) {
    items.push({
      id: 'push-tags',
      label: n === 1 ? 'Push tags…' : `Push tags… (${n})`,
      onselect: actions.onPushTags,
    });
  }
  items.push({ id: 'tag-files', label: `Tag files… (${n})`, onselect: actions.onTagFiles });
  items.push('separator');
  items.push({ id: 'copy-hash', label: n === 1 ? 'Copy hash' : `Copy ${n} hashes`, onselect: actions.onCopyHashes });
  items.push({ id: 'copy-path', label: n === 1 ? 'Copy path' : `Copy ${n} paths`, onselect: actions.onCopyPaths });
  return items;
}

/** Tag menu (spec §6.2 file / §6.3 catalog). `mutating` gates hide/remove in
 *  the file context (spec §7.2). `_tag` is part of the stable public signature
 *  used by later tasks (labels are static in v1). */
export function buildTagMenu(
  _tag: TagDetail['tag'],
  presence: TagDetail['presence'],
  context: TagMenuContext,
  mutating: boolean,
  actions: TagActions,
  repos: string[] = [],
  pushed: string[] = [],
): MenuList {
  const items: MenuList = [
    { id: 'tag-search', label: 'Search with tag', onselect: actions.onSearch },
    { id: 'tag-copy', label: 'Copy tag', onselect: actions.onCopy },
  ];
  if (context === 'catalog') return items;

  if (actions.onRelations) {
    const onRelations = actions.onRelations;
    items.push({ id: 'tag-relations', label: 'Relations…', onselect: onRelations });
  }
  // #292 D2a. Only a LOCAL tag can be pushed: a pulled or both tag is already
  // upstream by definition, and offering to push it is offering a no-op. With
  // no repos the rows are absent, not greyed — there is nothing to explain.
  if (presence === 'local' && repos.length > 0) {
    if (repos.length <= PUSH_MENU_REPO_LIMIT) {
      for (const repo of repos) {
        const already = pushed.includes(repo);
        items.push({
          id: `tag-push-${repo}`,
          label: `Push to ${repo} ↑`,
          // A dead row IS right here: it explains an absence the user would
          // otherwise wonder about.
          hint: already ? 'pushed' : undefined,
          disabled: mutating || already,
          onselect: () => actions.onPush?.(repo),
        });
      }
    } else {
      items.push({
        id: 'tag-push',
        label: 'Push tags… ↑',
        disabled: mutating,
        onselect: () => actions.onPushDialog?.(),
      });
    }
  }
  items.push('separator');
  if (presence === 'pulled') {
    items.push({
      id: 'tag-hide',
      label: 'Hide from repo ⊘',
      disabled: mutating,
      onselect: () => actions.onHide?.(),
    });
  }
  items.push({
    id: 'tag-remove',
    label: 'Remove ×',
    danger: true,
    disabled: mutating,
    onselect: () => actions.onRemove?.(),
  });
  return items;
}

/** Raw-tag provenance menu: one inert row per stored mapping (the service
 *  holding it; non-`current` statuses surface as the hint), then Copy. The raw
 *  view is view-only, so provenance rows are informational, not actions.
 *  `rows` must be this tag's rows only, in server order (sorted by service). */
export function buildRawTagMenu(
  _tag: string,
  rows: RawTagRow[],
  actions: { onCopy: () => void },
): MenuList {
  const items: MenuList = rows.map((r, i) => ({
    id: `raw-svc-${i}`,
    label: r.service,
    hint: r.status === 'current' ? undefined : r.status,
    disabled: true,
    onselect: () => {},
  }));
  items.push('separator');
  items.push({ id: 'tag-copy', label: 'Copy tag', onselect: actions.onCopy });
  return items;
}

/** Empty-background menu (spec §6.4). */
export function buildBackgroundMenu(fileCount: number, actions: BackgroundActions): MenuList {
  return [
    { id: 'select-all', label: 'Select all', disabled: fileCount === 0, onselect: actions.onSelectAll },
    { id: 'refresh', label: 'Refresh', onselect: actions.onRefresh },
  ];
}
