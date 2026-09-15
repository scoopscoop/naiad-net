import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, within } from '@testing-library/svelte';
import SettingsPanel from './SettingsPanel.svelte';
import { getFocusableElements } from '../lib/focus-trap';
import { modals } from '../lib/modal-stack.svelte';
import * as api from '../lib/api';
import { view } from '../lib/settings.svelte';
import { activity } from '../lib/activity.svelte';
import { tagData } from '../lib/tag-data.svelte';
import type { RepoDto } from '../lib/types';

vi.mock('../lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof api>();
  return {
    ...actual,
    scanStream: vi.fn(),
    listRoots: vi.fn(),
    removeRoot: vi.fn(),
    hydrusConfigure: vi.fn(),
    hydrusConfig: vi.fn(),
    displayConfig: vi.fn(),
    setThumbSize: vi.fn(),
    purgeThumbs: vi.fn(),
    sourceImport: vi.fn(),
    sourceImportStream: vi.fn(),
    hydrusRelationsStream: vi.fn(),
    listRepos: vi.fn(),
    addRepo: vi.fn(),
    removeRepo: vi.fn(),
    reattachRepo: vi.fn(),
    setRepoQueryBits: vi.fn(),
    listPlugins: vi.fn(),
    reloadPlugins: vi.fn(),
    // #295: the repo row's whole-library push mounts PushDialog, which
    // previews on open.
    pushPreview: vi.fn(),
  };
});

vi.mock('@tauri-apps/plugin-dialog', () => ({ open: vi.fn() }));

function open() {
  return fireEvent.click(screen.getByLabelText('settings'));
}

// Safety net: a panel left open at teardown would strand its layer on the
// shared modal stack and make the next case think something is still modal.
afterEach(() => modals.reset());

