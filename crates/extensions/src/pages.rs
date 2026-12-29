//! SQLite-backed structured **Pages** (multi-section briefs with interactive choice blocks).

use crate::session_store::{SessionStore, write_tx};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use horsie_core::{AgentError, new_id};

/// Maximum serialized JSON byte size for a page's `sections` or `responses` payload.
pub const MAX_PAGE_JSON_BYTES: usize = 512 * 1024;

/// Errors returned by page validation and storage operations.
#[derive(Debug, thiserror::Error)]
pub enum PageError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error(transparent)]
    Storage(#[from] AgentError),
}

/// Lifecycle status of a [`PageRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageStatus {
    Open,
    Submitted,
    Archived,
}

impl PageStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Submitted => "submitted",
            Self::Archived => "archived",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Some(Self::Open),
            "submitted" => Some(Self::Submitted),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }
}

/// Visual tone for a [`PageBlock::Callout`] block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalloutTone {
    Info,
    Tip,
    Warning,
}

/// Single key/value stat item inside a [`PageBlock::Metrics`] block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricItem {
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

/// Interaction kind for a [`PageBlock::Choice`] block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChoiceKind {
    Single,
    Multi,
    Confirm,
    Text,
}

/// Selectable option inside a `single` or `multi` [`PageBlock::Choice`] block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub default: bool,
}

/// Tagged content block inside a [`PageSection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PageBlock {
    Markdown {
        id: String,
        content: String,
    },
    Callout {
        id: String,
        tone: CalloutTone,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        content: String,
    },
    Metrics {
        id: String,
        items: Vec<MetricItem>,
    },
    Choice {
        id: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        kind: ChoiceKind,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<ChoiceOption>,
        #[serde(default)]
        allow_note: bool,
        #[serde(default)]
        required: bool,
    },
    Image {
        id: String,
        asset_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt: Option<String>,
    },
}

impl PageBlock {
    pub fn id(&self) -> &str {
        match self {
            Self::Markdown { id, .. }
            | Self::Callout { id, .. }
            | Self::Metrics { id, .. }
            | Self::Choice { id, .. }
            | Self::Image { id, .. } => id.as_str(),
        }
    }
}

/// Binary asset stored in SQLite for a [`PageRecord`] (e.g., PNG/JPEG/WebP image).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageAssetRecord {
    pub id: String,
    pub page_id: String,
    pub space_id: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub created_at: String,
}

/// Unpersisted page asset staged for atomic insertion alongside a page create or update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPageAsset {
    pub id: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

/// Named section containing an ordered list of [`PageBlock`] items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageSection {
    pub id: String,
    pub title: String,
    pub blocks: Vec<PageBlock>,
}

/// User response to a single [`PageBlock::Choice`] block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageBlockResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default)]
    pub updated_at: String,
}

impl PageBlockResponse {
    /// Returns `true` if the user has provided a substantive answer for this block.
    pub fn is_answered(&self) -> bool {
        self.selected.as_ref().is_some_and(|s| !s.is_empty())
            || self.confirmed.is_some()
            || self.text.as_deref().is_some_and(|t| !t.trim().is_empty())
    }
}

