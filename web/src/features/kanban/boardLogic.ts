import type {
  BoardIssueItem,
  Issue,
  IssueComment,
  IssueLabel,
  IssueStatus,
  LabelMatchMode,
} from "../../api/issues";

export interface KanbanColumnMeta {
  status: IssueStatus;
  label: string;
  shortLabel: string;
  dotColor: string;
}

export const KANBAN_COLUMNS: readonly KanbanColumnMeta[] = [
  { status: "Todo", label: "Todo", shortLabel: "Todo", dotColor: "#71717a" },
  { status: "InProgress", label: "In Progress", shortLabel: "In Progress", dotColor: "#2563eb" },
  { status: "Review", label: "Review", shortLabel: "Review", dotColor: "#d97706" },
  { status: "Done", label: "Done", shortLabel: "Done", dotColor: "#16a34a" },
] as const;

export const ISSUE_LABEL_PALETTE: readonly string[] = [
  "#d73a4a",
  "#e99695",
  "#f9a03f",
  "#e4c441",
  "#7bc96f",
  "#2da44e",
  "#1abc9c",
  "#0e8a96",
  "#1d76db",
  "#5b6ee1",
  "#8250df",
  "#c25ab8",
] as const;

export function getColumnMeta(status: IssueStatus): KanbanColumnMeta {
  return KANBAN_COLUMNS.find((c) => c.status === status) ?? KANBAN_COLUMNS[0];
}

export function getPrevStatus(status: IssueStatus): IssueStatus | null {
  const idx = KANBAN_COLUMNS.findIndex((c) => c.status === status);
  return idx > 0 ? KANBAN_COLUMNS[idx - 1].status : null;
}

export function getNextStatus(status: IssueStatus): IssueStatus | null {
  const idx = KANBAN_COLUMNS.findIndex((c) => c.status === status);
  return idx >= 0 && idx < KANBAN_COLUMNS.length - 1 ? KANBAN_COLUMNS[idx + 1].status : null;
}

/**
 * Mirrors `horsie_core::default_issue_label_color`: FNV-1a 32-bit hash of the
 * trimmed, lowercased name into the 12-color palette.
 */
