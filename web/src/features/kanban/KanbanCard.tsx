import { ArrowLeft, ArrowRight, MessageSquare } from "lucide-react";
import type { BoardIssueItem, IssueStatus } from "../../api/issues";
import { getColumnMeta, getNextStatus, getPrevStatus } from "./boardLogic";
import { LabelPill } from "./LabelPill";

interface KanbanCardProps {
  item: BoardIssueItem;
  isSelected: boolean;
  isDragging: boolean;
  dropIndicator: "before" | "after" | null;
  onSelect: (issueId: string) => void;
  onQuickMove: (issueId: string, targetStatus: IssueStatus) => void;
  onDragStart: (e: React.DragEvent<HTMLDivElement>, issueId: string) => void;
  onDragEnd: () => void;
  onDragOverCard: (e: React.DragEvent<HTMLDivElement>, issueId: string) => void;
  onDropOnCard: (e: React.DragEvent<HTMLDivElement>, issueId: string) => void;
}

export function KanbanCard({
  item,
  isSelected,
  isDragging,
  dropIndicator,
  onSelect,
  onQuickMove,
  onDragStart,
  onDragEnd,
  onDragOverCard,
  onDropOnCard,
}: KanbanCardProps) {
  const { issue, commentCount } = item;
  const prevStatus = getPrevStatus(issue.status);
  const nextStatus = getNextStatus(issue.status);
  const labels = issue.labels ?? [];

  return (
    <div className="relative">
      {dropIndicator === "before" && (
        <div
          className="pointer-events-none absolute -top-1.5 right-1 left-1 z-10 h-0.5 rounded-full bg-[var(--accent)]"
          aria-hidden="true"
        />
      )}

      <div
        role="button"
        tabIndex={0}
        draggable
        data-testid={`kanban-card-${issue.number}`}
        onClick={() => onSelect(issue.id)}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            onSelect(issue.id);
          }
        }}
        onDragStart={(e) => onDragStart(e, issue.id)}
        onDragEnd={onDragEnd}
        onDragOver={(e) => onDragOverCard(e, issue.id)}
        onDrop={(e) => onDropOnCard(e, issue.id)}
        className={`group relative cursor-pointer select-none rounded-xl border p-3 transition-all duration-150 ${
          isDragging
            ? "scale-[0.98] border-[var(--accent)] bg-[var(--bg-surface)] opacity-45"
            : isSelected
              ? "border-[var(--accent)] bg-[var(--bg-surface-elevated)] shadow-[0_0_0_1px_var(--accent)]"
              : "border-[var(--border-subtle)] bg-[var(--bg-surface)] shadow-[var(--shadow-sm)] hover:border-[var(--border-strong)] hover:bg-[var(--bg-surface-elevated)]"
        }`}
      >
        {/* Top metadata row: #N, optional comment count, and right-aligned quick-move arrows */}
        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-2 text-[0.71875rem] text-[var(--text-muted)]">
            <span className="font-mono font-medium tabular-nums">#{issue.number}</span>
            {commentCount > 0 && (
              <span
                className="inline-flex items-center gap-1 tabular-nums"
                title={`${commentCount} ${commentCount === 1 ? "comment" : "comments"}`}
              >
                <MessageSquare className="h-3 w-3" />
                {commentCount}
              </span>
            )}
          </div>

          <div
            className="flex items-center gap-0.5 opacity-0 transition-opacity duration-100 group-hover:opacity-100 group-focus-within:opacity-100"
            onClick={(e) => e.stopPropagation()}
          >
            {prevStatus && (
              <button
                type="button"
                aria-label={`Move #${issue.number} to ${getColumnMeta(prevStatus).label}`}
                title={`Move to ${getColumnMeta(prevStatus).label}`}
                onClick={(e) => {
                  e.stopPropagation();
                  onQuickMove(issue.id, prevStatus);
                }}
                className="inline-flex h-6 w-6 items-center justify-center rounded-md text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              >
                <ArrowLeft className="h-3.5 w-3.5" />
              </button>
            )}
            {nextStatus && (
              <button
                type="button"
                aria-label={`Move #${issue.number} to ${getColumnMeta(nextStatus).label}`}
                title={`Move to ${getColumnMeta(nextStatus).label}`}
                onClick={(e) => {
                  e.stopPropagation();
                  onQuickMove(issue.id, nextStatus);
                }}
                className="inline-flex h-6 w-6 items-center justify-center rounded-md text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              >
                <ArrowRight className="h-3.5 w-3.5" />
              </button>
            )}
          </div>
        </div>

        {/* Crisp title */}
        <div className="mt-1.5 line-clamp-3 text-[0.84375rem] font-medium leading-snug text-[var(--text-primary)]">
          {issue.title}
        </div>

        {/* Colored label pills */}
        {labels.length > 0 && (
          <div className="mt-2.5 flex flex-wrap gap-1.5">
            {labels.map((label) => (
              <LabelPill key={label.id} name={label.name} color={label.color} size="xs" />
            ))}
          </div>
        )}
      </div>

      {dropIndicator === "after" && (
        <div
          className="pointer-events-none absolute right-1 -bottom-1.5 left-1 z-10 h-0.5 rounded-full bg-[var(--accent)]"
          aria-hidden="true"
        />
      )}
    </div>
  );
}
