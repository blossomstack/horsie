import { useState, type ReactNode } from "react";
import { AlertCircle, AlertTriangle, Check, Info, Loader2, Plus, RotateCcw, X } from "lucide-react";
import type { AgentTarget, ProviderInfo, ThinkingLevel } from "../../api";
import type { ExternalAgentsConfig } from "../../api/settings";

export const THINKING_LEVELS: ThinkingLevel[] = ["Off", "Low", "Medium", "High"];

/**
 * Arrow/Home/End keys for a `role="radiogroup"` of `role="radio"` buttons (ARIA radio pattern):
 * moves the selection and focus. Pair with `tabIndex={checked ? 0 : -1}` on each radio.
 */
export function radioGroupKeyDown<T>(
  e: React.KeyboardEvent<HTMLElement>,
  values: readonly T[],
  current: T,
  select: (value: T) => void,
) {
  const last = values.length - 1;
  const at = Math.max(0, values.indexOf(current));
  const next =
    e.key === "ArrowRight" || e.key === "ArrowDown"
      ? at === last ? 0 : at + 1
      : e.key === "ArrowLeft" || e.key === "ArrowUp"
        ? at === 0 ? last : at - 1
        : e.key === "Home"
          ? 0
          : e.key === "End"
            ? last
            : null;
  if (next === null) return;
  e.preventDefault();
  select(values[next]);
  e.currentTarget.querySelectorAll<HTMLElement>('[role="radio"]')[next]?.focus();
}

export function SettingsPageHeader({
  title,
  description,
  actions,
}: {
  title: string;
  description?: string;
  actions?: ReactNode;
}) {
  return (
    <div className="flex flex-wrap items-start justify-between gap-4 border-b border-[var(--border-subtle)] pb-4">
      <div className="min-w-0">
        <h2 className="text-[1.125rem] font-semibold tracking-tight text-[var(--text-primary)]">
          {title}
        </h2>
        {description && (
          <p className="mt-1 text-[0.8125rem] text-[var(--text-secondary)]">{description}</p>
        )}
      </div>
      {actions && <div className="flex shrink-0 items-center gap-2">{actions}</div>}
    </div>
  );
}

export function SettingsCard({
  title,
  description,
  badge,
  actions,
  children,
}: {
  title: string;
  description?: string;
  badge?: ReactNode;
  actions?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] p-4 sm:p-5">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0">
          <div className="flex items-center gap-2">
            <h3 className="text-[0.84375rem] font-semibold text-[var(--text-primary)]">{title}</h3>
            {badge}
          </div>
          {description && (
            <p className="mt-0.5 text-[0.75rem] text-[var(--text-secondary)]">{description}</p>
          )}
        </div>
        {actions && <div className="flex shrink-0 items-center gap-2">{actions}</div>}
      </div>
      <div className="mt-4">{children}</div>
    </section>
  );
}

export function FieldLabel({
  label,
  hint,
  htmlFor,
  children,
}: {
  label: string;
  hint?: string;
  htmlFor?: string;
  children: ReactNode;
}) {
  return (
    <div className="space-y-1.5">
      <div className="flex items-baseline justify-between gap-2">
        <label
          htmlFor={htmlFor}
          className="block text-[0.75rem] font-medium text-[var(--text-primary)]"
        >
          {label}
        </label>
        {hint && <span className="text-[0.6875rem] text-[var(--text-muted)]">{hint}</span>}
      </div>
      {children}
    </div>
  );
}

export const INPUT_CLASS =
  "w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-3 py-1.5 text-[0.8125rem] text-[var(--text-primary)] placeholder:text-[var(--text-muted)] focus:border-[var(--accent)] focus:outline-none disabled:opacity-50";

export const SELECT_CLASS =
  "w-full rounded-lg border border-[var(--border-strong)] bg-[var(--bg-input)] px-2.5 py-1.5 text-[0.8125rem] text-[var(--text-primary)] focus:border-[var(--accent)] focus:outline-none disabled:opacity-50";

export const BTN_PRIMARY =
  "inline-flex items-center justify-center gap-1.5 rounded-lg bg-[var(--accent)] px-3.5 py-1.5 text-[0.78125rem] font-medium text-white hover:bg-[var(--accent-hover)] disabled:opacity-50 transition-colors cursor-pointer";

export const BTN_SECONDARY =
  "inline-flex items-center justify-center gap-1.5 rounded-lg border border-[var(--border-strong)] bg-[var(--bg-surface)] px-3 py-1.5 text-[0.78125rem] font-medium text-[var(--text-primary)] hover:bg-[var(--bg-hover)] disabled:opacity-50 transition-colors cursor-pointer";

