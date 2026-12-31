//! Pure state, detection, draft/default helpers, and view-model builders for
//! Horsie **Pages** (Phase 2 Desktop UI).

use crate::timeline::ActivityEntry;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use horsie_api::pages::{
    ChoiceBlock, ChoiceKind, Page, PageBlock, PageBlockResponse, PageResponseEntry, PageSection,
    PageStatus, PageSummary,
};
use horsie_core::Message;

pub const TI_PAGE_URI_PREFIX: &str = "horsie://page/";
pub const LEGACY_TI_PAGE_URI_PREFIX: &str = "ti://page/";
const PAGE_ASSET_URL_PREFIX: &str = "/api/v1/pages/";
const PAGE_ASSET_URL_INFIX: &str = "/assets/";
const KNOWN_PAGE_ASSET_EXTENSIONS: &[&str] = &["png", "jpg", "webp"];
const MAX_CACHE_SEGMENT_LEN: usize = 96;

/// Parsed representation of a server page image asset URL:
/// `/api/v1/pages/{page_id}/assets/{asset_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ParsedPageAssetUrl {
    pub page_id: String,
    pub asset_id: String,
}

fn is_safe_path_segment(seg: &str) -> bool {
    if seg.is_empty() || seg == "." || seg == ".." || seg.contains("..") {
        return false;
    }
    seg.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// Parses a relative page asset URL (`/api/v1/pages/{page_id}/assets/{asset_id}`)
/// into `(page_id, asset_id)`. Rejects external URLs, queries/fragments,
/// malformed paths, and path traversal attempts.
pub fn parse_page_asset_url(raw: &str) -> Option<ParsedPageAssetUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('?') || trimmed.contains('#') {
        return None;
    }
    let rest = trimmed.strip_prefix(PAGE_ASSET_URL_PREFIX)?;
    let (page_id, asset_id) = rest.split_once(PAGE_ASSET_URL_INFIX)?;
    if !is_safe_path_segment(page_id) || !is_safe_path_segment(asset_id) {
        return None;
    }
    Some(ParsedPageAssetUrl {
        page_id: page_id.to_string(),
        asset_id: asset_id.to_string(),
    })
}

/// Maps a safe raster image MIME type to a canonical file extension.
pub fn page_asset_extension_for_mime(mime: &str) -> Option<&'static str> {
    let base = mime.split(';').next().unwrap_or("").trim();
    if base.eq_ignore_ascii_case("image/png") {
        Some("png")
    } else if base.eq_ignore_ascii_case("image/jpeg") || base.eq_ignore_ascii_case("image/jpg") {
        Some("jpg")
    } else if base.eq_ignore_ascii_case("image/webp") {
        Some("webp")
    } else {
        None
    }
}

fn sanitize_cache_segment(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_CACHE_SEGMENT_LEN));
    let mut prev_underscore = false;
    for ch in raw.chars() {
        if out.len() >= MAX_CACHE_SEGMENT_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_page_asset_ext(ext: &str) -> &'static str {
    let normalized = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    match normalized.as_str() {
        "png" => "png",
        "jpg" | "jpeg" => "jpg",
        "webp" => "webp",
        _ => "png",
    }
}

/// Produces a sanitized disk cache filename keyed by `<page_id>-<asset_id>.<ext>`.
pub fn safe_page_asset_cache_filename(page_id: &str, asset_id: &str, ext: &str) -> String {
    let safe_page = sanitize_cache_segment(page_id, "page");
    let safe_asset = sanitize_cache_segment(asset_id, "asset");
    let safe_ext = sanitize_page_asset_ext(ext);
    format!("{safe_page}-{safe_asset}.{safe_ext}")
}

/// Canonical in-memory cache and in-flight dedup key for `(page_id, asset_id)`.
pub fn page_asset_cache_key(page_id: &str, asset_id: &str) -> String {
    format!("{page_id}::{asset_id}")
}

/// Collects unique parsed page asset references from all `Image` blocks in `page`.
pub fn collect_page_asset_urls(page: &Page) -> Vec<ParsedPageAssetUrl> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for section in &page.sections {
        for block in &section.blocks {
            if let PageBlock::Image(img) = block
                && let Some(parsed) = parse_page_asset_url(&img.asset_url)
                && seen.insert(parsed.clone())
            {
                out.push(parsed);
            }
        }
    }
    out
}

/// Tracks cached local page image files, in-flight downloads, and failed lookups.
#[derive(Debug, Default)]
pub struct PageAssetCache {
    /// Maps `page_asset_cache_key(page_id, asset_id)` -> local disk file path.
    pub paths: HashMap<String, PathBuf>,
    /// In-flight download dedup set keyed by `page_asset_cache_key(page_id, asset_id)`.
    pub fetching: HashSet<String>,
    /// Cache keys that failed to download; cleared on explicit page re-open/update.
    pub failed: HashSet<String>,
}

