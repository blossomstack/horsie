use jarvis_core::IssueStatus;
use std::cmp::Reverse;

/// Maximum number of issue suggestions shown in the composer autocomplete popup.
pub const MAX_AUTOCOMPLETE_RESULTS: usize = 8;

/// An active `#...` issue-reference token detected immediately before the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueAutocompleteTrigger {
    /// UTF-8 byte offset of the leading `#`.
    pub start: usize,
    /// UTF-8 byte offset of the cursor (end of the query token).
    pub end: usize,
    /// Text after `#` up to the cursor (may be empty right after typing `#`).
    pub query: String,
}

/// Candidate issue surfaced in the `#` autocomplete popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueAutocompleteCandidate {
    pub issue_id: String,
    pub space_id: String,
    pub space_name: String,
    pub number: i64,
    pub title: String,
    pub status: IssueStatus,
    /// RFC3339 timestamp string used for recency tie-breaking.
    pub updated_at: String,
}

impl IssueAutocompleteCandidate {
    /// Canonical issue reference format: `#<Space>/<N>`.
    pub fn canonical_ref(&self) -> String {
        format!("#{}/{}", self.space_name, self.number)
    }

    /// Replacement string inserted when accepting this candidate (`#<Space>/<N> `).
    pub fn insertion_text(&self) -> String {
        format!("#{}/{} ", self.space_name, self.number)
    }
}

/// Detect whether the cursor is currently inside an active `#...` issue reference token.
///
/// Triggers only when `#` appears at the start of the input or immediately after
/// whitespace, `(`, or `[` — never mid-word (`foo#bar`), inside URLs
/// (`https://example.com/#sec`), or on Markdown headings (`##`).
pub fn detect_issue_autocomplete_trigger(
    text: &str,
    cursor_byte: usize,
) -> Option<IssueAutocompleteTrigger> {
    let mut end = cursor_byte.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }

    let before = &text[..end];
    for (idx, ch) in before.char_indices().rev() {
        if ch == '#' {
            let prev = before[..idx].chars().next_back();
            let valid_boundary = match prev {
                None => true,
                Some(p) => p.is_whitespace() || p == '(' || p == '[',
            };
            if !valid_boundary {
                return None;
            }
            return Some(IssueAutocompleteTrigger {
                start: idx,
                end,
                query: before[idx + 1..].to_string(),
            });
        }

        if ch.is_whitespace() || matches!(ch, '(' | '[' | ')' | ']' | '{' | '}') {
            return None;
        }
    }

    None
}

/// Returns `true` when every character of `needle` appears in `haystack` in order.
fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut hay_chars = haystack.chars();
    for nc in needle.chars() {
        if !hay_chars.any(|hc| hc == nc) {
            return false;
        }
    }
    true
}

