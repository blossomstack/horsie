import { useCallback, useEffect, useMemo, useState } from "react";
import {
  AlertCircle,
  Check,
  CheckCircle2,
  ExternalLink,
  Inbox,
  Loader2,
  MessageSquarePlus,
  RefreshCw,
  RotateCcw,
  X,
} from "lucide-react";
import type { Bot, UserInboxItem, UserInboxKind, UserInboxUrgency } from "../../api";
import {
  listUserInboxItems,
  reopenUserInboxItem,
  resolveUserInboxItem,
} from "../../api/inbox";
import { BotAvatar } from "../../components/BotAvatar";
import { useAppStore, useRouter } from "../../state";
import { formatRelativeTimestamp } from "../comms/commsUtils";
import {
  applyNoteSubmissionResult,
  countItemsForTab,
  filterAndSortInboxItems,
  hasOpenExpiringItems,
  isTimedOutNote,
  kindLabel,
  linkButtonLabel,
  parseInboxDeepLink,
  statusLabel,
  upsertInboxItem,
  urgencyLabel,
  type InboxTab,
} from "./inboxUtils";
import { InlineApprovalControls } from "./InlineApprovalControls";
import { InlineQuestionControls } from "./InlineQuestionControls";
import { ResolveWithNoteModal } from "./ResolveWithNoteModal";

function urgencyBadgeClass(urgency: UserInboxUrgency): string {
  switch (urgency) {
    case "Urgent":
      return "border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] text-[var(--status-danger-text)] font-semibold";
    case "High":
      return "border-[var(--status-warning-border)] bg-[var(--status-warning-bg)] text-[var(--status-warning-text)] font-semibold";
    case "Normal":
      return "border-[var(--border-subtle)] bg-[var(--bg-rail-space)] text-[var(--text-secondary)] font-medium";
    case "Low":
      return "border-[var(--border-subtle)] bg-transparent text-[var(--text-muted)] font-medium";
  }
}

function kindBadgeClass(kind: UserInboxKind): string {
  switch (kind) {
    case "Approval":
      return "border-[var(--status-warning-border)] bg-[var(--status-warning-bg)]/60 text-[var(--status-warning-text)]";
    case "Credentials":
      return "border-[var(--status-danger-border)] bg-[var(--status-danger-bg)]/60 text-[var(--status-danger-text)]";
    case "Decision":
      return "border-[var(--accent)]/30 bg-[var(--accent-soft)] text-[var(--accent-text)]";
    case "Review":
    case "Action":
      return "border-[var(--border-subtle)] bg-[var(--bg-active)] text-[var(--text-secondary)]";
  }
}

function InboxItemAvatar({ item, bot }: { item: UserInboxItem; bot?: Bot }) {
  const [imgFailed, setImgFailed] = useState(false);
  const src = item.avatarUrl;

  useEffect(() => {
    setImgFailed(false);
  }, [src]);

  if (src && !imgFailed) {
    return (
      <img
        src={src}
        alt={item.spaceName ?? "Space"}
        width={28}
        height={28}
        onError={() => setImgFailed(true)}
        className="h-7 w-7 shrink-0 rounded-full object-cover ring-1 ring-[var(--border-subtle)]"
      />
    );
  }

  if (bot) {
    return <BotAvatar bot={bot} fallbackLabel={item.spaceName} size={28} />;
  }

  return (
    <span
      aria-hidden="true"
      className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-full bg-[var(--bg-active)] text-[0.875rem] ring-1 ring-[var(--border-subtle)] select-none"
    >
      {item.spaceIcon?.trim() || "🧭"}
    </span>
  );
}