describe('SettingsPanel', () => {
  beforeEach(() => {
    vi.mocked(api.listRoots).mockReset();
    vi.mocked(api.listRoots).mockResolvedValue([]);
    vi.mocked(api.hydrusConfigure).mockReset();
    vi.mocked(api.hydrusConfigure).mockResolvedValue();
    vi.mocked(api.hydrusConfig).mockReset();
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.displayConfig).mockReset();
    vi.mocked(api.displayConfig).mockResolvedValue({ thumb_size: 360 });
    vi.mocked(api.setThumbSize).mockReset();
    vi.mocked(api.setThumbSize).mockResolvedValue({ thumb_size: 480 });
    vi.mocked(api.purgeThumbs).mockReset();
    vi.mocked(api.purgeThumbs).mockResolvedValue({ rows: 0, bytes: 0 });
    vi.mocked(api.sourceImport).mockReset();
    vi.mocked(api.sourceImport).mockResolvedValue({
      mappings_staged: 0,
      mappings_resolved: 0,
      siblings: 0,
      parents: 0,
      sha256_backfilled: 0,
    });
    vi.mocked(api.sourceImportStream).mockReset();
    vi.mocked(api.sourceImportStream).mockReturnValue(() => {});
    vi.mocked(api.hydrusRelationsStream).mockReset();
    vi.mocked(api.hydrusRelationsStream).mockReturnValue(() => {});
    vi.mocked(api.listRepos).mockReset();
    vi.mocked(api.listRepos).mockResolvedValue([]);
    vi.mocked(api.addRepo).mockReset();
    vi.mocked(api.addRepo).mockResolvedValue();
    vi.mocked(api.removeRepo).mockReset();
    vi.mocked(api.removeRepo).mockResolvedValue();
    vi.mocked(api.listPlugins).mockReset();
    vi.mocked(api.listPlugins).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer', tagger: true, processor: false, source: true, kind: 'builtin', state: 'live' },
      { id: 'repo', name: 'Repo tagger', tagger: true, processor: false, source: false, kind: 'builtin', state: 'live' },
    ]);
    vi.mocked(api.reloadPlugins).mockReset();
    vi.mocked(api.reloadPlugins).mockResolvedValue();
    localStorage.clear();
    view.zoomLevel = 8;
    view.localOnly = false;
    view.thumbFit = 'frame';
    view.showAliasSource = false;
  });

  it('opens the modal from the gear button', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    await open();
    expect(screen.getByRole('dialog', { name: 'settings' })).toBeInTheDocument();
  });

  it('closes on the × button', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByLabelText('close settings'));
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
  });

  it('closes on Escape', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
  });

  it('stays open on a backdrop click — closing is the × button or Escape only', async () => {
    const { container } = render(SettingsPanel, {
      onimported: () => {},
      onremoved: () => {},
      onrescope: () => {}, onreposchanged: () => {},
    });
    await open();
    const backdrop = container.querySelector('.backdrop');
    expect(backdrop).not.toBeNull();
    await fireEvent.click(backdrop!);
    expect(screen.getByRole('dialog')).toBeInTheDocument();
  });

  it('shows the Display tab by default with the thumbnail control', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    expect(screen.getByLabelText('thumbs per row')).toBeInTheDocument();
    // Folders live under Library, not Display.
    expect(screen.queryByLabelText('folder path')).not.toBeInTheDocument();
  });

  it('edits thumbs per row, persists it, and shows "Saved."', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    const input = screen.getByLabelText('thumbs per row');
    await fireEvent.change(input, { target: { value: '4' } });
    expect(view.zoomLevel).toBe(4);
    expect(localStorage.getItem('naiad.view.zoom_level')).toBe('4');
    expect(screen.getByText('Saved.')).toBeInTheDocument();
  });

  it('clamps an out-of-range thumbs per row', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    const input = screen.getByLabelText('thumbs per row') as HTMLInputElement;
    await fireEvent.change(input, { target: { value: '9999' } });
    expect(view.zoomLevel).toBe(16);
    expect(input.value).toBe('16');
  });

  it('shows the thumbnail fit select in the Display tab', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    expect(screen.getByLabelText('thumbnail fit')).toBeInTheDocument();
  });

  it('thumbnail fit select reflects view.thumbFit and updates the store on change', async () => {
    view.thumbFit = 'frame';
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    const sel = screen.getByLabelText('thumbnail fit') as HTMLSelectElement;
    expect(sel.value).toBe('frame');
    await fireEvent.change(sel, { target: { value: 'fill' } });
    expect(view.thumbFit).toBe('fill');
    expect(localStorage.getItem('naiad.view.thumb_fit')).toBe('fill');
    expect(screen.getByText('Saved.')).toBeInTheDocument();
  });

  it('hosts the Folders controls under the Library tab', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Library' }));
    expect(screen.getByLabelText('folder path')).toBeInTheDocument();
    expect(screen.getByText('Scan')).toBeInTheDocument();
  });

  it('toggles local-only, persists it, and fires onrescope', async () => {
    const onrescope = vi.fn();
    render(SettingsPanel, {
      onimported: () => {},
      onremoved: () => {},
      onrescope,
      onreposchanged: () => {},
    });
    await open();
    const box = screen.getByLabelText('local tags only') as HTMLInputElement;
    expect(box.checked).toBe(false);
    await fireEvent.click(box);
    expect(view.localOnly).toBe(true);
    expect(localStorage.getItem('naiad.view.local_only')).toBe('true');
    expect(onrescope).toHaveBeenCalled();
    expect(screen.getByText('Saved.')).toBeInTheDocument();
  });

  it('alias-source checkbox flips view.showAliasSource', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    const box = screen.getByLabelText('show alias source in completions') as HTMLInputElement;
    expect(box.checked).toBe(false);
    await fireEvent.click(box);
    expect(view.showAliasSource).toBe(true);
    expect(screen.getByText('Saved.')).toBeInTheDocument();
  });

  it('Pull tab is reachable and shows the placeholder and repos sections', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
    expect(screen.getByText('Blocked tags')).toBeInTheDocument();
    expect(screen.getByText('Repos')).toBeInTheDocument();
  });

  it('shows an inert placeholder under the Blocked tags section', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
    const blockedSection = screen.getByText('Blocked tags').closest('section')!;
    // Blocked tags placeholder section carries no interactive controls.
    expect(within(blockedSection).queryByRole('textbox')).not.toBeInTheDocument();
    expect(within(blockedSection).queryByRole('button')).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /scan/i })).not.toBeInTheDocument();
  });

  async function gotoPlugins() {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Plugins' }));
    // Wait for the plugin list to load, then expand the Hydrus card
    await vi.waitFor(() => {
      expect(screen.getByRole('button', { name: /Hydrus importer/ })).toBeInTheDocument();
    });
    await fireEvent.click(screen.getByRole('button', { name: /Hydrus importer/ }));
  }

  it('saves the Hydrus config with parsed service ids', async () => {
    await gotoPlugins();
    await fireEvent.input(screen.getByLabelText('Hydrus DB directory'), {
      target: { value: '/my/hydrus' },
    });
    await fireEvent.input(screen.getByLabelText('tag service IDs'), { target: { value: '9, 14' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    expect(api.hydrusConfigure).toHaveBeenCalledWith('/my/hydrus', [9, 14]);
  });

  it('the Hydrus Save button reads Saving… while the write is in flight', async () => {
    let resolve!: () => void;
    vi.mocked(api.hydrusConfigure).mockReturnValue(new Promise<void>((r) => (resolve = r)));
    await gotoPlugins();

    const save = screen.getByRole('button', { name: 'Save' });
    await fireEvent.click(save);

    const busy = screen.getByRole('button', { name: 'Saving…' });
    expect(busy).toBeDisabled();

    resolve();
    await screen.findByRole('button', { name: 'Save' });
  });

  it('runs a full import and renders the summary', async () => {
    vi.mocked(api.sourceImportStream).mockImplementation((_id, h) => {
      h.onSummary({
        mappings_staged: 5,
        mappings_resolved: 3,
        siblings: 2,
        parents: 1,
        sha256_backfilled: 4,
      });
      return () => {};
    });
    await gotoPlugins();
    await fireEvent.click(screen.getByRole('button', { name: 'Import all files' }));
    expect(api.sourceImportStream).toHaveBeenCalledWith('hydrus', expect.anything(), false);
    expect(await screen.findByText(/2 siblings/)).toBeInTheDocument();
    expect(screen.getByText(/3 resolved/)).toBeInTheDocument();
  });

  it('streams a library import and renders the summary', async () => {
    vi.mocked(api.sourceImportStream).mockImplementation((_id, h) => {
      h.onSummary({
        mappings_staged: 12,
        mappings_resolved: 12,
        siblings: 0,
        parents: 0,
        sha256_backfilled: 0,
      });
      return () => {};
    });
    await gotoPlugins();
    await fireEvent.click(screen.getByRole('button', { name: 'Import for my library' }));
    expect(api.sourceImportStream).toHaveBeenCalledWith('hydrus', expect.anything(), true);
    expect(await screen.findByText(/12 resolved/)).toBeInTheDocument();
  });

  it('shows live progress while a library import streams', async () => {
    vi.mocked(api.sourceImportStream).mockImplementation((_id, h) => {
      h.onProgress?.({ phase: 'library', files: 2, total: 4, mappings: 10, siblings: 0, parents: 0 });
      return () => {};
    });
    await gotoPlugins();
    await fireEvent.click(screen.getByRole('button', { name: 'Import for my library' }));
    expect(await screen.findByText(/2\/4 files/)).toBeInTheDocument();
  });

  it('reports the library import into the activity store', async () => {
    vi.mocked(api.sourceImportStream).mockImplementation((_id, h) => {
      h.onProgress?.({ phase: 'library', files: 1, total: 4, mappings: 3, siblings: 0, parents: 0 });
      return () => {};
    });
    await gotoPlugins();
    await fireEvent.click(screen.getByRole('button', { name: 'Import for my library' }));
    // The most-recent import activity is the one this test just started (begin
    // never replaces a still-running entry, so .at(-1) is robust to leftovers).
    const latest = activity.activities.filter((a) => a.kind === 'import').at(-1);
    expect(latest?.status).toBe('running');
    expect(latest?.total).toBe(4);
    expect(latest?.done).toBe(1);
    if (latest) activity.dismiss(latest.id);
  });

  it('shows live phase progress while a full import streams', async () => {
    vi.mocked(api.sourceImportStream).mockImplementation((_id, h) => {
      h.onProgress?.({ phase: 'mappings', files: 0, total: 0, mappings: 4096, siblings: 12, parents: 3 });
      return () => {};
    });
    await gotoPlugins();
    await fireEvent.click(screen.getByRole('button', { name: 'Import all files' }));
    // The spinner must move for a full import too — the visibility fix this
    // covers: it used to sit unmoving until the whole import returned.
    expect(await screen.findByText(/4,096 tags staged so far/)).toBeInTheDocument();
    const latest = activity.activities.filter((a) => a.kind === 'import').at(-1);
    expect(latest?.status).toBe('running');
    expect(latest?.detail).toMatch(/4,096 tags staged so far/);
    if (latest) activity.dismiss(latest.id);
  });

  it('pulls tag relations and shows the summary', async () => {
    vi.mocked(api.hydrusRelationsStream).mockImplementation((h) => {
      h.onSummary({ siblings: 5, parents: 3 });
      return () => {};
    });
    await gotoPlugins();
    await fireEvent.click(screen.getByRole('button', { name: 'Pull tag relations' }));
    expect(api.hydrusRelationsStream).toHaveBeenCalled();
    expect(await screen.findByText(/5 siblings, 3 parents/)).toBeInTheDocument();
  });

  it('shows determinate progress while relations stream', async () => {
    vi.mocked(api.hydrusRelationsStream).mockImplementation((h) => {
      h.onProgress?.({ edges_done: 1000, edges_total: 4000, siblings: 900, parents: 100 });
      return () => {};
    });
    await gotoPlugins();
    await fireEvent.click(screen.getByRole('button', { name: 'Pull tag relations' }));
    expect(await screen.findByText(/1000\/4000 edges/)).toBeInTheDocument();
  });

  it('shares the busy state with the other import buttons', async () => {
    vi.mocked(api.hydrusRelationsStream).mockImplementation(() => () => {});
    await gotoPlugins();
    await fireEvent.click(screen.getByRole('button', { name: 'Pull tag relations' }));
    // All three import buttons flip to the busy label and disable.
    const busy = screen.getAllByText('Importing…');
    expect(busy).toHaveLength(3);
    for (const b of busy) expect(b.closest('button')).toBeDisabled();
  });

  it('surfaces a full-import error and clears the stale progress line', async () => {
    vi.mocked(api.sourceImportStream).mockImplementation((_id, h) => {
      h.onProgress?.({ phase: 'mappings', files: 0, total: 0, mappings: 4096, siblings: 12, parents: 3 });
      h.onError('import boom');
      return () => {};
    });
    await gotoPlugins();
    await fireEvent.click(screen.getByRole('button', { name: 'Import all files' }));
    expect(await screen.findByText("Couldn't import from Hydrus. Try again.")).toBeInTheDocument();
    // A failed full import must not leave the "Importing… N tags staged" line
    // stranded above the error — it never resolved, so it never got cleared.
    expect(screen.queryByText(/tags staged so far/)).not.toBeInTheDocument();
    const latest = activity.activities.filter((a) => a.kind === 'import').at(-1);
    expect(latest?.status).toBe('error');
    if (latest) activity.dismiss(latest.id);
  });

  it('surfaces a config-save error separately from import errors', async () => {
    vi.mocked(api.hydrusConfigure).mockRejectedValue(new Error('bad dir'));
    await gotoPlugins();
    await fireEvent.input(screen.getByLabelText('Hydrus DB directory'), { target: { value: '/x' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    expect(
      await screen.findByText("Couldn't save the Hydrus settings. Check the folder path, then try again."),
    ).toBeInTheDocument();
  });

  it('shows the Tag categories section under the Tags tab', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await fireEvent.click(screen.getByLabelText('settings'));
    await fireEvent.click(screen.getByRole('tab', { name: 'Tags' }));
    expect(screen.getByText('Tag categories')).toBeInTheDocument();
  });

  // --- a11y: focus management ---

  it('moves focus to the modal when it opens', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    const modal = screen.getByRole('dialog', { name: 'settings' });
    await vi.waitFor(() => {
      expect(document.activeElement).toBe(modal);
    });
  });

  it('Tab on the last focusable in the modal wraps to the first', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    const modal = screen.getByRole('dialog', { name: 'settings' });
    await vi.waitFor(() => expect(document.activeElement).toBe(modal));

    // Collect focusables the same way the trap does.
    const focusables = getFocusableElements(modal);
    const last = focusables[focusables.length - 1];
    const first = focusables[0];
    last.focus();
    last.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true }));
    expect(document.activeElement).toBe(first);
  });

  it('Shift+Tab on the first focusable in the modal wraps to the last', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    const modal = screen.getByRole('dialog', { name: 'settings' });
    await vi.waitFor(() => expect(document.activeElement).toBe(modal));

    const focusables = getFocusableElements(modal);
    const first = focusables[0];
    const last = focusables[focusables.length - 1];
    first.focus();
    first.dispatchEvent(
      new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, bubbles: true, cancelable: true }),
    );
    expect(document.activeElement).toBe(last);
  });

  it('restores focus to the settings trigger button when the modal closes via Escape', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    const trigger = screen.getByLabelText('settings');
    trigger.focus();
    await open();
    await vi.waitFor(() => expect(document.activeElement).not.toBe(trigger));

    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(document.activeElement).toBe(trigger);
  });

  // --- a11y: the nested folder-removal confirmation (#307) ---

  it('Escape over the folder confirmation closes only it, leaving Settings open', async () => {
    vi.mocked(api.listRoots).mockResolvedValue(['/media/photos']);
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Library' }));
    await fireEvent.click(await screen.findByLabelText('stop watching /media/photos'));
    expect(screen.getByRole('dialog', { name: /stop watching/i })).toBeInTheDocument();

    await fireEvent.keyDown(window, { key: 'Escape' });

    expect(screen.queryByRole('dialog', { name: /stop watching/i })).toBeNull();
    expect(screen.getByRole('dialog', { name: 'settings' })).toBeInTheDocument();
    expect(api.removeRoot).not.toHaveBeenCalled();
  });

  it('a second Escape then closes Settings', async () => {
    vi.mocked(api.listRoots).mockResolvedValue(['/media/photos']);
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Library' }));
    await fireEvent.click(await screen.findByLabelText('stop watching /media/photos'));

    await fireEvent.keyDown(window, { key: 'Escape' }); // confirmation
    await fireEvent.keyDown(window, { key: 'Escape' }); // settings

    expect(screen.queryByRole('dialog')).toBeNull();
  });

  it('reports the confirmation, not Settings, as the innermost layer', async () => {
    vi.mocked(api.listRoots).mockResolvedValue(['/media/photos']);
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    expect(modals.isTop('settings')).toBe(true);

    await fireEvent.click(screen.getByRole('tab', { name: 'Library' }));
    await fireEvent.click(await screen.findByLabelText('stop watching /media/photos'));
    expect(modals.isTop('folder-remove')).toBe(true);
    expect(modals.isTop('settings')).toBe(false);

    await fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(modals.isTop('settings')).toBe(true);
  });

  it('restores focus to the settings trigger button when the modal closes via × button', async () => {
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    const trigger = screen.getByLabelText('settings');
    trigger.focus();
    await open();
    await vi.waitFor(() => expect(document.activeElement).not.toBe(trigger));

    await fireEvent.click(screen.getByLabelText('close settings'));
    expect(document.activeElement).toBe(trigger);
  });

  it('shows Loading repos… instead of claiming there are none', async () => {
    let resolve!: (v: RepoDto[]) => void;
    vi.mocked(api.listRepos).mockReturnValue(new Promise((r) => (resolve = r)));
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));

    expect(await screen.findByText('Loading repos…')).toBeInTheDocument();
    expect(screen.queryByText('No repos added yet.')).toBeNull();

    resolve([]);
    expect(await screen.findByText('No repos added yet.')).toBeInTheDocument();
  });

  it('pull tab lists repos and the empty state', async () => {
    // Empty state
    vi.mocked(api.listRepos).mockResolvedValueOnce([]);
    const { unmount } = render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
    await vi.waitFor(() => expect(screen.getByText('No repos added yet.')).toBeInTheDocument());
    unmount();

    // With a repo
    vi.mocked(api.listRepos).mockResolvedValueOnce([{ name: 'r', url: 'http://x' }]);
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
    await vi.waitFor(() =>
      expect(screen.getByRole('button', { name: 'remove repo r' })).toBeInTheDocument(),
    );
    expect(screen.getByText('r')).toBeInTheDocument();
  });

  it('add-repo flow: empty url shows inline error; filled url calls addRepo with url-only body and refreshes list', async () => {
    vi.mocked(api.listRepos).mockResolvedValue([]);
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
    await vi.waitFor(() => expect(screen.getByText('No repos added yet.')).toBeInTheDocument());

    // The name input must not be present (repo name is resolved from caps).
    expect(screen.queryByLabelText('repo name')).toBeNull();

    // Empty url → inline error
    await fireEvent.click(screen.getByRole('button', { name: 'add' }));
    expect(screen.getByText('Enter a repo URL first.')).toBeInTheDocument();

    // Filled url → addRepo called with url only, list refreshes to show new repo
    vi.mocked(api.listRepos).mockResolvedValueOnce([{ name: 'myrepo', url: 'http://x:9000' }]);
    await fireEvent.input(screen.getByLabelText('repo url'), { target: { value: 'http://x:9000' } });
    await fireEvent.click(screen.getByRole('button', { name: 'add' }));
    await vi.waitFor(() => expect(api.addRepo).toHaveBeenCalledWith('http://x:9000'));
    await vi.waitFor(() =>
      expect(screen.getByRole('button', { name: 'remove repo myrepo' })).toBeInTheDocument(),
    );
  });

  it('remove asks for confirmation with purge unchecked by default', async () => {
    vi.mocked(api.listRepos).mockResolvedValue([{ name: 'r', url: 'http://x' }]);
    vi.mocked(api.removeRepo).mockResolvedValue();
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
    await vi.waitFor(() =>
      expect(screen.getByRole('button', { name: 'remove repo r' })).toBeInTheDocument(),
    );

    await fireEvent.click(screen.getByRole('button', { name: 'remove repo r' }));
    // Confirmation row appears with purge checkbox unchecked by default
    const checkbox = screen.getByRole('checkbox') as HTMLInputElement;
    expect(checkbox.checked).toBe(false);

    // Click confirm — removeRepo called with purge=false
    await fireEvent.click(screen.getByRole('button', { name: 'confirm remove r' }));
    await vi.waitFor(() =>
      expect(api.removeRepo).toHaveBeenCalledWith('r', false),
    );
  });
});

