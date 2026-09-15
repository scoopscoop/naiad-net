import { describe, it, expect, vi, beforeEach } from 'vitest';
import { tick } from 'svelte';
import { render, screen, fireEvent, within } from '@testing-library/svelte';
import PluginSettingsForm from './PluginSettingsForm.svelte';
import * as api from '../lib/api';
import { ApiError } from '../lib/api';
import type { PluginConfigResponse } from '../lib/types';

vi.mock('../lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof api>();
  return {
    ...actual,
    pluginConfig: vi.fn(),
    setPluginConfig: vi.fn(),
  };
});

const FIXTURE_SETTINGS = [
  {
    key: 'api_key',
    type: 'string',
    secret: true,
    runtime: false,
    required: true,
    description: 'API key for authentication',
    value: 'k123',
    is_default: false,
  },
  {
    key: 'rate_limit_per_min',
    type: 'int',
    secret: false,
    runtime: true,
    required: false,
    description: 'Max requests per minute',
    min: 1,
    max: 60,
    value: '55',
    is_default: true,
  },
  {
    key: 'verbose',
    type: 'bool',
    secret: false,
    runtime: false,
    required: false,
    description: 'Enable verbose logging',
    value: 'false',
    is_default: false,
  },
  {
    key: 'mode',
    type: 'enum',
    secret: false,
    runtime: false,
    required: false,
    description: 'Operating mode',
    values: ['a', 'b'],
    value: 'a',
    is_default: false,
  },
];

const FIXTURE_CONFIG = {
  plugin_id: 'rule34',
  settings: FIXTURE_SETTINGS,
};

/** Get the .setting-row container that wraps a given labelled control. */
function rowFor(labelText: string): HTMLElement {
  return screen.getByLabelText(labelText).closest('.setting-row') as HTMLElement;
}

