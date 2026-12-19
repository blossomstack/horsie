use crate::session_store::SessionStore;
use async_trait::async_trait;
use chrono::{
    DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, SecondsFormat,
    TimeZone, Timelike, Utc,
};
use jarvis_core::{
    Extension, ExtensionContext, InboxSeverity, Result, Tool, ToolCall, ToolContext,
    ToolDefinition, ToolResult, new_id,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Minimum allowed interval in seconds for repeating interval schedules.
pub const MIN_INTERVAL_SECS: u64 = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScheduleKind {
    Once,
    Interval { interval_secs: u64 },
    Cron { expr: String, timezone: String },
}

impl ScheduleKind {
    pub fn kind_str(&self) -> &'static str {
        match self {
            ScheduleKind::Once => "once",
            ScheduleKind::Interval { .. } => "interval",
            ScheduleKind::Cron { .. } => "cron",
        }
    }

    pub fn describe(&self) -> String {
        match self {
            ScheduleKind::Once => "once".to_string(),
            ScheduleKind::Interval { interval_secs } => format!("every {interval_secs}s"),
            ScheduleKind::Cron { expr, timezone } => format!("cron `{expr}` ({timezone})"),
        }
    }
}

fn default_schedule_severity() -> InboxSeverity {
    InboxSeverity::Urgent
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledTask {
    pub id: String,
    pub session_id: String,
    pub label: Option<String>,
    pub prompt: String,
    pub kind: ScheduleKind,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub run_count: u64,
    pub max_runs: Option<u64>,
    pub enabled: bool,
    #[serde(default)]
    pub paused_by_bot: bool,
    #[serde(default = "default_schedule_severity")]
    pub severity: InboxSeverity,
    pub created_at: DateTime<Utc>,
}

impl ScheduledTask {
    /// Computes the next run time after `after` according to `self.kind`, returning `None`
    /// if the schedule is one-shot or has reached `max_runs`.
    pub fn compute_next_run_after(&self, after: DateTime<Utc>, next_run_count: u64) -> Option<DateTime<Utc>> {
        if let Some(max) = self.max_runs {
            if next_run_count >= max {
                return None;
            }
        }
        match &self.kind {
            ScheduleKind::Once => None,
            ScheduleKind::Interval { interval_secs } => {
                Some(after + Duration::seconds((*interval_secs).max(MIN_INTERVAL_SECS) as i64))
            }
            ScheduleKind::Cron { expr, timezone } => {
                let parsed = CronExpr::parse(expr).ok()?;
                parsed.next_after(after, timezone.eq_ignore_ascii_case("utc"))
            }
        }
    }
}

/// Formats a UTC timestamp in canonical sortable RFC3339 format (`YYYY-MM-DDTHH:MM:SS.sssZ`)
/// so SQLite text comparisons (`next_run_at <= ?1`) are always exact.
pub fn format_utc_sortable(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

// ---------------------------------------------------------------------------
// 5-field Cron Expression Parser & Next-Occurrence Calculator
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CronExpr {
    minutes: BTreeSet<u32>,
    hours: BTreeSet<u32>,
    dom: BTreeSet<u32>,
    dom_wildcard: bool,
    months: BTreeSet<u32>,
    dow: BTreeSet<u32>,
    dow_wildcard: bool,
}

impl CronExpr {
    /// Parses a standard 5-field cron expression (`min hour dom month dow`) or a common alias
    /// (`@hourly`, `@daily`, `@midnight`, `@weekly`, `@monthly`, `@yearly`, `@annually`).
    pub fn parse(input: &str) -> std::result::Result<Self, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("cron expression cannot be empty".to_string());
        }

        let expanded = match trimmed.to_ascii_lowercase().as_str() {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" | "@midnight" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            _ => trimmed,
        };

        let fields: Vec<&str> = expanded.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "expected 5 cron fields (minute hour day-of-month month day-of-week), got {}",
                fields.len()
            ));
        }

        let (minutes, _) = parse_field(fields[0], 0, 59, false, None)?;
        let (hours, _) = parse_field(fields[1], 0, 23, false, None)?;
        let (dom, dom_wildcard) = parse_field(fields[2], 1, 31, false, None)?;
        let (months, _) = parse_field(fields[3], 1, 12, false, Some(parse_month_name))?;
        let (dow, dow_wildcard) = parse_field(fields[4], 0, 7, true, Some(parse_dow_name))?;

        Ok(Self {
            minutes,
            hours,
            dom,
            dom_wildcard,
            months,
            dow,
            dow_wildcard,
        })
    }

    fn day_matches(&self, date: NaiveDate) -> bool {
        let dom_match = self.dom.contains(&date.day());
        let dow_num = date.weekday().num_days_from_sunday(); // 0 = Sunday .. 6 = Saturday
        let dow_match = self.dow.contains(&dow_num);

        // Standard cron semantics: if both DOM and DOW are explicitly restricted,
        // match when either matches; otherwise both must match.
        if !self.dom_wildcard && !self.dow_wildcard {
            dom_match || dow_match
        } else {
            dom_match && dow_match
        }
    }

    /// Computes the next occurrence strictly after `after`.
    /// Evaluates in UTC when `use_utc` is true, or in the system's local timezone otherwise.
    pub fn next_after(&self, after: DateTime<Utc>, use_utc: bool) -> Option<DateTime<Utc>> {
        if use_utc {
            let start_naive = (after + Duration::minutes(1))
                .naive_utc()
                .with_second(0)?
                .with_nanosecond(0)?;
            let next_naive = self.next_naive(start_naive)?;
            Some(Utc.from_utc_datetime(&next_naive))
        } else {
            let local_after = after.with_timezone(&Local);
            let mut cursor = (local_after + Duration::minutes(1))
                .naive_local()
                .with_second(0)?
                .with_nanosecond(0)?;

            // Loop handles DST gaps where a local wall-clock time does not exist.
            for _ in 0..8 {
                let candidate = self.next_naive(cursor)?;
                match Local.from_local_datetime(&candidate) {
                    chrono::LocalResult::Single(dt) => {
                        let utc = dt.with_timezone(&Utc);
                        if utc > after {
                            return Some(utc);
                        }
                        cursor = candidate + Duration::minutes(1);
                    }
                    chrono::LocalResult::Ambiguous(dt1, dt2) => {
                        let u1 = dt1.with_timezone(&Utc);
                        if u1 > after {
                            return Some(u1);
                        }
                        let u2 = dt2.with_timezone(&Utc);
                        if u2 > after {
                            return Some(u2);
                        }
                        cursor = candidate + Duration::minutes(1);
                    }
                    chrono::LocalResult::None => {
                        // Skipped by spring-forward DST gap; advance 1 minute and retry.
                        cursor = candidate + Duration::minutes(1);
                    }
                }
            }
            None
        }
    }

    fn next_naive(&self, start: NaiveDateTime) -> Option<NaiveDateTime> {
        let mut year = start.year();
        let max_year = year + 5;
        let mut month = start.month();
        let mut day = start.day();
        let mut hour = start.hour();
        let mut minute = start.minute();

        let first_month = *self.months.iter().next()?;
        let first_hour = *self.hours.iter().next()?;
        let first_minute = *self.minutes.iter().next()?;

        while year <= max_year {
            // 1. Find matching month
            if let Some(&m) = self.months.range(month..).next() {
                if m != month {
                    month = m;
                    day = 1;
                    hour = first_hour;
                    minute = first_minute;
                }
            } else {
                year += 1;
                month = first_month;
                day = 1;
                hour = first_hour;
                minute = first_minute;
                continue;
            }

            // 2. Find matching day within (year, month)
            let dim = days_in_month(year, month);
            let mut found_day = None;
            for d in day..=dim {
                if let Some(date) = NaiveDate::from_ymd_opt(year, month, d) {
                    if self.day_matches(date) {
                        found_day = Some(d);
                        break;
                    }
                }
            }
            let Some(d) = found_day else {
                if month == 12 {
                    year += 1;
                    month = first_month;
                } else {
                    month += 1;
                }
                day = 1;
                hour = first_hour;
                minute = first_minute;
                continue;
            };
            if d != day {
                day = d;
                hour = first_hour;
                minute = first_minute;
            }

            // 3. Find matching hour
            if let Some(&h) = self.hours.range(hour..).next() {
                if h != hour {
                    hour = h;
                    minute = first_minute;
                }
            } else {
                day += 1;
                hour = first_hour;
                minute = first_minute;
                if day > dim {
                    if month == 12 {
                        year += 1;
                        month = first_month;
                    } else {
                        month += 1;
                    }
                    day = 1;
                }
                continue;
            }

            // 4. Find matching minute
            if let Some(&min) = self.minutes.range(minute..).next() {
                let date = NaiveDate::from_ymd_opt(year, month, day)?;
                let time = NaiveTime::from_hms_opt(hour, min, 0)?;
                return Some(NaiveDateTime::new(date, time));
            } else {
                hour += 1;
                minute = first_minute;
                if hour > 23 {
                    hour = first_hour;
                    day += 1;
                    if day > dim {
                        if month == 12 {
                            year += 1;
                            month = first_month;
                        } else {
                            month += 1;
                        }
                        day = 1;
                    }
                }
                continue;
            }
        }

        None
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_y, next_m) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let first_of_next = NaiveDate::from_ymd_opt(next_y, next_m, 1).expect("valid date");
    first_of_next
        .pred_opt()
        .expect("valid pred date")
        .day()
}

