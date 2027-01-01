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
import {
  apiClient,
  eventStream,
  type Bot,
  type HorsieApiClient,
  type HorsieEventStream,
  type Session,
  type Space,
  type SpaceViewResponse,
  type SseConnectionState,
  type SseListener,
} from "../api";
import { getRouteSpaceId, useRouter } from "./router";

export type AuthPhase = "checking" | "unauthenticated" | "authenticated";

export const GLOBAL_RAIL_STORAGE_KEY = "horsie_global_rail_collapsed";
export const SPACE_RAIL_STORAGE_KEY = "horsie_space_rail_collapsed";
/** Pre-#HorsieDev/242 single flag that collapsed both rails together. */
export const LEGACY_SIDEBAR_STORAGE_KEY = "horsie_sidebar_collapsed";

export interface RailCollapseState {
  global: boolean;
  space: boolean;
}

function readRailCollapse(): RailCollapseState {
  try {
    const storage = window.localStorage;
    const globalRaw = storage.getItem(GLOBAL_RAIL_STORAGE_KEY);
    const spaceRaw = storage.getItem(SPACE_RAIL_STORAGE_KEY);
    if (globalRaw !== null || spaceRaw !== null) {
      return { global: globalRaw === "true", space: spaceRaw === "true" };
    }
    // Migrate the legacy flag: it hid both rails, so keep both hidden.
    const legacy = storage.getItem(LEGACY_SIDEBAR_STORAGE_KEY) === "true";
    return { global: legacy, space: legacy };
  } catch {
    return { global: false, space: false };
  }
}

function writeRailCollapse(state: RailCollapseState) {
  try {
    const storage = window.localStorage;
    storage.setItem(GLOBAL_RAIL_STORAGE_KEY, String(state.global));
    storage.setItem(SPACE_RAIL_STORAGE_KEY, String(state.space));
    storage.removeItem(LEGACY_SIDEBAR_STORAGE_KEY);
  } catch {
    // Ignore storage errors
  }
}

/**
 * `⌘B` on a space route collapses the rails one at a time:
 * both open → global collapsed → both collapsed → both open.
 * On HQ routes (no space rail) it just toggles the global rail.
 */
export function nextRailCollapse(
  state: RailCollapseState,
  hasSpaceRail: boolean,
): RailCollapseState {
  if (!hasSpaceRail) return { ...state, global: !state.global };
  if (state.global && state.space) return { global: false, space: false };
  if (!state.global) return { ...state, global: true };
  return { ...state, space: true };
}

export interface AppStoreValue {
  api: HorsieApiClient;
  authPhase: AuthPhase;
  authRequired: boolean;
  spaces: Space[];
  rootSpace: Space | undefined;
  userSpaces: Space[];
  botsBySpace: Record<string, Bot>;
  runningSessionCountBySpace: Record<string, number>;
  activeSpaceView: SpaceViewResponse | null;
  activeSpaceLoading: boolean;
  userInboxOpenCount: number;
  userInboxUrgentCount: number;
  sseStatus: SseConnectionState;
  sseAttempt: number;
  globalRailCollapsed: boolean;
  spaceRailCollapsed: boolean;
  mobileDrawerOpen: boolean;
  quickSwitcherOpen: boolean;
  setupWizardOpen: boolean;
  createSpaceOpen: boolean;
  signIn: (token: string) => Promise<void>;
  signOut: () => Promise<void>;
  refreshAll: () => Promise<void>;
  refreshSpaceView: (spaceId: string) => Promise<void>;
  createSpace: (name: string, tags?: string[]) => Promise<Space>;
  createSession: (spaceId: string, title?: string) => Promise<Session>;
  archiveSession: (sessionId: string) => Promise<void>;
  deleteSession: (sessionId: string) => Promise<void>;
  toggleGlobalRail: () => void;
  toggleSpaceRail: () => void;
  /** `⌘B`: see {@link nextRailCollapse}. */
  stepSidebarCollapse: (hasSpaceRail: boolean) => void;
  setMobileDrawerOpen: (open: boolean) => void;
  setQuickSwitcherOpen: (open: boolean) => void;
  setSetupWizardOpen: (open: boolean) => void;
  setCreateSpaceOpen: (open: boolean) => void;
  subscribeToEvents: (listener: SseListener) => () => void;
}

