import { ArrowUpDown, Check } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { BoardIssueItem, IssueStatus } from "../../api/issues";
import {
  DEFAULT_LANE_SORT,
  getLaneSortOption,
  LANE_SORT_OPTIONS,
  type KanbanColumnMeta,
  type LaneSortMode,
} from "./boardLogic";
import { KanbanCard } from "./KanbanCard";

export interface DragDropTarget {
  status: IssueStatus;
  /** Insertion index within the column (0..items.length). */
  index: number;
  /** Which card is showing a before/after indicator, if any. */
  overIssueId?: string;
  position?: "before" | "after";
}

interface KanbanColumnProps {
  column: KanbanColumnMeta;
  items: BoardIssueItem[];
  sortMode: LaneSortMode;
  onSortModeChange: (status: IssueStatus, mode: LaneSortMode) => void;
  hasActiveFilter: boolean;
  selectedIssueId?: string;
  draggingIssueId: string | null;
  dropTarget: DragDropTarget | null;
  onSelectIssue: (issueId: string) => void;
  onQuickMove: (issueId: string, targetStatus: IssueStatus) => void;
  onDragStart: (e: React.DragEvent<HTMLDivElement>, issueId: string) => void;
  onDragEnd: () => void;
  onDragOverColumn: (e: React.DragEvent<HTMLElement>, status: IssueStatus) => void;
  onDropOnColumn: (e: React.DragEvent<HTMLElement>, status: IssueStatus) => void;
  onDragOverCard: (
    e: React.DragEvent<HTMLDivElement>,
    status: IssueStatus,
    issueId: string,
    cardIndex: number,
  ) => void;
  onDropOnCard: (
    e: React.DragEvent<HTMLDivElement>,
    status: IssueStatus,
    issueId: string,
    cardIndex: number,
  ) => void;
}

