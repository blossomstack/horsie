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

export type LaneSortMode =
  | "priority"
  | "updated_desc"
  | "created_desc"
  | "created_asc"
  | "number_desc"
  | "number_asc";

export type LaneSortMap = Record<IssueStatus, LaneSortMode>;

export const DEFAULT_LANE_SORT: LaneSortMode = "priority";

export const LANE_SORT_STORAGE_KEY = "horsie_kanban_lane_sort_v1";

export interface LaneSortOption {
  value: LaneSortMode;
  label: string;
  shortLabel: string;
}

export const LANE_SORT_OPTIONS: readonly LaneSortOption[] = [
  { value: "priority", label: "Priority (Manual)", shortLabel: "Priority" },
  { value: "updated_desc", label: "Recently Updated", shortLabel: "Updated" },
  { value: "created_desc", label: "Newest First", shortLabel: "Newest" },
  { value: "created_asc", label: "Oldest First", shortLabel: "Oldest" },
  { value: "number_desc", label: "Issue # (High → Low)", shortLabel: "# High → Low" },
  { value: "number_asc", label: "Issue # (Low → High)", shortLabel: "# Low → High" },
] as const;

export const DEFAULT_LANE_SORTS: Readonly<LaneSortMap> = {
  Todo: "priority",
  InProgress: "priority",
  Review: "priority",
  Done: "priority",
};

export function isLaneSortMode(value: unknown): value is LaneSortMode {
  return typeof value === "string" && LANE_SORT_OPTIONS.some((o) => o.value === value);
}

export function getLaneSortOption(mode: LaneSortMode): LaneSortOption {
  return LANE_SORT_OPTIONS.find((o) => o.value === mode) ?? LANE_SORT_OPTIONS[0];
}

export function loadLaneSorts(storage?: Pick<Storage, "getItem"> | null): LaneSortMap {
  const result: LaneSortMap = { ...DEFAULT_LANE_SORTS };
  try {
    const store =
      storage !== undefined
        ? storage
        : typeof window !== "undefined"
          ? window.localStorage
          : null;
    if (!store) return result;
    const raw = store.getItem(LANE_SORT_STORAGE_KEY);
    if (!raw) return result;
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      return result;
    }
    const record = parsed as Record<string, unknown>;
    for (const col of KANBAN_COLUMNS) {
      const candidate = record[col.status];
      if (isLaneSortMode(candidate)) {
        result[col.status] = candidate;
      }
    }
  } catch {
    // Storage unavailable (SSR, private mode, or malformed JSON): fall back to defaults.
  }
  return result;
}

export function saveLaneSorts(
  sorts: Partial<Record<IssueStatus, LaneSortMode>>,
  storage?: Pick<Storage, "setItem"> | null,
): void {
  try {
    const store =
      storage !== undefined
        ? storage
        : typeof window !== "undefined"
          ? window.localStorage
          : null;
    if (!store) return;
    const sanitized: Partial<Record<IssueStatus, LaneSortMode>> = {};
    for (const col of KANBAN_COLUMNS) {
      const mode = sorts[col.status];
      if (isLaneSortMode(mode)) {
        sanitized[col.status] = mode;
      }
    }
    store.setItem(LANE_SORT_STORAGE_KEY, JSON.stringify(sanitized));
  } catch {
    // Ignore storage quota / private-mode errors; in-memory state still works.
  }
}

function compareTimestamps(a: string, b: string): number {
  const ta = Date.parse(a);
  const tb = Date.parse(b);
  if (!Number.isNaN(ta) && !Number.isNaN(tb) && ta !== tb) {
    return ta - tb;
  }
  return a.localeCompare(b);
}

export function compareIssuesForSort(
  a: BoardIssueItem,
  b: BoardIssueItem,
  mode: LaneSortMode,
): number {
  switch (mode) {
    case "updated_desc": {
      const diff = compareTimestamps(b.issue.updatedAt, a.issue.updatedAt);
      if (diff !== 0) return diff;
      return b.issue.number - a.issue.number;
    }
    case "created_desc": {
      const diff = compareTimestamps(b.issue.createdAt, a.issue.createdAt);
      if (diff !== 0) return diff;
      return b.issue.number - a.issue.number;
    }
    case "created_asc": {
      const diff = compareTimestamps(a.issue.createdAt, b.issue.createdAt);
      if (diff !== 0) return diff;
      return a.issue.number - b.issue.number;
    }
    case "number_desc":
      return b.issue.number - a.issue.number;
    case "number_asc":
      return a.issue.number - b.issue.number;
    case "priority":
    default: {
      if (a.issue.position !== b.issue.position) {
        return a.issue.position - b.issue.position;
      }
      const createdDiff = compareTimestamps(a.issue.createdAt, b.issue.createdAt);
      if (createdDiff !== 0) return createdDiff;
      return a.issue.number - b.issue.number;
    }
  }
}

export function compareIssuesInColumn(a: BoardIssueItem, b: BoardIssueItem): number {
  return compareIssuesForSort(a, b, "priority");
}

export function groupByColumn(
  items: readonly BoardIssueItem[],
  sortModes?: Partial<Record<IssueStatus, LaneSortMode>>,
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
    const mode = sortModes?.[col.status] ?? DEFAULT_LANE_SORT;
    grouped[col.status].sort((a, b) => compareIssuesForSort(a, b, mode));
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
