import { AlertCircle, Loader2, RefreshCw, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  addIssueComment,
  addIssueLink,
  createSpaceIssue,
  createSpaceLabel,
  deleteIssue,
  getIssueByNumber,
  getIssueDetail,
  getSpaceBoard,
  moveIssue,
  reorderIssue,
  sendSessionMessage,
  setIssueLabels,
  updateIssue,
  type BoardIssueItem,
  type Issue,
  type IssueDetail,
  type IssueLabel,
  type IssueStatus,
  type LabelMatchMode,
} from "../../api/issues";
import type { Bot } from "../../api/types";
import { useAppStore, useRouter } from "../../state";
import {
  appendUniqueComment,
  applyOptimisticMove,
  applySseIssueDeleted,
  applySseIssueUpdated,
  DEFAULT_LANE_SORT,
  filterBoardItems,
  groupByColumn,
  KANBAN_COLUMNS,
  LANE_SORT_STORAGE_KEY,
  loadLaneSorts,
  mergeSpaceLabels,
  saveLaneSorts,
  type LaneSortMap,
  type LaneSortMode,
} from "./boardLogic";
import { IssueDetailDrawer } from "./IssueDetailDrawer";
import { KanbanColumn, type DragDropTarget } from "./KanbanColumn";
import { KanbanToolbar } from "./KanbanToolbar";

interface KanbanBoardViewProps {
  spaceId: string;
  issueId?: string;
}

