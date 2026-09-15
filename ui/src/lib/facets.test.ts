import { describe, it, expect } from 'vitest';
import { TYPE_ROWS, dateRows, DATE_FIELD_GROUPS } from './facets';

describe('TYPE_ROWS', () => {
  it('has three entries: image, animation, video', () => {
    expect(TYPE_ROWS).toHaveLength(3);
    expect(TYPE_ROWS.map((r) => r.label)).toEqual(['image', 'animation', 'video']);
  });

  it('image row runs system:type=image with no title', () => {
    const row = TYPE_ROWS[0];
    expect(row.query).toBe('system:type=image');
    expect(row.title).toBeUndefined();
  });

  it('animation row runs system:type=animation with GIF caveat', () => {
    const row = TYPE_ROWS[1];
    expect(row.query).toBe('system:type=animation');
    expect(row.title).toContain('GIF');
  });

  it('video row runs system:type=video with no-index caveat', () => {
    const row = TYPE_ROWS[2];
    expect(row.query).toBe('system:type=video');
    expect(row.title).toBeDefined();
    expect(row.title).toContain('video');
  });
});

describe('dateRows', () => {
  it('returns exactly 3 rows', () => {
    expect(dateRows('imported', 2026)).toHaveLength(3);
    expect(dateRows('created', 2026)).toHaveLength(3);
    expect(dateRows('modified', 2026)).toHaveLength(3);
  });

  it('last 7 days uses <1w predicate on imported_at', () => {
    const rows = dateRows('imported', 2026);
    expect(rows[0].label).toBe('last 7 days');
    expect(rows[0].query).toBe('system:imported_at<1w');
    expect(rows[0].countKey).toBe('last_7_days');
  });

  it('last 30 days uses <1m predicate on imported_at', () => {
    const rows = dateRows('imported', 2026);
    expect(rows[1].label).toBe('last 30 days');
    expect(rows[1].query).toBe('system:imported_at<1m');
    expect(rows[1].countKey).toBe('last_30_days');
  });

  it('year row uses >=<YYYY>-01-01 predicate on imported_at', () => {
    const rows = dateRows('imported', 2026);
    expect(rows[2].label).toBe('2026');
    expect(rows[2].query).toBe('system:imported_at>=2026-01-01');
    expect(rows[2].countKey).toBe('this_year');
  });

  it('created_at rows use correct predicate prefix', () => {
    const rows = dateRows('created', 2025);
    expect(rows[0].query).toBe('system:created_at<1w');
    expect(rows[1].query).toBe('system:created_at<1m');
    expect(rows[2].query).toBe('system:created_at>=2025-01-01');
    expect(rows[2].label).toBe('2025');
  });

  it('modified_at rows use correct predicate prefix', () => {
    const rows = dateRows('modified', 2024);
    expect(rows[0].query).toBe('system:modified_at<1w');
    expect(rows[1].query).toBe('system:modified_at<1m');
    expect(rows[2].query).toBe('system:modified_at>=2024-01-01');
  });

  it('year label is the string form of the year parameter', () => {
    expect(dateRows('imported', 2000)[2].label).toBe('2000');
    expect(dateRows('imported', 2099)[2].label).toBe('2099');
  });
});

describe('DATE_FIELD_GROUPS', () => {
  it('has three groups: imported, created, modified', () => {
    expect(DATE_FIELD_GROUPS).toHaveLength(3);
    expect(DATE_FIELD_GROUPS.map((g) => g.key)).toEqual(['imported', 'created', 'modified']);
  });

  it('each group has a display label matching its key', () => {
    for (const g of DATE_FIELD_GROUPS) {
      expect(g.label).toBe(g.key);
    }
  });
});
