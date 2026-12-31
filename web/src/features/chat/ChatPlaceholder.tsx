import { Bot, MessageSquare, Sparkles } from "lucide-react";
import { BotAvatar } from "../../components/BotAvatar";
import { useAppStore } from "../../state";

interface ChatPlaceholderProps {
  mode: "horsie" | "maintainer" | "session";
  spaceId?: string;
  sessionId?: string;
}

export function ChatPlaceholder({ mode, spaceId, sessionId }: ChatPlaceholderProps) {
  const { spaces, botsBySpace, activeSpaceView, rootSpace } = useAppStore();

  const space = spaceId ? spaces.find((s) => s.id === spaceId) : rootSpace;
  const bot = space ? botsBySpace[space.id] : undefined;
  const session =
    mode === "session" && sessionId
      ? activeSpaceView?.sessions.find((s) => s.id === sessionId)
      : undefined;

  const title =
    mode === "horsie"
      ? bot?.name || "Horsie"
      : mode === "maintainer"
        ? bot?.name || (space ? `${space.name} Maintainer` : "Space Maintainer")
        : session?.title || "Coding Session";

  const subtitle =
    mode === "horsie"
      ? "Root coordinator for all your spaces, schedules, and cross-space workflows."
      : mode === "maintainer"
        ? `Maintainer bot for ${space?.name ?? "this space"} — monitors sessions, issues, and inbox digests.`
        : `Session ${sessionId ?? ""} in ${space?.name ?? "space"}.`;

  return (
    <div className="flex h-full flex-col items-center justify-center px-6 text-center">
      <div className="max-w-md">
        <div className="mx-auto flex h-12 w-12 items-center justify-center rounded-2xl border border-[var(--border-subtle)] bg-[var(--bg-surface)]">
          {mode === "session" ? (
            <MessageSquare className="h-5 w-5 text-[var(--accent)]" />
          ) : bot ? (
            <BotAvatar bot={bot} size={36} />
          ) : mode === "horsie" ? (
            <Sparkles className="h-5 w-5 text-[var(--accent)]" />
          ) : (
            <Bot className="h-5 w-5 text-[var(--accent)]" />
          )}
        </div>
        <h2 className="mt-4 text-[1.0625rem] font-semibold tracking-tight text-[var(--text-primary)]">
          {title}
        </h2>
        <p className="mt-1.5 text-[0.8125rem] leading-relaxed text-[var(--text-secondary)]">
          {subtitle}
        </p>
        <div className="mt-5 inline-flex items-center gap-2 rounded-full border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3 py-1 text-[0.71875rem] text-[var(--text-muted)]">
          <span className="h-1.5 w-1.5 rounded-full bg-[var(--accent)]" />
          Chat timeline, streaming composer &amp; tool cards arrive in Phase 2
        </div>
      </div>
    </div>
  );
}