describe('SettingsPanel repo cover-crowd control', () => {
  /** Navigate to Pull tab with a mocked single-repo response, return when rendered. */
  async function renderWithRepo(repoObj: { name: string; url: string; max_query_bits?: number; min_query_bits?: number; advertised_bits?: number; count?: number; detached?: boolean; kept_mappings?: number }) {
    vi.mocked(api.listRoots).mockResolvedValue([]);
    vi.mocked(api.listRepos).mockResolvedValue([repoObj]);
    vi.mocked(api.hydrusConfigure).mockResolvedValue();
    vi.mocked(api.sourceImport).mockResolvedValue({ mappings_staged: 0, mappings_resolved: 0, siblings: 0, parents: 0, sha256_backfilled: 0 });
    vi.mocked(api.sourceImportStream).mockReturnValue(() => {});
    vi.mocked(api.addRepo).mockResolvedValue();
    vi.mocked(api.removeRepo).mockResolvedValue();
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await fireEvent.click(screen.getByLabelText('settings'));
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
    // Wait until the repo name is visible (listRepos resolved).
    await vi.waitFor(() => expect(screen.getByText(repoObj.name)).toBeInTheDocument());
  }

  beforeEach(() => {
    vi.mocked(api.listRoots).mockReset();
    vi.mocked(api.listRepos).mockReset();
    vi.mocked(api.hydrusConfigure).mockReset();
    vi.mocked(api.hydrusConfig).mockReset();
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.displayConfig).mockReset();
    vi.mocked(api.displayConfig).mockResolvedValue({ thumb_size: 360 });
    vi.mocked(api.setThumbSize).mockReset();
    vi.mocked(api.setThumbSize).mockResolvedValue({ thumb_size: 480 });
    vi.mocked(api.purgeThumbs).mockReset();
    vi.mocked(api.purgeThumbs).mockResolvedValue({ rows: 0, bytes: 0 });
    vi.mocked(api.sourceImport).mockReset();
    vi.mocked(api.sourceImportStream).mockReset();
    vi.mocked(api.hydrusRelationsStream).mockReset();
    vi.mocked(api.hydrusRelationsStream).mockReturnValue(() => {});
    vi.mocked(api.addRepo).mockReset();
    vi.mocked(api.removeRepo).mockReset();
    // Was never reset here, so call counts leaked across tests in this
    // describe block — harmless for the existing toHaveBeenCalledWith
    // assertions, but breaks a toHaveBeenCalledTimes assertion.
    vi.mocked(api.setRepoQueryBits).mockReset();
    localStorage.clear();
    view.zoomLevel = 8;
  });

  it('not-yet-handshaken: shows the no-bucketing note when advertised_bits is absent', async () => {
    await renderWithRepo({ name: 'ptr', url: 'http://x', max_query_bits: 24 });
    expect(screen.getByText(/no bucketing yet/)).toBeInTheDocument();
  });

  it('bucketed repo with a known size: shows the Cover crowd control, a crowd readout, and the naked opt-in', async () => {
    await renderWithRepo({ name: 'ptr', url: 'http://x', max_query_bits: 24, advertised_bits: 18, count: 1_000_000_000 });
    expect(screen.getByText(/Cover crowd/)).toBeInTheDocument();
    expect(screen.getByText(/cover files/)).toBeInTheDocument();
    expect(screen.getByText(/allow naked pulls/)).toBeInTheDocument();
  });

  it('renders discrete crowd stops (#241); picking one saves that width as the ceiling', async () => {
    vi.mocked(api.setRepoQueryBits).mockResolvedValue();
    // The PTR shape: floor 16 → only two non-naked stops (~3000 / ~1500), no
    // naked stops visible while the opt-in is off. Ceiling at the floor stop:
    // the readout flags it as the server's cap.
    await renderWithRepo({ name: 'ptr', url: 'http://x', max_query_bits: 16, min_query_bits: 16, advertised_bits: 24, count: 196_500_000 });
    const group = screen.getByRole('radiogroup', { name: 'cover crowd for ptr' });
    const radios = within(group).getAllByRole('radio');
    expect(radios).toHaveLength(2);
    expect(screen.getByText(/server floor/)).toBeInTheDocument();

    // Finer stop = 17 bits (~1500); choosing it stores that width.
    await fireEvent.click(radios[1]);
    await vi.waitFor(() => expect(api.setRepoQueryBits).toHaveBeenCalledWith('ptr', 17));
  });

  it('floor above what the ceiling permits (#300): renders the pull-refused warning', async () => {
    // The issue reproduction: a repo advertising the full 256-bit hash and
    // demanding a 256-bit floor must not be able to force the client past
    // its 24-bit ceiling — the pull is refused instead, and the row says so.
    await renderWithRepo({ name: 'ptr', url: 'http://x', max_query_bits: 24, min_query_bits: 256, advertised_bits: 256, count: 1_000_000_000 });
    expect(screen.getByText(/won't answer queries coarser than 256 bits/)).toBeInTheDocument();
  });

  it('floor within the ceiling: no pull-refused warning', async () => {
    await renderWithRepo({ name: 'ptr', url: 'http://x', max_query_bits: 24, min_query_bits: 16, advertised_bits: 24, count: 196_500_000 });
    expect(screen.queryByText(/won't answer queries coarser than/)).toBeNull();
  });

  it('detached service (#240): badge + kept count; purge confirms into removeRepo(purge)', async () => {
    vi.mocked(api.removeRepo).mockResolvedValue();
    await renderWithRepo({ name: 'vps', url: '', detached: true, kept_mappings: 348102 });
    expect(screen.getByText('detached')).toBeInTheDocument();
    expect(screen.getByText(/348,102 tags kept/)).toBeInTheDocument();
    // No crowd/width controls on a detached row.
    expect(screen.queryByText(/Cover crowd/)).toBeNull();
    expect(screen.queryByText(/no bucketing yet/)).toBeNull();

    await fireEvent.click(screen.getByRole('button', { name: 'purge repo vps' }));
    expect(screen.getByText(/delete its 348,102 kept tags/)).toBeInTheDocument();
    await fireEvent.click(screen.getByRole('button', { name: 'confirm purge vps' }));
    await vi.waitFor(() => expect(api.removeRepo).toHaveBeenCalledWith('vps', true));
  });

  it('detached service re-attach: url prompt → reattachRepo(name, url)', async () => {
    vi.mocked(api.reattachRepo).mockResolvedValue();
    await renderWithRepo({ name: 'vps', url: '', detached: true, kept_mappings: 5 });
    await fireEvent.click(screen.getByRole('button', { name: 're-attach repo vps' }));
    const input = screen.getByLabelText('re-attach url for vps');
    await fireEvent.input(input, { target: { value: 'http://h:9091' } });
    await fireEvent.click(screen.getByRole('button', { name: 'confirm re-attach vps' }));
    await vi.waitFor(() => expect(api.reattachRepo).toHaveBeenCalledWith('vps', 'http://h:9091'));
  });

  it('naked opt-in reveals the sub-floor stops', async () => {
    vi.mocked(api.setRepoQueryBits).mockResolvedValue();
    await renderWithRepo({ name: 'ptr', url: 'http://x', max_query_bits: 17, min_query_bits: 16, advertised_bits: 24, count: 196_500_000 });
    await fireEvent.click(screen.getByRole('checkbox', { name: /allow naked pulls/ }));
    const group = screen.getByRole('radiogroup', { name: 'cover crowd for ptr' });
    // 16..24 bits: 2 non-naked + 7 naked stops, no dead zone beyond advertised.
    expect(within(group).getAllByRole('radio')).toHaveLength(9);
  });

  it('bucketed repo that did not report its size: falls back to the bits-only control with the naked opt-in', async () => {
    await renderWithRepo({ name: 'ptr', url: 'http://x', max_query_bits: 24, advertised_bits: 18 });
    expect(screen.getByText(/query width ≤/)).toBeInTheDocument();
    expect(screen.getByText(/allow naked pulls/)).toBeInTheDocument();
  });

  it('disables only the saving repo’s width control', async () => {
    let resolve!: () => void;
    vi.mocked(api.listRepos).mockResolvedValue([
      { name: 'alpha', url: 'http://a', advertised_bits: 20, max_query_bits: 20 },
      { name: 'beta', url: 'http://b', advertised_bits: 20, max_query_bits: 20 },
    ]);
    vi.mocked(api.setRepoQueryBits).mockReturnValue(new Promise<void>((r) => (resolve = r)));
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await fireEvent.click(screen.getByLabelText('settings'));
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
    await vi.waitFor(() => expect(screen.getByText('alpha')).toBeInTheDocument());

    const sliders = screen.getAllByRole('slider');
    await fireEvent.change(sliders[0], { target: { value: '18' } });

    // aria-disabled, not disabled: a native `disabled` range drops keyboard
    // focus on the first arrow-key change, which breaks the keyboard-first rule.
    expect(sliders[0]).toHaveAttribute('aria-disabled', 'true');
    expect(sliders[1]).not.toHaveAttribute('aria-disabled', 'true');

    // A second change event while the save is in flight must be a no-op —
    // and must snap the thumb back to the saved value, not leave it showing
    // the dropped drag (Svelte otherwise caches the unsaved '19').
    await fireEvent.change(sliders[0], { target: { value: '19' } });
    expect(api.setRepoQueryBits).toHaveBeenCalledTimes(1);
    expect((sliders[0] as HTMLInputElement).value).toBe('20');

    resolve();
    await vi.waitFor(() => expect(sliders[0]).not.toHaveAttribute('aria-disabled', 'true'));
  });
});

describe('SettingsPanel Hydrus DB picker under Tauri', () => {
  beforeEach(() => {
    vi.mocked(api.listRoots).mockReset();
    vi.mocked(api.listRoots).mockResolvedValue([]);
    vi.mocked(api.hydrusConfigure).mockReset();
    vi.mocked(api.hydrusConfigure).mockResolvedValue();
    vi.mocked(api.hydrusConfig).mockReset();
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.displayConfig).mockReset();
    vi.mocked(api.displayConfig).mockResolvedValue({ thumb_size: 360 });
    vi.mocked(api.setThumbSize).mockReset();
    vi.mocked(api.setThumbSize).mockResolvedValue({ thumb_size: 480 });
    vi.mocked(api.purgeThumbs).mockReset();
    vi.mocked(api.purgeThumbs).mockResolvedValue({ rows: 0, bytes: 0 });
    vi.mocked(api.sourceImport).mockReset();
    vi.mocked(api.sourceImport).mockResolvedValue({ mappings_staged: 0, mappings_resolved: 0, siblings: 0, parents: 0, sha256_backfilled: 0 });
    vi.mocked(api.sourceImportStream).mockReset();
    vi.mocked(api.sourceImportStream).mockReturnValue(() => {});
    vi.mocked(api.listRepos).mockReset();
    vi.mocked(api.listRepos).mockResolvedValue([]);
    vi.mocked(api.listPlugins).mockReset();
    vi.mocked(api.listPlugins).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer', tagger: true, processor: false, source: true, kind: 'builtin', state: 'live' },
    ]);
    vi.mocked(api.reloadPlugins).mockReset();
    vi.mocked(api.reloadPlugins).mockResolvedValue();
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
  });

  afterEach(() => {
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
  });

  it('fills the Hydrus DB directory from the native dialog', async () => {
    const { open: openDialog } = await import('@tauri-apps/plugin-dialog');
    vi.mocked(openDialog).mockResolvedValue('/picked/hydrus');
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await fireEvent.click(screen.getByLabelText('settings'));
    await fireEvent.click(screen.getByRole('tab', { name: 'Plugins' }));
    await vi.waitFor(() => {
      expect(screen.getByRole('button', { name: /Hydrus importer/ })).toBeInTheDocument();
    });
    await fireEvent.click(screen.getByRole('button', { name: /Hydrus importer/ }));
    await fireEvent.click(screen.getByLabelText('choose Hydrus DB folder'));
    expect(await screen.findByDisplayValue('/picked/hydrus')).toBeInTheDocument();
  });

  it('leaves the Hydrus DB directory unchanged when the dialog is cancelled', async () => {
    const { open: openDialog } = await import('@tauri-apps/plugin-dialog');
    vi.mocked(openDialog).mockResolvedValue(null);
    render(SettingsPanel, { onimported: () => {}, onremoved: () => {}, onrescope: () => {}, onreposchanged: () => {} });
    await fireEvent.click(screen.getByLabelText('settings'));
    await fireEvent.click(screen.getByRole('tab', { name: 'Plugins' }));
    await vi.waitFor(() => {
      expect(screen.getByRole('button', { name: /Hydrus importer/ })).toBeInTheDocument();
    });
    await fireEvent.click(screen.getByRole('button', { name: /Hydrus importer/ }));
    await fireEvent.click(screen.getByLabelText('choose Hydrus DB folder'));
    expect((screen.getByLabelText('Hydrus DB directory') as HTMLInputElement).value).toBe('');
  });
});

