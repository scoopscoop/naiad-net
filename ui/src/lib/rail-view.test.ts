import { describe, it, expect } from 'vitest';
import {
  RAIL_MIN_WIDTH,
  RAIL_MAX_WIDTH,
  RAIL_DEFAULT_WIDTH,
  clampRailWidth,
  defaultCollapsed,
  decodeCollapsed,
  encodeCollapsed,
  type RailCollapsed,
} from './rail-view';

describe('clampRailWidth', () => {
  it('returns the value when within bounds', () => {
    expect(clampRailWidth(180)).toBe(180);
    expect(clampRailWidth(140)).toBe(140);
    expect(clampRailWidth(400)).toBe(400);
    expect(clampRailWidth(250)).toBe(250);
  });

  it('clamps below min to min', () => {
    expect(clampRailWidth(0)).toBe(RAIL_MIN_WIDTH);
    expect(clampRailWidth(100)).toBe(RAIL_MIN_WIDTH);
    expect(clampRailWidth(139)).toBe(RAIL_MIN_WIDTH);
  });

  it('clamps above max to max', () => {
    expect(clampRailWidth(401)).toBe(RAIL_MAX_WIDTH);
    expect(clampRailWidth(9999)).toBe(RAIL_MAX_WIDTH);
  });

  it('exports sensible defaults', () => {
    expect(RAIL_DEFAULT_WIDTH).toBe(180);
    expect(RAIL_MIN_WIDTH).toBe(140);
    expect(RAIL_MAX_WIDTH).toBe(400);
  });
});

describe('defaultCollapsed', () => {
  it('returns all false', () => {
    expect(defaultCollapsed()).toEqual({ saved: false, browse: false, namespaces: false });
  });
});

describe('decodeCollapsed', () => {
  it('decodes a valid JSON string', () => {
    const c = decodeCollapsed('{"saved":true,"browse":false,"namespaces":true}');
    expect(c).toEqual({ saved: true, browse: false, namespaces: true });
  });

  it('returns defaults on null/undefined', () => {
    expect(decodeCollapsed(null)).toEqual(defaultCollapsed());
    expect(decodeCollapsed(undefined)).toEqual(defaultCollapsed());
  });

  it('returns defaults on empty string', () => {
    expect(decodeCollapsed('')).toEqual(defaultCollapsed());
  });

  it('returns defaults on garbage JSON', () => {
    expect(decodeCollapsed('not json')).toEqual(defaultCollapsed());
    expect(decodeCollapsed('{}')).toEqual(defaultCollapsed());
    expect(decodeCollapsed('null')).toEqual(defaultCollapsed());
  });

  it('returns defaults when fields have wrong types', () => {
    expect(decodeCollapsed('{"saved":1,"browse":false,"namespaces":true}')).toEqual(defaultCollapsed());
  });
});

describe('encodeCollapsed', () => {
  it('round-trips through decodeCollapsed', () => {
    const c: RailCollapsed = { saved: true, browse: false, namespaces: true };
    expect(decodeCollapsed(encodeCollapsed(c))).toEqual(c);
  });

  it('produces valid JSON', () => {
    const c = defaultCollapsed();
    const json = encodeCollapsed(c);
    expect(() => JSON.parse(json)).not.toThrow();
    expect(JSON.parse(json)).toMatchObject({ saved: false, browse: false, namespaces: false });
  });
});
