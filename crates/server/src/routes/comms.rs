use crate::convert::{to_api_comms_feed_item, to_api_inter_space_message};
use crate::error::{ApiResult, ServerError};
use crate::runtime::ServerState;
use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use ti_api::comms::{
    CommsFeedResponse, CommsSendDelivery, InterSpaceMessageListResponse, SendCommsMessageRequest,
    SendCommsMessageResponse,
};
use ti_core::{ContentBlock, SpaceMeta};
use ti_extensions::{CommsFeedItemRecord, DEFAULT_COMMS_LIST_LIMIT, ROOT_SPACE_ID};

#[derive(Debug, Deserialize, Default)]
pub struct ListCommsMessagesQuery {
    pub space_id: Option<String>,
    pub thread_id: Option<String>,
    pub limit: Option<usize>,
}

pub async fn list_comms_messages(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ListCommsMessagesQuery>,
) -> ApiResult<Json<InterSpaceMessageListResponse>> {
    let space_filter = query
        .space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let thread_filter = query
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = query.limit.unwrap_or(DEFAULT_COMMS_LIST_LIMIT);

    let records = state
        .store
        .list_inter_space_messages(space_filter, thread_filter, limit)?;

    let spaces: HashMap<String, (String, String)> = state
        .store
        .list_spaces()
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            let icon = state
                .store
                .get_space_bot(&s.id)
                .ok()
                .flatten()
                .map(|b| b.icon)
                .unwrap_or_default();
            (s.id, (s.name, icon))
        })
        .collect();

    let messages = records
        .iter()
        .map(|r| to_api_inter_space_message(r, &spaces))
        .collect();

    Ok(Json(InterSpaceMessageListResponse::new(messages)))
}

pub async fn list_comms_feed(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ListCommsMessagesQuery>,
) -> ApiResult<Json<CommsFeedResponse>> {
    let space_filter = query
        .space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let thread_filter = query
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = query.limit.unwrap_or(DEFAULT_COMMS_LIST_LIMIT);

    let records = state
        .store
        .list_comms_feed(space_filter, thread_filter, limit)?;
    let items = records.iter().map(to_api_comms_feed_item).collect();
    Ok(Json(CommsFeedResponse::new(items)))
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedCommsTargets {
    broadcast_all: bool,
    matched_space_ids: Vec<String>,
    stripped_body: String,
}

fn is_alias_boundary(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ':' | ',' | ';' | '!' | '?' | '.' | ')' | ']')
}

fn skip_mention_separator(mut rest: &str) -> &str {
    rest = rest.trim_start_matches(|c: char| matches!(c, ':' | ',' | ';'));
    rest.trim_start()
}

