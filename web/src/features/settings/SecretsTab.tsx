import { useCallback, useEffect, useId, useRef, useState } from "react";
import { ChevronDown, ChevronRight, FlaskConical, History, Loader2, Plus, Trash2, X } from "lucide-react";
import {
  clearMcpSecret,
  deleteMcpSecret,
  listMcpSecretAudit,
  listMcpSecrets,
  secretCodeHint,
  secretRef,
  setMcpSecretCommand,
  setMcpSecretValue,
  testMcpSecret,
  upsertMcpSecret,
  type McpSecret,
  type McpSecretAuditEntry,
  type McpSecretValueStore,
  type TestMcpSecretResponse,
  type UpsertMcpSecretRequest,
} from "../../api/secrets";
import { ConfirmDialog } from "../../components/ConfirmDialog";
import { useAppStore } from "../../state";
import { useReportDirty } from "./dirtyState";
import {
  BTN_DANGER,
  BTN_PRIMARY,
  BTN_SECONDARY,
  FieldLabel,
  InlineBanner,
  INPUT_CLASS,
  SELECT_CLASS,
  SettingsCard,
  SettingsPageHeader,
  StatusBadge,
  ToggleSwitch,
} from "./shared";

/** Minimum value length accepted by the server (shorter values can't be redacted reliably). */
const MIN_VALUE_LEN = 8;
/** The server reconnects affected MCP servers in the background; refetch again after this. */
const STATUS_REFETCH_DELAY_MS = 2000;

function errorMessage(e: unknown, fallback: string): string {
  return e instanceof Error && e.message ? e.message : fallback;
}

export function formatSecretTime(iso?: string): string {
  if (!iso) return "";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  return date.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
  });
}

/** Canonical origin (`https://host:443`) for an MCP server URL, or `null` if not HTTP(S). */
export function suggestOrigin(url?: string): string | null {
  if (!url) return null;
  try {
    const u = new URL(url);
    if (u.protocol !== "https:" && u.protocol !== "http:") return null;
    const port = u.port || (u.protocol === "https:" ? "443" : "80");
    return `${u.protocol}//${u.hostname}:${port}`;
  } catch {
    return null;
  }
}

function valueStoreLabel(store?: McpSecretValueStore): string {
  return store === "db" ? "horsie.db" : "OS keyring";
}

export function SecretStateBadge({ secret }: { secret: McpSecret }) {
  switch (secret.state) {
    case "not_set":
      return <StatusBadge tone="warning">Not set</StatusBadge>;
    case "ok":
      return <StatusBadge tone="success">OK</StatusBadge>;
    case "error":
      return <StatusBadge tone="danger">Failing</StatusBadge>;
    default:
      return <StatusBadge tone="neutral">Unknown</StatusBadge>;
  }
}

function SecretStateDetail({ secret }: { secret: McpSecret }) {
  if (secret.state === "ok" && secret.lastResolvedAt) {
    return <span>Resolved {formatSecretTime(secret.lastResolvedAt)}</span>;
  }
  if (secret.state === "error" && secret.errorCode) {
    return (
      <span className="text-[var(--status-danger-text)]">
        <code className="font-mono">{secret.errorCode}</code>: {secretCodeHint(secret.errorCode)}
      </span>
    );
  }
  if (secret.state === "unknown") return <span>Not used yet</span>;
  return null;
}

function sourceLabel(secret: McpSecret): string {
  if (secret.sourceKind === "value") return `Value (${valueStoreLabel(secret.valueStore)})`;
  if (secret.sourceKind === "command") return "Command";
  return "No source";
}

export function formatReferenceScope(
  scopeId: string,
  bot?: { id: string; name: string },
): string {
  return scopeId.startsWith("bot:")
    ? `bot ${bot && `bot:${bot.id}` === scopeId ? bot.name : scopeId.slice(4)}`
    : "space";
}

function ReferenceList({ secret }: { secret: McpSecret }) {
  const { botsBySpace } = useAppStore();
  if (secret.referencedBy.length === 0) {
    return <span className="text-[var(--text-muted)]">Not referenced by any MCP server</span>;
  }
  const bot = botsBySpace[secret.spaceId];
  return (
    <span className="flex flex-wrap gap-1">
      {secret.referencedBy.map((r) => {
        const scope = formatReferenceScope(r.scopeId, bot);
        return (
          <span
            key={`${r.scopeId}/${r.serverName}`}
            className="rounded bg-[var(--bg-kbd)] px-1.5 py-0.5 text-[0.6875rem] text-[var(--text-secondary)]"
            title={r.url}
          >
            {r.serverName} <span className="text-[var(--text-muted)]">({scope})</span>
          </span>
        );
      })}
    </span>
  );
}

