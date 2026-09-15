/** Rail width and collapse state — pure helpers, testable without DOM. */

export const RAIL_MIN_WIDTH = 140;
export const RAIL_MAX_WIDTH = 400;
export const RAIL_DEFAULT_WIDTH = 180;

export interface RailCollapsed {
  saved: boolean;
  browse: boolean;
  namespaces: boolean;
}

/** Clamp a drag-derived px value to the allowed rail width range. */
export function clampRailWidth(px: number): number {
  return Math.max(RAIL_MIN_WIDTH, Math.min(RAIL_MAX_WIDTH, px));
}

/** The default collapsed state: all sections open. */
export function defaultCollapsed(): RailCollapsed {
  return { saved: false, browse: false, namespaces: false };
}

/** Parse a JSON string from app_settings into a RailCollapsed, falling back to defaults
 *  on any error or missing/wrong-typed fields. */
export function decodeCollapsed(raw: string | null | undefined): RailCollapsed {
  if (!raw) return defaultCollapsed();
  try {
    const parsed: unknown = JSON.parse(raw);
    if (
      parsed !== null &&
      typeof parsed === 'object' &&
      !Array.isArray(parsed) &&
      typeof (parsed as Record<string, unknown>).saved === 'boolean' &&
      typeof (parsed as Record<string, unknown>).browse === 'boolean' &&
      typeof (parsed as Record<string, unknown>).namespaces === 'boolean'
    ) {
      const p = parsed as Record<string, unknown>;
      return {
        saved: p.saved as boolean,
        browse: p.browse as boolean,
        namespaces: p.namespaces as boolean,
      };
    }
    return defaultCollapsed();
  } catch {
    return defaultCollapsed();
  }
}

/** Serialize a RailCollapsed to a JSON string suitable for app_settings storage. */
export function encodeCollapsed(c: RailCollapsed): string {
  return JSON.stringify({ saved: c.saved, browse: c.browse, namespaces: c.namespaces });
}
