import { describe, it, expect, vi, beforeEach } from 'vitest';
import * as api from './api';

function jsonResponse(data: unknown): Response {
  return new Response(JSON.stringify(data), {
    status: 200,
    headers: { 'content-type': 'application/json' },
  });
}

describe('api client', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  it('search hits /api/search with the URL-encoded query', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(
        jsonResponse([
          {
            hash: 'a',
            name: 'a.png',
            size: 1,
            path: '/a.png',
            imported_at: 100,
            created_at: 80,
            modified_at: 90,
            mime: 'image/png',
          },
        ]),
      );
    const files = await api.search('character:samus');
    expect(fetchMock).toHaveBeenCalledWith('/api/search?q=character%3Asamus');
    expect(files).toHaveLength(1);
    expect(files[0].name).toBe('a.png');
  });

  it('fileTags hits /api/tags with the file hash', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse(['character:samus']));
    const tags = await api.fileTags('deadbeef');
    expect(fetchMock).toHaveBeenCalledWith('/api/tags?file=deadbeef');
    expect(tags).toEqual(['character:samus']);
  });

  it('search appends local_only when asked', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse([]));
    await api.search('character:samus', true);
    expect(fetchMock).toHaveBeenCalledWith('/api/search?q=character%3Asamus&local_only=true');
  });

  it('fileTags appends local_only when asked', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse([]));
    await api.fileTags('deadbeef', true);
    expect(fetchMock).toHaveBeenCalledWith('/api/tags?file=deadbeef&local_only=true');
  });

  it('addTags posts a JSON body to /api/tags/add', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.addTags('deadbeef', ['character:samus']);
    expect(fetchMock).toHaveBeenCalledWith('/api/tags/add', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ file: 'deadbeef', tags: ['character:samus'] }),
    });
  });

  it('removeTags posts a JSON body to /api/tags/remove', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.removeTags('deadbeef', ['character:samus']);
    expect(fetchMock).toHaveBeenCalledWith('/api/tags/remove', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ file: 'deadbeef', tags: ['character:samus'] }),
    });
  });

  it('throws the response body text on a non-ok response', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response('bad query: unexpected token', { status: 400 }),
    );
    await expect(api.search('*bad')).rejects.toThrow('bad query: unexpected token');
  });

  it('carries the HTTP status on the thrown error (#311)', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response('unsupported system predicate: bogus', { status: 400 }),
    );
    const err = await api.search('system:bogus').catch((e: unknown) => e);
    expect(err).toBeInstanceOf(api.ApiError);
    expect((err as InstanceType<typeof api.ApiError>).status).toBe(400);
    expect((err as Error).message).toBe('unsupported system predicate: bogus');
  });

  it('falls back to generic text when the error body is empty, keeping the status', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(new Response('', { status: 500 }));
    const err = await api.search('x').catch((e: unknown) => e);
    expect((err as InstanceType<typeof api.ApiError>).status).toBe(500);
    expect((err as Error).message).toBe("The daemon didn't respond as expected. Try again.");
  });

  it('builds thumb and file URLs from a hash', () => {
    expect(api.thumbUrl('abc')).toBe('/thumb/abc');
    expect(api.fileUrl('abc')).toBe('/file/abc');
  });

  it('scan posts the folder to /api/scan and parses the summary', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse({ imported: 3, marked_missing: 1, errors: [] }));
    const summary = await api.scan('/photos');
    expect(fetchMock).toHaveBeenCalledWith('/api/scan', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ folder: '/photos' }),
    });
    expect(summary.imported).toBe(3);
    expect(summary.marked_missing).toBe(1);
    expect(summary.errors).toEqual([]);
  });

  it('scan throws the response body text on a non-ok response', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response('no such directory: /nope', { status: 400 }),
    );
    await expect(api.scan('/nope')).rejects.toThrow('no such directory: /nope');
  });

  it('listRoots GETs /api/roots and returns the array', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse(['/media/photos', '/media/art']));
    const roots = await api.listRoots();
    expect(fetchMock).toHaveBeenCalledWith('/api/roots');
    expect(roots).toEqual(['/media/photos', '/media/art']);
  });

  it('removeRoot DELETEs /api/roots with the URL-encoded path', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.removeRoot('/media/my photos');
    expect(fetchMock).toHaveBeenCalledWith('/api/roots?path=%2Fmedia%2Fmy%20photos', {
      method: 'DELETE',
    });
  });

  it('removeRoot appends hide=true when asked', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.removeRoot('/media/photos', true);
    expect(fetchMock).toHaveBeenCalledWith('/api/roots?path=%2Fmedia%2Fphotos&hide=true', {
      method: 'DELETE',
    });
  });

  it('removeRoot throws the response body text on a non-ok response', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response('not a watched root: /nope', { status: 404 }),
    );
    await expect(api.removeRoot('/nope')).rejects.toThrow('not a watched root: /nope');
  });

  it('health resolves ok:true with watch and scan payloads on a 200', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(
        new Response(
          JSON.stringify({
            status: 'ok',
            watch: null,
            scan: {
              running: true,
              imported: 12000,
              errors: 0,
              roots_total: 1,
              roots_done: 0,
              current: 'D:/img/newstuff',
              complete: false,
            },
          }),
          { status: 200 },
        ),
      );
    const result = await api.health();
    expect(result.ok).toBe(true);
    expect(result.watch).toBeNull();
    expect(result.scan?.imported).toBe(12000);
    expect(result.scan?.running).toBe(true);
    expect(fetchMock).toHaveBeenCalledWith('/api/health');
  });

  it('health tolerates a payload without a scan field', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response(JSON.stringify({ status: 'ok', watch: null }), { status: 200 }),
    );
    const result = await api.health();
    expect(result.ok).toBe(true);
    expect(result.scan).toBeNull();
  });

  it('health resolves ok:false on a non-ok response', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(new Response('', { status: 500 }));
    const result = await api.health();
    expect(result.ok).toBe(false);
    expect(result.watch).toBeNull();
    expect(result.scan).toBeNull();
  });

  it('health resolves ok:false when fetch rejects', async () => {
    vi.spyOn(globalThis, 'fetch').mockRejectedValue(new Error('offline'));
    const result = await api.health();
    expect(result.ok).toBe(false);
    expect(result.watch).toBeNull();
    expect(result.scan).toBeNull();
  });

  it('getGallerySort GETs the persisted view sort', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse({ key: 'name', direction: 'asc' }));
    const sort = await api.getGallerySort();
    expect(fetchMock).toHaveBeenCalledWith('/api/view/sort');
    expect(sort).toEqual({ key: 'name', direction: 'asc' });
  });

  it('setGallerySort POSTs the view sort', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.setGallerySort({ key: 'size', direction: 'desc' });
    expect(fetchMock).toHaveBeenCalledWith('/api/view/sort', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ key: 'size', direction: 'desc' }),
    });
  });

  it('getRailView GETs the persisted rail view', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse({ width: 220, collapsed: { saved: false, browse: true, namespaces: false } }));
    const view = await api.getRailView();
    expect(fetchMock).toHaveBeenCalledWith('/api/view/rail');
    expect(view).toEqual({ width: 220, collapsed: { saved: false, browse: true, namespaces: false } });
  });

  it('setRailView POSTs the rail view', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.setRailView({ width: 200, collapsed: { saved: true, browse: false, namespaces: false } });
    expect(fetchMock).toHaveBeenCalledWith('/api/view/rail', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ width: 200, collapsed: { saved: true, browse: false, namespaces: false } }),
    });
  });

  it('listSavedSearches GETs /api/saved-searches', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse([{ id: 1, name: 'Samus', query: 'character:samus' }]));
    const list = await api.listSavedSearches();
    expect(fetchMock).toHaveBeenCalledWith('/api/saved-searches');
    expect(list).toHaveLength(1);
    expect(list[0].name).toBe('Samus');
    expect(list[0].id).toBe(1);
  });

  it('createSavedSearch POSTs to /api/saved-searches', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse({ id: 2, name: 'Link', query: 'character:link' }));
    const created = await api.createSavedSearch('Link', 'character:link');
    expect(fetchMock).toHaveBeenCalledWith('/api/saved-searches', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name: 'Link', query: 'character:link' }),
    });
    expect(created.id).toBe(2);
  });

  it('deleteSavedSearch DELETEs /api/saved-searches?id=<n>', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.deleteSavedSearch(3);
    expect(fetchMock).toHaveBeenCalledWith('/api/saved-searches?id=3', { method: 'DELETE' });
  });

  it('reorderSavedSearches POSTs ids to /api/saved-searches/reorder', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.reorderSavedSearches([3, 1, 2]);
    expect(fetchMock).toHaveBeenCalledWith('/api/saved-searches/reorder', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ ids: [3, 1, 2] }),
    });
  });

  it('tagsDetailed hits /api/tags/detailed with the file hash', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse([{ tag: 'character:samus', presence: 'local', services: [] }]));
    const tags = await api.tagsDetailed('deadbeef');
    expect(fetchMock).toHaveBeenCalledWith('/api/tags/detailed?file=deadbeef');
    expect(tags[0].presence).toBe('local');
  });

  it('tagsDetailed appends local_only when asked', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue(jsonResponse([]));
    await api.tagsDetailed('abc', true);
    expect(fetchMock).toHaveBeenCalledWith('/api/tags/detailed?file=abc&local_only=true');
  });

  it('listRepos reads /api/repos', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse([{ name: 'r', url: 'http://r/' }]));
    const repos = await api.listRepos();
    expect(fetchMock).toHaveBeenCalledWith('/api/repos');
    expect(repos[0].name).toBe('r');
  });

  it('hydrusConfig GETs the persisted config', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse({ dir: '/db', tag_services: [9] }));
    const cfg = await api.hydrusConfig();
    expect(fetchMock).toHaveBeenCalledWith('/api/hydrus/config');
    expect(cfg.dir).toBe('/db');
    expect(cfg.tag_services).toEqual([9]);
  });

  it('rejectTag POSTs to /api/reject and returns { reports }', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse({ reports: true }));
    const result = await api.rejectTag('deadbeef', 'series:metroid', 'my-repo');
    expect(fetchMock).toHaveBeenCalledWith('/api/reject', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ hash: 'deadbeef', tag: 'series:metroid', service: 'my-repo' }),
    });
    expect(result).toEqual({ reports: true });
  });

  it('undoReject DELETEs /api/reject with URL-encoded params', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.undoReject('deadbeef', 'series:metroid', 'my-repo');
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/reject?hash=deadbeef&tag=series%3Ametroid&service=my-repo',
      { method: 'DELETE' },
    );
  });

  it('listRejections GETs /api/rejections with optional hash', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse([{ service: 'r', tag: 't', note: null, created_at: '2026-01-01' }]));
    const rows = await api.listRejections('deadbeef');
    expect(fetchMock).toHaveBeenCalledWith('/api/rejections?hash=deadbeef');
    expect(rows[0].service).toBe('r');
  });

  it('listRejections omits hash param when called without argument', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue(jsonResponse([]));
    await api.listRejections();
    expect(fetchMock).toHaveBeenCalledWith('/api/rejections');
  });

  it('report POSTs the report body to /api/report', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.report('deadbeef', 'series:metroid', 'my-repo', 'wrong tag');
    expect(fetchMock).toHaveBeenCalledWith('/api/report', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ hash: 'deadbeef', tag: 'series:metroid', service: 'my-repo', note: 'wrong tag' }),
    });
  });

  it('report sends null note when no reason given', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.report('deadbeef', 'series:metroid', 'my-repo', null);
    expect(fetchMock).toHaveBeenCalledWith('/api/report', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ hash: 'deadbeef', tag: 'series:metroid', service: 'my-repo', note: null }),
    });
  });

  it('fetchTagRelations builds the URL and returns the parsed body', async () => {
    const body = {
      canonical: 'character:samus',
      count: 51,
      via_alias: true,
      aliases: { items: [{ tag: 'samus_aran', count: 7 }], total: 3 },
      parents: { items: [], total: 0 },
      children: { items: [], total: 0 },
    };
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse(body));
    const got = await api.fetchTagRelations('character:samus', 'abc', 10);
    expect(got.via_alias).toBe(true);
    expect(got.count).toBe(51);
    expect(got.aliases.total).toBe(3);
    expect(got.aliases.items[0]).toEqual({ tag: 'samus_aran', count: 7 });
    const calledUrl = fetchMock.mock.calls[0][0] as string;
    expect(calledUrl).toContain('/api/tags/relations');
    expect(calledUrl).toContain('tag=character%3Asamus');
    expect(calledUrl).toContain('file=abc');
    expect(calledUrl).toContain('cap=10');
  });

  it('fetchTagRelations omits file param when fileHash is undefined', async () => {
    const body = {
      canonical: 'character:samus',
      count: 0,
      via_alias: false,
      aliases: { items: [], total: 0 },
      parents: { items: [], total: 0 },
      children: { items: [], total: 0 },
    };
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse(body));
    await api.fetchTagRelations('character:samus');
    const calledUrl = fetchMock.mock.calls[0][0] as string;
    expect(calledUrl).not.toContain('file=');
  });

  it('reloadPlugins POSTs to /api/plugins/reload', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.reloadPlugins();
    expect(fetchMock).toHaveBeenCalledWith('/api/plugins/reload', { method: 'POST' });
  });

  it('pluginConfig GETs /api/plugins/config/<encoded id> and parses response', async () => {
    const payload = {
      plugin_id: 'a b',
      settings: [
        {
          key: 'api_key',
          type: 'string',
          secret: true,
          runtime: false,
          required: true,
          description: 'API key',
          value: 'secret123',
          is_default: false,
        },
      ],
    };
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(jsonResponse(payload));
    const result = await api.pluginConfig('a b');
    expect(fetchMock).toHaveBeenCalledWith('/api/plugins/config/a%20b');
    expect(result.plugin_id).toBe('a b');
    expect(result.settings).toHaveLength(1);
    expect(result.settings[0].key).toBe('api_key');
    expect(result.settings[0].value).toBe('secret123');
  });

  it('setPluginConfig POSTs {key, value} with JSON content-type', async () => {
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(null, { status: 200 }));
    await api.setPluginConfig('my-plugin', 'rate_limit', '60');
    expect(fetchMock).toHaveBeenCalledWith('/api/plugins/config/my-plugin', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ key: 'rate_limit', value: '60' }),
    });
  });

  it('setPluginConfig surfaces the server error body on non-2xx', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response('setting "rate_limit_per_min": value 5000 exceeds maximum 60', { status: 400 }),
    );
    await expect(api.setPluginConfig('my-plugin', 'rate_limit_per_min', '5000')).rejects.toThrow(
      /exceeds maximum 60/,
    );
  });
});

