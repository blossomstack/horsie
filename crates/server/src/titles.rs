use crate::runtime::ServerState;
use std::sync::Arc;
use horsie_core::{ClassifierConfig, TitleKind, generate_title};
use horsie_extensions::SessionStore;

const NEW_SESSION_TITLE: &str = "New Session";

impl ServerState {
    /// The configured title model, else the classifier model.
    pub fn title_model_config(&self) -> ClassifierConfig {
        self.settings.read(|s| {
            if s.title_model.is_configured() {
                ClassifierConfig {
                    provider_id: s.title_model.provider_id.clone(),
                    model_id: s.title_model.model_id.clone(),
                    timeout_secs: s.classifier.timeout_secs,
                }
            } else {
                s.classifier.clone()
            }
        })
    }

    /// Whether `session_title` is still the one the server gave a session before titling it.
    pub fn session_title_untouched(session_title: &str, prompt: &str) -> bool {
        session_title == NEW_SESSION_TITLE
            || SessionStore::default_title_from_text(prompt).as_deref() == Some(session_title)
    }

    /// Names a new session after its first user message, unless the title changes meanwhile.
    pub fn spawn_session_title(self: &Arc<Self>, session_id: String, prompt: String) {
        let cfg = self.title_model_config();
        if prompt.trim().is_empty() || !cfg.is_configured() {
            return;
        }
        let state = self.clone();
        tokio::spawn(async move {
            let Some(title) =
                generate_title(&state.providers, &cfg, TitleKind::Session, &prompt).await
            else {
                return;
            };
            let Ok(Some(current)) = state.store.get_session(&session_id) else {
                return;
            };
            if !Self::session_title_untouched(&current.title, &prompt) {
                return;
            }
            if let Err(err) = state.store.update_session_title(&session_id, &title) {
                tracing::warn!(session_id = %session_id, error = %err, "failed to save session title");
                return;
            }
            if let Ok(Some(updated)) = state.store.get_session(&session_id) {
                state.emit_session_updated(&updated);
            }
        });
    }

    /// Replaces an issue's raw-text title with a generated one, moving the text into the
    /// description, unless the issue is edited meanwhile.
    pub fn spawn_issue_title(self: &Arc<Self>, issue_id: String, original: String) {
        let cfg = self.title_model_config();
        if original.trim().is_empty() || !cfg.is_configured() {
            return;
        }
        let state = self.clone();
        tokio::spawn(async move {
            let Some(title) =
                generate_title(&state.providers, &cfg, TitleKind::Issue, &original).await
            else {
                return;
            };
            let Ok(Some(mut issue)) = state.store.get_issue(&issue_id) else {
                return;
            };
            if issue.title != original || !issue.description.is_empty() {
                return;
            }
            issue.description = if title.eq_ignore_ascii_case(&original) {
                String::new()
            } else {
                original
            };
            issue.title = title;
            if let Err(err) = state.store.update_issue(&issue) {
                tracing::warn!(issue_id = %issue_id, error = %err, "failed to save issue title");
                return;
            }
            if let Ok(Some(updated)) = state.store.get_issue(&issue_id) {
                state.emit_issue_updated(&updated);
            }
        });
    }
}
