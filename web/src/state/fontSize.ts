import { useCallback, useEffect, useState } from "react";

/**
 * UI text size. Applied as the root font-size (see `html[data-font-size]` in index.css), so
 * every rem-based size scales with it: Tailwind spacing and text utilities, and the app's
 * `text-[…rem]` sizes. Stored per browser: the server settings have no UI font-size field.
 */
export type FontSizePreference = "small" | "default" | "large" | "xlarge";

export const FONT_SIZE_STORAGE_KEY = "horsie_font_size";

export const FONT_SIZE_OPTIONS: ReadonlyArray<{
  value: FontSizePreference;
  label: string;
  /** Root font-size in px at a 16px browser default (matches index.css). */
  rootPx: number;
}> = [
  { value: "small", label: "Small", rootPx: 14 },
  { value: "default", label: "Default", rootPx: 16 },
  { value: "large", label: "Large", rootPx: 18 },
  { value: "xlarge", label: "Extra large", rootPx: 20 },
];

export function isFontSizePreference(value: unknown): value is FontSizePreference {
  return FONT_SIZE_OPTIONS.some((o) => o.value === value);
}

export function readStoredFontSize(): FontSizePreference {
  try {
    const raw = window.localStorage.getItem(FONT_SIZE_STORAGE_KEY);
    if (isFontSizePreference(raw)) return raw;
  } catch {
    // Storage unavailable (e.g. private browsing): use the default.
  }
  return "default";
}

export function applyFontSize(pref: FontSizePreference) {
  const root = document.documentElement;
  if (pref === "default") {
    delete root.dataset.fontSize;
  } else {
    root.dataset.fontSize = pref;
  }
}

/**
 * Applies the stored size and follows changes made in other tabs. Call before the first render
 * so the UI never paints at the wrong size.
 */
export function initFontSize() {
  applyFontSize(readStoredFontSize());
  window.addEventListener("storage", (e) => {
    if (e.key === FONT_SIZE_STORAGE_KEY || e.key === null) applyFontSize(readStoredFontSize());
  });
}

/** The current preference and a setter that applies and persists it, synced across tabs. */
export function useFontSize(): [FontSizePreference, (pref: FontSizePreference) => void] {
  const [pref, setPrefState] = useState<FontSizePreference>(readStoredFontSize);

  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (e.key === FONT_SIZE_STORAGE_KEY || e.key === null) setPrefState(readStoredFontSize());
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, []);

  const setPref = useCallback((next: FontSizePreference) => {
    setPrefState(next);
    applyFontSize(next);
    try {
      if (next === "default") {
        window.localStorage.removeItem(FONT_SIZE_STORAGE_KEY);
      } else {
        window.localStorage.setItem(FONT_SIZE_STORAGE_KEY, next);
      }
    } catch {
      // Applied for this page load only.
    }
  }, []);

  return [pref, setPref];
}
