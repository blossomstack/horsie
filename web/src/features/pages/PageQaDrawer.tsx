import { useCallback, useEffect, useRef, useState } from "react";
import {
  AlertCircle,
  ArrowUpRight,
  Loader2,
  MessageSquare,
  Send,
  Sparkles,
  X,
} from "lucide-react";
import type { HorsieApiClient, Message, Space, SseListener } from "../../api";
import { getPageQaSessionView, sendPageQaMessage } from "../../api/pages";
import type { AppRoute } from "../../state";
import { PageMarkdown } from "./PageMarkdown";
import { extractMessageText, formatQaContextPrompt } from "./pageUtils";

interface PageQaDrawerProps {
  sessionId: string;
  spaceId: string;
  pageTitle: string;
  contextChip: string | null;
  onClearContextChip: () => void;
  onClose: () => void;
  spaces: Space[];
  api: HorsieApiClient;
  subscribeToEvents: (listener: SseListener) => () => void;
  onNavigate: (route: AppRoute) => void;
}

export function PageQaDrawer({
  sessionId,
  spaceId,
  pageTitle,
  contextChip,
  onClearContextChip,
  onClose,
  spaces,
  api,
  subscribeToEvents,
  onNavigate,
}: PageQaDrawerProps) {
  const [messages, setMessages] = useState<Message[]>([]);
  const [streamingText, setStreamingText] = useState("");
  const [isRunning, setIsRunning] = useState(false);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [draft, setDraft] = useState("");
  const [sending, setSending] = useState(false);
  const [sendError, setSendError] = useState<string | null>(null);

  const scrollRef = useRef<HTMLDivElement | null>(null);
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);

  const scrollToBottom = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
  }, []);

  const loadSession = useCallback(async () => {
    if (!sessionId) {
      setLoading(false);
      return;
    }
    setLoading(true);
    setLoadError(null);
    try {
      const view = await getPageQaSessionView(sessionId, api);
      setMessages(view.messages);
      setIsRunning(view.session.isRunning);
      setStreamingText("");
    } catch (err) {
      setLoadError(err instanceof Error ? err.message : "Failed to load conversation");
    } finally {
      setLoading(false);
    }
  }, [api, sessionId]);

  useEffect(() => {
    void loadSession();
  }, [loadSession]);

  // Focus composer when a context chip is attached
  useEffect(() => {
    if (contextChip) {
      textareaRef.current?.focus();
    }
  }, [contextChip]);

  // Subscribe to SSE updates for the owning session
  useEffect(() => {
    if (!sessionId) return;
    return subscribeToEvents((msg) => {
      if (msg.kind !== "event") return;
      const event = msg.event;
      switch (event.type) {
        case "TurnStart": {
          const val = event.value as { sessionId?: string };
          if (val.sessionId === sessionId) {
            setIsRunning(true);
            setStreamingText("");
            setSendError(null);
          }
          break;
        }
        case "TextDelta": {
          const val = event.value as { sessionId?: string; delta?: string };
          if (val.sessionId === sessionId && typeof val.delta === "string") {
            setIsRunning(true);
            setStreamingText((prev) => prev + val.delta);
          }
          break;
        }
        case "MessageAdded": {
          const val = event.value as { sessionId?: string; message?: Message };
          if (val.sessionId === sessionId && val.message) {
            const added = val.message;
            setMessages((prev) => {
              if (prev.some((m) => m.id === added.id)) return prev;
              // Replace matching optimistic message if present
              const withoutOptimistic = prev.filter(
                (m) =>
                  !(
                    m.id.startsWith("optimistic-") &&
                    m.role === added.role &&
                    extractMessageText(m) === extractMessageText(added)
                  ),
              );
              return [...withoutOptimistic, added];
            });
            if (added.role === "Assistant") {
              setStreamingText("");
            }
          }
          break;
        }
        case "TurnEnd":
        case "Interrupted": {
          const val = event.value as { sessionId?: string };
          if (val.sessionId === sessionId) {
            setIsRunning(false);
            setStreamingText("");
          }
          break;
        }
        case "Error": {
          const val = event.value as { sessionId?: string; message?: string };
          if (val.sessionId === sessionId) {
            setIsRunning(false);
            setStreamingText("");
            if (val.message) setSendError(val.message);
          }
          break;
        }
      }
    });
  }, [sessionId, subscribeToEvents]);

  // Auto-scroll when messages or streaming text grow
  useEffect(() => {
    scrollToBottom();
  }, [messages.length, streamingText, scrollToBottom]);

  const handleSend = async () => {
    const trimmed = draft.trim();
    if (!trimmed || sending || !sessionId) return;

    const prompt = formatQaContextPrompt(contextChip, trimmed);
    setSending(true);
    setSendError(null);

    try {
      const res = await sendPageQaMessage(sessionId, prompt, api);
      const optimisticMsg: Message = {
        id: res.messageId || `optimistic-${Date.now()}`,
        role: "User",
        content: [{ type: "Text", value: { text: prompt } }],
        createdAt: new Date().toISOString(),
      };
      setMessages((prev) =>
        prev.some((m) => m.id === optimisticMsg.id) ? prev : [...prev, optimisticMsg],
      );
      setDraft("");
      onClearContextChip();
      setIsRunning(true);
    } catch (err) {
      // Never wipe user's question text on error
      setSendError(err instanceof Error ? err.message : "Failed to send question");
    } finally {
      setSending(false);
    }
  };

  const visibleMessages = messages.filter((m) => {
    if (m.role !== "User" && m.role !== "Assistant") return false;
    return extractMessageText(m).length > 0;
  });

  return (
    <aside
      aria-label="Contextual Q&A"
      className="flex h-full w-full shrink-0 flex-col border-l border-[var(--border-subtle)] bg-[var(--bg-rail-space)] lg:w-[21.25rem] xl:w-[23.75rem]"
    >
      {/* Header */}
      <div className="flex shrink-0 items-center justify-between gap-2 border-b border-[var(--border-subtle)] bg-[var(--bg-surface)] px-4 py-2.5">
        <div className="flex min-w-0 items-center gap-2">
          <Sparkles className="h-4 w-4 shrink-0 text-[var(--accent)]" />
          <span className="truncate text-[0.8125rem] font-semibold text-[var(--text-primary)]">
            Contextual Q&amp;A
          </span>
          {isRunning && (
            <span className="inline-flex items-center gap-1 rounded-full bg-[var(--accent-soft)] px-2 py-0.5 text-[0.65625rem] font-medium text-[var(--accent-text)]">
              <span className="h-1.5 w-1.5 rounded-full bg-[var(--accent)] animate-pulse-dot" />
              Thinking
            </span>
          )}
        </div>
        <div className="flex items-center gap-1">
          {sessionId && spaceId && (
            <button
              type="button"
              onClick={() => onNavigate({ kind: "session", spaceId, sessionId })}
              title="Open owning session chat"
              className="inline-flex items-center gap-1 rounded-md px-2 py-1 text-[0.71875rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
            >
              Chat
              <ArrowUpRight className="h-3 w-3" />
            </button>
          )}
          <button
            type="button"
            onClick={onClose}
            aria-label="Close Contextual Q&A"
            className="inline-flex h-7 w-7 items-center justify-center rounded-md text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
          >
            <X className="h-4 w-4" />
          </button>
        </div>
      </div>

      {/* Messages list */}
      <div
        ref={scrollRef}
        className="min-h-0 flex-1 space-y-2.5 overflow-y-auto px-3.5 py-3.5"
      >
        {loading ? (
          <div className="flex items-center justify-center gap-2 py-10 text-[0.78125rem] text-[var(--text-muted)]">
            <Loader2 className="h-4 w-4 animate-spin" />
            Loading conversation…
          </div>
        ) : loadError ? (
          <div
            role="alert"
            className="rounded-xl border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] p-3 text-[0.78125rem] text-[var(--status-danger-text)]"
          >
            <div className="flex items-start gap-2">
              <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
              <div className="min-w-0 flex-1">
                <p className="font-medium">Couldn&apos;t load Q&amp;A thread</p>
                <p className="mt-0.5 opacity-90">{loadError}</p>
                <button
                  type="button"
                  onClick={() => void loadSession()}
                  className="mt-2 rounded-md border border-[var(--status-danger-border)] bg-[var(--bg-surface)] px-2.5 py-1 text-[0.71875rem] font-medium text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
                >
                  Retry
                </button>
              </div>
            </div>
          </div>
        ) : visibleMessages.length === 0 && !streamingText ? (
          <div className="flex flex-col items-center justify-center px-3 py-10 text-center">
            <div className="flex h-10 w-10 items-center justify-center rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] text-[var(--text-muted)]">
              <MessageSquare className="h-4 w-4" />
            </div>
            <p className="mt-3 text-[0.8125rem] font-medium text-[var(--text-primary)]">
              Ask about &ldquo;{pageTitle}&rdquo;
            </p>
            <p className="mt-1 text-[0.75rem] leading-relaxed text-[var(--text-muted)]">
              Ask follow-up questions before submitting your choices. Click <strong>Ask</strong> on
              any section or choice to attach context.
            </p>
          </div>
        ) : (
          <>
            {visibleMessages.map((msg) => {
              const isUser = msg.role === "User";
              const text = extractMessageText(msg);
              return (
                <div
                  key={msg.id}
                  className={`rounded-xl border px-3 py-2.5 ${
                    isUser
                      ? "border-[var(--accent)]/25 bg-[var(--accent-soft)]/55"
                      : "border-[var(--border-subtle)] bg-[var(--bg-surface)]"
                  }`}
                >
                  <div className="mb-1 text-[0.6875rem] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                    {isUser ? "You" : "Agent"}
                  </div>
                  <PageMarkdown
                    content={text}
                    spaces={spaces}
                    fallbackSpaceId={spaceId}
                    onNavigate={onNavigate}
                    compact
                  />
                </div>
              );
            })}
            {streamingText && (
              <div className="rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-3 py-2.5">
                <div className="mb-1 flex items-center gap-1.5 text-[0.6875rem] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                  <span>Agent</span>
                  <span className="h-1.5 w-1.5 rounded-full bg-[var(--accent)] animate-pulse-dot" />
                </div>
                <PageMarkdown
                  content={streamingText}
                  spaces={spaces}
                  fallbackSpaceId={spaceId}
                  onNavigate={onNavigate}
                  compact
                />
              </div>
            )}
          </>
        )}
      </div>

      {/* Composer */}
      <div className="shrink-0 border-t border-[var(--border-subtle)] bg-[var(--bg-surface)] p-3">
        {sendError && (
          <div
            role="alert"
            className="mb-2 flex items-start gap-2 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-2.5 py-2 text-[0.75rem] text-[var(--status-danger-text)]"
          >
            <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
            <span className="min-w-0 flex-1">{sendError}</span>
            <button
              type="button"
              onClick={() => setSendError(null)}
              aria-label="Dismiss error"
              className="shrink-0 opacity-75 hover:opacity-100"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
        )}

        {contextChip && (
          <div className="mb-2 flex items-center justify-between gap-2 rounded-full border border-[var(--accent)]/30 bg-[var(--accent-soft)] px-2.5 py-1 text-[0.71875rem] font-medium text-[var(--accent-text)]">
            <span className="truncate">Re: {contextChip}</span>
            <button
              type="button"
              onClick={onClearContextChip}
              aria-label="Clear Q&A context"
              className="shrink-0 rounded-full p-0.5 hover:bg-[var(--accent)]/15"
            >
              <X className="h-3 w-3" />
            </button>
          </div>
        )}

        <div className="flex flex-col gap-2">
          <textarea
            ref={textareaRef}
            aria-label="Ask a follow-up question about this page"
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
                e.preventDefault();
                void handleSend();
              }
            }}
            rows={2}
            placeholder="Ask a follow-up question… (⌘↵ to send)"
            className="w-full resize-none rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-input)] px-3 py-2 text-[0.8125rem] leading-relaxed text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)]"
          />
          <div className="flex items-center justify-between">
            <span className="text-[0.6875rem] text-[var(--text-muted)]">
              Sent to owning session
            </span>
            <button
              type="button"
              disabled={!draft.trim() || sending || !sessionId}
              onClick={() => void handleSend()}
              className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3 py-1.5 text-[0.78125rem] font-medium text-white transition-colors hover:bg-[var(--accent-hover)] disabled:cursor-not-allowed disabled:opacity-50"
            >
              {sending ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <Send className="h-3.5 w-3.5" />
              )}
              Send
            </button>
          </div>
        </div>
      </div>
    </aside>
  );
}