describe('scanStream', () => {
  class FakeEventSource {
    static last: FakeEventSource | undefined;
    url: string;
    listeners: Record<string, (e: MessageEvent) => void> = {};
    closed = false;
    constructor(url: string) {
      this.url = url;
      FakeEventSource.last = this;
    }
    addEventListener(type: string, fn: (e: MessageEvent) => void) {
      this.listeners[type] = fn;
    }
    close() {
      this.closed = true;
    }
    emit(type: string, data: string) {
      this.listeners[type]?.({ data } as MessageEvent);
    }
  }

  beforeEach(() => {
    (globalThis as unknown as Record<string, unknown>).EventSource = FakeEventSource;
  });

  it('opens an EventSource with the URL-encoded folder and routes events', () => {
    const onProgress = vi.fn();
    const onSummary = vi.fn();
    const onError = vi.fn();
    api.scanStream('/my photos', { onProgress, onSummary, onError });
    const es = FakeEventSource.last!;
    expect(es.url).toBe('/api/scan/stream?folder=%2Fmy%20photos');

    es.emit('progress', JSON.stringify({ imported: 3, skipped: 1 }));
    expect(onProgress).toHaveBeenCalledWith({ imported: 3, skipped: 1 });

    es.emit('summary', JSON.stringify({ imported: 5, marked_missing: 0, errors: [] }));
    expect(onSummary).toHaveBeenCalledWith({ imported: 5, marked_missing: 0, errors: [] });
    expect(es.closed).toBe(true);
  });

  it('reports a generic message on a dataless error event', () => {
    const onError = vi.fn();
    api.scanStream('/x', { onSummary: vi.fn(), onError });
    const es = FakeEventSource.last!;
    es.emit('error', '');
    expect(onError).toHaveBeenCalledWith('Lost the connection to the daemon. Try again.');
    expect(es.closed).toBe(true);
  });
});

