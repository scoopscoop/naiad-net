import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import { tick } from 'svelte';
import PushDialog from './PushDialog.svelte';
import type { PushPreviewDto } from '../lib/types';

vi.mock('../lib/api', () => ({ pushPreview: vi.fn() }));
vi.mock('../lib/push-runner', () => ({ runPushTags: vi.fn(() => () => {}) }));
import * as api from '../lib/api';
import * as runner from '../lib/push-runner';

afterEach(() => vi.restoreAllMocks());

const preview = (over: Partial<PushPreviewDto> = {}): PushPreviewDto => ({
  repo: 'ptr',
  files: 3,
  skipped_files: 0,
  services: [
    { id: 4, name: 'Plugin: booru (danbooru)', origin: 'danbooru', kind: 'scraped', mappings: 118, pushed: 0, selected: true },
    { id: 1, name: 'my tags', kind: 'manual', mappings: 27, pushed: 12, selected: true },
    { id: 7, name: 'Plugin: wd14-tagger', origin: 'wd14-tagger', kind: 'generated', mappings: 402, pushed: 0, selected: false },
  ],
  ...over,
});

/** Render and let the preview promise resolve. */
async function open(p: PushPreviewDto, repos = ['ptr'], onclose = vi.fn()) {
  vi.mocked(api.pushPreview).mockResolvedValue(p);
  render(PushDialog, { hashes: ['aa', 'bb', 'cc'], repos, onclose });
  await tick();
  await tick();
  return { onclose };
}

