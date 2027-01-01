use horsie_core::{IssueLabel, IssueMeta, IssueStatus};

/// Open vs. closed issue state used by `is:open` / `is:closed` / `is:done`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsState {
    Open,
    Closed,
}

impl IsState {
    fn matches(self, status: IssueStatus) -> bool {
        match self {
            Self::Open => status != IssueStatus::Done,
            Self::Closed => status == IssueStatus::Done,
        }
    }
}

/// Parsed representation of a GitHub-style Kanban search & filter query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedIssueQuery {
    pub include_is: Vec<IsState>,
    pub exclude_is: Vec<IsState>,
    pub include_statuses: Vec<IssueStatus>,
    pub exclude_statuses: Vec<IssueStatus>,
    pub include_labels: Vec<String>,
    pub exclude_labels: Vec<String>,
    pub require_no_label: bool,
    pub require_has_label: bool,
    pub issue_numbers: Vec<i64>,
    pub text_terms: Vec<String>,
}

impl ParsedIssueQuery {
    /// Returns `true` when the query imposes no filtering constraints.
    pub fn is_empty(&self) -> bool {
        self.include_is.is_empty()
            && self.exclude_is.is_empty()
            && self.include_statuses.is_empty()
            && self.exclude_statuses.is_empty()
            && self.include_labels.is_empty()
            && self.exclude_labels.is_empty()
            && !self.require_no_label
            && !self.require_has_label
            && self.issue_numbers.is_empty()
            && self.text_terms.is_empty()
    }

    /// Returns `true` when `is:open` is active in this query.
    pub fn has_is_open(&self) -> bool {
        self.include_is.contains(&IsState::Open) && !self.exclude_is.contains(&IsState::Open)
    }

    /// Returns `true` if `issue` satisfies all constraints in this parsed query.
    pub fn matches(&self, issue: &IssueMeta) -> bool {
        if self.is_empty() {
            return true;
        }

        for state in &self.include_is {
            if !state.matches(issue.status) {
                return false;
            }
        }
        for state in &self.exclude_is {
            if state.matches(issue.status) {
                return false;
            }
        }

        if !self.include_statuses.is_empty() && !self.include_statuses.contains(&issue.status) {
            return false;
        }
        if self.exclude_statuses.contains(&issue.status) {
            return false;
        }

        if self.require_no_label && !issue.labels.is_empty() {
            return false;
        }
        if self.require_has_label && issue.labels.is_empty() {
            return false;
        }

        for lbl in &self.include_labels {
            if !issue.has_label(lbl) {
                return false;
            }
        }
        for lbl in &self.exclude_labels {
            if issue.has_label(lbl) {
                return false;
            }
        }

        if !self.issue_numbers.is_empty() && !self.issue_numbers.contains(&issue.number) {
            return false;
        }

        if !self.text_terms.is_empty() {
            let title_lower = issue.title.to_lowercase();
            let desc_lower = issue.description.to_lowercase();
            let number_str = format!("#{}", issue.number);
            let label_lowers: Vec<String> = issue
                .labels
                .iter()
                .map(|l| l.name.to_lowercase())
                .collect();

            for term in &self.text_terms {
                let hit = title_lower.contains(term)
                    || desc_lower.contains(term)
                    || number_str.contains(term)
                    || label_lowers.iter().any(|l| l.contains(term));
                if !hit {
                    return false;
                }
            }
        }

        true
    }
}

#[derive(Debug, Clone, Copy)]
struct TokenSpan<'a> {
    start: usize,
    end: usize,
    raw: &'a str,
}

/// Split `input` into whitespace-delimited token spans, keeping `"quoted"` segments intact
/// (both standalone `"foo bar"` and qualifier values like `label:"good first issue"`).
fn tokenize_spans(input: &str) -> Vec<TokenSpan<'_>> {
    let mut tokens = Vec::new();
    let mut iter = input.char_indices().peekable();

    while let Some(&(start, ch)) = iter.peek() {
        if ch.is_whitespace() {
            iter.next();
            continue;
        }

        let mut in_quotes = false;
        let mut end = start;
        while let Some(&(idx, c)) = iter.peek() {
            if c == '"' {
                in_quotes = !in_quotes;
                end = idx + c.len_utf8();
                iter.next();
            } else if c.is_whitespace() && !in_quotes {
                break;
            } else {
                end = idx + c.len_utf8();
                iter.next();
            }
        }

        tokens.push(TokenSpan {
            start,
            end,
            raw: &input[start..end],
        });
    }

    tokens
}