impl PageAssetCache {
    pub fn resolve_path(&self, page_id: &str, asset_id: &str) -> Option<PathBuf> {
        let key = page_asset_cache_key(page_id, asset_id);
        self.paths.get(&key).cloned()
    }

    pub fn is_failed(&self, page_id: &str, asset_id: &str) -> bool {
        let key = page_asset_cache_key(page_id, asset_id);
        self.failed.contains(&key)
    }

    #[cfg(test)]
    pub fn is_fetching(&self, page_id: &str, asset_id: &str) -> bool {
        let key = page_asset_cache_key(page_id, asset_id);
        self.fetching.contains(&key)
    }

    /// Checks whether a cached file for `(page_id, asset_id)` already exists on disk
    /// under `cache_dir` with any supported raster extension.
    pub fn find_existing_on_disk(
        cache_dir: &Path,
        page_id: &str,
        asset_id: &str,
    ) -> Option<PathBuf> {
        for ext in KNOWN_PAGE_ASSET_EXTENSIONS {
            let candidate = cache_dir.join(safe_page_asset_cache_filename(page_id, asset_id, ext));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    /// Clears failed lookup markers for `page_id` so reopening or updating retries them.
    pub fn clear_failed_for_page(&mut self, page_id: &str) {
        let prefix = format!("{page_id}::");
        self.failed.retain(|k| !k.starts_with(&prefix));
    }

    /// Removes all cached, failed, and in-flight entries for `page_id`.
    pub fn invalidate_page(&mut self, page_id: &str) {
        let prefix = format!("{page_id}::");
        self.paths.retain(|k, _| !k.starts_with(&prefix));
        self.failed.retain(|k| !k.starts_with(&prefix));
        self.fetching.retain(|k| !k.starts_with(&prefix));
    }
}

/// Returns true when `name` refers to the `horsie_page` (or legacy `ti_page`) MCP/built-in tool.
pub fn is_ti_page_tool_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed == "horsie_page"
        || trimmed == "mcp__horsie__horsie_page"
        || trimmed == "mcp_horsie_horsie_page"
        || trimmed.ends_with("__horsie_page")
        || trimmed == "ti_page"
        || trimmed == "mcp__ti__ti_page"
        || trimmed == "mcp_ti_ti_page"
        || trimmed.ends_with("__ti_page")
}

/// Parses a `horsie://page/<id>` (or legacy `ti://page/<id>`) URI into its page ID.
pub fn parse_ti_page_uri(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix(TI_PAGE_URI_PREFIX)
        .or_else(|| trimmed.strip_prefix(LEGACY_TI_PAGE_URI_PREFIX))?;
    let id = rest
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_matches('/');
    if id.is_empty() || id.contains('/') {
        return None;
    }
    Some(id.to_string())
}

/// Extracts unique `horsie://page/<id>` and legacy `ti://page/<id>` page IDs mentioned in text,
/// preserving first-seen order.
pub fn extract_ti_page_ids_from_text(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut search = text;

    while let Some((idx, prefix_len)) = [TI_PAGE_URI_PREFIX, LEGACY_TI_PAGE_URI_PREFIX]
        .into_iter()
        .filter_map(|p| search.find(p).map(|i| (i, p.len())))
        .min_by_key(|(i, _)| *i)
    {
        let after = &search[idx + prefix_len..];
        let end = after
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        ')' | ']' | '>' | '"' | '\'' | '`' | ',' | ';' | '?' | '#'
                    )
            })
            .unwrap_or(after.len());
        let raw_id = after[..end].trim_end_matches('.');
        if !raw_id.is_empty() && !raw_id.contains('/') && seen.insert(raw_id.to_string()) {
            ids.push(raw_id.to_string());
        }
        search = &after[end..];
    }

    ids
}

/// Minimal inline Page Card snapshot extracted from a `ti_page` tool call/result
/// or a `ti://page/<id>` link before/alongside the live server cache.
#[derive(Debug, Clone, PartialEq)]
pub struct PageCardRef {
    pub page_id: String,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub version: Option<i64>,
    pub section_count: Option<u64>,
    pub choice_count: Option<u64>,
    pub answered_count: Option<u64>,
    pub status: Option<PageStatus>,
}

impl PageCardRef {
    pub fn from_page_id(page_id: String) -> Self {
        Self {
            page_id,
            title: None,
            summary: None,
            version: None,
            section_count: None,
            choice_count: None,
            answered_count: None,
            status: None,
        }
    }
}

fn parse_page_status_str(raw: &str) -> Option<PageStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "open" => Some(PageStatus::Open),
        "submitted" => Some(PageStatus::Submitted),
        "archived" => Some(PageStatus::Archived),
        _ => None,
    }
}