export const BTN_DANGER =
  "inline-flex items-center justify-center gap-1.5 rounded-lg border border-[var(--status-danger-border)] bg-[var(--status-danger-bg)] px-3 py-1.5 text-[0.78125rem] font-medium text-[var(--status-danger-text)] hover:opacity-90 disabled:opacity-50 transition-opacity cursor-pointer";

export function ToggleSwitch({
  checked,
  onChange,
  disabled,
  ariaLabel,
  id,
}: {
  checked: boolean;
  onChange: (next: boolean) => void;
  disabled?: boolean;
  ariaLabel: string;
  id?: string;
}) {
  return (
    <button
      id={id}
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={ariaLabel}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={`relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors cursor-pointer disabled:opacity-50 ${
        checked
          ? "border-[var(--accent)] bg-[var(--accent)]"
          : "border-[var(--border-strong)] bg-[var(--bg-kbd)]"
      }`}
    >
      <span
        className={`inline-block h-3.5 w-3.5 transform rounded-full bg-white shadow-xs transition-transform ${
          checked ? "translate-x-4" : "translate-x-0.5"
        }`}
      />
    </button>
  );
}

export function StatusBadge({
  tone,
  children,
}: {
  tone: "success" | "warning" | "danger" | "neutral" | "accent";
  children: ReactNode;
}) {
  const styles: Record<typeof tone, React.CSSProperties> = {
    success: {
      backgroundColor: "rgba(22, 163, 74, 0.14)",
      color: "var(--status-running)",
    },
    warning: {
      backgroundColor: "var(--status-warning-bg)",
      color: "var(--status-warning-text)",
      border: "1px solid var(--status-warning-border)",
    },
    danger: {
      backgroundColor: "var(--status-danger-bg)",
      color: "var(--status-danger-text)",
      border: "1px solid var(--status-danger-border)",
    },
    accent: {
      backgroundColor: "var(--accent-soft)",
      color: "var(--accent-text)",
    },
    neutral: {
      backgroundColor: "var(--bg-kbd)",
      color: "var(--text-secondary)",
    },
  };
  return (
    <span
      className="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[0.6875rem] font-medium leading-tight"
      style={styles[tone]}
    >
      {children}
    </span>
  );
}

export function BannerIcon({ tone }: { tone: "error" | "warning" | "success" | "info" }) {
  const cls = "h-3.5 w-3.5 shrink-0";
  switch (tone) {
    case "error":
      return <AlertCircle className={cls} data-icon="alert-circle" aria-hidden />;
    case "warning":
      return <AlertTriangle className={cls} data-icon="alert-triangle" aria-hidden />;
    case "success":
      return <Check className={cls} data-icon="check" aria-hidden />;
    case "info":
      return <Info className={cls} data-icon="info" aria-hidden />;
  }
}

export function InlineBanner({
  tone,
  message,
  onDismiss,
}: {
  tone: "error" | "warning" | "success" | "info";
  message: string;
  onDismiss?: () => void;
}) {
  const style: React.CSSProperties =
    tone === "error"
      ? {
          backgroundColor: "var(--status-danger-bg)",
          borderColor: "var(--status-danger-border)",
          color: "var(--status-danger-text)",
        }
      : tone === "warning"
        ? {
            backgroundColor: "var(--status-warning-bg)",
            borderColor: "var(--status-warning-border)",
            color: "var(--status-warning-text)",
          }
        : tone === "success"
        ? {
            backgroundColor: "rgba(22, 163, 74, 0.1)",
            borderColor: "rgba(22, 163, 74, 0.3)",
            color: "var(--status-running)",
          }
        : {
            backgroundColor: "var(--accent-soft)",
            borderColor: "var(--border-subtle)",
            color: "var(--accent-text)",
          };
  return (
    <div
      role={tone === "error" ? "alert" : "status"}
      className="flex items-center justify-between gap-2 rounded-lg border px-3 py-2 text-[0.78125rem]"
      style={style}
    >
      <span className="flex items-center gap-2 min-w-0">
        <BannerIcon tone={tone} />
        <span className="break-words">{message}</span>
      </span>
      {onDismiss && (
        <button
          type="button"
          onClick={onDismiss}
          aria-label="Dismiss message"
          className="rounded p-0.5 hover:bg-black/10 cursor-pointer"
        >
          <X className="h-3.5 w-3.5" />
        </button>
      )}
    </div>
  );
}