fn parse_month_name(s: &str) -> Option<u32> {
    match s.to_ascii_uppercase().as_str() {
        "JAN" => Some(1),
        "FEB" => Some(2),
        "MAR" => Some(3),
        "APR" => Some(4),
        "MAY" => Some(5),
        "JUN" => Some(6),
        "JUL" => Some(7),
        "AUG" => Some(8),
        "SEP" => Some(9),
        "OCT" => Some(10),
        "NOV" => Some(11),
        "DEC" => Some(12),
        _ => None,
    }
}

fn parse_dow_name(s: &str) -> Option<u32> {
    match s.to_ascii_uppercase().as_str() {
        "SUN" => Some(0),
        "MON" => Some(1),
        "TUE" => Some(2),
        "WED" => Some(3),
        "THU" => Some(4),
        "FRI" => Some(5),
        "SAT" => Some(6),
        _ => None,
    }
}

fn parse_value(
    token: &str,
    min: u32,
    max: u32,
    name_fn: Option<fn(&str) -> Option<u32>>,
) -> std::result::Result<u32, String> {
    let val = if let Some(f) = name_fn {
        if let Some(n) = f(token) {
            n
        } else {
            token
                .parse::<u32>()
                .map_err(|_| format!("invalid cron value '{token}'"))?
        }
    } else {
        token
            .parse::<u32>()
            .map_err(|_| format!("invalid cron value '{token}'"))?
    };

    if val < min || val > max {
        return Err(format!("cron value {val} out of range {min}..={max}"));
    }
    Ok(val)
}

