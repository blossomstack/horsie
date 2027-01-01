import type { Issue, IssueLabel, IssueStatus } from "../../api/issues";

export interface QueryTokenSpan {
  start: number;
  end: number;
  raw: string;
  unquoted: string;
  /** True when the entire token was wrapped in quotes (e.g. `"foo:bar"`). */
  wholeQuoted: boolean;
}

export interface ParsedIssueQuery {
  isStates: Array<"open" | "closed">;
  includeStatuses: IssueStatus[];
  excludeStatuses: IssueStatus[];
  includeLabels: string[];
  excludeLabels: string[];
  noLabel: boolean;
  hasLabel: boolean;
  numbers: number[];
  textTerms: string[];
}

const OPEN_STATUSES: ReadonlySet<IssueStatus> = new Set<IssueStatus>([
  "Todo",
  "InProgress",
  "Review",
]);

const STATUS_ENTRIES: readonly {
  status: IssueStatus;
  token: string;
  label: string;
  dotColor: string;
  aliases: readonly string[];
}[] = [
  {
    status: "Todo",
    token: "todo",
    label: "Todo",
    dotColor: "#71717a",
    aliases: ["todo"],
  },
  {
    status: "InProgress",
    token: "in_progress",
    label: "In Progress",
    dotColor: "#2563eb",
    aliases: ["in_progress", "in-progress", "inprogress", "in progress"],
  },
  {
    status: "Review",
    token: "review",
    label: "Review",
    dotColor: "#d97706",
    aliases: ["review"],
  },
  {
    status: "Done",
    token: "done",
    label: "Done",
    dotColor: "#16a34a",
    aliases: ["done"],
  },
];

/**
 * Quote-aware tokenizer that preserves character offsets for cursor-aware autocomplete.
 * Handles `"quoted phrases"`, `label:"multi word"`, escaped `\"` inside quotes, and
 * unclosed trailing quotes gracefully.
 */
export function tokenizeQuery(input: string): QueryTokenSpan[] {
  const spans: QueryTokenSpan[] = [];
  const len = input.length;
  let i = 0;

  while (i < len) {
    while (i < len && /\s/.test(input[i])) i++;
    if (i >= len) break;

    const start = i;
    let inQuotes = false;
    let unquoted = "";

    while (i < len) {
      const ch = input[i];
      if (inQuotes) {
        if (ch === "\\" && i + 1 < len && input[i + 1] === '"') {
          unquoted += '"';
          i += 2;
          continue;
        }
        if (ch === '"') {
          inQuotes = false;
          i++;
          continue;
        }
        unquoted += ch;
        i++;
      } else {
        if (/\s/.test(ch)) break;
        if (ch === '"') {
          inQuotes = true;
          i++;
          continue;
        }
        unquoted += ch;
        i++;
      }
    }

    const raw = input.slice(start, i);
    const wholeQuoted = raw.startsWith('"');
    spans.push({ start, end: i, raw, unquoted, wholeQuoted });
  }

  return spans;
}

function unquoteValue(rawValue: string): string {
  let out = "";
  let inQuotes = false;
  for (let i = 0; i < rawValue.length; i++) {
    const ch = rawValue[i];
    if (inQuotes && ch === "\\" && i + 1 < rawValue.length && rawValue[i + 1] === '"') {
      out += '"';
      i++;
      continue;
    }
    if (ch === '"') {
      inQuotes = !inQuotes;
      continue;
    }
    out += ch;
  }
  return out;
}

export function normalizeStatusValue(raw: string): IssueStatus | null {
  const normalized = raw.trim().toLowerCase().replace(/[\s-]+/g, "_");
  switch (normalized) {
    case "todo":
      return "Todo";
    case "in_progress":
    case "inprogress":
      return "InProgress";
    case "review":
      return "Review";
    case "done":
      return "Done";
    default:
      return null;
  }
}

function pushUnique<T>(arr: T[], value: T): void {
  if (!arr.includes(value)) arr.push(value);
}

/**
 * Parses a GitHub-style Kanban issue query into structured qualifiers and free-text terms.
 * Unknown qualifiers (e.g. `foo:bar`) fall back gracefully to literal text search.
 */