/// Full page record including validated sections and user responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRecord {
    pub id: String,
    pub space_id: String,
    pub session_id: String,
    pub title: String,
    pub summary: String,
    pub status: PageStatus,
    pub version: i64,
    pub sections: Vec<PageSection>,
    pub responses: BTreeMap<String, PageBlockResponse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl PageRecord {
    pub fn section_count(&self) -> usize {
        self.sections.len()
    }

    pub fn choice_count(&self) -> usize {
        count_choice_blocks(&self.sections)
    }

    pub fn answered_count(&self) -> usize {
        count_answered_choices(&self.sections, &self.responses)
    }

    pub fn to_summary(&self) -> PageSummary {
        PageSummary {
            id: self.id.clone(),
            space_id: self.space_id.clone(),
            session_id: self.session_id.clone(),
            title: self.title.clone(),
            summary: self.summary.clone(),
            status: self.status,
            version: self.version,
            section_count: self.section_count(),
            choice_count: self.choice_count(),
            answered_count: self.answered_count(),
            submitted_at: self.submitted_at.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

/// Compact summary row returned by list endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageSummary {
    pub id: String,
    pub space_id: String,
    pub session_id: String,
    pub title: String,
    pub summary: String,
    pub status: PageStatus,
    pub version: i64,
    pub section_count: usize,
    pub choice_count: usize,
    pub answered_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn count_choice_blocks(sections: &[PageSection]) -> usize {
    sections
        .iter()
        .flat_map(|s| s.blocks.iter())
        .filter(|b| matches!(b, PageBlock::Choice { .. }))
        .count()
}

fn count_answered_choices(
    sections: &[PageSection],
    responses: &BTreeMap<String, PageBlockResponse>,
) -> usize {
    sections
        .iter()
        .flat_map(|s| s.blocks.iter())
        .filter(|b| {
            matches!(b, PageBlock::Choice { id, .. } if responses.get(id).is_some_and(PageBlockResponse::is_answered))
        })
        .count()
}

/// Validates page title and sections, returning the serialized `sections_json` string.
pub fn validate_page_content(
    title: &str,
    sections: &[PageSection],
) -> Result<String, PageError> {
    if title.trim().is_empty() {
        return Err(PageError::Invalid("page title must not be empty".to_string()));
    }
    if sections.is_empty() {
        return Err(PageError::Invalid(
            "page must contain at least one section".to_string(),
        ));
    }

    let mut seen_section_ids = HashSet::new();
    let mut seen_block_ids = HashSet::new();

    for (sec_idx, section) in sections.iter().enumerate() {
        let sec_id = section.id.trim();
        if sec_id.is_empty() {
            return Err(PageError::Invalid(format!(
                "section[{sec_idx}] id must not be empty"
            )));
        }
        if !seen_section_ids.insert(sec_id) {
            return Err(PageError::Invalid(format!(
                "duplicate section id '{sec_id}'"
            )));
        }
        if section.title.trim().is_empty() {
            return Err(PageError::Invalid(format!(
                "section '{sec_id}' title must not be empty"
            )));
        }

        for (blk_idx, block) in section.blocks.iter().enumerate() {
            let blk_id = block.id().trim();
            if blk_id.is_empty() {
                return Err(PageError::Invalid(format!(
                    "section '{sec_id}' block[{blk_idx}] id must not be empty"
                )));
            }
            if !seen_block_ids.insert(blk_id) {
                return Err(PageError::Invalid(format!(
                    "duplicate block id '{blk_id}'"
                )));
            }

            if let PageBlock::Image { asset_url, .. } = block
                && asset_url.trim().is_empty()
            {
                return Err(PageError::Invalid(format!(
                    "image block '{blk_id}' asset_url must not be empty"
                )));
            }

            if let PageBlock::Choice {
                title,
                kind,
                options,
                ..
            } = block
            {
                if title.trim().is_empty() {
                    return Err(PageError::Invalid(format!(
                        "choice block '{blk_id}' title must not be empty"
                    )));
                }
                if matches!(kind, ChoiceKind::Single | ChoiceKind::Multi) {
                    if options.is_empty() {
                        return Err(PageError::Invalid(format!(
                            "choice block '{blk_id}' ({kind:?}) must define at least one option"
                        )));
                    }
                    let mut seen_option_ids = HashSet::new();
                    for opt in options {
                        let opt_id = opt.id.trim();
                        if opt_id.is_empty() {
                            return Err(PageError::Invalid(format!(
                                "choice block '{blk_id}' has an option with an empty id"
                            )));
                        }
                        if opt.label.trim().is_empty() {
                            return Err(PageError::Invalid(format!(
                                "choice block '{blk_id}' option '{opt_id}' label must not be empty"
                            )));
                        }
                        if !seen_option_ids.insert(opt_id) {
                            return Err(PageError::Invalid(format!(
                                "choice block '{blk_id}' has duplicate option id '{opt_id}'"
                            )));
                        }
                    }
                }
            }
        }
    }

    let sections_json = serde_json::to_string(sections)
        .map_err(|e| PageError::Invalid(format!("failed to serialize sections: {e}")))?;
    if sections_json.len() > MAX_PAGE_JSON_BYTES {
        return Err(PageError::Invalid(format!(
            "page sections payload exceeds maximum size of {MAX_PAGE_JSON_BYTES} bytes ({} bytes)",
            sections_json.len()
        )));
    }
    Ok(sections_json)
}

/// Validates response entries against the `choice` blocks of a page and returns serialized JSON.
pub fn validate_and_serialize_responses(
    sections: &[PageSection],
    responses: &BTreeMap<String, PageBlockResponse>,
    now_rfc3339: &str,
) -> Result<(BTreeMap<String, PageBlockResponse>, String), PageError> {
    let mut choice_map: HashMap<&str, (ChoiceKind, HashSet<&str>)> = HashMap::new();
    for section in sections {
        for block in &section.blocks {
            if let PageBlock::Choice {
                id, kind, options, ..
            } = block
            {
                let opt_ids = options.iter().map(|o| o.id.as_str()).collect();
                choice_map.insert(id.as_str(), (*kind, opt_ids));
            }
        }
    }

    let mut normalized = BTreeMap::new();
    for (block_id, resp) in responses {
        let Some((kind, valid_opts)) = choice_map.get(block_id.as_str()) else {
            return Err(PageError::Invalid(format!(
                "response references unknown or non-choice block '{block_id}'"
            )));
        };

        if let Some(selected) = &resp.selected {
            match kind {
                ChoiceKind::Single => {
                    if selected.len() > 1 {
                        return Err(PageError::Invalid(format!(
                            "single-choice block '{block_id}' accepts at most one selected option"
                        )));
                    }
                }
                ChoiceKind::Multi => {}
                ChoiceKind::Confirm | ChoiceKind::Text => {
                    if !selected.is_empty() {
                        return Err(PageError::Invalid(format!(
                            "choice block '{block_id}' ({kind:?}) does not accept selected options"
                        )));
                    }
                }
            }
            for opt_id in selected {
                if !valid_opts.contains(opt_id.as_str()) {
                    return Err(PageError::Invalid(format!(
                        "choice block '{block_id}' does not have option '{opt_id}'"
                    )));
                }
            }
        }

        let mut clean = resp.clone();
        if clean.updated_at.trim().is_empty() {
            clean.updated_at = now_rfc3339.to_string();
        }
        normalized.insert(block_id.clone(), clean);
    }

    let json = serde_json::to_string(&normalized)
        .map_err(|e| PageError::Invalid(format!("failed to serialize responses: {e}")))?;
    if json.len() > MAX_PAGE_JSON_BYTES {
        return Err(PageError::Invalid(format!(
            "page responses payload exceeds maximum size of {MAX_PAGE_JSON_BYTES} bytes ({} bytes)",
            json.len()
        )));
    }
    Ok((normalized, json))
}

/// Preserves responses for surviving `choice` block IDs when updating a page.
fn prune_responses_for_sections(
    sections: &[PageSection],
    existing: &BTreeMap<String, PageBlockResponse>,
) -> BTreeMap<String, PageBlockResponse> {
    let mut choice_map: HashMap<&str, (ChoiceKind, HashSet<&str>)> = HashMap::new();
    for section in sections {
        for block in &section.blocks {
            if let PageBlock::Choice {
                id, kind, options, ..
            } = block
            {
                let opt_ids = options.iter().map(|o| o.id.as_str()).collect();
                choice_map.insert(id.as_str(), (*kind, opt_ids));
            }
        }
    }

    let mut kept = BTreeMap::new();
    for (block_id, resp) in existing {
        let Some((kind, valid_opts)) = choice_map.get(block_id.as_str()) else {
            continue;
        };
        let mut next = resp.clone();
        match kind {
            ChoiceKind::Single => {
                next.confirmed = None;
                next.text = None;
                if let Some(selected) = next.selected.take() {
                    let filtered: Vec<String> = selected
                        .into_iter()
                        .filter(|id| valid_opts.contains(id.as_str()))
                        .collect();
                    // A multi -> single transition with >1 surviving selections is ambiguous;
                    // clear `selected` so subsequent submit without overrides stays valid.
                    if filtered.len() == 1 {
                        next.selected = Some(filtered);
                    }
                }
            }
            ChoiceKind::Multi => {
                next.confirmed = None;
                next.text = None;
                if let Some(selected) = next.selected.take() {
                    let filtered: Vec<String> = selected
                        .into_iter()
                        .filter(|id| valid_opts.contains(id.as_str()))
                        .collect();
                    if !filtered.is_empty() {
                        next.selected = Some(filtered);
                    }
                }
            }
            ChoiceKind::Confirm => {
                next.selected = None;
                next.text = None;
            }
            ChoiceKind::Text => {
                next.selected = None;
                next.confirmed = None;
            }
        }
        kept.insert(block_id.clone(), next);
    }
    kept
}

/// Formats a concise structured summary message posted to the owning session when a user submits a page.
pub fn format_page_submission_summary(page: &PageRecord) -> String {
    let mut out = format!(
        "Submitted page **{}** (v{}, `horsie://page/{}`):\n",
        page.title, page.version, page.id
    );
    let mut any_answer = false;
    for section in &page.sections {
        for block in &section.blocks {
            let PageBlock::Choice {
                id,
                title,
                kind,
                options,
                ..
            } = block
            else {
                continue;
            };
            let Some(resp) = page.responses.get(id) else {
                continue;
            };
            let answer_text = match kind {
                ChoiceKind::Single | ChoiceKind::Multi => resp
                    .selected
                    .as_ref()
                    .filter(|s| !s.is_empty())
                    .map(|selected| {
                        selected
                            .iter()
                            .map(|opt_id| {
                                options
                                    .iter()
                                    .find(|o| o.id == *opt_id)
                                    .map(|o| o.label.as_str())
                                    .unwrap_or(opt_id.as_str())
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    }),
                ChoiceKind::Confirm => resp.confirmed.map(|b| {
                    if b {
                        "Yes (confirmed)".to_string()
                    } else {
                        "No (declined)".to_string()
                    }
                }),
                ChoiceKind::Text => resp
                    .text
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(String::from),
            };
            let note = resp
                .note
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty());

            if let Some(ans) = answer_text {
                any_answer = true;
                out.push_str(&format!("- **{title}**: {ans}"));
                if let Some(n) = note {
                    out.push_str(&format!(" — Note: {n}"));
                }
                out.push('\n');
            } else if let Some(n) = note {
                any_answer = true;
                out.push_str(&format!("- **{title}**: Note: {n}\n"));
            }
        }
    }
    if !any_answer {
        out.push_str("- (No responses provided.)\n");
    }
    out.trim_end().to_string()
}

fn page_from_row(row: &Row<'_>) -> rusqlite::Result<PageRecord> {
    let status_str: String = row.get(5)?;
    let status = PageStatus::parse(&status_str).unwrap_or(PageStatus::Open);
    let sections_json: String = row.get(7)?;
    let responses_json: String = row.get(8)?;
    let sections: Vec<PageSection> = serde_json::from_str(&sections_json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let responses: BTreeMap<String, PageBlockResponse> = serde_json::from_str(&responses_json)
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(e))
        })?;
    Ok(PageRecord {
        id: row.get(0)?,
        space_id: row.get(1)?,
        session_id: row.get(2)?,
        title: row.get(3)?,
        summary: row.get(4)?,
        status,
        version: row.get(6)?,
        sections,
        responses,
        submitted_at: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

fn get_page_conn(conn: &Connection, page_id: &str) -> Result<Option<PageRecord>, PageError> {
    conn.query_row(
        "SELECT id, space_id, session_id, title, summary, status, version, \
                sections_json, responses_json, submitted_at, created_at, updated_at \
         FROM pages WHERE id = ?1",
        params![page_id],
        page_from_row,
    )
    .optional()
    .map_err(|e| PageError::Storage(AgentError::Storage(format!("get page: {e}"))))
}

impl SessionStore {
    /// Creates a new validated page in `space_id` owned by `session_id`.
    pub fn create_page(
        &self,
        space_id: &str,
        session_id: &str,
        title: &str,
        summary: &str,
        sections: Vec<PageSection>,
    ) -> Result<PageRecord, PageError> {
        self.create_page_with_id_and_assets(
            &new_id(),
            space_id,
            session_id,
            title,
            summary,
            sections,
            Vec::new(),
        )
    }

    /// Atomically creates a new validated page with a caller-chosen `page_id` and persists any
    /// attached [`PendingPageAsset`] records in the same write transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn create_page_with_id_and_assets(
        &self,
        page_id: &str,
        space_id: &str,
        session_id: &str,
        title: &str,
        summary: &str,
        sections: Vec<PageSection>,
        assets: Vec<PendingPageAsset>,
    ) -> Result<PageRecord, PageError> {
        let sections_json = validate_page_content(title, &sections)?;
        let id = page_id.trim().to_string();
        if id.is_empty() {
            return Err(PageError::Invalid("page id must not be empty".to_string()));
        }
        let now = Utc::now().to_rfc3339();
        let title_trimmed = title.trim().to_string();
        let summary_trimmed = summary.trim().to_string();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("begin create page: {e}"))))?;
        tx.execute(
            "INSERT INTO pages (id, space_id, session_id, title, summary, status, version, \
                                sections_json, responses_json, submitted_at, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'open', 1, ?6, '{}', NULL, ?7, ?7)",
            params![
                id,
                space_id,
                session_id,
                title_trimmed,
                summary_trimmed,
                sections_json,
                now
            ],
        )
        .map_err(|e| PageError::Storage(AgentError::Storage(format!("insert page: {e}"))))?;
        for asset in assets {
            tx.execute(
                "INSERT INTO page_assets (id, page_id, space_id, mime_type, bytes, sha256, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    asset.id,
                    id,
                    space_id,
                    asset.mime_type,
                    asset.bytes,
                    asset.sha256,
                    now
                ],
            )
            .map_err(|e| {
                PageError::Storage(AgentError::Storage(format!("insert page asset: {e}")))
            })?;
        }
        tx.commit()
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("commit create page: {e}"))))?;

        Ok(PageRecord {
            id,
            space_id: space_id.to_string(),
            session_id: session_id.to_string(),
            title: title_trimmed,
            summary: summary_trimmed,
            status: PageStatus::Open,
            version: 1,
            sections,
            responses: BTreeMap::new(),
            submitted_at: None,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Updates an existing page's content, incrementing `version` and preserving responses for
    /// surviving `choice` block IDs unless `reset_responses` is `true`.
    ///
    /// When `space_id_scope` is `Some(sid)`, returns `NotFound` if the page belongs to a different space.
    pub fn update_page(
        &self,
        page_id: &str,
        space_id_scope: Option<&str>,
        title: &str,
        summary: &str,
        sections: Vec<PageSection>,
        reset_responses: bool,
    ) -> Result<PageRecord, PageError> {
        self.update_page_with_assets(
            page_id,
            space_id_scope,
            title,
            summary,
            sections,
            reset_responses,
            Vec::new(),
        )
    }

    /// Atomically updates an existing page's content and inserts any newly staged
    /// [`PendingPageAsset`] records in the same write transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn update_page_with_assets(
        &self,
        page_id: &str,
        space_id_scope: Option<&str>,
        title: &str,
        summary: &str,
        sections: Vec<PageSection>,
        reset_responses: bool,
        new_assets: Vec<PendingPageAsset>,
    ) -> Result<PageRecord, PageError> {
        let sections_json = validate_page_content(title, &sections)?;
        let title_trimmed = title.trim().to_string();
        let summary_trimmed = summary.trim().to_string();
        let now = Utc::now().to_rfc3339();

        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("begin update page: {e}"))))?;
        let existing = get_page_conn(&tx, page_id)?
            .filter(|p| space_id_scope.is_none_or(|s| p.space_id == s))
            .ok_or_else(|| PageError::NotFound(format!("Page '{page_id}' not found.")))?;

        let responses = if reset_responses {
            BTreeMap::new()
        } else {
            prune_responses_for_sections(&sections, &existing.responses)
        };
        let responses_json = serde_json::to_string(&responses)
            .map_err(|e| PageError::Invalid(format!("failed to serialize responses: {e}")))?;
        let next_version = existing.version + 1;

        tx.execute(
            "UPDATE pages \
             SET title = ?1, summary = ?2, version = ?3, sections_json = ?4, \
                 responses_json = ?5, updated_at = ?6 \
             WHERE id = ?7",
            params![
                title_trimmed,
                summary_trimmed,
                next_version,
                sections_json,
                responses_json,
                now,
                page_id
            ],
        )
        .map_err(|e| PageError::Storage(AgentError::Storage(format!("update page: {e}"))))?;
        for asset in new_assets {
            tx.execute(
                "INSERT INTO page_assets (id, page_id, space_id, mime_type, bytes, sha256, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    asset.id,
                    existing.id,
                    existing.space_id,
                    asset.mime_type,
                    asset.bytes,
                    asset.sha256,
                    now
                ],
            )
            .map_err(|e| {
                PageError::Storage(AgentError::Storage(format!("insert page asset: {e}")))
            })?;
        }
        tx.commit()
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("commit update page: {e}"))))?;

        Ok(PageRecord {
            id: existing.id,
            space_id: existing.space_id,
            session_id: existing.session_id,
            title: title_trimmed,
            summary: summary_trimmed,
            status: existing.status,
            version: next_version,
            sections,
            responses,
            submitted_at: existing.submitted_at,
            created_at: existing.created_at,
            updated_at: now,
        })
    }

    /// Loads a hosted asset belonging to `page_id` by `asset_id`.
    /// Returns `Ok(None)` if the asset does not exist or belongs to a different page.
    pub fn get_page_asset(
        &self,
        page_id: &str,
        asset_id: &str,
    ) -> Result<Option<PageAssetRecord>, PageError> {
        let conn = self.lock_db();
        conn.query_row(
            "SELECT id, page_id, space_id, mime_type, bytes, sha256, created_at \
             FROM page_assets WHERE id = ?1 AND page_id = ?2",
            params![asset_id, page_id],
            |row| {
                Ok(PageAssetRecord {
                    id: row.get(0)?,
                    page_id: row.get(1)?,
                    space_id: row.get(2)?,
                    mime_type: row.get(3)?,
                    bytes: row.get(4)?,
                    sha256: row.get(5)?,
                    created_at: row.get(6)?,
                })
            },
        )
        .optional()
        .map_err(|e| PageError::Storage(AgentError::Storage(format!("get page asset: {e}"))))
    }

    /// Looks up the canonical MIME type of an existing hosted asset belonging to `page_id`,
    /// without reading the binary payload.
    pub fn get_page_asset_mime(
        &self,
        page_id: &str,
        asset_id: &str,
    ) -> Result<Option<String>, PageError> {
        let conn = self.lock_db();
        conn.query_row(
            "SELECT mime_type FROM page_assets WHERE id = ?1 AND page_id = ?2",
            params![asset_id, page_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| PageError::Storage(AgentError::Storage(format!("get page asset mime: {e}"))))
    }

    /// Loads a full page record by ID.
    pub fn get_page(&self, page_id: &str) -> Result<Option<PageRecord>, PageError> {
        let conn = self.lock_db();
        get_page_conn(&conn, page_id)
    }

    /// Lists page summaries for a space, optionally filtered by `session_id` and/or `status`,
    /// ordered by `updated_at DESC`.
    pub fn list_pages(
        &self,
        space_id: &str,
        session_id: Option<&str>,
        status: Option<PageStatus>,
    ) -> Result<Vec<PageSummary>, PageError> {
        let conn = self.lock_db();
        let mut stmt = conn
            .prepare(
                "SELECT id, space_id, session_id, title, summary, status, version, \
                        sections_json, responses_json, submitted_at, created_at, updated_at \
                 FROM pages \
                 WHERE space_id = ?1 \
                   AND (?2 IS NULL OR session_id = ?2) \
                   AND (?3 IS NULL OR status = ?3) \
                 ORDER BY updated_at DESC",
            )
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("prepare list pages: {e}"))))?;
        let status_str = status.map(|s| s.as_str());
        let rows = stmt
            .query_map(params![space_id, session_id, status_str], page_from_row)
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("query list pages: {e}"))))?;

        let mut out = Vec::new();
        for row in rows {
            let page = row
                .map_err(|e| PageError::Storage(AgentError::Storage(format!("read page row: {e}"))))?;
            out.push(page.to_summary());
        }
        Ok(out)
    }

    /// Atomically validates and saves draft responses for a page.
    pub fn save_page_responses(
        &self,
        page_id: &str,
        responses: BTreeMap<String, PageBlockResponse>,
    ) -> Result<PageRecord, PageError> {
        let now = Utc::now().to_rfc3339();
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("begin save page responses: {e}"))))?;
        let mut page = get_page_conn(&tx, page_id)?
            .ok_or_else(|| PageError::NotFound(format!("Page '{page_id}' not found.")))?;
        let (normalized, responses_json) =
            validate_and_serialize_responses(&page.sections, &responses, &now)?;
        tx.execute(
            "UPDATE pages SET responses_json = ?1, updated_at = ?2 WHERE id = ?3",
            params![responses_json, now, page_id],
        )
        .map_err(|e| PageError::Storage(AgentError::Storage(format!("save page responses: {e}"))))?;
        tx.commit()
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("commit save page responses: {e}"))))?;

        page.responses = normalized;
        page.updated_at = now;
        Ok(page)
    }

    /// Atomically validates/persists responses (if provided) and marks the page as `submitted`.
    pub fn submit_page_responses(
        &self,
        page_id: &str,
        responses: Option<BTreeMap<String, PageBlockResponse>>,
    ) -> Result<PageRecord, PageError> {
        let now = Utc::now().to_rfc3339();
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("begin submit page: {e}"))))?;
        let mut page = get_page_conn(&tx, page_id)?
            .ok_or_else(|| PageError::NotFound(format!("Page '{page_id}' not found.")))?;
        let candidate = responses.unwrap_or_else(|| page.responses.clone());
        let (normalized, responses_json) =
            validate_and_serialize_responses(&page.sections, &candidate, &now)?;
        tx.execute(
            "UPDATE pages \
             SET status = 'submitted', responses_json = ?1, submitted_at = ?2, updated_at = ?2 \
             WHERE id = ?3",
            params![responses_json, now, page_id],
        )
        .map_err(|e| PageError::Storage(AgentError::Storage(format!("submit page: {e}"))))?;
        tx.commit()
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("commit submit page: {e}"))))?;

        page.status = PageStatus::Submitted;
        page.responses = normalized;
        page.submitted_at = Some(now.clone());
        page.updated_at = now;
        Ok(page)
    }

    /// Reopens a submitted or archived page (`status = 'open'`).
    pub fn reopen_page(&self, page_id: &str) -> Result<PageRecord, PageError> {
        let now = Utc::now().to_rfc3339();
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("begin reopen page: {e}"))))?;
        let mut page = get_page_conn(&tx, page_id)?
            .ok_or_else(|| PageError::NotFound(format!("Page '{page_id}' not found.")))?;
        tx.execute(
            "UPDATE pages SET status = 'open', updated_at = ?1 WHERE id = ?2",
            params![now, page_id],
        )
        .map_err(|e| PageError::Storage(AgentError::Storage(format!("reopen page: {e}"))))?;
        tx.commit()
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("commit reopen page: {e}"))))?;

        page.status = PageStatus::Open;
        page.updated_at = now;
        Ok(page)
    }

    /// Archives a page (`status = 'archived'`).
    /// When `space_id_scope` is `Some(sid)`, returns `NotFound` if the page belongs to a different space.
    pub fn archive_page(
        &self,
        page_id: &str,
        space_id_scope: Option<&str>,
    ) -> Result<PageRecord, PageError> {
        let now = Utc::now().to_rfc3339();
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("begin archive page: {e}"))))?;
        let mut page = get_page_conn(&tx, page_id)?
            .filter(|p| space_id_scope.is_none_or(|s| p.space_id == s))
            .ok_or_else(|| PageError::NotFound(format!("Page '{page_id}' not found.")))?;
        tx.execute(
            "UPDATE pages SET status = 'archived', updated_at = ?1 WHERE id = ?2",
            params![now, page_id],
        )
        .map_err(|e| PageError::Storage(AgentError::Storage(format!("archive page: {e}"))))?;
        tx.commit()
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("commit archive page: {e}"))))?;

        page.status = PageStatus::Archived;
        page.updated_at = now;
        Ok(page)
    }

    /// Deletes a page by ID, returning its `space_id` if it existed.
    pub fn delete_page(&self, page_id: &str) -> Result<Option<String>, PageError> {
        let mut conn = self.lock_db();
        let tx = write_tx(&mut conn)
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("begin delete page: {e}"))))?;
        let space_id: Option<String> = tx
            .query_row(
                "SELECT space_id FROM pages WHERE id = ?1",
                params![page_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("lookup page: {e}"))))?;
        if space_id.is_some() {
            tx.execute("DELETE FROM pages WHERE id = ?1", params![page_id])
                .map_err(|e| PageError::Storage(AgentError::Storage(format!("delete page: {e}"))))?;
        }
        tx.commit()
            .map_err(|e| PageError::Storage(AgentError::Storage(format!("commit delete page: {e}"))))?;
        Ok(space_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> (std::path::PathBuf, std::sync::Arc<SessionStore>) {
        let dir = std::env::temp_dir().join(format!("ti-pages-{name}-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SessionStore::open(&dir).unwrap();
        (dir, store)
    }

    fn sample_sections() -> Vec<PageSection> {
        vec![PageSection {
            id: "sec-1".to_string(),
            title: "Plan".to_string(),
            blocks: vec![
                PageBlock::Markdown {
                    id: "md-1".to_string(),
                    content: "Hello **world**.".to_string(),
                },
                PageBlock::Callout {
                    id: "cal-1".to_string(),
                    tone: CalloutTone::Info,
                    title: Some("Note".to_string()),
                    content: "Keep it simple.".to_string(),
                },
                PageBlock::Metrics {
                    id: "met-1".to_string(),
                    items: vec![MetricItem {
                        label: "Files".to_string(),
                        value: "4".to_string(),
                        caption: Some("changed".to_string()),
                    }],
                },
                PageBlock::Choice {
                    id: "ch-1".to_string(),
                    title: "Approach".to_string(),
                    description: Some("Pick one.".to_string()),
                    kind: ChoiceKind::Single,
                    options: vec![
                        ChoiceOption {
                            id: "opt-a".to_string(),
                            label: "Option A".to_string(),
                            description: None,
                            default: true,
                        },
                        ChoiceOption {
                            id: "opt-b".to_string(),
                            label: "Option B".to_string(),
                            description: None,
                            default: false,
                        },
                    ],
                    allow_note: true,
                    required: true,
                },
                PageBlock::Choice {
                    id: "ch-2".to_string(),
                    title: "Confirm?".to_string(),
                    description: None,
                    kind: ChoiceKind::Confirm,
                    options: vec![],
                    allow_note: false,
                    required: false,
                },
            ],
        }]
    }

    #[test]
    fn pages_crud_update_preservation_and_cascade_delete() {
        let (dir, store) = temp_store("crud");
        let space = store.create_space("PagesSpace").unwrap();
        let sess = store
            .create_session_in_space(&space.id, Some("Coder".into()), "demo", "m")
            .unwrap();

        // Create
        let page = store
            .create_page(&space.id, &sess.id, "Design Brief", "Summary", sample_sections())
            .unwrap();
        assert_eq!(page.version, 1);
        assert_eq!(page.status, PageStatus::Open);
        assert_eq!(page.section_count(), 1);
        assert_eq!(page.choice_count(), 2);
        assert_eq!(page.answered_count(), 0);

        // List with filters
        let list = store.list_pages(&space.id, Some(&sess.id), Some(PageStatus::Open)).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, page.id);
        assert!(
            store
                .list_pages(&space.id, Some("other-session"), None)
                .unwrap()
                .is_empty()
        );

        // Save responses
        let mut resps = BTreeMap::new();
        resps.insert(
            "ch-1".to_string(),
            PageBlockResponse {
                selected: Some(vec!["opt-a".to_string()]),
                confirmed: None,
                text: None,
                note: Some("Looks good".to_string()),
                updated_at: String::new(),
            },
        );
        resps.insert(
            "ch-2".to_string(),
            PageBlockResponse {
                selected: None,
                confirmed: Some(true),
                text: None,
                note: None,
                updated_at: String::new(),
            },
        );
        let saved = store.save_page_responses(&page.id, resps).unwrap();
        assert_eq!(saved.answered_count(), 2);
        assert!(!saved.responses["ch-1"].updated_at.is_empty());

        // Update preserving ch-1, dropping ch-2
        let updated_sections = vec![PageSection {
            id: "sec-1".to_string(),
            title: "Plan v2".to_string(),
            blocks: vec![PageBlock::Choice {
                id: "ch-1".to_string(),
                title: "Approach".to_string(),
                description: None,
                kind: ChoiceKind::Single,
                options: vec![
                    ChoiceOption {
                        id: "opt-a".to_string(),
                        label: "Option A".to_string(),
                        description: None,
                        default: true,
                    },
                    ChoiceOption {
                        id: "opt-c".to_string(),
                        label: "Option C".to_string(),
                        description: None,
                        default: false,
                    },
                ],
                allow_note: true,
                required: true,
            }],
        }];
        let v2 = store
            .update_page(&page.id, Some(&space.id), "Design Brief v2", "Updated", updated_sections.clone(), false)
            .unwrap();
        assert_eq!(v2.version, 2);
        assert!(v2.responses.contains_key("ch-1"));
        assert!(!v2.responses.contains_key("ch-2"));

        // Update with reset_responses = true clears responses
        let v3 = store
            .update_page(&page.id, Some(&space.id), "Design Brief v3", "Reset", updated_sections, true)
            .unwrap();
        assert_eq!(v3.version, 3);
        assert!(v3.responses.is_empty());

        // Cross-space update/archive returns NotFound
        let other_space = store.create_space("OtherSpace").unwrap();
        assert!(matches!(
            store.archive_page(&page.id, Some(&other_space.id)),
            Err(PageError::NotFound(_))
        ));

        // Submit, reopen, archive
        let mut submit_resps = BTreeMap::new();
        submit_resps.insert(
            "ch-1".to_string(),
            PageBlockResponse {
                selected: Some(vec!["opt-c".to_string()]),
                confirmed: None,
                text: None,
                note: Some("Ship C".to_string()),
                updated_at: String::new(),
            },
        );
        let submitted = store.submit_page_responses(&page.id, Some(submit_resps)).unwrap();
        assert_eq!(submitted.status, PageStatus::Submitted);
        assert!(submitted.submitted_at.is_some());
        let summary_msg = format_page_submission_summary(&submitted);
        assert!(summary_msg.contains("Design Brief v3"));
        assert!(summary_msg.contains("Option C"));
        assert!(summary_msg.contains("Ship C"));

        let reopened = store.reopen_page(&page.id).unwrap();
        assert_eq!(reopened.status, PageStatus::Open);

        let archived = store.archive_page(&page.id, Some(&space.id)).unwrap();
        assert_eq!(archived.status, PageStatus::Archived);

        // ON DELETE CASCADE when deleting space
        store.delete_space(&space.id).unwrap();
        assert!(store.get_page(&page.id).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pages_validation_rejects_bad_inputs() {
        // Empty title
        assert!(validate_page_content("  ", &sample_sections()).is_err());
        // No sections
        assert!(validate_page_content("Title", &[]).is_err());
        // Duplicate block ID across sections
        let dup_blocks = vec![
            PageSection {
                id: "s1".into(),
                title: "S1".into(),
                blocks: vec![PageBlock::Markdown {
                    id: "dup".into(),
                    content: "a".into(),
                }],
            },
            PageSection {
                id: "s2".into(),
                title: "S2".into(),
                blocks: vec![PageBlock::Markdown {
                    id: "dup".into(),
                    content: "b".into(),
                }],
            },
        ];
        assert!(validate_page_content("Title", &dup_blocks).is_err());

        // Single choice without options
        let no_opts = vec![PageSection {
            id: "s1".into(),
            title: "S1".into(),
            blocks: vec![PageBlock::Choice {
                id: "c1".into(),
                title: "Pick".into(),
                description: None,
                kind: ChoiceKind::Single,
                options: vec![],
                allow_note: false,
                required: false,
            }],
        }];
        assert!(validate_page_content("Title", &no_opts).is_err());

        // Oversized payload (> 512 KB)
        let big = vec![PageSection {
            id: "s1".into(),
            title: "S1".into(),
            blocks: vec![PageBlock::Markdown {
                id: "m1".into(),
                content: "x".repeat(MAX_PAGE_JSON_BYTES + 100),
            }],
        }];
        assert!(validate_page_content("Title", &big).is_err());

        // Unknown response block ID
        let mut bad_resp = BTreeMap::new();
        bad_resp.insert(
            "nonexistent".to_string(),
            PageBlockResponse {
                selected: None,
                confirmed: Some(true),
                text: None,
                note: None,
                updated_at: String::new(),
            },
        );
        assert!(validate_and_serialize_responses(&sample_sections(), &bad_resp, "now").is_err());

        // Invalid option ID
        let mut bad_opt = BTreeMap::new();
        bad_opt.insert(
            "ch-1".to_string(),
            PageBlockResponse {
                selected: Some(vec!["nope".to_string()]),
                confirmed: None,
                text: None,
                note: None,
                updated_at: String::new(),
            },
        );
        assert!(validate_and_serialize_responses(&sample_sections(), &bad_opt, "now").is_err());
    }

    #[test]
    fn pages_update_prunes_multi_to_single_and_kind_changes() {
        let (dir, store) = temp_store("prune-kinds");
        let space = store.create_space("PruneSpace").unwrap();
        let sess = store
            .create_session_in_space(&space.id, Some("Coder".into()), "demo", "m")
            .unwrap();

        let opts = vec![
            ChoiceOption {
                id: "a".into(),
                label: "A".into(),
                description: None,
                default: false,
            },
            ChoiceOption {
                id: "b".into(),
                label: "B".into(),
                description: None,
                default: false,
            },
        ];
        let v1_sections = vec![PageSection {
            id: "s1".into(),
            title: "Choices".into(),
            blocks: vec![
                PageBlock::Choice {
                    id: "c-multi".into(),
                    title: "Multi".into(),
                    description: None,
                    kind: ChoiceKind::Multi,
                    options: opts.clone(),
                    allow_note: true,
                    required: false,
                },
                PageBlock::Choice {
                    id: "c-confirm".into(),
                    title: "Confirm".into(),
                    description: None,
                    kind: ChoiceKind::Confirm,
                    options: vec![],
                    allow_note: false,
                    required: false,
                },
                PageBlock::Choice {
                    id: "c-text".into(),
                    title: "Text".into(),
                    description: None,
                    kind: ChoiceKind::Text,
                    options: vec![],
                    allow_note: false,
                    required: false,
                },
            ],
        }];

        let page = store
            .create_page(&space.id, &sess.id, "Prune Test", "", v1_sections)
            .unwrap();

        let mut resps = BTreeMap::new();
        resps.insert(
            "c-multi".into(),
            PageBlockResponse {
                selected: Some(vec!["a".into(), "b".into()]),
                confirmed: None,
                text: None,
                note: Some("keep note".into()),
                updated_at: String::new(),
            },
        );
        resps.insert(
            "c-confirm".into(),
            PageBlockResponse {
                selected: None,
                confirmed: Some(true),
                text: None,
                note: None,
                updated_at: String::new(),
            },
        );
        resps.insert(
            "c-text".into(),
            PageBlockResponse {
                selected: None,
                confirmed: None,
                text: Some("hello".into()),
                note: None,
                updated_at: String::new(),
            },
        );
        store.save_page_responses(&page.id, resps).unwrap();

        // v2: multi -> single, confirm -> text, text -> single
        let v2_sections = vec![PageSection {
            id: "s1".into(),
            title: "Choices v2".into(),
            blocks: vec![
                PageBlock::Choice {
                    id: "c-multi".into(),
                    title: "Now Single".into(),
                    description: None,
                    kind: ChoiceKind::Single,
                    options: opts.clone(),
                    allow_note: true,
                    required: false,
                },
                PageBlock::Choice {
                    id: "c-confirm".into(),
                    title: "Now Text".into(),
                    description: None,
                    kind: ChoiceKind::Text,
                    options: vec![],
                    allow_note: false,
                    required: false,
                },
                PageBlock::Choice {
                    id: "c-text".into(),
                    title: "Now Single".into(),
                    description: None,
                    kind: ChoiceKind::Single,
                    options: opts,
                    allow_note: false,
                    required: false,
                },
            ],
        }];
        let v2 = store
            .update_page(&page.id, Some(&space.id), "Prune Test v2", "", v2_sections, false)
            .unwrap();
        assert_eq!(v2.responses["c-multi"].selected, None);
        assert_eq!(v2.responses["c-multi"].note.as_deref(), Some("keep note"));
        assert_eq!(v2.responses["c-confirm"].confirmed, None);
        assert_eq!(v2.responses["c-text"].text, None);

        // Subsequent submit without overriding responses must succeed (no 400).
        let submitted = store.submit_page_responses(&page.id, None).unwrap();
        assert_eq!(submitted.status, PageStatus::Submitted);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
