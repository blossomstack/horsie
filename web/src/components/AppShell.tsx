import { useEffect, useMemo, useState } from "react";
import {
  Archive,
  ChevronDown,
  ChevronRight,
  Columns2,
  Inbox,
  Kanban,
  Loader2,
  Menu,
  MessageSquare,
  Moon,
  PanelLeftClose,
  PanelLeftOpen,
  Plus,
  Radio,
  Search,
  Settings,
  Sun,
  Trash2,
  X,
} from "lucide-react";
import { FeatureView, LazyView, SettingsView } from "../features/registry";
import { SetupWizard, useStartupOnboarding } from "../features/setup/SetupWizard";
import { QuickSwitcher } from "../features/switcher/QuickSwitcher";
import {
  getRouteSpaceId,
  isSpaceRailRoute,
  useAppStore,
  useRouter,
  useTheme,
  type AppRoute,
} from "../state";
import { BotAvatar } from "./BotAvatar";
import { ConfirmDialog } from "./ConfirmDialog";
import { ConnectionBanner } from "./ConnectionBanner";
import { CreateSpaceModal } from "./CreateSpaceModal";
import { HorsieLogo } from "./HorsieLogo";
import { useViewHeaderSlots, ViewHeaderContext, ViewTitle } from "./ViewHeader";
import { yieldsToEditable } from "../utils/keyboard";

function navItemClass(active: boolean): string {
  return `group flex w-full items-center justify-between gap-2 rounded-lg px-2 py-1.5 text-[0.8125rem] transition-colors cursor-pointer ${
    active
      ? "bg-[var(--bg-active)] font-medium text-[var(--text-primary)]"
      : "text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
  }`;
}