// #314: a purge deletes the repo's mappings library-wide. Nothing else in the
// app watches for that, so these two paths own the invalidation.
describe('SettingsPanel purge refreshes the views that read tags (#314)', () => {
  /** Render on the Pull tab with one repo row already listed. */
  async function renderWithRepo(repo: RepoDto, onrescope: () => void) {
    vi.mocked(api.listRepos).mockResolvedValue([repo]);
    render(SettingsPanel, {
      onimported: () => {},
      onremoved: () => {},
      onrescope,
      onreposchanged: () => {},
    });
    await open();
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
    await vi.waitFor(() => expect(screen.getByText(repo.name)).toBeInTheDocument());
  }

  beforeEach(() => {
    vi.mocked(api.listRoots).mockReset();
    vi.mocked(api.listRoots).mockResolvedValue([]);
    vi.mocked(api.hydrusConfig).mockReset();
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.displayConfig).mockReset();
    vi.mocked(api.displayConfig).mockResolvedValue({ thumb_size: 360 });
    vi.mocked(api.purgeThumbs).mockReset();
    vi.mocked(api.purgeThumbs).mockResolvedValue({ rows: 0, bytes: 0 });
    vi.mocked(api.listRepos).mockReset();
    vi.mocked(api.removeRepo).mockReset();
    vi.mocked(api.listPlugins).mockReset();
    vi.mocked(api.listPlugins).mockResolvedValue([]);
  });

  it('removing a subscribed repo WITH its tags rescopes and invalidates', async () => {
    vi.mocked(api.removeRepo).mockResolvedValue();
    const onrescope = vi.fn();
    await renderWithRepo({ name: 'ptr', url: 'http://x' }, onrescope);
    const before = tagData.tick;

    await fireEvent.click(screen.getByRole('button', { name: 'remove repo ptr' }));
    await fireEvent.click(screen.getByRole('checkbox'));
    await fireEvent.click(screen.getByRole('button', { name: 'confirm remove ptr' }));

    await vi.waitFor(() => expect(api.removeRepo).toHaveBeenCalledWith('ptr', true));
    await vi.waitFor(() => expect(onrescope).toHaveBeenCalled());
    expect(tagData.tick).toBe(before + 1);
  });

  it('removing a subscribed repo but KEEPING its tags leaves both alone', async () => {
    vi.mocked(api.removeRepo).mockResolvedValue();
    const onrescope = vi.fn();
    await renderWithRepo({ name: 'ptr', url: 'http://x' }, onrescope);
    const before = tagData.tick;

    // Purge checkbox left unchecked: every mapping survives on the detached
    // service, so re-running searches would only cost a query for no change.
    await fireEvent.click(screen.getByRole('button', { name: 'remove repo ptr' }));
    await fireEvent.click(screen.getByRole('button', { name: 'confirm remove ptr' }));

    await vi.waitFor(() => expect(api.removeRepo).toHaveBeenCalledWith('ptr', false));
    expect(onrescope).not.toHaveBeenCalled();
    expect(tagData.tick).toBe(before);
  });

  it('purging a detached service rescopes and invalidates', async () => {
    vi.mocked(api.removeRepo).mockResolvedValue();
    const onrescope = vi.fn();
    await renderWithRepo({ name: 'vps', url: '', detached: true, kept_mappings: 12 }, onrescope);
    const before = tagData.tick;

    await fireEvent.click(screen.getByRole('button', { name: 'purge repo vps' }));
    await fireEvent.click(screen.getByRole('button', { name: 'confirm purge vps' }));

    await vi.waitFor(() => expect(api.removeRepo).toHaveBeenCalledWith('vps', true));
    await vi.waitFor(() => expect(onrescope).toHaveBeenCalled());
    expect(tagData.tick).toBe(before + 1);
  });

  it('a failed purge refreshes nothing — no false success', async () => {
    vi.mocked(api.removeRepo).mockRejectedValue(new Error('daemon down'));
    const onrescope = vi.fn();
    await renderWithRepo({ name: 'vps', url: '', detached: true, kept_mappings: 12 }, onrescope);
    const before = tagData.tick;

    await fireEvent.click(screen.getByRole('button', { name: 'purge repo vps' }));
    await fireEvent.click(screen.getByRole('button', { name: 'confirm purge vps' }));

    await vi.waitFor(() => expect(screen.getByText(/Couldn't purge that repo/)).toBeInTheDocument());
    expect(onrescope).not.toHaveBeenCalled();
    expect(tagData.tick).toBe(before);
  });
});

// --- #298: the attached repo set must be reported to App as it changes ---

describe('SettingsPanel repo-change signal (#298)', () => {
  const repo = (name: string, detached = false): RepoDto => ({
    name,
    // A detached row keeps its name but has no URL to push to (#240); the
    // DTO types url as a string, so an empty one stands for "no target".
    url: detached ? '' : `http://${name}:9090`,
    detached,
  });

  async function openPullTab() {
    await fireEvent.click(screen.getByLabelText('settings'));
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
  }

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.displayConfig).mockResolvedValue({ thumb_size: 360 });
    vi.mocked(api.listRoots).mockResolvedValue([]);
    vi.mocked(api.listPlugins).mockResolvedValue([]);
  });

  it('reports the attached set once it is first seen', async () => {
    vi.mocked(api.listRepos).mockResolvedValue([repo('ptr')]);
    const onreposchanged = vi.fn();
    render(SettingsPanel, {
      onimported: () => {},
      onremoved: () => {},
      onrescope: () => {},
      onreposchanged,
    });
    await openPullTab();

    await vi.waitFor(() => expect(onreposchanged).toHaveBeenCalledTimes(1));
  });

  it('does not report again when a refresh changes nothing', async () => {
    vi.mocked(api.listRepos).mockResolvedValue([repo('ptr')]);
    const onreposchanged = vi.fn();
    render(SettingsPanel, {
      onimported: () => {},
      onremoved: () => {},
      onrescope: () => {},
      onreposchanged,
    });
    await openPullTab();
    await vi.waitFor(() => expect(onreposchanged).toHaveBeenCalledTimes(1));

    // Leaving and re-entering the tab re-fetches the same set.
    await fireEvent.click(screen.getByRole('tab', { name: 'Display' }));
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
    await vi.waitFor(() => expect(api.listRepos).toHaveBeenCalledTimes(2));
    expect(onreposchanged).toHaveBeenCalledTimes(1);
  });

  it('reports after subscribing to a repo', async () => {
    vi.mocked(api.listRepos)
      .mockResolvedValueOnce([])
      .mockResolvedValue([repo('ptr')]);
    vi.mocked(api.addRepo).mockResolvedValue();
    const onreposchanged = vi.fn();
    render(SettingsPanel, {
      onimported: () => {},
      onremoved: () => {},
      onrescope: () => {},
      onreposchanged,
    });
    await openPullTab();
    await vi.waitFor(() => expect(api.listRepos).toHaveBeenCalled());
    // Nothing attached yet, so nothing to report.
    expect(onreposchanged).not.toHaveBeenCalled();

    await fireEvent.input(screen.getByLabelText('repo url'), {
      target: { value: 'http://ptr:9090' },
    });
    await fireEvent.click(screen.getByRole('button', { name: 'add' }));

    await vi.waitFor(() => expect(onreposchanged).toHaveBeenCalledTimes(1));
  });

  it('reports after detaching, which changes the attached set but not the row count', async () => {
    vi.mocked(api.listRepos)
      .mockResolvedValueOnce([repo('ptr')])
      .mockResolvedValue([repo('ptr', true)]);
    vi.mocked(api.removeRepo).mockResolvedValue();
    const onreposchanged = vi.fn();
    render(SettingsPanel, {
      onimported: () => {},
      onremoved: () => {},
      onrescope: () => {},
      onreposchanged,
    });
    await openPullTab();
    await vi.waitFor(() => expect(onreposchanged).toHaveBeenCalledTimes(1));

    await fireEvent.click(screen.getByLabelText('remove repo ptr'));
    await fireEvent.click(screen.getByLabelText('confirm remove ptr'));

    // One row before and after — only `detached` changed, and App's menus
    // exclude detached repos, so this must still be reported.
    await vi.waitFor(() => expect(onreposchanged).toHaveBeenCalledTimes(2));
  });
});