export function InboxView() {
  const { spaces, botsBySpace, subscribeToEvents } = useAppStore();
  const { navigate } = useRouter();

  const [items, setItems] = useState<UserInboxItem[]>([]);
  const [loading, setLoading] = useState<boolean>(true);
  const [refreshing, setRefreshing] = useState<boolean>(false);
  const [error, setError] = useState<string | null>(null);
  const [tab, setTab] = useState<InboxTab>("open");
  const [spaceFilter, setSpaceFilter] = useState<string>("");
  const [busyItemId, setBusyItemId] = useState<string | null>(null);
  const [actionErrorById, setActionErrorById] = useState<Record<string, string>>({});

  // Resolve with Note modal state
  const [noteModalItemId, setNoteModalItemId] = useState<string | null>(null);
  const [noteDrafts, setNoteDrafts] = useState<Record<string, string>>({});
  const [noteModalError, setNoteModalError] = useState<string | null>(null);
  const [noteModalSubmitting, setNoteModalSubmitting] = useState<boolean>(false);

  // Live clock for expiring approval countdowns
  const [nowMs, setNowMs] = useState<number>(() => Date.now());

  const fetchInbox = useCallback(async (opts?: { silent?: boolean }) => {
    if (opts?.silent) {
      setRefreshing(true);
    } else {
      setLoading(true);
    }
    try {
      const res = await listUserInboxItems({ status: "all", limit: 200 });
      setItems(res.items);
      setError(null);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to load inbox.");
    } finally {
      setLoading(false);
      setRefreshing(false);
    }
  }, []);

  useEffect(() => {
    void fetchInbox();
  }, [fetchInbox]);

  // Clear stale space filter if space disappears.
  useEffect(() => {
    if (spaceFilter && !spaces.some((s) => s.id === spaceFilter)) {
      setSpaceFilter("");
    }
  }, [spaces, spaceFilter]);

  // Subscribe to SSE updates for inbox, approvals, and questions.
  useEffect(() => {
    return subscribeToEvents((msg) => {
      if (msg.kind === "resync") {
        void fetchInbox({ silent: true });
        return;
      }
      if (msg.kind !== "event") return;

      switch (msg.event.type) {
        case "UserInboxUpdated":
        case "ApprovalRequested":
        case "ApprovalResolved":
        case "QuestionAsked":
        case "QuestionAnswered":
          void fetchInbox({ silent: true });
          break;
      }
    });
  }, [subscribeToEvents, fetchInbox]);

  // Tick every second only when an open item has an active approval countdown.
  const hasExpiring = useMemo(() => hasOpenExpiringItems(items), [items]);
  useEffect(() => {
    if (!hasExpiring) return;
    setNowMs(Date.now());
    const id = window.setInterval(() => setNowMs(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, [hasExpiring]);

  const visibleItems = useMemo(
    () => filterAndSortInboxItems(items, tab, spaceFilter || null),
    [items, tab, spaceFilter],
  );

  const tabCounts = useMemo(
    () => ({
      open: countItemsForTab(items, "open", spaceFilter || null),
      done: countItemsForTab(items, "done", spaceFilter || null),
      all: countItemsForTab(items, "all", spaceFilter || null),
    }),
    [items, spaceFilter],
  );

  const sortedSpaces = useMemo(() => {
    const list = [...spaces];
    list.sort((a, b) => {
      if (a.isRoot && !b.isRoot) return -1;
      if (!a.isRoot && b.isRoot) return 1;
      return a.name.localeCompare(b.name);
    });
    return list;
  }, [spaces]);

  const noteModalItem = useMemo(
    () => (noteModalItemId ? items.find((i) => i.id === noteModalItemId) ?? null : null),
    [items, noteModalItemId],
  );

  const clearItemActionError = (itemId: string) => {
    setActionErrorById((prev) => {
      if (!(itemId in prev)) return prev;
      const next = { ...prev };
      delete next[itemId];
      return next;
    });
  };

  const handleQuickResolve = async (item: UserInboxItem, status: "done" | "dismissed") => {
    if (busyItemId) return;
    setBusyItemId(item.id);
    clearItemActionError(item.id);
    try {
      const updated = await resolveUserInboxItem(item.id, { status });
      setItems((prev) => upsertInboxItem(prev, updated));
      setNoteDrafts((prev) => applyNoteSubmissionResult(prev, item.id, true));
    } catch (err) {
      const msg = err instanceof Error ? err.message : "Failed to update inbox item.";
      setActionErrorById((prev) => ({ ...prev, [item.id]: msg }));
    } finally {
      setBusyItemId(null);
    }
  };

  const handleReopen = async (item: UserInboxItem) => {
    if (busyItemId) return;
    setBusyItemId(item.id);
    clearItemActionError(item.id);
    try {
      const updated = await reopenUserInboxItem(item.id);
      setItems((prev) => upsertInboxItem(prev, updated));
    } catch (err) {
      const msg = err instanceof Error ? err.message : "Failed to reopen inbox item.";
      setActionErrorById((prev) => ({ ...prev, [item.id]: msg }));
    } finally {
      setBusyItemId(null);
    }
  };

  const openNoteModal = (item: UserInboxItem) => {
    // Always clear any stale error from an earlier modal session!
    setNoteModalError(null);
    setNoteModalItemId(item.id);
  };

  const closeNoteModal = () => {
    setNoteModalItemId(null);
    setNoteModalError(null);
  };

  const handleSubmitNoteModal = async () => {
    if (!noteModalItem || noteModalSubmitting) return;
    const rawDraft = noteDrafts[noteModalItem.id] ?? "";
    const trimmed = rawDraft.trim();

    setNoteModalSubmitting(true);
    setNoteModalError(null);
    try {
      const updated = await resolveUserInboxItem(noteModalItem.id, {
        status: "done",
        note: trimmed || undefined,
      });
      setItems((prev) => upsertInboxItem(prev, updated));
      setNoteDrafts((prev) => applyNoteSubmissionResult(prev, noteModalItem.id, true));
      setNoteModalItemId(null);
    } catch (err) {
      // Preserve noteDraft on error!
      setNoteDrafts((prev) => applyNoteSubmissionResult(prev, noteModalItem.id, false));
      setNoteModalError(
        err instanceof Error ? err.message : "Failed to resolve item. Please try again.",
      );
    } finally {
      setNoteModalSubmitting(false);
    }
  };

  const handleOpenLink = (item: UserInboxItem) => {
    const parsed = parseInboxDeepLink(item.link, spaces, item.spaceId);
    if (!parsed) return;
    if (parsed.type === "route") {
      navigate(parsed.route);
    } else if (parsed.type === "external") {
      window.open(parsed.url, "_blank", "noopener,noreferrer");
    }
  };

  const tabs: Array<{ id: InboxTab; label: string; count: number }> = [
    { id: "open", label: "Open", count: tabCounts.open },
    { id: "done", label: "Done", count: tabCounts.done },
    { id: "all", label: "All", count: tabCounts.all },
  ];

  return (
    <div className="flex h-full min-h-0 flex-col bg-[var(--bg-canvas)]">
      {/* Header */}
      <header className="flex shrink-0 flex-wrap items-center justify-between gap-3 border-b border-[var(--border-subtle)] bg-[var(--bg-surface)] px-4 py-2.5">
        <div className="flex items-center gap-2.5">
          <span className="inline-flex h-7 w-7 items-center justify-center rounded-lg bg-[var(--accent-soft)] text-[var(--accent-text)]">
            <Inbox className="h-4 w-4" />
          </span>
          <div>
            <div className="flex items-center gap-2">
              <h1 className="m-0 text-[0.90625rem] font-semibold leading-tight text-[var(--text-primary)]">
                For Me
              </h1>
              {tabCounts.open > 0 && (
                <span className="inline-flex items-center rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[0.6875rem] font-semibold text-[var(--accent-text)] tabular-nums">
                  {tabCounts.open} open
                </span>
              )}
            </div>
            <p className="m-0 text-[0.71875rem] text-[var(--text-muted)]">
              Approvals, questions, and action items waiting on you
            </p>
          </div>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          {/* Tabs */}
          <div
            role="tablist"
            aria-label="Inbox status filter"
            className="inline-flex items-center rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] p-0.5"
          >
            {tabs.map((t) => {
              const active = tab === t.id;
              return (
                <button
                  key={t.id}
                  type="button"
                  role="tab"
                  aria-selected={active}
                  onClick={() => setTab(t.id)}
                  className={`inline-flex cursor-pointer items-center gap-1.5 rounded-md px-2.5 py-1 text-[0.75rem] font-medium transition-colors ${
                    active
                      ? "bg-[var(--bg-surface)] text-[var(--text-primary)] shadow-[var(--shadow-sm)]"
                      : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
                  }`}
                >
                  <span>{t.label}</span>
                  <span
                    className={`rounded-full px-1.5 text-[0.65625rem] tabular-nums ${
                      active
                        ? "bg-[var(--bg-active)] text-[var(--text-primary)]"
                        : "text-[var(--text-muted)]"
                    }`}
                  >
                    {t.count}
                  </span>
                </button>
              );
            })}
          </div>

          {/* Space filter */}
          <select
            aria-label="Filter by space"
            value={spaceFilter}
            onChange={(e) => setSpaceFilter(e.target.value)}
            className="h-8 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-2.5 text-[0.78125rem] text-[var(--text-primary)] focus:border-[var(--accent)]"
          >
            <option value="">All Spaces</option>
            {sortedSpaces.map((space) => (
              <option key={space.id} value={space.id}>
                {space.isRoot ? `${space.name} (HQ)` : space.name}
              </option>
            ))}
          </select>

          <button
            type="button"
            onClick={() => void fetchInbox({ silent: true })}
            disabled={loading || refreshing}
            title="Refresh inbox"
            aria-label="Refresh inbox"
            className="inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)] text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-45"
          >
            <RefreshCw className={`h-3.5 w-3.5 ${refreshing ? "animate-spin" : ""}`} />
          </button>
        </div>
      </header>

      {/* Content */}
      <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4">
        {loading ? (
          <div className="flex h-full flex-col items-center justify-center gap-2 text-[var(--text-muted)]">
            <Loader2 className="h-5 w-5 animate-spin" />
            <span className="text-[0.78125rem]">Loading your inbox…</span>
          </div>
        ) : error ? (
          <div className="mx-auto my-8 max-w-md rounded-xl border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] p-4 text-center">
            <AlertCircle className="mx-auto mb-2 h-5 w-5 text-[var(--status-danger)]" />
            <p className="m-0 text-[0.8125rem] font-medium text-[var(--status-danger-text)]">{error}</p>
            <button
              type="button"
              onClick={() => void fetchInbox()}
              className="mt-3 cursor-pointer rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1.5 text-[0.75rem] font-medium text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
            >
              Retry
            </button>
          </div>
        ) : visibleItems.length === 0 ? (
          <div className="flex h-full flex-col items-center justify-center px-6 text-center">
            <div className="mb-3 inline-flex h-12 w-12 items-center justify-center rounded-2xl bg-[var(--accent-soft)] text-[var(--accent-text)]">
              <CheckCircle2 className="h-6 w-6" />
            </div>
            <h2 className="m-0 text-[0.9375rem] font-semibold text-[var(--text-primary)]">
              {tab === "open"
                ? "All caught up"
                : tab === "done"
                  ? "No completed items yet"
                  : "Your inbox is empty"}
            </h2>
            <p className="mt-1.5 max-w-sm text-[0.78125rem] text-[var(--text-secondary)]">
              {tab === "open"
                ? "Nothing is waiting on you right now. Tool approvals, questions, and reviews from your spaces will show up here."
                : "Resolved and dismissed items will appear here for reference or reopening."}
            </p>
          </div>
        ) : (
          <div className="mx-auto flex max-w-3xl flex-col gap-3 pb-4">
            {visibleItems.map((item) => {
              const isOpen = item.status === "Open";
              const isBusy = busyItemId === item.id;
              const bot = botsBySpace[item.spaceId];
              const parsedLink = parseInboxDeepLink(item.link, spaces, item.spaceId);
              const itemError = actionErrorById[item.id];
              const hasDraftNote = Boolean(noteDrafts[item.id]?.trim());

              const accentBorderClass =
                isOpen && item.urgency === "Urgent"
                  ? "border-l-[3px] border-l-[var(--status-danger)]"
                  : isOpen && item.urgency === "High"
                    ? "border-l-[3px] border-l-[var(--status-warning)]"
                    : "";

              return (
                <article
                  key={item.id}
                  className={`rounded-2xl border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)] p-4 shadow-[var(--shadow-sm)] transition-colors hover:border-[var(--border-strong)] ${accentBorderClass}`}
                >
                  {/* Top row: avatar + title + badges */}
                  <div className="flex items-start gap-3">
                    <div className="mt-0.5 shrink-0">
                      <InboxItemAvatar item={item} bot={bot} />
                    </div>

                    <div className="min-w-0 flex-1">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <h2 className="m-0 text-[0.875rem] font-semibold leading-snug text-[var(--text-primary)]">
                          {item.title}
                        </h2>
                      </div>

                      <div className="mt-1 flex flex-wrap items-center gap-1.5 text-[0.71875rem]">
                        <span className="font-medium text-[var(--text-secondary)]">
                          {item.spaceName || "Space"}
                        </span>
                        <span className="text-[var(--text-muted)]">·</span>
                        <span className="text-[var(--text-muted)] tabular-nums">
                          {formatRelativeTimestamp(item.createdAt, nowMs)}
                        </span>

                        <span
                          className={`inline-flex items-center rounded-full border px-2 py-0.5 text-[0.65625rem] leading-none ${urgencyBadgeClass(
                            item.urgency,
                          )}`}
                        >
                          {urgencyLabel(item.urgency)}
                        </span>

                        <span
                          className={`inline-flex items-center rounded-full border px-2 py-0.5 text-[0.65625rem] leading-none font-medium ${kindBadgeClass(
                            item.kind,
                          )}`}
                        >
                          {kindLabel(item.kind)}
                        </span>

                        {!isOpen && (
                          <span className="inline-flex items-center rounded-full bg-[var(--bg-active)] px-2 py-0.5 text-[0.65625rem] leading-none font-medium text-[var(--text-secondary)]">
                            {statusLabel(item.status)}
                          </span>
                        )}
                      </div>
                    </div>
                  </div>

                  {/* Summary */}
                  {item.summary.trim() && (
                    <p className="mt-2.5 mb-0 whitespace-pre-wrap text-[0.8125rem] leading-relaxed text-[var(--text-secondary)]">
                      {item.summary}
                    </p>
                  )}

                  {/* Resolution note */}
                  {!isOpen && item.resolutionNote?.trim() && (
                    <div
                      className={`mt-2.5 rounded-lg border px-3 py-2 text-[0.75rem] ${
                        isTimedOutNote(item.resolutionNote)
                          ? "border-[var(--status-warning-border)] bg-[var(--status-warning-bg)]/60 text-[var(--status-warning-text)]"
                          : "border-[var(--border-subtle)] bg-[var(--bg-rail-space)] text-[var(--text-secondary)]"
                      }`}
                    >
                      <span className="font-semibold text-[var(--text-primary)]">Note: </span>
                      <span className="whitespace-pre-wrap">{item.resolutionNote}</span>
                    </div>
                  )}

                  {/* Live inline Approval controls (Desktop #154 parity) */}
                  {isOpen && item.pendingApproval && (
                    <InlineApprovalControls
                      approval={item.pendingApproval}
                      expiresAt={item.expiresAt}
                      nowMs={nowMs}
                      onResolved={() => void fetchInbox({ silent: true })}
                    />
                  )}

                  {/* Live inline ask_user Question controls (Desktop #154 parity) */}
                  {isOpen && item.pendingQuestion && (
                    <InlineQuestionControls
                      question={item.pendingQuestion}
                      onAnswered={() => void fetchInbox({ silent: true })}
                    />
                  )}

                  {/* Per-item action error */}
                  {itemError && (
                    <div
                      role="alert"
                      className="mt-2.5 flex items-center gap-1.5 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-2.5 py-1.5 text-[0.75rem] text-[var(--status-danger-text)]"
                    >
                      <AlertCircle className="h-3.5 w-3.5 shrink-0" />
                      <span>{itemError}</span>
                    </div>
                  )}

                  {/* Action bar */}
                  <div className="mt-3 flex flex-wrap items-center justify-between gap-2 border-t border-[var(--border-subtle)]/70 pt-2.5">
                    <div className="flex flex-wrap items-center gap-1.5">
                      {isOpen ? (
                        <>
                          {!item.pendingApproval && !item.pendingQuestion && (
                            <>
                              <button
                                type="button"
                                disabled={isBusy}
                                onClick={() => void handleQuickResolve(item, "done")}
                                className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg bg-[var(--accent)] px-2.5 py-1.5 text-[0.75rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:opacity-50"
                              >
                                {isBusy ? (
                                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                                ) : (
                                  <Check className="h-3.5 w-3.5" />
                                )}
                                Done
                              </button>

                              <button
                                type="button"
                                disabled={isBusy}
                                onClick={() => openNoteModal(item)}
                                className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-2.5 py-1.5 text-[0.75rem] font-medium text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:opacity-50"
                              >
                                <MessageSquarePlus className="h-3.5 w-3.5 text-[var(--accent-text)]" />
                                {hasDraftNote ? "Done with Note (draft)" : "Done with Note"}
                              </button>
                            </>
                          )}

                          <button
                            type="button"
                            disabled={isBusy}
                            onClick={() => void handleQuickResolve(item, "dismissed")}
                            className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] bg-transparent px-2.5 py-1.5 text-[0.75rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-50"
                          >
                            <X className="h-3.5 w-3.5" />
                            Dismiss
                          </button>
                        </>
                      ) : (
                        <button
                          type="button"
                          disabled={isBusy}
                          onClick={() => void handleReopen(item)}
                          className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-2.5 py-1.5 text-[0.75rem] font-medium text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] disabled:opacity-50"
                        >
                          {isBusy ? (
                            <Loader2 className="h-3.5 w-3.5 animate-spin" />
                          ) : (
                            <RotateCcw className="h-3.5 w-3.5" />
                          )}
                          Reopen
                        </button>
                      )}
                    </div>

                    {parsedLink && item.link && (
                      <button
                        type="button"
                        onClick={() => handleOpenLink(item)}
                        className="inline-flex cursor-pointer items-center gap-1.5 rounded-lg px-2.5 py-1.5 text-[0.75rem] font-semibold text-[var(--accent-text)] transition-colors hover:bg-[var(--accent-soft)]"
                      >
                        <span>{linkButtonLabel(item.link)}</span>
                        <ExternalLink className="h-3.5 w-3.5" />
                      </button>
                    )}
                  </div>
                </article>
              );
            })}
          </div>
        )}
      </div>

      {/* Done with Note modal */}
      <ResolveWithNoteModal
        item={noteModalItem}
        noteDraft={noteModalItem ? (noteDrafts[noteModalItem.id] ?? "") : ""}
        submitting={noteModalSubmitting}
        error={noteModalError}
        onChangeNote={(val) => {
          if (!noteModalItem) return;
          setNoteDrafts((prev) => ({ ...prev, [noteModalItem.id]: val }));
          if (noteModalError) setNoteModalError(null);
        }}
        onClose={closeNoteModal}
        onSubmit={() => void handleSubmitNoteModal()}
      />
    </div>
  );
}
