//! Agent Skills (`agentskills.io` `SKILL.md`) discovery, YAML frontmatter parsing,
//! and progressive-disclosure prompt formatting.
//!
//! Supported layouts:
//! - Space plugins: `<data_dir>/spaces/<space_id>/plugins/skills/<name>/SKILL.md`
//!   and Claude Code plugin bundles `<data_dir>/spaces/<space_id>/plugins/<bundle>/skills/<name>/SKILL.md`
//! - Bot plugins: `<data_dir>/bots/<bot_id>/plugins/skills/<name>/SKILL.md`
//!   and `<data_dir>/bots/<bot_id>/plugins/<bundle>/skills/<name>/SKILL.md`
//!   (strictly isolated per bot — bots do NOT inherit space plugins or repo skills)
//! - Workspace skills: `<data_dir>/workspaces/<space_id>/.agents/skills/<name>/SKILL.md`
//!
//! Precedence for coding sessions:
//! 1. Space plugins (direct `skills/` > lexicographically first `<bundle>/skills/`)
//! 2. Workspace `.agents/skills/`

use crate::session_store::{
    PLUGIN_KIND_CUSTOM, PLUGIN_KIND_DIRECT, PLUGIN_KIND_INSTALLED, SessionStore,
};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// Standard Agent Skills instruction filename.
pub const SKILL_FILENAME: &str = "SKILL.md";

/// Where a skill was discovered from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillSource {
    /// `<data_dir>/spaces/<space_id>/plugins/...`
    SpacePlugin {
        /// Optional plugin bundle directory name when discovered under `<bundle>/skills/<name>/SKILL.md`.
        bundle: Option<String>,
    },
    /// `<data_dir>/bots/<bot_id>/plugins/...`
    BotPlugin {
        /// Optional plugin bundle directory name when discovered under `<bundle>/skills/<name>/SKILL.md`.
        bundle: Option<String>,
    },
    /// `<working_dir>/.agents/skills/<name>/SKILL.md`
    Workspace,
}

impl SkillSource {
    /// Short human-readable label for progressive-disclosure prompt output.
    pub fn label(&self) -> String {
        match self {
            SkillSource::SpacePlugin { bundle: None } => "space".to_string(),
            SkillSource::SpacePlugin { bundle: Some(b) } => format!("space:{b}"),
            SkillSource::BotPlugin { bundle: None } => "bot".to_string(),
            SkillSource::BotPlugin { bundle: Some(b) } => format!("bot:{b}"),
            SkillSource::Workspace => "workspace".to_string(),
        }
    }
}

/// Parsed YAML frontmatter of a `SKILL.md` file per the `agentskills.io` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillFrontmatter {
    pub name: String,
    pub description: String,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub allowed_tools: Vec<String>,
    pub metadata: BTreeMap<String, String>,
}

/// A discovered Agent Skill ready for progressive-disclosure injection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSkill {
    pub frontmatter: SkillFrontmatter,
    /// Absolute path to the `SKILL.md` file (for workspace / filesystem skills) or logical path
    /// (for DB-backed skills).
    pub skill_md_path: PathBuf,
    /// Directory containing `SKILL.md` (and optional `scripts/`, `references/`, `assets/`).
    pub skill_dir: PathBuf,
    pub source: SkillSource,
    /// Present for DB-backed profile skills: `(kind, path)` in `agent_plugin_files`
    /// (e.g. `("custom", "skills/my-skill/SKILL.md")`). `None` for workspace skills on disk.
    pub db_ref: Option<(String, String)>,
}

