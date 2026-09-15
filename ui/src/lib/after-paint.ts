/** Resolves once the browser has painted the frame that carries the pending
 *  DOM change. One rAF callback still runs *before* the next paint, so work
 *  started there blocks the very frame it was meant to let through; the
 *  second callback fires after that paint. Falls back to a macrotask where
 *  rAF is unavailable (non-visual jsdom). */
export function afterPaint(): Promise<void> {
  return new Promise<void>((resolve) => {
    if (typeof requestAnimationFrame !== 'function') {
      setTimeout(resolve, 0);
      return;
    }
    requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
  });
}
