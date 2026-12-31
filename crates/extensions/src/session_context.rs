use crate::plugins::{
    build_available_subagents_prompt, discover_bot_session_subagents_from_store,
    discover_coding_session_subagents_from_store,
};
use crate::skills::{
    build_available_skills_prompt, discover_bot_session_skills_from_store,
    discover_coding_session_skills_from_store,
};
use crate::{ROOT_SPACE_ID, SessionStore};
use async_trait::async_trait;
use horsie_core::{Extension, ExtensionContext, Hook, HookAction, TiLink, ModelRequest, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const CANDIDATE_FILENAMES: &[&str] = &["AGENT.md", "AGENTS.md", "agent.md", "agents.md"];
const MAX_INLINE_SPACE_INDEX_BYTES: usize = 16 * 1024;

/// Discovers and reads instruction files (`AGENT.md` / `AGENTS.md` / `agent.md`)
/// in `working_dir` (and optional global `<data_dir>/AGENT.md`).
pub fn load_agent_markdown(working_dir: &Path) -> Vec<(PathBuf, String)> {
    let global_dir = SessionStore::default_data_dir();
    load_agent_markdown_with_data_dir(working_dir, &global_dir)
}

/// Discovers and reads instruction files (`AGENT.md` / `AGENTS.md` / `agent.md`)
/// in `working_dir` and the specified `data_dir`.
pub fn load_agent_markdown_with_data_dir(
    working_dir: &Path,
    data_dir: &Path,
) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // 1. Optional global instructions in <data_dir>/
    if let Some((p, content)) = find_first_in_dir(data_dir) {
        if let Ok(canon) = std::fs::canonicalize(&p) {
            if seen.insert(canon) {
                found.push((p, content));
            }
        } else {
            found.push((p, content));
        }
    }

    // 2. Session working directory instructions
    if let Some((p, content)) = find_first_in_dir(working_dir) {
        let is_new = std::fs::canonicalize(&p)
            .map(|c| seen.insert(c))
            .unwrap_or(true);
        if is_new {
            found.push((p, content));
        }
    }

    found
}

fn find_first_in_dir(dir: &Path) -> Option<(PathBuf, String)> {
    for name in CANDIDATE_FILENAMES {
        let candidate = dir.join(name);
        if candidate.is_file() {
            if let Ok(content) = std::fs::read_to_string(&candidate) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    return Some((candidate, trimmed.to_string()));
                }
            }
        }
    }
    None
}

fn build_space_memory_prompt(
    space_id: &str,
    space_name: &str,
    index_content: &str,
) -> String {
    let trimmed = index_content.trim();
    let (rendered_index, truncated_note) = if trimmed.len() > MAX_INLINE_SPACE_INDEX_BYTES {
        (
            truncate_utf8(trimmed, MAX_INLINE_SPACE_INDEX_BYTES),
            "\n... [truncated; use `horsie_memory` (`action: \"read\"`, `scope: \"space\"`, `path: \"index.md\"`) to view the full root index]".to_string(),
        )
    } else {
        (trimmed, String::new())
    };

    format!(
        "<space_memory space_id=\"{space_id}\" space_name=\"{space_name}\">\n\
         This session belongs to space \"{space_name}\", which has persistent hierarchical markdown memory shared across sessions in this space.\n\
         - Access and manage space memory exclusively via the `horsie_memory` tool (`scope: \"space\"`, actions: `list`, `read`, `write`, `edit`, `delete`).\n\
         - Paths are relative forward-slash paths such as `index.md`, `preferences.md`, or `projects/index.md`.\n\n\
         How space memory is organized:\n\
         - Memory files are Markdown (`.md`) files stored in Horsie's database.\n\
         - The root `index.md` lists relative paths to memory files (or sub-folder `index.md` files for hierarchical topics) along with concise summaries, e.g.:\n\
           `- [preferences.md](preferences.md) — User preferences and recurring conventions.`\n\
           `- [projects/index.md](projects/index.md) — Sub-index for project architecture notes.`\n\
         - Sub-folder `index.md` files follow the same format, indexing files or deeper sub-folders relative to their own folder.\n\n\
         How to use and maintain space memory:\n\
         1. Consult the root index below first; use `horsie_memory` (`action: \"read\"`, `scope: \"space\"`, `path: \"...\"`) to load relevant memory files or sub-indexes on demand when prior space context may help.\n\
         2. When you learn durable, reusable space-level knowledge (user preferences, recurring conventions, key architectural decisions, or long-lived project/domain facts), use `horsie_memory` (`action: \"write\"` or `\"edit\"`, `scope: \"space\"`) to create or update a focused `.md` file.\n\
         3. Do not store ephemeral task logs, transient debugging output, or easily re-derivable code details.\n\
         4. Whenever you create, rename, reorganize, or delete a memory file, update its parent `index.md` (and the root `index.md` if needed) so every entry has an accurate relative path and concise summary.\n\
         5. When a topic grows beyond a few notes, group it under a path prefix with its own `<topic>/index.md` and link that sub-index from the parent `index.md`.\n\
         6. Keep entries concise and up to date—update or prune stale notes rather than duplicating information.\n\n\
         <root_index path=\"index.md\">\n\
         {rendered_index}{truncated_note}\n\
         </root_index>\n\
         </space_memory>"
    )
}

