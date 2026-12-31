import { useState, type FormEvent } from "react";
import { AlertCircle, ArrowRight, Eye, EyeOff, Loader2, Lock, Moon, Sun } from "lucide-react";
import { ApiError } from "../api";
import { useAppStore, useTheme } from "../state";
import { HorsieLogo } from "./HorsieLogo";

export function AuthGate() {
  const { signIn } = useAppStore();
  const { resolvedTheme, toggleTheme } = useTheme();
  const [token, setToken] = useState("");
  const [showToken, setShowToken] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    const trimmed = token.trim();
    if (!trimmed) {
      setError("Enter your server token to continue.");
      return;
    }

    setSubmitting(true);
    setError(null);
    try {
      await signIn(trimmed);
    } catch (err) {
      if (err instanceof ApiError && err.status === 401) {
        setError("That token wasn't accepted by the server. Double-check and try again.");
      } else if (err instanceof Error) {
        setError(err.message);
      } else {
        setError("Unable to reach the Horsie server.");
      }
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="relative flex h-full w-full items-center justify-center bg-[var(--bg-rail-global)] px-4">
      <button
        type="button"
        onClick={toggleTheme}
        aria-label={resolvedTheme === "dark" ? "Switch to light theme" : "Switch to dark theme"}
        className="absolute right-4 top-4 inline-flex h-8 w-8 items-center justify-center rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-surface)] text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] transition-colors cursor-pointer"
      >
        {resolvedTheme === "dark" ? <Sun className="h-4 w-4" /> : <Moon className="h-4 w-4" />}
      </button>

      <div
        className="w-full max-w-[24.375rem] rounded-2xl border border-[var(--border-subtle)] bg-[var(--bg-surface-elevated)] p-7"
        style={{ boxShadow: "var(--shadow-lg)" }}
      >
        <div className="flex flex-col items-center text-center">
          <HorsieLogo size={44} />
          <h1 className="mt-4 text-[1.125rem] font-semibold tracking-tight text-[var(--text-primary)]">
            Sign in to Horsie
          </h1>
          <p className="mt-1.5 text-[0.8125rem] text-[var(--text-secondary)]">
            Enter your server access token to start a secure browser session.
          </p>
        </div>

        <form onSubmit={handleSubmit} className="mt-6 space-y-4">
          <div>
            <label
              htmlFor="horsie-token-input"
              className="mb-1.5 flex items-center gap-1.5 text-[0.75rem] font-medium text-[var(--text-secondary)]"
            >
              <Lock className="h-3.5 w-3.5 text-[var(--text-muted)]" />
              Server Token
            </label>
            <div className="relative">
              <input
                id="horsie-token-input"
                type={showToken ? "text" : "password"}
                autoComplete="current-password"
                autoFocus
                spellCheck={false}
                value={token}
                onChange={(e) => {
                  setToken(e.target.value);
                  if (error) setError(null);
                }}
                placeholder="ti_..."
                disabled={submitting}
                className="w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] py-2 pl-3 pr-9 font-mono text-[0.8125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)] transition-colors"
              />
              <button
                type="button"
                onClick={() => setShowToken((v) => !v)}
                aria-label={showToken ? "Hide token" : "Show token"}
                className="absolute right-2 top-1/2 -translate-y-1/2 rounded p-1 text-[var(--text-muted)] hover:text-[var(--text-primary)] cursor-pointer"
              >
                {showToken ? <EyeOff className="h-4 w-4" /> : <Eye className="h-4 w-4" />}
              </button>
            </div>
          </div>

          {error && (
            <div
              role="alert"
              className="flex items-start gap-2 rounded-lg border px-3 py-2 text-[0.78125rem]"
              style={{
                backgroundColor: "var(--status-danger-bg)",
                borderColor: "var(--status-danger-border)",
                color: "var(--status-danger-text)",
              }}
            >
              <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
              <span>{error}</span>
            </div>
          )}

          <button
            type="submit"
            disabled={submitting}
            className="flex w-full items-center justify-center gap-2 rounded-lg bg-[var(--accent)] px-4 py-2.5 text-[0.84375rem] font-medium text-white hover:bg-[var(--accent-hover)] disabled:opacity-60 transition-colors cursor-pointer"
          >
            {submitting ? (
              <>
                <Loader2 className="h-4 w-4 animate-spin" />
                Signing in…
              </>
            ) : (
              <>
                Continue
                <ArrowRight className="h-4 w-4" />
              </>
            )}
          </button>
        </form>

        <p className="mt-5 text-center text-[0.71875rem] leading-relaxed text-[var(--text-muted)]">
          Stored in an <code className="rounded bg-[var(--bg-kbd)] px-1 py-0.5">HttpOnly</code>{" "}
          cookie — your token never appears in URLs. Find your local token in{" "}
          <code className="rounded bg-[var(--bg-kbd)] px-1 py-0.5">server.token</code>.
        </p>
      </div>
    </div>
  );
}