export function SaveBar({
  dirty,
  saving,
  onSave,
  onRevert,
  saveLabel = "Save Changes",
}: {
  dirty: boolean;
  saving: boolean;
  onSave: () => void;
  onRevert?: () => void;
  saveLabel?: string;
}) {
  return (
    <div className="flex flex-wrap items-center justify-end gap-2 pt-2">
      {onRevert && (
        <button
          type="button"
          disabled={!dirty || saving}
          onClick={onRevert}
          className={BTN_SECONDARY}
        >
          <RotateCcw className="h-3.5 w-3.5" />
          Revert
        </button>
      )}
      <button
        type="button"
        disabled={!dirty || saving}
        onClick={onSave}
        className={BTN_PRIMARY}
      >
        {saving ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Check className="h-3.5 w-3.5" />}
        {saving ? "Saving…" : saveLabel}
      </button>
    </div>
  );
}

export function TagListEditor({
  items,
  onChange,
  placeholder,
  addLabel = "Add",
  emptyText = "None configured.",
  normalize = (s: string) => s.trim(),
}: {
  items: string[];
  onChange: (next: string[]) => void;
  placeholder: string;
  addLabel?: string;
  emptyText?: string;
  normalize?: (value: string) => string;
}) {
  const [draft, setDraft] = useState("");

  const add = () => {
    const val = normalize(draft);
    if (!val) return;
    if (!items.includes(val)) {
      onChange([...items, val]);
    }
    setDraft("");
  };

  return (
    <div className="space-y-2">
      <div className="flex gap-2">
        <input
          type="text"
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              add();
            }
          }}
          placeholder={placeholder}
          className={INPUT_CLASS}
        />
        <button
          type="button"
          onClick={add}
          disabled={!draft.trim()}
          className={`${BTN_SECONDARY} shrink-0`}
        >
          <Plus className="h-3.5 w-3.5" />
          {addLabel}
        </button>
      </div>
      {items.length === 0 ? (
        <div className="text-[0.75rem] text-[var(--text-muted)]">{emptyText}</div>
      ) : (
        <div className="flex flex-wrap gap-1.5">
          {items.map((item) => (
            <span
              key={item}
              className="inline-flex items-center gap-1 rounded-md border border-[var(--border-subtle)] bg-[var(--bg-rail-space)] px-2 py-0.5 text-[0.75rem] text-[var(--text-primary)]"
            >
              <span className="max-w-[15rem] truncate">{item}</span>
              <button
                type="button"
                onClick={() => onChange(items.filter((x) => x !== item))}
                aria-label={`Remove ${item}`}
                className="rounded p-0.5 text-[var(--text-muted)] hover:text-[var(--status-danger)] cursor-pointer"
              >
                <X className="h-3 w-3" />
              </button>
            </span>
          ))}
        </div>
      )}
    </div>
  );
}

export type RuntimeSelectionKind = "inherit" | "ClaudeCode" | "Pi" | "Agy" | "Native";

export function targetToSelection(target?: AgentTarget): {
  kind: RuntimeSelectionKind;
  providerId: string;
  modelId: string;
} {
  if (!target) {
    return { kind: "inherit", providerId: "", modelId: "" };
  }
  switch (target.type) {
    case "ClaudeCode":
      return { kind: "ClaudeCode", providerId: "", modelId: target.value.model ?? "" };
    case "Pi":
      return { kind: "Pi", providerId: "", modelId: target.value.model ?? "" };
    case "Agy":
      return { kind: "Agy", providerId: "", modelId: target.value.model ?? "" };
    case "Native":
      return {
        kind: "Native",
        providerId: target.value.providerId,
        modelId: target.value.modelId,
      };
  }
}

export function selectionToTarget(
  kind: RuntimeSelectionKind,
  providerId: string,
  modelId: string,
): AgentTarget | undefined {
  const m = modelId.trim();
  switch (kind) {
    case "inherit":
      return undefined;
    case "ClaudeCode":
      return { type: "ClaudeCode", value: m ? { model: m } : {} };
    case "Pi":
      return { type: "Pi", value: m ? { model: m } : {} };
    case "Agy":
      return { type: "Agy", value: m ? { model: m } : {} };
    case "Native":
      if (!providerId.trim() || !m) return undefined;
      return { type: "Native", value: { providerId: providerId.trim(), modelId: m } };
  }
}