export function parseIssueQuery(input: string): ParsedIssueQuery {
  const parsed: ParsedIssueQuery = {
    isStates: [],
    includeStatuses: [],
    excludeStatuses: [],
    includeLabels: [],
    excludeLabels: [],
    noLabel: false,
    hasLabel: false,
    numbers: [],
    textTerms: [],
  };

  const tokens = tokenizeQuery(input);

  for (const token of tokens) {
    const { raw, unquoted, wholeQuoted } = token;

    // Exact issue number match: `#123` (only when not wrapped in quotes)
    if (!wholeQuoted && /^#\d+$/.test(raw)) {
      const num = Number(raw.slice(1));
      if (Number.isSafeInteger(num)) {
        pushUnique(parsed.numbers, num);
        continue;
      }
    }

    // Structured qualifier: `[ - ]<key>:<value>` (only when key is unquoted)
    const colonIdx = wholeQuoted ? -1 : raw.indexOf(":");
    if (colonIdx > 0) {
      const keyPart = raw.slice(0, colonIdx);
      if (/^-?[a-zA-Z]+$/.test(keyPart)) {
        const negated = keyPart.startsWith("-");
        const key = (negated ? keyPart.slice(1) : keyPart).toLowerCase();
        const rawVal = raw.slice(colonIdx + 1);
        const val = unquoteValue(rawVal).trim();

        if (key === "is") {
          if (val === "") continue; // Ignore incomplete qualifier while typing
          const lower = val.toLowerCase();
          if (lower === "open") {
            pushUnique(parsed.isStates, negated ? "closed" : "open");
            continue;
          }
          if (lower === "closed" || lower === "done") {
            pushUnique(parsed.isStates, negated ? "open" : "closed");
            continue;
          }
          // Unknown `is:` value falls back to literal text search
        } else if (key === "status") {
          if (val === "") continue;
          const status = normalizeStatusValue(val);
          if (status) {
            pushUnique(negated ? parsed.excludeStatuses : parsed.includeStatuses, status);
            continue;
          }
          // Unknown `status:` value falls back to literal text search
        } else if (key === "label") {
          if (val === "") continue;
          pushUnique(
            negated ? parsed.excludeLabels : parsed.includeLabels,
            val.toLowerCase(),
          );
          continue;
        } else if (key === "no") {
          if (val === "") continue;
          const lower = val.toLowerCase();
          if (lower === "label" || lower === "labels") {
            if (negated) {
              parsed.hasLabel = true;
            } else {
              parsed.noLabel = true;
            }
            continue;
          }
          // Unknown `no:` value falls back to literal text search
        }
        // Unknown qualifier key (e.g. `foo:bar`) falls through to literal text search
      }
    }

    const term = unquoted.trim().toLowerCase();
    if (term.length > 0) {
      parsed.textTerms.push(term);
    }
  }

  return parsed;
}

export function matchesParsedQuery(issue: Issue, parsed: ParsedIssueQuery): boolean {
  // 1. `is:open` / `is:closed` / `is:done`
  for (const state of parsed.isStates) {
    const isOpen = OPEN_STATUSES.has(issue.status);
    if (state === "open" && !isOpen) return false;
    if (state === "closed" && isOpen) return false;
  }

  // 2. Positive `status:` tokens OR together
  if (parsed.includeStatuses.length > 0 && !parsed.includeStatuses.includes(issue.status)) {
    return false;
  }

  // 3. Negated `-status:` tokens exclude matching statuses
  if (parsed.excludeStatuses.includes(issue.status)) {
    return false;
  }

  // 4. Labels (`no:label`, `-no:label`, positive `label:` ANDed, `-label:` excluded)
  const issueLabelNames = new Set(
    (issue.labels ?? []).map((l) => l.name.trim().toLowerCase()),
  );
  if (parsed.noLabel && issueLabelNames.size > 0) {
    return false;
  }
  if (parsed.hasLabel && issueLabelNames.size === 0) {
    return false;
  }
  if (
    parsed.includeLabels.length > 0 &&
    !parsed.includeLabels.every((name) => issueLabelNames.has(name))
  ) {
    return false;
  }
  if (parsed.excludeLabels.some((name) => issueLabelNames.has(name))) {
    return false;
  }

  // 5. Exact `#<N>` issue number match
  if (parsed.numbers.length > 0 && !parsed.numbers.every((n) => issue.number === n)) {
    return false;
  }

  // 6. Free-text terms ANDed together across title, description, #number, and label names
  if (parsed.textTerms.length > 0) {
    const titleLower = issue.title.toLowerCase();
    const descLower = issue.description.toLowerCase();
    const numStr = `#${issue.number}`;
    const labelList = (issue.labels ?? []).map((l) => l.name.toLowerCase());

    for (const term of parsed.textTerms) {
      const matched =
        titleLower.includes(term) ||
        descLower.includes(term) ||
        numStr.includes(term) ||
        labelList.some((name) => name.includes(term));
      if (!matched) return false;
    }
  }

  return true;
}