/// Extracts a `PageCardRef` from a `ti_page` (`publish` or `update`) tool call/result.
pub fn extract_page_card_from_tool_call(
    name: &str,
    arguments: &str,
    output: Option<&str>,
    is_error: bool,
) -> Option<PageCardRef> {
    if is_error || !is_ti_page_tool_name(name) {
        return None;
    }

    let args: Value = serde_json::from_str(arguments).ok()?;
    let action = args.get("action").and_then(Value::as_str)?;
    if !action.eq_ignore_ascii_case("publish") && !action.eq_ignore_ascii_case("update") {
        return None;
    }

    if let Some(out) = output {
        if let Ok(val) = serde_json::from_str::<Value>(out.trim()) {
            let page_id = val
                .get("page_id")
                .or_else(|| val.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(page_id) = page_id {
                return Some(PageCardRef {
                    page_id: page_id.to_string(),
                    title: val
                        .get("title")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    summary: val
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    version: val.get("version").and_then(Value::as_i64),
                    section_count: val.get("section_count").and_then(Value::as_u64),
                    choice_count: val.get("choice_count").and_then(Value::as_u64),
                    answered_count: val.get("answered_count").and_then(Value::as_u64),
                    status: val
                        .get("status")
                        .and_then(Value::as_str)
                        .and_then(parse_page_status_str),
                });
            }
        }
        // Fallback: parse `ti://page/<id>` out of textual tool output if JSON was wrapped.
        if let Some(page_id) = extract_ti_page_ids_from_text(out).into_iter().next() {
            return Some(PageCardRef {
                page_id,
                title: args
                    .get("title")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                summary: args
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                version: None,
                section_count: args
                    .get("sections")
                    .and_then(Value::as_array)
                    .map(|a| a.len() as u64),
                choice_count: None,
                answered_count: None,
                status: Some(PageStatus::Open),
            });
        }
    }

    // For `update` calls still in progress, fall back to `page_id` from arguments.
    if action.eq_ignore_ascii_case("update") {
        let page_id = args
            .get("page_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        return Some(PageCardRef {
            page_id: page_id.to_string(),
            title: args
                .get("title")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            summary: args
                .get("summary")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            version: None,
            section_count: args
                .get("sections")
                .and_then(Value::as_array)
                .map(|a| a.len() as u64),
            choice_count: None,
            answered_count: None,
            status: None,
        });
    }

    None
}

/// Extracts unique `PageCardRef`s from all `ti_page` tool calls inside an activity group.
pub fn extract_page_card_refs_from_activity(entries: &[ActivityEntry]) -> Vec<PageCardRef> {
    let mut refs: Vec<PageCardRef> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();

    for entry in entries {
        let ActivityEntry::ToolCall(tc) = entry else {
            continue;
        };
        if let Some(card) = extract_page_card_from_tool_call(
            &tc.name,
            &tc.arguments,
            tc.output.as_deref(),
            tc.is_error,
        ) {
            if let Some(&idx) = index_by_id.get(&card.page_id) {
                // Keep the latest snapshot (e.g. publish followed by update).
                refs[idx] = card;
            } else {
                index_by_id.insert(card.page_id.clone(), refs.len());
                refs.push(card);
            }
        }
    }

    refs
}

/// Merged display model for an inline Page Card in the chat/bot timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct PageCardViewModel {
    pub page_id: String,
    pub title: String,
    pub summary: String,
    pub version: i64,
    pub section_count: u64,
    pub choice_count: u64,
    pub answered_count: u64,
    pub status: PageStatus,
}

impl PageCardViewModel {
    /// Returns a progress pill label only when the page has `choice` blocks.
    pub fn progress_label(&self) -> Option<String> {
        if self.choice_count == 0 {
            return None;
        }
        if self.status == PageStatus::Submitted {
            Some("Submitted".to_string())
        } else {
            Some(format!("{}/{} answered", self.answered_count, self.choice_count))
        }
    }
}

/// Merges live server `PageSummary` over an inline tool-call snapshot.
pub fn build_page_card_view_model(
    ref_info: &PageCardRef,
    cached: Option<&PageSummary>,
) -> PageCardViewModel {
    if let Some(s) = cached {
        return PageCardViewModel {
            page_id: s.id.clone(),
            title: s.title.clone(),
            summary: s.summary.clone(),
            version: s.version,
            section_count: s.section_count,
            choice_count: s.choice_count,
            answered_count: s.answered_count,
            status: s.status.clone(),
        };
    }

    PageCardViewModel {
        page_id: ref_info.page_id.clone(),
        title: ref_info
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Structured Page".to_string()),
        summary: ref_info.summary.clone().unwrap_or_default(),
        version: ref_info.version.unwrap_or(1),
        section_count: ref_info.section_count.unwrap_or(0),
        choice_count: ref_info.choice_count.unwrap_or(0),
        answered_count: ref_info.answered_count.unwrap_or(0),
        status: ref_info.status.clone().unwrap_or(PageStatus::Open),
    }
}

