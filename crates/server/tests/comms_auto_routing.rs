use async_trait::async_trait;
use horsie_api::comms::{CommsFeedResponse, SendCommsMessageRequest, SendCommsMessageResponse};
use horsie_api::events::ServerEvent;
use horsie_core::ThinkingLevel;
use horsie_server::comms_router::{
    CommsAutoRouter, CommsRoutingDecision, CommsRoutingRequest, RoutingConfidence,
};
use horsie_server::{ServerConfig, start_server};
use reqwest::Client;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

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

struct MockCommsRouter {
    next_result: Mutex<Result<CommsRoutingDecision, String>>,
    captured_requests: Mutex<Vec<CommsRoutingRequest>>,
}

impl MockCommsRouter {
    fn new(result: Result<CommsRoutingDecision, String>) -> Arc<Self> {
        Arc::new(Self {
            next_result: Mutex::new(result),
            captured_requests: Mutex::new(Vec::new()),
        })
    }

    fn set_result(&self, result: Result<CommsRoutingDecision, String>) {
        *self.next_result.lock().unwrap() = result;
    }

    fn call_count(&self) -> usize {
        self.captured_requests.lock().unwrap().len()
    }

    fn last_request(&self) -> Option<CommsRoutingRequest> {
        self.captured_requests.lock().unwrap().last().cloned()
    }
}

#[async_trait]
impl CommsAutoRouter for MockCommsRouter {
    async fn route(&self, req: &CommsRoutingRequest) -> Result<CommsRoutingDecision, String> {
        self.captured_requests.lock().unwrap().push(req.clone());
        self.next_result.lock().unwrap().clone()
    }
}

async fn next_matching(
    rx: &mut broadcast::Receiver<ServerEvent>,
    pred: impl Fn(&ServerEvent) -> bool,
) -> ServerEvent {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ev = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("timed out waiting for SSE event")
            .expect("event channel closed");
        if pred(&ev) {
            return ev;
        }
    }
}

