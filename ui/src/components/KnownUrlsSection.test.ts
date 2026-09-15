import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import { flushSync } from 'svelte';
import * as api from '../lib/api';
import KnownUrlsSection from './KnownUrlsSection.svelte';

vi.mock('../lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof api>();
  return {
    ...actual,
    fileUrls: vi.fn(),
  };
});

const httpUrl = { url: 'https://example.com/posts/1', origin: 'danbooru' };
const bareUrl = { url: 'https://twitter.com/x/status/9' };

describe('KnownUrlsSection', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.fileUrls).mockResolvedValue([]);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it('renders nothing when there are no URLs (empty state hidden)', async () => {
    vi.mocked(api.fileUrls).mockResolvedValue([]);
    render(KnownUrlsSection, { hash: 'abc' });
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.queryByRole('button', { name: 'Known URLs' })).not.toBeInTheDocument();
  });

  it('collapsed by default; expands to list URLs with an origin chip', async () => {
    vi.mocked(api.fileUrls).mockResolvedValue([httpUrl]);
    render(KnownUrlsSection, { hash: 'abc' });

    const header = await screen.findByRole('button', { name: 'Known URLs' });
    // Collapsed by default — the URL row is not yet rendered.
    expect(screen.queryByText(httpUrl.url)).not.toBeInTheDocument();

    await fireEvent.click(header);

    expect(screen.getByText(httpUrl.url)).toBeInTheDocument();
    // Origin chip is surfaced.
    expect(screen.getByText('danbooru')).toBeInTheDocument();
  });

  it('open action calls window.open for an http(s) URL', async () => {
    const openSpy = vi.spyOn(window, 'open').mockImplementation(() => null);
    vi.mocked(api.fileUrls).mockResolvedValue([httpUrl]);
    render(KnownUrlsSection, { hash: 'abc' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Known URLs' }));
    await fireEvent.click(screen.getByRole('button', { name: `Open ${httpUrl.url} in browser` }));

    expect(openSpy).toHaveBeenCalledWith(httpUrl.url, '_blank', 'noopener,noreferrer');
  });

  it('copy action writes the URL to the clipboard', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.assign(navigator, { clipboard: { writeText } });
    vi.mocked(api.fileUrls).mockResolvedValue([bareUrl]);
    render(KnownUrlsSection, { hash: 'abc' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Known URLs' }));
    await fireEvent.click(screen.getByRole('button', { name: `Copy ${bareUrl.url}` }));

    expect(writeText).toHaveBeenCalledWith(bareUrl.url);
  });

  it('never renders an open control for a non-http(s) URL and never opens it', async () => {
    const openSpy = vi.spyOn(window, 'open').mockImplementation(() => null);
    // A hostile stored row: a javascript: URL must be inert.
    vi.mocked(api.fileUrls).mockResolvedValue([{ url: 'javascript:alert(1)' }]);
    render(KnownUrlsSection, { hash: 'abc' });

    await fireEvent.click(await screen.findByRole('button', { name: 'Known URLs' }));

    // The URL text still renders (escaped), but no open affordance exists.
    expect(screen.getByText('javascript:alert(1)')).toBeInTheDocument();
    expect(
      screen.queryByRole('button', { name: 'Open javascript:alert(1) in browser' }),
    ).not.toBeInTheDocument();
    expect(openSpy).not.toHaveBeenCalled();
  });

  it('reloads when refreshTick changes', async () => {
    vi.mocked(api.fileUrls).mockResolvedValue([httpUrl]);
    const { rerender } = render(KnownUrlsSection, { hash: 'abc', refreshTick: 0 });

    await screen.findByRole('button', { name: 'Known URLs' });
    expect(api.fileUrls).toHaveBeenCalledTimes(1);

    await rerender({ hash: 'abc', refreshTick: 1 });
    await vi.waitFor(() => expect(api.fileUrls).toHaveBeenCalledTimes(2));
  });

  it('shows a loading line while the first fetch outlives the grace period', async () => {
    vi.useFakeTimers();
    vi.mocked(api.fileUrls).mockImplementation(() => new Promise(() => {}));
    render(KnownUrlsSection, { hash: 'abc' });
    await vi.advanceTimersByTimeAsync(200);
    flushSync();
    expect(screen.getByText('loading known urls')).toBeInTheDocument();
    // Regression: pending.start() reads `shown`, so the load $effect must not
    // pick up a dependency on it — else the 150ms delay-timer flip re-runs the
    // effect and issues a second identical fetch.
    expect(api.fileUrls).toHaveBeenCalledTimes(1);
  });

  it('a warm empty response never paints the loading line', async () => {
    vi.useFakeTimers();
    vi.mocked(api.fileUrls).mockResolvedValue([]);
    render(KnownUrlsSection, { hash: 'abc' });
    await vi.advanceTimersByTimeAsync(200);
    flushSync();
    expect(screen.queryByText('loading known urls')).toBeNull();
  });

  it('stays quiet until the delay elapses, then shows the loading line', async () => {
    vi.useFakeTimers();
    vi.mocked(api.fileUrls).mockImplementation(() => new Promise(() => {}));
    render(KnownUrlsSection, { hash: 'abc' });

    await vi.advanceTimersByTimeAsync(100);
    flushSync();
    expect(screen.queryByText('loading known urls')).toBeNull();

    await vi.advanceTimersByTimeAsync(100);
    flushSync();
    expect(screen.getByText('loading known urls')).toBeInTheDocument();
  });
});