/// Parses YAML frontmatter (`--- ... ---`) from a `SKILL.md` file.
///
/// Requires non-empty `name` and `description`. Supports optional `license`,
/// `compatibility`, `allowed-tools` / `allowed_tools`, and `metadata` (string map).
/// Unknown/extra frontmatter fields are ignored cleanly.
pub fn parse_skill_frontmatter(content: &str) -> std::result::Result<SkillFrontmatter, String> {
    let frontmatter_block = extract_frontmatter(content)?;
    let lines: Vec<&str> = frontmatter_block.lines().collect();

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut license: Option<String> = None;
    let mut compatibility: Option<String> = None;
    let mut allowed_tools: Vec<String> = Vec::new();
    let mut metadata: BTreeMap<String, String> = BTreeMap::new();

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }

        if leading_indent(line) > 0 {
            return Err(format!(
                "unexpected indentation at frontmatter line {}: {:?}",
                i + 1,
                line
            ));
        }

        let Some((raw_key, raw_val)) = split_key_value(line) else {
            return Err(format!(
                "malformed YAML frontmatter line {}: expected `key: value`",
                i + 1
            ));
        };

        let key = unquote_key(raw_key);
        if key.is_empty() {
            return Err(format!("empty key at frontmatter line {}", i + 1));
        }

        let val_trimmed = raw_val.trim();

        // Check for block scalar (`|`, `|-`, `|+`, `>`, `>-`, `>+`).
        if let Some((style, chomp)) = parse_block_scalar_header(val_trimmed) {
            i += 1;
            let (block_val, next_i) = consume_block_scalar(&lines, i, style, chomp);
            i = next_i;
            assign_scalar_field(
                &key,
                block_val,
                &mut name,
                &mut description,
                &mut license,
                &mut compatibility,
                &mut allowed_tools,
            );
            continue;
        }

        // Empty inline value (or comment only) -> nested mapping or sequence on indented lines.
        if val_trimmed.is_empty() || val_trimmed.starts_with('#') {
            i += 1;
            let (nested_lines, next_i) = consume_indented_block(&lines, i);
            i = next_i;

            match key.as_str() {
                "metadata" => {
                    parse_metadata_block(&nested_lines, &mut metadata);
                }
                "allowed-tools" | "allowed_tools" => {
                    allowed_tools = parse_sequence_block(&nested_lines);
                }
                _ => {
                    // Ignore unknown nested structures cleanly.
                }
            }
            continue;
        }

        // Inline value.
        i += 1;
        match key.as_str() {
            "allowed-tools" | "allowed_tools" => {
                allowed_tools = parse_allowed_tools_inline(val_trimmed)?;
            }
            "metadata" => {
                // Support inline flow map like `metadata: { author: acme, version: "1.0" }`
                if val_trimmed.starts_with('{') && val_trimmed.ends_with('}') {
                    parse_inline_flow_map(val_trimmed, &mut metadata);
                }
            }
            _ => {
                let scalar = parse_inline_scalar(val_trimmed)?;
                assign_scalar_field(
                    &key,
                    scalar,
                    &mut name,
                    &mut description,
                    &mut license,
                    &mut compatibility,
                    &mut allowed_tools,
                );
            }
        }
    }

    let name = name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing or empty required field `name`".to_string())?;
    let description = description
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing or empty required field `description`".to_string())?;

    Ok(SkillFrontmatter {
        name,
        description,
        license: license.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        compatibility: compatibility
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        allowed_tools,
        metadata,
    })
}

fn assign_scalar_field(
    key: &str,
    value: String,
    name: &mut Option<String>,
    description: &mut Option<String>,
    license: &mut Option<String>,
    compatibility: &mut Option<String>,
    allowed_tools: &mut Vec<String>,
) {
    match key {
        "name" => *name = Some(value),
        "description" => *description = Some(value),
        "license" => *license = Some(value),
        "compatibility" => *compatibility = Some(value),
        "allowed-tools" | "allowed_tools" => {
            *allowed_tools = value.split_whitespace().map(|s| s.to_string()).collect();
        }
        _ => {
            // Ignore unknown/extra frontmatter fields cleanly.
        }
    }
}

pub(crate) fn extract_frontmatter_and_body(content: &str) -> std::result::Result<(String, String), String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = content.lines();
    let Some(first) = lines.next() else {
        return Err("empty markdown file".to_string());
    };
    if first.trim_end() != "---" {
        return Err("missing opening YAML frontmatter delimiter (`---`)".to_string());
    }

    let mut fm_lines = Vec::new();
    let mut found_closing = false;
    let mut body_lines = Vec::new();
    for line in lines {
        if !found_closing {
            let trimmed_end = line.trim_end();
            if trimmed_end == "---" || trimmed_end == "..." {
                found_closing = true;
                continue;
            }
            fm_lines.push(line.trim_end_matches('\r'));
        } else {
            body_lines.push(line.trim_end_matches('\r'));
        }
    }

    if !found_closing {
        return Err("missing closing YAML frontmatter delimiter (`---`)".to_string());
    }

    Ok((fm_lines.join("\n"), body_lines.join("\n")))
}

fn extract_frontmatter(content: &str) -> std::result::Result<String, String> {
    extract_frontmatter_and_body(content).map(|(fm, _)| fm)
}

pub(crate) fn leading_indent(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ' || b == b'\t').count()
}

