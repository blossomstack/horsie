import { Brain, ChevronDown, ChevronRight } from "lucide-react";
import { memo, useState } from "react";

interface ThinkingBlockProps {
  text: string;
  isStreaming?: boolean;
  defaultOpen?: boolean;
}

export const ThinkingBlock = memo(function ThinkingBlock({
  text,
  isStreaming = false,
  defaultOpen = false,
}: ThinkingBlockProps) {
  const [open, setOpen] = useState(defaultOpen);
  const trimmed = text.trim();
  if (!trimmed && !isStreaming) return null;

  const wordCount = trimmed ? trimmed.split(/\s+/).length : 0;

  return (
    <div className="my-2 overflow-hidden rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)]/70">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        className="flex w-full items-center gap-2 px-2.5 py-1.5 text-left text-[0.75rem] text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
        aria-expanded={open}
      >
        {open ? (
          <ChevronDown className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
        ) : (
          <ChevronRight className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
        )}
        <Brain
          className={`h-3.5 w-3.5 shrink-0 ${
            isStreaming ? "animate-pulse text-[var(--accent)]" : "text-[var(--text-muted)]"
          }`}
        />
        <span className="font-medium">
          {isStreaming ? "Thinking…" : "Thought process"}
        </span>
        {wordCount > 0 && (
          <span className="ml-auto text-[0.6875rem] tabular-nums text-[var(--text-muted)]">
            {wordCount} {wordCount === 1 ? "word" : "words"}
          </span>
        )}
      </button>
      {open && (
        <div className="max-h-72 overflow-y-auto border-t border-[var(--border-subtle)] px-3 py-2 text-[0.78125rem] leading-[1.55] text-[var(--text-secondary)] whitespace-pre-wrap">
          {trimmed || "…"}
        </div>
      )}
    </div>
  );
});