/// Returns true if the page contains at least one `Choice` block.
pub fn page_has_choices(page: &Page) -> bool {
    page.sections.iter().any(|sec| {
        sec.blocks
            .iter()
            .any(|b| matches!(b, PageBlock::Choice(_)))
    })
}

/// Returns true when a choice block has a substantive answer in `resp`.
pub fn is_choice_answered(block: &ChoiceBlock, resp: Option<&PageBlockResponse>) -> bool {
    let Some(r) = resp else {
        return false;
    };
    match block.kind {
        ChoiceKind::Single | ChoiceKind::Multi => r
            .selected
            .as_ref()
            .is_some_and(|sel| sel.iter().any(|s| !s.trim().is_empty())),
        ChoiceKind::Confirm => r.confirmed.is_some(),
        ChoiceKind::Text => r
            .text
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty()),
    }
}

/// Counts `(answered, total)` choice blocks across a single section.
pub fn section_choice_progress(
    section: &PageSection,
    responses: &HashMap<String, PageBlockResponse>,
) -> (usize, usize) {
    let mut answered = 0;
    let mut total = 0;
    for block in &section.blocks {
        if let PageBlock::Choice(choice) = block {
            total += 1;
            if is_choice_answered(choice, responses.get(&choice.id)) {
                answered += 1;
            }
        }
    }
    (answered, total)
}

/// Counts `(answered, total)` choice blocks across the whole page.
pub fn count_page_choices(
    page: &Page,
    responses: &HashMap<String, PageBlockResponse>,
) -> (usize, usize) {
    let mut answered = 0;
    let mut total = 0;
    for section in &page.sections {
        let (a, t) = section_choice_progress(section, responses);
        answered += a;
        total += t;
    }
    (answered, total)
}

/// Collects all `ChoiceBlock` IDs present in `page`.
pub fn collect_choice_ids(page: &Page) -> HashSet<String> {
    let mut ids = HashSet::new();
    for section in &page.sections {
        for block in &section.blocks {
            if let PageBlock::Choice(ch) = block {
                ids.insert(ch.id.clone());
            }
        }
    }
    ids
}

/// Converts a `Page`'s persisted response list into a draft map keyed by `block_id`.
pub fn draft_from_page(page: &Page) -> HashMap<String, PageBlockResponse> {
    let mut map = HashMap::with_capacity(page.responses.len());
    for entry in &page.responses {
        map.insert(entry.block_id.clone(), entry.response.clone());
    }
    map
}

/// Converts a draft response map into sorted API entries.
pub fn draft_to_api_entries(draft: &HashMap<String, PageBlockResponse>) -> Vec<PageResponseEntry> {
    let mut keys: Vec<&String> = draft.keys().collect();
    keys.sort();
    keys.into_iter()
        .map(|k| PageResponseEntry::new(k.clone(), draft[k].clone()))
        .collect()
}

/// Fills unanswered `choice` blocks that define default option(s) into `draft`.
/// Does NOT overwrite already-answered blocks and does NOT auto-submit.
/// Returns the number of blocks filled.
pub fn fill_defaults(page: &Page, draft: &mut HashMap<String, PageBlockResponse>) -> usize {
    let mut filled = 0;
    for section in &page.sections {
        for block in &section.blocks {
            let PageBlock::Choice(choice) = block else {
                continue;
            };
            if is_choice_answered(choice, draft.get(&choice.id)) {
                continue;
            }
            let defaults: Vec<String> = choice
                .options
                .iter()
                .filter(|opt| opt.default)
                .map(|opt| opt.id.clone())
                .collect();
            if defaults.is_empty() {
                continue;
            }
            match choice.kind {
                ChoiceKind::Single => {
                    let first = defaults[0].clone();
                    let entry = draft
                        .entry(choice.id.clone())
                        .or_insert_with(|| PageBlockResponse::new(None, None, None, None, None));
                    entry.selected = Some(vec![first]);
                    filled += 1;
                }
                ChoiceKind::Multi => {
                    let entry = draft
                        .entry(choice.id.clone())
                        .or_insert_with(|| PageBlockResponse::new(None, None, None, None, None));
                    entry.selected = Some(defaults);
                    filled += 1;
                }
                ChoiceKind::Confirm => {
                    let first_lower = defaults[0].to_ascii_lowercase();
                    let confirmed = !matches!(first_lower.as_str(), "no" | "false" | "deny" | "0");
                    let entry = draft
                        .entry(choice.id.clone())
                        .or_insert_with(|| PageBlockResponse::new(None, None, None, None, None));
                    entry.confirmed = Some(confirmed);
                    filled += 1;
                }
                ChoiceKind::Text => {
                    let entry = draft
                        .entry(choice.id.clone())
                        .or_insert_with(|| PageBlockResponse::new(None, None, None, None, None));
                    entry.text = Some(defaults[0].clone());
                    filled += 1;
                }
            }
        }
    }
    filled
}