export function KanbanColumn({
  column,
  items,
  sortMode,
  onSortModeChange,
  hasActiveFilter,
  selectedIssueId,
  draggingIssueId,
  dropTarget,
  onSelectIssue,
  onQuickMove,
  onDragStart,
  onDragEnd,
  onDragOverColumn,
  onDropOnColumn,
  onDragOverCard,
  onDropOnCard,
}: KanbanColumnProps) {
  const [sortMenuOpen, setSortMenuOpen] = useState(false);
  const sortMenuRef = useRef<HTMLDivElement | null>(null);
  const sortButtonRef = useRef<HTMLButtonElement | null>(null);

  const isCustomSorted = sortMode !== DEFAULT_LANE_SORT;
  const activeSortOption = getLaneSortOption(sortMode);

  // Close sort popover on outside click or Escape
  useEffect(() => {
    if (!sortMenuOpen) return;
    const onPointerDown = (e: MouseEvent) => {
      if (sortMenuRef.current && !sortMenuRef.current.contains(e.target as Node)) {
        setSortMenuOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setSortMenuOpen(false);
        sortButtonRef.current?.focus();
      }
    };
    document.addEventListener("mousedown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [sortMenuOpen]);

  const isColumnDropActive =
    draggingIssueId !== null && dropTarget?.status === column.status;

  return (
    <section
      data-testid={`kanban-col-${column.status}`}
      aria-label={`${column.label} column`}
      onDragOver={(e) => onDragOverColumn(e, column.status)}
      onDrop={(e) => onDropOnColumn(e, column.status)}
      className={`flex h-full min-h-0 min-w-[14.5rem] flex-1 flex-col rounded-2xl border transition-colors duration-150 ${
        isColumnDropActive
          ? "border-[var(--accent)]/60 bg-[var(--accent-soft)]"
          : "border-[var(--border-subtle)] bg-[var(--bg-rail-space)]"
      }`}
    >
      {/* Column header */}
      <header className="flex shrink-0 items-center justify-between gap-2 px-3.5 py-2.5">
        <div className="flex min-w-0 items-center gap-2">
          <span
            className="h-2 w-2 shrink-0 rounded-full"
            style={{ backgroundColor: column.dotColor }}
            aria-hidden="true"
          />
          <h3 className="truncate text-[0.78125rem] font-semibold tracking-tight text-[var(--text-primary)]">
            {column.label}
          </h3>
        </div>

        <div className="flex shrink-0 items-center gap-1.5">
          {/* Per-lane sort menu */}
          <div className="relative" ref={sortMenuRef}>
            <button
              ref={sortButtonRef}
              type="button"
              data-testid={`kanban-col-sort-${column.status}`}
              data-sort-mode={sortMode}
              aria-label={`Sort ${column.label} issues`}
              aria-haspopup="menu"
              aria-expanded={sortMenuOpen}
              title={
                isCustomSorted
                  ? `Sorted by ${activeSortOption.label} — click to change`
                  : `Sort ${column.label}: ${activeSortOption.label}`
              }
              onClick={() => setSortMenuOpen((open) => !open)}
              className={`inline-flex h-6 items-center gap-1 rounded-md px-1.5 text-[0.6875rem] font-medium transition-colors ${
                isCustomSorted
                  ? "bg-[var(--accent-soft)] text-[var(--accent-text)] hover:bg-[var(--accent-soft)]/80"
                  : "text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              }`}
            >
              <ArrowUpDown className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />
              {isCustomSorted && (
                <span
                  data-testid={`kanban-col-sort-active-${column.status}`}
                  className="h-1.5 w-1.5 rounded-full bg-[var(--accent)]"
                  aria-hidden="true"
                />
              )}
            </button>

            {sortMenuOpen && (
              <div
                role="menu"
                aria-label={`Sort ${column.label} issues`}
                data-testid={`kanban-col-sort-menu-${column.status}`}
                className="absolute top-full right-0 z-30 mt-1 w-52 rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)] p-1 shadow-[var(--shadow-lg)]"
              >
                <div className="px-2.5 py-1 text-[0.6875rem] font-medium text-[var(--text-muted)]">
                  Sort {column.label}
                </div>
                {LANE_SORT_OPTIONS.map((option) => {
                  const isActive = option.value === sortMode;
                  return (
                    <button
                      key={option.value}
                      type="button"
                      role="menuitemradio"
                      aria-checked={isActive}
                      onClick={() => {
                        onSortModeChange(column.status, option.value);
                        setSortMenuOpen(false);
                      }}
                      className={`flex w-full items-center justify-between gap-2 rounded-lg px-2.5 py-1.5 text-left text-[0.75rem] transition-colors ${
                        isActive
                          ? "bg-[var(--accent-soft)] font-medium text-[var(--accent-text)]"
                          : "text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
                      }`}
                    >
                      <span className="truncate">{option.label}</span>
                      {isActive && <Check className="h-3.5 w-3.5 shrink-0" aria-hidden="true" />}
                    </button>
                  );
                })}
                {isCustomSorted && (
                  <div className="mt-1 border-t border-[var(--border-subtle)] px-2.5 pt-1.5 pb-1 text-[0.6875rem] leading-snug text-[var(--text-muted)]">
                    Switch to Priority to reorder
                  </div>
                )}
              </div>
            )}
          </div>

          <span
            data-testid={`kanban-col-count-${column.status}`}
            className="inline-flex h-5 min-w-[1.375rem] items-center justify-center rounded-full bg-[var(--bg-hover)] px-1.5 text-[0.6875rem] font-medium tabular-nums text-[var(--text-secondary)]"
          >
            {items.length}
          </span>
        </div>
      </header>

      {/* Scrollable card list */}
      <div className="flex min-h-0 flex-1 flex-col gap-2.5 overflow-y-auto px-2.5 pb-3">
        {items.length === 0 ? (
          <div
            className={`flex flex-1 flex-col items-center justify-center rounded-xl border border-dashed px-4 py-8 text-center text-[0.75rem] transition-colors ${
              isColumnDropActive
                ? "border-[var(--accent)] text-[var(--accent-text)]"
                : "border-[var(--border-subtle)] text-[var(--text-muted)]"
            }`}
          >
            {isColumnDropActive
              ? `Drop to move to ${column.label}`
              : hasActiveFilter
                ? "No matching issues"
                : "No issues"}
          </div>
        ) : (
          items.map((item, idx) => {
            const indicator =
              sortMode === DEFAULT_LANE_SORT &&
              dropTarget &&
              dropTarget.status === column.status &&
              dropTarget.overIssueId === item.issue.id
                ? (dropTarget.position ?? null)
                : null;
            return (
              <KanbanCard
                key={item.issue.id}
                item={item}
                isSelected={selectedIssueId === item.issue.id}
                isDragging={draggingIssueId === item.issue.id}
                dropIndicator={indicator}
                onSelect={onSelectIssue}
                onQuickMove={onQuickMove}
                onDragStart={onDragStart}
                onDragEnd={onDragEnd}
                onDragOverCard={(e, id) => onDragOverCard(e, column.status, id, idx)}
                onDropOnCard={(e, id) => onDropOnCard(e, column.status, id, idx)}
              />
            );
          })
        )}
      </div>
    </section>
  );
}
