import { useCallback, useEffect, useState } from "react";
import { Loader2, RefreshCw } from "lucide-react";
import { getGlobalStats, type StatsRange, type StatsSummary } from "../../api/settings";
import { useAppStore } from "../../state";
import {
  formatDurationSecs,
  formatTokens,
  formatUsd,
  toUsageBars,
  totalTokens,
  type UsageBar,
} from "./settingsLogic";
import { BTN_SECONDARY, InlineBanner, SELECT_CLASS, SettingsCard, SettingsPageHeader } from "./shared";

const RANGES: Array<{ value: StatsRange; label: string }> = [
  { value: "24h", label: "24h" },
  { value: "7d", label: "7 days" },
  { value: "30d", label: "30 days" },
  { value: "all", label: "All time" },
];

function StatTile({ label, value, sub }: { label: string; value: string; sub?: string }) {
  return (
    <div className="rounded-xl border border-[var(--border-subtle)] bg-[var(--bg-surface)] px-4 py-3">
      <div className="text-[0.71875rem] font-medium text-[var(--text-muted)]">{label}</div>
      <div className="mt-1 text-[1.25rem] font-semibold tabular-nums tracking-tight text-[var(--text-primary)]">
        {value}
      </div>
      {sub && <div className="mt-0.5 text-[0.71875rem] text-[var(--text-secondary)]">{sub}</div>}
    </div>
  );
}

/** Single-series horizontal bar chart; each row is direct-labeled and hoverable. */
function BarList({
  bars,
  format,
  ariaLabel,
}: {
  bars: UsageBar[];
  format: (n: number) => string;
  ariaLabel: string;
}) {
  if (bars.length === 0) {
    return <div className="text-[0.78125rem] text-[var(--text-muted)]">No usage in this range.</div>;
  }
  return (
    <ul aria-label={ariaLabel} className="flex flex-col gap-2">
      {bars.map((b) => (
        <li key={b.key} className="group flex items-center gap-3" title={`${b.label}: ${format(b.value)}`}>
          <span className="w-[38%] min-w-0 truncate text-[0.78125rem] text-[var(--text-secondary)]">
            {b.label}
          </span>
          <span className="relative h-3 flex-1">
            <span
              className="absolute inset-y-0 left-0 rounded-r-[4px] bg-[var(--accent)] opacity-85 transition-opacity group-hover:opacity-100"
              style={{ width: `${Math.max(b.ratio * 100, b.value > 0 ? 1.5 : 0)}%` }}
            />
          </span>
          <span className="w-[4.5rem] shrink-0 text-right text-[0.75rem] tabular-nums text-[var(--text-primary)]">
            {format(b.value)}
          </span>
        </li>
      ))}
    </ul>
  );
}

const TH = "py-1.5 pr-3 font-medium";
const TD = "py-1.5 pr-3 tabular-nums";

