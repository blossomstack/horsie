import { useEffect, useState } from "react";
import {
  ArrowRight,
  ChevronDown,
  ChevronUp,
  Download,
  FileText,
  GitBranch,
  Sparkles,
} from "lucide-react";
import type { Bot } from "../../api";
import type { CommsAttachment, CommsFeedItem } from "../../api/comms";
import {
  bodyNeedsClamp,
  clampBodyPreview,
  formatAttachmentSize,
  formatRelativeTimestamp,
  isAutoRoutedItem,
  isSafeImageAttachment,
  isSystemNoticeItem,
  isUserSender,
  recipientPillLabel,
  senderDisplayIcon,
  senderDisplayName,
  shouldShowRecipient,
} from "./commsUtils";
import type { LightboxImage } from "./ImageLightbox";
import { MarkdownContent } from "../chat/MarkdownContent";

interface CommsMessageBubbleProps {
  item: CommsFeedItem;
  botsBySpace: Record<string, Bot>;
  expanded: boolean;
  onToggleExpand: (itemId: string) => void;
  onSelectThread: (threadId: string) => void;
  onJumpToSpace: (spaceId: string, sessionId?: string) => void;
  onOpenImage: (image: LightboxImage) => void;
}

function SenderAvatar({
  item,
  bot,
}: {
  item: CommsFeedItem;
  bot?: Bot;
}) {
  const [imgFailed, setImgFailed] = useState(false);
  const src =
    item.senderAvatarUrl ||
    bot?.avatarUrl ||
    (bot?.hasAvatar ? `/api/v1/bots/${encodeURIComponent(bot.id)}/avatar` : undefined);

  useEffect(() => {
    setImgFailed(false);
  }, [src]);

  if (src && !imgFailed) {
    return (
      <img
        src={src}
        alt={senderDisplayName(item)}
        width={30}
        height={30}
        onError={() => setImgFailed(true)}
        className="h-[1.875rem] w-[1.875rem] shrink-0 rounded-full object-cover ring-1 ring-[var(--border-subtle)]"
      />
    );
  }

  return (
    <span
      aria-hidden="true"
      className="inline-flex h-[1.875rem] w-[1.875rem] shrink-0 items-center justify-center rounded-full bg-[var(--bg-active)] text-[0.9375rem] ring-1 ring-[var(--border-subtle)] select-none"
    >
      {senderDisplayIcon(item)}
    </span>
  );
}

function AttachmentList({
  attachments,
  onOpenImage,
}: {
  attachments: CommsAttachment[];
  onOpenImage: (image: LightboxImage) => void;
}) {
  if (attachments.length === 0) return null;

  const images = attachments.filter(isSafeImageAttachment);
  const files = attachments.filter((att) => !isSafeImageAttachment(att));

  return (
    <div className="mt-2.5 flex flex-col gap-2">
      {images.length > 0 && (
        <div className="flex flex-wrap gap-2">
          {images.map((att) => (
            <button
              key={att.id}
              type="button"
              onClick={() =>
                onOpenImage({
                  url: att.url,
                  filename: att.filename,
                  sizeBytes: att.sizeBytes,
                })
              }
              title={`Preview ${att.filename}`}
              className="group relative overflow-hidden rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)] transition-transform hover:scale-[1.01] focus-visible:ring-2 focus-visible:ring-[var(--accent)]"
            >
              <img
                src={att.url}
                alt={att.filename}
                loading="lazy"
                className="max-h-48 max-w-[16.25rem] object-cover"
              />
              <span className="absolute inset-x-0 bottom-0 truncate bg-black/60 px-2 py-0.5 text-left text-[0.6875rem] text-white opacity-0 transition-opacity group-hover:opacity-100">
                {att.filename}
              </span>
            </button>
          ))}
        </div>
      )}

      {files.length > 0 && (
        <div className="flex flex-wrap gap-1.5">
          {files.map((att) => (
            <a
              key={att.id}
              href={att.url}
              download={att.filename}
              className="inline-flex max-w-[17.5rem] items-center gap-1.5 rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-2.5 py-1.5 text-[0.75rem] text-[var(--text-primary)] transition-colors hover:border-[var(--border-strong)] hover:bg-[var(--bg-hover)]"
            >
              <FileText className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
              <span className="truncate font-medium">{att.filename}</span>
              <span className="shrink-0 text-[0.6875rem] text-[var(--text-muted)] tabular-nums">
                {formatAttachmentSize(att.sizeBytes)}
              </span>
              <Download className="h-3 w-3 shrink-0 text-[var(--text-muted)]" />
            </a>
          ))}
        </div>
      )}
    </div>
  );
}

