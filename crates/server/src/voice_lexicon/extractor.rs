//! Pluggable vocabulary extraction trait and v1 extractor (#HorsieDev/265).
//!
//! `V1LexiconExtractor` skips fenced code blocks and URLs, extracts unigrams and
//! PMI-scored bigrams/trigrams, applies shape/source boosts (`CamelCase`,
//! `snake_case`, `kebab-case`, acronyms, `#Space/N` refs, space names, issue
//! titles), and supports both English and Chinese (CJK) text.

use chrono::{DateTime, Utc};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// Source category of an extracted document, used for weighting and provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Message,
    SpaceName,
    IssueTitle,
    IssueBody,
}

impl SourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::SpaceName => "space",
            Self::IssueTitle => "issue_title",
            Self::IssueBody => "issue_body",
        }
    }

    pub fn source_boost(&self) -> f64 {
        match self {
            Self::SpaceName => 2.5,
            Self::IssueTitle => 1.6,
            Self::Message => 1.0,
            Self::IssueBody => 0.9,
        }
    }
}

/// A single read-only text document fed into a [`LexiconExtractor`].
#[derive(Debug, Clone)]
pub struct ExtractionDocument {
    pub text: String,
    pub timestamp: DateTime<Utc>,
    pub source_kind: SourceKind,
    pub weight: f64,
}

/// Aggregated term extracted from a batch of documents.
#[derive(Debug, Clone)]
pub struct ExtractedTerm {
    pub norm_term: String,
    pub display_term: String,
    pub tf: f64,
    pub df: u64,
    pub shape_boost: f64,
    pub pmi_boost: f64,
    pub last_seen_at: DateTime<Utc>,
    pub source_kind: SourceKind,
}

/// Pluggable extractor interface so the v1 algorithm can be swapped/upgraded
/// independently of storage and REST.
pub trait LexiconExtractor: Send + Sync {
    fn version(&self) -> &'static str;
    fn extract_batch(&self, docs: &[ExtractionDocument]) -> Vec<ExtractedTerm>;
}

/// v1 extractor: skips fenced code blocks & URLs, extracts English + CJK unigrams
/// and PMI-scored bigrams/trigrams, and applies shape & source boosts.
#[derive(Debug, Default, Clone)]
pub struct V1LexiconExtractor;

static URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:https?|horsie|ti|file|ftp|mailto|ssh)://[^\s<>()\[\]]+|\bwww\.[^\s<>()\[\]]+")
        .expect("valid url regex")
});

static ISSUE_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"#[A-Za-z][A-Za-z0-9_-]{1,31}/\d{1,6}\b").expect("valid issue ref regex")
});

static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
        .expect("valid uuid regex")
});

static BEARER_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:bearer|basic|token)\s+[A-Za-z0-9._~+/=-]{8,}")
        .expect("valid bearer token regex")
});

static JWT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b")
        .expect("valid jwt regex")
});

