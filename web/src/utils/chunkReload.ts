/**
 * After a redeploy, lazily loaded route chunks from the old build are gone (their hashed names
 * changed), so the first navigation to a not-yet-loaded view fails. Vite reports that as
 * `vite:preloadError`: reload once to pick up the new `index.html`. The sessionStorage guard
 * stops a reload loop when the chunk is missing for another reason; the error then reaches
 * the `LazyView` error boundary, which offers a manual reload.
 */
const RELOAD_AT_KEY = "horsie_chunk_reload_at";
const RELOAD_GUARD_MS = 30_000;

export function shouldReloadForChunkError(now: number, storage: Storage): boolean {
  let last = 0;
  try {
    last = Number(storage.getItem(RELOAD_AT_KEY) ?? 0);
    if (now - last < RELOAD_GUARD_MS) return false;
    storage.setItem(RELOAD_AT_KEY, String(now));
  } catch {
    // No storage: we can't guard against loops, so don't auto-reload.
    return false;
  }
  return true;
}

export function installChunkReloadHandler(win: Window = window) {
  win.addEventListener("vite:preloadError", (event) => {
    if (shouldReloadForChunkError(Date.now(), win.sessionStorage)) {
      event.preventDefault();
      win.location.reload();
    }
  });
}
