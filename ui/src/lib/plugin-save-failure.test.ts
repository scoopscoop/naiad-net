/** Tests for plugin-setting save-failure classification (#312). */

import { describe, it, expect } from 'vitest';
import { ApiError } from './api';
import { classifyPluginSaveFailure } from './plugin-save-failure';

describe('classifyPluginSaveFailure', () => {
  it('400 is a value rejection carrying the daemon explanation', () => {
    const f = classifyPluginSaveFailure(
      new ApiError(400, 'setting "rate_limit_per_min": value 5000 exceeds maximum 60'),
    );
    expect(f.kind).toBe('value');
    expect(f.message).toContain('value 5000 exceeds maximum 60');
    // A rejected value cannot succeed on a bare retry, so the copy must not
    // tell the user to repeat the same save.
    expect(f.message).not.toMatch(/try again/i);
  });

  it('400 with an empty body still reads as a rejection, not a dangling dash', () => {
    const f = classifyPluginSaveFailure(new ApiError(400, '   '));
    expect(f.kind).toBe('value');
    expect(f.message).toBe('The daemon rejected that value.');
  });

  it('a rejected secret never relays the daemon body', () => {
    // Belt and braces over the daemon's own #259 scrub: even a body that did
    // echo the key must not reach the panel.
    const f = classifyPluginSaveFailure(new ApiError(400, 'invalid value "sk-live-abc123"'), true);
    expect(f.kind).toBe('value');
    expect(f.message).not.toContain('sk-live-abc123');
    expect(f.message).toBe('The daemon rejected that value.');
  });

  it('a non-HTTP rejection is a connectivity failure', () => {
    // What fetch throws when the daemon is not listening.
    const f = classifyPluginSaveFailure(new TypeError('Failed to fetch'));
    expect(f.kind).toBe('offline');
    expect(f.message).toMatch(/daemon/i);
    expect(f.message).toMatch(/try again/i);
    // No min/max advice for a failure that has nothing to do with the value.
    expect(f.message).not.toMatch(/range|min|max/i);
  });

  it('404 says the plugin is gone, not that the value is wrong', () => {
    const f = classifyPluginSaveFailure(new ApiError(404, 'plugin "rule34" not found'));
    expect(f.kind).toBe('missing');
    expect(f.message).toMatch(/no longer registered/i);
  });

  it('5xx is a server failure: retry advice first, daemon detail in parentheses', () => {
    const f = classifyPluginSaveFailure(new ApiError(500, 'secret store: keyring is locked'));
    expect(f.kind).toBe('server');
    expect(f.message).toMatch(/try again/i);
    expect(f.message).toContain('(secret store: keyring is locked)');
    expect(f.message).not.toMatch(/range|min\/max/i);
  });

  it('5xx on a secret setting keeps the advice and drops the detail', () => {
    const f = classifyPluginSaveFailure(new ApiError(500, 'secret store: wrote "sk-live-abc123"'), true);
    expect(f.kind).toBe('server');
    expect(f.message).not.toContain('sk-live-abc123');
    expect(f.message).toBe("The daemon couldn't save that setting. Try again in a moment.");
  });

  it('5xx with an empty body drops the empty parentheses', () => {
    const f = classifyPluginSaveFailure(new ApiError(503, ''));
    expect(f.message).toBe("The daemon couldn't save that setting. Try again in a moment.");
  });
});
