import { ChevronRight, Loader2, Sparkles, XOctagon } from "lucide-react";
import { memo, useState } from "react";
import { ThinkingBlock } from "./ThinkingBlock";
import { PageCard, ToolCallBlock } from "./ToolCallBlock";
import { activityErrorCount, activitySummary, type ActivityEntry } from "./timeline";
import type { LightboxImage, PageCardRef } from "./types";

interface ActivityGroupProps {
  entries: ActivityEntry[];
  inProgress: boolean;
  liveStatus: string | null;
  pageCards: PageCardRef[];
  spaceId?: string;
  onInspectSubagent?: (toolCallId: string) => void;
  onOpenLightbox?: (img: LightboxImage) => void;
}

/**
 * One collapsible row for a run of thoughts and tool calls (desktop `ActivityGroup`). Collapsed by
 * default; live turns render through the same row, so nothing jumps when the turn commits.
 */
export const ActivityGroup = memo(function ActivityGroup({
  entries,
  inProgress,
  liveStatus,
  pageCards,
  spaceId,
  onInspectSubagent,
  onOpenLightbox,
}: ActivityGroupProps) {
  const [expanded, setExpanded] = useState(false);
  const errorCount = activityErrorCount(entries);
  const hasEntries = entries.length > 0;
  const summary = hasEntries ? activitySummary(entries) : "Working…";
  const status = inProgress && hasEntries ? (liveStatus ?? "running…") : null;

  return (
    <div className="px-4 py-1.5" data-testid="activity-group" data-in-progress={inProgress}>
      <div className="overflow-hidden rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)]/60">
        <button
          type="button"
          onClick={() => hasEntries && setExpanded((v) => !v)}
          disabled={!hasEntries}
          aria-expanded={hasEntries ? expanded : undefined}
          className="flex w-full min-w-0 items-center gap-2 px-2.5 py-1.5 text-left text-[0.75rem] transition-colors enabled:hover:bg-[var(--bg-hover)] disabled:cursor-default"
        >
          {inProgress ? (
            <Loader2
              className="h-3.5 w-3.5 shrink-0 animate-spin text-[var(--accent)]"
              aria-label="In progress"
            />
          ) : (
            <Sparkles className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
          )}
          <span className="shrink-0 font-medium text-[var(--text-secondary)]">{summary}</span>
          {status && (
            <span
              data-testid="activity-live-status"
              className="min-w-0 truncate font-mono text-[0.6875rem] text-[var(--text-muted)]"
              title={status}
            >
              · {status}
            </span>
          )}
          <span className="ml-auto flex shrink-0 items-center gap-1.5">
            {errorCount > 0 && (
              <span
                className="inline-flex items-center gap-0.5 text-[0.6875rem] font-semibold text-[var(--status-danger)]"
                aria-label={`${errorCount} failed`}
              >
                <XOctagon className="h-3 w-3" />
                {errorCount}
              </span>
            )}
            {hasEntries && (
              <ChevronRight
                className={`h-3.5 w-3.5 text-[var(--text-muted)] transition-transform ${expanded ? "rotate-90" : ""}`}
              />
            )}
          </span>
        </button>

        {expanded && hasEntries && (
          <div
            data-testid="activity-entries"
            className="border-t border-[var(--border-subtle)] px-2 py-1"
          >
            {entries.map((entry) =>
              entry.kind === "thought" ? (
                <ThinkingBlock key={entry.id} text={entry.text} isStreaming={entry.streaming} />
              ) : (
                <ToolCallBlock
                  key={entry.id}
                  call={entry.call}
                  result={entry.result}
                  isRunning={entry.running}
                  durationMs={entry.durationMs}
                  spaceId={spaceId}
                  showPageCard={false}
                  onInspectSubagent={onInspectSubagent}
                  onOpenLightbox={onOpenLightbox}
                />
              ),
            )}
          </div>
        )}
      </div>

      {pageCards.map((card) => (
        <PageCard key={card.pageId} card={card} spaceId={spaceId} />
      ))}
    </div>
  );
});
