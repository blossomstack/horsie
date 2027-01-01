import { Search, SlidersHorizontal, X } from "lucide-react";
import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import type { IssueLabel } from "../../api/issues";
import { isEditableTarget } from "../../utils/keyboard";
import {
  applyAutocompleteSuggestion,
  getAutocompleteContext,
  hasQueryToken,
  toggleQueryToken,
  type AutocompleteSuggestion,
} from "./queryParser";

export interface KanbanFilterBarProps {
  query: string;
  onQueryChange: (q: string) => void;
  spaceLabels: readonly IssueLabel[];
}

export function KanbanFilterBar({
  query,
  onQueryChange,
  spaceLabels,
}: KanbanFilterBarProps) {
  const [dropdownOpen, setDropdownOpen] = useState(false);
  const [cursorPos, setCursorPos] = useState(query.length);
  const [activeIndex, setActiveIndex] = useState(0);

  const containerRef = useRef<HTMLDivElement | null>(null);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const suppressNextFocusOpenRef = useRef(false);
  const listboxId = useId();

  // Keep cursorPos clamped when query changes externally (e.g. space switch or clear)
  const effectiveCursor = Math.min(cursorPos, query.length);

  const context = useMemo(
    () => getAutocompleteContext(query, effectiveCursor, spaceLabels),
    [query, effectiveCursor, spaceLabels],
  );

  const suggestions = context.suggestions;
  const clampedActiveIndex =
    suggestions.length > 0 ? Math.min(activeIndex, suggestions.length - 1) : -1;

  const showDropdown =
    dropdownOpen && (suggestions.length > 0 || Boolean(context.emptyMessage));

  const activeOptionId =
    showDropdown && clampedActiveIndex >= 0
      ? `${listboxId}-opt-${clampedActiveIndex}`
      : undefined;

  const isOpenActive = useMemo(() => hasQueryToken(query, "is:open"), [query]);

  // Close autocomplete popover on outside click
  useEffect(() => {
    if (!dropdownOpen) return;
    const onPointerDown = (e: MouseEvent) => {
      if (containerRef.current && !containerRef.current.contains(e.target as Node)) {
        setDropdownOpen(false);
      }
    };
    document.addEventListener("mousedown", onPointerDown);
    return () => document.removeEventListener("mousedown", onPointerDown);
  }, [dropdownOpen]);

  // Global `/` shortcut focuses the filter bar when not typing in an editable element
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "/" || e.metaKey || e.ctrlKey || e.altKey) return;
      if (isEditableTarget(e.target)) return;
      const input = inputRef.current;
      if (!input) return;
      e.preventDefault();
      input.focus();
      const pos = input.value.length;
      setCursorPos(pos);
      setActiveIndex(0);
      setDropdownOpen(true);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  const syncCursorFromInput = useCallback(() => {
    const input = inputRef.current;
    if (!input) return;
    const pos = input.selectionStart ?? input.value.length;
    setCursorPos(pos);
  }, []);

  const handleSelectSuggestion = useCallback(
    (suggestion: AutocompleteSuggestion) => {
      const { nextValue, nextCursor } = applyAutocompleteSuggestion(
        query,
        context.replaceStart,
        context.replaceEnd,
        suggestion.insertText,
      );
      const keepOpen = Boolean(suggestion.keepOpen);
      onQueryChange(nextValue);
      setCursorPos(nextCursor);
      setActiveIndex(0);
      setDropdownOpen(keepOpen);

      const input = inputRef.current;
      if (input) {
        if (!keepOpen && document.activeElement !== input) {
          suppressNextFocusOpenRef.current = true;
        }
        input.focus();
        queueMicrotask(() => {
          if (document.activeElement === input) {
            input.setSelectionRange(nextCursor, nextCursor);
          }
        });
      }
    },
    [query, context.replaceStart, context.replaceEnd, onQueryChange],
  );

  const handleKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "ArrowDown") {
      if (showDropdown && suggestions.length > 0) {
        e.preventDefault();
        setActiveIndex((prev) => (prev + 1) % suggestions.length);
      } else if (!dropdownOpen && (suggestions.length > 0 || context.emptyMessage)) {
        e.preventDefault();
        setActiveIndex(0);
        setDropdownOpen(true);
      }
      return;
    }

    if (e.key === "ArrowUp") {
      if (showDropdown && suggestions.length > 0) {
        e.preventDefault();
        setActiveIndex((prev) => (prev - 1 + suggestions.length) % suggestions.length);
      }
      return;
    }

    if ((e.key === "Enter" || e.key === "Tab") && showDropdown && clampedActiveIndex >= 0) {
      const selected = suggestions[clampedActiveIndex];
      if (selected) {
        e.preventDefault();
        handleSelectSuggestion(selected);
      }
      return;
    }

    if (e.key === "Escape") {
      e.preventDefault();
      if (showDropdown) {
        setDropdownOpen(false);
      } else {
        inputRef.current?.blur();
      }
    }
  };

  const handleClear = () => {
    onQueryChange("");
    setCursorPos(0);
    setActiveIndex(0);
    inputRef.current?.focus();
  };

  const handleOpenSuggestionsClick = () => {
    const input = inputRef.current;
    if (input) {
      if (document.activeElement !== input) {
        suppressNextFocusOpenRef.current = true;
      }
      input.focus();
      setCursorPos(input.selectionStart ?? input.value.length);
    }
    setActiveIndex(0);
    setDropdownOpen((prev) => !prev);
  };

  const handleToggleOpenPill = () => {
    const next = toggleQueryToken(query, "is:open");
    onQueryChange(next);
    setCursorPos(next.length);
  };

  return (
    <div
      data-testid="kanban-filter-bar"
      className="flex shrink-0 items-center gap-2 border-b border-[var(--border-subtle)] bg-[var(--bg-surface)] px-4 py-2"
    >
      <div ref={containerRef} className="relative flex min-w-0 flex-1 items-center">
        <button
          type="button"
          onMouseDown={(e) => e.preventDefault()}
          onClick={handleOpenSuggestionsClick}
          aria-label="Show filter suggestions"
          title="Filter suggestions"
          className="absolute left-2 inline-flex h-6 w-6 items-center justify-center rounded-md text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
        >
          <Search className="h-3.5 w-3.5" />
        </button>

        <input
          ref={inputRef}
          type="text"
          value={query}
          onChange={(e) => {
            onQueryChange(e.target.value);
            setCursorPos(e.target.selectionStart ?? e.target.value.length);
            setActiveIndex(0);
            setDropdownOpen(true);
          }}
          onFocus={() => {
            syncCursorFromInput();
            if (suppressNextFocusOpenRef.current) {
              suppressNextFocusOpenRef.current = false;
              return;
            }
            setActiveIndex(0);
            setDropdownOpen(true);
          }}
          onClick={syncCursorFromInput}
          onKeyUp={(e) => {
            if (
              e.key === "ArrowLeft" ||
              e.key === "ArrowRight" ||
              e.key === "Home" ||
              e.key === "End"
            ) {
              syncCursorFromInput();
            }
          }}
          onKeyDown={handleKeyDown}
          spellCheck={false}
          autoComplete="off"
          placeholder="Filter issues… is:open label:bug status:review #42"
          aria-label="Search issues"
          aria-autocomplete="list"
          aria-expanded={showDropdown}
          aria-controls={showDropdown ? listboxId : undefined}
          aria-activedescendant={activeOptionId}
          className="h-8 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-input)] pr-8 pl-9 font-mono text-[0.78125rem] text-[var(--text-primary)] placeholder:font-sans placeholder:text-[var(--text-muted)] transition-colors focus:border-[var(--accent)] focus:outline-none"
        />

        {query.length > 0 ? (
          <button
            type="button"
            onClick={handleClear}
            aria-label="Clear search"
            className="absolute right-1.5 inline-flex h-5 w-5 items-center justify-center rounded text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        ) : (
          <kbd
            aria-hidden="true"
            className="pointer-events-none absolute right-2 hidden rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 font-mono text-[0.625rem] text-[var(--text-muted)] sm:inline-block"
          >
            /
          </kbd>
        )}

        {showDropdown && (
          <div
            data-testid="kanban-filter-autocomplete"
            className="absolute top-full left-0 z-30 mt-1.5 w-full max-w-[30rem] rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] p-1.5 shadow-[var(--shadow-lg)]"
          >
            <div className="flex items-center justify-between gap-2 px-2 py-1">
              <span className="text-[0.6875rem] font-semibold uppercase tracking-wide text-[var(--text-muted)]">
                {context.heading}
              </span>
              <span className="hidden text-[0.65625rem] text-[var(--text-muted)] sm:inline">
                ↑↓ navigate · ↵ select · esc close
              </span>
            </div>

            {suggestions.length === 0 ? (
              <p className="px-2.5 py-3 text-center text-[0.75rem] text-[var(--text-muted)]">
                {context.emptyMessage}
              </p>
            ) : (
              <ul
                id={listboxId}
                role="listbox"
                aria-label={context.heading}
                className="max-h-60 space-y-0.5 overflow-y-auto"
              >
                {suggestions.map((item, idx) => {
                  const isActive = idx === clampedActiveIndex;
                  return (
                    <li key={item.id} role="presentation">
                      <button
                        id={`${listboxId}-opt-${idx}`}
                        type="button"
                        role="option"
                        aria-selected={isActive}
                        onMouseDown={(e) => e.preventDefault()}
                        onMouseEnter={() => setActiveIndex(idx)}
                        onClick={() => handleSelectSuggestion(item)}
                        className={`flex w-full items-center justify-between gap-3 rounded-lg px-2.5 py-1.5 text-left text-[0.78125rem] transition-colors ${
                          isActive
                            ? "bg-[var(--accent-soft)] text-[var(--text-primary)]"
                            : "text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
                        }`}
                      >
                        <span className="flex min-w-0 items-center gap-2">
                          {item.dotColor && (
                            <span
                              className="h-2.5 w-2.5 shrink-0 rounded-full"
                              style={{ backgroundColor: item.dotColor }}
                            />
                          )}
                          <span className="truncate font-mono text-[0.75rem] font-medium">
                            {item.display}
                          </span>
                        </span>
                        {item.description && (
                          <span className="shrink-0 truncate text-[0.71875rem] text-[var(--text-muted)]">
                            {item.description}
                          </span>
                        )}
                      </button>
                    </li>
                  );
                })}
              </ul>
            )}
          </div>
        )}
      </div>

      {/* Quick toggle pill for `is:open` */}
      <button
        type="button"
        onClick={handleToggleOpenPill}
        aria-pressed={isOpenActive}
        title="Toggle open issues (is:open)"
        className={`inline-flex h-8 shrink-0 items-center gap-1.5 rounded-lg border px-2.5 text-[0.75rem] font-medium transition-colors ${
          isOpenActive
            ? "border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent-text)]"
            : "border-[var(--border-subtle)] bg-[var(--bg-input)] text-[var(--text-secondary)] hover:border-[var(--border-strong)] hover:text-[var(--text-primary)]"
        }`}
      >
        <SlidersHorizontal className="h-3 w-3" />
        <span>is:open</span>
      </button>
    </div>
  );
}