/// Formats a Q&A prompt with an optional attached context chip prefix.
pub fn format_qa_context_prefix(context_chip: Option<&str>, message_text: &str) -> String {
    let body = message_text.trim();
    match context_chip.map(str::trim).filter(|s| !s.is_empty()) {
        Some(chip) => format!("[Re: {chip}]\n{body}"),
        None => body.to_string(),
    }
}

/// Filters candidate inline page IDs, dropping any already shown earlier in the same turn.
pub fn filter_unseen_page_ids_for_turn(
    candidate_ids: Vec<String>,
    seen_in_turn: &HashSet<String>,
) -> Vec<String> {
    let mut local_seen = seen_in_turn.clone();
    candidate_ids
        .into_iter()
        .filter(|id| local_seen.insert(id.clone()))
        .collect()
}

/// Client-side state for the open split-view Page Viewer.
#[derive(Debug, Clone)]
pub struct PageViewerState {
    pub page: Page,
    pub active_section_index: usize,
    pub draft_responses: HashMap<String, PageBlockResponse>,
    pub dirty: bool,
    pub pending_input_sync: bool,
    pub updated_banner_version: Option<i64>,
    pub toc_collapsed: bool,
    pub qa_panel_open: bool,
    pub qa_context_chip: Option<String>,
    pub qa_messages: Vec<Message>,
    pub qa_error: Option<String>,
    pub submitting: bool,
}

impl PageViewerState {
    pub fn new(page: Page) -> Self {
        let draft_responses = draft_from_page(&page);
        Self {
            page,
            active_section_index: 0,
            draft_responses,
            dirty: false,
            pending_input_sync: false,
            updated_banner_version: None,
            toc_collapsed: false,
            qa_panel_open: true,
            qa_context_chip: None,
            qa_messages: Vec::new(),
            qa_error: None,
            submitting: false,
        }
    }

    pub fn active_section(&self) -> Option<&PageSection> {
        self.page.sections.get(self.active_section_index)
    }

    pub fn step_section(&mut self, delta: isize) {
        if self.page.sections.is_empty() {
            self.active_section_index = 0;
            return;
        }
        let max_idx = (self.page.sections.len() - 1) as isize;
        let next = (self.active_section_index as isize + delta).clamp(0, max_idx);
        if next as usize != self.active_section_index {
            self.active_section_index = next as usize;
            self.updated_banner_version = None;
        }
    }

    pub fn is_open_for_editing(&self) -> bool {
        self.page.status == PageStatus::Open
    }

    pub fn use_defaults(&mut self) -> usize {
        let filled = fill_defaults(&self.page, &mut self.draft_responses);
        if filled > 0 {
            self.dirty = true;
        }
        filled
    }

    /// Applies a live page update received over SSE.
    /// Preserves unsaved local draft edits for surviving choice block IDs.
    pub fn apply_live_page_update(&mut self, updated: Page) {
        let prev_version = self.page.version;
        let surviving = collect_choice_ids(&updated);
        let server_draft = draft_from_page(&updated);

        if self.dirty && updated.status == PageStatus::Open {
            // Merge: keep surviving local edits, adopt new server entries for others.
            let mut merged = server_draft;
            for (k, v) in &self.draft_responses {
                if surviving.contains(k) {
                    merged.insert(k.clone(), v.clone());
                }
            }
            self.draft_responses = merged;
        } else {
            self.draft_responses = server_draft;
            self.dirty = false;
        }

        if updated.version > prev_version {
            self.updated_banner_version = Some(updated.version);
        }
        self.pending_input_sync = true;
        self.page = updated;
        if self.page.sections.is_empty() {
            self.active_section_index = 0;
        } else if self.active_section_index >= self.page.sections.len() {
            self.active_section_index = self.page.sections.len() - 1;
        }
    }