describe('PushDialog', () => {
  it('renders one row per service with name, origin chip and counts', async () => {
    await open(preview());
    expect(screen.getByText('my tags')).toBeInTheDocument();
    expect(screen.getByText('danbooru')).toBeInTheDocument();
    // A null origin reads as "manual", not as an empty chip.
    expect(screen.getByText('manual')).toBeInTheDocument();
    expect(screen.getByText('118 tags')).toBeInTheDocument();
    expect(screen.getByText('27 tags · 12 already there')).toBeInTheDocument();
  });

  it('generated rows start unticked, manual and scraped ticked', async () => {
    await open(preview());
    expect((screen.getByLabelText('my tags') as HTMLInputElement).checked).toBe(true);
    expect((screen.getByLabelText('Plugin: booru (danbooru)') as HTMLInputElement).checked).toBe(true);
    expect((screen.getByLabelText('Plugin: wd14-tagger') as HTMLInputElement).checked).toBe(false);
  });

  it('toggling a row updates the CTA total', async () => {
    await open(preview());
    // 118 + (27 - 12) = 133
    expect(screen.getByRole('button', { name: 'Push 133 tags' })).toBeInTheDocument();
    await fireEvent.click(screen.getByLabelText('Plugin: wd14-tagger'));
    expect(screen.getByRole('button', { name: 'Push 535 tags' })).toBeInTheDocument();
  });

  it('every ticked row already pushed, an unticked row still pending: CTA disabled with the note', async () => {
    // §8.3 distinguishes this from "every row already pushed": here a still-
    // pending unticked row means the dialog is not done, so the CTA stays
    // (disabled at 0) and the footer explains why it is 0.
    await open(preview({
      services: [
        { id: 1, name: 'my tags', kind: 'manual', mappings: 5, pushed: 5, selected: true },
        { id: 7, name: 'Plugin: wd14-tagger', origin: 'wd14-tagger', kind: 'generated', mappings: 10, pushed: 0, selected: false },
      ],
    }));
    const cta = screen.getByRole('button', { name: /^Push / });
    expect(cta).toBeDisabled();
    expect(screen.getByText('Everything from these services is already on ptr.')).toBeInTheDocument();
    // Not the "every row already pushed" body — an unticked row can still contribute.
    expect(screen.queryByText('Everything here is already on ptr.')).toBeNull();
  });

  it('no local tags: the body says so and the CTA is gone', async () => {
    const { onclose } = await open(preview({ services: [] }));
    expect(screen.getByText('Nothing here is tagged locally yet.')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /^Push / })).toBeNull();
    expect(onclose).not.toHaveBeenCalled();
  });

  it('everything already pushed: the body says so and the CTA is gone', async () => {
    await open(preview({
      services: [
        { id: 1, name: 'my tags', kind: 'manual', mappings: 5, pushed: 5, selected: true },
        { id: 4, name: 'Plugin: booru (danbooru)', origin: 'danbooru', kind: 'scraped', mappings: 3, pushed: 3, selected: true },
      ],
    }));
    expect(screen.getByText('Everything here is already on ptr.')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /^Push / })).toBeNull();
  });

  it('a failed preview says so and offers only Cancel', async () => {
    vi.mocked(api.pushPreview).mockRejectedValue(new Error('boom'));
    render(PushDialog, { hashes: ['aa'], repos: ['ptr'], onclose: vi.fn() });
    await tick();
    await tick();
    expect(screen.getByText("Couldn't read this selection. Close and try again.")).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /^Push / })).toBeNull();
    expect(screen.getByRole('button', { name: 'Cancel' })).toBeInTheDocument();
  });

  it('unresolvable hashes get a footer note and do not block the push', async () => {
    await open(preview({ files: 2, skipped_files: 1 }));
    expect(
      screen.getByText("1 file aren't in the library any more — they'll be left out.", { exact: false }),
    ).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Push 133 tags' })).toBeEnabled();
  });

  it('Escape cancels and focus starts on the first enabled row', async () => {
    const onclose = vi.fn();
    vi.mocked(api.pushPreview).mockResolvedValue(preview());
    render(PushDialog, { hashes: ['aa'], repos: ['ptr'], onclose });
    await tick();
    await tick();
    expect(screen.getByLabelText('Plugin: booru (danbooru)')).toHaveFocus();
    await fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape' });
    expect(onclose).toHaveBeenCalled();
  });

  it('Enter confirms from the dialog but never from a toggle', async () => {
    const { onclose } = await open(preview());
    // §8.3: on a focused checkbox, Enter does nothing.
    await fireEvent.keyDown(screen.getByLabelText('my tags'), { key: 'Enter' });
    expect(runner.runPushTags).not.toHaveBeenCalled();
    expect(onclose).not.toHaveBeenCalled();
    // From the dialog itself, it confirms.
    await fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Enter' });
    expect(runner.runPushTags).toHaveBeenCalled();
  });

  it('the repo picker appears past one repo and its arrows select', async () => {
    vi.mocked(api.pushPreview).mockResolvedValue(preview());
    render(PushDialog, { hashes: ['aa'], repos: ['ptr', 'vps'], onclose: vi.fn() });
    await tick();
    await tick();
    const group = screen.getByRole('radiogroup', { name: 'repository' });
    expect(group).toBeInTheDocument();
    const ptr = screen.getByRole('radio', { name: 'ptr' });
    expect(ptr).toHaveAttribute('aria-checked', 'true');
    await fireEvent.keyDown(ptr, { key: 'ArrowDown' });
    expect(screen.getByRole('radio', { name: 'vps' })).toHaveAttribute('aria-checked', 'true');
    // Changing the repo refetches the preview. The third argument is the
    // whole-library flag (#295), false for a selection push.
    expect(api.pushPreview).toHaveBeenCalledWith('vps', ['aa'], false);
  });

  it('one repo means no picker at all', async () => {
    await open(preview());
    expect(screen.queryByRole('radiogroup')).toBeNull();
  });

  it('confirming starts the push with the ticked ids and closes', async () => {
    const { onclose } = await open(preview());
    await fireEvent.click(screen.getByRole('button', { name: 'Push 133 tags' }));
    expect(runner.runPushTags).toHaveBeenCalledWith(
      expect.objectContaining({ repo: 'ptr', hashes: ['aa', 'bb', 'cc'], services: [4, 1] }),
    );
    expect(onclose).toHaveBeenCalled();
  });
});
