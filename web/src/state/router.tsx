import { createContext, useCallback, useContext, useEffect, useMemo, useState, type ReactNode } from "react";

export type AppRoute =
  | { kind: "horsie" }
  | { kind: "inbox" }
  | { kind: "comms" }
  | { kind: "settings"; spaceId?: string }
  | { kind: "maintainer"; spaceId: string }
  | { kind: "session"; spaceId: string; sessionId: string }
  | { kind: "issues"; spaceId: string; issueId?: string }
  | { kind: "page"; pageId: string; spaceId?: string };

export function parseRoute(pathname: string): AppRoute {
  const clean = pathname.replace(/\/+$/, "") || "/";
  const parts = clean.split("/").filter(Boolean).map(decodeURIComponent);

  if (parts.length === 0 || parts[0] === "hq") {
    return { kind: "horsie" };
  }
  if (parts[0] === "inbox") {
    return { kind: "inbox" };
  }
  if (parts[0] === "comms") {
    return { kind: "comms" };
  }
  if (parts[0] === "settings") {
    return { kind: "settings" };
  }
  if (parts[0] === "pages" && parts[1]) {
    return { kind: "page", pageId: parts[1] };
  }
  if (parts[0] === "spaces" && parts[1]) {
    const spaceId = parts[1];
    const sub = parts[2];
    if (!sub || sub === "maintainer") {
      return { kind: "maintainer", spaceId };
    }
    if (sub === "sessions" && parts[3]) {
      return { kind: "session", spaceId, sessionId: parts[3] };
    }
    if (sub === "issues") {
      return { kind: "issues", spaceId, issueId: parts[3] };
    }
    if (sub === "pages" && parts[3]) {
      return { kind: "page", spaceId, pageId: parts[3] };
    }
    if (sub === "settings") {
      return { kind: "settings", spaceId };
    }
    return { kind: "maintainer", spaceId };
  }

  return { kind: "horsie" };
}

export function formatRoute(route: AppRoute): string {
  switch (route.kind) {
    case "horsie":
      return "/hq";
    case "inbox":
      return "/inbox";
    case "comms":
      return "/comms";
    case "settings":
      return route.spaceId ? `/spaces/${encodeURIComponent(route.spaceId)}/settings` : "/settings";
    case "maintainer":
      return `/spaces/${encodeURIComponent(route.spaceId)}/maintainer`;
    case "session":
      return `/spaces/${encodeURIComponent(route.spaceId)}/sessions/${encodeURIComponent(route.sessionId)}`;
    case "issues":
      return route.issueId
        ? `/spaces/${encodeURIComponent(route.spaceId)}/issues/${encodeURIComponent(route.issueId)}`
        : `/spaces/${encodeURIComponent(route.spaceId)}/issues`;
    case "page":
      return route.spaceId
        ? `/spaces/${encodeURIComponent(route.spaceId)}/pages/${encodeURIComponent(route.pageId)}`
        : `/pages/${encodeURIComponent(route.pageId)}`;
  }
}

export function getRouteSpaceId(route: AppRoute): string | undefined {
  switch (route.kind) {
    case "maintainer":
    case "session":
    case "issues":
      return route.spaceId;
    case "page":
    case "settings":
      return route.spaceId;
    default:
      return undefined;
  }
}

/**
 * Column 2 (Space Elements) is shown on space-scoped views (maintainer, session, issues, space page).
 */
export function isSpaceRailRoute(route: AppRoute): boolean {
  return (
    route.kind === "maintainer" ||
    route.kind === "session" ||
    route.kind === "issues" ||
    (route.kind === "page" && Boolean(route.spaceId))
  );
}

interface RouterContextValue {
  route: AppRoute;
  navigate: (next: AppRoute, options?: { replace?: boolean }) => void;
}

const RouterContext = createContext<RouterContextValue | null>(null);

export function RouterProvider({
  children,
  initialRoute,
}: {
  children: ReactNode;
  initialRoute?: AppRoute;
}) {
  const [route, setRoute] = useState<AppRoute>(() =>
    initialRoute ?? parseRoute(typeof window !== "undefined" ? window.location.pathname : "/"),
  );

  useEffect(() => {
    const onPopState = () => {
      setRoute(parseRoute(window.location.pathname));
    };
    window.addEventListener("popstate", onPopState);
    return () => window.removeEventListener("popstate", onPopState);
  }, []);

  const navigate = useCallback((next: AppRoute, options?: { replace?: boolean }) => {
    setRoute(next);
    if (typeof window !== "undefined") {
      const targetUrl = formatRoute(next);
      if (window.location.pathname !== targetUrl) {
        if (options?.replace) {
          window.history.replaceState(null, "", targetUrl);
        } else {
          window.history.pushState(null, "", targetUrl);
        }
      }
    }
  }, []);

  const value = useMemo(() => ({ route, navigate }), [route, navigate]);

  return <RouterContext.Provider value={value}>{children}</RouterContext.Provider>;
}

export function useRouter(): RouterContextValue {
  const ctx = useContext(RouterContext);
  if (!ctx) {
    throw new Error("useRouter must be used inside RouterProvider");
  }
  return ctx;
}
