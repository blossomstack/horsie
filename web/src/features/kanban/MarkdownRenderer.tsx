import type { ReactNode } from "react";

interface MarkdownRendererProps {
  content: string;
  className?: string;
}

const SAFE_URL_RE = /^(https?:\/\/|mailto:)/i;

/**
 * Renders inline Markdown tokens (code spans, bold, italic, strikethrough,
 * links, and `#Space/N` issue references) as safe React nodes without
 * `dangerouslySetInnerHTML`.
 */
function renderInline(text: string, keyPrefix: string): ReactNode[] {
  const nodes: ReactNode[] = [];
  const pattern =
    /(`[^`]+`|\*\*[^*]+\*\*|(?<![A-Za-z0-9_])__[^_\n]+__(?![A-Za-z0-9_])|~~[^~]+~~|\*[^*\n]+\*|(?<![A-Za-z0-9_])_[^_\n]+_(?![A-Za-z0-9_])|\[([^\]]+)\]\(([^)]+)\)|#[A-Za-z][A-Za-z0-9_-]*\/\d+)/g;

  let lastIndex = 0;
  let match: RegExpExecArray | null;
  let idx = 0;

  while ((match = pattern.exec(text)) !== null) {
    if (match.index > lastIndex) {
      nodes.push(text.slice(lastIndex, match.index));
    }
    const token = match[0];
    const key = `${keyPrefix}-${idx++}`;

    if (token.startsWith("`") && token.endsWith("`")) {
      nodes.push(
        <code
          key={key}
          className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 font-mono text-[0.88em] text-[var(--text-primary)]"
        >
          {token.slice(1, -1)}
        </code>,
      );
    } else if (
      (token.startsWith("**") && token.endsWith("**")) ||
      (token.startsWith("__") && token.endsWith("__"))
    ) {
      nodes.push(
        <strong key={key} className="font-semibold text-[var(--text-primary)]">
          {renderInline(token.slice(2, -2), key)}
        </strong>,
      );
    } else if (token.startsWith("~~") && token.endsWith("~~")) {
      nodes.push(
        <del key={key} className="text-[var(--text-muted)] line-through">
          {renderInline(token.slice(2, -2), key)}
        </del>,
      );
    } else if (
      (token.startsWith("*") && token.endsWith("*")) ||
      (token.startsWith("_") && token.endsWith("_"))
    ) {
      nodes.push(
        <em key={key} className="italic">
          {renderInline(token.slice(1, -1), key)}
        </em>,
      );
    } else if (token.startsWith("[")) {
      const label = match[2];
      const href = match[3]?.trim() ?? "";
      if (SAFE_URL_RE.test(href)) {
        nodes.push(
          <a
            key={key}
            href={href}
            target="_blank"
            rel="noopener noreferrer"
            className="text-[var(--accent-text)] underline decoration-[var(--accent)]/40 underline-offset-2 transition-colors hover:decoration-[var(--accent)]"
          >
            {label}
          </a>,
        );
      } else {
        nodes.push(label);
      }
    } else if (token.startsWith("#")) {
      nodes.push(
        <span
          key={key}
          className="rounded bg-[var(--accent-soft)] px-1 py-0.5 font-mono text-[0.88em] font-medium text-[var(--accent-text)]"
        >
          {token}
        </span>,
      );
    } else {
      nodes.push(token);
    }

    lastIndex = pattern.lastIndex;
  }

  if (lastIndex < text.length) {
    nodes.push(text.slice(lastIndex));
  }
  return nodes;
}

export function MarkdownRenderer({ content, className = "" }: MarkdownRendererProps) {
  const lines = content.replace(/\r\n/g, "\n").split("\n");
  const blocks: ReactNode[] = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];

    // Blank line
    if (line.trim() === "") {
      i++;
      continue;
    }

    // Fenced code block
    if (line.trimStart().startsWith("```")) {
      const lang = line.trimStart().slice(3).trim();
      const codeLines: string[] = [];
      const start = i;
      i++;
      while (i < lines.length && !lines[i].trimStart().startsWith("```")) {
        codeLines.push(lines[i]);
        i++;
      }
      if (i < lines.length) i++; // skip closing fence
      blocks.push(
        <div
          key={`code-${start}`}
          className="my-2 overflow-hidden rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)]"
        >
          {lang && (
            <div className="border-b border-[var(--border-subtle)] px-3 py-1 font-mono text-[0.65625rem] text-[var(--text-muted)]">
              {lang}
            </div>
          )}
          <pre className="overflow-x-auto p-3 font-mono text-[0.75rem] leading-relaxed text-[var(--text-primary)]">
            <code>{codeLines.join("\n")}</code>
          </pre>
        </div>,
      );
      continue;
    }

    // Horizontal rule
    if (/^\s*(-{3,}|\*{3,}|_{3,})\s*$/.test(line)) {
      blocks.push(
        <hr key={`hr-${i}`} className="my-3 border-0 border-t border-[var(--border-subtle)]" />,
      );
      i++;
      continue;
    }

    // Headings
    const headingMatch = line.match(/^(#{1,4})\s+(.+)$/);
    if (headingMatch) {
      const level = headingMatch[1].length;
      const text = headingMatch[2];
      const headingClass =
        level === 1
          ? "mt-3 mb-1.5 text-[1rem] font-semibold tracking-tight text-[var(--text-primary)]"
          : level === 2
            ? "mt-3 mb-1 text-[0.90625rem] font-semibold tracking-tight text-[var(--text-primary)]"
            : "mt-2.5 mb-1 text-[0.84375rem] font-semibold text-[var(--text-primary)]";
      blocks.push(
        <div key={`h-${i}`} className={headingClass}>
          {renderInline(text, `h-${i}`)}
        </div>,
      );
      i++;
      continue;
    }

    // Blockquote
    if (line.trimStart().startsWith("> ")) {
      const start = i;
      const quoteLines: string[] = [];
      while (i < lines.length && lines[i].trimStart().startsWith(">")) {
        quoteLines.push(lines[i].replace(/^\s*>\s?/, ""));
        i++;
      }
      blocks.push(
        <blockquote
          key={`bq-${start}`}
          className="my-2 border-l-2 border-[var(--border-strong)] pl-3 text-[var(--text-secondary)]"
        >
          {quoteLines.map((ql, qIdx) => (
            <p key={qIdx} className="my-0.5">
              {renderInline(ql, `bq-${start}-${qIdx}`)}
            </p>
          ))}
        </blockquote>,
      );
      continue;
    }

    // Unordered list (including task items)
    if (/^\s*[-*+]\s+/.test(line)) {
      const start = i;
      const items: { text: string; checked?: boolean }[] = [];
      while (i < lines.length && /^\s*[-*+]\s+/.test(lines[i])) {
        const raw = lines[i].replace(/^\s*[-*+]\s+/, "");
        const taskMatch = raw.match(/^\[([ xX])\]\s+(.*)$/);
        if (taskMatch) {
          items.push({ text: taskMatch[2], checked: taskMatch[1].toLowerCase() === "x" });
        } else {
          items.push({ text: raw });
        }
        i++;
      }
      blocks.push(
        <ul key={`ul-${start}`} className="my-1.5 space-y-1 pl-4 text-[var(--text-primary)]">
          {items.map((item, idx) =>
            item.checked !== undefined ? (
              <li key={idx} className="flex list-none -ml-4 items-start gap-2">
                <span
                  className={`mt-0.5 inline-flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded border text-[0.5625rem] ${
                    item.checked
                      ? "border-[var(--accent)] bg-[var(--accent)] text-white"
                      : "border-[var(--border-strong)] bg-[var(--bg-input)]"
                  }`}
                  aria-hidden="true"
                >
                  {item.checked ? "✓" : ""}
                </span>
                <span className={item.checked ? "text-[var(--text-muted)] line-through" : ""}>
                  {renderInline(item.text, `ul-${start}-${idx}`)}
                </span>
              </li>
            ) : (
              <li key={idx} className="list-disc marker:text-[var(--text-muted)]">
                {renderInline(item.text, `ul-${start}-${idx}`)}
              </li>
            ),
          )}
        </ul>,
      );
      continue;
    }

    // Ordered list
    if (/^\s*\d+\.\s+/.test(line)) {
      const start = i;
      const items: string[] = [];
      while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
        items.push(lines[i].replace(/^\s*\d+\.\s+/, ""));
        i++;
      }
      blocks.push(
        <ol key={`ol-${start}`} className="my-1.5 list-decimal space-y-1 pl-5 text-[var(--text-primary)]">
          {items.map((item, idx) => (
            <li key={idx} className="marker:text-[var(--text-muted)]">
              {renderInline(item, `ol-${start}-${idx}`)}
            </li>
          ))}
        </ol>,
      );
      continue;
    }

    // Paragraph (collect contiguous plain lines)
    const start = i;
    const paraLines: string[] = [];
    while (
      i < lines.length &&
      lines[i].trim() !== "" &&
      !lines[i].trimStart().startsWith("```") &&
      !/^(#{1,4})\s+/.test(lines[i]) &&
      !lines[i].trimStart().startsWith("> ") &&
      !/^\s*[-*+]\s+/.test(lines[i]) &&
      !/^\s*\d+\.\s+/.test(lines[i]) &&
      !/^\s*(-{3,}|\*{3,}|_{3,})\s*$/.test(lines[i])
    ) {
      paraLines.push(lines[i]);
      i++;
    }
    blocks.push(
      <p key={`p-${start}`} className="my-1.5 leading-relaxed text-[var(--text-primary)]">
        {paraLines.map((pl, pIdx) => (
          <span key={pIdx}>
            {pIdx > 0 && <br />}
            {renderInline(pl, `p-${start}-${pIdx}`)}
          </span>
        ))}
      </p>,
    );
  }

  return (
    <div className={`text-[0.84375rem] leading-relaxed break-words ${className}`}>
      {blocks}
    </div>
  );
}
