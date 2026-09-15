/**
 * The stack of open modal layers (#307).
 *
 * A modal dialog owns the keyboard for as long as it is up: the app's global
 * hotkeys must not fire behind it, and only the *innermost* dialog may act on
 * Escape.  Before this store each overlay was guarded ad-hoc — App checked
 * `pullFailure.current` and `tabs.pendingClose` by name, Settings listened on
 * `window` with no guard at all — so Escape over Settings both closed the
 * dialog and cleared the gallery selection behind it, and the nested
 * folder-removal confirmation could not stop Settings from closing underneath
 * it.
 *
 * One shared stack replaces all of that:
 * - `modals.blocked` — any layer open, so app-level hotkeys stay inert.
 * - `modals.isTop(id)` — this layer is the innermost, so Escape is its to take.
 *
 * Ids are plain strings, one per dialog. They are only compared, never parsed,
 * so a duplicate id (two pushes of the same dialog kind) is harmless: `close`
 * removes the innermost registration.
 *
 * Deliberately NOT registered: quick-look. It is `aria-modal` but App's own
 * hotkey listener is what closes it, so registering would make Escape and
 * Space inert and strand the overlay open.
 */

/** Innermost layer last. */
let stack = $state<string[]>([]);

export const modals = {
  /** How many modal layers are open. */
  get depth(): number {
    return stack.length;
  },
  /** True while any modal layer is open: app-level hotkeys must stand down. */
  get blocked(): boolean {
    return stack.length > 0;
  },
  /** The innermost open layer, or null when nothing is modal. */
  get top(): string | null {
    return stack.length > 0 ? stack[stack.length - 1] : null;
  },
  /** True when `id` is the innermost layer — the one that owns Escape. */
  isTop(id: string): boolean {
    return stack.length > 0 && stack[stack.length - 1] === id;
  },
  open(id: string): void {
    stack.push(id);
  },
  /** Removes the innermost registration of `id`; a no-op if it is not open. */
  close(id: string): void {
    const i = stack.lastIndexOf(id);
    if (i !== -1) stack.splice(i, 1);
  },
  /** Test-only: drop every layer so state cannot bleed between cases. */
  reset(): void {
    stack = [];
  },
};

/**
 * Svelte action: register a modal layer for as long as `node` is mounted.
 *
 *   <div role="dialog" aria-modal="true" use:modalLayer={'settings'} …>
 *
 * Put it on the dialog element itself (the one inside the `{#if}`), not on a
 * persistent wrapper, so the layer's lifetime is exactly the dialog's. The id
 * is read once: it is always a literal at the call sites, and a changing id
 * would mean a different dialog, which is a different mount.
 */
export function modalLayer(node: HTMLElement, id: string): { destroy(): void } {
  void node; // registration is by id; the node is only the lifetime anchor
  modals.open(id);
  return {
    destroy() {
      modals.close(id);
    },
  };
}
