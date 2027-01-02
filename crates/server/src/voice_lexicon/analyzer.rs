//! Read-only incremental history consumer and dynamic hotword ranker (#HorsieDev/265).

use crate::voice_lexicon::extractor::{ExtractionDocument, LexiconExtractor, SourceKind};
use crate::voice_lexicon::storage::{
    GLOBAL_SCOPE, LexiconStateSnapshot, SessionCursor, TermDelta, VoiceLexiconStore,
    compute_term_score, space_scope,
};
use chrono::Utc;
use horsie_api::voice_lexicon::{VoiceConfusion, VoiceLexiconResponse, VoiceLexiconTerm};
use horsie_core::{
    ContentBlock, MESSAGE_ORIGIN_COMPACTION, MESSAGE_ORIGIN_SYSTEM_INBOX, Message, Result, Role,
    SessionEntry,
};
use horsie_extensions::SessionStore;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};

/// Default number of top hotwords returned by `GET /api/v1/voice/lexicon`.
pub const DEFAULT_MAX_HOTWORDS: usize = 32;
/// Maximum allowed `max_hotwords` query parameter.
pub const MAX_ALLOWED_HOTWORDS: usize = 128;
/// Default number of ranked lexicon terms returned by `GET /api/v1/voice/lexicon`.
pub const DEFAULT_MAX_TERMS: usize = 500;
/// Maximum allowed `max_terms` query parameter.
pub const MAX_ALLOWED_TERMS: usize = 2_000;
/// Maximum recent messages scanned on-demand from `session_id` for dynamic hotword biasing.
const RECENT_SESSION_MESSAGES_WINDOW: usize = 20;

/// Blending weights for dynamic hotword selection.
const SESSION_HOTWORD_WEIGHT: f64 = 3.0;
const SPACE_HOTWORD_WEIGHT: f64 = 1.8;
const GLOBAL_HOTWORD_WEIGHT: f64 = 1.0;

