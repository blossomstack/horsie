import { Fragment, useState, type ReactNode } from "react";
import { Check, Copy, ExternalLink } from "lucide-react";
import type { Space } from "../../api";
import type { AppRoute } from "../../state";
import { parseSafeLinkTarget } from "./pageUtils";

interface PageMarkdownProps {
  content: string;
  spaces?: Space[];
  fallbackSpaceId?: string;
  onNavigate?: (route: AppRoute) => void;
  compact?: boolean;
}

type MdBlock =
  | { type: "heading"; level: number; text: string }
  | { type: "code"; lang: string; code: string }
  | { type: "blockquote"; lines: string[] }
  | { type: "table"; headers: string[]; rows: string[][] }
  | { type: "ul"; items: Array<{ text: string; checked?: boolean }> }
  | { type: "ol"; items: string[] }
  | { type: "hr" }
  | { type: "paragraph"; text: string };

const HEADING_RE = /^(#{1,6})\s+(.*)$/;
const FENCE_RE = /^```([A-Za-z0-9_+-]*)\s*$/;
const HR_RE = /^(?:---+|\*\*\*+|___+)\s*$/;
const UL_RE = /^\s*[-*+]\s+(.*)$/;
const TASK_RE = /^\[( |x|X)\]\s+(.*)$/;
const OL_RE = /^\s*\d+\.\s+(.*)$/;
const TABLE_SEP_RE = /^\s*\|?\s*:?-{3,}:?\s*(?:\|\s*:?-{3,}:?\s*)*\|?\s*$/;

function splitTableRow(line: string): string[] {
  const trimmed = line.trim().replace(/^\|/, "").replace(/\|$/, "");
  return trimmed.split("|").map((cell) => cell.trim());
}

function parseMarkdownBlocks(raw: string): MdBlock[] {
  const lines = raw.replace(/\r\n/g, "\n").split("\n");
  const blocks: MdBlock[] = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];

    if (line.trim() === "") {
      i += 1;
      continue;
    }

    // Fenced code block
    const fenceMatch = line.match(FENCE_RE);
    if (fenceMatch) {
      const lang = fenceMatch[1] ?? "";
      const codeLines: string[] = [];
      i += 1;
      while (i < lines.length && !lines[i].trim().startsWith("```")) {
        codeLines.push(lines[i]);
        i += 1;
      }
      if (i < lines.length) i += 1; // skip closing fence
      blocks.push({ type: "code", lang, code: codeLines.join("\n") });
      continue;
    }

    // Horizontal rule
    if (HR_RE.test(line.trim())) {
      blocks.push({ type: "hr" });
      i += 1;
      continue;
    }

    // Heading
    const headingMatch = line.match(HEADING_RE);
    if (headingMatch) {
      blocks.push({
        type: "heading",
        level: headingMatch[1].length,
        text: headingMatch[2].trim(),
      });
      i += 1;
      continue;
    }

    // GFM Table
    if (
      line.includes("|") &&
      i + 1 < lines.length &&
      TABLE_SEP_RE.test(lines[i + 1])
    ) {
      const headers = splitTableRow(line);
      const rows: string[][] = [];
      i += 2;
      while (i < lines.length && lines[i].includes("|") && lines[i].trim() !== "") {
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      blocks.push({ type: "table", headers, rows });
      continue;
    }

    // Blockquote
    if (line.trimStart().startsWith(">")) {
      const quoteLines: string[] = [];
      while (i < lines.length && lines[i].trimStart().startsWith(">")) {
        quoteLines.push(lines[i].trimStart().replace(/^>\s?/, ""));
        i += 1;
      }
      blocks.push({ type: "blockquote", lines: quoteLines });
      continue;
    }

    // Unordered list (including GFM task lists)
    if (UL_RE.test(line)) {
      const items: Array<{ text: string; checked?: boolean }> = [];
      while (i < lines.length) {
        const m = lines[i].match(UL_RE);
        if (!m) break;
        const body = m[1];
        const task = body.match(TASK_RE);
        if (task) {
          items.push({ text: task[2], checked: task[1].toLowerCase() === "x" });
        } else {
          items.push({ text: body });
        }
        i += 1;
      }
      blocks.push({ type: "ul", items });
      continue;
    }

    // Ordered list
    if (OL_RE.test(line)) {
      const items: string[] = [];
      while (i < lines.length) {
        const m = lines[i].match(OL_RE);
        if (!m) break;
        items.push(m[1]);
        i += 1;
      }
      blocks.push({ type: "ol", items });
      continue;
    }

    // Paragraph (consume until blank line or block starter)
    const paraLines: string[] = [line];
    i += 1;
    while (
      i < lines.length &&
      lines[i].trim() !== "" &&
      !FENCE_RE.test(lines[i]) &&
      !HEADING_RE.test(lines[i]) &&
      !HR_RE.test(lines[i].trim()) &&
      !lines[i].trimStart().startsWith(">") &&
      !UL_RE.test(lines[i]) &&
      !OL_RE.test(lines[i]) &&
      !(
        lines[i].includes("|") &&
        i + 1 < lines.length &&
        TABLE_SEP_RE.test(lines[i + 1])
      )
    ) {
      paraLines.push(lines[i]);
      i += 1;
    }
    blocks.push({ type: "paragraph", text: paraLines.join("\n") });
  }

  return blocks;
}

