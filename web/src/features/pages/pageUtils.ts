import type { Message, Space } from "../../api";
import type {
  ChoiceBlock,
  Page,
  PageBlockResponse,
  PageResponseEntry,
  PageSection,
} from "../../api/pages";
import type { AppRoute } from "../../state";
import { parseSettingsDeepLink } from "../../state/router";

export type PageDraftMap = Record<string, PageBlockResponse>;

export interface SectionChoiceProgress {
  answered: number;
  total: number;
  requiredTotal: number;
  requiredMissing: number;
}

export interface PageValidationResult {
  valid: boolean;
  missingByBlockId: Record<string, string>;
  missingCount: number;
  firstMissingSectionIndex: number | null;
  firstMissingBlockId: string | null;
}

export type SafeLinkTarget =
  | { kind: "route"; route: AppRoute }
  | { kind: "external"; url: string }
  | null;

const SAFE_SEGMENT_RE = /^[A-Za-z0-9._-]+$/;

/**
 * Validates that an image `assetUrl` strictly matches `/api/v1/pages/{pageId}/assets/{assetId}`
 * with safe path segments (no traversal, no queries/fragments, no external origins).
 */
export function isSafePageAssetUrl(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed || trimmed.includes("?") || trimmed.includes("#")) return false;
  if (!trimmed.startsWith("/api/v1/pages/")) return false;
  const rest = trimmed.slice("/api/v1/pages/".length);
  const parts = rest.split("/assets/");
  if (parts.length !== 2) return false;
  const [pageId, assetId] = parts;
  if (!pageId || !assetId) return false;
  if (
    pageId === "." ||
    pageId === ".." ||
    pageId.includes("..") ||
    assetId === "." ||
    assetId === ".." ||
    assetId.includes("..")
  ) {
    return false;
  }
  return SAFE_SEGMENT_RE.test(pageId) && SAFE_SEGMENT_RE.test(assetId);
}

/**
 * Returns true when a choice block has a substantive answer in `resp`.
 */
export function isChoiceAnswered(
  block: ChoiceBlock,
  resp?: PageBlockResponse,
): boolean {
  if (!resp) return false;
  switch (block.kind) {
    case "Single":
    case "Multi":
      return Array.isArray(resp.selected) && resp.selected.some((s) => s.trim().length > 0);
    case "Confirm":
      return typeof resp.confirmed === "boolean";
    case "Text":
      return typeof resp.text === "string" && resp.text.trim().length > 0;
  }
}

/**
 * Computes the default response for a choice block when no saved answer exists.
 * Returns null if the block defines no default options.
 */
export function defaultResponseForChoice(block: ChoiceBlock): PageBlockResponse | null {
  const defaults = block.options.filter((opt) => opt.default);
  if (defaults.length === 0) return null;

  switch (block.kind) {
    case "Single":
      return { selected: [defaults[0].id] };
    case "Multi":
      return { selected: defaults.map((o) => o.id) };
    case "Confirm": {
      const first = defaults[0].id.trim().toLowerCase();
      const confirmed = !["no", "false", "deny", "0"].includes(first);
      return { confirmed };
    }
    case "Text":
      return { text: defaults[0].label || defaults[0].id };
  }
}

/**
 * Builds the initial draft map from a server `Page`:
 * - Preserves all saved `page.responses`.
 * - For Open pages, pre-selects `default` options on choice blocks that do not yet
 *   have a substantive saved response.
 */
export function buildInitialDraft(page: Page): PageDraftMap {
  const draft: PageDraftMap = {};
  for (const entry of page.responses) {
    draft[entry.blockId] = {
      ...(entry.response.selected ? { selected: [...entry.response.selected] } : {}),
      ...(entry.response.confirmed !== undefined ? { confirmed: entry.response.confirmed } : {}),
      ...(entry.response.text !== undefined ? { text: entry.response.text } : {}),
      ...(entry.response.note !== undefined ? { note: entry.response.note } : {}),
      ...(entry.response.updatedAt !== undefined ? { updatedAt: entry.response.updatedAt } : {}),
    };
  }

  if (page.status === "Open") {
    for (const section of page.sections) {
      for (const block of section.blocks) {
        if (block.type !== "Choice") continue;
        const choice = block.value;
        if (isChoiceAnswered(choice, draft[choice.id])) continue;
        const def = defaultResponseForChoice(choice);
        if (def) {
          draft[choice.id] = {
            ...draft[choice.id],
            ...def,
          };
        }
      }
    }
  }

  return draft;
}

/**
 * Collects all `ChoiceBlock` definitions in `page`, keyed by block ID.
 */
export function indexChoiceBlocks(page: Page): Map<string, ChoiceBlock> {
  const map = new Map<string, ChoiceBlock>();
  for (const section of page.sections) {
    for (const block of section.blocks) {
      if (block.type === "Choice") {
        map.set(block.value.id, block.value);
      }
    }
  }
  return map;
}

