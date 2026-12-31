//! Integration tests verifying that `ask_user` questions (`AgentEvent::QuestionAsked`)
//! and newly published Pages (`horsie_page(action: "publish")`) are forwarded into Comms
//! Group Chat (`comms_feed_items` + live `ServerEvent::CommsFeedItemCreated`) (#HorsieDev/124).

use horsie_api::events::ServerEvent;
use horsie_core::{
    AgentEvent, ContentBlock, QuestionBroker, QuestionOption, QuestionRequest, ROOT_SPACE_ID,
    ThinkingLevel, ToolCall, ToolContext,
};
use horsie_extensions::{BUILTIN_HORSIE_SESSION_ID, ROOT_SPACE_NAME};
use horsie_server::runtime::QUESTION_SOURCE_KIND;
use horsie_server::ti_page_tool::{PAGE_PUBLISHED_SOURCE_KIND, TI_PAGE_TOOL_NAME};
use horsie_server::{ServerConfig, ServerHandle, start_server};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", horsie_core::new_id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn start(data: &TempDir) -> ServerHandle {
    start_server(ServerConfig::local_ephemeral(
        data.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server")
}

fn tool_ctx(session_id: &str, working_dir: PathBuf) -> ToolContext {
    let (events, _) = tokio::sync::broadcast::channel(16);
    ToolContext {
        session_id: session_id.to_string(),
        working_dir,
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events,
        subagent_executor: None,
    }
}

fn result_text(res: &horsie_core::ToolResult) -> String {
    res.content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn recv_matching_event<F>(
    rx: &mut tokio::sync::broadcast::Receiver<ServerEvent>,
    predicate: F,
) -> ServerEvent
where
    F: Fn(&ServerEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for SSE event");
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(ev)) if predicate(&ev) => return ev,
            Ok(Ok(_)) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(e)) => panic!("event channel closed: {e}"),
            Err(_) => panic!("timed out waiting for matching SSE event"),
        }
    }
}

#[tokio::test]
async fn question_asked_forwards_to_comms_for_coding_and_root_sessions() {
    let data = TempDir::new("horsie-comms-fwd-q");
    let handle = start(&data).await;
    let state = handle.state.clone();

    let space = state.store.create_space("Alpha").expect("create space");
    let _maintainer = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create maintainer");
    let sess = state
        .store
        .create_session_in_space(&space.id, Some("Deploy check".into()), "demo", "demo-1")
        .expect("create session");

    let mut sse_rx = state.event_tx.subscribe();

    // 1. Coding session question with options (8 options to exercise capping)
    let options: Vec<QuestionOption> = (1..=8)
        .map(|i| QuestionOption {
            id: format!("opt-{i}"),
            label: format!("Choice {i}"),
            description: None,
        })
        .collect();
    let _ = state.agent.event_sender().send(AgentEvent::QuestionAsked {
        request: QuestionRequest {
            id: "q-comms-1".into(),
            session_id: sess.id.clone(),
            tool_call_id: "tc-1".into(),
            prompt: "Which target should we deploy?".into(),
            options,
            allow_multiple: false,
            allow_freeform: true,
        },
    });

    let ev = recv_matching_event(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.source_kind == QUESTION_SOURCE_KIND && e.item.recipient_session_id.as_deref() == Some(sess.id.as_str()))
    })
    .await;
    let ServerEvent::CommsFeedItemCreated(ev) = ev else {
        unreachable!();
    };
    assert_eq!(ev.item.sender_type, "bot");
    assert_eq!(ev.item.sender_name, "Alpha");
    assert_eq!(ev.item.sender_space_id.as_deref(), Some(space.id.as_str()));
    assert_eq!(ev.item.recipient_alias, "@You");
    assert_eq!(ev.item.subject.as_deref(), Some("Question"));
    assert_eq!(ev.item.recipient_session_title.as_deref(), Some("Deploy check"));
    assert!(ev.item.body.contains("Which target should we deploy?"));
    assert!(ev.item.body.contains("- Choice 1"));
    assert!(ev.item.body.contains("- Choice 6"));
    assert!(!ev.item.body.contains("- Choice 7"));
    assert!(ev.item.body.contains("…and 2 more"));
    assert!(
        ev.item
            .body
            .contains(&format!("[Answer in session](horsie://session/{})", sess.id))
    );

    // Verify persisted row in comms_feed_items
    let feed = state
        .store
        .list_comms_feed(None, None, 50)
        .expect("list comms feed");
    assert!(feed.iter().any(|i| i.id == ev.item.id && i.source_kind == QUESTION_SOURCE_KIND));

    // 2. Root Horsie bot question attributes to "Horsie"
    let _root = state
        .store
        .ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Off)
        .expect("ensure root bot");
    let _ = state.agent.event_sender().send(AgentEvent::QuestionAsked {
        request: QuestionRequest {
            id: "q-comms-root".into(),
            session_id: BUILTIN_HORSIE_SESSION_ID.into(),
            tool_call_id: "tc-2".into(),
            prompt: "Confirm cleanup?".into(),
            options: vec![
                QuestionOption {
                    id: "y".into(),
                    label: "Yes".into(),
                    description: None,
                },
                QuestionOption {
                    id: "n".into(),
                    label: "No".into(),
                    description: None,
                },
            ],
            allow_multiple: false,
            allow_freeform: false,
        },
    });

    let root_ev = recv_matching_event(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.source_kind == QUESTION_SOURCE_KIND && e.item.recipient_session_id.as_deref() == Some(BUILTIN_HORSIE_SESSION_ID))
    })
    .await;
    let ServerEvent::CommsFeedItemCreated(root_ev) = root_ev else {
        unreachable!();
    };
    assert_eq!(root_ev.item.sender_name, ROOT_SPACE_NAME);
    assert_eq!(root_ev.item.sender_space_id.as_deref(), Some(ROOT_SPACE_ID));
    assert!(root_ev.item.sender_icon.is_some());
    assert!(root_ev.item.body.contains("- Yes"));
    assert!(root_ev.item.body.contains("- No"));
}