static ENGLISH_STOPWORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "the", "and", "for", "that", "with", "this", "from", "have", "are", "was", "were", "been",
        "being", "will", "would", "could", "should", "shall", "might", "must", "can", "cant",
        "cannot", "what", "when", "where", "which", "who", "whom", "whose", "why", "how", "about",
        "into", "onto", "over", "under", "again", "further", "then", "once", "here", "there",
        "all", "any", "both", "each", "few", "more", "most", "other", "some", "such", "only",
        "own", "same", "than", "too", "very", "just", "also", "now", "not", "nor", "but", "yet",
        "your", "yours", "you", "they", "them", "their", "theirs", "our", "ours", "her", "hers",
        "him", "his", "its", "itself", "myself", "yourself", "ourselves", "themselves", "does",
        "did", "doing", "done", "has", "had", "having", "make", "made", "making", "get", "got",
        "getting", "let", "lets", "put", "set", "use", "used", "using", "need", "needs", "needed",
        "want", "wants", "wanted", "like", "likes", "liked", "know", "think", "see", "look",
        "looks", "seem", "seems", "take", "takes", "took", "give", "gives", "gave", "come", "came",
        "please", "thanks", "thank", "hello", "hey", "sure", "okay", "yes", "yeah", "nope", "well",
        "right", "good", "great", "nice", "fine", "still", "even", "really", "actually", "maybe",
        "probably", "always", "never", "often", "already", "before", "after", "during", "between",
        "through", "without", "within", "because", "while", "until", "unless", "although", "though",
        "since", "either", "neither", "whether", "true", "false", "null", "none", "nil", "todo",
        "etc", "via", "per", "out", "off", "down", "back", "away", "around", "along", "across",
        "near", "next", "last", "first", "new", "old", "big", "small", "long", "short", "high",
        "low", "part", "way", "thing", "things", "stuff", "something", "anything", "nothing",
        "everything", "someone", "anyone", "everyone", "one", "two", "three", "four", "five",
        "don't", "doesn't", "didn't", "won't", "wouldn't", "couldn't", "shouldn't", "isn't",
        "aren't", "wasn't", "weren't", "haven't", "hasn't", "hadn't", "it's", "that's", "there's",
        "i'm", "i've", "i'll", "i'd", "we're", "we've", "we'll", "you're", "you've", "you'll",
        "they're", "they've", "they'll",
    ]
    .into_iter()
    .collect()
});

static CJK_STOPWORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "一个", "一些", "一样", "一直", "一起", "一下", "一点", "已经", "可以", "可能", "可是",
        "这个", "那个", "这些", "那些", "这里", "那里", "这样", "那样", "什么", "怎么", "为什么",
        "我们", "你们", "他们", "她们", "它们", "自己", "大家", "没有", "不是", "不会", "不能",
        "不要", "应该", "需要", "如果", "因为", "所以", "但是", "然后", "或者", "而且", "虽然",
        "还是", "还有", "就是", "只是", "现在", "时候", "地方", "问题", "事情", "东西", "觉得",
        "知道", "看到", "使用", "进行", "通过", "关于", "对于", "一下吧", "好的", "谢谢", "请问",
    ]
    .into_iter()
    .collect()
});

const CJK_STOP_CHARS: &[char] = &[
    '的', '了', '在', '是', '我', '有', '和', '就', '不', '人', '都', '一', '上', '也', '很', '到',
    '说', '要', '去', '你', '会', '着', '看', '好', '这', '那', '吗', '呢', '啊', '吧', '把', '被',
    '给', '让', '对', '为', '与', '或', '但', '再', '又', '还', '很', '太', '更', '最', '只', '从',
    '向', '往', '以', '及', '等', '之', '中', '里', '来', '过', '得', '地', '得', '么', '呀', '哦',
];

fn is_cjk_ideograph(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
    )
}

fn is_cjk_stop_char(c: char) -> bool {
    CJK_STOP_CHARS.contains(&c)
}

/// Removes fenced code blocks (`` ``` `` and `~~~`) and URLs from text,
/// preserving inline code text (without backticks).
pub fn strip_code_blocks_and_urls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_fence: Option<char> = None;

    for line in input.lines() {
        let trimmed = line.trim_start();
        if let Some(fence_ch) = in_fence {
            if (fence_ch == '`' && trimmed.starts_with("```"))
                || (fence_ch == '~' && trimmed.starts_with("~~~"))
            {
                in_fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            in_fence = Some('`');
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = Some('~');
            continue;
        }

        let without_urls = URL_RE.replace_all(line, " ");
        let without_bearer = BEARER_TOKEN_RE.replace_all(&without_urls, " ");
        let without_jwt = JWT_RE.replace_all(&without_bearer, " ");
        // Strip markdown inline-code backticks while keeping the identifier inside.
        for ch in without_jwt.chars() {
            if ch == '`' {
                out.push(' ');
            } else {
                out.push(ch);
            }
        }
        out.push('\n');
    }
    out
}

