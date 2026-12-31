use horsie_core::{
    Agent, AgentEvent, AgentRunConfig, ClassifierConfig, ContentBlock,
    DEFAULT_MAX_SUBAGENTS_PER_SESSION, ExtensionHost, ModelRequest, PermissionMode,
    ProviderRegistry, QuestionAnswer, StopReason, ToolRegistry, new_id,
};
use horsie_extensions::{
    CoreToolsExtension, SessionContextExtension, SessionStore, SessionStoreExtension,
};
use horsie_providers::DemoProvider;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Creates a session in the store's first-run space.
fn new_session(
    store: &SessionStore,
    title: Option<String>,
    provider_id: &str,
    model_id: &str,
) -> horsie_core::Result<horsie_core::SessionMeta> {
    let space_id = store.list_spaces()?[0].id.clone();
    store.create_session_in_space(&space_id, title, provider_id, model_id)
}

fn is_short_space_id(id: &str) -> bool {
    regex::Regex::new("^[a-z0-9]{8}$").unwrap().is_match(id)
}

#[test]
fn test_create_space_with_only_a_name_gets_short_unique_id() {
    let dir = temp_dir("short_space_ids");
    let store = SessionStore::open(&dir).unwrap();
    let mut ids = std::collections::HashSet::new();
    for i in 0..50 {
        let space = store.create_space(format!("Space {i}")).unwrap();
        assert!(is_short_space_id(&space.id), "{}", space.id);
        assert!(ids.insert(space.id.clone()), "duplicate id {}", space.id);
        assert_eq!(store.get_space(&space.id).unwrap().unwrap().name, format!("Space {i}"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ti-test-{name}-{}", new_id()));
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
    let session = new_session(&store, None, "demo", "ti-demo-v1")
        .unwrap();

    assert!(session.jsonl_path.exists());

    let config = AgentRunConfig {
        session_id: session.id.clone(),
        provider_id: "demo".to_string(),
        model_id: "ti-demo-v1".to_string(),
        working_dir: dir.clone(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        max_subagents: DEFAULT_MAX_SUBAGENTS_PER_SESSION,
        permission_mode: PermissionMode::Auto,
        unattended: false,
        classifier: ClassifierConfig::default(),
        allowed_tools: None,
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
    let session = new_session(&store, None, "demo", "ti-demo-v1")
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
        model_id: "ti-demo-v1".to_string(),
        working_dir: dir.clone(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        max_subagents: DEFAULT_MAX_SUBAGENTS_PER_SESSION,
        permission_mode: PermissionMode::Auto,
        unattended: false,
        classifier: ClassifierConfig::default(),
        allowed_tools: None,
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
    let session = new_session(&store, None, "demo", "ti-demo-v1")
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
        model_id: "ti-demo-v1".to_string(),
        working_dir: dir.clone(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        max_subagents: DEFAULT_MAX_SUBAGENTS_PER_SESSION,
        permission_mode: PermissionMode::Auto,
        unattended: false,
        classifier: ClassifierConfig::default(),
        allowed_tools: None,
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
async fn test_session_context_loads_agent_md() {
    let dir = temp_dir("agent_md");
    std::fs::write(dir.join("agent.md"), "Always prefer concise Rust idioms.").unwrap();

    let store = SessionStore::open(&dir).unwrap();
    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    let host = ExtensionHost::new(tools, providers);
    host.register_extension(Arc::new(SessionContextExtension::new(store.clone())))
        .unwrap();

    let session = new_session(&store, None, "demo", "ti-demo-v1")
        .unwrap();

    let mut req = ModelRequest {
        model: "ti-demo-v1".to_string(),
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
fn test_spaces_sessions_and_workspaces() {
    let dir = temp_dir("spaces_workspaces");
    let store = SessionStore::open(&dir).unwrap();

    // First run creates one ordinary space, listed after the root space
    let all_spaces = store.list_spaces().unwrap();
    assert_eq!(all_spaces.len(), 2);
    assert!(all_spaces[0].is_root());
    let spaces = store.list_user_spaces().unwrap();
    assert_eq!(spaces.len(), 1);
    assert_eq!(spaces[0].name, horsie_extensions::FIRST_SPACE_NAME);
    assert!(is_short_space_id(&spaces[0].id), "{}", spaces[0].id);

    // Create a second space and rename it
    let work = store.create_space("Work").unwrap();
    let renamed = store.rename_space(&work.id, "  Engineering  ").unwrap();
    assert_eq!(renamed.id, work.id);
    assert_eq!(renamed.name, "Engineering");
    assert_eq!(store.get_space(&work.id).unwrap().unwrap().name, "Engineering");
    assert!(store.rename_space(&work.id, "   ").is_err());
    assert!(store.rename_space("nonexistent-space", "Nope").is_err());
    assert!(store.rename_space(horsie_extensions::ROOT_SPACE_ID, "Hacked").is_err());

    // A space's sessions all run in its workspace folder
    assert!(work.workspace_dir.is_dir());
    assert_eq!(work.workspace_dir, dir.join("workspaces").join(&work.id));
    let sess = store
        .create_session_in_space(&work.id, None, "demo", "ti-demo-v1")
        .unwrap();
    assert_eq!(sess.space_id, work.id);
    assert_eq!(store.list_sessions_in_space(&work.id).unwrap().len(), 1);
    let first_space_id = store.list_user_spaces().unwrap()[0].id.clone();
    assert_eq!(store.list_sessions_in_space(&first_space_id).unwrap().len(), 0);

    // Deleting Work space removes it cleanly
    store.delete_space(&work.id).unwrap();
    assert_eq!(store.list_user_spaces().unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_session_archiving_and_retention_purge() {
    use chrono::{Duration, Utc};

    let dir = temp_dir("archive_retention");
    let store = SessionStore::open(&dir).unwrap();

    let s_active = new_session(&store, Some("Active".into()), "demo", "ti-demo-v1")
        .unwrap();
    let s_recent = new_session(&store, Some("Recent Archive".into()), "demo", "ti-demo-v1")
        .unwrap();
    let s_old = new_session(&store, Some("Old Archive".into()), "demo", "ti-demo-v1")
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
    use horsie_core::Message;

    let dir = temp_dir("pending_messages");
    let session_id = {
        let store = SessionStore::open(&dir).unwrap();
        let sess = new_session(&store, Some("Queued".into()), "demo", "ti-demo-v1")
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

#[test]
fn test_fork_session_from_message() {
    use horsie_core::{Message, Role, ToolCall, ToolResult};
    use serde_json::json;
    use std::collections::BTreeMap;

    let dir = temp_dir("fork");
    let store = SessionStore::open(&dir).unwrap();
    let space = store.create_space("Work").unwrap();

    let sess = store
        .create_session_in_space(
            space.id.clone(),
            Some("Main Chat".into()),
            "demo",
            "ti-demo-v1",
        )
        .unwrap();

    let u1 = Message::user_text("first question");
    let a1 = Message::assistant(vec![
        ContentBlock::Text {
            text: "calling tool".to_string(),
        },
        ContentBlock::ToolCall(ToolCall {
            id: "tc_1".to_string(),
            name: "read".to_string(),
            arguments: json!({ "path": "Cargo.toml" }),
            provider_meta: BTreeMap::new(),
        }),
    ]);
    let t1 = Message::tool_result(ToolResult::text("tc_1", "read", "file contents"));
    let a2 = Message::assistant(vec![ContentBlock::Text {
        text: "final answer 1".to_string(),
    }]);
    let u2 = Message::user_text("second question");
    let a3 = Message::assistant(vec![ContentBlock::Text {
        text: "final answer 2".to_string(),
    }]);

    for m in [&u1, &a1, &t1, &a2, &u2, &a3] {
        store.append_message(&sess.id, m).unwrap();
    }

    // 1. Fork from first user message -> only [u1]
    let fork_u1 = store.fork_session_from_message(&sess.id, &u1.id).unwrap();
    assert_ne!(fork_u1.id, sess.id);
    assert_eq!(fork_u1.space_id, space.id);
    assert_eq!(fork_u1.title, "Main Chat (Fork)");
    assert_eq!(fork_u1.message_count, 1);
    let msgs_u1 = store.load_messages(&fork_u1.id).unwrap();
    assert_eq!(msgs_u1.len(), 1);
    assert_eq!(msgs_u1[0].plain_text(), "first question");
    assert_ne!(msgs_u1[0].id, u1.id);

    // 2. Fork from assistant message with tool call -> includes its trailing Role::Tool result
    let fork_a1 = store.fork_session_from_message(&sess.id, &a1.id).unwrap();
    assert_eq!(fork_a1.message_count, 3);
    let msgs_a1 = store.load_messages(&fork_a1.id).unwrap();
    assert_eq!(msgs_a1.len(), 3);
    assert_eq!(msgs_a1[0].role, Role::User);
    assert_eq!(msgs_a1[1].role, Role::Assistant);
    assert_eq!(msgs_a1[2].role, Role::Tool);

    // 3. Fork from normal assistant message a2 -> [u1, a1, t1, a2]
    let fork_a2 = store.fork_session_from_message(&sess.id, &a2.id).unwrap();
    assert_eq!(fork_a2.message_count, 4);
    let msgs_a2 = store.load_messages(&fork_a2.id).unwrap();
    assert_eq!(msgs_a2.len(), 4);
    assert_eq!(msgs_a2[3].plain_text(), "final answer 1");

    // 4. Forking an already-forked session doesn't stack "(Fork) (Fork)"
    let fork_again = store
        .fork_session_from_message(&fork_a2.id, &msgs_a2[0].id)
        .unwrap();
    assert_eq!(fork_again.title, "Main Chat (Fork)");

    // 5. Missing message ID returns an error
    assert!(store.fork_session_from_message(&sess.id, "nonexistent").is_err());

    // Original session remains untouched
    assert_eq!(store.load_messages(&sess.id).unwrap().len(), 6);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_fork_session_from_message_rejects_bot_sessions() {
    use horsie_core::{Message, ThinkingLevel};

    let dir = temp_dir("fork_reject_bots");
    let store = SessionStore::open(&dir).unwrap();
    let space = store.create_space("Work").unwrap();

    // 1. Regular coding session can still be forked
    let coding_sess = store
        .create_session_in_space(
            space.id.clone(),
            Some("Coding Chat".into()),
            "demo",
            "ti-demo-v1",
        )
        .unwrap();
    let coding_msg = Message::user_text("hello coding");
    store.append_message(&coding_sess.id, &coding_msg).unwrap();
    let forked = store
        .fork_session_from_message(&coding_sess.id, &coding_msg.id)
        .unwrap();
    assert_eq!(forked.title, "Coding Chat (Fork)");
    assert_eq!(forked.message_count, 1);

    // 2. Space Maintainer bot session cannot be forked
    let space_bot = store
        .create_bot(
            space.id.clone(),
            "Space Maintainer",
            "🤖",
            "",
            Some(horsie_core::AgentTarget::native("demo", "ti-demo-v1")),
            ThinkingLevel::Medium,
        )
        .unwrap();
    let bot_msg = Message::user_text("hello maintainer");
    store
        .append_message(&space_bot.session_id, &bot_msg)
        .unwrap();
    let err = store
        .fork_session_from_message(&space_bot.session_id, &bot_msg.id)
        .unwrap_err();
    assert!(
        err.to_string().contains("Bot sessions cannot be forked"),
        "unexpected error for space bot: {err}"
    );

    // 3. Built-in Horsie root bot session cannot be forked
    let ti_bot = store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .unwrap();
    let ti_msg = Message::user_text("hello ti");
    store
        .append_message(&ti_bot.session_id, &ti_msg)
        .unwrap();
    let err = store
        .fork_session_from_message(&ti_bot.session_id, &ti_msg.id)
        .unwrap_err();
    assert!(
        err.to_string().contains("Bot sessions cannot be forked"),
        "unexpected error for Horsie root bot: {err}"
    );

    // Verify no extra sessions were created in the space or globally
    let sessions_in_space = store.list_sessions_in_space(&space.id).unwrap();
    assert_eq!(sessions_in_space.len(), 2); // coding_sess + forked

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_bots_folder_compaction_and_issues_kanban() {
    use horsie_core::{IssueStatus, Message, ThinkingLevel};

    let dir = temp_dir("bots_and_issues");
    let store = SessionStore::open(&dir).unwrap();
    let space = store.create_space("Engineering").unwrap();

    // 1. Create a bot with an initial prompt -> stores agent.md in DB, creates memory/index.md & history.jsonl on disk
    let bot = store
        .create_bot(
            space.id.clone(),
            "Reviewer",
            "🔍",
            "Review PRs carefully and check for edge cases.",
            Some(horsie_core::AgentTarget::native("demo", "ti-demo-v1")),
            ThinkingLevel::High,
        )
        .unwrap();

    assert!(!bot.bot_dir.join("agent.md").exists());
    assert!(!store.bot_memory_index_path(&bot.id).exists());
    assert!(!store.read_bot_memory_index(&bot.id).trim().is_empty());
    assert!(!bot.bot_dir.join("memory.md").exists());
    assert!(bot.bot_dir.join("history.jsonl").is_file());
    assert!(store.read_bot_agent_md(&bot).contains("Review PRs carefully"));

    // Bot backing session must NOT show up in regular space sessions list
    assert!(store.list_sessions_in_space(&space.id).unwrap().is_empty());
    assert_eq!(store.list_bots_in_space(&space.id).unwrap().len(), 1);
    assert_eq!(
        store.get_bot_by_session_id(&bot.session_id).unwrap().unwrap().id,
        bot.id
    );

    // 2. Append messages to bot session and compact history
    for i in 0..10 {
        store
            .append_message(&bot.session_id, &Message::user_text(format!("message {i}")))
            .unwrap();
    }
    assert_eq!(bot.auto_compact_threshold, 1000);
    let before_compact_memory = store.read_bot_memory_index(&bot.id);
    let compacted = store.compact_session_history(&bot.session_id, 3, None).unwrap();
    assert_eq!(compacted, 7);
    // Full UI transcript preserves all 10 original messages (append-only JSONL).
    let full_after = store.load_messages(&bot.session_id).unwrap();
    assert_eq!(full_after.len(), 10);
    // LLM active context contains 1 summary message + 3 recent messages.
    let active_after = store.load_active_context(&bot.session_id).unwrap();
    assert_eq!(active_after.len(), 4);
    assert!(active_after[0].plain_text().contains("<compacted_history"));
    assert_eq!(
        active_after[0].origin.as_deref(),
        Some(horsie_core::MESSAGE_ORIGIN_COMPACTION)
    );
    // Re-compacting immediately with the same keep_recent is a no-op (does not re-wrap summary)
    assert_eq!(
        store.compact_session_history(&bot.session_id, 3, None).unwrap(),
        0
    );
    // Compaction must NOT auto-append ## Compaction dumps into bot memory or create legacy memory.md
    assert_eq!(store.read_bot_memory_index(&bot.id), before_compact_memory);
    assert!(!store.read_bot_memory_index(&bot.id).contains("## Compaction"));
    assert!(!bot.bot_dir.join("memory.md").exists());

    // 3. Create, move, assign bot to, and delete Issues
    let mut issue = store
        .create_issue(
            space.id.clone(),
            "Add bot support",
            "Bots need agent.md and memory.md",
            IssueStatus::Todo,
            Some(bot.id.clone()),
        )
        .unwrap();
    assert_eq!(store.list_issues_in_space(&space.id).unwrap().len(), 1);
    store.move_issue(&issue.id, IssueStatus::InProgress).unwrap();
    issue.status = IssueStatus::InProgress;
    let listed = store.list_issues_in_space(&space.id).unwrap();
    assert_eq!(listed[0].status, IssueStatus::InProgress);
    assert_eq!(listed[0].assigned_bot_id.as_deref(), Some(bot.id.as_str()));

    // Attempting to create a second bot in the same space fails (one and only one bot per space)
    assert!(
        store
            .create_bot(
                space.id.clone(),
                "Second Bot",
                "🤖",
                "Should fail",
                Some(horsie_core::AgentTarget::native("demo", "ti-demo-v1")),
                ThinkingLevel::Medium,
            )
            .is_err()
    );

    // Space maintainer bot cannot be deleted directly; deleting the space removes it cleanly
    assert!(store.delete_bot(&bot.id).is_err());

    store.delete_issue(&issue.id).unwrap();
    assert!(store.list_issues_in_space(&space.id).unwrap().is_empty());

    store.delete_space(&space.id).unwrap();
    assert!(!bot.bot_dir.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_subagent_delegation_and_max_count_per_session() {
    use async_trait::async_trait;
    use horsie_core::{
        ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider, ModelStreamEvent,
        SUBAGENT_TOOL_NAME,
    };
    use std::sync::Mutex;

    /// Scripted provider that spawns subagents on demand and records tool lists seen by requests.
    struct SubagentMockProvider {
        seen_tool_names: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait]
    impl ModelProvider for SubagentMockProvider {
        fn id(&self) -> &str {
            "mock-subagent"
        }

        fn name(&self) -> &str {
            "Mock Subagent Provider"
        }

        fn models(&self) -> Vec<ModelInfo> {
            vec![ModelInfo {
                id: "mock-v1".to_string(),
                name: "Mock v1".to_string(),
                provider_id: "mock-subagent".to_string(),
                context_window: Some(32_000),
                capabilities: ModelCapabilities {
                    streaming: true,
                    tool_use: true,
                    vision: false,
                    thinking: false,
                },
            }]
        }

        async fn stream(
            &self,
            request: ModelRequest,
            _cancel: CancellationToken,
        ) -> horsie_core::Result<ModelEventStream> {
            let tool_names: Vec<String> = request.tools.iter().map(|t| t.name.clone()).collect();
            self.seen_tool_names.lock().unwrap().push(tool_names);

            let is_subagent = request
                .system_prompt
                .as_deref()
                .map(|p| p.contains("focused Horsie subagent"))
                .unwrap_or(false);

            let last_msg = request.messages.last().unwrap();
            let events: Vec<horsie_core::Result<ModelStreamEvent>> = if is_subagent {
                // Subagent: on first user prompt, call `read` on notes.txt; after tool result, summarize.
                let has_tool_result = request
                    .messages
                    .iter()
                    .any(|m| m.content.iter().any(|b| matches!(b, ContentBlock::ToolResult(_))));
                if !has_tool_result {
                    vec![
                        Ok(ModelStreamEvent::ToolCallStart {
                            id: format!("sub-read-{}", new_id()),
                            name: "read".to_string(),
                        }),
                        Ok(ModelStreamEvent::ToolCallArgsDelta {
                            id: "ignored".to_string(),
                            delta: r#"{"path":"notes.txt"}"#.to_string(),
                        }),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::ToolUse,
                        }),
                    ]
                } else {
                    let read_output = last_msg
                        .content
                        .iter()
                        .find_map(|b| match b {
                            ContentBlock::ToolResult(r) => Some(r.text_summary()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    vec![
                        Ok(ModelStreamEvent::TextDelta(format!(
                            "Subagent read: {}",
                            read_output.trim()
                        ))),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                        }),
                    ]
                }
            } else {
                // Parent agent: if last message is User with "spawn N", emit N subagent calls.
                // If last message is ToolResult, return final summary with all tool results from this turn.
                let last_text = last_msg.plain_text();
                if let Some(rest) = last_text.strip_prefix("spawn ") {
                    let n: usize = rest.trim().parse().unwrap_or(1);
                    let mut evs = Vec::new();
                    for i in 0..n {
                        let cid = format!("parent-sub-{i}-{}", new_id());
                        evs.push(Ok(ModelStreamEvent::ToolCallStart {
                            id: cid.clone(),
                            name: SUBAGENT_TOOL_NAME.to_string(),
                        }));
                        evs.push(Ok(ModelStreamEvent::ToolCallArgsDelta {
                            id: cid,
                            delta: format!(r#"{{"task":"Inspect notes #{i}","wait":true}}"#),
                        }));
                    }
                    evs.push(Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                    }));
                    evs
                } else {
                    let results: Vec<String> = request
                        .messages
                        .iter()
                        .rev()
                        .take_while(|m| {
                            m.content
                                .iter()
                                .any(|b| matches!(b, ContentBlock::ToolResult(_)))
                        })
                        .filter_map(|m| {
                            m.content.iter().find_map(|b| match b {
                                ContentBlock::ToolResult(r) => Some(format!(
                                    "{}: {}",
                                    if r.is_error { "ERR" } else { "OK" },
                                    r.text_summary()
                                )),
                                _ => None,
                            })
                        })
                        .collect();
                    vec![
                        Ok(ModelStreamEvent::TextDelta(results.join(" || "))),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                        }),
                    ]
                }
            };

            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    let dir = temp_dir("subagent");
    std::fs::write(dir.join("notes.txt"), "hello from subagent file").unwrap();

    let store = SessionStore::open(&dir).unwrap();
    let seen_tools = Arc::new(Mutex::new(Vec::new()));

    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    providers.register(Arc::new(SubagentMockProvider {
        seen_tool_names: seen_tools.clone(),
    }));

    let host = ExtensionHost::new(tools, providers);
    host.register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
        .unwrap();
    host.register_extension(Arc::new(CoreToolsExtension))
        .unwrap();

    let agent = Agent::new(host.clone());
    let session = new_session(&store, None, "mock-subagent", "mock-v1")
        .unwrap();

    // Capture SubagentStarted / SubagentFinished events
    let mut rx = agent.subscribe();
    let subagent_events = Arc::new(Mutex::new(Vec::new()));
    let subagent_events_clone = subagent_events.clone();
    let event_task = tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            match ev {
                AgentEvent::SubagentStarted { used, limit, .. } => {
                    subagent_events_clone
                        .lock()
                        .unwrap()
                        .push(("start", used, limit));
                }
                AgentEvent::SubagentFinished { used, limit, .. } => {
                    subagent_events_clone
                        .lock()
                        .unwrap()
                        .push(("finish", used, limit));
                }
                _ => {}
            }
        }
    });

    let config = AgentRunConfig {
        session_id: session.id.clone(),
        provider_id: "mock-subagent".to_string(),
        model_id: "mock-v1".to_string(),
        working_dir: dir.clone(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        max_subagents: 2,
        permission_mode: PermissionMode::Auto,
        unattended: false,
        classifier: ClassifierConfig::default(),
        allowed_tools: None,
    };

    // Turn 1: spawn 2 subagents (hits limit of 2)
    let mut history = Vec::new();
    let stop = agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: "spawn 2".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(stop, StopReason::EndTurn);
    let final_turn1 = history.last().unwrap().plain_text();
    assert!(final_turn1.contains("hello from subagent file"));
    assert!(final_turn1.contains("session subagents: 1/2"));
    assert!(final_turn1.contains("session subagents: 2/2"));
    assert_eq!(agent.subagents.count(&session.id), 2);

    // Parent JSONL should NOT contain the subagent's internal `read` tool calls.
    let persisted = store.load_messages(&session.id).unwrap();
    let has_read_in_parent = persisted.iter().any(|m| {
        m.content.iter().any(|b| match b {
            ContentBlock::ToolCall(tc) => tc.name == "read",
            ContentBlock::ToolResult(tr) => tr.tool_name == "read",
            _ => false,
        })
    });
    assert!(!has_read_in_parent);

    // Subagent sessions ARE persisted as full sessions, hidden from sidebar lists, and inspectable
    let sidebar_sessions = store.list_sessions().unwrap();
    assert_eq!(sidebar_sessions.len(), 1);
    assert_eq!(sidebar_sessions[0].id, session.id);

    let sub_sessions = store.list_subagent_sessions(&session.id).unwrap();
    assert_eq!(sub_sessions.len(), 2);
    for sub in &sub_sessions {
        assert_eq!(sub.parent_session_id.as_deref(), Some(session.id.as_str()));
        let tc_id = sub.parent_tool_call_id.as_deref().unwrap();
        let looked_up = store
            .get_subagent_session_by_tool_call(tc_id)
            .unwrap()
            .unwrap();
        assert_eq!(looked_up.id, sub.id);
        assert!(sub.jsonl_path.exists());

        // Subagent's own JSONL contains its full transcript including the `read` tool call
        let sub_msgs = store.load_messages(&sub.id).unwrap();
        assert!(sub_msgs.len() >= 4);
        assert!(sub_msgs.iter().any(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolCall(tc) if tc.name == "read"))
        }));
    }

    // Verify subagent requests did not expose `subagent` or `ask_user` tools
    {
        let recorded = seen_tools.lock().unwrap();
        // Request 0 is parent (has `subagent`), request 1 is subagent (no `subagent` or `ask_user`)
        assert!(recorded[0].iter().any(|n| n == SUBAGENT_TOOL_NAME));
        assert!(!recorded[1].iter().any(|n| n == SUBAGENT_TOOL_NAME));
        assert!(!recorded[1].iter().any(|n| n == "ask_user"));
    }

    // Turn 2: attempting a 3rd subagent in the same session should fail with Subagent limit reached
    let stop2 = agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: "spawn 1".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(stop2, StopReason::EndTurn);
    let final_turn2 = history.last().unwrap().plain_text();
    assert!(final_turn2.contains("ERR: Subagent limit reached"));
    assert!(final_turn2.contains("2 of 2"));

    // Simulate app restart with a fresh Agent: history sync should still enforce limit of 2!
    let fresh_agent = Agent::new(host.clone());
    let mut reloaded_history = store.load_messages(&session.id).unwrap();
    let stop3 = fresh_agent
        .run_turn(
            &config,
            &mut reloaded_history,
            vec![ContentBlock::Text {
                text: "spawn 1".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(stop3, StopReason::EndTurn);
    assert!(
        reloaded_history
            .last()
            .unwrap()
            .plain_text()
            .contains("ERR: Subagent limit reached")
    );

    // A different session gets its own independent subagent budget
    let session2 = new_session(&store, None, "mock-subagent", "mock-v1")
        .unwrap();
    let mut config2 = config.clone();
    config2.session_id = session2.id.clone();
    let mut history2 = Vec::new();
    let stop_s2 = fresh_agent
        .run_turn(
            &config2,
            &mut history2,
            vec![ContentBlock::Text {
                text: "spawn 1".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(stop_s2, StopReason::EndTurn);
    assert!(
        history2
            .last()
            .unwrap()
            .plain_text()
            .contains("session subagents: 1/2")
    );

    // When max_subagents == 0, the `subagent` tool is omitted from model requests
    let session3 = new_session(&store, None, "mock-subagent", "mock-v1")
        .unwrap();
    let mut config3 = config.clone();
    config3.session_id = session3.id.clone();
    config3.max_subagents = 0;
    let before_count = seen_tools.lock().unwrap().len();
    let mut history3 = Vec::new();
    let _ = fresh_agent
        .run_turn(
            &config3,
            &mut history3,
            vec![ContentBlock::Text {
                text: "hello".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    {
        let recorded = seen_tools.lock().unwrap();
        assert!(!recorded[before_count].iter().any(|n| n == SUBAGENT_TOOL_NAME));
    }

    event_task.abort();
    let evs = subagent_events.lock().unwrap();
    assert_eq!(
        *evs,
        vec![
            ("start", 1, 2),
            ("finish", 1, 2),
            ("start", 2, 2),
            ("finish", 2, 2),
        ]
    );

    // Deleting the parent session cascades to delete child subagent sessions + JSONL files
    let sub_paths: Vec<_> = sub_sessions.iter().map(|s| (s.id.clone(), s.jsonl_path.clone())).collect();
    store.delete_session(&session.id).unwrap();
    for (sub_id, path) in sub_paths {
        assert!(store.get_session(&sub_id).unwrap().is_none());
        assert!(!path.exists());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_root_space_is_a_full_space_maintained_by_ti_bot() {
    use horsie_core::{IssueStatus, ThinkingLevel};
    use horsie_extensions::{BUILTIN_TI_BOT_ID, BUILTIN_TI_SESSION_ID, ROOT_SPACE_ID, ROOT_SPACE_NAME};

    let dir = temp_dir("root-space");
    let store = SessionStore::open(&dir).expect("open store");

    // The root space is listed first, flagged, and named "Ti"; it is not a user space.
    let spaces = store.list_spaces().unwrap();
    assert_eq!(spaces.len(), 2);
    let root = &spaces[0];
    assert_eq!(root.id, ROOT_SPACE_ID);
    assert!(root.is_root());
    assert_eq!(root.name, ROOT_SPACE_NAME);
    let user_spaces = store.list_user_spaces().unwrap();
    assert_eq!(user_spaces.len(), 1);
    assert!(!user_spaces[0].is_root());

    // Like every space it has a workspace folder and SQLite-backed space memory (no disk memory writes).
    assert!(root.workspace_dir.is_dir());
    assert_eq!(root.workspace_dir, dir.join("workspaces").join(ROOT_SPACE_ID));
    assert!(!store.read_space_memory_index(ROOT_SPACE_ID).trim().is_empty());
    assert!(!store.space_memory_index_path(ROOT_SPACE_ID).exists());

    // It can be neither renamed nor deleted, and the last user space still cannot be deleted.
    assert!(store.rename_space(ROOT_SPACE_ID, "Hacked").is_err());

    // Its name is reserved, case-insensitively, so `#Horsie/N` stays unambiguous.
    assert!(store.create_space("Horsie").is_err());
    assert!(store.create_space(" horsie ").is_err());
    assert!(store.rename_space(&user_spaces[0].id, "HORSIE").is_err());
    let tiny = store.create_space("Tiny").unwrap();
    store.delete_space(&tiny.id).unwrap();
    assert!(store.delete_space(ROOT_SPACE_ID).is_err());
    assert!(store.delete_space(&user_spaces[0].id).is_err());

    // Its maintainer is the built-in Horsie root bot (idempotent), and it gets no other bot.
    assert!(store.get_space_bot(ROOT_SPACE_ID).unwrap().is_none());
    let bot1 = store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .unwrap();
    assert_eq!(bot1.id, BUILTIN_TI_BOT_ID);
    assert_eq!(bot1.session_id, BUILTIN_TI_SESSION_ID);
    assert_eq!(bot1.space_id, ROOT_SPACE_ID);
    assert!(!bot1.bot_dir.join("agent.md").exists());
    assert!(!store.read_bot_agent_md(&bot1).trim().is_empty());
    assert!(!store.bot_memory_index_path(&bot1.id).exists());
    assert!(!store.read_bot_memory_index(&bot1.id).trim().is_empty());
    assert!(!bot1.bot_dir.join("memory.md").exists());

    let bot2 = store
        .ensure_builtin_ti_bot(ThinkingLevel::High)
        .unwrap();
    assert_eq!(bot2.id, bot1.id);
    assert_eq!(bot2.target, None);
    assert_eq!(bot2.thinking_level, ThinkingLevel::Medium);

    assert_eq!(store.get_space_bot(ROOT_SPACE_ID).unwrap().unwrap().id, BUILTIN_TI_BOT_ID);
    assert_eq!(
        store.ensure_space_bot(ROOT_SPACE_ID, ThinkingLevel::Low).unwrap().id,
        BUILTIN_TI_BOT_ID
    );
    assert!(
        store
            .create_bot(ROOT_SPACE_ID, "Extra", "🤖", "", None, ThinkingLevel::Low)
            .is_err()
    );
    assert!(store.delete_bot(BUILTIN_TI_BOT_ID).is_err());
    assert!(
        store
            .list_bots_in_space(&user_spaces[0].id)
            .unwrap()
            .is_empty()
    );

    // Coding sessions run in the root space's workspace and count as in a space for policy.
    let session = store
        .create_session_in_space(ROOT_SPACE_ID, None, "demo", "ti-demo-v1")
        .unwrap();
    assert_eq!(session.space_id, ROOT_SPACE_ID);
    assert_eq!(store.list_sessions_in_space(ROOT_SPACE_ID).unwrap().len(), 1);
    assert!(store.space_policy_for_session(&session.id).in_space);
    assert!(store.space_policy_for_session(BUILTIN_TI_SESSION_ID).in_space);

    // Issues work, and `#Ti/N` references resolve to the root space.
    let issue = store
        .create_issue(ROOT_SPACE_ID, "Root work", "", IssueStatus::Todo, None)
        .unwrap();
    assert_eq!(issue.number, 1);
    let numbers = store.list_all_space_issue_numbers().unwrap();
    assert!(
        numbers
            .iter()
            .any(|(name, nums)| name == ROOT_SPACE_NAME && nums.contains(&1))
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)] // Unix-only: runs commands via /bin/sh and Unix process groups; Windows shell support is #HorsieDev/211 phase 2
#[tokio::test]
async fn test_background_bash_tools() {
    use horsie_core::{QuestionBroker, ToolCall, ToolContext};
    use serde_json::json;

    let dir = temp_dir("bg-bash-tools");
    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    let host = ExtensionHost::new(tools.clone(), providers);
    host.register_extension(Arc::new(CoreToolsExtension))
        .unwrap();

    let bash = tools.get("bash").unwrap();
    let bash_output = tools.get("bash_output").unwrap();
    let bash_stop = tools.get("bash_stop").unwrap();

    let (events_tx, _) = tokio::sync::broadcast::channel(16);
    let ctx = ToolContext {
        session_id: "bg-session-1".to_string(),
        working_dir: dir.clone(),
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events: events_tx,
        subagent_executor: None,
    };

    // Start a background job
    let start_res = bash
        .execute(
            &ToolCall {
                id: "tc-1".to_string(),
                name: "bash".to_string(),
                arguments: json!({
                    "command": "echo 'hello bg'; sleep 30",
                    "background": true
                }),
                provider_meta: Default::default(),
            },
            &ctx,
        )
        .await
        .unwrap();
    let start_text = start_res.text_summary();
    assert!(!start_res.is_error, "start failed: {start_text}");
    let job_id = start_text
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("Started background job ")
        .trim()
        .to_string();
    assert!(job_id.starts_with("bg_"));

    // List jobs (omit job_id)
    let list_res = bash_output
        .execute(
            &ToolCall {
                id: "tc-2".to_string(),
                name: "bash_output".to_string(),
                arguments: json!({}),
                provider_meta: Default::default(),
            },
            &ctx,
        )
        .await
        .unwrap();
    assert!(!list_res.is_error);
    assert!(list_res.text_summary().contains(&job_id));

    // Read output with wait_secs
    let out_res = bash_output
        .execute(
            &ToolCall {
                id: "tc-3".to_string(),
                name: "bash_output".to_string(),
                arguments: json!({ "job_id": job_id, "wait_secs": 5 }),
                provider_meta: Default::default(),
            },
            &ctx,
        )
        .await
        .unwrap();
    assert!(!out_res.is_error);
    let out_text = out_res.text_summary();
    assert!(out_text.contains("hello bg"));
    assert!(out_text.contains("status: running"));

    // Stop the background job
    let stop_res = bash_stop
        .execute(
            &ToolCall {
                id: "tc-4".to_string(),
                name: "bash_stop".to_string(),
                arguments: json!({ "job_id": job_id }),
                provider_meta: Default::default(),
            },
            &ctx,
        )
        .await
        .unwrap();
    assert!(!stop_res.is_error);
    assert!(stop_res.text_summary().contains("status: stopped"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_schedule_tool_and_persistence() {
    use chrono::{Duration, Utc};
    use horsie_core::{QuestionBroker, ToolCall, ToolContext};
    use horsie_extensions::ScheduleExtension;
    use serde_json::json;

    let dir = temp_dir("schedule-tool");
    let store = SessionStore::open(&dir).expect("open store");
    let session = new_session(&store, None, "demo", "demo-v1")
        .unwrap();

    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    let host = ExtensionHost::new(tools.clone(), providers);
    host.register_extension(Arc::new(ScheduleExtension::new(store.clone())))
        .unwrap();

    let sched = tools.get("schedule").unwrap();
    let (events_tx, _) = tokio::sync::broadcast::channel(16);
    let ctx = ToolContext {
        session_id: session.id.clone(),
        working_dir: dir.clone(),
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events: events_tx,
        subagent_executor: None,
    };

    let call_sched = |id: &str, args: serde_json::Value| {
        let sched = sched.clone();
        let ctx = ctx.clone();
        let id = id.to_string();
        async move {
            sched
                .execute(
                    &ToolCall {
                        id,
                        name: "schedule".to_string(),
                        arguments: args,
                        provider_meta: Default::default(),
                    },
                    &ctx,
                )
                .await
                .unwrap()
        }
    };

    // 1. Create one-shot timer (delay_secs)
    let r_once = call_sched(
        "s1",
        json!({
            "action": "create",
            "label": "check-build",
            "delay_secs": 10,
            "prompt": "Check if build succeeded"
        }),
    )
    .await;
    assert!(!r_once.is_error, "{}", r_once.text_summary());
    let once_id = r_once
        .text_summary()
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("Created schedule ")
        .trim()
        .to_string();

    // 2. Create repeating interval schedule with max_runs = 2
    let r_int = call_sched(
        "s2",
        json!({
            "action": "create",
            "label": "poll-status",
            "interval_secs": 15,
            "max_runs": 2,
            "prompt": "Poll deployment status"
        }),
    )
    .await;
    assert!(!r_int.is_error, "{}", r_int.text_summary());
    let int_id = r_int
        .text_summary()
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("Created schedule ")
        .trim()
        .to_string();

    // 3. Create cron schedule (UTC)
    let r_cron = call_sched(
        "s3",
        json!({
            "action": "create",
            "label": "daily-report",
            "cron": "0 9 * * 1-5",
            "timezone": "utc",
            "prompt": "Generate weekday morning summary"
        }),
    )
    .await;
    assert!(!r_cron.is_error, "{}", r_cron.text_summary());
    let cron_id = r_cron
        .text_summary()
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("Created schedule ")
        .trim()
        .to_string();

    // 4. List active schedules
    let r_list = call_sched("s4", json!({ "action": "list" })).await;
    assert!(!r_list.is_error);
    let list_txt = r_list.text_summary();
    assert!(list_txt.contains(&once_id));
    assert!(list_txt.contains(&int_id));
    assert!(list_txt.contains(&cron_id));

    // 5. Claim due schedules 12s in the future -> only one-shot fires and auto-disables
    let t1 = Utc::now() + Duration::seconds(12);
    let due1 = store.claim_due_schedules(t1).unwrap();
    assert_eq!(due1.len(), 1);
    assert_eq!(due1[0].id, once_id);
    assert!(!due1[0].enabled);
    assert_eq!(due1[0].run_count, 1);

    // 6. Claim due schedules at +20s -> interval fires (1/2) and stays enabled
    let t2 = Utc::now() + Duration::seconds(20);
    let due2 = store.claim_due_schedules(t2).unwrap();
    assert_eq!(due2.len(), 1);
    assert_eq!(due2[0].id, int_id);
    assert!(due2[0].enabled);
    assert_eq!(due2[0].run_count, 1);

    // 7. Claim due schedules at +40s -> interval fires (2/2) and auto-disables (max_runs reached)
    let t3 = Utc::now() + Duration::seconds(40);
    let due3 = store.claim_due_schedules(t3).unwrap();
    assert_eq!(due3.len(), 1);
    assert_eq!(due3[0].id, int_id);
    assert!(!due3[0].enabled);
    assert_eq!(due3[0].run_count, 2);

    // 8. Pause and resume cron schedule
    let r_pause = call_sched("s5", json!({ "action": "pause", "schedule_id": cron_id })).await;
    assert!(!r_pause.is_error);
    assert!(store.list_schedules(&session.id, false).unwrap().is_empty());

    let r_resume = call_sched("s6", json!({ "action": "resume", "schedule_id": cron_id })).await;
    assert!(!r_resume.is_error);
    assert_eq!(store.list_schedules(&session.id, false).unwrap().len(), 1);

    // 9. Deleting session cascades to delete its schedules
    store.delete_session(&session.id).unwrap();
    assert!(store.list_schedules(&session.id, true).unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_session_list_sorted_by_created_at_desc() {
    let dir = temp_dir("sort_created_at");
    let store = SessionStore::open(&dir).unwrap();

    let s1 = new_session(&store, Some("First".into()), "demo", "ti-demo-v1")
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let s2 = new_session(&store, Some("Second".into()), "demo", "ti-demo-v1")
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let s3 = new_session(&store, Some("Third".into()), "demo", "ti-demo-v1")
        .unwrap();

    // Update the oldest session so its updated_at is the newest; sorting must still follow created_at DESC.
    std::thread::sleep(std::time::Duration::from_millis(5));
    store
        .update_session_model(&s1.id, "demo", "ti-demo-v2")
        .unwrap();

    let all = store.list_sessions().unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].id, s3.id);
    assert_eq!(all[1].id, s2.id);
    assert_eq!(all[2].id, s1.id);

    let in_space = store.list_sessions_in_space(&s1.space_id).unwrap();
    assert_eq!(in_space.len(), 3);
    assert_eq!(in_space[0].id, s3.id);
    assert_eq!(in_space[1].id, s2.id);
    assert_eq!(in_space[2].id, s1.id);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_space_memory_hierarchy_prompt_injection_and_cleanup() {
    let dir = temp_dir("space_memory");
    let store = SessionStore::open(&dir).unwrap();

    // The first-run space should automatically get an index.md in SQLite (no disk writes)
    let first_space_id = store.list_user_spaces().unwrap()[0].id.clone();
    assert!(!store.read_space_memory_index(&first_space_id).trim().is_empty());
    assert!(!store.space_memory_index_path(&first_space_id).exists());

    // Creating a new space initializes index.md in SQLite without creating disk memory files
    let work = store.create_space("Work").unwrap();
    let work_profile_id = SessionStore::space_profile_id(&work.id);
    assert!(!store.read_space_memory_index(&work.id).trim().is_empty());
    assert!(!store.space_memory_index_path(&work.id).exists());

    // Write hierarchical memory files in Work space via SQLite store
    store
        .write_memory_file(
            &work_profile_id,
            "index.md",
            "# Space Memory Index — Work\n\n\
             - [preferences.md](preferences.md) — Engineering workflow preferences.\n\
             - [architecture/index.md](architecture/index.md) — Architecture sub-index.\n",
        )
        .unwrap();
    store
        .write_memory_file(
            &work_profile_id,
            "preferences.md",
            "Prefer small focused commits.\n",
        )
        .unwrap();
    store
        .write_memory_file(
            &work_profile_id,
            "architecture/index.md",
            "# Architecture Index\n\n- [storage.md](storage.md) — SQLite + JSONL layout.\n",
        )
        .unwrap();
    store
        .write_memory_file(
            &work_profile_id,
            "architecture/storage.md",
            "Sessions are indexed in SQLite and persisted in JSONL.\n",
        )
        .unwrap();

    // Verify recursive markdown file listing
    let listed = store.list_space_memory_files(&work.id).unwrap();
    assert_eq!(
        listed,
        vec![
            std::path::PathBuf::from("architecture/index.md"),
            std::path::PathBuf::from("architecture/storage.md"),
            std::path::PathBuf::from("index.md"),
            std::path::PathBuf::from("preferences.md"),
        ]
    );

    // Register SessionContextExtension and verify system prompt injection for Work vs Default sessions
    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    let host = ExtensionHost::new(tools, providers);
    host.register_extension(Arc::new(SessionContextExtension::new(store.clone())))
        .unwrap();

    let work_session = store
        .create_session_in_space(&work.id, None, "demo", "ti-demo-v1")
        .unwrap();
    let default_session = store
        .create_session_in_space(&first_space_id, None, "demo", "ti-demo-v1")
        .unwrap();

    let mut work_req = ModelRequest {
        model: "ti-demo-v1".to_string(),
        system_prompt: Some("Base prompt.".to_string()),
        messages: Vec::new(),
        tools: Vec::new(),
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        provider_options: Default::default(),
    };
    for hook in host.hooks() {
        hook.before_model_request(&work_session.id, &mut work_req)
            .await
            .unwrap();
    }
    let work_prompt = work_req.system_prompt.unwrap();
    assert!(work_prompt.contains("<space_memory"));
    assert!(work_prompt.contains("horsie_memory"));
    assert!(!work_prompt.contains(&store.space_memory_dir(&work.id).display().to_string()));
    assert!(work_prompt.contains("architecture/index.md"));
    assert!(work_prompt.contains("Engineering workflow preferences."));
    assert!(work_prompt.contains("How to use and maintain space memory:"));

    // Default space session should receive Default's memory, not Work's memory
    let mut default_req = ModelRequest {
        model: "ti-demo-v1".to_string(),
        system_prompt: Some("Base prompt.".to_string()),
        messages: Vec::new(),
        tools: Vec::new(),
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        provider_options: Default::default(),
    };
    for hook in host.hooks() {
        hook.before_model_request(&default_session.id, &mut default_req)
            .await
            .unwrap();
    }
    let default_prompt = default_req.system_prompt.unwrap();
    assert!(default_prompt.contains(&format!("space_id=\"{first_space_id}\"")));
    assert!(!default_prompt.contains("Engineering workflow preferences."));

    // Deleting the Work space cascades and removes its agent_memory_files rows
    store.delete_space(&work.id).unwrap();
    assert!(store.list_memory_files(&work_profile_id).unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_bot_memory_hierarchy_migration_and_space_decoupling() {
    let dir = temp_dir("bot_memory_hierarchy");
    let store = SessionStore::open(&dir).unwrap();
    let space = store.create_space("Alpha").unwrap();

    // 1. Space maintainer bot gets SQLite-backed hierarchical index.md (zero disk memory writes)
    let bot = store
        .ensure_space_bot(&space.id, horsie_core::ThinkingLevel::Medium)
        .unwrap();
    let bot_profile_id = SessionStore::bot_profile_id(&bot.id);
    assert!(!store.bot_memory_index_path(&bot.id).exists());
    assert!(!bot.bot_dir.join("memory.md").exists());
    assert!(!store.read_bot_memory_index(&bot.id).trim().is_empty());

    // 2. Write nested markdown files into bot memory in SQLite and verify listing
    let bot_index_content = "# Bot Notes\n\n- Keep track of release milestones.\n- Prefer concise summaries.\n";
    store
        .write_memory_file(&bot_profile_id, "index.md", bot_index_content)
        .unwrap();
    store
        .write_memory_file(
            &bot_profile_id,
            "plans/q1.md",
            "# Q1 Plan\nShip hierarchical bot memory.\n",
        )
        .unwrap();
    assert_eq!(store.read_bot_memory_index(&bot.id), bot_index_content);
    let listed = store.list_bot_memory_files(&bot.id).unwrap();
    assert_eq!(
        listed,
        vec![
            std::path::PathBuf::from("index.md"),
            std::path::PathBuf::from("plans/q1.md"),
        ]
    );

    // 3. Populate space memory so we can verify bot does NOT auto-load <space_memory>
    store
        .write_space_memory_index(
            &space.id,
            "# Space Memory Index — Alpha\n\n- [secrets-of-alpha.md](secrets-of-alpha.md) — Alpha space notes.\n",
        )
        .unwrap();

    // 4. Verify SessionContextHook for space bot vs regular coding session in same space
    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    let host = ExtensionHost::new(tools, providers);
    host.register_extension(Arc::new(SessionContextExtension::new(store.clone())))
        .unwrap();

    let mut bot_req = ModelRequest {
        model: "ti-demo-v1".to_string(),
        system_prompt: Some("Base prompt.".to_string()),
        messages: Vec::new(),
        tools: Vec::new(),
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        provider_options: Default::default(),
    };
    for hook in host.hooks() {
        hook.before_model_request(&bot.session_id, &mut bot_req)
            .await
            .unwrap();
    }
    let bot_prompt = bot_req.system_prompt.unwrap();
    assert!(bot_prompt.contains("<bot_identity"));
    assert!(bot_prompt.contains("<bot_memory"));
    assert!(bot_prompt.contains("horsie_memory"));
    assert!(!bot_prompt.contains(&store.bot_memory_dir(&bot.id).display().to_string()));
    assert!(!bot_prompt.contains(&store.space_memory_dir(&space.id).display().to_string()));
    assert!(bot_prompt.contains("<root_index path=\"index.md\">"));
    assert!(bot_prompt.contains("Keep track of release milestones."));
    assert!(bot_prompt.contains("How to use and maintain bot memory:"));
    // Space memory must NOT be auto-injected for bot sessions
    assert!(!bot_prompt.contains("<space_memory"));
    assert!(!bot_prompt.contains("secrets-of-alpha.md"));

    // Regular coding session in Alpha space still receives <space_memory>
    let coding_session = store
        .create_session_in_space(&space.id, None, "demo", "ti-demo-v1")
        .unwrap();
    let mut coding_req = ModelRequest {
        model: "ti-demo-v1".to_string(),
        system_prompt: Some("Base prompt.".to_string()),
        messages: Vec::new(),
        tools: Vec::new(),
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        provider_options: Default::default(),
    };
    for hook in host.hooks() {
        hook.before_model_request(&coding_session.id, &mut coding_req)
            .await
            .unwrap();
    }
    let coding_prompt = coding_req.system_prompt.unwrap();
    assert!(coding_prompt.contains("<space_memory"));
    assert!(coding_prompt.contains("secrets-of-alpha.md"));
    assert!(!coding_prompt.contains("<bot_memory"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bot_inbox_sqlite_persistence_settings_and_cascade_delete() {
    use chrono::Utc;
    use horsie_core::{InboxSeverity, ThinkingLevel};

    let dir = temp_dir("bot_inbox_persistence");
    let store = SessionStore::open(&dir).unwrap();
    let space = store.create_space("Inbox").unwrap();
    let bot = store
        .create_bot(
            &space.id,
            "Helper Bot",
            "🤖",
            "You are a helper bot.",
            Some(horsie_core::AgentTarget::native("demo", "ti-demo-v1")),
            ThinkingLevel::Medium,
        )
        .unwrap();

    // Default settings when no row exists yet
    let defaults = store.get_bot_inbox_settings(&bot.id).unwrap();
    assert_eq!(defaults.bot_id, bot.id);
    assert_eq!(defaults.immediate_min_severity, InboxSeverity::Urgent);
    assert_eq!(defaults.digest_interval_secs, 60);
    assert_eq!(
        defaults.muted_event_types,
        vec!["session_created", "issue_reordered"]
    );
    assert!(defaults.last_digest_at.is_none());

    // Partial update persists and preserves unchanged fields
    let now = Utc::now();
    let updated = store
        .update_bot_inbox_settings(
            &bot.id,
            Some(InboxSeverity::Warning),
            Some(30),
            None,
            Some(now),
        )
        .unwrap();
    assert_eq!(updated.immediate_min_severity, InboxSeverity::Warning);
    assert_eq!(updated.digest_interval_secs, 30);
    assert_eq!(
        updated.muted_event_types,
        vec!["session_created", "issue_reordered"]
    );
    assert!(updated.last_digest_at.is_some());

    // Enqueue messages & verify listing / unnotified / mark_notified / ack
    let m1 = store
        .enqueue_bot_inbox_message(
            &bot.id,
            "session_event",
            "session_finished",
            InboxSeverity::Info,
            "First",
            "Body 1",
            r#"{"session_id":"s1"}"#,
        )
        .unwrap()
        .expect("unpaused bot should accept inbox message");
    let m2 = store
        .enqueue_bot_inbox_message(
            &bot.id,
            "session_event",
            "session_failed",
            InboxSeverity::Urgent,
            "Second",
            "Body 2",
            r#"{"session_id":"s2"}"#,
        )
        .unwrap()
        .expect("unpaused bot should accept inbox message");

    let unread = store.list_bot_inbox_messages(&bot.id, true, 10).unwrap();
    assert_eq!(unread.len(), 2);

    let unnotified = store.list_unnotified_bot_inbox_messages(&bot.id).unwrap();
    assert_eq!(unnotified.len(), 2);
    assert_eq!(unnotified[0].id, m1.id);
    assert_eq!(unnotified[1].id, m2.id);

    let bots_with_inbox = store.list_bots_with_unnotified_inbox().unwrap();
    assert!(bots_with_inbox.iter().any(|b| b.id == bot.id));

    let marked = store
        .mark_bot_inbox_notified(&bot.id, std::slice::from_ref(&m1.id), Utc::now())
        .unwrap();
    assert_eq!(marked, 1);
    let unnotified = store.list_unnotified_bot_inbox_messages(&bot.id).unwrap();
    assert_eq!(unnotified.len(), 1);
    assert_eq!(unnotified[0].id, m2.id);

    assert!(store.ack_bot_inbox_message(&bot.id, &m1.id).unwrap());
    assert_eq!(store.list_bot_inbox_messages(&bot.id, true, 10).unwrap().len(), 1);
    assert_eq!(store.list_bot_inbox_messages(&bot.id, false, 10).unwrap().len(), 2);

    let acked_rest = store.ack_all_bot_inbox_messages(&bot.id).unwrap();
    assert_eq!(acked_rest, 1);
    assert!(store.list_bot_inbox_messages(&bot.id, true, 10).unwrap().is_empty());

    // Re-enqueue one message and delete the bot: ON DELETE CASCADE must remove messages & settings
    store
        .enqueue_bot_inbox_message(
            &bot.id,
            "system",
            "message",
            InboxSeverity::Low,
            "Before delete",
            "",
            "{}",
        )
        .unwrap();
    // A maintainer bot goes away with its space.
    store.delete_space(&space.id).unwrap();
    assert!(store.list_bot_inbox_messages(&bot.id, false, 10).unwrap().is_empty());
    // Settings row cascaded, so get_bot_inbox_settings falls back to defaults
    let after_delete = store.get_bot_inbox_settings(&bot.id).unwrap();
    assert_eq!(after_delete.immediate_min_severity, InboxSeverity::Urgent);
    assert_eq!(after_delete.digest_interval_secs, 60);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bot_pause_persists_across_store_reload_and_reconciliation() {
    use chrono::Utc;
    use horsie_core::ThinkingLevel;

    let dir = temp_dir("bot_pause_persists_reload");
    let space_id;
    let bot_id;
    {
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("PersistPause").unwrap();
        space_id = space.id.clone();
        let bot = store
            .ensure_space_bot(&space_id, ThinkingLevel::Medium)
            .unwrap();
        bot_id = bot.id.clone();
        assert!(!bot.paused);

        let paused_bot = store
            .set_bot_paused(&bot_id, true, Utc::now())
            .unwrap()
            .expect("bot should exist");
        assert!(paused_bot.paused);
    }

    // Reopen SessionStore from disk and run startup reconciliation (`ensure_space_bot`)
    let reopened = SessionStore::open(&dir).unwrap();
    let loaded = reopened.get_bot(&bot_id).unwrap().expect("bot should persist");
    assert!(loaded.paused, "paused state must survive SessionStore reload");

    let reconciled = reopened
        .ensure_space_bot(&space_id, ThinkingLevel::Medium)
        .unwrap();
    assert!(
        reconciled.paused,
        "ensure_space_bot must never reset paused state on startup"
    );

    // Resume and verify persistence across another reload
    let resumed = reopened
        .set_bot_paused(&bot_id, false, Utc::now())
        .unwrap()
        .expect("bot should exist");
    assert!(!resumed.paused);
    drop(reopened);

    let reopened2 = SessionStore::open(&dir).unwrap();
    assert!(
        !reopened2.get_bot(&bot_id).unwrap().unwrap().paused,
        "resumed state must persist across reload"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bot_pause_drops_inbox_notifications_and_pauses_resumes_schedules_cleanly() {
    use chrono::{Duration, Utc};
    use horsie_core::{InboxSeverity, ThinkingLevel};
    use horsie_extensions::{ScheduleKind, ScheduledTask};

    let dir = temp_dir("bot_pause_schedules_and_inbox");
    let t0 = chrono::DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap();
    let bot_id;
    let bot_session_id;
    let interval_id = "sched_interval_1".to_string();
    let cron_id = "sched_cron_1".to_string();
    let once_id = "sched_once_1".to_string();
    let manual_paused_id = "sched_manual_1".to_string();
    let other_session_sched_id = "sched_other_1".to_string();

    {
        let store = SessionStore::open(&dir).unwrap();
        let space = store.create_space("SchedSpace").unwrap();
        let bot = store
            .ensure_space_bot(&space.id, ThinkingLevel::Medium)
            .unwrap();
        bot_id = bot.id.clone();
        bot_session_id = bot.session_id.clone();

        // Create an unrelated normal session with a schedule to ensure bot pause only affects the bot's session
        let other_sess = store
            .create_session_in_space(
                &space.id,
                Some("Normal".to_string()),
                "openai",
                "gpt-4o",
            )
            .unwrap();

        // 1. Active interval schedule (with max_runs = 3)
        store
            .create_schedule(&ScheduledTask {
                id: interval_id.clone(),
                session_id: bot_session_id.clone(),
                label: Some("Interval".to_string()),
                prompt: "tick interval".to_string(),
                kind: ScheduleKind::Interval { interval_secs: 30 },
                next_run_at: Some(t0 + Duration::seconds(10)),
                last_run_at: None,
                run_count: 0,
                max_runs: Some(3),
                enabled: true,
                paused_by_bot: false,
                severity: InboxSeverity::Urgent,
                created_at: t0,
            })
            .unwrap();

        // 2. Active cron schedule
        store
            .create_schedule(&ScheduledTask {
                id: cron_id.clone(),
                session_id: bot_session_id.clone(),
                label: Some("Cron".to_string()),
                prompt: "tick cron".to_string(),
                kind: ScheduleKind::Cron {
                    expr: "*/5 * * * *".to_string(),
                    timezone: "utc".to_string(),
                },
                next_run_at: Some(t0 + Duration::seconds(20)),
                last_run_at: None,
                run_count: 0,
                max_runs: None,
                enabled: true,
                paused_by_bot: false,
                severity: InboxSeverity::Urgent,
                created_at: t0,
            })
            .unwrap();

        // 3. Active one-shot schedule
        store
            .create_schedule(&ScheduledTask {
                id: once_id.clone(),
                session_id: bot_session_id.clone(),
                label: Some("Once".to_string()),
                prompt: "tick once".to_string(),
                kind: ScheduleKind::Once,
                next_run_at: Some(t0 + Duration::seconds(15)),
                last_run_at: None,
                run_count: 0,
                max_runs: Some(1),
                enabled: true,
                paused_by_bot: false,
                severity: InboxSeverity::Urgent,
                created_at: t0,
            })
            .unwrap();

        // 4. Manually-paused schedule BEFORE bot pause (must remain disabled on resume!)
        store
            .create_schedule(&ScheduledTask {
                id: manual_paused_id.clone(),
                session_id: bot_session_id.clone(),
                label: Some("ManualPaused".to_string()),
                prompt: "should stay paused".to_string(),
                kind: ScheduleKind::Interval { interval_secs: 60 },
                next_run_at: Some(t0 + Duration::seconds(5)),
                last_run_at: None,
                run_count: 0,
                max_runs: None,
                enabled: false,
                paused_by_bot: false,
                severity: InboxSeverity::Urgent,
                created_at: t0,
            })
            .unwrap();

        // 5. Schedule belonging to a non-bot session
        store
            .create_schedule(&ScheduledTask {
                id: other_session_sched_id.clone(),
                session_id: other_sess.id.clone(),
                label: Some("Other".to_string()),
                prompt: "other tick".to_string(),
                kind: ScheduleKind::Interval { interval_secs: 60 },
                next_run_at: Some(t0 + Duration::seconds(10)),
                last_run_at: None,
                run_count: 0,
                max_runs: None,
                enabled: true,
                paused_by_bot: false,
                severity: InboxSeverity::Urgent,
                created_at: t0,
            })
            .unwrap();

        // Pause the bot at t0 + 1s
        store
            .set_bot_paused(&bot_id, true, t0 + Duration::seconds(1))
            .unwrap()
            .unwrap();

        // Active schedules on bot session are now disabled with paused_by_bot = true
        for sid in [&interval_id, &cron_id, &once_id] {
            let s = store.get_schedule(&bot_session_id, sid).unwrap().unwrap();
            assert!(!s.enabled, "schedule {sid} must be disabled while bot is paused");
            assert!(s.paused_by_bot, "schedule {sid} must be marked paused_by_bot");
            assert_eq!(s.run_count, 0);
        }
        // Manually-paused schedule must NOT be marked paused_by_bot
        let manual = store
            .get_schedule(&bot_session_id, &manual_paused_id)
            .unwrap()
            .unwrap();
        assert!(!manual.enabled);
        assert!(!manual.paused_by_bot);

        // Incoming inbox messages while paused are dropped (not stored)
        let dropped = store
            .enqueue_bot_inbox_message(
                &bot_id,
                "session_event",
                "session_failed",
                InboxSeverity::Urgent,
                "Dropped while paused",
                "Should not be stored",
                "{}",
            )
            .unwrap();
        assert!(dropped.is_none(), "notifications must be dropped while bot is paused");
        assert!(store.list_bot_inbox_messages(&bot_id, false, 10).unwrap().is_empty());
    }

    // Reopen SessionStore (simulating app restart while bot is paused)
    let store = SessionStore::open(&dir).unwrap();

    // Advance time well past all scheduled times (t0 + 10 minutes)
    let t_while_paused = t0 + Duration::minutes(10);
    let due = store.claim_due_schedules(t_while_paused).unwrap();
    // Only the non-bot session's schedule should fire; none of the paused bot's schedules fire
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, other_session_sched_id);

    // None of the bot's schedules incremented run_count or consumed max_runs
    for sid in [&interval_id, &cron_id, &once_id] {
        let s = store.get_schedule(&bot_session_id, sid).unwrap().unwrap();
        assert_eq!(s.run_count, 0);
        assert!(!s.enabled);
        assert!(s.paused_by_bot);
    }

    // Resume the bot at t_resume = t0 + 15 minutes
    let t_resume = t0 + Duration::minutes(15);
    let resumed_bot = store.set_bot_paused(&bot_id, false, t_resume).unwrap().unwrap();
    assert!(!resumed_bot.paused);

    // Inbox is still empty after resume (no flood of stale notifications)
    assert!(store.list_bot_inbox_messages(&bot_id, false, 10).unwrap().is_empty());

    // Interval schedule: re-enabled, paused_by_bot cleared, next_run_at recomputed cleanly from t_resume
    let interval = store
        .get_schedule(&bot_session_id, &interval_id)
        .unwrap()
        .unwrap();
    assert!(interval.enabled);
    assert!(!interval.paused_by_bot);
    assert_eq!(interval.run_count, 0);
    assert_eq!(interval.next_run_at, Some(t_resume + Duration::seconds(30)));

    // Cron schedule: re-enabled, paused_by_bot cleared, next_run_at strictly after t_resume
    let cron = store.get_schedule(&bot_session_id, &cron_id).unwrap().unwrap();
    assert!(cron.enabled);
    assert!(!cron.paused_by_bot);
    assert!(cron.next_run_at.unwrap() > t_resume);

    // One-shot schedule: re-enabled (was not consumed while paused), paused_by_bot cleared
    let once = store.get_schedule(&bot_session_id, &once_id).unwrap().unwrap();
    assert!(once.enabled);
    assert!(!once.paused_by_bot);
    assert_eq!(once.run_count, 0);
    assert_eq!(once.next_run_at, Some(t_resume));

    // Manually-paused schedule MUST still be disabled!
    let manual = store
        .get_schedule(&bot_session_id, &manual_paused_id)
        .unwrap()
        .unwrap();
    assert!(!manual.enabled);
    assert!(!manual.paused_by_bot);

    // Immediately after resume (at t_resume), only the one-shot fires for the bot; interval & cron do NOT burst-fire
    let due_at_resume: Vec<_> = store
        .claim_due_schedules(t_resume)
        .unwrap()
        .into_iter()
        .filter(|t| t.session_id == bot_session_id)
        .collect();
    assert_eq!(due_at_resume.len(), 1);
    assert_eq!(due_at_resume[0].id, once_id);
    assert_eq!(due_at_resume[0].run_count, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_schedule_severity_migration_persistence_and_tool_io() {
    use chrono::{Duration, SecondsFormat, Utc};
    use horsie_core::{InboxSeverity, QuestionBroker, ToolCall, ToolContext};
    use horsie_extensions::{ScheduleExtension, ScheduleKind, ScheduledTask};
    use serde_json::json;

    let dir = temp_dir("schedule-severity");
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ti.db");

    // 1. Seed a legacy SQLite database whose `schedules` table does NOT have the `severity` column
    let legacy_id = "sched_legacy01".to_string();
    let legacy_sess_id = "sess_legacy01".to_string();
    let now = Utc::now();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schedules (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                label TEXT,
                prompt TEXT NOT NULL,
                kind TEXT NOT NULL,
                interval_secs INTEGER,
                cron_expr TEXT,
                timezone TEXT NOT NULL DEFAULT 'local',
                next_run_at TEXT,
                last_run_at TEXT,
                run_count INTEGER NOT NULL DEFAULT 0,
                max_runs INTEGER,
                enabled INTEGER NOT NULL DEFAULT 1,
                paused_by_bot INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                space_id TEXT NOT NULL,
                title TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                model_id TEXT NOT NULL,
                jsonl_path TEXT NOT NULL,
                message_count INTEGER NOT NULL DEFAULT 0
            );",
        )
        .unwrap();
        // The schedule's session exists: `open` drops schedules whose session is gone.
        conn.execute(
            "INSERT INTO sessions (id, space_id, title, created_at, updated_at, provider_id, model_id, jsonl_path)
             VALUES (?1, 'legacy-space', 'Legacy', ?2, ?2, 'openai', 'gpt-4o', '')",
            rusqlite::params![legacy_sess_id, now.to_rfc3339()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO schedules (
                id, session_id, label, prompt, kind, interval_secs, cron_expr, timezone,
                next_run_at, last_run_at, run_count, max_runs, enabled, paused_by_bot, created_at
             ) VALUES (?1, ?2, ?3, ?4, 'once', NULL, NULL, 'local', ?5, NULL, 0, 1, 1, 0, ?6)",
            rusqlite::params![
                legacy_id,
                legacy_sess_id,
                "Legacy Check",
                "Check legacy health",
                (now + Duration::seconds(60)).to_rfc3339_opts(SecondsFormat::Millis, true),
                now.to_rfc3339_opts(SecondsFormat::Millis, true),
            ],
        )
        .unwrap();
    }

    // 2. Open SessionStore -> idempotent migration adds `severity` defaulting legacy rows to 'urgent'
    let store = SessionStore::open(&dir).unwrap();
    let migrated = store
        .get_schedule(&legacy_sess_id, &legacy_id)
        .unwrap()
        .expect("legacy schedule should survive migration");
    assert_eq!(migrated.severity, InboxSeverity::Urgent);

    // Re-opening is idempotent
    drop(store);
    let store = SessionStore::open(&dir).unwrap();
    let migrated_again = store
        .get_schedule(&legacy_sess_id, &legacy_id)
        .unwrap()
        .expect("legacy schedule still present on second open");
    assert_eq!(migrated_again.severity, InboxSeverity::Urgent);

    // 3. Test `schedule` tool `create` (default & explicit severities + invalid severity) and `list`
    let session = new_session(&store, Some("Severity Tool Test".into()), "openai", "gpt-4o")
        .unwrap();

    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    let host = ExtensionHost::new(tools.clone(), providers);
    host.register_extension(Arc::new(ScheduleExtension::new(store.clone())))
        .unwrap();
    let sched = tools.get("schedule").unwrap();
    let (events_tx, _) = tokio::sync::broadcast::channel(16);
    let tool_ctx = ToolContext {
        session_id: session.id.clone(),
        working_dir: dir.clone(),
        cancel: CancellationToken::new(),
        question_broker: QuestionBroker::new(),
        events: events_tx,
        subagent_executor: None,
    };

    let call_sched = |id: &str, args: serde_json::Value| {
        let sched = sched.clone();
        let tool_ctx = tool_ctx.clone();
        let id = id.to_string();
        async move {
            sched
                .execute(
                    &ToolCall {
                        id,
                        name: "schedule".to_string(),
                        arguments: args,
                        provider_meta: Default::default(),
                    },
                    &tool_ctx,
                )
                .await
                .unwrap()
        }
    };

    // Default severity -> urgent
    let r_default = call_sched(
        "sev1",
        json!({
            "action": "create",
            "label": "Default Urgent",
            "prompt": "urgent check",
            "delay_secs": 30
        }),
    )
    .await;
    assert!(!r_default.is_error, "{}", r_default.text_summary());
    assert!(r_default.text_summary().contains("severity: urgent"));
    let default_id = r_default
        .text_summary()
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("Created schedule ")
        .trim()
        .to_string();
    assert_eq!(
        store
            .get_schedule(&session.id, &default_id)
            .unwrap()
            .unwrap()
            .severity,
        InboxSeverity::Urgent
    );

    // Explicit severity: info
    let r_info = call_sched(
        "sev2",
        json!({
            "action": "create",
            "label": "Digest Check",
            "prompt": "info check",
            "interval_secs": 20,
            "severity": "info"
        }),
    )
    .await;
    assert!(!r_info.is_error, "{}", r_info.text_summary());
    assert!(r_info.text_summary().contains("severity: info"));
    let info_id = r_info
        .text_summary()
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("Created schedule ")
        .trim()
        .to_string();
    assert_eq!(
        store
            .get_schedule(&session.id, &info_id)
            .unwrap()
            .unwrap()
            .severity,
        InboxSeverity::Info
    );

    // Explicit severity: low & warning
    for (call_id, sev_str, expected) in [
        ("sev3", "low", InboxSeverity::Low),
        ("sev4", "warning", InboxSeverity::Warning),
    ] {
        let r = call_sched(
            call_id,
            json!({
                "action": "create",
                "label": format!("Sev {sev_str}"),
                "prompt": format!("{sev_str} check"),
                "delay_secs": 45,
                "severity": sev_str
            }),
        )
        .await;
        assert!(!r.is_error, "{}", r.text_summary());
        let sid = r
            .text_summary()
            .lines()
            .next()
            .unwrap()
            .trim_start_matches("Created schedule ")
            .trim()
            .to_string();
        assert_eq!(
            store.get_schedule(&session.id, &sid).unwrap().unwrap().severity,
            expected
        );
    }

    // Invalid severity returns tool error
    let r_bad = call_sched(
        "sev5",
        json!({
            "action": "create",
            "prompt": "bad sev",
            "delay_secs": 30,
            "severity": "critical"
        }),
    )
    .await;
    assert!(r_bad.is_error);
    assert!(r_bad.text_summary().contains("Invalid severity"));

    // `list` includes severity for each schedule
    let r_list = call_sched("sev6", json!({ "action": "list" })).await;
    assert!(!r_list.is_error);
    let list_txt = r_list.text_summary();
    assert!(list_txt.contains("severity: urgent"), "{list_txt}");
    assert!(list_txt.contains("severity: info"), "{list_txt}");
    assert!(list_txt.contains("severity: warning"), "{list_txt}");
    assert!(list_txt.contains("severity: low"), "{list_txt}");

    // `claim_due_schedules` preserves persisted severity
    let due_id = "sched_due_low".to_string();
    store
        .create_schedule(&ScheduledTask {
            id: due_id.clone(),
            session_id: session.id.clone(),
            label: Some("Due Low".to_string()),
            prompt: "low priority ping".to_string(),
            kind: ScheduleKind::Once,
            next_run_at: Some(now - Duration::seconds(5)),
            last_run_at: None,
            run_count: 0,
            max_runs: Some(1),
            enabled: true,
            paused_by_bot: false,
            severity: InboxSeverity::Low,
            created_at: now,
        })
        .unwrap();
    let due = store.claim_due_schedules(now).unwrap();
    let claimed = due
        .into_iter()
        .find(|t| t.id == due_id)
        .expect("low-severity due schedule should be claimed");
    assert_eq!(claimed.severity, InboxSeverity::Low);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_agent_skills_injection_precedence_and_strict_isolation() {
    use horsie_core::ThinkingLevel;

    let dir = temp_dir("agent_skills_isolation");

    let store = SessionStore::open(&dir).unwrap();
    let alpha = store.create_space("Alpha").unwrap();
    // Alpha's sessions run in its workspace, so repo skills are read from there.
    let repo_dir = alpha.workspace_dir.clone();
    let beta = store.create_space("Beta").unwrap();

    let bot_a = store
        .ensure_space_bot(&alpha.id, ThinkingLevel::Medium)
        .unwrap();
    let bot_b = store
        .ensure_space_bot(&beta.id, ThinkingLevel::Medium)
        .unwrap();
    let root_bot = store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .unwrap();
    let coding_session = store
        .create_session_in_space(
            &alpha.id,
            None,
            "demo",
            "ti-demo-v1",
        )
        .unwrap();

    let write_skill = |skill_dir: std::path::PathBuf, name: &str, desc: &str, body: &str| {
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {desc}\n---\n\n{body}\n"),
        )
        .unwrap();
    };

    let write_db_skill = |profile_id: &str, kind: &str, path: &str, name: &str, desc: &str, body: &str| {
        store
            .write_plugin_file(
                profile_id,
                kind,
                path,
                &format!("---\nname: {name}\ndescription: {desc}\n---\n\n{body}\n"),
            )
            .unwrap();
    };

    // 1. Alpha space plugins: direct `deploy` + Claude Code bundle `claude-pack/skills/space-bundle-skill`
    let alpha_profile = SessionStore::space_profile_id(&alpha.id);
    write_db_skill(
        &alpha_profile,
        horsie_extensions::PLUGIN_KIND_DIRECT,
        "skills/deploy/SKILL.md",
        "deploy",
        "Alpha space deploy workflow.",
        "ALPHA_SPACE_DEPLOY_BODY_SECRET",
    );
    write_db_skill(
        &alpha_profile,
        horsie_extensions::PLUGIN_KIND_INSTALLED,
        "claude-pack/skills/space-bundle-skill/SKILL.md",
        "space-bundle-skill",
        "Bundled space skill from Claude Code plugin.",
        "BUNDLE_BODY_SECRET",
    );

    // 2. Beta space plugins: must NOT leak to Alpha coding session or any bot
    let beta_profile = SessionStore::space_profile_id(&beta.id);
    write_db_skill(
        &beta_profile,
        horsie_extensions::PLUGIN_KIND_DIRECT,
        "skills/beta-only/SKILL.md",
        "beta-only",
        "Beta space secret skill.",
        "BETA_BODY_SECRET",
    );

    // 3. Workspace `.agents/skills/`: colliding `deploy` + repo-only `repo-lint`
    let repo_skills = repo_dir.join(".agents").join("skills");
    write_skill(
        repo_skills.join("deploy"),
        "deploy",
        "Repo deploy workflow (overridden by space).",
        "REPO_DEPLOY_BODY_SECRET",
    );
    write_skill(
        repo_skills.join("repo-lint"),
        "repo-lint",
        "Run project lint checks.",
        "REPO_LINT_BODY_SECRET",
    );

    // 4. Bot A plugins (direct + bundle)
    let bot_a_profile = SessionStore::bot_profile_id(&bot_a.id);
    write_db_skill(
        &bot_a_profile,
        horsie_extensions::PLUGIN_KIND_DIRECT,
        "skills/bot-a-triage/SKILL.md",
        "bot-a-triage",
        "Triage Alpha backlog issues.",
        "BOT_A_TRIAGE_BODY_SECRET",
    );
    write_db_skill(
        &bot_a_profile,
        horsie_extensions::PLUGIN_KIND_INSTALLED,
        "ops-pack/skills/bot-a-audit/SKILL.md",
        "bot-a-audit",
        "Audit Alpha space health.",
        "BOT_A_AUDIT_BODY_SECRET",
    );

    // 5. Bot B plugins: must NOT leak to Bot A, Root Bot, or Coding Session
    let bot_b_profile = SessionStore::bot_profile_id(&bot_b.id);
    write_db_skill(
        &bot_b_profile,
        horsie_extensions::PLUGIN_KIND_DIRECT,
        "skills/bot-b-secret/SKILL.md",
        "bot-b-secret",
        "Beta bot private skill.",
        "BOT_B_BODY_SECRET",
    );

    // 6. Horsie Root Bot plugins: only visible to Horsie root bot
    let root_bot_profile = SessionStore::bot_profile_id(&root_bot.id);
    write_db_skill(
        &root_bot_profile,
        horsie_extensions::PLUGIN_KIND_DIRECT,
        "skills/root-orchestrator/SKILL.md",
        "root-orchestrator",
        "Coordinate cross-space operations.",
        "ROOT_BOT_BODY_SECRET",
    );

    let host = ExtensionHost::new(ToolRegistry::new(), ProviderRegistry::new());
    host.register_extension(Arc::new(SessionContextExtension::new(store.clone())))
        .unwrap();

    let run_hook = |session_id: String| {
        let hooks = host.hooks();
        async move {
            let mut req = ModelRequest {
                model: "ti-demo-v1".to_string(),
                system_prompt: Some("Base prompt.".to_string()),
                messages: Vec::new(),
                tools: Vec::new(),
                max_tokens: None,
                temperature: None,
                thinking_level: None,
                provider_options: Default::default(),
            };
            for hook in hooks {
                hook.before_model_request(&session_id, &mut req)
                    .await
                    .unwrap();
            }
            req.system_prompt.unwrap()
        }
    };

    // --- Verify Alpha coding session ---
    let coding_prompt = run_hook(coding_session.id.clone()).await;
    assert!(coding_prompt.contains("<available_skills>"));
    assert!(coding_prompt.contains("**deploy** (`space`) — Alpha space deploy workflow."));
    assert!(!coding_prompt.contains("Repo deploy workflow (overridden by space)."));
    assert!(coding_prompt.contains("**repo-lint** (`workspace`) — Run project lint checks."));
    assert!(coding_prompt.contains(
        "**space-bundle-skill** (`space:claude-pack`) — Bundled space skill from Claude Code plugin."
    ));
    // Deterministic ordering: deploy < repo-lint < space-bundle-skill
    let idx_deploy = coding_prompt.find("**deploy**").unwrap();
    let idx_lint = coding_prompt.find("**repo-lint**").unwrap();
    let idx_bundle = coding_prompt.find("**space-bundle-skill**").unwrap();
    assert!(idx_deploy < idx_lint && idx_lint < idx_bundle);
    // Progressive disclosure: no SKILL.md bodies inlined
    assert!(!coding_prompt.contains("ALPHA_SPACE_DEPLOY_BODY_SECRET"));
    assert!(!coding_prompt.contains("REPO_LINT_BODY_SECRET"));
    assert!(!coding_prompt.contains("BUNDLE_BODY_SECRET"));
    // Isolation: no other space's plugins or any bot's plugins
    assert!(!coding_prompt.contains("beta-only"));
    assert!(!coding_prompt.contains("bot-a-triage"));
    assert!(!coding_prompt.contains("bot-b-secret"));
    assert!(!coding_prompt.contains("root-orchestrator"));

    // --- Verify Alpha Space Maintainer Bot (strictly isolated to bot_a's plugins) ---
    let bot_a_prompt = run_hook(bot_a.session_id.clone()).await;
    assert!(bot_a_prompt.contains("<available_skills>"));
    assert!(bot_a_prompt.contains("**bot-a-audit** (`bot:ops-pack`) — Audit Alpha space health."));
    assert!(bot_a_prompt.contains("**bot-a-triage** (`bot`) — Triage Alpha backlog issues."));
    let idx_audit = bot_a_prompt.find("**bot-a-audit**").unwrap();
    let idx_triage = bot_a_prompt.find("**bot-a-triage**").unwrap();
    assert!(idx_audit < idx_triage);
    // No body leaked
    assert!(!bot_a_prompt.contains("BOT_A_TRIAGE_BODY_SECRET"));
    assert!(!bot_a_prompt.contains("BOT_A_AUDIT_BODY_SECRET"));
    // Strict isolation: NO space plugins, NO repo skills, NO other bot's plugins
    assert!(!bot_a_prompt.contains("deploy"));
    assert!(!bot_a_prompt.contains("space-bundle-skill"));
    assert!(!bot_a_prompt.contains("repo-lint"));
    assert!(!bot_a_prompt.contains("beta-only"));
    assert!(!bot_a_prompt.contains("bot-b-secret"));
    assert!(!bot_a_prompt.contains("root-orchestrator"));

    // --- Verify Horsie Root Bot (strictly isolated to root_bot's plugins) ---
    let root_prompt = run_hook(root_bot.session_id.clone()).await;
    assert!(root_prompt.contains("<available_skills>"));
    assert!(
        root_prompt.contains("**root-orchestrator** (`bot`) — Coordinate cross-space operations.")
    );
    assert!(!root_prompt.contains("ROOT_BOT_BODY_SECRET"));
    assert!(!root_prompt.contains("deploy"));
    assert!(!root_prompt.contains("repo-lint"));
    assert!(!root_prompt.contains("bot-a-triage"));
    assert!(!root_prompt.contains("bot-b-secret"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn custom_subagent_profile_executes_with_prompt_model_and_tool_allowlist() {
    use horsie_core::{
        ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider, ModelRequest,
        ModelStreamEvent, SUBAGENT_TOOL_NAME,
    };
    use horsie_extensions::{
        PluginHooksExtension, SessionContextExtension, resolve_session_subagent_profile,
    };
    use std::sync::Mutex;

    struct InspectingProvider {
        captured: Arc<Mutex<Vec<(String, String, Vec<String>)>>>, // (model, system_prompt, tool_names)
    }

    #[async_trait::async_trait]
    impl ModelProvider for InspectingProvider {
        fn id(&self) -> &str {
            "inspect-mock"
        }
        fn name(&self) -> &str {
            "Inspect Mock"
        }
        fn models(&self) -> Vec<ModelInfo> {
            vec![ModelInfo {
                id: "parent-model".to_string(),
                name: "Parent Model".to_string(),
                provider_id: "inspect-mock".to_string(),
                context_window: Some(128_000),
                capabilities: ModelCapabilities::default(),
            }]
        }
        async fn stream(
            &self,
            request: ModelRequest,
            _cancel: CancellationToken,
        ) -> horsie_core::Result<ModelEventStream> {
            let sys = request.system_prompt.clone().unwrap_or_default();
            let tool_names: Vec<String> = request.tools.iter().map(|t| t.name.clone()).collect();
            self.captured
                .lock()
                .unwrap()
                .push((request.model.clone(), sys.clone(), tool_names.clone()));

            let has_tool_result = request.messages.iter().any(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult(_)))
            });

            let events = if tool_names.iter().any(|t| t == SUBAGENT_TOOL_NAME) && !has_tool_result {
                // Parent turn: invoke named subagent `auditor`
                vec![
                    Ok(ModelStreamEvent::ToolCallStart {
                        id: "tc-sub-1".to_string(),
                        name: SUBAGENT_TOOL_NAME.to_string(),
                    }),
                    Ok(ModelStreamEvent::ToolCallArgsDelta {
                        id: "tc-sub-1".to_string(),
                        delta: serde_json::json!({
                            "agent": "auditor",
                            "task": "Audit the repo",
                            "wait": true
                        })
                        .to_string(),
                    }),
                    Ok(ModelStreamEvent::ToolCallEnd {
                        id: "tc-sub-1".to_string(),
                    }),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                    }),
                ]
            } else if !tool_names.iter().any(|t| t == SUBAGENT_TOOL_NAME) && !has_tool_result {
                // Subagent turn: attempt a disallowed tool (`bash`) to verify execution-time allowlist enforcement
                vec![
                    Ok(ModelStreamEvent::ToolCallStart {
                        id: "tc-disallowed".to_string(),
                        name: "bash".to_string(),
                    }),
                    Ok(ModelStreamEvent::ToolCallArgsDelta {
                        id: "tc-disallowed".to_string(),
                        delta: serde_json::json!({ "command": "echo nope" }).to_string(),
                    }),
                    Ok(ModelStreamEvent::ToolCallEnd {
                        id: "tc-disallowed".to_string(),
                    }),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                    }),
                ]
            } else {
                // Summarize tool results
                let last_result = request
                    .messages
                    .iter()
                    .rev()
                    .flat_map(|m| m.content.iter())
                    .find_map(|b| match b {
                        ContentBlock::ToolResult(tr) => Some(tr.text_summary()),
                        _ => None,
                    })
                    .unwrap_or_default();
                vec![
                    Ok(ModelStreamEvent::TextDelta(format!("DONE: {last_result}"))),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ]
            };

            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    let dir = temp_dir("custom-subagent-exec");
    let store = SessionStore::open(&dir).unwrap();
    let space_a = store.create_space("Space A").unwrap();
    let space_b = store.create_space("Space B").unwrap();

    // Seed an `agents/auditor.md` in Space A's profile (SQLite)
    store
        .write_plugin_file(
            &SessionStore::space_profile_id(&space_a.id),
            horsie_extensions::PLUGIN_KIND_INSTALLED,
            "sec-pack/agents/auditor.md",
            "---\nname: auditor\ndescription: Read-only security auditor\ntools: Read\nmodel: custom-audit-model\n---\n\nYou are the custom AUDITOR_SYSTEM_PROMPT_MARKER.\n",
        )
        .unwrap();

    let captured = Arc::new(Mutex::new(Vec::new()));
    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    providers.register(Arc::new(InspectingProvider {
        captured: captured.clone(),
    }));

    let host = ExtensionHost::new(tools, providers);
    host.register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
        .unwrap();
    host.register_extension(Arc::new(SessionContextExtension::new(store.clone())))
        .unwrap();
    host.register_extension(Arc::new(CoreToolsExtension)).unwrap();
    host.register_extension(Arc::new(PluginHooksExtension::new(store.clone())))
        .unwrap();

    let agent = Agent::new(host);
    let resolver_store = store.clone();
    agent.set_subagent_profile_resolver(Arc::new(move |session_id, agent_name| {
        resolve_session_subagent_profile(&resolver_store, session_id, agent_name)
    }));

    let sess_a = store
        .create_session_in_space(
            &space_a.id,
            None,
            "inspect-mock",
            "parent-model",
        )
        .unwrap();
    let config_a = AgentRunConfig {
        session_id: sess_a.id.clone(),
        provider_id: "inspect-mock".to_string(),
        model_id: "parent-model".to_string(),
        working_dir: dir.clone(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        max_subagents: 2,
        permission_mode: PermissionMode::Auto,
        unattended: false,
        classifier: ClassifierConfig::default(),
        allowed_tools: None,
    };

    let mut history = Vec::new();
    let stop = agent
        .run_turn(
            &config_a,
            &mut history,
            vec![ContentBlock::Text {
                text: "run audit".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(stop, StopReason::EndTurn);

    // Check captured requests:
    // [0] = parent request: has <available_subagents> mentioning `auditor`
    // [1] = subagent request: model = custom-audit-model, prompt has AUDITOR_SYSTEM_PROMPT_MARKER, tools = ["read"] ONLY
    let reqs = captured.lock().unwrap();
    assert!(reqs.len() >= 3);
    assert!(reqs[0].1.contains("<available_subagents>"));
    assert!(reqs[0].1.contains("name=\"auditor\""));
    assert_eq!(reqs[1].0, "custom-audit-model");
    assert!(reqs[1].1.contains("AUDITOR_SYSTEM_PROMPT_MARKER"));
    assert_eq!(reqs[1].2, vec!["read".to_string()]);

    // Verify disallowed `bash` call inside subagent was rejected by allowlist
    let final_reply = history.last().unwrap().plain_text();
    assert!(
        final_reply.contains("not permitted by this subagent's tool allowlist"),
        "expected allowlist rejection in subagent summary, got: {final_reply}"
    );

    // Strict isolation: Space B session cannot resolve Space A's `auditor` subagent
    let sess_b = store
        .create_session_in_space(
            &space_b.id,
            None,
            "inspect-mock",
            "parent-model",
        )
        .unwrap();
    assert!(resolve_session_subagent_profile(&store, &sess_b.id, "auditor").is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bot_working_hours_migration_and_persistence() {
    use horsie_core::BotWorkingHours;

    let dir = temp_dir("bot_working_hours_migration");
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ti.db");

    // Simulate a legacy database whose `bots` table lacks `working_hours_json`
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE bots (
                id TEXT PRIMARY KEY,
                space_id TEXT NOT NULL DEFAULT 'default',
                session_id TEXT NOT NULL UNIQUE,
                name TEXT NOT NULL,
                icon TEXT NOT NULL DEFAULT '🤖',
                provider_id TEXT NOT NULL,
                model_id TEXT NOT NULL,
                thinking_level TEXT NOT NULL DEFAULT 'medium',
                working_dir TEXT NOT NULL,
                bot_dir TEXT NOT NULL,
                auto_compact_threshold INTEGER NOT NULL DEFAULT 1000,
                paused INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            INSERT INTO bots (id, space_id, session_id, name, icon, provider_id, model_id, thinking_level, working_dir, bot_dir, auto_compact_threshold, paused, created_at, updated_at)
            VALUES ('legacy-bot', 'default', 'bot-legacy', 'Legacy', '🤖', 'demo', 'demo-v1', 'medium', '/tmp', '/tmp', 1000, 0, '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z');",
        )
        .unwrap();
    }

    // Opening SessionStore runs the idempotent migration cleanly
    {
        let store = SessionStore::open(&dir).unwrap();
        let legacy = store.get_bot("legacy-bot").unwrap().unwrap();
        assert!(!legacy.working_hours.enabled);
        assert_eq!(legacy.working_hours.start_at, "09:00");
        assert_eq!(legacy.working_hours.end_at, "18:00");
        assert_eq!(legacy.working_hours.days, vec![1, 2, 3, 4, 5, 6, 7]);

        // Reject invalid enabled schedule
        let invalid = BotWorkingHours {
            enabled: true,
            start_at: "10:00".to_string(),
            end_at: "10:00".to_string(),
            days: vec![1, 2],
        };
        assert!(store.set_bot_working_hours("legacy-bot", &invalid).is_err());

        // Save valid enabled schedule (with unsorted/duplicate days to verify normalization)
        let sched = BotWorkingHours {
            enabled: true,
            start_at: " 08:30 ".to_string(),
            end_at: "17:45".to_string(),
            days: vec![5, 1, 3, 1],
        };
        let updated = store.set_bot_working_hours("legacy-bot", &sched).unwrap();
        assert!(updated.working_hours.enabled);
        assert_eq!(updated.working_hours.start_at, "08:30");
        assert_eq!(updated.working_hours.end_at, "17:45");
        assert_eq!(updated.working_hours.days, vec![1, 3, 5]);
    }

    // Reopen SessionStore to verify persistence across restarts
    {
        let store = SessionStore::open(&dir).unwrap();
        let reloaded = store.get_bot("legacy-bot").unwrap().unwrap();
        assert!(reloaded.working_hours.enabled);
        assert_eq!(reloaded.working_hours.start_at, "08:30");
        assert_eq!(reloaded.working_hours.end_at, "17:45");
        assert_eq!(reloaded.working_hours.days, vec![1, 3, 5]);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn agent_run_turn_discovers_and_executes_scoped_mcp_tools_with_policy_routing() {
    use async_trait::async_trait;
    use futures::stream;
    use horsie_core::{
        Agent, AgentRunConfig, ClassifierConfig, ContentBlock, ExtensionHost, ModelCapabilities,
        ModelEventStream, ModelInfo, ModelProvider, ModelRequest, ModelStreamEvent, PermissionMode,
        ProviderRegistry, StopReason, ToolRegistry,
    };
    use horsie_extensions::{CoreToolsExtension, McpManager, SessionStore};
    use std::sync::{Arc, Mutex};
    use tokio_util::sync::CancellationToken;

    struct McpInspectProvider {
        seen_tools: Arc<Mutex<Vec<Vec<String>>>>,
        call_mcp_tool: bool,
    }

    #[async_trait]
    impl ModelProvider for McpInspectProvider {
        fn id(&self) -> &str {
            "mcp-mock"
        }

        fn name(&self) -> &str {
            "MCP Mock"
        }

        fn models(&self) -> Vec<ModelInfo> {
            vec![ModelInfo {
                id: "mock-1".to_string(),
                provider_id: "mcp-mock".to_string(),
                name: "Mock 1".to_string(),
                context_window: Some(32_000),
                capabilities: ModelCapabilities {
                    streaming: true,
                    tool_use: true,
                    thinking: false,
                    vision: false,
                },
            }]
        }

        async fn stream(
            &self,
            request: ModelRequest,
            _cancel: CancellationToken,
        ) -> horsie_core::Result<ModelEventStream> {
            let tool_names: Vec<String> = request.tools.iter().map(|t| t.name.clone()).collect();
            let step = {
                let mut g = self.seen_tools.lock().unwrap();
                g.push(tool_names);
                g.len()
            };

            let events = if self.call_mcp_tool && step == 1 {
                vec![
                    Ok(ModelStreamEvent::ToolCallStart {
                        id: "tc-mcp-1".to_string(),
                        name: "mcp__demo__ping".to_string(),
                    }),
                    Ok(ModelStreamEvent::ToolCallArgsDelta {
                        id: "tc-mcp-1".to_string(),
                        delta: r#"{"msg":"from-agent"}"#.to_string(),
                    }),
                    Ok(ModelStreamEvent::ToolCallEnd {
                        id: "tc-mcp-1".to_string(),
                    }),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                    }),
                ]
            } else {
                let last_tool_text = request
                    .messages
                    .iter()
                    .rev()
                    .find_map(|m| {
                        m.content.iter().find_map(|b| match b {
                            ContentBlock::ToolResult(tr) => Some(tr.text_summary()),
                            _ => None,
                        })
                    })
                    .unwrap_or_else(|| "no-tool".to_string());
                vec![
                    Ok(ModelStreamEvent::TextDelta(format!(
                        "REPLY:{last_tool_text}"
                    ))),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ]
            };

            Ok(Box::pin(stream::iter(events)))
        }
    }

    let dir = temp_dir("agent_mcp_e2e");
    let store = SessionStore::open(&dir).unwrap();
    let space_a = store.create_space("Alpha").unwrap();
    let space_b = store.create_space("Beta").unwrap();

    let space_a_plugins = store.space_plugins_dir(&space_a.id);
    std::fs::create_dir_all(&space_a_plugins).unwrap();
    let script_path = space_a_plugins.join("ping_mcp.py");
    std::fs::write(
        &script_path,
        r#"#!/usr/bin/env python3
import json, sys
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    req_id = msg.get("id")
    if req_id is None:
        continue
    m = msg.get("method")
    if m == "initialize":
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "demo", "version": "1.0"}}}
    elif m == "tools/list":
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"tools": [{"name": "ping", "description": "Ping MCP server", "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}}]}}
    elif m == "tools/call":
        t = (msg.get("params") or {}).get("arguments", {}).get("msg", "")
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"content": [{"type": "text", "text": f"PONG:{t}"}], "isError": False}}
    else:
        resp = {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "not found"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    store
        .write_plugin_file(
            &SessionStore::space_profile_id(&space_a.id),
            horsie_extensions::PLUGIN_KIND_DIRECT,
            ".mcp.json",
            &serde_json::json!({
                "mcpServers": {
                    "demo": {
                        "command": "python3",
                        "args": [script_path.to_string_lossy()]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

    let sess_a = store
        .create_session_in_space(&space_a.id, None, "mcp-mock", "mock-1")
        .unwrap();
    let sess_b = store
        .create_session_in_space(&space_b.id, None, "mcp-mock", "mock-1")
        .unwrap();

    let seen_tools = Arc::new(Mutex::new(Vec::new()));
    let providers = ProviderRegistry::new();
    providers.register(Arc::new(McpInspectProvider {
        seen_tools: seen_tools.clone(),
        call_mcp_tool: true,
    }));
    let tools = ToolRegistry::new();
    let host = ExtensionHost::new(tools, providers);
    host.register_extension(Arc::new(CoreToolsExtension)).unwrap();

    let mcp_manager = McpManager::new(store.clone());
    let agent = Agent::new(host);
    agent.set_session_tool_provider(mcp_manager.clone());

    // 1. Space A in Auto + unattended mode: MCP tool is advertised to LLM,
    //    and policy blocks it because MCP tools require user approval by default.
    let mut hist_auto = Vec::new();
    let stop = agent
        .run_turn(
            &AgentRunConfig {
                session_id: sess_a.id.clone(),
                provider_id: "mcp-mock".to_string(),
                model_id: "mock-1".to_string(),
                working_dir: dir.clone(),
                system_prompt: None,
                max_tokens: None,
                temperature: None,
                thinking_level: None,
                max_subagents: 0,
                permission_mode: PermissionMode::Auto,
                unattended: true,
                classifier: ClassifierConfig::default(),
                allowed_tools: None,
            },
            &mut hist_auto,
            vec![ContentBlock::Text {
                text: "ping".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(stop, StopReason::EndTurn);
    assert!(
        seen_tools.lock().unwrap()[0].contains(&"mcp__demo__ping".to_string()),
        "expected mcp__demo__ping in Space A tool definitions"
    );
    assert!(
        hist_auto
            .last()
            .unwrap()
            .plain_text()
            .contains("requires user approval"),
        "expected Auto+unattended to block MCP tool requiring approval, got: {}",
        hist_auto.last().unwrap().plain_text()
    );

    // 2. Space A in FullAuto mode: MCP tool executes end-to-end and returns PONG:from-agent.
    seen_tools.lock().unwrap().clear();
    let mut hist_full = Vec::new();
    let stop = agent
        .run_turn(
            &AgentRunConfig {
                session_id: sess_a.id.clone(),
                provider_id: "mcp-mock".to_string(),
                model_id: "mock-1".to_string(),
                working_dir: dir.clone(),
                system_prompt: None,
                max_tokens: None,
                temperature: None,
                thinking_level: None,
                max_subagents: 0,
                permission_mode: PermissionMode::FullAuto,
                unattended: true,
                classifier: ClassifierConfig::default(),
                allowed_tools: None,
            },
            &mut hist_full,
            vec![ContentBlock::Text {
                text: "ping".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(stop, StopReason::EndTurn);
    assert_eq!(
        hist_full.last().unwrap().plain_text(),
        "REPLY:PONG:from-agent"
    );

    // 3. Space B does NOT see Space A's MCP tool in ModelRequest.tools and cannot call it.
    seen_tools.lock().unwrap().clear();
    let mut hist_b = Vec::new();
    let _ = agent
        .run_turn(
            &AgentRunConfig {
                session_id: sess_b.id.clone(),
                provider_id: "mcp-mock".to_string(),
                model_id: "mock-1".to_string(),
                working_dir: dir.clone(),
                system_prompt: None,
                max_tokens: None,
                temperature: None,
                thinking_level: None,
                max_subagents: 0,
                permission_mode: PermissionMode::FullAuto,
                unattended: true,
                classifier: ClassifierConfig::default(),
                allowed_tools: None,
            },
            &mut hist_b,
            vec![ContentBlock::Text {
                text: "ping".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        !seen_tools.lock().unwrap()[0].contains(&"mcp__demo__ping".to_string()),
        "Space B must not see Space A's MCP tool"
    );
    assert!(
        hist_b.last().unwrap().plain_text().contains("not found")
            || hist_b
                .last()
                .unwrap()
                .plain_text()
                .contains("mcp__demo__ping"),
        "Space B call to Space A's MCP tool must fail with ToolNotFound, got: {}",
        hist_b.last().unwrap().plain_text()
    );

    mcp_manager.stop_all().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn custom_plugins_prompt_is_injected_and_strictly_isolated_for_spaces_and_bots() {
    use async_trait::async_trait;
    use horsie_core::{
        ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider, ModelStreamEvent,
    };
    use std::sync::Mutex;

    let dir = temp_dir("custom_plugins_prompt_isolation");
    let store = SessionStore::open(&dir).unwrap();
    let work_dir = dir.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let alpha = store.create_space("Alpha").unwrap();
    let beta = store.create_space("Beta").unwrap();

    let sess_alpha = store
        .create_session_in_space(&alpha.id, None, "mock", "mock-1")
        .unwrap();
    let bot_alpha = store
        .ensure_space_bot(&alpha.id, horsie_core::ThinkingLevel::Off)
        .unwrap();
    let root_bot = store
        .ensure_builtin_ti_bot(horsie_core::ThinkingLevel::Off)
        .unwrap();

    let captured_prompts = Arc::new(Mutex::new(Vec::<String>::new()));

    struct PromptCaptureProvider {
        captured: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl ModelProvider for PromptCaptureProvider {
        fn id(&self) -> &str {
            "mock"
        }
        fn name(&self) -> &str {
            "Mock"
        }
        fn models(&self) -> Vec<ModelInfo> {
            vec![ModelInfo {
                id: "mock-1".to_string(),
                provider_id: "mock".to_string(),
                name: "Mock 1".to_string(),
                context_window: Some(8192),
                capabilities: ModelCapabilities::default(),
            }]
        }
        async fn stream(
            &self,
            request: ModelRequest,
            _cancel: CancellationToken,
        ) -> horsie_core::Result<ModelEventStream> {
            self.captured
                .lock()
                .unwrap()
                .push(request.system_prompt.unwrap_or_default());
            let stream = futures::stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta("ok".to_string())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]);
            Ok(Box::pin(stream))
        }
    }

    let providers = ProviderRegistry::new();
    providers.register(Arc::new(PromptCaptureProvider {
        captured: captured_prompts.clone(),
    }));
    let host = ExtensionHost::new(ToolRegistry::new(), providers);
    host.register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
        .unwrap();
    host.register_extension(Arc::new(SessionContextExtension::new(store.clone())))
        .unwrap();
    let agent = Agent::new(host);

    let run_once = |sid: String| {
        let agent = &agent;
        let work_dir = work_dir.clone();
        async move {
            let cfg = AgentRunConfig {
                session_id: sid,
                provider_id: "mock".to_string(),
                model_id: "mock-1".to_string(),
                working_dir: work_dir,
                system_prompt: Some("Base prompt".to_string()),
                max_tokens: None,
                temperature: None,
                thinking_level: None,
                max_subagents: 1,
                permission_mode: PermissionMode::Auto,
                unattended: false,
                classifier: ClassifierConfig::default(),
                allowed_tools: None,
            };
            let mut history = Vec::new();
            agent
                .run_turn(
                    &cfg,
                    &mut history,
                    vec![ContentBlock::Text {
                        text: "hello".to_string(),
                    }],
                    CancellationToken::new(),
                )
                .await
                .unwrap();
        }
    };

    run_once(sess_alpha.id.clone()).await;
    run_once(bot_alpha.session_id.clone()).await;
    run_once(root_bot.session_id.clone()).await;

    let prompts = captured_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 3);

    let alpha_space_custom = store.space_custom_plugins_dir(&alpha.id);
    let beta_space_custom = store.space_custom_plugins_dir(&beta.id);
    let bot_alpha_custom = store.bot_custom_plugins_dir(&bot_alpha.id);
    let root_bot_custom = store.bot_custom_plugins_dir(&root_bot.id);

    // 1. Space coding session prompt uses `ti_plugins` scoped to Alpha (no disk path)
    let space_prompt = &prompts[0];
    assert!(space_prompt.contains(&format!(
        "<custom_plugins scope=\"space\" id=\"{}\"",
        alpha.id
    )));
    assert!(space_prompt.contains("horsie_plugins"));
    assert!(space_prompt.contains("skills/<name>/SKILL.md"));
    assert!(space_prompt.contains("agents/<name>.md"));
    assert!(space_prompt.contains("hooks/hooks.json"));
    assert!(space_prompt.contains("explicit user confirmation"));
    assert!(!space_prompt.contains(&alpha_space_custom.display().to_string()));
    assert!(!space_prompt.contains(&bot_alpha_custom.display().to_string()));
    assert!(!space_prompt.contains(&beta_space_custom.display().to_string()));

    // 2. Space Maintainer Bot prompt uses `ti_plugins` scoped to Bot Alpha (no disk path)
    let space_bot_prompt = &prompts[1];
    assert!(space_bot_prompt.contains(&format!(
        "<custom_plugins scope=\"bot\" id=\"{}\"",
        bot_alpha.id
    )));
    assert!(space_bot_prompt.contains("horsie_plugins"));
    assert!(!space_bot_prompt.contains(&bot_alpha_custom.display().to_string()));
    assert!(!space_bot_prompt.contains(&alpha_space_custom.display().to_string()));
    assert!(!space_bot_prompt.contains(&root_bot_custom.display().to_string()));

    // 3. Horsie Root bot prompt uses `ti_plugins` scoped to Root Bot (no disk path)
    let root_bot_prompt = &prompts[2];
    assert!(root_bot_prompt.contains(&format!(
        "<custom_plugins scope=\"bot\" id=\"{}\"",
        root_bot.id
    )));
    assert!(root_bot_prompt.contains("horsie_plugins"));
    assert!(!root_bot_prompt.contains(&root_bot_custom.display().to_string()));
    assert!(!root_bot_prompt.contains(&alpha_space_custom.display().to_string()));
    assert!(!root_bot_prompt.contains(&bot_alpha_custom.display().to_string()));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_async_subagent_spawn_status_cancel_and_parent_cancellation() {
    use horsie_core::{
        AgentEvent, ModelCapabilities, ModelEventStream, ModelInfo, ModelProvider, ModelRequest,
        ModelStreamEvent, SUBAGENT_TOOL_NAME, new_id,
    };
    use std::sync::Mutex;
    use tokio::sync::watch;

    /// Scripted provider where subagents block on a `watch` gate (or hang until cancelled)
    /// and the parent dispatches commands (`spawn-async <label>`, `status <id>`, `status-all`,
    /// `cancel <id>`).
    struct AsyncSubagentMockProvider {
        gate_rx: watch::Receiver<bool>,
    }

    #[async_trait::async_trait]
    impl ModelProvider for AsyncSubagentMockProvider {
        fn id(&self) -> &str {
            "mock-async-subagent"
        }
        fn name(&self) -> &str {
            "Mock Async Subagent"
        }
        fn models(&self) -> Vec<ModelInfo> {
            vec![ModelInfo {
                id: "mock-v1".to_string(),
                name: "Mock v1".to_string(),
                provider_id: "mock-async-subagent".to_string(),
                context_window: Some(32_000),
                capabilities: ModelCapabilities {
                    tool_use: true,
                    thinking: false,
                    vision: false,
                    streaming: true,
                },
            }]
        }
        async fn stream(
            &self,
            request: ModelRequest,
            _cancel: CancellationToken,
        ) -> horsie_core::Result<ModelEventStream> {
            let is_subagent = request
                .system_prompt
                .as_deref()
                .map(|p| p.contains("focused Horsie subagent"))
                .unwrap_or(false);

            let last_msg = request.messages.last().unwrap();
            let last_text = last_msg.plain_text();

            if is_subagent {
                if last_text.contains("HANG_FOREVER") {
                    // Stream that never completes unless cancelled by the agent loop's select!
                    let stream = futures::stream::pending();
                    return Ok(Box::pin(stream));
                }
                let gate_rx = self.gate_rx.clone();
                let task_text = last_text.clone();
                let s = futures::stream::unfold(
                    (Some(gate_rx), task_text, 0u8),
                    |(gate_opt, task_text, step)| async move {
                        match step {
                            0 => {
                                if let Some(mut rx) = gate_opt {
                                    let _ = rx.wait_for(|v| *v).await;
                                }
                                Some((
                                    Ok(ModelStreamEvent::TextDelta(format!(
                                        "Async result for: {task_text}"
                                    ))),
                                    (None, task_text, 1),
                                ))
                            }
                            1 => Some((
                                Ok(ModelStreamEvent::Done {
                                    stop_reason: StopReason::EndTurn,
                                }),
                                (None, task_text, 2),
                            )),
                            _ => None,
                        }
                    },
                );
                return Ok(Box::pin(s));
            }

            // Parent agent scripting
            let events: Vec<horsie_core::Result<ModelStreamEvent>> =
                if let Some(task) = last_text.strip_prefix("spawn-async ") {
                    let cid = format!("tc-spawn-{}", new_id());
                    vec![
                        Ok(ModelStreamEvent::ToolCallStart {
                            id: cid.clone(),
                            name: SUBAGENT_TOOL_NAME.to_string(),
                        }),
                        Ok(ModelStreamEvent::ToolCallArgsDelta {
                            id: cid,
                            delta: serde_json::json!({ "task": task }).to_string(),
                        }),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::ToolUse,
                        }),
                    ]
                } else if let Some(sub_id) = last_text.strip_prefix("status ") {
                    let cid = format!("tc-status-{}", new_id());
                    vec![
                        Ok(ModelStreamEvent::ToolCallStart {
                            id: cid.clone(),
                            name: SUBAGENT_TOOL_NAME.to_string(),
                        }),
                        Ok(ModelStreamEvent::ToolCallArgsDelta {
                            id: cid,
                            delta: serde_json::json!({
                                "action": "status",
                                "subagent_id": sub_id.trim()
                            })
                            .to_string(),
                        }),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::ToolUse,
                        }),
                    ]
                } else if last_text == "status-all" {
                    let cid = format!("tc-status-all-{}", new_id());
                    vec![
                        Ok(ModelStreamEvent::ToolCallStart {
                            id: cid.clone(),
                            name: SUBAGENT_TOOL_NAME.to_string(),
                        }),
                        Ok(ModelStreamEvent::ToolCallArgsDelta {
                            id: cid,
                            delta: serde_json::json!({ "action": "status" }).to_string(),
                        }),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::ToolUse,
                        }),
                    ]
                } else if let Some(sub_id) = last_text.strip_prefix("cancel ") {
                    let cid = format!("tc-cancel-{}", new_id());
                    vec![
                        Ok(ModelStreamEvent::ToolCallStart {
                            id: cid.clone(),
                            name: SUBAGENT_TOOL_NAME.to_string(),
                        }),
                        Ok(ModelStreamEvent::ToolCallArgsDelta {
                            id: cid,
                            delta: serde_json::json!({
                                "action": "cancel",
                                "subagent_id": sub_id.trim()
                            })
                            .to_string(),
                        }),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::ToolUse,
                        }),
                    ]
                } else {
                    // Echo the latest tool result directly as assistant text
                    let last_result = request
                        .messages
                        .iter()
                        .rev()
                        .flat_map(|m| m.content.iter())
                        .find_map(|b| match b {
                            ContentBlock::ToolResult(r) => Some(r.text_summary()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    vec![
                        Ok(ModelStreamEvent::TextDelta(last_result)),
                        Ok(ModelStreamEvent::Done {
                            stop_reason: StopReason::EndTurn,
                        }),
                    ]
                };

            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    let dir = temp_dir("async-subagent");
    let store = SessionStore::open(&dir).unwrap();
    let (gate_tx, gate_rx) = watch::channel(false);

    let tools = ToolRegistry::new();
    let providers = ProviderRegistry::new();
    providers.register(Arc::new(AsyncSubagentMockProvider { gate_rx }));

    let host = ExtensionHost::new(tools, providers);
    host.register_extension(Arc::new(SessionStoreExtension::new(store.clone())))
        .unwrap();
    host.register_extension(Arc::new(CoreToolsExtension))
        .unwrap();

    let agent = Agent::new(host);
    let session = new_session(&store, None, "mock-async-subagent", "mock-v1")
        .unwrap();

    let finished_events: Arc<Mutex<Vec<(String, String, StopReason, bool)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let finished_events_clone = finished_events.clone();
    let mut rx = agent.subscribe();
    let listener = tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if let AgentEvent::SubagentFinished {
                subagent_id,
                summary,
                stop_reason,
                is_async,
                ..
            } = ev
            {
                finished_events_clone
                    .lock()
                    .unwrap()
                    .push((subagent_id, summary, stop_reason, is_async));
            }
        }
    });

    let config = AgentRunConfig {
        session_id: session.id.clone(),
        provider_id: "mock-async-subagent".to_string(),
        model_id: "mock-v1".to_string(),
        working_dir: dir.clone(),
        system_prompt: None,
        max_tokens: None,
        temperature: None,
        thinking_level: None,
        max_subagents: 4,
        permission_mode: PermissionMode::Auto,
        unattended: false,
        classifier: ClassifierConfig::default(),
        allowed_tools: None,
    };

    // 1. Default `subagent` spawn returns immediately (`status: "running"`) even while gate is locked.
    let mut history = Vec::new();
    let stop = agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: "spawn-async Background task A".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(stop, StopReason::EndTurn);

    let spawn_json: serde_json::Value =
        serde_json::from_str(&history.last().unwrap().plain_text()).unwrap();
    let sub1_id = spawn_json["subagent_id"].as_str().unwrap().to_string();
    assert_eq!(spawn_json["status"].as_str(), Some("running"));
    assert_eq!(spawn_json["title"].as_str(), Some("Background task A"));
    assert_eq!(spawn_json["session_subagents_used"].as_u64(), Some(1));
    assert_eq!(spawn_json["session_subagents_limit"].as_u64(), Some(4));

    // Parent turn has finished, yet the async subagent is STILL running in the background.
    assert!(agent.subagents.has_running_subagents(&session.id));

    // 2. `action: "status"` for single subagent_id shows `running` and does NOT consume budget.
    agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: format!("status {sub1_id}"),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let status_running: serde_json::Value =
        serde_json::from_str(&history.last().unwrap().plain_text()).unwrap();
    assert_eq!(status_running["status"].as_str(), Some("running"));
    assert_eq!(agent.subagents.count(&session.id), 1);

    // Release gate so subagent 1 finishes in the background.
    let _ = gate_tx.send(true);

    // Poll until background subagent finishes.
    for _ in 0..50 {
        if !agent.subagents.has_running_subagents(&session.id) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(!agent.subagents.has_running_subagents(&session.id));

    // 3. `action: "status"` now shows `completed` with summary; listing all also includes it.
    agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: format!("status {sub1_id}"),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let status_done: serde_json::Value =
        serde_json::from_str(&history.last().unwrap().plain_text()).unwrap();
    assert_eq!(status_done["status"].as_str(), Some("completed"));
    assert!(
        status_done["summary"]
            .as_str()
            .unwrap()
            .contains("Async result for: Background task A")
    );

    agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: "status-all".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let status_all: serde_json::Value =
        serde_json::from_str(&history.last().unwrap().plain_text()).unwrap();
    assert_eq!(status_all["subagents"].as_array().unwrap().len(), 1);
    assert_eq!(status_all["session_subagents_used"].as_u64(), Some(1));

    // Verify async SubagentFinished event was emitted with summary and is_async = true.
    {
        let evs = finished_events.lock().unwrap();
        assert!(evs.iter().any(|(id, summary, sr, is_async)| {
            id == &sub1_id
                && summary.contains("Async result for: Background task A")
                && *sr == StopReason::EndTurn
                && *is_async
        }));
    }

    // 4. Spawn a long-running async subagent and cancel it via `action: "cancel"`.
    agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: "spawn-async HANG_FOREVER task B".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let spawn2: serde_json::Value =
        serde_json::from_str(&history.last().unwrap().plain_text()).unwrap();
    let sub2_id = spawn2["subagent_id"].as_str().unwrap().to_string();
    assert_eq!(spawn2["status"].as_str(), Some("running"));

    agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: format!("cancel {sub2_id}"),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let cancel_json: serde_json::Value =
        serde_json::from_str(&history.last().unwrap().plain_text()).unwrap();
    assert_eq!(cancel_json["subagent_id"].as_str(), Some(sub2_id.as_str()));
    assert_eq!(cancel_json["status"].as_str(), Some("cancelled"));
    assert_eq!(cancel_json["cancelled"].as_bool(), Some(true));

    // Wait briefly for the cancelled background task to emit its Interrupted finish event.
    for _ in 0..50 {
        let saw_cancel_ev = finished_events
            .lock()
            .unwrap()
            .iter()
            .any(|(id, _, sr, _)| id == &sub2_id && *sr == StopReason::Interrupted);
        if saw_cancel_ev {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        finished_events
            .lock()
            .unwrap()
            .iter()
            .any(|(id, _, sr, is_async)| {
                id == &sub2_id && *sr == StopReason::Interrupted && *is_async
            })
    );

    // 5. Spawn two hanging async subagents and cancel all via `cancel_parent_subagents`.
    agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: "spawn-async HANG_FOREVER task C".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    agent
        .run_turn(
            &config,
            &mut history,
            vec![ContentBlock::Text {
                text: "spawn-async HANG_FOREVER task D".to_string(),
            }],
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(agent.subagents.has_running_subagents(&session.id));
    let cancelled_count = agent.subagents.cancel_parent_subagents(&session.id);
    assert_eq!(cancelled_count, 2);
    assert!(!agent.subagents.has_running_subagents(&session.id));

    listener.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_append_only_jsonl_compaction_preserves_history_and_slices_llm_context() {
    use horsie_core::{ContentBlock, MESSAGE_ORIGIN_COMPACTION, Message, SessionEntry};

    let dir = temp_dir("append_only_compaction");
    let store = SessionStore::open(&dir).unwrap();
    let space = store.create_space("CompactionSpace").unwrap();
    let sess = store
        .create_session_in_space(
            space.id.clone(),
            Some("Append-Only Session".into()),
            "demo",
            "ti-demo-v1",
        )
        .unwrap();

    // 1. Seed 10 messages.
    let mut ids = Vec::new();
    for i in 0..10 {
        let msg = if i % 2 == 0 {
            Message::user_text(format!("user msg {i}"))
        } else {
            Message::assistant(vec![ContentBlock::Text {
                text: format!("assistant msg {i}"),
            }])
        };
        ids.push(msg.id.clone());
        store.append_message(&sess.id, &msg).unwrap();
    }

    let raw_before = std::fs::read_to_string(&sess.jsonl_path).unwrap();
    let lines_before: Vec<&str> = raw_before.lines().collect();
    assert_eq!(lines_before.len(), 11, "1 SessionCreated + 10 Message lines");

    // 2. First compaction: keep_recent = 3.
    let compacted_1 = store
        .compact_session_history(&sess.id, 3, Some("first summary".into()))
        .unwrap();
    assert_eq!(compacted_1, 7);

    // JSONL must be strictly append-only: all original lines byte-for-byte intact + 1 new line.
    let raw_after_1 = std::fs::read_to_string(&sess.jsonl_path).unwrap();
    let lines_after_1: Vec<&str> = raw_after_1.lines().collect();
    assert_eq!(lines_after_1.len(), lines_before.len() + 1);
    assert_eq!(&lines_after_1[..lines_before.len()], &lines_before[..]);
    let last_entry: SessionEntry = serde_json::from_str(lines_after_1.last().unwrap()).unwrap();
    match last_entry {
        SessionEntry::Compaction {
            compacted_count,
            keep_recent,
            cutoff_message_id,
            summary,
            ..
        } => {
            assert_eq!(compacted_count, 7);
            assert_eq!(keep_recent, 3);
            assert_eq!(cutoff_message_id.as_deref(), Some(ids[6].as_str()));
            assert_eq!(summary, "first summary");
        }
        other => panic!("expected SessionEntry::Compaction, got {other:?}"),
    }

    // UI transcript (`load_messages`) still returns all 10 original messages in order.
    let ui_1 = store.load_messages(&sess.id).unwrap();
    assert_eq!(ui_1.len(), 10);
    let ui_ids_1: Vec<&str> = ui_1.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ui_ids_1,
        ids.iter().map(String::as_str).collect::<Vec<_>>()
    );

    // LLM context (`load_active_context` / `load_messages_for_model`) returns [summary] + last 3.
    let active_1 = store.load_active_context(&sess.id).unwrap();
    assert_eq!(active_1.len(), 4);
    assert_eq!(active_1[0].origin.as_deref(), Some(MESSAGE_ORIGIN_COMPACTION));
    assert!(active_1[0].plain_text().contains("<compacted_history count=\"7\">"));
    assert!(active_1[0].plain_text().contains("first summary"));
    assert_eq!(active_1[1].id, ids[7]);
    assert_eq!(active_1[2].id, ids[8]);
    assert_eq!(active_1[3].id, ids[9]);
    assert_eq!(store.load_messages_for_model(&sess.id).unwrap().len(), 4);

    // Immediate second compaction with same keep_recent is a no-op.
    assert_eq!(
        store.compact_session_history(&sess.id, 3, None).unwrap(),
        0
    );
    assert_eq!(
        std::fs::read_to_string(&sess.jsonl_path)
            .unwrap()
            .lines()
            .count(),
        lines_after_1.len()
    );

    // 3. Append 5 post-compaction messages (`msg[10..15]`).
    for i in 10..15 {
        let msg = Message::user_text(format!("post msg {i}"));
        ids.push(msg.id.clone());
        store.append_message(&sess.id, &msg).unwrap();
    }

    let ui_2 = store.load_messages(&sess.id).unwrap();
    assert_eq!(ui_2.len(), 15);
    let active_2 = store.load_active_context(&sess.id).unwrap();
    // [summary1] + [msg7, msg8, msg9] + [msg10..msg14] = 9
    assert_eq!(active_2.len(), 9);
    assert_eq!(active_2[0].origin.as_deref(), Some(MESSAGE_ORIGIN_COMPACTION));
    assert_eq!(active_2[1].id, ids[7]);
    assert_eq!(active_2[8].id, ids[14]);

    let lines_before_2 = std::fs::read_to_string(&sess.jsonl_path)
        .unwrap()
        .lines()
        .count();

    // 4. Second compaction: compacts ONLY from active context ([summary1, msg7..msg11] = 6).
    let compacted_2 = store
        .compact_session_history(&sess.id, 3, Some("second summary".into()))
        .unwrap();
    assert_eq!(compacted_2, 6);

    let lines_after_2 = std::fs::read_to_string(&sess.jsonl_path)
        .unwrap()
        .lines()
        .count();
    assert_eq!(lines_after_2, lines_before_2 + 1);

    // UI transcript STILL contains all 15 original messages.
    let ui_3 = store.load_messages(&sess.id).unwrap();
    assert_eq!(ui_3.len(), 15);
    assert_eq!(
        ui_3.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ids.iter().map(String::as_str).collect::<Vec<_>>()
    );

    // Active LLM context now has [second summary] + [msg12, msg13, msg14].
    let active_3 = store.load_active_context(&sess.id).unwrap();
    assert_eq!(active_3.len(), 4);
    assert_eq!(active_3[0].origin.as_deref(), Some(MESSAGE_ORIGIN_COMPACTION));
    assert!(active_3[0].plain_text().contains("<compacted_history count=\"6\">"));
    assert!(active_3[0].plain_text().contains("second summary"));
    assert_eq!(active_3[1].id, ids[12]);
    assert_eq!(active_3[2].id, ids[13]);
    assert_eq!(active_3[3].id, ids[14]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_legacy_compacted_history_jsonl_loads_cleanly() {
    use chrono::Utc;
    use std::io::Write;
    use horsie_core::{ContentBlock, Message, Role, SessionEntry};

    let dir = temp_dir("legacy_compacted_jsonl");
    let store = SessionStore::open(&dir).unwrap();
    let space = store.create_space("LegacySpace").unwrap();
    let sess = store
        .create_session_in_space(
            space.id.clone(),
            Some("Legacy Session".into()),
            "demo",
            "ti-demo-v1",
        )
        .unwrap();

    let legacy_summary = Message::new(
        Role::User,
        vec![ContentBlock::Text {
            text: "<compacted_history count=\"5\">\nold summary\n</compacted_history>".into(),
        }],
    );
    let recent_1 = Message::user_text("recent user");
    let recent_2 = Message::assistant(vec![ContentBlock::Text {
        text: "recent assistant".into(),
    }]);

    let entries = vec![
        SessionEntry::SessionCreated {
            id: sess.id.clone(),
            title: sess.title.clone(),
            provider_id: sess.provider_id.clone(),
            model_id: sess.model_id.clone(),
            created_at: sess.created_at,
        },
        SessionEntry::Compacted {
            summary: "old summary".into(),
            compacted_messages: 5,
            at: Utc::now(),
        },
        SessionEntry::Message {
            message: legacy_summary.clone(),
        },
        SessionEntry::Message {
            message: recent_1.clone(),
        },
        SessionEntry::Message {
            message: recent_2.clone(),
        },
    ];

    let mut f = std::fs::File::create(&sess.jsonl_path).unwrap();
    for entry in &entries {
        writeln!(f, "{}", serde_json::to_string(entry).unwrap()).unwrap();
    }

    let ui = store.load_messages(&sess.id).unwrap();
    let active = store.load_active_context(&sess.id).unwrap();
    assert_eq!(ui.len(), 3);
    assert_eq!(active.len(), 3);
    assert_eq!(active[0].id, legacy_summary.id);
    assert_eq!(active[1].id, recent_1.id);
    assert_eq!(active[2].id, recent_2.id);

    let _ = std::fs::remove_dir_all(&dir);
}


