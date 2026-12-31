import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  CircleDot,
  FileText,
  Inbox,
  Kanban,
  Loader2,
  MessageSquare,
  Plus,
  Radio,
  Search,
  Settings,
  Sparkles,
} from "lucide-react";
import type { Session } from "../../api";
import { createSpaceIssue, getSpaceBoard, type Issue } from "../../api/issues";
import { listSpacePages, type PageSummary } from "../../api/pages";
import { BotAvatar } from "../../components/BotAvatar";
import { getRouteSpaceId, useAppStore, useRouter } from "../../state";
import { SETTINGS_TAB_META } from "../settings/settingsLogic";
import {
  parseQuickCreateIssue,
  rankSwitcherItems,
  type SwitcherItem,
} from "./switcherRanking";

interface RemoteIndex {
  sessions: Session[];
  issues: Issue[];
  pages: PageSummary[];
}

const EMPTY_INDEX: RemoteIndex = { sessions: [], issues: [], pages: [] };

function ts(value?: string): number | undefined {
  if (!value) return undefined;
  const n = Date.parse(value);
  return Number.isNaN(n) ? undefined : n;
}

type Row =
  | { type: "item"; item: SwitcherItem }
  | {
      type: "create";
      title: string;
      spaceId: string;
      spaceName: string;
      /** `+ title` rows may be created with Enter; implicit fallback rows are click-only. */
      explicit: boolean;
    };

function rowKey(row: Row): string {
  return row.type === "item" ? row.item.id : `create:${row.explicit ? "explicit" : "implicit"}`;
}