export function StatsTab() {
  const { api, spaces, userSpaces } = useAppStore();
  const [range, setRange] = useState<StatsRange>("7d");
  const [spaceId, setSpaceId] = useState("");
  const [stats, setStats] = useState<StatsSummary | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      setStats(await getGlobalStats(api, { range, spaceId: spaceId || undefined }));
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to load stats");
    } finally {
      setLoading(false);
    }
  }, [api, range, spaceId]);

  useEffect(() => {
    void load();
  }, [load]);

  const spaceName = (id: string) => spaces.find((s) => s.id === id)?.name ?? id;

  return (
    <div className="flex flex-col gap-5">
      <SettingsPageHeader
        title="Stats"
        description="Token usage, estimated cost, and throughput across spaces and models."
        actions={
          <button type="button" className={BTN_SECONDARY} onClick={() => void load()} disabled={loading}>
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
            Refresh
          </button>
        }
      />

      {/* Filters: one row above the charts. */}
      <div className="flex flex-wrap items-center gap-3">
        <div
          role="radiogroup"
          aria-label="Time range"
          className="inline-flex rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-global)] p-1"
        >
          {RANGES.map((r) => (
            <button
              key={r.value}
              type="button"
              role="radio"
              aria-checked={range === r.value}
              onClick={() => setRange(r.value)}
              className={`rounded-md px-3 py-1 text-[0.78125rem] font-medium transition-colors cursor-pointer ${
                range === r.value
                  ? "bg-[var(--bg-surface-elevated)] text-[var(--text-primary)] shadow-xs"
                  : "text-[var(--text-secondary)] hover:text-[var(--text-primary)]"
              }`}
            >
              {r.label}
            </button>
          ))}
        </div>
        <select
          aria-label="Space filter"
          className={`${SELECT_CLASS} w-auto min-w-[11.25rem]`}
          value={spaceId}
          onChange={(e) => setSpaceId(e.target.value)}
        >
          <option value="">All spaces</option>
          {userSpaces.map((s) => (
            <option key={s.id} value={s.id}>
              {s.name}
            </option>
          ))}
        </select>
        {loading && <Loader2 className="h-4 w-4 animate-spin text-[var(--text-muted)]" />}
      </div>

      {error && <InlineBanner tone="error" message={error} onDismiss={() => setError(null)} />}

      {stats && (
        <>
          <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
            <StatTile label="Estimated Cost" value={formatUsd(stats.totalEstimatedCostUsd)} />
            <StatTile
              label="Tokens"
              value={formatTokens(totalTokens(stats))}
              sub={`${formatTokens(stats.totalInputTokens)} in · ${formatTokens(stats.totalOutputTokens)} out`}
            />
            <StatTile label="Turns" value={stats.totalTurns.toLocaleString()} />
            <StatTile
              label="Sessions"
              value={stats.sessionsCreated.toLocaleString()}
              sub={`${stats.sessionsCompleted.toLocaleString()} completed`}
            />
            <StatTile
              label="Issues Completed"
              value={stats.issuesCompleted.toLocaleString()}
              sub={`${stats.issuesCreated.toLocaleString()} created`}
            />
            <StatTile label="Avg Issue Cycle" value={formatDurationSecs(stats.avgIssueCycleTimeSecs)} />
            <StatTile label="Cache Reads" value={formatTokens(stats.totalCacheReadTokens)} />
            <StatTile label="Cache Writes" value={formatTokens(stats.totalCacheWriteTokens)} />
          </div>

          <div className="grid gap-4 xl:grid-cols-2">
            <SettingsCard title="Cost by Model">
              <BarList
                ariaLabel="Estimated cost by model"
                format={formatUsd}
                bars={toUsageBars(
                  stats.byModel,
                  (m) => `${m.providerId}/${m.modelId}`,
                  (m) => m.modelId,
                  (m) => m.estimatedCostUsd,
                )}
              />
            </SettingsCard>
            <SettingsCard title="Tokens by Space">
              <BarList
                ariaLabel="Tokens by space"
                format={formatTokens}
                bars={toUsageBars(
                  stats.bySpace,
                  (s) => s.spaceId,
                  (s) => spaceName(s.spaceId),
                  (s) => s.inputTokens + s.outputTokens + s.cacheReadTokens + s.cacheWriteTokens,
                )}
              />
            </SettingsCard>
          </div>

          <SettingsCard title="By Model">
            <div className="overflow-x-auto">
              <table className="w-full text-left text-[0.78125rem]">
                <thead className="text-[0.71875rem] text-[var(--text-muted)]">
                  <tr>
                    <th className={TH}>Model</th>
                    <th className={TH}>Turns</th>
                    <th className={TH}>Input</th>
                    <th className={TH}>Output</th>
                    <th className={TH}>Cache R/W</th>
                    <th className={TH}>Cost</th>
                  </tr>
                </thead>
                <tbody>
                  {stats.byModel.map((m) => (
                    <tr key={`${m.providerId}/${m.modelId}`} className="border-t border-[var(--border-subtle)]">
                      <td className="py-1.5 pr-3">
                        <div className="text-[var(--text-primary)]">{m.modelId}</div>
                        <div className="text-[0.6875rem] text-[var(--text-muted)]">{m.providerId}</div>
                      </td>
                      <td className={TD}>{m.turns.toLocaleString()}</td>
                      <td className={TD}>{formatTokens(m.inputTokens)}</td>
                      <td className={TD}>{formatTokens(m.outputTokens)}</td>
                      <td className={TD}>
                        {formatTokens(m.cacheReadTokens)} / {formatTokens(m.cacheWriteTokens)}
                      </td>
                      <td className={TD}>{formatUsd(m.estimatedCostUsd)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </SettingsCard>

          <SettingsCard title="By Space">
            <div className="overflow-x-auto">
              <table className="w-full text-left text-[0.78125rem]">
                <thead className="text-[0.71875rem] text-[var(--text-muted)]">
                  <tr>
                    <th className={TH}>Space</th>
                    <th className={TH}>Turns</th>
                    <th className={TH}>Tokens</th>
                    <th className={TH}>Sessions</th>
                    <th className={TH}>Issues Done</th>
                    <th className={TH}>Cost</th>
                  </tr>
                </thead>
                <tbody>
                  {stats.bySpace.map((s) => (
                    <tr key={s.spaceId} className="border-t border-[var(--border-subtle)]">
                      <td className="py-1.5 pr-3 text-[var(--text-primary)]">{spaceName(s.spaceId)}</td>
                      <td className={TD}>{s.turns.toLocaleString()}</td>
                      <td className={TD}>
                        {formatTokens(s.inputTokens + s.outputTokens + s.cacheReadTokens + s.cacheWriteTokens)}
                      </td>
                      <td className={TD}>{s.sessionsCreated.toLocaleString()}</td>
                      <td className={TD}>{s.issuesCompleted.toLocaleString()}</td>
                      <td className={TD}>{formatUsd(s.estimatedCostUsd)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </SettingsCard>

          {stats.bySource.length > 0 && (
            <SettingsCard title="Bots vs. Interactive Sessions">
              <div className="grid gap-3 sm:grid-cols-2">
                {stats.bySource.map((src) => (
                  <StatTile
                    key={src.isBot ? "bot" : "user"}
                    label={src.isBot ? "Bots" : "Interactive"}
                    value={formatUsd(src.estimatedCostUsd)}
                    sub={`${src.turns.toLocaleString()} turns · ${formatTokens(
                      src.inputTokens + src.outputTokens + src.cacheReadTokens + src.cacheWriteTokens,
                    )} tokens`}
                  />
                ))}
              </div>
            </SettingsCard>
          )}
        </>
      )}
    </div>
  );
}