function AuditList({ entries, showName }: { entries: McpSecretAuditEntry[]; showName?: boolean }) {
  if (entries.length === 0) {
    return <p className="text-[0.75rem] text-[var(--text-muted)]">No changes recorded.</p>;
  }
  return (
    <ul className="divide-y divide-[var(--border-subtle)] text-[0.75rem]">
      {entries.map((e) => (
        <li key={e.id} className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5 py-1.5">
          <span className="tabular-nums text-[var(--text-muted)]">{formatSecretTime(e.ts)}</span>
          {showName && <code className="font-mono text-[var(--text-primary)]">{e.name}</code>}
          <span className="font-medium text-[var(--text-primary)]">{e.action}</span>
          {e.sourceKind && <span className="text-[var(--text-secondary)]">({e.sourceKind})</span>}
          <span className="text-[var(--text-secondary)]">
            by {e.actorKind}
            {e.actorId ? `:${e.actorId}` : ""}
          </span>
          {e.changedFields.length > 0 && (
            <span className="text-[var(--text-muted)]">{e.changedFields.join(", ")}</span>
          )}
        </li>
      ))}
    </ul>
  );
}

// ---- Editor ----

interface MetaDraft {
  description: string;
  origin: string;
  allowPlainHttp: boolean;
  allowStdioEnv: boolean;
}

function metaBaseline(secret: McpSecret): MetaDraft {
  return {
    description: secret.description,
    origin: secret.origin ?? "",
    allowPlainHttp: secret.allowPlainHttp,
    allowStdioEnv: secret.allowStdioEnv,
  };
}

export function buildMetaUpdate(base: MetaDraft, draft: MetaDraft): UpsertMcpSecretRequest | null {
  const req: UpsertMcpSecretRequest = {};
  if (draft.description !== base.description) req.description = draft.description;
  if (draft.origin.trim() !== base.origin) req.origin = draft.origin.trim();
  if (draft.allowPlainHttp !== base.allowPlainHttp) req.allowPlainHttp = draft.allowPlainHttp;
  if (draft.allowStdioEnv !== base.allowStdioEnv) req.allowStdioEnv = draft.allowStdioEnv;
  return Object.keys(req).length > 0 ? req : null;
}

interface EnvRow {
  key: string;
  /** Referenced value secret's name; empty until chosen. */
  secretName: string;
}

interface CommandDraft {
  argv: string;
  env: EnvRow[];
  timeoutSecs: string;
  ttlSecs: string;
}

function commandBaseline(secret: McpSecret): CommandDraft {
  return {
    argv: (secret.commandArgv ?? []).join("\n"),
    env: (secret.commandEnvKeys ?? Object.keys(secret.commandEnvRefs ?? {})).map((key) => ({
      key,
      secretName: secret.commandEnvRefs?.[key] ?? "",
    })),
    timeoutSecs: secret.commandTimeoutSecs !== undefined ? String(secret.commandTimeoutSecs) : "",
    ttlSecs: secret.commandTtlSecs !== undefined ? String(secret.commandTtlSecs) : "",
  };
}

function parseSecs(raw: string, label: string, min: number, max?: number): number | undefined {
  const t = raw.trim();
  if (!t) return undefined;
  const n = Number(t);
  if (!Number.isInteger(n) || n < min || (max !== undefined && n > max)) {
    throw new Error(
      max !== undefined
        ? `${label} must be a whole number from ${min} to ${max}.`
        : `${label} must be a whole number ≥ ${min}.`,
    );
  }
  return n;
}

/** Builds the `PUT …/command` body. Throws a user-facing message on invalid input. */
export function buildCommandRequest(draft: CommandDraft) {
  const argv = draft.argv
    .split("\n")
    .map((l) => l.trim())
    .filter(Boolean);
  if (argv.length === 0) throw new Error("Enter the command, one argument per line.");
  const env: Record<string, string> = {};
  for (const row of draft.env) {
    const key = row.key.trim();
    if (!key && !row.secretName) continue;
    if (!key) throw new Error("Every env row needs a variable name.");
    if (!row.secretName) throw new Error(`Choose a secret for env ${key}.`);
    env[key] = secretRef(row.secretName);
  }
  return {
    argv,
    env,
    timeoutSecs: parseSecs(draft.timeoutSecs, "Timeout", 1, 60),
    ttlSecs: parseSecs(draft.ttlSecs, "Cache TTL", 0, 86400),
  };
}

