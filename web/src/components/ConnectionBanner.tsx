import { RefreshCw, WifiOff } from "lucide-react";
import type { SseConnectionState } from "../api";

interface ConnectionBannerProps {
  status: SseConnectionState;
  attempt: number;
  onRetry?: () => void;
}

export function ConnectionBanner({ status, attempt, onRetry }: ConnectionBannerProps) {
  if (status !== "reconnecting" && status !== "offline") {
    return null;
  }

  const isOffline = status === "offline";

  return (
    <div
      role="status"
      aria-live="polite"
      className="flex items-center justify-between gap-3 border-b px-4 py-1.5 text-[0.75rem]"
      style={{
        backgroundColor: isOffline ? "var(--status-danger-bg)" : "var(--status-warning-bg)",
        borderColor: isOffline ? "var(--status-danger-border)" : "var(--status-warning-border)",
        color: isOffline ? "var(--status-danger-text)" : "var(--status-warning-text)",
      }}
    >
      <div className="flex items-center gap-2 min-w-0">
        {isOffline ? (
          <WifiOff className="h-3.5 w-3.5 shrink-0" />
        ) : (
          <RefreshCw className="h-3.5 w-3.5 shrink-0 animate-spin" />
        )}
        <span className="truncate font-medium">
          {isOffline
            ? "You are offline. Changes will sync when your connection returns."
            : `Reconnecting to Horsie server${attempt > 1 ? ` (attempt ${attempt})` : ""}…`}
        </span>
      </div>
      {onRetry && (
        <button
          type="button"
          onClick={onRetry}
          className="shrink-0 rounded px-2 py-0.5 text-[0.71875rem] font-medium underline-offset-2 hover:underline cursor-pointer"
        >
          Retry now
        </button>
      )}
    </div>
  );
}
