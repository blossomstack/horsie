import type { BoardIssueItem, IssueStatus } from "../../api/issues";
import type { KanbanColumnMeta } from "./boardLogic";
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
      <header className="flex shrink-0 items-center justify-between px-3.5 py-2.5">
        <div className="flex items-center gap-2">
          <span
            className="h-2 w-2 rounded-full"
            style={{ backgroundColor: column.dotColor }}
            aria-hidden="true"
          />
          <h3 className="text-[0.78125rem] font-semibold tracking-tight text-[var(--text-primary)]">
            {column.label}
          </h3>
        </div>
        <span
          data-testid={`kanban-col-count-${column.status}`}
          className="inline-flex h-5 min-w-[1.375rem] items-center justify-center rounded-full bg-[var(--bg-hover)] px-1.5 text-[0.6875rem] font-medium tabular-nums text-[var(--text-secondary)]"
        >
          {items.length}
        </span>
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
