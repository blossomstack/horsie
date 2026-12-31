import { Radio } from "lucide-react";

export function CommsPlaceholder() {
  return (
    <div className="flex h-full flex-col items-center justify-center px-6 text-center">
      <div className="max-w-md">
        <div className="mx-auto flex h-12 w-12 items-center justify-center rounded-2xl border border-[var(--border-subtle)] bg-[var(--bg-surface)]">
          <Radio className="h-5 w-5 text-[var(--accent)]" />
        </div>
        <h2 className="mt-4 text-[17px] font-semibold tracking-tight text-[var(--text-primary)]">
          Comms
        </h2>
        <p className="mt-1.5 text-[13px] leading-relaxed text-[var(--text-secondary)]">
          Unified group chat and inter-space message feed across Horsie and every space Maintainer.
        </p>
        <div className="mt-5 inline-flex items-center gap-2 rounded-full border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-3 py-1 text-[11.5px] text-[var(--text-muted)]">
          <span className="h-1.5 w-1.5 rounded-full bg-[var(--accent)]" />
          Live Comms feed &amp; @mention routing arrive in Phase 4
        </div>
      </div>
    </div>
  );
}
