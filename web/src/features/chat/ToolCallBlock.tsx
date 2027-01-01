import {
  AlertCircle,
  ArrowUpRight,
  Bot,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  FileText,
  Loader2,
  Wrench,
} from "lucide-react";
import { memo, useMemo, useState } from "react";
import type { ContentBlock, ToolCall, ToolResult } from "../../api";
import { useRouter } from "../../state";
import {
  extractPageCardFromTool,
  formatToolDisplayName,
  isSubagentToolName,
  summarizeToolArgs,
} from "./state";
import type { LightboxImage, PageCardRef } from "./types";

interface ToolCallBlockProps {
  call: ToolCall;
  result?: ToolResult;
  isRunning?: boolean;
  durationMs?: number;
  spaceId?: string;
  /** Render the page card inline; activity groups show their cards below the group instead. */
  showPageCard?: boolean;
  onInspectSubagent?: (toolCallId: string) => void;
  onOpenLightbox?: (img: LightboxImage) => void;
}

export function PageCard({
  card,
  spaceId,
}: {
  card: PageCardRef;
  spaceId?: string;
}) {
  const { navigate } = useRouter();

  return (
    <button
      type="button"
      onClick={() => navigate({ kind: "page", pageId: card.pageId, spaceId })}
      className="group my-2 flex w-full items-center gap-3 rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-3.5 py-2.5 text-left shadow-[var(--shadow-sm)] transition-all hover:border-[var(--accent)]/50 hover:bg-[var(--bg-surface-elevated)]"
    >
      <div className="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg bg-[var(--accent-soft)] text-[var(--accent-text)]">
        <FileText className="h-4.5 w-4.5" />
      </div>
      <div className="min-w-0 flex-1">
        <div className="flex items-center gap-1.5">
          <span className="truncate text-[0.8125rem] font-semibold text-[var(--text-primary)]">
            {card.title || `Interactive Page`}
          </span>
          <span className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 font-mono text-[0.625rem] text-[var(--text-muted)]">
            page
          </span>
        </div>
        {card.summary ? (
          <p className="mt-0.5 truncate text-[0.75rem] text-[var(--text-secondary)]">
            {card.summary}
          </p>
        ) : (
          <p className="mt-0.5 truncate font-mono text-[0.6875rem] text-[var(--text-muted)]">
            /pages/{card.pageId}
          </p>
        )}
      </div>
      <ArrowUpRight className="h-4 w-4 shrink-0 text-[var(--text-muted)] transition-transform group-hover:translate-x-0.5 group-hover:-translate-y-0.5 group-hover:text-[var(--accent-text)]" />
    </button>
  );
}

function renderResultText(blocks: ContentBlock[]): string {
  const parts: string[] = [];
  for (const block of blocks) {
    if (block.type === "Text") {
      parts.push(block.value.text);
    } else if (block.type === "File") {
      parts.push(`[File: ${block.value.filename}]`);
    } else if (block.type === "Image") {
      parts.push(`[Image: ${block.value.filename ?? block.value.mediaType}]`);
    }
  }
  return parts.join("\n").trim();
}

