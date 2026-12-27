use crate::plugins::{
    build_available_subagents_prompt, discover_bot_session_subagents,
    discover_coding_session_subagents,
};
use crate::skills::{
    build_available_skills_prompt, discover_bot_session_skills, discover_coding_session_skills,
};
use crate::{ROOT_SPACE_ID, SessionStore};
use async_trait::async_trait;
use ti_core::{Extension, ExtensionContext, Hook, HookAction, TiLink, ModelRequest, Result};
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
    memory_dir: &Path,
    index_path: &Path,
    index_content: &str,
) -> String {
    let trimmed = index_content.trim();
    let (rendered_index, truncated_note) = if trimmed.len() > MAX_INLINE_SPACE_INDEX_BYTES {
        (
            truncate_utf8(trimmed, MAX_INLINE_SPACE_INDEX_BYTES),
            format!(
                "\n... [truncated; use `read` on `{}` to view the full root index]",
                index_path.display()
            ),
        )
    } else {
        (trimmed, String::new())
    };

    format!(
        "<space_memory space_id=\"{space_id}\" space_name=\"{space_name}\" memory_dir=\"{}\" index_path=\"{}\">\n\
         This session belongs to space \"{space_name}\", which has persistent hierarchical markdown memory shared across sessions in this space.\n\
         - Memory directory: `{}`\n\
         - Root index file: `{}`\n\n\
         How space memory is organized:\n\
         - Memory files are Markdown (`.md`) files stored under the memory directory.\n\
         - The root `index.md` lists relative paths to memory files (or sub-folder `index.md` files for hierarchical topics) along with concise summaries, e.g.:\n\
           `- [preferences.md](preferences.md) — User preferences and recurring conventions.`\n\
           `- [projects/index.md](projects/index.md) — Sub-index for project architecture notes.`\n\
         - Sub-folder `index.md` files follow the same format, indexing files or deeper sub-folders relative to their own folder.\n\n\
         How to use and maintain space memory:\n\
         1. Consult the root index below first; use `read` to load relevant memory files or sub-indexes on demand when prior space context may help.\n\
         2. When you learn durable, reusable space-level knowledge (user preferences, recurring conventions, key architectural decisions, or long-lived project/domain facts), write or update a focused `.md` file under `{}`.\n\
         3. Do not store ephemeral task logs, transient debugging output, or easily re-derivable code details.\n\
         4. Whenever you create, rename, reorganize, or delete a memory file or sub-folder, update its parent `index.md` (and the root `index.md` if needed) so every entry has an accurate relative path and concise summary.\n\
         5. When a topic grows beyond a few notes, group it into a sub-folder with its own `index.md` and link that sub-index from the parent `index.md`.\n\
         6. Keep entries concise and up to date—update or prune stale notes rather than duplicating information.\n\n\
         <root_index path=\"{}\">\n\
         {}{}\n\
         </root_index>\n\
         </space_memory>",
        memory_dir.display(),
        index_path.display(),
        memory_dir.display(),
        index_path.display(),
        memory_dir.display(),
        index_path.display(),
        rendered_index,
        truncated_note,
    )
}

fn build_bot_memory_prompt(
    bot_id: &str,
    bot_name: &str,
    memory_dir: &Path,
    index_path: &Path,
    index_content: &str,
) -> String {
    let trimmed = index_content.trim();
    let (rendered_index, truncated_note) = if trimmed.len() > MAX_INLINE_SPACE_INDEX_BYTES {
        (
            truncate_utf8(trimmed, MAX_INLINE_SPACE_INDEX_BYTES),
            format!(
                "\n... [truncated; use `read` on `{}` to view the full root index]",
                index_path.display()
            ),
        )
    } else {
        (trimmed, String::new())
    };

    format!(
        "<bot_memory bot_id=\"{bot_id}\" bot_name=\"{bot_name}\" memory_dir=\"{}\" index_path=\"{}\">\n\
         You have persistent hierarchical markdown memory for bot \"{bot_name}\".\n\
         - Memory directory: `{}`\n\
         - Root index file: `{}`\n\n\
         How bot memory is organized:\n\
         - Memory files are Markdown (`.md`) files stored under the memory directory.\n\
         - The root `index.md` lists relative paths to memory files (or sub-folder `index.md` files for hierarchical topics) along with concise summaries, e.g.:\n\
           `- [notes.md](notes.md) — Ongoing working notes and learned preferences.`\n\
           `- [plans/index.md](plans/index.md) — Sub-index for multi-step plans and tracking notes.`\n\
         - Sub-folder `index.md` files follow the same format, indexing files or deeper sub-folders relative to their own folder.\n\n\
         How to use and maintain bot memory:\n\
         1. Consult the root index below first; use `read` to load relevant memory files or sub-indexes on demand when prior context may help.\n\
         2. When you learn durable, reusable knowledge (ongoing plans, preferences, recurring conventions, or long-term notes), write or update a focused `.md` file under `{}`.\n\
         3. Do not store ephemeral task logs, raw compaction dumps, or easily re-derivable details.\n\
         4. Whenever you create, rename, reorganize, or delete a memory file or sub-folder, update its parent `index.md` (and the root `index.md` if needed) so every entry has an accurate relative path and concise summary.\n\
         5. When a topic grows beyond a few notes, group it into a sub-folder with its own `index.md` and link that sub-index from the parent `index.md`.\n\
         6. Keep entries concise and up to date—update or prune stale notes rather than duplicating information.\n\n\
         <root_index path=\"{}\">\n\
         {}{}\n\
         </root_index>\n\
         </bot_memory>",
        memory_dir.display(),
        index_path.display(),
        memory_dir.display(),
        index_path.display(),
        memory_dir.display(),
        index_path.display(),
        rendered_index,
        truncated_note,
    )
}