pub(crate) fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            ':' if !in_single && !in_double => {
                // YAML requires `:` to be followed by whitespace or end-of-line.
                let rest = &line[idx + 1..];
                if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                    return Some((line[..idx].trim(), rest));
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn unquote_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockStyle {
    Literal,
    Folded,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockChomp {
    Clip,
    Strip,
    Keep,
}

pub(crate) fn parse_block_scalar_header(val: &str) -> Option<(BlockStyle, BlockChomp)> {
    let header = val.split('#').next().unwrap_or("").trim();
    match header {
        "|" => Some((BlockStyle::Literal, BlockChomp::Clip)),
        "|-" => Some((BlockStyle::Literal, BlockChomp::Strip)),
        "|+" => Some((BlockStyle::Literal, BlockChomp::Keep)),
        ">" => Some((BlockStyle::Folded, BlockChomp::Clip)),
        ">-" => Some((BlockStyle::Folded, BlockChomp::Strip)),
        ">+" => Some((BlockStyle::Folded, BlockChomp::Keep)),
        _ => None,
    }
}

pub(crate) fn consume_block_scalar(
    lines: &[&str],
    start: usize,
    style: BlockStyle,
    chomp: BlockChomp,
) -> (String, usize) {
    let (raw_lines, next_i) = consume_indented_block(lines, start);
    let base_indent = raw_lines
        .iter()
        .find(|l| !l.trim().is_empty())
        .map(|l| leading_indent(l))
        .unwrap_or(0);

    let mut stripped: Vec<&str> = raw_lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                ""
            } else {
                let cut = base_indent.min(l.len());
                &l[cut..]
            }
        })
        .collect();

    // Trim trailing empty lines unless Keep chomping is specified.
    if chomp != BlockChomp::Keep {
        while stripped.last().is_some_and(|l| l.is_empty()) {
            stripped.pop();
        }
    }

    let result = match style {
        BlockStyle::Literal => stripped.join("\n"),
        BlockStyle::Folded => {
            let mut out = String::new();
            let mut prev_blank = false;
            for (idx, line) in stripped.iter().enumerate() {
                if line.is_empty() {
                    if idx > 0 {
                        out.push('\n');
                    }
                    prev_blank = true;
                } else {
                    if !out.is_empty() && !prev_blank {
                        out.push(' ');
                    }
                    out.push_str(line);
                    prev_blank = false;
                }
            }
            out
        }
    };

    (result, next_i)
}

pub(crate) fn consume_indented_block<'a>(lines: &[&'a str], start: usize) -> (Vec<&'a str>, usize) {
    let mut collected = Vec::new();
    let mut i = start;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            collected.push(line);
            i += 1;
        } else if leading_indent(line) > 0 {
            collected.push(line);
            i += 1;
        } else {
            break;
        }
    }
    (collected, i)
}

pub(crate) fn parse_inline_scalar(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('"') {
        parse_double_quoted(trimmed)
    } else if trimmed.starts_with('\'') {
        parse_single_quoted(trimmed)
    } else {
        Ok(strip_inline_comment(trimmed).trim().to_string())
    }
}

fn parse_double_quoted(s: &str) -> std::result::Result<String, String> {
    let mut out = String::new();
    let mut chars = s.chars();
    let _ = chars.next(); // opening `"`
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if escaped {
            match ch {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => {
                // Allow trailing whitespace or `# comment` after closing quote.
                let rest: String = chars.collect();
                let rest = rest.trim();
                if rest.is_empty() || rest.starts_with('#') {
                    return Ok(out);
                }
                return Err(format!("unexpected trailing characters after quote: {rest:?}"));
            }
            _ => out.push(ch),
        }
    }
    Err("unterminated double-quoted string in YAML frontmatter".to_string())
}

fn parse_single_quoted(s: &str) -> std::result::Result<String, String> {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    let _ = chars.next(); // opening `'`
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            if chars.peek() == Some(&'\'') {
                let _ = chars.next();
                out.push('\'');
            } else {
                let rest: String = chars.collect();
                let rest = rest.trim();
                if rest.is_empty() || rest.starts_with('#') {
                    return Ok(out);
                }
                return Err(format!("unexpected trailing characters after quote: {rest:?}"));
            }
        } else {
            out.push(ch);
        }
    }
    Err("unterminated single-quoted string in YAML frontmatter".to_string())
}

fn strip_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'#' && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            return &s[..i];
        }
    }
    s
}

fn parse_metadata_block(lines: &[&str], out: &mut BTreeMap<String, String>) {
    let base_indent = lines
        .iter()
        .find(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
        .map(|l| leading_indent(l))
        .unwrap_or(0);

    for &line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Only capture direct child key-value pairs of `metadata:`.
        if leading_indent(line) != base_indent {
            continue;
        }
        if let Some((raw_k, raw_v)) = split_key_value(trimmed) {
            let k = unquote_key(raw_k);
            if k.is_empty() {
                continue;
            }
            if let Ok(v) = parse_inline_scalar(raw_v) {
                if !v.is_empty() {
                    out.insert(k, v);
                }
            }
        }
    }
}

fn parse_inline_flow_map(raw: &str, out: &mut BTreeMap<String, String>) {
    let inner = raw.trim().trim_start_matches('{').trim_end_matches('}');
    for entry in split_flow_items(inner) {
        if let Some((raw_k, raw_v)) = split_key_value(entry.trim()) {
            let k = unquote_key(raw_k);
            if !k.is_empty() {
                if let Ok(v) = parse_inline_scalar(raw_v) {
                    if !v.is_empty() {
                        out.insert(k, v);
                    }
                }
            }
        }
    }
}

pub(crate) fn parse_sequence_block(lines: &[&str]) -> Vec<String> {
    let mut items = Vec::new();
    for &line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('-') {
            if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                if let Ok(val) = parse_inline_scalar(rest) {
                    if !val.is_empty() {
                        items.push(val);
                    }
                }
            }
        }
    }
    items
}