const AppStoreContext = createContext<AppStoreValue | null>(null);

export function AppStoreProvider({
  children,
  client = apiClient,
  stream = eventStream,
}: {
  children: ReactNode;
  client?: HorsieApiClient;
  stream?: HorsieEventStream;
}) {
  const { route, navigate } = useRouter();
  const routeSpaceId = getRouteSpaceId(route);

  const [authPhase, setAuthPhase] = useState<AuthPhase>("checking");
  const [authRequired, setAuthRequired] = useState<boolean>(true);
  const [spaces, setSpaces] = useState<Space[]>([]);
  const [botsBySpace, setBotsBySpace] = useState<Record<string, Bot>>({});
  const [runningSessionCountBySpace, setRunningSessionCountBySpace] = useState<
    Record<string, number>
  >({});
  const [activeSpaceView, setActiveSpaceView] = useState<SpaceViewResponse | null>(null);
  const [activeSpaceLoading, setActiveSpaceLoading] = useState<boolean>(false);
  const [userInboxOpenCount, setUserInboxOpenCount] = useState<number>(0);
  const [userInboxUrgentCount, setUserInboxUrgentCount] = useState<number>(0);
  const [sseStatus, setSseStatus] = useState<SseConnectionState>("idle");
  const [sseAttempt, setSseAttempt] = useState<number>(0);
  const [railCollapse, setRailCollapse] = useState<RailCollapseState>(readRailCollapse);
  const globalRailCollapsed = railCollapse.global;
  const spaceRailCollapsed = railCollapse.space;
  const [mobileDrawerOpen, setMobileDrawerOpen] = useState<boolean>(false);
  const [quickSwitcherOpen, setQuickSwitcherOpen] = useState<boolean>(false);
  const [setupWizardOpen, setSetupWizardOpen] = useState<boolean>(false);
  const [createSpaceOpen, setCreateSpaceOpen] = useState<boolean>(false);

  const routeSpaceIdRef = useRef<string | undefined>(routeSpaceId);
  routeSpaceIdRef.current = routeSpaceId;

  // Persist on every change; the first run also migrates away the legacy key.
  useEffect(() => {
    writeRailCollapse(railCollapse);
  }, [railCollapse]);

  const toggleGlobalRail = useCallback(() => {
    setRailCollapse((prev) => ({ ...prev, global: !prev.global }));
  }, []);

  const toggleSpaceRail = useCallback(() => {
    setRailCollapse((prev) => ({ ...prev, space: !prev.space }));
  }, []);

  const stepSidebarCollapse = useCallback((hasSpaceRail: boolean) => {
    setRailCollapse((prev) => nextRailCollapse(prev, hasSpaceRail));
  }, []);

  const refreshGlobalMetadata = useCallback(async () => {
    const [spacesRes, botsRes, sessionsRes, inboxRes] = await Promise.all([
      client.listSpaces(),
      client.listBots(),
      client.listSessions(),
      client.listUserInbox({ status: "open", limit: 200 }),
    ]);

    setSpaces(spacesRes.spaces);

    const nextBots: Record<string, Bot> = {};
    for (const bot of botsRes.bots) {
      if (!nextBots[bot.spaceId]) {
        nextBots[bot.spaceId] = bot;
      }
    }
    setBotsBySpace(nextBots);

    const runningCounts: Record<string, number> = {};
    for (const s of sessionsRes.sessions) {
      if (s.isRunning && !s.archivedAt) {
        runningCounts[s.spaceId] = (runningCounts[s.spaceId] ?? 0) + 1;
      }
    }
    for (const bot of botsRes.bots) {
      if (bot.isRunning) {
        runningCounts[bot.spaceId] = Math.max(runningCounts[bot.spaceId] ?? 0, 1);
      }
    }
    setRunningSessionCountBySpace(runningCounts);

    setUserInboxOpenCount(inboxRes.openCount);
    const urgentCount = inboxRes.items.filter(
      (i) => i.status === "Open" && (i.urgency === "Urgent" || i.urgency === "High"),
    ).length;
    setUserInboxUrgentCount(urgentCount);
  }, [client]);

  const refreshSpaceView = useCallback(
    async (spaceId: string) => {
      setActiveSpaceLoading(true);
      try {
        const view = await client.getSpaceView(spaceId);
        if (routeSpaceIdRef.current === spaceId) {
          setActiveSpaceView(view);
          setSpaces(view.spaces);
        }
      } finally {
        if (routeSpaceIdRef.current === spaceId) {
          setActiveSpaceLoading(false);
        }
      }
    },
    [client],
  );

  const refreshAll = useCallback(async () => {
    await refreshGlobalMetadata();
    if (routeSpaceIdRef.current) {
      await refreshSpaceView(routeSpaceIdRef.current);
    }
  }, [refreshGlobalMetadata, refreshSpaceView]);

  // Register 401 handler so any expired session transitions cleanly to Sign-In.
  useEffect(() => {
    client.setUnauthorizedHandler(() => {
      stream.stop();
      setAuthRequired(true);
      setAuthPhase("unauthenticated");
    });
    return () => client.setUnauthorizedHandler(undefined);
  }, [client, stream]);

  // Initial auth probe on mount.
  useEffect(() => {
    let cancelled = false;
    client
      .getAuthStatus()
      .then((status) => {
        if (cancelled) return;
        setAuthRequired(status.authRequired);
        setAuthPhase(status.authenticated ? "authenticated" : "unauthenticated");
      })
      .catch(() => {
        if (cancelled) return;
        setAuthRequired(true);
        setAuthPhase("unauthenticated");
      });
    return () => {
      cancelled = true;
    };
  }, [client]);

  // Hydrate data & start live SSE stream once authenticated.
  useEffect(() => {
    if (authPhase !== "authenticated") {
      stream.stop();
      return;
    }

    void refreshGlobalMetadata().catch(() => {
      // 401 is handled by unauthorized callback; transient errors recover on SSE resync.
    });

    const unsubscribe = stream.subscribe((msg) => {
      if (msg.kind === "status") {
        setSseStatus(msg.status);
        setSseAttempt(msg.attempt);
        return;
      }

      if (msg.kind === "resync") {
        void refreshAll().catch(() => {});
        return;
      }

      const ev = msg.event;
      switch (ev.type) {
        case "SpacesUpdated":
        case "BotsUpdated":
          void refreshGlobalMetadata().catch(() => {});
          if (routeSpaceIdRef.current) {
            void refreshSpaceView(routeSpaceIdRef.current).catch(() => {});
          }
          break;
        case "BotUpdated": {
          const payload = ev.value as { bot: Bot; unreadInboxCount: number; isRunning: boolean };
          setBotsBySpace((prev) => ({
            ...prev,
            [payload.bot.spaceId]: { ...payload.bot, isRunning: payload.isRunning },
          }));
          if (routeSpaceIdRef.current === payload.bot.spaceId) {
            void refreshSpaceView(payload.bot.spaceId).catch(() => {});
          }
          break;
        }
        case "SessionsUpdated":
        case "SessionUpdated":
        case "SessionDeleted":
        case "TurnStart":
        case "TurnEnd":
        case "Interrupted":
          void refreshGlobalMetadata().catch(() => {});
          if (routeSpaceIdRef.current) {
            void refreshSpaceView(routeSpaceIdRef.current).catch(() => {});
          }
          break;
        case "IssuesUpdated":
        case "IssueUpdated":
        case "IssueDeleted":
          if (routeSpaceIdRef.current) {
            void refreshSpaceView(routeSpaceIdRef.current).catch(() => {});
          }
          break;
        case "UserInboxUpdated": {
          const payload = ev.value as { openCount: number };
          setUserInboxOpenCount(payload.openCount);
          void client
            .listUserInbox({ status: "open", limit: 200 })
            .then((res) => {
              setUserInboxOpenCount(res.openCount);
              setUserInboxUrgentCount(
                res.items.filter(
                  (i) => i.status === "Open" && (i.urgency === "Urgent" || i.urgency === "High"),
                ).length,
              );
            })
            .catch(() => {});
          break;
        }
      }
    });

    stream.start();
    return () => {
      unsubscribe();
      stream.stop();
    };
  }, [authPhase, client, stream, refreshAll, refreshGlobalMetadata, refreshSpaceView]);

  // Load active space view whenever the selected space changes.
  useEffect(() => {
    if (authPhase !== "authenticated") return;
    if (!routeSpaceId) {
      setActiveSpaceView(null);
      return;
    }
    void refreshSpaceView(routeSpaceId).catch(() => {});
  }, [authPhase, routeSpaceId, refreshSpaceView]);

  const signIn = useCallback(
    async (token: string) => {
      await client.login(token);
      setAuthPhase("authenticated");
    },
    [client],
  );

  const signOut = useCallback(async () => {
    stream.stop();
    try {
      await client.logout();
    } catch {
      // Clear local state regardless
    }
    setSpaces([]);
    setBotsBySpace({});
    setActiveSpaceView(null);
    setUserInboxOpenCount(0);
    setUserInboxUrgentCount(0);
    setAuthPhase("unauthenticated");
  }, [client, stream]);

  const createSpace = useCallback(
    async (name: string, tags?: string[]) => {
      const created = await client.createSpace({ name, tags });
      await refreshGlobalMetadata();
      navigate({ kind: "maintainer", spaceId: created.id });
      return created;
    },
    [client, navigate, refreshGlobalMetadata],
  );

  const createSession = useCallback(
    async (spaceId: string, title?: string) => {
      const created = await client.createSession({ spaceId, title });
      await refreshSpaceView(spaceId);
      navigate({ kind: "session", spaceId, sessionId: created.id });
      return created;
    },
    [client, navigate, refreshSpaceView],
  );

  const archiveSession = useCallback(
    async (sessionId: string) => {
      await client.archiveSession(sessionId);
      if (routeSpaceIdRef.current) {
        await refreshSpaceView(routeSpaceIdRef.current);
      }
      if (route.kind === "session" && route.sessionId === sessionId) {
        navigate({ kind: "maintainer", spaceId: route.spaceId });
      }
    },
    [client, navigate, refreshSpaceView, route],
  );

  const deleteSession = useCallback(
    async (sessionId: string) => {
      await client.deleteSession(sessionId);
      if (routeSpaceIdRef.current) {
        await refreshSpaceView(routeSpaceIdRef.current);
      }
      if (route.kind === "session" && route.sessionId === sessionId) {
        navigate({ kind: "maintainer", spaceId: route.spaceId });
      }
    },
    [client, navigate, refreshSpaceView, route],
  );

  const subscribeToEvents = useCallback(
    (listener: SseListener) => stream.subscribe(listener),
    [stream],
  );

  const rootSpace = useMemo(() => spaces.find((s) => s.isRoot), [spaces]);
  const userSpaces = useMemo(() => spaces.filter((s) => !s.isRoot), [spaces]);

  const value = useMemo<AppStoreValue>(
    () => ({
      api: client,
      authPhase,
      authRequired,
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
      quickSwitcherOpen,
      setupWizardOpen,
      createSpaceOpen,
      signIn,
      signOut,
      refreshAll,
      refreshSpaceView,
      createSpace,
      createSession,
      archiveSession,
      deleteSession,
      toggleGlobalRail,
      toggleSpaceRail,
      stepSidebarCollapse,
      setMobileDrawerOpen,
      setQuickSwitcherOpen,
      setSetupWizardOpen,
      setCreateSpaceOpen,
      subscribeToEvents,
    }),
    [
      client,
      authPhase,
      authRequired,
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
      quickSwitcherOpen,
      setupWizardOpen,
      createSpaceOpen,
      signIn,
      signOut,
      refreshAll,
      refreshSpaceView,
      createSpace,
      createSession,
      archiveSession,
      deleteSession,
      toggleGlobalRail,
      toggleSpaceRail,
      stepSidebarCollapse,
      setMobileDrawerOpen,
      setQuickSwitcherOpen,
      setSetupWizardOpen,
      setCreateSpaceOpen,
      subscribeToEvents,
    ],
  );

  return <AppStoreContext.Provider value={value}>{children}</AppStoreContext.Provider>;
}

export function useAppStore(): AppStoreValue {
  const ctx = useContext(AppStoreContext);
  if (!ctx) {
    throw new Error("useAppStore must be used inside AppStoreProvider");
  }
  return ctx;
}
