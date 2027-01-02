import { AlertTriangle, Loader2, RefreshCw } from "lucide-react";
import { Component, lazy, Suspense, type ReactNode } from "react";
import type { AppRoute } from "../state";

// Route-level code splitting: each feature view is its own chunk, loaded on first visit.
const ChatView = lazy(() => import("./chat/ChatView").then((m) => ({ default: m.ChatView })));
const CommsView = lazy(() =>
  import("./comms/CommsView").then((m) => ({ default: m.CommsView })),
);
const InboxView = lazy(() =>
  import("./inbox/InboxView").then((m) => ({ default: m.InboxView })),
);
const KanbanBoardView = lazy(() =>
  import("./kanban").then((m) => ({ default: m.KanbanBoardView })),
);
const PageViewer = lazy(() =>
  import("./pages/PageViewer").then((m) => ({ default: m.PageViewer })),
);
export const SettingsView = lazy(() =>
  import("./settings/SettingsView").then((m) => ({ default: m.SettingsView })),
);

function ViewFallback() {
  return (
    <div
      className="flex h-full w-full items-center justify-center text-[var(--text-muted)]"
      role="status"
      aria-label="Loading view"
    >
      <Loader2 className="h-4 w-4 animate-spin" />
    </div>
  );
}

/**
 * Catches a view that failed to load or render (e.g. a route chunk missing after a redeploy,
 * once the one-time auto reload in utils/chunkReload.ts is used up) instead of blanking the app.
 */
class ViewErrorBoundary extends Component<{ children: ReactNode }, { error: Error | null }> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  componentDidCatch(error: Error) {
    console.warn("[horsie] view failed to load", error);
  }

  render() {
    if (!this.state.error) return this.props.children;
    return (
      <div
        role="alert"
        className="flex h-full w-full flex-col items-center justify-center gap-3 px-6 text-center"
      >
        <AlertTriangle className="h-5 w-5 text-[var(--status-danger-text)]" />
        <p className="max-w-sm text-[0.8125rem] text-[var(--text-secondary)]">
          This view couldn't be loaded. Horsie may have been updated; reload to get the latest
          version.
        </p>
        <button
          type="button"
          onClick={() => window.location.reload()}
          className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] px-3 py-1.5 text-[0.78125rem] font-medium text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
        >
          <RefreshCw className="h-3.5 w-3.5" />
          Reload
        </button>
      </div>
    );
  }
}

/**
 * Suspense + error boundary for a lazily loaded feature view. `resetKey` remounts the boundary
 * (clearing an error) when the user navigates to another view.
 */
export function LazyView({ children, resetKey }: { children: ReactNode; resetKey?: string }) {
  return (
    <ViewErrorBoundary key={resetKey}>
      <Suspense fallback={<ViewFallback />}>{children}</Suspense>
    </ViewErrorBoundary>
  );
}

/**
 * Central feature slot registry mapping each `AppRoute` to its feature view.
 * Phases 2–6 swap their real feature components in here while keeping all
 * feature implementation isolated under `web/src/features/<feature>/`.
 */
export function FeatureView({ route }: { route: AppRoute }) {
  return <LazyView resetKey={route.kind}>{routeView(route)}</LazyView>;
}

function routeView(route: AppRoute) {
  switch (route.kind) {
    case "horsie":
      return <ChatView mode="horsie" />;
    case "maintainer":
      return <ChatView mode="maintainer" spaceId={route.spaceId} />;
    case "session":
      return (
        <ChatView
          mode="session"
          spaceId={route.spaceId}
          sessionId={route.sessionId}
        />
      );
    case "issues":
      return <KanbanBoardView spaceId={route.spaceId} issueId={route.issueId} />;
    case "comms":
      return <CommsView />;
    case "inbox":
      return <InboxView />;
    case "page":
      return <PageViewer pageId={route.pageId} spaceId={route.spaceId} />;
    case "settings":
      return (
        <SettingsView
          spaceId={route.spaceId}
          tab={route.tab}
          secretSpaceId={route.secretSpaceId}
          secretName={route.secretName}
        />
      );
  }
}