fn parse_field(
    field: &str,
    min: u32,
    max: u32,
    normalize_sunday_7: bool,
    name_fn: Option<fn(&str) -> Option<u32>>,
) -> std::result::Result<(BTreeSet<u32>, bool), String> {
    let is_wildcard = field == "*";
    let mut set = BTreeSet::new();

    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("empty segment in cron field '{field}'"));
        }

        let (base, step) = if let Some((b, s)) = part.split_once('/') {
            let step: u32 = s
                .parse()
                .map_err(|_| format!("invalid cron step '{s}' in '{field}'"))?;
            if step == 0 {
                return Err(format!("cron step cannot be 0 in '{field}'"));
            }
            (b, step)
        } else {
            (part, 1)
        };

        let (start, end) = if base == "*" {
            (min, if normalize_sunday_7 { 6 } else { max })
        } else if let Some((a, b)) = base.split_once('-') {
            let s = parse_value(a, min, max, name_fn)?;
            let e = parse_value(b, min, max, name_fn)?;
            if s > e {
                return Err(format!("invalid cron range '{base}': start > end"));
            }
            (s, e)
        } else {
            let v = parse_value(base, min, max, name_fn)?;
            if part.contains('/') {
                (v, if normalize_sunday_7 { 6 } else { max })
            } else {
                (v, v)
            }
        };

        let mut cur = start;
        while cur <= end {
            let normalized = if normalize_sunday_7 && cur == 7 { 0 } else { cur };
            set.insert(normalized);
            cur = cur.saturating_add(step);
        }
    }

    if set.is_empty() {
        return Err(format!("cron field '{field}' matched no values"));
    }

    Ok((set, is_wildcard))
}

