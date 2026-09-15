/**
 * Shared POST-SSE plumbing (#297).
 *
 * `EventSource` is GET-only, so every streaming endpoint here POSTs a JSON body
 * and reads SSE frames off the `fetch` response. Three callers grew their own
 * copy of that code — `pullFileTagsStream`, `pushTagsStream` and
 * `tagSessionStream` in `api.ts` — and the copies had already started to drift.
 *
 * Two pieces, because the three callers do not share the same amount:
 *
 * - {@link parseSseFrame} is the frame grammar, and is byte-identical in all
 *   three. All three use it.
 * - {@link readPostSseStream} is the whole request: POST, decode, split frames,
 *   settle, abort. Pull and push use it. The tag session does **not**: it owns
 *   a reconnect-with-backoff policy and yields the main thread every N frames
 *   while draining a replay burst, and folding either into the shared reader
 *   would make it worse for all three. It shares the frame parser only.
 */

/** One decoded SSE frame: its event name and the joined `data:` payload. */
export interface SseFrame {
  event: string;
  data: string;
}

/**
 * Parse one SSE frame (the text between blank-line separators).
 *
 * Returns `null` for a frame carrying no `data:` line — a keep-alive comment or
 * a blank frame — which callers skip. The event name defaults to `message`, per
 * the SSE spec. A trailing `\r` is stripped per line so the parser is correct
 * whether or not the caller normalized CRLF, and one leading space after
 * `data:` is dropped, again per spec.
 */
export function parseSseFrame(frame: string): SseFrame | null {
  let event = 'message';
  const dataLines: string[] = [];
  for (const raw of frame.split('\n')) {
    const line = raw.replace(/\r$/, '');
    if (line.startsWith('event:')) event = line.slice(6).trim();
    else if (line.startsWith('data:')) dataLines.push(line.slice(5).replace(/^ /, ''));
  }
  if (dataLines.length === 0) return null;
  return { event, data: dataLines.join('\n') };
}

/** What a frame handler reports back to the reader. */
export type FrameOutcome =
  /** Keep reading. */
  | 'open'
  /** A terminal event was delivered; stop reading and abort the request. */
  | 'done';

export interface PostSseStreamOptions {
  /** Endpoint to POST to. */
  url: string;
  /** Request body, already serialized. */
  body: string;
  /**
   * Handle one frame. `fail` reports a terminal error with a user-facing
   * message; calling it also stops the stream, so a handler that fails should
   * return `'open'` and let the reader settle. Throwing is treated as a
   * malformed frame and reported with {@link PostSseStreamOptions.failMessage}.
   */
  onFrame: (frame: SseFrame, fail: (message: string) => void) => FrameOutcome;
  /** Terminal failure, called at most once per stream. */
  onError: (message: string) => void;
  /** Copy for a transport failure or a stream that ended with no terminal event. */
  lostMessage: string;
  /** Copy for a non-OK response with an empty body, and for a malformed frame. */
  failMessage: string;
}

/**
 * POST `body` to `url` and read the SSE response, calling `onFrame` per frame.
 *
 * Returns a cancel function: calling it settles the stream (so no further
 * handler fires) and aborts the request.
 *
 * Failure copy carries the underlying exception message where there is one, so
 * transport failures — 413 aborts, connection resets — do not all collapse into
 * the same bare line (#275).
 */
export function readPostSseStream(opts: PostSseStreamOptions): () => void {
  const controller = new AbortController();
  let settled = false;

  const fail = (m: string) => {
    if (settled) return;
    settled = true;
    opts.onError(m);
  };
  const withCause = (m: string, e: unknown) =>
    e instanceof Error && e.message ? `${m}: ${e.message}` : m;

  const handleFrame = (raw: string) => {
    if (settled) return;
    const frame = parseSseFrame(raw);
    if (!frame) return; // keep-alive comment or blank frame
    try {
      if (opts.onFrame(frame, fail) === 'done') settled = true;
    } catch {
      fail(opts.failMessage);
    }
  };

  (async () => {
    let res: Response;
    try {
      res = await fetch(opts.url, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: opts.body,
        signal: controller.signal,
      });
    } catch (e) {
      fail(withCause(opts.lostMessage, e));
      return;
    }
    if (!res.ok || !res.body) {
      const body = (await res.text().catch(() => '')).trim();
      fail(body || opts.failMessage);
      return;
    }
    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buf = '';
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        buf += decoder.decode(value, { stream: true });
        buf = buf.replace(/\r\n/g, '\n'); // normalize CRLF so \r\n\r\n separators work
        let sep: number;
        while ((sep = buf.indexOf('\n\n')) !== -1) {
          handleFrame(buf.slice(0, sep));
          buf = buf.slice(sep + 2);
          if (settled) {
            controller.abort();
            return;
          }
        }
      }
    } catch (e) {
      fail(withCause(opts.lostMessage, e));
      return;
    }
    // Stream ended without a terminal event → treat as a dropped connection.
    if (!settled) fail(opts.lostMessage);
  })();

  return () => {
    settled = true;
    controller.abort();
  };
}
