import {
  AlertTriangle,
  ArrowDown,
  Loader2,
  MessageSquarePlus,
  Sparkles,
  Upload,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type {
  AgentTarget,
  Bot,
  ContentBlock,
  Message,
  PermissionMode,
  ThinkingLevel,
  ToolResult,
} from "../../api";
import {
  compactSession,
  fetchSessionView,
  forkSession,
  interruptSession,
  probeExternalAgents,
  removePendingMessage,
  sendSessionMessage,
  submitApprovalDecision,
  submitQuestionAnswer,
  updateBotTarget,
  updatePermissionMode,
  uploadSessionAttachment,
  type ApprovalDecision,
  type RuntimeProbeInfo,
  type SubmitQuestionAnswerRequest,
} from "../../api/chat";
import { BotAvatar } from "../../components";
import { useAppStore, useRouter } from "../../state";
import { Composer } from "./Composer";
import { ApprovalCard, AskUserCard } from "./InteractivePrompts";
import { LightboxModal } from "./LightboxModal";
import { MarkdownContent } from "./MarkdownContent";
import { MessageItem } from "./MessageItem";
import { SessionHeader } from "./SessionHeader";
import {
  addOptimisticUserMessage,
  applySseEvent,
  clearDraft,
  createInitialTranscriptState,
  fileToBase64,
  generateClientId,
  prependOlderMessages,
  readDraft,
  reconcileSessionView,
  rollbackOptimisticMessage,
  writeDraft,
} from "./state";
import { SubagentInspector } from "./SubagentInspector";
import { ThinkingBlock } from "./ThinkingBlock";
import { ToolCallBlock } from "./ToolCallBlock";
import type {
  ChatMode,
  LightboxImage,
  PendingAttachment,
  TranscriptState,
} from "./types";

const SEND_TIMEOUT_MS = 30_000;
const PAGE_LIMIT = 80;
const NEAR_BOTTOM_THRESHOLD_PX = 84;

export interface ChatViewProps {
  mode: ChatMode;
  spaceId?: string;
  sessionId?: string;
}

/**
 * React events from the session header, portaled into the shell's title bar, bubble to the chat
 * container too; only drags over the chat area itself should count.
 */
function isOutsideChatArea(e: React.DragEvent): boolean {
  return !e.currentTarget.contains(e.target as Node);
}

export function ChatView({ mode, spaceId, sessionId: propSessionId }: ChatViewProps) {
  const {
    api,
    spaces,
    rootSpace,
    botsBySpace,
    activeSpaceView,
    refreshSpaceView,
    refreshAll,
    archiveSession,
    deleteSession,
    subscribeToEvents,
  } = useAppStore();
  const { navigate } = useRouter();

  // Resolve bot & sessionId for all 3 modes (Root Horsie Bot, Space Maintainer, Coding Session)
  const activeBot: Bot | undefined = useMemo(() => {
    if (mode === "horsie") {
      if (activeSpaceView?.rootBot?.bot) return activeSpaceView.rootBot.bot;
      if (rootSpace) return botsBySpace[rootSpace.id];
      return undefined;
    }
    if (mode === "maintainer" && spaceId) {
      const spaceBot =
        activeSpaceView?.activeSpaceId === spaceId
          ? activeSpaceView.bots[0]?.bot
          : undefined;
      return spaceBot ?? botsBySpace[spaceId];
    }
    return undefined;
  }, [mode, spaceId, activeSpaceView, rootSpace, botsBySpace]);

  // horsie-server creates the built-in Horsie bot at startup, but older servers (and other
  // embedders) only create it on the first space view. If it's missing, ask for the root
  // space view once and refresh; on failure show the error with a retry, not a spinner forever.
  const [rootBotAttempt, setRootBotAttempt] = useState(0);
  const [rootBotError, setRootBotError] = useState<string | null>(null);
  const rootSpaceId = rootSpace?.id;
  const needsRootBot = mode === "horsie" && rootSpaceId !== undefined && !activeBot;
  useEffect(() => {
    if (!needsRootBot || !rootSpaceId) return;
    let cancelled = false;
    setRootBotError(null);
    api
      .getSpaceView(rootSpaceId)
      .then(async (view) => {
        if (!view.rootBot) throw new Error("The server didn't return the built-in Horsie bot.");
        await refreshAll();
      })
      .catch((err: unknown) => {
        if (!cancelled) setRootBotError(err instanceof Error ? err.message : String(err));
      });
    return () => {
      cancelled = true;
    };
  }, [api, needsRootBot, rootSpaceId, refreshAll, rootBotAttempt]);

  const resolvedSpaceId =
    spaceId ?? activeBot?.spaceId ?? rootSpace?.id;

  const resolvedSessionId =
    mode === "session" ? propSessionId ?? null : activeBot?.sessionId ?? null;

  const activeSpace = useMemo(
    () => spaces.find((s) => s.id === resolvedSpaceId),
    [spaces, resolvedSpaceId],
  );

  // Core transcript state
  const [transcript, setTranscript] = useState<TranscriptState>(() =>
    createInitialTranscriptState(resolvedSessionId),
  );
  const [initialLoading, setInitialLoading] = useState<boolean>(false);
  const [loadingOlder, setLoadingOlder] = useState<boolean>(false);
  const [loadError, setLoadError] = useState<string | null>(null);

  // Composer state
  const [draft, setDraft] = useState<string>(() =>
    resolvedSessionId ? readDraft(resolvedSessionId) : "",
  );
  const [attachments, setAttachments] = useState<PendingAttachment[]>([]);
  const [isSending, setIsSending] = useState<boolean>(false);
  const [sendError, setSendError] = useState<string | null>(null);
  const [isDragOver, setIsDragOver] = useState<boolean>(false);

  // Controls & panels state
  const [thinkingLevel, setThinkingLevel] = useState<ThinkingLevel>(
    activeBot?.thinkingLevel ?? activeSpaceView?.settings?.defaultThinkingLevel ?? "Medium",
  );
  const [permissionMode, setPermissionMode] = useState<PermissionMode>(
    activeSpaceView?.settings?.permissionMode ?? "Ask",
  );
  const [externalRuntimes, setExternalRuntimes] = useState<RuntimeProbeInfo[]>([]);
  const [inspectorOpen, setInspectorOpen] = useState<boolean>(false);
  const [selectedSubagentToolCallId, setSelectedSubagentToolCallId] = useState<string | null>(null);
  const [lightboxImage, setLightboxImage] = useState<LightboxImage | null>(null);

  // Scroll stickiness
  const scrollContainerRef = useRef<HTMLDivElement | null>(null);
  const isNearBottomRef = useRef<boolean>(true);
  const [showJumpToLatest, setShowJumpToLatest] = useState<boolean>(false);

  // Refs for race-free async operations
  const activeSessionIdRef = useRef<string | null>(resolvedSessionId);
  activeSessionIdRef.current = resolvedSessionId;
  const loadGenRef = useRef<number>(0);
  const refreshControllersRef = useRef<Set<AbortController>>(new Set());
  const sendingSessionsRef = useRef<Set<string>>(new Set());
  const attachmentsRef = useRef<PendingAttachment[]>(attachments);
  attachmentsRef.current = attachments;

  // Sync permission mode from space settings
  useEffect(() => {
    if (activeSpaceView?.settings?.permissionMode) {
      setPermissionMode(activeSpaceView.settings.permissionMode);
    }
  }, [activeSpaceView?.settings?.permissionMode]);

  useEffect(() => {
    if (activeBot?.thinkingLevel) {
      setThinkingLevel(activeBot.thinkingLevel);
    }
  }, [activeBot?.thinkingLevel]);

  // Probe external runtimes once per mount
  useEffect(() => {
    let cancelled = false;
    probeExternalAgents(api)
      .then((res) => {
        if (!cancelled) setExternalRuntimes(res.runtimes ?? []);
      })
      .catch(() => {
        // Non-fatal: selector still shows default runtime options
      });
    return () => {
      cancelled = true;
    };
  }, [api]);

  // Revoke attachment object URLs on unmount
  useEffect(() => {
    return () => {
      for (const att of attachmentsRef.current) {
        if (att.previewUrl) URL.revokeObjectURL(att.previewUrl);
      }
    };
  }, []);

  // Load draft & clear transient composer state when switching sessions
  useEffect(() => {
    setDraft(resolvedSessionId ? readDraft(resolvedSessionId) : "");
    setSendError(null);
    setIsSending(
      resolvedSessionId ? sendingSessionsRef.current.has(resolvedSessionId) : false,
    );
    setLoadingOlder(false);
    setAttachments((prev) => {
      for (const att of prev) {
        if (att.previewUrl) URL.revokeObjectURL(att.previewUrl);
      }
      return [];
    });
    setSelectedSubagentToolCallId(null);
  }, [resolvedSessionId]);

  const handleDraftChange = useCallback(
    (next: string) => {
      setDraft(next);
      setSendError(null);
      if (resolvedSessionId) {
        writeDraft(resolvedSessionId, next);
      }
    },
    [resolvedSessionId],
  );

  // Load session view with abort, generation, and active-session guards
  const refreshSession = useCallback(
    async (sid: string, options?: { silent?: boolean; signal?: AbortSignal }) => {
      if (activeSessionIdRef.current !== sid) return;
      const gen = ++loadGenRef.current;
      const controller = new AbortController();
      refreshControllersRef.current.add(controller);
      const onExternalAbort = () => controller.abort();
      if (options?.signal) {
        if (options.signal.aborted) {
          controller.abort();
        } else {
          options.signal.addEventListener("abort", onExternalAbort, { once: true });
        }
      }

      if (!options?.silent) {
        setInitialLoading(true);
      }
      setLoadError(null);
      try {
        const view = await fetchSessionView(api, sid, {
          limit: PAGE_LIMIT,
          signal: controller.signal,
        });
        if (controller.signal.aborted || activeSessionIdRef.current !== sid) return;
        setTranscript((prev) =>
          prev.sessionId === sid ? reconcileSessionView(prev, view, gen) : prev,
        );
      } catch (err) {
        if (controller.signal.aborted || activeSessionIdRef.current !== sid) return;
        if (!options?.silent) {
          setLoadError(err instanceof Error ? err.message : "Failed to load session");
        }
      } finally {
        refreshControllersRef.current.delete(controller);
        options?.signal?.removeEventListener("abort", onExternalAbort);
        if (
          !controller.signal.aborted &&
          !options?.silent &&
          activeSessionIdRef.current === sid
        ) {
          setInitialLoading(false);
        }
      }
    },
    [api],
  );

  useEffect(() => {
    if (!resolvedSessionId) {
      for (const ctrl of refreshControllersRef.current) {
        ctrl.abort();
      }
      refreshControllersRef.current.clear();
      setTranscript(createInitialTranscriptState(null));
      setInitialLoading(false);
      setLoadError(null);
      return;
    }

    const controller = new AbortController();
    isNearBottomRef.current = true;
    setShowJumpToLatest(false);
    setTranscript((prev) =>
      prev.sessionId === resolvedSessionId
        ? prev
        : createInitialTranscriptState(resolvedSessionId),
    );
    void refreshSession(resolvedSessionId, { signal: controller.signal });

    return () => {
      controller.abort();
      for (const ctrl of refreshControllersRef.current) {
        ctrl.abort();
      }
      refreshControllersRef.current.clear();
    };
  }, [resolvedSessionId, refreshSession]);

  // Live SSE event subscription
  useEffect(() => {
    if (!resolvedSessionId) return;
    return subscribeToEvents((msg) => {
      if (msg.kind === "resync") {
        void refreshSession(resolvedSessionId, { silent: true });
        return;
      }
      if (msg.kind !== "event") return;

      const ev = msg.event;
      setTranscript((prev) => applySseEvent(prev, ev));

      // After TurnEnd or Interrupted, silently reconcile usage/pendingMessages with server
      if (
        (ev.type === "TurnEnd" || ev.type === "Interrupted") &&
        (ev.value as { sessionId?: string })?.sessionId === resolvedSessionId
      ) {
        void refreshSession(resolvedSessionId, { silent: true });
      }
    });
  }, [resolvedSessionId, subscribeToEvents, refreshSession]);

  // Keyboard shortcut: Cmd+Shift+B / Ctrl+Shift+B toggles Subagent Inspector
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.shiftKey && e.key.toLowerCase() === "b") {
        e.preventDefault();
        setInspectorOpen((v) => !v);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  // Scroll stickiness tracking
  const scrollToBottom = useCallback((behavior: ScrollBehavior = "auto") => {
    const el = scrollContainerRef.current;
    if (!el) return;
    el.scrollTo({ top: el.scrollHeight, behavior });
    isNearBottomRef.current = true;
    setShowJumpToLatest(false);
  }, []);

  const handleScroll = useCallback(() => {
    const el = scrollContainerRef.current;
    if (!el) return;
    const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
    const nearBottom = distance <= NEAR_BOTTOM_THRESHOLD_PX;
    isNearBottomRef.current = nearBottom;
    setShowJumpToLatest(!nearBottom && el.scrollHeight > el.clientHeight + 120);
  }, []);

  // Auto-scroll when new messages, streaming deltas, or interactive prompts arrive while near bottom
  useEffect(() => {
    if (isNearBottomRef.current) {
      scrollToBottom("auto");
    }
  }, [
    transcript.messages.length,
    transcript.streaming?.text,
    transcript.streaming?.thinking,
    transcript.streaming?.toolCalls.length,
    transcript.pendingApproval?.id,
    transcript.pendingQuestion?.id,
    scrollToBottom,
  ]);

  // Load earlier messages (pagination)
  const handleLoadEarlier = useCallback(async () => {
    const targetSessionId = resolvedSessionId;
    if (!targetSessionId || !transcript.oldestMessageId || loadingOlder) return;
    const el = scrollContainerRef.current;
    const prevScrollHeight = el?.scrollHeight ?? 0;
    const prevScrollTop = el?.scrollTop ?? 0;

    setLoadingOlder(true);
    try {
      const olderView = await fetchSessionView(api, targetSessionId, {
        limit: PAGE_LIMIT,
        beforeId: transcript.oldestMessageId,
      });
      if (activeSessionIdRef.current !== targetSessionId) return;
      setTranscript((prev) => prependOlderMessages(prev, olderView));
      // Preserve viewport position after prepending older messages
      requestAnimationFrame(() => {
        if (el && activeSessionIdRef.current === targetSessionId) {
          const delta = el.scrollHeight - prevScrollHeight;
          el.scrollTop = prevScrollTop + delta;
        }
      });
    } catch {
      // Ignore transient pagination error
    } finally {
      if (activeSessionIdRef.current === targetSessionId) {
        setLoadingOlder(false);
      }
    }
  }, [api, loadingOlder, resolvedSessionId, transcript.oldestMessageId]);

  // Attachment management
  const handleAddFiles = useCallback((fileList: FileList | File[]) => {
    const files = Array.from(fileList);
    if (files.length === 0) return;
    const next: PendingAttachment[] = files.map((file) => {
      const mediaType = file.type || "application/octet-stream";
      const isImage = mediaType.startsWith("image/");
      return {
        localId: generateClientId("att"),
        file,
        filename: file.name || (isImage ? "pasted-image.png" : "attachment"),
        mediaType,
        sizeBytes: file.size,
        isImage,
        previewUrl: isImage ? URL.createObjectURL(file) : undefined,
      };
    });
    setAttachments((prev) => [...prev, ...next]);
    setSendError(null);
  }, []);

  const handleRemoveAttachment = useCallback((localId: string) => {
    setAttachments((prev) => {
      const target = prev.find((a) => a.localId === localId);
      if (target?.previewUrl) URL.revokeObjectURL(target.previewUrl);
      return prev.filter((a) => a.localId !== localId);
    });
  }, []);

  // Drag & drop handlers
  const handleDragOver = useCallback((e: React.DragEvent) => {
    if (isOutsideChatArea(e)) return;
    if (e.dataTransfer?.types.includes("Files")) {
      e.preventDefault();
      setIsDragOver(true);
    }
  }, []);

  const handleDragLeave = useCallback((e: React.DragEvent) => {
    if (e.currentTarget.contains(e.relatedTarget as Node | null)) return;
    setIsDragOver(false);
  }, []);

  const handleDrop = useCallback(
    (e: React.DragEvent) => {
      if (isOutsideChatArea(e)) return;
      e.preventDefault();
      setIsDragOver(false);
      if (e.dataTransfer?.files && e.dataTransfer.files.length > 0) {
        handleAddFiles(e.dataTransfer.files);
      }
    },
    [handleAddFiles],
  );

  // Send message with upload-on-send, duplicate-send guard, timeout, and full error recovery
  const handleSend = useCallback(async () => {
    const targetSessionId = resolvedSessionId;
    if (!targetSessionId || sendingSessionsRef.current.has(targetSessionId)) return;
    const trimmed = draft.trim();
    const currentAttachments = attachmentsRef.current;
    if (!trimmed && currentAttachments.length === 0) return;

    sendingSessionsRef.current.add(targetSessionId);
    setIsSending(true);
    setSendError(null);

    const clientMessageId = generateClientId("msg");
    const controller = new AbortController();
    const timeoutId = setTimeout(() => controller.abort(), SEND_TIMEOUT_MS);

    try {
      const blocks: ContentBlock[] = [];

      // Upload attachments first (parallel for snappy UX)
      if (currentAttachments.length > 0) {
        const uploaded = await Promise.all(
          currentAttachments.map(async (att) => {
            const [res, base64] = await Promise.all([
              uploadSessionAttachment(
                api,
                targetSessionId,
                att.file,
                att.filename,
                controller.signal,
              ),
              att.isImage ? fileToBase64(att.file) : Promise.resolve(undefined),
            ]);
            return { att, res, base64 };
          }),
        );

        for (const { att, res, base64 } of uploaded) {
          if (res.isImage && base64) {
            blocks.push({
              type: "Image",
              value: {
                id: res.id,
                mediaType: res.mediaType || att.mediaType,
                dataBase64: base64,
                filename: res.filename,
                sourcePath: res.sourcePath,
              },
            });
          } else {
            blocks.push({
              type: "File",
              value: {
                id: res.id,
                filename: res.filename,
                mediaType: res.mediaType,
                sizeBytes: res.sizeBytes,
                sourcePath: res.sourcePath,
                textContent: res.textContent,
                dataBase64: res.dataBase64,
              },
            });
          }
        }
      }

      if (trimmed) {
        blocks.push({ type: "Text", value: { text: trimmed } });
      }

      // Optimistic user message when idle (when running, it may queue/steer so still show feedback smoothly)
      const optimisticMsg: Message = {
        id: clientMessageId,
        role: "User",
        content: blocks,
        createdAt: new Date().toISOString(),
      };
      if (!transcript.isRunning && activeSessionIdRef.current === targetSessionId) {
        setTranscript((prev) =>
          prev.sessionId === targetSessionId ? addOptimisticUserMessage(prev, optimisticMsg) : prev,
        );
        isNearBottomRef.current = true;
      }

      const response = await sendSessionMessage(
        api,
        targetSessionId,
        {
          text: trimmed,
          thinkingLevel,
          content: blocks.length > 0 ? blocks : undefined,
          messageId: clientMessageId,
        },
        controller.signal,
      );

      // Always clear the target session's persisted draft on success
      clearDraft(targetSessionId);

      // Only mutate live UI state if we are still viewing the same session
      if (activeSessionIdRef.current === targetSessionId) {
        setDraft("");
        setAttachments((prev) => {
          for (const att of prev) {
            if (att.previewUrl) URL.revokeObjectURL(att.previewUrl);
          }
          return [];
        });

        if (response.queued) {
          // Refresh silently so pendingMessages strip shows the queued chip immediately
          void refreshSession(targetSessionId, { silent: true });
        }
      }
    } catch (err) {
      // Only roll back & show error if we are still viewing the same session
      if (activeSessionIdRef.current === targetSessionId) {
        setTranscript((prev) =>
          prev.sessionId === targetSessionId
            ? rollbackOptimisticMessage(prev, clientMessageId)
            : prev,
        );
        const isTimeout = err instanceof Error && err.name === "AbortError";
        setSendError(
          isTimeout
            ? "Sending timed out after 30s. Your draft is preserved — please retry."
            : err instanceof Error
              ? err.message
              : "Failed to send message. Your draft is preserved.",
        );
      }
    } finally {
      clearTimeout(timeoutId);
      sendingSessionsRef.current.delete(targetSessionId);
      if (activeSessionIdRef.current === targetSessionId) {
        setIsSending(false);
      }
    }
  }, [api, draft, refreshSession, resolvedSessionId, thinkingLevel, transcript.isRunning]);

  // Interrupt current turn
  const handleStop = useCallback(async () => {
    const targetSessionId = resolvedSessionId;
    if (!targetSessionId) return;
    try {
      const res = await interruptSession(api, targetSessionId);
      // Stop dropped queued messages (the server posts a notice naming them): resync the queue.
      if (res.discardedMessages) {
        void refreshSession(targetSessionId, { silent: true });
      }
    } catch (err) {
      if (activeSessionIdRef.current === targetSessionId) {
        setSendError(err instanceof Error ? err.message : "Failed to stop turn");
      }
    }
  }, [api, refreshSession, resolvedSessionId]);

  // Cancel queued pending message
  const handleCancelPending = useCallback(
    async (messageId: string) => {
      const targetSessionId = resolvedSessionId;
      if (!targetSessionId) return;
      try {
        await removePendingMessage(api, targetSessionId, messageId);
        if (activeSessionIdRef.current === targetSessionId) {
          setTranscript((prev) =>
            prev.sessionId === targetSessionId
              ? {
                  ...prev,
                  pendingMessages: prev.pendingMessages.filter((m) => m.id !== messageId),
                }
              : prev,
          );
        }
      } catch (err) {
        if (activeSessionIdRef.current === targetSessionId) {
          setSendError(err instanceof Error ? err.message : "Failed to cancel queued message");
        }
      }
    },
    [api, resolvedSessionId],
  );

  // Interactive prompt handlers (throw on error so card preserves input / stays visible!)
  const handleSubmitQuestion = useCallback(
    async (requestId: string, answer: SubmitQuestionAnswerRequest) => {
      await submitQuestionAnswer(api, requestId, answer);
      setTranscript((prev) =>
        prev.pendingQuestion?.id === requestId ? { ...prev, pendingQuestion: null } : prev,
      );
    },
    [api],
  );

  const handleApprovalDecision = useCallback(
    async (requestId: string, decision: ApprovalDecision) => {
      await submitApprovalDecision(api, requestId, decision);
      setTranscript((prev) =>
        prev.pendingApproval?.id === requestId ? { ...prev, pendingApproval: null } : prev,
      );
    },
    [api],
  );

  // Header controls handlers
  const handleRenameTitle = useCallback(
    async (nextTitle: string) => {
      const targetSessionId = resolvedSessionId;
      if (!targetSessionId) return;
      const updated = await api.updateSession(targetSessionId, { title: nextTitle });
      if (activeSessionIdRef.current === targetSessionId) {
        setTranscript((prev) =>
          prev.sessionId === targetSessionId ? { ...prev, session: updated } : prev,
        );
      }
      if (resolvedSpaceId) {
        void refreshSpaceView(resolvedSpaceId).catch(() => {});
      }
    },
    [api, refreshSpaceView, resolvedSessionId, resolvedSpaceId],
  );

  const handleChangeTarget = useCallback(
    async (target: AgentTarget) => {
      const targetSessionId = resolvedSessionId;
      if (!targetSessionId) return;
      if (activeBot) {
        await updateBotTarget(api, activeBot.id, { target });
      }
      const updated = await api.updateSession(targetSessionId, { target });
      if (activeSessionIdRef.current === targetSessionId) {
        setTranscript((prev) =>
          prev.sessionId === targetSessionId ? { ...prev, session: updated } : prev,
        );
      }
    },
    [activeBot, api, resolvedSessionId],
  );

  const handleChangeThinking = useCallback(
    async (level: ThinkingLevel) => {
      setThinkingLevel(level);
      if (!resolvedSessionId) return;
      if (activeBot) {
        await updateBotTarget(api, activeBot.id, { thinkingLevel: level });
      }
      await api.updateSession(resolvedSessionId, { thinkingLevel: level });
    },
    [activeBot, api, resolvedSessionId],
  );

  const handleChangePermissionMode = useCallback(
    async (nextMode: PermissionMode) => {
      setPermissionMode(nextMode);
      await updatePermissionMode(api, nextMode);
    },
    [api],
  );

  const handleForkFromMessage = useCallback(
    async (messageId: string) => {
      if (!resolvedSessionId || !resolvedSpaceId) return;
      const forked = await forkSession(api, resolvedSessionId, { messageId });
      await refreshSpaceView(resolvedSpaceId);
      navigate({ kind: "session", spaceId: resolvedSpaceId, sessionId: forked.id });
    },
    [api, navigate, refreshSpaceView, resolvedSessionId, resolvedSpaceId],
  );

  const handleForkLatest = useCallback(async () => {
    const lastMsg = [...transcript.messages]
      .reverse()
      .find((m) => m.role === "Assistant" || m.role === "User");
    if (!lastMsg) return;
    await handleForkFromMessage(lastMsg.id);
  }, [handleForkFromMessage, transcript.messages]);

  const handleCompact = useCallback(async () => {
    if (!resolvedSessionId) return;
    await compactSession(api, resolvedSessionId, 12);
    await refreshSession(resolvedSessionId, { silent: true });
  }, [api, refreshSession, resolvedSessionId]);

  const handleArchive = useCallback(async () => {
    if (!resolvedSessionId) return;
    await archiveSession(resolvedSessionId);
  }, [archiveSession, resolvedSessionId]);

  const handleDelete = useCallback(async () => {
    if (!resolvedSessionId) return;
    await deleteSession(resolvedSessionId);
  }, [deleteSession, resolvedSessionId]);

  const handleInspectSubagent = useCallback((toolCallId: string) => {
    setSelectedSubagentToolCallId(toolCallId);
    setInspectorOpen(true);
  }, []);

  // Build ToolResult lookup map across transcript messages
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

  const optimisticSet = useMemo(
    () => new Set(transcript.optimisticMessageIds),
    [transcript.optimisticMessageIds],
  );

  const headerTitle =
    mode === "horsie"
      ? activeBot?.name || "Horsie"
      : mode === "maintainer"
        ? activeBot?.name || `${activeSpace?.name ?? "Space"} Maintainer`
        : transcript.session?.title || "Session";

  const assistantLabel =
    mode === "horsie"
      ? activeBot?.name || "Horsie"
      : mode === "maintainer"
        ? activeBot?.name || "Maintainer"
        : "Assistant";

  const runningSubagentCount = transcript.subagents.filter((s) => s.status === "running").length;

  const visibleMessages = useMemo(
    () => transcript.messages.filter((m) => m.role !== "Tool"),
    [transcript.messages],
  );

  // Empty fallback while bot/session metadata is still resolving
  if (!resolvedSessionId) {
    if (mode === "horsie" && rootBotError) {
      return (
        <div className="flex h-full flex-col items-center justify-center gap-3 px-6 text-center">
          <AlertTriangle className="h-5 w-5 text-[var(--status-danger-text)]" />
          <p className="max-w-sm text-[0.8125rem] text-[var(--text-secondary)]">
            Couldn't load Horsie: {rootBotError}
          </p>
          <button
            type="button"
            onClick={() => setRootBotAttempt((n) => n + 1)}
            className="rounded-lg border border-[var(--border-subtle)] px-3 py-1.5 text-[0.78125rem] font-medium text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
          >
            Retry
          </button>
        </div>
      );
    }
    return (
      <div className="flex h-full flex-col items-center justify-center px-6 text-center">
        <Loader2 className="h-5 w-5 animate-spin text-[var(--text-muted)]" />
        <p className="mt-2.5 text-[0.8125rem] text-[var(--text-secondary)]">
          Loading {mode === "horsie" ? "Horsie" : mode === "maintainer" ? "Space Maintainer" : "session"}…
        </p>
      </div>
    );
  }

  return (
    <div
      className="relative flex h-full min-h-0 w-full overflow-hidden bg-[var(--bg-canvas)]"
      onDragOver={handleDragOver}
      onDragLeave={handleDragLeave}
      onDrop={handleDrop}
    >
      {/* Main chat column */}
      <div className="relative flex min-w-0 flex-1 flex-col">
        <SessionHeader
          mode={mode}
          session={transcript.session}
          bot={activeBot}
          title={headerTitle}
          isRunning={transcript.isRunning}
          usage={transcript.usage}
          providers={activeSpaceView?.providers ?? []}
          externalRuntimes={externalRuntimes}
          thinkingLevel={thinkingLevel}
          permissionMode={permissionMode}
          subagentCount={transcript.subagents.length}
          runningSubagentCount={runningSubagentCount}
          inspectorOpen={inspectorOpen}
          onToggleInspector={() => setInspectorOpen((v) => !v)}
          onRenameTitle={handleRenameTitle}
          onChangeTarget={handleChangeTarget}
          onChangeThinking={handleChangeThinking}
          onChangePermissionMode={handleChangePermissionMode}
          onFork={handleForkLatest}
          onCompact={handleCompact}
          onArchive={handleArchive}
          onDelete={handleDelete}
        />

        {/* Transcript scroll area */}
        <div
          ref={scrollContainerRef}
          onScroll={handleScroll}
          className="relative min-h-0 flex-1 overflow-y-auto"
        >
          <div className="mx-auto w-full max-w-3xl pb-6 pt-3">
            {/* Load earlier messages button */}
            {transcript.hasMoreMessages && (
              <div className="mb-3 flex justify-center">
                <button
                  type="button"
                  disabled={loadingOlder}
                  onClick={() => void handleLoadEarlier()}
                  className="inline-flex items-center gap-1.5 rounded-full border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-3.5 py-1 text-[0.75rem] font-medium text-[var(--text-secondary)] shadow-[var(--shadow-sm)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-50"
                >
                  {loadingOlder && <Loader2 className="h-3 w-3 animate-spin" />}
                  <span>{loadingOlder ? "Loading…" : "Load earlier messages"}</span>
                </button>
              </div>
            )}

            {/* Initial loading skeleton */}
            {initialLoading && !transcript.loadedOnce && visibleMessages.length === 0 && (
              <div className="flex flex-col items-center justify-center py-20 text-[var(--text-muted)]">
                <Loader2 className="h-5 w-5 animate-spin" />
                <span className="mt-2 text-[0.78125rem]">Loading transcript…</span>
              </div>
            )}

            {/* Load error */}
            {loadError && visibleMessages.length === 0 && (
              <div className="mx-4 my-8 rounded-xl border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] p-4 text-[0.8125rem] text-[var(--status-danger-text)]">
                <div className="flex items-center gap-2 font-medium">
                  <AlertTriangle className="h-4 w-4 shrink-0" />
                  <span>Could not load transcript</span>
                </div>
                <p className="mt-1 text-[0.78125rem] opacity-90">{loadError}</p>
                <button
                  type="button"
                  onClick={() => void refreshSession(resolvedSessionId)}
                  className="mt-3 rounded-lg border border-[var(--status-danger-border)] bg-[var(--bg-surface)] px-3 py-1 text-[0.75rem] font-medium text-[var(--text-primary)] hover:bg-[var(--bg-hover)]"
                >
                  Retry
                </button>
              </div>
            )}

            {/* Empty session welcome state */}
            {transcript.loadedOnce &&
              visibleMessages.length === 0 &&
              !transcript.streaming &&
              !loadError && (
                <div className="flex flex-col items-center justify-center px-6 py-20 text-center">
                  {activeBot ? (
                    <BotAvatar bot={activeBot} size={44} />
                  ) : (
                    <div className="flex h-11 w-11 items-center justify-center rounded-2xl border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] text-[var(--accent-text)]">
                      <MessageSquarePlus className="h-5 w-5" />
                    </div>
                  )}
                  <h2 className="mt-3.5 text-[1rem] font-semibold tracking-tight text-[var(--text-primary)]">
                    {headerTitle}
                  </h2>
                  <p className="mt-1 max-w-md text-[0.8125rem] text-[var(--text-secondary)]">
                    {mode === "horsie"
                      ? "Coordinate across spaces, check status, or start a new workflow."
                      : mode === "maintainer"
                        ? `Chat with the Space Maintainer for ${activeSpace?.name ?? "this space"}.`
                        : "Ask a question, describe a task, or drop files and screenshots to get started."}
                  </p>
                </div>
              )}

            {/* Committed messages */}
            {visibleMessages.map((msg) => (
              <MessageItem
                key={msg.id}
                message={msg}
                toolResultsByCallId={toolResultsByCallId}
                isOptimistic={optimisticSet.has(msg.id)}
                spaceId={resolvedSpaceId}
                bot={activeBot}
                assistantLabel={assistantLabel}
                canFork={mode === "session"}
                onForkFromMessage={handleForkFromMessage}
                onInspectSubagent={handleInspectSubagent}
                onOpenLightbox={setLightboxImage}
              />
            ))}

            {/* Live streaming turn */}
            {transcript.streaming && (
              <article className="px-4 py-3" aria-live="polite">
                <div className="flex items-start gap-3">
                  <div className="mt-0.5 shrink-0">
                    {activeBot ? (
                      <BotAvatar bot={activeBot} size={24} />
                    ) : (
                      <div className="flex h-6 w-6 items-center justify-center rounded-md bg-[var(--accent-soft)] text-[var(--accent-text)]">
                        <Sparkles className="h-3.5 w-3.5 animate-pulse" />
                      </div>
                    )}
                  </div>
                  <div className="min-w-0 flex-1 space-y-1.5">
                    <div className="flex items-center gap-2 text-[0.71875rem]">
                      <span className="font-semibold text-[var(--text-primary)]">
                        {assistantLabel}
                      </span>
                      <span className="inline-flex items-center gap-1 text-[0.6875rem] text-[var(--accent-text)]">
                        <span className="h-1.5 w-1.5 rounded-full bg-[var(--accent)] animate-pulse-dot" />
                        <span>Responding…</span>
                      </span>
                    </div>

                    {transcript.streaming.thinking && (
                      <ThinkingBlock text={transcript.streaming.thinking} isStreaming />
                    )}

                    {transcript.streaming.toolCalls.map((tc) => (
                      <ToolCallBlock
                        key={tc.call.id}
                        call={tc.call}
                        result={tc.result}
                        isRunning={!tc.result}
                        durationMs={tc.finishedAt ? tc.finishedAt - tc.startedAt : undefined}
                        spaceId={resolvedSpaceId}
                        onInspectSubagent={handleInspectSubagent}
                        onOpenLightbox={setLightboxImage}
                      />
                    ))}

                    {transcript.streaming.text && (
                      <MarkdownContent
                        text={transcript.streaming.text}
                        spaceId={resolvedSpaceId}
                      />
                    )}

                    {!transcript.streaming.text &&
                      !transcript.streaming.thinking &&
                      transcript.streaming.toolCalls.length === 0 && (
                        <div className="flex items-center gap-1.5 py-1 text-[0.78125rem] text-[var(--text-muted)]">
                          <Loader2 className="h-3.5 w-3.5 animate-spin" />
                          <span>Working…</span>
                        </div>
                      )}
                  </div>
                </div>
              </article>
            )}

            {/* Runtime error banner */}
            {transcript.lastError && (
              <div className="mx-4 my-2 flex items-start gap-2 rounded-xl border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3.5 py-2.5 text-[0.78125rem] text-[var(--status-danger-text)]">
                <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
                <span className="flex-1 whitespace-pre-wrap">{transcript.lastError}</span>
              </div>
            )}
          </div>
        </div>

        {/* Floating "Jump to latest" pill when scrolled up */}
        {showJumpToLatest && (
          <div className="pointer-events-none absolute bottom-[7.375rem] left-1/2 z-20 -translate-x-1/2">
            <button
              type="button"
              onClick={() => scrollToBottom("smooth")}
              className="pointer-events-auto inline-flex items-center gap-1.5 rounded-full border border-[var(--border-strong)] bg-[var(--bg-surface-elevated)] px-3 py-1.5 text-[0.75rem] font-medium text-[var(--text-primary)] shadow-[var(--shadow-md)] transition-transform hover:scale-[1.02] hover:bg-[var(--bg-hover)]"
            >
              {transcript.isRunning && (
                <span className="h-1.5 w-1.5 rounded-full bg-[var(--accent)] animate-pulse-dot" />
              )}
              <ArrowDown className="h-3.5 w-3.5" />
              <span>Jump to latest</span>
            </button>
          </div>
        )}

        {/* Inline Interactive Prompts (Approval / Ask User) above composer */}
        {(transcript.pendingApproval || transcript.pendingQuestion) && (
          <div className="mx-auto w-full max-w-3xl space-y-2.5 px-4 pb-1 pt-1">
            {transcript.pendingApproval && (
              <ApprovalCard
                request={transcript.pendingApproval}
                onDecide={handleApprovalDecision}
              />
            )}
            {transcript.pendingQuestion && (
              <AskUserCard
                request={transcript.pendingQuestion}
                onSubmit={handleSubmitQuestion}
              />
            )}
          </div>
        )}

        {/* Composer */}
        <div className="shrink-0 border-t border-[var(--border-subtle)]/70 bg-[var(--bg-canvas)]">
          <Composer
            sessionId={resolvedSessionId}
            draft={draft}
            onDraftChange={handleDraftChange}
            attachments={attachments}
            onAddFiles={handleAddFiles}
            onRemoveAttachment={handleRemoveAttachment}
            onOpenLightbox={setLightboxImage}
            pendingMessages={transcript.pendingMessages}
            onCancelPendingMessage={(id) => void handleCancelPending(id)}
            isRunning={transcript.isRunning}
            isSending={isSending}
            sendError={sendError}
            onDismissError={() => setSendError(null)}
            onSend={() => void handleSend()}
            onStop={() => void handleStop()}
          />
        </div>

        {/* Drag-and-drop overlay */}
        {isDragOver && (
          <div className="pointer-events-none absolute inset-0 z-30 flex items-center justify-center bg-[var(--bg-canvas)]/80 p-6 backdrop-blur-xs">
            <div className="flex flex-col items-center gap-2 rounded-2xl border-2 border-dashed border-[var(--accent)] bg-[var(--bg-surface)] px-10 py-8 text-center shadow-[var(--shadow-lg)]">
              <div className="flex h-11 w-11 items-center justify-center rounded-xl bg-[var(--accent-soft)] text-[var(--accent-text)]">
                <Upload className="h-5 w-5" />
              </div>
              <div className="text-[0.875rem] font-semibold text-[var(--text-primary)]">
                Drop files or images to attach
              </div>
              <div className="text-[0.75rem] text-[var(--text-muted)]">
                They will be uploaded when you send your message
              </div>
            </div>
          </div>
        )}
      </div>

      {/* Collapsible right-hand Subagent Inspector */}
      {inspectorOpen && (
        <SubagentInspector
          subagents={transcript.subagents}
          selectedToolCallId={selectedSubagentToolCallId}
          onSelectToolCallId={setSelectedSubagentToolCallId}
          onClose={() => setInspectorOpen(false)}
          spaceId={resolvedSpaceId}
          onOpenLightbox={setLightboxImage}
        />
      )}

      {/* Image Lightbox Modal */}
      <LightboxModal image={lightboxImage} onClose={() => setLightboxImage(null)} />
    </div>
  );
}