describe('sourceImportStream', () => {
  class FakeEventSource {
    static last: FakeEventSource | undefined;
    url: string;
    listeners: Record<string, (e: MessageEvent) => void> = {};
    closed = false;
    constructor(url: string) {
      this.url = url;
      FakeEventSource.last = this;
    }
    addEventListener(type: string, fn: (e: MessageEvent) => void) {
      this.listeners[type] = fn;
    }
    close() {
      this.closed = true;
    }
  }

  beforeEach(() => {
    (globalThis as unknown as Record<string, unknown>).EventSource = FakeEventSource;
  });

  it('opens the full-import URL (library_only=false) when told libraryOnly is false', () => {
    api.sourceImportStream('hydrus', { onSummary: vi.fn(), onError: vi.fn() }, false);
    const es = FakeEventSource.last!;
    expect(es.url).toContain('library_only=false');
  });

  it('defaults to the library-scoped import (library_only=true) when libraryOnly is omitted', () => {
    api.sourceImportStream('hydrus', { onSummary: vi.fn(), onError: vi.fn() });
    const es = FakeEventSource.last!;
    expect(es.url).toContain('library_only=true');
  });
});

describe('pullFileTagsStream', () => {
  function sseResponse(frames: string[]): Response {
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        const enc = new TextEncoder();
        for (const f of frames) controller.enqueue(enc.encode(f));
        controller.close();
      },
    });
    return new Response(body, {
      status: 200,
      headers: { 'content-type': 'text/event-stream' },
    });
  }

  it('POSTs the hashes and dispatches connecting/progress/summary', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse([
        'event: connecting\ndata: {"repo":"r1","index":1,"total":1}\n\n',
        'event: progress\ndata: {"repos_done":1,"repos_total":1,"repo":"r1","matched_files":2,"mappings":5}\n\n',
        'event: summary\ndata: {"results":[{"repo":"r1","matched_files":2,"mappings":5,"missing_sha256":0}],"matched_files":2,"mappings":5}\n\n',
      ]),
    );
    const onConnecting = vi.fn();
    const onProgress = vi.fn();
    const summary = await new Promise<unknown>((resolve) => {
      api.pullFileTagsStream(['deadbeef'], {
        onConnecting,
        onProgress,
        onSummary: (s) => resolve(s),
        onError: (m) => resolve(new Error(m)),
      });
    });

    expect(fetchMock).toHaveBeenCalledWith(
      '/api/files/pull-tags/stream',
      expect.objectContaining({
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ hashes: ['deadbeef'] }),
      }),
    );
    expect(onConnecting).toHaveBeenCalledWith({ repo: 'r1', index: 1, total: 1 });
    expect(onProgress).toHaveBeenCalledWith(
      expect.objectContaining({ repos_done: 1, matched_files: 2, mappings: 5 }),
    );
    expect(summary).toMatchObject({ matched_files: 2, mappings: 5 });
  });

  it('routes an error event to onError', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse(['event: error\ndata: {"message":"no subscribed repositories"}\n\n']),
    );
    const message = await new Promise<string>((resolve) => {
      api.pullFileTagsStream(['x'], {
        onSummary: () => resolve('unexpected summary'),
        onError: (m) => resolve(m),
      });
    });
    expect(message).toBe('no subscribed repositories');
  });

  it('handles a frame split across two stream chunks', async () => {
    // The summary frame is split: first chunk ends mid-frame, second completes it.
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        const enc = new TextEncoder();
        controller.enqueue(enc.encode('event: summary\ndata: {"results":[],"matched'));
        controller.enqueue(enc.encode('_files":0,"mappings":0}\n\n'));
        controller.close();
      },
    });
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response(body, { status: 200, headers: { 'content-type': 'text/event-stream' } }),
    );
    const summary = await new Promise<unknown>((resolve) => {
      api.pullFileTagsStream(['x'], {
        onSummary: (s) => resolve(s),
        onError: (m) => resolve(new Error(m)),
      });
    });
    expect(summary).toMatchObject({ matched_files: 0, mappings: 0 });
  });

  it('handles CRLF-terminated SSE frames', async () => {
    // Use CRLF line endings and \r\n\r\n frame separator.
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse([
        'event: summary\r\ndata: {"results":[],"matched_files":0,"mappings":0}\r\n\r\n',
      ]),
    );
    const summary = await new Promise<unknown>((resolve) => {
      api.pullFileTagsStream(['x'], {
        onSummary: (s) => resolve(s),
        onError: (m) => resolve(new Error(m)),
      });
    });
    expect(summary).toMatchObject({ matched_files: 0, mappings: 0 });
  });

  it('silently ignores SSE keep-alive comment lines', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse([
        ': heartbeat\n\n',
        'event: summary\ndata: {"results":[],"matched_files":0,"mappings":0}\n\n',
      ]),
    );
    const onError = vi.fn();
    const summary = await new Promise<unknown>((resolve) => {
      api.pullFileTagsStream(['x'], {
        onSummary: (s) => resolve(s),
        onError,
      });
    });
    expect(onError).not.toHaveBeenCalled();
    expect(summary).toMatchObject({ matched_files: 0, mappings: 0 });
  });

  it('does not fire onError when the caller aborts the stream', async () => {
    // Simulate a long-running stream (no frames ever arrive) and abort it.
    const body = new ReadableStream<Uint8Array>({ start() { /* never enqueues */ } });
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response(body, { status: 200, headers: { 'content-type': 'text/event-stream' } }),
    );
    const onError = vi.fn();
    const close = api.pullFileTagsStream(['x'], {
      onSummary: vi.fn(),
      onError,
    });
    // Abort synchronously before any microtask reads from the stream.
    close();
    // Drain the microtask queue so the async IIFE can run to completion.
    await new Promise((r) => setTimeout(r, 20));
    expect(onError).not.toHaveBeenCalled();
  });

  it('dispatches a stage event and ignores an unknown event', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse([
        'event: stage\ndata: {"repo":"r1","index":1,"total":1,"phase":"chunk","chunk":2,"chunk_total":3,"bytes":1234567,"domain":"blake3"}\n\n',
        'event: bogus\ndata: {"nope":true}\n\n',
        'event: summary\ndata: {"results":[],"matched_files":0,"mappings":0}\n\n',
      ]),
    );
    const onStage = vi.fn();
    await new Promise<void>((resolve) => {
      api.pullFileTagsStream(['x'], {
        onStage,
        onSummary: () => resolve(),
        onError: () => resolve(),
      });
    });
    expect(onStage).toHaveBeenCalledTimes(1);
    expect(onStage).toHaveBeenCalledWith(
      expect.objectContaining({ repo: 'r1', phase: 'chunk', chunk: 2, chunk_total: 3, bytes: 1234567 }),
    );
  });

  it('stage frame WITH #174 fields passes all four to onStage', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse([
        'event: stage\ndata: {"repo":"r1","index":1,"total":1,"phase":"chunk","chunk":1,"chunk_total":3,"bytes":500000,"hashes":2000,"tags":150,"elapsed_ms":400,"window":5}\n\n',
        'event: summary\ndata: {"results":[],"matched_files":0,"mappings":0}\n\n',
      ]),
    );
    const onStage = vi.fn();
    await new Promise<void>((resolve) => {
      api.pullFileTagsStream(['x'], {
        onStage,
        onSummary: () => resolve(),
        onError: () => resolve(),
      });
    });
    expect(onStage).toHaveBeenCalledTimes(1);
    expect(onStage).toHaveBeenCalledWith(
      expect.objectContaining({ hashes: 2000, tags: 150, elapsed_ms: 400, window: 5 }),
    );
  });

  it('stage frame WITHOUT #174 fields still parses cleanly (old-daemon compat)', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse([
        'event: stage\ndata: {"repo":"r1","index":1,"total":1,"phase":"chunk","chunk":1,"chunk_total":2,"bytes":300000}\n\n',
        'event: summary\ndata: {"results":[],"matched_files":0,"mappings":0}\n\n',
      ]),
    );
    const onStage = vi.fn();
    await new Promise<void>((resolve) => {
      api.pullFileTagsStream(['x'], {
        onStage,
        onSummary: () => resolve(),
        onError: () => resolve(),
      });
    });
    expect(onStage).toHaveBeenCalledTimes(1);
    // New fields absent: TypeScript leaves them undefined — caller must handle ?? 0.
    const arg = onStage.mock.calls[0][0] as { hashes?: number; tags?: number; elapsed_ms?: number; window?: number };
    expect(arg.hashes).toBeUndefined();
    expect(arg.tags).toBeUndefined();
    expect(arg.elapsed_ms).toBeUndefined();
    expect(arg.window).toBeUndefined();
    // Core fields still intact.
    expect(arg).toMatchObject({ repo: 'r1', phase: 'chunk', bytes: 300000 });
  });
});

