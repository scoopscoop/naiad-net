import { describe, it, expect } from 'vitest';
import { tagSessionKey } from './tag-session-keys';

const k = (key: string, mod: Partial<KeyboardEvent> = {}) =>
  ({ key, ctrlKey: false, altKey: false, metaKey: false, shiftKey: false, ...mod }) as KeyboardEvent;

describe('tagSessionKey', () => {
  it('row navigation', () => {
    expect(tagSessionKey(k('ArrowDown'), false)).toEqual({ kind: 'row', dir: 1 });
    expect(tagSessionKey(k('j'), false)).toEqual({ kind: 'row', dir: 1 });
    expect(tagSessionKey(k('ArrowUp'), false)).toEqual({ kind: 'row', dir: -1 });
    expect(tagSessionKey(k('k'), false)).toEqual({ kind: 'row', dir: -1 });
  });
  it('Home/End and vim g/G jump to first/last row', () => {
    expect(tagSessionKey(k('Home'), false)).toEqual({ kind: 'jump', to: 'first' });
    expect(tagSessionKey(k('g'), false)).toEqual({ kind: 'jump', to: 'first' });
    expect(tagSessionKey(k('End'), false)).toEqual({ kind: 'jump', to: 'last' });
    expect(tagSessionKey(k('G', { shiftKey: true }), false)).toEqual({ kind: 'jump', to: 'last' });
    // Editable target stands down; modifier-held keys are left to the browser.
    expect(tagSessionKey(k('g'), true)).toBeNull();
    expect(tagSessionKey(k('Home'), true)).toBeNull();
    expect(tagSessionKey(k('Home', { ctrlKey: true }), false)).toBeNull();
  });

  it('PageDown/PageUp move a screenful', () => {
    expect(tagSessionKey(k('PageDown'), false)).toEqual({ kind: 'page', dir: 1 });
    expect(tagSessionKey(k('PageUp'), false)).toEqual({ kind: 'page', dir: -1 });
    // Editable target stands down; modifier-held keys are left to the browser.
    expect(tagSessionKey(k('PageDown'), true)).toBeNull();
    expect(tagSessionKey(k('PageUp', { ctrlKey: true }), false)).toBeNull();
  });
  it('n/N seek next/previous errored row', () => {
    expect(tagSessionKey(k('n'), false)).toEqual({ kind: 'seek-error', dir: 1 });
    expect(tagSessionKey(k('N', { shiftKey: true }), false)).toEqual({ kind: 'seek-error', dir: -1 });
    // Typing "n"/"N" inside the search box must be a literal char, not a seek.
    expect(tagSessionKey(k('n'), true)).toBeNull();
    expect(tagSessionKey(k('N', { shiftKey: true }), true)).toBeNull();
    // Modifier-held is left to the browser/OS.
    expect(tagSessionKey(k('n', { ctrlKey: true }), false)).toBeNull();
  });
  it('chip navigation', () => {
    expect(tagSessionKey(k('ArrowLeft'), false)).toEqual({ kind: 'chip', dir: -1 });
    expect(tagSessionKey(k('ArrowRight'), false)).toEqual({ kind: 'chip', dir: 1 });
  });
  it('veto + apply + cancel', () => {
    expect(tagSessionKey(k(' '), false)).toEqual({ kind: 'veto-chip' });
    expect(tagSessionKey(k('x'), false)).toEqual({ kind: 'veto-row' });
    expect(tagSessionKey(k('Enter', { ctrlKey: true }), false)).toEqual({ kind: 'apply' });
    expect(tagSessionKey(k('Escape'), false)).toEqual({ kind: 'cancel' });
  });
  it('slash focuses the search box', () => {
    expect(tagSessionKey(k('/'), false)).toEqual({ kind: 'focus-search' });
  });
  it('f cycles the status filter', () => {
    expect(tagSessionKey(k('f'), false)).toEqual({ kind: 'cycle-filter' });
    // Typing "f" inside the search box must be a literal char, not a cycle.
    expect(tagSessionKey(k('f'), true)).toBeNull();
    // Modifier-held "f" is left to the browser/OS (not a filter cycle).
    expect(tagSessionKey(k('f', { ctrlKey: true }), false)).toBeNull();
  });
  it('bare Enter is reserved (null); editable stands down', () => {
    expect(tagSessionKey(k('Enter'), false)).toBeNull();
    expect(tagSessionKey(k('j'), true)).toBeNull();
    expect(tagSessionKey(k('x'), true)).toBeNull();
    // Typing "/" inside the search box must be a literal char, not a re-focus.
    expect(tagSessionKey(k('/'), true)).toBeNull();
  });
  it('modifier keys are rejected (null)', () => {
    expect(tagSessionKey(k('j', { ctrlKey: true }), false)).toBeNull();
    expect(tagSessionKey(k('x', { altKey: true }), false)).toBeNull();
  });
});