#[tokio::test]
async fn comms_auto_routing_explicit_bypass_high_single_multi_and_ambiguous_gate() {
    let dir = TempDir::new("ti-comms-auto-routing");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.0.clone(),
        Some("test-token".to_string()),
    ))
    .await
    .expect("start server");

    let state = handle.state.clone();
    let store = state.store.clone();
    let mut sse_rx = state.event_tx.subscribe();

    let _ti_bot = store
        .ensure_builtin_ti_bot(ThinkingLevel::Medium)
        .expect("ensure Horsie root bot");
    let infra = store.create_space("Infra").expect("create infra");
    let infra_bot = store
        .ensure_space_bot(&infra.id, ThinkingLevel::Medium)
        .expect("ensure infra bot");
    store
        .write_bot_agent_md(&infra_bot, "# Infra Maintainer\nManages deployments and CI.")
        .expect("write infra agent.md");

    let mkt = store.create_space("Marketing").expect("create mkt");
    let mkt_bot = store
        .ensure_space_bot(&mkt.id, ThinkingLevel::Medium)
        .expect("ensure mkt bot");
    store
        .write_bot_agent_md(&mkt_bot, "# Marketing Maintainer\nOwns launch campaigns and copy.")
        .expect("write mkt agent.md");

    let mock_router = MockCommsRouter::new(Ok(CommsRoutingDecision {
        targets: vec!["Infra".to_string()],
        suggested_targets: Vec::new(),
        confidence: RoutingConfidence::High,
        reason: Some("Deployment question".to_string()),
        model: Some("mock/flash-lite".to_string()),
    }));
    state.set_comms_auto_router(mock_router.clone());

    let base_url = handle.base_url();
    let http = Client::new();

    // -------------------------------------------------------------------------
    // 1. Explicit @Infra and @all MUST bypass the auto-router completely (0 calls)
    // -------------------------------------------------------------------------
    let explicit_http = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@Infra check staging pods".to_string(),
            None,
        ))
        .send()
        .await
        .expect("explicit @Infra send");
    assert_eq!(explicit_http.status().as_u16(), 202);
    let explicit_resp: SendCommsMessageResponse =
        explicit_http.json().await.expect("parse explicit @Infra");
    assert!(explicit_resp.ok);
    assert_eq!(explicit_resp.deliveries.len(), 1);
    assert_eq!(explicit_resp.routed_by, None);
    assert_eq!(explicit_resp.ambiguous, None);
    assert_eq!(explicit_resp.deliveries[0].item.routed_by, None);
    assert_eq!(mock_router.call_count(), 0, "explicit @Infra must bypass router");

    let all_http = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "@all standup check".to_string(),
            None,
        ))
        .send()
        .await
        .expect("explicit @all send");
    assert_eq!(all_http.status().as_u16(), 202);
    let all_resp: SendCommsMessageResponse = all_http.json().await.expect("parse @all");
    assert!(all_resp.ok);
    assert_eq!(all_resp.routed_by, None);
    assert_eq!(mock_router.call_count(), 0, "explicit @all must bypass router");

    // -------------------------------------------------------------------------
    // 2. Untagged + high-confidence single target -> dispatches, persists 1 row
    //    with routed_by = "auto", emits SSE with routed_by = "auto"
    // -------------------------------------------------------------------------
    let single_http = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "Is the production deploy green?".to_string(),
            None,
        ))
        .send()
        .await
        .expect("single auto-routed send");
    assert_eq!(single_http.status().as_u16(), 202);
    let single_auto: SendCommsMessageResponse =
        single_http.json().await.expect("parse single auto");
    assert_eq!(mock_router.call_count(), 1);
    assert!(single_auto.ok);
    assert_eq!(single_auto.deliveries.len(), 1);
    assert_eq!(single_auto.routed_by.as_deref(), Some("auto"));
    assert_eq!(single_auto.routed_targets, Some(vec!["Infra".to_string()]));
    assert_eq!(single_auto.confidence.as_deref(), Some("high"));
    assert_eq!(single_auto.ambiguous, None);

    let d0 = &single_auto.deliveries[0];
    assert_eq!(d0.space_id, infra.id);
    assert_eq!(d0.session_id, infra_bot.session_id);
    assert_eq!(d0.item.recipient_alias, "@Infra");
    assert_eq!(d0.item.routed_by.as_deref(), Some("auto"));

    // Verify router received compact context (targets with descriptions + recent history).
    let captured = mock_router.last_request().expect("captured request");
    assert_eq!(captured.message, "Is the production deploy green?");
    assert!(captured.targets.iter().any(|t| t.name == "Horsie"));
    assert!(
        captured
            .targets
            .iter()
            .any(|t| t.name == "Infra" && t.description.contains("deployments"))
    );
    assert!(
        captured
            .recent_messages
            .iter()
            .any(|m| m.snippet.contains("check staging pods")),
        "expected recent comms history in router context"
    );

    // Verify live SSE event has routed_by = Some("auto").
    let sse = next_matching(&mut sse_rx, |ev| {
        matches!(ev, ServerEvent::CommsFeedItemCreated(e) if e.item.id == d0.item.id)
    })
    .await;
    match sse {
        ServerEvent::CommsFeedItemCreated(e) => {
            assert_eq!(e.item.routed_by.as_deref(), Some("auto"));
            assert_eq!(e.item.body, "Is the production deploy green?");
        }
        _ => panic!("expected CommsFeedItemCreated"),
    }

    // Verify persisted SQLite row via GET /api/v1/comms/feed.
    let feed: CommsFeedResponse = http
        .get(format!("{base_url}/api/v1/comms/feed?limit=20"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get feed")
        .json()
        .await
        .expect("parse feed");
    let matching_single: Vec<_> = feed
        .items
        .iter()
        .filter(|i| i.body == "Is the production deploy green?")
        .collect();
    assert_eq!(matching_single.len(), 1);
    assert_eq!(matching_single[0].routed_by.as_deref(), Some("auto"));

    // -------------------------------------------------------------------------
    // 3. Untagged + high-confidence multi-target -> dispatches to both, persists
    //    1 grouped bubble (#HorsieDev/123) with routed_by = "auto"
    // -------------------------------------------------------------------------
    mock_router.set_result(Ok(CommsRoutingDecision {
        targets: vec!["Infra".to_string(), "Marketing".to_string()],
        suggested_targets: Vec::new(),
        confidence: RoutingConfidence::High,
        reason: Some("Launch requires infra and marketing".to_string()),
        model: Some("mock/flash-lite".to_string()),
    }));

    let multi_http = http
        .post(format!("{base_url}/api/v1/comms/send"))
        .bearer_auth("test-token")
        .json(&SendCommsMessageRequest::new(
            None,
            None,
            None,
            None,
            "Coordinate the v2 launch checklist".to_string(),
            None,
        ))
        .send()
        .await
        .expect("multi auto-routed send");
    assert_eq!(multi_http.status().as_u16(), 202);
    let multi_auto: SendCommsMessageResponse =
        multi_http.json().await.expect("parse multi auto");
    assert_eq!(mock_router.call_count(), 2);
    assert!(multi_auto.ok);
    assert_eq!(multi_auto.deliveries.len(), 2);
    assert_eq!(multi_auto.routed_by.as_deref(), Some("auto"));
    assert_eq!(
        multi_auto.routed_targets,
        Some(vec!["Infra".to_string(), "Marketing".to_string()])
    );
    assert_eq!(multi_auto.confidence.as_deref(), Some("high"));
    assert_eq!(multi_auto.ambiguous, None);
    // Single grouped bubble: both deliveries point to the exact same feed item id!
    assert_eq!(multi_auto.deliveries[0].item.id, multi_auto.deliveries[1].item.id);
    assert_eq!(
        multi_auto.deliveries[0].item.recipient_alias,
        "@Infra, @Marketing"
    );
    assert_eq!(
        multi_auto.deliveries[0].item.routed_by.as_deref(),
        Some("auto")
    );

    let feed_after_multi: CommsFeedResponse = http
        .get(format!("{base_url}/api/v1/comms/feed?limit=30"))
        .bearer_auth("test-token")
        .send()
        .await
        .expect("get feed after multi")
        .json()
        .await
        .expect("parse feed after multi");
    let matching_multi: Vec<_> = feed_after_multi
        .items
        .iter()
        .filter(|i| i.body == "Coordinate the v2 launch checklist")
        .collect();
    assert_eq!(
        matching_multi.len(),
        1,
        "multi-target auto-route must persist a single grouped bubble"
    );
    assert_eq!(matching_multi[0].routed_by.as_deref(), Some("auto"));
    assert_eq!(matching_multi[0].recipient_alias, "@Infra, @Marketing");

    // -------------------------------------------------------------------------
    // 4. Uncertain (medium / low / unknown target / timeout) -> 0 dispatches,
    //    0 persisted rows, HTTP 200 with ambiguous: true + suggestedTargets
    // -------------------------------------------------------------------------
    let count_before_ambiguous = store.list_comms_feed(None, None, 100).unwrap().len();

    let ambiguous_cases: Vec<(
        &str,
        Result<CommsRoutingDecision, String>,
        Option<&str>,
        Option<Vec<&str>>,
    )> = vec![
        (
            "medium confidence single target",
            Ok(CommsRoutingDecision {
                targets: vec!["Infra".to_string()],
                suggested_targets: Vec::new(),
                confidence: RoutingConfidence::Medium,
                reason: Some("Likely Infra".to_string()),
                model: Some("mock/flash-lite".to_string()),
            }),
            Some("medium"),
            Some(vec!["Infra"]),
        ),
        (
            "medium confidence with suggested_targets only",
            Ok(CommsRoutingDecision {
                targets: Vec::new(),
                suggested_targets: vec!["Marketing".to_string()],
                confidence: RoutingConfidence::Medium,
                reason: Some("Likely Marketing".to_string()),
                model: Some("mock/flash-lite".to_string()),
            }),
            Some("medium"),
            Some(vec!["Marketing"]),
        ),
        (
            "medium confidence",
            Ok(CommsRoutingDecision {
                targets: vec!["Infra".to_string(), "Marketing".to_string()],
                suggested_targets: Vec::new(),
                confidence: RoutingConfidence::Medium,
                reason: Some("Could be Infra or Marketing".to_string()),
                model: Some("mock/flash-lite".to_string()),
            }),
            Some("medium"),
            Some(vec!["Infra", "Marketing"]),
        ),
        (
            "low confidence",
            Ok(CommsRoutingDecision {
                targets: vec!["Horsie".to_string()],
                suggested_targets: Vec::new(),
                confidence: RoutingConfidence::Low,
                reason: Some("Too generic".to_string()),
                model: Some("mock/flash-lite".to_string()),
            }),
            Some("low"),
            Some(vec!["Horsie"]),
        ),
        (
            "high confidence but unknown target",
            Ok(CommsRoutingDecision {
                targets: vec!["NonExistentSpace".to_string()],
                suggested_targets: Vec::new(),
                confidence: RoutingConfidence::High,
                reason: Some("Hallucinated target".to_string()),
                model: Some("mock/flash-lite".to_string()),
            }),
            Some("high"),
            None,
        ),
        (
            "timeout / provider error",
            Err("auto-router timed out after 4000ms".to_string()),
            None,
            None,
        ),
    ];

    for (label, mock_outcome, expected_conf, expected_suggested) in ambiguous_cases {
        mock_router.set_result(mock_outcome);
        let msg = format!("ambiguous message: {label}");
        let raw_resp = http
            .post(format!("{base_url}/api/v1/comms/send"))
            .bearer_auth("test-token")
            .json(&SendCommsMessageRequest::new(
                None,
                None,
                None,
                None,
                msg.clone(),
                None,
            ))
            .send()
            .await
            .expect("send ambiguous");
        assert_eq!(
            raw_resp.status().as_u16(),
            200,
            "case '{label}' must return HTTP 200"
        );
        let parsed: SendCommsMessageResponse = raw_resp.json().await.expect("parse ambiguous");
        assert!(!parsed.ok, "case '{label}' must have ok=false");
        assert!(
            parsed.deliveries.is_empty(),
            "case '{label}' must dispatch to 0 agents"
        );
        assert_eq!(parsed.ambiguous, Some(true), "case '{label}'");
        assert_eq!(parsed.routed_by, None, "case '{label}'");
        assert_eq!(
            parsed.confidence.as_deref(),
            expected_conf,
            "case '{label}'"
        );
        assert!(
            parsed
                .suggested_targets
                .as_ref()
                .is_some_and(|s| !s.is_empty()),
            "case '{label}' must include suggestedTargets"
        );
        if let Some(expected) = expected_suggested {
            let expected_vec: Vec<String> = expected.into_iter().map(str::to_string).collect();
            assert_eq!(
                parsed.suggested_targets.as_deref(),
                Some(expected_vec.as_slice()),
                "case '{label}' must preserve exact suggestedTargets"
            );
        }
        assert!(
            parsed
                .routing_reason
                .as_ref()
                .is_some_and(|r| !r.is_empty()),
            "case '{label}' must include routingReason"
        );
    }

    let feed_after_ambiguous = store.list_comms_feed(None, None, 100).unwrap();
    assert_eq!(
        feed_after_ambiguous.len(),
        count_before_ambiguous,
        "ambiguous/error cases must persist 0 comms_feed_items rows"
    );
    assert!(
        !feed_after_ambiguous
            .iter()
            .any(|i| i.body.starts_with("ambiguous message:")),
        "no ambiguous message should appear in comms_feed_items"
    );

    handle.shutdown().await.expect("shutdown server");
}