export function QuickSwitcher() {
  const { api, quickSwitcherOpen, setQuickSwitcherOpen, spaces, userSpaces, botsBySpace } =
    useAppStore();
  const { route, navigate } = useRouter();
  const [query, setQuery] = useState("");
  // Selection is tracked by row key so rows arriving or reordering don't move the highlight.
  const [selectedKey, setSelectedKey] = useState<string | null>(null);
  const [createSpaceId, setCreateSpaceId] = useState<string | null>(null);
  const [remote, setRemote] = useState<RemoteIndex>(EMPTY_INDEX);
  const [loading, setLoading] = useState(false);
  const [creating, setCreating] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const listRef = useRef<HTMLDivElement>(null);

  // Read the current spaces at open time without re-running the load on every store refresh
  // (the store replaces `userSpaces` on each turn/session/bot event).
  const userSpacesRef = useRef(userSpaces);
  userSpacesRef.current = userSpaces;

  // Load sessions, issues, and pages once per open.
  useEffect(() => {
    if (!quickSwitcherOpen) {
      setQuery("");
      setSelectedKey(null);
      setCreateSpaceId(null);
      setError(null);
      return;
    }
    let cancelled = false;
    setLoading(true);
    const spaceIds = userSpacesRef.current.map((s) => s.id);
    void Promise.all([
      api.listSessions().then((r) => r.sessions).catch(() => [] as Session[]),
      Promise.all(
        spaceIds.map((id) =>
          getSpaceBoard(api, id)
            .then((r) => r.issues.map((i) => i.issue))
            .catch(() => [] as Issue[]),
        ),
      ).then((lists) => lists.flat()),
      Promise.all(
        spaceIds.map((id) =>
          listSpacePages(id, undefined, api)
            .then((r) => r.pages)
            .catch(() => [] as PageSummary[]),
        ),
      ).then((lists) => lists.flat()),
    ]).then(([sessions, issues, pages]) => {
      if (cancelled) return;
      setRemote({ sessions, issues, pages });
      setLoading(false);
    });
    return () => {
      cancelled = true;
    };
  }, [quickSwitcherOpen, api]);

  const spaceName = useCallback(
    (id: string) => spaces.find((s) => s.id === id)?.name ?? id,
    [spaces],
  );

  const items = useMemo<SwitcherItem[]>(() => {
    const out: SwitcherItem[] = [
      { id: "hq:horsie", label: "Horsie", category: "HQ", route: { kind: "horsie" } },
      { id: "hq:inbox", label: "Inbox", category: "HQ", route: { kind: "inbox" }, keywords: ["For Me"] },
      { id: "hq:comms", label: "Comms", category: "HQ", route: { kind: "comms" } },
    ];
    for (const tab of SETTINGS_TAB_META) {
      out.push({
        id: `settings:${tab.id}`,
        label: tab.id === "general" ? "Settings" : `Settings: ${tab.label}`,
        category: "Settings",
        detail: tab.description,
        route: { kind: "settings", tab: tab.id },
      });
    }
    for (const s of userSpaces) {
      out.push({
        id: `space:${s.id}`,
        label: s.name,
        category: "Space",
        route: { kind: "maintainer", spaceId: s.id },
        spaceId: s.id,
        keywords: s.tags,
      });
      out.push({
        id: `view:issues:${s.id}`,
        label: `${s.name} Issues`,
        category: "View",
        detail: "Kanban board",
        route: { kind: "issues", spaceId: s.id },
      });
      out.push({
        id: `view:settings:${s.id}`,
        label: `${s.name} Settings`,
        category: "View",
        route: { kind: "settings", spaceId: s.id, tab: "spaces" },
      });
    }
    const botSessionIds = new Set(Object.values(botsBySpace).map((b) => b.sessionId));
    for (const sess of remote.sessions) {
      if (botSessionIds.has(sess.id) || sess.parentSessionId || sess.archivedAt) continue;
      out.push({
        id: `session:${sess.id}`,
        label: sess.title || "Untitled session",
        category: "Session",
        detail: spaceName(sess.spaceId),
        route: { kind: "session", spaceId: sess.spaceId, sessionId: sess.id },
        updatedAt: ts(sess.lastActivityAt ?? sess.updatedAt),
      });
    }
    for (const issue of remote.issues) {
      const sName = spaceName(issue.spaceId);
      out.push({
        id: `issue:${issue.id}`,
        label: issue.title,
        category: "Issue",
        detail: `#${sName}/${issue.number} · ${issue.status}`,
        keywords: [`#${issue.number}`, `${sName}/${issue.number}`],
        route: { kind: "issues", spaceId: issue.spaceId, issueId: issue.id },
        updatedAt: ts(issue.updatedAt),
      });
    }
    for (const page of remote.pages) {
      out.push({
        id: `page:${page.id}`,
        label: page.title || "Untitled page",
        category: "Page",
        detail: spaceName(page.spaceId),
        route: { kind: "page", spaceId: page.spaceId, pageId: page.id },
        updatedAt: ts(page.updatedAt),
      });
    }
    return out;
  }, [userSpaces, botsBySpace, remote, spaceName]);

  // Quick-create target: the current space, else the first user space.
  const createSpace = useMemo(() => {
    const routeSpaceId = getRouteSpaceId(route);
    return (
      userSpaces.find((s) => s.id === createSpaceId) ??
      userSpaces.find((s) => s.id === routeSpaceId) ??
      userSpaces[0]
    );
  }, [route, userSpaces, createSpaceId]);

  const cycleCreateSpace = (dir: 1 | -1) => {
    if (userSpaces.length < 2 || !createSpace) return;
    const i = userSpaces.findIndex((s) => s.id === createSpace.id);
    setCreateSpaceId(userSpaces[(i + dir + userSpaces.length) % userSpaces.length].id);
  };

  const rows = useMemo<Row[]>(() => {
    const explicitTitle = parseQuickCreateIssue(query);
    const ranked = explicitTitle ? [] : rankSwitcherItems(items, query);
    const out: Row[] = ranked.map((item) => ({ type: "item", item }));
    const title = explicitTitle ?? query.trim();
    if (title && createSpace) {
      const row: Row = {
        type: "create",
        title,
        spaceId: createSpace.id,
        spaceName: createSpace.name,
        explicit: explicitTitle !== null,
      };
      if (explicitTitle) out.unshift(row);
      else out.push(row);
    }
    return out;
  }, [items, query, createSpace]);

  useEffect(() => {
    setSelectedKey(null);
  }, [query]);

  const selectedIndex = useMemo(() => {
    if (rows.length === 0) return 0;
    const idx = selectedKey === null ? -1 : rows.findIndex((r) => rowKey(r) === selectedKey);
    return idx >= 0 ? idx : 0;
  }, [rows, selectedKey]);

  const selectIndex = (i: number) => {
    const row = rows[i];
    if (row) setSelectedKey(rowKey(row));
  };

  useEffect(() => {
    const el = listRef.current?.querySelector<HTMLElement>(`[data-row-index="${selectedIndex}"]`);
    el?.scrollIntoView?.({ block: "nearest" });
  }, [selectedIndex]);

  const activate = useCallback(
    async (row: Row | undefined) => {
      if (!row) return;
      if (row.type === "item") {
        navigate(row.item.route);
        setQuickSwitcherOpen(false);
        return;
      }
      setCreating(true);
      setError(null);
      try {
        const issue = await createSpaceIssue(api, row.spaceId, { title: row.title });
        navigate({ kind: "issues", spaceId: row.spaceId, issueId: issue.id });
        setQuickSwitcherOpen(false);
      } catch (e) {
        setError(e instanceof Error ? e.message : "Failed to create issue");
      } finally {
        setCreating(false);
      }
    },
    [api, navigate, setQuickSwitcherOpen],
  );

  const onKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      setQuickSwitcherOpen(false);
    } else if (e.key === "ArrowDown" || (e.ctrlKey && e.key === "n")) {
      e.preventDefault();
      if (rows.length > 0) selectIndex((selectedIndex + 1) % rows.length);
    } else if (e.key === "ArrowUp" || (e.ctrlKey && e.key === "p")) {
      e.preventDefault();
      if (rows.length > 0) selectIndex((selectedIndex - 1 + rows.length) % rows.length);
    } else if (e.key === "Tab" && rows.some((r) => r.type === "create")) {
      // Tab / Shift+Tab picks the space a new issue is created in.
      e.preventDefault();
      cycleCreateSpace(e.shiftKey ? -1 : 1);
    } else if (e.key === "Enter") {
      // Ignore Enter that commits an IME composition.
      if (e.nativeEvent.isComposing || e.keyCode === 229) return;
      e.preventDefault();
      const row = rows[selectedIndex];
      // Only `+ title` creates with Enter, so Enter on a query with no matches never files a stray issue.
      if (!row || creating || (row.type === "create" && !row.explicit)) return;
      void activate(row);
    }
  };

  if (!quickSwitcherOpen) return null;

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label="Quick Switcher"
      className="fixed inset-0 z-50 flex items-start justify-center bg-black/45 px-4 pt-[14vh] backdrop-blur-[2px]"
      onClick={(e) => {
        if (e.target === e.currentTarget) setQuickSwitcherOpen(false);
      }}
      onKeyDown={onKeyDown}
    >
      <div
        className="w-full max-w-[35rem] overflow-hidden rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)]"
        style={{ boxShadow: "var(--shadow-lg)" }}
      >
        <div className="flex items-center gap-2.5 border-b border-[var(--border-subtle)] px-3.5 py-2.5">
          <Search className="h-4 w-4 shrink-0 text-[var(--text-muted)]" />
          <input
            type="text"
            autoFocus
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="Jump to spaces, sessions, issues, pages… (+ to create issue)"
            aria-label="Quick switcher search"
            role="combobox"
            aria-expanded="true"
            aria-controls="quick-switcher-list"
            className="w-full bg-transparent text-[0.84375rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none"
          />
          {(loading || creating) && (
            <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin text-[var(--text-muted)]" />
          )}
          <kbd className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 text-[0.65625rem] text-[var(--text-muted)]">
            ESC
          </kbd>
        </div>

        {error && (
          <div
            role="alert"
            className="border-b border-[var(--border-subtle)] px-3.5 py-2 text-[0.75rem] text-[var(--status-danger-text)]"
          >
            {error}
          </div>
        )}

        <div
          id="quick-switcher-list"
          role="listbox"
          ref={listRef}
          className="max-h-[22.5rem] overflow-y-auto p-1.5"
        >
          {rows.length === 0 ? (
            <div className="px-3 py-8 text-center text-[0.78125rem] text-[var(--text-muted)]">
              No matches for “{query}”
            </div>
          ) : (
            rows.map((row, idx) => {
              const active = idx === selectedIndex;
              const key = rowKey(row);
              return (
                <button
                  key={key}
                  type="button"
                  role="option"
                  aria-selected={active}
                  data-row-index={idx}
                  onMouseEnter={() => selectIndex(idx)}
                  onClick={() => void activate(row)}
                  className={`flex w-full items-center justify-between gap-2.5 rounded-lg px-2.5 py-2 text-left text-[0.8125rem] transition-colors cursor-pointer ${
                    active
                      ? "bg-[var(--bg-active)] text-[var(--text-primary)]"
                      : "text-[var(--text-secondary)] hover:bg-[var(--bg-hover)]"
                  }`}
                >
                  {row.type === "create" ? (
                    <>
                      <span className="flex min-w-0 items-center gap-2.5">
                        <Plus className="h-4 w-4 shrink-0 text-[var(--accent)]" />
                        <span className="truncate text-[var(--text-primary)]">
                          Create issue “{row.title}”
                        </span>
                      </span>
                      <span className="shrink-0 text-[0.6875rem] text-[var(--text-muted)]">
                        in <span className="font-medium text-[var(--text-primary)]">{row.spaceName}</span>
                        {userSpaces.length > 1 && " · Tab to change"}
                        {!row.explicit && " · click to create"}
                      </span>
                    </>
                  ) : (
                    <>
                      <span className="flex min-w-0 items-center gap-2.5">
                        <ItemIcon item={row.item} bot={row.item.spaceId ? botsBySpace[row.item.spaceId] : undefined} />
                        <span className="min-w-0">
                          <span className="block truncate font-medium text-[var(--text-primary)]">
                            {row.item.label}
                          </span>
                          {row.item.detail && (
                            <span className="block truncate text-[0.71875rem] text-[var(--text-muted)]">
                              {row.item.detail}
                            </span>
                          )}
                        </span>
                      </span>
                      <span className="shrink-0 text-[0.6875rem] text-[var(--text-muted)]">
                        {row.item.category}
                      </span>
                    </>
                  )}
                </button>
              );
            })
          )}
        </div>
        <div className="flex items-center gap-3 border-t border-[var(--border-subtle)] px-3.5 py-1.5 text-[0.6875rem] text-[var(--text-muted)]">
          <span>↑↓ navigate</span>
          <span>↵ open</span>
          <span>+ title → new issue</span>
        </div>
      </div>
    </div>
  );
}

function ItemIcon({
  item,
  bot,
}: {
  item: SwitcherItem;
  bot?: Parameters<typeof BotAvatar>[0]["bot"];
}) {
  const cls = "h-4 w-4 shrink-0 text-[var(--text-muted)]";
  switch (item.category) {
    case "Space":
      return <BotAvatar bot={bot} fallbackLabel={item.label} size={18} />;
    case "HQ":
      if (item.id === "hq:inbox") return <Inbox className={cls} />;
      if (item.id === "hq:comms") return <Radio className={cls} />;
      return <Sparkles className="h-4 w-4 shrink-0 text-[var(--accent)]" />;
    case "Session":
      return <MessageSquare className={cls} />;
    case "Issue":
      return <CircleDot className={cls} />;
    case "Page":
      return <FileText className={cls} />;
    case "View":
      return item.id.startsWith("view:issues") ? <Kanban className={cls} /> : <Settings className={cls} />;
    case "Settings":
      return <Settings className={cls} />;
  }
}