// Combined inline token regex source (safe — never interprets raw HTML).
// Constructed per `renderInline` call so recursive calls never share mutable `.lastIndex`.
const INLINE_TOKEN_RE_SOURCE =
  /`([^`\n]+)`|\[([^\]]+)\]\(([^)\s]+)\)|\*\*([^*\n]+)\*\*|__([^_\n]+)__|~~([^~\n]+)~~|\*([^*\n]+)\*|((?:horsie|ti):\/\/[^\s<>()[\]"'`]+|https?:\/\/[^\s<>()[\]"'`]+)/.source;

const MAX_INLINE_DEPTH = 8;

function renderInline(
  text: string,
  spaces: Space[],
  fallbackSpaceId: string | undefined,
  onNavigate?: (route: AppRoute) => void,
  keyPrefix = "in",
  depth = 0,
): ReactNode[] {
  if (depth >= MAX_INLINE_DEPTH) {
    return [text];
  }

  const nodes: ReactNode[] = [];
  let lastIndex = 0;
  let tokenIdx = 0;
  const tokenRe = new RegExp(INLINE_TOKEN_RE_SOURCE, "g");

  let match: RegExpExecArray | null;
  while ((match = tokenRe.exec(text)) !== null) {
    if (match.index > lastIndex) {
      nodes.push(text.slice(lastIndex, match.index));
    }

    const key = `${keyPrefix}-${tokenIdx++}`;
    if (match[1] !== undefined) {
      // Inline code
      nodes.push(
        <code
          key={key}
          className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 font-mono text-[0.88em] text-[var(--text-primary)]"
        >
          {match[1]}
        </code>,
      );
    } else if (match[2] !== undefined && match[3] !== undefined) {
      // Markdown link [label](href)
      const label = match[2];
      const href = match[3];
      nodes.push(renderLink(key, label, href, spaces, fallbackSpaceId, onNavigate));
    } else if (match[4] !== undefined || match[5] !== undefined) {
      // Bold
      nodes.push(
        <strong key={key} className="font-semibold text-[var(--text-primary)]">
          {renderInline(match[4] ?? match[5], spaces, fallbackSpaceId, onNavigate, key, depth + 1)}
        </strong>,
      );
    } else if (match[6] !== undefined) {
      // Strikethrough
      nodes.push(
        <del key={key} className="text-[var(--text-muted)] line-through">
          {renderInline(match[6], spaces, fallbackSpaceId, onNavigate, key, depth + 1)}
        </del>,
      );
    } else if (match[7] !== undefined) {
      // Italic
      nodes.push(
        <em key={key} className="italic">
          {renderInline(match[7], spaces, fallbackSpaceId, onNavigate, key, depth + 1)}
        </em>,
      );
    } else if (match[8] !== undefined) {
      // Bare URL or horsie:// deep link (strip trailing sentence punctuation)
      const rawUrl = match[8].replace(/[.,;:!?]+$/, "");
      const trailing = match[8].slice(rawUrl.length);
      nodes.push(renderLink(key, rawUrl, rawUrl, spaces, fallbackSpaceId, onNavigate));
      if (trailing) nodes.push(trailing);
    }

    lastIndex = match.index + match[0].length;
  }

  if (lastIndex < text.length) {
    nodes.push(text.slice(lastIndex));
  }

  return nodes;
}

function renderLink(
  key: string,
  label: string,
  href: string,
  spaces: Space[],
  fallbackSpaceId: string | undefined,
  onNavigate?: (route: AppRoute) => void,
): ReactNode {
  const target = parseSafeLinkTarget(href, spaces, fallbackSpaceId);

  if (!target) {
    // Reject unsafe schemes (javascript:, data:, etc.) as plain text.
    return <span key={key}>{label}</span>;
  }

  if (target.kind === "route") {
    return (
      <button
        key={key}
        type="button"
        onClick={() => onNavigate?.(target.route)}
        className="inline items-center font-medium text-[var(--accent-text)] underline decoration-[var(--accent)]/40 underline-offset-2 transition-colors hover:decoration-[var(--accent)]"
      >
        {label}
      </button>
    );
  }

  return (
    <a
      key={key}
      href={target.url}
      target="_blank"
      rel="noopener noreferrer"
      className="inline-flex items-center gap-0.5 font-medium text-[var(--accent-text)] underline decoration-[var(--accent)]/40 underline-offset-2 transition-colors hover:decoration-[var(--accent)]"
    >
      <span>{label}</span>
      <ExternalLink className="inline h-3 w-3 shrink-0 opacity-70" />
    </a>
  );
}

function CodeBlock({ lang, code }: { lang: string; code: string }) {
  const [copied, setCopied] = useState(false);

  const handleCopy = async () => {
    try {
      await navigator.clipboard?.writeText(code);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1600);
    } catch {
      // Ignore clipboard permission errors
    }
  };

  return (
    <div className="my-3 overflow-hidden rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-rail-space)]">
      <div className="flex items-center justify-between border-b border-[var(--border-subtle)] px-3 py-1.5">
        <span className="font-mono text-[0.6875rem] font-medium uppercase tracking-wider text-[var(--text-muted)]">
          {lang || "code"}
        </span>
        <button
          type="button"
          onClick={handleCopy}
          className="inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-[0.71875rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
        >
          {copied ? (
            <>
              <Check className="h-3 w-3 text-[var(--status-running)]" />
              Copied
            </>
          ) : (
            <>
              <Copy className="h-3 w-3" />
              Copy
            </>
          )}
        </button>
      </div>
      <pre className="overflow-x-auto p-3.5 font-mono text-[0.78125rem] leading-relaxed text-[var(--text-primary)]">
        <code>{code}</code>
      </pre>
    </div>
  );
}