fn build_bot_memory_prompt(
    bot_id: &str,
    bot_name: &str,
    is_maintainer: bool,
    index_content: &str,
) -> String {
    let trimmed = index_content.trim();
    let (rendered_index, truncated_note) = if trimmed.len() > MAX_INLINE_SPACE_INDEX_BYTES {
        (
            truncate_utf8(trimmed, MAX_INLINE_SPACE_INDEX_BYTES),
            "\n... [truncated; use `horsie_memory` (`action: \"read\"`, `scope: \"bot\"`, `path: \"index.md\"`) to view the full root index]".to_string(),
        )
    } else {
        (trimmed, String::new())
    };
    let space_memory_note = if is_maintainer {
        "- You can also inspect this space's shared memory (read-only) via `horsie_memory` with `scope: \"space\"` (`list`/`read`).\n"
    } else {
        ""
    };

    format!(
        "<bot_memory bot_id=\"{bot_id}\" bot_name=\"{bot_name}\">\n\
         You have persistent hierarchical markdown memory for bot \"{bot_name}\".\n\
         - Access and manage your personal bot memory exclusively via the `horsie_memory` tool (`scope: \"bot\"`, actions: `list`, `read`, `write`, `edit`, `delete`).\n\
         {space_memory_note}\
         - Paths are relative forward-slash paths such as `index.md`, `notes.md`, or `plans/index.md`.\n\n\
         How bot memory is organized:\n\
         - Memory files are Markdown (`.md`) files stored in Horsie's database.\n\
         - The root `index.md` lists relative paths to memory files (or sub-folder `index.md` files for hierarchical topics) along with concise summaries, e.g.:\n\
           `- [notes.md](notes.md) — Ongoing working notes and learned preferences.`\n\
           `- [plans/index.md](plans/index.md) — Sub-index for multi-step plans and tracking notes.`\n\
         - Sub-folder `index.md` files follow the same format, indexing files or deeper sub-folders relative to their own folder.\n\n\
         How to use and maintain bot memory:\n\
         1. Consult the root index below first; use `horsie_memory` (`action: \"read\"`, `scope: \"bot\"`, `path: \"...\"`) to load relevant memory files or sub-indexes on demand when prior context may help.\n\
         2. When you learn durable, reusable knowledge (ongoing plans, preferences, recurring conventions, or long-term notes), use `horsie_memory` (`action: \"write\"` or `\"edit\"`, `scope: \"bot\"`) to create or update a focused `.md` file.\n\
         3. Do not store ephemeral task logs, raw compaction dumps, or easily re-derivable details.\n\
         4. Whenever you create, rename, reorganize, or delete a memory file, update its parent `index.md` (and the root `index.md` if needed) so every entry has an accurate relative path and concise summary.\n\
         5. When a topic grows beyond a few notes, group it under a path prefix with its own `<topic>/index.md` and link that sub-index from the parent `index.md`.\n\
         6. Keep entries concise and up to date—update or prune stale notes rather than duplicating information.\n\n\
         <root_index path=\"index.md\">\n\
         {rendered_index}{truncated_note}\n\
         </root_index>\n\
         </bot_memory>"
    )
}

