import { Loader2 } from "lucide-react";
import { AppShell, AuthGate, HorsieLogo } from "./components";
import { AppStoreProvider, RouterProvider, ThemeProvider, useAppStore } from "./state";

function RootView() {
  const { authPhase } = useAppStore();

  if (authPhase === "checking") {
    return (
      <div className="flex h-full w-full flex-col items-center justify-center gap-3 bg-[var(--bg-canvas)] text-[var(--text-muted)]">
        <HorsieLogo size={36} />
        <div className="flex items-center gap-2 text-[0.8125rem]">
          <Loader2 className="h-3.5 w-3.5 animate-spin" />
          <span>Connecting to Horsie…</span>
        </div>
      </div>
    );
  }

  if (authPhase === "unauthenticated") {
    return <AuthGate />;
  }

  return <AppShell />;
}

export function App() {
  return (
    <ThemeProvider>
      <RouterProvider>
        <AppStoreProvider>
          <RootView />
        </AppStoreProvider>
      </RouterProvider>
    </ThemeProvider>
  );
}

export default App;
