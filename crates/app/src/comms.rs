use chrono::{DateTime, Local, Utc};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use horsie_api::comms::{CommsAttachment, CommsFeedItem, InterSpaceMessageKind};
use crate::state_guards::UploadedAttachmentIds;

/// Maximum characters shown in a collapsed comms message preview.
pub const COMMS_BODY_PREVIEW_MAX_CHARS: usize = 320;
/// Maximum lines shown in a collapsed comms message preview.
pub const COMMS_BODY_PREVIEW_MAX_LINES: usize = 5;
/// Root space ID used by Horsie orchestrator bot.
pub const TI_ROOT_SPACE_ID: &str = horsie_core::ROOT_SPACE_ID;

/// A selectable `@mention` target shown in the Comms composer autocomplete popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommsMentionCandidate {
    pub alias: String,
    pub icon: String,
    pub label: String,
    pub subtitle: String,
    pub space_id: Option<String>,
}

/// Active `@` token detected at the cursor in the Comms composer input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommsMentionTrigger {
    pub start: usize,
    pub end: usize,
    pub query: String,
}

/// Autocomplete popover state for `@mention` selection in the Comms composer.
#[derive(Debug, Clone, Default)]
pub struct CommsMentionMenuState {
    pub trigger: Option<CommsMentionTrigger>,
    pub candidates: Vec<CommsMentionCandidate>,
    pub selected_idx: usize,
    pub dismissed_at: Option<usize>,
}

impl CommsMentionMenuState {
    pub fn is_open(&self) -> bool {
        self.trigger.is_some() && !self.candidates.is_empty()
    }

    pub fn close(&mut self, remember_dismiss: bool) {
        if remember_dismiss {
            self.dismissed_at = self.trigger.as_ref().map(|t| t.start);
        } else {
            self.dismissed_at = None;
        }
        self.trigger = None;
        self.candidates.clear();
        self.selected_idx = 0;
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = self.candidates.len();
        if len == 0 {
            return;
        }
        let next = (self.selected_idx as isize + delta).rem_euclid(len as isize);
        self.selected_idx = next as usize;
    }
}

/// A file or image staged in the Comms composer waiting to be uploaded on send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCommsAttachment {
    pub id: String,
    pub filename: String,
    pub media_type: String,
    pub size_bytes: i64,
    pub is_image: bool,
    pub source_path: Option<PathBuf>,
    /// In-memory fallback bytes when a pasted image could not be written to disk.
    pub fallback_bytes: Option<Vec<u8>>,
}

impl PendingCommsAttachment {
    pub fn label(&self) -> String {
        self.filename.clone()
    }
}

/// Non-destructive ambiguity prompt shown above the Comms composer when auto-routing
/// could not pick a target with high confidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommsAmbiguityState {
    pub reason: String,
    pub suggested_targets: Vec<String>,
}

/// In-memory state for the Group Chat Comms View.
#[derive(Debug, Clone, Default)]
pub struct CommsFeedState {
    /// Chronological items: oldest at index 0, newest at the end.
    pub items: Vec<CommsFeedItem>,
    pub space_filter: Option<String>,
    pub thread_filter: Option<String>,
    pub loading: bool,
    pub error: Option<String>,
    /// Per-item expanded state for `Show more` / `Show less` toggling.
    pub expanded_item_ids: HashSet<String>,
    /// Pending attachments staged in the Comms composer.
    pub pending_attachments: Vec<PendingCommsAttachment>,
    /// Cached local paths for downloaded Comms attachments (`attachment_id -> local_path`).
    pub attachment_cache: HashMap<String, PathBuf>,
    /// Attachment IDs currently being downloaded to avoid duplicate requests.
    pub attachment_fetching: HashSet<String>,
    pub sending: bool,
    /// Server upload IDs for staged attachments that were already uploaded by an earlier
    /// (failed or ambiguous) send, so a retry doesn't upload the same file again.
    pub uploaded_attachment_ids: UploadedAttachmentIds,
    pub send_error: Option<String>,
    pub send_hint: Option<String>,
    pub ambiguity: Option<CommsAmbiguityState>,
    pub pending_scroll_to_bottom: bool,
    pub mention_menu: CommsMentionMenuState,
}

impl CommsFeedState {
    /// Replace cached items with a fresh server response.
    ///
    /// The `/api/v1/comms/feed` endpoint returns items newest-first (`DESC`); this method
    /// reverses them into chronological chat order (oldest at top, newest at bottom) and
    /// deduplicates by `item.id`.
    pub fn replace_items(&mut self, incoming: Vec<CommsFeedItem>) {
        let mut seen = HashSet::with_capacity(incoming.len());
        let mut chronological: Vec<CommsFeedItem> = incoming
            .into_iter()
            .filter(|item| seen.insert(item.id.clone()))
            .collect();
        chronological.reverse();
        self.items = chronological;
        self.loading = false;
        self.error = None;
        self.pending_scroll_to_bottom = true;
    }

    /// Apply a live `CommsFeedItemCreated` event (or a freshly delivered send item).
    ///
    /// Returns `true` when the item matched active filters, was not a duplicate, and was
    /// appended to the chronological timeline.
    pub fn apply_live_item(&mut self, item: CommsFeedItem) -> bool {
        if !feed_item_matches_filters(
            &item,
            self.space_filter.as_deref(),
            self.thread_filter.as_deref(),
        ) {
            return false;
        }
        if self.items.iter().any(|existing| existing.id == item.id) {
            return false;
        }
        self.items.push(item);
        self.pending_scroll_to_bottom = true;
        true
    }

    /// Return items matching the currently active space and thread filters.
    pub fn visible_items(&self) -> Vec<&CommsFeedItem> {
        self.items
            .iter()
            .filter(|item| {
                feed_item_matches_filters(
                    item,
                    self.space_filter.as_deref(),
                    self.thread_filter.as_deref(),
                )
            })
            .collect()
    }