// ---------------------------------------------------------------------------
// Extension & `schedule` Tool
// ---------------------------------------------------------------------------

/// Registers the `schedule` tool for one-shot timers, repeating intervals, and cron wake-ups.
pub struct ScheduleExtension {
    store: Arc<SessionStore>,
}

impl ScheduleExtension {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl Extension for ScheduleExtension {
    fn id(&self) -> &str {
        "jarvis.extension.schedule"
    }

    fn name(&self) -> &str {
        "Session Scheduler"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_tool(Arc::new(ScheduleTool {
            store: self.store.clone(),
        }));
        Ok(())
    }
}

struct ScheduleTool {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Tool for ScheduleTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "schedule".to_string(),
            description: "Schedule automatic wake-ups for the current session: one-shot (`delay_secs` or `run_at`), repeating (`interval_secs`), or 5-field cron (`cron`, e.g. `0 9 * * 1-5`, `@daily`, `*/15 * * * *`). Schedules persist across app restarts.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["create", "list", "cancel", "pause", "resume"],
                        "description": "Operation to perform"
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Wake-up message delivered to this session when the schedule fires (required for `create`)"
                    },
                    "label": {
                        "type": "string",
                        "description": "Optional short label for this schedule"
                    },
                    "delay_secs": {
                        "type": "integer",
                        "description": "One-shot timer: wake up after this many seconds (for `create`)"
                    },
                    "run_at": {
                        "type": "string",
                        "description": "One-shot timer: ISO-8601 / RFC3339 timestamp to wake up at, e.g. '2025-12-17T15:30:00Z' (for `create`)"
                    },
                    "interval_secs": {
                        "type": "integer",
                        "description": "Repeating timer: wake up every N seconds (minimum 5s, for `create`)"
                    },
                    "cron": {
                        "type": "string",
                        "description": "Repeating cron schedule: 5-field expression (`min hour dom month dow`) or alias (`@hourly`, `@daily`, `@weekly`, `@monthly`) (for `create`)"
                    },
                    "timezone": {
                        "type": "string",
                        "enum": ["local", "utc"],
                        "description": "Timezone for cron evaluation (default: 'local')"
                    },
                    "max_runs": {
                        "type": "integer",
                        "description": "Optional maximum number of times a repeating/cron schedule will fire before auto-disabling"
                    },
                    "severity": {
                        "type": "string",
                        "enum": ["low", "info", "warning", "urgent"],
                        "description": "Priority/severity for bot inbox routing when this schedule fires (default: 'urgent')"
                    },
                    "schedule_id": {
                        "type": "string",
                        "description": "Target schedule ID (required for `cancel`, `pause`, `resume`)"
                    },
                    "include_disabled": {
                        "type": "boolean",
                        "description": "Include completed/paused schedules when listing (default: false)"
                    }
                },
                "required": ["action"]
            }),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(action) = call.arguments.get("action").and_then(|v| v.as_str()) else {
            return Ok(ToolResult::error(
                &call.id,
                "schedule",
                "Missing required argument: action",
            ));
        };

        match action {
            "create" => self.handle_create(call, ctx),
            "list" => self.handle_list(call, ctx),
            "cancel" => self.handle_cancel(call, ctx),
            "pause" => self.handle_pause_resume(call, ctx, false),
            "resume" => self.handle_pause_resume(call, ctx, true),
            other => Ok(ToolResult::error(
                &call.id,
                "schedule",
                format!("Unknown action '{other}'. Expected one of: create, list, cancel, pause, resume"),
            )),
        }
    }
}

impl ScheduleTool {
    fn handle_create(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(prompt) = call
            .arguments
            .get("prompt")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(ToolResult::error(
                &call.id,
                "schedule",
                "Missing required argument: prompt",
            ));
        };