fn match_mention_at<'a>(
    after_at: &'a str,
    candidates: &[(&str, &'a str)],
) -> Option<(Option<&'a str>, usize)> {
    // Check @all first.
    let lower_prefix: String = after_at.chars().take(3).collect();
    if lower_prefix.eq_ignore_ascii_case("all") {
        let byte_len: usize = after_at.chars().take(3).map(char::len_utf8).sum();
        let tail = &after_at[byte_len..];
        if tail.is_empty() || tail.chars().next().is_some_and(is_alias_boundary) {
            return Some((None, byte_len));
        }
    }

    for &(name, space_id) in candidates {
        let name_chars = name.chars().count();
        if name_chars == 0 {
            continue;
        }
        let prefix_chars: String = after_at.chars().take(name_chars).collect();
        if prefix_chars.chars().count() == name_chars && prefix_chars.eq_ignore_ascii_case(name) {
            let byte_len: usize = after_at.chars().take(name_chars).map(char::len_utf8).sum();
            let tail = &after_at[byte_len..];
            if tail.is_empty() || tail.chars().next().is_some_and(is_alias_boundary) {
                return Some((Some(space_id), byte_len));
            }
        }
    }

    None
}

/// Parses all `@<alias>` / `@all` tokens anywhere in `message` (case-insensitive, longest space
/// name first, supporting `@Ti`, `@all`, and multi-word space names like `@My Space`).
/// Mentions are only recognized at start-of-string or when preceded by whitespace so emails like
/// `user@example.com` are never matched.
///
/// For the dispatched `stripped_body`:
/// - Leading `@<alias>` tokens (and separators) are stripped.
/// - Trailing standalone `@<alias>` tokens are stripped.
/// - Inline mentions inside a sentence are kept for readability, while `stripped_body` becomes
///   empty if the entire message consists only of mentions.
fn parse_mentions(message: &str, spaces: &[SpaceMeta]) -> ParsedCommsTargets {
    let mut candidates: Vec<(&str, &str)> = spaces
        .iter()
        .map(|s| (s.name.as_str(), s.id.as_str()))
        .collect();
    // Match longest alias first so "@My Space" beats "@My".
    candidates.sort_by(|a, b| b.0.chars().count().cmp(&a.0.chars().count()));

    let mut broadcast_all = false;
    let mut matched_space_ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // 1. Consume all leading @<alias> tokens (preserving exact separator stripping behavior).
    let mut rest = message.trim_start();
    while let Some(after_at) = rest.strip_prefix('@') {
        if let Some((target, byte_len)) = match_mention_at(after_at, &candidates) {
            match target {
                None => broadcast_all = true,
                Some(space_id) => {
                    if seen.insert(space_id.to_string()) {
                        matched_space_ids.push(space_id.to_string());
                    }
                }
            }
            rest = skip_mention_separator(&after_at[byte_len..]);
        } else {
            break;
        }
    }

    let body_without_leading = rest.trim();

    // 2. Scan the remaining text for inline/trailing mentions preceded by start or whitespace.
    let mut inline_spans: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0usize;
    let mut prev_ch: Option<char> = None;
    while idx < body_without_leading.len() {
        let ch = body_without_leading[idx..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if ch == '@' && prev_ch.is_none_or(char::is_whitespace) {
            let after_at = &body_without_leading[idx + ch_len..];
            if let Some((target, byte_len)) = match_mention_at(after_at, &candidates) {
                match target {
                    None => broadcast_all = true,
                    Some(space_id) => {
                        if seen.insert(space_id.to_string()) {
                            matched_space_ids.push(space_id.to_string());
                        }
                    }
                }
                let end = idx + ch_len + byte_len;
                inline_spans.push((idx, end));
                prev_ch = body_without_leading[..end].chars().last();
                idx = end;
                continue;
            }
        }
        prev_ch = Some(ch);
        idx += ch_len;
    }

    // 3. Reject as empty if there is no non-mention text left anywhere.
    let mut has_non_mention_text = false;
    let mut cursor = 0usize;
    for &(start, end) in &inline_spans {
        if !body_without_leading[cursor..start].trim().is_empty() {
            has_non_mention_text = true;
            break;
        }
        cursor = end;
    }
    if !has_non_mention_text && !body_without_leading[cursor..].trim().is_empty() {
        has_non_mention_text = true;
    }

    let stripped_body = if !has_non_mention_text {
        String::new()
    } else {
        // Strip trailing standalone matched mentions while keeping inline text clean.
        let mut end = body_without_leading.len();
        for &(span_start, span_end) in inline_spans.iter().rev() {
            if body_without_leading[span_end..end].trim().is_empty() {
                end = span_start;
            } else {
                break;
            }
        }
        body_without_leading[..end].trim().to_string()
    };

    ParsedCommsTargets {
        broadcast_all,
        matched_space_ids,
        stripped_body,
    }
}

fn resolve_single_alias(alias_raw: &str, spaces: &[SpaceMeta]) -> Result<Option<String>, String> {
    let trimmed = alias_raw.trim().trim_start_matches('@').trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return Ok(Some("__all__".to_string()));
    }
    if trimmed.eq_ignore_ascii_case("ti") {
        return Ok(Some(ROOT_SPACE_ID.to_string()));
    }
    if let Some(space) = spaces.iter().find(|s| s.name.eq_ignore_ascii_case(trimmed)) {
        return Ok(Some(space.id.clone()));
    }
    Err(format!("unknown target alias '@{trimmed}'"))
}

pub async fn send_comms_message(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<SendCommsMessageRequest>,
) -> ApiResult<(StatusCode, Json<SendCommsMessageResponse>)> {
    if state.is_draining() {
        return Err(ServerError::service_unavailable(
            "Server is draining for restart; new turns are temporarily rejected.",
        ));
    }

    let spaces = state.store.list_spaces()?;
    let space_by_id: HashMap<&str, &SpaceMeta> =
        spaces.iter().map(|s| (s.id.as_str(), s)).collect();

    let mut target_space_ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_unique = |id: &str| {
        if seen.insert(id.to_string()) {
            target_space_ids.push(id.to_string());
        }
    };

    let mut broadcast_all = req.broadcast_all.unwrap_or(false);

    // 1. Explicit single targetSpaceId
    if let Some(raw_id) = req
        .target_space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !space_by_id.contains_key(raw_id) {
            return Err(ServerError::bad_request(format!(
                "unknown target space id '{raw_id}'"
            )));
        }
        push_unique(raw_id);
    }

    // 2. Explicit targetSpaceIds
    if let Some(ids) = req.target_space_ids.as_ref() {
        for raw_id in ids {
            let trimmed = raw_id.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !space_by_id.contains_key(trimmed) {
                return Err(ServerError::bad_request(format!(
                    "unknown target space id '{trimmed}'"
                )));
            }
            push_unique(trimmed);
        }
    }

    // 3. Explicit targetAlias
    if let Some(alias) = req.target_alias.as_deref() {
        match resolve_single_alias(alias, &spaces).map_err(ServerError::bad_request)? {
            Some(ref s) if s == "__all__" => broadcast_all = true,
            Some(id) => push_unique(&id),
            None => {}
        }
    }

    // 4. @<alias> / @all tokens anywhere in message
    let parsed = parse_mentions(&req.message, &spaces);
    if parsed.broadcast_all {
        broadcast_all = true;
    }
    for sid in parsed.matched_space_ids {
        push_unique(&sid);
    }

    if broadcast_all {
        // Target Ti (__ti_root__) + all active spaces that have a maintainer bot.
        // `list_spaces()` returns root space first, then user spaces oldest first.
        for s in &spaces {
            if state.store.get_space_bot(&s.id).ok().flatten().is_some() {
                push_unique(&s.id);
            }
        }
    }

    if target_space_ids.is_empty() {
        return Err(ServerError::bad_request(
            "no valid target agent specified; use @Ti, @<SpaceName>, @all, targetSpaceId, targetSpaceIds, or targetAlias",
        ));
    }

    let body = parsed.stripped_body;
    if body.is_empty() {
        return Err(ServerError::bad_request("message body cannot be empty"));
    }

    let mut deliveries = Vec::with_capacity(target_space_ids.len());
    for space_id in target_space_ids {
        let Some(space) = space_by_id.get(space_id.as_str()).copied() else {
            return Err(ServerError::bad_request(format!(
                "unknown target space id '{space_id}'"
            )));
        };
        let bot = state
            .store
            .get_space_bot(&space.id)?
            .ok_or_else(|| {
                ServerError::bad_request(format!(
                    "space '{}' has no maintainer bot",
                    space.name
                ))
            })?;

        let (message_id, _queued, delivery_mode, created_at) = state
            .send_or_queue_content_message_with_origin(
                &bot.session_id,
                vec![ContentBlock::Text { text: body.clone() }],
                None,
                false,
                None,
                Some(ti_core::MESSAGE_ORIGIN_HUMAN),
            )
            .map_err(|e| ServerError::internal(e.to_string()))?;

        let feed_item = CommsFeedItemRecord {
            id: message_id,
            source_kind: "user_to_maintainer".to_string(),
            created_at: created_at.to_rfc3339(),
            sender_type: "user".to_string(),
            sender_name: "You".to_string(),
            sender_icon: None,
            sender_space_id: None,
            sender_space_name: None,
            recipient_alias: format!("@{}", space.name),
            recipient_space_id: Some(space.id.clone()),
            recipient_space_name: Some(space.name.clone()),
            recipient_session_id: Some(bot.session_id.clone()),
            recipient_session_title: None,
            subject: None,
            body: body.clone(),
            kind: None,
            thread_id: None,
            hop_count: None,
        };

        deliveries.push(CommsSendDelivery::new(
            bot.session_id,
            space.id.clone(),
            space.name.clone(),
            delivery_mode.as_str().to_string(),
            to_api_comms_feed_item(&feed_item),
        ));
    }

    Ok((
        StatusCode::ACCEPTED,
        Json(SendCommsMessageResponse::new(true, deliveries)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::path::PathBuf;

    fn make_space(id: &str, name: &str) -> SpaceMeta {
        SpaceMeta {
            id: id.to_string(),
            name: name.to_string(),
            created_at: Utc::now(),
            workspace_dir: PathBuf::from("/tmp"),
            default_target: None,
            default_thinking_level: None,
            computer_control_enabled: false,
            computer_control_allowed_apps: Vec::new(),
            tags: Vec::new(),
        }
    }

    #[test]
    fn parse_mentions_supports_leading_inline_trailing_dedup_multiword_all_and_skips_emails() {
        let spaces = vec![
            make_space(ROOT_SPACE_ID, "Ti"),
            make_space("s-infra", "Infra"),
            make_space("s-mkt", "Marketing"),
            make_space("s-my", "My"),
            make_space("s-myspace", "My Space"),
        ];

        assert_eq!(
            parse_mentions("@Infra check status", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-infra".into()],
                stripped_body: "check status".into(),
            }
        );

        // Multi-target with case-insensitive deduplication
        assert_eq!(
            parse_mentions("@infra @Marketing @INFRA: hello team", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-infra".into(), "s-mkt".into()],
                stripped_body: "hello team".into(),
            }
        );

        // Longest multi-word match wins over prefix space name
        assert_eq!(
            parse_mentions("@My Space status?", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-myspace".into()],
                stripped_body: "status?".into(),
            }
        );

        // @all broadcast
        assert_eq!(
            parse_mentions("@all status update", &spaces),
            ParsedCommsTargets {
                broadcast_all: true,
                matched_space_ids: vec![],
                stripped_body: "status update".into(),
            }
        );

        // @Ti root space
        assert_eq!(
            parse_mentions("@ti, what's up?", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec![ROOT_SPACE_ID.into()],
                stripped_body: "what's up?".into(),
            }
        );

        // Trailing mention stripped cleanly
        assert_eq!(
            parse_mentions("check status @Infra", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-infra".into()],
                stripped_body: "check status".into(),
            }
        );

        // Inline mentions preserved for readability and collected in order
        assert_eq!(
            parse_mentions("hey @Infra @Marketing status", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-infra".into(), "s-mkt".into()],
                stripped_body: "hey @Infra @Marketing status".into(),
            }
        );

        // Email address must NOT be matched as a mention
        assert_eq!(
            parse_mentions("email foo@bar.com", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec![],
                stripped_body: "email foo@bar.com".into(),
            }
        );
        assert_eq!(
            parse_mentions("email foo@Infra", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec![],
                stripped_body: "email foo@Infra".into(),
            }
        );

        // Only mentions -> empty body (caller rejects with 400)
        assert_eq!(
            parse_mentions("@Infra @Marketing", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec!["s-infra".into(), "s-mkt".into()],
                stripped_body: "".into(),
            }
        );

        // Unknown alias stops leading parse and leaves text intact
        assert_eq!(
            parse_mentions("@Unknown hello", &spaces),
            ParsedCommsTargets {
                broadcast_all: false,
                matched_space_ids: vec![],
                stripped_body: "@Unknown hello".into(),
            }
        );
    }
}