fn parse_allowed_tools_inline(raw: &str) -> std::result::Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut items = Vec::new();
        for item in split_flow_items(inner) {
            let val = parse_inline_scalar(&item)?;
            if !val.is_empty() {
                items.push(val);
            }
        }
        Ok(items)
    } else {
        let scalar = parse_inline_scalar(trimmed)?;
        Ok(scalar.split_whitespace().map(|s| s.to_string()).collect())
    }
}

pub(crate) fn split_flow_items(inner: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => {
                current.push(ch);
                escaped = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                current.push(ch);
            }
            '\'' if !in_double => {
                in_single = !in_single;
                current.push(ch);
            }
            ',' if !in_single && !in_double => {
                let s = current.trim().to_string();
                if !s.is_empty() {
                    items.push(s);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let s = current.trim().to_string();
    if !s.is_empty() {
        items.push(s);
    }
    items
}

// ============================================================================
// Skill Discovery
// ============================================================================

pub(crate) fn sorted_subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    dirs
}

fn load_skill_from_dir(skill_dir: &Path, source: SkillSource) -> Option<DiscoveredSkill> {
    let skill_md = skill_dir.join(SKILL_FILENAME);
    if !skill_md.is_file() {
        return None;
    }

    let content = match std::fs::read_to_string(&skill_md) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(
                path = %skill_md.display(),
                error = %err,
                "failed to read SKILL.md; skipping skill"
            );
            return None;
        }
    };

    let frontmatter = match parse_skill_frontmatter(&content) {
        Ok(fm) => fm,
        Err(reason) => {
            tracing::warn!(
                path = %skill_md.display(),
                reason = %reason,
                "invalid SKILL.md frontmatter; skipping skill"
            );
            return None;
        }
    };

    let abs_skill_md = std::fs::canonicalize(&skill_md).unwrap_or(skill_md);
    let abs_skill_dir = abs_skill_md
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::fs::canonicalize(skill_dir).unwrap_or_else(|_| skill_dir.to_path_buf()));

    Some(DiscoveredSkill {
        frontmatter,
        skill_md_path: abs_skill_md,
        skill_dir: abs_skill_dir,
        source,
        db_ref: None,
    })
}

fn scan_skills_container(
    skills_dir: &Path,
    make_source: &dyn Fn() -> SkillSource,
    seen_names: &mut HashSet<String>,
    out: &mut Vec<DiscoveredSkill>,
) {
    if !skills_dir.is_dir() {
        return;
    }
    for candidate_dir in sorted_subdirs(skills_dir) {
        if let Some(skill) = load_skill_from_dir(&candidate_dir, make_source()) {
            if seen_names.insert(skill.frontmatter.name.clone()) {
                out.push(skill);
            }
        }
    }
}

pub(crate) fn scan_skills_in_dir(skills_dir: &Path, source: SkillSource) -> Vec<DiscoveredSkill> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    scan_skills_container(skills_dir, &|| source.clone(), &mut seen, &mut out);
    out.sort_by(|a, b| a.frontmatter.name.cmp(&b.frontmatter.name));
    out
}

/// Discovers skills inside a plugin root directory (`<plugins_dir>`), supporting both:
/// - Direct skills: `<plugins_dir>/skills/<name>/SKILL.md`
/// - Claude Code plugin bundles: `<plugins_dir>/<bundle>/skills/<name>/SKILL.md`
///
/// Respects `plugins_state.json` enable/disable state for both direct items and bundles.
/// Within the same plugin root, direct `skills/` take precedence over bundles, and
/// bundles are scanned in deterministic lexicographical order.
pub fn discover_skills_in_plugins_dir(plugins_dir: &Path, is_bot: bool) -> Vec<DiscoveredSkill> {
    if !plugins_dir.is_dir() {
        return Vec::new();
    }

    let state = crate::plugins::load_plugin_state(plugins_dir);
    let mut skills = Vec::new();
    let mut seen_names = HashSet::new();

    // 1. Direct skills: <plugins_dir>/skills/<name>/SKILL.md
    if state.is_enabled(crate::plugins::DIRECT_PLUGIN_ID) {
        let direct_skills_dir = plugins_dir.join("skills");
        scan_skills_container(
            &direct_skills_dir,
            &|| {
                if is_bot {
                    SkillSource::BotPlugin { bundle: None }
                } else {
                    SkillSource::SpacePlugin { bundle: None }
                }
            },
            &mut seen_names,
            &mut skills,
        );
    }

    // 2. Plugin bundles: <plugins_dir>/<bundle>/skills/<name>/SKILL.md
    for entry in sorted_subdirs(plugins_dir) {
        let Some(bundle_name) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if crate::plugins::is_reserved_plugin_entry(bundle_name) {
            continue;
        }
        if !state.is_enabled(bundle_name) {
            continue;
        }
        let bundle_skills_dir = entry.join("skills");
        let bundle_name_owned = bundle_name.to_string();
        scan_skills_container(
            &bundle_skills_dir,
            &|| {
                if is_bot {
                    SkillSource::BotPlugin {
                        bundle: Some(bundle_name_owned.clone()),
                    }
                } else {
                    SkillSource::SpacePlugin {
                        bundle: Some(bundle_name_owned.clone()),
                    }
                }
            },
            &mut seen_names,
            &mut skills,
        );
    }

    skills.sort_by(|a, b| a.frontmatter.name.cmp(&b.frontmatter.name));
    skills
}