/// Filter and rank issue candidates for the given `#` query.
///
/// Supports:
/// - `#` (empty query): open/recent issues, prioritizing the active space first.
/// - `#Jar` / `#Jarvis/`: filter by space name prefix/substring.
/// - `#51` / `#Jarvis/51`: filter by issue number (exact > prefix > substring).
/// - `#login` / `#Jarvis/login`: filter by title substring / fuzzy subsequence.
pub fn filter_and_rank_issue_candidates(
    candidates: &[IssueAutocompleteCandidate],
    query: &str,
    active_space_id: &str,
    limit: usize,
) -> Vec<IssueAutocompleteCandidate> {
    if limit == 0 || candidates.is_empty() {
        return Vec::new();
    }

    let q_lower = query.trim().to_lowercase();
    let mut scored: Vec<((u8, u8, u8, u8, Reverse<&str>, Reverse<i64>, &str), usize)> = Vec::new();

    for (idx, c) in candidates.iter().enumerate() {
        let is_other_space: u8 = if c.space_id == active_space_id { 0 } else { 1 };
        let is_done: u8 = if c.status == IssueStatus::Done { 1 } else { 0 };
        let space_lower = c.space_name.to_lowercase();
        let title_lower = c.title.to_lowercase();
        let num_str = c.number.to_string();

        let (primary_tier, secondary_tier) = if q_lower.is_empty() {
            (0u8, 0u8)
        } else if let Some((space_q, rest_q)) = q_lower.split_once('/') {
            let space_tier = if space_q.is_empty() {
                1u8
            } else if space_lower == space_q {
                0u8
            } else if space_lower.starts_with(space_q) {
                1u8
            } else if space_lower.contains(space_q) {
                2u8
            } else {
                continue;
            };

            let rest_tier = if rest_q.is_empty() {
                0u8
            } else if num_str == rest_q {
                0u8
            } else if num_str.starts_with(rest_q) {
                1u8
            } else if num_str.contains(rest_q) {
                2u8
            } else if title_lower.starts_with(rest_q) {
                3u8
            } else if title_lower.contains(rest_q) {
                4u8
            } else if rest_q.chars().count() >= 2 && is_subsequence(rest_q, &title_lower) {
                5u8
            } else {
                continue;
            };

            (space_tier, rest_tier)
        } else {
            let tier = if num_str == q_lower {
                0u8
            } else if num_str.starts_with(&q_lower) {
                1u8
            } else if space_lower == q_lower {
                2u8
            } else if space_lower.starts_with(&q_lower) {
                3u8
            } else if title_lower.starts_with(&q_lower) {
                4u8
            } else if title_lower.contains(&q_lower) {
                5u8
            } else if num_str.contains(&q_lower) {
                6u8
            } else if space_lower.contains(&q_lower) {
                7u8
            } else if q_lower.chars().count() >= 2
                && is_subsequence(&q_lower, &format!("{space_lower}/{num_str} {title_lower}"))
            {
                8u8
            } else {
                continue;
            };

            (tier, 0u8)
        };

        scored.push((
            (
                primary_tier,
                secondary_tier,
                is_other_space,
                is_done,
                Reverse(c.updated_at.as_str()),
                Reverse(c.number),
                c.space_name.as_str(),
            ),
            idx,
        ));
    }

    scored.sort_by(|a, b| a.0.cmp(&b.0));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, idx)| candidates[idx].clone())
        .collect()
}

/// Replace the active `#...` trigger range in `text` with `#<Space>/<N> `.
///
/// Returns `(new_text, new_cursor_byte_offset)`.
#[allow(dead_code)]
pub fn apply_issue_autocomplete(
    text: &str,
    trigger: &IssueAutocompleteTrigger,
    candidate: &IssueAutocompleteCandidate,
) -> (String, usize) {
    let replacement = candidate.insertion_text();
    let start = trigger.start.min(text.len());
    let end = trigger.end.min(text.len()).max(start);

    let mut out = String::with_capacity(text.len() - (end - start) + replacement.len());
    out.push_str(&text[..start]);
    out.push_str(&replacement);
    let new_cursor = out.len();
    out.push_str(&text[end..]);
    (out, new_cursor)
}