    /// Check whether a long message body is currently expanded.
    pub fn is_expanded(&self, item_id: &str) -> bool {
        self.expanded_item_ids.contains(item_id)
    }

    /// Toggle `Show more` / `Show less` for the given item ID.
    pub fn toggle_expanded(&mut self, item_id: &str) {
        if !self.expanded_item_ids.remove(item_id) {
            self.expanded_item_ids.insert(item_id.to_string());
        }
    }

    /// Clear `space_filter` if it references a space ID that no longer exists.
    ///
    /// Returns `true` when a stale filter was cleared.
    pub fn clear_space_filter_if_missing(&mut self, valid_space_ids: &[String]) -> bool {
        let Some(current) = self.space_filter.as_deref() else {
            return false;
        };
        if valid_space_ids.iter().any(|id| id == current) {
            return false;
        }
        self.space_filter = None;
        true
    }

    /// Stage a pending attachment in the Comms composer.
    pub fn add_pending_attachment(&mut self, attachment: PendingCommsAttachment) {
        self.pending_attachments.push(attachment);
    }

    /// Remove a pending attachment by ID. Returns `true` if removed.
    pub fn remove_pending_attachment(&mut self, id: &str) -> bool {
        let before = self.pending_attachments.len();
        self.pending_attachments.retain(|att| att.id != id);
        self.uploaded_attachment_ids.forget(id);
        self.pending_attachments.len() != before
    }

    /// Drops a feed item by id (e.g. the mirror of a queued message the user cancelled).
    pub fn remove_item(&mut self, id: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|item| item.id != id);
        self.items.len() != before
    }

    /// Clear all pending attachments from the Comms composer.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn clear_pending_attachments(&mut self) {
        self.pending_attachments.clear();
        self.uploaded_attachment_ids.clear();
    }

    /// Drain pending attachments for upload on send.
    pub fn take_pending_attachments(&mut self) -> Vec<PendingCommsAttachment> {
        std::mem::take(&mut self.pending_attachments)
    }

    /// Restore pending attachments after a failed send, keeping their original order.
    pub fn restore_pending_attachments(&mut self, mut restored: Vec<PendingCommsAttachment>) {
        if restored.is_empty() {
            return;
        }
        let existing = std::mem::take(&mut self.pending_attachments);
        restored.extend(existing);
        self.pending_attachments = restored;
    }

    /// Return `true` when at least one attachment is staged in the Comms composer.
    pub fn has_pending_attachments(&self) -> bool {
        !self.pending_attachments.is_empty()
    }

    /// Record an ambiguous auto-routing response with deduplicated target chips.
    pub fn set_ambiguity(&mut self, reason: Option<String>, suggested_targets: Vec<String>) {
        let trimmed_reason = reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "Not sure who should handle this — pick a target.".to_string());
        self.ambiguity = Some(CommsAmbiguityState {
            reason: trimmed_reason,
            suggested_targets: build_ambiguity_target_chips(&suggested_targets),
        });
    }

    /// Dismiss the inline auto-routing ambiguity banner.
    pub fn clear_ambiguity(&mut self) {
        self.ambiguity = None;
    }
}

/// Returns `true` when a MIME type is a safe raster image format suitable for inline display.
pub fn is_safe_raster_image_mime(mime_type: &str) -> bool {
    horsie_core::is_raster_image_mime(mime_type)
}

/// Returns `true` when a `CommsAttachment` should be rendered as an inline image thumbnail.
pub fn is_safe_image_attachment(att: &CommsAttachment) -> bool {
    att.is_image && is_safe_raster_image_mime(&att.mime_type)
}

/// Format a byte count into a compact human-readable size label (e.g. `512 B`, `1.4 KB`, `2.3 MB`).
pub fn format_attachment_size(bytes: i64) -> String {
    let bytes = bytes.max(0) as f64;
    if bytes < 1024.0 {
        format!("{:.0} B", bytes)
    } else if bytes < 1024.0 * 1024.0 {
        format!("{:.1} KB", bytes / 1024.0)
    } else if bytes < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} MB", bytes / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GB", bytes / (1024.0 * 1024.0 * 1024.0))
    }
}

/// Build a safe local cache filename for a downloaded Comms attachment, preserving an ASCII extension.
pub fn safe_attachment_cache_filename(id: &str, filename: &str) -> String {
    let safe_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let stem = if safe_id.is_empty() {
        "attachment".to_string()
    } else {
        safe_id
    };
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            e.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(10)
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .filter(|e| !e.is_empty());
    match ext {
        Some(ext) => format!("{stem}.{ext}"),
        None => stem,
    }
}

/// Check whether a unified comms feed item matches optional space and thread filters.
pub fn feed_item_matches_filters(
    item: &CommsFeedItem,
    space_filter: Option<&str>,
    thread_filter: Option<&str>,
) -> bool {
    if let Some(space_id) = space_filter.map(str::trim).filter(|s| !s.is_empty())
        && item.sender_space_id.as_deref() != Some(space_id)
        && item.recipient_space_id.as_deref() != Some(space_id)
    {
        return false;
    }
    if let Some(thread_id) = thread_filter.map(str::trim).filter(|s| !s.is_empty())
        && item.thread_id.as_deref() != Some(thread_id)
    {
        return false;
    }
    true
}

/// Returns `true` when a feed item represents a compaction or system notice that should
/// render as a compact centered indicator rather than a chat bubble.
pub fn is_system_notice_item(item: &CommsFeedItem) -> bool {
    item.sender_type.trim().eq_ignore_ascii_case("system")
        || item.source_kind.trim().eq_ignore_ascii_case("compaction")
}

/// Returns `true` when a feed item was automatically routed by the light-model router.
pub fn is_auto_routed_item(item: &CommsFeedItem) -> bool {
    item.routed_by
        .as_deref()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("auto"))
}

