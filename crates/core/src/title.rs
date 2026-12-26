use crate::provider::{ModelProvider, ModelRequest, ModelStreamEvent, ProviderRegistry};
use crate::types::{ClassifierConfig, Message, ThinkingLevel};
use futures::StreamExt;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleKind {
    Session,
    Issue,
}

const SESSION_TITLE_SYSTEM_PROMPT: &str = "\
You generate concise, descriptive titles for coding assistant chat sessions.\n\
Return ONLY the title as plain text: 3 to 7 words, max 60 characters, no surrounding quotes, no markdown, no prefixes like \"Title:\", and no trailing period.\n\
Match the language of the user's message.";

const ISSUE_TITLE_SYSTEM_PROMPT: &str = "\
You generate concise, actionable titles for software engineering issues/tasks.\n\
Return ONLY the title as plain text: 3 to 8 words, max 60 characters, no surrounding quotes, no markdown, no prefixes like \"Issue:\" or \"Title:\", and no trailing period.\n\
Match the language of the user's message.";

/// Builds the lightweight `ModelRequest` for title generation.
pub fn build_title_request(model_id: &str, kind: TitleKind, input: &str) -> ModelRequest {
    let trimmed = input.trim();
    const MAX_INPUT_CHARS: usize = 1000;
    let snippet: String = if trimmed.chars().count() > MAX_INPUT_CHARS {
        let mut s: String = trimmed.chars().take(MAX_INPUT_CHARS).collect();
        s.push('…');
        s
    } else {
        trimmed.to_string()
    };

    let system_prompt = match kind {
        TitleKind::Session => SESSION_TITLE_SYSTEM_PROMPT,
        TitleKind::Issue => ISSUE_TITLE_SYSTEM_PROMPT,
    };

    let user_prompt = match kind {
        TitleKind::Session => format!("User prompt:\n{snippet}\n\nSession title:"),
        TitleKind::Issue => format!("Issue description:\n{snippet}\n\nIssue title:"),
    };

    ModelRequest {
        model: model_id.to_string(),
        system_prompt: Some(system_prompt.to_string()),
        messages: vec![Message::user_text(user_prompt)],
        tools: Vec::new(),
        // Keep headroom for thinking-enabled models (e.g. Gemini 3/4, reasoning models)
        // whose internal reasoning tokens count against `max_tokens` even when hidden.
        max_tokens: Some(1024),
        temperature: Some(0.2),
        thinking_level: Some(ThinkingLevel::Off),
        provider_options: BTreeMap::new(),
    }
}

/// Cleans up a raw model response into a single-line title. Returns `None` if empty.
pub fn sanitize_generated_title(raw: &str) -> Option<String> {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;

    let mut text = first_line.trim();
    for prefix in ["title:", "session:", "issue:", "session title:", "issue title:"] {
        if let Some(rest) = text
            .get(..prefix.len())
            .filter(|p| p.eq_ignore_ascii_case(prefix))
            .and_then(|_| text.get(prefix.len()..))
        {
            text = rest.trim();
            break;
        }
    }

    text = text.trim_matches(|c| matches!(c, '"' | '\'' | '`' | '*' | '_'));
    text = text.trim().trim_end_matches(['.', ':']).trim();

    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }

    const MAX_TITLE_CHARS: usize = 72;
    if collapsed.chars().count() > MAX_TITLE_CHARS {
        let mut truncated: String = collapsed.chars().take(MAX_TITLE_CHARS - 1).collect();
        truncated = truncated.trim_end().to_string();
        truncated.push('…');
        Some(truncated)
    } else {
        Some(collapsed)
    }
}

