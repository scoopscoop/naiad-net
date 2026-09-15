import { describe, it, expect, vi, beforeEach } from 'vitest';
import { tick } from 'svelte';
import { render, screen, fireEvent, within } from '@testing-library/svelte';
import { createRawSnippet } from 'svelte';
import PluginList from './PluginList.svelte';
import * as api from '../lib/api';

vi.mock('../lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof api>();
  return {
    ...actual,
    listPlugins: vi.fn(),
    reloadPlugins: vi.fn(),
    pluginConfig: vi.fn(),
    setPluginConfig: vi.fn(),
  };
});

// A minimal Hydrus PluginDto
const HYDRUS_PLUGIN = {
  id: 'hydrus',
  name: 'Hydrus importer',
  tagger: true,
  processor: false,
  source: true,
  kind: 'builtin',
  state: 'live',
};

const REPO_PLUGIN = {
  id: 'repo',
  name: 'Repo tagger',
  tagger: true,
  processor: false,
  source: false,
  kind: 'builtin',
  state: 'live',
};

const EXTERNAL_PLUGIN = {
  id: 'rule34',
  name: 'Rule34 lookup',
  tagger: true,
  processor: false,
  source: false,
  kind: 'external',
  state: 'unspawned',
};

const FAILED_PLUGIN = {
  id: 'bad-plugin',
  name: 'Bad plugin',
  tagger: false,
  processor: true,
  source: false,
  kind: 'external',
  state: 'failed',
  reason: 'handshake timed out after 10s',
};

const QUARANTINED_PLUGIN = {
  id: 'quarantined-plugin',
  name: 'Quarantined plugin',
  tagger: false,
  processor: false,
  source: false,
  kind: 'external',
  state: 'quarantined',
  reason: 'plugin exited with code 1',
};

// Build a probe snippet that renders identifiable markup
function makeHydrusBodySnippet() {
  return createRawSnippet(() => ({
    render: () => `<div class="hydrus-probe"><input aria-label="Hydrus DB directory" /><button>Import for my library</button><button>Import all files</button><button>Pull tag relations</button></div>`,
    setup: () => {},
  }));
}

// Empty-return snippet for cases where we just need something
function makeEmptySnippet() {
  return createRawSnippet(() => ({
    render: () => `<div class="empty-probe"></div>`,
    setup: () => {},
  }));
}

