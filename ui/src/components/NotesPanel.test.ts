import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import * as api from '../lib/api';
import NotesPanel from './NotesPanel.svelte';

vi.mock('../lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof api>();
  return {
    ...actual,
    fileNotes: vi.fn(),
    setFileNote: vi.fn(),
    deleteFileNote: vi.fn(),
  };
});

const pluginNote = { key: 'ocr', body: 'recognised text', origin: 'e621' };
const manualNote = { key: 'description', body: 'a manual note' };

describe('NotesPanel', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.fileNotes).mockResolvedValue([]);
    vi.mocked(api.setFileNote).mockResolvedValue();
    vi.mocked(api.deleteFileNote).mockResolvedValue();
  });

  it('hides the NOTES section when empty but always offers the add trigger', async () => {
    vi.mocked(api.fileNotes).mockResolvedValue([]);
    render(NotesPanel, { hash: 'abc' });
    await new Promise((r) => setTimeout(r, 0));

    // No NOTES heading for a clean file.
    expect(screen.queryByText('NOTES')).not.toBeInTheDocument();
    // But the on-demand add affordance is present.
    expect(screen.getByRole('button', { name: 'Add note' })).toBeInTheDocument();
  });

  it('lists notes; plugin note shows its origin chip, manual note shows none', async () => {
    vi.mocked(api.fileNotes).mockResolvedValue([pluginNote, manualNote]);
    render(NotesPanel, { hash: 'abc' });

    await screen.findByText('OCR');
    expect(screen.getByText('recognised text')).toBeInTheDocument();
    // Plugin origin chip present exactly once (only for the plugin note).
    expect(screen.getAllByText('e621')).toHaveLength(1);
    expect(screen.getByText('DESCRIPTION')).toBeInTheDocument();
    expect(screen.getByText('a manual note')).toBeInTheDocument();
  });

  it('renders the note body as escaped text (no HTML injection)', async () => {
    vi.mocked(api.fileNotes).mockResolvedValue([
      { key: 'x', body: '<img src=x onerror=alert(1)>' },
    ]);
    const { container } = render(NotesPanel, { hash: 'abc' });

    // The literal string is shown; no <img> element is created from the body.
    await screen.findByText('<img src=x onerror=alert(1)>');
    expect(container.querySelector('img')).toBeNull();
  });

  it('add flow PUTs to setFileNote and reloads', async () => {
    vi.mocked(api.fileNotes).mockResolvedValue([]);
    render(NotesPanel, { hash: 'abc' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Add note' }));
    await fireEvent.input(screen.getByLabelText('Note key'), { target: { value: 'tagme' } });
    await fireEvent.input(screen.getByLabelText('Note body'), { target: { value: 'please tag' } });

    // After the add, fileNotes is called again to reload the canonical list.
    vi.mocked(api.fileNotes).mockResolvedValue([{ key: 'tagme', body: 'please tag' }]);
    await fireEvent.click(screen.getByRole('button', { name: 'Save note' }));

    await vi.waitFor(() =>
      expect(api.setFileNote).toHaveBeenCalledWith('abc', 'tagme', 'please tag'),
    );
  });

  it('does not submit an add with a blank key or body', async () => {
    vi.mocked(api.fileNotes).mockResolvedValue([]);
    render(NotesPanel, { hash: 'abc' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Add note' }));
    // Only a body, no key.
    await fireEvent.input(screen.getByLabelText('Note body'), { target: { value: 'orphan body' } });
    // Save button is disabled; a submit is a no-op.
    await fireEvent.submit(screen.getByRole('form', { name: 'Add note' }));

    expect(api.setFileNote).not.toHaveBeenCalled();
  });

  it('edit flow saves the edited body via setFileNote', async () => {
    vi.mocked(api.fileNotes).mockResolvedValue([manualNote]);
    render(NotesPanel, { hash: 'abc' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Edit note description' }));
    const box = screen.getByLabelText('Edit body of note description');
    await fireEvent.input(box, { target: { value: 'edited body' } });
    await fireEvent.blur(box);

    await vi.waitFor(() =>
      expect(api.setFileNote).toHaveBeenCalledWith('abc', 'description', 'edited body'),
    );
  });

  it('Escape in the edit box cancels without saving', async () => {
    vi.mocked(api.fileNotes).mockResolvedValue([manualNote]);
    render(NotesPanel, { hash: 'abc' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Edit note description' }));
    const box = screen.getByLabelText('Edit body of note description');
    await fireEvent.input(box, { target: { value: 'discarded' } });
    await fireEvent.keyDown(box, { key: 'Escape' });

    // Edit mode closed; static body still shown; no save fired.
    expect(screen.queryByLabelText('Edit body of note description')).not.toBeInTheDocument();
    expect(api.setFileNote).not.toHaveBeenCalled();
  });

  it('delete flow calls deleteFileNote and drops the row', async () => {
    vi.mocked(api.fileNotes).mockResolvedValue([manualNote]);
    render(NotesPanel, { hash: 'abc' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Delete note description' }));

    await vi.waitFor(() => expect(api.deleteFileNote).toHaveBeenCalledWith('abc', 'description'));
    await vi.waitFor(() => expect(screen.queryByText('a manual note')).not.toBeInTheDocument());
  });

  it('surfaces a write failure through onerror', async () => {
    vi.mocked(api.fileNotes).mockResolvedValue([manualNote]);
    vi.mocked(api.deleteFileNote).mockRejectedValue(new Error('boom'));
    const onerror = vi.fn();
    render(NotesPanel, { hash: 'abc', onerror });

    await fireEvent.click(await screen.findByRole('button', { name: 'Delete note description' }));

    await vi.waitFor(() => expect(onerror).toHaveBeenCalledWith('boom'));
  });

  it('marks the row busy while an inline edit is saving', async () => {
    let resolve!: () => void;
    vi.mocked(api.fileNotes).mockResolvedValue([manualNote]);
    vi.mocked(api.setFileNote).mockReturnValue(new Promise<void>((r) => (resolve = r)));
    render(NotesPanel, { hash: 'abc' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Edit note description' }));
    const box = screen.getByLabelText('Edit body of note description');
    await fireEvent.blur(box);

    expect(screen.getByText('saving note description')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Delete note description' }))
      .toHaveAttribute('aria-disabled', 'true');

    resolve();
    await screen.findByText('saved');
    expect(screen.queryByText('saving note description')).toBeNull();
  });

  it('a delete marks only its own row busy', async () => {
    let resolve!: () => void;
    vi.mocked(api.fileNotes).mockResolvedValue([pluginNote, manualNote]);
    vi.mocked(api.deleteFileNote).mockReturnValue(new Promise<void>((r) => (resolve = r)));
    render(NotesPanel, { hash: 'abc' });

    const deleteOcr = await screen.findByRole('button', { name: 'Delete note ocr' });
    await fireEvent.click(deleteOcr);

    expect(screen.getByText('deleting note ocr')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Delete note description' }))
      .toHaveAttribute('aria-disabled', 'false');

    // A second click on the same row while the delete is still in flight is a
    // no-op — the rowBusy guard in deleteNote() must swallow it.
    await fireEvent.click(deleteOcr);
    expect(api.deleteFileNote).toHaveBeenCalledTimes(1);

    resolve();
    await waitFor(() => expect(screen.queryByText('deleting note ocr')).toBeNull());
  });

  it('a second inline-edit commit while saving leaves setFileNote at one call', async () => {
    let resolve!: () => void;
    vi.mocked(api.fileNotes).mockResolvedValue([manualNote]);
    vi.mocked(api.setFileNote).mockReturnValue(new Promise<void>((r) => (resolve = r)));
    render(NotesPanel, { hash: 'abc' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Edit note description' }));
    const box = screen.getByLabelText('Edit body of note description');
    await fireEvent.input(box, { target: { value: 'edited body' } });
    await fireEvent.blur(box);

    expect(screen.getByText('saving note description')).toBeInTheDocument();

    // A second commit attempt (Ctrl+Enter) while the first save is still
    // in flight must not issue a second write — the rowBusy guard in
    // saveEdit() swallows it.
    await fireEvent.keyDown(box, { key: 'Enter', ctrlKey: true });
    expect(api.setFileNote).toHaveBeenCalledTimes(1);

    resolve();
    await screen.findByText('saved');
    expect(api.setFileNote).toHaveBeenCalledTimes(1);
  });

  it('reloads when refreshTick changes', async () => {
    vi.mocked(api.fileNotes).mockResolvedValue([manualNote]);
    const { rerender } = render(NotesPanel, { hash: 'abc', refreshTick: 0 });

    await screen.findByText('DESCRIPTION');
    expect(api.fileNotes).toHaveBeenCalledTimes(1);

    await rerender({ hash: 'abc', refreshTick: 1 });
    await vi.waitFor(() => expect(api.fileNotes).toHaveBeenCalledTimes(2));
  });
});
