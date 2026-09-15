/** Pure helpers for the BROWSE section facet rows in the nav rail.
 *
 * All predicate strings are derived here so they can be locked by tests and
 * kept in sync with the daemon's count endpoint. */

// ── Type rows ─────────────────────────────────────────────────────────────────

/** Which key on FacetTypeCounts each type row maps to. */
export type TypeCountKey = 'image' | 'animation' | 'video';

export interface TypeRow {
  /** Display label shown in the rail row. */
  label: string;
  /** Full query string passed to onrun() when the row is clicked. */
  query: string;
  /** Which key in the FacetTypeCounts object holds this row's count. */
  countKey: TypeCountKey;
  /** Tooltip shown on the row button; undefined = no extra caveat. */
  title?: string;
}

export const TYPE_ROWS: TypeRow[] = [
  { label: 'image', query: 'system:type=image', countKey: 'image' },
  {
    label: 'animation',
    query: 'system:type=animation',
    countKey: 'animation',
    title: 'GIF files (animated WebP/APNG not detected yet)',
  },
  {
    label: 'video',
    query: 'system:type=video',
    countKey: 'video',
    title: 'video/* files — the scanner does not index video metadata yet, so this is usually empty',
  },
];

// ── Date rows ─────────────────────────────────────────────────────────────────

export type DateFieldKey = 'imported' | 'created' | 'modified';

/** Maps a DateFieldKey to its system: predicate field token. */
const DATE_FIELD_TOKEN: Record<DateFieldKey, string> = {
  imported: 'imported_at',
  created: 'created_at',
  modified: 'modified_at',
};

/** Which key on FacetDateCounts each bucket maps to. */
export type DateCountKey = 'last_7_days' | 'last_30_days' | 'this_year';

export interface DateRow {
  /** Display label shown in the rail row. */
  label: string;
  /** Full query string passed to onrun() when the row is clicked. */
  query: string;
  /** Which key in the FacetDateCounts object holds this row's count. */
  countKey: DateCountKey;
}

/** Build the three date-bucket rows for one date field and the given year.
 *
 * - `last 7 days`  → `system:<field><1w`      (relative; "within last 7 days")
 * - `last 30 days` → `system:<field><1m`       (relative; "within last 30 days")
 * - `<year>`       → `system:<field>>=<year>-01-01`
 */
export function dateRows(field: DateFieldKey, year: number): DateRow[] {
  const f = DATE_FIELD_TOKEN[field];
  return [
    { label: 'last 7 days', query: `system:${f}<1w`, countKey: 'last_7_days' },
    { label: 'last 30 days', query: `system:${f}<1m`, countKey: 'last_30_days' },
    {
      label: String(year),
      query: `system:${f}>=${year}-01-01`,
      countKey: 'this_year',
    },
  ];
}

/** The three date-field groups shown in the BROWSE section. */
export const DATE_FIELD_GROUPS: Array<{ key: DateFieldKey; label: string }> = [
  { key: 'imported', label: 'imported' },
  { key: 'created', label: 'created' },
  { key: 'modified', label: 'modified' },
];