// --- #295: whole-library push from the repo row ---

describe('SettingsPanel whole-library push (#295)', () => {
  const repo = (name: string, detached = false): RepoDto => ({
    name,
    url: detached ? '' : `http://${name}:9090`,
    detached,
  });

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.displayConfig).mockResolvedValue({ thumb_size: 360 });
    vi.mocked(api.listRoots).mockResolvedValue([]);
    vi.mocked(api.listPlugins).mockResolvedValue([]);
    vi.mocked(api.pushPreview).mockResolvedValue({
      repo: 'ptr',
      files: 3,
      skipped_files: 0,
      services: [
        { id: 1, name: 'my tags', kind: 'manual', mappings: 9, pushed: 0, selected: true },
      ],
    });
  });

  async function openPullTab() {
    await fireEvent.click(screen.getByLabelText('settings'));
    await fireEvent.click(screen.getByRole('tab', { name: 'Pull' }));
  }

  function renderPanel() {
    render(SettingsPanel, {
      onimported: () => {},
      onremoved: () => {},
      onrescope: () => {},
      onreposchanged: () => {},
    });
  }

  it('offers a whole-library push on an attached repo row', async () => {
    vi.mocked(api.listRepos).mockResolvedValue([repo('ptr')]);
    renderPanel();
    await openPullTab();

    expect(await screen.findByLabelText('push all tags to ptr')).toBeInTheDocument();
  });

  it('does not offer it on a detached repo, which has no URL to push to', async () => {
    vi.mocked(api.listRepos).mockResolvedValue([repo('ptr', true)]);
    renderPanel();
    await openPullTab();
    await screen.findByText('ptr');

    expect(screen.queryByLabelText('push all tags to ptr')).toBeNull();
  });

  it('opens the push dialog for the whole library, sending no hashes', async () => {
    vi.mocked(api.listRepos).mockResolvedValue([repo('ptr')]);
    renderPanel();
    await openPullTab();
    await fireEvent.click(await screen.findByLabelText('push all tags to ptr'));

    // The preview is asked for the whole library, not for a hash list — a
    // selection of ~95k hashes would be megabytes of JSON.
    await vi.waitFor(() => expect(api.pushPreview).toHaveBeenCalledWith('ptr', [], true));
    expect(screen.getByRole('dialog', { name: /Push tags to ptr/ })).toBeInTheDocument();
  });

  it('closes the dialog again without pushing', async () => {
    vi.mocked(api.listRepos).mockResolvedValue([repo('ptr')]);
    renderPanel();
    await openPullTab();
    await fireEvent.click(await screen.findByLabelText('push all tags to ptr'));
    await screen.findByRole('dialog', { name: /Push tags to ptr/ });

    await fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    await vi.waitFor(() =>
      expect(screen.queryByRole('dialog', { name: /Push tags to ptr/ })).toBeNull(),
    );
  });
});
