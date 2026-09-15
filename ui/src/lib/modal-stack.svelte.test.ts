import { describe, it, expect, beforeEach } from 'vitest';
import { modals, modalLayer } from './modal-stack.svelte';

beforeEach(() => {
  modals.reset();
});

describe('modal stack', () => {
  it('starts empty and unblocked', () => {
    expect(modals.depth).toBe(0);
    expect(modals.blocked).toBe(false);
    expect(modals.top).toBe(null);
    expect(modals.isTop('settings')).toBe(false);
  });

  it('blocks once a layer opens and unblocks when it closes', () => {
    modals.open('settings');
    expect(modals.blocked).toBe(true);
    expect(modals.top).toBe('settings');

    modals.close('settings');
    expect(modals.blocked).toBe(false);
    expect(modals.top).toBe(null);
  });

  it('gives ownership to the innermost layer', () => {
    modals.open('settings');
    modals.open('folder-remove');

    expect(modals.top).toBe('folder-remove');
    expect(modals.isTop('folder-remove')).toBe(true);
    // The outer layer must not act while a nested one is up (#307).
    expect(modals.isTop('settings')).toBe(false);
  });

  it('returns ownership to the outer layer when the nested one closes', () => {
    modals.open('settings');
    modals.open('folder-remove');
    modals.close('folder-remove');

    expect(modals.isTop('settings')).toBe(true);
    // Closing the nested layer leaves the outer one open.
    expect(modals.blocked).toBe(true);
  });

  it('closes out of order without disturbing the rest of the stack', () => {
    modals.open('a');
    modals.open('b');
    modals.open('c');
    modals.close('b');

    expect(modals.depth).toBe(2);
    expect(modals.top).toBe('c');
    modals.close('c');
    expect(modals.top).toBe('a');
  });

  it('ignores a close for a layer that is not open', () => {
    modals.open('settings');
    modals.close('never-opened');

    expect(modals.depth).toBe(1);
    expect(modals.top).toBe('settings');
  });

  it('removes only the innermost registration of a repeated id', () => {
    modals.open('push');
    modals.open('report');
    modals.open('push');
    modals.close('push');

    expect(modals.depth).toBe(2);
    // The outer 'push' survives; 'report' is still between it and the top.
    expect(modals.top).toBe('report');
  });
});

describe('modalLayer action', () => {
  it('registers on mount and unregisters on destroy', () => {
    const node = document.createElement('div');
    const handle = modalLayer(node, 'settings');

    expect(modals.top).toBe('settings');

    handle.destroy();
    expect(modals.blocked).toBe(false);
  });

  it('nests two layers in mount order', () => {
    const outer = modalLayer(document.createElement('div'), 'settings');
    const inner = modalLayer(document.createElement('div'), 'folder-remove');

    expect(modals.top).toBe('folder-remove');

    inner.destroy();
    expect(modals.top).toBe('settings');
    outer.destroy();
    expect(modals.blocked).toBe(false);
  });
});