/// Runs one strictly read-only incremental analysis pass over `spaces`, `issues`,
/// and session JSONL `messages`, updating `voice_lexicon_terms` and the cursor.
///
/// Returns `Ok(state)` immediately (no-op) if `voice_lexicon` is disabled.
pub fn run_incremental_pass(
    session_store: &SessionStore,
    lexicon_store: &VoiceLexiconStore,
    extractor: &dyn LexiconExtractor,
) -> Result<LexiconStateSnapshot> {
    let state = lexicon_store.get_state()?;
    if !state.enabled {
        return Ok(state);
    }

    let now = Utc::now();
    let mut cursor = state.cursor.clone();
    // Scope -> documents extracted in this incremental pass.
    let mut scoped_docs: HashMap<String, Vec<ExtractionDocument>> = HashMap::new();
    let mut space_names: HashMap<String, String> = HashMap::new();
    let mut new_doc_count: u64 = 0;

    // 1. Read spaces (read-only)
    let spaces = session_store.list_spaces()?;
    for space in &spaces {
        space_names.insert(space.id.clone(), space.name.clone());
        let changed = cursor
            .spaces
            .get(&space.id)
            .is_none_or(|prev_name| prev_name != &space.name);
        if changed && !space.name.trim().is_empty() {
            let doc = ExtractionDocument {
                text: space.name.clone(),
                timestamp: space.created_at,
                source_kind: SourceKind::SpaceName,
                weight: 3.0,
            };
            scoped_docs
                .entry(space_scope(&space.id))
                .or_default()
                .push(doc.clone());
            scoped_docs
                .entry(GLOBAL_SCOPE.to_string())
                .or_default()
                .push(doc);
            cursor.spaces.insert(space.id.clone(), space.name.clone());
            new_doc_count += 1;
        }
    }

    // 2. Read Kanban issues (read-only)
    let issues = session_store.list_all_issues()?;
    for issue in &issues {
        let updated_str = issue.updated_at.to_rfc3339();
        let changed = cursor
            .issues
            .get(&issue.id)
            .is_none_or(|prev| prev != &updated_str);
        if !changed {
            continue;
        }

        let s_scope = space_scope(&issue.space_id);
        let mut title_text = issue.title.clone();
        if issue.number > 0 {
            if let Some(space_name) = space_names.get(&issue.space_id) {
                let compact_space: String = space_name
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                if !compact_space.is_empty() {
                    title_text.push_str(&format!(" #{compact_space}/{}", issue.number));
                }
            }
        }
        if !title_text.trim().is_empty() {
            let title_doc = ExtractionDocument {
                text: title_text,
                timestamp: issue.updated_at,
                source_kind: SourceKind::IssueTitle,
                weight: 2.5,
            };
            scoped_docs
                .entry(s_scope.clone())
                .or_default()
                .push(title_doc.clone());
            scoped_docs
                .entry(GLOBAL_SCOPE.to_string())
                .or_default()
                .push(title_doc);
            new_doc_count += 1;
        }

        if !issue.description.trim().is_empty() {
            let body_doc = ExtractionDocument {
                text: issue.description.clone(),
                timestamp: issue.updated_at,
                source_kind: SourceKind::IssueBody,
                weight: 1.0,
            };
            scoped_docs
                .entry(s_scope)
                .or_default()
                .push(body_doc.clone());
            scoped_docs
                .entry(GLOBAL_SCOPE.to_string())
                .or_default()
                .push(body_doc);
            new_doc_count += 1;
        }

        cursor.issues.insert(issue.id.clone(), updated_str);
    }

    // 3. Read session JSONL messages incrementally (read-only)
    let sessions = session_store.list_sessions()?;
    for session in &sessions {
        let updated_str = session.updated_at.to_rfc3339();
        let prev = cursor.sessions.get(&session.id);
        if let Some(p) = prev {
            if p.updated_at == updated_str && p.message_count == session.message_count {
                continue;
            }
        }

        if !session.jsonl_path.exists() {
            continue;
        }

        let start_line = prev.map(|p| p.lines_read).unwrap_or(0);
        let (new_messages, total_lines) = read_jsonl_messages_since(&session.jsonl_path, start_line)?;

        let s_scope = space_scope(&session.space_id);
        for msg in new_messages {
            let Some((text, weight)) = extract_message_text_and_weight(&msg) else {
                continue;
            };
            let doc = ExtractionDocument {
                text,
                timestamp: msg.created_at,
                source_kind: SourceKind::Message,
                weight,
            };
            scoped_docs
                .entry(s_scope.clone())
                .or_default()
                .push(doc.clone());
            scoped_docs
                .entry(GLOBAL_SCOPE.to_string())
                .or_default()
                .push(doc);
            new_doc_count += 1;
        }

        cursor.sessions.insert(
            session.id.clone(),
            SessionCursor {
                lines_read: total_lines,
                message_count: session.message_count,
                updated_at: updated_str,
            },
        );
    }

    // If nothing changed and we've already completed at least one pass, skip DB write.
    if new_doc_count == 0 && state.updated_at.is_some() && cursor == state.cursor {
        return Ok(state);
    }

    let mut deltas = Vec::new();
    for (scope, docs) in &scoped_docs {
        let extracted = extractor.extract_batch(docs);
        for term in extracted {
            deltas.push(TermDelta {
                scope: scope.clone(),
                norm_term: term.norm_term,
                display_term: term.display_term,
                tf_delta: term.tf,
                df_delta: term.df,
                shape_boost: term.shape_boost,
                pmi_boost: term.pmi_boost,
                last_seen_at: term.last_seen_at,
                source_kind: term.source_kind.as_str(),
            });
        }
    }

    lexicon_store.apply_incremental_batch(
        extractor.version(),
        new_doc_count,
        &deltas,
        &cursor,
        now,
    )
}

/// Reads new `SessionEntry::Message` rows from a session JSONL file starting at `start_line`.
/// If the file was truncated/rewritten to fewer lines than `start_line`, starts from line 0.
fn read_jsonl_messages_since(
    path: &std::path::Path,
    start_line: usize,
) -> Result<(Vec<Message>, usize)> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut all_lines = Vec::new();
    for line in reader.lines() {
        all_lines.push(line?);
    }
    let total_lines = all_lines.len();
    let offset = if total_lines < start_line { 0 } else { start_line };

    let mut messages = Vec::new();
    for line in &all_lines[offset..] {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(SessionEntry::Message { message }) = serde_json::from_str::<SessionEntry>(trimmed)
        {
            messages.push(message);
        }
    }
    Ok((messages, total_lines))
}