/// Deduplicate suggested auto-routing target aliases and always append `Horsie` and `all`
/// if not already present.
pub fn build_ambiguity_target_chips(suggested_targets: &[String]) -> Vec<String> {
    let mut chips: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for raw in suggested_targets
        .iter()
        .map(String::as_str)
        .chain(["Horsie", "all"])
    {
        let cleaned = raw.trim().trim_start_matches('@').trim();
        if cleaned.is_empty() {
            continue;
        }
        if seen.insert(cleaned.to_ascii_lowercase()) {
            chips.push(cleaned.to_string());
        }
    }

    chips
}

/// Prepend `@<alias> ` to a Comms composer draft so the next send routes explicitly.
pub fn prepend_comms_target(draft: &str, alias: &str) -> String {
    let cleaned = alias.trim().trim_start_matches('@').trim();
    if cleaned.is_empty() {
        return draft.to_string();
    }
    let trimmed_start = draft.trim_start();
    if trimmed_start.is_empty() {
        format!("@{cleaned} ")
    } else {
        format!("@{cleaned} {trimmed_start}")
    }
}

/// Resolve the avatar emoji for a feed item sender.
pub fn sender_display_icon(item: &CommsFeedItem) -> String {
    if let Some(icon) = item
        .sender_icon
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return icon.to_string();
    }
    match item.sender_type.trim().to_ascii_lowercase().as_str() {
        "ti" | "horsie" => "🤖".to_string(),
        "user" => "👤".to_string(),
        "space_bot" | "bot" | "agent" | "maintainer" => "🧭".to_string(),
        _ => "💬".to_string(),
    }
}

/// Resolve the display name for a feed item sender.
pub fn sender_display_name(item: &CommsFeedItem) -> String {
    let trimmed = item.sender_name.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    match item.sender_type.trim().to_ascii_lowercase().as_str() {
        "ti" | "horsie" => "Horsie".to_string(),
        "user" => "You".to_string(),
        _ => "Agent".to_string(),
    }
}

/// Returns whether the `→ @recipient` routing target should be shown in a Comms bubble header.
///
/// Omits redundant `→ @You` (case-insensitive, with or without leading `@`) on non-user bubbles
/// and empty recipients on any bubble. Keeps agent→agent routing (`Marketing → @Engineering`).
/// The user's own bubbles show no target (their @mentions already name it), except when Horsie
/// auto-routed the message: the user picked no target then, so the bubble shows where it went.
pub fn should_show_recipient(item: &CommsFeedItem) -> bool {
    let raw = item.recipient_alias.trim();
    if raw.is_empty() {
        return false;
    }
    if item.sender_type.trim().eq_ignore_ascii_case("user") {
        return is_auto_routed_item(item);
    }
    let normalized = raw.trim_start_matches('@').trim();
    !normalized.is_empty() && !normalized.eq_ignore_ascii_case("you")
}

/// Build the clickable inline `@alias` recipient pill text.
pub fn recipient_pill_label(item: &CommsFeedItem) -> String {
    let raw_alias = item.recipient_alias.trim();
    let base = if raw_alias.is_empty() {
        "@unknown".to_string()
    } else if raw_alias.starts_with('@') {
        raw_alias.to_string()
    } else {
        format!("@{raw_alias}")
    };
    if let Some(title) = item
        .recipient_session_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && !base.contains(title)
    {
        format!("{base} · {title}")
    } else {
        base
    }
}

/// Return `true` when a message body exceeds the collapsed line or char threshold.
pub fn body_needs_clamp(body: &str) -> bool {
    body.lines().count() > COMMS_BODY_PREVIEW_MAX_LINES
        || body.chars().count() > COMMS_BODY_PREVIEW_MAX_CHARS
}

/// Return a UTF-8 safe collapsed preview of `body`, clamping to both max lines and max chars.
pub fn clamp_body_preview(body: &str) -> String {
    if !body_needs_clamp(body) {
        return body.to_string();
    }
    let mut result = String::new();
    let mut char_count = 0usize;
    let mut line_count = 0usize;
    let mut truncated = false;

    for (idx, line) in body.lines().enumerate() {
        if line_count >= COMMS_BODY_PREVIEW_MAX_LINES {
            truncated = true;
            break;
        }
        if idx > 0 {
            if char_count + 1 > COMMS_BODY_PREVIEW_MAX_CHARS {
                truncated = true;
                break;
            }
            result.push('\n');
            char_count += 1;
        }
        for ch in line.chars() {
            if char_count >= COMMS_BODY_PREVIEW_MAX_CHARS {
                truncated = true;
                break;
            }
            result.push(ch);
            char_count += 1;
        }
        line_count += 1;
        if truncated {
            break;
        }
    }

    let trimmed = result.trim_end();
    if truncated || trimmed.len() < body.trim_end().len() {
        format!("{trimmed}…")
    } else {
        trimmed.to_string()
    }
}

/// Build the `@mention` autocomplete pool: `@all`, `@Horsie`, then all active spaces.
pub fn build_mention_candidates(spaces: &[(String, String, String)]) -> Vec<CommsMentionCandidate> {
    let mut candidates = Vec::with_capacity(spaces.len() + 2);
    candidates.push(CommsMentionCandidate {
        alias: "all".to_string(),
        icon: "📢".to_string(),
        label: "All Agents".to_string(),
        subtitle: "Horsie + all active Spaces".to_string(),
        space_id: None,
    });
    candidates.push(CommsMentionCandidate {
        alias: "Horsie".to_string(),
        icon: "🤖".to_string(),
        label: "Horsie".to_string(),
        subtitle: "Root Orchestrator".to_string(),
        space_id: Some(TI_ROOT_SPACE_ID.to_string()),
    });

    for (space_id, name, icon) in spaces {
        let trimmed_name = name.trim();
        if space_id == TI_ROOT_SPACE_ID
            || trimmed_name.is_empty()
            || trimmed_name.eq_ignore_ascii_case("horsie")
            || trimmed_name.eq_ignore_ascii_case("all")
        {
            continue;
        }
        let icon = if icon.trim().is_empty() {
            "🧭".to_string()
        } else {
            icon.trim().to_string()
        };
        candidates.push(CommsMentionCandidate {
            alias: trimmed_name.to_string(),
            icon,
            label: trimmed_name.to_string(),
            subtitle: "Space Maintainer".to_string(),
            space_id: Some(space_id.clone()),
        });
    }

    candidates
}

