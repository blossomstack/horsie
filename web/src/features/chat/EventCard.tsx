import {
  AlarmClock,
  AlertTriangle,
  ChevronDown,
  ChevronRight,
  Clock,
  Inbox,
  Layers,
  type LucideIcon,
} from "lucide-react";
import { memo, useMemo, useState } from "react";
import type { Message } from "../../api";
import { MarkdownContent } from "./MarkdownContent";
import { formatTimestamp } from "./state";
import {
  buildNotificationPreview,
  eventSummaryRows,
  type EventNotificationKind,
  type EventSummaryRow,
  type ParsedEventNotification,
} from "./timeline";

/** Expanded event bodies longer than this show a preview first, then "Show all". */
const EVENT_BODY_PREVIEW_MAX_CHARS = 400;
const EVENT_BODY_PREVIEW_MAX_LINES = 6;

const KIND_STYLE: Record<
  EventNotificationKind,
  { icon: LucideIcon; label: string; color: string }
> = {
  ScheduledWakeup: { icon: AlarmClock, label: "Scheduled", color: "var(--status-warning)" },
  BotInboxDigest: { icon: Inbox, label: "Inbox digest", color: "var(--accent)" },
  BotInboxUrgent: { icon: AlertTriangle, label: "Urgent", color: "var(--priority-urgent-text)" },
  BotInboxOther: { icon: Inbox, label: "Inbox", color: "var(--text-secondary)" },
};

export function severityColor(severity: string): string {
  switch (severity) {
    case "URGENT":
      return "var(--priority-urgent-text)";
    case "WARNING":
      return "var(--status-warning)";
    case "INFO":
      return "var(--accent)";
    default:
      return "var(--text-muted)";
  }
}

export function SeverityBadge({ severity }: { severity: string }) {
  const color = severityColor(severity);
  return (
    <span
      data-testid="severity-badge"
      className="inline-flex shrink-0 items-center rounded-full border px-1.5 py-px text-[0.5625rem] font-bold leading-[1.4] tracking-wide"
      style={{ color, borderColor: `color-mix(in srgb, ${color} 45%, transparent)` }}
    >
      {severity}
    </span>
  );
}

function KindIcon({ kind }: { kind: EventNotificationKind }) {
  const { icon: Icon, label, color } = KIND_STYLE[kind];
  return (
    <Icon
      className="h-3.5 w-3.5 shrink-0"
      style={{ color }}
      aria-label={label}
      role="img"
    />
  );
}

function SummaryRow({ row, kind }: { row: EventSummaryRow; kind: EventNotificationKind }) {
  return (
    <div data-testid="event-row" className="flex min-w-0 items-center gap-1.5">
      {row.severity ? <SeverityBadge severity={row.severity} /> : <KindIcon kind={kind} />}
      <span className="shrink-0 text-[0.6875rem] font-medium text-[var(--text-muted)]">
        {row.type}
      </span>
      {row.key && (
        <span className="min-w-0 truncate text-[0.75rem] text-[var(--text-primary)]" title={row.key}>
          {row.key}
        </span>
      )}
    </div>
  );
}

interface EventCardProps {
  event: ParsedEventNotification;
  message: Message;
  pending?: boolean;
  spaceId?: string;
}

/**
 * Automated event message (scheduled wake-up, Bot Inbox digest/alert) rendered as a compact card:
 * one summary line per event, the body behind a Details toggle.
 */
