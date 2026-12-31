use std::sync::{Arc, Mutex};
use horsie_api::bots::{Bot, BotSummary, BotWorkingHours};
use horsie_api::common::{AgentTarget, NativeAgentTarget, PermissionMode, ThinkingLevel};
use horsie_api::sessions::{
    SendMessageResponse, Session, SessionUsageSummary, SessionViewResponse,
};
use horsie_api::settings::{ClassifierConfig, Settings};
use horsie_api::spaces::{Space, SpaceListResponse, SpaceViewResponse};
use horsie_client::TiClient;
use horsie_tui::app::execute_command;
use horsie_tui::protocol::{AppCommand, ViewKind};
use horsie_tui::state::AppState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Default)]
struct MockState {
    sent_messages: Vec<(String, String, Option<String>)>, // (session_id, text, message_id)
    fail_next_send: bool,
}

async fn start_mock_server() -> (String, Arc<Mutex<MockState>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let state = Arc::new(Mutex::new(MockState::default()));
    let state_clone = Arc::clone(&state);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let st = Arc::clone(&state_clone);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");
                let body = req_str
                    .split("\r\n\r\n")
                    .nth(1)
                    .unwrap_or("")
                    .trim();

                let space = Space::new(
                    "sp-1".into(),
                    "TiAgent".into(),
                    "2026-01-01T00:00:00Z".into(),
                    None,
                    None,
                    false,
                    vec![],
                    "/tmp/sp-1".into(),
                    Some(false),
                    None,
                );
                let target = AgentTarget::Native(NativeAgentTarget::new(
                    "demo".into(),
                    "demo".into(),
                ));
                let maint_bot = Bot::new(
                    "bot-1".into(),
                    "sp-1".into(),
                    "sess-maint".into(),
                    "Maintainer".into(),
                    "🤖".into(),
                    None,
                    ThinkingLevel::Medium,
                    "/tmp/bot-1".into(),
                    80,
                    false,
                    BotWorkingHours::new(false, "09:00".into(), "18:00".into(), vec![]),
                    "2026-01-01T00:00:00Z".into(),
                    "2026-01-01T00:00:00Z".into(),
                    Some(false),
                    None,
                    None,
                    None,
                    None,
                );
                let maint_session = Session::new(
                    "sess-maint".into(),
                    "sp-1".into(),
                    None,
                    None,
                    "Maintainer".into(),
                    "2026-01-01T00:00:00Z".into(),
                    "2026-01-01T00:00:00Z".into(),
                    "demo".into(),
                    "demo".into(),
                    target.clone(),
                    None,
                    0,
                    None,
                    false,
                    None,
                    None,
                    None,
                );
                let regular_session = Session::new(
                    "sess-reg".into(),
                    "sp-1".into(),
                    None,
                    None,
                    "Regular Chat".into(),
                    "2026-01-01T00:00:00Z".into(),
                    "2026-01-01T00:00:00Z".into(),
                    "demo".into(),
                    "demo".into(),
                    target,
                    None,
                    0,
                    None,
                    false,
                    None,
                    None,
                    None,
                );

                let (status, json_body) = match (method, path) {
                    ("GET", "/api/v1/spaces") => (
                        "200 OK",
                        serde_json::to_string(&SpaceListResponse::new(vec![space])).unwrap(),
                    ),
                    ("GET", "/api/v1/spaces/sp-1/view") => {
                        let resp = SpaceViewResponse::new(
                            vec![space],
                            "sp-1".into(),
                            vec![regular_session],
                            vec![BotSummary::new(maint_bot, 0, false, None)],
                            0,
                            Settings::new(
                                "demo".into(),
                                ThinkingLevel::Medium,
                                PermissionMode::Ask,
                                ClassifierConfig::new(None, None, 30),
                                None,
                                None,
                                None,
                                None,
                                5,
                                60,
                                None,
                            ),
                            vec![],
                            vec![],
                            None,
                            "/tmp/mem".into(),
                            "/tmp/plugins".into(),
                        );
                        ("200 OK", serde_json::to_string(&resp).unwrap())
                    }
                    ("POST", "/api/v1/sessions") => (
                        "200 OK",
                        serde_json::to_string(&regular_session).unwrap(),
                    ),
                    ("GET", "/api/v1/sessions/sess-maint/view") => {
                        let view = SessionViewResponse::new(
                            maint_session,
                            vec![],
                            false,
                            None,
                            SessionUsageSummary::new(
                                "sess-maint".into(),
                                0,
                                None,
                                0,
                                0,
                                0,
                                0,
                                0,
                                None,
                            ),
                            None,
                            None,
                            vec![],
                            vec![],
                        );
                        ("200 OK", serde_json::to_string(&view).unwrap())
                    }
                    ("GET", "/api/v1/sessions/sess-reg/view") => {
                        let view = SessionViewResponse::new(
                            regular_session,
                            vec![],
                            false,
                            None,
                            SessionUsageSummary::new(
                                "sess-reg".into(),
                                0,
                                None,
                                0,
                                0,
                                0,
                                0,
                                0,
                                None,
                            ),
                            None,
                            None,
                            vec![],
                            vec![],
                        );
                        ("200 OK", serde_json::to_string(&view).unwrap())
                    }
                    ("POST", p) if p.starts_with("/api/v1/sessions/") && p.ends_with("/messages") => {
                        let sid = p
                            .trim_start_matches("/api/v1/sessions/")
                            .trim_end_matches("/messages")
                            .to_string();
                        let mut guard = st.lock().unwrap();
                        if guard.fail_next_send {
                            guard.fail_next_send = false;
                            (
                                "500 Internal Server Error",
                                r#"{"code":"internal","message":"boom"}"#.to_string(),
                            )
                        } else {
                            let val: serde_json::Value =
                                serde_json::from_str(body).unwrap_or_default();
                            let text = val["text"].as_str().unwrap_or("").to_string();
                            let msg_id = val["messageId"].as_str().map(str::to_string);
                            guard
                                .sent_messages
                                .push((sid.clone(), text, msg_id.clone()));
                            let resp = SendMessageResponse::new(
                                sid,
                                msg_id.unwrap_or_else(|| "srv-1".into()),
                                false,
                                Some("immediate".into()),
                            );
                            ("202 Accepted", serde_json::to_string(&resp).unwrap())
                        }
                    }
                    _ => ("404 Not Found", r#"{"code":"not_found","message":"nope"}"#.to_string()),
                };

                let http_resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                    json_body.len()
                );
                let _ = stream.write_all(http_resp.as_bytes()).await;
            });
        }
    });

    (format!("http://{addr}"), state)
}

