/** Save-failure classification for one plugin setting, and the copy that goes
 *  with it (#312).
 *
 *  Every rejection used to come back as "That value is out of range. Check the
 *  min/max shown below the field." — advice that cannot resolve a dead daemon,
 *  a keyring fault, or a string setting that has no min/max to check. A failure
 *  the user can fix (the value is wrong) and a failure they can only retry are
 *  different events; the copy has to say which one happened.
 *
 *  Same shape as {@link import('./search-failure').classifySearchFailure} — the
 *  #311 pattern: 400 means the input was rejected and the daemon's plain-text
 *  body is the useful half, anything else means the request never landed.
 */

import { ApiError } from './api';

export type PluginSaveFailureKind =
  /** HTTP 400 — the daemon rejected the value itself. Re-sending it unchanged
   *  cannot succeed, so the copy must not say "try again". */
  | 'value'
  /** The request never reached the daemon (fetch threw: process down, socket
   *  refused). Retrying is exactly the right advice. */
  | 'offline'
  /** HTTP 404 — the plugin is no longer registered (uninstalled, or the
   *  registry was reloaded under the open card). */
  | 'missing'
  /** Any other status — 5xx from a DB or secret-store fault. Transient as far
   *  as the user's value is concerned. */
  | 'server';

export interface PluginSaveFailure {
  kind: PluginSaveFailureKind;
  /** User-facing message shown under the setting's row. */
  message: string;
}

const OFFLINE = "Couldn't reach the daemon. Check it's running, then try again.";
const MISSING = 'This plugin is no longer registered. Reload the plugin list, then try again.';
const SERVER = "The daemon couldn't save that setting. Try again in a moment.";
const VALUE = 'The daemon rejected that value.';

/**
 * Classify a rejection from {@link import('./api').setPluginConfig}.
 *
 * `secret` — the setting's `secret` flag. The daemon already returns a
 * value-free body for a rejected secret (#259), but this never relays a body
 * for one regardless: an older daemon, or a 5xx raised below the validation
 * layer, has made no such promise, and a leaked API key in a panel that stays
 * on screen is not worth the extra sentence of detail.
 */
export function classifyPluginSaveFailure(e: unknown, secret = false): PluginSaveFailure {
  if (!(e instanceof ApiError)) return { kind: 'offline', message: OFFLINE };
  // The daemon's body is the specific half ("setting \"rate_limit_per_min\":
  // value 5000 exceeds maximum 60"); the prefix only says whose fault it is.
  const reason = secret ? '' : e.message.trim();
  if (e.status === 400) {
    return { kind: 'value', message: reason ? `${VALUE} — ${reason}` : VALUE };
  }
  if (e.status === 404) return { kind: 'missing', message: MISSING };
  // The retry advice leads and the daemon's explanation trails in parentheses:
  // a 5xx body is a raw internal string ("db: database is locked") with no
  // predictable punctuation, so it cannot be joined into a sentence safely.
  return { kind: 'server', message: reason ? `${SERVER} (${reason})` : SERVER };
}