fn unquote(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix('"') {
        rest.strip_suffix('"').unwrap_or(rest)
    } else {
        raw
    }
}

fn parse_status_value(val: &str) -> Option<IssueStatus> {
    match val.trim().to_ascii_lowercase().as_str() {
        "todo" => Some(IssueStatus::Todo),
        "in_progress" | "in-progress" | "inprogress" | "in progress" => {
            Some(IssueStatus::InProgress)
        }
        "review" => Some(IssueStatus::Review),
        "done" => Some(IssueStatus::Done),
        _ => None,
    }
}

fn parse_is_value(val: &str) -> Option<IsState> {
    match val.trim().to_ascii_lowercase().as_str() {
        "open" => Some(IsState::Open),
        "closed" | "done" => Some(IsState::Closed),
        _ => None,
    }
}

fn push_unique<T: PartialEq>(vec: &mut Vec<T>, item: T) {
    if !vec.contains(&item) {
        vec.push(item);
    }
}

/// Parse a GitHub-style Kanban issue query string.
///
/// Supported syntax:
/// - `is:open` (`Todo`, `InProgress`, `Review`), `is:closed` / `is:done` (`Done`), `-is:...`
/// - `status:todo`, `status:in_progress` (also `in-progress`, `inprogress`, `"in progress"`),
///   `status:review`, `status:done`, `-status:...` (multiple positive `status:` OR together)
/// - `label:<name>`, `label:"multi word"`, `-label:<name>` (multiple positive `label:` AND together)
/// - `no:label` (and `-no:label`)
/// - `#<N>` exact issue number match
/// - Free-text words and `"quoted phrases"` matching title, description, `#number`, and label names (ANDed)
/// - Unknown qualifiers fall back gracefully to literal text; incomplete qualifiers while typing
///   (`label:`, `status:`, `label:"`, etc.) are ignored so they do not wipe the board prematurely.
pub fn parse_issue_query(input: &str) -> ParsedIssueQuery {
    let mut query = ParsedIssueQuery::default();

    for span in tokenize_spans(input) {
        let raw = span.raw;
        if raw.is_empty() {
            continue;
        }

        // Standalone quoted phrase: `"hello world"`
        if raw.starts_with('"') {
            let phrase = unquote(raw).trim();
            if !phrase.is_empty() {
                query.text_terms.push(phrase.to_lowercase());
            }
            continue;
        }

        // Exact issue number: `#123`
        if let Some(num_part) = raw.strip_prefix('#') {
            if !num_part.is_empty() && num_part.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(num) = num_part.parse::<i64>() {
                    push_unique(&mut query.issue_numbers, num);
                    continue;
                }
            }
        }

        // Qualifier: `[-]<key>:<value>`
        if let Some((raw_key, raw_val)) = raw.split_once(':') {
            let (negated, key) = match raw_key.strip_prefix('-') {
                Some(k) => (true, k),
                None => (false, raw_key),
            };
            let key_lower = key.to_ascii_lowercase();

            if matches!(key_lower.as_str(), "is" | "status" | "label" | "no") {
                let val = unquote(raw_val).trim();
                // Incomplete qualifier while typing (e.g. `label:`, `status:`, `label:"`) -> ignore.
                if val.is_empty() {
                    continue;
                }

                match key_lower.as_str() {
                    "is" => {
                        if let Some(st) = parse_is_value(val) {
                            if negated {
                                push_unique(&mut query.exclude_is, st);
                            } else {
                                push_unique(&mut query.include_is, st);
                            }
                            continue;
                        }
                    }
                    "status" => {
                        if let Some(st) = parse_status_value(val) {
                            if negated {
                                push_unique(&mut query.exclude_statuses, st);
                            } else {
                                push_unique(&mut query.include_statuses, st);
                            }
                            continue;
                        }
                    }
                    "label" => {
                        let lbl = val.to_lowercase();
                        if negated {
                            push_unique(&mut query.exclude_labels, lbl);
                        } else {
                            push_unique(&mut query.include_labels, lbl);
                        }
                        continue;
                    }
                    "no" => match val.to_ascii_lowercase().as_str() {
                        "label" | "labels" => {
                            if negated {
                                query.require_has_label = true;
                            } else {
                                query.require_no_label = true;
                            }
                            continue;
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }

            // Unknown qualifier or unrecognized qualifier value -> graceful literal fallback.
            let literal = format!("{raw_key}:{}", unquote(raw_val));
            if !literal.is_empty() {
                query.text_terms.push(literal.to_lowercase());
            }
            continue;
        }

        // Plain free-text word.
        query.text_terms.push(raw.to_lowercase());
    }

    query
}

/// Toggle `is:open` in a raw query string (for the quick `is:open` filter pill).
///
/// - If `is:open` is present, removes it.
/// - Otherwise removes any conflicting `is:closed` / `is:done` / `-is:open` and prepends `is:open`.
pub fn toggle_is_open_in_query(query: &str) -> String {
    let tokens = tokenize_spans(query);
    let has_is_open = tokens
        .iter()
        .any(|t| t.raw.eq_ignore_ascii_case("is:open"));

    let mut kept: Vec<&str> = Vec::with_capacity(tokens.len() + 1);
    if has_is_open {
        for t in &tokens {
            if !t.raw.eq_ignore_ascii_case("is:open") {
                kept.push(t.raw);
            }
        }
    } else {
        kept.push("is:open");
        for t in &tokens {
            if t.raw.eq_ignore_ascii_case("is:closed")
                || t.raw.eq_ignore_ascii_case("is:done")
                || t.raw.eq_ignore_ascii_case("-is:open")
            {
                continue;
            }
            kept.push(t.raw);
        }
    }

    kept.join(" ")
}

/// Format a label value for insertion in a query, quoting automatically if it contains whitespace.
pub fn format_label_value(name: &str) -> String {
    if name.chars().any(char::is_whitespace) {
        format!("\"{}\"", name.replace('"', ""))
    } else {
        name.to_string()
    }
}

/// Visual category of an autocomplete suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    Qualifier,
    Status,
    Label,
}

/// A single autocomplete suggestion for the Kanban filter input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuerySuggestion {
    /// Primary text displayed in the dropdown row.
    pub label: String,
    /// Secondary hint displayed on the right side of the dropdown row.
    pub description: String,
    /// Token text inserted when accepted.
    pub insert_text: String,
    /// If `true`, accepting adds a trailing space so the user can type the next token.
    /// If `false` (e.g. `label:` or `status:`), no space is added so value suggestions appear immediately.
    pub complete: bool,
    pub kind: SuggestionKind,
    /// Optional hex color (`#rrggbb`) for label suggestions.
    pub color: Option<String>,
}

