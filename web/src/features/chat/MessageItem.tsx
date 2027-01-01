import { Check, Copy, File as FileIcon, GitFork, MessageCircleQuestion } from "lucide-react";
import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { ContentBlock, Message } from "../../api";
import { ActivityGroup } from "./ActivityGroup";
import { EventGroup } from "./EventCard";
import { MarkdownContent } from "./MarkdownContent";
import { formatBytes, formatTimestamp, formatTokenCount } from "./state";
import type { AskUserStatus, TimelineItem } from "./timeline";
import { PageCard } from "./ToolCallBlock";
import type { LightboxImage } from "./types";

const ACTION_BUTTON_CLASS =
  "inline-flex h-5 w-5 items-center justify-center rounded text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]";

function textOf(blocks: ContentBlock[]): string {
  return blocks
    .filter((b): b is Extract<ContentBlock, { type: "Text" }> => b.type === "Text")
    .map((b) => b.value.text)
    .join("\n\n")
    .trim();
}

function useCopy(text: string) {
  const [copied, setCopied] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(() => () => {
    if (timer.current) clearTimeout(timer.current);
  }, []);
  const copy = useCallback(async () => {
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
      setCopied(true);
      if (timer.current) clearTimeout(timer.current);
      timer.current = setTimeout(() => setCopied(false), 1400);
    } catch {
      // Ignore clipboard failures
    }
  }, [text]);
  return { copied, copy };
}

interface MessageActionsProps {
  text: string;
  copyLabel: string;
  forkMessageId?: string;
  onForkFromMessage?: (messageId: string) => void;
}

function MessageActions({ text, copyLabel, forkMessageId, onForkFromMessage }: MessageActionsProps) {
  const { copied, copy } = useCopy(text);
  return (
    <>
      {text && (
        <button
          type="button"
          onClick={() => void copy()}
          className={ACTION_BUTTON_CLASS}
          title={copyLabel}
          aria-label={copyLabel}
        >
          {copied ? (
            <Check className="h-3 w-3 text-[var(--status-running)]" />
          ) : (
            <Copy className="h-3 w-3" />
          )}
        </button>
      )}
      {forkMessageId && onForkFromMessage && (
        <button
          type="button"
          onClick={() => onForkFromMessage(forkMessageId)}
          className={ACTION_BUTTON_CLASS}
          title="Fork session from this message"
          aria-label="Fork session from this message"
        >
          <GitFork className="h-3 w-3" />
        </button>
      )}
    </>
  );
}

function ImageThumb({
  block,
  onOpenLightbox,
  className,
  alt,
}: {
  block: Extract<ContentBlock, { type: "Image" }>;
  onOpenLightbox: (img: LightboxImage) => void;
  className: string;
  alt: string;
}) {
  const src = `data:${block.value.mediaType};base64,${block.value.dataBase64}`;
  return (
    <button
      type="button"
      onClick={() =>
        onOpenLightbox({ src, filename: block.value.filename, mediaType: block.value.mediaType })
      }
      className="overflow-hidden rounded-lg border border-[var(--border-subtle)] transition-opacity hover:opacity-90"
    >
      <img src={src} alt={block.value.filename ?? alt} className={className} />
    </button>
  );
}

function FileChip({ block }: { block: Extract<ContentBlock, { type: "File" }> }) {
  return (
    <div className="inline-flex max-w-full items-center gap-1.5 rounded-md border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-2 py-1 text-[0.75rem] text-[var(--text-secondary)]">
      <FileIcon className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
      <span className="max-w-[11.25rem] truncate font-medium text-[var(--text-primary)]">
        {block.value.filename}
      </span>
      <span className="text-[0.65625rem] text-[var(--text-muted)]">
        {formatBytes(block.value.sizeBytes)}
      </span>
    </div>
  );
}

// ---- User ----

interface UserMessageItemProps {
  message: Message;
  isOptimistic?: boolean;
  canFork?: boolean;
  onForkFromMessage?: (messageId: string) => void;
  onOpenLightbox: (img: LightboxImage) => void;
}