export function formatLabelToken(labelName: string, negated = false): string {
  const prefix = negated ? "-label:" : "label:";
  if (/[\s"]/.test(labelName)) {
    const escaped = labelName.replace(/"/g, '\\"');
    return `${prefix}"${escaped}"`;
  }
  return `${prefix}${labelName}`;
}

/**
 * Checks whether a standalone token (case-insensitive) is present in `query`.
 */
export function hasQueryToken(query: string, token: string): boolean {
  const target = token.trim().toLowerCase();
  return tokenizeQuery(query).some((span) => span.raw.toLowerCase() === target);
}

/**
 * Toggles a standalone token (e.g. `is:open`) in a query string cleanly.
 */
export function toggleQueryToken(query: string, token: string): string {
  const target = token.trim().toLowerCase();
  const spans = tokenizeQuery(query);
  const matching = spans.filter((span) => span.raw.toLowerCase() === target);
  if (matching.length > 0) {
    const parts: string[] = [];
    let cursor = 0;
    for (const span of matching) {
      const segment = query.slice(cursor, span.start).trim();
      if (segment) parts.push(segment);
      cursor = span.end;
    }
    const tail = query.slice(cursor).trim();
    if (tail) parts.push(tail);
    return parts.join(" ");
  }
  const trimmed = query.trim();
  return trimmed ? `${trimmed} ${token}` : token;
}

export interface AutocompleteSuggestion {
  id: string;
  insertText: string;
  display: string;
  description?: string;
  dotColor?: string;
  /** Keep dropdown open after inserting (for partial qualifiers like `label:` / `status:`). */
  keepOpen?: boolean;
}

export interface AutocompleteContext {
  mode: "qualifier" | "is_value" | "status_value" | "label_value" | "no_value";
  heading: string;
  replaceStart: number;
  replaceEnd: number;
  suggestions: AutocompleteSuggestion[];
  emptyMessage?: string;
}

const QUALIFIER_SUGGESTIONS: readonly AutocompleteSuggestion[] = [
  {
    id: "q:is:open",
    insertText: "is:open ",
    display: "is:open",
    description: "Todo, In Progress, or Review",
  },
  {
    id: "q:is:closed",
    insertText: "is:closed ",
    display: "is:closed",
    description: "Done issues",
  },
  {
    id: "q:status:",
    insertText: "status:",
    display: "status:",
    description: "Filter by column status",
    keepOpen: true,
  },
  {
    id: "q:-status:",
    insertText: "-status:",
    display: "-status:",
    description: "Exclude a column status",
    keepOpen: true,
  },
  {
    id: "q:label:",
    insertText: "label:",
    display: "label:",
    description: "Filter by label",
    keepOpen: true,
  },
  {
    id: "q:-label:",
    insertText: "-label:",
    display: "-label:",
    description: "Exclude a label",
    keepOpen: true,
  },
  {
    id: "q:no:label",
    insertText: "no:label ",
    display: "no:label",
    description: "Issues without labels",
  },
];

export function getAutocompleteContext(
  input: string,
  cursorPos: number,
  spaceLabels: readonly IssueLabel[],
): AutocompleteContext {
  const clampedCursor = Math.max(0, Math.min(cursorPos, input.length));
  const tokens = tokenizeQuery(input);
  const active = tokens.find((t) => clampedCursor >= t.start && clampedCursor <= t.end);

  const replaceStart = active ? active.start : clampedCursor;
  const replaceEnd = active ? active.end : clampedCursor;
  const raw = active ? active.raw : "";

  // Check if active token has a recognized qualifier prefix with `:`
  const colonIdx = raw.startsWith('"') ? -1 : raw.indexOf(":");
  if (colonIdx > 0) {
    const keyPart = raw.slice(0, colonIdx);
    if (/^-?[a-zA-Z]+$/.test(keyPart)) {
      const negated = keyPart.startsWith("-");
      const key = (negated ? keyPart.slice(1) : keyPart).toLowerCase();
      const valuePrefix = unquoteValue(raw.slice(colonIdx + 1)).trim().toLowerCase();

      if (key === "is") {
        const prefix = negated ? "-is:" : "is:";
        const options = [
          { val: "open", desc: "Todo, In Progress, or Review" },
          { val: "closed", desc: "Done issues" },
          ...(valuePrefix.startsWith("d") ? [{ val: "done", desc: "Done issues" }] : []),
        ].filter((opt) => !valuePrefix || opt.val.startsWith(valuePrefix));

        return {
          mode: "is_value",
          heading: negated ? "Exclude state" : "Filter by state",
          replaceStart,
          replaceEnd,
          suggestions: options.map((opt) => ({
            id: `is:${prefix}${opt.val}`,
            insertText: `${prefix}${opt.val} `,
            display: `${prefix}${opt.val}`,
            description: opt.desc,
          })),
        };
      }

      if (key === "status") {
        const prefix = negated ? "-status:" : "status:";
        const matches = STATUS_ENTRIES.filter((entry) => {
          if (!valuePrefix) return true;
          return (
            entry.token.includes(valuePrefix) ||
            entry.label.toLowerCase().includes(valuePrefix) ||
            entry.aliases.some((a) => a.includes(valuePrefix))
          );
        });

        return {
          mode: "status_value",
          heading: negated ? "Exclude status" : "Filter by status",
          replaceStart,
          replaceEnd,
          suggestions: matches.map((entry) => ({
            id: `status:${prefix}${entry.token}`,
            insertText: `${prefix}${entry.token} `,
            display: `${prefix}${entry.token}`,
            description: entry.label,
            dotColor: entry.dotColor,
          })),
        };
      }

      if (key === "label") {
        const matchingLabels = spaceLabels
          .filter((l) => !valuePrefix || l.name.toLowerCase().includes(valuePrefix))
          .sort((a, b) => {
            const aStarts = valuePrefix && a.name.toLowerCase().startsWith(valuePrefix) ? 0 : 1;
            const bStarts = valuePrefix && b.name.toLowerCase().startsWith(valuePrefix) ? 0 : 1;
            if (aStarts !== bStarts) return aStarts - bStarts;
            return a.name.toLowerCase().localeCompare(b.name.toLowerCase());
          });

        return {
          mode: "label_value",
          heading: negated ? "Exclude label" : "Filter by label",
          replaceStart,
          replaceEnd,
          suggestions: matchingLabels.map((label) => {
            const formatted = formatLabelToken(label.name, negated);
            return {
              id: `label:${negated ? "-" : ""}${label.id}`,
              insertText: `${formatted} `,
              display: label.name,
              description: label.description || formatted,
              dotColor: label.color,
            };
          }),
          emptyMessage:
            spaceLabels.length === 0 ? "No labels in this space yet." : "No matching labels.",
        };
      }

      if (key === "no") {
        const prefix = negated ? "-no:" : "no:";
        const matches = !valuePrefix || "label".startsWith(valuePrefix);
        return {
          mode: "no_value",
          heading: negated ? "Require field" : "Missing field",
          replaceStart,
          replaceEnd,
          suggestions: matches
            ? [
                {
                  id: `no:${prefix}label`,
                  insertText: `${prefix}label `,
                  display: `${prefix}label`,
                  description: negated ? "Issues with at least one label" : "Issues without labels",
                },
              ]
            : [],
        };
      }
    }
  }

  // Otherwise suggest top-level qualifiers matching the active token prefix
  const lowerRaw = raw.toLowerCase();
  const suggestions = !lowerRaw
    ? [...QUALIFIER_SUGGESTIONS]
    : QUALIFIER_SUGGESTIONS.filter((s) => s.display.toLowerCase().startsWith(lowerRaw));

  return {
    mode: "qualifier",
    heading: "Filter qualifiers",
    replaceStart,
    replaceEnd,
    suggestions,
  };
}

export function applyAutocompleteSuggestion(
  input: string,
  replaceStart: number,
  replaceEnd: number,
  insertText: string,
): { nextValue: string; nextCursor: number } {
  const before = input.slice(0, replaceStart);
  const after = input.slice(replaceEnd);

  // Avoid doubling a space when inserting a space-terminated token before existing whitespace
  const effectiveInsert =
    insertText.endsWith(" ") && after.startsWith(" ") ? insertText.slice(0, -1) : insertText;

  const nextValue = `${before}${effectiveInsert}${after}`;
  const nextCursor =
    before.length +
    effectiveInsert.length +
    (insertText.endsWith(" ") && after.startsWith(" ") ? 1 : 0);

  return { nextValue, nextCursor };
}
