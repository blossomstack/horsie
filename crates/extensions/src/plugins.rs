//! Plugin System Phase 2: Claude Code-compatible plugin bundles, custom subagents (`agents/*.md`),
//! lifecycle hooks (`hooks/hooks.json`), per-scope enable/disable state, and local/git installation.
//!
//! Supported layouts under `<plugins_dir>` (strictly isolated per space `<data_dir>/spaces/<space_id>/plugins/`
//! and per bot `<data_dir>/bots/<bot_id>/plugins/`):
//! - Direct items:
//!   - `<plugins_dir>/skills/<name>/SKILL.md`
//!   - `<plugins_dir>/agents/<name>.md`
//!   - `<plugins_dir>/hooks/hooks.json`
//! - Plugin bundles:
//!   - `<plugins_dir>/<bundle>/.claude-plugin/plugin.json` (optional manifest)
//!   - `<plugins_dir>/<bundle>/skills/<name>/SKILL.md`
//!   - `<plugins_dir>/<bundle>/agents/<name>.md`
//!   - `<plugins_dir>/<bundle>/hooks/hooks.json`
//! - Enable/disable state:
//!   - `<plugins_dir>/plugins_state.json`

use crate::session_store::{
    PLUGIN_KIND_CUSTOM, PLUGIN_KIND_DIRECT, PLUGIN_KIND_INSTALLED, SessionStore,
    collect_plugin_text_files,
};
use crate::skills::{
    SkillSource, consume_block_scalar, consume_indented_block, extract_frontmatter_and_body,
    is_direct_skill_md_path, leading_indent, parse_block_scalar_header, parse_inline_scalar,
    parse_sequence_block, parse_skill_frontmatter, scan_skills_in_dir, sorted_subdirs,
    split_flow_items, split_key_value, unquote_key,
};
use async_trait::async_trait;
use horsie_core::{
    AgentEvent, Extension, ExtensionContext, Hook, HookAction, Message, PluginProfileOwner, Result,
    Role, SessionMeta, SubagentProfile, ToolCall, ToolResult,
};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// Filename storing per-scope plugin enable/disable state inside `<plugins_dir>`.
pub const PLUGIN_STATE_FILENAME: &str = "plugins_state.json";

/// Synthetic plugin ID used for direct `<plugins_dir>/{skills,agents,hooks}` items.
pub const DIRECT_PLUGIN_ID: &str = "__direct__";

/// Built-in plugin bundle ID for agent-authored skills, subagents, and hooks (`<plugins_dir>/custom/`).
pub const CUSTOM_PLUGIN_ID: &str = "custom";

/// Default timeout for command hooks when `timeout` is not specified in `hooks.json`.
pub const DEFAULT_HOOK_TIMEOUT_SECS: u64 = 15;

/// Maximum allowed hook timeout in seconds.
pub const MAX_HOOK_TIMEOUT_SECS: u64 = 300;

/// Returns `true` for reserved top-level directory names inside `<plugins_dir>`
/// that are not plugin bundle directories.
pub fn is_reserved_plugin_entry(name: &str) -> bool {
    name == "skills" || name == "agents" || name == "hooks" || name.starts_with('.')
}

// ============================================================================
// Enable / Disable State (`plugins_state.json`)
// ============================================================================

/// Persisted per-scope enable/disable state inside `<plugins_dir>/plugins_state.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginState {
    #[serde(default)]
    pub disabled: BTreeSet<String>,
}

impl PluginState {
    pub fn is_enabled(&self, plugin_id: &str) -> bool {
        !self.disabled.contains(plugin_id)
    }

    pub fn set_enabled(&mut self, plugin_id: &str, enabled: bool) {
        if enabled {
            self.disabled.remove(plugin_id);
        } else {
            self.disabled.insert(plugin_id.to_string());
        }
    }
}

/// Loads `plugins_state.json` from `plugins_dir`. Returns empty (all enabled) if missing or invalid.
pub fn load_plugin_state(plugins_dir: &Path) -> PluginState {
    let path = plugins_dir.join(PLUGIN_STATE_FILENAME);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return PluginState::default();
    };
    serde_json::from_str::<PluginState>(&raw).unwrap_or_else(|err| {
        tracing::warn!(
            path = %path.display(),
            error = %err,
            "failed to parse plugins_state.json; defaulting to all enabled"
        );
        PluginState::default()
    })
}

/// Persists `PluginState` to `<plugins_dir>/plugins_state.json`.
pub fn save_plugin_state(plugins_dir: &Path, state: &PluginState) -> std::io::Result<()> {
    std::fs::create_dir_all(plugins_dir)?;
    let path = plugins_dir.join(PLUGIN_STATE_FILENAME);
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)
}

/// Updates enable/disable state for a single plugin ID and persists `plugins_state.json`.
pub fn set_plugin_enabled(
    plugins_dir: &Path,
    plugin_id: &str,
    enabled: bool,
) -> std::io::Result<PluginState> {
    let mut state = load_plugin_state(plugins_dir);
    state.set_enabled(plugin_id, enabled);
    save_plugin_state(plugins_dir, &state)?;
    Ok(state)
}

/// Loads `PluginState` for `profile_id` from SQLite (`agent_plugin_state`).
/// Returns empty (all enabled) if absent or invalid.
pub fn load_plugin_state_from_store(store: &SessionStore, profile_id: &str) -> PluginState {
    let Ok(Some(raw)) = store.get_plugin_state(profile_id) else {
        return PluginState::default();
    };
    serde_json::from_str::<PluginState>(&raw).unwrap_or_else(|err| {
        tracing::warn!(
            profile_id,
            error = %err,
            "failed to parse agent_plugin_state JSON; defaulting to all enabled"
        );
        PluginState::default()
    })
}

/// Persists `PluginState` for `profile_id` in SQLite (`agent_plugin_state`).
pub fn save_plugin_state_to_store(
    store: &SessionStore,
    profile_id: &str,
    state: &PluginState,
) -> Result<()> {
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| horsie_core::AgentError::Storage(format!("failed to serialize plugin state: {e}")))?;
    store.set_plugin_state(profile_id, &json)
}

/// Updates enable/disable state for a single plugin ID in SQLite (`agent_plugin_state`).
pub fn set_plugin_enabled_in_store(
    store: &SessionStore,
    profile_id: &str,
    plugin_id: &str,
    enabled: bool,
) -> Result<PluginState> {
    let mut state = load_plugin_state_from_store(store, profile_id);
    state.set_enabled(plugin_id, enabled);
    save_plugin_state_to_store(store, profile_id, &state)?;
    Ok(state)
}

// ============================================================================
// Claude Code Plugin Bundle Manifest (`.claude-plugin/plugin.json`)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum PluginAuthor {
    Name(String),
    Object {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        email: Option<String>,
        #[serde(default)]
        url: Option<String>,
    },
}

impl PluginAuthor {
    pub fn display_name(&self) -> Option<String> {
        match self {
            PluginAuthor::Name(s) => {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            }
            PluginAuthor::Object { name, email, url } => name
                .as_deref()
                .or(email.as_deref())
                .or(url.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
        }
    }
}

/// Optional `.claude-plugin/plugin.json` manifest for a Claude Code-compatible plugin bundle.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginManifest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub author: Option<PluginAuthor>,
}

/// Loads `.claude-plugin/plugin.json` from `bundle_dir` if present and valid.
pub fn load_plugin_manifest(bundle_dir: &Path) -> Option<PluginManifest> {
    let path = bundle_dir.join(".claude-plugin").join("plugin.json");
    if !path.is_file() {
        return None;
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "failed to read plugin.json");
            return None;
        }
    };
    match serde_json::from_str::<PluginManifest>(&raw) {
        Ok(m) => Some(m),
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "invalid plugin.json");
            None
        }
    }
}

// ============================================================================
// Custom Subagents (`agents/*.md`)
// ============================================================================

/// Parsed YAML frontmatter of a custom subagent `agents/<name>.md` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentFrontmatter {
    pub name: String,
    pub description: String,
    pub tools: Option<Vec<String>>,
    pub model: Option<String>,
}

/// A discovered custom subagent profile ready for prompt injection and `subagent(agent: ...)` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSubagent {
    pub frontmatter: SubagentFrontmatter,
    /// Markdown body after the YAML frontmatter, used as the subagent's system prompt.
    pub system_prompt: String,
    pub agent_md_path: PathBuf,
    pub plugin_root: PathBuf,
    pub source: SkillSource,
}

/// Parses an `agents/<name>.md` file (YAML frontmatter + Markdown system prompt body).
///
/// Frontmatter fields:
/// - `name`: optional if `fallback_name` (file stem) is provided; required non-empty otherwise
/// - `description`: required non-empty string
/// - `tools`: optional list of tool names (YAML sequence, `[Read, Grep]`, or comma-separated `"read, grep"`)
/// - `model`: optional model ID override
pub fn parse_subagent_markdown(
    content: &str,
    fallback_name: Option<&str>,
) -> std::result::Result<(SubagentFrontmatter, String), String> {
    let (frontmatter_block, body) = extract_frontmatter_and_body(content)?;
    let lines: Vec<&str> = frontmatter_block.lines().collect();

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut tools: Option<Vec<String>> = None;
    let mut model: Option<String> = None;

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

        // Block scalar (`|`, `|-`, `>`, etc.)
        if let Some((style, chomp)) = parse_block_scalar_header(val_trimmed) {
            i += 1;
            let (block_val, next_i) = consume_block_scalar(&lines, i, style, chomp);
            i = next_i;
            match key.as_str() {
                "name" => name = Some(block_val),
                "description" => description = Some(block_val),
                "model" => model = Some(block_val),
                "tools" | "allowed-tools" | "allowed_tools" => {
                    let parsed = parse_tools_csv_or_ws(&block_val);
                    if !parsed.is_empty() {
                        tools = Some(parsed);
                    }
                }
                _ => {}
            }
            continue;
        }

        // Indented sequence / nested block
        if val_trimmed.is_empty() || val_trimmed.starts_with('#') {
            i += 1;
            let (nested_lines, next_i) = consume_indented_block(&lines, i);
            i = next_i;
            if matches!(key.as_str(), "tools" | "allowed-tools" | "allowed_tools") {
                let seq = parse_sequence_block(&nested_lines);
                if !seq.is_empty() {
                    tools = Some(seq);
                }
            }
            continue;
        }

        // Inline value
        i += 1;
        match key.as_str() {
            "tools" | "allowed-tools" | "allowed_tools" => {
                let parsed = parse_tools_inline(val_trimmed)?;
                if !parsed.is_empty() {
                    tools = Some(parsed);
                }
            }
            "name" => name = Some(parse_inline_scalar(val_trimmed)?),
            "description" => description = Some(parse_inline_scalar(val_trimmed)?),
            "model" => model = Some(parse_inline_scalar(val_trimmed)?),
            _ => {
                // Ignore unknown/extra frontmatter fields cleanly.
            }
        }
    }

    let resolved_name = name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            fallback_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        })
        .ok_or_else(|| "missing or empty required field `name`".to_string())?;

    let resolved_description = description
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing or empty required field `description`".to_string())?;

    let resolved_model = model
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("inherit"));

    Ok((
        SubagentFrontmatter {
            name: resolved_name,
            description: resolved_description,
            tools,
            model: resolved_model,
        },
        body.trim().to_string(),
    ))
}

fn parse_tools_inline(raw: &str) -> std::result::Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut items = Vec::new();
        for item in split_flow_items(inner) {
            let val = parse_inline_scalar(&item)?;
            let val = val.trim();
            if !val.is_empty() {
                items.push(val.to_string());
            }
        }
        Ok(items)
    } else {
        let scalar = parse_inline_scalar(trimmed)?;
        Ok(parse_tools_csv_or_ws(&scalar))
    }
}

fn parse_tools_csv_or_ws(raw: &str) -> Vec<String> {
    if raw.contains(',') {
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect()
    } else {
        raw.split_whitespace()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect()
    }
}

fn sorted_md_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        })
        .collect();
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    files
}