/**
 * Returns true if the page contains at least one Choice block.
 */
export function pageHasChoices(page: Page): boolean {
  return page.sections.some((sec) => sec.blocks.some((b) => b.type === "Choice"));
}

/**
 * Computes answered/total/required counts for a single section.
 */
export function sectionChoiceProgress(
  section: PageSection,
  draft: PageDraftMap,
): SectionChoiceProgress {
  let answered = 0;
  let total = 0;
  let requiredTotal = 0;
  let requiredMissing = 0;

  for (const block of section.blocks) {
    if (block.type !== "Choice") continue;
    const choice = block.value;
    total += 1;
    const isAnswered = isChoiceAnswered(choice, draft[choice.id]);
    if (isAnswered) answered += 1;
    if (choice.required) {
      requiredTotal += 1;
      if (!isAnswered) requiredMissing += 1;
    }
  }

  return { answered, total, requiredTotal, requiredMissing };
}

/**
 * Computes overall choice progress across all sections of the page.
 */
export function countPageChoices(
  page: Page,
  draft: PageDraftMap,
): SectionChoiceProgress {
  let answered = 0;
  let total = 0;
  let requiredTotal = 0;
  let requiredMissing = 0;

  for (const section of page.sections) {
    const p = sectionChoiceProgress(section, draft);
    answered += p.answered;
    total += p.total;
    requiredTotal += p.requiredTotal;
    requiredMissing += p.requiredMissing;
  }

  return { answered, total, requiredTotal, requiredMissing };
}

/**
 * Validates all `required` choice blocks against the current draft.
 */
export function validateRequiredChoices(
  page: Page,
  draft: PageDraftMap,
): PageValidationResult {
  const missingByBlockId: Record<string, string> = {};
  let firstMissingSectionIndex: number | null = null;
  let firstMissingBlockId: string | null = null;

  page.sections.forEach((section, sectionIdx) => {
    for (const block of section.blocks) {
      if (block.type !== "Choice") continue;
      const choice = block.value;
      if (!choice.required) continue;
      if (!isChoiceAnswered(choice, draft[choice.id])) {
        missingByBlockId[choice.id] = requiredErrorMessage(choice);
        if (firstMissingSectionIndex === null) {
          firstMissingSectionIndex = sectionIdx;
          firstMissingBlockId = choice.id;
        }
      }
    }
  });

  const missingCount = Object.keys(missingByBlockId).length;
  return {
    valid: missingCount === 0,
    missingByBlockId,
    missingCount,
    firstMissingSectionIndex,
    firstMissingBlockId,
  };
}

function requiredErrorMessage(choice: ChoiceBlock): string {
  switch (choice.kind) {
    case "Single":
      return "Please select an option before submitting.";
    case "Multi":
      return "Please select at least one option before submitting.";
    case "Confirm":
      return "Please choose Yes or No before submitting.";
    case "Text":
      return "Please enter a response before submitting.";
  }
}

/**
 * Serializes `draft` into canonical, server-validated `PageResponseEntry[]`:
 * - Sorted deterministically by `blockId`.
 * - Drops unknown / non-choice block IDs.
 * - Filters `selected` to valid option IDs; enforces max 1 for `Single`.
 * - Never sends `selected` for `Confirm` or `Text`.
 * - Omits empty entries that have neither an answer nor a non-blank note.
 */
export function serializeDraftResponses(
  page: Page,
  draft: PageDraftMap,
): PageResponseEntry[] {
  const choices = indexChoiceBlocks(page);
  const entries: PageResponseEntry[] = [];

  for (const blockId of Object.keys(draft).sort()) {
    const choice = choices.get(blockId);
    if (!choice) continue;
    const raw = draft[blockId];
    if (!raw) continue;

    const validOptionIds = new Set(choice.options.map((o) => o.id));
    const clean: PageBlockResponse = {};
    let hasValue = false;

    if (choice.kind === "Single") {
      const valid = (raw.selected ?? []).filter((id) => validOptionIds.has(id));
      if (valid.length > 0) {
        clean.selected = [valid[0]];
        hasValue = true;
      }
    } else if (choice.kind === "Multi") {
      const seen = new Set<string>();
      const valid: string[] = [];
      for (const id of raw.selected ?? []) {
        if (validOptionIds.has(id) && !seen.has(id)) {
          seen.add(id);
          valid.push(id);
        }
      }
      if (valid.length > 0) {
        clean.selected = valid;
        hasValue = true;
      }
    } else if (choice.kind === "Confirm") {
      if (typeof raw.confirmed === "boolean") {
        clean.confirmed = raw.confirmed;
        hasValue = true;
      }
    } else if (choice.kind === "Text") {
      if (typeof raw.text === "string" && raw.text.trim().length > 0) {
        clean.text = raw.text;
        hasValue = true;
      }
    }

    if (choice.allowNote && typeof raw.note === "string" && raw.note.trim().length > 0) {
      clean.note = raw.note.trim();
      hasValue = true;
    }

    if (hasValue) {
      entries.push({ blockId, response: clean });
    }
  }

  return entries;
}

