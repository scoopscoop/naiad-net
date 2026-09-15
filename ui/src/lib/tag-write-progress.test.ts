import { describe, it, expect } from 'vitest';
import { busyWriteLabel } from './tag-write-progress';

describe('busyWriteLabel', () => {
  it('renders the bare verb when the total is not yet known (0)', () => {
    expect(busyWriteLabel('Applying', 0, 0)).toBe('Applying…');
  });

  it('renders "verb… done/total files" once the total is known', () => {
    expect(busyWriteLabel('Applying', 3, 10)).toBe('Applying… 3/10 files');
  });

  it('renders the 0/total starting state', () => {
    expect(busyWriteLabel('Undoing', 0, 5)).toBe('Undoing… 0/5 files');
  });

  it('renders the fully-settled done == total state', () => {
    expect(busyWriteLabel('Undoing', 5, 5)).toBe('Undoing… 5/5 files');
  });

  it('falls back to the bare verb for a negative/unknown total', () => {
    expect(busyWriteLabel('Applying', 0, -1)).toBe('Applying…');
  });
});
