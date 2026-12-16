// Timers for deadlines of any length. Node runs a setTimeout or AbortSignal.timeout of more than
// 2^31-1 ms (about 24.8 days) after 1 ms, with a TimeoutOverflowWarning, and AbortSignal.timeout
// throws a RangeError beyond 2^32-1 ms; protocol deadlines go up to 2^53-1 ms. These helpers chain
// timers of at most MAX_TIMER_MS instead.

/** The longest delay setTimeout honours. */
export const MAX_TIMER_MS = 2 ** 31 - 1;

/**
 * Calls fire once at the time at (milliseconds since the epoch, as Date.now gives), or at once when
 * that time has passed, and returns a function that cancels it. Timers of at most limit ms are
 * chained until the time is reached; they keep the process alive only when keepAlive is true.
 */
export function fireAt(at: number, fire: () => void, options: { limit?: number; keepAlive?: boolean } = {}): () => void {
  const limit = options.limit ?? MAX_TIMER_MS;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let cancelled = false;
  const arm = () => {
    if (cancelled) return;
    const left = at - Date.now();
    if (!(left > limit)) {
      timer = setTimeout(() => {
        if (!cancelled) fire();
      }, Math.max(0, Number.isNaN(left) ? 0 : left));
    } else {
      timer = setTimeout(arm, limit);
    }
    if (options.keepAlive !== true) timer.unref?.();
  };
  arm();
  return () => {
    cancelled = true;
    if (timer !== undefined) clearTimeout(timer);
  };
}

/**
 * A signal that aborts with a TimeoutError after ms, as AbortSignal.timeout does, for any ms up to
 * Infinity (which never aborts).
 */
export function timeoutSignal(ms: number, limit = MAX_TIMER_MS): AbortSignal {
  const abort = new AbortController();
  if (ms === Infinity) return abort.signal;
  fireAt(Date.now() + Math.max(0, ms), () => abort.abort(new DOMException("The operation was aborted due to timeout", "TimeoutError")), { limit });
  return abort.signal;
}