fn clamp_cursor(query: &str, cursor: usize) -> usize {
    let mut c = cursor.min(query.len());
    while c > 0 && !query.is_char_boundary(c) {
        c -= 1;
    }
    c
}

/// Find the byte span `(start, end)` of the token containing `cursor`, or `(cursor, cursor)`
/// if `cursor` is in whitespace / at the end after a space.
fn active_token_span(query: &str, cursor: usize) -> (usize, usize) {
    let cursor = clamp_cursor(query, cursor);
    for span in tokenize_spans(query) {
        if span.start <= cursor && cursor <= span.end {
            return (span.start, span.end);
        }
    }
    (cursor, cursor)
}

fn base_qualifier_suggestions(include_negated_status: bool) -> Vec<QuerySuggestion> {
    let mut items = vec![
        QuerySuggestion {
            label: "is:open".to_string(),
            description: "Open issues (Todo, In Progress, Review)".to_string(),
            insert_text: "is:open".to_string(),
            complete: true,
            kind: SuggestionKind::Qualifier,
            color: None,
        },
        QuerySuggestion {
            label: "is:closed".to_string(),
            description: "Closed / Done issues".to_string(),
            insert_text: "is:closed".to_string(),
            complete: true,
            kind: SuggestionKind::Qualifier,
            color: None,
        },
        QuerySuggestion {
            label: "status:".to_string(),
            description: "Filter by lane status".to_string(),
            insert_text: "status:".to_string(),
            complete: false,
            kind: SuggestionKind::Qualifier,
            color: None,
        },
        QuerySuggestion {
            label: "label:".to_string(),
            description: "Filter by label".to_string(),
            insert_text: "label:".to_string(),
            complete: false,
            kind: SuggestionKind::Qualifier,
            color: None,
        },
        QuerySuggestion {
            label: "-label:".to_string(),
            description: "Exclude label".to_string(),
            insert_text: "-label:".to_string(),
            complete: false,
            kind: SuggestionKind::Qualifier,
            color: None,
        },
        QuerySuggestion {
            label: "no:label".to_string(),
            description: "Issues with no labels".to_string(),
            insert_text: "no:label".to_string(),
            complete: true,
            kind: SuggestionKind::Qualifier,
            color: None,
        },
    ];
    if include_negated_status {
        items.push(QuerySuggestion {
            label: "-status:".to_string(),
            description: "Exclude lane status".to_string(),
            insert_text: "-status:".to_string(),
            complete: false,
            kind: SuggestionKind::Qualifier,
            color: None,
        });
        items.push(QuerySuggestion {
            label: "-is:open".to_string(),
            description: "Exclude open issues".to_string(),
            insert_text: "-is:open".to_string(),
            complete: true,
            kind: SuggestionKind::Qualifier,
            color: None,
        });
        items.push(QuerySuggestion {
            label: "-is:closed".to_string(),
            description: "Exclude closed issues".to_string(),
            insert_text: "-is:closed".to_string(),
            complete: true,
            kind: SuggestionKind::Qualifier,
            color: None,
        });
    }
    items
}