fn build_custom_plugins_prompt(scope: &str, scope_id: &str, scope_name: &str) -> String {
    let isolation_note = if scope == "bot" {
        format!(
            "Strictly isolated to bot \"{scope_name}\" (`{scope_id}`): you can only access your own bot plugins (`scope: \"bot\"`), never a space's or another bot's plugins."
        )
    } else {
        format!(
            "Strictly isolated to space \"{scope_name}\" (`{scope_id}`): you can only access this space's plugins (`scope: \"space\"`), never a bot's or another space's plugins."
        )
    };

    format!(
        "<custom_plugins scope=\"{scope}\" id=\"{scope_id}\" name=\"{scope_name}\">\n\
         You can create, inspect, and manage custom skills, subagents, and lifecycle hooks stored in Horsie's database exclusively via the `horsie_plugins` tool (`scope: \"{scope}\"`, actions: `list`, `read`, `write`, `edit`, `delete`). Changes take effect automatically on subsequent turns and tool calls.\n\
         - {isolation_note}\n\
         - `skills/<name>/SKILL.md` — reusable skill (YAML frontmatter `name`, `description` + Markdown instructions):\n\
           ```markdown\n\
           ---\n\
           name: my-skill\n\
           description: Concise summary of when to use this skill.\n\
           ---\n\
           Step-by-step instructions...\n\
           ```\n\
         - `agents/<name>.md` — custom subagent profile (YAML frontmatter `name`, `description`, optional `tools`, `model` + system prompt body):\n\
           ```markdown\n\
           ---\n\
           name: my-agent\n\
           description: Concise summary of this subagent's role.\n\
           tools: [read, bash]\n\
           model: claude-sonnet-4-5\n\
           ---\n\
           Focused system prompt...\n\
           ```\n\
         - `hooks/hooks.json` — Claude Code lifecycle hooks (`PreToolUse`, `PostToolUse`, `UserPromptSubmit`, `Stop`, `SubagentStop`). Note: writing, editing, or deleting `hooks/` or `hooks.json` always requires explicit user confirmation (and is blocked in unattended mode).\n\
           ```json\n\
           {{\"hooks\":{{\"PreToolUse\":[{{\"matcher\":\"bash\",\"hooks\":[{{\"type\":\"command\",\"command\":\"echo check\",\"timeout\":15}}]}}]}}}}\n\
           ```\n\
         </custom_plugins>"
    )
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

struct SessionContextHook {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Hook for SessionContextHook {
    fn id(&self) -> &str {
        "ti.session_context"
    }

    async fn before_model_request(
        &self,
        session_id: &str,
        request: &mut ModelRequest,
    ) -> Result<HookAction> {
        let mut prompt = request.system_prompt.take().unwrap_or_default();

        // If this session belongs to a persistent Bot, inject its local agent.md and hierarchical memory
        let mut is_bot_session = false;
        if let Ok(Some(bot)) = self.store.get_bot_by_session_id(session_id) {
            is_bot_session = true;
            let agent_md = self.store.read_bot_agent_md(&bot);
            let _ = self.store.ensure_bot_memory(&bot.id, &bot.name);
            let index_content = self.store.read_bot_memory_index(&bot.id);

            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            // Every space has one maintainer bot; for the root space it is the built-in Horsie bot.
            // Other bots (legacy extra bots in the root space) get the generic identity.
            let identity = self.store.resolve_session_identity(session_id).ok().flatten();
            let is_maintainer = identity.as_ref().is_some_and(|id| id.is_maintainer());
            let is_root_admin = identity.as_ref().is_some_and(|id| id.is_root_admin());
            if is_maintainer {
                let space_name = self
                    .store
                    .get_space(&bot.space_id)
                    .ok()
                    .flatten()
                    .map(|s| s.name)
                    .unwrap_or_else(|| bot.space_id.clone());
                let sample_issue_uri = TiLink::issue_number(&space_name, 50).to_uri();
                let scope_line = if is_root_admin {
                    format!(
                        "- Space \"{space_name}\" is the root space, and you are the built-in Horsie root bot that runs this Horsie server: \
                         besides this space's tools you have the server-wide `ti_*` tools (settings, spaces, providers, models, bots, sessions), \
                         which no other bot has. Other spaces belong to their own maintainer bots. Destructive server-wide actions \
                         (deleting spaces, bots, or sessions; changing provider or app settings) always ask the user for confirmation.\n"
                    )
                } else {
                    format!(
                        "- You are strictly isolated to space \"{space_name}\" and cannot access other spaces' sessions, issues, or memories.\n"
                    )
                };
                prompt.push_str(&format!(
                    "<bot_identity role=\"space_maintainer\" name=\"{}\" icon=\"{}\" space_id=\"{}\" space_name=\"{}\">\n\
                     You are the dedicated Space Maintainer Bot (\"{}\") for space \"{}\" (`{}`).\n\
                     - Manage your personal hierarchical memory via `horsie_memory` (`scope: \"bot\"`).\n\
                     - Inspect shared space memory (read-only) via `horsie_memory` (`scope: \"space\"`, `action: \"list\"`/`\"read\"`), and delegate any updates to coding sessions via `space_sessions`.\n\
                     - You manage this space's issues via `space_issues` and delegate implementation work to coding sessions via `space_sessions`.\n\
                     - Always refer to Kanban issues in this space using `#{}/N` (e.g. `#{}/50` or `[#{}/50]({})`) rather than bare `#N` so references never collide with GitHub PRs/issues and auto-link cleanly.\n\
                     - You have a persistent inbox accessible via `bot_inbox` (`list`, `ack`, `get_settings`, `update_settings`) for session lifecycle notifications and messages.\n\
                     - Workspace access is strictly **read-only**: inspect files or run read-only commands to plan and review, but delegate all code edits and task execution to sessions via `space_sessions`.\n\
                     {}\
                     </bot_identity>",
                    bot.name,
                    bot.icon,
                    bot.space_id,
                    space_name,
                    bot.name,
                    space_name,
                    bot.space_id,
                    space_name,
                    space_name,
                    space_name,
                    sample_issue_uri,
                    scope_line,
                ));
            } else {
                prompt.push_str(&format!(
                    "<bot_identity name=\"{}\" icon=\"{}\">\n\
                     You are a persistent background bot named \"{}\". \
                     Manage your personal hierarchical long-term memory via `horsie_memory` (`scope: \"bot\"`). \
                     You also have a persistent inbox accessible via `bot_inbox` (`list`, `ack`, `get_settings`, `update_settings`).\n\
                     </bot_identity>",
                    bot.name,
                    bot.icon,
                    bot.name,
                ));
            }

            if is_maintainer && bot.space_id != ROOT_SPACE_ID {
                if let Ok(fleet_md) = self.store.get_fleet_maintainer_instructions() {
                    let trimmed = fleet_md.trim();
                    if !trimmed.is_empty() {
                        prompt.push_str(&format!(
                            "\n\n<fleet_maintainer_instructions>\n{}\n</fleet_maintainer_instructions>",
                            trimmed
                        ));
                    }
                }
            }

            if !agent_md.trim().is_empty() {
                prompt.push_str(&format!(
                    "\n\n<bot_agent_instructions>\n{}\n</bot_agent_instructions>",
                    agent_md.trim()
                ));
            }
            let bot_memory_section =
                build_bot_memory_prompt(&bot.id, &bot.name, is_maintainer, &index_content);
            prompt.push_str("\n\n");
            prompt.push_str(&bot_memory_section);

            // Inject custom plugins authoring guidance for this bot (strictly isolated).
            let bot_custom_plugins_section =
                build_custom_plugins_prompt("bot", &bot.id, &bot.name);
            prompt.push_str("\n\n");
            prompt.push_str(&bot_custom_plugins_section);

            // Inject bot-scoped Agent Skills & custom subagents ONLY (strictly isolated
            // from space plugins and repo `.agents/skills/`).
            let bot_skills = discover_bot_session_skills_from_store(&self.store, &bot.id);
            if let Some(skills_section) = build_available_skills_prompt(&bot_skills) {
                prompt.push_str("\n\n");
                prompt.push_str(&skills_section);
            }
            let bot_subagents = discover_bot_session_subagents_from_store(&self.store, &bot.id);
            if let Some(subagents_section) = build_available_subagents_prompt(&bot_subagents) {
                prompt.push_str("\n\n");
                prompt.push_str(&subagents_section);
            }
        }

        let session_meta = self.store.get_session(session_id).ok().flatten();
        let mut space_id_for_plugins: Option<String> = None;

        // Inject space-level hierarchical markdown memory instructions and root index
        // (skipped for bot sessions, which have their own hierarchical bot memory, and for
        // legacy-bot subagents, which never inherit their row's root space).
        if !is_bot_session {
            let coding_space_id = self
                .store
                .resolve_session_identity(session_id)
                .ok()
                .flatten()
                .and_then(|identity| match identity.caller_scope() {
                    horsie_core::CallerScope::SpaceCoding { space_id } => Some(space_id),
                    _ => None,
                });
            if let Some(coding_space_id) = coding_space_id {
                space_id_for_plugins = Some(coding_space_id.clone());
                if let Ok(Some(space)) = self.store.get_space(&coding_space_id) {
                    if self.store.ensure_space_memory(&space.id, &space.name).is_ok() {
                        let index_content = self.store.read_space_memory_index(&space.id);
                        let section = build_space_memory_prompt(
                            &space.id,
                            &space.name,
                            &index_content,
                        );
                        if !prompt.is_empty() {
                            prompt.push_str("\n\n");
                        }
                        prompt.push_str(&section);
                    }
                    let custom_section =
                        build_custom_plugins_prompt("space", &space.id, &space.name);
                    if !prompt.is_empty() {
                        prompt.push_str("\n\n");
                    }
                    prompt.push_str(&custom_section);

                    let sample_issue_uri = TiLink::issue_number(&space.name, 50).to_uri();
                    prompt.push_str(&format!(
                        "\n\n<space_issues_convention space_name=\"{}\">\n\
                         When referring to Kanban issues in this space (in messages, session titles, issue descriptions, or comments), always use `#{}/N` (e.g. `#{}/50` or `[#{}/50]({})`) rather than bare `#N` so references never collide with GitHub PRs/issues and auto-link cleanly.\n\
                         </space_issues_convention>",
                        space.name, space.name, space.name, space.name, sample_issue_uri
                    ));
                    prompt.push_str(&format!(
                        "\n\n<space_workspace path=\"{}\">\n\
                         Your working directory is this space's workspace folder, shared by every session in the space. Clone repositories or create files inside it.\n\
                         </space_workspace>",
                        space.workspace_dir.display()
                    ));
                }
            }
        }

        let is_subagent_session = session_meta
            .as_ref()
            .is_some_and(|m| m.parent_session_id.is_some());
        let working_dir = session_meta
            .map(|m| self.store.workspace_dir(&m.space_id))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        // Inject coding-session Agent Skills (space plugins + repo `.agents/skills/`)
        // and custom subagents (space plugins only; omitted inside subagents themselves).
        if !is_bot_session {
            let skills = if let Some(ref sid) = space_id_for_plugins {
                discover_coding_session_skills_from_store(&self.store, sid, &working_dir)
            } else {
                crate::skills::discover_workspace_skills(&working_dir)
            };
            if let Some(skills_section) = build_available_skills_prompt(&skills) {
                if !prompt.is_empty() {
                    prompt.push_str("\n\n");
                }
                prompt.push_str(&skills_section);
            }
            if !is_subagent_session {
                if let Some(ref sid) = space_id_for_plugins {
                    let subagents = discover_coding_session_subagents_from_store(&self.store, sid);
                    if let Some(subagents_section) = build_available_subagents_prompt(&subagents) {
                        if !prompt.is_empty() {
                            prompt.push_str("\n\n");
                        }
                        prompt.push_str(&subagents_section);
                    }
                }
            }
        }

        let docs = load_agent_markdown_with_data_dir(&working_dir, self.store.data_dir());
        for (path, content) in docs {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&format!(
                "<agent_instructions path=\"{}\">\n{}\n</agent_instructions>",
                path.display(),
                content
            ));
        }

        if !prompt.is_empty() {
            request.system_prompt = Some(prompt);
        }

        Ok(HookAction::Continue)
    }
}

/// Builds each session's system prompt context: bot/space memory, skills, subagents, and `AGENT.md`.
pub struct SessionContextExtension {
    store: Arc<SessionStore>,
}

impl SessionContextExtension {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl Extension for SessionContextExtension {
    fn id(&self) -> &str {
        "ti.extension.session_context"
    }

    fn name(&self) -> &str {
        "Session Context (memory, skills, AGENT.md)"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(SessionContextHook {
            store: self.store.clone(),
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use horsie_core::new_id;

    #[test]
    fn load_agent_markdown_with_data_dir_isolates_global_instructions() {
        let base = std::env::temp_dir().join(format!("ti-proj-ctx-test-{}", new_id()));
        let isolated_data_dir = base.join("isolated-data");
        let work_dir = base.join("work");
        std::fs::create_dir_all(&isolated_data_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();

        std::fs::write(
            isolated_data_dir.join("AGENT.md"),
            "Isolated global instructions",
        )
        .unwrap();
        std::fs::write(work_dir.join("AGENTS.md"), "Workspace instructions").unwrap();

        let docs = load_agent_markdown_with_data_dir(&work_dir, &isolated_data_dir);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].0, isolated_data_dir.join("AGENT.md"));
        assert_eq!(docs[0].1, "Isolated global instructions");
        assert_eq!(docs[1].0, work_dir.join("AGENTS.md"));
        assert_eq!(docs[1].1, "Workspace instructions");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn fleet_maintainer_instructions_injected_only_for_space_maintainers() {
        let base = std::env::temp_dir().join(format!("horsie-fleet-ctx-{}", new_id()));
        let store = SessionStore::open(&base).unwrap();
        let host = horsie_core::ExtensionHost::new(
            horsie_core::ToolRegistry::new(),
            horsie_core::ProviderRegistry::new(),
        );
        host.register_extension(Arc::new(SessionContextExtension::new(store.clone())))
            .unwrap();

        let existing_space = store.create_space("Existing").unwrap();
        let existing_maintainer = store
            .ensure_space_bot(&existing_space.id, horsie_core::ThinkingLevel::Medium)
            .unwrap();
        let root_bot = store
            .ensure_space_bot(ROOT_SPACE_ID, horsie_core::ThinkingLevel::Medium)
            .unwrap();
        let coding_session = store
            .create_session_in_space(&existing_space.id, None, "demo", "demo")
            .unwrap();

        // Write space-specific agent.md so we can assert block ordering.
        store
            .write_bot_agent_md(&existing_maintainer, "Space-specific rule.")
            .unwrap();

        let render_prompt = |session_id: &str| {
            let host = &host;
            let sid = session_id.to_string();
            async move {
                let mut req = ModelRequest {
                    model: "demo".to_string(),
                    system_prompt: None,
                    messages: Vec::new(),
                    tools: Vec::new(),
                    max_tokens: None,
                    temperature: None,
                    thinking_level: Some(horsie_core::ThinkingLevel::Off),
                    provider_options: Default::default(),
                };
                for hook in host.hooks() {
                    hook.before_model_request(&sid, &mut req).await.unwrap();
                }
                req.system_prompt.unwrap_or_default()
            }
        };

        // 1. Empty or whitespace-only instructions are never injected.
        store.set_fleet_maintainer_instructions("   \n\t ").unwrap();
        let empty_prompt = render_prompt(&existing_maintainer.session_id).await;
        assert!(!empty_prompt.contains("<fleet_maintainer_instructions>"));
        assert!(empty_prompt.contains("<bot_agent_instructions>"));

        // 2. Non-empty fleet instructions are injected right before <bot_agent_instructions>.
        let fleet_rules = "Be autonomous by default.\nNever leak secrets.";
        store.set_fleet_maintainer_instructions(fleet_rules).unwrap();

        let existing_prompt = render_prompt(&existing_maintainer.session_id).await;
        let expected_block = format!(
            "<fleet_maintainer_instructions>\n{fleet_rules}\n</fleet_maintainer_instructions>"
        );
        let fleet_pos = existing_prompt
            .find(&expected_block)
            .expect("existing maintainer should contain fleet block");
        let agent_pos = existing_prompt
            .find("<bot_agent_instructions>")
            .expect("existing maintainer should contain bot_agent_instructions");
        assert!(
            fleet_pos < agent_pos,
            "fleet block must appear before bot_agent_instructions"
        );

        // 3. Newly created space maintainers inherit fleet instructions automatically.
        let new_space = store.create_space("NewSpace").unwrap();
        let new_maintainer = store
            .ensure_space_bot(&new_space.id, horsie_core::ThinkingLevel::Medium)
            .unwrap();
        let new_prompt = render_prompt(&new_maintainer.session_id).await;
        assert!(new_prompt.contains(&expected_block));

        // 4. Built-in root bot does NOT receive fleet maintainer instructions.
        let root_prompt = render_prompt(&root_bot.session_id).await;
        assert!(!root_prompt.contains("<fleet_maintainer_instructions>"));

        // 5. Regular coding sessions do NOT receive fleet maintainer instructions.
        let coding_prompt = render_prompt(&coding_session.id).await;
        assert!(!coding_prompt.contains("<fleet_maintainer_instructions>"));

        // 6. prepare_bridge_context (used by claude_code, pi, agy) carries the same block.
        let bridge_maintainer =
            crate::mcp_bridge::prepare_bridge_context(&host, &existing_maintainer.session_id, None, None)
                .await
                .unwrap();
        assert!(
            bridge_maintainer
                .system_prompt
                .as_deref()
                .unwrap_or("")
                .contains(&expected_block)
        );
        let bridge_coding =
            crate::mcp_bridge::prepare_bridge_context(&host, &coding_session.id, None, None)
                .await
                .unwrap();
        assert!(
            !bridge_coding
                .system_prompt
                .as_deref()
                .unwrap_or("")
                .contains("<fleet_maintainer_instructions>")
        );
        let bridge_root =
            crate::mcp_bridge::prepare_bridge_context(&host, &root_bot.session_id, None, None)
                .await
                .unwrap();
        assert!(
            !bridge_root
                .system_prompt
                .as_deref()
                .unwrap_or("")
                .contains("<fleet_maintainer_instructions>")
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
