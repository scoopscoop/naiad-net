import { describe, it, expect, vi, afterEach } from 'vitest';
import { parseSseFrame, readPostSseStream, type FrameOutcome, type SseFrame } from './sse';

describe('parseSseFrame', () => {
  it('reads the event name and the data payload', () => {
    expect(parseSseFrame('event: progress\ndata: {"done":1}')).toEqual({
      event: 'progress',
      data: '{"done":1}',
    });
  });

  it('defaults the event name to message, per the SSE spec', () => {
    expect(parseSseFrame('data: hello')).toEqual({ event: 'message', data: 'hello' });
  });

  it('joins multiple data lines with newlines', () => {
    expect(parseSseFrame('event: x\ndata: one\ndata: two')?.data).toBe('one\ntwo');
  });

  it('drops exactly one leading space after data:, not more', () => {
    expect(parseSseFrame('data:  two spaces')?.data).toBe(' two spaces');
    expect(parseSseFrame('data:none')?.data).toBe('none');
  });

  it('tolerates CRLF line endings', () => {
    expect(parseSseFrame('event: ping\r\ndata: v\r')).toEqual({ event: 'ping', data: 'v' });
  });

  it('returns null for a frame with no data line', () => {
    expect(parseSseFrame(': keep-alive comment')).toBeNull();
    expect(parseSseFrame('event: progress')).toBeNull();
    expect(parseSseFrame('')).toBeNull();
  });
});

/** A Response whose body streams `chunks` and then ends. */
function sseResponse(chunks: string[], init: { ok?: boolean; status?: number } = {}): Response {
  const encoder = new TextEncoder();
  let i = 0;
  const body = {
    getReader: () => ({
      read: async () =>
        i < chunks.length
          ? { value: encoder.encode(chunks[i++]), done: false }
          : { value: undefined, done: true },
    }),
  };
  return {
    ok: init.ok ?? true,
    status: init.status ?? 200,
    body,
    text: async () => '',
  } as unknown as Response;
}

const OPTS = {
  url: '/api/x/stream',
  body: '{}',
  lostMessage: 'lost',
  failMessage: 'failed',
};

afterEach(() => {
  vi.unstubAllGlobals();
});

