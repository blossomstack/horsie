import type { Space, UserInboxItem, UserInboxKind, UserInboxStatus, UserInboxUrgency } from "../../api";
import type { AppRoute } from "../../state";
import { isSecretsSettingsLink, parseSettingsDeepLink } from "../../state/router";

export type InboxTab = "open" | "done" | "all";

export type ParsedDeepLink =
  | { type: "route"; route: AppRoute }
  | { type: "external"; url: string }
  | null;

export function urgencyRank(urgency: UserInboxUrgency): number {
  switch (urgency) {
    case "Urgent":
      return 3;
    case "High":
      return 2;
    case "Normal":
      return 1;
    case "Low":
      return 0;
  }
}

export function urgencyLabel(urgency: UserInboxUrgency): string {
  switch (urgency) {
    case "Urgent":
      return "Urgent";
    case "High":
      return "High";
    case "Normal":
      return "Normal";
    case "Low":
      return "Low";
  }
}

export function kindLabel(kind: UserInboxKind): string {
  switch (kind) {
    case "Approval":
      return "Approval";
    case "Decision":
      return "Decision";
    case "Credentials":
      return "Credentials";
    case "Review":
      return "Review";
    case "Action":
      return "Action";
  }
}

export function statusLabel(status: UserInboxStatus): string {
  switch (status) {
    case "Open":
      return "Open";
    case "Done":
      return "Done";
    case "Dismissed":
      return "Dismissed";
  }
}

export function matchesInboxTab(status: UserInboxStatus, tab: InboxTab): boolean {
  switch (tab) {
    case "open":
      return status === "Open";
    case "done":
      return status === "Done" || status === "Dismissed";
    case "all":
      return true;
  }
}

export function filterAndSortInboxItems(
  items: UserInboxItem[],
  tab: InboxTab,
  spaceFilter?: string | null,
): UserInboxItem[] {
  const sp = spaceFilter?.trim() || null;
  const filtered = items.filter((item) => {
    if (!matchesInboxTab(item.status, tab)) return false;
    if (sp && item.spaceId !== sp) return false;
    return true;
  });

  return [...filtered].sort((a, b) => {
    if (tab === "open") {
      const urgDiff = urgencyRank(b.urgency) - urgencyRank(a.urgency);
      if (urgDiff !== 0) return urgDiff;
      return b.createdAt.localeCompare(a.createdAt);
    }
    if (tab === "done") {
      const aTs = a.resolvedAt ?? a.updatedAt;
      const bTs = b.resolvedAt ?? b.updatedAt;
      return bTs.localeCompare(aTs);
    }
    // "all": Open items first (by urgency + createdAt), then resolved items (by resolvedAt/updatedAt DESC).
    const aOpen = a.status === "Open" ? 1 : 0;
    const bOpen = b.status === "Open" ? 1 : 0;
    if (aOpen !== bOpen) return bOpen - aOpen;
    if (aOpen === 1) {
      const urgDiff = urgencyRank(b.urgency) - urgencyRank(a.urgency);
      if (urgDiff !== 0) return urgDiff;
      return b.createdAt.localeCompare(a.createdAt);
    }
    const aTs = a.resolvedAt ?? a.updatedAt;
    const bTs = b.resolvedAt ?? b.updatedAt;
    return bTs.localeCompare(aTs);
  });
}

export function countItemsForTab(
  items: UserInboxItem[],
  tab: InboxTab,
  spaceFilter?: string | null,
): number {
  const sp = spaceFilter?.trim() || null;
  let count = 0;
  for (const item of items) {
    if (!matchesInboxTab(item.status, tab)) continue;
    if (sp && item.spaceId !== sp) continue;
    count += 1;
  }
  return count;
}

export function upsertInboxItem(
  items: UserInboxItem[],
  updated: UserInboxItem,
): UserInboxItem[] {
  const idx = items.findIndex((i) => i.id === updated.id);
  if (idx === -1) {
    return [updated, ...items];
  }
  const next = [...items];
  next[idx] = updated;
  return next;
}