export function AppShell() {
  const {
    spaces,
    rootSpace,
    userSpaces,
    botsBySpace,
    runningSessionCountBySpace,
    activeSpaceView,
    activeSpaceLoading,
    userInboxOpenCount,
    userInboxUrgentCount,
    sseStatus,
    sseAttempt,
    globalRailCollapsed,
    spaceRailCollapsed,
    mobileDrawerOpen,
    refreshAll,
    createSession,
    archiveSession,
    deleteSession,
    toggleGlobalRail,
    toggleSpaceRail,
    stepSidebarCollapse,
    setMobileDrawerOpen,
    setQuickSwitcherOpen,
    setCreateSpaceOpen,
  } = useAppStore();
  const { route, navigate } = useRouter();
  const { resolvedTheme, toggleTheme } = useTheme();
  useStartupOnboarding();
  const { slots: headerSlots, setTitleSlot, setActionsSlot, titleOverridden } =
    useViewHeaderSlots();

  const [sessionsExpanded, setSessionsExpanded] = useState(true);
  const [creatingSession, setCreatingSession] = useState(false);
  const [sessionError, setSessionError] = useState<string | null>(null);
  const [busySessionId, setBusySessionId] = useState<string | null>(null);
  const [pendingDeleteSession, setPendingDeleteSession] = useState<{
    id: string;
    title: string;
  } | null>(null);

  const activeSpaceId = getRouteSpaceId(route);
  const activeSpace = useMemo(
    () => (activeSpaceId ? spaces.find((s) => s.id === activeSpaceId) : undefined),
    [spaces, activeSpaceId],
  );
  const showSpaceRail = Boolean(activeSpace && !activeSpace.isRoot && isSpaceRailRoute(route));
  // Desktop only: each rail collapses independently. The mobile drawer ignores both flags.
  const showDesktopGlobalRail = !globalRailCollapsed;
  const showDesktopSpaceRail = showSpaceRail && !spaceRailCollapsed;

  // Global keyboard shortcuts matching Horsie Desktop.
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const mod = e.metaKey || e.ctrlKey;
      if (mod && !e.shiftKey && !e.altKey) {
        const lower = e.key.toLowerCase();
        // Ctrl+B / Ctrl+K inside a text field are editing keys (macOS), not app shortcuts.
        if ((lower === "b" || lower === "k") && yieldsToEditable(e)) return;
        if (lower === "b") {
          e.preventDefault();
          stepSidebarCollapse(showSpaceRail);
          return;
        }
        if (lower === "k") {
          e.preventDefault();
          setQuickSwitcherOpen(true);
          return;
        }
        if (e.key === ",") {
          e.preventDefault();
          navigate({ kind: "settings" });
          return;
        }
      }
      if (e.key === "Escape" && mobileDrawerOpen) {
        setMobileDrawerOpen(false);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [
    stepSidebarCollapse,
    showSpaceRail,
    setQuickSwitcherOpen,
    navigate,
    mobileDrawerOpen,
    setMobileDrawerOpen,
  ]);

  // Clear transient session creation errors when switching spaces.
  useEffect(() => {
    setSessionError(null);
  }, [activeSpaceId]);

  const navigateAndCloseMobile = (next: AppRoute) => {
    navigate(next);
    setMobileDrawerOpen(false);
  };

  const rootBot = rootSpace ? botsBySpace[rootSpace.id] : undefined;
  const rootRunning = Boolean(
    rootBot?.isRunning || (rootSpace && (runningSessionCountBySpace[rootSpace.id] ?? 0) > 0),
  );

  // Filter out archived sessions and maintainer bot sessions from the Sessions list.
  const spaceMaintainerSummary =
    activeSpaceView && activeSpaceView.activeSpaceId === activeSpaceId
      ? activeSpaceView.bots[0]
      : undefined;
  const spaceMaintainerBot =
    spaceMaintainerSummary?.bot ?? (activeSpaceId ? botsBySpace[activeSpaceId] : undefined);

  const visibleSessions = useMemo(() => {
    if (!activeSpaceView || activeSpaceView.activeSpaceId !== activeSpaceId) return [];
    const botSessionIds = new Set(activeSpaceView.bots.map((b) => b.bot.sessionId));
    return activeSpaceView.sessions.filter(
      (s) => !s.archivedAt && !botSessionIds.has(s.id),
    );
  }, [activeSpaceView, activeSpaceId]);

  const openIssueCount =
    activeSpaceView && activeSpaceView.activeSpaceId === activeSpaceId
      ? activeSpaceView.openIssueCount
      : 0;

  const handleNewSession = async () => {
    if (!activeSpaceId || creatingSession) return;
    setCreatingSession(true);
    setSessionError(null);
    try {
      await createSession(activeSpaceId);
      setMobileDrawerOpen(false);
    } catch (err) {
      setSessionError(err instanceof Error ? err.message : "Could not create session.");
    } finally {
      setCreatingSession(false);
    }
  };

  const handleArchiveSession = async (sessionId: string) => {
    if (busySessionId) return;
    setBusySessionId(sessionId);
    try {
      await archiveSession(sessionId);
    } catch (err) {
      setSessionError(err instanceof Error ? err.message : "Could not archive session.");
    } finally {
      setBusySessionId(null);
    }
  };

  const handleConfirmDeleteSession = async () => {
    if (!pendingDeleteSession || busySessionId) return;
    setBusySessionId(pendingDeleteSession.id);
    setSessionError(null);
    try {
      await deleteSession(pendingDeleteSession.id);
      setPendingDeleteSession(null);
    } finally {
      setBusySessionId(null);
    }
  };

  // Header breadcrumb title for Column 3.
  const headerTitle = useMemo(() => {
    switch (route.kind) {
      case "horsie":
        return { primary: rootBot?.name || "Horsie", parent: "HQ" };
      case "inbox":
        return { primary: "Inbox", parent: "HQ" };
      case "comms":
        return { primary: "Comms", parent: "HQ" };
      case "settings":
        return {
          primary: activeSpace ? `${activeSpace.name} Settings` : "Settings",
          parent: activeSpace ? activeSpace.name : undefined,
        };
      case "maintainer":
        return {
          primary: spaceMaintainerBot?.name || "Maintainer",
          parent: activeSpace?.name,
        };
      case "issues":
        return { primary: "Issues", parent: activeSpace?.name };
      case "session": {
        const session = activeSpaceView?.sessions.find((s) => s.id === route.sessionId);
        return { primary: session?.title || "Session", parent: activeSpace?.name };
      }
      case "page":
        return { primary: "Page", parent: activeSpace?.name };
    }
  }, [route, rootBot, activeSpace, spaceMaintainerBot, activeSpaceView]);

  const globalRail = (
    <aside
      aria-label="Global navigation"
      className="flex h-full w-[12.5rem] shrink-0 flex-col border-r border-[var(--border-subtle)] bg-[var(--bg-rail-global)] select-none"
    >
      {/* Top: Jump… + Collapse Sidebar */}
      <div className="flex items-center gap-1.5 px-2.5 pt-2.5 pb-2">
        <button
          type="button"
          onClick={() => setQuickSwitcherOpen(true)}
          className="flex flex-1 items-center justify-between gap-2 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-2.5 py-1.5 text-[0.78125rem] text-[var(--text-muted)] hover:border-[var(--border-strong)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
          style={{ boxShadow: "var(--shadow-sm)" }}
        >
          <span className="flex items-center gap-1.5 truncate">
            <Search className="h-3.5 w-3.5 shrink-0" />
            <span>Jump…</span>
          </span>
          <kbd className="rounded bg-[var(--bg-kbd)] px-1 py-0.5 text-[0.625rem] font-medium text-[var(--text-muted)]">
            ⌘K
          </kbd>
        </button>

        <button
          type="button"
          onClick={toggleGlobalRail}
          title="Collapse global sidebar (⌘B)"
          aria-label="Collapse global sidebar"
          className="hidden md:inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
        >
          <PanelLeftClose className="h-4 w-4" />
        </button>
      </div>

      {/* Scrollable nav body */}
      <div className="flex-1 overflow-y-auto px-2 pb-2">
        {/* HQ section */}
        <div className="mt-1">
          <div className="px-2 pb-1 text-[0.65625rem] font-semibold tracking-wider text-[var(--text-muted)] uppercase">
            HQ
          </div>
          <nav className="space-y-0.5">
            <button
              type="button"
              onClick={() => navigateAndCloseMobile({ kind: "horsie" })}
              className={navItemClass(route.kind === "horsie")}
              aria-current={route.kind === "horsie" ? "page" : undefined}
            >
              <span className="flex min-w-0 items-center gap-2">
                {rootBot?.hasAvatar ? (
                  <BotAvatar bot={rootBot} fallbackLabel="Horsie" size={18} />
                ) : (
                  <HorsieLogo size={18} />
                )}
                <span className="truncate">Horsie</span>
              </span>
              {rootRunning && (
                <span
                  title="Running"
                  className="h-2 w-2 shrink-0 rounded-full bg-[var(--status-running)] animate-pulse-dot"
                />
              )}
            </button>

            <button
              type="button"
              onClick={() => navigateAndCloseMobile({ kind: "inbox" })}
              className={navItemClass(route.kind === "inbox")}
              aria-current={route.kind === "inbox" ? "page" : undefined}
            >
              <span className="flex min-w-0 items-center gap-2">
                <Inbox className="h-4 w-4 shrink-0 text-[var(--text-muted)]" />
                <span className="truncate">Inbox</span>
              </span>
              {userInboxOpenCount > 0 && (
                <span
                  data-testid="inbox-badge"
                  className="rounded-full px-1.5 py-0.5 text-[0.65625rem] font-semibold leading-none tabular-nums"
                  style={
                    userInboxUrgentCount > 0
                      ? {
                          backgroundColor: "var(--priority-urgent)",
                          color: "#ffffff",
                        }
                      : {
                          backgroundColor: "var(--accent-soft)",
                          color: "var(--accent-text)",
                        }
                  }
                >
                  {userInboxOpenCount}
                </span>
              )}
            </button>

            <button
              type="button"
              onClick={() => navigateAndCloseMobile({ kind: "comms" })}
              className={navItemClass(route.kind === "comms")}
              aria-current={route.kind === "comms" ? "page" : undefined}
            >
              <span className="flex min-w-0 items-center gap-2">
                <Radio className="h-4 w-4 shrink-0 text-[var(--text-muted)]" />
                <span className="truncate">Comms</span>
              </span>
            </button>
          </nav>
        </div>

        {/* Spaces section */}
        <div className="mt-4">
          <div className="flex items-center justify-between px-2 pb-1">
            <span className="text-[0.65625rem] font-semibold tracking-wider text-[var(--text-muted)] uppercase">
              Spaces
            </span>
            <button
              type="button"
              onClick={() => setCreateSpaceOpen(true)}
              title="New space"
              aria-label="New space"
              className="inline-flex h-5 w-5 items-center justify-center rounded text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
            >
              <Plus className="h-3.5 w-3.5" />
            </button>
          </div>

          <nav className="space-y-0.5">
            {userSpaces.length === 0 ? (
              <button
                type="button"
                onClick={() => setCreateSpaceOpen(true)}
                className="flex w-full items-center gap-2 rounded-lg border border-dashed border-[var(--border-strong)] px-2.5 py-2 text-[0.75rem] text-[var(--text-muted)] hover:border-[var(--accent)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
              >
                <Plus className="h-3.5 w-3.5" />
                <span>Create a space</span>
              </button>
            ) : (
              userSpaces.map((space) => {
                const isSelected = activeSpaceId === space.id;
                const bot = botsBySpace[space.id];
                const runningCount = runningSessionCountBySpace[space.id] ?? 0;
                return (
                  <button
                    key={space.id}
                    type="button"
                    onClick={() =>
                      navigateAndCloseMobile({ kind: "maintainer", spaceId: space.id })
                    }
                    className={navItemClass(isSelected)}
                    aria-current={isSelected ? "page" : undefined}
                  >
                    <span className="flex min-w-0 items-center gap-2">
                      <BotAvatar bot={bot} fallbackLabel={space.name} size={18} />
                      <span className="truncate">{space.name}</span>
                    </span>
                    {runningCount > 0 && (
                      <span
                        title={`${runningCount} active`}
                        className="h-2 w-2 shrink-0 rounded-full bg-[var(--status-running)] animate-pulse-dot"
                      />
                    )}
                  </button>
                );
              })
            )}
          </nav>
        </div>
      </div>

      {/* Bottom utility bar */}
      <div className="border-t border-[var(--border-subtle)] p-2 space-y-0.5">
        <div className="flex items-center gap-1">
          <button
            type="button"
            onClick={() => navigateAndCloseMobile({ kind: "settings" })}
            className={`${navItemClass(route.kind === "settings" && !route.spaceId)} flex-1`}
          >
            <span className="flex items-center gap-2">
              <Settings className="h-4 w-4 shrink-0 text-[var(--text-muted)]" />
              <span>Settings</span>
            </span>
            <kbd className="rounded bg-[var(--bg-kbd)] px-1 py-0.5 text-[0.625rem] text-[var(--text-muted)]">
              ⌘,
            </kbd>
          </button>

          <button
            type="button"
            onClick={toggleTheme}
            title={resolvedTheme === "dark" ? "Switch to light theme" : "Switch to dark theme"}
            aria-label={resolvedTheme === "dark" ? "Switch to light theme" : "Switch to dark theme"}
            className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
          >
            {resolvedTheme === "dark" ? (
              <Sun className="h-4 w-4" />
            ) : (
              <Moon className="h-4 w-4" />
            )}
          </button>
        </div>

      </div>
    </aside>
  );

  const spaceRail = showSpaceRail && activeSpace ? (
    <aside
      aria-label={`${activeSpace.name} navigation`}
      className="flex h-full w-[14.375rem] shrink-0 flex-col border-r border-[var(--border-subtle)] bg-[var(--bg-rail-space)] select-none"
    >
      {/* Space header */}
      <div className="flex h-11 items-center justify-between gap-2 border-b border-[var(--border-subtle)] px-3">
        <div className="flex min-w-0 items-center gap-1">
          {/* Restores the global rail while this rail is still open. */}
          {globalRailCollapsed && (
            <button
              type="button"
              onClick={toggleGlobalRail}
              title="Expand global sidebar"
              aria-label="Expand global sidebar"
              className="-ml-1.5 hidden md:inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
            >
              <PanelLeftOpen className="h-4 w-4" />
            </button>
          )}
          <div className="truncate text-[0.84375rem] font-semibold text-[var(--text-primary)]">
            {activeSpace.name}
          </div>
        </div>
        <div className="flex shrink-0 items-center">
          <button
            type="button"
            onClick={() =>
              navigateAndCloseMobile({ kind: "settings", spaceId: activeSpace.id })
            }
            title={`${activeSpace.name} settings`}
            aria-label={`${activeSpace.name} settings`}
            className="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
          >
            <Settings className="h-3.5 w-3.5" />
          </button>
          <button
            type="button"
            onClick={toggleSpaceRail}
            title="Collapse space sidebar"
            aria-label="Collapse space sidebar"
            className="hidden md:inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
          >
            <PanelLeftClose className="h-4 w-4" />
          </button>
        </div>
      </div>

      {/* Space elements */}
      <div className="flex-1 overflow-y-auto px-2 py-2.5">
        <nav className="space-y-0.5">
          {/* Maintainer row */}
          <button
            type="button"
            onClick={() =>
              navigateAndCloseMobile({ kind: "maintainer", spaceId: activeSpace.id })
            }
            className={navItemClass(route.kind === "maintainer" && route.spaceId === activeSpace.id)}
            aria-current={route.kind === "maintainer" && route.spaceId === activeSpace.id ? "page" : undefined}
          >
            <span className="flex min-w-0 items-center gap-2">
              <BotAvatar
                bot={spaceMaintainerBot}
                fallbackLabel={activeSpace.name}
                size={18}
              />
              <span className="truncate">
                {spaceMaintainerBot?.name || "Maintainer"}
              </span>
            </span>
            <span className="flex shrink-0 items-center gap-1.5">
              {(spaceMaintainerSummary?.unreadInboxCount ?? 0) > 0 && (
                <span className="rounded-full bg-[var(--accent-soft)] px-1.5 py-0.5 text-[0.65625rem] font-semibold leading-none text-[var(--accent-text)] tabular-nums">
                  {spaceMaintainerSummary?.unreadInboxCount}
                </span>
              )}
              {(spaceMaintainerSummary?.isRunning || spaceMaintainerBot?.isRunning) && (
                <span className="h-2 w-2 rounded-full bg-[var(--status-running)] animate-pulse-dot" />
              )}
            </span>
          </button>

          {/* Issues row */}
          <button
            type="button"
            onClick={() =>
              navigateAndCloseMobile({ kind: "issues", spaceId: activeSpace.id })
            }
            className={navItemClass(route.kind === "issues" && route.spaceId === activeSpace.id)}
            aria-current={route.kind === "issues" && route.spaceId === activeSpace.id ? "page" : undefined}
          >
            <span className="flex min-w-0 items-center gap-2">
              <Kanban className="h-4 w-4 shrink-0 text-[var(--text-muted)]" />
              <span className="truncate">Issues</span>
            </span>
            {openIssueCount > 0 && (
              <span className="rounded-full bg-[var(--bg-kbd)] px-1.5 py-0.5 text-[0.65625rem] font-medium leading-none text-[var(--text-secondary)] tabular-nums">
                {openIssueCount}
              </span>
            )}
          </button>
        </nav>

        {/* Collapsible Sessions section */}
        <div className="mt-4">
          <div className="flex items-center justify-between px-1.5 pb-1">
            <button
              type="button"
              onClick={() => setSessionsExpanded((v) => !v)}
              className="flex items-center gap-1 text-[0.65625rem] font-semibold tracking-wider text-[var(--text-muted)] uppercase hover:text-[var(--text-primary)] cursor-pointer"
            >
              {sessionsExpanded ? (
                <ChevronDown className="h-3 w-3" />
              ) : (
                <ChevronRight className="h-3 w-3" />
              )}
              <span>Sessions</span>
              {visibleSessions.length > 0 && (
                <span className="ml-0.5 font-normal tabular-nums">
                  ({visibleSessions.length})
                </span>
              )}
            </button>

            <button
              type="button"
              onClick={() => void handleNewSession()}
              disabled={creatingSession}
              title="New session"
              aria-label="New session"
              className="inline-flex h-5 w-5 items-center justify-center rounded text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-50 transition-colors cursor-pointer"
            >
              {creatingSession ? (
                <Loader2 className="h-3 w-3 animate-spin" />
              ) : (
                <Plus className="h-3.5 w-3.5" />
              )}
            </button>
          </div>

          {sessionError && (
            <div
              className="mb-2 rounded-lg border px-2.5 py-1.5 text-[0.71875rem]"
              style={{
                backgroundColor: "var(--status-danger-bg)",
                borderColor: "var(--status-danger-border)",
                color: "var(--status-danger-text)",
              }}
            >
              {sessionError}
            </div>
          )}

          {sessionsExpanded && (
            <div className="space-y-0.5">
              {activeSpaceLoading && visibleSessions.length === 0 ? (
                <div className="px-2 py-2 text-[0.75rem] text-[var(--text-muted)]">
                  Loading sessions…
                </div>
              ) : visibleSessions.length === 0 ? (
                <div className="px-2 py-2 text-[0.75rem] text-[var(--text-muted)]">
                  No active sessions yet.
                </div>
              ) : (
                visibleSessions.map((session) => {
                  const isCurrent =
                    route.kind === "session" && route.sessionId === session.id;
                  const isBusy = busySessionId === session.id;
                  return (
                    <div
                      key={session.id}
                      className={`group flex items-center gap-1 rounded-lg pr-1 transition-colors ${
                        isCurrent
                          ? "bg-[var(--bg-active)] text-[var(--text-primary)]"
                          : "text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                      }`}
                    >
                      <button
                        type="button"
                        onClick={() =>
                          navigateAndCloseMobile({
                            kind: "session",
                            spaceId: activeSpace.id,
                            sessionId: session.id,
                          })
                        }
                        className="flex min-w-0 flex-1 items-center gap-2 px-2 py-1.5 text-left text-[0.8125rem] cursor-pointer"
                      >
                        <MessageSquare className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
                        <span className="truncate font-normal">
                          {session.title || "Untitled session"}
                        </span>
                        {session.isRunning && (
                          <span
                            title="Running"
                            className="ml-auto h-1.5 w-1.5 shrink-0 rounded-full bg-[var(--status-running)] animate-pulse-dot"
                          />
                        )}
                      </button>

                      <div className="flex shrink-0 items-center opacity-0 group-hover:opacity-100 focus-within:opacity-100 transition-opacity">
                        <button
                          type="button"
                          disabled={isBusy}
                          onClick={() => void handleArchiveSession(session.id)}
                          title="Archive session"
                          aria-label={`Archive ${session.title || "session"}`}
                          className="rounded p-1 text-[var(--text-muted)] hover:bg-[var(--bg-active)] hover:text-[var(--text-primary)] cursor-pointer"
                        >
                          <Archive className="h-3 w-3" />
                        </button>
                        <button
                          type="button"
                          disabled={isBusy}
                          onClick={() =>
                            setPendingDeleteSession({
                              id: session.id,
                              title: session.title || "Untitled session",
                            })
                          }
                          title="Delete session"
                          aria-label={`Delete ${session.title || "session"}`}
                          className="rounded p-1 text-[var(--text-muted)] hover:bg-[var(--status-danger-bg)] hover:text-[var(--status-danger)] cursor-pointer"
                        >
                          <Trash2 className="h-3 w-3" />
                        </button>
                      </div>
                    </div>
                  );
                })
              )}
            </div>
          )}
        </div>
      </div>
    </aside>
  ) : null;

  // Settings is a full-width view that replaces the rails; Esc / Back restores the previous view.
  if (route.kind === "settings") {
    return (
      <div className="flex h-full w-full flex-col overflow-hidden bg-[var(--bg-canvas)] text-[var(--text-primary)]">
        <ConnectionBanner
          status={sseStatus}
          attempt={sseAttempt}
          onRetry={() => void refreshAll().catch(() => {})}
        />
        <div className="min-h-0 flex-1">
          <LazyView>
            <SettingsView
              spaceId={route.spaceId}
              tab={route.tab}
              secretSpaceId={route.secretSpaceId}
              secretName={route.secretName}
            />
          </LazyView>
        </div>
        <CreateSpaceModal />
        <QuickSwitcher />
        <SetupWizard />
      </div>
    );
  }

  return (
    <div className="flex h-full w-full overflow-hidden bg-[var(--bg-canvas)] text-[var(--text-primary)]">
      {/* Desktop Columns 1 & 2 */}
      {(showDesktopGlobalRail || showDesktopSpaceRail) && (
        <div className="hidden md:flex h-full shrink-0">
          {showDesktopGlobalRail && globalRail}
          {showDesktopSpaceRail && spaceRail}
        </div>
      )}

      {/* Mobile slide-over drawer */}
      {mobileDrawerOpen && (
        <div
          className="fixed inset-0 z-40 flex md:hidden"
          role="dialog"
          aria-modal="true"
          aria-label="Navigation drawer"
        >
          <div
            className="fixed inset-0 bg-black/45 backdrop-blur-[1px]"
            onClick={() => setMobileDrawerOpen(false)}
          />
          <div className="relative z-10 flex h-full max-w-[90vw] overflow-x-auto bg-[var(--bg-rail-global)] shadow-2xl">
            {globalRail}
            {spaceRail}
            <button
              type="button"
              onClick={() => setMobileDrawerOpen(false)}
              aria-label="Close navigation drawer"
              className="absolute right-2 top-2 inline-flex h-7 w-7 items-center justify-center rounded-lg bg-[var(--bg-surface)] text-[var(--text-secondary)] border border-[var(--border-subtle)] cursor-pointer"
            >
              <X className="h-4 w-4" />
            </button>
          </div>
        </div>
      )}

      {/* Column 3: Detail Canvas */}
      <ViewHeaderContext.Provider value={headerSlots}>
        <main className="flex min-w-0 flex-1 flex-col bg-[var(--bg-canvas)]">
          {/* The view's single title bar: nav buttons, breadcrumb, then the view's own title and
              actions, which views portal in through <ViewHeader>. */}
          <header
            data-testid="view-header"
            className="@container relative flex h-11 shrink-0 items-center gap-2 border-b border-[var(--border-subtle)] bg-[var(--bg-surface)] px-2.5 sm:px-3.5"
          >
            <div className="flex min-w-0 flex-1 items-center gap-1.5">
              {/* Mobile drawer button */}
              <button
                type="button"
                onClick={() => setMobileDrawerOpen(true)}
                aria-label="Open navigation"
                className="inline-flex md:hidden h-7 w-7 shrink-0 items-center justify-center rounded-lg text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] cursor-pointer"
              >
                <Menu className="h-4 w-4" />
              </button>

              {/* Desktop restore buttons for whichever rail is hidden. When the space rail is
                  open, the global rail's restore button lives in the space rail header instead. */}
              {globalRailCollapsed && !showDesktopSpaceRail && (
                <button
                  type="button"
                  onClick={toggleGlobalRail}
                  title="Expand global sidebar (⌘B)"
                  aria-label="Expand global sidebar"
                  className="hidden md:inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
                >
                  <PanelLeftOpen className="h-4 w-4" />
                </button>
              )}
              {showSpaceRail && spaceRailCollapsed && (
                <button
                  type="button"
                  onClick={toggleSpaceRail}
                  title={`Expand space sidebar${activeSpace ? ` (${activeSpace.name})` : ""}`}
                  aria-label="Expand space sidebar"
                  className="hidden md:inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
                >
                  <Columns2 className="h-4 w-4" />
                </button>
              )}

              <nav
                aria-label="Breadcrumb"
                className="flex min-w-0 flex-1 items-center gap-1.5 text-[0.84375rem]"
              >
                {headerTitle.parent && (
                  <span className="hidden min-w-0 max-w-[40%] shrink items-center gap-1.5 @xl:flex">
                    <span className="truncate text-[var(--text-muted)]">{headerTitle.parent}</span>
                    <span className="text-[var(--text-muted)]">/</span>
                  </span>
                )}
                {!titleOverridden && <ViewTitle>{headerTitle.primary}</ViewTitle>}
                <div ref={setTitleSlot} className="contents" />
              </nav>
            </div>

            <div ref={setActionsSlot} className="flex shrink-0 items-center" />

            <span
              title={
                sseStatus === "connected"
                  ? "Live updates connected"
                  : sseStatus === "offline"
                    ? "Offline"
                    : "Connecting…"
              }
              className="inline-flex shrink-0 items-center gap-1.5 rounded-full px-1 py-0.5 text-[0.6875rem] text-[var(--text-muted)]"
            >
              <span
                className="h-2 w-2 rounded-full"
                style={{
                  backgroundColor:
                    sseStatus === "connected"
                      ? "var(--status-running)"
                      : sseStatus === "offline"
                        ? "var(--status-danger)"
                        : "var(--status-warning)",
                }}
              />
              {/* Always in the accessibility tree; visible once the bar is 48rem wide. */}
              <span data-testid="live-status" className="sr-only @3xl:not-sr-only">
                {sseStatus === "connected"
                  ? "Live"
                  : sseStatus === "offline"
                    ? "Offline"
                    : "Syncing"}
              </span>
            </span>
          </header>

          <ConnectionBanner
            status={sseStatus}
            attempt={sseAttempt}
            onRetry={() => void refreshAll().catch(() => {})}
          />

          <div className="min-h-0 flex-1 overflow-hidden">
            <FeatureView route={route} />
          </div>
        </main>
      </ViewHeaderContext.Provider>

      <ConfirmDialog
        open={pendingDeleteSession !== null}
        title="Delete session?"
        description={
          <>
            This will permanently delete{" "}
            <strong className="text-[var(--text-primary)]">{pendingDeleteSession?.title}</strong>{" "}
            and its message history. This cannot be undone.
          </>
        }
        confirmLabel="Delete"
        confirmingLabel="Deleting…"
        onConfirm={handleConfirmDeleteSession}
        onCancel={() => setPendingDeleteSession(null)}
      />
      <CreateSpaceModal />
      <QuickSwitcher />
      <SetupWizard />
    </div>
  );
}