function SecretEditor({
  secret,
  envCandidates,
  onChanged,
  onDeleted,
}: {
  secret: McpSecret;
  /** Value secrets in this space that may be used in command env. */
  envCandidates: string[];
  onChanged: () => void;
  onDeleted: () => void;
}) {
  const { api, botsBySpace } = useAppStore();
  const bot = botsBySpace[secret.spaceId];
  const idPrefix = useId();
  const { spaceId, name } = secret;

  // Reset drafts when the server's data changes (after a save or refetch). Keyed on content, not
  // object identity, so the background refetch doesn't wipe edits started after a save.
  const meta = metaBaseline(secret);
  const metaKey = JSON.stringify(meta);
  const [metaDraft, setMetaDraft] = useState<MetaDraft>(meta);
  const [seenMetaKey, setSeenMetaKey] = useState(metaKey);
  if (seenMetaKey !== metaKey) {
    setSeenMetaKey(metaKey);
    setMetaDraft(meta);
  }

  const cmd = commandBaseline(secret);
  const cmdKey = JSON.stringify(cmd);
  const [cmdDraft, setCmdDraft] = useState<CommandDraft>(cmd);
  const [seenCmdKey, setSeenCmdKey] = useState(cmdKey);
  if (seenCmdKey !== cmdKey) {
    setSeenCmdKey(cmdKey);
    setCmdDraft(cmd);
  }

  const [mode, setMode] = useState<"value" | "command">(
    secret.sourceKind === "command" ? "command" : "value",
  );
  // Write-only: never prefilled, cleared as soon as it's submitted.
  const [valueInput, setValueInput] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [testResult, setTestResult] = useState<TestMcpSecretResponse | null>(null);
  const [confirm, setConfirm] = useState<"clear" | "delete" | null>(null);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [history, setHistory] = useState<McpSecretAuditEntry[] | null>(null);
  const [historyError, setHistoryError] = useState<string | null>(null);

  const metaReq = buildMetaUpdate(meta, metaDraft);
  const cmdDirty = JSON.stringify(cmdDraft) !== cmdKey;
  useReportDirty(metaReq !== null || valueInput !== "" || cmdDirty);

  const suggestedOrigin = secret.origin
    ? null
    : (secret.referencedBy.map((r) => suggestOrigin(r.url)).find(Boolean) ?? null);

  const loadHistory = useCallback(async () => {
    setHistoryError(null);
    try {
      const res = await listMcpSecretAudit(api, { spaceId, name, limit: 50 });
      setHistory(res.entries);
    } catch (e) {
      setHistory(null);
      setHistoryError(errorMessage(e, "Failed to load history."));
    }
  }, [api, spaceId, name]);

  // Synchronous in-flight guard: `busy` state lags a render, so Enter + click could both fire.
  const busyRef = useRef(false);
  const run = async (label: string, action: () => Promise<void>) => {
    if (busyRef.current) return;
    busyRef.current = true;
    setBusy(label);
    setError(null);
    setNotice(null);
    try {
      await action();
    } catch (e) {
      setError(errorMessage(e, "Request failed."));
    } finally {
      busyRef.current = false;
      setBusy(null);
    }
  };

  const afterChange = (message: string) => {
    setNotice(message);
    setTestResult(null);
    onChanged();
    if (historyOpen) void loadHistory();
  };

  const saveMeta = () =>
    run("meta", async () => {
      if (!metaReq) return;
      await upsertMcpSecret(api, spaceId, name, metaReq);
      afterChange("Settings saved.");
    });

  const saveValue = () => {
    if (busyRef.current || !valueInput) return;
    const value = valueInput;
    setValueInput("");
    if (value.length < MIN_VALUE_LEN) {
      setError(`The value must be at least ${MIN_VALUE_LEN} characters.`);
      return;
    }
    void run("value", async () => {
      await setMcpSecretValue(api, spaceId, name, value);
      afterChange("Value saved.");
    });
  };

  const saveCommand = () =>
    run("command", async () => {
      const req = buildCommandRequest(cmdDraft);
      await setMcpSecretCommand(api, spaceId, name, req);
      afterChange("Command saved.");
    });

  const runTest = () =>
    run("test", async () => {
      setTestResult(null);
      const res = await testMcpSecret(api, spaceId, name);
      setTestResult(res);
      onChanged();
    });

  const doClear = async () => {
    await clearMcpSecret(api, spaceId, name);
    setConfirm(null);
    afterChange("Source cleared.");
  };

  const doDelete = async () => {
    await deleteMcpSecret(api, spaceId, name);
    setConfirm(null);
    onDeleted();
  };

  const toggleHistory = () => {
    const next = !historyOpen;
    setHistoryOpen(next);
    if (next) {
      setHistory(null);
      void loadHistory();
    }
  };

  const updateEnvRow = (idx: number, patch: Partial<EnvRow>) =>
    setCmdDraft((d) => ({
      ...d,
      env: d.env.map((row, i) => (i === idx ? { ...row, ...patch } : row)),
    }));

  const modeBtn = (m: "value" | "command", label: string) => (
    <button
      type="button"
      role="radio"
      aria-checked={mode === m}
      onClick={() => setMode(m)}
      className={`cursor-pointer rounded-md px-3 py-1 text-[0.75rem] font-medium transition-colors ${
        mode === m
          ? "bg-[var(--bg-surface)] text-[var(--text-primary)] shadow-xs"
          : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
      }`}
    >
      {label}
    </button>
  );

  return (
    <div
      className="mt-3 space-y-4 border-t border-[var(--border-subtle)] pt-3"
      data-testid={`secret-editor-${name}`}
    >
      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
      {notice && <InlineBanner tone="success" message={notice} onDismiss={() => setNotice(null)} />}

      {/* Binding and permissions */}
      <div className="space-y-3">
        <FieldLabel label="Description" htmlFor={`${idPrefix}-desc`}>
          <input
            id={`${idPrefix}-desc`}
            className={INPUT_CLASS}
            value={metaDraft.description}
            onChange={(e) => setMetaDraft({ ...metaDraft, description: e.target.value })}
          />
        </FieldLabel>
        <FieldLabel
          label="Origin"
          hint="Scheme, host, and port the secret may be sent to"
          htmlFor={`${idPrefix}-origin`}
        >
          <input
            id={`${idPrefix}-origin`}
            className={`${INPUT_CLASS} font-mono`}
            placeholder="https://api.example.com"
            value={metaDraft.origin}
            onChange={(e) => setMetaDraft({ ...metaDraft, origin: e.target.value })}
          />
        </FieldLabel>
        {suggestedOrigin && metaDraft.origin.trim() !== suggestedOrigin && (
          <div className="flex flex-wrap items-center gap-2 text-[0.75rem] text-[var(--text-secondary)]">
            <span>
              Not bound. Suggested from the MCP server:{" "}
              <code className="font-mono text-[var(--text-primary)]">{suggestedOrigin}</code>
            </span>
            <button
              type="button"
              className={BTN_SECONDARY}
              onClick={() => setMetaDraft({ ...metaDraft, origin: suggestedOrigin })}
            >
              Use suggested origin
            </button>
          </div>
        )}
        <div className="flex flex-wrap gap-x-6 gap-y-2">
          <label className="flex items-center gap-2 text-[0.78125rem] text-[var(--text-primary)]">
            <ToggleSwitch
              checked={metaDraft.allowPlainHttp}
              onChange={(v) => setMetaDraft({ ...metaDraft, allowPlainHttp: v })}
              ariaLabel="Allow plain HTTP"
            />
            Allow plain HTTP
          </label>
          <label className="flex items-center gap-2 text-[0.78125rem] text-[var(--text-primary)]">
            <ToggleSwitch
              checked={metaDraft.allowStdioEnv}
              onChange={(v) => setMetaDraft({ ...metaDraft, allowStdioEnv: v })}
              ariaLabel="Allow in stdio env"
            />
            Allow in stdio env
          </label>
        </div>
        <div className="flex justify-end gap-2">
          <button
            type="button"
            className={BTN_SECONDARY}
            disabled={!metaReq || busy !== null}
            onClick={() => setMetaDraft(meta)}
          >
            Revert
          </button>
          <button
            type="button"
            className={BTN_PRIMARY}
            disabled={!metaReq || busy !== null}
            onClick={() => void saveMeta()}
          >
            {busy === "meta" && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
            Save settings
          </button>
        </div>
      </div>

      {/* Source */}
      <div className="space-y-3 rounded-lg border border-[var(--border-subtle)] p-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="text-[0.75rem] font-medium text-[var(--text-primary)]">Source</span>
          <div
            role="radiogroup"
            aria-label="Secret source"
            className="inline-flex rounded-lg bg-[var(--bg-kbd)] p-0.5"
          >
            {modeBtn("value", "Value")}
            {modeBtn("command", "Command")}
          </div>
        </div>

        {mode === "value" ? (
          <div className="space-y-2">
            {secret.sourceKind === "value" && (
              <p className="text-[0.75rem] text-[var(--text-secondary)]">
                <span className="font-mono">••••</span> set{" "}
                {formatSecretTime(secret.sourceSetAt ?? secret.updatedAt)} ·
                stored in {valueStoreLabel(secret.valueStore)}
              </p>
            )}
            <FieldLabel
              label={secret.sourceKind === "value" ? "New value" : "Value"}
              hint={`At least ${MIN_VALUE_LEN} characters; it can't be read back`}
              htmlFor={`${idPrefix}-value`}
            >
              <input
                id={`${idPrefix}-value`}
                type="password"
                autoComplete="new-password"
                spellCheck={false}
                className={`${INPUT_CLASS} font-mono`}
                value={valueInput}
                onChange={(e) => setValueInput(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && valueInput && busy === null) saveValue();
                }}
              />
            </FieldLabel>
            <div className="flex justify-end">
              <button
                type="button"
                className={BTN_PRIMARY}
                disabled={!valueInput || busy !== null}
                onClick={saveValue}
              >
                {busy === "value" && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
                {secret.sourceKind === "value" ? "Replace value" : "Save value"}
              </button>
            </div>
          </div>
        ) : (
          <div className="space-y-3">
            <FieldLabel
              label="Command"
              hint="One argument per line; no shell"
              htmlFor={`${idPrefix}-argv`}
            >
              <textarea
                id={`${idPrefix}-argv`}
                rows={3}
                spellCheck={false}
                className={`${INPUT_CLASS} font-mono`}
                placeholder={"op\nread\nop://vault/item/token"}
                value={cmdDraft.argv}
                onChange={(e) => setCmdDraft({ ...cmdDraft, argv: e.target.value })}
              />
            </FieldLabel>
            <div className="space-y-1.5">
              <div className="text-[0.75rem] font-medium text-[var(--text-primary)]">Environment</div>
              <p className="text-[0.6875rem] text-[var(--text-muted)]">
                Only value secrets in this space with “Allow in stdio env” on can be passed.
              </p>
              {cmdDraft.env.map((row, idx) => (
                <div key={idx} className="flex items-center gap-2">
                  <input
                    aria-label={`Env variable ${idx + 1}`}
                    className={`${INPUT_CLASS} font-mono`}
                    placeholder="API_TOKEN"
                    value={row.key}
                    onChange={(e) => updateEnvRow(idx, { key: e.target.value })}
                  />
                  <select
                    aria-label={`Env secret ${idx + 1}`}
                    className={SELECT_CLASS}
                    value={row.secretName}
                    onChange={(e) => updateEnvRow(idx, { secretName: e.target.value })}
                  >
                    <option value="">Choose secret…</option>
                    {row.secretName && !envCandidates.includes(row.secretName) && (
                      <option value={row.secretName}>{row.secretName} (not allowed)</option>
                    )}
                    {envCandidates.map((n) => (
                      <option key={n} value={n}>
                        {n}
                      </option>
                    ))}
                  </select>
                  <button
                    type="button"
                    aria-label={`Remove env variable ${idx + 1}`}
                    className={BTN_SECONDARY}
                    onClick={() =>
                      setCmdDraft({ ...cmdDraft, env: cmdDraft.env.filter((_, i) => i !== idx) })
                    }
                  >
                    <X className="h-3.5 w-3.5" />
                  </button>
                </div>
              ))}
              <button
                type="button"
                className={BTN_SECONDARY}
                onClick={() =>
                  setCmdDraft({ ...cmdDraft, env: [...cmdDraft.env, { key: "", secretName: "" }] })
                }
              >
                <Plus className="h-3.5 w-3.5" />
                Add env variable
              </button>
            </div>
            <div className="grid gap-3 sm:grid-cols-2">
              <FieldLabel label="Timeout (seconds)" hint="Default 10, max 60" htmlFor={`${idPrefix}-timeout`}>
                <input
                  id={`${idPrefix}-timeout`}
                  inputMode="numeric"
                  className={INPUT_CLASS}
                  placeholder="10"
                  value={cmdDraft.timeoutSecs}
                  onChange={(e) => setCmdDraft({ ...cmdDraft, timeoutSecs: e.target.value })}
                />
              </FieldLabel>
              <FieldLabel label="Cache TTL (seconds)" hint="Default 300, max 86400; 0 = every connect" htmlFor={`${idPrefix}-ttl`}>
                <input
                  id={`${idPrefix}-ttl`}
                  inputMode="numeric"
                  className={INPUT_CLASS}
                  placeholder="300"
                  value={cmdDraft.ttlSecs}
                  onChange={(e) => setCmdDraft({ ...cmdDraft, ttlSecs: e.target.value })}
                />
              </FieldLabel>
            </div>
            <div className="flex justify-end">
              <button
                type="button"
                className={BTN_PRIMARY}
                disabled={busy !== null || !cmdDraft.argv.trim()}
                onClick={() => void saveCommand()}
              >
                {busy === "command" && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
                Save command
              </button>
            </div>
          </div>
        )}
      </div>

      {/* Actions */}
      <div className="flex flex-wrap items-center gap-2">
        <button
          type="button"
          className={BTN_SECONDARY}
          disabled={busy !== null || secret.sourceKind === "none"}
          onClick={() => void runTest()}
        >
          {busy === "test" ? (
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
          ) : (
            <FlaskConical className="h-3.5 w-3.5" />
          )}
          Test
        </button>
        {testResult && (
          <span role="status" className="text-[0.75rem]" data-testid="secret-test-result">
            {testResult.ok ? (
              <span className="font-medium text-[var(--status-running)]">OK</span>
            ) : (
              <span className="text-[var(--status-danger-text)]">
                <code className="font-mono">{testResult.errorCode ?? "error"}</code>
                {testResult.errorCode ? `: ${secretCodeHint(testResult.errorCode)}` : ""}
              </span>
            )}
          </span>
        )}
        <span className="flex-1" />
        <button type="button" className={BTN_SECONDARY} onClick={toggleHistory} aria-expanded={historyOpen}>
          <History className="h-3.5 w-3.5" />
          History
        </button>
        <button
          type="button"
          className={BTN_SECONDARY}
          disabled={busy !== null || secret.sourceKind === "none"}
          onClick={() => setConfirm("clear")}
        >
          Clear
        </button>
        <button
          type="button"
          className={BTN_DANGER}
          disabled={busy !== null}
          onClick={() => setConfirm("delete")}
        >
          <Trash2 className="h-3.5 w-3.5" />
          Delete
        </button>
      </div>

      {historyOpen && (
        <div className="rounded-lg border border-[var(--border-subtle)] p-3">
          <div className="mb-1 text-[0.75rem] font-medium text-[var(--text-primary)]">History</div>
          {history ? (
            <AuditList entries={history} />
          ) : historyError ? (
            <div className="flex flex-wrap items-center gap-2 text-[0.75rem] text-[var(--status-danger-text)]">
              <span role="alert">{historyError}</span>
              <button type="button" className={BTN_SECONDARY} onClick={() => void loadHistory()}>
                Retry
              </button>
            </div>
          ) : (
            <p className="text-[0.75rem] text-[var(--text-muted)]">Loading…</p>
          )}
        </div>
      )}

      <ConfirmDialog
        open={confirm === "clear"}
        title="Clear secret?"
        description={
          <>
            This removes the {secret.sourceKind === "command" ? "command" : "value"} of{" "}
            <strong className="font-mono text-[var(--text-primary)]">{name}</strong> and keeps the
            slot. MCP servers using it stop working until you set it again.
          </>
        }
        confirmLabel="Clear"
        confirmingLabel="Clearing…"
        onConfirm={doClear}
        onCancel={() => setConfirm(null)}
      />
      <ConfirmDialog
        open={confirm === "delete"}
        title="Delete secret?"
        description={
          <>
            <strong className="font-mono text-[var(--text-primary)]">{name}</strong> will be deleted.
            {secret.referencedBy.length > 0 ? (
              <>
                {" "}
                These MCP servers reference it and will fail to connect:
                <ul className="mt-1.5 list-disc pl-5" data-testid="secret-delete-refs">
                  {secret.referencedBy.map((r) => (
                    <li key={`${r.scopeId}/${r.serverName}`}>
                      {r.serverName}{" "}
                      <span className="text-[var(--text-muted)]">
                        ({formatReferenceScope(r.scopeId, bot)})
                      </span>
                    </li>
                  ))}
                </ul>
              </>
            ) : (
              " No MCP server references it."
            )}
          </>
        }
        confirmLabel="Delete"
        onConfirm={doDelete}
        onCancel={() => setConfirm(null)}
      />
    </div>
  );
}

// ---- Tab ----

function AddSecretForm({
  onAdd,
  onCancel,
}: {
  onAdd: (name: string, description: string) => Promise<void>;
  onCancel: () => void;
}) {
  const idPrefix = useId();
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  useReportDirty(name.trim() !== "" || description.trim() !== "");

  const submit = async () => {
    if (!name.trim()) return;
    setSaving(true);
    setError(null);
    try {
      await onAdd(name.trim(), description.trim());
    } catch (e) {
      setError(errorMessage(e, "Failed to add secret."));
      setSaving(false);
    }
  };

  return (
    <SettingsCard title="Add secret" description="Declare a slot; set its value or command afterwards.">
      <div className="space-y-3">
        {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}
        <div className="grid gap-3 sm:grid-cols-2">
          <FieldLabel label="Name" hint="e.g. github.token" htmlFor={`${idPrefix}-name`}>
            <input
              id={`${idPrefix}-name`}
              className={`${INPUT_CLASS} font-mono`}
              value={name}
              onChange={(e) => setName(e.target.value)}
            />
          </FieldLabel>
          <FieldLabel label="Description" htmlFor={`${idPrefix}-desc`}>
            <input
              id={`${idPrefix}-desc`}
              className={INPUT_CLASS}
              value={description}
              onChange={(e) => setDescription(e.target.value)}
            />
          </FieldLabel>
        </div>
        <div className="flex justify-end gap-2">
          <button type="button" className={BTN_SECONDARY} onClick={onCancel} disabled={saving}>
            Cancel
          </button>
          <button
            type="button"
            className={BTN_PRIMARY}
            disabled={!name.trim() || saving}
            onClick={() => void submit()}
          >
            {saving && <Loader2 className="h-3.5 w-3.5 animate-spin" />}
            Add secret
          </button>
        </div>
      </div>
    </SettingsCard>
  );
}

export function SecretsTab({
  initialSpaceId,
  initialName,
}: {
  initialSpaceId?: string;
  initialName?: string;
}) {
  const { api, spaces } = useAppStore();
  const defaultSpaceId = () =>
    initialSpaceId ?? spaces.find((s) => !s.isRoot)?.id ?? spaces[0]?.id ?? "";

  const [spaceId, setSpaceId] = useState<string>(defaultSpaceId);
  const [selectedName, setSelectedName] = useState<string | undefined>(initialName);
  // A new deep link (e.g. from an inbox item while Settings is open) reselects. Done during render.
  const linkKey = `${initialSpaceId ?? ""}\u0000${initialName ?? ""}`;
  const [seenLinkKey, setSeenLinkKey] = useState(linkKey);
  if (seenLinkKey !== linkKey) {
    setSeenLinkKey(linkKey);
    if (initialSpaceId) setSpaceId(initialSpaceId);
    setSelectedName(initialName);
  }
  // Spaces may load after the tab mounts.
  if (!spaceId && spaces.length > 0) {
    setSpaceId(defaultSpaceId());
  }

  const [secrets, setSecrets] = useState<McpSecret[] | null>(null);
  const [valueStore, setValueStore] = useState<McpSecretValueStore | null>(null);
  const [recent, setRecent] = useState<McpSecretAuditEntry[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const loadSeq = useRef(0);
  const refetchTimer = useRef<ReturnType<typeof setTimeout> | null>(null);

  // The space currently shown; responses for any other space are dropped.
  const currentSpaceRef = useRef(spaceId);
  currentSpaceRef.current = spaceId;

  const load = useCallback(async () => {
    if (!spaceId) return;
    const seq = ++loadSeq.current;
    const stale = () => seq !== loadSeq.current || currentSpaceRef.current !== spaceId;
    try {
      const [list, audit] = await Promise.all([
        listMcpSecrets(api, spaceId),
        listMcpSecretAudit(api, { spaceId, limit: 20 }).catch(() => ({ entries: [] })),
      ]);
      if (stale()) return;
      setSecrets(list.secrets);
      setValueStore(list.valueStore);
      setRecent(audit.entries);
      setError(null);
    } catch (e) {
      if (stale()) return;
      setError(errorMessage(e, "Failed to load secrets."));
    }
  }, [api, spaceId]);

  useEffect(() => {
    // A pending delayed refetch belongs to the previous space's `load`.
    if (refetchTimer.current) {
      clearTimeout(refetchTimer.current);
      refetchTimer.current = null;
    }
    setSecrets(null);
    void load();
  }, [load]);

  useEffect(
    () => () => {
      if (refetchTimer.current) clearTimeout(refetchTimer.current);
    },
    [],
  );

  /** Refetch now, then again once background MCP reconnects have updated statuses. */
  const refreshSoon = useCallback(() => {
    void load();
    if (refetchTimer.current) clearTimeout(refetchTimer.current);
    refetchTimer.current = setTimeout(() => {
      refetchTimer.current = null;
      void load();
    }, STATUS_REFETCH_DELAY_MS);
  }, [load]);

  const addSecret = async (name: string, description: string) => {
    // PUT creates *or updates*: never let "Add" silently edit an existing secret.
    if (secrets?.some((s) => s.name === name)) {
      setSelectedName(name);
      throw new Error(`A secret named “${name}” already exists in this space; it is selected below.`);
    }
    // Omit an empty description: the server treats "" as "set to empty".
    await upsertMcpSecret(api, spaceId, name, description ? { description } : {});
    setAdding(false);
    setSelectedName(name);
    await load();
  };

  const envCandidates = (exclude: string) =>
    (secrets ?? [])
      .filter((s) => s.sourceKind === "value" && s.allowStdioEnv && s.name !== exclude)
      .map((s) => s.name);

  const spaceOptions = [...spaces].sort((a, b) =>
    a.isRoot === b.isRoot ? a.name.localeCompare(b.name) : a.isRoot ? -1 : 1,
  );
  const linkedMissing =
    secrets !== null && selectedName && !secrets.some((s) => s.name === selectedName);

  return (
    <div className="flex flex-col gap-5">
      <SettingsPageHeader
        title="Secrets"
        description="Credentials for MCP servers. Put {{secret:<name>}} in a server's header or env; values are never shown again."
        actions={
          <button
            type="button"
            className={BTN_PRIMARY}
            disabled={!spaceId || adding}
            onClick={() => setAdding(true)}
          >
            <Plus className="h-3.5 w-3.5" />
            Add secret
          </button>
        }
      />

      <div className="flex flex-wrap items-end gap-3">
        <div className="w-full max-w-[18rem]">
          <FieldLabel label="Space" htmlFor="secrets-space">
            <select
              id="secrets-space"
              className={SELECT_CLASS}
              value={spaceId}
              onChange={(e) => {
                setSpaceId(e.target.value);
                setSelectedName(undefined);
                setAdding(false);
              }}
            >
              {spaceId && !spaces.some((s) => s.id === spaceId) && (
                <option value={spaceId}>{spaceId}</option>
              )}
              {spaceOptions.map((s) => (
                <option key={s.id} value={s.id}>
                  {s.name}
                </option>
              ))}
            </select>
          </FieldLabel>
        </div>
        {valueStore && (
          <p className="pb-2 text-[0.75rem] text-[var(--text-muted)]">
            New values are stored in {valueStoreLabel(valueStore)}.
          </p>
        )}
      </div>

      {error && <InlineBanner tone="error" message={error} onDismiss={() => void load()} />}
      {linkedMissing && (
        <InlineBanner
          tone="warning"
          message={`No secret named “${selectedName}” in this space.`}
          onDismiss={() => setSelectedName(undefined)}
        />
      )}

      {adding && <AddSecretForm onAdd={addSecret} onCancel={() => setAdding(false)} />}

      {secrets === null && !error ? (
        <div className="flex items-center gap-2 text-[0.8125rem] text-[var(--text-muted)]">
          <Loader2 className="h-4 w-4 animate-spin" /> Loading secrets…
        </div>
      ) : secrets && secrets.length === 0 ? (
        <div className="rounded-lg border border-dashed border-[var(--border-strong)] p-4 text-center text-[0.78125rem] text-[var(--text-muted)]">
          No secrets in this space yet.
        </div>
      ) : (
        <ul className="space-y-2" aria-label="Secrets">
          {(secrets ?? []).map((s) => {
            const open = s.name === selectedName;
            return (
              <li
                key={s.name}
                data-testid={`secret-row-${s.name}`}
                className={`rounded-lg border p-3 ${
                  open
                    ? "border-[var(--accent)]/40 bg-[var(--bg-surface)]"
                    : "border-[var(--border-subtle)] bg-[var(--bg-rail-space)]"
                }`}
              >
                <button
                  type="button"
                  aria-expanded={open}
                  aria-label={`Secret ${s.name}`}
                  onClick={() => setSelectedName(open ? undefined : s.name)}
                  className="flex w-full cursor-pointer items-start gap-2 text-left"
                >
                  {open ? (
                    <ChevronDown className="mt-0.5 h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
                  ) : (
                    <ChevronRight className="mt-0.5 h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
                  )}
                  <span className="min-w-0 flex-1 space-y-1">
                    <span className="flex flex-wrap items-center gap-2">
                      <code className="font-mono text-[0.8125rem] font-medium text-[var(--text-primary)]">
                        {s.name}
                      </code>
                      <SecretStateBadge secret={s} />
                      <span className="text-[0.71875rem] text-[var(--text-muted)]">
                        {sourceLabel(s)}
                      </span>
                    </span>
                    {s.description && (
                      <span className="block text-[0.75rem] text-[var(--text-secondary)]">
                        {s.description}
                      </span>
                    )}
                    <span className="block text-[0.71875rem] text-[var(--text-secondary)]">
                      <SecretStateDetail secret={s} />
                    </span>
                    <span className="block text-[0.71875rem] text-[var(--text-secondary)]">
                      Origin:{" "}
                      {s.origin ? (
                        <code className="font-mono">{s.origin}</code>
                      ) : (
                        <span className="text-[var(--status-warning-text)]">not bound</span>
                      )}
                    </span>
                  </span>
                </button>
                <div className="mt-1.5 pl-[1.375rem] text-[0.71875rem]">
                  <ReferenceList secret={s} />
                </div>
                {open && (
                  <SecretEditor
                    key={`${s.spaceId}/${s.name}`}
                    secret={s}
                    envCandidates={envCandidates(s.name)}
                    onChanged={refreshSoon}
                    onDeleted={() => {
                      setSelectedName(undefined);
                      refreshSoon();
                    }}
                  />
                )}
              </li>
            );
          })}
        </ul>
      )}

      {spaceId && (
        <SettingsCard title="Recent changes" description="Who changed which secret, and when. Values are never recorded.">
          <AuditList entries={recent} showName />
        </SettingsCard>
      )}
    </div>
  );
}