export const UserMessageItem = memo(function UserMessageItem({
  message,
  isOptimistic = false,
  canFork = false,
  onForkFromMessage,
  onOpenLightbox,
}: UserMessageItemProps) {
  const plainText = useMemo(() => textOf(message.content), [message.content]);
  const timestamp = useMemo(() => formatTimestamp(message.createdAt), [message.createdAt]);
  const images = message.content.filter(
    (b): b is Extract<ContentBlock, { type: "Image" }> => b.type === "Image",
  );
  const files = message.content.filter(
    (b): b is Extract<ContentBlock, { type: "File" }> => b.type === "File",
  );
  const textBlocks = message.content.filter(
    (b): b is Extract<ContentBlock, { type: "Text" }> => b.type === "Text",
  );

  return (
    <article
      data-testid="user-message"
      className={`group flex justify-end px-4 py-2 ${isOptimistic ? "opacity-75" : ""}`}
    >
      <div className="flex min-w-0 max-w-[85%] flex-col items-end gap-1">
        <div className="min-w-0 max-w-full rounded-2xl rounded-tr-sm border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3.5 py-2.5 text-[0.84375rem] leading-[1.55] text-[var(--text-primary)] shadow-[var(--shadow-sm)]">
          {images.length > 0 && (
            <div className="mb-2 flex flex-wrap gap-2">
              {images.map((img) => (
                <ImageThumb
                  key={img.value.id}
                  block={img}
                  onOpenLightbox={onOpenLightbox}
                  className="max-h-48 max-w-[15rem] object-cover"
                  alt="Uploaded image"
                />
              ))}
            </div>
          )}
          {files.length > 0 && (
            <div className="mb-2 flex flex-wrap gap-1.5">
              {files.map((f) => (
                <FileChip key={f.value.id} block={f} />
              ))}
            </div>
          )}
          {textBlocks.map((tb, idx) => (
            <div key={idx} className="whitespace-pre-wrap break-words">
              {tb.value.text}
            </div>
          ))}
        </div>
        <div className="flex h-5 items-center gap-1 text-[0.6875rem] text-[var(--text-muted)]">
          <div className="flex items-center gap-1 opacity-0 transition-opacity group-hover:opacity-100 focus-within:opacity-100">
            <MessageActions
              text={plainText}
              copyLabel="Copy message"
              forkMessageId={canFork && !isOptimistic ? message.id : undefined}
              onForkFromMessage={onForkFromMessage}
            />
          </div>
          <span className="tabular-nums">{isOptimistic ? "Sending…" : timestamp}</span>
        </div>
      </div>
    </article>
  );
});

// ---- Assistant ----

interface AssistantTextItemProps {
  item: Extract<TimelineItem, { type: "assistant" }>;
  spaceId?: string;
  canFork?: boolean;
  onForkFromMessage?: (messageId: string) => void;
  onOpenLightbox: (img: LightboxImage) => void;
}

export const AssistantTextItem = memo(function AssistantTextItem({
  item,
  spaceId,
  canFork = false,
  onForkFromMessage,
  onOpenLightbox,
}: AssistantTextItemProps) {
  const { message, blocks, showMeta, streaming, pageIds } = item;
  const plainText = useMemo(() => textOf(blocks), [blocks]);
  const timestamp = useMemo(
    () => (message && showMeta ? formatTimestamp(message.createdAt) : ""),
    [message, showMeta],
  );
  const usage = showMeta ? message?.usage : undefined;

  return (
    <article
      data-testid="assistant-message"
      className="group px-4 py-1.5"
      aria-live={streaming ? "polite" : undefined}
    >
      <div className="min-w-0 space-y-1.5">
        {blocks.map((block, idx) => {
          switch (block.type) {
            case "Text":
              return <MarkdownContent key={idx} text={block.value.text} spaceId={spaceId} />;
            case "Image":
              return (
                <div key={block.value.id || idx} className="my-1.5">
                  <ImageThumb
                    block={block}
                    onOpenLightbox={onOpenLightbox}
                    className="max-h-72 max-w-full object-contain"
                    alt="Assistant image"
                  />
                </div>
              );
            case "File":
              return (
                <div key={block.value.id || idx}>
                  <FileChip block={block} />
                </div>
              );
            default:
              return null;
          }
        })}
        {pageIds.map((pid) => (
          <PageCard key={pid} card={{ pageId: pid }} spaceId={spaceId} />
        ))}
      </div>
      {!streaming && (showMeta || plainText) && (
        <div
          data-testid="assistant-meta"
          className="mt-0.5 flex h-5 items-center gap-1.5 text-[0.6875rem] text-[var(--text-muted)]"
        >
          {timestamp && <span className="tabular-nums opacity-70">{timestamp}</span>}
          <div className="flex items-center gap-1 opacity-0 transition-opacity group-hover:opacity-100 focus-within:opacity-100">
            {usage && (
              <span className="mr-1 font-mono text-[0.65625rem] tabular-nums">
                {formatTokenCount(usage.inputTokens)} in · {formatTokenCount(usage.outputTokens)} out
              </span>
            )}
            <MessageActions
              text={plainText}
              copyLabel="Copy response"
              forkMessageId={canFork && showMeta ? message?.id : undefined}
              onForkFromMessage={onForkFromMessage}
            />
          </div>
        </div>
      )}
    </article>
  );
});