/// Compute context-aware autocomplete suggestions for `query` at byte offset `cursor`.
pub fn autocomplete_suggestions(
    query: &str,
    cursor: usize,
    labels: &[IssueLabel],
) -> Vec<QuerySuggestion> {
    let cursor = clamp_cursor(query, cursor);
    let (start, _end) = active_token_span(query, cursor);
    let prefix = &query[start..cursor];

    if prefix.is_empty() {
        return base_qualifier_suggestions(false);
    }

    // Inside a qualifier value: `[-]<key>:<val_prefix>`
    if let Some((raw_key, raw_val)) = prefix.split_once(':') {
        let (negated, key) = match raw_key.strip_prefix('-') {
            Some(k) => (true, k),
            None => (false, raw_key),
        };
        let key_lower = key.to_ascii_lowercase();
        let neg = if negated { "-" } else { "" };
        let val_query = unquote(raw_val).to_lowercase();

        match key_lower.as_str() {
            "is" => {
                let candidates = [
                    ("open", "Open issues (Todo, In Progress, Review)"),
                    ("closed", "Closed / Done issues"),
                    ("done", "Done issues"),
                ];
                return candidates
                    .into_iter()
                    .filter(|(v, _)| val_query.is_empty() || v.starts_with(&val_query))
                    .map(|(v, desc)| {
                        let text = format!("{neg}is:{v}");
                        QuerySuggestion {
                            label: text.clone(),
                            description: desc.to_string(),
                            insert_text: text,
                            complete: true,
                            kind: SuggestionKind::Qualifier,
                            color: None,
                        }
                    })
                    .collect();
            }
            "status" => {
                let mut matched: Vec<(u8, IssueStatus)> = IssueStatus::all()
                    .into_iter()
                    .filter_map(|st| {
                        let s = st.as_str();
                        let lbl = st.label().to_lowercase();
                        if val_query.is_empty()
                            || s.starts_with(&val_query)
                            || lbl.starts_with(&val_query)
                        {
                            Some((0u8, st))
                        } else if s.contains(&val_query) || lbl.contains(&val_query) {
                            Some((1u8, st))
                        } else {
                            None
                        }
                    })
                    .collect();
                matched.sort_by_key(|(rank, _)| *rank);
                return matched
                    .into_iter()
                    .map(|(_, st)| {
                        let text = format!("{neg}status:{}", st.as_str());
                        QuerySuggestion {
                            label: text.clone(),
                            description: if negated {
                                format!("Exclude {}", st.label())
                            } else {
                                st.label().to_string()
                            },
                            insert_text: text,
                            complete: true,
                            kind: SuggestionKind::Status,
                            color: None,
                        }
                    })
                    .collect();
            }
            "label" => {
                let mut matched: Vec<(u8, &IssueLabel)> = labels
                    .iter()
                    .filter_map(|lbl| {
                        let lower = lbl.name.to_lowercase();
                        if val_query.is_empty() {
                            Some((0u8, lbl))
                        } else if lower.starts_with(&val_query) {
                            Some((0u8, lbl))
                        } else if lower.contains(&val_query) {
                            Some((1u8, lbl))
                        } else {
                            None
                        }
                    })
                    .collect();
                matched.sort_by(|a, b| {
                    a.0.cmp(&b.0)
                        .then_with(|| a.1.name.to_lowercase().cmp(&b.1.name.to_lowercase()))
                });

                return matched
                    .into_iter()
                    .map(|(_, lbl)| {
                        let formatted = format_label_value(&lbl.name);
                        let insert_text = format!("{neg}label:{formatted}");
                        let desc = if !lbl.description.trim().is_empty() {
                            lbl.description.clone()
                        } else if negated {
                            "Exclude label".to_string()
                        } else {
                            "Filter by label".to_string()
                        };
                        QuerySuggestion {
                            label: insert_text.clone(),
                            description: desc,
                            insert_text,
                            complete: true,
                            kind: SuggestionKind::Label,
                            color: Some(lbl.color.clone()),
                        }
                    })
                    .collect();
            }
            "no" => {
                if val_query.is_empty() || "label".starts_with(&val_query) {
                    let text = format!("{neg}no:label");
                    return vec![QuerySuggestion {
                        label: text.clone(),
                        description: if negated {
                            "Issues with at least one label".to_string()
                        } else {
                            "Issues with no labels".to_string()
                        },
                        insert_text: text,
                        complete: true,
                        kind: SuggestionKind::Qualifier,
                        color: None,
                    }];
                }
                return Vec::new();
            }
            _ => return Vec::new(),
        }
    }

    // Partial qualifier token without `:` yet (e.g. `la`, `st`, `is`, `-l`, `no`).
    let prefix_lower = prefix.to_lowercase();
    let include_neg = prefix_lower.starts_with('-');
    let mut matches: Vec<(u8, QuerySuggestion)> = base_qualifier_suggestions(include_neg)
        .into_iter()
        .filter_map(|s| {
            let lbl_lower = s.label.to_lowercase();
            if lbl_lower.starts_with(&prefix_lower) {
                Some((0u8, s))
            } else if lbl_lower.contains(&prefix_lower) {
                Some((1u8, s))
            } else {
                None
            }
        })
        .collect();
    matches.sort_by_key(|(rank, _)| *rank);
    matches.into_iter().map(|(_, s)| s).collect()
}