describe('PluginSettingsForm', () => {
  beforeEach(() => {
    vi.mocked(api.pluginConfig).mockReset();
    vi.mocked(api.setPluginConfig).mockReset();
    vi.mocked(api.pluginConfig).mockResolvedValue(FIXTURE_CONFIG);
    vi.mocked(api.setPluginConfig).mockResolvedValue(undefined);
  });

  it('fetches pluginConfig on mount and renders one row per setting', async () => {
    render(PluginSettingsForm, { pluginId: 'rule34' });
    expect(api.pluginConfig).toHaveBeenCalledWith('rule34');
    // All four settings should be rendered
    expect(await screen.findByLabelText('api_key')).toBeInTheDocument();
    expect(screen.getByLabelText('rate_limit_per_min')).toBeInTheDocument();
    expect(screen.getByLabelText('verbose')).toBeInTheDocument();
    expect(screen.getByLabelText('mode')).toBeInTheDocument();
  });

  it('per-type controls render correctly', async () => {
    render(PluginSettingsForm, { pluginId: 'rule34' });

    // string → text input
    const apiKeyInput = await screen.findByLabelText('api_key');
    expect(apiKeyInput.tagName).toBe('INPUT');
    expect(apiKeyInput).toHaveAttribute('type', 'text');

    // int → number input with min/max
    const rateInput = screen.getByLabelText('rate_limit_per_min');
    expect(rateInput.tagName).toBe('INPUT');
    expect(rateInput).toHaveAttribute('type', 'number');
    expect(rateInput).toHaveAttribute('min', '1');
    expect(rateInput).toHaveAttribute('max', '60');

    // bool → checkbox
    const verboseInput = screen.getByLabelText('verbose');
    expect(verboseInput.tagName).toBe('INPUT');
    expect(verboseInput).toHaveAttribute('type', 'checkbox');

    // enum → select with options a, b
    const modeSelect = screen.getByLabelText('mode');
    expect(modeSelect.tagName).toBe('SELECT');
    const options = modeSelect.querySelectorAll('option');
    expect(options).toHaveLength(2);
    expect(options[0]).toHaveValue('a');
    expect(options[1]).toHaveValue('b');
  });

  it('secret renders as plain text input prefilled with value, not password type', async () => {
    render(PluginSettingsForm, { pluginId: 'rule34' });
    const apiKeyInput = await screen.findByLabelText('api_key');
    expect(apiKeyInput).toHaveAttribute('type', 'text');
    expect(apiKeyInput).not.toHaveAttribute('type', 'password');
    expect(apiKeyInput).toHaveValue('k123');
  });

  it('required-with-null-value shows a required marker; required-with-value does not', async () => {
    vi.mocked(api.pluginConfig).mockResolvedValueOnce({
      plugin_id: 'rule34',
      settings: [
        {
          key: 'api_key',
          type: 'string',
          secret: true,
          runtime: false,
          required: true,
          description: 'API key',
          value: null,
          is_default: false,
        },
        {
          key: 'other',
          type: 'string',
          secret: false,
          runtime: false,
          required: true,
          description: 'Other required with value',
          value: 'set',
          is_default: false,
        },
      ],
    });

    render(PluginSettingsForm, { pluginId: 'rule34' });
    await screen.findByLabelText('api_key');

    // Only the null-value required field shows a "required" marker
    const requiredMarkers = screen.getAllByText('required');
    expect(requiredMarkers).toHaveLength(1);
  });

  it('Save disabled until edit; editing enables; reverting to original disables again', async () => {
    render(PluginSettingsForm, { pluginId: 'rule34' });
    await screen.findByLabelText('rate_limit_per_min');

    const rateInput = screen.getByLabelText('rate_limit_per_min');
    const saveBtn = within(rowFor('rate_limit_per_min')).getByRole('button', { name: 'Save' });

    // Initially disabled (no edit)
    expect(saveBtn).toBeDisabled();

    // Edit the value
    await fireEvent.input(rateInput, { target: { value: '30' } });
    expect(saveBtn).not.toBeDisabled();

    // Revert back to original
    await fireEvent.input(rateInput, { target: { value: '55' } });
    expect(saveBtn).toBeDisabled();
  });

  it('Save flow: edit rate_limit, click Save → setPluginConfig then pluginConfig called again', async () => {
    const refreshedConfig = {
      plugin_id: 'rule34',
      settings: FIXTURE_SETTINGS.map((s) =>
        s.key === 'rate_limit_per_min' ? { ...s, value: '30', is_default: false } : s,
      ),
    };
    // First call: mount fetch; second call: after save re-fetch
    vi.mocked(api.pluginConfig)
      .mockResolvedValueOnce(FIXTURE_CONFIG)
      .mockResolvedValueOnce(refreshedConfig);

    const onsaved = vi.fn();
    render(PluginSettingsForm, { pluginId: 'rule34', onsaved });
    await screen.findByLabelText('rate_limit_per_min');

    const rateInput = screen.getByLabelText('rate_limit_per_min');
    await fireEvent.input(rateInput, { target: { value: '30' } });

    const saveBtn = within(rowFor('rate_limit_per_min')).getByRole('button', { name: 'Save' });
    await fireEvent.click(saveBtn);

    await vi.waitFor(() => {
      expect(api.setPluginConfig).toHaveBeenCalledWith('rule34', 'rate_limit_per_min', '30');
      expect(api.pluginConfig).toHaveBeenCalledTimes(2);
    });
    expect(onsaved).toHaveBeenCalled();
  });

  it('rejected save shows the daemon explanation under the row and keeps the draft', async () => {
    vi.mocked(api.setPluginConfig).mockRejectedValueOnce(
      new ApiError(400, 'setting "rate_limit_per_min": value 5000 exceeds maximum 60'),
    );

    render(PluginSettingsForm, { pluginId: 'rule34' });
    await screen.findByLabelText('rate_limit_per_min');

    const rateInput = screen.getByLabelText('rate_limit_per_min');
    await fireEvent.input(rateInput, { target: { value: '5000' } });

    const saveBtn = within(rowFor('rate_limit_per_min')).getByRole('button', { name: 'Save' });
    await fireEvent.click(saveBtn);

    // #312: the daemon's own words, not a blanket min/max sentence.
    expect(
      await screen.findByText(/value 5000 exceeds maximum 60/),
    ).toBeInTheDocument();

    // Draft is kept (the input still shows 5000)
    expect(rateInput).toHaveValue(5000);

    // Only one pluginConfig call (mount), no re-fetch after failure
    expect(api.pluginConfig).toHaveBeenCalledTimes(1);
  });

  it('empty settings shows "no configurable settings" caption', async () => {
    vi.mocked(api.pluginConfig).mockResolvedValueOnce({
      plugin_id: 'rule34',
      settings: [],
    });

    render(PluginSettingsForm, { pluginId: 'rule34' });
    expect(
      await screen.findByText('This plugin has no configurable settings.'),
    ).toBeInTheDocument();
  });

  it('fetch failure shows an error line', async () => {
    vi.mocked(api.pluginConfig).mockRejectedValueOnce(new Error('could not reach daemon'));

    render(PluginSettingsForm, { pluginId: 'rule34' });
    expect(
      await screen.findByText("Couldn't load this plugin's settings. Check the daemon is running, then try again."),
    ).toBeInTheDocument();
  });

  // New test: documents fix #1 — saving one row must not clobber edits on other rows
  it('editing row A then saving row B leaves row A draft intact', async () => {
    const refreshedConfig = {
      plugin_id: 'rule34',
      settings: FIXTURE_SETTINGS.map((s) =>
        s.key === 'rate_limit_per_min' ? { ...s, value: '30', is_default: false } : s,
      ),
    };
    vi.mocked(api.pluginConfig)
      .mockResolvedValueOnce(FIXTURE_CONFIG)
      .mockResolvedValueOnce(refreshedConfig);

    render(PluginSettingsForm, { pluginId: 'rule34' });
    await screen.findByLabelText('api_key');

    // Edit api_key (row A)
    const apiKeyInput = screen.getByLabelText('api_key') as HTMLInputElement;
    await fireEvent.input(apiKeyInput, { target: { value: 'newkey' } });
    expect(apiKeyInput).toHaveValue('newkey');

    // Edit and save rate_limit_per_min (row B)
    const rateInput = screen.getByLabelText('rate_limit_per_min');
    await fireEvent.input(rateInput, { target: { value: '30' } });
    const rateSaveBtn = within(rowFor('rate_limit_per_min')).getByRole('button', { name: 'Save' });
    await fireEvent.click(rateSaveBtn);

    await vi.waitFor(() => {
      expect(api.setPluginConfig).toHaveBeenCalledWith('rule34', 'rate_limit_per_min', '30');
    });

    // Row A's draft must still be the user's edit, not wiped back to 'k123'
    expect(apiKeyInput).toHaveValue('newkey');
  });

  // New test: bool checkbox toggle → save posts 'true'/'false' string
  it('bool checkbox toggle → save flow writes "true"/"false" string', async () => {
    const refreshedConfig = {
      plugin_id: 'rule34',
      settings: FIXTURE_SETTINGS.map((s) =>
        s.key === 'verbose' ? { ...s, value: 'true' } : s,
      ),
    };
    vi.mocked(api.pluginConfig)
      .mockResolvedValueOnce(FIXTURE_CONFIG)
      .mockResolvedValueOnce(refreshedConfig);

    render(PluginSettingsForm, { pluginId: 'rule34' });
    await screen.findByLabelText('verbose');

    const checkbox = screen.getByLabelText('verbose') as HTMLInputElement;
    const saveBtn = within(rowFor('verbose')).getByRole('button', { name: 'Save' });

    // Initially unchecked (value 'false') → Save disabled
    expect(checkbox.checked).toBe(false);
    expect(saveBtn).toBeDisabled();

    // Toggle on → dirty → Save enabled
    await fireEvent.change(checkbox, { target: { checked: true } });
    expect(saveBtn).not.toBeDisabled();

    // Click Save → posts 'true', then re-fetches
    await fireEvent.click(saveBtn);

    await vi.waitFor(() => {
      expect(api.setPluginConfig).toHaveBeenCalledWith('rule34', 'verbose', 'true');
      expect(api.pluginConfig).toHaveBeenCalledTimes(2);
    });
  });

  // Regression: pluginId prop change must re-fetch and swap rows
  it('pluginId prop change fetches new config and swaps displayed rows', async () => {
    const configA = {
      plugin_id: 'pluginA',
      settings: [
        {
          key: 'a_setting',
          type: 'string',
          secret: false,
          runtime: false,
          required: false,
          description: 'Setting A',
          value: 'val_a',
          is_default: false,
        },
      ],
    };
    const configB = {
      plugin_id: 'pluginB',
      settings: [
        {
          key: 'b_setting',
          type: 'string',
          secret: false,
          runtime: false,
          required: false,
          description: 'Setting B',
          value: 'val_b',
          is_default: false,
        },
      ],
    };
    vi.mocked(api.pluginConfig)
      .mockResolvedValueOnce(configA)
      .mockResolvedValueOnce(configB);

    const { rerender } = render(PluginSettingsForm, { pluginId: 'pluginA' });
    expect(await screen.findByLabelText('a_setting')).toBeInTheDocument();

    await rerender({ pluginId: 'pluginB' });
    expect(await screen.findByLabelText('b_setting')).toBeInTheDocument();
    expect(screen.queryByLabelText('a_setting')).not.toBeInTheDocument();

    expect(api.pluginConfig).toHaveBeenCalledWith('pluginA');
    expect(api.pluginConfig).toHaveBeenCalledWith('pluginB');
  });

  // Race: stale response for old pluginId must not overwrite new plugin config
  it('stale response for old pluginId does not overwrite the new plugin config', async () => {
    let resolveOld!: (v: unknown) => void;
    const oldPending = new Promise((r) => {
      resolveOld = r;
    });

    const configA = {
      plugin_id: 'pluginA',
      settings: [
        {
          key: 'a_setting',
          type: 'string',
          secret: false,
          runtime: false,
          required: false,
          description: 'Setting A',
          value: 'stale_value',
          is_default: false,
        },
      ],
    };
    const configB = {
      plugin_id: 'pluginB',
      settings: [
        {
          key: 'b_setting',
          type: 'string',
          secret: false,
          runtime: false,
          required: false,
          description: 'Setting B',
          value: 'fresh_value',
          is_default: false,
        },
      ],
    };

    // First call (pluginA) hangs; second call (pluginB) resolves immediately.
    vi.mocked(api.pluginConfig)
      .mockReturnValueOnce(oldPending as Promise<typeof configA>)
      .mockResolvedValueOnce(configB);

    const { rerender } = render(PluginSettingsForm, { pluginId: 'pluginA' });

    // Switch to pluginB before pluginA's fetch resolves
    await rerender({ pluginId: 'pluginB' });

    // pluginB's rows appear
    expect(await screen.findByLabelText('b_setting')).toBeInTheDocument();
    expect(screen.queryByLabelText('a_setting')).not.toBeInTheDocument();

    // Now the stale pluginA response arrives
    resolveOld(configA);
    await tick();
    await tick();

    // pluginB's rows must still be shown — the stale response is ignored
    expect(screen.queryByLabelText('a_setting')).not.toBeInTheDocument();
    expect(screen.getByLabelText('b_setting')).toBeInTheDocument();
  });

  // A2: a loading line is shown while the config fetch is in flight
  it('shows a loading status line until the config fetch resolves', async () => {
    let resolveCfg!: (v: unknown) => void;
    const pending = new Promise((r) => {
      resolveCfg = r;
    });
    vi.mocked(api.pluginConfig).mockReturnValueOnce(pending as Promise<typeof FIXTURE_CONFIG>);

    render(PluginSettingsForm, { pluginId: 'rule34' });

    // While in flight: a role="status" loading line, no rows yet.
    const status = await screen.findByRole('status');
    expect(status).toHaveTextContent('Loading settings…');
    expect(screen.queryByLabelText('api_key')).not.toBeInTheDocument();

    // Resolve → rows replace the loading line.
    resolveCfg(FIXTURE_CONFIG);
    expect(await screen.findByLabelText('api_key')).toBeInTheDocument();
    expect(screen.queryByText('Loading settings…')).not.toBeInTheDocument();
  });

  // A4: the Save button flips to "Saving…" while the write is in flight
  it('Save button shows "Saving…" while the write is in flight, then reverts', async () => {
    let resolveSave!: () => void;
    vi.mocked(api.setPluginConfig).mockReturnValueOnce(
      new Promise<void>((r) => {
        resolveSave = r;
      }),
    );

    render(PluginSettingsForm, { pluginId: 'rule34' });
    await screen.findByLabelText('rate_limit_per_min');

    const rateInput = screen.getByLabelText('rate_limit_per_min');
    await fireEvent.input(rateInput, { target: { value: '30' } });

    const saveBtn = within(rowFor('rate_limit_per_min')).getByRole('button');
    await fireEvent.click(saveBtn);

    // In flight: label is "Saving…" and the button is disabled.
    expect(saveBtn).toHaveTextContent('Saving…');
    expect(saveBtn).toBeDisabled();

    resolveSave();
    await vi.waitFor(() => {
      expect(saveBtn).not.toHaveTextContent('Saving…');
    });
  });

  // A3: a successful save surfaces a "saved" marker that clears on next edit
  it('shows a "saved" marker after a successful save; it clears when the row is edited again', async () => {
    const refreshedConfig = {
      plugin_id: 'rule34',
      settings: FIXTURE_SETTINGS.map((s) =>
        s.key === 'rate_limit_per_min' ? { ...s, value: '30', is_default: false } : s,
      ),
    };
    vi.mocked(api.pluginConfig)
      .mockResolvedValueOnce(FIXTURE_CONFIG)
      .mockResolvedValueOnce(refreshedConfig);

    render(PluginSettingsForm, { pluginId: 'rule34' });
    await screen.findByLabelText('rate_limit_per_min');

    const rateInput = screen.getByLabelText('rate_limit_per_min');
    await fireEvent.input(rateInput, { target: { value: '30' } });
    await fireEvent.click(within(rowFor('rate_limit_per_min')).getByRole('button'));

    // "saved" marker appears in this row after the write completes.
    await vi.waitFor(() => {
      expect(within(rowFor('rate_limit_per_min')).getByText('saved')).toBeInTheDocument();
    });

    // Editing the row again (making it dirty) removes the marker.
    await fireEvent.input(rateInput, { target: { value: '31' } });
    expect(within(rowFor('rate_limit_per_min')).queryByText('saved')).not.toBeInTheDocument();
  });

  // A5: a required-and-unset field that also resolves to null (is_default) must
  // not show both "required" and "default" — the default marker is suppressed.
  it('required-with-null-value suppresses the contradictory "default" marker', async () => {
    vi.mocked(api.pluginConfig).mockResolvedValueOnce({
      plugin_id: 'rule34',
      settings: [
        {
          key: 'api_key',
          type: 'string',
          secret: true,
          runtime: false,
          required: true,
          description: 'API key',
          value: null,
          is_default: true,
        },
      ],
    });

    render(PluginSettingsForm, { pluginId: 'rule34' });
    await screen.findByLabelText('api_key');

    expect(screen.getByText('required')).toBeInTheDocument();
    expect(screen.queryByText('default')).not.toBeInTheDocument();
  });

  // A8: an int draft outside the manifest min/max is flagged and blocks Save
  // before any setPluginConfig round-trip; returning to range clears it.
  it('out-of-range int shows a hint and disables Save; back in range re-enables', async () => {
    render(PluginSettingsForm, { pluginId: 'rule34' });
    await screen.findByLabelText('rate_limit_per_min');

    const rateInput = screen.getByLabelText('rate_limit_per_min'); // min 1, max 60
    const saveBtn = within(rowFor('rate_limit_per_min')).getByRole('button', { name: 'Save' });

    // Above max → hint shown, input flagged invalid, Save blocked.
    await fireEvent.input(rateInput, { target: { value: '999' } });
    expect(within(rowFor('rate_limit_per_min')).getByText('Must be at most 60')).toBeInTheDocument();
    expect(rateInput).toHaveAttribute('aria-invalid', 'true');
    expect(saveBtn).toBeDisabled();

    // Below min → the min-side message, still blocked.
    await fireEvent.input(rateInput, { target: { value: '0' } });
    expect(within(rowFor('rate_limit_per_min')).getByText('Must be at least 1')).toBeInTheDocument();
    expect(saveBtn).toBeDisabled();

    // Back within range → hint clears, Save enabled, no round-trip happened.
    await fireEvent.input(rateInput, { target: { value: '30' } });
    expect(within(rowFor('rate_limit_per_min')).queryByText(/Must be/)).not.toBeInTheDocument();
    expect(rateInput).toHaveAttribute('aria-invalid', 'false');
    expect(saveBtn).not.toBeDisabled();
    expect(api.setPluginConfig).not.toHaveBeenCalled();
  });

  // A8: a non-integer int draft is caught client-side (server stays authoritative).
  it('non-integer int draft is flagged as not a whole number and blocks Save', async () => {
    render(PluginSettingsForm, { pluginId: 'rule34' });
    await screen.findByLabelText('rate_limit_per_min');

    const rateInput = screen.getByLabelText('rate_limit_per_min');
    const saveBtn = within(rowFor('rate_limit_per_min')).getByRole('button', { name: 'Save' });

    await fireEvent.input(rateInput, { target: { value: '3.5' } });
    expect(
      within(rowFor('rate_limit_per_min')).getByText('Must be a whole number'),
    ).toBeInTheDocument();
    expect(saveBtn).toBeDisabled();
  });

  // New test: enum select change → save flow
  it('enum select change → save flow writes the selected value', async () => {
    const refreshedConfig = {
      plugin_id: 'rule34',
      settings: FIXTURE_SETTINGS.map((s) =>
        s.key === 'mode' ? { ...s, value: 'b' } : s,
      ),
    };
    vi.mocked(api.pluginConfig)
      .mockResolvedValueOnce(FIXTURE_CONFIG)
      .mockResolvedValueOnce(refreshedConfig);

    render(PluginSettingsForm, { pluginId: 'rule34' });
    await screen.findByLabelText('mode');

    const modeSelect = screen.getByLabelText('mode');
    const saveBtn = within(rowFor('mode')).getByRole('button', { name: 'Save' });

    // Initial value 'a' → Save disabled
    expect(saveBtn).toBeDisabled();

    // Change to 'b' → dirty → Save enabled
    await fireEvent.change(modeSelect, { target: { value: 'b' } });
    expect(saveBtn).not.toBeDisabled();

    // Click Save → posts 'b', then re-fetches
    await fireEvent.click(saveBtn);

    await vi.waitFor(() => {
      expect(api.setPluginConfig).toHaveBeenCalledWith('rule34', 'mode', 'b');
      expect(api.pluginConfig).toHaveBeenCalledTimes(2);
    });
  });

  // A1: saving a setting on a broken (failed/quarantined) plugin does NOT
  // re-spawn it, so the card stays red. Surface a recovery note explaining the
  // fix takes effect on reload, with a Reload action, so the user does not read
  // the stale red state as "my fix didn't take".
  it('shows a recovery note + Reload after saving a failed plugin', async () => {
    const onreload = vi.fn();
    render(PluginSettingsForm, { pluginId: 'rule34', pluginState: 'failed', onreload });
    await screen.findByLabelText('rate_limit_per_min');

    // No note before any save.
    expect(screen.queryByText(/keeps its old state until it re-spawns/)).not.toBeInTheDocument();

    const rateInput = screen.getByLabelText('rate_limit_per_min');
    await fireEvent.input(rateInput, { target: { value: '30' } });
    await fireEvent.click(within(rowFor('rate_limit_per_min')).getByRole('button', { name: 'Save' }));

    // Recovery note appears, names the broken state, and offers a Reload action.
    await vi.waitFor(() => {
      expect(screen.getByText(/keeps its old state until it re-spawns/)).toBeInTheDocument();
    });
    const note = screen.getByText(/keeps its old state until it re-spawns/).closest('.recovery-note') as HTMLElement;
    expect(within(note).getByText('failed')).toBeInTheDocument();

    const reloadBtn = within(note).getByRole('button', { name: 'Reload' });
    await fireEvent.click(reloadBtn);
    expect(onreload).toHaveBeenCalledTimes(1);
  });

  // A1: a live plugin never shows the recovery note (there is nothing to
  // re-spawn), so a normal save stays quiet apart from the per-row "saved" marker.
  it('does not show the recovery note when the plugin is live', async () => {
    render(PluginSettingsForm, { pluginId: 'rule34', pluginState: 'live', onreload: vi.fn() });
    await screen.findByLabelText('rate_limit_per_min');

    const rateInput = screen.getByLabelText('rate_limit_per_min');
    await fireEvent.input(rateInput, { target: { value: '30' } });
    await fireEvent.click(within(rowFor('rate_limit_per_min')).getByRole('button', { name: 'Save' }));

    await vi.waitFor(() => {
      expect(within(rowFor('rate_limit_per_min')).getByText('saved')).toBeInTheDocument();
    });
    expect(screen.queryByText(/keeps its old state until it re-spawns/)).not.toBeInTheDocument();
  });

  // B15: the recovery note is latched on a successful save-while-broken, but its
  // text reads the LIVE pluginState. If the plugin later re-spawns healthy (the
  // inline Reload succeeds, or an unrelated respawn flips the prop), the note
  // must vanish — otherwise it contradicts itself ("currently live … keeps its
  // old state until it re-spawns"). Gate the note on the live broken state.
  it('clears the recovery note once the plugin re-spawns healthy', async () => {
    const { rerender } = render(PluginSettingsForm, {
      pluginId: 'rule34',
      pluginState: 'failed',
      onreload: vi.fn(),
    });
    await screen.findByLabelText('rate_limit_per_min');

    // Save the fix while broken → note appears naming the broken state.
    await fireEvent.input(screen.getByLabelText('rate_limit_per_min'), { target: { value: '30' } });
    await fireEvent.click(within(rowFor('rate_limit_per_min')).getByRole('button', { name: 'Save' }));
    await vi.waitFor(() => {
      expect(screen.getByText(/keeps its old state until it re-spawns/)).toBeInTheDocument();
    });

    // Plugin re-spawns healthy: the prop flips to 'live'. The stale note (which
    // would now say "currently live … until it re-spawns") must disappear.
    await rerender({ pluginId: 'rule34', pluginState: 'live', onreload: vi.fn() });
    await tick();
    expect(screen.queryByText(/keeps its old state until it re-spawns/)).not.toBeInTheDocument();
    // The settings rows are untouched — only the stale note went away.
    expect(screen.getByLabelText('rate_limit_per_min')).toBeInTheDocument();
  });
});

