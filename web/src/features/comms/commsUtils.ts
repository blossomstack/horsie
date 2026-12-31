import type { Bot, Space } from "../../api";
import type { CommsAttachment, CommsFeedItem } from "../../api/comms";

/** Maximum characters shown in a collapsed comms message preview. */
export const COMMS_BODY_PREVIEW_MAX_CHARS = 320;
/** Maximum lines shown in a collapsed comms message preview. */
export const COMMS_BODY_PREVIEW_MAX_LINES = 5;
/** LocalStorage key for persisting the Comms composer draft. */
export const COMMS_DRAFT_STORAGE_KEY = "horsie_comms_draft_v1";

export interface CommsMentionCandidate {
  alias: string;
  icon: string;
  label: string;
  subtitle: string;
  spaceId?: string;
  bot?: Bot;
}

export interface CommsMentionTrigger {
  start: number;
  end: number;
  query: string;
}

const RASTER_IMAGE_MIMES = new Set([
  "image/png",
  "image/jpeg",
  "image/jpg",
  "image/gif",
  "image/webp",
  "image/bmp",
  "image/avif",
]);

export function isSafeRasterImageMime(mimeType: string): boolean {
  const base = mimeType.split(";")[0]?.trim().toLowerCase() ?? "";
  return RASTER_IMAGE_MIMES.has(base);
}

export function isSafeImageAttachment(att: CommsAttachment): boolean {
  return att.isImage && isSafeRasterImageMime(att.mimeType);
}

