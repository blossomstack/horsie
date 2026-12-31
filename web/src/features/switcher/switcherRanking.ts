import type { AppRoute } from "../../state";

export type SwitcherCategory = "HQ" | "View" | "Space" | "Session" | "Issue" | "Page" | "Settings";

export interface SwitcherItem {
  id: string;
  label: string;
  category: SwitcherCategory;
  route: AppRoute;
  /** Secondary text (space name, issue ref, …); matched with lower weight. */
  detail?: string;
  /** Extra search terms (e.g. `#12`, `Space/12`). */
  keywords?: string[];
  spaceId?: string;
  /** Recency (ms since epoch) for tie-breaking; newer ranks higher. */
  updatedAt?: number;
}

const CATEGORY_WEIGHT: Record<SwitcherCategory, number> = {
  HQ: 6,
  Space: 5,
  View: 4,
  Settings: 3,
  Session: 2,
  Issue: 2,
  Page: 1,
};

function isBoundary(text: string, index: number): boolean {
  if (index === 0) return true;
  const prev = text[index - 1];
  return /[\s\-_/.:#(]/.test(prev) || (prev === prev.toLowerCase() && text[index] !== text[index].toLowerCase());
}

/**
 * Scores how well `query` matches `text` (higher is better, `null` = no match).
 *
 * Tiers: exact > prefix > word-boundary substring > substring > in-order subsequence.
 * Subsequence matches reward consecutive runs and word-boundary hits and penalize gaps.
 */
export function fuzzyScore(query: string, text: string): number | null {
  const q = query.trim().toLowerCase();
  if (!q) return 0;
  const t = text.toLowerCase();
  if (!t) return null;

  if (t === q) return 1000;
  if (t.startsWith(q)) return 800 - Math.min(t.length - q.length, 100);

  const idx = t.indexOf(q);
  if (idx >= 0) {
    // Prefer a boundary occurrence anywhere in the text.
    let pos = idx;
    while (pos >= 0) {
      if (isBoundary(text, pos)) return 600 - Math.min(pos, 100);
      pos = t.indexOf(q, pos + 1);
    }
    return 400 - Math.min(idx, 100);
  }

  // In-order subsequence match: score a greedy pass and a word-boundary-preferring pass
  // (so "kb" matches the B of "Kanban Board", not the inner b of "Kanban").
  const greedy = subsequenceScore(q, text, t, false);
  if (greedy === null) return null;
  const boundary = subsequenceScore(q, text, t, true) ?? greedy;
  return Math.max(1, Math.min(Math.max(greedy, boundary), 300));
}

function subsequenceScore(q: string, text: string, t: string, preferBoundary: boolean): number | null {
  let score = 0;
  let ti = 0;
  let run = 0;
  let lastMatch = -1;
  for (const ch of q) {
    if (ch === " ") continue;
    let found = -1;
    if (preferBoundary) {
      for (let i = ti; i < t.length; i++) {
        if (t[i] === ch && isBoundary(text, i)) {
          found = i;
          break;
        }
      }
    }
    if (found < 0) found = t.indexOf(ch, ti);
    if (found < 0) return null;
    ti = found + 1;
    if (lastMatch >= 0 && found === lastMatch + 1) {
      run++;
      score += 6 + run * 2;
    } else {
      run = 0;
      score += 2;
      if (lastMatch >= 0) score -= Math.min(found - lastMatch - 1, 6);
    }
    if (isBoundary(text, found)) score += 8;
    lastMatch = found;
  }
  return score;
}

export interface RankedSwitcherItem extends SwitcherItem {
  score: number;
}

/**
 * Ranks items against the query. With an empty query, items keep a stable
 * "category weight → recency → label" order and are capped at `limit`.
 */
export function rankSwitcherItems(
  items: SwitcherItem[],
  query: string,
  limit = 50,
): RankedSwitcherItem[] {
  const q = query.trim();
  const ranked: RankedSwitcherItem[] = [];
  for (const item of items) {
    if (!q) {
      ranked.push({ ...item, score: 0 });
      continue;
    }
    const candidates: number[] = [];
    const labelScore = fuzzyScore(q, item.label);
    if (labelScore !== null) candidates.push(labelScore + 50);
    for (const kw of item.keywords ?? []) {
      const s = fuzzyScore(q, kw);
      if (s !== null) candidates.push(s + 40);
    }
    if (item.detail) {
      const s = fuzzyScore(q, item.detail);
      if (s !== null) candidates.push(Math.floor(s / 3));
    }
    // "space name + label" lets "dev build" match "Build Web UX" in space "HorsieDev".
    if (item.detail && labelScore === null) {
      const s = fuzzyScore(q, `${item.detail} ${item.label}`);
      if (s !== null) candidates.push(Math.floor(s / 2));
    }
    const cat = fuzzyScore(q, item.category);
    if (cat !== null && cat >= 800) candidates.push(100);
    if (candidates.length === 0) continue;
    ranked.push({ ...item, score: Math.max(...candidates) + CATEGORY_WEIGHT[item.category] });
  }

  ranked.sort((a, b) => {
    if (b.score !== a.score) return b.score - a.score;
    if (!q) {
      const cw = CATEGORY_WEIGHT[b.category] - CATEGORY_WEIGHT[a.category];
      if (cw !== 0) return cw;
    }
    const recency = (b.updatedAt ?? 0) - (a.updatedAt ?? 0);
    if (recency !== 0) return recency;
    return a.label.localeCompare(b.label);
  });
  return ranked.slice(0, limit);
}

/**
 * Parses the quick-create command: `+ Fix login bug` or `new issue: Fix login bug`.
 * Returns the trimmed title or `null` if the query isn't a create command.
 */
export function parseQuickCreateIssue(query: string): string | null {
  const m = /^(?:\+|new issue:?|issue:)\s*(.+)$/i.exec(query.trim());
  const title = m?.[1]?.trim();
  return title ? title : null;
}