describe('PluginList', () => {
  beforeEach(() => {
    vi.mocked(api.listPlugins).mockReset();
    vi.mocked(api.reloadPlugins).mockReset();
    vi.mocked(api.pluginConfig).mockReset();
    vi.mocked(api.setPluginConfig).mockReset();

    vi.mocked(api.listPlugins).mockResolvedValue([HYDRUS_PLUGIN, REPO_PLUGIN]);
    vi.mocked(api.reloadPlugins).mockResolvedValue(undefined);
    vi.mocked(api.pluginConfig).mockResolvedValue({ plugin_id: 'rule34', settings: [] });
    vi.mocked(api.setPluginConfig).mockResolvedValue(undefined);
  });

  // Test 1: renders one card per plugin with name and "kind · state" meta
  it('renders one card per plugin with name and kind·state meta', async () => {
    vi.mocked(api.listPlugins).mockResolvedValue([HYDRUS_PLUGIN, REPO_PLUGIN, EXTERNAL_PLUGIN]);
    render(PluginList, { hydrusBody: makeHydrusBodySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Hydrus importer')).toBeInTheDocument();
    });
    expect(screen.getByText('Repo tagger')).toBeInTheDocument();
    expect(screen.getByText('Rule34 lookup')).toBeInTheDocument();

    // meta lines — text is split across child spans; check with getAllByText on the parent
    const metas = document.querySelectorAll('.plugin-meta');
    const metaTexts = Array.from(metas).map((el) => (el as HTMLElement).textContent?.replace(/\s+/g, ' ').trim());
    expect(metaTexts).toContain('builtin · live');
    expect(metaTexts).toContain('external · unspawned');
  });

  // Test 2: state tint classes
  it('applies state tint classes correctly', async () => {
    vi.mocked(api.listPlugins).mockResolvedValue([
      HYDRUS_PLUGIN, // live
      EXTERNAL_PLUGIN, // unspawned
      FAILED_PLUGIN, // failed
      QUARANTINED_PLUGIN, // quarantined
    ]);
    render(PluginList, { hydrusBody: makeEmptySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Hydrus importer')).toBeInTheDocument();
    });

    // state spans - find by data attribute or class
    const liveState = document.querySelector('[data-state="live"]');
    const unspawnedState = document.querySelector('[data-state="unspawned"]');
    const failedState = document.querySelector('[data-state="failed"]');
    const quarantinedState = document.querySelector('[data-state="quarantined"]');

    expect(liveState).toHaveClass('state-ok');
    expect(unspawnedState).toHaveClass('state-mute');
    expect(failedState).toHaveClass('state-danger');
    expect(quarantinedState).toHaveClass('state-danger');
  });

  // Test 3: collapsed by default; click expands, click collapses
  it('cards are collapsed by default; clicking expands then collapses', async () => {
    vi.mocked(api.listPlugins).mockResolvedValue([REPO_PLUGIN]);
    render(PluginList, { hydrusBody: makeEmptySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Repo tagger')).toBeInTheDocument();
    });

    const header = screen.getByRole('button', { name: /Repo tagger/ });
    expect(header).toHaveAttribute('aria-expanded', 'false');

    await fireEvent.click(header);
    expect(header).toHaveAttribute('aria-expanded', 'true');

    await fireEvent.click(header);
    expect(header).toHaveAttribute('aria-expanded', 'false');
  });

  // Test 4: hydrus card renders the snippet body when expanded
  it('hydrus card renders the hydrusBody snippet when expanded', async () => {
    vi.mocked(api.listPlugins).mockResolvedValue([HYDRUS_PLUGIN]);
    render(PluginList, { hydrusBody: makeHydrusBodySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Hydrus importer')).toBeInTheDocument();
    });

    // Before expand - body not visible
    expect(screen.queryByLabelText('Hydrus DB directory')).not.toBeInTheDocument();

    const header = screen.getByRole('button', { name: /Hydrus importer/ });
    await fireEvent.click(header);

    // After expand - snippet body is shown
    expect(screen.getByLabelText('Hydrus DB directory')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Import all files' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Pull tag relations' })).toBeInTheDocument();
  });

  // Test 5: external card mounts PluginSettingsForm lazily
  it('external card mounts PluginSettingsForm lazily on expand', async () => {
    vi.mocked(api.listPlugins).mockResolvedValue([EXTERNAL_PLUGIN]);
    render(PluginList, { hydrusBody: makeEmptySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Rule34 lookup')).toBeInTheDocument();
    });

    // pluginConfig should NOT have been called before expand
    expect(api.pluginConfig).not.toHaveBeenCalled();

    const header = screen.getByRole('button', { name: /Rule34 lookup/ });
    await fireEvent.click(header);
    await tick();

    // pluginConfig should now be called after expansion
    await vi.waitFor(() => {
      expect(api.pluginConfig).toHaveBeenCalledWith('rule34');
    });
  });

  // A1: a broken external plugin surfaces its failure reason on expand
  it('shows the failure reason on an expanded failed plugin card', async () => {
    vi.mocked(api.listPlugins).mockResolvedValue([FAILED_PLUGIN]);
    render(PluginList, { hydrusBody: makeEmptySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Bad plugin')).toBeInTheDocument();
    });

    const header = screen.getByRole('button', { name: /Bad plugin/ });
    await fireEvent.click(header);
    await tick();

    const reason = screen.getByText(/handshake timed out after 10s/);
    expect(reason).toBeInTheDocument();
    expect(reason.closest('.fail-reason')?.textContent).toContain('Failed:');
  });

  it('labels a quarantined plugin reason as Quarantined', async () => {
    vi.mocked(api.listPlugins).mockResolvedValue([QUARANTINED_PLUGIN]);
    render(PluginList, { hydrusBody: makeEmptySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Quarantined plugin')).toBeInTheDocument();
    });

    const header = screen.getByRole('button', { name: /Quarantined plugin/ });
    await fireEvent.click(header);
    await tick();

    const reason = screen.getByText(/plugin exited with code 1/);
    expect(reason.closest('.fail-reason')?.textContent).toContain('Quarantined:');
  });

  it('does not render a fail-reason banner for a healthy plugin', async () => {
    vi.mocked(api.listPlugins).mockResolvedValue([EXTERNAL_PLUGIN]);
    render(PluginList, { hydrusBody: makeEmptySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Rule34 lookup')).toBeInTheDocument();
    });

    const header = screen.getByRole('button', { name: /Rule34 lookup/ });
    await fireEvent.click(header);
    await tick();

    expect(document.querySelector('.fail-reason')).toBeNull();
  });

  // Test 6: builtin non-hydrus card shows the sync caption
  it('builtin non-hydrus card shows the sync caption', async () => {
    vi.mocked(api.listPlugins).mockResolvedValue([REPO_PLUGIN]);
    render(PluginList, { hydrusBody: makeEmptySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Repo tagger')).toBeInTheDocument();
    });

    const header = screen.getByRole('button', { name: /Repo tagger/ });
    await fireEvent.click(header);

    expect(
      screen.getByText('Configured from the Pull tab: nothing to set here.'),
    ).toBeInTheDocument();
  });

  // Test 7: empty-state hint when only builtins present
  it('shows empty-state hint when no external plugins exist', async () => {
    vi.mocked(api.listPlugins).mockResolvedValue([HYDRUS_PLUGIN, REPO_PLUGIN]);
    render(PluginList, { hydrusBody: makeEmptySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Hydrus importer')).toBeInTheDocument();
    });

    expect(screen.getByText(/No plugins found yet/)).toBeInTheDocument();
  });

  it('shows an import-error line when listPlugins rejects on mount', async () => {
    vi.mocked(api.listPlugins).mockRejectedValue(new Error('daemon offline'));
    render(PluginList, { hydrusBody: makeEmptySnippet() });
    expect(
      await screen.findByText("Couldn't load plugins. Check the daemon is running, then try again."),
    ).toBeInTheDocument();
    expect(document.querySelector('.import-error')).toBeInTheDocument();
  });

  it('does NOT show empty-state hint when an external plugin exists', async () => {
    vi.mocked(api.listPlugins).mockResolvedValue([HYDRUS_PLUGIN, EXTERNAL_PLUGIN]);
    render(PluginList, { hydrusBody: makeEmptySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Hydrus importer')).toBeInTheDocument();
    });

    expect(screen.queryByText(/No plugins found yet/)).not.toBeInTheDocument();
  });

  // Test 8: reload flow
  it('reload flow: disables button, calls reloadPlugins + listPlugins, shows new plugin', async () => {
    const newPlugin = {
      id: 'newplugin',
      name: 'New plugin',
      tagger: false,
      processor: false,
      source: false,
      kind: 'external',
      state: 'live',
    };

    let resolveReload: () => void;
    const reloadPromise = new Promise<void>((res) => {
      resolveReload = res;
    });
    vi.mocked(api.reloadPlugins).mockReturnValue(reloadPromise);

    // Second call to listPlugins returns the new plugin as well
    vi.mocked(api.listPlugins)
      .mockResolvedValueOnce([HYDRUS_PLUGIN])
      .mockResolvedValueOnce([HYDRUS_PLUGIN, newPlugin]);

    render(PluginList, { hydrusBody: makeEmptySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Hydrus importer')).toBeInTheDocument();
    });

    const reloadBtn = screen.getByRole('button', { name: /reload/i });
    await fireEvent.click(reloadBtn);

    // Should be disabled while reloading
    expect(reloadBtn).toBeDisabled();
    expect(screen.getByText(/Reloading/)).toBeInTheDocument();

    // Resolve the reload
    resolveReload!();
    await vi.waitFor(() => {
      expect(screen.getByText('New plugin')).toBeInTheDocument();
    });

    // Button re-enables after reload
    expect(reloadBtn).not.toBeDisabled();

    // Reloaded. status shows
    expect(screen.getByRole('status')).toBeInTheDocument();
  });

  // A7: initial-load loading line shows while listPlugins is in flight, then clears
  it('shows a loading line during the initial fetch, then clears it', async () => {
    let resolveList: (v: typeof HYDRUS_PLUGIN[]) => void;
    const listPromise = new Promise<typeof HYDRUS_PLUGIN[]>((res) => {
      resolveList = res;
    });
    vi.mocked(api.listPlugins).mockReturnValue(listPromise);

    render(PluginList, { hydrusBody: makeEmptySnippet() });

    // While the fetch is in flight, the loading line is visible
    expect(screen.getByText('Loading plugins…')).toBeInTheDocument();

    resolveList!([HYDRUS_PLUGIN, REPO_PLUGIN]);
    await vi.waitFor(() => {
      expect(screen.getByText('Hydrus importer')).toBeInTheDocument();
    });

    // Once loaded, the loading line is gone
    expect(screen.queryByText('Loading plugins…')).not.toBeInTheDocument();
  });

  // A7: reload flash reflects the actual outcome (count + failed), not a fixed string
  it('reload flash reports the plugin count and surfaces failed loads', async () => {
    vi.mocked(api.listPlugins)
      .mockResolvedValueOnce([HYDRUS_PLUGIN])
      .mockResolvedValueOnce([HYDRUS_PLUGIN, EXTERNAL_PLUGIN, FAILED_PLUGIN]);

    render(PluginList, { hydrusBody: makeEmptySnippet() });
    await vi.waitFor(() => {
      expect(screen.getByText('Hydrus importer')).toBeInTheDocument();
    });

    const reloadBtn = screen.getByRole('button', { name: /reload/i });
    await fireEvent.click(reloadBtn);

    await vi.waitFor(() => {
      const status = screen.getByRole('status');
      expect(status).toHaveTextContent('Reloaded · 3 plugins · 2 new · 1 failed');
    });
  });
});
