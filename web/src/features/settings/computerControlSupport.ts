import { useEffect, useState } from "react";
import type { HorsieApiClient } from "../../api";
import { useAppStore } from "../../state";

interface CcSupportEntry {
  promise: Promise<boolean>;
  value?: boolean;
  startedAt: number;
}

/** A settled probe is reused by mounts within this window; later mounts re-probe. */
const FRESH_MS = 60_000;

// One health probe per API client, shared by concurrent mounts (and StrictMode's second effect
// run). A failed probe is evicted so the next mount or window focus retries it.
const ccSupportCache = new WeakMap<HorsieApiClient, CcSupportEntry>();

/** The probe currently cached for `api`, without starting one. */
export function peekComputerControlSupport(api: HorsieApiClient): CcSupportEntry | undefined {
  return ccSupportCache.get(api);
}

/** The cached (or newly started) Computer Control capability probe for `api`. */
function loadComputerControlSupport(api: HorsieApiClient): CcSupportEntry {
  const cached = ccSupportCache.get(api);
  if (cached && (cached.value === undefined || Date.now() - cached.startedAt < FRESH_MS)) {
    return cached;
  }
  const entry: CcSupportEntry = {
    startedAt: Date.now(),
    promise: api.getHealth().then(
      (h) => (entry.value = h.capabilities?.computerControl === true),
      (err: unknown) => {
        if (ccSupportCache.get(api) === entry) ccSupportCache.delete(api);
        throw err;
      },
    ),
  };
  ccSupportCache.set(api, entry);
  return entry;
}

/** Whether the server supports Computer Control. Unknown/loading/failed counts as unsupported. */
export function useComputerControlSupported(): boolean {
  const { api } = useAppStore();
  const [supported, setSupported] = useState(() => ccSupportCache.get(api)?.value ?? false);
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    let cancelled = false;
    const retry = () => setAttempt((n) => n + 1);
    loadComputerControlSupport(api).promise.then(
      (value) => {
        if (!cancelled) setSupported(value);
      },
      () => {
        if (cancelled) return;
        setSupported(false);
        window.addEventListener("focus", retry, { once: true });
      },
    );
    return () => {
      cancelled = true;
      window.removeEventListener("focus", retry);
    };
  }, [api, attempt]);
  return supported;
}
