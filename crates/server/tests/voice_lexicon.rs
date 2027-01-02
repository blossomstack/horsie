//! End-to-end integration tests for the decoupled, opt-in `voice_lexicon` API (#HorsieDev/265).

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{Duration as ChronoDuration, Utc};
use horsie_api::common::OkResponse;
use horsie_api::voice_lexicon::{
    RecordVoiceConfusionRequest, UpdateVoiceLexiconSettingsRequest, VoiceConfusion,
    VoiceLexiconResponse, VoiceLexiconSettingsResponse,
};
use horsie_core::{ContentBlock, IssueStatus, Message, Role};
use horsie_server::start_embedded_server;
use horsie_server::voice_lexicon::{
    ExtractedTerm, ExtractionDocument, GLOBAL_SCOPE, LexiconCursor, LexiconExtractor, LexiconQuery,
    MAX_STORED_CONFUSIONS, SourceKind, TermDelta, V1LexiconExtractor, VoiceLexiconService,
    VoiceLexiconStore, build_lexicon_response, compute_term_score, latin_shape_boost,
    looks_like_secret, run_incremental_pass, strip_code_blocks_and_urls,
};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const TOKEN: &str = "voice-lexicon-test-token";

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

async fn send_req(
    router: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<String>,
) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = token {
        builder = builder.header("authorization", format!("Bearer {tok}"));
    }
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let req = builder
        .body(Body::from(body.unwrap_or_default()))
        .expect("build request");
    let resp = router
        .clone()
        .oneshot(req)
        .await
        .unwrap_or_else(|never| match never {});
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    (status, bytes.to_vec())
}