export function KanbanBoardView({ spaceId, issueId }: KanbanBoardViewProps) {
  const { api, spaces, botsBySpace, activeSpaceView, subscribeToEvents } = useAppStore();
  const { navigate } = useRouter();

  const space = spaces.find((s) => s.id === spaceId);
  const spaceName = space?.name ?? "Space";
  const spaceBot: Bot | undefined =
    botsBySpace[spaceId] ??
    (activeSpaceView?.activeSpaceId === spaceId ? activeSpaceView.bots[0]?.bot : undefined);

  // Board data state
  const [items, setItems] = useState<BoardIssueItem[]>([]);
  const [spaceLabels, setSpaceLabels] = useState<IssueLabel[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);

  // Filter state
  const [query, setQuery] = useState("");
  const [selectedLabels, setSelectedLabels] = useState<string[]>([]);
  const [labelMatch, setLabelMatch] = useState<LabelMatchMode>("any");

  // Per-lane display-only sort state (persisted in localStorage)
  const [laneSorts, setLaneSorts] = useState<LaneSortMap>(() => loadLaneSorts());

  // Drag-and-drop state
  const [draggingIssueId, setDraggingIssueId] = useState<string | null>(null);
  const [dropTarget, setDropTarget] = useState<DragDropTarget | null>(null);

  // Issue detail drawer state
  const [detail, setDetail] = useState<IssueDetail | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);

  const itemsRef = useRef<BoardIssueItem[]>(items);
  itemsRef.current = items;

  const activeDetailIdRef = useRef<string | undefined>(issueId);
  activeDetailIdRef.current = issueId;

  const detailRef = useRef<IssueDetail | null>(detail);
  detailRef.current = detail;

  const boardReqSeqRef = useRef(0);
  const boardAbortRef = useRef<AbortController | null>(null);

  // Fetch board (guarded with request sequence + AbortController against rapid space switches)
  const fetchBoard = useCallback(
    async (silent = false) => {
      boardAbortRef.current?.abort();
      const controller = new AbortController();
      boardAbortRef.current = controller;
      const reqSeq = ++boardReqSeqRef.current;

      if (!silent) {
        setLoading(true);
        setLoadError(null);
      }
      try {
        const res = await getSpaceBoard(api, spaceId, undefined, { signal: controller.signal });
        if (reqSeq !== boardReqSeqRef.current || controller.signal.aborted) return;
        setItems(res.issues);
        if (res.labels) {
          setSpaceLabels(
            res.labels.slice().sort((a, b) => a.name.toLowerCase().localeCompare(b.name.toLowerCase())),
          );
        }
        setLoadError(null);
      } catch (err) {
        if (reqSeq !== boardReqSeqRef.current || controller.signal.aborted) return;
        if (!silent) {
          setLoadError(err instanceof Error ? err.message : "Failed to load issues board");
        }
      } finally {
        if (reqSeq === boardReqSeqRef.current && !controller.signal.aborted && !silent) {
          setLoading(false);
        }
      }
    },
    [api, spaceId],
  );

  // Reset filters and load board when switching spaces
  useEffect(() => {
    setQuery("");
    setSelectedLabels([]);
    setLabelMatch("any");
    setActionError(null);
    setDetail(null);
    void fetchBoard(false);
    return () => {
      boardReqSeqRef.current += 1;
      boardAbortRef.current?.abort();
    };
  }, [spaceId, fetchBoard]);

  // Fetch open issue detail when `issueId` changes
  const fetchDetail = useCallback(
    async (targetId: string, silent = false) => {
      if (!silent) {
        setDetailLoading(true);
        setDetailError(null);
      }
      try {
        const nextDetail = /^\d+$/.test(targetId)
          ? await getIssueByNumber(api, spaceId, Number(targetId))
          : await getIssueDetail(api, targetId);
        if (activeDetailIdRef.current === targetId) {
          setDetail(nextDetail);
          setDetailError(null);
        }
      } catch (err) {
        if (activeDetailIdRef.current === targetId && !silent) {
          setDetailError(err instanceof Error ? err.message : "Failed to load issue details");
        }
      } finally {
        if (activeDetailIdRef.current === targetId && !silent) {
          setDetailLoading(false);
        }
      }
    },
    [api, spaceId],
  );

  useEffect(() => {
    if (!issueId) {
      setDetail(null);
      setDetailError(null);
      setDetailLoading(false);
      return;
    }
    // Seed optimistic header from board items if already loaded
    const match = itemsRef.current.find(
      (it) => it.issue.id === issueId || String(it.issue.number) === issueId,
    );
    if (match && detail?.issue.id !== match.issue.id) {
      setDetail({ issue: match.issue, comments: [], links: [] });
    }
    void fetchDetail(issueId, false);
  }, [issueId, fetchDetail]);

  // Live SSE updates without disrupting scroll or open detail state
  useEffect(() => {
    return subscribeToEvents((msg) => {
      if (msg.kind === "resync") {
        void fetchBoard(true);
        if (activeDetailIdRef.current) {
          void fetchDetail(activeDetailIdRef.current, true);
        }
        return;
      }
      if (msg.kind !== "event") return;

      const ev = msg.event;
      if (ev.type === "IssueUpdated") {
        const updated = (ev.value as { issue?: Issue }).issue;
        if (!updated || updated.spaceId !== spaceId) return;
        setItems((prev) => applySseIssueUpdated(prev, updated));
        if (updated.labels) {
          setSpaceLabels((prev) => mergeSpaceLabels(prev, updated.labels));
        }
        if (
          activeDetailIdRef.current &&
          (activeDetailIdRef.current === updated.id ||
            activeDetailIdRef.current === String(updated.number))
        ) {
          setDetail((prev) => (prev ? { ...prev, issue: updated } : prev));
          void fetchDetail(activeDetailIdRef.current, true);
        }
      } else if (ev.type === "IssuesUpdated") {
        const payload = ev.value as { spaceId?: string };
        if (!payload.spaceId || payload.spaceId === spaceId) {
          void fetchBoard(true);
        }
      } else if (ev.type === "IssueDeleted") {
        const payload = ev.value as { spaceId: string; issueId: string };
        if (payload.spaceId !== spaceId) return;
        const activeId = activeDetailIdRef.current;
        const deletedItem = itemsRef.current.find((it) => it.issue.id === payload.issueId);
        const matchesOpenDrawer =
          Boolean(activeId) &&
          (activeId === payload.issueId ||
            detailRef.current?.issue.id === payload.issueId ||
            (deletedItem !== undefined && activeId === String(deletedItem.issue.number)));
        setItems((prev) => applySseIssueDeleted(prev, payload.issueId));
        if (matchesOpenDrawer) {
          navigate({ kind: "issues", spaceId }, { replace: true });
        }
      }
    });
  }, [subscribeToEvents, spaceId, fetchBoard, fetchDetail, navigate]);

  // Sync per-lane sort settings across tabs
  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (e.key === LANE_SORT_STORAGE_KEY || e.key === null) {
        setLaneSorts(loadLaneSorts());
      }
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, []);

  const handleChangeLaneSort = useCallback((status: IssueStatus, mode: LaneSortMode) => {
    setLaneSorts((prev) => {
      if (prev[status] === mode) return prev;
      const next: LaneSortMap = { ...prev, [status]: mode };
      saveLaneSorts(next);
      return next;
    });
  }, []);

  // Filtered & grouped columns
  const filteredItems = useMemo(
    () => filterBoardItems(items, { q: query, labels: selectedLabels, labelMatch }),
    [items, query, selectedLabels, labelMatch],
  );

  const columnsByStatus = useMemo(
    () => groupByColumn(filteredItems, laneSorts),
    [filteredItems, laneSorts],
  );
  const hasActiveFilter = query.trim().length > 0 || selectedLabels.length > 0;

  // Navigation helpers
  const handleSelectIssue = useCallback(
    (targetIssueId: string) => {
      navigate({ kind: "issues", spaceId, issueId: targetIssueId });
    },
    [navigate, spaceId],
  );

  const handleCloseDetail = useCallback(() => {
    navigate({ kind: "issues", spaceId });
  }, [navigate, spaceId]);

  // Optimistic move / reorder with rollback on error
  const performOptimisticMove = useCallback(
    async (targetIssueId: string, targetStatus: IssueStatus, targetIndex?: number) => {
      const plan = applyOptimisticMove(itemsRef.current, targetIssueId, targetStatus, targetIndex);
      if (!plan.changed) return;

      setActionError(null);
      setItems(plan.nextItems);
      setDetail((prev) =>
        prev && prev.issue.id === targetIssueId
          ? {
              ...prev,
              issue: {
                ...prev.issue,
                status: plan.targetStatus,
                position: plan.targetPosition,
              },
            }
          : prev,
      );

      try {
        const updated = plan.sameColumn
          ? await reorderIssue(api, targetIssueId, { position: plan.targetPosition })
          : await moveIssue(api, targetIssueId, {
              status: plan.targetStatus,
              position: plan.targetPosition,
            });
        setItems((prev) => applySseIssueUpdated(prev, updated));
      } catch (err) {
        // Rollback optimistic state
        setItems(plan.previousItems);
        const restored = plan.previousItems.find((it) => it.issue.id === targetIssueId);
        if (restored) {
          setDetail((prev) =>
            prev && prev.issue.id === targetIssueId ? { ...prev, issue: restored.issue } : prev,
          );
        }
        setActionError(
          err instanceof Error ? err.message : "Could not move issue. Changes were reverted.",
        );
      }
    },
    [api],
  );

  // Quick add directly into Todo
  const handleQuickAdd = useCallback(
    async (title: string) => {
      setCreating(true);
      setActionError(null);
      try {
        const created = await createSpaceIssue(api, spaceId, { title, status: "Todo" });
        setItems((prev) => applySseIssueUpdated(prev, created));
      } catch (err) {
        setActionError(err instanceof Error ? err.message : "Failed to create issue");
        throw err;
      } finally {
        setCreating(false);
      }
    },
    [api, spaceId],
  );

  // HTML5 Drag & Drop handlers
  const handleDragStart = useCallback(
    (e: React.DragEvent<HTMLDivElement>, draggedId: string) => {
      setDraggingIssueId(draggedId);
      e.dataTransfer.effectAllowed = "move";
      e.dataTransfer.setData("text/plain", draggedId);
    },
    [],
  );

  const handleDragEnd = useCallback(() => {
    setDraggingIssueId(null);
    setDropTarget(null);
  }, []);

  const computeCardInsertionIndex = useCallback(
    (
      draggedId: string,
      colStatus: IssueStatus,
      overIssueId: string,
      position: "before" | "after",
    ): number => {
      const fullColItems = groupByColumn(itemsRef.current)[colStatus];
      const targetIdx = fullColItems.findIndex((it) => it.issue.id === overIssueId);
      if (targetIdx === -1) return fullColItems.length;
      const sourceIndex = fullColItems.findIndex((it) => it.issue.id === draggedId);
      const sameCol = sourceIndex !== -1;

      if (!sameCol) {
        return position === "before" ? targetIdx : targetIdx + 1;
      }
      if (position === "before") {
        return sourceIndex < targetIdx ? targetIdx - 1 : targetIdx;
      }
      return sourceIndex < targetIdx ? targetIdx : targetIdx + 1;
    },
    [],
  );

  const getIssueStatusById = useCallback((id: string): IssueStatus | null => {
    const found = itemsRef.current.find((it) => it.issue.id === id);
    return found ? found.issue.status : null;
  }, []);

  const handleDragOverCard = useCallback(
    (
      e: React.DragEvent<HTMLDivElement>,
      colStatus: IssueStatus,
      overIssueId: string,
      cardIndex: number,
    ) => {
      e.stopPropagation();
      const draggedId = draggingIssueId || e.dataTransfer.getData("text/plain");
      const sourceStatus = draggedId ? getIssueStatusById(draggedId) : null;
      const isManualPriority = laneSorts[colStatus] === DEFAULT_LANE_SORT;

      // Disable within-lane reordering when this lane is not sorted by manual priority
      if (!isManualPriority && sourceStatus === colStatus) {
        e.dataTransfer.dropEffect = "none";
        setDropTarget((prev) => (prev?.status === colStatus ? null : prev));
        return;
      }

      e.preventDefault();
      e.dataTransfer.dropEffect = "move";

      // Cross-lane drag into a custom-sorted lane: highlight column without a misleading card insertion line
      if (!isManualPriority) {
        const colLen = columnsByStatus[colStatus].length;
        setDropTarget((prev) =>
          prev && prev.status === colStatus && !prev.overIssueId
            ? prev
            : { status: colStatus, index: colLen },
        );
        return;
      }

      if (!draggedId || draggedId === overIssueId) {
        setDropTarget({ status: colStatus, index: cardIndex });
        return;
      }
      const rect = e.currentTarget.getBoundingClientRect();
      const pos: "before" | "after" =
        e.clientY < rect.top + rect.height / 2 ? "before" : "after";
      const insertIdx = computeCardInsertionIndex(draggedId, colStatus, overIssueId, pos);
      setDropTarget({
        status: colStatus,
        index: insertIdx,
        overIssueId,
        position: pos,
      });
    },
    [draggingIssueId, getIssueStatusById, laneSorts, columnsByStatus, computeCardInsertionIndex],
  );

  const handleDropOnCard = useCallback(
    (
      e: React.DragEvent<HTMLDivElement>,
      colStatus: IssueStatus,
      overIssueId: string,
      _cardIndex: number,
    ) => {
      e.preventDefault();
      e.stopPropagation();
      const draggedId = draggingIssueId || e.dataTransfer.getData("text/plain");
      setDraggingIssueId(null);
      setDropTarget(null);
      if (!draggedId) return;

      const sourceStatus = getIssueStatusById(draggedId);
      const isManualPriority = laneSorts[colStatus] === DEFAULT_LANE_SORT;

      if (!isManualPriority) {
        // Never reorder within a custom-sorted lane; cross-lane drops move status cleanly without overwriting priorities
        if (sourceStatus === colStatus) return;
        void performOptimisticMove(draggedId, colStatus, undefined);
        return;
      }

      if (draggedId === overIssueId) return;

      const rect = e.currentTarget.getBoundingClientRect();
      const pos: "before" | "after" =
        e.clientY < rect.top + rect.height / 2 ? "before" : "after";
      const insertIdx = computeCardInsertionIndex(draggedId, colStatus, overIssueId, pos);
      void performOptimisticMove(draggedId, colStatus, insertIdx);
    },
    [draggingIssueId, getIssueStatusById, laneSorts, computeCardInsertionIndex, performOptimisticMove],
  );

  const handleDragOverColumn = useCallback(
    (e: React.DragEvent<HTMLElement>, colStatus: IssueStatus) => {
      const draggedId = draggingIssueId || e.dataTransfer.getData("text/plain");
      const sourceStatus = draggedId ? getIssueStatusById(draggedId) : null;
      const isManualPriority = laneSorts[colStatus] === DEFAULT_LANE_SORT;

      if (!isManualPriority && sourceStatus === colStatus) {
        e.dataTransfer.dropEffect = "none";
        setDropTarget((prev) => (prev?.status === colStatus ? null : prev));
        return;
      }

      e.preventDefault();
      e.dataTransfer.dropEffect = "move";
      const colLen = columnsByStatus[colStatus].length;
      setDropTarget((prev) =>
        prev && prev.status === colStatus && !prev.overIssueId
          ? prev
          : { status: colStatus, index: colLen },
      );
    },
    [draggingIssueId, getIssueStatusById, laneSorts, columnsByStatus],
  );

  const handleDropOnColumn = useCallback(
    (e: React.DragEvent<HTMLElement>, colStatus: IssueStatus) => {
      e.preventDefault();
      const draggedId = draggingIssueId || e.dataTransfer.getData("text/plain");
      setDraggingIssueId(null);
      setDropTarget(null);
      if (!draggedId) return;

      const sourceStatus = getIssueStatusById(draggedId);
      if (laneSorts[colStatus] !== DEFAULT_LANE_SORT && sourceStatus === colStatus) {
        return;
      }

      void performOptimisticMove(draggedId, colStatus, undefined);
    },
    [draggingIssueId, getIssueStatusById, laneSorts, performOptimisticMove],
  );

  // Detail mutations
  const handleUpdateIssue = useCallback(
    async (
      targetId: string,
      patch: { title?: string; description?: string; status?: IssueStatus },
    ): Promise<Issue> => {
      setActionError(null);
      try {
        const updated = await updateIssue(api, targetId, patch);
        setItems((prev) => applySseIssueUpdated(prev, updated));
        setDetail((prev) => (prev && prev.issue.id === targetId ? { ...prev, issue: updated } : prev));
        return updated;
      } catch (err) {
        setActionError(err instanceof Error ? err.message : "Failed to update issue");
        throw err;
      }
    },
    [api],
  );

  const handleSetLabels = useCallback(
    async (targetId: string, labelNames: string[]) => {
      setActionError(null);
      try {
        const updated = await setIssueLabels(api, targetId, labelNames);
        setItems((prev) => applySseIssueUpdated(prev, updated));
        if (updated.labels) {
          setSpaceLabels((prev) => mergeSpaceLabels(prev, updated.labels));
        }
        setDetail((prev) => (prev && prev.issue.id === targetId ? { ...prev, issue: updated } : prev));
      } catch (err) {
        setActionError(err instanceof Error ? err.message : "Failed to update labels");
        throw err;
      }
    },
    [api],
  );

  const handleCreateLabel = useCallback(
    async (name: string, color: string): Promise<IssueLabel> => {
      const created = await createSpaceLabel(api, spaceId, { name, color });
      setSpaceLabels((prev) => mergeSpaceLabels(prev, [created]));
      return created;
    },
    [api, spaceId],
  );

  const handleDeleteIssue = useCallback(
    async (targetId: string) => {
      setActionError(null);
      try {
        await deleteIssue(api, targetId);
        setItems((prev) => applySseIssueDeleted(prev, targetId));
        navigate({ kind: "issues", spaceId }, { replace: true });
      } catch (err) {
        setActionError(err instanceof Error ? err.message : "Failed to delete issue");
        throw err;
      }
    },
    [api, navigate, spaceId],
  );

  const handleAddComment = useCallback(
    async (targetId: string, body: string) => {
      setActionError(null);
      try {
        const comment = await addIssueComment(api, targetId, { body });
        setDetail((prev) =>
          prev && prev.issue.id === targetId
            ? { ...prev, comments: appendUniqueComment(prev.comments, comment) }
            : prev,
        );
        setItems((prev) =>
          prev.map((it) =>
            it.issue.id === targetId ? { ...it, commentCount: it.commentCount + 1 } : it,
          ),
        );
        return comment;
      } catch (err) {
        setActionError(err instanceof Error ? err.message : "Failed to post comment");
        throw err;
      }
    },
    [api],
  );

  const handleSendToBot = useCallback(
    async (issue: Issue, bot: Bot) => {
      setActionError(null);
      try {
        if (issue.assignedBotId !== bot.id) {
          await updateIssue(api, issue.id, { assignedBotId: bot.id });
        }
        if (issue.status === "Todo") {
          const moved = await moveIssue(api, issue.id, { status: "InProgress" });
          setItems((prev) => applySseIssueUpdated(prev, moved));
        }
        await addIssueLink(api, issue.id, {
          sessionId: bot.sessionId,
          sourceKind: "send_to_bot",
          snippet: issue.title,
        });

        const issueRef = `#${spaceName}/${issue.number}`;
        const trimmedDesc = issue.description.trim();
        const prompt = trimmedDesc
          ? `Please work on issue ${issueRef}:\n\n**${issue.title}**\n\n${trimmedDesc}`
          : `Please work on issue ${issueRef}:\n\n**${issue.title}**`;

        await sendSessionMessage(api, bot.sessionId, { text: prompt });
        navigate({ kind: "maintainer", spaceId });
      } catch (err) {
        setActionError(err instanceof Error ? err.message : "Failed to send issue to Space Bot");
        throw err;
      }
    },
    [api, spaceName, navigate, spaceId],
  );

  const handleToggleFilterLabel = useCallback((name: string) => {
    setSelectedLabels((prev) => {
      const exists = prev.some((l) => l.toLowerCase() === name.toLowerCase());
      return exists
        ? prev.filter((l) => l.toLowerCase() !== name.toLowerCase())
        : [...prev, name];
    });
  }, []);

  const handleClearLabelFilters = useCallback(() => {
    setSelectedLabels([]);
  }, []);

  const handleClearFilters = useCallback(() => {
    setQuery("");
    setSelectedLabels([]);
  }, []);

  return (
    <div className="flex h-full min-h-0 flex-col bg-[var(--bg-canvas)]">
      <KanbanToolbar
        spaceName={spaceName}
        totalCount={items.length}
        filteredCount={filteredItems.length}
        query={query}
        onQueryChange={setQuery}
        spaceLabels={spaceLabels}
        selectedLabels={selectedLabels}
        labelMatch={labelMatch}
        onToggleLabel={handleToggleFilterLabel}
        onLabelMatchChange={setLabelMatch}
        onClearLabelFilters={handleClearLabelFilters}
        onClearFilters={handleClearFilters}
        onQuickAdd={handleQuickAdd}
        creating={creating}
      />

      {/* Error banner for transient move/mutation failures */}
      {actionError && (
        <div
          role="alert"
          className="mx-5 mt-3 flex shrink-0 items-center justify-between gap-2 rounded-xl border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3.5 py-2 text-[0.78125rem] text-[var(--status-danger-text)]"
        >
          <span className="flex items-center gap-2">
            <AlertCircle className="h-4 w-4 shrink-0" />
            <span>{actionError}</span>
          </span>
          <button
            type="button"
            onClick={() => setActionError(null)}
            aria-label="Dismiss error"
            className="rounded p-0.5 hover:bg-black/10"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      )}

      {/* Main 4-column board */}
      {loading ? (
        <div className="flex flex-1 items-center justify-center gap-2 text-[0.8125rem] text-[var(--text-muted)]">
          <Loader2 className="h-4 w-4 animate-spin" />
          <span>Loading board…</span>
        </div>
      ) : loadError ? (
        <div className="flex flex-1 flex-col items-center justify-center gap-3 px-6 text-center">
          <p className="text-[0.84375rem] text-[var(--status-danger-text)]">{loadError}</p>
          <button
            type="button"
            onClick={() => void fetchBoard(false)}
            className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-3 py-1.5 text-[0.78125rem] font-medium text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
          >
            <RefreshCw className="h-3.5 w-3.5" />
            <span>Retry</span>
          </button>
        </div>
      ) : (
        <div className="flex min-h-0 flex-1 gap-3.5 overflow-x-auto p-4">
          {KANBAN_COLUMNS.map((column) => (
            <KanbanColumn
              key={column.status}
              column={column}
              items={columnsByStatus[column.status]}
              sortMode={laneSorts[column.status]}
              onSortModeChange={handleChangeLaneSort}
              hasActiveFilter={hasActiveFilter}
              selectedIssueId={detail?.issue.id ?? issueId}
              draggingIssueId={draggingIssueId}
              dropTarget={dropTarget}
              onSelectIssue={handleSelectIssue}
              onQuickMove={(id, targetStatus) => void performOptimisticMove(id, targetStatus)}
              onDragStart={handleDragStart}
              onDragEnd={handleDragEnd}
              onDragOverColumn={handleDragOverColumn}
              onDropOnColumn={handleDropOnColumn}
              onDragOverCard={handleDragOverCard}
              onDropOnCard={handleDropOnCard}
            />
          ))}
        </div>
      )}

      {/* Slide-over Issue Detail Drawer */}
      {issueId && (
        <IssueDetailDrawer
          spaceName={spaceName}
          detail={detail}
          loading={detailLoading}
          error={detailError}
          spaceLabels={spaceLabels}
          spaceBot={spaceBot}
          onClose={handleCloseDetail}
          onUpdateIssue={handleUpdateIssue}
          onSetLabels={handleSetLabels}
          onCreateLabel={handleCreateLabel}
          onDeleteIssue={handleDeleteIssue}
          onAddComment={handleAddComment}
          onSendToBot={handleSendToBot}
        />
      )}
    </div>
  );
}