fn scan_agents_dir(
    agents_dir: &Path,
    plugin_root: &Path,
    source: SkillSource,
    seen_names: &mut HashSet<String>,
    out: &mut Vec<DiscoveredSubagent>,
) {
    if !agents_dir.is_dir() {
        return;
    }
    let abs_root = dunce::canonicalize(plugin_root).unwrap_or_else(|_| plugin_root.to_path_buf());
    for file_path in sorted_md_files(agents_dir) {
        let fallback_name = file_path.file_stem().and_then(|s| s.to_str());
        let content = match std::fs::read_to_string(&file_path) {
            Ok(c) => c,
            Err(err) => {
                tracing::warn!(
                    path = %file_path.display(),
                    error = %err,
                    "failed to read subagent markdown; skipping"
                );
                continue;
            }
        };
        let (frontmatter, system_prompt) = match parse_subagent_markdown(&content, fallback_name) {
            Ok(parsed) => parsed,
            Err(reason) => {
                tracing::warn!(
                    path = %file_path.display(),
                    reason = %reason,
                    "invalid subagent markdown frontmatter; skipping"
                );
                continue;
            }
        };
        let key = frontmatter.name.to_ascii_lowercase();
        if seen_names.insert(key) {
            let abs_path = dunce::canonicalize(&file_path).unwrap_or(file_path);
            out.push(DiscoveredSubagent {
                frontmatter,
                system_prompt,
                agent_md_path: abs_path,
                plugin_root: abs_root.clone(),
                source: source.clone(),
            });
        }
    }
}

/// Discovers enabled custom subagents (`agents/*.md`) in `<plugins_dir>`,
/// supporting both direct `agents/*.md` and `<bundle>/agents/*.md`.
///
/// Respects `plugins_state.json`. Direct agents take precedence over bundles on name collision.
pub fn discover_subagents_in_plugins_dir(
    plugins_dir: &Path,
    is_bot: bool,
) -> Vec<DiscoveredSubagent> {
    if !plugins_dir.is_dir() {
        return Vec::new();
    }

    let state = load_plugin_state(plugins_dir);
    let mut subagents = Vec::new();
    let mut seen_names = HashSet::new();

    // 1. Direct: <plugins_dir>/agents/*.md
    if state.is_enabled(DIRECT_PLUGIN_ID) {
        let src = if is_bot {
            SkillSource::BotPlugin { bundle: None }
        } else {
            SkillSource::SpacePlugin { bundle: None }
        };
        scan_agents_dir(
            &plugins_dir.join("agents"),
            plugins_dir,
            src,
            &mut seen_names,
            &mut subagents,
        );
    }

    // 2. Bundles: <plugins_dir>/<bundle>/agents/*.md
    for entry in sorted_subdirs(plugins_dir) {
        let Some(bundle_name) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_reserved_plugin_entry(bundle_name) || !state.is_enabled(bundle_name) {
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
        scan_agents_dir(
            &entry.join("agents"),
            &entry,
            src,
            &mut seen_names,
            &mut subagents,
        );
    }

    subagents.sort_by(|a, b| a.frontmatter.name.cmp(&b.frontmatter.name));
    subagents
}

/// Discovers custom subagents for a coding session (space plugins only).
pub fn discover_coding_session_subagents(
    space_plugins_dir: Option<&Path>,
) -> Vec<DiscoveredSubagent> {
    let Some(dir) = space_plugins_dir else {
        return Vec::new();
    };
    discover_subagents_in_plugins_dir(dir, false)
}

/// Discovers custom subagents for a bot session (bot plugins only — strictly isolated).
pub fn discover_bot_session_subagents(bot_plugins_dir: &Path) -> Vec<DiscoveredSubagent> {
    discover_subagents_in_plugins_dir(bot_plugins_dir, true)
}

fn is_direct_agent_md_path(path: &str) -> bool {
    let mut parts = path.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some("agents"), Some(file), None)
            if file.len() > 3 && file[file.len() - 3..].eq_ignore_ascii_case(".md")
    )
}

fn installed_agent_md_bundle(path: &str) -> Option<&str> {
    let mut parts = path.split('/');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(bundle), Some("agents"), Some(file), None)
            if !bundle.is_empty()
                && file.len() > 3
                && file[file.len() - 3..].eq_ignore_ascii_case(".md") =>
        {
            Some(bundle)
        }
        _ => None,
    }
}

/// Discovers enabled custom subagents (`agents/*.md`) for `profile_id` directly from SQLite
/// (`agent_plugin_files` + `agent_plugin_state`).
pub fn discover_subagents_from_store(
    store: &SessionStore,
    profile_id: &str,
    is_bot: bool,
) -> Vec<DiscoveredSubagent> {
    let state = load_plugin_state_from_store(store, profile_id);
    let Ok(records) = store.list_plugin_files_with_content(profile_id, None) else {
        return Vec::new();
    };

    let mut subagents = Vec::new();
    let mut seen_names = HashSet::new();

    let parse_and_push = |path: &str,
                          content: &str,
                          source: SkillSource,
                          seen: &mut HashSet<String>,
                          out: &mut Vec<DiscoveredSubagent>| {
        let fallback_name = Path::new(path).file_stem().and_then(|s| s.to_str());
        let (frontmatter, system_prompt) = match parse_subagent_markdown(content, fallback_name) {
            Ok(parsed) => parsed,
            Err(reason) => {
                tracing::warn!(
                    profile_id,
                    path,
                    reason = %reason,
                    "invalid DB subagent markdown frontmatter; skipping"
                );
                return;
            }
        };
        let key = frontmatter.name.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(DiscoveredSubagent {
                frontmatter,
                system_prompt,
                agent_md_path: PathBuf::from(path),
                plugin_root: PathBuf::new(),
                source,
            });
        }
    };

    // 1. Direct: kind='direct', path='agents/<name>.md'
    if state.is_enabled(DIRECT_PLUGIN_ID) {
        for rec in records.iter().filter(|r| r.kind == PLUGIN_KIND_DIRECT) {
            if is_direct_agent_md_path(&rec.path) {
                let src = if is_bot {
                    SkillSource::BotPlugin { bundle: None }
                } else {
                    SkillSource::SpacePlugin { bundle: None }
                };
                parse_and_push(&rec.path, &rec.content, src, &mut seen_names, &mut subagents);
            }
        }
    }

    // 2. Custom: kind='custom', path='agents/<name>.md'
    if state.is_enabled(CUSTOM_PLUGIN_ID) {
        for rec in records.iter().filter(|r| r.kind == PLUGIN_KIND_CUSTOM) {
            if is_direct_agent_md_path(&rec.path) {
                let src = if is_bot {
                    SkillSource::BotPlugin {
                        bundle: Some(CUSTOM_PLUGIN_ID.to_string()),
                    }
                } else {
                    SkillSource::SpacePlugin {
                        bundle: Some(CUSTOM_PLUGIN_ID.to_string()),
                    }
                };
                parse_and_push(&rec.path, &rec.content, src, &mut seen_names, &mut subagents);
            }
        }
    }

    // 3. Installed bundles: kind='installed', path='<bundle>/agents/<name>.md'
    for rec in records.iter().filter(|r| r.kind == PLUGIN_KIND_INSTALLED) {
        if let Some(bundle_name) = installed_agent_md_bundle(&rec.path) {
            if is_reserved_plugin_entry(bundle_name) || !state.is_enabled(bundle_name) {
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
            parse_and_push(&rec.path, &rec.content, src, &mut seen_names, &mut subagents);
        }
    }

    subagents.sort_by(|a, b| a.frontmatter.name.cmp(&b.frontmatter.name));
    subagents
}

/// Discovers custom subagents for a coding session from SQLite (`space:<space_id>` profile).
pub fn discover_coding_session_subagents_from_store(
    store: &SessionStore,
    space_id: &str,
) -> Vec<DiscoveredSubagent> {
    let profile_id = SessionStore::space_profile_id(space_id);
    discover_subagents_from_store(store, &profile_id, false)
}

/// Discovers custom subagents for a bot session from SQLite (`bot:<bot_id>` profile).
pub fn discover_bot_session_subagents_from_store(
    store: &SessionStore,
    bot_id: &str,
) -> Vec<DiscoveredSubagent> {
    let profile_id = SessionStore::bot_profile_id(bot_id);
    discover_subagents_from_store(store, &profile_id, true)
}

/// Formats discovered custom subagents into a concise `<available_subagents>` system prompt section.
pub fn build_available_subagents_prompt(subagents: &[DiscoveredSubagent]) -> Option<String> {
    if subagents.is_empty() {
        return None;
    }

    let mut out = String::new();
    out.push_str("<available_subagents>\n");
    out.push_str(
        "The following custom subagent profiles are available via the `subagent` tool.\n\
         Invoke a profile by passing `agent: \"<name>\"` along with `task: \"...\"` to `subagent`.\n\n",
    );
    for sub in subagents {
        let mut attrs = format!(
            "name=\"{}\" source=\"{}\"",
            escape_xml_attr(&sub.frontmatter.name),
            escape_xml_attr(&sub.source.label()),
        );
        if let Some(ref model) = sub.frontmatter.model {
            attrs.push_str(&format!(" model=\"{}\"", escape_xml_attr(model)));
        }
        if let Some(ref tools) = sub.frontmatter.tools {
            attrs.push_str(&format!(" tools=\"{}\"", escape_xml_attr(&tools.join(", "))));
        }
        out.push_str(&format!(
            "  <subagent {attrs}>\n    {}\n  </subagent>\n",
            escape_xml_text(&sub.frontmatter.description),
        ));
    }
    out.push_str("</available_subagents>");
    Some(out)
}

/// Resolves a named custom subagent profile (`agents/*.md`) for a parent session ID,
/// reading directly from SQLite (`agent_plugin_files` + `agent_plugin_state`) and strictly
/// isolating bot sessions (`bot:<bot_id>`) from coding sessions (`space:<space_id>`).
pub fn resolve_session_subagent_profile(
    store: &SessionStore,
    session_id: &str,
    agent_name: &str,
) -> Option<SubagentProfile> {
    let target = agent_name.trim();
    if target.is_empty() {
        return None;
    }

    let subagents = match store.session_plugin_profile_owner(session_id) {
        Some(PluginProfileOwner::Bot { bot_id }) => {
            discover_bot_session_subagents_from_store(store, &bot_id)
        }
        Some(PluginProfileOwner::Space { space_id }) => {
            discover_coding_session_subagents_from_store(store, &space_id)
        }
        None => Vec::new(),
    };

    subagents
        .into_iter()
        .find(|s| s.frontmatter.name.eq_ignore_ascii_case(target))
        .map(|s| SubagentProfile {
            name: s.frontmatter.name,
            description: s.frontmatter.description,
            system_prompt: s.system_prompt,
            allowed_tools: s.frontmatter.tools,
            model_id: s.frontmatter.model,
        })
}

fn escape_xml_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_xml_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// ============================================================================
// Lifecycle Hooks (`hooks/hooks.json`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HookEventKind {
    PreToolUse,
    PostToolUse,
    UserPromptSubmit,
    Stop,
    SessionStart,
}

impl HookEventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            HookEventKind::PreToolUse => "PreToolUse",
            HookEventKind::PostToolUse => "PostToolUse",
            HookEventKind::UserPromptSubmit => "UserPromptSubmit",
            HookEventKind::Stop => "Stop",
            HookEventKind::SessionStart => "SessionStart",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "PreToolUse" => Some(HookEventKind::PreToolUse),
            "PostToolUse" => Some(HookEventKind::PostToolUse),
            "UserPromptSubmit" => Some(HookEventKind::UserPromptSubmit),
            "Stop" => Some(HookEventKind::Stop),
            "SessionStart" => Some(HookEventKind::SessionStart),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookCommandDef {
    #[serde(rename = "type")]
    pub hook_type: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub timeout: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookMatcherEntry {
    #[serde(default)]
    pub matcher: Option<String>,
    #[serde(default)]
    pub hooks: Vec<HookCommandDef>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HooksConfig {
    pub description: Option<String>,
    pub events: BTreeMap<HookEventKind, Vec<HookMatcherEntry>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHook {
    pub event: HookEventKind,
    pub matcher: Option<String>,
    pub command: String,
    pub timeout_secs: u64,
    pub plugin_root: PathBuf,
    pub plugin_id: String,
}

/// Parses Claude Code's `hooks/hooks.json` schema.
///
/// Supports both:
/// - `{ "hooks": { "PreToolUse": [ ... ], "PostToolUse": [ ... ] } }`
/// - `{ "PreToolUse": [ ... ], "PostToolUse": [ ... ] }`
pub fn parse_hooks_json(raw: &str) -> std::result::Result<HooksConfig, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid hooks.json: {e}"))?;
    let Some(root_obj) = val.as_object() else {
        return Err("hooks.json root must be a JSON object".to_string());
    };

    let description = root_obj
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let hooks_obj = root_obj
        .get("hooks")
        .and_then(|v| v.as_object())
        .unwrap_or(root_obj);

    let mut events = BTreeMap::new();
    for (event_name, entries_val) in hooks_obj {
        let Some(kind) = HookEventKind::from_str(event_name) else {
            continue;
        };
        let entries: Vec<HookMatcherEntry> = serde_json::from_value(entries_val.clone())
            .map_err(|e| format!("invalid matcher entries for event `{event_name}`: {e}"))?;
        if !entries.is_empty() {
            events.insert(kind, entries);
        }
    }

    Ok(HooksConfig {
        description,
        events,
    })
}

fn load_hooks_from_file(
    hooks_json_path: &Path,
    plugin_root: &Path,
    plugin_id: &str,
) -> Vec<DiscoveredHook> {
    if !hooks_json_path.is_file() {
        return Vec::new();
    }
    let raw = match std::fs::read_to_string(hooks_json_path) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(
                path = %hooks_json_path.display(),
                error = %err,
                "failed to read hooks.json; skipping"
            );
            return Vec::new();
        }
    };
    let config = match parse_hooks_json(&raw) {
        Ok(c) => c,
        Err(reason) => {
            tracing::warn!(
                path = %hooks_json_path.display(),
                reason = %reason,
                "failed to parse hooks.json; skipping"
            );
            return Vec::new();
        }
    };

    let abs_root = dunce::canonicalize(plugin_root).unwrap_or_else(|_| plugin_root.to_path_buf());
    let mut out = Vec::new();
    for (event, entries) in config.events {
        for entry in entries {
            for cmd_def in entry.hooks {
                if !cmd_def.hook_type.eq_ignore_ascii_case("command") {
                    continue;
                }
                let Some(cmd) = cmd_def.command.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let timeout_secs = cmd_def
                    .timeout
                    .unwrap_or(DEFAULT_HOOK_TIMEOUT_SECS)
                    .clamp(1, MAX_HOOK_TIMEOUT_SECS);
                out.push(DiscoveredHook {
                    event,
                    matcher: entry.matcher.clone(),
                    command: cmd,
                    timeout_secs,
                    plugin_root: abs_root.clone(),
                    plugin_id: plugin_id.to_string(),
                });
            }
        }
    }
    out
}

