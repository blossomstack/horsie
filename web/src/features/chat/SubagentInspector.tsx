import { Bot, CheckCircle2, Loader2, RefreshCw, X } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import type { ContentBlock, ToolResult } from "../../api";
import { fetchSubagentView } from "../../api/chat";
import { useAppStore } from "../../state";
import { MarkdownContent } from "./MarkdownContent";
import {
  applySseEvent,
  createInitialTranscriptState,
  formatTimestamp,
  reconcileSessionView,
} from "./state";
import { ThinkingBlock } from "./ThinkingBlock";
import { ToolCallBlock } from "./ToolCallBlock";
import type { LightboxImage, SubagentEntry, TranscriptState } from "./types";

interface SubagentInspectorProps {
  subagents: SubagentEntry[];
  selectedToolCallId: string | null;
  onSelectToolCallId: (toolCallId: string) => void;
  onClose: () => void;
  spaceId?: string;
  onOpenLightbox: (img: LightboxImage) => void;
}

export function SubagentInspector({
  subagents,
  selectedToolCallId,
  onSelectToolCallId,
  onClose,
  spaceId,
  onOpenLightbox,
}: SubagentInspectorProps) {
  const { api, subscribeToEvents } = useAppStore();

  const activeToolCallId =
    selectedToolCallId && subagents.some((s) => s.toolCallId === selectedToolCallId)
      ? selectedToolCallId
      : subagents.find((s) => s.status === "running")?.toolCallId ??
        subagents[subagents.length - 1]?.toolCallId ??
        null;

  const selectedEntry = subagents.find((s) => s.toolCallId === activeToolCallId) ?? null;

  const [transcript, setTranscript] = useState<TranscriptState>(() =>
    createInitialTranscriptState(null),
  );
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const loadGenRef = useRef(0);
  const scrollRef = useRef<HTMLDivElement | null>(null);

  // Load subagent transcript whenever activeToolCallId changes
  useEffect(() => {
    if (!activeToolCallId) {
      setTranscript(createInitialTranscriptState(null));
      setLoadError(null);
      return;
    }

    const controller = new AbortController();
    const gen = ++loadGenRef.current;
    setLoading(true);
    setLoadError(null);

    fetchSubagentView(api, activeToolCallId, { limit: 120, signal: controller.signal })
      .then((view) => {
        if (controller.signal.aborted) return;
        setTranscript((prev) => reconcileSessionView(prev, view, gen));
      })
      .catch((err) => {
        if (controller.signal.aborted) return;
        setLoadError(err instanceof Error ? err.message : "Unable to load subagent transcript");
      })
      .finally(() => {
        if (!controller.signal.aborted) {
          setLoading(false);
        }
      });

    return () => controller.abort();
  }, [api, activeToolCallId]);

  // Subscribe to live SSE events for this subagent's sessionId
  useEffect(() => {
    if (!transcript.sessionId) return;
    return subscribeToEvents((msg) => {
      if (msg.kind === "event") {
        setTranscript((prev) => applySseEvent(prev, msg.event));
      } else if (msg.kind === "resync" && activeToolCallId) {
        const gen = ++loadGenRef.current;
        void fetchSubagentView(api, activeToolCallId, { limit: 120 })
          .then((view) => setTranscript((prev) => reconcileSessionView(prev, view, gen)))
          .catch(() => {});
      }
    });
  }, [api, activeToolCallId, subscribeToEvents, transcript.sessionId]);

  // Auto-scroll subagent transcript to bottom on new deltas
  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
    if (distance < 100) {
      el.scrollTop = el.scrollHeight;
    }
  }, [transcript.messages.length, transcript.streaming?.text, transcript.streaming?.toolCalls.length]);

  const toolResultsByCallId = useMemo(() => {
    const map = new Map<string, ToolResult>();
    for (const msg of transcript.messages) {
      for (const block of msg.content) {
        if (block.type === "ToolResult") {
          map.set(block.value.toolCallId, block.value);
        }
      }
    }
    return map;
  }, [transcript.messages]);

  const handleRefresh = () => {
    if (!activeToolCallId) return;
    const gen = ++loadGenRef.current;
    setLoading(true);
    setLoadError(null);
    void fetchSubagentView(api, activeToolCallId, { limit: 120 })
      .then((view) => setTranscript((prev) => reconcileSessionView(prev, view, gen)))
      .catch((err) =>
        setLoadError(err instanceof Error ? err.message : "Failed to refresh subagent"),
      )
      .finally(() => setLoading(false));
  };

  return (
    <aside
      aria-label="Subagent Inspector"
      className="flex h-full w-[22.5rem] max-w-[45vw] shrink-0 flex-col border-l border-[var(--border-subtle)] bg-[var(--bg-rail-space)]"
    >
      {/* Header */}
      <div className="flex h-[52px] shrink-0 items-center justify-between gap-2 border-b border-[var(--border-subtle)] bg-[var(--bg-surface)] px-3.5">
        <div className="flex items-center gap-2">
          <Bot className="h-4 w-4 text-[var(--accent-text)]" />
          <span className="text-[0.8125rem] font-semibold text-[var(--text-primary)]">
            Subagent Inspector
          </span>
        </div>
        <div className="flex items-center gap-1">
          {activeToolCallId && (
            <button
              type="button"
              onClick={handleRefresh}
              className="inline-flex h-7 w-7 items-center justify-center rounded-md text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
              title="Refresh subagent transcript"
              aria-label="Refresh subagent transcript"
            >
              <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
            </button>
          )}
          <button
            type="button"
            onClick={onClose}
            className="inline-flex h-7 w-7 items-center justify-center rounded-md text-[var(--text-muted)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
            title="Close inspector (⌘⇧B)"
            aria-label="Close Subagent Inspector"
          >
            <X className="h-4 w-4" />
          </button>
        </div>
      </div>

      {/* Subagent picker tabs when there are multiple */}
      {subagents.length > 0 ? (
        <>
          <div className="flex gap-1 overflow-x-auto border-b border-[var(--border-subtle)] px-2.5 py-2">
            {subagents.map((sub, idx) => {
              const selected = sub.toolCallId === activeToolCallId;
              return (
                <button
                  key={sub.toolCallId}
                  type="button"
                  onClick={() => onSelectToolCallId(sub.toolCallId)}
                  className={`inline-flex max-w-[10rem] shrink-0 items-center gap-1.5 rounded-lg border px-2.5 py-1 text-[0.71875rem] transition-colors ${
                    selected
                      ? "border-[var(--accent)]/40 bg-[var(--accent-soft)] font-medium text-[var(--accent-text)]"
                      : "border-[var(--border-subtle)] bg-[var(--bg-surface)] text-[var(--text-secondary)] hover:bg-[var(--bg-hover)]"
                  }`}
                >
                  {sub.status === "running" ? (
                    <Loader2 className="h-3 w-3 shrink-0 animate-spin text-[var(--accent)]" />
                  ) : (
                    <CheckCircle2 className="h-3 w-3 shrink-0 text-[var(--status-running)]" />
                  )}
                  <span className="truncate">{sub.title || sub.task || `Subagent ${idx + 1}`}</span>
                </button>
              );
            })}
          </div>

          {/* Selected subagent task summary */}
          {selectedEntry && (
            <div className="border-b border-[var(--border-subtle)] bg-[var(--bg-surface)]/60 px-3.5 py-2">
              <div className="text-[0.6875rem] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                Task
              </div>
              <p className="mt-0.5 line-clamp-3 text-[0.75rem] leading-[1.45] text-[var(--text-primary)]">
                {selectedEntry.task}
              </p>
            </div>
          )}

          {/* Live subagent transcript */}
          <div ref={scrollRef} className="min-h-0 flex-1 overflow-y-auto px-3 py-3 space-y-2.5">
            {loading && transcript.messages.length === 0 && (
              <div className="flex items-center justify-center gap-2 py-10 text-[0.78125rem] text-[var(--text-muted)]">
                <Loader2 className="h-4 w-4 animate-spin" />
                <span>Loading subagent transcript…</span>
              </div>
            )}

            {loadError && (
              <div className="rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] p-3 text-[0.75rem] text-[var(--status-danger-text)]">
                {loadError}
              </div>
            )}

            {transcript.messages.map((msg) => {
              if (msg.role === "Tool") return null;
              return (
                <div
                  key={msg.id}
                  className={`rounded-lg border p-2.5 text-[0.78125rem] ${
                    msg.role === "User"
                      ? "border-[var(--border-subtle)] bg-[var(--bg-surface)]"
                      : "border-transparent bg-transparent px-1"
                  }`}
                >
                  <div className="mb-1 flex items-center justify-between text-[0.65625rem] text-[var(--text-muted)]">
                    <span className="font-semibold uppercase tracking-wider">
                      {msg.role}
                    </span>
                    <span>{formatTimestamp(msg.createdAt)}</span>
                  </div>
                  <div className="space-y-1.5">
                    {(msg.content as ContentBlock[]).map((block, idx) => {
                      switch (block.type) {
                        case "Thinking":
                          return <ThinkingBlock key={idx} text={block.value.text} />;
                        case "Text":
                          return (
                            <MarkdownContent
                              key={idx}
                              text={block.value.text}
                              spaceId={spaceId}
                              className="text-[0.78125rem]"
                            />
                          );
                        case "ToolCall":
                          return (
                            <ToolCallBlock
                              key={block.value.id || idx}
                              call={block.value}
                              result={toolResultsByCallId.get(block.value.id)}
                              spaceId={spaceId}
                              onOpenLightbox={onOpenLightbox}
                            />
                          );
                        default:
                          return null;
                      }
                    })}
                  </div>
                </div>
              );
            })}

            {/* Live streaming block inside subagent */}
            {transcript.streaming && (
              <div className="px-1 py-1.5 space-y-1.5">
                {transcript.streaming.thinking && (
                  <ThinkingBlock text={transcript.streaming.thinking} isStreaming />
                )}
                {transcript.streaming.toolCalls.map((tc) => (
                  <ToolCallBlock
                    key={tc.call.id}
                    call={tc.call}
                    result={tc.result}
                    isRunning={!tc.result}
                    durationMs={
                      tc.finishedAt ? tc.finishedAt - tc.startedAt : undefined
                    }
                    spaceId={spaceId}
                    onOpenLightbox={onOpenLightbox}
                  />
                ))}
                {transcript.streaming.text && (
                  <MarkdownContent
                    text={transcript.streaming.text}
                    spaceId={spaceId}
                    className="text-[0.78125rem]"
                  />
                )}
              </div>
            )}
          </div>
        </>
      ) : (
        <div className="flex flex-1 flex-col items-center justify-center px-6 text-center">
          <div className="flex h-10 w-10 items-center justify-center rounded-xl bg-[var(--bg-surface)] border border-[var(--border-subtle)] text-[var(--text-muted)]">
            <Bot className="h-5 w-5" />
          </div>
          <p className="mt-3 text-[0.8125rem] font-medium text-[var(--text-primary)]">
            No subagents yet
          </p>
          <p className="mt-1 text-[0.75rem] text-[var(--text-muted)]">
            When this session spawns a subagent, its live transcript and tool calls will appear here.
          </p>
        </div>
      )}
    </aside>
  );
}