// #312: every save rejection used to read "That value is out of range. Check
// the min/max shown below the field." — advice that cannot resolve a dead
// daemon, and that names bounds a string setting does not have.
describe('PluginSettingsForm save-failure copy (#312)', () => {
  const CONFIG = {
    plugin_id: 'rule34',
    settings: [
      {
        key: 'user_agent',
        type: 'string',
        secret: false,
        runtime: false,
        required: false,
        description: 'Sent on every request',
        value: 'naiad/1.0',
        is_default: false,
      },
      {
        key: 'api_key',
        type: 'string',
        secret: true,
        runtime: false,
        required: true,
        description: 'API key',
        value: 'k123',
        is_default: false,
      },
    ],
  };

  beforeEach(() => {
    vi.mocked(api.pluginConfig).mockReset();
    vi.mocked(api.setPluginConfig).mockReset();
    vi.mocked(api.pluginConfig).mockResolvedValue(CONFIG);
  });

  /** Render, edit `key` to `value`, click its Save. */
  async function editAndSave(key: string, value: string) {
    const input = await screen.findByLabelText(key);
    await fireEvent.input(input, { target: { value } });
    await fireEvent.click(within(rowFor(key)).getByRole('button', { name: 'Save' }));
    return input;
  }

  it('a string setting saved while the daemon is down reports connectivity, not a range', async () => {
    // What fetch throws when nothing is listening — never an ApiError.
    vi.mocked(api.setPluginConfig).mockRejectedValueOnce(new TypeError('Failed to fetch'));
    render(PluginSettingsForm, { pluginId: 'rule34' });

    const input = await editAndSave('user_agent', 'naiad/2.0');

    const err = await screen.findByText(/Couldn't reach the daemon/);
    expect(err).toBeInTheDocument();
    expect(err.textContent).not.toMatch(/range|min\/max/i);
    // The draft survives, and the row is still dirty so Save is live again.
    expect(input).toHaveValue('naiad/2.0');
    expect(within(rowFor('user_agent')).getByRole('button', { name: 'Save' })).toBeEnabled();
  });

  it('the retry after a connection failure goes through and clears the error', async () => {
    vi.mocked(api.setPluginConfig)
      .mockRejectedValueOnce(new TypeError('Failed to fetch'))
      .mockResolvedValueOnce(undefined);
    render(PluginSettingsForm, { pluginId: 'rule34' });

    await editAndSave('user_agent', 'naiad/2.0');
    await screen.findByText(/Couldn't reach the daemon/);

    await fireEvent.click(within(rowFor('user_agent')).getByRole('button', { name: 'Save' }));

    await vi.waitFor(() => expect(screen.queryByText(/Couldn't reach the daemon/)).toBeNull());
    expect(api.setPluginConfig).toHaveBeenNthCalledWith(2, 'rule34', 'user_agent', 'naiad/2.0');
  });

  it('a generic server failure asks for a retry and quotes the daemon detail', async () => {
    vi.mocked(api.setPluginConfig).mockRejectedValueOnce(
      new ApiError(500, 'db: database is locked'),
    );
    render(PluginSettingsForm, { pluginId: 'rule34' });

    await editAndSave('user_agent', 'naiad/2.0');

    const err = await screen.findByText(/couldn't save that setting/i);
    expect(err.textContent).toContain('(db: database is locked)');
    expect(err.textContent).not.toMatch(/range|min\/max/i);
  });

  it('a rejected secret never shows the daemon body', async () => {
    vi.mocked(api.setPluginConfig).mockRejectedValueOnce(
      new ApiError(400, 'invalid value "sk-live-abc123"'),
    );
    render(PluginSettingsForm, { pluginId: 'rule34' });

    await editAndSave('api_key', 'sk-live-abc123');

    const err = await screen.findByText(/rejected that value/);
    expect(err.textContent).not.toContain('sk-live-abc123');
  });
});

// #310: the fields stay editable while a save is in flight, so the user can
// type past their own request. The post-save refresh used to reseed the draft
// unconditionally, replacing whatever they had typed with the value the server
// had just stored — a silent edit loss with no error and a "saved" marker on it.
describe('PluginSettingsForm in-flight edits (#310)', () => {
  const BASE: PluginConfigResponse = {
    plugin_id: 'rule34',
    settings: [
      {
        key: 'user_agent',
        type: 'string',
        secret: false,
        runtime: false,
        required: false,
        description: 'Sent on every request',
        value: 'naiad/1.0',
        is_default: false,
      },
      {
        key: 'rate_limit_per_min',
        type: 'int',
        secret: false,
        runtime: true,
        required: false,
        description: 'Max requests per minute',
        min: 1,
        max: 60,
        value: '55',
        is_default: false,
      },
    ],
  };

  /** BASE with the given keys' server values replaced. */
  function serverWith(values: Record<string, string>): PluginConfigResponse {
    return {
      plugin_id: 'rule34',
      settings: BASE.settings.map((s) =>
        values[s.key] != null ? { ...s, value: values[s.key] } : s,
      ),
    };
  }

  /** A promise plus its resolver, for holding a response open mid-test. */
  function deferred<T>() {
    let resolve!: (v: T) => void;
    const promise = new Promise<T>((r) => {
      resolve = r;
    });
    return { promise, resolve };
  }

  beforeEach(() => {
    vi.mocked(api.pluginConfig).mockReset();
    vi.mocked(api.setPluginConfig).mockReset();
    vi.mocked(api.pluginConfig).mockResolvedValue(BASE);
    vi.mocked(api.setPluginConfig).mockResolvedValue(undefined);
  });

  it('typing while the POST is in flight keeps the newer draft, dirty and saveable', async () => {
    const post = deferred<void>();
    vi.mocked(api.setPluginConfig).mockReturnValueOnce(post.promise);
    // The refresh reports what the POST actually stored: 'naiad/2.0'.
    vi.mocked(api.pluginConfig)
      .mockResolvedValueOnce(BASE)
      .mockResolvedValueOnce(serverWith({ user_agent: 'naiad/2.0' }));

    render(PluginSettingsForm, { pluginId: 'rule34' });
    const input = (await screen.findByLabelText('user_agent')) as HTMLInputElement;

    await fireEvent.input(input, { target: { value: 'naiad/2.0' } });
    await fireEvent.click(within(rowFor('user_agent')).getByRole('button', { name: 'Save' }));

    // The field is still editable while the write is in flight — type past it.
    await fireEvent.input(input, { target: { value: 'naiad/3.0' } });

    post.resolve();
    // Wait out the whole write: POST, re-read, and the reset of the row's
    // in-flight flag (the button drops its "Saving…" label).
    await vi.waitFor(() => {
      expect(api.pluginConfig).toHaveBeenCalledTimes(2);
      expect(within(rowFor('user_agent')).getByRole('button', { name: 'Save' })).toBeInTheDocument();
    });

    // The newer edit survives, stays dirty against the stored 'naiad/2.0', and
    // Save is live so it can be sent in turn.
    expect(input).toHaveValue('naiad/3.0');
    expect(within(rowFor('user_agent')).getByRole('button', { name: 'Save' })).toBeEnabled();
    // Nothing may claim the on-screen text was saved.
    expect(within(rowFor('user_agent')).queryByText('saved')).not.toBeInTheDocument();
  });

  it('typing while the refresh is in flight keeps the newer draft', async () => {
    // POST resolves immediately; the re-read is what lands late here.
    const refresh = deferred<PluginConfigResponse>();
    vi.mocked(api.pluginConfig)
      .mockResolvedValueOnce(BASE)
      .mockReturnValueOnce(refresh.promise);

    render(PluginSettingsForm, { pluginId: 'rule34' });
    const input = (await screen.findByLabelText('user_agent')) as HTMLInputElement;

    await fireEvent.input(input, { target: { value: 'naiad/2.0' } });
    await fireEvent.click(within(rowFor('user_agent')).getByRole('button', { name: 'Save' }));
    await vi.waitFor(() => expect(api.pluginConfig).toHaveBeenCalledTimes(2));

    await fireEvent.input(input, { target: { value: 'naiad/3.0' } });

    refresh.resolve(serverWith({ user_agent: 'naiad/2.0' }));
    // The row leaves its in-flight state only once the refresh has been folded
    // in, so waiting for the button's label is waiting for the reseed decision.
    await vi.waitFor(() => {
      expect(within(rowFor('user_agent')).getByRole('button', { name: 'Save' })).toBeInTheDocument();
    });

    expect(input).toHaveValue('naiad/3.0');
    expect(within(rowFor('user_agent')).getByRole('button', { name: 'Save' })).toBeEnabled();
  });

  it('an untouched draft still takes the canonical stored value and shows "saved"', async () => {
    // The daemon normalises what it stores (here: trims); a draft the user has
    // not touched since submitting must adopt that canonical form.
    vi.mocked(api.pluginConfig)
      .mockResolvedValueOnce(BASE)
      .mockResolvedValueOnce(serverWith({ user_agent: 'naiad/2.0' }));

    render(PluginSettingsForm, { pluginId: 'rule34' });
    const input = (await screen.findByLabelText('user_agent')) as HTMLInputElement;

    await fireEvent.input(input, { target: { value: 'naiad/2.0  ' } });
    await fireEvent.click(within(rowFor('user_agent')).getByRole('button', { name: 'Save' }));

    await vi.waitFor(() => {
      expect(within(rowFor('user_agent')).getByText('saved')).toBeInTheDocument();
    });
    expect(api.setPluginConfig).toHaveBeenCalledWith('rule34', 'user_agent', 'naiad/2.0  ');
    expect(input).toHaveValue('naiad/2.0');
    expect(within(rowFor('user_agent')).getByRole('button', { name: 'Save' })).toBeDisabled();
  });

  it('a late refresh from one row does not undo another row that saved after it', async () => {
    // Two saves overlap. The first row's re-read was issued before the second
    // row's write landed, so it carries that row's OLD value; arriving last, it
    // used to flip the just-saved row back to dirty and drop its "saved" marker.
    const slowRefresh = deferred<PluginConfigResponse>();
    vi.mocked(api.pluginConfig)
      .mockResolvedValueOnce(BASE)
      .mockReturnValueOnce(slowRefresh.promise)
      .mockResolvedValueOnce(serverWith({ user_agent: 'naiad/2.0', rate_limit_per_min: '30' }));

    render(PluginSettingsForm, { pluginId: 'rule34' });
    const uaInput = await screen.findByLabelText('user_agent');

    await fireEvent.input(uaInput, { target: { value: 'naiad/2.0' } });
    await fireEvent.click(within(rowFor('user_agent')).getByRole('button', { name: 'Save' }));
    await vi.waitFor(() => expect(api.pluginConfig).toHaveBeenCalledTimes(2));

    const rateInput = screen.getByLabelText('rate_limit_per_min');
    await fireEvent.input(rateInput, { target: { value: '30' } });
    await fireEvent.click(within(rowFor('rate_limit_per_min')).getByRole('button', { name: 'Save' }));
    await vi.waitFor(() => {
      expect(within(rowFor('rate_limit_per_min')).getByText('saved')).toBeInTheDocument();
    });

    // Now the first row's stale re-read finally arrives (rate still 55).
    slowRefresh.resolve(serverWith({ user_agent: 'naiad/2.0' }));
    // Await the same promise so our assertions queue behind the component's
    // own continuation — otherwise this passes without the stale read landing.
    await slowRefresh.promise;
    await tick();
    await tick();

    expect(rateInput).toHaveValue(30);
    expect(within(rowFor('rate_limit_per_min')).getByText('saved')).toBeInTheDocument();
    expect(
      within(rowFor('rate_limit_per_min')).getByRole('button', { name: 'Save' }),
    ).toBeDisabled();
  });

  it('a save refresh that lands after a plugin switch touches nothing', async () => {
    const otherConfig: PluginConfigResponse = {
      plugin_id: 'e621',
      settings: [
        {
          key: 'user_agent',
          type: 'string',
          secret: false,
          runtime: false,
          required: false,
          description: 'Sent on every request',
          value: 'e621-agent',
          is_default: false,
        },
      ],
    };
    const slowRefresh = deferred<PluginConfigResponse>();
    vi.mocked(api.pluginConfig)
      .mockResolvedValueOnce(BASE)
      .mockReturnValueOnce(slowRefresh.promise)
      .mockResolvedValueOnce(otherConfig);

    const { rerender } = render(PluginSettingsForm, { pluginId: 'rule34' });
    const input = await screen.findByLabelText('user_agent');

    await fireEvent.input(input, { target: { value: 'naiad/2.0' } });
    await fireEvent.click(within(rowFor('user_agent')).getByRole('button', { name: 'Save' }));
    await vi.waitFor(() => expect(api.pluginConfig).toHaveBeenCalledTimes(2));

    // Switch plugins before the refresh returns.
    await rerender({ pluginId: 'e621' });
    await vi.waitFor(() => {
      expect(screen.getByLabelText('user_agent')).toHaveValue('e621-agent');
    });

    // rule34's refresh arrives against e621's card: it must not write a draft.
    slowRefresh.resolve(serverWith({ user_agent: 'naiad/2.0' }));
    await slowRefresh.promise;
    await tick();
    await tick();

    expect(screen.getByLabelText('user_agent')).toHaveValue('e621-agent');
  });
});