fn floor_char_boundary(s: &str, mut index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    while index > 0 && !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Detect an active `@token` immediately before `cursor` (byte offset in `text`).
///
/// Triggers at the start of input or after whitespace, supporting chained mentions like
/// `@Infra @M`. Returns `None` for mid-word `@` (e.g. email addresses).
pub fn detect_mention_trigger(text: &str, cursor: usize) -> Option<CommsMentionTrigger> {
    let cursor = floor_char_boundary(text, cursor);
    let prefix = &text[..cursor];
    let at_pos = prefix.rfind('@')?;
    // Any whitespace between '@' and cursor means the user moved past that mention token.
    if prefix[at_pos + 1..].chars().any(char::is_whitespace) {
        return None;
    }
    // '@' must be at start of input or immediately preceded by whitespace.
    if at_pos > 0 {
        let prev_char = prefix[..at_pos].chars().next_back()?;
        if !prev_char.is_whitespace() {
            return None;
        }
    }
    Some(CommsMentionTrigger {
        start: at_pos,
        end: cursor,
        query: prefix[at_pos + 1..].to_string(),
    })
}

/// Filter and rank `@mention` candidates by `query`.
pub fn filter_mention_candidates(
    pool: &[CommsMentionCandidate],
    query: &str,
) -> Vec<CommsMentionCandidate> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return pool.to_vec();
    }

    let mut scored: Vec<(u8, usize, CommsMentionCandidate)> = pool
        .iter()
        .enumerate()
        .filter_map(|(idx, candidate)| {
            let alias_lower = candidate.alias.to_ascii_lowercase();
            let label_lower = candidate.label.to_ascii_lowercase();
            let rank = if alias_lower == needle {
                0
            } else if alias_lower.starts_with(&needle) {
                1
            } else if label_lower.starts_with(&needle) {
                2
            } else if alias_lower.contains(&needle) || label_lower.contains(&needle) {
                3
            } else {
                return None;
            };
            Some((rank, idx, candidate.clone()))
        })
        .collect();

    scored.sort_by_key(|(rank, idx, _)| (*rank, *idx));
    scored.into_iter().map(|(_, _, c)| c).collect()
}

/// Replace `trigger.start..trigger.end` in `text` with `@{alias} ` and return `(new_text, new_cursor)`.
pub fn insert_mention(text: &str, trigger: &CommsMentionTrigger, alias: &str) -> (String, usize) {
    let start = floor_char_boundary(text, trigger.start);
    let end = floor_char_boundary(text, trigger.end).max(start);
    let insertion = format!("@{alias} ");
    let mut out = String::with_capacity(text.len() + insertion.len());
    out.push_str(&text[..start]);
    out.push_str(&insertion);
    out.push_str(&text[end..]);
    (out, start + insertion.len())
}

fn is_alias_boundary(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ':' | ',' | ';' | '!' | '?' | '.' | ')' | ']')
}

fn skip_mention_separator(mut rest: &str) -> &str {
    rest = rest.trim_start_matches(|c: char| matches!(c, ':' | ',' | ';'));
    rest.trim_start()
}

/// Validate a comms composer draft before sending to `POST /api/v1/comms/send`.
///
/// Explicit `@target` / `@all` mentions are parsed and validated deterministically (and allow
/// attachment-only sends). Untagged drafts with non-empty text are also allowed so the server's
/// light-model auto-router can pick a target or return `ambiguous: true`.
pub fn validate_comms_draft(
    draft: &str,
    pool: &[CommsMentionCandidate],
    has_attachments: bool,
) -> Result<(Vec<String>, String), &'static str> {
    let mut aliases: Vec<&str> = pool.iter().map(|c| c.alias.as_str()).collect();
    if pool.iter().any(|c| c.space_id.as_deref() == Some(TI_ROOT_SPACE_ID))
        && !aliases.iter().any(|a| a.eq_ignore_ascii_case("ti"))
    {
        aliases.push("Ti");
    }
    // Match longest alias first so "@My Space" beats "@My".
    aliases.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()));

    let mut matched: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut idx = 0usize;
    let mut leading_body_start = 0usize;
    let mut still_leading = true;
    let bytes_len = draft.len();

    while idx < bytes_len {
        let Some(ch) = draft[idx..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            idx += ch.len_utf8();
            if still_leading {
                leading_body_start = idx;
            }
            continue;
        }
        if ch == '@' {
            let preceded_by_boundary = idx == 0
                || draft[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            if preceded_by_boundary {
                let after_at = &draft[idx + 1..];
                let mut found: Option<(&str, usize)> = None;
                for &alias in &aliases {
                    let alias_chars = alias.chars().count();
                    if alias_chars == 0 {
                        continue;
                    }
                    let prefix: String = after_at.chars().take(alias_chars).collect();
                    if prefix.chars().count() == alias_chars && prefix.eq_ignore_ascii_case(alias) {
                        let byte_len: usize = after_at
                            .chars()
                            .take(alias_chars)
                            .map(char::len_utf8)
                            .sum();
                        let tail = &after_at[byte_len..];
                        if tail.is_empty() || tail.chars().next().is_some_and(is_alias_boundary) {
                            found = Some((alias, byte_len));
                            break;
                        }
                    }
                }
                if let Some((alias, alias_byte_len)) = found {
                    if seen.insert(alias.to_ascii_lowercase()) {
                        matched.push(alias.to_string());
                    }
                    idx += 1 + alias_byte_len;
                    if still_leading {
                        let tail_trimmed_len =
                            draft[idx..].len() - skip_mention_separator(&draft[idx..]).len();
                        idx += tail_trimmed_len;
                        leading_body_start = idx;
                    }
                    continue;
                }
            }
        }
        still_leading = false;
        idx += ch.len_utf8();
    }

    if matched.is_empty() {
        let body = draft.trim().to_string();
        if body.is_empty() {
            return Err("Enter a message, or mention @agent / @all");
        }
        return Ok((Vec::new(), body));
    }
    let body = draft[leading_body_start..].trim().to_string();
    if body.is_empty() && !has_attachments {
        return Err("Enter a message with @agent or @all");
    }
    Ok((matched, body))
}