#[derive(Debug, Clone)]
struct TermAcc {
    display_term: String,
    tf: f64,
    df: u64,
    shape_boost: f64,
    pmi_boost: f64,
    last_seen_at: DateTime<Utc>,
    source_kind: SourceKind,
}

impl TermAcc {
    fn merge_display(&mut self, candidate: &str) {
        if display_richness(candidate) > display_richness(&self.display_term) {
            self.display_term = candidate.to_string();
        }
    }
}

fn display_richness(s: &str) -> usize {
    let mut score = 0;
    if s.starts_with('#') {
        score += 4;
    }
    let has_upper = s.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = s.chars().any(|c| c.is_ascii_lowercase());
    if has_upper && has_lower {
        score += 3;
    } else if has_upper {
        score += 2;
    }
    if s.contains('_') || s.contains('-') || s.contains('/') {
        score += 1;
    }
    score
}

/// Computes shape boost for a Latin/technical token.
pub fn latin_shape_boost(token: &str) -> f64 {
    if token.starts_with('#') && token.contains('/') {
        return 2.4;
    }
    let mut boost = 1.0_f64;

    // CamelCase / PascalCase / mixed internal uppercase (e.g. TinyASR, iOS, HorsieDev)
    let chars: Vec<char> = token.chars().collect();
    let has_internal_upper = chars.windows(2).any(|w| {
        (w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase())
            || (w[0].is_ascii_uppercase() && w[1].is_ascii_lowercase() && chars[0].is_ascii_uppercase())
    });
    let has_lower = chars.iter().any(|c| c.is_ascii_lowercase());
    let has_upper = chars.iter().any(|c| c.is_ascii_uppercase());

    if has_internal_upper && has_lower && has_upper {
        // Distinguish ordinary Sentence-case ("Hello") from true CamelCase ("TinyASR", "VoiceLexicon", "iOS")
        let upper_count = chars.iter().filter(|c| c.is_ascii_uppercase()).count();
        let starts_lower_with_upper = chars[0].is_ascii_lowercase() && has_upper;
        if upper_count >= 2 || starts_lower_with_upper {
            boost = boost.max(1.9);
        }
    }

    // snake_case
    if token.contains('_') && token.chars().any(|c| c.is_ascii_alphanumeric()) {
        boost = boost.max(1.8);
    }

    // kebab-case
    if token.contains('-') && token.chars().any(|c| c.is_ascii_alphanumeric()) {
        boost = boost.max(1.6);
    }

    // Acronym (2..=8 all-uppercase ASCII letters, optionally with digits like HTTP2 / V2)
    let alpha_count = chars.iter().filter(|c| c.is_ascii_alphabetic()).count();
    if (2..=8).contains(&chars.len())
        && alpha_count >= 2
        && chars
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        boost = boost.max(1.7);
    }

    boost
}

const SECRET_PREFIXES_LOWER: &[&str] = &[
    "sk-",
    "sk_",
    "pk_",
    "rk_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "xoxs-",
    "glpat-",
    "hf_",
    "npm_",
    "whsec_",
    "pypi-",
    "dop_v1_",
    "sq0atp-",
    "sq0csp-",
];

fn shannon_entropy(s: &str) -> f64 {
    if s.is_empty() {
        return 0.0;
    }
    let mut freq = [0usize; 128];
    let mut total = 0usize;
    for b in s.bytes() {
        if (b as usize) < 128 {
            freq[b as usize] += 1;
            total += 1;
        }
    }
    if total == 0 {
        return 0.0;
    }
    let total_f = total as f64;
    let mut entropy = 0.0;
    for &count in &freq {
        if count > 0 {
            let p = count as f64 / total_f;
            entropy -= p * p.log2();
        }
    }
    entropy
}