export function defaultLabelColor(name: string): string {
  const normalized = name.trim().toLowerCase();
  let hash = 0x811c9dc5;
  for (let i = 0; i < normalized.length; i++) {
    hash ^= normalized.charCodeAt(i);
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  return ISSUE_LABEL_PALETTE[hash % ISSUE_LABEL_PALETTE.length];
}

export function normalizeHexColor(raw: string): string {
  const cleaned = raw.trim().replace(/^#/, "");
  if (/^[0-9a-fA-F]{6}$/.test(cleaned)) {
    return `#${cleaned.toLowerCase()}`;
  }
  if (/^[0-9a-fA-F]{3}$/.test(cleaned)) {
    const expanded = cleaned
      .split("")
      .map((c) => c + c)
      .join("");
    return `#${expanded.toLowerCase()}`;
  }
  return "#5b6ee1";
}

export interface BoardFilterState {
  q: string;
  labels: string[];
  labelMatch: LabelMatchMode;
}

export function filterBoardItems(
  items: readonly BoardIssueItem[],
  filter: BoardFilterState,
): BoardIssueItem[] {
  const q = filter.q.trim().toLowerCase();
  const numericQuery = q.startsWith("#") ? q.slice(1) : q;
  const isNumeric = /^\d+$/.test(numericQuery);
  const selectedLabels = filter.labels
    .map((l) => l.trim().toLowerCase())
    .filter(Boolean);

  return items.filter((item) => {
    const { issue } = item;

    if (selectedLabels.length > 0) {
      const issueLabelNames = new Set(
        (issue.labels ?? []).map((l) => l.name.trim().toLowerCase()),
      );
      if (filter.labelMatch === "all") {
        if (!selectedLabels.every((name) => issueLabelNames.has(name))) {
          return false;
        }
      } else {
        if (!selectedLabels.some((name) => issueLabelNames.has(name))) {
          return false;
        }
      }
    }

    if (q.length > 0) {
      const titleMatch = issue.title.toLowerCase().includes(q);
      const descMatch = issue.description.toLowerCase().includes(q);
      const numberMatch =
        isNumeric && String(issue.number) === numericQuery
          ? true
          : `#${issue.number}`.includes(q);
      const labelMatch = (issue.labels ?? []).some((l) =>
        l.name.toLowerCase().includes(q),
      );
      if (!titleMatch && !descMatch && !numberMatch && !labelMatch) {
        return false;
      }
    }

    return true;
  });
}

export function compareIssuesInColumn(a: BoardIssueItem, b: BoardIssueItem): number {
  if (a.issue.position !== b.issue.position) {
    return a.issue.position - b.issue.position;
  }
  return a.issue.createdAt.localeCompare(b.issue.createdAt);
}

export function groupByColumn(
  items: readonly BoardIssueItem[],
): Record<IssueStatus, BoardIssueItem[]> {
  const grouped: Record<IssueStatus, BoardIssueItem[]> = {
    Todo: [],
    InProgress: [],
    Review: [],
    Done: [],
  };
  for (const item of items) {
    const bucket = grouped[item.issue.status];
    if (bucket) {
      bucket.push(item);
    } else {
      grouped.Todo.push(item);
    }
  }
  for (const col of KANBAN_COLUMNS) {
    grouped[col.status].sort(compareIssuesInColumn);
  }
  return grouped;
}

export interface OptimisticMoveResult {
  changed: boolean;
  sameColumn: boolean;
  targetStatus: IssueStatus;
  targetPosition: number;
  previousItems: BoardIssueItem[];
  nextItems: BoardIssueItem[];
}

/**
 * Pure optimistic state transition for moving an issue across columns OR
 * reordering vertically within the same column.
 *
 * `targetIndex` is the 0-based insertion index in the target column *excluding*
 * the moved item when reordering within the same column (or if omitted, appends
 * to the end of the target column).
 */
export function applyOptimisticMove(
  items: readonly BoardIssueItem[],
  issueId: string,
  targetStatus: IssueStatus,
  targetIndex?: number,
): OptimisticMoveResult {
  const previousItems = items.slice();
  const targetItem = items.find((it) => it.issue.id === issueId);
  if (!targetItem) {
    return {
      changed: false,
      sameColumn: false,
      targetStatus,
      targetPosition: 0,
      previousItems,
      nextItems: previousItems,
    };
  }

  const sourceStatus = targetItem.issue.status;
  const sameColumn = sourceStatus === targetStatus;
  const grouped = groupByColumn(items);

  const sourceList = grouped[sourceStatus];
  const currentIndex = sourceList.findIndex((it) => it.issue.id === issueId);

  // Remove from source column
  const withoutMovedSource = sourceList.filter((it) => it.issue.id !== issueId);
  grouped[sourceStatus] = withoutMovedSource;

  // Determine insertion index in target column
  const destList = grouped[targetStatus];
  const clampedIndex =
    targetIndex === undefined
      ? destList.length
      : Math.max(0, Math.min(targetIndex, destList.length));

  if (sameColumn && clampedIndex === currentIndex) {
    return {
      changed: false,
      sameColumn: true,
      targetStatus,
      targetPosition: clampedIndex,
      previousItems,
      nextItems: previousItems,
    };
  }

  const movedItem: BoardIssueItem = {
    ...targetItem,
    issue: {
      ...targetItem.issue,
      status: targetStatus,
      position: clampedIndex,
    },
  };

  const nextDestList = destList.slice();
  nextDestList.splice(clampedIndex, 0, movedItem);
  grouped[targetStatus] = nextDestList;

  // Re-normalize positions 0..n-1 in all affected columns
  const nextItems: BoardIssueItem[] = [];
  for (const col of KANBAN_COLUMNS) {
    const colList = grouped[col.status];
    for (let i = 0; i < colList.length; i++) {
      const it = colList[i];
      if (it.issue.position !== i) {
        nextItems.push({
          ...it,
          issue: { ...it.issue, position: i },
        });
      } else {
        nextItems.push(it);
      }
    }
  }

  return {
    changed: true,
    sameColumn,
    targetStatus,
    targetPosition: clampedIndex,
    previousItems,
    nextItems,
  };
}

/**
 * Reconciles an incoming `IssueUpdated` SSE payload into the board items list
 * without disrupting scroll position or dropping known comment/link counts.
 */
export function applySseIssueUpdated(
  items: readonly BoardIssueItem[],
  updated: Issue,
): BoardIssueItem[] {
  const idx = items.findIndex((it) => it.issue.id === updated.id);
  if (idx === -1) {
    return [...items, { issue: updated, commentCount: 0, linkCount: 0 }];
  }
  const existing = items[idx];
  const next = items.slice();
  next[idx] = {
    ...existing,
    issue: updated,
  };
  return next;
}

export function applySseIssueDeleted(
  items: readonly BoardIssueItem[],
  issueId: string,
): BoardIssueItem[] {
  return items.filter((it) => it.issue.id !== issueId);
}

/**
 * Appends a newly created comment only if its `id` is not already present
 * (prevents duplicates when an overlapping SSE `IssueUpdated` detail refresh
 * arrives before the POST response handler updates local state).
 */
export function appendUniqueComment(
  comments: readonly IssueComment[],
  comment: IssueComment,
): IssueComment[] {
  if (comments.some((c) => c.id === comment.id)) {
    return comments.slice();
  }
  return [...comments, comment];
}

/**
 * Merges any newly seen labels from an updated issue into the space's label catalog.
 */
export function mergeSpaceLabels(
  existing: readonly IssueLabel[],
  incoming: readonly IssueLabel[] | undefined,
): IssueLabel[] {
  if (!incoming || incoming.length === 0) return existing.slice();
  const byId = new Map<string, IssueLabel>();
  for (const l of existing) byId.set(l.id, l);
  for (const l of incoming) byId.set(l.id, l);
  return Array.from(byId.values()).sort((a, b) =>
    a.name.toLowerCase().localeCompare(b.name.toLowerCase()),
  );
}

export function formatRelativeTime(iso: string, nowMs = Date.now()): string {
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) return "";
  const diffSec = Math.floor((nowMs - ts) / 1000);
  if (diffSec < 45) return "just now";
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) return `${diffMin}m ago`;
  const diffHr = Math.floor(diffMin / 60);
  if (diffHr < 24) return `${diffHr}h ago`;
  const diffDay = Math.floor(diffHr / 24);
  if (diffDay < 14) return `${diffDay}d ago`;
  return new Date(ts).toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
  });
}

export function formatFullTimestamp(iso: string): string {
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) return iso;
  return new Date(ts).toLocaleString(undefined, {
    dateStyle: "medium",
    timeStyle: "short",
  });
}

export function isRenderableImageUrl(path: string): boolean {
  const trimmed = path.trim();
  return (
    trimmed.startsWith("http://") ||
    trimmed.startsWith("https://") ||
    trimmed.startsWith("data:image/") ||
    trimmed.startsWith("/api/") ||
    trimmed.startsWith("blob:")
  );
}

export function extractFilename(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}