/// Discovers workspace skills in `<working_dir>/.agents/skills/<name>/SKILL.md`.
pub fn discover_workspace_skills(working_dir: &Path) -> Vec<DiscoveredSkill> {
    let repo_skills_dir = working_dir.join(".agents").join("skills");
    let mut skills = Vec::new();
    let mut seen_names = HashSet::new();
    scan_skills_container(
        &repo_skills_dir,
        &|| SkillSource::Workspace,
        &mut seen_names,
        &mut skills,
    );
    skills.sort_by(|a, b| a.frontmatter.name.cmp(&b.frontmatter.name));
    skills
}

/// Discovers skills for a coding session:
/// - Space plugins (`<data_dir>/spaces/<space_id>/plugins/`) if `space_plugins_dir` is `Some`
/// - Workspace skills (`<working_dir>/.agents/skills/`)
///
/// Precedence: space plugins override workspace `.agents/skills/` on `name` collision.
/// Returned skills are sorted deterministically by `name`.
pub fn discover_coding_session_skills(
    space_plugins_dir: Option<&Path>,
    working_dir: &Path,
) -> Vec<DiscoveredSkill> {
    let mut skills = Vec::new();
    let mut seen_names = HashSet::new();

    if let Some(dir) = space_plugins_dir {
        for skill in discover_skills_in_plugins_dir(dir, false) {
            if seen_names.insert(skill.frontmatter.name.clone()) {
                skills.push(skill);
            }
        }
    }

    for skill in discover_workspace_skills(working_dir) {
        if seen_names.insert(skill.frontmatter.name.clone()) {
            skills.push(skill);
        }
    }

    skills.sort_by(|a, b| a.frontmatter.name.cmp(&b.frontmatter.name));
    skills
}

/// Discovers skills for a bot session (Space Maintainer Bot or root Ti Agent Bot).
///
/// Strictly isolated to `<data_dir>/bots/<bot_id>/plugins/` — never loads space plugins
/// or workspace `.agents/skills/`.
pub fn discover_bot_session_skills(bot_plugins_dir: &Path) -> Vec<DiscoveredSkill> {
    discover_skills_in_plugins_dir(bot_plugins_dir, true)
}