export function linkButtonLabel(link: string): string {
  const trimmed = link.trim();
  if (/^(horsie|ti):\/\/page\//i.test(trimmed)) return "Open Page";
  if (/^(horsie|ti):\/\/issue\//i.test(trimmed)) return "Open Issue";
  if (/^(horsie|ti):\/\/session\//i.test(trimmed)) return "Open Chat";
  if (/^(horsie|ti):\/\/space\//i.test(trimmed)) return "Open Space";
  if (isSecretsSettingsLink(trimmed)) return "Open Secrets";
  if (/^(horsie|ti):\/\/settings\//i.test(trimmed)) return "Open Settings";
  return "Open Link";
}

/**
 * Parse `horsie://` (and legacy `ti://`) deep links into in-app `AppRoute` targets:
 * - `horsie://page/<id>` -> `{ kind: "page", pageId, spaceId? }`
 * - `horsie://issue/<Space>/<N>` -> `{ kind: "issues", spaceId, issueId }`
 * - `horsie://session/<id>` -> `{ kind: "session", spaceId, sessionId }`
 * - `horsie://space/<idOrName>` -> `{ kind: "maintainer", spaceId }` (or `horsie` for root)
 * - `horsie://settings/<tab>[?space=&name=]` -> `{ kind: "settings", tab, ... }`
 */
export function parseInboxDeepLink(
  link: string | undefined,
  spaces: Space[],
  fallbackSpaceId?: string,
): ParsedDeepLink {
  if (!link) return null;
  const trimmed = link.trim();
  if (!trimmed) return null;

  if (/^https?:\/\//i.test(trimmed)) {
    return { type: "external", url: trimmed };
  }

  const schemeMatch = trimmed.match(/^(?:horsie|ti):\/\/([^/]+)\/(.+)$/i);
  if (!schemeMatch) return null;

  const kind = schemeMatch[1].toLowerCase();
  const rest = schemeMatch[2].replace(/\/+$/, "");
  if (!rest) return null;

  const findSpace = (idOrName: string): Space | undefined => {
    const decoded = safeDecode(idOrName).trim();
    const lower = decoded.toLowerCase();
    return spaces.find(
      (s) => s.id === decoded || s.name.toLowerCase() === lower,
    );
  };

  if (kind === "page") {
    const pageId = safeDecode(rest.split("/")[0]);
    if (!pageId) return null;
    return {
      type: "route",
      route: { kind: "page", pageId, spaceId: fallbackSpaceId },
    };
  }

  if (kind === "issue") {
    const parts = rest.split("/").filter(Boolean);
    if (parts.length >= 2) {
      const spaceRef = parts[0];
      const issueRef = safeDecode(parts[1]).replace(/^#/, "");
      const matchedSpace = findSpace(spaceRef);
      const spaceId = matchedSpace?.id ?? fallbackSpaceId;
      if (!spaceId) return null;
      return {
        type: "route",
        route: { kind: "issues", spaceId, issueId: issueRef || undefined },
      };
    }
    if (parts.length === 1 && fallbackSpaceId) {
      return {
        type: "route",
        route: {
          kind: "issues",
          spaceId: fallbackSpaceId,
          issueId: safeDecode(parts[0]).replace(/^#/, "") || undefined,
        },
      };
    }
    return null;
  }

  if (kind === "session") {
    const parts = rest.split("/").filter(Boolean);
    // Support both `horsie://session/<sessionId>` and `horsie://session/<spaceId>/<sessionId>`
    const sessionId = safeDecode(parts.length >= 2 ? parts[1] : parts[0]);
    const explicitSpace = parts.length >= 2 ? findSpace(parts[0])?.id ?? safeDecode(parts[0]) : undefined;
    const spaceId = explicitSpace ?? fallbackSpaceId;
    if (!sessionId || !spaceId) return null;
    return {
      type: "route",
      route: { kind: "session", spaceId, sessionId },
    };
  }

  if (kind === "settings") {
    const route = parseSettingsDeepLink(schemeMatch[2], fallbackSpaceId);
    return route ? { type: "route", route } : null;
  }

  if (kind === "space") {
    const spaceRef = rest.split("/")[0];
    const matched = findSpace(spaceRef);
    if (!matched) {
      return fallbackSpaceId
        ? { type: "route", route: { kind: "maintainer", spaceId: fallbackSpaceId } }
        : null;
    }
    if (matched.isRoot) {
      return { type: "route", route: { kind: "horsie" } };
    }
    return { type: "route", route: { kind: "maintainer", spaceId: matched.id } };
  }

  return null;
}

function safeDecode(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

/**
 * Formats an RFC 3339 expiration timestamp as a compact live countdown label
 * (e.g. `"8m 42s left"`, `"42s left"`, or `"Timed out"` when elapsed).
 */
export function formatRemainingCountdown(expiresAt: string, nowMs = Date.now()): string | null {
  const parsed = Date.parse(expiresAt.trim());
  if (Number.isNaN(parsed)) return null;
  const remainingSecs = Math.floor((parsed - nowMs) / 1000);
  if (remainingSecs <= 0) return "Timed out";
  if (remainingSecs < 60) return `${remainingSecs}s left`;
  const mins = Math.floor(remainingSecs / 60);
  const secs = remainingSecs % 60;
  return `${mins}m ${String(secs).padStart(2, "0")}s left`;
}

export function formatApprovalArgsPreview(toolName: string, args: unknown): string {
  if (
    toolName === "bash" &&
    args &&
    typeof args === "object" &&
    "command" in args &&
    typeof (args as { command?: unknown }).command === "string"
  ) {
    return `$ ${(args as { command: string }).command}`;
  }
  try {
    return JSON.stringify(args, null, 2);
  } catch {
    return String(args ?? "");
  }
}

export function truncatePreview(text: string, maxChars: number): { text: string; truncated: boolean } {
  const chars = Array.from(text);
  if (chars.length <= maxChars) {
    return { text, truncated: false };
  }
  return { text: `${chars.slice(0, maxChars).join("")}…`, truncated: true };
}

export function hasOpenExpiringItems(items: UserInboxItem[]): boolean {
  return items.some(
    (item) =>
      item.status === "Open" &&
      Boolean(item.pendingApproval) &&
      Boolean(item.expiresAt?.trim()),
  );
}

export function isTimedOutNote(note?: string): boolean {
  return note?.trim() === "Timed out";
}
