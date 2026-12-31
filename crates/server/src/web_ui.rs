use axum::body::Body;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
    X_FRAME_OPTIONS,
};
use axum::http::{HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use rust_embed::Embed;

// A missing `web/dist` compiles to an empty bundle (the "not built" page). `build.rs` makes
// Cargo rebuild this crate when the bundle changes.
#[derive(Embed)]
#[folder = "../../web/dist"]
#[exclude = ".gitkeep"]
#[allow_missing = true]
struct WebUiAssets;

pub const CSP_HEADER_VALUE: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'; form-action 'self'";

const MISSING_WEB_UI_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Horsie Web UI — Not Built</title>
  <style>
    body { font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; margin: 3rem auto; max-width: 36rem; padding: 0 1.25rem; color: #18181b; background: #fafafa; }
    code { background: #e4e4e7; padding: 0.15rem 0.4rem; border-radius: 0.25rem; font-size: 0.9em; }
    @media (prefers-color-scheme: dark) {
      body { color: #f4f4f5; background: #09090b; }
      code { background: #27272a; }
    }
  </style>
</head>
<body>
  <h1>Horsie Web UI assets are not built</h1>
  <p>Run <code>cd web &amp;&amp; npm ci &amp;&amp; npm run build</code> and rebuild <code>horsie-server</code> to bundle the Web UI.</p>
</body>
</html>
"#;

pub fn mime_type_for_path(path: &str) -> &'static str {
    let ext = path
        .rsplit('.')
        .next()
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn cache_control_for_path(path: &str) -> &'static str {
    if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else if path == "index.html" {
        "no-cache"
    } else {
        "public, max-age=3600"
    }
}

fn apply_security_headers(resp: &mut Response) {
    let headers = resp.headers_mut();
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP_HEADER_VALUE),
    );
    headers.insert(
        X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
}

fn build_asset_response(
    method: &Method,
    path: &str,
    bytes: Vec<u8>,
) -> Response {
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(bytes)
    };
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, mime_type_for_path(path))
        .header(CACHE_CONTROL, cache_control_for_path(path))
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    apply_security_headers(&mut resp);
    resp
}

fn build_missing_ui_response(method: &Method) -> Response {
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(MISSING_WEB_UI_HTML)
    };
    let mut resp = Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(CONTENT_TYPE, "text/html; charset=utf-8")
        .header(CACHE_CONTROL, "no-store")
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    apply_security_headers(&mut resp);
    resp
}

fn is_unsafe_path(path: &str) -> bool {
    path.contains('\\') || path.split('/').any(|seg| seg == "..")
}

/// Returns `true` if `index.html` is embedded in the binary / available in `web/dist`.
pub fn has_built_assets() -> bool {
    WebUiAssets::get("index.html").is_some()
}

/// Serves bundled Web UI static assets and SPA `index.html` fallback for non-`/api/*` routes.
pub async fn serve_web_ui(method: Method, uri: Uri) -> Response {
    if method != Method::GET && method != Method::HEAD {
        let mut resp = StatusCode::METHOD_NOT_ALLOWED.into_response();
        apply_security_headers(&mut resp);
        return resp;
    }

    let raw_path = uri.path().trim_start_matches('/');
    if is_unsafe_path(raw_path) {
        let mut resp = StatusCode::NOT_FOUND.into_response();
        apply_security_headers(&mut resp);
        return resp;
    }

    let lookup_path = if raw_path.is_empty() {
        "index.html"
    } else {
        raw_path
    };

    if let Some(asset) = WebUiAssets::get(lookup_path) {
        return build_asset_response(&method, lookup_path, asset.data.into_owned());
    }

    // Missing hashed asset under `/assets/*` must return 404, never `index.html`.
    if lookup_path.starts_with("assets/") {
        let mut resp = StatusCode::NOT_FOUND.into_response();
        apply_security_headers(&mut resp);
        return resp;
    }

    // SPA fallback: serve `index.html` for client-side routes.
    if let Some(index) = WebUiAssets::get("index.html") {
        return build_asset_response(&method, "index.html", index.data.into_owned());
    }

    build_missing_ui_response(&method)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_types_cover_web_assets() {
        assert_eq!(mime_type_for_path("index.html"), "text/html; charset=utf-8");
        assert_eq!(
            mime_type_for_path("assets/app-abc123.js"),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            mime_type_for_path("assets/app-abc123.css"),
            "text/css; charset=utf-8"
        );
        assert_eq!(mime_type_for_path("logo.svg"), "image/svg+xml");
        assert_eq!(mime_type_for_path("icon.png"), "image/png");
        assert_eq!(mime_type_for_path("photo.webp"), "image/webp");
        assert_eq!(mime_type_for_path("favicon.ico"), "image/x-icon");
        assert_eq!(mime_type_for_path("font.woff2"), "font/woff2");
        assert_eq!(
            mime_type_for_path("manifest.json"),
            "application/json; charset=utf-8"
        );
    }

    #[test]
    fn cache_control_policy_matches_asset_kind() {
        assert_eq!(
            cache_control_for_path("assets/index-1234.js"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(cache_control_for_path("index.html"), "no-cache");
        assert_eq!(cache_control_for_path("favicon.svg"), "public, max-age=3600");
    }

    #[test]
    fn asset_response_includes_security_headers() {
        let resp = build_asset_response(&Method::GET, "index.html", b"<html></html>".to_vec());
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(resp.headers().get(CACHE_CONTROL).unwrap(), "no-cache");
        assert_eq!(
            resp.headers().get(CONTENT_SECURITY_POLICY).unwrap(),
            CSP_HEADER_VALUE
        );
        assert_eq!(
            resp.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        assert_eq!(resp.headers().get(X_FRAME_OPTIONS).unwrap(), "DENY");
        assert_eq!(resp.headers().get(REFERRER_POLICY).unwrap(), "no-referrer");
    }

    #[test]
    fn rejects_path_traversal() {
        assert!(is_unsafe_path("../etc/passwd"));
        assert!(is_unsafe_path("assets/../../secret"));
        assert!(is_unsafe_path("foo\\bar"));
        assert!(!is_unsafe_path("assets/index-abc123.js"));
        assert!(!is_unsafe_path("spaces/abc/issues"));
    }
}