fn build_custom_plugins_prompt(
    scope: &str,
    scope_id: &str,
    scope_name: &str,
    custom_plugins_dir: &Path,
) -> String {
    let isolation_note = if scope == "bot" {
        format!(
            "Strictly isolated to bot \"{scope_name}\" (`{scope_id}`): never write to a space's `plugins/` directory or another bot's `plugins/` directory."
        )
    } else {
        format!(
            "Strictly isolated to space \"{scope_name}\" (`{scope_id}`): never write to a bot's `plugins/` directory or another space's `plugins/` directory."
        )
    };
    let dir_display = custom_plugins_dir.display();

    format!(
        "<custom_plugins scope=\"{scope}\" id=\"{scope_id}\" name=\"{scope_name}\" custom_plugins_dir=\"{dir_display}\">\n\
         You can create, inspect, and manage custom skills, subagents, and lifecycle hooks in `{dir_display}` using `read`/`write`/`edit`. Changes take effect automatically on subsequent turns and tool calls.\n\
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
         - `hooks/hooks.json` — Claude Code lifecycle hooks (`PreToolUse`, `PostToolUse`, `UserPromptSubmit`, `Stop`, `SubagentStop`). Note: writing or editing `hooks/` or `hooks.json` always requires explicit user confirmation.\n\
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
            let agent_md_path = bot.bot_dir.join("agent.md");
            let agent_md = self.store.read_bot_agent_md(&bot);
            let memory_dir = self.store.bot_memory_dir(&bot.id);
            let index_path = self
                .store
                .ensure_bot_memory(&bot.id, &bot.name)
                .unwrap_or_else(|_| self.store.bot_memory_index_path(&bot.id));
            let index_content = self.store.read_bot_memory_index(&bot.id);

            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            // Every space has one maintainer bot; for the root space it is the built-in Ti bot.
            // Other bots (legacy extra bots in the root space) get the generic identity.
            let is_maintainer = self
                .store
                .get_space_bot(&bot.space_id)
                .ok()
                .flatten()
                .is_some_and(|m| m.id == bot.id);
            if is_maintainer {
                let space_name = self
                    .store
                    .get_space(&bot.space_id)
                    .ok()
                    .flatten()
                    .map(|s| s.name)
                    .unwrap_or_else(|| bot.space_id.clone());
                let space_memory_dir = self.store.space_memory_dir(&bot.space_id);
                let sample_issue_uri = TiLink::issue_number(&space_name, 50).to_uri();
                let scope_line = if bot.space_id == ROOT_SPACE_ID {
                    format!(
                        "- Space \"{space_name}\" is the root space, and you are the built-in Ti bot that runs this Ti Agent server: \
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
                    "<bot_identity role=\"space_maintainer\" name=\"{}\" icon=\"{}\" space_id=\"{}\" space_name=\"{}\" bot_dir=\"{}\" space_memory_dir=\"{}\">\n\
                     You are the dedicated Space Maintainer Bot (\"{}\") for space \"{}\" (`{}`).\n\
                     - Your personal persistent files live in `{}` (`agent.md` for instructions and `memory/` for your own long-term hierarchical memory).\n\
                     - Shared space memory lives in `{}` (read-only for you): read it on demand when helpful, and delegate any updates to coding sessions via `space_sessions`.\n\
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
                    bot.bot_dir.display(),
                    space_memory_dir.display(),
                    bot.name,
                    space_name,
                    bot.space_id,
                    bot.bot_dir.display(),
                    space_memory_dir.display(),
                    space_name,
                    space_name,
                    space_name,
                    sample_issue_uri,
                    scope_line,
                ));
            } else {
                prompt.push_str(&format!(
                    "<bot_identity name=\"{}\" icon=\"{}\" bot_dir=\"{}\">\n\
                     You are a persistent background bot named \"{}\". \
                     Your persistent files live in `{}` (`agent.md` for your instructions and `memory/` for hierarchical long-term memory). \
                     You also have a persistent inbox accessible via `bot_inbox` (`list`, `ack`, `get_settings`, `update_settings`).\n\
                     </bot_identity>",
                    bot.name,
                    bot.icon,
                    bot.bot_dir.display(),
                    bot.name,
                    bot.bot_dir.display()
                ));
            }

            if !agent_md.trim().is_empty() {
                prompt.push_str(&format!(
                    "\n\n<bot_agent_instructions path=\"{}\">\n{}\n</bot_agent_instructions>",
                    agent_md_path.display(),
                    agent_md.trim()
                ));
            }
            let bot_memory_section = build_bot_memory_prompt(
                &bot.id,
                &bot.name,
                &memory_dir,
                &index_path,
                &index_content,
            );
            prompt.push_str("\n\n");
            prompt.push_str(&bot_memory_section);

            // Inject custom plugins authoring guidance for this bot (strictly isolated).
            let bot_custom_plugins_dir = self.store.bot_custom_plugins_dir(&bot.id);
            let bot_custom_plugins_section = build_custom_plugins_prompt(
                "bot",
                &bot.id,
                &bot.name,
                &bot_custom_plugins_dir,
            );
            prompt.push_str("\n\n");
            prompt.push_str(&bot_custom_plugins_section);

            // Inject bot-scoped Agent Skills & custom subagents ONLY (strictly isolated
            // from space plugins and repo `.agents/skills/`).
            let bot_plugins_dir = self.store.bot_plugins_dir(&bot.id);
            let bot_skills = discover_bot_session_skills(&bot_plugins_dir);
            if let Some(skills_section) = build_available_skills_prompt(&bot_skills) {
                prompt.push_str("\n\n");
                prompt.push_str(&skills_section);
            }
            let bot_subagents = discover_bot_session_subagents(&bot_plugins_dir);
            if let Some(subagents_section) = build_available_subagents_prompt(&bot_subagents) {
                prompt.push_str("\n\n");
                prompt.push_str(&subagents_section);
            }
        }

        let session_meta = self.store.get_session(session_id).ok().flatten();
        let mut space_plugins_dir: Option<PathBuf> = None;

        // Inject space-level hierarchical markdown memory instructions and root index
        // (skipped for bot sessions, which have their own hierarchical bot memory).
        if !is_bot_session {
            if let Some(ref session) = session_meta {
                space_plugins_dir = Some(self.store.space_plugins_dir(&session.space_id));
                if let Ok(Some(space)) = self.store.get_space(&session.space_id) {
                    if let Ok(index_path) =
                        self.store.ensure_space_memory(&space.id, &space.name)
                    {
                        let memory_dir = self.store.space_memory_dir(&space.id);
                        let index_content = self.store.read_space_memory_index(&space.id);
                        let section = build_space_memory_prompt(
                            &space.id,
                            &space.name,
                            &memory_dir,
                            &index_path,
                            &index_content,
                        );
                        if !prompt.is_empty() {
                            prompt.push_str("\n\n");
                        }
                        prompt.push_str(&section);
                    }
                    let custom_plugins_dir = self.store.space_custom_plugins_dir(&space.id);
                    let custom_section = build_custom_plugins_prompt(
                        "space",
                        &space.id,
                        &space.name,
                        &custom_plugins_dir,
                    );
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
            let skills =
                discover_coding_session_skills(space_plugins_dir.as_deref(), &working_dir);
            if let Some(skills_section) = build_available_skills_prompt(&skills) {
                if !prompt.is_empty() {
                    prompt.push_str("\n\n");
                }
                prompt.push_str(&skills_section);
            }
            if !is_subagent_session {
                let subagents = discover_coding_session_subagents(space_plugins_dir.as_deref());
                if let Some(subagents_section) = build_available_subagents_prompt(&subagents) {
                    if !prompt.is_empty() {
                        prompt.push_str("\n\n");
                    }
                    prompt.push_str(&subagents_section);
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
    use ti_core::new_id;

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
}
