/**
 * One budget for the full sign-in, including reading response bodies and the
 * desktop bridge. The bridge itself cannot be cancelled. A late reply must
 * check signal.aborted before starting a new request or updating the UI.
 */
export async function withConnectionDeadline<T>(
  open: (signal: AbortSignal) => Promise<T>,
  controller = new AbortController(),
): Promise<T> {
  const { signal } = controller;
  const stopped = new Promise<never>((_, reject) => {
    const fail = () => reject(signal.reason ?? new DOMException('Cancelled', 'AbortError'));
    if (signal.aborted) fail();
    else signal.addEventListener('abort', fail, { once: true });
  });
  const timer = setTimeout(
    () =>
      controller.abort(
        new Error('Connection timed out. Check that the library server is running and try again.'),
      ),
    15_000,
  );
  try {
    return await Promise.race([stopped, open(signal)]);
  } finally {
    clearTimeout(timer);
    // A failed request may have siblings still waiting on the same server.
    controller.abort();
  }
}