/// Human-readable lowercase pill label for an inter-space message kind.
#[allow(dead_code)]
pub fn comms_kind_label(kind: &InterSpaceMessageKind) -> &'static str {
    match kind {
        InterSpaceMessageKind::Request => "request",
        InterSpaceMessageKind::Reply => "reply",
        InterSpaceMessageKind::Info => "info",
        InterSpaceMessageKind::Delegation => "delegation",
        InterSpaceMessageKind::Escalation => "escalation",
        InterSpaceMessageKind::Report => "report",
    }
}

/// Returns `true` when a message kind pill should be shown on everyday Comms bubbles.
///
/// Routine kinds (`info`, `reply`, `request`, `report`, `direct`, `chat`) stay hidden so
/// bubble headers remain calm; elevated kinds (`warning`, `urgent`, `escalation`, `delegation`)
/// stay visible.
pub fn is_elevated_comms_kind(kind: &str) -> bool {
    matches!(
        kind.trim().to_ascii_lowercase().as_str(),
        "warning" | "urgent" | "escalation" | "delegation"
    )
}

/// Violet (RGB hex) for urgent / high-priority items; red is reserved for errors (#HorsieDev/260).
pub fn urgent_violet(is_light: bool) -> u32 {
    if is_light { 0x7c3aed } else { 0x8b5cf6 }
}

/// Accent color (RGB hex) for a feed item kind pill string.
pub fn comms_kind_color_str(kind: &str, is_light: bool) -> u32 {
    match kind.trim().to_ascii_lowercase().as_str() {
        "urgent" => urgent_violet(is_light),
        "warning" => 0xd29922,
        "request" => 0x58a6ff,
        "reply" => 0x3fb950,
        "info" => 0x8b949e,
        // Pink, so delegation pills don't read as the violet urgent ones.
        "delegation" => 0xdb61a2,
        "escalation" => 0xd29922,
        "report" => 0x39c5cf,
        "direct" | "chat" => 0x58a6ff,
        _ => 0x8b949e,
    }
}

/// Short display label for a thread ID badge.
pub fn short_thread_id(thread_id: &str) -> String {
    let trimmed = thread_id.trim();
    if trimmed.chars().count() <= 8 {
        trimmed.to_string()
    } else {
        trimmed.chars().take(8).collect()
    }
}