export const EventCard = memo(function EventCard({
  event,
  message,
  pending = false,
  spaceId,
}: EventCardProps) {
  const [expanded, setExpanded] = useState(false);
  const [showAll, setShowAll] = useState(false);
  const rows = useMemo(() => eventSummaryRows(event), [event]);
  const preview = useMemo(
    () =>
      buildNotificationPreview(event.body, EVENT_BODY_PREVIEW_MAX_CHARS, EVENT_BODY_PREVIEW_MAX_LINES),
    [event.body],
  );
  const timestamp = useMemo(() => formatTimestamp(message.createdAt), [message.createdAt]);
  const hasBody = event.body.trim().length > 0;
  const color = KIND_STYLE[event.kind].color;

  return (
    <div
      data-testid="event-card"
      data-kind={event.kind}
      className="min-w-0 overflow-hidden rounded-lg border bg-[var(--bg-rail-space)]/60"
      style={{
        borderColor: `color-mix(in srgb, ${color} ${pending ? 60 : 25}%, var(--border-subtle))`,
      }}
    >
      <div className="flex items-start gap-2 px-2.5 py-1.5">
        <div className="flex min-w-0 flex-1 flex-col gap-1" title={event.title}>
          {rows.map((row, idx) => (
            <SummaryRow key={idx} row={row} kind={event.kind} />
          ))}
        </div>
        <div className="flex shrink-0 items-center gap-1.5 text-[0.65625rem] text-[var(--text-muted)]">
          {pending ? (
            <span className="inline-flex items-center gap-1" aria-label="Queued">
              <Clock className="h-3 w-3" />
              <span className="hidden sm:inline">Sending…</span>
            </span>
          ) : (
            timestamp && <span className="tabular-nums">{timestamp}</span>
          )}
          {hasBody && (
            <button
              type="button"
              onClick={() => setExpanded((v) => !v)}
              aria-expanded={expanded}
              className="inline-flex h-5 items-center gap-0.5 rounded px-1 font-medium text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
            >
              <span>{expanded ? "Hide" : "Details"}</span>
              <ChevronDown
                className={`h-3 w-3 transition-transform ${expanded ? "rotate-180" : ""}`}
              />
            </button>
          )}
        </div>
      </div>
      {expanded && hasBody && (
        <div
          data-testid="event-details"
          className="border-t border-[var(--border-subtle)] px-3 py-2 text-[0.78125rem]"
        >
          <MarkdownContent
            text={preview.isTruncated && !showAll ? preview.text : event.body}
            spaceId={spaceId}
          />
          {preview.isTruncated && (
            <button
              type="button"
              onClick={() => setShowAll((v) => !v)}
              className="mt-1 text-[0.6875rem] font-medium text-[var(--accent-text)] hover:underline"
            >
              {showAll
                ? "Show less"
                : preview.hiddenLines > 0
                  ? `Show all (${preview.hiddenLines} more ${preview.hiddenLines === 1 ? "line" : "lines"})`
                  : "Show all"}
            </button>
          )}
        </div>
      )}
    </div>
  );
});

export interface EventGroupEntry {
  message: Message;
  event: ParsedEventNotification;
  optimistic: boolean;
}

interface EventGroupProps {
  events: EventGroupEntry[];
  spaceId?: string;
}

/**
 * Back-to-back automated events. A single event renders as its card; several collapse into one
 * header (count + latest summary) that expands to the individual cards.
 */
export const EventGroup = memo(function EventGroup({ events, spaceId }: EventGroupProps) {
  const [expanded, setExpanded] = useState(false);

  if (events.length === 1) {
    const only = events[0];
    return (
      <div className="px-4 py-1.5">
        <EventCard
          event={only.event}
          message={only.message}
          pending={only.optimistic}
          spaceId={spaceId}
        />
      </div>
    );
  }

  const latest = events[events.length - 1];
  const latestRow = eventSummaryRows(latest.event)[0];
  const urgentCount = events.filter(
    (e) =>
      e.event.kind === "BotInboxUrgent" ||
      e.event.botInboxItems.some((i) => i.severity === "URGENT"),
  ).length;

  return (
    <div className="px-4 py-1.5" data-testid="event-group">
      <div className="overflow-hidden rounded-lg border border-[var(--border-subtle)] bg-[var(--bg-rail-space)]/40">
        <button
          type="button"
          onClick={() => setExpanded((v) => !v)}
          aria-expanded={expanded}
          className="flex w-full min-w-0 items-center gap-2 px-2.5 py-1.5 text-left hover:bg-[var(--bg-hover)]"
        >
          {expanded ? (
            <ChevronDown className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
          ) : (
            <ChevronRight className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
          )}
          <Layers className="h-3.5 w-3.5 shrink-0 text-[var(--text-muted)]" />
          <span className="shrink-0 text-[0.75rem] font-medium text-[var(--text-primary)]">
            {events.length} events
          </span>
          {urgentCount > 0 && <SeverityBadge severity="URGENT" />}
          {!expanded && latestRow && (
            <span className="flex min-w-0 flex-1 items-center gap-1.5 overflow-hidden text-[0.71875rem] text-[var(--text-muted)]">
              <span className="hidden shrink-0 sm:inline">· latest:</span>
              <span className="shrink-0">{latestRow.type}</span>
              {latestRow.key && (
                <span className="min-w-0 truncate text-[var(--text-secondary)]">{latestRow.key}</span>
              )}
            </span>
          )}
        </button>
        {expanded && (
          <div className="flex flex-col gap-1.5 border-t border-[var(--border-subtle)] p-1.5">
            {events.map((e) => (
              <EventCard
                key={e.message.id}
                event={e.event}
                message={e.message}
                pending={e.optimistic}
                spaceId={spaceId}
              />
            ))}
          </div>
        )}
      </div>
    </div>
  );
});
