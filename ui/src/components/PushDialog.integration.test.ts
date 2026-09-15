import { describe, it, expect, vi } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import PushDialogHarness from './PushDialogHarness.test.svelte';

describe('push dialog request lifecycle', () => {
  it.each([false, true])('preserves the confirmed request when closing (whole library: %s)', async (wholeLibrary) => {
    const requests: unknown[] = [];
    vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => {
      if (url === '/api/repos/push/preview') {
        return Response.json({
          repo: 'ptr', files: 2, skipped_files: 0,
          services: [{ id: 1, name: 'my tags', kind: 'manual', mappings: 2, pushed: 0, selected: true }],
        });
      }
      if (url === '/api/repos/push/stream') {
        requests.push(JSON.parse(init!.body as string));
        return new Response(
          'event: connecting\ndata: {"repo":"ptr","files":2,"services":1,"rows_total":2,"skipped":0}\n\n' +
          'event: summary\ndata: {"repo":"ptr","pushed":2,"failed":0,"skipped":0,"errors":[],"aborted":false}\n\n',
        );
      }
      throw new Error(`Unexpected request: ${url}`);
    }));

    render(PushDialogHarness, { wholeLibrary });
    await fireEvent.click(await screen.findByRole('button', { name: 'Push 2 tags' }));

    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    expect(requests).toEqual([{
      repo: 'ptr', hashes: wholeLibrary ? [] : ['aa', 'bb'], services: [1], whole_library: wholeLibrary,
    }]);
  });
});
