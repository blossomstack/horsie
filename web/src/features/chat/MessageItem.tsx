import {
  Check,
  Copy,
  File as FileIcon,
  GitFork,
  Sparkles,
  User,
} from "lucide-react";
import { memo, useCallback, useMemo, useState } from "react";
import type { Bot, ContentBlock, Message, ToolResult } from "../../api";
import { BotAvatar } from "../../components";
import { MarkdownContent } from "./MarkdownContent";
import {
  extractPageIdsFromText,
  formatBytes,
  formatTimestamp,
  formatTokenCount,
} from "./state";
import { ThinkingBlock } from "./ThinkingBlock";
import { PageCard, ToolCallBlock } from "./ToolCallBlock";
import type { LightboxImage } from "./types";

interface MessageItemProps {
  message: Message;
  toolResultsByCallId: Map<string, ToolResult>;
  isOptimistic?: boolean;
  spaceId?: string;
  bot?: Bot;
  assistantLabel: string;
  canFork?: boolean;
  onForkFromMessage?: (messageId: string) => void;
  onInspectSubagent?: (toolCallId: string) => void;
  onOpenLightbox: (img: LightboxImage) => void;
}

function getMessagePlainText(content: ContentBlock[]): string {
  return content
    .filter((b): b is Extract<ContentBlock, { type: "Text" }> => b.type === "Text")
    .map((b) => b.value.text)
    .join("\n\n")
    .trim();
}

