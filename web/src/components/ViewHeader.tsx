import { MoreHorizontal } from "lucide-react";
import {
  createContext,
  useContext,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { createPortal } from "react-dom";

/**
 * The app shell renders a single title bar per view (nav buttons, breadcrumb, title, actions).
 * Views fill it through <ViewHeader>, which portals into the shell bar's slots, so every view —
 * including its loading and error states — gets exactly one bar.
 */
export interface ViewHeaderSlots {
  titleSlot: HTMLElement | null;
  actionsSlot: HTMLElement | null;
  /** Hides the shell's default title while a view supplies its own. Returns the release. */
  claimTitle: () => () => void;
}

export const ViewHeaderContext = createContext<ViewHeaderSlots | null>(null);

/** Shell-side state for the slots: element refs plus the count of views overriding the title. */
export function useViewHeaderSlots() {
  const [titleSlot, setTitleSlot] = useState<HTMLElement | null>(null);
  const [actionsSlot, setActionsSlot] = useState<HTMLElement | null>(null);
  const [titleClaims, setTitleClaims] = useState(0);
  const [claimTitle] = useState(() => () => {
    setTitleClaims((n) => n + 1);
    return () => setTitleClaims((n) => n - 1);
  });
  return {
    slots: { titleSlot, actionsSlot, claimTitle },
    setTitleSlot,
    setActionsSlot,
    titleOverridden: titleClaims > 0,
  };
}

/** Standard title text for the shell bar (one `h1` per view). */
export function ViewTitle({ children, title }: { children: ReactNode; title?: string }) {
  return (
    <h1
      title={title}
      className="min-w-0 truncate text-[0.84375rem] font-semibold text-[var(--text-primary)]"
    >
      {children}
    </h1>
  );
}

interface ViewHeaderProps {
  /** Replaces the shell's default title. Should contain one <ViewTitle> (an h1). */
  title?: ReactNode;
  /** Always-visible actions, right-aligned. Keep them compact on phones. */
  actions?: ReactNode;
  /** Secondary actions: inline when the title bar is at least 48rem wide, else behind "More". */
  overflowActions?: ReactNode;
}

export function ViewHeader({ title, actions, overflowActions }: ViewHeaderProps) {
  const slots = useContext(ViewHeaderContext);
  const hasTitle = title !== undefined;
  const claimTitle = slots?.claimTitle;

  useLayoutEffect(() => {
    if (!hasTitle || !claimTitle) return;
    return claimTitle();
  }, [hasTitle, claimTitle]);

  const actionNodes =
    actions || overflowActions ? (
      <div className="flex shrink-0 items-center gap-1.5">
        {actions}
        {overflowActions && <OverflowActions>{overflowActions}</OverflowActions>}
      </div>
    ) : null;

  // Rendered on its own (unit tests, or outside the shell): fall back to an inline bar.
  if (!slots) {
    return (
      <div className="flex items-center justify-between gap-2">
        <div className="flex min-w-0 items-center gap-1.5">{title}</div>
        {actionNodes}
      </div>
    );
  }

  return (
    <>
      {hasTitle && slots.titleSlot && createPortal(title, slots.titleSlot)}
      {actionNodes && slots.actionsSlot && createPortal(actionNodes, slots.actionsSlot)}
    </>
  );
}

/**
 * Renders `children` once: inline when the title bar (a size container) is at least 48rem wide;
 * narrower (phones, or desktop with both rails open), collapsed into a popover opened by a
 * "More actions" button. Keeping a single instance preserves the children's state, refs
 * and accessible names (no duplicate controls).
 */
function OverflowActions({ children }: { children: ReactNode }) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    window.addEventListener("mousedown", onPointerDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onPointerDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [open]);

  return (
    <div ref={ref} className="@3xl:contents">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        aria-label="More actions"
        aria-expanded={open}
        className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md border border-[var(--border-subtle)] bg-[var(--bg-canvas)] text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] @3xl:hidden"
      >
        <MoreHorizontal className="h-4 w-4" />
      </button>
      <div
        data-testid="view-header-overflow"
        className={`${
          open
            ? "absolute top-full right-2 z-40 mt-1 flex w-[min(20rem,calc(100vw-1rem))] flex-col items-stretch gap-2 rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] p-2.5 shadow-[var(--shadow-lg)]"
            : "hidden"
        } @3xl:static @3xl:z-auto @3xl:mt-0 @3xl:flex @3xl:w-auto @3xl:flex-row @3xl:items-center @3xl:gap-1.5 @3xl:rounded-none @3xl:border-0 @3xl:bg-transparent @3xl:p-0 @3xl:shadow-none`}
      >
        {children}
      </div>
    </div>
  );
}
