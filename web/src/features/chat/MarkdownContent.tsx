import { Check, Copy, ExternalLink, FileText } from "lucide-react";
import { memo, useCallback, useMemo, useState, type ReactNode } from "react";
import ReactMarkdown, { defaultUrlTransform } from "react-markdown";
import remarkGfm from "remark-gfm";
import { useRouter } from "../../state";

export function markdownUrlTransform(url: string): string {
  if (/^(?:horsie|ti):\/\//.test(url)) {
    return url;
  }
  return defaultUrlTransform(url);
}

interface MarkdownContentProps {
  text: string;
  spaceId?: string;
  className?: string;
}

// Lightweight syntax tokenizer for crisp Light & Dark code blocks without heavy bundles.
type TokenKind = "plain" | "comment" | "string" | "keyword" | "number" | "type";

const KEYWORDS = new Set([
  "async", "await", "break", "case", "catch", "class", "const", "continue", "default",
  "delete", "do", "else", "enum", "export", "extends", "false", "finally", "fn", "for",
  "from", "func", "function", "if", "impl", "import", "in", "interface", "let", "loop",
  "match", "mod", "mut", "new", "null", "pub", "ref", "return", "self", "Self", "static",
  "struct", "super", "switch", "this", "throw", "trait", "true", "try", "type", "typeof",
  "undefined", "unsafe", "use", "var", "void", "where", "while", "yield", "def", "None",
  "True", "False", "lambda", "with", "as", "pass", "raise", "SELECT", "FROM", "WHERE",
  "INSERT", "UPDATE", "DELETE", "JOIN", "ORDER", "GROUP", "BY", "LIMIT", "CREATE", "TABLE",
]);

function tokenizeLine(line: string): Array<{ kind: TokenKind; text: string }> {
  const tokens: Array<{ kind: TokenKind; text: string }> = [];
  let i = 0;
  const n = line.length;

  const push = (kind: TokenKind, text: string) => {
    if (!text) return;
    const last = tokens[tokens.length - 1];
    if (last && last.kind === kind) {
      last.text += text;
    } else {
      tokens.push({ kind, text });
    }
  };

  while (i < n) {
    const ch = line[i];
    const next = line[i + 1];

    // Line comments: // or # (for bash/python/yaml)
    if ((ch === "/" && next === "/") || (ch === "#" && (i === 0 || line[i - 1] === " "))) {
      push("comment", line.slice(i));
      break;
    }

    // Strings: ", ', `
    if (ch === '"' || ch === "'" || ch === "`") {
      const quote = ch;
      let j = i + 1;
      while (j < n) {
        if (line[j] === "\\" && j + 1 < n) {
          j += 2;
          continue;
        }
        if (line[j] === quote) {
          j += 1;
          break;
        }
        j += 1;
      }
      push("string", line.slice(i, j));
      i = j;
      continue;
    }

    // Numbers
    if (/[0-9]/.test(ch) && (i === 0 || !/[A-Za-z0-9_$]/.test(line[i - 1]))) {
      let j = i + 1;
      while (j < n && /[0-9a-fA-FxXoObB._]/.test(line[j])) j += 1;
      push("number", line.slice(i, j));
      i = j;
      continue;
    }

    // Identifiers / keywords / PascalCase types
    if (/[A-Za-z_$]/.test(ch)) {
      let j = i + 1;
      while (j < n && /[A-Za-z0-9_$]/.test(line[j])) j += 1;
      const word = line.slice(i, j);
      if (KEYWORDS.has(word)) {
        push("keyword", word);
      } else if (/^[A-Z][A-Za-z0-9_]+$/.test(word)) {
        push("type", word);
      } else {
        push("plain", word);
      }
      i = j;
      continue;
    }

    push("plain", ch);
    i += 1;
  }

  return tokens;
}