export const ToolCallBlock = memo(function ToolCallBlock({
  call,
  result,
  isRunning = false,
  durationMs,
  spaceId,
  showPageCard = true,
  onInspectSubagent,
  onOpenLightbox,
}: ToolCallBlockProps) {
  const [open, setOpen] = useState(false);

  const displayName = formatToolDisplayName(call.name);
  const summary = useMemo(() => summarizeToolArgs(call.name, call.arguments), [call.name, call.arguments]);
  const pageCard = useMemo(() => extractPageCardFromTool(call, result), [call, result]);
  const isSubagent = isSubagentToolName(call.name);

  const isError = Boolean(result?.isError);
  const isPending = !result && isRunning;

  const resultText = useMemo(
    () => (result ? renderResultText(result.content) : ""),
    [result],
  );

  const resultImages = useMemo(
    () =>
      result
        ? result.content.filter(
            (b): b is Extract<ContentBlock, { type: "Image" }> => b.type === "Image",
          )
        : [],
    [result],
  );

  const formattedArgs = useMemo(() => {
    if (call.arguments == null) return "";
    if (typeof call.arguments === "string") return call.arguments;
    try {
      return JSON.stringify(call.arguments, null, 2);
    } catch {
      return String(call.arguments);
    }
  }, [call.arguments]);

  return (
    <div className="my-1.5">
      <div
        className={`overflow-hidden rounded-lg border transition-colors ${
          isError
            ? "border-[var(--status-danger-border)] bg-[var(--status-danger-bg)]/40"
            : "border-[var(--border-subtle)] bg-[var(--bg-rail-space)]/70"
        }`}
      >
        <div className="flex items-center gap-1.5 px-2.5 py-1.5 text-[0.75rem]">
          <button
            type="button"
            onClick={() => setOpen((v) => !v)}
            className="flex min-w-0 flex-1 items-center gap-2 text-left"
            aria-expanded={open}
          >
            {open ? (
              <ChevronDown className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
            ) : (
              <ChevronRight className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
            )}

            {isPending ? (
              <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin text-[var(--accent)]" />
            ) : isError ? (
              <AlertCircle className="h-3.5 w-3.5 shrink-0 text-[var(--status-danger)]" />
            ) : result ? (
              <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-[var(--status-running)]" />
            ) : (
              <Wrench className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
            )}

            <span className="shrink-0 font-mono text-[0.75rem] font-medium text-[var(--text-primary)]">
              {displayName}
            </span>

            {summary && (
              <span className="truncate font-mono text-[0.71875rem] text-[var(--text-muted)]">
                {summary}
              </span>
            )}
          </button>

          {durationMs != null && durationMs >= 100 && (
            <span className="shrink-0 font-mono text-[0.65625rem] tabular-nums text-[var(--text-muted)]">
              {durationMs >= 1000 ? `${(durationMs / 1000).toFixed(1)}s` : `${durationMs}ms`}
            </span>
          )}

          {isSubagent && onInspectSubagent && (
            <button
              type="button"
              onClick={() => onInspectSubagent(call.id)}
              className="inline-flex shrink-0 items-center gap-1 rounded-md border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-2 py-0.5 text-[0.6875rem] font-medium text-[var(--accent-text)] transition-colors hover:bg-[var(--accent-soft)]"
            >
              <Bot className="h-3 w-3" />
              <span>Inspect</span>
            </button>
          )}
        </div>

        {open && (
          <div className="space-y-2 border-t border-[var(--border-subtle)] px-3 py-2 text-[0.75rem]">
            {formattedArgs && (
              <div>
                <div className="mb-1 text-[0.65625rem] font-semibold uppercase tracking-wider text-[var(--text-muted)]">
                  Arguments
                </div>
                <pre className="m-0 max-h-56 overflow-auto rounded-md border border-[var(--border-subtle)] bg-[var(--bg-canvas)] p-2 font-mono text-[0.71875rem] leading-[1.5] text-[var(--text-secondary)]">
                  {formattedArgs}
                </pre>
              </div>
            )}

            {result && (
              <div>
                <div
                  className={`mb-1 text-[0.65625rem] font-semibold uppercase tracking-wider ${
                    isError ? "text-[var(--status-danger-text)]" : "text-[var(--text-muted)]"
                  }`}
                >
                  {isError ? "Error" : "Result"}
                </div>
                {resultText ? (
                  <pre
                    className={`m-0 max-h-72 overflow-auto rounded-md border p-2 font-mono text-[0.71875rem] leading-[1.5] whitespace-pre-wrap break-words ${
                      isError
                        ? "border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] text-[var(--status-danger-text)]"
                        : "border-[var(--border-subtle)] bg-[var(--bg-canvas)] text-[var(--text-primary)]"
                    }`}
                  >
                    {resultText}
                  </pre>
                ) : (
                  <div className="text-[0.71875rem] italic text-[var(--text-muted)]">(empty output)</div>
                )}

                {resultImages.length > 0 && (
                  <div className="mt-2 flex flex-wrap gap-2">
                    {resultImages.map((imgBlock) => {
                      const src = `data:${imgBlock.value.mediaType};base64,${imgBlock.value.dataBase64}`;
                      return (
                        <button
                          key={imgBlock.value.id}
                          type="button"
                          onClick={() =>
                            onOpenLightbox?.({
                              src,
                              filename: imgBlock.value.filename,
                              mediaType: imgBlock.value.mediaType,
                            })
                          }
                          className="overflow-hidden rounded-lg border border-[var(--border-subtle)] transition-opacity hover:opacity-90"
                        >
                          <img
                            src={src}
                            alt={imgBlock.value.filename ?? "Tool output image"}
                            className="h-24 w-auto max-w-[12.5rem] object-cover"
                          />
                        </button>
                      );
                    })}
                  </div>
                )}
              </div>
            )}
          </div>
        )}
      </div>

      {showPageCard && pageCard && <PageCard card={pageCard} spaceId={spaceId} />}
    </div>
  );
});