// §9.5 test 18 — pullFileTagsStream forwards / omits resume (#270/#274, §7.4).
describe('pullFileTagsStream resume forwarding', () => {
  function sseResponse(frames: string[]): Response {
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        const enc = new TextEncoder();
        for (const f of frames) controller.enqueue(enc.encode(f));
        controller.close();
      },
    });
    return new Response(body, {
      status: 200,
      headers: { 'content-type': 'text/event-stream' },
    });
  }
  const summaryFrame = 'event: summary\ndata: {"results":[],"matched_files":0,"mappings":0}\n\n';

  it('given resume tokens, POSTs them in the body', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue(sseResponse([summaryFrame]));
    const token = {
      repo: 'ptr',
      prefix_bits: 16,
      legs: [{ domain: 'sha256', buckets_done: 5, total: 10, fingerprint: { count: 50, digest: 99999 } }],
    };
    await new Promise<void>((resolve) => {
      api.pullFileTagsStream(['hash1'], {
        onSummary: () => resolve(),
        onError: () => resolve(),
      }, [token]);
    });

    const [, init] = fetchMock.mock.calls[0] as [string, RequestInit];
    const body = JSON.parse(init.body as string);
    expect(body).toHaveProperty('resume');
    expect(body.resume).toEqual([token]);
    expect(body.hashes).toEqual(['hash1']);
  });

  it('without resume tokens, omits the key from the POST body (old-daemon compat)', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue(sseResponse([summaryFrame]));
    await new Promise<void>((resolve) => {
      api.pullFileTagsStream(['hash1'], {
        onSummary: () => resolve(),
        onError: () => resolve(),
      });
    });

    const [, init] = fetchMock.mock.calls[0] as [string, RequestInit];
    const body = JSON.parse(init.body as string);
    expect(body).not.toHaveProperty('resume');
    expect(body.hashes).toEqual(['hash1']);
  });

  it('given an empty resume array, omits the key (same as absent)', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue(sseResponse([summaryFrame]));
    await new Promise<void>((resolve) => {
      api.pullFileTagsStream(['hash1'], {
        onSummary: () => resolve(),
        onError: () => resolve(),
      }, []);
    });

    const [, init] = fetchMock.mock.calls[0] as [string, RequestInit];
    const body = JSON.parse(init.body as string);
    expect(body).not.toHaveProperty('resume');
  });
});