const TOKEN_CLASSES: Record<TokenKind, string> = {
  plain: "",
  comment: "text-[var(--text-muted)] italic",
  string: "text-emerald-600 dark:text-emerald-400",
  keyword: "text-violet-600 dark:text-violet-400 font-medium",
  number: "text-amber-600 dark:text-amber-400",
  type: "text-sky-600 dark:text-sky-400",
};

function CodeBlock({ language, code }: { language: string; code: string }) {
  const [copied, setCopied] = useState(false);

  const handleCopy = useCallback(async () => {
    try {
      await navigator.clipboard.writeText(code);
      setCopied(true);
      setTimeout(() => setCopied(false), 1600);
    } catch {
      // Fallback for non-HTTPS contexts
      const ta = document.createElement("textarea");
      ta.value = code;
      ta.style.position = "fixed";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      ta.select();
      document.execCommand("copy");
      document.body.removeChild(ta);
      setCopied(true);
      setTimeout(() => setCopied(false), 1600);
    }
  }, [code]);

  const highlightedLines = useMemo(() => {
    const lines = code.replace(/\n$/, "").split("\n");
    // Skip tokenization for very large blocks to keep streaming/scrolling 60fps
    if (lines.length > 400 || code.length > 24_000) {
      return null;
    }
    return lines.map((line) => tokenizeLine(line));
  }, [code]);

  return (
    <div className="my-2.5 overflow-hidden rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)]">
      <div className="flex items-center justify-between border-b border-[var(--border-subtle)] bg-[var(--bg-rail-global)] px-3 py-1.5 text-[0.6875rem] text-[var(--text-muted)]">
        <span className="font-mono uppercase tracking-wider">{language || "code"}</span>
        <button
          type="button"
          onClick={() => void handleCopy()}
          className="inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-[0.6875rem] font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
          aria-label="Copy code"
        >
          {copied ? (
            <>
              <Check className="h-3 w-3 text-[var(--status-running)]" />
              <span>Copied</span>
            </>
          ) : (
            <>
              <Copy className="h-3 w-3" />
              <span>Copy</span>
            </>
          )}
        </button>
      </div>
      <pre className="m-0 overflow-x-auto p-3 font-mono text-[0.78125rem] leading-[1.55] text-[var(--text-primary)]">
        <code>
          {highlightedLines
            ? highlightedLines.map((tokens, lineIdx) => (
                <span key={lineIdx} className="block min-h-[1.55em]">
                  {tokens.map((tok, tokIdx) =>
                    tok.kind === "plain" ? (
                      <span key={tokIdx}>{tok.text}</span>
                    ) : (
                      <span key={tokIdx} className={TOKEN_CLASSES[tok.kind]}>
                        {tok.text}
                      </span>
                    ),
                  )}
                </span>
              ))
            : code}
        </code>
      </pre>
    </div>
  );
}

