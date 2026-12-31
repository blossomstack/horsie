use horsie_api::common::ApiError;
use horsie_api::spaces::SpaceListResponse;
use horsie_server::{ServerConfig, start_server};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::path::PathBuf;
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn browser_cookie_auth_flow_and_status() {
    let dir = TempDir::new("horsie-web-ui-auth");
    let token = "horsie-web-secret-token".to_string();

    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some(token.clone()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let client = Client::new();

    // 1. Unauthenticated /api/v1/auth/status is public and reports authRequired: true, authenticated: false.
    let status_resp = client
        .get(format!("{base}/api/v1/auth/status"))
        .send()
        .await
        .expect("get auth status");
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json: Value = status_resp.json().await.expect("parse status json");
    assert_eq!(status_json["authRequired"], true);
    assert_eq!(status_json["authenticated"], false);

    // 2. Protected /api/v1/spaces rejects unauthenticated requests with 401.
    let unauth_spaces = client
        .get(format!("{base}/api/v1/spaces"))
        .send()
        .await
        .expect("unauth spaces");
    assert_eq!(unauth_spaces.status(), StatusCode::UNAUTHORIZED);

    // 3. Wrong token on POST /api/v1/auth/session -> 401 and no Set-Cookie.
    let bad_login = client
        .post(format!("{base}/api/v1/auth/session"))
        .json(&serde_json::json!({ "token": "wrong-token" }))
        .send()
        .await
        .expect("bad login");
    assert_eq!(bad_login.status(), StatusCode::UNAUTHORIZED);
    assert!(bad_login.headers().get("set-cookie").is_none());

    // 4. Valid token -> 200 + HttpOnly; SameSite=Strict; Path=/ cookie.
    let login = client
        .post(format!("{base}/api/v1/auth/session"))
        .json(&serde_json::json!({ "token": token }))
        .send()
        .await
        .expect("good login");
    assert_eq!(login.status(), StatusCode::OK);
    let set_cookie = login
        .headers()
        .get("set-cookie")
        .expect("Set-Cookie header")
        .to_str()
        .expect("valid header string")
        .to_string();
    assert!(set_cookie.starts_with(&format!("horsie_session={token};")));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(set_cookie.contains("Path=/"));
    assert!(!set_cookie.contains("Secure"));

    // 5. Over X-Forwarded-Proto: https -> includes Secure flag.
    let https_login = client
        .post(format!("{base}/api/v1/auth/session"))
        .header("x-forwarded-proto", "https")
        .json(&serde_json::json!({ "token": token }))
        .send()
        .await
        .expect("https login");
    assert_eq!(https_login.status(), StatusCode::OK);
    let https_cookie = https_login
        .headers()
        .get("set-cookie")
        .expect("Set-Cookie header")
        .to_str()
        .expect("valid header");
    assert!(https_cookie.contains("; Secure"));

    // 6. Cookie authenticates /api/v1/auth/status and /api/v1/spaces.
    let cookie_header = format!("horsie_session={token}");
    let authed_status = client
        .get(format!("{base}/api/v1/auth/status"))
        .header("cookie", &cookie_header)
        .send()
        .await
        .expect("authed status");
    assert_eq!(authed_status.status(), StatusCode::OK);
    let authed_json: Value = authed_status.json().await.expect("parse authed status");
    assert_eq!(authed_json["authRequired"], true);
    assert_eq!(authed_json["authenticated"], true);

    let spaces_resp = client
        .get(format!("{base}/api/v1/spaces"))
        .header("cookie", &cookie_header)
        .send()
        .await
        .expect("cookie spaces");
    assert_eq!(spaces_resp.status(), StatusCode::OK);
    let spaces: SpaceListResponse = spaces_resp.json().await.expect("parse SpaceListResponse");
    assert!(!spaces.spaces.is_empty());

    // 7. Logout clears cookie with Max-Age=0.
    let logout = client
        .post(format!("{base}/api/v1/auth/logout"))
        .header("cookie", &cookie_header)
        .send()
        .await
        .expect("logout");
    assert_eq!(logout.status(), StatusCode::OK);
    let cleared = logout
        .headers()
        .get("set-cookie")
        .expect("cleared Set-Cookie")
        .to_str()
        .expect("valid header");
    assert!(cleared.starts_with("horsie_session=;"));
    assert!(cleared.contains("Max-Age=0"));
    assert!(cleared.contains("HttpOnly"));
    assert!(cleared.contains("SameSite=Strict"));

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn auth_status_reports_unprotected_loopback_server() {
    let dir = TempDir::new("horsie-web-ui-noauth");
    let handle = start_server(ServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        data_dir: dir.path(),
        token: None,
        disable_auth: true,
    })
    .await
    .expect("start server");

    let client = Client::new();
    let resp = client
        .get(format!("{}/api/v1/auth/status", handle.base_url()))
        .send()
        .await
        .expect("get auth status");
    assert_eq!(resp.status(), StatusCode::OK);
    let json: Value = resp.json().await.expect("parse status");
    assert_eq!(json["authRequired"], false);
    assert_eq!(json["authenticated"], true);

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn web_ui_static_serving_spa_fallback_security_headers_and_api_404_isolation() {
    let dir = TempDir::new("horsie-web-ui-static");
    let handle = start_server(ServerConfig::local_ephemeral(
        dir.path(),
        Some("secret-token".to_string()),
    ))
    .await
    .expect("start server");

    let base = handle.base_url();
    let client = Client::new();
    let built = horsie_server::web_ui::has_built_assets();

    // 1. GET / is public (no auth required), returns HTML + strict security headers.
    let root_resp = client.get(format!("{base}/")).send().await.expect("get /");
    let expected_status = if built {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    assert_eq!(root_resp.status(), expected_status);
    assert_eq!(
        root_resp.headers().get("content-type").unwrap(),
        "text/html; charset=utf-8"
    );
    assert!(root_resp.headers().get("content-security-policy").is_some());
    assert_eq!(
        root_resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert_eq!(root_resp.headers().get("x-frame-options").unwrap(), "DENY");
    assert_eq!(
        root_resp.headers().get("referrer-policy").unwrap(),
        "no-referrer"
    );
    if built {
        assert_eq!(root_resp.headers().get("cache-control").unwrap(), "no-cache");
    }
    let body = root_resp.text().await.expect("read body");
    assert!(body.contains("<!doctype html>") || body.contains("<!DOCTYPE html>"));

    // 2. SPA fallback on client-side route /spaces/demo/issues serves HTML (not 404).
    let spa_resp = client
        .get(format!("{base}/spaces/demo/issues"))
        .send()
        .await
        .expect("get spa route");
    assert_eq!(spa_resp.status(), expected_status);
    assert_eq!(
        spa_resp.headers().get("content-type").unwrap(),
        "text/html; charset=utf-8"
    );

    // 3. Missing hashed asset under /assets/* must return 404, not index.html.
    let missing_asset = client
        .get(format!("{base}/assets/nonexistent-bundle-12345.js"))
        .send()
        .await
        .expect("get missing asset");
    assert_eq!(missing_asset.status(), StatusCode::NOT_FOUND);

    // 4. Unknown /api/v1/* and /api/* routes MUST return JSON 404, never index.html.
    for path in ["/api/v1/nonexistent", "/api/nonexistent"] {
        let api_404 = client
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("get unknown api route");
        assert_eq!(api_404.status(), StatusCode::NOT_FOUND, "path: {path}");
        let err: ApiError = api_404.json().await.expect("parse ApiError JSON");
        assert_eq!(err.code, "not_found");
    }

    handle.shutdown().await.expect("shutdown");
}
