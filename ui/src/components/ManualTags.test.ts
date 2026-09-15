import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import ManualTags from './ManualTags.svelte';
import { createManualTags } from '../lib/manual-tags.svelte';

describe('ManualTags', () => {
  it('submits from the form, shows progress, and keeps the running job across a remount', async () => {
    let finish!: (response: Response) => void;
    const fetch = vi.fn(() => new Promise<Response>((resolve) => { finish = resolve; }));
    vi.stubGlobal('fetch', fetch);
    const state = createManualTags(['aa', 'bb'], () => true);
    const view = render(ManualTags, { state });
    expect(screen.getByRole('button', { name: 'Add to all 2 files' })).toBeDisabled();
    await fireEvent.input(screen.getByLabelText('Manual tag'), { target: { value: 'test:bulk' } });
    await fireEvent.submit(screen.getByLabelText('Manual tag').closest('form')!);
    expect(screen.getByRole('status')).toHaveTextContent('0/2 files');
    expect(screen.getByLabelText('Manual tag')).toBeDisabled();
    view.unmount();
    render(ManualTags, { state });
    expect(screen.getByRole('button')).toBeDisabled();
    expect(screen.getByLabelText('Manual tag')).toHaveValue('test:bulk');
    finish(Response.json({ files: 2, added: 2, tag: 'test:bulk' }));
    expect(await screen.findByText('Added test:bulk to 2 files')).toBeInTheDocument();
    expect(screen.getByLabelText('Manual tag')).toHaveValue('');
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it('keeps failed input editable and exposes daemon details on demand', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => new Response('invalid namespace', { status: 400 })));
    const state = createManualTags(['aa'], () => true);
    render(ManualTags, { state });
    await fireEvent.input(screen.getByLabelText('Manual tag'), { target: { value: 'broken:' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Add to all 1 file' }));
    expect(await screen.findByText(/Couldn't finish adding/)).toBeInTheDocument();
    expect(screen.getByLabelText('Manual tag')).toHaveValue('broken:');
    expect(screen.getByLabelText('Manual tag')).toBeEnabled();
    expect(screen.getByText('invalid namespace').closest('details')).not.toHaveAttribute('open');
  });
});
