import { LogOut, Monitor, Moon, Settings, Sun } from "lucide-react";
import { useAppStore, useTheme, type ThemePreference } from "../../state";

interface SettingsPlaceholderProps {
  spaceId?: string;
}

const THEME_OPTIONS: Array<{ value: ThemePreference; label: string; icon: typeof Sun }> = [
  { value: "light", label: "Light", icon: Sun },
  { value: "dark", label: "Dark", icon: Moon },
  { value: "system", label: "System", icon: Monitor },
];

export function SettingsPlaceholder({ spaceId }: SettingsPlaceholderProps) {
  const { spaces, authRequired, signOut } = useAppStore();
  const { preference, setPreference } = useTheme();
  const space = spaceId ? spaces.find((s) => s.id === spaceId) : undefined;

  return (
    <div className="mx-auto flex h-full max-w-2xl flex-col gap-6 overflow-y-auto px-6 py-8">
      <div>
        <div className="flex items-center gap-2.5">
          <Settings className="h-5 w-5 text-[var(--accent)]" />
          <h2 className="text-[18px] font-semibold tracking-tight text-[var(--text-primary)]">
            {space ? `${space.name} Settings` : "Settings"}
          </h2>
        </div>
        <p className="mt-1 text-[13px] text-[var(--text-secondary)]">
          {space
            ? `Workspace: ${space.workspaceDir}`
            : "Manage appearance, providers, external agents, MCP servers, and plugins."}
        </p>
      </div>

      <section className="rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] p-4">
        <h3 className="text-[13px] font-semibold text-[var(--text-primary)]">Appearance</h3>
        <p className="mt-0.5 text-[12px] text-[var(--text-secondary)]">
          Choose how Horsie looks in this browser.
        </p>
        <div className="mt-3 inline-flex rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-global)] p-1">
          {THEME_OPTIONS.map(({ value, label, icon: Icon }) => {
            const active = preference === value;
            return (
              <button
                key={value}
                type="button"
                onClick={() => setPreference(value)}
                className={`inline-flex items-center gap-1.5 rounded-md px-3 py-1.5 text-[12.5px] font-medium transition-colors cursor-pointer ${
                  active
                    ? "bg-[var(--bg-surface-elevated)] text-[var(--text-primary)] shadow-xs"
                    : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
                }`}
              >
                <Icon className="h-3.5 w-3.5" />
                {label}
              </button>
            );
          })}
        </div>
      </section>

      {authRequired && (
        <section className="rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] p-4">
          <div className="flex items-center justify-between gap-4">
            <div>
              <h3 className="text-[13px] font-semibold text-[var(--text-primary)]">
                Browser Session
              </h3>
              <p className="mt-0.5 text-[12px] text-[var(--text-secondary)]">
                Clear the HttpOnly session cookie and return to the sign-in screen.
              </p>
            </div>
            <button
              type="button"
              onClick={() => void signOut()}
              className="inline-flex items-center gap-1.5 rounded-lg border border-[var(--border-strong)] px-3 py-1.5 text-[12.5px] font-medium text-[var(--text-primary)] hover:bg-[var(--bg-hover)] cursor-pointer"
            >
              <LogOut className="h-3.5 w-3.5" />
              Sign Out
            </button>
          </div>
        </section>
      )}

      <div className="rounded-xl border border-dashed border-[var(--border-strong)] bg-[var(--bg-rail-space)] px-4 py-3 text-[12px] text-[var(--text-muted)]">
        Full provider configs, external agent auth, space permissions, memory, and plugin management
        arrive in Phase 6.
      </div>
    </div>
  );
}