export function PageMarkdown({
  content,
  spaces = [],
  fallbackSpaceId,
  onNavigate,
  compact = false,
}: PageMarkdownProps) {
  const blocks = parseMarkdownBlocks(content);
  const textSize = compact ? "text-[0.78125rem] leading-relaxed" : "text-[0.875rem] leading-[1.7]";

  return (
    <div className={`space-y-3 text-[var(--text-primary)] ${textSize}`}>
      {blocks.map((block, idx) => {
        const key = `md-${idx}`;
        switch (block.type) {
          case "heading": {
            const cls =
              block.level === 1
                ? "mt-5 text-[1.1875rem] font-semibold tracking-tight text-[var(--text-primary)]"
                : block.level === 2
                  ? "mt-4 text-[1rem] font-semibold tracking-tight text-[var(--text-primary)]"
                  : block.level === 3
                    ? "mt-3 text-[0.90625rem] font-semibold text-[var(--text-primary)]"
                    : "mt-2 text-[0.84375rem] font-semibold text-[var(--text-secondary)]";
            return (
              <div key={key} role="heading" aria-level={Math.min(block.level + 1, 6)} className={cls}>
                {renderInline(block.text, spaces, fallbackSpaceId, onNavigate, key)}
              </div>
            );
          }
          case "code":
            return <CodeBlock key={key} lang={block.lang} code={block.code} />;
          case "hr":
            return <hr key={key} className="my-4 border-[var(--border-subtle)]" />;
          case "blockquote":
            return (
              <blockquote
                key={key}
                className="border-l-2 border-[var(--accent)]/50 pl-3.5 text-[var(--text-secondary)] italic"
              >
                {block.lines.map((line, lIdx) => (
                  <p key={`${key}-q-${lIdx}`} className="my-0.5">
                    {renderInline(line, spaces, fallbackSpaceId, onNavigate, `${key}-q-${lIdx}`)}
                  </p>
                ))}
              </blockquote>
            );
          case "ul":
            return (
              <ul key={key} className="space-y-1.5 pl-5 list-disc marker:text-[var(--text-muted)]">
                {block.items.map((item, iIdx) => (
                  <li
                    key={`${key}-li-${iIdx}`}
                    className={item.checked !== undefined ? "list-none -ml-5 flex items-start gap-2" : ""}
                  >
                    {item.checked !== undefined && (
                      <span
                        aria-hidden="true"
                        className={`mt-1 inline-flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded border text-[0.625rem] ${
                          item.checked
                            ? "border-[var(--accent)] bg-[var(--accent)] text-white"
                            : "border-[var(--border-strong)] bg-[var(--bg-input)]"
                        }`}
                      >
                        {item.checked ? "✓" : ""}
                      </span>
                    )}
                    <span>
                      {renderInline(item.text, spaces, fallbackSpaceId, onNavigate, `${key}-li-${iIdx}`)}
                    </span>
                  </li>
                ))}
              </ul>
            );
          case "ol":
            return (
              <ol key={key} className="space-y-1.5 pl-5 list-decimal marker:text-[var(--text-muted)]">
                {block.items.map((item, iIdx) => (
                  <li key={`${key}-ol-${iIdx}`}>
                    {renderInline(item, spaces, fallbackSpaceId, onNavigate, `${key}-ol-${iIdx}`)}
                  </li>
                ))}
              </ol>
            );
          case "table":
            return (
              <div
                key={key}
                className="my-3 overflow-x-auto rounded-xl border border-[var(--border-subtle)]"
              >
                <table className="w-full border-collapse text-left text-[0.8125rem]">
                  <thead className="bg-[var(--bg-rail-space)]">
                    <tr>
                      {block.headers.map((header, hIdx) => (
                        <th
                          key={`${key}-th-${hIdx}`}
                          className="border-b border-[var(--border-subtle)] px-3 py-2 font-semibold text-[var(--text-primary)]"
                        >
                          {renderInline(header, spaces, fallbackSpaceId, onNavigate, `${key}-th-${hIdx}`)}
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {block.rows.map((row, rIdx) => (
                      <tr
                        key={`${key}-tr-${rIdx}`}
                        className="border-b border-[var(--border-subtle)] last:border-b-0"
                      >
                        {block.headers.map((_, cIdx) => (
                          <td
                            key={`${key}-td-${rIdx}-${cIdx}`}
                            className="px-3 py-2 text-[var(--text-secondary)]"
                          >
                            {renderInline(
                              row[cIdx] ?? "",
                              spaces,
                              fallbackSpaceId,
                              onNavigate,
                              `${key}-td-${rIdx}-${cIdx}`,
                            )}
                          </td>
                        ))}
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            );
          case "paragraph": {
            const lines = block.text.split("\n");
            return (
              <p key={key} className="text-[var(--text-primary)]">
                {lines.map((line, lIdx) => (
                  <Fragment key={`${key}-l-${lIdx}`}>
                    {lIdx > 0 && <br />}
                    {renderInline(line, spaces, fallbackSpaceId, onNavigate, `${key}-l-${lIdx}`)}
                  </Fragment>
                ))}
              </p>
            );
          }
        }
      })}
    </div>
  );
}