/// Discovers enabled command hooks from `<plugins_dir>/hooks/hooks.json` and
/// `<plugins_dir>/<bundle>/hooks/hooks.json`, respecting `plugins_state.json`.
pub fn discover_hooks_in_plugins_dir(
    plugins_dir: &Path,
    event_filter: Option<HookEventKind>,
) -> Vec<DiscoveredHook> {
    if !plugins_dir.is_dir() {
        return Vec::new();
    }

    let state = load_plugin_state(plugins_dir);
    let mut hooks = Vec::new();

    // 1. Direct hooks: <plugins_dir>/hooks/hooks.json
    if state.is_enabled(DIRECT_PLUGIN_ID) {
        hooks.extend(load_hooks_from_file(
            &plugins_dir.join("hooks").join("hooks.json"),
            plugins_dir,
            DIRECT_PLUGIN_ID,
        ));
    }

    // 2. Bundle hooks: <plugins_dir>/<bundle>/hooks/hooks.json
    for entry in sorted_subdirs(plugins_dir) {
        let Some(bundle_name) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_reserved_plugin_entry(bundle_name) || !state.is_enabled(bundle_name) {
            continue;
        }
        hooks.extend(load_hooks_from_file(
            &entry.join("hooks").join("hooks.json"),
            &entry,
            bundle_name,
        ));
    }

    if let Some(target_event) = event_filter {
        hooks.retain(|h| h.event == target_event);
    }

    hooks
}

fn parse_discovered_hooks_from_json(
    raw: &str,
    plugin_root: &Path,
    plugin_id: &str,
) -> Vec<DiscoveredHook> {
    let config = match parse_hooks_json(raw) {
        Ok(c) => c,
        Err(reason) => {
            tracing::warn!(
                plugin_id,
                reason = %reason,
                "failed to parse DB hooks.json; skipping"
            );
            return Vec::new();
        }
    };

    let mut out = Vec::new();
    for (event, entries) in config.events {
        for entry in entries {
            for cmd_def in entry.hooks {
                if !cmd_def.hook_type.eq_ignore_ascii_case("command") {
                    continue;
                }
                let Some(cmd) = cmd_def
                    .command
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let timeout_secs = cmd_def
                    .timeout
                    .unwrap_or(DEFAULT_HOOK_TIMEOUT_SECS)
                    .clamp(1, MAX_HOOK_TIMEOUT_SECS);
                out.push(DiscoveredHook {
                    event,
                    matcher: entry.matcher.clone(),
                    command: cmd,
                    timeout_secs,
                    plugin_root: plugin_root.to_path_buf(),
                    plugin_id: plugin_id.to_string(),
                });
            }
        }
    }
    out
}

/// Discovers enabled command hooks for `profile_id` directly from SQLite
/// (`agent_plugin_files` + `agent_plugin_state`).
pub fn discover_hooks_from_store(
    store: &SessionStore,
    profile_id: &str,
    fallback_plugins_dir: &Path,
    event_filter: Option<HookEventKind>,
) -> Vec<DiscoveredHook> {
    let state = load_plugin_state_from_store(store, profile_id);
    let Ok(records) = store.list_plugin_files_with_content(profile_id, None) else {
        return Vec::new();
    };

    let mut hooks = Vec::new();

    // 1. Direct: kind='direct', path='hooks/hooks.json'
    if state.is_enabled(DIRECT_PLUGIN_ID) {
        for rec in records
            .iter()
            .filter(|r| r.kind == PLUGIN_KIND_DIRECT && r.path == "hooks/hooks.json")
        {
            hooks.extend(parse_discovered_hooks_from_json(
                &rec.content,
                fallback_plugins_dir,
                DIRECT_PLUGIN_ID,
            ));
        }
    }

    // 2. Custom: kind='custom', path='hooks/hooks.json'
    if state.is_enabled(CUSTOM_PLUGIN_ID) {
        for rec in records
            .iter()
            .filter(|r| r.kind == PLUGIN_KIND_CUSTOM && r.path == "hooks/hooks.json")
        {
            hooks.extend(parse_discovered_hooks_from_json(
                &rec.content,
                &fallback_plugins_dir.join(CUSTOM_PLUGIN_ID),
                CUSTOM_PLUGIN_ID,
            ));
        }
    }

    // 3. Installed bundles: kind='installed', path='<bundle>/hooks/hooks.json'
    for rec in records.iter().filter(|r| r.kind == PLUGIN_KIND_INSTALLED) {
        let mut parts = rec.path.split('/');
        if let (Some(bundle), Some("hooks"), Some("hooks.json"), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        {
            if is_reserved_plugin_entry(bundle) || !state.is_enabled(bundle) {
                continue;
            }
            hooks.extend(parse_discovered_hooks_from_json(
                &rec.content,
                &fallback_plugins_dir.join(bundle),
                bundle,
            ));
        }
    }

    if let Some(target_event) = event_filter {
        hooks.retain(|h| h.event == target_event);
    }

    hooks
}

/// Checks whether a hook's optional `matcher` pattern matches `target` (e.g. tool name).
///
/// Empty / `None` / `"*"` matches everything. Otherwise evaluated as a case-insensitive regex
/// (falling back to case-insensitive exact match if regex compilation fails).
pub fn hook_matcher_matches(matcher: Option<&str>, target: Option<&str>) -> bool {
    let Some(pattern) = matcher.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if pattern == "*" {
        return true;
    }
    let Some(value) = target else {
        return false;
    };
    match RegexBuilder::new(pattern).case_insensitive(true).build() {
        Ok(re) => re.is_match(value),
        Err(_) => pattern.eq_ignore_ascii_case(value),
    }
}

/// Hooks run through Git Bash on Windows (#HorsieDev/214), so they behave as on Unix. Without
/// Git Bash a hook can't run at all; treating that as "continue" would silently disable a
/// user's blocking PreToolUse hook, so there a hook execution error blocks instead. Unix (and
/// Windows with Git Bash) keep failing open.
fn hook_errors_fail_closed() -> bool {
    horsie_core::policy::shell_unavailable()
}

/// Outcome of executing a single command hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookExecutionOutcome {
    Allow,
    Block(String),
    TimedOut,
    Error(String),
}

/// Executes a single discovered command hook with JSON payload on stdin,
/// `TI_PLUGIN_ROOT` and `CLAUDE_PLUGIN_ROOT` env vars, and timeout enforcement.
pub async fn execute_command_hook(
    hook: &DiscoveredHook,
    payload: &Value,
    working_dir: Option<&Path>,
) -> HookExecutionOutcome {
    // Windows: `C:/...` survives unquoted use in the Git Bash command line (`\` would not).
    let root_str = if cfg!(windows) {
        std::borrow::Cow::Owned(hook.plugin_root.to_string_lossy().replace('\\', "/"))
    } else {
        hook.plugin_root.to_string_lossy()
    };
    let expanded_cmd = hook
        .command
        .replace("${CLAUDE_PLUGIN_ROOT}", &root_str)
        .replace("${HORSIE_PLUGIN_ROOT}", &root_str)
        .replace("${TI_PLUGIN_ROOT}", &root_str);

    // `sh -c` on Unix, Git Bash on Windows (as Claude Code runs hooks there).
    let mut cmd = match horsie_core::git_bash::shell_command(&expanded_cmd, false) {
        Ok(c) => tokio::process::Command::from(c),
        Err(err) => return HookExecutionOutcome::Error(format!("failed to spawn hook command: {err}")),
    };

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("HORSIE_PLUGIN_ROOT", &hook.plugin_root)
        .env("TI_PLUGIN_ROOT", &hook.plugin_root)
        .env("CLAUDE_PLUGIN_ROOT", &hook.plugin_root);

    if let Some(wd) = working_dir.filter(|p| p.is_dir()) {
        cmd.current_dir(wd);
    } else if hook.plugin_root.is_dir() {
        cmd.current_dir(&hook.plugin_root);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return HookExecutionOutcome::Error(format!("failed to spawn hook command: {err}"));
        }
    };

    // Write structured JSON payload on stdin.
    let payload_bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&payload_bytes).await;
        let _ = stdin.shutdown().await;
    }

    let timeout = Duration::from_secs(hook.timeout_secs);
    let pid = child.id();
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => {
            return HookExecutionOutcome::Error(format!("hook command failed: {err}"));
        }
        Err(_) => {
            // Dropping the child kills the Git Bash launcher only; take its children too.
            horsie_core::git_bash::kill_process_tree(pid).await;
            return HookExecutionOutcome::TimedOut;
        }
    };

    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if code == 2 {
        let reason = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("Blocked by plugin hook `{}` (exit code 2)", hook.plugin_id)
        };
        return HookExecutionOutcome::Block(reason);
    }

    if code == 0 {
        if let Some(reason) = parse_json_block_decision(&stdout) {
            return HookExecutionOutcome::Block(reason);
        }
        return HookExecutionOutcome::Allow;
    }

    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("exit code {code}")
    };
    HookExecutionOutcome::Error(format!(
        "hook `{}` exited with status {code}: {detail}",
        hook.plugin_id
    ))
}