fn extract_message_text_and_weight(msg: &Message) -> Option<(String, f64)> {
    // Skip raw tool results, synthetic compaction summaries, and system inbox dumps.
    if msg.role == Role::Tool || msg.role == Role::System {
        return None;
    }
    if matches!(
        msg.origin.as_deref(),
        Some(MESSAGE_ORIGIN_COMPACTION) | Some(MESSAGE_ORIGIN_SYSTEM_INBOX)
    ) {
        return None;
    }

    let mut text = String::new();
    for block in &msg.content {
        if let ContentBlock::Text { text: t } = block {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(t);
        }
    }
    if text.trim().is_empty() {
        return None;
    }

    let weight = match msg.role {
        Role::User => 1.5,
        Role::Assistant => 0.8,
        _ => 0.5,
    };
    Some((text, weight))
}

/// Query parameters for building a dynamic lexicon snapshot.
#[derive(Debug, Clone)]
pub struct LexiconQuery {
    pub space_id: Option<String>,
    pub session_id: Option<String>,
    pub max_hotwords: usize,
    pub max_terms: usize,
}

impl Default for LexiconQuery {
    fn default() -> Self {
        Self {
            space_id: None,
            session_id: None,
            max_hotwords: DEFAULT_MAX_HOTWORDS,
            max_terms: DEFAULT_MAX_TERMS,
        }
    }
}