export const MarkdownContent = memo(function MarkdownContent({
  text,
  spaceId,
  className = "",
}: MarkdownContentProps) {
  const { navigate } = useRouter();

  const handleLinkClick = useCallback(
    (e: React.MouseEvent<HTMLAnchorElement>, href?: string) => {
      if (!href) return;
      const pageMatch = href.match(/^(?:horsie|ti):\/\/page\/([^\s/?#]+)/);
      if (pageMatch) {
        e.preventDefault();
        navigate({ kind: "page", pageId: pageMatch[1], spaceId });
        return;
      }
      const issueMatch = href.match(/^(?:horsie|ti):\/\/issue\/([^/]+)\/(\d+)/);
      if (issueMatch && spaceId) {
        e.preventDefault();
        navigate({ kind: "issues", spaceId, issueId: issueMatch[2] });
      }
    },
    [navigate, spaceId],
  );

  return (
    <div className={`horsie-markdown min-w-0 break-words text-[0.84375rem] leading-[1.6] ${className}`}>
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        urlTransform={markdownUrlTransform}
        components={{
          p({ children }) {
            return <p className="my-2 first:mt-0 last:mb-0">{children}</p>;
          },
          h1({ children }) {
            return (
              <h1 className="mb-2 mt-4 border-b border-[var(--border-subtle)] pb-1 text-[1.0625rem] font-semibold tracking-tight text-[var(--text-primary)] first:mt-0">
                {children}
              </h1>
            );
          },
          h2({ children }) {
            return (
              <h2 className="mb-1.5 mt-3.5 text-[0.9375rem] font-semibold tracking-tight text-[var(--text-primary)] first:mt-0">
                {children}
              </h2>
            );
          },
          h3({ children }) {
            return (
              <h3 className="mb-1 mt-3 text-[0.84375rem] font-semibold text-[var(--text-primary)] first:mt-0">
                {children}
              </h3>
            );
          },
          ul({ children }) {
            return <ul className="my-2 list-disc space-y-1 pl-5 first:mt-0 last:mb-0">{children}</ul>;
          },
          ol({ children }) {
            return (
              <ol className="my-2 list-decimal space-y-1 pl-5 first:mt-0 last:mb-0">{children}</ol>
            );
          },
          li({ children }) {
            return <li className="leading-[1.55]">{children}</li>;
          },
          blockquote({ children }) {
            return (
              <blockquote className="my-2.5 border-l-2 border-[var(--border-strong)] pl-3 text-[var(--text-secondary)]">
                {children}
              </blockquote>
            );
          },
          hr() {
            return <hr className="my-3.5 border-0 border-t border-[var(--border-subtle)]" />;
          },
          table({ children }) {
            return (
              <div className="my-2.5 overflow-x-auto rounded-lg border border-[var(--border-subtle)]">
                <table className="w-full border-collapse text-left text-[0.78125rem]">{children}</table>
              </div>
            );
          },
          thead({ children }) {
            return (
              <thead className="border-b border-[var(--border-subtle)] bg-[var(--bg-rail-global)] text-[0.71875rem] font-semibold text-[var(--text-secondary)]">
                {children}
              </thead>
            );
          },
          th({ children }) {
            return <th className="px-3 py-1.5">{children}</th>;
          },
          td({ children }) {
            return (
              <td className="border-t border-[var(--border-subtle)] px-3 py-1.5 align-top">
                {children}
              </td>
            );
          },
          a({ href, children }) {
            const isPageLink = Boolean(href && /^(?:horsie|ti):\/\/page\//.test(href));
            const isInternal = Boolean(href && /^(?:horsie|ti):\/\//.test(href));
            if (isPageLink) {
              return (
                <a
                  href={href}
                  onClick={(e) => handleLinkClick(e, href)}
                  className="inline-flex items-center gap-1 rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[0.78125rem] font-medium text-[var(--accent-text)] no-underline transition-opacity hover:opacity-85"
                >
                  <FileText className="h-3 w-3 shrink-0" />
                  <span>{children}</span>
                </a>
              );
            }
            return (
              <a
                href={href}
                onClick={(e) => handleLinkClick(e, href)}
                target={isInternal ? undefined : "_blank"}
                rel={isInternal ? undefined : "noopener noreferrer"}
                className="inline-flex items-center gap-0.5 text-[var(--accent-text)] underline decoration-[var(--accent)]/40 underline-offset-2 hover:decoration-[var(--accent)]"
              >
                <span>{children}</span>
                {!isInternal && <ExternalLink className="h-2.5 w-2.5 opacity-60" />}
              </a>
            );
          },
          pre({ children }) {
            // `code` inside `pre` handles its own block container
            return <>{children}</>;
          },
          code({ className: codeClassName, children }) {
            const match = /language-([\w+-]+)/.exec(codeClassName ?? "");
            const raw = extractText(children);
            const isBlock = Boolean(match) || raw.includes("\n");
            if (isBlock) {
              return <CodeBlock language={match?.[1] ?? ""} code={raw} />;
            }
            return (
              <code className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 font-mono text-[0.75rem] text-[var(--text-primary)]">
                {children}
              </code>
            );
          },
        }}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
});

function extractText(node: ReactNode): string {
  if (typeof node === "string") return node;
  if (typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(extractText).join("");
  return "";
}