describe('tagSessionStream', () => {
  function sseResponse(frames: string[]): Response {
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        const enc = new TextEncoder();
        for (const f of frames) controller.enqueue(enc.encode(f));
        controller.close();
      },
    });
    return new Response(body, {
      status: 200,
      headers: { 'content-type': 'text/event-stream' },
    });
  }

  it('dispatches result then summary, no callbacks after summary (terminal)', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse([
        'event: result\ndata: {"hash":"abc","tags":["character:samus"],"index":1,"total":2}\n\n',
        'event: result\ndata: {"hash":"def","tags":[],"index":2,"total":2}\n\n',
        'event: summary\ndata: {"files":2,"results":1,"no_results":1,"errors":0}\n\n',
      ]),
    );
    const onResult = vi.fn();
    const summary = await new Promise<unknown>((resolve) => {
      api.tagSessionStream('plug-1', ['abc', 'def'], {
        onResult,
        onFileError: vi.fn(),
        onSummary: (s) => resolve(s),
        onError: (m) => resolve(new Error(m)),
      });
    });

    expect(onResult).toHaveBeenCalledTimes(2);
    expect(onResult).toHaveBeenNthCalledWith(1, { hash: 'abc', tags: ['character:samus'], index: 1, total: 2 });
    expect(onResult).toHaveBeenNthCalledWith(2, { hash: 'def', tags: [], index: 2, total: 2 });
    expect(summary).toMatchObject({ files: 2, results: 1, no_results: 1, errors: 0 });
  });

  it('POSTs plugin_id and hashes to the correct endpoint', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse([
        'event: summary\ndata: {"files":0,"results":0,"no_results":0,"errors":0}\n\n',
      ]),
    );
    await new Promise<void>((resolve) => {
      api.tagSessionStream('my-plugin', ['hash1', 'hash2'], {
        onResult: vi.fn(),
        onFileError: vi.fn(),
        onSummary: () => resolve(),
        onError: () => resolve(),
      });
    });
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/tagger/session/stream',
      expect.objectContaining({
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ plugin_id: 'my-plugin', hashes: ['hash1', 'hash2'] }),
      }),
    );
  });

  it('durable session omits hashes from the body and sends only plugin_id + session_id', async () => {
    // §9.8: the daemon persists the file list at create time, so a durable stream
    // request carries no `hashes` — dropping the ~6MB JSON.stringify of a 90k-file
    // array off the main thread on the initial open and on every reconnect.
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse([
        'event: summary\ndata: {"files":0,"results":0,"no_results":0,"errors":0}\n\n',
      ]),
    );
    await new Promise<void>((resolve) => {
      api.tagSessionStream('my-plugin', ['hash1', 'hash2', 'hash3'], {
        onResult: vi.fn(),
        onFileError: vi.fn(),
        onSummary: () => resolve(),
        onError: () => resolve(),
      }, 42);
    });
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/tagger/session/stream',
      expect.objectContaining({
        body: JSON.stringify({ plugin_id: 'my-plugin', session_id: 42 }),
      }),
    );
    // The hashes array must not appear anywhere in the serialized body.
    const sentBody = fetchMock.mock.calls[0]![1]!.body as string;
    expect(sentBody).not.toContain('hash1');
    expect(sentBody).not.toContain('hashes');
  });

  it('durable session with sendHashes=true sends the explicit subset alongside session_id', async () => {
    // §9.22: an errored-only retry must stream just the failed hashes, so it
    // overrides the §9.8 omission and sends both session_id and the subset —
    // the daemon streams only those files and still persists their cursor rows.
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse([
        'event: summary\ndata: {"files":0,"results":0,"no_results":0,"errors":0}\n\n',
      ]),
    );
    await new Promise<void>((resolve) => {
      api.tagSessionStream('my-plugin', ['bad1', 'bad2'], {
        onResult: vi.fn(),
        onFileError: vi.fn(),
        onSummary: () => resolve(),
        onError: () => resolve(),
      }, 42, true);
    });
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/tagger/session/stream',
      expect.objectContaining({
        body: JSON.stringify({ plugin_id: 'my-plugin', session_id: 42, hashes: ['bad1', 'bad2'] }),
      }),
    );
  });

  it('file_error is non-fatal — stream continues to subsequent result and summary', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse([
        'event: file_error\ndata: {"hash":"bad","message":"tagger failed","index":1,"total":2}\n\n',
        'event: result\ndata: {"hash":"good","tags":["tag:a"],"index":2,"total":2}\n\n',
        'event: summary\ndata: {"files":2,"results":1,"no_results":0,"errors":1}\n\n',
      ]),
    );
    const onFileError = vi.fn();
    const onResult = vi.fn();
    const summary = await new Promise<unknown>((resolve) => {
      api.tagSessionStream('plug-1', ['bad', 'good'], {
        onResult,
        onFileError,
        onSummary: (s) => resolve(s),
        onError: (m) => resolve(new Error(m)),
      });
    });

    expect(onFileError).toHaveBeenCalledOnce();
    expect(onFileError).toHaveBeenCalledWith({ hash: 'bad', message: 'tagger failed', index: 1, total: 2 });
    expect(onResult).toHaveBeenCalledOnce();
    expect(onResult).toHaveBeenCalledWith({ hash: 'good', tags: ['tag:a'], index: 2, total: 2 });
    expect(summary).toMatchObject({ files: 2, results: 1, errors: 1 });
  });

  it('error event dispatches onError once and is terminal', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      sseResponse(['event: error\ndata: {"message":"unknown plugin"}\n\n']),
    );
    const onResult = vi.fn();
    const message = await new Promise<string>((resolve) => {
      api.tagSessionStream('bad-plugin', ['x'], {
        onResult,
        onFileError: vi.fn(),
        onSummary: () => resolve('unexpected summary'),
        onError: (m) => resolve(m),
      });
    });
    expect(message).toBe('unknown plugin');
    expect(onResult).not.toHaveBeenCalled();
  });

  it('abort closer suppresses callbacks for frames arriving after close', async () => {
    // Stream never enqueues — simulates a long-running session.
    const body = new ReadableStream<Uint8Array>({ start() { /* never enqueues */ } });
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response(body, { status: 200, headers: { 'content-type': 'text/event-stream' } }),
    );
    const onError = vi.fn();
    const close = api.tagSessionStream('plug-1', ['x'], {
      onResult: vi.fn(),
      onFileError: vi.fn(),
      onSummary: vi.fn(),
      onError,
    });
    // Abort synchronously before any microtask reads from the stream.
    close();
    // Drain the microtask queue so the async IIFE can run to completion.
    await new Promise((r) => setTimeout(r, 20));
    expect(onError).not.toHaveBeenCalled();
  });

  // Regression (Fix 3): durable sessions must retry on HTTP 5xx; 4xx fails fast.
  it('durable session retries on HTTP 503 then succeeds', async () => {
    vi.useFakeTimers();
    const enc = new TextEncoder();
    let call = 0;
    vi.spyOn(globalThis, 'fetch').mockImplementation(async () => {
      call++;
      if (call === 1) return new Response('Service Unavailable', { status: 503 });
      const successBody = new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(enc.encode(
            'event: summary\ndata: {"files":1,"results":1,"no_results":0,"errors":0}\n\n',
          ));
          controller.close();
        },
      });
      return new Response(successBody, {
        status: 200,
        headers: { 'content-type': 'text/event-stream' },
      });
    });
    const onError = vi.fn();
    let resolveResult!: (v: unknown) => void;
    const resultP = new Promise<unknown>((resolve) => { resolveResult = resolve; });
    api.tagSessionStream(
      'plug-1',
      ['x'],
      {
        onResult: vi.fn(),
        onFileError: vi.fn(),
        onSummary: (s) => resolveResult(s),
        onError: (m) => { onError(m); resolveResult(new Error(m)); },
        onReconnecting: vi.fn(),
      },
      /* sessionId */ 42,
    );
    // Run all pending timers (the backoff setTimeout) then drain microtasks.
    await vi.runAllTimersAsync();
    const summary = await resultP;
    vi.useRealTimers();
    expect(onError).not.toHaveBeenCalled();
    expect(summary).toMatchObject({ files: 1, results: 1 });
  });

  it('non-durable session (sessionId null) fails fast on HTTP 503', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response('error body', { status: 503 }),
    );
    const message = await new Promise<string>((resolve) => {
      api.tagSessionStream('plug-1', ['x'], {
        onResult: vi.fn(),
        onFileError: vi.fn(),
        onSummary: () => resolve('unexpected summary'),
        onError: (m) => resolve(m),
      }); // no sessionId → null/undefined
    });
    // Must fail immediately without retrying.
    expect(message).toBe('error body');
  });

  it('durable session fails fast on HTTP 404 (4xx, not retryable)', async () => {
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response('not found', { status: 404 }),
    );
    const message = await new Promise<string>((resolve) => {
      api.tagSessionStream(
        'plug-1',
        ['x'],
        {
          onResult: vi.fn(),
          onFileError: vi.fn(),
          onSummary: () => resolve('unexpected summary'),
          onError: (m) => resolve(m),
        },
        /* sessionId */ 42,
      );
    });
    expect(message).toBe('not found');
  });

  // Regression: a large-session reconnect replays every done pair up front, so a
  // single read chunk can carry thousands of frames. The drain loop yields the
  // main thread every FRAME_YIELD_N frames; this must not drop, reorder, or
  // duplicate any frame across the yields.
  it('delivers every frame in order when one chunk exceeds the yield batch', async () => {
    const N = 600; // > FRAME_YIELD_N (256) → forces two mid-chunk yields
    const frames: string[] = [];
    for (let i = 0; i < N; i++) {
      frames.push(`event: result\ndata: {"hash":"h${i}","tags":[],"index":${i + 1},"total":${N}}\n\n`);
    }
    frames.push(`event: summary\ndata: {"files":${N},"results":0,"no_results":${N},"errors":0}\n\n`);
    // Enqueue the entire replay as ONE chunk so all frames land in a single
    // reader.read() and the yield path is exercised.
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new TextEncoder().encode(frames.join('')));
        controller.close();
      },
    });
    vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response(body, { status: 200, headers: { 'content-type': 'text/event-stream' } }),
    );
    const seen: number[] = [];
    const summary = await new Promise<unknown>((resolve) => {
      api.tagSessionStream(
        'plug-1',
        frames.map((_, i) => `h${i}`),
        {
          onResult: (r) => seen.push(r.index),
          onFileError: vi.fn(),
          onSummary: (s) => resolve(s),
          onError: (m) => resolve(new Error(m)),
        },
        /* sessionId */ 7,
      );
    });
    expect(summary).toMatchObject({ files: N });
    expect(seen).toHaveLength(N);
    // Strictly increasing 1..N — no drops, dupes, or reordering across yields.
    expect(seen).toEqual(Array.from({ length: N }, (_, i) => i + 1));
  });

  // Regression: the durable request body is serialized once and the identical
  // string is reused on every reconnect attempt (no repeated main-thread
  // JSON.stringify). Since §9.8 the durable body omits `hashes` (the daemon loads
  // them from the session), so the reused string is tiny — but the reuse invariant
  // still holds and matters for any body the client does build.
  it('reuses the identical request body across a reconnect', async () => {
    vi.useFakeTimers();
    const enc = new TextEncoder();
    let call = 0;
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockImplementation(async () => {
      call++;
      if (call === 1) {
        // Body ends with no terminal event → durable session reconnects.
        const b = new ReadableStream<Uint8Array>({ start(c) { c.close(); } });
        return new Response(b, { status: 200, headers: { 'content-type': 'text/event-stream' } });
      }
      const b = new ReadableStream<Uint8Array>({
        start(c) {
          c.enqueue(enc.encode('event: summary\ndata: {"files":1,"results":1,"no_results":0,"errors":0}\n\n'));
          c.close();
        },
      });
      return new Response(b, { status: 200, headers: { 'content-type': 'text/event-stream' } });
    });
    let resolveDone!: (v: unknown) => void;
    const doneP = new Promise<unknown>((resolve) => { resolveDone = resolve; });
    api.tagSessionStream(
      'plug-1',
      ['aaa', 'bbb'],
      {
        onResult: vi.fn(),
        onFileError: vi.fn(),
        onSummary: (s) => resolveDone(s),
        onError: (m) => resolveDone(new Error(m)),
        onReconnecting: vi.fn(),
      },
      /* sessionId */ 9,
    );
    await vi.runAllTimersAsync();
    await doneP;
    vi.useRealTimers();
    expect(fetchMock).toHaveBeenCalledTimes(2);
    const body1 = (fetchMock.mock.calls[0][1] as RequestInit).body;
    const body2 = (fetchMock.mock.calls[1][1] as RequestInit).body;
    expect(body1).toBe(JSON.stringify({ plugin_id: 'plug-1', session_id: 9 }));
    expect(body2).toBe(body1); // identical string reused, not re-serialized differently
  });
});

