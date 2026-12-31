import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";

interface DirtyContextValue {
  setDirty: (key: string, dirty: boolean) => void;
  anyDirty: boolean;
}

const DirtyContext = createContext<DirtyContextValue | null>(null);

export const UNSAVED_CHANGES_PROMPT = "You have unsaved changes. Discard them?";

/** Collects unsaved-edit flags from every settings form below it. */
export function SettingsDirtyProvider({
  children,
  onDirtyChange,
}: {
  children: ReactNode;
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const [dirtyKeys, setDirtyKeys] = useState<ReadonlySet<string>>(() => new Set());
  const anyDirty = dirtyKeys.size > 0;
  // A nested provider also reports its aggregate to the enclosing one.
  useReportDirty(anyDirty);
  useEffect(() => {
    onDirtyChange?.(anyDirty);
  }, [onDirtyChange, anyDirty]);
  const onDirtyChangeRef = useRef(onDirtyChange);
  onDirtyChangeRef.current = onDirtyChange;
  useEffect(() => () => onDirtyChangeRef.current?.(false), []);

  const setDirty = useCallback((key: string, dirty: boolean) => {
    setDirtyKeys((prev) => {
      if (prev.has(key) === dirty) return prev;
      const next = new Set(prev);
      if (dirty) next.add(key);
      else next.delete(key);
      return next;
    });
  }, []);

  const value = useMemo(() => ({ setDirty, anyDirty }), [setDirty, anyDirty]);
  return <DirtyContext.Provider value={value}>{children}</DirtyContext.Provider>;
}

/** Reports this form's unsaved state; cleared automatically on unmount. No-op outside a provider. */
export function useReportDirty(dirty: boolean) {
  const ctx = useContext(DirtyContext);
  const key = useId();
  const setDirty = ctx?.setDirty;
  // Layout effects: the provider's aggregate updates in the same commit as the form, so no
  // handler (tab switch, Esc, Back) can run in between against a stale "dirty" and prompt for
  // edits that were just saved. With passive effects that gap made settings.test.tsx flaky.
  useLayoutEffect(() => {
    setDirty?.(key, dirty);
  }, [setDirty, key, dirty]);
  useLayoutEffect(() => () => setDirty?.(key, false), [setDirty, key]);
}

export function useAnySettingsDirty(): boolean {
  return useContext(DirtyContext)?.anyDirty ?? false;
}

/** Returns true when it's OK to discard edits (nothing dirty, or the user confirmed). */
export function confirmDiscard(anyDirty: boolean): boolean {
  return !anyDirty || window.confirm(UNSAVED_CHANGES_PROMPT);
}
