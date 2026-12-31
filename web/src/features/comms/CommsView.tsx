import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertCircle,
  ArrowDown,
  GitBranch,
  Loader2,
  MessagesSquare,
  RefreshCw,
  X,
} from "lucide-react";
import { listCommsFeed, type CommsFeedItem } from "../../api/comms";
import { useAppStore, useRouter } from "../../state";
import { CommsComposer } from "./CommsComposer";
import { CommsMessageBubble } from "./CommsMessageBubble";
import {
  applyLiveFeedItem,
  feedItemMatchesFilters,
  replaceFeedItems,
} from "./commsUtils";
import { ImageLightbox, type LightboxImage } from "./ImageLightbox";

export function CommsView() {
  const { spaces, rootSpace, botsBySpace, subscribeToEvents } = useAppStore();
  const { navigate } = useRouter();

  const [items, setItems] = useState<CommsFeedItem[]>([]);
  const [loading, setLoading] = useState<boolean>(true);
  const [refreshing, setRefreshing] = useState<boolean>(false);
  const [error, setError] = useState<string | null>(null);
  const [spaceFilter, setSpaceFilter] = useState<string>("");
  const [threadFilter, setThreadFilter] = useState<string | null>(null);
  const [expandedIds, setExpandedIds] = useState<Set<string>>(() => new Set());
  const [lightboxImage, setLightboxImage] = useState<LightboxImage | null>(null);
  const [unseenCount, setUnseenCount] = useState<number>(0);
  const [externalDraft, setExternalDraft] = useState<{ text: string; seq: number } | null>(null);

  const feedRef = useRef<HTMLDivElement | null>(null);
  const nearBottomRef = useRef<boolean>(true);
  const itemIdsRef = useRef<Set<string>>(new Set());
  const fetchSeqRef = useRef<number>(0);
  const abortControllerRef = useRef<AbortController | null>(null);
  const spaceFilterRef = useRef<string>(spaceFilter);
  const threadFilterRef = useRef<string | null>(threadFilter);
  spaceFilterRef.current = spaceFilter;
  threadFilterRef.current = threadFilter;

  const scrollToBottom = useCallback((behavior: ScrollBehavior = "auto") => {
    const el = feedRef.current;
    if (!el) return;
    if (typeof el.scrollTo === "function") {
      el.scrollTo({ top: el.scrollHeight, behavior });
    } else {
      el.scrollTop = el.scrollHeight;
    }
    nearBottomRef.current = true;
    setUnseenCount(0);
  }, []);

  const fetchFeed = useCallback(
    async (opts?: { silent?: boolean }) => {
      abortControllerRef.current?.abort();
      const controller = new AbortController();
      abortControllerRef.current = controller;
      const seq = ++fetchSeqRef.current;

      if (opts?.silent) {
        setRefreshing(true);
      } else {
        setLoading(true);
        setUnseenCount(0);
        nearBottomRef.current = true;
      }
      try {
        const res = await listCommsFeed({
          spaceId: spaceFilterRef.current || undefined,
          threadId: threadFilterRef.current || undefined,
          limit: 120,
          signal: controller.signal,
        });
        if (seq !== fetchSeqRef.current || controller.signal.aborted) {
          return;
        }
        const prevIds = itemIdsRef.current;
        const nextItems = replaceFeedItems(res.items);
        const newlyArrived = opts?.silent
          ? nextItems.filter((item) => !prevIds.has(item.id)).length
          : 0;
        itemIdsRef.current = new Set(nextItems.map((item) => item.id));
        setItems(nextItems);
        setError(null);
        if (!opts?.silent || nearBottomRef.current) {
          requestAnimationFrame(() => scrollToBottom("auto"));
        } else if (newlyArrived > 0) {
          setUnseenCount((n) => n + newlyArrived);
        }
      } catch (err) {
        if (
          seq !== fetchSeqRef.current ||
          controller.signal.aborted ||
          (err instanceof DOMException && err.name === "AbortError")
        ) {
          return;
        }
        const msg = err instanceof Error ? err.message : "Failed to load Comms feed.";
        setError(msg);
      } finally {
        if (seq === fetchSeqRef.current) {
          setLoading(false);
          setRefreshing(false);
        }
      }
    },
    [scrollToBottom],
  );

  // Abort any in-flight feed request on unmount.
  useEffect(() => {
    return () => {
      abortControllerRef.current?.abort();
    };
  }, []);

  // Clear stale space filter if space is deleted.
  useEffect(() => {
    if (spaceFilter && !spaces.some((s) => s.id === spaceFilter)) {
      setSpaceFilter("");
    }
  }, [spaces, spaceFilter]);

  // Refetch whenever space or thread filter changes.
  useEffect(() => {
    void fetchFeed();
  }, [spaceFilter, threadFilter, fetchFeed]);

  // Live SSE stream subscription.
  useEffect(() => {
    return subscribeToEvents((msg) => {
      if (msg.kind === "resync") {
        void fetchFeed({ silent: true });
        return;
      }
      if (msg.kind !== "event") return;

      if (msg.event.type === "CommsFeedItemCreated") {
        const payload = msg.event.value as { item?: CommsFeedItem };
        if (!payload?.item) return;
        const incoming = payload.item;
        const activeSpace = spaceFilterRef.current || null;
        const activeThread = threadFilterRef.current;
        if (
          !feedItemMatchesFilters(incoming, activeSpace, activeThread) ||
          itemIdsRef.current.has(incoming.id)
        ) {
          return;
        }
        itemIdsRef.current.add(incoming.id);
        setItems((prev) => applyLiveFeedItem(prev, incoming, activeSpace, activeThread));
        if (nearBottomRef.current) {
          requestAnimationFrame(() => scrollToBottom("smooth"));
        } else {
          setUnseenCount((n) => n + 1);
        }
      }
    });
  }, [subscribeToEvents, fetchFeed, scrollToBottom]);

  const handleFeedScroll = () => {
    const el = feedRef.current;
    if (!el) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    const near = distanceFromBottom < 80;
    nearBottomRef.current = near;
    if (near && unseenCount > 0) {
      setUnseenCount(0);
    }
  };

  const handleToggleExpand = useCallback((itemId: string) => {
    setExpandedIds((prev) => {
      const next = new Set(prev);
      if (next.has(itemId)) {
        next.delete(itemId);
      } else {
        next.add(itemId);
      }
      return next;
    });
  }, []);

  const handleJumpToSpace = useCallback(
    (spaceId: string, sessionId?: string) => {
      if (rootSpace && spaceId === rootSpace.id) {
        navigate({ kind: "horsie" });
        return;
      }
      if (sessionId) {
        const bot = botsBySpace[spaceId];
        if (bot && bot.sessionId === sessionId) {
          navigate({ kind: "maintainer", spaceId });
        } else {
          navigate({ kind: "session", spaceId, sessionId });
        }
        return;
      }
      navigate({ kind: "maintainer", spaceId });
    },
    [rootSpace, botsBySpace, navigate],
  );

  const handleDeliveredItems = useCallback(
    (delivered: CommsFeedItem[]) => {
      if (delivered.length === 0) return;
      const activeSpace = spaceFilterRef.current || null;
      const activeThread = threadFilterRef.current;
      for (const item of delivered) {
        if (feedItemMatchesFilters(item, activeSpace, activeThread)) {
          itemIdsRef.current.add(item.id);
        }
      }
      setItems((prev) => {
        let next = prev;
        for (const item of delivered) {
          next = applyLiveFeedItem(next, item, activeSpace, activeThread);
        }
        return next;
      });
      requestAnimationFrame(() => scrollToBottom("smooth"));
    },
    [scrollToBottom],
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

  const setStarterMention = (mention: string) => {
    setExternalDraft((prev) => ({ text: mention, seq: (prev?.seq ?? 0) + 1 }));
  };

  return (
    <div className="flex h-full min-h-0 flex-col bg-[var(--bg-canvas)]">
      {/* Header bar */}
      <header className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-b border-[var(--border-subtle)] bg-[var(--bg-surface)] px-4 py-2.5">
        <div className="flex items-center gap-2.5">
          <span className="inline-flex h-7 w-7 items-center justify-center rounded-lg bg-[var(--accent-soft)] text-[var(--accent-text)]">
            <MessagesSquare className="h-4 w-4" />
          </span>
          <div>
            <h1 className="m-0 text-[0.90625rem] font-semibold leading-tight text-[var(--text-primary)]">
              Comms
            </h1>
            <p className="m-0 text-[0.71875rem] text-[var(--text-muted)]">
              Unified cross-space group chat
            </p>
          </div>
        </div>

        <div className="flex items-center gap-2">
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
            onClick={() => void fetchFeed({ silent: true })}
            disabled={loading || refreshing}
            title="Refresh feed"
            aria-label="Refresh feed"
            className="inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)] text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-45"
          >
            <RefreshCw className={`h-3.5 w-3.5 ${refreshing ? "animate-spin" : ""}`} />
          </button>
        </div>
      </header>

      {/* Active thread filter bar */}
      {threadFilter && (
        <div className="flex shrink-0 items-center justify-between gap-2 border-b border-[var(--border-subtle)] bg-[var(--accent-soft)] px-4 py-1.5 text-[0.75rem]">
          <div className="flex items-center gap-1.5 text-[var(--text-primary)]">
            <GitBranch className="h-3.5 w-3.5 text-[var(--accent-text)]" />
            <span>
              Filtered by thread{" "}
              <code className="rounded bg-[var(--bg-surface)] px-1.5 py-0.5 font-mono text-[0.6875rem]">
                {threadFilter}
              </code>
            </span>
          </div>
          <button
            type="button"
            onClick={() => setThreadFilter(null)}
            className="inline-flex cursor-pointer items-center gap-1 rounded-md bg-[var(--bg-surface)] px-2 py-0.5 text-[0.71875rem] font-medium text-[var(--text-primary)] shadow-[var(--shadow-sm)] transition-colors hover:bg-[var(--bg-hover)]"
          >
            <X className="h-3 w-3" />
            Clear thread
          </button>
        </div>
      )}

      {/* Feed timeline */}
      <div className="relative min-h-0 flex-1">
        <div
          ref={feedRef}
          onScroll={handleFeedScroll}
          className="h-full overflow-y-auto px-4 py-4"
        >
          {loading ? (
            <div className="flex h-full flex-col items-center justify-center gap-2 text-[var(--text-muted)]">
              <Loader2 className="h-5 w-5 animate-spin" />
              <span className="text-[0.78125rem]">Loading Comms feed…</span>
            </div>
          ) : error ? (
            <div className="mx-auto my-8 max-w-md rounded-xl border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] p-4 text-center">
              <AlertCircle className="mx-auto mb-2 h-5 w-5 text-[var(--status-danger)]" />
              <p className="m-0 text-[0.8125rem] font-medium text-[var(--status-danger-text)]">
                {error}
              </p>
              <button
                type="button"
                onClick={() => void fetchFeed()}
                className="mt-3 cursor-pointer rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1.5 text-[0.75rem] font-medium text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
              >
                Retry
              </button>
            </div>
          ) : items.length === 0 ? (
            <div className="flex h-full flex-col items-center justify-center px-6 text-center">
              <div className="mb-3 inline-flex h-12 w-12 items-center justify-center rounded-2xl bg-[var(--accent-soft)] text-[var(--accent-text)]">
                <MessagesSquare className="h-6 w-6" />
              </div>
              <h2 className="m-0 text-[0.9375rem] font-semibold text-[var(--text-primary)]">
                {threadFilter
                  ? "No messages in this thread"
                  : spaceFilter
                    ? "No messages for this space yet"
                    : "Start a cross-space conversation"}
              </h2>
              <p className="mt-1.5 max-w-sm text-[0.78125rem] text-[var(--text-secondary)]">
                Mention <span className="font-semibold text-[var(--accent-text)]">@Horsie</span>, any
                space maintainer, or{" "}
                <span className="font-semibold text-[var(--accent-text)]">@all</span> — or write
                freely and let Horsie auto-route it.
              </p>
              {!threadFilter && (
                <div className="mt-4 flex flex-wrap justify-center gap-2">
                  <button
                    type="button"
                    onClick={() => setStarterMention("@Horsie ")}
                    className="cursor-pointer rounded-full border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1 text-[0.75rem] font-medium text-[var(--accent-text)] transition-colors hover:border-[var(--accent)] hover:bg-[var(--accent-soft)]"
                  >
                    @Horsie
                  </button>
                  <button
                    type="button"
                    onClick={() => setStarterMention("@all ")}
                    className="cursor-pointer rounded-full border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1 text-[0.75rem] font-medium text-[var(--accent-text)] transition-colors hover:border-[var(--accent)] hover:bg-[var(--accent-soft)]"
                  >
                    @all
                  </button>
                </div>
              )}
            </div>
          ) : (
            <div className="mx-auto flex max-w-3xl flex-col gap-3.5 pb-2">
              {items.map((item) => (
                <CommsMessageBubble
                  key={item.id}
                  item={item}
                  botsBySpace={botsBySpace}
                  expanded={expandedIds.has(item.id)}
                  onToggleExpand={handleToggleExpand}
                  onSelectThread={setThreadFilter}
                  onJumpToSpace={handleJumpToSpace}
                  onOpenImage={setLightboxImage}
                />
              ))}
            </div>
          )}
        </div>

        {/* Jump to latest floating pill */}
        {unseenCount > 0 && (
          <button
            type="button"
            onClick={() => scrollToBottom("smooth")}
            className="absolute bottom-3 left-1/2 z-10 inline-flex -translate-x-1/2 cursor-pointer items-center gap-1.5 rounded-full bg-[var(--accent)] px-3 py-1.5 text-[0.75rem] font-medium text-white shadow-[var(--shadow-md)] transition-transform hover:scale-[1.02] hover:bg-[var(--accent-hover)]"
          >
            <ArrowDown className="h-3.5 w-3.5" />
            {unseenCount} new {unseenCount === 1 ? "message" : "messages"}
          </button>
        )}
      </div>

      {/* Composer */}
      <CommsComposer
        spaces={spaces}
        botsBySpace={botsBySpace}
        externalDraftRequest={externalDraft}
        onDeliveredItems={handleDeliveredItems}
      />

      {/* Image lightbox */}
      <ImageLightbox image={lightboxImage} onClose={() => setLightboxImage(null)} />
    </div>
  );
}