/// Truncate an issue title cleanly on character boundaries for compact popup rows.
pub fn truncate_issue_title(title: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = title.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut trimmed: String = prefix.chars().take(max_chars.saturating_sub(1)).collect();
        trimmed.push('…');
        trimmed
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_candidate(
        space_id: &str,
        space_name: &str,
        number: i64,
        title: &str,
        status: IssueStatus,
        updated_at: &str,
    ) -> IssueAutocompleteCandidate {
        IssueAutocompleteCandidate {
            issue_id: format!("{space_id}-{number}"),
            space_id: space_id.to_string(),
            space_name: space_name.to_string(),
            number,
            title: title.to_string(),
            status,
            updated_at: updated_at.to_string(),
        }
    }

    fn sample_pool() -> Vec<IssueAutocompleteCandidate> {
        vec![
            sample_candidate(
                "sp-jarvis",
                "Jarvis",
                51,
                "Add autocompletion for issue references",
                IssueStatus::Todo,
                "2026-12-20T10:00:00Z",
            ),
            sample_candidate(
                "sp-jarvis",
                "Jarvis",
                50,
                "Fix login redirect loop",
                IssueStatus::InProgress,
                "2026-12-21T10:00:00Z",
            ),
            sample_candidate(
                "sp-jarvis",
                "Jarvis",
                510,
                "Done cleanup task",
                IssueStatus::Done,
                "2026-12-22T10:00:00Z",
            ),
            sample_candidate(
                "sp-other",
                "Backend",
                51,
                "Database migration for login tokens",
                IssueStatus::Review,
                "2026-12-23T10:00:00Z",
            ),
            sample_candidate(
                "sp-other",
                "Backend",
                12,
                "Add healthcheck endpoint",
                IssueStatus::Todo,
                "2026-12-19T10:00:00Z",
            ),
        ]
    }

    // ---- Trigger detection tests ----

    #[test]
    fn trigger_at_start_of_input() {
        let t = detect_issue_autocomplete_trigger("#", 1).unwrap();
        assert_eq!(t.start, 0);
        assert_eq!(t.end, 1);
        assert_eq!(t.query, "");

        let t = detect_issue_autocomplete_trigger("#Jarvis/51", 10).unwrap();
        assert_eq!(t.start, 0);
        assert_eq!(t.end, 10);
        assert_eq!(t.query, "Jarvis/51");
    }

    #[test]
    fn trigger_after_whitespace_and_open_brackets() {
        let s = "Please check #51";
        let t = detect_issue_autocomplete_trigger(s, s.len()).unwrap();
        assert_eq!(t.start, 13);
        assert_eq!(t.end, 16);
        assert_eq!(t.query, "51");

        let s2 = "See (#Jar";
        let t2 = detect_issue_autocomplete_trigger(s2, s2.len()).unwrap();
        assert_eq!(t2.start, 5);
        assert_eq!(t2.end, 9);
        assert_eq!(t2.query, "Jar");

        let s3 = "Ref [#login";
        let t3 = detect_issue_autocomplete_trigger(s3, s3.len()).unwrap();
        assert_eq!(t3.start, 5);
        assert_eq!(t3.end, 11);
        assert_eq!(t3.query, "login");

        let s4 = "Line 1\n#Jarvis/";
        let t4 = detect_issue_autocomplete_trigger(s4, s4.len()).unwrap();
        assert_eq!(t4.start, 7);
        assert_eq!(t4.end, 15);
        assert_eq!(t4.query, "Jarvis/");
    }

    #[test]
    fn non_triggers_rejected() {
        // Mid-word
        assert!(detect_issue_autocomplete_trigger("foo#bar", 7).is_none());
        // URLs with fragment
        assert!(detect_issue_autocomplete_trigger("https://example.com#section", 27).is_none());
        assert!(detect_issue_autocomplete_trigger("https://example.com/#section", 28).is_none());
        // Markdown H2 heading
        assert!(detect_issue_autocomplete_trigger("##heading", 9).is_none());
        assert!(detect_issue_autocomplete_trigger("##", 2).is_none());
        // Space after #
        assert!(detect_issue_autocomplete_trigger("# heading", 9).is_none());
        // Closed paren after ref
        assert!(detect_issue_autocomplete_trigger("(#Jarvis/51)", 12).is_none());
        // No hash at all
        assert!(detect_issue_autocomplete_trigger("hello world", 11).is_none());
    }

    #[test]
    fn trigger_with_utf8_and_mid_sentence_cursor() {
        let s = "修复 #Jar 明天";
        let cursor = "修复 #Jar".len();
        let t = detect_issue_autocomplete_trigger(s, cursor).unwrap();
        assert_eq!(&s[t.start..t.end], "#Jar");
        assert_eq!(t.query, "Jar");
    }

    // ---- Ranking & filtering tests ----

    #[test]
    fn empty_query_prioritizes_active_space_open_issues_first() {
        let pool = sample_pool();
        let res = filter_and_rank_issue_candidates(&pool, "", "sp-jarvis", 8);
        let refs: Vec<String> = res.iter().map(|c| c.canonical_ref()).collect();
        // Active space open issues (by recency: #50 then #51), then active space Done (#510),
        // then other spaces open (#Backend/51 then #Backend/12).
        assert_eq!(
            refs,
            vec![
                "#Jarvis/50",
                "#Jarvis/51",
                "#Jarvis/510",
                "#Backend/51",
                "#Backend/12",
            ]
        );
    }

    #[test]
    fn number_query_ranks_exact_active_space_first() {
        let pool = sample_pool();
        let res = filter_and_rank_issue_candidates(&pool, "51", "sp-jarvis", 8);
        let refs: Vec<String> = res.iter().map(|c| c.canonical_ref()).collect();
        // Exact #Jarvis/51 first, then exact #Backend/51, then prefix #Jarvis/510.
        assert_eq!(refs, vec!["#Jarvis/51", "#Backend/51", "#Jarvis/510"]);
    }

    #[test]
    fn space_prefix_and_slash_queries_filter_by_space() {
        let pool = sample_pool();
        let res = filter_and_rank_issue_candidates(&pool, "Jar", "sp-jarvis", 8);
        assert!(res.iter().all(|c| c.space_name == "Jarvis"));
        assert_eq!(res.len(), 3);

        let res_slash = filter_and_rank_issue_candidates(&pool, "Backend/", "sp-jarvis", 8);
        let refs: Vec<String> = res_slash.iter().map(|c| c.canonical_ref()).collect();
        assert_eq!(refs, vec!["#Backend/51", "#Backend/12"]);

        let res_exact = filter_and_rank_issue_candidates(&pool, "Jarvis/51", "sp-jarvis", 8);
        let refs: Vec<String> = res_exact.iter().map(|c| c.canonical_ref()).collect();
        assert_eq!(refs, vec!["#Jarvis/51", "#Jarvis/510"]);
    }

    #[test]
    fn title_and_space_title_queries_match_case_insensitively() {
        let pool = sample_pool();
        let res = filter_and_rank_issue_candidates(&pool, "LOGIN", "sp-jarvis", 8);
        let refs: Vec<String> = res.iter().map(|c| c.canonical_ref()).collect();
        // Active space match first, then other space
        assert_eq!(refs, vec!["#Jarvis/50", "#Backend/51"]);

        let res_scoped = filter_and_rank_issue_candidates(&pool, "Backend/login", "sp-jarvis", 8);
        let refs: Vec<String> = res_scoped.iter().map(|c| c.canonical_ref()).collect();
        assert_eq!(refs, vec!["#Backend/51"]);
    }

    #[test]
    fn limit_is_respected() {
        let pool = sample_pool();
        let res = filter_and_rank_issue_candidates(&pool, "", "sp-jarvis", 2);
        assert_eq!(res.len(), 2);
    }

    // ---- Token replacement tests ----

    #[test]
    fn apply_replacement_inserts_canonical_ref_with_trailing_space() {
        let pool = sample_pool();
        let c = &pool[0]; // #Jarvis/51

        let text = "Working on #51";
        let trig = detect_issue_autocomplete_trigger(text, text.len()).unwrap();
        let (next, cursor) = apply_issue_autocomplete(text, &trig, c);
        assert_eq!(next, "Working on #Jarvis/51 ");
        assert_eq!(cursor, next.len());

        // Mid-sentence replacement preserves suffix
        let mid = "See (#Jar) for details";
        let trig_mid = detect_issue_autocomplete_trigger(mid, 9).unwrap();
        let (next_mid, cursor_mid) = apply_issue_autocomplete(mid, &trig_mid, c);
        assert_eq!(next_mid, "See (#Jarvis/51 ) for details");
        assert_eq!(&next_mid[..cursor_mid], "See (#Jarvis/51 ");
    }

    #[test]
    fn truncate_title_handles_ascii_and_utf8() {
        assert_eq!(truncate_issue_title("Short", 10), "Short");
        assert_eq!(truncate_issue_title("Hello world!", 6), "Hello…");
        assert_eq!(truncate_issue_title("你好世界测试标题", 5), "你好世界…");
    }
}
