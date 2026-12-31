import { Kanban } from "lucide-react";
import { useAppStore } from "../../state";

interface IssuesPlaceholderProps {
  spaceId: string;
  issueId?: string;
}

export function IssuesPlaceholder({ spaceId, issueId }: IssuesPlaceholderProps) {
  const { spaces, activeSpaceView } = useAppStore();
  const space = spaces.find((s) => s.id === spaceId);
  const openCount = activeSpaceView?.activeSpaceId === spaceId ? activeSpaceView.openIssueCount : 0;

  return (
    <div className="flex h-full flex-col items-center justify-center px-6 text-center">
      <div className="max-w-md">
        <div className="mx-auto flex h-12 w-12 items-center justify-center rounded-2xl border border-[var(--border-subtle)] bg-[var(--bg-surface)]">
          <Kanban className="h-5 w-5 text-[var(--accent)]" />
        </div>
        <h2 className="mt-4 text-[17px] font-semibold tracking-tight text-[var(--text-primary)]">
          {space ? `${space.name} Issues` : "Space Issues"}
        </h2>
        <p className="mt-1.5 text-[13px] leading-relaxed text-[var(--text-secondary)]">
          {issueId
            ? `Inspecting issue ${issueId}.`
            : `${openCount} open ${openCount === 1 ? "issue" : "issues"} tracked in this space.`}
        </p>
        <div className="mt-5 inline-flex items-center gap-2 rounded-full border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3 py-1 text-[11.5px] text-[var(--text-muted)]">
          <span className="h-1.5 w-1.5 rounded-full bg-[var(--accent)]" />
          Kanban board, drag-and-drop &amp; issue detail drawer arrive in Phase 3
        </div>
      </div>
    </div>
  );
}