async fn wait_for_lexicon<F>(router: &Router, uri: &str, mut pred: F) -> VoiceLexiconResponse
where
    F: FnMut(&VoiceLexiconResponse) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let (status, body) = send_req(router, Method::GET, uri, Some(TOKEN), None).await;
        assert_eq!(status, StatusCode::OK);
        let resp: VoiceLexiconResponse = serde_json::from_slice(&body).unwrap();
        if pred(&resp) {
            return resp;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for lexicon condition; last response: {resp:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[test]
fn v1_extractor_skips_code_blocks_urls_and_boosts_technical_and_cjk_terms() {
    let now = Utc::now();
    let text = r#"
Let's check #HorsieDev/265 for TinyASR and voice_lexicon integration in ti-agent-ios.
See https://example.com/secret-url-token/foobar and horsie://issue/HorsieDev/999 for details.

```rust
fn secret_code_block_identifier_never_extract() {
    let hidden_variable_xyz = 42;
}
```

~~~python
def tilde_fence_hidden_symbol():
    pass
~~~

We also need TinyASR and voice_lexicon to support phonetic correction and phonetic correction well.
中文测试：优化语音词库和热词偏置，支持语音词库与热词偏置增量更新。
"#;

    let cleaned = strip_code_blocks_and_urls(text);
    assert!(!cleaned.contains("secret_code_block_identifier_never_extract"));
    assert!(!cleaned.contains("tilde_fence_hidden_symbol"));
    assert!(!cleaned.contains("secret-url-token"));
    assert!(!cleaned.contains("horsie://"));

    let extractor = V1LexiconExtractor;
    let terms = extractor.extract_batch(&[ExtractionDocument {
        text: text.to_string(),
        timestamp: now,
        source_kind: SourceKind::Message,
        weight: 1.5,
    }]);

    let by_norm: std::collections::HashMap<_, _> = terms
        .iter()
        .map(|t| (t.norm_term.as_str(), t))
        .collect();

    // Code block symbols and URL path tokens must be absent.
    assert!(!by_norm.contains_key("secret_code_block_identifier_never_extract"));
    assert!(!by_norm.contains_key("tilde_fence_hidden_symbol"));
    assert!(!by_norm.contains_key("secret-url-token"));

    // Shape-boosted technical terms & issue ref must be present with expected boosts.
    let issue_ref = by_norm.get("#horsiedev/265").expect("issue ref extracted");
    assert_eq!(issue_ref.display_term, "#HorsieDev/265");
    assert!(issue_ref.shape_boost >= 2.4);

    let camel = by_norm.get("tinyasr").expect("TinyASR extracted");
    assert_eq!(camel.display_term, "TinyASR");
    assert!(camel.shape_boost >= 1.9);

    let snake = by_norm.get("voice_lexicon").expect("voice_lexicon extracted");
    assert!(snake.shape_boost >= 1.8);

    let kebab = by_norm.get("ti-agent-ios").expect("ti-agent-ios extracted");
    assert!(kebab.shape_boost >= 1.6);

    // PMI bigram repeated twice should be extracted with pmi_boost > 1.0.
    let bigram = by_norm
        .get("phonetic correction")
        .expect("PMI bigram extracted");
    assert!(bigram.pmi_boost > 1.0);

    // Chinese / CJK terms should be extracted.
    assert!(
        by_norm.contains_key("语音词库") || by_norm.contains_key("热词偏置") || by_norm.contains_key("语音"),
        "expected CJK terms to be extracted, got: {:?}",
        by_norm.keys().collect::<Vec<_>>()
    );

    // Sanity check shape boost helper directly.
    assert!(latin_shape_boost("ASR") >= 1.7);
    assert_eq!(latin_shape_boost("plain"), 1.0);
}

#[test]
fn v1_extractor_rejects_secrets_api_keys_jwts_and_high_entropy_tokens() {
    let now = Utc::now();
    // Synthetic secret-shaped strings assembled at runtime (not real credentials).
    let synthetic_ghp = format!("{}{}", "ghp_", "SyntheticToken1234567890AbCdEfGhIj");
    let synthetic_gho = format!("{}{}", "gho_", "AnotherFakeOAuthToken9876543210XyZ");
    let synthetic_pat = format!("{}{}", "github_pat_", "11AAAAA00_FakePersonalAccessToken99999");
    let synthetic_sk = format!("{}{}", "sk-proj-", "FakeOpenAiKey9a8b7c6d5e4f3g2h1i0j");
    let synthetic_ant = format!("{}{}", "sk-ant-api03-", "FakeAnthropicKey1234567890abcdef");
    let synthetic_aws = format!("{}{}", "AKIA", "IOSFODNN7EXAMPLE");
    let synthetic_gcp = format!("{}{}", "AIza", "SyFakeGoogleApiKey1234567890abcdef");
    let synthetic_slack = format!("{}{}", "xoxb-", "1234567890-1234567890-FakeSlackBotToken");
    let synthetic_jwt_hdr = format!("{}{}", "eyJ", "hbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9");
    let synthetic_jwt = format!(
        "{synthetic_jwt_hdr}.{}.{}",
        "eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IlRlc3QifQ",
        "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
    );
    let synthetic_bearer = "MySecretBearerValue9876543210XYZ";
    let synthetic_entropy = "a9K2mP8qR4vX7zB1cN6wL3jF5hT0";

    let text = format!(
        "Keep TinyASR and voice_lexicon and #HorsieDev/265, but drop \
         `{synthetic_ghp}` {synthetic_gho} {synthetic_pat} `{synthetic_sk}` {synthetic_ant} \
         {synthetic_aws} {synthetic_gcp} {synthetic_slack} {synthetic_jwt} \
         Bearer {synthetic_bearer} {synthetic_entropy}."
    );

    let extractor = V1LexiconExtractor;
    let terms = extractor.extract_batch(&[ExtractionDocument {
        text,
        timestamp: now,
        source_kind: SourceKind::Message,
        weight: 1.5,
    }]);

    let norms: std::collections::HashSet<&str> =
        terms.iter().map(|t| t.norm_term.as_str()).collect();

    // Legitimate identifiers must survive.
    assert!(norms.contains("tinyasr"));
    assert!(norms.contains("voice_lexicon"));
    assert!(norms.contains("#horsiedev/265"));

    // None of the secret-shaped tokens or JWT segments may appear anywhere in extracted terms.
    for secret in [
        synthetic_ghp.as_str(),
        synthetic_gho.as_str(),
        synthetic_pat.as_str(),
        synthetic_sk.as_str(),
        synthetic_ant.as_str(),
        synthetic_aws.as_str(),
        synthetic_gcp.as_str(),
        synthetic_slack.as_str(),
        synthetic_bearer,
        synthetic_entropy,
        synthetic_jwt_hdr.as_str(),
    ] {
        let lower = secret.to_ascii_lowercase();
        assert!(
            !terms.iter().any(|t| t.norm_term.contains(&lower)),
            "secret token leaked into lexicon: {secret}"
        );
    }

    assert!(looks_like_secret(&synthetic_ghp));
    assert!(looks_like_secret(&synthetic_sk));
    assert!(looks_like_secret(&synthetic_aws));
    assert!(looks_like_secret(synthetic_entropy));
    assert!(!looks_like_secret("TinyASR"));
    assert!(!looks_like_secret("voice_lexicon"));
    assert!(!looks_like_secret("BrandNewSessionTerm"));
}

#[test]
fn recency_decay_favors_recent_terms_over_stale_ones_at_query_time() {
    let now = Utc::now();
    let recent = now - ChronoDuration::hours(1);
    let stale = now - ChronoDuration::days(90);

    let s_recent = compute_term_score(3.0, 2, 100, 1.5, 1.0, &recent.to_rfc3339(), now);
    let s_stale = compute_term_score(3.0, 2, 100, 1.5, 1.0, &stale.to_rfc3339(), now);
    assert!(s_recent > s_stale * 4.0);

    // Verify untouched old terms in SQLite naturally decay below fresher terms at query time.
    let dir = TempDir::new("voice-lexicon-query-decay");
    let session_store = horsie_extensions::SessionStore::open(&dir.0).expect("open session store");
    let lexicon_store = VoiceLexiconStore::open_in_data_dir(&dir.0).expect("open lexicon store");
    lexicon_store.set_enabled(true).unwrap();

    // Seed old term first as if it was indexed 90 days ago (so its persisted score was high when written).
    lexicon_store
        .apply_incremental_batch(
            "v1",
            10,
            &[TermDelta {
                scope: GLOBAL_SCOPE.to_string(),
                norm_term: "ancientterm".to_string(),
                display_term: "AncientTerm".to_string(),
                tf_delta: 6.0,
                df_delta: 2,
                shape_boost: 1.9,
                pmi_boost: 1.0,
                last_seen_at: stale,
                source_kind: "message",
            }],
            &LexiconCursor::default(),
            stale,
        )
        .unwrap();

    // Seed a fresh term today with lower raw TF; the ancient term is NOT touched in this batch.
    lexicon_store
        .apply_incremental_batch(
            "v1",
            1,
            &[TermDelta {
                scope: GLOBAL_SCOPE.to_string(),
                norm_term: "freshterm".to_string(),
                display_term: "FreshTerm".to_string(),
                tf_delta: 3.0,
                df_delta: 1,
                shape_boost: 1.9,
                pmi_boost: 1.0,
                last_seen_at: now,
                source_kind: "message",
            }],
            &LexiconCursor::default(),
            now,
        )
        .unwrap();

    let resp = build_lexicon_response(
        &session_store,
        &lexicon_store,
        &V1LexiconExtractor,
        &LexiconQuery::default(),
    )
    .unwrap();
    let fresh_idx = resp
        .terms
        .iter()
        .position(|t| t.term == "FreshTerm")
        .expect("FreshTerm present");
    let ancient_idx = resp
        .terms
        .iter()
        .position(|t| t.term == "AncientTerm")
        .expect("AncientTerm present");
    assert!(
        fresh_idx < ancient_idx,
        "expected FreshTerm to outrank untouched 90-day-old AncientTerm at query time: {:?}",
        resp.terms
    );
}

#[test]
fn confusion_cap_saturation_never_returns_500_or_exceeds_limit() {
    let store = VoiceLexiconStore::open_in_memory().expect("open in-memory store");
    store.set_enabled(true).unwrap();

    // Saturate all 1,000 slots with count = 2.
    for i in 0..MAX_STORED_CONFUSIONS {
        let heard = format!("heard_{i}");
        let intended = format!("Intended_{i}");
        let r1 = store.record_confusion(&heard, &intended, None).unwrap();
        assert_eq!(r1.count, 1);
        let r2 = store.record_confusion(&heard, &intended, None).unwrap();
        assert_eq!(r2.count, 2);
    }
    assert_eq!(store.counts().unwrap().1 as usize, MAX_STORED_CONFUSIONS);

    // Inserting a 1,001st brand-new confusion (count = 1) must succeed cleanly and preserve cap.
    let newest = store
        .record_confusion("brand new heard", "BrandNewIntended", None)
        .expect("must not fail with QueryReturnedNoRows at cap");
    assert_eq!(newest.count, 1);
    assert_eq!(newest.intended, "BrandNewIntended");
    assert_eq!(store.counts().unwrap().1 as usize, MAX_STORED_CONFUSIONS);
}

#[test]
fn incremental_pass_survives_invalid_utf8_and_vanished_jsonl_without_wedging() {
    let dir = TempDir::new("voice-lexicon-utf8");
    let session_store = horsie_extensions::SessionStore::open(&dir.0).expect("open session store");
    let lexicon_store = VoiceLexiconStore::open_in_data_dir(&dir.0).expect("open lexicon store");
    lexicon_store.set_enabled(true).unwrap();

    let space = session_store.create_space("ResilienceSpace").unwrap();
    let sess_corrupt = session_store
        .create_session_in_space(
            &space.id,
            Some("Corrupt UTF-8 session".to_string()),
            "anthropic",
            "claude",
        )
        .unwrap();
    let sess_vanished = session_store
        .create_session_in_space(
            &space.id,
            Some("Vanished session".to_string()),
            "anthropic",
            "claude",
        )
        .unwrap();

    // Remove the second session's JSONL file to simulate a file vanishing mid-pass.
    let _ = std::fs::remove_file(&sess_vanished.jsonl_path);

    // Write valid message, then raw invalid UTF-8 bytes, then another valid message.
    session_store
        .append_message(
            &sess_corrupt.id,
            &Message::user_text("BeforeCorruptToken appears first."),
        )
        .unwrap();
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&sess_corrupt.jsonl_path)
            .unwrap();
        f.write_all(b"\xff\xfe not valid utf8 json line\n").unwrap();
    }
    session_store
        .append_message(
            &sess_corrupt.id,
            &Message::user_text("AfterCorruptToken appears after bad utf8."),
        )
        .unwrap();

    // First pass must succeed and extract both valid messages without wedging.
    let snap = run_incremental_pass(&session_store, &lexicon_store, &V1LexiconExtractor)
        .expect("pass must survive invalid UTF-8 and vanished file");
    assert!(snap.cursor.sessions.contains_key(&sess_corrupt.id));
    let terms = lexicon_store.list_top_terms(GLOBAL_SCOPE, 100).unwrap();
    assert!(terms.iter().any(|t| t.display_term == "BeforeCorruptToken"));
    assert!(terms.iter().any(|t| t.display_term == "AfterCorruptToken"));

    // Subsequent message appended after the corrupt line must still be picked up incrementally.
    session_store
        .append_message(
            &sess_corrupt.id,
            &Message::user_text("NextIncrementalToken arrives cleanly."),
        )
        .unwrap();
    run_incremental_pass(&session_store, &lexicon_store, &V1LexiconExtractor)
        .expect("second pass must advance cursor cleanly");
    let terms2 = lexicon_store.list_top_terms(GLOBAL_SCOPE, 100).unwrap();
    assert!(terms2.iter().any(|t| t.display_term == "NextIncrementalToken"));
}