export function CommsMessageBubble({
  item,
  botsBySpace,
  expanded,
  onToggleExpand,
  onSelectThread,
  onJumpToSpace,
  onOpenImage,
}: CommsMessageBubbleProps) {
  if (isSystemNoticeItem(item)) {
    const label = item.body.trim() || item.subject?.trim() || "System notice";
    return (
      <div className="my-2 flex items-center gap-3 px-2" role="status">
        <div className="h-px flex-1 bg-[var(--border-subtle)]" />
        <span className="inline-flex max-w-[80%] items-center gap-1.5 rounded-full border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3 py-0.5 text-[0.71875rem] text-[var(--text-muted)]">
          <span className="truncate">{label}</span>
          {item.createdAt && (
            <span className="shrink-0 opacity-75">· {formatRelativeTimestamp(item.createdAt)}</span>
          )}
        </span>
        <div className="h-px flex-1 bg-[var(--border-subtle)]" />
      </div>
    );
  }

  const isUser = isUserSender(item);
  const showRecipient = shouldShowRecipient(item);
  const autoRouted = isAutoRoutedItem(item);
  const needsClamp = bodyNeedsClamp(item.body);
  const displayBody = needsClamp && !expanded ? clampBodyPreview(item.body) : item.body;
  const senderBot = item.senderSpaceId ? botsBySpace[item.senderSpaceId] : undefined;
  const canJumpRecipient = Boolean(item.recipientSpaceId);
  const canJumpSender = !isUser && Boolean(item.senderSpaceId);
  const attachments = item.attachments ?? [];

  const recipientControl = showRecipient ? (
    <span className="inline-flex items-center gap-1">
      <ArrowRight className="h-3 w-3 shrink-0 text-[var(--text-muted)]" />
      {canJumpRecipient ? (
        <button
          type="button"
          onClick={() => onJumpToSpace(item.recipientSpaceId!, item.recipientSessionId)}
          className="cursor-pointer rounded font-semibold text-[var(--accent-text)] transition-colors hover:underline"
          title={`Open ${recipientPillLabel(item)}`}
        >
          {recipientPillLabel(item)}
        </button>
      ) : (
        <span className="font-semibold text-[var(--accent-text)]">
          {recipientPillLabel(item)}
        </span>
      )}
    </span>
  ) : null;

  if (isUser) {
    // No visible "You → @target" line on the user's own bubbles (only auto-routed ones show
    // where Horsie sent them); the target stays in the accessible name.
    const ariaLabel = item.recipientAlias.trim()
      ? `Your message to ${recipientPillLabel(item)}`
      : "Your message";
    return (
      <div role="group" aria-label={ariaLabel} className="flex justify-end px-1">
        <div className="flex max-w-[82%] flex-col items-end gap-1 sm:max-w-[74%]">
          {(recipientControl || autoRouted || item.createdAt) && (
            <div className="flex flex-wrap items-center justify-end gap-1.5 text-[0.71875rem] text-[var(--text-muted)]">
              {recipientControl}
              {autoRouted && (
                <span
                  className="inline-flex items-center gap-1 rounded-full border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-1.5 py-0.5 text-[0.65625rem] font-medium text-[var(--text-secondary)]"
                  title="Automatically routed by Horsie"
                >
                  <Sparkles className="h-2.5 w-2.5 text-[var(--accent-text)]" />
                  Auto-routed
                </span>
              )}
              {item.createdAt && (
                <span className="tabular-nums">{formatRelativeTimestamp(item.createdAt)}</span>
              )}
            </div>
          )}

          <div className="w-full rounded-2xl rounded-tr-sm border border-[var(--accent)]/25 bg-[var(--accent-soft)] px-3.5 py-2.5 text-[0.84375rem] leading-relaxed text-[var(--text-primary)] shadow-[var(--shadow-sm)]">
            {displayBody && (
              <p className="m-0 whitespace-pre-wrap break-words">{displayBody}</p>
            )}
            <AttachmentList attachments={attachments} onOpenImage={onOpenImage} />
            {needsClamp && (
              <button
                type="button"
                onClick={() => onToggleExpand(item.id)}
                className="mt-1.5 inline-flex items-center gap-1 text-[0.75rem] font-medium text-[var(--accent-text)] hover:underline"
              >
                {expanded ? (
                  <>
                    Show less <ChevronUp className="h-3.5 w-3.5" />
                  </>
                ) : (
                  <>
                    Show more <ChevronDown className="h-3.5 w-3.5" />
                  </>
                )}
              </button>
            )}
          </div>
        </div>
      </div>
    );
  }

  return (
    <div className="flex items-start gap-2.5 px-1">
      {canJumpSender ? (
        <button
          type="button"
          onClick={() => onJumpToSpace(item.senderSpaceId!)}
          title={`Open ${senderDisplayName(item)}`}
          className="mt-0.5 shrink-0 cursor-pointer rounded-full transition-opacity hover:opacity-85"
        >
          <SenderAvatar item={item} bot={senderBot} />
        </button>
      ) : (
        <div className="mt-0.5 shrink-0">
          <SenderAvatar item={item} bot={senderBot} />
        </div>
      )}

      <div className="min-w-0 max-w-[82%] flex-1 sm:max-w-[76%]">
        <div className="mb-1 flex flex-wrap items-center gap-1.5 text-[0.71875rem] text-[var(--text-muted)]">
          {canJumpSender ? (
            <button
              type="button"
              onClick={() => onJumpToSpace(item.senderSpaceId!)}
              className="cursor-pointer font-semibold text-[var(--text-primary)] hover:text-[var(--accent-text)] hover:underline"
            >
              {senderDisplayName(item)}
            </button>
          ) : (
            <span className="font-semibold text-[var(--text-primary)]">
              {senderDisplayName(item)}
            </span>
          )}

          {recipientControl}

          {item.kind && (
            <span className="rounded-full bg-[var(--bg-active)] px-1.5 py-0.5 text-[0.65625rem] font-medium capitalize text-[var(--text-secondary)]">
              {item.kind}
            </span>
          )}

          {autoRouted && (
            <span className="inline-flex items-center gap-1 rounded-full border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-1.5 py-0.5 text-[0.65625rem] font-medium text-[var(--text-secondary)]">
              <Sparkles className="h-2.5 w-2.5 text-[var(--accent-text)]" />
              Auto-routed
            </span>
          )}

          {item.threadId && (
            <button
              type="button"
              onClick={() => onSelectThread(item.threadId!)}
              title={`Filter by thread ${item.threadId}`}
              className="inline-flex cursor-pointer items-center gap-1 rounded-full border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-1.5 py-0.5 text-[0.65625rem] text-[var(--text-muted)] transition-colors hover:border-[var(--border-strong)] hover:text-[var(--text-primary)]"
            >
              <GitBranch className="h-2.5 w-2.5" />
              <span className="font-mono">{item.threadId.slice(0, 8)}</span>
            </button>
          )}

          {item.createdAt && (
            <span className="tabular-nums">{formatRelativeTimestamp(item.createdAt)}</span>
          )}
        </div>

        <div className="rounded-2xl rounded-tl-sm border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)] px-3.5 py-2.5 text-[0.84375rem] leading-relaxed text-[var(--text-primary)] shadow-[var(--shadow-sm)]">
          {item.subject && (
            <div className="mb-1 text-[0.78125rem] font-semibold text-[var(--text-primary)]">
              {item.subject}
            </div>
          )}
          {displayBody && (
            <MarkdownContent text={displayBody} spaceId={item.senderSpaceId} />
          )}
          <AttachmentList attachments={attachments} onOpenImage={onOpenImage} />
          {needsClamp && (
            <button
              type="button"
              onClick={() => onToggleExpand(item.id)}
              className="mt-1.5 inline-flex items-center gap-1 text-[0.75rem] font-medium text-[var(--accent-text)] hover:underline"
            >
              {expanded ? (
                <>
                  Show less <ChevronUp className="h-3.5 w-3.5" />
                </>
              ) : (
                <>
                  Show more <ChevronDown className="h-3.5 w-3.5" />
                </>
              )}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