    /// Applies a server-returned page after submit/reopen/save, clearing dirty state.
    pub fn apply_server_mutation(&mut self, updated: Page) {
        self.draft_responses = draft_from_page(&updated);
        self.dirty = false;
        self.submitting = false;
        self.page = updated;
        if self.page.sections.is_empty() {
            self.active_section_index = 0;
        } else if self.active_section_index >= self.page.sections.len() {
            self.active_section_index = self.page.sections.len() - 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::GroupedToolCall;
    use horsie_api::pages::{CalloutBlock, CalloutTone, ChoiceOption, MarkdownBlock};

    fn sample_page(status: PageStatus, version: i64) -> Page {
        Page::new(
            "page-1".to_string(),
            "space-1".to_string(),
            "sess-1".to_string(),
            "Architecture Spec".to_string(),
            "Compare storage options".to_string(),
            status,
            version,
            vec![
                PageSection::new(
                    "sec-1".to_string(),
                    "Overview".to_string(),
                    vec![
                        PageBlock::Markdown(MarkdownBlock::new(
                            "md-1".to_string(),
                            "# Hello".to_string(),
                        )),
                        PageBlock::Callout(CalloutBlock::new(
                            "co-1".to_string(),
                            CalloutTone::Info,
                            Some("Note".to_string()),
                            "Read carefully".to_string(),
                        )),
                    ],
                ),
                PageSection::new(
                    "sec-2".to_string(),
                    "Decisions".to_string(),
                    vec![
                        PageBlock::Choice(ChoiceBlock::new(
                            "ch-single".to_string(),
                            "Database".to_string(),
                            None,
                            ChoiceKind::Single,
                            vec![
                                ChoiceOption::new(
                                    "sqlite".to_string(),
                                    "SQLite".to_string(),
                                    None,
                                    true,
                                ),
                                ChoiceOption::new(
                                    "pg".to_string(),
                                    "Postgres".to_string(),
                                    None,
                                    false,
                                ),
                            ],
                            true,
                            true,
                        )),
                        PageBlock::Choice(ChoiceBlock::new(
                            "ch-multi".to_string(),
                            "Features".to_string(),
                            None,
                            ChoiceKind::Multi,
                            vec![
                                ChoiceOption::new(
                                    "sse".to_string(),
                                    "SSE".to_string(),
                                    None,
                                    true,
                                ),
                                ChoiceOption::new(
                                    "ws".to_string(),
                                    "WebSocket".to_string(),
                                    None,
                                    false,
                                ),
                                ChoiceOption::new(
                                    "cli".to_string(),
                                    "CLI".to_string(),
                                    None,
                                    true,
                                ),
                            ],
                            false,
                            false,
                        )),
                        PageBlock::Choice(ChoiceBlock::new(
                            "ch-confirm".to_string(),
                            "Enable cache?".to_string(),
                            None,
                            ChoiceKind::Confirm,
                            vec![ChoiceOption::new(
                                "yes".to_string(),
                                "Yes".to_string(),
                                None,
                                true,
                            )],
                            false,
                            false,
                        )),
                    ],
                ),
            ],
            vec![],
            None,
            "2026-12-28T00:00:00Z".to_string(),
            "2026-12-28T00:00:00Z".to_string(),
        )
    }

    #[test]
    fn parse_and_extract_ti_page_uris() {
        assert_eq!(
            parse_ti_page_uri("ti://page/abc-123"),
            Some("abc-123".to_string())
        );
        assert_eq!(
            parse_ti_page_uri("ti://page/abc-123#sec-2"),
            Some("abc-123".to_string())
        );
        assert_eq!(parse_ti_page_uri("ti://page/"), None);
        assert_eq!(parse_ti_page_uri("ti://issue/Ti/42"), None);

        let text = "Published [Spec](ti://page/p1) and also ti://page/p2, plus duplicate ti://page/p1.";
        assert_eq!(
            extract_ti_page_ids_from_text(text),
            vec!["p1".to_string(), "p2".to_string()]
        );
    }

    #[test]
    fn detect_ti_page_tool_calls_and_activity_dedup() {
        assert!(is_ti_page_tool_name("ti_page"));
        assert!(is_ti_page_tool_name("mcp__ti__ti_page"));
        assert!(is_ti_page_tool_name("mcp_ti_ti_page"));
        assert!(!is_ti_page_tool_name("ti_memory"));

        let entries = vec![
            ActivityEntry::ToolCall(GroupedToolCall {
                id: "c1".to_string(),
                name: "ti_page".to_string(),
                arguments: r#"{"action":"publish","title":"Spec"}"#.to_string(),
                output: Some(
                    r#"{"page_id":"p-1","title":"Spec v1","summary":"Draft","status":"open","version":1,"section_count":2,"choice_count":3,"answered_count":0}"#.to_string(),
                ),
                is_error: false,
                running: false,
            }),
            ActivityEntry::ToolCall(GroupedToolCall {
                id: "c2".to_string(),
                name: "mcp__ti__ti_page".to_string(),
                arguments: r#"{"action":"update","page_id":"p-1","title":"Spec v2"}"#.to_string(),
                output: Some(
                    r#"{"page_id":"p-1","title":"Spec v2","summary":"Revised","status":"open","version":2,"section_count":3,"choice_count":3,"answered_count":1}"#.to_string(),
                ),
                is_error: false,
                running: false,
            }),
            ActivityEntry::ToolCall(GroupedToolCall {
                id: "c3".to_string(),
                name: "ti_page".to_string(),
                arguments: r#"{"action":"list"}"#.to_string(),
                output: Some(r#"{"pages":[]}"#.to_string()),
                is_error: false,
                running: false,
            }),
        ];

        let cards = extract_page_card_refs_from_activity(&entries);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].page_id, "p-1");
        assert_eq!(cards[0].title.as_deref(), Some("Spec v2"));
        assert_eq!(cards[0].version, Some(2));
        assert_eq!(cards[0].answered_count, Some(1));
    }

    #[test]
    fn fill_defaults_only_fills_unanswered_and_does_not_submit() {
        let page = sample_page(PageStatus::Open, 1);
        let mut state = PageViewerState::new(page);
        assert!(page_has_choices(&state.page));
        assert_eq!(count_page_choices(&state.page, &state.draft_responses), (0, 3));

        // Pre-answer ch-single with non-default "pg".
        state.draft_responses.insert(
            "ch-single".to_string(),
            PageBlockResponse::new(Some(vec!["pg".to_string()]), None, None, None, None),
        );

        let filled = state.use_defaults();
        assert_eq!(filled, 2); // ch-multi and ch-confirm filled; ch-single preserved.
        assert!(state.dirty);
        assert_eq!(state.page.status, PageStatus::Open); // Never auto-submits.
        assert_eq!(
            state.draft_responses["ch-single"].selected,
            Some(vec!["pg".to_string()])
        );
        assert_eq!(
            state.draft_responses["ch-multi"].selected,
            Some(vec!["sse".to_string(), "cli".to_string()])
        );
        assert_eq!(state.draft_responses["ch-confirm"].confirmed, Some(true));
        assert_eq!(count_page_choices(&state.page, &state.draft_responses), (3, 3));
    }

    #[test]
    fn live_update_preserves_unsaved_drafts_and_sets_version_banner() {
        let mut state = PageViewerState::new(sample_page(PageStatus::Open, 1));
        state.draft_responses.insert(
            "ch-single".to_string(),
            PageBlockResponse::new(Some(vec!["pg".to_string()]), None, None, None, None),
        );
        state.dirty = true;

        let updated = sample_page(PageStatus::Open, 2);
        state.apply_live_page_update(updated);
        assert!(state.pending_input_sync);
        assert_eq!(state.updated_banner_version, Some(2));
        assert_eq!(state.page.version, 2);
        assert_eq!(
            state.draft_responses["ch-single"].selected,
            Some(vec!["pg".to_string()])
        );
    }

    #[test]
    fn dedup_inline_page_cards_within_same_turn() {
        let entries = vec![ActivityEntry::ToolCall(GroupedToolCall {
            id: "c1".to_string(),
            name: "ti_page".to_string(),
            arguments: r#"{"action":"publish","title":"Spec"}"#.to_string(),
            output: Some(
                r#"{"page_id":"p-1","title":"Spec","summary":"","status":"open","version":1,"section_count":1,"choice_count":1,"answered_count":0}"#.to_string(),
            ),
            is_error: false,
            running: false,
        })];
        let mut seen: HashSet<String> = extract_page_card_refs_from_activity(&entries)
            .into_iter()
            .map(|c| c.page_id)
            .collect();
        let reply_ids = extract_ti_page_ids_from_text(
            "Published [Spec](ti://page/p-1) and linked [Other](ti://page/p-2).",
        );
        let filtered = filter_unseen_page_ids_for_turn(reply_ids, &seen);
        assert_eq!(filtered, vec!["p-2".to_string()]);

        // Repeating the same ID within the candidate list itself is also deduped.
        let dup_candidates = vec!["p-2".to_string(), "p-2".to_string(), "p-3".to_string()];
        assert_eq!(
            filter_unseen_page_ids_for_turn(dup_candidates, &seen),
            vec!["p-2".to_string(), "p-3".to_string()]
        );

        // Next turn clears `seen`, so referencing p-1 again shows a card.
        seen.clear();
        assert_eq!(
            filter_unseen_page_ids_for_turn(vec!["p-1".to_string()], &seen),
            vec!["p-1".to_string()]
        );
    }

    #[test]
    fn open_submitted_reopen_transitions_and_qa_prefix() {
        let mut state = PageViewerState::new(sample_page(PageStatus::Open, 1));
        assert!(state.is_open_for_editing());

        state.apply_server_mutation(sample_page(PageStatus::Submitted, 1));
        assert!(!state.is_open_for_editing());
        assert!(!state.dirty);

        state.apply_server_mutation(sample_page(PageStatus::Open, 1));
        assert!(state.is_open_for_editing());

        assert_eq!(
            format_qa_context_prefix(Some("Decisions"), "Why SQLite?"),
            "[Re: Decisions]\nWhy SQLite?"
        );
        assert_eq!(format_qa_context_prefix(None, "  hi  "), "hi");

        state.step_section(10);
        assert_eq!(state.active_section_index, 1);
        state.step_section(-10);
        assert_eq!(state.active_section_index, 0);
    }

    #[test]
    fn parse_page_asset_url_accepts_valid_relative_urls() {
        assert_eq!(
            parse_page_asset_url("/api/v1/pages/page-123/assets/asset-456"),
            Some(ParsedPageAssetUrl {
                page_id: "page-123".to_string(),
                asset_id: "asset-456".to_string(),
            })
        );
        assert_eq!(
            parse_page_asset_url("  /api/v1/pages/p_1.a/assets/a_2.b  "),
            Some(ParsedPageAssetUrl {
                page_id: "p_1.a".to_string(),
                asset_id: "a_2.b".to_string(),
            })
        );
    }

    #[test]
    fn parse_page_asset_url_rejects_traversal_external_and_malformed() {
        let invalid = [
            "",
            "   ",
            "https://evil.example/api/v1/pages/p1/assets/a1",
            "http://localhost:3000/api/v1/pages/p1/assets/a1",
            "/api/v1/pages//assets/a1",
            "/api/v1/pages/p1/assets/",
            "/api/v1/pages/./assets/a1",
            "/api/v1/pages/../assets/a1",
            "/api/v1/pages/p1/assets/..",
            "/api/v1/pages/a..b/assets/a1",
            "/api/v1/pages/p1/assets/x..y",
            "/api/v1/pages/p1/p2/assets/a1",
            "/api/v1/pages/p1/assets/a1/extra",
            "/api/v1/pages/p1%2f2/assets/a1",
            "/api/v1/pages/p1/assets/a1%2f2",
            "/api/v1/pages/p1/assets/a1\\x",
            "/api/v1/pages/p1/assets/a1?foo=bar",
            "/api/v1/pages/p1/assets/a1#frag",
            "/api/v2/pages/p1/assets/a1",
            "/api/v1/pages/p1/other/a1",
        ];
        for url in invalid {
            assert_eq!(parse_page_asset_url(url), None, "expected None for {url:?}");
        }
    }

    #[test]
    fn safe_page_asset_cache_filename_sanitizes_segments_and_ext() {
        assert_eq!(
            safe_page_asset_cache_filename("page-123", "asset-456", "png"),
            "page-123-asset-456.png"
        );
        assert_eq!(
            safe_page_asset_cache_filename("page-123", "asset-456", "jpeg"),
            "page-123-asset-456.jpg"
        );
        assert_eq!(
            safe_page_asset_cache_filename("page-123", "asset-456", ".WEBP"),
            "page-123-asset-456.webp"
        );
        assert_eq!(
            safe_page_asset_cache_filename("page-123", "asset-456", "image/svg+xml"),
            "page-123-asset-456.png"
        );
        let hostile = safe_page_asset_cache_filename("../../etc/passwd", "../a/b?c", ".svg");
        assert!(!hostile.contains('/'));
        assert!(!hostile.contains('\\'));
        assert!(!hostile.contains(".."));
        assert!(hostile.ends_with(".png"));
    }

    #[test]
    fn page_asset_extension_for_mime_maps_safe_raster_types() {
        assert_eq!(page_asset_extension_for_mime("image/png"), Some("png"));
        assert_eq!(
            page_asset_extension_for_mime("image/png; charset=utf-8"),
            Some("png")
        );
        assert_eq!(page_asset_extension_for_mime("image/jpeg"), Some("jpg"));
        assert_eq!(page_asset_extension_for_mime("IMAGE/WEBP"), Some("webp"));
        assert_eq!(page_asset_extension_for_mime("image/svg+xml"), None);
        assert_eq!(page_asset_extension_for_mime("text/html"), None);
    }

    #[test]
    fn page_asset_cache_lookup_clear_and_invalidate() {
        let mut cache = PageAssetCache::default();
        let k1 = page_asset_cache_key("page-a", "asset-1");
        let k2 = page_asset_cache_key("page-a", "asset-2");
        let kb = page_asset_cache_key("page-b", "asset-1");

        cache
            .paths
            .insert(k1.clone(), PathBuf::from("/tmp/page-a-asset-1.png"));
        cache.failed.insert(k2.clone());
        cache.fetching.insert(k2.clone());
        cache
            .paths
            .insert(kb.clone(), PathBuf::from("/tmp/page-b-asset-1.png"));

        assert_eq!(
            cache.resolve_path("page-a", "asset-1"),
            Some(PathBuf::from("/tmp/page-a-asset-1.png"))
        );
        assert!(cache.is_failed("page-a", "asset-2"));
        assert!(cache.is_fetching("page-a", "asset-2"));

        cache.clear_failed_for_page("page-a");
        assert!(!cache.is_failed("page-a", "asset-2"));
        assert!(cache.is_fetching("page-a", "asset-2"));

        cache.invalidate_page("page-a");
        assert_eq!(cache.resolve_path("page-a", "asset-1"), None);
        assert!(!cache.is_fetching("page-a", "asset-2"));
        assert_eq!(
            cache.resolve_path("page-b", "asset-1"),
            Some(PathBuf::from("/tmp/page-b-asset-1.png"))
        );
    }
}
