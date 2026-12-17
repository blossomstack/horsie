use crate::SessionStore;
use async_trait::async_trait;
use jarvis_core::{Extension, ExtensionContext, Hook, HookAction, ModelRequest, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const CANDIDATE_FILENAMES: &[&str] = &["AGENT.md", "AGENTS.md", "agent.md", "agents.md"];

/// Discovers and reads project instruction files (`AGENT.md` / `AGENTS.md` / `agent.md`)
/// in `working_dir` (and optional global `~/.jarvis/AGENT.md`).
pub fn load_agent_markdown(working_dir: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // 1. Optional global instructions in ~/.jarvis/
    let global_dir = SessionStore::default_data_dir();
    if let Some((p, content)) = find_first_in_dir(&global_dir) {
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

struct ProjectContextHook {
    store: Arc<SessionStore>,
}

#[async_trait]
impl Hook for ProjectContextHook {
    fn id(&self) -> &str {
        "jarvis.project_context"
    }

    async fn before_model_request(
        &self,
        session_id: &str,
        request: &mut ModelRequest,
    ) -> Result<HookAction> {
        let mut prompt = request.system_prompt.take().unwrap_or_default();

        // If this session belongs to a persistent Bot, inject its local agent.md and memory.md
        if let Ok(Some(bot)) = self.store.get_bot_by_session_id(session_id) {
            let agent_md_path = bot.bot_dir.join("agent.md");
            let memory_md_path = bot.bot_dir.join("memory.md");
            let agent_md = self.store.read_bot_agent_md(&bot);
            let memory_md = self.store.read_bot_memory_md(&bot);

            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&format!(
                "<bot_identity name=\"{}\" icon=\"{}\" bot_dir=\"{}\">\n\
                 You are a persistent background bot named \"{}\". \
                 Your persistent files live in `{}` (`agent.md` for your instructions and `memory.md` for long-term memory). \
                 You may read or update `memory.md` when you learn important facts to remember across compactions.\n\
                 </bot_identity>",
                bot.name,
                bot.icon,
                bot.bot_dir.display(),
                bot.name,
                bot.bot_dir.display()
            ));

            if !agent_md.trim().is_empty() {
                prompt.push_str(&format!(
                    "\n\n<bot_agent_instructions path=\"{}\">\n{}\n</bot_agent_instructions>",
                    agent_md_path.display(),
                    agent_md.trim()
                ));
            }
            if !memory_md.trim().is_empty() {
                prompt.push_str(&format!(
                    "\n\n<bot_memory path=\"{}\">\n{}\n</bot_memory>",
                    memory_md_path.display(),
                    memory_md.trim()
                ));
            }
        }

        let working_dir = self
            .store
            .get_session(session_id)
            .ok()
            .flatten()
            .map(|m| m.working_dir)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let docs = load_agent_markdown(&working_dir);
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

/// Extension that automatically loads `AGENT.md` / `AGENTS.md` / `agent.md` into the session's system prompt.
pub struct ProjectContextExtension {
    store: Arc<SessionStore>,
}

impl ProjectContextExtension {
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }
}

impl Extension for ProjectContextExtension {
    fn id(&self) -> &str {
        "jarvis.extension.project_context"
    }

    fn name(&self) -> &str {
        "Project Context (AGENT.md / AGENTS.md loader)"
    }

    fn register(&self, ctx: &mut ExtensionContext<'_>) -> Result<()> {
        ctx.register_hook(Arc::new(ProjectContextHook {
            store: self.store.clone(),
        }));
        Ok(())
    }
}