/// Generates a concise title using the configured fast/classifier model.
/// Returns `None` immediately (skipping any LLM call) if no classifier model is configured,
/// or on empty input, provider error, or timeout so callers fall back to default title logic.
pub async fn generate_title(
    providers: &ProviderRegistry,
    classifier_cfg: &ClassifierConfig,
    kind: TitleKind,
    input: &str,
) -> Option<String> {
    if input.trim().is_empty() || !classifier_cfg.is_configured() {
        return None;
    }

    let provider_id = classifier_cfg.provider_id.as_deref()?;
    let model_id = classifier_cfg.model_id.as_deref()?;

    let provider: Arc<dyn ModelProvider> = match providers.get(provider_id) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(
                provider_id,
                model_id,
                kind = ?kind,
                error = %err,
                "title generation skipped: provider not found"
            );
            return None;
        }
    };
    let request = build_title_request(model_id, kind, input);
    let timeout = Duration::from_secs(classifier_cfg.timeout_secs.clamp(1, 15));
    let cancel = CancellationToken::new();

    let eval_future = async {
        let mut stream = match provider.stream(request, cancel.clone()).await {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(
                    provider_id,
                    model_id,
                    kind = ?kind,
                    error = %err,
                    "title generation failed to start stream"
                );
                return None;
            }
        };
        let mut text = String::new();
        let mut stop_reason = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(ModelStreamEvent::TextDelta(delta)) => text.push_str(&delta),
                Ok(ModelStreamEvent::Done { stop_reason: reason }) => {
                    stop_reason = Some(reason);
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        provider_id,
                        model_id,
                        kind = ?kind,
                        error = %err,
                        "title generation stream error"
                    );
                    return None;
                }
            }
        }
        let sanitized = sanitize_generated_title(&text);
        if sanitized.is_none() {
            tracing::warn!(
                provider_id,
                model_id,
                kind = ?kind,
                stop_reason = ?stop_reason,
                raw_len = text.len(),
                "title generation returned empty or unsanitizable output"
            );
        }
        sanitized
    };

    match tokio::time::timeout(timeout, eval_future).await {
        Ok(title) => title,
        Err(_) => {
            cancel.cancel();
            tracing::warn!(
                provider_id,
                model_id,
                kind = ?kind,
                timeout_secs = timeout.as_secs(),
                "title generation timed out"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ModelEventStream, ModelInfo};
    use crate::types::StopReason;
    use async_trait::async_trait;
    use futures::stream;

    struct MockTitleProvider {
        id: String,
        response: String,
    }

    #[async_trait]
    impl ModelProvider for MockTitleProvider {
        fn id(&self) -> &str {
            &self.id
        }

        fn name(&self) -> &str {
            "MockTitle"
        }

        fn models(&self) -> Vec<ModelInfo> {
            vec![]
        }

        async fn stream(
            &self,
            _request: ModelRequest,
            _cancel: CancellationToken,
        ) -> crate::error::Result<ModelEventStream> {
            let text = self.response.clone();
            let s = stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta(text)),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]);
            Ok(Box::pin(s))
        }
    }

    #[test]
    fn sanitize_strips_quotes_prefixes_and_trailing_period() {
        assert_eq!(
            sanitize_generated_title("  Title: \"Fix login timeout bug.\"  \nextra line"),
            Some("Fix login timeout bug".to_string())
        );
        assert_eq!(
            sanitize_generated_title("Issue: `Add dark mode toggle`"),
            Some("Add dark mode toggle".to_string())
        );
        assert_eq!(sanitize_generated_title("   \n  "), None);
    }

    #[tokio::test]
    async fn generate_title_uses_classifier_model_when_configured() {
        let registry = ProviderRegistry::new();
        registry.register(Arc::new(MockTitleProvider {
            id: "fast".into(),
            response: "\"Quick switcher Shift+Enter issue creation.\"".into(),
        }));

        let cfg = ClassifierConfig {
            provider_id: Some("fast".into()),
            model_id: Some("fast-mini".into()),
            timeout_secs: 5,
        };

        let title = generate_title(
            &registry,
            &cfg,
            TitleKind::Issue,
            "let's use shift + enter in the switcher to create a new issue",
        )
        .await;

        assert_eq!(
            title,
            Some("Quick switcher Shift+Enter issue creation".to_string())
        );
    }

    #[tokio::test]
    async fn generate_title_skips_llm_when_classifier_unset() {
        let registry = ProviderRegistry::new();
        registry.register(Arc::new(MockTitleProvider {
            id: "vertex".into(),
            response: "Should not be called".into(),
        }));

        let title = generate_title(
            &registry,
            &ClassifierConfig::default(),
            TitleKind::Session,
            "can you help me refactor the session store sqlite queries?",
        )
        .await;

        assert_eq!(title, None);
    }
}