/// Returns `true` if `token` looks like an API key, auth token, JWT segment,
/// or high-entropy random secret that must never enter the lexicon or hotwords.
pub fn looks_like_secret(token: &str) -> bool {
    let len = token.len();
    let lower = token.to_ascii_lowercase();

    if SECRET_PREFIXES_LOWER.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    // AWS access keys (`AKIA...` / `ASIA...`), Google API keys (`AIza...`), JWT segments (`eyJ...`)
    if (token.starts_with("AKIA") || token.starts_with("ASIA")) && len >= 16 {
        return true;
    }
    if token.starts_with("AIza") && len >= 20 {
        return true;
    }
    if token.starts_with("eyJ") && len >= 16 {
        return true;
    }
    // Long hex hash (>= 16 hex chars with at least one digit and one a-f letter)
    if len >= 16
        && token.chars().all(|c| c.is_ascii_hexdigit())
        && token.chars().any(|c| c.is_ascii_digit())
        && token.chars().any(|c| c.is_ascii_alphabetic())
    {
        return true;
    }
    // High-entropy / random base64 or alphanumeric token:
    // - len >= 20 with digits + mixed case (or digits + high Shannon entropy)
    // - len >= 28 with very high Shannon entropy even without digits
    if len >= 20 {
        let has_digit = token.chars().any(|c| c.is_ascii_digit());
        let has_upper = token.chars().any(|c| c.is_ascii_uppercase());
        let has_lower = token.chars().any(|c| c.is_ascii_lowercase());
        let digit_count = token.chars().filter(|c| c.is_ascii_digit()).count();
        let entropy = shannon_entropy(token);

        if has_digit && has_upper && has_lower && entropy >= 3.5 {
            return true;
        }
        if has_digit && (digit_count * 5 >= len || entropy >= 3.9) {
            return true;
        }
        if len >= 28 && has_upper && has_lower && entropy >= 4.2 {
            return true;
        }
    }
    false
}

fn is_noise_token(token: &str) -> bool {
    let len = token.len();
    if len < 2 || len > 64 {
        return true;
    }
    if UUID_RE.is_match(token) {
        return true;
    }
    // Pure digits or version-like pure punctuation/digits
    if token.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-' || c == '_') {
        return true;
    }
    if looks_like_secret(token) {
        return true;
    }
    false
}

/// Tokenizes cleaned text into clauses of Latin tokens, standalone `#Space/N` refs,
/// and contiguous CJK runs.
fn tokenize_cleaned(text: &str) -> (Vec<String>, Vec<Vec<String>>, Vec<String>) {
    let mut issue_refs = Vec::new();
    for m in ISSUE_REF_RE.find_iter(text) {
        issue_refs.push(m.as_str().to_string());
    }
    // Replace matched issue refs with a clause break so they aren't re-split into fragments.
    let without_refs = ISSUE_REF_RE.replace_all(text, " , ");

    let mut latin_clauses: Vec<Vec<String>> = Vec::new();
    let mut current_clause: Vec<String> = Vec::new();
    let mut cjk_runs: Vec<String> = Vec::new();

    let mut cur_latin = String::new();
    let mut cur_cjk = String::new();

    let flush_latin = |buf: &mut String, clause: &mut Vec<String>| {
        let trimmed = buf.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if !trimmed.is_empty() && !is_noise_token(trimmed) {
            let lower = trimmed.to_ascii_lowercase();
            if !ENGLISH_STOPWORDS.contains(lower.as_str()) {
                clause.push(trimmed.to_string());
            }
        }
        buf.clear();
    };

    let flush_cjk = |buf: &mut String, runs: &mut Vec<String>| {
        if buf.chars().count() >= 2 {
            runs.push(std::mem::take(buf));
        } else {
            buf.clear();
        }
    };

    let flush_clause = |clause: &mut Vec<String>, clauses: &mut Vec<Vec<String>>| {
        if !clause.is_empty() {
            clauses.push(std::mem::take(clause));
        }
    };

    for ch in without_refs.chars() {
        if is_cjk_ideograph(ch) {
            flush_latin(&mut cur_latin, &mut current_clause);
            flush_clause(&mut current_clause, &mut latin_clauses);
            cur_cjk.push(ch);
        } else if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '\'' {
            flush_cjk(&mut cur_cjk, &mut cjk_runs);
            cur_latin.push(ch);
        } else if ch.is_whitespace() {
            flush_latin(&mut cur_latin, &mut current_clause);
            flush_cjk(&mut cur_cjk, &mut cjk_runs);
            if ch == '\n' {
                flush_clause(&mut current_clause, &mut latin_clauses);
            }
        } else {
            // Punctuation breaks clauses so bigrams/trigrams don't cross sentence boundaries.
            flush_latin(&mut cur_latin, &mut current_clause);
            flush_cjk(&mut cur_cjk, &mut cjk_runs);
            flush_clause(&mut current_clause, &mut latin_clauses);
        }
    }

    flush_latin(&mut cur_latin, &mut current_clause);
    flush_cjk(&mut cur_cjk, &mut cjk_runs);
    flush_clause(&mut current_clause, &mut latin_clauses);

    (issue_refs, latin_clauses, cjk_runs)
}