export const MessageItem = memo(function MessageItem({
  message,
  toolResultsByCallId,
  isOptimistic = false,
  spaceId,
  bot,
  assistantLabel,
  canFork = false,
  onForkFromMessage,
  onInspectSubagent,
  onOpenLightbox,
}: MessageItemProps) {
  const [copied, setCopied] = useState(false);

  const plainText = useMemo(() => getMessagePlainText(message.content), [message.content]);
  const timestamp = useMemo(() => formatTimestamp(message.createdAt), [message.createdAt]);

  const handleCopy = useCallback(async () => {
    if (!plainText) return;
    try {
      await navigator.clipboard.writeText(plainText);
      setCopied(true);
      setTimeout(() => setCopied(false), 1400);
    } catch {
      // Ignore clipboard failures
    }
  }, [plainText]);

  // Tool role messages are paired inline into their parent Assistant ToolCall blocks.
  if (message.role === "Tool") {
    return null;
  }

  // System / compaction notice
  if (message.role === "System") {
    if (!plainText) return null;
    return (
      <div className="my-3 flex items-center justify-center px-4">
        <div className="max-w-xl rounded-full border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3.5 py-1 text-center text-[0.71875rem] text-[var(--text-muted)]">
          {plainText}
        </div>
      </div>
    );
  }

  // User message
  if (message.role === "User") {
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
        className={`group flex justify-end px-4 py-2 ${isOptimistic ? "opacity-75" : ""}`}
      >
        <div className="flex max-w-[85%] flex-col items-end gap-1.5">
          <div className="flex items-center gap-2 text-[0.6875rem] text-[var(--text-muted)]">
            <div className="flex items-center gap-1 opacity-0 transition-opacity group-hover:opacity-100">
              {plainText && (
                <button
                  type="button"
                  onClick={() => void handleCopy()}
                  className="inline-flex h-5 w-5 items-center justify-center rounded text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                  title="Copy message"
                  aria-label="Copy message"
                >
                  {copied ? (
                    <Check className="h-3 w-3 text-[var(--status-running)]" />
                  ) : (
                    <Copy className="h-3 w-3" />
                  )}
                </button>
              )}
              {canFork && onForkFromMessage && !isOptimistic && (
                <button
                  type="button"
                  onClick={() => onForkFromMessage(message.id)}
                  className="inline-flex h-5 w-5 items-center justify-center rounded text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                  title="Fork session from this message"
                  aria-label="Fork session from this message"
                >
                  <GitFork className="h-3 w-3" />
                </button>
              )}
            </div>
            <span>{isOptimistic ? "Sending…" : timestamp}</span>
            <span className="inline-flex h-5 w-5 items-center justify-center rounded-full bg-[var(--bg-kbd)] text-[var(--text-secondary)]">
              <User className="h-3 w-3" />
            </span>
          </div>

          <div className="rounded-2xl rounded-tr-sm border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3.5 py-2.5 text-[0.84375rem] leading-[1.55] text-[var(--text-primary)] shadow-[var(--shadow-sm)]">
            {images.length > 0 && (
              <div className="mb-2 flex flex-wrap gap-2">
                {images.map((img) => {
                  const src = `data:${img.value.mediaType};base64,${img.value.dataBase64}`;
                  return (
                    <button
                      key={img.value.id}
                      type="button"
                      onClick={() =>
                        onOpenLightbox({
                          src,
                          filename: img.value.filename,
                          mediaType: img.value.mediaType,
                        })
                      }
                      className="overflow-hidden rounded-lg border border-[var(--border-subtle)] transition-opacity hover:opacity-90"
                    >
                      <img
                        src={src}
                        alt={img.value.filename ?? "Uploaded image"}
                        className="max-h-48 max-w-[15rem] object-cover"
                      />
                    </button>
                  );
                })}
              </div>
            )}

            {files.length > 0 && (
              <div className="mb-2 flex flex-wrap gap-1.5">
                {files.map((f) => (
                  <div
                    key={f.value.id}
                    className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-2 py-1 text-[0.75rem] text-[var(--text-secondary)]"
                  >
                    <FileIcon className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
                    <span className="max-w-[11.25rem] truncate font-medium text-[var(--text-primary)]">
                      {f.value.filename}
                    </span>
                    <span className="text-[0.65625rem] text-[var(--text-muted)]">
                      {formatBytes(f.value.sizeBytes)}
                    </span>
                  </div>
                ))}
              </div>
            )}

            {textBlocks.map((tb, idx) => (
              <div
                key={idx}
                className="whitespace-pre-wrap break-words"
              >
                {tb.value.text}
              </div>
            ))}
          </div>
        </div>
      </article>
    );
  }

  // Assistant message
  // Collect page IDs referenced in text blocks that weren't already rendered via a horsie_page tool call
  const toolPageIds = new Set<string>();
  const textPageIds: string[] = [];
  for (const b of message.content) {
    if (b.type === "ToolCall" && b.value.name.includes("page")) {
      const args = (b.value.arguments ?? {}) as Record<string, unknown>;
      if (typeof args.page_id === "string") toolPageIds.add(args.page_id);
    }
  }
  for (const b of message.content) {
    if (b.type === "Text") {
      for (const id of extractPageIdsFromText(b.value.text)) {
        if (!toolPageIds.has(id) && !textPageIds.includes(id)) {
          textPageIds.push(id);
        }
      }
    }
  }

  return (
    <article className="group px-4 py-3">
      <div className="flex items-start gap-3">
        {/* Avatar */}
        <div className="mt-0.5 shrink-0">
          {bot ? (
            <BotAvatar bot={bot} size={24} />
          ) : (
            <div className="flex h-6 w-6 items-center justify-center rounded-md bg-[var(--accent-soft)] text-[var(--accent-text)]">
              <Sparkles className="h-3.5 w-3.5" />
            </div>
          )}
        </div>

        {/* Body */}
        <div className="min-w-0 flex-1">
          {/* Meta row */}
          <div className="mb-1 flex items-center gap-2 text-[0.71875rem]">
            <span className="font-semibold text-[var(--text-primary)]">{assistantLabel}</span>
            {timestamp && <span className="text-[var(--text-muted)]">{timestamp}</span>}
            {message.usage && (
              <span className="hidden font-mono text-[0.65625rem] tabular-nums text-[var(--text-muted)] group-hover:inline">
                {formatTokenCount(message.usage.inputTokens)} in ·{" "}
                {formatTokenCount(message.usage.outputTokens)} out
              </span>
            )}
            <div className="ml-auto flex items-center gap-1 opacity-0 transition-opacity group-hover:opacity-100">
              {plainText && (
                <button
                  type="button"
                  onClick={() => void handleCopy()}
                  className="inline-flex h-5 w-5 items-center justify-center rounded text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                  title="Copy response"
                  aria-label="Copy response"
                >
                  {copied ? (
                    <Check className="h-3 w-3 text-[var(--status-running)]" />
                  ) : (
                    <Copy className="h-3 w-3" />
                  )}
                </button>
              )}
              {canFork && onForkFromMessage && (
                <button
                  type="button"
                  onClick={() => onForkFromMessage(message.id)}
                  className="inline-flex h-5 w-5 items-center justify-center rounded text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                  title="Fork session from this message"
                  aria-label="Fork session from this message"
                >
                  <GitFork className="h-3 w-3" />
                </button>
              )}
            </div>
          </div>

          {/* Content blocks */}
          <div className="space-y-1.5">
            {message.content.map((block, idx) => {
              switch (block.type) {
                case "Thinking":
                  return <ThinkingBlock key={idx} text={block.value.text} />;
                case "Text":
                  if (!block.value.text.trim()) return null;
                  return (
                    <MarkdownContent
                      key={idx}
                      text={block.value.text}
                      spaceId={spaceId}
                    />
                  );
                case "ToolCall":
                  return (
                    <ToolCallBlock
                      key={block.value.id || idx}
                      call={block.value}
                      result={toolResultsByCallId.get(block.value.id)}
                      spaceId={spaceId}
                      onInspectSubagent={onInspectSubagent}
                      onOpenLightbox={onOpenLightbox}
                    />
                  );
                case "Image": {
                  const src = `data:${block.value.mediaType};base64,${block.value.dataBase64}`;
                  return (
                    <button
                      key={block.value.id || idx}
                      type="button"
                      onClick={() =>
                        onOpenLightbox({
                          src,
                          filename: block.value.filename,
                          mediaType: block.value.mediaType,
                        })
                      }
                      className="my-1.5 block overflow-hidden rounded-lg border border-[var(--border-subtle)] transition-opacity hover:opacity-90"
                    >
                      <img
                        src={src}
                        alt={block.value.filename ?? "Assistant image"}
                        className="max-h-72 max-w-full object-contain"
                      />
                    </button>
                  );
                }
                case "File":
                  return (
                    <div
                      key={block.value.id || idx}
                      className="inline-flex items-center gap-1.5 rounded-md border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-2.5 py-1 text-[0.75rem] text-[var(--text-secondary)]"
                    >
                      <FileIcon className="h-3.5 w-3.5 text-[var(--text-muted)]" />
                      <span className="font-medium text-[var(--text-primary)]">
                        {block.value.filename}
                      </span>
                      <span className="text-[0.65625rem] text-[var(--text-muted)]">
                        {formatBytes(block.value.sizeBytes)}
                      </span>
                    </div>
                  );
                default:
                  return null;
              }
            })}

            {textPageIds.map((pid) => (
              <PageCard key={pid} card={{ pageId: pid }} spaceId={spaceId} />
            ))}
          </div>
        </div>
      </div>
    </article>
  );
});
