import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";

export const SETTINGS_TABS = [
  "general",
  "spaces",
  "bots",
  "providers",
  "external-agents",
  "advanced",
  "stats",
  "secrets",
] as const;

export type SettingsTabId = (typeof SETTINGS_TABS)[number];

export function isSettingsTab(value: string | undefined): value is SettingsTabId {
  return Boolean(value) && (SETTINGS_TABS as readonly string[]).includes(value as string);
}

export type AppRoute =
  | { kind: "horsie" }
  | { kind: "inbox" }
  | { kind: "comms" }
  | {
      kind: "settings";
      spaceId?: string;
      tab?: SettingsTabId;
      /** Secrets tab deep link (`/settings/secrets?space=<id>&name=<name>`). */
      secretSpaceId?: string;
      secretName?: string;
    }
  | { kind: "maintainer"; spaceId: string }
  | { kind: "session"; spaceId: string; sessionId: string }
  | { kind: "issues"; spaceId: string; issueId?: string }
  | { kind: "page"; pageId: string; spaceId?: string };

/** Adds the Secrets deep-link query (`?space=&name=`) to a settings route. */
function withSecretQuery(
  route: Extract<AppRoute, { kind: "settings" }>,
  search: string,
): AppRoute {
  if (route.tab !== "secrets" || !search) return route;
  const params = new URLSearchParams(search);
  const space = params.get("space")?.trim();
  const name = params.get("name")?.trim();
  return {
    ...route,
    ...(space ? { secretSpaceId: space } : {}),
    ...(name ? { secretName: name } : {}),
  };
}

export function parseRoute(rawPath: string, rawSearch = ""): AppRoute {
  const queryIdx = rawPath.indexOf("?");
  const pathname = queryIdx >= 0 ? rawPath.slice(0, queryIdx) : rawPath;
  const search = rawSearch || (queryIdx >= 0 ? rawPath.slice(queryIdx) : "");
  const clean = pathname.replace(/\/+$/, "") || "/";
  const parts = clean.split("/").filter(Boolean).map(safeDecode);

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
    return isSettingsTab(parts[1])
      ? withSecretQuery({ kind: "settings", tab: parts[1] }, search)
      : { kind: "settings" };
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
      return isSettingsTab(parts[3])
        ? withSecretQuery({ kind: "settings", spaceId, tab: parts[3] }, search)
        : { kind: "settings", spaceId };
    }
    return { kind: "maintainer", spaceId };
  }

  return { kind: "horsie" };
}

/** `decodeURIComponent` that returns the input instead of throwing on malformed escapes. */
function safeDecode(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

/** True for `horsie://settings/secrets…` (and legacy `ti://`, any case): the Secrets deep link. */
export function isSecretsSettingsLink(link: string): boolean {
  return /^(?:horsie|ti):\/\/settings\/secrets(?:[/?#]|$)/i.test(link.trim());
}

/**
 * Resolves the part after `horsie://settings/` (e.g. `secrets?space=sp-1&name=github.token`) to a
 * settings route. Navigation only. Returns `null` (an inert link) unless it names a known settings
 * tab. A Secrets link without `space=` uses `fallbackSpaceId` (e.g. the inbox item's space).
 */
export function parseSettingsDeepLink(rest: string, fallbackSpaceId?: string): AppRoute | null {
  const link = rest.split("#")[0].replace(/^\/+/, "");
  const queryIdx = link.indexOf("?");
  // Tab names are case-insensitive in links (like the scheme); query values are kept as-is.
  const path = (queryIdx >= 0 ? link.slice(0, queryIdx) : link).toLowerCase();
  const query = queryIdx >= 0 ? link.slice(queryIdx) : "";
  const route = parseRoute(`/settings/${path}`, query);
  if (route.kind !== "settings" || !route.tab) return null;
  if (route.tab === "secrets" && !route.secretSpaceId && fallbackSpaceId) {
    return { ...route, secretSpaceId: fallbackSpaceId };
  }
  return route;
}

export function formatRoute(route: AppRoute): string {
  switch (route.kind) {
    case "horsie":
      return "/hq";
    case "inbox":
      return "/inbox";
    case "comms":
      return "/comms";
    case "settings": {
      const base = route.spaceId
        ? `/spaces/${encodeURIComponent(route.spaceId)}/settings`
        : "/settings";
      if (!route.tab) return base;
      const path = `${base}/${route.tab}`;
      if (route.tab !== "secrets") return path;
      const qs = new URLSearchParams();
      if (route.secretSpaceId) qs.set("space", route.secretSpaceId);
      if (route.secretName) qs.set("name", route.secretName);
      const query = qs.toString();
      return query ? `${path}?${query}` : path;
    }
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
  // Leaves Settings and restores the last non-settings view (defaults to HQ).
  exitSettings: () => void;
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
    initialRoute ??
    (typeof window !== "undefined"
      ? parseRoute(window.location.pathname, window.location.search)
      : parseRoute("/")),
  );

  // Last non-settings view, so `Esc` / `Back` from Settings restores it.
  const lastNonSettingsRoute = useRef<AppRoute | null>(route.kind === "settings" ? null : route);
  useEffect(() => {
    if (route.kind !== "settings") lastNonSettingsRoute.current = route;
  }, [route]);

  useEffect(() => {
    const onPopState = () => {
      setRoute(parseRoute(window.location.pathname, window.location.search));
    };
    window.addEventListener("popstate", onPopState);
    return () => window.removeEventListener("popstate", onPopState);
  }, []);

  const navigate = useCallback((next: AppRoute, options?: { replace?: boolean }) => {
    setRoute(next);
    if (typeof window !== "undefined") {
      const targetUrl = formatRoute(next);
      if (`${window.location.pathname}${window.location.search}` !== targetUrl) {
        if (options?.replace) {
          window.history.replaceState(null, "", targetUrl);
        } else {
          window.history.pushState(null, "", targetUrl);
        }
      }
    }
  }, []);

  const exitSettings = useCallback(() => {
    navigate(lastNonSettingsRoute.current ?? { kind: "horsie" });
  }, [navigate]);

  const value = useMemo(
    () => ({ route, navigate, exitSettings }),
    [route, navigate, exitSettings],
  );

  return <RouterContext.Provider value={value}>{children}</RouterContext.Provider>;
}

export function useRouter(): RouterContextValue {
  const ctx = useContext(RouterContext);
  if (!ctx) {
    throw new Error("useRouter must be used inside RouterProvider");
  }
  return ctx;
}