export function formatAttachmentSize(bytes: number): string {
  const n = Math.max(0, bytes);
  if (n < 1024) return `${Math.round(n)} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  return `${(n / (1024 * 1024 * 1024)).toFixed(1)} GB`;
}

export function feedItemMatchesFilters(
  item: CommsFeedItem,
  spaceFilter?: string | null,
  threadFilter?: string | null,
): boolean {
  const sp = spaceFilter?.trim();
  if (
    sp &&
    item.senderSpaceId !== sp &&
    item.recipientSpaceId !== sp &&
    item.recipientAlias.trim().toLowerCase() !== "@all"
  ) {
    return false;
  }
  const th = threadFilter?.trim();
  if (th && item.threadId !== th) {
    return false;
  }
  return true;
}

/**
 * Replace cached items with a fresh server response.
 * `/api/v1/comms/feed` returns items newest-first; reverse into chronological chat order
 * (oldest at index 0, newest at end) and deduplicate by `item.id`.
 */
export function replaceFeedItems(incoming: CommsFeedItem[]): CommsFeedItem[] {
  const seen = new Set<string>();
  const unique: CommsFeedItem[] = [];
  for (const item of incoming) {
    if (!seen.has(item.id)) {
      seen.add(item.id);
      unique.push(item);
    }
  }
  unique.reverse();
  return unique;
}

/**
 * Apply a live SSE `CommsFeedItemCreated` item (or freshly delivered send item).
 * Returns the updated array (same reference if ignored/duplicate).
 */
export function applyLiveFeedItem(
  current: CommsFeedItem[],
  item: CommsFeedItem,
  spaceFilter?: string | null,
  threadFilter?: string | null,
): CommsFeedItem[] {
  if (!feedItemMatchesFilters(item, spaceFilter, threadFilter)) {
    return current;
  }
  if (current.some((existing) => existing.id === item.id)) {
    return current;
  }
  return [...current, item];
}

export function isSystemNoticeItem(item: CommsFeedItem): boolean {
  const st = item.senderType.trim().toLowerCase();
  const sk = item.sourceKind.trim().toLowerCase();
  return st === "system" || sk === "compaction";
}

export function isAutoRoutedItem(item: CommsFeedItem): boolean {
  return (item.routedBy?.trim().toLowerCase() ?? "") === "auto";
}

export function isUserSender(item: CommsFeedItem): boolean {
  return item.senderType.trim().toLowerCase() === "user";
}

/**
 * Returns whether the `→ @recipient` routing target should be shown in a Comms bubble header.
 *
 * Omits redundant `→ @You` (case-insensitive, with or without leading `@`) on non-user bubbles
 * and empty recipients on any bubble. Keeps agent→agent routing (`Marketing → @Engineering`).
 * The user's own bubbles show no target (their @mentions already name it), except when Horsie
 * auto-routed the message: the user picked no target then, so the bubble shows where it went.
 */
export function shouldShowRecipient(item: CommsFeedItem): boolean {
  const raw = item.recipientAlias.trim();
  if (!raw) return false;
  if (isUserSender(item)) return isAutoRoutedItem(item);
  const normalized = raw.replace(/^@+/, "").trim().toLowerCase();
  return Boolean(normalized) && normalized !== "you";
}

export function recipientPillLabel(item: CommsFeedItem): string {
  const raw = item.recipientAlias.trim();
  const base = !raw ? "@unknown" : raw.startsWith("@") ? raw : `@${raw}`;
  const title = item.recipientSessionTitle?.trim();
  if (title && !base.includes(title)) {
    return `${base} · ${title}`;
  }
  return base;
}

export function senderDisplayIcon(item: CommsFeedItem): string {
  const icon = item.senderIcon?.trim();
  if (icon) return icon;
  switch (item.senderType.trim().toLowerCase()) {
    case "ti":
    case "horsie":
      return "🐴";
    case "user":
      return "👤";
    case "space_bot":
    case "bot":
    case "agent":
    case "maintainer":
      return "🧭";
    default:
      return "💬";
  }
}

export function senderDisplayName(item: CommsFeedItem): string {
  const trimmed = item.senderName.trim();
  if (trimmed) return trimmed;
  switch (item.senderType.trim().toLowerCase()) {
    case "ti":
    case "horsie":
      return "Horsie";
    case "user":
      return "You";
    default:
      return "Agent";
  }
}

export function bodyNeedsClamp(body: string): boolean {
  const lines = body.split(/\r?\n/);
  return lines.length > COMMS_BODY_PREVIEW_MAX_LINES || Array.from(body).length > COMMS_BODY_PREVIEW_MAX_CHARS;
}

export function clampBodyPreview(body: string): string {
  if (!bodyNeedsClamp(body)) return body;

  const lines = body.split(/\r?\n/);
  let result = "";
  let charCount = 0;
  let lineCount = 0;
  let truncated = false;

  for (let i = 0; i < lines.length; i += 1) {
    if (lineCount >= COMMS_BODY_PREVIEW_MAX_LINES) {
      truncated = true;
      break;
    }
    if (i > 0) {
      if (charCount + 1 > COMMS_BODY_PREVIEW_MAX_CHARS) {
        truncated = true;
        break;
      }
      result += "\n";
      charCount += 1;
    }
    const lineChars = Array.from(lines[i]);
    for (const ch of lineChars) {
      if (charCount >= COMMS_BODY_PREVIEW_MAX_CHARS) {
        truncated = true;
        break;
      }
      result += ch;
      charCount += 1;
    }
    lineCount += 1;
    if (truncated) break;
  }

  const trimmed = result.trimEnd();
  if (truncated || trimmed.length < body.trimEnd().length) {
    return `${trimmed}…`;
  }
  return trimmed;
}

/**
 * Deduplicate suggested auto-routing target aliases and always append `Horsie` and `all`
 * if not already present.
 */
export function buildAmbiguityTargetChips(suggestedTargets: string[]): string[] {
  const chips: string[] = [];
  const seen = new Set<string>();
  for (const raw of [...suggestedTargets, "Horsie", "all"]) {
    const cleaned = raw.trim().replace(/^@+/, "").trim();
    if (!cleaned) continue;
    const key = cleaned.toLowerCase();
    if (!seen.has(key)) {
      seen.add(key);
      chips.push(cleaned);
    }
  }
  return chips;
}

/** Prepend `@<alias> ` to a Comms composer draft so the next send routes explicitly. */
export function prependCommsTarget(draft: string, alias: string): string {
  const cleaned = alias.trim().replace(/^@+/, "").trim();
  if (!cleaned) return draft;
  const trimmedStart = draft.trimStart();
  return trimmedStart ? `@${cleaned} ${trimmedStart}` : `@${cleaned} `;
}

/** Build the `@mention` autocomplete pool: `@all`, `@Horsie`, then all active user spaces. */
export function buildMentionCandidates(
  spaces: Space[],
  botsBySpace: Record<string, Bot>,
): CommsMentionCandidate[] {
  const rootSpace = spaces.find((s) => s.isRoot);
  const rootBot = rootSpace ? botsBySpace[rootSpace.id] : undefined;

  const candidates: CommsMentionCandidate[] = [
    {
      alias: "all",
      icon: "📢",
      label: "All Agents",
      subtitle: "Horsie + all active Spaces",
    },
    {
      alias: "Horsie",
      icon: rootBot?.icon?.trim() || "🐴",
      label: "Horsie",
      subtitle: "Root Orchestrator",
      spaceId: rootSpace?.id,
      bot: rootBot,
    },
  ];

  for (const space of spaces) {
    const name = space.name.trim();
    const lower = name.toLowerCase();
    if (space.isRoot || !name || lower === "horsie" || lower === "all") {
      continue;
    }
    const bot = botsBySpace[space.id];
    candidates.push({
      alias: name,
      icon: bot?.icon?.trim() || "🧭",
      label: name,
      subtitle: "Space Maintainer",
      spaceId: space.id,
      bot,
    });
  }

  return candidates;
}

/**
 * Detect an active `@token` immediately before `cursor` (character offset in `text`).
 *
 * Triggers at start of input or after whitespace, supporting chained mentions like `@Infra @M`.
 * Returns `null` for mid-word `@` (e.g. email addresses like `user@example.com`).
 */
export function detectMentionTrigger(text: string, cursor: number): CommsMentionTrigger | null {
  const safeCursor = Math.max(0, Math.min(cursor, text.length));
  const prefix = text.slice(0, safeCursor);
  const atPos = prefix.lastIndexOf("@");
  if (atPos === -1) return null;

  const query = prefix.slice(atPos + 1);
  if (/\s/.test(query)) return null;

  if (atPos > 0 && !/\s/.test(prefix[atPos - 1])) {
    return null;
  }

  return {
    start: atPos,
    end: safeCursor,
    query,
  };
}

/** Filter and rank `@mention` candidates by `query` (exact > alias prefix > label prefix > substring). */
export function filterMentionCandidates(
  pool: CommsMentionCandidate[],
  query: string,
): CommsMentionCandidate[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return pool;

  const scored: Array<{ rank: number; idx: number; candidate: CommsMentionCandidate }> = [];
  pool.forEach((candidate, idx) => {
    const aliasLower = candidate.alias.toLowerCase();
    const labelLower = candidate.label.toLowerCase();
    let rank: number | null = null;
    if (aliasLower === needle) {
      rank = 0;
    } else if (aliasLower.startsWith(needle)) {
      rank = 1;
    } else if (labelLower.startsWith(needle)) {
      rank = 2;
    } else if (aliasLower.includes(needle) || labelLower.includes(needle)) {
      rank = 3;
    }
    if (rank !== null) {
      scored.push({ rank, idx, candidate });
    }
  });

  scored.sort((a, b) => a.rank - b.rank || a.idx - b.idx);
  return scored.map((entry) => entry.candidate);
}

/** Replace `trigger.start..trigger.end` in `text` with `@{alias} ` and return updated text + cursor. */
export function insertMention(
  text: string,
  trigger: CommsMentionTrigger,
  alias: string,
): { text: string; cursor: number } {
  const start = Math.max(0, Math.min(trigger.start, text.length));
  const end = Math.max(start, Math.min(trigger.end, text.length));
  const insertion = `@${alias} `;
  const nextText = `${text.slice(0, start)}${insertion}${text.slice(end)}`;
  return { text: nextText, cursor: start + insertion.length };
}

export function formatRelativeTimestamp(iso: string, nowMs = Date.now()): string {
  const parsed = Date.parse(iso);
  if (Number.isNaN(parsed)) return "";
  const diffSecs = Math.floor((nowMs - parsed) / 1000);
  if (diffSecs < 45) return "just now";
  if (diffSecs < 3600) return `${Math.floor(diffSecs / 60)}m ago`;
  if (diffSecs < 86_400) return `${Math.floor(diffSecs / 3600)}h ago`;
  const date = new Date(parsed);
  return date.toLocaleDateString(undefined, { month: "short", day: "numeric" });
}

export function readStoredCommsDraft(): string {
  try {
    return window.localStorage.getItem(COMMS_DRAFT_STORAGE_KEY) ?? "";
  } catch {
    return "";
  }
}

export function writeStoredCommsDraft(draft: string): void {
  try {
    if (draft) {
      window.localStorage.setItem(COMMS_DRAFT_STORAGE_KEY, draft);
    } else {
      window.localStorage.removeItem(COMMS_DRAFT_STORAGE_KEY);
    }
  } catch {
    // Ignore storage errors (private browsing / quota)
  }
}
