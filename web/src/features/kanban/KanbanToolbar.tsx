import { Plus } from "lucide-react";
import { useState } from "react";
import { ViewHeader, ViewTitle } from "../../components/ViewHeader";

interface KanbanToolbarProps {
  spaceName: string;
  totalCount: number;
  filteredCount: number;
  hasActiveFilter: boolean;
  onQuickAdd: (title: string) => Promise<void>;
  creating: boolean;
}

export function KanbanToolbar({
  spaceName,
  totalCount,
  filteredCount,
  hasActiveFilter,
  onQuickAdd,
  creating,
}: KanbanToolbarProps) {
  const [quickTitle, setQuickTitle] = useState("");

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
    <ViewHeader
      title={
        <div className="flex min-w-0 items-center gap-2">
          <ViewTitle title={`${spaceName} Issues`}>Issues</ViewTitle>
          <span
            data-testid="kanban-issue-count"
            className="shrink-0 rounded-full bg-[var(--bg-hover)] px-2 py-0.5 text-[0.71875rem] font-medium tabular-nums text-[var(--text-secondary)]"
          >
            {hasActiveFilter ? `${filteredCount} of ${totalCount}` : totalCount}
          </span>
        </div>
      }
      overflowActions={
        <form
          onSubmit={handleQuickAddSubmit}
          className="relative flex w-full items-center @3xl:w-[15rem] @5xl:w-[18rem]"
        >
          <Plus className="pointer-events-none absolute left-2.5 h-3.5 w-3.5 text-[var(--text-muted)]" />
          <input
            type="text"
            value={quickTitle}
            onChange={(e) => setQuickTitle(e.target.value)}
            disabled={creating}
            placeholder="Quick add to Todo…"
            aria-label="Quick add issue to Todo"
            className="h-7 w-full rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-input)] pr-10 pl-8 text-[0.78125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] transition-colors focus:border-[var(--accent)]"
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
      }
    />
  );
}