        let label = call
            .arguments
            .get("label")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let delay_secs = call.arguments.get("delay_secs").and_then(|v| v.as_u64());
        let run_at_str = call
            .arguments
            .get("run_at")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let interval_secs = call.arguments.get("interval_secs").and_then(|v| v.as_u64());
        let cron_str = call
            .arguments
            .get("cron")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let spec_count = delay_secs.is_some() as u8
            + run_at_str.is_some() as u8
            + interval_secs.is_some() as u8
            + cron_str.is_some() as u8;

        if spec_count == 0 {
            return Ok(ToolResult::error(
                &call.id,
                "schedule",
                "Specify exactly one of: delay_secs, run_at, interval_secs, or cron",
            ));
        }
        if spec_count > 1 {
            return Ok(ToolResult::error(
                &call.id,
                "schedule",
                "Provide only one timing mode: delay_secs, run_at, interval_secs, or cron",
            ));
        }

        let now = Utc::now();
        let (kind, next_run_at) = if let Some(secs) = delay_secs {
            if secs == 0 {
                return Ok(ToolResult::error(
                    &call.id,
                    "schedule",
                    "delay_secs must be at least 1",
                ));
            }
            (ScheduleKind::Once, now + Duration::seconds(secs as i64))
        } else if let Some(ts) = run_at_str {
            let parsed = match DateTime::parse_from_rfc3339(ts) {
                Ok(dt) => dt.with_timezone(&Utc),
                Err(e) => {
                    return Ok(ToolResult::error(
                        &call.id,
                        "schedule",
                        format!("Invalid RFC3339 run_at timestamp '{ts}': {e}"),
                    ));
                }
            };
            if parsed <= now {
                return Ok(ToolResult::error(
                    &call.id,
                    "schedule",
                    "run_at must be in the future",
                ));
            }
            (ScheduleKind::Once, parsed)
        } else if let Some(secs) = interval_secs {
            if secs < MIN_INTERVAL_SECS {
                return Ok(ToolResult::error(
                    &call.id,
                    "schedule",
                    format!("interval_secs must be at least {MIN_INTERVAL_SECS} seconds"),
                ));
            }
            (
                ScheduleKind::Interval {
                    interval_secs: secs,
                },
                now + Duration::seconds(secs as i64),
            )
        } else if let Some(expr) = cron_str {
            let tz = call
                .arguments
                .get("timezone")
                .and_then(|v| v.as_str())
                .unwrap_or("local")
                .to_ascii_lowercase();
            if tz != "local" && tz != "utc" {
                return Ok(ToolResult::error(
                    &call.id,
                    "schedule",
                    "timezone must be 'local' or 'utc'",
                ));
            }
            let parsed = match CronExpr::parse(expr) {
                Ok(c) => c,
                Err(e) => {
                    return Ok(ToolResult::error(
                        &call.id,
                        "schedule",
                        format!("Invalid cron expression '{expr}': {e}"),
                    ));
                }
            };
            let Some(next) = parsed.next_after(now, tz == "utc") else {
                return Ok(ToolResult::error(
                    &call.id,
                    "schedule",
                    format!("Cron expression '{expr}' has no upcoming occurrence within 5 years"),
                ));
            };
            (
                ScheduleKind::Cron {
                    expr: expr.to_string(),
                    timezone: tz,
                },
                next,
            )
        } else {
            unreachable!()
        };

        let max_runs = call.arguments.get("max_runs").and_then(|v| v.as_u64());
        if max_runs == Some(0) {
            return Ok(ToolResult::error(
                &call.id,
                "schedule",
                "max_runs must be at least 1",
            ));
        }