export function TargetSelector({
  value,
  onChange,
  providers,
  externalAgents,
  allowInherit = true,
  inheritLabel = "Inherit default",
  idPrefix = "target",
}: {
  value?: AgentTarget;
  onChange: (next: AgentTarget | undefined) => void;
  providers: ProviderInfo[];
  externalAgents?: ExternalAgentsConfig;
  allowInherit?: boolean;
  inheritLabel?: string;
  idPrefix?: string;
}) {
  const parsed = targetToSelection(value);

  const handleKindChange = (nextKind: RuntimeSelectionKind) => {
    if (nextKind === "inherit") {
      onChange(undefined);
    } else if (nextKind === "ClaudeCode") {
      onChange({
        type: "ClaudeCode",
        value: externalAgents?.claudeCode?.defaultModel
          ? { model: externalAgents.claudeCode.defaultModel }
          : {},
      });
    } else if (nextKind === "Pi") {
      onChange({
        type: "Pi",
        value: externalAgents?.pi?.defaultModel ? { model: externalAgents.pi.defaultModel } : {},
      });
    } else if (nextKind === "Agy") {
      onChange({
        type: "Agy",
        value: externalAgents?.agy?.defaultModel ? { model: externalAgents.agy.defaultModel } : {},
      });
    } else if (nextKind === "Native") {
      const firstProvider = providers[0];
      const firstModel = firstProvider?.models[0]?.id ?? "";
      onChange({
        type: "Native",
        value: {
          providerId: firstProvider?.id ?? "anthropic",
          modelId: firstModel || "claude-sonnet-4-20250514",
        },
      });
    }
  };

  const suggestedModels = (() => {
    if (parsed.kind === "ClaudeCode") {
      return externalAgents?.claudeCode?.models ?? [];
    }
    if (parsed.kind === "Pi") {
      return externalAgents?.pi?.models ?? [];
    }
    if (parsed.kind === "Agy") {
      return externalAgents?.agy?.models ?? [];
    }
    if (parsed.kind === "Native") {
      return providers.find((p) => p.id === parsed.providerId)?.models.map((m) => m.id) ?? [];
    }
    return [];
  })();

  return (
    <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
      <FieldLabel label="Runtime" htmlFor={`${idPrefix}-runtime`}>
        <select
          id={`${idPrefix}-runtime`}
          value={parsed.kind}
          onChange={(e) => handleKindChange(e.target.value as RuntimeSelectionKind)}
          className={SELECT_CLASS}
        >
          {allowInherit && <option value="inherit">{inheritLabel}</option>}
          <option value="ClaudeCode">Claude Code</option>
          <option value="Pi">Pi Agent</option>
          <option value="Agy">Antigravity (agy)</option>
          <option value="Native">Native Provider</option>
        </select>
      </FieldLabel>

      {parsed.kind === "Native" ? (
        <FieldLabel label="Provider" htmlFor={`${idPrefix}-provider`}>
          <select
            id={`${idPrefix}-provider`}
            value={parsed.providerId}
            onChange={(e) => {
              const pid = e.target.value;
              const p = providers.find((x) => x.id === pid);
              onChange({
                type: "Native",
                value: {
                  providerId: pid,
                  modelId: p?.models[0]?.id ?? parsed.modelId,
                },
              });
            }}
            className={SELECT_CLASS}
          >
            {providers.length === 0 ? (
              <option value={parsed.providerId || "anthropic"}>
                {parsed.providerId || "anthropic"}
              </option>
            ) : (
              providers.map((p) => (
                <option key={p.id} value={p.id}>
                  {p.name}
                </option>
              ))
            )}
          </select>
        </FieldLabel>
      ) : null}

      {parsed.kind !== "inherit" && (
        <div className={parsed.kind === "Native" ? "sm:col-span-2" : ""}>
          <FieldLabel
            label="Model"
            hint={parsed.kind === "Native" ? undefined : "Leave blank for runtime default"}
            htmlFor={`${idPrefix}-model`}
          >
            <input
              id={`${idPrefix}-model`}
              list={`${idPrefix}-model-list`}
              type="text"
              value={parsed.modelId}
              onChange={(e) => {
                const next = selectionToTarget(parsed.kind, parsed.providerId, e.target.value);
                if (parsed.kind === "Native") {
                  onChange({
                    type: "Native",
                    value: { providerId: parsed.providerId, modelId: e.target.value },
                  });
                } else {
                  onChange(next);
                }
              }}
              placeholder={
                parsed.kind === "Native" ? "e.g. claude-sonnet-4-20250514" : "Default model"
              }
              className={INPUT_CLASS}
            />
            {suggestedModels.length > 0 && (
              <datalist id={`${idPrefix}-model-list`}>
                {suggestedModels.map((m) => (
                  <option key={m} value={m} />
                ))}
              </datalist>
            )}
          </FieldLabel>
        </div>
      )}
    </div>
  );
}