impl LexiconExtractor for V1LexiconExtractor {
    fn version(&self) -> &'static str {
        "v1"
    }

    fn extract_batch(&self, docs: &[ExtractionDocument]) -> Vec<ExtractedTerm> {
        if docs.is_empty() {
            return Vec::new();
        }

        let mut acc: HashMap<String, TermAcc> = HashMap::new();

        // Corpus counts across the batch for PMI-scored bigrams/trigrams.
        let mut latin_unigram_counts: HashMap<String, usize> = HashMap::new();
        let mut latin_total_tokens: usize = 0;

        #[derive(Default)]
        struct PhraseStats {
            count: usize,
            weighted_tf: f64,
            doc_ids: HashSet<usize>,
            display: String,
            shape_boost: f64,
            last_seen_at: Option<DateTime<Utc>>,
            source_kind: Option<SourceKind>,
            from_high_signal_source: bool,
        }

        let mut bigram_stats: HashMap<(String, String), PhraseStats> = HashMap::new();
        let mut trigram_stats: HashMap<(String, String, String), PhraseStats> = HashMap::new();

        // CJK character marginals and n-gram stats for PMI scoring.
        let mut cjk_char_counts: HashMap<char, usize> = HashMap::new();
        let mut cjk_total_chars: usize = 0;
        let mut cjk_ngram_stats: HashMap<String, PhraseStats> = HashMap::new();

        let record_term = |acc: &mut HashMap<String, TermAcc>,
                           seen_in_doc: &mut HashSet<String>,
                           norm: String,
                           display: String,
                           weight: f64,
                           shape_boost: f64,
                           pmi_boost: f64,
                           ts: DateTime<Utc>,
                           source_kind: SourceKind| {
            let is_new_in_doc = seen_in_doc.insert(norm.clone());
            acc.entry(norm)
                .and_modify(|e| {
                    e.tf += weight;
                    if is_new_in_doc {
                        e.df += 1;
                    }
                    e.shape_boost = e.shape_boost.max(shape_boost);
                    e.pmi_boost = e.pmi_boost.max(pmi_boost);
                    if ts > e.last_seen_at {
                        e.last_seen_at = ts;
                    }
                    e.merge_display(&display);
                    if source_kind.source_boost() > e.source_kind.source_boost() {
                        e.source_kind = source_kind;
                    }
                })
                .or_insert_with(|| TermAcc {
                    display_term: display,
                    tf: weight,
                    df: 1,
                    shape_boost,
                    pmi_boost,
                    last_seen_at: ts,
                    source_kind,
                });
        };

        for (doc_idx, doc) in docs.iter().enumerate() {
            let weight = doc.weight.max(0.1);
            let source_boost = doc.source_kind.source_boost();
            let high_signal = matches!(
                doc.source_kind,
                SourceKind::SpaceName | SourceKind::IssueTitle
            );
            let mut seen_in_doc = HashSet::new();

            // Emit the full space name directly as a high-value term if concise.
            if doc.source_kind == SourceKind::SpaceName {
                let trimmed = doc.text.trim();
                if !trimmed.is_empty() && trimmed.chars().count() <= 48 {
                    record_term(
                        &mut acc,
                        &mut seen_in_doc,
                        trimmed.to_lowercase(),
                        trimmed.to_string(),
                        weight,
                        source_boost * latin_shape_boost(trimmed),
                        1.0,
                        doc.timestamp,
                        doc.source_kind,
                    );
                }
            }

            let cleaned = strip_code_blocks_and_urls(&doc.text);
            let (issue_refs, latin_clauses, cjk_runs) = tokenize_cleaned(&cleaned);

            // 1. `#Space/N` issue refs
            for iref in issue_refs {
                let norm = iref.to_ascii_lowercase();
                record_term(
                    &mut acc,
                    &mut seen_in_doc,
                    norm,
                    iref,
                    weight,
                    2.4 * source_boost,
                    1.0,
                    doc.timestamp,
                    doc.source_kind,
                );
            }

            // 2. English / Latin unigrams + collect bigram/trigram candidates
            for clause in &latin_clauses {
                for tok in clause {
                    let norm = tok.to_ascii_lowercase();
                    *latin_unigram_counts.entry(norm.clone()).or_insert(0) += 1;
                    latin_total_tokens += 1;

                    let s_boost = latin_shape_boost(tok) * source_boost;
                    record_term(
                        &mut acc,
                        &mut seen_in_doc,
                        norm,
                        tok.clone(),
                        weight,
                        s_boost,
                        1.0,
                        doc.timestamp,
                        doc.source_kind,
                    );
                }

                // Bigrams
                for pair in clause.windows(2) {
                    let k1 = pair[0].to_ascii_lowercase();
                    let k2 = pair[1].to_ascii_lowercase();
                    if k1 == k2 {
                        continue;
                    }
                    let display = format!("{} {}", pair[0], pair[1]);
                    let s_boost = latin_shape_boost(&pair[0])
                        .max(latin_shape_boost(&pair[1]))
                        * source_boost;
                    let entry = bigram_stats.entry((k1, k2)).or_default();
                    entry.count += 1;
                    entry.weighted_tf += weight;
                    entry.doc_ids.insert(doc_idx);
                    if display_richness(&display) > display_richness(&entry.display)
                        || entry.display.is_empty()
                    {
                        entry.display = display;
                    }
                    entry.shape_boost = entry.shape_boost.max(s_boost);
                    entry.from_high_signal_source |= high_signal;
                    if entry.last_seen_at.is_none_or(|prev| doc.timestamp > prev) {
                        entry.last_seen_at = Some(doc.timestamp);
                    }
                    if entry
                        .source_kind
                        .is_none_or(|prev| doc.source_kind.source_boost() > prev.source_boost())
                    {
                        entry.source_kind = Some(doc.source_kind);
                    }
                }

                // Trigrams
                for tri in clause.windows(3) {
                    let k1 = tri[0].to_ascii_lowercase();
                    let k2 = tri[1].to_ascii_lowercase();
                    let k3 = tri[2].to_ascii_lowercase();
                    if k1 == k2 || k2 == k3 {
                        continue;
                    }
                    let display = format!("{} {} {}", tri[0], tri[1], tri[2]);
                    let s_boost = latin_shape_boost(&tri[0])
                        .max(latin_shape_boost(&tri[1]))
                        .max(latin_shape_boost(&tri[2]))
                        * source_boost;
                    let entry = trigram_stats.entry((k1, k2, k3)).or_default();
                    entry.count += 1;
                    entry.weighted_tf += weight;
                    entry.doc_ids.insert(doc_idx);
                    if display_richness(&display) > display_richness(&entry.display)
                        || entry.display.is_empty()
                    {
                        entry.display = display;
                    }
                    entry.shape_boost = entry.shape_boost.max(s_boost);
                    entry.from_high_signal_source |= high_signal;
                    if entry.last_seen_at.is_none_or(|prev| doc.timestamp > prev) {
                        entry.last_seen_at = Some(doc.timestamp);
                    }
                    if entry
                        .source_kind
                        .is_none_or(|prev| doc.source_kind.source_boost() > prev.source_boost())
                    {
                        entry.source_kind = Some(doc.source_kind);
                    }
                }
            }

            // 3. CJK (Chinese) runs -> character marginals + 2/3/4-grams
            for run in &cjk_runs {
                let chars: Vec<char> = run.chars().collect();
                for &ch in &chars {
                    *cjk_char_counts.entry(ch).or_insert(0) += 1;
                    cjk_total_chars += 1;
                }

                // Short cohesive CJK runs (2..=4 chars) are emitted directly if not a stopword.
                if (2..=4).contains(&chars.len())
                    && !CJK_STOPWORDS.contains(run.as_str())
                    && !is_cjk_stop_char(chars[0])
                    && !is_cjk_stop_char(*chars.last().unwrap())
                {
                    record_term(
                        &mut acc,
                        &mut seen_in_doc,
                        run.clone(),
                        run.clone(),
                        weight,
                        1.35 * source_boost,
                        1.0,
                        doc.timestamp,
                        doc.source_kind,
                    );
                }

                // Extract 2-grams and 3-grams from CJK runs for PMI scoring.
                for n in [2usize, 3] {
                    if chars.len() < n {
                        continue;
                    }
                    for win in chars.windows(n) {
                        if is_cjk_stop_char(win[0]) || is_cjk_stop_char(win[n - 1]) {
                            continue;
                        }
                        let gram: String = win.iter().collect();
                        if CJK_STOPWORDS.contains(gram.as_str()) {
                            continue;
                        }
                        let entry = cjk_ngram_stats.entry(gram.clone()).or_default();
                        entry.count += 1;
                        entry.weighted_tf += weight;
                        entry.doc_ids.insert(doc_idx);
                        if entry.display.is_empty() {
                            entry.display = gram;
                        }
                        entry.shape_boost = entry.shape_boost.max(1.25 * source_boost);
                        entry.from_high_signal_source |= high_signal;
                        if entry.last_seen_at.is_none_or(|prev| doc.timestamp > prev) {
                            entry.last_seen_at = Some(doc.timestamp);
                        }
                        if entry
                            .source_kind
                            .is_none_or(|prev| doc.source_kind.source_boost() > prev.source_boost())
                        {
                            entry.source_kind = Some(doc.source_kind);
                        }
                    }
                }
            }
        }

        // 4. Score and emit PMI bigrams
        let n_latin = latin_total_tokens.max(1) as f64;
        for ((k1, k2), stats) in bigram_stats {
            if stats.count < 2 && !stats.from_high_signal_source {
                continue;
            }
            let c1 = *latin_unigram_counts.get(&k1).unwrap_or(&1) as f64;
            let c2 = *latin_unigram_counts.get(&k2).unwrap_or(&1) as f64;
            let pmi = ((stats.count as f64 * n_latin) / (c1 * c2)).ln();
            if pmi <= 0.0 && !stats.from_high_signal_source {
                continue;
            }
            let pmi_boost = 1.0 + 0.25 * pmi.clamp(0.0, 6.0);
            let norm = format!("{k1} {k2}");
            acc.entry(norm)
                .and_modify(|e| {
                    e.tf += stats.weighted_tf;
                    e.df = e.df.max(stats.doc_ids.len() as u64);
                    e.shape_boost = e.shape_boost.max(stats.shape_boost);
                    e.pmi_boost = e.pmi_boost.max(pmi_boost);
                })
                .or_insert_with(|| TermAcc {
                    display_term: stats.display,
                    tf: stats.weighted_tf,
                    df: stats.doc_ids.len().max(1) as u64,
                    shape_boost: stats.shape_boost,
                    pmi_boost,
                    last_seen_at: stats.last_seen_at.unwrap_or_else(Utc::now),
                    source_kind: stats.source_kind.unwrap_or(SourceKind::Message),
                });
        }

        // 5. Score and emit PMI trigrams
        for ((k1, k2, k3), stats) in trigram_stats {
            if stats.count < 2 && !stats.from_high_signal_source {
                continue;
            }
            let c1 = *latin_unigram_counts.get(&k1).unwrap_or(&1) as f64;
            let c2 = *latin_unigram_counts.get(&k2).unwrap_or(&1) as f64;
            let c3 = *latin_unigram_counts.get(&k3).unwrap_or(&1) as f64;
            let pmi = ((stats.count as f64 * n_latin * n_latin) / (c1 * c2 * c3)).ln() / 2.0;
            if pmi <= 0.5 && !stats.from_high_signal_source {
                continue;
            }
            let pmi_boost = 1.0 + 0.25 * pmi.clamp(0.0, 6.0);
            let norm = format!("{k1} {k2} {k3}");
            acc.entry(norm)
                .and_modify(|e| {
                    e.tf += stats.weighted_tf;
                    e.df = e.df.max(stats.doc_ids.len() as u64);
                    e.shape_boost = e.shape_boost.max(stats.shape_boost);
                    e.pmi_boost = e.pmi_boost.max(pmi_boost);
                })
                .or_insert_with(|| TermAcc {
                    display_term: stats.display,
                    tf: stats.weighted_tf,
                    df: stats.doc_ids.len().max(1) as u64,
                    shape_boost: stats.shape_boost,
                    pmi_boost,
                    last_seen_at: stats.last_seen_at.unwrap_or_else(Utc::now),
                    source_kind: stats.source_kind.unwrap_or(SourceKind::Message),
                });
        }

        // 6. Score and emit PMI CJK n-grams
        let n_cjk = cjk_total_chars.max(1) as f64;
        for (gram, stats) in cjk_ngram_stats {
            // Keep if repeated, or from a high-signal source (space name / issue title), or already emitted as short run
            if stats.count < 2 && !stats.from_high_signal_source && !acc.contains_key(&gram) {
                continue;
            }
            let chars: Vec<char> = gram.chars().collect();
            let denom: f64 = chars
                .iter()
                .map(|c| *cjk_char_counts.get(c).unwrap_or(&1) as f64)
                .product();
            let numer = stats.count as f64 * n_cjk.powi((chars.len() as i32) - 1);
            let pmi = (numer / denom.max(1.0)).ln() / ((chars.len() - 1).max(1) as f64);
            if pmi <= 0.0 && !stats.from_high_signal_source && !acc.contains_key(&gram) {
                continue;
            }
            let pmi_boost = 1.0 + 0.25 * pmi.clamp(0.0, 6.0);
            acc.entry(gram)
                .and_modify(|e| {
                    e.pmi_boost = e.pmi_boost.max(pmi_boost);
                })
                .or_insert_with(|| TermAcc {
                    display_term: stats.display,
                    tf: stats.weighted_tf,
                    df: stats.doc_ids.len().max(1) as u64,
                    shape_boost: stats.shape_boost,
                    pmi_boost,
                    last_seen_at: stats.last_seen_at.unwrap_or_else(Utc::now),
                    source_kind: stats.source_kind.unwrap_or(SourceKind::Message),
                });
        }

        acc.into_iter()
            .map(|(norm_term, a)| ExtractedTerm {
                norm_term,
                display_term: a.display_term,
                tf: a.tf,
                df: a.df,
                shape_boost: a.shape_boost,
                pmi_boost: a.pmi_boost,
                last_seen_at: a.last_seen_at,
                source_kind: a.source_kind,
            })
            .collect()
    }
}