/**
 * Merges a live SSE page update with the current local draft.
 * Preserves unsaved local edits for surviving choice block IDs while the page stays Open.
 */
export function mergeLivePageUpdate(
  updatedPage: Page,
  currentDraft: PageDraftMap,
  dirty: boolean,
): { draft: PageDraftMap; dirty: boolean } {
  const serverDraft = buildInitialDraft(updatedPage);
  if (!dirty || updatedPage.status !== "Open") {
    return { draft: serverDraft, dirty: false };
  }

  const surviving = indexChoiceBlocks(updatedPage);
  const merged: PageDraftMap = { ...serverDraft };
  for (const [blockId, resp] of Object.entries(currentDraft)) {
    if (surviving.has(blockId)) {
      merged[blockId] = resp;
    }
  }
  return { draft: merged, dirty: true };
}

/**
 * Formats a contextual Q&A prompt with an optional attached section/choice context chip.
 */
export function formatQaContextPrompt(
  contextChip: string | null | undefined,
  question: string,
): string {
  const body = question.trim();
  const chip = contextChip?.trim();
  if (!chip) return body;
  return `[Re: ${chip}]\n${body}`;
}

/**
 * Extracts readable text content from a session `Message` for the Q&A drawer.
 */
export function extractMessageText(message: Message): string {
  return message.content
    .filter((block): block is { type: "Text"; value: { text: string } } => block.type === "Text")
    .map((block) => block.value.text)
    .join("\n")
    .trim();
}

/**
 * Parses a link href into a safe in-app `AppRoute` (`horsie://` / legacy `ti://`) or
 * safe external URL (`http://`, `https://`, `mailto:`). Returns `null` for unsafe schemes
 * like `javascript:` or `data:`.
 */
export function parseSafeLinkTarget(
  href: string,
  spaces: Space[],
  fallbackSpaceId?: string,
): SafeLinkTarget {
  const trimmed = href.trim();
  if (!trimmed) return null;

  if (/^(?:https?:\/\/|mailto:)/i.test(trimmed)) {
    return { kind: "external", url: trimmed };
  }

  const schemeMatch = trimmed.match(/^(?:horsie|ti):\/\/([^/]+)\/(.+)$/i);
  if (!schemeMatch) return null;

  const kind = schemeMatch[1].toLowerCase();
  const rawRest = schemeMatch[2].split(/[?#]/)[0].replace(/\/+$/, "");
  if (!rawRest) return null;

  const findSpace = (idOrName: string): Space | undefined => {
    const decoded = safeDecode(idOrName).trim();
    const lower = decoded.toLowerCase();
    return spaces.find((s) => s.id === decoded || s.name.toLowerCase() === lower);
  };

  if (kind === "page") {
    const pageId = safeDecode(rawRest).trim();
    if (!pageId || pageId.includes("/")) return null;
    return { kind: "route", route: { kind: "page", pageId, spaceId: fallbackSpaceId } };
  }

  if (kind === "session") {
    const sessionId = safeDecode(rawRest).trim();
    const spaceId = fallbackSpaceId ?? spaces.find((s) => !s.isRoot)?.id ?? spaces[0]?.id;
    if (!sessionId || !spaceId) return null;
    return { kind: "route", route: { kind: "session", spaceId, sessionId } };
  }

  if (kind === "issue") {
    const parts = rawRest.split("/").filter(Boolean);
    if (parts.length >= 2) {
      const space = findSpace(parts[0]);
      const spaceId = space?.id ?? fallbackSpaceId;
      if (!spaceId) return null;
      return {
        kind: "route",
        route: { kind: "issues", spaceId, issueId: safeDecode(parts[1]) },
      };
    }
    if (parts.length === 1 && fallbackSpaceId) {
      return {
        kind: "route",
        route: { kind: "issues", spaceId: fallbackSpaceId, issueId: safeDecode(parts[0]) },
      };
    }
    return null;
  }

  if (kind === "settings") {
    const route = parseSettingsDeepLink(schemeMatch[2], fallbackSpaceId);
    return route ? { kind: "route", route } : null;
  }

  if (kind === "space") {
    const space = findSpace(rawRest);
    if (!space) return null;
    if (space.isRoot) return { kind: "route", route: { kind: "horsie" } };
    return { kind: "route", route: { kind: "maintainer", spaceId: space.id } };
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

export function formatShortTimestamp(iso?: string): string {
  if (!iso) return "";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  return date.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
  });
}
