use jarvis_core::{
    Agent, AgentEvent, AgentRunConfig, ContentBlock, ExtensionHost, ModelRequest, ProviderRegistry,
    QuestionAnswer, StopReason, ToolRegistry, new_id,
};
use jarvis_extensions::{
    CoreToolsExtension, ProjectContextExtension, SessionStore, SessionStoreExtension,
};
use jarvis_providers::DemoProvider;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("jarvis-test-{name}-{}", new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn test_session_store_sqlite_index_and_jsonl_persistence() {
    let dir = temp_dir("store");
    let store = SessionStore::open(&dir).unwrap();

    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    providers.register(Arc::new(DemoProvider::new()));

    let host = ExtensionHost::new(tools, providers);
    host.register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
        .unwrap();
    host.register_extension(Arc::new(CoreToolsExtension))
        .unwrap();

    let agent = Agent::new(host);
    let session = store
        .create_session(None, "demo", "jarvis-demo-v1", dir.clone())
        .unwrap();

    assert!(session.jsonl_path.exists());

    let config = AgentRunConfig {
        session_id: session.id.clone(),
        provider_id: "demo".to_string(),
        model_id: "jarvis-demo-v1".to_string(),
        working_dir: dir.clone(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
    };

    let mut history = Vec::new();
    let stop = agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: "check files".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(stop, StopReason::EndTurn);
    // User -> Assistant(thinking + bash tool_call) -> Tool(tool_result) -> Assistant(final text)
    assert!(history.len() >= 4);

    // Reload from JSONL and verify persistence matches in-memory history
    let reloaded = store.load_messages(&session.id).unwrap();
    assert_eq!(reloaded.len(), history.len());

    // Verify SQLite metadata updated (auto-titled from first user message + message_count)
    let meta = store.get_session(&session.id).unwrap().unwrap();
    assert_eq!(meta.title, "check files");
    assert_eq!(meta.message_count, history.len());

    // Delete removes both SQLite row and JSONL file
    store.delete_session(&session.id).unwrap();
    assert!(store.get_session(&session.id).unwrap().is_none());
    assert!(!session.jsonl_path.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_interactive_question_flow() {
    let dir = temp_dir("question");
    let store = SessionStore::open(&dir).unwrap();
    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    providers.register(Arc::new(DemoProvider::new()));

    let host = ExtensionHost::new(tools, providers);
    host.register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
        .unwrap();
    host.register_extension(Arc::new(CoreToolsExtension))
        .unwrap();

    let agent = Agent::new(host);
    let session = store
        .create_session(None, "demo", "jarvis-demo-v1", dir.clone())
        .unwrap();

    // Listen for QuestionAsked and answer it automatically
    let mut rx = agent.subscribe();
    let broker = agent.question_broker.clone();
    let responder = tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let AgentEvent::QuestionAsked { request } = ev {
                broker.submit_answer(QuestionAnswer {
                    question_id: request.id,
                    selected_options: vec!["minimal".to_string()],
                    freeform_text: None,
                    declined: false,
                });
                break;
            }
        }
    });

    let config = AgentRunConfig {
        session_id: session.id.clone(),
        provider_id: "demo".to_string(),
        model_id: "jarvis-demo-v1".to_string(),
        working_dir: dir.clone(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
    };

    let mut history = Vec::new();
    let stop = agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: "ask me a question".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();

    responder.await.unwrap();
    assert_eq!(stop, StopReason::EndTurn);
    let final_text = history.last().unwrap().plain_text();
    assert!(final_text.contains("minimal"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_interrupt_session() {
    let dir = temp_dir("interrupt");
    let store = SessionStore::open(&dir).unwrap();
    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    providers.register(Arc::new(DemoProvider::new()));

    let host = ExtensionHost::new(tools, providers);
    host.register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
        .unwrap();
    host.register_extension(Arc::new(CoreToolsExtension))
        .unwrap();

    let agent = Agent::new(host);
    let session = store
        .create_session(None, "demo", "jarvis-demo-v1", dir.clone())
        .unwrap();

    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        cancel_clone.cancel();
    });

    let config = AgentRunConfig {
        session_id: session.id.clone(),
        provider_id: "demo".to_string(),
        model_id: "jarvis-demo-v1".to_string(),
        working_dir: dir.clone(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
    };

    let mut history = Vec::new();
    let stop = agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: "slow task".to_string(),
            }],
            cancel,
        )
        .await
        .unwrap();

    assert_eq!(stop, StopReason::Interrupted);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_project_context_loads_agent_md() {
    let dir = temp_dir("agent_md");
    std::fs::write(dir.join("agent.md"), "Always prefer concise Rust idioms.").unwrap();

    let store = SessionStore::open(&dir).unwrap();
    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    let host = ExtensionHost::new(tools, providers);
    host.register_extension(Arc::new(ProjectContextExtension::new(store.clone())))
        .unwrap();

    let session = store
        .create_session(None, "demo", "jarvis-demo-v1", dir.clone())
        .unwrap();

    let mut req = ModelRequest {
        model: "jarvis-demo-v1".to_string(),
        system_prompt: Some("Base prompt.".to_string()),
        messages: Vec::new(),
        tools: Vec::new(),
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        provider_options: Default::default(),
    };

    for hook in host.hooks() {
        hook.before_model_request(&session.id, &mut req)
            .await
            .unwrap();
    }

    let prompt = req.system_prompt.unwrap();
    assert!(prompt.contains("Base prompt."));
    assert!(prompt.contains("Always prefer concise Rust idioms."));
    assert!(prompt.contains("<agent_instructions"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_spaces_and_decoupled_projects() {
    let dir = temp_dir("spaces_projects");
    let store = SessionStore::open(&dir).unwrap();

    // Default space auto-created
    let spaces = store.list_spaces().unwrap();
    assert_eq!(spaces.len(), 1);
    assert_eq!(spaces[0].name, "Default");

    // Create a second space and a project
    let work = store.create_space("Work").unwrap();
    let proj_dir = dir.join("my-repo");
    std::fs::create_dir_all(&proj_dir).unwrap();
    let project = store.create_project(None, proj_dir.clone()).unwrap();
    assert_eq!(project.name, "my-repo");

    // Create session inside Work space using project
    let sess = store
        .create_session_in_space(
            &work.id,
            Some(project.id.clone()),
            None,
            "demo",
            "jarvis-demo-v1",
            project.path.clone(),
        )
        .unwrap();
    assert_eq!(sess.space_id, work.id);
    assert_eq!(store.list_sessions_in_space(&work.id).unwrap().len(), 1);
    assert_eq!(store.list_sessions_in_space("default").unwrap().len(), 0);

    // Deleting project keeps the session intact (decoupled)
    store.delete_project(&project.id).unwrap();
    assert!(store.list_projects().unwrap().is_empty());
    let loaded = store.get_session(&sess.id).unwrap().unwrap();
    assert_eq!(loaded.project_id, None);
    assert_eq!(loaded.working_dir, proj_dir);

    // Deleting Work space removes it cleanly
    store.delete_space(&work.id).unwrap();
    assert_eq!(store.list_spaces().unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_session_archiving_and_retention_purge() {
    use chrono::{Duration, Utc};

    let dir = temp_dir("archive_retention");
    let store = SessionStore::open(&dir).unwrap();

    let s_active = store
        .create_session(Some("Active".into()), "demo", "jarvis-demo-v1", dir.clone())
        .unwrap();
    let s_recent = store
        .create_session(Some("Recent Archive".into()), "demo", "jarvis-demo-v1", dir.clone())
        .unwrap();
    let s_old = store
        .create_session(Some("Old Archive".into()), "demo", "jarvis-demo-v1", dir.clone())
        .unwrap();

    let now = Utc::now();
    // Archive s_recent 10 days ago, s_old 31 days ago
    store
        .archive_session_at(&s_recent.id, now - Duration::days(10))
        .unwrap();
    store
        .archive_session_at(&s_old.id, now - Duration::days(31))
        .unwrap();

    // Active lists exclude archived sessions, while JSONL files remain intact
    let visible = store.list_sessions().unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, s_active.id);
    assert_eq!(store.list_archived_sessions().unwrap().len(), 2);
    assert!(s_recent.jsonl_path.exists());
    assert!(s_old.jsonl_path.exists());

    // Purge with 30-day retention removes only s_old (both SQLite row and JSONL file)
    let purged = store.purge_expired_archived_sessions_at(30, now).unwrap();
    assert_eq!(purged, 1);
    assert!(store.get_session(&s_old.id).unwrap().is_none());
    assert!(!s_old.jsonl_path.exists());
    assert!(store.get_session(&s_recent.id).unwrap().is_some());
    assert!(s_recent.jsonl_path.exists());

    // Lowering retention to 7 days purges s_recent as well
    let purged_again = store.purge_expired_archived_sessions_at(7, now).unwrap();
    assert_eq!(purged_again, 1);
    assert!(store.get_session(&s_recent.id).unwrap().is_none());
    assert!(!s_recent.jsonl_path.exists());
    assert_eq!(store.list_sessions().unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_pending_messages_persist_across_reopen() {
    use jarvis_core::Message;

    let dir = temp_dir("pending_messages");
    let session_id = {
        let store = SessionStore::open(&dir).unwrap();
        let sess = store
            .create_session(Some("Queued".into()), "demo", "jarvis-demo-v1", dir.clone())
            .unwrap();

        let m1 = Message::user_text("first queued");
        let m2 = Message::user_text("second queued");
        let m3 = Message::user_text("third queued");
        store.enqueue_pending_message(&sess.id, &m1).unwrap();
        store.enqueue_pending_message(&sess.id, &m2).unwrap();
        store.enqueue_pending_message(&sess.id, &m3).unwrap();

        // Remove the middle one
        store.remove_pending_message(&m2.id).unwrap();
        sess.id
    };

    // Simulate app restart by reopening SessionStore on the same directory
    let store = SessionStore::open(&dir).unwrap();
    let pending = store.list_pending_messages(&session_id).unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].plain_text(), "first queued");
    assert_eq!(pending[1].plain_text(), "third queued");

    // Pop in strict FIFO order
    let first = store.pop_next_pending_message(&session_id).unwrap().unwrap();
    assert_eq!(first.plain_text(), "first queued");
    let second = store.pop_next_pending_message(&session_id).unwrap().unwrap();
    assert_eq!(second.plain_text(), "third queued");
    assert!(store.pop_next_pending_message(&session_id).unwrap().is_none());

    // Drain all pending messages together in FIFO order
    let m4 = Message::user_text("batch one");
    let m5 = Message::user_text("batch two");
    store.enqueue_pending_message(&session_id, &m4).unwrap();
    store.enqueue_pending_message(&session_id, &m5).unwrap();
    let drained = store.drain_pending_messages(&session_id).unwrap();
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].plain_text(), "batch one");
    assert_eq!(drained[1].plain_text(), "batch two");
    assert!(store.list_pending_messages(&session_id).unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}