/// Apply `suggestion` to `query` at byte offset `cursor`, replacing the active token span.
/// Returns `(new_query, new_cursor_byte)`.
pub fn apply_suggestion(
    query: &str,
    cursor: usize,
    suggestion: &QuerySuggestion,
) -> (String, usize) {
    let (start, end) = active_token_span(query, cursor);
    let before = &query[..start];
    let after = &query[end..];

    let mut replacement = suggestion.insert_text.clone();
    let after_has_space = after.starts_with(char::is_whitespace);
    if suggestion.complete && !after_has_space {
        replacement.push(' ');
    }

    let new_query = format!("{before}{replacement}{after}");
    let mut new_cursor = start + replacement.len();
    if suggestion.complete && after_has_space {
        if let Some(ch) = after.chars().next() {
            new_cursor += ch.len_utf8();
        }
    }

    (new_query, new_cursor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn make_label(name: &str, color: &str) -> IssueLabel {
        IssueLabel {
            id: format!("lbl-{name}"),
            space_id: "sp-1".to_string(),
            name: name.to_string(),
            color: color.to_string(),
            description: String::new(),
            created_at: Utc::now(),
        }
    }

    fn make_issue(
        number: i64,
        title: &str,
        description: &str,
        status: IssueStatus,
        label_names: &[&str],
    ) -> IssueMeta {
        IssueMeta {
            id: format!("iss-{number}"),
            space_id: "sp-1".to_string(),
            number,
            title: title.to_string(),
            description: description.to_string(),
            status,
            position: number,
            assigned_bot_id: None,
            image_paths: Vec::new(),
            labels: label_names
                .iter()
                .map(|n| make_label(n, "#1d76db"))
                .collect(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn empty_and_whitespace_queries_match_everything() {
        let issue = make_issue(1, "Fix crash", "desc", IssueStatus::Todo, &["bug"]);
        for q in ["", "   ", "\t  "] {
            let parsed = parse_issue_query(q);
            assert!(parsed.is_empty(), "expected empty for {q:?}");
            assert!(parsed.matches(&issue));
        }
    }

    #[test]
    fn is_open_closed_done_and_negation() {
        let todo = make_issue(1, "A", "", IssueStatus::Todo, &[]);
        let wip = make_issue(2, "B", "", IssueStatus::InProgress, &[]);
        let rev = make_issue(3, "C", "", IssueStatus::Review, &[]);
        let done = make_issue(4, "D", "", IssueStatus::Done, &[]);

        let open_q = parse_issue_query("is:open");
        assert!(open_q.has_is_open());
        assert!(open_q.matches(&todo));
        assert!(open_q.matches(&wip));
        assert!(open_q.matches(&rev));
        assert!(!open_q.matches(&done));

        for closed_str in ["is:closed", "is:done", "-is:open"] {
            let q = parse_issue_query(closed_str);
            assert!(!q.has_is_open());
            assert!(!q.matches(&todo), "{closed_str}");
            assert!(!q.matches(&wip), "{closed_str}");
            assert!(!q.matches(&rev), "{closed_str}");
            assert!(q.matches(&done), "{closed_str}");
        }

        for not_closed in ["-is:closed", "-is:done"] {
            let q = parse_issue_query(not_closed);
            assert!(q.matches(&todo), "{not_closed}");
            assert!(q.matches(&wip), "{not_closed}");
            assert!(q.matches(&rev), "{not_closed}");
            assert!(!q.matches(&done), "{not_closed}");
        }
    }

    #[test]
    fn status_aliases_or_semantics_and_negation() {
        let todo = make_issue(1, "A", "", IssueStatus::Todo, &[]);
        let wip = make_issue(2, "B", "", IssueStatus::InProgress, &[]);
        let rev = make_issue(3, "C", "", IssueStatus::Review, &[]);
        let done = make_issue(4, "D", "", IssueStatus::Done, &[]);

        for alias in [
            "status:in_progress",
            "status:in-progress",
            "status:inprogress",
            "status:\"in progress\"",
        ] {
            let q = parse_issue_query(alias);
            assert!(!q.matches(&todo), "{alias}");
            assert!(q.matches(&wip), "{alias}");
            assert!(!q.matches(&rev), "{alias}");
            assert!(!q.matches(&done), "{alias}");
        }

        // Multiple positive status: tokens OR together.
        let multi = parse_issue_query("status:todo status:review");
        assert!(multi.matches(&todo));
        assert!(!multi.matches(&wip));
        assert!(multi.matches(&rev));
        assert!(!multi.matches(&done));

        // Negated -status: excludes the lane.
        let neg = parse_issue_query("-status:done -status:todo");
        assert!(!neg.matches(&todo));
        assert!(neg.matches(&wip));
        assert!(neg.matches(&rev));
        assert!(!neg.matches(&done));
    }

    #[test]
    fn labels_and_semantics_quoted_negation_and_no_label() {
        let bug_ui = make_issue(1, "A", "", IssueStatus::Todo, &["bug", "ui"]);
        let bug_only = make_issue(2, "B", "", IssueStatus::Todo, &["bug"]);
        let multi_word = make_issue(
            3,
            "C",
            "",
            IssueStatus::Todo,
            &["good first issue", "ux"],
        );
        let unlabeled = make_issue(4, "D", "", IssueStatus::Todo, &[]);

        // Multiple positive label: tokens AND together.
        let both = parse_issue_query("label:bug label:ui");
        assert!(both.matches(&bug_ui));
        assert!(!both.matches(&bug_only));
        assert!(!both.matches(&unlabeled));

        // Quoted multi-word label (case-insensitive).
        let quoted = parse_issue_query("label:\"Good First Issue\"");
        assert!(quoted.matches(&multi_word));
        assert!(!quoted.matches(&bug_ui));

        // Negation `-label:`.
        let neg = parse_issue_query("label:bug -label:ui");
        assert!(!neg.matches(&bug_ui));
        assert!(neg.matches(&bug_only));

        // `no:label`.
        let no_lbl = parse_issue_query("no:label");
        assert!(no_lbl.matches(&unlabeled));
        assert!(!no_lbl.matches(&bug_only));
        assert!(!no_lbl.matches(&bug_ui));

        // `-no:label`.
        let has_lbl = parse_issue_query("-no:label");
        assert!(!has_lbl.matches(&unlabeled));
        assert!(has_lbl.matches(&bug_only));
    }

    #[test]
    fn exact_issue_number_match() {
        let i12 = make_issue(12, "Twelve", "", IssueStatus::Todo, &[]);
        let i123 = make_issue(123, "One two three", "", IssueStatus::Todo, &[]);

        let q = parse_issue_query("#12");
        assert!(q.matches(&i12));
        assert!(!q.matches(&i123));
    }

    #[test]
    fn free_text_and_quoted_phrases_match_title_desc_number_and_labels() {
        let issue = make_issue(
            254,
            "GitHub-style search bar",
            "Add autocomplete dropdown to Kanban board",
            IssueStatus::InProgress,
            &["desktop ui"],
        );

        assert!(parse_issue_query("github dropdown").matches(&issue));
        assert!(parse_issue_query("\"search bar\" \"desktop ui\"").matches(&issue));
        assert!(parse_issue_query("254").matches(&issue));
        assert!(!parse_issue_query("\"bar search\"").matches(&issue));
        assert!(!parse_issue_query("github missingword").matches(&issue));
    }

    #[test]
    fn unknown_and_incomplete_qualifiers_handled_gracefully() {
        let issue_with_kv = make_issue(
            1,
            "Config foo:bar support",
            "normal desc",
            IssueStatus::Todo,
            &["bug"],
        );
        let plain_issue = make_issue(2, "Plain title", "plain desc", IssueStatus::Todo, &[]);

        // Unknown qualifier falls back to literal text.
        let unknown = parse_issue_query("foo:bar");
        assert_eq!(unknown.text_terms, vec!["foo:bar"]);
        assert!(unknown.matches(&issue_with_kv));
        assert!(!unknown.matches(&plain_issue));

        // Incomplete qualifiers while typing do NOT wipe the board.
        for incomplete in [
            "label:",
            "-label:",
            "label:\"",
            "status:",
            "-status:",
            "is:",
            "no:",
            "\"",
            "\"\"",
        ] {
            let parsed = parse_issue_query(incomplete);
            assert!(
                parsed.is_empty(),
                "expected incomplete query {incomplete:?} to be empty, got {parsed:?}"
            );
            assert!(parsed.matches(&plain_issue));
        }

        // Combined with an active qualifier: incomplete trailing qualifier doesn't break the rest.
        let partial = parse_issue_query("label:bug status:");
        assert!(partial.matches(&issue_with_kv));
        assert!(!partial.matches(&plain_issue));
    }

    #[test]
    fn toggle_is_open_behaves_cleanly() {
        assert_eq!(toggle_is_open_in_query(""), "is:open");
        assert_eq!(toggle_is_open_in_query("label:bug"), "is:open label:bug");
        assert_eq!(toggle_is_open_in_query("is:open label:bug"), "label:bug");
        assert_eq!(toggle_is_open_in_query("label:bug IS:OPEN"), "label:bug");
        assert_eq!(
            toggle_is_open_in_query("is:closed label:bug"),
            "is:open label:bug"
        );
        assert_eq!(toggle_is_open_in_query("is:done"), "is:open");
    }

    #[test]
    fn autocomplete_suggests_qualifiers_statuses_and_quoted_labels() {
        let labels = vec![
            make_label("bug", "#d73a4a"),
            make_label("good first issue", "#7bc96f"),
            make_label("ui", "#c25ab8"),
        ];

        // Empty query -> base qualifiers.
        let base = autocomplete_suggestions("", 0, &labels);
        let base_labels: Vec<&str> = base.iter().map(|s| s.label.as_str()).collect();
        assert!(base_labels.contains(&"is:open"));
        assert!(base_labels.contains(&"is:closed"));
        assert!(base_labels.contains(&"status:"));
        assert!(base_labels.contains(&"label:"));
        assert!(base_labels.contains(&"-label:"));
        assert!(base_labels.contains(&"no:label"));

        // Typing `status:` -> all 4 statuses.
        let st = autocomplete_suggestions("status:", 7, &labels);
        assert_eq!(st.len(), 4);
        assert_eq!(st[1].insert_text, "status:in_progress");

        // Typing `-status:d` ranks prefix match `-status:done` first; `-status:don` is unique.
        let neg_st_d = autocomplete_suggestions("-status:d", 9, &labels);
        assert_eq!(neg_st_d[0].insert_text, "-status:done");
        let neg_st_don = autocomplete_suggestions("-status:don", 11, &labels);
        assert_eq!(neg_st_don.len(), 1);
        assert_eq!(neg_st_don[0].insert_text, "-status:done");

        // Typing `label:` -> all space labels, quoting multi-word labels automatically.
        let lbls = autocomplete_suggestions("label:", 6, &labels);
        assert_eq!(lbls.len(), 3);
        assert_eq!(lbls[0].insert_text, "label:bug");
        assert_eq!(lbls[1].insert_text, "label:\"good first issue\"");
        assert_eq!(lbls[1].color.as_deref(), Some("#7bc96f"));
        assert_eq!(lbls[2].insert_text, "label:ui");

        // Typing `-label:good` -> `-label:"good first issue"`.
        let neg_lbl = autocomplete_suggestions("-label:good", 11, &labels);
        assert_eq!(neg_lbl.len(), 1);
        assert_eq!(neg_lbl[0].insert_text, "-label:\"good first issue\"");

        // Free-text word that matches no qualifier -> no suggestions.
        assert!(autocomplete_suggestions("crash", 5, &labels).is_empty());
    }

    #[test]
    fn apply_suggestion_replaces_active_token_and_positions_cursor() {
        let labels = vec![make_label("good first issue", "#7bc96f")];

        // Accepting incomplete qualifier `label:` does NOT add a trailing space.
        let base = autocomplete_suggestions("is:open la", 10, &labels);
        let label_q = base.iter().find(|s| s.label == "label:").unwrap();
        let (q1, c1) = apply_suggestion("is:open la", 10, label_q);
        assert_eq!(q1, "is:open label:");
        assert_eq!(c1, q1.len());

        // Accepting a label value DOES add a trailing space and quotes multi-word names.
        let lbl_sugs = autocomplete_suggestions(&q1, c1, &labels);
        assert_eq!(lbl_sugs.len(), 1);
        let (q2, c2) = apply_suggestion(&q1, c1, &lbl_sugs[0]);
        assert_eq!(q2, "is:open label:\"good first issue\" ");
        assert_eq!(c2, q2.len());

        // Replacing a token in the middle of a query preserves trailing text and doesn't double spaces.
        let mid_query = "st foo";
        let st_sugs = autocomplete_suggestions(mid_query, 2, &labels);
        let status_q = st_sugs.iter().find(|s| s.label == "status:").unwrap();
        let (q3, c3) = apply_suggestion(mid_query, 2, status_q);
        assert_eq!(q3, "status: foo");
        assert_eq!(c3, 7);

        let is_open = QuerySuggestion {
            label: "is:open".to_string(),
            description: String::new(),
            insert_text: "is:open".to_string(),
            complete: true,
            kind: SuggestionKind::Qualifier,
            color: None,
        };
        let (q4, c4) = apply_suggestion("is foo", 2, &is_open);
        assert_eq!(q4, "is:open foo");
        assert_eq!(c4, 8);
    }

    #[test]
    fn utf8_and_emoji_queries_and_mid_codepoint_cursor_clamping() {
        let labels = vec![
            make_label("🐛 bug", "#d73a4a"),
            make_label("日本語", "#1d76db"),
        ];
        let issue = make_issue(
            77,
            "🚀 Launch 日本語 UI",
            "Handle café & emoji labels",
            IssueStatus::InProgress,
            &["🐛 bug", "日本語"],
        );

        // Parsing & matching non-ASCII / emoji labels and free-text phrases.
        assert!(parse_issue_query("label:\"🐛 bug\" label:日本語").matches(&issue));
        assert!(parse_issue_query("🚀 \"café & emoji\"").matches(&issue));
        assert!(!parse_issue_query("-label:日本語").matches(&issue));

        // Autocomplete with non-ASCII / emoji labels quotes multi-word emoji label automatically.
        let q = "label:🐛";
        // Mid-codepoint cursor inside the 4-byte emoji `🐛` (bytes 6..10) must clamp safely without panicking.
        let mid_sugs = autocomplete_suggestions(q, 8, &labels);
        assert_eq!(mid_sugs.len(), 2);
        let full_sugs = autocomplete_suggestions(q, q.len(), &labels);
        assert_eq!(full_sugs.len(), 1);
        assert_eq!(full_sugs[0].insert_text, "label:\"🐛 bug\"");

        let (applied, cursor) = apply_suggestion(q, 8, &full_sugs[0]);
        assert_eq!(applied, "label:\"🐛 bug\" ");
        assert_eq!(cursor, applied.len());
        assert!(applied.is_char_boundary(cursor));

        // Single-word CJK label does not add unnecessary quotes.
        let cjk_sugs = autocomplete_suggestions("label:日本", "label:日本".len(), &labels);
        assert_eq!(cjk_sugs.len(), 1);
        assert_eq!(cjk_sugs[0].insert_text, "label:日本語");
    }
}
