import { Check, Filter, Plus, Search, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { IssueLabel, LabelMatchMode } from "../../api/issues";
import { revealInViewHeader, ViewHeader, ViewTitle } from "../../components/ViewHeader";
import { LabelPill } from "./LabelPill";

interface KanbanToolbarProps {
  spaceName: string;
  totalCount: number;
  filteredCount: number;
  query: string;
  onQueryChange: (q: string) => void;
  spaceLabels: IssueLabel[];
  selectedLabels: string[];
  labelMatch: LabelMatchMode;
  onToggleLabel: (labelName: string) => void;
  onLabelMatchChange: (mode: LabelMatchMode) => void;
  onClearLabelFilters: () => void;
  onClearFilters: () => void;
  onQuickAdd: (title: string) => Promise<void>;
  creating: boolean;
}

export function KanbanToolbar({
  spaceName,
  totalCount,
  filteredCount,
  query,
  onQueryChange,
  spaceLabels,
  selectedLabels,
  labelMatch,
  onToggleLabel,
  onLabelMatchChange,
  onClearLabelFilters,
  onClearFilters,
  onQuickAdd,
  creating,
}: KanbanToolbarProps) {
  const [quickTitle, setQuickTitle] = useState("");
  const [labelMenuOpen, setLabelMenuOpen] = useState(false);
  const labelMenuRef = useRef<HTMLDivElement | null>(null);
  const searchInputRef = useRef<HTMLInputElement | null>(null);

  const hasActiveFilter = query.trim().length > 0 || selectedLabels.length > 0;

  // Close label filter popover on outside click or Esc
  useEffect(() => {
    if (!labelMenuOpen) return;
    const onPointerDown = (e: MouseEvent) => {
      if (labelMenuRef.current && !labelMenuRef.current.contains(e.target as Node)) {
        setLabelMenuOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setLabelMenuOpen(false);
      }
    };
    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [labelMenuOpen]);

  // `/` shortcut focuses search input when not typing in an input/textarea
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "/" || e.metaKey || e.ctrlKey || e.altKey) return;
      const target = e.target as HTMLElement | null;
      if (
        target &&
        (target.tagName === "INPUT" ||
          target.tagName === "TEXTAREA" ||
          target.isContentEditable)
      ) {
        return;
      }
      const input = searchInputRef.current;
      if (!input) return;
      e.preventDefault();
      // In a narrow title bar the search field sits in the collapsed "More" menu.
      revealInViewHeader(input);
      input.focus();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  const handleQuickAddSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = quickTitle.trim();
    if (!trimmed || creating) return;
    setQuickTitle("");
    try {
      await onQuickAdd(trimmed);
    } catch {
      // Restore draft if creation failed so user doesn't lose typing
      setQuickTitle(trimmed);
    }
  };

  return (
    <>
      <ViewHeader
        title={
          <div className="flex min-w-0 items-center gap-2">
            <ViewTitle title={`${spaceName} Issues`}>Issues</ViewTitle>
            <span className="shrink-0 rounded-full bg-[var(--bg-hover)] px-2 py-0.5 text-[0.71875rem] font-medium tabular-nums text-[var(--text-secondary)]">
              {hasActiveFilter ? `${filteredCount} of ${totalCount}` : totalCount}
            </span>
          </div>
        }
        overflowActions={
          <>
            {/* Quick-add input */}
            <form
              onSubmit={handleQuickAddSubmit}
              className="relative flex w-full items-center @3xl:w-[13rem] @5xl:w-[17rem]"
            >
              <Plus className="pointer-events-none absolute left-2.5 h-3.5 w-3.5 text-[var(--text-muted)]" />
              <input
                type="text"
                value={quickTitle}
                onChange={(e) => setQuickTitle(e.target.value)}
                disabled={creating}
                placeholder="Quick add to Todo…"
                aria-label="Quick add issue to Todo"
                className="h-7 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-input)] pr-8 pl-8 text-[0.78125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] transition-colors focus:border-[var(--accent)]"
              />
              {quickTitle.trim().length > 0 && (
                <button
                  type="submit"
                  disabled={creating}
                  className="absolute right-1.5 rounded-md bg-[var(--accent)] px-1.5 py-0.5 text-[0.65625rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:opacity-50"
                >
                  Add
                </button>
              )}
            </form>

            {/* Search input */}
            <div className="relative flex w-full items-center @3xl:w-[11rem] @5xl:w-[12.5rem]">
              <Search className="pointer-events-none absolute left-2.5 h-3.5 w-3.5 text-[var(--text-muted)]" />
              <input
                ref={searchInputRef}
                type="text"
                value={query}
                onChange={(e) => onQueryChange(e.target.value)}
                placeholder="Search issues…"
                aria-label="Search issues"
                className="h-7 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-input)] pr-7 pl-8 text-[0.78125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] transition-colors focus:border-[var(--accent)]"
              />
              {query ? (
                <button
                  type="button"
                  onClick={() => onQueryChange("")}
                  aria-label="Clear search"
                  className="absolute right-1.5 inline-flex h-5 w-5 items-center justify-center rounded text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                >
                  <X className="h-3 w-3" />
                </button>
              ) : (
                <kbd className="pointer-events-none absolute right-2 rounded bg-[var(--bg-kbd)] px-1 py-0.5 font-mono text-[0.625rem] text-[var(--text-muted)]">
                  /
                </kbd>
              )}
            </div>

            {/* Label filter dropdown */}
            <div className="relative" ref={labelMenuRef}>
              <button
                type="button"
                onClick={() => setLabelMenuOpen((open) => !open)}
                aria-expanded={labelMenuOpen}
                aria-label="Filter by labels"
                className={`inline-flex h-7 items-center gap-1.5 rounded-lg border px-2 text-[0.78125rem] font-medium transition-colors ${
                  selectedLabels.length > 0
                    ? "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent-text)]"
                    : "border-[var(--border-subtle)] bg-[var(--bg-input)] text-[var(--text-secondary)] hover:border-[var(--border-strong)] hover:text-[var(--text-primary)]"
                }`}
              >
                <Filter className="h-3.5 w-3.5" />
                <span>Labels</span>
                {selectedLabels.length > 0 && (
                  <span className="rounded-full bg-[var(--accent)] px-1.5 text-[0.65625rem] font-semibold tabular-nums text-white">
                    {selectedLabels.length}
                  </span>
                )}
              </button>

              {labelMenuOpen && (
                <div className="absolute right-0 z-30 mt-1.5 w-64 max-w-[calc(100vw-1rem)] rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)] p-2.5 shadow-[var(--shadow-md)]">
                  <div className="mb-2 flex items-center justify-between">
                    <span className="text-[0.6875rem] font-semibold uppercase tracking-wide text-[var(--text-muted)]">
                      Filter by label
                    </span>
                    <div
                      role="group"
                      aria-label="Label match mode"
                      className="inline-flex rounded-md border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-0.5 text-[0.6875rem]"
                    >
                      <button
                        type="button"
                        onClick={() => onLabelMatchChange("any")}
                        className={`rounded px-2 py-0.5 font-medium transition-colors ${
                          labelMatch === "any"
                            ? "bg-[var(--bg-surface)] text-[var(--text-primary)] shadow-[var(--shadow-sm)]"
                            : "text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                        }`}
                      >
                        Any
                      </button>
                      <button
                        type="button"
                        onClick={() => onLabelMatchChange("all")}
                        className={`rounded px-2 py-0.5 font-medium transition-colors ${
                          labelMatch === "all"
                            ? "bg-[var(--bg-surface)] text-[var(--text-primary)] shadow-[var(--shadow-sm)]"
                            : "text-[var(--text-muted)] hover:text-[var(--text-primary)]"
                        }`}
                      >
                        All
                      </button>
                    </div>
                  </div>

                  {spaceLabels.length === 0 ? (
                    <p className="py-3 text-center text-[0.75rem] text-[var(--text-muted)]">
                      No labels in this space yet.
                    </p>
                  ) : (
                    <div className="max-h-56 space-y-1 overflow-y-auto">
                      {spaceLabels.map((label) => {
                        const isSelected = selectedLabels.some(
                          (s) => s.toLowerCase() === label.name.toLowerCase(),
                        );
                        return (
                          <button
                            key={label.id}
                            type="button"
                            onClick={() => onToggleLabel(label.name)}
                            className={`flex w-full items-center justify-between rounded-lg px-2 py-1.5 text-left text-[0.78125rem] transition-colors ${
                              isSelected
                                ? "bg-[var(--accent-soft)] text-[var(--text-primary)]"
                                : "text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
                            }`}
                          >
                            <span className="flex min-w-0 items-center gap-2">
                              <span
                                className="h-2.5 w-2.5 shrink-0 rounded-full"
                                style={{ backgroundColor: label.color }}
                              />
                              <span className="truncate">{label.name}</span>
                            </span>
                            {isSelected && (
                              <Check className="h-3.5 w-3.5 shrink-0 text-[var(--accent)]" />
                            )}
                          </button>
                        );
                      })}
                    </div>
                  )}

                  {selectedLabels.length > 0 && (
                    <div className="mt-2 border-t border-[var(--border-subtle)] pt-2">
                      <button
                        type="button"
                        onClick={() => {
                          onClearLabelFilters();
                          setLabelMenuOpen(false);
                        }}
                        className="w-full rounded-md py-1 text-center text-[0.71875rem] font-medium text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                      >
                        Clear label filters
                      </button>
                    </div>
                  )}
                </div>
              )}
            </div>
          </>
        }
      />

      {/* Active filter pills strip */}
      {selectedLabels.length > 0 && (
        <div className="flex shrink-0 flex-wrap items-center gap-1.5 border-b border-[var(--border-subtle)] px-5 py-2">
          <span className="text-[0.6875rem] font-medium text-[var(--text-muted)]">
            Matching {labelMatch === "all" ? "all" : "any"}:
          </span>
          {selectedLabels.map((name) => {
            const meta = spaceLabels.find(
              (l) => l.name.toLowerCase() === name.toLowerCase(),
            );
            return (
              <LabelPill
                key={name}
                name={meta?.name ?? name}
                color={meta?.color ?? "#5b6ee1"}
                size="xs"
                active
                onRemove={() => onToggleLabel(name)}
              />
            );
          })}
          <button
            type="button"
            onClick={onClearFilters}
            className="ml-1 text-[0.71875rem] font-medium text-[var(--text-muted)] transition-colors hover:text-[var(--text-primary)]"
          >
            Clear all
          </button>
        </div>
      )}
    </>
  );
}