#[tokio::test]
async fn horsie_page_publish_forwards_to_comms_and_update_does_not() {
    let data = TempDir::new("horsie-comms-fwd-page");
    let handle = start(&data).await;
    let state = handle.state.clone();

    let space = state.store.create_space("Beta").expect("create space");
    let _maintainer = state
        .store
        .ensure_space_bot(&space.id, ThinkingLevel::Medium)
        .expect("create maintainer");
    let sess = state
        .store
        .create_session_in_space(&space.id, Some("Spec writer".into()), "demo", "demo-1")
        .expect("create session");

    let page_tool = state
        .agent
        .extensions
        .tools
        .get(TI_PAGE_TOOL_NAME)
        .expect("horsie_page tool registered");
    let ctx = tool_ctx(&sess.id, space.workspace_dir.clone());
    let mut sse_rx = state.event_tx.subscribe();

    let sections = json!([{
        "id": "s1",
        "title": "Plan",
        "blocks": [{ "type": "markdown", "id": "b1", "content": "Details here." }]
    }]);

    // 1. Publish with summary -> persists & emits CommsFeedItemCreated
    let pub_res = page_tool
        .execute(
            &ToolCall {
                id: "tc-pub-1".into(),
                name: TI_PAGE_TOOL_NAME.into(),
                arguments: json!({
                    "action": "publish",
                    "title": "Release Checklist",
                    "summary": "Steps required before shipping v2.",
                    "sections": sections
                }),
                provider_meta: Default::default(),
            },
            &ctx,
        )
        .await
        .expect("execute publish");
    assert!(!pub_res.is_error, "publish error: {}", result_text(&pub_res));
    let pub_json: Value = serde_json::from_str(&result_text(&pub_res)).unwrap();
    let page_id = pub_json["page_id"].as_str().unwrap().to_string();

    let ev = recv_matching_event(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.source_kind == PAGE_PUBLISHED_SOURCE_KIND)
    })
    .await;
    let ServerEvent::CommsFeedItemCreated(ev) = ev else {
        unreachable!();
    };
    assert_eq!(ev.item.sender_type, "bot");
    assert_eq!(ev.item.sender_name, "Beta");
    assert_eq!(ev.item.sender_space_id.as_deref(), Some(space.id.as_str()));
    assert_eq!(ev.item.recipient_alias, "@You");
    assert_eq!(ev.item.subject.as_deref(), Some("Release Checklist"));
    assert!(ev.item.body.contains("Steps required before shipping v2."));
    assert!(
        ev.item
            .body
            .contains(&format!("[Open Page](horsie://page/{page_id})"))
    );

    let feed_after_publish = state
        .store
        .list_comms_feed(None, None, 50)
        .expect("list comms feed");
    let published_count = feed_after_publish
        .iter()
        .filter(|i| i.source_kind == PAGE_PUBLISHED_SOURCE_KIND)
        .count();
    assert_eq!(published_count, 1);

    // 2. Update & archive must NOT emit another CommsFeedItemCreated
    let upd_res = page_tool
        .execute(
            &ToolCall {
                id: "tc-upd-1".into(),
                name: TI_PAGE_TOOL_NAME.into(),
                arguments: json!({
                    "action": "update",
                    "page_id": page_id,
                    "title": "Release Checklist v2",
                    "summary": "Updated summary.",
                    "sections": sections
                }),
                provider_meta: Default::default(),
            },
            &ctx,
        )
        .await
        .expect("execute update");
    assert!(!upd_res.is_error, "update error: {}", result_text(&upd_res));

    let arch_res = page_tool
        .execute(
            &ToolCall {
                id: "tc-arch-1".into(),
                name: TI_PAGE_TOOL_NAME.into(),
                arguments: json!({
                    "action": "archive",
                    "page_id": page_id
                }),
                provider_meta: Default::default(),
            },
            &ctx,
        )
        .await
        .expect("execute archive");
    assert!(!arch_res.is_error, "archive error: {}", result_text(&arch_res));

    let saw_duplicate = tokio::time::timeout(Duration::from_millis(250), async {
        loop {
            match sse_rx.recv().await {
                Ok(ServerEvent::CommsFeedItemCreated(e))
                    if e.item.source_kind == PAGE_PUBLISHED_SOURCE_KIND =>
                {
                    return true;
                }
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(!saw_duplicate, "update/archive must not emit page_published");

    let feed_after_update = state
        .store
        .list_comms_feed(None, None, 50)
        .expect("list comms feed");
    let published_count_after = feed_after_update
        .iter()
        .filter(|i| i.source_kind == PAGE_PUBLISHED_SOURCE_KIND)
        .count();
    assert_eq!(published_count_after, 1);
}