/// Discovers enabled skills for `profile_id` directly from SQLite (`agent_plugin_files` +
/// `agent_plugin_state`).
///
/// Precedence on `name` collision:
/// 1. Direct (`kind = "direct"`, `skills/<name>/SKILL.md`)
/// 2. Custom (`kind = "custom"`, `skills/<name>/SKILL.md`)
/// 3. Installed bundles (`kind = "installed"`, `<bundle>/skills/<name>/SKILL.md`) in lexicographical
///    order.
pub fn discover_skills_from_store(
    store: &SessionStore,
    profile_id: &str,
    is_bot: bool,
) -> Vec<DiscoveredSkill> {
    let state = crate::plugins::load_plugin_state_from_store(store, profile_id);
    let Ok(records) = store.list_plugin_files_with_content(profile_id, None) else {
        return Vec::new();
    };

    let mut skills = Vec::new();
    let mut seen_names = HashSet::new();

    let parse_and_push = |kind: &str,
                          path: &str,
                          content: &str,
                          source: SkillSource,
                          seen: &mut HashSet<String>,
                          out: &mut Vec<DiscoveredSkill>| {
        let frontmatter = match parse_skill_frontmatter(content) {
            Ok(fm) => fm,
            Err(reason) => {
                tracing::warn!(
                    profile_id,
                    kind,
                    path,
                    reason = %reason,
                    "invalid DB SKILL.md frontmatter; skipping skill"
                );
                return;
            }
        };
        if seen.insert(frontmatter.name.clone()) {
            let logical_md = PathBuf::from(path);
            let logical_dir = logical_md
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            out.push(DiscoveredSkill {
                frontmatter,
                skill_md_path: logical_md,
                skill_dir: logical_dir,
                source,
                db_ref: Some((kind.to_string(), path.to_string())),
            });
        }
    };

    // 1. Direct: kind='direct', path='skills/<name>/SKILL.md'
    if state.is_enabled(crate::plugins::DIRECT_PLUGIN_ID) {
        for rec in records.iter().filter(|r| r.kind == PLUGIN_KIND_DIRECT) {
            if is_direct_skill_md_path(&rec.path) {
                let src = if is_bot {
                    SkillSource::BotPlugin { bundle: None }
                } else {
                    SkillSource::SpacePlugin { bundle: None }
                };
                parse_and_push(
                    &rec.kind,
                    &rec.path,
                    &rec.content,
                    src,
                    &mut seen_names,
                    &mut skills,
                );
            }
        }
    }

    // 2. Custom: kind='custom', path='skills/<name>/SKILL.md'
    if state.is_enabled(crate::plugins::CUSTOM_PLUGIN_ID) {
        for rec in records.iter().filter(|r| r.kind == PLUGIN_KIND_CUSTOM) {
            if is_direct_skill_md_path(&rec.path) {
                let src = if is_bot {
                    SkillSource::BotPlugin {
                        bundle: Some(crate::plugins::CUSTOM_PLUGIN_ID.to_string()),
                    }
                } else {
                    SkillSource::SpacePlugin {
                        bundle: Some(crate::plugins::CUSTOM_PLUGIN_ID.to_string()),
                    }
                };
                parse_and_push(
                    &rec.kind,
                    &rec.path,
                    &rec.content,
                    src,
                    &mut seen_names,
                    &mut skills,
                );
            }
        }
    }

    // 3. Installed bundles: kind='installed', path='<bundle>/skills/<name>/SKILL.md'
    for rec in records.iter().filter(|r| r.kind == PLUGIN_KIND_INSTALLED) {
        if let Some(bundle_name) = installed_skill_md_bundle(&rec.path) {
            if crate::plugins::is_reserved_plugin_entry(bundle_name)
                || !state.is_enabled(bundle_name)
            {
                continue;
            }
            let src = if is_bot {
                SkillSource::BotPlugin {
                    bundle: Some(bundle_name.to_string()),
                }
            } else {
                SkillSource::SpacePlugin {
                    bundle: Some(bundle_name.to_string()),
                }
            };
            parse_and_push(
                &rec.kind,
                &rec.path,
                &rec.content,
                src,
                &mut seen_names,
                &mut skills,
            );
        }
    }

    skills.sort_by(|a, b| a.frontmatter.name.cmp(&b.frontmatter.name));
    skills
}

/// Returns `true` when `path` matches `skills/<skill_dir>/SKILL.md`.
pub(crate) fn is_direct_skill_md_path(path: &str) -> bool {
    let mut parts = path.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some("skills"), Some(skill_dir), Some(SKILL_FILENAME), None) if !skill_dir.is_empty()
    )
}

/// Returns `Some(bundle_name)` when `path` matches `<bundle>/skills/<skill_dir>/SKILL.md`.
pub(crate) fn installed_skill_md_bundle(path: &str) -> Option<&str> {
    let mut parts = path.split('/');
    match (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) {
        (Some(bundle), Some("skills"), Some(skill_dir), Some(SKILL_FILENAME), None)
            if !bundle.is_empty() && !skill_dir.is_empty() =>
        {
            Some(bundle)
        }
        _ => None,
    }
}

/// Discovers skills for a coding session from SQLite (space profile plugins) + workspace
/// `.agents/skills/` (space plugins override workspace skills on `name` collision).
pub fn discover_coding_session_skills_from_store(
    store: &SessionStore,
    space_id: &str,
    working_dir: &Path,
) -> Vec<DiscoveredSkill> {
    let profile_id = SessionStore::space_profile_id(space_id);
    let mut skills = Vec::new();
    let mut seen_names = HashSet::new();

    for skill in discover_skills_from_store(store, &profile_id, false) {
        if seen_names.insert(skill.frontmatter.name.clone()) {
            skills.push(skill);
        }
    }
    for skill in discover_workspace_skills(working_dir) {
        if seen_names.insert(skill.frontmatter.name.clone()) {
            skills.push(skill);
        }
    }

    skills.sort_by(|a, b| a.frontmatter.name.cmp(&b.frontmatter.name));
    skills
}

/// Discovers skills for a bot session strictly from SQLite (`bot:<bot_id>` profile only).
pub fn discover_bot_session_skills_from_store(
    store: &SessionStore,
    bot_id: &str,
) -> Vec<DiscoveredSkill> {
    let profile_id = SessionStore::bot_profile_id(bot_id);
    discover_skills_from_store(store, &profile_id, true)
}

// ============================================================================
// Progressive-Disclosure Prompt Formatting
// ============================================================================