describe('readPostSseStream', () => {
  it('POSTs the body as JSON and delivers each frame', async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      sseResponse(['event: a\ndata: 1\n\nevent: b\ndata: 2\n\n']),
    );
    vi.stubGlobal('fetch', fetchMock);
    const seen: SseFrame[] = [];

    readPostSseStream({
      ...OPTS,
      onError: vi.fn(),
      onFrame: (f) => {
        seen.push(f);
        return 'open';
      },
    });
    await vi.waitFor(() => expect(seen).toHaveLength(2));

    expect(seen).toEqual([
      { event: 'a', data: '1' },
      { event: 'b', data: '2' },
    ]);
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe('/api/x/stream');
    expect(init.method).toBe('POST');
    expect(init.headers['content-type']).toBe('application/json');
    expect(init.body).toBe('{}');
  });

  it('reassembles a frame split across chunk boundaries', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(sseResponse(['event: pro', 'gress\ndata: {"n":', '7}\n\n'])),
    );
    const seen: SseFrame[] = [];
    readPostSseStream({
      ...OPTS,
      onError: vi.fn(),
      onFrame: (f) => {
        seen.push(f);
        return 'open';
      },
    });
    await vi.waitFor(() => expect(seen).toHaveLength(1));
    expect(seen[0]).toEqual({ event: 'progress', data: '{"n":7}' });
  });

  it('splits on CRLF separators too', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(sseResponse(['event: a\r\ndata: 1\r\n\r\n'])),
    );
    const seen: SseFrame[] = [];
    readPostSseStream({
      ...OPTS,
      onError: vi.fn(),
      onFrame: (f) => {
        seen.push(f);
        return 'open';
      },
    });
    await vi.waitFor(() => expect(seen).toHaveLength(1));
    expect(seen[0]).toEqual({ event: 'a', data: '1' });
  });

  it('stops after a terminal frame and ignores anything behind it', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue(sseResponse(['event: summary\ndata: 1\n\nevent: late\ndata: 2\n\n'])),
    );
    const onError = vi.fn();
    const seen: SseFrame[] = [];
    readPostSseStream({
      ...OPTS,
      onError,
      onFrame: (f): FrameOutcome => {
        seen.push(f);
        return f.event === 'summary' ? 'done' : 'open';
      },
    });
    await vi.waitFor(() => expect(seen).toHaveLength(1));
    // A settled stream must not report a dropped connection afterwards.
    await new Promise((r) => setTimeout(r, 10));
    expect(seen).toHaveLength(1);
    expect(onError).not.toHaveBeenCalled();
  });

  it('reports a stream that ends with no terminal event as a lost connection', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(sseResponse(['event: a\ndata: 1\n\n'])));
    const onError = vi.fn();
    readPostSseStream({ ...OPTS, onError, onFrame: () => 'open' });
    await vi.waitFor(() => expect(onError).toHaveBeenCalledWith('lost'));
  });

  it('carries the exception message on a transport failure (#275)', async () => {
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('socket hang up')));
    const onError = vi.fn();
    readPostSseStream({ ...OPTS, onError, onFrame: () => 'open' });
    await vi.waitFor(() => expect(onError).toHaveBeenCalledWith('lost: socket hang up'));
  });

  it('uses the response body as the message on a non-OK response', async () => {
    const res = sseResponse([], { ok: false, status: 400 });
    (res as unknown as { text: () => Promise<string> }).text = async () => '  no such repo  ';
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(res));
    const onError = vi.fn();
    readPostSseStream({ ...OPTS, onError, onFrame: () => 'open' });
    await vi.waitFor(() => expect(onError).toHaveBeenCalledWith('no such repo'));
  });

  it('falls back to failMessage when a non-OK response has no body', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(sseResponse([], { ok: false, status: 500 })));
    const onError = vi.fn();
    readPostSseStream({ ...OPTS, onError, onFrame: () => 'open' });
    await vi.waitFor(() => expect(onError).toHaveBeenCalledWith('failed'));
  });

  it('treats a throwing frame handler as a malformed frame', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(sseResponse(['event: a\ndata: {bad\n\n'])));
    const onError = vi.fn();
    readPostSseStream({
      ...OPTS,
      onError,
      onFrame: () => {
        throw new SyntaxError('bad json');
      },
    });
    await vi.waitFor(() => expect(onError).toHaveBeenCalledWith('failed'));
  });

  it('lets a handler report a terminal error through fail()', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(sseResponse(['event: error\ndata: boom\n\n'])));
    const onError = vi.fn();
    readPostSseStream({
      ...OPTS,
      onError,
      onFrame: ({ data }, fail) => {
        fail(data);
        return 'open';
      },
    });
    await vi.waitFor(() => expect(onError).toHaveBeenCalledWith('boom'));
    expect(onError).toHaveBeenCalledTimes(1);
  });

  it('reports only the first failure', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(sseResponse(['event: e\ndata: one\n\n'])));
    const onError = vi.fn();
    readPostSseStream({
      ...OPTS,
      onError,
      onFrame: (_f, fail) => {
        fail('one');
        fail('two');
        return 'open';
      },
    });
    await vi.waitFor(() => expect(onError).toHaveBeenCalledTimes(1));
    expect(onError).toHaveBeenCalledWith('one');
  });

  it('cancelling settles the stream so no handler fires afterwards', async () => {
    let release!: () => void;
    const gate = new Promise<void>((r) => (release = r));
    const body = {
      getReader: () => ({
        read: async () => {
          await gate;
          return { value: new TextEncoder().encode('event: a\ndata: 1\n\n'), done: false };
        },
      }),
    };
    vi.stubGlobal(
      'fetch',
      vi.fn().mockResolvedValue({ ok: true, status: 200, body, text: async () => '' }),
    );
    const onFrame = vi.fn(() => 'open' as FrameOutcome);
    const onError = vi.fn();

    const cancel = readPostSseStream({ ...OPTS, onError, onFrame });
    cancel();
    release();
    await new Promise((r) => setTimeout(r, 10));

    expect(onFrame).not.toHaveBeenCalled();
    expect(onError).not.toHaveBeenCalled();
  });
});
