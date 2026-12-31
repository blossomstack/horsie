import { Loader2 } from "lucide-react";
import { lazy, Suspense, type ReactNode } from "react";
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

/** Suspense boundary for a lazily loaded feature view. */
export function LazyView({ children }: { children: ReactNode }) {
  return <Suspense fallback={<ViewFallback />}>{children}</Suspense>;
}

/**
 * Central feature slot registry mapping each `AppRoute` to its feature view.
 * Phases 2–6 swap their real feature components in here while keeping all
 * feature implementation isolated under `web/src/features/<feature>/`.
 */
export function FeatureView({ route }: { route: AppRoute }) {
  return <LazyView>{routeView(route)}</LazyView>;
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
      return <SettingsView spaceId={route.spaceId} tab={route.tab} />;
  }
}