describe('getFacetCounts', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  it('GETs /api/facets/counts without year parameter', async () => {
    const payload = {
      type: { image: 42, animation: 7, video: 0 },
      imported: { last_7_days: 10, last_30_days: 25, this_year: 100 },
      created: { last_7_days: 8, last_30_days: 20, this_year: 90 },
      modified: { last_7_days: 5, last_30_days: 15, this_year: 80 },
    };
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(
        new Response(JSON.stringify(payload), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    const counts = await api.getFacetCounts();
    expect(fetchMock).toHaveBeenCalledWith('/api/facets/counts');
    expect(counts.type.image).toBe(42);
    expect(counts.type.animation).toBe(7);
    expect(counts.type.video).toBe(0);
    expect(counts.imported.last_7_days).toBe(10);
    expect(counts.imported.this_year).toBe(100);
    expect(counts.created.last_30_days).toBe(20);
    expect(counts.modified.last_7_days).toBe(5);
  });

  it('GETs /api/facets/counts?year=YYYY when year is provided', async () => {
    const payload = {
      type: { image: 1, animation: 0, video: 0 },
      imported: { last_7_days: 1, last_30_days: 1, this_year: 1 },
      created: { last_7_days: 0, last_30_days: 0, this_year: 0 },
      modified: { last_7_days: 0, last_30_days: 0, this_year: 0 },
    };
    const fetchMock = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(
        new Response(JSON.stringify(payload), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    const counts = await api.getFacetCounts(2026);
    expect(fetchMock).toHaveBeenCalledWith('/api/facets/counts?year=2026');
    expect(counts.imported.this_year).toBe(1);
  });
});