        let severity = match call.arguments.get("severity") {
            None | Some(serde_json::Value::Null) => InboxSeverity::Urgent,
            Some(v) => {
                let Some(raw) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return Ok(ToolResult::error(
                        &call.id,
                        "schedule",
                        "Invalid severity: expected one of 'low', 'info', 'warning', 'urgent'",
                    ));
                };
                match InboxSeverity::parse(raw) {
                    Some(sev) => sev,
                    None => {
                        return Ok(ToolResult::error(
                            &call.id,
                            "schedule",
                            format!(
                                "Invalid severity '{raw}'. Expected one of: low, info, warning, urgent"
                            ),
                        ));
                    }
                }
            }
        };

        let task = ScheduledTask {
            id: format!("sched_{}", &new_id()[..8]),
            session_id: ctx.session_id.clone(),
            label,
            prompt: prompt.to_string(),
            kind,
            next_run_at: Some(next_run_at),
            last_run_at: None,
            run_count: 0,
            max_runs,
            enabled: true,
            paused_by_bot: false,
            severity,
            created_at: now,
        };

        self.store.create_schedule(&task)?;

        let local_next = next_run_at
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S %Z");
        let text = format!(
            "Created schedule {}\nlabel: {}\nseverity: {}\nkind: {}\nnext_run_at: {} ({})\nmax_runs: {}\nprompt: {}",
            task.id,
            task.label.as_deref().unwrap_or("(none)"),
            task.severity.as_str(),
            task.kind.describe(),
            format_utc_sortable(next_run_at),
            local_next,
            task.max_runs
                .map(|m| m.to_string())
                .unwrap_or_else(|| "unlimited".to_string()),
            task.prompt
        );
        Ok(ToolResult::text(&call.id, "schedule", text))
    }

    fn handle_list(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let include_disabled = call
            .arguments
            .get("include_disabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let tasks = self
            .store
            .list_schedules(&ctx.session_id, include_disabled)?;
        if tasks.is_empty() {
            return Ok(ToolResult::text(
                &call.id,
                "schedule",
                "No schedules found for this session.",
            ));
        }

        let lines: Vec<String> = tasks
            .into_iter()
            .map(|t| {
                let status = if t.enabled {
                    "active"
                } else if t.paused_by_bot {
                    "paused (bot paused)"
                } else {
                    "disabled"
                };
                let next = t
                    .next_run_at
                    .map(|dt| {
                        format!(
                            "{} ({})",
                            format_utc_sortable(dt),
                            dt.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S %Z")
                        )
                    })
                    .unwrap_or_else(|| "none".to_string());
                let label = t
                    .label
                    .as_deref()
                    .map(|l| format!(" \"{l}\""))
                    .unwrap_or_default();
                let runs = match t.max_runs {
                    Some(max) => format!("{}/{}", t.run_count, max),
                    None => t.run_count.to_string(),
                };
                format!(
                    "- {}{} | {} | severity: {} | {} | next: {} | runs: {} | prompt: {}",
                    t.id,
                    label,
                    status,
                    t.severity.as_str(),
                    t.kind.describe(),
                    next,
                    runs,
                    t.prompt
                )
            })
            .collect();

        Ok(ToolResult::text(&call.id, "schedule", lines.join("\n")))
    }

    fn handle_cancel(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult> {
        let Some(schedule_id) = call
            .arguments
            .get("schedule_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(ToolResult::error(
                &call.id,
                "schedule",
                "Missing required argument: schedule_id",
            ));
        };

        if self.store.delete_schedule(&ctx.session_id, schedule_id)? {
            Ok(ToolResult::text(
                &call.id,
                "schedule",
                format!("Cancelled schedule {schedule_id}."),
            ))
        } else {
            Ok(ToolResult::error(
                &call.id,
                "schedule",
                format!("Schedule not found in this session: {schedule_id}"),
            ))
        }
    }

    fn handle_pause_resume(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        enable: bool,
    ) -> Result<ToolResult> {
        let Some(schedule_id) = call
            .arguments
            .get("schedule_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(ToolResult::error(
                &call.id,
                "schedule",
                "Missing required argument: schedule_id",
            ));
        };

        let Some(task) = self.store.get_schedule(&ctx.session_id, schedule_id)? else {
            return Ok(ToolResult::error(
                &call.id,
                "schedule",
                format!("Schedule not found in this session: {schedule_id}"),
            ));
        };

        let next_run = if enable {
            let now = Utc::now();
            match &task.kind {
                ScheduleKind::Once => {
                    if task.next_run_at.map(|dt| dt > now).unwrap_or(false) {
                        task.next_run_at
                    } else {
                        return Ok(ToolResult::error(
                            &call.id,
                            "schedule",
                            "Cannot resume an expired one-shot schedule; create a new one instead.",
                        ));
                    }
                }
                _ => match task.compute_next_run_after(now, task.run_count) {
                    Some(dt) => Some(dt),
                    None => {
                        return Ok(ToolResult::error(
                            &call.id,
                            "schedule",
                            "Schedule has already reached max_runs or has no future occurrence.",
                        ));
                    }
                },
            }
        } else {
            task.next_run_at
        };

        self.store
            .set_schedule_enabled(&ctx.session_id, schedule_id, enable, next_run)?;

        if enable {
            let next_str = next_run
                .map(format_utc_sortable)
                .unwrap_or_else(|| "none".to_string());
            Ok(ToolResult::text(
                &call.id,
                "schedule",
                format!("Resumed schedule {schedule_id}. next_run_at: {next_str}"),
            ))
        } else {
            Ok(ToolResult::text(
                &call.id,
                "schedule",
                format!("Paused schedule {schedule_id}."),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
    }

    #[test]
    fn cron_step_and_range_utc() {
        let cron = CronExpr::parse("*/15 9-17 * * 1-5").unwrap();
        // Friday 2025-05-02 17:00:00 -> next is Friday 17:15
        assert_eq!(
            cron.next_after(utc(2025, 5, 2, 17, 0, 0), true),
            Some(utc(2025, 5, 2, 17, 15, 0))
        );
        // Friday 2025-05-02 17:45:00 -> skips weekend, Monday 2025-05-05 09:00
        assert_eq!(
            cron.next_after(utc(2025, 5, 2, 17, 45, 0), true),
            Some(utc(2025, 5, 5, 9, 0, 0))
        );
    }

    #[test]
    fn cron_aliases_and_names() {
        let daily = CronExpr::parse("@daily").unwrap();
        assert_eq!(
            daily.next_after(utc(2025, 5, 2, 12, 30, 0), true),
            Some(utc(2025, 5, 3, 0, 0, 0))
        );

        let named = CronExpr::parse("30 8 1 JAN,JUL *").unwrap();
        assert_eq!(
            named.next_after(utc(2025, 1, 1, 8, 30, 0), true),
            Some(utc(2025, 7, 1, 8, 30, 0))
        );

        // Sunday as 7 or SUN
        let sun = CronExpr::parse("0 10 * * 7").unwrap();
        assert_eq!(
            sun.next_after(utc(2025, 5, 3, 12, 0, 0), true), // Saturday
            Some(utc(2025, 5, 4, 10, 0, 0))                  // Sunday
        );
    }

    #[test]
    fn cron_dom_and_dow_or_semantics() {
        // 15th of month OR Monday at 09:00
        let cron = CronExpr::parse("0 9 15 * MON").unwrap();
        // 2025-05-11 is Sunday -> Monday 2025-05-12 matches DOW
        assert_eq!(
            cron.next_after(utc(2025, 5, 11, 10, 0, 0), true),
            Some(utc(2025, 5, 12, 9, 0, 0))
        );
        // After Monday 2025-05-12 09:00 -> Thursday 2025-05-15 matches DOM
        assert_eq!(
            cron.next_after(utc(2025, 5, 12, 9, 0, 0), true),
            Some(utc(2025, 5, 15, 9, 0, 0))
        );
    }

    #[test]
    fn cron_leap_year_and_invalid() {
        let feb29 = CronExpr::parse("0 0 29 2 *").unwrap();
        assert_eq!(
            feb29.next_after(utc(2025, 1, 1, 0, 0, 0), true),
            Some(utc(2028, 2, 29, 0, 0, 0))
        );

        // Impossible date Feb 31 returns None safely
        let feb31 = CronExpr::parse("0 0 31 2 *").unwrap();
        assert_eq!(feb31.next_after(utc(2025, 1, 1, 0, 0, 0), true), None);

        assert!(CronExpr::parse("not a cron").is_err());
        assert!(CronExpr::parse("60 * * * *").is_err());
        assert!(CronExpr::parse("*/0 * * * *").is_err());
    }
}
