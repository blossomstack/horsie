import { useEffect, useMemo, useState } from "react";
import { Inbox, Radio, Search, Settings, Sparkles } from "lucide-react";
import { BotAvatar } from "../../components/BotAvatar";
import { useAppStore, useRouter, type AppRoute } from "../../state";

interface JumpItem {
  id: string;
  label: string;
  category: string;
  route: AppRoute;
  spaceId?: string;
}

export function QuickSwitcherPlaceholder() {
  const { quickSwitcherOpen, setQuickSwitcherOpen, userSpaces, botsBySpace } = useAppStore();
  const { navigate } = useRouter();
  const [query, setQuery] = useState("");
  const [selectedIndex, setSelectedIndex] = useState(0);

  useEffect(() => {
    if (!quickSwitcherOpen) {
      setQuery("");
      setSelectedIndex(0);
    }
  }, [quickSwitcherOpen]);

  const items = useMemo<JumpItem[]>(() => {
    const base: JumpItem[] = [
      { id: "hq:horsie", label: "Horsie", category: "HQ", route: { kind: "horsie" } },
      { id: "hq:inbox", label: "Inbox", category: "HQ", route: { kind: "inbox" } },
      { id: "hq:comms", label: "Comms", category: "HQ", route: { kind: "comms" } },
      { id: "hq:settings", label: "Settings", category: "App", route: { kind: "settings" } },
    ];
    for (const s of userSpaces) {
      base.push({
        id: `space:${s.id}`,
        label: s.name,
        category: "Space",
        route: { kind: "maintainer", spaceId: s.id },
        spaceId: s.id,
      });
    }
    const q = query.trim().toLowerCase();
    if (!q) return base;
    return base.filter(
      (item) =>
        item.label.toLowerCase().includes(q) || item.category.toLowerCase().includes(q),
    );
  }, [userSpaces, query]);

  useEffect(() => {
    setSelectedIndex(0);
  }, [query]);

  useEffect(() => {
    if (!quickSwitcherOpen) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        setQuickSwitcherOpen(false);
      } else if (e.key === "ArrowDown") {
        e.preventDefault();
        setSelectedIndex((i) => (items.length === 0 ? 0 : (i + 1) % items.length));
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        setSelectedIndex((i) =>
          items.length === 0 ? 0 : (i - 1 + items.length) % items.length,
        );
      } else if (e.key === "Enter" && items[selectedIndex]) {
        e.preventDefault();
        navigate(items[selectedIndex].route);
        setQuickSwitcherOpen(false);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [quickSwitcherOpen, items, selectedIndex, navigate, setQuickSwitcherOpen]);

  if (!quickSwitcherOpen) return null;

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label="Quick Switcher"
      className="fixed inset-0 z-50 flex items-start justify-center bg-black/45 px-4 pt-[14vh] backdrop-blur-[2px]"
      onClick={(e) => {
        if (e.target === e.currentTarget) setQuickSwitcherOpen(false);
      }}
    >
      <div
        className="w-full max-w-[480px] overflow-hidden rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)]"
        style={{ boxShadow: "var(--shadow-lg)" }}
      >
        <div className="flex items-center gap-2.5 border-b border-[var(--border-subtle)] px-3.5 py-2.5">
          <Search className="h-4 w-4 shrink-0 text-[var(--text-muted)]" />
          <input
            type="text"
            autoFocus
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="Jump to space, HQ view, or settings…"
            className="w-full bg-transparent text-[13.5px] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:outline-none"
          />
          <kbd className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 text-[10.5px] text-[var(--text-muted)]">
            ESC
          </kbd>
        </div>

        <div className="max-h-[320px] overflow-y-auto p-1.5">
          {items.length === 0 ? (
            <div className="px-3 py-8 text-center text-[12.5px] text-[var(--text-muted)]">
              No matches for “{query}”
            </div>
          ) : (
            items.map((item, idx) => {
              const active = idx === selectedIndex;
              return (
                <button
                  key={item.id}
                  type="button"
                  onMouseEnter={() => setSelectedIndex(idx)}
                  onClick={() => {
                    navigate(item.route);
                    setQuickSwitcherOpen(false);
                  }}
                  className={`flex w-full items-center justify-between gap-2.5 rounded-lg px-2.5 py-2 text-left text-[13px] transition-colors cursor-pointer ${
                    active
                      ? "bg-[var(--bg-active)] text-[var(--text-primary)]"
                      : "text-[var(--text-secondary)] hover:bg-[var(--bg-hover)]"
                  }`}
                >
                  <span className="flex min-w-0 items-center gap-2.5">
                    {item.spaceId ? (
                      <BotAvatar
                        bot={botsBySpace[item.spaceId]}
                        fallbackLabel={item.label}
                        size={18}
                      />
                    ) : item.id === "hq:horsie" ? (
                      <Sparkles className="h-4 w-4 text-[var(--accent)]" />
                    ) : item.id === "hq:inbox" ? (
                      <Inbox className="h-4 w-4 text-[var(--text-muted)]" />
                    ) : item.id === "hq:comms" ? (
                      <Radio className="h-4 w-4 text-[var(--text-muted)]" />
                    ) : (
                      <Settings className="h-4 w-4 text-[var(--text-muted)]" />
                    )}
                    <span className="truncate font-medium text-[var(--text-primary)]">
                      {item.label}
                    </span>
                  </span>
                  <span className="shrink-0 text-[11px] text-[var(--text-muted)]">
                    {item.category}
                  </span>
                </button>
              );
            })
          )}
        </div>
      </div>
    </div>
  );
}