/// Builds the `<available_skills>` system prompt section using progressive disclosure
/// (only metadata + `ti_plugins` reference for DB-backed skills or `SKILL.md` path for workspace
/// skills; never inlines full `SKILL.md` bodies).
///
/// Returns `None` when `skills` is empty.
pub fn build_available_skills_prompt(skills: &[DiscoveredSkill]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }

    let has_db_skills = skills.iter().any(|s| s.db_ref.is_some());
    let has_fs_skills = skills.iter().any(|s| s.db_ref.is_none());

    let mut out = String::from(
        "<available_skills>\n\
         The following Agent Skills are available in this session. Only their metadata is loaded below to keep context concise.\n",
    );
    if has_db_skills && has_fs_skills {
        out.push_str(
            "When a task matches a skill's description, load its full instructions using `ti_plugins` (`action: \"read\"`) for database-backed profile skills, or `read` on `SKILL.md` for workspace skills.\n",
        );
    } else if has_db_skills {
        out.push_str(
            "When a task matches a skill's description, use `ti_plugins` (`action: \"read\"`) with the listed `kind` and `path` to load its full `SKILL.md` instructions and any referenced files under `references/`, `scripts/`, or `assets/` on demand.\n",
        );
    } else {
        out.push_str(
            "When a task matches a skill's description, use `read` on its `SKILL.md` path to load the full instructions, and read any referenced files under its `references/`, `scripts/`, or `assets/` directories on demand.\n",
        );
    }

    for skill in skills {
        let single_line_desc = skill
            .frontmatter
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if let Some((ref kind, ref path)) = skill.db_ref {
            out.push_str(&format!(
                "\n- **{}** (`{}`) — {}\n  - load: `ti_plugins` (`action: \"read\"`, `kind: \"{}\"`, `path: \"{}\"`)\n",
                skill.frontmatter.name,
                skill.source.label(),
                single_line_desc,
                kind,
                path,
            ));
        } else {
            out.push_str(&format!(
                "\n- **{}** (`{}`) — {}\n  - path: `{}`\n",
                skill.frontmatter.name,
                skill.source.label(),
                single_line_desc,
                skill.skill_md_path.display(),
            ));
        }
    }

    out.push_str("</available_skills>");
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use horsie_core::new_id;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ti-skills-test-{label}-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_minimal_valid_frontmatter() {
        let md = "\
---
name: pdf-processing
description: Extract text and tables from PDF files.
---
# PDF Processing
Full instructions body here.
";
        let fm = parse_skill_frontmatter(md).unwrap();
        assert_eq!(fm.name, "pdf-processing");
        assert_eq!(fm.description, "Extract text and tables from PDF files.");
        assert_eq!(fm.license, None);
        assert_eq!(fm.compatibility, None);
        assert!(fm.allowed_tools.is_empty());
        assert!(fm.metadata.is_empty());
    }

    #[test]
    fn parse_full_frontmatter_with_quotes_multiline_and_unknown_fields() {
        let md = "\
---
name: \"code-reviewer\"
description: >
  Perform structured code reviews
  following team conventions.
license: 'Apache-2.0'
compatibility: Requires git and rg # inline comment
allowed-tools: Bash(git:*) Read Grep
metadata:
  author: ti-team
  version: \"1.2.0\"
unknown-scalar: ignored
unknown-nested:
  foo: bar
  items:
    - one
    - two
---
# Body
Secret body text that should never be inlined.
";
        let fm = parse_skill_frontmatter(md).unwrap();
        assert_eq!(fm.name, "code-reviewer");
        assert_eq!(
            fm.description,
            "Perform structured code reviews following team conventions."
        );
        assert_eq!(fm.license.as_deref(), Some("Apache-2.0"));
        assert_eq!(fm.compatibility.as_deref(), Some("Requires git and rg"));
        assert_eq!(fm.allowed_tools, vec!["Bash(git:*)", "Read", "Grep"]);
        assert_eq!(fm.metadata.get("author").map(String::as_str), Some("ti-team"));
        assert_eq!(fm.metadata.get("version").map(String::as_str), Some("1.2.0"));
    }

    #[test]
    fn parse_allowed_tools_sequence_and_underscore_alias() {
        let md = "\
---
name: db-helper
description: |
  Inspect SQLite schemas
  safely.
allowed_tools:
  - Read
  - \"Bash(sqlite3:*)\"
---
Body.
";
        let fm = parse_skill_frontmatter(md).unwrap();
        assert_eq!(fm.name, "db-helper");
        assert_eq!(fm.description, "Inspect SQLite schemas\nsafely.");
        assert_eq!(fm.allowed_tools, vec!["Read", "Bash(sqlite3:*)"]);
    }

    #[test]
    fn parse_rejects_missing_or_malformed_frontmatter() {
        // Missing delimiters
        assert!(parse_skill_frontmatter("# Just markdown\nNo frontmatter.").is_err());

        // Missing closing delimiter
        assert!(parse_skill_frontmatter("---\nname: a\ndescription: b\n").is_err());

        // Missing required name
        assert!(parse_skill_frontmatter("---\ndescription: only desc\n---\n").is_err());

        // Empty description
        assert!(parse_skill_frontmatter("---\nname: foo\ndescription: \"   \"\n---\n").is_err());

        // Malformed line
        assert!(parse_skill_frontmatter("---\nnot-a-kv-pair\n---\n").is_err());
    }

    #[test]
    fn discover_direct_and_bundle_skills_skips_invalid_gracefully() {
        let root = temp_dir("direct_and_bundle");
        let plugins_dir = root.join("plugins");

        // Direct skill: plugins/skills/zeta/SKILL.md
        let direct_dir = plugins_dir.join("skills").join("zeta");
        std::fs::create_dir_all(&direct_dir).unwrap();
        std::fs::write(
            direct_dir.join("SKILL.md"),
            "---\nname: zeta-skill\ndescription: Direct zeta skill.\n---\nFull zeta body.\n",
        )
        .unwrap();

        // Invalid direct skill (missing description) -> skipped gracefully
        let bad_dir = plugins_dir.join("skills").join("broken");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("SKILL.md"), "---\nname: broken\n---\n").unwrap();

        // Bundle skill: plugins/claude-pack/skills/alpha/SKILL.md
        let bundle_dir = plugins_dir.join("claude-pack").join("skills").join("alpha");
        std::fs::create_dir_all(&bundle_dir).unwrap();
        std::fs::write(
            bundle_dir.join("SKILL.md"),
            "---\nname: alpha-skill\ndescription: Bundle alpha skill.\n---\nFull alpha body.\n",
        )
        .unwrap();

        // Hidden directory should be ignored
        let hidden_dir = plugins_dir.join(".hidden").join("skills").join("secret");
        std::fs::create_dir_all(&hidden_dir).unwrap();
        std::fs::write(
            hidden_dir.join("SKILL.md"),
            "---\nname: hidden-skill\ndescription: Should be ignored.\n---\n",
        )
        .unwrap();

        let skills = discover_skills_in_plugins_dir(&plugins_dir, false);
        assert_eq!(skills.len(), 2);
        // Sorted deterministically by name: alpha-skill before zeta-skill
        assert_eq!(skills[0].frontmatter.name, "alpha-skill");
        assert_eq!(
            skills[0].source,
            SkillSource::SpacePlugin {
                bundle: Some("claude-pack".to_string())
            }
        );
        assert_eq!(skills[1].frontmatter.name, "zeta-skill");
        assert_eq!(skills[1].source, SkillSource::SpacePlugin { bundle: None });

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn coding_session_discovery_precedence_space_overrides_repo() {
        let root = temp_dir("precedence");
        let space_plugins = root.join("space_plugins");
        let working_dir = root.join("repo");

        // Shared name in space plugin
        let space_shared = space_plugins.join("skills").join("deploy");
        std::fs::create_dir_all(&space_shared).unwrap();
        std::fs::write(
            space_shared.join("SKILL.md"),
            "---\nname: deploy\ndescription: Space-level deploy workflow.\n---\nSpace body.\n",
        )
        .unwrap();

        // Same name in repo .agents/skills/
        let repo_shared = working_dir.join(".agents").join("skills").join("deploy");
        std::fs::create_dir_all(&repo_shared).unwrap();
        std::fs::write(
            repo_shared.join("SKILL.md"),
            "---\nname: deploy\ndescription: Repo-level deploy workflow.\n---\nRepo body.\n",
        )
        .unwrap();

        // Repo-only skill
        let repo_only = working_dir.join(".agents").join("skills").join("lint");
        std::fs::create_dir_all(&repo_only).unwrap();
        std::fs::write(
            repo_only.join("SKILL.md"),
            "---\nname: lint\ndescription: Run repo linter checks.\n---\nLint body.\n",
        )
        .unwrap();

        let skills = discover_coding_session_skills(Some(&space_plugins), &working_dir);
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].frontmatter.name, "deploy");
        assert_eq!(skills[0].frontmatter.description, "Space-level deploy workflow.");
        assert_eq!(skills[0].source, SkillSource::SpacePlugin { bundle: None });

        assert_eq!(skills[1].frontmatter.name, "lint");
        assert_eq!(skills[1].source, SkillSource::Workspace);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn progressive_disclosure_prompt_omits_body_and_includes_metadata() {
        let root = temp_dir("prompt_format");
        let skill_dir = root.join(".agents").join("skills").join("triage");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let body_sentinel = "SECRET_FULL_BODY_INSTRUCTIONS_SHOULD_NOT_APPEAR";
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!(
                "---\nname: issue-triage\ndescription: Classify and prioritize incoming issues.\n---\n\n# Detailed Instructions\n{body_sentinel}\n"
            ),
        )
        .unwrap();

        assert_eq!(build_available_skills_prompt(&[]), None);

        let skills = discover_workspace_skills(&root);
        let prompt = build_available_skills_prompt(&skills).unwrap();
        assert!(prompt.contains("<available_skills>"));
        assert!(prompt.contains("</available_skills>"));
        assert!(prompt.contains("**issue-triage** (`workspace`) — Classify and prioritize incoming issues."));
        assert!(prompt.contains(&skills[0].skill_md_path.display().to_string()));
        assert!(!prompt.contains(body_sentinel));

        let _ = std::fs::remove_dir_all(&root);
    }
}