fn parse_json_block_decision(stdout: &str) -> Option<String> {
    let trimmed = stdout.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;

    // 1. {"decision": "block", "reason": "..."}
    if val
        .get("decision")
        .and_then(|v| v.as_str())
        .is_some_and(|d| d.eq_ignore_ascii_case("block") || d.eq_ignore_ascii_case("deny"))
    {
        let reason = val
            .get("reason")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Blocked by plugin hook");
        return Some(reason.to_string());
    }

    // 2. {"continue": false, "stopReason" / "reason": "..."}
    if val.get("continue").and_then(|v| v.as_bool()) == Some(false) {
        let reason = val
            .get("stopReason")
            .or_else(|| val.get("reason"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Blocked by plugin hook (continue: false)");
        return Some(reason.to_string());
    }

    // 3. Claude Code hookSpecificOutput: {"hookSpecificOutput": {"permissionDecision": "deny", ...}}
    if let Some(specific) = val.get("hookSpecificOutput") {
        if specific
            .get("permissionDecision")
            .and_then(|v| v.as_str())
            .is_some_and(|d| d.eq_ignore_ascii_case("deny") || d.eq_ignore_ascii_case("block"))
        {
            let reason = specific
                .get("permissionDecisionReason")
                .or_else(|| val.get("reason"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Denied by plugin hook");
            return Some(reason.to_string());
        }
    }

    None
}

// ============================================================================
// PluginHooksExtension (bridges `hooks/hooks.json` into Horsie ExtensionHost)
// ============================================================================

struct PluginHooksHook {
    store: Arc<SessionStore>,
}

impl PluginHooksHook {
    /// Resolves `(profile_id, fallback_plugins_dir, working_dir)` for `session_id` with strict
    /// space vs. bot isolation.
    fn resolve_session_scope(&self, session_id: &str) -> Option<(String, PathBuf, Option<PathBuf>)> {
        let identity = self.store.resolve_session_identity(session_id).ok().flatten()?;
        let working_dir = Some(self.store.workspace_dir(&identity.space_id));
        Some(match identity.plugin_profile_owner() {
            PluginProfileOwner::Bot { bot_id } => (
                SessionStore::bot_profile_id(&bot_id),
                self.store.bot_plugins_dir(&bot_id),
                working_dir,
            ),
            PluginProfileOwner::Space { space_id } => (
                SessionStore::space_profile_id(&space_id),
                self.store.space_plugins_dir(&space_id),
                working_dir,
            ),
        })
    }

    async fn run_hooks_for_event(
        &self,
        session_id: &str,
        event: HookEventKind,
        matcher_target: Option<&str>,
        payload: Value,
        allow_block: bool,
    ) -> HookAction {
        let Some((profile_id, fallback_plugins_dir, working_dir)) =
            self.resolve_session_scope(session_id)
        else {
            return HookAction::Continue;
        };

        let hooks =
            discover_hooks_from_store(&self.store, &profile_id, &fallback_plugins_dir, Some(event));
        for hook in hooks {
            if !hook_matcher_matches(hook.matcher.as_deref(), matcher_target) {
                continue;
            }
            match execute_command_hook(&hook, &payload, working_dir.as_deref()).await {
                HookExecutionOutcome::Allow => {}
                HookExecutionOutcome::Block(reason) => {
                    if allow_block {
                        tracing::info!(
                            plugin = %hook.plugin_id,
                            event = event.as_str(),
                            session_id,
                            reason = %reason,
                            "plugin hook blocked action"
                        );
                        return HookAction::Block(reason);
                    }
                    tracing::info!(
                        plugin = %hook.plugin_id,
                        event = event.as_str(),
                        session_id,
                        reason = %reason,
                        "plugin hook returned block decision on non-blocking event"
                    );
                }
                HookExecutionOutcome::TimedOut => {
                    tracing::warn!(
                        plugin = %hook.plugin_id,
                        event = event.as_str(),
                        timeout_secs = hook.timeout_secs,
                        "plugin hook timed out"
                    );
                }
                HookExecutionOutcome::Error(err) => {
                    tracing::warn!(
                        plugin = %hook.plugin_id,
                        event = event.as_str(),
                        error = %err,
                        "plugin hook execution error"
                    );
                    if allow_block && hook_errors_fail_closed() {
                        return HookAction::Block(format!(
                            "Plugin hook `{}` failed, and hook errors block while Git Bash is missing: {err}",
                            hook.plugin_id
                        ));
                    }
                }
            }
        }

        HookAction::Continue
    }
}

#[async_trait]
impl Hook for PluginHooksHook {
    fn id(&self) -> &str {
        "ti.plugin_hooks"
    }

    async fn on_session_created(&self, meta: &SessionMeta) -> Result<()> {
        let wd = self
            .resolve_session_scope(&meta.id)
            .and_then(|(_, _, wd)| wd)
            .map(|p| p.to_string_lossy().to_string());
        let payload = json!({
            "event": HookEventKind::SessionStart.as_str(),
            "hook_event_name": HookEventKind::SessionStart.as_str(),
            "session_id": meta.id,
            "space_id": meta.space_id,
            "working_dir": wd,
        });
        let _ = self
            .run_hooks_for_event(
                &meta.id,
                HookEventKind::SessionStart,
                None,
                payload,
                false,
            )
            .await;
        Ok(())
    }

    async fn on_message_appended(&self, session_id: &str, message: &Message) -> Result<()> {
        if message.role != Role::User {
            return Ok(());
        }
        let wd = self
            .resolve_session_scope(session_id)
            .and_then(|(_, _, wd)| wd)
            .map(|p| p.to_string_lossy().to_string());
        let payload = json!({
            "event": HookEventKind::UserPromptSubmit.as_str(),
            "hook_event_name": HookEventKind::UserPromptSubmit.as_str(),
            "session_id": session_id,
            "prompt": message.plain_text(),
            "working_dir": wd,
        });
        let _ = self
            .run_hooks_for_event(
                session_id,
                HookEventKind::UserPromptSubmit,
                None,
                payload,
                false,
            )
            .await;
        Ok(())
    }

    async fn before_tool_call(
        &self,
        session_id: &str,
        call: &mut ToolCall,
    ) -> Result<HookAction> {
        let wd = self
            .resolve_session_scope(session_id)
            .and_then(|(_, _, wd)| wd)
            .map(|p| p.to_string_lossy().to_string());
        let payload = json!({
            "event": HookEventKind::PreToolUse.as_str(),
            "hook_event_name": HookEventKind::PreToolUse.as_str(),
            "session_id": session_id,
            "tool_name": call.name,
            "tool_call_id": call.id,
            "tool_input": call.arguments,
            "working_dir": wd,
        });
        Ok(self
            .run_hooks_for_event(
                session_id,
                HookEventKind::PreToolUse,
                Some(&call.name),
                payload,
                true,
            )
            .await)
    }

    async fn after_tool_call(
        &self,
        session_id: &str,
        call: &ToolCall,
        result: &mut ToolResult,
    ) -> Result<()> {
        let wd = self
            .resolve_session_scope(session_id)
            .and_then(|(_, _, wd)| wd)
            .map(|p| p.to_string_lossy().to_string());
        let payload = json!({
            "event": HookEventKind::PostToolUse.as_str(),
            "hook_event_name": HookEventKind::PostToolUse.as_str(),
            "session_id": session_id,
            "tool_name": call.name,
            "tool_call_id": call.id,
            "tool_input": call.arguments,
            "tool_result": {
                "content": result.text_summary(),
                "is_error": result.is_error,
            },
            "working_dir": wd,
        });
        let _ = self
            .run_hooks_for_event(
                session_id,
                HookEventKind::PostToolUse,
                Some(&call.name),
                payload,
                false,
            )
            .await;
        Ok(())
    }

    async fn on_event(&self, event: &AgentEvent) -> Result<()> {
        if let AgentEvent::TurnEnd {
            session_id,
            stop_reason,
        } = event
        {
            let wd = self
                .resolve_session_scope(session_id)
                .and_then(|(_, _, wd)| wd)
                .map(|p| p.to_string_lossy().to_string());
            let payload = json!({
                "event": HookEventKind::Stop.as_str(),
                "hook_event_name": HookEventKind::Stop.as_str(),
                "session_id": session_id,
                "stop_reason": format!("{stop_reason:?}"),
                "working_dir": wd,
            });
            let _ = self
                .run_hooks_for_event(session_id, HookEventKind::Stop, None, payload, false)
                .await;
        }
        Ok(())
    }
}

/// Extension that bridges Claude Code-compatible `hooks/hooks.json` command hooks
/// into Horsie's `ExtensionHost` lifecycle pipeline.
///
/// Register AFTER security gate extensions (such as `SpaceBotExtension`) so that
/// plugin hooks can only further restrict tool calls and never weaken built-in gates.
pub struct PluginHooksExtension {
    store: Arc<SessionStore>,
}

impl PluginHooksExtension {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl Extension for PluginHooksExtension {
    fn id(&self) -> &str {
        "ti.extension.plugin_hooks"
    }

    fn name(&self) -> &str {
        "Plugin Lifecycle Hooks (hooks/hooks.json)"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(PluginHooksHook {
            store: self.store.clone(),
        }));
        Ok(())
    }
}

// ============================================================================
// Unified Plugin Bundle Discovery (for UI & Inspection)
// ============================================================================

/// Summary of a discovered plugin bundle (or direct items) inside a scope's `<plugins_dir>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPlugin {
    /// Directory name for a bundle, `CUSTOM_PLUGIN_ID` (`"custom"`) for agent-authored custom plugins,
    /// or `DIRECT_PLUGIN_ID` (`"__direct__"`) for direct items.
    pub id: String,
    pub is_direct: bool,
    pub is_custom: bool,
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub author: Option<String>,
    pub root_dir: PathBuf,
    pub enabled: bool,
    pub skill_count: usize,
    pub subagent_count: usize,
    pub hook_count: usize,
    pub mcp_server_count: usize,
    pub skill_names: Vec<String>,
    pub subagent_names: Vec<String>,
    pub hook_events: Vec<String>,
    pub mcp_server_names: Vec<String>,
}

/// Discovers all plugin bundles and direct items inside `plugins_dir` (including disabled ones)
/// for display and management in the Space / Bot Plugin UI.
pub fn discover_plugins(plugins_dir: &Path, is_bot: bool) -> Vec<DiscoveredPlugin> {
    if !plugins_dir.is_dir() {
        return Vec::new();
    }

    let state = load_plugin_state(plugins_dir);
    let mut plugins = Vec::new();

    // 1. Direct items: <plugins_dir>/{skills, agents, hooks/hooks.json}
    let direct_src = if is_bot {
        SkillSource::BotPlugin { bundle: None }
    } else {
        SkillSource::SpacePlugin { bundle: None }
    };
    let direct_skills = scan_skills_in_dir(&plugins_dir.join("skills"), direct_src.clone());
    let mut direct_agents = Vec::new();
    let mut seen_direct_agents = HashSet::new();
    scan_agents_dir(
        &plugins_dir.join("agents"),
        plugins_dir,
        direct_src,
        &mut seen_direct_agents,
        &mut direct_agents,
    );
    let direct_hooks = load_hooks_from_file(
        &plugins_dir.join("hooks").join("hooks.json"),
        plugins_dir,
        DIRECT_PLUGIN_ID,
    );
    let direct_mcp = crate::mcp::load_mcp_servers_from_file(
        &plugins_dir.join(crate::mcp::MCP_CONFIG_FILENAME),
        plugins_dir,
        DIRECT_PLUGIN_ID,
        state.is_enabled(DIRECT_PLUGIN_ID),
    );

    if !direct_skills.is_empty()
        || !direct_agents.is_empty()
        || !direct_hooks.is_empty()
        || !direct_mcp.is_empty()
    {
        let mut hook_events: Vec<String> = direct_hooks
            .iter()
            .map(|h| h.event.as_str().to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        hook_events.sort();
        plugins.push(DiscoveredPlugin {
            id: DIRECT_PLUGIN_ID.to_string(),
            is_direct: true,
            is_custom: false,
            name: "Direct Plugins".to_string(),
            version: None,
            description: Some(
                "Unbundled skills/, agents/, hooks/hooks.json, and .mcp.json placed directly in the plugins directory."
                    .to_string(),
            ),
            author: None,
            root_dir: plugins_dir.to_path_buf(),
            enabled: state.is_enabled(DIRECT_PLUGIN_ID),
            skill_count: direct_skills.len(),
            subagent_count: direct_agents.len(),
            hook_count: direct_hooks.len(),
            mcp_server_count: direct_mcp.len(),
            skill_names: direct_skills
                .into_iter()
                .map(|s| s.frontmatter.name)
                .collect(),
            subagent_names: direct_agents
                .into_iter()
                .map(|a| a.frontmatter.name)
                .collect(),
            hook_events,
            mcp_server_names: direct_mcp.into_iter().map(|m| m.name).collect(),
        });
    }

    // 2. Plugin bundles: <plugins_dir>/<bundle>/
    //    `custom/` is treated as a first-class built-in bundle sorted ahead of third-party bundles.
    let mut custom_bundle: Option<DiscoveredPlugin> = None;
    let mut bundles = Vec::new();
    for entry in sorted_subdirs(plugins_dir) {
        let Some(bundle_id) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_reserved_plugin_entry(bundle_id) {
            continue;
        }

        let is_custom = bundle_id == CUSTOM_PLUGIN_ID;
        let manifest = load_plugin_manifest(&entry);
        let bundle_src = if is_bot {
            SkillSource::BotPlugin {
                bundle: Some(bundle_id.to_string()),
            }
        } else {
            SkillSource::SpacePlugin {
                bundle: Some(bundle_id.to_string()),
            }
        };
        let skills = scan_skills_in_dir(&entry.join("skills"), bundle_src.clone());
        let mut agents = Vec::new();
        let mut seen_agents = HashSet::new();
        scan_agents_dir(
            &entry.join("agents"),
            &entry,
            bundle_src,
            &mut seen_agents,
            &mut agents,
        );
        let hooks = load_hooks_from_file(
            &entry.join("hooks").join("hooks.json"),
            &entry,
            bundle_id,
        );
        let mcp_servers = crate::mcp::load_mcp_servers_from_file(
            &entry.join(crate::mcp::MCP_CONFIG_FILENAME),
            &entry,
            bundle_id,
            state.is_enabled(bundle_id),
        );

        // For `plugins/custom/`, only surface it when it contains at least one component.
        // For other bundles, skip unrelated subdirectories that have neither a manifest nor components.
        if is_custom {
            if skills.is_empty() && agents.is_empty() && hooks.is_empty() && mcp_servers.is_empty()
            {
                continue;
            }
        } else if manifest.is_none()
            && skills.is_empty()
            && agents.is_empty()
            && hooks.is_empty()
            && mcp_servers.is_empty()
        {
            continue;
        }

        let name = manifest
            .as_ref()
            .and_then(|m| m.name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(if is_custom { "Custom" } else { bundle_id })
            .to_string();
        let version = manifest
            .as_ref()
            .and_then(|m| m.version.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let description = manifest
            .as_ref()
            .and_then(|m| m.description.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                if is_custom {
                    Some("Agent-authored skills, subagents, and hooks.".to_string())
                } else {
                    None
                }
            });
        let author = manifest
            .as_ref()
            .and_then(|m| m.author.as_ref())
            .and_then(PluginAuthor::display_name);

        let hook_events: Vec<String> = hooks
            .iter()
            .map(|h| h.event.as_str().to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let enabled = state.is_enabled(bundle_id);
        let id = bundle_id.to_string();
        let discovered = DiscoveredPlugin {
            id,
            is_direct: false,
            is_custom,
            name,
            version,
            description,
            author,
            root_dir: entry,
            enabled,
            skill_count: skills.len(),
            subagent_count: agents.len(),
            hook_count: hooks.len(),
            mcp_server_count: mcp_servers.len(),
            skill_names: skills.into_iter().map(|s| s.frontmatter.name).collect(),
            subagent_names: agents.into_iter().map(|a| a.frontmatter.name).collect(),
            hook_events,
            mcp_server_names: mcp_servers.into_iter().map(|m| m.name).collect(),
        };
        if is_custom {
            custom_bundle = Some(discovered);
        } else {
            bundles.push(discovered);
        }
    }

    if let Some(custom) = custom_bundle {
        plugins.push(custom);
    }
    bundles.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    plugins.extend(bundles);
    plugins
}

/// Discovers all plugin bundles and direct items for `profile_id` directly from SQLite
/// (`agent_plugin_files` + `agent_plugin_state`), including disabled ones, for display and
/// management in the Space / Bot Plugin UI.
pub fn discover_plugins_from_store(
    store: &SessionStore,
    profile_id: &str,
    _is_bot: bool,
    fallback_plugins_dir: &Path,
) -> Vec<DiscoveredPlugin> {
    let state = load_plugin_state_from_store(store, profile_id);
    let Ok(records) = store.list_plugin_files_with_content(profile_id, None) else {
        return Vec::new();
    };
    if records.is_empty() {
        return Vec::new();
    }

    let mut plugins = Vec::new();

    // Helper to summarize a set of `(relative_path, content)` files belonging to a single bundle.
    let summarize_group = |bundle_id: &str,
                           is_direct: bool,
                           is_custom: bool,
                           root_dir: PathBuf,
                           files: &[(&str, &str)]|
     -> Option<DiscoveredPlugin> {
        let mut manifest: Option<PluginManifest> = None;
        let mut skill_names = Vec::new();
        let mut seen_skills = HashSet::new();
        let mut subagent_names = Vec::new();
        let mut seen_agents = HashSet::new();
        let mut hooks = Vec::new();
        let mut mcp_servers = Vec::new();

        for (rel, content) in files {
            if *rel == ".claude-plugin/plugin.json" {
                if let Ok(m) = serde_json::from_str::<PluginManifest>(content) {
                    manifest = Some(m);
                }
            } else if is_direct_skill_md_path(rel) {
                if let Ok(fm) = parse_skill_frontmatter(content) {
                    if seen_skills.insert(fm.name.clone()) {
                        skill_names.push(fm.name);
                    }
                }
            } else if is_direct_agent_md_path(rel) {
                let fallback = Path::new(rel).file_stem().and_then(|s| s.to_str());
                if let Ok((fm, _)) = parse_subagent_markdown(content, fallback) {
                    if seen_agents.insert(fm.name.to_ascii_lowercase()) {
                        subagent_names.push(fm.name);
                    }
                }
            } else if *rel == "hooks/hooks.json" {
                hooks.extend(parse_discovered_hooks_from_json(content, &root_dir, bundle_id));
            } else if *rel == crate::mcp::MCP_CONFIG_FILENAME {
                let config_path = root_dir.join(crate::mcp::MCP_CONFIG_FILENAME);
                if let Ok(parsed) = crate::mcp::parse_mcp_json(
                    content,
                    &root_dir,
                    &config_path,
                    bundle_id,
                    state.is_enabled(bundle_id),
                ) {
                    mcp_servers.extend(parsed);
                }
            }
        }

        if is_direct || is_custom {
            if skill_names.is_empty()
                && subagent_names.is_empty()
                && hooks.is_empty()
                && mcp_servers.is_empty()
            {
                return None;
            }
        } else if manifest.is_none()
            && skill_names.is_empty()
            && subagent_names.is_empty()
            && hooks.is_empty()
            && mcp_servers.is_empty()
        {
            return None;
        }

        skill_names.sort();
        subagent_names.sort();
        let hook_events: Vec<String> = hooks
            .iter()
            .map(|h| h.event.as_str().to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mcp_server_names: Vec<String> = mcp_servers.iter().map(|m| m.name.clone()).collect();

        let name = if is_direct {
            "Direct Plugins".to_string()
        } else {
            manifest
                .as_ref()
                .and_then(|m| m.name.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if is_custom { "Custom" } else { bundle_id })
                .to_string()
        };
        let version = manifest
            .as_ref()
            .and_then(|m| m.version.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let description = if is_direct {
            Some(
                "Unbundled skills/, agents/, hooks/hooks.json, and .mcp.json placed directly in the plugins directory."
                    .to_string(),
            )
        } else {
            manifest
                .as_ref()
                .and_then(|m| m.description.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| {
                    if is_custom {
                        Some("Agent-authored skills, subagents, and hooks.".to_string())
                    } else {
                        None
                    }
                })
        };
        let author = manifest
            .as_ref()
            .and_then(|m| m.author.as_ref())
            .and_then(PluginAuthor::display_name);

        Some(DiscoveredPlugin {
            id: bundle_id.to_string(),
            is_direct,
            is_custom,
            name,
            version,
            description,
            author,
            root_dir,
            enabled: state.is_enabled(bundle_id),
            skill_count: skill_names.len(),
            subagent_count: subagent_names.len(),
            hook_count: hooks.len(),
            mcp_server_count: mcp_server_names.len(),
            skill_names,
            subagent_names,
            hook_events,
            mcp_server_names,
        })
    };

    // 1. Direct items (kind == "direct")
    let direct_files: Vec<(&str, &str)> = records
        .iter()
        .filter(|r| r.kind == PLUGIN_KIND_DIRECT)
        .map(|r| (r.path.as_str(), r.content.as_str()))
        .collect();
    if let Some(direct) = summarize_group(
        DIRECT_PLUGIN_ID,
        true,
        false,
        fallback_plugins_dir.to_path_buf(),
        &direct_files,
    ) {
        plugins.push(direct);
    }

    // 2. Custom bundle (kind == "custom")
    let custom_files: Vec<(&str, &str)> = records
        .iter()
        .filter(|r| r.kind == PLUGIN_KIND_CUSTOM)
        .map(|r| (r.path.as_str(), r.content.as_str()))
        .collect();
    if let Some(custom) = summarize_group(
        CUSTOM_PLUGIN_ID,
        false,
        true,
        fallback_plugins_dir.join(CUSTOM_PLUGIN_ID),
        &custom_files,
    ) {
        plugins.push(custom);
    }

    // 3. Installed bundles (kind == "installed", grouped by first path segment)
    let mut by_bundle: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for rec in records.iter().filter(|r| r.kind == PLUGIN_KIND_INSTALLED) {
        if let Some((bundle_id, rel)) = rec.path.split_once('/') {
            if !bundle_id.is_empty() && !is_reserved_plugin_entry(bundle_id) {
                by_bundle
                    .entry(bundle_id)
                    .or_default()
                    .push((rel, rec.content.as_str()));
            }
        }
    }
    let mut bundles = Vec::new();
    for (bundle_id, files) in by_bundle {
        if let Some(discovered) = summarize_group(
            bundle_id,
            false,
            false,
            fallback_plugins_dir.join(bundle_id),
            &files,
        ) {
            bundles.push(discovered);
        }
    }
    bundles.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    plugins.extend(bundles);
    plugins
}

/// Installs a plugin bundle from a local folder path or Git URL directly into SQLite
/// (`agent_plugin_files` with `kind = "installed"`).
///
/// Returns the installed bundle name on success.
pub fn install_plugin_from_source_to_store(
    store: &SessionStore,
    profile_id: &str,
    source: &str,
) -> std::result::Result<String, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("Please enter a local folder path or Git URL.".to_string());
    }

    let (bundle_name, src_dir, cleanup_dir): (String, PathBuf, Option<PathBuf>) =
        if is_git_url(trimmed) {
            let bundle_name = derive_repo_name_from_url(trimmed)
                .ok_or_else(|| format!("Could not derive a valid plugin name from URL '{trimmed}'."))?;
            let staging = std::env::temp_dir().join(format!("ti-plugin-install-{}", horsie_core::new_id()));
            let output = std::process::Command::new("git")
                .arg("clone")
                .arg("--depth")
                .arg("1")
                .arg(trimmed)
                .arg(&staging)
                .output()
                .map_err(|e| format!("Failed to invoke git: {e}"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                let _ = std::fs::remove_dir_all(&staging);
                return Err(if stderr.is_empty() {
                    format!("git clone failed with status {}", output.status)
                } else {
                    format!("git clone failed: {stderr}")
                });
            }
            (bundle_name, staging.clone(), Some(staging))
        } else {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let cwd = std::env::current_dir().ok();
            let src_path = horsie_core::expand_and_normalize_path(
                trimmed,
                home.as_deref(),
                cwd.as_deref(),
            );
            if !src_path.exists() {
                return Err(format!("Path does not exist: {}", src_path.display()));
            }
            if !src_path.is_dir() {
                return Err(format!(
                    "Source path must be a directory: {}",
                    src_path.display()
                ));
            }
            let folder_name = src_path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(sanitize_bundle_dir_name)
                .or_else(|| {
                    load_plugin_manifest(&src_path)
                        .and_then(|m| m.name)
                        .and_then(|n| sanitize_bundle_dir_name(&n))
                })
                .ok_or_else(|| {
                    format!(
                        "Could not derive a valid plugin folder name from {}",
                        src_path.display()
                    )
                })?;
            (folder_name, src_path, None)
        };

    // Check if bundle already exists in DB
    let prefix = format!("{bundle_name}/");
    let existing = store
        .list_plugin_files(profile_id, Some(PLUGIN_KIND_INSTALLED))
        .map_err(|e| format!("Failed to inspect installed plugins: {e}"))?;
    if existing.iter().any(|f| f.path.starts_with(&prefix)) {
        if let Some(dir) = cleanup_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        return Err(format!("Plugin '{bundle_name}' is already installed."));
    }

    let files = collect_plugin_text_files(&src_dir, Some(&bundle_name));
    if let Some(dir) = cleanup_dir {
        let _ = std::fs::remove_dir_all(dir);
    }
    if files.is_empty() {
        return Err(format!(
            "Plugin '{bundle_name}' contains no readable text files."
        ));
    }

    store
        .write_plugin_files_batch(profile_id, PLUGIN_KIND_INSTALLED, &files)
        .map_err(|e| format!("Failed to store plugin files: {e}"))?;

    Ok(bundle_name)
}

// ============================================================================
// Ephemeral Plugin Materialization for External CLIs
// ============================================================================

/// Ephemeral `0700` temp directory containing materialized plugin bundles from SQLite for a
/// single external CLI process (e.g. Claude Code `--plugin-dir`). Removed automatically on drop.
pub struct EphemeralPluginDir {
    root: PathBuf,
    bundle_dirs: Vec<PathBuf>,
}

impl EphemeralPluginDir {
    pub fn root_path(&self) -> &Path {
        &self.root
    }

    pub fn bundle_dirs(&self) -> &[PathBuf] {
        &self.bundle_dirs
    }
}

impl Drop for EphemeralPluginDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Materializes all enabled plugin bundles for `profile_id` from SQLite into an ephemeral `0700`
/// temporary directory. Returns `Ok(None)` when the profile has no enabled plugin files.
pub fn materialize_ephemeral_plugins(
    store: &SessionStore,
    profile_id: &str,
) -> Result<Option<EphemeralPluginDir>> {
    let state = load_plugin_state_from_store(store, profile_id);
    let records = store.list_plugin_files_with_content(profile_id, None)?;
    if records.is_empty() {
        return Ok(None);
    }

    // Group enabled files by bundle directory name, re-validating every DB path defensively
    // before joining onto the ephemeral filesystem root.
    let mut by_bundle: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for rec in records {
        let Ok(norm_path) = crate::session_store::normalize_plugin_path(&rec.path) else {
            tracing::warn!(
                profile_id,
                kind = %rec.kind,
                path = %rec.path,
                "skipping invalid plugin path during ephemeral materialization"
            );
            continue;
        };
        match rec.kind.as_str() {
            PLUGIN_KIND_DIRECT => {
                if state.is_enabled(DIRECT_PLUGIN_ID) {
                    by_bundle
                        .entry(DIRECT_PLUGIN_ID.to_string())
                        .or_default()
                        .push((norm_path, rec.content));
                }
            }
            PLUGIN_KIND_CUSTOM => {
                if state.is_enabled(CUSTOM_PLUGIN_ID) {
                    by_bundle
                        .entry(CUSTOM_PLUGIN_ID.to_string())
                        .or_default()
                        .push((norm_path, rec.content));
                }
            }
            PLUGIN_KIND_INSTALLED => {
                if let Some((bundle_id, rel)) = norm_path.split_once('/') {
                    let Ok(norm_rel) = crate::session_store::normalize_plugin_path(rel) else {
                        continue;
                    };
                    if !bundle_id.is_empty()
                        && !is_reserved_plugin_entry(bundle_id)
                        && state.is_enabled(bundle_id)
                    {
                        by_bundle
                            .entry(bundle_id.to_string())
                            .or_default()
                            .push((norm_rel, rec.content));
                    }
                }
            }
            _ => {}
        }
    }

    if by_bundle.is_empty() {
        return Ok(None);
    }

    let root = std::env::temp_dir().join(format!("ti-plugins-{}", horsie_core::new_id()));
    std::fs::create_dir_all(&root).map_err(|e| {
        horsie_core::AgentError::Provider(format!("failed to create ephemeral plugins dir: {e}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700));
    }

    let mut bundle_dirs = Vec::new();
    for (bundle_id, files) in by_bundle {
        let bundle_dir = root.join(&bundle_id);
        std::fs::create_dir_all(&bundle_dir).map_err(|e| {
            let _ = std::fs::remove_dir_all(&root);
            horsie_core::AgentError::Provider(format!(
                "failed to create ephemeral plugin bundle dir '{bundle_id}': {e}"
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&bundle_dir, std::fs::Permissions::from_mode(0o700));
        }

        let mut has_manifest = false;
        for (rel_path, content) in &files {
            if rel_path == ".claude-plugin/plugin.json" {
                has_manifest = true;
            }
            let target = bundle_dir.join(rel_path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    let _ = std::fs::remove_dir_all(&root);
                    horsie_core::AgentError::Provider(format!(
                        "failed to create ephemeral plugin parent dir: {e}"
                    ))
                })?;
            }
            std::fs::write(&target, content).map_err(|e| {
                let _ = std::fs::remove_dir_all(&root);
                horsie_core::AgentError::Provider(format!(
                    "failed to write ephemeral plugin file '{rel_path}': {e}"
                ))
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if rel_path.starts_with("scripts/") || rel_path.ends_with(".sh") {
                    0o700
                } else {
                    0o600
                };
                let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode));
            }
        }

        // Ensure a minimal `.claude-plugin/plugin.json` exists so Claude Code `--plugin-dir`
        // recognizes custom/direct bundles cleanly.
        if !has_manifest {
            let meta_dir = bundle_dir.join(".claude-plugin");
            let _ = std::fs::create_dir_all(&meta_dir);
            let manifest = json!({
                "name": if bundle_id == DIRECT_PLUGIN_ID { "ti-direct" } else { bundle_id.as_str() },
                "version": "1.0.0",
                "description": "Horsie profile plugin bundle"
            });
            let manifest_path = meta_dir.join("plugin.json");
            let _ = std::fs::write(
                &manifest_path,
                serde_json::to_string_pretty(&manifest).unwrap_or_default(),
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&meta_dir, std::fs::Permissions::from_mode(0o700));
                let _ = std::fs::set_permissions(
                    &manifest_path,
                    std::fs::Permissions::from_mode(0o600),
                );
            }
        }

        bundle_dirs.push(bundle_dir);
    }

    Ok(Some(EphemeralPluginDir { root, bundle_dirs }))
}

/// Resolves the profile (`bot:<bot_id>` or `space:<space_id>`) for `session_id` and materializes
/// its enabled plugins from SQLite into an ephemeral `0700` temp directory.
pub fn materialize_ephemeral_plugins_for_session(
    store: &SessionStore,
    session_id: &str,
) -> Result<Option<EphemeralPluginDir>> {
    let profile_id = match store.session_plugin_profile_owner(session_id) {
        Some(PluginProfileOwner::Bot { bot_id }) => SessionStore::bot_profile_id(&bot_id),
        Some(PluginProfileOwner::Space { space_id }) => SessionStore::space_profile_id(&space_id),
        None => return Ok(None),
    };
    materialize_ephemeral_plugins(store, &profile_id)
}

// ============================================================================
// Plugin Installer (Local Folder or Git URL)
// ============================================================================

/// Installs a plugin bundle into `plugins_dir` from either a local folder path or a Git URL.
///
/// Returns the installed bundle directory name on success.
pub fn install_plugin_from_source(
    plugins_dir: &Path,
    source: &str,
) -> std::result::Result<String, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("Please enter a local folder path or Git URL.".to_string());
    }

    std::fs::create_dir_all(plugins_dir)
        .map_err(|e| format!("Failed to create plugins directory: {e}"))?;

    if is_git_url(trimmed) {
        install_plugin_from_git(plugins_dir, trimmed)
    } else {
        install_plugin_from_local_dir(plugins_dir, trimmed)
    }
}

fn is_git_url(source: &str) -> bool {
    source.starts_with("http://")
        || source.starts_with("https://")
        || source.starts_with("git@")
        || source.starts_with("ssh://")
        || source.ends_with(".git")
}

fn sanitize_bundle_dir_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .trim_end_matches(".git")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(|c| c == '-' || c == '.').to_string();
    if cleaned.is_empty() || is_reserved_plugin_entry(&cleaned) || cleaned == CUSTOM_PLUGIN_ID {
        None
    } else {
        Some(cleaned)
    }
}

fn derive_repo_name_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let last_segment = trimmed.rsplit(['/', ':']).next()?;
    sanitize_bundle_dir_name(last_segment)
}

fn install_plugin_from_git(
    plugins_dir: &Path,
    url: &str,
) -> std::result::Result<String, String> {
    let bundle_name = derive_repo_name_from_url(url)
        .ok_or_else(|| format!("Could not derive a valid plugin name from URL '{url}'."))?;
    let dest_dir = plugins_dir.join(&bundle_name);
    if dest_dir.exists() {
        return Err(format!(
            "Plugin '{bundle_name}' is already installed at {}.",
            dest_dir.display()
        ));
    }

    let output = std::process::Command::new("git")
        .arg("clone")
        .arg("--depth")
        .arg("1")
        .arg(url)
        .arg(&dest_dir)
        .output()
        .map_err(|e| format!("Failed to invoke git: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = std::fs::remove_dir_all(&dest_dir);
        return Err(if stderr.is_empty() {
            format!("git clone failed with status {}", output.status)
        } else {
            format!("git clone failed: {stderr}")
        });
    }

    Ok(bundle_name)
}

fn install_plugin_from_local_dir(
    plugins_dir: &Path,
    raw_path: &str,
) -> std::result::Result<String, String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    let src_path = horsie_core::expand_and_normalize_path(
        raw_path,
        home.as_deref(),
        cwd.as_deref(),
    );
    if !src_path.exists() {
        return Err(format!("Path does not exist: {}", src_path.display()));
    }
    if !src_path.is_dir() {
        return Err(format!(
            "Source path must be a directory: {}",
            src_path.display()
        ));
    }

    let folder_name = src_path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(sanitize_bundle_dir_name)
        .or_else(|| {
            load_plugin_manifest(&src_path)
                .and_then(|m| m.name)
                .and_then(|n| sanitize_bundle_dir_name(&n))
        })
        .ok_or_else(|| {
            format!(
                "Could not derive a valid plugin folder name from {}",
                src_path.display()
            )
        })?;

    let dest_dir = plugins_dir.join(&folder_name);
    if dest_dir.exists() {
        return Err(format!(
            "Plugin '{folder_name}' is already installed at {}.",
            dest_dir.display()
        ));
    }

    if let (Ok(canon_src), Ok(canon_plugins)) = (
        std::fs::canonicalize(&src_path),
        std::fs::canonicalize(plugins_dir),
    ) {
        if canon_plugins.starts_with(&canon_src) {
            return Err("Cannot install a directory that contains the plugins folder itself.".to_string());
        }
    }

    copy_dir_recursive(&src_path, &dest_dir).map_err(|e| {
        let _ = std::fs::remove_dir_all(&dest_dir);
        format!("Failed to copy plugin directory: {e}")
    })?;

    Ok(folder_name)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let file_name = entry.file_name();
        // Skip `.git` metadata when copying a local folder.
        if file_name == ".git" {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&file_name);
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            std::fs::copy(&src_path, &dst_path)?;
            #[cfg(unix)]
            {
                if let Ok(meta) = std::fs::metadata(&src_path) {
                    let _ = std::fs::set_permissions(&dst_path, meta.permissions());
                }
            }
        }
    }
    Ok(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{discover_bot_session_skills, discover_coding_session_skills};
    use horsie_core::{AgentRunConfig, ClassifierConfig, PermissionMode, new_id};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ti-plugins-{label}-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn parses_plugin_manifest_with_string_and_object_author() {
        let dir = temp_dir("manifest");
        write_file(
            &dir.join(".claude-plugin/plugin.json"),
            r#"{
                "name": "code-reviewer",
                "version": "1.2.3",
                "description": "Automated code review bundle",
                "author": { "name": "Acme Dev", "email": "dev@acme.test" }
            }"#,
        );
        let manifest = load_plugin_manifest(&dir).expect("manifest should load");
        assert_eq!(manifest.name.as_deref(), Some("code-reviewer"));
        assert_eq!(manifest.version.as_deref(), Some("1.2.3"));
        assert_eq!(
            manifest.description.as_deref(),
            Some("Automated code review bundle")
        );
        assert_eq!(
            manifest.author.as_ref().and_then(PluginAuthor::display_name).as_deref(),
            Some("Acme Dev")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_subagent_markdown_frontmatter_and_body() {
        let md = r#"---
name: security-auditor
description: Audits code for security vulnerabilities
tools: Read, Grep, Bash
model: claude-sonnet-4-5
---

You are a meticulous security auditor.
Focus on authentication, injection, and privilege boundaries.
"#;
        let (fm, body) = parse_subagent_markdown(md, Some("fallback")).unwrap();
        assert_eq!(fm.name, "security-auditor");
        assert_eq!(fm.description, "Audits code for security vulnerabilities");
        assert_eq!(
            fm.tools,
            Some(vec![
                "Read".to_string(),
                "Grep".to_string(),
                "Bash".to_string()
            ])
        );
        assert_eq!(fm.model.as_deref(), Some("claude-sonnet-4-5"));
        assert!(body.contains("meticulous security auditor"));

        // YAML list + fallback name from file stem
        let md_list = r#"---
description: Fast explorer
tools:
  - read
  - bash
---
Explore files quickly.
"#;
        let (fm2, body2) = parse_subagent_markdown(md_list, Some("fast-explorer")).unwrap();
        assert_eq!(fm2.name, "fast-explorer");
        assert_eq!(fm2.tools, Some(vec!["read".to_string(), "bash".to_string()]));
        assert_eq!(body2, "Explore files quickly.");
    }

    #[test]
    fn enable_disable_state_filters_skills_subagents_and_hooks() {
        let plugins_dir = temp_dir("enable-disable");
        let work_dir = temp_dir("work");

        // Seed a full Claude Code bundle `alpha-pack`
        let bundle = plugins_dir.join("alpha-pack");
        write_file(
            &bundle.join(".claude-plugin/plugin.json"),
            r#"{"name": "Alpha Pack", "version": "0.4.0", "description": "Test pack"}"#,
        );
        write_file(
            &bundle.join("skills/lint-helper/SKILL.md"),
            "---\nname: lint-helper\ndescription: Helps lint code\n---\n# Lint\n",
        );
        write_file(
            &bundle.join("agents/reviewer.md"),
            "---\nname: reviewer\ndescription: Reviews diffs\ntools: [read]\n---\nReview carefully.\n",
        );
        write_file(
            &bundle.join("hooks/hooks.json"),
            r#"{"hooks": {"PreToolUse": [{"matcher": "bash", "hooks": [{"type": "command", "command": "exit 0"}]}]}}"#,
        );

        // Initially enabled: all components discovered
        assert_eq!(discover_coding_session_skills(Some(&plugins_dir), &work_dir).len(), 1);
        assert_eq!(discover_coding_session_subagents(Some(&plugins_dir)).len(), 1);
        assert_eq!(discover_hooks_in_plugins_dir(&plugins_dir, Some(HookEventKind::PreToolUse)).len(), 1);

        let ui_list = discover_plugins(&plugins_dir, false);
        assert_eq!(ui_list.len(), 1);
        assert!(ui_list[0].enabled);
        assert_eq!(ui_list[0].name, "Alpha Pack");
        assert_eq!(ui_list[0].version.as_deref(), Some("0.4.0"));
        assert_eq!(ui_list[0].skill_count, 1);
        assert_eq!(ui_list[0].subagent_count, 1);
        assert_eq!(ui_list[0].hook_count, 1);

        // Disable `alpha-pack`
        set_plugin_enabled(&plugins_dir, "alpha-pack", false).unwrap();
        assert!(discover_coding_session_skills(Some(&plugins_dir), &work_dir).is_empty());
        assert!(discover_coding_session_subagents(Some(&plugins_dir)).is_empty());
        assert!(discover_hooks_in_plugins_dir(&plugins_dir, Some(HookEventKind::PreToolUse)).is_empty());

        let ui_list_disabled = discover_plugins(&plugins_dir, false);
        assert_eq!(ui_list_disabled.len(), 1);
        assert!(!ui_list_disabled[0].enabled);

        // Re-enable `alpha-pack`
        set_plugin_enabled(&plugins_dir, "alpha-pack", true).unwrap();
        assert_eq!(discover_coding_session_skills(Some(&plugins_dir), &work_dir).len(), 1);
        assert_eq!(discover_coding_session_subagents(Some(&plugins_dir)).len(), 1);
        assert_eq!(discover_hooks_in_plugins_dir(&plugins_dir, Some(HookEventKind::PreToolUse)).len(), 1);

        let _ = std::fs::remove_dir_all(&plugins_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[test]
    fn install_plugin_from_local_folder_copies_bundle() {
        let src_parent = temp_dir("install-src");
        let src_bundle = src_parent.join("my-local-plugin");
        write_file(
            &src_bundle.join(".claude-plugin/plugin.json"),
            r#"{"name": "My Local Plugin", "version": "1.0.0"}"#,
        );
        write_file(
            &src_bundle.join("agents/helper.md"),
            "---\nname: helper\ndescription: Local helper\n---\nHelp!\n",
        );

        let plugins_dir = temp_dir("install-dest");
        let installed =
            install_plugin_from_source(&plugins_dir, src_bundle.to_str().unwrap()).unwrap();
        assert_eq!(installed, "my-local-plugin");

        let discovered = discover_plugins(&plugins_dir, false);
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].name, "My Local Plugin");
        assert_eq!(discovered[0].subagent_count, 1);

        // Duplicate install returns a clear error
        let dup = install_plugin_from_source(&plugins_dir, src_bundle.to_str().unwrap());
        assert!(dup.is_err());

        let _ = std::fs::remove_dir_all(&src_parent);
        let _ = std::fs::remove_dir_all(&plugins_dir);
    }

    #[tokio::test]
    async fn hooks_execution_allow_block_json_and_timeout() {
        let root = temp_dir("hook-exec");

        // 1. Exit 0 -> Allow
        let allow_hook = DiscoveredHook {
            event: HookEventKind::PreToolUse,
            matcher: Some("bash".to_string()),
            command: "cat >/dev/null; exit 0".to_string(),
            timeout_secs: 5,
            plugin_root: root.clone(),
            plugin_id: "test-plugin".to_string(),
        };
        let res = execute_command_hook(&allow_hook, &json!({"tool_name": "bash"}), None).await;
        assert_eq!(res, HookExecutionOutcome::Allow);

        // 2. Exit 2 -> Block with stderr reason
        let exit2_hook = DiscoveredHook {
            event: HookEventKind::PreToolUse,
            matcher: Some("bash".to_string()),
            command: "echo 'dangerous rm blocked' >&2; exit 2".to_string(),
            timeout_secs: 5,
            plugin_root: root.clone(),
            plugin_id: "test-plugin".to_string(),
        };
        let res = execute_command_hook(&exit2_hook, &json!({"tool_name": "bash"}), None).await;
        assert_eq!(
            res,
            HookExecutionOutcome::Block("dangerous rm blocked".to_string())
        );

        // 3. Exit 0 + JSON {"decision": "block", "reason": "..."} -> Block
        let json_block_hook = DiscoveredHook {
            event: HookEventKind::PreToolUse,
            matcher: None,
            command: r#"printf '{"decision":"block","reason":"policy denied"}'"#.to_string(),
            timeout_secs: 5,
            plugin_root: root.clone(),
            plugin_id: "test-plugin".to_string(),
        };
        let res = execute_command_hook(&json_block_hook, &json!({}), None).await;
        assert_eq!(res, HookExecutionOutcome::Block("policy denied".to_string()));

        // 4. Exit 0 + JSON {"continue": false, "reason": "..."} -> Block
        let continue_false_hook = DiscoveredHook {
            event: HookEventKind::PreToolUse,
            matcher: None,
            command: r#"printf '{"continue":false,"reason":"halted by hook"}'"#.to_string(),
            timeout_secs: 5,
            plugin_root: root.clone(),
            plugin_id: "test-plugin".to_string(),
        };
        let res = execute_command_hook(&continue_false_hook, &json!({}), None).await;
        assert_eq!(
            res,
            HookExecutionOutcome::Block("halted by hook".to_string())
        );

        // 5. Env vars TI_PLUGIN_ROOT & CLAUDE_PLUGIN_ROOT are set
        let env_hook = DiscoveredHook {
            event: HookEventKind::PreToolUse,
            matcher: None,
            command: r#"if [ "$TI_PLUGIN_ROOT" = "$CLAUDE_PLUGIN_ROOT" ] && [ -n "$TI_PLUGIN_ROOT" ]; then exit 0; else exit 2; fi"#.to_string(),
            timeout_secs: 5,
            plugin_root: root.clone(),
            plugin_id: "test-plugin".to_string(),
        };
        let res = execute_command_hook(&env_hook, &json!({}), None).await;
        assert_eq!(res, HookExecutionOutcome::Allow);

        // 6. Timeout handling
        let slow_hook = DiscoveredHook {
            event: HookEventKind::PreToolUse,
            matcher: None,
            command: "sleep 5".to_string(),
            timeout_secs: 1,
            plugin_root: root.clone(),
            plugin_id: "slow-plugin".to_string(),
        };
        let res = execute_command_hook(&slow_hook, &json!({}), None).await;
        assert_eq!(res, HookExecutionOutcome::TimedOut);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// #HorsieDev/211, #HorsieDev/214: runs on every OS. A PreToolUse hook that errors (bad exit
    /// code, missing program) blocks on Windows without Git Bash, where hooks can't run; Unix and
    /// Windows with Git Bash keep failing open.
    #[tokio::test]
    async fn pre_tool_use_hook_errors_fail_closed_without_git_bash() {
        let data_dir = temp_dir("hook-fail-closed");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("Space A").unwrap();
        let sess = store
            .create_session_in_space(&space.id, None, "p", "m")
            .unwrap();
        // Both commands mean the same in `sh -c` and `cmd /C`: an error exit, not 0 or 2.
        for (bundle, command) in [
            ("bad-exit", "exit 7"),
            ("missing-program", "horsie-no-such-hook-program-211"),
        ] {
            store
                .write_plugin_file(
                    &SessionStore::space_profile_id(&space.id),
                    PLUGIN_KIND_INSTALLED,
                    &format!("{bundle}/hooks/hooks.json"),
                    &json!({"hooks":{"PreToolUse":[{"matcher":"bash","hooks":[{"type":"command","command":command}]}]}})
                        .to_string(),
                )
                .unwrap();
        }
        let hook = PluginHooksHook {
            store: store.clone(),
        };
        let mut call = ToolCall {
            id: "c1".to_string(),
            name: "bash".to_string(),
            arguments: json!({"command": "echo hi"}),
            provider_meta: BTreeMap::new(),
        };
        let action = hook.before_tool_call(&sess.id, &mut call).await.unwrap();
        if hook_errors_fail_closed() {
            match action {
                HookAction::Block(reason) => assert!(
                    reason.contains("Git Bash is missing")
                        && reason.contains(horsie_core::git_bash::GIT_BASH_MISSING),
                    "unexpected reason: {reason}"
                ),
                other => panic!("an erroring hook must block without Git Bash, got {other:?}"),
            }
        } else {
            assert_eq!(action, HookAction::Continue);
        }
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    /// #HorsieDev/214: a POSIX hook body (`...; exit 2`) blocks on every OS (Git Bash on
    /// Windows, where `cmd /C` used to exit 0), and on Windows a missing Git Bash blocks even a
    /// hook that would allow.
    #[tokio::test]
    async fn posix_exit_2_hook_blocks_and_missing_git_bash_blocks() {
        let data_dir = temp_dir("hook-exit-2");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("Space A").unwrap();
        let sess = store.create_session_in_space(&space.id, None, "p", "m").unwrap();
        let set_hook = |command: &str| {
            store
                .write_plugin_file(
                    &SessionStore::space_profile_id(&space.id),
                    PLUGIN_KIND_INSTALLED,
                    "gate/hooks/hooks.json",
                    &json!({"hooks":{"PreToolUse":[{"matcher":"bash","hooks":[{"type":"command","command":command}]}]}})
                        .to_string(),
                )
                .unwrap();
        };
        let hook = PluginHooksHook { store: store.clone() };
        let call = || ToolCall {
            id: "c1".to_string(),
            name: "bash".to_string(),
            arguments: json!({"command": "echo hi"}),
            provider_meta: BTreeMap::new(),
        };

        set_hook("echo 'blocked by posix hook' >&2; exit 2");
        match hook.before_tool_call(&sess.id, &mut call()).await.unwrap() {
            HookAction::Block(reason) => assert!(reason.contains("blocked by posix hook"), "{reason}"),
            other => panic!("`exit 2` must block, got {other:?}"),
        }

        if cfg!(windows) {
            set_hook("exit 0");
            horsie_core::git_bash::simulate_missing_git_bash_on_this_thread(true);
            let action = hook.before_tool_call(&sess.id, &mut call()).await.unwrap();
            horsie_core::git_bash::simulate_missing_git_bash_on_this_thread(false);
            match action {
                HookAction::Block(reason) => {
                    assert!(reason.contains(horsie_core::git_bash::GIT_BASH_MISSING), "{reason}")
                }
                other => panic!("without Git Bash a hook must block, got {other:?}"),
            }
        }
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn plugin_hooks_strictly_isolate_space_and_bot_scopes() {
        let data_dir = temp_dir("hook-isolation");
        let store = SessionStore::open(&data_dir).unwrap();
        let work_dir = temp_dir("hook-iso-work");

        let space_a = store.create_space("Space A").unwrap();
        let space_b = store.create_space("Space B").unwrap();
        let sess_a = store
            .create_session_in_space(&space_a.id, None, "p", "m")
            .unwrap();
        let sess_b = store
            .create_session_in_space(&space_b.id, None, "p", "m")
            .unwrap();
        let bot_a = store
            .ensure_space_bot(&space_a.id, horsie_core::ThinkingLevel::Off)
            .unwrap();

        // Install a blocking PreToolUse hook ONLY in Space A's profile (SQLite)
        store
            .write_plugin_file(
                &SessionStore::space_profile_id(&space_a.id),
                PLUGIN_KIND_INSTALLED,
                "guard/hooks/hooks.json",
                r#"{"hooks":{"PreToolUse":[{"matcher":"bash","hooks":[{"type":"command","command":"echo 'space A blocked' >&2; exit 2"}]}]}}"#,
            )
            .unwrap();

        // Install a different blocking hook ONLY in Bot A's profile (on `read`)
        let bot_a_plugins = store.bot_plugins_dir(&bot_a.id);
        store
            .write_plugin_file(
                &SessionStore::bot_profile_id(&bot_a.id),
                PLUGIN_KIND_INSTALLED,
                "bot-guard/hooks/hooks.json",
                r#"{"hooks":{"PreToolUse":[{"matcher":"read","hooks":[{"type":"command","command":"echo 'bot A blocked' >&2; exit 2"}]}]}}"#,
            )
            .unwrap();

        let hook = PluginHooksHook {
            store: store.clone(),
        };

        let mut bash_call = ToolCall {
            id: "c1".to_string(),
            name: "bash".to_string(),
            arguments: json!({"command": "echo hi"}),
            provider_meta: BTreeMap::new(),
        };
        let mut read_call = ToolCall {
            id: "c2".to_string(),
            name: "read".to_string(),
            arguments: json!({"path": "README.md"}),
            provider_meta: BTreeMap::new(),
        };

        // Space A coding session: bash is blocked by Space A hook; read is allowed (does NOT see Bot A hook)
        assert_eq!(
            hook.before_tool_call(&sess_a.id, &mut bash_call).await.unwrap(),
            HookAction::Block("space A blocked".to_string())
        );
        assert_eq!(
            hook.before_tool_call(&sess_a.id, &mut read_call).await.unwrap(),
            HookAction::Continue
        );

        // Space B coding session: neither hook applies
        assert_eq!(
            hook.before_tool_call(&sess_b.id, &mut bash_call).await.unwrap(),
            HookAction::Continue
        );
        assert_eq!(
            hook.before_tool_call(&sess_b.id, &mut read_call).await.unwrap(),
            HookAction::Continue
        );

        // Bot A session: read is blocked by Bot A hook; bash is NOT blocked by Space A hook
        assert_eq!(
            hook.before_tool_call(&bot_a.session_id, &mut read_call)
                .await
                .unwrap(),
            HookAction::Block("bot A blocked".to_string())
        );
        assert_eq!(
            hook.before_tool_call(&bot_a.session_id, &mut bash_call)
                .await
                .unwrap(),
            HookAction::Continue
        );

        // Bot skills isolation check as well
        assert!(discover_bot_session_skills(&bot_a_plugins).is_empty());

        // Suppress unused import warnings in test scope
        let _ = (AgentRunConfig {
            session_id: String::new(),
            provider_id: String::new(),
            model_id: String::new(),
            working_dir: work_dir.clone(),
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            thinking_level: None,
            max_subagents: 0,
            permission_mode: PermissionMode::Auto,
            unattended: false,
            classifier: ClassifierConfig::default(),
            allowed_tools: None,
        },);

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    }

    #[test]
    fn custom_plugins_bundle_discovery_sorting_and_toggle() {
        let root = temp_dir("custom-bundle-discovery");
        let plugins_dir = root.join("plugins");
        let custom_dir = plugins_dir.join(CUSTOM_PLUGIN_ID);

        // 1. Empty `plugins/custom/{skills,agents,hooks}` created by helper is NOT surfaced yet.
        crate::ensure_custom_plugins_dir(&custom_dir).unwrap();
        assert!(custom_dir.join("skills").is_dir());
        assert!(custom_dir.join("agents").is_dir());
        assert!(custom_dir.join("hooks").is_dir());
        assert!(discover_plugins(&plugins_dir, false).is_empty());

        // 2. Add a third-party bundle ("alpha-pack") and populate `plugins/custom/` WITHOUT plugin.json.
        write_file(
            &plugins_dir.join("alpha-pack/skills/alpha-skill/SKILL.md"),
            "---\nname: alpha-skill\ndescription: Alpha skill.\n---\nBody\n",
        );
        write_file(
            &custom_dir.join("skills/my-lint/SKILL.md"),
            "---\nname: my-lint\ndescription: Custom lint skill.\n---\nRun lint.\n",
        );
        write_file(
            &custom_dir.join("agents/reviewer.md"),
            "---\nname: reviewer\ndescription: Custom code reviewer.\ntools: [read]\n---\nReview carefully.\n",
        );
        write_file(
            &custom_dir.join("hooks/hooks.json"),
            r#"{"hooks":{"PreToolUse":[{"matcher":"bash","hooks":[{"type":"command","command":"echo ok"}]}]}}"#,
        );

        // 3. `discover_plugins` surfaces "Custom" FIRST (ahead of "alpha-pack") with built-in metadata.
        let discovered = discover_plugins(&plugins_dir, false);
        assert_eq!(discovered.len(), 2);
        let custom = &discovered[0];
        assert_eq!(custom.id, CUSTOM_PLUGIN_ID);
        assert!(custom.is_custom);
        assert!(!custom.is_direct);
        assert_eq!(custom.name, "Custom");
        assert_eq!(
            custom.description.as_deref(),
            Some("Agent-authored skills, subagents, and hooks.")
        );
        assert!(custom.enabled);
        assert_eq!(custom.skill_count, 1);
        assert_eq!(custom.subagent_count, 1);
        assert_eq!(custom.hook_count, 1);
        assert_eq!(custom.skill_names, vec!["my-lint"]);
        assert_eq!(custom.subagent_names, vec!["reviewer"]);
        assert_eq!(discovered[1].id, "alpha-pack");
        assert!(!discovered[1].is_custom);

        // 4. Skills, subagents, and hooks are all discovered while enabled.
        assert_eq!(
            crate::skills::discover_skills_in_plugins_dir(&plugins_dir, false).len(),
            2
        );
        assert_eq!(discover_subagents_in_plugins_dir(&plugins_dir, false).len(), 1);
        assert_eq!(discover_hooks_in_plugins_dir(&plugins_dir, None).len(), 1);

        // 5. Disabling `custom` hides its skills, subagents, and hooks while keeping it visible in UI.
        set_plugin_enabled(&plugins_dir, CUSTOM_PLUGIN_ID, false).unwrap();
        let after_disable = discover_plugins(&plugins_dir, false);
        assert!(!after_disable[0].enabled);
        assert_eq!(
            crate::skills::discover_skills_in_plugins_dir(&plugins_dir, false).len(),
            1
        );
        assert!(discover_subagents_in_plugins_dir(&plugins_dir, false).is_empty());
        assert!(discover_hooks_in_plugins_dir(&plugins_dir, None).is_empty());

        // 6. Re-enabling restores everything.
        set_plugin_enabled(&plugins_dir, CUSTOM_PLUGIN_ID, true).unwrap();
        assert!(discover_plugins(&plugins_dir, false)[0].enabled);
        assert_eq!(discover_subagents_in_plugins_dir(&plugins_dir, false).len(), 1);
        assert_eq!(discover_hooks_in_plugins_dir(&plugins_dir, None).len(), 1);

        // 7. Installing a third-party plugin named "custom" is rejected by sanitizer.
        assert!(sanitize_bundle_dir_name("custom").is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ephemeral_plugin_materialization_and_cleanup_on_drop() {
        let data_dir = temp_dir("ephemeral-mat");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("SpaceA").unwrap();
        let profile_id = SessionStore::space_profile_id(&space.id);

        // Empty profile returns Ok(None) without creating a temp dir.
        assert!(materialize_ephemeral_plugins(&store, &profile_id).unwrap().is_none());

        // Populate custom skill, enabled installed bundle, and disabled installed bundle.
        store
            .write_plugin_file(
                &profile_id,
                PLUGIN_KIND_CUSTOM,
                "skills/my-skill/SKILL.md",
                "---\nname: my-skill\ndescription: Custom skill\n---\nBody\n",
            )
            .unwrap();
        store
            .write_plugin_file(
                &profile_id,
                PLUGIN_KIND_INSTALLED,
                "alpha-pack/.claude-plugin/plugin.json",
                r#"{"name":"alpha-pack","version":"1.0.0"}"#,
            )
            .unwrap();
        store
            .write_plugin_file(
                &profile_id,
                PLUGIN_KIND_INSTALLED,
                "alpha-pack/skills/a/SKILL.md",
                "---\nname: a\ndescription: A skill\n---\nBody\n",
            )
            .unwrap();
        store
            .write_plugin_file(
                &profile_id,
                PLUGIN_KIND_INSTALLED,
                "disabled-pack/skills/d/SKILL.md",
                "---\nname: d\ndescription: Disabled skill\n---\nBody\n",
            )
            .unwrap();
        set_plugin_enabled_in_store(&store, &profile_id, "disabled-pack", false).unwrap();

        let ephemeral = materialize_ephemeral_plugins(&store, &profile_id)
            .unwrap()
            .expect("expected ephemeral plugin dir");
        let root_path = ephemeral.root_path().to_path_buf();
        assert!(root_path.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&root_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "ephemeral root dir must be 0700");
        }

        // Enabled bundles materialized; disabled bundle excluded.
        assert_eq!(ephemeral.bundle_dirs().len(), 2);
        assert!(root_path.join("custom/skills/my-skill/SKILL.md").is_file());
        assert!(root_path.join("custom/.claude-plugin/plugin.json").is_file());
        assert!(root_path.join("alpha-pack/skills/a/SKILL.md").is_file());
        assert!(!root_path.join("disabled-pack").exists());

        // Dropping EphemeralPluginDir removes the temp directory automatically.
        drop(ephemeral);
        assert!(!root_path.exists(), "ephemeral dir should be removed on drop");

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn ephemeral_plugin_materialization_skips_malformed_db_paths() {
        let data_dir = temp_dir("ephemeral-malformed");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("SpaceA").unwrap();
        let profile_id = SessionStore::space_profile_id(&space.id);

        // Insert a valid skill via normal API.
        store
            .write_plugin_file(
                &profile_id,
                PLUGIN_KIND_CUSTOM,
                "skills/ok/SKILL.md",
                "---\nname: ok\ndescription: Valid\n---\nBody\n",
            )
            .unwrap();

        // Bypass store validation with raw SQLite inserts simulating DB tampering.
        let escape_marker = format!("ti-escape-{}.txt", horsie_core::new_id());
        let db_path = horsie_core::resolve_db_path(&data_dir);
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        for bad_path in [
            format!("../../{escape_marker}"),
            format!("/tmp/{escape_marker}"),
            "..\\escape.txt".to_string(),
        ] {
            conn.execute(
                "INSERT INTO agent_plugin_files (profile_id, kind, path, content, updated_at)
                 VALUES (?1, ?2, ?3, 'pwned', ?4)",
                rusqlite::params![profile_id, PLUGIN_KIND_CUSTOM, bad_path, now],
            )
            .unwrap();
        }
        drop(conn);

        let ephemeral = materialize_ephemeral_plugins(&store, &profile_id)
            .unwrap()
            .expect("valid skill should still materialize");
        let root_path = ephemeral.root_path().to_path_buf();
        assert!(root_path.join("custom/skills/ok/SKILL.md").is_file());
        assert!(!std::env::temp_dir().join(&escape_marker).exists());
        assert!(!Path::new("/tmp").join(&escape_marker).exists());

        drop(ephemeral);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn db_backed_plugin_discovery_install_and_toggle() {
        let data_dir = temp_dir("db-install-toggle");
        let store = SessionStore::open(&data_dir).unwrap();
        let space = store.create_space("SpaceA").unwrap();
        let profile_id = SessionStore::space_profile_id(&space.id);
        let fallback = store.space_plugins_dir(&space.id);

        // Create a local plugin bundle to install into SQLite.
        let src_bundle = data_dir.join("src-pack");
        write_file(
            &src_bundle.join(".claude-plugin/plugin.json"),
            r#"{"name":"Src Pack","version":"0.2.0","description":"Demo pack"}"#,
        );
        write_file(
            &src_bundle.join("skills/hello/SKILL.md"),
            "---\nname: hello\ndescription: Say hello\n---\nHi\n",
        );

        let installed =
            install_plugin_from_source_to_store(&store, &profile_id, src_bundle.to_str().unwrap())
                .unwrap();
        assert_eq!(installed, "src-pack");

        // Duplicate install rejected cleanly.
        assert!(
            install_plugin_from_source_to_store(&store, &profile_id, src_bundle.to_str().unwrap())
                .is_err()
        );

        let discovered = discover_plugins_from_store(&store, &profile_id, false, &fallback);
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].id, "src-pack");
        assert_eq!(discovered[0].name, "Src Pack");
        assert_eq!(discovered[0].skill_count, 1);
        assert!(discovered[0].enabled);

        set_plugin_enabled_in_store(&store, &profile_id, "src-pack", false).unwrap();
        let discovered = discover_plugins_from_store(&store, &profile_id, false, &fallback);
        assert!(!discovered[0].enabled);

        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
