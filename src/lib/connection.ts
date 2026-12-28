/**
 * One budget for the full sign-in, including reading response bodies and the
 * desktop bridge. The bridge itself cannot be cancelled. A late reply must
 * check signal.aborted before starting a new request or updating the UI.
 */
export function withConnectionDeadline<T>(
  open: (signal: AbortSignal) => Promise<T>,
  controller = new AbortController(),
): Promise<T> {
  return withDeadline(
    open,
    15_000,
    'Connection timed out. Check that the library server is running and try again.',
    controller,
  );
}

export async function withDeadline<T>(
  open: (signal: AbortSignal) => Promise<T>,
  milliseconds: number,
  message: string,
  controller = new AbortController(),
): Promise<T> {
  const { signal } = controller;
  if (signal.aborted) throw signal.reason ?? new DOMException('Cancelled', 'AbortError');
  const stopped = new Promise<never>((_, reject) => {
    const fail = () => reject(signal.reason ?? new DOMException('Cancelled', 'AbortError'));
    signal.addEventListener('abort', fail, { once: true });
  });
  const timer = setTimeout(() => controller.abort(new Error(message)), milliseconds);
  try {
    return await Promise.race([stopped, open(signal)]);
  } finally {
    clearTimeout(timer);
    // A failed request may have siblings still waiting on the same server.
    controller.abort();
  }
}