#[tokio::test]
async fn sends_messages_to_both_maintainer_and_regular_sessions_with_optimistic_rollback() {
    let (url, mock) = start_mock_server().await;
    let client = TiClient::new(&url, None).expect("client");
    let mut state = AppState::new(url);

    // 1. Switch to space -> opens maintainer session
    execute_command(
        &client,
        &mut state,
        AppCommand::SwitchSpace {
            space: "TiAgent".into(),
        },
    )
    .await
    .expect("switch space");
    assert_eq!(state.active_view, ViewKind::MaintainerSession);
    assert_eq!(state.active_session_id.as_deref(), Some("sess-maint"));

    // 2. Send message to maintainer
    execute_command(
        &client,
        &mut state,
        AppCommand::SendMessage {
            text: "Hello maintainer!".into(),
        },
    )
    .await
    .expect("send maintainer");
    assert_eq!(state.messages.len(), 1);
    assert!(state.active_session_running);

    // 3. Create regular session & send message to it
    execute_command(
        &client,
        &mut state,
        AppCommand::CreateSession {
            space: None,
            title: Some("Regular Chat".into()),
        },
    )
    .await
    .expect("create session");
    assert_eq!(state.active_view, ViewKind::RegularSession);
    assert_eq!(state.active_session_id.as_deref(), Some("sess-reg"));

    execute_command(
        &client,
        &mut state,
        AppCommand::SendMessage {
            text: "Hello regular session!".into(),
        },
    )
    .await
    .expect("send regular");
    assert_eq!(state.messages.len(), 1);

    // 4. Verify optimistic rollback when server returns an error
    mock.lock().unwrap().fail_next_send = true;
    let err = execute_command(
        &client,
        &mut state,
        AppCommand::SendMessage {
            text: "Should roll back".into(),
        },
    )
    .await;
    assert!(err.is_err());
    assert_eq!(state.messages.len(), 1);

    // Verify server received both successful sends with client message IDs
    let sent = mock.lock().unwrap().sent_messages.clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].0, "sess-maint");
    assert_eq!(sent[0].1, "Hello maintainer!");
    assert!(sent[0].2.is_some());
    assert_eq!(sent[1].0, "sess-reg");
    assert_eq!(sent[1].1, "Hello regular session!");
    assert!(sent[1].2.is_some());
}