#[tokio::test]
async fn voice_lexicon_disabled_by_default_and_auth_enforced() {
    let dir = TempDir::new("voice-lexicon-disabled");
    let handle = start_embedded_server(dir.0.clone(), Some(TOKEN.to_string()))
        .expect("start embedded server");
    let router = handle.router();

    // 1. Auth enforced on all endpoints.
    for (method, path) in [
        (Method::GET, "/api/v1/voice/lexicon"),
        (Method::POST, "/api/v1/voice/confusions"),
        (Method::PATCH, "/api/v1/voice/lexicon/settings"),
        (Method::DELETE, "/api/v1/voice/lexicon"),
    ] {
        let (status, _) = send_req(&router, method.clone(), path, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path} must require auth");

        let (status, _) = send_req(&router, method.clone(), path, Some("wrong-token"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path} must reject wrong token");
    }

    // 2. Disabled by default: GET returns empty disabled payload.
    let (status, body) = send_req(&router, Method::GET, "/api/v1/voice/lexicon", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    let resp: VoiceLexiconResponse = serde_json::from_slice(&body).expect("decode lexicon");
    assert!(!resp.enabled);
    assert_eq!(resp.term_count, 0);
    assert_eq!(resp.confusion_count, 0);
    assert!(resp.hotwords.is_empty());
    assert!(resp.terms.is_empty());
    assert!(resp.confusions.is_empty());

    // 3. Disabled by default: POST /confusions returns 409 Conflict without writing data.
    let req_body = serde_json::to_string(&RecordVoiceConfusionRequest::new(
        "tiny acer".to_string(),
        "TinyASR".to_string(),
        None,
    ))
    .unwrap();
    let (status, _) = send_req(
        &router,
        Method::POST,
        "/api/v1/voice/confusions",
        Some(TOKEN),
        Some(req_body),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Confirm nothing was written to SQLite.
    let store = VoiceLexiconStore::open_in_data_dir(&dir.0).expect("open store");
    assert_eq!(store.counts().unwrap(), (0, 0));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn voice_lexicon_end_to_end_incremental_ranking_confusions_and_reset() {
    let dir = TempDir::new("voice-lexicon-e2e");
    let handle = start_embedded_server(dir.0.clone(), Some(TOKEN.to_string()))
        .expect("start embedded server");
    let router = handle.router();
    let store = handle.state.store.clone();

    // Enable on an empty DB first to verify empty-DB handling (non-blocking PATCH).
    let enable_body = serde_json::to_string(&UpdateVoiceLexiconSettingsRequest::new(true)).unwrap();
    let (status, body) = send_req(
        &router,
        Method::PATCH,
        "/api/v1/voice/lexicon/settings",
        Some(TOKEN),
        Some(enable_body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let settings_resp: VoiceLexiconSettingsResponse = serde_json::from_slice(&body).unwrap();
    assert!(settings_resp.enabled);

    // Wait for async initial pass on empty DB to record `updated_at`.
    let empty_lex = wait_for_lexicon(&router, "/api/v1/voice/lexicon", |r| {
        r.enabled && r.updated_at.is_some()
    })
    .await;
    assert!(empty_lex.updated_at.is_some());

    // Seed two spaces, an issue, and two sessions with messages.
    let space_a = store.create_space("VoiceSpace").expect("create space A");
    let space_b = store.create_space("InfraSpace").expect("create space B");

    store
        .create_issue(
            &space_a.id,
            "Build VoiceProtocols and TinyASR pipeline",
            "Track phonetic_matcher and #VoiceSpace/1 work.\n```rs\nlet hidden_code_tok = 1;\n```",
            IssueStatus::InProgress,
            None,
        )
        .expect("create issue");

    let sess_a = store
        .create_session_in_space(
            &space_a.id,
            Some("Voice session".to_string()),
            "anthropic",
            "claude",
        )
        .expect("create session A");
    let sess_b = store
        .create_session_in_space(
            &space_b.id,
            Some("Infra session".to_string()),
            "anthropic",
            "claude",
        )
        .expect("create session B");

    store
        .append_message(
            &sess_a.id,
            &Message::user_text(
                "Let's refine TinyASR hotword biasing with DoubleMetaphone and https://skip.example.com/nope_url",
            ),
        )
        .expect("append msg 1");
    store
        .append_message(
            &sess_b.id,
            &Message::user_text("Deploy KubernetesCluster and PrometheusMetrics on production"),
        )
        .expect("append msg 2");

    // Re-trigger async immediate incremental pass via PATCH enabled=true.
    let (status, _) = send_req(
        &router,
        Method::PATCH,
        "/api/v1/voice/lexicon/settings",
        Some(TOKEN),
        Some(enable_body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    wait_for_lexicon(&router, "/api/v1/voice/lexicon", |r| r.term_count > 0).await;

    // Append a brand-new message to sess_a AFTER the first pass to verify incremental cursor!
    store
        .append_message(
            &sess_a.id,
            &Message::new(
                Role::User,
                vec![ContentBlock::Text {
                    text: "Now wire BrandNewSessionTerm into VoiceProtocols right away.".to_string(),
                }],
            ),
        )
        .expect("append msg 3");

    // Query with session_id=sess_a & space_id=space_a:
    // Dynamic hotwords should blend recent session messages (highest weight) + space + global.
    let (status, body) = send_req(
        &router,
        Method::GET,
        &format!(
            "/api/v1/voice/lexicon?space_id={}&session_id={}&max_hotwords=16&max_terms=100",
            space_a.id, sess_a.id
        ),
        Some(TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let lex: VoiceLexiconResponse = serde_json::from_slice(&body).unwrap();
    assert!(lex.enabled);
    assert!(lex.hotwords.len() <= 16);
    assert!(
        lex.hotwords.iter().any(|h| h == "BrandNewSessionTerm"),
        "expected recent session term in hotwords, got: {:?}",
        lex.hotwords
    );
    assert!(
        lex.hotwords.iter().any(|h| h == "TinyASR" || h == "VoiceProtocols"),
        "expected space/session technical terms in hotwords, got: {:?}",
        lex.hotwords
    );
    assert!(!lex.hotwords.iter().any(|h| h.contains("hidden_code_tok")));
    assert!(!lex.hotwords.iter().any(|h| h.contains("nope_url")));

    // Trigger another incremental pass and verify BrandNewSessionTerm is persisted via cursor advance.
    let (status, _) = send_req(
        &router,
        Method::PATCH,
        "/api/v1/voice/lexicon/settings",
        Some(TOKEN),
        Some(enable_body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    wait_for_lexicon(
        &router,
        &format!("/api/v1/voice/lexicon?space_id={}&max_terms=200", space_a.id),
        |r| r.terms.iter().any(|t| t.term == "BrandNewSessionTerm"),
    )
    .await;

    // Unknown space_id in POST /api/v1/voice/confusions must return 404 Not Found.
    let unknown_space_req = serde_json::to_string(&RecordVoiceConfusionRequest::new(
        "tiny acer".to_string(),
        "TinyASR".to_string(),
        Some("nonexistent-space-id".to_string()),
    ))
    .unwrap();
    let (status, _) = send_req(
        &router,
        Method::POST,
        "/api/v1/voice/confusions",
        Some(TOKEN),
        Some(unknown_space_req),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Record valid confusion & test increment.
    let conf_req = serde_json::to_string(&RecordVoiceConfusionRequest::new(
        "tiny acer".to_string(),
        "TinyASR".to_string(),
        Some(space_a.id.clone()),
    ))
    .unwrap();
    let (status, body) = send_req(
        &router,
        Method::POST,
        "/api/v1/voice/confusions",
        Some(TOKEN),
        Some(conf_req.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let c1: VoiceConfusion = serde_json::from_slice(&body).unwrap();
    assert_eq!(c1.count, 1);
    assert_eq!(c1.intended, "TinyASR");

    // Second identical confusion increments count to 2.
    let (status, body) = send_req(
        &router,
        Method::POST,
        "/api/v1/voice/confusions",
        Some(TOKEN),
        Some(conf_req),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let c2: VoiceConfusion = serde_json::from_slice(&body).unwrap();
    assert_eq!(c2.count, 2);

    // Invalid confusions return 400 Bad Request.
    for bad_req in [
        RecordVoiceConfusionRequest::new("".to_string(), "TinyASR".to_string(), None),
        RecordVoiceConfusionRequest::new("TinyASR".to_string(), "tinyasr".to_string(), None),
        RecordVoiceConfusionRequest::new("a".repeat(200), "TinyASR".to_string(), None),
        RecordVoiceConfusionRequest::new("bad\nline".to_string(), "TinyASR".to_string(), None),
    ] {
        let (status, _) = send_req(
            &router,
            Method::POST,
            "/api/v1/voice/confusions",
            Some(TOKEN),
            Some(serde_json::to_string(&bad_req).unwrap()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // Malformed JSON returns 400/422.
    let (status, _) = send_req(
        &router,
        Method::POST,
        "/api/v1/voice/confusions",
        Some(TOKEN),
        Some("{not valid json".to_string()),
    )
    .await;
    assert!(status.is_client_error());

    // Disable toggle stops worker and hides lexicon without wiping.
    let disable_body =
        serde_json::to_string(&UpdateVoiceLexiconSettingsRequest::new(false)).unwrap();
    let (status, body) = send_req(
        &router,
        Method::PATCH,
        "/api/v1/voice/lexicon/settings",
        Some(TOKEN),
        Some(disable_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let disabled_settings: VoiceLexiconSettingsResponse = serde_json::from_slice(&body).unwrap();
    assert!(!disabled_settings.enabled);
    assert!(disabled_settings.term_count > 0);
    assert_eq!(disabled_settings.confusion_count, 1);

    let (status, body) = send_req(&router, Method::GET, "/api/v1/voice/lexicon", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    let disabled_lex: VoiceLexiconResponse = serde_json::from_slice(&body).unwrap();
    assert!(!disabled_lex.enabled);
    assert!(disabled_lex.hotwords.is_empty());
    assert!(disabled_lex.terms.is_empty());
    assert!(disabled_lex.confusions.is_empty());

    // DELETE /api/v1/voice/lexicon wipes all derived terms & confusions and resets cursor.
    let (status, body) =
        send_req(&router, Method::DELETE, "/api/v1/voice/lexicon", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    let ok: OkResponse = serde_json::from_slice(&body).unwrap();
    assert!(ok.ok);

    let lex_store = VoiceLexiconStore::open_in_data_dir(&dir.0).expect("open voice store");
    assert_eq!(lex_store.counts().unwrap(), (0, 0));
    let state = lex_store.get_state().unwrap();
    assert_eq!(state.doc_count, 0);
    assert!(state.updated_at.is_none());
    assert!(state.cursor.sessions.is_empty());
    assert!(state.cursor.spaces.is_empty());
    assert!(state.cursor.issues.is_empty());

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn voice_lexicon_worker_lifecycle_pluggable_extractor_and_concurrent_toggles() {
    struct StubExtractor;
    impl LexiconExtractor for StubExtractor {
        fn version(&self) -> &'static str {
            "stub-v2"
        }
        fn extract_batch(&self, docs: &[ExtractionDocument]) -> Vec<ExtractedTerm> {
            if docs.is_empty() {
                return Vec::new();
            }
            vec![ExtractedTerm {
                norm_term: "custompluginterm".to_string(),
                display_term: "CustomPluginTerm".to_string(),
                tf: docs.len() as f64,
                df: 1,
                shape_boost: 2.0,
                pmi_boost: 1.0,
                last_seen_at: Utc::now(),
                source_kind: SourceKind::Message,
            }]
        }
    }

    let dir = TempDir::new("voice-lexicon-worker");
    let session_store = horsie_extensions::SessionStore::open(&dir.0).expect("open session store");
    let lexicon_store = VoiceLexiconStore::open_in_data_dir(&dir.0).expect("open lexicon store");
    let shutdown = CancellationToken::new();

    let svc = VoiceLexiconService::with_components(
        session_store.clone(),
        lexicon_store.clone(),
        Arc::new(StubExtractor),
        shutdown.clone(),
        Duration::from_secs(30),
    );

    // Worker must NOT run when disabled by default.
    assert!(!svc.is_worker_running().await);

    // Seed a space so the extractor gets at least one document.
    session_store.create_space("PluginSpace").expect("create space");

    // Enabling starts the worker and asynchronously triggers the custom extractor.
    let res = svc.set_enabled(true).await.expect("enable");
    assert!(res.enabled);
    assert!(svc.is_worker_running().await);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let top = lexicon_store.list_top_terms("global", 10).unwrap();
        if top.iter().any(|t| t.display_term == "CustomPluginTerm") {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for async pass");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(lexicon_store.get_state().unwrap().extractor_version, "stub-v2");

    // Concurrent enable/disable + ensure_worker_running calls must never leave a worker
    // running once disabled.
    let mut handles = Vec::new();
    for i in 0..8 {
        let s = Arc::clone(&svc);
        handles.push(tokio::spawn(async move {
            let _ = s.set_enabled(i % 2 == 0).await;
            s.ensure_worker_running(false).await;
        }));
    }
    for h in handles {
        let _ = h.await;
    }

    let res = svc.set_enabled(false).await.expect("disable");
    assert!(!res.enabled);
    assert!(!svc.is_worker_running().await);

    // A subsequent ensure_worker_running while disabled must remain a no-op.
    svc.ensure_worker_running(false).await;
    assert!(!svc.is_worker_running().await);

    shutdown.cancel();
}