/// Format an RFC 3339 timestamp for the Comms Feed as a compact relative time when recent,
/// or a local date/time string otherwise.
pub fn format_comms_timestamp(created_at: &str) -> String {
    let Ok(parsed) = DateTime::parse_from_rfc3339(created_at.trim()) else {
        return created_at.to_string();
    };
    let now = Utc::now();
    let elapsed_secs = now
        .signed_duration_since(parsed.with_timezone(&Utc))
        .num_seconds();
    if elapsed_secs < 0 {
        return parsed.with_timezone(&Local).format("%b %d, %H:%M").to_string();
    }
    if elapsed_secs < 60 {
        "just now".to_string()
    } else if elapsed_secs < 3600 {
        format!("{}m ago", elapsed_secs / 60)
    } else if elapsed_secs < 86_400 {
        format!("{}h ago", elapsed_secs / 3600)
    } else if elapsed_secs < 7 * 86_400 {
        format!("{}d ago", elapsed_secs / 86_400)
    } else {
        parsed.with_timezone(&Local).format("%b %d, %H:%M").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(
        id: &str,
        thread_id: Option<&str>,
        sender_space_id: Option<&str>,
        recipient_space_id: Option<&str>,
        body: &str,
    ) -> CommsFeedItem {
        CommsFeedItem {
            id: id.to_string(),
            source_kind: "inter_space".to_string(),
            created_at: Utc::now().to_rfc3339(),
            sender_type: "space_bot".to_string(),
            sender_name: "HorsieDev Maintainer".to_string(),
            sender_icon: Some("🧭".to_string()),
            sender_space_id: sender_space_id.map(str::to_string),
            sender_space_name: Some("HorsieDev".to_string()),
            recipient_alias: "@Infra".to_string(),
            recipient_space_id: recipient_space_id.map(str::to_string),
            recipient_space_name: Some("Infra".to_string()),
            recipient_session_id: None,
            recipient_session_title: None,
            subject: Some("Subject".to_string()),
            body: body.to_string(),
            kind: Some("request".to_string()),
            thread_id: thread_id.map(str::to_string),
            hop_count: Some(1),
            attachments: None,
            sender_avatar_url: None,
            routed_by: None,
        }
    }

    #[test]
    fn replace_items_reverses_to_chronological_and_dedups() {
        let mut state = CommsFeedState {
            loading: true,
            error: Some("stale".to_string()),
            ..Default::default()
        };
        let oldest = sample_item("m1", Some("t1"), Some("a"), Some("b"), "first");
        let middle = sample_item("m2", Some("t1"), Some("b"), Some("a"), "second");
        let newest = sample_item("m3", Some("t1"), Some("a"), Some("b"), "third");

        // Server returns newest-first (DESC).
        state.replace_items(vec![newest.clone(), middle, newest, oldest]);

        assert!(!state.loading);
        assert!(state.error.is_none());
        assert!(state.pending_scroll_to_bottom);
        let ids: Vec<&str> = state.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["m1", "m2", "m3"]);
    }

    #[test]
    fn live_item_appends_dedups_and_respects_filters() {
        let mut state = CommsFeedState {
            space_filter: Some("alpha".to_string()),
            thread_filter: Some("t1".to_string()),
            ..Default::default()
        };
        let m1 = sample_item("m1", Some("t1"), Some("alpha"), Some("beta"), "hello");
        let wrong_thread = sample_item("m2", Some("t2"), Some("alpha"), Some("beta"), "other");
        let wrong_space = sample_item("m3", Some("t1"), Some("beta"), Some("gamma"), "nope");
        let m4 = sample_item("m4", Some("t1"), Some("beta"), Some("alpha"), "reply");

        assert!(state.apply_live_item(m1.clone()));
        assert!(!state.apply_live_item(m1));
        assert!(!state.apply_live_item(wrong_thread));
        assert!(!state.apply_live_item(wrong_space));
        assert!(state.apply_live_item(m4));

        let ids: Vec<&str> = state
            .visible_items()
            .into_iter()
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(ids, vec!["m1", "m4"]);
    }

    #[test]
    fn clear_space_filter_if_missing_clears_deleted_space() {
        let mut state = CommsFeedState {
            space_filter: Some("deleted-space".to_string()),
            ..Default::default()
        };
        let valid = vec!["alpha".to_string(), "beta".to_string()];
        assert!(state.clear_space_filter_if_missing(&valid));
        assert!(state.space_filter.is_none());

        state.space_filter = Some("alpha".to_string());
        assert!(!state.clear_space_filter_if_missing(&valid));
        assert_eq!(state.space_filter.as_deref(), Some("alpha"));
    }

    #[test]
    fn utf8_safe_body_clamping_and_toggle() {
        let short = "Hello world";
        assert!(!body_needs_clamp(short));
        assert_eq!(clamp_body_preview(short), short);

        let six_lines = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6";
        assert!(body_needs_clamp(six_lines));
        let preview_lines = clamp_body_preview(six_lines);
        assert!(preview_lines.ends_with('…'));
        assert_eq!(preview_lines.lines().count(), 5);

        // Multi-byte UTF-8 emojis & CJK characters right across the 320-char boundary.
        let utf8_long = "你好🚀".repeat(120);
        assert!(body_needs_clamp(&utf8_long));
        let preview_utf8 = clamp_body_preview(&utf8_long);
        assert!(preview_utf8.ends_with('…'));
        assert_eq!(preview_utf8.chars().count(), COMMS_BODY_PREVIEW_MAX_CHARS + 1);

        let mut state = CommsFeedState::default();
        assert!(!state.is_expanded("m1"));
        state.toggle_expanded("m1");
        assert!(state.is_expanded("m1"));
        state.toggle_expanded("m1");
        assert!(!state.is_expanded("m1"));
    }

    #[test]
    fn mention_trigger_detection_and_chaining() {
        let t1 = detect_mention_trigger("@", 1).unwrap();
        assert_eq!((t1.start, t1.end, t1.query.as_str()), (0, 1, ""));

        let t2 = detect_mention_trigger("@in", 3).unwrap();
        assert_eq!((t2.start, t2.end, t2.query.as_str()), (0, 3, "in"));

        // Chained mention after whitespace.
        let chained = "@Infra @ma";
        let t3 = detect_mention_trigger(chained, chained.len()).unwrap();
        assert_eq!((t3.start, t3.end, t3.query.as_str()), (7, 10, "ma"));

        // Mention after regular input text.
        let mid_text = "check status @Inf";
        let t_mid = detect_mention_trigger(mid_text, mid_text.len()).unwrap();
        assert_eq!((t_mid.start, t_mid.end, t_mid.query.as_str()), (13, 17, "Inf"));

        // Email address should NOT trigger autocomplete.
        assert!(detect_mention_trigger("user@example.com", 16).is_none());

        // Space after token closes trigger.
        assert!(detect_mention_trigger("@Infra hello", 12).is_none());

        // UTF-8 safe cursor handling before trigger.
        let emoji_prefix = "🚀 @ti";
        let t4 = detect_mention_trigger(emoji_prefix, emoji_prefix.len()).unwrap();
        assert_eq!(t4.query, "ti");
        assert_eq!(&emoji_prefix[t4.start..t4.end], "@ti");
    }

    #[test]
    fn mention_candidates_filter_and_insert() {
        let spaces = vec![
            (TI_ROOT_SPACE_ID.to_string(), "Horsie".to_string(), "🤖".to_string()),
            ("sp-infra".to_string(), "Infra".to_string(), "🏗️".to_string()),
            (
                "sp-mkt".to_string(),
                "Marketing".to_string(),
                "📣".to_string(),
            ),
        ];
        let pool = build_mention_candidates(&spaces);
        let aliases: Vec<&str> = pool.iter().map(|c| c.alias.as_str()).collect();
        assert_eq!(aliases, vec!["all", "Horsie", "Infra", "Marketing"]);

        assert_eq!(filter_mention_candidates(&pool, "").len(), 4);
        assert_eq!(filter_mention_candidates(&pool, "al")[0].alias, "all");
        assert_eq!(filter_mention_candidates(&pool, "inf")[0].alias, "Infra");
        assert!(filter_mention_candidates(&pool, "zzz").is_empty());

        let text = "@Infra @ma status";
        let trigger = detect_mention_trigger(text, 10).unwrap();
        let (updated, cursor) = insert_mention(text, &trigger, "Marketing");
        assert_eq!(updated, "@Infra @Marketing  status");
        assert_eq!(cursor, "@Infra @Marketing ".len());
    }

    #[test]
    fn validate_comms_draft_supports_all_ti_and_multi_mention() {
        let pool = build_mention_candidates(&[
            ("sp-infra".to_string(), "Infra".to_string(), "🏗️".to_string()),
            (
                "sp-mkt".to_string(),
                "Marketing".to_string(),
                "📣".to_string(),
            ),
            (
                "sp-my".to_string(),
                "My Space".to_string(),
                "🧩".to_string(),
            ),
        ]);

        // Empty / whitespace-only drafts are rejected.
        assert!(validate_comms_draft("", &pool, false).is_err());
        assert!(validate_comms_draft("   ", &pool, false).is_err());
        assert!(validate_comms_draft("@Infra   ", &pool, false).is_err());

        // Untagged non-empty drafts are allowed for server-side auto-routing.
        let (targets, body) = validate_comms_draft("hello world", &pool, false).unwrap();
        assert!(targets.is_empty());
        assert_eq!(body, "hello world");

        let (targets, body) = validate_comms_draft("@unknown hi", &pool, false).unwrap();
        assert!(targets.is_empty());
        assert_eq!(body, "@unknown hi");

        let (targets, body) = validate_comms_draft("see this screenshot", &pool, true).unwrap();
        assert!(targets.is_empty());
        assert_eq!(body, "see this screenshot");

        // Attachment-only messages still require a valid @target or text.
        assert!(validate_comms_draft("", &pool, true).is_err());
        assert!(validate_comms_draft("   ", &pool, true).is_err());
        assert!(validate_comms_draft("@unknown", &pool, true).is_ok());

        let (targets, body) = validate_comms_draft("@Infra", &pool, true).unwrap();
        assert_eq!(targets, vec!["Infra"]);
        assert!(body.is_empty());

        let (targets, body) = validate_comms_draft("@all   ", &pool, true).unwrap();
        assert_eq!(targets, vec!["all"]);
        assert!(body.is_empty());

        let (targets, body) = validate_comms_draft("@all check status", &pool, false).unwrap();
        assert_eq!(targets, vec!["all"]);
        assert_eq!(body, "check status");

        let (targets, body) =
            validate_comms_draft("@Infra @Marketing: please sync", &pool, false).unwrap();
        assert_eq!(targets, vec!["Infra", "Marketing"]);
        assert_eq!(body, "please sync");

        let (targets, body) = validate_comms_draft("@My Space @Horsie deploy?", &pool, false).unwrap();
        assert_eq!(targets, vec!["My Space", "Horsie"]);
        assert_eq!(body, "deploy?");

        // Legacy @Ti alias is also accepted in draft validation.
        let (targets, body) = validate_comms_draft("@My Space @Ti deploy?", &pool, false).unwrap();
        assert_eq!(targets, vec!["My Space", "Ti"]);
        assert_eq!(body, "deploy?");

        // Mentions after leading text should also be accepted.
        let (targets, body) = validate_comms_draft("check status @Infra", &pool, false).unwrap();
        assert_eq!(targets, vec!["Infra"]);
        assert_eq!(body, "check status @Infra");

        let (targets, body) =
            validate_comms_draft("hey @Infra and @Marketing please sync", &pool, false).unwrap();
        assert_eq!(targets, vec!["Infra", "Marketing"]);
        assert_eq!(body, "hey @Infra and @Marketing please sync");

        // Email-like token must not be parsed as a mention (passes as untagged auto-route text).
        let (targets, body) =
            validate_comms_draft("contact user@Infra.com", &pool, false).unwrap();
        assert!(targets.is_empty());
        assert_eq!(body, "contact user@Infra.com");
    }

    #[test]
    fn pending_comms_attachment_add_remove_clear_and_restore() {
        let mut state = CommsFeedState::default();
        assert!(!state.has_pending_attachments());

        let img = PendingCommsAttachment {
            id: "att-1".to_string(),
            filename: "shot.png".to_string(),
            media_type: "image/png".to_string(),
            size_bytes: 2048,
            is_image: true,
            source_path: Some(PathBuf::from("/tmp/shot.png")),
            fallback_bytes: None,
        };
        let doc = PendingCommsAttachment {
            id: "att-2".to_string(),
            filename: "notes.txt".to_string(),
            media_type: "text/plain".to_string(),
            size_bytes: 128,
            is_image: false,
            source_path: Some(PathBuf::from("/tmp/notes.txt")),
            fallback_bytes: None,
        };

        state.add_pending_attachment(img.clone());
        state.add_pending_attachment(doc.clone());
        assert!(state.has_pending_attachments());
        assert_eq!(state.pending_attachments.len(), 2);

        assert!(state.remove_pending_attachment("att-1"));
        assert!(!state.remove_pending_attachment("missing"));
        assert_eq!(state.pending_attachments.len(), 1);
        assert_eq!(state.pending_attachments[0].id, "att-2");

        let drained = state.take_pending_attachments();
        assert!(!state.has_pending_attachments());
        assert_eq!(drained.len(), 1);

        state.add_pending_attachment(img);
        state.restore_pending_attachments(drained);
        let ids: Vec<&str> = state
            .pending_attachments
            .iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(ids, vec!["att-2", "att-1"]);

        state.clear_pending_attachments();
        assert!(!state.has_pending_attachments());
    }

    #[test]
    fn comms_attachment_helpers_format_and_safety() {
        assert_eq!(format_attachment_size(0), "0 B");
        assert_eq!(format_attachment_size(512), "512 B");
        assert_eq!(format_attachment_size(1536), "1.5 KB");
        assert_eq!(format_attachment_size(2 * 1024 * 1024), "2.0 MB");

        assert_eq!(
            safe_attachment_cache_filename("abc-123", "photo.PNG"),
            "abc-123.png"
        );
        assert_eq!(
            safe_attachment_cache_filename("../evil", "file.tar.gz"),
            "evil.gz"
        );
        assert_eq!(
            safe_attachment_cache_filename("id1", "noext"),
            "id1"
        );

        let png = CommsAttachment {
            id: "1".to_string(),
            filename: "a.png".to_string(),
            mime_type: "image/png".to_string(),
            size_bytes: 100,
            url: "/api/v1/comms/attachments/1".to_string(),
            is_image: true,
        };
        assert!(is_safe_image_attachment(&png));

        let svg = CommsAttachment {
            id: "2".to_string(),
            filename: "a.svg".to_string(),
            mime_type: "image/svg+xml".to_string(),
            size_bytes: 100,
            url: "/api/v1/comms/attachments/2".to_string(),
            is_image: true,
        };
        assert!(!is_safe_image_attachment(&svg));
    }

    #[test]
    fn sender_and_recipient_display_helpers() {
        let mut item = sample_item("m1", None, Some("a"), Some("b"), "hi");
        assert_eq!(sender_display_icon(&item), "🧭");
        assert_eq!(sender_display_name(&item), "HorsieDev Maintainer");
        assert_eq!(recipient_pill_label(&item), "@Infra");

        item.sender_icon = None;
        item.sender_type = "ti".to_string();
        item.sender_name = String::new();
        item.recipient_alias = "HorsieDev".to_string();
        item.recipient_session_title = Some("Fix login".to_string());
        assert_eq!(sender_display_icon(&item), "🤖");
        assert_eq!(sender_display_name(&item), "Horsie");
        assert_eq!(recipient_pill_label(&item), "@HorsieDev · Fix login");

        item.sender_type = "horsie".to_string();
        assert_eq!(sender_display_icon(&item), "🤖");
        assert_eq!(sender_display_name(&item), "Horsie");

        item.sender_type = "user".to_string();
        assert_eq!(sender_display_icon(&item), "👤");
        assert_eq!(sender_display_name(&item), "You");
    }

    #[test]
    fn should_show_recipient_omits_you_on_agent_bubbles() {
        let mut item = sample_item("r1", None, None, Some("sp-1"), "hello");
        item.sender_type = "bot".to_string();

        item.recipient_alias = "@You".to_string();
        assert!(!should_show_recipient(&item));

        item.recipient_alias = "  you  ".to_string();
        assert!(!should_show_recipient(&item));

        item.recipient_alias = "   ".to_string();
        assert!(!should_show_recipient(&item));

        item.recipient_alias = "@Engineering".to_string();
        assert!(should_show_recipient(&item));

        item.sender_type = "user".to_string();
        item.recipient_alias = "@Engineering".to_string();
        assert!(!should_show_recipient(&item));

        item.routed_by = Some("auto".to_string());
        assert!(should_show_recipient(&item));

        item.recipient_alias = "  ".to_string();
        assert!(!should_show_recipient(&item));
    }

    #[test]
    fn is_system_notice_item_matches_system_and_compaction() {
        let mut item = sample_item("s1", None, None, Some("sp-1"), "Compacted 1,170 earlier messages");
        assert!(!is_system_notice_item(&item));

        item.sender_type = "user".to_string();
        item.source_kind = "user_chat".to_string();
        assert!(!is_system_notice_item(&item));

        item.sender_type = "bot".to_string();
        item.source_kind = "bot_reply".to_string();
        assert!(!is_system_notice_item(&item));

        item.sender_type = "system".to_string();
        item.source_kind = "inter_space".to_string();
        assert!(is_system_notice_item(&item));

        item.sender_type = "SYSTEM".to_string();
        assert!(is_system_notice_item(&item));

        item.sender_type = "space_bot".to_string();
        item.source_kind = "compaction".to_string();
        assert!(is_system_notice_item(&item));

        item.source_kind = "Compaction".to_string();
        assert!(is_system_notice_item(&item));
    }

    #[test]
    fn ambiguity_state_builds_chips_prepends_and_clears() {
        let mut state = CommsFeedState::default();
        assert!(state.ambiguity.is_none());

        state.set_ambiguity(
            Some("Could apply to Infra or HorsieDev".to_string()),
            vec![
                "@Infra".to_string(),
                "infra".to_string(),
                "HorsieDev".to_string(),
                "Horsie".to_string(),
            ],
        );
        let amb = state.ambiguity.as_ref().expect("ambiguity set");
        assert_eq!(amb.reason, "Could apply to Infra or HorsieDev");
        assert_eq!(
            amb.suggested_targets,
            vec!["Infra", "HorsieDev", "Horsie", "all"]
        );

        state.clear_ambiguity();
        assert!(state.ambiguity.is_none());

        // Fallback reason and default chips when router returns none.
        state.set_ambiguity(Some("   ".to_string()), Vec::new());
        let amb = state.ambiguity.as_ref().expect("ambiguity set");
        assert_eq!(
            amb.reason,
            "Not sure who should handle this — pick a target."
        );
        assert_eq!(amb.suggested_targets, vec!["Horsie", "all"]);

        assert_eq!(
            prepend_comms_target("check deploy status", "Infra"),
            "@Infra check deploy status"
        );
        assert_eq!(
            prepend_comms_target("   check deploy status", "@HorsieDev"),
            "@HorsieDev check deploy status"
        );
        assert_eq!(prepend_comms_target("   ", "all"), "@all ");
    }

    #[test]
    fn is_auto_routed_item_matches_auto_only() {
        let mut item = sample_item("a1", None, None, Some("sp-infra"), "deploy check");
        assert!(!is_auto_routed_item(&item));

        item.routed_by = Some("manual".to_string());
        assert!(!is_auto_routed_item(&item));

        item.routed_by = Some("auto".to_string());
        assert!(is_auto_routed_item(&item));

        item.routed_by = Some(" AUTO ".to_string());
        assert!(is_auto_routed_item(&item));
    }

    #[test]
    fn is_elevated_comms_kind_hides_routine_kinds() {
        assert!(!is_elevated_comms_kind("info"));
        assert!(!is_elevated_comms_kind("reply"));
        assert!(!is_elevated_comms_kind("request"));
        assert!(!is_elevated_comms_kind("report"));
        assert!(!is_elevated_comms_kind("direct"));
        assert!(!is_elevated_comms_kind("chat"));

        assert!(is_elevated_comms_kind("warning"));
        assert!(is_elevated_comms_kind("urgent"));
        assert!(is_elevated_comms_kind("escalation"));
        assert!(is_elevated_comms_kind("delegation"));
        assert!(is_elevated_comms_kind(" URGENT "));
        assert_eq!(comms_kind_color_str("urgent", false), 0x8b5cf6);
        assert_eq!(comms_kind_color_str("urgent", true), 0x7c3aed);
        assert_ne!(comms_kind_color_str("delegation", false), comms_kind_color_str("urgent", false));
        assert_eq!(comms_kind_color_str("warning", false), 0xd29922);
    }
}