/// Builds the response for `GET /api/v1/voice/lexicon`.
///
/// When disabled, returns `{enabled: false, hotwords: [], terms: [], confusions: []}`.
/// When enabled, blends dynamic top-N hotwords from:
/// 1. Recent messages in `session_id` (highest weight)
/// 2. `space_id` top terms / issue titles (medium-high weight)
/// 3. Global top terms (base weight)
/// 4. User-corrected confusion `intended` targets (boosted)
pub fn build_lexicon_response(
    session_store: &SessionStore,
    lexicon_store: &VoiceLexiconStore,
    extractor: &dyn LexiconExtractor,
    query: &LexiconQuery,
) -> Result<VoiceLexiconResponse> {
    let state = lexicon_store.get_state()?;
    if !state.enabled {
        return Ok(VoiceLexiconResponse::new(
            false,
            None,
            0,
            0,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ));
    }

    let max_hotwords = query.max_hotwords.min(MAX_ALLOWED_HOTWORDS);
    let max_terms = query.max_terms.min(MAX_ALLOWED_TERMS);
    let session_id = query
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Infer space_id from session_id if caller omitted space_id.
    let inferred_space_id = match (
        query.space_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        session_id,
    ) {
        (Some(sid), _) => Some(sid.to_string()),
        (None, Some(sess_id)) => session_store
            .get_session(sess_id)?
            .map(|meta| meta.space_id),
        (None, None) => None,
    };

    let (term_count, confusion_count) = lexicon_store.counts()?;
    let now = Utc::now();

    // Fetch space & global candidates from SQLite.
    let candidate_limit = max_terms.max(max_hotwords).max(64);
    let space_terms = match inferred_space_id.as_deref() {
        Some(sid) => lexicon_store.list_top_terms(&space_scope(sid), candidate_limit)?,
        None => Vec::new(),
    };
    let global_terms = lexicon_store.list_top_terms(GLOBAL_SCOPE, candidate_limit)?;
    let stored_confusions = lexicon_store.list_confusions(inferred_space_id.as_deref(), 500)?;

    // Extract fresh terms from the tail of `session_id` (if provided) for highest-weight biasing.
    let mut session_extracted = Vec::new();
    if let Some(sess_id) = session_id {
        if let Ok(messages) = session_store.load_messages(sess_id) {
            let start = messages.len().saturating_sub(RECENT_SESSION_MESSAGES_WINDOW);
            let recent_docs: Vec<ExtractionDocument> = messages[start..]
                .iter()
                .filter_map(|m| {
                    extract_message_text_and_weight(m).map(|(text, weight)| ExtractionDocument {
                        text,
                        timestamp: m.created_at,
                        source_kind: SourceKind::Message,
                        weight,
                    })
                })
                .collect();
            if !recent_docs.is_empty() {
                session_extracted = extractor.extract_batch(&recent_docs);
            }
        }
    }

    // 1. Blend hotword scores across session + space + global + confusion targets.
    struct HotwordCandidate {
        display: String,
        score: f64,
    }
    let mut hotword_map: HashMap<String, HotwordCandidate> = HashMap::new();

    let mut add_hotword = |norm: String, display: String, score: f64| {
        if norm.is_empty() || score <= 0.0 {
            return;
        }
        hotword_map
            .entry(norm)
            .and_modify(|e| {
                e.score += score;
                if display.len() > e.display.len()
                    || display.chars().any(|c| c.is_ascii_uppercase())
                        && !e.display.chars().any(|c| c.is_ascii_uppercase())
                {
                    e.display = display.clone();
                }
            })
            .or_insert(HotwordCandidate { display, score });
    };

    let session_doc_count = RECENT_SESSION_MESSAGES_WINDOW.max(1) as u64;
    for t in &session_extracted {
        let base_score = compute_term_score(
            t.tf,
            t.df,
            session_doc_count,
            t.shape_boost,
            t.pmi_boost,
            &t.last_seen_at.to_rfc3339(),
            now,
        );
        add_hotword(
            t.norm_term.clone(),
            t.display_term.clone(),
            base_score * SESSION_HOTWORD_WEIGHT,
        );
    }
    for t in &space_terms {
        add_hotword(
            t.norm_term.clone(),
            t.display_term.clone(),
            t.score * SPACE_HOTWORD_WEIGHT,
        );
    }
    for t in &global_terms {
        add_hotword(
            t.norm_term.clone(),
            t.display_term.clone(),
            t.score * GLOBAL_HOTWORD_WEIGHT,
        );
    }
    for c in &stored_confusions {
        let boost = 2.0 * (1.0 + (c.count as f64).ln_1p());
        add_hotword(c.intended.to_lowercase(), c.intended.clone(), boost);
    }

    let mut hotword_ranked: Vec<(String, HotwordCandidate)> = hotword_map.into_iter().collect();
    hotword_ranked.sort_by(|a, b| {
        b.1.score
            .total_cmp(&a.1.score)
            .then_with(|| a.0.cmp(&b.0))
    });
    let hotwords: Vec<String> = hotword_ranked
        .into_iter()
        .take(max_hotwords)
        .map(|(_, cand)| cand.display)
        .collect();

    // 2. Merge ranked terms (`session` / `space` / `global`) up to `max_terms`.
    struct TermCandidate {
        display: String,
        score: f64,
        scope: &'static str,
    }
    let mut term_map: HashMap<String, TermCandidate> = HashMap::new();

    for t in &global_terms {
        term_map.insert(
            t.norm_term.clone(),
            TermCandidate {
                display: t.display_term.clone(),
                score: t.score,
                scope: "global",
            },
        );
    }
    for t in &space_terms {
        term_map
            .entry(t.norm_term.clone())
            .and_modify(|e| {
                if t.score >= e.score {
                    e.score = t.score;
                    e.display = t.display_term.clone();
                }
                e.scope = "space";
            })
            .or_insert_with(|| TermCandidate {
                display: t.display_term.clone(),
                score: t.score,
                scope: "space",
            });
    }
    for t in &session_extracted {
        let s_score = compute_term_score(
            t.tf,
            t.df,
            session_doc_count,
            t.shape_boost,
            t.pmi_boost,
            &t.last_seen_at.to_rfc3339(),
            now,
        ) * 1.5;
        term_map
            .entry(t.norm_term.clone())
            .and_modify(|e| {
                if s_score > e.score {
                    e.score = s_score;
                    e.display = t.display_term.clone();
                    e.scope = "session";
                }
            })
            .or_insert_with(|| TermCandidate {
                display: t.display_term.clone(),
                score: s_score,
                scope: "session",
            });
    }

    let mut term_ranked: Vec<(String, TermCandidate)> = term_map.into_iter().collect();
    term_ranked.sort_by(|a, b| {
        b.1.score
            .total_cmp(&a.1.score)
            .then_with(|| a.0.cmp(&b.0))
    });
    let terms: Vec<VoiceLexiconTerm> = term_ranked
        .into_iter()
        .take(max_terms)
        .map(|(_, c)| VoiceLexiconTerm::new(c.display, c.score, c.scope.to_string()))
        .collect();

    let confusions: Vec<VoiceConfusion> = stored_confusions
        .into_iter()
        .map(|c| VoiceConfusion::new(c.heard, c.intended, c.count))
        .collect();

    Ok(VoiceLexiconResponse::new(
        true,
        state.updated_at,
        term_count,
        confusion_count,
        hotwords,
        terms,
        confusions,
    ))
}
