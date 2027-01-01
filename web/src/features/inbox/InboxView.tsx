import { useCallback, useEffect, useMemo, useState } from "react";
import { AlertCircle, CheckCircle2, Info, Loader2, RefreshCw, WifiOff, X } from "lucide-react";
import type { UserInboxItem } from "../../api";
import { listUserInboxItems } from "../../api/inbox";
import { ViewHeader, ViewTitle } from "../../components/ViewHeader";
import { useAppStore, useRouter } from "../../state";
import {
  countItemsForTab,
  filterAndSortInboxItems,
  hasOpenExpiringItems,
  parseInboxDeepLink,
  upsertInboxItem,
  type InboxTab,
} from "./inboxUtils";
import { InboxItemCard } from "./InboxItemCard";
import { CONFLICT_MESSAGE } from "./questionModel";

function useBrowserOnline(): boolean {
  const [online, setOnline] = useState<boolean>(() =>
    typeof navigator === "undefined" ? true : navigator.onLine !== false,
  );
  useEffect(() => {
    const on = () => setOnline(true);
    const off = () => setOnline(false);
    window.addEventListener("online", on);
    window.addEventListener("offline", off);
    return () => {
      window.removeEventListener("online", on);
      window.removeEventListener("offline", off);
    };
  }, []);
  return online;
}

export function InboxView() {
  const { api, spaces, botsBySpace, subscribeToEvents, sseStatus } = useAppStore();
  const { navigate } = useRouter();
  const browserOnline = useBrowserOnline();
  const offline = !browserOnline || sseStatus === "offline";

  const [items, setItems] = useState<UserInboxItem[]>([]);
  const [loading, setLoading] = useState<boolean>(true);
  const [refreshing, setRefreshing] = useState<boolean>(false);
  const [error, setError] = useState<string | null>(null);
  const [tab, setTab] = useState<InboxTab>("open");
  const [spaceFilter, setSpaceFilter] = useState<string>("");
  /** View-level notice, e.g. a 409 "already answered elsewhere" whose card moved tabs. */
  const [notice, setNotice] = useState<string | null>(null);

  // Live clock for expiring approval countdowns
  const [nowMs, setNowMs] = useState<number>(() => Date.now());

  const fetchInbox = useCallback(
    async (opts?: { silent?: boolean }) => {
      if (opts?.silent) {
        setRefreshing(true);
      } else {
        setLoading(true);
      }
      try {
        const res = await listUserInboxItems({ status: "all", limit: 200 }, api);
        setItems(res.items);
        setError(null);
      } catch (err) {
        setError(err instanceof Error ? err.message : "Failed to load inbox.");
      } finally {
        setLoading(false);
        setRefreshing(false);
      }
    },
    [api],
  );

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

  const handleItemUpdated = useCallback((updated: UserInboxItem) => {
    setItems((prev) => upsertInboxItem(prev, updated));
  }, []);

  const handleConflict = useCallback(
    (item: UserInboxItem) => {
      setNotice(`“${item.title}”: ${CONFLICT_MESSAGE} The inbox was refreshed.`);
      void fetchInbox({ silent: true });
    },
    [fetchInbox],
  );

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
      <ViewHeader
        title={
          <div className="flex min-w-0 items-center gap-2">
            <ViewTitle>Inbox</ViewTitle>
            {tabCounts.open > 0 && (
              <span className="hidden shrink-0 items-center rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[0.6875rem] font-semibold text-[var(--accent-text)] tabular-nums @xl:inline-flex">
                {tabCounts.open} open
              </span>
            )}
          </div>
        }
        actions={
          <>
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
                    className={`inline-flex cursor-pointer items-center gap-1.5 rounded-md px-2 py-0.5 @xl:px-2.5 text-[0.75rem] font-medium transition-colors ${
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
          </>
        }
        overflowActions={
          <>
            {/* Space filter */}
            <select
              aria-label="Filter by space"
              value={spaceFilter}
              onChange={(e) => setSpaceFilter(e.target.value)}
              className="h-7 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-2 @3xl:max-w-[14rem] text-[0.78125rem] text-[var(--text-primary)] focus:border-[var(--accent)]"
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
              data-close-overflow
              disabled={loading || refreshing}
              title="Refresh inbox"
              aria-label="Refresh inbox"
              className="inline-flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)] text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-45"
            >
              <RefreshCw className={`h-3.5 w-3.5 ${refreshing ? "animate-spin" : ""}`} />
            </button>
          </>
        }
      />

      {/* Content */}
      <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4">
        {(offline || notice) && (
          <div className="mx-auto mb-3 flex max-w-3xl flex-col gap-2">
            {offline && (
              <div
                role="status"
                className="flex items-center gap-2 rounded-xl border border-[var(--status-warning-border)] bg-[var(--status-warning-bg)] px-3 py-2 text-[0.75rem] text-[var(--status-warning-text)]"
              >
                <WifiOff className="h-3.5 w-3.5 shrink-0" />
                <span>You're offline. Answers are disabled until the connection returns.</span>
              </div>
            )}
            {notice && (
              <div
                role="status"
                data-testid="inbox-notice"
                className="flex items-center gap-2 rounded-xl border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-2 text-[0.75rem] text-[var(--text-primary)]"
              >
                <Info className="h-3.5 w-3.5 shrink-0 text-[var(--accent-text)]" />
                <span className="flex-1">{notice}</span>
                <button
                  type="button"
                  aria-label="Dismiss notice"
                  onClick={() => setNotice(null)}
                  className="inline-flex h-6 w-6 cursor-pointer items-center justify-center rounded-md text-[var(--text-muted)] hover:bg-[var(--bg-hover)]"
                >
                  <X className="h-3.5 w-3.5" />
                </button>
              </div>
            )}
          </div>
        )}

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
                ? "Nothing is waiting on you right now. Questions, approvals and updates from your spaces will show up here."
                : "Answered and dismissed items will appear here for reference or reopening."}
            </p>
          </div>
        ) : (
          <div className="mx-auto flex max-w-3xl flex-col gap-3 pb-4">
            {visibleItems.map((item) => (
              <InboxItemCard
                key={item.id}
                item={item}
                api={api}
                bot={botsBySpace[item.spaceId]}
                spaces={spaces}
                nowMs={nowMs}
                offline={offline}
                onItemUpdated={handleItemUpdated}
                onConflict={handleConflict}
                onOpenLink={handleOpenLink}
              />
            ))}
          </div>
        )}
      </div>
    </div>
  );
}