// ---- System notice / ask_user record ----

function SystemNotice({ text }: { text: string }) {
  return (
    <div className="my-3 flex items-center justify-center px-4">
      <div className="max-w-xl rounded-full border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3.5 py-1 text-center text-[0.71875rem] text-[var(--text-muted)]">
        {text}
      </div>
    </div>
  );
}

function AskUserRecord({ prompt, status }: { prompt: string; status: AskUserStatus }) {
  return (
    <div className="px-4 py-1.5" data-testid="ask-user-record">
      <div className="rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)]/60 px-2.5 py-1.5 text-[0.75rem]">
        <div className="flex min-w-0 items-start gap-2">
          <MessageCircleQuestion className="mt-0.5 h-3.5 w-3.5 shrink-0 text-[var(--accent-text)]" />
          <span className="min-w-0 break-words text-[var(--text-primary)]">{prompt}</span>
        </div>
        <div className="mt-0.5 pl-5.5 text-[0.71875rem] text-[var(--text-muted)]">
          {status.kind === "answered" ? (
            <span className="break-words">
              Answered: <span className="text-[var(--text-secondary)]">{status.answer}</span>
            </span>
          ) : status.kind === "pending" ? (
            "Waiting for your answer…"
          ) : (
            "Declined"
          )}
        </div>
      </div>
    </div>
  );
}

// ---- Dispatcher ----

interface TimelineItemViewProps {
  item: TimelineItem;
  spaceId?: string;
  canFork?: boolean;
  onForkFromMessage?: (messageId: string) => void;
  onInspectSubagent?: (toolCallId: string) => void;
  onOpenLightbox: (img: LightboxImage) => void;
}

export const TimelineItemView = memo(function TimelineItemView({
  item,
  spaceId,
  canFork = false,
  onForkFromMessage,
  onInspectSubagent,
  onOpenLightbox,
}: TimelineItemViewProps) {
  switch (item.type) {
    case "user":
      return (
        <UserMessageItem
          message={item.message}
          isOptimistic={item.optimistic}
          canFork={canFork}
          onForkFromMessage={onForkFromMessage}
          onOpenLightbox={onOpenLightbox}
        />
      );
    case "events":
      return <EventGroup events={item.events} spaceId={spaceId} />;
    case "system":
      return <SystemNotice text={item.text} />;
    case "activity":
      return (
        <ActivityGroup
          entries={item.entries}
          inProgress={item.inProgress}
          liveStatus={item.liveStatus}
          pageCards={item.pageCards}
          spaceId={spaceId}
          onInspectSubagent={onInspectSubagent}
          onOpenLightbox={onOpenLightbox}
        />
      );
    case "askUser":
      return <AskUserRecord prompt={item.prompt} status={item.status} />;
    case "assistant":
      return (
        <AssistantTextItem
          item={item}
          spaceId={spaceId}
          canFork={canFork}
          onForkFromMessage={onForkFromMessage}
          onOpenLightbox={onOpenLightbox}
        />
      );
  }
});
