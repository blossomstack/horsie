import { useEffect, useState, type FormEvent } from "react";
import { Loader2, X } from "lucide-react";
import { useAppStore } from "../state";

export function CreateSpaceModal() {
  const { createSpaceOpen, setCreateSpaceOpen, createSpace } = useAppStore();
  const [name, setName] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!createSpaceOpen) {
      setName("");
      setError(null);
      setSubmitting(false);
    }
  }, [createSpaceOpen]);

  useEffect(() => {
    if (!createSpaceOpen) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setCreateSpaceOpen(false);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [createSpaceOpen, setCreateSpaceOpen]);

  if (!createSpaceOpen) return null;

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    const trimmed = name.trim();
    if (!trimmed) {
      setError("Space name is required.");
      return;
    }
    setSubmitting(true);
    setError(null);
    try {
      await createSpace(trimmed);
      setCreateSpaceOpen(false);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to create space.");
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby="create-space-title"
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/45 px-4 backdrop-blur-[2px]"
      onClick={(e) => {
        if (e.target === e.currentTarget) setCreateSpaceOpen(false);
      }}
    >
      <div
        className="w-full max-w-[25rem] rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)] p-5"
        style={{ boxShadow: "var(--shadow-lg)" }}
      >
        <div className="flex items-center justify-between">
          <h2 id="create-space-title" className="text-[0.9375rem] font-semibold text-[var(--text-primary)]">
            New Space
          </h2>
          <button
            type="button"
            onClick={() => setCreateSpaceOpen(false)}
            aria-label="Close modal"
            className="rounded-md p-1 text-[var(--text-muted)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] cursor-pointer"
          >
            <X className="h-4 w-4" />
          </button>
        </div>
        <p className="mt-1 text-[0.78125rem] text-[var(--text-secondary)]">
          Each space gets its own workspace directory, Kanban board, memory, and Maintainer bot.
        </p>

        <form onSubmit={handleSubmit} className="mt-4 space-y-4">
          <div>
            <label
              htmlFor="new-space-name"
              className="mb-1.5 block text-[0.75rem] font-medium text-[var(--text-secondary)]"
            >
              Space Name
            </label>
            <input
              id="new-space-name"
              type="text"
              autoFocus
              value={name}
              onChange={(e) => {
                setName(e.target.value);
                if (error) setError(null);
              }}
              placeholder="e.g. Payments, Research, Ops"
              disabled={submitting}
              className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-3 py-2 text-[0.84375rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)]"
            />
          </div>

          {error && (
            <p className="text-[0.78125rem]" style={{ color: "var(--status-danger-text)" }}>
              {error}
            </p>
          )}

          <div className="flex items-center justify-end gap-2 pt-1">
            <button
              type="button"
              onClick={() => setCreateSpaceOpen(false)}
              disabled={submitting}
              className="rounded-lg border border-[var(--border-subtle)] px-3 py-1.5 text-[0.8125rem] font-medium text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] cursor-pointer"
            >
              Cancel
            </button>
            <button
              type="submit"
              disabled={submitting || !name.trim()}
              className="inline-flex items-center gap-1.5 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[0.8125rem] font-medium text-white hover:bg-[var(--accent-hover)] disabled:opacity-55 cursor-pointer"
            >
              {submitting && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
              Create Space
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
